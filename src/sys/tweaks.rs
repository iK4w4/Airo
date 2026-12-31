//! Game Boost: five reversible system tweaks. Every change is
//! snapshotted first, applied, read back from Windows, and
//! rolled back to the exact original on any mismatch. Snapshots
//! persist, so even a crash restores on the next launch.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use windows_sys::core::GUID;
use windows_sys::Win32::System::Power::*;
use windows_sys::Win32::System::Registry::{HKEY_CURRENT_USER, HKEY_LOCAL_MACHINE};

use crate::model::{TweakId, TweakPhase, TweakRow, TWEAK_IDS};
use crate::sys::reg::{self, Snapshot, Val};

use super::persist::Store;

const HIGH_PERF: GUID = GUID {
    data1: 0x8c5e7fda,
    data2: 0xe8bf,
    data3: 0x4a96,
    data4: [0x9a, 0x85, 0xa6, 0xe2, 0x3a, 0x8c, 0x63, 0x5c],
};

/// Balanced: where restore lands when the recorded original
/// scheme no longer exists, instead of stranding the PC on
/// High performance with the record kept forever.
const BALANCED: GUID = GUID {
    data1: 0x381b4222,
    data2: 0xf694,
    data3: 0x41f0,
    data4: [0x96, 0x85, 0xff, 0x5b, 0xb2, 0x60, 0xdf, 0x2e],
};

// Named in core::config, beside the restore-point reader that
// only honours lines in the shape these tweaks record.
use crate::core::config::{DVR_KEY, DVR_KEY2};

pub struct Tweaks {
    store: Arc<Store>,
    /// The app's shutdown seal: once the install/relaunch
    /// decision is made, this copy writes no restore points
    /// and applies/restores nothing more — a wedged restore
    /// finishing late must not overwrite the new copy's
    /// heal or undo a tweak it just re-applied.
    sealed: Arc<AtomicBool>,
    snaps: HashMap<TweakId, Vec<Snapshot>>,
    plan_orig: Option<Vec<u8>>,
    plan_dup: Option<Vec<u8>>,
    /// pid -> (create time, original class)
    priority_orig: HashMap<u32, (u64, u32)>,
    pub rows: Vec<TweakRow>,
    /// A copy of `rows` readers can take without waiting on a
    /// tweak in progress (an adapter restart holds the Tweaks
    /// lock for seconds; the UI and sampler must never block).
    pub shared_rows: Arc<std::sync::Mutex<Vec<TweakRow>>>,
    /// Restore-point lines this build could not parse, kept
    /// verbatim so healing the rest never erases them.
    kept_lines: Vec<String>,
    /// A restore-point copy existed but could not be read:
    /// persist must not replace or delete it this run.
    restore_blocked: bool,
    /// Unreadable restore-point lines past the kept cap were
    /// dropped at load: persist must not rewrite the file
    /// without them, so saves (and therefore applies) block
    /// this run and the file stays exactly as found.
    kept_overflow: bool,
}

fn guid_bytes(g: &GUID) -> Vec<u8> {
    let mut v = g.data1.to_le_bytes().to_vec();
    v.extend(g.data2.to_le_bytes());
    v.extend(g.data3.to_le_bytes());
    v.extend(g.data4);
    v
}

fn guid_from(b: &[u8]) -> Option<GUID> {
    if b.len() != 16 {
        return None;
    }
    Some(GUID {
        data1: u32::from_le_bytes(b[0..4].try_into().unwrap()),
        data2: u16::from_le_bytes(b[4..6].try_into().unwrap()),
        data3: u16::from_le_bytes(b[6..8].try_into().unwrap()),
        data4: b[8..16].try_into().unwrap(),
    })
}

/// A scheme's friendly name, or None when the scheme does
/// not exist (or its name cannot be read). Compared exact:
/// Airo's duplicate carries its own stamped name (see
/// core::config::airo_plan_name), never High performance's.
fn scheme_friendly_name(g: &GUID) -> Option<String> {
    unsafe {
        let mut buf = vec![0u8; 1_024];
        let mut len = buf.len() as u32;
        let mut rc = PowerReadFriendlyName(
            std::ptr::null_mut(),
            g,
            std::ptr::null(),
            std::ptr::null(),
            buf.as_mut_ptr(),
            &mut len,
        );
        if rc == 234 && len > buf.len() as u32 && len <= 8_192 {
            // ERROR_MORE_DATA: len is the size needed.
            buf = vec![0u8; len as usize];
            rc = PowerReadFriendlyName(
                std::ptr::null_mut(),
                g,
                std::ptr::null(),
                std::ptr::null(),
                buf.as_mut_ptr(),
                &mut len,
            );
        }
        if rc != 0 {
            return None;
        }
        buf.truncate(len as usize);
        let units: Vec<u16> = buf
            .as_chunks::<2>()
            .0
            .iter()
            .map(|c| u16::from_le_bytes(*c))
            .collect();
        Some(super::from_wide(&units))
    }
}

/// Stamp `name` on a scheme Airo just created, proven by
/// read-back. A duplicate that cannot be stamped is not
/// used: restore could never prove it Airo's, so it would
/// leak undeletable.
fn stamp_scheme_name(g: &GUID, name: &str) -> bool {
    let wide_name = super::wide(name);
    let bytes: Vec<u8> = wide_name.iter().flat_map(|u| u.to_le_bytes()).collect();
    let rc = unsafe {
        PowerWriteFriendlyName(
            std::ptr::null_mut(),
            g,
            std::ptr::null(),
            std::ptr::null(),
            bytes.as_ptr(),
            bytes.len() as u32,
        )
    };
    rc == 0 && scheme_friendly_name(g).as_deref() == Some(name)
}

/// Whether a scheme exists, by enumeration: Some(false) is
/// proven gone (the recorded original was deleted), None
/// is "could not tell" and must not be treated as gone.
fn scheme_exists(g: &GUID) -> Option<bool> {
    let want = guid_bytes(g);
    let mut index = 0u32;
    loop {
        let mut buf = [0u8; 16];
        let mut len = buf.len() as u32;
        let rc = unsafe {
            PowerEnumerate(
                std::ptr::null_mut(),
                std::ptr::null(),
                std::ptr::null(),
                ACCESS_SCHEME,
                index,
                buf.as_mut_ptr(),
                &mut len,
            )
        };
        match rc {
            0 => {
                if len == 16 && buf[..] == want[..] {
                    return Some(true);
                }
                index += 1;
                // Schemes are a handful; a runaway index is
                // an enumeration that never ends, not proof.
                if index > 4_096 {
                    return None;
                }
            }
            // ERROR_NO_MORE_ITEMS: the list is complete.
            259 => return Some(false),
            _ => return None,
        }
    }
}

/// Whether a duplicate's record may be dropped after a
/// delete attempt: the delete succeeded, or enumeration
/// proves the scheme gone anyway. A refused delete with
/// the scheme still there (or unprovable) keeps the
/// record, so heal retries and apply reuses instead of
/// the scheme leaking with no record at all.
fn dup_record_cleared(delete_rc: u32, exists_after: Option<bool>) -> bool {
    delete_rc == 0 || exists_after == Some(false)
}

