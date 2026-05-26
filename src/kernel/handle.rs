//! Async owner of a running Python kernel.
//!
//! `KernelHandle::start`/`start_in` spawn the subprocess and two driver tasks:
//! - **stdin writer**: pulls `KernelCommand`s off an mpsc and writes them
//!   as JSON lines to the child's stdin.
//! - **stdout reader**: reads lines from the child's stdout, parses each
//!   as a `KernelEnvelope`, and publishes them on a broadcast channel.
//!
//! Callers consume envelopes by subscribing to the broadcast. The handle
//! waits for the initial `Ready` envelope before returning (bounded by
//! `READY_TIMEOUT`).

use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{anyhow, Context, Result};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::Child;
use tokio::sync::{broadcast, mpsc, Mutex};
use tokio::task::JoinHandle;
use tracing::{debug, info, info_span, warn, Instrument};

use crate::kernel::process::{self, PythonPath};
use crate::kernel::proto::{KernelCommand, KernelEnvelope};

const COMMAND_QUEUE: usize = 64;
const ENVELOPE_CAPACITY: usize = 1024;
const READY_TIMEOUT: Duration = Duration::from_secs(5);

#[derive(Clone)]
pub struct KernelHandle {
    inner: Arc<Inner>,
}

struct Inner {
    pid: u32,
    cmd_tx: mpsc::Sender<KernelCommand>,
    envelopes: broadcast::Sender<KernelEnvelope>,
    child: Mutex<Option<Child>>,
    drivers: Mutex<Vec<JoinHandle<()>>>,
}

impl KernelHandle {
    /// Spawn the kernel and wait for its first `Ready` envelope.
    ///
    /// Pass the workspace root via `start_in` so the kernel inherits a
    /// `PYTHONPATH` rooted at `<workspace>/src`. The path is included
    /// regardless of whether the directory exists at spawn time; the
    /// bootstrap re-checks the import cache before every cell, so
    /// packages created mid-session are importable on the next cell.
    /// `start` is a thin convenience for tests and tools that don't
    /// care about workspace-rooted imports.
    pub async fn start(python: PythonPath) -> Result<Self> {
        Self::start_in(python, None).await
    }

    /// Like `start`, but takes the workspace root to seed `PYTHONPATH`.
    pub async fn start_in(python: PythonPath, workspace_root: Option<&Path>) -> Result<Self> {
        let mut child = process::spawn(&python, workspace_root).context("spawn python")?;
        let pid = child.id().context("child has no pid")?;
        let stdin = child
            .stdin
            .take()
            .ok_or_else(|| anyhow!("no child stdin"))?;
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| anyhow!("no child stdout"))?;
        let stderr = child
            .stderr
            .take()
            .ok_or_else(|| anyhow!("no child stderr"))?;

        let (cmd_tx, cmd_rx) = mpsc::channel::<KernelCommand>(COMMAND_QUEUE);
        let (env_tx, _) = broadcast::channel::<KernelEnvelope>(ENVELOPE_CAPACITY);

        // Subscribe BEFORE the stdout reader can publish, so we don't miss
        // the kernel's `ready` envelope due to a race.
        let mut sub = env_tx.subscribe();

        let mut drivers = Vec::new();
        let writer_span = info_span!("kernel.stdin", pid = pid);
        drivers.push(tokio::spawn(
            stdin_driver(stdin, cmd_rx).instrument(writer_span),
        ));
        let reader_span = info_span!("kernel.stdout", pid = pid);
        drivers.push(tokio::spawn(
            stdout_driver(stdout, env_tx.clone()).instrument(reader_span),
        ));
        let stderr_span = info_span!("kernel.stderr", pid = pid);
        drivers.push(tokio::spawn(stderr_driver(stderr).instrument(stderr_span)));

        // Wait for ready.
        let ready = tokio::time::timeout(READY_TIMEOUT, async {
            loop {
                match sub.recv().await {
                    Ok(KernelEnvelope::Ready { python, platform }) => {
                        return Ok((python, platform))
                    }
                    Ok(other) => {
                        debug!(?other, "pre-ready envelope; ignoring");
                    }
                    Err(broadcast::error::RecvError::Lagged(_)) => continue,
                    Err(broadcast::error::RecvError::Closed) => {
                        return Err(anyhow!("kernel exited before becoming ready"));
                    }
                }
            }
        })
        .await
        .map_err(|_| anyhow!("kernel did not become ready in {:?}", READY_TIMEOUT))??;

