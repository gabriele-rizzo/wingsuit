# Wingsuit — notes for contributors and coding agents

- Rust workspace, edition 2024. Run `cargo test --workspace` and `cargo clippy --all-targets --workspace` before committing; both must be clean (on Windows and macOS: `wingsuit-app` builds on both).
- Check the Windows code from a Mac with `cargo clippy --all-targets --target x86_64-pc-windows-gnu` (type-checks; can't link or run).
- Platform code lives only in `wingsuit-<os>` crates. `wingsuit-core` and `wingsuit-providers` stay platform-independent. The app's own OS glue (single instance, opening files, recording a shortcut, tray colour, UI words) is in `crates/wingsuit-app/src/platform/{windows,macos}.rs` behind one set of names; keep both in step.
- The engine reaches the OS only through `crates/wingsuit-agent/src/platform.rs`. `wingsuit-macos` mirrors `wingsuit-windows` (`Backend`, `Window`, `WindowSnapshot`, `apps`, `caption`, `events`, `glow`, `overlay`, `stop`, `vision`, `keys_down`); change both together. Backends map roles to the shared names (Button, Edit, MenuItem…).
- The desktop app must look and behave the same on Windows and macOS (same pages, menu, glow, caption, texts apart from words like tray/menu bar). macOS extras: the Access step (permissions) and Apple's recognizer instead of the Parakeet download.
- macOS app bundle: `scripts/bundle-macos.sh` builds `Wingsuit.app` (release, `crates/wingsuit-app/Info.plist`, icon from `wingsuit-app --write-iconset`, ad-hoc signature; `--install` copies it to ~/Applications). Permissions attach to the bundle; an ad-hoc build asks again after each rebuild. The bare binary embeds the same Info.plist (build.rs).
- macOS input: keys and text are posted to the target app's process, never globally; mouse input only when that app is in front.
- Eval suites: `evals/tasks.toml` (Windows) and `evals/tasks-macos.toml`. Take check names from the real app (`wingsuit tree`), not from memory. Evals drive the real desktop: never run them while someone is using the machine.
- The model talks in the line-based action language (`crates/wingsuit-core/src/action.rs`). Change the parser, the system prompt (`crates/wingsuit-agent/src/prompt.rs`) and the executor together.
- Never send secret/password field contents to a provider. Never read, store or forward Claude.ai/ChatGPT session tokens; subscription backends must go through the provider's own client and sign-in flow.
- Don't call any feature "Claude Code" (Anthropic branding rules); use "Claude Agent".
- Latency is a feature: every change to the agent loop should keep or improve the `wingsuit do` timeline.
- The overlay hides the system cursor via SetSystemCursor. Any code path that can exit while it is hidden must restore it (overlay::restore_system_cursor); keep the Drop, panic-hook and Ctrl+C restores intact.
- Element targets are name + id; Snapshot::resolve trusts the name. Keep prompt, parser (action.rs) and resolver (ui.rs) consistent.
