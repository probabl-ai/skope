//! Workspace git integration.
//!
//! Drives the agent's relationship with the workspace's git history.
//! Two operations matter:
//!
//! - `ensure_repo`: on daemon startup, open the workspace repo or
//!   `git init` it. Also writes a baseline `.gitignore` if absent and
//!   sets a workspace-local `user.name` / `user.email` placeholder if
//!   neither global nor local identity is configured.
//! - `commit_all`: stage every tracked + untracked change with
//!   `git add -A` semantics and produce a commit. Returns the new
//!   SHA + the list of files in the commit. If staging produces an
//!   empty tree (nothing to commit) returns `Ok(None)`.
//!
//! Pre-commit hooks are integrated separately in `hooks.rs`. This
//! module deliberately does not run any subprocess; it speaks libgit2
//! through `git2` and stays cheap to call.
//!
//! Per `design/18-git-integration.md`, all commits are plan-step
//! driven; there is no manual commit tool.

pub mod commit_msg;
pub mod hooks;

use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use git2::{
    IndexAddOption, ObjectType, Repository, RepositoryInitOptions, Signature, StatusOptions,
};
use tracing::info;

/// Outcome of a single `commit_all` call.
#[derive(Debug, Clone)]
pub struct CommitOutcome {
    pub sha: String,
    pub short_sha: String,
    pub message: String,
    pub files: Vec<String>,
}

const DEFAULT_GITIGNORE: &str = "\
.skope/
.venv/
.pixi/
__pycache__/
*.pyc
";

const PLACEHOLDER_NAME: &str = "skope agent";
const PLACEHOLDER_EMAIL: &str = "noreply@skope";

/// Workspace-bound git handle. Cheap to clone (opens a fresh
/// `Repository` each time on demand — `git2::Repository` is not
/// `Send`).
#[derive(Debug, Clone)]
pub struct GitRepo {
    root: PathBuf,
}

