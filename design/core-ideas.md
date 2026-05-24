# skope — core ideas

A single-binary, LLM-native notebook with a built-in agent. Sandboxed
Python execution, plan-first agentic workflow, no MCP, pure CodeAct.

This document captures the design ideas that came out of the planning
sessions. It is intentionally not a code spec — it is the conceptual
foundation we want to preserve across implementation iterations.

---

## What skope is

- **One binary.** You run `skope` and you get a notebook UX in your
  browser with an embedded agent. There is no separate CLI tool, no
  daemon to install, no Jupyter to launch.
- **A notebook, not a CLI.** The notebook is the product surface. The
  kernel, the sandbox, and the agent are implementation details.
- **LLM-native from the beginning.** The agent is not a plugin. The
  protocol, the result envelopes, the audit trail are all designed
  with the agent as a first-class consumer.
- **CodeAct style, no MCP.** The agent's only tool is "run code". No
  external tool registry, no MCP server. Every action is Python code
  executed in a confined kernel.

---

## What skope is not

- Not a `.ipynb` compatibility layer. We do not preserve the Jupyter
  wire protocol, file format, or extension ecosystem.
- Not a multi-tenant cloud service. One host, one user, one binary.
- Not a CLI for scripting other tools. `skope` is the notebook.
- Not a multi-language runtime in v0. Python only. Rust cells and
  other languages are out of scope until v1+.

---

## Architectural pillars

### 1. One long-lived, sandbox-confined Python kernel per session

A single Python process per session, started under our own Landlock
+ seccomp confinement. Warm imports happen once at session start.
Cells run linearly against the same `__main__` namespace, like a
Jupyter kernel — but every syscall has been kernel-filtered.

### 2. Our own sandbox crate (no sandlock dependency)

Sandlock's `fork(N)` primitive is map-once-per-template — built for
batch fan-out, not for an interactive long-lived session that
services many command rounds. After deep evaluation we concluded:

- Reusing sandlock means fighting its grain.
- Re-implementing the supervisor (HTTP ACL, port virt, COW FS, vDSO
  patching) is too big a scope.
- But re-implementing **just Landlock setup + seccomp deny filter**
  is small (~1000–1500 LoC of Rust) and gives us exactly what we
  need without `#[doc(hidden)]` dependencies or upstream coupling.

So we build our own minimal sandbox crate. We use `rust-landlock`
and `seccompiler` directly. No external supervisor process. The
kernel is just `fork(2) → confine → execve("python3", ...)` with
fds 3/4 inherited as the command/result channel.

### 3. Plan-first agent loop

The agent does **not** drive the notebook step-by-step from the
user's first instruction. Instead:

1. User instructs.
2. Agent produces a **plan** — an ordered list of proposed cells
   with rationale.
3. User reviews, edits, approves the plan.
4. Agent executes the plan cell-by-cell, feeding structured result
   envelopes back as conversation turns.
5. Per-cell confirmation by default; auto-run-N toggle when the user
   is ready.

This shape matches how an LLM should be allowed to operate in a
stateful system: think first, then act, with the human in the loop
at the decision points that matter.

### 4. Default-safe, customizable per session

Default confinement is a "safe Jupyter":

- read system libs (`/usr`, `/lib`, ...)
- write only inside the session workspace
- no outbound network
- memory cap, process cap, deterministic seeds

The user can widen on a per-session basis. Per-cell overrides are
restricted to **narrowing only** — a cell can deny more, never allow
more than the session permits. This prevents a prompt-injection from
quietly broadening permissions inside a single cell.

### 5. Per-host network approval, with session memory

When agent code (or user code) wants to reach the network, the UI
shows a modal: "agent wants `huggingface.co:443` for this step —
allow?". Approvals can be one-shot or session-sticky.

For agent plans, network requests appear as a dedicated step type
within the plan. The user approves them at plan-approval time, not
mid-execution — fewer interruptions during auto-run.

