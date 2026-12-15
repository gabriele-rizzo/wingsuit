//! `wingsuit` CLI: the latency spike.
//!
//! `wingsuit tree` prints the accessibility snapshot of a window.
//! `wingsuit do "<instruction>"` runs the agent loop and prints a timeline:
//! snapshot time, time to first token, time to first action, total.

mod prompt;

use std::time::Instant;

use anyhow::{Context, Result};
use clap::{Parser, Subcommand, ValueEnum};
use wingsuit_core::ui::RenderOptions;
use wingsuit_core::{Action, parse_line};
use wingsuit_providers::{ChatRequest, ClaudeAgent, Provider, Usage};

#[derive(Parser)]
#[command(name = "wingsuit", version, about = "Voice-driven computer control (latency spike)")]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(clap::Args, Clone)]
struct Target {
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
        /// claude-agent: turn prompt caching back on. Off by default: every step is a
        /// fresh request, so cache writes were paid but never read (measured ~30% cheaper off).
        #[arg(long)]
        cache: bool,
    },
}

#[derive(Clone, Copy, ValueEnum)]
enum ProviderKind {
    /// Your installed Claude Code, signed in with your Claude subscription.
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
    let cli = Cli::parse();
    #[cfg(not(windows))]
    {
        let _ = cli;
        anyhow::bail!("only the Windows backend exists so far");
    }
    #[cfg(windows)]
    match cli.command {
        Command::Tree { target } => win::tree(&target),
        Command::Bench { runs } => win::bench(runs),
        Command::Do { instruction, target, provider, model, base_url, max_steps, dry_run, effort, cache } => {
            let mut provider = build_provider(provider, model, base_url)?;
            if let Provider::ClaudeAgent(agent) = &mut provider {
                agent.effort = Some(effort);
                agent.prompt_caching = cache;
            }
            win::run(&instruction, &target, provider, max_steps, dry_run).await
        }
    }
}

#[cfg(windows)]
mod win {
    use super::*;
    use wingsuit_windows::{Backend, Outcome};

    fn pick_window(backend: &Backend, target: &Target) -> Result<uiautomation::UIElement> {
        if target.delay > 0 {
            eprintln!("Switch to the target window — using the foreground window in {}s…", target.delay);
            std::thread::sleep(std::time::Duration::from_secs(target.delay));
        }
        match &target.window {
            Some(title) => {
                let w = backend.find_window(title)?;
                backend.activate(&w)?;
                Ok(w)
            }
            None => backend.foreground_window(),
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

    fn action_target(a: &Action) -> Option<usize> {
        match a {
            Action::Click(id) | Action::DoubleClick(id) | Action::RightClick(id) | Action::Focus(id) => Some(*id),
            Action::Type { id, .. } | Action::Set { id, .. } => Some(*id),
            _ => None,
        }
    }

    fn short(s: &str, n: usize) -> String {
        let s: String = s.chars().filter(|c| !c.is_control()).collect();
        if s.chars().count() > n { s.chars().take(n - 1).collect::<String>() + "…" } else { s }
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

    pub async fn run(instruction: &str, target: &Target, provider: Provider, max_steps: usize, dry_run: bool) -> Result<()> {
        let backend = Backend::new()?;
        let client = reqwest::Client::builder().pool_idle_timeout(None).build()?;
        let t0 = Instant::now();
        let ms = |t: Instant| t.duration_since(t0).as_millis();

        // Start the model connection / Claude Code process while reading the screen.
        let warm = provider.prewarm(&client);
        let mut window = pick_window(&backend, target)?;
        warm.await;
        eprintln!("model: {}", provider.label());

        let mut log: Vec<String> = Vec::new();
        let mut total = Usage::default();
        let mut first_action_at: Option<Instant> = None;
        let mut first_token_at: Option<Instant> = None;
        let mut finished = false;

        for step in 1..=max_steps {
            let t_snap = Instant::now();
            if !dry_run {
                let _ = backend.activate(&window);
            }
            let snap = backend.snapshot(&window)?;
            let tree = snap.snapshot.render(RenderOptions::default());
            eprintln!(
                "[{:>5} ms] step {step}: snapshot {} elements, {} chars in {} ms",
                ms(Instant::now()),
                snap.snapshot.node_count,
                tree.len(),
                t_snap.elapsed().as_millis()
            );

            let req = ChatRequest { system: prompt::SYSTEM.into(), user: step_prompt(instruction, &log, &tree), max_tokens: 1024 };
            let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<String>();
            let t_req = Instant::now();
            let stream = provider.stream(&client, &req, tx);

            let consume = async {
                let mut pending = String::new();
                let mut done = false;
                let mut handle_line = |line: &str, done: &mut bool| {
                    let Some(parsed) = parse_line(line) else { return };
                    let at = Instant::now();
                    match parsed {
                        Err(e) => {
                            eprintln!("[{:>5} ms]   ! {line}  ({e})", ms(at));
                            log.push(format!("step {step}: {line} -> invalid ({e})"));
                        }
                        Ok(action) => {
                            first_action_at.get_or_insert(at);
                            let target = action_target(&action).map(|id| backend.describe(&snap, id));
                            let line = match &target {
                                Some(t) => format!("{line}  [{t}]"),
                                None => line.to_string(),
                            };
                            let line = line.as_str();
                            let result = if dry_run {
                                Ok(match &action {
                                    Action::Done(t) => Outcome::Done(t.clone()),
                                    Action::Say(t) => Outcome::Say(t.clone()),
                                    _ => Outcome::Ok,
                                })
                            } else {
                                backend.execute(&snap, &action)
                            };
                            let took = at.elapsed().as_millis();
                            match result {
                                Ok(Outcome::Ok) => {
                                    eprintln!("[{:>5} ms]   > {line}  ({took} ms)", ms(at));
                                    log.push(format!("step {step}: {line} -> ok"));
                                }
                                Ok(Outcome::Say(t)) => {
                                    println!("wingsuit: {t}");
                                    log.push(format!("step {step}: said {t}"));
                                }
                                Ok(Outcome::Done(t)) => {
                                    *done = true;
                                    eprintln!("[{:>5} ms]   done {t}", ms(at));
                                }
                                Err(e) => {
                                    eprintln!("[{:>5} ms]   x {line}  ({e:#})", ms(at));
                                    log.push(format!("step {step}: {line} -> FAILED: {e:#}"));
                                }
                            }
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
            // Follow focus into dialogs/new windows the target app opened, but never
            // into another app (e.g. the terminal that launched us).
            if let Ok(fg) = backend.foreground_window()
                && backend.same_process(&fg, &window)
            {
                window = fg;
            }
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
