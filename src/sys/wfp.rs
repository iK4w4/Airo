//! Block = Windows Filtering Platform filters on the ALE auth
//! layers, keyed by app path. Persistent, verified, exact-key
//! removal. No firewall UI, no command line: straight fwpuclnt.

use windows_sys::Win32::Foundation::{HANDLE, FWP_E_ALREADY_EXISTS};
use windows_sys::Win32::NetworkManagement::WindowsFilteringPlatform::*;
use windows_sys::Win32::System::Rpc::RPC_C_AUTHN_WINNT;
use windows_sys::core::GUID;

use super::wide;

// A stable private sublayer: everything Airo adds lives here,
// so a sweep can never touch anyone else's filters.
const SUBLAYER: GUID = GUID {
    data1: 0xa100_0001,
    data2: 0x0000,
    data3: 0x4000,
    data4: [0x80, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x01],
};

const LAYERS: [GUID; 4] = [
    FWPM_LAYER_ALE_AUTH_CONNECT_V4,
    FWPM_LAYER_ALE_AUTH_CONNECT_V6,
    FWPM_LAYER_ALE_AUTH_RECV_ACCEPT_V4,
    FWPM_LAYER_ALE_AUTH_RECV_ACCEPT_V6,
];

pub struct Wfp {
    engine: HANDLE,
}

/// Deterministic filter key: same path + layer always maps to
/// the same GUID, so removal never needs a search.
fn filter_key(path: &str, layer: usize) -> GUID {
    let mut h: u64 = 0xcbf29ce484222325;
    for b in path.as_bytes().iter().chain([layer as u8].iter()) {
        h ^= *b as u64;
        h = h.wrapping_mul(0x100000001b3);
    }
    let mut h2: u64 = 0x84222325cbf29ce4;
    for b in path.as_bytes().iter().rev().chain([layer as u8].iter()) {
        h2 ^= *b as u64;
        h2 = h2.wrapping_mul(0x100000001b3);
    }
    let mut data4 = [0u8; 8];
    data4.copy_from_slice(&h2.to_le_bytes());
    GUID { data1: (h >> 32) as u32, data2: (h >> 16) as u16, data3: h as u16, data4 }
}

impl Wfp {
    pub fn open() -> Result<Self, String> {
        let mut engine: HANDLE = std::ptr::null_mut();
        let mut name = wide("Airo");
        let mut desc = wide("Airo block rules");
        let session = FWPM_SESSION0 {
            displayData: FWPM_DISPLAY_DATA0 {
                name: name.as_mut_ptr(),
                description: desc.as_mut_ptr(),
            },
            flags: 0,
            ..unsafe { std::mem::zeroed() }
        };
        let rc = unsafe {
            FwpmEngineOpen0(std::ptr::null(), RPC_C_AUTHN_WINNT, std::ptr::null(), &session, &mut engine)
        };
        if rc != 0 {
            return Err(format!("filter engine open failed ({rc})"));
        }
        let w = Self { engine };
        // Idempotent sublayer add.
        let mut sl_name = wide("Airo");
        let sub = FWPM_SUBLAYER0 {
            subLayerKey: SUBLAYER,
            displayData: FWPM_DISPLAY_DATA0 {
                name: sl_name.as_mut_ptr(),
                description: std::ptr::null_mut(),
            },
            flags: FWPM_SUBLAYER_FLAG_PERSISTENT,
            weight: 0x8000,
            ..unsafe { std::mem::zeroed() }
        };
        let rc = unsafe { FwpmSubLayerAdd0(engine, &sub, std::ptr::null_mut()) };
        if rc != 0 && rc != FWP_E_ALREADY_EXISTS as u32 {
            // Close the engine handle: returning Err used to drop
            // it on the floor and leak the WFP session.
            unsafe { FwpmEngineClose0(engine) };
            return Err(format!("sublayer add failed ({rc})"));
        }
        Ok(w)
    }

