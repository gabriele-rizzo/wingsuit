//! Build fine-tuning data for the decision model (Laya's `laya-train` JSONL:
//! `{state, questions, expected}` per line), with the exact state, shortlist
//! and question the router asks at run time.
//!
//! ```text
//! cargo run -p wingsuit-agent --example route_dataset -- \
//!     [--generated screens.json] [--log route-log.jsonl ...] --out train.jsonl
//! cargo run -p wingsuit-agent --example route_dataset -- --cases evals/route_cases.toml --out eval.jsonl
//! ```
//!
//! - `--generated`: `[{title, controls: [{role, name}], commands: [{say, kind, control}]}]`,
//!   kind = click | pass | vision (synthetic screens labelled by an LLM).
//! - `--log`: Wingsuit's route log (`--route-log`), labelled from what the LLM did.
//! - `--cases`: the route bench cases (keep them out of training: they're the test).

use std::collections::{BTreeMap, HashSet};

use anyhow::{Context, Result};
use serde::Deserialize;
use serde_json::json;
use wingsuit_agent::route::{self, LogEntry, MORE, NEXT, PICTURE};
use wingsuit_core::ui::Snapshot;

#[derive(Deserialize)]
struct Screen {
    title: String,
    controls: Vec<Control>,
    #[serde(default)]
    commands: Vec<Command>,
}

#[derive(Deserialize)]
struct Control {
    role: String,
    name: String,
}

#[derive(Deserialize)]
struct Command {
    say: String,
    kind: String,
    control: Option<String>,
}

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

#[derive(Deserialize)]
struct Case {
    app: String,
    say: String,
    expect: String,
}

/// One training row: what to say, on which screen, and the right answer
/// ("click" + control name, "pass" or "vision").
fn row(say: &str, snap: &Snapshot, kind: &str, control: Option<&str>) -> (serde_json::Value, &'static str) {
    let candidates = route::shortlist(say, snap, 12);
    let (state, questions) = route::request(say, snap, &candidates);
    let (expected, class) = match (kind, control) {
        ("click", Some(name)) => match candidates.iter().find(|n| n.name.trim() == name.trim()) {
            Some(n) => (format!("e{}", n.id), "click"),
            // Not offered (duplicate name, or past the shortlist): from Laya's view it's "more".
            None => (MORE.to_string(), "click-unlisted"),
        },
        ("vision", _) => (PICTURE.to_string(), "vision"),
        _ => (MORE.to_string(), "pass"),
    };
    let qs: serde_json::Map<String, serde_json::Value> = questions.iter().map(|(k, q)| (k.clone(), q.to_json())).collect();
    (json!({ "state": state, "questions": qs, "expected": { NEXT: expected } }), class)
}

fn main() -> Result<()> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let all = |f: &str| args.windows(2).filter(|w| w[0] == f).map(|w| w[1].clone()).collect::<Vec<_>>();
    let out = all("--out").pop().context("--out <file.jsonl>")?;
    let mut rows = Vec::new();
    let mut held_out: HashSet<String> = HashSet::new();
    let bench = concat!(env!("CARGO_MANIFEST_DIR"), "/../../evals/route_cases.toml");
    if let Ok(text) = std::fs::read_to_string(bench) {
        let c: Cases = toml::from_str(&text)?;
        held_out.extend(c.case.iter().map(|c| c.say.to_lowercase()));
    }

    for path in all("--cases") {
        let c: Cases = toml::from_str(&std::fs::read_to_string(&path)?)?;
        for case in &c.case {
            let app = c.apps.get(&case.app).with_context(|| format!("no app {}", case.app))?;
            let snap = route::synthetic_snapshot(&app.title, app.controls.iter().map(|c| c.split_once(": ").unwrap_or(("Button", c))));
            let (kind, control) = match case.expect.strip_prefix("act ") {
                Some(name) => ("click", Some(name)),
                None if case.expect == "smart" => ("vision", None),
                None => ("pass", None),
            };
            rows.push(row(&case.say, &snap, kind, control));
        }
        held_out.clear(); // writing the eval set itself
    }
    for path in all("--generated") {
        let screens: Vec<Screen> = serde_json::from_str(&std::fs::read_to_string(&path)?)?;
        for s in screens.iter().filter(|s| !s.controls.is_empty()) {
            let snap = route::synthetic_snapshot(&s.title, s.controls.iter().map(|c| (c.role.as_str(), c.name.as_str())));
            for c in s.commands.iter().filter(|c| !held_out.contains(&c.say.to_lowercase())) {
                rows.push(row(&c.say, &snap, &c.kind, c.control.as_deref()));
            }
        }
    }
    for path in all("--log") {
        for line in std::fs::read_to_string(&path)?.lines().filter(|l| !l.trim().is_empty()) {
            let e: LogEntry = serde_json::from_str(line)?;
            let snap = route::synthetic_snapshot(&e.title, e.controls.iter().map(|c| c.split_once(": ").unwrap_or(("Button", c))));
            let (kind, control) = e.label();
            rows.push(row(&e.say, &snap, kind, control.as_deref()));
        }
    }

    let mut counts: BTreeMap<&str, usize> = BTreeMap::new();
    let mut text = String::new();
    for (r, class) in &rows {
        *counts.entry(class).or_default() += 1;
        text.push_str(&serde_json::to_string(r)?);
        text.push('\n');
    }
    std::fs::write(&out, text)?;
    println!("{} rows -> {out}: {counts:?}", rows.len());
    Ok(())
}