        info!(pid, py = %ready.0, platform = %ready.1, "kernel ready");

        Ok(Self {
            inner: Arc::new(Inner {
                pid,
                cmd_tx,
                envelopes: env_tx,
                child: Mutex::new(Some(child)),
                drivers: Mutex::new(drivers),
            }),
        })
    }

    pub fn pid(&self) -> u32 {
        self.inner.pid
    }

    pub fn subscribe(&self) -> broadcast::Receiver<KernelEnvelope> {
        self.inner.envelopes.subscribe()
    }

    pub async fn send(&self, cmd: KernelCommand) -> Result<()> {
        self.inner
            .cmd_tx
            .send(cmd)
            .await
            .map_err(|_| anyhow!("kernel command channel closed"))
    }

    /// Send SIGINT to the running kernel (used to cancel a cell).
    pub fn interrupt(&self) -> Result<()> {
        // SAFETY: kill is a standard POSIX call with no side effects beyond
        // signal delivery. Always safe.
        let rc = unsafe { libc::kill(self.inner.pid as libc::pid_t, libc::SIGINT) };
        if rc != 0 {
            return Err(anyhow::anyhow!(
                "kill SIGINT failed: {}",
                std::io::Error::last_os_error()
            ));
        }
        Ok(())
    }

    /// Cooperative shutdown: send `shutdown`, wait briefly for exit, then
    /// SIGTERM, then SIGKILL.
    pub async fn shutdown(&self) -> Result<()> {
        // Best-effort graceful command (channel may already be closed).
        let _ = self.inner.cmd_tx.send(KernelCommand::Shutdown).await;

        let mut guard = self.inner.child.lock().await;
        if let Some(mut child) = guard.take() {
            match tokio::time::timeout(Duration::from_secs(2), child.wait()).await {
                Ok(Ok(status)) => {
                    debug!(?status, "kernel exited gracefully");
                }
                _ => {
                    warn!("kernel did not exit; sending SIGTERM");
                    if let Some(pid) = child.id() {
                        // SAFETY: see `interrupt`.
                        unsafe { libc::kill(pid as libc::pid_t, libc::SIGTERM) };
                    }
                    if tokio::time::timeout(Duration::from_secs(1), child.wait())
                        .await
                        .is_err()
                    {
                        warn!("kernel still running; SIGKILL");
                        let _ = child.kill().await;
                    }
                }
            }
        }
        // Drivers will end naturally when stdin/stdout close; await them.
        let mut drivers = self.inner.drivers.lock().await;
        for d in drivers.drain(..) {
            let _ = d.await;
        }
        Ok(())
    }
}

async fn stdin_driver(
    mut stdin: tokio::process::ChildStdin,
    mut cmd_rx: mpsc::Receiver<KernelCommand>,
) {
    while let Some(cmd) = cmd_rx.recv().await {
        let is_shutdown = matches!(cmd, KernelCommand::Shutdown);
        let mut line = match serde_json::to_string(&cmd) {
            Ok(s) => s,
            Err(e) => {
                warn!(error = %e, "serialize command failed");
                continue;
            }
        };
        line.push('\n');
        if let Err(e) = stdin.write_all(line.as_bytes()).await {
            warn!(error = %e, "kernel stdin write failed");
            break;
        }
        if let Err(e) = stdin.flush().await {
            warn!(error = %e, "kernel stdin flush failed");
            break;
        }
        if is_shutdown {
            break;
        }
    }
    let _ = stdin.shutdown().await;
}

async fn stdout_driver(
    stdout: tokio::process::ChildStdout,
    out: broadcast::Sender<KernelEnvelope>,
) {
    let mut lines = BufReader::new(stdout).lines();
    loop {
        match lines.next_line().await {
            Ok(Some(line)) => {
                let trimmed = line.trim();
                if trimmed.is_empty() {
                    continue;
                }
                match serde_json::from_str::<KernelEnvelope>(trimmed) {
                    Ok(ev) => {
                        let _ = out.send(ev);
                    }
                    Err(e) => {
                        warn!(error = %e, line = %trimmed, "kernel emitted unparseable envelope");
                        let _ = out.send(KernelEnvelope::Diagnostic {
                            message: format!("unparseable envelope: {e}"),
                        });
                    }
                }
            }
            Ok(None) => {
                debug!("kernel stdout EOF");
                break;
            }
            Err(e) => {
                warn!(error = %e, "kernel stdout read failed");
                break;
            }
        }
    }
}

