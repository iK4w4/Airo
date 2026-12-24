//! Registry access with read-back verification and exact-value
//! snapshots. Every tweak goes through here: apply, verify,
//! roll back on any mismatch.

use windows_sys::Win32::Foundation::{ERROR_FILE_NOT_FOUND, ERROR_NO_MORE_ITEMS, ERROR_SUCCESS};
use windows_sys::Win32::System::Registry::*;

use super::{from_wide, wide};
use crate::core::codec::{dehex, hex, hex_bytes};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Val {
    pub kind: u32,
    pub bytes: Vec<u8>,
}

impl Val {
    pub fn dword(v: u32) -> Self {
        Self {
            kind: REG_DWORD,
            bytes: v.to_le_bytes().to_vec(),
        }
    }
    pub fn sz(s: &str) -> Self {
        let w: Vec<u16> = s.encode_utf16().chain(std::iter::once(0)).collect();
        Self {
            kind: REG_SZ,
            bytes: w.iter().flat_map(|u| u.to_le_bytes()).collect(),
        }
    }
    pub fn as_sz(&self) -> Option<String> {
        if self.kind != REG_SZ {
            return None;
        }
        let u: Vec<u16> = self
            .bytes
            .as_chunks::<2>()
            .0
            .iter()
            .map(|c| u16::from_le_bytes(*c))
            .collect();
        Some(from_wide(&u))
    }
}

pub fn read(root: HKEY, key: &str, name: &str) -> Result<Option<Val>, u32> {
    let k = wide(key);
    let n = wide(name);
    unsafe {
        let mut h: HKEY = std::ptr::null_mut();
        let rc = RegOpenKeyExW(root, k.as_ptr(), 0, KEY_READ, &mut h);
        if rc == ERROR_FILE_NOT_FOUND {
            return Ok(None);
        }
        if rc != ERROR_SUCCESS {
            return Err(rc);
        }
        // Size-then-read, retried: a value that grows between
        // the two queries answers ERROR_MORE_DATA, which is a
        // race, not a failure.
        const ERROR_MORE_DATA: u32 = 234;
        let mut attempt = 0;
        let val = loop {
            attempt += 1;
            let mut kind = 0u32;
            let mut len = 0u32;
            let rc = RegQueryValueExW(
                h,
                n.as_ptr(),
                std::ptr::null_mut(),
                &mut kind,
                std::ptr::null_mut(),
                &mut len,
            );
            if rc == ERROR_FILE_NOT_FOUND {
                break Ok(None);
            }
            if rc != ERROR_SUCCESS {
                break Err(rc);
            }
            // A value Airo snapshots or verifies is a small
            // setting; a planted multi-megabyte value under a
            // snapshot target must not be read whole elevated
            // before the healability check can refuse it.
            const MAX_VALUE_BYTES: u32 = 65_536;
            if len > MAX_VALUE_BYTES {
                break Err(ERROR_MORE_DATA);
            }
            let mut bytes = vec![0u8; len as usize];
            let rc = RegQueryValueExW(
                h,
                n.as_ptr(),
                std::ptr::null_mut(),
                &mut kind,
                bytes.as_mut_ptr(),
                &mut len,
            );
            if rc == ERROR_MORE_DATA && attempt < 3 {
                continue;
            }
            if rc != ERROR_SUCCESS {
                break Err(rc);
            }
            bytes.truncate(len as usize);
            break Ok(Some(Val { kind, bytes }));
        };
        RegCloseKey(h);
        val
    }
}

/// Write, then read back and compare. Err means Windows does
/// not have what we asked for.
pub fn write_verified(root: HKEY, key: &str, name: &str, val: &Val) -> Result<(), String> {
    let k = wide(key);
    let n = wide(name);
    unsafe {
        let mut h: HKEY = std::ptr::null_mut();
        let mut disp = 0u32;
        let rc = RegCreateKeyExW(
            root,
            k.as_ptr(),
            0,
            std::ptr::null_mut(),
            0,
            KEY_READ | KEY_WRITE,
            std::ptr::null(),
            &mut h,
            &mut disp,
        );
        if rc != ERROR_SUCCESS {
            return Err(format!("open {key} failed ({rc})"));
        }
        let rc = RegSetValueExW(
            h,
            n.as_ptr(),
            0,
            val.kind,
            val.bytes.as_ptr(),
            val.bytes.len() as u32,
        );
        RegCloseKey(h);
        if rc != ERROR_SUCCESS {
            return Err(format!("write {name} failed ({rc})"));
        }
    }
    match read(root, key, name) {
        Ok(Some(got)) if got == *val => Ok(()),
        Ok(_) => Err(format!("{name}: read-back differs")),
        Err(rc) => Err(format!("{name}: read-back failed ({rc})")),
    }
}

/// Delete a value; missing already counts as success.
pub fn delete(root: HKEY, key: &str, name: &str) -> Result<(), String> {
    let k = wide(key);
    let n = wide(name);
    unsafe {
        let mut h: HKEY = std::ptr::null_mut();
        let rc = RegOpenKeyExW(root, k.as_ptr(), 0, KEY_WRITE, &mut h);
        if rc == ERROR_FILE_NOT_FOUND {
            return Ok(());
        }
        if rc != ERROR_SUCCESS {
            return Err(format!("open {key} failed ({rc})"));
        }
        let rc = RegDeleteValueW(h, n.as_ptr());
        RegCloseKey(h);
        if rc != ERROR_SUCCESS && rc != ERROR_FILE_NOT_FOUND {
            return Err(format!("delete {name} failed ({rc})"));
        }
    }
    match read(root, key, name) {
        Ok(None) => Ok(()),
        _ => Err(format!("{name}: still present after delete")),
    }
}

