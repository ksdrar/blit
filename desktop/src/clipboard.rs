use std::sync::Arc;

use crate::{
    SurfaceHost,
    event_loop::{Event, Waker},
};

#[cfg(target_os = "linux")]
pub struct Clipboard {
    inner: Arc<std::sync::Mutex<WaylandClipboard>>,
}

#[cfg(target_os = "linux")]
struct WaylandClipboard {
    // dropped before the host so the wayland display outlives the clipboard
    clipboard: smithay_clipboard::Clipboard,
    _host: Arc<dyn SurfaceHost>,
}

#[cfg(target_os = "linux")]
impl Clipboard {
    pub fn new(host: Arc<dyn SurfaceHost>) -> Option<Self> {
        use winit::raw_window_handle::{HasDisplayHandle, RawDisplayHandle};

        let display = match host.display_handle().ok()?.as_raw() {
            RawDisplayHandle::Wayland(handle) => handle.display.as_ptr(),
            _ => return None,
        };
        // safety: _host keeps the wayland display alive until after clipboard drops
        let clipboard = unsafe { smithay_clipboard::Clipboard::new(display) };
        Some(Self {
            inner: Arc::new(std::sync::Mutex::new(WaylandClipboard { clipboard, _host: host })),
        })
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
    pub fn new(_: Arc<dyn SurfaceHost>) -> Option<Self> {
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
