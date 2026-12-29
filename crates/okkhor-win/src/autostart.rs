//! Per-user autostart through the Windows `Run` key.
//!
//! Okkhor registers a single value under
//! `HKCU\Software\Microsoft\Windows\CurrentVersion\Run`. The value points at the
//! current executable followed by the daemon argument, so the same binary can
//! also be used for the self-check and manual demos.
//!
//! Installers up to 1.0.4 also created a shortcut named `Okkhor.lnk` in the
//! per-user Startup folder. In-app autostart only touched the `Run` key, so
//! turning the setting off left that shortcut behind and Okkhor kept opening
//! at login. Both entry points are now managed together: [`disable`] removes
//! both, [`enable`] writes the `Run` value and removes any legacy shortcut,
//! and [`is_enabled`] reports either one.
//!
//! Tests cover the command string, constants and pure path helper only. They
//! never read or write the real registry or Startup folder.

use std::path::{Path, PathBuf};

use windows::Win32::Foundation::ERROR_FILE_NOT_FOUND;
use windows::Win32::System::Registry::{
    HKEY, HKEY_CURRENT_USER, KEY_QUERY_VALUE, KEY_SET_VALUE, REG_SAM_FLAGS, REG_SZ, REG_VALUE_TYPE,
    RegCloseKey, RegDeleteValueW, RegOpenKeyExW, RegQueryValueExW, RegSetValueExW,
};
use windows::core::{PCWSTR, w};

/// Registry key that stores per-user startup programs.
pub const AUTOSTART_KEY: &str = r"Software\Microsoft\Windows\CurrentVersion\Run";
/// Value name owned by Okkhor.
pub const AUTOSTART_VALUE_NAME: &str = "Okkhor";
/// Legacy Startup-folder shortcut file name written by older installers.
pub const LEGACY_STARTUP_SHORTCUT: &str = "Okkhor.lnk";
/// Argument that tells the daemon binary to stay resident.
pub const DAEMON_ARGUMENT: &str = "daemon";

const AUTOSTART_KEY_W: PCWSTR = w!(r"Software\Microsoft\Windows\CurrentVersion\Run");
const AUTOSTART_VALUE_NAME_W: PCWSTR = w!("Okkhor");

