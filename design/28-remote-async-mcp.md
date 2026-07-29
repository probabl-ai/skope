# Remote async operation over MCP

Run skope on a Linux box, drive it from a laptop through the MCP bridge, and
treat it as an async data-science worker: start an experiment, walk away,
come back and read status. Extends `design/26-mcp-bridge.md`; no new
architecture.

The bridge as it stands is *synchronous*: every advancing tool blocks until
the run hits a checkpoint, and every long fit blocks the session's single
execution slot. That is the whole gap. Nothing about "remote" needs new code.

## Transport is not skope's problem

`skope mcp` speaks stdio and the daemon binds loopback (`design/03`). The
host places the process on the box however it likes — an SSH command, a
container exec, a systemd unit. skope adds no listener, no bearer token, no
non-loopback bind. `AGENTS.md` § *Protocol* stands: one transport, WebSocket,
plus the existing stdio bridge client.

Consequence to keep in mind: the daemon's authority model is still "access to
the machine = authority" (`design/03`), so the box's own access control is the
security boundary.

## What already works unchanged

- **The kernel outlives the bridge.** `skope mcp` auto-spawns the daemon and
  detaches it (`src/mcp/mod.rs`); the host can restart, the socket can drop,
  the Python namespace survives.
- **The bridge re-attaches durably.** `next_event` reconnects with backoff and
  re-subscribes from its cursor; `Event::Lagged` triggers the same replay
  (`src/mcp/bridge.rs`). A bridge that goes quiet for an hour recovers by
  replay, not by luck.
- **Gates are durable.** A run parked at a gate stays parked; `prime()`
  re-surfaces it to the next bridge.
- **"What happened while I was away" is already reconstructable** from the
  journal: `skope_changes { since }`, `skope_read_cell`, `skope_read_change`,
  `skope_get_plan`.

## Gap 1 — advancing tools block forever

> **Superseded.** This section's remedy — a bounded wait — was reversed once the
> per-client evidence was in: a held call blocks the entire agent turn on a
> client that does not background calls (opencode), and the `2026-07-28` spec
> revision replaces server-initiated waiting with client retries and polled
> tasks. The shipped surface never blocks. See `design/29` § *Callbacks* for the
> evidence and `design/30` for the wire reference; the four tool names are
> `skope_start`, `skope_status`, `skope_resolve`, `skope_stop`. What still holds
> here: the diagnosis that the old bridge could neither report progress nor
> reach the host between calls, and that its socket was read only inside a call.

`Bridge::drain` folds events until a terminal condition with **no deadline**.
A 20-minute fit means one MCP call held open for 20 minutes, and the bridge
reads the WebSocket only *inside* a call, so it can neither report progress nor
reach the host in between. Hosts also abort a call that goes quiet — Claude Code
aborts an idle stdio call after 30 minutes — so an unbounded drain eventually
fails the call instead of reporting anything.

The diagnosis holds; the remedy below does not — see the note above.

Fix: make "still working" a first-class outcome.

- `Outcome.status` gains **`running`** — not terminal, carries `since_id`,
  `narration`, and the `changed` delta folded so far.
- `drain(deadline)` — `tokio::select!` over `next_event()` and a sleep. On
  deadline: return `running`. The cursor only advances as entries fold, so
  nothing is lost or double-counted across calls.
- New tool **`skope_wait { timeout_s? }`** — sends no `Op`, just drains again.
  This is the poll primitive. (`design/29` folds it into `skope_status`.)
- Optional `wait_s` on every tool.
- `RunState` gains `Running`. Refusals stay explicit: `skope_task` refuses
  while running or gated, `skope_resolve` only when gated, `skope_wait` only
  when running.
- `skope_status` reports `running` + elapsed + last narration. It works after
  a bridge restart because `prime()` folds the journal first.

Files: `src/mcp/bridge.rs`, `src/mcp/envelope.rs`, `src/mcp/tools.rs`. No
daemon change.

## Gap 2 — long jobs pin the session

`script_run` blocks until exit and shares `cell_in_flight` with cells
(`design/23`, which deferred detached jobs explicitly). So a training run
pins the execution slot, and the agent loop has to stay alive babysitting it —
burning turn budget to watch a subprocess. The system is only as async as its
longest fit.

Fix: **detached jobs.** A job is a Python script running outside the kernel,
outside the execution slot, addressed by id.

