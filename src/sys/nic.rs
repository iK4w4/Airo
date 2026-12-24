//! The default-route adapter: its driver registry key and a
//! verified disable/enable restart. Nothing else touches NICs.

use windows_sys::Win32::Devices::DeviceAndDriverInstallation::*;
use windows_sys::Win32::Foundation::{GetLastError, ERROR_SUCCESS, INVALID_HANDLE_VALUE};
use windows_sys::Win32::System::Registry::HKEY_LOCAL_MACHINE;
use windows_sys::Win32::System::Registry::KEY_READ;

use super::reg::{self, Val};
use super::{from_wide, wide};

// Named in core::config, beside the restore-point reader.
pub const CLASS_KEY: &str = crate::core::config::NIC_CLASS_KEY;

/// Every class instance whose NetCfgInstanceId matches (ghost
/// duplicates included: they all feed the same driver).
pub fn class_keys(adapter_guid: &str) -> Vec<String> {
    let mut out = Vec::new();
    for sub in reg::subkeys(HKEY_LOCAL_MACHINE, CLASS_KEY) {
        let key = format!("{CLASS_KEY}\\{sub}");
        if let Ok(Some(v)) = reg::read(HKEY_LOCAL_MACHINE, &key, "NetCfgInstanceId") {
            if v.as_sz()
                .map(|s| s.eq_ignore_ascii_case(adapter_guid))
                .unwrap_or(false)
            {
                out.push(key);
            }
        }
    }
    out
}

pub fn write(key: &str, name: &str, v: &Val) -> Result<(), String> {
    reg::write_verified(HKEY_LOCAL_MACHINE, key, name, v)
}

pub fn read(key: &str, name: &str) -> Option<Val> {
    reg::read(HKEY_LOCAL_MACHINE, key, name).ok().flatten()
}

/// Restart the adapter so the driver re-reads its properties.
/// Enable is retried; a failure is surfaced, never hidden.
pub fn restart(adapter_guid: &str) -> Result<(), String> {
    unsafe {
        let set = SetupDiGetClassDevsW(
            &GUID_DEVCLASS_NET,
            std::ptr::null(),
            std::ptr::null_mut(),
            DIGCF_PRESENT,
        );
        if set == INVALID_HANDLE_VALUE as isize {
            return Err(format!("device list failed ({})", GetLastError()));
        }
        let mut idx = 0u32;
        let mut found: Option<SP_DEVINFO_DATA> = None;
        loop {
            let mut did: SP_DEVINFO_DATA = std::mem::zeroed();
            did.cbSize = std::mem::size_of::<SP_DEVINFO_DATA>() as u32;
            if SetupDiEnumDeviceInfo(set, idx, &mut did) == 0 {
                break;
            }
            idx += 1;
            let dk = SetupDiOpenDevRegKey(set, &did, DICS_FLAG_GLOBAL, 0, DIREG_DRV, KEY_READ);
            // Failure is INVALID_HANDLE_VALUE, not null.
            if dk.is_null() || dk as isize == -1 {
                continue;
            }
            let mut buf = [0u16; 128];
            // The length is in BYTES, not elements.
            let mut len = (buf.len() * 2) as u32;
            let mut kind = 0u32;
            let name = wide("NetCfgInstanceId");
            let rc = windows_sys::Win32::System::Registry::RegQueryValueExW(
                dk,
                name.as_ptr(),
                std::ptr::null_mut(),
                &mut kind,
                buf.as_mut_ptr() as *mut u8,
                &mut len,
            );
            windows_sys::Win32::System::Registry::RegCloseKey(dk);
            if rc == ERROR_SUCCESS {
                let units: Vec<u16> = buf[..(len as usize / 2).min(buf.len())].to_vec();
                if from_wide(&units).eq_ignore_ascii_case(adapter_guid) {
                    found = Some(did);
                    break;
                }
            }
        }
        let did = match found {
            Some(d) => d,
            None => {
                SetupDiDestroyDeviceInfoList(set);
                return Err("adapter not found in device list".into());
            }
        };
        let change = |state: u32| -> bool {
            let mut params: SP_PROPCHANGE_PARAMS = std::mem::zeroed();
            params.ClassInstallHeader.cbSize = std::mem::size_of::<SP_CLASSINSTALL_HEADER>() as u32;
            params.ClassInstallHeader.InstallFunction = DIF_PROPERTYCHANGE;
            params.StateChange = state;
            params.Scope = DICS_FLAG_GLOBAL;
            params.HwProfile = 0;
            if SetupDiSetClassInstallParamsW(
                set,
                &did,
                &params.ClassInstallHeader,
                std::mem::size_of::<SP_PROPCHANGE_PARAMS>() as u32,
            ) == 0
            {
                return false;
            }
            SetupDiCallClassInstaller(DIF_PROPERTYCHANGE, set, &did) != 0
        };
        let disabled = change(DICS_DISABLE);
        std::thread::sleep(std::time::Duration::from_millis(300));
        let mut enabled = change(DICS_ENABLE);
        for _ in 0..2 {
            if enabled {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(300));
            enabled = change(DICS_ENABLE);
        }
        SetupDiDestroyDeviceInfoList(set);
        if !disabled || !enabled {
            return Err(
                "adapter restart failed - it may be disabled; restore the tweak to retry".into(),
            );
        }
        Ok(())
    }
}
/// One advanced driver property as the driver itself declares
/// it under Ndi\Params: the registry value name, the display
/// description, and the (value, label) options for enum types.
pub struct Param {
    pub name: String,
    pub desc: String,
    pub options: Vec<(String, String)>,
    /// The driver's declared type for the value ("enum",
    /// "int", "dword", …), lowercased; empty when undeclared.
    /// Writing a string where the driver declared a number
    /// makes the tweak a no-op that still verifies — the
    /// registry holds what we wrote, the driver ignores it.
    pub ptype: String,
}

/// All advanced properties of the adapter at `key`, read from
/// the driver's own declarations — the vendor-proof way to
/// find a setting: keywords differ per driver, descriptions
/// and option labels do not.
pub fn params(key: &str) -> Vec<Param> {
    let base = format!("{key}\\Ndi\\Params");
    let mut out = Vec::new();
    for name in reg::subkeys(HKEY_LOCAL_MACHINE, &base) {
        let pk = format!("{base}\\{name}");
        let desc = reg::read(HKEY_LOCAL_MACHINE, &pk, "ParamDesc")
            .ok()
            .flatten()
            .and_then(|v| v.as_sz())
            .unwrap_or_default();
        // Enum options are values of the Enum key: name = the
        // value to write, data = its label ("0" = "Disabled").
        let ek = format!("{pk}\\Enum");
        let options: Vec<(String, String)> = reg::values(HKEY_LOCAL_MACHINE, &ek)
            .into_iter()
            .filter(|(name, _)| !name.is_empty())
            .map(|(name, v)| (name, v.as_sz().unwrap_or_default()))
            .collect();
        let ptype = reg::read(HKEY_LOCAL_MACHINE, &pk, "Type")
            .ok()
            .flatten()
            .and_then(|v| v.as_sz())
            .unwrap_or_default()
            .to_lowercase();
        out.push(Param {
            name,
            desc,
            options,
            ptype,
        });
    }
    out
}
