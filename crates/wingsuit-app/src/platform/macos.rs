//! macOS: wingsuit-macos, plus a little of Unix and Launch Services.

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

pub use wingsuit_macos::{apps, caption, glow, permissions, stop};

/// What the UI calls things here.
pub mod words {
    pub const TRAY: &str = "menu bar";
    pub const COMPUTER: &str = "Mac";
    /// Where the menu-bar item is.
    pub const TRAY_WHERE: &str = "at the top right";
    /// Something to say on the "Try it" step.
    pub const TRY_SAYING: &str = "\"open Safari\" or \"press clear\" in Calculator";
    /// The back button's shortcut, as told to screen readers.
    pub const BACK_SHORTCUT: &str = "Meta+[";
    /// The Return key on a key cap.
    pub const RETURN: &str = "\u{21b5}";
}

/// The window's back and next buttons, in Liquid Glass (macOS 26+; older
/// macOS: None, and the app draws its own).
pub mod nav {
    pub use wingsuit_macos::glass::{Press, take_press};

    pub struct Nav(wingsuit_macos::glass::Nav);

    impl Nav {
        pub fn attach(window: &gpui_kit::Window) -> Option<Nav> {
            // (Development: WINGSUIT_NO_GLASS=1 shows the buttons Windows gets.)
            if std::env::var_os("WINGSUIT_NO_GLASS").is_some() {
                return None;
            }
            use raw_window_handle::{HasWindowHandle, RawWindowHandle};
            let handle = HasWindowHandle::window_handle(window).ok()?;
            match handle.as_raw() {
                // (The window's own view, alive as long as the window.)
                RawWindowHandle::AppKit(h) => unsafe { wingsuit_macos::glass::Nav::attach(h.ns_view.as_ptr()) }.map(Nav),
                _ => None,
            }
        }

        /// Development: to the front ("front") or a real click ("back", "next").
        pub fn send_test_input(&self, what: &str) {
            self.0.send_test_input(what);
        }

        /// The left button's SF Symbol (None hides it); next: (label, key,
        /// enabled), None hides it.
        pub fn set(&self, left: Option<&str>, next: Option<(&str, Option<&str>, bool)>) {
            self.0.set(left, next);
        }
    }
}

/// Idle and paused menu-bar icons are template images (macOS tints them for
/// the menu bar); the coloured states are drawn against its appearance.
pub const TEMPLATE_ICONS: bool = true;
/// A menu-bar item opens its menu on a left click too ("Open Wingsuit" is in it).
pub const MENU_ON_LEFT_CLICK: bool = true;

/// First thing in `main`.
pub fn init() {
    // The agent cursor, glow and caption are drawn by this same executable
    // started as the overlay host.
    wingsuit_macos::overlay::run_host_if_requested();
    // ...or the speech recognizer for a second language: before
    // become_responsible, so it stays under the app's speech permission.
    wingsuit_macos::speech::run_host_if_requested();
    // Started from a terminal (development): macOS would ask the terminal for
    // the speech permission and kill us. Launched from Finder or the Dock,
    // launchd is the parent and the app is already responsible for itself.
    if unsafe { libc::getppid() } != 1 {
        wingsuit_macos::speech::become_responsible();
    }
    find_claude();
}

/// The window was opened or brought back: a Dock icon while it's open, and
/// to the front (an accessory app isn't activated by showing a window).
pub fn window_shown(cx: &mut gpui_kit::App) {
    cx.set_activation_policy(gpui_kit::ActivationPolicy::Regular);
    cx.activate(true);
}

/// Cmd+Q quits like the menu-bar item's "Quit Wingsuit": an accessory app
/// has no menu of its own, so nothing else handles the key. The app menu
/// (shown while the window is open) carries the same item.
/// Cmd+W closes the window (Wingsuit keeps running in the menu bar).
///
/// The menu-bar menu's Quit shows the same shortcut (it works while the menu is open).
pub fn quit_shortcut() -> Option<tray_icon::menu::accelerator::Accelerator> {
    use tray_icon::menu::accelerator::{Accelerator, Code, Modifiers};
    Some(Accelerator::new(Modifiers::META, Code::KeyQ))
}

