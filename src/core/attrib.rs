//! Which app a pid's drained bytes belong to. A pid alone is
//! not an identity: Windows recycles pids, so the process that
//! moved the bytes since the last drain may have exited and a
//! different app may hold the pid now. Pairing the pid with
//! its create time tells the two apart; when they differ and
//! the path differs too, the split is unknowable and the bytes
//! stay in the wire totals only, never on the wrong app.

use std::collections::{HashMap, VecDeque};
use std::hash::Hash;

#[derive(Debug, PartialEq, Eq)]
pub enum Charge {
    /// Charge to the process holding the pid now.
    Current,
    /// The process exited; charge to the app last seen on it.
    Known,
    /// Pid recycled to a different app mid-interval: the
    /// bytes cannot be split, so no app is charged.
    Ambiguous,
    /// Never seen and already gone: nothing to charge.
    Unknown,
}

/// `known` is (create time, path) last seen for the pid,
/// `current` is (create time, path) holding it now.
pub fn charge(known: Option<(u64, &str)>, current: Option<(u64, &str)>) -> Charge {
    match (known, current) {
        (None, Some(_)) => Charge::Current,
        (Some((kc, kp)), Some((cc, cp))) => {
            // Same process, or the same app restarted on the
            // recycled pid: either way the path is right.
            if kc == cc || kp == cp {
                Charge::Current
            } else {
                Charge::Ambiguous
            }
        }
        (Some(_), None) => Charge::Known,
        (None, None) => Charge::Unknown,
    }
}

/// Remember which process holds a pid, paying the two string
/// copies only when the record actually changes. The sampler
/// re-records every pid that moved a byte on every 500 ms
/// tick; inserting unconditionally re-cloned the path and
/// name over themselves each time. Returns whether it wrote.
pub fn record_pid(
    map: &mut HashMap<u32, (u64, String, String)>,
    pid: u32,
    created: u64,
    path: &str,
    name: &str,
) -> bool {
    if map
        .get(&pid)
        .is_some_and(|(c, p, n)| *c == created && p == path && n == name)
    {
        return false;
    }
    map.insert(pid, (created, path.to_string(), name.to_string()));
    true
}

/// Which pid a kernel-network event's bytes belong to: the
/// payload's, always. The event header's ProcessId is the
/// process that happened to be running on the processor when
/// the event was written — receives are often handled on a
/// system thread, so the header names System or an unrelated
/// app, never proof of socket ownership. A payload pid of 0
/// means the kernel named no owner; those bytes stay in the
/// wire totals unattributed instead of landing on whatever
/// the header pointed at.
pub fn event_pid(payload_pid: u32, _header_pid: u32) -> u32 {
    payload_pid
}

/// Claim a local address:port for an app in an attribution
/// table. Windows lets two sockets share one local transport
/// address (both set SO_REUSEADDR, the mDNS/SSDP pattern), so
/// the same key can honestly belong to two apps at once.
/// First-claim-wins charged every packet on the port to
/// whichever app the table listed first — its Limit, Boost or
/// Block applied to the other app's traffic. A second,
/// different claim poisons the key instead: the port
/// attributes to neither app and its packets pass unshaped,
/// the same fail-open answer as a recycled pid. The same app
/// claiming again (its many sockets, its many flows) is fine,
/// and a poisoned key stays poisoned for this table's life.
pub fn claim_port<K: Eq + Hash, V: PartialEq>(map: &mut HashMap<K, Option<V>>, key: K, app: V) {
    match map.get_mut(&key) {
        None => {
            map.insert(key, Some(app));
        }
        Some(slot) => {
            if slot.as_ref() != Some(&app) {
                *slot = None;
            }
        }
    }
}

/// Claim a local address:port whose owning process could not
/// be identified (a protected process, or one that exited
/// between the socket table and the identity read). Leaving
/// the key absent was not neutral: a socket bound to one
/// specific address legitimately coexists with another app's
/// wildcard socket on the same port, and lookup falls through
/// an absent exact key to that wildcard claim — so the
/// unidentified app's packets took the wildcard app's Limit,
/// Boost or Block. An unresolved claim poisons the key like a
/// shared one: attribution stops here, packets pass unshaped,
/// and a resolved claim on the same key (before or after)
/// does not revive it within this table.
pub fn claim_unresolved_port<K: Eq + Hash, V>(map: &mut HashMap<K, Option<V>>, key: K) {
    map.insert(key, None);
}

/// How one socket-table row claims its local address:port.
/// A row whose owning pid is 0 is not always an unidentified
/// live socket: for UDP, Microsoft defines pid 0 as "the
/// information for this endpoint is unavailable" — a real
/// endpoint whose owner cannot be named, so it poisons its
/// key like any unresolved claim. A TCP row in TIME_WAIT
/// (11) is kernel state left after the socket closed, and
/// CLOSED (1) is fictional — no transmission control block,
/// no connection — while DELETE_TCB (12) is that block
/// being torn down; none of the three is a socket an app
/// holds, and Windows reports them with pid 0 because they
/// belong to nobody. Poisoning their key blocked the port
/// for as long as the row lingered (TIME_WAIT runs to
/// minutes): a live connection reusing the same local
/// address:port toward a different remote, or a wildcard
/// claim on the port, attributed to neither app and passed
/// unshaped. Ownerless rows claim nothing at all. A live
/// TCP state with pid 0 keeps the unresolved poison: the
/// endpoint is real and only its owner is unavailable.
#[derive(Debug, PartialEq, Eq)]
pub enum SocketClaim {
    /// A pid is named; resolve it, and poison on failure.
    Owned,
    /// A live endpoint whose owner is unavailable: poison.
    Unresolved,
    /// Kernel leftover state, no socket: claim nothing.
    Ownerless,
}

