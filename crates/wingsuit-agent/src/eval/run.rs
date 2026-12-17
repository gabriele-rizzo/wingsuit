//! The eval runner: prepares each task's window, runs the instruction
//! through the engine, then checks the screen.

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use wingsuit_core::ui::RenderOptions;
use wingsuit_voice::{Mode, Pipeline, VoiceEvent};
use crate::platform::Backend;

use super::{EvalFile, Meta, RunResult, Suite, Task, render_compare, render_summary, summarize, utc_string};
use crate::config::{AgentConfig, Target};
use crate::engine::{CommandReport, Engine};
use crate::helpers::norm;
use crate::{audio, log};

/// Which app memory the engine uses during the eval.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MemoryMode {
    /// No memory: every run starts from zero (default; comparable runs).
    Off,
    /// A fresh, empty memory for this eval, discarded afterwards: shows
    /// what memory buys on repeated runs (`--runs 2+`).
    Fresh,
    /// Your real memory (%APPDATA%\wingsuit\memory). The eval will add to it.
    User,
}

pub struct EvalOptions {
    pub tasks_file: Option<PathBuf>,
    pub only: Vec<String>,
    pub tags: Vec<String>,
    pub runs: usize,
    pub voice: bool,
    pub memory: MemoryMode,
    /// Keep one conversation across tasks (default: fresh per task).
    pub keep_session: bool,
    pub out_dir: PathBuf,
    pub compare: Option<PathBuf>,
    pub label: Option<String>,
    pub list: bool,
}

