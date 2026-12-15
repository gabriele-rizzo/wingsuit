//! Event-driven runtime for `wingsuit live` and `wingsuit ask`.
//!
//! Independent workers talk through channels:
//!
//! ```text
//! voice worker (thread) --SpeechStart/Partial/Final--+
//! UI events (COM threads) --changes-----------------+
//!                                                    v
//!                     agent loop (async) --turns--> fast brain  (Haiku session, text)
//!                          |   ^          --turns--> smart brain (Sonnet session, vision)
//!                          |   +------ text chunks ------+
//!                          v
//!                 executor + agent cursor
//! ```
//!
//! A command goes: reflex layer (no model) -> fast brain (accessibility tree,
//! one or two steps) -> smart brain when needed: the fast brain says
//! `escalate` (the tree can't show what's needed, or the app must be
//! explored) or the task isn't done after two fast steps. The smart brain gets
//! screenshots, uses pixel actions, and works in an act -> look -> adjust loop.

use std::collections::{HashSet, VecDeque};
use std::path::PathBuf;
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use tokio::sync::{mpsc, oneshot};
use wingsuit_core::Snapshot;
use wingsuit_core::ui::{RenderOptions, label};
use wingsuit_core::{Action, ParseError, Rect, parse_line};
use wingsuit_providers::{ClaudeSession, TurnResult, Usage};
use wingsuit_voice::{Mode, VoiceEvent};
use wingsuit_windows::events::Watcher;
use wingsuit_windows::vision::{self, Frame};
use wingsuit_windows::{Backend, Outcome};

use crate::{AgentArgs, Target, prompt, voice, win};

enum Voice {
    SpeechStart,
    Partial(String),
    Final { text: String, speech_end: Instant },
    End,
}

enum Req {
    Turn { text: String, image: Option<Vec<u8>>, chunks: mpsc::UnboundedSender<String>, done: oneshot::Sender<Result<TurnResult>> },
    Rotate(oneshot::Sender<()>),
}

const SESSION_RULES: &str = "

This is an ongoing session: you will receive several messages over time.
- A message starting with CONTEXT ONLY gives you the current screen while the user is still speaking: reply with exactly: ok
- An Instruction message is something to do now. If it says the screen is unchanged, use the most recent snapshot.
- Element ids are stable for the whole session: an element keeps its #id across snapshots.
- \"Screen changes\" messages list only what changed since the previous screen (+ appeared, - disappeared); everything else is as before.
- Earlier instructions and what you did are in the conversation, so follow-ups like \"do it again\" or \"undo that\" refer to them.";

/// One brain: a session actor plus what it has seen.
struct Brain {
    name: &'static str,
    tx: mpsc::UnboundedSender<Req>,
    /// Last screen this brain has seen (for change lists).
    screen: Option<Snapshot>,
    context: u64,
    last_turn: Option<Instant>,
    /// Rotate past this many tokens of history.
    budget: u64,
}

impl Brain {
    async fn start(name: &'static str, model: String, system: String, effort: Option<String>, budget: u64) -> Result<Self> {
        let binary = std::env::var_os("WINGSUIT_CLAUDE_PATH").map(PathBuf::from);
        let mut session = ClaudeSession::start(binary, &model, system, effort).await?;
        let (tx, mut rx) = mpsc::unbounded_channel::<Req>();
        tokio::spawn(async move {
            while let Some(req) = rx.recv().await {
                match req {
                    Req::Turn { text, image, chunks, done } => {
                        let r = session.turn_with_image(&text, image.as_deref(), chunks).await;
                        let _ = done.send(r);
                    }
                    Req::Rotate(done) => {
                        let _ = session.rotate().await;
                        let _ = done.send(());
                    }
                }
            }
        });
        Ok(Self { name, tx, screen: None, context: 0, last_turn: None, budget })
    }

    fn send(&self, text: String, image: Option<Vec<u8>>) -> (mpsc::UnboundedReceiver<String>, oneshot::Receiver<Result<TurnResult>>) {
        let (chunks, rx) = mpsc::unbounded_channel();
        let (done, done_rx) = oneshot::channel();
        let _ = self.tx.send(Req::Turn { text, image, chunks, done });
        (rx, done_rx)
    }

