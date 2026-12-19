//! Confirmations in drive mode: a small window, always on top, that asks
//! before a risky action (send, delete, buy, pay, credentials, or Return
//! where Freefall cannot tell what has the focus).
//!
//! The window never takes the focus: it is `WS_EX_NOACTIVATE`, shown with
//! `SW_SHOWNOACTIVATE`, and a click on it answers `MA_NOACTIVATE`. So the app
//! the agent works in keeps the focus, even a menu that closes as soon as it
//! loses it (the Start menu search: a message box that took the focus closed
//! it, and the confirmed Return then had nothing to land on). It is answered
//! with the mouse only, "Oui" or "Non"; no answer in time, Esc twice or
//! closing it says no. It runs on a thread of its own, so the session keeps
//! the brain connection alive while it waits.

use std::cell::RefCell;
use std::sync::mpsc::{Receiver, Sender, TryRecvError, channel};

use freefall_client_core::session::{CONFIRM_WAIT, Confirmer};
use windows::Win32::Foundation::{COLORREF, HWND, LPARAM, LRESULT, RECT, WPARAM};
use windows::Win32::Graphics::Gdi::{
    BeginPaint, CLEARTYPE_QUALITY, CLIP_DEFAULT_PRECIS, CreateFontW, CreateSolidBrush, DEFAULT_CHARSET, DT_CENTER,
    DT_LEFT, DT_NOPREFIX, DT_SINGLELINE, DT_VCENTER, DT_WORDBREAK, DeleteObject, DrawTextW, EndPaint, FW_BOLD,
    FW_NORMAL, FillRect, GetDC, GetDeviceCaps, HDC, HFONT, HGDIOBJ, LOGPIXELSY, OUT_DEFAULT_PRECIS, PAINTSTRUCT,
    ReleaseDC, SelectObject, SetBkMode, SetTextColor, TRANSPARENT,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, FindWindowW, GetClientRect, GetMessageW,
    IDC_HAND, LoadCursorW, MA_NOACTIVATE, MSG, PostMessageW, PostQuitMessage, RegisterClassW, SPI_GETWORKAREA, SW_HIDE,
    SW_SHOWNOACTIVATE, SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS, SetTimer, SetWindowDisplayAffinity, ShowWindow,
    SystemParametersInfoW, TranslateMessage, WDA_EXCLUDEFROMCAPTURE, WM_CLOSE, WM_DESTROY, WM_LBUTTONUP,
    WM_MOUSEACTIVATE, WM_PAINT, WM_TIMER, WNDCLASSW, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_POPUP,
};
use windows::core::{HSTRING, w};

#[derive(Default)]
pub struct WinConfirm {
    /// The answer from the window's thread: true for "Oui".
    answer: Option<Receiver<bool>>,
    /// The title of the window on screen, to find and close it.
    title: Option<HSTRING>,
    shown: u32,
}

/// The text of the window: the action, why it asks when the brain could not
/// name what has the focus, then what each answer does.
pub fn message(summary: &str) -> String {
    let why = if summary.contains("the focused element is unknown") {
        "\nFreefall ne sait pas ce qui est sélectionné à l'écran : cette touche pourrait envoyer un message ou valider quelque chose.\n"
    } else {
        ""
    };
    format!("{summary}\n{why}\nOui : il le fait. Non, ou pas de réponse : il ne le fait pas.")
}

/// The two answers, in client coordinates: (Oui, Non).
fn buttons(client: RECT, scale: f32) -> (RECT, RECT) {
    let px = |v: f32| (v * scale).round() as i32;
    let (w, h, gap, margin) = (px(110.0), px(36.0), px(12.0), px(16.0));
    let top = client.bottom - margin - h;
    let non = RECT {
        left: client.right - margin - w,
        top,
        right: client.right - margin,
        bottom: top + h,
    };
    let oui = RECT {
        left: non.left - gap - w,
        top,
        right: non.left - gap,
        bottom: top + h,
    };
    (oui, non)
}

fn inside(r: &RECT, x: i32, y: i32) -> bool {
    x >= r.left && x < r.right && y >= r.top && y < r.bottom
}

