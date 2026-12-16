//! `wingsuit eval`: a fixed suite of everyday tasks run through the real
//! engine (reflex -> fast brain -> smart brain), each checked on the screen
//! afterwards, with timings, steps, tokens and cost.
//!
//! This part is platform-independent: the task file, results, statistics,
//! the summary table and comparisons between runs. The runner that drives
//! the desktop is in `run.rs` (Windows).

use std::collections::BTreeMap;

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};

#[cfg(any(windows, target_os = "macos"))]
mod run;
#[cfg(any(windows, target_os = "macos"))]
pub use run::{EvalOptions, MemoryMode, run};

/// The built-in suite for this OS (`evals/tasks.toml`, `evals/tasks-macos.toml`).
#[cfg(not(target_os = "macos"))]
pub const DEFAULT_SUITE: &str = include_str!("../../../../evals/tasks.toml");
#[cfg(target_os = "macos")]
pub const DEFAULT_SUITE: &str = include_str!("../../../../evals/tasks-macos.toml");

/// The spike's pass bar: median end of speech -> first action.
pub const SPIKE_TARGET_MS: u64 = 1500;

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct Suite {
    #[serde(rename = "task", default)]
    pub tasks: Vec<Task>,
}

/// One task. See `evals/tasks.toml` for the fields in use.
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Task {
    pub id: String,
    /// What the user says (or types).
    pub instruction: String,
    /// Window to start in (title substring). None: whatever is in front.
    #[serde(default)]
    pub app: Option<String>,
    /// Start menu name to launch when no window matches `app`.
    #[serde(default)]
    pub launch: Option<String>,
    /// Action lines run without a model before the clock starts (reset the app).
    /// `{evals_url}` is the file URL of the evals folder (for local pages).
    #[serde(default)]
    pub setup: Vec<String>,
    /// Action lines run in the task's app after the check (not timed): close
    /// what setup opened, e.g. the new Chrome tab.
    #[serde(default)]
    pub cleanup: Vec<String>,
    /// All of these must be visible afterwards: element names, field values
    /// or window titles (case-insensitive substring).
    #[serde(default)]
    pub check: Vec<String>,
    /// None of these may be visible afterwards.
    #[serde(default)]
    pub check_absent: Vec<String>,
    /// Each must be the whole text of some element (a calculator result "50",
    /// not the "250 ÷ 5" above it).
    #[serde(default)]
    pub check_exact: Vec<String>,
    /// Each must be in the title of the front window (Finder's "Downloads",
    /// not the sidebar item of the same name).
    #[serde(default)]
    pub check_title: Vec<String>,
    /// Text field (label contains the key) -> its exact text afterwards:
    /// { "Confirm reference" = "WS-48213-QX" }.
    #[serde(default)]
    pub check_field: BTreeMap<String, String>,
    /// Window to check (title substring); defaults to `app`. The foreground
    /// window is always checked too.
    #[serde(default)]
    pub check_window: Option<String>,
    #[serde(default)]
    pub tags: Vec<String>,
    /// Recording of the instruction for `--voice` (else it is synthesized).
    #[serde(default)]
    pub wav: Option<String>,
    #[serde(default = "default_timeout")]
    pub timeout_s: u64,
    /// Press the stop button this long after the instruction. The task then
    /// passes only if the engine stops within [`STOP_WITHIN_MS`].
    #[serde(default)]
    pub stop_after_ms: Option<u64>,
}

/// How quickly a command must stop after the stop button (Esc).
pub const STOP_WITHIN_MS: u64 = 2000;

fn default_timeout() -> u64 {
    90
}

