#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod ble;
mod hidhide;
mod output;
mod pipeline;
mod protocol;
mod state;
mod usb;

use gpui::{
    App, Bounds, Context, Div, FontWeight, Stateful, TitlebarOptions, Window, WindowBounds, WindowOptions, div,
    prelude::*, px, rgb, size,
};
use output::OutputMode;
use state::{Connected, Shared, Status};
use std::time::Duration;

const BG: u32 = 0x17181c;
const INSET: u32 = 0x222429;
const BORDER: u32 = 0x31343c;
const TEXT: u32 = 0xeceef2;
const MUTED: u32 = 0x8b8f9a;
const FAINT: u32 = 0x5c606b;
const ACCENT: u32 = 0xe4896e;
const OK: u32 = 0x6cc28a;
const WARN: u32 = 0xe0b25c;
const ERR: u32 = 0xe06c6c;

struct MainView {
    shared: Shared,
}

/// One consistent copy of the shared state per frame.
struct Snapshot {
    status: Status,
    last_log: Option<String>,
    active: Option<OutputMode>,
    winuhid: bool,
    usbip: bool,
    hidhide: bool,
    hidden: bool,
    controllers: Vec<Connected>,
}

impl MainView {
    fn new(shared: Shared, cx: &mut Context<Self>) -> Self {
        // Workers run on their own threads; redraw when they report a change.
        let watched = shared.clone();
        cx.spawn(async move |this, cx| {
            let mut seen = u64::MAX;
            loop {
                cx.background_executor().timer(Duration::from_millis(50)).await;
                let v = watched.version();
                if v != seen {
                    seen = v;
                    if this.update(cx, |_, cx| cx.notify()).is_err() {
                        break;
                    }
                }
            }
        })
        .detach();
        Self { shared }
    }

    fn controllers(&self, s: &Snapshot) -> Div {
        let list = div().flex().flex_col().gap_1();
        if s.controllers.is_empty() {
            let (text, color) = match &s.status {
                Status::Connecting(step) => (format!("{step}…"), TEXT),
                Status::Error(e) => (e.clone(), ERR),
                _ => ("Hold SYNC on a controller, or plug in a Pro Controller.".into(), MUTED),
            };
            return list.child(div().text_color(rgb(color)).child(text));
        }
        let list = list.children(s.controllers.iter().map(|c| {
            div()
                .flex()
                .justify_between()
                .child(format!("{} · {}", c.slot.name(), if c.wired { "USB" } else { "Bluetooth" }))
                .child(battery(c.battery_volts))
        }));
        match s.controllers.as_slice() {
            [c] if let Some(partner) = c.slot.partner() => list.child(
                div().text_xs().text_color(rgb(FAINT)).child(format!("Sideways · hold SYNC on the {} to combine", partner.name())),
            ),
            _ => list,
        }
    }

    fn output(&self, s: &Snapshot, cx: &mut Context<Self>) -> Div {
        let settings = &self.shared.settings;
        let mode = settings.mode();
        let ready = |m| if m == OutputMode::Native { s.usbip } else { s.winuhid };

        let modes = div().flex().p(px(3.)).rounded_lg().bg(rgb(INSET)).children(OutputMode::ALL.map(|m| {
            let selected = m == mode;
            div()
                .id(("mode", m.to_u8() as usize))
                .flex_1()
                .flex()
                .justify_center()
                .py_1()
                .rounded_md()
                .cursor_pointer()
                .text_color(rgb(if selected { TEXT } else if ready(m) { MUTED } else { FAINT }))
                .when(selected, |d| d.bg(rgb(BORDER)).font_weight(FontWeight::SEMIBOLD))
                .child(m.label())
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.shared.settings.set_mode(m);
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
                    .child("Get it ↗")
                    .on_click(cx.listener(move |_, _, _, cx| cx.open_url(url))),
            )
        } else if s.active == Some(mode) {
            line(OK, format!("{} plugged in", mode.device_name()))
        } else {
            line(FAINT, "Plugs in when a controller connects".into()).text_color(rgb(MUTED))
        };

        div()
            .flex()
            .flex_col()
            .gap_3()
            .child(modes)
            .child(state)
            .when(mode == OutputMode::Xbox, |d| {
                d.child(checkbox("positional", "Face buttons by position (B acts as Xbox A)", settings.positional()).on_click(
                    cx.listener(|this, _, _, cx| {
                        this.shared.settings.toggle_positional();
                        cx.notify();
                    }),
                ))
            })
            .when(s.hidhide, |d| {
                let label = if s.hidden { "Hide wired controller from games (hidden)" } else { "Hide wired controller from games" };
                d.child(checkbox("hide", label, settings.hide_real()).on_click(cx.listener(|this, _, _, cx| {
                    this.shared.settings.toggle_hide_real();
                    cx.notify();
                })))
            })
    }
}

impl Render for MainView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let s = self.shared.read(|i| Snapshot {
            status: i.status.clone(),
            last_log: i.log.back().cloned(),
            active: i.active_pad,
            winuhid: i.winuhid_version.is_some(),
            usbip: i.usbip_installed,
            hidhide: i.hidhide_installed,
            hidden: i.real_hidden,
            controllers: i.controllers.clone(),
        });
        let (status, color) = match &s.status {
            Status::Starting => ("Starting", FAINT),
            Status::Scanning => ("Searching", ACCENT),
            Status::Connecting(_) => ("Connecting", WARN),
            Status::Connected(_) => ("Connected", OK),
            Status::Error(_) => ("Error", ERR),
        };

