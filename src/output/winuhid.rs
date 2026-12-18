//! Xbox One, DualShock 4 and DualSense devices via the WinUHid driver
//! (SDK compiled in by build.rs from vendor/winuhid).

use super::{PadInput, RumbleOut, VirtualPad};
use crate::protocol::{Rumble, buttons as sw};
use anyhow::{Result, bail};
use std::ffi::c_void;

unsafe extern "C" {
    fn WinUHidGetDriverInterfaceVersion() -> u32;

    fn WinUHidXOneCreate(info: *const c_void, ff: Option<XOneFfCallback>, ctx: *const c_void) -> *mut c_void;
    fn WinUHidXOneInitializeInputReport(report: *mut XOneReport);
    fn WinUHidXOneSetHatState(report: *mut XOneReport, hat_x: i32, hat_y: i32);
    fn WinUHidXOneReportInput(pad: *mut c_void, report: *const XOneReport) -> i32;
    fn WinUHidXOneDestroy(pad: *mut c_void);

    fn WinUHidPS4Create(
        info: *const Ps4Info,
        rumble: Option<PsRumbleCallback>,
        led: *const c_void,
        ctx: *const c_void,
    ) -> *mut c_void;
    fn WinUHidPS4InitializeInputReport(report: *mut PsReport);
    fn WinUHidPS4SetHatState(report: *mut PsReport, hat_x: i32, hat_y: i32);
    fn WinUHidPS4ReportInput(pad: *mut c_void, report: *const PsReport) -> i32;
    fn WinUHidPS4Destroy(pad: *mut c_void);

    fn WinUHidPS5Create(
        info: *const c_void,
        rumble: Option<PsRumbleCallback>,
        lightbar: *const c_void,
        player_led: *const c_void,
        trigger: *const c_void,
        mic_led: *const c_void,
        ctx: *const c_void,
    ) -> *mut c_void;
    fn WinUHidPS5InitializeInputReport(report: *mut PsReport);
    fn WinUHidPS5SetHatState(report: *mut PsReport, hat_x: i32, hat_y: i32);
    fn WinUHidPS5ReportInput(pad: *mut c_void, report: *const PsReport) -> i32;
    fn WinUHidPS5Destroy(pad: *mut c_void);
}

/// Returns the WinUHid driver interface version, or `None` if the driver isn't installed/usable.
pub fn driver_version() -> Option<u32> {
    match unsafe { WinUHidGetDriverInterfaceVersion() } {
        0 => None,
        v => Some(v),
    }
}

fn require_driver() -> Result<()> {
    if driver_version().is_none() {
        bail!("WinUHid driver not installed");
    }
    Ok(())
}

fn created(handle: *mut c_void, what: &str) -> Result<*mut c_void> {
    if handle.is_null() {
        bail!("creating WinUHid {what} failed: {}", std::io::Error::last_os_error());
    }
    Ok(handle)
}

fn reported(ok: i32) -> Result<()> {
    if ok == 0 {
        bail!("WinUHid input report failed: {}", std::io::Error::last_os_error());
    }
    Ok(())
}

/// The callback context for a pad's boxed `RumbleOut`. The pad keeps the box until its destroy
/// call has stopped the thread that runs the callback.
fn context(rumble: &RumbleOut) -> *const c_void {
    (rumble as *const RumbleOut).cast()
}

/// # Safety
/// `ctx` must come from `context` on a `RumbleOut` that is still alive.
unsafe fn rumble_out<'a>(ctx: *const c_void) -> &'a RumbleOut {
    unsafe { &*ctx.cast::<RumbleOut>() }
}

fn hat(b: u32) -> (i32, i32) {
    let x = (b & sw::RIGHT != 0) as i32 - (b & sw::LEFT != 0) as i32;
    let y = (b & sw::DOWN != 0) as i32 - (b & sw::UP != 0) as i32;
    (x, y)
}

fn bits(b: u32, pairs: &[(u32, u8)]) -> u8 {
    pairs.iter().filter(|(s, _)| b & s != 0).fold(0, |acc, (_, x)| acc | x)
}

// ---------------------------------------------------------------- Xbox One

