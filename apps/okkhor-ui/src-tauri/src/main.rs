#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]
#![deny(unsafe_code)]
//! Okkhor settings UI shell (Tauri 2, ADR 0012).
//!
//! This process is the user-facing entry point: the portable folder ships it
//! as `Okkhor.exe` and keeps the resident engine in `bin\`. On launch it calls
//! [`daemon_ensure`], which starts the engine when it is not already running,
//! so nobody has to know that typing and settings live in separate processes.
//! Separate processes remain deliberate: a UI crash must not stop typing.
//! Rust commands below are async, typed, and never `unwrap` on user input.
//! The daemon is the single writer of `settings.json`; this shell only talks
//! to it through the `okkhor-ipc` client. When the engine cannot start, every
//! command fails with `daemon_unavailable` and the WebView renders its
//! banner + read-only mode.
//!
//! The quick control bar (ADR 0014 §5, as amended 2026-11-23) is a second
//! Tauri window (`quickbar`) owed by [`quickbar`]: it never activates on
//! Windows (`WS_EX_NOACTIVATE`), shows with `SW_SHOWNOACTIVATE`, and sits
//! top-right of the primary monitor. `--quickbar` launches the bar only and
//! keeps `main` hidden until `quickbar_open_settings` shows it.

mod error;
mod quickbar;

use std::path::{Path, PathBuf};

use error::{map_client_error, read_session_token_hex, UiError};
use quickbar::QuickbarState;
use tauri::{AppHandle, Emitter, Manager};

/// Open an authenticated IPC client, completing the hello handshake.
/// Any connection-level failure becomes `daemon_unavailable`.
#[cfg(windows)]
async fn connect() -> Result<okkhor_ipc::transport::Client, UiError> {
    let token_hex = read_session_token_hex()?;
    okkhor_ipc::transport::Client::connect_to_with_token(
        okkhor_ipc::protocol::PIPE_NAME,
        &token_hex,
    )
    .await
    .map(|(client, _)| client)
    .map_err(|e| map_client_error(&e))
}

/// Locate the resident engine for the single-entry-point launch.
///
/// The portable folder ships one user-facing executable (`Okkhor.exe`, this
/// UI) and keeps the engine in `bin\`. Older 0.5.0 folders and dev builds keep
/// it as a sibling, so those are still accepted. `OKKHOR_ENGINE_PATH`
/// overrides everything (dev/QA only).
#[cfg(windows)]
fn find_engine_exe() -> Option<std::path::PathBuf> {
    if let Some(path) = std::env::var_os("OKKHOR_ENGINE_PATH") {
        let path = std::path::PathBuf::from(path);
        return path.is_file().then_some(path);
    }
    let dir = std::env::current_exe().ok()?.parent()?.to_path_buf();
    [
        dir.join("bin").join("okkhor-engine.exe"),
        dir.join("okkhor-engine.exe"),
        dir.join("okkhor.exe"),
    ]
    .into_iter()
    .find(|path| path.is_file())
}

/// Start the resident engine detached and console-free. The engine's own
/// single-instance guard makes a duplicate spawn a no-op, so a racing launch
/// (UI opened twice) is harmless.
#[cfg(windows)]
fn spawn_engine() -> Result<(), UiError> {
    use std::os::windows::process::CommandExt as _;
    /// Detach from this process's console and never create a new one.
    const DETACHED_PROCESS: u32 = 0x0000_0008;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    let exe = find_engine_exe().ok_or_else(UiError::engine_missing)?;
    std::process::Command::new(exe)
        .arg("daemon")
        .creation_flags(DETACHED_PROCESS | CREATE_NO_WINDOW)
        .spawn()
        .map(|_| ())
        .map_err(|_| UiError::engine_missing())
}

/// Show the quick bar after a cold engine start when the setting says it
/// should be visible.
///
/// First launch used to resolve `quickbar_visible` in `setup` before the
/// engine had created its pipe, so the default-on bar silently stayed hidden.
/// This runs after `daemon_ensure` and applies the saved position, chrome, and
/// visibility exactly like the tray show path.
#[cfg(windows)]
async fn reveal_quickbar_if_configured(app: &AppHandle) {
    let Ok(state) = load_quickbar_state().await else {
        return;
    };
    if !state.visible {
        return;
    }
    let Some(bar) = app.get_webview_window("quickbar") else {
        return;
    };
    if let Some((x, y)) = state.x.zip(state.y) {
        let _ = bar.set_position(tauri::Position::Physical(tauri::PhysicalPosition { x, y }));
    }
    if !bar_is_on_screen(&bar) {
        place_quickbar_top_right(&bar);
    }
    apply_bar_chrome(&bar, state.collapsed);
    show_bar_noactivate(&bar);
}

/// Ensure the engine is running, starting it next to this UI when needed.
///
/// `Okkhor.exe` is the only executable a user launches: it starts the engine
/// itself, then waits (bounded, ~8 s) for the authenticated pipe before the
/// WebView renders read-only. Two webviews (settings + quick bar) can request
/// this at once, so spawns are rate-limited instead of relying on the engine's
/// single-instance guard alone. A later retry can still restart a dead engine.
#[tauri::command]
async fn daemon_ensure(app: AppHandle) -> Result<bool, UiError> {
    #[cfg(windows)]
    {
        use std::time::{Duration, Instant};

        if ipc_status().await.is_ok() {
            reveal_quickbar_if_configured(&app).await;
            return Ok(true);
        }
        // At most one spawn per 5 s across every window of this process.
        static LAST_SPAWN: std::sync::Mutex<Option<Instant>> = std::sync::Mutex::new(None);
        let should_spawn = match LAST_SPAWN.lock() {
            Ok(mut last) => match *last {
                Some(at) if at.elapsed() < Duration::from_secs(5) => false,
                _ => {
                    *last = Some(Instant::now());
                    true
                }
            },
            Err(_) => true,
        };
        if should_spawn {
            spawn_engine()?;
        }
        // Engine start includes hook install, tray creation, token write, and
        // the pipe listener. Cold start on a slow disk is the slow case; the
        // loop is bounded and cheap (one local connect per 160 ms).
        for _ in 0..50 {
            tokio::time::sleep(Duration::from_millis(160)).await;
            if ipc_status().await.is_ok() {
                reveal_quickbar_if_configured(&app).await;
                return Ok(true);
            }
        }
        Err(UiError::daemon_unavailable())
    }
    #[cfg(not(windows))]
    {
        Err(UiError::daemon_unavailable())
    }
}

/// Load the full quickbar snapshot: live mode/encoding/pause from `status`
/// plus the bar chrome (`quickbar_collapsed`, `quickbar_opacity`) from
/// settings. `status` alone cannot supply the chrome fields, and settings
/// alone cannot supply pause, so both round trips are needed.
#[cfg(windows)]
async fn load_quickbar_state() -> Result<QuickbarState, UiError> {
    let mut client = connect().await?;
    let status = client.status().await.map_err(|e| map_client_error(&e))?;
    // Chrome fields are best-effort: a settings read failure must not hide
    // live mode state, so fall back to the contract defaults.
    let (collapsed, opacity, visible, x, y) = client
        .settings_get()
        .await
        .map(|settings| {
            (
                settings.quickbar_collapsed,
                settings.quickbar_opacity,
                settings.quickbar_visible,
                settings.quickbar_x,
                settings.quickbar_y,
            )
        })
        .unwrap_or((false, 0.9, false, None, None));
    Ok(QuickbarState {
        input_mode: status.input_mode,
        output_encoding: status.output_encoding,
        paused: status.paused,
        available: true,
        collapsed,
        opacity,
        visible,
        x,
        y,
    })
}

#[tauri::command]
async fn ipc_status() -> Result<okkhor_ipc::protocol::Status, UiError> {
    #[cfg(windows)]
    {
        let mut client = connect().await?;
        client.status().await.map_err(|e| map_client_error(&e))
    }
    #[cfg(not(windows))]
    {
        Err(UiError::daemon_unavailable())
    }
}

#[tauri::command]
async fn ipc_get_settings() -> Result<okkhor_ipc::settings::Settings, UiError> {
    #[cfg(windows)]
    {
        let mut client = connect().await?;
        client
            .settings_get()
            .await
            .map_err(|e| map_client_error(&e))
    }
    #[cfg(not(windows))]
    {
        Err(UiError::daemon_unavailable())
    }
}

/// One bundled font row for Settings → Fonts. Static metadata only; never
/// includes filesystem paths.
#[derive(serde::Serialize)]
struct FontInfo {
    file_name: String,
    family: String,
    role: String,
    staged: bool,
    installed: bool,
}

