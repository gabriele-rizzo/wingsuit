//! Idle cost of the agent's cursor: starts the overlay, never shows it (no
//! look_at, so the real cursor is never hidden) and prints the process CPU
//! time used over 10 s. Model-free; doesn't touch the mouse or keyboard.
//!
//!     cargo run --release -p wingsuit-windows --example overlay_idle_cpu

#[cfg(windows)]
fn main() -> anyhow::Result<()> {
    use std::time::{Duration, Instant};
    use windows::Win32::Foundation::FILETIME;
    use windows::Win32::System::Threading::{GetCurrentProcess, GetProcessTimes};

    fn cpu() -> Duration {
        let (mut c, mut e, mut k, mut u) = (FILETIME::default(), FILETIME::default(), FILETIME::default(), FILETIME::default());
        unsafe {
            let _ = GetProcessTimes(GetCurrentProcess(), &mut c, &mut e, &mut k, &mut u);
        }
        let t = |f: FILETIME| ((f.dwHighDateTime as u64) << 32 | f.dwLowDateTime as u64) * 100;
        Duration::from_nanos(t(k) + t(u))
    }

    let secs = std::env::args().nth(1).and_then(|s| s.parse().ok()).unwrap_or(10u64);
    let overlay = wingsuit_windows::overlay::Overlay::start()?;
    // Let start-up settle before measuring.
    std::thread::sleep(Duration::from_millis(500));
    let (c0, w0) = (cpu(), Instant::now());
    std::thread::sleep(Duration::from_secs(secs));
    let (used, wall) = (cpu() - c0, w0.elapsed());
    drop(overlay);
    println!("idle overlay: {:.1} ms CPU over {:.1} s ({:.2}% of one core)", used.as_secs_f64() * 1e3, wall.as_secs_f64(), used.as_secs_f64() / wall.as_secs_f64() * 100.0);
    Ok(())
}

#[cfg(not(windows))]
fn main() {}