impl Suite {
    pub fn parse(text: &str) -> Result<Suite> {
        let suite: Suite = toml::from_str(text).context("reading the task file")?;
        let mut seen = std::collections::HashSet::new();
        for t in &suite.tasks {
            if !seen.insert(t.id.as_str()) {
                bail!("task id \"{}\" is used twice", t.id);
            }
            if t.check.is_empty() && t.check_absent.is_empty() && t.check_exact.is_empty() && t.check_title.is_empty() && t.check_field.is_empty() {
                bail!("task \"{}\" has no check: nothing would tell whether it worked", t.id);
            }
            for line in t.setup.iter().chain(&t.cleanup) {
                match wingsuit_core::parse_line(line) {
                    Some(Ok(_)) => {}
                    _ => bail!("task \"{}\": setup/cleanup line \"{line}\" is not a valid action", t.id),
                }
            }
        }
        Ok(suite)
    }

    /// Keep tasks whose id contains one of `only` and that carry one of `tags`
    /// (empty lists keep everything).
    pub fn filter(&mut self, only: &[String], tags: &[String]) {
        self.tasks.retain(|t| {
            (only.is_empty() || only.iter().any(|o| t.id.contains(o.as_str())))
                && (tags.is_empty() || tags.iter().any(|g| t.tags.iter().any(|tg| tg == g)))
        });
    }
}

/// One run of one task.
#[derive(Debug, Clone, Default, Deserialize, Serialize)]
#[serde(default)]
pub struct RunResult {
    pub task: String,
    pub run: usize,
    /// "typed" (clock starts when the instruction is given) or "voice"
    /// (clock starts at the end of speech; includes speech-to-text).
    pub mode: String,
    pub passed: bool,
    /// Couldn't be attempted (app missing, setup failed): not counted.
    pub skipped: Option<String>,
    pub error: Option<String>,
    pub timed_out: bool,
    pub blocked: Option<String>,
    /// reflex, launch, replay, fast, vision or smart.
    pub path: String,
    pub first_action_ms: Option<u64>,
    pub total_ms: u64,
    pub fast_steps: usize,
    pub vision_steps: usize,
    pub smart_steps: usize,
    pub transcript: Option<String>,
    /// `check` entries that were not visible.
    pub missing: Vec<String>,
    /// `check_absent` entries that were visible.
    pub unexpected: Vec<String>,
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub thinking_tokens: u64,
    pub cost_usd: Option<f64>,
    /// Stop tasks: from the stop button to the command returning.
    pub stop_ms: Option<u64>,
    pub outcome: String,
    pub steps: Vec<String>,
    /// What the checked window showed, when the task failed (truncated).
    pub screen: Option<String>,
}

impl RunResult {
    pub fn counted(&self) -> bool {
        self.skipped.is_none()
    }
}

#[derive(Debug, Clone, Default, Deserialize, Serialize)]
#[serde(default)]
pub struct Meta {
    pub started: String,
    pub label: Option<String>,
    pub commit: Option<String>,
    pub fast_model: String,
    pub smart_model: String,
    pub vision_model: Option<String>,
    /// Screenshot size limit (longest side, px).
    pub vision_max_side: Option<u32>,
    pub effort: String,
    pub smart_effort: String,
    pub mode: String,
    pub runs_per_task: usize,
    pub memory: String,
    pub plan: Option<String>,
}

#[derive(Debug, Clone, Default, Deserialize, Serialize)]
#[serde(default)]
pub struct Summary {
    pub runs: usize,
    pub passed: usize,
    pub skipped: usize,
    pub pass_rate: f64,
    pub median_first_action_ms: Option<u64>,
    pub p90_first_action_ms: Option<u64>,
    pub median_total_ms: Option<u64>,
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub cost_usd: f64,
    pub by_path: BTreeMap<String, usize>,
    /// Voice mode only: median first action under [`SPIKE_TARGET_MS`].
    pub spike_pass: Option<bool>,
}

#[derive(Debug, Clone, Default, Deserialize, Serialize)]
#[serde(default)]
pub struct EvalFile {
    pub meta: Meta,
    pub summary: Summary,
    pub results: Vec<RunResult>,
}

/// Nearest-rank percentile (`p` in 0..=100) of unsorted values.
pub fn percentile(values: &[u64], p: u64) -> Option<u64> {
    if values.is_empty() {
        return None;
    }
    let mut v = values.to_vec();
    v.sort_unstable();
    let rank = (p * v.len() as u64).div_ceil(100).max(1) as usize;
    Some(v[rank.min(v.len()) - 1])
}

