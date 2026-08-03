# Script runner (`script_run`)

Status: script behavior retained. Session event names and recovery integration
are superseded by [41](41-typed-session-log.md).

The agent's `cell_run` covers Python that should share state with the
session's long-lived kernel namespace. It does **not** cover scripts on
disk that should run in a fresh process — training runs, batch jobs,
anything you'd type as `python experiments/foo.py` in a terminal.

Until this design landed, the model would reach for that case by
nesting:

```python
import subprocess, sys
r = subprocess.run([sys.executable, "experiments/03_catboost.py"], capture_output=True, text=True)
print("returncode:", r.returncode)
print(r.stdout)
print(r.stderr[-500:] if r.stderr else "")
```

This is bad for four reasons:

1. **No live streaming.** `capture_output=True` blocks until exit, so
   the UI shows a frozen cell and the user can't watch progress.
2. **Re-implements truncation in Python with magic numbers** (`[-500:]`)
   while bypassing the daemon's coalescer + cap layers entirely.
3. **No cancel story.** A `KeyboardInterrupt` against the kernel does
   not reliably kill the grandchild, and the daemon doesn't know the
   subprocess exists.
4. **Pollutes the kernel.** Any `import`s or side effects the script
   triggers live forever in the kernel namespace, even though the user
   wanted "a clean run from a cold start".

`script_run` is the dedicated tool for this case.

## Surface

Agent input (typed; validated at the dispatcher):

```jsonc
script_run {
  "path": "experiments/03_catboost.py",   // workspace-relative .py file
  "args": [],                             // optional positional args
  "timeout_s": 600,                       // optional, default 600, max 7200
  "rationale": "train baseline catboost", // mirrors cell_run
  "require_approval": false               // mirrors cell_run
}
```

Output is the same shape as `cell_run` — a rendered journal entry —
but for a distinct `<script_exec>` kind:

```xml
<script_exec id="…" path="experiments/03_catboost.py" status="ok"
             duration_ms="42135" exit_code="0">
  <stdout>… (≤ 20 head + 20 tail lines, elision marker between)</stdout>
  <stderr></stderr>
</script_exec>
```

Refusals (typed `<tool_error type="…"/>`):

- `not-python` — the path doesn't end in `.py`.
- `not-found` — the file does not exist after canonicalisation.
- `kernel-busy` — another execution (cell or script) is in flight.
- `script-gone` — the supervisor died before producing a result.
- `path-not-allowed` — `..` / absolute / outside the workspace.

## Constraints

- **Python only.** No generalized `subprocess_run`.
- **Workspace venv only.** The daemon picks `python` via the same
  `PythonPath` the kernel uses (`crate::kernel::process::find_python`).
  The agent cannot override the interpreter, `cwd`, or
  `PATH`/`VIRTUAL_ENV` etc.
- **Single execution slot.** Cells and scripts share the
  `cell_in_flight` atomic. At most one Python execution is in flight per
  session at any moment. A script in flight blocks `cell_run` and vice
  versa.
- **Same `PYTHONPATH` augmentation** as the kernel:
  `<workspace_root>/src` is prepended, so the script imports the
  session's `src/<pkg>/…` modules without `sys.path.insert`.

## Process model

Spawn lives in `src/scripts/process.rs` and is intentionally a *simpler
cousin* of `src/kernel/process.rs::spawn`:

- No `pre_exec`, no `dup2(_, 3)`, no `__SKOPE_BARRIER__`. Scripts do not
  speak the kernel envelope protocol; they print and exit.
- `Stdio::null()` for stdin: scripts must not block on `input()`.
- `process_group(0)` + `kill_on_drop(true)`: the child gets its own
  pgid so the daemon can signal the whole subprocess tree (including
  grandchildren) on cancel/timeout without affecting itself.
- `env_remove("SKOPE_PROTOCOL_FD")` — belt-and-braces.
- `current_dir(workspace_root)`.

`ScriptHandle` (`src/scripts/handle.rs`) owns the spawned child plus
three async driver tasks: stdout reader, stderr reader, and a `wait`
driver that emits the terminal `Done` envelope with status + exit code
+ wall-clock duration.

## Session integration

`SessionHandle::script_run` mirrors `cell_run`:

1. Append `EntryKind::ScriptStarted { script_id, path, args }`.
2. `ScriptHandle::spawn` + subscribe.
3. Per-stream `BoundedAccumulator` (32 KiB head+tail cap) and
   `LiveCoalescer` (8 KiB / 25 ms) — reused **verbatim** from the cell
   path; the same elision marker logic and the same live-broadcast fan
   out apply.
4. `tokio::select!` over: subscriber recv, coalescer flush deadline,
   wall-clock timeout, agent-cancel notify. Timeout and cancel each
   call `ScriptHandle::shutdown()` which does SIGINT → 2 s grace →
   SIGTERM → 2 s grace → SIGKILL on the child's pgid.
5. On `Done` (or timeout / abort / supervisor closed), finalize: build
   `ScriptEnvelopeRecord { status, exit_code, stdout, stderr,
   duration_ms }`, append `EntryKind::ScriptExec`, release the exec
   slot.

Live events go out as `LiveEvent::ScriptStdout` /
`LiveEvent::ScriptStderr` → `Event::ScriptStdout` /
`Event::ScriptStderr`. The web UI does not render a parallel "live
script" card in v0; the finalized `<script_exec>` entry shows when the
run completes.

## Permissions

Tool name in the gate is `script_run`; the scope is the
workspace-relative script path. A user can grant
"`allow_session` on `script_run` scope `experiments/*.py`"
independently of cell approvals.

## Journal & rendering

Three new `EntryKind` variants:

- `ScriptStarted { script_id, path, args }`
- `ScriptExec { script_id, path, args, envelope: Box<ScriptEnvelopeRecord> }`
- `ScriptAborted { script_id, reason }` (supervisor died before `Done`)

The `<stdout>` / `<stderr>` blobs on `ScriptExec` go through the same
`render_stream_for_context` (20 head + 20 tail lines) as cells, so the
LLM context payload doesn't blow up across turns. The on-disk bytes
have already been capped at 32 KiB by the `BoundedAccumulator`.

## Cancel and timeout

Three sources of "stop":

1. **Wall-clock timeout** (daemon `tokio::time::sleep_until`).
2. **User cancel** via `Op::ScriptCancel { script_id }`. The `script_id`
   is informational; the daemon only ever runs one script at a time
   and addresses the lone in-flight handle.
3. **Agent cancel** via the existing `cancel_agent` notify.

All three converge on `ScriptHandle::shutdown()`: SIGINT → 2 s →
SIGTERM → 2 s → SIGKILL on the child's pgid. Idempotent.

## What's intentionally out of scope (v0)

- **Inline `code=` mode.** Path-only. For ad-hoc Python use
  `cell_run`.
- **Non-Python executables.** No `subprocess_run`-style generalization.
- **Detached / fire-and-forget jobs.** The tool blocks until exit,
  timeout, or cancel.
- **Parallelism.** One execution slot, shared with cells.
- **Periodic progress entries in the journal.** Only `ScriptStarted`
  + final `ScriptExec` (or `ScriptAborted`) are persisted. Live
  progress goes through the non-persisted live event channel.
- **`.gitignore` filtering of the path.** The agent explicitly named a
  file; gitignore is a search-time concern (`glob`/`grep`), not an
  execution-time one.