### 6. Embedded web UI

The binary serves a small SPA on a localhost port and opens the
user's browser. No terminal UI in v0 (deferred). Web is chosen for
the presentation flexibility we'll need later (real plot rendering,
DataFrame views, syntax-highlighted code editor). Frontend stack
TBD; smallest viable bundle (Svelte or vanilla TS, leaning Svelte).

### 7. Forking deferred from v0

The most interesting idea from the initial discussion — explicit
checkpoints, fork-from-state, parallel fan-out — is **explicitly
deferred** from v0. The branching primitive (Rust `fork(2)` with
discipline, CRIU, or hybrid) is the hardest design decision in the
project, and we want real workload data before locking it in. v0
ships linear notebook only.

---

## Why these choices, in one paragraph each

### Why our own sandbox instead of sandlock

Sandlock's intended pattern is one `Sandbox::run` per code action,
or `Sandbox::fork(N)` for one-shot batch fan-out. Its `init_fn` is
`FnOnce` (consumed on first use), its template `_exit(0)`s after
the first `fork(N)` returns, and there is no public restore-from-
checkpoint primitive. The MCP agent example in sandlock's own repo
runs `Sandbox::run([python3, -c, script])` per tool call — fresh
process every time. That model loses warm imports and is not what
we want for interactive notebook UX. The minimum confinement
primitives we actually need (Landlock filesystem + network rules
plus a seccomp deny filter) are small enough to own outright. We
revisit this decision if sandlock grows a long-lived-template API
or if we end up wanting its supervisor features (HTTP ACL, port
virtualization, vDSO patching).

### Why plan-first agent

CodeAct works best when actions are deliberate. A plan-first loop
makes the agent's reasoning visible to the user *before* code runs,
which is exactly when feedback is cheapest. It also turns "approve
this plan" into a single coarse-grained safety review instead of
per-cell confirmations that desensitize the user.

### Why linear-only v0 with forking deferred

Forking is a tar pit of trade-offs (fork-vs-CRIU-vs-namespace-
snapshot, threading hazards, RAM cost, durable artifacts). Picking
the wrong primitive now would constrain everything downstream.
Linear-only v0 is honest, ships, and lets us pick the branching
primitive when we have actual usage signal.

### Why no MCP

CodeAct is the simpler, more powerful primitive. Everything an MCP
tool can do, a Python cell can do — with full control over the
input shape, the output shape, error handling, and composition.
MCP adds an indirection that doesn't pay rent in our setting.

### Why we report effects, not just stdout

An LLM driving a notebook needs to know not just *what was printed*
but *what the cell did*: which files changed, whether the network
was touched, whether a subprocess was spawned. This audit trail is
the cheapest way to give the agent grounded context about the
state of the world, and it's what makes long-running agentic
sessions reasoning-tractable instead of opaque.

---

## Component overview

A workspace of small, single-purpose crates that compile into one
`skope` binary.

- **`skope`** — the binary; wires everything together.
- **`skope-sandbox`** — the confinement crate. Landlock + seccomp +
  process spawning. `SandboxBackend` trait with a Linux impl and a
  macOS dev-mode impl (no confinement, loud red banner).
- **`skope-runtime`** — a Python package (shipped as bytes in the
  binary via `include_bytes!`). The long-lived kernel loop reading
  commands on fd 3, writing results on fd 4. Provides `display()`,
  `return_value()`, captures stdout/stderr per cell.
- **`skope-core`** — sessions, cells, result envelopes, value
  store, effects accumulator, presenter trait (stub in v0).
- **`skope-agent`** — `LlmProvider` trait, OpenAI-compatible HTTP
  client, plan generator, action parser, plan executor.
- **`skope-web`** — axum server, WebSocket JSON-RPC, embedded SPA
  assets.
- **`skope-store`** — append-only JSONL crash log + in-memory cell
  list. Format-agnostic so we can swap when we design the real
  on-disk format.

---

## The kernel protocol (sketch)