/// Outcome of a one-click bundled-font install pass.
#[derive(serde::Serialize)]
struct FontInstallSummary {
    installed: usize,
    already_installed: usize,
    failed: Vec<String>,
}

/// Outcome of removing one per-user font.
#[derive(serde::Serialize)]
struct FontRemoval {
    removed_file: bool,
    removed_registration: bool,
    removed_resource: bool,
}

/// Staged-font directory next to `Okkhor.exe`, then the portable `fonts`
/// sibling, then the development checkout's `assets/fonts`. Mirrors the
/// daemon's lookup so both processes agree on the bundled file set.
fn locate_fonts_dir() -> PathBuf {
    let exe_fonts = std::env::current_exe()
        .ok()
        .and_then(|path| path.parent().map(|dir| dir.join("fonts")))
        .unwrap_or_else(|| PathBuf::from("fonts"));
    if exe_fonts.is_dir() {
        return exe_fonts;
    }
    let parent_fonts = std::env::current_exe()
        .ok()
        .and_then(|path| {
            path.parent()
                .and_then(Path::parent)
                .map(|root| root.join("fonts"))
        })
        .unwrap_or_else(|| PathBuf::from("fonts"));
    if parent_fonts.is_dir() {
        return parent_fonts;
    }
    if let Ok(exe) = std::env::current_exe() {
        let mut cursor = exe.parent().map(Path::to_path_buf);
        for _ in 0..8 {
            if let Some(dir) = cursor {
                let candidate = dir.join("assets").join("fonts");
                if candidate.is_dir() {
                    return candidate;
                }
                cursor = dir.parent().map(Path::to_path_buf);
            } else {
                break;
            }
        }
    }
    let cwd_candidate = std::env::current_dir()
        .map(|dir| dir.join("assets").join("fonts"))
        .unwrap_or_else(|_| PathBuf::from("assets").join("fonts"));
    if cwd_candidate.is_dir() {
        cwd_candidate
    } else {
        exe_fonts
    }
}

/// Font family display name: the staged file's own name table when present,
/// else the file stem. Never a path.
fn display_family(dir: &Path, file_name: &str) -> String {
    let staged = dir.join(file_name);
    if let Ok(bytes) = std::fs::read(&staged) {
        if let Some(family) = okkhor_win::font_family_name(&bytes) {
            return family;
        }
    }
    Path::new(file_name)
        .file_stem()
        .and_then(|stem| stem.to_str())
        .unwrap_or(file_name)
        .to_owned()
}

fn collect_fonts_status() -> Vec<FontInfo> {
    let dir = locate_fonts_dir();
    okkhor_win::list_bundled_fonts(&dir)
        .into_iter()
        .map(|font| {
            let family = display_family(&dir, font.file_name);
            let installed = okkhor_win::is_font_installed(&family);
            FontInfo {
                file_name: font.file_name.to_owned(),
                family,
                role: font.role.as_str().to_owned(),
                staged: font.present,
                installed,
            }
        })
        .collect()
}

/// Install every staged bundled font for the current user (idempotent,
/// no admin). Missing or failing files are reported by name only.
fn install_all_staged_fonts() -> FontInstallSummary {
    let dir = locate_fonts_dir();
    let mut summary = FontInstallSummary {
        installed: 0,
        already_installed: 0,
        failed: Vec::new(),
    };
    for (file_name, _) in okkhor_win::BUNDLED_FONTS {
        let source = dir.join(file_name);
        if !source.is_file() {
            summary.failed.push((*file_name).to_owned());
            continue;
        }
        match okkhor_win::install_font_per_user(&source) {
            Ok(done) => {
                if done.already_installed {
                    summary.already_installed += 1;
                } else {
                    summary.installed += 1;
                }
            }
            Err(_) => summary.failed.push((*file_name).to_owned()),
        }
    }
    summary
}

/// Bundled font status for Settings → Fonts (read-only, per-user registry).
#[tauri::command]
async fn fonts_status() -> Result<Vec<FontInfo>, UiError> {
    tauri::async_runtime::spawn_blocking(collect_fonts_status)
        .await
        .map_err(|_| UiError::internal())
}

/// Install the bundled fonts for the current user (no admin required).
#[tauri::command]
async fn fonts_install() -> Result<FontInstallSummary, UiError> {
    tauri::async_runtime::spawn_blocking(install_all_staged_fonts)
        .await
        .map_err(|_| UiError::internal())
}

/// Remove one bundled font installed for the current user. Only names from
/// the bundled allowlist are accepted; arbitrary paths are rejected.
#[tauri::command]
async fn fonts_uninstall(name: String) -> Result<FontRemoval, UiError> {
    if !okkhor_win::BUNDLED_FONTS
        .iter()
        .any(|(bundled, _)| *bundled == name)
    {
        return Err(UiError::internal());
    }
    tauri::async_runtime::spawn_blocking(move || {
        okkhor_win::uninstall_font_per_user(&name).map(|removed| FontRemoval {
            removed_file: removed.removed_file,
            removed_registration: removed.removed_registration,
            removed_resource: removed.removed_resource,
        })
    })
    .await
    .map_err(|_| UiError::internal())?
    .map_err(|_| UiError::internal())
}

#[tauri::command]
async fn ipc_update_settings(
    app: AppHandle,
    patch: okkhor_ipc::settings::SettingsPatch,
) -> Result<okkhor_ipc::settings::Settings, UiError> {
    // `patch` deserialization rejects malformed shapes before we run; unknown
    // fields are ignored by serde default. No direct file writes here.
    #[cfg(windows)]
    {
        let mut client = connect().await?;
        let updated = client
            .settings_update(&patch)
            .await
            .map_err(|e| map_client_error(&e))?;
        apply_quickbar_settings(&app, &patch, &updated);
        // Refresh the bar/status queries immediately (opacity, mode, encoding)
        // instead of waiting for the next poll.
        let _ = app.emit("okkhor:state-changed", ());
        Ok(updated)
    }
    #[cfg(not(windows))]
    {
        let _ = (&app, &patch);
        Err(UiError::daemon_unavailable())
    }
}

/// Apply quick-bar chrome fields immediately after a Settings save instead
/// of requiring a restart. The daemon has already persisted them; this only
/// mirrors the new values onto the live bar window.
#[cfg(windows)]
fn apply_quickbar_settings(
    app: &AppHandle,
    patch: &okkhor_ipc::settings::SettingsPatch,
    updated: &okkhor_ipc::settings::Settings,
) {
    let Some(bar) = app.get_webview_window("quickbar") else {
        return;
    };
    if patch.quickbar_collapsed.is_some() {
        apply_bar_chrome(&bar, updated.quickbar_collapsed);
    }
    if patch.quickbar_x.is_some() || patch.quickbar_y.is_some() {
        match (updated.quickbar_x, updated.quickbar_y) {
            (Some(x), Some(y)) => {
                let _ =
                    bar.set_position(tauri::Position::Physical(tauri::PhysicalPosition { x, y }));
            }
            _ => place_quickbar_top_right(&bar),
        }
    }
    if let Some(visible) = patch.quickbar_visible {
        if visible {
            if !bar_is_on_screen(&bar) {
                place_quickbar_top_right(&bar);
            }
            show_bar_noactivate(&bar);
        } else if let Ok(hwnd) = bar.hwnd() {
            // Shown with raw ShowWindow, so Tauri's visibility state can still
            // read hidden and skip `bar.hide()`; hide natively like the button.
            quickbar::native::hide(hwnd);
        } else {
            let _ = bar.hide();
        }
    }
}

/// AI policy and circuit-breaker state (ADR 0018 §4). Reports only
/// enabled/provider/key-set/breaker/active counts — never prompt or key text.
#[tauri::command]
async fn ipc_ai_status() -> Result<okkhor_ipc::protocol::AiStatusInfo, UiError> {
    #[cfg(windows)]
    {
        let mut client = connect().await?;
        client.ai_status().await.map_err(|e| map_client_error(&e))
    }
    #[cfg(not(windows))]
    {
        Err(UiError::daemon_unavailable())
    }
}

/// Enqueue one explicit rewrite and return its job id immediately. The daemon
/// validates and enqueues under its own 5 s deadline; the result is polled with
/// [`ipc_ai_poll`]. The prompt is memory-only and never logged or persisted.
#[tauri::command]
async fn ipc_ai_complete(prompt: String) -> Result<u64, UiError> {
    // Reject an empty/whitespace prompt locally so we never open the pipe for
    // nothing; the daemon re-validates the UTF-16 cap authoritatively.
    if prompt.trim().is_empty() {
        return Err(UiError::new("InvalidRequest", "Prompt must not be empty."));
    }
    #[cfg(windows)]
    {
        let params = okkhor_ipc::protocol::AiCompleteParams {
            prompt,
            system: None,
            model: None,
            max_tokens: Some(512),
            temperature: Some(1.0),
            timeout_ms: Some(15_000),
        };
        let mut client = connect().await?;
        client
            .ai_complete(&params)
            .await
            .map(|started| started.job_id)
            .map_err(|e| map_client_error(&e))
    }
    #[cfg(not(windows))]
    {
        let _ = prompt;
        Err(UiError::daemon_unavailable())
    }
}

