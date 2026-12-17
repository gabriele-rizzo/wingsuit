//! Wingsuit desktop app.
//!
//! Open it once: onboarding checks Claude Code, the microphone and the speech
//! model, and lets you pick a push-to-talk shortcut and the "Hey Wingsuit"
//! wake word. After that Wingsuit lives in the tray: closing the window keeps
//! it listening, and the tray menu opens the settings again.

#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod art;
mod checks;
mod instance;
mod service;
mod settings;
mod tray;

use std::sync::{Arc, Mutex};
use std::time::Duration;

use gpui_kit::component::button::{Button, ButtonVariants};
use gpui_kit::component::progress::Progress;
use gpui_kit::component::switch::Switch;
use gpui_kit::component::theme::{Theme, ThemeMode};
use gpui_kit::base::Disableable;
use gpui_kit::*;

use checks::{Claude, Download, MicMeter};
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
}

/// `--preview home` or `--preview 0`..`6` (an onboarding step).
fn preview_arg() -> Option<Page> {
    let args: Vec<String> = std::env::args().collect();
    let i = args.iter().position(|a| a == "--preview")?;
    match args.get(i + 1).map(String::as_str) {
        Some("home") | None => Some(Page::Home),
        Some(n) => n.parse::<usize>().ok().map(|s| Page::Onboarding(s.min(STEPS.len() - 1))),
    }
}

impl Global for Shared {}

fn main() {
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
    gpui_kit::application().with_assets(gpui_kit::assets::Assets).run(move |cx| {
        gpui_kit::init(cx);
        Theme::change(ThemeMode::Dark, None, cx);
        let settings = AppSettings::load();
        let preview = preview_arg();
        if preview.is_some() {
            cx.set_global(Shared { settings, service: Service::new(), tray: None, paused: true, window: None, preview, instance: None });
            open_main_window(cx);
            return;
        }
        let mut service = Service::new();
        if settings.onboarded {
            service.start(settings.activation.clone(), settings.agent.clone());
        }
        let onboarded = settings.onboarded;
        let tray = tray::Tray::new(toggles(&settings)).ok();
        cx.set_global(Shared { settings, service, tray, paused: false, window: None, preview: None, instance: single.take() });

        // Tray menu clicks.
        cx.spawn(async move |cx| {
            loop {
                cx.background_executor().timer(Duration::from_millis(120)).await;
                let quit = cx
                    .update(|cx| {
                        refresh_tray(cx);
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
                                tray::TrayAction::StopTask => wingsuit_windows::stop::request(),
                                tray::TrayAction::WakeWord(on) => change_settings(cx, |s| s.activation.wake_word = on),
                                tray::TrayAction::AgentCursor(on) => change_settings(cx, |s| s.agent.no_overlay = !on),
                                tray::TrayAction::ConfirmRisky(on) => change_settings(cx, |s| s.agent.yes = !on),
                                tray::TrayAction::OpenLog => {
                                    use std::os::windows::process::CommandExt;
                                    let _ = std::process::Command::new("notepad.exe").arg(service::log_path()).creation_flags(0x0800_0000).spawn();
                                }
                                tray::TrayAction::Quit => quit = true,
                            }
                        }
                        quit
                    });
                if quit {
                    cx.update(|cx| {
                        cx.global_mut::<Shared>().service.stop();
                        cx.quit();
                    });
                    break;
                }
            }
        })
        .detach();

        if !onboarded {
            open_main_window(cx);
        }
    });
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
    if !s.paused {
        let (a, g) = (s.settings.activation.clone(), s.settings.agent.clone());
        s.service.start(a, g);
    }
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
    let (state, text) = if let Some(e) = &status.error {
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
                if s.settings.activation.wake_word { format!("Ready: say \"Hey Wingsuit\" or hold {keys}") } else { format!("Ready: hold {keys} to talk") },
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
        let (a, g) = (s.settings.activation.clone(), s.settings.agent.clone());
        s.service.start(a, g);
    }
}

