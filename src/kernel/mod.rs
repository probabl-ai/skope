//! Python kernel: subprocess-based execution with structured introspection.
//!
//! Architecture: per-session `python3` child process, long-lived for the
//! whole session. The host writes JSON commands one per line to the child's
//! stdin; the child writes JSON envelopes one per line on its stdout. The
//! child's stderr goes to the daemon's tracing logs.
//!
//! See `design/14-state-and-checkpoints.md` for the kernel's role.

pub mod bootstrap;
pub mod handle;
pub mod process;
pub mod proto;

pub use handle::KernelHandle;
pub use process::{find_python, spawn, KernelStartError, PythonPath};
