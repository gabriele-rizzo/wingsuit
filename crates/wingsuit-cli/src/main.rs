//! `wingsuit` CLI: the latency spike.
//!
//! `wingsuit tree` prints the accessibility snapshot of a window.
//! `wingsuit do "<instruction>"` runs the agent loop and prints a timeline:
//! snapshot time, time to first token, time to first action, total.

// Only Windows has every command so far; elsewhere much of the CLI is unused.
#![cfg_attr(not(windows), allow(unused))]

use wingsuit_agent::prompt;

use std::time::Instant;

use anyhow::{Context, Result};
use clap::{Parser, Subcommand, ValueEnum};
use wingsuit_core::ui::RenderOptions;
use wingsuit_core::{Action, ParseError, parse_line};
use wingsuit_providers::{ChatRequest, ClaudeAgent, Provider, Usage};

#[derive(Parser)]
#[command(name = "wingsuit", version, about = "Voice-driven computer control (latency spike)")]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(clap::Args, Clone)]
pub(crate) struct Target {
    /// Target the top-level window whose title contains this text.
    #[arg(long, short)]
    window: Option<String>,
    /// Seconds to wait before using the foreground window (time to click on it).
    #[arg(long, default_value_t = 0)]
    delay: u64,
}

#[derive(Subcommand)]
enum Command {
    /// Print the accessibility tree the model would see.
    Tree {
        #[command(flatten)]
        target: Target,
    },
    /// Save the screenshot the vision brain would get (element tags and grid
    /// included). Reads the screen only: nothing is clicked or focused.
    Shot {
        #[command(flatten)]
        target: Target,
        /// PNG file to write.
        #[arg(long, default_value = "shot.png")]
        out: std::path::PathBuf,
        /// Save the close-up `zoom X Y` would send instead (screenshot pixels).
        #[arg(long, num_args = 2, value_names = ["X", "Y"])]
        zoom: Option<Vec<f32>>,
    },
    /// Show the agent cursor touring a window's controls (no model calls).
    Demo {
        #[command(flatten)]
        target: Target,
        /// Milliseconds between targets.
        #[arg(long, default_value_t = 450)]
        interval: u64,
    },
    /// Run one action line directly, no model (e.g. 'click "Seven"').
    Act {
        line: String,
        #[command(flatten)]
        target: Target,
    },
    /// Stream the window's live UI changes as text events.
    Watch {
        #[command(flatten)]
        target: Target,
        /// Seconds to watch.
        #[arg(long, default_value_t = 5)]
        seconds: u64,
        /// Action lines to run during the watch (one every 800 ms) to measure event latency.
        #[arg(long = "act")]
        acts: Vec<String>,
    },
    /// Show the activation glow: listening, then working, then off (no model calls).
    GlowDemo {
        /// Seconds per phase.
        #[arg(long, default_value_t = 2.5)]
        seconds: f32,
        /// Play the wake ripple once instead.
        #[arg(long)]
        ripple: bool,
    },
    /// Show the live caption with sample text in each of its states (no
    /// microphone, no model).
    CaptionDemo {
        /// Show only this state for 6 s: partial, heard, working, asking,
        /// confirm, stop-hint, done, failed, stopped.
        #[arg(long)]
        only: Option<String>,
    },
    /// Put the mouse cursor back if a crash left it hidden.
    RestoreCursor,
    /// Measure snapshot speed and size for every visible top-level window.
    Bench {
        /// Snapshots per window.
        #[arg(long, default_value_t = 5)]
        runs: usize,
    },
    /// Carry out an instruction in the target window.
    Do {
        instruction: String,
        #[command(flatten)]
        target: Target,
        #[command(flatten)]
        agent: AgentArgs,
    },
    /// Talk to your computer: hold the push-to-talk key (Right Ctrl; Right
    /// Option on macOS), speak, release. Runs continuously
    /// with a persistent session (follow-ups work) until Ctrl+C.
    Live {
        /// Use WAV files as the microphone (played in real time, one command
        /// each, in order) instead of the mic.
        #[arg(long = "file")]
        files: Vec<std::path::PathBuf>,
        /// Don't prime the session with the screen while you're speaking.
        #[arg(long)]
        no_prime: bool,
        /// Use one-off requests instead of the persistent session (the old path).
        #[arg(long)]
        oneshot: bool,
        /// Push-to-talk shortcut, e.g. "right option", "ctrl+space", "f13"
        /// (default: the saved one, see `wingsuit voice shortcut`).
        #[arg(long, value_name = "KEYS")]
        ptt_key: Option<String>,
        #[command(flatten)]
        target: Target,
        #[command(flatten)]
        agent: AgentArgs,
    },
    /// Type an instruction instead of speaking it (same engine as live:
    /// reflex -> fast brain -> smart brain with vision).
    Ask {
        instruction: String,
        #[command(flatten)]
        target: Target,
        #[command(flatten)]
        agent: AgentArgs,
    },
    /// Run the task suite (evals/tasks.toml) through the engine: pass/fail
    /// checked on screen, time to first action, steps, tokens and cost.
    /// Results go to evals/results/<time>.json.
    Eval {
        /// Task file (default: the built-in suite).
        #[arg(long)]
        tasks: Option<std::path::PathBuf>,
        /// Only tasks whose id contains one of these (comma-separated).
        #[arg(long, value_delimiter = ',')]
        only: Vec<String>,
        /// Only tasks with one of these tags (comma-separated: reflex, fast, smart, web…).
        #[arg(long, value_delimiter = ',')]
        tag: Vec<String>,
        /// Runs per task (medians are taken over them).
        #[arg(long, default_value_t = 1)]
        runs: usize,
        /// Speak each instruction through speech-to-text (recordings, or
        /// Windows' voice when missing): times start at the end of speech.
        #[arg(long)]
        voice: bool,
        /// App memory: off (comparable runs), fresh (empty, discarded after),
        /// user (your real memory; the eval adds to it).
        #[arg(long, value_enum, default_value_t = EvalMemory::Off)]
        memory: EvalMemory,
        /// One conversation across all tasks (default: fresh per task).
        #[arg(long)]
        keep_session: bool,
        /// Compare with an earlier results file.
        #[arg(long)]
        compare: Option<std::path::PathBuf>,
        /// Name for this run (added to the file name), e.g. "before-thinking-cap".
        #[arg(long)]
        label: Option<String>,
        /// Where results go.
        #[arg(long, default_value = "evals/results")]
        out: std::path::PathBuf,
        /// List the tasks and exit.
        #[arg(long)]
        list: bool,
        #[command(flatten)]
        agent: AgentArgs,
    },
    /// Speech-to-text only: show partial/final transcripts with timings.
    Listen {
        /// Use a WAV file as the microphone (played in real time).
        #[arg(long)]
        file: Option<std::path::PathBuf>,
        /// Push-to-talk (hold the push-to-talk key) instead of voice activity detection.
        #[arg(long)]
        ptt: bool,
        /// Push-to-talk shortcut, e.g. "right option", "ctrl+space", "f13"
        /// (default: the saved one, see `wingsuit voice shortcut`). Implies --ptt.
        #[arg(long, value_name = "KEYS")]
        ptt_key: Option<String>,
        /// Partial transcript interval in ms (0 = off).
        #[arg(long, default_value_t = 500)]
        partial_ms: u64,
        /// Silence that ends an utterance (VAD mode), ms.
        #[arg(long, default_value_t = 300)]
        silence_ms: u64,
        /// How long to listen to the mic, seconds.
        #[arg(long, default_value_t = 15)]
        seconds: u64,
        /// Speech language, e.g. "it-IT" or "it"; several, comma-separated
        /// ("en-US,it-IT"), listen in all of them at once (macOS). Windows
        /// detects it on its own; macOS defaults to the app's settings, then
        /// the system language.
        #[arg(long)]
        language: Option<String>,
    },
    /// Speech-to-text setup.
    Voice {
        #[command(subcommand)]
        command: VoiceCommand,
    },
}

#[derive(Subcommand)]
enum VoiceCommand {
    /// Get speech-to-text ready: downloads the models on Windows (~490 MB,
    /// once); on macOS asks for the speech recognition permission.
    Setup,
    /// List the languages speech-to-text understands.
    Languages,
    /// Show or save the push-to-talk shortcut (shared with the app).
    /// Default: Right Ctrl; Right Option on macOS.
    Shortcut {
        /// Keys joined with "+", e.g. "right option", "ctrl+space", "f13";
        /// "default" goes back to the default. Omit to show the current one.
        keys: Option<String>,
    },
}

