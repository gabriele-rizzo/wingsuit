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
mod fonts;
mod logo;
mod platform;
mod service;
mod settings;
mod tray;
mod ui;

use std::rc::Rc;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use gpui_kit::component::button::{Button, ButtonVariants};
use gpui_kit::component::scroll::ScrollableElement as _;
use gpui_kit::component::switch::Switch;
use gpui_kit::component::theme::{Theme, ThemeMode};
use gpui_kit::component::{Icon, IconName, Sizable};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::base::Disableable;
use gpui_kit::*;

use checks::{Claude, MicMeter};
#[cfg(not(target_os = "macos"))]
use checks::Download;
#[cfg(target_os = "macos")]
use checks::SpeechCheck;
use platform::{instance, words};
use ui::Tone;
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

/// `--preview home`, `--preview demo` or `--preview 0`..`7` (an
/// onboarding step).
fn preview_arg() -> Option<Page> {
    let args: Vec<String> = std::env::args().collect();
    let i = args.iter().position(|a| a == "--preview")?;
    match args.get(i + 1).map(String::as_str) {
        Some("home") | Some("demo") | None => Some(Page::Home),
        Some(n) => n.parse::<usize>().ok().map(|s| Page::Onboarding(s.min(STEPS.len() - 1))),
    }
}

