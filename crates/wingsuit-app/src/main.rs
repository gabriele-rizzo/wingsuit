//! Wingsuit desktop app.
//!
//! Open it once: onboarding checks the Claude Agent sign-in, the permissions
//! (macOS), the microphone and speech recognition, and lets you pick a
//! push-to-talk shortcut and the "Hey Wingsuit" wake word. After that
//! Wingsuit lives in the tray (macOS: the menu bar): closing the window keeps
//! it listening, and the tray menu opens the settings again.
//!
//! Windows and macOS share all of this; what differs is in [`platform`].

#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod art;
mod checks;
mod logo;
mod platform;
mod service;
mod settings;
mod tray;

use std::sync::{Arc, Mutex};
use std::time::Duration;

use gpui_kit::component::button::{Button, ButtonVariants};
use gpui_kit::component::progress::Progress;
use gpui_kit::component::switch::Switch;
use gpui_kit::component::theme::{Theme, ThemeMode};
use gpui_kit::component::TitleBar;
use gpui_kit::base::Disableable;
use gpui_kit::*;

use checks::{Claude, MicMeter};
#[cfg(not(target_os = "macos"))]
use checks::Download;
#[cfg(target_os = "macos")]
use checks::SpeechCheck;
use platform::{instance, words};
use service::{Service, State};
use settings::AppSettings;

/// App-wide state that outlives the window (it keeps running in the tray).
struct Shared {
    settings: AppSettings,
    service: Service,
    tray: Option<tray::Tray>,
    paused: bool,
    window: Option<AnyWindowHandle>,
    /// `--preview <page>` (development): open on this page, no service, no tray.
    preview: Option<Page>,
    /// The single-instance lock (none in preview).
    instance: Option<instance::Instance>,
    /// macOS took permissions back (an update or a rebuild): the window shows
    /// what to turn on again, and listening waits for it.
    access: Access,
}

/// Permissions after onboarding: what's off, and whether the "needs access
/// again" page is up.
#[derive(Default)]
struct Access {
    /// Required and off (Accessibility, Microphone, Speech Recognition):
    /// nothing works without them.
    blocking: Vec<&'static str>,
    /// Asked for with them, optional (Screen Recording).
    wanted: Vec<&'static str>,
    /// The page is up (until everything is on, or the user goes on without
    /// the optional ones).
    page: bool,
    checked: Option<std::time::Instant>,
}

/// `--preview home` or `--preview 0`..`7` (an onboarding step).
fn preview_arg() -> Option<Page> {
    let args: Vec<String> = std::env::args().collect();
    let i = args.iter().position(|a| a == "--preview")?;
    match args.get(i + 1).map(String::as_str) {
        Some("home") | None => Some(Page::Home),
        Some(n) => n.parse::<usize>().ok().map(|s| Page::Onboarding(s.min(STEPS.len() - 1))),
    }
}

impl Global for Shared {}

actions!(wingsuit, [
    /// Quit Wingsuit (macOS: Cmd+Q and the app menu), like the tray's Quit.
    Quit,
    /// Close the window (Cmd+W / Ctrl+W), like its close button: Wingsuit
    /// keeps running in the tray.
    CloseWindow
]);

/// Close the main window, if it's open.
fn close_window(cx: &mut App) {
    if let Some(w) = cx.global::<Shared>().window {
        let _ = w.update(cx, |_, window, _| window.remove_window());
    }
}

/// Stop listening, then end the app: the tray's "Quit Wingsuit" and Cmd+Q.
fn quit_app(cx: &mut App) {
    if cx.global::<Shared>().preview.is_none() {
        service::append_log("quit");
    }
    cx.global_mut::<Shared>().service.stop();
    cx.quit();
}

fn main() {
    // Packaging: write the app icon's PNGs and exit (no window).
    let args: Vec<String> = std::env::args().collect();
    if args.get(1).map(String::as_str) == Some("--write-iconset") {
        let dir = args.get(2).map(std::path::PathBuf::from).unwrap_or_else(|| "Wingsuit.iconset".into());
        if let Err(e) = art::write_iconset(&dir) {
            eprintln!("{e:#}");
            std::process::exit(1);
        }
        return;
    }
    platform::init();
    // Already running: it opens its window, this launch ends here.
    let single = if preview_arg().is_some() {
        None
    } else {
        match instance::claim() {
            Some(i) => Some(i),
            None => return,
        }
    };
    let mut single = single;
    // Closing the window keeps Wingsuit running in the tray: only Quit ends it.
    let app = gpui_kit::application().with_assets(logo::Assets).with_quit_mode(QuitMode::Explicit);
    // macOS: opened again from Finder or the Dock while running.
    app.on_reopen(|cx| {
        if cx.has_global::<Shared>() && cx.global::<Shared>().preview.is_none() {
            open_main_window(cx);
        }
    });
    app.run(move |cx| {
        gpui_kit::init(cx);
        Theme::change(ThemeMode::Dark, None, cx);
        // macOS: Cmd+Q (and the app menu's Quit) while the window is in front.
        cx.on_action(|_: &Quit, cx| quit_app(cx));
        cx.on_action(|_: &CloseWindow, cx| close_window(cx));
        platform::bind_keys(cx, Quit, CloseWindow);
        let settings = AppSettings::load();
        let preview = preview_arg();
        if preview.is_some() {
            cx.set_global(Shared { settings, service: Service::new(), tray: None, paused: true, window: None, preview, instance: None, access: Access::default() });
            open_main_window(cx);
            return;
        }
        let onboarded = settings.onboarded;
        let tray = tray::Tray::new(toggles(&settings)).ok();
        cx.set_global(Shared {
            settings,
            service: Service::new(),
            tray,
            paused: false,
            window: None,
            preview: None,
            instance: single.take(),
            access: Access::default(),
        });
        // Tells a relaunch (macOS's "Quit & Reopen" after Screen Recording,
        // a rebuild) from the service starting twice in the log.
        service::append_log(&format!("Wingsuit started (pid {})", std::process::id()));
        // Starts listening, or opens the "needs access again" page.
        check_access(cx);

        // Tray menu clicks.
        cx.spawn(async move |cx| {
            loop {
                cx.background_executor().timer(Duration::from_millis(120)).await;
                let quit = cx
                    .update(|cx| {
                        check_access(cx);
                        refresh_tray(cx);
                        notice_window_closed(cx);
                        let actions = cx.global::<Shared>().tray.as_ref().map(|t| t.poll()).unwrap_or_default();
                        let mut quit = false;
                        // Launched again: show the window.
                        if cx.global::<Shared>().instance.as_ref().is_some_and(|i| i.open_requested()) {
                            open_main_window(cx);
                        }
                        for a in actions {
                            match a {
                                tray::TrayAction::Open => open_main_window(cx),
                                tray::TrayAction::TogglePause => toggle_pause(cx),
                                tray::TrayAction::StopTask => platform::stop::request(),
                                tray::TrayAction::WakeWord(on) => change_settings(cx, |s| s.activation.wake_word = on),
                                tray::TrayAction::AgentCursor(on) => change_settings(cx, |s| s.agent.no_overlay = !on),
                                tray::TrayAction::ConfirmRisky(on) => change_settings(cx, |s| s.agent.yes = !on),
                                tray::TrayAction::Quit => quit = true,
                            }
                        }
                        quit
                    });
                if quit {
                    cx.update(quit_app);
                    break;
                }
            }
        })
        .detach();

        if onboarded {
            // Straight to the tray (macOS: no Dock icon), unless permissions
            // are missing (check_access opened the window).
            if !cx.global::<Shared>().access.page {
                platform::window_hidden(cx);
            }
        } else {
            open_main_window(cx);
        }
    });
}