pub fn median(values: &[u64]) -> Option<u64> {
    percentile(values, 50)
}

pub fn summarize(results: &[RunResult], mode: &str) -> Summary {
    let counted: Vec<&RunResult> = results.iter().filter(|r| r.counted()).collect();
    let firsts: Vec<u64> = counted.iter().filter_map(|r| r.first_action_ms).collect();
    let totals: Vec<u64> = counted.iter().map(|r| r.total_ms).collect();
    let passed = counted.iter().filter(|r| r.passed).count();
    let mut by_path = BTreeMap::new();
    for r in &counted {
        *by_path.entry(r.path.clone()).or_insert(0) += 1;
    }
    let median_first = median(&firsts);
    Summary {
        runs: counted.len(),
        passed,
        skipped: results.len() - counted.len(),
        pass_rate: if counted.is_empty() { 0.0 } else { passed as f64 / counted.len() as f64 },
        median_first_action_ms: median_first,
        p90_first_action_ms: percentile(&firsts, 90),
        median_total_ms: median(&totals),
        input_tokens: counted.iter().map(|r| r.input_tokens).sum(),
        output_tokens: counted.iter().map(|r| r.output_tokens).sum(),
        cost_usd: counted.iter().filter_map(|r| r.cost_usd).fold(0.0, |a, c| a + c),
        by_path,
        spike_pass: (mode == "voice").then(|| median_first.is_some_and(|m| m < SPIKE_TARGET_MS)),
    }
}

fn ms(v: Option<u64>) -> String {
    v.map(|v| format!("{v}")).unwrap_or_else(|| "-".into())
}

/// Per-task rows: the runs of each task grouped, in suite order.
fn by_task(results: &[RunResult]) -> Vec<(String, Vec<&RunResult>)> {
    let mut out: Vec<(String, Vec<&RunResult>)> = Vec::new();
    for r in results {
        match out.iter_mut().find(|(id, _)| *id == r.task) {
            Some((_, v)) => v.push(r),
            None => out.push((r.task.clone(), vec![r])),
        }
    }
    out
}

fn most_common<'a>(items: impl Iterator<Item = &'a str>) -> String {
    let mut counts: BTreeMap<&str, usize> = BTreeMap::new();
    for i in items {
        *counts.entry(i).or_insert(0) += 1;
    }
    counts.into_iter().max_by_key(|(_, n)| *n).map(|(k, _)| k.to_string()).unwrap_or_else(|| "-".into())
}

