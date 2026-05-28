//! Run standalone Python scripts as supervised subprocesses.
//!
//! A `script_run` is conceptually `python <file.py> [args…]` — a fresh
//! process, isolated from the long-lived kernel namespace, with its own
//! stdout/stderr piped back to the daemon. The daemon enforces a
//! workspace-relative `.py` path, picks the interpreter from the
//! workspace venv (the same `PythonPath` the kernel uses), and applies
//! the same `PYTHONPATH` augmentation (`<root>/src`) so the script can
//! `from <pkg>.<mod> import …` exactly as if a cell had spawned it via
//! `subprocess.run`.
//!
//! See `design/23-script-runner.md`.

pub mod handle;
pub mod process;
pub mod proto;

pub use handle::ScriptHandle;
pub use proto::{ScriptEnvelope, ScriptStatusWire};
