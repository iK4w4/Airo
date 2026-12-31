//! Block = Windows Filtering Platform filters on the ALE auth
//! layers, keyed by app path. Persistent, verified, exact-key
//! removal. No firewall UI, no command line: straight fwpuclnt.

use windows_sys::core::GUID;
use windows_sys::Win32::Foundation::{FWP_E_ALREADY_EXISTS, FWP_E_SUBLAYER_NOT_FOUND, HANDLE};
use windows_sys::Win32::NetworkManagement::WindowsFilteringPlatform::*;
use windows_sys::Win32::System::Rpc::RPC_C_AUTHN_WINNT;

use crate::core::policy::{
    classify_filter, unblock_step, FilterFacts, FilterReadback, UnblockStep,
    FWP_E_FILTER_NOT_FOUND, SWEEP_ENUM_FLAGS, WFP_TXN_WAIT_MS,
};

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

/// The sublayer shape Airo adds and now also demands on
/// read-back: persistent, at this weight. ALREADY_EXISTS
/// used to be taken as proof, so a sublayer left (or
/// planted) non-persistent or at another weight was
/// silently adopted and arbitration/persistence drifted
/// from what every comment here assumes.
const SUBLAYER_WEIGHT: u16 = 0x8000;

/// The filter weight Airo adds; read-back must show it
/// exact, with persistent as the only flag. A same-key
/// filter at a low weight or with extra flags (boottime,
/// clear-action-right, …) is not the block Airo wrote,
/// however block-shaped the rest reads.
const FILTER_WEIGHT: u64 = u64::MAX - 1;

fn sublayer_exact(flags: u32, weight: u16) -> bool {
    flags == FWPM_SUBLAYER_FLAG_PERSISTENT && weight == SUBLAYER_WEIGHT
}

fn filter_shape_exact(flags: u32, weight_type: i32, weight: Option<u64>) -> bool {
    flags == FWPM_FILTER_FLAG_PERSISTENT
        && weight_type == FWP_UINT64
        && weight == Some(FILTER_WEIGHT)
}

pub struct Wfp {
    engine: HANDLE,
}