The Rust supervisor and the Python kernel communicate over two
inherited file descriptors with newline-delimited JSON.

**fd 3 (supervisor → kernel):**

```
{"op": "exec",     "code": "df = pd.read_parquet('/data/x.parquet')"}
{"op": "shutdown"}
```

**fd 4 (kernel → supervisor):**

```
{"ok": true, "stdout": "...", "stderr": "",
 "return": {"type": "pandas.DataFrame", "shape": [10000, 12], "preview": "..."},
 "displays": [],
 "duration_ms": 73}
{"ok": false, "error": {"type": "KeyError", "msg": "...", "traceback": "..."}}
```

The protocol stays small and obvious. Rich presenters extend the
`return` and `displays` shape later without breaking the envelope.

---

## Result envelope for the LLM

Every cell produces a structured envelope. The agent never sees raw
process state — it sees this object:

```json
{
  "cell_id": "01J...",
  "status": "ok",
  "duration_ms": 73,
  "stdout": "MSE: 0.124\n",
  "stderr": "",
  "return": {
    "type": "pandas.DataFrame",
    "shape": [10000, 12],
    "preview": "first rows as markdown...",
    "handle": "v-9f1"
  },
  "displays": [
    {"kind": "image/png", "handle": "h-7a3", "preview": "1280x720, 142kb"}
  ],
  "effects": {
    "network": ["api.openai.com:443"],
    "fs_changes": [{"kind": "A", "path": "out/model.joblib", "size": 482113}],
    "subprocess": false
  }
}
```

The full return value or display payload is **not** in this
envelope — only a descriptor with a handle. The agent calls
`value.fetch(handle)` if it actually needs the bytes. This keeps
the agent's context window from being eaten by repr dumps.

---

## Presentation layer (deferred, but designed for)

We are not building rich presenters in v0. We are building the
**seam** for them:

```rust
trait Presenter {
    fn matches(&self, type_descriptor: &TypeDescriptor) -> bool;
    fn present(&self, value: ValueRef, budget: PresentationBudget) -> Presentation;
}
```

A `Presentation` includes a one-line summary, an optional schema,
a budget-aware body (markdown table, ASCII sparkline, plot
description), a `head_preview`, a handle for full fetch, and
suggested follow-ups.

Built-in presenters we want eventually:

- `pandas.DataFrame` / `polars.DataFrame`
- `numpy.ndarray`
- `matplotlib.Figure` — **describe the plot in text first**, then
  ship the PNG handle. The LLM reads the description; the human
  sees the image.
- `sklearn` estimators — hyperparams + feature_importances head
- `torch.Tensor` / `jax.Array`
- skore reports, skrub TableReport (third-party hooks)

User and library-author presenter registration is a v1 feature.

---

## Effects, in v0 specifically

Without sandlock's `policy_fn` (we dropped that dependency) we
report a coarser set of effects per cell:

- **network**: which hosts were accessed (derived from the network
  approval flow — if no host was approved, no connects happened)
- **fs_changes**: diff of the session workspace before/after the
  cell (added, modified, deleted files with sizes)
- **subprocess**: true/false (seccomp denies `execve` by default)

Real syscall-derived effects (per-file reads, per-host connects
including denials) come back when we add a user-notification
seccomp supervisor in a post-v0 milestone.

---

## Default sandbox profile

```
fs_readable      = ["/usr", "/lib", "/lib64", "/bin", "/etc"]
fs_writable      = ["<session-workspace>"]
net_allow        = []                # default-deny
max_memory       = "4G"
max_processes    = 64
random_seed      = 0                 # determinism by default
deterministic_dirs = true
clean_env        = false             # keep PATH, HOME for tool lookup
```

Sessions can widen with a TOML profile. Per-cell overrides only
narrow.

---

## Macos dev mode

