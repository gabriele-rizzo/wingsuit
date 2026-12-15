//! Decision-model routing. The engine asks Laya at the same time as the fast
//! brain's first turn (so it never adds latency); if Laya answers first:
//!
//! - **act**: a one-click command whose control Laya picks from a shortlist
//!   with high confidence. The action is built here, never parsed from text.
//! - **smart**: the task needs vision, so skip the fast brain.
//! - **pass**: the fast brain carries on.
//!
//! Laya runs in-process on ONNX Runtime (`model_dir`, cargo feature `laya`)
//! or behind a Jev-compatible HTTP server (`decider.url`). Only names and
//! roles of non-secret controls are used. Risky clicks are never taken here;
//! they go to the model, which asks first.

use std::path::PathBuf;
#[cfg(feature = "laya")]
use std::sync::Arc;

use anyhow::Result;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use wingsuit_core::action::{Action, Target};
use wingsuit_core::reflex::Plan;
use wingsuit_core::ui::{Snapshot, UiNode, label};
pub use wingsuit_providers::decider::DeciderConfig;
use wingsuit_providers::decider::{Decider, Decision, Question};

/// Settings for the decision model. The thresholds gate on Laya's
/// `answer_confidence`; upstream says the shipped checkpoints run
/// over-confident, so tune them with `wingsuit eval` before lowering.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct RouteConfig {
    /// Exported ONNX checkpoint (fine-tuned) to run in-process; needs the
    /// `laya` cargo feature. When unset, `decider` (HTTP) is used.
    pub model_dir: Option<PathBuf>,
    /// Intra-op threads for the in-process model (`None` = half the logical cores).
    pub threads: Option<u32>,
    pub decider: DeciderConfig,
    /// Act without a model only above this confidence (both questions).
    pub act_at: f64,
    /// Go straight to the smart brain above this P(needs vision).
    pub vision_at: f64,
    /// Controls offered to Laya (a choice question stays accurate under ~20).
    pub shortlist: usize,
}

