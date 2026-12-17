//! "Claude Agent" backend: drives the user's own installed Claude Code.
//!
//! This is the same pattern OpenCode and Zed use. The user installs the official,
//! unmodified `claude` binary and signs in with `claude auth login` through
//! Anthropic's own flow. Wingsuit only starts that binary and talks to it over
//! stdin/stdout in stream-json mode; it never reads, stores or forwards any
//! Claude credentials. Usage counts against the user's Claude plan (Anthropic may
//! bill third-party-app usage as extra usage; the plan status is shown).
//!
//! Speed: starting `claude` takes ~1-2 s, so one process is always kept started
//! and waiting on stdin. Each request uses a fresh process (so no conversation
//! history accumulates) and immediately starts the next spare.

use std::path::PathBuf;
use std::process::Stdio;
use std::sync::{Arc, Mutex};

use anyhow::{Context, Result, bail};
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, Command};
use tokio::sync::mpsc;

use crate::{ChatRequest, Usage, extract_text, update_usage};

#[derive(Debug, Clone)]
pub struct ClaudeAgent {
    binary: PathBuf,
    model: String,
    system: String,
    /// Passed as `--effort` (low/medium/high/...); `None` keeps Claude Code's default.
    pub effort: Option<String>,
    /// Every request is a fresh single turn, so a cache entry is rarely read back
    /// and the write premium is wasted. `false` sets DISABLE_PROMPT_CACHING=1.
    pub prompt_caching: bool,
    spare: Arc<Mutex<Option<Child>>>,
}

impl ClaudeAgent {
    /// `system` is fixed per agent because it is passed on the command line of
    /// pre-started processes.
    pub fn new(binary: Option<PathBuf>, model: impl Into<String>, system: impl Into<String>) -> Self {
        Self {
            binary: binary.unwrap_or_else(|| PathBuf::from("claude")),
            model: model.into(),
            system: system.into(),
            effort: None,
            prompt_caching: true,
            spare: Arc::default(),
        }
    }

    pub fn model(&self) -> &str {
        &self.model
    }

    fn spawn(&self) -> Result<Child> {
        // Run outside any project so no CLAUDE.md or project settings load.
        let cwd = std::env::temp_dir().join("wingsuit-claude-agent");
        std::fs::create_dir_all(&cwd).ok();
        let mut cmd = Command::new(&self.binary);
        if let Some(effort) = &self.effort {
            cmd.args(["--effort", effort]);
        }
        if !self.prompt_caching {
            cmd.env("DISABLE_PROMPT_CACHING", "1");
        }
        // No console window when started from the desktop app.
        #[cfg(windows)]
        cmd.creation_flags(0x0800_0000);
        cmd.current_dir(&cwd)
            .args(["-p", "--input-format", "stream-json", "--output-format", "stream-json", "--verbose"])
            .arg("--include-partial-messages")
            .args(["--model", &self.model])
            .args(["--system-prompt", &self.system])
            // No built-in tools, MCP servers, plugins, hooks, skills or session files:
            // the model only answers in Wingsuit's action language.
            .args(["--tools", ""])
            .args(["--strict-mcp-config", "--safe-mode", "--disable-slash-commands", "--no-session-persistence"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .with_context(|| format!("starting {} (is the claude CLI installed and on PATH?)", self.binary.display()))
    }

    /// Make sure a started process is waiting.
    pub fn prewarm(&self) {
        let mut spare = self.spare.lock().unwrap();
        if spare.is_none() {
            *spare = self.spawn().ok();
        }
    }

    pub async fn stream(&self, req: &ChatRequest, tx: mpsc::UnboundedSender<String>) -> Result<Usage> {
        if req.system != self.system {
            bail!("ClaudeAgent was created with a different system prompt");
        }
        let taken = self.spare.lock().unwrap().take();
        let mut child = match taken {
            Some(c) => c,
            None => self.spawn()?,
        };
        self.prewarm();

        let mut stdin = child.stdin.take().context("claude stdin")?;
        let msg = json!({ "type": "user", "message": { "role": "user", "content": req.user } });
        stdin.write_all(format!("{msg}\n").as_bytes()).await.context("writing to claude")?;
        drop(stdin); // EOF: answer this one message, then exit.

        let stdout = child.stdout.take().context("claude stdout")?;
        let mut lines = BufReader::new(stdout).lines();
        let mut usage = Usage::default();
        let mut finished = false;
        while let Some(line) = lines.next_line().await? {
            let Ok(ev) = serde_json::from_str::<Value>(&line) else { continue };
            match ev["type"].as_str() {
                Some("stream_event") => {
                    let event = &ev["event"];
                    if let Some(text) = extract_text(event)? {
                        let _ = tx.send(text);
                    }
                    update_usage(event, &mut usage);
                }
                Some("rate_limit_event") => usage.plan = describe_plan(&ev["rate_limit_info"]),
                Some("result") => {
                    if ev["is_error"].as_bool() == Some(true) {
                        bail!("Claude Agent error: {}", ev["result"].as_str().unwrap_or("unknown"));
                    }
                    let u = &ev["usage"];
                    let n = |v: &Value| v.as_u64().unwrap_or(0);
                    usage.input = n(&u["input_tokens"]);
                    usage.output = n(&u["output_tokens"]);
                    usage.cache_read = n(&u["cache_read_input_tokens"]);
                    usage.cache_write = n(&u["cache_creation_input_tokens"]);
                    usage.thinking = n(&u["output_tokens_details"]["thinking_tokens"]);
                    usage.cost_usd = ev["total_cost_usd"].as_f64();
                    finished = true;
                    break;
                }
                _ => {}
            }
        }
        if !finished {
            let mut err = String::new();
            if let Some(mut stderr) = child.stderr.take() {
                use tokio::io::AsyncReadExt;
                let _ = stderr.read_to_string(&mut err).await;
            }
            bail!("Claude Agent exited without a result. Signed in? Try `claude auth login`. {}", err.trim());
        }
        Ok(usage)
    }
}

/// "plan: 5h 8% used, 7d 5% used" (+ a warning if extra usage is being billed).
pub(crate) fn describe_plan(info: &Value) -> Option<String> {
    let windows = info["unifiedWindows"].as_object()?;
    let mut parts: Vec<String> = windows
        .iter()
        .filter_map(|(name, w)| {
            let pct = w["utilization"].as_f64()? * 100.0;
            let short = match name.as_str() {
                "five_hour" => "5h",
                "seven_day" => "7d",
                other => other,
            };
            Some(format!("{short} {pct:.0}% used"))
        })
        .collect();
    if info["isUsingOverage"].as_bool() == Some(true) {
        parts.push("BILLED AS EXTRA USAGE".into());
    }
    Some(format!("plan: {}", parts.join(", ")))
}
