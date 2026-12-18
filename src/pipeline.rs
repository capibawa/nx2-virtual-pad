//! Path from parsed input reports to the virtual pad, shared by BLE and USB.
//! One virtual pad is fed by a Pro Controller 2, a Joy-Con 2 pair, or one sideways Joy-Con 2.

use crate::output::{self, OutputMode, PadInput, RumbleOut, VirtualPad};
use crate::protocol::{self as p, InputReport, StickCalibration, buttons as b};
use crate::state::{Connected, Shared, Status, Tone};
use std::thread;
use std::time::Duration;

const STICK_DEADZONE: f32 = 0.03;
/// Pause between unplugging the old virtual pad and plugging in the new one. Chromium needed
/// 50 ms on a DualSense/DualShock 4 swap; the rest covers games that poll less often.
const REPLUG_GAP: Duration = Duration::from_millis(250);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Slot {
    Pro,
    Left,
    Right,
}

impl Slot {
    pub fn of(pid: u16) -> Option<Self> {
        match pid {
            p::PRO_CONTROLLER2_PID => Some(Slot::Pro),
            p::JOYCON2_LEFT_PID => Some(Slot::Left),
            p::JOYCON2_RIGHT_PID => Some(Slot::Right),
            _ => None,
        }
    }

    pub fn pid(self) -> u16 {
        match self {
            Slot::Pro => p::PRO_CONTROLLER2_PID,
            Slot::Left => p::JOYCON2_LEFT_PID,
            Slot::Right => p::JOYCON2_RIGHT_PID,
        }
    }

    pub fn name(self) -> &'static str {
        p::product_name(self.pid())
    }

    /// The Joy-Con that completes a pair with this one.
    pub fn partner(self) -> Option<Slot> {
        match self {
            Slot::Pro => None,
            Slot::Left => Some(Slot::Right),
            Slot::Right => Some(Slot::Left),
        }
    }

    /// Whether this controller may join a set that already holds `others`.
    pub fn fits_with(self, others: &[Slot]) -> bool {
        others.is_empty() || (others.len() == 1 && others[0].partner() == Some(self))
    }

    /// Buttons this controller physically has; other report bits are ignored.
    fn buttons(self) -> u32 {
        match self {
            Slot::Pro => b::PRO,
            Slot::Left => b::LEFT_JOYCON,
            Slot::Right => b::RIGHT_JOYCON,
        }
    }

    fn index(self) -> usize {
        self as usize
    }
}

/// One controller's input, sticks calibrated and other controllers' buttons masked off.
fn frame(slot: Slot, cal: &[StickCalibration; 2], r: &InputReport) -> PadInput {
    let mut f = PadInput { buttons: r.buttons & slot.buttons(), accel: r.accel, gyro: r.gyro, ..Default::default() };
    match slot {
        Slot::Pro => {
            f.left = cal[0].apply(r.left_raw, STICK_DEADZONE);
            f.right = cal[1].apply(r.right_raw, STICK_DEADZONE);
        }
        Slot::Left => f.left = cal[0].apply(r.left_raw, STICK_DEADZONE),
        Slot::Right => f.right = cal[1].apply(r.right_raw, STICK_DEADZONE),
    }
    f
}

/// Merges the connected controllers' frames into one, or `None` if none has reported yet.
pub fn combine(pro: Option<&PadInput>, left: Option<&PadInput>, right: Option<&PadInput>) -> Option<PadInput> {
    match (pro, left, right) {
        (Some(p), _, _) => Some(*p),
        (None, Some(l), Some(r)) => Some(PadInput {
            buttons: l.buttons | r.buttons,
            left: l.left,
            right: r.right,
            // Motion from the right hand, which holds the stick most games aim with.
            accel: r.accel,
            gyro: r.gyro,
        }),
        (None, Some(l), None) => Some(sideways_left(l)),
        (None, None, Some(r)) => Some(sideways_right(r)),
        (None, None, None) => None,
    }
}

/// Clears `clear`, then sets `to` for every `(from, to)` whose `from` was pressed.
fn remap(buttons: u32, clear: u32, map: &[(u32, u32)]) -> u32 {
    map.iter().filter(|(from, _)| buttons & from != 0).fold(buttons & !clear, |acc, (_, to)| acc | to)
}

