//! Native mode: a loopback USB/IP server presenting a wired Switch 2 Pro Controller,
//! attached locally with usbip-win2's `usbip.exe`.
//!
//! The wire protocol is USB/IP 1.1.1 (Linux `Documentation/usb/usbip_protocol.rst`).
//! The device has a HID interface streaming input report 0x05 and a vendor bulk
//! interface for commands. SDL's Switch 2 driver only reads data back from flash reads,
//! so other commands just get an acknowledgement.

use super::{PadInput, RumbleOut, VirtualPad};
use crate::protocol::{self as p, buttons as sw};
use anyhow::{Context, Result, bail};
use std::collections::VecDeque;
use std::io::{Read, Write};
use std::net::{Shutdown, TcpListener, TcpStream};
use std::os::windows::process::CommandExt;
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, Weak};
use std::thread;
use std::time::{Duration, Instant};

const USBIP_EXE: &str = r"C:\Program Files\USBip\usbip.exe";
const HOST: &str = "127.0.0.1";
const PORT: u16 = 3240;
const BUS_ID: &str = "1-1";
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

const BCD_DEVICE: u16 = 0x0100;
const SERIAL: &str = "NX2EMU-1-1";
/// Interface GUID WinUSB registers for the vendor interface, as a real controller declares it.
const WINUSB_GUID: &str = "{6F13725E-EF0E-4FD3-AE5F-B2DE989EC825}";

const USBIP_VERSION: u16 = 0x0111;
const OP_REQ_DEVLIST: u16 = 0x8005;
const OP_REP_DEVLIST: u16 = 0x0005;
const OP_REQ_IMPORT: u16 = 0x8003;
const OP_REP_IMPORT: u16 = 0x0003;
const USBIP_CMD_SUBMIT: u32 = 1;
const USBIP_CMD_UNLINK: u32 = 2;
const USBIP_RET_SUBMIT: u32 = 3;
const USBIP_RET_UNLINK: u32 = 4;
const DIR_IN: u32 = 1;

const REPORT_LEN: usize = 64;
/// Vendor-page HID: input report 0x05 and output report 0x02, 63 bytes each.
const REPORT_DESCRIPTOR: &[u8] = &[
    0x06, 0x00, 0xff, // Usage Page (vendor)
    0x09, 0x01, //       Usage
    0xa1, 0x01, //       Collection (application)
    0x15, 0x00, 0x26, 0xff, 0x00, 0x75, 0x08, 0x95, 0x3f, // bytes 0..255, 63 of them
    0x85, 0x05, 0x09, 0x01, 0x81, 0x02, // Report 0x05: input
    0x85, 0x02, 0x09, 0x01, 0x91, 0x02, // Report 0x02: output
    0xc0,
];

/// Longest wait for new input before repeating the last; keeps reports at 250 Hz or more.
const IN_INTERVAL: Duration = Duration::from_millis(4);

pub fn usbip_installed() -> bool {
    Path::new(USBIP_EXE).exists()
}

/// State shared by the pad (writer) and the server thread (reader).
struct Shared {
    /// The latest input and how many updates came before it.
    input: Mutex<(PadInput, u64)>,
    updated: Condvar,
    running: AtomicBool,
    client: Mutex<Option<TcpStream>>,
    /// The pad's `RumbleOut`. The server may briefly outlive the pad, so it only borrows it:
    /// whoever lets go last turns rumble off, after any rumble the server set.
    rumble: Weak<RumbleOut>,
}

impl Shared {
    fn new(rumble: Weak<RumbleOut>) -> Arc<Self> {
        Arc::new(Self {
            input: Mutex::default(),
            updated: Condvar::new(),
            running: AtomicBool::new(true),
            client: Mutex::default(),
            rumble,
        })
    }

    fn set_input(&self, i: &PadInput) {
        let mut input = self.input.lock().unwrap();
        *input = (*i, input.1 + 1);
        self.updated.notify_all();
    }
}

