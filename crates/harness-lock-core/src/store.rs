//! Content-addressed blob store.

use std::fs;
use std::path::{Path, PathBuf};

use crate::error::{Error, Result};
use crate::hash::sha256_bytes;

/// Write-once, read-by-hash blob store rooted at a directory.
///
/// `put` returns a `sha256:<hex>` reference; `get` resolves it. Blobs are
/// addressed by their hex digest on disk.
pub struct Store {
    root: PathBuf,
}

impl Store {
    pub fn new(root: impl Into<PathBuf>) -> Self {
        Store { root: root.into() }
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    /// Store bytes; returns `sha256:<hex>`.
    pub fn put_bytes(&self, data: &[u8]) -> Result<String> {
        fs::create_dir_all(&self.root).map_err(|e| crate::error::io_at(&self.root, e))?;
        let digest = sha256_bytes(data);
        let target = self.path_for(&digest)?;
        let valid_existing = match fs::symlink_metadata(&target) {
            Ok(m) if m.is_file() => crate::fsutil::read_regular(&target, usize::MAX)
                .ok()
                .is_some_and(|existing| sha256_bytes(&existing) == digest),
            _ => false,
        };
        if !valid_existing {
            // by rename, so a crash can't leave a partial blob under the digest's name
            // and a corrupted or symlinked entry is atomically replaced
            crate::fsutil::write_atomic(&target, data).map_err(|e| crate::error::at(&target, e))?;
        }
        Ok(digest)
    }

    pub fn put_text(&self, text: &str) -> Result<String> {
        self.put_bytes(text.as_bytes())
    }

    pub fn put_value(&self, v: &serde_json::Value) -> Result<String> {
        self.put_text(&crate::hash::canon_json(v))
    }

    pub fn get_bytes(&self, reference: &str) -> Result<Vec<u8>> {
        let p = self.path_for(reference)?;
        let meta = match fs::symlink_metadata(&p) {
            Ok(m) => m,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                return Err(Error::Store(format!("blob not in store: {reference}")));
            }
            Err(e) => return Err(crate::error::io_at(&p, e)),
        };
        if !meta.is_file() {
            return Err(Error::Store(format!("blob in store is not a regular file: {reference}")));
        }
        let data = crate::fsutil::read_regular(&p, usize::MAX).map_err(|e| crate::error::io_at(&p, e))?;
        let actual = sha256_bytes(&data);
        if actual != reference {
            return Err(Error::Store(format!("blob digest mismatch for {reference}: got {actual}")));
        }
        Ok(data)
    }

    pub fn get_text(&self, reference: &str) -> Result<String> {
        Ok(String::from_utf8_lossy(&self.get_bytes(reference)?).into_owned())
    }

    pub fn exists(&self, reference: &str) -> bool {
        let Ok(p) = self.path_for(reference) else {
            return false;
        };
        fs::symlink_metadata(&p).is_ok_and(|m| m.is_file())
    }

    pub fn count(&self) -> usize {
        match fs::read_dir(&self.root) {
            Ok(rd) => rd.filter_map(|e| e.ok()).filter(|e| e.file_type().is_ok_and(|t| t.is_file())).count(),
            Err(_) => 0,
        }
    }

    fn path_for(&self, reference: &str) -> Result<PathBuf> {
        let hex = reference
            .strip_prefix("sha256:")
            .ok_or_else(|| Error::Store(format!("invalid blob reference: {reference:?}")))?;
        if hex.len() != 64 || !hex.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')) {
            return Err(Error::Store(format!("invalid blob reference: {reference:?}")));
        }
        Ok(self.root.join(hex))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roundtrip() {
        let dir = std::env::temp_dir().join(format!("hlock-store-{}", std::process::id()));
        let s = Store::new(&dir);
        let ref_ = s.put_text("hello").unwrap();
        assert!(ref_.starts_with("sha256:"));
        assert_eq!(s.get_text(&ref_).unwrap(), "hello");
        assert!(s.exists(&ref_));
        assert_eq!(s.count(), 1);
        s.put_text("hello").unwrap();
        assert_eq!(s.count(), 1);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn rejects_invalid_references() {
        let dir = std::env::temp_dir().join(format!("hlock-store-invalid-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let s = Store::new(&dir);
        let upper = format!("sha256:{}", "A".repeat(64));
        let short = "sha256:deadbeef";
        let bare = "a".repeat(64);
        for bad in [
            "../etc/passwd",
            "sha256:../etc/passwd",
            "sha256:a/b",
            "sha256:a\\b",
            short,
            &upper,
            &bare,
            "",
        ] {
            assert!(!s.exists(bad), "exists should reject {bad:?}");
            assert!(matches!(s.get_bytes(bad), Err(Error::Store(_))), "get_bytes should reject {bad:?}");
        }
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn detects_corruption_and_heals_on_put() {
        let dir = std::env::temp_dir().join(format!("hlock-store-corrupt-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let s = Store::new(&dir);
        let ref_ = s.put_text("hello").unwrap();
        let hex = ref_.strip_prefix("sha256:").unwrap();
        // poison the stored blob on disk
        fs::write(dir.join(hex), b"tampered").unwrap();
        let err = s.get_bytes(&ref_).unwrap_err();
        assert!(matches!(err, Error::Store(_)) && err.to_string().contains("mismatch"), "{err}");
        // put_bytes verifies and atomically heals the poisoned entry
        assert_eq!(s.put_text("hello").unwrap(), ref_);
        assert_eq!(s.get_text(&ref_).unwrap(), "hello");
        let _ = fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn rejects_and_replaces_symlinks() {
        let dir = std::env::temp_dir().join(format!("hlock-store-symlink-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let secret = dir.join("outside-secret");
        fs::write(&secret, b"keep-me").unwrap();
        let store_root = dir.join("blobs");
        fs::create_dir_all(&store_root).unwrap();
        let s = Store::new(&store_root);
        let digest = sha256_bytes(b"hello");
        let hex = digest.strip_prefix("sha256:").unwrap();
        std::os::unix::fs::symlink(&secret, store_root.join(hex)).unwrap();
        assert!(!s.exists(&digest));
        assert!(matches!(s.get_bytes(&digest), Err(Error::Store(_))));
        // put_bytes atomically replaces the symlink without modifying its target
        assert_eq!(s.put_text("hello").unwrap(), digest);
        assert_eq!(s.get_text(&digest).unwrap(), "hello");
        assert_eq!(fs::read(&secret).unwrap(), b"keep-me");
        let _ = fs::remove_dir_all(&dir);
    }
}