fn open_main_window(cx: &mut App) {
    if let Some(w) = cx.global::<Shared>().window
        && w.update(cx, |_, window, _| window.activate_window()).is_ok()
    {
        return;
    }
    let bounds = Bounds::centered(None, size(px(760.0), px(600.0)), cx);
    let options = WindowOptions {
        window_bounds: Some(WindowBounds::Windowed(bounds)),
        titlebar: Some(TitlebarOptions { title: Some("Wingsuit".into()), ..Default::default() }),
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

const STEPS: [&str; 7] = ["Welcome", "Claude", "Microphone", "Speech", "Activation", "Try it", "Done"];

struct MainView {
    page: Page,
    claude: Arc<Mutex<Claude>>,
    mic: Option<MicMeter>,
    download: Arc<Mutex<Download>>,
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
            download: Arc::new(Mutex::new(Download { finished: checks::models_installed(), ..Default::default() })),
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
        self.mic = if page == Page::Onboarding(2) { Some(MicMeter::start()) } else { None };
        if page == Page::Onboarding(5) {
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
            Page::Home => self.home(cx).into_any_element(),
        };
        div().size_full().bg(rgb(0x0b0b0c)).text_color(rgb(0xfafafa)).flex().flex_col().child(content)
    }
}

impl MainView {
    /// The first screen: the halftone aura, one line, one button.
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
                    .pt(px(132.0))
                    .gap_4()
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
            .child(div().absolute().top(px(28.0)).left_0().right_0().flex().justify_center().child(Self::dots(0)))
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
        for (i, name) in STEPS.iter().enumerate() {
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

        let panel = match step {
            0 => card()
                .child(title("Talk to your computer"))
                .child(body("Wingsuit lets you control any app by voice. It sees the screen, clicks and types for you, and stays out of the way in the tray."))
                .child(body("Speech is transcribed on this PC; nothing you say leaves it unless you're giving Wingsuit an instruction."))
                .child(nav(false, "Get started", true, cx)),
            1 => {
                let claude = self.claude.lock().unwrap().clone();
                let (line, ok) = match &claude {
                    Claude::Checking => ("Checking Claude Code…".to_string(), false),
                    Claude::Missing => ("Claude Code isn't installed.".to_string(), false),
                    Claude::SignedOut { version } => (format!("Claude Code {version} found, but you're not signed in."), false),
                    Claude::SignedIn { version, method } => (format!("Claude Code {version}, signed in ({method})."), true),
                };
                let mut c = card()
                    .child(title("Your Claude"))
                    .child(body("Wingsuit uses your own Claude subscription through the official Claude Code app. You sign in with Anthropic; Wingsuit never sees your password or token."))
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
            2 => {
                let (level, device) = self
                    .mic
                    .as_ref()
                    .map(|m| (m.level.load(std::sync::atomic::Ordering::Relaxed) as f32 / 10.0, m.device.lock().unwrap().clone()))
                    .unwrap_or((0.0, "(starting…)".into()));
                card()
                    .child(title("Microphone"))
                    .child(body("Say something: the bar should move. Wingsuit uses your default input device."))
                    .child(div().text_sm().child(device))
                    .child(Progress::new("mic-level").value(level))
                    .child(nav(true, "Next", true, cx))
            }
            3 => {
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
            4 => {
                let act = cx.global::<Shared>().settings.activation.clone();
                card()
                    .child(title("How you start talking"))
                    .child(body("Hold your push-to-talk shortcut while you speak, or just say \"Hey Wingsuit\" followed by what you want."))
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
            5 => {
                let status = cx.global::<Shared>().service.status.lock().unwrap().clone();
                let keys = checks::shortcut_label(&cx.global::<Shared>().settings.activation.ptt_keys);
                card()
                    .child(title("Try it"))
                    .child(body(&format!("Hold {keys}, say \"open the start menu\" or \"press clear\" in Calculator, and let go. The screen edges glow while Wingsuit listens.")))
                    .child(self.status_view(&status))
                    .child(nav(true, "Next", true, cx))
            }
            _ => card()
                .child(title("You're set"))
                .child(body("Wingsuit now lives in the tray (bottom-right, the white dot). It keeps listening when you close this window. Open it from the tray to change settings."))
                .child(body("Press Esc or move the mouse to stop Wingsuit at any time."))
                .child(nav(true, "Finish", true, cx)),
        };

        div()
            .size_full()
            .p_8()
            .flex()
            .flex_col()
            .gap_6()
            .child(div().flex().justify_between().items_center().child(div().text_lg().font_weight(FontWeight::SEMIBOLD).child("Wingsuit")).child(Self::stepper(step)))
            .child(panel)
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
                    .child(div().text_lg().font_weight(FontWeight::SEMIBOLD).child("Wingsuit"))
                    .child(
                        div()
                            .flex()
                            .gap_2()
                            .child(Button::new("pause").label(if paused { "Resume" } else { "Pause" }).on_click(cx.listener(|_, _, _, cx| {
                                toggle_pause(cx);
                                cx.notify();
                            })))
                            .child(Button::new("onboard").label("Setup again").on_click(cx.listener(|v, _, _, cx| v.go(Page::Onboarding(0), cx))))
                            .child(Button::new("openlog").label("Open log").on_click(cx.listener(|_, _, _, _| {
                                use std::os::windows::process::CommandExt;
                                let _ = std::process::Command::new("notepad.exe").arg(service::log_path()).creation_flags(0x0800_0000).spawn();
                            }))),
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
                        if !s.paused {
                            let (a, g) = (s.settings.activation.clone(), s.settings.agent.clone());
                            s.service.start(a, g);
                        }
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
                        if !s.paused {
                            let (a, g) = (s.settings.activation.clone(), s.settings.agent.clone());
                            s.service.start(a, g);
                        }
                        cx.notify();
                    })))
                    .child(
                        div()
                            .flex()
                            .gap_2()
                            .child(Button::new("memdir").label("Open memory folder").on_click(cx.listener(|_, _, _, _| {
                                use std::os::windows::process::CommandExt;
                                let dir = wingsuit_agent::memory::Memory::default().dir().clone();
                                let _ = std::fs::create_dir_all(&dir);
                                let _ = std::process::Command::new("explorer.exe").arg(dir).creation_flags(0x0800_0000).spawn();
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
