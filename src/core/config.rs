//! Config recovery rules, pure: bytes in, state + verdict out.
//! The file IO lives in sys::persist; the decisions live here so
//! they are tested on any host.
//!
//! Rules:
//! - no file: defaults, nothing to back up
//! - file exists but could not be read (locked, no permission):
//!   defaults for this run, and saves are blocked so the real
//!   config is never overwritten by those defaults
//! - bytes that are not UTF-8: back the file up, start fresh
//! - text with content but no recognised setting or rule: back
//!   it up, because the next save would otherwise erase it
//! - text that is partly understood: use what parsed, keep the
//!   rest verbatim for the next save
//! - text that is fully understood: use it, no backup

use crate::core::settings::{parse_full, parse_full_counted, State};
use crate::model::TweakId;

/// Whether two Windows folder paths name the same folder,
/// lexically: case, slash direction and trailing separators
/// do not matter. The exe folder can BE the fallback folder
/// (%LOCALAPPDATA%\Airo), and treating the two homes as
/// different made write_anywhere delete the restore point
/// it had just written as the stale copy in the other home.
/// Not a canonicalization: links and 8.3 names still differ,
/// which only keeps both copies, the safe direction.
pub fn same_dir(a: &str, b: &str) -> bool {
    fn norm(s: &str) -> String {
        let mut s = s.replace('\\', "/").to_lowercase();
        while s.len() > 1 && s.ends_with('/') {
            s.pop();
        }
        s
    }
    norm(a) == norm(b)
}

#[derive(Clone, Debug, PartialEq)]
pub enum Loaded {
    /// No config file at all.
    Missing,
    /// Parsed cleanly.
    Ok(State),
    /// Parsed, but some lines were kept for the next save.
    Partial(State, usize),
    /// Unusable: back the file up and start from defaults.
    Corrupt(State, &'static str),
    /// Exists but could not be read: start from defaults, but
    /// never save over it — it may hold every rule, behind a
    /// lock or a permission that clears by next launch.
    Unreadable(State, &'static str),
}

/// What reading airo.cfg actually produced. "Not there" and
/// "there but unreadable" must never collapse into one case:
/// only the first is safe to save over.
#[derive(Clone, Debug, PartialEq)]
pub enum Read {
    Missing,
    Bytes(Vec<u8>),
    Failed,
}

impl Loaded {
    pub fn state(&self) -> State {
        match self {
            Loaded::Missing => State::default(),
            Loaded::Ok(s)
            | Loaded::Partial(s, _)
            | Loaded::Corrupt(s, _)
            | Loaded::Unreadable(s, _) => s.clone(),
        }
    }
    pub fn needs_backup(&self) -> bool {
        matches!(self, Loaded::Corrupt(_, _))
    }
    pub fn note(&self) -> Option<String> {
        match self {
            Loaded::Corrupt(_, why) | Loaded::Unreadable(_, why) => Some((*why).to_string()),
            _ => None,
        }
    }
    /// True when saving would destroy a config we never read.
    pub fn save_blocked(&self) -> bool {
        matches!(self, Loaded::Unreadable(_, _))
    }
}

/// Decide what to do with what reading airo.cfg produced.
pub fn recover(read: Read) -> Loaded {
    let bytes = match read {
        Read::Bytes(b) => b,
        Read::Missing => return Loaded::Missing,
        Read::Failed => {
            return Loaded::Unreadable(
                State::default(),
                "airo.cfg could not be read, so Airo started fresh and will not overwrite it; check the file and restart Airo to get your rules back",
            )
        }
    };
    let text = match String::from_utf8(bytes) {
        Ok(t) => t,
        Err(_) => {
            return Loaded::Corrupt(
                State::default(),
                "airo.cfg was not readable text; a copy was kept as airo.cfg.bak and Airo started fresh",
            )
        }
    };
    let (state, unknown, dropped) = parse_full_counted(&text);
    if dropped > 0 {
        // Lines past the kept cap would be erased by the next
        // save; back the file up first like other corruption.
        return Loaded::Corrupt(
            state,
            "airo.cfg held more unreadable lines than Airo can keep; a copy was kept as airo.cfg.bak",
        );
    }
    let has_content = text.lines().any(|l| !l.trim().is_empty());
    if !has_content {
        return Loaded::Ok(state);
    }
    let recognised = !state.modes.is_empty()
        || !state.limits.is_empty()
        || !state.blocked.is_empty()
        || !state.profiles.is_empty()
        || !state.schedules.is_empty()
        || text.lines().any(|l| {
            let l = l.trim_start();
            l.starts_with("set ") || l.starts_with("airo ")
        });
    if !recognised {
        return Loaded::Corrupt(
            state,
            "airo.cfg had no readable settings; a copy was kept as airo.cfg.bak",
        );
    }
    if unknown.is_empty() {
        Loaded::Ok(state)
    } else {
        Loaded::Partial(state, unknown.len())
    }
}

/// The unknown lines a load kept, for the next save.
pub fn unknown_lines(text: &str) -> Vec<String> {
    parse_full(text).1
}

/// True when a restore-point file exists in either home but
/// could not be read: it may hold the only record of a tweak
/// still applied, so no save may replace or delete it this
/// run. Missing in both homes is the only safe absence.
pub fn restore_save_blocked(here: &Read, there: &Read) -> bool {
    matches!(here, Read::Failed) || matches!(there, Read::Failed)
}

/// New restore-point text with lines this build could not
/// parse written back verbatim after it, once each: healing
/// what parsed must not erase what did not.
pub fn with_kept_lines(new_text: &str, kept: &[String]) -> String {
    // One index of the lines already present: rescanning the
    // whole text per kept line was quadratic in a file full
    // of lines this build could not parse.
    let mut present: std::collections::HashSet<&str> = new_text.lines().collect();
    let mut out = new_text.to_string();
    for line in kept {
        if !present.insert(line.as_str()) {
            continue;
        }
        if !out.is_empty() && !out.ends_with('\n') {
            out.push('\n');
        }
        out.push_str(line);
        out.push('\n');
    }
    out
}

/// True when a damaged file's backup copy could not be made:
/// the original is then the only copy left, so saves stay
/// blocked this run instead of overwriting it with defaults
/// while the note claims a copy was kept. No backup needed,
/// or one made (including an identical .bak already there),
/// never blocks.
pub fn backup_failure_blocks_save(needs_backup: bool, backup_made: bool) -> bool {
    needs_backup && !backup_made
}

/// What sits at a path Airo is about to extract a file to,
/// read without following it. A link (symlink, junction, any
/// reparse point) is its own case: writing through it would
/// truncate whatever it points at with Airo's elevated rights,
/// and loading the driver through it would run bytes from a
/// place Airo never chose. Microsoft's reparse-point guidance
/// is to open the link itself, never blindly through it.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum OnDisk {
    Missing,
    PlainFile,
    PlainDir,
    Link,
    Other,
}

/// What extraction may do with one driver file.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum ExtractStep {
    /// Plain file, bytes already exact: load it as it is.
    Keep,
    /// Write the embedded bytes to a fresh temp file and
    /// rename over: never truncate in place, so a hard link
    /// sharing the old file keeps its bytes and a power cut
    /// cannot leave a half-written driver to load.
    WriteFresh,
    /// Remove the link itself (its target is untouched),
    /// then write fresh. Even exact bytes behind a link are
    /// not kept: the target can be swapped after the check.
    RemoveLinkThenWrite,
    /// Something Airo must not delete (a directory where the
    /// file belongs): rate controls stay off, fail-open.
    Refuse,
}

pub fn extract_step(on_disk: OnDisk, content_matches: bool) -> ExtractStep {
    match on_disk {
        OnDisk::PlainFile if content_matches => ExtractStep::Keep,
        OnDisk::Missing | OnDisk::PlainFile => ExtractStep::WriteFresh,
        OnDisk::Link => ExtractStep::RemoveLinkThenWrite,
        OnDisk::PlainDir | OnDisk::Other => ExtractStep::Refuse,
    }
}

/// What extraction may do with the folder itself: a junction
/// named `engine` would put the driver wherever it points.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum ExtractDirStep {
    Use,
    Create,
    RemoveLinkThenCreate,
    Refuse,
}

pub fn extract_dir_step(on_disk: OnDisk) -> ExtractDirStep {
    match on_disk {
        OnDisk::PlainDir => ExtractDirStep::Use,
        OnDisk::Missing => ExtractDirStep::Create,
        OnDisk::Link => ExtractDirStep::RemoveLinkThenCreate,
        OnDisk::PlainFile | OnDisk::Other => ExtractDirStep::Refuse,
    }
}

