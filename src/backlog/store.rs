//! On-disk backlog store: `<workspace>/backlog.md`.
//!
//! `BacklogStore` is a thin alias over the generic [`MarkdownStore`]; the
//! lazy-load + atomic-write + stale-read machinery lives in `crate::store`.
//! Unlike the plan, the backlog is per-workspace (not per-session).

use crate::backlog::parse::parse;
use crate::backlog::render::render;
use crate::backlog::types::{Backlog, BacklogWarning};
use crate::store::{MarkdownDoc, MarkdownStore, StoreError};

pub type BacklogStore = MarkdownStore<Backlog>;
pub type BacklogStoreError = StoreError;

impl MarkdownDoc for Backlog {
    type Warning = BacklogWarning;

    fn parse(text: &str) -> (Self, Vec<BacklogWarning>) {
        let r = parse(text);
        (r.backlog, r.warnings)
    }

    fn render(&self) -> String {
        render(self)
    }

    fn file_name() -> &'static str {
        "backlog.md"
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backlog::types::BacklogItem;
    use std::fs;
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::time::SystemTime;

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
