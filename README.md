# Wingsuit

Open-source, voice-driven computer control. Talk to your computer and watch it
click, type and navigate in near real time, with the AI provider of your choice
(including local models) and with privacy as a default, not an option.

> **Status: latency spike.** A Windows CLI that reads the active window's
> accessibility tree, asks a model what to do, and executes each action the
> moment its line streams in. No voice or UI yet.

## Why

Real-time computer-use agents exist (OpenAI's Skydive), but they are tied to one
vendor, one OS and one subscription. Wingsuit aims for:

- **Any provider:** your own API keys, local models (Ollama, LM Studio), and
  official "use your subscription" routes where providers allow them.
- **Every desktop:** Windows first, then macOS, then Linux. One Rust codebase
  with a native backend per OS.
- **Speed through design:** read the accessibility tree as text instead of
  screenshots, stream actions and run them as they arrive, use small fast models
  for execution.
- **Privacy:** password fields are never sent; speech recognition runs locally.

## Try the spike (Windows)

```powershell
cargo build --release

# What the model sees: the accessibility tree of a window
.\target\release\wingsuit.exe tree --window Calculator

# Snapshot speed and size for every open window (no model calls)
.\target\release\wingsuit.exe bench

# See the agent cursor tour a window (no model calls)
.\target\release\wingsuit.exe demo --window Calculator

# Voice: download the on-device speech models once (~490 MB)
.\target\release\wingsuit.exe voice setup

# Hold Right Ctrl, say what to do, release: transcribed locally, then carried out
.\target\release\wingsuit.exe live --window Calculator

# Speech-to-text only, with timings (add --ptt for push-to-talk)
.\target\release\wingsuit.exe listen

# Live UI changes as text, and one-off actions without a model
.\target\release\wingsuit.exe watch --window Calculator --seconds 10
.\target\release\wingsuit.exe act "click Clear" --window Calculator

# Carry out an instruction with your Claude subscription (default backend)
.\target\release\wingsuit.exe do "compute 12 times 7" --window Calculator

# Other backends
.\target\release\wingsuit.exe do "..." --provider anthropic            # ANTHROPIC_API_KEY
.\target\release\wingsuit.exe do "..." --provider ollama --model qwen3:8b
.\target\release\wingsuit.exe do "..." --provider openrouter --model <id>
```

`do` prints a timeline (snapshot time, first token, first action, total) and
the real token usage reported by the provider, plus your plan utilisation on
the Claude subscription backend. `--dry-run` prints actions without executing.

### Using your Claude subscription

The default `claude-agent` backend drives **your own installed Claude Code**
(the official, unmodified `claude` binary), the same way OpenCode and Zed do.
Sign in once with `claude auth login`; Wingsuit never sees your credentials.
It runs Claude Code headless with no tools, MCP servers, plugins or project
files, keeps one process pre-started so startup doesn't add latency, and sends
each step as a fresh single request. Usage counts against your Claude plan
(Anthropic may bill third-party-app usage as extra usage; the plan line in the
timeline shows when that happens).

Measured on Windows 11 with `haiku`: first action 1.1-1.4 s after the command,
~1.8-2.4k input tokens per step.

### Voice and live screen events (measured, Windows 11, CPU only)

| Stage | Latency |
|---|---|
| Speech-to-text decode (Parakeet v3 int8, 1.5-2.3 s of speech) | 60-136 ms |
| End of speech -> final transcript, push-to-talk | ~190-265 ms |
| End of speech -> final transcript, VAD (300 ms silence) | ~500 ms |
| UI action -> matching UI Automation event | 7-20 ms |
| Model-free action (snapshot + resolve + click) | ~27 ms |
| End of speech -> first action, reflex layer (no model) | 207-272 ms |
| End of speech -> first agent action (claude-agent/haiku) | ~1.46 s |

Speech never leaves the machine. Parakeet v3 covers 25 European languages
including Italian.

## Eval

`wingsuit eval` runs a fixed suite of everyday tasks
([`evals/tasks.toml`](evals/tasks.toml): Calculator, Notepad, File Explorer,
Settings, Edge, one cross-app task) through the same engine as `live`, checks
the screen afterwards and prints pass/fail, time to first action, total time,
steps, tokens and cost per task. Results are written to
`evals/results/<time>.json` after every task.

```powershell
wingsuit eval --list                       # the tasks
wingsuit eval                              # typed: times start when the instruction is given
wingsuit eval --voice                      # spoken (Windows' voice if no recording): the spike number
wingsuit eval --runs 3 --label baseline    # medians over 3 runs
wingsuit eval --compare evals\results\<baseline>.json
wingsuit eval --only calc,notepad --tag fast
wingsuit eval --memory fresh --runs 2      # what app memory buys on the second run
```

It drives real apps: it opens new Notepad and Edge tabs and resets Calculator,
but saves, deletes and changes nothing else. Don't touch the mouse while it
runs; Esc stops the current task. Memory is off by default so runs are
comparable, and confirmations or questions count as failures (nobody answers).

## Desktop app

`wingsuit-app` (GPUI + gpui-component, dark UI):

- **Onboarding** (first launch): Welcome -> Claude (checks Claude Code is
  installed and signed in, opens `claude auth login` if not) -> Microphone
  (live level) -> Speech (one-time Parakeet download with progress) ->
  Activation (record a push-to-talk shortcut, toggle "Hey Wingsuit") -> Try
  it -> Done.
- **Tray:** after onboarding the app lives in the tray (white dot): Open,
  Pause/Resume listening, Quit; closing the window keeps it listening.
- **Home:** live status (listening / heard / last action / question), push-to-
  talk shortcut, wake word, safety switches, recent activity.
- **Activation glow:** dithered, iridescent halftone dots sweep in from the
  screen edges when Wingsuit starts listening, breathe while you talk,
  shimmer while it works (`wingsuit glow-demo` shows it).
- Settings live in `%APPDATA%\wingsuit\settings.json`.

## Layout

| Crate | Purpose |
|---|---|
| `wingsuit-core` | Snapshot model, prompt rendering, the line-based action language |
| `wingsuit-windows` | UI Automation snapshot (one cached call), action execution, live UI events, agent cursor overlay |
| `wingsuit-providers` | Streaming backends with usage reporting: Claude Agent (your subscription), Anthropic API, any OpenAI-compatible server |
| `wingsuit-voice` | Microphone capture, Silero VAD, Parakeet speech-to-text (sherpa-onnx, statically linked), model download |
| `wingsuit-agent` | The engine shared by CLI and app: reflex layer, fast/smart brains, voice runtime, wake word, events |
| `wingsuit-app` | Desktop app: onboarding, settings, tray (GPUI) |
| `wingsuit-cli` | The `wingsuit` binary |

## Roadmap

1. **Spike (now):** pass = median speech-to-first-action under 1.5 s on 20
   scripted tasks.
2. **Voice (in):** push-to-talk + VAD, local streaming Parakeet, live UI events. Next: event bus feeding a persistent model session, reflex layer for simple commands, acting on partial transcripts.
3. **Overlay app:** Tauri 2 tray app with a click-through overlay showing what
   the agent is about to do; moving the mouse takes control back.
4. **More subscription backends:** Sign in with ChatGPT, GitHub Copilot SDK
   (Claude Agent is already in).
5. **macOS backend:** ScreenCaptureKit, AXUIElement, CGEvent.
6. **Linux backend:** portals + PipeWire, AT-SPI, libei.

## License

Dual-licensed under [MIT](LICENSE-MIT) or [Apache-2.0](LICENSE-APACHE), at your option.