/// Run the suite; returns the results file.
pub async fn run(opts: &EvalOptions, agent: &AgentConfig) -> Result<Option<PathBuf>> {
    let text = match &opts.tasks_file {
        Some(p) => std::fs::read_to_string(p).with_context(|| format!("reading {}", p.display()))?,
        None => super::DEFAULT_SUITE.to_string(),
    };
    let mut suite = Suite::parse(&text)?;
    suite.filter(&opts.only, &opts.tags);
    if suite.tasks.is_empty() {
        anyhow::bail!("no tasks match --only/--tag");
    }
    if opts.list {
        for t in &suite.tasks {
            println!("{:<22} [{}] {}  (in {})", t.id, t.tags.join(","), t.instruction, t.app.as_deref().unwrap_or("foreground"));
        }
        return Ok(None);
    }
    let baseline = match &opts.compare {
        Some(p) => Some(serde_json::from_str::<EvalFile>(&std::fs::read_to_string(p).with_context(|| format!("reading {}", p.display()))?).context("reading the baseline results")?),
        None => None,
    };

    let mut agent = agent.clone();
    agent.memory = opts.memory != MemoryMode::Off;
    let scratch_memory = std::env::temp_dir().join(format!("wingsuit-eval-memory-{}", std::process::id()));
    let memory = match opts.memory {
        MemoryMode::Fresh => {
            let _ = std::fs::remove_dir_all(&scratch_memory);
            crate::memory::Memory::at(scratch_memory.clone())
        }
        _ => crate::memory::Memory::default(),
    };
    let mode = if opts.voice { "voice" } else { "typed" };
    let unix = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0);
    let mut file = EvalFile {
        meta: Meta {
            started: format!("{} UTC", utc_string(unix)),
            label: opts.label.clone(),
            commit: git_commit(),
            fast_model: agent.model.clone().unwrap_or_else(|| "haiku".into()),
            smart_model: agent.smart_model.clone(),
            vision_model: agent.vision_model.clone(),
            vision_max_side: Some(crate::platform::vision::max_side()),
            effort: agent.effort.clone(),
            smart_effort: agent.smart_effort.clone(),
            mode: mode.into(),
            runs_per_task: opts.runs.max(1),
            memory: format!("{:?}", opts.memory).to_lowercase(),
            plan: None,
        },
        ..Default::default()
    };
    std::fs::create_dir_all(&opts.out_dir).with_context(|| format!("creating {}", opts.out_dir.display()))?;
    let stamp = utc_string(unix).replace([' ', ':'], "-");
    let out = opts.out_dir.join(match &opts.label {
        Some(l) => format!("{stamp}-{}.json", l.replace(|c: char| !c.is_ascii_alphanumeric() && c != '-', "_")),
        None => format!("{stamp}.json"),
    });

    // Voice: speech-to-text on recordings (synthesized with Windows' own voice when missing).
    let mut pipeline = if opts.voice { Some(audio::pipeline(Mode::PushToTalk, 400, 300, agent.speech_languages().as_deref())?) } else { None };
    let audio_dir = opts.out_dir.parent().unwrap_or(Path::new(".")).join("audio");
    // The evals folder, for local test pages ({evals_url} in setup lines).
    let evals_dir = match &opts.tasks_file {
        Some(p) => p.parent().map(Path::to_path_buf).unwrap_or_default(),
        None => PathBuf::from("evals"),
    };
    let evals_url = super::file_url(&std::fs::canonicalize(&evals_dir).unwrap_or(evals_dir));

    let total_runs = suite.tasks.len() * opts.runs.max(1);
    eprintln!(
        "wingsuit eval: {} tasks x {} = {total_runs} runs, {mode} mode, fast {} / smart {}, memory {}",
        suite.tasks.len(),
        opts.runs.max(1),
        file.meta.fast_model,
        file.meta.smart_model,
        file.meta.memory
    );
    let mut apps: Vec<&str> = suite.tasks.iter().filter_map(|t| t.app.as_deref()).collect();
    apps.dedup();
    eprintln!("This drives real apps on this computer ({}). Don't touch the mouse or keyboard; Esc stops the current task.\n", apps.join(", "));

    let start_target = Target::default();
    let mut engine = Engine::start_with(&agent, &start_target, memory, false).await?;
    // What was open before, so the windows the tasks leave behind can be closed after.
    let started = std::time::SystemTime::now();
    let before: HashSet<u64> = engine.backend.top_level_windows().unwrap_or_default().iter().map(|(_, w)| engine.backend.window_key(w)).collect();
    let mut n = 0usize;
    for round in 1..=opts.runs.max(1) {
        for task in &suite.tasks {
            n += 1;
            eprintln!("── [{n}/{total_runs}] {} (run {round}): \"{}\"", task.id, task.instruction);
            let r = run_task(&mut engine, task, round, opts, pipeline.as_mut(), &audio_dir, &evals_url).await;
            let line = if let Some(s) = &r.skipped {
                format!("   SKIPPED: {s}")
            } else if r.passed {
                let stop = r.stop_ms.map(|s| format!(" | stopped in {s} ms")).unwrap_or_default();
                format!("   PASS  {} | first {} ms | total {} ms{stop}", r.path, r.first_action_ms.map(|v| v.to_string()).unwrap_or("-".into()), r.total_ms)
            } else {
                format!("   FAIL  {} | {}", r.path, super::failure_reason(&r))
            };
            eprintln!("{line}\n");
            file.results.push(r);
            // Write after every task so an interrupted eval keeps its data.
            file.summary = summarize(&file.results, mode);
            std::fs::write(&out, serde_json::to_string_pretty(&file)?).with_context(|| format!("writing {}", out.display()))?;
        }
    }
    close_leftovers(&engine.backend, &suite, &before, started);
    file.meta.plan = engine_plan(&engine);
    file.summary = summarize(&file.results, mode);
    std::fs::write(&out, serde_json::to_string_pretty(&file)?)?;
    if let Some(o) = engine.overlay.take() {
        o.idle();
        std::thread::sleep(Duration::from_millis(500));
    }
    drop(engine);
    if opts.memory == MemoryMode::Fresh {
        let _ = std::fs::remove_dir_all(&scratch_memory);
    }

    println!("\n{}", render_summary(&file));
    if let Some(b) = &baseline {
        println!("{}", render_compare(b, &file));
    }
    println!("results: {}", out.display());
    Ok(Some(out))
}