impl Default for RouteConfig {
    fn default() -> Self {
        Self { model_dir: None, threads: None, decider: DeciderConfig::default(), act_at: 0.9, vision_at: 0.85, shortlist: 12 }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum Route {
    Act(Plan),
    Smart(String),
    Pass(String),
}

pub struct Router {
    pub config: RouteConfig,
    backend: Backend,
}

enum Backend {
    Http { decider: Decider, client: reqwest::Client },
    #[cfg(feature = "laya")]
    Local(Arc<laya::LayaEngine>),
}

impl Router {
    /// Loads the model when `model_dir` is set (a few seconds; do it once).
    pub fn new(config: RouteConfig) -> Result<Self> {
        let backend = match &config.model_dir {
            #[cfg(feature = "laya")]
            Some(dir) => {
                // One forward pass per call: inter-op parallelism has nothing to
                // overlap, and ONNX Runtime's defaults oversubscribe the cores
                // (upstream measured up to 12x slower). Intra-op ~ physical cores.
                let cores = std::thread::available_parallelism().map_or(4, |n| n.get());
                let options = laya::LayaOptions {
                    model_directory: Some(dir.clone()),
                    intra_op_threads: Some(config.threads.unwrap_or((cores / 2).clamp(1, 8) as u32)),
                    inter_op_threads: Some(1),
                    ..Default::default()
                };
                Backend::Local(Arc::new(laya::LayaEngine::create(options).map_err(|e| anyhow::anyhow!("loading Laya from {}: {e}", dir.display()))?))
            }
            #[cfg(not(feature = "laya"))]
            Some(_) => anyhow::bail!("this build has no in-process Laya: rebuild with --features laya, or set a decider URL"),
            None => Backend::Http { decider: Decider::new(config.decider.clone()), client: reqwest::Client::new() },
        };
        Ok(Self { config, backend })
    }

    pub fn label(&self) -> String {
        match &self.backend {
            Backend::Http { decider, .. } => decider.label(),
            #[cfg(feature = "laya")]
            Backend::Local(_) => format!("laya in-process ({})", self.config.model_dir.as_deref().unwrap_or(std::path::Path::new("?")).display()),
        }
    }

    /// Open the connection, or run one throwaway prediction so the first real
    /// one doesn't pay for ONNX Runtime's warm-up.
    pub async fn prewarm(&self) {
        match &self.backend {
            Backend::Http { decider, client } => decider.prewarm(client).await,
            #[cfg(feature = "laya")]
            Backend::Local(_) => {
                let snap = Snapshot::default();
                let _ = self.ask(serde_json::json!({ "request": "warm up", "window": "" }), request("warm up", &snap, &[]).1).await;
            }
        }
    }

    /// Ask the questions about `state` in one forward pass.
    pub async fn ask(&self, state: Value, questions: Vec<(String, Question)>) -> Result<Decision> {
        match &self.backend {
            Backend::Http { decider, client } => decider.decide(client, &state, &questions).await,
            #[cfg(feature = "laya")]
            Backend::Local(engine) => {
                let engine = Arc::clone(engine);
                tokio::task::spawn_blocking(move || local::predict(&engine, state, &questions)).await?
            }
        }
    }

    pub async fn route(&self, utterance: &str, snap: &Snapshot) -> Result<Route> {
        let candidates = shortlist(utterance, snap, self.config.shortlist);
        let (state, questions) = request(utterance, snap, &candidates);
        let d = self.ask(state, questions).await?;
        Ok(decide(&d, &candidates, &self.config))
    }
}

/// A flat window of controls ("Role", "Name"), as in the route log, the
/// bench cases and generated training data. Edit fields take text; the rest
/// are clickable.
pub fn synthetic_snapshot<'a>(title: &str, controls: impl IntoIterator<Item = (&'a str, &'a str)>) -> Snapshot {
    let children: Vec<UiNode> = controls
        .into_iter()
        .enumerate()
        .map(|(i, (role, name))| UiNode {
            id: i + 1,
            role: role.into(),
            name: name.into(),
            enabled: true,
            actionable: role != "Edit",
            editable: role == "Edit",
            ..Default::default()
        })
        .collect();
    let node_count = children.len() + 1;
    Snapshot { window_title: title.into(), root: UiNode { role: "Window".into(), name: title.into(), children, ..Default::default() }, node_count }
}

/// One line of the route log (`--route-log`): a finished command the LLM
/// carried out, kept so the decision model can be retrained on real use.
/// Local only; names and roles of non-secret controls, never field contents.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct LogEntry {
    pub say: String,
    pub title: String,
    /// "Role: Name" of every named, enabled, non-secret control.
    pub controls: Vec<String>,
    /// "fast" or "smart" (kept for analysis; the label comes from the steps).
    pub path: String,
    pub steps: Vec<String>,
}

impl LogEntry {
    pub fn new(say: &str, snap: &Snapshot, path: &str, steps: &[String]) -> Self {
        let mut controls = Vec::new();
        fn walk(n: &UiNode, out: &mut Vec<String>) {
            if (n.actionable || n.editable) && n.enabled && !n.secret && !n.name.trim().is_empty() {
                out.push(format!("{}: {}", n.role, n.name.trim()));
            }
            n.children.iter().for_each(|c| walk(c, out));
        }
        walk(&snap.root, &mut controls);
        Self { say: say.into(), title: snap.window_title.clone(), controls, path: path.into(), steps: steps.to_vec() }
    }

