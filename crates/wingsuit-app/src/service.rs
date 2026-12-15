//! The always-on part: the voice runtime on a background thread, its events
//! turned into status for the UI and into the activation glow.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use wingsuit_agent::{Activation, AgentConfig, AgentEvent, Target};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum State {
    Stopped,
    Idle,
    Listening,
    Working,
    Asking,
}

/// What the UI shows.
#[derive(Debug, Clone)]
pub struct Status {
    pub state: State,
    pub heard: Option<String>,
    pub partial: Option<String>,
    pub last_action: Option<String>,
    pub question: Option<String>,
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
            log: VecDeque::new(),
            error: None,
            commands: 0,
        }
    }
}

/// %APPDATA%\wingsuit\wingsuit.log
pub fn log_path() -> std::path::PathBuf {
    let base = std::env::var_os("APPDATA").map(std::path::PathBuf::from).unwrap_or_else(std::env::temp_dir);
    base.join("wingsuit").join("wingsuit.log")
}

/// Append a line to the log file (trimmed to the last ~1 MB past 2 MB).
fn append_log(line: &str) {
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
}

impl Service {
    pub fn new() -> Self {
        Self { status: Arc::new(Mutex::new(Status::default())), stop: Arc::new(AtomicBool::new(true)), thread: None }
    }

    pub fn running(&self) -> bool {
        self.thread.as_ref().is_some_and(|t| !t.is_finished())
    }

    /// (Re)start listening with these settings.
    pub fn start(&mut self, activation: Activation, agent: AgentConfig) {
        self.stop();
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
    let glow = wingsuit_windows::glow::Glow::start().ok();
    let status_end = status.clone();
    rt.block_on(async move {
        let st = status.clone();
        let events = tokio::spawn(async move {
            use wingsuit_windows::glow::GlowMode;
            let mut off_at: Option<Instant> = None;
            loop {
                let ev = tokio::time::timeout(Duration::from_millis(100), rx.recv()).await;
                if off_at.is_some_and(|t| Instant::now() >= t) {
                    off_at = None;
                    if let Some(g) = &glow {
                        g.set(GlowMode::Off);
                    }
                }
                let ev = match ev {
                    Ok(Some(ev)) => ev,
                    Ok(None) => break,
                    Err(_) => continue,
                };
                let mut s = st.lock().unwrap();
                let glow_mode = match &ev {
                    AgentEvent::Listening | AgentEvent::Woke => {
                        s.state = State::Listening;
                        s.partial = None;
                        Some(GlowMode::Listening)
                    }
                    AgentEvent::Partial(t) => {
                        s.partial = Some(t.clone());
                        None
                    }
                    AgentEvent::Heard(t) => {
                        s.heard = Some(t.clone());
                        s.partial = None;
                        s.commands += 1;
                        Some(GlowMode::Working)
                    }
                    AgentEvent::Working(_) => {
                        s.state = State::Working;
                        Some(GlowMode::Working)
                    }
                    AgentEvent::Acting(a) => {
                        s.last_action = Some(a.clone());
                        None
                    }
                    AgentEvent::Asking(q) | AgentEvent::Confirm(q) => {
                        s.state = State::Asking;
                        s.question = Some(q.clone());
                        Some(GlowMode::Listening)
                    }
                    AgentEvent::Say(t) => {
                        s.log.push_back(format!("wingsuit: {t}"));
                        None
                    }
                    AgentEvent::Finished { .. } => {
                        s.state = State::Idle;
                        s.question = None;
                        // Faint glow while follow-ups need no wake phrase (~10 s).
                        off_at = Some(Instant::now() + Duration::from_secs(10));
                        Some(GlowMode::Ready)
                    }
                    AgentEvent::FollowUpEnded => {
                        off_at = Some(Instant::now());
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
                    if m != GlowMode::Ready {
                        off_at = None;
                    }
                    g.set(m);
                }
            }
        });
        append_log(&format!("listening (wake word: {}, push-to-talk keys: {:?})", activation.wake_word, activation.ptt_keys));
        // Warm the Start-menu app list so "open Chrome" is instant.
        std::thread::spawn(wingsuit_windows::apps::refresh);
        let r = wingsuit_agent::engine::live_until(Vec::new(), &activation, &Target::default(), &agent, stop).await;
        if let Err(e) = r {
            append_log(&format!("error: {e:#}"));
            status.lock().unwrap().error = Some(format!("{e:#}"));
        }
        events.abort();
    });
    wingsuit_agent::events::install(None, true);
    status_end.lock().unwrap().state = State::Stopped;
}