/// `--preview demo` (development): Home with sample commands, going
/// through its states (ready, listening, working, asking) every 3 s.
fn demo() -> bool {
    static DEMO: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *DEMO.get_or_init(|| std::env::args().collect::<Vec<_>>().windows(2).any(|w| w[0] == "--preview" && w[1] == "demo"))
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
        // Geist, bundled.
        fonts::install(cx);
        // macOS: Cmd+Q (and the app menu's Quit) while the window is in front.
        cx.on_action(|_: &Quit, cx| quit_app(cx));
        cx.on_action(|_: &CloseWindow, cx| close_window(cx));
        platform::bind_keys(cx, Quit, CloseWindow);
        let settings = AppSettings::load();
        let preview = preview_arg();
        if preview.is_some() {
            cx.set_global(Shared { settings, service: Service::new(), tray: None, paused: !demo(), window: None, preview, instance: None, access: Access::default() });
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
    let bounds = Bounds::centered(None, size(px(760.0), px(680.0)), cx);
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
            // The lights are 14px tall; centred on the bar above its hairline,
            // level with the page's name and the bar's icons.
            traffic_light_position: Some(point(px(14.0), px((BAR_HEIGHT - 1.0 - 14.0) / 2.0))),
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
    /// The title bar was pressed and the window moves once the pointer does
    /// (macOS; `title_bar`).
    bar_held: bool,
    /// What Wingsuit remembers, as last counted (`memory_stats`).
    memory: Option<((usize, usize, usize), std::time::Instant)>,
    /// "Forget everything" was clicked once: the next click within 4 s does it.
    forget_armed: Option<std::time::Instant>,
    /// macOS: the glass back and next buttons on the window (None: drawn
    /// by `bottom_bar`), and whether they were tried yet.
    nav: Option<platform::nav::Nav>,
    nav_tried: bool,
    /// The setup page's next step (its bottom-right button), set by the page.
    next: Option<NextStep>,
    /// Holds the keyboard on setup pages, for Return and back.
    focus: FocusHandle,
}

impl MainView {
    fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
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
            bar_held: false,
            memory: None,
            forget_armed: None,
            nav: None,
            nav_tried: false,
            next: None,
            focus: cx.focus_handle(),
        };
        view.recheck_claude();
        // The glass buttons' clicks (macOS), every 30 ms whether or not the
        // window is drawing. Development: WINGSUIT_NAV_TEST=front,next,back,
        // return sends those as real input, one a second from 2 s on.
        let tests: Vec<String> = std::env::var("WINGSUIT_NAV_TEST").map(|l| l.split(',').map(str::to_string).collect()).unwrap_or_default();
        cx.spawn_in(window, async move |this, cx| {
            let start = std::time::Instant::now();
            let mut sent = 0usize;
            loop {
                cx.background_executor().timer(Duration::from_millis(30)).await;
                let due = start.elapsed().as_secs_f32() >= 2.0 + sent as f32;
                let test = due.then(|| tests.get(sent).cloned()).flatten();
                let alive = this
                    .update_in(cx, |v: &mut MainView, window, cx| {
                        match platform::nav::take_press() {
                            Some(platform::nav::Press::Back) => v.left_press(cx),
                            Some(platform::nav::Press::Next) => v.run_next(window, cx),
                            None => {}
                        }
                        if let Some(what) = &test {
                            eprintln!("nav test: {what} on {}", v.page_name());
                            if let Some(nav) = v.nav.as_ref().filter(|_| !matches!(what.as_str(), "return" | "back-key")) {
                                nav.send_test_input(what);
                            }
                        }
                    })
                    .is_ok();
                if !alive {
                    break;
                }
                // Keys go through gpui's own dispatch, as a key pressed in the
                // window does (outside the view's update: it handles them).
                let key = match test.as_deref() {
                    Some("return") => Some("enter"),
                    Some("back-key") => Some(if cfg!(target_os = "macos") { "cmd-[" } else { "alt-left" }),
                    _ => None,
                };
                if let Some(key) = key {
                    let _ = cx.update(|window, cx| window.dispatch_keystroke(Keystroke::parse(key).unwrap(), cx));
                }
                if test.is_some() {
                    sent += 1;
                }
            }
        })
        .detach();
        // Refresh live values (mic level, download, agent status).
        cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor().timer(Duration::from_millis(60)).await;
                let alive = this
                    .update(cx, |v: &mut MainView, cx| {
                        if let Some(m) = &v.mic {
                            m.poll();
                        }
                        if demo() {
                            *cx.global::<Shared>().service.status.lock().unwrap() = service::demo_status(art::now());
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
// (The pages' pieces are in `ui`; what follows is the title bar's.)
/// The title bar's height: macOS's traffic lights and Windows' buttons are
/// centred in it.
const BAR_HEIGHT: f32 = 38.0;

/// The title bar's fill, a step lighter than the page, and the hairline
/// under it.
const BAR_BG: u32 = 0x1a1a1a;
const BAR_LINE: u32 = 0x262626;

/// One of Windows' minimise, maximise and close at the bar's end: 46px wide
/// and the bar's height, as Windows' own, a thin 10px glyph in muted grey,
/// close turning red under the pointer. Windows hit-tests them as its own
/// buttons (`window_control_area`), so it handles the click, and hovering
/// maximise shows the snap layouts.
fn caption_button(id: &'static str, icon: IconName, area: WindowControlArea) -> Stateful<Div> {
    let close = matches!(area, WindowControlArea::Close);
    div()
        .id(id)
        .w(px(46.0))
        .h_full()
        .flex()
        .items_center()
        .justify_center()
        .text_color(rgb(0x8a8d90))
        .window_control_area(area)
        .hover(move |s| if close { s.bg(rgb(0xc42b1c)).text_color(rgb(0xffffff)) } else { s.bg(rgba(0xffffff12)).text_color(rgb(0xd4d4d8)) })
        .child(Icon::new(icon).size(px(10.0)))
}

/// An icon button in the bar (its tooltip says what it does), as the page's
/// toolbar buttons would be, sized to the bar.
fn bar_button(id: &'static str, icon: IconName, label: &'static str) -> Button {
    Button::new(id).ghost().small().icon(icon).tooltip(label)
}

impl Render for MainView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        // macOS: the glass buttons go on the window's view once.
        if !self.nav_tried {
            self.nav_tried = true;
            self.nav = platform::nav::Nav::attach(window);
        }
        self.next = None;
        let root = div().size_full().relative().bg(rgb(ui::BG)).text_color(rgb(ui::TEXT));
        if let Page::Onboarding(step) = self.page {
            let content = if step == 0 {
                window.request_animation_frame();
                self.welcome().into_any_element()
            } else {
                self.onboarding(step, cx)
            };
            let left = (step > 0).then_some(Left::Back);
            let bar = div().absolute().top_0().left_0().right_0().child(self.title_bar(None, window, cx));
            return self.with_nav(root.child(content).child(bar), Some(step), left, window, cx);
        }
        let access = cx.global::<Shared>().access.page;
        if access {
            if let Some(nav) = &self.nav {
                nav.set(None, None);
            }
            return root
                .flex()
                .flex_col()
                .child(self.title_bar(Some("Access".to_string()), window, cx))
                .child(div().flex_1().min_h_0().flex().flex_col().child(self.access(cx)));
        }
        // Home: the page scrolls under a plain strip that keeps the window's
        // buttons clear of it.
        let content = self.home(cx);
        let bar = div().absolute().top_0().left_0().right_0().bg(rgb(ui::BG)).child(self.title_bar(None, window, cx));
        self.with_nav(root.child(content).child(bar), None, Some(Left::Setup), window, cx)
    }
}
impl MainView {
    /// `page` with the bottom buttons (`bottom_bar`, and the glass ones on
    /// macOS) and their keys: Return presses the bottom-right one (its key
    /// cap says so), Cmd+[ (Windows: Alt+Left) goes back a setup step.
    fn with_nav(&mut self, page: Div, step: Option<usize>, left: Option<Left>, window: &mut Window, cx: &mut Context<Self>) -> Div {
        if !self.focus.is_focused(window) && window.focused(cx).is_none() {
            window.focus(&self.focus, cx);
        }
        let key = self.next.as_ref().filter(|n| n.enabled && !self.is_recording).map(|_| words::RETURN);
        if let Some(nav) = &self.nav {
            nav.set(left.map(Left::symbol), self.next.as_ref().map(|n| (n.label.as_ref(), key, n.enabled)));
        }
        let bottom = self.bottom_bar(step, left, key, cx);
        page.track_focus(&self.focus)
            .on_key_down(cx.listener(|v, e: &KeyDownEvent, window, cx| {
                let k = &e.keystroke;
                if k.key == "enter" && !k.modifiers.modified() {
                    v.run_next(window, cx);
                    cx.stop_propagation();
                } else if (k.key == "[" && k.modifiers.platform) || (k.key == "left" && k.modifiers.alt) {
                    v.back(cx);
                    cx.stop_propagation();
                }
            }))
            .child(bottom)
    }

    /// The window's title bar (the system's is hidden: `open_main_window`),
    /// 38px, a step lighter than the page with a hairline under it. At its
    /// start (after the traffic lights on macOS) the page's name in small grey
    /// type; at its end the page's own icon buttons (Home: pause,
    /// set up again, the log), then on Windows minimise, maximise and close.
    /// Holding it moves the window and a double-click zooms it. `name` None
    /// (the welcome page): no fill, no line, no name, so the art runs up
    /// under it; the window's buttons stay.
    fn title_bar(&mut self, name: Option<String>, window: &mut Window, cx: &mut Context<Self>) -> Div {
        let over_art = name.is_none();
        let start = if cfg!(target_os = "macos") { 84.0 } else { 14.0 };
        // Where the window is held: Windows hit-tests it as the caption (`Drag`)
        // and moves and zooms it itself; on macOS the app moves it, once the
        // pointer moves with the button down, so a double-click still arrives.
        let held = div()
            .id("title-bar-drag")
            .flex_1()
            .h_full()
            .flex()
            .items_center()
            .gap(px(10.0))
            .pl(px(start))
            .window_control_area(WindowControlArea::Drag)
            .on_mouse_down(MouseButton::Left, cx.listener(|v, _, _, _| v.bar_held = true))
            .on_mouse_up(MouseButton::Left, cx.listener(|v, _, _, _| v.bar_held = false))
            .on_mouse_move(cx.listener(|v, e: &MouseMoveEvent, window, _| {
                if e.pressed_button != Some(MouseButton::Left) {
                    v.bar_held = false;
                } else if v.bar_held {
                    v.bar_held = false;
                    window.start_window_move();
                }
            }))
            .on_click(|e, window, _| {
                if cfg!(target_os = "macos") && e.click_count() == 2 {
                    window.titlebar_double_click();
                }
            })
            .when_some(name, |d, name| d.child(div().text_size(px(12.0)).text_color(rgb(0xb4b6b9)).child(name)));
        let mut end = div().flex().items_center().h_full().gap_1();
        if self.page == Page::Home && !cx.global::<Shared>().access.page {
            // (Pause and set up again are the bottom buttons.)
            end = end.child(bar_button("bar-log", IconName::FileText, "Open log").on_click(cx.listener(|_, _, _, _| platform::open_file(&service::log_path()))));
        }
        // The last icon's glyph as far in from the right edge as the traffic
        // lights are from the left (14px; the button keeps about 7px round
        // its glyph's ink); on Windows a step apart from the window's buttons.
        end = end.child(div().w(px(if cfg!(windows) { 6.0 } else { 3.0 })));
        if cfg!(windows) {
            let zoom = if window.is_maximized() { IconName::WindowRestore } else { IconName::WindowMaximize };
            end = end
                .child(caption_button("caption-minimize", IconName::WindowMinimize, WindowControlArea::Min))
                .child(caption_button("caption-maximize", zoom, WindowControlArea::Max))
                .child(caption_button("caption-close", IconName::WindowClose, WindowControlArea::Close));
        }
        let bar = div().flex().flex_none().items_center().h(px(BAR_HEIGHT)).child(held).child(end);
        if over_art { bar } else { bar.bg(rgb(BAR_BG)).border_b_1().border_color(rgb(BAR_LINE)) }
    }
}

/// A model as the page names it: "haiku" is "Haiku"; a full id stays as it is.
fn model_name(model: &str) -> String {
    let mut c = model.chars();
    match c.next() {
        Some(first) if !model.contains('-') => first.to_uppercase().chain(c).collect(),
        _ => model.to_string(),
    }
}

/// The pages' column: in the middle of the window, `ui::COLUMN` wide at most.
fn column() -> Div {
    div().w_full().max_w(px(ui::COLUMN + 64.0)).mx_auto().px_8().flex().flex_col()
}

/// A page with a heading: an optional line above it ("Step 2 of 7"), the
/// heading, a lead paragraph, then `content`, scrolling when it's taller
/// than the window; `footer` stays at the bottom.
#[cfg(target_os = "macos")]
fn page(eyebrow: Option<String>, heading: &str, lead: &str, content: impl IntoElement, footer: Option<Div>) -> Div {
    let mut head = div().flex().flex_col().gap_2();
    if let Some(e) = eyebrow {
        head = head.child(ui::label(&e));
    }
    head = head.child(ui::title(heading.to_string()));
    if !lead.is_empty() {
        head = head.child(ui::body(lead.to_string()));
    }
    div()
        .size_full()
        .flex()
        .flex_col()
        .child(div().flex_1().min_h_0().overflow_y_scrollbar().child(column().pt(px(36.0)).pb_8().gap_6().child(head).child(content)))
        .children(footer)
}

/// A page's footer: a hairline, then `start` and `end` at the column's edges.
#[cfg(target_os = "macos")]
fn footer(start: impl IntoElement, end: impl IntoElement) -> Div {
    div()
        .flex_none()
        .border_t_1()
        .border_color(rgb(ui::LINE))
        .child(column().child(div().h(px(60.0)).flex().items_center().justify_between().child(start).child(end)))
}

/// What the bottom-right button does on this page: its label, whether it
/// can be pressed now, and what pressing it (or Return) does. It's the next
/// useful thing on the page: "Continue" once the step is done, else what
/// gets it done ("Allow microphone", "Sign in to Claude", "Download").
type NextRun = dyn Fn(&mut MainView, &mut Window, &mut Context<MainView>);

#[derive(Clone)]
struct NextStep {
    label: SharedString,
    enabled: bool,
    run: Rc<NextRun>,
}

impl NextStep {
    fn new(label: impl Into<SharedString>, run: impl Fn(&mut MainView, &mut Window, &mut Context<MainView>) + 'static) -> Self {
        Self { label: label.into(), enabled: true, run: Rc::new(run) }
    }

    /// Shown greyed out, with what's happening ("Checking…").
    fn waiting(label: impl Into<SharedString>) -> Self {
        Self { label: label.into(), enabled: false, run: Rc::new(|_, _, _| {}) }
    }

    /// On to step \`to\`.
    fn go(to: usize) -> Self {
        Self::new("Continue", move |v, _, cx| v.go(Page::Onboarding(to), cx))
    }
}

/// What the bottom-left button is.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Left {
    /// Setup: back one step.
    Back,
    /// Home: set Wingsuit up again.
    Setup,
}

impl Left {
    fn label(self) -> &'static str {
        match self {
            Left::Back => "Back",
            Left::Setup => "Set up again",
        }
    }

    /// Its glass button's SF Symbol (macOS).
    fn symbol(self) -> &'static str {
        match self {
            Left::Back => "chevron.left",
            Left::Setup => "gearshape",
        }
    }

    fn icon(self) -> IconName {
        match self {
            Left::Back => IconName::ChevronLeft,
            Left::Setup => IconName::Settings,
        }
    }
}