    fn record(&mut self, u: &Usage) {
        self.context = u.total_input() + u.output;
        self.last_turn = Some(Instant::now());
    }

    /// Fresh session when the history is big (re-read every turn) or the
    /// 5-minute cache has expired anyway.
    async fn maybe_rotate(&mut self) {
        if self.last_turn.is_some_and(|t| self.context > self.budget || t.elapsed() > Duration::from_secs(270)) {
            let (d, w) = oneshot::channel();
            let _ = self.tx.send(Req::Rotate(d));
            let _ = w.await;
            eprintln!("({} brain: fresh session, history was {} tokens)", self.name, self.context);
            self.screen = None;
            self.context = 0;
            self.last_turn = None;
        }
    }

    /// Nothing (already seen), a change list, or the full snapshot.
    fn screen_message(&mut self, snap: &Snapshot, opts: &RenderOptions) -> Option<String> {
        let msg = match self.screen.as_ref().and_then(|prev| snap.diff_from(prev, opts)) {
            Some(d) if d.is_empty() => return None,
            Some(d) => format!("Screen changes since the last snapshot (+ appeared, - disappeared; other ids unchanged):\n{d}"),
            None => format!("Current snapshot:\n{}", snap.render(opts.clone())),
        };
        self.screen = Some(snap.clone());
        Some(msg)
    }
}

struct Engine<'a> {
    agent: &'a AgentArgs,
    target: &'a Target,
    backend: Backend,
    overlay: Option<wingsuit_windows::overlay::Overlay>,
    fast: Brain,
    smart: Brain,
    total: Usage,
}

