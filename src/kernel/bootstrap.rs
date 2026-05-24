//! Inline Python program passed via `python3 -c`.
//!
//! No `.py` file is ever written to disk. The kernel boot sequence:
//!
//! 1. Stdout is line-buffered JSON envelopes. We re-bind `sys.stdout` /
//!    `sys.stderr` to wrappers that emit `{"kind":"stdout"|"stderr", ...}`
//!    envelopes during cell execution; outside cells they're routed to the
//!    real fd 2 so noisy interpreter output goes to the daemon's tracing.
//! 2. Emit a `ready` envelope once initialization is complete.
//! 3. Read commands one JSON object per line from stdin; dispatch.
//!
//! Introspection is implemented as a small ordered table: each function
//! takes a Python value and returns either `None` ("not my type") or a
//! dict that goes into the `introspection` field of the `Return` envelope.
//! Add new types by appending to the table; never import a library that
//! the user hasn't already imported themselves.

/// The full Python program. Passed as a single argv element via `-c`.
///
/// Indentation is significant — keep this literal raw.
pub const PYTHON: &str = include_str!("bootstrap.py.txt");
