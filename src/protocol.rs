//! Switch 2 controller protocol: identifiers, command frames, input reports, calibration.
//!
//! Sources (see the README's "Sources" section):
//! - SDL `src/joystick/usb_ids.h` and `SDL_hidapi_switch2.c` (zlib): product IDs, the USB
//!   init sequence, flash reads, stick calibration format.
//! - ndeadly's switch2_controller_research notes: BLE GATT layout, advertisement, BLE
//!   init and pairing commands, the common input report 0x05.

use std::time::{Duration, Instant};
use uuid::{Uuid, uuid};

pub const NINTENDO_COMPANY_ID: u16 = 0x0553;
pub const NINTENDO_VENDOR_ID: u16 = 0x057e;
pub const JOYCON2_RIGHT_PID: u16 = 0x2066;
pub const JOYCON2_LEFT_PID: u16 = 0x2067;
pub const PRO_CONTROLLER2_PID: u16 = 0x2069;
pub const GAMECUBE_PID: u16 = 0x2073;

pub fn product_name(pid: u16) -> &'static str {
    match pid {
        PRO_CONTROLLER2_PID => "Switch 2 Pro Controller",
        JOYCON2_LEFT_PID => "Joy-Con 2 (L)",
        JOYCON2_RIGHT_PID => "Joy-Con 2 (R)",
        GAMECUBE_PID => "NSO GameCube Controller",
        _ => "Unknown Nintendo controller",
    }
}

// ---------------------------------------------------------------- BLE

/// Common input report 0x05 (notify).
pub const INPUT_REPORT_UUID: Uuid = uuid!("ab7de9be-89fe-49ad-828f-118f09df7fd2");
/// Command channel, shared by every controller type.
pub const COMMAND_WRITE_UUID: Uuid = uuid!("649d4ac9-8eb7-4e6c-af44-1ea54fe5f005");
pub const COMMAND_RESPONSE_UUID: Uuid = uuid!("c765a961-d9d8-4d36-a20a-5315b111836a");

/// Where `rumble_report`s go over BLE (write without response); each product has its own.
pub fn vibration_uuid(pid: u16) -> Uuid {
    match pid {
        JOYCON2_LEFT_PID => uuid!("289326cb-a471-485d-a8f4-240c14f18241"),
        JOYCON2_RIGHT_PID => uuid!("fa19b0fb-cd1f-46a7-84a1-bbb09e00c149"),
        _ => uuid!("cc483f51-9258-427d-a939-630c31f72b05"),
    }
}

/// Fields of Nintendo's manufacturer data (company ID already stripped by the BLE stack).
#[derive(Debug, Clone, Copy)]
pub struct Advertisement {
    pub vendor_id: u16,
    pub product_id: u16,
    /// Host the controller is bonded to and is calling back; 0 in pairing mode.
    pub reconnect_mac: u64,
}

