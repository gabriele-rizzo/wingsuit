//! Decision-model routing: after the reflex layer and app memory, one Laya
//! call (no tokens, tens of ms) decides what happens next:
//!
//! - **act**: a one-click command whose control Laya picks from a shortlist
//!   with high confidence. The action is built here, never parsed from text.
//! - **smart**: the task needs vision, so skip the fast brain.
//! - **pass**: anything else goes to the fast brain as before.
//!
//! Only names and roles of non-secret controls leave the process, and only to
//! the configured decider URL (local `laya-serve` by default). Risky clicks
//! are never taken here; they go to the model, which asks first.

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
        Self { decider: DeciderConfig::default(), act_at: 0.9, vision_at: 0.85, shortlist: 12 }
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
    decider: Decider,
    client: reqwest::Client,
}

const NONE: &str = "none";

impl Router {
    pub fn new(config: RouteConfig) -> Self {
        let decider = Decider::new(config.decider.clone());
        Self { config, decider, client: reqwest::Client::new() }
    }

    pub fn label(&self) -> String {
        self.decider.label()
    }

    pub async fn prewarm(&self) {
        self.decider.prewarm(&self.client).await;
    }

    pub async fn route(&self, utterance: &str, snap: &Snapshot) -> Result<Route> {
        let candidates = shortlist(utterance, snap, self.config.shortlist);
        let (state, questions) = request(utterance, snap, &candidates);
        let d = self.decider.decide(&self.client, &state, &questions).await?;
        Ok(decide(&d, &candidates, &self.config))
    }
}

/// The state and questions for one call.
pub fn request(utterance: &str, snap: &Snapshot, candidates: &[&UiNode]) -> (Value, Vec<(String, Question)>) {
    let state = json!({ "request": utterance, "window": snap.window_title });
    // Two-option choices, not `noul`: on Laya's English checkpoint a noul
    // answer tracks the option labels more than the text.
    let two = |instructions: &str, a: (&str, &str), b: (&str, &str)| Question::Choice {
        instructions: instructions.into(),
        options: vec![(a.0.into(), a.1.into()), (b.0.into(), b.1.into())],
    };
    let mut qs = vec![(
        "vision".to_string(),
        two(
            "What does the assistant need in order to do this request?",
            ("names", "only the names of buttons, menus and fields"),
            ("picture", "to look at the picture: cards, drawings, colors, positions"),
        ),
    )];
    if !candidates.is_empty() {
        let mut options: Vec<(String, String)> = candidates.iter().map(|n| (format!("e{}", n.id), format!("{} \"{}\"", n.role, n.name.trim()))).collect();
        options.push((NONE.into(), "none of these controls".into()));
        qs.push(("target".into(), Question::Choice { instructions: "Which control does the request ask to click?".into(), options }));
        qs.push((
            "one_click".into(),
            two(
                "How much work is this request?",
                ("one", "a single click on one control does all of it"),
                ("more", "typing text, or several steps or controls"),
            ),
        ));
    }
    (state, qs)
}

/// Turn answers into a route. Acting needs a confident pick, a confident
/// "one click", and a control that isn't risky.
pub fn decide(d: &Decision, candidates: &[&UiNode], cfg: &RouteConfig) -> Route {
    if let (Some((choice, conf)), Some(one)) = (d.choice("target"), p_of(d, "one_click", "one"))
        && choice != NONE
        && conf >= cfg.act_at
        && one >= cfg.act_at
        && let Some(node) = candidates.iter().find(|n| format!("e{}", n.id) == choice)
    {
        let action = Action::Click(Target { id: Some(node.id), name: Some(node.name.trim().to_string()), role: None });
        if wingsuit_core::safety::needs_confirmation(&action, Some(node)).is_none() {
            return Route::Act(Plan { actions: vec![action], summary: format!("click {} ({conf:.2})", label(node)) });
        }
    }
    let vision = p_of(d, "vision", "picture").unwrap_or(0.0);
    if vision >= cfg.vision_at {
        return Route::Smart(format!("needs vision ({vision:.2})"));
    }
    let pick = d.choice("target").map(|(c, p)| format!(", target {c} {p:.2}")).unwrap_or_default();
    Route::Pass(format!("vision {vision:.2}{pick}"))
}

/// P(`option`) for a two-option choice question.
fn p_of(d: &Decision, id: &str, option: &str) -> Option<f64> {
    let (choice, conf) = d.choice(id)?;
    Some(if choice == option { conf } else { 1.0 - conf })
}

const SKIP: &[&str] = &[
    "the", "a", "an", "on", "to", "of", "and", "please", "can", "you", "click", "press", "tap", "hit", "open", "select", "button", "il", "la", "lo", "su",
    "di", "clicca", "premi", "apri", "per", "favore",
];

fn words(s: &str) -> Vec<String> {
    s.split(|c: char| !c.is_alphanumeric()).filter(|w| !w.is_empty()).map(str::to_lowercase).collect()
}