/// Delete a scheme Airo created, proven: (record may be
/// dropped, raw result). The fresh-duplicate failure
/// paths used to delete unchecked and drop the record
/// either way, leaking the scheme undeletable-by-record
/// whenever the delete was refused.
fn delete_dup(g: &GUID) -> (bool, u32) {
    let rc = unsafe { PowerDeleteScheme(std::ptr::null_mut(), g) };
    let exists_after = if rc == 0 { None } else { scheme_exists(g) };
    (dup_record_cleared(rc, exists_after), rc)
}

/// The active scheme's GUID bytes, or None when Windows
/// will not say.
fn active_scheme() -> Option<Vec<u8>> {
    unsafe {
        let mut now: *mut GUID = std::ptr::null_mut();
        if PowerGetActiveScheme(std::ptr::null_mut(), &mut now) != 0 || now.is_null() {
            if !now.is_null() {
                windows_sys::Win32::Foundation::LocalFree(now as *mut _);
            }
            return None;
        }
        let bytes = guid_bytes(&*now);
        windows_sys::Win32::Foundation::LocalFree(now as *mut _);
        Some(bytes)
    }
}

/// The current priority class of the process created at
/// `created`, verified on the opened handle so a recycled
/// pid answers None instead of a stranger's class. Read
/// before any set, so the restore intent can be persisted
/// before the class changes.
fn priority_class(pid: u32, created: u64) -> Option<u32> {
    use windows_sys::Win32::Foundation::{CloseHandle, FILETIME};
    use windows_sys::Win32::System::Threading::{
        GetPriorityClass, GetProcessTimes, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION,
    };
    unsafe {
        let h = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
        if h.is_null() {
            return None;
        }
        let mut c: FILETIME = std::mem::zeroed();
        let mut e: FILETIME = std::mem::zeroed();
        let mut k: FILETIME = std::mem::zeroed();
        let mut u: FILETIME = std::mem::zeroed();
        let times_ok = GetProcessTimes(h, &mut c, &mut e, &mut k, &mut u) != 0;
        let actual = ((c.dwHighDateTime as u64) << 32) | c.dwLowDateTime as u64;
        let class = if times_ok && actual == created {
            GetPriorityClass(h)
        } else {
            0
        };
        CloseHandle(h);
        if class == 0 {
            None
        } else {
            Some(class)
        }
    }
}

impl Tweaks {
    pub fn new(store: Arc<Store>, sealed: Arc<AtomicBool>) -> Self {
        let rows: Vec<TweakRow> = TWEAK_IDS
            .iter()
            .map(|&id| TweakRow {
                id,
                phase: TweakPhase::Off,
                detail: String::new(),
            })
            .collect();
        let mut t = Self {
            shared_rows: Arc::new(std::sync::Mutex::new(rows.clone())),
            store,
            sealed,
            snaps: HashMap::new(),
            plan_orig: None,
            plan_dup: None,
            priority_orig: HashMap::new(),
            kept_lines: Vec::new(),
            restore_blocked: false,
            kept_overflow: false,
            rows,
        };
        t.load_and_heal();
        t
    }

    fn publish(&self) {
        *super::lock(&self.shared_rows) = self.rows.clone();
    }

    fn row(&mut self, id: TweakId) -> &mut TweakRow {
        self.rows.iter_mut().find(|r| r.id == id).unwrap()
    }

    pub fn phase(&self, id: TweakId) -> TweakPhase {
        self.rows
            .iter()
            .find(|r| r.id == id)
            .map(|r| r.phase)
            .unwrap_or(TweakPhase::Off)
    }

    /// A snapshot file at startup means a previous run ended
    /// with tweaks applied: restore everything before anything
    /// else touches the system.
    fn load_and_heal(&mut self) {
        let (text, blocked) = self.store.read_anywhere_state("airo-tweaks.bak");
        self.restore_blocked = blocked;
        if blocked {
            self.store.log_line(
                "a tweak restore-point file could not be read; it was left untouched this run",
            );
        }
        let text = match text {
            Some(t) => t,
            None => return,
        };
        let mut any = false;
        let mut snap_count = 0usize;
        let mut plan_seen = false;
        let mut dropped_kept = 0usize;
        // Driver-property classification per adapter key,
        // read once: asking the registry again for every
        // snapshot line multiplied the work by the line count.
        let mut param_cache: HashMap<String, Vec<(String, bool, bool, String)>> = HashMap::new();
        for line in text.lines() {
            let mut recognised = false;
            if line
                .strip_prefix("seq ")
                .is_some_and(|n| n.parse::<u64>().is_ok())
            {
                // Persist's freshness stamp (normally stripped
                // before this text is handed over): recognised
                // and dropped, the next save stamps a fresh one.
                continue;
            }
            if let Some(mut s) = Snapshot::parse(line) {
                if let Some(id) = id_for_snap(&s, &mut param_cache) {
                    // Heal under the canonical predefined root,
                    // whatever form the file recorded it in.
                    s.root = match id {
                        TweakId::GameDvr => HKEY_CURRENT_USER as usize,
                        _ => HKEY_LOCAL_MACHINE as usize,
                    };
                    // An adapter instance that does not exist
                    // is not healed: restoring into it would
                    // create the key. The line is kept verbatim.
                    let instance_gone =
                        id != TweakId::GameDvr && !reg::key_exists(HKEY_LOCAL_MACHINE, &s.key);
                    if !instance_gone {
                        let entry = self.snaps.entry(id).or_default();
                        // Conflicting duplicates for one target
                        // heal once, last line wins; past the
                        // cap, lines are kept verbatim.
                        if let Some(at) = entry
                            .iter()
                            .position(|e| e.key == s.key && e.name == s.name)
                        {
                            entry[at] = s;
                            any = true;
                            recognised = true;
                        } else if snap_count < crate::core::config::MAX_RESTORE_SNAPS {
                            entry.push(s);
                            snap_count += 1;
                            any = true;
                            recognised = true;
                        }
                    }
                }
            } else if line.starts_with("plan ") {
                // Exact shape, validated GUIDs: a planted line
                // must not switch to or delete a scheme Airo
                // never created. Invalid or second plan lines
                // are kept verbatim, never healed.
                let tok: Vec<&str> = line.split(' ').collect();
                if tok.len() == 3 && !plan_seen {
                    let orig = if tok[1] == "-" {
                        Some(None)
                    } else {
                        crate::core::codec::dehex_bytes(tok[1]).map(Some)
                    };
                    let dup = if tok[2].is_empty() {
                        Some(None)
                    } else {
                        crate::core::codec::dehex_bytes(tok[2]).map(Some)
                    };
                    if let (Some(orig), Some(dup)) = (orig, dup) {
                        if crate::core::config::plan_record_ok(orig.as_deref(), dup.as_deref()) {
                            self.plan_orig = orig;
                            self.plan_dup = dup;
                            plan_seen = true;
                            any = true;
                            recognised = true;
                        }
                    }
                }
            } else if line.starts_with("prio ") {
                // Exact shape, a real process, and a class
                // Airo could have recorded — never REALTIME.
                // Invalid, duplicate or over-cap lines are
                // kept verbatim, never healed.
                let tok: Vec<&str> = line.split(' ').collect();
                if tok.len() == 4 {
                    if let (Ok(p), Ok(c), Ok(cl)) = (
                        tok[1].parse::<u32>(),
                        tok[2].parse::<u64>(),
                        tok[3].parse::<u32>(),
                    ) {
                        if c != 0
                            && crate::core::config::prio_record_ok(p, cl)
                            && !self.priority_orig.contains_key(&p)
                            && self.priority_orig.len() < crate::core::config::MAX_PRIO_RECORDS
                        {
                            self.priority_orig.insert(p, (c, cl));
                            any = true;
                            recognised = true;
                        }
                    }
                }
            }
            if !recognised && !line.trim().is_empty() {
                if self.kept_lines.len() < crate::core::config::MAX_KEPT_LINES {
                    self.kept_lines.push(line.to_string());
                } else {
                    dropped_kept += 1;
                }
            }
        }
        if crate::core::config::kept_overflow_blocks_save(dropped_kept) {
            // The dropped lines would be erased by the next
            // persist rewriting the file without them. Block
            // saves this run instead: recognised points still
            // heal below, the file stays exactly as found,
            // and no tweak applies on top of a record Airo
            // cannot fully preserve.
            self.kept_overflow = true;
            self.store.log_line(&format!(
                "{dropped_kept} unreadable tweak restore-point lines past the cap; the file was left untouched and tweaks are blocked this run"
            ));
        }
        if !self.kept_lines.is_empty() {
            self.store
                .log_line("some tweak restore-point lines could not be read; kept as they were");
        }
        if any {
            // restore() itself restarts every adapter its
            // snapshots belong to and puts the restore points
            // back when that restart fails. A second restart
            // pass here only disconnected the adapter again;
            // worse, when restore's restart failed and this
            // one succeeded, the reinserted points stayed on
            // disk and the heal repeated at every launch.
            for id in TWEAK_IDS {
                let _ = self.restore(id, None);
            }
            self.persist();
            self.store
                .log_line("restored tweaks left applied by a previous run");
        }
    }