    /// The label this run implies: "vision" when it needed pixel actions
    /// (only a screenshot could show where); ("click", control) when it was
    /// exactly one successful click on a named control; "pass" otherwise.
    pub fn label(&self) -> (&'static str, Option<String>) {
        let done: Vec<&str> = self.steps.iter().filter_map(|l| l.strip_suffix(" -> ok")).collect();
        const PIXEL: &[&str] = &["click_at ", "double_click_at ", "right_click_at ", "hover ", "drag ", "scroll "];
        if done.iter().any(|l| PIXEL.iter().any(|p| l.starts_with(p))) {
            return ("vision", None);
        }
        if let [only] = done[..]
            && only.starts_with("click ")
            && let Some((_, shown)) = only.rsplit_once(" -> ")
            && let (Some(a), Some(b)) = (shown.find('"'), shown.rfind('"'))
            && b > a
        {
            let name = &shown[a + 1..b];
            // Labels cut long names (with "..."): find the full one.
            let stem = name.trim_end_matches("...");
            if let Some(full) = self.controls.iter().filter_map(|c| c.split_once(": ").map(|(_, n)| n)).find(|n| *n == name || n.starts_with(stem)) {
                return ("click", Some(full.to_string()));
            }
        }
        ("pass", None)
    }
}

#[cfg(feature = "laya")]
mod local {
    use anyhow::{Result, anyhow};
    use serde_json::Value;
    use wingsuit_providers::decider::{Answer, Decision, Question};

    pub fn predict(engine: &laya::LayaEngine, state: Value, questions: &[(String, Question)]) -> Result<Decision> {
        let err = |e: laya::LayaError| anyhow!("laya: {e}");
        let mut set = laya::QuestionSet::new();
        for (id, q) in questions {
            let q = match q {
                Question::Choice { instructions, options } => laya::Question::choice(instructions.as_str(), options.iter().map(|(k, v)| (k.clone(), v.clone()))),
                Question::Score { instructions, levels } => laya::Question::score(instructions.as_str(), levels.iter().cloned()),
                Question::Noul { instructions } => Ok(laya::Question::noul(instructions.as_str(), Value::Null, Value::Null)),
            }
            .map_err(err)?;
            set.insert(id.clone(), q).map_err(err)?;
        }
        let result = engine.predict(state, &set).map_err(err)?;
        let mut out = Decision::default();
        for (id, a) in result.iter() {
            let answer = if let Some(c) = a.as_choice() {
                Answer::Choice { choice: c.choice.clone(), confidence: a.answer_confidence() }
            } else if let Some(s) = a.as_score() {
                Answer::Score { score: s.score }
            } else if let Some(n) = a.as_noul() {
                Answer::Noul { p: n.probability }
            } else {
                continue;
            };
            out.answers.push((id.to_string(), answer));
        }
        Ok(out)
    }
}

/// The question id, and its two non-control answers.
pub const NEXT: &str = "next";
pub const MORE: &str = "more";
pub const PICTURE: &str = "picture";

/// The state and the one question for a call. A single choice (on CPU every
/// extra question costs about another forward pass): one of the shortlisted
/// controls (`e<id>`, "one click on it does all of it"), `more` or `picture`.
pub fn request(utterance: &str, snap: &Snapshot, candidates: &[&UiNode]) -> (Value, Vec<(String, Question)>) {
    let state = json!({ "request": utterance, "window": snap.window_title });
    // Options share a small token budget (192 on the English checkpoint): keep them short.
    let mut options: Vec<(String, String)> = candidates.iter().map(|n| (format!("e{}", n.id), format!("click {} \"{}\"", n.role, short(n.name.trim())))).collect();
    options.push((MORE.into(), "typing, several steps, or another control".into()));
    options.push((PICTURE.into(), "look at the picture on screen".into()));
    let instructions = "Which single click does the whole request? If none does, what does it need?";
    (state, vec![(NEXT.into(), Question::Choice { instructions: instructions.into(), options })])
}

fn short(name: &str) -> String {
    if name.chars().count() <= 40 { name.to_string() } else { format!("{}...", name.chars().take(40).collect::<String>()) }
}

