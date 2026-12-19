//! `open "..."` in drive mode on Windows: which target a name or link means.
//!
//! Only two kinds of target ever open, never a path or a command line:
//! - an `http`/`https` link, in the default browser;
//! - an app by its name: a Start menu shortcut (the machine's or the
//!   user's), or one of the few apps Windows ships without one there
//!   (Notepad, Calculator, Paint, File Explorer, Settings), named in English
//!   or French.
//!
//! An uninstall shortcut never matches. A name with no match is refused as
//! `open_not_found`, which lets the planner fall back to the Start search.

use std::path::PathBuf;
use std::time::Duration;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Target {
    Link(String),
    Shortcut(PathBuf),
    /// An app of Windows itself: `exe` in System32, or in the Windows
    /// folder for File Explorer.
    System {
        exe: &'static str,
        name: &'static str,
        windows_dir: bool,
    },
    Settings,
}

impl Target {
    /// What the brain is told was opened: (`"app"` or `"url"`, its name).
    pub fn describe(&self) -> (String, String) {
        match self {
            Target::Link(link) => ("url".into(), link.clone()),
            Target::Shortcut(p) => (
                "app".into(),
                p.file_stem()
                    .map(|s| s.to_string_lossy().into_owned())
                    .unwrap_or_default(),
            ),
            Target::System { name, .. } => ("app".into(), (*name).into()),
            Target::Settings => ("app".into(), "Settings".into()),
        }
    }
}

/// A web link the browser may open: http or https, nothing that could end
/// the argument or name a local file.
pub fn is_web_link(t: &str) -> bool {
    let lower = t.to_ascii_lowercase();
    let rest = lower.strip_prefix("https://").or_else(|| lower.strip_prefix("http://"));
    rest.is_some_and(|r| !r.is_empty())
        && !t
            .chars()
            .any(|c| c.is_whitespace() || c.is_control() || matches!(c, '"' | '<' | '>' | '\\' | '`' | '^' | '|'))
}

/// A name as matching compares it: lower case, French accents dropped,
/// `-`, `_` and `.` as spaces, one space between words, no `.exe`/`.lnk`.
pub fn fold(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.trim().chars().flat_map(char::to_lowercase) {
        out.push(match c {
            'à' | 'â' | 'ä' | 'á' => 'a',
            'é' | 'è' | 'ê' | 'ë' => 'e',
            'î' | 'ï' | 'í' => 'i',
            'ô' | 'ö' | 'ó' => 'o',
            'ù' | 'û' | 'ü' | 'ú' => 'u',
            'ç' => 'c',
            '-' | '_' | '.' => ' ',
            c => c,
        });
    }
    let words: Vec<&str> = out.split_whitespace().collect();
    let mut joined = words.join(" ");
    for ext in [" exe", " lnk"] {
        if let Some(stem) = joined.strip_suffix(ext) {
            joined = stem.to_string();
        }
    }
    joined
}

fn is_uninstaller(folded: &str) -> bool {
    ["uninstall", "desinstall", "uninst", "remove"]
        .iter()
        .any(|w| folded.contains(w))
}

/// Apps Windows ships without a Start menu shortcut on every version.
fn builtin(folded: &str) -> Option<Target> {
    let system = |exe, name| Target::System {
        exe,
        name,
        windows_dir: false,
    };
    Some(match folded {
        "notepad" | "bloc notes" | "blocnotes" => system("notepad.exe", "Notepad"),
        "calculator" | "calculatrice" | "calc" => system("calc.exe", "Calculator"),
        "paint" | "mspaint" => system("mspaint.exe", "Paint"),
        "file explorer" | "explorer" | "explorateur" | "explorateur de fichiers" | "explorateur windows" => {
            Target::System {
                exe: "explorer.exe",
                name: "File Explorer",
                windows_dir: true,
            }
        }
        "settings" | "parametres" | "reglages" | "windows settings" | "parametres windows" => Target::Settings,
        _ => return None,
    })
}

