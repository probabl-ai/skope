//! Per-session "what has the agent read?" cache.
//!
//! `file_edit` consults this in commit 4 to enforce the read-before-edit
//! rule: a file must be in the cache AND its mtime must match the
//! recorded mtime, otherwise the agent is told to read the file first.
//!
//! Keyed by canonical absolute path.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::SystemTime;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReadRecord {
    pub mtime: SystemTime,
    pub size: u64,
}

#[derive(Default)]
pub struct ReadCache {
    inner: Mutex<HashMap<PathBuf, ReadRecord>>,
}

impl ReadCache {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn record(&self, path: PathBuf, record: ReadRecord) {
        let mut inner = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        inner.insert(path, record);
    }

    /// Has this path been read in the current session?
    pub fn was_read(&self, path: &Path) -> bool {
        let inner = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        inner.contains_key(path)
    }

    /// True if the cached record exists AND its mtime matches the on-disk
    /// mtime within 1 second tolerance (the resolution of HFS+ on macOS).
    pub fn is_fresh(&self, path: &Path) -> bool {
        let inner = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        let Some(rec) = inner.get(path) else {
            return false;
        };
        let Ok(meta) = std::fs::metadata(path) else {
            return false;
        };
        let Ok(current_mtime) = meta.modified() else {
            return false;
        };
        same_mtime(rec.mtime, current_mtime)
    }

    pub fn forget(&self, path: &Path) {
        let mut inner = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        inner.remove(path);
    }

    #[cfg(test)]
    pub fn len(&self) -> usize {
        self.inner.lock().unwrap_or_else(|p| p.into_inner()).len()
    }

    #[cfg(test)]
    pub fn is_empty(&self) -> bool {
        self.inner
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .is_empty()
    }
}

fn same_mtime(a: SystemTime, b: SystemTime) -> bool {
    let diff = match a.duration_since(b) {
        Ok(d) => d,
        Err(e) => e.duration(),
    };
    diff.as_secs() == 0 && diff.subsec_nanos() < 1_000_000_000
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::env;
    use std::time::Duration;
    use ulid::Ulid;

    fn tmpfile(content: &[u8]) -> PathBuf {
        let mut p = env::temp_dir();
        p.push(format!("skope-rc-{}", Ulid::new()));
        std::fs::write(&p, content).unwrap();
        p
    }

    #[test]
    fn record_and_was_read() {
        let cache = ReadCache::new();
        let path = tmpfile(b"hi");
        let meta = std::fs::metadata(&path).unwrap();
        cache.record(
            path.clone(),
            ReadRecord {
                mtime: meta.modified().unwrap(),
                size: meta.len(),
            },
        );
        assert!(cache.was_read(&path));
        assert!(cache.is_fresh(&path));
    }

    #[test]
    fn is_fresh_returns_false_after_modification() {
        let cache = ReadCache::new();
        let path = tmpfile(b"first");
        let meta = std::fs::metadata(&path).unwrap();
        cache.record(
            path.clone(),
            ReadRecord {
                mtime: meta.modified().unwrap(),
                size: meta.len(),
            },
        );
        // Ensure mtime ticks.
        std::thread::sleep(Duration::from_millis(1100));
        std::fs::write(&path, b"second").unwrap();
        assert!(cache.was_read(&path));
        assert!(!cache.is_fresh(&path));
    }

    #[test]
    fn forget_removes_record() {
        let cache = ReadCache::new();
        let path = tmpfile(b"x");
        let meta = std::fs::metadata(&path).unwrap();
        cache.record(
            path.clone(),
            ReadRecord {
                mtime: meta.modified().unwrap(),
                size: meta.len(),
            },
        );
        cache.forget(&path);
        assert!(!cache.was_read(&path));
        assert_eq!(cache.len(), 0);
    }
}