/// Left Joy-Con held sideways: turned a quarter counter-clockwise, rail up, stick on the
/// left. Arrows act as face buttons by position; the rail's SL/SR act as L/R, as on a Switch.
fn sideways_left(f: &PadInput) -> PadInput {
    let map = [
        (b::UP, b::Y),
        (b::DOWN, b::A),
        (b::LEFT, b::B),
        (b::RIGHT, b::X),
        (b::SL_L, b::L),
        (b::SR_L, b::R),
        (b::MINUS, b::PLUS),
    ];
    let clear = b::UP | b::DOWN | b::LEFT | b::RIGHT | b::SL_L | b::SR_L | b::L | b::ZL | b::MINUS;
    let (x, y) = f.left;
    PadInput {
        buttons: remap(f.buttons, clear, &map),
        left: (-y, x),
        right: (0.0, 0.0),
        accel: rotate_left(f.accel),
        gyro: rotate_left(f.gyro),
    }
}

/// Right Joy-Con held sideways: turned a quarter clockwise; its stick becomes the left stick.
fn sideways_right(f: &PadInput) -> PadInput {
    let map = [
        (b::A, b::B),
        (b::X, b::A),
        (b::B, b::Y),
        (b::Y, b::X),
        (b::SL_R, b::L),
        (b::SR_R, b::R),
        (b::R_STICK, b::L_STICK),
    ];
    let clear = b::A | b::B | b::X | b::Y | b::SL_R | b::SR_R | b::R | b::ZR | b::R_STICK;
    let (x, y) = f.right;
    PadInput {
        buttons: remap(f.buttons, clear, &map),
        left: (y, -x),
        right: (0.0, 0.0),
        accel: rotate_right(f.accel),
        gyro: rotate_right(f.gyro),
    }
}

/// The same quarter turns as the sticks above, applied to motion x/y (z is the face normal).
fn rotate_left(v: [i16; 3]) -> [i16; 3] {
    [v[1].saturating_neg(), v[0], v[2]]
}
fn rotate_right(v: [i16; 3]) -> [i16; 3] {
    [v[1], v[0].saturating_neg(), v[2]]
}

struct Part {
    cal: [StickCalibration; 2],
    last: Option<PadInput>,
    /// Battery as last shown in the UI; only real changes are written back.
    shown_volts: f32,
}

pub struct Feed {
    pad: PadSlot,
    parts: [Option<Part>; 3],
    wired: bool,
}

impl Feed {
    pub fn new(shared: &Shared, wired: bool) -> Self {
        let mut pad = PadSlot::default();
        pad.sync(shared);
        Self { pad, parts: Default::default(), wired }
    }

    /// Adds a controller. `cal` is indexed by output stick (0 = left, 1 = right).
    pub fn attach(&mut self, shared: &Shared, slot: Slot, cal: [StickCalibration; 2]) {
        self.parts[slot.index()] = Some(Part { cal, last: None, shown_volts: 0.0 });
        self.announce(shared);
    }

    pub fn detach(&mut self, shared: &Shared, slot: Slot) {
        self.parts[slot.index()] = None;
        if !self.is_empty() {
            self.announce(shared);
            self.push(shared);
        }
    }

    pub fn is_empty(&self) -> bool {
        self.parts.iter().all(Option::is_none)
    }

    pub fn report(&mut self, shared: &Shared, slot: Slot, r: &InputReport) {
        let Some(part) = self.parts[slot.index()].as_mut() else { return };
        part.last = Some(frame(slot, &part.cal, r));
        let volts = r.battery_volts;
        if (volts - part.shown_volts).abs() >= 0.02 {
            part.shown_volts = volts;
            shared.with(|i| i.controllers.iter_mut().filter(|c| c.slot == slot).for_each(|c| c.battery_volts = volts));
        }
        self.push(shared);
    }

    /// Call when no report arrived for a while, so mode changes still apply.
    pub fn idle(&mut self, shared: &Shared) {
        self.pad.sync(shared);
    }

    fn push(&mut self, shared: &Shared) {
        let last = |s: Slot| self.parts[s.index()].as_ref().and_then(|p| p.last.as_ref());
        let Some(f) = combine(last(Slot::Pro), last(Slot::Left), last(Slot::Right)) else { return };
        self.pad.sync(shared);
        self.pad.update(&f, shared.settings.positional());
    }

