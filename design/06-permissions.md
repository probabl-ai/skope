# Permissions

A small, general gate model that wraps every world-touching tool. The
behavior matrix is driven by the current autonomy level (L2/L3) plus a
small set of session and persisted rules.

## What a gate decides

Every tool that touches the world calls:

```
gate.check(tool, scope, request) -> Allow | NeedsPrompt | Deny
```

- **`tool`** — a tool name (`cell_run`, `file_create`, `file_edit`,
  `file_delete`, `file_move`, plus the read-only `read`/`glob`/`grep`).
- **`scope`** — a tool-specific string. For file tools it's the workspace-
  relative path. For `cell_run` it's `"*"`.
- **`request`** — the live request the model made, including any
  `require_approval: true` flag the model set on its own.

Three sources contribute to the decision (most specific first):

1. **Persisted "always" rules** in `daemon/permissions.json`.
2. **Session rules** added at runtime ("allow this session").
3. **Built-in autonomy table** for the current level.

If any rule says `allow` or `deny` it short-circuits. Otherwise the
built-in table runs. If the model set `require_approval: true`, the
result is upgraded to `NeedsPrompt` even when the table says `allow`.

## Built-in matrix

```
                       L2 (default)             L3 (yolo)
read / glob / grep     allow                    allow
cell_run               allow                    allow
file_create            allow* / deny outside    allow* / deny outside
file_edit              allow* / deny outside    allow* / deny outside
file_move              allow* / deny outside    allow* / deny outside
file_delete            ask                      allow
require_approval:true  ask                      ask
out-of-allow-list path deny                     deny
```

`allow*` means allowed only when the scope path is in the writable
scope (the whole workspace by default, or the configured `writable`
list). Paths outside it are a hard `deny` at every level — never a
prompt.

## Decisions a prompt can return

When the gate emits `NeedsPrompt`, the daemon broadcasts a
`permission_pending` live event with a `request_id`, appends a
`permission_request` journal entry, and waits for any client to
respond. The first client wins.

```jsonc
{"op": "approve_permission", "request_id": "r1", "decision": "allow_once"}
{"op": "approve_permission", "request_id": "r1", "decision": "allow_session"}
{"op": "approve_permission", "request_id": "r1", "decision": "allow_always"}
{"op": "approve_permission", "request_id": "r1", "decision": "deny"}
```

- `allow_once` — proceed with this single call.
- `allow_session` — add an in-memory rule covering `(tool, scope)`.
- `allow_always` — persist the rule to `daemon/permissions.json`.
- `deny` — abort the tool call; the agent receives the denial as the
  tool result.

Each response also appends a `permission_decision` entry so the
journal records what happened.

## Persistence

```json
{
  "rules": [
    {"tool": "file_create", "scope": "src/**", "action": "allow"},
    {"tool": "file_delete", "scope": "experiments/**", "action": "allow"}
  ]
}
```

Restart loads these; deleting the file resets approvals. v0 stores only
"allow always" rules — no persisted denials, no skill-specific scopes.

## Writable scope

The whole workspace is writable by default, minus the block-list dirs
below. Set `writable` in `~/.skope/config.json` to a list of literal
files or `dir/` prefixes to clamp writes to specific subtrees:

```json
{ "writable": ["src/", "notebooks/", "pyproject.toml"] }
```

Reads are not restricted by path (apart from a small block-list for
`.git/**`, `.skope/**`, `.venv/**`, `target/**`, `node_modules/**`,
and dotfiles under hidden directories). `.skope/` is excluded because
that's skope's own state: the journal is surfaced through the
context builder, not through raw file reads.

## What's not a permission

- **Loop-internal decisions** (doom-loop detection, compaction triggers)
  are not permission events.
- **Journal reads** are not gated.
- **Kernel internal events** (stdout chunks, display data) are not gated.
  Only tool calls are.

## Open questions

1. **Feedback strings on deny**. opencode lets the user send a
   correction message back to the model on reject. Useful. (Lean: yes,
   include `reason` string and surface it in the next tool_result.)
2. **Cascade reject** — if one approval is denied, should pending
   approvals from the same agent run also auto-deny? (Lean: yes, to
   prevent zombie state.)
