//! Streaming model backends.
//!
//! Every backend streams plain text deltas into a channel so the caller can
//! parse and execute actions line by line while the reply is still arriving.
//!
//! - [`Provider::Anthropic`]: Claude through the Messages API with your own API key.
//! - [`Provider::OpenAiCompatible`]: OpenAI, OpenRouter, Ollama, LM Studio and any
//!   other server that speaks `/chat/completions`.
//!
//! Planned: a "Claude Agent" backend that drives the user's own installed Claude
//! Code (signed in with their subscription through Anthropic's flow), and Sign in
//! with ChatGPT / GitHub Copilot SDK backends.

use anyhow::{Context, Result, bail};
use futures_util::StreamExt;
use serde_json::{Value, json};
use tokio::sync::mpsc;

#[derive(Debug, Clone)]
pub enum Provider {
    Anthropic { api_key: String, model: String },
    OpenAiCompatible { base_url: String, api_key: Option<String>, model: String },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Role {
    User,
    Assistant,
}

#[derive(Debug, Clone)]
pub struct Message {
    pub role: Role,
    pub content: String,
}

#[derive(Debug, Clone)]
pub struct ChatRequest {
    pub system: String,
    pub messages: Vec<Message>,
    pub max_tokens: u32,
}

impl Provider {
    pub fn label(&self) -> String {
        match self {
            Provider::Anthropic { model, .. } => format!("anthropic/{model}"),
            Provider::OpenAiCompatible { base_url, model, .. } => format!("{model} @ {base_url}"),
        }
    }

    /// Stream the reply's text into `tx`. Returns once the reply is complete.
    pub async fn stream(&self, client: &reqwest::Client, req: &ChatRequest, tx: mpsc::UnboundedSender<String>) -> Result<()> {
        let request = match self {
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
                    "messages": req.messages.iter().map(message_json).collect::<Vec<_>>(),
                })),
            Provider::OpenAiCompatible { base_url, api_key, model } => {
                let mut messages = vec![json!({ "role": "system", "content": req.system })];
                messages.extend(req.messages.iter().map(message_json));
                let mut r = client
                    .post(format!("{}/chat/completions", base_url.trim_end_matches('/')))
                    .json(&json!({
                        "model": model,
                        "max_tokens": req.max_tokens,
                        "stream": true,
                        "messages": messages,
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

        let mut bytes = response.bytes_stream();
        let mut buf = String::new();
        while let Some(chunk) = bytes.next().await {
            buf.push_str(&String::from_utf8_lossy(&chunk.context("reading stream")?));
            while let Some(pos) = buf.find('\n') {
                let line: String = buf.drain(..=pos).collect();
                let Some(data) = line.trim().strip_prefix("data:") else { continue };
                let data = data.trim();
                if data == "[DONE]" {
                    return Ok(());
                }
                let Ok(event) = serde_json::from_str::<Value>(data) else { continue };
                if let Some(text) = extract_text(&event)? {
                    let _ = tx.send(text);
                }
            }
        }
        Ok(())
    }
}

fn message_json(m: &Message) -> Value {
    json!({
        "role": if m.role == Role::User { "user" } else { "assistant" },
        "content": m.content,
    })
}

/// Pull the text delta out of one SSE event (Anthropic or OpenAI shape).
fn extract_text(event: &Value) -> Result<Option<String>> {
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
}
