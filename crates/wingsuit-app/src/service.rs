//! The always-on part: the voice runtime on a background thread, its events
//! turned into status for the UI and into the activation glow.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use wingsuit_agent::{Activation, AgentConfig, AgentEvent, Target};

use crate::platform;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum State {
    Stopped,
    Idle,
    Listening,
    Working,
    Asking,
}

/// How a command ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Outcome {
    Done,
    /// It said why it couldn't.
    Failed,
    /// Stopped by the user.
    Stopped,
    /// Ended without finishing or saying why.
    Unfinished,
}

/// One thing the user asked for (this session).
#[derive(Debug, Clone)]
pub struct Command {
    pub text: String,
    pub at: Instant,
    /// None while it's being carried out.
    pub outcome: Option<Outcome>,
    /// What Wingsuit said about it.
    pub note: Option<String>,
}

/// What the UI shows.
#[derive(Debug, Clone)]
pub struct Status {
    pub state: State,
    pub heard: Option<String>,
    pub partial: Option<String>,
    pub last_action: Option<String>,
    pub question: Option<String>,
    /// The commands heard, oldest first (the last 30).
    pub history: VecDeque<Command>,
    pub log: VecDeque<String>,
    pub error: Option<String>,
    pub commands: u32,
}

impl Default for Status {
    fn default() -> Self {
        Self {
            state: State::Stopped,
            heard: None,
            partial: None,
            last_action: None,
            question: None,
            history: VecDeque::new(),
            log: VecDeque::new(),
            error: None,
            commands: 0,
        }
    }
}

/// Sample status for `--preview demo`: a few commands, and a state that
/// changes every 3 s (`t`: seconds).
pub fn demo_status(t: f32) -> Status {
    let at = |secs: u64| Instant::now().checked_sub(Duration::from_secs(secs)).unwrap_or_else(Instant::now);
    let command = |text: &str, secs: u64, outcome: Outcome, note: Option<&str>| Command { text: text.into(), at: at(secs), outcome: Some(outcome), note: note.map(Into::into) };
    let mut s = Status {
        state: State::Idle,
        commands: 4,
        history: VecDeque::from([
            command("Open my last invoice and send it to Marco", 840, Outcome::Done, Some("Sent to Marco Rossi")),
            command("Turn on Wi-Fi", 300, Outcome::Done, Some("Wi-Fi is already on")),
            command("Delete the draft", 95, Outcome::Stopped, None),
            command("Press send", 20, Outcome::Failed, Some("Couldn't find the Send button")),
        ]),
        ..Default::default()
    };
    match (t / 3.0) as u32 % 4 {
        1 => {
            s.state = State::Listening;
            s.partial = Some("open my last invoice and".into());
        }
        2 => {
            s.state = State::Working;
            s.heard = Some("Open my last invoice and send it to Marco".into());
            s.last_action = Some("opened Mail".into());
        }
        3 => {
            s.state = State::Asking;
            s.question = Some("Which Marco: Rossi or Bianchi?".into());
        }
        _ => {}
    }
    s
}

/// `wingsuit.log` in Wingsuit's data folder (%APPDATA%\wingsuit,
/// ~/Library/Application Support/wingsuit).
pub fn log_path() -> std::path::PathBuf {
    wingsuit_agent::settings::dir().join("wingsuit.log")
}

/// Append a line to the log file (trimmed to the last ~1 MB past 2 MB).
pub fn append_log(line: &str) {
    use std::io::Write;
    let p = log_path();
    if let Some(d) = p.parent() {
        let _ = std::fs::create_dir_all(d);
    }
    if std::fs::metadata(&p).map(|m| m.len() > 2_000_000).unwrap_or(false)
        && let Ok(all) = std::fs::read(&p)
    {
        let _ = std::fs::write(&p, &all[all.len() - 1_000_000..]);
    }
    if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(&p) {
        let secs = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0);
        let _ = writeln!(f, "[{secs}] {line}");
    }
}

pub struct Service {
    pub status: Arc<Mutex<Status>>,
    stop: Arc<AtomicBool>,
    thread: Option<std::thread::JoinHandle<()>>,
    /// The settings it runs with (JSON), to tell a restart from a no-op.
    running_with: Option<String>,
}

impl Service {
    pub fn new() -> Self {
        Self { status: Arc::new(Mutex::new(Status::default())), stop: Arc::new(AtomicBool::new(true)), thread: None, running_with: None }
    }

    pub fn running(&self) -> bool {
        self.thread.as_ref().is_some_and(|t| !t.is_finished())
    }