/// What the window's thread keeps while the question is up.
struct Ask {
    text: Vec<u16>,
    answer: Option<Sender<bool>>,
    scale: f32,
    font: HFONT,
    bold: HFONT,
}

thread_local! {
    static ASK: RefCell<Option<Ask>> = const { RefCell::new(None) };
}

fn rgb(r: u8, g: u8, b: u8) -> COLORREF {
    COLORREF(r as u32 | (g as u32) << 8 | (b as u32) << 16)
}

/// SAFETY (caller): `hdc` is a live device context.
unsafe fn fill(hdc: HDC, r: &RECT, color: COLORREF) {
    // SAFETY: a brush made and freed here, painted on the caller's context.
    unsafe {
        let brush = CreateSolidBrush(color);
        FillRect(hdc, r, brush);
        let _ = DeleteObject(brush.into());
    }
}

/// SAFETY (caller): `hdc` is a live device context.
unsafe fn text(hdc: HDC, s: &str, r: &RECT, format: windows::Win32::Graphics::Gdi::DRAW_TEXT_FORMAT) {
    let mut buf: Vec<u16> = s.encode_utf16().collect();
    let mut r = *r;
    // SAFETY: the buffer and rectangle outlive the call.
    unsafe {
        DrawTextW(hdc, &mut buf, &mut r, format | DT_NOPREFIX);
    }
}

fn paint(hwnd: HWND) {
    ASK.with(|cell| {
        let ask = cell.borrow();
        let Some(ask) = ask.as_ref() else { return };
        let px = |v: f32| (v * ask.scale).round() as i32;
        // SAFETY: painting our own window between BeginPaint and EndPaint.
        unsafe {
            let mut ps = PAINTSTRUCT::default();
            let hdc = BeginPaint(hwnd, &mut ps);
            let mut client = RECT::default();
            let _ = GetClientRect(hwnd, &mut client);
            // An orange frame: this window asks before acting.
            fill(hdc, &client, rgb(0xE8, 0x7A, 0x00));
            let inner = RECT {
                left: client.left + px(3.0),
                top: client.top + px(3.0),
                right: client.right - px(3.0),
                bottom: client.bottom - px(3.0),
            };
            fill(hdc, &inner, rgb(0xFF, 0xFF, 0xFF));
            SetBkMode(hdc, TRANSPARENT);
            let margin = px(16.0);
            let old = SelectObject(hdc, HGDIOBJ(ask.bold.0));
            SetTextColor(hdc, rgb(0x20, 0x20, 0x20));
            let title = RECT {
                left: margin,
                top: margin,
                right: client.right - margin,
                bottom: margin + px(24.0),
            };
            text(hdc, "Freefall veut faire :", &title, DT_LEFT | DT_SINGLELINE);
            SelectObject(hdc, HGDIOBJ(ask.font.0));
            let (oui, non) = buttons(client, ask.scale);
            let body = RECT {
                left: margin,
                top: title.bottom + px(6.0),
                right: client.right - margin,
                bottom: oui.top - px(8.0),
            };
            let mut buf = ask.text.clone();
            let mut b = body;
            DrawTextW(hdc, &mut buf, &mut b, DT_LEFT | DT_WORDBREAK | DT_NOPREFIX);
            SetTextColor(hdc, rgb(0x60, 0x60, 0x60));
            let hint = RECT {
                left: margin,
                top: oui.top,
                right: oui.left - px(8.0),
                bottom: oui.bottom,
            };
            text(
                hdc,
                "Échap deux fois arrête tout.",
                &hint,
                DT_LEFT | DT_VCENTER | DT_SINGLELINE,
            );
            SelectObject(hdc, HGDIOBJ(ask.bold.0));
            fill(hdc, &oui, rgb(0x1A, 0x73, 0xE8));
            SetTextColor(hdc, rgb(0xFF, 0xFF, 0xFF));
            text(hdc, "Oui", &oui, DT_CENTER | DT_VCENTER | DT_SINGLELINE);
            fill(hdc, &non, rgb(0xE0, 0xE0, 0xE0));
            SetTextColor(hdc, rgb(0x20, 0x20, 0x20));
            text(hdc, "Non", &non, DT_CENTER | DT_VCENTER | DT_SINGLELINE);
            SelectObject(hdc, old);
            let _ = EndPaint(hwnd, &ps);
        }
    });
}