/// How far the bottom buttons sit from the window's edges, and how tall
/// they are (the same as macOS's glass ones).
const NAV_MARGIN: f32 = 16.0;
const NAV_HEIGHT: f32 = 44.0;

/// One setup page: a heading and a line under it, centred, then \`content\`;
/// it scrolls when it's taller than the window, clear of the bottom buttons.
fn stage(heading: &str, lead: &str, content: impl IntoElement) -> AnyElement {
    let mut head = div().flex().flex_col().items_center().gap_3().child(ui::headline(heading.to_string()));
    if !lead.is_empty() {
        head = head.child(ui::body(lead.to_string()).text_center().max_w(px(480.0)));
    }
    div().size_full().overflow_y_scrollbar().child(
        div()
            .min_h_full()
            .w_full()
            .flex()
            .flex_col()
            .items_center()
            .justify_center()
            .pt(px(BAR_HEIGHT + 24.0))
            .pb(px(NAV_MARGIN * 2.0 + NAV_HEIGHT + 24.0))
            .px_8()
            .child(div().w_full().max_w(px(560.0)).flex().flex_col().items_center().gap_8().child(head).child(div().w_full().child(content))),
    )
    .into_any_element()
}

impl MainView {
    /// The first screen: the halftone aura, the app icon and one line.
    /// (Its button is "Get started", bottom right.)
    fn welcome(&mut self) -> Div {
        self.next = Some(NextStep::new("Get started", |v, _, cx| v.go(Page::Onboarding(1), cx)));
        div()
            .size_full()
            .relative()
            .bg(rgb(0x0a0a0a))
            .child(div().absolute().inset_0().child(art::aura()))
            .child(
                div()
                    .absolute()
                    .inset_0()
                    .flex()
                    .flex_col()
                    .items_center()
                    .justify_center()
                    .pb(px(120.0))
                    .child(ui::logo_tile(64.0))
                    .child(div().mt_6().child(ui::label("Wingsuit")))
                    .child(div().mt_3().child(ui::display("Talk to your computer.")))
                    .child(
                        div()
                            .mt_4()
                            .max_w(px(430.0))
                            .text_center()
                            .text_size(px(15.0))
                            .line_height(px(23.0))
                            .text_color(rgb(ui::MUTED))
                            .child("Say what you want done. Wingsuit sees the screen, clicks and types for you, then gets out of the way."),
                    )
                    .child(div().mt_4().child(ui::small(format!("Speech is transcribed on this {}.", words::COMPUTER)))),
            )
    }