/// Deterministic filter key: same path + layer always maps to
/// the same GUID, so removal never needs a search. The path is
/// lowercased here, at the one place keys are made: callers
/// already pass lowercased paths, so existing filters keep
/// their keys, and a differently-cased spelling can never
/// mint a second rule set or miss the one to remove.
fn filter_key(path: &str, layer: usize) -> GUID {
    let path = path.to_lowercase();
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
    GUID {
        data1: (h >> 32) as u32,
        data2: (h >> 16) as u16,
        data3: h as u16,
        data4,
    }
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
            // Bounded lock wait (see core::policy): the
            // zeroed default waits 15 seconds for the
            // transaction lock on the one control thread.
            txnWaitTimeoutInMSec: WFP_TXN_WAIT_MS,
            ..unsafe { std::mem::zeroed() }
        };
        let rc = unsafe {
            FwpmEngineOpen0(
                std::ptr::null(),
                RPC_C_AUTHN_WINNT,
                std::ptr::null(),
                &session,
                &mut engine,
            )
        };
        if rc != 0 {
            return Err(format!("filter engine open failed ({rc})"));
        }
        // No ensure_sublayer here: a drifted sublayer still
        // referenced by filters cannot be replaced, and
        // failing open left the control thread with no Wfp
        // at all — unblock/remove-all/sweep, the only paths
        // that could empty it, never ran and blocked apps
        // stayed blocked across restarts. Removal paths work
        // on a drifted sublayer; block() ensures (and errors
        // honestly) before adding.
        Ok(Self { engine })
    }

    /// Idempotent sublayer add, proven by read-back. Called
    /// before every block: a remove-all sweep
    /// deletes the empty sublayer, and the same Wfp object
    /// must be able to block again afterwards. ALREADY_EXISTS
    /// alone proves nothing about the sublayer that is
    /// there: one left non-persistent or at another weight
    /// is drift, repaired by delete + re-add when it is
    /// empty and reported when filters still reference it
    /// (Windows refuses that delete) instead of adopted.
    fn ensure_sublayer(&self) -> Result<(), String> {
        self.add_sublayer()?;
        if self.sublayer_is_exact()? {
            return Ok(());
        }
        let rc = unsafe { FwpmSubLayerDeleteByKey0(self.engine, &SUBLAYER) };
        if rc != 0 {
            return Err(format!(
                "sublayer exists with drifted flags/weight and cannot be replaced ({rc})"
            ));
        }
        self.add_sublayer()?;
        if self.sublayer_is_exact()? {
            Ok(())
        } else {
            Err("sublayer read back drifted after re-add".into())
        }
    }

    fn add_sublayer(&self) -> Result<(), String> {
        let mut sl_name = wide("Airo");
        let sub = FWPM_SUBLAYER0 {
            subLayerKey: SUBLAYER,
            displayData: FWPM_DISPLAY_DATA0 {
                name: sl_name.as_mut_ptr(),
                description: std::ptr::null_mut(),
            },
            flags: FWPM_SUBLAYER_FLAG_PERSISTENT,
            weight: SUBLAYER_WEIGHT,
            ..unsafe { std::mem::zeroed() }
        };
        let rc = unsafe { FwpmSubLayerAdd0(self.engine, &sub, std::ptr::null_mut()) };
        if rc != 0 && rc != FWP_E_ALREADY_EXISTS as u32 {
            return Err(format!("sublayer add failed ({rc})"));
        }
        Ok(())
    }

    fn sublayer_is_exact(&self) -> Result<bool, String> {
        let mut got: *mut FWPM_SUBLAYER0 = std::ptr::null_mut();
        let rc = unsafe { FwpmSubLayerGetByKey0(self.engine, &SUBLAYER, &mut got) };
        if rc != 0 || got.is_null() {
            if !got.is_null() {
                unsafe { FwpmFreeMemory0(&mut got as *mut _ as *mut _) };
            }
            return Err(format!("sublayer read-back failed ({rc})"));
        }
        let exact = sublayer_exact(unsafe { (*got).flags }, unsafe { (*got).weight });
        unsafe { FwpmFreeMemory0(&mut got as *mut _ as *mut _) };
        Ok(exact)
    }

    /// Add all four block filters in one transaction; verify by
    /// read-back; on any failure abort and leave nothing behind.
    /// True when this call created or repaired at least one
    /// filter (the block newly enforces, so the caller ends the
    /// app's open connections); false when every filter already
    /// read back exact (a healthy re-block must not reset
    /// connections on every retry cadence).
    pub fn block(&self, path: &str) -> Result<bool, String> {
        self.ensure_sublayer()?;
        let wpath = wide(path);
        let mut appid: *mut FWP_BYTE_BLOB = std::ptr::null_mut();
        let rc = unsafe { FwpmGetAppIdFromFileName0(wpath.as_ptr(), &mut appid) };
        if rc != 0 || appid.is_null() {
            return Err(format!("app id failed ({rc})"));
        }
        // One repair pass: a stale filter of ours (disabled, or
        // naming an app-id the path no longer resolves to) reads
        // back under our key, so the add above it reports
        // ALREADY_EXISTS and the app stays unblocked while the
        // rule reads enforced. Delete only those keys and add
        // fresh; a second stale read-back is a real failure and
        // the caller keeps the rule queued for retry.
        let mut repaired = false;
        let result = loop {
            match self.block_inner(path, appid) {
                Err(BlockFailure::Stale(keys)) if !repaired => {
                    repaired = true;
                    // Delete and re-add in ONE transaction:
                    // deleting first and adding after left
                    // a window with no filter at all, and a
                    // stale-but-blocking filter (wrong
                    // layer, non-persistent) was the only
                    // thing holding the app in that window.
                    // On failure the transaction aborts and
                    // the stale filter stays as it was.
                    if let Err(e) = self.repair_stale(path, appid, &keys) {
                        break Err(e);
                    }
                }
                Err(BlockFailure::Stale(_)) => {
                    break Err("block filter read back stale after repair".into());
                }
                Err(BlockFailure::Msg(e)) => break Err(e),
                // A repair re-adds the stale keys, so `created`
                // already covers it; OR both so the answer never
                // depends on that overlap.
                Ok(created) => break Ok(created || repaired),
            }
        };
        unsafe { FwpmFreeMemory0(&mut appid as *mut _ as *mut _) };
        result
    }

    /// Add one layer's block filter. Caller owns any
    /// surrounding transaction. Returns the raw code;
    /// ALREADY_EXISTS is the caller's to interpret.
    ///
    /// # Safety
    /// `appid` must be a live app-id blob from
    /// FwpmGetAppIdFromFileName0.
    unsafe fn add_filter(&self, path: &str, appid: *mut FWP_BYTE_BLOB, i: usize) -> u32 {
        unsafe {
            let mut name = wide("Airo block");
            let mut cond = FWPM_FILTER_CONDITION0 {
                fieldKey: FWPM_CONDITION_ALE_APP_ID,
                matchType: FWP_MATCH_EQUAL,
                conditionValue: FWP_CONDITION_VALUE0 {
                    r#type: FWP_BYTE_BLOB_TYPE,
                    Anonymous: FWP_CONDITION_VALUE0_0 { byteBlob: appid },
                },
            };
            let mut weight: u64 = FILTER_WEIGHT;
            let filter = FWPM_FILTER0 {
                filterKey: filter_key(path, i),
                displayData: FWPM_DISPLAY_DATA0 {
                    name: name.as_mut_ptr(),
                    description: std::ptr::null_mut(),
                },
                flags: FWPM_FILTER_FLAG_PERSISTENT,
                layerKey: LAYERS[i],
                subLayerKey: SUBLAYER,
                weight: FWP_VALUE0 {
                    r#type: FWP_UINT64,
                    Anonymous: FWP_VALUE0_0 {
                        uint64: &mut weight,
                    },
                },
                numFilterConditions: 1,
                filterCondition: &mut cond,
                action: FWPM_ACTION0 {
                    r#type: FWP_ACTION_BLOCK,
                    Anonymous: std::mem::zeroed(),
                },
                ..std::mem::zeroed()
            };
            FwpmFilterAdd0(
                self.engine,
                &filter,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
            )
        }
    }

    /// Replace stale filters atomically: delete the stale
    /// keys and add fresh filters for their layers in one
    /// transaction, so no instant exists with neither.
    fn repair_stale(
        &self,
        path: &str,
        appid: *mut FWP_BYTE_BLOB,
        keys: &[GUID],
    ) -> Result<(), String> {
        unsafe {
            let rc = FwpmTransactionBegin0(self.engine, 0);
            if rc != 0 {
                return Err(format!("txn begin failed ({rc})"));
            }
            for key in keys {
                let rc = FwpmFilterDeleteByKey0(self.engine, key);
                if rc != 0 && rc != FWP_E_FILTER_NOT_FOUND {
                    FwpmTransactionAbort0(self.engine);
                    return Err(format!("stale filter removal failed ({rc})"));
                }
            }
            for key in keys {
                let Some(i) = (0..LAYERS.len()).find(|&i| guid_eq(&filter_key(path, i), key))
                else {
                    FwpmTransactionAbort0(self.engine);
                    return Err("stale filter key names no layer".into());
                };
                let rc = self.add_filter(path, appid, i);
                if rc != 0 {
                    FwpmTransactionAbort0(self.engine);
                    return Err(format!("filter add failed ({rc})"));
                }
            }
            let rc = FwpmTransactionCommit0(self.engine);
            if rc != 0 {
                FwpmTransactionAbort0(self.engine);
                return Err(format!("txn commit failed ({rc})"));
            }
            Ok(())
        }
    }

    /// Ok(true) when at least one filter was created by this
    /// call; Ok(false) when all four already existed and read
    /// back exact.
    fn block_inner(&self, path: &str, appid: *mut FWP_BYTE_BLOB) -> Result<bool, BlockFailure> {
        unsafe {
            let rc = FwpmTransactionBegin0(self.engine, 0);
            if rc != 0 {
                return Err(BlockFailure::Msg(format!("txn begin failed ({rc})")));
            }
            let mut added: Vec<GUID> = Vec::new();
            for i in 0..LAYERS.len() {
                let key = filter_key(path, i);
                let rc = self.add_filter(path, appid, i);
                if rc != 0 && rc != FWP_E_ALREADY_EXISTS as u32 {
                    FwpmTransactionAbort0(self.engine);
                    return Err(BlockFailure::Msg(format!("filter add failed ({rc})")));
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
                return Err(BlockFailure::Msg(format!("txn commit failed ({rc})")));
            }
            // Verify what Windows actually has: existence is not
            // enough. A same-key filter that is disabled, on the
            // wrong layer, not persistent, or conditioned on a
            // different app-id does not block this app, however
            // block-shaped its action is.
            let mut stale: Vec<GUID> = Vec::new();
            for (i, layer) in LAYERS.iter().enumerate() {
                let key = filter_key(path, i);
                let mut got: *mut FWPM_FILTER0 = std::ptr::null_mut();
                let rc = FwpmFilterGetByKey0(self.engine, &key, &mut got);
                if rc != 0 || got.is_null() {
                    let cleanup = self.remove_keys(&added);
                    return Err(BlockFailure::Msg(cleanup_msg(
                        format!("read-back failed ({rc})"),
                        cleanup,
                    )));
                }
                // Weight and the full flag set are part of
                // exactness too: a same-key filter at a low
                // weight or carrying extra flags is not the
                // block Airo wrote. FilterFacts has no fields
                // for them yet (core::policy), so they fold
                // into condition_exact here — a miss classifies
                // StaleOurs and the repair path replaces it,
                // which is the same verdict dedicated fields
                // would produce.
                let weight = if (*got).weight.r#type == FWP_UINT64
                    && !(*got).weight.Anonymous.uint64.is_null()
                {
                    Some(*(*got).weight.Anonymous.uint64)
                } else {
                    None
                };
                let verdict = classify_filter(FilterFacts {
                    in_our_sublayer: guid_eq(&(*got).subLayerKey, &SUBLAYER),
                    layer_ok: guid_eq(&(*got).layerKey, layer),
                    persistent: (*got).flags & FWPM_FILTER_FLAG_PERSISTENT != 0,
                    disabled: (*got).flags & FWPM_FILTER_FLAG_DISABLED != 0,
                    action_block: (*got).action.r#type == FWP_ACTION_BLOCK,
                    condition_exact: condition_exact(&*got, appid)
                        && filter_shape_exact((*got).flags, (*got).weight.r#type, weight),
                });
                FwpmFreeMemory0(&mut got as *mut _ as *mut _);
                match verdict {
                    FilterReadback::Exact => {}
                    FilterReadback::Foreign => {
                        let cleanup = self.remove_keys(&added);
                        return Err(BlockFailure::Msg(cleanup_msg(
                            "a different filter already uses this key".into(),
                            cleanup,
                        )));
                    }
                    FilterReadback::StaleOurs => stale.push(key),
                }
            }
            if !stale.is_empty() {
                // A filter this call just added reading back
                // stale is a failure, not a repair: remove what
                // this call created and let the retry queue own
                // it. Pre-existing stale filters are ours to
                // replace, so hand their keys to the caller.
                if stale.iter().any(|k| added.iter().any(|a| guid_eq(k, a))) {
                    let cleanup = self.remove_keys(&added);
                    return Err(BlockFailure::Msg(cleanup_msg(
                        "block filter read back stale".into(),
                        cleanup,
                    )));
                }
                return Err(BlockFailure::Stale(stale));
            }
            Ok(!added.is_empty())
        }
    }

    pub fn unblock(&self, path: &str) -> Result<(), String> {
        // Ownership first, delete second: deleting by key
        // removes whoever owns that GUID, and the old blind
        // delete would have removed a foreign filter that
        // happened to sit under our key (then reported the
        // layer still blocked if the delete was refused).
        // Only a filter read back in our sublayer is deleted;
        // a foreign one means our block is already absent on
        // that layer. After deleting, absence is verified the
        // same way — any other answer (engine dead, RPC
        // failure) proves nothing and the removal stays queued
        // instead of reading as allowed while still blocked.
        for i in 0..LAYERS.len() {
            let key = filter_key(path, i);
            match self.filter_step(&key) {
                (UnblockStep::Gone | UnblockStep::LeaveForeign, _) => {}
                (UnblockStep::DeleteOurs, _) => {
                    let rc = unsafe { FwpmFilterDeleteByKey0(self.engine, &key) };
                    if rc != 0 && rc != FWP_E_FILTER_NOT_FOUND {
                        return Err(format!("filter removal failed ({rc})"));
                    }
                    match self.filter_step(&key) {
                        (UnblockStep::Gone | UnblockStep::LeaveForeign, _) => {}
                        (UnblockStep::DeleteOurs, _) => {
                            return Err("filter still present after removal".into());
                        }
                        (UnblockStep::Unknown, rc) => {
                            return Err(format!("could not verify filter removal ({rc})"));
                        }
                    }
                }
                (UnblockStep::Unknown, rc) => {
                    return Err(format!("could not verify filter removal ({rc})"));
                }
            }
        }
        Ok(())
    }

    /// Read one filter key back and classify what unblocking
    /// may do with it, with the raw result code for errors.
    fn filter_step(&self, key: &GUID) -> (UnblockStep, u32) {
        let mut got: *mut FWPM_FILTER0 = std::ptr::null_mut();
        let rc = unsafe { FwpmFilterGetByKey0(self.engine, key, &mut got) };
        let ours = if rc == 0 && !got.is_null() {
            Some(guid_eq(unsafe { &(*got).subLayerKey }, &SUBLAYER))
        } else {
            None
        };
        if !got.is_null() {
            unsafe { FwpmFreeMemory0(&mut got as *mut _ as *mut _) };
        }
        (unblock_step(rc, ours), rc)
    }

    /// Remove filters this call created, after a failure.
    /// Returns the first delete result that proves nothing
    /// (not success, not already-gone): a partial block
    /// whose cleanup delete was refused stays in Windows
    /// while the caller reports the block failed, so the
    /// refusal must ride in that report instead of being
    /// dropped here. Every key is attempted regardless.
    fn remove_keys(&self, keys: &[GUID]) -> Option<u32> {
        let mut first_bad = None;
        unsafe {
            for key in keys {
                let rc = FwpmFilterDeleteByKey0(self.engine, key);
                if !filter_delete_ok(rc) && first_bad.is_none() {
                    first_bad = Some(rc);
                }
            }
        }
        first_bad
    }

    /// Every layer key Windows reports, with the four ALE
    /// layers Airo adds on always included (in case an
    /// enumeration ever omits one). Duplicates removed.
    fn all_layers(&self) -> Result<Vec<GUID>, String> {
        unsafe {
            let template = FWPM_LAYER_ENUM_TEMPLATE0 { reserved: 0 };
            let mut eh: HANDLE = std::ptr::null_mut();
            let rc = FwpmLayerCreateEnumHandle0(self.engine, &template, &mut eh);
            if rc != 0 {
                return Err(format!("layer list failed ({rc})"));
            }
            let mut layers: Vec<GUID> = LAYERS.to_vec();
            loop {
                let mut entries: *mut *mut FWPM_LAYER0 = std::ptr::null_mut();
                let mut n = 0u32;
                let rc = FwpmLayerEnum0(self.engine, eh, 256, &mut entries, &mut n);
                if rc != 0 || (n > 0 && entries.is_null()) {
                    if !entries.is_null() {
                        FwpmFreeMemory0(&mut entries as *mut _ as *mut _);
                    }
                    FwpmLayerDestroyEnumHandle0(self.engine, eh);
                    return Err(format!("layer list failed ({rc})"));
                }
                if n == 0 {
                    if !entries.is_null() {
                        FwpmFreeMemory0(&mut entries as *mut _ as *mut _);
                    }
                    break;
                }
                let slice = std::slice::from_raw_parts(entries, n as usize);
                for &l in slice {
                    let key = (*l).layerKey;
                    if !layers.iter().any(|x| guid_eq(x, &key)) {
                        layers.push(key);
                    }
                }
                FwpmFreeMemory0(&mut entries as *mut _ as *mut _);
                if n < 256 {
                    break;
                }
            }
            FwpmLayerDestroyEnumHandle0(self.engine, eh);
            Ok(layers)
        }
    }

    /// Remove every filter in our sublayer (startup hygiene and
    /// "remove all rules"). Only Airo's own filters can match.
    pub fn sweep(&self) -> Result<usize, String> {
        self.sweep_except(&[])
    }

    /// Remove our filters except those of the given paths. At
    /// startup this replaces "sweep everything, then re-add":
    /// blocked apps no longer get a moment of network access
    /// while Airo starts.
    pub fn sweep_except(&self, keep_paths: &[String]) -> Result<usize, String> {
        // Hash set of GUID bytes: the keep list is checked
        // against every enumerated filter on every retry, and a
        // linear scan made that quadratic in blocked apps.
        let keep: std::collections::HashSet<[u8; 16]> = keep_paths
            .iter()
            .flat_map(|p| (0..LAYERS.len()).map(move |i| guid_bytes(&filter_key(p, i))))
            .collect();
        unsafe {
            let template = FWPM_FILTER_ENUM_TEMPLATE0 {
                layerKey: std::mem::zeroed(),
                enumType: FWP_FILTER_ENUM_FULLY_CONTAINED,
                // Disabled filters included: the default
                // enumeration hides them, and a disabled stale
                // block of ours must not survive a sweep that
                // reads as proven (see core::policy).
                flags: SWEEP_ENUM_FLAGS,
                actionMask: u32::MAX,
                ..std::mem::zeroed()
            };
            // Enumerate per layer; the template cannot filter by
            // sublayer directly, so check each entry's sublayer.
            // Every layer Windows reports, not just the four ALE
            // layers Airo adds on: a filter of ours (planted, or
            // left by another build) on any other layer used to
            // survive a sweep that read as proven, and then held
            // the sublayer against deletion. A layer list that
            // cannot be read proves nothing, so the sweep fails
            // and callers keep the removals queued.
            let layers = self.all_layers()?;
            let mut removed = 0;
            let mut remaining_ours = 0usize;
            for layer in layers {
                let mut t = template;
                t.layerKey = layer;
                let mut eh: HANDLE = std::ptr::null_mut();
                let rc = FwpmFilterCreateEnumHandle0(self.engine, &t, &mut eh);
                if rc != 0 {
                    // A layer that cannot be listed proves
                    // nothing about its filters: report the
                    // sweep as failed so callers keep the
                    // removals queued instead of believing
                    // the apps are unblocked.
                    return Err(format!("filter list failed ({rc})"));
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
                    let rc = FwpmFilterEnum0(self.engine, eh, 256, &mut entries, &mut n);
                    if rc != 0 || (n > 0 && entries.is_null()) {
                        // Free on every path: the enum may
                        // allocate the buffer even when it
                        // then reports an error or zero
                        // entries, and both used to leak it.
                        if !entries.is_null() {
                            FwpmFreeMemory0(&mut entries as *mut _ as *mut _);
                        }
                        FwpmFilterDestroyEnumHandle0(self.engine, eh);
                        return Err(format!("filter list failed ({rc})"));
                    }
                    if n == 0 {
                        if !entries.is_null() {
                            FwpmFreeMemory0(&mut entries as *mut _ as *mut _);
                        }
                        break;
                    }
                    let slice = std::slice::from_raw_parts(entries, n as usize);
                    for &f in slice {
                        if guid_eq(&(*f).subLayerKey, &SUBLAYER) {
                            if keep.contains(&guid_bytes(&(*f).filterKey)) {
                                remaining_ours += 1;
                            } else {
                                keys.push((*f).filterKey);
                            }
                        }
                    }
                    FwpmFreeMemory0(&mut entries as *mut _ as *mut _);
                    if n < 256 {
                        break;
                    }
                }
                FwpmFilterDestroyEnumHandle0(self.engine, eh);
                for k in keys {
                    // Only ERROR_SUCCESS (or already-gone)
                    // proves a filter was removed; any other
                    // answer leaves an app blocked while the
                    // sweep read as done.
                    let rc = FwpmFilterDeleteByKey0(self.engine, &k);
                    if filter_delete_ok(rc) {
                        removed += 1;
                    } else {
                        return Err(format!("filter removal failed ({rc})"));
                    }
                }
            }
            if sublayer_removable(keep_paths.is_empty(), remaining_ours) {
                // Remove-all left the persistent sublayer
                // behind forever. It is empty by the
                // enumeration above, and no concurrent add
                // can race this: Wfp is not Send/Sync (raw
                // engine handle) and every caller runs on
                // the one control thread, so block() cannot
                // interleave. A refused delete is no longer
                // waved through: it means something still
                // references the sublayer — a filter the
                // enumeration did not show, planted since —
                // so the sweep has not proven the sublayer
                // empty and reports failure; callers keep the
                // removals queued and the retry owns it. The
                // next block() re-adds it via ensure_sublayer.
                let rc = FwpmSubLayerDeleteByKey0(self.engine, &SUBLAYER);
                if !sublayer_delete_ok(rc) {
                    return Err(format!("sublayer removal refused ({rc})"));
                }
            }
            Ok(removed)
        }
    }
}

/// The sublayer may go only when a remove-all (nothing
/// kept) enumeration proved no filter of ours remains.
fn sublayer_removable(keep_empty: bool, remaining_ours: usize) -> bool {
    keep_empty && remaining_ours == 0
}

/// Whether a filter delete proved the filter gone:
/// success, or already absent. Anything else leaves a
/// block (or a partial block) in Windows.
fn filter_delete_ok(rc: u32) -> bool {
    rc == 0 || rc == FWP_E_FILTER_NOT_FOUND
}

/// A block failure's message, with a refused cleanup
/// delete named in it: the filters this call added may
/// still be in Windows, and the retry queue (which owns
/// the rule either way) must not read the failure as
/// "nothing was left behind".
fn cleanup_msg(base: String, cleanup: Option<u32>) -> String {
    match cleanup {
        Some(rc) => format!(
            "{base}; removing the filters just added also failed ({rc}), so a partial block may remain until the retry"
        ),
        None => base,
    }
}

/// Whether a sublayer delete proved the sublayer gone:
/// success, or already absent. Any refusal (still
/// referenced, engine error) fails the sweep that asked.
fn sublayer_delete_ok(rc: u32) -> bool {
    rc == 0 || rc == FWP_E_SUBLAYER_NOT_FOUND as u32
}

enum BlockFailure {
    Msg(String),
    /// Pre-existing filters in our sublayer that do not prove
    /// this block; the caller deletes exactly these and retries.
    Stale(Vec<GUID>),
}

/// The one condition a block filter must carry: ALE app-id,
/// equal match, byte-blob value identical to the app-id Windows
/// resolves for the path right now.
unsafe fn condition_exact(filter: &FWPM_FILTER0, appid: *mut FWP_BYTE_BLOB) -> bool {
    if filter.numFilterConditions != 1 || filter.filterCondition.is_null() || appid.is_null() {
        return false;
    }
    let cond = &*filter.filterCondition;
    if !guid_eq(&cond.fieldKey, &FWPM_CONDITION_ALE_APP_ID)
        || cond.matchType != FWP_MATCH_EQUAL
        || cond.conditionValue.r#type != FWP_BYTE_BLOB_TYPE
    {
        return false;
    }
    let blob = cond.conditionValue.Anonymous.byteBlob;
    if blob.is_null() || (*blob).size != (*appid).size {
        return false;
    }
    if (*blob).size == 0 {
        return true;
    }
    if (*blob).data.is_null() || (*appid).data.is_null() {
        return false;
    }
    std::slice::from_raw_parts((*blob).data, (*blob).size as usize)
        == std::slice::from_raw_parts((*appid).data, (*appid).size as usize)
}

fn guid_eq(a: &GUID, b: &GUID) -> bool {
    a.data1 == b.data1 && a.data2 == b.data2 && a.data3 == b.data3 && a.data4 == b.data4
}

/// A GUID as hashable bytes (GUID itself has no Hash impl).
fn guid_bytes(g: &GUID) -> [u8; 16] {
    let mut b = [0u8; 16];
    b[0..4].copy_from_slice(&g.data1.to_le_bytes());
    b[4..6].copy_from_slice(&g.data2.to_le_bytes());
    b[6..8].copy_from_slice(&g.data3.to_le_bytes());
    b[8..16].copy_from_slice(&g.data4);
    b
}

impl Drop for Wfp {
    fn drop(&mut self) {
        unsafe { FwpmEngineClose0(self.engine) };
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sublayer_drift_is_not_adopted() {
        assert!(sublayer_exact(
            FWPM_SUBLAYER_FLAG_PERSISTENT,
            SUBLAYER_WEIGHT
        ));
        // Non-persistent, extra flags, or another weight: drift.
        assert!(!sublayer_exact(0, SUBLAYER_WEIGHT));
        assert!(!sublayer_exact(
            FWPM_SUBLAYER_FLAG_PERSISTENT | 2,
            SUBLAYER_WEIGHT
        ));
        assert!(!sublayer_exact(FWPM_SUBLAYER_FLAG_PERSISTENT, 0));
        assert!(!sublayer_exact(FWPM_SUBLAYER_FLAG_PERSISTENT, 0xffff));
    }

    #[test]
    fn filter_weight_and_flags_are_part_of_exact() {
        assert!(filter_shape_exact(
            FWPM_FILTER_FLAG_PERSISTENT,
            FWP_UINT64,
            Some(FILTER_WEIGHT)
        ));
        // Low weight, missing weight, wrong weight type.
        assert!(!filter_shape_exact(
            FWPM_FILTER_FLAG_PERSISTENT,
            FWP_UINT64,
            Some(1)
        ));
        assert!(!filter_shape_exact(
            FWPM_FILTER_FLAG_PERSISTENT,
            FWP_UINT64,
            None
        ));
        assert!(!filter_shape_exact(
            FWPM_FILTER_FLAG_PERSISTENT,
            FWP_UINT64 + 1,
            Some(FILTER_WEIGHT)
        ));
        // Extra flags (disabled, boottime) or none at all.
        assert!(!filter_shape_exact(
            FWPM_FILTER_FLAG_PERSISTENT | FWPM_FILTER_FLAG_DISABLED,
            FWP_UINT64,
            Some(FILTER_WEIGHT)
        ));
        assert!(!filter_shape_exact(0, FWP_UINT64, Some(FILTER_WEIGHT)));
    }

    #[test]
    fn a_refused_sublayer_delete_fails_the_sweep() {
        assert!(sublayer_delete_ok(0));
        assert!(sublayer_delete_ok(FWP_E_SUBLAYER_NOT_FOUND as u32));
        assert!(!sublayer_delete_ok(5));
        assert!(!sublayer_delete_ok(FWP_E_ALREADY_EXISTS as u32));
    }

    #[test]
    fn partial_block_cleanup_refusal_is_reported() {
        assert!(filter_delete_ok(0));
        assert!(filter_delete_ok(FWP_E_FILTER_NOT_FOUND));
        assert!(!filter_delete_ok(5));
        // Clean cleanup: the base failure stands alone.
        assert_eq!(
            cleanup_msg("read-back failed (5)".into(), None),
            "read-back failed (5)"
        );
        // Refused cleanup: named, with its code, so a
        // partial block left in Windows is never reported
        // as a clean failure.
        let msg = cleanup_msg("read-back failed (5)".into(), Some(87));
        assert!(msg.starts_with("read-back failed (5);"), "{msg}");
        assert!(msg.contains("(87)"), "{msg}");
        assert!(msg.contains("partial block may remain"), "{msg}");
    }

    #[test]
    fn sublayer_removed_only_when_proven_empty() {
        assert!(sublayer_removable(true, 0));
        assert!(!sublayer_removable(true, 1));
        assert!(!sublayer_removable(false, 0));
        assert!(!sublayer_removable(false, 4));
    }

    #[test]
    fn guid_bytes_match_guid_equality_exactly() {
        // Same path + layer: same key, same bytes (the sweep
        // keep set must recognise its own filters).
        let a = filter_key("c:\\a.exe", 0);
        let b = filter_key("c:\\a.exe", 0);
        assert!(guid_eq(&a, &b));
        // Case never mints a second key for the same app.
        assert!(guid_eq(&a, &filter_key("C:\\A.EXE", 0)));
        assert_eq!(guid_bytes(&a), guid_bytes(&b));
        // Another layer or another path: different bytes, so a
        // keep entry never shields a filter it does not name.
        for other in [
            filter_key("c:\\a.exe", 1),
            filter_key("c:\\a.exe", 3),
            filter_key("c:\\b.exe", 0),
        ] {
            assert!(!guid_eq(&a, &other));
            assert_ne!(guid_bytes(&a), guid_bytes(&other));
        }
        // Every field lands in the bytes: flipping any one
        // changes them.
        let base = GUID {
            data1: 1,
            data2: 2,
            data3: 3,
            data4: [4; 8],
        };
        for flipped in [
            GUID { data1: 9, ..base },
            GUID { data2: 9, ..base },
            GUID { data3: 9, ..base },
            GUID {
                data4: [9; 8],
                ..base
            },
        ] {
            assert_ne!(guid_bytes(&base), guid_bytes(&flipped));
        }
    }
}
