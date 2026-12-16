//! State shared between the controller workers and the GPUI window.

use crate::output::OutputMode;
use crate::pipeline::Slot;
use futures::channel::mpsc::{UnboundedReceiver, UnboundedSender, unbounded};
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
use std::sync::{Arc, Condvar, Mutex};

#[derive(Clone, Debug, Default, PartialEq)]
pub enum Status {
    #[default]
    Starting,
    Scanning,
    Connecting(String),
    Connected(String),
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

/// User choices, changed from the UI and read by the workers.
pub struct Settings {
    /// Xbox only: true = positional (Switch B → Xbox A), false = match printed labels.
    positional: AtomicBool,
    mode: AtomicU8,
    /// Hide the physical wired controller with HidHide while a virtual pad is active.
    hide_real: AtomicBool,
}

impl Settings {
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
    /// Signals the UI after every state change.
    changed: UnboundedSender<()>,
}

impl Shared {
    /// The receiver yields once per state change; the UI redraws on it.
    pub fn new() -> (Self, UnboundedReceiver<()>) {
        let (changed, changes) = unbounded();
        let shared = Self {
            inner: Arc::default(),
            owner: Arc::default(),
            settings: Arc::new(Settings {
                positional: AtomicBool::new(true),
                mode: AtomicU8::new(OutputMode::Xbox.to_u8()),
                hide_real: AtomicBool::new(true),
            }),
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
        let (s, _changes) = Shared::new();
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
}