impl GitRepo {
    pub fn new(root: PathBuf) -> Self {
        Self { root }
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    /// Open the workspace repo, creating it on first run. Idempotent.
    ///
    /// Returns `Ok(())` once the repo is usable: a `.git/` directory
    /// exists, the configured branch (or `main` on init) is materialized,
    /// and a `user.name` / `user.email` is reachable (either inherited or
    /// the placeholder we set).
    pub fn ensure(&self) -> Result<()> {
        let dot_git = self.root.join(".git");
        let repo = if dot_git.exists() {
            Repository::open(&self.root)
                .with_context(|| format!("open repo {}", self.root.display()))?
        } else {
            info!(root = %self.root.display(), "git init (no .git/ found)");
            let mut opts = RepositoryInitOptions::new();
            opts.initial_head("main");
            Repository::init_opts(&self.root, &opts)
                .with_context(|| format!("init repo {}", self.root.display()))?
        };

        ensure_identity(&repo)?;
        ensure_gitignore(&self.root)?;
        let _ = repo; // keep alive until here
        Ok(())
    }

    /// `git add -A && git commit -m <message>` with the named author.
    ///
    /// - Returns `Ok(None)` when the index ends up matching HEAD (nothing
    ///   to commit). Callers treat this as "no commit needed".
    /// - Returns `Ok(Some(CommitOutcome))` on success.
    pub fn commit_all(&self, message: &str) -> Result<Option<CommitOutcome>> {
        let repo = Repository::open(&self.root)
            .with_context(|| format!("open repo {}", self.root.display()))?;

        // Stage everything (tracked + untracked + deletions).
        let mut index = repo.index().context("read index")?;
        index
            .add_all(["*"].iter(), IndexAddOption::DEFAULT, None)
            .context("git add -A")?;
        // Remove paths that vanished from the working tree.
        index
            .update_all(["*"].iter(), None)
            .context("index update-all")?;
        index.write().context("write index")?;

        // Empty-diff fast path: compare the new tree with HEAD (if any).
        let tree_oid = index.write_tree().context("write tree")?;
        let head_tree_oid = match repo.head() {
            Ok(h) => Some(h.peel_to_tree().context("head tree")?.id()),
            Err(e) if e.code() == git2::ErrorCode::UnbornBranch => None,
            Err(e) if e.code() == git2::ErrorCode::NotFound => None,
            Err(e) => return Err(e).context("read HEAD"),
        };
        if head_tree_oid == Some(tree_oid) {
            return Ok(None);
        }

        let tree = repo.find_tree(tree_oid).context("find tree")?;
        let sig = repo_signature(&repo)?;

        let parents: Vec<git2::Commit> = match repo.head() {
            Ok(h) => match h.peel_to_commit() {
                Ok(c) => vec![c],
                Err(_) => Vec::new(),
            },
            Err(_) => Vec::new(),
        };
        let parent_refs: Vec<&git2::Commit> = parents.iter().collect();

        let oid = repo
            .commit(Some("HEAD"), &sig, &sig, message, &tree, &parent_refs)
            .context("git commit")?;

        let files = diff_files(&repo, &parents, &tree)?;
        let sha = oid.to_string();
        let short_sha = sha.chars().take(7).collect();
        Ok(Some(CommitOutcome {
            sha,
            short_sha,
            message: message.to_string(),
            files,
        }))
    }

    /// `git status --porcelain` reduced to a yes/no: is the tree dirty?
    /// "Dirty" includes any tracked change *and* any untracked file
    /// outside `.gitignore`.
    pub fn is_dirty(&self) -> Result<bool> {
        let repo = Repository::open(&self.root)
            .with_context(|| format!("open repo {}", self.root.display()))?;
        let mut opts = StatusOptions::new();
        opts.include_untracked(true);
        opts.include_ignored(false);
        opts.recurse_untracked_dirs(true);
        let statuses = repo.statuses(Some(&mut opts)).context("git status")?;
        Ok(!statuses.is_empty())
    }
}

/// Configure a workspace-local placeholder identity if neither the
/// repository nor any inherited config provides one. Without this,
/// `repo.commit` fails on a fresh machine with "config value 'user.name'
/// was not found".
fn ensure_identity(repo: &Repository) -> Result<()> {
    let cfg = repo.config().context("read config")?;
    let has_name = cfg.get_string("user.name").is_ok();
    let has_email = cfg.get_string("user.email").is_ok();
    if has_name && has_email {
        return Ok(());
    }
    // Set on the local repo only — never touch global config.
    let mut local = cfg
        .open_level(git2::ConfigLevel::Local)
        .context("open local config")?;
    if !has_name {
        local
            .set_str("user.name", PLACEHOLDER_NAME)
            .context("set local user.name")?;
    }
    if !has_email {
        local
            .set_str("user.email", PLACEHOLDER_EMAIL)
            .context("set local user.email")?;
    }
    Ok(())
}

/// Build the commit signature. Falls back to the placeholder when the
/// config we just ensured somehow doesn't resolve (rare; defensive).
fn repo_signature(repo: &Repository) -> Result<Signature<'static>> {
    match repo.signature() {
        Ok(s) => {
            // Detach lifetime by rebuilding from owned strings.
            let name = s.name().unwrap_or(PLACEHOLDER_NAME).to_string();
            let email = s.email().unwrap_or(PLACEHOLDER_EMAIL).to_string();
            Signature::now(&name, &email).context("build signature")
        }
        Err(_) => Signature::now(PLACEHOLDER_NAME, PLACEHOLDER_EMAIL).context("build signature"),
    }
}

/// Write a baseline `.gitignore` if the workspace has none. We never
/// modify an existing `.gitignore`.
fn ensure_gitignore(root: &Path) -> Result<()> {
    let path = root.join(".gitignore");
    if path.exists() {
        return Ok(());
    }
    std::fs::write(&path, DEFAULT_GITIGNORE)
        .with_context(|| format!("write {}", path.display()))?;
    info!(path = %path.display(), "wrote baseline .gitignore");
    Ok(())
}