/// Poll one AI job: pending, done(text), failed(code), or cancelled.
#[tauri::command]
async fn ipc_ai_poll(job_id: u64) -> Result<okkhor_ipc::protocol::AiJobState, UiError> {
    #[cfg(windows)]
    {
        let mut client = connect().await?;
        client
            .ai_poll(job_id)
            .await
            .map_err(|e| map_client_error(&e))
    }
    #[cfg(not(windows))]
    {
        let _ = job_id;
        Err(UiError::daemon_unavailable())
    }
}

/// Cancel one AI job. A late provider response is discarded by the daemon.
#[tauri::command]
async fn ipc_ai_cancel(job_id: u64) -> Result<(), UiError> {
    #[cfg(windows)]
    {
        let mut client = connect().await?;
        client
            .ai_cancel(job_id)
            .await
            .map_err(|e| map_client_error(&e))
    }
    #[cfg(not(windows))]
    {
        let _ = job_id;
        Err(UiError::daemon_unavailable())
    }
}

#[tauri::command]
async fn ipc_list_layouts() -> Result<Vec<okkhor_ipc::protocol::LayoutInfo>, UiError> {
    #[cfg(windows)]
    {
        let mut client = connect().await?;
        client
            .layouts_list()
            .await
            .map_err(|e| map_client_error(&e))
    }
    #[cfg(not(windows))]
    {
        Err(UiError::daemon_unavailable())
    }
}

#[tauri::command]
async fn ipc_insert_text(text: String) -> Result<bool, UiError> {
    // The daemon enforces the 512 UTF-16-unit cap; an empty insert is a
    // no-op rejected locally so we never open the pipe for nothing.
    if text.is_empty() {
        return Err(UiError::new("invalid_settings", "Text must not be empty."));
    }
    #[cfg(windows)]
    {
        let mut client = connect().await?;
        client
            .insert_text(&text)
            .await
            .map_err(|e| map_client_error(&e))
    }
    #[cfg(not(windows))]
    {
        Err(UiError::daemon_unavailable())
    }
}

#[tauri::command]
async fn ipc_set_paused(paused: bool) -> Result<okkhor_ipc::protocol::Status, UiError> {
    #[cfg(windows)]
    {
        let mut client = connect().await?;
        client
            .set_capture(paused)
            .await
            .map_err(|e| map_client_error(&e))
    }
    #[cfg(not(windows))]
    {
        let _ = paused;
        Err(UiError::daemon_unavailable())
    }
}

#[tauri::command]
async fn ipc_list_words(
    query: Option<String>,
    offset: u64,
    limit: u64,
) -> Result<okkhor_ipc::protocol::WordsPage, UiError> {
    #[cfg(windows)]
    {
        let mut client = connect().await?;
        client
            .words_list(&okkhor_ipc::protocol::WordsListQuery {
                query,
                offset,
                limit,
            })
            .await
            .map_err(|e| map_client_error(&e))
    }
    #[cfg(not(windows))]
    {
        let _ = (query, offset, limit);
        Err(UiError::daemon_unavailable())
    }
}

#[tauri::command]
async fn ipc_add_last_word() -> Result<okkhor_ipc::words::Word, UiError> {
    #[cfg(windows)]
    {
        let mut client = connect().await?;
        client
            .words_add_last()
            .await
            .map_err(|e| map_client_error(&e))
    }
    #[cfg(not(windows))]
    {
        Err(UiError::daemon_unavailable())
    }
}

#[tauri::command]
async fn ipc_add_word(
    roman: String,
    output: String,
    language: okkhor_ipc::words::WordLanguage,
) -> Result<okkhor_ipc::words::Word, UiError> {
    // Empty fields are rejected locally so we never open the pipe for
    // nothing; the daemon re-validates lengths, control characters, and
    // duplicates authoritatively (contract §3).
    if roman.is_empty() || output.is_empty() {
        return Err(UiError::new(
            "invalid_settings",
            "Word fields must not be empty.",
        ));
    }
    #[cfg(windows)]
    {
        let mut client = connect().await?;
        client
            .words_add(&okkhor_ipc::protocol::WordAdd {
                roman,
                output,
                language,
            })
            .await
            .map_err(|e| map_client_error(&e))
    }
    #[cfg(not(windows))]
    {
        let _ = language;
        Err(UiError::daemon_unavailable())
    }
}

#[tauri::command]
async fn ipc_remove_word(id: u64) -> Result<bool, UiError> {
    #[cfg(windows)]
    {
        let mut client = connect().await?;
        client
            .words_remove(id)
            .await
            .map_err(|e| map_client_error(&e))
    }
    #[cfg(not(windows))]
    {
        let _ = id;
        Err(UiError::daemon_unavailable())
    }
}

#[tauri::command]
async fn ipc_import_words(
    format: okkhor_ipc::protocol::ImportFormat,
    data: String,
) -> Result<okkhor_ipc::protocol::WordsImported, UiError> {
    if data.is_empty() {
        return Err(UiError::new(
            "invalid_settings",
            "Import payload must not be empty.",
        ));
    }
    #[cfg(windows)]
    {
        let mut client = connect().await?;
        client
            .words_import(&okkhor_ipc::protocol::WordsImport { format, data })
            .await
            .map_err(|e| map_client_error(&e))
    }
    #[cfg(not(windows))]
    {
        let _ = format;
        Err(UiError::daemon_unavailable())
    }
}

#[tauri::command]
async fn ipc_export_words(
    format: okkhor_ipc::protocol::ImportFormat,
) -> Result<okkhor_ipc::protocol::WordsExported, UiError> {
    #[cfg(windows)]
    {
        let mut client = connect().await?;
        client
            .words_export(format)
            .await
            .map_err(|e| map_client_error(&e))
    }
    #[cfg(not(windows))]
    {
        let _ = format;
        Err(UiError::daemon_unavailable())
    }
}

/// Quick bar snapshot: mode, encoding, pause, availability, and chrome.
/// Reuses the IPC client, so a missing daemon surfaces `daemon_unavailable`
/// exactly like the settings shell.
#[tauri::command]
async fn quickbar_state() -> Result<QuickbarState, UiError> {
    #[cfg(windows)]
    {
        load_quickbar_state().await
    }
    #[cfg(not(windows))]
    {
        Err(UiError::daemon_unavailable())
    }
}

/// Flip Bangla/English through `settings.update` and return the new snapshot.
#[tauri::command]
async fn quickbar_toggle_mode() -> Result<QuickbarState, UiError> {
    #[cfg(windows)]
    {
        let mut client = connect().await?;
        let current = client
            .settings_get()
            .await
            .map_err(|e| map_client_error(&e))?;
        let next = match current.input_mode {
            okkhor_ipc::settings::InputMode::Bangla => okkhor_ipc::settings::InputMode::English,
            okkhor_ipc::settings::InputMode::English => okkhor_ipc::settings::InputMode::Bangla,
        };
        let patch = okkhor_ipc::settings::SettingsPatch {
            input_mode: Some(next),
            ..Default::default()
        };
        client
            .settings_update(&patch)
            .await
            .map_err(|e| map_client_error(&e))?;
        load_quickbar_state().await
    }
    #[cfg(not(windows))]
    {
        Err(UiError::daemon_unavailable())
    }
}

/// Cycle Unicode/Bijoy through `settings.update` and return the new snapshot.
#[tauri::command]
async fn quickbar_cycle_encoding() -> Result<QuickbarState, UiError> {
    #[cfg(windows)]
    {
        let mut client = connect().await?;
        let current = client
            .settings_get()
            .await
            .map_err(|e| map_client_error(&e))?;
        let next = match current.output_encoding {
            okkhor_ipc::settings::OutputEncoding::Unicode => {
                okkhor_ipc::settings::OutputEncoding::Bijoy
            }
            okkhor_ipc::settings::OutputEncoding::Bijoy => {
                okkhor_ipc::settings::OutputEncoding::Unicode
            }
        };
        let patch = okkhor_ipc::settings::SettingsPatch {
            output_encoding: Some(next),
            ..Default::default()
        };
        client
            .settings_update(&patch)
            .await
            .map_err(|e| map_client_error(&e))?;
        load_quickbar_state().await
    }
    #[cfg(not(windows))]
    {
        Err(UiError::daemon_unavailable())
    }
}

