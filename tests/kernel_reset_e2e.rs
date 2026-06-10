//! End-to-end kernel reset: `Op::KernelReset` replaces the Python process,
//! emits a `kernel_restarted` journal entry, and wipes in-memory state.

mod common;

use std::time::Duration;

use common::{next_event, send_op, Daemon};
use skope::fs::journal::{CellStatus, EntryKind, KernelRestartReason};
use skope::transport::proto::{Event, Op};

/// Drain events until `f` returns `Some`, or panic after `secs`.
async fn drain_until<S, T>(
    ws: &mut tokio_tungstenite::WebSocketStream<S>,
    secs: u64,
    mut f: impl FnMut(Event) -> Option<T>,
) -> T
where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
{
    let deadline = tokio::time::Instant::now() + Duration::from_secs(secs);
    loop {
        assert!(
            tokio::time::Instant::now() < deadline,
            "timed out waiting for event"
        );
        let ev = match tokio::time::timeout(Duration::from_millis(500), next_event(ws)).await {
            Ok(ev) => ev,
            Err(_) => continue,
        };
        if let Some(t) = f(ev) {
            return t;
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn kernel_reset_gives_fresh_namespace() {
    let Some(daemon) = Daemon::spawn().await else {
        eprintln!("skip: python interpreter not available");
        return;
    };
    let mut ws = daemon.ws_uds().await;
    send_op(&mut ws, &Op::Subscribe { from: None }).await;
    drain_until(&mut ws, 5, |ev| {
        matches!(ev, Event::Subscribed { .. }).then_some(())
    })
    .await;

    // Define a variable in the kernel namespace.
    send_op(
        &mut ws,
        &Op::CellRun {
            cell_id: Some("c1".into()),
            language: "python".into(),
            code: "x = 1".into(),
        },
    )
    .await;
    let status = drain_until(&mut ws, 10, |ev| match ev {
        Event::JournalEntry { entry } => match entry.kind {
            EntryKind::CellExec { envelope, .. } => Some(envelope.status),
            _ => None,
        },
        _ => None,
    })
    .await;
    assert_eq!(status, CellStatus::Ok);

    // Reset the kernel.
    send_op(&mut ws, &Op::KernelReset).await;
    let (reason, old_pid, new_pid) = drain_until(&mut ws, 10, |ev| match ev {
        Event::JournalEntry { entry } => match entry.kind {
            EntryKind::KernelRestarted {
                reason,
                old_pid,
                new_pid,
            } => Some((reason, old_pid, new_pid)),
            _ => None,
        },
        _ => None,
    })
    .await;
    assert!(matches!(reason, KernelRestartReason::UserRequested));
    let old_pid = old_pid.expect("user reset records the old pid");
    assert_ne!(old_pid, new_pid, "reset must spawn a different process");

    // The variable is gone: referencing it raises NameError.
    send_op(
        &mut ws,
        &Op::CellRun {
            cell_id: Some("c2".into()),
            language: "python".into(),
            code: "x".into(),
        },
    )
    .await;
    let envelope = drain_until(&mut ws, 10, |ev| match ev {
        Event::JournalEntry { entry } => match entry.kind {
            EntryKind::CellExec { envelope, .. } => Some(envelope),
            _ => None,
        },
        _ => None,
    })
    .await;
    assert_eq!(envelope.status, CellStatus::Error);
    assert!(
        envelope.stderr.contains("NameError"),
        "expected NameError, got: {}",
        envelope.stderr
    );

    drop(ws);
    daemon.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn kernel_reset_during_running_cell_finalizes_it_then_banner() {
    let Some(daemon) = Daemon::spawn().await else {
        eprintln!("skip: python interpreter not available");
        return;
    };
    let mut ws = daemon.ws_uds().await;
    send_op(&mut ws, &Op::Subscribe { from: None }).await;
    drain_until(&mut ws, 5, |ev| {
        matches!(ev, Event::Subscribed { .. }).then_some(())
    })
    .await;

    // A long-sleeping cell.
    send_op(
        &mut ws,
        &Op::CellRun {
            cell_id: Some("slow".into()),
            language: "python".into(),
            code: "import time; time.sleep(30)".into(),
        },
    )
    .await;
    drain_until(&mut ws, 10, |ev| match ev {
        Event::JournalEntry { entry } => {
            matches!(entry.kind, EntryKind::CellStarted { .. }).then_some(())
        }
        _ => None,
    })
    .await;

    // Reset while it runs: the cell must be finalized (exec or aborted)
    // BEFORE the kernel_restarted banner, and the slot must be freed.
    send_op(&mut ws, &Op::KernelReset).await;
    let mut saw_cell_final = false;
    drain_until(&mut ws, 15, |ev| match ev {
        Event::JournalEntry { entry } => match entry.kind {
            EntryKind::CellExec { cell_id, .. } | EntryKind::CellAborted { cell_id, .. }
                if cell_id == "slow" =>
            {
                saw_cell_final = true;
                None
            }
            EntryKind::KernelRestarted { .. } => {
                assert!(
                    saw_cell_final,
                    "kernel_restarted arrived before the cell was finalized"
                );
                Some(())
            }
            _ => None,
        },
        _ => None,
    })
    .await;

    // A follow-up cell runs, proving the execution slot was freed.
    send_op(
        &mut ws,
        &Op::CellRun {
            cell_id: Some("after".into()),
            language: "python".into(),
            code: "2 + 2".into(),
        },
    )
    .await;
    let envelope = drain_until(&mut ws, 10, |ev| match ev {
        Event::JournalEntry { entry } => match entry.kind {
            EntryKind::CellExec {
                cell_id, envelope, ..
            } if cell_id == "after" => Some(envelope),
            _ => None,
        },
        _ => None,
    })
    .await;
    assert_eq!(envelope.status, CellStatus::Ok);
    assert_eq!(
        envelope.result.and_then(|r| r.preview).as_deref(),
        Some("4")
    );

    drop(ws);
    daemon.shutdown().await;
}
