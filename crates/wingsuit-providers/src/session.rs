//! A persistent Claude session: one long-running Claude Code process that
//! receives a stream of messages (instructions, screen context, events) and
//! remembers the conversation.
//!
//! Compared with one-off requests ([`crate::ClaudeAgent`]):
//! - no per-request process overhead (first token ~450-650 ms vs ~1.1-1.5 s);
//! - follow-ups work ("do it again", "no, the other one");
//! - earlier turns are read from the prompt cache instead of being resent;
//! - a running turn can be interrupted (the user speaks again).
//!
//! The history grows, so the session is rotated (restarted fresh, using a
//! pre-started spare process) once it passes a token budget.
//!
//! Spares are lazy: an idle `claude` process holds ~355 MB, so a session
//! whose process hasn't been sent anything yet keeps no spare. The spare is
//! started when the first message goes out (while the model is replying) and
//! a rotation takes it without starting another one.
//!
//! Same rules as ClaudeAgent: the user's own unmodified `claude`, signed in
//! through Anthropic's flow; Wingsuit never touches credentials.

use std::path::PathBuf;
use std::process::Stdio;
use std::sync::Arc;

use anyhow::{Context, Result, bail};
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader, Lines};
use tokio::process::{Child, ChildStdin, ChildStdout, Command};
use tokio::sync::{Mutex, mpsc};

use crate::{Usage, extract_text, update_usage};

struct Proc {
    child: Child,
    /// A message has been written to it (it has a conversation now).
    used: bool,
    stdin: Arc<Mutex<ChildStdin>>,
    lines: Lines<BufReader<ChildStdout>>,
}

/// Handle that can interrupt the running turn from another task.
#[derive(Clone)]
pub struct Interrupter {
    stdin: Arc<Mutex<Arc<Mutex<ChildStdin>>>>,
}

impl Interrupter {
    pub async fn interrupt(&self) {
        let stdin = self.stdin.lock().await.clone();
        let mut s = stdin.lock().await;
        let _ = s.write_all(format!("{}\n", interrupt_message()).as_bytes()).await;
        let _ = s.flush().await;
    }
}

pub struct ClaudeSession {
    binary: PathBuf,
    model: String,
    system: String,
    effort: Option<String>,
    proc: Proc,
    spare: Option<Proc>,
    interrupter: Interrupter,
    /// Context size after the last turn (input + cache read + cache write + output).
    pub context_tokens: u64,
    /// Rotate once the context passes this many tokens.
    pub budget: u64,
    pub turns: u32,
    /// When the last turn finished (the 5-minute cache expires after idling).
    last_turn: std::time::Instant,
    /// Claude Code reports `total_cost_usd` cumulatively per process; keep the
    /// last value to turn it into a per-turn figure.
    last_cumulative_cost: f64,
    /// Interrupt a turn once its hidden thinking passes this many tokens.
    /// Thinking can't be switched off from outside (`--effort low` is the
    /// minimum and the model still decides how long to think), so long thinking
    /// is cut off instead: one Sonnet turn thought 6k tokens (45 s) before acting.
    pub thinking_cap: Option<u64>,
}

impl ClaudeSession {
    pub async fn start(binary: Option<PathBuf>, model: impl Into<String>, system: impl Into<String>, effort: Option<String>) -> Result<Self> {
        let binary = binary.unwrap_or_else(|| PathBuf::from("claude"));
        let model = model.into();
        let system = system.into();
        let proc = spawn(&binary, &model, &system, effort.as_deref())?;
        let interrupter = Interrupter { stdin: Arc::new(Mutex::new(proc.stdin.clone())) };
        // No spare yet: the process is fresh (see the module docs).
        Ok(Self { binary, model, system, effort, proc, spare: None, interrupter, context_tokens: 0, budget: 16_000, turns: 0, last_cumulative_cost: 0.0, last_turn: std::time::Instant::now(), thinking_cap: None })
    }

    pub fn model(&self) -> &str {
        &self.model
    }

    pub fn interrupter(&self) -> Interrupter {
        self.interrupter.clone()
    }

    /// Start fresh when the history is past the budget (every turn re-reads it
    /// from cache, so a big history costs on every turn) or when the 5-minute
    /// cache has expired anyway (rewriting a long history would cost more than a
    /// fresh session).
    pub fn needs_rotation(&self) -> bool {
        self.turns > 0 && (self.context_tokens > self.budget || self.last_turn.elapsed() > std::time::Duration::from_secs(270))
    }