pub struct NativePad {
    shared: Arc<Shared>,
    /// Resolves to the vhci port usbip-win2 attached us to, for an exact detach.
    attach: Option<thread::JoinHandle<Option<u32>>>,
    _rumble: Arc<RumbleOut>,
}

impl NativePad {
    pub fn plug_in(rumble: RumbleOut) -> Result<Self> {
        if !usbip_installed() {
            bail!("usbip-win2 not installed ({USBIP_EXE} missing)");
        }
        detach_ours();
        let listener = bind_with_retry().with_context(|| format!("binding USB/IP server on {HOST}:{PORT}"))?;
        listener.set_nonblocking(true)?;
        let rumble = Arc::new(rumble);
        let shared = Shared::new(Arc::downgrade(&rumble));
        let s = shared.clone();
        thread::Builder::new().name("usbip".into()).spawn(move || serve(listener, s))?;
        let attach = thread::Builder::new().name("usbip-attach".into()).spawn(attach)?;
        Ok(Self { shared, attach: Some(attach), _rumble: rumble })
    }
}

/// The previous mode's server may still be releasing the port.
fn bind_with_retry() -> std::io::Result<TcpListener> {
    for _ in 0..10 {
        if let Ok(l) = TcpListener::bind((HOST, PORT)) {
            return Ok(l);
        }
        thread::sleep(Duration::from_millis(100));
    }
    TcpListener::bind((HOST, PORT))
}

/// Runs `usbip attach`; `--terse` makes it print just the port number.
fn attach() -> Option<u32> {
    let out = Command::new(USBIP_EXE)
        .args(["-t", &PORT.to_string(), "attach", "--terse", "-r", HOST, "-b", BUS_ID])
        .creation_flags(CREATE_NO_WINDOW)
        .stdin(Stdio::null())
        .output();
    match out {
        Ok(o) if o.status.success() => {
            let port = String::from_utf8_lossy(&o.stdout).trim().parse().ok();
            log::info!("usbip attached to port {port:?}");
            port
        }
        Ok(o) => {
            let text = |b: &[u8]| String::from_utf8_lossy(b).trim().to_string();
            log::warn!("usbip attach failed ({}): {} {}", o.status, text(&o.stdout), text(&o.stderr));
            None
        }
        Err(e) => {
            log::warn!("running usbip.exe failed: {e}");
            None
        }
    }
}

impl Drop for NativePad {
    fn drop(&mut self) {
        self.shared.running.store(false, Ordering::Relaxed);
        if let Some(c) = self.shared.client.lock().unwrap().take() {
            let _ = c.shutdown(Shutdown::Both);
        }
        match self.attach.take().and_then(|t| t.join().ok()).flatten() {
            Some(port) => detach_port(port),
            None => detach_ours(),
        }
    }
}

impl VirtualPad for NativePad {
    fn update(&mut self, i: &PadInput, _positional: bool) -> Result<()> {
        self.shared.set_input(i);
        Ok(())
    }
}

// ---------------------------------------------------------------- device

/// Input report 0x05: the id byte, then the common report body.
fn input_report(i: &PadInput, counter: u32, timestamp_us: u32) -> [u8; REPORT_LEN] {
    let mut r = [0u8; REPORT_LEN];
    r[0] = p::REPORT_COMMON;
    let body = &mut r[1..];
    let put = |b: &mut [u8], at: usize, v: &[u8]| b[at..at + v.len()].copy_from_slice(v);
    put(body, 0x00, &counter.to_le_bytes());
    put(body, 0x04, &(i.buttons & sw::PRO).to_le_bytes());
    put(body, 0x0a, &pack_stick(i.left));
    put(body, 0x0d, &pack_stick(i.right));
    put(body, 0x1f, &4000u16.to_le_bytes()); // battery, mV
    put(body, 0x2a, &timestamp_us.to_le_bytes());
    for (k, v) in i.accel.iter().chain(&i.gyro).enumerate() {
        put(body, 0x30 + 2 * k, &v.to_le_bytes());
    }
    r
}

