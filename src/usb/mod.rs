//! Wired USB worker: watches for a cable-connected Pro Controller 2, switches it to its
//! full input report and feeds the same pipeline as BLE. Commands and flash reads follow
//! SDL's `SDL_hidapi_switch2.c` (zlib).

mod winusb;

use crate::hidhide;
use crate::pipeline::{Feed, Slot};
use crate::protocol::{self as p, InputReport, RumblePacer, StickCalibration};
use crate::state::{Shared, Status, Tone};
use anyhow::{Result, anyhow, bail};
use hidapi::{HidApi, HidDevice};
use std::ffi::CString;
use std::sync::mpsc::{self, RecvTimeoutError, TryRecvError};
use std::thread;
use std::time::{Duration, Instant};
use windows::Win32::Devices::DeviceAndDriverInstallation::{
    CM_GET_DEVICE_INTERFACE_LIST_PRESENT, CM_Get_Device_Interface_List_SizeW, CM_Get_Device_Interface_ListW,
    CR_BUFFER_SMALL, CR_SUCCESS,
};
use windows::core::{GUID, PCWSTR};
use winusb::WinUsb;

const POLL: Duration = Duration::from_secs(1);
const STALL: Duration = Duration::from_secs(3);
/// How long closing the app waits for the wired session to end.
const QUIT_WAIT: Duration = Duration::from_secs(1);

/// The running wired worker.
pub struct Usb {
    /// Dropped to ask the worker to stop.
    stop: Option<mpsc::Sender<()>>,
    /// Disconnects when the worker exits.
    exited: mpsc::Receiver<()>,
}

impl Usb {
    /// Ends the wired session with the controller's LEDs off, so it doesn't look connected to
    /// an app that's gone, and stops the worker. Blocks for at most `QUIT_WAIT`.
    pub fn shut_down(&mut self) {
        self.stop.take();
        if let Err(RecvTimeoutError::Timeout) = self.exited.recv_timeout(QUIT_WAIT) {
            log::warn!("Wired session didn't end in time");
        }
    }
}

/// The worker's side of `Usb::shut_down`.
struct Stop(mpsc::Receiver<()>);

impl Stop {
    fn requested(&self) -> bool {
        matches!(self.0.try_recv(), Err(TryRecvError::Disconnected))
    }

    /// Waits `d`, or less if a stop is requested.
    fn sleep(&self, d: Duration) {
        let _ = self.0.recv_timeout(d);
    }
}

pub fn spawn(shared: Shared) -> Usb {
    let (stop_tx, stop) = mpsc::channel();
    let (exited_tx, exited) = mpsc::channel::<()>();
    thread::Builder::new()
        .name("usb".into())
        .spawn(move || {
            let _exited = exited_tx;
            let stop = Stop(stop);
            let mut api = match HidApi::new() {
                Ok(a) => a,
                Err(e) => {
                    shared.notice(Tone::Warning, format!("Wired USB unavailable: {e}"));
                    return;
                }
            };
            // hidapi opens every HID device to enumerate (~50 ms with a typical set), so it
            // only reruns when the Pro Controller 2 interfaces present change.
            let mut seen: Option<Vec<String>> = None;
            let mut found: Option<Found> = None;
            // A device that failed before sending input is skipped until it is unplugged.
            let mut failed: Option<CString> = None;
            while !stop.requested() {
                let present =
                    pro_hid_interfaces().inspect_err(|e| log::warn!("listing HID interfaces failed: {e:#}")).ok();
                if present.is_none() || present != seen {
                    seen = present;
                    api.refresh_devices().ok();
                    found = find(&api);
                    if found.is_none() {
                        failed = None;
                    }
                }
                if let Some(dev) = found.as_ref().filter(|f| failed.as_ref() != Some(&f.path))
                    && let Err(end) = session(&api, dev, &shared, &stop)
                {
                    log::info!("Wired session ended: {:#}", end.error);
                    if !end.got_input {
                        failed = Some(dev.path.clone());
                    }
                }
                stop.sleep(POLL);
            }
        })
        .expect("spawn usb thread");
    Usb { stop: Some(stop_tx), exited }
}

struct Found {
    path: CString,
    /// PnP instance id of the HID node, e.g. `HID\VID_057E&PID_2069&MI_00\8&ABC&0&0000`.
    instance: String,
}

/// Why a session ended, and whether input ever arrived (if not, don't retry in a loop).
struct SessionEnd {
    error: anyhow::Error,
    got_input: bool,
}