/// The target `open "name"` means, given the Start menu's shortcuts.
/// Matching, best first: a shortcut with exactly that name, an app of
/// Windows itself, then the shortest shortcut whose name holds those words
/// in a row ("chrome" finds "Google Chrome").
pub fn resolve(name: &str, shortcuts: &[PathBuf]) -> Result<Target, String> {
    let t = name.trim();
    if is_web_link(t) {
        return Ok(Target::Link(t.to_string()));
    }
    if t.is_empty() || t.starts_with('.') || t.contains([':', '\\', '/', '%', '"', '<', '>', '|', '*', '?']) {
        return Err(format!(
            "bad_command: open takes an app name or an http(s) link here, not \"{t}\""
        ));
    }
    let want = fold(t);
    let named: Vec<(String, &PathBuf)> = shortcuts
        .iter()
        .filter_map(|p| {
            let stem = fold(p.file_stem()?.to_str()?);
            (!stem.is_empty() && !is_uninstaller(&stem)).then_some((stem, p))
        })
        .collect();
    let best = |pred: &dyn Fn(&str) -> bool| {
        named
            .iter()
            .filter(|(s, _)| pred(s))
            .min_by_key(|(s, p)| (s.len(), p.as_os_str().len()))
            .map(|(_, p)| (*p).clone())
    };
    if let Some(p) = best(&|s| s == want) {
        return Ok(Target::Shortcut(p));
    }
    if let Some(b) = builtin(&want) {
        return Ok(b);
    }
    let words: Vec<&str> = want.split(' ').collect();
    if let Some(p) = best(&|s| {
        let have: Vec<&str> = s.split(' ').collect();
        have.windows(words.len()).any(|w| w == words.as_slice())
    }) {
        return Ok(Target::Shortcut(p));
    }
    Err(format!("open_not_found: no app named \"{t}\" in the Start menu"))
}

/// How long `open` waits for the app it opened to come to the front, and
/// for a web link to show in the browser. Live, Discord showed its window
/// seconds after the shortcut ran: the next screenshot did not show it yet
/// and the model opened it again turn after turn.
pub const APP_SHOW_WAIT: Duration = Duration::from_secs(4);
pub const LINK_SHOW_WAIT: Duration = Duration::from_millis(2500);
/// Once a new window is in front, this long more for its first paint.
pub const FIRST_PAINT: Duration = Duration::from_millis(300);
/// How often the window in front is read while waiting.
pub const SHOW_POLL: Duration = Duration::from_millis(100);

impl Target {
    /// How long opening this waits for it to show.
    pub fn show_wait(&self) -> Duration {
        match self {
            Target::Link(_) => LINK_SHOW_WAIT,
            _ => APP_SHOW_WAIT,
        }
    }
}