    fn announce(&self, shared: &Shared) {
        let wired = self.wired;
        let controllers = [Slot::Left, Slot::Right, Slot::Pro]
            .into_iter()
            .filter(|s| self.parts[s.index()].is_some())
            .map(|slot| Connected { slot, wired, battery_volts: 0.0 });
        shared.with(|i| {
            let old = std::mem::take(&mut i.controllers);
            i.controllers = controllers.map(|c| old.iter().find(|o| o.slot == c.slot).copied().unwrap_or(c)).collect();
            i.status = Status::Connected;
        });
    }
}

/// The virtual device for the currently selected output mode; recreated when the mode changes.
#[derive(Default)]
struct PadSlot {
    mode: Option<OutputMode>,
    pad: Option<Box<dyn VirtualPad>>,
    /// Whether `mode`'s driver was installed when its pad was created, so a pad that failed
    /// for want of a driver is retried once the driver turns up.
    driver_installed: bool,
}

impl PadSlot {
    fn sync(&mut self, shared: &Shared) {
        let want = shared.settings.mode();
        let driver_installed = shared.read(|i| i.driver_installed(want));
        if self.mode == Some(want) && (self.pad.is_some() || driver_installed == self.driver_installed) {
            return;
        }
        self.driver_installed = driver_installed;
        // A consumer that sees the old pad leave and the new one arrive in the same poll assigns
        // the new one before it frees the old slot, so the pad would show up as gamepad 2.
        if self.pad.take().is_some() {
            thread::sleep(REPLUG_GAP);
        }
        self.mode = Some(want);
        match output::create(want, RumbleOut::new(shared.rumble.clone())) {
            Ok(p) => {
                self.pad = Some(p);
                log::info!("Virtual {} plugged in", want.device_name());
            }
            Err(e) => shared.notice(Tone::Warning, format!("{} unavailable: {e:#}", want.device_name())),
        }
        let active = self.pad.as_ref().map(|_| want);
        shared.with(|i| i.active_pad = active);
    }

    fn update(&mut self, input: &PadInput, positional: bool) {
        if let Some(pad) = self.pad.as_mut()
            && let Err(e) = pad.update(input, positional)
        {
            log::warn!("virtual pad update failed: {e:#}");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn frame(buttons: u32, left: (f32, f32), right: (f32, f32)) -> PadInput {
        PadInput { buttons, left, right, accel: [1, 2, 3], gyro: [10, 20, 30] }
    }

    #[test]
    fn pair_merges_sides() {
        let l = frame(b::ZL | b::UP, (0.5, 0.0), (0.0, 0.0));
        let r = frame(b::A, (0.0, 0.0), (0.0, -1.0));
        let m = combine(None, Some(&l), Some(&r)).unwrap();
        assert_eq!(m.buttons, b::ZL | b::UP | b::A);
        assert_eq!((m.left, m.right), ((0.5, 0.0), (0.0, -1.0)));
        assert_eq!(m.gyro, r.gyro);
        assert_eq!(combine(None, None, None), None);
    }

    #[test]
    fn sideways_joycons_map_by_position() {
        // Left: the arrow nearest the player (LEFT) becomes the bottom face button.
        let l =
            combine(None, Some(&frame(b::LEFT | b::SR_L | b::L | b::CAPTURE, (1.0, 0.0), (0.0, 0.0))), None).unwrap();
        assert_eq!(l.buttons, b::B | b::R | b::CAPTURE);
        assert_eq!(l.left, (0.0, 1.0), "pushing toward the rail is up");
        assert_eq!(l.gyro, [-20, 10, 30]);

        // Right: its stick drives the left stick; A (right side) ends up at the bottom.
        let r = combine(None, None, Some(&frame(b::A | b::R_STICK | b::HOME, (0.0, 0.0), (0.0, 1.0)))).unwrap();
        assert_eq!(r.buttons, b::B | b::L_STICK | b::HOME);
        assert_eq!((r.left, r.right), ((1.0, 0.0), (0.0, 0.0)));
    }

    #[test]
    fn pro_wins_and_slots_fit() {
        let p = frame(b::X, (0.1, 0.2), (0.3, 0.4));
        assert_eq!(combine(Some(&p), Some(&frame(b::A, (0.0, 0.0), (0.0, 0.0))), None), Some(p));
        assert!(Slot::Right.fits_with(&[Slot::Left]));
        assert!(!Slot::Left.fits_with(&[Slot::Left]));
        assert!(!Slot::Pro.fits_with(&[Slot::Right]));
        assert!(!Slot::Right.fits_with(&[Slot::Pro]));
        assert!(Slot::Pro.fits_with(&[]));
    }
}