fn end(error: impl Into<anyhow::Error>, got_input: bool) -> SessionEnd {
    SessionEnd { error: error.into(), got_input }
}

/// A physical wired Pro Controller 2; our own USB/IP device is excluded by serial.
fn find(api: &HidApi) -> Option<Found> {
    api.device_list()
        .filter(|d| d.vendor_id() == p::NINTENDO_VENDOR_ID && d.product_id() == p::PRO_CONTROLLER2_PID)
        .filter(|d| !d.serial_number().unwrap_or_default().to_uppercase().contains("NX2EMU"))
        .min_by_key(|d| !(d.usage_page() == 0x01 && matches!(d.usage(), 0x04 | 0x05)))
        .map(|d| Found { path: d.path().to_owned(), instance: instance_id(&d.path().to_string_lossy()) })
}

/// Present HID interface paths with the Pro Controller 2's IDs, our USB/IP device included.
fn pro_hid_interfaces() -> Result<Vec<String>> {
    const GUID_DEVINTERFACE_HID: GUID = GUID::from_u128(0x4d1e55b2_f16f_11cf_88cb_001111000030);
    let ids = format!("VID_{:04X}&PID_{:04X}", p::NINTENDO_VENDOR_ID, p::PRO_CONTROLLER2_PID);
    let flags = CM_GET_DEVICE_INTERFACE_LIST_PRESENT;
    loop {
        let mut len = 0u32;
        let cr = unsafe { CM_Get_Device_Interface_List_SizeW(&mut len, &GUID_DEVINTERFACE_HID, PCWSTR::null(), flags) };
        if cr != CR_SUCCESS {
            bail!("CM_Get_Device_Interface_List_Size: {cr:?}");
        }
        let mut buf = vec![0u16; len as usize];
        match unsafe { CM_Get_Device_Interface_ListW(&GUID_DEVINTERFACE_HID, PCWSTR::null(), &mut buf, flags) } {
            CR_SUCCESS => {}
            CR_BUFFER_SMALL => continue, // an interface arrived since the size query
            cr => bail!("CM_Get_Device_Interface_List: {cr:?}"),
        }
        let mut paths: Vec<String> = String::from_utf16_lossy(&buf)
            .split('\0')
            .map(str::to_uppercase)
            .filter(|path| path.contains(&ids))
            .collect();
        paths.sort();
        return Ok(paths);
    }
}