pub fn socket_claim(proto: u8, state: u32, pid: u32) -> SocketClaim {
    if pid != 0 {
        SocketClaim::Owned
    } else if proto == 6 && matches!(state, 1 | 11 | 12) {
        SocketClaim::Ownerless
    } else {
        SocketClaim::Unresolved
    }
}

/// Who a claimed port belongs to. `Shared` is a real answer,
/// not a miss: lookup must stop there instead of falling
/// through to a wildcard claim by a third app.
#[derive(Debug, PartialEq, Eq)]
pub enum PortOwner<'a, V> {
    Absent,
    App(&'a V),
    Shared,
}

pub fn port_owner<'a, K: Eq + Hash, V>(
    map: &'a HashMap<K, Option<V>>,
    key: &K,
) -> PortOwner<'a, V> {
    match map.get(key) {
        None => PortOwner::Absent,
        Some(Some(app)) => PortOwner::App(app),
        Some(None) => PortOwner::Shared,
    }
}

/// Live flow claims, tracked by the driver's endpoint id.
/// A flow is a 5-tuple, so many flows share one local
/// address:port key: every accepted connection on a listening
/// port, and two apps under SO_REUSEADDR. Collapsing them into
/// one map entry meant the first flow to end deleted the
/// claim for all the rest, and a delete for a flow established
/// before the handle opened (which the driver never reported)
/// deleted some other app's claim. Each endpoint's claim is
/// counted here instead; the owner of a key is derived from
/// the endpoints still live, and only real owner changes are
/// handed back as updates to apply to the lookup table:
/// `Some(Some(app))` attributes to that app, `Some(None)` is
/// shared by two apps, `None` removes the key.
pub struct FlowClaims<K, V> {
    endpoints: HashMap<u64, (Vec<K>, Option<V>)>,
    claims: HashMap<K, Vec<(Option<V>, usize)>>,
}

impl<K, V> Default for FlowClaims<K, V> {
    fn default() -> Self {
        Self {
            endpoints: HashMap::new(),
            claims: HashMap::new(),
        }
    }
}

impl<K: Clone + Eq + Hash, V: Clone + PartialEq> FlowClaims<K, V> {
    fn owner(&self, key: &K) -> Option<Option<V>> {
        match self.claims.get(key) {
            None => None,
            // One resolved owner attributes; one unresolved
            // owner, or several owners, attributes to neither.
            Some(apps) if apps.len() == 1 => Some(apps[0].0.clone()),
            Some(_) => Some(None),
        }
    }

    fn adjust(&mut self, key: &K, app: &Option<V>, delta: i64) {
        if delta > 0 {
            let apps = self.claims.entry(key.clone()).or_default();
            match apps.iter_mut().find(|(a, _)| a == app) {
                Some((_, n)) => *n += 1,
                None => apps.push((app.clone(), 1)),
            }
        } else if let Some(apps) = self.claims.get_mut(key) {
            if let Some(i) = apps.iter().position(|(a, _)| a == app) {
                apps[i].1 -= 1;
                if apps[i].1 == 0 {
                    apps.remove(i);
                }
            }
            if apps.is_empty() {
                self.claims.remove(key);
            }
        }
    }

    /// Net owner changes for the touched keys: a claim
    /// replaced in place reports nothing, not a remove and
    /// re-add of the same owner.
    fn finish(
        &self,
        affected: &[K],
        before: Vec<Option<Option<V>>>,
    ) -> Vec<(K, Option<Option<V>>)> {
        affected
            .iter()
            .zip(before)
            .filter_map(|(k, b)| {
                let after = self.owner(k);
                (after != b).then(|| (k.clone(), after))
            })
            .collect()
    }

    /// A flow was established. A repeated id replaces its old
    /// claim rather than counting twice.
    pub fn establish(
        &mut self,
        endpoint: u64,
        keys: Vec<K>,
        app: V,
    ) -> Vec<(K, Option<Option<V>>)> {
        self.establish_claim(endpoint, keys, Some(app))
    }

    /// A flow was established but its process could not be
    /// identified (protected, or exited before the identity
    /// read). Leaving its keys unclaimed was not neutral:
    /// packet lookup fell through the absent flow claim to
    /// the socket table, where another app's wildcard claim
    /// on the same port could apply its Limit, Boost or
    /// Block to this flow's packets. The claim poisons its
    /// keys like a shared one until this endpoint deletes,
    /// then a resolved claim still live on the key takes it
    /// back; packets pass unshaped meanwhile, fail-open.
    pub fn establish_unresolved(
        &mut self,
        endpoint: u64,
        keys: Vec<K>,
    ) -> Vec<(K, Option<Option<V>>)> {
        self.establish_claim(endpoint, keys, None)
    }

    fn establish_claim(
        &mut self,
        endpoint: u64,
        keys: Vec<K>,
        app: Option<V>,
    ) -> Vec<(K, Option<Option<V>>)> {
        let mut unique: Vec<K> = Vec::with_capacity(keys.len());
        for k in keys {
            if !unique.contains(&k) {
                unique.push(k);
            }
        }
        let mut affected = unique.clone();
        if let Some((old_keys, _)) = self.endpoints.get(&endpoint) {
            for k in old_keys {
                if !affected.contains(k) {
                    affected.push(k.clone());
                }
            }
        }
        let before: Vec<_> = affected.iter().map(|k| self.owner(k)).collect();
        if let Some((old_keys, old_app)) = self.endpoints.remove(&endpoint) {
            for k in &old_keys {
                self.adjust(k, &old_app, -1);
            }
        }
        for k in &unique {
            self.adjust(k, &app, 1);
        }
        self.endpoints.insert(endpoint, (unique, app));
        self.finish(&affected, before)
    }