    /// Start over with a fresh conversation (instantly, using the spare).
    /// No new spare is started: the new process is fresh until its first turn.
    pub async fn rotate(&mut self) -> Result<()> {
        let next = match rotate_plan(self.proc.used, self.spare.is_some()) {
            Rotate::Keep => None,
            Rotate::TakeSpare => self.spare.take(),
            Rotate::Spawn => Some(spawn(&self.binary, &self.model, &self.system, self.effort.as_deref())?),
        };
        if let Some(next) = next {
            let mut old = std::mem::replace(&mut self.proc, next);
            *self.interrupter.stdin.lock().await = self.proc.stdin.clone();
            let _ = old.child.start_kill();
        }
        self.context_tokens = 0;
        self.turns = 0;
        self.last_cumulative_cost = 0.0;
        Ok(())
    }

    /// Send one message and stream the reply's text into `tx` until the turn
    /// ends. Returns usage; `interrupted` is set if the turn was cut short.
    pub async fn turn(&mut self, user: &str, tx: mpsc::UnboundedSender<String>) -> Result<TurnResult> {
        self.turn_with_image(user, None, tx).await
    }

    /// Like [`ClaudeSession::turn`], optionally with a PNG screenshot attached.
    pub async fn turn_with_image(&mut self, user: &str, png: Option<&[u8]>, tx: mpsc::UnboundedSender<String>) -> Result<TurnResult> {
        {
            let mut s = self.proc.stdin.lock().await;
            let content = match png {
                Some(bytes) => {
                    use base64::Engine;
                    let data = base64::engine::general_purpose::STANDARD.encode(bytes);
                    json!([
                        { "type": "image", "source": { "type": "base64", "media_type": "image/png", "data": data } },
                        { "type": "text", "text": user },
                    ])
                }
                None => json!(user),
            };
            let msg = json!({ "type": "user", "message": { "role": "user", "content": content } });
            self.proc.used = true;
            s.write_all(format!("{msg}\n").as_bytes()).await.context("writing to claude")?;
            s.flush().await?;
        }
        // The process has a conversation now, so the next rotation needs a
        // spare; starting it here overlaps the model's reply.
        if self.spare.is_none() {
            self.spare = spawn(&self.binary, &self.model, &self.system, self.effort.as_deref()).ok();
        }
        let mut usage = Usage::default();
        let mut overthought = false;
        // The reply's text has started: thinking is over.
        let mut answering = false;
        while let Some(line) = self.proc.lines.next_line().await? {
            let Ok(ev) = serde_json::from_str::<Value>(&line) else { continue };
            match ev["type"].as_str() {
                // Running estimate of the turn's hidden thinking. It can arrive
                // after the answer has started (seen: a vision turn cut off 30 ms
                // into "drag …", 10 times in one session, each costing a 2-4 s
                // smart-brain retry): only a turn still thinking is cut off.
                Some("system") if ev["subtype"] == "thinking_tokens" => {
                    let thought = ev["estimated_tokens"].as_u64().unwrap_or(0);
                    if over_cap(self.thinking_cap, thought, answering, overthought) {
                        overthought = true;
                        let mut s = self.proc.stdin.lock().await;
                        let _ = s.write_all(format!("{}\n", interrupt_message()).as_bytes()).await;
                        let _ = s.flush().await;
                    }
                }
                Some("stream_event") => {
                    let event = &ev["event"];
                    if let Some(text) = extract_text(event)? {
                        answering |= !text.is_empty();
                        let _ = tx.send(text);
                    }
                    update_usage(event, &mut usage);
                }
                Some("rate_limit_event") => usage.plan = crate::claude_agent::describe_plan(&ev["rate_limit_info"]),
                Some("result") => {
                    let u = &ev["usage"];
                    let n = |v: &Value| v.as_u64().unwrap_or(0);
                    usage.input = n(&u["input_tokens"]);
                    usage.output = n(&u["output_tokens"]);
                    usage.cache_read = n(&u["cache_read_input_tokens"]);
                    usage.cache_write = n(&u["cache_creation_input_tokens"]);
                    usage.thinking = n(&u["output_tokens_details"]["thinking_tokens"]);
                    // Cumulative for this process -> per-turn delta.
                    if let Some(total) = ev["total_cost_usd"].as_f64() {
                        usage.cost_usd = Some((total - self.last_cumulative_cost).max(0.0));
                        self.last_cumulative_cost = total;
                    }
                    let interrupted = ev["subtype"] == "error_during_execution";
                    if ev["is_error"].as_bool() == Some(true) && !interrupted {
                        bail!("Claude Agent error: {}", ev["result"].as_str().unwrap_or("unknown"));
                    }
                    self.turns += 1;
                    self.last_turn = std::time::Instant::now();
                    if !interrupted {
                        self.context_tokens = usage.total_input() + usage.output;
                    }
                    return Ok(TurnResult { usage, interrupted: interrupted || overthought, overthought });
                }
                _ => {}
            }
        }
        bail!("Claude Agent exited mid-session. Signed in? Try `claude auth login`.")
    }
}

