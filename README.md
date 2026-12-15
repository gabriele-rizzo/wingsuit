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

# Carry out an instruction (needs ANTHROPIC_API_KEY)
.\target\release\wingsuit.exe do "compute 12 times 7" --window Calculator

# Other providers
.\target\release\wingsuit.exe do "..." --provider ollama --model qwen3:8b
.\target\release\wingsuit.exe do "..." --provider openrouter --model <id>
```

`do` prints a timeline: snapshot time, time to first token, time to first
action and total. `--dry-run` prints actions without executing them.

## Layout

| Crate | Purpose |
|---|---|
| `wingsuit-core` | Snapshot model, prompt rendering, the line-based action language |
| `wingsuit-windows` | UI Automation snapshot (one cached call) and action execution |
| `wingsuit-providers` | Streaming backends: Anthropic, any OpenAI-compatible server |
| `wingsuit-cli` | The `wingsuit` binary |

## Roadmap

1. **Spike (now):** pass = median speech-to-first-action under 1.5 s on 20
   scripted tasks.
2. **Voice:** push-to-talk, Silero VAD, local streaming speech recognition
   (Parakeet v3 via sherpa-onnx; model downloaded on first run), eager
   end-of-turn.
3. **Overlay app:** Tauri 2 tray app with a click-through overlay showing what
   the agent is about to do; moving the mouse takes control back.
4. **Subscription backends:** a "Claude Agent" backend that drives the user's own
   installed Claude Code (signed in through Anthropic's flow; Wingsuit never sees
   the token), Sign in with ChatGPT, GitHub Copilot SDK.
5. **macOS backend:** ScreenCaptureKit, AXUIElement, CGEvent.
6. **Linux backend:** portals + PipeWire, AT-SPI, libei.

## License

Dual-licensed under [MIT](LICENSE-MIT) or [Apache-2.0](LICENSE-APACHE), at your option.
