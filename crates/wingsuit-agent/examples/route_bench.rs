//! Routing benchmark for the decision model.
//!
//! ```text
//! cargo run -p wingsuit-agent --example route_bench -- [URL] [--save answers.json]
//! cargo run -p wingsuit-agent --example route_bench -- --load answers.json
//! ```
//!
//! Asks the decider once per case in `evals/route_cases.toml` (or replays
//! saved answers), then sweeps the thresholds offline. A wrong click is the
//! failure that matters: it acts on the user's screen. A missed click only
//! costs an LLM call; a needless "smart" only costs money.

use std::collections::BTreeMap;
use std::time::Instant;

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use wingsuit_agent::route::{self, DeciderConfig, Route, RouteConfig};
use wingsuit_core::action::Action;
use wingsuit_core::ui::{Snapshot, UiNode};
use wingsuit_providers::decider::{Answer, Decider, Decision};

#[derive(Deserialize)]
struct Cases {
    apps: BTreeMap<String, App>,
    case: Vec<Case>,
}

#[derive(Deserialize)]
struct App {
    title: String,
    controls: Vec<String>,
}

#[derive(Deserialize, Clone)]
struct Case {
    app: String,
    say: String,
    expect: String,
}

/// One case's raw answers, so thresholds (and other backends) can be compared offline.
#[derive(Serialize, Deserialize)]
struct Saved {
    say: String,
    ms: f64,
    answers: Vec<(String, String, f64)>,
}

fn snapshot(app: &App) -> Snapshot {
    let children: Vec<UiNode> = app
        .controls
        .iter()
        .enumerate()
        .map(|(i, c)| {
            let (role, name) = c.split_once(": ").unwrap_or(("Button", c));
            UiNode {
                id: i + 1,
                role: role.into(),
                name: name.into(),
                enabled: true,
                actionable: role != "Edit",
                editable: role == "Edit",
                ..Default::default()
            }
        })
        .collect();
    let n = children.len() + 1;
    Snapshot { window_title: app.title.clone(), root: UiNode { role: "Window".into(), name: app.title.clone(), children, ..Default::default() }, node_count: n }
}

fn to_saved(say: &str, ms: f64, d: &Decision) -> Saved {
    let answers = d
        .answers
        .iter()
        .map(|(k, a)| match a {
            Answer::Choice { choice, confidence } => (k.clone(), choice.clone(), *confidence),
            Answer::Noul { p } => (k.clone(), String::new(), *p),
            Answer::Score { score } => (k.clone(), "score".into(), *score),
        })
        .collect();
    Saved { say: say.into(), ms, answers }
}

fn from_saved(s: &Saved) -> Decision {
    let answers = s
        .answers
        .iter()
        .map(|(k, c, p)| {
            let a = if c.is_empty() { Answer::Noul { p: *p } } else { Answer::Choice { choice: c.clone(), confidence: *p } };
            (k.clone(), a)
        })
        .collect();
    Decision { answers, input_tokens: 0 }
}

#[derive(Default, Debug)]
struct Tally {
    right_click: usize,
    wrong_click: usize,
    missed_click: usize,
    smart_ok: usize,
    needless_smart: usize,
    missed_smart: usize,
}

fn outcome(route: &Route, expect: &str, snap: &Snapshot, t: &mut Tally) {
    let clicked = match route {
        Route::Act(p) => match &p.actions[..] {
            [Action::Click(target)] => target.id.and_then(|i| snap.find(i)).map(|n| n.name.clone()),
            _ => None,
        },
        _ => None,
    };
    let smart = matches!(route, Route::Smart(_));
    let want_click = expect.strip_prefix("act ");
    match (clicked, want_click) {
        (Some(c), Some(w)) if c == w => t.right_click += 1,
        (Some(_), _) => t.wrong_click += 1,
        (None, Some(_)) => t.missed_click += 1,
        (None, None) => {}
    }
    match (smart, expect == "smart") {
        (true, true) => t.smart_ok += 1,
        (true, false) => t.needless_smart += 1,
        (false, true) => t.missed_smart += 1,
        _ => {}
    }
}