/// Interactive, named, non-secret controls whose names share words with the
/// request, best first. Controls whose name appears twice are left out: an
/// action targets by name, so Laya couldn't tell them apart anyway.
pub fn shortlist<'a>(utterance: &str, snap: &'a Snapshot, k: usize) -> Vec<&'a UiNode> {
    let asked: Vec<String> = words(utterance).into_iter().filter(|w| !SKIP.contains(&w.as_str())).collect();
    if asked.is_empty() {
        return Vec::new();
    }
    let mut all = Vec::new();
    fn walk<'a>(n: &'a UiNode, out: &mut Vec<&'a UiNode>) {
        if (n.actionable || n.editable) && n.enabled && !n.secret && !n.name.trim().is_empty() {
            out.push(n);
        }
        n.children.iter().for_each(|c| walk(c, out));
    }
    walk(&snap.root, &mut all);
    let norm = |n: &UiNode| words(&n.name).join(" ");
    let mut scored: Vec<(usize, &UiNode)> = all
        .iter()
        .filter(|n| all.iter().filter(|m| norm(m) == norm(n)).count() == 1)
        .filter_map(|n| {
            let name = words(&n.name);
            let hits = asked.iter().filter(|a| name.iter().any(|w| w == *a || (a.len() >= 3 && w.starts_with(a.as_str())))).count();
            (hits > 0).then_some((hits, *n))
        })
        .collect();
    scored.sort_by(|a, b| b.0.cmp(&a.0).then(a.1.id.cmp(&b.1.id)));
    scored.into_iter().take(k).map(|(_, n)| n).collect()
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

    fn decision(target: &str, conf: f64, one: f64, vision: f64) -> Decision {
        Decision {
            answers: vec![
                ("target".into(), Answer::Choice { choice: target.into(), confidence: conf }),
                ("one_click".into(), Answer::Choice { choice: "one".into(), confidence: one }),
                ("vision".into(), Answer::Choice { choice: "picture".into(), confidence: vision }),
            ],
            input_tokens: 0,
        }
    }

    #[test]
    fn shortlists_unique_matching_controls() {
        let s = snap();
        let ids = |u: &str| shortlist(u, &s, 12).iter().map(|n| n.id).collect::<Vec<_>>();
        assert_eq!(ids("archive this one"), [2]);
        assert_eq!(ids("please archive the message"), [2]);
        assert!(ids("reply to bob").is_empty(), "duplicate names are left out");
        assert!(ids("type my password").is_empty(), "secret fields never leave");
        assert!(ids("click the button").is_empty());
    }

    #[test]
    fn request_has_every_question_once() {
        let s = snap();
        let c = shortlist("archive it", &s, 12);
        let (state, qs) = request("archive it", &s, &c);
        assert_eq!(state["window"], "Mail");
        let ids: Vec<&str> = qs.iter().map(|(k, _)| k.as_str()).collect();
        assert_eq!(ids, ["vision", "target", "one_click"]);
        let Question::Choice { options, .. } = &qs[1].1 else { panic!() };
        assert_eq!(options, &[("e2".to_string(), "Button \"Archive message\"".to_string()), ("none".into(), "none of these controls".into())]);
        // Nothing to pick from: only the vision question.
        assert_eq!(request("what's this", &s, &[]).1.len(), 1);
    }

    #[test]
    fn acts_only_when_confident_and_safe() {
        let s = snap();
        let cfg = RouteConfig::default();
        let c: Vec<&UiNode> = vec![s.find(1).unwrap(), s.find(2).unwrap(), s.find(3).unwrap()];
        match decide(&decision("e2", 0.95, 0.93, 0.1), &c, &cfg) {
            Route::Act(p) => assert_eq!(p.actions, [Action::Click(Target { id: Some(2), name: Some("Archive message".into()), role: None })]),
            r => panic!("{r:?}"),
        }
        assert!(matches!(decide(&decision("e2", 0.80, 0.93, 0.1), &c, &cfg), Route::Pass(_)), "unsure pick");
        assert!(matches!(decide(&decision("e2", 0.95, 0.50, 0.1), &c, &cfg), Route::Pass(_)), "more than a click");
        assert!(matches!(decide(&decision("none", 0.99, 0.99, 0.1), &c, &cfg), Route::Pass(_)));
        assert!(matches!(decide(&decision("e9", 0.99, 0.99, 0.1), &c, &cfg), Route::Pass(_)), "not offered");
        assert!(matches!(decide(&decision("e3", 0.99, 0.99, 0.1), &c, &cfg), Route::Pass(_)), "risky: Delete");
        assert!(matches!(decide(&decision("e1", 0.99, 0.99, 0.1), &c, &cfg), Route::Pass(_)), "risky: Send");
        assert!(matches!(decide(&decision("none", 0.9, 0.1, 0.9), &c, &cfg), Route::Smart(_)));
    }
}