//! BLE worker: scans for Switch 2 controllers, runs one GATT session per controller, and
//! feeds them into a single virtual pad: a Pro Controller 2, or a Joy-Con 2 pair or single.

use crate::pipeline::{Feed, Slot};
use crate::protocol::{self as p, InputReport, Rumble, RumblePacer, StickCalibration};
use crate::state::{Claim, Shared, Status, Tone};
use anyhow::{Context, Result, anyhow, bail};
use btleplug::api::{
    Central, CentralEvent, CharPropFlags, Characteristic, Manager as _, Peripheral as _, ScanFilter, WriteType,
};
use btleplug::platform::{Manager, Peripheral, PeripheralId};
use futures::StreamExt;
use std::collections::HashSet;
use std::sync::mpsc::RecvTimeoutError;
use std::time::Duration;
use tokio::sync::{mpsc, watch};
use tokio::time::{Instant, timeout, timeout_at};

const COMMAND_TIMEOUT: Duration = Duration::from_secs(2);
/// With no input for this long, check the controller is still connected.
const INPUT_STALL: Duration = Duration::from_secs(3);
/// How long closing the app waits for controllers to turn off.
const POWER_OFF_WAIT: Duration = Duration::from_secs(3);

/// The running BLE worker.
pub struct Ble {
    quit: watch::Sender<bool>,
    exited: std::sync::mpsc::Receiver<()>,
}

impl Ble {
    /// Turns off the connected controllers and stops the worker, so they don't stay on looking
    /// for a host that's gone. Blocks for at most `POWER_OFF_WAIT`.
    pub fn power_off(&self) {
        self.quit.send_replace(true);
        if let Err(RecvTimeoutError::Timeout) = self.exited.recv_timeout(POWER_OFF_WAIT) {
            log::warn!("Bluetooth controllers didn't turn off in time");
        }
    }
}

pub fn spawn(shared: Shared) -> Ble {
    let (quit, quit_rx) = watch::channel(false);
    let (exited_tx, exited) = std::sync::mpsc::channel();
    std::thread::Builder::new()
        .name("ble".into())
        .spawn(move || {
            let _exited = exited_tx;
            // One worker per controller of the largest set, a Joy-Con pair.
            let rt = tokio::runtime::Builder::new_multi_thread()
                .worker_threads(2)
                .enable_all()
                .build()
                .expect("tokio runtime");
            rt.block_on(async {
                let mut quit = quit_rx;
                while !*quit.borrow() {
                    if let Err(e) = run(&shared, quit.clone()).await {
                        shared.set_idle_status(Status::Error(format!("{e:#}")));
                        log::error!("{e:#}");
                    }
                    timeout(Duration::from_secs(3), quit.wait_for(|q| *q)).await.ok();
                }
            });
        })
        .expect("spawn ble thread");
    Ble { quit, exited }
}

/// From a session task to the worker loop.
enum Event {
    Ready(Slot, [StickCalibration; 2]),
    Report(Slot, InputReport),
    Ended(Slot, anyhow::Error),
}