pub struct TurnResult {
    pub usage: Usage,
    pub interrupted: bool,
    /// Cut off by [`ClaudeSession::thinking_cap`] (also sets `interrupted`).
    pub overthought: bool,
}

/// What [`ClaudeSession::rotate`] does with the current process.
#[derive(Debug, PartialEq, Eq)]
enum Rotate {
    /// Nothing was sent to it yet: it already is a fresh conversation.
    Keep,
    TakeSpare,
    Spawn,
}

fn rotate_plan(used: bool, has_spare: bool) -> Rotate {
    match (used, has_spare) {
        (false, _) => Rotate::Keep,
        (true, true) => Rotate::TakeSpare,
        (true, false) => Rotate::Spawn,
    }
}

/// Cut the turn off now: it is still thinking (no answer text yet), past the
/// cap, and not already being cut off.
fn over_cap(cap: Option<u64>, thought: u64, answering: bool, already: bool) -> bool {
    !already && !answering && cap.is_some_and(|cap| thought > cap)
}

fn interrupt_message() -> Value {
    json!({ "type": "control_request", "request_id": "wingsuit-interrupt", "request": { "subtype": "interrupt" } })
}

fn spawn(binary: &PathBuf, model: &str, system: &str, effort: Option<&str>) -> Result<Proc> {
    let cwd = std::env::temp_dir().join("wingsuit-claude-agent");
    std::fs::create_dir_all(&cwd).ok();
    let mut cmd = Command::new(binary);
    // 5-minute prompt cache: writes are billed ~1.25x input instead of ~2x for
    // the default 1-hour cache (measured 20-37% cheaper per turn). Idle
    // sessions rotate instead of relying on a long-lived cache.
    cmd.env("FORCE_PROMPT_CACHING_5M", "1");
    if let Some(e) = effort {
        cmd.args(["--effort", e]);
    }
    // No console window when started from the desktop app.
    #[cfg(windows)]
    cmd.creation_flags(0x0800_0000);
    let mut child = cmd
        .current_dir(&cwd)
        .args(["-p", "--input-format", "stream-json", "--output-format", "stream-json", "--verbose"])
        .arg("--include-partial-messages")
        .args(["--model", model])
        .args(["--system-prompt", system])
        .args(["--tools", ""])
        .args(["--strict-mcp-config", "--safe-mode", "--disable-slash-commands", "--no-session-persistence"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .with_context(|| format!("starting {} (is the claude CLI installed and on PATH?)", binary.display()))?;
    let stdin = Arc::new(Mutex::new(child.stdin.take().context("claude stdin")?));
    let lines = BufReader::new(child.stdout.take().context("claude stdout")?).lines();
    Ok(Proc { child, used: false, stdin, lines })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rotate_keeps_a_fresh_process_and_prefers_the_spare() {
        assert_eq!(rotate_plan(false, false), Rotate::Keep);
        assert_eq!(rotate_plan(false, true), Rotate::Keep);
        assert_eq!(rotate_plan(true, true), Rotate::TakeSpare);
        assert_eq!(rotate_plan(true, false), Rotate::Spawn);
    }

    #[test]
    fn thinking_cap_only_cuts_a_turn_still_thinking() {
        assert!(over_cap(Some(400), 401, false, false));
        assert!(!over_cap(Some(400), 400, false, false));
        assert!(!over_cap(None, 9_000, false, false));
        // The answer has started (a late estimate): let it finish.
        assert!(!over_cap(Some(400), 650, true, false));
        assert!(!over_cap(Some(400), 650, false, true));
    }
}