    /// Write the restore points; true only when the record
    /// is provably on disk afterwards (written now, already
    /// there byte-identical, or provably gone when there is
    /// nothing to record). Callers applying a tweak abort
    /// before the first write on false: a tweak applied with
    /// no way back is worse than a tweak refused.
    fn persist(&self) -> bool {
        if self.sealed.load(Ordering::Relaxed) {
            // Sealed: the restore points on disk belong to
            // the new copy's heal now. Refusing also aborts
            // a late apply before its first write.
            return false;
        }
        if self.restore_blocked {
            self.store
                .log_line("tweak restore points not saved: the existing file could not be read");
            return false;
        }
        if self.kept_overflow {
            self.store.log_line(
                "tweak restore points not saved: unreadable lines past the cap would be erased",
            );
            return false;
        }
        let mut out = String::new();
        for snaps in self.snaps.values() {
            for s in snaps {
                out.push_str(&s.serialize());
            }
        }
        if self.plan_orig.is_some() || self.plan_dup.is_some() {
            // The duplicate is recorded even after the original
            // is restored: a delete that failed must survive to
            // the next launch's heal, not vanish from the file.
            out.push_str(&format!(
                "plan {} {}\n",
                self.plan_orig
                    .as_ref()
                    .map(|o| crate::core::codec::hex_bytes(o))
                    .unwrap_or_else(|| "-".into()),
                self.plan_dup
                    .as_ref()
                    .map(|d| crate::core::codec::hex_bytes(d))
                    .unwrap_or_default()
            ));
        }
        for (&pid, &(created, class)) in &self.priority_orig {
            out.push_str(&format!("prio {pid} {created} {class}\n"));
        }
        let out = crate::core::config::with_kept_lines(&out, &self.kept_lines);
        if !crate::core::config::save_fits(out.len()) {
            self.store
                .log_line("tweak restore points too large to save safely");
            return false;
        }
        if out.is_empty() {
            self.store.remove_anywhere("airo-tweaks.bak");
            let (text, blocked) = self.store.read_anywhere_state("airo-tweaks.bak");
            return text.is_none() && !blocked;
        }
        match self.store.write_anywhere("airo-tweaks.bak", &out) {
            Ok(()) => true,
            Err(_) => {
                // The identical record may already be on disk
                // (a re-apply, a folder that turned read-only
                // after the snapshot landed): that is a way
                // back, and applying may proceed.
                let (text, _) = self.store.read_anywhere_state("airo-tweaks.bak");
                if text.as_deref() == Some(out.as_str()) {
                    true
                } else {
                    // Nowhere would take the restore points:
                    // say so in the log — silently losing them
                    // strands tweaks.
                    self.store
                        .log_line("could not save tweak restore points anywhere");
                    false
                }
            }
        }
    }

    pub fn set(&mut self, id: TweakId, on: bool, adapter_guid: Option<&str>) {
        if self.sealed.load(Ordering::Relaxed) {
            return;
        }
        self.row(id).phase = TweakPhase::Working;
        self.publish();
        let result = if on {
            self.apply(id, adapter_guid)
        } else {
            self.restore(id, adapter_guid)
        };
        match result {
            Ok(detail) => {
                let r = self.row(id);
                r.phase = if on { TweakPhase::On } else { TweakPhase::Off };
                r.detail = detail;
            }
            Err(e) => {
                let r = self.row(id);
                r.phase = TweakPhase::Failed;
                r.detail = e;
            }
        }
        self.publish();
        self.persist();
    }

    fn apply(&mut self, id: TweakId, adapter_guid: Option<&str>) -> Result<String, String> {
        match id {
            TweakId::NicPower | TweakId::IntMod => self.apply_nic(id, adapter_guid),
            TweakId::GameDvr => {
                let targets = [
                    (DVR_KEY, "GameDVR_Enabled"),
                    (DVR_KEY2, "AppCaptureEnabled"),
                ];
                let mut snaps = Vec::new();
                for (k, n) in targets {
                    snaps.push(reg::snapshot(HKEY_CURRENT_USER, k, n)?);
                }
                if snaps.iter().any(|s| !snap_healable(s)) {
                    return Err(
                        "the current Game DVR value cannot be restored safely, so the tweak was not applied"
                            .into(),
                    );
                }
                // Restore points hit disk BEFORE the first write:
                // a crash between write and persist used to strand
                // the tweak with no way back. Originals captured by
                // an earlier apply stay the originals. If the
                // snapshot cannot be saved, nothing is written.
                let fresh = !self.snaps.contains_key(&id);
                self.snaps.entry(id).or_insert_with(|| snaps.clone());
                if !self.persist() {
                    if fresh {
                        self.snaps.remove(&id);
                    }
                    return Err(
                        "could not save the restore point, so the tweak was not applied".into(),
                    );
                }
                for (k, n) in targets {
                    if let Err(e) = reg::write_verified(HKEY_CURRENT_USER, k, n, &Val::dword(0)) {
                        if rollback(&snaps) && fresh {
                            self.snaps.remove(&id);
                            self.persist();
                        }
                        return Err(e);
                    }
                }
                Ok("Recording off".into())
            }
            TweakId::PowerPlan => self.apply_plan(),
            TweakId::AppPriority => {
                // The priority intent is persisted per process
                // in sync_priority before each class is set;
                // if restore points cannot be saved at all,
                // say so now instead of reporting On.
                if self.persist() {
                    Ok("Boosted apps run high".into())
                } else {
                    Err("could not save the restore point, so the tweak was not applied".into())
                }
            }
        }
    }