pub fn bind_keys(cx: &mut gpui_kit::App, quit: impl gpui_kit::Action + Clone, close: impl gpui_kit::Action + Clone) {
    cx.bind_keys([gpui_kit::KeyBinding::new("cmd-q", quit.clone(), None), gpui_kit::KeyBinding::new("cmd-w", close.clone(), None)]);
    cx.set_menus([gpui_kit::Menu::new("Wingsuit").items([gpui_kit::MenuItem::action("Close Window", close), gpui_kit::MenuItem::action("Quit", quit)])]);
}

/// The window was closed: back to just the menu-bar item.
pub fn window_hidden(cx: &mut gpui_kit::App) {
    cx.set_activation_policy(gpui_kit::ActivationPolicy::Accessory);
}

fn in_path(name: &str) -> bool {
    std::env::var_os("PATH").is_some_and(|p| std::env::split_paths(&p).any(|d| d.join(name).is_file()))
}

/// Apps opened from Finder get launchd's bare PATH, without the folders
/// `claude` is installed in. Take the user's login-shell PATH, plus the
/// usual install folders, so `claude` is found like in a terminal.
fn find_claude() {
    if in_path("claude") {
        return;
    }
    let home = std::env::var_os("HOME").map(PathBuf::from).unwrap_or_default();
    let mut dirs: Vec<PathBuf> = std::env::var_os("PATH").map(|p| std::env::split_paths(&p).collect()).unwrap_or_default();
    dirs.extend(login_shell_path());
    dirs.extend([home.join(".local/bin"), home.join(".claude/local"), "/opt/homebrew/bin".into(), "/usr/local/bin".into()]);
    let mut unique: Vec<PathBuf> = Vec::new();
    for d in dirs {
        if !d.as_os_str().is_empty() && !unique.contains(&d) {
            unique.push(d);
        }
    }
    if let Ok(path) = std::env::join_paths(unique) {
        // Safety: called first thing in main, before any other thread exists.
        unsafe { std::env::set_var("PATH", path) };
    }
}

/// PATH as the user's interactive login shell sets it (3 s at most).
fn login_shell_path() -> Vec<PathBuf> {
    use std::io::Read;
    use std::process::{Command, Stdio};
    const MARK: &str = "__WINGSUIT_PATH__";
    let shell = std::env::var("SHELL").unwrap_or_else(|_| "/bin/zsh".into());
    let Ok(mut child) = Command::new(shell)
        .args(["-ilc", &format!("printf '\\n{MARK}%s\\n' \"$PATH\"")])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
    else {
        return Vec::new();
    };
    let Some(mut out) = child.stdout.take() else { return Vec::new() };
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let mut s = String::new();
        let _ = out.read_to_string(&mut s);
        let _ = tx.send(s);
    });
    let text = rx.recv_timeout(Duration::from_secs(3)).unwrap_or_default();
    let _ = child.kill();
    let _ = child.wait();
    text.lines().find_map(|l| l.strip_prefix(MARK)).map(|p| std::env::split_paths(p).collect()).unwrap_or_default()
}

/// `claude` with these arguments.
pub fn claude_command() -> std::process::Command {
    std::process::Command::new("claude")
}

/// Opens Terminal running `claude auth login` (the user signs in there).
/// A .command file opens in Terminal without asking for Automation access.
pub fn open_claude_login() {
    use std::os::unix::fs::PermissionsExt;
    let script = std::env::temp_dir().join("wingsuit-claude-login.command");
    let body = "#!/bin/zsh -l\nclear\necho 'Sign in to Claude for Wingsuit'\nclaude auth login\n";
    if std::fs::write(&script, body).is_ok() {
        let _ = std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755));
        let _ = std::process::Command::new("open").args(["-a", "Terminal"]).arg(&script).spawn();
    }
}

/// Open a text file (the log) in the default text editor.
pub fn open_file(path: &Path) {
    let _ = std::process::Command::new("open").arg("-t").arg(path).spawn();
}

/// Show a folder in Finder.
pub fn open_folder(path: &Path) {
    let _ = std::process::Command::new("open").arg(path).spawn();
}

/// Windows virtual-key codes a shortcut can be recorded with here (sided
/// modifiers, letters, digits, F1-F12, Space, Tab, Return, Esc), each with
/// its macOS key code.
fn recordable() -> impl Iterator<Item = (u16, u16)> {
    (0x08u16..=0xFE)
        .filter(|vk| !matches!(vk, 0x10..=0x12)) // generic Shift/Ctrl/Alt: keep left/right ones
        .filter_map(|vk| wingsuit_macos::input::vk_to_keycode(vk).map(|code| (vk, code)))
}

