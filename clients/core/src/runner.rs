//! The command line both client binaries share.
//!
//! ```text
//! freefall-windows --fake [--brain ws://127.0.0.1:8765/v1/session] [--text "..."]
//!                  [--mode dry-run|background|drive] [--private NAME] [--seconds N]
//! ```
//!
//! Dry-run is the default. `--fake` uses the fake backends (fixture frame,
//! scripted accessibility tree, input recorder): nothing on this machine is
//! captured or touched. Without `--fake` the OS backends are used once they
//! exist. A headless client denies every confirmation.

use std::time::{Duration, Instant};

use crate::backend::Backends;
use crate::consent;
use crate::disclosure;
use crate::fakes;
use crate::owner;
use crate::privacy::{CaptureScope, TargetBinding, private_display};
use crate::protocol::{BrainEvent, DEFAULT_BRAIN_URL, Mode};
use crate::session::{ANOTHER_FREEFALL, Client, ClientConfig, UserMonitor};
use crate::transport::{Transport, WsTransport};
use crate::voice::{self, Talk};

#[derive(Debug, Clone, PartialEq)]
pub struct Args {
    pub brain: String,
    pub text: Option<String>,
    pub mode: Mode,
    pub private: Option<String>,
    pub fake: bool,
    pub seconds: u64,
    /// Accept the recipients the run names without being asked (real runs
    /// ask in the terminal before the first frame).
    pub yes: bool,
    /// Push to talk: hold the talk key and speak, again and again, until
    /// Esc twice. Instead of `--text`.
    pub voice: bool,
    /// Live: the microphone stays open and the brain's live model acts while
    /// the user speaks, until Esc twice. Instead of `--text` and `--voice`.
    pub live: bool,
}

pub fn parse_args(args: &[String]) -> Result<Args, String> {
    let mut a = Args {
        brain: DEFAULT_BRAIN_URL.into(),
        text: None,
        mode: Mode::DryRun,
        private: None,
        fake: false,
        seconds: 30,
        yes: false,
        voice: false,
        live: false,
    };
    let mut it = args.iter();
    while let Some(flag) = it.next() {
        let mut value = || it.next().cloned().ok_or(format!("{flag} needs a value"));
        match flag.as_str() {
            "--brain" => a.brain = value()?,
            "--text" => a.text = Some(value()?),
            "--mode" => a.mode = Mode::parse(&value()?).ok_or("mode is dry-run, background, guide or drive")?,
            "--private" => a.private = Some(value()?),
            "--seconds" => a.seconds = value()?.parse().map_err(|_| "seconds must be a number")?,
            "--fake" => a.fake = true,
            "--yes" => a.yes = true,
            "--voice" => a.voice = true,
            "--live" => a.live = true,
            "--help" | "-h" => return Err(USAGE.into()),
            other => return Err(format!("unknown argument {other}\n{USAGE}")),
        }
    }
    // Drive is allowed only by a client that brings the consent question
    // (RunHooks::drive_ask, asked in run_with_output before anything
    // connects); without one it is refused there.
    // Background acts only on a bound app, and only --private binds one: a full
    // screen session would answer every acting line with no_target_app (#1155).
    if a.mode == Mode::Background && a.private.is_none() {
        return Err("background mode acts on one app: add --private APP, for example --private notepad".into());
    }
    if a.text.as_ref().is_some_and(|text| text.trim().is_empty()) {
        return Err("--text needs a non-empty request".into());
    }
    if a.voice && a.text.is_some() {
        return Err("--voice and --text are two ways to ask: pick one".into());
    }
    if a.live && (a.voice || a.text.is_some()) {
        return Err("--live is its own way to ask (always listening): drop --voice and --text".into());
    }
    Ok(a)
}

pub const USAGE: &str = "usage: --fake [--brain URL] [--text TEXT | --voice | --live] [--mode dry-run|background|guide|drive] [--private NAME] [--seconds N] [--yes]";

/// The fake app instance `--private` binds to in fake runs.
pub const FAKE_TARGET: TargetBinding = TargetBinding {
    pid: 4242,
    start_time: 1,
};
const TASK_TIMEOUT: &str = "timed out before the task ended";
/// Brain errors that refuse the request itself: the model has no key, or a
/// scripted demo model was asked to act outside dry-run.
const REFUSED_REQUEST: [&str; 2] = ["missing_key", "dry_run_only"];
/// What a run without `--text` prints: it captured nothing.
pub const NO_SCREEN_SENT: &str = "connected, no screen sent (no --text: connection check only)";
/// Printed for a brain this launch did not start: it holds no token we
/// gave it, so it cannot prove what it is.
pub const NOT_VERIFIED: &str = "brain not verified: this launch did not start the brain";

/// The binaries' exit code for a run: 0 when the task finished (or there was
/// no task, only a connection check), 3 when another Freefall's brain refused
/// the run, 1 with the reason on stderr otherwise.
/// Lines already went to stdout, so a failed task still shows its results.
pub fn exit_code(result: Result<(), String>) -> i32 {
    match result {
        Ok(()) => 0,
        Err(e) => {
            eprintln!("error: {e}");
            if e.starts_with(ANOTHER_FREEFALL) {
                ANOTHER_FREEFALL_EXIT
            } else {
                1
            }
        }
    }
}

/// The exit code when another Freefall's brain refused this run: the Start
/// menu entry tells the user to close that Freefall instead of starting a
/// second brain that cannot get the port.
pub const ANOTHER_FREEFALL_EXIT: i32 = 3;

pub fn main(client_name: &str, real: fn() -> Result<Backends, String>) -> i32 {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let a = match parse_args(&args) {
        Ok(a) => a,
        Err(e) => {
            eprintln!("{e}");
            return 2;
        }
    };
    let backends = if a.fake {
        fakes::backends(a.private.as_ref().map(|_| FAKE_TARGET)).0
    } else {
        match real() {
            Ok(b) => b,
            Err(e) => {
                eprintln!("{e}");
                return 2;
            }
        }
    };
    let mut hooks = RunHooks::fake();
    if !a.fake {
        hooks.consent = Some(consent::Gate::terminal(a.yes));
    }
    exit_code(run_with_output(client_name, &a, backends, hooks, |line| {
        println!("{line}")
    }))
}

/// What an OS binary adds to [`run`]: the real Private-mode target and the
/// user-input monitor (low-level hooks on Windows).
pub struct RunHooks {
    /// The app instance `--private NAME` binds to.
    pub target: TargetBinding,
    /// User input from the OS monitor. The session owns it and polls it
    /// between brain messages and before every command (Esc twice stops
    /// everything, other input takes over).
    pub user_events: UserMonitor,
    /// The consent step before the first frame. None only for `--fake`
    /// runs, which send the fixture frame, never this computer's screen.
    pub consent: Option<consent::Gate>,
    /// The owner token of the brain this run started itself (Windows starts
    /// the bundled brain). None: the token a launcher put in the environment
    /// for this brain URL, if any (`owner::from_env`).
    pub owner_token: Option<String>,
    /// The talk key and microphone for `--voice`. None: this client cannot
    /// record, and `--voice` is refused before anything is shared.
    pub talk: Option<Talk>,
    /// Asks the user to allow drive mode for this run. None: drive mode is
    /// refused before anything connects.
    pub drive_ask: Option<consent::Ask>,
    /// Asks the user about each risky action. None: every confirmation is
    /// denied.
    pub confirmer: Option<Box<dyn crate::session::Confirmer>>,
    /// Opens apps and links for `open "..."` in drive mode. None: the
    /// brain is not told it can, and such a line is refused.
    pub launcher: Option<crate::session::Launcher>,
    /// Drive: reads the focused element before typing a space.
    pub focus: Option<crate::session::FocusReader>,
}

impl RunHooks {
    /// The hooks of a `--fake` run: the fake target, no user input, no
    /// consent step.
    pub fn fake() -> Self {
        RunHooks {
            target: FAKE_TARGET,
            user_events: Box::new(Vec::new),
            consent: None,
            owner_token: None,
            talk: None,
            drive_ask: None,
            confirmer: None,
            launcher: None,
            focus: None,
        }
    }
}

/// Connect, send one request, answer the brain until the task ends or time is up.
/// A timeout or a task the brain stopped is an error; its lines are dropped
/// (the binaries use [`run_with_output`], which prints them first).
pub fn run(client_name: &str, a: &Args, backends: Backends) -> Result<Vec<String>, String> {
    run_with(client_name, a, backends, RunHooks::fake())
}