        div()
            .size_full()
            .flex()
            .flex_col()
            .gap_5()
            .p_5()
            .bg(rgb(BG))
            .text_color(rgb(TEXT))
            .text_sm()
            .child(
                div()
                    .flex()
                    .justify_between()
                    .items_center()
                    .child(div().text_lg().font_weight(FontWeight::SEMIBOLD).child("NX2 Virtual Pad"))
                    .child(line(color, status.into()).text_color(rgb(MUTED))),
            )
            .child(section("Controller", self.controllers(&s)))
            .child(section("Output", self.output(&s, cx)))
            .child(div().flex_1())
            .when_some(s.last_log, |d, l| d.child(div().text_xs().text_color(rgb(FAINT)).child(l)))
    }
}

fn section(title: &'static str, body: Div) -> Div {
    div()
        .flex()
        .flex_col()
        .gap_2()
        .child(div().text_xs().text_color(rgb(FAINT)).font_weight(FontWeight::SEMIBOLD).child(title.to_uppercase()))
        .child(body)
}

/// A status dot followed by text.
fn line(color: u32, text: String) -> Div {
    div()
        .flex()
        .items_center()
        .gap_2()
        .child(div().size(px(7.)).flex_none().rounded_full().bg(rgb(color)))
        .child(div().flex_1().child(text))
}

fn battery(volts: f32) -> Div {
    let d = div().text_color(rgb(MUTED));
    if volts < 2.5 {
        return d; // not reported yet
    }
    // Rough Li-ion curve; the controller only reports voltage.
    let frac = ((volts - 3.3) / (4.1 - 3.3)).clamp(0.0, 1.0);
    d.when(frac < 0.15, |d| d.text_color(rgb(ERR))).child(format!("{:.0}%", frac * 100.))
}

fn checkbox(id: &'static str, label: &'static str, on: bool) -> Stateful<Div> {
    let tick = div()
        .size(px(14.))
        .flex_none()
        .flex()
        .items_center()
        .justify_center()
        .rounded_sm()
        .border_1()
        .border_color(rgb(if on { ACCENT } else { FAINT }))
        .when(on, |d| d.bg(rgb(ACCENT)).text_color(rgb(BG)).text_xs().child("✓"));
    div().id(id).flex().items_center().gap_2().cursor_pointer().text_color(rgb(MUTED)).child(tick).child(label)
}

fn detect_drivers(shared: &Shared) {
    let (winuhid, usbip, hidhide) = (output::winuhid_version(), output::usbip_installed(), hidhide::installed());
    shared.with(|i| {
        i.winuhid_version = winuhid;
        i.usbip_installed = usbip;
        i.hidhide_installed = hidhide;
    });
    if let Some(id) = hidhide::release_leftover() {
        shared.log(format!("Unhid {id}, left hidden by a previous run"));
    }
}

fn main() {
    env_logger::Builder::from_env(env_logger::Env::default().default_filter_or("info")).init();
    let shared = Shared::new();
    detect_drivers(&shared);
    ble::spawn(shared.clone());
    usb::spawn(shared.clone());

    gpui_platform::application().run(move |cx: &mut App| {
        cx.on_window_closed(|cx, _| {
            if cx.windows().is_empty() {
                // Never leave the real controller hidden once we stop reading it.
                hidhide::shutdown();
                cx.quit();
            }
        })
        .detach();
        let bounds = Bounds::centered(None, size(px(460.), px(380.)), cx);
        cx.open_window(
            WindowOptions {
                window_bounds: Some(WindowBounds::Windowed(bounds)),
                titlebar: Some(TitlebarOptions { title: Some("NX2 Virtual Pad".into()), ..Default::default() }),
                ..Default::default()
            },
            move |_, cx| cx.new(|cx| MainView::new(shared, cx)),
        )
        .detach_and_log_err(cx);
        cx.activate(true);
    });
}