/// One original value, or its absence, restorable exactly.
#[derive(Clone, Debug)]
pub struct Snapshot {
    pub root: usize, // HKEY as usize for serialization
    pub key: String,
    pub name: String,
    pub orig: Option<Val>,
}

pub fn snapshot(root: HKEY, key: &str, name: &str) -> Result<Snapshot, String> {
    let orig = read(root, key, name).map_err(|rc| format!("snapshot {name} failed ({rc})"))?;
    Ok(Snapshot {
        root: root as usize,
        key: key.to_string(),
        name: name.to_string(),
        orig,
    })
}

/// Whether the key itself exists. Restoring a value into a
/// key that is gone (an adapter instance removed since the
/// snapshot, a planted line naming one that never existed)
/// must not create the key: write_verified creates, so the
/// existence check belongs before it.
pub fn key_exists(root: HKEY, key: &str) -> bool {
    let k = wide(key);
    unsafe {
        let mut h: HKEY = std::ptr::null_mut();
        let rc = RegOpenKeyExW(root, k.as_ptr(), 0, KEY_READ, &mut h);
        if rc == ERROR_SUCCESS {
            RegCloseKey(h);
            true
        } else {
            false
        }
    }
}

impl Snapshot {
    pub fn restore(&self) -> Result<(), String> {
        let root = self.root as HKEY;
        match &self.orig {
            Some(v) => {
                if !key_exists(root, &self.key) {
                    return Err(format!("{} no longer exists", self.key));
                }
                write_verified(root, &self.key, &self.name, v)
            }
            None => delete(root, &self.key, &self.name),
        }
    }

    pub fn serialize(&self) -> String {
        match &self.orig {
            Some(v) => format!(
                "v {} {} {} {} {}\n",
                self.root,
                hex(&self.key),
                hex(&self.name),
                v.kind,
                hex_bytes(&v.bytes)
            ),
            None => format!("a {} {} {}\n", self.root, hex(&self.key), hex(&self.name)),
        }
    }

    pub fn parse(line: &str) -> Option<Self> {
        // Exact shape only: a line with extra tokens, or a
        // key/name/value longer than anything Airo records,
        // is not a restore point. The caller keeps it
        // verbatim and heals nothing from it.
        let tok: Vec<&str> = line.split(' ').collect();
        if tok.len() < 4 {
            return None;
        }
        let root: usize = tok[1].parse().ok()?;
        if tok[2].len() > 1_024 || tok[3].len() > 512 {
            return None;
        }
        let key = dehex(tok[2])?;
        let name = dehex(tok[3])?;
        let orig = match tok[0] {
            "v" if tok.len() == 6 => {
                let kind: u32 = tok[4].parse().ok()?;
                if tok[5].len() > 1_024 {
                    return None;
                }
                let bytes = dehex_bytes(tok[5])?;
                Some(Val { kind, bytes })
            }
            "a" if tok.len() == 4 => None,
            _ => return None,
        };
        Some(Self {
            root,
            key,
            name,
            orig,
        })
    }
}

/// Snapshot value bytes: like the codec's, but empty is a
/// real value here (a registry value can hold zero bytes), so
/// it decodes to an empty vec instead of None. Byte-based —
/// never slices the string (see codec::dehex_bytes).
fn dehex_bytes(s: &str) -> Option<Vec<u8>> {
    if s.is_empty() {
        return Some(Vec::new());
    }
    crate::core::codec::dehex_bytes(s)
}

/// Enumerate the values of a key as (name, value). Driver
/// option lists (Ndi\Params\X\Enum) are values, not subkeys.
pub fn values(root: HKEY, key: &str) -> Vec<(String, Val)> {
    let k = wide(key);
    let mut out = Vec::new();
    unsafe {
        let mut h: HKEY = std::ptr::null_mut();
        if RegOpenKeyExW(root, k.as_ptr(), 0, KEY_READ, &mut h) != ERROR_SUCCESS {
            return out;
        }
        let mut i = 0u32;
        loop {
            let mut name = [0u16; 256];
            let mut name_len = name.len() as u32;
            let mut kind = 0u32;
            let mut data = vec![0u8; 1024];
            let mut data_len = data.len() as u32;
            let rc = RegEnumValueW(
                h,
                i,
                name.as_mut_ptr(),
                &mut name_len,
                std::ptr::null_mut(),
                &mut kind,
                data.as_mut_ptr(),
                &mut data_len,
            );
            i += 1;
            if rc == ERROR_NO_MORE_ITEMS {
                break;
            }
            if rc != ERROR_SUCCESS {
                if i > 4096 {
                    break;
                }
                continue; // oversized entry: skip it, keep going
            }
            data.truncate(data_len as usize);
            out.push((
                String::from_utf16_lossy(&name[..name_len as usize]),
                Val { kind, bytes: data },
            ));
        }
        RegCloseKey(h);
    }
    out
}

/// Enumerate subkey names (adapter class instances).
pub fn subkeys(root: HKEY, key: &str) -> Vec<String> {
    let k = wide(key);
    unsafe {
        let mut h: HKEY = std::ptr::null_mut();
        if RegOpenKeyExW(root, k.as_ptr(), 0, KEY_READ, &mut h) != ERROR_SUCCESS {
            return Vec::new();
        }
        let mut out = Vec::new();
        let mut i = 0u32;
        loop {
            let mut buf = [0u16; 256];
            let mut len = buf.len() as u32;
            let rc = RegEnumKeyExW(
                h,
                i,
                buf.as_mut_ptr(),
                &mut len,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                std::ptr::null_mut(),
            );
            if rc != ERROR_SUCCESS {
                break;
            }
            out.push(String::from_utf16_lossy(&buf[..len as usize]));
            i += 1;
        }
        RegCloseKey(h);
        out
    }
}