    /// A flow ended. An id never established here (it predates
    /// the handle, or its owner never resolved) changes
    /// nothing: it must not delete another flow's claim.
    pub fn delete(&mut self, endpoint: u64) -> Vec<(K, Option<Option<V>>)> {
        match self.endpoints.remove(&endpoint) {
            None => Vec::new(),
            Some((keys, app)) => {
                let before: Vec<_> = keys.iter().map(|k| self.owner(k)).collect();
                for k in &keys {
                    self.adjust(k, &app, -1);
                }
                self.finish(&keys, before)
            }
        }
    }

    pub fn len(&self) -> usize {
        self.claims.len()
    }
}

/// Roll the flow lookup table back to empty when the flow
/// handle ends, however it ends. The driver cannot report
/// events that occurred before a handle was opened, so a
/// claim left in the table by a dead session is never
/// corrected by the next one: the flow that held the port
/// may be long gone, its delete was never seen, and the
/// next app to reuse the port inherits the old app's Limit,
/// Boost or Block — a shared (poisoned) entry blocks
/// attribution for that port forever. Attribution falls
/// back to the socket table until the new handle reports
/// fresh flows, the fail-open answer. Returns how many
/// entries were rolled back.
#[cfg(test)]
pub fn rollback_flow_table<K, V>(table: &mut HashMap<K, Option<V>>) -> usize {
    let n = table.len();
    table.clear();
    n
}

/// First buffer tried for a process image path, in UTF-16
/// code units. Long paths are legal (up to the 32,767-char
/// UNICODE_STRING limit), and a path that does not fit must
/// grow the buffer, not drop the process from attribution:
/// an unidentified app gets no row, no usage and no rules.
pub const PATH_BUF_FIRST: usize = 1024;
pub const PATH_BUF_MAX: usize = 32_767;

/// Next path buffer size after the OS said the current one
/// was too small: one jump straight to the maximum, then
/// give up. Retrying in steps only re-fails on the same
/// path, and past the maximum no path can exist.
pub fn next_path_buf(current: usize) -> Option<usize> {
    if current < PATH_BUF_MAX {
        Some(PATH_BUF_MAX)
    } else {
        None
    }
}

/// Gate for acting on a process (kill, priority change): the
/// create time read from the very handle that will be acted on
/// must equal the expected one. A pid checked first and opened
/// second can be recycled in between, redirecting the action
/// to a different app; a handle cannot. An expected time of 0
/// means "unknown" (the System sentinel) and never acts.
pub fn may_act(expected_created: u64, handle_created: Option<u64>) -> bool {
    expected_created != 0 && handle_created == Some(expected_created)
}

/// Whether End process may expand from this app to its child
/// processes. A snapshot's parent id names the process that
/// *created* a process, and the shell creates nearly every
/// app the user opens — so explorer.exe's "children" are the
/// user's independent apps, not parts of Explorer. Expanding
/// there would end the whole session's work to restart the
/// taskbar. Explorer itself still ends; what it launched
/// stays running. A same-named copy elsewhere is treated the
/// same: ending one process too few is the safe direction.
pub fn kill_expands_to_children(path: &str) -> bool {
    let name = path.rsplit(['\\', '/']).next().unwrap_or(path);
    !name.eq_ignore_ascii_case("explorer.exe")
}

/// Whether the process now holding a snapshot child's pid
/// may be claimed as that child. A snapshot entry carries
/// only the pid, the parent pid and the exe name — no path,
/// no create time — so the claim rests on the live identity
/// still wearing the snapshot's name and having been born
/// after the parent instance it is claimed under (a parent
/// pid recycled to a younger process fails that age test).
pub fn is_snapshot_child(
    parent_created: u64,
    child_created: u64,
    snapshot_name: &str,
    identity_name: &str,
) -> bool {
    child_created >= parent_created && identity_name.eq_ignore_ascii_case(snapshot_name)
}

/// Whether a second snapshot still names the same child:
/// same pid, same parent pid, same exe name. The name+age
/// claim above cannot tell the snapshot's child from a
/// same-named app in another folder that took the recycled
/// pid between the snapshot and the identity read — both
/// wear the name and both were born after the parent. The
/// stranger's parent is whoever launched it, though, so a
/// fresh snapshot exposes it: only a child the second
/// snapshot still places under the same parent may end.
/// A pid missing from the second snapshot has exited (or
/// the snapshot failed): ending one process too few is the
/// safe direction.
/// Whether a kill claim's recorded parent identity still
/// holds: the parent exited (None — its children are still
/// the target's) or is the same process (same create time).
/// A live process at the parent pid with a different create
/// time is a pid reuse: the snapshot's parent is gone, and
/// a same-named child under the replacement is a stranger
/// the second-snapshot name check cannot tell apart.
pub fn claim_parent_ok(parent_created: u64, current: Option<u64>) -> bool {
    current.is_none_or(|created| created == parent_created)
}

pub fn snapshot_still_names_child(
    first_parent: u32,
    first_name: &str,
    second: Option<(u32, &str)>,
) -> bool {
    match second {
        Some((parent, name)) => parent == first_parent && name.eq_ignore_ascii_case(first_name),
        None => false,
    }
}