/// The table printed after a run.
pub fn render_summary(file: &EvalFile) -> String {
    let mut s = String::new();
    s.push_str(&format!(
        "{:<22} {:>5} {:<7} {:>8} {:>8} {:>6} {:>8} {:>8}\n",
        "task", "pass", "path", "first", "total", "steps", "tokens", "cost $"
    ));
    for (id, runs) in by_task(&file.results) {
        let counted: Vec<&&RunResult> = runs.iter().filter(|r| r.counted()).collect();
        if counted.is_empty() {
            let why = runs[0].skipped.as_deref().unwrap_or("skipped");
            s.push_str(&format!("{:<22} skipped: {}\n", short(&id, 22), short(why, 60)));
            continue;
        }
        let passed = counted.iter().filter(|r| r.passed).count();
        let firsts: Vec<u64> = counted.iter().filter_map(|r| r.first_action_ms).collect();
        let totals: Vec<u64> = counted.iter().map(|r| r.total_ms).collect();
        let steps: Vec<u64> = counted.iter().map(|r| (r.fast_steps + r.vision_steps + r.smart_steps) as u64).collect();
        let tokens: u64 = counted.iter().map(|r| r.input_tokens + r.output_tokens).sum::<u64>() / counted.len() as u64;
        // (fold from +0.0: an empty f64 sum is -0.0 and prints as "-0.0000")
        let cost: f64 = counted.iter().filter_map(|r| r.cost_usd).fold(0.0, |a, c| a + c) / counted.len() as f64;
        s.push_str(&format!(
            "{:<22} {:>5} {:<7} {:>8} {:>8} {:>6} {:>8} {:>8.4}\n",
            short(&id, 22),
            format!("{passed}/{}", counted.len()),
            most_common(counted.iter().map(|r| r.path.as_str())),
            ms(median(&firsts)),
            ms(median(&totals)),
            ms(median(&steps)),
            tokens,
            cost
        ));
        if let Some(fail) = counted.iter().find(|r| !r.passed) {
            s.push_str(&format!("{:<22}   ✗ {}\n", "", failure_reason(fail)));
        }
    }
    let m = &file.summary;
    s.push_str(&format!(
        "\n{}/{} passed ({:.0}%){}  |  first action: median {} ms, p90 {} ms  |  total: median {} ms\n",
        m.passed,
        m.runs,
        m.pass_rate * 100.0,
        if m.skipped > 0 { format!(", {} skipped", m.skipped) } else { String::new() },
        ms(m.median_first_action_ms),
        ms(m.p90_first_action_ms),
        ms(m.median_total_ms)
    ));
    s.push_str(&format!(
        "paths: {}  |  tokens: in {} out {}  |  cost ${:.4}\n",
        m.by_path.iter().map(|(k, v)| format!("{k} {v}")).collect::<Vec<_>>().join(", "),
        m.input_tokens,
        m.output_tokens,
        m.cost_usd
    ));
    match m.spike_pass {
        Some(pass) => s.push_str(&format!(
            "spike target (median end of speech -> first action < {SPIKE_TARGET_MS} ms): {} ({} ms)\n",
            if pass { "PASS" } else { "FAIL" },
            ms(m.median_first_action_ms)
        )),
        None => s.push_str("typed mode: times start when the instruction is given (no speech-to-text). Use --voice for the spike number.\n"),
    }
    if let Some(p) = &file.meta.plan {
        s.push_str(&format!("{p}\n"));
    }
    s
}

pub fn failure_reason(r: &RunResult) -> String {
    if let Some(e) = &r.error {
        return format!("error: {}", short(e, 80));
    }
    let mut why = Vec::new();
    if r.timed_out {
        why.push("timed out".to_string());
    }
    if let Some(s) = r.stop_ms.filter(|s| *s > STOP_WITHIN_MS) {
        why.push(format!("took {s} ms to stop"));
    }
    if let Some(b) = &r.blocked {
        why.push(format!("waited for the user ({})", short(b, 50)));
    }
    if !r.missing.is_empty() {
        why.push(format!("not visible: {}", r.missing.iter().map(|m| format!("\"{m}\"")).collect::<Vec<_>>().join(", ")));
    }
    if !r.unexpected.is_empty() {
        why.push(format!("still visible: {}", r.unexpected.iter().map(|m| format!("\"{m}\"")).collect::<Vec<_>>().join(", ")));
    }
    if why.is_empty() {
        why.push(format!("engine said: {}", short(&r.outcome, 60)));
    }
    why.join("; ")
}

fn delta(old: Option<u64>, new: Option<u64>) -> String {
    match (old, new) {
        (Some(o), Some(n)) => {
            let d = n as i64 - o as i64;
            let pct = if o > 0 { d as f64 * 100.0 / o as f64 } else { 0.0 };
            format!("{o} -> {n} ({d:+} ms, {pct:+.0}%)")
        }
        (o, n) => format!("{} -> {}", ms(o), ms(n)),
    }
}

