#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod ble;
mod hidhide;
mod output;
mod pipeline;
mod protocol;
mod state;
mod storage;
mod usb;

use anyhow::{Context as _, Result};
use futures::StreamExt;
use futures::channel::mpsc::UnboundedReceiver;
use gpui::{
    App, Bounds, Context, Div, FontWeight, SharedString, Stateful, Subscription, TitlebarOptions, Window, WindowBounds,
    WindowOptions, div, prelude::*, px, relative, rgb, rgba, size,
};
use output::OutputMode;
use pipeline::Slot;
use state::{Connected, Notice, Settings, Shared, Status, Tone};
use std::path::PathBuf;

/// Also how a second copy finds this one's window.
const TITLE: &str = "NX2 Virtual Pad";

const BG: u32 = 0x17181c;
const GROUP: u32 = 0x222429;
const BORDER: u32 = 0x31343c;
const TEXT: u32 = 0xeceef2;
const MUTED: u32 = 0x8b8f9a;
const FAINT: u32 = 0x5c606b;
const ACCENT: u32 = 0xe4896e;
const NINTENDO_RED: u32 = 0xe60012;
const OK: u32 = 0x6cc28a;
const WARN: u32 = 0xe0b25c;
const ERR: u32 = 0xe06c6c;

/// Window padding; toasts keep the same distance from the edges.
const PAGE: f32 = 20.;
/// Horizontal padding inside every row.
const ROW_X: f32 = 12.;
/// Corner radius of groups, tiles and toasts.
const RADIUS: f32 = 8.;
/// The output picker's segments sit this far inside its track, with matching corners.
const SEGMENT_INSET: f32 = 3.;
const SEGMENT_RADIUS: f32 = RADIUS - SEGMENT_INSET;

struct MainView {
    shared: Shared,
    /// This run's log; `None` when logging to the console.
    log_file: Option<PathBuf>,
    _activation: Subscription,
}

/// One consistent copy of the shared state per frame.
struct Snapshot {
    status: Status,
    notice: Option<Notice>,
    active: Option<OutputMode>,
    /// Per `OutputMode::ALL`: its driver is installed.
    drivers: [bool; 4],
    hidhide: bool,
    hidden: bool,
    controllers: Vec<Connected>,
}

impl MainView {
    fn new(
        shared: Shared,
        mut changes: UnboundedReceiver<()>,
        log_file: Option<PathBuf>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        // Workers run on their own threads; redraw once per burst of changes.
        cx.spawn(async move |this, cx| {
            while changes.next().await.is_some() {
                while changes.try_recv().is_ok() {}
                if this.update(cx, |_, cx| cx.notify()).is_err() {
                    break;
                }
            }
        })
        .detach();
        // Picks up a driver installed while the app runs, say from a "Get it" link.
        let activation = cx.observe_window_activation(window, |this, window, _| {
            if window.is_window_active() {
                detect_drivers(&this.shared);
            }
        });
        Self { shared, log_file, _activation: activation }
    }

    fn controllers(&self, s: &Snapshot) -> Div {
        if s.controllers.is_empty() {
            let (title, detail) = match &s.status {
                Status::Starting => ("Starting…".into(), "Looking for the Bluetooth adapter.".into()),
                Status::Connecting(step) => ("Connecting…".into(), step.clone().into()),
                _ => (
                    "No Controller Connected".into(),
                    "Hold the SYNC button on the controller you'd like to pair, or plug in a Pro Controller with a USB cable."
                        .into(),
                ),
            };
            return group().child(empty_state(title, detail));
        }
        let active = s.active.is_some();
        let rows = group()
            .children(s.controllers.iter().enumerate().map(|(i, c)| controller_row(c, active).when(i > 0, separator)));
        match s.controllers.as_slice() {
            [c] if let Some(partner) = c.slot.partner() => rows.child(caption_row(format!(
                "Held sideways. Hold SYNC on the {} to use them as a pair.",
                partner.name()
            ))),
            _ => rows,
        }
    }

