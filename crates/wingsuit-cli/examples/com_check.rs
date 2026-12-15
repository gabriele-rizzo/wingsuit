//! Regression check: microphone + UI Automation in one process (they used to
//! clash over COM threading). Run: cargo run --release --example com_check
fn main() -> anyhow::Result<()> {
    #[cfg(windows)]
    {
        let mic = wingsuit_voice::mic::start()?;
        let chunk = mic.rx.recv_timeout(std::time::Duration::from_secs(2))?;
        println!("mic ok: {} ({} samples in first chunk)", mic.device, chunk.len());
        let backend = wingsuit_windows::Backend::new()?;
        let window = backend.foreground_window()?;
        let snap = backend.snapshot(&window)?;
        println!("ui automation ok: {} elements", snap.snapshot.node_count);
        let _watch = wingsuit_windows::events::Watcher::start(&window)?;
        println!("events ok");
    }
    Ok(())
}