#[derive(clap::Args, Clone)]
struct AgentArgs {
    #[arg(long, value_enum, default_value_t = ProviderKind::ClaudeAgent)]
    provider: ProviderKind,
    /// Model id. Defaults to haiku (claude-agent) / claude-haiku-5-5 (anthropic); required otherwise.
    #[arg(long)]
    model: Option<String>,
    /// Override the provider's base URL (OpenAI-compatible providers).
    #[arg(long)]
    base_url: Option<String>,
    /// Maximum observe -> act rounds.
    #[arg(long, default_value_t = 6)]
    max_steps: usize,
    /// Print actions without executing them.
    #[arg(long)]
    dry_run: bool,
    /// claude-agent: reasoning effort (low, medium, high, xhigh, max).
    #[arg(long, default_value = "low")]
    effort: String,
    /// claude-agent: turn prompt caching back on (off by default; measured ~30% cheaper off).
    #[arg(long)]
    cache: bool,
    /// Don't show the agent cursor (and don't hide yours).
    #[arg(long)]
    no_overlay: bool,
    /// Pause this many ms after moving the agent cursor, before acting, so you can follow it.
    #[arg(long, default_value_t = 0)]
    pace: u64,
    /// Always ask the model, even for simple commands the reflex layer could run.
    #[arg(long)]
    no_reflex: bool,
    /// Only use the reflex layer; never call the model (for testing).
    #[arg(long)]
    reflex_only: bool,
    /// Model for hard tasks that need vision and exploration (live/ask).
    #[arg(long, default_value = "sonnet")]
    smart_model: String,
    /// Reasoning effort for the smart model.
    #[arg(long, default_value = "low")]
    smart_effort: String,
    /// Model tried before the smart one on tasks that need screenshots
    /// ("off": straight to the smart model).
    #[arg(long, default_value = "haiku")]
    vision_model: String,
    /// Don't ask before risky clicks (delete, send, pay...). Careful.
    #[arg(long)]
    yes: bool,
    /// Don't use or update app memory.
    #[arg(long)]
    no_memory: bool,
    /// Maximum steps for the smart model on one instruction.
    #[arg(long, default_value_t = 25)]
    max_smart_steps: usize,
    /// Speech language, e.g. "it-IT" or "it"; several, comma-separated
    /// ("en-US,it-IT"), listen in all of them at once (macOS). Windows detects
    /// it on its own; macOS defaults to the app's settings, then the system
    /// language.
    #[arg(long)]
    language: Option<String>,
    /// Which text fields' contents the model sees: auto (the focused field,
    /// every field for text tasks like "replace…"), focused, or all. The model
    /// can ask to read more either way. Password fields are never sent.
    #[arg(long, value_enum, default_value_t = FieldTextArg::Auto)]
    field_text: FieldTextArg,
}

impl Target {
    fn agent(&self) -> wingsuit_agent::Target {
        wingsuit_agent::Target { window: self.window.clone(), delay: self.delay }
    }
}

impl AgentArgs {
    fn config(&self) -> wingsuit_agent::AgentConfig {
        wingsuit_agent::AgentConfig {
            model: self.model.clone(),
            effort: self.effort.clone(),
            smart_model: self.smart_model.clone(),
            smart_effort: self.smart_effort.clone(),
            vision_model: Some(self.vision_model.clone()),
            max_steps: self.max_steps,
            max_smart_steps: self.max_smart_steps,
            dry_run: self.dry_run,
            no_overlay: self.no_overlay,
            no_reflex: self.no_reflex,
            yes: self.yes,
            pace: self.pace,
            memory: !self.no_memory,
            language: self.language.clone().or_else(wingsuit_agent::settings::speech_languages),
            languages: Vec::new(),
            field_text: match self.field_text {
                FieldTextArg::Auto => wingsuit_agent::config::FieldTextMode::Auto,
                FieldTextArg::Focused => wingsuit_agent::config::FieldTextMode::Focused,
                FieldTextArg::All => wingsuit_agent::config::FieldTextMode::All,
            },
        }
    }

    fn provider(&self) -> Result<Provider> {
        let mut provider = build_provider(self.provider, self.model.clone(), self.base_url.clone())?;
        if let Provider::ClaudeAgent(agent) = &mut provider {
            agent.effort = Some(self.effort.clone());
            agent.prompt_caching = self.cache;
        }
        Ok(provider)
    }
}

#[derive(Clone, Copy, ValueEnum)]
enum FieldTextArg {
    Auto,
    Focused,
    All,
}

#[derive(Clone, Copy, ValueEnum)]
enum EvalMemory {
    Off,
    Fresh,
    User,
}

#[derive(Clone, Copy, ValueEnum)]
enum ProviderKind {
    /// Claude Agent: your installed claude command, signed in with your Claude subscription.
    ClaudeAgent,
    /// Anthropic API key (ANTHROPIC_API_KEY).
    Anthropic,
    Openai,
    Openrouter,
    Ollama,
    Lmstudio,
}

fn build_provider(kind: ProviderKind, model: Option<String>, base_url: Option<String>) -> Result<Provider> {
    let env = |k: &str| std::env::var(k).ok().filter(|v| !v.is_empty());
    let need_model = || model.clone().context("--model is required for this provider");
    Ok(match kind {
        ProviderKind::ClaudeAgent => Provider::ClaudeAgent(ClaudeAgent::new(
            env("WINGSUIT_CLAUDE_PATH").map(Into::into),
            model.unwrap_or_else(|| "haiku".into()),
            prompt::SYSTEM,
        )),
        ProviderKind::Anthropic => Provider::Anthropic {
            api_key: env("ANTHROPIC_API_KEY").context("set ANTHROPIC_API_KEY")?,
            model: model.unwrap_or_else(|| "claude-haiku-5-5".into()),
        },
        ProviderKind::Openai => Provider::OpenAiCompatible {
            base_url: base_url.unwrap_or_else(|| "https://api.openai.com/v1".into()),
            api_key: Some(env("OPENAI_API_KEY").context("set OPENAI_API_KEY")?),
            model: need_model()?,
        },
        ProviderKind::Openrouter => Provider::OpenAiCompatible {
            base_url: base_url.unwrap_or_else(|| "https://openrouter.ai/api/v1".into()),
            api_key: Some(env("OPENROUTER_API_KEY").context("set OPENROUTER_API_KEY")?),
            model: need_model()?,
        },
        ProviderKind::Ollama => Provider::OpenAiCompatible {
            base_url: base_url.unwrap_or_else(|| "http://localhost:11434/v1".into()),
            api_key: None,
            model: need_model()?,
        },
        ProviderKind::Lmstudio => Provider::OpenAiCompatible {
            base_url: base_url.unwrap_or_else(|| "http://localhost:1234/v1".into()),
            api_key: None,
            model: need_model()?,
        },
    })
}