/// After onboarding: if a required permission is off (macOS takes them back
/// when the app changes), stop listening and show what to turn on; once it's
/// on again, listen again by itself. Checked every second; Windows has
/// nothing to check.
fn check_access(cx: &mut App) {
    let s = cx.global_mut::<Shared>();
    if !s.settings.onboarded || s.preview.is_some() || s.access.checked.is_some_and(|t| t.elapsed() < Duration::from_secs(1)) {
        return;
    }
    let first_check = s.access.checked.is_none();
    let was_blocked = !s.access.blocking.is_empty();
    s.access.checked = Some(std::time::Instant::now());
    let blocking = platform::access::blocking();
    let wanted = platform::access::wanted();
    let changed = blocking != s.access.blocking || wanted != s.access.wanted;
    let first = s.access.blocking.is_empty() && !blocking.is_empty();
    s.access.blocking = blocking;
    s.access.wanted = wanted;
    if !s.access.blocking.is_empty() {
        if s.service.running() {
            s.service.stop();
        }
        if first {
            service::append_log(&format!("waiting for access: {}", s.access.blocking.join(", ")));
            s.access.page = true;
            open_main_window(cx);
            return;
        }
    } else {
        if s.access.page && s.access.wanted.is_empty() {
            s.access.page = false;
        }
        // At start, and when access came back (not every second: a service
        // that stopped on an error stays stopped, as the tray says).
        if first_check || was_blocked {
            if was_blocked {
                service::append_log("access is back: listening again");
            }
            s.listen();
        }
    }
    if changed {
        cx.refresh_windows();
    }
}

impl Shared {
    /// Listen with the current settings unless paused or waiting for
    /// permissions (restarts if the settings changed, else does nothing).
    fn listen(&mut self) {
        if !self.paused && self.access.blocking.is_empty() {
            let (a, g) = (self.settings.activation.clone(), self.settings.agent.clone());
            self.service.start(a, g);
        }
    }
}

/// The tray's check items, from the settings.
fn toggles(s: &AppSettings) -> tray::Toggles {
    tray::Toggles { wake_word: s.activation.wake_word, agent_cursor: !s.agent.no_overlay, confirm_risky: !s.agent.yes }
}

/// Change a setting from the tray: save it, and restart listening so the
/// running agent uses it.
fn change_settings(cx: &mut App, f: impl FnOnce(&mut AppSettings)) {
    let s = cx.global_mut::<Shared>();
    f(&mut s.settings);
    s.settings.save();
    s.listen();
    cx.refresh_windows();
}

/// The tray icon and its status line, from what the service is doing.
fn refresh_tray(cx: &mut App) {
    let s = cx.global_mut::<Shared>();
    let status = s.service.status.lock().unwrap().clone();
    let keys = checks::shortcut_label(&s.settings.activation.ptt_keys);
    let short = |t: &str| -> String {
        let t = t.trim();
        if t.chars().count() > 48 { format!("{}…", t.chars().take(47).collect::<String>()) } else { t.to_string() }
    };
    let (state, text) = if !s.access.blocking.is_empty() {
        (tray::TrayState::Error, format!("Needs access again: {}", s.access.blocking.join(", ")))
    } else if let Some(e) = &status.error {
        (tray::TrayState::Error, format!("Problem: {}", short(e)))
    } else if s.paused {
        (tray::TrayState::Paused, "Paused".to_string())
    } else if !s.service.running() && s.settings.onboarded {
        (tray::TrayState::Error, "Not listening: it stopped (see the log)".to_string())
    } else {
        match status.state {
            State::Listening => (tray::TrayState::Listening, match &status.partial {
                Some(p) => format!("Hearing: {}", short(p)),
                None => "Listening…".to_string(),
            }),
            State::Working => (tray::TrayState::Working, format!("Working: {}", short(status.heard.as_deref().unwrap_or("…")))),
            State::Asking => (tray::TrayState::Working, format!("Asking: {}", short(status.question.as_deref().unwrap_or("")))),
            State::Idle | State::Stopped => (
                tray::TrayState::Idle,
                if s.settings.activation.wake_word { format!("Ready: say \"Wingsuit\" or hold {keys}") } else { format!("Ready: hold {keys} to talk") },
            ),
        }
    };
    let t = toggles(&s.settings);
    if let Some(tray) = s.tray.as_mut() {
        tray.update(state, &text, t);
    }
}

