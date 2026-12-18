//! Confirmations in drive mode: a Windows message box, always on top, that
//! asks before a risky action (send, delete, buy, pay, credentials). "Non"
//! is the default button, so Enter or Esc says no; closing the box or no
//! answer says no too. The box runs on a thread of its own, so the session
//! keeps the brain connection alive while it waits. After an answer, the
//! window that was in front before the box comes back to the front, so the
//! agent's next keys never land in the box or the terminal.

use std::sync::mpsc::{Receiver, TryRecvError, channel};

use freefall_client_core::session::Confirmer;
use windows::Win32::Foundation::{HWND, LPARAM, WPARAM};
use windows::Win32::UI::WindowsAndMessaging::{
    FindWindowW, GetForegroundWindow, IDYES, MB_DEFBUTTON2, MB_ICONWARNING, MB_SETFOREGROUND, MB_TOPMOST, MB_YESNO,
    MessageBoxW, PostMessageW, SetForegroundWindow, WM_CLOSE,
};
use windows::core::{HSTRING, PCWSTR};

#[derive(Default)]
pub struct WinConfirm {
    /// The answer from the box's thread: true for "Oui".
    answer: Option<Receiver<bool>>,
    /// The title of the box on screen, to find and close it.
    title: Option<HSTRING>,
    /// The window in front before the box (as an integer: HWND is not Send).
    previous: isize,
    shown: u32,
}

/// The text of the box: the action, then what each answer does.
pub fn message(summary: &str) -> String {
    format!(
        "Freefall veut faire :\n\n{summary}\n\nOui : il le fait.\nNon (ou pas de réponse) : il ne le fait pas.\nÉchap deux fois arrête tout."
    )
}

impl Confirmer for WinConfirm {
    fn open(&mut self, summary: &str) -> Result<(), String> {
        self.close();
        self.shown += 1;
        let title = HSTRING::from(format!("Freefall : confirmer ? (#{})", self.shown));
        let text = HSTRING::from(message(summary));
        // SAFETY: reads the foreground window handle, no other effect.
        self.previous = unsafe { GetForegroundWindow() }.0 as isize;
        let (tx, rx) = channel();
        let thread_title = title.clone();
        std::thread::Builder::new()
            .name("freefall-confirm".into())
            .spawn(move || {
                // SAFETY: a modal box with no owner, on this thread only.
                let pressed = unsafe {
                    MessageBoxW(
                        None,
                        &text,
                        &thread_title,
                        MB_YESNO | MB_ICONWARNING | MB_DEFBUTTON2 | MB_TOPMOST | MB_SETFOREGROUND,
                    )
                };
                let _ = tx.send(pressed == IDYES);
            })
            .map_err(|e| format!("confirmation: {e}"))?;
        self.answer = Some(rx);
        self.title = Some(title);
        Ok(())
    }

    fn poll(&mut self) -> Option<bool> {
        let rx = self.answer.as_ref()?;
        let yes = match rx.try_recv() {
            Ok(yes) => yes,
            Err(TryRecvError::Empty) => return None,
            // The box's thread died without an answer: that is a no.
            Err(TryRecvError::Disconnected) => false,
        };
        self.answer = None;
        self.title = None;
        self.restore_front();
        Some(yes)
    }

    fn close(&mut self) {
        if let Some(title) = self.title.take() {
            // SAFETY: finds the dialog by its unique title and asks it to
            // close (a closed Yes/No box answers no).
            unsafe {
                if let Ok(hwnd) = FindWindowW(PCWSTR::null(), &title) {
                    let _ = PostMessageW(Some(hwnd), WM_CLOSE, WPARAM(0), LPARAM(0));
                }
            }
            self.restore_front();
        }
        self.answer = None;
    }
}

impl WinConfirm {
    fn restore_front(&self) {
        if self.previous != 0 {
            // SAFETY: a window handle read before the box; if that window is
            // gone, Windows refuses and nothing happens.
            unsafe {
                let _ = SetForegroundWindow(HWND(self.previous as *mut _));
            }
        }
    }
}
