//! Event-driven runtime for `wingsuit live`.
//!
//! Independent workers talk through channels:
//!
//! ```text
//! voice worker (thread) --SpeechStart/Partial/Final--+
//! UI events (COM threads) --changes-----------------+
//!                                                    v
//!                         agent loop (async) --turns--> session actor (one Claude process)
//!                              |   ^                          |
//!                              |   +------ text chunks -------+
//!                              v
//!                     executor + agent cursor
//! ```
//!
//! - Speech starts: read the screen and prime the session with it while the
//!   user is still talking.
//! - Partial transcript: if the reflex layer can plan it, move the agent
//!   cursor to the predicted target (preview only, nothing is executed).
//! - Final transcript: reflex layer, else send just the sentence to the primed
//!   session (or a fresh snapshot if the screen changed meanwhile).
//! - Speaking again during a task interrupts the running turn.
//! - The session remembers, so follow-ups work; it rotates past a token budget.

use std::path::PathBuf;
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use tokio::sync::{mpsc, oneshot};
use wingsuit_core::ui::{RenderOptions, label};
use wingsuit_core::{Action, ParseError, parse_line};
use wingsuit_providers::{ClaudeSession, TurnResult, Usage};
use wingsuit_voice::{Mode, VoiceEvent};
use wingsuit_windows::events::Watcher;
use wingsuit_windows::{Backend, Outcome, WindowSnapshot};

use crate::{AgentArgs, Target, prompt, voice, win};

/// What the voice worker reports.
enum Voice {
    SpeechStart,
    Partial(String),
    Final { text: String, speech_end: Instant },
    End,
}

/// A request to the session actor.
struct TurnRequest {
    text: String,
    chunks: mpsc::UnboundedSender<String>,
    done: oneshot::Sender<Result<TurnResult>>,
}

const SESSION_RULES: &str = "

This is an ongoing session: you will receive several messages over time.
- A message starting with CONTEXT ONLY gives you the current screen while the user is still speaking: reply with exactly: ok
- An Instruction message is something to do now. If it says the screen is unchanged, use the most recent snapshot.
- Element ids are only valid for the most recent snapshot.
- Earlier instructions and what you did are in the conversation, so follow-ups like \"do it again\" or \"undo that\" refer to them.";

