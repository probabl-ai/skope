//! Async owner of a running Python kernel.
//!
//! `KernelHandle::start`/`start_in` spawn the subprocess and four driver
//! tasks:
//!
//! - **stdin writer**: pulls `KernelCommand`s off an mpsc and writes
//!   them as JSON lines to the child's stdin.
//! - **protocol reader (fd 3)**: reads JSON envelopes the kernel emits
//!   on a dedicated protocol pipe (see `design/03-transport.md`) and
//!   publishes them on a broadcast channel.
//! - **stdout reader**: forwards verbatim lines from the child's stdout
//!   to the broadcast channel as `Stdout` envelopes, attributed to the
//!   currently-running cell. Uses `__SKOPE_BARRIER__` sentinels written
//!   by the kernel to keep cell-attribution in lockstep with the
//!   `Started`/`Done` events on fd 3.
//! - **stderr reader**: same as stdout, but emits `Stderr` envelopes.
//!
//! Callers consume envelopes by subscribing to the broadcast. The
//! handle waits for the initial `Ready` envelope before returning
//! (bounded by `READY_TIMEOUT`).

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

/// Maximum length (in bytes) of a single line we are willing to forward
/// from stdout/stderr. Longer lines are truncated to keep the broadcast
/// channel from being drowned by an unbounded write.
const MAX_LINE_BYTES: usize = 1024 * 1024;

/// Sentinel prefix the bootstrap emits on stdout/stderr to bracket a
/// cell. Format: `__SKOPE_BARRIER__:<cell_id>:<open|close>`. These lines
/// are consumed (never forwarded) by the stdout/stderr drivers.
const BARRIER_PREFIX: &str = "__SKOPE_BARRIER__:";

/// Shared close-tracking state for the stdout/stderr drivers and the
/// protocol driver.
///
/// The protocol channel (fd 3) and the output channels (fd 1, fd 2)
/// are physically independent pipes drained by independent tasks. The
/// kernel writes `Started` / `Done` envelopes on fd 3 around each cell
/// and `open` / `close` barrier lines on fd 1 *and* fd 2. Each output
/// driver tracks its OWN active cell (locally, no shared state) — the
/// open-barrier on its stream sets it, the close-barrier clears it.
/// That makes cell attribution race-free between fd 1 and fd 2: a line
/// of stdout cannot be mis-attributed because a concurrent stderr
/// close-barrier cleared shared state.
///
/// The shared state below is only used to gate the `Done` envelope:
/// the protocol driver parks it until BOTH output drivers have
/// observed the matching close-barrier. That keeps `Done` strictly
/// after the cell's last stdout/stderr line from the consumer's point
/// of view, even though the three pipes are drained concurrently.
#[derive(Default)]
struct CloseTracker {
    /// Cells whose close-barrier has been observed by one stream so
    /// far. Tracks fd1-seen and fd2-seen independently; both bits must
    /// be set for the Done envelope to be released.
    closed: std::collections::HashMap<String, CloseBits>,
    /// Set when the fd 1 / fd 2 driver exits (EOF or read error). No
    /// more close-barriers can ever arrive on that stream, so a parked
    /// `Done` must stop waiting for it — otherwise a kernel that dies
    /// mid-cell (SIGKILL, crash) leaves the protocol driver, and with
    /// it daemon shutdown, hung forever.
    stdout_eof: bool,
    stderr_eof: bool,
}

#[derive(Default, Clone, Copy)]
struct CloseBits {
    stdout: bool,
    stderr: bool,
}

type Tracker = Arc<Mutex<CloseTracker>>;
type CloseNotify = Arc<tokio::sync::Notify>;

#[derive(Clone)]
pub struct KernelHandle {
    inner: Arc<Inner>,
}

struct Inner {
    pid: u32,
    tree: crate::platform::ProcessTree,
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
        let process::SpawnedKernel {
            mut child,
            protocol,
            tree,
        } = process::spawn(&python, workspace_root).context("spawn python")?;
        let pid = tree.pid();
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