impl<'a> Engine<'a> {
    async fn start(agent: &'a AgentArgs, target: &'a Target) -> Result<Engine<'a>> {
        let fast_model = agent.model.clone().unwrap_or_else(|| "haiku".into());
        let fast = Brain::start("fast", fast_model, format!("{}{SESSION_RULES}", prompt::SYSTEM), Some(agent.effort.clone()), 16_000).await?;
        let smart = Brain::start("smart", agent.smart_model.clone(), format!("{}{SESSION_RULES}", prompt::SMART), Some(agent.smart_effort.clone()), 60_000).await?;
        let backend = Backend::new()?;
        let overlay = if agent.no_overlay { None } else { wingsuit_windows::overlay::Overlay::start().ok() };
        Ok(Self { agent, target, backend, overlay, fast, smart, total: Usage::default() })
    }

    fn look(&self, rect: Rect) {
        if let (Some(o), false) = (&self.overlay, rect.is_empty()) {
            let (x, y) = rect.center();
            o.look_at(x, y);
        }
    }

    fn look_point(&self, p: (i32, i32)) {
        if let Some(o) = &self.overlay {
            o.look_at(p.0, p.1);
        }
    }

    /// Carry out one instruction. `voice` lets the user interrupt by talking.
    async fn command(&mut self, text: &str, t0: Instant, mut voice: Option<(&mut mpsc::UnboundedReceiver<Voice>, &mut VecDeque<Voice>)>) -> Result<()> {
        let ms = |t: Instant| t.saturating_duration_since(t0).as_millis();
        let window = win::pick_window(&self.backend, self.target)?;
        let mut snap = self.backend.snapshot(&window)?;
        let watcher = Watcher::start(&window).ok();

        // 1. Reflex layer.
        if !self.agent.no_reflex
            && let Some(plan) = wingsuit_core::reflex::plan(text, &snap.snapshot)
        {
            eprintln!("[end+{:>4} ms] reflex: {} (no model)", ms(Instant::now()), plan.summary);
            for a in &plan.actions {
                let id = a.target().and_then(|t| snap.snapshot.resolve(t).ok()).map(|r| r.id);
                if let Some(n) = id.and_then(|i| snap.snapshot.find(i)) {
                    self.look(n.rect);
                }
                if !self.agent.dry_run
                    && let Err(e) = self.backend.execute(&snap, a, id)
                {
                    eprintln!("[end+{:>4} ms]   x {e:#}", ms(Instant::now()));
                }
            }
            eprintln!("[end+{:>4} ms] done (0 tokens)", ms(Instant::now()));
            return Ok(());
        }

        // 2. Fast brain, then the smart one if needed.
        let mut smart = false;
        let mut expanded: HashSet<usize> = HashSet::new();
        let mut want_look = false;
        let mut history: Vec<String> = Vec::new();
        let mut first_action: Option<Instant> = None;
        let mut finished = false;
        let mut fast_steps = 0usize;
        let max_steps = self.agent.max_steps.max(1);
        let max_smart = self.agent.max_smart_steps;
        let mut smart_steps = 0usize;
        let mut step_log: Vec<String> = Vec::new();

        loop {
            // Escalation rules.
            if !smart && fast_steps >= 2.min(max_steps) {
                eprintln!("[end+{:>4} ms]   not done after {fast_steps} quick steps: switching to the smart brain", ms(Instant::now()));
                smart = true;
            }
            if smart && smart_steps >= max_smart {
                eprintln!("[end+{:>4} ms]   stopped after {smart_steps} smart steps", ms(Instant::now()));
                break;
            }
            let brain_name = if smart { "smart" } else { "fast" };
            let opts = RenderOptions { expanded: expanded.clone(), ..Default::default() };

            // Compose the message.
            let first_for_brain = if smart { smart_steps == 0 } else { fast_steps == 0 };
            let mut frame: Option<Frame> = None;
            let message = {
                let brain = if smart { &mut self.smart } else { &mut self.fast };
                if first_for_brain {
                    brain.maybe_rotate().await;
                }
                let screen = if expanded.is_empty() {
                    brain.screen_message(&snap.snapshot, &opts).unwrap_or_else(|| "(The screen is unchanged since the last snapshot.)".into())
                } else {
                    brain.screen = Some(snap.snapshot.clone());
                    format!("Current snapshot:\n{}", snap.snapshot.render(opts.clone()))
                };
                let mut m = String::new();
                if first_for_brain {
                    m.push_str(&format!("Instruction: {text}\n"));
                    if smart && !history.is_empty() {
                        m.push_str(&format!("A quicker assistant already tried (without seeing the screen):\n{}\n", history.join("\n")));
                    }
                } else {
                    m.push_str(&format!("Result of your last actions:\n{}\n", if step_log.is_empty() { "(no actions)".into() } else { step_log.join("\n") }));
                }
                m.push_str(&screen);
                if smart || want_look {
                    match vision::capture(snap.snapshot.root.rect) {
                        Ok(f) => {
                            m.push_str(&format!("\nScreenshot attached: {}x{} px of the window. Pixel actions use these coordinates.", f.width, f.height));
                            frame = Some(f);
                        }
                        Err(e) => m.push_str(&format!("\n(No screenshot: {e:#})")),
                    }
                }
                if !first_for_brain {
                    m.push_str("\nContinue the instruction, or reply done if it is complete.");
                }
                m
            };
            want_look = false;
            step_log.clear();

            let (mut rx, done_rx) = {
                let brain = if smart { &self.smart } else { &self.fast };
                brain.send(message, frame.as_ref().map(|f| f.png.clone()))
            };
            if smart {
                smart_steps += 1;
            } else {
                fast_steps += 1;
            }

            // Stream actions; the user can interrupt by talking.
            let mut pending = String::new();
            let mut expectation: Option<String> = None;
            let mut last_action: Option<Instant> = None;
            let mut done = false;
            let mut escalate = false;
            let mut first_token = true;
            let mut interrupted = false;
            loop {
                let chunk = match voice.as_mut() {
                    Some((vrx, stash)) => tokio::select! {
                        c = rx.recv() => c,
                        Some(v) = vrx.recv() => {
                            if matches!(v, Voice::SpeechStart) {
                                eprintln!("[end+{:>4} ms]   you started talking: interrupting", ms(Instant::now()));
                                interrupted = true;
                                // The session actor finishes the turn as interrupted.
                            }
                            stash.push_back(v);
                            continue;
                        }
                    },
                    None => rx.recv().await,
                };
                let Some(chunk) = chunk else { break };
                if first_token {
                    first_token = false;
                    eprintln!("[end+{:>4} ms]   {brain_name}: first token", ms(Instant::now()));
                }
                pending.push_str(&chunk);
                while let Some(pos) = pending.find('\n') {
                    let line: String = pending.drain(..=pos).collect();
                    self.handle_line(line.trim(), &snap, frame.as_ref(), t0, &mut StepState {
                        step_log: &mut step_log,
                        expectation: &mut expectation,
                        last_action: &mut last_action,
                        first_action: &mut first_action,
                        done: &mut done,
                        escalate: &mut escalate,
                        want_look: &mut want_look,
                        expanded: &mut expanded,
                    });
                }
            }
            if !pending.trim().is_empty() {
                let line = pending.trim().to_string();
                self.handle_line(&line, &snap, frame.as_ref(), t0, &mut StepState {
                    step_log: &mut step_log,
                    expectation: &mut expectation,
                    last_action: &mut last_action,
                    first_action: &mut first_action,
                    done: &mut done,
                    escalate: &mut escalate,
                    want_look: &mut want_look,
                    expanded: &mut expanded,
                });
            }
            let result = match done_rx.await.context("session stopped")? {
                Ok(r) => r,
                Err(e) => {
                    eprintln!("[end+{:>4} ms]   model error: {e:#}", ms(Instant::now()));
                    break;
                }
            };
            eprintln!("[end+{:>4} ms]   {brain_name} usage: {}", ms(Instant::now()), result.usage);
            self.total.add(&result.usage);
            if smart {
                self.smart.record(&result.usage);
            } else {
                self.fast.record(&result.usage);
            }
            history.extend(step_log.iter().cloned());
            if interrupted || result.interrupted {
                eprintln!("[end+{:>4} ms]   interrupted", ms(Instant::now()));
                break;
            }
            if done {
                finished = true;
                break;
            }
            if escalate && !smart {
                eprintln!("[end+{:>4} ms]   fast brain escalated: the smart brain (with vision) takes over", ms(Instant::now()));
                smart = true;
            }
            if let (Some(exp), false) = (expectation, self.agent.dry_run) {
                let since = last_action.unwrap_or_else(Instant::now);
                if let Some(how) = win::verify(&exp, &snap.snapshot, watcher.as_ref(), &self.backend, &window, since) {
                    eprintln!("[end+{:>4} ms]   verified \"{exp}\" {how}", ms(Instant::now()));
                    finished = true;
                    break;
                }
                step_log.push(format!("expected \"{exp}\" but it did not appear"));
            }
            if self.agent.dry_run {
                break;
            }
            // Let the UI settle after pixel actions (animations, page loads).
            if smart {
                tokio::time::sleep(Duration::from_millis(250)).await;
            }
            let target_window = self.backend.foreground_window().ok().filter(|fg| self.backend.same_process(fg, &window)).unwrap_or_else(|| window.clone());
            snap = match self.backend.snapshot(&target_window) {
                Ok(s) => s,
                Err(_) => {
                    eprintln!("[end+{:>4} ms]   the window closed: done", ms(Instant::now()));
                    finished = true;
                    break;
                }
            };
        }
        if let Some(o) = &self.overlay {
            o.idle();
        }
        eprintln!(
            "--- first action {} ms, {}, {} fast + {} smart steps | total so far: {}",
            first_action.map(ms).map(|v| v.to_string()).unwrap_or("-".into()),
            if finished { "finished" } else { "not finished" },
            fast_steps,
            smart_steps,
            self.total
        );
        if let Some(p) = &self.total.plan {
            eprintln!("    {p}");
        }
        Ok(())
    }

    fn handle_line(&self, line: &str, snap: &wingsuit_windows::WindowSnapshot, frame: Option<&Frame>, t0: Instant, st: &mut StepState<'_>) {
        let ms = |t: Instant| t.saturating_duration_since(t0).as_millis();
        let Some(parsed) = parse_line(line) else { return };
        let action = match parsed {
            Ok(a) => a,
            Err(ParseError::Prose) => return,
            Err(e) => {
                st.step_log.push(format!("{line} -> invalid ({e})"));
                return;
            }
        };
        let at = Instant::now();
        let id = match action.target() {
            Some(t) => match snap.snapshot.resolve(t) {
                Ok(r) => Some(r.id),
                Err(e) => {
                    eprintln!("[end+{:>4} ms]   x {line} ({e})", ms(at));
                    st.step_log.push(format!("{line} -> FAILED: {e}"));
                    return;
                }
            },
            None => None,
        };
        let shown = id.and_then(|i| snap.snapshot.find(i)).map(|n| format!("{line} -> {}", label(n))).unwrap_or_else(|| line.to_string());
        // Move the agent cursor to what's being acted on.
        if let Some(n) = id.and_then(|i| snap.snapshot.find(i)) {
            self.look(n.rect);
        } else if let (Some(f), Some((x, y))) = (frame, pixel_of(&action)) {
            self.look_point(f.to_screen(x, y));
        }
        let result = if self.agent.dry_run {
            Ok(match &action {
                Action::Done(t) => Outcome::Done(t.clone()),
                Action::Expect(t) => Outcome::Expect(t.clone()),
                Action::Say(t) => Outcome::Say(t.clone()),
                Action::Escalate => Outcome::Escalate,
                Action::Look => Outcome::Look,
                _ => Outcome::Ok,
            })
        } else {
            self.backend.execute_with(snap, &action, id, frame)
        };
        match result {
            Ok(Outcome::Ok) => {
                st.first_action.get_or_insert(at);
                *st.last_action = Some(Instant::now());
                eprintln!("[end+{:>4} ms]   > {shown}", ms(at));
                st.step_log.push(format!("{shown} -> ok"));
            }
            Ok(Outcome::Expect(t)) => *st.expectation = Some(t),
            Ok(Outcome::Expand(i)) => {
                st.expanded.insert(i);
            }
            Ok(Outcome::Look) => *st.want_look = true,
            Ok(Outcome::Escalate) => *st.escalate = true,
            Ok(Outcome::Say(t)) => println!("wingsuit: {t}"),
            Ok(Outcome::Done(t)) => {
                *st.done = true;
                eprintln!("[end+{:>4} ms]   done {t}", ms(at));
            }
            Err(e) => {
                eprintln!("[end+{:>4} ms]   x {shown} ({e:#})", ms(at));
                st.step_log.push(format!("{shown} -> FAILED: {e:#}"));
            }
        }
    }
}