fn engine_plan(engine: &Engine<'_>) -> Option<String> {
    engine.total_usage().plan.clone()
}

async fn run_task(engine: &mut Engine<'_>, task: &Task, round: usize, opts: &EvalOptions, pipeline: Option<&mut Pipeline>, audio_dir: &Path, evals_url: &str) -> RunResult {
    let mut r = RunResult { task: task.id.clone(), run: round, mode: if opts.voice { "voice" } else { "typed" }.into(), ..Default::default() };

    // 1. The app, reset to a known state (not timed).
    if let Err(e) = prepare(&engine.backend, task, evals_url) {
        r.skipped = Some(format!("{e:#}"));
        return r;
    }
    engine.target = Target { window: task.app.clone(), delay: 0 };
    if !opts.keep_session {
        engine.reset_conversation().await;
    }

    // 2. The instruction, spoken or typed. The clock starts at the end of
    // speech (voice) or now (typed).
    let (text, t0) = match pipeline {
        Some(p) => match transcribe(p, task, audio_dir) {
            Ok((text, end)) => {
                log!("   heard: \"{text}\"");
                r.transcript = Some(text.clone());
                (text, end)
            }
            Err(e) => {
                r.skipped = Some(format!("audio: {e:#}"));
                return r;
            }
        },
        None => (task.instruction.clone(), Instant::now()),
    };
    if text.trim().is_empty() {
        r.error = Some("speech-to-text heard nothing".into());
        return r;
    }

    // 3. Run it, with a timeout that stops the command like Esc would.
    let timeout = Duration::from_secs(task.timeout_s.max(5));
    let mut stop_pressed: Option<Instant> = None;
    let report: Result<CommandReport> = {
        let fut = engine.command(&text, t0, None);
        tokio::pin!(fut);
        let stop_button = async {
            match task.stop_after_ms {
                Some(ms) => tokio::time::sleep_until(tokio::time::Instant::from_std(t0 + Duration::from_millis(ms))).await,
                None => std::future::pending().await,
            }
        };
        tokio::select! {
            res = &mut fut => res,
            _ = stop_button => {
                stop_pressed = Some(Instant::now());
                log!("   pressing stop after {} ms", task.stop_after_ms.unwrap_or(0));
                crate::platform::stop::request();
                let res = match tokio::time::timeout(Duration::from_secs(20), &mut fut).await {
                    Ok(res) => res,
                    Err(_) => Err(anyhow::anyhow!("didn't stop within 20 s of the stop button")),
                };
                r.stop_ms = stop_pressed.map(|t| t.elapsed().as_millis() as u64);
                res
            }
            _ = tokio::time::sleep(timeout) => {
                r.timed_out = true;
                log!("   timed out after {} s: stopping", timeout.as_secs());
                crate::platform::stop::request();
                match tokio::time::timeout(Duration::from_secs(20), &mut fut).await {
                    Ok(res) => res,
                    Err(_) => Err(anyhow::anyhow!("didn't stop within 20 s of the timeout")),
                }
            }
        }
    };
    let report = match report {
        Ok(rep) => rep,
        Err(e) => {
            r.error = Some(format!("{e:#}"));
            r.total_ms = t0.elapsed().as_millis() as u64;
            CommandReport::default()
        }
    };
    if r.error.is_none() {
        r.path = report.path.to_string();
        r.first_action_ms = report.first_action_ms;
        r.total_ms = report.total_ms;
        r.fast_steps = report.fast_steps;
        r.vision_steps = report.vision_steps;
        r.smart_steps = report.smart_steps;
        r.blocked = report.blocked.clone();
        r.outcome = report.outcome.clone();
        r.steps = report.steps.clone();
        r.input_tokens = report.usage.total_input();
        r.output_tokens = report.usage.output;
        r.thinking_tokens = report.usage.thinking;
        r.cost_usd = report.usage.cost_usd;
    }

    // 4. Check the screen (after a moment for the UI to settle).
    std::thread::sleep(Duration::from_millis(500));
    let (texts, untabbed, fields, screen) = visible(&engine.backend, task);
    let front_title = engine.backend.foreground_window().ok().and_then(|w| w.get_name().ok()).map(|t| norm(&t)).unwrap_or_default();
    r.missing = task.check.iter().filter(|c| !texts.contains(&norm(c))).cloned().collect();
    r.missing.extend(task.check_exact.iter().filter(|c| !texts.lines().any(|l| l == norm(c))).map(|c| format!("exactly \"{c}\"")));
    for (label, want) in &task.check_field {
        let (label_n, want_n) = (norm(label), norm(want));
        if !fields.iter().any(|(name, value)| norm(name).contains(&label_n) && norm(value) == want_n) {
            let got: Vec<&str> = fields.iter().filter(|(name, _)| norm(name).contains(&label_n)).map(|(_, v)| v.as_str()).collect();
            r.missing.push(format!("field \"{label}\" = \"{want}\" (is {got:?})"));
        }
    }
    r.missing.extend(task.check_title.iter().filter(|c| !front_title.contains(&norm(c))).map(|c| format!("title \"{c}\"")));
    // Tab names don't count against check_absent: Notepad keeps old tabs
    // (one named "the cat sat on the mat" failed every later run).
    r.unexpected = task.check_absent.iter().filter(|c| untabbed.contains(&norm(c))).cloned().collect();
    if task.stop_after_ms.is_some() && stop_pressed.is_none() {
        r.missing.push("a stop (the task ended before the stop button)".into());
    }
    let stopped_in_time = r.stop_ms.is_none_or(|s| s <= super::STOP_WITHIN_MS);
    r.passed = r.error.is_none() && !r.timed_out && stopped_in_time && r.blocked.is_none() && r.missing.is_empty() && r.unexpected.is_empty();
    if !r.passed {
        r.screen = Some(screen.chars().take(6000).collect());
    }
    cleanup(&engine.backend, task);
    r
}