/// `WINUHID_XONE_INPUT_REPORT` (vendor/winuhid/WinUHidDevs/WinUHidXOne.h).
#[repr(C, packed)]
#[derive(Clone, Copy, Default)]
struct XOneReport {
    left_x: u16,
    left_y: u16,
    right_x: u16,
    right_y: u16,
    left_trigger: u16,  // low 10 bits
    right_trigger: u16, // low 10 bits
    buttons1: u8,       // A B X Y LB RB Back Menu
    buttons2: u8,       // LS RS
    hat: u8,
    home: u8,
    battery: u8,
}
const _: () = assert!(size_of::<XOneReport>() == 17);

/// `WINUHID_XONE_FF_CB`: motor strengths in percent, called on WinUHid's rumble thread.
type XOneFfCallback =
    unsafe extern "C" fn(ctx: *const c_void, left: u8, right: u8, left_trigger: u8, right_trigger: u8);

/// The trigger motors have no counterpart on a Switch 2 controller.
unsafe extern "C" fn xone_rumble(ctx: *const c_void, left: u8, right: u8, _: u8, _: u8) {
    // SAFETY: WinUHid passes back the context `XboxPad::plug_in` gave it.
    let out = unsafe { rumble_out(ctx) };
    out.set(Rumble::from_motors(left as f32 / 100.0, right as f32 / 100.0));
}

pub struct XboxPad {
    handle: *mut c_void,
    /// Callback context; freed after `handle`'s destroy has stopped the callbacks.
    _rumble: Box<RumbleOut>,
}
// WinUHid device handles are internally locked and usable from any thread.
unsafe impl Send for XboxPad {}

impl XboxPad {
    pub fn plug_in(rumble: RumbleOut) -> Result<Self> {
        require_driver()?;
        let rumble = Box::new(rumble);
        let h = unsafe { WinUHidXOneCreate(std::ptr::null(), Some(xone_rumble), context(&rumble)) };
        Ok(Self { handle: created(h, "Xbox One controller")?, _rumble: rumble })
    }
}

impl Drop for XboxPad {
    fn drop(&mut self) {
        unsafe { WinUHidXOneDestroy(self.handle) };
    }
}

impl VirtualPad for XboxPad {
    fn update(&mut self, i: &PadInput, positional: bool) -> Result<()> {
        let b = i.buttons;
        let mut r = XOneReport::default();
        unsafe { WinUHidXOneInitializeInputReport(&mut r) };
        let (south, east, west, north) =
            if positional { (sw::B, sw::A, sw::Y, sw::X) } else { (sw::A, sw::B, sw::X, sw::Y) };
        r.buttons1 = bits(
            b,
            &[
                (south, 1 << 0),
                (east, 1 << 1),
                (west, 1 << 2),
                (north, 1 << 3),
                (sw::L, 1 << 4),
                (sw::R, 1 << 5),
                (sw::MINUS, 1 << 6),
                (sw::PLUS, 1 << 7),
            ],
        );
        r.buttons2 = bits(b, &[(sw::L_STICK, 1 << 0), (sw::R_STICK, 1 << 1)]);
        r.home = (b & sw::HOME != 0) as u8;
        // HID axes grow downward, so Y is inverted.
        let axis = |v: f32| ((v.clamp(-1.0, 1.0) + 1.0) * 32767.5) as u16;
        r.left_x = axis(i.left.0);
        r.left_y = axis(-i.left.1);
        r.right_x = axis(i.right.0);
        r.right_y = axis(-i.right.1);
        r.left_trigger = if b & sw::ZL != 0 { 0x3FF } else { 0 };
        r.right_trigger = if b & sw::ZR != 0 { 0x3FF } else { 0 };
        let (hx, hy) = hat(b);
        unsafe { WinUHidXOneSetHatState(&mut r, hx, hy) };
        reported(unsafe { WinUHidXOneReportInput(self.handle, &r) })
    }
}

// ------------------------------------------------------ DualShock 4 / DualSense

/// Both PS input reports are 64 packed bytes; fields are written at the offsets below.
#[repr(C)]
#[derive(Clone, Copy)]
struct PsReport([u8; 64]);

impl Default for PsReport {
    fn default() -> Self {
        Self([0; 64])
    }
}