pub fn parse_advertisement(data: &[u8]) -> Option<Advertisement> {
    let u16_at = |o: usize| u16::from_le_bytes([data[o], data[o + 1]]);
    (data.len() >= 16).then(|| Advertisement {
        vendor_id: u16_at(3),
        product_id: u16_at(5),
        reconnect_mac: le_uint(&data[10..16]),
    })
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Transport {
    Usb = 0x00,
    Ble = 0x01,
}

/// Request frame: command, 0x91 (host → controller), transport, subcommand, 0,
/// payload length, 0, 0, then the payload.
pub fn command(t: Transport, cmd: u8, sub: u8, data: &[u8]) -> Vec<u8> {
    let mut f = vec![cmd, 0x91, t as u8, sub, 0, data.len() as u8, 0, 0];
    f.extend_from_slice(data);
    f
}

/// Replies start with the command byte and carry their payload after an 8-byte header.
pub fn reply_payload(cmd: u8, reply: &[u8]) -> Option<&[u8]> {
    (reply.len() >= 8 && reply[0] == cmd).then(|| &reply[8..])
}

pub type Step = (u8, u8, Vec<u8>);

/// Feature bits for command 0x0C: buttons, sticks, motion, Joy-Con mouse, rumble.
const FEATURES_PRO: u8 = 0x2f;
const FEATURES_JOYCON: u8 = 0x37;

fn is_joycon(pid: u16) -> bool {
    matches!(pid, JOYCON2_LEFT_PID | JOYCON2_RIGHT_PID)
}

/// Vibration setup, as the console sends it to each product (and SDL to a wired Pro
/// Controller). What the bytes mean isn't known.
fn vibration_setup(pid: u16) -> Step {
    let middle: [u8; 8] = if is_joycon(pid) { [0x59, 0x09, 0, 0, 0xff, 0xff, 0xff, 0xff] } else { [0xff; 8] };
    (0x0a, 0x08, [&[0x01][..], &middle, &[0x35, 0x00, 0x46], &[0; 8]].concat())
}

/// BLE bring-up as a Switch 2 console does it, minus its memory reads and pairing
/// (done separately): feature mask, LEDs, a short connect rumble, vibration setup.
pub fn ble_init(pid: u16) -> Vec<Step> {
    let features = if is_joycon(pid) { FEATURES_JOYCON } else { FEATURES_PRO };
    let mut steps = vec![(0x07, 0x01, vec![]), (0x16, 0x01, vec![])];
    if is_joycon(pid) {
        steps.extend([(0x11, 0x01, vec![]), (0x10, 0x01, vec![])]);
    }
    steps.extend([
        (0x0a, 0x02, vec![0x03, 0, 0, 0]), // built-in "connected" rumble
        (0x09, 0x07, player_leds(1)),
        (0x0c, 0x02, vec![features, 0, 0, 0]),
        (0x11, 0x03, vec![]),
        vibration_setup(pid),
        (0x0c, 0x04, vec![features, 0, 0, 0]),
    ]);
    steps
}

/// Every player LED off: what a controller shows with no host driving it.
pub fn leds_off() -> Step {
    (0x09, 0x07, vec![0; 8])
}

fn player_leds(player: u8) -> Vec<u8> {
    let mut d = vec![0u8; 8];
    d[0] = (1u8 << (player.clamp(1, 4) - 1)) & 0x0f;
    d
}

/// Bonds the controller to `host` so it reconnects to this PC on a button press.
/// The controller derives its long-term key from the key we send; any value works.
pub fn ble_pairing(host: u64) -> Vec<Step> {
    const HOST_KEY: [u8; 16] = *b"nx2-virtual-pad!";
    const CHALLENGE: [u8; 16] = *b"nx2-virtualpad-c";
    let mac = &host.to_le_bytes()[..6];
    let mut addresses = vec![0x00, 0x02];
    addresses.extend_from_slice(mac);
    addresses.extend_from_slice(mac);
    let prefixed = |k: &[u8; 16]| [&[0u8][..], k].concat();
    vec![
        (0x15, 0x01, addresses),
        (0x15, 0x04, prefixed(&HOST_KEY)),
        (0x15, 0x02, prefixed(&CHALLENGE)),
        (0x15, 0x03, vec![0x00]),
    ]
}

/// Turns the controller off. A docked console sends it over USB before it sleeps; there's no
/// documented reply, so don't wait for one.
pub fn power_off() -> Step {
    (0x06, 0x02, vec![0; 12])
}

/// BLE memory read: command 0x02/0x04, payload `[len, 0x7e, 0, 0, addr LE]`.
/// The reply payload echoes `[len, 0, 0, 0, addr]`, then the data.
pub fn ble_read_request(len: u8, addr: u32) -> Step {
    let mut d = vec![len, 0x7e, 0, 0];
    d.extend_from_slice(&addr.to_le_bytes());
    (0x02, 0x04, d)
}

pub fn ble_read_data(len: u8, addr: u32, payload: &[u8]) -> Option<Vec<u8>> {
    let ok = payload.len() >= 8 && payload[0] == len && le_uint(&payload[4..8]) == addr as u64;
    ok.then(|| payload[8..].to_vec())
}

// ---------------------------------------------------------------- USB

/// Vendor bulk startup, following SDL: features, rumble, report 0x05, start output.
pub fn usb_init() -> Vec<Step> {
    vec![
        (0x07, 0x01, vec![]),
        (0x0c, 0x02, vec![0x27, 0, 0, 0]),
        (0x11, 0x01, vec![]),
        vibration_setup(PRO_CONTROLLER2_PID),
        (0x0c, 0x04, vec![0x27, 0, 0, 0]),
        // SDL labels the second "enable rumble"; the first is unknown but precedes it there.
        (0x01, 0x0c, vec![]),
        (0x01, 0x01, vec![]),
        (0x09, 0x07, player_leds(1)),
        (0x03, 0x0a, vec![REPORT_COMMON, 0, 0, 0]),
        (0x03, 0x0d, vec![0x01, 0x00, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff]),
    ]
}

/// USB flash reads always return the aligned 64-byte block holding `addr`.
pub const FLASH_BLOCK: u32 = 0x40;

pub fn usb_read_request(addr: u32) -> Step {
    let mut d = vec![0u8; 4];
    d.extend_from_slice(&(addr - addr % FLASH_BLOCK).to_le_bytes());
    (0x02, 0x01, d)
}

/// The bytes from `addr` onward, out of the reply to `usb_read_request(addr)`.
pub fn usb_read_data(reply: &[u8], addr: u32) -> Option<&[u8]> {
    reply.get(16 + (addr % FLASH_BLOCK) as usize..).filter(|d| !d.is_empty())
}

pub const REPORT_COMMON: u8 = 0x05;
pub const REPORT_PRO: u8 = 0x09;
/// The Pro Controller's wired output report: rumble, and commands when the bulk interface
/// can't be opened.
pub const HID_OUTPUT_REPORT: u8 = 0x02;
pub const HID_OUTPUT_LEN: usize = 0x2a;

/// Report 0x09's three button bytes as report 0x05 button bits.
fn pro_report_buttons(bytes: [u8; 3]) -> u32 {
    use buttons::*;
    const ORDER: [[u32; 8]; 3] = [
        [B, A, Y, X, R, ZR, PLUS, R_STICK],
        [DOWN, RIGHT, LEFT, UP, L, ZL, MINUS, L_STICK],
        [HOME, CAPTURE, GR, GL, C, 0, 0, 0],
    ];
    let mut out = 0;
    for (byte, names) in bytes.iter().zip(ORDER) {
        for (bit, name) in names.into_iter().enumerate() {
            if byte & (1 << bit) != 0 {
                out |= name;
            }
        }
    }
    out
}

// ---------------------------------------------------------------- rumble

/// Strongest amplitude sent. SDL caps it here: full strength may harm the controller.
const RUMBLE_MAX: f32 = 29000.0;
/// Fixed band frequencies, in the sample's 10-bit units (SDL's values).
const HIGH_BAND_FREQ: u64 = 0x187;
const LOW_BAND_FREQ: u64 = 0x112;
/// A controller plays each packet only briefly, so a held rumble is resent this often.
const RUMBLE_INTERVAL: Duration = Duration::from_millis(12);

/// Amplitude of the controller's two vibration bands as sent on the wire; 0 is off.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Rumble {
    pub low: u16,
    pub high: u16,
}