        // Subscribe BEFORE the protocol reader can publish, so we don't
        // miss the kernel's `ready` envelope due to a race.
        let mut sub = env_tx.subscribe();

        let ready_deadline = tokio::time::Instant::now() + READY_TIMEOUT;
        let protocol =
            match tokio::time::timeout_at(ready_deadline, adopt_protocol_fd(protocol)).await {
                Ok(Ok(protocol)) => protocol,
                Ok(Err(error)) => {
                    cleanup_failed_start(&tree, &mut child, Vec::new()).await;
                    return Err(error);
                }
                Err(_) => {
                    cleanup_failed_start(&tree, &mut child, Vec::new()).await;
                    return Err(anyhow!(
                        "kernel protocol channel did not connect within {:?}",
                        READY_TIMEOUT
                    ));
                }
            };

        let tracker: Tracker = Arc::new(Mutex::new(CloseTracker::default()));
        let close_notify: CloseNotify = Arc::new(tokio::sync::Notify::new());

        let mut drivers = Vec::new();
        let writer_span = info_span!("kernel.stdin", pid = pid);
        drivers.push(tokio::spawn(
            stdin_driver(stdin, cmd_rx).instrument(writer_span),
        ));
        let proto_span = info_span!("kernel.protocol", pid = pid);
        drivers.push(tokio::spawn(
            protocol_driver(
                protocol,
                env_tx.clone(),
                tracker.clone(),
                close_notify.clone(),
            )
            .instrument(proto_span),
        ));
        let out_span = info_span!("kernel.stdout", pid = pid);
        drivers.push(tokio::spawn(
            output_driver(
                stdout,
                env_tx.clone(),
                tracker.clone(),
                close_notify.clone(),
                OutKind::Stdout,
            )
            .instrument(out_span),
        ));
        let err_span = info_span!("kernel.stderr", pid = pid);
        drivers.push(tokio::spawn(
            output_driver(
                stderr,
                env_tx.clone(),
                tracker.clone(),
                close_notify.clone(),
                OutKind::Stderr,
            )
            .instrument(err_span),
        ));

