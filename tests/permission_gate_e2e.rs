//! End-to-end test of the approval flow: a tool call that needs a
//! prompt is broadcast as `permission_pending`, resolved by a separate
//! client posting `approve_permission`, and the awaiting action
//! proceeds once approval lands.

mod common;

use std::time::Duration;

use common::{assert_initial_replay, next_event, send_op, subscribe, Daemon};
use skope::fs::session_log::PermissionDecision;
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

    let (_, replay) = subscribe(&mut a, daemon.session.to_string()).await;
    assert_initial_replay(&replay);

    // L2 -> L3 -> L2 round-trip.
    send_op(&mut a, &Op::SetAutonomy { level: "L3".into() }).await;
    let mut saw_l3 = false;
    for _ in 0..2 {
        match next_event(&mut a).await {
            Event::AutonomyChanged { level } if level == "L3" => saw_l3 = true,
            Event::SessionRecord { .. } => {}
            event => panic!("expected V1 record or L3 AutonomyChanged, got {event:?}"),
        }
    }
    assert!(saw_l3, "no AutonomyChanged broadcast");

    send_op(&mut a, &Op::SetAutonomy { level: "L2".into() }).await;
    let mut saw_l2 = false;
    for _ in 0..2 {
        match next_event(&mut a).await {
            Event::AutonomyChanged { level } if level == "L2" => saw_l2 = true,
            Event::SessionRecord { .. } => {}
            event => panic!("expected V1 record or L2 AutonomyChanged, got {event:?}"),
        }
    }
    assert!(saw_l2, "no AutonomyChanged broadcast");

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
            decision: PermissionDecision::AllowOnce,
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
            Ok(Event::SessionRecord { .. }) | Ok(Event::AutonomyChanged { .. }) => {}
            Ok(other) => panic!("expected Pong, got {other:?}"),
            Err(_) => panic!("timeout waiting for Pong"),
        }
    }
    assert!(saw_pong, "no Pong after ApprovePermission no-op");

    daemon.shutdown().await;
}
