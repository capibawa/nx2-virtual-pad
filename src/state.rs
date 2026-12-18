//! State shared between the controller workers and the GPUI window.

use crate::output::OutputMode;
use crate::pipeline::Slot;
use crate::protocol::Rumble;
use crate::storage;
use anyhow::{Result, anyhow, bail};
use futures::channel::mpsc::{UnboundedReceiver, UnboundedSender, unbounded};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use tokio::sync::watch;

#[derive(Clone, Debug, Default, PartialEq)]
pub enum Status {
    #[default]
    Starting,
    Scanning,
    Connecting(String),
    Connected,
    Error(String),
}

/// A controller feeding the virtual pad.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Connected {
    pub slot: Slot,
    pub wired: bool,
    pub battery_volts: f32,
}

const INFO_NOTICE_TIME: std::time::Duration = std::time::Duration::from_secs(5);

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Tone {
    Info,
    Warning,
}

/// A message the window shows until it is dismissed or replaced.
#[derive(Clone, Debug, PartialEq)]
pub struct Notice {
    pub tone: Tone,
    pub text: String,
}

#[derive(Default)]
pub struct Inner {
    pub status: Status,
    pub controllers: Vec<Connected>,
    pub notice: Option<Notice>,
    /// Mode of the virtual device currently plugged in, if any.
    pub active_pad: Option<OutputMode>,
    /// WinUHid driver interface version; `None` if not installed.
    pub winuhid_version: Option<u32>,
    pub usbip_installed: bool,
    pub hidhide_installed: bool,
    /// Display copy of `hidhide`'s state: the wired controller is hidden.
    pub real_hidden: bool,
}

impl Inner {
    /// Whether the driver `mode` needs was found at the last check.
    pub fn driver_installed(&self, mode: OutputMode) -> bool {
        match mode {
            OutputMode::Native => self.usbip_installed,
            _ => self.winuhid_version.is_some(),
        }
    }
}

/// User choices, changed from the UI and read by the workers.
pub struct Settings {
    /// Xbox only: true = positional (Switch B → Xbox A), false = match printed labels.
    positional: AtomicBool,
    mode: AtomicU8,
    /// Hide the physical wired controller with HidHide while a virtual pad is active.
    hide_real: AtomicBool,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            positional: AtomicBool::new(true),
            mode: AtomicU8::new(OutputMode::Xbox.to_u8()),
            hide_real: AtomicBool::new(true),
        }
    }
}

impl Settings {
    /// Reads `key=value` lines as `to_text` writes them; missing keys keep their defaults.
    pub fn parse(text: &str) -> Result<Self> {
        let s = Self::default();
        for line in text.lines().map(str::trim).filter(|l| !l.is_empty()) {
            let (key, value) = line.split_once('=').ok_or_else(|| anyhow!("expected key=value, got {line:?}"))?;
            let (key, value) = (key.trim(), value.trim());
            let flag = || match value {
                "true" => Ok(true),
                "false" => Ok(false),
                _ => Err(anyhow!("{key}: expected true or false, got {value:?}")),
            };
            match key {
                "mode" => s.set_mode(OutputMode::from_key(value).ok_or_else(|| anyhow!("unknown mode {value:?}"))?),
                "positional" => s.positional.store(flag()?, Ordering::Relaxed),
                "hide_real" => s.hide_real.store(flag()?, Ordering::Relaxed),
                _ => bail!("unknown setting {key:?}"),
            }
        }
        Ok(s)
    }

    pub fn to_text(&self) -> String {
        format!("mode={}\npositional={}\nhide_real={}\n", self.mode().key(), self.positional(), self.hide_real())
    }

