//! Read-only file mapping for large model containers.
//!
//! Mapping instead of reading keeps untouched pages on disk: a resident
//! daemon should not commit several hundred megabytes of model bytes at
//! startup. The mapping is process-lifetime by design (it is never unmapped);
//! the daemon loads its models once and holds them for its whole life.

use std::fs::File;
use std::os::windows::io::AsRawHandle;
use std::path::Path;

use windows::Win32::Foundation::HANDLE;
use windows::Win32::System::Memory::{
    CreateFileMappingW, FILE_MAP_READ, MapViewOfFile, PAGE_READONLY,
};

/// Failure to map a model file.
#[derive(Debug, thiserror::Error)]
pub enum FileMapError {
    #[error("could not open the model file")]
    Open,
    #[error("could not map the model file (code {0})")]
    Win32(i32),
    #[error("the model file is empty")]
    Empty,
}

/// Map `path` read-only and return its bytes as a process-lifetime slice.
///
/// The mapping handle is intentionally leaked: the returned slice borrows from
/// it, and the daemon holds models for its whole life. Callers must not write
/// through the slice (the mapping is read-only) and must not expect it to be
/// freed.
pub fn map_file_readonly(path: &Path) -> Result<&'static [u8], FileMapError> {
    let file = File::open(path).map_err(|_| FileMapError::Open)?;
    let size = file.metadata().map_err(|_| FileMapError::Open)?.len();
    if size == 0 {
        return Err(FileMapError::Empty);
    }
    let handle = HANDLE(file.as_raw_handle());
    // SAFETY: `handle` is a live read handle owned by `file`, which stays open
    // for the rest of this call; CreateFileMappingW only needs it during the
    // call because the mapping then keeps the file alive on its own.
    let mapping = unsafe { CreateFileMappingW(handle, None, PAGE_READONLY, 0, 0, None) }
        .map_err(|error| FileMapError::Win32(error.code().0))?;
    // SAFETY: `mapping` is a live read-only mapping; a zero byte count maps
    // the whole region, whose length is exactly the file size measured above.
    let view = unsafe { MapViewOfFile(mapping, FILE_MAP_READ, 0, 0, 0) };
    if view.Value.is_null() {
        return Err(FileMapError::Win32(0));
    }
    let length = usize::try_from(size).map_err(|_| FileMapError::Win32(0))?;
    // SAFETY: the view covers `length` readable bytes for the process life:
    // the mapping handle is intentionally leaked (never closed), so the view
    // can never be unmapped underneath the returned slice. `file` may drop:
    // the mapping keeps the underlying file object alive.
    let bytes = unsafe { std::slice::from_raw_parts(view.Value.cast::<u8>(), length) };
    Ok(bytes)
}