/// Byte offsets inside `WINUHID_PS4_INPUT_REPORT` / `WINUHID_PS5_INPUT_REPORT`.
struct PsLayout {
    lt: usize,
    rt: usize,
    face: usize,     // hat:4, square, cross, circle, triangle
    shoulder: usize, // L1 R1 L2 R2 share options L3 R3
    meta: usize,     // home, touchpad (, mute)
    gyro: usize,     // 3 x i16, then accel 3 x i16
}

// Report 0x05 motion is ±8 g and ±2000 °/s over the i16 range. DualShock 4 and DualSense
// use 8192 LSB/g and 16 LSB per °/s (the scales SDL's PlayStation drivers assume).
const ACCEL_TO_PS: f32 = 8192.0 * 8.0 / 32767.0;
const GYRO_TO_PS: f32 = 16.0 * 2000.0 / 32767.0;

const PS4_LAYOUT: PsLayout = PsLayout { face: 5, shoulder: 6, meta: 7, lt: 8, rt: 9, gyro: 13 };

const PS5_LAYOUT: PsLayout = PsLayout { lt: 5, rt: 6, face: 8, shoulder: 9, meta: 10, gyro: 16 };

fn fill_ps(r: &mut PsReport, l: &PsLayout, i: &PadInput) {
    let b = i.buttons;
    let d = &mut r.0;
    let axis = |v: f32| ((v.clamp(-1.0, 1.0) + 1.0) * 127.5) as u8;
    d[1] = axis(i.left.0);
    d[2] = axis(-i.left.1);
    d[3] = axis(i.right.0);
    d[4] = axis(-i.right.1);
    d[l.lt] = if b & sw::ZL != 0 { 255 } else { 0 };
    d[l.rt] = if b & sw::ZR != 0 { 255 } else { 0 };
    // Face buttons by position: Switch B (bottom) → Cross, A (right) → Circle.
    d[l.face] = (d[l.face] & 0x0F) | bits(b, &[(sw::Y, 1 << 4), (sw::B, 1 << 5), (sw::A, 1 << 6), (sw::X, 1 << 7)]);
    d[l.shoulder] = bits(
        b,
        &[
            (sw::L, 1 << 0),
            (sw::R, 1 << 1),
            (sw::ZL, 1 << 2),
            (sw::ZR, 1 << 3),
            (sw::MINUS, 1 << 4),
            (sw::PLUS, 1 << 5),
            (sw::L_STICK, 1 << 6),
            (sw::R_STICK, 1 << 7),
        ],
    );
    d[l.meta] = bits(b, &[(sw::HOME, 1 << 0), (sw::CAPTURE, 1 << 1)]);

    // Axes as SDL maps Switch 2 motion: (x, z, −y).
    let g = [i.gyro[0] as f32, i.gyro[2] as f32, -(i.gyro[1] as f32)];
    let a = [i.accel[0] as f32, i.accel[2] as f32, -(i.accel[1] as f32)];
    let put = |d: &mut [u8; 64], off: usize, v: f32| {
        let v = v.round().clamp(i16::MIN as f32, i16::MAX as f32) as i16;
        d[off..off + 2].copy_from_slice(&v.to_le_bytes());
    };
    for k in 0..3 {
        put(d, l.gyro + 2 * k, g[k] * GYRO_TO_PS);
        put(d, l.gyro + 6 + 2 * k, a[k] * ACCEL_TO_PS);
    }
}

/// The WinUHid entry points that differ between the two PlayStation presets.
struct PsApi {
    layout: PsLayout,
    init: unsafe extern "C" fn(*mut PsReport),
    set_hat: unsafe extern "C" fn(*mut PsReport, i32, i32),
    report: unsafe extern "C" fn(*mut c_void, *const PsReport) -> i32,
    destroy: unsafe extern "C" fn(*mut c_void),
}

static PS4: PsApi = PsApi {
    layout: PS4_LAYOUT,
    init: WinUHidPS4InitializeInputReport,
    set_hat: WinUHidPS4SetHatState,
    report: WinUHidPS4ReportInput,
    destroy: WinUHidPS4Destroy,
};

static PS5: PsApi = PsApi {
    layout: PS5_LAYOUT,
    init: WinUHidPS5InitializeInputReport,
    set_hat: WinUHidPS5SetHatState,
    report: WinUHidPS5ReportInput,
    destroy: WinUHidPS5Destroy,
};