async fn stderr_driver(stderr: tokio::process::ChildStderr) {
    let mut lines = BufReader::new(stderr).lines();
    while let Ok(Some(line)) = lines.next_line().await {
        if !line.trim().is_empty() {
            debug!(target: "skope::kernel::py_stderr", "{line}");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::kernel::process::find_python;

    fn maybe_python() -> Option<PythonPath> {
        find_python().ok()
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn kernel_boots_and_returns_one_plus_one() {
        let Some(python) = maybe_python() else {
            eprintln!("skip: python3/python not found on PATH");
            return;
        };
        let kernel = KernelHandle::start(python).await.expect("kernel start");
        let mut sub = kernel.subscribe();
        kernel
            .send(KernelCommand::Run {
                cell_id: "c1".into(),
                code: "1 + 1".into(),
            })
            .await
            .unwrap();

        let mut saw_return = false;
        loop {
            let ev = tokio::time::timeout(Duration::from_secs(5), sub.recv())
                .await
                .expect("envelope timeout")
                .expect("envelope recv");
            match ev {
                KernelEnvelope::Return { result, .. } => {
                    assert_eq!(result.preview.as_deref(), Some("2"));
                    saw_return = true;
                }
                KernelEnvelope::Done { status, .. } => {
                    assert!(matches!(status, crate::kernel::proto::CellStatusWire::Ok));
                    break;
                }
                _ => {}
            }
        }
        assert!(saw_return);
        kernel.shutdown().await.unwrap();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn kernel_captures_stdout_and_persists_state() {
        let Some(python) = maybe_python() else {
            eprintln!("skip: python3/python not found on PATH");
            return;
        };
        let kernel = KernelHandle::start(python).await.unwrap();
        let mut sub = kernel.subscribe();

        kernel
            .send(KernelCommand::Run {
                cell_id: "c1".into(),
                code: "print('hi'); x = 41".into(),
            })
            .await
            .unwrap();
        let mut saw_stdout = false;
        loop {
            let ev = tokio::time::timeout(Duration::from_secs(5), sub.recv())
                .await
                .unwrap()
                .unwrap();
            match ev {
                KernelEnvelope::Stdout { data, .. } if data.contains("hi") => saw_stdout = true,
                KernelEnvelope::Done { .. } => break,
                _ => {}
            }
        }
        assert!(saw_stdout);

        // State persisted across cells.
        kernel
            .send(KernelCommand::Run {
                cell_id: "c2".into(),
                code: "x + 1".into(),
            })
            .await
            .unwrap();
        let mut got = None;
        loop {
            let ev = tokio::time::timeout(Duration::from_secs(5), sub.recv())
                .await
                .unwrap()
                .unwrap();
            match ev {
                KernelEnvelope::Return { result, .. } => got = result.preview.clone(),
                KernelEnvelope::Done { .. } => break,
                _ => {}
            }
        }
        assert_eq!(got.as_deref(), Some("42"));
        kernel.shutdown().await.unwrap();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn kernel_reports_error_on_exception() {
        let Some(python) = maybe_python() else {
            return;
        };
        let kernel = KernelHandle::start(python).await.unwrap();
        let mut sub = kernel.subscribe();
        kernel
            .send(KernelCommand::Run {
                cell_id: "c1".into(),
                code: "1/0".into(),
            })
            .await
            .unwrap();
        let mut saw_err = false;
        let final_status = loop {
            let ev = tokio::time::timeout(Duration::from_secs(5), sub.recv())
                .await
                .unwrap()
                .unwrap();
            match ev {
                KernelEnvelope::Error { data, .. } if data.contains("ZeroDivisionError") => {
                    saw_err = true;
                }
                KernelEnvelope::Done { status, .. } => break status,
                _ => {}
            }
        };
        assert!(saw_err);
        assert!(matches!(
            final_status,
            crate::kernel::proto::CellStatusWire::Error
        ));
        kernel.shutdown().await.unwrap();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn kernel_imports_from_workspace_src_without_sys_path_boilerplate() {
        let Some(python) = maybe_python() else {
            eprintln!("skip: python3/python not found on PATH");
            return;
        };
        // Build a workspace with src/spaceship/__init__.py exposing a
        // sentinel value. The kernel must be able to `from spaceship
        // import GREETING` without any sys.path manipulation.
        let mut root = std::env::temp_dir();
        root.push(format!("skope-kernel-pp-{}", ulid::Ulid::new()));
        std::fs::create_dir_all(root.join("src/spaceship")).unwrap();
        std::fs::write(
            root.join("src/spaceship/__init__.py"),
            "GREETING = 'hello from src'\n",
        )
        .unwrap();

        let kernel = KernelHandle::start_in(python, Some(root.as_path()))
            .await
            .unwrap();
        let mut sub = kernel.subscribe();
        kernel
            .send(KernelCommand::Run {
                cell_id: "c1".into(),
                code: "from spaceship import GREETING\nGREETING".into(),
            })
            .await
            .unwrap();

        let mut got = None;
        let final_status = loop {
            let ev = tokio::time::timeout(Duration::from_secs(5), sub.recv())
                .await
                .unwrap()
                .unwrap();
            match ev {
                KernelEnvelope::Return { result, .. } => got = result.preview.clone(),
                KernelEnvelope::Done { status, .. } => break status,
                _ => {}
            }
        };
        assert!(matches!(
            final_status,
            crate::kernel::proto::CellStatusWire::Ok
        ));
        assert_eq!(got.as_deref(), Some("'hello from src'"));
        kernel.shutdown().await.unwrap();
        std::fs::remove_dir_all(&root).ok();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn kernel_imports_package_created_after_start() {
        // Regression for sessions like 2026-05-26-224033-bright-lark:
        // the agent starts the kernel against a workspace with no `src/`,
        // then later creates `src/<pkg>/__init__.py` and expects to be
        // able to import it from a subsequent cell. Without the bootstrap
        // sys.path insert + importlib.invalidate_caches() at the top of
        // every cell, the second cell raises ModuleNotFoundError.
        let Some(python) = maybe_python() else {
            eprintln!("skip: python3/python not found on PATH");
            return;
        };
        let mut root = std::env::temp_dir();
        root.push(format!("skope-kernel-pp-late-{}", ulid::Ulid::new()));
        std::fs::create_dir_all(&root).unwrap();
        // Crucially: no src/ at this point.
        assert!(!root.join("src").exists());

        let kernel = KernelHandle::start_in(python, Some(root.as_path()))
            .await
            .unwrap();
        let mut sub = kernel.subscribe();

        // Cell 1: create the package on disk from inside the kernel.
        let pkg_dir = root.join("src/latepkg");
        let mk = format!(
            "import os\nos.makedirs({dir:?}, exist_ok=True)\nopen({init:?}, 'w').write(\"VALUE = 'late'\\n\")",
            dir = pkg_dir.to_string_lossy(),
            init = pkg_dir.join("__init__.py").to_string_lossy(),
        );
        kernel
            .send(KernelCommand::Run {
                cell_id: "c1".into(),
                code: mk,
            })
            .await
            .unwrap();
        loop {
            let ev = tokio::time::timeout(Duration::from_secs(5), sub.recv())
                .await
                .unwrap()
                .unwrap();
            if let KernelEnvelope::Done { status, .. } = ev {
                assert!(matches!(status, crate::kernel::proto::CellStatusWire::Ok));
                break;
            }
        }

        // Cell 2: import the freshly created package — no sys.path
        // boilerplate, no manual importlib.invalidate_caches.
        kernel
            .send(KernelCommand::Run {
                cell_id: "c2".into(),
                code: "from latepkg import VALUE\nVALUE".into(),
            })
            .await
            .unwrap();
        let mut got = None;
        let final_status = loop {
            let ev = tokio::time::timeout(Duration::from_secs(5), sub.recv())
                .await
                .unwrap()
                .unwrap();
            match ev {
                KernelEnvelope::Return { result, .. } => got = result.preview.clone(),
                KernelEnvelope::Done { status, .. } => break status,
                _ => {}
            }
        };
        assert!(
            matches!(final_status, crate::kernel::proto::CellStatusWire::Ok),
            "expected Ok status, got {final_status:?}"
        );
        assert_eq!(got.as_deref(), Some("'late'"));
        kernel.shutdown().await.unwrap();
        std::fs::remove_dir_all(&root).ok();
    }
}
