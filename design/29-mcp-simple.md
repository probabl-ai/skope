# The simple MCP surface

`design/26-mcp-bridge.md` grew 12 tools, two decision matrices, and a
terminal-condition table the host has to reason about. This note replaces its
**§ Tools** and **§ outcome envelope** with a smaller surface built for
unattended remote use (`design/28-remote-async-mcp.md`). Everything else in 26
still holds: the bridge is a client, it has no LLM and no policy, it folds the
journal, it reconnects and replays from its cursor.

Four tools, three states, one envelope. Nothing else.

## The model

The host asks skope to work, then watches one variable:

```
state = idle | running | gate
```

- **running** → wait (or come back later).
- **gate** → decide.
- **idle** → read the result, start the next thing.

That is the whole protocol. The host never needs to know what `AgentTurn` is,
which events are terminal, or how gates differ internally. `state` is *what
the daemon is doing now* — observable, re-derivable from the journal after any
restart, never event-history-dependent.

A state change reaches the other side one of three ways: a waiting call returns
the envelope, the host polls for it, or — for the two changes that need someone
— skope asks with one standard method. See § *Callbacks*.

## Tools

| Tool | Input | Waits? | Purpose |
|---|---|---|---|
| `skope_start` | `prompt` | yes | Give skope work. Repeatable: one call per task. |
| `skope_status` | — | no | Everything readable, right now. |
| `skope_resolve` | `decision`, `plan?` | yes | Answer the pending gate: `approve` / `deny` / `edit`. |
| `skope_stop` | `job?` | no | Cancel the run, or one job. |

Four tools, four parameters, **no tuning knobs**. Every tool returns the same
envelope.

**The two advancing tools wait; the two others answer at once.** `skope_start`
and `skope_resolve` block until skope reaches its next checkpoint — a gate to
answer, or the run finishing — so their reply is news rather than a receipt.
`skope_status` and `skope_stop` return immediately. The 25-minute ceiling on a
wait is a constant, not a parameter (§ *Callbacks*): nobody can pick a better
number than "tell me when there is something to tell", and a model asked for a
timeout will guess one.

**`skope_status` is the only read, and it takes no arguments.** It carries state,
the pending gate, live jobs, the change delta, and the plan — every step with its
`status` and its one-line `result`. When a run finishes, that *is* the report;
the results are already there, with no second call. Two consequences:

- No log-reading tool and no `tail` parameter. Step results and the run summary
  are where numbers belong (`design/10`, `design/16`), not scraped stdout.
- A *failing* execution attaches its own tail to `since.errors[]` unasked, so the
  one case that genuinely needs raw output needs no call either.

There is no wait tool, no changes-window tool, no autonomy or kernel admin
tool, no direct cell execution. See *Deferred* for why.

## The envelope

```jsonc
{
  "state": "gate",
  "note": "writing the baseline script",        // narration, or why a run ended
  "cursor": "01JB2K…",                          // journal id, for the host's own log

  // present only when state == "gate"
  "gate": { "kind": "plan",                     // "plan" | "write"
            "tool": "plan.create",
            "scope": "",
            "why": "add holdout split",
            "plan_markdown": "# Plan\n1. …" },  // the plan text, plan gates only

  // delta since the envelope this host last received
  "since": { "cells":  [ {"id":"01JB…","ok":true} ],
             "files":  [ {"path":"experiments/01_baseline.py","op":"create","+":40,"-":0} ],
             "jobs":   [ {"id":"j-01JB…","state":"done","exit":0} ],
             "errors": [ ] },                   // failures carry their own tail

  // always: detached jobs still alive, or finished since the last envelope
  "jobs": [ {"id":"j-01JC…","script":"experiments/03_catboost.py",
             "state":"running","elapsed_s":842} ],

  // always: every step, with result filled in once the step is done
  "plan": { "progress": "2 done · 1 in_progress · 1 planned",
            "steps": [ {"id":"01_baseline", "status":"done",
                        "question":"does a logistic baseline beat majority?",
                        "result":"acc 0.79, +0.17 over majority",
                        "refs":["01JB…"], "commit":"a1b2c3d"} ],
            "markdown": "# Plan\n…" },          // only on skope_status replies
  "summary": "catboost won, acc=0.84"           // only when a run just ended
}
```

One field carries a body — `plan.markdown`, and only on `skope_status`.
Everything else is a line or a count, so no reply is large: `steps[].result` is
one sentence per step by construction (`design/16`).

`since` is the delta **since the previous envelope**, which is why there is no
"changes over a wider window" tool: the host already has every previous
envelope in its own context. After a bridge restart `since` starts empty; every
other field is rebuilt from the journal and is complete.

## Callbacks

