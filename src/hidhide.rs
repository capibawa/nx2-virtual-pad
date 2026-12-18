//! HidHide control: hides the physical controller's HID from other apps while this
//! app (allowed) keeps reading it. Uses the IOCTL contract in HidHide's
//! `Shared/HidHideIoctlContract.h` (MIT).
//!
//! Every instance we hide is recorded in a state file, so a crash can't leave the
//! controller hidden for good: the next launch releases whatever the file lists.

use anyhow::{Result, bail};
use std::path::PathBuf;
use std::sync::Mutex;
use windows::Win32::Foundation::{CloseHandle, GENERIC_READ, GENERIC_WRITE, HANDLE};
use windows::Win32::Storage::FileSystem::{
    CreateFileW, FILE_FLAGS_AND_ATTRIBUTES, FILE_SHARE_READ, FILE_SHARE_WRITE, OPEN_EXISTING, QueryDosDeviceW,
};
use windows::Win32::System::IO::DeviceIoControl;
use windows::core::{HSTRING, w};

const fn ctl(function: u32) -> u32 {
    (32769 << 16) | (1 << 14) | (function << 2) // FILE_DEVICE 0x8001, FILE_READ_DATA, METHOD_BUFFERED
}
const GET_WHITELIST: u32 = ctl(2048);
const SET_WHITELIST: u32 = ctl(2049);
const GET_BLACKLIST: u32 = ctl(2050);
const SET_BLACKLIST: u32 = ctl(2051);
const GET_ACTIVE: u32 = ctl(2052);
const SET_ACTIVE: u32 = ctl(2053);
const GET_INVERSE: u32 = ctl(2054);

/// What we changed, so it can be undone exactly.
struct Hidden {
    instance: String,
    /// We added the blocklist entry (false if the user had already hidden it).
    added: bool,
    /// HidHide was off and we switched it on.
    activated: bool,
}

/// The single record of what this process has hidden.
struct State {
    hidden: Option<Hidden>,
    /// Set at exit: no further hiding, so a worker can't re-hide after cleanup.
    shut_down: bool,
}

static STATE: Mutex<State> = Mutex::new(State { hidden: None, shut_down: false });

struct Control(HANDLE);

impl Control {
    fn open() -> Result<Self> {
        let h = unsafe {
            CreateFileW(
                w!(r"\\.\HidHide"),
                (GENERIC_READ | GENERIC_WRITE).0,
                FILE_SHARE_READ | FILE_SHARE_WRITE,
                None,
                OPEN_EXISTING,
                FILE_FLAGS_AND_ATTRIBUTES(0),
                None,
            )?
        };
        Ok(Self(h))
    }

    fn ioctl(&self, code: u32, input: &[u8], output: &mut [u8]) -> Result<usize> {
        let mut n = 0u32;
        unsafe {
            DeviceIoControl(
                self.0,
                code,
                (!input.is_empty()).then_some(input.as_ptr().cast()),
                input.len() as u32,
                (!output.is_empty()).then_some(output.as_mut_ptr().cast()),
                output.len() as u32,
                Some(&mut n),
                None,
            )?
        };
        Ok(n as usize)
    }

    fn get_list(&self, code: u32) -> Result<Vec<String>> {
        // First call reports the size needed.
        let mut needed = 0u32;
        unsafe { DeviceIoControl(self.0, code, None, 0, None, 0, Some(&mut needed), None).ok() };
        if needed == 0 {
            return Ok(vec![]);
        }
        let mut buf = vec![0u8; needed as usize];
        let n = self.ioctl(code, &[], &mut buf)?;
        let wide: Vec<u16> = buf[..n].as_chunks::<2>().0.iter().map(|&c| u16::from_le_bytes(c)).collect();
        Ok(String::from_utf16_lossy(&wide).split('\0').filter(|s| !s.is_empty()).map(String::from).collect())
    }

    fn set_list(&self, code: u32, entries: &[String]) -> Result<()> {
        let mut wide: Vec<u16> = entries.iter().flat_map(|e| e.encode_utf16().chain([0])).collect();
        wide.push(0);
        let bytes: Vec<u8> = wide.iter().flat_map(|c| c.to_le_bytes()).collect();
        self.ioctl(code, &bytes, &mut [])?;
        Ok(())
    }

    fn get_bool(&self, code: u32) -> Result<bool> {
        let mut v = [0u8];
        self.ioctl(code, &[], &mut v)?;
        Ok(v[0] != 0)
    }

    fn set_active(&self, on: bool) -> Result<()> {
        self.ioctl(SET_ACTIVE, &[on as u8], &mut [])?;
        Ok(())
    }

    /// Makes sure this exe can still open hidden devices. In inverse mode the
    /// application list means "blocked", so there we must be absent instead.
    fn allow_self(&self) -> Result<()> {
        let me = self_dos_path()?;
        let list = self.get_list(GET_WHITELIST)?;
        let listed = list.iter().any(|e| e.eq_ignore_ascii_case(&me));
        if self.get_bool(GET_INVERSE)? {
            if listed {
                let rest: Vec<_> = list.into_iter().filter(|e| !e.eq_ignore_ascii_case(&me)).collect();
                self.set_list(SET_WHITELIST, &rest)?;
            }
        } else if !listed {
            let mut list = list;
            list.push(me);
            self.set_list(SET_WHITELIST, &list)?;
        }
        Ok(())
    }
}