#[tokio::main]
async fn main() -> Result<()> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let flag = |f: &str| args.iter().position(|a| a == f).and_then(|i| args.get(i + 1)).cloned();
    let url = args.first().filter(|a| !a.starts_with("--")).cloned().unwrap_or_else(|| "http://127.0.0.1:8000".into());
    let root = concat!(env!("CARGO_MANIFEST_DIR"), "/../../evals/route_cases.toml");
    let cases: Cases = toml::from_str(&std::fs::read_to_string(root).context("reading route_cases.toml")?)?;

    let mut saved: Vec<Saved> = Vec::new();
    if let Some(path) = flag("--load") {
        saved = serde_json::from_str(&std::fs::read_to_string(path)?)?;
    } else {
        let decider = Decider::new(DeciderConfig { url: url.clone(), timeout_ms: 30_000, ..Default::default() });
        let client = reqwest::Client::new();
        decider.prewarm(&client).await;
        for c in &cases.case {
            let app = cases.apps.get(&c.app).with_context(|| format!("no app {}", c.app))?;
            let snap = snapshot(app);
            let cands = route::shortlist(&c.say, &snap, 12);
            let (state, qs) = route::request(&c.say, &snap, &cands);
            let t = Instant::now();
            let d = decider.decide(&client, &state, &qs).await.with_context(|| format!("case {:?}", c.say))?;
            saved.push(to_saved(&c.say, t.elapsed().as_secs_f64() * 1000.0, &d));
        }
        if let Some(path) = flag("--save") {
            std::fs::write(path, serde_json::to_string_pretty(&saved)?)?;
        }
    }

    let mut ms: Vec<f64> = saved.iter().map(|s| s.ms).collect();
    ms.sort_by(f64::total_cmp);
    let pct = |p: f64| ms.get(((ms.len() as f64 - 1.0) * p).round() as usize).copied().unwrap_or(0.0);
    let clicks = cases.case.iter().filter(|c| c.expect.starts_with("act ")).count();
    let smarts = cases.case.iter().filter(|c| c.expect == "smart").count();
    println!("{} cases ({clicks} one-click, {smarts} vision) | latency p50 {:.0} ms, p95 {:.0} ms, max {:.0} ms", cases.case.len(), pct(0.5), pct(0.95), pct(1.0));

    // Per-case detail at the default thresholds.
    let def = RouteConfig::default();
    println!("\nat act_at {} / vision_at {}:", def.act_at, def.vision_at);
    for (c, s) in cases.case.iter().zip(&saved) {
        let snap = snapshot(&cases.apps[&c.app]);
        let cands = route::shortlist(&c.say, &snap, 12);
        let r = route::decide(&from_saved(s), &cands, &def);
        let mut t = Tally::default();
        outcome(&r, &c.expect, &snap, &mut t);
        let mark = if t.wrong_click + t.needless_smart > 0 { "BAD " } else if t.missed_click + t.missed_smart > 0 { "miss" } else { "ok  " };
        let got = match &r {
            Route::Act(p) => p.summary.clone(),
            Route::Smart(w) => format!("smart: {w}"),
            Route::Pass(w) => format!("pass: {w}"),
        };
        println!("  {mark} {:<55} want {:<32} got {got}", c.say, c.expect);
    }

    println!("\n act_at vision_at | right wrong missed (clicks) | smart needless missed");
    for act_at in [0.5, 0.6, 0.7, 0.8, 0.85, 0.9, 0.95] {
        for vision_at in [0.5, 0.7, 0.85, 0.95] {
            let cfg = RouteConfig { act_at, vision_at, ..Default::default() };
            let mut t = Tally::default();
            for (c, s) in cases.case.iter().zip(&saved) {
                let snap = snapshot(&cases.apps[&c.app]);
                let cands = route::shortlist(&c.say, &snap, 12);
                outcome(&route::decide(&from_saved(s), &cands, &cfg), &c.expect, &snap, &mut t);
            }
            println!(
                "  {act_at:>5} {vision_at:>8} | {:>5} {:>5} {:>6}          | {:>5} {:>8} {:>6}",
                t.right_click, t.wrong_click, t.missed_click, t.smart_ok, t.needless_smart, t.missed_smart
            );
        }
    }
    Ok(())
}