    /// Listen with these settings: restarts if they changed, does nothing if
    /// it already runs with them (startup, onboarding's "Try it" and
    /// "Finish", Resume and regained permissions can all ask for it; one
    /// microphone listener at a time).
    pub fn start(&mut self, activation: Activation, agent: AgentConfig) {
        let with = serde_json::to_string(&(&activation, &agent)).ok();
        if self.running() && with.is_some() && self.running_with == with {
            return;
        }
        self.stop();
        self.running_with = with;
        let stop = Arc::new(AtomicBool::new(false));
        self.stop = stop.clone();
        let status = self.status.clone();
        status.lock().unwrap().state = State::Idle;
        status.lock().unwrap().error = None;
        self.thread = Some(
            std::thread::Builder::new()
                .name("wingsuit-service".into())
                .spawn(move || run(activation, agent, stop, status))
                .expect("spawn service thread"),
        );
    }

    pub fn stop(&mut self) {
        self.running_with = None;
        self.stop.store(true, Ordering::SeqCst);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
        self.status.lock().unwrap().state = State::Stopped;
    }
}

impl Drop for Service {
    fn drop(&mut self) {
        self.stop();
    }
}

fn run(activation: Activation, agent: AgentConfig, stop: Arc<AtomicBool>, status: Arc<Mutex<Status>>) {
    let rt = match tokio::runtime::Builder::new_multi_thread().enable_all().build() {
        Ok(rt) => rt,
        Err(e) => {
            status.lock().unwrap().error = Some(format!("{e}"));
            return;
        }
    };
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<AgentEvent>();
    wingsuit_agent::events::install(Some(tx), false);
    let glow = platform::glow::Glow::start().ok();
    // What's being heard, at the top centre of the screen.
    let caption = platform::caption::Caption::start().ok();
    let status_end = status.clone();
    rt.block_on(async move {
        let st = status.clone();
        let events = tokio::spawn(async move {
            use platform::caption::CaptionKind;
            use platform::glow::GlowMode;
            let cap = |f: &dyn Fn(&platform::caption::Caption)| {
                if let Some(c) = &caption {
                    f(c);
                }
            };
            // The glow marks being called: every "Hey Wingsuit" (and the first
            // push-to-talk of a conversation) sends one ripple in from the
            // edges, which then disappears. Follow-ups without the wake
            // phrase, work and questions show nothing (an always-on edge
            // effect gets too much when you keep talking).
            let mut in_conversation = false;
            // Push-to-talk only (no wake word) never gets FollowUpEnded: a
            // conversation also ends after this long quiet after a command.
            const QUIET_ENDS: Duration = Duration::from_secs(12);
            let mut quiet_since: Option<Instant> = None;
            // This command: what Wingsuit said about it (shown when it ends),
            // and whether the stop hint is up.
            let mut said: Option<String> = None;
            let mut hinted = false;
            // Moving the mouse stops the agent only while its cursor shows.
            let hint = if agent.no_overlay { "to stop" } else { "" };
            loop {
                let ev = tokio::time::timeout(Duration::from_millis(100), rx.recv()).await;
                if quiet_since.is_some_and(|t| t.elapsed() >= QUIET_ENDS) {
                    quiet_since = None;
                    in_conversation = false;
                }
                let ev = match ev {
                    Ok(Some(ev)) => ev,
                    Ok(None) => break,
                    Err(_) => continue,
                };
                let mut s = st.lock().unwrap();
                let glow_mode = match &ev {
                    AgentEvent::Woke => {
                        quiet_since = None;
                        in_conversation = true;
                        cap(&|c| {
                            c.show("", CaptionKind::Partial);
                            c.hide_after(Duration::from_secs(6));
                        });
                        s.state = State::Listening;
                        s.partial = None;
                        Some(GlowMode::Ripple)
                    }
                    AgentEvent::Listening => {
                        quiet_since = None;
                        cap(&|c| {
                            c.show("", CaptionKind::Partial);
                            c.hide_after(Duration::from_secs(6));
                        });
                        s.state = State::Listening;
                        s.partial = None;
                        if in_conversation {
                            None
                        } else {
                            in_conversation = true;
                            Some(GlowMode::Ripple)
                        }
                    }
                    AgentEvent::Partial(t) => {
                        // (Hides by itself if the speech is dropped: no Heard follows.)
                        cap(&|c| {
                            c.show(t, CaptionKind::Partial);
                            c.hide_after(Duration::from_secs(4));
                        });
                        s.partial = Some(t.clone());
                        None
                    }
                    AgentEvent::Heard(t) => {
                        cap(&|c| c.show(t, CaptionKind::Working));
                        said = None;
                        hinted = false;
                        s.heard = Some(t.clone());
                        s.partial = None;
                        s.last_action = None;
                        s.commands += 1;
                        s.history.push_back(Command { text: t.clone(), at: Instant::now(), outcome: None, note: None });
                        while s.history.len() > 30 {
                            s.history.pop_front();
                        }
                        None
                    }
                    AgentEvent::Working(_) => {
                        quiet_since = None;
                        s.state = State::Working;
                        None
                    }
                    AgentEvent::Acting(a) => {
                        // Once it starts clicking: how to stop it.
                        if !hinted {
                            hinted = true;
                            cap(&|c| c.show(hint, CaptionKind::StopHint));
                        }
                        s.last_action = Some(a.clone());
                        None
                    }
                    AgentEvent::Confirm(q) => {
                        cap(&|c| c.show(q, CaptionKind::Confirm));
                        s.state = State::Asking;
                        s.question = Some(q.clone());
                        None
                    }
                    AgentEvent::Asking(q) => {
                        cap(&|c| c.show(q, CaptionKind::Asking));
                        s.state = State::Asking;
                        s.question = Some(q.clone());
                        None
                    }
                    AgentEvent::Answered(t) => {
                        // Shown like a command while the agent goes on with it.
                        cap(&|c| c.show(t, CaptionKind::Working));
                        s.state = State::Working;
                        s.question = None;
                        s.partial = None;
                        s.log.push_back(format!("you: {t}"));
                        None
                    }
                    AgentEvent::Say(t) => {
                        said = Some(t.clone());
                        s.log.push_back(format!("wingsuit: {t}"));
                        None
                    }
                    AgentEvent::Finished { finished, stopped } => {
                        s.state = State::Idle;
                        s.question = None;
                        quiet_since = Some(Instant::now());
                        hinted = false;
                        // How it ended: done (what it said, else what was
                        // asked), stopped, or what went wrong; else (it let the
                        // speech go) what was heard.
                        let heard = s.heard.clone().unwrap_or_default();
                        let said = said.take();
                        let outcome = match (finished, stopped, &said) {
                            (_, true, _) => Outcome::Stopped,
                            (true, _, _) => Outcome::Done,
                            (false, false, Some(_)) => Outcome::Failed,
                            (false, false, None) => Outcome::Unfinished,
                        };
                        if let Some(c) = s.history.back_mut().filter(|c| c.outcome.is_none()) {
                            c.outcome = Some(outcome);
                            c.note = said.clone();
                        }
                        let (text, kind) = match outcome {
                            Outcome::Stopped => (String::new(), CaptionKind::Stopped),
                            Outcome::Done => (said.unwrap_or(heard), CaptionKind::Done),
                            Outcome::Failed => (said.unwrap_or_default(), CaptionKind::Failed),
                            Outcome::Unfinished => (heard, CaptionKind::Heard),
                        };
                        cap(&|c| {
                            c.show(&text, kind);
                            c.hide_after(Duration::from_millis(if kind == CaptionKind::Failed { 3000 } else { 1800 }));
                        });
                        None
                    }
                    AgentEvent::FollowUpEnded => {
                        // The conversation is over: the next wake glows again.
                        in_conversation = false;
                        cap(&|c| c.hide_after(Duration::ZERO));
                        quiet_since = None;
                        None
                    }
                    AgentEvent::Log(line) => {
                        append_log(line.trim());
                        s.log.push_back(line.trim().to_string());
                        None
                    }
                };
                while s.log.len() > 200 {
                    s.log.pop_front();
                }
                drop(s);
                if let (Some(g), Some(m)) = (&glow, glow_mode) {
                    g.set(m);
                }
            }
        });
        append_log(&format!("listening (wake word: {}, push-to-talk keys: {:?})", activation.wake_word, activation.ptt_keys));
        // Warm the app list so "open Chrome" is instant.
        std::thread::spawn(platform::apps::refresh);
        let r = wingsuit_agent::engine::live_until(Vec::new(), &activation, &Target::default(), &agent, stop).await;
        if let Err(e) = r {
            let mut msg = format!("{e:#}");
            // The engine's wording is for the CLI ("the app you're running wingsuit from (your terminal)").
            if msg.contains("needs Accessibility access") {
                msg = "Wingsuit needs Accessibility access: turn it on in System Settings > Privacy & Security > Accessibility.".to_string();
            }
            append_log(&format!("error: {msg}"));
            status.lock().unwrap().error = Some(msg);
        }
        events.abort();
    });
    wingsuit_agent::events::install(None, true);
    status_end.lock().unwrap().state = State::Stopped;
}
