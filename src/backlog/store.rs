//! On-disk backlog store.
//!
//! Wraps `<workspace>/backlog.md` with:
//! - lazy load (parse on first access; cached in-memory afterward),
//! - atomic write (`tempfile + rename`),
//! - mtime-based stale-read detection.
//!
//! Mirrors `plans::PlanStore` but at the workspace level (one store
//! per workspace, not per session).

use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::SystemTime;

use thiserror::Error;

use crate::backlog::parse::{parse, ParseResult};
use crate::backlog::render::render;
use crate::backlog::types::{Backlog, BacklogWarning};

#[derive(Debug, Error)]
pub enum BacklogStoreError {
    #[error("backlog file IO failed: {0}")]
    Io(#[from] std::io::Error),
    #[error("backlog.md was modified externally; re-read before writing")]
    Stale,
}

pub struct BacklogStore {
    path: PathBuf,
    state: Mutex<State>,
}

#[derive(Default)]
struct State {
    loaded: Option<LoadedBacklog>,
}

#[derive(Clone)]
struct LoadedBacklog {
    backlog: Backlog,
    warnings: Vec<BacklogWarning>,
    mtime: Option<SystemTime>,
}

impl BacklogStore {
    pub fn at(path: PathBuf) -> Self {
        Self {
            path,
            state: Mutex::new(State::default()),
        }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn exists(&self) -> bool {
        self.path.exists()
    }

    /// Read from disk (or return empty if the file does not exist).
    pub fn load(&self) -> Result<(Backlog, Vec<BacklogWarning>), BacklogStoreError> {
        let mut state = self.state.lock().unwrap_or_else(|p| p.into_inner());
        let (backlog, warnings, mtime) = match fs::read_to_string(&self.path) {
            Ok(s) => {
                let ParseResult { backlog, warnings } = parse(&s);
                let mtime = fs::metadata(&self.path)
                    .ok()
                    .and_then(|m| m.modified().ok());
                (backlog, warnings, mtime)
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                (Backlog::default(), Vec::new(), None)
            }
            Err(e) => return Err(BacklogStoreError::Io(e)),
        };
        state.loaded = Some(LoadedBacklog {
            backlog: backlog.clone(),
            warnings: warnings.clone(),
            mtime,
        });
        Ok((backlog, warnings))
    }

    /// Current cached backlog + warnings. Loads from disk on first access.
    pub fn current(&self) -> Result<(Backlog, Vec<BacklogWarning>), BacklogStoreError> {
        {
            let state = self.state.lock().unwrap_or_else(|p| p.into_inner());
            if let Some(l) = state.loaded.as_ref() {
                return Ok((l.backlog.clone(), l.warnings.clone()));
            }
        }
        self.load()
    }

    /// Atomic write. Errors with `Stale` if the file's mtime advanced
    /// past what we last observed.
    pub fn save(&self, backlog: &Backlog) -> Result<(), BacklogStoreError> {
        let mut state = self.state.lock().unwrap_or_else(|p| p.into_inner());
        let observed_mtime = state.loaded.as_ref().and_then(|l| l.mtime);
        let on_disk_mtime = fs::metadata(&self.path)
            .ok()
            .and_then(|m| m.modified().ok());
        match (observed_mtime, on_disk_mtime) {
            (Some(seen), Some(now)) if now > seen => return Err(BacklogStoreError::Stale),
            (None, Some(_)) => return Err(BacklogStoreError::Stale),
            _ => {}
        }

        if let Some(parent) = self.path.parent() {
            fs::create_dir_all(parent)?;
        }

        let body = render(backlog);
        let mut tmp = self.path.clone();
        let file_name = tmp
            .file_name()
            .map(|f| f.to_string_lossy().into_owned())
            .unwrap_or_else(|| "backlog.md".into());
        tmp.set_file_name(format!(".{file_name}.tmp"));
        {
            let mut f = fs::File::create(&tmp)?;
            f.write_all(body.as_bytes())?;
            f.sync_all()?;
        }
        fs::rename(&tmp, &self.path)?;

        let new_mtime = fs::metadata(&self.path)
            .ok()
            .and_then(|m| m.modified().ok());
        state.loaded = Some(LoadedBacklog {
            backlog: backlog.clone(),
            warnings: Vec::new(),
            mtime: new_mtime,
        });
        Ok(())
    }

    pub fn invalidate(&self) {
        let mut state = self.state.lock().unwrap_or_else(|p| p.into_inner());
        state.loaded = None;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backlog::types::BacklogItem;
    use std::sync::atomic::{AtomicU64, Ordering};

    static COUNTER: AtomicU64 = AtomicU64::new(0);

    struct Tmp(PathBuf);
    impl Tmp {
        fn new() -> Self {
            let pid = std::process::id();
            let n = COUNTER.fetch_add(1, Ordering::Relaxed);
            let ts = SystemTime::now()
                .duration_since(SystemTime::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0);
            let path = std::env::temp_dir().join(format!("skope-backlog-{pid}-{ts}-{n}"));
            fs::create_dir_all(&path).unwrap();
            Self(path)
        }
        fn path(&self) -> &Path {
            &self.0
        }
    }
    impl Drop for Tmp {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn load_missing_returns_empty() {
        let dir = Tmp::new();
        let s = BacklogStore::at(dir.path().join("backlog.md"));
        let (b, w) = s.load().unwrap();
        assert_eq!(b, Backlog::default());
        assert!(w.is_empty());
    }

    #[test]
    fn save_then_load_round_trips() {
        let dir = Tmp::new();
        let s = BacklogStore::at(dir.path().join("backlog.md"));
        let backlog = Backlog {
            items: vec![BacklogItem {
                id: "B1".into(),
                item: "log target".into(),
                source: "diagnostic".into(),
                added: "2026-05-25T13:00:00Z".into(),
                dropped: String::new(),
                reason: String::new(),
            }],
        };
        s.load().unwrap();
        s.save(&backlog).unwrap();
        s.invalidate();
        let (loaded, w) = s.load().unwrap();
        assert!(w.is_empty(), "{:?}", w);
        assert_eq!(loaded, backlog);
    }

    #[test]
    fn stale_when_mtime_advances() {
        let dir = Tmp::new();
        let s = BacklogStore::at(dir.path().join("backlog.md"));
        let b = Backlog {
            items: vec![BacklogItem {
                id: "B1".into(),
                item: "x".into(),
                source: String::new(),
                added: String::new(),
                dropped: String::new(),
                reason: String::new(),
            }],
        };
        s.load().unwrap();
        s.save(&b).unwrap();
        std::thread::sleep(std::time::Duration::from_millis(20));
        fs::write(
            dir.path().join("backlog.md"),
            "# Backlog\n## Open\n- B2: external edit\n",
        )
        .unwrap();
        let err = s.save(&b).unwrap_err();
        assert!(matches!(err, BacklogStoreError::Stale));
    }
}