    fn apply_nic(&mut self, id: TweakId, adapter_guid: Option<&str>) -> Result<String, String> {
        let guid = adapter_guid.ok_or("no default-route adapter found")?;
        let keys = super::nic::class_keys(guid);
        if keys.is_empty() {
            return Err("adapter driver key not found".into());
        }
        // Resolve the driver's own advanced properties by
        // meaning, from its Ndi\Params declarations — never by
        // one vendor's keyword. Keywords differ per driver
        // (Realtek alone uses both *EEE and EnableGreenEthernet);
        // the descriptions and option labels do not.
        let mut snaps = Vec::new();
        let mut writes: Vec<(String, String, Val)> = Vec::new();
        for key in &keys {
            if id == TweakId::NicPower {
                snaps.push(reg::snapshot(HKEY_LOCAL_MACHINE, key, "PnPCapabilities")?);
                writes.push((key.clone(), "PnPCapabilities".into(), Val::dword(24)));
            }
            for p in super::nic::params(key) {
                let hit = match id {
                    TweakId::NicPower => is_power_saving(&p),
                    TweakId::IntMod => is_moderation(&p),
                    _ => false,
                };
                if hit {
                    if let Some(off) = off_value(&p) {
                        let snap = reg::snapshot(HKEY_LOCAL_MACHINE, key, &p.name)?;
                        // An original whose kind contradicts
                        // the driver's declared type would be
                        // refused at heal, so the property is
                        // left exactly as it is instead of
                        // written with no way back.
                        let orig = snap.orig.as_ref().map(|v| (v.kind, v.bytes.len()));
                        if crate::core::config::adapter_kind_ok(&p.ptype, orig) {
                            snaps.push(snap);
                            writes.push((key.clone(), p.name.clone(), off));
                        }
                    }
                }
            }
        }
        if id == TweakId::IntMod && writes.is_empty() {
            return Err("this adapter does not offer interrupt moderation".into());
        }
        if snaps.iter().any(|s| !snap_healable(s)) {
            return Err(
                "an adapter value cannot be restored safely, so the tweak was not applied".into(),
            );
        }
        // Restore points on disk before the first write (see
        // GameDvr): the adapter restart takes seconds, and a
        // power cut inside it must still heal next launch. If
        // the snapshot cannot be saved, nothing is written.
        let fresh = !self.snaps.contains_key(&id);
        // Merge, never replace: a re-apply on a second adapter
        // must snapshot it too, or its values get written with
        // no restore point while the first adapter's record
        // covers the file.
        let mut added: Vec<(String, String)> = Vec::new();
        {
            let entry = self.snaps.entry(id).or_default();
            for s in &snaps {
                if !entry.iter().any(|e| e.key == s.key && e.name == s.name) {
                    added.push((s.key.clone(), s.name.clone()));
                    entry.push(s.clone());
                }
            }
        }
        if !self.persist() {
            if fresh {
                self.snaps.remove(&id);
            } else if let Some(entry) = self.snaps.get_mut(&id) {
                entry.retain(|e| !added.iter().any(|(k, n)| k == &e.key && n == &e.name));
            }
            return Err("could not save the restore point, so the tweak was not applied".into());
        }
        let fail = |t: &mut Self, e: String| -> String {
            if rollback(&snaps) && fresh {
                t.snaps.remove(&id);
                t.persist();
            }
            e
        };
        for (k, n, v) in &writes {
            if let Err(e) = super::nic::write(k, n, v) {
                return Err(fail(self, e));
            }
        }
        if let Err(e) = super::nic::restart(guid) {
            // A failed restart is not a clean rollback: the
            // disable may have landed and the enable failed
            // (adapter left disabled), or the driver may
            // already hold the tweaked values. Rolling the
            // registry back without restarting again could
            // erase the restore point over both. Restart
            // once more after the rollback, and only drop a
            // fresh restore point when the rollback and that
            // restart both prove clean — the settle-failure
            // path below follows the same rule.
            let clean = rollback(&snaps);
            match super::nic::restart(guid) {
                Ok(()) if clean && fresh => {
                    self.snaps.remove(&id);
                    self.persist();
                }
                Ok(()) => {}
                Err(re) => {
                    return Err(format!(
                        "{e}; rollback restart also failed: {re}; restore point kept"
                    ));
                }
            }
            return Err(e);
        }
        // Drivers can rewrite properties at init: settle, verify,
        // rewrite if needed, and verify after the last rewrite
        // too — rolling back on a rewrite that had actually
        // landed tore down a working tweak.
        std::thread::sleep(std::time::Duration::from_millis(500));
        let bad: std::cell::RefCell<Vec<(String, String, Val)>> =
            std::cell::RefCell::new(Vec::new());
        let settled = crate::core::config::settle_verified(
            || {
                let mut bad = bad.borrow_mut();
                bad.clear();
                for (k, n, v) in &writes {
                    if super::nic::read(k, n).as_ref() != Some(v) {
                        bad.push((k.clone(), n.clone(), v.clone()));
                    }
                }
                bad.is_empty()
            },
            || {
                for (k, n, v) in bad.borrow().iter() {
                    let _ = super::nic::write(k, n, v);
                }
            },
            || std::thread::sleep(std::time::Duration::from_millis(400)),
        );
        if settled {
            return Ok(if id == TweakId::NicPower {
                "Adapter never sleeps".into()
            } else {
                "Interrupts reported at once".into()
            });
        }
        // Same rule as the restart-failure path above: a
        // fresh restore point drops only when the rollback
        // AND its restart both prove clean. Dropping it on
        // registry rollback alone left a failed restart
        // (adapter disabled, or still holding tweaked driver
        // state) with no record for next-launch healing.
        let clean = rollback(&snaps);
        match super::nic::restart(guid) {
            Ok(()) if clean && fresh => {
                self.snaps.remove(&id);
                self.persist();
            }
            Ok(()) => {}
            Err(re) => {
                return Err(format!(
                    "the driver rewrote the setting; rollback restart also failed: {re}; restore point kept"
                ));
            }
        }
        Err("the driver rewrote the setting".into())
    }

