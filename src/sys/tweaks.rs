//! Game Boost: five reversible system tweaks. Every change is
//! snapshotted first, applied, read back from Windows, and
//! rolled back to the exact original on any mismatch. Snapshots
//! persist, so even a crash restores on the next launch.

use std::collections::HashMap;
use std::sync::Arc;

use windows_sys::Win32::System::Power::*;
use windows_sys::Win32::System::Registry::{HKEY_CURRENT_USER, HKEY_LOCAL_MACHINE};
use windows_sys::core::GUID;

use crate::model::{TweakId, TweakPhase, TweakRow, TWEAK_IDS};
use crate::sys::reg::{self, Snapshot, Val};

use super::persist::Store;

const HIGH_PERF: GUID = GUID {
    data1: 0x8c5e7fda,
    data2: 0xe8bf,
    data3: 0x4a96,
    data4: [0x9a, 0x85, 0xa6, 0xe2, 0x3a, 0x8c, 0x63, 0x5c],
};

const DVR_KEY: &str = "System\\GameConfigStore";
const DVR_KEY2: &str = "SOFTWARE\\Microsoft\\Windows\\CurrentVersion\\GameDVR";

pub struct Tweaks {
    store: Arc<Store>,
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

impl Tweaks {
    pub fn new(store: Arc<Store>) -> Self {
        let rows: Vec<TweakRow> = TWEAK_IDS
            .iter()
            .map(|&id| TweakRow { id, phase: TweakPhase::Off, detail: String::new() })
            .collect();
        let mut t = Self {
            shared_rows: Arc::new(std::sync::Mutex::new(rows.clone())),
            store,
            snaps: HashMap::new(),
            plan_orig: None,
            plan_dup: None,
            priority_orig: HashMap::new(),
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
        self.rows.iter().find(|r| r.id == id).map(|r| r.phase).unwrap_or(TweakPhase::Off)
    }

    /// A snapshot file at startup means a previous run ended
    /// with tweaks applied: restore everything before anything
    /// else touches the system.
    fn load_and_heal(&mut self) {
        let text = match self.store.read_anywhere("airo-tweaks.bak") {
            Some(t) => t,
            None => return,
        };
        let mut any = false;
        for line in text.lines() {
            if let Some(s) = Snapshot::parse(line) {
                if let Some(id) = id_for_snap(&s) {
                    self.snaps.entry(id).or_default().push(s);
                    any = true;
                }
            } else if let Some(rest) = line.strip_prefix("plan ") {
                let mut it = rest.split(' ');
                self.plan_orig = it.next().filter(|v| *v != "-").and_then(crate::core::codec::dehex_bytes);
                self.plan_dup = it.next().and_then(crate::core::codec::dehex_bytes);
                any = true;
            } else if let Some(rest) = line.strip_prefix("prio ") {
                let mut it = rest.split(' ');
                if let (Some(p), Some(c), Some(cl)) = (
                    it.next().and_then(|v| v.parse::<u32>().ok()),
                    it.next().and_then(|v| v.parse::<u64>().ok()),
                    it.next().and_then(|v| v.parse::<u32>().ok()),
                ) {
                    self.priority_orig.insert(p, (c, cl));
                    any = true;
                }
            }
        }
        if any {
            // Adapter settings only take effect when the driver
            // restarts; find the adapters the snapshots belong to
            // so the healed values apply now, not at next boot.
            let mut guids: Vec<String> = Vec::new();
            for id in [TweakId::NicPower, TweakId::IntMod] {
                for s in self.snaps.get(&id).map(|v| v.as_slice()).unwrap_or(&[]) {
                    if let Some(g) = super::nic::read(&s.key, "NetCfgInstanceId").and_then(|v| v.as_sz()) {
                        if !guids.iter().any(|x| x.eq_ignore_ascii_case(&g)) {
                            guids.push(g);
                        }
                    }
                }
            }
            // Keep copies: if an adapter restart fails, the
            // registry is healed but the running driver holds
            // the tweak — the restore points must stay on disk
            // for the next launch, not be erased here.
            let saved_snaps = self.snaps.clone();
            for id in TWEAK_IDS {
                let _ = self.restore(id, None);
            }
            let mut restart_failed = false;
            for g in &guids {
                if let Err(e) = super::nic::restart(g) {
                    restart_failed = true;
                    self.store.log_line(&format!("adapter restart after heal failed: {e}"));
                }
            }
            if restart_failed {
                for id in [TweakId::NicPower, TweakId::IntMod] {
                    if let Some(snaps) = saved_snaps.get(&id) {
                        self.snaps.entry(id).or_insert_with(|| snaps.clone());
                    }
                }
            }
            self.persist();
            self.store.log_line("restored tweaks left applied by a previous run");
        }
    }

    fn persist(&self) {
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
                self.plan_orig.as_ref().map(|o| crate::core::codec::hex_bytes(o)).unwrap_or_else(|| "-".into()),
                self.plan_dup.as_ref().map(|d| crate::core::codec::hex_bytes(d)).unwrap_or_default()
            ));
        }
        for (&pid, &(created, class)) in &self.priority_orig {
            out.push_str(&format!("prio {pid} {created} {class}\n"));
        }
        if out.is_empty() {
            self.store.remove_anywhere("airo-tweaks.bak");
        } else if self.store.write_anywhere("airo-tweaks.bak", &out).is_err() {
            // Nowhere would take the restore points: say so in
            // the log — silently losing them strands tweaks.
            self.store.log_line("could not save tweak restore points anywhere");
        }
    }

    pub fn set(&mut self, id: TweakId, on: bool, adapter_guid: Option<&str>) {
        self.row(id).phase = TweakPhase::Working;
        self.publish();
        let result = if on { self.apply(id, adapter_guid) } else { self.restore(id, adapter_guid) };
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
                let targets = [(DVR_KEY, "GameDVR_Enabled"), (DVR_KEY2, "AppCaptureEnabled")];
                let mut snaps = Vec::new();
                for (k, n) in targets {
                    snaps.push(reg::snapshot(HKEY_CURRENT_USER, k, n)?);
                }
                // Restore points hit disk BEFORE the first write:
                // a crash between write and persist used to strand
                // the tweak with no way back. Originals captured by
                // an earlier apply stay the originals.
                let fresh = !self.snaps.contains_key(&id);
                self.snaps.entry(id).or_insert_with(|| snaps.clone());
                self.persist();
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
            TweakId::AppPriority => Ok("Boosted apps run high".into()),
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
                        snaps.push(reg::snapshot(HKEY_LOCAL_MACHINE, key, &p.name)?);
                        writes.push((key.clone(), p.name.clone(), off));
                    }
                }
            }
        }
        if id == TweakId::IntMod && writes.is_empty() {
            return Err("this adapter does not offer interrupt moderation".into());
        }
        // Restore points on disk before the first write (see
        // GameDvr): the adapter restart takes seconds, and a
        // power cut inside it must still heal next launch.
        let fresh = !self.snaps.contains_key(&id);
        // Merge, never replace: a re-apply on a second adapter
        // must snapshot it too, or its values get written with
        // no restore point while the first adapter's record
        // covers the file.
        {
            let entry = self.snaps.entry(id).or_default();
            for s in &snaps {
                if !entry.iter().any(|e| e.key == s.key && e.name == s.name) {
                    entry.push(s.clone());
                }
            }
        }
        self.persist();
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
            return Err(fail(self, e));
        }
        // Drivers can rewrite properties at init: settle, verify,
        // rewrite once if needed, verify again.
        std::thread::sleep(std::time::Duration::from_millis(500));
        for _ in 0..2 {
            let mut bad = Vec::new();
            for (k, n, v) in &writes {
                if super::nic::read(k, n).as_ref() != Some(v) {
                    bad.push((k.clone(), n.clone(), v.clone()));
                }
            }
            if bad.is_empty() {
                return Ok(if id == TweakId::NicPower { "Adapter never sleeps".into() } else { "Interrupts reported at once".into() });
            }
            for (k, n, v) in &bad {
                let _ = super::nic::write(k, n, v);
            }
            std::thread::sleep(std::time::Duration::from_millis(400));
        }
        let clean = rollback(&snaps);
        let _ = super::nic::restart(guid);
        if clean && fresh {
            self.snaps.remove(&id);
            self.persist();
        }
        Err("the driver rewrote the setting".into())
    }

    fn apply_plan(&mut self) -> Result<String, String> {
        unsafe {
            let mut cur: *mut GUID = std::ptr::null_mut();
            if PowerGetActiveScheme(std::ptr::null_mut(), &mut cur) != 0 || cur.is_null() {
                return Err("cannot read the active power plan".into());
            }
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
            let cur_bytes = guid_bytes(&*cur);
            if !captured_now
                && (Some(&cur_bytes) == self.plan_dup.as_ref() || cur_bytes == guid_bytes(&HIGH_PERF))
            {
                windows_sys::Win32::Foundation::LocalFree(cur as *mut _);
                return Ok("High performance plan".into());
            }
            if captured_now {
                self.plan_orig = Some(cur_bytes);
            }
            windows_sys::Win32::Foundation::LocalFree(cur as *mut _);
            // The restore point is on disk before the switch, so
            // a crash mid-apply still heals next launch.
            self.persist();
            let mut rc = PowerSetActiveScheme(std::ptr::null_mut(), &HIGH_PERF);
            if rc != 0 {
                let mut dup: *mut GUID = std::ptr::null_mut();
                rc = PowerDuplicateScheme(std::ptr::null_mut(), &HIGH_PERF, &mut dup);
                if rc != 0 || dup.is_null() {
                    if captured_now {
                        self.plan_orig = None;
                        self.persist();
                    }
                    return Err(format!("high performance plan unavailable ({rc})"));
                }
                self.plan_dup = Some(guid_bytes(&*dup));
                self.persist();
                rc = PowerSetActiveScheme(std::ptr::null_mut(), dup);
                if rc != 0 {
                    // Delete the duplicate we just made; never
                    // leak a scheme into Windows, and never drop
                    // a true original captured by an earlier apply.
                    PowerDeleteScheme(std::ptr::null_mut(), dup);
                    self.plan_dup = None;
                    if captured_now {
                        self.plan_orig = None;
                    }
                    self.persist();
                    windows_sys::Win32::Foundation::LocalFree(dup as *mut _);
                    return Err(format!("cannot switch plan ({rc})"));
                }
                windows_sys::Win32::Foundation::LocalFree(dup as *mut _);
            }
            // Verify what Windows actually has.
            let mut now: *mut GUID = std::ptr::null_mut();
            let ok = PowerGetActiveScheme(std::ptr::null_mut(), &mut now) == 0 && !now.is_null();
            let active = if ok { guid_bytes(&*now) } else { Vec::new() };
            if ok {
                windows_sys::Win32::Foundation::LocalFree(now as *mut _);
            }
            let want = self.plan_dup.clone().unwrap_or_else(|| guid_bytes(&HIGH_PERF));
            if active != want {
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
    /// was erased.
    fn restore_plan(&mut self) -> Result<(), String> {
        unsafe {
            if let Some(o) = self.plan_orig.clone() {
                let g = guid_from(&o).ok_or("saved power plan is unreadable")?;
                let rc = PowerSetActiveScheme(std::ptr::null_mut(), &g);
                if rc != 0 {
                    return Err(format!("cannot restore the original power plan ({rc})"));
                }
                let mut now: *mut GUID = std::ptr::null_mut();
                let ok = PowerGetActiveScheme(std::ptr::null_mut(), &mut now) == 0 && !now.is_null();
                let active = if ok { guid_bytes(&*now) } else { Vec::new() };
                if ok {
                    windows_sys::Win32::Foundation::LocalFree(now as *mut _);
                }
                if active != o {
                    return Err("original power plan did not read back".into());
                }
                self.plan_orig = None;
            }
            if let Some(d) = self.plan_dup.clone() {
                if let Some(g) = guid_from(&d) {
                    if PowerDeleteScheme(std::ptr::null_mut(), &g) == 0 {
                        self.plan_dup = None;
                    }
                    // A duplicate that will not delete stays on
                    // record; heal retries it next launch.
                } else {
                    self.plan_dup = None;
                }
            }
            self.persist();
            Ok(())
        }
    }

    fn restore(&mut self, id: TweakId, adapter_guid: Option<&str>) -> Result<String, String> {
        match id {
            TweakId::PowerPlan => {
                self.restore_plan()?;
                Ok("Original plan".into())
            }
            TweakId::AppPriority => {
                self.restore_all_priority();
                Ok("Normal priority".into())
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
                if let Some(g) = adapter_guid {
                    guids.push(g.to_string());
                }
                for s in &snaps {
                    if let Some(g) = super::nic::read(&s.key, "NetCfgInstanceId").and_then(|v| v.as_sz()) {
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
                // Verify the originals are back.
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
        let before = self.priority_orig.len();
        let mut changed = false;
        if on {
            for &(pid, created) in boosted {
                if let Some(&(c, _)) = self.priority_orig.get(&pid) {
                    if c != created {
                        self.priority_orig.remove(&pid);
                    } else {
                        continue;
                    }
                }
                if let Some(old) = super::proc::set_priority(pid, true) {
                    if old != windows_sys::Win32::System::Threading::HIGH_PRIORITY_CLASS {
                        self.priority_orig.insert(pid, (created, old));
                        changed = true;
                    }
                }
            }
            let keep: Vec<u32> = boosted.iter().map(|&(p, _)| p).collect();
            let stale: Vec<u32> = self.priority_orig.keys().copied().filter(|p| !keep.contains(p)).collect();
            for pid in stale {
                if let Some((created, class)) = self.priority_orig.remove(&pid) {
                    changed = true;
                    if super::proc::create_time(pid) == Some(created) {
                        super::proc::set_priority_class(pid, class);
                    }
                }
            }
        } else {
            changed = !self.priority_orig.is_empty();
            self.restore_all_priority();
        }
        if changed || before != self.priority_orig.len() {
            self.persist();
        }
    }

    fn restore_all_priority(&mut self) {
        for (pid, (created, class)) in self.priority_orig.drain() {
            if super::proc::create_time(pid) == Some(created) {
                super::proc::set_priority_class(pid, class);
            }
        }
    }

    pub fn restore_everything(&mut self, adapter_guid: Option<&str>) {
        for id in TWEAK_IDS {
            // A tweak whose restore failed earlier is still On
            // in Windows and still has its snapshot: restore it
            // too, or quitting would leave it applied forever.
            let pending = self.snaps.contains_key(&id)
                || self.phase(id) == TweakPhase::On
                || (id == TweakId::PowerPlan && (self.plan_orig.is_some() || self.plan_dup.is_some()));
            if pending {
                let _ = self.restore(id, adapter_guid);
            }
        }
        self.restore_all_priority();
        for r in &mut self.rows {
            if r.phase == TweakPhase::On || r.phase == TweakPhase::Failed {
                r.phase = TweakPhase::Off;
                r.detail.clear();
            }
        }
        self.publish();
        self.persist();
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

fn id_for_snap(s: &Snapshot) -> Option<TweakId> {
    if s.key == DVR_KEY || s.key == DVR_KEY2 {
        Some(TweakId::GameDvr)
    } else if s.key.starts_with("SYSTEM\\CurrentControlSet\\Control\\Class\\{4d36e972") {
        if s.name.to_lowercase().contains("moderation") {
            Some(TweakId::IntMod)
        } else {
            Some(TweakId::NicPower)
        }
    } else {
        None
    }
}
/// Does this driver property control adapter power saving
/// (Energy Efficient Ethernet / Green Ethernet)?
fn is_power_saving(p: &super::nic::Param) -> bool {
    let d = p.desc.to_lowercase();
    let n = p.name.to_lowercase();
    d.contains("energy efficient") || d.contains("green") || d.contains("power saving") || n.contains("eee") || n.contains("green")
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
