use std::sync::Arc;

use winit::window::Window;

use crate::event_loop::{Event, Waker};

#[cfg(target_os = "linux")]
#[derive(Clone)]
pub struct Clipboard {
    inner: Arc<std::sync::Mutex<WaylandClipboard>>,
}

#[cfg(target_os = "linux")]
struct WaylandClipboard {
    // dropped before the keep-alive so the wayland display outlives the clipboard
    clipboard: smithay_clipboard::Clipboard,
    // the payload is never read; it only keeps the wayland display alive
    _keep_alive: Box<dyn std::any::Any + Send>,
}

#[cfg(target_os = "linux")]
impl Clipboard {
    pub fn new(window: Arc<Window>) -> Option<Self> {
        use winit::raw_window_handle::{HasDisplayHandle, RawDisplayHandle};

        let display = match window.display_handle().ok()?.as_raw() {
            RawDisplayHandle::Wayland(handle) => handle.display.as_ptr(),
            _ => return None,
        };
        // safety: _keep_alive keeps the wayland display alive until after clipboard drops
        let clipboard = unsafe { smithay_clipboard::Clipboard::new(display) };
        Some(Self {
            inner: Arc::new(std::sync::Mutex::new(WaylandClipboard {
                clipboard,
                _keep_alive: Box::new(window),
            })),
        })
    }

    /// creates a clipboard from a connection without pinning a window's surface
    #[cfg(all(feature = "layer-shell", target_os = "linux"))]
    pub fn from_connection(conn: smithay_client_toolkit::reexports::client::Connection) -> Self {
        let display = conn.backend().display_ptr();
        // safety: the connection keeps the wayland display alive until after clipboard drops
        let clipboard = unsafe { smithay_clipboard::Clipboard::new(display.cast()) };
        Self {
            inner: Arc::new(std::sync::Mutex::new(WaylandClipboard {
                clipboard,
                _keep_alive: Box::new(conn),
            })),
        }
    }

    pub fn copy(&mut self, text: &str) {
        if let Ok(inner) = self.inner.lock() {
            inner.clipboard.store(text);
        }
    }

    pub fn request_paste<T: Send + 'static>(&self, waker: Waker<T>) {
        let inner = self.inner.clone();
        std::thread::spawn(move || {
            let Ok(inner) = inner.lock() else {
                return;
            };
            if let Ok(text) = inner.clipboard.load()
                && !text.is_empty()
            {
                let _ = waker.send(Event::Paste(text));
            }
        });
    }
}

#[cfg(target_os = "macos")]
pub struct Clipboard;

#[cfg(target_os = "macos")]
impl Clipboard {
    pub fn new(_: Arc<Window>) -> Option<Self> {
        Some(Self)
    }

    pub fn copy(&mut self, text: &str) {
        use objc2_app_kit::{NSPasteboard, NSPasteboardTypeString};
        use objc2_foundation::NSString;

        unsafe {
            let pasteboard = NSPasteboard::generalPasteboard();
            pasteboard.clearContents();
            let text = NSString::from_str(text);
            pasteboard.setString_forType(&text, NSPasteboardTypeString);
        }
    }

    pub fn request_paste<T: Send + 'static>(&self, waker: Waker<T>) {
        use objc2_app_kit::{NSPasteboard, NSPasteboardTypeString};

        let text = unsafe {
            let pasteboard = NSPasteboard::generalPasteboard();
            pasteboard.stringForType(NSPasteboardTypeString).map(|s| s.to_string())
        };
        if let Some(text) = text
            && !text.is_empty()
        {
            let _ = waker.send(Event::Paste(text));
        }
    }
}

#[cfg(target_os = "windows")]
pub struct Clipboard;

#[cfg(target_os = "windows")]
impl Clipboard {
    pub fn new(_: Arc<Window>) -> Option<Self> {
        Some(Self)
    }

    pub fn copy(&mut self, text: &str) {
        let _ = clipboard_win::set_clipboard_string(text);
    }

    pub fn request_paste<T: Send + 'static>(&self, waker: Waker<T>) {
        if let Ok(text) = clipboard_win::get_clipboard_string()
            && !text.is_empty()
        {
            let _ = waker.send(Event::Paste(text));
        }
    }
}