/// Compute the list of files changed between the new tree and the
/// previous commit's tree (or the empty tree on initial commit).
fn diff_files(
    repo: &Repository,
    parents: &[git2::Commit<'_>],
    tree: &git2::Tree<'_>,
) -> Result<Vec<String>> {
    let parent_tree = match parents.first() {
        Some(c) => Some(c.tree().context("parent tree")?),
        None => None,
    };
    let diff = repo
        .diff_tree_to_tree(parent_tree.as_ref(), Some(tree), None)
        .context("diff trees")?;
    let mut files: Vec<String> = Vec::new();
    diff.foreach(
        &mut |delta, _| {
            let path = delta
                .new_file()
                .path()
                .or_else(|| delta.old_file().path())
                .map(|p| p.display().to_string());
            if let Some(p) = path {
                if !files.contains(&p) {
                    files.push(p);
                }
            }
            true
        },
        None,
        None,
        None,
    )
    .context("walk diff")?;
    // Suppress an unused-import warning when the build doesn't take this path.
    let _ = ObjectType::Any;
    Ok(files)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::time::{SystemTime, UNIX_EPOCH};

    static COUNTER: AtomicU64 = AtomicU64::new(0);

    fn tmp_dir() -> PathBuf {
        let pid = std::process::id();
        let n = COUNTER.fetch_add(1, Ordering::Relaxed);
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let p = std::env::temp_dir().join(format!("skope-git-{pid}-{nanos}-{n}"));
        fs::create_dir_all(&p).unwrap();
        p
    }

    struct Tmp(PathBuf);
    impl Drop for Tmp {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn ensure_creates_repo_and_gitignore() {
        let dir = Tmp(tmp_dir());
        let repo = GitRepo::new(dir.0.clone());
        repo.ensure().unwrap();
        assert!(dir.0.join(".git").exists(), ".git/ should be created");
        assert!(
            dir.0.join(".gitignore").exists(),
            ".gitignore should be created"
        );
        let body = fs::read_to_string(dir.0.join(".gitignore")).unwrap();
        assert!(body.contains(".skope/"));
        assert!(body.contains(".venv/"));
        assert!(body.contains(".pixi/"));
    }

    #[test]
    fn ensure_is_idempotent() {
        let dir = Tmp(tmp_dir());
        let repo = GitRepo::new(dir.0.clone());
        repo.ensure().unwrap();
        repo.ensure().unwrap();
        // Second call must not clobber an existing .gitignore.
        let custom = "# custom\nfoo/\n";
        fs::write(dir.0.join(".gitignore"), custom).unwrap();
        repo.ensure().unwrap();
        let body = fs::read_to_string(dir.0.join(".gitignore")).unwrap();
        assert_eq!(body, custom);
    }

    #[test]
    fn commit_empty_tree_returns_none() {
        let dir = Tmp(tmp_dir());
        let repo = GitRepo::new(dir.0.clone());
        repo.ensure().unwrap();
        // .gitignore was just written → first commit produces something.
        repo.commit_all("chore: initial").unwrap();
        // No further changes → second commit should be a no-op.
        let out = repo.commit_all("chore: no-op").unwrap();
        assert!(out.is_none(), "expected None on empty diff");
    }

    #[test]
    fn commit_records_files_and_sha() {
        let dir = Tmp(tmp_dir());
        let repo = GitRepo::new(dir.0.clone());
        repo.ensure().unwrap();
        // initial commit absorbs the .gitignore we just wrote
        let _ = repo.commit_all("chore: bootstrap").unwrap();
        fs::write(dir.0.join("hello.txt"), "hi\n").unwrap();
        let out = repo
            .commit_all("feat: add hello.txt")
            .unwrap()
            .expect("commit produced");
        assert_eq!(out.sha.len(), 40);
        assert_eq!(out.short_sha.len(), 7);
        assert!(out.files.iter().any(|f| f.ends_with("hello.txt")));
    }

    #[test]
    fn is_dirty_reflects_untracked_file() {
        let dir = Tmp(tmp_dir());
        let repo = GitRepo::new(dir.0.clone());
        repo.ensure().unwrap();
        let _ = repo.commit_all("chore: bootstrap").unwrap();
        assert!(!repo.is_dirty().unwrap(), "clean after commit");
        fs::write(dir.0.join("x.py"), "print('x')\n").unwrap();
        assert!(repo.is_dirty().unwrap(), "untracked file marks dirty");
    }

    #[test]
    fn commits_chain_with_previous_parent() {
        let dir = Tmp(tmp_dir());
        let repo = GitRepo::new(dir.0.clone());
        repo.ensure().unwrap();
        let first = repo
            .commit_all("chore: bootstrap")
            .unwrap()
            .expect("first commit");
        fs::write(dir.0.join("a.py"), "a\n").unwrap();
        let second = repo
            .commit_all("feat(01): add a")
            .unwrap()
            .expect("second commit");
        assert_ne!(first.sha, second.sha);

        // Use git2 directly to verify chain.
        let r = Repository::open(&dir.0).unwrap();
        let head = r.head().unwrap().peel_to_commit().unwrap();
        assert_eq!(head.id().to_string(), second.sha);
        let parent = head.parent(0).unwrap();
        assert_eq!(parent.id().to_string(), first.sha);
    }
}
