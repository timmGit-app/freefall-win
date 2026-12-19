//! `open "..."` in drive mode: finds the target with [`crate::launch`] and
//! hands it to the shell (`ShellExecuteW`), never a raw path or command line.

use std::path::{Path, PathBuf};

use windows::Win32::System::Com::{COINIT_APARTMENTTHREADED, COINIT_DISABLE_OLE1DDE, CoInitializeEx, CoUninitialize};
use windows::Win32::UI::Shell::ShellExecuteW;
use windows::Win32::UI::WindowsAndMessaging::{GetForegroundWindow, SW_SHOWNORMAL};
use windows::core::{HSTRING, PCWSTR, w};

use crate::launch::{Target, resolve, wait_until_shown};

/// Shortcuts are looked for this deep under each Start menu folder.
const MAX_DEPTH: usize = 4;
/// And no more than this many, whatever the folders hold.
const MAX_SHORTCUTS: usize = 5_000;

fn walk(dir: &Path, depth: usize, out: &mut Vec<PathBuf>) {
    let Ok(entries) = std::fs::read_dir(dir) else { return };
    for entry in entries.flatten() {
        if out.len() >= MAX_SHORTCUTS {
            return;
        }
        let path = entry.path();
        let Ok(kind) = entry.file_type() else { continue };
        if kind.is_dir() && depth < MAX_DEPTH {
            walk(&path, depth + 1, out);
        } else if kind.is_file() && path.extension().is_some_and(|e| e.eq_ignore_ascii_case("lnk")) {
            out.push(path);
        }
    }
}

/// The `.lnk` files of the machine's and the user's Start menu.
fn start_menu_shortcuts() -> Vec<PathBuf> {
    let mut out = Vec::new();
    for var in ["ProgramData", "APPDATA"] {
        if let Some(base) = std::env::var_os(var) {
            let programs = PathBuf::from(base).join(r"Microsoft\Windows\Start Menu\Programs");
            walk(&programs, 0, &mut out);
        }
    }
    out
}

fn windows_dir() -> PathBuf {
    PathBuf::from(std::env::var_os("SystemRoot").unwrap_or_else(|| r"C:\Windows".into()))
}

/// Hand `file` to the shell on a thread of its own, in a single-threaded
/// COM apartment as `ShellExecuteW` asks (the session's thread is not one).
fn shell_open(file: String) -> Result<(), String> {
    let code = std::thread::Builder::new()
        .name("freefall-open".into())
        .spawn(move || {
            // SAFETY: COM for this thread only, released before it ends; the
            // shell call takes strings that outlive it.
            unsafe {
                let com = CoInitializeEx(None, COINIT_APARTMENTTHREADED | COINIT_DISABLE_OLE1DDE).is_ok();
                let r = ShellExecuteW(
                    None,
                    w!("open"),
                    &HSTRING::from(file),
                    PCWSTR::null(),
                    PCWSTR::null(),
                    SW_SHOWNORMAL,
                );
                if com {
                    CoUninitialize();
                }
                r.0 as isize
            }
        })
        .map_err(|e| format!("open: {e}"))?
        .join()
        .map_err(|_| "open: the shell call failed".to_string())?;
    // Above 32 is success (ShellExecute's documented convention).
    if code > 32 {
        Ok(())
    } else {
        Err(format!("open_failed: Windows could not open it (code {code})"))
    }
}

/// Open an app by name or a web link: what was opened, as the brain reads it.
pub fn open(name: &str) -> Result<(String, String), String> {
    let target = resolve(name, &start_menu_shortcuts())?;
    let file = match &target {
        Target::Link(link) => link.clone(),
        Target::Shortcut(p) => p.to_string_lossy().into_owned(),
        Target::System {
            exe, windows_dir: true, ..
        } => windows_dir().join(exe).to_string_lossy().into_owned(),
        Target::System { exe, .. } => windows_dir().join("System32").join(exe).to_string_lossy().into_owned(),
        Target::Settings => "ms-settings:".into(),
    };
    // SAFETY: reads which window is in front; no pointer is kept.
    let before = unsafe { GetForegroundWindow() }.0 as usize;
    shell_open(file)?;
    // Back only once it shows (or the wait is over): the next screenshot
    // then has it, and the model does not open it again.
    wait_until_shown(
        before,
        // SAFETY: as above.
        || unsafe { GetForegroundWindow() }.0 as usize,
        target.show_wait(),
        std::thread::sleep,
    );
    Ok(target.describe())
}