skope must be able to reach the other side, not only be polled: a gate needs a
decision, a fit finishes at 03:00. **One standard method covers both** —
`elicitation/create` — over a baseline that needs no capability at all: a tool
call that answers slowly.

Read the next line before designing against it: **an elicitation is answered by
the person at the other end, or by their `Elicitation` hook. It never reaches
the host's model.** The standard method whose answer comes from a model is
`sampling/createMessage`, and Claude Code does not document it. So "ask the
other side" means *ask the human*; if the requirement is really "ask the main
agent", the answer is the waiting call below — the model sees the gate in an
envelope and decides with `skope_resolve`.

### The baseline: the waiting call (no client configuration)

`skope_start` and `skope_resolve` block until the state changes, and the host
turns that into a callback by itself: Claude Code moves a main-conversation MCP
call that runs past **two minutes** into a background task, hands the model the
task id immediately, and delivers the result as a task notification when the call
settles (v2.1.212+). The model keeps working meanwhile.

So `skope_start { prompt }` reads as *"start this and tell me when something
needs me"*. The numbers that bound the wait, and set the 25-minute ceiling:

- **Wall clock** — the per-server `timeout` in `.mcp.json`, else
  `MCP_TOOL_TIMEOUT` (default ~28 h). Progress notifications do not extend it.
- **Idle abort** — a call that sends no response and no progress notification
  for the idle window is aborted: 30 min for stdio servers, 5 min for HTTP.
  Hence the 1500 s ceiling, comfortably inside the stdio window with no reliance
  on progress notifications arriving.
- **Progress** — when the host supplies a `progressToken` in a waiting call's
  `_meta`, the bridge emits `notifications/progress` every 30 s with the current
  narration. Best-effort polish: it keeps the idle timer clear and shows the
  user what the box is doing. Correctness never depends on it.

Backgrounding is a host feature, so the bridge does nothing here beyond
answering slowly. It degrades cleanly: a client without backgrounding just
blocks up to the ceiling, which is the behavior of any long-poll.

### The one method: `elicitation/create`

Standard MCP, part of the `2025-06-18` revision the bridge already speaks, and
the only spec method that carries *both* halves of what we need: it states
something and it gets an answer back. Two payloads, one code path.

**Approval.** When a gate opens, skope asks:

```jsonc
{ "jsonrpc":"2.0", "id":"skope-1", "method":"elicitation/create",
  "params": {
    "message": "skope · titanic — approve plan?\n1. baseline …\n2. …",
    "requestedSchema": {
      "type":"object",
      "properties": { "decision": { "type":"string", "enum":["approve","deny"] } },
      "required":["decision"]
    }
  } }
```

`accept` with `decision` maps to exactly the `Op` that `skope_resolve` sends
(§ *Gates*). `decline` is a **deny**. `cancel`, an error, or no reply leaves the
gate **pending** — the safe default, and the state the host still sees in its
next envelope.

**Job done.** Same method, ack-shaped schema:

```jsonc
{ "message": "skope · titanic — job j-01JC… finished, exit 0 (58 min)",
  "requestedSchema": { "type":"object",
    "properties": { "ack": { "type":"boolean" } } } }
```

The answer is discarded; the value is the message reaching a person. If the
answer never comes, nothing breaks — the job's outcome is already in the journal
and in `jobs[]`.

Constraints that shape both payloads: the requested schema must be **flat and
primitive-typed** (no nesting), and the spec forbids using elicitation for
sensitive data. Message text is skope-authored — states, ids, and the plan
markdown the human must read to decide. Never job stdout, never agent prose.

**Only when nobody is waiting.** A waiting `skope_start` / `skope_resolve` call
already delivers the gate to the host, so raising a dialog on top of it would
double-ask. The bridge counts waiting calls and elicits only when that count is
zero — which is exactly the case the method exists for.

That count is why `notifications/cancelled` must be honored rather than
ignored: a host that stops a backgrounded call and gets no acknowledgement
would leave a waiter counted for up to the ceiling, and the gate it was
supposed to be asked about would stay silent. A cancelled call ends its wait,
frees the slot, and sends no reply.

**Gates arrive twice, on purpose.** A gate is both a live
`Event::PermissionPending` and a durable `permission_request` journal entry. The
bridge folds both: whichever lands first sets the gate, and the other is the
same gate. Live events are never replayed on re-subscribe — only journal entries
are — so the durable twin is what keeps a dropped live event from stranding a
run forever.

**Capability-gated.** The bridge inspects `capabilities.elicitation` in the
client's `initialize` params. Absent → no elicitation is ever sent, and the
design reduces to the waiting call and polling, which lose nothing except the
03:00 wake-up. Present → gates and finished jobs also arrive unprompted.