/// [`run`] with a real target and a user-input monitor.
pub fn run_with(client_name: &str, a: &Args, backends: Backends, hooks: RunHooks) -> Result<Vec<String>, String> {
    let mut lines = Vec::new();
    run_with_output(client_name, a, backends, hooks, |line| lines.push(line))?;
    Ok(lines)
}

/// [`run_with`] that hands each line to `output` as it comes, so command
/// results and replies stay visible even when the task fails.
pub fn run_with_output(
    client_name: &str,
    a: &Args,
    backends: Backends,
    mut hooks: RunHooks,
    mut output: impl FnMut(String),
) -> Result<(), String> {
    // Don't submit a task the client would abandon at once.
    if a.text.is_some() && a.seconds == 0 {
        return Err(TASK_TIMEOUT.into());
    }
    // Drive: the user allows it before anything connects or is captured.
    if a.mode == Mode::Drive {
        let Some(ask) = hooks.drive_ask.as_mut() else {
            return Err("drive mode needs a consent question, which this client does not have".into());
        };
        consent::drive(ask, &mut output)?;
    }
    let mut cfg = ClientConfig::new(client_name);
    cfg.drive_consent = a.mode == Mode::Drive;
    // A brain this launch started proves its token before anything is sent
    // (Session::start fails otherwise); any other brain is named unverified.
    cfg.owner_token = hooks.owner_token.clone().or_else(|| owner::from_env(&a.brain));
    let verified = cfg.owner_token.is_some();
    cfg.mode = a.mode;
    if let Some(name) = &a.private {
        // Select once. Capture still checks the bound instance on every frame.
        let display = if cfg.platform.as_deref() == Some("windows") {
            match backends.capture.displays().as_slice() {
                [] => return Err("no display".into()),
                [only] => only.id,
                displays => private_display(hooks.target, displays, &backends.capture.windows())
                    .ok_or_else(|| format!("no visible window of {name:?} on any display"))?,
            }
        } else {
            1
        };
        cfg.scope = CaptureScope::Private {
            display,
            binding: hooks.target,
            name: name.clone(),
        };
    }
    let t = WsTransport::connect(&a.brain, Duration::from_secs(5))?;
    let mut c = Client::new(cfg, t, backends);
    c.set_user_monitor(hooks.user_events);
    if let Some(confirmer) = hooks.confirmer.take() {
        c.set_confirmer(confirmer);
    }
    if let Some(launcher) = hooks.launcher.take() {
        c.set_launcher(launcher);
    }
    if let Some(focus) = hooks.focus.take() {
        c.set_focus_reader(focus);
    }
    let created = c.start(Duration::from_secs(5))?;
    output(format!("session {} with {}", created.session, created.brain));
    if verified {
        output("brain verified: it is the brain this launch started".into());
    } else {
        output(format!("{NOT_VERIFIED} at {}", a.brain));
    }
    output(disclosure::line(&created, &disclosure::env_base_url));
    // No request, no frame: a bare launch (the Linux menu entry, the Windows
    // Start menu check) only checks the connection and sends no frame. The
    // binaries give such a run the fake backends, so no screen backend (on
    // Wayland, the screen-share dialog) is even opened.
    if (a.voice || a.live) && hooks.talk.is_none() {
        let flag = if a.live { "--live" } else { "--voice" };
        return Err(format!("{flag} needs a microphone, which this client does not have"));
    }
    if a.text.is_none() && !a.voice && !a.live {
        output(NO_SCREEN_SENT.into());
        return Ok(());
    }
    // Real runs: the user accepts the recipients before the first frame.
    if let Some(gate) = &mut hooks.consent {
        // A brain on another machine receives the screen itself.
        let mut recipients = disclosure::recipients(&created, &disclosure::env_base_url);
        recipients.extend(disclosure::brain_recipient(&a.brain));
        gate.check(&recipients, &mut output)?;
    }
    let sent = c.capture_once()?;
    for line in log_lines("capture", c.log.drain(..)) {
        output(line);
    }
    if !sent {
        // A refused first capture (Private-mode plan or guard) used to leave
        // no trace: the run exited 0 with nothing on screen (#793).
        output("first capture sent no frame".into());
    }
    let outcome = match (&a.text, hooks.talk.take()) {
        (Some(text), _) => {
            c.send_text(text)?;
            let start = Instant::now();
            wait_for_task(&mut c, Duration::from_secs(a.seconds), || start.elapsed())
        }
        (None, Some(talk)) if a.live => live_loop(&mut c, talk, &mut output),
        (None, Some(talk)) => voice_loop(&mut c, talk, Duration::from_secs(a.seconds), &mut output),
        (None, None) => unreachable!("checked above"),
    };
    // Exit: let go of anything the agent still holds (the Drop does it too,
    // for error paths; this one reports what was released).
    let released = c.release_input();
    for r in &c.results {
        output(format!(
            "{} ok={} {}",
            r.cmd_id,
            r.ok,
            r.error.as_deref().unwrap_or_default()
        ));
    }
    for s in &c.said {
        output(format!("say: {s}"));
    }
    if c.stopped() {
        output("stopped: Esc pressed twice".into());
    }
    if !released.is_empty() {
        output(format!("released: {}", released.join(", ")));
    }
    // Windows Background input refusals, one hint per command (public #900).
    for hint in c.refusal_hints() {
        output(hint);
    }
    // The rest of the session log: capture refusals, brain errors,
    // confirmations and release failures (public #907, #806).
    for line in log_lines("log", c.log.drain(..)) {
        output(line);
    }
    outcome
}

/// Session log lines for the terminal, each with `prefix`. A run whose
/// target stays hidden logs the same refusal on every capture, so repeats
/// in a row print once with a count.
pub fn log_lines(prefix: &str, log: impl IntoIterator<Item = String>) -> Vec<String> {
    let mut runs: Vec<(String, usize)> = Vec::new();
    for line in log {
        match runs.last_mut() {
            Some((last, n)) if *last == line => *n += 1,
            _ => runs.push((line, 1)),
        }
    }
    runs.into_iter()
        .map(|(line, n)| match n {
            1 => format!("{prefix}: {line}"),
            n => format!("{prefix}: {line} (x{n})"),
        })
        .collect()
}

/// How one spoken request ended.
#[derive(Debug, Clone, PartialEq)]
enum Turn {
    /// The task finished.
    Done,
    /// The user pressed Esc twice.
    UserStop,
    /// The brain ended the turn without a finished task: it heard nothing,
    /// was still transcribing, stopped the task or refused the request.
    Ended(String),
    /// `--seconds` ran out first.
    TimedOut,
}