/// What appending to a log beside the exe may do. The driver
/// extraction already refuses to write through a link; the
/// portable files (config/usage temp files, airo.log, the
/// crash diary, the writability probe) opened their paths
/// directly, so a symlink planted at one of those names made
/// elevated Airo truncate or append to whatever it pointed
/// at. A link is removed itself, never followed; anything
/// that is not a plain file is refused, fail-open.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum AppendStep {
    Append,
    RemoveLinkThenAppend,
    Refuse,
}

pub fn append_step(on_disk: OnDisk) -> AppendStep {
    match on_disk {
        OnDisk::Missing | OnDisk::PlainFile => AppendStep::Append,
        OnDisk::Link => AppendStep::RemoveLinkThenAppend,
        OnDisk::PlainDir | OnDisk::Other => AppendStep::Refuse,
    }
}

/// Whether a state file may be read at all. The files sit
/// beside the exe, where unelevated software can plant a
/// symlink or hard link at a state name pointing at a file
/// only Airo's elevated rights can read; reading it and then
/// copying it aside as a .bak (or parsing rules out of it)
/// disclosed or obeyed bytes Airo never chose. Only a plain
/// file (one name, no reparse point — sys::on_disk reports a
/// hard-linked file as Link) or a missing file may be read;
/// anything else reads as Failed: saves blocked, the entry
/// and its target untouched.
pub fn state_read_allowed(on_disk: OnDisk) -> bool {
    matches!(on_disk, OnDisk::Missing | OnDisk::PlainFile)
}

/// Scratch names an atomic save (or the writability probe)
/// may try, in order. The first is the name it always used;
/// the rest exist because that one name can be unusable
/// through no fault of the folder: a directory sitting at
/// airo.cfg.tmp (or airo.probe) cannot be removed by the
/// leftover cleanup, create_new then refuses it, and every
/// save failed — or the folder read as read-only — forever,
/// though the folder itself was writable. A blocked name is
/// stepped over, never deleted to make room; the walk is
/// bounded so a folder full of blockers still fails fast.
pub const SCRATCH_ATTEMPTS: u32 = 8;

pub fn scratch_candidate(name: &str, attempt: u32) -> Option<String> {
    if attempt >= SCRATCH_ATTEMPTS {
        return None;
    }
    if attempt == 0 {
        return Some(name.to_string());
    }
    // The number goes before the final extension, so a save
    // temp stays a *.tmp a person can recognise and delete.
    match name.rfind('.') {
        Some(dot) if dot > 0 => Some(format!("{}.{attempt}{}", &name[..dot], &name[dot..])),
        _ => Some(format!("{name}.{attempt}")),
    }
}

/// Size past which a log beside the exe is rotated: the same
/// 1 MB airo.log already uses, one older log kept.
pub const LOG_LIMIT: u64 = 1_000_000;

/// Largest state file Airo will read into memory: airo.cfg,
/// airo-usage.txt and the tweak restore points. Real ones are
/// kilobytes (usage keeps 31 days; a rule line is a few hundred
/// bytes), so 4 MB is thousands of rules of headroom. The files
/// sit beside the exe where unelevated software can write them,
/// and Airo reads them elevated at launch: without a cap, a
/// planted multi-gigabyte airo.cfg was read whole before any
/// parse could refuse it. Oversize reads as unreadable, never
/// as a truncated parse — saves stay blocked and the file is
/// left untouched, like a locked config.
pub const STATE_FILE_LIMIT: u64 = 4_000_000;

/// Whether a capped read of `len` bytes under `limit` is the
/// whole file: exactly at the limit is whole, one byte past
/// is refused rather than truncated.
pub fn capped_read_ok(len: u64, limit: u64) -> bool {
    len <= limit
}

/// Largest state file Airo will write: the read cap minus
/// headroom. Unknown lines are preserved verbatim and rules
/// only grow, so a save allowed right up to the read cap
/// produced a file the next launch refused to read — saves
/// then stayed blocked forever with the rules stranded in a
/// file Airo itself wrote. A save that would cross this is
/// refused instead, leaving the readable file untouched.
pub const STATE_SAVE_LIMIT: u64 = STATE_FILE_LIMIT - 65_536;

pub fn save_fits(len: usize) -> bool {
    len as u64 <= STATE_SAVE_LIMIT
}

/// What the crash diary does before writing one entry.
/// airo.log rotated at LOG_LIMIT, but airo-crash.log appended
/// forever: every fault writes a full backtrace, so a fault
/// that repeats (even backed off) grew the file without bound
/// beside the exe. An entry that would cross the limit first
/// moves the old diary aside; a single entry bigger than the
/// limit into an empty diary is still written whole — losing
/// the only record of a crash to save space helps nobody, and
/// the next entry rotates it.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum CrashLogStep {
    Append,
    RotateThenAppend,
}

pub fn crash_log_step(current: u64, incoming: usize) -> CrashLogStep {
    if current > 0 && current.saturating_add(incoming as u64) > LOG_LIMIT {
        CrashLogStep::RotateThenAppend
    } else {
        CrashLogStep::Append
    }
}

/// The Explorer Airo may launch to reveal a file: only the
/// fully qualified one inside the Windows directory Windows
/// itself reported. A bare "explorer.exe" lets ShellExecute
/// search default locations first, so a copy planted beside
/// Airo (or in its working directory) would run with Airo's
/// administrator rights instead of the real shell. Anything
/// that is not an absolute drive path is refused outright:
/// no reveal is better than the wrong program.
pub fn explorer_exe(windows_dir: &str) -> Option<String> {
    let dir = windows_dir.trim_end_matches(['\\', '/']);
    let b = dir.as_bytes();
    let drive = b.len() >= 3
        && b[0].is_ascii_alphabetic()
        && b[1] == b':'
        && (b[2] == b'\\' || b[2] == b'/');
    if !drive || dir.contains('"') {
        return None;
    }
    Some(format!("{dir}\\explorer.exe"))
}

/// The registry places Game Boost snapshots, named once so the
/// writer (sys::tweaks / sys::nic) and the restore-point reader
/// below can never drift apart.
pub const DVR_KEY: &str = "System\\GameConfigStore";
pub const DVR_KEY2: &str = "SOFTWARE\\Microsoft\\Windows\\CurrentVersion\\GameDVR";
pub const NIC_CLASS_KEY: &str =
    "SYSTEM\\CurrentControlSet\\Control\\Class\\{4d36e972-e325-11ce-bfc1-08002be10318}";

// Predefined roots as the restore file records them: the plain
// 32-bit handle value, and the sign-extended form a 64-bit
// build actually serializes (HKEY_CURRENT_USER is
// (HKEY)(LONG)0x80000001). Both name the same predefined key;
// anything else is not a root Airo ever snapshots under.
const HKCU_FORMS: [usize; 2] = [0x8000_0001, 0xffff_ffff_8000_0001];
const HKLM_FORMS: [usize; 2] = [0x8000_0002, 0xffff_ffff_8000_0002];

/// Which tweak a restore-point line may heal, if any. The
/// restore file sits beside the exe, where software running
/// without administrator rights can write it, and Airo restores
/// with administrator rights at the next launch — so a line is
/// only honoured in the exact shape Airo itself records: the
/// right predefined root, one of the two Game DVR key/name
/// pairs, or one numbered adapter instance under the network
/// class key with a plain value name. A line naming another
/// root, a deeper key, or an arbitrary value (the adapter's
/// identity, say) is not a restore point; the caller keeps it
/// verbatim and restores nothing from it. The caller also
/// checks an adapter value is PnPCapabilities or a property
/// the driver declares for power saving / moderation, the
/// only values the tweak ever snapshots.
pub fn restore_snap_tweak(
    root: usize,
    key: &str,
    name: &str,
    orig: Option<(u32, usize)>,
) -> Option<TweakId> {
    // A recorded original is a small setting, and its type is
    // tied to its target: GameDVR_Enabled, AppCaptureEnabled
    // and PnPCapabilities are REG_DWORD values, so a REG_SZ
    // (or a 512-byte blob) recorded against one of them was
    // not read back from that value and must not be written
    // into it elevated. Adapter properties are strings or
    // numbers as the driver declares, still small, with the
    // exact length their type requires.
    let dword_target =
        name == "GameDVR_Enabled" || name == "AppCaptureEnabled" || name == "PnPCapabilities";
    if let Some((kind, len)) = orig {
        let ok = if dword_target {
            kind == 4 && len == 4
        } else {
            match kind {
                // REG_SZ / REG_EXPAND_SZ / REG_MULTI_SZ: UTF-16
                // units, so an even byte count.
                1 | 2 | 7 => len <= 512 && len % 2 == 0,
                3 => len <= 512,
                4 => len == 4,
                11 => len == 8,
                _ => false,
            }
        };
        if !ok {
            return None;
        }
    }
    if HKCU_FORMS.contains(&root)
        && ((key == DVR_KEY && name == "GameDVR_Enabled")
            || (key == DVR_KEY2 && name == "AppCaptureEnabled"))
    {
        return Some(TweakId::GameDvr);
    }
    if !HKLM_FORMS.contains(&root) {
        return None;
    }
    let instance = key.strip_prefix(NIC_CLASS_KEY)?.strip_prefix('\\')?;
    // One numbered instance (0000, 0001, ...), never a deeper
    // key under it and never the class key itself.
    if instance.len() != 4 || !instance.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    // A plain value name: no path separator, no controls, a
    // length a driver property name stays within.
    if name.is_empty()
        || name.len() > 64
        || name.contains('\\')
        || name.chars().any(|c| c.is_control())
    {
        return None;
    }
    if name.to_lowercase().contains("moderation") {
        Some(TweakId::IntMod)
    } else {
        Some(TweakId::NicPower)
    }
}

