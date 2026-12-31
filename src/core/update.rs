//! Auto-update decisions, pure and testable: release parsing,
//! version comparison, checksum rules, release-notes rendering
//! model, redirect policy and the pending-update journal state
//! machine. The shell half (network, staging, swap) lives in
//! `sys::updater` / `sys::winhttp` and only executes what is
//! decided here.
//!
//! Trust boundary, stated plainly: the exe and its SHA-256 both
//! come from the same GitHub release, so the checksum proves
//! the download is intact and untampered in transit — it does
//! not prove anything against a compromised release account.
//! No checksum, no install; there is no override.

use std::cmp::Ordering;

use super::layout::Rect;

/// The list form, used by every copy: `latest` names only the
/// most recently published stable release, so a later hotfix
/// on an older line would hide a higher release published
/// before it, and it never names a prerelease at all. The
/// list is judged by version here instead.
pub const RELEASES_LIST_API: &str = "https://api.github.com/repos/iK4w4/Airo/releases?per_page=30";
pub const RELEASES_PAGE: &str = "https://github.com/iK4w4/Airo/releases";
/// Argument the freshly installed copy is spawned with. It is
/// stripped before normal argument handling, and it tells the
/// new copy to wait for the old copy's single-instance lock
/// instead of signalling it and exiting.
pub const UPDATED_ARG: &str = "--airo-updated";
/// Failed starts tolerated before the next launch rolls back.
pub const MAX_UPDATE_ATTEMPTS: u32 = 3;
/// Automatic checks run at most once per this many seconds.
pub const AUTO_CHECK_INTERVAL_SECS: u64 = 6 * 60 * 60;
/// Release-notes cap: enough for a full changelog, small enough
/// that a hostile or broken body cannot hang the dialog.
pub const MAX_NOTES_CHARS: usize = 12_000;
/// Plausible Airo.exe size window. The floor sits far below a
/// real exe and far above a stub or error page; the cap bounds
/// disk on the download path (verification streams, so the cap
/// is not a memory bound).
pub const MIN_EXE_BYTES: usize = 500_000;
pub const MAX_EXE_BYTES: usize = 128 * 1024 * 1024;
/// Longest release tag accepted as a version. A longer tag is
/// not a version Airo will offer, dismiss or remember.
pub const MAX_TAG_CHARS: usize = 64;
/// How long a staged download may wait for the shutdown swap.
/// Past this it is discarded, never installed at an arbitrary
/// later quit.
pub const STAGED_MAX_AGE_SECS: u64 = 15 * 60;
/// Hosts an update request may ever name, first hop and every
/// redirect hop alike.
pub const UPDATE_HOSTS: &[&str] = &[
    "api.github.com",
    "github.com",
    "objects.githubusercontent.com",
    "release-assets.githubusercontent.com",
];

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ReleaseAsset {
    pub name: String,
    pub url: String,
    pub size: u64,
    /// Lowercase hex SHA-256, from GitHub's asset digest or the
    /// release-notes checksum line, when present.
    pub sha256: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Release {
    pub version: String,
    pub notes: String,
    /// Release page on GitHub. Only a github.com URL from the
    /// API is kept; anything else falls back to the index.
    pub html_url: String,
    /// Installable Airo.exe asset, when the release carries
    /// exactly one. A release without it can still be reported.
    pub asset: Option<ReleaseAsset>,
    pub draft: bool,
    pub prerelease: bool,
    /// A checksum disagreement found while parsing, carried
    /// instead of failing the parse: the verdict (downgrade,
    /// draft, dismissed, rolled back) is judged first, and
    /// only an offered release is refused for its checksum.
    pub checksum_error: Option<String>,
}

/// A version suffix (`-beta`, `-rc.1`) makes a release a
/// prerelease whatever GitHub's flag says; the flag alone
/// also counts. A stable copy is never offered either kind.
pub fn release_is_prerelease(release: &Release) -> bool {
    release.prerelease || is_prerelease_version(&release.version)
}

pub fn is_prerelease_version(version: &str) -> bool {
    parse_version(version).is_some_and(|(_, pre)| pre)
}

/// Canonical identity of a version: `v` and `+build` dropped,
/// trailing zero parts past the third dropped (`0.4.1.0` is
/// `0.4.1`), numeric prerelease identifiers without leading
/// zeros. Dismissed, blocked and Later all compare by this,
/// never by the raw string.
pub fn canonical_version(version: &str) -> Option<String> {
    let (mut parts, pre) = parse_version_full(version)?;
    while parts.len() > 3 && parts.last() == Some(&0) {
        parts.pop();
    }
    while parts.len() < 3 {
        parts.push(0);
    }
    let mut out = parts
        .iter()
        .map(u64::to_string)
        .collect::<Vec<_>>()
        .join(".");
    if let Some(ids) = pre {
        let ids: Vec<String> = ids
            .iter()
            .map(|id| {
                if !id.is_empty() && id.bytes().all(|b| b.is_ascii_digit()) {
                    // Strip leading zeros textually: a numeric
                    // identifier past u64 range is still numeric.
                    let stripped = id.trim_start_matches('0');
                    if stripped.is_empty() {
                        "0".to_string()
                    } else {
                        stripped.to_string()
                    }
                } else {
                    id.clone()
                }
            })
            .collect();
        out.push('-');
        out.push_str(&ids.join("."));
    }
    Some(out)
}

/// Same version, canonically: `0.4.1.0`, `v0.4.1` and
/// `0.4.1+build` are one version.
pub fn versions_equal(a: &str, b: &str) -> bool {
    !a.is_empty() && !b.is_empty() && version_cmp(a, b) == Some(Ordering::Equal)
}

/// Whether a release may be offered over `current`: strictly
/// newer (never a downgrade or the same version), never a
/// draft, and a prerelease only to a copy that is itself a
/// prerelease.
pub fn update_offered(release: &Release, current: &str) -> bool {
    if release.draft || !is_newer(&release.version, current) {
        return false;
    }
    if release_is_prerelease(release) && !is_prerelease_version(current) {
        return false;
    }
    true
}

/// A version rolled back from is never offered again by an
/// automatic check: it already proved it cannot start on
/// this machine. A manual check (or the Install click on an
/// offer a manual check showed) explicitly overrides the
/// block — the user asked for that version by name, and a
/// kill that burned the attempts must not lock the version
/// out forever. Dismissal is never overridden.
pub fn offer_blocked(release: &Release, blocked_version: &str) -> bool {
    versions_equal(&release.version, blocked_version)
}

/// A dismissed version is never offered again either, by an
/// automatic check or a manual one. A manual check reports
/// the dismissal; it does not resurrect the offer.
pub fn offer_dismissed(release: &Release, dismissed_version: &str) -> bool {
    versions_equal(&release.version, dismissed_version)
}

/// What a check found, in the order the reasons win: not
/// newer first (up to date / downgrade), then draft, then
/// prerelease-to-stable, then rolled back, then dismissed.
/// Only `Offer` may banner, badge or install.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CheckVerdict {
    Offer,
    /// Manual-check wording for every non-offer.
    NotOffered(String),
}

#[cfg(test)]
pub fn check_verdict(
    release: &Release,
    current: &str,
    blocked_version: &str,
    dismissed_version: &str,
) -> CheckVerdict {
    check_verdict_kind(release, current, blocked_version, dismissed_version, false)
}

/// `check_verdict` with the manual override: a manual check
/// (`manual` true) offers a rolled-back version again, with
/// the offer shown like any other, so the user can retry it
/// deliberately. Automatic checks, the waiting-offer restore
/// for an automatic offer, and every other caller pass
/// false and keep the block. Dismissed, draft, prerelease
/// and downgrade verdicts are unchanged either way.
pub fn check_verdict_kind(
    release: &Release,
    current: &str,
    blocked_version: &str,
    dismissed_version: &str,
    manual: bool,
) -> CheckVerdict {
    let v = &release.version;
    match version_cmp(v, current) {
        Some(Ordering::Less) => {
            return CheckVerdict::NotOffered(format!(
                "You're up to date. The latest release is {v}, older than this copy ({current}), so there is nothing to install."
            ));
        }
        Some(Ordering::Equal) => {
            return CheckVerdict::NotOffered(format!(
                "You're up to date. Version {current} is the latest release."
            ));
        }
        Some(Ordering::Greater) => {}
        None => {
            return CheckVerdict::NotOffered(
                "The latest release tag is not a version Airo can compare.".into(),
            );
        }
    }
    if release.draft {
        return CheckVerdict::NotOffered(format!(
            "Version {v} is still a draft release, so it is not offered."
        ));
    }
    if release_is_prerelease(release) && !is_prerelease_version(current) {
        return CheckVerdict::NotOffered(format!(
            "Version {v} is a prerelease. This copy ({current}) is a stable release, so prereleases are not offered to it."
        ));
    }
    if !manual && offer_blocked(release, blocked_version) {
        return CheckVerdict::NotOffered(format!(
            "Version {v} was rolled back on this PC because it could not start, so it will not be offered again automatically. Check for updates manually to retry it."
        ));
    }
    if offer_dismissed(release, dismissed_version) {
        return CheckVerdict::NotOffered(format!(
            "Version {v} was dismissed on this PC, so it will not be offered again. A newer version will be offered when one is released."
        ));
    }
    CheckVerdict::Offer
}

/// Refuse a downgrade, the same version, a draft, a prerelease
/// this copy may not take, a rolled-back version or a
/// dismissed one — checked again at install time, not only
/// when first offered, so Install is unreachable for a
/// dismissed version however the dialog got there.
#[cfg(test)]
pub fn install_guard(
    release: &Release,
    current: &str,
    blocked_version: &str,
    dismissed_version: &str,
) -> Result<(), String> {
    install_guard_kind(release, current, blocked_version, dismissed_version, false)
}

/// `install_guard` for the Install click itself: the click
/// is the manual override, so a rolled-back version the user
/// deliberately chose installs. Everything else the guard
/// refuses stays refused.
pub fn install_guard_kind(
    release: &Release,
    current: &str,
    blocked_version: &str,
    dismissed_version: &str,
    manual: bool,
) -> Result<(), String> {
    match check_verdict_kind(release, current, blocked_version, dismissed_version, manual) {
        CheckVerdict::Offer => Ok(()),
        CheckVerdict::NotOffered(message) => Err(format!("{message} Nothing was installed.")),
    }
}

/// Pre-download checksum gate: a release with no SHA-256 can
/// never install, so say so before spending the bandwidth.
/// Callers judge `check_verdict` first, so a downgrade, draft
/// or dismissed release is answered by its verdict, never by
/// a checksum disagreement it also carries.
pub fn checksum_preflight(release: &Release) -> Result<(), String> {
    match &release.asset {
        None => Err(
            "this release has no Airo.exe to install; nothing was downloaded".into(),
        ),
        Some(_) if release.checksum_error.is_some() => {
            Err(release.checksum_error.clone().unwrap_or_default())
        }
        Some(asset) if asset.sha256.is_none() => Err(
            "this release has no SHA-256 checksum, so an update cannot be checked; nothing was downloaded"
                .into(),
        ),
        Some(asset) if asset.size < MIN_EXE_BYTES as u64 => Err(
            "this release's Airo.exe is too small to be Airo; nothing was downloaded".into(),
        ),
        Some(asset) if asset.size > MAX_EXE_BYTES as u64 => Err(format!(
            "this release's Airo.exe is larger than Airo will download (over {} MB); nothing was downloaded",
            MAX_EXE_BYTES / (1024 * 1024)
        )),
        Some(_) => Ok(()),
    }
}

/// Checksum lines in the notes, split by how they name their
/// file: a `<hex>  Airo.exe` line is bound to the exe, a bare
/// `SHA-256: <hex>` line is generic and may belong to another
/// file in the release (the .7z beside the exe, say). Distinct
/// values only, scanned over the full notes before display
/// truncation.
fn notes_checksums(notes: &str) -> (Vec<String>, Vec<String>) {
    let mut named: Vec<String> = Vec::new();
    let mut generic: Vec<String> = Vec::new();
    for line in notes.lines() {
        let Some((candidate, is_named)) = checksum_line_value(line) else {
            continue;
        };
        let list = if is_named { &mut named } else { &mut generic };
        if !list.contains(&candidate) {
            list.push(candidate);
        }
    }
    (named, generic)
}

/// Resolve the exe checksum from the asset digest and the
/// notes lines. Returns the checksum to verify against and,
/// when the sources disagree in a way that matters, the
/// refusal to show once the release is otherwise offered.
/// A named line is authoritative: two different named values,
/// or one that disagrees with the digest, refuse. Generic
/// lines are weaker: several different ones are fine when the
/// digest matches one of them (the rest belong to other
/// files), and only refuse when no digest settles which is
/// the exe's, or the single generic value disagrees with it.
fn resolve_checksum(
    digest: Option<String>,
    named: &[String],
    generic: &[String],
) -> (Option<String>, Option<String>) {
    if named.len() > 1 {
        return (
            digest,
            Some(
                "the release notes name two different SHA-256 checksums for Airo.exe; nothing was downloaded"
                    .into(),
            ),
        );
    }
    if let Some(named) = named.first() {
        if digest.as_ref().is_some_and(|d| d != named) {
            return (
                digest,
                Some(
                    "the release checksum in the notes does not match the download digest; nothing was downloaded"
                        .into(),
                ),
            );
        }
        return (Some(named.clone()), None);
    }
    match generic.len() {
        0 => (digest, None),
        1 => {
            if digest.as_ref().is_some_and(|d| d != &generic[0]) {
                (
                    digest,
                    Some(
                        "the release checksum in the notes does not match the download digest; nothing was downloaded"
                            .into(),
                    ),
                )
            } else {
                (Some(generic[0].clone()), None)
            }
        }
        _ => {
            if digest
                .as_ref()
                .is_some_and(|d| generic.iter().any(|g| g == d))
            {
                (digest, None)
            } else {
                (
                    digest,
                    Some(
                        "the release notes name more than one SHA-256 checksum and none is settled as Airo.exe's; nothing was downloaded"
                            .into(),
                    ),
                )
            }
        }
    }
}

/// A `Retry-After` value worth showing: plain seconds only,
/// capped at a day. An HTTP date or junk from the network is
/// never echoed into a message.
pub fn sanitize_retry_after(value: Option<&str>) -> Option<u64> {
    let secs: u64 = value?.trim().parse().ok()?;
    Some(secs.min(86_400))
}

/// The hex value of one checksum line, and whether the line
/// names Airo.exe itself.
fn checksum_line_value(line: &str) -> Option<(String, bool)> {
    let line = line.trim().trim_matches('`');
    let (candidate, named) = if let Some(rest) = line
        .strip_prefix("SHA-256:")
        .or_else(|| line.strip_prefix("SHA256:"))
        .or_else(|| line.strip_prefix("sha256:"))
    {
        (rest.trim().trim_matches('`'), false)
    } else if let Some((hex, name)) = line.split_once(char::is_whitespace) {
        if name
            .trim()
            .trim_start_matches('*')
            .eq_ignore_ascii_case("Airo.exe")
        {
            (hex, true)
        } else {
            return None;
        }
    } else {
        return None;
    };
    if candidate.len() == 64 && candidate.bytes().all(|b| b.is_ascii_hexdigit()) {
        Some((candidate.to_ascii_lowercase(), named))
    } else {
        None
    }
}

/// Parse "v1.2.3" / "1.2" / "1.2.3-beta" into comparable
/// parts. A prerelease suffix sorts before the plain release.
pub fn parse_version(s: &str) -> Option<(Vec<u64>, bool)> {
    let (parts, pre) = parse_version_full(s)?;
    Some((parts, pre.is_some()))
}

fn parse_version_full(s: &str) -> Option<(Vec<u64>, Option<Vec<String>>)> {
    let s = s.trim().trim_start_matches(['v', 'V']);
    let s = s.split('+').next().unwrap_or(s);
    let (core, pre) = match s.split_once('-') {
        Some((c, suffix)) => {
            if suffix.is_empty()
                || !suffix
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'.' || b == b'-')
            {
                return None;
            }
            (
                c,
                Some(suffix.split('.').map(str::to_string).collect::<Vec<_>>()),
            )
        }
        None => (s, None),
    };
    if pre
        .as_ref()
        .is_some_and(|ids| ids.iter().any(|id| id.is_empty()))
    {
        return None;
    }
    let mut parts = Vec::new();
    for p in core.split('.') {
        if p.is_empty() || !p.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        parts.push(p.parse::<u64>().ok()?);
    }
    if parts.is_empty() {
        return None;
    }
    Some((parts, pre))
}

pub fn version_cmp(a: &str, b: &str) -> Option<Ordering> {
    let (mut pa, prea) = parse_version_full(a)?;
    let (mut pb, preb) = parse_version_full(b)?;
    let n = pa.len().max(pb.len());
    pa.resize(n, 0);
    pb.resize(n, 0);
    Some(match pa.cmp(&pb) {
        Ordering::Equal => match (prea, preb) {
            (Some(_), None) => Ordering::Less,
            (None, Some(_)) => Ordering::Greater,
            (Some(a_ids), Some(b_ids)) => cmp_prerelease(&a_ids, &b_ids),
            (None, None) => Ordering::Equal,
        },
        other => other,
    })
}

/// Semver prerelease order: numeric identifiers compare as
/// numbers and sort before text ones; a shorter list that is a
/// prefix of the longer sorts first.
fn cmp_prerelease(a: &[String], b: &[String]) -> Ordering {
    // Numeric means all digits, however long: parsing to u64
    // would demote a huge numeric identifier to text, where it
    // sorts after smaller numbers and lexicographically.
    // Compare stripped of leading zeros, by length, then
    // lexicographically — exact at any length.
    let numeric = |s: &str| !s.is_empty() && s.bytes().all(|c| c.is_ascii_digit());
    for (x, y) in a.iter().zip(b) {
        let ord = match (numeric(x), numeric(y)) {
            (true, true) => {
                let xs = x.trim_start_matches('0');
                let ys = y.trim_start_matches('0');
                xs.len().cmp(&ys.len()).then_with(|| xs.cmp(ys))
            }
            (true, false) => Ordering::Less,
            (false, true) => Ordering::Greater,
            (false, false) => x.cmp(y),
        };
        if ord != Ordering::Equal {
            return ord;
        }
    }
    a.len().cmp(&b.len())
}

pub fn is_newer(candidate: &str, current: &str) -> bool {
    version_cmp(candidate, current) == Some(Ordering::Greater)
}

/// Pick the installable asset: exactly one asset named
/// Airo.exe (case-insensitive). Zero means the release cannot
/// self-install; two or more is ambiguous and also refused —
/// never guess which exe is the real one.
pub fn pick_asset(assets: &[ReleaseAsset]) -> Option<ReleaseAsset> {
    let mut matches = assets
        .iter()
        .filter(|a| a.name.eq_ignore_ascii_case("Airo.exe"));
    let first = matches.next()?;
    if matches.next().is_some() {
        return None;
    }
    Some(first.clone())
}

/// Is this URL one an update request may name? https only, no
/// userinfo, no non-443 port, exact host on the allowlist
/// (case-insensitive, trailing dot refused), no raw control,
/// space or DEL anywhere (a raw CR/LF could split the request
/// line WinHTTP builds from it).
pub fn update_url_allowed(url: &str) -> bool {
    if url.bytes().any(|b| b <= 0x20 || b == 0x7f) {
        return false;
    }
    let Some(rest) = url.strip_prefix("https://") else {
        return false;
    };
    let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
    if authority.contains('@') || authority.ends_with('.') || authority.is_empty() {
        return false;
    }
    let host = match authority.rsplit_once(':') {
        Some((h, "443")) => h,
        Some(_) => return false,
        None => authority,
    };
    UPDATE_HOSTS.iter().any(|h| host.eq_ignore_ascii_case(h))
}

/// Resolve a redirect `Location` against the URL that produced
/// it, then judge the result by the same allowlist: an
/// allowlisted fetch follows a redirect only onto another
/// allowlisted https host. Absolute, scheme-relative,
/// path-absolute and path-relative targets resolve; anything
/// else (another scheme, a bare query/fragment, empty) is
/// refused, as is every target off the allowlist.
pub fn redirect_target(current: &str, location: &str) -> Option<String> {
    let next = resolve_redirect(current, location)?;
    if update_url_allowed(&next) {
        Some(next)
    } else {
        None
    }
}

fn resolve_redirect(current: &str, location: &str) -> Option<String> {
    let location = location.trim();
    if location.is_empty() || location.bytes().any(|b| b <= 0x20 || b == 0x7f) {
        return None;
    }
    let head = location.split(['/', '?', '#']).next().unwrap_or("");
    if let Some((scheme, _)) = head.split_once(':') {
        let valid_scheme = !scheme.is_empty()
            && scheme.as_bytes()[0].is_ascii_alphabetic()
            && scheme
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'-' | b'.'));
        if !valid_scheme {
            return None;
        }
        if scheme.eq_ignore_ascii_case("https") && location[scheme.len()..].starts_with("://") {
            return Some(location.to_string());
        }
        return None;
    }
    // Current is allowlisted https by construction; only its
    // authority and path directory carry into a relative hop.
    let rest = current.strip_prefix("https://")?;
    let (authority, path) = match rest.find('/') {
        Some(i) => (&rest[..i], &rest[i..]),
        None => (rest, "/"),
    };
    if let Some(rest) = location.strip_prefix("//") {
        return Some(format!("https://{rest}"));
    }
    if location.starts_with('/') {
        return Some(format!("https://{authority}{location}"));
    }
    if location.starts_with('?') || location.starts_with('#') {
        return None;
    }
    let path_only = path.split(['?', '#']).next().unwrap_or("/");
    let dir = match path_only.rfind('/') {
        Some(i) => &path_only[..=i],
        None => "/",
    };
    Some(format!("https://{authority}{dir}{location}"))
}