/// Wait until the window in front (`front`) is another than `before`, at
/// most `cap`, then `FIRST_PAINT` more. True when it changed. An app that was
/// already in front never changes it: the wait ends at `cap`, nothing more.
pub fn wait_until_shown<T: PartialEq>(
    before: T,
    mut front: impl FnMut() -> T,
    cap: Duration,
    mut sleep: impl FnMut(Duration),
) -> bool {
    let polls = (cap.as_millis() / SHOW_POLL.as_millis().max(1)).max(1);
    for _ in 0..polls {
        sleep(SHOW_POLL);
        if front() != before {
            sleep(FIRST_PAINT);
            return true;
        }
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    fn menu() -> Vec<PathBuf> {
        [
            r"%APPDATA%\Microsoft\Windows\Start Menu\Programs\Discord Inc\Discord.lnk",
            r"%APPDATA%\Microsoft\Windows\Start Menu\Programs\Discord Inc\Uninstall Discord.lnk",
            r"C:\ProgramData\Microsoft\Windows\Start Menu\Programs\Google Chrome.lnk",
            r"C:\ProgramData\Microsoft\Windows\Start Menu\Programs\Notepad++.lnk",
            r"C:\ProgramData\Microsoft\Windows\Start Menu\Programs\Visual Studio Code\Visual Studio Code.lnk",
        ]
        .iter()
        .map(|s| PathBuf::from(s.replace('\\', std::path::MAIN_SEPARATOR_STR)))
        .collect()
    }

    fn stem(t: &Target) -> String {
        t.describe().1
    }

    #[test]
    fn open_waits_for_a_new_window_in_front_then_its_first_paint() {
        let mut fronts = vec![1, 1, 1, 2].into_iter();
        let mut slept = Duration::ZERO;
        let shown = wait_until_shown(1, || fronts.next().unwrap_or(2), APP_SHOW_WAIT, |d| slept += d);
        assert!(shown);
        assert_eq!(slept, SHOW_POLL * 4 + FIRST_PAINT);
    }

    #[test]
    fn an_app_already_in_front_ends_the_wait_at_its_cap() {
        let mut slept = Duration::ZERO;
        let shown = wait_until_shown(7, || 7, LINK_SHOW_WAIT, |d| slept += d);
        assert!(!shown);
        assert_eq!(slept, LINK_SHOW_WAIT);
        assert!(Target::Link("https://example.com".into()).show_wait() < Target::Settings.show_wait());
    }

    #[test]
    fn an_app_name_finds_its_start_menu_shortcut_never_its_uninstaller() {
        let m = menu();
        assert_eq!(stem(&resolve("Discord", &m).unwrap()), "Discord");
        assert_eq!(stem(&resolve("  discord ", &m).unwrap()), "Discord");
        assert_eq!(stem(&resolve("chrome", &m).unwrap()), "Google Chrome");
        assert_eq!(stem(&resolve("visual-studio code", &m).unwrap()), "Visual Studio Code");
        assert_eq!(resolve("Discord", &m).unwrap().describe().0, "app");
        let only_uninstaller = vec![m[1].clone()];
        assert!(
            resolve("Discord", &only_uninstaller)
                .unwrap_err()
                .starts_with("open_not_found:")
        );
    }

    #[test]
    fn apps_of_windows_itself_open_in_english_or_french() {
        let m = menu();
        // Notepad++ is another app: "Notepad" is Windows' own.
        let notepad = resolve("Notepad", &m).unwrap();
        assert!(
            matches!(notepad, Target::System { exe: "notepad.exe", .. }),
            "{notepad:?}"
        );
        assert_eq!(resolve("Bloc-notes", &m).unwrap(), notepad);
        assert!(matches!(
            resolve("calculatrice", &m).unwrap(),
            Target::System { exe: "calc.exe", .. }
        ));
        assert!(matches!(
            resolve("Explorateur de fichiers", &m).unwrap(),
            Target::System { windows_dir: true, .. }
        ));
        assert_eq!(resolve("Paramètres", &m).unwrap(), Target::Settings);
    }

    #[test]
    fn links_open_and_paths_or_commands_never_do() {
        let m = menu();
        assert_eq!(
            resolve("https://discord.com/app", &m).unwrap().describe(),
            ("url".to_string(), "https://discord.com/app".to_string())
        );
        for bad in [
            r"C:\Windows\System32\cmd.exe",
            "cmd.exe /c del x",
            "file:///C:/x",
            "..\\x",
            "%COMSPEC%",
            "https://a b",
            "javascript:alert(1)",
            "",
        ] {
            let err = resolve(bad, &m).unwrap_err();
            assert!(err.starts_with("bad_command:"), "{bad}: {err}");
        }
        assert!(resolve("Spotify", &m).unwrap_err().starts_with("open_not_found:"));
    }

    #[test]
    fn names_fold_case_accents_and_separators() {
        assert_eq!(fold("  Bloc-Notes.exe "), "bloc notes");
        assert_eq!(fold("Paramètres"), "parametres");
        assert_eq!(fold("Visual_Studio  Code.lnk"), "visual studio code");
        assert!(is_web_link("HTTPS://example.com"));
        assert!(!is_web_link("https://"));
        assert!(!is_web_link("ftp://example.com"));
    }
}