/// After the whole run: close the windows the tasks opened (new since the
/// start, in the tasks' apps or in apps the eval launched), discarding the
/// test documents, then quit the apps the eval launched. Windows that were
/// already open are left alone.
fn close_leftovers(backend: &Backend, suite: &Suite, before: &HashSet<u64>, started: std::time::SystemTime) {
    crate::platform::stop::reset();
    let apps: Vec<String> = suite.tasks.iter().flat_map(|t| [t.app.as_deref(), t.launch.as_deref()]).flatten().map(str::to_lowercase).collect();
    let mut launched = Vec::new();
    let (mut closed, mut left) = (0, 0);
    for (title, w) in backend.top_level_windows().unwrap_or_default() {
        if before.contains(&backend.window_key(&w)) {
            continue;
        }
        let Ok(pid) = w.get_process_id() else { continue };
        let ours = backend.started_since(pid, started);
        let app = backend.process_name(&w);
        if !ours && (app.is_empty() || !apps.iter().any(|a| app.contains(a.as_str()) || a.contains(app.as_str()))) {
            continue;
        }
        match backend.close_window(&w) {
            Ok(()) => closed += 1,
            Err(e) => {
                left += 1;
                eprintln!("cleanup: couldn't close \"{title}\": {e:#}");
            }
        }
        if ours && !launched.contains(&pid) {
            launched.push(pid);
        }
    }
    // Let the windows go (and apps like Calculator quit with their last one).
    std::thread::sleep(Duration::from_millis(500));
    let mut quit = 0;
    for pid in launched {
        match backend.quit_app(pid) {
            Ok(()) => quit += 1,
            Err(e) => eprintln!("cleanup: left app {pid} running: {e:#}"),
        }
    }
    if closed + left + quit > 0 {
        eprintln!("cleanup: closed {closed} test window(s), quit {quit} app(s) the eval launched{}", if left > 0 { format!(", {left} left open") } else { String::new() });
    }
}