impl Rumble {
    /// From motor strengths 0..=1: the heavy motor drives the low band, the light one the high.
    pub fn from_motors(heavy: f32, light: f32) -> Self {
        let amp = |s: f32| (s.clamp(0.0, 1.0) * RUMBLE_MAX).round() as u16;
        Self { low: amp(heavy), high: amp(light) }
    }

    pub fn is_off(self) -> bool {
        self == Self::default()
    }

    /// 40 bits, LSB first: high frequency, high amplitude, low frequency, low amplitude,
    /// 10 bits each; amplitudes keep their top 10 bits.
    fn sample(self) -> [u8; 5] {
        let amp = |a: u16| a as u64 >> 6;
        let v = HIGH_BAND_FREQ | amp(self.high) << 10 | LOW_BAND_FREQ << 20 | amp(self.low) << 30;
        v.to_le_bytes()[..5].try_into().unwrap()
    }
}

/// Rumble output report: report id (0 over BLE), then a 16-byte block per actuator holding
/// `0x50 | seq` and the sample. The Pro Controller has two actuators and report 0x02,
/// a Joy-Con one and report 0x01.
pub fn rumble_report(t: Transport, pid: u16, r: Rumble, seq: u8) -> Vec<u8> {
    let (id, actuators) = if is_joycon(pid) { (0x01, 1) } else { (HID_OUTPUT_REPORT, 2) };
    let mut report = match t {
        Transport::Usb => vec![0; 64],
        Transport::Ble => vec![0; 0x2a],
    };
    if t == Transport::Usb {
        report[0] = id;
    }
    for block in report[1..].chunks_mut(0x10).take(actuators) {
        block[0] = 0x50 | (seq & 0x0f);
        block[1..6].copy_from_slice(&r.sample());
    }
    report
}