    fn apply_plan(&mut self) -> Result<String, String> {
        unsafe {
            let cur_bytes = active_scheme().ok_or("cannot read the active power plan")?;
            // First capture wins: a re-apply while the tweak
            // is already on must not overwrite the true
            // original with the plan Airo itself set — the
            // restore would strand the PC on High Performance
            // while reporting success.
            let captured_now = self.plan_orig.is_none();
            // Re-apply while already on (double click): the
            // active plan is already ours; switching to the
            // stock scheme and verifying against the duplicate
            // used to tear the working tweak down.
            if !captured_now
                && (Some(&cur_bytes) == self.plan_dup.as_ref()
                    || cur_bytes == guid_bytes(&HIGH_PERF))
            {
                return Ok("High performance plan".into());
            }
            if captured_now {
                self.plan_orig = Some(cur_bytes);
            }
            // The restore point is on disk before the switch, so
            // a crash mid-apply still heals next launch. If it
            // cannot be saved, the plan is not switched.
            if !self.persist() {
                if captured_now {
                    self.plan_orig = None;
                }
                return Err(
                    "could not save the restore point, so the tweak was not applied".into(),
                );
            }
            // A failed apply that never switched plans drops
            // only an original captured by this call; a true
            // original from an earlier apply stays.
            let abandon = |t: &mut Self| {
                if captured_now {
                    t.plan_orig = None;
                    t.persist();
                }
            };
            let want: Vec<u8>;
            if PowerSetActiveScheme(std::ptr::null_mut(), &HIGH_PERF) == 0 {
                want = guid_bytes(&HIGH_PERF);
            } else if let Some(d) = self.plan_dup.clone() {
                // Stock scheme unavailable and a duplicate is
                // already on record (retained because its
                // delete failed or it could not be proven
                // Airo's): reuse it, never overwrite its
                // record with a second duplicate and leak the
                // first. Reuse needs the scheme to still be a
                // High performance copy — Airo's stamped name,
                // or the inherited name a legacy duplicate
                // carries (switching to that is safe; deleting
                // it still is not, see restore_plan). Anything
                // else is not switched to and not overwritten.
                let Some(g) = guid_from(&d) else {
                    self.plan_dup = None;
                    return self.apply_plan_fresh_dup(captured_now);
                };
                if scheme_exists(&g) == Some(false) {
                    // Proven gone: the record is spent, a fresh
                    // duplicate may take its place.
                    self.plan_dup = None;
                    return self.apply_plan_fresh_dup(captured_now);
                }
                let name = scheme_friendly_name(&g);
                let reusable = name.as_deref().is_some_and(|n| {
                    crate::core::config::plan_dup_name_ok(&d, n)
                        || scheme_friendly_name(&HIGH_PERF).as_deref() == Some(n)
                });
                if !reusable {
                    abandon(self);
                    return Err(
                        "the recorded duplicate power plan could not be proven Airo's, so the tweak was not applied"
                            .into(),
                    );
                }
                let rc = PowerSetActiveScheme(std::ptr::null_mut(), &g);
                if rc != 0 {
                    abandon(self);
                    return Err(format!("cannot switch plan ({rc})"));
                }
                want = d;
            } else {
                return self.apply_plan_fresh_dup(captured_now);
            }
            // Verify what Windows actually has, against the
            // scheme this call switched to — a retained
            // duplicate on record is not the target when the
            // stock scheme took the switch.
            if active_scheme().as_ref() != Some(&want) {
                let _ = self.restore_plan();
                return Err("plan read-back differs".into());
            }
            Ok("High performance plan".into())
        }
    }

    /// Duplicate High performance, stamp it with Airo's own
    /// name, record it, switch to it, verify. Only reached
    /// with no usable duplicate already on record.
    fn apply_plan_fresh_dup(&mut self, captured_now: bool) -> Result<String, String> {
        unsafe {
            let mut dup: *mut GUID = std::ptr::null_mut();
            let rc = PowerDuplicateScheme(std::ptr::null_mut(), &HIGH_PERF, &mut dup);
            if rc != 0 || dup.is_null() {
                if captured_now {
                    self.plan_orig = None;
                    self.persist();
                }
                return Err(format!("high performance plan unavailable ({rc})"));
            }
            let dup_bytes = guid_bytes(&*dup);
            self.plan_dup = Some(dup_bytes.clone());
            if !self.persist() {
                // The duplicate exists but its record does
                // not: delete the scheme just made rather
                // than switch to one heal cannot clean up.
                // Only a proven delete drops the record; a
                // refused one keeps it in memory (and the
                // persist below retries the save), so the
                // scheme is never leaked recordless.
                if delete_dup(&*dup).0 {
                    self.plan_dup = None;
                }
                if captured_now {
                    self.plan_orig = None;
                }
                self.persist();
                windows_sys::Win32::Foundation::LocalFree(dup as *mut _);
                return Err(
                    "could not save the restore point, so the tweak was not applied".into(),
                );
            }
            // Stamp Airo's unique name before switching: a
            // duplicate carrying only the inherited High
            // performance name can never be proven Airo's at
            // restore (the user's own copy carries it too),
            // so one that cannot be stamped is deleted again
            // instead of leaked undeletable.
            let stamped = crate::core::config::airo_plan_name(&dup_bytes)
                .is_some_and(|name| stamp_scheme_name(&*dup, &name));
            if !stamped {
                // Proven delete only: a refused delete keeps
                // the record (persist below), so heal can
                // retry instead of the unstamped scheme
                // leaking with no record. It stays
                // unproven at restore, so it is kept, never
                // deleted blind — but at least it is known.
                if delete_dup(&*dup).0 {
                    self.plan_dup = None;
                }
                if captured_now {
                    self.plan_orig = None;
                }
                self.persist();
                windows_sys::Win32::Foundation::LocalFree(dup as *mut _);
                return Err("could not name the duplicate power plan".into());
            }
            let rc = PowerSetActiveScheme(std::ptr::null_mut(), dup);
            windows_sys::Win32::Foundation::LocalFree(dup as *mut _);
            if rc != 0 {
                // Delete the duplicate we just made; never
                // leak a scheme into Windows, and never drop
                // a true original captured by an earlier apply.
                // A refused delete keeps the record: apply
                // reuses the scheme next time instead of
                // making (and leaking) another.
                if let Some(g) = guid_from(&dup_bytes) {
                    if delete_dup(&g).0 {
                        self.plan_dup = None;
                    }
                }
                if captured_now {
                    self.plan_orig = None;
                }
                self.persist();
                return Err(format!("cannot switch plan ({rc})"));
            }
            if active_scheme().as_ref() != Some(&dup_bytes) {
                let _ = self.restore_plan();
                return Err("plan read-back differs".into());
            }
            Ok("High performance plan".into())
        }
    }