/// After the check: back in the task's app, run its cleanup lines.
fn cleanup(backend: &Backend, task: &Task) {
    let Some(app) = task.app.as_deref().filter(|_| !task.cleanup.is_empty()) else { return };
    crate::platform::stop::reset();
    let Ok(window) = backend.find_window(app) else { return };
    if backend.activate(&window).is_err() {
        return;
    }
    std::thread::sleep(Duration::from_millis(200));
    if let Err(e) = run_lines(backend, window, &task.cleanup, "") {
        log!("   cleanup: {e:#}");
    }
    // Closing a tab with typed text asks first (Safari): the text is the test's.
    std::thread::sleep(Duration::from_millis(300));
    if let Ok(w) = backend.find_window(app)
        && backend.confirm_close(&w)
    {
        std::thread::sleep(Duration::from_millis(300));
    }
}

/// Find or launch the task's window, bring it forward, run the setup lines.
fn prepare(backend: &Backend, task: &Task, evals_url: &str) -> Result<()> {
    // A stop from the previous task (its timeout, a stray Esc) belongs to it,
    // not to this task's setup.
    crate::platform::stop::reset();
    let Some(app) = &task.app else { return Ok(()) };
    let window = match backend.find_window(app) {
        Ok(w) => w,
        Err(_) => {
            let name = task.launch.as_deref().unwrap_or(app);
            let (_, w) = backend.open_app(name).with_context(|| format!("no window \"{app}\" and couldn't launch \"{name}\""))?;
            std::thread::sleep(Duration::from_millis(700));
            w
        }
    };
    backend.activate(&window).context("bringing the app to the front")?;
    std::thread::sleep(Duration::from_millis(250));
    run_lines(backend, window, &task.setup, evals_url)?;
    // Setup may have opened something (a new tab): let it build its UI.
    std::thread::sleep(Duration::from_millis(300));
    Ok(())
}

/// Run setup or cleanup action lines (no model) in `window`, following it to
/// a new foreground window of the same app.
fn run_lines(backend: &Backend, window: crate::platform::Window, lines: &[String], evals_url: &str) -> Result<()> {
    let mut window = window;
    for line in lines {
        let line = &line.replace("{evals_url}", evals_url);
        let action = match wingsuit_core::parse_line(line) {
            Some(Ok(a)) => a,
            _ => anyhow::bail!("setup line \"{line}\" is not an action"),
        };
        if let Ok(fg) = backend.foreground_window()
            && backend.same_process(&fg, &window)
        {
            window = fg;
        }
        let snap = backend.snapshot(&window).context("setup snapshot")?;
        let id = match action.target() {
            Some(t) => Some(snap.snapshot.resolve(t).map_err(|e| anyhow::anyhow!("setup \"{line}\": {e}"))?.id),
            None => None,
        };
        backend.execute(&snap, &action, id).with_context(|| format!("\"{line}\""))?;
        std::thread::sleep(Duration::from_millis(200));
    }
    Ok(())
}

/// Everything readable in the checked windows, normalized and joined: element
/// names, field values and window titles; the same without tabs (TabItems and
/// what's inside them); each text field's (name, text); and a rendering for
/// failure reports.
fn visible(backend: &Backend, task: &Task) -> (String, String, Vec<(String, String)>, String) {
    let mut windows = Vec::new();
    if let Some(title) = task.check_window.as_ref().or(task.app.as_ref())
        && let Ok(w) = backend.find_window(title)
    {
        windows.push(w);
    }
    if let Ok(fg) = backend.foreground_window() {
        windows.push(fg);
    }
    let mut texts = String::new();
    let mut untabbed = String::new();
    let mut fields = Vec::new();
    let mut screen = String::new();
    for w in &windows {
        let title = format!("{}\n", norm(&w.get_name().unwrap_or_default()));
        texts.push_str(&title);
        untabbed.push_str(&title);
        let Ok(snap) = backend.snapshot(w) else { continue };
        let mut nodes = Vec::new();
        collect(&snap.snapshot.root, false, &mut nodes);
        for (n, in_tab) in nodes {
            let mut line = format!("{}\n", norm(&n.name));
            if n.editable
                && !n.secret
                && let Some(v) = backend.element_value(&snap, n.id).or_else(|| (!n.value.is_empty()).then(|| n.value.clone()))
            {
                line.push_str(&format!("{}\n", norm(&v)));
                fields.push((n.name.clone(), v));
            }
            texts.push_str(&line);
            if !in_tab {
                untabbed.push_str(&line);
            }
        }
        if screen.is_empty() {
            screen = snap.snapshot.render(RenderOptions { field_text: wingsuit_core::FieldText::All, ..Default::default() });
        }
    }
    (texts, untabbed, fields, screen)
}