/// −1..1 per axis → two 12-bit values packed into 3 bytes.
fn pack_stick((x, y): (f32, f32)) -> [u8; 3] {
    let raw = |v: f32| ((v.clamp(-1.0, 1.0) + 1.0) * 2047.5).round() as u16;
    p::pack_xy(raw(x), raw(y))
}

/// What a flash read of `addr` returns. Calibration matches `pack_stick`'s full range.
fn flash(addr: u32) -> [u8; 0x40] {
    let mut block = [0u8; 0x40];
    match addr {
        p::CONTROLLER_INFO_ADDR => {
            block[2..2 + SERIAL.len()].copy_from_slice(SERIAL.as_bytes());
            block[0x14..0x16].copy_from_slice(&p::PRO_CONTROLLER2_PID.to_le_bytes());
        }
        a if let Some(cal) = p::FACTORY_STICK_CAL.into_iter().find(|c| c - c % p::FLASH_BLOCK == a) => {
            block.fill(0xff);
            let at = (cal % p::FLASH_BLOCK) as usize;
            let data = [p::pack_xy(2048, 2048), p::pack_xy(2047, 2047), p::pack_xy(2048, 2048)].concat();
            block[at..at + data.len()].copy_from_slice(&data);
        }
        // No user recalibration: erased.
        a if p::USER_STICK_CAL.iter().any(|list| list.contains(&a)) => block.fill(0xff),
        _ => {} // biases and everything else: zero
    }
    block
}

/// Reply to a vendor bulk command: the header echoed back as a success, plus flash data.
pub(crate) fn bulk_reply(cmd: &[u8]) -> Vec<u8> {
    let mut reply = vec![0u8; 8];
    for (i, b) in reply.iter_mut().enumerate().take(4) {
        *b = cmd.get(i).copied().unwrap_or(0);
    }
    reply[1] = 0x01; // controller → host
    reply[5] = 0xf8;
    if cmd.first() == Some(&0x02) && cmd.len() >= 16 {
        let addr = u32::from_le_bytes(cmd[12..16].try_into().unwrap());
        let block = addr - addr % p::FLASH_BLOCK;
        reply.extend_from_slice(&[0x40, 0, 0, 0]);
        reply.extend_from_slice(&block.to_le_bytes());
        reply.extend_from_slice(&flash(block));
    }
    reply
}

fn device_descriptor() -> Vec<u8> {
    let mut d = vec![18, 0x01, 0x00, 0x02, 0, 0, 0, 64];
    for v in [p::NINTENDO_VENDOR_ID, p::PRO_CONTROLLER2_PID, BCD_DEVICE] {
        d.extend_from_slice(&v.to_le_bytes());
    }
    d.extend_from_slice(&[1, 2, 3, 1]); // string indices, one configuration
    d
}

fn config_descriptor() -> Vec<u8> {
    let interface = |n: u8, class: u8| [9, 0x04, n, 0, 2, class, 0, 0, 0];
    let endpoint = |addr: u8, kind: u8, size: u16, interval: u8| {
        let s = size.to_le_bytes();
        [7, 0x05, addr, kind, s[0], s[1], interval]
    };
    let (interrupt, bulk) = (0x03, 0x02);
    let rd = (REPORT_DESCRIPTOR.len() as u16).to_le_bytes();
    let parts: [&[u8]; 7] = [
        &interface(0, 0x03),
        &[9, 0x21, 0x11, 0x01, 0, 1, 0x22, rd[0], rd[1]], // HID 1.11
        &endpoint(0x81, interrupt, 64, 8),
        &endpoint(0x01, interrupt, 64, 8),
        &interface(1, 0xff),
        &endpoint(0x82, bulk, 512, 0),
        &endpoint(0x02, bulk, 512, 0),
    ];
    let body = parts.concat();
    let total = ((9 + body.len()) as u16).to_le_bytes();
    // Two interfaces, bus-powered, 500 mA.
    [&[9, 0x02, total[0], total[1], 2, 1, 0, 0x80, 250][..], &body].concat()
}