/// Toggle capture pause through `capture.set` and return the new snapshot.
#[tauri::command]
async fn quickbar_toggle_pause() -> Result<QuickbarState, UiError> {
    #[cfg(windows)]
    {
        let mut client = connect().await?;
        let status = client.status().await.map_err(|e| map_client_error(&e))?;
        client
            .set_capture(!status.paused)
            .await
            .map_err(|e| map_client_error(&e))?;
        load_quickbar_state().await
    }
    #[cfg(not(windows))]
    {
        Err(UiError::daemon_unavailable())
    }
}

/// The `main` window, recreated from config when it no longer exists.
///
/// Closing Settings used to destroy the window outright (no close handler),
/// after which every tray/quick-bar "Settings" click signalled a running UI
/// process whose main window was gone — the signal succeeded, the show did
/// nothing, and the error was swallowed. Close now hides (see the
/// `on_window_event` handler in `main`), and this recreation covers any
/// other path that can lose the window (crash, future destroy calls).
fn ensure_main_window(app: &AppHandle) -> Result<tauri::WebviewWindow, UiError> {
    if let Some(window) = app.get_webview_window("main") {
        return Ok(window);
    }
    let config = app
        .config()
        .app
        .windows
        .iter()
        .find(|window| window.label == "main")
        .cloned()
        .ok_or_else(UiError::internal)?;
    tauri::WebviewWindowBuilder::from_config(app, &config)
        .map_err(|_| UiError::internal())?
        .build()
        .map_err(|_| UiError::internal())
}

/// Show the main window and navigate it to `route`. The bar itself
/// never activates: only `main` is shown and focused here.
fn show_main_at(app: &AppHandle, route: &str) -> Result<(), UiError> {
    let recreated = app.get_webview_window("main").is_none();
    let main = ensure_main_window(app)?;
    // Show and navigate even if Windows refuses the focus request: the
    // foreground lock can reject `set_focus` from a no-activate window, and
    // failing here left the settings click doing nothing at all.
    let _ = main.show();
    let _ = main.unminimize();
    let _ = main.set_focus();
    // Tauri's show() can no-op for a window created hidden at startup (a
    // --quickbar launch); the native call is what actually makes it visible.
    #[cfg(windows)]
    if let Ok(hwnd) = main.hwnd() {
        okkhor_win::show_window_foreground(hwnd);
    }
    main.emit("okkhor:navigate", route)
        .map_err(|_| UiError::internal())?;
    if recreated {
        // A fresh window's webview registers its navigate listener during
        // page load; repeat once so the route lands even when the first
        // emit raced the listener.
        let app = app.clone();
        let route = route.to_owned();
        let _ = std::thread::Builder::new()
            .name("okkhor-navigate-retry".to_owned())
            .spawn(move || {
                std::thread::sleep(std::time::Duration::from_millis(600));
                let _ = app.emit("okkhor:navigate", route);
            });
    }
    Ok(())
}

/// Show the settings window and navigate it to `/settings`. The bar itself
/// never activates: only `main` is shown and focused here.
#[tauri::command]
async fn quickbar_open_settings(app: AppHandle) -> Result<(), UiError> {
    show_main_at(&app, "/settings")
}

/// Show the main window at the on-screen keyboard (`/keyboard`), same
/// pattern as [`quickbar_open_settings`].
#[tauri::command]
async fn quickbar_open_keyboard(app: AppHandle) -> Result<(), UiError> {
    show_main_at(&app, "/keyboard")
}

/// Best-effort persistence of the bar visibility flag.
#[cfg(windows)]
async fn persist_quickbar_visible(visible: bool) {
    if let Ok(mut client) = connect().await {
        let patch = okkhor_ipc::settings::SettingsPatch {
            quickbar_visible: Some(visible),
            ..Default::default()
        };
        let _ = client.settings_update(&patch).await;
    }
}

/// Hide the bar to the tray. The process (and its tray) stays alive; the tray
/// menu's "Show quick bar" signals this process back to visibility.
#[tauri::command]
async fn quickbar_hide(app: AppHandle) -> Result<(), UiError> {
    let Some(bar) = app.get_webview_window("quickbar") else {
        return Err(UiError::internal());
    };
    // The bar was shown with raw ShowWindow, so Tauri's visibility state can
    // still read "hidden" and make `bar.hide()` a no-op. Hide natively.
    #[cfg(windows)]
    if let Ok(hwnd) = bar.hwnd() {
        quickbar::native::hide(hwnd);
    }
    #[cfg(not(windows))]
    bar.hide().map_err(|_| UiError::internal())?;
    #[cfg(windows)]
    persist_quickbar_visible(false).await;
    Ok(())
}

/// Show the bar without activating it, restoring it to the primary monitor if
/// it was left off-screen (monitor change, resolution change).
#[tauri::command]
async fn quickbar_show(app: AppHandle) -> Result<(), UiError> {
    let Some(bar) = app.get_webview_window("quickbar") else {
        return Err(UiError::internal());
    };
    if !bar_is_on_screen(&bar) {
        place_quickbar_top_right(&bar);
    } else if let Ok(position) = bar.outer_position() {
        let clamped = clamp_bar_position(&bar, position);
        if clamped != position {
            let _ = bar.set_position(tauri::Position::Physical(clamped));
        }
    }
    #[cfg(windows)]
    show_bar_noactivate(&bar);
    #[cfg(not(windows))]
    bar.show().map_err(|_| UiError::internal())?;
    #[cfg(windows)]
    persist_quickbar_visible(true).await;
    Ok(())
}

/// Clamp a physical position so the whole bar stays on a monitor. The bar can
/// be dragged to an edge; this keeps every control reachable instead of
/// leaving the right buttons past the screen edge.
fn clamp_bar_position(
    bar: &tauri::WebviewWindow,
    position: tauri::PhysicalPosition<i32>,
) -> tauri::PhysicalPosition<i32> {
    let Ok(size) = bar.outer_size() else {
        return position;
    };
    let Ok(monitors) = bar.available_monitors() else {
        return position;
    };
    let right = i64::from(position.x) + i64::from(size.width);
    let bottom = i64::from(position.y) + i64::from(size.height);
    let mut best: Option<(&tauri::Monitor, i64)> = None;
    for monitor in &monitors {
        let origin = monitor.position();
        let monitor_size = monitor.size();
        let overlap_w = (right.min(i64::from(origin.x) + i64::from(monitor_size.width))
            - i64::from(position.x).max(i64::from(origin.x)))
        .max(0);
        let overlap_h = (bottom.min(i64::from(origin.y) + i64::from(monitor_size.height))
            - i64::from(position.y).max(i64::from(origin.y)))
        .max(0);
        let overlap = overlap_w * overlap_h;
        if best.is_none_or(|(_, best_overlap)| overlap > best_overlap) {
            best = Some((monitor, overlap));
        }
    }
    let Some((monitor, _)) = best else {
        return position;
    };
    let origin = monitor.position();
    let monitor_size = monitor.size();
    let max_x = (i64::from(origin.x) + i64::from(monitor_size.width))
        .saturating_sub(i64::from(size.width))
        .max(i64::from(origin.x));
    let max_y = (i64::from(origin.y) + i64::from(monitor_size.height))
        .saturating_sub(i64::from(size.height))
        .max(i64::from(origin.y));
    tauri::PhysicalPosition {
        x: i64::from(position.x).clamp(i64::from(origin.x), max_x) as i32,
        y: i64::from(position.y).clamp(i64::from(origin.y), max_y) as i32,
    }
}

/// True when at least the top-left corner of the bar lands on a monitor.
fn bar_is_on_screen(bar: &tauri::WebviewWindow) -> bool {
    let Ok(position) = bar.outer_position() else {
        return false;
    };
    let Ok(monitors) = bar.available_monitors() else {
        return false;
    };
    monitors.iter().any(|monitor| {
        let origin = monitor.position();
        let size = monitor.size();
        let x = i64::from(position.x);
        let y = i64::from(position.y);
        x >= i64::from(origin.x)
            && x < i64::from(origin.x) + i64::from(size.width)
            && y >= i64::from(origin.y)
            && y < i64::from(origin.y) + i64::from(size.height)
    })
}