- Agent tool **`job_run { path, args?, rationale, require_approval? }`** →
  appends `JobStarted { job_id, path, args, pid }` and returns the id
  immediately. Reuses `src/scripts/process.rs` spawn (own process group,
  `Stdio::null()` stdin, workspace venv, same `PYTHONPATH`).
- **Not** the `cell_in_flight` slot. Cap concurrent jobs at 4; over that,
  refuse with `job-limit` (a real scheduler is out of scope — see *Deferred*).
- Output goes to `.skope/sessions/<id>/jobs/<job_id>/{out.log,err.log}`, size
  capped, **not** into the journal. `JobFinished { job_id, status, exit_code,
  duration_ms }` is appended when the child is reaped.
- `JobRegistry` on `SessionInner`: id → pid, path, started_at, log paths. No
  database (`AGENTS.md`).
- `Op::JobCancel { job_id }`, mirroring `ScriptCancel`, reusing the
  SIGINT → SIGTERM → SIGKILL ladder in `src/scripts/handle.rs`.
- Agent-side reads: `job_status`, `job_log { job_id, tail_lines? }`.
- **The `<env>` block lists live and recently finished jobs**
  (`src/agent/env_block.rs`). This is what makes async work end to end: the
  agent launches a job, the run *ends*, and a later run ("check the
  experiments") sees the job table at the head of its first message without
  the host having to explain it.
- MCP surface: `skope_jobs`, `skope_job_log`, a jobs summary in
  `skope_status`, and `changed.jobs[]` in the outcome envelope.
- Permissions: gate tool name `job_run`, scope = the script path — same shape
  as `script_run`, so an `allow_session` on `experiments/*.py` covers both.
- `script_run` stays for short foreground runs where the agent wants the
  output in its next turn.

Jobs are children of the daemon and die with it. Re-adopting orphans after a
daemon restart is deferred; a `JobStarted` with no `JobFinished` and a dead
pid reports `status: "unknown"`.

## Gap 3 — unattended runs stall at the first gate

`skope mcp` forces the spawned daemon to **L2** (`src/mcp/mod.rs`), where
every file mutation gates. Unattended, a run stops at the first
`file_create` and waits for a host that isn't there.

Fix: pass autonomy through — `skope mcp --autonomy L3` (default stays L2). At
L3 only plan gates and `file_delete` pause the loop, so one experiment costs
two round trips (approve plan, read result) and runs unattended in between.
The host can still flip levels mid-session with the existing
`skope_set_autonomy`.

Risk to state plainly: remote + L3 + no sandbox means the `writable`
allow-list is the only guard on agent writes. Set `writable` in the box's
config (`README.md`), and treat Landlock + seccomp confinement
(`core-ideas.md`) as the real answer, still outstanding.

## Phasing

| Phase | Change | Scope |
|---|---|---|
| 1 | Non-blocking drain, `running` outcome, `skope_wait`, status | `src/mcp/*` only |
| 2 | `--autonomy` passthrough on `skope mcp` | `src/main.rs`, `src/mcp/mod.rs` |
| 3 | Detached jobs (agent tool + registry + MCP surface) | `core`, `scripts`, `agent`, `fs/journal`, `mcp` |
| 4 | Persist the bridge cursor so restarts skip full replay | `src/mcp/*` |

Phase 1 alone makes remote use tolerable; phase 3 is the feature. Phase 4 is
opportunistic — only worth it once a workspace journal gets long enough that
replay is measurably slow.

Tests, one per phase:

- Phase 1 — `tests/mcp_bridge.rs` (new; the bridge has no integration test
  today): a task returns `running`, then `skope_wait` returns `done` with the
  same cursor continuity.
- Phase 3 — `tests/jobs_e2e.rs`: launch a sleep-and-print job, run a cell
  while it is alive (proves the slot is free), poll to `JobFinished`, assert
  the log tail and exit code.

## Deferred

- **Networked MCP endpoint, auth, TLS, non-loopback bind.** The host owns
  placement and tunnelling.
- **Multiple concurrent agent runs / several live kernels per daemon.**
  `design/25`'s one-active-session model stands; parallelism comes from jobs.
- **Push notification to the host.** Polling only — MCP notifications don't
  reach the model mid-turn.
- **Job scheduling** (queues, GPU affinity, retries). If 4 concurrent jobs
  isn't enough, that is a scheduler and gets its own doc.
- **Artifacts across MCP.** Numbers travel in stdout and skore
  (`design/10`); plots stay on the box.
- **Job survival across daemon restart.**