/// The rumble in a wired Pro Controller output report, as a game sends it to our native pad:
/// the stronger of the two actuators in each band. Only blocks in `rumble_report`'s format
/// (`0x5_` header, one sample) are read, and their frequencies are dropped. `None` if no
/// block is in that format.
///
/// Amplitudes aren't capped at `RUMBLE_MAX`: the game chose them for this controller, as
/// it would for a real one. The cap is for strengths converted from other pads' motors.
pub fn parse_rumble_report(report: &[u8]) -> Option<Rumble> {
    let blocks = match report {
        [HID_OUTPUT_REPORT, rest @ ..] if rest.len() >= 0x20 => [&rest[..0x10], &rest[0x10..0x20]],
        _ => return None,
    };
    let amp = |v: u64, shift: u32| (((v >> shift) & 0x3ff) << 6) as u16;
    blocks
        .iter()
        .filter(|b| b[0] >> 4 == 0x5)
        .map(|b| le_uint(&b[1..6]))
        .map(|v| Rumble { low: amp(v, 30), high: amp(v, 10) })
        .reduce(|a, b| Rumble { low: a.low.max(b.low), high: a.high.max(b.high) })
}

/// Decides when to send rumble: at once when it starts, then at most every
/// `RUMBLE_INTERVAL`, repeating a held value, until a stop has been sent.
#[derive(Default)]
pub struct RumblePacer {
    sent: Rumble,
    /// When the next packet may go; `None` while stopped.
    next: Option<Instant>,
    seq: u8,
}

impl RumblePacer {
    /// What to send now, with its sequence number, given the rumble wanted.
    pub fn poll(&mut self, want: Rumble, now: Instant) -> Option<(Rumble, u8)> {
        if self.next.is_some_and(|t| now < t) || (want.is_off() && self.sent.is_off()) {
            return None;
        }
        self.sent = want;
        self.next = (!want.is_off()).then_some(now + RUMBLE_INTERVAL);
        let seq = self.seq;
        self.seq = self.seq.wrapping_add(1);
        Some((want, seq))
    }

    /// When `poll` may next send without a change in the rumble wanted.
    pub fn next_due(&self) -> Option<Instant> {
        self.next
    }
}

// ---------------------------------------------------------------- calibration

pub const CONTROLLER_INFO_ADDR: u32 = 0x13000;
/// Factory stick calibration: 9 bytes, inside the 0x13080 / 0x130C0 blocks at +0x28.
pub const FACTORY_STICK_CAL: [u32; 2] = [0x130a8, 0x130e8];
/// User recalibration, marked by `b2 a1`. SDL reads the second stick at 0x1FC080, the
/// research notes list 0x1FC060; the marker makes trying both safe.
pub const USER_STICK_CAL: [&[u32]; 2] = [&[0x1fc040], &[0x1fc080, 0x1fc060]];

pub fn parse_user_stick_cal(block: &[u8]) -> Option<StickCalibration> {
    match block {
        [0xb2, 0xa1, rest @ ..] if rest.len() >= 9 => Some(StickCalibration::parse(rest)),
        _ => None,
    }
}