**One open question, to settle by test, not by argument.** Claude Code documents
elicitation as a mid-task request. Whether a dialog appears for an elicitation
sent while *no tool call is in flight* — the case that matters for a job
finishing overnight — is not documented. Verify it before building the job-done
half: run `skope mcp` under Claude Code, let a job finish with the session idle,
see whether a dialog opens. If it does not, the job-done notification degrades to
the waiting call, and the approval half still works unchanged.

Note also that a call blocked on an open dialog is **not** backgrounded by the
host, so an elicitation raised inside a waiting call holds that call open. That
is correct for approval — the run is parked anyway — but it is the reason
job-done is a separate, unsolicited request rather than something folded into a
waiting call's reply.

### What this costs in the bridge

Two changes, both small, both prerequisites for any server-initiated method
(including sampling, if it ever lands).

Today the bridge only reads the WebSocket *inside* a tool call, so it cannot
notice a gate or a finished job while idle:

```
WS ──► pump task ──► State { state, gate, jobs, plan, since, cursor } + Notify
                          │                    ▲             ▲
     elicitation/progress ┘             tools read     tools await change
                          └──► stdout writer (Mutex, shared with tool replies)
```

One always-on task folds journal entries into shared state and raises
elicitations; a tool call reads that state, and an advancing call awaits the
notify with a deadline. stdout gets a mutex because two writers now share it.

Second: stdin stops being a pure request stream. A JSON-RPC message arriving
with an `id` the bridge issued is a **response to us**, not a call — it routes to
a `HashMap<Id, oneshot::Sender<Value>>`, not to the tool dispatcher. Server-side
ids get a `skope-` prefix so they can never be confused with the host's.

## Gates: three decisions, one pending gate

The daemon runs one execution at a time, so at most one gate is ever pending.
The host does not pass a `request_id` — the bridge holds it and validates
against the daemon.

| `decision` | plan gate | write gate |
|---|---|---|
| `approve` | `ApprovePlan{Approve}` | `ApprovePermission{AllowSession}` |
| `deny` | `ApprovePlan{Deny}` | `ApprovePermission{Deny}` |
| `edit` (+`plan`) | `EditPlan` → re-returns the same gate | not applicable |

Two deliberate collapses:

- **`approve` on a write gate means "allow this tool+scope for the session".**
  Unattended runs write the same paths repeatedly; per-write round trips are
  the thing that makes remote use unusable. `allow_once` bought nothing.
- **`allow_always` is gone from the MCP surface.** It persists a rule to the
  box's config across sessions — a config edit disguised as an approval. A
  human does that in the config file.

At L3 (below) the host sees only `plan.create`, `plan.finish`, and
`file_delete`. Roughly two decisions per experiment.

## Autonomy: L3, no knob

`skope mcp` spawns the daemon at **L3**. Unattended operation is the entire
point of this surface, and an MCP-driven daemon that stalls on every
`file_create` is broken by design. A human who wants to supervise uses the web
UI or the TUI against the same daemon — they see the same journal and can
answer gates too (first response wins, `design/03`).

The guard at L3 is the `writable` allow-list (`README.md`), and on a remote box
that is the *only* guard until Landlock + seccomp land (`core-ideas.md`). Set
`writable` on the box.

## Jobs are state, not verbs

Long fits run as detached jobs (`design/28` § *Gap 2*): the **agent** launches
them with its `job_run` tool, the run then ends, and the job outlives it. So the
host has no job-launch verb — it says "train a catboost baseline", gets `idle`
back in a minute, and watches `jobs[]` across later calls. A job that fails
brings its log tail with it in `since.errors[]`; one that succeeds is summarised
by the plan step whose `result` cites it. `skope_stop { job: "j-…" }` kills one.

## Errors

Only three things are `isError`; everything else is a normal envelope.

| Condition | Message |
|---|---|
| `skope_start` while `running` or `gate` | `busy: state=running — call skope_status or skope_stop` |
| `skope_resolve` with no gate pending | `no gate pending (state=idle)` |
| unknown `job` in `skope_stop` | `no job with id …` |

A denied plan, an exhausted turn budget, a rate limit, a failed cell, a job
that exits non-zero: all of those are `state: "idle"` with `note` and
`since.errors[]` filled in. They are outcomes, not protocol errors, and the
host should read them as results.

## Invocation

```bash
skope mcp --workspace /srv/work/titanic
```

