//! Async supervisor for a single running Python script.
//!
//! `ScriptHandle::spawn` forks the child, emits a `Started` envelope on
//! a broadcast channel (whose receiver it returns, created before the
//! first send so no envelope can be missed), and launches three driver
//! tasks:
//!
//! - **stdout reader**: forwards arbitrary-size byte chunks from the
//!   child's stdout as `ScriptEnvelope::Stdout`.
//! - **stderr reader**: same, but `ScriptEnvelope::Stderr`.
//! - **wait driver**: blocks on `child.wait()`, then emits the terminal
//!   `Done` envelope with status + exit code + wall-clock duration, and
//!   closes the broadcast.
//!
//! Unlike `KernelHandle`, the readers do not split on newlines or strip
//! barriers — there is no cell attribution to do, and tiny line-by-line
//! envelopes would defeat the live coalescer the session loop wires up
//! around the broadcast.

use std::path::{Path, PathBuf};
use std::process::ExitStatus;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{anyhow, Context, Result};
use tokio::io::AsyncReadExt;
use tokio::process::Child;
use tokio::sync::{broadcast, Mutex};
use tokio::task::JoinHandle;
use tracing::{debug, info_span, warn, Instrument};
use ulid::Ulid;

use crate::kernel::process::PythonPath;
use crate::scripts::process::spawn_script;
use crate::scripts::proto::{ScriptEnvelope, ScriptStatusWire};

const ENVELOPE_CAPACITY: usize = 1024;
/// Max bytes read from stdout/stderr per `read` call. The session-level
/// `LiveCoalescer` re-batches these chunks before broadcast.
const READ_BUF_BYTES: usize = 8 * 1024;
/// Per-step grace at each escalation level of `shutdown`.
const SHUTDOWN_GRACE: Duration = Duration::from_secs(2);

#[derive(Clone)]
pub struct ScriptHandle {
    inner: Arc<Inner>,
}

struct Inner {
    script_id: String,
    pid: u32,
    cancelled: Arc<AtomicBool>,
    tree: crate::platform::ProcessTree,
    drivers: Mutex<Vec<JoinHandle<()>>>,
}

impl ScriptHandle {
    /// Spawn `script` under `workspace_root` and return a handle plus a
    /// receiver whose stream yields a [`ScriptEnvelope::Started`]
    /// immediately followed by interleaved `Stdout` / `Stderr` chunks,
    /// terminated by a single [`ScriptEnvelope::Done`].
    ///
    /// The receiver is created before any envelope is sent, so the
    /// caller cannot miss early output (or `Done`) from a fast script.
    pub async fn spawn(
        python: &PythonPath,
        workspace_root: &Path,
        script: PathBuf,
        args: Vec<String>,
    ) -> Result<(Self, broadcast::Receiver<ScriptEnvelope>)> {
        let script_id = Ulid::new().to_string();
        let spawned =
            spawn_script(python, workspace_root, &script, &args).context("spawn script")?;
        let mut child = spawned.child;
        let pid = spawned.tree.pid();
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| anyhow!("script has no stdout"))?;
        let stderr = child
            .stderr
            .take()
            .ok_or_else(|| anyhow!("script has no stderr"))?;

        let (env_tx, env_rx) = broadcast::channel::<ScriptEnvelope>(ENVELOPE_CAPACITY);

        // Surface Started before any stdout/stderr can arrive. The
        // session loop's BoundedAccumulator + LiveCoalescer don't care
        // about ordering vs. data, but downstream UI does. `env_rx`
        // already exists, so this send is never dropped.
        let _ = env_tx.send(ScriptEnvelope::Started {
            script_id: script_id.clone(),
            pid,
            path: script.clone(),
            args: args.clone(),
        });

        let started_at = Instant::now();
        let child_slot = Arc::new(Mutex::new(Some(child)));
        let cancelled = Arc::new(AtomicBool::new(false));

        let mut drivers = Vec::new();
        let span = info_span!("script.stdout", script_id = %script_id);
        drivers.push(tokio::spawn(
            stream_driver(
                stdout,
                env_tx.clone(),
                script_id.clone(),
                StreamKind::Stdout,
            )
            .instrument(span),
        ));
        let span = info_span!("script.stderr", script_id = %script_id);
        drivers.push(tokio::spawn(
            stream_driver(
                stderr,
                env_tx.clone(),
                script_id.clone(),
                StreamKind::Stderr,
            )
            .instrument(span),
        ));
        let span = info_span!("script.wait", script_id = %script_id);
        drivers.push(tokio::spawn(
            wait_driver(
                child_slot,
                env_tx.clone(),
                script_id.clone(),
                started_at,
                cancelled.clone(),
            )
            .instrument(span),
        ));

