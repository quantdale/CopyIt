//! Clipboard writes return an ownership token captured while the clipboard is
//! open. Checking the token and clearing must happen under the same OS lock.

use std::io;
#[cfg(any(test, feature = "sim", not(windows)))]
use std::{cell::RefCell, rc::Rc};

pub const SECURITY_WINDOW_SECS: f64 = 30.0;

pub trait ClipboardBackend {
    fn set_text(&mut self, text: &str) -> io::Result<Option<u64>>;
    fn clear_if_current(&mut self, sequence: u64) -> io::Result<()>;
}

#[cfg(any(test, feature = "sim", not(windows)))]
#[derive(Default)]
struct SimState {
    text: String,
    seq: u64,
    fail_writes: bool,
}

#[cfg(any(test, feature = "sim", not(windows)))]
pub struct SimClipboard {
    state: Rc<RefCell<SimState>>,
}

#[cfg(any(test, feature = "sim", not(windows)))]
#[derive(Clone)]
pub struct SimHandle {
    state: Rc<RefCell<SimState>>,
}

#[cfg(any(test, feature = "sim", not(windows)))]
impl SimClipboard {
    pub fn new() -> (Self, SimHandle) {
        let state = Rc::new(RefCell::new(SimState::default()));
        (
            Self {
                state: state.clone(),
            },
            SimHandle { state },
        )
    }
}

#[cfg(any(test, feature = "sim", not(windows)))]
impl ClipboardBackend for SimClipboard {
    fn set_text(&mut self, text: &str) -> io::Result<Option<u64>> {
        use zeroize::Zeroize;
        let mut s = self.state.borrow_mut();
        if s.fail_writes {
            return Err(io::Error::other("simulated clipboard failure"));
        }
        s.text.zeroize();
        s.text.push_str(text);
        s.seq = s.seq.wrapping_add(1);
        Ok(Some(s.seq))
    }

    fn clear_if_current(&mut self, sequence: u64) -> io::Result<()> {
        use zeroize::Zeroize;
        let mut s = self.state.borrow_mut();
        if s.seq == sequence {
            if s.fail_writes {
                return Err(io::Error::other("simulated clipboard failure"));
            }
            s.text.zeroize();
            s.seq = s.seq.wrapping_add(1);
        }
        Ok(())
    }
}

#[cfg(any(test, feature = "sim", not(windows)))]
impl SimHandle {
    #[cfg(any(test, feature = "sim"))]
    pub fn text(&self) -> String {
        self.state.borrow().text.clone()
    }

    #[cfg(test)]
    pub fn overwrite(&self, text: &str) {
        SimClipboard {
            state: self.state.clone(),
        }
        .set_text(text)
        .unwrap();
    }

    #[cfg(test)]
    pub fn set_fail_writes(&self, fail: bool) {
        self.state.borrow_mut().fail_writes = fail;
    }
}

#[cfg(windows)]
mod windows {
    use super::*;
    use raw_window_handle::{HasWindowHandle, RawWindowHandle};
    use windows_sys::Win32::{
        Foundation::{GlobalFree, HGLOBAL, HWND},
        System::{
            DataExchange::{
                CloseClipboard, EmptyClipboard, GetClipboardSequenceNumber, OpenClipboard,
                SetClipboardData,
            },
            Memory::{GlobalAlloc, GlobalLock, GlobalUnlock, GHND},
            Ole::CF_UNICODETEXT,
        },
    };

    pub(super) struct WindowsClipboard(pub HWND);

    pub(super) fn for_window(window: &impl HasWindowHandle) -> Box<dyn ClipboardBackend> {
        let owner = match window.window_handle().map(|handle| handle.as_raw()) {
            Ok(RawWindowHandle::Win32(handle)) => handle.hwnd.get() as HWND,
            _ => std::ptr::null_mut(),
        };
        Box::new(WindowsClipboard(owner))
    }

