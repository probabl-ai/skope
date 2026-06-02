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
    /// mtime within 1 ms. APFS (default since macOS 10.13) records mtime
    /// at nanosecond resolution; the old 1-second tolerance came from
    /// HFS+ and meant a same-second external edit between `file_read`
    /// and `file_edit` slipped through the read-before-edit gate.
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
    diff < std::time::Duration::from_millis(1)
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
    fn same_mtime_rejects_one_millisecond_difference() {
        // The HFS+-era tolerance was 1 second, which let a same-second
        // external edit slip through. The new tolerance is 1 ms.
        let t = SystemTime::now();
        let later = t + Duration::from_millis(2);
        assert!(!same_mtime(t, later));
        assert!(!same_mtime(later, t));
    }

    #[test]
    fn same_mtime_accepts_sub_microsecond_difference() {
        // Some filesystems return slightly different SystemTime values
        // from back-to-back metadata reads of the same file (rounding,
        // caching, virtio quirks). Sub-millisecond differences are
        // tolerated so the cache doesn't false-flag identical files.
        let t = SystemTime::now();
        let nearly = t + Duration::from_nanos(500);
        assert!(same_mtime(t, nearly));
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