    /// Setup's progress, bottom centre: a long bar for this step, short
    /// ones for the others.
    fn dashes(step: usize) -> Div {
        let mut row = div().flex().gap(px(6.0)).items_center();
        for i in 0..STEPS.len() {
            let (w, color) = match i.cmp(&step) {
                std::cmp::Ordering::Equal => (44.0, ui::TEXT),
                std::cmp::Ordering::Less => (12.0, 0x6b6b6b),
                std::cmp::Ordering::Greater => (12.0, 0x3a3a3a),
            };
            row = row.child(div().w(px(w)).h(px(4.0)).rounded_full().bg(rgb(color)));
        }
        row
    }

    /// The page's bottom: back (bottom left), the progress (middle) and the
    /// next step (bottom right).
    ///
    /// macOS draws the two buttons in glass over the window (`platform::nav`),
    /// but gpui's accessibility tree (VoiceOver, Wingsuit's own agent) only
    /// has what gpui draws. So they're drawn here either way: as the buttons
    /// (Windows, older macOS), or invisible under the glass ones. Either way
    /// they're in the tree as buttons, with their label and key, and pressing
    /// them there does what clicking the glass does.
    fn bottom_bar(&self, step: Option<usize>, left: Option<Left>, key: Option<&'static str>, cx: &mut Context<Self>) -> Div {
        let shown = self.nav.is_none();
        let mut bar = div()
            .absolute()
            .left_0()
            .right_0()
            .bottom_0()
            .h(px(NAV_MARGIN * 2.0 + NAV_HEIGHT))
            .px(px(NAV_MARGIN))
            .flex()
            .items_center()
            .justify_between()
            .children(step.map(|step| div().absolute().inset_0().flex().items_center().justify_center().child(Self::dashes(step))));
        // A translucent pill with a hairline: the glass buttons' stand-in.
        let button = |id: &'static str, label: SharedString, enabled: bool| {
            let b = div()
                .id(id)
                .role(Role::Button)
                .aria_label(label)
                .h(px(NAV_HEIGHT))
                .flex()
                .items_center()
                .justify_center()
                .rounded_full();
            if !shown {
                return b;
            }
            b.bg(rgba(0xffffff14))
                .border_1()
                .border_color(rgba(0xffffff1f))
                .when(enabled, |d| d.cursor_pointer().hover(|s| s.bg(rgba(0xffffff24))).active(|s| s.bg(rgba(0xffffff30))))
        };
        // A screen reader's press runs the button's code itself: gpui's own
        // fallback clicks the middle of the button, which on macOS lands on
        // the glass button above it, outside gpui.
        let this = cx.entity().downgrade();
        bar = bar.child(if let Some(left) = left {
            let view = this.clone();
            button("nav-back", left.label().into(), true)
                .w(px(NAV_HEIGHT))
                .when(left == Left::Back, |b| b.aria_keyshortcuts(words::BACK_SHORTCUT))
                .when(shown, |b| b.child(Icon::new(left.icon()).size(px(18.0)).text_color(rgb(ui::TEXT))))
                .on_click(cx.listener(|v, _, _, cx| v.left_press(cx)))
                .on_a11y_action(AccessibleAction::Click, move |_, _, cx| {
                    let _ = view.update(cx, |v, cx| v.left_press(cx));
                })
                .into_any_element()
        } else {
            div().into_any_element()
        });
        if let Some(next) = &self.next {
            // (Under the glass: the label sizes it, but isn't drawn.)
            let ink = if !shown { rgba(0x00000000) } else if next.enabled { rgb(ui::TEXT) } else { rgb(ui::FAINT) };
            let mut b = button("nav-next", next.label.clone(), next.enabled)
                .min_w(px(132.0))
                .pl(px(22.0))
                .pr(px(if key.is_some() { 12.0 } else { 22.0 }))
                .gap(px(10.0))
                .text_size(px(15.0))
                .font_weight(FontWeight::MEDIUM)
                .text_color(ink)
                .child(next.label.clone());
            if let Some(k) = key {
                b = b.aria_keyshortcuts("Enter").child(
                    div()
                        .flex()
                        .items_center()
                        .justify_center()
                        .min_w(px(22.0))
                        .h(px(22.0))
                        .px(px(5.0))
                        .rounded(px(6.0))
                        .when(shown, |d| d.border_1().border_color(rgba(0xffffff4d)))
                        .text_size(px(12.0))
                        .child(k),
                );
            }
            // Greyed out ("Checking…"): nothing to press, and it says why.
            bar = bar.child(if next.enabled {
                b.on_click(cx.listener(|v, _, window, cx| v.run_next(window, cx))).on_a11y_action(AccessibleAction::Click, move |_, window, cx| {
                    let _ = this.update(cx, |v, cx| v.run_next(window, cx));
                })
            } else {
                b.aria_description("Not available yet")
            });
        }
        bar
    }

    /// "step 2" or "home" (the log).
    fn page_name(&self) -> String {
        match self.page {
            Page::Onboarding(s) => format!("step {s}"),
            Page::Home => "home".into(),
        }
    }

    /// The bottom-left button: back one setup step, or (Home) set up again.
    fn left_press(&mut self, cx: &mut Context<Self>) {
        match self.page {
            Page::Onboarding(_) => self.back(cx),
            Page::Home if !cx.global::<Shared>().access.page => self.go(Page::Onboarding(0), cx),
            Page::Home => {}
        }
    }

    /// Back one setup step.
    fn back(&mut self, cx: &mut Context<Self>) {
        if let Page::Onboarding(step) = self.page
            && step > 0
            && !self.is_recording
        {
            self.go(Page::Onboarding(step - 1), cx);
        }
    }

    /// The bottom-right button (or Return).
    fn run_next(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(next) = self.next.clone()
            && next.enabled
            && !self.is_recording
        {
            (next.run)(self, window, cx);
            cx.notify();
        }
    }

    /// macOS: asks for a permission (macOS's prompt the first time, System
    /// Settings after that).
    #[cfg(target_os = "macos")]
    fn ask(&mut self, p: platform::permissions::Permission) {
        use platform::permissions as perm;
        if perm::undecided(p) || !self.asked.contains(&p) {
            perm::request(p);
            self.asked.push(p);
        } else {
            perm::open_settings(p);
        }
    }

    /// One setup step: what it's about and its controls; its next step is
    /// left in \`self.next\` for the bottom-right button.
    fn onboarding(&mut self, step: usize, cx: &mut Context<Self>) -> AnyElement {
        let cont = NextStep::go(step + 1);
        let (heading, lead, content, next): (&str, String, Div, NextStep) = match STEPS[step] {
            // (Shown by \`welcome\`.)
            Step::Welcome => ("", String::new(), div(), cont),
            Step::Claude => {
                let claude = self.claude.lock().unwrap().clone();
                let (line, word, tone) = match &claude {
                    Claude::Checking => ("Looking for it…".to_string(), "Checking", Tone::Neutral),
                    Claude::Missing => (format!("Not installed on this {}.", words::COMPUTER), "Not found", Tone::Neutral),
                    Claude::SignedOut { version } => (format!("Version {version}, not signed in yet."), "Signed out", Tone::Neutral),
                    Claude::SignedIn { version, method } => (format!("Version {version}, signed in ({method})."), "Ready", Tone::Ok),
                };
                // ("2.1.3 (Claude Code)": the number is enough.)
                let line = line.replace(" (Claude Code)", "");
                let next = match &claude {
                    Claude::SignedIn { .. } => cont,
                    Claude::SignedOut { .. } => NextStep::new("Sign in to Claude", |_, _, _| checks::open_claude_login()),
                    Claude::Missing => NextStep::new("Check again", |v, _, _| v.recheck_claude()),
                    Claude::Checking => NextStep::waiting("Checking…"),
                };
                let mut content = div().flex().flex_col().gap_4().child(ui::group([ui::row("Claude Agent", line).child(ui::pill(word, tone))]));
                match claude {
                    Claude::Missing => content = content.child(ui::body("Install it from claude.com/code, then check again.").text_center()),
                    Claude::SignedOut { .. } => {
                        content = content.child(div().flex().justify_center().child(Button::new("recheck").ghost().label("I've signed in: check again").on_click(cx.listener(|v, _, _, cx| {
                            v.recheck_claude();
                            cx.notify();
                        }))))
                    }
                    _ => {}
                }
                (
                    "Your Claude",
                    "Wingsuit uses your own Claude subscription through Anthropic's official Claude Agent (the claude command). You sign in with Anthropic; Wingsuit never sees your password or token.".into(),
                    content,
                    next,
                )
            }
            #[cfg(target_os = "macos")]
            Step::Access => {
                use platform::permissions::Permission;
                let ax = platform::permissions::granted(Permission::Accessibility);
                let rows = [
                    self.permission_row(Permission::Accessibility, "Accessibility", "Read the controls of other apps, click and type for you. Needed.", cx),
                    self.permission_row(Permission::ScreenRecording, "Screen Recording", "See the screen when the controls aren't enough. macOS may ask you to quit and reopen Wingsuit afterwards.", cx),
                    self.permission_row(Permission::InputMonitoring, "Input Monitoring", "Notice your push-to-talk keys and Esc while another app is in front.", cx),
                ];
                let next = if ax { cont } else { NextStep::new("Allow Accessibility", |v, _, _| v.ask(Permission::Accessibility)) };
                ("Access", "macOS asks you to allow what Wingsuit does for you. Turn each one on; this page updates by itself.".into(), ui::group(rows), next)
            }
            #[cfg(not(target_os = "macos"))]
            Step::Access => ("Access", String::new(), div(), cont),
            Step::Microphone => {
                let mut content = div().flex().flex_col().gap_4();
                #[allow(unused_mut)]
                let mut next = cont;
                #[cfg(target_os = "macos")]
                {
                    use platform::permissions::Permission;
                    // Granted while the meter ran: start it again, it heard nothing before.
                    let granted = platform::permissions::granted(Permission::Microphone);
                    if granted && !self.mic_granted {
                        self.mic = Some(MicMeter::start());
                    }
                    self.mic_granted = granted;
                    content = content.child(ui::group([self.permission_row(Permission::Microphone, "Microphone", "Hear your voice commands.", cx)]));
                    if !granted {
                        next = NextStep::new("Allow microphone", |v, _, _| v.ask(Permission::Microphone));
                    }
                }
                let (level, device) = self
                    .mic
                    .as_ref()
                    .map(|m| (m.level.load(std::sync::atomic::Ordering::Relaxed) as f32 / 1000.0, m.device.lock().unwrap().clone()))
                    .unwrap_or((0.0, "Starting…".into()));
                content = content.child(
                    ui::card()
                        .p_5()
                        .gap_4()
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .justify_between()
                                .gap_4()
                                .child(div().min_w_0().truncate().text_size(px(14.0)).font_weight(FontWeight::MEDIUM).child(device))
                                .child(ui::small(if level > 0.02 { "Hearing you" } else { "Waiting for your voice" })),
                        )
                        // (Speech sits low on a linear scale.)
                        .child(ui::meter(level.sqrt())),
                );
                ("Microphone", "Say something: the meter should move. Wingsuit uses your default input device.".into(), content, next)
            }
            #[cfg(target_os = "macos")]
            Step::Speech => {
                use platform::permissions::Permission;
                let allowed = platform::permissions::granted(Permission::SpeechRecognition);
                if allowed && *self.speech.lock().unwrap() == SpeechCheck::NotRun {
                    checks::start_speech_check(self.speech.clone());
                }
                let check = self.speech.lock().unwrap().clone();
                let (line, word, tone) = match &check {
                    SpeechCheck::NotRun => ("Checked once Speech Recognition is allowed.".to_string(), "Waiting", Tone::Neutral),
                    SpeechCheck::Checking => ("Loading the recognizer…".to_string(), "Checking", Tone::Neutral),
                    SpeechCheck::Ready(lang) => (format!("Ready ({lang})."), "Installed", Tone::Ok),
                    SpeechCheck::Failed(e) => (e.clone(), "Not ready", Tone::Error),
                };
                let next = match (&check, allowed) {
                    (_, false) => NextStep::new("Allow speech recognition", |v, _, _| v.ask(Permission::SpeechRecognition)),
                    (SpeechCheck::Ready(_), true) => cont,
                    (SpeechCheck::Failed(_), true) => NextStep::new("Open Keyboard settings", |_, _, _| platform::permissions::open_dictation_settings()),
                    _ => NextStep::waiting("Checking…"),
                };
                let rows = [
                    self.permission_row(Permission::SpeechRecognition, "Speech Recognition", "Turn what you say into text, on this Mac.", cx),
                    ui::row("On-device recognizer", line).child(ui::pill(word, tone)),
                ];
                let mut content = div().flex().flex_col().gap_4().child(ui::group(rows));
                if matches!(check, SpeechCheck::Failed(_)) {
                    let slot = self.speech.clone();
                    content = content
                        .child(ui::body("Recognition needs Dictation turned on for your language (System Settings > Keyboard > Dictation): that installs the on-device model.").text_center())
                        .child(div().flex().justify_center().child(Button::new("speech-again").ghost().label("Check again").on_click(cx.listener(move |_, _, _, cx| {
                            checks::start_speech_check(slot.clone());
                            cx.notify();
                        }))));
                }
                (
                    "Speech recognition",
                    "Wingsuit transcribes speech on this Mac with Apple's on-device recognizer: nothing to download, and audio never leaves the Mac.".into(),
                    content,
                    next,
                )
            }
            #[cfg(not(target_os = "macos"))]
            Step::Speech => {
                let d = self.download.lock().unwrap().clone();
                let installed = d.finished && d.error.is_none();
                let downloading = d.total > 0 && !d.finished;
                let download = |label: &'static str| {
                    NextStep::new(label, |v, _, _| {
                        *v.download.lock().unwrap() = Download::default();
                        checks::start_download(v.download.clone());
                    })
                };
                let (model, next) = if installed {
                    (ui::row("Speech model", "NVIDIA Parakeet, on this PC.").child(ui::pill("Installed", Tone::Ok)), cont)
                } else if downloading {
                    let pct = d.done * 100 / d.total.max(1);
                    (
                        ui::row("Speech model", format!("Downloading: {} of {} MB", d.done / 1_000_000, d.total / 1_000_000)).child(ui::pill("Downloading", Tone::Neutral)),
                        NextStep::waiting(format!("Downloading… {pct}%")),
                    )
                } else if d.error.is_some() {
                    (ui::row("Speech model", "A one-time download of about 490 MB.").child(ui::pill("Failed", Tone::Error)), download("Try again"))
                } else {
                    (ui::row("Speech model", "A one-time download of about 490 MB.").child(ui::pill("Not installed", Tone::Neutral)), download("Download"))
                };
                let mut content = div().flex().flex_col().gap_4().child(ui::group([model]));
                if downloading {
                    content = content.child(ui::meter(d.done as f32 / d.total.max(1) as f32));
                } else if let Some(e) = &d.error {
                    content = content.child(ui::body(e.clone()).text_center());
                }
                (
                    "Speech recognition",
                    "Wingsuit transcribes speech on this PC with NVIDIA Parakeet (25 languages, including Italian). Audio never leaves the PC.".into(),
                    content,
                    next,
                )
            }
            Step::Activation => (
                "How you start talking",
                "Hold your push-to-talk shortcut while you speak, or just say \"Wingsuit\" (or \"Hey Wingsuit\") followed by what you want.".into(),
                ui::group(self.talk_rows(false, cx)),
                if self.is_recording { NextStep::waiting("Press your keys…") } else { cont },
            ),
            Step::TryIt => {
                let status = cx.global::<Shared>().service.status.lock().unwrap().clone();
                let keys = checks::shortcut_label(&cx.global::<Shared>().settings.activation.ptt_keys);
                let mut content = div().flex().flex_col().gap_6().child(self.now_card(&status, false, cx));
                if !status.history.is_empty() {
                    content = content.child(ui::section("So far", Self::history(&status, 3)));
                }
                ("Try it", format!("Hold {keys}, say {}, and let go. The screen edges glow while Wingsuit listens.", words::TRY_SAYING), content, cont)
            }
            Step::Done => (
                "You're set",
                "Wingsuit keeps listening when you close this window.".into(),
                ui::group([
                    ui::row(format!("It lives in the {}", words::TRAY), format!("Look for the Wingsuit icon, {}. Open this window from there to change settings.", words::TRAY_WHERE)),
                    ui::row("Stop it any time", "Press Esc or move the mouse while Wingsuit is working."),
                    ui::row("It asks before risky clicks", "Deleting, sending and paying wait for your yes."),
                ]),
                NextStep::new("Finish", |v, window, cx| v.finish_onboarding(window, cx)),
            ),
        };
        self.next = Some(next);
        stage(heading, &lead, content)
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
        let rows = [
            self.permission_row(Permission::Accessibility, "Accessibility", "Read the controls of other apps, click and type for you. Needed.", cx),
            self.permission_row(Permission::Microphone, "Microphone", "Hear your voice commands. Needed.", cx),
            self.permission_row(Permission::SpeechRecognition, "Speech Recognition", "Turn what you say into text, on this Mac. Needed.", cx),
            self.permission_row(Permission::ScreenRecording, "Screen Recording", "See the screen when the controls aren't enough. macOS may ask you to quit and reopen Wingsuit afterwards.", cx),
        ];
        let state = if blocked {
            div().flex().gap_3().items_center().child(ui::pill("Not listening", Tone::Error)).child(ui::body(format!("Waiting for {waiting}.")))
        } else {
            div().flex().gap_3().items_center().child(ui::pill("Listening", Tone::Ok)).child(ui::body("Wingsuit works again; without Screen Recording it can't see the screen."))
        };
        let bottom = (!blocked).then(|| {
            footer(
                div(),
                Button::new("access-skip").primary().label("Continue without it").on_click(cx.listener(|_, _, _, cx| {
                    cx.global_mut::<Shared>().access.page = false;
                    cx.notify();
                })),
            )
        });
        page(
            None,
            "Wingsuit needs access again",
            "macOS turned off some of Wingsuit's permissions, as it does when the app is updated. Turn them back on; Wingsuit starts listening again by itself.",
            div().flex().flex_col().gap_4().child(ui::group(rows)).child(state),
            bottom,
        )
    }

    /// Windows asks for no permissions: never shown.
    #[cfg(not(target_os = "macos"))]
    fn access(&mut self, _cx: &mut Context<Self>) -> Div {
        div()
    }

    /// macOS: one permission with its live status, or a button that shows
    /// macOS's prompt the first time and opens System Settings after that.
    #[cfg(target_os = "macos")]
    fn permission_row(&mut self, p: platform::permissions::Permission, name: &str, why: &str, cx: &mut Context<Self>) -> Div {
        use platform::permissions as perm;
        let row = ui::row(name.to_string(), why.to_string());
        if perm::granted(p) {
            return row.child(ui::pill("Allowed", Tone::Ok));
        }
        let prompt = perm::undecided(p) || !self.asked.contains(&p);
        let id = SharedString::from(format!("perm-{name}"));
        row.child(Button::new(id).small().label(if prompt { "Allow" } else { "Open System Settings" }).on_click(cx.listener(move |v, _, _, cx| {
            v.ask(p);
            cx.notify();
        })))
    }

    /// How you start talking: the push-to-talk shortcut and the wake word.
    /// `live` (Home): a change restarts listening with it.
    fn talk_rows(&mut self, live: bool, cx: &mut Context<Self>) -> Vec<Div> {
        let act = cx.global::<Shared>().settings.activation.clone();
        vec![
            ui::row("Push-to-talk", "Hold these keys while you speak.").child(
                ui::controls().gap_3().child(ui::key_chips(&act.ptt_keys)).child(
                    Button::new("record")
                        .small()
                        .label(if self.is_recording { "Press your keys…" } else { "Change" })
                        .disabled(self.is_recording)
                        .on_click(cx.listener(|v, _, _, cx| v.record(cx))),
                ),
            ),
            ui::row("\"Hey Wingsuit\"", format!("Say its name instead of holding keys. Recognized on this {}.", words::COMPUTER)).child(
                Switch::new("wake").checked(act.wake_word).on_click(cx.listener(move |_, checked: &bool, _, cx| {
                    let s = cx.global_mut::<Shared>();
                    s.settings.activation.wake_word = *checked;
                    s.settings.save();
                    if live {
                        s.listen();
                    }
                    cx.notify();
                })),
            ),
        ]
    }

    /// What Wingsuit is doing right now, big: its state as a pill, the line
    /// that matters (what it hears, what it's doing, what it asks), and what
    /// you can do about it. `home`: also paused and stopped, with a way back.
    fn now_card(&self, status: &service::Status, home: bool, cx: &mut Context<Self>) -> Div {
        let shared = cx.global::<Shared>();
        let (keys, wake) = (shared.settings.activation.ptt_keys.clone(), shared.settings.activation.wake_word);
        let (paused, running) = (shared.paused, shared.service.running());
        let quoted = |t: &str| format!("\u{201c}{}\u{201d}", t.trim());
        let stop_hint = "Esc or move the mouse to stop.";
        // (pill, headline, what's under it, a button)
        let (word, tone, headline, hint, action): (&str, Tone, Div, Div, Option<Button>) = if let Some(e) = &status.error {
            (
                "Problem",
                Tone::Error,
                ui::title("Something went wrong"),
                ui::body(e.clone()),
                Some(Button::new("now-log").label("Open log").on_click(cx.listener(|_, _, _, _| platform::open_file(&service::log_path())))),
            )
        } else if home && paused {
            (
                "Paused",
                Tone::Neutral,
                ui::title("Wingsuit is taking a break"),
                ui::body("It isn't listening: your shortcut and the wake word do nothing until you resume."),
                // (Resume is the bottom-right button.)
                None,
            )
        } else if home && !running && !demo() {
            (
                "Not listening",
                Tone::Error,
                ui::title("Wingsuit stopped by itself"),
                ui::body("The log says why. Starting it again usually does it."),
                // (Start again is the bottom-right button.)
                None,
            )
        } else {
            match status.state {
                State::Stopped => ("Starting", Tone::Neutral, ui::title("Getting ready…"), ui::body("One moment."), None),
                State::Idle => {
                    let hint = if keys.is_empty() {
                        ui::body(if wake { "Say \"Hey Wingsuit\", then what you want." } else { "Pick a push-to-talk shortcut below to start." })
                    } else {
                        div()
                            .flex()
                            .flex_wrap()
                            .items_center()
                            .gap_2()
                            .child(ui::body("Hold"))
                            .child(ui::key_chips(&keys))
                            .child(ui::body(if wake { "and speak, or just say \"Hey Wingsuit\"." } else { "and speak." }))
                    };
                    ("Ready", Tone::Ok, ui::title("Ready when you are"), hint, None)
                }
                State::Listening => {
                    let line = match &status.partial {
                        Some(p) => ui::title(p.clone()),
                        None => ui::title("Listening…").text_color(rgb(ui::FAINT)),
                    };
                    ("Listening", Tone::Ok, line, ui::body("Say what you want done."), None)
                }
                State::Working => {
                    let doing = match &status.last_action {
                        Some(a) => div().flex().flex_col().gap_1().child(ui::body(a.clone()).text_color(rgb(ui::MINT))).child(ui::small(stop_hint)),
                        None => ui::body(format!("On it. {stop_hint}")),
                    };
                    ("Working", Tone::Ok, ui::title(quoted(status.heard.as_deref().unwrap_or("…"))), doing, None)
                }
                State::Asking => (
                    "Waiting for your answer",
                    Tone::Ask,
                    ui::title(status.question.clone().unwrap_or_default()).text_color(rgb(ui::AMBER)),
                    ui::body("Answer out loud. Esc cancels."),
                    None,
                ),
            }
        };
        let mut top = div().flex().items_center().justify_between().child(ui::pill(word, tone));
        if home && status.commands > 0 {
            top = top.child(ui::small(format!("{} {} this session", status.commands, if status.commands == 1 { "command" } else { "commands" })));
        }
        let mut c = ui::card().p_6().gap_4().child(top).child(div().flex().flex_col().gap_2().child(headline).child(hint));
        if let Some(b) = action {
            c = c.child(div().flex().child(b));
        }
        c
    }

    /// The last `n` commands, newest first: how each ended, what was asked,
    /// what Wingsuit said about it, and when.
    fn history(status: &service::Status, n: usize) -> Div {
        use service::Outcome;
        ui::group(status.history.iter().rev().take(n).map(|c| {
            let (word, color) = match c.outcome {
                None => ("Working", ui::MINT),
                Some(Outcome::Done) => ("Done", ui::MINT),
                Some(Outcome::Failed) => ("Couldn't", ui::ROSE),
                Some(Outcome::Stopped) => ("Stopped", ui::FAINT),
                Some(Outcome::Unfinished) => ("Not finished", ui::FAINT),
            };
            let mut text = div().flex_1().min_w_0().flex().flex_col().gap(px(2.0)).child(div().truncate().text_size(px(14.0)).line_height(px(20.0)).child(c.text.clone()));
            if let Some(note) = &c.note {
                text = text.child(div().truncate().text_size(px(13.0)).line_height(px(18.0)).text_color(rgb(ui::MUTED)).child(note.clone()));
            }
            div()
                .flex()
                .items_center()
                .gap_3()
                .px_5()
                .py_3()
                .child(div().flex_none().size(px(7.0)).rounded_full().bg(rgb(color)))
                .child(text)
                .child(ui::small(format!("{word} \u{b7} {}", ui::ago(c.at.elapsed()))).flex_none())
        }))
    }

    /// What Wingsuit remembers: (apps, tips, recipes), read from its folder
    /// at most every 2 s (the window redraws many times a second).
    fn memory_stats(&mut self) -> (usize, usize, usize) {
        match self.memory {
            Some((stats, at)) if at.elapsed() < Duration::from_secs(2) => stats,
            _ => {
                let stats = wingsuit_agent::memory::Memory::default().stats();
                self.memory = Some((stats, std::time::Instant::now()));
                stats
            }
        }
    }

    /// Home: what Wingsuit is doing now and what you asked for lately, then
    /// its settings by what they're about (how you talk to it, what it does
    /// while it works, what it remembers). Pause, set up again and
    /// the log are in the title bar.
    fn home(&mut self, cx: &mut Context<Self>) -> Div {
        let shared = cx.global::<Shared>();
        let status = shared.service.status.lock().unwrap().clone();
        let agent = shared.settings.agent.clone();
        let (apps, tips, recipes) = self.memory_stats();
        let plural = |n: usize, one: &str| format!("{n} {one}{}", if n == 1 { "" } else { "s" });

        let work = ui::group([
            ui::row("Ask before risky clicks", "Deleting, sending, paying and the like wait for your yes.").child(Switch::new("confirm").checked(!agent.yes).on_click(cx.listener(
                |_, checked: &bool, _, cx| {
                    let s = cx.global_mut::<Shared>();
                    s.settings.agent.yes = !*checked;
                    s.settings.save();
                    s.listen();
                    cx.notify();
                },
            ))),
            ui::row("Show the agent cursor", "A dot shows where Wingsuit is clicking; your own pointer hides meanwhile.").child(Switch::new("cursor").checked(!agent.no_overlay).on_click(
                cx.listener(|_, checked: &bool, _, cx| {
                    let s = cx.global_mut::<Shared>();
                    s.settings.agent.no_overlay = !*checked;
                    s.settings.save();
                    s.listen();
                    cx.notify();
                }),
            )),
        ]);

        // Forgetting takes a second click within 4 s.
        let armed = self.forget_armed.is_some_and(|t| t.elapsed() < Duration::from_secs(4));
        let memory = ui::group([
            ui::row("Learn and reuse", "Wingsuit remembers what worked in each app and website, so it doesn't have to work it out again.").child(
                Switch::new("memory").checked(agent.memory).on_click(cx.listener(|_, checked: &bool, _, cx| {
                    let s = cx.global_mut::<Shared>();
                    s.settings.agent.memory = *checked;
                    s.settings.save();
                    s.listen();
                    cx.notify();
                })),
            ),
            ui::row(
                format!("{}, {}, {}", plural(apps, "app"), plural(tips, "tip"), plural(recipes, "recipe")),
                format!("Plain files in a folder on this {}.", words::COMPUTER),
            )
            .child(
                ui::controls()
                    .child(Button::new("memdir").small().label("Open folder").on_click(cx.listener(|_, _, _, _| {
                        let dir = wingsuit_agent::memory::Memory::default().dir().clone();
                        let _ = std::fs::create_dir_all(&dir);
                        platform::open_folder(&dir);
                    })))
                    .child(Button::new("forget").small().map(|b| if armed { b.danger() } else { b }).label(if armed { "Really forget?" } else { "Forget everything" }).on_click(cx.listener(move |v, _, _, cx| {
                        if armed {
                            wingsuit_agent::memory::Memory::default().forget_all();
                            v.forget_armed = None;
                            v.memory = None;
                        } else {
                            v.forget_armed = Some(std::time::Instant::now());
                        }
                        cx.notify();
                    }))),
            ),
        ]);

        let recent = if status.history.is_empty() {
            ui::card().px_5().py_4().child(ui::body("Nothing yet. What you ask for shows up here, with how it went."))
        } else {
            Self::history(&status, 5)
        };

        // Bottom right: what to do about Wingsuit's state (Resume, Start
        // again), else Pause.
        let (paused, running) = (cx.global::<Shared>().paused, cx.global::<Shared>().service.running());
        self.next = Some(if paused {
            NextStep::new("Resume", |_, _, cx| toggle_pause(cx))
        } else if !running && !demo() {
            NextStep::new("Start again", |_, _, cx| cx.global_mut::<Shared>().listen())
        } else {
            NextStep::new("Pause", |_, _, cx| toggle_pause(cx))
        });

        div().size_full().child(div().size_full().overflow_y_scrollbar().child(
            column()
                .pt(px(BAR_HEIGHT + 20.0))
                .pb(px(NAV_MARGIN * 2.0 + NAV_HEIGHT + 24.0))
                .gap_8()
                .child(self.now_card(&status, true, cx))
                .child(ui::section("Recent", recent))
                .child(ui::section("Talking to Wingsuit", ui::group(self.talk_rows(true, cx))))
                .child(ui::section("While it works", work))
                .child(ui::section("Memory", memory))
                .child(
                    div().flex().justify_center().child(ui::small(format!(
                        "Quick commands run on {}; {} takes over when it needs to see the screen.",
                        model_name(agent.model.as_deref().unwrap_or("haiku")),
                        model_name(&agent.smart_model)
                    ))),
                ),
        ))
    }
}