        Ok((
            Self {
                inner: Arc::new(Inner {
                    script_id,
                    pid,
                    cancelled,
                    tree: spawned.tree,
                    drivers: Mutex::new(drivers),
                }),
            },
            env_rx,
        ))
    }

    pub fn script_id(&self) -> &str {
        &self.inner.script_id
    }

    pub fn pid(&self) -> u32 {
        self.inner.pid
    }

    /// Best-effort interrupt of the child's process group. Succeeds even
    /// if the child already exited.
    pub fn interrupt(&self) {
        self.inner.cancelled.store(true, Ordering::Release);
        let _ = self.inner.tree.interrupt();
    }

    /// Cooperative shutdown of the child's process group. On unix:
    /// SIGINT → 2 s grace → SIGTERM → 2 s grace → SIGKILL. On Windows
    /// there is no graceful SIGTERM tier, so `terminate`/`kill` both map
    /// to `TerminateProcess`; the escalation still gives the child a
    /// CTRL_BREAK grace window first. Idempotent.
    ///
    /// Does not block on the readers; their EOFs will follow naturally
    /// from the child closing its end of the pipes. The owning
    /// session-loop driver should drain the broadcast until it sees
    /// `Done`.
    pub async fn shutdown(&self) -> Result<()> {
        let pid = self.inner.pid;
        // Interrupt (SIGINT / CTRL_BREAK).
        self.inner.cancelled.store(true, Ordering::Release);
        if let Err(error) = self.inner.tree.interrupt() {
            debug!(pid, %error, "script interrupt failed");
        }
        if wait_for_exit(self, SHUTDOWN_GRACE).await {
            return Ok(());
        }
        // Terminate (SIGTERM / TerminateProcess).
        warn!(pid, "script did not exit on interrupt; terminating");
        if let Err(error) = self.inner.tree.terminate() {
            debug!(pid, %error, "script terminate failed");
        }
        if wait_for_exit(self, SHUTDOWN_GRACE).await {
            return Ok(());
        }
        // Force kill (SIGKILL / TerminateProcess).
        warn!(pid, "script still running; force killing");
        self.inner.tree.kill().context("kill script tree")?;
        Ok(())
    }

    /// Await any remaining driver tasks. Caller should ensure the child
    /// has exited (e.g. via `shutdown` or by observing the `Done`
    /// envelope) before invoking.
    pub async fn join(&self) {
        if self.inner.tree.is_alive() {
            let _ = self.inner.tree.kill();
        }
        let mut drivers = self.inner.drivers.lock().await;
        for d in drivers.drain(..) {
            let _ = d.await;
        }
        self.inner.tree.disarm();
    }
}

#[derive(Clone, Copy)]
enum StreamKind {
    Stdout,
    Stderr,
}

async fn stream_driver<R>(
    mut reader: R,
    out: broadcast::Sender<ScriptEnvelope>,
    script_id: String,
    kind: StreamKind,
) where
    R: tokio::io::AsyncRead + Unpin,
{
    let mut buf = vec![0u8; READ_BUF_BYTES];
    loop {
        match reader.read(&mut buf).await {
            Ok(0) => {
                debug!(stream = kind_label(kind), "script EOF");
                return;
            }
            Ok(n) => {
                // `from_utf8_lossy` allocates only when the chunk is not
                // valid UTF-8 (rare for typical script output).
                let data = String::from_utf8_lossy(&buf[..n]).into_owned();
                let env = match kind {
                    StreamKind::Stdout => ScriptEnvelope::Stdout {
                        script_id: script_id.clone(),
                        data,
                    },
                    StreamKind::Stderr => ScriptEnvelope::Stderr {
                        script_id: script_id.clone(),
                        data,
                    },
                };
                let _ = out.send(env);
            }
            Err(e) => {
                warn!(error = %e, "script read failed");
                return;
            }
        }
    }
}

fn kind_label(k: StreamKind) -> &'static str {
    match k {
        StreamKind::Stdout => "stdout",
        StreamKind::Stderr => "stderr",
    }
}