fn string_descriptor(s: &str) -> Vec<u8> {
    let utf16: Vec<u8> = s.encode_utf16().flat_map(u16::to_le_bytes).collect();
    [&[(2 + utf16.len()) as u8, 0x03][..], &utf16].concat()
}

fn utf16z(s: &str) -> Vec<u8> {
    s.encode_utf16().chain([0]).flat_map(u16::to_le_bytes).collect()
}

/// Microsoft OS 1.0 descriptors, so Windows binds WinUSB to interface 1 by itself.
const MS_VENDOR_CODE: u8 = 0xcd;

fn ms_os_string() -> Vec<u8> {
    let mut d = string_descriptor("MSFT100");
    d.extend_from_slice(&[MS_VENDOR_CODE, 0]);
    d[0] = d.len() as u8;
    d
}

fn ms_compat_id() -> Vec<u8> {
    let mut d = Vec::with_capacity(40);
    d.extend_from_slice(&40u32.to_le_bytes());
    d.extend_from_slice(&0x0100u16.to_le_bytes());
    d.extend_from_slice(&4u16.to_le_bytes()); // compatible ID descriptor
    d.push(1); // one function section
    d.extend_from_slice(&[0; 7]);
    d.extend_from_slice(&[1, 1]); // interface 1
    d.extend_from_slice(b"WINUSB\0\0");
    d.extend_from_slice(&[0; 8 + 6]);
    d
}

fn ms_extended_properties() -> Vec<u8> {
    let name = utf16z("DeviceInterfaceGUID");
    let value = utf16z(WINUSB_GUID);
    let mut prop = Vec::new();
    prop.extend_from_slice(&((14 + name.len() + value.len()) as u32).to_le_bytes());
    prop.extend_from_slice(&1u32.to_le_bytes()); // REG_SZ
    prop.extend_from_slice(&(name.len() as u16).to_le_bytes());
    prop.extend_from_slice(&name);
    prop.extend_from_slice(&(value.len() as u32).to_le_bytes());
    prop.extend_from_slice(&value);
    let mut d = Vec::new();
    d.extend_from_slice(&((10 + prop.len()) as u32).to_le_bytes());
    d.extend_from_slice(&0x0100u16.to_le_bytes());
    d.extend_from_slice(&5u16.to_le_bytes()); // extended properties descriptor
    d.extend_from_slice(&1u16.to_le_bytes()); // one property
    d.extend_from_slice(&prop);
    d
}

/// Answers a control transfer on endpoint 0.
fn control(setup: &[u8; 8]) -> Vec<u8> {
    let [kind, request, value_lo, value_hi, index, _, len_lo, len_hi] = *setup;
    let mut reply = match (kind, request) {
        (0x80 | 0x81, 0x06) => match (value_hi, value_lo) {
            (0x01, _) => device_descriptor(),
            (0x02, _) => config_descriptor(),
            (0x03, 0) => vec![4, 0x03, 0x09, 0x04], // US English
            (0x03, 1) => string_descriptor("Nintendo Co., Ltd."),
            (0x03, 2) => string_descriptor("Switch 2 Pro Controller (nx2-virtual-pad)"),
            (0x03, 3) => string_descriptor(SERIAL),
            (0x03, 0xee) => ms_os_string(),
            (0x22, _) => REPORT_DESCRIPTOR.to_vec(),
            _ => vec![],
        },
        (k, MS_VENDOR_CODE) if k & 0x60 == 0x40 && index == 4 => ms_compat_id(),
        (k, MS_VENDOR_CODE) if k & 0x60 == 0x40 && index == 5 => ms_extended_properties(),
        (0x80..=0x82, 0x00) => vec![0, 0], // GET_STATUS
        _ => vec![],                       // SET_* requests carry no reply data
    };
    reply.truncate(u16::from_le_bytes([len_lo, len_hi]) as usize);
    reply
}

// ---------------------------------------------------------------- server

