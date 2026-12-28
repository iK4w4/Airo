//! A fast, non-cryptographic hasher for the per-paint maps
//! (held row order, usage ranking, connection capping).
//!
//! The std SipHash is built to resist hash flooding from
//! hostile keys; these maps are rebuilt every repaint over
//! Airo's own snapshot rows, whose count is capped long
//! before they reach here, and rebuilding a 500-row map with
//! SipHash cost ~36 us against ~19 us for this rotate-multiply
//! hash (bench, Wave2 Lane F) — paid on every paint for a
//! threat the input cannot pose. Parsers of files other
//! software can write (settings, usage history) keep the
//! std hasher: there the keys really are planted input.
//!
//! The algorithm is the FxHash family (rustc's own map
//! hasher): rotate, xor a machine word, multiply by an odd
//! constant, a word at a time so long paths stay cheap.

use std::collections::HashMap;
use std::hash::{BuildHasherDefault, Hasher};

const SEED: u64 = 0x51_7c_c1_b7_27_22_0a_95;

#[derive(Default)]
pub struct FxHasher(u64);

impl FxHasher {
    fn add(&mut self, word: u64) {
        self.0 = (self.0.rotate_left(5) ^ word).wrapping_mul(SEED);
    }
}

impl Hasher for FxHasher {
    fn write(&mut self, mut bytes: &[u8]) {
        while bytes.len() >= 8 {
            self.add(u64::from_le_bytes(bytes[..8].try_into().unwrap()));
            bytes = &bytes[8..];
        }
        if bytes.len() >= 4 {
            self.add(u32::from_le_bytes(bytes[..4].try_into().unwrap()) as u64);
            bytes = &bytes[4..];
        }
        for &b in bytes {
            self.add(b as u64);
        }
    }

    fn write_u8(&mut self, n: u8) {
        self.add(n as u64);
    }

    fn write_usize(&mut self, n: usize) {
        self.add(n as u64);
    }

    fn finish(&self) -> u64 {
        self.0
    }
}

/// HashMap with the fast hasher, for the per-paint maps only
/// (see the module note for where it must not be used).
pub type FxMap<K, V> = HashMap<K, V, BuildHasherDefault<FxHasher>>;

#[cfg(test)]
mod tests {
    use super::*;
    use std::hash::Hash;

    fn hash_of<T: Hash>(v: &T) -> u64 {
        let mut h = FxHasher::default();
        v.hash(&mut h);
        h.finish()
    }

    #[test]
    fn fx_map_behaves_like_the_std_map() {
        // Same keys in, same answers out — only the bucket
        // order may differ, and no caller may depend on it.
        let keys: Vec<String> = (0..500)
            .map(|i| format!("c:\\program files\\vendor{i}\\app{i}.exe"))
            .collect();
        let mut fast: FxMap<&str, usize> = FxMap::default();
        let mut std_map: HashMap<&str, usize> = HashMap::new();
        for (i, k) in keys.iter().enumerate() {
            fast.insert(k.as_str(), i);
            std_map.insert(k.as_str(), i);
        }
        assert_eq!(fast.len(), std_map.len());
        for k in &keys {
            assert_eq!(fast.get(k.as_str()), std_map.get(k.as_str()));
        }
        assert_eq!(fast.get("c:\\nope.exe"), None);
        // Deterministic: the same key hashes the same twice,
        // and near-identical paths do not collide wholesale.
        assert_eq!(hash_of(&"c:\\app1.exe"), hash_of(&"c:\\app1.exe"));
        let distinct: std::collections::HashSet<u64> =
            keys.iter().map(|k| hash_of(&k.as_str())).collect();
        assert!(distinct.len() > 490, "{}", distinct.len());
    }
}
