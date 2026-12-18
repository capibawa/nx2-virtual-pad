//! Virtual controller outputs: Xbox One / DualShock 4 / DualSense via WinUHid,
//! and a native Switch 2 Pro Controller via USB/IP.

pub(crate) mod usbip;
mod winuhid;

use crate::protocol::Rumble;
use anyhow::Result;
use std::sync::Arc;
use tokio::sync::watch;

pub use usbip::usbip_installed;
pub use winuhid::driver_version as winuhid_version;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OutputMode {
    Native,
    Xbox,
    DualShock4,
    DualSense,
}

impl OutputMode {
    pub const ALL: [OutputMode; 4] = [Self::Native, Self::Xbox, Self::DualShock4, Self::DualSense];

    pub fn label(self) -> &'static str {
        match self {
            Self::Native => "Native",
            Self::Xbox => "Xbox",
            Self::DualShock4 => "DualShock 4",
            Self::DualSense => "DualSense",
        }
    }

    pub fn device_name(self) -> &'static str {
        match self {
            Self::Native => "Switch 2 Pro (USB/IP)",
            Self::Xbox => "Xbox One (WinUHid)",
            Self::DualShock4 => "DualShock 4 (WinUHid)",
            Self::DualSense => "DualSense (WinUHid)",
        }
    }

    /// Stable name for the settings file.
    pub fn key(self) -> &'static str {
        match self {
            Self::Native => "native",
            Self::Xbox => "xbox",
            Self::DualShock4 => "dualshock4",
            Self::DualSense => "dualsense",
        }
    }

    pub fn from_key(key: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|m| m.key() == key)
    }

    pub fn to_u8(self) -> u8 {
        Self::ALL.iter().position(|m| *m == self).unwrap() as u8
    }

    pub fn from_u8(v: u8) -> Self {
        Self::ALL.get(v as usize).copied().unwrap_or(Self::Xbox)
    }
}

/// One frame of controller state handed to a virtual device.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct PadInput {
    /// Switch button bits (see `protocol::buttons`).
    pub buttons: u32,
    /// Calibrated sticks, -1..1, up-positive.
    pub left: (f32, f32),
    pub right: (f32, f32),
    /// Motion in report 0x05 units: ±8 g and ±2000 °/s full scale.
    pub accel: [i16; 3],
    pub gyro: [i16; 3],
}

pub trait VirtualPad: Send {
    /// `positional` is Xbox only: true maps Switch B to Xbox A, false matches the labels.
    fn update(&mut self, input: &PadInput, positional: bool) -> Result<()>;
}

/// Where a virtual pad publishes the rumble games ask it for. Dropped with its pad, after the
/// pad's callbacks have stopped, it turns rumble off so it can't outlive the pad.
pub struct RumbleOut(Arc<watch::Sender<Rumble>>);

impl RumbleOut {
    pub fn new(to: Arc<watch::Sender<Rumble>>) -> Self {
        Self(to)
    }

    fn set(&self, r: Rumble) {
        self.0.send_replace(r);
    }
}

impl Drop for RumbleOut {
    fn drop(&mut self) {
        self.set(Rumble::default());
    }
}

pub fn create(mode: OutputMode, rumble: RumbleOut) -> Result<Box<dyn VirtualPad>> {
    Ok(match mode {
        OutputMode::Native => Box::new(usbip::NativePad::plug_in(rumble)?),
        OutputMode::Xbox => Box::new(winuhid::XboxPad::plug_in(rumble)?),
        OutputMode::DualShock4 => Box::new(winuhid::PsPad::dualshock4(rumble)?),
        OutputMode::DualSense => Box::new(winuhid::PsPad::dualsense(rumble)?),
    })
}