/// Persist the bar's current physical position after a drag.
#[tauri::command]
async fn quickbar_save_position(app: AppHandle) -> Result<(), UiError> {
    let Some(bar) = app.get_webview_window("quickbar") else {
        return Err(UiError::internal());
    };
    let position = bar.outer_position().map_err(|_| UiError::internal())?;
    let position = clamp_bar_position(&bar, position);
    let _ = bar.set_position(tauri::Position::Physical(position));
    #[cfg(windows)]
    {
        if let Ok(mut client) = connect().await {
            let patch = okkhor_ipc::settings::SettingsPatch {
                quickbar_x: Some(Some(position.x)),
                quickbar_y: Some(Some(position.y)),
                ..Default::default()
            };
            let _ = client.settings_update(&patch).await;
        }
    }
    let _ = position;
    Ok(())
}

/// Quit Okkhor from the bar: ask the daemon to exit cleanly, wait for it, force
/// it down if the pipe still answers, then terminate this UI process.
///
/// The engine is spawned detached, so a failed IPC call used to leave the
/// daemon (and its tray icon) running while only the bar disappeared. An
/// explicit Exit must leave nothing behind.
#[tauri::command]
async fn quickbar_quit(app: AppHandle) -> Result<(), UiError> {
    #[cfg(windows)]
    {
        if let Ok(mut client) = connect().await {
            let _ = client.shutdown().await;
        }
        // The daemon stops its hook, tray, and IPC server before exiting. Wait
        // for the pipe to stop answering, up to ~2.5 s.
        let mut gone = false;
        for _ in 0..25 {
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
            if connect().await.is_err() {
                gone = true;
                break;
            }
        }
        if !gone {
            force_quit_engine();
        }
    }
    app.exit(0);
    Ok(())
}

/// Last resort for an unresponsive daemon: terminate the engine process.
#[cfg(windows)]
fn force_quit_engine() {
    let mut command = std::process::Command::new("taskkill");
    command.args(["/IM", "okkhor-engine.exe", "/F"]);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt as _;
        command.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
    }
    let _ = command.status();
}

/// --- Self-update ---------------------------------------------------------
///
/// Checks GitHub Releases for a newer build and, on the installer's track,
/// downloads + verifies + runs it. User data (settings, learned words,
/// models) lives under `%LOCALAPPDATA%\Okkhor` (`data\learning.bin`,
/// `data\words.bin`, `settings.json`), which neither the installer nor this
/// code ever deletes: an update must never reset months of learning.
/// Network use happens only from these two explicit user actions, never on
/// the typing path and never automatically at startup.
const UPDATE_REPO_API: &str = "https://api.github.com/repos/Atik203/okkhor/releases/latest";

#[derive(Debug, Clone, serde::Serialize)]
pub struct UpdateAsset {
    pub name: String,
    pub size: u64,
    pub url: String,
}

#[derive(Debug, Clone, serde::Serialize)]
pub struct UpdateInfo {
    pub current_version: String,
    pub latest_version: String,
    pub update_available: bool,
    pub name: String,
    pub published_at: String,
    pub html_url: String,
    pub body: String,
    pub installer: Option<UpdateAsset>,
    pub portable: Option<UpdateAsset>,
    /// App-only variants (no model containers) for users who already have
    /// the models installed: a fraction of the download size.
    pub installer_app: Option<UpdateAsset>,
    pub portable_app: Option<UpdateAsset>,
    pub models_present: bool,
    /// `"installer"` when running from the per-user install directory,
    /// otherwise `"portable"`.
    pub install_kind: String,
}

#[derive(Debug, Clone, serde::Serialize)]
#[serde(rename_all = "camelCase")]
struct UpdateProgress {
    downloaded: u64,
    total: u64,
}

fn parse_version(text: &str) -> Option<(u32, u32, u32)> {
    let numeric = text
        .trim()
        .trim_start_matches('v')
        .split('-')
        .next()
        .unwrap_or("");
    let mut parts = numeric.split('.');
    let major: u32 = parts.next()?.parse().ok()?;
    let minor: u32 = parts.next().unwrap_or("0").parse().unwrap_or(0);
    let patch: u32 = parts.next().unwrap_or("0").parse().unwrap_or(0);
    Some((major, minor, patch))
}

fn install_kind() -> &'static str {
    if let Ok(exe) = std::env::current_exe() {
        let path = exe.to_string_lossy().to_lowercase();
        if path.contains("\\programs\\okkhor\\") {
            return "installer";
        }
    }
    "portable"
}

fn curl_command() -> std::process::Command {
    let mut command = std::process::Command::new("curl.exe");
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt as _;
        command.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
    }
    command
}

fn update_error() -> UiError {
    UiError::new(
        "update_unavailable",
        "Could not reach the update server. Check your connection and try again.",
    )
}

fn fetch_latest_release() -> Result<serde_json::Value, UiError> {
    let user_agent = format!("Okkhor/{}", env!("CARGO_PKG_VERSION"));
    let output = curl_command()
        .args([
            "-fsSL",
            "--max-time",
            "30",
            "-H",
            "Accept: application/vnd.github+json",
            "-H",
            &format!("User-Agent: {user_agent}"),
            UPDATE_REPO_API,
        ])
        .output()
        .map_err(|_| update_error())?;
    if !output.status.success() {
        return Err(update_error());
    }
    serde_json::from_slice(&output.stdout).map_err(|_| update_error())
}

fn asset_from(value: &serde_json::Value) -> Option<UpdateAsset> {
    Some(UpdateAsset {
        name: value.get("name")?.as_str()?.to_owned(),
        size: value.get("size")?.as_u64()?,
        url: value.get("browser_download_url")?.as_str()?.to_owned(),
    })
}

fn parse_release(value: &serde_json::Value) -> Result<UpdateInfo, UiError> {
    let tag = value
        .get("tag_name")
        .and_then(|item| item.as_str())
        .ok_or_else(update_error)?;
    let latest_version = tag.trim_start_matches('v').to_owned();
    let current = env!("CARGO_PKG_VERSION").to_owned();
    let update_available = match (parse_version(&current), parse_version(&latest_version)) {
        (Some(here), Some(there)) => there > here,
        _ => latest_version != current,
    };
    let assets = value
        .get("assets")
        .and_then(|item| item.as_array())
        .cloned()
        .unwrap_or_default();
    let pick = |suffix: &str| {
        assets
            .iter()
            .find(|asset| {
                asset
                    .get("name")
                    .and_then(|name| name.as_str())
                    .is_some_and(|name| name.ends_with(suffix))
            })
            .and_then(asset_from)
    };
    Ok(UpdateInfo {
        current_version: current,
        latest_version,
        update_available,
        name: value
            .get("name")
            .and_then(|item| item.as_str())
            .unwrap_or("")
            .to_owned(),
        published_at: value
            .get("published_at")
            .and_then(|item| item.as_str())
            .unwrap_or("")
            .to_owned(),
        html_url: value
            .get("html_url")
            .and_then(|item| item.as_str())
            .unwrap_or("https://github.com/Atik203/okkhor/releases")
            .to_owned(),
        body: value
            .get("body")
            .and_then(|item| item.as_str())
            .unwrap_or("")
            .to_owned(),
        installer: pick("-win64-setup.exe"),
        portable: pick("-win64-portable.zip"),
        installer_app: pick("-win64-setup-app.exe"),
        portable_app: pick("-win64-portable-app.zip"),
        models_present: models_present(),
        install_kind: install_kind().to_owned(),
    })
}

/// Whether both next-word containers are already on this machine (installer:
/// the data home; portable: the bundled `data\models` folder). Only then is
/// the app-only download safe — it never deletes existing models.
fn models_present() -> bool {
    let dir = if install_kind() == "installer" {
        std::env::var_os("LOCALAPPDATA")
            .map(std::path::PathBuf::from)
            .map(|base| base.join("Okkhor").join("data").join("models"))
    } else {
        std::env::current_exe()
            .ok()
            .and_then(|exe| exe.parent().map(|root| root.join("data").join("models")))
    };
    let Some(dir) = dir else {
        return false;
    };
    ["onet-bn-i8.oknm", "onet-en-i8.oknm"]
        .iter()
        .all(|name| dir.join(name).metadata().is_ok_and(|m| m.len() > 1_000_000))
}

/// Choose the download asset: app-only when the models are already here,
/// the full all-in-one asset otherwise.
fn pick_asset(info: &UpdateInfo) -> Option<UpdateAsset> {
    if info.install_kind == "installer" {
        if info.models_present && info.installer_app.is_some() {
            return info.installer_app.clone();
        }
        info.installer.clone()
    } else if info.models_present && info.portable_app.is_some() {
        info.portable_app.clone()
    } else {
        info.portable.clone()
    }
}