/// How `new` differs from a `baseline` run: overall, then per task.
pub fn render_compare(baseline: &EvalFile, new: &EvalFile) -> String {
    let (b, n) = (&baseline.summary, &new.summary);
    let mut s = format!(
        "compared with {} ({}{}):\n",
        baseline.meta.started,
        baseline.meta.commit.as_deref().unwrap_or("?"),
        baseline.meta.label.as_ref().map(|l| format!(", {l}")).unwrap_or_default()
    );
    if baseline.meta.mode != new.meta.mode {
        s.push_str(&format!("  note: modes differ ({} vs {}), times aren't comparable\n", baseline.meta.mode, new.meta.mode));
    }
    s.push_str(&format!("  passed:        {}/{} -> {}/{}\n", b.passed, b.runs, n.passed, n.runs));
    s.push_str(&format!("  first action:  {}\n", delta(b.median_first_action_ms, n.median_first_action_ms)));
    s.push_str(&format!("  p90 first:     {}\n", delta(b.p90_first_action_ms, n.p90_first_action_ms)));
    s.push_str(&format!("  total:         {}\n", delta(b.median_total_ms, n.median_total_ms)));
    s.push_str(&format!("  cost:          ${:.4} -> ${:.4}\n", b.cost_usd, n.cost_usd));
    let old_tasks = by_task(&baseline.results);
    let mut rows = Vec::new();
    for (id, runs) in by_task(&new.results) {
        let Some((_, old)) = old_tasks.iter().find(|(o, _)| *o == id) else { continue };
        let stat = |rs: &[&RunResult]| {
            let c: Vec<&&RunResult> = rs.iter().filter(|r| r.counted()).collect();
            let firsts: Vec<u64> = c.iter().filter_map(|r| r.first_action_ms).collect();
            (c.iter().filter(|r| r.passed).count(), c.len(), median(&firsts))
        };
        let (op, on, of) = stat(old);
        let (np, nn, nf) = stat(&runs);
        let pass_changed = (op * nn.max(1)) != (np * on.max(1));
        let slower = matches!((of, nf), (Some(o), Some(n)) if n > o + o / 5 + 100);
        let faster = matches!((of, nf), (Some(o), Some(n)) if o > n + n / 5 + 100);
        if pass_changed || slower || faster {
            rows.push(format!("  {:<22} pass {op}/{on} -> {np}/{nn}, first {}", short(&id, 22), delta(of, nf)));
        }
    }
    if rows.is_empty() {
        s.push_str("  no task changed noticeably (pass rate, or first action by >20% and >100 ms)\n");
    } else {
        s.push_str("  tasks that changed:\n");
        s.push_str(&rows.join("\n"));
        s.push('\n');
    }
    s
}

fn short(s: &str, n: usize) -> String {
    if s.chars().count() <= n {
        s.to_string()
    } else {
        format!("{}…", s.chars().take(n.saturating_sub(1)).collect::<String>())
    }
}