stdio, exactly as today (`src/mcp/mod.rs`). Placement on the remote box —
SSH command, container exec, systemd unit — belongs to the host, not to skope
(`design/28` § *Transport is not skope's problem*).

## Implementation delta

Against the code as it stands, this is mostly deletion.

- `src/mcp/tools.rs` — 12 definitions become 4. Delete `skope_read_change`,
  `skope_changes`, `skope_run_cell`, `skope_set_autonomy`,
  `skope_reset_kernel`. Rename `skope_task` → `skope_start` and `skope_cancel`
  → `skope_stop`. `skope_get_plan` becomes the `plan` field of every envelope;
  `skope_read_cell` disappears into `plan.steps[].result` plus the failure tail
  on `since.errors[]`.
- `src/mcp/envelope.rs` — flatten `Outcome` to the shape above; drop the
  `status`/`reason` matrix and `allowed_decisions`.
- `src/mcp/bridge.rs` — `RunState { Idle, Running, Gated }`; the event fold moves
  into a pump task over shared state plus a `Notify`; a tool call reads state and
  optionally awaits a change with a deadline; `resolve` drops its `request_id`
  parameter and maps three decisions.
- `src/mcp/mod.rs` — `serve_stdio` shares its stdout behind a mutex (the pump
  writes through it too) and routes `skope-`-prefixed responses to the pending
  map instead of the dispatcher; spawn autonomy `L3` instead of `L2`.
- `src/mcp/proto.rs` — read `capabilities.elicitation` from the `initialize`
  params; add the `elicitation/create` request and the `notifications/progress`
  sender; rewrite `instructions` for the four tools and the three states.
- New daemon work, all of it from `design/28` § *Gap 2*: `job_run` agent tool,
  the job registry, `JobStarted` / `JobFinished` journal entries, logs under
  `.skope/sessions/<id>/jobs/<job_id>/`, `Op::JobCancel`.

The bridge's plumbing — reconnect, `Event::Lagged` replay, `prime()`, gate
recovery, changeset folding — is unchanged; it moves into the pump as-is.

Tests: extend `tests/mcp_bridge.rs` (new, per `design/28`) with one case per
delivery path — a waiting call that returns on a state change; an
`elicitation/create` written to stdout when a gate opens with no call in flight,
answered on stdin, driving the matching `Op`; and the same gate with a client
that declared no `elicitation` capability, asserting nothing is sent.

## Worked trace

```
skope_start("compare 3 classifiers on data/train.csv")
  → {state:"gate", gate:{kind:"plan", plan_markdown:"# Plan…"},
     plan:{progress:"0 done · 4 planned"}}
skope_resolve("approve")
  → {state:"gate", gate:{kind:"write", tool:"file_create",
                         scope:"experiments/01_baseline.py"}, note:"writing baseline"}
skope_resolve("approve")                       # session-wide for this tool+scope
  # past 2 min the host backgrounds this call and keeps working; the result
  # arrives as a task notification when skope reaches a checkpoint
  → {state:"idle", summary:"launched 3 fits as jobs",
     jobs:[{id:"j-01JC…", script:"experiments/03_catboost.py",
            state:"running", elapsed_s:12}]}
# … 58 min later, session idle, nothing in flight …
← elicitation/create "skope · titanic — job j-01JC… finished, exit 0 (58 min)"
→ {ack:true}                                   # the human is now in the loop
skope_status()
  → {state:"idle", jobs:[{id:"j-01JC…", state:"done", exit:0, elapsed_s:3480}],
     plan:{progress:"4 done", steps:[…,
       {id:"03_catboost", status:"done",
        result:"valid ROC AUC 0.871, best of three", commit:"9f3a1c2"}]}}
skope_start("write up the comparison in reports/")
```

Two decisions, two waiting calls, one unprompted ask. No polling loop, no
timeout chosen, no log read.

## Deferred

- **Direct cell execution over MCP** (`skope_run_cell`). It is a second way to
  execute code, competing with the agent for one slot. Add it back only if
  "peek at `df.shape`" turns out to be a real host need.
- **Diffs and file reads over MCP.** At L3 the host approves direction, not
  diffs, and every plan step is committed (`design/18`). Code review happens
  over git on the box.
- **Autonomy and kernel-reset tools.** The box has a CLI and a TUI.
- **Channel push** (`notifications/claude/channel`). It is the only path that
  reaches the host's *model* unprompted, and it is a Claude Code extension in
  research preview behind an allowlist — a vendor dependency where we chose a
  standard one. Revisit only if reaching the model, rather than the human,
  turns out to be the requirement.
- **Sampling** (`sampling/createMessage`). Standard, but the capability isn't
  documented for Claude Code, so nothing may depend on it. A parked gate is the
  same request with the host in control.
- **Out-of-band notification** (webhook, ntfy, email from the box). The portable
  way to be woken at 03:00 by any client, and it bypasses MCP entirely. Cheaper
  than it looks; add it if elicitation turns out not to fire while idle.
- **More than one concurrent agent run.** `design/25`'s single active session
  stands; parallelism is jobs.