fn serve(listener: TcpListener, s: Arc<Shared>) {
    while s.running.load(Ordering::Relaxed) {
        match listener.accept() {
            Ok((sock, _)) => {
                let _ = sock.set_nonblocking(false);
                let _ = sock.set_nodelay(true);
                *s.client.lock().unwrap() = sock.try_clone().ok();
                log::info!("USB/IP client connected");
                if let Err(e) = Connection::new(&s).run(sock) {
                    log::info!("USB/IP connection ended: {e:#}");
                }
                s.client.lock().unwrap().take();
            }
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => thread::sleep(Duration::from_millis(50)),
            Err(e) => {
                log::warn!("USB/IP accept failed: {e}");
                thread::sleep(Duration::from_millis(500));
            }
        }
    }
}

struct Connection<'a> {
    s: &'a Shared,
    pending_bulk: VecDeque<Vec<u8>>,
    started: Instant,
    /// Update count of the input last reported.
    reported: u64,
    counter: u32,
    /// An unreadable output report was logged; don't log one per packet.
    warned_rumble: bool,
}

fn be32(b: &[u8], at: usize) -> u32 {
    u32::from_be_bytes(b[at..at + 4].try_into().unwrap())
}

impl<'a> Connection<'a> {
    fn new(s: &'a Shared) -> Self {
        Self {
            s,
            pending_bulk: VecDeque::new(),
            started: Instant::now(),
            reported: 0,
            counter: 0,
            warned_rumble: false,
        }
    }

    /// Device list / import requests, then URB traffic once imported.
    fn run(&mut self, mut sock: TcpStream) -> Result<()> {
        loop {
            let mut head = [0u8; 8];
            sock.read_exact(&mut head)?;
            let (version, op) = (u16::from_be_bytes([head[0], head[1]]), u16::from_be_bytes([head[2], head[3]]));
            if version != USBIP_VERSION {
                bail!("unsupported USB/IP version {version:#x}");
            }
            match op {
                OP_REQ_DEVLIST => {
                    let mut out = op_header(OP_REP_DEVLIST);
                    out.extend_from_slice(&1u32.to_be_bytes());
                    out.extend_from_slice(&exported_device());
                    out.extend_from_slice(&[0x03, 0, 0, 0, 0xff, 0, 0, 0]); // interface classes
                    sock.write_all(&out)?;
                }
                OP_REQ_IMPORT => {
                    let mut busid = [0u8; 32];
                    sock.read_exact(&mut busid)?;
                    let mut out = op_header(OP_REP_IMPORT);
                    out.extend_from_slice(&exported_device());
                    sock.write_all(&out)?;
                    return self.urbs(sock);
                }
                other => bail!("unknown USB/IP operation {other:#x}"),
            }
        }
    }

    fn urbs(&mut self, mut sock: TcpStream) -> Result<()> {
        while self.s.running.load(Ordering::Relaxed) {
            let mut h = [0u8; 48];
            sock.read_exact(&mut h)?;
            let (command, seqnum, devid, direction, ep) =
                (be32(&h, 0), be32(&h, 4), be32(&h, 8), be32(&h, 12), be32(&h, 16));
            let mut reply = Vec::with_capacity(48 + REPORT_LEN);
            match command {
                USBIP_CMD_SUBMIT => {
                    let length = be32(&h, 24) as usize;
                    let iso_packets = be32(&h, 32) as usize;
                    let setup: [u8; 8] = h[40..48].try_into().unwrap();
                    let mut out = vec![0u8; if direction == DIR_IN { 0 } else { length }];
                    sock.read_exact(&mut out)?;
                    sock.read_exact(&mut vec![0u8; iso_packets * 16])?;

                    let (status, data) = self.transfer(direction, ep, &setup, &out);
                    let actual = if direction == DIR_IN { data.len() } else { out.len() };
                    for v in [USBIP_RET_SUBMIT, seqnum, devid, direction, ep, status as u32, actual as u32, 0, 0, 0] {
                        reply.extend_from_slice(&v.to_be_bytes());
                    }
                    reply.extend_from_slice(&[0; 8]);
                    if direction == DIR_IN {
                        reply.extend_from_slice(&data);
                    }
                }
                USBIP_CMD_UNLINK => {
                    // Transfers complete before we read the next command; nothing to cancel.
                    for v in [USBIP_RET_UNLINK, seqnum, devid, direction, ep, 0] {
                        reply.extend_from_slice(&v.to_be_bytes());
                    }
                    reply.extend_from_slice(&[0; 24]);
                }
                other => bail!("unknown USB/IP command {other:#x}"),
            }
            sock.write_all(&reply)?;
        }
        Ok(())
    }