#[tokio::main]
async fn main() -> Result<()> {
    // macOS: this process may be the agent cursor/glow host (see wingsuit_macos::overlay).
    #[cfg(target_os = "macos")]
    wingsuit_macos::overlay::run_host_if_requested();
    // ...or a speech recognizer for a second language (wingsuit_macos::speech::Hosted).
    #[cfg(target_os = "macos")]
    wingsuit_macos::speech::run_host_if_requested();
    let cli = Cli::parse();
    wingsuit_agent::events::install(None, true);
    #[cfg(target_os = "macos")]
    // Everything that uses speech recognition (see become_responsible).
    if matches!(
        cli.command,
        Command::Listen { .. } | Command::Live { .. } | Command::Eval { voice: true, .. } | Command::Voice { command: VoiceCommand::Setup | VoiceCommand::Languages }
    ) {
        wingsuit_macos::speech::become_responsible();
    }
    #[cfg(target_os = "macos")]
    match cli.command {
        Command::Tree { target } => mac::tree(&target),
        Command::Act { line, target } => mac::act(&line, &target),
        Command::Watch { target, seconds, acts } => mac::watch(&target, seconds, &acts),
        Command::Bench { runs } => mac::bench(runs),
        Command::Listen { file, ptt, ptt_key, partial_ms, silence_ms, seconds, language } => {
            let keys = (ptt || ptt_key.is_some()).then(|| ptt_keys(ptt_key.as_deref())).transpose()?;
            let language = language.or_else(wingsuit_agent::settings::speech_languages);
            voice::listen(file, keys, partial_ms, silence_ms, seconds, language.as_deref())
        }
        Command::Voice { command: VoiceCommand::Setup } => voice::setup().await,
        Command::Voice { command: VoiceCommand::Languages } => voice::languages(),
        Command::Voice { command: VoiceCommand::Shortcut { keys } } => shortcut(keys.as_deref()),
        Command::Ask { instruction, target, agent } => wingsuit_agent::engine::ask(&instruction, &target.agent(), &agent.config()).await,
        Command::Live { files, no_prime, oneshot, ptt_key, target, agent } => {
            if oneshot || !matches!(agent.provider, ProviderKind::ClaudeAgent) {
                anyhow::bail!("on macOS, live uses the claude-agent backend with a persistent session");
            }
            let activation = wingsuit_agent::Activation { prime: !no_prime, ptt_keys: ptt_keys(ptt_key.as_deref())?, ..Default::default() };
            eprintln!("Push-to-talk: hold {}.", wingsuit_agent::keys::shortcut_label(&activation.ptt_keys));
            wingsuit_agent::engine::live(files, &activation, &target.agent(), &agent.config()).await
        }
        Command::Eval { tasks, only, tag, runs, voice, memory, keep_session, compare, label, out, list, agent } => {
            eval(tasks, only, tag, runs, voice, memory, keep_session, compare, label, out, list, agent).await
        }
        Command::Demo { target, interval } => mac::demo(&target, interval),
        Command::CaptionDemo { only } => {
            let c = wingsuit_macos::caption::Caption::start()?;
            caption_demo(&|t, k| c.show(t, k), &|d| c.hide_after(d), only.as_deref())
        }
        Command::GlowDemo { seconds, ripple } => {
            use wingsuit_macos::glow::{Glow, GlowMode};
            let glow = Glow::start()?;
            if ripple {
                eprintln!("ripple");
                glow.set(GlowMode::Ripple);
                std::thread::sleep(wingsuit_macos::glow::RIPPLE + std::time::Duration::from_millis(300));
                return Ok(());
            }
            let phase = std::time::Duration::from_secs_f32(seconds);
            eprintln!("listening…");
            glow.set(GlowMode::Listening);
            std::thread::sleep(phase);
            eprintln!("working…");
            glow.set(GlowMode::Working);
            std::thread::sleep(phase);
            eprintln!("ready…");
            glow.set(GlowMode::Ready);
            std::thread::sleep(phase / 2);
            eprintln!("off");
            glow.set(GlowMode::Off);
            std::thread::sleep(std::time::Duration::from_millis(900));
            Ok(())
        }
        Command::RestoreCursor => Ok(()),
        _ => anyhow::bail!("not available on macOS yet: try tree, act, watch, bench, demo, glow-demo, caption-demo, ask, live, eval, listen or voice"),
    }
    #[cfg(not(any(windows, target_os = "macos")))]
    {
        let _ = cli;
        anyhow::bail!("only the Windows and macOS backends exist so far");
    }
    #[cfg(windows)]
    match cli.command {
        Command::Tree { target } => win::tree(&target),
        Command::Shot { target, out, zoom } => win::shot(&target, &out, zoom.as_deref()),
        Command::Bench { runs } => win::bench(runs),
        Command::Demo { target, interval } => win::demo(&target, interval),
        Command::Act { line, target } => win::act(&line, &target),
        Command::Watch { target, seconds, acts } => win::watch(&target, seconds, &acts),
        Command::CaptionDemo { only } => {
            let c = wingsuit_windows::caption::Caption::start()?;
            caption_demo(&|t, k| c.show(t, k), &|d| c.hide_after(d), only.as_deref())
        }
        Command::GlowDemo { seconds, ripple } => {
            use wingsuit_windows::glow::{Glow, GlowMode};
            let glow = Glow::start()?;
            if ripple {
                eprintln!("ripple");
                glow.set(GlowMode::Ripple);
                std::thread::sleep(wingsuit_windows::glow::RIPPLE + std::time::Duration::from_millis(300));
                return Ok(());
            }
            let phase = std::time::Duration::from_secs_f32(seconds);
            eprintln!("listening…");
            glow.set(GlowMode::Listening);
            std::thread::sleep(phase);
            eprintln!("working…");
            glow.set(GlowMode::Working);
            std::thread::sleep(phase);
            eprintln!("off");
            glow.set(GlowMode::Off);
            std::thread::sleep(std::time::Duration::from_millis(700));
            Ok(())
        }
        Command::RestoreCursor => {
            wingsuit_windows::overlay::restore_system_cursor();
            Ok(())
        }
        Command::Do { instruction, target, agent } => {
            let provider = agent.provider()?;
            let opts = win::RunOptions::from_args(&agent, None);
            win::run(&instruction, &target, provider, opts).await
        }
        Command::Ask { instruction, target, agent } => wingsuit_agent::engine::ask(&instruction, &target.agent(), &agent.config()).await,
        Command::Live { files, no_prime, oneshot, ptt_key, target, agent } => {
            let keys = ptt_keys(ptt_key.as_deref())?;
            if oneshot || !matches!(agent.provider, ProviderKind::ClaudeAgent) {
                voice::live(files.into_iter().next(), &keys, &target, &agent).await
            } else {
                let activation = wingsuit_agent::Activation { prime: !no_prime, ptt_keys: keys, ..Default::default() };
                wingsuit_agent::engine::live(files, &activation, &target.agent(), &agent.config()).await
            }
        }
        Command::Eval { tasks, only, tag, runs, voice, memory, keep_session, compare, label, out, list, agent } => {
            eval(tasks, only, tag, runs, voice, memory, keep_session, compare, label, out, list, agent).await
        }
        Command::Listen { file, ptt, ptt_key, partial_ms, silence_ms, seconds, language } => {
            let keys = (ptt || ptt_key.is_some()).then(|| ptt_keys(ptt_key.as_deref())).transpose()?;
            let language = language.or_else(wingsuit_agent::settings::speech_languages);
            voice::listen(file, keys, partial_ms, silence_ms, seconds, language.as_deref())
        }
        Command::Voice { command: VoiceCommand::Setup } => voice::setup().await,
        Command::Voice { command: VoiceCommand::Languages } => voice::languages(),
        Command::Voice { command: VoiceCommand::Shortcut { keys } } => shortcut(keys.as_deref()),
    }
}


/// `wingsuit eval` (Windows and macOS).
#[cfg(any(windows, target_os = "macos"))]
#[allow(clippy::too_many_arguments)]
async fn eval(
    tasks: Option<std::path::PathBuf>,
    only: Vec<String>,
    tag: Vec<String>,
    runs: usize,
    voice: bool,
    memory: EvalMemory,
    keep_session: bool,
    compare: Option<std::path::PathBuf>,
    label: Option<String>,
    out: std::path::PathBuf,
    list: bool,
    agent: AgentArgs,
) -> Result<()> {
    if !matches!(agent.provider, ProviderKind::ClaudeAgent) {
        anyhow::bail!("eval runs the live engine, which uses the claude-agent backend (your Claude subscription)");
    }
    use wingsuit_agent::eval::{EvalOptions, MemoryMode};
    let opts = EvalOptions {
        tasks_file: tasks,
        only,
        tags: tag,
        runs,
        voice,
        memory: match memory {
            EvalMemory::Off => MemoryMode::Off,
            EvalMemory::Fresh => MemoryMode::Fresh,
            EvalMemory::User => MemoryMode::User,
        },
        keep_session,
        out_dir: out,
        compare,
        label,
        list,
    };
    wingsuit_agent::eval::run(&opts, &agent.config()).await.map(|_| ())
}

#[cfg(target_os = "macos")]
mod mac {
    use super::*;
    use wingsuit_macos::{Backend, Window};