/// Processes End process must never terminate, by image name
/// (a bare name or a full path; case does not matter).
/// Microsoft's critical-system-services list names smss,
/// csrss, wininit, logonui, lsass, services, winlogon, System
/// and the svchost hosts carrying RPCSS and Dcom/PnP. The
/// svchost entry matters most here: every instance shares one
/// path and End process kills by path, so ending the svchost
/// row would terminate all of them at once, critical hosts
/// included. Registry, Memory Compression and Secure System
/// are kernel-side names kept from the original list. A
/// same-named copy elsewhere is spared too: ending one
/// process too few is the safe direction.
pub fn never_kill(name_or_path: &str) -> bool {
    const LIST: [&str; 12] = [
        "system",
        "registry",
        "memory compression",
        "secure system",
        "smss.exe",
        "csrss.exe",
        "wininit.exe",
        "winlogon.exe",
        "logonui.exe",
        "services.exe",
        "lsass.exe",
        "svchost.exe",
    ];
    let name = name_or_path
        .rsplit(['\\', '/'])
        .next()
        .unwrap_or(name_or_path);
    LIST.iter().any(|p| name.eq_ignore_ascii_case(p))
}

/// Whether a persisted rule names a real program file: a
/// fully-qualified local drive path (or its \\?\ long-path
/// form), with plain components. UNC paths are refused: a
/// rule naming a network share would make elevated Airo
/// reach out to that share — enforcement and icon
/// extraction alike — for a path planted in a file
/// unelevated software can write.
/// Microsoft's WFP sample is explicit that the app path handed
/// to FwpmGetAppIdFromFileName0 "must be a fully-qualified file
/// name": a relative name resolves against whatever folder
/// Airo was launched from, so a hand-edited config line naming
/// "chrome.exe" could block a different program than the rule
/// reads as, and the "system" pseudo-app (kernel traffic, not
/// a file) would be retried by the firewall forever while a
/// Limit on it throttled the kernel itself. Rules Airo writes
/// always carry the absolute image path Windows reported, so
/// anything else is a hand edit this build keeps verbatim and
/// does not enforce.
pub fn is_rule_path(path: &str) -> bool {
    fn component(c: &str) -> bool {
        !c.is_empty()
            && c != "."
            && c != ".."
            && !c.ends_with([' ', '.'])
            && c.chars().all(|ch| {
                !ch.is_control() && !matches!(ch, '<' | '>' | ':' | '"' | '/' | '|' | '?' | '*')
            })
    }
    fn drive(rest: &str) -> bool {
        // "c:\\apps\\x.exe": letter, colon, backslash, then
        // at least one plain component (the file itself).
        let b = rest.as_bytes();
        b.len() > 3
            && b[0].is_ascii_alphabetic()
            && b[1] == b':'
            && b[2] == b'\\'
            && rest[3..].split('\\').all(component)
    }
    if let Some(rest) = path.strip_prefix("\\\\?\\") {
        return drive(rest);
    }
    drive(path)
}

/// Ports of a fragmented datagram, remembered from its first
/// fragment so the later fragments (which carry no ports)
/// attribute to the same app instead of to nobody. Bounded
/// two ways: an entry lives at most FRAG_TTL_NS from the
/// first fragment (the reassembly window; a lookup does not
/// extend it, or a reused IP ID would inherit a dead
/// datagram's owner), and the table holds at most
/// FRAG_CACHE_MAX datagrams, evicting the oldest seed. A
/// miss is fail-open: the fragment passes unshaped, exactly
/// as every fragment did before this cache.
pub const FRAG_CACHE_MAX: usize = 1024;
pub const FRAG_TTL_NS: u64 = 30_000_000_000;

#[derive(Clone, Default)]
pub struct FragCache {
    /// key -> (sport, dport, seeded at ns)
    map: HashMap<super::pkt::FragKey, (u16, u16, u64)>,
    /// Seed order, oldest first: (key, seeded at ns). Entries
    /// a re-seed or an expired lookup superseded are stale and
    /// skipped when they reach the front, so eviction is
    /// oldest-first without scanning the whole map on every
    /// first fragment (this runs under the engine's fragment
    /// mutex). Compacted back to the live entries whenever it
    /// outgrows twice the bound, so re-seeding one datagram
    /// forever cannot grow it without limit either.
    order: VecDeque<(super::pkt::FragKey, u64)>,
}

impl FragCache {
    /// Remember a first fragment's ports under its key.
    pub fn seed(&mut self, key: super::pkt::FragKey, sport: u16, dport: u16, now_ns: u64) {
        // No expiry sweep here: an expired entry is refused by
        // lookup on its own, and when the table is full the
        // oldest seed goes first — expired entries are the
        // oldest, so they leave before any live one. Sweeping
        // the whole map per seed cost O(1024) under the mutex
        // for a bound the eviction order already keeps.
        if !self.map.contains_key(&key) {
            while self.map.len() >= FRAG_CACHE_MAX {
                match self.order.pop_front() {
                    // The live entry for this queue slot: the
                    // oldest seed still in the map.
                    Some((old, at))
                        if self.map.get(&old).is_some_and(|&(_, _, live)| live == at) =>
                    {
                        self.map.remove(&old);
                    }
                    // Stale slot (re-seeded or already expired
                    // out): skip it and look at the next.
                    Some(_) => {}
                    // Queue exhausted while the map is full
                    // cannot happen (every live entry queued
                    // its seed); fall back to a scan rather
                    // than break the bound if it ever did.
                    None => {
                        let oldest = self
                            .map
                            .iter()
                            .min_by_key(|(_, &(_, _, at))| at)
                            .map(|(k, _)| *k);
                        match oldest {
                            Some(old) => {
                                self.map.remove(&old);
                            }
                            None => break,
                        }
                    }
                }
            }
        }
        self.map.insert(key, (sport, dport, now_ns));
        self.order.push_back((key, now_ns));
        if self.order.len() > FRAG_CACHE_MAX * 2 {
            // Rebuild from the live entries, oldest first.
            // At most once per FRAG_CACHE_MAX seeds, so the
            // amortised cost per seed stays O(1)-ish.
            let mut live: Vec<(super::pkt::FragKey, u64)> =
                self.map.iter().map(|(k, &(_, _, at))| (*k, at)).collect();
            live.sort_by_key(|&(_, at)| at);
            self.order = live.into();
        }
    }