async fn wait_driver(
    child: Arc<Mutex<Option<Child>>>,
    out: broadcast::Sender<ScriptEnvelope>,
    script_id: String,
    started_at: Instant,
    cancelled: Arc<AtomicBool>,
) {
    let status: Option<ExitStatus> = {
        let mut guard = child.lock().await;
        match guard.as_mut() {
            Some(c) => match c.wait().await {
                Ok(s) => Some(s),
                Err(e) => {
                    warn!(error = %e, "script wait() failed");
                    None
                }
            },
            None => None,
        }
    };
    let duration_ms = started_at.elapsed().as_millis() as u64;
    let (status_wire, exit_code) = classify_status(status, cancelled.load(Ordering::Acquire));
    let _ = out.send(ScriptEnvelope::Done {
        script_id,
        status: status_wire,
        exit_code,
        duration_ms,
    });
    // Drop the child handle (the broadcast is now terminal); readers
    // will end on EOF.
    let _ = child.lock().await.take();
}

fn classify_status(status: Option<ExitStatus>, cancelled: bool) -> (ScriptStatusWire, Option<i32>) {
    if cancelled {
        return (ScriptStatusWire::Aborted, None);
    }
    match status {
        Some(s) => {
            if let Some(code) = s.code() {
                if code == 0 {
                    (ScriptStatusWire::Ok, Some(code))
                } else {
                    (ScriptStatusWire::Error, Some(code))
                }
            } else {
                // Killed by signal — could be SIGINT/SIGTERM/SIGKILL
                // from our shutdown escalation, or a self-induced abort.
                // We map all signal exits to `Aborted`; the session loop
                // can override this to `TimedOut` when it knows the
                // deadline fired (see `SessionHandle::script_run`).
                (ScriptStatusWire::Aborted, None)
            }
        }
        None => (ScriptStatusWire::Aborted, None),
    }
}

