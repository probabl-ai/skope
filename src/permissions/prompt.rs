//! Async coordination of pending approvals.
//!
//! The dispatcher holds one `Prompter`. When a tool call needs approval:
//! 1. `request(req)` registers a oneshot, returns the receiver.
//! 2. The transport broadcasts a `PermissionPending` live event with the
//!    request id; the UI shows an approval card.
//! 3. Any client posts `Op::ApprovePermission { request_id, decision }`.
//! 4. `core::ops` calls `resolve(request_id, decision)`; the first call
//!    wins (subsequent calls are no-ops).
//!
//! The prompter does not write journal entries itself; the caller owns
//! that to keep IO concerns layered.

use std::collections::HashMap;
use std::sync::Mutex;

use tokio::sync::oneshot;
use ulid::Ulid;

use crate::permissions::gate::{Decision, PermissionRequest};

/// What `request` hands back to the caller.
pub struct PendingApproval {
    pub request_id: String,
    pub receiver: oneshot::Receiver<Decision>,
}

#[derive(Default)]
pub struct Prompter {
    pending: Mutex<HashMap<String, oneshot::Sender<Decision>>>,
}

impl Prompter {
    pub fn new() -> Self {
        Self::default()
    }

    /// Register a fresh pending approval. The caller awaits `receiver` to
    /// get the user's decision.
    pub fn request(&self, _req: &PermissionRequest) -> PendingApproval {
        let request_id = Ulid::new().to_string();
        let (tx, rx) = oneshot::channel();
        {
            let mut pending = self.pending.lock().unwrap_or_else(|p| p.into_inner());
            pending.insert(request_id.clone(), tx);
        }
        PendingApproval {
            request_id,
            receiver: rx,
        }
    }

    /// Deliver a decision for `request_id`. Returns `true` if a sender was
    /// found and notified, `false` if the request was already resolved or
    /// never existed. First call wins; subsequent calls are no-ops.
    pub fn resolve(&self, request_id: &str, decision: Decision) -> bool {
        let sender = {
            let mut pending = self.pending.lock().unwrap_or_else(|p| p.into_inner());
            pending.remove(request_id)
        };
        match sender {
            Some(tx) => tx.send(decision).is_ok(),
            None => false,
        }
    }

    /// Drop any waiters still pending (e.g. on session shutdown or agent
    /// cancellation). They will observe `Err(_)` on the receiver.
    pub fn cancel_all(&self) {
        let mut pending = self.pending.lock().unwrap_or_else(|p| p.into_inner());
        pending.clear();
    }

    #[cfg(test)]
    pub fn pending_count(&self) -> usize {
        self.pending.lock().unwrap_or_else(|p| p.into_inner()).len()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dummy_req() -> PermissionRequest {
        PermissionRequest {
            tool: "file_delete".into(),
            scope: "src/foo.py".into(),
            rationale: None,
            require_approval: false,
            ..Default::default()
        }
    }

    #[tokio::test]
    async fn request_then_resolve_yields_decision() {
        let p = Prompter::new();
        let pending = p.request(&dummy_req());
        assert!(p.resolve(&pending.request_id, Decision::AllowOnce));
        assert_eq!(pending.receiver.await.unwrap(), Decision::AllowOnce);
        assert_eq!(p.pending_count(), 0);
    }

    #[tokio::test]
    async fn second_resolve_is_noop() {
        let p = Prompter::new();
        let pending = p.request(&dummy_req());
        assert!(p.resolve(&pending.request_id, Decision::AllowOnce));
        assert!(!p.resolve(&pending.request_id, Decision::Deny));
        assert_eq!(pending.receiver.await.unwrap(), Decision::AllowOnce);
    }

    #[tokio::test]
    async fn cancel_all_drops_pending_receivers() {
        let p = Prompter::new();
        let pending = p.request(&dummy_req());
        p.cancel_all();
        assert!(pending.receiver.await.is_err());
    }
}