/// Why a session should end.
#[derive(Clone, Copy)]
enum Stop {
    Disconnect(&'static str),
    /// The app is closing: turn the controller off first.
    PowerOff,
}

/// A session task; dropping this asks it to disconnect.
struct Running {
    slot: Slot,
    id: PeripheralId,
    stop: watch::Sender<Option<Stop>>,
}

impl Running {
    fn stop(&self, why: Stop) {
        self.stop.send_if_modified(|r| {
            let first = r.is_none();
            r.get_or_insert(why);
            first
        });
    }
}

impl Drop for Running {
    fn drop(&mut self) {
        self.stop(Stop::Disconnect("Bluetooth worker stopped"));
    }
}

/// Runs until the app closes or Bluetooth fails.
async fn run(shared: &Shared, mut quit: watch::Receiver<bool>) -> Result<()> {
    shared.set_idle_status(Status::Starting);
    let host_mac = host_bluetooth_mac().context("reading local Bluetooth adapter address (is Bluetooth on?)")?;
    log::info!("Local adapter {}", fmt_mac(host_mac));

    let manager = Manager::new().await?;
    let adapter = manager.adapters().await?.into_iter().next().ok_or_else(|| anyhow!("no Bluetooth adapter"))?;
    let mut events = adapter.events().await?;
    let (tx, mut rx) = mpsc::unbounded_channel();
    let mut tick = tokio::time::interval(Duration::from_millis(250));
    let mut warned = HashSet::new();
    let mut warn_once = |key: (PeripheralId, &'static str), msg: String| {
        if warned.insert(key) {
            shared.notice(Tone::Warning, msg);
        }
    };

    // Declared in drop order: sessions stop, then the pad unplugs, then the claim goes.
    let mut claim: Option<Claim> = None;
    let mut feed: Option<Feed> = None;
    let mut running: Vec<Running> = Vec::new();
    let mut scanning = false;
    let mut idle_shown = false;

    loop {
        let usb_waiting = shared.usb_waiting();
        let want_scan = match running.as_slice() {
            [] => shared.ble_may_scan(),
            // A lone Joy-Con can still be joined by its partner.
            [r] => !usb_waiting && r.slot != Slot::Pro,
            _ => false,
        };
        if want_scan != scanning {
            if want_scan {
                adapter.start_scan(ScanFilter::default()).await?;
            } else {
                adapter.stop_scan().await.ok();
            }
            scanning = want_scan;
        }
        if running.is_empty() && want_scan {
            if !idle_shown && shared.set_idle_status(Status::Scanning) {
                log::info!("Scanning for controllers");
                idle_shown = true;
            }
        } else {
            idle_shown = false;
        }

        tokio::select! {
            ev = events.next() => match ev {
                Some(CentralEvent::ManufacturerDataAdvertisement { id, manufacturer_data }) if want_scan => {
                    let Some(adv) = manufacturer_data.get(&p::NINTENDO_COMPANY_ID).and_then(|d| p::parse_advertisement(d))
                    else { continue };
                    if adv.vendor_id != p::NINTENDO_VENDOR_ID || running.iter().any(|r| r.id == id) {
                        continue;
                    }
                    let Some(slot) = Slot::of(adv.product_id) else {
                        warn_once((id, "pid"), format!("{} isn't supported yet.", p::product_name(adv.product_id)));
                        continue;
                    };
                    let slots: Vec<Slot> = running.iter().map(|r| r.slot).collect();
                    if !slot.fits_with(&slots) {
                        warn_once((id, "fit"), format!("{} can't join the controller that's already connected.", slot.name()));
                        continue;
                    }
                    let pairing = match adv.reconnect_mac {
                        0 => true,
                        m if m == host_mac => false,
                        m => {
                            warn_once((id, "host"), format!("{} is paired with another device ({}). Hold SYNC to pair it with this PC.", slot.name(), fmt_mac(m)));
                            continue;
                        }
                    };
                    if claim.is_none() {
                        // Fails if a cable arrived since scanning started.
                        let Some(c) = shared.try_claim_ble() else { continue };
                        claim = Some(c);
                    }
                    log::info!("Found {}{}", slot.name(), if pairing { " in pairing mode" } else { "" });
                    let peripheral = match adapter.peripheral(&id).await {
                        Ok(p) => p,
                        Err(e) => {
                            log::warn!("{}: {e}", slot.name());
                            if running.is_empty() {
                                claim = None;
                            }
                            continue;
                        }
                    };
                    let (stop, stop_rx) = watch::channel(None);
                    let session = Session {
                        peripheral,
                        slot,
                        pairing,
                        host_mac,
                        show_status: running.is_empty(),
                        shared: shared.clone(),
                        tx: tx.clone(),
                    };
                    tokio::spawn(session.run(stop_rx));
                    running.push(Running { slot, id, stop });
                }
                Some(CentralEvent::DeviceDisconnected(id)) => {
                    if let Some(r) = running.iter().find(|r| r.id == id) {
                        r.stop(Stop::Disconnect("controller disconnected"));
                    }
                }
                Some(_) => {}
                None => bail!("Bluetooth event stream ended"),
            },
            Some(ev) = rx.recv() => match ev {
                Event::Ready(slot, cal) => {
                    feed.get_or_insert_with(|| Feed::new(shared, false)).attach(shared, slot, cal);
                    log::info!("{} connected over Bluetooth", slot.name());
                }
                Event::Report(slot, r) => {
                    if let Some(f) = feed.as_mut() {
                        f.report(shared, slot, &r);
                    }
                }
                Event::Ended(slot, e) => {
                    log::info!("{}: Bluetooth session ended: {e:#}", slot.name());
                    running.retain(|r| r.slot != slot);
                    if let Some(f) = feed.as_mut() {
                        f.detach(shared, slot);
                    }
                    if running.is_empty() {
                        feed = None;
                        claim = None;
                    }
                }
            },
            _ = tick.tick() => {
                if let Some(f) = feed.as_mut() {
                    f.idle(shared);
                }
                if usb_waiting {
                    running.iter().for_each(|r| r.stop(Stop::Disconnect("wired controller connected; handing over to USB")));
                }
            }
            _ = quit.wait_for(|q| *q) => {
                running.iter().for_each(|r| r.stop(Stop::PowerOff));
                while !running.is_empty() {
                    if let Some(Event::Ended(slot, _)) = rx.recv().await {
                        log::info!("{} turned off", slot.name());
                        running.retain(|r| r.slot != slot);
                    }
                }
                return Ok(());
            }
        }
    }
}

/// One controller's GATT session, run as its own task.
struct Session {
    peripheral: Peripheral,
    slot: Slot,
    /// The controller is in pairing mode: bond it to this PC.
    pairing: bool,
    host_mac: u64,
    /// Only the first controller drives the status line; a joining partner just logs.
    show_status: bool,
    shared: Shared,
    tx: mpsc::UnboundedSender<Event>,
}

impl Session {
    async fn run(self, mut stop: watch::Receiver<Option<Stop>>) {
        let (error, power_off) = tokio::select! {
            r = self.serve() => match r {
                Err(e) => (e, false),
            },
            r = stop.wait_for(Option::is_some) => match r.ok().and_then(|r| *r) {
                Some(Stop::Disconnect(reason)) => (anyhow!(reason), false),
                Some(Stop::PowerOff) => (anyhow!("app closing"), true),
                None => (anyhow!("worker gone"), false),
            },
        };
        if power_off && let Err(e) = self.power_off().await {
            log::warn!("{}: couldn't turn it off: {e:#}", self.slot.name());
        }
        timeout(Duration::from_secs(3), self.peripheral.disconnect()).await.ok();
        self.tx.send(Event::Ended(self.slot, error)).ok();
    }

