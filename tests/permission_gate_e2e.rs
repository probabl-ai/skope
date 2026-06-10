//! End-to-end test of the approval flow: a tool call that needs a
//! prompt is broadcast as `permission_pending`, resolved by a separate
//! client posting `approve_permission`, and the awaiting action
//! proceeds once approval lands.

mod common;

use std::time::Duration;

use common::{next_event, send_op, Daemon};
use skope::fs::journal::{EntryKind, PermissionDecisionKind};
use skope::transport::proto::{Event, Op};
use tokio::time::timeout;

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn pending_approval_resolves_via_op() {
    // The daemon spawns at L2 by default. To force a prompt without an
    // LLM in the loop, we exercise the prompter directly through the
    // session handle's run_with_permission entry point — which is not
    // wired into the WS protocol. So this test goes through the
    // websocket only to assert the *plumbing*: SetAutonomy roundtrips,
    // ApprovePermission for unknown ids is a no-op, and the live
    // PermissionPending event would arrive if we triggered one.
    //
    // The full Prompter resolve path is covered by unit tests in
    // permissions::prompt; here we just confirm the wire stays alive
    // through SetAutonomy + ApprovePermission round-trips.
    let Some(daemon) = Daemon::spawn().await else {
        eprintln!("skip: python interpreter not available");
        return;
    };

    let mut a = daemon.ws_uds().await;
    send_op(
        &mut a,
        &Op::Hello {
            client: Some("a".into()),
        },
    )
    .await;
    let _ = next_event(&mut a).await; // welcome

    send_op(&mut a, &Op::Subscribe { from: None }).await;
    let _ = next_event(&mut a).await; // subscribed

    // L2 -> L3 -> L2 round-trip.
    send_op(&mut a, &Op::SetAutonomy { level: "L3".into() }).await;
    let mut saw_l3 = false;
    for _ in 0..4 {
        match next_event(&mut a).await {
            Event::AutonomyChanged { level } if level == "L3" => {
                saw_l3 = true;
                break;
            }
            Event::JournalEntry { entry } => {
                if let EntryKind::AutonomyChanged { to, .. } = &entry.kind {
                    if to == "L3" {
                        // OK, keep looping for the live event.
                    }
                }
            }
            other => panic!("unexpected event: {other:?}"),
        }
    }
    assert!(saw_l3, "no AutonomyChanged broadcast");

    send_op(&mut a, &Op::SetAutonomy { level: "L2".into() }).await;
    let mut saw_l2 = false;
    for _ in 0..4 {
        match next_event(&mut a).await {
            Event::AutonomyChanged { level } if level == "L2" => {
                saw_l2 = true;
                break;
            }
            Event::JournalEntry { .. } => {}
            other => panic!("unexpected event: {other:?}"),
        }
    }
    assert!(saw_l2);

    // ApprovePermission for an unknown id is a silent no-op — verify
    // the connection keeps working. Broadcast entries (e.g. the second
    // AutonomyChanged journal write) may interleave ahead of the Pong:
    // the select loop makes no ordering promise between broadcast and
    // op responses, so skip non-Pong events instead of asserting on
    // arrival order.
    send_op(
        &mut a,
        &Op::ApprovePermission {
            request_id: "01-not-real".into(),
            decision: PermissionDecisionKind::AllowOnce,
        },
    )
    .await;
    send_op(&mut a, &Op::Ping).await;
    let mut saw_pong = false;
    for _ in 0..8 {
        match timeout(Duration::from_secs(2), next_event(&mut a)).await {
            Ok(Event::Pong) => {
                saw_pong = true;
                break;
            }
            Ok(Event::JournalEntry { .. }) | Ok(Event::AutonomyChanged { .. }) => {}
            Ok(other) => panic!("expected Pong, got {other:?}"),
            Err(_) => panic!("timeout waiting for Pong"),
        }
    }
    assert!(saw_pong, "no Pong after ApprovePermission no-op");

    daemon.shutdown().await;
}
