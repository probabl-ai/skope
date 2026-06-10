# Audit pattern

Per-experiment, human-readable, agent-executable narrative of a skore
report — produced by **executing** a bare-expression `# %%` file and
reading the digest. Read-only against the skore Project.

## Where things live

| Path | Durability | Holds |
|---|---|---|
| `audit/<NN>_<short_name>.py` | **Durable** (in git) | The bare-expression cells. Source of truth. Can be opened as a notebook in JupyterLab/VS Code for the rich HTML view. |
| `scratch/audit/<stem>/audit.md` | Ephemeral (gitignored), optional | Per-cell markdown digest: source + stdout + last-expression `repr`. Same content as stdout. |
| Stdout from `run_audit.py` | Captured by the tool | Streamed digest — read directly from tool output. |

`audit/` is *source* (in git). `scratch/audit/` and stdout are
*output*. Never put the source `.py` under `scratch/audit/`.

## Read-only contract

The central rule. Loaded as the first stop condition.

**Allowed in `audit/<stem>.py`:**
- `skore.Project(...)` — open the project the experiment wrote to.
- `project.summarize()` — list `(key, id)` pairs.
- `project.get(id)` — load a specific report by id.
- Every `report.*` accessor.
- Imports from `<pkg>` (read-only inspection).

**Forbidden:**
- `skore.evaluate(...)` — duplicates the report under the same key.
- `project.put(...)` — same.
- Writes outside `scratch/audit/<stem>/`. No `data/`, no `reports/`,
  no edits to `src/<pkg>/`. The audit is a viewer.
- Mutation of `report` that survives the cell (monkey-patching skore).

The runner renders every cell's source + last-expression repr +
stdout to the digest. A forbidden call surfaces as a `put` row in a
later `summarize()` cell, or as an `**error:**` section. The
contract is *visible*, not invisible.

## Stop conditions

- **Read-only.** See § Read-only contract.
- **`project.get(...)` is by id, not key.** For local mode read the
  `"id"` column of `project.summarize()` for the matching key row.
  For hub mode read the id from the URL printed by `project.put()`:
  `https://…/<workspace>/<project>/<type-plural>/<N>` → id is
  `skore:report:<type-singular>:<N>` (drop the trailing `s` —
  `cross-validations` → `cross-validation`, `estimators` →
  `estimator`). Hardcode `REPORT_ID` in the audit file. A `KeyError`
  from `get("<stem>")` means the lookup shape is wrong, not that the
  report is missing.
- **Don't guess skore symbols.** Introspect (`help`, `dir`,
  `inspect.signature` via `cell_run`) any skore symbol you haven't
  used elsewhere this turn.
- **Bare expressions, not `print()`.** The runner captures each
  cell's last bare expression via `result.result` and renders its
  `repr`. `print(repr(...))` lands in stdout instead of the output
  section — mixed and harder to scan. Use bare expressions;
  statement-only cells (variable binding) are fine.
- **One audit file per experiment stem.** No
  `audit_NN_<short_name>_v2.py`. When an experiment is re-run, the
  audit file is **overwritten in place** — same stem.
- **Executed artifacts go to `scratch/audit/<stem>/`**, not into
  `audit/`. Durable is `audit/<stem>.py`; rendered digest is
  ephemeral.

## Execution contract

Place `audit/<NN>_<short_name>.py` from `templates/audit.py`,
substituting the package name and the literal Project init block
copied byte-identical from `experiments/<stem>.py`. Then execute via
the bundled runner:

```
script_run("templates/run_audit.py", args=["audit/<stem>.py"])
```

or, when you also want the digest on disk:

```
script_run(
    "templates/run_audit.py",
    args=["audit/<stem>.py", "scratch/audit/<stem>/audit.md"],
)
```

Always streams the digest to stdout. The agent reads it from the
tool output directly — no separate `read` step required.

## What the digest carries

The runner renders, in order:

- A title line `# Audit: \`<src.py>\``.
- For each cell: cell header (`## Cell N: <first line of source>`),
  the source verbatim, stdout (if any), and the last bare
  expression's `repr` (if any).

Two sections matter for downstream work:

- **`## Checks summary`** — `report.checks.summarize().frame()` rows
  with `code`, `severity` (`passed` / `issue` / `tip`), and
  `documentation_url`. Each `issue`/`tip` is a Backlog candidate (see
  `iterate-from-audit.md`).
- **`## Metrics summary`** — `report.metrics.summarize().frame()`
  with task-appropriate headline metrics. Context for the human
  summary; does not drive Backlog rows on its own.

## When this skill does NOT cover the work

- The audit *file* doesn't exist yet, and the design note isn't
  approved → route to the `ml-workspace` skill (iteration discipline).
- The experiment hasn't been run (no report under that key) → run the
  experiment script first.
- Mining the audit digest to *source* the next experiment → see
  `iterate-from-audit.md` (sibling).
- The `evaluate(...)` call / CV strategy / threshold tuning → see the
  rest of this skill's references.