/// Poll `pid` every 50 ms up to `grace` for exit. Returns true if the
/// process has gone.
async fn wait_for_exit(handle: &ScriptHandle, grace: Duration) -> bool {
    let deadline = Instant::now() + grace;
    loop {
        if !handle.inner.tree.is_alive() {
            return true;
        }
        if Instant::now() >= deadline {
            return false;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::kernel::process::find_python;

    fn maybe_python() -> Option<PythonPath> {
        find_python().ok()
    }

    fn write_script(dir: &Path, name: &str, body: &str) -> PathBuf {
        let p = dir.join(name);
        std::fs::write(&p, body).unwrap();
        p
    }

    fn tmp_workspace() -> PathBuf {
        let mut p = std::env::temp_dir();
        p.push(format!("skope-scripts-{}", Ulid::new()));
        std::fs::create_dir_all(&p).unwrap();
        p
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn script_runs_to_completion_with_stdout_and_exit_zero() {
        let Some(python) = maybe_python() else {
            eprintln!("skip: python3/python not found on PATH");
            return;
        };
        let ws = tmp_workspace();
        let script = write_script(&ws, "hello.py", "print('hi')\n");
        let (handle, mut sub) = ScriptHandle::spawn(&python, &ws, script.clone(), Vec::new())
            .await
            .unwrap();

        let mut saw_stdout = false;
        let (final_status, final_code) = loop {
            let ev = tokio::time::timeout(Duration::from_secs(5), sub.recv())
                .await
                .unwrap()
                .unwrap();
            match ev {
                ScriptEnvelope::Stdout { data, .. } if data.contains("hi") => {
                    saw_stdout = true;
                }
                ScriptEnvelope::Done {
                    status, exit_code, ..
                } => break (status, exit_code),
                _ => {}
            }
        };
        handle.join().await;
        assert!(saw_stdout);
        assert_eq!(final_status, ScriptStatusWire::Ok);
        assert_eq!(final_code, Some(0));
        std::fs::remove_dir_all(&ws).ok();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn started_is_the_first_envelope_even_for_a_fast_script() {
        let Some(python) = maybe_python() else {
            return;
        };
        let ws = tmp_workspace();
        let script = write_script(&ws, "fast.py", "print('x')\n");
        let (handle, mut sub) = ScriptHandle::spawn(&python, &ws, script, Vec::new())
            .await
            .unwrap();
        let first = tokio::time::timeout(Duration::from_secs(5), sub.recv())
            .await
            .unwrap()
            .unwrap();
        assert!(
            matches!(first, ScriptEnvelope::Started { .. }),
            "expected Started first, got: {first:?}"
        );
        // Drain to Done so the child is reaped.
        loop {
            let ev = tokio::time::timeout(Duration::from_secs(5), sub.recv())
                .await
                .unwrap()
                .unwrap();
            if matches!(ev, ScriptEnvelope::Done { .. }) {
                break;
            }
        }
        handle.join().await;
        std::fs::remove_dir_all(&ws).ok();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn nonzero_exit_is_reported_as_error_with_code() {
        let Some(python) = maybe_python() else {
            return;
        };
        let ws = tmp_workspace();
        let script = write_script(
            &ws,
            "boom.py",
            "import sys\nsys.stderr.write('bye\\n')\nsys.exit(3)\n",
        );
        let (handle, mut sub) = ScriptHandle::spawn(&python, &ws, script, Vec::new())
            .await
            .unwrap();
        let mut saw_stderr = false;
        let outcome = loop {
            let ev = tokio::time::timeout(Duration::from_secs(5), sub.recv())
                .await
                .unwrap()
                .unwrap();
            match ev {
                ScriptEnvelope::Stderr { data, .. } if data.contains("bye") => {
                    saw_stderr = true;
                }
                ScriptEnvelope::Done {
                    status, exit_code, ..
                } => break (status, exit_code),
                _ => {}
            }
        };
        handle.join().await;
        assert!(saw_stderr);
        assert_eq!(outcome, (ScriptStatusWire::Error, Some(3)));
        std::fs::remove_dir_all(&ws).ok();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn shutdown_terminates_a_long_running_script() {
        let Some(python) = maybe_python() else {
            return;
        };
        let ws = tmp_workspace();
        // Print a line, then sleep "forever". Without shutdown the test
        // would hang.
        let script = write_script(
            &ws,
            "sleeper.py",
            "import time, sys\n\
             print('up', flush=True)\n\
             time.sleep(60)\n",
        );
        let (handle, mut sub) = ScriptHandle::spawn(&python, &ws, script, Vec::new())
            .await
            .unwrap();
        // Wait for the script to actually start producing output so the
        // shutdown isn't racing the fork.
        loop {
            let ev = tokio::time::timeout(Duration::from_secs(5), sub.recv())
                .await
                .unwrap()
                .unwrap();
            if matches!(ev, ScriptEnvelope::Stdout { ref data, .. } if data.contains("up")) {
                break;
            }
        }
        handle.shutdown().await.unwrap();
        // Drain remaining envelopes until Done.
        let outcome = loop {
            let ev = tokio::time::timeout(Duration::from_secs(5), sub.recv())
                .await
                .unwrap()
                .unwrap();
            if let ScriptEnvelope::Done { status, .. } = ev {
                break status;
            }
        };
        handle.join().await;
        assert!(
            matches!(outcome, ScriptStatusWire::Aborted),
            "unexpected status: {outcome:?}"
        );
        std::fs::remove_dir_all(&ws).ok();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn join_kills_descendant_holding_stdout_open() {
        let Some(python) = maybe_python() else {
            return;
        };
        let ws = tmp_workspace();
        let script = write_script(
            &ws,
            "child.py",
            "import subprocess, sys\n\
             subprocess.Popen([sys.executable, '-c', 'import time; time.sleep(60)'])\n",
        );
        let (handle, mut sub) = ScriptHandle::spawn(&python, &ws, script, Vec::new())
            .await
            .unwrap();
        loop {
            if matches!(sub.recv().await.unwrap(), ScriptEnvelope::Done { .. }) {
                break;
            }
        }

        tokio::time::timeout(Duration::from_secs(3), handle.join())
            .await
            .expect("join hung on descendant-held pipe");
        std::fs::remove_dir_all(&ws).ok();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn script_inherits_workspace_src_on_pythonpath() {
        let Some(python) = maybe_python() else {
            return;
        };
        let ws = tmp_workspace();
        std::fs::create_dir_all(ws.join("src/spaceship")).unwrap();
        std::fs::write(
            ws.join("src/spaceship/__init__.py"),
            "GREETING = 'hello-from-src'\n",
        )
        .unwrap();
        let script = write_script(
            &ws,
            "use_pkg.py",
            "from spaceship import GREETING\nprint(GREETING)\n",
        );
        let (handle, mut sub) = ScriptHandle::spawn(&python, &ws, script, Vec::new())
            .await
            .unwrap();
        let mut saw = false;
        let outcome = loop {
            let ev = tokio::time::timeout(Duration::from_secs(5), sub.recv())
                .await
                .unwrap()
                .unwrap();
            match ev {
                ScriptEnvelope::Stdout { data, .. } if data.contains("hello-from-src") => {
                    saw = true;
                }
                ScriptEnvelope::Done { status, .. } => break status,
                _ => {}
            }
        };
        handle.join().await;
        assert!(saw, "expected script to import from workspace src/");
        assert_eq!(outcome, ScriptStatusWire::Ok);
        std::fs::remove_dir_all(&ws).ok();
    }
}