fn toggle_pause(cx: &mut App) {
    let s = cx.global_mut::<Shared>();
    s.paused = !s.paused;
    if s.paused {
        s.service.stop();
    } else {
        s.listen();
    }
}

/// The window was closed (Finish, or its close button): tell the platform
/// (macOS drops the Dock icon).
fn notice_window_closed(cx: &mut App) {
    if let Some(w) = cx.global::<Shared>().window
        && w.update(cx, |_, _, _| ()).is_err()
    {
        cx.global_mut::<Shared>().window = None;
        platform::window_hidden(cx);
    }
}

fn open_main_window(cx: &mut App) {
    platform::window_shown(cx);
    if let Some(w) = cx.global::<Shared>().window
        && w.update(cx, |_, window, _| window.activate_window()).is_ok()
    {
        return;
    }
    let bounds = Bounds::centered(None, size(px(760.0), px(600.0)), cx);
    let options = WindowOptions {
        window_bounds: Some(WindowBounds::Windowed(bounds)),
        // The window draws its own title bar (`title_bar`): the system's is
        // hidden, macOS keeps its traffic lights over it, centred on its line,
        // and on Windows the bar draws minimise, maximise and close itself
        // (hit-tested by Windows, so snap layouts still show on maximise).
        // The title is still the window's name in the taskbar and Mission Control.
        titlebar: Some(TitlebarOptions {
            title: Some("Wingsuit".into()),
            appears_transparent: true,
            traffic_light_position: Some(point(px(14.0), px((BAR_HEIGHT - 12.0) / 2.0))),
        }),
        app_owns_titlebar_drag: true,
        ..Default::default()
    };
    let task = gpui_kit::open_window(options, cx, |window, cx| cx.new(|cx| MainView::new(window, cx)));
    cx.spawn(async move |cx| {
        if let Ok((handle, _)) = task.await {
            cx.update(|cx| cx.global_mut::<Shared>().window = Some(handle));
        }
    })
    .detach();
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Page {
    Onboarding(usize),
    Home,
}

/// An onboarding step.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Step {
    Welcome,
    Claude,
    /// macOS: Accessibility, Screen Recording, Input Monitoring.
    #[cfg_attr(not(target_os = "macos"), allow(dead_code))]
    Access,
    Microphone,
    Speech,
    Activation,
    TryIt,
    Done,
}

impl Step {
    fn name(self) -> &'static str {
        match self {
            Step::Welcome => "Welcome",
            Step::Claude => "Claude",
            Step::Access => "Access",
            Step::Microphone => "Microphone",
            Step::Speech => "Speech",
            Step::Activation => "Activation",
            Step::TryIt => "Try it",
            Step::Done => "Done",
        }
    }
}

#[cfg(not(target_os = "macos"))]
const STEPS: &[Step] = &[Step::Welcome, Step::Claude, Step::Microphone, Step::Speech, Step::Activation, Step::TryIt, Step::Done];
#[cfg(target_os = "macos")]
const STEPS: &[Step] = &[Step::Welcome, Step::Claude, Step::Access, Step::Microphone, Step::Speech, Step::Activation, Step::TryIt, Step::Done];

fn step_index(step: Step) -> usize {
    STEPS.iter().position(|s| *s == step).unwrap_or(0)
}

struct MainView {
    page: Page,
    claude: Arc<Mutex<Claude>>,
    mic: Option<MicMeter>,
    #[cfg(not(target_os = "macos"))]
    download: Arc<Mutex<Download>>,
    /// macOS: the on-device recognizer check.
    #[cfg(target_os = "macos")]
    speech: Arc<Mutex<SpeechCheck>>,
    /// macOS: permissions whose prompt was already shown from here (the next
    /// click opens System Settings instead).
    #[cfg(target_os = "macos")]
    asked: Vec<platform::permissions::Permission>,
    /// macOS: the microphone permission as last seen (the meter restarts when it's granted).
    #[cfg(target_os = "macos")]
    mic_granted: bool,
    recording: Arc<Mutex<Option<Vec<u16>>>>,
    is_recording: bool,
}