    fn output(&self, s: &Snapshot, cx: &mut Context<Self>) -> Div {
        let settings = &self.shared.settings;
        let mode = settings.mode();
        let ready = |m: OutputMode| s.drivers[m.to_u8() as usize];

        let modes =
            div().flex().p(px(SEGMENT_INSET)).rounded(px(RADIUS)).bg(rgb(BG)).children(OutputMode::ALL.map(|m| {
                let selected = m == mode;
                div()
                    .id(("mode", m.to_u8() as usize))
                    .flex_1()
                    .flex()
                    .justify_center()
                    .py_1()
                    .rounded(px(SEGMENT_RADIUS))
                    .cursor_pointer()
                    .text_color(rgb(if selected {
                        TEXT
                    } else if ready(m) {
                        MUTED
                    } else {
                        FAINT
                    }))
                    .when(selected, |d| d.bg(rgb(BORDER)).font_weight(FontWeight::SEMIBOLD))
                    .when(!selected, |d| d.hover(|d| d.text_color(rgb(TEXT))))
                    .child(m.label())
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.shared.change_settings(|s| s.set_mode(m));
                        cx.notify();
                    }))
            }));

        let state = if !ready(mode) {
            let (driver, url) = match mode {
                OutputMode::Native => ("usbip-win2", "https://github.com/vadimgrn/usbip-win2/releases"),
                _ => ("WinUHid", "https://github.com/lurebat/WinUHid/releases"),
            };
            line(WARN, format!("Needs the {driver} driver")).child(
                div()
                    .id("get-driver")
                    .text_color(rgb(ACCENT))
                    .cursor_pointer()
                    .hover(|d| d.underline())
                    .child("Get it ↗")
                    .on_click(cx.listener(move |_, _, _, cx| cx.open_url(url))),
            )
        } else if s.active == Some(mode) {
            line(OK, format!("{} plugged in", mode.device_name()))
        } else {
            line(FAINT, "Plugs in when a controller connects".into()).text_color(rgb(MUTED))
        };

        group()
            .child(div().px(px(ROW_X)).py_2().child(modes))
            .child(row().child(state.flex_1()).map(separator))
            .when(mode == OutputMode::Xbox, |d| {
                d.child(
                    toggle_row(
                        "positional",
                        "Face buttons by position",
                        "Switch B acts as Xbox A",
                        settings.positional(),
                    )
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.shared.change_settings(Settings::toggle_positional);
                        cx.notify();
                    })),
                )
            })
            .when(s.hidhide, |d| {
                let detail = if s.hidden {
                    "Hidden now: games only see the virtual controller"
                } else {
                    "Applies while a Pro Controller is plugged in"
                };
                d.child(
                    toggle_row("hide", "Hide the wired controller from games", detail, settings.hide_real()).on_click(
                        cx.listener(|this, _, _, cx| {
                            this.shared.change_settings(Settings::toggle_hide_real);
                            cx.notify();
                        }),
                    ),
                )
            })
    }
}