    /// The seeded ports for a later fragment, if the seed is
    /// still inside its window. An expired seed is removed,
    /// not revived.
    pub fn lookup(&mut self, key: &super::pkt::FragKey, now_ns: u64) -> Option<(u16, u16)> {
        let &(sport, dport, at) = self.map.get(key)?;
        if now_ns.saturating_sub(at) >= FRAG_TTL_NS {
            self.map.remove(key);
            return None;
        }
        Some((sport, dport))
    }

    #[cfg(test)]
    pub fn len(&self) -> usize {
        self.map.len()
    }

    #[cfg(test)]
    pub fn order_len(&self) -> usize {
        self.order.len()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn event_bytes_belong_to_the_payload_pid_never_the_header() {
        // Payload names the socket owner; header disagrees.
        assert_eq!(event_pid(1234, 4), 1234);
        assert_eq!(event_pid(1234, 5678), 1234);
        // Kernel named no owner: unattributed, even though
        // the header points at System or some running app.
        assert_eq!(event_pid(0, 4), 0);
        assert_eq!(event_pid(0, 5678), 0);
        // Genuine kernel traffic keeps its System pid.
        assert_eq!(event_pid(4, 1234), 4);
    }

    #[test]
    fn a_port_shared_by_two_apps_attributes_to_neither() {
        let mut m: HashMap<(u8, u16), Option<&str>> = HashMap::new();
        // One app, claimed twice (two sockets): still its port.
        claim_port(&mut m, (17, 5353), "a.exe");
        claim_port(&mut m, (17, 5353), "a.exe");
        assert_eq!(port_owner(&m, &(17, 5353)), PortOwner::App(&"a.exe"));
        // A second app on the same local address:port poisons
        // it; neither app is charged, and re-claiming by the
        // first app does not revive it within this table.
        claim_port(&mut m, (17, 5353), "b.exe");
        assert_eq!(port_owner(&m, &(17, 5353)), PortOwner::Shared);
        claim_port(&mut m, (17, 5353), "a.exe");
        assert_eq!(port_owner(&m, &(17, 5353)), PortOwner::Shared);
        // Other ports and protocols are untouched; an unclaimed
        // port is Absent, which lookup may fall through from.
        claim_port(&mut m, (17, 5354), "b.exe");
        assert_eq!(port_owner(&m, &(17, 5354)), PortOwner::App(&"b.exe"));
        assert_eq!(port_owner(&m, &(6, 5353)), PortOwner::Absent);
    }

    #[test]
    fn an_unidentified_socket_owner_blocks_the_wildcard_fallthrough() {
        // Keys stand for (specific address, port) and
        // (wildcard address, same port): both sockets can
        // legitimately exist at once.
        let mut m: HashMap<&str, Option<&str>> = HashMap::new();
        claim_port(&mut m, "wildcard:5150", "b.exe");
        // The specific socket's owner cannot be named. The
        // exact key must answer Shared — a decided stop — not
        // Absent, which lookup falls through from to b.exe.
        claim_unresolved_port(&mut m, "10.0.0.1:5150");
        assert_eq!(port_owner(&m, &"10.0.0.1:5150"), PortOwner::Shared);
        assert_eq!(port_owner(&m, &"wildcard:5150"), PortOwner::App(&"b.exe"));
        // A resolved claim arriving later on the poisoned key
        // does not revive it within this table.
        claim_port(&mut m, "10.0.0.1:5150", "a.exe");
        assert_eq!(port_owner(&m, &"10.0.0.1:5150"), PortOwner::Shared);
        // And an unresolved socket poisons a key a resolved
        // claim already holds: the two cannot be told apart.
        claim_port(&mut m, "10.0.0.2:5150", "a.exe");
        claim_unresolved_port(&mut m, "10.0.0.2:5150");
        assert_eq!(port_owner(&m, &"10.0.0.2:5150"), PortOwner::Shared);
    }

    #[test]
    fn a_time_wait_row_claims_nothing_and_blocks_nobody() {
        // Ownerless kernel leftovers: TIME_WAIT, the fictional
        // CLOSED, and DELETE_TCB, all reported with pid 0.
        for state in [1, 11, 12] {
            assert_eq!(socket_claim(6, state, 0), SocketClaim::Ownerless);
        }
        // A live TCP state with pid 0 is a real endpoint whose
        // owner is unavailable, and so is every UDP row with
        // pid 0 — UDP carries no state, so even a stray 11 in
        // that field must not make it ownerless.
        for state in [0, 2, 3, 5, 6, 8, 10] {
            assert_eq!(socket_claim(6, state, 0), SocketClaim::Unresolved);
        }
        assert_eq!(socket_claim(17, 0, 0), SocketClaim::Unresolved);
        assert_eq!(socket_claim(17, 11, 0), SocketClaim::Unresolved);
        // A named pid always resolves first, whatever the state.
        assert_eq!(socket_claim(6, 11, 4242), SocketClaim::Owned);
        assert_eq!(socket_claim(17, 0, 4242), SocketClaim::Owned);
        // The harm, end to end on one key: a live app holds
        // the exact address:port and a TIME_WAIT row for the
        // same key sits beside it. Claiming the leftover as
        // unresolved poisoned the key; claiming nothing
        // leaves the live app's claim standing, either order.
        let mut m: HashMap<&str, Option<&str>> = HashMap::new();
        claim_port(&mut m, "10.0.0.1:5150", "a.exe");
        assert_eq!(port_owner(&m, &"10.0.0.1:5150"), PortOwner::App(&"a.exe"));
        let mut m: HashMap<&str, Option<&str>> = HashMap::new();
        claim_unresolved_port(&mut m, "10.0.0.1:5150");
        claim_port(&mut m, "10.0.0.1:5150", "a.exe");
        assert_eq!(port_owner(&m, &"10.0.0.1:5150"), PortOwner::Shared);
    }

    #[test]
    fn one_flow_ending_never_deletes_the_others_claim() {
        let mut c: FlowClaims<u16, &str> = FlowClaims::default();
        // Two accepted connections on one listening port.
        assert_eq!(
            c.establish(1, vec![443], "a.exe"),
            vec![(443, Some(Some("a.exe")))]
        );
        assert_eq!(c.establish(2, vec![443], "a.exe"), vec![]);
        // The first ending changes nothing: the second lives.
        assert_eq!(c.delete(1), vec![]);
        assert_eq!(c.len(), 1);
        // A second app on the same port makes it shared, and
        // its flow ending hands the port back to the first app.
        assert_eq!(c.establish(3, vec![443], "b.exe"), vec![(443, Some(None))]);
        assert_eq!(c.delete(3), vec![(443, Some(Some("a.exe")))]);
        // A delete for a flow never established here (it
        // predates the handle) must not touch the claim.
        assert_eq!(c.delete(99), vec![]);
        assert_eq!(c.len(), 1);
        // A repeated established id replaces, never double
        // counts: one delete then removes the key for good.
        assert_eq!(c.establish(2, vec![443], "a.exe"), vec![]);
        assert_eq!(c.delete(2), vec![(443, None)]);
        assert_eq!(c.len(), 0);
    }

    #[test]
    fn an_unidentified_flow_owner_blocks_the_fallthrough_until_it_ends() {
        let mut c: FlowClaims<u16, &str> = FlowClaims::default();
        // A resolved flow holds the port; an unidentified flow
        // on the same local port makes it shared, not absent,
        // so lookup cannot fall through to a wildcard claim.
        assert_eq!(
            c.establish(1, vec![5150], "a.exe"),
            vec![(5150, Some(Some("a.exe")))]
        );
        assert_eq!(
            c.establish_unresolved(2, vec![5150]),
            vec![(5150, Some(None))]
        );
        // A second unidentified flow changes nothing, and the
        // first ending does not revive the port while it lives.
        assert_eq!(c.establish_unresolved(3, vec![5150]), vec![]);
        assert_eq!(c.delete(2), vec![]);
        // The last unidentified flow ending hands the port
        // back to the resolved owner still live on it.
        assert_eq!(c.delete(3), vec![(5150, Some(Some("a.exe")))]);
        // Unresolved alone is a decided shared answer, and its
        // delete removes the key for good.
        assert_eq!(
            c.establish_unresolved(4, vec![5151]),
            vec![(5151, Some(None))]
        );
        assert_eq!(c.delete(4), vec![(5151, None)]);
        assert_eq!(c.delete(1), vec![(5150, None)]);
        assert_eq!(c.len(), 0);
    }

    #[test]
    fn a_dead_flow_session_rolls_its_claims_back() {
        // A session's table: one app's port, one port two apps
        // shared (poisoned), one more app's port.
        let mut table: HashMap<u16, Option<&str>> = HashMap::new();
        table.insert(443, Some("a.exe"));
        table.insert(5353, None);
        table.insert(8080, Some("b.exe"));
        // The handle ends: every claim rolls back, counted.
        assert_eq!(rollback_flow_table(&mut table), 3);
        assert!(table.is_empty());
        for port in [443, 5353, 8080] {
            assert_eq!(port_owner(&table, &port), PortOwner::Absent);
        }
        // Rolling back an already-empty table is a no-op, so
        // teardown can run it unconditionally (asked stop,
        // dead handle, panicked thread alike).
        assert_eq!(rollback_flow_table(&mut table), 0);
        // The next session's first claim on a reused port
        // attributes to the app that holds it now: the old
        // owner is gone and the old shared poison does not
        // block the port forever.
        claim_port(&mut table, 5353, "c.exe");
        claim_port(&mut table, 443, "c.exe");
        assert_eq!(port_owner(&table, &5353), PortOwner::App(&"c.exe"));
        assert_eq!(port_owner(&table, &443), PortOwner::App(&"c.exe"));
    }

    #[test]
    fn acting_requires_the_same_process_on_the_handle() {
        // Same process on the handle that will be acted on.
        assert!(may_act(100, Some(100)));
        // Pid recycled: the handle holds a different process.
        assert!(!may_act(100, Some(200)));
        // Handle unreadable or process already gone.
        assert!(!may_act(100, None));
        // Unknown identity (0 sentinel) never acts, even if the
        // handle also reports 0.
        assert!(!may_act(0, Some(0)));
        assert!(!may_act(0, None));
    }

    #[test]
    fn ending_explorer_never_expands_to_the_apps_it_launched() {
        // The shell, any case, either separator: root only.
        assert!(!kill_expands_to_children("c:\\windows\\explorer.exe"));
        assert!(!kill_expands_to_children("C:\\Windows\\EXPLORER.EXE"));
        assert!(!kill_expands_to_children("c:/windows/explorer.exe"));
        assert!(!kill_expands_to_children("explorer.exe"));
        // Ordinary apps keep their tree: helpers end with them.
        assert!(kill_expands_to_children("c:\\apps\\chrome.exe"));
        // Near-names are not the shell.
        assert!(kill_expands_to_children("c:\\windows\\explorer2.exe"));
        assert!(kill_expands_to_children("c:\\explorer.exe\\app.exe"));
    }

    #[test]
    fn a_recycled_child_pid_is_not_the_snapshot_child() {
        // The snapshot's child: born after the parent instance,
        // still wearing the snapshot's name (any case).
        assert!(is_snapshot_child(100, 150, "helper.exe", "Helper.EXE"));
        assert!(is_snapshot_child(100, 100, "helper.exe", "helper.exe"));
        // Born before the parent instance: the parent pid was
        // recycled to a younger process, so this is not its
        // child however the name reads.
        assert!(!is_snapshot_child(100, 99, "helper.exe", "helper.exe"));
        // The pid now holds a differently named app.
        assert!(!is_snapshot_child(100, 150, "helper.exe", "other.exe"));
        // The hole name+age cannot close: a same-named app in
        // another folder took the recycled pid and passes both
        // checks. A second snapshot places it under whoever
        // launched it, not under the claimed parent.
        assert!(is_snapshot_child(100, 500, "helper.exe", "helper.exe"));
        assert!(!snapshot_still_names_child(
            42,
            "helper.exe",
            Some((7, "helper.exe"))
        ));
        // The real child is still under the same parent with
        // the same name in the second snapshot.
        assert!(snapshot_still_names_child(
            42,
            "helper.exe",
            Some((42, "HELPER.EXE"))
        ));
        // Same parent, different name; and gone from the second
        // snapshot entirely: neither may end.
        assert!(!snapshot_still_names_child(
            42,
            "helper.exe",
            Some((42, "other.exe"))
        ));
        assert!(!snapshot_still_names_child(42, "helper.exe", None));
        // Parent identity: exited or same process keeps the
        // claim, a recycled parent pid drops it.
        assert!(claim_parent_ok(7, None));
        assert!(claim_parent_ok(7, Some(7)));
        assert!(!claim_parent_ok(7, Some(8)));
    }

    #[test]
    fn critical_system_processes_are_never_ended() {
        // Microsoft's critical list, bare and as paths, any case.
        for n in [
            "smss.exe",
            "csrss.exe",
            "wininit.exe",
            "logonui.exe",
            "lsass.exe",
            "services.exe",
            "winlogon.exe",
            "System",
            "svchost.exe",
        ] {
            assert!(never_kill(n), "{n}");
        }
        assert!(never_kill("C:\\Windows\\System32\\svchost.exe"));
        assert!(never_kill("c:/windows/system32/LOGONUI.EXE"));
        assert!(never_kill("Memory Compression"));
        assert!(never_kill("Secure System"));
        assert!(never_kill("Registry"));
        // Ordinary apps and near-names still end normally.
        assert!(!never_kill("c:\\apps\\chrome.exe"));
        assert!(!never_kill("svchost2.exe"));
        assert!(!never_kill("c:\\svchost.exe\\app.exe"));
        assert!(!never_kill("explorer.exe"));
    }

    #[test]
    fn long_paths_grow_the_buffer_once_to_the_maximum() {
        // First try, then one jump to the UNICODE_STRING max.
        assert_eq!(next_path_buf(PATH_BUF_FIRST), Some(32_767));
        assert_eq!(next_path_buf(260), Some(32_767));
        // Already at (or past) the max: no path is longer,
        // so a further failure is real, not a size problem.
        assert_eq!(next_path_buf(32_767), None);
        assert_eq!(next_path_buf(65_536), None);
    }

    #[test]
    fn recycled_pid_never_charges_the_new_app() {
        // Same process still holding the pid.
        assert_eq!(
            charge(Some((100, "c:\\a.exe")), Some((100, "c:\\a.exe"))),
            Charge::Current
        );
        // Same app restarted on the recycled pid.
        assert_eq!(
            charge(Some((100, "c:\\a.exe")), Some((200, "c:\\a.exe"))),
            Charge::Current
        );
        // A different app took the pid: split unknowable.
        assert_eq!(
            charge(Some((100, "c:\\a.exe")), Some((200, "c:\\b.exe"))),
            Charge::Ambiguous
        );
        // Exited with bytes still in flight: its own app.
        assert_eq!(charge(Some((100, "c:\\a.exe")), None), Charge::Known);
        // First sight, and never seen at all.
        assert_eq!(charge(None, Some((100, "c:\\a.exe"))), Charge::Current);
        assert_eq!(charge(None, None), Charge::Unknown);
    }

    #[test]
    fn a_steady_pid_record_is_not_re_copied_every_tick() {
        let mut map: HashMap<u32, (u64, String, String)> = HashMap::new();
        assert!(record_pid(&mut map, 7, 100, "c:\\a.exe", "a.exe"));
        let (path_ptr, name_ptr) = {
            let (_, p, n) = &map[&7];
            (p.as_ptr(), n.as_ptr())
        };
        // Same process again: no write, same buffers.
        assert!(!record_pid(&mut map, 7, 100, "c:\\a.exe", "a.exe"));
        let (_, p, n) = &map[&7];
        assert_eq!((p.as_ptr(), n.as_ptr()), (path_ptr, name_ptr));
        // A restart on the pid, a different app, and a rename
        // each rewrite the record.
        assert!(record_pid(&mut map, 7, 200, "c:\\a.exe", "a.exe"));
        assert!(record_pid(&mut map, 7, 200, "c:\\b.exe", "b.exe"));
        assert!(record_pid(&mut map, 7, 200, "c:\\b.exe", "bee.exe"));
        assert_eq!(map[&7], (200, "c:\\b.exe".into(), "bee.exe".into()));
        assert!(!record_pid(&mut map, 7, 200, "c:\\b.exe", "bee.exe"));
    }

    #[test]
    fn only_fully_qualified_file_paths_can_carry_a_rule() {
        // What Airo itself writes: absolute local image
        // paths and their long-path form.
        for p in [
            "c:\\windows\\system32\\svchost.exe",
            "d:\\a b\\x.exe",
            "\\\\?\\c:\\very\\long\\app.exe",
        ] {
            assert!(is_rule_path(p), "{p}");
        }
        // The kernel pseudo-app, relative and drive-relative
        // names (resolved against the launch folder, not the
        // app the rule reads as), root-relative, UNC shares,
        // dot components, alternate-stream colons, wildcards
        // and trailing separators are not program files.
        for p in [
            "system",
            "chrome.exe",
            "apps\\chrome.exe",
            "c:chrome.exe",
            "\\chrome.exe",
            "c:\\",
            "\\\\server\\share",
            "\\\\server\\share\\app.exe",
            "\\\\?\\UNC\\server\\share\\app.exe",
            "c:\\apps\\..\\chrome.exe",
            "c:\\apps\\.\\chrome.exe",
            "c:\\apps\\chrome.exe:stream",
            "c:\\apps\\*.exe",
            "c:/apps/chrome.exe",
            "c:\\apps\\chrome.exe\\",
            "",
        ] {
            assert!(!is_rule_path(p), "{p}");
        }
    }

    #[test]
    fn frag_cache_exact_ports_expiry_and_bound() {
        let src = [10u8; 16];
        let dst = [93u8; 16];
        let key = (false, 17u8, src, dst, 0x1234u32);
        let t0 = 1_000_000_000u64;
        let mut c = FragCache::default();
        assert_eq!(c.lookup(&key, t0), None);
        c.seed(key, 5001, 53, t0);
        assert_eq!(c.len(), 1);
        assert_eq!(c.lookup(&key, t0), Some((5001, 53)));
        // The reverse direction is a different datagram: it
        // must seed from its own first fragment.
        let rev = (false, 17u8, dst, src, 0x1234u32);
        assert_eq!(c.lookup(&rev, t0), None);
        // A different IP ID likewise.
        assert_eq!(c.lookup(&(false, 17, src, dst, 0x1235), t0), None);
        // Inside the window at TTL-1, gone at exactly TTL, and
        // the lookup does not extend the seed.
        assert_eq!(c.lookup(&key, t0 + FRAG_TTL_NS - 1), Some((5001, 53)));
        assert_eq!(c.lookup(&key, t0 + FRAG_TTL_NS), None);
        assert_eq!(c.len(), 0);
        // Re-seeding the same key replaces the ports.
        c.seed(key, 5001, 53, t0);
        c.seed(key, 6002, 443, t0 + 1);
        assert_eq!(c.len(), 1);
        assert_eq!(c.lookup(&key, t0 + 1), Some((6002, 443)));
        // Bound: 1025 distinct datagrams hold exactly 1024,
        // the oldest seed evicted, the newest kept.
        let mut c = FragCache::default();
        for i in 0..(FRAG_CACHE_MAX as u32 + 1) {
            c.seed((false, 17, src, dst, i), 4000, 53, t0 + i as u64);
        }
        assert_eq!(c.len(), FRAG_CACHE_MAX);
        assert_eq!(c.lookup(&(false, 17, src, dst, 0), t0 + 2000), None);
        assert_eq!(
            c.lookup(&(false, 17, src, dst, FRAG_CACHE_MAX as u32), t0 + 2000),
            Some((4000, 53))
        );
        // Re-seeding refreshes eviction order exactly: fill,
        // re-seed the oldest, add one more — the second-oldest
        // goes, the re-seeded entry stays.
        let mut c = FragCache::default();
        for i in 0..FRAG_CACHE_MAX as u32 {
            c.seed((false, 17, src, dst, i), 4000, 53, t0 + i as u64);
        }
        c.seed((false, 17, src, dst, 0), 5001, 53, t0 + 5000);
        assert_eq!(c.len(), FRAG_CACHE_MAX);
        c.seed((false, 17, src, dst, 9999), 4000, 53, t0 + 5001);
        assert_eq!(c.len(), FRAG_CACHE_MAX);
        assert_eq!(c.lookup(&(false, 17, src, dst, 1), t0 + 5002), None);
        assert_eq!(
            c.lookup(&(false, 17, src, dst, 0), t0 + 5002),
            Some((5001, 53))
        );
        assert_eq!(
            c.lookup(&(false, 17, src, dst, 9999), t0 + 5002),
            Some((4000, 53))
        );
        // Expired entries leave before live ones and never
        // block a fresh seed: a table full of expired seeds
        // takes the new datagram, stays at the bound, and the
        // fresh entry is lookup-able while the expired rest
        // still refuse on TTL.
        let mut c = FragCache::default();
        for i in 0..FRAG_CACHE_MAX as u32 {
            c.seed((false, 17, src, dst, i), 4000, 53, t0);
        }
        c.seed((false, 17, src, dst, 7777), 6002, 443, t0 + FRAG_TTL_NS);
        assert_eq!(c.len(), FRAG_CACHE_MAX);
        assert_eq!(
            c.lookup(&(false, 17, src, dst, 7777), t0 + FRAG_TTL_NS),
            Some((6002, 443))
        );
        assert_eq!(
            c.lookup(&(false, 17, src, dst, 500), t0 + FRAG_TTL_NS),
            None
        );
        // Re-seeding one datagram forever grows neither the
        // map nor the order queue past its compaction bound.
        let mut c = FragCache::default();
        for i in 0..10_000u64 {
            c.seed(key, 5001, 53, t0 + i);
        }
        assert_eq!(c.len(), 1);
        assert!(c.order_len() <= FRAG_CACHE_MAX * 2, "{}", c.order_len());
        assert_eq!(c.lookup(&key, t0 + 9999), Some((5001, 53)));
    }
}