impl MainView {
    fn new(_window: &mut Window, cx: &mut Context<Self>) -> Self {
        let onboarded = cx.global::<Shared>().settings.onboarded;
        let preview = cx.global::<Shared>().preview;
        let view = Self {
            page: preview.unwrap_or(if onboarded { Page::Home } else { Page::Onboarding(0) }),
            claude: Arc::new(Mutex::new(Claude::Checking)),
            mic: None,
            #[cfg(not(target_os = "macos"))]
            download: Arc::new(Mutex::new(Download { finished: checks::models_installed(), ..Default::default() })),
            #[cfg(target_os = "macos")]
            speech: Arc::new(Mutex::new(SpeechCheck::NotRun)),
            #[cfg(target_os = "macos")]
            asked: Vec::new(),
            #[cfg(target_os = "macos")]
            mic_granted: false,
            recording: Arc::new(Mutex::new(None)),
            is_recording: false,
        };
        view.recheck_claude();
        // Refresh live values (mic level, download, agent status).
        cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor().timer(Duration::from_millis(60)).await;
                let alive = this
                    .update(cx, |v: &mut MainView, cx| {
                        if let Some(m) = &v.mic {
                            m.poll();
                        }
                        if v.is_recording
                            && let Some(keys) = v.recording.lock().unwrap().take()
                        {
                            v.is_recording = false;
                            if !keys.is_empty() {
                                let s = cx.global_mut::<Shared>();
                                s.settings.activation.ptt_keys = keys;
                                s.settings.save();
                            }
                        }
                        cx.notify();
                    })
                    .is_ok();
                if !alive {
                    break;
                }
            }
        })
        .detach();
        view
    }

    fn recheck_claude(&self) {
        let c = self.claude.clone();
        *c.lock().unwrap() = Claude::Checking;
        std::thread::spawn(move || {
            let r = checks::check_claude();
            *c.lock().unwrap() = r;
        });
    }

    fn go(&mut self, page: Page, cx: &mut Context<Self>) {
        // The mic meter only runs on the microphone step.
        self.mic = if page == Page::Onboarding(step_index(Step::Microphone)) { Some(MicMeter::start()) } else { None };
        if page == Page::Onboarding(step_index(Step::TryIt)) {
            // "Try it": start listening with the chosen settings.
            let s = cx.global_mut::<Shared>();
            let (a, g) = (s.settings.activation.clone(), s.settings.agent.clone());
            s.service.start(a, g);
        }
        self.page = page;
        cx.notify();
    }

    fn record(&mut self, cx: &mut Context<Self>) {
        // Pause listening so the shortcut being recorded doesn't trigger it.
        cx.global_mut::<Shared>().service.stop();
        self.is_recording = true;
        let slot = self.recording.clone();
        std::thread::spawn(move || {
            let keys = checks::record_shortcut(Duration::from_secs(6));
            *slot.lock().unwrap() = Some(keys);
        });
    }

    fn finish_onboarding(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let s = cx.global_mut::<Shared>();
        s.settings.onboarded = true;
        s.settings.save();
        if !s.service.running() {
            let (a, g) = (s.settings.activation.clone(), s.settings.agent.clone());
            s.service.start(a, g);
        }
        self.page = Page::Home;
        // Off to the tray.
        window.remove_window();
    }
}

// ---- styling helpers --------------------------------------------------------

fn muted() -> Hsla {
    rgb(0xa1a1aa).into()
}

fn title(text: &str) -> Div {
    div().text_2xl().font_weight(FontWeight::SEMIBOLD).child(text.to_string())
}

fn body(text: &str) -> Div {
    div().text_sm().text_color(muted()).child(text.to_string())
}

/// The logo, `height` pixels tall, in `color`.
fn logo_mark(height: f32, color: u32) -> Svg {
    svg().path(logo::ASSET).w(px(height * 544.0 / 580.0)).h(px(height)).text_color(rgb(color))
}

/// The app icon as a tile: the dark logo on white, its corners on the
/// icon's grid.
fn logo_tile(size: f32) -> Div {
    div().flex().items_center().justify_center().size(px(size)).rounded(px(size * 185.0 / 824.0)).bg(rgb(0xffffff)).child(logo_mark(size * 0.58, 0x1c1c1c))
}

/// The title bar's height: macOS's traffic lights and Windows' buttons are
/// centred in it.
const BAR_HEIGHT: f32 = 40.0;

/// The window's title bar, in the window's own colour with a hairline under
/// it, the page's name in small muted type at its start (after the traffic
/// lights on macOS), the window's buttons at its end on Windows. It moves the
/// window and a double-click zooms it. `over_art` (the welcome page): no
/// colour, no line, no name, so the art runs up under it.
fn title_bar(name: Option<String>, over_art: bool) -> TitleBar {
    // Its start: clear of the traffic lights on macOS (they end at 74px), the
    // pages' own inset elsewhere.
    let start = if cfg!(target_os = "macos") { 86.0 } else { 16.0 };
    let bar = TitleBar::new().h(px(BAR_HEIGHT)).pl(px(start)).text_color(rgb(0xa1a1aa));
    let bar = if over_art {
        bar.bg(transparent_black()).border_color(transparent_black())
    } else {
        bar.bg(rgb(0x0b0b0c)).border_color(rgb(0x1f1f23))
    };
    bar.child(div().text_size(px(12.5)).children(name))
}

/// The pages' header: the logo, light on the dark window, and the name.
fn brand() -> Div {
    div().flex().items_center().gap_2().child(logo_mark(18.0, 0xfafafa)).child(div().text_lg().font_weight(FontWeight::SEMIBOLD).child("Wingsuit"))
}

fn card() -> Div {
    div().flex().flex_col().gap_3().p_5().rounded_xl().bg(rgb(0x18181b)).border_1().border_color(rgb(0x27272a))
}

fn pill(text: impl Into<SharedString>, ok: bool) -> Div {
    div()
        .px_2()
        .py_0p5()
        .rounded_full()
        .text_xs()
        .bg(if ok { rgb(0x14532d) } else { rgb(0x3f3f46) })
        .text_color(if ok { rgb(0x86efac) } else { rgb(0xe4e4e7) })
        .child(text.into())
}

fn key_chips(keys: &[u16]) -> Div {
    let mut row = div().flex().gap_2().items_center();
    if keys.is_empty() {
        return row.child(body("(none)"));
    }
    for (i, k) in keys.iter().enumerate() {
        if i > 0 {
            row = row.child(body("+"));
        }
        row = row.child(
            div().px_2().py_1().rounded_md().bg(rgb(0x27272a)).border_1().border_color(rgb(0x3f3f46)).text_sm().child(checks::key_name(*k)),
        );
    }
    row
}

impl Render for MainView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let content = match self.page {
            Page::Onboarding(0) => {
                window.request_animation_frame();
                self.welcome(cx).into_any_element()
            }
            Page::Onboarding(step) => self.onboarding(step, window, cx).into_any_element(),
            // Permissions taken back since onboarding: that first.
            Page::Home if cx.global::<Shared>().access.page => self.access(cx).into_any_element(),
            Page::Home => self.home(cx).into_any_element(),
        };
        let root = div().size_full().bg(rgb(0x0b0b0c)).text_color(rgb(0xfafafa));
        let name = match self.page {
            // The welcome page's art runs up under the bar.
            Page::Onboarding(0) => return root.relative().child(content).child(div().absolute().top_0().left_0().right_0().child(title_bar(None, true))),
            Page::Onboarding(step) => format!("Setup · {}", STEPS[step].name()),
            Page::Home if cx.global::<Shared>().access.page => "Access".to_string(),
            Page::Home => "Home".to_string(),
        };
        root.flex().flex_col().child(title_bar(Some(name), false)).child(div().flex_1().min_h_0().flex().flex_col().child(content))
    }
}