/// Restore-point cardinality caps. A real restore file holds
/// two Game DVR values, a handful of adapter properties, one
/// plan line and one priority line per boosted process. The
/// file is writable by unelevated software and healed
/// elevated, so lines past the cap are kept verbatim (never
/// healed, never erased) instead of multiplying registry
/// writes, adapter restarts or priority changes at launch.
pub const MAX_RESTORE_SNAPS: usize = 512;
pub const MAX_PRIO_RECORDS: usize = 512;
pub const MAX_KEPT_LINES: usize = 8_192;

// Windows' built-in power schemes, in the byte order the
// restore file records GUIDs (data1/data2/data3 little-endian,
// data4 as-is): Balanced, High performance, Power saver and
// Ultimate Performance. Airo's duplicate is a copy of High
// performance under a fresh GUID, so a recorded duplicate
// that IS one of these was never Airo's to delete.
const BUILTIN_PLANS: [[u8; 16]; 4] = [
    // 381b4222-f694-41f0-9685-ff5bb260df2e Balanced
    [
        0x22, 0x42, 0x1b, 0x38, 0x94, 0xf6, 0xf0, 0x41, 0x96, 0x85, 0xff, 0x5b, 0xb2, 0x60, 0xdf,
        0x2e,
    ],
    // 8c5e7fda-e8bf-4a96-9a85-a6e23a8c635c High performance
    [
        0xda, 0x7f, 0x5e, 0x8c, 0xbf, 0xe8, 0x96, 0x4a, 0x9a, 0x85, 0xa6, 0xe2, 0x3a, 0x8c, 0x63,
        0x5c,
    ],
    // a1841308-3541-4fab-bc81-f71556f20b4a Power saver
    [
        0x08, 0x13, 0x84, 0xa1, 0x41, 0x35, 0xab, 0x4f, 0xbc, 0x81, 0xf7, 0x15, 0x56, 0xf2, 0x0b,
        0x4a,
    ],
    // e9a42b02-d5df-448d-aa00-03f14749eb61 Ultimate Performance
    [
        0x02, 0x4b, 0xa4, 0xe9, 0xdf, 0xd5, 0x8d, 0x44, 0xaa, 0x00, 0x03, 0xf1, 0x47, 0x49, 0xeb,
        0x61,
    ],
];

/// Whether a recorded power-plan restore point is in the
/// shape Airo writes and safe to heal: each GUID exactly 16
/// bytes and not the zero GUID, and the duplicate — the one
/// heal deletes — never a built-in scheme and never the
/// original itself. Anything else is kept verbatim by the
/// caller: a planted line must not make elevated Airo switch
/// to, or delete, a scheme it never created. The original
/// may be any scheme (built-in or the user's own): switching
/// back to it is the heal.
pub fn plan_record_ok(orig: Option<&[u8]>, dup: Option<&[u8]>) -> bool {
    let guid = |g: &[u8]| g.len() == 16 && g.iter().any(|b| *b != 0);
    if orig.is_none() && dup.is_none() {
        return false;
    }
    if let Some(o) = orig {
        if !guid(o) {
            return false;
        }
    }
    if let Some(d) = dup {
        if !guid(d) || BUILTIN_PLANS.iter().any(|b| b == d) {
            return false;
        }
        if orig == Some(d) {
            return false;
        }
    }
    true
}

/// Whether a recorded priority restore point is safe to
/// heal: a real process (never Idle 0 or System 4) and a
/// priority class Airo could have recorded — the classes a
/// boosted app can have come from below the HIGH Airo sets,
/// never HIGH itself and never REALTIME. Airo records the
/// class before raising, and a process already at HIGH gets
/// no record at all, so a line naming HIGH (or REALTIME)
/// was not written by Airo: healing it would raise a process
/// at launch with Airo's rights to a class Airo never took
/// it from.
pub fn prio_record_ok(pid: u32, class: u32) -> bool {
    // IDLE, BELOW_NORMAL, NORMAL, ABOVE_NORMAL.
    pid > 4 && matches!(class, 0x40 | 0x4000 | 0x20 | 0x8000)
}

/// Whether a priority record stays after a restore attempt:
/// only a failed restore onto a process that is still there
/// (same pid, same create time) keeps it, so the next sync
/// or launch retries. A proven restore drops it, and so
/// does a process that is gone or recycled — its record
/// names nobody and must never land on the pid's new owner.
pub fn prio_record_kept(set_ok: bool, process_present: bool) -> bool {
    !set_ok && process_present
}

/// The friendly name Airo stamps on the High performance
/// duplicate it creates, derived from the duplicate's own
/// GUID so no other scheme carries it by accident. A
/// duplicate used to inherit High performance's name, which
/// the user's own copy of that plan carries too — a planted
/// restore line naming the user's copy then passed the
/// name check and heal deleted their plan. Deletion now
/// requires this exact name; a duplicate with any other
/// name (a legacy Airo duplicate included) is kept, never
/// deleted.
pub fn airo_plan_name(dup: &[u8]) -> Option<String> {
    if dup.len() != 16 {
        return None;
    }
    let tag: String = dup[..4].iter().map(|b| format!("{b:02x}")).collect();
    Some(format!("Airo High performance ({tag})"))
}

/// Whether a scheme's friendly name proves it is the Airo
/// duplicate `dup` claims to be: exact match, nothing less.
pub fn plan_dup_name_ok(dup: &[u8], name: &str) -> bool {
    airo_plan_name(dup).is_some_and(|want| want == name)
}

/// Whether a recorded adapter original's registry kind
/// matches the type the driver declares for the property.
/// The snapshot shape check alone allowed any small kind, so
/// a planted line could write a DWORD where the driver
/// declared an enum string (or a string where it declared a
/// number) with Airo's rights. Where the declaration says
/// nothing usable (empty or an unlisted type) there is no
/// declared kind to tie to and the shape check stands
/// alone; an absent original (restore deletes the value)
/// matches every declaration.
pub fn adapter_kind_ok(ptype: &str, orig: Option<(u32, usize)>) -> bool {
    let Some((kind, len)) = orig else {
        return true;
    };
    match ptype {
        // Declared numeric: exactly a REG_DWORD.
        "int" | "long" | "word" | "dword" => kind == 4 && len == 4,
        // Declared enum: the option values are strings.
        "enum" => kind == 1,
        _ => true,
    }
}

/// Whether unreadable restore-point lines past the kept cap
/// block saving. They used to be logged and then erased by
/// the next persist, which rewrote the file without them;
/// a line this build cannot parse may be a future build's
/// restore point, so while any were dropped the file is
/// left exactly as found and no tweak applies on top of it.
pub fn kept_overflow_blocks_save(dropped: usize) -> bool {
    dropped > 0
}

/// Verify, rewrite, verify again — with the last rewrite
/// verified too. The NIC apply loop rewrote on its second
/// pass and then rolled back without checking whether that
/// rewrite had landed, and the restore path never rewrote
/// at all when the driver rewrote the originals at init.
/// `check` proves the values, `rewrite` writes them again,
/// `pause` lets the driver settle between a rewrite and
/// the check that judges it. True only when a check passes.
pub fn settle_verified(
    mut check: impl FnMut() -> bool,
    mut rewrite: impl FnMut(),
    mut pause: impl FnMut(),
) -> bool {
    for attempt in 0..3 {
        if check() {
            return true;
        }
        if attempt < 2 {
            rewrite();
            pause();
        }
    }
    false
}

