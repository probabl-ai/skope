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

- **running** → come back later; `skope_status` says where it got to.
- **gate** → decide.
- **idle** → read the result, start the next thing.

That is the whole protocol. The host never needs to know what `AgentTurn` is,
which events are terminal, or how gates differ internally. `state` is *what
the daemon is doing now* — observable, re-derivable from the journal after any
restart, never event-history-dependent.

A state change reaches the other side by the host asking again, or — where the
client supports it — by skope asking about a gate. There is no held call and no
portable push; § *Callbacks* explains why.

## Tools

| Tool | Input | Purpose |
|---|---|---|
| `skope_start` | `prompt` | Give skope work. Repeatable: one call per task. |
| `skope_status` | — | Everything readable, right now. |
| `skope_resolve` | `decision`, `plan?` | Answer the pending gate: `approve` / `deny` / `edit`. |
| `skope_stop` | `job?` | Cancel the run, or one job. |

Four tools, four parameters, **no tuning knobs and no timeouts**. Every tool
returns the same envelope.

**Nothing blocks.** Every call answers at once with what is true now. An earlier
cut held `skope_start` and `skope_resolve` open until the run reached a
checkpoint, so their reply was news rather than a receipt; § *Callbacks* records
why that was wrong and what replaced it.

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

**There is no portable server→model push in MCP, and there is not going to be
one.** That is the fact the rest of this section is downstream of.

- `elicitation/create` reaches a *human*, is capability-gated, and was
  deprecated in the `2026-07-28` revision (twelve-month removal window).
  opencode does not declare it at all — the capability is commented out in its
  client — so there it is simply rejected.
- `sampling/createMessage` returns to the *server*, never into the host's
  conversation, and is deprecated too.
- `notifications/message` lands in a log pane the model never reads.
- `notifications/progress` is bound to an in-flight request, so it dies with the
  held call, and its content is discarded outright by opencode (an empty
  `onprogress` hook, installed only to keep the timeout alive).
- `notifications/claude/channel` *does* wake the model — and is a Claude Code
  extension in research preview behind an allowlist flag.

The `2026-07-28` revision replaces server-initiated interaction with
**MRTR** — the server answers `resultType: "input_required"` and the *client*
retries with `inputResponses` — and models long work as **tasks** the client
polls. Both are "return, and let the client come back". So the direction of
travel is away from anything that holds a call open.

### What skope does

`skope_start` and `skope_resolve` **return as soon as the op is queued**. The
reply says `state: running`; the host learns the rest by calling `skope_status`,
which never blocks. Our gate → `skope_resolve` round trip is MRTR's shape one
layer up: state the decision needed, return, let the host come back with it.

The first cut held those calls open until the next checkpoint, because a held
call's *return* is the only thing that re-enters a model unprompted. It worked
on Claude Code, which backgrounds a call at two minutes and delivers the result
as a task notification. It is wrong anyway:

- **opencode never backgrounds.** A held call blocks the entire agent turn for
  as long as the run takes.
- Even on Claude Code it costs two minutes of a blocked turn before
  backgrounding rescues it.
- It is the pattern the spec is walking away from.

Deleting the wait took the ceiling, progress notifications, the waiter count,
per-call cancellation, and the state-change watch with it — about 150 lines and
four concepts, all of which existed only to make waiting safe.

### What remains, per client

| | Reaches | Where |
|---|---|---|
| `skope_status` | the host, when it asks | everywhere |
| `elicitation/create` on a gate | a human, if declared | Claude Code; **not** opencode |
| `tools/list_changed` with state in the descriptions | the model's next request | Claude Code and opencode (**not built yet**) |
| out-of-band notification from the box | you | everywhere (**not built yet**) |
| `notifications/claude/channel` | the model, unprompted | Claude Code only (**not built**) |

Elicitation stays because it costs nothing and is the only mechanism available
today that reaches anyone unprompted; nothing depends on it, and a client
without the capability loses only that. The last three rows are the honest
options if being *told* matters more than being able to ask.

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
- `src/mcp/call.rs` (was `bridge.rs`) — `Run { Idle, Running, Gated }`; the event
  fold moves into a pump task over shared state; every tool reads that state and
  returns at once; `resolve` drops its `request_id` parameter and maps three
  decisions.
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

Tests: `tests/mcp_bridge.rs` drives the real binary over real pipes — tool
listing, an instant `skope_status`, every refusal, a gate rebuilt from the
journal alone, and a bridge restart leaving the daemon untouched. Unit tests in
`src/mcp/call.rs` assert every tool answers inside two seconds, which is what
stops a wait from creeping back in.

## Worked trace

```
skope_start("compare 3 classifiers on data/train.csv")
  → {state:"running", note:"run starting"}      # returns at once
skope_status()                                  # a moment later
  → {state:"gate", gate:{kind:"plan", plan_markdown:"# Plan…"},
     plan:{progress:"0 done · 4 planned"}}
skope_resolve("approve")
  → {state:"running", note:"approved"}
skope_status()
  → {state:"gate", gate:{kind:"write", tool:"file_create",
                         scope:"experiments/01_baseline.py"}, note:"writing baseline"}
skope_resolve("approve")                        # session-wide for this tool+scope
  → {state:"running", note:"approved"}
# … the model gets on with something else; the run continues on the box …
skope_status()
  → {state:"idle", summary:"catboost won, valid AUC 0.871",
     plan:{progress:"4 done", steps:[…,
       {id:"03_catboost", status:"done",
        result:"valid ROC AUC 0.871, best of three", commit:"9f3a1c2"}]}}
skope_start("write up the comparison in reports/")
```

With a client that declares `elicitation`, the two gates above also arrive as a
dialog, so the decisions can be made without being asked for:

```
← elicitation/create "skope · titanic — approve plan.create?\n\n# Plan\n…"
→ {action:"accept", content:{decision:"approve"}}   # skope sends the op itself
```

Every call answered at once. Two decisions, two status checks, one unprompted
ask — no held calls, no timeouts chosen, no logs read.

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
