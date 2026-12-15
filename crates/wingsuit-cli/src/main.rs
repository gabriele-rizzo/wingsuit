//! `wingsuit` CLI: the latency spike.
//!
//! `wingsuit tree` prints the accessibility snapshot of a window.
//! `wingsuit do "<instruction>"` runs the agent loop and prints a timeline:
//! snapshot time, time to first token, time to first action, total.

mod prompt;

use std::time::Instant;

use anyhow::{Context, Result, bail};
use clap::{Parser, Subcommand, ValueEnum};
use wingsuit_core::ui::RenderOptions;
use wingsuit_core::{Action, parse_line};
use wingsuit_providers::{ChatRequest, Message, Provider, Role};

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
    /// Carry out an instruction in the target window.
    Do {
        instruction: String,
        #[command(flatten)]
        target: Target,
        #[arg(long, value_enum, default_value_t = ProviderKind::Anthropic)]
        provider: ProviderKind,
        /// Model id. Defaults to claude-haiku-5-5 for anthropic; required otherwise.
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
    },
}

#[derive(Clone, Copy, ValueEnum)]
enum ProviderKind {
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
        bail!("only the Windows backend exists so far");
    }
    #[cfg(windows)]
    match cli.command {
        Command::Tree { target } => win::tree(&target),
        Command::Do { instruction, target, provider, model, base_url, max_steps, dry_run } => {
            let provider = build_provider(provider, model, base_url)?;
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

    pub async fn run(instruction: &str, target: &Target, provider: Provider, max_steps: usize, dry_run: bool) -> Result<()> {
        let backend = Backend::new()?;
        let client = reqwest::Client::builder().pool_idle_timeout(None).build()?;
        let mut window = pick_window(&backend, target)?;

        // Warm the TLS connection while we read the screen.
        let warm = {
            let client = client.clone();
            let url = match &provider {
                Provider::Anthropic { .. } => "https://api.anthropic.com/".to_string(),
                Provider::OpenAiCompatible { base_url, .. } => base_url.clone(),
            };
            tokio::spawn(async move {
                let _ = client.head(url).send().await;
            })
        };

        let t0 = Instant::now();
        let ms = |t: Instant| t.duration_since(t0).as_millis();
        let mut messages: Vec<Message> = Vec::new();
        let mut first_action_at: Option<Instant> = None;
        let mut first_token_at: Option<Instant> = None;
        eprintln!("model: {}", provider.label());

        for step in 1..=max_steps {
            let t_snap = Instant::now();
            let snap = backend.snapshot(&window)?;
            let tree = snap.snapshot.render(RenderOptions::default());
            eprintln!(
                "[{:>5} ms] step {step}: snapshot {} elements in {} ms",
                ms(Instant::now()),
                snap.snapshot.node_count,
                t_snap.elapsed().as_millis()
            );
            let user = if step == 1 {
                format!("{tree}\nInstruction: {instruction}")
            } else {
                format!("Done so far. New snapshot:\n{tree}\nContinue the instruction \"{instruction}\", or reply done if it is complete.")
            };
            messages.push(Message { role: Role::User, content: user });
            if step == 1 {
                let _ = warm.is_finished();
            }

            let req = ChatRequest { system: prompt::SYSTEM.into(), messages: messages.clone(), max_tokens: 1024 };
            let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<String>();
            let t_req = Instant::now();
            let stream = provider.stream(&client, &req, tx);

            let consume = async {
                let mut reply = String::new();
                let mut pending = String::new();
                let mut finished = false;
                let mut handle_line = |line: &str, finished: &mut bool| {
                    let Some(parsed) = parse_line(line) else { return };
                    let at = Instant::now();
                    match parsed {
                        Err(e) => eprintln!("[{:>5} ms]   ! {line}  ({e})", ms(at)),
                        Ok(action) => {
                            first_action_at.get_or_insert(at);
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
                                Ok(Outcome::Ok) => eprintln!("[{:>5} ms]   > {line}  ({took} ms)", ms(at)),
                                Ok(Outcome::Say(t)) => println!("wingsuit: {t}"),
                                Ok(Outcome::Done(t)) => {
                                    *finished = true;
                                    eprintln!("[{:>5} ms]   done {t}", ms(at));
                                }
                                Err(e) => eprintln!("[{:>5} ms]   x {line}  ({e:#})", ms(at)),
                            }
                        }
                    }
                };
                while let Some(chunk) = rx.recv().await {
                    if first_token_at.is_none() {
                        first_token_at = Some(Instant::now());
                        eprintln!("[{:>5} ms]   first token after {} ms", ms(Instant::now()), t_req.elapsed().as_millis());
                    }
                    reply.push_str(&chunk);
                    pending.push_str(&chunk);
                    while let Some(pos) = pending.find('\n') {
                        let line: String = pending.drain(..=pos).collect();
                        handle_line(line.trim(), &mut finished);
                    }
                }
                if !pending.trim().is_empty() {
                    handle_line(pending.trim(), &mut finished);
                }
                (reply, finished)
            };

            let (streamed, (reply, finished)) = tokio::join!(stream, consume);
            streamed?;
            messages.push(Message { role: Role::Assistant, content: reply });
            if finished {
                break;
            }
            if step == max_steps {
                eprintln!("stopped after {max_steps} steps");
            }
            // Follow focus into dialogs/new windows opened by the last actions.
            if let Ok(fg) = backend.foreground_window() {
                window = fg;
            }
        }

        eprintln!("\n--- timeline ---");
        if let Some(t) = first_token_at {
            eprintln!("first token:  {} ms", ms(t));
        }
        if let Some(t) = first_action_at {
            eprintln!("first action: {} ms", ms(t));
        } else {
            bail!("the model produced no actions");
        }
        eprintln!("total:        {} ms", t0.elapsed().as_millis());
        Ok(())
    }
}