/// Download one release asset with `curl.exe`, reporting progress through the
/// `okkhor:update-progress` event. Runs on a blocking thread.
fn download_asset(
    app: &AppHandle,
    url: &str,
    destination: &std::path::Path,
    total: u64,
) -> Result<(), UiError> {
    if let Some(parent) = destination.parent() {
        std::fs::create_dir_all(parent).map_err(|_| update_error())?;
    }
    let mut child = curl_command()
        .args(["-fsSL", "--connect-timeout", "20", "-o"])
        .arg(destination)
        .arg(url)
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .map_err(|_| update_error())?;
    loop {
        match child.try_wait().map_err(|_| update_error())? {
            Some(status) => {
                if status.success() {
                    let _ = app.emit(
                        "okkhor:update-progress",
                        UpdateProgress {
                            downloaded: total,
                            total,
                        },
                    );
                    return Ok(());
                }
                return Err(update_error());
            }
            None => {
                let downloaded = std::fs::metadata(destination).map_or(0, |m| m.len());
                let _ = app.emit(
                    "okkhor:update-progress",
                    UpdateProgress { downloaded, total },
                );
                std::thread::sleep(std::time::Duration::from_millis(400));
            }
        }
    }
}

fn sha256_of_file(path: &std::path::Path) -> Result<String, UiError> {
    use sha2::{Digest, Sha256};
    let mut file = std::fs::File::open(path).map_err(|_| update_error())?;
    let mut hasher = Sha256::new();
    let mut buffer = [0u8; 65536];
    loop {
        use std::io::Read as _;
        let read = file.read(&mut buffer).map_err(|_| update_error())?;
        if read == 0 {
            break;
        }
        hasher.update(&buffer[..read]);
    }
    Ok(format!("{:x}", hasher.finalize()))
}

fn fetch_checksums(sums_url: &str) -> Result<String, UiError> {
    let output = curl_command()
        .args(["-fsSL", "--max-time", "30", sums_url])
        .output()
        .map_err(|_| update_error())?;
    if !output.status.success() {
        return Err(update_error());
    }
    Ok(String::from_utf8_lossy(&output.stdout).into_owned())
}

/// Check GitHub Releases for a newer Okkhor build.
#[tauri::command]
async fn check_update() -> Result<UpdateInfo, UiError> {
    let value = tauri::async_runtime::spawn_blocking(fetch_latest_release)
        .await
        .map_err(|_| update_error())??;
    parse_release(&value)
}

/// Download the matching asset, verify its SHA-256 against the release
/// checksums, then (installer track) shut the daemon down cleanly and run
/// the setup. Settings, learned words and models are never touched.
#[tauri::command]
async fn install_update(app: AppHandle) -> Result<String, UiError> {
    #[cfg(windows)]
    {
        let app2 = app.clone();
        tauri::async_runtime::spawn_blocking(move || install_update_blocking(&app2))
            .await
            .map_err(|_| update_error())?
    }
    #[cfg(not(windows))]
    {
        let _ = app;
        Err(UiError::internal())
    }
}

#[cfg(windows)]
fn install_update_blocking(app: &AppHandle) -> Result<String, UiError> {
    let release = fetch_latest_release()?;
    let info = parse_release(&release)?;
    if !info.update_available {
        return Ok("Already up to date.".to_owned());
    }
    let kind = info.install_kind.clone();
    let asset = pick_asset(&info).ok_or_else(update_error)?;
    let app_only = asset.name.contains("-app.");
    let sums_asset = release
        .get("assets")
        .and_then(|item| item.as_array())
        .and_then(|assets| {
            assets
                .iter()
                .find(|item| {
                    item.get("name")
                        .and_then(|name| name.as_str())
                        .is_some_and(|name| name.starts_with("SHA256SUMS"))
                })
                .and_then(asset_from)
        })
        .ok_or_else(update_error)?;

    let base = std::env::var_os("LOCALAPPDATA")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(std::env::temp_dir)
        .join("Okkhor")
        .join("updates");
    let destination = base.join(&asset.name);
    download_asset(app, &asset.url, &destination, asset.size)?;

    let sums = fetch_checksums(&sums_asset.url)?;
    let expected = sums
        .lines()
        .find_map(|line| {
            let mut fields = line.split_whitespace();
            let hash = fields.next()?;
            let name = fields.next()?.trim_start_matches('*');
            name.eq_ignore_ascii_case(&asset.name)
                .then(|| hash.to_owned())
        })
        .ok_or_else(update_error)?;
    if !sha256_of_file(&destination)?.eq_ignore_ascii_case(&expected) {
        let _ = std::fs::remove_file(&destination);
        return Err(UiError::new(
            "update_verify_failed",
            "Downloaded file failed its checksum. It was deleted; try again.",
        ));
    }

    if kind == "portable" {
        // Self-update a portable folder: extract beside the data home, then a
        // detached swap script waits for this process (and the engine) to
        // exit, copies the new files over the folder, and restarts Okkhor.
        // An app-only zip has no models inside, so bundled models survive.
        let root = std::env::current_exe()
            .ok()
            .and_then(|exe| exe.parent().map(|path| path.to_path_buf()))
            .ok_or_else(update_error)?;
        let staging = base.join("extracted");
        let _ = std::fs::remove_dir_all(&staging);
        std::fs::create_dir_all(&staging).map_err(|_| update_error())?;
        {
            use std::os::windows::process::CommandExt as _;
            let status = std::process::Command::new("tar.exe")
                .args(["-xf"])
                .arg(&destination)
                .arg("-C")
                .arg(&staging)
                .creation_flags(0x0800_0000) // CREATE_NO_WINDOW
                .status()
                .map_err(|_| update_error())?;
            if !status.success() {
                let _ = std::fs::remove_dir_all(&staging);
                return Err(update_error());
            }
        }
        let script_path = base.join("swap-update.ps1");
        let script: &str =
            "param([string]$Staging,[string]$Root,[switch]$KeepModels)\n\
             Start-Sleep -Seconds 1\n\
             $engine = Join-Path $Root 'bin\\okkhor-engine.exe'\n\
             if (Test-Path $engine) { & $engine shutdown 2>$null }\n\
             for ($i = 0; $i -lt 60; $i++) { if (-not (Get-Process Okkhor,okkhor-engine -ErrorAction SilentlyContinue)) { break }; Start-Sleep -Milliseconds 250 }\n\
             Get-ChildItem -LiteralPath $Staging -Force | ForEach-Object {\n\
               if ($KeepModels -and $_.Name -eq 'data') {\n\
                 Get-ChildItem -LiteralPath $_.FullName -Force | Where-Object Name -ne 'models' | Copy-Item -Recurse -Force -Destination (Join-Path $Root 'data')\n\
               } else {\n\
                 Copy-Item -LiteralPath $_.FullName -Destination $Root -Recurse -Force\n\
               }\n\
             }\n\
             Remove-Item -Recurse -Force -LiteralPath $Staging -ErrorAction SilentlyContinue\n\
             Start-Process (Join-Path $Root 'Okkhor.exe') -ArgumentList '--quickbar'\n\
             Remove-Item -LiteralPath $PSCommandPath -Force -ErrorAction SilentlyContinue\n";
        std::fs::write(&script_path, script).map_err(|_| update_error())?;
        {
            use std::os::windows::process::CommandExt as _;
            let mut command = std::process::Command::new("powershell.exe");
            command
                .args([
                    "-NoProfile",
                    "-WindowStyle",
                    "Hidden",
                    "-ExecutionPolicy",
                    "Bypass",
                    "-File",
                ])
                .arg(&script_path)
                .args([
                    "-Staging",
                    &staging.to_string_lossy(),
                    "-Root",
                    &root.to_string_lossy(),
                ])
                .creation_flags(0x0800_0000); // CREATE_NO_WINDOW
            if app_only {
                command.arg("-KeepModels");
            }
            command.spawn().map_err(|_| update_error())?;
        }
        app.exit(0);
        return Ok(
            "Downloaded and verified. Okkhor will close, update itself, and \
             restart. Your words and learning stay on this PC."
                .to_owned(),
        );
    }

    // Installer track: stop the resident engine cleanly (it flushes learning
    // on shutdown), then run setup and leave. The installer overwrites the
    // program files and the models; it never deletes the data home.
    let shutdown = async {
        if let Ok(mut client) = connect().await {
            let _ = client.shutdown().await;
        }
    };
    tauri::async_runtime::block_on(shutdown);
    std::thread::sleep(std::time::Duration::from_millis(600));
    {
        use std::os::windows::process::CommandExt as _;
        std::process::Command::new(&destination)
            .args([
                "/VERYSILENT",
                "/SUPPRESSMSGBOXES",
                "/NORESTART",
                "/CLOSEAPPLICATIONS",
            ])
            .creation_flags(0x0800_0000) // CREATE_NO_WINDOW
            .spawn()
            .map_err(|_| update_error())?;
    }
    app.exit(0);
    Ok("Updating… Okkhor will close and the installer will open.".to_owned())
}

