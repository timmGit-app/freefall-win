//! The focused element, read with UI Automation before typing a space in
//! drive mode (`session::check_typing_focus`). Each read runs on its own
//! thread with a deadline: UIA calls into a hung app can block for seconds,
//! and an unanswered read is `Unknown`, which asks the user.

use std::sync::mpsc::channel;
use std::time::Duration;

use freefall_client_core::session::FocusRead;
use windows::Win32::System::Com::{
    CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx, CoUninitialize,
};
use windows::Win32::UI::Accessibility::{CUIAutomation, IUIAutomation};

use crate::uia;

/// How long a read may take before it counts as unknown.
pub const READ_WAIT: Duration = Duration::from_millis(600);

/// The focused element as the session reads it before typing.
pub fn read() -> FocusRead {
    let (tx, rx) = channel();
    let spawned = std::thread::Builder::new()
        .name("freefall-focus".into())
        .spawn(move || {
            let _ = tx.send(read_here());
        });
    if spawned.is_err() {
        return FocusRead::Unknown;
    }
    match rx.recv_timeout(READ_WAIT) {
        Ok(Some((control_type, name))) => uia::focus_read(control_type, &name),
        _ => FocusRead::Unknown,
    }
}

/// (control type, name) of the focused element, on this thread.
fn read_here() -> Option<(i32, String)> {
    // SAFETY: COM for this thread only, balanced below; the UIA objects are
    // dropped before CoUninitialize.
    unsafe {
        if CoInitializeEx(None, COINIT_MULTITHREADED).is_err() {
            return None;
        }
        let out = (|| {
            let uia: IUIAutomation = CoCreateInstance(&CUIAutomation, None, CLSCTX_INPROC_SERVER).ok()?;
            let el = uia.GetFocusedElement().ok()?;
            let control_type = el.CurrentControlType().ok()?.0;
            let name = el.CurrentName().map(|b| b.to_string()).unwrap_or_default();
            Some((control_type, name))
        })();
        CoUninitialize();
        out
    }
}