pub async fn live(files: Vec<PathBuf>, prime: bool, target: &Target, agent: &AgentArgs) -> Result<()> {
    // --- session actor -------------------------------------------------------
    let system = format!("{}{SESSION_RULES}", prompt::SYSTEM);
    let model = agent.model.clone().unwrap_or_else(|| "haiku".into());
    let binary = std::env::var_os("WINGSUIT_CLAUDE_PATH").map(PathBuf::from);
    let mut session = ClaudeSession::start(binary, &model, system, Some(agent.effort.clone())).await?;
    let interrupter = session.interrupter();
    let (turn_tx, mut turn_rx) = mpsc::unbounded_channel::<TurnRequest>();
    tokio::spawn(async move {
        while let Some(req) = turn_rx.recv().await {
            if session.needs_rotation() {
                eprintln!("(session past {} tokens: starting a fresh one)", session.budget);
                let _ = session.rotate().await;
            }
            let r = session.turn(&req.text, req.chunks).await;
            let _ = req.done.send(r);
        }
    });

    // --- voice worker --------------------------------------------------------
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
                // Wait until the agent is ready for the next command.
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

    // --- agent loop ----------------------------------------------------------
    let backend = Backend::new()?;
    let overlay = if agent.no_overlay { None } else { wingsuit_windows::overlay::Overlay::start().ok() };
    let look = |rect: wingsuit_core::Rect| {
        if let (Some(o), false) = (&overlay, rect.is_empty()) {
            let (x, y) = rect.center();
            o.look_at(x, y);
        }
    };
    let _ = next_tx.send(()); // ready for the first file

    // State for the command being spoken.
    let mut primed: Option<(WindowSnapshot, uiautomation::UIElement, Watcher)> = None;
    let mut prime_pending: Option<oneshot::Receiver<Result<TurnResult>>> = None;
    let mut session_total = Usage::default();
    // Voice events that arrived while a task was running (handled afterwards).
    let mut stash: std::collections::VecDeque<Voice> = std::collections::VecDeque::new();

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
                // Read the screen now and prime the session while the user talks.
                let window = win::pick_window(&backend, target)?;
                let snap = backend.snapshot(&window)?;
                if let Some(rect) = win::focused_rect(&snap.snapshot.root) {
                    look(rect);
                }
                let watcher = Watcher::start(&window).context("watching UI events")?;
                if prime {
                    let tree = snap.snapshot.render(RenderOptions::default());
                    let (tx, _rx) = mpsc::unbounded_channel();
                    let (done_tx, done_rx) = oneshot::channel();
                    let text = format!("CONTEXT ONLY (the user is still speaking, don't act). Current snapshot:\n{tree}");
                    let _ = turn_tx.send(TurnRequest { text, chunks: tx, done: done_tx });
                    prime_pending = Some(done_rx);
                }
                primed = Some((snap, window, watcher));
            }
            Voice::Partial(text) => {
                // Preview: show where a simple command is going before it's final.
                if let Some((snap, _, _)) = &primed
                    && let Some(plan) = wingsuit_core::reflex::plan(&text, &snap.snapshot)
                    && let Some(t) = plan.actions.first().and_then(|a| a.target())
                    && let Ok(r) = snap.snapshot.resolve(t)
                    && let Some(n) = snap.snapshot.find(r.id)
                {
                    look(n.rect);
                }
            }
            Voice::Final { text, speech_end } => {
                let t0 = speech_end;
                let ms = |t: Instant| t.saturating_duration_since(t0).as_millis();
                eprintln!("\n[end+{:>4} ms] heard: \"{text}\"", ms(Instant::now()));
                let Some((primed_snap, window, watcher)) = primed.take() else { continue };
                if text.trim().is_empty() {
                    let _ = next_tx.send(());
                    continue;
                }
                // Changes since we primed? Then the primed snapshot is stale.
                let mut changed = 0usize;
                while watcher.rx.try_recv().is_ok() {
                    changed += 1;
                }
                let fresh = backend.snapshot(&window)?;

                // 1. Reflex layer: no model.
                if !agent.no_reflex
                    && let Some(plan) = wingsuit_core::reflex::plan(&text, &fresh.snapshot)
                {
                    eprintln!("[end+{:>4} ms] reflex: {} (no model)", ms(Instant::now()), plan.summary);
                    for a in &plan.actions {
                        let id = a.target().and_then(|t| fresh.snapshot.resolve(t).ok()).map(|r| r.id);
                        if let Some(n) = id.and_then(|i| fresh.snapshot.find(i)) {
                            look(n.rect);
                        }
                        if !agent.dry_run {
                            backend.execute(&fresh, a, id)?;
                        }
                    }
                    eprintln!("[end+{:>4} ms] done (0 tokens)", ms(Instant::now()));
                    let _ = next_tx.send(());
                    continue;
                }

                // 2. Model: send only the sentence if the primed screen is still current.
                if let Some(rx) = prime_pending.take() {
                    match rx.await {
                        Ok(Ok(r)) => {
                            eprintln!("[end+{:>4} ms] (primed: {})", ms(Instant::now()), r.usage);
                            session_total.add(&r.usage);
                        }
                        _ => eprintln!("(priming failed)"),
                    }
                }
                let use_primed = prime && changed == 0;
                let (snap, mut message) = if use_primed {
                    (primed_snap, format!("Instruction: {text}\n(The screen is unchanged since the last snapshot.)"))
                } else {
                    let tree = fresh.snapshot.render(RenderOptions::default());
                    (fresh, format!("Instruction: {text}\nCurrent snapshot:\n{tree}"))
                };
                let mut first_token: Option<Instant> = None;
                let mut first_action: Option<Instant> = None;
                let mut finished = false;
                let mut snap = snap;
                for step in 1..=agent.max_steps {
                    let (tx, mut rx) = mpsc::unbounded_channel::<String>();
                    let (done_tx, done_rx) = oneshot::channel();
                    let _ = turn_tx.send(TurnRequest { text: message.clone(), chunks: tx, done: done_tx });
                    let mut pending = String::new();
                    let mut expectation: Option<String> = None;
                    let mut last_action: Option<Instant> = None;
                    let mut log: Vec<String> = Vec::new();
                    let mut done = false;
                    let mut handle = |line: &str, done: &mut bool| {
                        let Some(parsed) = parse_line(line) else { return };
                        let action = match parsed {
                            Ok(a) => a,
                            Err(ParseError::Prose) => return,
                            Err(e) => {
                                log.push(format!("{line} -> invalid ({e})"));
                                return;
                            }
                        };
                        let at = Instant::now();
                        let id = match action.target() {
                            Some(t) => match snap.snapshot.resolve(t) {
                                Ok(r) => Some(r.id),
                                Err(e) => {
                                    eprintln!("[end+{:>4} ms]   x {line} ({e})", ms(at));
                                    log.push(format!("{line} -> FAILED: {e}"));
                                    return;
                                }
                            },
                            None => None,
                        };
                        let shown = id.and_then(|i| snap.snapshot.find(i)).map(|n| format!("{line} -> {}", label(n))).unwrap_or_else(|| line.to_string());
                        if let Some(n) = id.and_then(|i| snap.snapshot.find(i)) {
                            look(n.rect);
                        }
                        let result = if agent.dry_run {
                            Ok(match &action {
                                Action::Done(t) => Outcome::Done(t.clone()),
                                Action::Expect(t) => Outcome::Expect(t.clone()),
                                Action::Say(t) => Outcome::Say(t.clone()),
                                _ => Outcome::Ok,
                            })
                        } else {
                            backend.execute(&snap, &action, id)
                        };
                        match result {
                            Ok(Outcome::Ok) => {
                                first_action.get_or_insert(at);
                                last_action = Some(Instant::now());
                                eprintln!("[end+{:>4} ms]   > {shown}", ms(at));
                                log.push(format!("{shown} -> ok"));
                            }
                            Ok(Outcome::Expect(t)) => expectation = Some(t),
                            Ok(Outcome::Say(t)) => println!("wingsuit: {t}"),
                            Ok(Outcome::Done(t)) => {
                                *done = true;
                                eprintln!("[end+{:>4} ms]   done {t}", ms(at));
                            }
                            Err(e) => {
                                eprintln!("[end+{:>4} ms]   x {shown} ({e:#})", ms(at));
                                log.push(format!("{shown} -> FAILED: {e:#}"));
                            }
                        }
                    };
                    // Listen to the model and the user at the same time: speaking
                    // again interrupts this turn.
                    loop {
                        tokio::select! {
                            chunk = rx.recv() => {
                                let Some(chunk) = chunk else { break };
                                if first_token.is_none() {
                                    first_token = Some(Instant::now());
                                    eprintln!("[end+{:>4} ms]   first token", ms(Instant::now()));
                                }
                                pending.push_str(&chunk);
                                while let Some(pos) = pending.find('\n') {
                                    let line: String = pending.drain(..=pos).collect();
                                    handle(line.trim(), &mut done);
                                }
                            }
                            Some(v) = voice_rx.recv() => {
                                if matches!(v, Voice::SpeechStart) {
                                    eprintln!("[end+{:>4} ms]   you started talking: interrupting", ms(Instant::now()));
                                    interrupter.interrupt().await;
                                }
                                stash.push_back(v);
                            }
                        }
                    }
                    if !pending.trim().is_empty() {
                        handle(pending.trim(), &mut done);
                    }
                    let result = done_rx.await.context("session actor stopped")??;
                    eprintln!("[end+{:>4} ms]   usage: {}", ms(Instant::now()), result.usage);
                    session_total.add(&result.usage);
                    if result.interrupted || stash.iter().any(|v| matches!(v, Voice::SpeechStart)) {
                        eprintln!("[end+{:>4} ms]   interrupted", ms(Instant::now()));
                        break;
                    }
                    if done {
                        finished = true;
                        break;
                    }
                    if let Some(exp) = expectation
                        && !agent.dry_run
                    {
                        let since = last_action.unwrap_or_else(Instant::now);
                        if let Some(how) = win::verify(&exp, &snap.snapshot, Some(&watcher), &backend, &window, since) {
                            eprintln!("[end+{:>4} ms]   verified \"{exp}\" {how}", ms(Instant::now()));
                            finished = true;
                            break;
                        }
                        log.push(format!("expected \"{exp}\" but it did not appear"));
                    }
                    if agent.dry_run {
                        break;
                    }
                    // Follow-up step with a fresh view.
                    let target_window = backend.foreground_window().ok().filter(|fg| backend.same_process(fg, &window)).unwrap_or_else(|| window.clone());
                    snap = backend.snapshot(&target_window)?;
                    let tree = snap.snapshot.render(RenderOptions::default());
                    message = format!("Result of step {step}:\n{}\nCurrent snapshot:\n{tree}\nContinue the instruction, or reply done if it is complete.", log.join("\n"));
                }
                if let Some(o) = &overlay {
                    o.idle();
                }
                eprintln!(
                    "--- first token {} ms, first action {} ms, {} | session so far: {}",
                    first_token.map(ms).map(|v| v.to_string()).unwrap_or("-".into()),
                    first_action.map(ms).map(|v| v.to_string()).unwrap_or("-".into()),
                    if finished { "finished" } else { "not finished" },
                    session_total
                );
                if let Some(p) = &session_total.plan {
                    eprintln!("    {p}");
                }
                let _ = next_tx.send(());
            }
        }
    }
    if let Some(o) = overlay {
        o.idle();
        std::thread::sleep(Duration::from_millis(500));
        drop(o);
    }
    Ok(())
}