        // Wait for ready.
        let ready = tokio::time::timeout_at(ready_deadline, async {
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
        .await;
        let ready = match ready {
            Ok(Ok(ready)) => ready,
            Ok(Err(error)) => {
                cleanup_failed_start(&tree, &mut child, drivers).await;
                return Err(error);
            }
            Err(_) => {
                cleanup_failed_start(&tree, &mut child, drivers).await;
                return Err(anyhow!(
                    "kernel did not become ready in {:?}",
                    READY_TIMEOUT
                ));
            }
        };

        info!(pid, py = %ready.0, platform = %ready.1, "kernel ready");

        Ok(Self {
            inner: Arc::new(Inner {
                pid,
                tree,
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

    /// Interrupt the running kernel (used to cancel a cell). Delivers
    /// SIGINT on unix / CTRL_BREAK on Windows to the kernel's process
    /// group. Best-effort — a kernel that already exited is not an error.
    pub fn interrupt(&self) -> Result<()> {
        self.inner.tree.interrupt().context("interrupt kernel tree")
    }

    /// Cooperative shutdown: send `shutdown`, wait briefly for exit, then
    /// SIGKILL. The kernel namespace is ephemeral — we don't need atexit
    /// handlers / module finalizers to run, so we keep the grace period
    /// short to avoid blocking daemon teardown when heavy libraries are
    /// loaded.
    pub async fn shutdown(&self) -> Result<()> {
        // Best-effort graceful command (channel may already be closed).
        let _ = self.inner.cmd_tx.send(KernelCommand::Shutdown).await;

        let mut guard = self.inner.child.lock().await;
        if let Some(mut child) = guard.take() {
            match tokio::time::timeout(Duration::from_millis(200), child.wait()).await {
                Ok(Ok(status)) => {
                    debug!(?status, "kernel exited gracefully");
                }
                _ => {
                    debug!("kernel did not exit within 200ms; SIGKILL");
                    self.inner.tree.kill().context("kill kernel tree")?;
                    let _ = child.wait().await;
                }
            }
        }
        if self.inner.tree.is_alive() {
            self.inner
                .tree
                .kill()
                .context("kill remaining kernel tree")?;
        }
        // Drivers will end naturally when stdin/stdout close; await them.
        let mut drivers = self.inner.drivers.lock().await;
        for d in drivers.drain(..) {
            let _ = d.await;
        }
        self.inner.tree.disarm();
        Ok(())
    }
}

async fn cleanup_failed_start(
    tree: &crate::platform::ProcessTree,
    child: &mut tokio::process::Child,
    drivers: Vec<JoinHandle<()>>,
) {
    if tree.kill().is_err() {
        let _ = child.start_kill();
    }
    let _ = child.wait().await;
    for driver in drivers {
        driver.abort();
        let _ = driver.await;
    }
    tree.disarm();
}

/// Wrap the raw protocol channel in a tokio-friendly async reader.
///
/// Unix: `tokio::net::unix::pipe::Receiver`, which registers the pipe
/// with the runtime's reactor and supports zero-copy async reads. The fd
/// must be non-blocking; we set the flag here before handing it over.
#[cfg(unix)]
async fn adopt_protocol_fd(
    fd: process::ProtocolChannel,
) -> Result<tokio::net::unix::pipe::Receiver> {
    use std::os::fd::AsRawFd;
    let raw = fd.as_raw_fd();
    // SAFETY: fcntl on an owned fd. Setting O_NONBLOCK is safe.
    unsafe {
        let flags = libc::fcntl(raw, libc::F_GETFL);
        if flags < 0 {
            return Err(std::io::Error::last_os_error().into());
        }
        if libc::fcntl(raw, libc::F_SETFL, flags | libc::O_NONBLOCK) < 0 {
            return Err(std::io::Error::last_os_error().into());
        }
    }
    Ok(tokio::net::unix::pipe::Receiver::from_owned_fd(fd)?)
}

/// Windows: the channel is a named-pipe server; wait for the kernel to
/// connect (it opens the pipe by name at bootstrap), then read from it.
#[cfg(windows)]
async fn adopt_protocol_fd(server: process::ProtocolChannel) -> Result<process::ProtocolChannel> {
    server
        .connect()
        .await
        .context("kernel protocol pipe connect")?;
    Ok(server)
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

/// Reader for fd 3. Each line is a `KernelEnvelope`. `Done` envelopes
/// are parked until both output drivers have observed the matching
/// close-barrier (see `CellAttribState`); other envelopes are forwarded
/// immediately. Unparseable lines are logged at debug level and dropped
/// (they can occur during kernel crashes and are never silently
/// substituted with a `Diagnostic`).
async fn protocol_driver(
    protocol: impl tokio::io::AsyncRead + Unpin,
    out: broadcast::Sender<KernelEnvelope>,
    tracker: Tracker,
    close_notify: CloseNotify,
) {
    let mut lines = BufReader::new(protocol).lines();
    loop {
        match lines.next_line().await {
            Ok(Some(line)) => {
                let trimmed = line.trim();
                if trimmed.is_empty() {
                    continue;
                }
                let ev = match serde_json::from_str::<KernelEnvelope>(trimmed) {
                    Ok(ev) => ev,
                    Err(e) => {
                        debug!(error = %e, line = %trimmed, "kernel protocol: unparseable");
                        continue;
                    }
                };
                if let KernelEnvelope::Done { cell_id, .. } = &ev {
                    wait_for_close(&tracker, &close_notify, cell_id).await;
                }
                let _ = out.send(ev);
            }
            Ok(None) => {
                debug!("kernel protocol EOF");
                break;
            }
            Err(e) => {
                warn!(error = %e, "kernel protocol read failed");
                break;
            }
        }
    }
    // The kernel is gone. Publish a synthetic `Exited` so a `cell_run`
    // blocked on the envelope channel finalizes immediately instead of
    // waiting out the cell timeout. The in-flight run holds a clone of
    // the handle (hence the sender), so `RecvError::Closed` never fires
    // on its own. Best-effort: no subscribers during a clean shutdown is
    // fine.
    let _ = out.send(KernelEnvelope::Exited);
}

/// Block until the close-barrier for `cell_id` has been observed on
/// both fd 1 and fd 2 (or the corresponding driver has exited and can
/// never deliver one), then remove the bookkeeping entry.
async fn wait_for_close(tracker: &Tracker, notify: &CloseNotify, cell_id: &str) {
    loop {
        let notified = notify.notified();
        tokio::pin!(notified);
        // Enable the notification BEFORE the state check, so a notify
        // arriving between the check and the await isn't lost.
        notified.as_mut().enable();
        {
            let mut st = tracker.lock().await;
            let bits = st.closed.get(cell_id).copied().unwrap_or_default();
            let stdout_done = bits.stdout || st.stdout_eof;
            let stderr_done = bits.stderr || st.stderr_eof;
            if stdout_done && stderr_done {
                st.closed.remove(cell_id);
                return;
            }
        }
        notified.await;
    }
}

#[derive(Clone, Copy)]
enum OutKind {
    Stdout,
    Stderr,
}

impl OutKind {
    fn label(self) -> &'static str {
        match self {
            OutKind::Stdout => "stdout",
            OutKind::Stderr => "stderr",
        }
    }
}

/// Reader for fd 1 (Stdout) or fd 2 (Stderr). Forwards each line as a
/// `Stdout`/`Stderr` envelope attributed to the currently-active cell.
///
/// Lines beginning with `BARRIER_PREFIX` are consumed: the
/// `:<cell_id>:open` form sets the active cell, and `:close` clears it
/// and records that this stream has observed the close (so the protocol
/// driver can release a parked `Done`). Output that arrives outside any
/// open barrier (kernel boot, shutdown, stray native writes) is dropped
/// with a `debug!` rather than being attributed to the wrong cell.
async fn output_driver<R>(
    reader: R,
    out: broadcast::Sender<KernelEnvelope>,
    tracker: Tracker,
    close_notify: CloseNotify,
    kind: OutKind,
) where
    R: tokio::io::AsyncRead + Unpin,
{
    let kind_label = kind.label();
    let mut lines = BufReader::new(reader).lines();
    // Active cell, tracked PER driver: open-barrier on this stream sets
    // it, close-barrier clears it. Keeping this local is what makes
    // cell attribution race-free across fd 1 and fd 2 — neither driver
    // can mis-clear the other's state.
    let mut active: Option<String> = None;
    loop {
        match lines.next_line().await {
            Ok(Some(mut line)) => {
                if let Some(rest) = line.strip_prefix(BARRIER_PREFIX) {
                    handle_barrier(rest, &mut active, &tracker, &close_notify, kind).await;
                    continue;
                }
                if line.len() > MAX_LINE_BYTES {
                    line.truncate(MAX_LINE_BYTES);
                }
                // Preserve the newline the original write contained so
                // downstream consumers (journal, UI) can join chunks
                // without rebuilding line breaks themselves.
                line.push('\n');
                let Some(cell_id) = active.clone() else {
                    debug!(stream = kind_label, line = %line.trim_end(), "kernel output outside any open barrier; dropping");
                    continue;
                };
                let ev = match kind {
                    OutKind::Stdout => KernelEnvelope::Stdout {
                        cell_id,
                        data: line,
                    },
                    OutKind::Stderr => KernelEnvelope::Stderr {
                        cell_id,
                        data: line,
                    },
                };
                let _ = out.send(ev);
            }
            Ok(None) => {
                debug!(stream = kind_label, "kernel output EOF");
                break;
            }
            Err(e) => {
                warn!(stream = kind_label, error = %e, "kernel output read failed");
                break;
            }
        }
    }
    // This stream can never deliver another close-barrier. Record that
    // and wake any parked `Done` wait so a dead kernel doesn't hang the
    // protocol driver.
    {
        let mut st = tracker.lock().await;
        match kind {
            OutKind::Stdout => st.stdout_eof = true,
            OutKind::Stderr => st.stderr_eof = true,
        }
    }
    close_notify.notify_waiters();
}

async fn handle_barrier(
    rest: &str,
    active: &mut Option<String>,
    tracker: &Tracker,
    notify: &CloseNotify,
    kind: OutKind,
) {
    // rest is "<cell_id>:<op>"
    let kind_label = kind.label();
    let Some((cell_id, op)) = rest.rsplit_once(':') else {
        debug!(stream = kind_label, rest = %rest, "malformed barrier");
        return;
    };
    match op {
        "open" => {
            if active.is_some() && active.as_deref() != Some(cell_id) {
                debug!(stream = kind_label, previous = ?active, next = %cell_id, "barrier open while another cell active; replacing");
            }
            *active = Some(cell_id.to_string());
        }
        "close" => {
            if active.as_deref() == Some(cell_id) {
                *active = None;
            }
            {
                let mut st = tracker.lock().await;
                let bits = st.closed.entry(cell_id.to_string()).or_default();
                match kind {
                    OutKind::Stdout => bits.stdout = true,
                    OutKind::Stderr => bits.stderr = true,
                }
            }
            notify.notify_waiters();
        }
        other => {
            debug!(stream = kind_label, op = %other, "unknown barrier op");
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

    #[tokio::test]
    async fn wait_for_close_returns_when_both_output_drivers_hit_eof() {
        // Simulate a kernel that died mid-cell: no close-barriers were
        // ever observed, but both output drivers exited. The parked
        // Done must be released instead of hanging forever.
        let tracker: Tracker = Arc::new(Mutex::new(CloseTracker::default()));
        let notify: CloseNotify = Arc::new(tokio::sync::Notify::new());
        {
            let mut st = tracker.lock().await;
            st.stdout_eof = true;
            st.stderr_eof = true;
        }
        tokio::time::timeout(
            Duration::from_secs(1),
            wait_for_close(&tracker, &notify, "cell-x"),
        )
        .await
        .expect("wait_for_close must not hang after driver EOF");
    }

    #[tokio::test]
    async fn wait_for_close_mixes_barrier_and_eof() {
        // fd 1 saw the close-barrier; fd 2's driver died without one.
        let tracker: Tracker = Arc::new(Mutex::new(CloseTracker::default()));
        let notify: CloseNotify = Arc::new(tokio::sync::Notify::new());
        {
            let mut st = tracker.lock().await;
            st.closed.insert(
                "cell-y".into(),
                CloseBits {
                    stdout: true,
                    stderr: false,
                },
            );
            st.stderr_eof = true;
        }
        tokio::time::timeout(
            Duration::from_secs(1),
            wait_for_close(&tracker, &notify, "cell-y"),
        )
        .await
        .expect("wait_for_close must not hang when the missing stream hit EOF");
        assert!(
            !tracker.lock().await.closed.contains_key("cell-y"),
            "bookkeeping entry must be removed"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn shutdown_publishes_exited_envelope() {
        // A subscriber holding a receiver must observe `Exited` when the
        // kernel goes away — this is what lets an in-flight cell_run
        // finalize instead of waiting out the cell timeout.
        let Some(python) = maybe_python() else {
            eprintln!("skip: python3/python not found on PATH");
            return;
        };
        let kernel = KernelHandle::start(python).await.expect("kernel start");
        let mut sub = kernel.subscribe();
        kernel.shutdown().await.unwrap();
        let mut saw_exited = false;
        // Drain whatever is buffered; the final envelope must be `Exited`.
        while let Ok(ev) = sub.try_recv() {
            if matches!(ev, KernelEnvelope::Exited) {
                saw_exited = true;
            }
        }
        assert!(saw_exited, "expected an Exited envelope after shutdown");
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
    async fn interrupt_aborts_cell_and_preserves_kernel() {
        let Some(python) = maybe_python() else {
            return;
        };
        let kernel = KernelHandle::start(python).await.unwrap();
        let mut sub = kernel.subscribe();
        // SIGBREAK is cooperative on Windows and is handled when Python
        // regains control; one long sleep does not wake as SIGINT does.
        #[cfg(windows)]
        let slow_code = "import time\nprint('up', flush=True)\nwhile True: time.sleep(0.05)";
        #[cfg(not(windows))]
        let slow_code = "import time\nprint('up', flush=True)\ntime.sleep(60)";
        kernel
            .send(KernelCommand::Run {
                cell_id: "slow".into(),
                code: slow_code.into(),
            })
            .await
            .unwrap();
        loop {
            let ev = tokio::time::timeout(Duration::from_secs(5), sub.recv())
                .await
                .unwrap()
                .unwrap();
            if matches!(ev, KernelEnvelope::Stdout { ref data, .. } if data.contains("up")) {
                break;
            }
        }
        kernel.interrupt().unwrap();
        loop {
            let ev = tokio::time::timeout(Duration::from_secs(5), sub.recv())
                .await
                .unwrap()
                .unwrap();
            if let KernelEnvelope::Done { status, .. } = ev {
                assert!(matches!(
                    status,
                    crate::kernel::proto::CellStatusWire::Aborted
                ));
                break;
            }
        }

        kernel
            .send(KernelCommand::Run {
                cell_id: "next".into(),
                code: "1 + 1".into(),
            })
            .await
            .unwrap();
        let mut result = None;
        loop {
            let ev = tokio::time::timeout(Duration::from_secs(5), sub.recv())
                .await
                .unwrap()
                .unwrap();
            match ev {
                KernelEnvelope::Return { result: value, .. } => result = value.preview,
                KernelEnvelope::Done { .. } => break,
                _ => {}
            }
        }
        assert_eq!(result.as_deref(), Some("2"));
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
    async fn kernel_captures_native_fd_writes() {
        // Regression for CatBoost-style output: a library that calls
        // `write(1, ...)` directly should produce Stdout envelopes, not
        // unparseable-envelope warnings or Diagnostic noise.
        let Some(python) = maybe_python() else {
            eprintln!("skip: python3/python not found on PATH");
            return;
        };
        let kernel = KernelHandle::start(python).await.unwrap();
        let mut sub = kernel.subscribe();
        kernel
            .send(KernelCommand::Run {
                cell_id: "c1".into(),
                code: "import os\nos.write(1, b'native: 989\\tlearn: 0.31\\n')\n".into(),
            })
            .await
            .unwrap();
        let mut saw = false;
        loop {
            let ev = tokio::time::timeout(Duration::from_secs(5), sub.recv())
                .await
                .unwrap()
                .unwrap();
            match ev {
                KernelEnvelope::Stdout { data, cell_id } if data.contains("native: 989") => {
                    assert_eq!(cell_id, "c1");
                    saw = true;
                }
                KernelEnvelope::Diagnostic { message } => {
                    panic!("unexpected Diagnostic envelope: {message}");
                }
                KernelEnvelope::Done { .. } => break,
                _ => {}
            }
        }
        assert!(saw, "expected a Stdout envelope from os.write(1, ...)");
        kernel.shutdown().await.unwrap();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn kernel_captures_native_fd_writes_on_stderr() {
        let Some(python) = maybe_python() else {
            eprintln!("skip: python3/python not found on PATH");
            return;
        };
        let kernel = KernelHandle::start(python).await.unwrap();
        let mut sub = kernel.subscribe();
        kernel
            .send(KernelCommand::Run {
                cell_id: "c1".into(),
                code: "import os\nos.write(2, b'native-stderr-line\\n')\n".into(),
            })
            .await
            .unwrap();
        let mut saw = false;
        loop {
            let ev = tokio::time::timeout(Duration::from_secs(5), sub.recv())
                .await
                .unwrap()
                .unwrap();
            match ev {
                KernelEnvelope::Stderr { data, cell_id } if data.contains("native-stderr-line") => {
                    assert_eq!(cell_id, "c1");
                    saw = true;
                }
                KernelEnvelope::Done { .. } => break,
                _ => {}
            }
        }
        assert!(saw);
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