#[cfg(test)]
mod update_tests {
    use super::{parse_release, parse_version, pick_asset};

    fn fake_release() -> serde_json::Value {
        serde_json::json!({
            "tag_name": "v9.9.9",
            "name": "Okkhor 9.9.9",
            "published_at": "2026-12-10T00:00:00Z",
            "html_url": "https://example.invalid/r",
            "body": "",
            "assets": [
                {"name": "Okkhor-9.9.9-win64-setup.exe", "size": 300, "browser_download_url": "https://example.invalid/full.exe"},
                {"name": "Okkhor-9.9.9-win64-setup-app.exe", "size": 30, "browser_download_url": "https://example.invalid/app.exe"},
                {"name": "Okkhor-9.9.9-win64-portable.zip", "size": 310, "browser_download_url": "https://example.invalid/full.zip"},
                {"name": "Okkhor-9.9.9-win64-portable-app.zip", "size": 35, "browser_download_url": "https://example.invalid/app.zip"}
            ]
        })
    }

    #[test]
    fn app_only_assets_are_preferred_when_models_present() {
        let mut info = parse_release(&fake_release()).expect("parses");
        assert!(info.installer.is_some() && info.installer_app.is_some());
        // Test binaries run from a non-install directory: portable track.
        info.install_kind = "installer".to_owned();
        info.models_present = true;
        assert_eq!(
            pick_asset(&info).expect("asset").name,
            "Okkhor-9.9.9-win64-setup-app.exe"
        );
        info.models_present = false;
        assert_eq!(
            pick_asset(&info).expect("asset").name,
            "Okkhor-9.9.9-win64-setup.exe"
        );
        info.install_kind = "portable".to_owned();
        info.models_present = true;
        assert_eq!(
            pick_asset(&info).expect("asset").name,
            "Okkhor-9.9.9-win64-portable-app.zip"
        );
    }

    #[test]
    fn versions_parse_and_compare() {
        assert_eq!(parse_version("v1.2.3"), Some((1, 2, 3)));
        assert_eq!(parse_version("1.0.0"), Some((1, 0, 0)));
        assert_eq!(parse_version("v0.10.0"), Some((0, 10, 0)));
        assert!(parse_version("v1.2.3-alpha") == Some((1, 2, 3)));
        assert!(parse_version("1.0.0") > parse_version("0.10.0"));
        assert!(parse_version("junk").is_none());
    }
}

/// Render roman text as Bangla candidates for the add-word panel.
#[tauri::command]
async fn ipc_words_preview(roman: String) -> Result<Vec<String>, UiError> {
    #[cfg(windows)]
    {
        let mut client = connect().await?;
        client
            .words_preview(&roman)
            .await
            .map_err(|error| map_client_error(&error))
    }
    #[cfg(not(windows))]
    {
        let _ = roman;
        Err(UiError::daemon_unavailable())
    }
}

