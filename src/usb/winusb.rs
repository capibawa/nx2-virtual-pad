//! The Pro Controller 2's vendor command interface (MI_01), which Windows binds to its
//! inbox WinUSB driver from the controller's MS OS descriptor.

use anyhow::{Result, anyhow, bail};
use windows::Win32::Devices::DeviceAndDriverInstallation::{
    CM_Get_Device_IDW, CM_Get_Parent, CM_LOCATE_DEVNODE_NORMAL, CM_Locate_DevNodeW, CR_SUCCESS, DICS_FLAG_GLOBAL,
    DIGCF_ALLCLASSES, DIGCF_DEVICEINTERFACE, DIGCF_PRESENT, DIREG_DEV, HDEVINFO, SP_DEVICE_INTERFACE_DATA,
    SP_DEVICE_INTERFACE_DETAIL_DATA_W, SP_DEVINFO_DATA, SetupDiDestroyDeviceInfoList, SetupDiEnumDeviceInfo,
    SetupDiEnumDeviceInterfaces, SetupDiGetClassDevsW, SetupDiGetDeviceInstanceIdW, SetupDiGetDeviceInterfaceDetailW,
    SetupDiOpenDevRegKey,
};
use windows::Win32::Devices::Usb::{
    PIPE_TRANSFER_TIMEOUT, WINUSB_INTERFACE_HANDLE, WinUsb_FlushPipe, WinUsb_Free, WinUsb_Initialize, WinUsb_ReadPipe,
    WinUsb_SetPipePolicy, WinUsb_WritePipe,
};
use windows::Win32::Foundation::{CloseHandle, GENERIC_READ, GENERIC_WRITE, HANDLE};
use windows::Win32::Storage::FileSystem::{
    CreateFileW, FILE_ATTRIBUTE_NORMAL, FILE_FLAG_OVERLAPPED, FILE_SHARE_READ, FILE_SHARE_WRITE, OPEN_EXISTING,
};
use windows::Win32::System::Registry::{HKEY, KEY_READ, REG_VALUE_TYPE, RegCloseKey, RegQueryValueExW};
use windows::core::{GUID, HSTRING, PCWSTR, w};

const EP_OUT: u8 = 0x02;
const EP_IN: u8 = 0x82;
const TIMEOUT_MS: u32 = 300;

pub struct WinUsb {
    file: HANDLE,
    iface: WINUSB_INTERFACE_HANDLE,
}

// Handles are plain kernel handles, used from one thread at a time.
unsafe impl Send for WinUsb {}

impl WinUsb {
    /// Opens the command interface of the same physical controller as the HID
    /// instance `hid_instance` (both are children of one composite USB device).
    pub fn open(hid_instance: &str) -> Result<Self> {
        let composite =
            composite_of(hid_instance).ok_or_else(|| anyhow!("can't find the USB device for {hid_instance}"))?;
        let paths = interface_paths(&composite);
        if paths.is_empty() {
            bail!("command interface not found (not bound to WinUSB?)");
        }
        let mut last = anyhow!("no usable path");
        for p in paths {
            match Self::open_path(&p) {
                Ok(d) => return Ok(d),
                Err(e) => last = e,
            }
        }
        Err(last)
    }

    fn open_path(path: &[u16]) -> Result<Self> {
        unsafe {
            let file = CreateFileW(
                PCWSTR(path.as_ptr()),
                (GENERIC_READ | GENERIC_WRITE).0,
                FILE_SHARE_READ | FILE_SHARE_WRITE,
                None,
                OPEN_EXISTING,
                FILE_ATTRIBUTE_NORMAL | FILE_FLAG_OVERLAPPED,
                None,
            )?;
            let mut iface = WINUSB_INTERFACE_HANDLE::default();
            if let Err(e) = WinUsb_Initialize(file, &mut iface) {
                CloseHandle(file).ok();
                return Err(e.into());
            }
            let dev = Self { file, iface };
            for ep in [EP_OUT, EP_IN] {
                WinUsb_SetPipePolicy(iface, ep, PIPE_TRANSFER_TIMEOUT, 4, &TIMEOUT_MS as *const u32 as _)?;
            }
            Ok(dev)
        }
    }

    pub fn write(&self, data: &[u8]) -> Result<()> {
        let mut n = 0u32;
        unsafe {
            WinUsb_FlushPipe(self.iface, EP_IN).ok();
            WinUsb_WritePipe(self.iface, EP_OUT, data, Some(&mut n), None)?;
        }
        Ok(())
    }

    /// Reads one reply; errors on timeout.
    pub fn read(&self) -> Result<Vec<u8>> {
        let mut buf = vec![0u8; 1024];
        let mut n = 0u32;
        unsafe { WinUsb_ReadPipe(self.iface, EP_IN, Some(&mut buf), Some(&mut n), None)? };
        buf.truncate(n as usize);
        Ok(buf)
    }
}

impl Drop for WinUsb {
    fn drop(&mut self) {
        unsafe {
            let _ = WinUsb_Free(self.iface);
            CloseHandle(self.file).ok();
        }
    }
}