/// Failure to inspect or change the per-user autostart entry.
#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum AutostartError {
    #[error("the executable path is not absolute")]
    NotAbsolute,
    #[error("the executable path is not valid UTF-8")]
    NotUnicode,
    #[error("the executable path contains a NUL character")]
    Nul,
    #[error("Win32 call {operation} failed with code {code}")]
    Win32 { operation: &'static str, code: i32 },
    #[error("file operation {operation} failed with code {code}")]
    Io { operation: &'static str, code: i32 },
}

/// Path of the legacy Startup-folder shortcut under a given `%APPDATA%`.
pub fn startup_shortcut_path_in(appdata: &Path) -> PathBuf {
    appdata
        .join("Microsoft")
        .join("Windows")
        .join("Start Menu")
        .join("Programs")
        .join("Startup")
        .join(LEGACY_STARTUP_SHORTCUT)
}

/// Path of the legacy Startup-folder shortcut for the current user.
pub fn startup_shortcut_path() -> Option<PathBuf> {
    std::env::var_os("APPDATA").map(|appdata| startup_shortcut_path_in(Path::new(&appdata)))
}

fn remove_startup_shortcut(path: &Path) -> Result<bool, AutostartError> {
    match std::fs::remove_file(path) {
        Ok(()) => Ok(true),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(AutostartError::Io {
            operation: "remove_file",
            code: error.raw_os_error().unwrap_or(0),
        }),
    }
}

/// Build the command line stored in the `Run` value.
///
/// The executable is always quoted and its embedded backslashes and quotes are
/// escaped with the same rules `CreateProcessW` uses for arguments. The daemon
/// argument is appended so a normal login starts the resident process rather
/// than printing help.
pub fn autostart_command(executable: &Path) -> Result<String, AutostartError> {
    if !executable.is_absolute() {
        return Err(AutostartError::NotAbsolute);
    }
    let executable = executable.to_str().ok_or(AutostartError::NotUnicode)?;
    if executable.contains('\0') {
        return Err(AutostartError::Nul);
    }

    Ok(format!("{} {DAEMON_ARGUMENT}", quote_argument(executable)))
}

/// Register `executable` as the per-user startup command.
///
/// This writes `HKCU\...\Run\Okkhor`; it never elevates and never touches
/// machine-wide state.
pub fn enable(executable: &Path) -> Result<(), AutostartError> {
    let command = autostart_command(executable)?;
    let key = open_run_key(KEY_SET_VALUE)?;

    let mut wide: Vec<u16> = command.encode_utf16().collect();
    wide.push(0);
    // Windows targets are little-endian, and the registry API copies the bytes
    // before returning, so this owned buffer is not retained.
    let bytes: Vec<u8> = wide.iter().flat_map(|unit| unit.to_le_bytes()).collect();

    // SAFETY: key is an open HKEY owned by `key`, the value name and data are
    // valid buffers that live through the call, and REG_SZ data includes the
    // terminating NUL.
    let status =
        unsafe { RegSetValueExW(key.0, AUTOSTART_VALUE_NAME_W, None, REG_SZ, Some(&bytes)) };
    if status.is_err() {
        return Err(win32("RegSetValueExW", status.0));
    }
    // Keep a single login entry: remove any Startup-folder shortcut left by
    // older installers so the two mechanisms cannot both launch at login.
    if let Some(path) = startup_shortcut_path() {
        remove_startup_shortcut(&path)?;
    }
    Ok(())
}

/// Remove the Okkhor value and any legacy Startup-folder shortcut. Returns
/// `false` when neither entry existed.
pub fn disable() -> Result<bool, AutostartError> {
    let run_removed = match open_run_key(KEY_SET_VALUE) {
        Ok(key) => {
            // SAFETY: key is an open HKEY owned by `key` and the value name is
            // a valid null-terminated string.
            let status = unsafe { RegDeleteValueW(key.0, AUTOSTART_VALUE_NAME_W) };
            if status == ERROR_FILE_NOT_FOUND {
                false
            } else if status.is_err() {
                return Err(win32("RegDeleteValueW", status.0));
            } else {
                true
            }
        }
        Err(AutostartError::Win32 { code, .. }) if code == ERROR_FILE_NOT_FOUND.0 as i32 => false,
        Err(error) => return Err(error),
    };
    let shortcut_removed = match startup_shortcut_path() {
        Some(path) => remove_startup_shortcut(&path)?,
        None => false,
    };
    Ok(run_removed || shortcut_removed)
}

/// Whether either login entry exists (the `Run` value or the legacy
/// Startup-folder shortcut).
pub fn is_enabled() -> Result<bool, AutostartError> {
    if startup_shortcut_path().is_some_and(|path| path.is_file()) {
        return Ok(true);
    }
    let key = match open_run_key(KEY_QUERY_VALUE) {
        Ok(key) => key,
        Err(AutostartError::Win32 { code, .. }) if code == ERROR_FILE_NOT_FOUND.0 as i32 => {
            return Ok(false);
        }
        Err(error) => return Err(error),
    };

    let mut value_type = REG_VALUE_TYPE::default();
    let mut size = 0_u32;
    // SAFETY: key is an open HKEY owned by `key`; the type and size out
    // parameters point to valid local storage. No data buffer is requested, so
    // a successful call only reports the stored type and size.
    let status = unsafe {
        RegQueryValueExW(
            key.0,
            AUTOSTART_VALUE_NAME_W,
            None,
            Some(&mut value_type),
            None,
            Some(&mut size),
        )
    };
    if status == ERROR_FILE_NOT_FOUND {
        return Ok(false);
    }
    if status.is_err() {
        return Err(win32("RegQueryValueExW", status.0));
    }
    if value_type != REG_SZ || size < 2 {
        return Ok(false);
    }
    Ok(true)
}

/// QUOTE a single Windows command-line argument.
///
/// Backslashes are doubled when they precede a quote or the closing quote; an
/// embedded quote is escaped. This matches the argument grammar used by
/// `CommandLineToArgvW` and the C runtime.
fn quote_argument(argument: &str) -> String {
    let mut quoted = String::with_capacity(argument.len() + 2);
    quoted.push('"');
    let mut backslashes = 0_usize;
    for character in argument.chars() {
        match character {
            '\\' => {
                backslashes = backslashes.saturating_add(1);
                quoted.push('\\');
            }
            '"' => {
                for _ in 0..=backslashes {
                    quoted.push('\\');
                }
                quoted.push('"');
                backslashes = 0;
            }
            other => {
                backslashes = 0;
                quoted.push(other);
            }
        }
    }
    for _ in 0..backslashes {
        quoted.push('\\');
    }
    quoted.push('"');
    quoted
}

fn open_run_key(access: REG_SAM_FLAGS) -> Result<RegistryKey, AutostartError> {
    let mut key = HKEY::default();
    // SAFETY: HKEY_CURRENT_USER is a predefined root, the subkey is a valid
    // null-terminated string, and `key` points to valid local storage.
    let status = unsafe {
        RegOpenKeyExW(
            HKEY_CURRENT_USER,
            AUTOSTART_KEY_W,
            Some(0),
            access,
            &mut key,
        )
    };
    if status.is_err() {
        Err(win32("RegOpenKeyExW", status.0))
    } else {
        Ok(RegistryKey(key))
    }
}

fn win32(operation: &'static str, code: u32) -> AutostartError {
    AutostartError::Win32 {
        operation,
        code: code as i32,
    }
}

/// Owns an open registry key and closes it on every exit path.
struct RegistryKey(HKEY);

impl Drop for RegistryKey {
    fn drop(&mut self) {
        // SAFETY: the handle was returned by RegOpenKeyExW and is closed once.
        unsafe {
            let _ = RegCloseKey(self.0);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{
        AUTOSTART_KEY, AUTOSTART_VALUE_NAME, AutostartError, DAEMON_ARGUMENT,
        LEGACY_STARTUP_SHORTCUT, autostart_command, startup_shortcut_path_in,
    };
    use std::path::{Path, PathBuf};

    #[test]
    fn command_quotes_a_path_with_spaces_and_appends_the_daemon_argument() {
        let command =
            autostart_command(Path::new(r"C:\Program Files\Okkhor\okkhor.exe")).expect("command");
        assert_eq!(command, r#""C:\Program Files\Okkhor\okkhor.exe" daemon"#);
        assert!(command.ends_with(DAEMON_ARGUMENT));
    }

    #[test]
    fn command_doubles_trailing_backslashes_before_the_closing_quote() {
        let command = autostart_command(Path::new(r"C:\Okkhor\")).expect("command");
        assert_eq!(command, r#""C:\Okkhor\\" daemon"#);
    }

    #[test]
    fn command_escapes_embedded_quotes() {
        let command = autostart_command(Path::new(r#"C:\Okkhor"odd.exe"#)).expect("command");
        assert_eq!(command, r#""C:\Okkhor\"odd.exe" daemon"#);
    }

    #[test]
    fn command_rejects_relative_paths() {
        let error = autostart_command(Path::new(r"target\debug\okkhor.exe")).expect_err("relative");
        assert_eq!(error, AutostartError::NotAbsolute);
    }

    #[test]
    fn registry_location_is_the_per_user_run_key() {
        assert_eq!(
            AUTOSTART_KEY,
            r"Software\Microsoft\Windows\CurrentVersion\Run"
        );
        assert_eq!(AUTOSTART_VALUE_NAME, "Okkhor");
    }

    #[test]
    fn legacy_shortcut_lives_in_the_per_user_startup_folder() {
        assert_eq!(LEGACY_STARTUP_SHORTCUT, "Okkhor.lnk");
        assert_eq!(
            startup_shortcut_path_in(Path::new(r"C:\Users\me\AppData\Roaming")),
            PathBuf::from(
                r"C:\Users\me\AppData\Roaming\Microsoft\Windows\Start Menu\Programs\Startup\Okkhor.lnk"
            )
        );
    }

    #[test]
    fn command_has_no_registry_side_effects() {
        // This is a guard for the test suite: only the pure command builder is
        // exercised here. `enable`, `disable`, and `is_enabled` are integration
        // paths and are never called from unit tests.
        let command = autostart_command(Path::new(r"C:\Okkhor\okkhor.exe")).expect("command");
        assert!(command.starts_with('"'));
    }
}