/// Show the add-word panel just below the bar, growing out like a tray.
#[tauri::command]
async fn quickadd_open(app: AppHandle) -> Result<(), UiError> {
    let panel = app
        .get_webview_window("quickadd")
        .ok_or_else(UiError::internal)?;
    let scale = panel.scale_factor().unwrap_or(1.0);
    let (x, y, width) = if let Some(bar) = app.get_webview_window("quickbar") {
        let position = bar
            .outer_position()
            .unwrap_or(tauri::PhysicalPosition::new(0, 0));
        let size = bar.outer_size().unwrap_or(tauri::PhysicalSize::new(
            (340.0 * scale) as u32,
            (52.0 * scale) as u32,
        ));
        (
            position.x,
            position.y + size.height as i32 + (6.0 * scale).round() as i32,
            size.width,
        )
    } else {
        (
            (340.0 * scale).round() as i32,
            (120.0 * scale).round() as i32,
            (340.0 * scale).round() as u32,
        )
    };
    let target = (132.0 * scale).round().max(1.0) as u32;
    let _ = panel.set_position(tauri::PhysicalPosition::new(x, y));
    let _ = panel.set_size(tauri::PhysicalSize::new(width, 1));
    let _ = panel.show();
    for step in 1..=10u32 {
        let height = (u64::from(target) * u64::from(step) / 10) as u32;
        let _ = panel.set_size(tauri::PhysicalSize::new(width, height.max(1)));
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    let _ = panel.set_focus();
    let _ = panel.emit("okkhor:quickadd-focus", ());
    Ok(())
}

/// Collapse the panel back into the bar and hide it.
#[tauri::command]
async fn quickadd_close(app: AppHandle) -> Result<(), UiError> {
    let Some(panel) = app.get_webview_window("quickadd") else {
        return Ok(());
    };
    let scale = panel.scale_factor().unwrap_or(1.0);
    let size = panel.outer_size().unwrap_or(tauri::PhysicalSize::new(
        (340.0 * scale) as u32,
        (132.0 * scale) as u32,
    ));
    for step in (0..=10u32).rev() {
        let height = (u64::from(size.height) * u64::from(step) / 10) as u32;
        let _ = panel.set_size(tauri::PhysicalSize::new(size.width, height.max(1)));
        tokio::time::sleep(std::time::Duration::from_millis(9)).await;
    }
    let _ = panel.hide();
    Ok(())
}
/// Resize the bar window. The resize always applies locally; persisting
/// `quickbar_collapsed` is best-effort so the orb still works while the
/// daemon is down (shell stays read-only, chrome stays local).
#[tauri::command]
async fn quickbar_collapse(app: AppHandle) -> Result<QuickbarState, UiError> {
    set_quickbar_collapsed(&app, true).await
}

/// Restore the bar window to the full pill. See [`quickbar_collapse`].
#[tauri::command]
async fn quickbar_expand(app: AppHandle) -> Result<QuickbarState, UiError> {
    set_quickbar_collapsed(&app, false).await
}

async fn set_quickbar_collapsed(
    app: &AppHandle,
    collapsed: bool,
) -> Result<QuickbarState, UiError> {
    let Some(bar) = app.get_webview_window("quickbar") else {
        return Err(UiError::internal());
    };
    let (w, h) = if collapsed {
        (quickbar::ORB_LOGICAL, quickbar::ORB_LOGICAL)
    } else {
        (quickbar::QUICKBAR_LOGICAL_W, quickbar::QUICKBAR_LOGICAL_H)
    };
    bar.set_size(tauri::LogicalSize {
        width: f64::from(w),
        height: f64::from(h),
    })
    .map_err(|_| UiError::internal())?;
    #[cfg(windows)]
    {
        // Resize preserves the ex-styles, but re-assert them as cheap
        // insurance: the bar must never become activatable.
        if let Ok(hwnd) = bar.hwnd() {
            quickbar::native::apply_noactivate(hwnd);
        }
        // Re-apply the collapsed size's position? No: keep the user's drag
        // position; only persist the chrome flag when the daemon is up.
        let patch = okkhor_ipc::settings::SettingsPatch {
            quickbar_collapsed: Some(collapsed),
            ..Default::default()
        };
        if let Ok(mut client) = connect().await {
            if let Ok(settings) = client
                .settings_update(&patch)
                .await
                .map_err(|e| map_client_error(&e))
            {
                // Window resize already applied; report the persisted truth.
                if let Ok(mut refreshed) = connect().await {
                    if let Ok(status) = refreshed.status().await {
                        return Ok(QuickbarState {
                            input_mode: status.input_mode,
                            output_encoding: status.output_encoding,
                            paused: status.paused,
                            available: true,
                            collapsed: settings.quickbar_collapsed,
                            opacity: settings.quickbar_opacity,
                            visible: settings.quickbar_visible,
                            x: settings.quickbar_x,
                            y: settings.quickbar_y,
                        });
                    }
                }
            }
        }
        // Daemon down: the resize above still stands; report local truth.
        // Opacity falls back to the contract default — the bar keeps the CSS
        // value it already renders (follow-up: return last-known opacity).
        Ok(QuickbarState::unavailable(collapsed, 0.9))
    }
    #[cfg(not(windows))]
    {
        let _ = collapsed;
        Err(UiError::daemon_unavailable())
    }
}

/// Place the bar top-right of the primary monitor (falling back to its
/// current monitor), scaling the logical size by the monitor's scale factor
/// so 100/150/200% DPI all hug the corner.
fn place_quickbar_top_right(window: &tauri::WebviewWindow) {
    let monitor = window
        .primary_monitor()
        .ok()
        .flatten()
        .or_else(|| window.current_monitor().ok().flatten());
    if let Some(monitor) = monitor {
        let origin = monitor.position();
        let size = monitor.size();
        let (x, y) = quickbar::quickbar_top_right_physical(
            (origin.x, origin.y),
            (size.width, size.height),
            (quickbar::QUICKBAR_LOGICAL_W, quickbar::QUICKBAR_LOGICAL_H),
            monitor.scale_factor(),
            quickbar::EDGE_MARGIN_LOGICAL,
        );
        let _ = window.set_position(tauri::Position::Physical(tauri::PhysicalPosition { x, y }));
    }
}

/// Show the bar without ever activating it. Callers must have applied
/// [`quickbar::native::apply_noactivate`] and positioned the window first;
/// this only flips visibility, so no frame can show before the styles land.
#[cfg(windows)]
fn show_bar_noactivate(bar: &tauri::WebviewWindow) {
    if let Ok(hwnd) = bar.hwnd() {
        quickbar::native::apply_noactivate(hwnd);
        quickbar::native::show_noactivate(hwnd);
    }
}

/// Apply the persisted collapsed size to a still-hidden bar (normal-launch
/// path), keeping the setup-time position.
fn apply_bar_chrome(bar: &tauri::WebviewWindow, collapsed: bool) {
    let (w, h) = if collapsed {
        (quickbar::ORB_LOGICAL, quickbar::ORB_LOGICAL)
    } else {
        (quickbar::QUICKBAR_LOGICAL_W, quickbar::QUICKBAR_LOGICAL_H)
    };
    let _ = bar.set_size(tauri::LogicalSize {
        width: f64::from(w),
        height: f64::from(h),
    });
}

fn main() {
    // One UI process owns both windows. A second launch (tray Settings, a
    // desktop shortcut, or `daemon --ui`) wakes the existing process instead
    // of opening another window.
    #[cfg(windows)]
    let _single_instance = {
        use okkhor_win::{SingleInstance, SingleInstanceError};
        match SingleInstance::acquire("Local\\Okkhor.UI") {
            Ok(guard) => Some(guard),
            Err(SingleInstanceError::AlreadyRunning) => {
                let args: Vec<String> = std::env::args().collect();
                // Retry briefly: the running process may still be creating
                // its listener (fresh start), and an auto-reset event signal
                // sent before the object exists is simply lost.
                for _ in 0..20 {
                    let signalled = if quickbar::is_quickbar_launch(&args) {
                        okkhor_win::signal_quickbar_show()
                    } else {
                        okkhor_win::signal_settings_show()
                    };
                    if signalled {
                        break;
                    }
                    std::thread::sleep(std::time::Duration::from_millis(100));
                }
                return;
            }
            Err(_) => None,
        }
    };

    tauri::Builder::default()
        .on_window_event(|window, event| {
            // Closing Settings hides it instead of destroying the window.
            // The process stays alive for the quick bar and tray; destroying
            // `main` left every later tray/quick-bar Settings click
            // signalling a window that no longer existed.
            if window.label() == "main" {
                if let tauri::WindowEvent::CloseRequested { api, .. } = event {
                    api.prevent_close();
                    let _ = window.hide();
                }
            }
        })
        .setup(|app| {
            // Both windows start `visible: false` in `tauri.conf.json`, so no
            // frame can show — and no window can activate — before its styles
            // are applied below. Exactly one show path runs per launch.
            let args: Vec<String> = std::env::args().collect();
            let bar_only = quickbar::is_quickbar_launch(&args);
            // Show listeners first: a tray click in the first moments after
            // launch must find a waiter, not race an auto-reset event that
            // nobody has created yet (the intermittent "Settings does not
            // open" bug).
            #[cfg(windows)]
            {
                let handle = app.handle().clone();
                let _ = okkhor_win::spawn_quickbar_show_listener(move || {
                    let _ = handle.emit("okkhor:quickbar-show", ());
                });
                let handle = app.handle().clone();
                let _ = okkhor_win::spawn_settings_show_listener(move || {
                    let _ = show_main_at(&handle, "/settings");
                });
                // Zero-config fonts (ADR 0014): install the bundled Bengali
                // fonts for this user once in the background. Idempotent, no
                // admin, and off the typing/UI path.
                let _ = std::thread::Builder::new()
                    .name("okkhor-fonts".to_owned())
                    .spawn(|| {
                        let _ = install_all_staged_fonts();
                    });
            }
            if bar_only {
                // Bar-only launch: style + position first, then show the bar
                // without activating. `main` is never shown.
                if let Some(bar) = app.get_webview_window("quickbar") {
                    place_quickbar_top_right(&bar);
                    #[cfg(windows)]
                    show_bar_noactivate(&bar);
                    #[cfg(not(windows))]
                    {
                        let _ = bar.show();
                    }
                }
                // The saved drag position (if any) arrives after the settings
                // round trip; apply it without hiding the bar again.
                #[cfg(windows)]
                {
                    let handle = app.handle().clone();
                    tauri::async_runtime::spawn(async move {
                        let state = load_quickbar_state().await.ok();
                        let saved = state.as_ref().and_then(|s| s.x.zip(s.y));
                        if let (Some((x, y)), Some(bar)) =
                            (saved, handle.get_webview_window("quickbar"))
                        {
                            let _ = bar.set_position(tauri::Position::Physical(
                                tauri::PhysicalPosition { x, y },
                            ));
                        }
                    });
                }
            } else {
                // Settings launch: `main` shows and focuses normally. The
                // native foreground call matters here too: Tauri's show()
                // can no-op for a window created hidden at startup.
                if let Some(main) = app.get_webview_window("main") {
                    let _ = main.unminimize();
                    let _ = main.show();
                    #[cfg(windows)]
                    if let Ok(hwnd) = main.hwnd() {
                        okkhor_win::show_window_foreground(hwnd);
                    }
                    let _ = main.set_focus();
                }
                // … and the bar follows the `quickbar_visible` setting,
                // resolved asynchronously once the settings load.
                // (Windows-only: `load_quickbar_state` needs the IPC client.)
                #[cfg(windows)]
                {
                    let handle = app.handle().clone();
                    tauri::async_runtime::spawn(async move {
                        let state = load_quickbar_state().await.ok();
                        if let Some(bar) = handle.get_webview_window("quickbar") {
                            let collapsed = state.as_ref().is_some_and(|s| s.collapsed);
                            // A dragged position wins when it is still on a
                            // monitor; otherwise hug the top-right corner.
                            // Apply it even while hidden so the tray show path
                            // never reveals the Tauri default cascade position.
                            let saved = state.as_ref().and_then(|s| s.x.zip(s.y));
                            if let Some((x, y)) = saved {
                                let _ = bar.set_position(tauri::Position::Physical(
                                    tauri::PhysicalPosition { x, y },
                                ));
                                // Do not clamp here: the saved width is applied
                                // by the bar page just after mount, and
                                // clamping with the default 460px width would
                                // shift a legitimately wider saved position.
                            }
                            if saved.is_none() || !bar_is_on_screen(&bar) {
                                place_quickbar_top_right(&bar);
                            }
                            apply_bar_chrome(&bar, collapsed);
                            if state.as_ref().is_some_and(|s| s.visible) {
                                show_bar_noactivate(&bar);
                            }
                        }
                    });
                }
            }
            // The quick bar can be hidden to the tray while this process keeps
            // running. The daemon signals a session-local event; forward it to
            // the bar webview, which shows itself no-activate on receipt.
            {
                let handle = app.handle().clone();
                let _ = okkhor_win::spawn_state_change_listener(move || {
                    let _ = handle.emit("okkhor:state-changed", ());
                });
            }
            Ok(())
        })
        .invoke_handler(tauri::generate_handler![
            daemon_ensure,
            ipc_status,
            ipc_get_settings,
            ipc_update_settings,
            ipc_ai_status,
            ipc_ai_complete,
            ipc_ai_poll,
            ipc_ai_cancel,
            ipc_list_layouts,
            ipc_insert_text,
            ipc_set_paused,
            ipc_list_words,
            ipc_add_word,
            ipc_add_last_word,
            ipc_remove_word,
            ipc_import_words,
            ipc_export_words,
            quickbar_state,
            quickbar_toggle_mode,
            quickbar_cycle_encoding,
            quickbar_toggle_pause,
            quickbar_open_settings,
            quickbar_open_keyboard,
            quickbar_collapse,
            quickbar_expand,
            quickbar_hide,
            quickbar_show,
            quickbar_save_position,
            quickadd_open,
            quickadd_close,
            ipc_words_preview,
            fonts_status,
            fonts_install,
            fonts_uninstall,
            quickbar_quit,
            check_update,
            install_update
        ])
        .run(tauri::generate_context!())
        .expect("error while running Okkhor settings UI");
}