/// Push to talk, request after request, until Esc twice (or the brain goes
/// away). The microphone is open only while the talk key is held. Each
/// request gets `budget` to finish, like `--seconds` for `--text`.
fn voice_loop<T: Transport>(
    c: &mut Client<T>,
    mut talk: Talk,
    budget: Duration,
    output: &mut impl FnMut(String),
) -> Result<(), String> {
    output(voice::TALK_HINT.into());
    loop {
        // Idle: answer the brain, watch Esc twice and the talk key.
        c.poll_user()?;
        if c.stopped() {
            return Ok(());
        }
        if let Some(BrainEvent::Error(e)) = c.pump(Duration::from_millis(30))? {
            output(format!("brain: {}", e.message));
        }
        c.log.clear(); // printed above, or only about the idle wait
        if !(talk.held)() {
            continue;
        }
        let pressed = Instant::now();
        // A frame of what the user looks at while asking.
        c.capture_once()?;
        talk.mic.start()?;
        output(voice::LISTENING_HINT.into());
        // The tap time counts from here, not from the press: the frame and
        // the microphone can take longer than a tap (a full-screen grab and
        // WASAPI start, live on Windows), and a tap released meanwhile was
        // read as a press of that length and sent nothing.
        let listening = Instant::now();
        let mut recorded = 0usize;
        let cap = Duration::from_secs(voice::MAX_TALK_SECONDS);
        // Held: push to talk, sent at release. Released before listening
        // started or within the tap time after: hands free, sent at the
        // next press.
        let mut hands_free = false;
        let mut was_held = true;
        while pressed.elapsed() < cap {
            let held = (talk.held)();
            if hands_free {
                if held && !was_held {
                    break;
                }
            } else if !held {
                if listening.elapsed() >= talk.tap {
                    break;
                }
                hands_free = true;
                output(voice::HANDS_FREE_HINT.into());
            }
            was_held = held;
            let pcm = talk.mic.read()?;
            recorded += pcm.len();
            c.send_audio(&pcm)?;
            c.poll_user()?;
            if c.stopped() {
                let _ = talk.mic.stop();
                return Ok(());
            }
            c.pump(Duration::from_millis(20))?;
        }
        let tail = talk.mic.stop()?;
        recorded += tail.len();
        c.send_audio(&tail)?;
        if pressed.elapsed() >= cap {
            output(format!(
                "talked over {} s: sending what was recorded",
                voice::MAX_TALK_SECONDS
            ));
        }
        // The screen as it is when the request is sent.
        c.capture_once()?;
        c.end_audio()?;
        output(format!(
            "sent {:.1} s of audio, transcribing...",
            recorded as f64 / voice::BYTES_PER_SECOND as f64
        ));
        let start = Instant::now();
        let turn = wait_for_turn(c, budget, || start.elapsed(), output)?;
        for r in c.results.drain(..) {
            output(format!(
                "{} ok={} {}",
                r.cmd_id,
                r.ok,
                r.error.as_deref().unwrap_or_default()
            ));
        }
        for s in c.said.drain(..) {
            output(format!("say: {s}"));
        }
        for line in log_lines("log", c.log.drain(..)) {
            output(line);
        }
        match turn {
            Turn::Done => output("done".into()),
            Turn::UserStop => return Ok(()),
            Turn::Ended(why) => output(format!("ended: {why}")),
            Turn::TimedOut => output(TASK_TIMEOUT.into()),
        }
        // Wait for the key to come up if it is still held, so one long
        // press is never sent twice.
        while (talk.held)() {
            c.poll_user()?;
            if c.stopped() {
                return Ok(());
            }
            c.pump(Duration::from_millis(30))?;
        }
        output(voice::TALK_HINT.into());
    }
}

/// How long the brain may take to connect its live model.
const LIVE_START_WAIT: Duration = Duration::from_secs(20);
/// Live stops by itself after this long without a word from the user or an
/// action, so a forgotten window does not stream the microphone for hours.
pub const LIVE_IDLE: Duration = Duration::from_secs(300);
/// After a mute, this much silence still goes out, so the model hears the
/// sentence end instead of waiting for it.
const MUTE_TAIL_BYTES: usize = voice::BYTES_PER_SECOND;

/// Live: the microphone stays open and the brain's live model hears the user
/// and sees about one frame a second, so it acts while they still speak.
/// Every action takes the same path as in push to talk (safety gate,
/// confirmations, Esc twice). A tap of the talk key mutes or unmutes the
/// microphone. Ends at Esc twice, when the brain turns Live off, or after
/// [`LIVE_IDLE`] without speech or action.
fn live_loop<T: Transport>(c: &mut Client<T>, mut talk: Talk, output: &mut impl FnMut(String)) -> Result<(), String> {
    output(voice::LIVE_STARTING.into());
    c.live_start()?;
    let asked = Instant::now();
    let fps = loop {
        c.poll_user()?;
        if c.stopped() {
            let _ = c.live_stop();
            return Ok(());
        }
        match c.pump(Duration::from_millis(100))? {
            Some(BrainEvent::LiveState(s)) if s.on => break s.fps.unwrap_or(1.0),
            Some(BrainEvent::LiveState(s)) => {
                let why = s.error.unwrap_or_else(|| "the brain said no".into());
                return Err(format!("Live did not start: {why}"));
            }
            Some(BrainEvent::Error(e)) => output(format!("brain: {}", e.message)),
            _ => {}
        }
        if asked.elapsed() >= LIVE_START_WAIT {
            let _ = c.live_stop();
            return Err(format!("Live did not start within {} s", LIVE_START_WAIT.as_secs()));
        }
    };
    c.log.clear();
    talk.mic.start()?;
    output(voice::LIVE_HINT.into());
    let result = live_session(c, &mut talk, frame_interval(fps), LIVE_IDLE, output);
    let _ = talk.mic.stop();
    let _ = c.live_stop();
    for line in log_lines("log", c.log.drain(..)) {
        output(line);
    }
    result
}

/// One frame every `1 / fps` seconds, between two and one every five seconds.
fn frame_interval(fps: f64) -> Duration {
    let fps = if fps.is_finite() { fps.clamp(0.2, 2.0) } else { 1.0 };
    Duration::from_secs_f64(1.0 / fps)
}

fn live_session<T: Transport>(
    c: &mut Client<T>,
    talk: &mut Talk,
    every: Duration,
    idle: Duration,
    output: &mut impl FnMut(String),
) -> Result<(), String> {
    let mut muted = false;
    let mut tail = 0usize;
    let mut was_held = (talk.held)();
    let mut last_frame: Option<Instant> = None;
    let mut last_activity = Instant::now();
    // The user's words so far: printed once the model has heard them out.
    let mut heard = String::new();
    loop {
        c.poll_user()?;
        if c.stopped() {
            flush_heard(&mut heard, output);
            return Ok(());
        }
        let held = (talk.held)();
        if held && !was_held {
            muted = !muted;
            tail = 0;
            output(if muted { voice::LIVE_MUTED } else { voice::LIVE_UNMUTED }.into());
        }
        was_held = held;
        let pcm = talk.mic.read()?;
        if !muted {
            c.send_audio(&pcm)?;
        } else if tail < MUTE_TAIL_BYTES {
            let n = pcm.len().min(MUTE_TAIL_BYTES - tail);
            tail += n;
            c.send_audio(&vec![0u8; n])?;
        }
        if last_frame.is_none_or(|t| t.elapsed() >= every) {
            c.capture_once()?;
            last_frame = Some(Instant::now());
        }
        match c.pump(Duration::from_millis(20))? {
            Some(BrainEvent::LiveTranscript(t)) if t.role == "user" => {
                last_activity = Instant::now();
                heard = t.text.trim().to_string();
                if t.is_final == Some(true) {
                    flush_heard(&mut heard, output);
                }
            }
            Some(BrainEvent::LiveTranscript(t)) if t.is_final == Some(true) => {
                flush_heard(&mut heard, output);
                if !t.text.trim().is_empty() {
                    output(format!("agent: {}", t.text.trim()));
                }
            }
            Some(BrainEvent::Commands(_)) => {
                last_activity = Instant::now();
                flush_heard(&mut heard, output);
            }
            Some(BrainEvent::LiveState(s)) if !s.on => {
                flush_heard(&mut heard, output);
                let why = s.error.unwrap_or_else(|| "the brain ended it".into());
                return Err(format!("Live stopped: {why}"));
            }
            Some(BrainEvent::Error(e)) => output(format!("brain: {}", e.message)),
            _ => {}
        }
        for r in c.results.drain(..) {
            output(format!(
                "{} ok={} {}",
                r.cmd_id,
                r.ok,
                r.error.as_deref().unwrap_or_default()
            ));
        }
        for line in log_lines("log", c.log.drain(..).filter(|l| !l.starts_with("no frame"))) {
            output(line);
        }
        if last_activity.elapsed() >= idle {
            flush_heard(&mut heard, output);
            output(format!("{} ({} min)", voice::LIVE_IDLE_STOP, idle.as_secs() / 60));
            return Ok(());
        }
    }
}

fn flush_heard(heard: &mut String, output: &mut impl FnMut(String)) {
    if !heard.is_empty() {
        output(format!("you: {}", std::mem::take(heard)));
    }
}