macOS lacks Landlock and Linux-specific seccomp. The `dev` backend
spawns the kernel as a plain subprocess with no confinement and the
UI shows a permanent red banner: **UNSAFE: no sandbox**. This is
for developer ergonomics only; the produced sessions are not safe
to share or to trust against adversarial code.

Linux is the production target.

---

## Why the deferred items still shape the design

Things we are not building in v0 still inform the architecture:

- **Branching**: keeps the `SandboxBackend` trait minimal so a
  future fork/CRIU-based primitive can slot under it without
  touching the rest of the system.
- **Presenters**: kept as a trait + stub so adding a real
  presenter is a self-contained patch.
- **Notebook on-disk format**: kept behind a `skope-store` trait so
  the JSONL crash log can be swapped for a real graph format.
- **Custom seccomp handlers** for fine-grained effects: structure
  the effects accumulator as a streaming consumer so adding a
  syscall-event source is additive.
- **Multi-language**: the kernel protocol is language-agnostic. A
  Rust-cell kernel would speak the same fd 3/4 JSON.

---

## Open questions deferred to implementation time

1. Frontend framework (Svelte vs. vanilla TS vs. Dioxus SSR)
2. Which Python interpreter to spawn (system `python3`? pinned
   version? bundled?)
3. `init.py` discovery (session config? workspace convention?)
4. Default model provider configuration (env var? config file?
   settings UI?)
5. Whether the agent can propose network approvals as part of the
   plan (lean: yes, approved at plan-approval time)

---

## Locked decisions, summary table

| Topic | Decision |
|---|---|
| Product shape | Single binary, web UI in browser, agent built in |
| Sandbox primitive | Our own Landlock + seccomp crate; no sandlock dep |
| Kernel model | One long-lived sandbox-confined Python per session, warm imports, linear cell exec |
| Branching | Deferred entirely from v0 |
| Agent autonomy | Plan-first; per-cell confirmation by default; auto-run-N toggle |
| Tooling style | Pure CodeAct, no MCP |
| Model providers | OpenAI-compatible HTTP first; Anthropic later |
| Network policy | Default-deny; per-host approval with session memory |
| Default profile | Safe (read sysdirs, write workspace only, no net) |
| Effects v0 | Coarse: network from approvals, fs from workspace diff, subprocess off |
| Presentation v0 | Stub trait; rich presenters deferred |
| Notebook format | Append-only JSONL for v0; real format designed later |
| macOS | Dev mode, no confinement, loud banner |
| Linux requirement | ≥ 5.13 (Landlock); target ≥ 6.7 for TCP rules |
| Future forking | Reconsider CRIU and Rust-fork-with-discipline when we have real workloads |

---

## Why this is different from "Jupyter + an LLM bolted on"

1. **The kernel is sandboxed by default.** Not after configuration,
   not via a wrapper — at first launch.
2. **The agent is built in.** It is not a separate tool that talks
   to a kernel over a wire protocol. It is part of the binary and
   uses the same internal API the UI uses.
3. **Plan-first is the default agent shape.** Reasoning is visible
   before code runs.
4. **Result envelopes are designed for an LLM.** Effects, typed
   return descriptors, handle-based fetch, budget-aware previews
   — none of it is retrofitted on top of `iopub`.
5. **CodeAct over MCP.** Every action is code; no separate tool
   surface to maintain.
6. **Forking is on the roadmap as a structural feature**, not an
   accident of how kernels happen to share state. When it lands it
   will be designed for agent-driven exploration, not as a way to
   recover from "Restart Kernel and Run All".

---

## Posture toward sandlock

We owe sandlock a design debt: reading its source clarified what
the right shape of the sandbox primitive is for our use case, even
though we chose not to depend on it. If sandlock ever grows a
"long-lived template" / "reusable supervisor" primitive, or if we
want its richer features (HTTP ACL, port virtualization, COW
filesystem, vDSO patching, deterministic time injection), we can
swap our `skope-sandbox` impl for a sandlock-backed one behind the
same `SandboxBackend` trait without touching the rest of the
system.