/// `WINUHID_PS4_FF_CB` / `WINUHID_PS5_RUMBLE_CB`: motor strengths 0..=255, called on
/// WinUHid's event thread.
type PsRumbleCallback = unsafe extern "C" fn(ctx: *const c_void, left: u8, right: u8);

unsafe extern "C" fn ps_rumble(ctx: *const c_void, left: u8, right: u8) {
    // SAFETY: WinUHid passes back the context `PsPad`'s constructor gave it.
    let out = unsafe { rumble_out(ctx) };
    out.set(Rumble::from_motors(left as f32 / 255.0, right as f32 / 255.0));
}

/// `WINUHID_PRESET_DEVICE_INFO` (vendor/winuhid/WinUHidDevs/WinUHidDevs.h).
#[repr(C)]
struct PresetDeviceInfo {
    vendor_id: u16,
    product_id: u16,
    version_number: u16,
    container_id: windows::core::GUID,
    instance_id: *const u16,
    hardware_ids: *const u16,
}

/// `WINUHID_PS4_GAMEPAD_INFO` (vendor/winuhid/WinUHidDevs/WinUHidPS4.h).
#[repr(C)]
struct Ps4Info {
    basic: *const PresetDeviceInfo,
    mac: [u8; 6],
}

/// A wired DualShock 4's HID version number. Chromium picks USB or Bluetooth rumble reports
/// by it, and WinUHid's preset leaves it 0, which Chromium reads as Bluetooth: its rumble
/// reports then go to report 0x11, which WinUHid ignores.
const DS4_USB_VERSION: u16 = 0x0100;

/// A virtual DualShock 4 or DualSense.
pub struct PsPad {
    handle: *mut c_void,
    api: &'static PsApi,
    /// Callback context; freed after `handle`'s destroy has stopped the callbacks.
    _rumble: Box<RumbleOut>,
}
unsafe impl Send for PsPad {}

impl PsPad {
    pub fn dualshock4(rumble: RumbleOut) -> Result<Self> {
        require_driver()?;
        let rumble = Box::new(rumble);
        let basic = PresetDeviceInfo {
            vendor_id: 0x054c,
            product_id: 0x05c4,
            version_number: DS4_USB_VERSION,
            container_id: windows::core::GUID::zeroed(),
            instance_id: std::ptr::null(),
            hardware_ids: std::ptr::null(),
        };
        // An all-zero MAC, as WinUHid uses when given no info.
        let info = Ps4Info { basic: &basic, mac: [0; 6] };
        let h = unsafe { WinUHidPS4Create(&info, Some(ps_rumble), std::ptr::null(), context(&rumble)) };
        Ok(Self { handle: created(h, "DualShock 4")?, api: &PS4, _rumble: rumble })
    }

    pub fn dualsense(rumble: RumbleOut) -> Result<Self> {
        require_driver()?;
        let rumble = Box::new(rumble);
        let null = std::ptr::null();
        let h = unsafe { WinUHidPS5Create(null, Some(ps_rumble), null, null, null, null, context(&rumble)) };
        Ok(Self { handle: created(h, "DualSense")?, api: &PS5, _rumble: rumble })
    }
}

impl Drop for PsPad {
    fn drop(&mut self) {
        unsafe { (self.api.destroy)(self.handle) };
    }
}

impl VirtualPad for PsPad {
    fn update(&mut self, i: &PadInput, _positional: bool) -> Result<()> {
        let mut r = PsReport::default();
        unsafe { (self.api.init)(&mut r) };
        fill_ps(&mut r, &self.api.layout, i);
        let (hx, hy) = hat(i.buttons);
        unsafe { (self.api.set_hat)(&mut r, hx, hy) };
        reported(unsafe { (self.api.report)(self.handle, &r) })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ps_face_buttons_are_positional() {
        let mut r = PsReport::default();
        fill_ps(&mut r, &PS5_LAYOUT, &PadInput { buttons: sw::B, ..Default::default() });
        assert_eq!(r.0[PS5_LAYOUT.face] & 0xF0, 1 << 5); // Cross
    }
}