// --- Release JSON ---
// A small strict JSON reader for the one document the update
// check fetches. No JSON dependency enters the tree for it.
// Depth, string and node counts are capped: the body is
// network text read by an elevated process.

#[derive(Clone, Debug, PartialEq)]
enum Json {
    Null,
    Bool(bool),
    Num(f64),
    Str(String),
    Arr(Vec<Json>),
    Obj(Vec<(String, Json)>),
}

impl Json {
    fn get(&self, key: &str) -> Option<&Json> {
        match self {
            Json::Obj(pairs) => pairs.iter().find(|(k, _)| k == key).map(|(_, v)| v),
            _ => None,
        }
    }
    fn as_str(&self) -> Option<&str> {
        match self {
            Json::Str(s) => Some(s),
            _ => None,
        }
    }
    fn as_bool(&self) -> Option<bool> {
        match self {
            Json::Bool(b) => Some(*b),
            _ => None,
        }
    }
    fn as_u64(&self) -> Option<u64> {
        match self {
            Json::Num(n) if *n >= 0.0 && n.fract() == 0.0 && *n <= u64::MAX as f64 => {
                Some(*n as u64)
            }
            _ => None,
        }
    }
    fn as_arr(&self) -> Option<&[Json]> {
        match self {
            Json::Arr(a) => Some(a),
            _ => None,
        }
    }
}

struct JsonParser<'a> {
    bytes: &'a [u8],
    at: usize,
    nodes: usize,
}

const JSON_MAX_DEPTH: usize = 32;
const JSON_MAX_NODES: usize = 65_536;
const JSON_MAX_STRING: usize = 1_048_576;

impl<'a> JsonParser<'a> {
    fn parse(text: &'a str) -> Option<Json> {
        let mut p = Self {
            bytes: text.as_bytes(),
            at: 0,
            nodes: 0,
        };
        let v = p.value(0)?;
        p.ws();
        if p.at == p.bytes.len() {
            Some(v)
        } else {
            None
        }
    }

    fn ws(&mut self) {
        while self
            .bytes
            .get(self.at)
            .is_some_and(|b| matches!(b, b' ' | b'\t' | b'\n' | b'\r'))
        {
            self.at += 1;
        }
    }

    fn eat(&mut self, b: u8) -> bool {
        self.ws();
        if self.bytes.get(self.at) == Some(&b) {
            self.at += 1;
            true
        } else {
            false
        }
    }

    fn value(&mut self, depth: usize) -> Option<Json> {
        if depth > JSON_MAX_DEPTH {
            return None;
        }
        self.nodes += 1;
        if self.nodes > JSON_MAX_NODES {
            return None;
        }
        self.ws();
        match *self.bytes.get(self.at)? {
            b'{' => {
                self.at += 1;
                let mut pairs = Vec::new();
                if self.eat(b'}') {
                    return Some(Json::Obj(pairs));
                }
                loop {
                    self.ws();
                    let key = self.string()?;
                    if !self.eat(b':') {
                        return None;
                    }
                    let val = self.value(depth + 1)?;
                    pairs.push((key, val));
                    if self.eat(b',') {
                        continue;
                    }
                    if self.eat(b'}') {
                        return Some(Json::Obj(pairs));
                    }
                    return None;
                }
            }
            b'[' => {
                self.at += 1;
                let mut items = Vec::new();
                if self.eat(b']') {
                    return Some(Json::Arr(items));
                }
                loop {
                    items.push(self.value(depth + 1)?);
                    if self.eat(b',') {
                        continue;
                    }
                    if self.eat(b']') {
                        return Some(Json::Arr(items));
                    }
                    return None;
                }
            }
            b'"' => Some(Json::Str(self.string()?)),
            b't' => self.literal("true", Json::Bool(true)),
            b'f' => self.literal("false", Json::Bool(false)),
            b'n' => self.literal("null", Json::Null),
            b'-' | b'0'..=b'9' => self.number(),
            _ => None,
        }
    }

    fn literal(&mut self, word: &str, value: Json) -> Option<Json> {
        if self.bytes[self.at..].starts_with(word.as_bytes()) {
            self.at += word.len();
            Some(value)
        } else {
            None
        }
    }

    fn number(&mut self) -> Option<Json> {
        let start = self.at;
        if self.bytes.get(self.at) == Some(&b'-') {
            self.at += 1;
        }
        // Integer part: one zero, or a non-zero digit then digits.
        match self.bytes.get(self.at) {
            Some(b'0') => self.at += 1,
            Some(b'1'..=b'9') => {
                while self.bytes.get(self.at).is_some_and(|b| b.is_ascii_digit()) {
                    self.at += 1;
                }
            }
            _ => return None,
        }
        if self.bytes.get(self.at) == Some(&b'.') {
            self.at += 1;
            if !self.bytes.get(self.at).is_some_and(|b| b.is_ascii_digit()) {
                return None;
            }
            while self.bytes.get(self.at).is_some_and(|b| b.is_ascii_digit()) {
                self.at += 1;
            }
        }
        if matches!(self.bytes.get(self.at), Some(b'e' | b'E')) {
            self.at += 1;
            if matches!(self.bytes.get(self.at), Some(b'+' | b'-')) {
                self.at += 1;
            }
            if !self.bytes.get(self.at).is_some_and(|b| b.is_ascii_digit()) {
                return None;
            }
            while self.bytes.get(self.at).is_some_and(|b| b.is_ascii_digit()) {
                self.at += 1;
            }
        }
        let text = std::str::from_utf8(&self.bytes[start..self.at]).ok()?;
        text.parse::<f64>().ok().map(Json::Num)
    }

    fn hex4(&mut self) -> Option<u32> {
        let mut v: u32 = 0;
        for _ in 0..4 {
            let b = *self.bytes.get(self.at)?;
            self.at += 1;
            v = v * 16
                + match b {
                    b'0'..=b'9' => u32::from(b - b'0'),
                    b'a'..=b'f' => u32::from(b - b'a' + 10),
                    b'A'..=b'F' => u32::from(b - b'A' + 10),
                    _ => return None,
                };
        }
        Some(v)
    }

    fn string(&mut self) -> Option<String> {
        if self.bytes.get(self.at) != Some(&b'"') {
            return None;
        }
        self.at += 1;
        let mut out = String::new();
        loop {
            let b = *self.bytes.get(self.at)?;
            match b {
                b'"' => {
                    self.at += 1;
                    return Some(out);
                }
                b'\\' => {
                    self.at += 1;
                    let esc = *self.bytes.get(self.at)?;
                    self.at += 1;
                    match esc {
                        b'"' => out.push('"'),
                        b'\\' => out.push('\\'),
                        b'/' => out.push('/'),
                        b'b' => out.push('\u{0008}'),
                        b'f' => out.push('\u{000c}'),
                        b'n' => out.push('\n'),
                        b'r' => out.push('\r'),
                        b't' => out.push('\t'),
                        b'u' => {
                            let first = self.hex4()?;
                            if (0xD800..0xDC00).contains(&first) {
                                // High surrogate: a low one must follow.
                                if self.bytes.get(self.at) == Some(&b'\\')
                                    && self.bytes.get(self.at + 1) == Some(&b'u')
                                {
                                    self.at += 2;
                                    let second = self.hex4()?;
                                    if !(0xDC00..0xE000).contains(&second) {
                                        return None;
                                    }
                                    let cp =
                                        0x1_0000 + ((first - 0xD800) << 10) + (second - 0xDC00);
                                    out.push(char::from_u32(cp)?);
                                } else {
                                    return None;
                                }
                            } else if (0xDC00..0xE000).contains(&first) {
                                return None;
                            } else {
                                out.push(char::from_u32(first)?);
                            }
                        }
                        _ => return None,
                    }
                }
                0x00..=0x1f => return None,
                _ => {
                    // A plain run, copied whole: everything up
                    // to the next quote, escape or control byte.
                    // Those three are ASCII, and an ASCII byte
                    // never occurs inside a multi-byte scalar,
                    // so the run always starts and ends on a
                    // char boundary of the &str input. Copying
                    // one scalar at a time cost ~20 ns a byte
                    // on a release list (bench, Wave2 Lane F).
                    // The cap is checked on the run's length
                    // before copying: checking after the copy
                    // allocated one whole oversized run first.
                    let start = self.at;
                    while self
                        .bytes
                        .get(self.at)
                        .is_some_and(|c| !matches!(c, b'"' | b'\\' | 0x00..=0x1f))
                    {
                        self.at += 1;
                    }
                    let run = &self.bytes[start..self.at];
                    if run.len() > JSON_MAX_STRING.saturating_sub(out.len()) {
                        return None;
                    }
                    out.push_str(std::str::from_utf8(run).ok()?);
                }
            }
            if out.len() > JSON_MAX_STRING {
                return None;
            }
        }
    }
}

fn release_from_json(v: &Json) -> Result<Release, String> {
    // Draft/prerelease are recorded, not errors: the verdict
    // decides, so a manual check can still answer precisely.
    // A present-but-not-boolean flag is malformed data and
    // refuses the release: guessing false could offer a draft.
    let flag = |key: &str| -> Result<bool, String> {
        match v.get(key) {
            None => Ok(false),
            Some(j) => j
                .as_bool()
                .ok_or_else(|| format!("the release {key} flag is not a boolean")),
        }
    };
    let draft = flag("draft")?;
    let prerelease = flag("prerelease")?;
    let tag = v
        .get("tag_name")
        .and_then(Json::as_str)
        .ok_or("release has no version tag")?;
    if tag.trim().chars().count() > MAX_TAG_CHARS || parse_version(tag).is_none() {
        return Err("the latest release tag is not a version".into());
    }
    // The checksum scan sees the full notes; only the display
    // copy is truncated, so a checksum past the cap still
    // counts. A disagreement is carried on the release, not
    // raised here: the verdict is judged before the checksum.
    let notes_full = v.get("body").and_then(Json::as_str).unwrap_or("").trim();
    let (named_checksums, generic_checksums) = notes_checksums(notes_full);
    let notes = notes_full.chars().take(MAX_NOTES_CHARS).collect::<String>();
    let mut assets = Vec::new();
    // Duplicate Airo.exe assets are counted before any URL
    // filtering: one good and one off-allowlist is still two
    // exes claiming the name, and guessing is refused.
    let mut exe_assets = 0usize;
    if let Some(list) = v.get("assets").and_then(Json::as_arr) {
        for a in list.iter() {
            if a.get("name")
                .and_then(Json::as_str)
                .is_some_and(|n| n.eq_ignore_ascii_case("Airo.exe"))
            {
                exe_assets += 1;
            }
        }
        // Every asset is scanned: the Airo.exe past the 64th
        // asset is still the installable one. The response
        // body cap bounds how many there can be.
        for a in list.iter() {
            let (Some(name), Some(url)) = (
                a.get("name").and_then(Json::as_str),
                a.get("browser_download_url").and_then(Json::as_str),
            ) else {
                continue;
            };
            if !update_url_allowed(url) {
                continue;
            }
            let sha256 = a
                .get("digest")
                .and_then(Json::as_str)
                .and_then(|d| d.strip_prefix("sha256:"))
                .map(str::to_ascii_lowercase)
                .filter(|d| d.len() == 64 && d.bytes().all(|b| b.is_ascii_hexdigit()));
            assets.push(ReleaseAsset {
                name: name.to_string(),
                url: url.to_string(),
                size: a.get("size").and_then(Json::as_u64).unwrap_or(0),
                sha256,
            });
        }
    }
    let mut asset = if exe_assets == 1 {
        pick_asset(&assets)
    } else {
        None
    };
    let mut checksum_error = None;
    if let Some(asset) = &mut asset {
        let (sha256, error) =
            resolve_checksum(asset.sha256.take(), &named_checksums, &generic_checksums);
        asset.sha256 = sha256;
        checksum_error = error;
    }
    let html_url = v
        .get("html_url")
        .and_then(Json::as_str)
        .filter(|u| u.starts_with("https://github.com/") && update_url_allowed(u))
        .unwrap_or(RELEASES_PAGE)
        .to_string();
    Ok(Release {
        version: tag.trim().trim_start_matches(['v', 'V']).to_string(),
        notes,
        html_url,
        asset,
        draft,
        prerelease,
        checksum_error,
    })
}

#[cfg(test)]
pub fn parse_release_json(text: &str) -> Result<Release, String> {
    let v = JsonParser::parse(text).ok_or("release data unreadable")?;
    release_from_json(&v)
}

/// The list form (every copy): the highest version that may
/// be offered over `current` and is neither dismissed nor
/// rolled back, or the highest non-draft release when none
/// may, so a manual check still answers honestly. A dismissed
/// or blocked highest release must not hide an older
/// installable one below it, and a stable copy's list is
/// judged on stable releases alone — prereleases are filtered
/// out entirely, so neither the offer nor the manual answer
/// names one. Publish order never decides: the highest
/// version wins, so a hotfix published after a higher release
/// cannot hide it.
#[cfg(test)]
pub fn parse_release_list_json(
    text: &str,
    current: &str,
    blocked_version: &str,
    dismissed_version: &str,
) -> Result<Release, String> {
    parse_release_list_json_kind(text, current, blocked_version, dismissed_version, false)
}

/// The list form for a manual check: a rolled-back version
/// counts as offerable (the manual override), so the manual
/// check shows its offer instead of skipping to an older
/// release or answering "rolled back". A dismissed version
/// is still skipped exactly as in the automatic form.
pub fn parse_release_list_json_kind(
    text: &str,
    current: &str,
    blocked_version: &str,
    dismissed_version: &str,
    manual: bool,
) -> Result<Release, String> {
    let v = JsonParser::parse(text).ok_or("release data unreadable")?;
    let list = v.as_arr().ok_or("release data unreadable")?;
    let mut best_offered: Option<Release> = None;
    let mut best_seen: Option<Release> = None;
    for item in list.iter().take(64) {
        let release = match release_from_json(item) {
            Ok(r) => r,
            Err(e) => {
                // Only a release that parses as a newer version
                // can carry a malformed-flag error worth
                // surfacing; anything else unreadable is
                // skipped, the way a hand-edited tag must not
                // hide every update.
                let tag = item.get("tag_name").and_then(Json::as_str).unwrap_or("");
                let version = tag.trim().trim_start_matches(['v', 'V']);
                if is_newer(version, current) && e.contains("not a boolean") {
                    return Err(e);
                }
                continue;
            }
        };
        if release.draft {
            continue;
        }
        if !is_prerelease_version(current) && release_is_prerelease(&release) {
            continue;
        }
        let newer_than = |best: &Option<Release>| {
            best.as_ref().is_none_or(|b| {
                version_cmp(&release.version, &b.version) == Some(Ordering::Greater)
            })
        };
        if update_offered(&release, current)
            && (manual || !offer_blocked(&release, blocked_version))
            && !offer_dismissed(&release, dismissed_version)
            && newer_than(&best_offered)
        {
            best_offered = Some(release.clone());
        }
        if newer_than(&best_seen) {
            best_seen = Some(release);
        }
    }
    best_offered
        .or(best_seen)
        .ok_or_else(|| "no GitHub release found yet".to_string())
}