    /// (status, IN data) for one transfer.
    fn transfer(&mut self, direction: u32, ep: u32, setup: &[u8; 8], out: &[u8]) -> (i32, Vec<u8>) {
        match (ep, direction == DIR_IN) {
            (0, _) => (0, control(setup)),
            (1, true) => (0, self.next_report().to_vec()),
            (1, false) => {
                self.rumble(out);
                (0, vec![])
            }
            (2, true) => (0, self.pending_bulk.pop_front().unwrap_or_default()),
            (2, false) => {
                if !out.is_empty() {
                    self.pending_bulk.push_back(bulk_reply(out));
                }
                (0, vec![])
            }
            _ => (-32, vec![]), // EPIPE
        }
    }

    /// Forwards the rumble in an output report from the game.
    fn rumble(&mut self, report: &[u8]) {
        match p::parse_rumble_report(report) {
            Some(r) => {
                if let Some(out) = self.s.rumble.upgrade() {
                    out.set(r);
                }
            }
            None if !self.warned_rumble => {
                self.warned_rumble = true;
                log::warn!(
                    "Ignoring output reports in an unknown format, starting {:02x?}",
                    &report[..report.len().min(8)]
                );
            }
            None => {}
        }
    }

    /// Answers the host's poll as soon as new input arrives, rather than on a fixed tick.
    fn next_report(&mut self) -> [u8; REPORT_LEN] {
        let input = self.s.input.lock().unwrap();
        let (input, _) = self.s.updated.wait_timeout_while(input, IN_INTERVAL, |i| i.1 == self.reported).unwrap();
        let (input, updates) = *input;
        self.reported = updates;
        self.counter = self.counter.wrapping_add(1);
        input_report(&input, self.counter, self.started.elapsed().as_micros() as u32)
    }
}

fn op_header(op: u16) -> Vec<u8> {
    [&USBIP_VERSION.to_be_bytes()[..], &op.to_be_bytes(), &[0; 4]].concat()
}

/// The 312-byte `usbip_usb_device` record.
fn exported_device() -> Vec<u8> {
    let padded = |s: &str, n: usize| {
        let mut v = s.as_bytes().to_vec();
        v.resize(n, 0);
        v
    };
    let mut d = padded(&format!("/sys/devices/virtual/usbip/{BUS_ID}"), 256);
    d.extend(padded(BUS_ID, 32));
    d.extend_from_slice(&1u32.to_be_bytes()); // bus
    d.extend_from_slice(&1u32.to_be_bytes()); // device
    d.extend_from_slice(&3u32.to_be_bytes()); // high speed, needed for 512-byte bulk packets
    for v in [p::NINTENDO_VENDOR_ID, p::PRO_CONTROLLER2_PID, BCD_DEVICE] {
        d.extend_from_slice(&v.to_be_bytes());
    }
    d.extend_from_slice(&[0, 0, 0, 1, 1, 2]); // class/subclass/protocol, config, configs, interfaces
    d
}

// ---------------------------------------------------------------- attach / detach

fn detach_port(port: u32) {
    let _ = Command::new(USBIP_EXE).args(["detach", "-p", &port.to_string()]).creation_flags(CREATE_NO_WINDOW).output();
}