/// Send the answer once, then take the window down.
fn answer(hwnd: HWND, yes: bool) {
    // Off the screen before the answer goes out: the confirmed action runs
    // at once, and the next screenshot must show what it did, not this.
    // SAFETY: our own window, on its own thread.
    unsafe {
        let _ = ShowWindow(hwnd, SW_HIDE);
    }
    // Taken out first: DestroyWindow runs WM_DESTROY, which borrows again.
    let tx = ASK.with(|cell| cell.borrow_mut().as_mut().and_then(|a| a.answer.take()));
    if let Some(tx) = tx {
        let _ = tx.send(yes);
    }
    // SAFETY: our own window, on its own thread.
    unsafe {
        let _ = DestroyWindow(hwnd);
    }
}

extern "system" fn wndproc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    match msg {
        // A click answers without taking the focus from the app in front.
        WM_MOUSEACTIVATE => LRESULT(MA_NOACTIVATE as isize),
        WM_PAINT => {
            paint(hwnd);
            LRESULT(0)
        }
        WM_LBUTTONUP => {
            let x = (lparam.0 & 0xFFFF) as u16 as i16 as i32;
            let y = ((lparam.0 >> 16) & 0xFFFF) as u16 as i16 as i32;
            let scale = ASK.with(|cell| cell.borrow().as_ref().map_or(1.0, |a| a.scale));
            let mut client = RECT::default();
            // SAFETY: our own window.
            unsafe {
                let _ = GetClientRect(hwnd, &mut client);
            }
            let (oui, non) = buttons(client, scale);
            if inside(&oui, x, y) {
                answer(hwnd, true);
            } else if inside(&non, x, y) {
                answer(hwnd, false);
            }
            LRESULT(0)
        }
        // Closed by the session, or past the longest wait: no answer is a no.
        WM_TIMER | WM_CLOSE => {
            answer(hwnd, false);
            LRESULT(0)
        }
        WM_DESTROY => {
            if let Some(ask) = ASK.with(|cell| cell.borrow_mut().take()) {
                // SAFETY: fonts made for this window, no longer selected.
                unsafe {
                    let _ = DeleteObject(ask.font.into());
                    let _ = DeleteObject(ask.bold.into());
                }
            }
            // SAFETY: ends this thread's message loop.
            unsafe { PostQuitMessage(0) };
            LRESULT(0)
        }
        // SAFETY: default handling for everything else.
        _ => unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) },
    }
}

/// The screen's scale (1.0 at 96 dpi).
fn scale() -> f32 {
    // SAFETY: the screen's device context, released right away.
    unsafe {
        let dc = GetDC(None);
        let dpi = GetDeviceCaps(Some(dc), LOGPIXELSY);
        ReleaseDC(None, dc);
        if dpi > 0 { dpi as f32 / 96.0 } else { 1.0 }
    }
}

fn font(scale: f32, weight: i32) -> HFONT {
    // SAFETY: creates a font object, freed on WM_DESTROY.
    unsafe {
        CreateFontW(
            -(15.0 * scale).round() as i32,
            0,
            0,
            0,
            weight,
            0,
            0,
            0,
            DEFAULT_CHARSET,
            OUT_DEFAULT_PRECIS,
            CLIP_DEFAULT_PRECIS,
            CLEARTYPE_QUALITY,
            0,
            w!("Segoe UI"),
        )
    }
}