/// HID node → its USB interface (MI_00) → the composite device: `USB\VID_057E&PID_2069\...`.
fn composite_of(hid_instance: &str) -> Option<String> {
    let mut node = 0u32;
    unsafe {
        if CM_Locate_DevNodeW(&mut node, &HSTRING::from(hid_instance), CM_LOCATE_DEVNODE_NORMAL) != CR_SUCCESS {
            return None;
        }
        for _ in 0..2 {
            let mut parent = 0u32;
            if CM_Get_Parent(&mut parent, node, 0) != CR_SUCCESS {
                return None;
            }
            node = parent;
        }
    }
    device_id(node)
}

/// Device-interface paths of the `MI_01` interface whose parent is `composite`.
fn interface_paths(composite: &str) -> Vec<Vec<u16>> {
    let mut out = vec![];
    unsafe {
        let Ok(set) = SetupDiGetClassDevsW(None, w!("USB"), None, DIGCF_ALLCLASSES | DIGCF_PRESENT) else {
            return out;
        };
        let _guard = DevInfo(set);
        for i in 0.. {
            let mut dev = SP_DEVINFO_DATA { cbSize: size_of::<SP_DEVINFO_DATA>() as u32, ..Default::default() };
            if SetupDiEnumDeviceInfo(set, i, &mut dev).is_err() {
                break;
            }
            let mut id = [0u16; 512];
            if SetupDiGetDeviceInstanceIdW(set, &dev, Some(&mut id), None).is_err() {
                continue;
            }
            let id_str = from_wide(&id);
            if !id_str.to_uppercase().contains("&MI_01") || parent_id(dev.DevInst).as_deref() != Some(composite) {
                continue;
            }
            let Ok(key) = SetupDiOpenDevRegKey(set, &dev, DICS_FLAG_GLOBAL.0, 0, DIREG_DEV, KEY_READ.0) else {
                continue;
            };
            let guids = interface_guids(key);
            RegCloseKey(key).ok().ok();
            for g in guids {
                out.extend(paths_for(&g, &id));
            }
        }
    }
    out
}

struct DevInfo(HDEVINFO);
impl Drop for DevInfo {
    fn drop(&mut self) {
        unsafe { SetupDiDestroyDeviceInfoList(self.0).ok() };
    }
}

fn parent_id(devinst: u32) -> Option<String> {
    let mut parent = 0u32;
    (unsafe { CM_Get_Parent(&mut parent, devinst, 0) } == CR_SUCCESS).then_some(())?;
    device_id(parent)
}

fn device_id(devinst: u32) -> Option<String> {
    let mut buf = [0u16; 512];
    (unsafe { CM_Get_Device_IDW(devinst, &mut buf, 0) } == CR_SUCCESS).then(|| from_wide(&buf).to_uppercase())
}

/// Reads `DeviceInterfaceGUIDs` (multi-sz) and `DeviceInterfaceGUID` (sz); devices use either.
fn interface_guids(key: HKEY) -> Vec<GUID> {
    let mut guids = vec![];
    for name in [w!("DeviceInterfaceGUIDs"), w!("DeviceInterfaceGUID")] {
        let mut buf = [0u16; 1024];
        let mut len = (buf.len() * 2) as u32;
        let mut ty = REG_VALUE_TYPE::default();
        let ok =
            unsafe { RegQueryValueExW(key, name, None, Some(&mut ty), Some(buf.as_mut_ptr().cast()), Some(&mut len)) };
        if ok.is_err() {
            continue;
        }
        let text = String::from_utf16_lossy(&buf[..(len as usize / 2).min(buf.len())]);
        for s in text.split('\0') {
            if let Ok(g) = GUID::try_from(s.trim().trim_start_matches('{').trim_end_matches('}')) {
                guids.push(g);
            }
        }
    }
    guids
}

fn paths_for(guid: &GUID, instance_id: &[u16]) -> Vec<Vec<u16>> {
    let mut out = vec![];
    unsafe {
        let Ok(set) =
            SetupDiGetClassDevsW(Some(guid), PCWSTR(instance_id.as_ptr()), None, DIGCF_DEVICEINTERFACE | DIGCF_PRESENT)
        else {
            return out;
        };
        let _guard = DevInfo(set);
        for i in 0.. {
            let mut data =
                SP_DEVICE_INTERFACE_DATA { cbSize: size_of::<SP_DEVICE_INTERFACE_DATA>() as u32, ..Default::default() };
            if SetupDiEnumDeviceInterfaces(set, None, guid, i, &mut data).is_err() {
                break;
            }
            // Detail struct is a u32 cbSize followed by the path; u32 storage keeps it aligned.
            let mut buf = vec![0u32; 1024];
            let detail = buf.as_mut_ptr() as *mut SP_DEVICE_INTERFACE_DETAIL_DATA_W;
            (*detail).cbSize = size_of::<SP_DEVICE_INTERFACE_DETAIL_DATA_W>() as u32;
            if SetupDiGetDeviceInterfaceDetailW(set, &data, Some(detail), (buf.len() * 4) as u32, None, None).is_ok() {
                let path = std::slice::from_raw_parts((buf.as_ptr() as *const u16).add(2), buf.len() * 2 - 2);
                let end = path.iter().position(|&c| c == 0).unwrap_or(path.len());
                let mut p = path[..end].to_vec();
                p.push(0);
                out.push(p);
            }
        }
    }
    out
}

fn from_wide(s: &[u16]) -> String {
    let end = s.iter().position(|&c| c == 0).unwrap_or(s.len());
    String::from_utf16_lossy(&s[..end])
}