struct StepState<'s> {
    step_log: &'s mut Vec<String>,
    expectation: &'s mut Option<String>,
    last_action: &'s mut Option<Instant>,
    first_action: &'s mut Option<Instant>,
    done: &'s mut bool,
    escalate: &'s mut bool,
    want_look: &'s mut bool,
    expanded: &'s mut HashSet<usize>,
}

fn pixel_of(a: &Action) -> Option<(f32, f32)> {
    match *a {
        Action::ClickAt(x, y) | Action::DoubleClickAt(x, y) | Action::RightClickAt(x, y) | Action::Hover(x, y) | Action::Scroll(x, y, _) => Some((x, y)),
        Action::Drag(x, y, _, _) => Some((x, y)),
        _ => None,
    }
}

/// `wingsuit ask`: one typed instruction through the same engine.
pub async fn ask(text: &str, target: &Target, agent: &AgentArgs) -> Result<()> {
    let mut engine = Engine::start(agent, target).await?;
    let t0 = Instant::now();
    engine.command(text, t0, None).await?;
    if let Some(o) = engine.overlay.take() {
        o.idle();
        std::thread::sleep(Duration::from_millis(500));
    }
    Ok(())
}

/// `wingsuit live`: continuous voice control.
pub async fn live(files: Vec<PathBuf>, prime: bool, target: &Target, agent: &AgentArgs) -> Result<()> {
    let mut engine = Engine::start(agent, target).await?;

    // Voice worker.
    let (voice_tx, mut voice_rx) = mpsc::unbounded_channel::<Voice>();
    let (next_tx, next_rx) = std::sync::mpsc::channel::<()>();
    let mut pipeline = voice::pipeline(Mode::PushToTalk, 400, 300)?;
    std::thread::Builder::new().name("wingsuit-voice".into()).spawn(move || {
        let send = |v: Voice| {
            let _ = voice_tx.send(v);
        };
        let forward = |e: VoiceEvent, send: &dyn Fn(Voice)| match e {
            VoiceEvent::SpeechStart { .. } => send(Voice::SpeechStart),
            VoiceEvent::Partial { text, .. } => send(Voice::Partial(text)),
            VoiceEvent::Final { .. } => {}
        };
        if !files.is_empty() {
            for path in files {
                if next_rx.recv().is_err() {
                    return;
                }
                let Ok((samples, end)) = voice::load_wav(&path) else { continue };
                let mut fin = String::new();
                let speech_end = voice::play_file(&mut pipeline, &samples, end, true, &mut |e| {
                    if let VoiceEvent::Final { text, .. } = &e {
                        fin = text.clone();
                    }
                    forward(e, &send);
                });
                send(Voice::Final { text: fin, speech_end });
            }
            let _ = next_rx.recv();
            send(Voice::End);
            return;
        }
        let Ok(mic) = wingsuit_voice::mic::start() else {
            eprintln!("no microphone");
            send(Voice::End);
            return;
        };
        eprintln!("mic: {}. Hold Right Ctrl and talk; release to send. Ctrl+C to quit.", mic.device);
        let mut held = false;
        loop {
            let Ok(chunk) = mic.rx.recv_timeout(Duration::from_millis(30)) else { continue };
            if wingsuit_windows::push_to_talk_down() {
                held = true;
                for e in pipeline.push(&chunk) {
                    forward(e, &send);
                }
            } else if held {
                held = false;
                let speech_end = Instant::now();
                let text = match pipeline.end_turn() {
                    Some(VoiceEvent::Final { text, .. }) => text,
                    _ => String::new(),
                };
                send(Voice::Final { text, speech_end });
            }
        }
    })?;
    let _ = next_tx.send(());

    let mut stash: VecDeque<Voice> = VecDeque::new();
    let mut prime_due = false;
    let mut prime_pending: Option<oneshot::Receiver<Result<TurnResult>>> = None;
    let mut speech_snap: Option<Snapshot> = None;

    loop {
        let v = match stash.pop_front() {
            Some(v) => v,
            None => match voice_rx.recv().await {
                Some(v) => v,
                None => break,
            },
        };
        match v {
            Voice::End => break,
            Voice::SpeechStart => {
                // Read the screen now (cheap) for previews and priming.
                speech_snap = win::pick_window(&engine.backend, target).ok().and_then(|w| engine.backend.snapshot(&w).ok()).map(|s| {
                    if let Some(r) = win::focused_rect(&s.snapshot.root) {
                        engine.look(r);
                    }
                    s.snapshot
                });
                prime_due = prime;
                prime_pending = None;
            }
            Voice::Partial(text) => {
                let Some(snap) = &speech_snap else { continue };
                let plan = if agent.no_reflex { None } else { wingsuit_core::reflex::plan(&text, snap) };
                if let Some(p) = &plan
                    && let Some(t) = p.actions.first().and_then(|a| a.target())
                    && let Ok(r) = snap.resolve(t)
                    && let Some(n) = snap.find(r.id)
                {
                    engine.look(n.rect);
                }
                // Prime the fast brain with the screen while the user talks.
                if prime_due && plan.is_none() {
                    prime_due = false;
                    engine.fast.maybe_rotate().await;
                    if let Some(screen) = engine.fast.screen_message(snap, &RenderOptions::default()) {
                        let (_rx, done) = engine.fast.send(format!("CONTEXT ONLY (the user is still speaking, don't act).\n{screen}"), None);
                        prime_pending = Some(done);
                    }
                }
            }
            Voice::Final { text, speech_end } => {
                eprintln!("\n[end+{:>4} ms] heard: \"{text}\"", speech_end.elapsed().as_millis());
                if let Some(rx) = prime_pending.take()
                    && let Ok(Ok(r)) = rx.await
                {
                    engine.total.add(&r.usage);
                    engine.fast.record(&r.usage);
                }
                if !text.trim().is_empty()
                    && let Err(e) = engine.command(&text, speech_end, Some((&mut voice_rx, &mut stash))).await
                {
                    eprintln!("(command failed: {e:#})");
                }
                let _ = next_tx.send(());
            }
        }
    }
    if let Some(o) = engine.overlay.take() {
        o.idle();
        std::thread::sleep(Duration::from_millis(500));
    }
    Ok(())
}
