# Permissions

Borrowed from opencode, simplified. A small, general tuple model that covers approval, allow-lists, and doom-loop gating.

## The tuple

```
Rule = { permission, pattern, action }
action ∈ { "allow" | "ask" | "deny" }
```

- **`permission`** — a tool name (`cell.exec`, `file.author`) or a synthetic name (`network`, `doom_loop`, `commit`).
- **`pattern`** — a wildcard against the target (file path, host, command, skill name).
- **`action`** — what to do when matched.

Rules are evaluated most-specific first (longer pattern wins). First match decides.

## Layered rulesets

Skope merges rules from three sources:

1. **Built-in defaults** — wired into the binary per autonomy level.
2. **Project config** — `.skope/config.toml` per-project rules.
3. **Session state** — rules added via WebSocket during a session (e.g. user clicks "always allow").

Most-specific wins; within equal specificity, session > project > built-in.

## Tool flow

Every tool that touches the world calls into the permission system before doing its work:

```
tool.execute(args) ─→ permission.check(name, pattern_inputs) ─→
   allow  ─→ proceed
   deny   ─→ throw DeniedError (append to notebook as error)
   ask    ─→ daemon emits approval_required event
            wait for first client response
            allow / deny / always
```

The `always` response adds a new rule at session scope (with `allow` action) that covers the request.

## Cascade reject

If the user rejects one pending approval, **all pending approvals in the same session reject**. Prevents zombie state where the user denies one cell but more are queued behind it.

After a cascade reject, the agent receives the rejection (plus any user feedback string) and decides what to do next — usually re-plan.

## Permissions in the protocol

Approval request (server → client):
```jsonc
{
  "event": "approval_required",
  "request": {
    "id": "r1",
    "permission": "file.author",
    "patterns": ["src/features.py"],
    "always_patterns": ["src/**"],
    "metadata": {
      "path": "src/features.py",
      "diff": "@@ ..."
    }
  }
}
```

Response (client → server):
```jsonc
{"op": "approve", "request_id": "r1", "decision": "once"}
{"op": "approve", "request_id": "r1", "decision": "always"}
{"op": "deny",    "request_id": "r1", "reason": "wrong path"}
```

## Persistence

Granted `always` rules persist to `.skope/permissions.json`:

```json
{
  "rules": [
    {"permission": "file.author", "pattern": "src/**", "action": "allow"},
    {"permission": "network",     "pattern": "huggingface.co:443", "action": "allow"}
  ]
}
```

Restart loads these; deleting the file resets approvals.

## Built-in defaults (sketch)

L1 (review):

```
cell.exec      *              ask
file.author    src/**         ask
file.author    experiments/** ask
file.author    plan/**        ask
file.author    *              deny
file.edit      *              ask    (same path rules apply via metadata)
commit         *              ask
network        *              ask
read           *              allow
read           *.env          ask
doom_loop      *              ask
skill          *              allow
```

L2 (default) flips `cell.exec`, `file.author` (within the allow-list), `file.edit`, and `commit` to `allow`. Network stays `ask`, but the agent batches host approvals at plan-time so users approve a list once per plan.

L3 (yolo) also flips `network` to `allow` once a host has been touched in the session, and drops `doom_loop` to `allow` (log only, no pause).

## What's not a permission

- **Loop-internal decisions** (replan, doom-loop detection, compaction triggers) are not permission events. They're agent logic.
- **Notebook reads** are not gated. Reading the notebook is implicit.
- **Kernel internal events** (stdout chunks, display data) are not gated. Only tool calls are.

## Open questions

1. **Permission scope per skill**. Some skills (e.g. `audit-data`) need broad read; others (e.g. `iterate-ml-experiment`) want to write `plan/`. (Lean: skills don't carry permissions; they invoke tools that have their own gates.)
2. **Feedback strings on deny**. opencode lets the user send a correction message back to the model on reject. Useful. (Lean: yes, include `reason` string and inject into next LLM call as system message.)
3. **Per-host network approval UI** when the agent's plan declares 5 hosts. (Lean: single "approve all 5" button in plan view; per-host approval if user clicks "review".)