/// Turn the answer into a route. Acting needs a confident pick of a
/// control that isn't risky.
pub fn decide(d: &Decision, candidates: &[&UiNode], cfg: &RouteConfig) -> Route {
    let Some((choice, conf)) = d.choice(NEXT) else { return Route::Pass("no answer".into()) };
    if let Some(node) = candidates.iter().find(|n| format!("e{}", n.id) == choice) {
        let action = Action::Click(Target { id: Some(node.id), name: Some(node.name.trim().to_string()), role: None });
        if conf >= cfg.act_at && wingsuit_core::safety::needs_confirmation(&action, Some(node)).is_none() {
            return Route::Act(Plan { actions: vec![action], summary: format!("click {} ({conf:.2})", label(node)) });
        }
    } else if choice == PICTURE && conf >= cfg.vision_at {
        return Route::Smart(format!("needs vision ({conf:.2})"));
    }
    Route::Pass(format!("{choice} {conf:.2}"))
}

const SKIP: &[&str] = &[
    "the", "a", "an", "on", "to", "of", "and", "please", "can", "you", "click", "press", "tap", "hit", "open", "select", "button", "il", "la", "lo", "su",
    "di", "clicca", "premi", "apri", "per", "favore",
];

fn words(s: &str) -> Vec<String> {
    s.split(|c: char| !c.is_alphanumeric()).filter(|w| !w.is_empty()).map(str::to_lowercase).collect()
}