    /// Put the original plan back and prove it. The record is
    /// only dropped after Windows confirms the switch — an
    /// unchecked failure used to strand the PC on High
    /// Performance while the row read Off and the restore point
    /// was erased. An original that no longer exists lands on
    /// Balanced instead of stranding on High performance with
    /// a record that can never heal.
    fn restore_plan(&mut self) -> Result<(), String> {
        unsafe {
            if let Some(o) = self.plan_orig.clone() {
                let g = guid_from(&o).ok_or("saved power plan is unreadable")?;
                if scheme_exists(&g) == Some(false) {
                    let rc = PowerSetActiveScheme(std::ptr::null_mut(), &BALANCED);
                    if rc != 0 {
                        return Err(format!(
                            "the original power plan is gone and Balanced could not be set ({rc})"
                        ));
                    }
                    if active_scheme().as_ref() != Some(&guid_bytes(&BALANCED)) {
                        return Err("Balanced power plan did not read back".into());
                    }
                    self.store
                        .log_line("the original power plan no longer exists; switched to Balanced");
                    self.plan_orig = None;
                } else {
                    let rc = PowerSetActiveScheme(std::ptr::null_mut(), &g);
                    if rc != 0 {
                        return Err(format!("cannot restore the original power plan ({rc})"));
                    }
                    if active_scheme().as_ref() != Some(&o) {
                        return Err("original power plan did not read back".into());
                    }
                    self.plan_orig = None;
                }
            }
            // A duplicate still on record after this restore
            // (delete refused, or never proven Airo's) is not
            // a clean restore, however well the original
            // switch went: claiming Ok left the row Off and
            // shutdown reporting clean over a scheme Airo
            // created and still tracks. The record stays and
            // persists below either way; the error is what
            // keeps the claim honest.
            let mut dup_err: Option<String> = None;
            if let Some(d) = self.plan_dup.clone() {
                match guid_from(&d) {
                    None => self.plan_dup = None,
                    Some(g) => {
                        // Delete only a provable Airo duplicate:
                        // validated at load (never a built-in,
                        // never the original), not the active
                        // scheme, and carrying the exact unique
                        // name Airo stamped at creation. The
                        // inherited High performance name proves
                        // nothing — the user's own copy carries
                        // it — so a legacy duplicate (or any
                        // other name) is kept, never deleted,
                        // and stays on record.
                        if scheme_exists(&g) == Some(false) {
                            self.plan_dup = None;
                        } else {
                            let name = scheme_friendly_name(&g);
                            let proven = name
                                .as_deref()
                                .is_some_and(|n| crate::core::config::plan_dup_name_ok(&d, n));
                            // A proven duplicate can be the
                            // active plan with no original on
                            // record (switched to by hand after
                            // an earlier delete was refused).
                            // Restore could then never finish:
                            // Windows refuses to delete the
                            // active scheme, and there was no
                            // original to switch back to. Land
                            // on Balanced first, exactly as
                            // when the original is gone, then
                            // delete the duplicate below.
                            if proven
                                && self.plan_orig.is_none()
                                && active_scheme().as_ref() == Some(&d)
                            {
                                let rc = PowerSetActiveScheme(std::ptr::null_mut(), &BALANCED);
                                if rc != 0
                                    || active_scheme().as_ref() != Some(&guid_bytes(&BALANCED))
                                {
                                    dup_err = Some(format!(
                                        "the duplicate power plan is still the active plan and Balanced could not be set ({rc}); left in place"
                                    ));
                                } else {
                                    self.store.log_line(
                                        "the duplicate power plan was active with no original on record; switched to Balanced",
                                    );
                                }
                            }
                            if proven && active_scheme().as_ref() != Some(&d) {
                                let (cleared, rc) = delete_dup(&g);
                                if cleared {
                                    self.plan_dup = None;
                                } else {
                                    // A duplicate that will not delete
                                    // stays on record; heal retries
                                    // it next launch and apply reuses
                                    // it instead of making another.
                                    dup_err = Some(format!(
                                        "the duplicate power plan could not be removed ({rc}); it stays on record"
                                    ));
                                }
                            } else if proven {
                                // Proven Airo's but still the
                                // active plan: deleting the
                                // active scheme is refused by
                                // Windows anyway. Keep the more
                                // specific Balanced failure above
                                // when there is one.
                                if dup_err.is_none() {
                                    dup_err = Some(
                                        "the duplicate power plan is still the active plan; left in place"
                                            .into(),
                                    );
                                }
                            } else {
                                self.store.log_line(
                                    "recorded duplicate power plan could not be proven Airo's; left in place",
                                );
                                dup_err = Some(
                                    "the recorded duplicate power plan could not be proven Airo's; left in place"
                                        .into(),
                                );
                            }
                        }
                    }
                }
            }
            self.persist();
            match dup_err {
                Some(e) => Err(e),
                None => Ok(()),
            }
        }
    }

    fn restore(&mut self, id: TweakId, adapter_guid: Option<&str>) -> Result<String, String> {
        match id {
            TweakId::PowerPlan => {
                self.restore_plan()?;
                Ok("Original plan".into())
            }
            TweakId::AppPriority => {
                if self.restore_all_priority() {
                    Ok("Normal priority".into())
                } else {
                    Err("priority could not be restored for every app".into())
                }
            }
            TweakId::NicPower | TweakId::IntMod => {
                let snaps = self.snaps.remove(&id).unwrap_or_default();
                let mut first_err = None;
                for s in &snaps {
                    if let Err(e) = s.restore() {
                        first_err = first_err.or(Some(e));
                    }
                }
                // Restart the adapters the snapshots belong to,
                // not just the currently-default one: after an
                // adapter switch the passed GUID is the wrong
                // device and the original keeps the tweak in its
                // running driver.
                let mut guids: Vec<String> = Vec::new();
                // No snapshots means nothing was restored, so
                // restarting the passed adapter only drops
                // the connection for nothing (a toggle-off
                // after a cleanly failed apply reached here).
                if !snaps.is_empty() {
                    if let Some(g) = adapter_guid {
                        guids.push(g.to_string());
                    }
                }
                for s in &snaps {
                    if let Some(g) =
                        super::nic::read(&s.key, "NetCfgInstanceId").and_then(|v| v.as_sz())
                    {
                        if !guids.iter().any(|x| x.eq_ignore_ascii_case(&g)) {
                            guids.push(g);
                        }
                    }
                }
                let mut restart_err = None;
                for g in &guids {
                    if let Err(e) = super::nic::restart(g) {
                        restart_err = restart_err.or(Some(e));
                    }
                }
                if let Some(e) = restart_err {
                    // Registry is restored but the running driver
                    // still holds the tweak: that is not "Windows
                    // default", and the restore point stays for
                    // the next attempt.
                    self.snaps.insert(id, snaps);
                    return Err(format!("adapter restart failed: {e}"));
                }
                if !guids.is_empty() {
                    std::thread::sleep(std::time::Duration::from_millis(400));
                }
                // Verify the originals are back, rewriting
                // them when the driver rewrote at init — the
                // mirror of the apply settle. Restore used to
                // verify once and fail on a driver rewrite it
                // never tried to undo.
                let mut rewrite_err: Option<String> = None;
                let settled = crate::core::config::settle_verified(
                    || {
                        snaps.iter().all(|s| {
                            reg::read(s.root as _, &s.key, &s.name).ok().flatten() == s.orig
                        })
                    },
                    || {
                        for s in &snaps {
                            if let Err(e) = s.restore() {
                                if rewrite_err.is_none() {
                                    rewrite_err = Some(e);
                                }
                            }
                        }
                    },
                    || std::thread::sleep(std::time::Duration::from_millis(400)),
                );
                if !settled {
                    self.snaps.insert(id, snaps);
                    return Err("original value did not read back".into());
                }
                // A first write that failed but a rewrite that
                // landed and verified is a restore; only an
                // error nothing later overcame is reported.
                match first_err.filter(|_| rewrite_err.is_some()) {
                    Some(e) => {
                        self.snaps.insert(id, snaps);
                        Err(e)
                    }
                    None => Ok("Windows default".into()),
                }
            }
            TweakId::GameDvr => {
                let snaps = self.snaps.remove(&id).unwrap_or_default();
                let mut first_err = None;
                for s in &snaps {
                    if let Err(e) = s.restore() {
                        first_err = first_err.or(Some(e));
                    }
                }
                for s in &snaps {
                    let got = reg::read(s.root as _, &s.key, &s.name).ok().flatten();
                    if got != s.orig {
                        self.snaps.insert(id, snaps);
                        return Err("original value did not read back".into());
                    }
                }
                match first_err {
                    Some(e) => {
                        self.snaps.insert(id, snaps);
                        Err(e)
                    }
                    None => Ok("Windows default".into()),
                }
            }
        }
    }

