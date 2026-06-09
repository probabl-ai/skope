---
name: ml-workspace
description: >
  Decide where ML files live, when to create a new experiment file vs
  edit in-place, keep the journal/experiment/smoke-test/audit
  four-way pairing consistent, apply ruff + numpydoc style after
  `.py` edits. Opinionated: one `# %%` script per experiment, design
  note before code, journal in `journal/JOURNAL.md`, audit files
  read-only against the skore Project.
  TRIGGER when: scaffolding a fresh ML project; deciding new-file vs
  in-place edit; creating `src/<pkg>/{data,features,pipeline,evaluate}.py`,
  `experiments/NN_*.py`, or `journal/NN_*.md` for the first time;
  redirecting `.ipynb` work to a `# %%` script; user asks where
  something should live / how to organize the project / what the
  layout is; after editing any `.py` (run ruff).
  SKIP when the file belongs to an already-populated module; refactor
  inside one file; pipeline shape (→ ml-pipeline); evaluation mechanics
  (→ ml-evaluation).
license: Apache-2.0
metadata:
  source: skills-poc2
  version: "0.1"
---

# ml-workspace

The workspace layout and the discipline that keeps experiments
reproducible: one experiment per file, design note before code, four-
way stem pairing, ruff after edits.

## Stop conditions

- **Detect existing layout first.** If the project already has
  `experiments/`, `notebooks/`, `analyses/`, `audit/`, `journal/`,
  `plans/`, `reports/`, `tests/`, etc — **glue to the existing
  convention**. Don't rename, relocate, or "tidy up".
- **Notebooks are not silent.** Existing `.ipynb` files in the
  experiment folder → ask the user before converting; don't
  auto-rewrite to `# %%` scripts.
- **`scratch/` is read-only against the skore Project.** Probes may
  call `project.get(...)`, `project.summarize()`, walk an existing
  report. They MUST NOT call `skore.evaluate(...)` or
  `project.put(...)`. A `KeyError` from `project.get(key)` means the
  lookup shape is wrong (see `ml-evaluation` audit pattern), not
  that the report is missing.
- **Design note before code.** Before creating
  `experiments/NN_<short>.py`, the matching `journal/NN_<short>.md`
  must exist and be approved by the user.
- **New experiment → new file.** Default to a new file
  (`02_text_encoder.py`, `03_grouped_cv.py`). "Tweak experiment 02"
  → ask the user: new file or in-place edit? In-place overwrites
  the prior skore Project entry under the same key.
- **Run ruff after `.py` edits.** `ruff check --fix && ruff format`
  on the touched files. Docstrings follow numpydoc.

## Workspace layout

```
project/
├── pyproject.toml           # declares src/<pkg>/ as installable
├── <manager manifest>       # pixi.toml / pyproject (uv) / etc
├── src/<pkg>/
│   ├── __init__.py          # exposes PROJECT_ROOT
│   ├── data.py              # loaders, splits, split_kwargs
│   ├── features.py          # transformers, encoders, feature fns
│   ├── pipeline.py          # skrub DataOps learner declaration
│   └── evaluate.py          # CV strategy + optional metric overrides
├── journal/
│   ├── JOURNAL.md           # index + status; durable record
│   └── 01_baseline.md       # one design note per planned experiment
├── experiments/
│   └── 01_baseline.py       # one `# %%` script per experiment
├── audit/
│   └── 01_baseline.py       # read-only audit (see ml-evaluation)
├── tests/
│   └── smoke/               # smoke tests (see ml-pipeline)
├── scratch/                 # agent-only probes (gitignored)
└── reports/                 # skore Project lives here
```

**Deliberately absent:** no `data/` (user-owned), no `models/` (out
of scope). Add later on user request — don't pre-empt.

## Four-way stem pairing

Every experiment is identified by `NN_<short_name>` in four places:

```
journal/NN_<short_name>.md             (design note)
experiments/NN_<short_name>.py         (script)
tests/smoke/test_NN_<short_name>.py    (smoke test)
audit/NN_<short_name>.py               (audit file)
```

By the time the experiment flips to `done` in `JOURNAL.md`, all four
exist. The design note is written first; the script lands on
approval; the smoke test body comes from the `ml-pipeline` skill;
the audit file is placed and executed via the `ml-evaluation` skill
at record-outcome.

## Default ML stack

Reach for these first:

- **sklearn** + **skrub** + **skore** for ML.
- **pandas** *or* **polars** for tabular — ask the user if not
  recorded.
- **pytest** for tests.
- **ruff** for lint+format (template `ruff.toml` ships with this
  skill).

## Decision table — load the reference you need

| You're about to… | → read |
|---|---|
| Scaffold a fresh workspace | `scaffold_steps.md` |
| Pick the skore Project mode (local / hub) | `g_skore_mode.md` |
| Write a design note (`journal/NN_*.md`) | `templates/experiment_design.md`, then `record_outcome.md` for the closing-state shape |
| Record the outcome of a finished experiment | `record_outcome.md` |
| Bootstrap an existing project's environment | `bootstrap.md` |
| Decide between adding a step, branching the module, or new file | `maintenance_modes.md` |
| See how Pre-flight evidence is structured (for skills that emit checklists) | `preflight_evidence.md` |
| Style: run ruff, follow numpydoc | (one-line; the `ruff.toml` template ships here — drop it at repo root) |

## Templates

Drop in as starters; copy and adapt:

- `templates/pyproject.toml` — declares `src/<pkg>/` as installable.
- `templates/src___init__.py` — exposes `PROJECT_ROOT`.
- `templates/src_data.py`, `src_features.py`, `src_pipeline.py`,
  `src_evaluate.py` — module skeletons.
- `templates/experiment.py` — one `# %%` per experiment.
- `templates/experiment_design.md` — design-note template (used in
  `journal/NN_<short>.md`).
- `templates/JOURNAL.md` — the journal scaffolding.
- `templates/ruff.toml` — drop at repo root; rules + format config.

## Style: ruff + numpydoc

After editing `.py`, run:

```python
cell_run("import subprocess; subprocess.run(['ruff', 'check', '--fix', '.'])")
cell_run("import subprocess; subprocess.run(['ruff', 'format', '.'])")
```

or via `script_run` against a `scratch/` driver if you prefer.
Docstrings follow numpydoc — short summary on the first line,
`Parameters` / `Returns` / `Notes` sections, types in the parameter
slot (`x : ndarray`, not type annotations in the signature alone).

## Iteration discipline

Skope's `plan` and `backlog` tools cover short-term state. The
**workspace journal** is the long-term durable record:

- `journal/JOURNAL.md` — the experiment index + per-experiment
  Status block (one row per `NN_<short>`).
- `journal/NN_<short>.md` — the per-experiment design note: what's
  the question, what's the method, what's the headline metric.

Use `references/record_outcome.md` for the closing-state shape; use
`references/maintenance_modes.md` for the three modules-extension
options (parametrize the existing function / add a new one / branch
the module). The full scaffolding 12-step flow is in
`references/scaffold_steps.md`.

## Companion skills

- `ml-pipeline` — pipeline shape, X-marker, encoder/estimator
  choice, smoke test body.
- `ml-evaluation` — `evaluate()`, CV strategy, `diagnose()`, audit
  pattern + runner, iterate-from-audit.