    async fn serve(&self) -> Result<std::convert::Infallible> {
        let Session { ref peripheral, slot, pairing, host_mac, show_status, ref shared, ref tx } = *self;
        let step = |s: &str| {
            if show_status {
                shared.set_status(Status::Connecting(format!("{}: {s}", slot.name())));
            } else {
                log::info!("{}: {s}…", slot.name());
            }
        };
        step("connecting");
        timeout(Duration::from_secs(15), peripheral.connect()).await.context("connect timed out")??;
        peripheral.discover_services().await?;

        let chars = peripheral.characteristics();
        let find = |u| chars.iter().find(|c| c.uuid == u).cloned();
        let (Some(input_char), Some(write_char), Some(resp_char)) =
            (find(p::INPUT_REPORT_UUID), find(p::COMMAND_WRITE_UUID), find(p::COMMAND_RESPONSE_UUID))
        else {
            for c in &chars {
                log::warn!("char {} props {:?}", c.uuid, c.properties);
            }
            bail!("controller is missing expected GATT characteristics");
        };
        let write_type = write_type(&write_char);
        let vibration = find(p::vibration_uuid(slot.pid()));
        if vibration.is_none() {
            log::warn!("{}: no vibration characteristic, so it won't rumble", slot.name());
        }

        let (resp_tx, resp_rx) = mpsc::unbounded_channel();
        let (input_tx, mut input_rx) = mpsc::unbounded_channel();
        let mut notifications = peripheral.notifications().await?;
        let forwarder = tokio::spawn(async move {
            while let Some(n) = notifications.next().await {
                let tx = if n.uuid == p::INPUT_REPORT_UUID { &input_tx } else { &resp_tx };
                if tx.send(n.value).is_err() {
                    break;
                }
            }
        });
        let _forwarder = AbortOnDrop(forwarder);

        peripheral.subscribe(&resp_char).await.context("subscribing to command responses")?;
        let mut cmd = Commander { peripheral, write_char, write_type, responses: resp_rx };

        step("initializing");
        // Best effort per step; a controller that answers none of them isn't usable.
        let mut answered = 0;
        for (c, s, data) in p::ble_init(slot.pid()) {
            match cmd.send(c, s, &data).await {
                Ok(_) => answered += 1,
                Err(e) => log::warn!("init {c:02x}:{s:02x}: {e:#}"),
            }
        }
        if answered == 0 {
            bail!("controller did not answer any setup command");
        }

        match cmd.read_memory(0x40, p::CONTROLLER_INFO_ADDR).await {
            // Serial at +0x02 (16 bytes), product ID at +0x14.
            Ok(info) if info.len() >= 22 => {
                let serial = String::from_utf8_lossy(&info[2..18]).trim_matches('\0').to_string();
                let pid = u16::from_le_bytes([info[20], info[21]]);
                log::info!("{} serial {serial}", p::product_name(pid));
            }
            Ok(_) => {}
            Err(e) => log::warn!("controller info read failed: {e:#}"),
        }

        // A Joy-Con keeps its one stick's calibration in the first stick's slot.
        let reads: &[(usize, usize)] = match slot {
            Slot::Pro => &[(0, 0), (1, 1)],
            Slot::Left => &[(0, 0)],
            Slot::Right => &[(0, 1)],
        };
        let mut cal = [StickCalibration::default(); 2];
        for &(flash, out) in reads {
            match cmd.stick_calibration(flash).await {
                Ok(c) => cal[out] = c,
                Err(e) => log::warn!("stick {flash} calibration read failed, using defaults: {e:#}"),
            }
        }

        if pairing {
            step("pairing");
            for (c, s, data) in p::ble_pairing(host_mac) {
                cmd.send(c, s, &data).await.with_context(|| format!("pairing step {c:02x}:{s:02x}"))?;
            }
            shared
                .notice(Tone::Info, format!("{} paired. Next time, just press any button to reconnect.", slot.name()));
        }

        peripheral.subscribe(&input_char).await.context("subscribing to input reports")?;
        tx.send(Event::Ready(slot, cal)).map_err(|_| anyhow!("worker gone"))?;

        let _rumble = vibration
            .map(|v| AbortOnDrop(tokio::spawn(send_rumble(peripheral.clone(), v, slot, shared.rumble.subscribe()))));

        loop {
            match timeout(INPUT_STALL, input_rx.recv()).await {
                Ok(Some(data)) => {
                    if let Some(r) = InputReport::parse(&data) {
                        tx.send(Event::Report(slot, r)).map_err(|_| anyhow!("worker gone"))?;
                    }
                }
                Ok(None) => bail!("notification stream closed"),
                Err(_) => {
                    if !peripheral.is_connected().await.unwrap_or(false) {
                        bail!("controller disconnected");
                    }
                }
            }
        }
    }

