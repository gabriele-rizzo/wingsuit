//! What the engine is doing, for whoever is watching: the CLI prints it, the
//! app turns it into UI and effects.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, OnceLock};

use tokio::sync::mpsc::UnboundedSender;

#[derive(Debug, Clone, PartialEq)]
pub enum AgentEvent {
    /// The user started talking (push-to-talk pressed or wake word heard).
    Listening,
    /// Partial transcript while talking.
    Partial(String),
    /// Final transcript.
    Heard(String),
    /// Working on an instruction.
    Working(String),
    /// An action was carried out.
    Acting(String),
    /// The agent asks the user something and waits for the answer.
    Asking(String),
    /// The user's answer to a question or confirmation (final transcript;
    /// its live transcript comes as [`AgentEvent::Partial`]).
    Answered(String),
    /// A risky action waits for the user's OK.
    Confirm(String),
    /// A message for the user.
    Say(String),
    /// The instruction ended.
    Finished { finished: bool, stopped: bool },
    /// Any other progress line (what the CLI prints).
    Log(String),
    /// Wake word detected.
    Woke,
    /// The follow-up window closed: the wake phrase is needed again.
    FollowUpEnded,
}

static SINK: OnceLock<Mutex<Option<UnboundedSender<AgentEvent>>>> = OnceLock::new();
static ECHO: AtomicBool = AtomicBool::new(true);

/// Send events to `tx`; `echo` also prints log lines to stderr (CLI).
pub fn install(tx: Option<UnboundedSender<AgentEvent>>, echo: bool) {
    *SINK.get_or_init(|| Mutex::new(None)).lock().unwrap() = tx;
    ECHO.store(echo, Ordering::SeqCst);
}

pub fn emit(event: AgentEvent) {
    if let Some(m) = SINK.get()
        && let Some(tx) = m.lock().unwrap().as_ref()
    {
        let _ = tx.send(event);
    }
}

pub fn log(line: String) {
    if ECHO.load(Ordering::SeqCst) {
        eprintln!("{line}");
    }
    emit(AgentEvent::Log(line));
}

/// `log!(...)`: format a progress line and report it.
#[macro_export]
macro_rules! log {
    ($($t:tt)*) => { $crate::events::log(format!($($t)*)) };
}