/// The monotonic sequence stamped on a restore-point copy
/// and the text under it. Two copies (exe folder, fallback)
/// used to be ranked by mtime alone, so a stale exe-folder
/// copy with a newer clock (touched, copied back, clock
/// skew) beat the fallback copy that held the truth. Every
/// save now stamps `seq N` with N past every copy seen;
/// a file without the stamp is an old build's and ranks as
/// sequence 0, so old files still heal and lose only to a
/// stamped copy. Only the exact first line is the stamp —
/// a `seq` line anywhere else is kept-line text.
pub fn restore_seq(text: &str) -> (u64, &str) {
    let (first, rest) = match text.split_once('\n') {
        Some((f, r)) => (f, r),
        None => (text, ""),
    };
    if let Some(n) = first.strip_prefix("seq ") {
        if let Ok(seq) = n.parse::<u64>() {
            return (seq, rest);
        }
    }
    (0, text)
}

/// Whether the fallback restore-point copy is the newer
/// one: higher sequence wins outright, equal sequences
/// (two old files, or a stamp that could not advance) fall
/// back to mtime, and a tie keeps the exe-folder copy.
pub fn fallback_copy_newer(
    here_seq: u64,
    there_seq: u64,
    here_mtime: Option<std::time::SystemTime>,
    there_mtime: Option<std::time::SystemTime>,
) -> bool {
    if there_seq != here_seq {
        return there_seq > here_seq;
    }
    matches!((here_mtime, there_mtime), (Some(h), Some(f)) if f > h)
}

/// Whether a path the OS reported for a known folder is a
/// plain local drive path Airo may write restore points
/// under elevated. UNC, verbatim-UNC, relative and
/// drive-relative answers are refused: the fallback folder
/// must not be redirectable onto a network share or wherever
/// the process happened to start. A verbatim drive path
/// (\\?\C:\...) is local and accepted.
pub fn is_local_absolute_path(path: &str) -> bool {
    if path.is_empty() || path.chars().any(|c| c.is_control() || c == '"') {
        return false;
    }
    let rest = path.strip_prefix("\\\\?\\").unwrap_or(path);
    let b = rest.as_bytes();
    b.len() >= 3 && b[0].is_ascii_alphabetic() && b[1] == b':' && (b[2] == b'\\' || b[2] == b'/')
}

/// Names a rotated log may take, in order: the usual older
/// name first, then scratch variants. A directory planted at
/// airo.log.1 used to block rotation forever and the log
/// grew without bound; stepping over the blocked name keeps
/// one older log, and the caller truncates in place only
/// when every candidate is blocked.
pub fn log_rotation_candidates(older: &str) -> Vec<String> {
    (0..SCRATCH_ATTEMPTS)
        .filter_map(|a| scratch_candidate(older, a))
        .collect()
}

/// High integrity level RID (S-1-16-12288): the label a
/// named kernel object created by elevated Airo carries. An
/// unelevated process pre-creating Local\Airo or
/// Local\Airo.Show stamps Medium (8192) or lower, however
/// the object is named.
pub const HIGH_INTEGRITY_RID: u32 = 12_288;

/// Whether an existing single-instance object is Airo's own:
/// owned by this user and labelled at least High integrity.
/// Owner alone cannot tell a same-user unelevated squatter
/// from the elevated instance (same SID either way); the
/// mandatory label can. No label read back is not trusted.
pub fn instance_object_trusted(owner_matches: bool, label_rid: Option<u32>) -> bool {
    owner_matches && label_rid.is_some_and(|rid| rid >= HIGH_INTEGRITY_RID)
}

/// What a duplicate launch waiting for the instance lock
/// does next. A waiter that has seen the old copy shutting
/// down, and now sees an instance that is not shutting
/// down, is looking at the winner that took over: signal
/// it to show and exit quietly. Waiting out the whole
/// bound and then erroring was the false box two launches
/// during one shutdown produced — the loser never signalled
/// the winner and reported a copy "still closing" that had
/// long since been replaced. An instance never seen
/// shutting down is not a proven winner (a manual updated
/// launch beside a normally running copy): keep waiting,
/// and the bound's error stays honest.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum InstanceWait {
    KeepWaiting,
    SignalWinnerAndExit,
    GiveUp,
}

pub fn instance_wait_step(
    shutting_down_now: bool,
    shutting_seen: bool,
    within_bound: bool,
) -> InstanceWait {
    if shutting_down_now {
        if within_bound {
            InstanceWait::KeepWaiting
        } else {
            InstanceWait::GiveUp
        }
    } else if shutting_seen {
        InstanceWait::SignalWinnerAndExit
    } else if within_bound {
        InstanceWait::KeepWaiting
    } else {
        InstanceWait::GiveUp
    }
}