// --- Release notes: markdown subset -> styled blocks ---
// Notes are untrusted text. They are parsed into plain blocks
// and rendered as text only; markup never becomes HTML, links
// are never clickable, and checksum lines are dropped. The
// subset covers what release notes commonly carry — headings
// to ######, bullets (nested, numbered, task), code fences,
// tables flattened to lines, blockquotes, rules, HTML tags
// stripped — so common constructs never show as raw markup.

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NoteSpan {
    pub text: String,
    pub bold: bool,
    pub code: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum NoteBlock {
    Heading(String),
    Section(String),
    /// Bullet text and nesting level (0 = top).
    Bullet(Vec<NoteSpan>, u8),
    Para(Vec<NoteSpan>),
}

impl NoteBlock {
    fn is_empty_text(&self) -> bool {
        match self {
            NoteBlock::Heading(t) | NoteBlock::Section(t) => t.trim().is_empty(),
            NoteBlock::Bullet(spans, _) | NoteBlock::Para(spans) => {
                spans.iter().all(|s| s.text.trim().is_empty())
            }
        }
    }
}

/// Strip HTML tags (keeping their text), decode the common
/// entities, and drop control / bidi-format characters. A
/// `<br>` or block tag becomes a space so words never glue.
fn strip_html(text: &str) -> String {
    let mut out = String::new();
    let mut rest = text;
    while !rest.is_empty() {
        if rest.starts_with("<!--") {
            match rest.find("-->") {
                Some(end) => rest = &rest[end + 3..],
                None => break,
            }
        } else if rest.starts_with('<') {
            match rest.find('>') {
                Some(end) => {
                    let tag = rest[1..end].trim().trim_start_matches('/');
                    let name: String = tag
                        .chars()
                        .take_while(|c| c.is_ascii_alphanumeric())
                        .collect::<String>()
                        .to_ascii_lowercase();
                    if matches!(
                        name.as_str(),
                        "br" | "p"
                            | "div"
                            | "li"
                            | "tr"
                            | "td"
                            | "th"
                            | "h1"
                            | "h2"
                            | "h3"
                            | "h4"
                            | "h5"
                            | "h6"
                    ) {
                        out.push(' ');
                    }
                    rest = &rest[end + 1..];
                }
                None => {
                    out.push_str(rest);
                    break;
                }
            }
        } else if rest.starts_with('&') {
            let decoded = [
                ("&amp;", "&"),
                ("&lt;", "<"),
                ("&gt;", ">"),
                ("&quot;", "\""),
                ("&#39;", "'"),
                ("&apos;", "'"),
                ("&nbsp;", " "),
            ]
            .iter()
            .find(|(entity, _)| rest.starts_with(entity));
            match decoded {
                Some((entity, ch)) => {
                    out.push_str(ch);
                    rest = &rest[entity.len()..];
                }
                None => {
                    out.push('&');
                    rest = &rest[1..];
                }
            }
        } else {
            let ch = rest.chars().next().unwrap_or('\0');
            if !is_invisible(ch) {
                out.push(ch);
            }
            rest = &rest[ch.len_utf8()..];
        }
    }
    out
}

/// Inline markup: **bold** and __bold__, `code` (and ``code``),
/// ~~strike~~ as plain text, [link text](url) / ![alt](url) /
/// [text][ref] kept as text, *italic* and _italic_ -> plain.
/// Unclosed markers stay literal.
pub fn parse_note_spans(text: &str) -> Vec<NoteSpan> {
    let clean = strip_html(text);
    let mut spans: Vec<NoteSpan> = Vec::new();
    let mut plain = String::new();
    let mut rest = clean.as_str();
    let flush = |spans: &mut Vec<NoteSpan>, plain: &mut String| {
        if !plain.is_empty() {
            spans.push(NoteSpan {
                text: std::mem::take(plain),
                bold: false,
                code: false,
            });
        }
    };
    while !rest.is_empty() {
        let mut consumed = false;
        // Bold and strike, two-character markers first.
        for (mark, bold) in [("**", true), ("__", true), ("~~", false)] {
            if let Some(after) = rest.strip_prefix(mark) {
                if let Some(end) = after.find(mark).filter(|&e| e > 0) {
                    if bold {
                        flush(&mut spans, &mut plain);
                        // Bold text may itself carry code/links;
                        // keep it simple: inner markers parsed
                        // for text, bold wins.
                        let inner: String = parse_note_spans(&after[..end])
                            .into_iter()
                            .map(|s| s.text)
                            .collect();
                        spans.push(NoteSpan {
                            text: inner,
                            bold: true,
                            code: false,
                        });
                    } else {
                        plain.push_str(&after[..end]);
                    }
                    rest = &after[end + mark.len()..];
                    consumed = true;
                    break;
                }
            }
        }
        if consumed {
            continue;
        }
        if let Some(after) = rest.strip_prefix("``") {
            if let Some(end) = after.find("``").filter(|&e| e > 0) {
                flush(&mut spans, &mut plain);
                spans.push(NoteSpan {
                    text: after[..end].trim().to_string(),
                    bold: false,
                    code: true,
                });
                rest = &after[end + 2..];
                consumed = true;
            }
        } else if let Some(after) = rest.strip_prefix('`') {
            if let Some(end) = after.find('`').filter(|&e| e > 0) {
                flush(&mut spans, &mut plain);
                spans.push(NoteSpan {
                    text: after[..end].to_string(),
                    bold: false,
                    code: true,
                });
                rest = &after[end + 1..];
                consumed = true;
            }
        } else if rest.starts_with("![") || rest.starts_with('[') {
            let open = if rest.starts_with("![") { 2 } else { 1 };
            if let Some(close) = rest[open..].find(']').map(|i| i + open) {
                let tail = &rest[close + 1..];
                if let Some(after) = tail.strip_prefix('(') {
                    if let Some(end) = after.find(')') {
                        plain.push_str(&rest[open..close]);
                        rest = &after[end + 1..];
                        consumed = true;
                    }
                } else if tail.starts_with('[') {
                    if let Some(end) = tail.find(']') {
                        plain.push_str(&rest[open..close]);
                        rest = &tail[end + 1..];
                        consumed = true;
                    }
                }
            }
        } else if rest.starts_with('*') || rest.starts_with('_') {
            let mark = rest.chars().next().unwrap_or('*');
            let after = &rest[mark.len_utf8()..];
            if !after.starts_with(mark) {
                if let Some(end) = after.find(mark).filter(|&e| e > 0) {
                    let inner = &after[..end];
                    if !inner.contains(char::is_whitespace) {
                        plain.push_str(inner);
                        rest = &after[end + mark.len_utf8()..];
                        consumed = true;
                    }
                }
            }
        }
        if !consumed {
            let ch = rest.chars().next().unwrap_or('\0');
            plain.push(ch);
            rest = &rest[ch.len_utf8()..];
        }
    }
    flush(&mut spans, &mut plain);
    spans
}

fn is_invisible(c: char) -> bool {
    c.is_control() && c != '\t'
        || matches!(c,
            '\u{200b}'..='\u{200f}' | '\u{202a}'..='\u{202e}'
            | '\u{2060}'..='\u{2064}' | '\u{feff}')
}

fn plain_of(t: &str) -> String {
    parse_note_spans(t)
        .into_iter()
        .map(|s| s.text)
        .collect::<String>()
        .trim()
        .to_string()
}

/// A table separator row: cells of dashes with optional
/// alignment colons, pipes around them.
fn is_table_separator(line: &str) -> bool {
    let cells: Vec<&str> = line.trim().trim_matches('|').split('|').collect();
    !cells.is_empty()
        && cells.iter().all(|c| {
            let c = c.trim().trim_matches(':');
            !c.is_empty() && c.bytes().all(|b| b == b'-')
        })
        && line.contains('|')
}

/// One table row flattened: cells joined, markup parsed.
fn table_row_spans(line: &str) -> Vec<NoteSpan> {
    let cells: Vec<String> = line
        .trim()
        .trim_matches('|')
        .split('|')
        .map(|c| plain_of(c.trim()))
        .filter(|c| !c.is_empty())
        .collect();
    if cells.is_empty() {
        Vec::new()
    } else {
        vec![NoteSpan {
            text: cells.join(" \u{00b7} "),
            bold: false,
            code: false,
        }]
    }
}

/// List item at a line's start: (level, text). Bullets
/// `-`/`*`/`+`, numbered `1.`/`1)`, task boxes stripped.
/// Indent of two spaces (or a tab) per nesting level.
fn list_item(raw: &str) -> Option<(u8, &str)> {
    let mut indent = 0usize;
    let mut rest = raw;
    loop {
        if let Some(r) = rest.strip_prefix("  ") {
            indent += 1;
            rest = r;
        } else if let Some(r) = rest.strip_prefix('\t') {
            indent += 1;
            rest = r;
        } else if let Some(r) = rest.strip_prefix(' ') {
            // One stray space still counts as nesting when a
            // marker follows; the marker check below decides.
            indent += 1;
            rest = r;
            break;
        } else {
            break;
        }
    }
    let level = indent.min(3) as u8;
    let text = rest
        .strip_prefix("- ")
        .or_else(|| rest.strip_prefix("* "))
        .or_else(|| rest.strip_prefix("+ "))
        .or_else(|| {
            let digits: usize = rest.bytes().take_while(|b| b.is_ascii_digit()).count();
            if (1..=3).contains(&digits)
                && (rest[digits..].starts_with(". ") || rest[digits..].starts_with(") "))
            {
                Some(&rest[digits + 2..])
            } else {
                None
            }
        })?;
    let text = text
        .strip_prefix("[ ] ")
        .or_else(|| text.strip_prefix("[x] "))
        .or_else(|| text.strip_prefix("[X] "))
        .unwrap_or(text);
    Some((level, text.trim()))
}

/// Whole notes -> blocks. Wrapped continuation lines join the
/// bullet or paragraph above them; blank lines, rules, HTML
/// comments and checksum lines are dropped; empty headings
/// and bullets are dropped, so notes of nothing but markup
/// read as no notes.
pub fn parse_notes(notes: &str) -> Vec<NoteBlock> {
    let mut blocks: Vec<NoteBlock> = Vec::new();
    let mut in_fence = false;
    let mut in_table = false;
    for raw in notes.lines() {
        let line = raw.trim();
        // Code fences: the fence line (and its language) goes,
        // the lines inside stay as code text.
        if line.starts_with("```") || line.starts_with("~~~") {
            in_fence = !in_fence;
            continue;
        }
        if in_fence {
            if !line.is_empty() {
                blocks.push(NoteBlock::Para(vec![NoteSpan {
                    text: strip_html(line),
                    bold: false,
                    code: true,
                }]));
            }
            continue;
        }
        if line.is_empty()
            || matches!(
                line,
                "---" | "***" | "___" | "===" | "--" | "**" | "-" | "*" | "+"
            )
            || (line.len() <= 6 && line.bytes().all(|b| b == b'#'))
            || line.starts_with("<!--")
            || checksum_line_value(line).is_some()
        {
            in_table = false;
            continue;
        }
        // Tables: a separator row starts one (the header row
        // above it was already flattened as a paragraph; move
        // it to a bullet row for one consistent shape), rows
        // flatten to bullet lines, the first non-row ends it.
        if is_table_separator(line) {
            in_table = true;
            if let Some(NoteBlock::Para(spans)) = blocks.last() {
                let spans = spans.clone();
                *blocks.last_mut().unwrap() = NoteBlock::Bullet(spans, 0);
            }
            continue;
        }
        if line.contains('|') && (in_table || line.starts_with('|')) {
            let spans = table_row_spans(line);
            if !spans.is_empty() {
                blocks.push(NoteBlock::Bullet(spans, 0));
            }
            in_table = true;
            continue;
        }
        in_table = false;
        // Blockquotes: strip the markers, parse what is inside
        // as its own line (bullet or paragraph).
        let mut inner = line;
        while let Some(r) = inner.strip_prefix('>') {
            inner = r.trim_start();
        }
        let quoted = inner != line;
        let line = inner;
        if line.is_empty() {
            continue;
        }
        // Headings # to ######: #/## are headings, the rest
        // sections, all larger than body text.
        let hashes = line.bytes().take_while(|b| *b == b'#').count();
        if (1..=6).contains(&hashes) && line[hashes..].starts_with(' ') {
            let text = plain_of(line[hashes + 1..].trim().trim_end_matches('#').trim());
            if !text.is_empty() {
                blocks.push(if hashes <= 2 {
                    NoteBlock::Heading(text)
                } else {
                    NoteBlock::Section(text)
                });
            }
            continue;
        }
        if let Some((level, text)) = list_item(if quoted { line } else { raw }) {
            if !text.is_empty() {
                blocks.push(NoteBlock::Bullet(parse_note_spans(text), level));
            }
            continue;
        }
        if quoted {
            blocks.push(NoteBlock::Para(parse_note_spans(line)));
            continue;
        }
        if let Some(last) = blocks.last_mut() {
            let extra = parse_note_spans(line);
            match last {
                NoteBlock::Bullet(spans, _) | NoteBlock::Para(spans) => {
                    spans.push(NoteSpan {
                        text: " ".into(),
                        bold: false,
                        code: false,
                    });
                    spans.extend(extra);
                }
                _ => blocks.push(NoteBlock::Para(extra)),
            }
        } else {
            blocks.push(NoteBlock::Para(parse_note_spans(line)));
        }
    }
    blocks.retain(|b| !b.is_empty_text());
    blocks
}

// --- Notification policy ---
// Ask once per version with a banner. Later (saved) hides the
// banner for this run and re-offers on the next launch,
// bypassing the throttle once; the badge and menu entry stay
// meanwhile. Dismiss (saved) is final for that version: no
// banner, no badge, no menu offer, no Install — a manual
// check only reports the dismissal. A newer version banners
// again. Checks off means no banner, unless the user just
// asked by hand, which always answers.

pub fn update_banner_visible(
    release_version: Option<&str>,
    dismissed_version: &str,
    later_version: &str,
    checks_enabled: bool,
    found_manually: bool,
) -> bool {
    let Some(version) = release_version else {
        return false;
    };
    if versions_equal(version, dismissed_version) || versions_equal(version, later_version) {
        return false;
    }
    checks_enabled || found_manually
}

/// The badge shows while an update is waiting or in flight —
/// never for a dismissed version, which is not waiting.
pub fn update_badge_visible(release_version: Option<&str>, dismissed_version: &str) -> bool {
    match release_version {
        Some(version) => !versions_equal(version, dismissed_version),
        None => false,
    }
}

// --- Download verification ---

/// MZ header, PE signature at the header's own offset, x86-64
/// machine, PE32+ optional header, not a DLL, Windows GUI
/// subsystem, a real entry point and section count. A
/// hash-matching non-program (an archive, a DLL or a console
/// stub uploaded under the exe name) is refused.
pub fn is_pe_exe(bytes: &[u8]) -> bool {
    if bytes.len() < 64 || &bytes[..2] != b"MZ" {
        return false;
    }
    let off = u32::from_le_bytes([bytes[60], bytes[61], bytes[62], bytes[63]]) as usize;
    // COFF header is 20 bytes after the 4-byte signature; the
    // optional header must be present in full to the subsystem
    // field (68 bytes in, PE32+ layout).
    let Some(pe) = bytes.get(off..off + 24 + 70) else {
        return false;
    };
    if &pe[..4] != b"PE\0\0" {
        return false;
    }
    let u16_at = |i: usize| u16::from_le_bytes([pe[i], pe[i + 1]]);
    // Machine 0x8664 (x86-64), 1..=96 sections.
    if u16_at(4) != 0x8664 || !(1..=96).contains(&u16_at(6)) {
        return false;
    }
    // Optional-header size must cover the subsystem field.
    if u16_at(20) < 70 {
        return false;
    }
    // Characteristics: IMAGE_FILE_DLL (0x2000) is a library,
    // not a program Airo can swap in and run.
    if u16_at(22) & 0x2000 != 0 {
        return false;
    }
    // Optional header magic 0x20B (PE32+).
    if u16_at(24) != 0x20b {
        return false;
    }
    // Entry point (optional header +16) must be real.
    let entry = u32::from_le_bytes([pe[40], pe[41], pe[42], pe[43]]);
    if entry == 0 {
        return false;
    }
    // Subsystem (optional header +68): 2 is Windows GUI, the
    // subsystem Airo ships with. A console program is not it.
    u16_at(24 + 68) == 2
}

#[cfg(test)]
pub fn verify_download(bytes: &[u8], asset: &ReleaseAsset) -> Result<(), String> {
    verify_download_parts(
        bytes,
        bytes.len() as u64,
        &super::sha256::sha256_hex(bytes),
        asset,
    )
}

/// The same verification for a streamed file: `head` is the
/// first bytes (enough for the PE header), `total` the whole
/// size, `sha256_hex` the digest computed while streaming.
/// The whole exe never has to sit in memory to be checked.
pub fn verify_download_parts(
    head: &[u8],
    total: u64,
    sha256_hex: &str,
    asset: &ReleaseAsset,
) -> Result<(), String> {
    // No checksum, no install: size and MZ magic alone never
    // prove the download is the release asset.
    let Some(want) = &asset.sha256 else {
        return Err(
            "this release has no SHA-256 checksum, so the download cannot be checked; nothing was installed"
                .into(),
        );
    };
    if asset.size == 0 || total != asset.size {
        return Err(format!(
            "the download did not finish ({total} of {} bytes); nothing was installed",
            asset.size
        ));
    }
    if !(MIN_EXE_BYTES as u64..=MAX_EXE_BYTES as u64).contains(&total) {
        return Err("the download is not a plausible Airo.exe; nothing was installed".into());
    }
    if !is_pe_exe(head) {
        return Err("the download is not a Windows program; nothing was installed".into());
    }
    if sha256_hex != want.as_str() {
        return Err("the download does not match its SHA-256 checksum, so it was thrown away; nothing was installed".into());
    }
    Ok(())
}

/// Healthy-start proof for a swapped-in copy: liveness,
/// nothing more. The caller has already seen the window
/// exist; proof is the sampler sequence advancing across
/// at least two seconds from the first observation. One
/// tick proves almost nothing (a copy quit at once must
/// keep counting attempts), so the interval is real — but
/// painted frames are not required and visibility is
/// irrelevant: a copy hidden to the tray, minimized, or
/// wedged in paint before its first frame is still a
/// working copy, and demanding paint rolled exactly those
/// back. A paint wedge is a window bug to rescue, not a
/// bad update to revert.
pub fn healthy_proof_met(first_seq: u64, seq: u64, elapsed_ms: u64) -> bool {
    elapsed_ms >= 2_000 && seq > first_seq
}

/// Whether the window side of the healthy proof holds. A
/// nonzero handle alone proved nothing: a copy whose window
/// died (handler panic, destroy) kept its stale handle and
/// its advancing sampler, and confirmed itself healthy
/// windowless. The window must be a live window now — or
/// have closed cleanly (user quit, install close) after the
/// baseline was taken while it lived, which is the shutdown
/// confirm a quick clean quit earns. A window gone any
/// other way never confirms.
pub fn healthy_window_ok(
    hwnd_nonzero: bool,
    is_window: bool,
    window_gone: bool,
    closed_cleanly: bool,
) -> bool {
    hwnd_nonzero && ((is_window && !window_gone) || (window_gone && closed_cleanly))
}

/// What the update-lock heartbeat does after one refresh
/// attempt. Only proven loss stops it: the token at the
/// lock path is another holder's. Every other failure —
/// sharing refusal, a transient write or sync error, the
/// file momentarily missing mid-break — retries, because a
/// heartbeat that died on one transient failure let the
/// stale-break take a live holder's lock three minutes
/// later, mid-install.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LockTouch {
    Refreshed,
    Lost,
    Transient,
}

pub fn lock_heartbeat_continues(touch: LockTouch) -> bool {
    touch != LockTouch::Lost
}

/// Whether a stale lock may be broken through the open
/// handle in hand: the file the handle names still carries
/// the judged token, and it is still stale (or its holder
/// still dead) judged from that same handle. A fresh lock
/// recreated at the path, or a holder that heartbeated
/// after the snapshot, fails this and is left exactly as
/// found — breaking by rename-aside-and-put-back could
/// strand that fresh lock at the aside name when another
/// lock landed at the path in the gap.
pub fn stale_break_allowed(
    judged_token: &str,
    handle_token: Option<&str>,
    now_secs: u64,
    handle_mtime_secs: Option<u64>,
    holder_dead: bool,
) -> bool {
    handle_token == Some(judged_token)
        && (holder_dead || update_lock_stale(now_secs, handle_mtime_secs, judged_token))
}

// --- Progress math ---

/// Whole percent downloaded, 0..=100. A zero total reads 0,
/// never a division by zero or a fake 100.
pub fn progress_percent(done: u64, total: u64) -> u32 {
    if total == 0 {
        return 0;
    }
    ((done.min(total) as u128 * 100) / total as u128) as u32
}

/// "1.2 of 1.9 MB (63%)" — one decimal, decimal MB, the unit
/// the release page itself shows.
pub fn progress_label(done: u64, total: u64) -> String {
    let mb = |n: u64| n as f64 / 1_000_000.0;
    format!(
        "{:.1} of {:.1} MB ({}%)",
        mb(done),
        mb(total),
        progress_percent(done, total)
    )
}

// --- Auto-check throttle ---

/// At most one automatic check per interval. A stamp more
/// than one interval in the future is bogus (clock moved) and
/// counts as due, so checks are never suppressed for days; a
/// stamp slightly ahead waits out the interval from the
/// stamp. A pre-epoch clock (now reads 0) never auto-checks:
/// the throttle could not be recorded, and checking every
/// minute forever is worse than waiting for a sane clock. A
/// manual check still works.
pub fn auto_check_due(now_secs: u64, last_check_secs: u64) -> bool {
    if now_secs == 0 {
        return false;
    }
    if last_check_secs == 0 || last_check_secs > now_secs.saturating_add(AUTO_CHECK_INTERVAL_SECS) {
        return true;
    }
    now_secs.saturating_sub(last_check_secs) >= AUTO_CHECK_INTERVAL_SECS
}

// --- Pending-update journal ---
// Written beside the exe before the swap, bound to the exe
// path it belongs to, and advanced through the swap phases
// (prepared -> swapping -> landed) so a crash mid-swap is
// recoverable by any Airo copy launched from the folder.
// Each launch of the new copy that actually takes the
// single-instance lock counts one attempt until it proves
// healthy; past MAX_UPDATE_ATTEMPTS the launch rolls back
// and the version is blocked from re-offer, so a bad release
// cannot loop update -> crash -> rollback -> re-offer.
// Plain lines, the config file's own idiom; anything
// unparseable is not ours and is never acted on. The older
// eight-line shape still parses (swap fields default).

/// Swap phase recorded in the journal.
pub mod swap_phase {
    /// Journal written, exe not yet moved.
    pub const PREPARED: u8 = 0;
    /// The exe is being moved aside / the new exe moved in:
    /// a crash here may leave the exe path missing, with the
    /// staged copy and the .old copy both beside it.
    pub const SWAPPING: u8 = 1;
    /// The new exe is in place, awaiting healthy proof.
    pub const LANDED: u8 = 2;
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Journal {
    /// Absolute path of the exe this journal belongs to.
    pub exe_path: String,
    pub from_version: String,
    pub to_version: String,
    /// Launches of the new copy that have not yet proven
    /// healthy.
    pub attempts: u32,
    /// The new copy reached a healthy start at least once.
    pub confirmed: bool,
    /// Version rolled back from; never offered again.
    pub blocked_version: String,
    /// A swapped-in copy is awaiting its healthy-start proof.
    /// False after confirmation or rollback; the journal then
    /// only remembers the blocked version, if any.
    pub pending: bool,
    /// One of `swap_phase::*`.
    pub swap: u8,
    /// Pre-staged new exe beside the exe (recovery source
    /// while the swap is in flight); "" when none.
    pub staged_path: String,
    /// SHA-256 the staged / landed exe must match.
    pub staged_sha256: String,
    pub staged_size: u64,
    /// Unix seconds the staged copy was prepared.
    pub staged_at: u64,
}

impl Journal {
    pub fn new(exe_path: String, from_version: String, to_version: String) -> Self {
        Self {
            exe_path,
            from_version,
            to_version,
            attempts: 0,
            confirmed: false,
            blocked_version: String::new(),
            pending: true,
            swap: swap_phase::PREPARED,
            staged_path: String::new(),
            staged_sha256: String::new(),
            staged_size: 0,
            staged_at: 0,
        }
    }

    /// A journal is only acted on when it names this exe and
    /// carries parseable versions. Anything else is ignored
    /// (and quarantined by the shell), never guessed at.
    pub fn applies_to(&self, exe_path: &str) -> bool {
        paths_equal(&self.exe_path, exe_path)
            && parse_version(&self.from_version).is_some()
            && parse_version(&self.to_version).is_some()
            && (self.blocked_version.is_empty() || parse_version(&self.blocked_version).is_some())
    }

    pub fn serialize(&self) -> String {
        let blocked = if self.blocked_version.is_empty() {
            "-"
        } else {
            &self.blocked_version
        };
        let staged = if self.staged_path.is_empty() {
            "-".to_string()
        } else {
            super::codec::hex(&self.staged_path)
        };
        let sha = if self.staged_sha256.is_empty() {
            "-"
        } else {
            &self.staged_sha256
        };
        format!(
            "airo update journal\nexe {}\nfrom {}\nto {}\nattempts {}\nconfirmed {}\npending {}\nblocked {}\nswap {}\nstaged {}\nsha256 {}\nsize {}\nstaged_at {}\n",
            super::codec::hex(&self.exe_path),
            self.from_version,
            self.to_version,
            self.attempts,
            self.confirmed as u8,
            self.pending as u8,
            blocked,
            self.swap,
            staged,
            sha,
            self.staged_size,
            self.staged_at
        )
    }

    /// Strict shape only: exact lines in exact order, exact
    /// values. A hand edit or a torn write parses as nothing.
    /// The older eight-line shape (ending at `blocked`) is
    /// accepted with swap fields defaulted.
    pub fn parse(text: &str) -> Option<Journal> {
        let mut lines = text.lines();
        if lines.next()?.trim_end_matches('\r') != "airo update journal" {
            return None;
        }
        let field = |lines: &mut std::str::Lines<'_>, key: &str| -> Option<String> {
            let line = lines.next()?.trim_end_matches('\r');
            let (k, v) = line.split_once(' ')?;
            if k == key && !v.is_empty() && !v.contains(' ') {
                Some(v.to_string())
            } else {
                None
            }
        };
        let exe_path = super::codec::dehex(&field(&mut lines, "exe")?)?;
        let from_version = field(&mut lines, "from")?;
        let to_version = field(&mut lines, "to")?;
        let attempts: u32 = field(&mut lines, "attempts")?.parse().ok()?;
        let confirmed = match field(&mut lines, "confirmed")?.as_str() {
            "0" => false,
            "1" => true,
            _ => return None,
        };
        let pending = match field(&mut lines, "pending")?.as_str() {
            "0" => false,
            "1" => true,
            _ => return None,
        };
        let blocked_raw = field(&mut lines, "blocked")?;
        let blocked_version = if blocked_raw == "-" {
            String::new()
        } else {
            blocked_raw
        };
        // Optional swap block: all five lines or none.
        let (swap, staged_path, staged_sha256, staged_size, staged_at) = match lines.clone().next()
        {
            None => (swap_phase::LANDED, String::new(), String::new(), 0, 0),
            Some(l) if l.trim().is_empty() => {
                (swap_phase::LANDED, String::new(), String::new(), 0, 0)
            }
            Some(_) => {
                let swap: u8 = field(&mut lines, "swap")?.parse().ok()?;
                if swap > swap_phase::LANDED {
                    return None;
                }
                let staged_raw = field(&mut lines, "staged")?;
                let staged_path = if staged_raw == "-" {
                    String::new()
                } else {
                    super::codec::dehex(&staged_raw)?
                };
                let sha_raw = field(&mut lines, "sha256")?;
                let staged_sha256 = if sha_raw == "-" {
                    String::new()
                } else if sha_raw.len() == 64 && sha_raw.bytes().all(|b| b.is_ascii_hexdigit()) {
                    sha_raw.to_ascii_lowercase()
                } else {
                    return None;
                };
                let staged_size: u64 = field(&mut lines, "size")?.parse().ok()?;
                let staged_at: u64 = field(&mut lines, "staged_at")?.parse().ok()?;
                (swap, staged_path, staged_sha256, staged_size, staged_at)
            }
        };
        if lines.next().is_some_and(|l| !l.trim().is_empty()) {
            return None;
        }
        let journal = Journal {
            exe_path,
            from_version,
            to_version,
            attempts,
            confirmed,
            blocked_version,
            pending,
            swap,
            staged_path,
            staged_sha256,
            staged_size,
            staged_at,
        };
        if parse_version(&journal.from_version).is_none()
            || parse_version(&journal.to_version).is_none()
            || (!journal.blocked_version.is_empty()
                && parse_version(&journal.blocked_version).is_none())
        {
            return None;
        }
        Some(journal)
    }
}

