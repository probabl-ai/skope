//! Generic markdown-backed document store.
//!
//! Both the plan (`plan.md`, per session) and the backlog (`backlog.md`,
//! per workspace) are a single markdown file wrapped with the same
//! policy:
//! - lazy load (parse on first access; cached in-memory afterward),
//! - atomic write (`tempfile + rename`),
//! - mtime-based stale-read detection so external edits can't be
//!   silently clobbered.
//!
//! The document type plugs in via [`MarkdownDoc`]; `PlanStore` and
//! `BacklogStore` are thin aliases over [`MarkdownStore`].

use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::SystemTime;

use thiserror::Error;

/// A document that round-trips through a single markdown file. Parsing is
/// lenient: it never fails, instead accumulating `Warning`s the caller can
/// surface.
pub trait MarkdownDoc: Clone + Default {
    /// Non-fatal parse findings (e.g. a malformed step). Per-document so
    /// the wire protocol keeps its existing typed shapes.
    type Warning: Clone;

    /// Parse the file body into a document plus any warnings.
    fn parse(text: &str) -> (Self, Vec<Self::Warning>);

    /// Render the document back to canonical markdown.
    fn render(&self) -> String;

    /// Fallback file name used when building the temp-write path (only
    /// hit if the store path has no file name component).
    fn file_name() -> &'static str;
}

#[derive(Debug, Error)]
pub enum StoreError {
    #[error("store file IO failed: {0}")]
    Io(#[from] std::io::Error),
    #[error("file was modified externally; re-read before writing")]
    Stale,
}

pub struct MarkdownStore<D: MarkdownDoc> {
    path: PathBuf,
    state: Mutex<Option<Loaded<D>>>,
}

#[derive(Clone)]
struct Loaded<D: MarkdownDoc> {
    doc: D,
    warnings: Vec<D::Warning>,
    /// mtime observed at load/save time. `None` means the file did not
    /// exist (no document yet).
    mtime: Option<SystemTime>,
}

impl<D: MarkdownDoc> MarkdownStore<D> {
    pub fn at(path: PathBuf) -> Self {
        Self {
            path,
            state: Mutex::new(None),
        }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Returns `true` if the backing file exists on disk right now.
    pub fn exists(&self) -> bool {
        self.path.exists()
    }

    /// Read the document from disk (or return an empty one if the file
    /// does not exist). Caches the result.
    pub fn load(&self) -> Result<(D, Vec<D::Warning>), StoreError> {
        let mut state = self.lock();
        let (doc, warnings, mtime) = match fs::read_to_string(&self.path) {
            Ok(s) => {
                let (doc, warnings) = D::parse(&s);
                (doc, warnings, self.disk_mtime())
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => (D::default(), Vec::new(), None),
            Err(e) => return Err(StoreError::Io(e)),
        };
        *state = Some(Loaded {
            doc: doc.clone(),
            warnings: warnings.clone(),
            mtime,
        });
        Ok((doc, warnings))
    }

    /// Current cached document + warnings. Loads from disk on first access.
    pub fn current(&self) -> Result<(D, Vec<D::Warning>), StoreError> {
        if let Some(l) = self.lock().as_ref() {
            return Ok((l.doc.clone(), l.warnings.clone()));
        }
        self.load()
    }

    /// Atomically write `doc` to disk. Errors with [`StoreError::Stale`]
    /// if the file's mtime advanced past what we last observed (someone —
    /// probably a human editor — saved their own changes since we read).
    ///
    /// The mtime is checked *immediately before* the final rename so the
    /// window in which an external write can land unnoticed is as narrow
    /// as possible.
    pub fn save(&self, doc: &D) -> Result<(), StoreError> {
        let mut state = self.lock();
        let observed = state.as_ref().and_then(|l| l.mtime);
        // Cheap up-front check so we don't bother serializing+writing a
        // temp file if we already know we'll have to bail.
        check_not_stale(observed, self.disk_mtime())?;
        let body = doc.render();
        let tmp = self.prepare_tmp_path();
        if let Some(parent) = self.path.parent() {
            fs::create_dir_all(parent)?;
        }
        {
            let mut f = fs::File::create(&tmp)?;
            f.write_all(body.as_bytes())?;
            f.sync_all()?;
        }
        // Re-stat right before the rename to close the TOCTOU window.
        if let Err(e) = check_not_stale(observed, self.disk_mtime()) {
            let _ = fs::remove_file(&tmp);
            return Err(e);
        }
        fs::rename(&tmp, &self.path)?;
        *state = Some(Loaded {
            doc: doc.clone(),
            warnings: Vec::new(),
            mtime: self.disk_mtime(),
        });
        Ok(())
    }

    /// Atomically write raw markdown, re-parse it, and refresh the cache +
    /// observed mtime. Used when a user edits the file through the
    /// approval UI: the markdown is the source of truth, so the stale-read
    /// guard is intentionally skipped (the user is the one writing).
    pub fn save_markdown(&self, markdown: &str) -> Result<(D, Vec<D::Warning>), StoreError> {
        let mut state = self.lock();
        self.write_atomic(markdown)?;
        let (doc, warnings) = D::parse(markdown);
        *state = Some(Loaded {
            doc: doc.clone(),
            warnings: warnings.clone(),
            mtime: self.disk_mtime(),
        });
        Ok((doc, warnings))
    }

    /// Forget the cached document; the next `current()` reloads from disk.
    /// Used after the agent observes an externally-edited file.
    pub fn invalidate(&self) {
        *self.lock() = None;
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Option<Loaded<D>>> {
        self.state.lock().unwrap_or_else(|p| p.into_inner())
    }

    fn disk_mtime(&self) -> Option<SystemTime> {
        fs::metadata(&self.path)
            .ok()
            .and_then(|m| m.modified().ok())
    }

    fn write_atomic(&self, body: &str) -> Result<(), StoreError> {
        if let Some(parent) = self.path.parent() {
            fs::create_dir_all(parent)?;
        }
        let tmp = self.prepare_tmp_path();
        {
            let mut f = fs::File::create(&tmp)?;
            f.write_all(body.as_bytes())?;
            f.sync_all()?;
        }
        fs::rename(&tmp, &self.path)?;
        Ok(())
    }

    fn prepare_tmp_path(&self) -> PathBuf {
        let file_name = self
            .path
            .file_name()
            .map(|f| f.to_string_lossy().into_owned())
            .unwrap_or_else(|| D::file_name().to_string());
        let mut tmp = self.path.clone();
        tmp.set_file_name(format!(".{file_name}.tmp"));
        tmp
    }
}

fn check_not_stale(
    observed: Option<SystemTime>,
    now: Option<SystemTime>,
) -> Result<(), StoreError> {
    match (observed, now) {
        (Some(seen), Some(now)) if now > seen => Err(StoreError::Stale),
        (None, Some(_)) => Err(StoreError::Stale),
        _ => Ok(()),
    }
}
