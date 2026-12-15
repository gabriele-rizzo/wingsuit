//! Typed-decision backends: Laya (open weights) or anything else that speaks
//! the Jev-compatible `POST /v1/systemone` protocol (`laya-serve`, `ollaya`,
//! `sys1`, a hosted endpoint).
//!
//! A decision model generates no text: it reads a `state` and answers typed
//! questions (`choice`, `score`, `noul`) with calibrated probabilities in one
//! forward pass. The caller turns answers into actions itself, so nothing here
//! can produce a malformed action line.

use std::time::Duration;

use anyhow::{Context, Result, bail};
use serde_json::{Map, Value, json};

/// Where the decision model runs. Defaults to a local `laya-serve`.
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(default)]
pub struct DeciderConfig {
    /// Base URL; `/v1/systemone` is appended.
    pub url: String,
    pub api_key: Option<String>,
    /// Give up after this long and let the caller fall through to the LLM.
    pub timeout_ms: u64,
    /// Checkpoint name (`english`, `multilingual`, `typed-decisions`); `None` lets the router pick.
    pub model: Option<String>,
}

impl Default for DeciderConfig {
    fn default() -> Self {
        Self { url: "http://127.0.0.1:8000".into(), api_key: None, timeout_ms: 400, model: None }
    }
}

/// One typed question.
#[derive(Debug, Clone, PartialEq)]
pub enum Question {
    /// Pick one option: (label, description the model reads).
    Choice { instructions: String, options: Vec<(String, String)> },
    /// Place on an ordered scale, lowest first.
    Score { instructions: String, levels: Vec<String> },
    /// Probability that the statement is true.
    Noul { instructions: String },
}

impl Question {
    /// The `/v1/systemone` (and `laya-train`) JSON for this question.
    pub fn to_json(&self) -> Value {
        match self {
            Question::Choice { instructions, options } => {
                let criteria: Map<String, Value> = options.iter().map(|(k, v)| (k.clone(), Value::String(v.clone()))).collect();
                json!({ "type": "choice", "instructions": instructions, "criteria": criteria })
            }
            Question::Score { instructions, levels } => json!({ "type": "score", "instructions": instructions, "criteria": levels }),
            Question::Noul { instructions } => json!({ "type": "noul", "instructions": instructions }),
        }
    }
}

/// One answer. `confidence` is the probability of the returned answer
/// (`answer_confidence`), the calibrated number to gate on.
#[derive(Debug, Clone, PartialEq)]
pub enum Answer {
    Choice { choice: String, confidence: f64 },
    /// Expected level on the scale (e.g. 1.8 of 0..=2).
    Score { score: f64 },
    /// P(true).
    Noul { p: f64 },
}

#[derive(Debug, Clone, Default)]
pub struct Decision {
    pub answers: Vec<(String, Answer)>,
    pub input_tokens: u64,
}

impl Decision {
    pub fn get(&self, id: &str) -> Option<&Answer> {
        self.answers.iter().find(|(k, _)| k == id).map(|(_, a)| a)
    }

    pub fn choice(&self, id: &str) -> Option<(&str, f64)> {
        match self.get(id)? {
            Answer::Choice { choice, confidence } => Some((choice.as_str(), *confidence)),
            _ => None,
        }
    }

    pub fn noul(&self, id: &str) -> Option<f64> {
        match self.get(id)? {
            Answer::Noul { p } => Some(*p),
            _ => None,
        }
    }
}

#[derive(Debug, Clone)]
pub struct Decider {
    pub config: DeciderConfig,
}

impl Decider {
    pub fn new(config: DeciderConfig) -> Self {
        Self { config }
    }

    pub fn label(&self) -> String {
        format!("decider @ {}", self.config.url)
    }

    pub fn endpoint(&self) -> String {
        format!("{}/v1/systemone", self.config.url.trim_end_matches('/'))
    }

    /// The request body, without sending it.
    pub fn body(&self, state: &Value, questions: &[(String, Question)]) -> Value {
        let qs: Map<String, Value> = questions.iter().map(|(k, q)| (k.clone(), q.to_json())).collect();
        let mut body = json!({ "state": state, "questions": qs });
        if let Some(m) = &self.config.model {
            body["model"] = Value::String(m.clone());
        }
        body
    }