/// Crash recovery: detaches anything still imported from our loopback server.
fn detach_ours() {
    if !usbip_installed() {
        return;
    }
    if let Ok(out) = Command::new(USBIP_EXE).arg("port").creation_flags(CREATE_NO_WINDOW).output() {
        our_ports(&String::from_utf8_lossy(&out.stdout)).into_iter().for_each(detach_port);
    }
}

/// `usbip port` lists each import as `Port NN: ...` followed by an indented
/// `-> usbip://host:port/busid` line.
fn our_ports(listing: &str) -> Vec<u32> {
    let ours = format!("-> usbip://{HOST}:{PORT}/{BUS_ID}");
    let mut port: Option<u32> = None;
    let mut found = vec![];
    for line in listing.lines() {
        if let Some(rest) = line.strip_prefix("Port ") {
            port = rest.split(':').next().and_then(|n| n.trim().parse().ok());
        } else if line.trim() == ours {
            found.extend(port);
        }
    }
    found
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finds_our_imported_port() {
        let listing = "Imported USB devices\n====================\n\
            Port 01: device in use at High Speed(480Mbps)\n         unknown vendor : unknown product (057e:2069)\n\
            \x20          -> usbip://192.168.1.9:3240/1-1\n\
            Port 03: device in use at High Speed(480Mbps)\n         unknown vendor : unknown product (057e:2069)\n\
            \x20          -> usbip://127.0.0.1:3240/1-1\n           -> remote bus/dev: 001/001\n";
        assert_eq!(our_ports(listing), [3]);
    }

    #[test]
    fn descriptor_lengths_add_up() {
        assert_eq!(exported_device().len(), 312);
        assert_eq!(device_descriptor().len(), 18);
        let cfg = config_descriptor();
        assert_eq!(u16::from_le_bytes([cfg[2], cfg[3]]) as usize, cfg.len());
        assert_eq!(ms_compat_id().len(), 40);
        let props = ms_extended_properties();
        assert_eq!(u32::from_le_bytes(props[..4].try_into().unwrap()) as usize, props.len());
        assert_eq!(ms_os_string().len(), 18);
    }

    #[test]
    fn report_round_trips_through_the_parser() {
        let input = PadInput {
            buttons: sw::A | sw::ZL | sw::SL_L,
            left: (1.0, -1.0),
            right: (0.0, 0.0),
            accel: [1, -2, 3],
            gyro: [-4, 5, -6],
        };
        let r = input_report(&input, 7, 1234);
        let parsed = p::InputReport::parse_usb(&r).unwrap();
        assert_eq!(parsed.buttons, sw::A | sw::ZL, "SL isn't on a Pro Controller");
        assert_eq!((parsed.left_raw, parsed.right_raw), ((4095, 0), (2048, 2048)));
        assert_eq!((parsed.accel, parsed.gyro), ([1, -2, 3], [-4, 5, -6]));
        assert_eq!(parsed.battery_volts, 4.0);
    }

    #[test]
    fn flash_reads_serve_blocks() {
        let (c, s, d) = p::usb_read_request(0x130a8);
        let reply = bulk_reply(&p::command(p::Transport::Usb, c, s, &d));
        assert_eq!((reply[0], reply[1], reply.len()), (0x02, 0x01, 16 + 0x40));
        let cal = p::StickCalibration::parse(p::usb_read_data(&reply, 0x130a8).unwrap());
        assert_eq!(cal.apply((2048, 2048), 0.0), (0.0, 0.0));
        assert_eq!(bulk_reply(&p::command(p::Transport::Usb, 0x03, 0x0d, &[1])).len(), 8);
    }

    /// Drives the server the way usbip-win2 does: device list, import, then URBs.
    #[test]
    fn loopback_session() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        listener.set_nonblocking(true).unwrap();
        let rumble = Arc::new(tokio::sync::watch::Sender::new(p::Rumble::default()));
        let pad_rumble = Arc::new(RumbleOut::new(rumble.clone()));
        let shared = Shared::new(Arc::downgrade(&pad_rumble));
        let s = shared.clone();
        thread::spawn(move || serve(listener, s));

        let mut c = TcpStream::connect(addr).unwrap();
        c.write_all(&op_header(OP_REQ_DEVLIST)).unwrap();
        let mut list = vec![0u8; 12 + 312 + 8];
        c.read_exact(&mut list).unwrap();
        assert_eq!(u16::from_be_bytes([list[2], list[3]]), OP_REP_DEVLIST);
        assert_eq!(&list[12 + 300..12 + 304], &[0x05, 0x7e, 0x20, 0x69]);

        let mut import = op_header(OP_REQ_IMPORT);
        let mut busid = BUS_ID.as_bytes().to_vec();
        busid.resize(32, 0);
        import.extend(busid);
        c.write_all(&import).unwrap();
        let mut rep = vec![0u8; 8 + 312];
        c.read_exact(&mut rep).unwrap();
        assert_eq!(u16::from_be_bytes([rep[2], rep[3]]), OP_REP_IMPORT);

        let mut seq = 0;
        let mut urb = |c: &mut TcpStream, dir: u32, ep: u32, setup: [u8; 8], len: u32, out: &[u8]| {
            seq += 1;
            let mut h = vec![];
            for v in [USBIP_CMD_SUBMIT, seq, 0x10002, dir, ep, 0, len, 0, 0, 0] {
                h.extend_from_slice(&v.to_be_bytes());
            }
            h.extend_from_slice(&setup);
            h.extend_from_slice(out);
            c.write_all(&h).unwrap();
            let mut ret = [0u8; 48];
            c.read_exact(&mut ret).unwrap();
            assert_eq!((be32(&ret, 0), be32(&ret, 4)), (USBIP_RET_SUBMIT, seq));
            let mut data = vec![0u8; if dir == DIR_IN { be32(&ret, 24) as usize } else { 0 }];
            c.read_exact(&mut data).unwrap();
            data
        };

        let dev = urb(&mut c, 1, 0, [0x80, 0x06, 0x00, 0x01, 0, 0, 18, 0], 18, &[]);
        assert_eq!(&dev[8..12], &[0x7e, 0x05, 0x69, 0x20]);
        let cfg = urb(&mut c, 1, 0, [0x80, 0x06, 0x00, 0x02, 0, 0, 0xff, 0], 255, &[]);
        assert_eq!(cfg.len(), config_descriptor().len());
        let report = urb(&mut c, 1, 1, [0; 8], 64, &[]);
        assert_eq!((report.len(), report[0]), (64, 0x05));
        shared.set_input(&PadInput { buttons: sw::A, ..Default::default() });
        let report = urb(&mut c, 1, 1, [0; 8], 64, &[]);
        assert_eq!(p::InputReport::parse_usb(&report).unwrap().buttons, sw::A);

        let (cmd, sub, data) = p::usb_read_request(0x13000);
        let request = p::command(p::Transport::Usb, cmd, sub, &data);
        urb(&mut c, 0, 2, [0; 8], request.len() as u32, &request);
        let reply = urb(&mut c, 1, 2, [0; 8], 512, &[]);
        assert_eq!(&reply[16 + 2..16 + 2 + SERIAL.len()], SERIAL.as_bytes());

        // A game's rumble, as SDL sends it on the interrupt OUT endpoint.
        let r = p::Rumble { low: 0x4000, high: 0x2000 };
        let report = p::rumble_report(p::Transport::Usb, p::PRO_CONTROLLER2_PID, r, 0);
        urb(&mut c, 0, 1, [0; 8], report.len() as u32, &report);
        assert_eq!(*rumble.borrow(), r);
        drop(pad_rumble);
        assert!(rumble.borrow().is_off(), "unplugging stops rumble");
        urb(&mut c, 0, 1, [0; 8], report.len() as u32, &report);
        assert!(rumble.borrow().is_off(), "and a late report can't restart it");

        shared.running.store(false, Ordering::Relaxed);
    }
}