/// Answer the brain until the spoken request ends. Transport failures are
/// errors (the session is over); everything else is a [`Turn`].
fn wait_for_turn<T: Transport>(
    c: &mut Client<T>,
    budget: Duration,
    mut elapsed: impl FnMut() -> Duration,
    output: &mut impl FnMut(String),
) -> Result<Turn, String> {
    let mut last_frame = Duration::ZERO;
    let mut heard = false;
    loop {
        let remaining = budget.saturating_sub(elapsed());
        if remaining.is_zero() {
            return Ok(Turn::TimedOut);
        }
        c.poll_user()?;
        if c.stopped() {
            return Ok(Turn::UserStop);
        }
        let event = c.pump(remaining.min(Duration::from_millis(100)))?;
        if c.stopped() {
            return Ok(Turn::UserStop);
        }
        match event {
            Some(BrainEvent::TaskUpdated(t)) => {
                // The task's title is what the brain heard.
                if !heard {
                    heard = true;
                    output(format!("heard: {}", t.title));
                }
                match t.state.as_str() {
                    "done" => return Ok(Turn::Done),
                    "stopped" => return Ok(Turn::Ended("task stopped".into())),
                    _ => {}
                }
            }
            // No task will start: nothing heard, still transcribing, no
            // speech key, or the request refused.
            Some(BrainEvent::Error(e)) if e.code.starts_with("audio") || REFUSED_REQUEST.contains(&e.code.as_str()) => {
                return Ok(Turn::Ended(e.message));
            }
            _ => {}
        }
        let now = elapsed();
        if now >= budget {
            return Ok(Turn::TimedOut);
        }
        if now.saturating_sub(last_frame) >= Duration::from_secs(1) {
            c.capture_once()?;
            last_frame = elapsed();
        }
    }
}