    /// Add all four block filters in one transaction; verify by
    /// read-back; on any failure abort and leave nothing behind.
    pub fn block(&self, path: &str) -> Result<(), String> {
        let wpath = wide(path);
        let mut appid: *mut FWP_BYTE_BLOB = std::ptr::null_mut();
        let rc = unsafe { FwpmGetAppIdFromFileName0(wpath.as_ptr(), &mut appid) };
        if rc != 0 || appid.is_null() {
            return Err(format!("app id failed ({rc})"));
        }
        let result = self.block_inner(path, appid);
        unsafe { FwpmFreeMemory0(&mut appid as *mut _ as *mut _) };
        result
    }

    fn block_inner(&self, path: &str, appid: *mut FWP_BYTE_BLOB) -> Result<(), String> {
        unsafe {
            let rc = FwpmTransactionBegin0(self.engine, 0);
            if rc != 0 {
                return Err(format!("txn begin failed ({rc})"));
            }
            let mut added: Vec<GUID> = Vec::new();
            let mut name = wide("Airo block");
            for (i, layer) in LAYERS.iter().enumerate() {
                let key = filter_key(path, i);
                let mut cond = FWPM_FILTER_CONDITION0 {
                    fieldKey: FWPM_CONDITION_ALE_APP_ID,
                    matchType: FWP_MATCH_EQUAL,
                    conditionValue: FWP_CONDITION_VALUE0 {
                        r#type: FWP_BYTE_BLOB_TYPE,
                        Anonymous: FWP_CONDITION_VALUE0_0 { byteBlob: appid },
                    },
                };
                let mut weight: u64 = u64::MAX - 1;
                let filter = FWPM_FILTER0 {
                    filterKey: key,
                    displayData: FWPM_DISPLAY_DATA0 {
                        name: name.as_mut_ptr(),
                        description: std::ptr::null_mut(),
                    },
                    flags: FWPM_FILTER_FLAG_PERSISTENT,
                    layerKey: *layer,
                    subLayerKey: SUBLAYER,
                    weight: FWP_VALUE0 {
                        r#type: FWP_UINT64,
                        Anonymous: FWP_VALUE0_0 { uint64: &mut weight },
                    },
                    numFilterConditions: 1,
                    filterCondition: &mut cond,
                    action: FWPM_ACTION0 {
                        r#type: FWP_ACTION_BLOCK,
                        Anonymous: std::mem::zeroed(),
                    },
                    ..std::mem::zeroed()
                };
                let rc = FwpmFilterAdd0(self.engine, &filter, std::ptr::null_mut(), std::ptr::null_mut());
                if rc != 0 && rc != FWP_E_ALREADY_EXISTS as u32 {
                    FwpmTransactionAbort0(self.engine);
                    return Err(format!("filter add failed ({rc})"));
                }
                // Only filters this call created may be removed
                // on a later failure: deleting pre-existing ones
                // would unblock a working block on a transient
                // read-back error.
                if rc == 0 {
                    added.push(key);
                }
            }
            let rc = FwpmTransactionCommit0(self.engine);
            if rc != 0 {
                FwpmTransactionAbort0(self.engine);
                return Err(format!("txn commit failed ({rc})"));
            }
            // Verify what Windows actually has: existence is not
            // enough — a same-key filter with a different action
            // (ALREADY_EXISTS above) must not read as our block.
            for (i, _) in LAYERS.iter().enumerate() {
                let key = &filter_key(path, i);
                let mut got: *mut FWPM_FILTER0 = std::ptr::null_mut();
                let rc = FwpmFilterGetByKey0(self.engine, key, &mut got);
                if rc != 0 || got.is_null() {
                    self.remove_keys(&added);
                    return Err(format!("read-back failed ({rc})"));
                }
                let sub = (*got).subLayerKey;
                let ours = (*got).action.r#type == FWP_ACTION_BLOCK
                    && sub.data1 == SUBLAYER.data1
                    && sub.data2 == SUBLAYER.data2
                    && sub.data3 == SUBLAYER.data3
                    && sub.data4 == SUBLAYER.data4;
                FwpmFreeMemory0(&mut got as *mut _ as *mut _);
                if !ours {
                    self.remove_keys(&added);
                    return Err("a different filter already uses this key".into());
                }
            }
            Ok(())
        }
    }