/// Stick centre and reach in each direction, in raw 12-bit units.
#[derive(Debug, Clone, Copy)]
pub struct StickCalibration {
    center: (u16, u16),
    plus: (u16, u16),
    minus: (u16, u16),
}

impl Default for StickCalibration {
    fn default() -> Self {
        Self { center: (2048, 2048), plus: (1500, 1500), minus: (1500, 1500) }
    }
}

impl StickCalibration {
    /// Three packed 12-bit pairs: centre, positive reach, negative reach. Implausible
    /// values (an erased block reads as all ones) give the defaults.
    pub fn parse(data: &[u8]) -> Self {
        let Some(d) = data.get(..9) else { return Self::default() };
        let (center, plus, minus) = (stick_xy(&d[0..3]), stick_xy(&d[3..6]), stick_xy(&d[6..9]));
        let fits = |c: u16, p: u16, m: u16| {
            (1024..=3072).contains(&c) && (256..=4095 - c).contains(&p) && (256..=c).contains(&m)
        };
        if fits(center.0, plus.0, minus.0) && fits(center.1, plus.1, minus.1) {
            Self { center, plus, minus }
        } else {
            Self::default()
        }
    }

    /// Raw reading → −1..1 per axis, with a radial deadzone.
    pub fn apply(&self, raw: (u16, u16), deadzone: f32) -> (f32, f32) {
        let norm = |v: u16, c: u16, plus: u16, minus: u16| {
            let d = v as f32 - c as f32;
            (d / if d >= 0.0 { plus } else { minus } as f32).clamp(-1.0, 1.0)
        };
        let x = norm(raw.0, self.center.0, self.plus.0, self.minus.0);
        let y = norm(raw.1, self.center.1, self.plus.1, self.minus.1);
        if x.hypot(y) < deadzone { (0.0, 0.0) } else { (x, y) }
    }
}

// ---------------------------------------------------------------- input

/// Bit positions of the 32-bit button field in report 0x05.
pub mod buttons {
    pub const Y: u32 = 1 << 0;
    pub const X: u32 = 1 << 1;
    pub const B: u32 = 1 << 2;
    pub const A: u32 = 1 << 3;
    /// Right Joy-Con rail buttons.
    pub const SR_R: u32 = 1 << 4;
    pub const SL_R: u32 = 1 << 5;
    pub const R: u32 = 1 << 6;
    pub const ZR: u32 = 1 << 7;
    pub const MINUS: u32 = 1 << 8;
    pub const PLUS: u32 = 1 << 9;
    pub const R_STICK: u32 = 1 << 10;
    pub const L_STICK: u32 = 1 << 11;
    pub const HOME: u32 = 1 << 12;
    pub const CAPTURE: u32 = 1 << 13;
    pub const C: u32 = 1 << 14;
    pub const DOWN: u32 = 1 << 16;
    pub const UP: u32 = 1 << 17;
    pub const RIGHT: u32 = 1 << 18;
    pub const LEFT: u32 = 1 << 19;
    /// Left Joy-Con rail buttons.
    pub const SR_L: u32 = 1 << 20;
    pub const SL_L: u32 = 1 << 21;
    pub const L: u32 = 1 << 22;
    pub const ZL: u32 = 1 << 23;
    pub const GR: u32 = 1 << 24;
    pub const GL: u32 = 1 << 25;

    /// Buttons each controller physically has; other bits are ignored.
    pub const LEFT_JOYCON: u32 = DOWN | UP | RIGHT | LEFT | SR_L | SL_L | L | ZL | MINUS | L_STICK | CAPTURE;
    pub const RIGHT_JOYCON: u32 = Y | X | B | A | SR_R | SL_R | R | ZR | PLUS | R_STICK | HOME | C;
    pub const PRO: u32 = (LEFT_JOYCON | RIGHT_JOYCON | GR | GL) & !(SR_L | SL_L | SR_R | SL_R);
}

/// Shortest 0x05 body we accept: everything through the battery voltage.
const MIN_REPORT: usize = 0x23;