impl MainView {
    /// The first screen: the halftone aura, the app icon, one line, one button.
    fn welcome(&mut self, cx: &mut Context<Self>) -> Div {
        div()
            .size_full()
            .relative()
            .bg(rgb(0x060608))
            .child(div().absolute().inset_0().child(art::aura()))
            .child(
                div()
                    .absolute()
                    .inset_0()
                    .flex()
                    .flex_col()
                    .items_center()
                    .pt(px(84.0))
                    .gap_4()
                    .child(logo_tile(64.0))
                    .child(div().text_xs().text_color(rgb(0x8a8a93)).child("WINGSUIT"))
                    .child(div().text_size(px(40.0)).line_height(px(46.0)).font_weight(FontWeight::SEMIBOLD).child("Talk to your computer."))
                    .child(
                        div()
                            .max_w(px(420.0))
                            .text_center()
                            .text_size(px(15.0))
                            .line_height(px(22.0))
                            .text_color(rgb(0xa1a1aa))
                            .child("Say what you want done. Wingsuit sees the screen, clicks and types for you, then gets out of the way."),
                    )
                    .child(
                        div()
                            .id("start")
                            .mt_4()
                            .px_5()
                            .py_2()
                            .rounded_full()
                            .bg(rgb(0xfafafa))
                            .text_color(rgb(0x09090b))
                            .text_sm()
                            .font_weight(FontWeight::MEDIUM)
                            .cursor_pointer()
                            .hover(|s| s.bg(rgb(0xe4e4e7)))
                            .child("Get started")
                            .on_click(cx.listener(|v, _, _, cx| v.go(Page::Onboarding(1), cx))),
                    ),
            )
            // On the title bar's line, in its middle.
            .child(div().absolute().top(px((BAR_HEIGHT - 5.0) / 2.0)).left_0().right_0().flex().justify_center().child(Self::dots(0)))
    }

    /// The onboarding steps as small dots (the current one a short bar).
    fn dots(step: usize) -> Div {
        let mut row = div().flex().gap_1p5().items_center();
        for i in 0..STEPS.len() {
            let current = i == step;
            row = row.child(div().h(px(5.0)).w(px(if current { 18.0 } else { 5.0 })).rounded_full().bg(if current {
                rgb(0xfafafa)
            } else if i < step {
                rgb(0x71717a)
            } else {
                rgb(0x3f3f46)
            }));
        }
        row
    }

    fn stepper(step: usize) -> Div {
        let mut row = div().flex().gap_2().items_center();
        for (i, name) in STEPS.iter().map(|s| s.name()).enumerate() {
            let active = i == step;
            let done = i < step;
            row = row.child(
                div()
                    .flex()
                    .items_center()
                    .gap_1()
                    .child(div().size_2().rounded_full().bg(if active {
                        rgb(0xfafafa)
                    } else if done {
                        rgb(0x71717a)
                    } else {
                        rgb(0x3f3f46)
                    }))
                    .child(div().text_xs().text_color(if active { rgb(0xfafafa) } else { rgb(0x71717a) }).child(name.to_string())),
            );
        }
        row
    }

    fn onboarding(&mut self, step: usize, _window: &mut Window, cx: &mut Context<Self>) -> Div {
        let nav = |back: bool, next_label: &'static str, next_enabled: bool, cx: &mut Context<Self>| {
            let mut row = div().flex().justify_between().items_center().pt_2();
            row = row.child(if back {
                Button::new("back").label("Back").on_click(cx.listener(move |v, _, _, cx| v.go(Page::Onboarding(step - 1), cx))).into_any_element()
            } else {
                div().into_any_element()
            });
            row.child(
                Button::new("next")
                    .primary()
                    .label(next_label)
                    .disabled(!next_enabled)
                    .on_click(cx.listener(move |v, _, window, cx| {
                        if step + 1 >= STEPS.len() {
                            v.finish_onboarding(window, cx);
                        } else {
                            v.go(Page::Onboarding(step + 1), cx);
                        }
                    })),
            )
        };