/// Record a shortcut: waits for keys to be pressed, returns the largest set
/// held at once after all are released (or after a timeout).
pub fn record_shortcut(timeout: Duration) -> Vec<u16> {
    let start = Instant::now();
    let mut best: Vec<u16> = Vec::new();
    let mut seen_any = false;
    // Ignore keys already held when recording starts (e.g. the mouse button).
    std::thread::sleep(Duration::from_millis(200));
    while start.elapsed() < timeout {
        let held: Vec<u16> = recordable().filter(|(_, code)| wingsuit_macos::input::key_held(*code)).map(|(vk, _)| vk).collect();
        if !held.is_empty() {
            seen_any = true;
            if held.len() >= best.len() {
                best = held;
            }
        } else if seen_any {
            break;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    best
}

pub mod access {
    //! The permissions Wingsuit can't work without. macOS takes them back when
    //! the app changes (an update, or every rebuild of an ad-hoc signed
    //! bundle), so the app checks them at start and while it runs.

    use super::permissions::{self, Permission};

    /// Without these Wingsuit can't hear or act: listening waits for them.
    pub const BLOCKING: &[Permission] = &[Permission::Accessibility, Permission::Microphone, Permission::SpeechRecognition];
    /// Asked for again with them, but Wingsuit works without it (no screenshots).
    pub const WANTED: &[Permission] = &[Permission::ScreenRecording];

    /// The UI's name for `p`.
    pub fn name(p: Permission) -> &'static str {
        match p {
            Permission::Accessibility => "Accessibility",
            Permission::ScreenRecording => "Screen Recording",
            Permission::InputMonitoring => "Input Monitoring",
            Permission::Microphone => "Microphone",
            Permission::SpeechRecognition => "Speech Recognition",
        }
    }

    /// The blocking permissions that are off, by name.
    pub fn blocking() -> Vec<&'static str> {
        BLOCKING.iter().filter(|p| !permissions::granted(**p)).map(|p| name(*p)).collect()
    }

    /// The wanted-but-optional permissions that are off, by name.
    pub fn wanted() -> Vec<&'static str> {
        WANTED.iter().filter(|p| !permissions::granted(**p)).map(|p| name(*p)).collect()
    }
}

/// The menu bar's colour, from the system appearance.
pub fn bar_color() -> (u8, u8, u8) {
    if permissions::dark_mode() { (36, 36, 38) } else { (246, 246, 246) }
}

pub mod instance {
    //! One Wingsuit at a time. Two would mean two menu-bar items, two
    //! microphone listeners and two agents acting on the same "Hey Wingsuit".
    //! Launch Services already keeps one copy of the app bundle running (and
    //! tells it to reopen: `on_reopen` in main.rs); this also covers the bare
    //! binary and a second copy of the bundle. A second launch asks the
    //! running one to open its window, then exits.

    use std::io::Write;
    use std::os::fd::AsRawFd;
    use std::os::unix::net::{UnixListener, UnixStream};

    /// Held by the running instance: the lock, and the socket a second launch knocks on.
    pub struct Instance {
        _lock: std::fs::File,
        listener: UnixListener,
    }

    /// `Some` for the first instance; `None` if one is already running (it
    /// has been asked to show its window) or the lock can't be set up.
    pub fn claim() -> Option<Instance> {
        let dir = wingsuit_agent::settings::dir();
        let _ = std::fs::create_dir_all(&dir);
        let sock = dir.join("app.sock");
        let lock = std::fs::OpenOptions::new().create(true).truncate(false).write(true).open(dir.join("app.lock")).ok()?;
        if unsafe { libc::flock(lock.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0 {
            if let Ok(mut s) = UnixStream::connect(&sock) {
                let _ = s.write_all(b"open\n");
            }
            return None;
        }
        let _ = std::fs::remove_file(&sock);
        let listener = UnixListener::bind(&sock).ok()?;
        listener.set_nonblocking(true).ok()?;
        Some(Instance { _lock: lock, listener })
    }

    impl Instance {
        /// Whether another launch asked for the window since the last call.
        pub fn open_requested(&self) -> bool {
            let mut asked = false;
            while self.listener.accept().is_ok() {
                asked = true;
            }
            asked
        }
    }
}