    /// Keep boosted processes at high priority while the tweak
    /// is on; restore exactly when they unboost or it turns off.
    pub fn sync_priority(&mut self, on: bool, boosted: &[(u32, u64)]) {
        if self.sealed.load(Ordering::Relaxed) {
            return;
        }
        const HIGH: u32 = windows_sys::Win32::System::Threading::HIGH_PRIORITY_CLASS;
        const REALTIME: u32 = windows_sys::Win32::System::Threading::REALTIME_PRIORITY_CLASS;
        if !on {
            let changed = !self.priority_orig.is_empty();
            // Classes restored before the record is dropped
            // from disk: a crash between the two heals by
            // restoring the same classes again. A restore
            // that does not read back keeps its record (and
            // the persist below writes it back), so the next
            // sync or launch retries instead of stranding
            // the process high with no way back.
            self.restore_all_priority();
            if changed {
                self.persist();
            }
            return;
        }
        // New intent first: read each boosted process's class,
        // record it, and only set HIGH after the record is
        // provably on disk. Setting first and persisting after
        // stranded a boosted process at HIGH across a crash,
        // with no record of what it came from.
        let mut added: Vec<u32> = Vec::new();
        // Already-recorded boosted processes whose class is
        // no longer HIGH (a refused raise, or lowered since):
        // re-asserted below. Their records are already on
        // disk, so raising again needs no new persist.
        let mut reassert: Vec<u32> = Vec::new();
        let mut changed = false;
        for &(pid, created) in boosted {
            if let Some(&(c, _)) = self.priority_orig.get(&pid) {
                if c == created {
                    match priority_class(pid, created) {
                        Some(HIGH) | Some(REALTIME) => {}
                        Some(_) => reassert.push(pid),
                        None => {
                            // Gone or recycled despite the
                            // boosted list: the record names
                            // nobody now.
                            self.priority_orig.remove(&pid);
                            changed = true;
                        }
                    }
                    continue;
                }
                // The pid was recycled: the old record names a
                // dead process and must not be restored onto
                // this one.
                self.priority_orig.remove(&pid);
                changed = true;
            }
            if self.priority_orig.len() >= crate::core::config::MAX_PRIO_RECORDS {
                continue;
            }
            if let Some(old) = priority_class(pid, created) {
                // HIGH needs no record; REALTIME is left
                // exactly as it is — Airo never lowers it to
                // HIGH and never records a class heal would
                // refuse to restore.
                if old != HIGH && crate::core::config::prio_record_ok(pid, old) {
                    self.priority_orig.insert(pid, (created, old));
                    added.push(pid);
                }
            }
        }
        // Processes no longer boosted get their class back
        // before their record leaves the file. A restore
        // that does not read back on a process still there
        // keeps its record and retries next sync.
        let keep: std::collections::HashSet<u32> = boosted.iter().map(|&(p, _)| p).collect();
        let stale: Vec<u32> = self
            .priority_orig
            .keys()
            .copied()
            .filter(|p| !keep.contains(p))
            .collect();
        for pid in stale {
            if let Some(&(created, class)) = self.priority_orig.get(&pid) {
                let ok = super::proc::set_priority_class(pid, created, class);
                if !crate::core::config::prio_record_kept(
                    ok,
                    priority_class(pid, created).is_some(),
                ) {
                    self.priority_orig.remove(&pid);
                    changed = true;
                }
            }
        }
        let raise = |t: &Self, pid: u32| -> bool {
            match t.priority_orig.get(&pid) {
                Some(&(created, _)) => super::proc::set_priority_class(pid, created, HIGH),
                None => false,
            }
        };
        if added.is_empty() && !changed {
            for pid in reassert {
                raise(self, pid);
            }
            return;
        }
        if self.persist() {
            for pid in added {
                if !raise(self, pid) {
                    // Record stays; the next sync re-asserts.
                    self.store
                        .log_line("a boosted app could not be raised to high priority");
                }
            }
            for pid in reassert {
                raise(self, pid);
            }
        } else {
            // Intent not on disk: raise nothing new, and drop
            // the new records so a later sync retries from
            // the true current classes. Re-asserting an
            // already-recorded process is still safe: its
            // record reached disk on an earlier sync.
            for pid in added {
                self.priority_orig.remove(&pid);
            }
            self.store.log_line(
                "priority restore points could not be saved; boosted apps were not raised",
            );
            for pid in reassert {
                raise(self, pid);
            }
        }
    }

    /// Restore every recorded class, proven by read-back.
    /// True when no record remains: a failed restore on a
    /// process still there keeps its record for the next
    /// attempt instead of draining it into the void.
    fn restore_all_priority(&mut self) -> bool {
        let pids: Vec<u32> = self.priority_orig.keys().copied().collect();
        for pid in pids {
            if let Some(&(created, class)) = self.priority_orig.get(&pid) {
                let ok = super::proc::set_priority_class(pid, created, class);
                if !crate::core::config::prio_record_kept(
                    ok,
                    priority_class(pid, created).is_some(),
                ) {
                    self.priority_orig.remove(&pid);
                }
            }
        }
        self.priority_orig.is_empty()
    }