/// File URL of a folder (for `{evals_url}` in setup lines).
pub fn file_url(path: &std::path::Path) -> String {
    let p = path.to_string_lossy();
    // canonicalize on Windows gives a verbatim path (\\?\C:\...), which as
    // file:////?/C:/... makes Chrome search for it instead of opening it.
    let p = p.strip_prefix(r"\\?\").unwrap_or(&p);
    let p = p.replace('\\', "/").replace(' ', "%20");
    if p.starts_with('/') { format!("file://{p}") } else { format!("file:///{p}") }
}

/// UTC timestamp "2026-12-15 17:33:30" from Unix seconds.
pub fn utc_string(unix: u64) -> String {
    let (days, secs) = (unix / 86_400, unix % 86_400);
    // Howard Hinnant's civil_from_days.
    let z = days as i64 + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe + era * 400 + i64::from(m <= 2);
    format!("{y:04}-{m:02}-{d:02} {:02}:{:02}:{:02}", secs / 3600, secs % 3600 / 60, secs % 60)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn run(task: &str, passed: bool, first: Option<u64>, total: u64, path: &str) -> RunResult {
        RunResult { task: task.into(), passed, first_action_ms: first, total_ms: total, path: path.into(), mode: "voice".into(), ..Default::default() }
    }

    #[test]
    fn built_in_suites_are_valid() {
        for text in [include_str!("../../../../evals/tasks.toml"), include_str!("../../../../evals/tasks-macos.toml")] {
            let suite = Suite::parse(text).unwrap();
            assert!(suite.tasks.len() >= 20, "the spike needs 20 tasks, got {}", suite.tasks.len());
        }
    }

    #[test]
    fn hard_suite_is_valid() {
        let suite = Suite::parse(include_str!("../../../../evals/tasks-hard.toml")).unwrap();
        assert!(suite.tasks.iter().any(|t| t.stop_after_ms.is_some()));
    }

    #[test]
    fn rejects_duplicate_ids_and_unchecked_tasks() {
        let dup = "[[task]]\nid='a'\ninstruction='x'\ncheck=['y']\n[[task]]\nid='a'\ninstruction='x'\ncheck=['y']\n";
        assert!(Suite::parse(dup).is_err());
        assert!(Suite::parse("[[task]]\nid='a'\ninstruction='x'\n").is_err());
        assert!(Suite::parse("[[task]]\nid='a'\ninstruction='x'\ncheck=['y']\nsetup=['frobnicate']\n").is_err());
        assert!(Suite::parse("[[task]]\nid='a'\ninstruction='x'\ncheck=['y']\nsurprise=1\n").is_err());
        assert!(Suite::parse("[[task]]\nid='a'\ninstruction='x'\ncheck_field={ Name = 'Ada' }\n").is_ok());
    }

    #[test]
    fn filters_by_id_and_tag() {
        let mut s = Suite::parse(DEFAULT_SUITE).unwrap();
        s.filter(&["calc".into()], &[]);
        assert!(!s.tasks.is_empty() && s.tasks.iter().all(|t| t.id.contains("calc")));
    }

    #[test]
    fn percentiles() {
        assert_eq!(median(&[]), None);
        assert_eq!(median(&[5]), Some(5));
        assert_eq!(median(&[3, 1, 2]), Some(2));
        assert_eq!(median(&[4, 1, 3, 2]), Some(2));
        assert_eq!(percentile(&(1..=10).collect::<Vec<_>>(), 90), Some(9));
        assert_eq!(percentile(&[7, 9], 100), Some(9));
    }

    #[test]
    fn summary_skips_skipped_runs() {
        let mut skipped = run("c", false, None, 0, "");
        skipped.skipped = Some("no app".into());
        let results = vec![run("a", true, Some(1000), 2000, "fast"), run("b", false, Some(1400), 9000, "smart"), skipped];
        let s = summarize(&results, "voice");
        assert_eq!((s.runs, s.passed, s.skipped), (2, 1, 1));
        assert_eq!(s.median_first_action_ms, Some(1000));
        assert_eq!(s.spike_pass, Some(true));
        assert_eq!(summarize(&results, "typed").spike_pass, None);
        let file = EvalFile { summary: s, results, ..Default::default() };
        let table = render_summary(&file);
        assert!(table.contains("skipped: no app"));
        assert!(table.contains("PASS"));
    }

    #[test]
    fn compare_flags_changed_tasks() {
        let old = vec![run("a", true, Some(1000), 2000, "fast"), run("b", true, Some(1000), 2000, "fast")];
        let new = vec![run("a", true, Some(1050), 2000, "fast"), run("b", false, Some(2500), 9000, "smart")];
        let f = |r: Vec<RunResult>| EvalFile { summary: summarize(&r, "voice"), results: r, ..Default::default() };
        let out = render_compare(&f(old), &f(new));
        assert!(out.contains("  b "), "{out}");
        assert!(!out.contains("  a "), "{out}");
    }

    #[test]
    fn file_urls() {
        assert_eq!(file_url(std::path::Path::new("/Users/a b/evals")), "file:///Users/a%20b/evals");
        assert_eq!(file_url(std::path::Path::new("C:\\work\\evals")), "file:///C:/work/evals");
        assert_eq!(file_url(std::path::Path::new(r"\\?\C:\work\evals")), "file:///C:/work/evals");
    }

    #[test]
    fn utc_dates() {
        assert_eq!(utc_string(0), "1970-01-01 00:00:00");
        assert_eq!(utc_string(1_798_565_610), "2026-12-29 17:33:30");
        assert_eq!(utc_string(951_782_400), "2000-02-29 00:00:00");
    }
}