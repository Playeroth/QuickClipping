use std::path::Path;
use thiserror::Error;

#[derive(Debug, Error)]
pub enum ClipboardError {
    #[error("File does not exist: {0}")]
    FileNotFound(String),
    #[error("Win32 clipboard error: {0}")]
    Win32(String),
}

/// Copies a file path to the Windows clipboard as `CF_HDROP` so the user can press `Ctrl+V`
/// directly in apps or File Explorer. Retries `OpenClipboard` up to 10×20ms on transient locks.
pub fn copy_file_to_clipboard(path: &Path) -> Result<(), ClipboardError> {
    let canonical = std::fs::canonicalize(path)
        .map_err(|_| ClipboardError::FileNotFound(path.to_string_lossy().to_string()))?;
    if !canonical.is_file() {
        return Err(ClipboardError::FileNotFound(
            path.to_string_lossy().to_string(),
        ));
    }

    // Strip Win32 extended-length prefix (`\\?\` / `\\?\UNC\`) so apps and File Explorer accept CF_HDROP cleanly
    let clean_path = crate::sys::strip_verbatim_prefix(&canonical);

    #[cfg(windows)]
    {
        use std::ffi::OsStr;
        use std::os::windows::ffi::OsStrExt;
        use std::thread;
        use std::time::Duration;
        use windows::Win32::Foundation::{GlobalFree, BOOL, HANDLE, HWND};
        use windows::Win32::System::DataExchange::{
            CloseClipboard, EmptyClipboard, OpenClipboard, SetClipboardData,
        };
        use windows::Win32::System::Memory::{
            GlobalAlloc, GlobalLock, GlobalUnlock, GMEM_MOVEABLE, GMEM_ZEROINIT,
        };
        use windows::Win32::UI::Shell::DROPFILES;

        const CF_HDROP: u32 = 15;

        let wide: Vec<u16> = OsStr::new(&clean_path)
            .encode_wide()
            .chain(std::iter::once(0)) // null terminate path
            .chain(std::iter::once(0)) // double-null terminate list
            .collect();

        let header_size = std::mem::size_of::<DROPFILES>();
        let total_bytes = header_size + wide.len() * std::mem::size_of::<u16>();

        unsafe {
            let hmem = GlobalAlloc(GMEM_MOVEABLE | GMEM_ZEROINIT, total_bytes)
                .map_err(|e| ClipboardError::Win32(format!("GlobalAlloc failed: {e}")))?;

            let ptr = GlobalLock(hmem);
            if ptr.is_null() {
                let _ = GlobalFree(hmem);
                return Err(ClipboardError::Win32("GlobalLock returned null".into()));
            }

            let dropfiles = ptr as *mut DROPFILES;
            (*dropfiles).pFiles = header_size as u32;
            (*dropfiles).fWide = BOOL(1);

            let dst = (ptr as *mut u8).add(header_size) as *mut u16;
            std::ptr::copy_nonoverlapping(wide.as_ptr(), dst, wide.len());
            let _ = GlobalUnlock(hmem);

            let mut opened = false;
            for _ in 0..10 {
                if OpenClipboard(HWND::default()).is_ok() {
                    opened = true;
                    break;
                }
                thread::sleep(Duration::from_millis(20));
            }
            if !opened {
                let _ = GlobalFree(hmem);
                return Err(ClipboardError::Win32(
                    "OpenClipboard failed after 10 retries".into(),
                ));
            }

            if let Err(e) = EmptyClipboard() {
                let _ = CloseClipboard();
                let _ = GlobalFree(hmem);
                return Err(ClipboardError::Win32(format!("EmptyClipboard failed: {e}")));
            }
            let res = SetClipboardData(CF_HDROP, HANDLE(hmem.0));
            let _ = CloseClipboard();

            if let Err(e) = res {
                let _ = GlobalFree(hmem);
                return Err(ClipboardError::Win32(format!("SetClipboardData failed: {e}")));
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_copy_missing_file_returns_not_found() {
        let res = copy_file_to_clipboard(Path::new("C:\\nonexistent_quickclipping_clip_12345.mp4"));
        assert!(matches!(res, Err(ClipboardError::FileNotFound(_))));
    }
}
