//! Minimal Unicode-text clipboard access.

#[cfg(target_os = "windows")]
mod imp {
    use std::{thread, time::Duration};

    use windows::Win32::Foundation::{GlobalFree, HANDLE, HGLOBAL};
    use windows::Win32::System::DataExchange::{
        CloseClipboard, EmptyClipboard, GetClipboardData, IsClipboardFormatAvailable, OpenClipboard, SetClipboardData,
    };
    use windows::Win32::System::Memory::{GlobalAlloc, GlobalLock, GlobalUnlock, GMEM_MOVEABLE};
    use windows::Win32::System::Ole::CF_UNICODETEXT;

    /// The clipboard is shared with every app; retry briefly while another one holds it.
    fn open() -> bool {
        for _ in 0..25 {
            if unsafe { OpenClipboard(None) }.is_ok() {
                return true;
            }
            thread::sleep(Duration::from_millis(10));
        }
        false
    }

    pub fn get_text() -> Option<String> {
        unsafe {
            IsClipboardFormatAvailable(CF_UNICODETEXT.0 as u32).ok()?;
            if !open() {
                return None;
            }
            let text = (|| {
                let handle = GetClipboardData(CF_UNICODETEXT.0 as u32).ok()?;
                let global = HGLOBAL(handle.0);
                let ptr = GlobalLock(global) as *const u16;
                if ptr.is_null() {
                    return None;
                }
                let mut len = 0;
                while *ptr.add(len) != 0 {
                    len += 1;
                }
                let text = String::from_utf16_lossy(std::slice::from_raw_parts(ptr, len));
                let _ = GlobalUnlock(global);
                Some(text)
            })();
            let _ = CloseClipboard();
            text
        }
    }

    pub fn set_text(text: &str) {
        let wide: Vec<u16> = text.encode_utf16().chain(Some(0)).collect();
        unsafe {
            let Ok(global) = GlobalAlloc(GMEM_MOVEABLE, wide.len() * 2) else { return };
            let ptr = GlobalLock(global) as *mut u16;
            if ptr.is_null() {
                let _ = GlobalFree(Some(global));
                return;
            }
            std::ptr::copy_nonoverlapping(wide.as_ptr(), ptr, wide.len());
            let _ = GlobalUnlock(global);
            if !open() {
                let _ = GlobalFree(Some(global));
                return;
            }
            let _ = EmptyClipboard();
            // On success the clipboard owns the memory.
            if SetClipboardData(CF_UNICODETEXT.0 as u32, Some(HANDLE(global.0))).is_err() {
                let _ = GlobalFree(Some(global));
            }
            let _ = CloseClipboard();
        }
    }
}

#[cfg(target_os = "linux")]
mod imp {
    use std::sync::{Mutex, OnceLock};

    use arboard::{Clipboard, GetExtLinux, LinuxClipboardKind};

    /// Keeps one Clipboard instance alive so X11 selections we set remain
    /// owned and pasteable in other applications.
    fn with_clipboard<T>(f: impl FnOnce(&mut Clipboard) -> Option<T>) -> Option<T> {
        static CLIPBOARD: OnceLock<Mutex<Option<Clipboard>>> = OnceLock::new();
        let mut guard = CLIPBOARD.get_or_init(|| Mutex::new(Clipboard::new().ok())).lock().ok()?;
        if guard.is_none() {
            *guard = Clipboard::new().ok();
        }
        f(guard.as_mut()?)
    }

    pub fn get_text() -> Option<String> {
        with_clipboard(|c| c.get_text().ok())
    }

    pub fn set_text(text: &str) {
        let _ = with_clipboard(|c| c.set_text(text.to_string()).ok());
    }

    /// Reads the X11/Wayland PRIMARY selection (updated automatically when text
    /// is highlighted in most Linux applications, including terminals).
    pub fn get_primary_text() -> Option<String> {
        with_clipboard(|c| c.get().clipboard(LinuxClipboardKind::Primary).text().ok())
    }
}

pub use imp::*;
