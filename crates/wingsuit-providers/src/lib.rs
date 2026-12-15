//! Streaming model backends.
//!
//! Every backend streams plain text deltas into a channel so the caller can
//! parse and execute actions line by line while the reply is still arriving,
//! and reports real token usage when the reply is complete.
//!
//! - [`Provider::Anthropic`]: Claude through the Messages API with your own API key.
//! - [`Provider::OpenAiCompatible`]: OpenAI, OpenRouter, Ollama, LM Studio and any
//!   other server that speaks `/chat/completions`.
//! - [`Provider::ClaudeAgent`]: the user's own installed Claude Code, signed in
//!   with their Claude subscription (see [`claude_agent`]).
//!
//! [`decider`] is the other kind of backend: a small decision model (Laya)
//! that answers typed questions instead of writing text.

pub mod claude_agent;
pub mod decider;
pub mod session;

use anyhow::{Context, Result, bail};
use futures_util::StreamExt;
use serde_json::{Value, json};
use tokio::sync::mpsc;

pub use claude_agent::ClaudeAgent;
pub use decider::{Decider, DeciderConfig};
pub use session::{ClaudeSession, Interrupter, TurnResult};

#[derive(Debug, Clone)]
pub enum Provider {
    Anthropic { api_key: String, model: String },
    OpenAiCompatible { base_url: String, api_key: Option<String>, model: String },
    ClaudeAgent(ClaudeAgent),
}

/// A single-turn request: the caller rebuilds the whole context every step, so
/// stale snapshots never pile up in the conversation.
#[derive(Debug, Clone)]
pub struct ChatRequest {
    pub system: String,
    pub user: String,
    pub max_tokens: u32,
}

/// Real usage as reported by the provider.
#[derive(Debug, Clone, Default)]
pub struct Usage {
    /// Uncached input tokens.
    pub input: u64,
    pub output: u64,
    /// Part of `output` spent on hidden reasoning, when reported.
    pub thinking: u64,
    pub cache_read: u64,
    pub cache_write: u64,
    /// Provider-reported cost (Claude Code reports a list-price equivalent).
    pub cost_usd: Option<f64>,
    /// Subscription plan utilisation, when the backend reports it.
    pub plan: Option<String>,
}

impl Usage {
    pub fn total_input(&self) -> u64 {
        self.input + self.cache_read + self.cache_write
    }

    /// What was used after `earlier` (a previous reading of a running total).
    pub fn since(&self, earlier: &Usage) -> Usage {
        Usage {
            input: self.input.saturating_sub(earlier.input),
            output: self.output.saturating_sub(earlier.output),
            thinking: self.thinking.saturating_sub(earlier.thinking),
            cache_read: self.cache_read.saturating_sub(earlier.cache_read),
            cache_write: self.cache_write.saturating_sub(earlier.cache_write),
            cost_usd: match (self.cost_usd, earlier.cost_usd) {
                (Some(now), before) => Some((now - before.unwrap_or(0.0)).max(0.0)),
                (None, _) => None,
            },
            plan: self.plan.clone(),
        }
    }

    pub fn add(&mut self, other: &Usage) {
        self.input += other.input;
        self.output += other.output;
        self.thinking += other.thinking;
        self.cache_read += other.cache_read;
        self.cache_write += other.cache_write;
        if let Some(c) = other.cost_usd {
            *self.cost_usd.get_or_insert(0.0) += c;
        }
        if other.plan.is_some() {
            self.plan.clone_from(&other.plan);
        }
    }
}

impl std::fmt::Display for Usage {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "in {} (uncached {}, cache read {}, cache write {}), out {}",
            self.total_input(),
            self.input,
            self.cache_read,
            self.cache_write,
            self.output
        )?;
        if self.thinking > 0 {
            write!(f, " (thinking {})", self.thinking)?;
        }
        if let Some(c) = self.cost_usd {
            write!(f, ", ~${c:.5}")?;
        }
        Ok(())
    }
}

impl Provider {
    pub fn label(&self) -> String {
        match self {
            Provider::Anthropic { model, .. } => format!("anthropic/{model}"),
            Provider::OpenAiCompatible { base_url, model, .. } => format!("{model} @ {base_url}"),
            Provider::ClaudeAgent(agent) => format!("claude-agent/{} (your Claude subscription)", agent.model()),
        }
    }

    /// Get ready before the first request: open the TLS connection, or start a
    /// Claude Code process. Call it while reading the screen.
    pub async fn prewarm(&self, client: &reqwest::Client) {
        match self {
            Provider::Anthropic { .. } => {
                let _ = client.head("https://api.anthropic.com/").send().await;
            }
            Provider::OpenAiCompatible { base_url, .. } => {
                let _ = client.head(base_url).send().await;
            }
            Provider::ClaudeAgent(agent) => agent.prewarm(),
        }
    }