    /// Sends the power-off command without waiting for a reply, as it has none.
    async fn power_off(&self) -> Result<()> {
        let chars = self.peripheral.characteristics();
        // Not discovered yet if the session was still connecting.
        let Some(c) = chars.iter().find(|c| c.uuid == p::COMMAND_WRITE_UUID) else { return Ok(()) };
        let (cmd, sub, data) = p::power_off();
        let frame = p::command(p::Transport::Ble, cmd, sub, &data);
        timeout(COMMAND_TIMEOUT, self.peripheral.write(c, &frame, write_type(c))).await.context("timed out")??;
        Ok(())
    }
}

/// Sends the rumble wanted to one controller, at the pacer's times, until the session aborts it.
async fn send_rumble(
    peripheral: Peripheral,
    vibration: Characteristic,
    slot: Slot,
    mut wanted: watch::Receiver<Rumble>,
) {
    let mut pacer = RumblePacer::default();
    // Writes are failing; logged once until one succeeds.
    let mut failing = false;
    loop {
        let want = *wanted.borrow_and_update();
        if let Some((r, seq)) = pacer.poll(want, std::time::Instant::now()) {
            let report = p::rumble_report(p::Transport::Ble, slot.pid(), r, seq);
            match peripheral.write(&vibration, &report, WriteType::WithoutResponse).await {
                Ok(()) => failing = false,
                Err(e) if !failing => {
                    failing = true;
                    log::warn!("{}: rumble write failed: {e}", slot.name());
                }
                Err(_) => {}
            }
        }
        // While rumbling, wake to resend it even if the rumble wanted doesn't change.
        let changed = match pacer.next_due() {
            Some(due) => timeout_at(Instant::from_std(due), wanted.changed()).await.unwrap_or(Ok(())),
            None => wanted.changed().await,
        };
        if changed.is_err() {
            return; // the app is closing
        }
    }
}

/// With a response where the controller allows it, so a write is known to have landed.
fn write_type(c: &Characteristic) -> WriteType {
    if c.properties.contains(CharPropFlags::WRITE) { WriteType::WithResponse } else { WriteType::WithoutResponse }
}

struct Commander<'a> {
    peripheral: &'a Peripheral,
    write_char: Characteristic,
    write_type: WriteType,
    responses: mpsc::UnboundedReceiver<Vec<u8>>,
}

