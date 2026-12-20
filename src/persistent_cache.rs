//! Optional on-disk persistence for the revm warm cache and the discovered
//! pool topology (`persistent-cache` cargo feature, runtime opt-in).
//!
//! Cold start is the dominant validation latency: a fresh process pays
//! discovery plus thousands of lazy state fetches before the first CONFIRM
//! (Monad cold 94–173s vs warm 4.9–8s measured 2026-12-20). Library users
//! running a long-lived bot only pay that once, but every restart / deploy /
//! extra instance pays it again. This module lets them snapshot the warm
//! state to disk and restore it on the next start.
//!
//! Safety model — a restored snapshot is *stale by construction*, so its
//! storage values are never trusted:
//! - The snapshot records the fork block and its hash. On restore the hash
//!   is re-read from chain; a mismatch (reorg past the snapshot) drops it,
//!   as does an age beyond `max_age_blocks`.
//! - What survives restore is the *shape* of the warm state: which
//!   accounts/slots validation touches, plus contract bytecode (immutable).
//!   Every cached slot is refetched at the fork block through the existing
//!   parallel/extsload refetch path before first use; reads that fail fall
//!   back to lazy fetch. So correctness equals a cold run — the win is
//!   knowing the slot set up front instead of discovering it one serial
//!   lazy fetch at a time inside execution.
//! - The router/dragon init-code hash must match, so a snapshot taken with
//!   a different injected executor is never reused.
//! - Writes are atomic (tmp file + rename) and size-capped; a corrupt or
//!   oversized file is ignored, never fatal.

use std::path::{Path, PathBuf};

/// Runtime configuration for persistent cache. Construct via
/// [`PersistentCacheConfig::new`] and hand to
/// `Engine::set_persistent_cache` (library) or set `REVM_CACHE_PATH`
/// (resident binary).
#[derive(Debug, Clone)]
pub struct PersistentCacheConfig {
    /// Directory holding the snapshot files (created if missing).
    pub dir: PathBuf,
    /// Drop a snapshot older than this many blocks instead of restoring it.
    /// Bounds silent (log-less) state drift. Default 10_000.
    pub max_age_blocks: u64,
    /// Refuse to write (and ignore on load) snapshots larger than this.
    /// Default 256 MiB.
    pub max_bytes: u64,
}

impl PersistentCacheConfig {
    pub fn new(dir: impl Into<PathBuf>) -> Self {
        Self { dir: dir.into(), max_age_blocks: 10_000, max_bytes: 256 * 1024 * 1024 }
    }
    pub fn with_max_age_blocks(mut self, n: u64) -> Self {
        self.max_age_blocks = n;
        self
    }
    pub fn with_max_bytes(mut self, n: u64) -> Self {
        self.max_bytes = n;
        self
    }
    pub(crate) fn revm_path(&self, key: &str) -> PathBuf {
        self.dir.join(format!("revm-cache-{key}.json"))
    }
    pub(crate) fn topology_path(&self, key: &str) -> PathBuf {
        self.dir.join(format!("topology-{key}.json"))
    }
}

/// Atomic write: tmp file in the same directory + rename, so a crash
/// mid-write never leaves a torn snapshot. Returns bytes written.
pub(crate) fn write_atomic(path: &Path, bytes: &[u8], max_bytes: u64) -> std::io::Result<u64> {
    if bytes.len() as u64 > max_bytes {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            format!("snapshot {} bytes exceeds cap {max_bytes}", bytes.len()),
        ));
    }
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let tmp = path.with_extension(format!("tmp-{}", std::process::id()));
    std::fs::write(&tmp, bytes)?;
    std::fs::rename(&tmp, path)?;
    Ok(bytes.len() as u64)
}

/// Read a snapshot file if present and within the size cap.
pub(crate) fn read_capped(path: &Path, max_bytes: u64) -> Option<Vec<u8>> {
    let meta = std::fs::metadata(path).ok()?;
    if meta.len() > max_bytes {
        tracing::warn!("persistent cache: {} is {} bytes > cap {max_bytes}, ignoring", path.display(), meta.len());
        return None;
    }
    std::fs::read(path).ok()
}

pub(crate) fn hex(bytes: &[u8]) -> String {
    let mut s = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        s.push_str(&format!("{b:02x}"));
    }
    s
}

pub(crate) fn unhex(s: &str) -> Option<Vec<u8>> {
    if s.len() % 2 != 0 {
        return None;
    }
    (0..s.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&s[i..i + 2], 16).ok())
        .collect()
}

/// Short stable key for file naming (FNV-1a; not cryptographic, just
/// distinguishes chains/tokens/executors).
pub(crate) fn fnv_key(parts: &[&[u8]]) -> String {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for part in parts {
        for &b in *part {
            h ^= b as u64;
            h = h.wrapping_mul(0x0000_0100_0000_01b3);
        }
        h ^= 0xff;
        h = h.wrapping_mul(0x0000_0100_0000_01b3);
    }
    format!("{h:016x}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn atomic_write_and_cap() {
        let dir = std::env::temp_dir().join(format!("arlanda-pcache-test-{}", std::process::id()));
        let path = dir.join("snap.json");
        assert_eq!(write_atomic(&path, b"hello", 1024).unwrap(), 5);
        assert_eq!(read_capped(&path, 1024).unwrap(), b"hello");
        assert!(write_atomic(&path, b"toolong", 3).is_err());
        assert!(read_capped(&path, 3).is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn hex_roundtrip() {
        assert_eq!(unhex(&hex(&[0xde, 0xad, 0x00, 0xff])).unwrap(), vec![0xde, 0xad, 0x00, 0xff]);
        assert!(unhex("abc").is_none());
        assert!(unhex("zz").is_none());
    }
}