/// The fields we use from report 0x05 (BLE layout, no id byte).
#[derive(Debug, Clone, Copy, Default)]
pub struct InputReport {
    pub buttons: u32,
    pub left_raw: (u16, u16),
    pub right_raw: (u16, u16),
    pub battery_volts: f32,
    /// ±8 g and ±2000 °/s full scale.
    pub accel: [i16; 3],
    pub gyro: [i16; 3],
}

impl InputReport {
    pub fn parse(d: &[u8]) -> Option<Self> {
        if d.len() < MIN_REPORT {
            return None;
        }
        let s16 = |o: usize| d.get(o..o + 2).map_or(0, |b| i16::from_le_bytes([b[0], b[1]]));
        Some(Self {
            buttons: le_uint(&d[0x04..0x08]) as u32,
            left_raw: stick_xy(&d[0x0a..0x0d]),
            right_raw: stick_xy(&d[0x0d..0x10]),
            battery_volts: le_uint(&d[0x1f..0x21]) as f32 / 1000.0,
            accel: [s16(0x30), s16(0x32), s16(0x34)],
            gyro: [s16(0x36), s16(0x38), s16(0x3a)],
        })
    }

    /// A wired input report (id byte first). Report 0x09 is what the controller sends
    /// until it is switched to 0x05; it carries no motion.
    pub fn parse_usb(data: &[u8]) -> Option<Self> {
        match *data.first()? {
            REPORT_COMMON => Self::parse(&data[1..]),
            REPORT_PRO if data.len() >= 12 => {
                // Byte 2 bits 2..5: battery level 0..9. Map it onto the 3.3–4.1 V range the UI uses.
                let level = ((data[2] >> 2) & 0x0f).min(9) as u32;
                Some(Self {
                    buttons: pro_report_buttons([data[3], data[4], data[5]]),
                    left_raw: stick_xy(&data[6..9]),
                    right_raw: stick_xy(&data[9..12]),
                    battery_volts: (3300 + level * 800 / 9) as f32 / 1000.0,
                    ..Default::default()
                })
            }
            _ => None,
        }
    }
}

/// Two 12-bit values packed little-endian into 3 bytes.
fn stick_xy(b: &[u8]) -> (u16, u16) {
    let v = le_uint(&b[..3]) as u32;
    ((v & 0xfff) as u16, (v >> 12) as u16)
}

/// Inverse of `stick_xy`.
pub fn pack_xy(x: u16, y: u16) -> [u8; 3] {
    let v = (x as u32 & 0xfff) | (y as u32 & 0xfff) << 12;
    [v as u8, (v >> 8) as u8, (v >> 16) as u8]
}