impl Commander<'_> {
    async fn send(&mut self, cmd: u8, sub: u8, data: &[u8]) -> Result<Vec<u8>> {
        while self.responses.try_recv().is_ok() {}
        let frame = p::command(p::Transport::Ble, cmd, sub, data);
        self.peripheral.write(&self.write_char, &frame, self.write_type).await?;
        let resp = timeout(COMMAND_TIMEOUT, async {
            loop {
                match self.responses.recv().await {
                    Some(r) if r.first() == Some(&cmd) => return Ok(r),
                    Some(_) => continue,
                    None => bail!("notification stream closed"),
                }
            }
        })
        .await
        .map_err(|_| anyhow!("timeout waiting for response to {cmd:02x}:{sub:02x}"))??;
        p::reply_payload(cmd, &resp).map(<[u8]>::to_vec).ok_or_else(|| anyhow!("short reply to {cmd:02x}:{sub:02x}"))
    }

    async fn read_memory(&mut self, len: u8, addr: u32) -> Result<Vec<u8>> {
        let (c, s, d) = p::ble_read_request(len, addr);
        let payload = self.send(c, s, &d).await?;
        p::ble_read_data(len, addr, &payload).ok_or_else(|| anyhow!("bad memory read at {addr:#x}"))
    }

    /// User calibration if a marked block exists, else factory.
    async fn stick_calibration(&mut self, idx: usize) -> Result<StickCalibration> {
        for &addr in p::USER_STICK_CAL[idx] {
            if let Ok(block) = self.read_memory(0x0b, addr).await
                && let Some(c) = p::parse_user_stick_cal(&block)
            {
                return Ok(c);
            }
        }
        Ok(StickCalibration::parse(&self.read_memory(0x0b, p::FACTORY_STICK_CAL[idx]).await?))
    }
}

struct AbortOnDrop(tokio::task::JoinHandle<()>);
impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        self.0.abort();
    }
}

fn host_bluetooth_mac() -> Result<u64> {
    use windows::Devices::Bluetooth::BluetoothAdapter;
    let adapter = BluetoothAdapter::GetDefaultAsync()?.get()?;
    Ok(adapter.BluetoothAddress()?)
}

fn fmt_mac(m: u64) -> String {
    let b = m.to_be_bytes();
    b[2..].iter().map(|x| format!("{x:02X}")).collect::<Vec<_>>().join(":")
}