    struct ClipboardLock;
    impl ClipboardLock {
        fn open(owner: HWND) -> io::Result<Self> {
            if owner.is_null() {
                return Err(io::Error::other("window unavailable"));
            }
            // No sleeps on the UI thread. Expired protected copies retry on a later frame.
            if unsafe { OpenClipboard(owner) } == 0 {
                return Err(io::Error::last_os_error());
            }
            Ok(Self)
        }

        fn sequence(&self) -> Option<u64> {
            let n = unsafe { GetClipboardSequenceNumber() };
            (n != 0).then_some(u64::from(n))
        }

        fn empty(&self) -> io::Result<()> {
            if unsafe { EmptyClipboard() } == 0 {
                Err(io::Error::last_os_error())
            } else {
                Ok(())
            }
        }
    }

    impl Drop for ClipboardLock {
        fn drop(&mut self) {
            unsafe { CloseClipboard() };
        }
    }

    struct Allocation(HGLOBAL, usize);
    impl Drop for Allocation {
        fn drop(&mut self) {
            if !self.0.is_null() {
                use zeroize::Zeroize;
                unsafe {
                    let ptr = GlobalLock(self.0).cast::<u16>();
                    if !ptr.is_null() {
                        std::slice::from_raw_parts_mut(ptr, self.1).zeroize();
                        GlobalUnlock(self.0);
                    }
                    GlobalFree(self.0);
                }
            }
        }
    }

    impl ClipboardBackend for WindowsClipboard {
        fn set_text(&mut self, text: &str) -> io::Result<Option<u64>> {
            if text.contains('\0') {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "clipboard text cannot contain a NUL character",
                ));
            }
            // Prepare the memory before replacing any existing clipboard content.
            let len = text.encode_utf16().count() + 1;
            let bytes = len * size_of::<u16>();
            // GHND includes zero-initialization, including padding in any
            // allocation larger than the requested UTF-16 payload.
            let data = unsafe { GlobalAlloc(GHND, bytes) };
            if data.is_null() {
                return Err(io::Error::last_os_error());
            }
            let dest = unsafe { GlobalLock(data) }.cast::<u16>();
            if dest.is_null() {
                let error = io::Error::last_os_error();
                unsafe { GlobalFree(data) };
                return Err(error);
            }
            for (i, word) in text.encode_utf16().chain(Some(0)).enumerate() {
                unsafe { dest.add(i).write(word) };
            }
            unsafe { GlobalUnlock(data) };
            let mut allocation = Allocation(data, len);
            let lock = ClipboardLock::open(self.0)?;
            lock.empty()?;
            if unsafe { SetClipboardData(CF_UNICODETEXT as u32, data) }.is_null() {
                return Err(io::Error::last_os_error());
            }
            // The OS owns the allocation now; never free or zeroize it here.
            allocation.0 = std::ptr::null_mut();
            Ok(lock.sequence())
        }

        fn clear_if_current(&mut self, expected: u64) -> io::Result<()> {
            let lock = ClipboardLock::open(self.0)?;
            if lock.sequence() == Some(expected) {
                lock.empty()?;
            }
            Ok(())
        }
    }
}

pub fn for_window(_window: &eframe::CreationContext<'_>) -> Box<dyn ClipboardBackend> {
    #[cfg(windows)]
    {
        windows::for_window(_window)
    }
    #[cfg(not(windows))]
    {
        platform_default()
    }
}

#[cfg(not(windows))]
struct EguiClipboard;

#[cfg(not(windows))]
impl ClipboardBackend for EguiClipboard {
    fn set_text(&mut self, _: &str) -> io::Result<Option<u64>> {
        Err(io::Error::other(
            "protected clipboard is supported on Windows only",
        ))
    }
    fn clear_if_current(&mut self, _: u64) -> io::Result<()> {
        Ok(())
    }
}

#[cfg(not(windows))]
pub fn platform_default() -> Box<dyn ClipboardBackend> {
    Box::new(EguiClipboard)
}

#[cfg(windows)]
pub fn platform_default() -> Box<dyn ClipboardBackend> {
    Box::new(windows::WindowsClipboard(std::ptr::null_mut()))
}