/// Windows path equality for journal binding: case-insensitive,
/// separator-insensitive, verbatim prefix ignored.
pub fn paths_equal(a: &str, b: &str) -> bool {
    fn norm(p: &str) -> String {
        p.trim()
            .strip_prefix(r"\\?\")
            .unwrap_or(p.trim())
            .replace('/', "\\")
            .trim_end_matches('\\')
            // Unicode lowercase, not ASCII: NTFS folds
            // non-ASCII case too, and an exe under a
            // non-ASCII folder must match its journal
            // however the path was cased.
            .to_lowercase()
    }
    !a.trim().is_empty() && norm(a) == norm(b)
}

/// What a launch must do about a pending journal. Counting
/// and rollback only ever apply to a launch of the new copy
/// itself (`running_version` is the journal's `to_version`):
/// an extra launch that signals the running copy, a manual
/// `--airo-updated` on the old exe, or a crash before the
/// swap landed never burns an attempt.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LaunchAction {
    /// No pending update for this exe/version: run normally.
    Run,
    /// Count this launch as an attempt, persist, then run.
    CountAndRun,
    /// Healthy already proven: clear the journal, run.
    ClearAndRun,
    /// The swap never landed for this running copy (it is the
    /// old version): clear the pending state, run. Nothing
    /// was installed, so nothing counts and nothing blocks.
    ClearPendingAndRun,
    /// Too many unproven starts: restore the backup, block
    /// the version, relaunch the restored exe.
    Rollback,
}

pub fn launch_action(
    journal: Option<&Journal>,
    exe_path: &str,
    running_version: &str,
) -> LaunchAction {
    let Some(journal) = journal else {
        return LaunchAction::Run;
    };
    if !journal.applies_to(exe_path) || !journal.pending {
        return LaunchAction::Run;
    }
    if journal.confirmed {
        return LaunchAction::ClearAndRun;
    }
    if !versions_equal(running_version, &journal.to_version) {
        // The old exe (crash before the swap, or the swap was
        // undone) or some other version entirely. Only the
        // old version may clear the pending state; a stranger
        // version leaves the journal exactly as found.
        return if versions_equal(running_version, &journal.from_version) {
            LaunchAction::ClearPendingAndRun
        } else {
            LaunchAction::Run
        };
    }
    if journal.attempts >= MAX_UPDATE_ATTEMPTS {
        return LaunchAction::Rollback;
    }
    LaunchAction::CountAndRun
}

/// What recovery must do about a journal found beside a
/// folder, from the state of the files in it. Decided here,
/// executed by the shell; every branch is exact.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RecoveryAction {
    /// Nothing interrupted: run normally.
    None,
    /// Exe missing mid-swap, staged copy verified: move it
    /// into place; the update lands.
    InstallStaged,
    /// Exe missing mid-swap, staged copy unusable, previous
    /// exe present and marked ours: put it back. The version
    /// is not blocked — the swap was interrupted, the new
    /// copy never proved anything either way.
    RestoreOld,
    /// Exe missing after the swap had landed and a rollback
    /// had already moved the failed exe aside (the `.failed`
    /// copy is the evidence): put the previous exe back and
    /// block the failed version, exactly as the rollback
    /// that was interrupted would have recorded.
    RestoreOldBlocked,
    /// Exe present and matching the staged hash while the
    /// journal still says swapping: the swap landed before
    /// the crash; mark it landed.
    MarkLanded,
    /// Exe missing and nothing verified to put back: leave
    /// every file exactly as found and say so.
    Stranded,
}

pub fn recovery_action(
    journal: Option<&Journal>,
    exe_exists: bool,
    exe_matches_staged: bool,
    staged_verified: bool,
    old_marked_ours: bool,
    failed_exists: bool,
) -> RecoveryAction {
    let Some(journal) = journal else {
        return RecoveryAction::None;
    };
    if !journal.pending {
        return RecoveryAction::None;
    }
    // Rollback crash window: the journal still says landed,
    // the failed exe was already renamed aside and the
    // previous exe not yet renamed back, so no exe sits at
    // the exe path and nothing would ever launch to finish
    // the rollback. The `.failed` copy is required evidence:
    // a landed journal with the exe simply missing (deleted,
    // renamed away by hand) is not ours to undo.
    if journal.swap == swap_phase::LANDED {
        return if !exe_exists && failed_exists && old_marked_ours {
            RecoveryAction::RestoreOldBlocked
        } else {
            RecoveryAction::None
        };
    }
    if journal.swap != swap_phase::SWAPPING {
        return RecoveryAction::None;
    }
    if exe_exists {
        return if exe_matches_staged {
            RecoveryAction::MarkLanded
        } else {
            RecoveryAction::None
        };
    }
    // Rollback gap in `swapping` dress: begin_rollback
    // records the journal swapping with the failed version
    // already blocked and the staged proof cleared, then the
    // renames run. A kill between them (failed exe aside, no
    // exe at the exe path, previous exe still `.old`) must
    // finish the rollback — restore `.old` and keep the
    // version blocked — never reinstall the staged copy.
    // The cleared proof is the tell: a verified staged copy
    // can only sit beside an INSTALL journal, which is what
    // a manual retry of a blocked version writes (the block
    // is carried into it). Judging that journal as a
    // rollback restored the old exe — or stranded the folder
    // when `.old` was unproven — instead of landing the
    // retry the user deliberately asked for. A blocked
    // version naming some other release is the ordinary
    // install journal carrying an older block; that swap
    // still installs either way.
    if versions_equal(&journal.blocked_version, &journal.to_version) && !staged_verified {
        return if old_marked_ours {
            RecoveryAction::RestoreOldBlocked
        } else {
            RecoveryAction::Stranded
        };
    }
    if staged_verified {
        RecoveryAction::InstallStaged
    } else if old_marked_ours {
        RecoveryAction::RestoreOld
    } else {
        RecoveryAction::Stranded
    }
}

/// Blocked version salvaged from a journal too corrupt to
/// parse whole: the one line that must survive quarantine,
/// or a rolled-back version is offered again. Only an exact
/// `blocked <version>` line with a parseable version counts;
/// anything else salvages nothing.
pub fn salvage_blocked_version(text: &str) -> Option<String> {
    text.lines().find_map(|line| {
        let value = line.trim_end_matches('\r').strip_prefix("blocked ")?;
        if value != "-" && !value.contains(' ') && parse_version(value).is_some() {
            Some(value.to_string())
        } else {
            None
        }
    })
}

/// Blocked version salvaged from a corrupt attempt marker:
/// its `version` line, only when a `blocked 1` line is also
/// present. A marker that never blocked salvages nothing.
pub fn salvage_attempt_blocked(text: &str) -> Option<String> {
    let mut version = None;
    let mut blocked = false;
    for line in text.lines() {
        let line = line.trim_end_matches('\r');
        if let Some(value) = line.strip_prefix("version ") {
            if !value.contains(' ') && parse_version(value).is_some() {
                version = Some(value.to_string());
            }
        } else if line == "blocked 1" {
            blocked = true;
        }
    }
    if blocked {
        version
    } else {
        None
    }
}

/// Seconds a lock may sit untouched before it counts as a
/// crashed holder's. A live holder's heartbeat refreshes
/// well inside this.
pub const UPDATE_LOCK_STALE_SECS: u64 = 180;

/// Seconds an empty lock file may sit before it counts as a
/// crashed holder's. The holder writes its token immediately
/// after creating the file, so an empty lock older than this
/// is a kill in that window (or a token write that failed):
/// without this it stranded recovery and installs behind the
/// full stale window, with a message telling the user to
/// close copies that were already gone.
pub const UPDATE_LOCK_EMPTY_STALE_SECS: u64 = 30;

/// Is the update lock a crashed holder's, safe to break?
/// Plain age past the stale window is. A modification time
/// in the future never ages, so it used to strand every
/// update after a clock step back: it counts as stale only
/// when it is plainly future AND the token's own timestamp
/// (pid-unix-counter) is plainly past, which a live holder
/// that just heartbeated cannot show. A future stamp with a
/// future or unreadable token is left alone — a live holder
/// after a clock step looks exactly like that until its next
/// heartbeat rewrites the stamp.
pub fn update_lock_stale(now_secs: u64, mtime_secs: Option<u64>, token: &str) -> bool {
    let Some(mtime) = mtime_secs else {
        return false;
    };
    if mtime <= now_secs {
        if token.trim().is_empty() {
            return now_secs - mtime > UPDATE_LOCK_EMPTY_STALE_SECS;
        }
        return now_secs - mtime > UPDATE_LOCK_STALE_SECS;
    }
    if mtime - now_secs <= UPDATE_LOCK_STALE_SECS {
        return false;
    }
    let token_time = token
        .trim()
        .split('-')
        .nth(1)
        .and_then(|t| t.parse::<u64>().ok());
    token_time.is_some_and(|t| t.saturating_add(UPDATE_LOCK_STALE_SECS) < now_secs)
}

/// The holder pid a lock token (`pid-unix-counter`) records,
/// when it records a plausible one. A lock whose holder pid
/// is dead is breakable at once, without waiting out the
/// stale window: a killed installer otherwise strands every
/// update and recovery behind its lock for minutes. Pid 0
/// and unparseable tokens name nobody and break nothing.
pub fn lock_token_pid(token: &str) -> Option<u32> {
    token
        .trim()
        .split('-')
        .next()
        .and_then(|p| p.parse::<u32>().ok())
        .filter(|pid| *pid != 0)
}

/// The unix second a lock token was minted, when readable.
/// Compared against the holder process's creation time, it
/// separates the real holder from a later process that
/// reused its pid.
pub fn lock_token_time(token: &str) -> Option<u64> {
    token
        .trim()
        .split('-')
        .nth(1)
        .and_then(|t| t.parse::<u64>().ok())
        .filter(|t| *t != 0)
}

/// Is this file name the pre-staged update copy's? Running
/// as `Airo-new.exe` is a recovery launch, never the
/// installed copy: it must not install over itself, and a
/// missing `Airo.exe` beside it is restored before it runs.
pub fn is_new_exe_name(file_name: &str) -> bool {
    file_name.eq_ignore_ascii_case("Airo-new.exe")
}

// --- Attempt marker ---
// The journal is the attempt record, but a journal write that
// keeps failing (sharing, a planted directory at a scratch
// name) must not silently stop the counting and loop a bad
// release forever. This small marker beside the exe is the
// fallback record: the count and the rolled-back block land
// here when the journal cannot take them, and the effective
// count is whichever record is higher. Plain lines, strict
// shape, like the journal.

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AttemptMarker {
    pub version: String,
    pub attempts: u32,
    /// This version was rolled back from; never offer it again
    /// even if the journal never recorded the block.
    pub blocked: bool,
}

pub fn serialize_attempt_marker(marker: &AttemptMarker) -> String {
    format!(
        "airo update attempts\nversion {}\nattempts {}\nblocked {}\n",
        marker.version, marker.attempts, marker.blocked as u8
    )
}

pub fn parse_attempt_marker(text: &str) -> Option<AttemptMarker> {
    let mut lines = text.lines();
    if lines.next()?.trim_end_matches('\r') != "airo update attempts" {
        return None;
    }
    let field = |lines: &mut std::str::Lines<'_>, key: &str| -> Option<String> {
        let line = lines.next()?.trim_end_matches('\r');
        let (k, v) = line.split_once(' ')?;
        if k == key && !v.is_empty() && !v.contains(' ') {
            Some(v.to_string())
        } else {
            None
        }
    };
    let version = field(&mut lines, "version")?;
    parse_version(&version)?;
    let attempts: u32 = field(&mut lines, "attempts")?.parse().ok()?;
    if attempts > 99 {
        return None;
    }
    let blocked = match field(&mut lines, "blocked")?.as_str() {
        "0" => false,
        "1" => true,
        _ => return None,
    };
    if lines.next().is_some_and(|l| !l.trim().is_empty()) {
        return None;
    }
    Some(AttemptMarker {
        version,
        attempts,
        blocked,
    })
}

/// The attempt count a launch must act on: the journal's, or
/// the fallback marker's when it names the same version and
/// counted further.
pub fn effective_attempts(
    journal_attempts: u32,
    journal_to_version: &str,
    marker: Option<&AttemptMarker>,
) -> u32 {
    match marker {
        Some(m) if versions_equal(&m.version, journal_to_version) => {
            journal_attempts.max(m.attempts)
        }
        _ => journal_attempts,
    }
}

// --- Pre-staged exe ownership marker ---
// Airo-new.exe beside the exe is only ever removed or replaced
// when it is proven ours: this marker, written before the
// staged copy is renamed into place, names the hash and size
// of the copy we put there. A stranger's file at that name
// (or ours with the marker lost) is never deleted; it is
// reported and left for the user to move.

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NewExeMarker {
    pub version: String,
    pub sha256: String,
    pub size: u64,
}

pub fn serialize_new_exe_marker(marker: &NewExeMarker) -> String {
    format!(
        "airo update new\nversion {}\nsha256 {}\nsize {}\n",
        marker.version, marker.sha256, marker.size
    )
}

pub fn parse_new_exe_marker(text: &str) -> Option<NewExeMarker> {
    let mut lines = text.lines();
    if lines.next()?.trim_end_matches('\r') != "airo update new" {
        return None;
    }
    let field = |lines: &mut std::str::Lines<'_>, key: &str| -> Option<String> {
        let line = lines.next()?.trim_end_matches('\r');
        let (k, v) = line.split_once(' ')?;
        if k == key && !v.is_empty() && !v.contains(' ') {
            Some(v.to_string())
        } else {
            None
        }
    };
    let version = field(&mut lines, "version")?;
    parse_version(&version)?;
    let sha256 = field(&mut lines, "sha256")?;
    if sha256.len() != 64 || !sha256.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    let size: u64 = field(&mut lines, "size")?.parse().ok()?;
    if size == 0 || lines.next().is_some_and(|l| !l.trim().is_empty()) {
        return None;
    }
    Some(NewExeMarker {
        version,
        sha256: sha256.to_ascii_lowercase(),
        size,
    })
}

// --- Persisted waiting offer ---
// A found update waits as banner and badge; without a record
// it vanished on quit and the 6-hour throttle kept the next
// launch silent, so Later's "next time Airo opens" could not
// be kept. The waiting offer is saved beside the exe and
// restored on the next launch with no network, validated the
// same way a fresh parse is, and expires with the throttle:
// once a new automatic check is due, the saved offer is
// stale and the check replaces it.

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WaitingOffer {
    pub release: Release,
    pub checked_at: u64,
    pub manual: bool,
}

/// Whether a saved offer is still inside its throttle window.
pub fn offer_fresh(checked_at: u64, now_secs: u64) -> bool {
    checked_at > 0 && now_secs > 0 && !auto_check_due(now_secs, checked_at)
}

pub fn serialize_waiting_offer(offer: &WaitingOffer) -> String {
    let hex_or_dash = |s: &str| {
        if s.is_empty() {
            "-".to_string()
        } else {
            super::codec::hex(s)
        }
    };
    let (asset_name, asset_url, asset_size, asset_sha) = match &offer.release.asset {
        Some(a) => (
            hex_or_dash(&a.name),
            hex_or_dash(&a.url),
            a.size,
            a.sha256.clone().unwrap_or_else(|| "-".into()),
        ),
        None => ("-".into(), "-".into(), 0, "-".into()),
    };
    format!(
        "airo update offer\nversion {}\nchecked_at {}\nmanual {}\ndraft {}\nprerelease {}\nhtml_url {}\nnotes {}\nasset_name {}\nasset_url {}\nasset_size {}\nasset_sha256 {}\nchecksum_error {}\n",
        offer.release.version,
        offer.checked_at,
        offer.manual as u8,
        offer.release.draft as u8,
        offer.release.prerelease as u8,
        hex_or_dash(&offer.release.html_url),
        hex_or_dash(&offer.release.notes),
        asset_name,
        asset_url,
        asset_size,
        asset_sha,
        hex_or_dash(offer.release.checksum_error.as_deref().unwrap_or("")),
    )
}

pub fn parse_waiting_offer(text: &str) -> Option<WaitingOffer> {
    let mut lines = text.lines();
    if lines.next()?.trim_end_matches('\r') != "airo update offer" {
        return None;
    }
    let field = |lines: &mut std::str::Lines<'_>, key: &str| -> Option<String> {
        let line = lines.next()?.trim_end_matches('\r');
        let (k, v) = line.split_once(' ')?;
        if k == key && !v.is_empty() && !v.contains(' ') {
            Some(v.to_string())
        } else {
            None
        }
    };
    let unhex = |v: String| -> Option<String> {
        if v == "-" {
            Some(String::new())
        } else {
            super::codec::dehex(&v)
        }
    };
    let flag = |v: String| -> Option<bool> {
        match v.as_str() {
            "0" => Some(false),
            "1" => Some(true),
            _ => None,
        }
    };
    let version = field(&mut lines, "version")?;
    if version.chars().count() > MAX_TAG_CHARS || parse_version(&version).is_none() {
        return None;
    }
    let checked_at: u64 = field(&mut lines, "checked_at")?.parse().ok()?;
    let manual = flag(field(&mut lines, "manual")?)?;
    let draft = flag(field(&mut lines, "draft")?)?;
    let prerelease = flag(field(&mut lines, "prerelease")?)?;
    let html_url = unhex(field(&mut lines, "html_url")?)?;
    let html_url = if html_url.starts_with("https://github.com/") && update_url_allowed(&html_url) {
        html_url
    } else {
        RELEASES_PAGE.to_string()
    };
    let notes = unhex(field(&mut lines, "notes")?)?;
    if notes.chars().count() > MAX_NOTES_CHARS {
        return None;
    }
    let asset_name = unhex(field(&mut lines, "asset_name")?)?;
    let asset_url = unhex(field(&mut lines, "asset_url")?)?;
    let asset_size: u64 = field(&mut lines, "asset_size")?.parse().ok()?;
    let asset_sha_raw = field(&mut lines, "asset_sha256")?;
    let checksum_error = unhex(field(&mut lines, "checksum_error")?)?;
    if checksum_error.chars().count() > 512 {
        return None;
    }
    if lines.next().is_some_and(|l| !l.trim().is_empty()) {
        return None;
    }
    let asset = if asset_name.is_empty() && asset_url.is_empty() && asset_size == 0 {
        None
    } else {
        // A saved asset faces the same rules as a freshly
        // parsed one: the exe name, an allowlisted URL and a
        // real digest shape, or the whole offer is junk. Size
        // is deliberately not judged here, exactly as the
        // fresh parse does not judge it: an implausible size
        // still banners, and checksum_preflight refuses it at
        // Install time with the reason named.
        if !asset_name.eq_ignore_ascii_case("Airo.exe") || !update_url_allowed(&asset_url) {
            return None;
        }
        let sha256 = if asset_sha_raw == "-" {
            None
        } else if asset_sha_raw.len() == 64 && asset_sha_raw.bytes().all(|b| b.is_ascii_hexdigit())
        {
            Some(asset_sha_raw.to_ascii_lowercase())
        } else {
            return None;
        };
        Some(ReleaseAsset {
            name: asset_name,
            url: asset_url,
            size: asset_size,
            sha256,
        })
    };
    Some(WaitingOffer {
        release: Release {
            version,
            notes,
            html_url,
            asset,
            draft,
            prerelease,
            checksum_error: if checksum_error.is_empty() {
                None
            } else {
                Some(checksum_error)
            },
        },
        checked_at,
        manual,
    })
}

// --- Update dialog geometry ---
// Pure layout for the update dialog, compressed in steps
// like the prompt: at 200% in a 1024x600 window the panel is
// clamped hard, and gaps, header and progress reserve yield
// before the notes viewport does. Notes-less phases shrink
// the panel to their content; phases with a release always
// reserve the progress row, so notes never shift when the
// download starts.

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct UpdateDialogLayout {
    pub panel: Rect,
    pub pad_x: i32,
    pub title: Rect,
    pub subtitle: Rect,
    /// Error line rect; height 0 when there is no error.
    pub error: Rect,
    /// Reserved progress row; height 0 without a release.
    pub progress: Rect,
    /// Notes viewport; height 0 without notes.
    pub notes: Rect,
    pub button_y: i32,
    pub button_h: i32,
    /// Compression step used: 0 full, 3 tightest.
    pub step: u8,
}