/// Up to `k` interactive, named, non-secret controls: those whose names
/// share words with the request first (best first), then the rest in screen
/// order, so a paraphrase ("make it bigger" -> Maximize) can still be picked.
/// Controls whose name appears twice are left out: an action targets by
/// name, so Laya couldn't tell them apart anyway.
pub fn shortlist<'a>(utterance: &str, snap: &'a Snapshot, k: usize) -> Vec<&'a UiNode> {
    let asked: Vec<String> = words(utterance).into_iter().filter(|w| !SKIP.contains(&w.as_str())).collect();
    let mut all = Vec::new();
    fn walk<'a>(n: &'a UiNode, out: &mut Vec<&'a UiNode>) {
        if (n.actionable || n.editable) && n.enabled && !n.secret && !n.name.trim().is_empty() {
            out.push(n);
        }
        n.children.iter().for_each(|c| walk(c, out));
    }
    walk(&snap.root, &mut all);
    let norm = |n: &UiNode| words(&n.name).join(" ");
    let mut scored: Vec<(usize, usize, &UiNode)> = all
        .iter()
        .enumerate()
        .filter(|(_, n)| all.iter().filter(|m| norm(m) == norm(n)).count() == 1)
        .map(|(i, n)| {
            let name = words(&n.name);
            let hits = asked.iter().filter(|a| name.iter().any(|w| w == *a || (a.len() >= 3 && w.starts_with(a.as_str())))).count();
            (hits, i, *n)
        })
        .collect();
    // Matches first (most words matched), then screen order.
    scored.sort_by(|a, b| b.0.cmp(&a.0).then(a.1.cmp(&b.1)));
    scored.into_iter().take(k).map(|(_, _, n)| n).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use wingsuit_providers::decider::Answer;

    fn node(id: usize, role: &str, name: &str) -> UiNode {
        UiNode { id, role: role.into(), name: name.into(), enabled: true, actionable: true, ..Default::default() }
    }

    fn snap() -> Snapshot {
        let mut pw = node(6, "Edit", "Password");
        pw.secret = true;
        pw.editable = true;
        Snapshot {
            window_title: "Mail".into(),
            root: UiNode {
                id: 0,
                role: "Window".into(),
                name: "Mail".into(),
                children: vec![
                    node(1, "Button", "Send"),
                    node(2, "Button", "Archive message"),
                    node(3, "Button", "Delete"),
                    node(4, "Button", "Reply"),
                    node(5, "Button", "Reply"),
                    pw,
                ],
                ..Default::default()
            },
            node_count: 7,
        }
    }

    fn decision(choice: &str, conf: f64) -> Decision {
        Decision { answers: vec![(NEXT.into(), Answer::Choice { choice: choice.into(), confidence: conf })], input_tokens: 0 }
    }

    #[test]
    fn shortlists_matches_first_then_the_rest() {
        let s = snap();
        let ids = |u: &str, k: usize| shortlist(u, &s, k).iter().map(|n| n.id).collect::<Vec<_>>();
        assert_eq!(ids("archive this one", 12), [2, 1, 3]);
        assert_eq!(ids("please delete it", 2), [3, 1], "the match first, then screen order");
        assert_eq!(ids("archive the message", 2), [2, 1], "two words beat none");
        assert_eq!(ids("reply to bob", 12), [1, 2, 3], "duplicate names (Reply x2) are left out");
        assert!(!ids("type my password", 12).contains(&6), "secret fields never leave");
        assert_eq!(ids("archive", 1), [2]);
    }

    #[test]
    fn request_is_one_choice() {
        let s = snap();
        let c = shortlist("archive it", &s, 1);
        let (state, qs) = request("archive it", &s, &c);
        assert_eq!(state["window"], "Mail");
        assert_eq!(qs.len(), 1);
        let Question::Choice { options, .. } = &qs[0].1 else { panic!() };
        let keys: Vec<&str> = options.iter().map(|(k, _)| k.as_str()).collect();
        assert_eq!(keys, ["e2", MORE, PICTURE]);
        assert_eq!(options[0].1, "click Button \"Archive message\"");
        // Nothing to pick from: still asked, to spot vision tasks.
        assert_eq!(request("what's this", &s, &[]).1.len(), 1);
    }

    #[test]
    fn route_log_labels() {
        let s = snap();
        let e = |path: &str, steps: &[&str]| LogEntry::new("x", &s, path, &steps.iter().map(|l| l.to_string()).collect::<Vec<_>>());
        let entry = e("fast", &[r##"click "Archive message" -> Button "Archive message"#2 -> ok"##]);
        assert!(!entry.controls.iter().any(|c| c.contains("Password")), "secret fields are not logged");
        assert_eq!(entry.label(), ("click", Some("Archive message".into())));
        assert_eq!(e("fast", &[r##"click "Send" -> Button "Send"#1 -> ok"##, r#"type "hi" into "Search" -> ok"#]).label().0, "pass");
        assert_eq!(e("fast", &["key ctrl+a -> ok"]).label().0, "pass");
        assert_eq!(e("smart", &["click_at 10 20 -> ok"]).label().0, "vision");
        assert_eq!(e("smart", &[r##"click "Archive message" -> Button "Archive message"#2 -> ok"##]).label().0, "click", "smart, but names were enough");
    }

    #[test]
    fn acts_only_when_confident_and_safe() {
        let s = snap();
        let cfg = RouteConfig::default();
        let c: Vec<&UiNode> = vec![s.find(1).unwrap(), s.find(2).unwrap(), s.find(3).unwrap()];
        match decide(&decision("e2", 0.95), &c, &cfg) {
            Route::Act(p) => assert_eq!(p.actions, [Action::Click(Target { id: Some(2), name: Some("Archive message".into()), role: None })]),
            r => panic!("{r:?}"),
        }
        assert!(matches!(decide(&decision("e2", 0.80), &c, &cfg), Route::Pass(_)), "unsure pick");
        assert!(matches!(decide(&decision(MORE, 0.99), &c, &cfg), Route::Pass(_)));
        assert!(matches!(decide(&decision("e9", 0.99), &c, &cfg), Route::Pass(_)), "not offered");
        assert!(matches!(decide(&decision("e3", 0.99), &c, &cfg), Route::Pass(_)), "risky: Delete");
        assert!(matches!(decide(&decision("e1", 0.99), &c, &cfg), Route::Pass(_)), "risky: Send");
        assert!(matches!(decide(&decision(PICTURE, 0.9), &c, &cfg), Route::Smart(_)));
        assert!(matches!(decide(&decision(PICTURE, 0.6), &c, &cfg), Route::Pass(_)));
        assert!(matches!(decide(&Decision::default(), &c, &cfg), Route::Pass(_)));
    }
}