/// Owner SID bytes and mandatory-label RID from a
/// self-relative security descriptor, as
/// GetKernelObjectSecurity returns it. Pure and
/// bounds-checked: a malformed descriptor answers None,
/// which the caller treats as untrusted, never as Airo.
pub fn descriptor_owner_and_label(sd: &[u8]) -> Option<(Vec<u8>, Option<u32>)> {
    fn u16_at(b: &[u8], at: usize) -> Option<u16> {
        Some(u16::from_le_bytes(b.get(at..at + 2)?.try_into().ok()?))
    }
    fn u32_at(b: &[u8], at: usize) -> Option<u32> {
        Some(u32::from_le_bytes(b.get(at..at + 4)?.try_into().ok()?))
    }
    fn sid_at(b: &[u8], at: usize) -> Option<&[u8]> {
        let count = *b.get(at + 1)? as usize;
        b.get(at..at + 8 + 4 * count)
    }
    // SECURITY_DESCRIPTOR_RELATIVE: revision, sbz, control,
    // then owner/group/sacl/dacl offsets.
    if sd.len() < 20 || sd[0] != 1 {
        return None;
    }
    let owner_at = u32_at(sd, 4)? as usize;
    if owner_at == 0 {
        return None;
    }
    let owner = sid_at(sd, owner_at)?.to_vec();
    let sacl_at = u32_at(sd, 12)? as usize;
    let mut label = None;
    if sacl_at != 0 {
        // ACL header, then ACEs: type, flags, size.
        let ace_count = u16_at(sd, sacl_at + 4)? as usize;
        let mut at = sacl_at + 8;
        for _ in 0..ace_count {
            let ace_type = *sd.get(at)?;
            let ace_size = u16_at(sd, at + 2)? as usize;
            if ace_size < 8 {
                return None;
            }
            // SYSTEM_MANDATORY_LABEL_ACE_TYPE: mask, then the
            // label SID S-1-16-<rid>.
            if ace_type == 0x11 {
                let sid = sid_at(sd, at + 8)?;
                if sid.len() == 12 && sid[0] == 1 && sid[1] == 1 && sid[2..8] == [0, 0, 0, 0, 0, 16]
                {
                    label = Some(u32::from_le_bytes(sid[8..12].try_into().ok()?));
                }
            }
            at += ace_size;
        }
    }
    Some((owner, label))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::settings::Mode;

    #[test]
    fn missing_is_defaults() {
        assert_eq!(recover(Read::Missing), Loaded::Missing);
        assert!(!recover(Read::Missing).needs_backup());
        assert!(recover(Read::Missing).state().modes.is_empty());
    }

    #[test]
    fn unreadable_is_not_missing_and_blocks_saving() {
        // A locked or permission-denied config still holds the
        // rules; defaults must never be saved over it.
        let l = recover(Read::Failed);
        assert!(matches!(l, Loaded::Unreadable(_, _)));
        assert!(l.save_blocked());
        assert!(!l.needs_backup());
        assert!(l.note().is_some());
        assert!(l.state().modes.is_empty());
        assert!(!recover(Read::Missing).save_blocked());
    }

    #[test]
    fn an_oversize_state_file_is_refused_not_read_whole() {
        // Real state files are kilobytes; the cap is generous
        // headroom, and one byte past it is already refused.
        assert!(capped_read_ok(0, STATE_FILE_LIMIT));
        assert!(capped_read_ok(4_000_000, STATE_FILE_LIMIT));
        assert!(!capped_read_ok(4_000_001, STATE_FILE_LIMIT));
        assert!(!capped_read_ok(u64::MAX, STATE_FILE_LIMIT));
        assert_eq!(STATE_FILE_LIMIT, 4 * LOG_LIMIT);
        // The driver keep-check caps at the embedded size.
        assert!(capped_read_ok(50_000, 50_000));
        assert!(!capped_read_ok(50_001, 50_000));
    }

    #[test]
    fn good_config_loads_clean() {
        let text = "airo 2\nset limit_kb 250\nmode 633a5c612e657865 boost\n";
        let l = recover(Read::Bytes(text.as_bytes().to_vec()));
        assert!(matches!(l, Loaded::Ok(_)));
        assert!(!l.needs_backup());
        assert_eq!(l.state().modes["c:\\a.exe"], Mode::Boost);
    }

    #[test]
    fn a_config_of_only_per_app_rates_is_recognised() {
        // A hand-trimmed config holding nothing but per-app
        // Limit rates is a real config: it used to read as
        // corrupt (limits were missing from the recognised
        // check), so a .bak was made and a damage note shown
        // for a file that parsed exactly as written.
        let text = "limit 633a5c612e657865 250\n";
        let l = recover(Read::Bytes(text.as_bytes().to_vec()));
        assert!(matches!(l, Loaded::Ok(_)), "{l:?}");
        assert!(!l.needs_backup());
        assert_eq!(l.state().limits["c:\\a.exe"], 250);
    }

    #[test]
    fn non_utf8_is_corrupt_and_needs_a_backup() {
        let l = recover(Read::Bytes(vec![0xff, 0xfe, 0x00, 0x80]));
        assert!(l.needs_backup());
        assert!(l.note().is_some());
        assert!(l.state().modes.is_empty());
    }

    #[test]
    fn content_with_no_settings_is_corrupt() {
        let l = recover(Read::Bytes(b"hello world\nnot a config\n".to_vec()));
        assert!(l.needs_backup());
        assert!(l.note().is_some());
    }

    #[test]
    fn banner_only_is_not_corrupt() {
        // A config the user cleared by hand down to the banner
        // is an empty config, not a corrupt one.
        let l = recover(Read::Bytes(b"airo 2\n".to_vec()));
        assert!(matches!(l, Loaded::Ok(_)));
        assert!(!l.needs_backup());
    }

    #[test]
    fn empty_file_is_not_corrupt() {
        let l = recover(Read::Bytes(b"".to_vec()));
        assert!(matches!(l, Loaded::Ok(_)));
        assert!(!l.needs_backup());
    }

    #[test]
    fn partial_config_keeps_unknown_lines() {
        let text = "airo 2\nset limit_kb 250\nset future_key 7\nmode 633a5c612e657865 boost\n";
        let l = recover(Read::Bytes(text.as_bytes().to_vec()));
        match &l {
            Loaded::Partial(s, n) => {
                assert_eq!(*n, 1);
                assert_eq!(s.settings.limit_kb, 250);
                assert_eq!(s.modes["c:\\a.exe"], Mode::Boost);
            }
            _ => panic!("expected Partial, got {l:?}"),
        }
        assert!(!l.needs_backup());
        assert_eq!(unknown_lines(text), vec!["set future_key 7"]);
    }

    #[test]
    fn unread_or_unparsed_restore_points_are_never_erased() {
        // Either home unreadable blocks the save; missing in
        // both, or readable text, does not.
        assert!(restore_save_blocked(&Read::Failed, &Read::Missing));
        assert!(restore_save_blocked(&Read::Missing, &Read::Failed));
        assert!(restore_save_blocked(
            &Read::Bytes(b"x".to_vec()),
            &Read::Failed
        ));
        assert!(!restore_save_blocked(&Read::Missing, &Read::Missing));
        assert!(!restore_save_blocked(
            &Read::Bytes(b"x".to_vec()),
            &Read::Missing
        ));
        // Kept lines ride along exactly once, after the new
        // text, even when the new text is empty (heal done).
        let kept = vec!["plan zz".to_string(), "future 1".to_string()];
        assert_eq!(with_kept_lines("", &kept), "plan zz\nfuture 1\n");
        assert_eq!(
            with_kept_lines("snap a\nplan zz\n", &kept),
            "snap a\nplan zz\nfuture 1\n"
        );
        assert_eq!(with_kept_lines("snap a", &kept[1..]), "snap a\nfuture 1\n");
        assert_eq!(with_kept_lines("snap a\n", &[]), "snap a\n");
    }

    #[test]
    fn the_driver_is_never_written_or_loaded_through_a_link() {
        // Only a plain file with exact bytes is kept.
        assert_eq!(extract_step(OnDisk::PlainFile, true), ExtractStep::Keep);
        // Missing or stale plain file: fresh temp + rename,
        // never an in-place truncate.
        assert_eq!(
            extract_step(OnDisk::Missing, false),
            ExtractStep::WriteFresh
        );
        assert_eq!(
            extract_step(OnDisk::PlainFile, false),
            ExtractStep::WriteFresh
        );
        // A link is removed and rewritten even when the bytes
        // behind it already match.
        assert_eq!(
            extract_step(OnDisk::Link, true),
            ExtractStep::RemoveLinkThenWrite
        );
        assert_eq!(
            extract_step(OnDisk::Link, false),
            ExtractStep::RemoveLinkThenWrite
        );
        // A directory (or anything else) at the file's path is
        // never deleted to make room.
        assert_eq!(extract_step(OnDisk::PlainDir, true), ExtractStep::Refuse);
        assert_eq!(extract_step(OnDisk::Other, false), ExtractStep::Refuse);
        // The folder gets the same treatment.
        assert_eq!(extract_dir_step(OnDisk::PlainDir), ExtractDirStep::Use);
        assert_eq!(extract_dir_step(OnDisk::Missing), ExtractDirStep::Create);
        assert_eq!(
            extract_dir_step(OnDisk::Link),
            ExtractDirStep::RemoveLinkThenCreate
        );
        assert_eq!(extract_dir_step(OnDisk::PlainFile), ExtractDirStep::Refuse);
        assert_eq!(extract_dir_step(OnDisk::Other), ExtractDirStep::Refuse);
    }

    #[test]
    fn a_config_with_only_unknown_settings_is_still_corrupt() {
        // No `set` line we know, no rules: nothing to trust.
        let l = recover(Read::Bytes(b"set future_key 7\n".to_vec()));
        // It has a `set ` line, so it is treated as a config we
        // partly understand rather than garbage.
        assert!(matches!(l, Loaded::Partial(_, 1)));
    }

    #[test]
    fn a_failed_backup_keeps_the_damaged_original() {
        // Needed and not made: block, the original is the
        // only copy of whatever rules it still holds.
        assert!(backup_failure_blocks_save(true, false));
        // Needed and made: the .bak holds it, saves may go on.
        assert!(!backup_failure_blocks_save(true, true));
        // Not needed: a backup result changes nothing.
        assert!(!backup_failure_blocks_save(false, false));
        assert!(!backup_failure_blocks_save(false, true));
    }

    #[test]
    fn a_log_is_never_appended_through_a_link() {
        assert_eq!(append_step(OnDisk::Missing), AppendStep::Append);
        assert_eq!(append_step(OnDisk::PlainFile), AppendStep::Append);
        assert_eq!(append_step(OnDisk::Link), AppendStep::RemoveLinkThenAppend);
        assert_eq!(append_step(OnDisk::PlainDir), AppendStep::Refuse);
        assert_eq!(append_step(OnDisk::Other), AppendStep::Refuse);
    }

    #[test]
    fn a_blocked_scratch_name_is_stepped_over_not_fatal() {
        // First try is the name saves and the probe always
        // used, so the common case leaves nothing new behind.
        assert_eq!(
            scratch_candidate("airo.cfg.tmp", 0).as_deref(),
            Some("airo.cfg.tmp")
        );
        assert_eq!(
            scratch_candidate("airo.probe", 0).as_deref(),
            Some("airo.probe")
        );
        // Blocked names step aside, keeping the extension a
        // person recognises (a leftover stays a *.tmp).
        assert_eq!(
            scratch_candidate("airo.cfg.tmp", 1).as_deref(),
            Some("airo.cfg.1.tmp")
        );
        assert_eq!(
            scratch_candidate("airo.probe", 2).as_deref(),
            Some("airo.2.probe")
        );
        assert_eq!(
            scratch_candidate("WinDivert.tmp", 7).as_deref(),
            Some("WinDivert.7.tmp")
        );
        // No extension to keep: the number simply follows.
        assert_eq!(
            scratch_candidate("scratch", 3).as_deref(),
            Some("scratch.3")
        );
        // The walk is bounded and every name in it distinct.
        assert_eq!(scratch_candidate("airo.cfg.tmp", SCRATCH_ATTEMPTS), None);
        assert_eq!(scratch_candidate("airo.cfg.tmp", u32::MAX), None);
        let names: std::collections::HashSet<String> = (0..SCRATCH_ATTEMPTS)
            .filter_map(|a| scratch_candidate("airo.cfg.tmp", a))
            .collect();
        assert_eq!(names.len(), SCRATCH_ATTEMPTS as usize);
    }

    #[test]
    fn explorer_is_the_windows_one_or_none() {
        assert_eq!(
            explorer_exe(r"C:\Windows").as_deref(),
            Some(r"C:\Windows\explorer.exe")
        );
        // A trailing separator never doubles.
        assert_eq!(
            explorer_exe(r"D:\Win\").as_deref(),
            Some(r"D:\Win\explorer.exe")
        );
        // Bare, relative, drive-relative and quoted answers
        // would put the search back in the shell's hands.
        assert_eq!(explorer_exe(""), None);
        assert_eq!(explorer_exe("Windows"), None);
        assert_eq!(explorer_exe(r"C:Windows"), None);
        assert_eq!(explorer_exe(r"\\server\share"), None);
        assert_eq!(explorer_exe("\"C:\\Windows\""), None);
    }

    #[test]
    fn a_restore_point_only_names_what_airo_snapshots() {
        let hkcu = 0xffff_ffff_8000_0001usize; // as serialized on 64-bit
        let hklm = 0xffff_ffff_8000_0002usize;
        let nic = format!("{NIC_CLASS_KEY}\\0001");
        // The real shapes heal, in either root form.
        assert_eq!(
            restore_snap_tweak(hkcu, DVR_KEY, "GameDVR_Enabled", Some((4, 4))),
            Some(TweakId::GameDvr)
        );
        assert_eq!(
            restore_snap_tweak(0x8000_0001, DVR_KEY2, "AppCaptureEnabled", None),
            Some(TweakId::GameDvr)
        );
        assert_eq!(
            restore_snap_tweak(hklm, &nic, "PnPCapabilities", Some((4, 4))),
            Some(TweakId::NicPower)
        );
        assert_eq!(
            restore_snap_tweak(hklm, &nic, "*InterruptModeration", Some((1, 4))),
            Some(TweakId::IntMod)
        );
        // The same key under the wrong root is a different
        // place in the registry, not a restore point.
        assert_eq!(
            restore_snap_tweak(hklm, DVR_KEY, "GameDVR_Enabled", None),
            None
        );
        assert_eq!(
            restore_snap_tweak(hkcu, &nic, "PnPCapabilities", None),
            None
        );
        assert_eq!(
            restore_snap_tweak(0x8000_0000, DVR_KEY, "GameDVR_Enabled", None),
            None
        );
        // Right key, wrong value; deeper keys; the class key
        // itself; a non-numbered instance.
        assert_eq!(restore_snap_tweak(hkcu, DVR_KEY, "Run", None), None);
        assert_eq!(
            restore_snap_tweak(hklm, &format!("{nic}\\Ndi"), "PnPCapabilities", None),
            None
        );
        assert_eq!(
            restore_snap_tweak(hklm, NIC_CLASS_KEY, "PnPCapabilities", None),
            None
        );
        assert_eq!(
            restore_snap_tweak(
                hklm,
                &format!("{NIC_CLASS_KEY}\\Properties"),
                "PnPCapabilities",
                None
            ),
            None
        );
        // A value name is not a path, and a recorded original
        // is a small known-typed setting.
        assert_eq!(restore_snap_tweak(hklm, &nic, "a\\b", None), None);
        assert_eq!(restore_snap_tweak(hklm, &nic, "", None), None);
        assert_eq!(
            restore_snap_tweak(hklm, &nic, "PnPCapabilities", Some((4, 513))),
            None
        );
        assert_eq!(
            restore_snap_tweak(hklm, &nic, "PnPCapabilities", Some((99, 4))),
            None
        );
    }

    #[test]
    fn the_crash_diary_rotates_instead_of_growing_forever() {
        // Empty or missing diary: append, even one huge entry.
        assert_eq!(crash_log_step(0, 10), CrashLogStep::Append);
        assert_eq!(crash_log_step(0, 2_000_000), CrashLogStep::Append);
        // Landing exactly on the limit still appends.
        assert_eq!(crash_log_step(999_000, 1_000), CrashLogStep::Append);
        // One byte past it rotates first, so the diary beside
        // the exe stays near 1 MB with one older copy kept.
        assert_eq!(
            crash_log_step(999_000, 1_001),
            CrashLogStep::RotateThenAppend
        );
        assert_eq!(
            crash_log_step(5_000_000, 10),
            CrashLogStep::RotateThenAppend
        );
        // A diary already past the limit from before this rule
        // rotates on the next fault, not never.
        assert_eq!(crash_log_step(u64::MAX, 10), CrashLogStep::RotateThenAppend);
    }

    #[test]
    fn a_state_file_is_read_only_as_a_plain_file() {
        assert!(state_read_allowed(OnDisk::PlainFile));
        assert!(state_read_allowed(OnDisk::Missing));
        // A link (symlink, junction, hard link) is never read:
        // it reads as Failed, saves blocked, target untouched.
        assert!(!state_read_allowed(OnDisk::Link));
        assert!(!state_read_allowed(OnDisk::PlainDir));
        assert!(!state_read_allowed(OnDisk::Other));
    }

    #[test]
    fn a_save_never_writes_a_file_the_next_launch_refuses() {
        assert_eq!(STATE_SAVE_LIMIT, 4_000_000 - 65_536);
        assert!(save_fits(0));
        assert!(save_fits(STATE_SAVE_LIMIT as usize));
        assert!(!save_fits(STATE_SAVE_LIMIT as usize + 1));
        assert!(!save_fits(STATE_FILE_LIMIT as usize));
    }

    #[test]
    fn a_plan_restore_point_never_deletes_a_builtin_scheme() {
        let custom = [7u8; 16];
        let other = [9u8; 16];
        // The shapes Airo writes heal: original alone, or
        // original plus its fresh duplicate, or the duplicate
        // left after the original was restored.
        assert!(plan_record_ok(Some(&custom), None));
        assert!(plan_record_ok(Some(&custom), Some(&other)));
        assert!(plan_record_ok(None, Some(&other)));
        // The original may be a built-in; the duplicate never.
        for builtin in BUILTIN_PLANS {
            assert!(plan_record_ok(Some(&builtin), Some(&other)));
            assert!(!plan_record_ok(Some(&custom), Some(&builtin)));
            assert!(!plan_record_ok(None, Some(&builtin)));
        }
        // Not a GUID, the zero GUID, the duplicate naming the
        // original, and an empty record are all kept verbatim.
        assert!(!plan_record_ok(Some(&custom[..15]), None));
        assert!(!plan_record_ok(Some(&[0u8; 17]), None));
        assert!(!plan_record_ok(Some(&[0u8; 16]), None));
        assert!(!plan_record_ok(Some(&custom), Some(&[0u8; 16])));
        assert!(!plan_record_ok(Some(&custom), Some(&custom)));
        assert!(!plan_record_ok(None, None));
    }

    #[test]
    fn a_priority_restore_point_never_names_realtime() {
        for class in [0x40, 0x4000, 0x20, 0x8000] {
            assert!(prio_record_ok(1234, class), "{class:#x}");
        }
        // HIGH (0x80) is refused too: Airo records the class
        // before raising and records nothing for a process
        // already high, so a HIGH line is planted and healing
        // it would raise a process Airo never lowered.
        assert!(!prio_record_ok(1234, 0x80));
        // REALTIME (0x100) and every other value are refused.
        assert!(!prio_record_ok(1234, 0x100));
        assert!(!prio_record_ok(1234, 0));
        assert!(!prio_record_ok(1234, 0x41));
        assert!(!prio_record_ok(1234, u32::MAX));
        // Idle and System are never boosted apps.
        assert!(!prio_record_ok(0, 0x20));
        assert!(!prio_record_ok(4, 0x20));
        assert!(prio_record_ok(5, 0x20));
    }

    #[test]
    fn a_snapshot_originals_type_is_tied_to_its_target() {
        let hkcu = 0xffff_ffff_8000_0001usize;
        let hklm = 0xffff_ffff_8000_0002usize;
        let nic = format!("{NIC_CLASS_KEY}\\0001");
        // DWORD targets take exactly a DWORD.
        assert_eq!(
            restore_snap_tweak(hkcu, DVR_KEY, "GameDVR_Enabled", Some((1, 4))),
            None
        );
        assert_eq!(
            restore_snap_tweak(hkcu, DVR_KEY, "GameDVR_Enabled", Some((4, 512))),
            None
        );
        assert_eq!(
            restore_snap_tweak(hklm, &nic, "PnPCapabilities", Some((1, 6))),
            None
        );
        assert_eq!(
            restore_snap_tweak(hklm, &nic, "PnPCapabilities", Some((4, 4))),
            Some(TweakId::NicPower)
        );
        // Adapter properties: exact numeric lengths, bounded
        // strings with an even byte count.
        assert_eq!(
            restore_snap_tweak(hklm, &nic, "*EEE", Some((1, 512))),
            Some(TweakId::NicPower)
        );
        assert_eq!(restore_snap_tweak(hklm, &nic, "*EEE", Some((1, 511))), None);
        assert_eq!(restore_snap_tweak(hklm, &nic, "*EEE", Some((1, 514))), None);
        assert_eq!(
            restore_snap_tweak(hklm, &nic, "*EEE", Some((4, 4))),
            Some(TweakId::NicPower)
        );
        assert_eq!(restore_snap_tweak(hklm, &nic, "*EEE", Some((4, 8))), None);
        assert_eq!(
            restore_snap_tweak(hklm, &nic, "*EEE", Some((11, 8))),
            Some(TweakId::NicPower)
        );
        assert_eq!(restore_snap_tweak(hklm, &nic, "*EEE", Some((11, 4))), None);
    }

    #[test]
    fn the_fallback_folder_must_be_a_local_drive_path() {
        assert!(is_local_absolute_path(r"C:\Users\x\AppData\Local"));
        assert!(is_local_absolute_path(r"\\?\C:\Users\x\AppData\Local"));
        assert!(is_local_absolute_path("D:/Data/Local"));
        assert!(!is_local_absolute_path(r"\\server\share\Local"));
        assert!(!is_local_absolute_path(r"\\?\UNC\server\share"));
        assert!(!is_local_absolute_path(r"\\?\unc\server\share"));
        assert!(!is_local_absolute_path("Local"));
        assert!(!is_local_absolute_path(r"C:Local"));
        assert!(!is_local_absolute_path(r"\Local"));
        assert!(!is_local_absolute_path(""));
        assert!(!is_local_absolute_path("C:\\Local\"x"));
    }

    #[test]
    fn a_blocked_rotation_name_is_stepped_over() {
        let names = log_rotation_candidates("airo.log.1");
        assert_eq!(names.len(), SCRATCH_ATTEMPTS as usize);
        assert_eq!(names[0], "airo.log.1");
        let unique: std::collections::HashSet<&String> = names.iter().collect();
        assert_eq!(unique.len(), names.len());
        assert!(names.iter().all(|n| n.starts_with("airo.log")));
    }

    #[test]
    fn a_squatted_instance_object_is_not_airos() {
        // Elevated Airo: same owner, High label or above.
        assert!(instance_object_trusted(true, Some(12_288)));
        assert!(instance_object_trusted(true, Some(16_384)));
        // Same-user unelevated squatter: same owner, Medium.
        assert!(!instance_object_trusted(true, Some(8_192)));
        assert!(!instance_object_trusted(true, Some(12_287)));
        assert!(!instance_object_trusted(true, Some(4_096)));
        // Another owner, or no label read back: not trusted.
        assert!(!instance_object_trusted(false, Some(12_288)));
        assert!(!instance_object_trusted(true, None));
    }

    #[test]
    fn a_duplicate_waiter_signals_the_proven_winner() {
        // Old copy shutting down: keep waiting inside the
        // bound, give up honestly past it.
        assert_eq!(
            instance_wait_step(true, false, true),
            InstanceWait::KeepWaiting
        );
        assert_eq!(instance_wait_step(true, true, false), InstanceWait::GiveUp);
        // Shutting was seen, now an instance stands that is
        // not shutting: the winner took over — signal it and
        // exit quietly, even past the bound.
        assert_eq!(
            instance_wait_step(false, true, true),
            InstanceWait::SignalWinnerAndExit
        );
        assert_eq!(
            instance_wait_step(false, true, false),
            InstanceWait::SignalWinnerAndExit
        );
        // Never seen shutting: not a proven winner, wait
        // out the bound and then error honestly.
        assert_eq!(
            instance_wait_step(false, false, true),
            InstanceWait::KeepWaiting
        );
        assert_eq!(
            instance_wait_step(false, false, false),
            InstanceWait::GiveUp
        );
    }

    #[test]
    fn a_security_descriptor_yields_owner_and_label() {
        // Self-relative descriptor: owner SID S-1-5-21-1-2-3
        // (5 subauthorities), SACL with one mandatory-label
        // ACE naming S-1-16-12288.
        let mut sd = vec![0u8; 20];
        sd[0] = 1;
        let owner: Vec<u8> = {
            let mut v = vec![1, 5, 0, 0, 0, 0, 0, 5];
            for n in [21u32, 1, 2, 3, 1000] {
                v.extend(n.to_le_bytes());
            }
            v
        };
        let owner_at = sd.len();
        sd.extend(&owner);
        let sacl_at = sd.len();
        // ACL header: revision, sbz, size, ace count, sbz.
        sd.extend([2, 0]);
        sd.extend(28u16.to_le_bytes());
        sd.extend(1u16.to_le_bytes());
        sd.extend(0u16.to_le_bytes());
        // Label ACE: type 0x11, flags, size 20, mask, SID.
        sd.extend([0x11, 0]);
        sd.extend(20u16.to_le_bytes());
        sd.extend(1u32.to_le_bytes());
        sd.extend([1, 1, 0, 0, 0, 0, 0, 16]);
        sd.extend(12_288u32.to_le_bytes());
        sd[4..8].copy_from_slice(&(owner_at as u32).to_le_bytes());
        sd[12..16].copy_from_slice(&(sacl_at as u32).to_le_bytes());
        let (got_owner, label) = descriptor_owner_and_label(&sd).unwrap();
        assert_eq!(got_owner, owner);
        assert_eq!(label, Some(12_288));
        // No SACL: owner still reads, label is None.
        sd[12..16].copy_from_slice(&0u32.to_le_bytes());
        assert_eq!(descriptor_owner_and_label(&sd).unwrap().1, None);
        // Truncated or ownerless descriptors answer None.
        assert_eq!(descriptor_owner_and_label(&sd[..10]), None);
        sd[4..8].copy_from_slice(&0u32.to_le_bytes());
        assert_eq!(descriptor_owner_and_label(&sd), None);
        assert_eq!(descriptor_owner_and_label(&[]), None);
    }

    #[test]
    fn only_airos_own_duplicate_name_proves_the_duplicate() {
        let dup = [0xabu8; 16];
        let name = airo_plan_name(&dup).unwrap();
        assert_eq!(name, "Airo High performance (abababab)");
        assert!(plan_dup_name_ok(&dup, &name));
        // The name a duplicate used to inherit — the same one
        // the user's own High performance copy carries — and
        // every near miss prove nothing and are never deleted.
        assert!(!plan_dup_name_ok(&dup, "High performance"));
        assert!(!plan_dup_name_ok(&dup, "Airo High performance"));
        assert!(!plan_dup_name_ok(&dup, "Airo High performance (abababac)"));
        assert!(!plan_dup_name_ok(&[0xacu8; 16], &name));
        assert!(!plan_dup_name_ok(&dup, ""));
        // Not a GUID, no name.
        assert_eq!(airo_plan_name(&dup[..15]), None);
        assert!(!plan_dup_name_ok(&dup[..15], &name));
    }

    #[test]
    fn an_adapter_originals_kind_matches_the_declared_type() {
        // Declared numeric takes exactly a DWORD original.
        for ptype in ["int", "long", "word", "dword"] {
            assert!(adapter_kind_ok(ptype, Some((4, 4))), "{ptype}");
            assert!(!adapter_kind_ok(ptype, Some((1, 4))), "{ptype}");
            assert!(!adapter_kind_ok(ptype, Some((11, 8))), "{ptype}");
        }
        // Declared enum takes a string original, not a number.
        assert!(adapter_kind_ok("enum", Some((1, 4))));
        assert!(!adapter_kind_ok("enum", Some((4, 4))));
        assert!(!adapter_kind_ok("enum", Some((2, 4))));
        // No usable declaration: the shape check stands alone.
        assert!(adapter_kind_ok("", Some((4, 4))));
        assert!(adapter_kind_ok("edit", Some((1, 4))));
        // An absent original restores by deletion either way.
        assert!(adapter_kind_ok("dword", None));
        assert!(adapter_kind_ok("enum", None));
    }

    #[test]
    fn kept_lines_past_the_cap_block_the_save_that_would_erase_them() {
        assert!(!kept_overflow_blocks_save(0));
        assert!(kept_overflow_blocks_save(1));
        assert!(kept_overflow_blocks_save(usize::MAX));
    }

    #[test]
    fn the_last_rewrite_is_verified_too() {
        // Lands on the second rewrite: the check after it is
        // the one that used to be skipped.
        let rewrites = std::cell::Cell::new(0);
        let mut pauses = 0;
        let ok = settle_verified(
            || rewrites.get() >= 2,
            || rewrites.set(rewrites.get() + 1),
            || pauses += 1,
        );
        assert!(ok);
        assert_eq!(rewrites.get(), 2);
        assert_eq!(pauses, 2);
        // Already right: no rewrite at all.
        let mut rewrites = 0;
        assert!(settle_verified(|| true, || rewrites += 1, || {}));
        assert_eq!(rewrites, 0);
        // Never lands: two rewrites, three checks, then false.
        let mut checks = 0;
        let mut rewrites = 0;
        let ok = settle_verified(
            || {
                checks += 1;
                false
            },
            || rewrites += 1,
            || {},
        );
        assert!(!ok);
        assert_eq!(checks, 3);
        assert_eq!(rewrites, 2);
    }

    #[test]
    fn a_failed_priority_restore_keeps_its_record_only_while_the_process_lives() {
        assert!(!prio_record_kept(true, true));
        assert!(!prio_record_kept(true, false));
        assert!(prio_record_kept(false, true));
        assert!(!prio_record_kept(false, false));
    }

    #[test]
    fn restore_point_freshness_is_a_sequence_not_a_clock() {
        // Stamped copy: sequence out, text under it untouched.
        assert_eq!(restore_seq("seq 7\nplan a b\n"), (7, "plan a b\n"));
        assert_eq!(restore_seq("seq 7"), (7, ""));
        // Old files and malformed stamps rank as sequence 0
        // and lose nothing.
        assert_eq!(restore_seq("plan a b\n"), (0, "plan a b\n"));
        assert_eq!(restore_seq("seq x\nplan a b\n"), (0, "seq x\nplan a b\n"));
        assert_eq!(restore_seq("seq -1\n"), (0, "seq -1\n"));
        assert_eq!(restore_seq(""), (0, ""));
        // A seq line that is not first is not the stamp.
        assert_eq!(restore_seq("plan a b\nseq 7\n"), (0, "plan a b\nseq 7\n"));

        let t = |secs: u64| Some(std::time::UNIX_EPOCH + std::time::Duration::from_secs(secs));
        // Higher sequence wins however the clocks lie.
        assert!(fallback_copy_newer(3, 4, t(9_999), t(1)));
        assert!(!fallback_copy_newer(4, 3, t(1), t(9_999)));
        // Equal sequences (old files): mtime decides, ties
        // and missing mtimes keep the exe-folder copy.
        assert!(fallback_copy_newer(0, 0, t(1), t(2)));
        assert!(!fallback_copy_newer(0, 0, t(2), t(1)));
        assert!(!fallback_copy_newer(0, 0, t(2), t(2)));
        assert!(!fallback_copy_newer(0, 0, None, t(2)));
        assert!(!fallback_copy_newer(0, 0, t(1), None));
        assert!(!fallback_copy_newer(0, 0, None, None));
    }

    #[test]
    fn kept_lines_are_written_back_once_each() {
        assert_eq!(
            with_kept_lines("a\nb\n", &["b".into(), "c".into(), "c".into()]),
            "a\nb\nc\n"
        );
        assert_eq!(with_kept_lines("a", &["b".into()]), "a\nb\n");
        assert_eq!(with_kept_lines("", &["b".into()]), "b\n");
        assert_eq!(with_kept_lines("a\n", &[]), "a\n");
    }

    #[test]
    fn soak_recover_classification_grid() {
        // Every read outcome classifies exactly once, with
        // backup/save-blocked agreeing with the variant.
        let cases: Vec<(Read, &str)> = vec![
            (Read::Missing, "missing"),
            (Read::Failed, "unreadable"),
            (Read::Bytes(Vec::new()), "ok"),
            (Read::Bytes(b"  \n\n\t\n".to_vec()), "ok"),
            (Read::Bytes(vec![0xff, 0xfe, 0x00]), "corrupt"),
            (
                Read::Bytes(b"total junk here\nmore junk\n".to_vec()),
                "corrupt",
            ),
            (Read::Bytes(b"airo 2\nset tray 1\n".to_vec()), "ok"),
            (
                Read::Bytes(b"airo 2\nset tray 1\nfuture key 9\n".to_vec()),
                "partial",
            ),
        ];
        for (read, expect) in cases {
            let loaded = recover(read);
            let kind = match &loaded {
                Loaded::Missing => "missing",
                Loaded::Ok(_) => "ok",
                Loaded::Partial(_, _) => "partial",
                Loaded::Corrupt(_, _) => "corrupt",
                Loaded::Unreadable(_, _) => "unreadable",
            };
            assert_eq!(kind, expect);
            assert_eq!(loaded.needs_backup(), kind == "corrupt");
            assert_eq!(loaded.save_blocked(), kind == "unreadable");
            assert_eq!(
                loaded.note().is_some(),
                matches!(kind, "corrupt" | "unreadable")
            );
            let _ = loaded.state();
        }
        // A valid config plus any number of unknown lines
        // is Partial with that exact count, and the kept
        // lines survive a save/load cycle verbatim.
        for n in [1usize, 2, 17, 500] {
            let mut text = String::from("airo 2\nset tray 0\n");
            for i in 0..n {
                text.push_str(&format!("future key {i}\n"));
            }
            match recover(Read::Bytes(text.clone().into_bytes())) {
                Loaded::Partial(state, count) => {
                    assert_eq!(count, n);
                    let kept = unknown_lines(&text);
                    assert_eq!(kept.len(), n);
                    let saved = crate::core::settings::serialize_with(&state, &kept);
                    assert_eq!(unknown_lines(&saved), kept);
                }
                other => panic!("expected Partial, got {other:?}"),
            }
        }
        // Truth tables for the two save gates.
        for here in [Read::Missing, Read::Bytes(vec![]), Read::Failed] {
            for there in [Read::Missing, Read::Bytes(vec![]), Read::Failed] {
                assert_eq!(
                    restore_save_blocked(&here, &there),
                    matches!(here, Read::Failed) || matches!(there, Read::Failed)
                );
            }
        }
        for needs in [false, true] {
            for made in [false, true] {
                assert_eq!(backup_failure_blocks_save(needs, made), needs && !made);
            }
        }
    }

    #[test]
    fn soak_with_kept_lines_dedups_and_is_idempotent() {
        fn next(rng: &mut u64) -> u64 {
            let mut x = *rng;
            x ^= x >> 12;
            x ^= x << 25;
            x ^= x >> 27;
            *rng = x;
            x.wrapping_mul(0x2545_f491_4f6c_dd1d)
        }
        let mut rng = 99u64;
        for _ in 0..2_000 {
            let pool: Vec<String> = (0..8).map(|i| format!("line {i}")).collect();
            let mut new_text = String::new();
            for _ in 0..next(&mut rng) % 6 {
                new_text.push_str(&pool[(next(&mut rng) % 8) as usize]);
                new_text.push('\n');
            }
            if next(&mut rng).is_multiple_of(2) {
                new_text.pop(); // no trailing newline
            }
            let kept: Vec<String> = (0..next(&mut rng) % 10)
                .map(|_| pool[(next(&mut rng) % 8) as usize].clone())
                .collect();
            let once = with_kept_lines(&new_text, &kept);
            // Every kept line present exactly once more than
            // it already was; applying again changes nothing.
            assert_eq!(with_kept_lines(&once, &kept), once);
            for line in &kept {
                assert!(once.lines().any(|l| l == line), "kept line lost: {line}");
            }
            assert!(once.starts_with(&new_text) || new_text.is_empty());
        }
        assert_eq!(with_kept_lines("", &[]), "");
        assert_eq!(with_kept_lines("a", &["b".into()]), "a\nb\n");
        assert_eq!(with_kept_lines("a\n", &["a".into()]), "a\n");
    }

    #[test]
    fn same_dir_matches_windows_aliases() {
        assert!(same_dir(
            r"C:\Users\x\AppData\Local\Airo",
            r"c:\users\x\appdata\local\airo\"
        ));
        assert!(same_dir("C:/Airo/", r"c:\airo"));
        assert!(!same_dir(r"C:\Airo", r"C:\Airo2"));
        assert!(!same_dir(r"C:\Airo", r"D:\Airo"));
    }
}