    /// Ask every question about `state` in one call (they share one read of it).
    pub async fn decide(&self, client: &reqwest::Client, state: &Value, questions: &[(String, Question)]) -> Result<Decision> {
        let mut req = client.post(self.endpoint()).timeout(Duration::from_millis(self.config.timeout_ms)).json(&self.body(state, questions));
        if let Some(key) = &self.config.api_key {
            req = req.bearer_auth(key);
        }
        let response = req.send().await.context("sending decision request")?;
        let status = response.status();
        if !status.is_success() {
            let body = response.text().await.unwrap_or_default();
            bail!("{} returned {status}: {}", self.label(), body.chars().take(300).collect::<String>());
        }
        let v: Value = response.json().await.context("reading decision")?;
        parse_decision(&v)
    }

    /// Open the connection early (call it while reading the screen).
    pub async fn prewarm(&self, client: &reqwest::Client) {
        let _ = client.head(&self.config.url).timeout(Duration::from_millis(self.config.timeout_ms)).send().await;
    }
}

pub fn parse_decision(v: &Value) -> Result<Decision> {
    let Some(answers) = v["answers"].as_object() else { bail!("decision has no answers: {}", v.to_string().chars().take(200).collect::<String>()) };
    let f = |x: &Value| x.as_f64();
    let mut out = Decision { input_tokens: v["usage"]["input_tokens"].as_u64().unwrap_or(0), ..Default::default() };
    for (id, a) in answers {
        // Low-confidence answers may come back without a value: skip them.
        let answer = match a["type"].as_str() {
            Some("choice") => {
                let Some(choice) = a["choice"].as_str() else { continue };
                let confidence = f(&a["answer_confidence"]).or_else(|| f(&a["probabilities"][choice])).unwrap_or(0.0);
                Answer::Choice { choice: choice.to_string(), confidence }
            }
            Some("score") => match f(&a["score"]) {
                Some(score) => Answer::Score { score },
                None => continue,
            },
            Some("noul") => match f(&a["noul"]) {
                Some(p) => Answer::Noul { p },
                None => continue,
            },
            _ => continue,
        };
        out.answers.push((id.clone(), answer));
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn builds_the_systemone_body() {
        let d = Decider::new(DeciderConfig { url: "http://localhost:8000/".into(), model: Some("english".into()), ..Default::default() });
        assert_eq!(d.endpoint(), "http://localhost:8000/v1/systemone");
        let body = d.body(
            &json!({"request": "click save"}),
            &[
                ("target".into(), Question::Choice { instructions: "Which?".into(), options: vec![("e1".into(), "Button \"Save\"".into())] }),
                ("urgent".into(), Question::Score { instructions: "How?".into(), levels: vec!["low".into(), "high".into()] }),
                ("simple".into(), Question::Noul { instructions: "One click?".into() }),
            ],
        );
        assert_eq!(body["model"], "english");
        assert_eq!(body["questions"]["target"]["criteria"]["e1"], "Button \"Save\"");
        assert_eq!(body["questions"]["urgent"]["criteria"][1], "high");
        assert_eq!(body["questions"]["simple"]["type"], "noul");
    }

    #[test]
    fn parses_answers() {
        let v = json!({
            "answers": {
                "queue": {"type": "choice", "choice": "billing", "probabilities": {"billing": 0.93, "tech": 0.07}, "confidence": 0.45, "answer_confidence": 0.93},
                "urgency": {"type": "score", "score": 2.6, "legend": {"0": "calm"}},
                "refund": {"type": "noul", "noul": 0.97},
                "abstained": {"type": "choice", "choice": null}
            },
            "usage": {"input_tokens": 74, "output_tokens": 0}
        });
        let d = parse_decision(&v).unwrap();
        assert_eq!(d.choice("queue"), Some(("billing", 0.93)));
        assert_eq!(d.get("urgency"), Some(&Answer::Score { score: 2.6 }));
        assert_eq!(d.noul("refund"), Some(0.97));
        assert!(d.get("abstained").is_none());
        assert_eq!(d.input_tokens, 74);
        assert!(parse_decision(&json!({"error": "x"})).is_err());
    }
}