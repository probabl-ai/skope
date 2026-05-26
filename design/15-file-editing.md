# File editing

At L2 and L3 the agent writes and edits `.py` files autonomously. The mechanics must be safe, observable, and revertable.

## Tools

```
file.author(path, content, rationale)
file.edit(path, old_string, new_string, rationale)
```

Both go through the same pipeline.

## Pipeline (per edit)

```
1. Validate target path against allow-list                 (deny if outside)
2. Verify file was previously read                         (read-before-edit)
3. Compute diff against current content                    (or empty for new)
4. Run ruff syntax check on proposed content               (refuse on parse error)
5. Snapshot pre-state                                      (snapshots/)
6. Permission gate                                         (depends on autonomy)
7. Atomic write: temp file + fsync + rename                (no partial writes)
8. Run ruff format on the result                           (auto-format)
9. (Optional) collect LSP diagnostics                      (return as tool output)
10. Append `file_authored` entry to notebook               (with diff + rationale)
11. Emit `file.edited` event to clients
```

Each step is small. Failures at any step abort the operation cleanly.

## Read-before-edit (enforced at runtime)

opencode trusts the prompt. Skope enforces.

The session tracks read file paths in memory:

```rust
struct EditGuard {
    read_files: HashSet<PathBuf>,
}
```

- `read(path)` adds to the set.
- `file.edit(path, ...)` checks the set; if missing, returns an error to the model:
  `"You must read the file before editing it. Call read(path) first."`
- `file.author(path, content)` for a *new* file (path doesn't exist) bypasses the check.
- `file.author(path, content)` for an *existing* file requires read first.

The model then reads the file and retries. Cheap; eliminates a whole class of "destroyed by overwrite" failures.

## Atomic writes

```
1. Write proposed content to <path>.skope-tmp.<random>
2. fsync
3. rename(temp, target)
```

A crash between steps 1 and 3 leaves the target file untouched. The temp file is cleaned up on next daemon start.

## Conservative replacers (file.edit)

opencode ships 9 fuzzy replacers; whitespace-flexible matching corrupts Python silently. Skope ships **two**:

1. **SimpleReplacer** — exact string match. Fails if not unique.
2. **LineTrimmedReplacer** — match after trimming trailing whitespace per line. Fails if not unique.

Everything else is an error. The model retries with more context.

For larger structural edits, the agent uses `file.author` to replace the whole file (with diff visible in approval).

## Snapshots and revert

Before any file modification, skope snapshots the file's previous content under `snapshots/<step_id>/<relative_path>`. Snapshots chain: each step records its parent so a series of edits can be unwound.

UI exposes "Revert to before this step" on every `file_authored` entry. Reverting:
1. Restores files from snapshot.
2. Appends a `revert` entry to the notebook.
3. Does not modify history.

## Diff in the approval

The permission request includes diff metadata:

```jsonc
{
  "event": "approval_required",
  "request": {
    "id": "r1",
    "permission": "file.author",
    "patterns": ["src/features.py"],
    "metadata": {
      "path": "src/features.py",
      "diff": "@@ -0,0 +1,12 @@\n+def normalize(df):\n+    ..."
    }
  }
}
```

Clients render the diff (unified or side-by-side). The user approves the *diff*, not raw text.

## Path allow-list

Default writable paths:

```
src/**
experiments/**
plan/**
tests/**
data/README.md
pyproject.toml      # for `uv add` only
.gitignore
```

Outside this list, even at L3 the permission is `ask`. Configurable via `state/config.toml`.

## Post-edit feedback

If a language server is reachable (via VS Code's Python extension when running in webview, or a standalone pyright/ruff binary otherwise), skope collects diagnostics on the edited file and adds them to the tool's return value:

```xml
<file_authored path="src/features.py">
  <rationale>...</rationale>
  <diff>...</diff>
  <diagnostics>
    - Line 7: undefined name 'pd'
  </diagnostics>
</file_authored>
```

The agent sees its own errors immediately and can fix them in the next turn.

## Concurrency

Per-path lock in the daemon prevents two concurrent edits to the same file. Other operations proceed normally.

## Commit

Auto-commits are driven by **plan-step transitions**, not individual
edits. Full spec lives in `design/18-git-integration.md`; the short
version:

- On `Planned/Approved → InProgress`: if the working tree is dirty,
  commit existing changes first as `chore: sync before <step-id>`.
- On `InProgress → Done`: stage all and commit with a Conventional
  Commits message derived from the step's `question` and `method`.
  The resulting SHA is stored on `PlanStep.commit_sha`.
- Outside an active plan: no auto-commits. Edits accumulate; the next
  step's sync commit absorbs them.

There is no manual commit tool. The agent commits by advancing the
plan, never by calling a tool directly.

## Open questions

1. **Patch-based vs string-replace for `file.edit`.** Patches are more structural but harder to anchor. (Lean: string-replace with conservative matching; whole-file replace for big changes.)
2. **AST-aware edits** for Python. Cleaner than string match. (Lean: out of scope v0; consider for v1 if string-replace causes pain.)
3. **Pre-commit hooks.** Resolved: hooks run when
   `.pre-commit-config.yaml` is present. If they rewrite tracked files,
   the commit restages once and retries. If hooks still fail, the step
   transitions to `Abandoned` and the failure stderr is surfaced to the
   agent. See `design/18-git-integration.md`.