fn dialog_sc(v: i32, s: f32) -> i32 {
    (v as f32 * s).round() as i32
}

/// One compression step's logical pieces.
struct DialogStep {
    pad_top: i32,
    title_h: i32,
    sub_gap: i32,
    head_gap: i32,
    err_gap: i32,
    progress_h: i32,
    notes_gap: i32,
    button_h: i32,
    pad_bottom: i32,
    pad_x: i32,
}

const DIALOG_STEPS: [DialogStep; 4] = [
    DialogStep {
        pad_top: 18,
        title_h: 24,
        sub_gap: 2,
        head_gap: 12,
        err_gap: 10,
        progress_h: 38,
        notes_gap: 14,
        button_h: 32,
        pad_bottom: 20,
        pad_x: 22,
    },
    DialogStep {
        pad_top: 14,
        title_h: 22,
        sub_gap: 2,
        head_gap: 8,
        err_gap: 8,
        progress_h: 30,
        notes_gap: 10,
        button_h: 30,
        pad_bottom: 16,
        pad_x: 18,
    },
    DialogStep {
        pad_top: 10,
        title_h: 20,
        sub_gap: 0,
        head_gap: 6,
        err_gap: 6,
        progress_h: 24,
        notes_gap: 8,
        button_h: 28,
        pad_bottom: 12,
        pad_x: 14,
    },
    DialogStep {
        pad_top: 6,
        title_h: 18,
        sub_gap: 0,
        head_gap: 4,
        err_gap: 4,
        // One small-font line: the bar and its label sit side
        // by side in this row, so the label always fits.
        progress_h: 16,
        notes_gap: 6,
        button_h: 26,
        pad_bottom: 8,
        pad_x: 10,
    },
];

/// Small-font line height, logical: the unit subtitle, error
/// and the progress label are allocated in.
pub const DIALOG_LINE_H: i32 = 16;
/// Notes viewport floor, logical: two full notes lines
/// (2 x 19) plus the tightest inset (2 x 4).
pub const DIALOG_NOTES_MIN_H: i32 = 46;

fn dialog_panel_w(body: Rect, scale: f32) -> i32 {
    let margin_w = dialog_sc(40, scale).min((body.w / 8).max(0));
    dialog_sc(560, scale).min((body.w - margin_w).max(0)).max(0)
}

/// The dialog's inner text width at a compression step, so
/// wrapped subtitle/error heights are measured at the width
/// they will really be drawn at.
pub fn update_dialog_inner_w(body: Rect, scale: f32, step: u8) -> i32 {
    let panel_w = dialog_panel_w(body, scale);
    let pad_x =
        dialog_sc(DIALOG_STEPS[usize::from(step.min(3))].pad_x, scale).min((panel_w / 4).max(0));
    (panel_w - pad_x * 2).max(0)
}

/// Notes scrollbar thumb height: proportional to the visible
/// share of the text, with a floor that never fills the track
/// and a cap that always leaves drag travel while scrollable.
pub fn notes_thumb_h(track_h: i32, view_h: i32, total_h: i32, scale: f32) -> i32 {
    if track_h <= 0 {
        return 0;
    }
    if view_h <= 0 || total_h <= view_h {
        return track_h;
    }
    let proportional = (i64::from(track_h) * i64::from(view_h) / i64::from(total_h)) as i32;
    let floor = dialog_sc(24, scale).min(track_h / 2);
    let cap = (track_h - dialog_sc(12, scale))
        .max(track_h / 2)
        .min(track_h);
    proportional.clamp(floor.min(cap), cap)
}

/// Button row widths: natural widths when they fit, shrunk
/// padding next, then an equal share of the inner width with
/// the remainder handed out one pixel at a time so the row's
/// right edge lands exactly on the padding. Gaps yield before
/// a button is squeezed to nothing. Returns widths and gap.
pub fn update_button_widths(
    natural: &[i32],
    shrunk: &[i32],
    inner_w: i32,
    gap: i32,
) -> (Vec<i32>, i32) {
    let n = natural.len();
    if n == 0 || inner_w <= 0 {
        return (vec![0; n], 0);
    }
    let row =
        |widths: &[i32], gap: i32| widths.iter().sum::<i32>() + gap * (n.saturating_sub(1) as i32);
    if row(natural, gap) <= inner_w {
        return (natural.to_vec(), gap);
    }
    if shrunk.len() == n && row(shrunk, gap) <= inner_w {
        return (shrunk.to_vec(), gap);
    }
    let mut gap = gap.max(0);
    // Gaps yield before buttons do: while an equal share would
    // be under twice the gap, shrink the gap first.
    while gap > 0 && (inner_w - gap * (n.saturating_sub(1) as i32)).max(0) / n as i32 <= gap * 2 {
        gap -= 1;
    }
    let avail = (inner_w - gap * (n.saturating_sub(1) as i32)).max(0);
    let each = avail / n as i32;
    let remainder = avail % n as i32;
    let widths = (0..n)
        .map(|i| each + i32::from((i as i32) < remainder))
        .collect();
    (widths, gap)
}

/// Allocated section heights for one layout, in pixels.
struct DialogAlloc {
    pad_top: i32,
    title_h: i32,
    sub_gap: i32,
    subtitle_h: i32,
    head_gap: i32,
    error_h: i32,
    err_gap: i32,
    progress_h: i32,
    notes_gap: i32,
    notes_h: i32,
    button_h: i32,
    pad_bottom: i32,
}

impl DialogAlloc {
    fn total(&self) -> i32 {
        self.pad_top
            + self.title_h
            + self.sub_gap
            + self.subtitle_h
            + self.head_gap
            + self.error_h
            + self.err_gap
            + self.progress_h
            + self.notes_gap
            + self.notes_h
            + self.button_h
            + self.pad_bottom
    }
}

