//! Permission gate around world-touching tools.
//!
//! `Gate::check` produces one of `Allow | NeedsPrompt | Deny` from the
//! current autonomy level, session rules, persisted rules, and any
//! model-issued `require_approval` flag. When a prompt is needed the
//! `Prompter` broadcasts a `PermissionPending` live event and awaits the
//! first client to approve via `Op::ApprovePermission`.
//!
//! See `design/06-permissions.md` for the behavior matrix.

pub mod autonomy;
pub mod gate;
pub mod prompt;
pub mod store;

pub use autonomy::Autonomy;
pub use gate::{Decision, Gate, GateOutcome, PermissionRequest};
pub use prompt::Prompter;
pub use store::PermissionStore;