        let panel = match STEPS[step] {
            Step::Welcome => card()
                .child(title("Talk to your computer"))
                .child(body(&format!(
                    "Wingsuit lets you control any app by voice. It sees the screen, clicks and types for you, and stays out of the way in the {}.",
                    words::TRAY
                )))
                .child(body(&format!(
                    "Speech is transcribed on this {}; nothing you say leaves it unless you're giving Wingsuit an instruction.",
                    words::COMPUTER
                )))
                .child(nav(false, "Get started", true, cx)),
            Step::Claude => {
                let claude = self.claude.lock().unwrap().clone();
                let (line, ok) = match &claude {
                    Claude::Checking => ("Checking the Claude Agent…".to_string(), false),
                    Claude::Missing => ("The Claude Agent isn't installed.".to_string(), false),
                    Claude::SignedOut { version } => (format!("Claude Agent {version} found, but you're not signed in."), false),
                    Claude::SignedIn { version, method } => (format!("Claude Agent {version}, signed in ({method})."), true),
                };
                let mut c = card()
                    .child(title("Your Claude"))
                    .child(body("Wingsuit uses your own Claude subscription through Anthropic's official Claude Agent (the claude command). You sign in with Anthropic; Wingsuit never sees your password or token."))
                    .child(div().flex().gap_2().items_center().child(pill(if ok { "Ready" } else { "Not ready" }, ok)).child(div().text_sm().child(line)));
                let mut actions = div().flex().gap_2();
                if matches!(claude, Claude::SignedOut { .. }) {
                    actions = actions.child(Button::new("login").label("Sign in to Claude").on_click(cx.listener(|_, _, _, _| checks::open_claude_login())));
                }
                if matches!(claude, Claude::Missing) {
                    actions = actions.child(body("Install it from claude.com/code, then check again."));
                }
                actions = actions.child(Button::new("recheck").label("Check again").on_click(cx.listener(|v, _, _, cx| {
                    v.recheck_claude();
                    cx.notify();
                })));
                c = c.child(actions);
                c.child(nav(true, "Next", ok, cx))
            }
            #[cfg(target_os = "macos")]
            Step::Access => {
                use platform::permissions::Permission;
                let ax = platform::permissions::granted(Permission::Accessibility);
                card()
                    .child(title("Access"))
                    .child(body("macOS asks you to allow what Wingsuit does for you. Turn each one on in System Settings; the status updates here by itself."))
                    .child(self.permission_row(Permission::Accessibility, "Accessibility", "Read the controls of other apps, click and type for you. Needed.", cx))
                    .child(self.permission_row(Permission::ScreenRecording, "Screen Recording", "See the screen when the controls aren't enough. macOS may ask you to quit and reopen Wingsuit afterwards.", cx))
                    .child(self.permission_row(Permission::InputMonitoring, "Input Monitoring", "Notice your push-to-talk keys and Esc while another app is in front.", cx))
                    .child(nav(true, "Next", ax, cx))
            }
            #[cfg(not(target_os = "macos"))]
            Step::Access => card().child(nav(true, "Next", true, cx)),
            Step::Microphone => {
                #[cfg(target_os = "macos")]
                let permission = {
                    use platform::permissions::Permission;
                    // Granted while the meter ran: start it again, it heard nothing before.
                    let granted = platform::permissions::granted(Permission::Microphone);
                    if granted && !self.mic_granted {
                        self.mic = Some(MicMeter::start());
                    }
                    self.mic_granted = granted;
                    self.permission_row(Permission::Microphone, "Microphone", "Hear your voice commands.", cx)
                };
                #[cfg(not(target_os = "macos"))]
                let permission = div();
                let (level, device) = self
                    .mic
                    .as_ref()
                    .map(|m| (m.level.load(std::sync::atomic::Ordering::Relaxed) as f32 / 10.0, m.device.lock().unwrap().clone()))
                    .unwrap_or((0.0, "(starting…)".into()));
                card()
                    .child(title("Microphone"))
                    .child(body("Say something: the bar should move. Wingsuit uses your default input device."))
                    .child(permission)
                    .child(div().text_sm().child(device))
                    .child(Progress::new("mic-level").value(level))
                    .child(nav(true, "Next", true, cx))
            }
            #[cfg(target_os = "macos")]
            Step::Speech => {
                use platform::permissions::Permission;
                let allowed = platform::permissions::granted(Permission::SpeechRecognition);
                if allowed && *self.speech.lock().unwrap() == SpeechCheck::NotRun {
                    checks::start_speech_check(self.speech.clone());
                }
                let check = self.speech.lock().unwrap().clone();
                let mut c = card()
                    .child(title("Speech recognition"))
                    .child(body("Wingsuit transcribes speech on this Mac with Apple's on-device recognizer: nothing to download, and audio never leaves the Mac."))
                    .child(self.permission_row(Permission::SpeechRecognition, "Speech Recognition", "Turn what you say into text, on this Mac.", cx));
                match &check {
                    SpeechCheck::NotRun => {}
                    SpeechCheck::Checking => c = c.child(div().flex().gap_2().items_center().child(pill("Checking", false)).child(body("Loading the recognizer…"))),
                    SpeechCheck::Ready(lang) => c = c.child(div().flex().gap_2().items_center().child(pill("Installed", true)).child(body(&format!("Ready ({lang})")))),
                    SpeechCheck::Failed(e) => {
                        let slot = self.speech.clone();
                        c = c
                            .child(div().text_sm().text_color(rgb(0xfca5a5)).child(e.clone()))
                            .child(body("Recognition needs Dictation turned on for your language (System Settings > Keyboard > Dictation): that installs the on-device model."))
                            .child(
                                div()
                                    .flex()
                                    .gap_2()
                                    .child(Button::new("dictation").label("Open Keyboard settings").on_click(cx.listener(|_, _, _, _| platform::permissions::open_dictation_settings())))
                                    .child(Button::new("speech-again").label("Check again").on_click(cx.listener(move |_, _, _, cx| {
                                        checks::start_speech_check(slot.clone());
                                        cx.notify();
                                    }))),
                            );
                    }
                }
                let ready = allowed && matches!(check, SpeechCheck::Ready(_));
                c.child(nav(true, "Next", ready, cx))
            }
            #[cfg(not(target_os = "macos"))]
            Step::Speech => {
                let d = self.download.lock().unwrap().clone();
                let installed = d.finished && d.error.is_none();
                let mut c = card()
                    .child(title("Speech recognition"))
                    .child(body("Wingsuit transcribes speech on this PC with NVIDIA Parakeet (25 languages, including Italian). It needs a one-time download of about 490 MB."));
                if installed {
                    c = c.child(div().flex().gap_2().items_center().child(pill("Installed", true)).child(body("Ready")));
                } else if d.total > 0 && !d.finished {
                    let pct = d.done as f32 * 100.0 / d.total.max(1) as f32;
                    c = c
                        .child(Progress::new("download").value(pct))
                        .child(body(&format!("{} / {} MB", d.done / 1_000_000, d.total / 1_000_000)));
                } else {
                    if let Some(e) = &d.error {
                        c = c.child(body(&format!("Download failed: {e}")));
                    }
                    let dl = self.download.clone();
                    c = c.child(Button::new("download").primary().label("Download speech model").on_click(cx.listener(move |_, _, _, cx| {
                        *dl.lock().unwrap() = Download::default();
                        checks::start_download(dl.clone());
                        cx.notify();
                    })));
                }
                c.child(nav(true, "Next", installed, cx))
            }
            Step::Activation => {
                let act = cx.global::<Shared>().settings.activation.clone();
                card()
                    .child(title("How you start talking"))
                    .child(body("Hold your push-to-talk shortcut while you speak, or just say \"Wingsuit\" (or \"Hey Wingsuit\") followed by what you want."))
                    .child(div().text_sm().font_weight(FontWeight::MEDIUM).child("Push-to-talk shortcut"))
                    .child(
                        div()
                            .flex()
                            .gap_3()
                            .items_center()
                            .child(key_chips(&act.ptt_keys))
                            .child(
                                Button::new("record")
                                    .label(if self.is_recording { "Press your keys…" } else { "Change" })
                                    .disabled(self.is_recording)
                                    .on_click(cx.listener(|v, _, _, cx| v.record(cx))),
                            ),
                    )
                    .child(
                        Switch::new("wake")
                            .checked(act.wake_word)
                            .label("Listen for \"Hey Wingsuit\" (on-device)")
                            .on_click(cx.listener(|_, checked: &bool, _, cx| {
                                let s = cx.global_mut::<Shared>();
                                s.settings.activation.wake_word = *checked;
                                s.settings.save();
                                cx.notify();
                            })),
                    )
                    .child(nav(true, "Next", true, cx))
            }
            Step::TryIt => {
                let status = cx.global::<Shared>().service.status.lock().unwrap().clone();
                let keys = checks::shortcut_label(&cx.global::<Shared>().settings.activation.ptt_keys);
                card()
                    .child(title("Try it"))
                    .child(body(&format!("Hold {keys}, say {}, and let go. The screen edges glow while Wingsuit listens.", words::TRY_SAYING)))
                    .child(self.status_view(&status))
                    .child(nav(true, "Next", true, cx))
            }
            Step::Done => card()
                .child(title("You're set"))
                .child(body(&format!(
                    "Wingsuit now lives in the {tray} ({}). It keeps listening when you close this window. Open it from the {tray} to change settings.",
                    words::TRAY_WHERE,
                    tray = words::TRAY
                )))
                .child(body("Press Esc or move the mouse to stop Wingsuit at any time."))
                .child(nav(true, "Finish", true, cx)),
        };