/// `\\?\HID#VID_057E&PID_2069&MI_00#8&abc&0&0000#{guid}` → `HID\VID_057E&PID_2069&MI_00\8&ABC&0&0000`.
fn instance_id(path: &str) -> String {
    let s = path.trim_start_matches(r"\\?\").trim_start_matches(r"\\.\");
    let s = s.find("#{").map_or(s, |i| &s[..i]);
    s.replace('#', r"\").to_uppercase()
}

/// Runs until the controller fails (`Err`) or a stop is requested (`Ok`).
fn session(api: &HidApi, found: &Found, shared: &Shared, stop: &Stop) -> Result<(), SessionEnd> {
    // Waits for a Bluetooth session to hand over. Declared first so it is released last,
    // after the virtual pad and the HidHide state below are gone.
    let _claim = shared.claim_usb();
    shared.set_status(Status::Connecting("Wired: initializing".into()));
    log::info!("Wired Pro Controller 2 found");
    let dev = api.open_path(&found.path).map_err(|e| end(anyhow!("opening HID device: {e}"), false))?;

    let mut chan = match WinUsb::open(&found.instance) {
        Ok(w) => Channel::WinUsb(w),
        Err(e) => {
            log::warn!("WinUSB command interface unavailable ({e:#}); using HID output reports");
            Channel::Hid
        }
    };
    chan.startup(&dev);
    let cal = match &chan {
        Channel::WinUsb(w) => stick_calibration(w),
        Channel::Hid => Default::default(), // output reports can't return replies
    };

    let mut feed = Feed::new(shared, true);
    feed.attach(shared, Slot::Pro, cal);
    log::info!("Connected over USB ({})", chan.name());

    let mut cloak = Cloak { instance: found.instance.clone(), failed: false };
    let result = read_loop(&dev, &mut chan, &mut feed, &mut cloak, shared, stop);
    if result.is_ok() {
        // A cable keeps the controller on, so it would otherwise show player 1 with no app.
        chan.run(&dev, vec![p::leds_off()]);
    }
    cloak.set(false, shared);
    result
}

fn read_loop(
    dev: &HidDevice,
    chan: &mut Channel,
    feed: &mut Feed,
    cloak: &mut Cloak,
    shared: &Shared,
    stop: &Stop,
) -> Result<(), SessionEnd> {
    let mut got_input = false;
    let mut full_report = false;
    let mut last_input = Instant::now();
    let mut last_init = Instant::now();
    let mut last_cloak = Instant::now() - Duration::from_secs(1);
    let mut retries = 0;
    let mut rumble = RumblePacer::default();
    let mut buf = [0u8; 64];
    loop {
        if stop.requested() {
            return Ok(());
        }
        // Input arrives every few ms, often enough to pace rumble from here.
        let want = *shared.rumble.borrow();
        if let Some((r, seq)) = rumble.poll(want, Instant::now()) {
            let report = p::rumble_report(p::Transport::Usb, p::PRO_CONTROLLER2_PID, r, seq);
            dev.write(&report).map_err(|e| end(anyhow!("rumble write failed ({e})"), got_input))?;
        }
        if last_cloak.elapsed() > Duration::from_millis(250) {
            last_cloak = Instant::now();
            // Only hide once something can replace it, or games would see no controller.
            let want = shared.settings.hide_real() && shared.read(|i| i.active_pad.is_some());
            cloak.set(want, shared);
        }
        let n = dev.read_timeout(&mut buf, 100).map_err(|e| end(anyhow!("controller unplugged ({e})"), got_input))?;
        if n == 0 {
            feed.idle(shared);
            if last_input.elapsed() > STALL {
                return Err(end(anyhow!("no input for {} s", STALL.as_secs()), got_input));
            }
            continue;
        }
        last_input = Instant::now();
        let Some(r) = InputReport::parse_usb(&buf[..n]) else { continue };
        got_input = true;
        if buf[0] == p::REPORT_COMMON {
            full_report = true;
        } else if !full_report && retries < 3 && last_init.elapsed() > Duration::from_secs(1) {
            // Still on the power-on report: the pad sometimes ignores early commands.
            retries += 1;
            last_init = Instant::now();
            chan.startup(dev);
            if retries == 3 {
                shared.notice(
                    Tone::Warning,
                    "The wired controller stayed in basic mode: buttons and sticks work, but motion doesn't.",
                );
            }
        }
        feed.report(shared, Slot::Pro, &r);
    }
}

/// Drives HidHide for this controller; `hidhide` owns the hidden state.
struct Cloak {
    instance: String,
    /// Hiding failed; don't retry (and re-log) every tick.
    failed: bool,
}

impl Cloak {
    fn set(&mut self, want: bool, shared: &Shared) {
        if want == hidhide::is_hidden() || (want && self.failed) {
            return;
        }
        let r = if want { hidhide::hide(&self.instance) } else { hidhide::unhide() };
        match r {
            Ok(()) if want => log::info!("Real controller hidden from other apps (HidHide)"),
            Ok(()) => log::info!("Real controller visible to other apps again"),
            Err(e) if want => {
                self.failed = true;
                if shared.read(|i| i.hidhide_installed) {
                    shared.notice(Tone::Warning, format!("Couldn't hide the real controller: {e:#}"));
                }
            }
            Err(e) => shared.notice(Tone::Warning, format!("Couldn't unhide the real controller: {e:#}")),
        }
        let hidden = hidhide::is_hidden();
        shared.with(|i| i.real_hidden = hidden);
    }
}

enum Channel {
    WinUsb(WinUsb),
    Hid,
}

impl Channel {
    fn name(&self) -> &'static str {
        match self {
            Channel::WinUsb(_) => "WinUSB",
            Channel::Hid => "HID fallback",
        }
    }

    fn startup(&mut self, dev: &HidDevice) {
        self.run(dev, p::usb_init());
    }

    /// Sends each step, logging any that fails and carrying on.
    fn run(&mut self, dev: &HidDevice, steps: Vec<p::Step>) {
        for (c, s, data) in steps {
            let r = match self {
                Channel::WinUsb(w) => send(w, c, s, &data).map(drop),
                Channel::Hid => {
                    let mut report = vec![p::HID_OUTPUT_REPORT];
                    report.extend(p::command(p::Transport::Usb, c, s, &data));
                    report.resize(1 + p::HID_OUTPUT_LEN, 0);
                    dev.write(&report).map(drop).map_err(|e| anyhow!("{e}"))
                }
            };
            if let Err(e) = r {
                log::warn!("usb command {c:02x}:{s:02x} failed: {e:#}");
            }
            thread::sleep(Duration::from_millis(20));
        }
    }
}

/// The vendor bulk pipe pair; a trait so tests can stand in for the controller.
trait Bulk {
    fn write(&self, data: &[u8]) -> Result<()>;
    fn read(&self) -> Result<Vec<u8>>;
}

impl Bulk for WinUsb {
    fn write(&self, data: &[u8]) -> Result<()> {
        WinUsb::write(self, data)
    }
    fn read(&self) -> Result<Vec<u8>> {
        WinUsb::read(self)
    }
}

/// Sends a command and returns the whole reply. Like SDL, only the echoed command byte
/// is checked; the rest of the reply header isn't documented.
fn send(b: &impl Bulk, cmd: u8, sub: u8, data: &[u8]) -> Result<Vec<u8>> {
    b.write(&p::command(p::Transport::Usb, cmd, sub, data))?;
    for _ in 0..4 {
        let resp = b.read()?;
        if resp.first() == Some(&cmd) {
            return Ok(resp);
        }
    }
    bail!("no response to {cmd:02x}:{sub:02x}")
}

fn flash_read(b: &impl Bulk, addr: u32) -> Result<Vec<u8>> {
    let (c, s, d) = p::usb_read_request(addr);
    let reply = send(b, c, s, &d)?;
    p::usb_read_data(&reply, addr).map(<[u8]>::to_vec).ok_or_else(|| anyhow!("short flash reply at {addr:#x}"))
}

/// User calibration if a marked block exists, else factory, else defaults.
fn stick_calibration(b: &impl Bulk) -> [StickCalibration; 2] {
    std::array::from_fn(|i| {
        for &addr in p::USER_STICK_CAL[i] {
            if let Ok(block) = flash_read(b, addr)
                && let Some(c) = p::parse_user_stick_cal(&block)
            {
                return c;
            }
        }
        match flash_read(b, p::FACTORY_STICK_CAL[i]) {
            Ok(d) => StickCalibration::parse(&d),
            Err(e) => {
                log::warn!("usb stick {i} calibration read failed, using defaults: {e:#}");
                StickCalibration::default()
            }
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;

    #[test]
    fn instance_ids() {
        assert_eq!(
            instance_id(r"\\?\hid#vid_057e&pid_2069&mi_00#8&abc&0&0000#{4d1e55b2-f16f-11cf-88cb-001111000030}"),
            r"HID\VID_057E&PID_2069&MI_00\8&ABC&0&0000"
        );
    }

    /// Our USB/IP emulator's bulk handler, playing the controller.
    struct Emulated(RefCell<Vec<u8>>);
    impl Bulk for Emulated {
        fn write(&self, data: &[u8]) -> Result<()> {
            *self.0.borrow_mut() = crate::output::usbip::bulk_reply(data);
            Ok(())
        }
        fn read(&self) -> Result<Vec<u8>> {
            Ok(self.0.borrow().clone())
        }
    }

    #[test]
    fn calibration_falls_back_to_factory() {
        // The emulator has no user calibration (no b2 a1 marker) and a centered factory block.
        let cal = stick_calibration(&Emulated(RefCell::default()));
        let centre = cal.map(|c| c.apply((2048, 2048), 0.0));
        assert_eq!(centre, [(0.0, 0.0), (0.0, 0.0)]);
    }

    #[test]
    fn flash_read_uses_block_offsets() {
        let e = Emulated(RefCell::default());
        assert_eq!(&flash_read(&e, 0x13000).unwrap()[2..12], b"NX2EMU-1-1");
        assert_eq!(&flash_read(&e, 0x13002).unwrap()[..10], b"NX2EMU-1-1");
    }

    /// Exercises the real SetupAPI / hidapi enumeration on this machine.
    #[test]
    fn device_lookup_runs() {
        let api = HidApi::new().unwrap();
        let found = find(&api);
        let present = pro_hid_interfaces().unwrap();
        assert!(found.is_none() || !present.is_empty(), "the cheap listing must see what hidapi finds");
        let cmd = found.as_ref().map(|f| WinUsb::open(&f.instance).map(drop).map_err(|e| format!("{e:#}")));
        println!("hid: {:?}, winusb: {cmd:?}, interfaces: {present:?}", found.map(|f| f.instance));
    }
}