    pub fn positional(&self) -> bool {
        self.positional.load(Ordering::Relaxed)
    }
    pub fn toggle_positional(&self) {
        self.positional.fetch_xor(true, Ordering::Relaxed);
    }
    pub fn mode(&self) -> OutputMode {
        OutputMode::from_u8(self.mode.load(Ordering::Relaxed))
    }
    pub fn set_mode(&self, m: OutputMode) {
        self.mode.store(m.to_u8(), Ordering::Relaxed);
    }
    pub fn hide_real(&self) -> bool {
        self.hide_real.load(Ordering::Relaxed)
    }
    pub fn toggle_hide_real(&self) {
        self.hide_real.fetch_xor(true, Ordering::Relaxed);
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Source {
    Ble,
    Usb,
}

/// Which worker owns the controller session (status, input and virtual pad).
#[derive(Default)]
struct Ownership {
    holder: Option<Source>,
    /// A wired controller is waiting; BLE must hand over and stay away.
    usb_waiting: bool,
}

impl Ownership {
    /// Nobody holds the session and no cable is waiting for it.
    fn free(&self) -> bool {
        self.holder.is_none() && !self.usb_waiting
    }
}

#[derive(Clone)]
pub struct Shared {
    inner: Arc<Mutex<Inner>>,
    owner: Arc<(Mutex<Ownership>, Condvar)>,
    pub settings: Arc<Settings>,
    /// Rumble the virtual pad was asked for; set by `output::RumbleOut`, read by the controller
    /// session. Outside `inner` so it doesn't redraw the window.
    pub rumble: Arc<watch::Sender<Rumble>>,
    /// Where setting changes are saved; `None` if the file couldn't be read, so it isn't overwritten.
    settings_file: Option<Arc<PathBuf>>,
    /// Signals the UI after every state change.
    changed: UnboundedSender<()>,
}

impl Shared {
    /// The receiver yields once per state change; the UI redraws on it.
    pub fn new(settings: Settings, settings_file: Option<PathBuf>) -> (Self, UnboundedReceiver<()>) {
        let (changed, changes) = unbounded();
        let shared = Self {
            inner: Arc::default(),
            owner: Arc::default(),
            settings: Arc::new(settings),
            rumble: Arc::new(watch::Sender::new(Rumble::default())),
            settings_file: settings_file.map(Arc::new),
            changed,
        };
        (shared, changes)
    }

    /// Mutating access.
    pub fn with<R>(&self, f: impl FnOnce(&mut Inner) -> R) -> R {
        let r = f(&mut self.inner.lock().unwrap());
        self.changed.unbounded_send(()).ok(); // fails only once the UI is gone
        r
    }

    /// Read-only access; doesn't count as a change.
    pub fn read<R>(&self, f: impl FnOnce(&Inner) -> R) -> R {
        f(&self.inner.lock().unwrap())
    }

    pub fn set_status(&self, s: Status) {
        self.with(|i| i.status = s);
    }

    /// For things the user should know that the rest of the window doesn't show.
    /// Warnings stay until dismissed; info clears itself after a few seconds.
    pub fn notice(&self, tone: Tone, text: impl Into<String>) {
        let notice = Notice { tone, text: text.into() };
        match tone {
            Tone::Info => log::info!("{}", notice.text),
            Tone::Warning => log::warn!("{}", notice.text),
        }
        self.with(|i| i.notice = Some(notice.clone()));
        if tone == Tone::Info {
            let shared = self.clone();
            std::thread::spawn(move || {
                std::thread::sleep(INFO_NOTICE_TIME);
                shared.with(|i| {
                    if i.notice.as_ref() == Some(&notice) {
                        i.notice = None;
                    }
                });
            });
        }
    }

    /// Applies a change from the UI and saves the settings.
    pub fn change_settings(&self, f: impl FnOnce(&Settings)) {
        f(&self.settings);
        if let Some(path) = &self.settings_file
            && let Err(e) = storage::write_settings(path, &self.settings.to_text())
        {
            self.notice(Tone::Warning, format!("Couldn't save settings: {e:#}"));
        }
    }

    /// BLE may only start a session if nobody holds one and no cable is waiting.
    pub fn try_claim_ble(&self) -> Option<Claim> {
        let mut o = self.owner.0.lock().unwrap();
        if !o.free() {
            return None;
        }
        o.holder = Some(Source::Ble);
        Some(Claim { shared: self.clone() })
    }

    /// Wired takes priority: waits for any BLE session to hand over, then claims.
    pub fn claim_usb(&self) -> Claim {
        let (lock, cv) = &*self.owner;
        let mut o = lock.lock().unwrap();
        o.usb_waiting = true;
        while o.holder.is_some() {
            o = cv.wait(o).unwrap();
        }
        o.holder = Some(Source::Usb);
        o.usb_waiting = false;
        Claim { shared: self.clone() }
    }

    /// True while a cable-connected controller wants the session BLE holds.
    pub fn usb_waiting(&self) -> bool {
        self.owner.0.lock().unwrap().usb_waiting
    }

    /// True when BLE may scan: no session held and no cable waiting.
    pub fn ble_may_scan(&self) -> bool {
        self.owner.0.lock().unwrap().free()
    }

    /// Sets an idle status only if nobody owns the session, atomically with that check.
    pub fn set_idle_status(&self, s: Status) -> bool {
        let o = self.owner.0.lock().unwrap();
        let free = o.free();
        if free {
            self.set_status(s);
        }
        free
    }
}

/// Proof of owning the controller session. Dropping it clears session state and
/// lets the other worker in; drop the virtual pad first.
pub struct Claim {
    shared: Shared,
}

impl Drop for Claim {
    fn drop(&mut self) {
        self.shared.with(|i| {
            i.active_pad = None;
            i.controllers.clear();
        });
        let (lock, cv) = &*self.shared.owner;
        lock.lock().unwrap().holder = None;
        cv.notify_all();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::thread;
    use std::time::Duration;

    #[test]
    fn usb_preempts_and_excludes_ble() {
        let (s, _changes) = Shared::new(Settings::default(), None);
        let ble = s.try_claim_ble().expect("free at start");
        assert!(s.try_claim_ble().is_none());

        let s2 = s.clone();
        let usb = thread::spawn(move || {
            let c = s2.claim_usb();
            thread::sleep(Duration::from_millis(50));
            drop(c);
        });
        while !s.usb_waiting() {
            thread::yield_now();
        }
        // While a cable waits, BLE can neither scan nor re-claim.
        assert!(!s.ble_may_scan());
        assert!(!s.set_idle_status(Status::Scanning));
        drop(ble);
        thread::sleep(Duration::from_millis(10));
        assert!(s.try_claim_ble().is_none(), "USB holds it now");
        usb.join().unwrap();
        assert!(s.try_claim_ble().is_some());
    }

    #[test]
    fn settings_round_trip() {
        let s = Settings::default();
        s.set_mode(OutputMode::DualSense);
        s.toggle_hide_real();
        let read = Settings::parse(&s.to_text()).unwrap();
        assert_eq!((read.mode(), read.positional(), read.hide_real()), (OutputMode::DualSense, true, false));

        let partial = Settings::parse("mode = native\n").unwrap();
        assert_eq!((partial.mode(), partial.positional()), (OutputMode::Native, true));

        for bad in ["mode=gamecube", "positional=yes", "volume=3", "hide_real"] {
            assert!(Settings::parse(bad).is_err(), "{bad}");
        }
    }
}