        div()
            .size_full()
            .p_8()
            .flex()
            .flex_col()
            .gap_6()
            .child(div().flex().justify_between().items_center().child(brand()).child(Self::stepper(step)))
            .child(panel)
    }

    /// After onboarding, macOS took permissions back (it does when the app is
    /// updated or rebuilt): what to turn on again. Listening resumes by
    /// itself once the required ones are on (see `check_access`).
    #[cfg(target_os = "macos")]
    fn access(&mut self, cx: &mut Context<Self>) -> Div {
        use platform::permissions::Permission;
        let access = &cx.global::<Shared>().access;
        let waiting = access.blocking.join(", ");
        let blocked = !access.blocking.is_empty();
        let mut c = card()
            .child(title("Wingsuit needs access again"))
            .child(body("macOS turned off some of Wingsuit's permissions, as it does when the app is updated. Turn them back on in System Settings; Wingsuit starts listening again by itself."))
            .child(self.permission_row(Permission::Accessibility, "Accessibility", "Read the controls of other apps, click and type for you. Needed.", cx))
            .child(self.permission_row(Permission::Microphone, "Microphone", "Hear your voice commands. Needed.", cx))
            .child(self.permission_row(Permission::SpeechRecognition, "Speech Recognition", "Turn what you say into text, on this Mac. Needed.", cx))
            .child(self.permission_row(Permission::ScreenRecording, "Screen Recording", "See the screen when the controls aren't enough. macOS may ask you to quit and reopen Wingsuit afterwards.", cx));
        if blocked {
            c = c.child(div().flex().gap_2().items_center().child(pill("Not listening", false)).child(body(&format!("Waiting for {waiting}."))));
        } else {
            c = c.child(div().flex().gap_2().items_center().child(pill("Listening", true)).child(body("Wingsuit works again; without Screen Recording it can't see the screen."))).child(
                div().flex().justify_end().child(Button::new("access-skip").primary().label("Continue without it").on_click(cx.listener(|_, _, _, cx| {
                    cx.global_mut::<Shared>().access.page = false;
                    cx.notify();
                }))),
            );
        }
        div()
            .size_full()
            .p_8()
            .flex()
            .flex_col()
            .gap_6()
            .child(brand())
            .child(c)
    }

    /// Windows asks for no permissions: never shown.
    #[cfg(not(target_os = "macos"))]
    fn access(&mut self, _cx: &mut Context<Self>) -> Div {
        div()
    }

    /// macOS: one permission with its live status, and a button that shows
    /// macOS's prompt the first time and opens System Settings after that.
    #[cfg(target_os = "macos")]
    fn permission_row(&mut self, p: platform::permissions::Permission, name: &str, why: &str, cx: &mut Context<Self>) -> Div {
        use platform::permissions as perm;
        let granted = perm::granted(p);
        let mut row = div()
            .flex()
            .gap_3()
            .items_center()
            .justify_between()
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap_1()
                    .child(div().flex().gap_2().items_center().child(pill(if granted { "Allowed" } else { "Not allowed" }, granted)).child(div().text_sm().font_weight(FontWeight::MEDIUM).child(name.to_string())))
                    .child(body(why)),
            );
        if !granted {
            let prompt = perm::undecided(p) || !self.asked.contains(&p);
            let id = SharedString::from(format!("perm-{name}"));
            row = row.child(Button::new(id).label(if prompt { "Allow" } else { "Open System Settings" }).on_click(cx.listener(move |v, _, _, cx| {
                if prompt {
                    perm::request(p);
                    v.asked.push(p);
                } else {
                    perm::open_settings(p);
                }
                cx.notify();
            })));
        }
        row
    }

    fn status_view(&self, s: &service::Status) -> Div {
        let (label, on) = match s.state {
            State::Stopped => ("Paused", false),
            State::Idle => ("Ready", true),
            State::Listening => ("Listening…", true),
            State::Working => ("Working…", true),
            State::Asking => ("Waiting for your answer", true),
        };
        let mut c = div().flex().flex_col().gap_2().child(div().flex().gap_2().items_center().child(pill(label, on)));
        if let Some(p) = &s.partial {
            c = c.child(body(&format!("Hearing: {p}")));
        }
        if let Some(h) = &s.heard {
            c = c.child(div().text_sm().child(format!("Heard: \"{h}\"")));
        }
        if let Some(q) = &s.question {
            c = c.child(div().text_sm().text_color(rgb(0xfde68a)).child(format!("Asks: {q}")));
        }
        if let Some(a) = &s.last_action {
            c = c.child(body(&format!("Last action: {a}")));
        }
        if let Some(e) = &s.error {
            c = c.child(div().text_sm().text_color(rgb(0xfca5a5)).child(format!("Error: {e}")));
        }
        c
    }

    fn home(&mut self, cx: &mut Context<Self>) -> Div {
        let shared = cx.global::<Shared>();
        let status = shared.service.status.lock().unwrap().clone();
        let act = shared.settings.activation.clone();
        let agent = shared.settings.agent.clone();
        let paused = shared.paused;
        let recent: Vec<String> = status.log.iter().rev().take(12).cloned().collect();

        let mut log = div().flex().flex_col().gap_1();
        for l in recent {
            log = log.child(div().text_xs().text_color(muted()).child(l));
        }

        div()
            .size_full()
            .p_8()
            .flex()
            .flex_col()
            .gap_5()
            .child(
                div()
                    .flex()
                    .justify_between()
                    .items_center()
                    .child(brand())
                    .child(
                        div()
                            .flex()
                            .gap_2()
                            .child(Button::new("pause").label(if paused { "Resume" } else { "Pause" }).on_click(cx.listener(|_, _, _, cx| {
                                toggle_pause(cx);
                                cx.notify();
                            })))
                            .child(Button::new("onboard").label("Setup again").on_click(cx.listener(|v, _, _, cx| v.go(Page::Onboarding(0), cx))))
                            .child(Button::new("openlog").label("Open log").on_click(cx.listener(|_, _, _, _| platform::open_file(&service::log_path())))),
                    ),
            )
            .child(card().child(div().text_sm().font_weight(FontWeight::MEDIUM).child("Status")).child(self.status_view(&status)))
            .child(
                card()
                    .child(div().text_sm().font_weight(FontWeight::MEDIUM).child("Activation"))
                    .child(
                        div()
                            .flex()
                            .gap_3()
                            .items_center()
                            .child(body("Push-to-talk"))
                            .child(key_chips(&act.ptt_keys))
                            .child(
                                Button::new("record2")
                                    .label(if self.is_recording { "Press your keys…" } else { "Change" })
                                    .disabled(self.is_recording)
                                    .on_click(cx.listener(|v, _, _, cx| v.record(cx))),
                            ),
                    )
                    .child(Switch::new("wake2").checked(act.wake_word).label("Listen for \"Hey Wingsuit\"").on_click(cx.listener(|_, checked: &bool, _, cx| {
                        let s = cx.global_mut::<Shared>();
                        s.settings.activation.wake_word = *checked;
                        s.settings.save();
                        s.listen();
                        cx.notify();
                    }))),
            )
            .child(
                card()
                    .child(div().text_sm().font_weight(FontWeight::MEDIUM).child("Safety"))
                    .child(Switch::new("confirm").checked(!agent.yes).label("Ask before risky clicks (delete, send, pay…)").on_click(cx.listener(|_, checked: &bool, _, cx| {
                        let s = cx.global_mut::<Shared>();
                        s.settings.agent.yes = !*checked;
                        s.settings.save();
                        cx.notify();
                    })))
                    .child(Switch::new("cursor").checked(!agent.no_overlay).label("Show the agent cursor").on_click(cx.listener(|_, checked: &bool, _, cx| {
                        let s = cx.global_mut::<Shared>();
                        s.settings.agent.no_overlay = !*checked;
                        s.settings.save();
                        cx.notify();
                    })))
                    .child(body(&format!("Models: {} for quick commands, {} when it needs to see the screen.", agent.model.as_deref().unwrap_or("haiku"), agent.smart_model))),
            )
            .child({
                let memory = wingsuit_agent::memory::Memory::default();
                let (apps, tips, recipes) = memory.stats();
                card()
                    .child(div().text_sm().font_weight(FontWeight::MEDIUM).child("Memory"))
                    .child(body(&format!(
                        "Wingsuit remembers what worked in each app (and website) so it doesn't have to figure it out again: {apps} apps, {tips} tips, {recipes} recipes."
                    )))
                    .child(Switch::new("memory").checked(agent.memory).label("Learn and reuse").on_click(cx.listener(|_, checked: &bool, _, cx| {
                        let s = cx.global_mut::<Shared>();
                        s.settings.agent.memory = *checked;
                        s.settings.save();
                        s.listen();
                        cx.notify();
                    })))
                    .child(
                        div()
                            .flex()
                            .gap_2()
                            .child(Button::new("memdir").label("Open memory folder").on_click(cx.listener(|_, _, _, _| {
                                let dir = wingsuit_agent::memory::Memory::default().dir().clone();
                                let _ = std::fs::create_dir_all(&dir);
                                platform::open_folder(&dir);
                            })))
                            .child(Button::new("forget").label("Forget everything").on_click(cx.listener(|_, _, _, cx| {
                                wingsuit_agent::memory::Memory::default().forget_all();
                                cx.notify();
                            }))),
                    )
            })
            .child(card().child(div().text_sm().font_weight(FontWeight::MEDIUM).child("Recent activity")).child(log))
    }
}