    /// Restore every tweak; returns one plain failure line
    /// per tweak that did not restore, so callers (shutdown,
    /// update install) can say exactly what is still applied
    /// instead of claiming a clean restore. Restore points
    /// for failures stay on disk and heal next launch.
    pub fn restore_everything(&mut self, adapter_guid: Option<&str>) -> Vec<String> {
        let mut failures = Vec::new();
        for id in TWEAK_IDS {
            if self.sealed.load(Ordering::Relaxed) {
                // Sealed mid-restore: stop here. Points for
                // what remains stay on disk (persist is
                // sealed too) and heal on the new copy.
                failures
                    .push("Game Boost (restore timed out; kept for the next launch)".to_string());
                break;
            }
            // A tweak whose restore failed earlier is still On
            // in Windows and still has its snapshot: restore it
            // too, or quitting would leave it applied forever.
            let pending = self.snaps.contains_key(&id)
                || self.phase(id) == TweakPhase::On
                || (id == TweakId::PowerPlan
                    && (self.plan_orig.is_some() || self.plan_dup.is_some()))
                || (id == TweakId::AppPriority && !self.priority_orig.is_empty());
            if pending {
                if let Err(e) = self.restore(id, adapter_guid) {
                    self.store
                        .log_line(&format!("tweak {} restore failed: {e}", id.label()));
                    failures.push(format!("{} ({e})", id.label()));
                }
            }
        }
        if !self.priority_orig.is_empty()
            && !failures
                .iter()
                .any(|f| f.starts_with(TweakId::AppPriority.label()))
            && !self.restore_all_priority()
        {
            failures.push(format!(
                "{} (priority could not be restored for every app)",
                TweakId::AppPriority.label()
            ));
        }
        for r in &mut self.rows {
            // A tweak whose restore failed is still applied:
            // its row must not read Off.
            let failed = failures.iter().any(|f| f.starts_with(r.id.label()));
            if !failed && (r.phase == TweakPhase::On || r.phase == TweakPhase::Failed) {
                r.phase = TweakPhase::Off;
                r.detail.clear();
            }
        }
        self.publish();
        self.persist();
        failures
    }
}

/// Restore snapshots and verify each original read back.
/// Returns true only when every value is provably back — the
/// caller keeps the restore points otherwise, so a failed
/// rollback is retried on quit and on next launch instead of
/// stranding the tweak with its record erased.
fn rollback(snaps: &[Snapshot]) -> bool {
    let mut clean = true;
    for s in snaps.iter().rev() {
        if s.restore().is_err() {
            clean = false;
        }
    }
    for s in snaps {
        if reg::read(s.root as _, &s.key, &s.name).ok().flatten() != s.orig {
            clean = false;
        }
    }
    clean
}

/// Which tweak a restore-point line belongs to. The shape is
/// judged in core::config (right root, right key, plain value
/// name); an adapter line must also name PnPCapabilities or a
/// property this driver declares for power saving or interrupt
/// moderation — the only values the tweak snapshots, with
/// the recorded kind tied to the driver's declared type. A line
/// naming anything else (the adapter's identity, its speed
/// setting) is kept verbatim by the caller and heals nothing:
/// the file sits where unelevated software can write it, and
/// the restore runs elevated.
fn id_for_snap(
    s: &Snapshot,
    param_cache: &mut HashMap<String, Vec<(String, bool, bool, String)>>,
) -> Option<TweakId> {
    let orig = s.orig.as_ref().map(|v| (v.kind, v.bytes.len()));
    let id = crate::core::config::restore_snap_tweak(s.root, &s.key, &s.name, orig)?;
    if id == TweakId::GameDvr || s.name == "PnPCapabilities" {
        return Some(id);
    }
    // The driver's declared properties for this adapter key,
    // classified once per key however many lines name it.
    let declared = param_cache.entry(s.key.clone()).or_insert_with(|| {
        super::nic::params(&s.key)
            .iter()
            .map(|p| {
                (
                    p.name.clone(),
                    is_moderation(p),
                    is_power_saving(p),
                    p.ptype.clone(),
                )
            })
            .collect()
    });
    let (_, moderation, power_saving, ptype) = declared.iter().find(|(n, _, _, _)| n == &s.name)?;
    // The recorded original's kind must match the type the
    // driver declares for this property, where it declares
    // one: the shape check alone let a planted line write a
    // DWORD into a declared enum string (or the reverse)
    // elevated. A mismatch is kept verbatim, never healed.
    if !crate::core::config::adapter_kind_ok(ptype, orig) {
        return None;
    }
    if *moderation {
        Some(TweakId::IntMod)
    } else if *power_saving {
        Some(TweakId::NicPower)
    } else {
        None
    }
}

/// Whether a snapshot taken live can be healed back by the
/// restore-point reader: same shape and type rules the
/// planted-file path enforces. An original that fails them
/// (over 512 bytes, an unlisted kind, a string where a DWORD
/// belongs) would be snapshotted but unhealable, so the
/// apply is refused before the first write instead.
fn snap_healable(s: &Snapshot) -> bool {
    let orig = s.orig.as_ref().map(|v| (v.kind, v.bytes.len()));
    crate::core::config::restore_snap_tweak(s.root, &s.key, &s.name, orig).is_some()
}
/// Does this driver property control adapter power saving
/// (Energy Efficient Ethernet / Green Ethernet)?
fn is_power_saving(p: &super::nic::Param) -> bool {
    let d = p.desc.to_lowercase();
    let n = p.name.to_lowercase();
    d.contains("energy efficient")
        || d.contains("green")
        || d.contains("power saving")
        || n.contains("eee")
        || n.contains("green")
}

/// Does this driver property control interrupt moderation?
fn is_moderation(p: &super::nic::Param) -> bool {
    let d = p.desc.to_lowercase();
    let n = p.name.to_lowercase();
    d.contains("interrupt moderation") || n.contains("interruptmoderation")
}

/// The property's own "off" value: the enum option the driver
/// labels Disabled/Off. A property with options but no off
/// option is left alone (None) — writing "0" there could pick
/// some other mode. A property with no option list takes zero
/// IN THE DRIVER'S DECLARED TYPE: a numeric property written
/// as a string is ignored by the driver while still passing
/// Airo's own read-back.
fn off_value(p: &super::nic::Param) -> Option<Val> {
    for (value, label) in &p.options {
        let l = label.trim().to_lowercase();
        if l == "disabled" || l == "off" || l == "disable" || l.starts_with("disabled") {
            return Some(Val::sz(value));
        }
    }
    if p.options.is_empty() {
        match p.ptype.as_str() {
            "int" | "long" | "word" | "dword" => Some(Val::dword(0)),
            _ => Some(Val::sz("0")),
        }
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dup_record_dropped_only_on_proven_delete() {
        // Delete succeeded: record goes, whatever a later
        // enumeration would say.
        assert!(dup_record_cleared(0, None));
        assert!(dup_record_cleared(0, Some(true)));
        // Delete refused but the scheme is proven gone:
        // the record is spent.
        assert!(dup_record_cleared(5, Some(false)));
        // Delete refused and the scheme is still there, or
        // its existence cannot be told: the record stays,
        // so the scheme never leaks recordless.
        assert!(!dup_record_cleared(5, Some(true)));
        assert!(!dup_record_cleared(5, None));
    }
}