/// The window's thread: show the question, pump messages until it is gone.
fn show(text: String, title: HSTRING, tx: Sender<bool>) -> windows::core::Result<()> {
    let scale = scale();
    ASK.with(|cell| {
        *cell.borrow_mut() = Some(Ask {
            text: text.encode_utf16().collect(),
            answer: Some(tx),
            scale,
            font: font(scale, FW_NORMAL.0 as i32),
            bold: font(scale, FW_BOLD.0 as i32),
        })
    });
    // SAFETY: a plain Win32 window on this thread with its message loop.
    unsafe {
        let instance = GetModuleHandleW(None)?;
        let class = w!("FreefallConfirm");
        let wc = WNDCLASSW {
            lpfnWndProc: Some(wndproc),
            hInstance: instance.into(),
            lpszClassName: class,
            hCursor: LoadCursorW(None, IDC_HAND)?,
            ..Default::default()
        };
        // A later question registers again: refused, the first class stays.
        RegisterClassW(&wc);
        let (w, h) = ((480.0 * scale).round() as i32, (220.0 * scale).round() as i32);
        let mut work = RECT::default();
        let _ = SystemParametersInfoW(
            SPI_GETWORKAREA,
            0,
            Some(&mut work as *mut RECT as *mut _),
            SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS(0),
        );
        // Top middle of the main screen: away from the taskbar and the
        // Start menu, where it covers the least of what the agent works on.
        let x = work.left + ((work.right - work.left) - w).max(0) / 2;
        let y = work.top + (24.0 * scale).round() as i32;
        let hwnd = CreateWindowExW(
            WS_EX_TOPMOST | WS_EX_NOACTIVATE | WS_EX_TOOLWINDOW,
            class,
            &title,
            WS_POPUP,
            x,
            y,
            w,
            h,
            None,
            None,
            Some(instance.into()),
            None,
        )?;
        // Never in the agent's screenshots (Windows 10 2004 and later; an
        // older system refuses and the window is captured as before): the
        // model plans on the app, not on a question meant for the user.
        let _ = SetWindowDisplayAffinity(hwnd, WDA_EXCLUDEFROMCAPTURE);
        let _ = ShowWindow(hwnd, SW_SHOWNOACTIVATE);
        // Past the session's own wait, the window answers no and goes.
        SetTimer(
            Some(hwnd),
            1,
            (CONFIRM_WAIT.as_millis() as u32).saturating_add(5_000),
            None,
        );
        let mut msg = MSG::default();
        // 0 is WM_QUIT and -1 an error: both end the loop (never spin on -1).
        while crate::hooks::pumped(GetMessageW(&mut msg, None, 0, 0).0) == crate::hooks::Pumped::Message {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    }
    Ok(())
}

impl Confirmer for WinConfirm {
    fn open(&mut self, summary: &str) -> Result<(), String> {
        self.close();
        self.shown += 1;
        let title = HSTRING::from(format!("Freefall : confirmer ? (#{})", self.shown));
        let text = message(summary);
        let (tx, rx) = channel();
        let thread_title = title.clone();
        std::thread::Builder::new()
            .name("freefall-confirm".into())
            .spawn(move || {
                // On failure the answer's sender is dropped: that is a no.
                if let Err(e) = show(text, thread_title, tx) {
                    eprintln!("confirmation window: {e}");
                }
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
            // The window's thread ended without an answer: that is a no.
            Err(TryRecvError::Disconnected) => false,
        };
        self.answer = None;
        self.title = None;
        Some(yes)
    }

    fn close(&mut self) {
        if let Some(title) = self.title.take() {
            // SAFETY: finds the window by its unique title and asks it to
            // close (a closed question answers no).
            unsafe {
                if let Ok(hwnd) = FindWindowW(w!("FreefallConfirm"), &title) {
                    let _ = PostMessageW(Some(hwnd), WM_CLOSE, WPARAM(0), LPARAM(0));
                }
            }
        }
        self.answer = None;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_question_names_the_action_and_why_return_asks() {
        let m = message("press return (the focused element is unknown)");
        assert!(m.starts_with("press return (the focused element is unknown)\n"));
        assert!(m.contains("pourrait envoyer un message"));
        assert!(m.ends_with("il ne le fait pas."));
        assert!(!message("click 10 20").contains("pourrait envoyer"));
    }

    #[test]
    fn oui_and_non_sit_side_by_side_at_the_bottom_right() {
        let client = RECT {
            left: 0,
            top: 0,
            right: 480,
            bottom: 220,
        };
        let (oui, non) = buttons(client, 1.0);
        assert_eq!((non.right, non.bottom), (464, 204));
        assert!(oui.right < non.left);
        assert!(inside(&oui, oui.left, oui.top) && !inside(&oui, non.left, non.top));
        // Twice the size at 200 %.
        let (_, big) = buttons(
            RECT {
                left: 0,
                top: 0,
                right: 960,
                bottom: 440,
            },
            2.0,
        );
        assert_eq!(big.right - big.left, 220);
    }
}