    pub fn unblock(&self, path: &str) -> Result<(), String> {
        // FWP_E_FILTER_NOT_FOUND: the only answer that proves
        // absence. Any other error (engine dead, RPC failure)
        // proves nothing, and treating it as "gone" left apps
        // blocked while Airo said they were allowed.
        const FWP_E_FILTER_NOT_FOUND: u32 = 0x8032_0003;
        let keys: Vec<GUID> = (0..4).map(|i| filter_key(path, i)).collect();
        self.remove_keys(&keys);
        for key in &keys {
            let mut got: *mut FWPM_FILTER0 = std::ptr::null_mut();
            let rc = unsafe { FwpmFilterGetByKey0(self.engine, key, &mut got) };
            if rc == 0 && !got.is_null() {
                unsafe { FwpmFreeMemory0(&mut got as *mut _ as *mut _) };
                return Err("filter still present after removal".into());
            }
            if rc != FWP_E_FILTER_NOT_FOUND {
                return Err(format!("could not verify filter removal ({rc})"));
            }
        }
        Ok(())
    }

    fn remove_keys(&self, keys: &[GUID]) {
        unsafe {
            for key in keys {
                FwpmFilterDeleteByKey0(self.engine, key);
            }
        }
    }

    /// Remove every filter in our sublayer (startup hygiene and
    /// "remove all rules"). Only Airo's own filters can match.
    pub fn sweep(&self) -> usize {
        self.sweep_except(&[])
    }

    /// Remove our filters except those of the given paths. At
    /// startup this replaces "sweep everything, then re-add":
    /// blocked apps no longer get a moment of network access
    /// while Airo starts.
    pub fn sweep_except(&self, keep_paths: &[String]) -> usize {
        let keep: Vec<GUID> = keep_paths.iter().flat_map(|p| (0..LAYERS.len()).map(move |i| filter_key(p, i))).collect();
        unsafe {
            let template = FWPM_FILTER_ENUM_TEMPLATE0 {
                layerKey: std::mem::zeroed(),
                enumType: FWP_FILTER_ENUM_FULLY_CONTAINED,
                actionMask: u32::MAX,
                ..std::mem::zeroed()
            };
            // Enumerate per layer; the template cannot filter by
            // sublayer directly, so check each entry's sublayer.
            let mut removed = 0;
            for layer in LAYERS {
                let mut t = template;
                t.layerKey = layer;
                let mut eh: HANDLE = std::ptr::null_mut();
                if FwpmFilterCreateEnumHandle0(self.engine, &t, &mut eh) != 0 {
                    continue;
                }
                // Collect first, delete after: deleting entries
                // from under an open enum handle shifts the
                // rest back past the handle's position, so the
                // next page skipped entries it never showed
                // (past ~64 blocked apps, some blocks survived
                // a "remove all").
                let mut keys = Vec::new();
                loop {
                    let mut entries: *mut *mut FWPM_FILTER0 = std::ptr::null_mut();
                    let mut n = 0u32;
                    if FwpmFilterEnum0(self.engine, eh, 256, &mut entries, &mut n) != 0 || n == 0 {
                        break;
                    }
                    let slice = std::slice::from_raw_parts(entries, n as usize);
                    for &f in slice {
                        if guid_eq(&(*f).subLayerKey, &SUBLAYER) && !keep.iter().any(|k| guid_eq(k, &(*f).filterKey)) {
                            keys.push((*f).filterKey);
                        }
                    }
                    FwpmFreeMemory0(&mut entries as *mut _ as *mut _);
                    if n < 256 {
                        break;
                    }
                }
                FwpmFilterDestroyEnumHandle0(self.engine, eh);
                for k in keys {
                    if FwpmFilterDeleteByKey0(self.engine, &k) == 0 {
                        removed += 1;
                    }
                }
            }
            removed
        }
    }
}

fn guid_eq(a: &GUID, b: &GUID) -> bool {
    a.data1 == b.data1 && a.data2 == b.data2 && a.data3 == b.data3 && a.data4 == b.data4
}

impl Drop for Wfp {
    fn drop(&mut self) {
        unsafe { FwpmEngineClose0(self.engine) };
    }
}