    /// Stream the reply's text into `tx`. Returns usage once the reply is complete.
    pub async fn stream(&self, client: &reqwest::Client, req: &ChatRequest, tx: mpsc::UnboundedSender<String>) -> Result<Usage> {
        let request = match self {
            Provider::ClaudeAgent(agent) => return agent.stream(req, tx).await,
            Provider::Anthropic { api_key, model } => client
                .post("https://api.anthropic.com/v1/messages")
                .header("x-api-key", api_key)
                .header("anthropic-version", "2023-06-01")
                .json(&json!({
                    "model": model,
                    "max_tokens": req.max_tokens,
                    "stream": true,
                    // Cached so repeat turns skip re-processing the instructions.
                    "system": [{ "type": "text", "text": req.system, "cache_control": { "type": "ephemeral" } }],
                    "messages": [{ "role": "user", "content": req.user }],
                })),
            Provider::OpenAiCompatible { base_url, api_key, model } => {
                let mut r = client
                    .post(format!("{}/chat/completions", base_url.trim_end_matches('/')))
                    .json(&json!({
                        "model": model,
                        "max_tokens": req.max_tokens,
                        "stream": true,
                        "stream_options": { "include_usage": true },
                        "messages": [
                            { "role": "system", "content": req.system },
                            { "role": "user", "content": req.user },
                        ],
                    }));
                if let Some(key) = api_key {
                    r = r.bearer_auth(key);
                }
                r
            }
        };

        let response = request.send().await.context("sending request")?;
        let status = response.status();
        if !status.is_success() {
            let body = response.text().await.unwrap_or_default();
            bail!("{} returned {status}: {}", self.label(), body.chars().take(500).collect::<String>());
        }

        let mut usage = Usage::default();
        let mut bytes = response.bytes_stream();
        let mut buf = String::new();
        while let Some(chunk) = bytes.next().await {
            buf.push_str(&String::from_utf8_lossy(&chunk.context("reading stream")?));
            while let Some(pos) = buf.find('\n') {
                let line: String = buf.drain(..=pos).collect();
                let Some(data) = line.trim().strip_prefix("data:") else { continue };
                let data = data.trim();
                if data == "[DONE]" {
                    return Ok(usage);
                }
                let Ok(event) = serde_json::from_str::<Value>(data) else { continue };
                if let Some(text) = extract_text(&event)? {
                    let _ = tx.send(text);
                }
                update_usage(&event, &mut usage);
            }
        }
        Ok(usage)
    }
}

/// Pull the text delta out of one streaming event (Anthropic or OpenAI shape).
pub(crate) fn extract_text(event: &Value) -> Result<Option<String>> {
    if event["type"] == "error" {
        bail!("stream error: {}", event["error"]);
    }
    if event["type"] == "content_block_delta" && event["delta"]["type"] == "text_delta" {
        return Ok(event["delta"]["text"].as_str().map(str::to_owned));
    }
    if let Some(text) = event["choices"][0]["delta"]["content"].as_str() {
        return Ok(Some(text.to_owned()));
    }
    Ok(None)
}

/// Fold usage numbers from one streaming event into `usage`.
pub(crate) fn update_usage(event: &Value, usage: &mut Usage) {
    let n = |v: &Value| v.as_u64().unwrap_or(0);
    match event["type"].as_str() {
        // Anthropic: input and cache numbers arrive up front...
        Some("message_start") => {
            let u = &event["message"]["usage"];
            usage.input = n(&u["input_tokens"]);
            usage.cache_read = n(&u["cache_read_input_tokens"]);
            usage.cache_write = n(&u["cache_creation_input_tokens"]);
            usage.output = n(&u["output_tokens"]);
        }
        // ...and the cumulative output count at the end.
        Some("message_delta") => {
            if let Some(out) = event["usage"]["output_tokens"].as_u64() {
                usage.output = out;
            }
        }
        _ => {
            // OpenAI-compatible: one final chunk carries everything.
            let u = &event["usage"];
            if u.is_object() && u.get("prompt_tokens").is_some() {
                let cached = n(&u["prompt_tokens_details"]["cached_tokens"]);
                usage.cache_read = cached;
                usage.input = n(&u["prompt_tokens"]).saturating_sub(cached);
                usage.output = n(&u["completion_tokens"]);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extracts_both_shapes() {
        let a = json!({"type":"content_block_delta","delta":{"type":"text_delta","text":"click 3"}});
        let o = json!({"choices":[{"delta":{"content":"click 4"}}]});
        assert_eq!(extract_text(&a).unwrap().as_deref(), Some("click 3"));
        assert_eq!(extract_text(&o).unwrap().as_deref(), Some("click 4"));
        assert!(extract_text(&json!({"type":"ping"})).unwrap().is_none());
        assert!(extract_text(&json!({"type":"error","error":{"message":"x"}})).is_err());
    }

    #[test]
    fn reads_usage() {
        let mut u = Usage::default();
        update_usage(&json!({"type":"message_start","message":{"usage":{"input_tokens":5,"cache_read_input_tokens":700,"cache_creation_input_tokens":0,"output_tokens":1}}}), &mut u);
        update_usage(&json!({"type":"message_delta","usage":{"output_tokens":12}}), &mut u);
        assert_eq!((u.input, u.cache_read, u.output, u.total_input()), (5, 700, 12, 705));

        let mut o = Usage::default();
        update_usage(&json!({"choices":[],"usage":{"prompt_tokens":100,"completion_tokens":7,"prompt_tokens_details":{"cached_tokens":60}}}), &mut o);
        assert_eq!((o.input, o.cache_read, o.output), (40, 60, 7));
    }
}
