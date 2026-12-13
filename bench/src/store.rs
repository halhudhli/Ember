//! Disk store for stale-while-revalidate startup (Claude diagnosis,
//! batch A): home rows, library/progress and parsed manifests are
//! persisted as JSON with atomic tmp+rename writes so a warm start
//! renders instantly and refreshes in the background.
//!
//! Secrets never land here: configured addon URLs are keyed by
//! SHA-256 hash only; tokens/keys stay in the secure store.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use sha2::{Digest, Sha256};

/// Stable non-reversible key for a secret URL (manifest cache).
pub fn hash_key(secret: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(secret.as_bytes());
    hasher.finalize().iter().map(|b| format!("{b:02x}")).collect()
}

pub fn save_json_atomic<T: serde::Serialize>(path: &Path, value: &T) -> bool {
    let Ok(bytes) = serde_json::to_vec(value) else { return false };
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let unique = COUNTER.fetch_add(1, Ordering::SeqCst);
    let tmp = path.with_extension(format!("tmp{}-{unique}", std::process::id()));
    if std::fs::write(&tmp, &bytes).is_err() {
        return false;
    }
    if std::fs::rename(&tmp, path).is_err() {
        let _ = std::fs::remove_file(&tmp);
        return false;
    }
    true
}

pub fn load_json<T: serde::de::DeserializeOwned>(path: &Path) -> Option<T> {
    let bytes = std::fs::read(path).ok()?;
    serde_json::from_slice(&bytes).ok()
}

/// Age of a stored file in seconds (None when missing).
pub fn age_secs(path: &Path) -> Option<u64> {
    let modified = std::fs::metadata(path).ok()?.modified().ok()?;
    modified.elapsed().ok().map(|d| d.as_secs())
}

pub fn sibling(artwork_dir: &Path, name: &str) -> PathBuf {
    artwork_dir
        .parent()
        .map(|d| d.join(name))
        .unwrap_or_else(|| PathBuf::from(name))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hash_key_hides_secret() {
        let key = hash_key("https://example.invalid/config-secret/manifest.json");
        assert_eq!(key.len(), 64);
        assert!(!key.contains("secret"));
    }

    #[test]
    fn atomic_roundtrip() {
        let dir = std::env::temp_dir().join(format!("ember-store-test-{}", std::process::id()));
        let path = dir.join("x.json");
        assert!(save_json_atomic(&path, &vec![1, 2, 3]));
        assert_eq!(load_json::<Vec<i32>>(&path), Some(vec![1, 2, 3]));
        assert!(age_secs(&path).is_some());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