    fn pick_window(backend: &Backend, target: &Target) -> Result<Window> {
        if target.delay > 0 {
            eprintln!("Switch to the target window — using the frontmost window in {}s…", target.delay);
            std::thread::sleep(std::time::Duration::from_secs(target.delay));
        }
        match &target.window {
            Some(title) => {
                let w = backend.find_window(title)?;
                backend.activate(&w)?;
                std::thread::sleep(std::time::Duration::from_millis(150));
                Ok(w)
            }
            None => backend.target_window(),
        }
    }

    pub fn tree(target: &Target) -> Result<()> {
        let backend = Backend::new()?;
        let window = pick_window(&backend, target)?;
        let t = Instant::now();
        let snap = backend.snapshot(&window)?;
        let ms = t.elapsed().as_millis();
        print!("{}", snap.snapshot.render(RenderOptions::default()));
        eprintln!("\n{} elements captured in {ms} ms", snap.snapshot.node_count);
        Ok(())
    }

    /// Tour a window's controls with the agent cursor (no model calls).
    pub fn demo(target: &Target, interval: u64) -> Result<()> {
        let backend = Backend::new()?;
        let window = pick_window(&backend, target)?;
        let snap = backend.snapshot(&window)?;
        let mut stops = Vec::new();
        fn collect<'a>(n: &'a wingsuit_core::UiNode, out: &mut Vec<&'a wingsuit_core::UiNode>) {
            if (n.actionable || n.editable) && !n.rect.is_empty() {
                out.push(n);
            }
            n.children.iter().for_each(|c| collect(c, out));
        }
        collect(&snap.snapshot.root, &mut stops);
        let overlay = wingsuit_macos::overlay::Overlay::start()?;
        for n in stops.iter().step_by((stops.len() / 8).max(1)).take(8) {
            eprintln!("looking at {}", wingsuit_core::ui::label(n));
            let (x, y) = n.rect.center();
            overlay.look_at(x, y);
            std::thread::sleep(std::time::Duration::from_millis(interval));
        }
        overlay.idle();
        std::thread::sleep(std::time::Duration::from_millis(600));
        Ok(())
    }

    /// Snapshot, resolve and run one action line. Returns when it ran and
    /// what it targeted.
    fn act_once(backend: &Backend, window: &Window, line: &str) -> Result<(Instant, String)> {
        let action = match parse_line(line) {
            Some(Ok(a)) => a,
            Some(Err(e)) => anyhow::bail!("{e}"),
            None => anyhow::bail!("empty action"),
        };
        let snap = backend.snapshot(window)?;
        let id = match action.target() {
            Some(t) => Some(snap.snapshot.resolve(t).map_err(anyhow::Error::msg)?.id),
            None => None,
        };
        let shown = id.and_then(|i| snap.snapshot.find(i)).map(wingsuit_core::ui::label).unwrap_or_default();
        let at = Instant::now();
        backend.execute(&snap, &action, id)?;
        Ok((at, shown))
    }

    pub fn act(line: &str, target: &Target) -> Result<()> {
        let backend = Backend::new()?;
        let window = pick_window(&backend, target)?;
        let t = Instant::now();
        let (at, shown) = act_once(&backend, &window, line)?;
        eprintln!("{line} -> {shown}: snapshot+resolve {} ms, action {} ms", at.duration_since(t).as_millis(), at.elapsed().as_millis());
        Ok(())
    }

    /// Print the window's live UI events (and the subscribe cost); with
    /// `--act`, run action lines meanwhile and measure action -> first event.
    pub fn watch(target: &Target, seconds: u64, acts: &[String]) -> Result<()> {
        let backend = Backend::new()?;
        let window = pick_window(&backend, target)?;
        let t = Instant::now();
        let watcher = wingsuit_macos::events::Watcher::start(&window)?;
        eprintln!("subscribed in {:.1} ms", t.elapsed().as_secs_f64() * 1000.0);
        // A second subscription to the same app (what a command after a
        // window switch pays when nothing is kept).
        let t = Instant::now();
        drop(wingsuit_macos::events::Watcher::start(&window)?);
        eprintln!("again: {:.1} ms", t.elapsed().as_secs_f64() * 1000.0);
        let origin = Instant::now();
        eprintln!("watching {} for {seconds}s…", window.title());
        let mut pending = acts.iter();
        let mut next_act = origin + std::time::Duration::from_millis(500);
        let mut last_act: Option<Instant> = None;
        let mut first_after_act = true;
        let mut latencies = Vec::new();
        while origin.elapsed() < std::time::Duration::from_secs(seconds) {
            if Instant::now() >= next_act
                && let Some(line) = pending.next()
            {
                let (at, shown) = act_once(&backend, &window, line)?;
                eprintln!("[{:>5} ms] ACT {line} -> {shown}", at.duration_since(origin).as_millis());
                last_act = Some(at);
                first_after_act = true;
                next_act = Instant::now() + std::time::Duration::from_millis(800);
            }
            while let Ok(ev) = watcher.rx.try_recv() {
                let since = match last_act {
                    Some(a) if ev.at >= a => {
                        let d = ev.at.duration_since(a).as_millis();
                        if first_after_act {
                            latencies.push(d);
                            first_after_act = false;
                        }
                        format!("  (act+{d} ms)")
                    }
                    _ => String::new(),
                };
                eprintln!("[{:>5} ms] {}{since}", ev.at.duration_since(origin).as_millis(), ev.text);
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        if !latencies.is_empty() {
            eprintln!("\naction -> first event: {latencies:?} ms");
        }
        Ok(())
    }

    pub fn bench(runs: usize) -> Result<()> {
        let backend = Backend::new()?;
        println!("{:<34} {:>6} {:>8} {:>8} {:>8} {:>7}", "window", "elems", "min ms", "med ms", "chars", "~tokens");
        for (title, window) in backend.top_level_windows()? {
            let mut times = Vec::new();
            let mut last = None;
            for _ in 0..runs.max(1) {
                let t = Instant::now();
                match backend.snapshot(&window) {
                    Ok(s) => {
                        times.push(t.elapsed().as_secs_f64() * 1000.0);
                        last = Some(s);
                    }
                    Err(e) => {
                        println!("{:<34} error: {e:#}", short(&title, 34));
                        break;
                    }
                }
            }
            let Some(snap) = last else { continue };
            times.sort_by(f64::total_cmp);
            let text = snap.snapshot.render(RenderOptions::default());
            println!(
                "{:<34} {:>6} {:>8.1} {:>8.1} {:>8} {:>7}",
                short(&title, 34),
                snap.snapshot.node_count,
                times[0],
                times[times.len() / 2],
                text.len(),
                text.len() * 10 / 32
            );
        }
        println!("(~tokens = chars / 3.2, an estimate)");
        Ok(())
    }

    fn short(s: &str, n: usize) -> String {
        if s.chars().count() <= n { s.to_string() } else { format!("{}…", s.chars().take(n - 1).collect::<String>()) }
    }
}

#[cfg(windows)]
mod win {
    use super::*;
    pub(crate) use wingsuit_agent::helpers::{focused_rect, short, verify};
    pub(crate) fn pick_window(backend: &Backend, target: &Target) -> Result<uiautomation::UIElement> {
        wingsuit_agent::helpers::pick_window(backend, &target.agent())
    }
    use wingsuit_windows::{Backend, Outcome};


    pub fn tree(target: &Target) -> Result<()> {
        let backend = Backend::new()?;
        let window = pick_window(&backend, target)?;
        let t = Instant::now();
        let snap = backend.snapshot(&window)?;
        let ms = t.elapsed().as_millis();
        print!("{}", snap.snapshot.render(RenderOptions::default()));
        eprintln!("\n{} elements captured in {ms} ms", snap.snapshot.node_count);
        Ok(())
    }

    pub fn shot(target: &Target, out: &std::path::Path, zoom: Option<&[f32]>) -> Result<()> {
        let backend = Backend::new()?;
        let window = pick_window(&backend, target)?;
        let snap = backend.snapshot(&window)?;
        let f = wingsuit_agent::engine::screenshot(&snap.snapshot)?;
        match zoom {
            Some([x, y]) => std::fs::write(out, wingsuit_windows::vision::zoom(&f, *x, *y)?)?,
            _ => std::fs::write(out, &f.png)?,
        }
        eprintln!("{}x{} px screenshot -> {}", f.width, f.height, out.display());
        Ok(())
    }

    fn act_once(backend: &Backend, window: &uiautomation::UIElement, line: &str) -> Result<(Instant, String)> {
        let action = match parse_line(line) {
            Some(Ok(a)) => a,
            Some(Err(e)) => anyhow::bail!("{e}"),
            None => anyhow::bail!("empty action"),
        };
        let snap = backend.snapshot(window)?;
        let id = match action.target() {
            Some(t) => Some(snap.snapshot.resolve(t).map_err(anyhow::Error::msg)?.id),
            None => None,
        };
        let shown = id.and_then(|i| snap.snapshot.find(i)).map(wingsuit_core::ui::label).unwrap_or_default();
        let at = Instant::now();
        backend.execute(&snap, &action, id)?;
        Ok((at, shown))
    }

    pub fn act(line: &str, target: &Target) -> Result<()> {
        let backend = Backend::new()?;
        let window = pick_window(&backend, target)?;
        let t = Instant::now();
        let (at, shown) = act_once(&backend, &window, line)?;
        eprintln!("{line} -> {shown}: snapshot+resolve {} ms, action {} ms", at.duration_since(t).as_millis(), at.elapsed().as_millis());
        Ok(())
    }

    pub fn watch(target: &Target, seconds: u64, acts: &[String]) -> Result<()> {
        let backend = Backend::new()?;
        let window = pick_window(&backend, target)?;
        let watcher = wingsuit_windows::events::Watcher::start(&window)?;
        let origin = Instant::now();
        eprintln!("watching {} for {seconds}s…", window.get_name().unwrap_or_default());
        let mut pending = acts.iter();
        let mut next_act = origin + std::time::Duration::from_millis(500);
        let mut last_act: Option<Instant> = None;
        let mut first_after_act = true;
        let mut latencies = Vec::new();
        while origin.elapsed() < std::time::Duration::from_secs(seconds) {
            if Instant::now() >= next_act
                && let Some(line) = pending.next()
            {
                let (at, shown) = act_once(&backend, &window, line)?;
                eprintln!("[{:>5} ms] ACT {line} -> {shown}", at.duration_since(origin).as_millis());
                last_act = Some(at);
                first_after_act = true;
                next_act = Instant::now() + std::time::Duration::from_millis(800);
            }
            while let Ok(ev) = watcher.rx.try_recv() {
                let since = match last_act {
                    Some(a) if ev.at >= a => {
                        let d = ev.at.duration_since(a).as_millis();
                        if first_after_act {
                            latencies.push(d);
                            first_after_act = false;
                        }
                        format!("  (act+{d} ms)")
                    }
                    _ => String::new(),
                };
                eprintln!("[{:>5} ms] {}{since}", ev.at.duration_since(origin).as_millis(), ev.text);
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        if !latencies.is_empty() {
            eprintln!("\naction -> first event: {latencies:?} ms");
        }
        Ok(())
    }

    pub fn demo(target: &Target, interval: u64) -> Result<()> {
        let backend = Backend::new()?;
        let window = pick_window(&backend, target)?;
        let snap = backend.snapshot(&window)?;
        let mut stops = Vec::new();
        collect_actionable(&snap.snapshot.root, &mut stops);
        let overlay = wingsuit_windows::overlay::Overlay::start()?;
        for n in stops.iter().step_by((stops.len() / 8).max(1)).take(8) {
            eprintln!("looking at {}", wingsuit_core::ui::label(n));
            let (x, y) = n.rect.center();
            overlay.look_at(x, y);
            std::thread::sleep(std::time::Duration::from_millis(interval));
        }
        overlay.idle();
        std::thread::sleep(std::time::Duration::from_millis(600));
        Ok(())
    }

    fn collect_actionable<'a>(n: &'a wingsuit_core::UiNode, out: &mut Vec<&'a wingsuit_core::UiNode>) {
        if (n.actionable || n.editable) && !n.rect.is_empty() {
            out.push(n);
        }
        n.children.iter().for_each(|c| collect_actionable(c, out));
    }

    pub fn bench(runs: usize) -> Result<()> {
        let backend = Backend::new()?;
        println!("{:<34} {:>6} {:>8} {:>8} {:>8} {:>7}", "window", "elems", "min ms", "med ms", "chars", "~tokens");
        for (title, window) in backend.top_level_windows()? {
            let mut times = Vec::new();
            let mut last = None;
            for _ in 0..runs.max(1) {
                let t = Instant::now();
                match backend.snapshot(&window) {
                    Ok(s) => {
                        times.push(t.elapsed().as_secs_f64() * 1000.0);
                        last = Some(s);
                    }
                    Err(e) => {
                        println!("{:<34} error: {e:#}", short(&title, 34));
                        break;
                    }
                }
            }
            let Some(snap) = last else { continue };
            times.sort_by(f64::total_cmp);
            let text = snap.snapshot.render(RenderOptions::default());
            println!(
                "{:<34} {:>6} {:>8.1} {:>8.1} {:>8} {:>7}",
                short(&title, 34),
                snap.snapshot.node_count,
                times[0],
                times[times.len() / 2],
                text.len(),
                text.len() * 10 / 32
            );
        }
        println!("(~tokens = chars / 3.2, an estimate; `do` reports real usage)");
        Ok(())
    }






    /// One request per step: instruction + what was done so far + the latest
    /// snapshot only. Old snapshots are never resent.
    fn step_prompt(instruction: &str, log: &[String], tree: &str) -> String {
        let mut p = format!("Instruction: {instruction}\n\n");
        if !log.is_empty() {
            p.push_str("Already done (ids refer to earlier snapshots, don't reuse them):\n");
            for l in log {
                p.push_str(l);
                p.push('\n');
            }
            p.push_str("\nContinue from the current state, or reply done if the instruction is complete.\n\n");
        }
        p.push_str("Current snapshot:\n");
        p.push_str(tree);
        p
    }

    pub struct RunOptions {
        pub max_steps: usize,
        pub dry_run: bool,
        pub overlay: bool,
        pub pace: u64,
        /// Timeline origin (e.g. the moment the user stopped speaking).
        pub t0: Option<Instant>,
        pub reflex: bool,
        pub reflex_only: bool,
    }

    impl RunOptions {
        pub fn from_args(a: &AgentArgs, t0: Option<Instant>) -> Self {
            Self {
                max_steps: a.max_steps,
                dry_run: a.dry_run,
                overlay: !a.no_overlay,
                pace: a.pace,
                t0,
                reflex: !a.no_reflex,
                reflex_only: a.reflex_only,
            }
        }
    }

    pub async fn run(instruction: &str, target: &Target, provider: Provider, opts: RunOptions) -> Result<()> {
        let max_steps = opts.max_steps;
        let dry_run = opts.dry_run;
        let pace = opts.pace;
        let backend = Backend::new()?;
        let overlay = if opts.overlay {
            match wingsuit_windows::overlay::Overlay::start() {
                Ok(o) => Some(o),
                Err(e) => {
                    eprintln!("overlay unavailable: {e:#}");
                    None
                }
            }
        } else {
            None
        };
        let look = |rect: wingsuit_core::Rect| {
            if let Some(o) = &overlay
                && !rect.is_empty()
            {
                let (x, y) = rect.center();
                o.look_at(x, y);
            }
        };
        let client = reqwest::Client::builder().pool_idle_timeout(None).build()?;
        let t0 = opts.t0.unwrap_or_else(Instant::now);
        let ms = |t: Instant| t.duration_since(t0).as_millis();

        // Start the model connection / Claude Code process while reading the screen.
        let warm = provider.prewarm(&client);
        let mut window = pick_window(&backend, target)?;
        warm.await;
        eprintln!("model: {}", provider.label());
        // Live UI events, used to verify `expect` lines without another model call.
        // Subscribing costs ~150 ms: only once the reflex has passed it to the model.
        let mut watcher: Option<wingsuit_windows::events::Watcher> = None;

        let mut log: Vec<String> = Vec::new();
        let mut total = Usage::default();
        // Containers the model asked to see in full.
        let mut expanded: std::collections::HashSet<usize> = Default::default();
        let mut first_action_at: Option<Instant> = None;
        let mut first_token_at: Option<Instant> = None;
        let mut finished = false;

        for step in 1..=max_steps {
            let t_snap = Instant::now();
            if !dry_run {
                let _ = backend.activate(&window);
            }
            let snap = backend.snapshot(&window)?;
            let tree = snap.snapshot.render(RenderOptions { expanded: expanded.clone(), ..Default::default() });
            // Show where the agent is looking while the model thinks: the focused element, else the window.
            look(focused_rect(&snap.snapshot.root).unwrap_or(snap.snapshot.root.rect));
            eprintln!(
                "[{:>5} ms] step {step}: snapshot {} elements, {} chars in {} ms",
                ms(Instant::now()),
                snap.snapshot.node_count,
                tree.len(),
                t_snap.elapsed().as_millis()
            );

            // Reflex layer: simple commands run locally, no model, no tokens.
            if step == 1 && opts.reflex {
                let tr = Instant::now();
                match wingsuit_core::reflex::plan(instruction, &snap.snapshot) {
                    Some(plan) => {
                        eprintln!("[{:>5} ms]   reflex: {} (planned in {} us, no model)", ms(Instant::now()), plan.summary, tr.elapsed().as_micros());
                        for action in &plan.actions {
                            let at = Instant::now();
                            first_action_at.get_or_insert(at);
                            let target_id = match action.target() {
                                Some(t) => Some(snap.snapshot.resolve(t).map_err(anyhow::Error::msg)?.id),
                                None => None,
                            };
                            if let Some(n) = target_id.and_then(|id| snap.snapshot.find(id)) {
                                look(n.rect);
                                if pace > 0 {
                                    std::thread::sleep(std::time::Duration::from_millis(pace));
                                }
                            }
                            if wingsuit_agent::helpers::ends_wingsuit(&backend, &snap, action, target_id, None) {
                                anyhow::bail!("{}", wingsuit_agent::helpers::CANT_QUIT_MYSELF);
                            }
                            if !dry_run {
                                backend.execute(&snap, action, target_id)?;
                            }
                            let what = match (action, target_id.and_then(|id| snap.snapshot.find(id))) {
                                (Action::Key(k), _) => format!("key {}", k.join("+")),
                                (Action::Type { text, .. }, Some(n)) => format!("type \"{text}\" into {}", wingsuit_core::ui::label(n)),
                                (_, Some(n)) => format!("click {}", wingsuit_core::ui::label(n)),
                                _ => format!("{action:?}"),
                            };
                            eprintln!("[{:>5} ms]   > {what}  ({} ms)", ms(at), at.elapsed().as_millis());
                        }
                        finished = true;
                        break;
                    }
                    None if opts.reflex_only => {
                        eprintln!("[{:>5} ms]   reflex: not confident, would ask the model ({} us)", ms(Instant::now()), tr.elapsed().as_micros());
                        break;
                    }
                    None => {}
                }
            }
            if watcher.is_none() {
                watcher = wingsuit_windows::events::Watcher::start(&window).ok();
            }

            let req = ChatRequest { system: prompt::SYSTEM.into(), user: step_prompt(instruction, &log, &tree), max_tokens: 1024 };
            let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<String>();
            let t_req = Instant::now();
            let stream = provider.stream(&client, &req, tx);

            let mut expectation: Option<String> = None;
            let mut last_action_at: Option<Instant> = None;
            let consume = async {
                let mut pending = String::new();
                let mut done = false;
                let mut handle_line = |line: &str, done: &mut bool| {
                    let Some(parsed) = parse_line(line) else { return };
                    let at = Instant::now();
                    let action = match parsed {
                        Ok(a) => a,
                        // Prose despite the rules: show it, don't act on it or feed it back.
                        Err(ParseError::Prose) => {
                            eprintln!("[{:>5} ms]   ~ ignored prose: {}", ms(at), short(line, 90));
                            return;
                        }
                        Err(e) => {
                            eprintln!("[{:>5} ms]   ! {line}  ({e})", ms(at));
                            log.push(format!("step {step}: {line} -> invalid ({e})"));
                            return;
                        }
                    };
                    first_action_at.get_or_insert(at);

                    // Resolve the target: the name wins over a mismatching id.
                    let mut target_id = None;
                    let mut shown = line.to_string();
                    if let Some(t) = action.target() {
                        match snap.snapshot.resolve(t) {
                            Ok(r) => {
                                target_id = Some(r.id);
                                if let Some(n) = snap.snapshot.find(r.id) {
                                    shown = format!("{line}  -> {}", wingsuit_core::ui::label(n));
                                }
                                if let Some(note) = r.note {
                                    shown.push_str(&format!("  ({note})"));
                                }
                            }
                            Err(e) => {
                                eprintln!("[{:>5} ms]   x {line}  ({e})", ms(at));
                                log.push(format!("step {step}: {line} -> FAILED: {e}"));
                                return;
                            }
                        }
                    }

                    if wingsuit_agent::helpers::ends_wingsuit(&backend, &snap, &action, target_id, None) {
                        eprintln!("[{:>5} ms]   x {shown}  (refused: it would quit Wingsuit itself)", ms(at));
                        eprintln!("{}", wingsuit_agent::helpers::CANT_QUIT_MYSELF);
                        log.push(format!("step {step}: {shown} -> {}", wingsuit_agent::helpers::REFUSED_SELF));
                        return;
                    }
                    if let Some(n) = target_id.and_then(|id| snap.snapshot.find(id)) {
                        look(n.rect);
                        if pace > 0 {
                            std::thread::sleep(std::time::Duration::from_millis(pace));
                        }
                    }
                    let result = if dry_run {
                        Ok(match &action {
                            Action::Done(t) => Outcome::Done(t.clone()),
                            Action::Say(t) => Outcome::Say(t.clone()),
                            Action::Expect(t) => Outcome::Expect(t.clone()),
                            _ => Outcome::Ok,
                        })
                    } else {
                        backend.execute(&snap, &action, target_id)
                    };
                    let took = at.elapsed().as_millis();
                    match result {
                        Ok(Outcome::Ok) => {
                            eprintln!("[{:>5} ms]   > {shown}  ({took} ms)", ms(at));
                            log.push(format!("step {step}: {shown} -> ok"));
                            last_action_at = Some(Instant::now());
                        }
                        Ok(Outcome::Expect(t)) => {
                            eprintln!("[{:>5} ms]   expect \"{t}\"", ms(at));
                            expectation = Some(t);
                        }
                        Ok(Outcome::Say(t)) => {
                            println!("wingsuit: {t}");
                            log.push(format!("step {step}: said {t}"));
                        }
                        Ok(Outcome::Look | Outcome::Escalate | Outcome::Ask(_) | Outcome::OpenApp(_) | Outcome::SwitchTo(_) | Outcome::Learn(_) | Outcome::Read(_)) => {
                            log.push(format!("step {step}: {line} (not supported in one-off mode)"));
                        }
                        Ok(Outcome::Expand(id)) => {
                            eprintln!("[{:>5} ms]   expand #{id} (shown in full next step)", ms(at));
                            log.push(format!("step {step}: expanded #{id}"));
                            expanded.insert(id);
                        }
                        Ok(Outcome::Done(t)) => {
                            *done = true;
                            eprintln!("[{:>5} ms]   done {t}", ms(at));
                        }
                        Err(e) => {
                            eprintln!("[{:>5} ms]   x {shown}  ({e:#})", ms(at));
                            log.push(format!("step {step}: {shown} -> FAILED: {e:#}"));
                        }
                    }
                };
                while let Some(chunk) = rx.recv().await {
                    if first_token_at.is_none() {
                        first_token_at = Some(Instant::now());
                        eprintln!("[{:>5} ms]   first token after {} ms", ms(Instant::now()), t_req.elapsed().as_millis());
                    }
                    pending.push_str(&chunk);
                    while let Some(pos) = pending.find('\n') {
                        let line: String = pending.drain(..=pos).collect();
                        handle_line(line.trim(), &mut done);
                    }
                }
                if !pending.trim().is_empty() {
                    handle_line(pending.trim(), &mut done);
                }
                done
            };

            let (usage, done) = tokio::join!(stream, consume);
            let usage = usage?;
            eprintln!("[{:>5} ms]   usage: {usage}", ms(Instant::now()));
            total.add(&usage);
            if done {
                finished = true;
                break;
            }
            // Verify the model's expectation on the device instead of asking it again.
            if let Some(exp) = expectation.take()
                && !dry_run
            {
                let since = last_action_at.unwrap_or_else(Instant::now);
                match verify(&exp, &snap.snapshot, watcher.as_ref(), &backend, &window, since) {
                    Some(how) => {
                        eprintln!(
                            "[{:>5} ms]   verified \"{exp}\" {how} ({} ms after the last action, no model call)",
                            ms(Instant::now()),
                            since.elapsed().as_millis()
                        );
                        finished = true;
                        break;
                    }
                    None => {
                        eprintln!("[{:>5} ms]   expected \"{exp}\" did not appear; asking the model again", ms(Instant::now()));
                        log.push(format!("step {step}: expected \"{exp}\" but it did not appear"));
                    }
                }
            }
            if dry_run {
                // Nothing was executed, so another step would just repeat this one.
                eprintln!("dry run: stopping after one step");
                break;
            }
            // Follow focus into dialogs/new windows the target app opened, but never
            // into another app (e.g. the terminal that launched us).
            if let Ok(fg) = backend.foreground_window()
                && backend.same_process(&fg, &window)
            {
                window = fg;
            }
        }

        if let Some(o) = overlay {
            o.idle();
            std::thread::sleep(std::time::Duration::from_millis(450)); // let it fade
            drop(o); // restores your cursor
        }

        eprintln!("\n--- timeline ---");
        if let Some(t) = first_token_at {
            eprintln!("first token:  {} ms", ms(t));
        }
        match first_action_at {
            Some(t) => eprintln!("first action: {} ms", ms(t)),
            None => eprintln!("first action: none"),
        }
        eprintln!("total:        {} ms{}", t0.elapsed().as_millis(), if finished { "" } else { " (not finished)" });
        eprintln!("tokens:       {total}");
        if let Some(plan) = &total.plan {
            eprintln!("{plan}");
        }
        Ok(())
    }
}

/// The push-to-talk shortcut from --ptt-key, else the saved one (`wingsuit
/// voice shortcut`, or the app's setting), else the platform default.
fn ptt_keys(arg: Option<&str>) -> Result<Vec<u16>> {
    let Some(text) = arg else {
        let saved = wingsuit_agent::settings::activation().ptt_keys;
        return Ok(if saved.is_empty() { wingsuit_agent::Activation::default().ptt_keys } else { saved });
    };
    parse_ptt(text)
}

/// `wingsuit voice shortcut [KEYS]`.
fn shortcut(keys: Option<&str>) -> Result<()> {
    use wingsuit_agent::keys::shortcut_label;
    match keys {
        None => println!("push-to-talk: {}", shortcut_label(&ptt_keys(None)?)),
        Some(text) => {
            let keys = if text.trim().eq_ignore_ascii_case("default") { wingsuit_agent::Activation::default().ptt_keys } else { parse_ptt(text)? };
            wingsuit_agent::settings::save_ptt_keys(&keys)?;
            println!("push-to-talk: {} (saved in {})", shortcut_label(&keys), wingsuit_agent::settings::path().display());
        }
    }
    Ok(())
}

/// Parse a shortcut and check this platform can watch every key in it.
fn parse_ptt(text: &str) -> Result<Vec<u16>> {
    let keys = wingsuit_agent::keys::parse_shortcut(text)?;
    #[cfg(target_os = "macos")]
    if let Some(k) = keys.iter().find(|k| wingsuit_macos::input::vk_to_keycode(**k).is_none()) {
        anyhow::bail!("{} can't be used for push-to-talk on macOS", wingsuit_agent::keys::key_name(*k));
    }
    Ok(keys)
}

#[cfg(any(windows, target_os = "macos"))]
mod voice {
    pub(crate) use wingsuit_agent::audio::{load_wav, pipeline, play_file};
    use std::path::PathBuf;
    use std::time::{Duration, Instant};

    use super::*;
    use wingsuit_voice::{Mode, SAMPLE_RATE, VoiceEvent};

    /// All the push-to-talk keys held?
    fn keys_down(keys: &[u16]) -> bool {
        #[cfg(windows)]
        return wingsuit_windows::keys_down(keys);
        #[cfg(target_os = "macos")]
        return wingsuit_macos::input::keys_down(keys);
    }

    /// macOS: nothing to download; ask for the permission and check the
    /// system language works on-device.
    #[cfg(target_os = "macos")]
    pub async fn setup() -> Result<()> {
        use wingsuit_macos::speech;
        eprintln!("macOS has speech recognition built in: nothing to download.");
        speech::authorize()?;
        let r = speech::Recognizer::new(None, &[])?;
        r.check()?;
        eprintln!("speech recognition allowed; system language {} works on-device", r.language());
        eprintln!("other languages: `wingsuit voice languages`, then --language <tag>");
        Ok(())
    }

    #[cfg(target_os = "macos")]
    pub fn languages() -> Result<()> {
        let all = wingsuit_macos::speech::languages();
        let (ready, missing): (Vec<_>, Vec<_>) = all.into_iter().partition(|(_, on_device)| *on_device);
        let ids = |v: &[(String, bool)]| v.iter().map(|(id, _)| id.as_str()).collect::<Vec<_>>().join(" ");
        println!("on-device, ready ({}):\n  {}", ready.len(), ids(&ready));
        if !missing.is_empty() {
            println!(
                "known but not installed ({}): turn on Dictation for the language in System Settings > Keyboard\n  {}",
                missing.len(),
                ids(&missing)
            );
        }
        Ok(())
    }

    #[cfg(windows)]
    pub fn languages() -> Result<()> {
        println!("Parakeet detects the language on its own: bg cs da de el en es et fi fr hr hu it lt lv mt nl pl pt ro ru sk sl sv uk");
        Ok(())
    }

    #[cfg(windows)]
    pub async fn setup() -> Result<()> {
        use wingsuit_voice::models;
        let paths = models::paths();
        if paths.installed() {
            eprintln!("models already installed in {}", models::models_dir().display());
            return Ok(());
        }
        eprintln!("downloading speech models to {} …", models::models_dir().display());
        let last = std::sync::Mutex::new(0u64);
        models::download(|label, done, total| {
            let mut l = last.lock().unwrap();
            if done - *l > 25_000_000 || done == total {
                *l = done;
                eprintln!("  {label}: {} / {} MB", done / 1_000_000, total / 1_000_000);
            }
        })
        .await?;
        eprintln!("done");
        Ok(())
    }




    /// Mic level meter, printed twice a second so you can see the mic is alive.
    struct Meter {
        sum_sq: f64,
        n: usize,
        total: usize,
        last: Instant,
    }

    impl Meter {
        fn new() -> Self {
            Self { sum_sq: 0.0, n: 0, total: 0, last: Instant::now() }
        }

        fn feed(&mut self, chunk: &[f32], label: &str) {
            self.sum_sq += chunk.iter().map(|s| (*s as f64) * (*s as f64)).sum::<f64>();
            self.n += chunk.len();
            self.total += chunk.len();
            if self.last.elapsed() >= Duration::from_millis(500) && self.n > 0 {
                let rms = (self.sum_sq / self.n as f64).sqrt();
                let db = 20.0 * rms.max(1e-9).log10();
                let bars = (((db + 60.0) / 60.0).clamp(0.0, 1.0) * 30.0) as usize;
                eprintln!("  mic {db:>6.1} dB |{:<30}| {label}", "#".repeat(bars));
                self.sum_sq = 0.0;
                self.n = 0;
                self.last = Instant::now();
            }
        }
    }

    fn print_event(e: &VoiceEvent, speech_end: Option<Instant>, origin: Instant) {
        let rel = |at: Instant| match speech_end {
            Some(end) if at >= end => format!("end+{:>4} ms", at.duration_since(end).as_millis()),
            Some(end) => format!("end-{:>4} ms", end.duration_since(at).as_millis()),
            None => format!("{:>6} ms", at.duration_since(origin).as_millis()),
        };
        match e {
            VoiceEvent::SpeechStart { at } => eprintln!("[{}] speech started", rel(*at)),
            VoiceEvent::Partial { text, at, decode, pausing } => {
                eprintln!("[{}] partial ({} ms decode){}: {text}", rel(*at), decode.as_millis(), if *pausing { ", pausing" } else { "" })
            }
            VoiceEvent::Final { text, at, decode, audio, .. } => eprintln!(
                "[{}] FINAL ({} ms decode, {:.1} s audio): {text}",
                rel(*at),
                decode.as_millis(),
                audio.as_secs_f32()
            ),
        }
    }

    /// `ptt`: push-to-talk with these keys; `None` = voice activity detection.
    pub fn listen(file: Option<PathBuf>, ptt: Option<Vec<u16>>, partial_ms: u64, silence_ms: u64, seconds: u64, language: Option<&str>) -> Result<()> {
        let keys = ptt.unwrap_or_default();
        let ptt = !keys.is_empty();
        let label = wingsuit_agent::keys::shortcut_label(&keys);
        let mode = if ptt { Mode::PushToTalk } else { Mode::Vad };
        let mut p = pipeline(mode, partial_ms, silence_ms, language)?;
        #[cfg(target_os = "macos")]
        eprintln!("language: {}", p.language());
        // The names the live agent would have the recognizer expect
        // (WINGSUIT_NO_VOCABULARY=1: without, to compare).
        if p.wants_vocabulary() && std::env::var_os("WINGSUIT_NO_VOCABULARY").is_none() {
            // Window titles only with Accessibility already on (Backend::new
            // would ask for it: no permission dialog for a listening test).
            #[cfg(target_os = "macos")]
            let can_read = wingsuit_macos::permissions::granted(wingsuit_macos::permissions::Permission::Accessibility);
            #[cfg(not(target_os = "macos"))]
            let can_read = true;
            let backend = if can_read { wingsuit_agent::platform::Backend::new().ok() } else { None };
            let v = wingsuit_agent::helpers::vocabulary(backend.as_ref());
            eprintln!("vocabulary: {} names ({}…)", v.len(), v.iter().take(6).cloned().collect::<Vec<_>>().join(", "));
            p.set_vocabulary(&v);
        }
        let origin = Instant::now();
        match file {
            Some(path) => {
                let (samples, speech_end) = load_wav(&path)?;
                eprintln!("playing {} ({:.1} s, speech ends at {:.2} s) as {}", path.display(), samples.len() as f32 / 16000.0, speech_end.as_secs_f32(), if ptt { "push-to-talk" } else { "VAD" });
                let mut events = Vec::new();
                let end = play_file(&mut p, &samples, speech_end, ptt, &mut |e| events.push(e));
                for e in &events {
                    print_event(e, Some(end), origin);
                }
                if let Some(VoiceEvent::Final { at, decode, speech_end: heard_end, .. }) = events.iter().find(|e| matches!(e, VoiceEvent::Final { .. })) {
                    eprintln!("\nend of speech -> final transcript: {} ms (decode {} ms)", at.saturating_duration_since(end).as_millis(), decode.as_millis());
                    // How far the pipeline's own idea of the end is from the file's.
                    let off = if *heard_end >= end { format!("+{}", heard_end.duration_since(end).as_millis()) } else { format!("-{}", end.duration_since(*heard_end).as_millis()) };
                    eprintln!("pipeline's end of speech: end{off} ms");
                }
            }
            None => {
                let mic = wingsuit_voice::mic::start()?;
                eprintln!("mic: {} ({} Hz). {} for {seconds}s…", mic.device, mic.native_rate, if ptt { format!("Hold {label} and speak") } else { "Speak".into() });
                let mut held = false;
                let mut meter = Meter::new();
                while origin.elapsed() < Duration::from_secs(seconds) {
                    let Ok(chunk) = mic.rx.recv_timeout(Duration::from_millis(50)) else { continue };
                    let down = ptt && keys_down(&keys);
                    let status = if !ptt { "listening".into() } else if down { format!("RECORDING ({label} held)") } else { format!("hold {label} to talk") };
                    meter.feed(&chunk, &status);
                    if ptt {
                        if down {
                            held = true;
                            for e in p.push(&chunk) {
                                print_event(&e, None, origin);
                            }
                        } else if held {
                            held = false;
                            let released_at = Some(Instant::now());
                            if let Some(e) = p.end_turn() {
                                print_event(&e, released_at, origin);
                            }
                        }
                    } else {
                        for e in p.push(&chunk) {
                            print_event(&e, None, origin);
                        }
                    }
                }
                eprintln!(
                    "received {:.1} s of audio from the mic ({} driver glitches, harmless unless many)",
                    meter.total as f32 / SAMPLE_RATE as f32,
                    mic.glitches()
                );
            }
        }
        Ok(())
    }

    #[cfg(windows)]
    pub async fn live(file: Option<PathBuf>, keys: &[u16], target: &Target, agent: &AgentArgs) -> Result<()> {
        let provider = agent.provider()?;
        // Start Claude Code / open the connection while the user is still talking.
        let client = reqwest::Client::new();
        provider.prewarm(&client).await;
        let mut p = pipeline(Mode::PushToTalk, 400, 300, agent.config().speech_languages().as_deref())?;
        let origin = Instant::now();

        let (text, speech_end) = match file {
            Some(path) => {
                let (samples, end) = load_wav(&path)?;
                let mut fin = None;
                let at = play_file(&mut p, &samples, end, true, &mut |e| {
                    if let VoiceEvent::Final { text, .. } = &e {
                        fin = Some(text.clone());
                    }
                    print_event(&e, None, origin);
                });
                (fin.unwrap_or_default(), at)
            }
            None => {
                let mic = wingsuit_voice::mic::start()?;
                let label = wingsuit_agent::keys::shortcut_label(keys);
                eprintln!("mic: {}. Hold {label} and say what to do, then release…", mic.device);
                let mut held = false;
                let mut meter = Meter::new();
                loop {
                    let Ok(chunk) = mic.rx.recv_timeout(Duration::from_millis(30)) else { continue };
                    let down = keys_down(keys);
                    meter.feed(&chunk, if down { "RECORDING".into() } else { format!("hold {label} to talk") }.as_str());
                    if down {
                        held = true;
                        for e in p.push(&chunk) {
                            print_event(&e, None, origin);
                        }
                    } else if held {
                        let released = Instant::now();
                        let e = p.end_turn();
                        let text = match &e {
                            Some(VoiceEvent::Final { text, .. }) => text.clone(),
                            _ => String::new(),
                        };
                        if let Some(e) = e {
                            print_event(&e, Some(released), origin);
                        }
                        break (text, released);
                    }
                }
            }
        };
        let t_text = Instant::now();
        eprintln!("[end+{:>4} ms] heard: \"{text}\"", t_text.duration_since(speech_end).as_millis());
        if text.trim().is_empty() {
            anyhow::bail!("didn't catch anything");
        }
        eprintln!("(timeline below is measured from the end of speech)");
        let opts = win::RunOptions::from_args(agent, Some(speech_end));
        win::run(&text, target, provider, opts).await
    }
}

/// `caption-demo`: every state of the caption in turn, as a command goes
/// (or only `only`, held for 6 s).
#[cfg(any(windows, target_os = "macos"))]
fn caption_demo(show: &dyn Fn(&str, wingsuit_core::look::CaptionKind), hide: &dyn Fn(std::time::Duration), only: Option<&str>) -> anyhow::Result<()> {
    use wingsuit_core::look::CaptionKind as K;
    let pause = |ms| std::thread::sleep(std::time::Duration::from_millis(ms));
    let sample = |k: K| match k {
        K::Partial => "open my last invoice and send",
        K::Heard => "Open my last invoice and send it to Marco",
        K::Working => "Opening Mail…",
        K::Asking => "Which Marco: Rossi or Bianchi?",
        K::Confirm => "Send this email to Marco?",
        K::StopHint => "",
        K::Done => "Sent to Marco Rossi",
        K::Failed => "Couldn't find the Send button",
        K::Stopped => "",
    };
    if let Some(name) = only {
        let k = K::parse(name).ok_or_else(|| anyhow::anyhow!("no caption state \"{name}\""))?;
        show(sample(k), k);
        pause(6000);
        return Ok(());
    }
    show("", K::Partial);
    pause(900);
    for p in ["open", "open my", "open my last invoice", "open my last invoice and send"] {
        show(p, K::Partial);
        pause(450);
    }
    for k in [K::Heard, K::Working, K::Asking, K::Confirm, K::StopHint, K::Done, K::Failed, K::Stopped] {
        show(sample(k), k);
        pause(1400);
    }
    hide(std::time::Duration::ZERO);
    pause(500);
    Ok(())
}