/// Answer the brain until the task ends. `Ok` when it is done or the user
/// pressed Esc twice (their own stop, reported as a line); an error when the
/// brain stopped it or `budget` ran out. Polls take the remaining budget, so a
/// huge `--seconds` never overflows an `Instant`.
fn wait_for_task<T: Transport>(
    c: &mut Client<T>,
    budget: Duration,
    mut elapsed: impl FnMut() -> Duration,
) -> Result<(), String> {
    let mut last_frame = Duration::ZERO;
    loop {
        let remaining = budget.saturating_sub(elapsed());
        if remaining.is_zero() {
            break;
        }
        c.poll_user()?;
        if c.stopped() {
            return Ok(());
        }
        let event = c.pump(remaining.min(Duration::from_millis(100)))?;
        if c.stopped() {
            return Ok(()); // Esc twice while a batch ran
        }
        match event {
            Some(BrainEvent::TaskUpdated(t)) => match t.state.as_str() {
                "done" => return Ok(()),
                "stopped" => return Err("task stopped".into()),
                _ => {}
            },
            // The brain refused the request before any task existed: no task
            // will ever end, so stop now with its words instead of waiting
            // out --seconds and saying "timed out".
            Some(BrainEvent::Error(e)) if REFUSED_REQUEST.contains(&e.code.as_str()) => return Err(e.message),
            _ => {}
        }
        // A read can cross both the refresh interval and the task timeout.
        let now = elapsed();
        if now >= budget {
            break;
        }
        if now.saturating_sub(last_frame) >= Duration::from_secs(1) {
            c.capture_once()?;
            last_frame = elapsed();
        }
    }
    Err(TASK_TIMEOUT.into())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn log_lines_prefix_each_line_and_count_repeats() {
        // public #907: a hidden Private-mode target logs one refusal per
        // capture; the exit print says it once with a count.
        let log = [
            "no frame: NoTargetWindow",
            "no frame: NoTargetWindow",
            "brain error x: y",
            "no frame: NoTargetWindow",
        ];
        assert_eq!(
            log_lines("log", log.map(String::from)),
            [
                "log: no frame: NoTargetWindow (x2)",
                "log: brain error x: y",
                "log: no frame: NoTargetWindow",
            ]
        );
        assert!(log_lines("capture", Vec::new()).is_empty());
    }

    #[test]
    fn a_session_with_an_owner_token_needs_the_brains_matching_proof() {
        use crate::protocol::{encode, ev};
        use crate::transport::{Incoming, mem_pair};
        use serde_json::{Value, json};

        let token = "k".repeat(64);
        // `answer`: what the brain puts in owner_proof for the nonce it got.
        let start = |answer: fn(&str, &str) -> Option<String>| {
            let (transport, mut brain) = mem_pair();
            let brain_token = token.clone();
            let brain_side = std::thread::spawn(move || {
                let Ok(Some(Incoming::Text(create))) = brain.recv(Duration::from_secs(5)) else {
                    panic!("no session.create");
                };
                let create: Value = serde_json::from_str(&create).unwrap();
                let data = &create["data"];
                let nonce = data["owner_nonce"].as_str().unwrap().to_string();
                assert_eq!(nonce.len(), 64);
                assert_eq!(
                    data["owner_proof"].as_str().unwrap(),
                    owner::proof(&brain_token, owner::Role::App, &nonce),
                    "the client proves the token, never sends it"
                );
                assert!(!create.to_string().contains(&brain_token));
                let mut created = json!({"session": "s_1", "brain": "test"});
                if let Some(p) = answer(&brain_token, &nonce) {
                    created["owner_proof"] = p.into();
                }
                brain
                    .send_text(encode(ev::SESSION_CREATED, Some("s_1"), 0.0, 1, &created))
                    .unwrap();
            });
            let mut cfg = ClientConfig::new("test");
            cfg.owner_token = Some(token.clone());
            let mut c = Client::new(cfg, transport, fakes::backends(None).0);
            let result = c.start(Duration::from_secs(5)).map(|_| ());
            brain_side.join().unwrap();
            result
        };
        assert_eq!(start(|t, n| Some(owner::proof(t, owner::Role::Brain, n))), Ok(()));
        let not_ours = Err(crate::session::NOT_OURS.to_string());
        assert_eq!(start(|_, _| None), not_ours, "a brain without the token");
        // The app's proof sent back (a replay) is not the brain's.
        assert_eq!(start(|t, n| Some(owner::proof(t, owner::Role::App, n))), not_ours);
    }

    #[test]
    fn nothing_the_brain_sends_before_its_proof_is_acted_on() {
        use crate::protocol::{encode, ev};
        use crate::transport::{Incoming, mem_pair};
        use serde_json::{Value, json};

        let token = "k".repeat(64);
        let (transport, mut brain) = mem_pair();
        let brain_token = token.clone();
        let brain_side = std::thread::spawn(move || {
            let Ok(Some(Incoming::Text(create))) = brain.recv(Duration::from_secs(5)) else {
                panic!("no session.create");
            };
            let create: Value = serde_json::from_str(&create).unwrap();
            let nonce = create["data"]["owner_nonce"].as_str().unwrap().to_string();
            // Before session.created: a click, an element query and a
            // confirmation. A brain that is not ours must not get any of them run.
            let click = json!({"cmds": [{"cmd_id": "c_1", "line": "click 10 10", "mode": "background"}]});
            brain
                .send_text(encode(ev::COMMANDS, Some("s_1"), 0.0, 1, &click))
                .unwrap();
            let query = json!({"query_id": "q_1"});
            brain
                .send_text(encode(ev::AX_QUERY, Some("s_1"), 0.0, 2, &query))
                .unwrap();
            let confirm = json!({"confirm_id": "k_1", "summary": "send it", "countdown_s": 5.0});
            brain
                .send_text(encode(ev::CONFIRM_REQUEST, Some("s_1"), 0.0, 3, &confirm))
                .unwrap();
            let proof = owner::proof(&brain_token, owner::Role::Brain, &nonce);
            let created = json!({"session": "s_1", "brain": "test", "owner_proof": proof});
            brain
                .send_text(encode(ev::SESSION_CREATED, Some("s_1"), 0.0, 4, &created))
                .unwrap();
            // Everything the client sent after its session.create.
            let mut sent = Vec::new();
            while let Ok(Some(Incoming::Text(t))) = brain.recv(Duration::from_millis(300)) {
                sent.push(t);
            }
            sent
        });
        let (backends, h) = fakes::backends(Some(FAKE_TARGET));
        let mut cfg = ClientConfig::new("test");
        cfg.owner_token = Some(token);
        cfg.mode = Mode::Background;
        cfg.confirm = crate::safety::ConfirmPolicy::Approve;
        let mut c = Client::new(cfg, transport, backends);
        let created = c.start(Duration::from_secs(5)).unwrap();
        assert_eq!(created.session, "s_1");
        drop(c);
        let sent = brain_side.join().unwrap();
        assert!(sent.is_empty(), "nothing went back to the brain: {sent:?}");
        assert!(h.posted.borrow().is_empty(), "no input was posted");
        assert!(h.ax_reads.borrow().is_empty(), "no element table was read");
    }

    #[test]
    fn a_brain_that_serves_another_freefall_is_named_plainly() {
        use crate::session::ANOTHER_FREEFALL;
        assert_eq!(exit_code(Err(ANOTHER_FREEFALL.into())), ANOTHER_FREEFALL_EXIT);
        assert_eq!(exit_code(Err("cannot reach the brain: refused".into())), 1);
    }

    fn s(v: &[&str]) -> Vec<String> {
        v.iter().map(|x| x.to_string()).collect()
    }

    /// What a stub brain received: frames, and the kinds of text messages.
    struct Received {
        frames: usize,
        kinds: Vec<String>,
    }

    /// A WebSocket brain on a free loopback port that answers
    /// `session.created` with `created` and ends any task at once.
    fn stub_brain(created: serde_json::Value) -> (String, std::thread::JoinHandle<Received>) {
        use crate::protocol::{encode, ev};
        use tungstenite::Message;

        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("ws://{}/v1/session", listener.local_addr().unwrap());
        let handle = std::thread::spawn(move || {
            let (stream, _) = listener.accept().unwrap();
            stream.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
            let mut ws = tungstenite::accept(stream).unwrap();
            let mut got = Received {
                frames: 0,
                kinds: Vec::new(),
            };
            while let Ok(msg) = ws.read() {
                match msg {
                    Message::Binary(_) => got.frames += 1,
                    Message::Text(text) => {
                        let v: serde_json::Value = serde_json::from_str(&text).unwrap();
                        let kind = v["type"].as_str().unwrap_or_default().to_string();
                        let reply = match kind.as_str() {
                            ev::SESSION_CREATE => Some(encode(ev::SESSION_CREATED, Some("s_1"), 0.0, 1, &created)),
                            ev::INPUT_TEXT_APPEND => {
                                let task = serde_json::json!({"task_id": 1, "state": "done", "title": "t"});
                                Some(encode(ev::TASK_UPDATED, Some("s_1"), 1.0, 2, &task))
                            }
                            _ => None,
                        };
                        got.kinds.push(kind);
                        if let Some(reply) = reply {
                            ws.send(Message::text(reply)).unwrap();
                        }
                    }
                    Message::Close(_) => break,
                    _ => {}
                }
            }
            got
        });
        (url, handle)
    }

    fn anthropic_brain() -> serde_json::Value {
        serde_json::json!({
            "session": "s_1", "brain": "freefall/0.2",
            "provider": "anthropic:claude-sonnet-5", "decider": "local", "stt": "off", "voice_local": false
        })
    }

    /// The hooks of a real run, with a consent gate that answers `answers`
    /// in order and records each question.
    fn real_hooks(
        path: &std::path::Path,
        answers: &[Option<&str>],
    ) -> (RunHooks, std::rc::Rc<std::cell::RefCell<Vec<String>>>) {
        let asked = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
        let log = asked.clone();
        let mut answers: Vec<Option<String>> = answers.iter().rev().map(|a| a.map(String::from)).collect();
        let gate = consent::Gate::new(
            Some(path.to_path_buf()),
            false,
            Box::new(move |q: &str| {
                log.borrow_mut().push(q.to_string());
                answers.pop().flatten()
            }),
        );
        let hooks = RunHooks {
            consent: Some(gate),
            ..RunHooks::fake()
        };
        (hooks, asked)
    }

    fn consent_file(name: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("freefall-runner-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        dir.join(consent::FILE)
    }

    #[test]
    fn a_bare_launch_connects_and_sends_no_frame() {
        // The Linux menu entry runs `freefall` with no arguments: it used to
        // send one full-screen frame before looking at --text.
        let (url, brain) = stub_brain(anthropic_brain());
        let a = parse_args(&s(&["--brain", &url])).unwrap();
        let path = consent_file("bare");
        let (hooks, asked) = real_hooks(&path, &[]);
        let mut out = Vec::new();
        run_with_output("test", &a, fakes::backends(None).0, hooks, |l| out.push(l)).unwrap();
        let got = brain.join().unwrap();
        assert_eq!(got.frames, 0, "{out:?}");
        assert_eq!(got.kinds, [crate::protocol::ev::SESSION_CREATE]);
        assert!(
            out.iter().any(|l| l.starts_with("connected, no screen sent")),
            "{out:?}"
        );
        assert!(asked.borrow().is_empty(), "nothing to consent to");
    }

    #[test]
    fn a_real_run_names_the_recipients_and_waits_for_a_yes_before_the_first_frame() {
        let path = consent_file("ask");
        let args = |url: &str| parse_args(&s(&["--brain", url, "--text", "hi", "--seconds", "5"])).unwrap();

        // No one answers (no terminal): no frame, no request.
        let (url, brain) = stub_brain(anthropic_brain());
        let (hooks, asked) = real_hooks(&path, &[None]);
        let err = run_with_output("test", &args(&url), fakes::backends(None).0, hooks, |_| {}).unwrap_err();
        let got = brain.join().unwrap();
        assert!(err.starts_with("no screen sent"), "{err}");
        assert_eq!(got.frames, 0);
        assert_eq!(got.kinds, [crate::protocol::ev::SESSION_CREATE]);
        assert!(asked.borrow()[0].contains("to Anthropic"), "{:?}", asked.borrow());
        assert!(!path.exists());

        // Enter: the frame and the request go out, and the yes is kept.
        let (url, brain) = stub_brain(anthropic_brain());
        let (hooks, _) = real_hooks(&path, &[Some("\n")]);
        let mut out = Vec::new();
        run_with_output("test", &args(&url), fakes::backends(None).0, hooks, |l| out.push(l)).unwrap();
        let got = brain.join().unwrap();
        assert!(got.frames >= 1, "{out:?}");
        assert!(out.contains(&"consent: accepted for Anthropic".to_string()), "{out:?}");

        // The same recipients on the next run: no question.
        let (url, brain) = stub_brain(anthropic_brain());
        let (hooks, asked) = real_hooks(&path, &[]);
        run_with_output("test", &args(&url), fakes::backends(None).0, hooks, |_| {}).unwrap();
        assert!(brain.join().unwrap().frames >= 1);
        assert!(asked.borrow().is_empty());

        // A hosted safety check adds OpenAI: ask again before any frame.
        let mut more = anthropic_brain();
        more["decider"] = "openai:gpt-6-luna".into();
        let (url, brain) = stub_brain(more);
        let (hooks, asked) = real_hooks(&path, &[Some("n\n")]);
        let err = run_with_output("test", &args(&url), fakes::backends(None).0, hooks, |_| {}).unwrap_err();
        assert_eq!(err, "no screen sent: you did not accept");
        assert_eq!(brain.join().unwrap().frames, 0);
        assert!(asked.borrow()[0].contains("OpenAI is new"), "{:?}", asked.borrow());
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn yes_is_a_flag() {
        assert!(parse_args(&s(&["--yes"])).unwrap().yes);
        assert!(!parse_args(&s(&[])).unwrap().yes);
    }

    #[test]
    fn a_refused_request_ends_at_once_with_the_brains_words() {
        use crate::protocol::{encode, ev};
        use crate::transport::mem_pair;
        use serde_json::json;

        let cases = [
            (
                "freefall-windows/0.2",
                "missing_key",
                "No key for OpenRouter. Run setx OPENROUTER_API_KEY <your key> in a terminal, then start Freefall again.",
            ),
            (
                "freefall-linux/0.2",
                "missing_key",
                "No key for OpenRouter. Run export OPENROUTER_API_KEY=<your key>, then start Freefall from that terminal.",
            ),
            (
                "freefall-linux/0.2",
                "dry_run_only",
                "The demo model only runs in dry run.",
            ),
        ];
        for (client, code, message) in cases {
            let (transport, mut brain) = mem_pair();
            let mut c = Client::new(ClientConfig::new(client), transport, fakes::backends(None).0);
            let created = json!({"session": "s_1", "brain": "test"});
            brain
                .send_text(encode(ev::SESSION_CREATED, Some("s_1"), 0.0, 1, &created))
                .unwrap();
            c.start(Duration::from_secs(1)).unwrap();
            let error = json!({"code": code, "message": message});
            brain.send_text(encode(ev::ERROR, Some("s_1"), 1.0, 2, &error)).unwrap();
            // The clock stands still for a few reads: without the fix the
            // loop waits out the whole budget and says "timed out".
            let budget = Duration::from_secs(30);
            let mut clock = [0, 0, 0, 0].into_iter().map(Duration::from_secs);
            let outcome = wait_for_task(&mut c, budget, || clock.next().unwrap_or(budget));
            assert_eq!(outcome, Err(message.to_string()), "{client} {code}");
        }
    }

    #[test]
    fn refresh_only_while_the_task_is_pending() {
        use crate::protocol::{encode, ev};
        use crate::transport::mem_pair;
        use serde_json::json;

        let check = |states: &[&str], seconds, expected, frames| {
            let (transport, mut brain) = mem_pair();
            let (backends, h) = fakes::backends(Some(FAKE_TARGET));
            let mut cfg = ClientConfig::new("test");
            cfg.scope = CaptureScope::Private {
                display: 1,
                binding: FAKE_TARGET,
                name: "Fixture".into(),
            };
            let mut c = Client::new(cfg, transport, backends);
            let created = json!({"session": "s_1", "brain": "test"});
            brain
                .send_text(encode(ev::SESSION_CREATED, Some("s_1"), 0.0, 1, &created))
                .unwrap();
            c.start(Duration::from_secs(1)).unwrap();
            c.capture_once().unwrap();
            for (i, state) in states.iter().enumerate() {
                let task = json!({"task_id": 1, "state": state, "title": "test"});
                brain
                    .send_text(encode(ev::TASK_UPDATED, Some("s_1"), 1.0, i as u64 + 2, &task))
                    .unwrap();
            }
            // The first read reaches the one-second refresh boundary.
            let budget = Duration::from_secs(seconds);
            let mut clock = [0, 1, 1, 1].into_iter().map(Duration::from_secs);
            let outcome = wait_for_task(&mut c, budget, || clock.next().unwrap_or(budget));
            assert_eq!(outcome, expected);
            assert_eq!(*h.grabs.borrow(), frames);
            assert_eq!(h.ax_reads.borrow().len(), frames as usize);
        };
        check(&["done"], u64::MAX, Ok(()), 1);
        check(&["stopped"], 2, Err("task stopped".into()), 1);
        check(&["active"], 1, Err(TASK_TIMEOUT.into()), 1);
        check(&["active", "done"], 2, Ok(()), 2);
    }

    /// A scripted brain for push to talk: it counts the audio it gets and,
    /// at `input.audio.end`, answers with `reply` (task updates or an error).
    /// Returns (audio bytes, audio frames, screen frames, audio ends).
    fn voice_brain(
        mut brain: crate::transport::MemTransport,
        reply: Vec<(&'static str, serde_json::Value)>,
        answered: std::sync::Arc<std::sync::atomic::AtomicBool>,
    ) -> std::thread::JoinHandle<(usize, usize, usize, usize)> {
        use crate::media::{self, MediaKind};
        use crate::protocol::{encode, ev};
        use crate::transport::Incoming;
        std::thread::spawn(move || {
            let created = serde_json::json!({"session": "s_1", "brain": "test"});
            brain
                .send_text(encode(ev::SESSION_CREATED, Some("s_1"), 0.0, 1, &created))
                .unwrap();
            let (mut bytes, mut audio, mut screens, mut ends) = (0, 0, 0, 0);
            let mut id = 1;
            loop {
                match brain.recv(Duration::from_secs(10)).unwrap() {
                    Some(Incoming::Binary(b)) => match media::decode(&b).unwrap() {
                        (MediaKind::AudioIn, _, seq, pcm) => {
                            audio += 1;
                            assert_eq!(seq as usize, audio, "audio frames are numbered from 1");
                            assert_eq!(pcm.len() % 2, 0);
                            assert!(pcm.len() <= voice::MAX_CHUNK_BYTES);
                            bytes += pcm.len();
                        }
                        (MediaKind::ScreenFrame, ..) => screens += 1,
                        other => panic!("unexpected media {other:?}"),
                    },
                    Some(Incoming::Text(t)) if t.contains(ev::INPUT_AUDIO_END) => {
                        ends += 1;
                        for (kind, data) in &reply {
                            id += 1;
                            brain.send_text(encode(kind, Some("s_1"), 1.0, id, data)).unwrap();
                        }
                        answered.store(true, std::sync::atomic::Ordering::SeqCst);
                    }
                    Some(Incoming::Text(_)) => {}
                    Some(Incoming::Closed) | None => return (bytes, audio, screens, ends),
                }
            }
        })
    }

    /// Talk held for the first `presses` reads, then released; Esc twice
    /// once the brain has answered.
    fn voice_client(
        transport: crate::transport::MemTransport,
        answered: std::sync::Arc<std::sync::atomic::AtomicBool>,
    ) -> Client<crate::transport::MemTransport> {
        use crate::safety::{UserEvent, UserEventKind};
        let mut c = Client::new(ClientConfig::new("test"), transport, fakes::backends(None).0);
        c.start(Duration::from_secs(1)).unwrap();
        // Esc twice a few polls after the brain answered, so the answer is
        // read first.
        let mut after = 0;
        c.set_user_monitor(Box::new(move || {
            if !answered.load(std::sync::atomic::Ordering::SeqCst) {
                return vec![];
            }
            after += 1;
            if after != 5 {
                return vec![];
            }
            let esc = |t| UserEvent {
                kind: UserEventKind::KeyDown { escape: true },
                tag: 0,
                t,
            };
            vec![esc(1.0), esc(1.3)]
        }));
        c
    }

    fn held_for(presses: usize) -> Box<dyn FnMut() -> bool> {
        let mut calls = 0;
        Box::new(move || {
            calls += 1;
            calls <= presses
        })
    }

    #[test]
    fn push_to_talk_streams_the_audio_then_ends_it_and_prints_what_was_heard() {
        use crate::protocol::ev;
        use crate::transport::mem_pair;
        use serde_json::json;
        let answered = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let (transport, brain) = mem_pair();
        let reply = vec![
            (
                ev::TASK_UPDATED,
                json!({"task_id": 1, "state": "active", "title": "ouvre le Bloc-notes"}),
            ),
            (
                ev::TASK_UPDATED,
                json!({"task_id": 1, "state": "done", "title": "ouvre le Bloc-notes"}),
            ),
        ];
        let brain = voice_brain(brain, reply, answered.clone());
        let mut c = voice_client(transport, answered);
        // 0.2 s of tone in four 50 ms reads; the key is held for five checks.
        let mut mic = voice::FakeMic::tone(0.2);
        mic.open = false;
        let talk = Talk {
            held: held_for(5),
            mic: Box::new(mic),
            tap: Duration::ZERO,
        };
        let mut out = Vec::new();
        voice_loop(&mut c, talk, Duration::from_secs(5), &mut |l| out.push(l)).unwrap();
        assert!(c.stopped(), "Esc twice ends the loop");
        drop(c);
        let (bytes, audio, screens, ends) = brain.join().unwrap();
        assert_eq!(
            bytes,
            (voice::BYTES_PER_SECOND as f32 * 0.2) as usize,
            "all of the recording"
        );
        assert_eq!(audio, 4);
        assert_eq!(ends, 1, "one press, one request");
        assert!(screens >= 2, "a frame at the press and one at the release: {screens}");
        assert_eq!(out[0], voice::TALK_HINT);
        assert!(
            out.iter().any(|l| l == "sent 0.2 s of audio, transcribing..."),
            "{out:?}"
        );
        assert!(out.iter().any(|l| l == "heard: ouvre le Bloc-notes"), "{out:?}");
        assert!(out.iter().any(|l| l == "done"), "{out:?}");
    }

    #[test]
    fn a_tap_listens_hands_free_until_the_next_press_sends() {
        use crate::protocol::ev;
        use crate::transport::mem_pair;
        use serde_json::json;
        let answered = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let (transport, brain) = mem_pair();
        let reply = vec![(
            ev::TASK_UPDATED,
            json!({"task_id": 1, "state": "done", "title": "allume Discord"}),
        )];
        let brain = voice_brain(brain, reply, answered.clone());
        let mut c = voice_client(transport, answered);
        let mut mic = voice::FakeMic::tone(0.2);
        mic.open = false;
        // Pressed, released at once (a tap), five reads hands free, then
        // pressed again: that press sends.
        let mut keys = vec![true, false, false, false, false, false, true].into_iter();
        let talk = Talk {
            held: Box::new(move || keys.next().unwrap_or(false)),
            mic: Box::new(mic),
            tap: Duration::from_secs(60),
        };
        let mut out = Vec::new();
        voice_loop(&mut c, talk, Duration::from_secs(5), &mut |l| out.push(l)).unwrap();
        drop(c);
        let (bytes, _, _, ends) = brain.join().unwrap();
        assert_eq!(ends, 1, "one request, sent by the second press");
        assert_eq!(bytes, (voice::BYTES_PER_SECOND as f32 * 0.2) as usize, "all of it");
        assert!(out.iter().any(|l| l == voice::HANDS_FREE_HINT), "{out:?}");
        assert!(out.iter().any(|l| l == "heard: allume Discord"), "{out:?}");
    }

    /// A microphone that takes `delay` to start, like WASAPI after a
    /// full-screen grab on a real PC.
    struct SlowStart {
        inner: voice::FakeMic,
        delay: Duration,
    }

    impl voice::Microphone for SlowStart {
        fn start(&mut self) -> Result<(), String> {
            std::thread::sleep(self.delay);
            self.inner.start()
        }
        fn read(&mut self) -> Result<Vec<u8>, String> {
            self.inner.read()
        }
        fn stop(&mut self) -> Result<Vec<u8>, String> {
            self.inner.stop()
        }
    }

    #[test]
    fn a_tap_released_while_the_microphone_starts_is_still_a_tap() {
        use crate::protocol::ev;
        use crate::transport::mem_pair;
        use serde_json::json;
        let answered = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let (transport, brain) = mem_pair();
        let reply = vec![(
            ev::TASK_UPDATED,
            json!({"task_id": 1, "state": "done", "title": "ouvre Discord"}),
        )];
        let brain = voice_brain(brain, reply, answered.clone());
        let mut c = voice_client(transport, answered);
        let mut inner = voice::FakeMic::tone(0.2);
        inner.open = false;
        // Starting takes longer than a tap: the key is already up when
        // listening begins. Before the fix that read as a 300 ms press, sent
        // nothing, and the next press started a second request.
        let mic = SlowStart {
            inner,
            delay: Duration::from_millis(300),
        };
        let mut keys = vec![true, false, false, false, false, false, true].into_iter();
        let talk = Talk {
            held: Box::new(move || keys.next().unwrap_or(false)),
            mic: Box::new(mic),
            tap: Duration::from_millis(200),
        };
        let mut out = Vec::new();
        voice_loop(&mut c, talk, Duration::from_secs(5), &mut |l| out.push(l)).unwrap();
        drop(c);
        let (bytes, _, _, ends) = brain.join().unwrap();
        assert!(out.iter().any(|l| l == voice::HANDS_FREE_HINT), "{out:?}");
        assert_eq!(ends, 1, "one request, sent by the second press");
        assert_eq!(bytes, (voice::BYTES_PER_SECOND as f32 * 0.2) as usize, "all of it");
    }

    #[test]
    fn nothing_heard_ends_the_turn_and_waits_for_the_next_press() {
        use crate::protocol::ev;
        use crate::transport::mem_pair;
        use serde_json::json;
        let answered = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let (transport, brain) = mem_pair();
        let reply = vec![(ev::ERROR, json!({"code": "audio", "message": "No speech heard"}))];
        let brain = voice_brain(brain, reply, answered.clone());
        let mut c = voice_client(transport, answered);
        let talk = Talk {
            held: held_for(2),
            mic: Box::new(voice::FakeMic::tone(0.05)),
            tap: Duration::ZERO,
        };
        let mut out = Vec::new();
        voice_loop(&mut c, talk, Duration::from_secs(30), &mut |l| out.push(l)).unwrap();
        drop(c);
        let (_, _, _, ends) = brain.join().unwrap();
        assert_eq!(ends, 1);
        assert!(out.iter().any(|l| l == "ended: No speech heard"), "{out:?}");
        assert!(!out.iter().any(|l| l.contains("timed out")), "{out:?}");
        assert_eq!(
            out.last().map(String::as_str),
            Some(voice::TALK_HINT),
            "ready for the next press"
        );
    }

    /// What a scripted Live brain saw.
    #[derive(Debug, Default)]
    struct LiveSeen {
        starts: usize,
        stops: usize,
        audio_bytes: usize,
        silent_bytes: usize,
        screens: usize,
    }

    /// A scripted Live brain: answers `live.start` with `state`, and after
    /// `after` audio frames sends `reply` once and sets `answered`.
    fn live_brain(
        mut brain: crate::transport::MemTransport,
        state: serde_json::Value,
        after: usize,
        reply: Vec<(&'static str, serde_json::Value)>,
        answered: std::sync::Arc<std::sync::atomic::AtomicBool>,
    ) -> std::thread::JoinHandle<LiveSeen> {
        use crate::media::{self, MediaKind};
        use crate::protocol::{encode, ev};
        use crate::transport::Incoming;
        std::thread::spawn(move || {
            let created = serde_json::json!({"session": "s_1", "brain": "test"});
            brain
                .send_text(encode(ev::SESSION_CREATED, Some("s_1"), 0.0, 1, &created))
                .unwrap();
            let mut seen = LiveSeen::default();
            let (mut id, mut frames, mut sent) = (1, 0, false);
            loop {
                match brain.recv(Duration::from_secs(10)).unwrap() {
                    Some(Incoming::Binary(b)) => match media::decode(&b).unwrap() {
                        (MediaKind::AudioIn, _, _, pcm) => {
                            frames += 1;
                            seen.audio_bytes += pcm.len();
                            if pcm.iter().all(|&x| x == 0) {
                                seen.silent_bytes += pcm.len();
                            }
                            if frames >= after && !sent {
                                sent = true;
                                for (kind, data) in &reply {
                                    id += 1;
                                    brain.send_text(encode(kind, Some("s_1"), 1.0, id, data)).unwrap();
                                }
                                answered.store(true, std::sync::atomic::Ordering::SeqCst);
                            }
                        }
                        (MediaKind::ScreenFrame, ..) => seen.screens += 1,
                        other => panic!("unexpected media {other:?}"),
                    },
                    Some(Incoming::Text(t)) if t.contains(ev::LIVE_START) => {
                        seen.starts += 1;
                        id += 1;
                        brain
                            .send_text(encode(ev::LIVE_STATE, Some("s_1"), 1.0, id, &state))
                            .unwrap();
                    }
                    Some(Incoming::Text(t)) if t.contains(ev::LIVE_STOP) => seen.stops += 1,
                    Some(Incoming::Text(_)) => {}
                    Some(Incoming::Closed) | None => return seen,
                }
            }
        })
    }

    #[test]
    fn live_streams_the_microphone_and_frames_prints_what_was_said_and_ends_at_esc() {
        use crate::protocol::ev;
        use crate::transport::mem_pair;
        use serde_json::json;
        let answered = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let (transport, brain) = mem_pair();
        let reply = vec![
            (
                ev::LIVE_TRANSCRIPT,
                json!({"role": "user", "text": "ouvre", "final": false}),
            ),
            (
                ev::LIVE_TRANSCRIPT,
                json!({"role": "user", "text": "ouvre Discord", "final": false}),
            ),
            (
                ev::LIVE_TRANSCRIPT,
                json!({"role": "agent", "text": "J'ouvre", "final": false}),
            ),
            (
                ev::LIVE_TRANSCRIPT,
                json!({"role": "agent", "text": "J'ouvre Discord", "final": true}),
            ),
        ];
        let state = json!({"on": true, "provider": "fake-live", "fps": 1, "audio_rate": 24000});
        let brain = live_brain(brain, state, 2, reply, answered.clone());
        let mut c = voice_client(transport, answered);
        let talk = Talk {
            held: Box::new(|| false),
            mic: Box::new(voice::FakeMic::tone(0.2)),
            tap: voice::TAP,
        };
        let mut out = Vec::new();
        live_loop(&mut c, talk, &mut |l| out.push(l)).unwrap();
        assert!(c.stopped(), "Esc twice ends Live");
        drop(c);
        let seen = brain.join().unwrap();
        assert_eq!((seen.starts, seen.stops), (1, 1), "live.stop is sent at the end");
        assert_eq!(seen.audio_bytes, (voice::BYTES_PER_SECOND as f32 * 0.2) as usize);
        assert_eq!(seen.silent_bytes, 0);
        assert!(seen.screens >= 1, "a frame once Live is on");
        assert_eq!(out[0], voice::LIVE_STARTING);
        assert!(out.iter().any(|l| l == voice::LIVE_HINT), "{out:?}");
        let said: Vec<&String> = out
            .iter()
            .filter(|l| l.starts_with("you:") || l.starts_with("agent:"))
            .collect();
        assert_eq!(
            said,
            ["you: ouvre Discord", "agent: J'ouvre Discord"],
            "only whole sentences: {out:?}"
        );
    }

    #[test]
    fn a_tap_in_live_mutes_the_microphone_after_one_second_of_silence() {
        use crate::transport::mem_pair;
        use serde_json::json;
        let answered = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let (transport, brain) = mem_pair();
        let state = json!({"on": true, "provider": "fake-live", "fps": 1});
        // 2 s of tone in 40 reads. The first key read is the state at the
        // start; the key goes down before the second read: muted from there. The brain answers after the first 20 frames out.
        let brain = live_brain(brain, state, 20, vec![], answered.clone());
        let mut c = voice_client(transport, answered);
        let mut keys = vec![false, false, true, true, false].into_iter();
        let talk = Talk {
            held: Box::new(move || keys.next().unwrap_or(false)),
            mic: Box::new(voice::FakeMic::tone(2.0)),
            tap: voice::TAP,
        };
        let mut out = Vec::new();
        live_loop(&mut c, talk, &mut |l| out.push(l)).unwrap();
        drop(c);
        let seen = brain.join().unwrap();
        let chunk = voice::BYTES_PER_SECOND / 20;
        assert!(out.iter().any(|l| l == voice::LIVE_MUTED), "{out:?}");
        assert!(
            !out.iter().any(|l| l == voice::LIVE_UNMUTED),
            "one press, one toggle: {out:?}"
        );
        assert_eq!(
            seen.audio_bytes - seen.silent_bytes,
            chunk,
            "one read of voice, then muted"
        );
        assert_eq!(
            seen.silent_bytes,
            voice::BYTES_PER_SECOND,
            "one second of silence, then nothing"
        );
    }

    #[test]
    fn live_refused_by_the_brain_says_why_and_never_opens_the_microphone() {
        use crate::transport::mem_pair;
        use serde_json::json;
        let answered = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let (transport, brain) = mem_pair();
        let state = json!({"on": false, "provider": "gemini-live-1", "error": "no GEMINI_API_KEY"});
        let brain = live_brain(brain, state, 1, vec![], answered.clone());
        let mut c = voice_client(transport, answered);
        let mic = voice::FakeMic::tone(0.1);
        let talk = Talk {
            held: Box::new(|| false),
            mic: Box::new(mic),
            tap: voice::TAP,
        };
        let err = live_loop(&mut c, talk, &mut |_| {}).unwrap_err();
        assert_eq!(err, "Live did not start: no GEMINI_API_KEY");
        drop(c);
        assert_eq!(brain.join().unwrap().audio_bytes, 0, "nothing recorded");
    }

    #[test]
    fn live_stops_by_itself_when_nobody_speaks() {
        use crate::transport::mem_pair;
        use serde_json::json;
        let answered = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let (transport, brain) = mem_pair();
        let brain = live_brain(brain, json!({"on": true}), usize::MAX, vec![], answered.clone());
        let mut c = voice_client(transport, answered);
        let mut talk = Talk {
            held: Box::new(|| false),
            mic: Box::new(voice::FakeMic::tone(0.1)),
            tap: voice::TAP,
        };
        talk.mic.start().unwrap();
        let mut out = Vec::new();
        live_session(
            &mut c,
            &mut talk,
            Duration::from_secs(1),
            Duration::from_millis(50),
            &mut |l| out.push(l),
        )
        .unwrap();
        assert!(out.last().unwrap().starts_with(voice::LIVE_IDLE_STOP), "{out:?}");
        drop(c);
        brain.join().unwrap();
    }

    #[test]
    fn live_is_its_own_flag_and_needs_a_microphone() {
        assert!(parse_args(&s(&["--live"])).unwrap().live);
        for other in [&["--live", "--voice"][..], &["--live", "--text", "hi"]] {
            assert!(parse_args(&s(other)).unwrap_err().contains("--live is its own way"));
        }
        assert_eq!(frame_interval(1.0), Duration::from_secs(1));
        assert_eq!(frame_interval(50.0), Duration::from_millis(500), "at most two a second");
        assert_eq!(frame_interval(f64::NAN), Duration::from_secs(1));
        let (url, _brain) = stub_brain(anthropic_brain());
        let a = Args {
            live: true,
            ..parse_args(&s(&["--brain", &url])).unwrap()
        };
        let err = run_with_output("test", &a, fakes::backends(None).0, RunHooks::fake(), |_| {}).unwrap_err();
        assert!(err.contains("--live needs a microphone"), "{err}");
    }

    #[test]
    fn voice_is_a_flag_apart_from_text_and_needs_a_microphone() {
        assert!(parse_args(&s(&["--voice"])).unwrap().voice);
        assert!(!parse_args(&s(&[])).unwrap().voice);
        assert!(
            parse_args(&s(&["--voice", "--text", "hi"]))
                .unwrap_err()
                .contains("pick one")
        );
        let (url, _brain) = stub_brain(anthropic_brain());
        let a = Args {
            voice: true,
            ..parse_args(&s(&["--brain", &url])).unwrap()
        };
        let err = run_with_output("test", &a, fakes::backends(None).0, RunHooks::fake(), |_| {}).unwrap_err();
        assert!(err.contains("needs a microphone"), "{err}");
    }

    #[test]
    fn drive_is_asked_before_anything_connects() {
        // No consent question: refused, and nothing tried to connect (the
        // brain URL is unreachable on purpose).
        let a = parse_args(&s(&[
            "--fake",
            "--mode",
            "drive",
            "--text",
            "hi",
            "--brain",
            "ws://127.0.0.1:9/v1/session",
        ]))
        .unwrap();
        let err = run_with_output("test", &a, fakes::backends(None).0, RunHooks::fake(), |_| {}).unwrap_err();
        assert!(err.contains("consent question"), "{err}");
        // A "no": refused before connecting.
        let hooks = RunHooks {
            drive_ask: Some(Box::new(|_| Some("non\n".into()))),
            ..RunHooks::fake()
        };
        let err = run_with_output("test", &a, fakes::backends(None).0, hooks, |_| {}).unwrap_err();
        assert!(err.contains("not allowed"), "{err}");
        // "drive": allowed, then the connection is tried.
        let hooks = RunHooks {
            drive_ask: Some(Box::new(|_| Some("drive\n".into()))),
            ..RunHooks::fake()
        };
        let mut out = Vec::new();
        let err = run_with_output("test", &a, fakes::backends(None).0, hooks, |l| out.push(l)).unwrap_err();
        assert!(err.contains("brain") && !err.contains("drive"), "{err}");
        assert_eq!(out, ["drive: allowed for this run"]);
    }

    #[test]
    fn dry_run_is_the_default_and_drive_parses() {
        let a = parse_args(&s(&["--fake", "--text", "hi"])).unwrap();
        assert_eq!(
            (a.mode, a.fake, a.brain.as_str()),
            (Mode::DryRun, true, DEFAULT_BRAIN_URL)
        );
        assert!(parse_args(&s(&["--text", "  "])).is_err());
        assert_eq!(
            parse_args(&s(&["--mode", "drive"])).unwrap().mode,
            Mode::Drive,
            "allowed by the consent question, not here"
        );
        assert!(
            parse_args(&s(&["--mode", "background"]))
                .unwrap_err()
                .contains("--private"),
            "full screen binds no app, so background could never act"
        );
        for mode in ["dry-run", "guide"] {
            assert!(parse_args(&s(&["--mode", mode])).is_ok(), "{mode} needs no --private");
        }
        assert!(parse_args(&s(&["--mode"])).is_err());
        assert!(parse_args(&s(&["--bogus"])).is_err());
        assert_eq!(
            parse_args(&s(&["--mode", "background", "--private", "FixtureApp"]))
                .unwrap()
                .private
                .as_deref(),
            Some("FixtureApp")
        );
    }
}