fn le_uint(b: &[u8]) -> u64 {
    b.iter().rev().fold(0, |acc, &x| (acc << 8) | x as u64)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frames() {
        assert_eq!(command(Transport::Ble, 0x09, 0x07, &[1, 2]), [0x09, 0x91, 0x01, 0x07, 0, 2, 0, 0, 1, 2]);
        assert_eq!(command(Transport::Usb, 0x09, 0x07, &[])[2], 0x00);
        assert_eq!(reply_payload(0x02, &[0x02, 0x01, 1, 4, 0x10, 0x78, 0, 0, 0xaa]), Some(&[0xaa][..]));
        assert_eq!(reply_payload(0x03, &[0x02; 9]), None);
    }

    #[test]
    fn joycons_get_their_own_feature_mask() {
        let mask = |pid| ble_init(pid).into_iter().find(|s| (s.0, s.1) == (0x0c, 0x04)).unwrap().2[0];
        assert_eq!(mask(PRO_CONTROLLER2_PID), 0x2f);
        assert_eq!(mask(JOYCON2_LEFT_PID), 0x37);
    }

    #[test]
    fn vibration_setup_matches_console_captures() {
        // Frames from the research notes' BLE initialisation sequences.
        let frame = |pid| {
            let (c, s, d) = ble_init(pid).into_iter().find(|s| (s.0, s.1) == (0x0a, 0x08)).unwrap();
            command(Transport::Ble, c, s, &d)
        };
        let head = [0x0a, 0x91, 0x01, 0x08, 0x00, 0x14, 0x00, 0x00, 0x01];
        let tail = [0x35, 0x00, 0x46, 0, 0, 0, 0, 0, 0, 0, 0];
        let pro = [&head[..], &[0xff; 8], &tail].concat();
        let joycon = [&head[..], &[0x59, 0x09, 0x00, 0x00, 0xff, 0xff, 0xff, 0xff], &tail].concat();
        assert_eq!(frame(PRO_CONTROLLER2_PID), pro);
        assert_eq!(frame(JOYCON2_RIGHT_PID), joycon);
    }

    #[test]
    fn ble_memory_read() {
        let (c, s, d) = ble_read_request(0x40, 0x13000);
        assert_eq!((c, s, d), (0x02, 0x04, vec![0x40, 0x7e, 0, 0, 0x00, 0x30, 0x01, 0x00]));
        let mut payload = vec![0x40, 0, 0, 0, 0x00, 0x30, 0x01, 0x00];
        payload.extend_from_slice(&[7; 0x40]);
        assert_eq!(ble_read_data(0x40, 0x13000, &payload).unwrap().len(), 0x40);
        assert!(ble_read_data(0x40, 0x13040, &payload).is_none());
    }

    #[test]
    fn usb_flash_read() {
        assert_eq!(usb_read_request(0x130a8).2, [0, 0, 0, 0, 0x80, 0x30, 0x01, 0x00]);
        let mut reply = vec![0u8; 16 + 0x40];
        reply[16 + 0x28] = 0xaa;
        assert_eq!(usb_read_data(&reply, 0x130a8).unwrap()[0], 0xaa);
    }

    #[test]
    fn user_calibration_needs_marker() {
        let mut block = [0xffu8; 11];
        assert!(parse_user_stick_cal(&block).is_none());
        block[..2].copy_from_slice(&[0xb2, 0xa1]);
        block[2..].copy_from_slice(&[0x00, 0x08, 0x80, 0xdc, 0xc5, 0x5d, 0xdc, 0xc5, 0x5d]);
        let c = parse_user_stick_cal(&block).unwrap();
        assert_eq!(c.apply((2048, 2048), 0.0), (0.0, 0.0));
        assert_eq!(c.apply((2048 + 1500, 2048), 0.0).0, 1.0);
    }

    #[test]
    fn erased_calibration_gives_defaults() {
        let c = StickCalibration::parse(&[0xff; 9]);
        assert_eq!(c.apply((2048 + 750, 2048), 0.0), (0.5, 0.0));
    }

    #[test]
    fn usb_reports() {
        let mut common = [0u8; 64];
        common[0] = REPORT_COMMON;
        common[1 + 5] = 0x10; // Home
        let r = InputReport::parse_usb(&common).unwrap();
        assert_eq!(r.buttons, buttons::HOME);

        // 0x09: B + ZL + C, sticks centred, battery level 9.
        let mut pro = [0u8; 64];
        pro[..12].copy_from_slice(&[REPORT_PRO, 0, 9 << 2, 0x01, 0x20, 0x10, 0x00, 0x08, 0x80, 0x00, 0x08, 0x80]);
        let r = InputReport::parse_usb(&pro).unwrap();
        assert_eq!(r.buttons, buttons::B | buttons::ZL | buttons::C);
        assert_eq!((r.left_raw, r.right_raw), ((2048, 2048), (2048, 2048)));
        assert!((r.battery_volts - 4.1).abs() < 1e-3);

        assert!(InputReport::parse_usb(&[0x30; 64]).is_none());
    }

    #[test]
    fn report_fields() {
        let mut d = [0u8; 64];
        d[0x0a..0x0d].copy_from_slice(&[0x00, 0xf8, 0x7f]);
        d[0x1f..0x21].copy_from_slice(&3900u16.to_le_bytes());
        d[0x36..0x38].copy_from_slice(&(-5i16).to_le_bytes());
        let r = InputReport::parse(&d).unwrap();
        assert_eq!(r.left_raw, (0x800, 0x7ff));
        assert_eq!((r.battery_volts, r.gyro[0]), (3.9, -5));
        assert_eq!(pack_xy(0x800, 0x7ff), [0x00, 0xf8, 0x7f]);
    }

    #[test]
    fn rumble_samples_match_sdl() {
        // Bytes worked out from SDL's EncodeHDRumble.
        assert_eq!(Rumble { low: 0, high: 0xffc0 }.sample(), [0x87, 0xfd, 0x2f, 0x11, 0x00]);
        assert_eq!(Rumble { low: 0xffc0, high: 0 }.sample(), [0x87, 0x01, 0x20, 0xd1, 0xff]);
        assert_eq!(Rumble::from_motors(2.0, -1.0), Rumble { low: 29000, high: 0 }, "clamped and capped");
    }

    #[test]
    fn rumble_reports() {
        let r = Rumble::from_motors(0.5, 0.25);
        let pro = rumble_report(Transport::Usb, PRO_CONTROLLER2_PID, r, 0x13);
        assert_eq!((pro.len(), pro[0], pro[1]), (64, 0x02, 0x53));
        assert_eq!(&pro[2..7], r.sample());
        assert_eq!(pro[0x01..0x11], pro[0x11..0x21], "both actuators");
        assert!(pro[0x21..].iter().all(|&b| b == 0));

        // Samples keep each amplitude's top 10 bits.
        let quantized = Rumble { low: r.low & !0x3f, high: r.high & !0x3f };
        assert_eq!(parse_rumble_report(&pro), Some(quantized));
        let mut one_side = pro.clone();
        one_side[0x11..0x21].fill(0);
        one_side[0x01] = 0x5f;
        assert_eq!(parse_rumble_report(&one_side), Some(quantized), "an unset block adds nothing");
        one_side[0x01] = 0x40;
        assert_eq!(parse_rumble_report(&one_side), None, "unknown sample format");
        assert_eq!(parse_rumble_report(&pro[..0x20]), None);

        let joycon = rumble_report(Transport::Ble, JOYCON2_RIGHT_PID, r, 0);
        assert_eq!((joycon.len(), joycon[0], joycon[1]), (0x2a, 0x00, 0x50));
        assert!(joycon[0x11..].iter().all(|&b| b == 0), "one actuator");
    }

    #[test]
    fn rumble_pacing() {
        let t = Instant::now();
        let ms = |n| t + Duration::from_millis(n);
        let (on, off) = (Rumble::from_motors(1.0, 0.0), Rumble::default());
        let mut p = RumblePacer::default();
        assert_eq!(p.poll(off, ms(0)), None, "nothing to stop");
        assert_eq!(p.poll(on, ms(0)), Some((on, 0)), "starts at once");
        assert_eq!(p.poll(on, ms(5)), None);
        assert_eq!(p.poll(on, ms(12)), Some((on, 1)), "held rumble is resent");
        assert_eq!(p.poll(off, ms(20)), None, "a stop waits its turn");
        assert_eq!(p.poll(off, ms(24)), Some((off, 2)));
        assert_eq!(p.poll(off, ms(100)), None, "sent once");
        assert_eq!(p.poll(on, ms(101)), Some((on, 3)));
    }

    #[test]
    fn advertisement() {
        let mut d = [0u8; 16];
        d[3..5].copy_from_slice(&NINTENDO_VENDOR_ID.to_le_bytes());
        d[5..7].copy_from_slice(&JOYCON2_LEFT_PID.to_le_bytes());
        d[10] = 0xec;
        let a = parse_advertisement(&d).unwrap();
        assert_eq!((a.vendor_id, a.product_id, a.reconnect_mac), (NINTENDO_VENDOR_ID, JOYCON2_LEFT_PID, 0xec));
    }

    #[test]
    fn pairing_sends_host_twice() {
        let steps = ble_pairing(0x4845_e68d_e3ec);
        assert_eq!(steps[0].2[2..8], [0xec, 0xe3, 0x8d, 0xe6, 0x45, 0x48]);
        assert_eq!(steps[0].2[2..8], steps[0].2[8..14]);
        assert_eq!(steps.last().unwrap().1, 0x03);
    }
}
