//! Shared in-memory state for the running session.
//!
//! `SessionHandle` is the single object the WS loop, ops dispatcher, and
//! (eventually) the kernel use to interact with notebook state. It owns the
//! JSONL writer behind a mutex and the broadcast channel that fans entries
//! out to subscribers.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::Result;
use tokio::sync::{broadcast, Mutex};
use tracing::warn;

use crate::fs::notebook::{read_all, Entry, EntryKind, NotebookWriter};
use crate::fs::session::{SessionId, WorkspacePaths};

const BROADCAST_CAPACITY: usize = 1024;

#[derive(Clone)]
pub struct SessionHandle {
    inner: Arc<Inner>,
}

struct Inner {
    session: SessionId,
    notebook_path: PathBuf,
    writer: Mutex<NotebookWriter>,
    broadcast: broadcast::Sender<Entry>,
    started_at: Instant,
    next_client_id: AtomicU64,
}

impl SessionHandle {
    pub fn new(workspace: WorkspacePaths, session: SessionId) -> Result<Self> {
        let notebook_path = workspace.notebook_file(&session);
        let writer = NotebookWriter::for_session(&workspace, &session)?;
        let (tx, _rx) = broadcast::channel::<Entry>(BROADCAST_CAPACITY);
        Ok(Self {
            inner: Arc::new(Inner {
                session,
                notebook_path,
                writer: Mutex::new(writer),
                broadcast: tx,
                started_at: Instant::now(),
                next_client_id: AtomicU64::new(0),
            }),
        })
    }

    pub fn session_id(&self) -> &SessionId {
        &self.inner.session
    }

    pub fn notebook_path(&self) -> &Path {
        &self.inner.notebook_path
    }

    pub fn uptime(&self) -> Duration {
        self.inner.started_at.elapsed()
    }

    pub fn client_count(&self) -> usize {
        self.inner.broadcast.receiver_count()
    }

    pub fn next_client_id(&self) -> u64 {
        self.inner.next_client_id.fetch_add(1, Ordering::Relaxed)
    }

    /// Append an entry: write to JSONL under the mutex, then broadcast.
    pub async fn append(&self, kind: EntryKind) -> Result<Entry> {
        let entry = Entry::new(kind)?;
        {
            let writer = self.inner.writer.lock().await;
            writer.append(&entry)?;
        }
        // Best-effort: the channel may have no receivers, that's fine.
        let _ = self.inner.broadcast.send(entry.clone());
        Ok(entry)
    }

    /// Read the notebook from disk. Returns an empty vec on error (logged).
    pub fn read_all(&self) -> Vec<Entry> {
        read_all(&self.inner.notebook_path).unwrap_or_else(|e| {
            warn!(error = %e, "read notebook failed; treating as empty");
            Vec::new()
        })
    }

    /// Subscribe to future entries. Existing entries are not replayed; the
    /// caller is expected to read them via `read_all` for replay.
    pub fn subscribe(&self) -> broadcast::Receiver<Entry> {
        self.inner.broadcast.subscribe()
    }
}