impl Drop for Control {
    fn drop(&mut self) {
        unsafe { CloseHandle(self.0).ok() };
    }
}

pub fn installed() -> bool {
    Control::open().is_ok()
}

/// Lets this app open hidden controllers. `hide` does this too, but a controller another tool
/// hid would otherwise stay invisible to us, so we'd never get as far as hiding it ourselves.
pub fn allow_this_app() -> Result<()> {
    Control::open()?.allow_self()
}

/// True while this process has the controller hidden.
pub fn is_hidden() -> bool {
    STATE.lock().unwrap().hidden.is_some()
}

/// Hides `instance` (releasing anything else we hid first).
pub fn hide(instance: &str) -> Result<()> {
    let mut state = STATE.lock().unwrap();
    if state.shut_down {
        bail!("shutting down");
    }
    if state.hidden.as_ref().is_some_and(|h| h.instance == instance) {
        return Ok(());
    }
    if let Some(h) = state.hidden.take() {
        release(&h)?;
    }
    let c = Control::open()?;
    c.allow_self()?;
    let mut h = Hidden { instance: instance.to_string(), added: false, activated: false };
    let r = (|| {
        let mut list = c.get_list(GET_BLACKLIST)?;
        if !list.iter().any(|e| e.eq_ignore_ascii_case(instance)) {
            list.push(instance.to_string());
            record(Some(instance));
            h.added = true;
            c.set_list(SET_BLACKLIST, &list)?;
        }
        if !c.get_bool(GET_ACTIVE)? {
            h.activated = true;
            c.set_active(true)?;
        }
        if !c.get_list(GET_BLACKLIST)?.iter().any(|e| e.eq_ignore_ascii_case(instance)) {
            bail!("HidHide did not accept the device");
        }
        Ok(())
    })();
    match r {
        Ok(()) => {
            state.hidden = Some(h);
            Ok(())
        }
        Err(e) => {
            release(&h).ok(); // undo a partial hide
            Err(e)
        }
    }
}

/// Undoes `hide`. Safe to call when nothing is hidden.
pub fn unhide() -> Result<()> {
    let mut state = STATE.lock().unwrap();
    match state.hidden.take() {
        Some(h) => release(&h),
        None => Ok(()),
    }
}

/// Unhides and refuses any later `hide`. Call once, at exit.
pub fn shutdown() {
    let mut state = STATE.lock().unwrap();
    state.shut_down = true;
    if let Some(h) = state.hidden.take() {
        release(&h).ok();
    }
}

fn release(h: &Hidden) -> Result<()> {
    let c = Control::open()?;
    let list = if h.added { c.get_list(GET_BLACKLIST)? } else { vec![] };
    let rest: Vec<_> = list.iter().filter(|e| !e.eq_ignore_ascii_case(&h.instance)).cloned().collect();
    if rest.len() != list.len() {
        c.set_list(SET_BLACKLIST, &rest)?;
    }
    if h.activated {
        c.set_active(false)?;
    }
    record(None);
    Ok(())
}

/// Releases an instance left hidden by a previous run that didn't exit cleanly.
pub fn release_leftover() -> Option<String> {
    let instance = std::fs::read_to_string(state_file()?).ok()?.trim().to_string();
    if instance.is_empty() {
        return None;
    }
    // We can't know whether that run switched HidHide on, so leave the active flag alone.
    release(&Hidden { instance: instance.clone(), added: true, activated: false }).ok()?;
    Some(instance)
}

fn state_file() -> Option<PathBuf> {
    Some(crate::storage::data_dir().ok()?.join("hidhide-hidden.txt"))
}

fn record(instance: Option<&str>) {
    if let Some(f) = state_file() {
        match instance {
            Some(i) => std::fs::write(f, i).ok(),
            None => std::fs::remove_file(f).ok(),
        };
    }
}

/// `C:\dir\app.exe` → `\Device\HarddiskVolumeN\dir\app.exe`, the form HidHide stores.
fn self_dos_path() -> Result<String> {
    let exe = std::env::current_exe()?.to_string_lossy().into_owned();
    let exe = exe.trim_start_matches(r"\\?\");
    if exe.len() < 2 || exe.as_bytes()[1] != b':' {
        bail!("unexpected exe path {exe}");
    }
    let mut buf = [0u16; 1024];
    let n = unsafe { QueryDosDeviceW(&HSTRING::from(&exe[..2]), Some(&mut buf)) };
    if n == 0 {
        bail!("QueryDosDevice failed for {}", &exe[..2]);
    }
    let end = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
    Ok(format!("{}{}", String::from_utf16_lossy(&buf[..end]), &exe[2..]))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Read-only: talks to the installed driver without changing its configuration.
    #[test]
    fn reads_driver_state() {
        let Ok(c) = Control::open() else {
            println!("HidHide not installed; skipped");
            return;
        };
        let apps = c.get_list(GET_WHITELIST).unwrap();
        let devs = c.get_list(GET_BLACKLIST).unwrap();
        println!(
            "active={} inverse={} apps={} devices={} self={}",
            c.get_bool(GET_ACTIVE).unwrap(),
            c.get_bool(GET_INVERSE).unwrap(),
            apps.len(),
            devs.len(),
            self_dos_path().unwrap()
        );
    }
}