impl Render for MainView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let s = self.shared.read(|i| Snapshot {
            status: i.status.clone(),
            notice: i.notice.clone(),
            active: i.active_pad,
            drivers: OutputMode::ALL.map(|m| i.driver_installed(m)),
            hidhide: i.hidhide_installed,
            hidden: i.real_hidden,
            controllers: i.controllers.clone(),
        });

        let error = match &s.status {
            Status::Error(e) => Some(e.clone()),
            _ => None,
        };

        // Toasts float over the bottom edge so the window never changes size.
        let toasts = div()
            .absolute()
            .bottom(px(PAGE))
            .left(px(PAGE))
            .right(px(PAGE))
            .flex()
            .flex_col()
            .gap_2()
            .when_some(error, |d, e| d.child(toast(ERR, e)))
            .when_some(s.notice.clone(), |d, n| {
                let color = match n.tone {
                    Tone::Info => OK,
                    Tone::Warning => WARN,
                };
                let dismiss = div()
                    .id("dismiss")
                    .px_1()
                    .text_base()
                    .text_color(rgb(MUTED))
                    .cursor_pointer()
                    .hover(|d| d.text_color(rgb(TEXT)))
                    .child("×")
                    .on_click(cx.listener(|this, _, _, _| this.shared.with(|i| i.notice = None)));
                d.child(toast(color, n.text).child(dismiss))
            });

        div()
            .relative()
            .size_full()
            .flex()
            .flex_col()
            .gap_4()
            .p(px(PAGE))
            .bg(rgb(BG))
            .text_color(rgb(TEXT))
            .text_sm()
            .child(section("Controllers", self.controllers(&s)))
            .child(section("Output", self.output(&s, cx)))
            .when_some(self.log_file.clone(), |d, path| {
                d.child(
                    div().mt_auto().flex().justify_end().px(px(1. + ROW_X)).child(
                        div()
                            .id("log")
                            .text_xs()
                            .text_color(rgb(FAINT))
                            .cursor_pointer()
                            .hover(|d| d.text_color(rgb(MUTED)))
                            .child("Show log file")
                            .on_click(cx.listener(move |_, _, _, cx| cx.reveal_path(&path))),
                    ),
                )
            })
            .child(toasts)
    }
}

fn section(title: &'static str, body: Div) -> Div {
    div()
        .flex()
        .flex_col()
        .gap_1p5()
        // Lines up with the text inside the group: its border plus the row inset.
        .child(div().px(px(1. + ROW_X)).text_xs().font_weight(FontWeight::SEMIBOLD).text_color(rgb(MUTED)).child(title))
        .child(body)
}

/// A rounded box of rows, like a settings pane.
fn group() -> Div {
    div().flex().flex_col().rounded(px(RADIUS)).border_1().border_color(rgb(BORDER)).bg(rgb(GROUP)).overflow_hidden()
}

/// One row of a group.
fn row() -> Div {
    div().flex().items_center().gap_3().px(px(ROW_X)).py_2()
}

fn separator(d: Div) -> Div {
    d.border_t_1().border_color(rgb(BORDER))
}

fn empty_state(title: SharedString, detail: SharedString) -> Div {
    div()
        .flex()
        .flex_col()
        .items_center()
        .gap_1()
        .px_6()
        .py_5()
        .child(div().text_base().font_weight(FontWeight::SEMIBOLD).child(title))
        .child(div().text_xs().text_color(rgb(MUTED)).text_center().child(detail))
}

fn controller_row(c: &Connected, active: bool) -> Div {
    let badge = match c.slot {
        Slot::Pro => "PRO",
        Slot::Left => "L",
        Slot::Right => "R",
    };
    // Red while it drives a virtual pad, as the output is what games see.
    let tile = div()
        .size(px(30.))
        .flex_none()
        .flex()
        .items_center()
        .justify_center()
        .rounded(px(RADIUS))
        .bg(rgb(if active { NINTENDO_RED } else { FAINT }))
        .text_color(rgb(TEXT))
        .text_xs()
        .font_weight(FontWeight::BOLD)
        .child(badge);
    let via = if c.wired { "USB" } else { "Bluetooth" };
    row()
        .child(tile)
        .child(
            div()
                .flex_1()
                .flex()
                .flex_col()
                .child(c.slot.name())
                .child(div().text_xs().text_color(rgb(MUTED)).child(format!("Connected · {via}"))),
        )
        .child(battery(c.battery_volts))
}

fn caption_row(text: String) -> Div {
    separator(row().text_xs().text_color(rgb(MUTED)).child(text))
}

