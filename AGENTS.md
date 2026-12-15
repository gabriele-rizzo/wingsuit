# Wingsuit — notes for contributors and coding agents

- Rust workspace, edition 2024. Run `cargo test` and `cargo clippy --all-targets` before committing; both must be clean.
- Platform code lives only in `wingsuit-<os>` crates. `wingsuit-core` and `wingsuit-providers` stay platform-independent.
- The model talks in the line-based action language (`crates/wingsuit-core/src/action.rs`). Change the parser, the system prompt (`crates/wingsuit-cli/src/prompt.rs`) and the executor together.
- Never send secret/password field contents to a provider. Never read, store or forward Claude.ai/ChatGPT session tokens; subscription backends must go through the provider's own client and sign-in flow.
- Don't call any feature "Claude Code" (Anthropic branding rules); use "Claude Agent".
- Latency is a feature: every change to the agent loop should keep or improve the `wingsuit do` timeline.
- The overlay hides the system cursor via SetSystemCursor. Any code path that can exit while it is hidden must restore it (overlay::restore_system_cursor); keep the Drop, panic-hook and Ctrl+C restores intact.
- Element targets are name + id; Snapshot::resolve trusts the name. Keep prompt, parser (action.rs) and resolver (ui.rs) consistent.