/// Lay the dialog out inside `body`. `subtitle_h` and
/// `error_h` are measured wrapped heights in pixels (0 error
/// height = no error line). The panel never leaves the body,
/// sections never overlap, and the buttons always fit.
///
/// Allocation priority in a clamped panel (200% in a small
/// window): the error line is visible first, then a notes
/// viewport of at least two full lines, then the progress
/// row, then the subtitle — boilerplate that yields, to one
/// line and then to nothing, before anything the user must
/// read is squeezed. Extra room goes back in the same order.
pub fn update_dialog_layout(
    body: Rect,
    scale: f32,
    has_notes: bool,
    subtitle_h: i32,
    error_h: i32,
) -> UpdateDialogLayout {
    let sc = |v: i32| dialog_sc(v, scale);
    let panel_w = dialog_panel_w(body, scale);
    let margin_h = sc(20).min((body.h / 8).max(0));
    let max_panel_h = (body.h - margin_h).max(0);
    let subtitle_in = subtitle_h.max(sc(DIALOG_LINE_H));
    let error_in = error_h.max(0);
    let line = sc(DIALOG_LINE_H);
    let notes_min = sc(DIALOG_NOTES_MIN_H);

    let initial = |step: usize| {
        let st = &DIALOG_STEPS[step];
        DialogAlloc {
            pad_top: sc(st.pad_top),
            title_h: sc(st.title_h),
            sub_gap: sc(st.sub_gap),
            subtitle_h: subtitle_in,
            head_gap: sc(st.head_gap),
            error_h: error_in,
            err_gap: if error_in > 0 { sc(st.err_gap) } else { 0 },
            progress_h: if has_notes { sc(st.progress_h) } else { 0 },
            notes_gap: if has_notes { sc(st.notes_gap) } else { 0 },
            notes_h: 0,
            button_h: sc(st.button_h),
            pad_bottom: sc(st.pad_bottom),
        }
    };
    // First step whose notes viewport is roomy (or, without
    // notes, whose content fits), else the tightest step.
    let mut step = 3usize;
    for candidate in 0..4 {
        let fixed = initial(candidate).total();
        let fits = if has_notes {
            max_panel_h - fixed >= sc(120)
        } else {
            fixed <= max_panel_h
        };
        if fits {
            step = candidate;
            break;
        }
    }
    let st = &DIALOG_STEPS[step];
    let mut alloc = initial(step);
    let fixed = alloc.total();
    if has_notes && fixed + notes_min <= max_panel_h {
        // Roomy or merely snug: full subtitle and error, the
        // notes take what is left up to the desired height.
        alloc.notes_h = (fixed + sc(342)).min(max_panel_h) - fixed;
    } else if !has_notes && fixed <= max_panel_h {
        // Notes-less phases shrink to their content.
    } else {
        // Clamped: allocate by priority inside the tallest
        // panel the body allows.
        let gaps = sc(2) + if error_in > 0 { sc(2) } else { 0 } + if has_notes { sc(2) } else { 0 };
        let error_first = if error_in > 0 { line.min(error_in) } else { 0 };
        // Mandatory pieces, with a smaller tier when even the
        // error plus a minimum notes viewport cannot fit.
        let mandatory = |pad_top: i32, title_h: i32, button_h: i32, pad_bottom: i32| {
            (sc(pad_top), sc(title_h), sc(button_h), sc(pad_bottom))
        };
        let (pad_top, title_h, button_h, pad_bottom) = {
            let first = mandatory(4, st.title_h, st.button_h, 6);
            let first_total = first.0 + first.1 + first.2 + first.3;
            if has_notes && max_panel_h - first_total - gaps - error_first < notes_min {
                mandatory(2, 16, 24, 4)
            } else {
                first
            }
        };
        let mandatory_total = pad_top + title_h + button_h + pad_bottom;
        let mut avail = (max_panel_h - mandatory_total - gaps).max(0);
        // Error first, a full line of it.
        let mut error_alloc = error_first.min(avail);
        avail -= error_alloc;
        // Then the notes floor, the progress row and one
        // subtitle line, each only whole.
        let mut notes_alloc = if has_notes { notes_min.min(avail) } else { 0 };
        avail -= notes_alloc;
        let mut progress_alloc = if has_notes && avail >= line { line } else { 0 };
        avail -= progress_alloc;
        let mut subtitle_alloc = if avail >= line { line } else { 0 };
        avail -= subtitle_alloc;
        // Extra room back, in priority order, a line at a
        // time so no half-line is ever allocated.
        let give_lines = |alloc: &mut i32, want: i32, avail: &mut i32| {
            let need = (want - *alloc).max(0);
            let take = if need <= *avail {
                need
            } else {
                (*avail / line) * line
            };
            *alloc += take;
            *avail -= take;
        };
        give_lines(&mut error_alloc, error_in, &mut avail);
        give_lines(&mut subtitle_alloc, subtitle_in, &mut avail);
        if has_notes && progress_alloc > 0 {
            // Top the row up toward the step height, but never
            // allocate a partial row the label cannot fit in.
            let want = sc(st.progress_h);
            let take = (want - progress_alloc).max(0).min(avail);
            progress_alloc += take;
            avail -= take;
        }
        if has_notes {
            // The notes take everything left: the panel is as
            // tall as the body allows and nothing is blank.
            notes_alloc += avail;
            avail = 0;
        }
        alloc = DialogAlloc {
            pad_top,
            title_h,
            sub_gap: 0,
            subtitle_h: subtitle_alloc,
            head_gap: sc(2),
            error_h: error_alloc,
            err_gap: if error_in > 0 { sc(2) } else { 0 },
            progress_h: progress_alloc,
            notes_gap: if has_notes { sc(2) } else { 0 },
            notes_h: notes_alloc,
            button_h,
            pad_bottom,
        };
        let _ = avail;
    }
    let panel_h = alloc.total().min(max_panel_h);
    let panel = Rect::new(
        body.x + (body.w - panel_w) / 2,
        body.y + (body.h - panel_h) / 2,
        panel_w,
        panel_h,
    );
    let pad_x = sc(st.pad_x).min((panel_w / 4).max(0));
    let inner_w = (panel_w - pad_x * 2).max(0);
    let x = panel.x + pad_x;
    let button_h = alloc.button_h.min(panel_h);
    let pad_bottom = alloc.pad_bottom.min((panel_h - button_h).max(0));
    let button_y = panel.bottom() - pad_bottom - button_h;
    // Feasible sizes never clamp here; an absurdly small body
    // still keeps every section inside the panel, in order.
    let mut y = panel.y + alloc.pad_top.min((button_y - panel.y).max(0));
    let section = |y: &mut i32, h: i32, gap: i32| {
        let h = h.min((button_y - *y).max(0));
        let rect = Rect::new(x, *y, inner_w, h);
        *y += h + gap;
        rect
    };
    let title = section(&mut y, alloc.title_h, alloc.sub_gap);
    let subtitle = section(&mut y, alloc.subtitle_h, alloc.head_gap);
    let error = section(&mut y, alloc.error_h, alloc.err_gap);
    let progress = section(&mut y, alloc.progress_h, alloc.notes_gap);
    let notes = section(&mut y, alloc.notes_h, 0);
    UpdateDialogLayout {
        panel,
        pad_x,
        title,
        subtitle,
        error,
        progress,
        notes,
        button_y,
        button_h,
        step: step as u8,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn release(version: &str) -> Release {
        Release {
            version: version.into(),
            notes: String::new(),
            html_url: RELEASES_PAGE.into(),
            asset: None,
            draft: false,
            prerelease: false,
            checksum_error: None,
        }
    }

    fn asset(sha256: Option<String>, size: u64) -> ReleaseAsset {
        ReleaseAsset {
            name: "Airo.exe".into(),
            url: "https://github.com/iK4w4/Airo/releases/download/0.4.1/Airo.exe".into(),
            size,
            sha256,
        }
    }

    #[test]
    fn version_compare_exact() {
        assert_eq!(version_cmp("0.4.1", "0.4.0"), Some(Ordering::Greater));
        assert_eq!(version_cmp("0.4.0", "0.4.0"), Some(Ordering::Equal));
        assert_eq!(version_cmp("0.3.9", "0.4.0"), Some(Ordering::Less));
        assert_eq!(version_cmp("1.0.0", "0.99.99"), Some(Ordering::Greater));
        assert_eq!(version_cmp("0.10.0", "0.9.0"), Some(Ordering::Greater));
        // Bare tags and v-tags are the same version.
        assert_eq!(version_cmp("v0.4.0", "0.4.0"), Some(Ordering::Equal));
        assert_eq!(version_cmp("0.4", "0.4.0"), Some(Ordering::Equal));
        assert_eq!(version_cmp("0.4.0.1", "0.4.0"), Some(Ordering::Greater));
        // Build metadata does not order.
        assert_eq!(version_cmp("0.4.0+7", "0.4.0"), Some(Ordering::Equal));
        // Junk is not a version.
        // The older eight-line shape still parses, landed.
        let old = Journal::parse(
            "airo update journal\nexe 433a5c5c417070735c4169726f2e657865\nfrom 0.4.0\nto 0.4.1\nattempts 1\nconfirmed 0\npending 1\nblocked -\n",
        )
        .unwrap();
        assert_eq!(old.swap, swap_phase::LANDED);
        assert_eq!(old.attempts, 1);
        for junk in [
            "", "x", "0..1", "0.4.x", "-1", "0.4-", "0.4-a..b", "0.4-a b",
        ] {
            assert_eq!(version_cmp(junk, "0.4.0"), None, "{junk:?}");
        }
    }

    #[test]
    fn prerelease_order_exact() {
        // A prerelease sorts before its release, after the last.
        assert_eq!(version_cmp("0.5.0-beta", "0.5.0"), Some(Ordering::Less));
        assert_eq!(version_cmp("0.5.0-beta", "0.4.0"), Some(Ordering::Greater));
        assert_eq!(
            version_cmp("0.5.0-alpha", "0.5.0-beta"),
            Some(Ordering::Less)
        );
        assert_eq!(
            version_cmp("0.5.0-beta.2", "0.5.0-beta.10"),
            Some(Ordering::Less)
        );
        assert_eq!(
            version_cmp("0.5.0-beta.1", "0.5.0-beta"),
            Some(Ordering::Greater)
        );
        assert_eq!(version_cmp("0.5.0-1", "0.5.0-alpha"), Some(Ordering::Less));
        assert_eq!(
            version_cmp("0.5.0-rc.1", "0.5.0-rc.1"),
            Some(Ordering::Equal)
        );
        // Numeric identifiers past u64 range still compare as
        // numbers (by stripped length, then lexicographically),
        // never as text: 23 nines is below 1 followed by 23
        // zeros, and any number sorts before a text identifier.
        assert_eq!(
            version_cmp(
                "0.5.0-beta.99999999999999999999999",
                "0.5.0-beta.100000000000000000000000"
            ),
            Some(Ordering::Less)
        );
        assert_eq!(
            version_cmp("0.5.0-beta.99999999999999999999999", "0.5.0-beta.alpha"),
            Some(Ordering::Less)
        );
        assert_eq!(
            version_cmp("0.5.0-beta.00000000000000000000001", "0.5.0-beta.1"),
            Some(Ordering::Equal)
        );
        assert_eq!(
            canonical_version("0.5.0-beta.00000000000000000000001").as_deref(),
            Some("0.5.0-beta.1")
        );
    }

    #[test]
    fn offered_rules_exact() {
        assert!(update_offered(&release("0.4.1"), "0.4.0"));
        assert!(!update_offered(&release("0.4.0"), "0.4.0"), "same");
        assert!(!update_offered(&release("0.3.0"), "0.4.0"), "downgrade");
        let mut draft = release("9.9.9");
        draft.draft = true;
        assert!(!update_offered(&draft, "0.4.0"), "draft");
        let mut pre = release("0.5.0-beta");
        pre.prerelease = true;
        assert!(!update_offered(&pre, "0.4.0"), "pre to stable");
        assert!(update_offered(&pre, "0.5.0-alpha"), "pre to pre");
        assert!(
            update_offered(&release("0.5.0"), "0.5.0-beta"),
            "stable to pre"
        );
        // Rolled back: never offered again, guard says why.
        assert!(offer_blocked(&release("0.4.1"), "0.4.1"));
        assert!(!offer_blocked(&release("0.4.2"), "0.4.1"));
        assert!(!offer_blocked(&release("0.4.1"), ""));
        assert!(install_guard(&release("0.4.1"), "0.4.0", "0.4.1", "").is_err());
        assert!(install_guard(&release("0.4.2"), "0.4.0", "0.4.1", "").is_ok());
        assert!(install_guard(&release("0.4.0"), "0.4.0", "", "").is_err());
    }

    const HEX64: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
    const HEX64_B: &str = "ffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffff";

    fn release_json(digest: Option<&str>, body: &str) -> String {
        let digest_field = match digest {
            Some(d) => format!(",\"digest\":\"sha256:{d}\""),
            None => String::new(),
        };
        format!(
            "{{\"tag_name\":\"0.4.1\",\"draft\":false,\"prerelease\":false,\
             \"html_url\":\"https://github.com/iK4w4/Airo/releases/tag/0.4.1\",\
             \"body\":{},\"assets\":[{{\"name\":\"Airo.exe\",\
             \"browser_download_url\":\"https://github.com/iK4w4/Airo/releases/download/0.4.1/Airo.exe\",\
             \"size\":1900000{digest_field}}},\
             {{\"name\":\"Airo-0.4.1.7z\",\
             \"browser_download_url\":\"https://github.com/iK4w4/Airo/releases/download/0.4.1/Airo-0.4.1.7z\",\
             \"size\":900000,\"digest\":\"sha256:{HEX64_B}\"}}]}}",
            json_string(body)
        )
    }

    fn json_string(s: &str) -> String {
        let mut out = String::from("\"");
        for c in s.chars() {
            match c {
                '"' => out.push_str("\\\""),
                '\\' => out.push_str("\\\\"),
                '\n' => out.push_str("\\n"),
                c => out.push(c),
            }
        }
        out.push('"');
        out
    }

    #[test]
    fn digest_from_asset_field() {
        let r = parse_release_json(&release_json(Some(HEX64), "notes")).unwrap();
        assert_eq!(r.version, "0.4.1");
        assert_eq!(r.asset.unwrap().sha256.as_deref(), Some(HEX64));
    }

    #[test]
    fn digest_from_notes_when_asset_has_none() {
        let body = format!("What's new\nSHA-256: {HEX64}\n");
        let r = parse_release_json(&release_json(None, &body)).unwrap();
        assert_eq!(r.asset.unwrap().sha256.as_deref(), Some(HEX64));
        // The checksum-file shape, bound to Airo.exe by name.
        let body = format!("{HEX64}  Airo.exe\n{HEX64_B}  Airo-0.4.1.7z\n");
        let r = parse_release_json(&release_json(None, &body)).unwrap();
        assert_eq!(r.asset.unwrap().sha256.as_deref(), Some(HEX64));
        // A hash line for the .7z alone is not the exe's hash.
        let body = format!("{HEX64_B}  Airo-0.4.1.7z\n");
        let r = parse_release_json(&release_json(None, &body)).unwrap();
        assert_eq!(r.asset.unwrap().sha256, None);
    }

    #[test]
    fn digest_disagreement_and_absence_refuse() {
        // Asset digest vs the single generic notes checksum
        // disagree: the parse carries the refusal, and the
        // preflight (judged after the verdict) raises it.
        let body = format!("SHA-256: {HEX64_B}");
        let r = parse_release_json(&release_json(Some(HEX64), &body)).unwrap();
        assert!(r
            .checksum_error
            .as_deref()
            .unwrap()
            .contains("does not match"));
        assert!(checksum_preflight(&r)
            .unwrap_err()
            .contains("does not match"));
        // Two generic lines, the digest matching one: the
        // other belongs to another file; no refusal.
        let body = format!("SHA-256: {HEX64}\nSHA-256: {HEX64_B}\n");
        let r = parse_release_json(&release_json(Some(HEX64), &body)).unwrap();
        assert_eq!(r.checksum_error, None);
        assert_eq!(r.asset.as_ref().unwrap().sha256.as_deref(), Some(HEX64));
        assert!(checksum_preflight(&r).is_ok());
        // Two generic lines and no digest to settle them: refuse.
        let r = parse_release_json(&release_json(None, &body)).unwrap();
        assert!(r.checksum_error.is_some());
        assert!(checksum_preflight(&r).is_err());
        // A named line disagreeing with the digest refuses even
        // when a generic line matches it.
        let body = format!("SHA-256: {HEX64}\n{HEX64_B}  Airo.exe\n");
        let r = parse_release_json(&release_json(Some(HEX64), &body)).unwrap();
        assert!(r.checksum_error.is_some());
        // Two different named lines refuse.
        let body = format!("{HEX64}  Airo.exe\n{HEX64_B}  Airo.exe\n");
        let r = parse_release_json(&release_json(Some(HEX64), &body)).unwrap();
        assert!(r.checksum_error.is_some());
        // Verdict before checksum: a dismissed release carrying
        // a disagreement is answered by the dismissal.
        let body = format!("SHA-256: {HEX64_B}");
        let r = parse_release_json(&release_json(Some(HEX64), &body)).unwrap();
        match check_verdict(&r, "0.4.0", "", "0.4.1") {
            CheckVerdict::NotOffered(m) => assert!(m.contains("was dismissed"), "{m}"),
            CheckVerdict::Offer => panic!("dismissed must not offer"),
        }
        match check_verdict(&r, "0.5.0", "", "") {
            CheckVerdict::NotOffered(m) => assert!(m.contains("up to date"), "{m}"),
            CheckVerdict::Offer => panic!("downgrade must not offer"),
        }
        // Missing everywhere: preflight refuses before download.
        let mut r = release("0.4.1");
        r.asset = Some(asset(None, 1_900_000));
        assert!(checksum_preflight(&r).unwrap_err().contains("no SHA-256"));
        r.asset = None;
        assert!(checksum_preflight(&r).unwrap_err().contains("no Airo.exe"));
        r.asset = Some(asset(Some(HEX64.into()), 0));
        assert!(checksum_preflight(&r).is_err(), "zero size");
        r.asset = Some(asset(Some(HEX64.into()), MAX_EXE_BYTES as u64));
        assert!(checksum_preflight(&r).is_ok(), "at the cap");
        r.asset = Some(asset(Some(HEX64.into()), MAX_EXE_BYTES as u64 + 1));
        assert!(
            checksum_preflight(&r).unwrap_err().contains("over 128 MB"),
            "oversize"
        );
        r.asset = Some(asset(Some(HEX64.into()), 1_900_000));
        assert!(checksum_preflight(&r).is_ok());
    }

    #[test]
    fn release_json_rejects_junk_and_bad_assets() {
        assert!(parse_release_json("not json").is_err());
        assert!(parse_release_json("{}").is_err(), "no tag");
        assert!(parse_release_json("{\"tag_name\":\"banana\"}").is_err());
        assert!(parse_release_json("{\"tag_name\":\"0.4.1\"} trailing").is_err());
        // Two Airo.exe assets: ambiguous, none picked.
        let two = "{\"tag_name\":\"0.4.1\",\"assets\":[\
             {\"name\":\"Airo.exe\",\"browser_download_url\":\"https://github.com/a/Airo.exe\",\"size\":1},\
             {\"name\":\"airo.EXE\",\"browser_download_url\":\"https://github.com/b/Airo.exe\",\"size\":1}]}";
        assert_eq!(parse_release_json(two).unwrap().asset, None);
        // An asset off the allowlist is dropped, not fetched.
        let evil = "{\"tag_name\":\"0.4.1\",\"assets\":[{\"name\":\"Airo.exe\",\
            \"browser_download_url\":\"https://evil.example/Airo.exe\",\"size\":1}]}";
        assert_eq!(parse_release_json(evil).unwrap().asset, None);
        // Escapes and unicode in notes survive the reader.
        let r = parse_release_json(
            "{\"tag_name\":\"v0.4.1\",\"body\":\"a\\nb \\u2014 c \\ud83d\\ude00\"}",
        )
        .unwrap();
        assert_eq!(r.version, "0.4.1");
        assert_eq!(r.notes, "a\nb \u{2014} c \u{1f600}");
    }

    #[test]
    fn release_list_picks_highest_offered() {
        let item = |tag: &str, pre: bool, draft: bool| {
            format!(
                "{{\"tag_name\":\"{tag}\",\"prerelease\":{pre},\"draft\":{draft},\"assets\":[]}}"
            )
        };
        let list = format!(
            "[{},{},{},{}]",
            item("0.5.0-beta.2", true, false),
            item("0.5.0-beta.10", true, false),
            item("0.6.0", false, true),
            item("0.4.0", false, false)
        );
        // A prerelease copy is offered the highest prerelease,
        // never the draft above it.
        let r = parse_release_list_json(&list, "0.5.0-beta.1", "", "").unwrap();
        assert_eq!(r.version, "0.5.0-beta.10");
        // A stable copy in the same list is offered nothing
        // newer than itself (the prereleases are not for it);
        // the highest seen still answers a manual check.
        let r = parse_release_list_json(&list, "0.4.0", "", "").unwrap();
        assert!(!update_offered(&r, "0.4.0"));
        assert!(parse_release_list_json("[]", "0.4.0", "", "").is_err());
        // A dismissed or rolled-back highest prerelease does
        // not hide the older installable one below it.
        let r = parse_release_list_json(&list, "0.5.0-beta.1", "", "0.5.0-beta.10").unwrap();
        assert_eq!(r.version, "0.5.0-beta.2");
        let r = parse_release_list_json(&list, "0.5.0-beta.1", "0.5.0-beta.10", "").unwrap();
        assert_eq!(r.version, "0.5.0-beta.2");
        // Highest blocked and the next dismissed: nothing is
        // offerable, the highest seen answers the manual check.
        let r = parse_release_list_json(&list, "0.5.0-beta.1", "0.5.0-beta.10", "0.5.0-beta.2")
            .unwrap();
        assert_eq!(r.version, "0.5.0-beta.10");
        // A stable copy judges the list by version, not publish
        // order: a hotfix published after a higher release does
        // not hide it, and prereleases are filtered out of both
        // the offer and the manual answer.
        let list = format!(
            "[{},{},{}]",
            item("0.4.1", false, false),
            item("0.5.0", false, false),
            item("0.6.0-beta.1", true, false)
        );
        let r = parse_release_list_json(&list, "0.4.0", "", "").unwrap();
        assert_eq!(r.version, "0.5.0");
        let list = format!(
            "[{},{}]",
            item("0.6.0-beta.1", true, false),
            item("0.4.0", false, false)
        );
        let r = parse_release_list_json(&list, "0.4.0", "", "").unwrap();
        assert_eq!(r.version, "0.4.0", "prerelease never answers a stable copy");
        // Manual check: the rolled-back highest release is
        // the offer shown, not skipped for the older one;
        // dismissed is still skipped.
        let list = format!(
            "[{},{},{}]",
            item("0.5.0", false, false),
            item("0.4.1", false, false),
            item("0.4.0", false, false)
        );
        let r = parse_release_list_json(&list, "0.4.0", "0.5.0", "").unwrap();
        assert_eq!(r.version, "0.4.1", "automatic skips the blocked release");
        let r = parse_release_list_json_kind(&list, "0.4.0", "0.5.0", "", true).unwrap();
        assert_eq!(r.version, "0.5.0", "manual shows the blocked release");
        let r = parse_release_list_json_kind(&list, "0.4.0", "0.5.0", "0.5.0", true).unwrap();
        assert_eq!(r.version, "0.4.1", "manual never resurrects dismissed");
    }

    #[test]
    fn exe_asset_past_64_assets_is_found() {
        let mut assets = String::new();
        for i in 0..70 {
            assets.push_str(&format!(
                "{{\"name\":\"extra-{i}.zip\",\"browser_download_url\":\"https://github.com/iK4w4/Airo/releases/download/0.4.1/extra-{i}.zip\",\"size\":10}},"
            ));
        }
        assets.push_str(&format!(
            "{{\"name\":\"Airo.exe\",\"browser_download_url\":\"https://github.com/iK4w4/Airo/releases/download/0.4.1/Airo.exe\",\"size\":1900000,\"digest\":\"sha256:{HEX64}\"}}"
        ));
        let json = format!("{{\"tag_name\":\"0.4.1\",\"assets\":[{assets}]}}");
        let r = parse_release_json(&json).unwrap();
        assert_eq!(r.asset.unwrap().sha256.as_deref(), Some(HEX64));
    }

    #[test]
    fn redirect_allowlist_exact() {
        for ok in [
            "https://api.github.com/repos/iK4w4/Airo/releases/latest",
            "https://github.com/iK4w4/Airo/releases/download/0.4.1/Airo.exe",
            "https://objects.githubusercontent.com/x?sig=1",
            "https://release-assets.githubusercontent.com/x",
            "https://github.com:443/x",
            "https://GITHUB.COM/x",
        ] {
            assert!(update_url_allowed(ok), "{ok}");
        }
        for bad in [
            "http://github.com/x",
            "https://evil.example/x",
            "https://github.com.evil.example/x",
            "https://sub.github.com/x",
            "https://github.com./x",
            "https://user@github.com/x",
            "https://github.com:8443/x",
            "https://github.com:443@evil.example/x",
            "https://github.com/x y",
            "https://github.com/x\r\nInjected: 1",
            "ftp://github.com/x",
            "",
        ] {
            assert!(!update_url_allowed(bad), "{bad:?}");
        }
        // Redirect hops resolve, then face the same list.
        let cur = "https://github.com/iK4w4/Airo/releases/download/0.4.1/Airo.exe";
        assert_eq!(
            redirect_target(cur, "https://release-assets.githubusercontent.com/a?sig=1").as_deref(),
            Some("https://release-assets.githubusercontent.com/a?sig=1")
        );
        assert_eq!(
            redirect_target(cur, "/other/path").as_deref(),
            Some("https://github.com/other/path")
        );
        assert_eq!(
            redirect_target(cur, "//objects.githubusercontent.com/a").as_deref(),
            Some("https://objects.githubusercontent.com/a")
        );
        for bad in [
            "https://evil.example/a",
            "http://github.com/a",
            "//evil.example/a",
            "javascript:alert(1)",
            "?query-only",
            "",
        ] {
            assert_eq!(redirect_target(cur, bad), None, "{bad:?}");
        }
    }

    #[test]
    fn notes_parse_to_styled_blocks() {
        let notes = "## What's different since 0.4.0\n\n### Added\n\
            - **Auto-update:** checks [the releases page](https://example.com) for you\n\
            - Plain bullet with `code` and *soft* words\n\
            wrapped continuation\n\n### Notes\nA closing paragraph.\n\
            SHA-256: 0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef\n";
        let blocks = parse_notes(notes);
        assert_eq!(blocks.len(), 6, "{blocks:?}");
        assert_eq!(
            blocks[0],
            NoteBlock::Heading("What's different since 0.4.0".into())
        );
        assert_eq!(blocks[1], NoteBlock::Section("Added".into()));
        let NoteBlock::Bullet(spans, 0) = &blocks[2] else {
            panic!("bullet expected: {:?}", blocks[2]);
        };
        assert_eq!(spans[0].text, "Auto-update:");
        assert!(spans[0].bold);
        assert!(spans.iter().any(|s| s.text.contains("the releases page")));
        assert!(!spans.iter().any(|s| s.text.contains("example.com")));
        let NoteBlock::Bullet(spans, 0) = &blocks[3] else {
            panic!("bullet expected: {:?}", blocks[3]);
        };
        assert!(spans.iter().any(|s| s.code && s.text == "code"));
        assert!(spans
            .iter()
            .any(|s| s.text.contains("wrapped continuation")));
        assert_eq!(blocks[4], NoteBlock::Section("Notes".into()));
        assert!(matches!(blocks[5], NoteBlock::Para(_)));
        // No raw markdown survives anywhere.
        let flat = format!("{blocks:?}");
        assert!(!flat.contains("**") && !flat.contains("]("), "{flat}");
    }

    #[test]
    fn banner_and_badge_visibility_exact() {
        // New version, checks on: banner and badge.
        assert!(update_banner_visible(Some("0.4.1"), "", "", true, false));
        assert!(update_badge_visible(Some("0.4.1"), ""));
        // Later this run: banner gone, badge stays.
        assert!(!update_banner_visible(
            Some("0.4.1"),
            "",
            "0.4.1",
            true,
            false
        ));
        // Dismissed (saved): banner gone, badge gone too.
        assert!(!update_banner_visible(
            Some("0.4.1"),
            "0.4.1",
            "",
            true,
            false
        ));
        assert!(!update_badge_visible(Some("0.4.1"), "0.4.1"));
        // Newer than dismissed: banner again.
        assert!(update_banner_visible(
            Some("0.4.2"),
            "0.4.1",
            "",
            true,
            false
        ));
        // Checks off: no banner from an auto check, manual answers.
        assert!(!update_banner_visible(Some("0.4.1"), "", "", false, false));
        assert!(update_banner_visible(Some("0.4.1"), "", "", false, true));
        // Nothing waiting: neither.
        assert!(!update_banner_visible(None, "", "", true, true));
        assert!(!update_badge_visible(None, ""));
    }

    fn pe_bytes(len: usize) -> Vec<u8> {
        let mut b = vec![0u8; len];
        b[0] = b'M';
        b[1] = b'Z';
        b[60..64].copy_from_slice(&128u32.to_le_bytes());
        b[128..132].copy_from_slice(b"PE\0\0");
        b[132..134].copy_from_slice(&[0x64, 0x86]);
        b[134..136].copy_from_slice(&4u16.to_le_bytes()); // sections
        b[148..150].copy_from_slice(&240u16.to_le_bytes()); // optional size
        b[152..154].copy_from_slice(&0x20bu16.to_le_bytes());
        b[168..172].copy_from_slice(&0x1000u32.to_le_bytes()); // entry
        b[220..222].copy_from_slice(&2u16.to_le_bytes()); // GUI subsystem
        b
    }

    #[test]
    fn verify_download_exact() {
        let bytes = pe_bytes(600_000);
        let good = asset(
            Some(super::super::sha256::sha256_hex(&bytes)),
            bytes.len() as u64,
        );
        assert!(verify_download(&bytes, &good).is_ok());
        // Missing checksum refuses even a perfect PE.
        assert!(verify_download(&bytes, &asset(None, bytes.len() as u64)).is_err());
        // Wrong checksum refuses.
        assert!(verify_download(&bytes, &asset(Some(HEX64.into()), bytes.len() as u64)).is_err());
        // Short download refuses.
        let short = asset(good.sha256.clone(), bytes.len() as u64 + 1);
        assert!(verify_download(&bytes, &short).is_err());
        // Not a PE refuses even with its own correct hash.
        let mut not_pe = pe_bytes(600_000);
        not_pe[128] = b'X';
        let a = asset(
            Some(super::super::sha256::sha256_hex(&not_pe)),
            not_pe.len() as u64,
        );
        assert!(verify_download(&not_pe, &a).is_err());
        assert!(!is_pe_exe(b"MZ"));
        assert!(!is_pe_exe(&[]));
    }

    #[test]
    fn journal_state_machine_exact() {
        let exe = r"C:\Apps\Airo.exe";
        let mut j = Journal::new(exe.into(), "0.4.0".into(), "0.4.1".into());
        // Attempts 1..3 count and run; the launch after the
        // third unproven start rolls back.
        for attempt in 1..=MAX_UPDATE_ATTEMPTS {
            assert_eq!(
                launch_action(Some(&j), exe, "0.4.1"),
                LaunchAction::CountAndRun
            );
            j.attempts = attempt;
        }
        assert_eq!(
            launch_action(Some(&j), exe, "0.4.1"),
            LaunchAction::Rollback
        );
        // Confirmed healthy: clear, never roll back.
        j.confirmed = true;
        assert_eq!(
            launch_action(Some(&j), exe, "0.4.1"),
            LaunchAction::ClearAndRun
        );
        // Not pending (confirmed/rolled back already): run.
        j.pending = false;
        assert_eq!(launch_action(Some(&j), exe, "0.4.1"), LaunchAction::Run);
        // Another exe's journal, and no journal: run.
        let other = Journal::new(
            r"D:\Elsewhere\Airo.exe".into(),
            "0.4.0".into(),
            "0.4.1".into(),
        );
        assert_eq!(launch_action(Some(&other), exe, "0.4.1"), LaunchAction::Run);
        assert_eq!(launch_action(None, exe, "0.4.1"), LaunchAction::Run);
        // Path binding is case/separator/verbatim-insensitive.
        assert!(j.applies_to(r"\\?\c:/apps/airo.exe"));
        assert!(!j.applies_to(r"C:\Apps\Other.exe"));
    }

    #[test]
    fn journal_text_round_trip_and_junk() {
        let mut j = Journal::new(
            r"C:\My Apps\Airo.exe".into(),
            "0.4.0".into(),
            "0.4.1".into(),
        );
        j.attempts = 2;
        j.blocked_version = "0.4.0-beta".into();
        j.swap = swap_phase::SWAPPING;
        j.staged_path = r"C:\My Apps\Airo-new.exe".into();
        j.staged_sha256 = HEX64.into();
        j.staged_size = 1_900_000;
        j.staged_at = 1_767_000_000;
        assert_eq!(Journal::parse(&j.serialize()), Some(j.clone()));
        j.blocked_version.clear();
        j.confirmed = true;
        j.pending = false;
        assert_eq!(Journal::parse(&j.serialize()), Some(j));
        // The older eight-line shape still parses, landed.
        let old = Journal::parse(
            "airo update journal\nexe 433a5c5c417070735c4169726f2e657865\nfrom 0.4.0\nto 0.4.1\nattempts 1\nconfirmed 0\npending 1\nblocked -\n",
        )
        .unwrap();
        assert_eq!(old.swap, swap_phase::LANDED);
        assert_eq!(old.attempts, 1);
        for junk in [
            "",
            "airo update journal\n",
            "something else\nexe 00\n",
            "airo update journal\nexe zz\nfrom 0.4.0\nto 0.4.1\nattempts 0\nconfirmed 0\npending 1\nblocked -\n",
            "airo update journal\nexe 433a5c61\nfrom x\nto 0.4.1\nattempts 0\nconfirmed 0\npending 1\nblocked -\n",
            "airo update journal\nexe 433a5c61\nfrom 0.4.0\nto 0.4.1\nattempts -1\nconfirmed 0\npending 1\nblocked -\n",
            "airo update journal\nexe 433a5c61\nfrom 0.4.0\nto 0.4.1\nattempts 0\nconfirmed 2\npending 1\nblocked -\n",
            "airo update journal\nexe 433a5c61\nfrom 0.4.0\nto 0.4.1\nattempts 0\nconfirmed 0\npending 1\nblocked -\nextra line\n",
        ] {
            assert_eq!(Journal::parse(junk), None, "{junk:?}");
        }
    }

    #[test]
    fn throttle_math_exact() {
        let h = 3600;
        assert!(auto_check_due(1_000_000, 0), "never checked");
        assert!(!auto_check_due(1_000_000, 1_000_000), "just checked");
        assert!(!auto_check_due(1_000_000 + 6 * h - 1, 1_000_000), "5:59:59");
        assert!(auto_check_due(1_000_000 + 6 * h, 1_000_000), "exactly 6h");
        assert!(auto_check_due(1_000_000 + 24 * h, 1_000_000), "a day");
        // Clock skew: a stamp far in the future is due, a stamp
        // slightly ahead (clock stepped back) is not yet.
        assert!(auto_check_due(1_000_000, 1_000_000 + 2 * 86_400));
        assert!(
            auto_check_due(1_000_000, 1_000_000 + 6 * h + 1),
            "over an interval ahead"
        );
        assert!(!auto_check_due(1_000_000, 1_000_000 + 60));
        // Pre-epoch clock: never auto-check, no minute loop.
        assert!(!auto_check_due(0, 0));
        assert!(!auto_check_due(0, 1_000_000));
    }

    #[test]
    fn progress_math_exact() {
        assert_eq!(progress_percent(0, 1_900_000), 0);
        assert_eq!(progress_percent(950_000, 1_900_000), 50);
        assert_eq!(progress_percent(1_900_000, 1_900_000), 100);
        assert_eq!(progress_percent(2_000_000, 1_900_000), 100, "clamped");
        assert_eq!(progress_percent(10, 0), 0, "no total");
        assert_eq!(progress_percent(1, 3), 33);
        assert_eq!(progress_label(0, 1_900_000), "0.0 of 1.9 MB (0%)");
        assert_eq!(progress_label(1_200_000, 1_900_000), "1.2 of 1.9 MB (63%)");
        assert_eq!(progress_label(1_900_000, 1_900_000), "1.9 of 1.9 MB (100%)");
    }

    #[test]
    fn canonical_identity_and_prerelease_suffix_exact() {
        assert_eq!(
            canonical_version("v0.4.1.0+build").as_deref(),
            Some("0.4.1")
        );
        assert_eq!(canonical_version("0.4").as_deref(), Some("0.4.0"));
        assert_eq!(
            canonical_version("0.5.0-beta.01").as_deref(),
            Some("0.5.0-beta.1")
        );
        assert_eq!(canonical_version("banana"), None);
        assert!(versions_equal("0.4.1.0", "v0.4.1+9"));
        assert!(!versions_equal("0.4.1", "0.4.1-beta"));
        assert!(!versions_equal("", ""));
        // Suffix alone makes a prerelease, flag or no flag.
        let suffixed = release("0.5.0-beta");
        assert!(!suffixed.prerelease);
        assert!(release_is_prerelease(&suffixed));
        assert!(!update_offered(&suffixed, "0.4.0"), "suffix to stable");
        assert!(update_offered(&suffixed, "0.5.0-alpha"), "suffix to pre");
        // Dismissed/blocked/later identity is canonical.
        assert!(offer_dismissed(&release("0.4.1.0"), "0.4.1"));
        assert!(offer_blocked(&release("0.4.1+build"), "0.4.1.0"));
        assert!(!update_banner_visible(
            Some("0.4.1.0"),
            "0.4.1",
            "",
            true,
            true
        ));
        assert!(!update_badge_visible(Some("0.4.1.0"), "0.4.1"));
        assert!(install_guard(&release("0.4.1"), "0.4.0", "", "0.4.1.0").is_err());
    }

    #[test]
    fn check_verdict_ordering_and_messages_exact() {
        let msg = |r: &Release, cur: &str, blocked: &str, dismissed: &str| match check_verdict(
            r, cur, blocked, dismissed,
        ) {
            CheckVerdict::Offer => "offer".to_string(),
            CheckVerdict::NotOffered(m) => m,
        };
        assert_eq!(msg(&release("0.4.1"), "0.4.0", "", ""), "offer");
        // Downgrade and same beat dismissed/blocked wording.
        assert!(msg(&release("0.4.1"), "0.5.0", "0.4.1", "0.4.1").contains("up to date"));
        assert!(msg(&release("0.4.0"), "0.4.0", "", "0.4.0").contains("latest release"));
        // Prerelease-to-stable beats dismissed; blocked beats dismissed.
        assert!(msg(&release("0.5.0-beta"), "0.4.0", "", "0.5.0-beta").contains("prerelease"));
        assert!(msg(&release("0.4.1"), "0.4.0", "0.4.1", "0.4.1").contains("rolled back"));
        let dismissed = msg(&release("0.4.1"), "0.4.0", "", "0.4.1");
        assert!(dismissed.contains("was dismissed"), "{dismissed}");
        let mut draft = release("0.4.1");
        draft.draft = true;
        assert!(msg(&draft, "0.4.0", "", "").contains("draft"));
        // Manual override: a rolled-back version is offered
        // again on a manual check and installs on the click,
        // so burned attempts never lock it out forever. The
        // automatic verdict and guard keep the block, and
        // dismissal/draft/downgrade are never overridden.
        let manual =
            |r: &Release, cur: &str, blocked: &str, dismissed: &str| match check_verdict_kind(
                r, cur, blocked, dismissed, true,
            ) {
                CheckVerdict::Offer => "offer".to_string(),
                CheckVerdict::NotOffered(m) => m,
            };
        assert_eq!(manual(&release("0.4.1"), "0.4.0", "0.4.1", ""), "offer");
        assert!(msg(&release("0.4.1"), "0.4.0", "0.4.1", "").contains("rolled back"));
        assert!(manual(&release("0.4.1"), "0.4.0", "0.4.1", "0.4.1").contains("dismissed"));
        assert!(manual(&draft, "0.4.0", "0.4.1", "").contains("draft"));
        assert!(manual(&release("0.4.1"), "0.5.0", "0.4.1", "").contains("up to date"));
        assert!(install_guard_kind(&release("0.4.1"), "0.4.0", "0.4.1", "", true).is_ok());
        assert!(install_guard(&release("0.4.1"), "0.4.0", "0.4.1", "").is_err());
        assert!(install_guard_kind(&release("0.4.1"), "0.4.0", "", "0.4.1", true).is_err());
    }

    #[test]
    fn release_json_hardening_exact() {
        // Non-boolean flags refuse.
        assert!(parse_release_json("{\"tag_name\":\"0.4.1\",\"draft\":\"no\"}").is_err());
        assert!(parse_release_json("{\"tag_name\":\"0.4.1\",\"prerelease\":1}").is_err());
        // Overlong tag refuses.
        let long_tag = format!("0.4.1-{}", "a".repeat(80));
        assert!(
            parse_release_json(&format!("{{\"tag_name\":\"{long_tag}\"}}")).is_err(),
            "tag cap"
        );
        // Duplicate Airo.exe counted before URL filtering: one
        // good, one off-allowlist is still ambiguous.
        let dup = "{\"tag_name\":\"0.4.1\",\"assets\":[\
             {\"name\":\"Airo.exe\",\"browser_download_url\":\"https://github.com/a/Airo.exe\",\"size\":1900000},\
             {\"name\":\"Airo.exe\",\"browser_download_url\":\"https://evil.example/Airo.exe\",\"size\":1900000}]}";
        assert_eq!(parse_release_json(dup).unwrap().asset, None);
        // Two generic notes checksums with the digest matching
        // one of them parse clean (covered in full above).
        let body = format!("SHA-256: {HEX64}\nSHA-256: {HEX64_B}\n");
        let r = parse_release_json(&release_json(Some(HEX64), &body)).unwrap();
        assert_eq!(r.checksum_error, None);
        // Checksum past the display truncation still counts.
        let filler = "x".repeat(MAX_NOTES_CHARS + 100);
        let body = format!("{filler}\nSHA-256: {HEX64}\n");
        let r = parse_release_json(&release_json(None, &body)).unwrap();
        assert_eq!(r.asset.unwrap().sha256.as_deref(), Some(HEX64));
        assert!(r.notes.chars().count() <= MAX_NOTES_CHARS);
        // Size floor is a preflight refusal, before download.
        let mut r = release("0.4.1");
        r.asset = Some(asset(Some(HEX64.into()), MIN_EXE_BYTES as u64 - 1));
        assert!(checksum_preflight(&r).is_err(), "below floor");
        r.asset = Some(asset(Some(HEX64.into()), MIN_EXE_BYTES as u64));
        assert!(checksum_preflight(&r).is_ok(), "at floor");
        // Retry-After: seconds only, capped, junk never echoed.
        assert_eq!(sanitize_retry_after(Some("120")), Some(120));
        assert_eq!(sanitize_retry_after(Some("99999999")), Some(86_400));
        assert_eq!(
            sanitize_retry_after(Some("Wed, 21 Oct 2015 07:28:00 GMT")),
            None
        );
        assert_eq!(sanitize_retry_after(Some("-5")), None);
        assert_eq!(sanitize_retry_after(None), None);
    }

    #[test]
    fn notes_markdown_widened_exact() {
        let notes = "#### Deep heading\n\
            ###### Deeper\n\
            1. First **one**\n\
            2) Second __two__ and ~~gone~~\n  - Nested bullet\n\
            - [x] Done task\n\
            > quoted line\n\
            > - quoted bullet\n\
            ```rust\n\
            let x = 1;\n\
            ```\n\
            | Name | Value |\n\
            |---|---|\n\
            | Speed | **fast** |\n\n\
            <p>HTML <b>bold</b> &amp; more<br>next</p>\n\
            ## \n\
            - \n";
        let blocks = parse_notes(notes);
        assert_eq!(blocks[0], NoteBlock::Section("Deep heading".into()));
        assert_eq!(blocks[1], NoteBlock::Section("Deeper".into()));
        let flat = format!("{blocks:?}");
        for raw in [
            "####", "######", "__", "~~", "```", "|---", "<p>", "<b>", "&amp;", "[x]",
        ] {
            assert!(!flat.contains(raw), "raw {raw} in {flat}");
        }
        assert!(flat.contains("First") && flat.contains("one"));
        assert!(flat.contains("two") && flat.contains("gone"));
        // Nested bullet carries its level.
        assert!(
            blocks.iter().any(|b| matches!(b, NoteBlock::Bullet(_, 1))),
            "{blocks:?}"
        );
        assert!(flat.contains("Done task"));
        assert!(flat.contains("quoted line") && flat.contains("quoted bullet"));
        // Code fence content is a code span.
        assert!(blocks.iter().any(|b| matches!(b, NoteBlock::Para(spans)
            if spans.iter().any(|s| s.code && s.text.contains("let x")))));
        // Table flattened with the middle dot, header included.
        assert!(flat.contains("Name") && flat.contains("Value"));
        assert!(flat.contains("Speed") && flat.contains("fast"));
        assert!(flat.contains("HTML") && flat.contains("bold") && flat.contains("&"));
        // Empty heading/bullet dropped: markup-only notes are empty.
        assert!(parse_notes("## \n- \n####\n").is_empty());
        assert!(parse_notes("").is_empty());
    }

    #[test]
    fn recovery_decision_exact() {
        let mut j = Journal::new(r"C:\Apps\Airo.exe".into(), "0.4.0".into(), "0.4.1".into());
        j.swap = swap_phase::SWAPPING;
        // Exe missing, staged verified: install it.
        assert_eq!(
            recovery_action(Some(&j), false, false, true, true, false),
            RecoveryAction::InstallStaged
        );
        // Exe missing, staged bad, old ours: restore old.
        assert_eq!(
            recovery_action(Some(&j), false, false, false, true, false),
            RecoveryAction::RestoreOld
        );
        // Exe missing, nothing verified: stranded, touch nothing.
        assert_eq!(
            recovery_action(Some(&j), false, false, false, false, false),
            RecoveryAction::Stranded
        );
        // Exe present matching staged hash: landed.
        assert_eq!(
            recovery_action(Some(&j), true, true, false, true, false),
            RecoveryAction::MarkLanded
        );
        // Exe present, not the staged one: leave it alone.
        assert_eq!(
            recovery_action(Some(&j), true, false, true, true, false),
            RecoveryAction::None
        );
        // Not swapping / not pending / no journal: nothing.
        j.swap = swap_phase::LANDED;
        assert_eq!(
            recovery_action(Some(&j), false, false, true, true, false),
            RecoveryAction::None
        );
        assert_eq!(
            recovery_action(None, false, false, true, true, false),
            RecoveryAction::None
        );
    }

    #[test]
    fn recovery_rollback_crash_window_exact() {
        // Landed, pending, exe gone, failed copy aside, old
        // marked ours: finish the interrupted rollback and
        // block the failed version.
        let mut j = Journal::new(r"C:\Apps\Airo.exe".into(), "0.4.0".into(), "0.4.1".into());
        j.swap = swap_phase::LANDED;
        j.attempts = MAX_UPDATE_ATTEMPTS;
        assert_eq!(
            recovery_action(Some(&j), false, false, false, true, true),
            RecoveryAction::RestoreOldBlocked
        );
        // No failed copy: the exe was deleted or renamed by
        // hand, not rolled back. Leave the folder alone.
        assert_eq!(
            recovery_action(Some(&j), false, false, false, true, false),
            RecoveryAction::None
        );
        // Exe present: the launch gate owns rollback.
        assert_eq!(
            recovery_action(Some(&j), true, false, false, true, true),
            RecoveryAction::None
        );
        // Old copy unproven: never swap a stranger in.
        assert_eq!(
            recovery_action(Some(&j), false, false, false, false, true),
            RecoveryAction::None
        );
        // Not pending: nothing to finish.
        j.pending = false;
        assert_eq!(
            recovery_action(Some(&j), false, false, false, true, true),
            RecoveryAction::None
        );
        // Prepared never moved the exe; missing is not ours.
        j.pending = true;
        j.swap = swap_phase::PREPARED;
        assert_eq!(
            recovery_action(Some(&j), false, false, false, true, true),
            RecoveryAction::None
        );
        // Rollback gap, swapping dress: journal swapping, the
        // failed version already blocked, exe missing, `.old`
        // present and ours. Any launch (Airo-new.exe
        // included) restores `.old` and keeps the block —
        // even with a verified staged copy still beside it,
        // the failed version is never reinstalled.
        j.swap = swap_phase::SWAPPING;
        j.blocked_version = "0.4.1".into();
        assert_eq!(
            recovery_action(Some(&j), false, false, false, true, true),
            RecoveryAction::RestoreOldBlocked
        );
        // A verified staged copy beside that journal is a
        // manual retry's install journal (begin_rollback
        // clears the staged proof, so a rollback journal can
        // never verify one): the retry the user asked for
        // lands, even with `.old` unproven.
        assert_eq!(
            recovery_action(Some(&j), false, false, true, true, false),
            RecoveryAction::InstallStaged,
            "manual retry of a blocked version installs"
        );
        assert_eq!(
            recovery_action(Some(&j), false, false, true, false, true),
            RecoveryAction::InstallStaged
        );
        // No verified staged copy and `.old` unproven in
        // that state: stranded, touch nothing.
        assert_eq!(
            recovery_action(Some(&j), false, false, false, false, true),
            RecoveryAction::Stranded
        );
        // A block naming an older release is an ordinary
        // install journal carrying it: the swap still lands.
        j.blocked_version = "0.4.0".into();
        assert_eq!(
            recovery_action(Some(&j), false, false, true, true, false),
            RecoveryAction::InstallStaged
        );
        assert_eq!(
            recovery_action(Some(&j), false, false, false, true, false),
            RecoveryAction::RestoreOld
        );
    }

    #[test]
    fn salvage_blocked_exact() {
        // A torn journal still gives up its blocked line.
        assert_eq!(
            salvage_blocked_version("airo update journal\nexe zz\nblocked 0.4.1\nswap 9\n")
                .as_deref(),
            Some("0.4.1")
        );
        assert_eq!(salvage_blocked_version("blocked -\n"), None);
        assert_eq!(salvage_blocked_version("blocked banana\n"), None);
        assert_eq!(salvage_blocked_version("blocked 0.4.1 extra\n"), None);
        assert_eq!(salvage_blocked_version("nothing here\n"), None);
        // Attempt marker: version only with blocked 1.
        assert_eq!(
            salvage_attempt_blocked("airo update attempts\nversion 0.4.1\nattempts 0\nblocked 1\n")
                .as_deref(),
            Some("0.4.1")
        );
        assert_eq!(
            salvage_attempt_blocked("version 0.4.1\nattempts 2\nblocked 0\n"),
            None
        );
        assert_eq!(salvage_attempt_blocked("blocked 1\n"), None);
    }

    #[test]
    fn update_lock_stale_exact() {
        let now = 1_000_000;
        // Plain age.
        assert!(!update_lock_stale(now, Some(now), "1-999999-0"));
        assert!(!update_lock_stale(
            now,
            Some(now - UPDATE_LOCK_STALE_SECS),
            "1-1-0"
        ));
        assert!(update_lock_stale(
            now,
            Some(now - UPDATE_LOCK_STALE_SECS - 1),
            "junk"
        ));
        assert!(!update_lock_stale(now, None, "1-1-0"));
        // Empty lock (kill between create and token write):
        // stale after the short window, never at once, and a
        // future stamp still protects it.
        assert!(!update_lock_stale(now, Some(now), ""));
        assert!(!update_lock_stale(
            now,
            Some(now - UPDATE_LOCK_EMPTY_STALE_SECS),
            ""
        ));
        assert!(update_lock_stale(
            now,
            Some(now - UPDATE_LOCK_EMPTY_STALE_SECS - 1),
            ""
        ));
        assert!(!update_lock_stale(now, Some(now + 86_400), ""));
        // Future mtime, plainly: stale only when the token's
        // own time is plainly past.
        assert!(update_lock_stale(
            now,
            Some(now + 86_400),
            &format!("123-{}-0", now - 86_400)
        ));
        assert!(!update_lock_stale(
            now,
            Some(now + 86_400),
            &format!("123-{now}-0")
        ));
        assert!(!update_lock_stale(
            now,
            Some(now + 86_400),
            &format!("123-{}-0", now + 86_400)
        ));
        assert!(!update_lock_stale(now, Some(now + 86_400), "junk"));
        // Slightly future (clock stepped back under a live
        // holder): never stale.
        assert!(!update_lock_stale(
            now,
            Some(now + 60),
            &format!("123-{}-0", now - 86_400)
        ));
        // Holder pid/time out of the token, for the dead-
        // holder break: plausible values only.
        assert_eq!(lock_token_pid("1234-999999-0"), Some(1234));
        assert_eq!(lock_token_time("1234-999999-0"), Some(999_999));
        assert_eq!(lock_token_pid("0-999999-0"), None);
        assert_eq!(lock_token_pid("junk"), None);
        assert_eq!(lock_token_pid(""), None);
        assert_eq!(lock_token_time("1234-0-0"), None);
        assert_eq!(lock_token_time("1234"), None);
        // The staged copy's name, any case; nothing else.
        assert!(is_new_exe_name("Airo-new.exe"));
        assert!(is_new_exe_name("airo-NEW.EXE"));
        assert!(!is_new_exe_name("Airo.exe"));
        assert!(!is_new_exe_name("Airo-new.exe.old"));
    }

    #[test]
    fn dialog_geometry_exact_at_every_scale() {
        // Body sizes from the real frame: header 56, toolbar
        // 52, status 30 logical, scaled. Subtitle and error
        // inputs are real two-line heights (2 x 16 logical),
        // the Available subtitle's actual wrap.
        for s in [1.0f32, 1.25, 1.5, 1.75, 2.0] {
            for (win_w, win_h) in [(1024, 600), (1280, 720), (1040, 680), (760, 500)] {
                let body = Rect::new(
                    0,
                    dialog_sc(108, s),
                    win_w,
                    (win_h - dialog_sc(138, s)).max(0),
                );
                for has_notes in [true, false] {
                    for error_lines in [0, 2] {
                        let lay = update_dialog_layout(
                            body,
                            s,
                            has_notes,
                            dialog_sc(32, s),
                            dialog_sc(16 * error_lines, s),
                        );
                        // Panel inside the body, centered to the
                        // pixel, sections ordered, buttons in.
                        assert!(
                            lay.panel.x >= body.x && lay.panel.right() <= body.right(),
                            "s{s} {win_w}x{win_h} notes{has_notes}: {lay:?}"
                        );
                        assert!(
                            lay.panel.y >= body.y && lay.panel.bottom() <= body.bottom(),
                            "s{s} {win_w}x{win_h}: {lay:?}"
                        );
                        assert!(
                            (lay.panel.x - body.x - (body.right() - lay.panel.right())).abs() <= 1,
                            "centered x {lay:?}"
                        );
                        assert!(
                            (lay.panel.y - body.y - (body.bottom() - lay.panel.bottom())).abs()
                                <= 1,
                            "centered y {lay:?}"
                        );
                        // Pad symmetry: title and notes share
                        // the inner width, pad_x from each edge.
                        assert_eq!(lay.title.x - lay.panel.x, lay.pad_x, "{lay:?}");
                        assert_eq!(lay.panel.right() - lay.title.right(), lay.pad_x, "{lay:?}");
                        assert_eq!(lay.title.w, update_dialog_inner_w(body, s, lay.step));
                        assert!(lay.title.bottom() <= lay.subtitle.y, "{lay:?}");
                        assert!(lay.subtitle.bottom() <= lay.button_y, "{lay:?}");
                        if error_lines > 0 {
                            // The error is visible first: at
                            // least one full line, always.
                            assert!(
                                lay.error.h >= dialog_sc(16, s),
                                "error visible s{s} {win_w}x{win_h}: {lay:?}"
                            );
                            assert!(lay.error.y >= lay.subtitle.bottom(), "{lay:?}");
                            assert!(lay.error.bottom() <= lay.button_y, "{lay:?}");
                        }
                        if has_notes {
                            assert!(lay.notes.h > 0, "notes never blank {lay:?}");
                            assert!(lay.progress.bottom() <= lay.notes.y, "{lay:?}");
                            assert!(lay.notes.bottom() <= lay.button_y, "{lay:?}");
                            assert!(lay.notes.w > 0, "{lay:?}");
                            if win_h >= 600 {
                                // Two full notes lines fit the
                                // viewport (inset included), and
                                // the progress row fits its label.
                                assert!(
                                    lay.notes.h >= dialog_sc(DIALOG_NOTES_MIN_H, s) - 1,
                                    "two notes lines s{s} {win_w}x{win_h}: {lay:?}"
                                );
                                assert!(
                                    lay.progress.h >= dialog_sc(16, s),
                                    "progress label fits {lay:?}"
                                );
                            }
                        } else {
                            assert_eq!(lay.notes.h, 0);
                            assert_eq!(lay.progress.h, 0);
                            assert!(lay.subtitle.h >= dialog_sc(16, s), "{lay:?}");
                        }
                        assert!(lay.button_h > 0, "{lay:?}");
                        assert!(lay.button_y + lay.button_h <= lay.panel.bottom(), "{lay:?}");
                        assert!(lay.button_y >= lay.panel.y, "{lay:?}");
                    }
                }
            }
        }
        // The audit case, exact: 200% in 1024x600, two-line
        // subtitle and two-line error. The subtitle yields to
        // nothing; error one line, progress one line, notes
        // 100px (two 38px lines plus inset).
        let s = 2.0;
        let body = Rect::new(0, dialog_sc(108, s), 1024, 600 - dialog_sc(138, s));
        let lay = update_dialog_layout(body, s, true, dialog_sc(32, s), dialog_sc(32, s));
        assert_eq!(lay.step, 3);
        assert_eq!((lay.panel.w, lay.panel.h), (944, 284));
        assert_eq!(lay.subtitle.h, 0);
        assert_eq!(lay.error.h, 32);
        assert_eq!(lay.progress.h, 32);
        assert_eq!(lay.notes.h, 100);
        assert_eq!(lay.notes.bottom(), lay.button_y);
        // Same window, no error: subtitle one line, notes 104.
        let lay = update_dialog_layout(body, s, true, dialog_sc(32, s), 0);
        assert_eq!(lay.subtitle.h, 32);
        assert_eq!(lay.error.h, 0);
        assert_eq!(lay.progress.h, 32);
        assert_eq!(lay.notes.h, 104);
        // 200% in 1280x720: subtitle and error both full.
        let body = Rect::new(0, dialog_sc(108, s), 1280, 720 - dialog_sc(138, s));
        let lay = update_dialog_layout(body, s, true, dialog_sc(32, s), dialog_sc(32, s));
        assert_eq!((lay.panel.w, lay.panel.h), (1120, 404));
        assert_eq!(lay.subtitle.h, 64);
        assert_eq!(lay.error.h, 64);
        assert_eq!(lay.notes.h, 100);
        // Full size is uncompressed with the desired panel.
        let body = Rect::new(0, 108, 1600, 900);
        let lay = update_dialog_layout(body, 1.0, true, 18, 0);
        assert_eq!(lay.step, 0);
        assert_eq!((lay.panel.w, lay.panel.h), (560, 520));
        assert_eq!(lay.pad_x, 22);
        assert_eq!(lay.notes.h, 342);
        // Notes-less shrinks to content, far below 520.
        let lay = update_dialog_layout(body, 1.0, false, 18, 0);
        assert_eq!(lay.step, 0);
        assert_eq!(lay.panel.h, 126);
        assert_eq!(lay.button_y + lay.button_h, lay.panel.bottom() - 20);
    }

    #[test]
    fn dialog_helpers_exact() {
        // Inner width per step at full size and clamped.
        let body = Rect::new(0, 108, 1600, 900);
        assert_eq!(update_dialog_inner_w(body, 1.0, 0), 516);
        assert_eq!(update_dialog_inner_w(body, 1.0, 3), 540);
        let body = Rect::new(0, 216, 1024, 324);
        assert_eq!(update_dialog_inner_w(body, 2.0, 3), 904);
        // Thumb: proportional, floored, capped below the track
        // while scrollable, full only when not scrollable.
        assert_eq!(notes_thumb_h(200, 100, 400, 1.0), 50);
        assert_eq!(notes_thumb_h(200, 190, 200, 1.0), 188);
        assert_eq!(notes_thumb_h(32, 28, 400, 2.0), 16);
        assert_eq!(notes_thumb_h(200, 200, 200, 1.0), 200);
        assert_eq!(notes_thumb_h(0, 100, 400, 1.0), 0);
        // Buttons: natural, shrunk, equal share with the
        // remainder handed out so the row fills the inner
        // width exactly; gaps yield before a zero width.
        assert_eq!(
            update_button_widths(&[80, 80, 90], &[64, 64, 74], 300, 8),
            (vec![80, 80, 90], 8)
        );
        assert_eq!(
            update_button_widths(&[80, 80, 90], &[64, 64, 74], 220, 8),
            (vec![64, 64, 74], 8)
        );
        let (widths, gap) = update_button_widths(&[80, 80, 90], &[64, 64, 74], 200, 8);
        assert_eq!(widths, vec![62, 61, 61]);
        assert_eq!(widths.iter().sum::<i32>() + gap * 2, 200);
        let (widths, gap) = update_button_widths(&[80, 80, 90], &[64, 64, 74], 10, 8);
        assert_eq!(widths, vec![4, 3, 3]);
        assert_eq!(gap, 0);
        assert_eq!(update_button_widths(&[], &[], 200, 8), (vec![], 0));
    }

    #[test]
    fn healthy_proof_exact() {
        // Liveness only: two seconds, sampler advancing.
        // Painted frames and visibility are not inputs at
        // all — hidden, minimized, or never-painted copies
        // confirm on the sampler alone.
        assert!(healthy_proof_met(10, 12, 2_000));
        assert!(!healthy_proof_met(10, 12, 1_999), "too soon");
        assert!(!healthy_proof_met(10, 10, 5_000), "sampler stuck");
        assert!(!healthy_proof_met(10, 9, 5_000), "sampler went backwards");
        assert!(healthy_proof_met(10, 11, 60_000));
        // Window side: live window proves; a dead window
        // with a stale nonzero handle never does, however
        // the sampler advances.
        assert!(healthy_window_ok(true, true, false, false));
        assert!(!healthy_window_ok(true, false, true, false), "window died");
        assert!(
            !healthy_window_ok(true, false, false, false),
            "handle reused/gone"
        );
        assert!(
            !healthy_window_ok(false, false, false, false),
            "no window yet"
        );
        // A clean quit / install close after the baseline
        // still confirms on the shutdown path.
        assert!(healthy_window_ok(true, false, true, true));
        // Heartbeat: only proven loss stops it.
        assert!(lock_heartbeat_continues(LockTouch::Refreshed));
        assert!(lock_heartbeat_continues(LockTouch::Transient));
        assert!(!lock_heartbeat_continues(LockTouch::Lost));
    }

    #[test]
    fn stale_break_only_the_judged_lock() {
        let now = 1_000_000;
        // Same token, plainly old: break it.
        assert!(stale_break_allowed(
            "123-999000-0",
            Some("123-999000-0"),
            now,
            Some(now - UPDATE_LOCK_STALE_SECS - 1),
            false
        ));
        // Same token, holder dead: break at once.
        assert!(stale_break_allowed(
            "123-999000-0",
            Some("123-999000-0"),
            now,
            Some(now),
            true
        ));
        // Holder heartbeated after the snapshot: fresh
        // mtime, alive holder — never break.
        assert!(!stale_break_allowed(
            "123-999000-0",
            Some("123-999000-0"),
            now,
            Some(now - 5),
            false
        ));
        // A fresh lock recreated at the path: different
        // token, never break, however old it looks.
        assert!(!stale_break_allowed(
            "123-999000-0",
            Some("456-999999-0"),
            now,
            Some(now - UPDATE_LOCK_STALE_SECS - 1),
            true
        ));
        // Unreadable token: not proven ours to break.
        assert!(!stale_break_allowed(
            "123-999000-0",
            None,
            now,
            Some(now - UPDATE_LOCK_STALE_SECS - 1),
            true
        ));
    }

    #[test]
    fn markers_and_offer_round_trip_exact() {
        let marker = AttemptMarker {
            version: "0.5.0".into(),
            attempts: 3,
            blocked: true,
        };
        assert_eq!(
            parse_attempt_marker(&serialize_attempt_marker(&marker)),
            Some(marker.clone())
        );
        assert_eq!(parse_attempt_marker("junk"), None);
        assert_eq!(
            parse_attempt_marker("airo update attempts\nversion 0.5.0\nattempts 100\nblocked 0\n"),
            None,
            "count cap"
        );
        // Effective count: the higher record for the same
        // version wins; another version's marker is ignored.
        assert_eq!(effective_attempts(1, "0.5.0", Some(&marker)), 3);
        assert_eq!(effective_attempts(5, "0.5.0", Some(&marker)), 5);
        assert_eq!(effective_attempts(1, "0.6.0", Some(&marker)), 1);
        assert_eq!(effective_attempts(1, "0.5.0", None), 1);

        let new_marker = NewExeMarker {
            version: "0.5.0".into(),
            sha256: HEX64.into(),
            size: 1_900_000,
        };
        assert_eq!(
            parse_new_exe_marker(&serialize_new_exe_marker(&new_marker)),
            Some(new_marker)
        );
        assert_eq!(parse_new_exe_marker("airo update new\n"), None);

        let mut r = release("0.5.0");
        r.notes = "## What's new\n- **Faster**\n".into();
        r.asset = Some(asset(Some(HEX64.into()), 1_900_000));
        let offer = WaitingOffer {
            release: r,
            checked_at: 1_000_000,
            manual: true,
        };
        assert_eq!(
            parse_waiting_offer(&serialize_waiting_offer(&offer)),
            Some(offer.clone())
        );
        // Fresh inside the throttle, stale once a check is due.
        assert!(offer_fresh(1_000_000, 1_000_000));
        assert!(offer_fresh(1_000_000, 1_000_000 + 6 * 3600 - 1));
        assert!(!offer_fresh(1_000_000, 1_000_000 + 6 * 3600));
        assert!(!offer_fresh(0, 1_000_000));
        assert!(!offer_fresh(1_000_000, 0));
        // A tampered asset URL or name kills the whole offer.
        let mut bad = offer.clone();
        bad.release.asset.as_mut().unwrap().url = "https://evil.example/Airo.exe".into();
        assert_eq!(parse_waiting_offer(&serialize_waiting_offer(&bad)), None);
        let mut bad = offer.clone();
        bad.release.asset.as_mut().unwrap().name = "Other.exe".into();
        assert_eq!(parse_waiting_offer(&serialize_waiting_offer(&bad)), None);
        // Implausible sizes survive the saved-offer parse,
        // exactly as they survive a fresh parse: preflight
        // refuses them at Install time, the banner is not lost.
        for size in [0, 1, MIN_EXE_BYTES as u64 - 1, MAX_EXE_BYTES as u64 + 1] {
            let mut sized = offer.clone();
            sized.release.asset.as_mut().unwrap().size = size;
            let parsed = parse_waiting_offer(&serialize_waiting_offer(&sized))
                .unwrap_or_else(|| panic!("size {size} offer dropped"));
            assert_eq!(parsed.release.asset.as_ref().unwrap().size, size);
            assert!(checksum_preflight(&parsed.release).is_err(), "size {size}");
        }
    }

    // Deterministic mutation fuzz (Wave2 Lane F): the parsers
    // read files/network text an elevated process must never
    // crash on. A fixed-seed xorshift mutates a valid seed —
    // replace, insert, delete, truncate, duplicate a line —
    // and every result must parse without panicking and
    // reach a serialize fixed point. No new dependency, and
    // a failure reproduces from the seed alone.
    fn mutate(seed: &str, rng: &mut u64) -> String {
        fn next(rng: &mut u64) -> u64 {
            *rng ^= *rng << 13;
            *rng ^= *rng >> 7;
            *rng ^= *rng << 17;
            *rng
        }
        const ALPHABET: &[char] = &[
            'a', 'Z', '0', '9', ' ', '\t', '\n', ':', '-', '_', '.', '/', '\\', '"', '{', '}', '[',
            ']', ',', '=', '+', '\u{20ac}', '\u{0}', '\u{7f}',
        ];
        let mut chars: Vec<char> = seed.chars().collect();
        for _ in 0..1 + next(rng) % 6 {
            if chars.is_empty() {
                break;
            }
            let at = (next(rng) as usize) % chars.len();
            match next(rng) % 5 {
                0 => chars[at] = ALPHABET[(next(rng) as usize) % ALPHABET.len()],
                1 => chars.insert(at, ALPHABET[(next(rng) as usize) % ALPHABET.len()]),
                2 => {
                    chars.remove(at);
                }
                3 => chars.truncate(at),
                _ => {
                    // Duplicate the line holding `at`.
                    let start = chars[..at]
                        .iter()
                        .rposition(|c| *c == '\n')
                        .map_or(0, |i| i + 1);
                    let end = chars[at..]
                        .iter()
                        .position(|c| *c == '\n')
                        .map_or(chars.len(), |i| at + i + 1);
                    let line: Vec<char> = chars[start..end].to_vec();
                    for (k, c) in line.into_iter().enumerate() {
                        chars.insert(end + k, c);
                    }
                }
            }
        }
        chars.into_iter().collect()
    }

    #[test]
    fn mutated_release_json_and_journal_never_panic() {
        let digest = "a".repeat(64);
        let seed = format!(
            "[{{\"tag_name\":\"v0.6.0\",\"draft\":false,\"prerelease\":false,\
              \"html_url\":\"https://github.com/iK4w4/Airo/releases/tag/v0.6.0\",\
              \"body\":\"notes \\u00e9 \\\"quoted\\\" sha256:{digest}\",\
              \"assets\":[{{\"name\":\"Airo.exe\",\"size\":1234567,\
              \"browser_download_url\":\"https://github.com/iK4w4/Airo/releases/download/v0.6.0/Airo.exe\",\
              \"digest\":\"sha256:{digest}\"}}]}}]"
        );
        let journal = Journal::new("c:\\tools\\Airo.exe".into(), "0.5.2".into(), "0.6.0".into());
        let journal_seed = journal.serialize();
        let mut rng = 0x0bad_5eed_0bad_5eedu64;
        for i in 0..4000 {
            let text = mutate(&seed, &mut rng);
            if let Ok(release) = parse_release_list_json_kind(&text, "0.5.2", "", "", false) {
                let _ = checksum_preflight(&release);
                let _ = update_offered(&release, "0.5.2");
                let _ = parse_notes(&release.notes);
            }
            let _ = parse_release_json(&text);
            let jtext = mutate(&journal_seed, &mut rng);
            if let Some(j) = Journal::parse(&jtext) {
                assert_eq!(
                    Journal::parse(&j.serialize()),
                    Some(j),
                    "iteration {i}, input {jtext:?}"
                );
            }
            // The marker parsers over the same mutated text.
            if let Some(m) = parse_attempt_marker(&jtext) {
                assert_eq!(parse_attempt_marker(&serialize_attempt_marker(&m)), Some(m));
            }
            if let Some(m) = parse_new_exe_marker(&jtext) {
                assert_eq!(parse_new_exe_marker(&serialize_new_exe_marker(&m)), Some(m));
            }
            let _ = parse_waiting_offer(&jtext);
            let _ = salvage_blocked_version(&jtext);
            let _ = version_cmp(&jtext, "0.5.2");
        }
    }

    #[test]
    fn version_cmp_is_antisymmetric_and_canonical_equal() {
        // Property over a version grid, not single examples:
        // cmp(a,b) is always the reverse of cmp(b,a), equal
        // spellings of one version compare Equal, and
        // is_newer agrees with the comparison.
        let versions = [
            "0.5.2",
            "v0.5.2",
            "0.5.2.0",
            "0.5.10",
            "0.6.0",
            "0.6.0-beta.1",
            "0.6.0-beta.2",
            "0.6.0-rc.1",
            "1.0.0",
            "0.5.2+build",
            "2.0",
            "0.0.1",
        ];
        for a in versions {
            for b in versions {
                let ab = version_cmp(a, b);
                assert_eq!(ab, version_cmp(b, a).map(|o| o.reverse()), "{a} vs {b}");
                assert_eq!(
                    is_newer(a, b),
                    ab == Some(std::cmp::Ordering::Greater),
                    "is_newer {a} over {b}"
                );
            }
            assert_eq!(version_cmp(a, a), Some(std::cmp::Ordering::Equal));
        }
        assert!(versions_equal("0.5.2", "v0.5.2.0"));
        assert!(!versions_equal("0.5.2", "0.5.2-beta"));
    }

    #[test]
    fn soak_verdict_matrix_matches_the_documented_order() {
        // Full cross product: release relation x draft x
        // prerelease flag x blocked x dismissed x manual,
        // against stable and prerelease currents. The oracle
        // is the documented rule, restated: Offer iff
        // strictly newer, not draft, prerelease only to a
        // prerelease copy, blocked only stops automatic
        // checks, dismissed stops everything.
        let currents = ["0.5.2", "0.5.2-beta.1"];
        let releases = [
            "0.5.1",        // older
            "0.5.2",        // equal
            "v0.5.2.0",     // equal, other spelling
            "0.5.2+build",  // equal, build metadata
            "0.5.3",        // newer
            "0.6.0-beta.1", // newer prerelease
            "0.5.2-beta.2", // newer than beta.1, older than stable
            "not-a-version",
            "",
        ];
        for current in currents {
            for version in releases {
                for draft in [false, true] {
                    for prerelease in [false, true] {
                        let release = Release {
                            version: version.into(),
                            notes: String::new(),
                            html_url: String::new(),
                            asset: None,
                            draft,
                            prerelease,
                            checksum_error: None,
                        };
                        let newer = is_newer(version, current);
                        let pre = release_is_prerelease(&release);
                        let pre_ok = !pre || is_prerelease_version(current);
                        assert_eq!(
                            update_offered(&release, current),
                            newer && !draft && pre_ok,
                            "offered: {version} over {current} draft {draft} pre {prerelease}"
                        );
                        for blocked in ["", version, "0.9.9"] {
                            for dismissed in ["", version, "0.9.9"] {
                                for manual in [false, true] {
                                    let expect_offer = newer
                                        && !draft
                                        && pre_ok
                                        && (manual || !versions_equal(version, blocked))
                                        && !versions_equal(version, dismissed);
                                    let verdict = check_verdict_kind(
                                        &release, current, blocked, dismissed, manual,
                                    );
                                    assert_eq!(
                                        verdict == CheckVerdict::Offer,
                                        expect_offer,
                                        "verdict: {version} over {current} draft {draft} \
                                         pre {prerelease} blocked {blocked:?} \
                                         dismissed {dismissed:?} manual {manual}"
                                    );
                                    // Install guard is the same
                                    // decision, with the suffix.
                                    match install_guard_kind(
                                        &release, current, blocked, dismissed, manual,
                                    ) {
                                        Ok(()) => assert!(expect_offer),
                                        Err(m) => {
                                            assert!(!expect_offer);
                                            assert!(m.ends_with("Nothing was installed."), "{m}");
                                        }
                                    }
                                    if !manual {
                                        assert_eq!(
                                            check_verdict(&release, current, blocked, dismissed),
                                            verdict
                                        );
                                    }
                                    // Dismissal is never
                                    // overridden, blocked only
                                    // by manual: flipping manual
                                    // can only turn a blocked
                                    // refusal into an offer.
                                    if manual && verdict == CheckVerdict::Offer {
                                        let auto = check_verdict_kind(
                                            &release, current, blocked, dismissed, false,
                                        );
                                        assert!(
                                            auto == CheckVerdict::Offer
                                                || versions_equal(version, blocked),
                                            "manual offered what auto refused unblocked"
                                        );
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }
        // Banner/badge agree with dismissal under every
        // spelling of the same version.
        for dismissed in ["0.6.0", "v0.6.0.0", "0.6.0+build"] {
            assert!(!update_badge_visible(Some("0.6.0"), dismissed));
            assert!(!update_banner_visible(
                Some("0.6.0"),
                dismissed,
                "",
                true,
                true
            ));
        }
        assert!(update_badge_visible(Some("0.6.0"), "0.6.1"));
        assert!(!update_badge_visible(None, ""));
        assert!(!update_banner_visible(
            Some("0.6.0"),
            "",
            "v0.6.0",
            true,
            true
        ));
        assert!(!update_banner_visible(Some("0.6.0"), "", "", false, false));
        assert!(update_banner_visible(Some("0.6.0"), "", "", false, true));
    }

    #[test]
    fn soak_journal_round_trip_grid() {
        // Every field combination that serialize can emit
        // parses back to itself (sha already lowercase, as
        // the parser normalizes it), and applies_to binds
        // exactly to its exe under path respellings.
        let paths = [
            "c:\\tools\\Airo.exe",
            "C:\\Program Files\\Airo\\Airo.exe",
            "c:\\t\\üñïçödé Airo.exe",
            "d:/x/Airo.exe",
        ];
        for exe in paths {
            for attempts in [0u32, 1, 3, u32::MAX] {
                for confirmed in [false, true] {
                    for pending in [false, true] {
                        for swap in [
                            swap_phase::PREPARED,
                            swap_phase::SWAPPING,
                            swap_phase::LANDED,
                        ] {
                            let mut j = Journal::new(exe.into(), "0.5.2".into(), "0.6.0".into());
                            j.attempts = attempts;
                            j.confirmed = confirmed;
                            j.pending = pending;
                            j.swap = swap;
                            j.blocked_version = "0.5.9".into();
                            j.staged_path = "c:\\tools\\Airo.new.exe".into();
                            j.staged_sha256 = "ab".repeat(32);
                            j.staged_size = u64::MAX;
                            j.staged_at = u64::MAX;
                            let text = j.serialize();
                            assert_eq!(Journal::parse(&text), Some(j.clone()), "{text}");
                            // CRLF line endings parse the same.
                            assert_eq!(
                                Journal::parse(&text.replace('\n', "\r\n")),
                                Some(j.clone())
                            );
                            assert!(j.applies_to(exe));
                            assert!(j.applies_to(&exe.to_uppercase()));
                            assert!(!j.applies_to("c:\\other\\Airo.exe"));
                            assert!(!j.applies_to(""));
                        }
                    }
                }
            }
        }
        // Uppercase sha normalizes once, then is a fixed point.
        let mut j = Journal::new("c:\\Airo.exe".into(), "0.5.2".into(), "0.6.0".into());
        j.staged_sha256 = "AB".repeat(32);
        let parsed = Journal::parse(&j.serialize()).unwrap();
        assert_eq!(parsed.staged_sha256, "ab".repeat(32));
        assert_eq!(Journal::parse(&parsed.serialize()), Some(parsed));
        // Any single-line corruption of a valid journal
        // either fails to parse or round-trips exactly.
        let seed = Journal::new("c:\\Airo.exe".into(), "0.5.2".into(), "0.6.0".into()).serialize();
        for at in 0..seed.len() {
            for val in [b'0', b'9', b' ', b'\n', b'x', 0x7f] {
                let mut bytes = seed.clone().into_bytes();
                bytes[at] = val;
                let text = String::from_utf8_lossy(&bytes);
                if let Some(j) = Journal::parse(&text) {
                    assert_eq!(Journal::parse(&j.serialize()), Some(j), "at {at} val {val}");
                }
            }
        }
    }
}