fn toggle_row(id: &'static str, label: &'static str, detail: &'static str, on: bool) -> Stateful<Div> {
    let knob = div().size(px(12.)).rounded_full().bg(rgb(TEXT));
    let switch = div()
        .w(px(28.))
        .h(px(16.))
        .flex_none()
        .flex()
        .items_center()
        .p(px(2.))
        .rounded_full()
        .bg(rgb(if on { ACCENT } else { BORDER }))
        .when(on, |d| d.justify_end())
        .child(knob);
    separator(row())
        .id(id)
        .cursor_pointer()
        .hover(|d| d.bg(rgba(0xffffff08)))
        .child(
            div().flex_1().flex().flex_col().child(label).child(div().text_xs().text_color(rgb(MUTED)).child(detail)),
        )
        .child(switch)
}

/// A floating message; `color` tints the dot, border and background.
fn toast(color: u32, text: String) -> Div {
    // Opaque, since it covers content.
    line(color, text)
        .px(px(ROW_X))
        .py_2()
        .rounded(px(RADIUS))
        .border_1()
        .border_color(rgb(mix(GROUP, color, 0.4)))
        .bg(rgb(mix(GROUP, color, 0.12)))
        .shadow_lg()
}

/// `a` blended toward `b` by `t`, per RGB channel.
fn mix(a: u32, b: u32, t: f32) -> u32 {
    [16, 8, 0].into_iter().fold(0, |acc, shift| {
        let (x, y) = (((a >> shift) & 0xff) as f32, ((b >> shift) & 0xff) as f32);
        acc | ((x + (y - x) * t).round() as u32) << shift
    })
}

/// A status dot followed by text.
fn line(color: u32, text: String) -> Div {
    div()
        .flex()
        .items_center()
        .gap_2()
        .child(div().size(px(8.)).flex_none().rounded_full().bg(rgb(color)))
        .child(div().flex_1().min_w_0().child(text))
}

fn battery(volts: f32) -> Div {
    let d = div().flex().items_center().gap_1p5().text_xs();
    if volts < 2.5 {
        return d; // not reported yet
    }
    // Rough Li-ion curve; the controller only reports voltage.
    let frac = ((volts - 3.3) / (4.1 - 3.3)).clamp(0.0, 1.0);
    let color = rgb(if frac < 0.15 { ERR } else { MUTED });
    // Outer radius = inner radius + border + padding, so the corners stay concentric.
    let gauge = div()
        .w(px(20.))
        .h(px(10.))
        .p(px(1.))
        .rounded(px(3.))
        .border_1()
        .border_color(color)
        .child(div().h_full().w(relative(frac)).rounded(px(1.)).bg(color));
    d.text_color(color).child(format!("{:.0}%", frac * 100.)).child(gauge)
}

fn detect_drivers(shared: &Shared) {
    let (winuhid, usbip, hidhide) = (output::winuhid_version(), output::usbip_installed(), hidhide::installed());
    shared.with(|i| {
        i.winuhid_version = winuhid;
        i.usbip_installed = usbip;
        i.hidhide_installed = hidhide;
    });
}

/// Claims being the only running copy, as two would fight over the controllers.
/// Otherwise brings the other copy's window forward and returns false.
fn claim_single_instance() -> Result<bool> {
    use windows::Win32::Foundation::{ERROR_ALREADY_EXISTS, GetLastError, WAIT_ABANDONED, WAIT_OBJECT_0};
    use windows::Win32::System::Threading::{CreateMutexW, WaitForSingleObject};
    use windows::Win32::UI::WindowsAndMessaging::{FindWindowW, SW_RESTORE, SetForegroundWindow, ShowWindow};
    use windows::core::{HSTRING, PCWSTR, w};

    // Owned by this thread for the life of the process, so it's never closed.
    let mutex = unsafe { CreateMutexW(None, true, w!("Local\\nx2-virtual-pad")) }.context("creating the app mutex")?;
    if unsafe { GetLastError() } != ERROR_ALREADY_EXISTS {
        return Ok(true);
    }
    if let Ok(other) = unsafe { FindWindowW(PCWSTR::null(), &HSTRING::from(TITLE)) } {
        // Best effort: Windows may only flash its taskbar button instead.
        unsafe {
            let _ = ShowWindow(other, SW_RESTORE);
            let _ = SetForegroundWindow(other);
        }
        return Ok(false);
    }
    // No window: the other copy is closing (turning controllers off) or still starting.
    let wait = unsafe { WaitForSingleObject(mutex, 5000) };
    Ok(wait == WAIT_OBJECT_0 || wait == WAIT_ABANDONED)
}

