//! Persisted + session-only "allow always" / "allow session" rules.
//!
//! Schema on disk (`daemon/permissions.json`):
//! ```json
//! { "rules": [ { "tool": "file_delete", "scope": "experiments/baseline.py", "action": "allow" } ] }
//! ```
//!
//! v0 stores only `allow` rules. Denials and globs come later.

use std::path::PathBuf;
use std::sync::Mutex;

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

use crate::fs::session::WorkspacePaths;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RuleAction {
    Allow,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Rule {
    pub tool: String,
    pub scope: String,
    pub action: RuleAction,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct RuleFile {
    #[serde(default)]
    pub rules: Vec<Rule>,
}

/// Allow-list store: session-only rules in memory, "always" rules
/// persisted to `daemon/permissions.json`.
pub struct PermissionStore {
    path: PathBuf,
    inner: Mutex<Inner>,
}

#[derive(Default)]
struct Inner {
    persisted: Vec<Rule>,
    session: Vec<Rule>,
}

impl PermissionStore {
    /// Load rules from `daemon/permissions.json` if present. Missing file
    /// yields an empty store. Malformed file yields an error.
    pub fn load(workspace: &WorkspacePaths) -> Result<Self> {
        let path = workspace.daemon_dir().join("permissions.json");
        let persisted = match std::fs::read(&path) {
            Ok(bytes) => {
                let file: RuleFile = serde_json::from_slice(&bytes)
                    .with_context(|| format!("parse {}", path.display()))?;
                file.rules
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Vec::new(),
            Err(e) => return Err(e).with_context(|| format!("read {}", path.display())),
        };
        Ok(Self {
            path,
            inner: Mutex::new(Inner {
                persisted,
                session: Vec::new(),
            }),
        })
    }

    /// True iff a persisted or session rule allows `(tool, scope)` exactly.
    pub fn is_allowed(&self, tool: &str, scope: &str) -> bool {
        let inner = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        inner
            .persisted
            .iter()
            .chain(inner.session.iter())
            .any(|r| r.tool == tool && r.scope == scope && matches!(r.action, RuleAction::Allow))
    }

    /// Add a session-only rule.
    pub fn allow_session(&self, tool: String, scope: String) {
        let mut inner = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        if !inner
            .session
            .iter()
            .any(|r| r.tool == tool && r.scope == scope)
        {
            inner.session.push(Rule {
                tool,
                scope,
                action: RuleAction::Allow,
            });
        }
    }

    /// Add a persisted rule and write it to disk atomically.
    ///
    /// The Mutex is released before `write_atomic` runs so a stalled
    /// volume (NFS, full disk) doesn't block every concurrent
    /// `is_allowed` check on the daemon. If the disk write fails the
    /// in-memory rule is rolled back to keep memory and disk consistent.
    pub fn allow_always(&self, tool: String, scope: String) -> Result<()> {
        let file = {
            let mut inner = self.inner.lock().unwrap_or_else(|p| p.into_inner());
            if !inner
                .persisted
                .iter()
                .any(|r| r.tool == tool && r.scope == scope)
            {
                inner.persisted.push(Rule {
                    tool: tool.clone(),
                    scope: scope.clone(),
                    action: RuleAction::Allow,
                });
            }
            RuleFile {
                rules: inner.persisted.clone(),
            }
        };
        if let Err(e) = write_atomic(&self.path, &file) {
            // Roll back the in-memory append so disk and RAM stay in sync.
            let mut inner = self.inner.lock().unwrap_or_else(|p| p.into_inner());
            inner
                .persisted
                .retain(|r| !(r.tool == tool && r.scope == scope));
            return Err(e);
        }
        Ok(())
    }

    #[cfg(test)]
    pub fn persisted_len(&self) -> usize {
        let inner = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        inner.persisted.len()
    }

    #[cfg(test)]
    pub fn session_len(&self) -> usize {
        let inner = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        inner.session.len()
    }
}

fn write_atomic(path: &std::path::Path, file: &RuleFile) -> Result<()> {
    let parent = path.parent().context("permissions file has no parent")?;
    std::fs::create_dir_all(parent).with_context(|| format!("create {}", parent.display()))?;
    let tmp = parent.join(format!("permissions.tmp.{}", std::process::id()));
    let json = serde_json::to_vec_pretty(file).context("serialize permissions")?;
    if let Err(e) = std::fs::write(&tmp, json) {
        let _ = std::fs::remove_file(&tmp);
        return Err(e).with_context(|| format!("write {}", tmp.display()));
    }
    if let Err(e) = std::fs::rename(&tmp, path) {
        let _ = std::fs::remove_file(&tmp);
        return Err(e).with_context(|| format!("rename {} -> {}", tmp.display(), path.display()));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fs::daemon::bootstrap;
    use std::env;
    use ulid::Ulid;

    fn tmp_workspace() -> WorkspacePaths {
        let mut p = env::temp_dir();
        p.push(format!("skope-perm-store-{}", Ulid::new()));
        std::fs::create_dir_all(&p).unwrap();
        let ws = WorkspacePaths::new(p);
        bootstrap(&ws).unwrap();
        ws
    }

    #[test]
    fn empty_store_allows_nothing() {
        let ws = tmp_workspace();
        let store = PermissionStore::load(&ws).unwrap();
        assert!(!store.is_allowed("file_delete", "src/foo.py"));
    }

    #[test]
    fn session_rules_do_not_persist() {
        let ws = tmp_workspace();
        {
            let store = PermissionStore::load(&ws).unwrap();
            store.allow_session("file_delete".into(), "src/foo.py".into());
            assert!(store.is_allowed("file_delete", "src/foo.py"));
            assert_eq!(store.session_len(), 1);
            assert_eq!(store.persisted_len(), 0);
        }
        // Reload from disk.
        let store = PermissionStore::load(&ws).unwrap();
        assert!(!store.is_allowed("file_delete", "src/foo.py"));
    }

    #[test]
    fn always_rules_persist() {
        let ws = tmp_workspace();
        {
            let store = PermissionStore::load(&ws).unwrap();
            store
                .allow_always("file_delete".into(), "src/foo.py".into())
                .unwrap();
        }
        let store = PermissionStore::load(&ws).unwrap();
        assert!(store.is_allowed("file_delete", "src/foo.py"));
        assert_eq!(store.persisted_len(), 1);
    }

    #[test]
    fn duplicate_always_is_idempotent() {
        let ws = tmp_workspace();
        let store = PermissionStore::load(&ws).unwrap();
        store
            .allow_always("file_delete".into(), "src/foo.py".into())
            .unwrap();
        store
            .allow_always("file_delete".into(), "src/foo.py".into())
            .unwrap();
        assert_eq!(store.persisted_len(), 1);
    }
}