/// Every node, and whether it's a tab or inside one.
fn collect<'a>(n: &'a wingsuit_core::UiNode, in_tab: bool, out: &mut Vec<(&'a wingsuit_core::UiNode, bool)>) {
    let in_tab = in_tab || n.role == "TabItem";
    out.push((n, in_tab));
    n.children.iter().for_each(|c| collect(c, in_tab, out));
}

/// The task's recording through the speech pipeline in real time. Returns the
/// transcript and the moment speech ended.
fn transcribe(p: &mut Pipeline, task: &Task, audio_dir: &Path) -> Result<(String, Instant)> {
    let path = match &task.wav {
        Some(w) => PathBuf::from(w),
        None => {
            let path = audio_dir.join(format!("{}.wav", task.id));
            if !path.exists() {
                synthesize(&task.instruction, &path)?;
            }
            path
        }
    };
    let (samples, end) = audio::load_wav(&path)?;
    let mut text = String::new();
    let speech_end = audio::play_file(p, &samples, end, true, &mut |e| {
        if let VoiceEvent::Final { text: t, .. } = e {
            text = t;
        }
    });
    Ok((text, speech_end))
}

/// Speak `text` into a WAV with the OS's built-in voice.
fn synthesize(text: &str, path: &Path) -> Result<()> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let out = synth_command(text, path)?.output().context("starting speech synthesis")?;
    if !out.status.success() || !path.exists() {
        anyhow::bail!("speech synthesis failed: {}", String::from_utf8_lossy(&out.stderr).trim());
    }
    log!("   synthesized {}", path.display());
    Ok(())
}

/// Windows: System.Speech through PowerShell.
#[cfg(windows)]
fn synth_command(text: &str, path: &Path) -> Result<std::process::Command> {
    use std::os::windows::process::CommandExt;
    let ps = format!(
        "Add-Type -AssemblyName System.Speech; $s = New-Object System.Speech.Synthesis.SpeechSynthesizer; $s.SetOutputToWaveFile('{}'); $s.Speak('{}'); $s.Dispose()",
        path.display().to_string().replace('\'', "''"),
        text.replace('\'', "''")
    );
    let mut c = std::process::Command::new("powershell");
    c.args(["-NoProfile", "-NonInteractive", "-Command", &ps]).creation_flags(wingsuit_windows::apps::CREATE_NO_WINDOW);
    Ok(c)
}

/// macOS: `say`, straight to 16 kHz WAV.
#[cfg(target_os = "macos")]
fn synth_command(text: &str, path: &Path) -> Result<std::process::Command> {
    let mut c = std::process::Command::new("say");
    c.args(["--file-format=WAVE", "--data-format=LEI16@16000", "-o"]).arg(path).arg(text);
    Ok(c)
}

fn git_commit() -> Option<String> {
    let rev = std::process::Command::new("git").args(["rev-parse", "--short", "HEAD"]).output().ok().filter(|o| o.status.success())?;
    let mut s = String::from_utf8_lossy(&rev.stdout).trim().to_string();
    if std::process::Command::new("git").args(["status", "--porcelain", "--untracked-files=no"]).output().is_ok_and(|o| !o.stdout.is_empty()) {
        s.push_str("+dirty");
    }
    Some(s)
}