/// Release builds have no console, so they log to a file, which this returns.
fn init_logging() -> Result<Option<PathBuf>> {
    let mut logger = env_logger::Builder::from_env(env_logger::Env::default().default_filter_or("info"));
    let file = if cfg!(debug_assertions) {
        Ok(None)
    } else {
        storage::open_log().map(|(file, path)| {
            logger.target(env_logger::Target::Pipe(Box::new(file))).write_style(env_logger::WriteStyle::Never);
            Some(path)
        })
    };
    logger.init();
    file
}

/// The saved settings, and where to save changes.
fn load_settings() -> Result<(Settings, PathBuf)> {
    let path = storage::settings_path()?;
    let settings = match storage::read_settings(&path)? {
        Some(text) => Settings::parse(&text).with_context(|| format!("in {}", path.display()))?,
        None => Settings::default(),
    };
    Ok((settings, path))
}

fn main() {
    // Shown once the window is up.
    let mut problems = Vec::new();
    match claim_single_instance() {
        Ok(true) => {}
        Ok(false) => return,
        Err(e) => problems.push(format!("Couldn't check for another running copy: {e:#}.")),
    }
    let log_file = init_logging().unwrap_or_else(|e| {
        problems.push(format!("Couldn't open the log file: {e:#}."));
        None
    });
    let (settings, settings_file) = match load_settings() {
        Ok((s, path)) => (s, Some(path)),
        Err(e) => {
            problems.push(format!("Couldn't read settings, so changes won't be saved: {e:#}."));
            (Settings::default(), None)
        }
    };
    let (shared, changes) = Shared::new(settings, settings_file);
    if !problems.is_empty() {
        shared.notice(Tone::Warning, problems.join(" "));
    }
    detect_drivers(&shared);
    if let Some(id) = hidhide::release_leftover() {
        log::info!("Unhid {id}, left hidden by a previous run");
    }
    if shared.read(|i| i.hidhide_installed)
        && let Err(e) = hidhide::allow_this_app()
    {
        shared.notice(
            Tone::Warning,
            format!("Couldn't allow this app in HidHide, so a hidden wired controller won't be found: {e:#}"),
        );
    }
    let ble = ble::spawn(shared.clone());
    let mut usb = usb::spawn(shared.clone());

    gpui_platform::application().run(move |cx: &mut App| {
        cx.on_window_closed(move |cx, _| {
            if cx.windows().is_empty() {
                // First, so the wired session can't hide the controller again after the line below.
                usb.shut_down();
                // Never leave the real controller hidden once we stop reading it.
                hidhide::shutdown();
                ble.power_off();
                cx.quit();
            }
        })
        .detach();
        // Fits the tallest usual content: a Joy-Con pair with every output setting shown, and the log link.
        let bounds = Bounds::centered(None, size(px(460.), px(464.)), cx);
        cx.open_window(
            WindowOptions {
                window_bounds: Some(WindowBounds::Windowed(bounds)),
                titlebar: Some(TitlebarOptions { title: Some(TITLE.into()), ..Default::default() }),
                is_resizable: false,
                ..Default::default()
            },
            move |window, cx| cx.new(|cx| MainView::new(shared, changes, log_file, window, cx)),
        )
        .detach_and_log_err(cx);
        cx.activate(true);
    });
}
