# Skills

Skills are markdown files that encode methodology. The agent loads them on demand.

Same format as Claude Code / opencode. Compatible with skills-poc2.

## File layout

A skill is a directory with a `SKILL.md` plus optional resources
(`scripts/`, `references/`, `assets/` per the
[agentskills.io spec](https://agentskills.io/specification)). In a
workspace, skills live under `.agent/skills/` (preferred) or
`.claude/skills/` (fallback when only the Claude Code layout is
present):

```
.agent/skills/
└── audit-data/
    ├── SKILL.md
    ├── scripts/
    │   └── extract.py
    ├── references/
    │   └── leakage-checks.md
    └── assets/
        └── data-readme.template.md
```

`SKILL.md` has YAML frontmatter and a markdown body. The frontmatter
follows the agentskills.io spec — `name` and `description` are
required; `license`, `compatibility`, `metadata`, and `allowed-tools`
are optional. `allowed-tools` is a **space-separated** string per
spec (our parser also accepts a legacy YAML list with a warning).

```markdown
---
name: audit-data
description: |
  Audit a tabular dataset before any modelling.
  Produces data/README.md with schema, target, groups, leakage findings.
  USE WHEN: a new dataset enters the workspace, or data/README.md is missing.
allowed-tools: read cell_run
license: Apache-2.0
metadata:
  author: probabl-ai
  version: "1.0"
---

# audit-data

## Stop conditions
...

## Pre-flight checklist
...

## Decision flow
...
```

## Two-tier loading

Borrowed from opencode and skills-poc2.

**Tier 1 — summaries in system prompt.** Every turn, the context pipeline injects a `<available_skills>` block listing every discovered skill with its `name`, `description`, and `location`. Cheap (~50 tokens per skill); always available.

```xml
<available_skills>
  <skill name="audit-data" location=".agent/skills/audit-data">Audit a tabular dataset before any modelling. ...</skill>
  <skill name="iterate-ml-experiment" location=".agent/skills/iterate-ml-experiment">...</skill>
</available_skills>
```

**Tier 2 — full content on demand.** When the agent decides to use a skill, it calls the `skill(name)` tool. The tool returns the `SKILL.md` body **verbatim** (no XML envelope), prefixed with a single line that names the skill and its on-disk `location` so the model can anchor relative-path reads:

```
loaded skill: audit-data (from .agent/skills/audit-data)

# audit-data

## Stop conditions
...
```

Sibling files under `scripts/` / `references/` / `assets/` are **not** enumerated at activation — per the spec's progressive-disclosure model, the SKILL.md body references them by relative path and the agent reads them on demand via the normal `read` tool.

## Discovery

Skills are discovered from these locations, in order:

1. **Built-in** — bundled in the binary.
2. **Workspace** — `<root>/.agent/skills/*/SKILL.md`; falls back to
   `<root>/.claude/skills/*/SKILL.md` when only the Claude Code layout
   is present.
3. **User** — `~/.agent/skills/*/SKILL.md`; falls back to
   `~/.claude/skills/*/SKILL.md`.
4. **Project-config paths** — anything listed in `daemon/config.toml`.

Later sources override earlier ones (same `name` → most specific wins).

## Built-in skill set (v0)

Three consolidated skills, ported from skills-poc + skills-poc2,
each a short *router* `SKILL.md` over a rich `references/` set
(progressive disclosure — only the references the agent actually
needs are pulled into context).

- **`ml-pipeline`** — declare the pipeline as a skrub DataOps graph,
  pick the right estimator and encoder, place the X marker correctly,
  avoid leakage, write the smoke test. Merges skills-poc's
  `sklearn-models` + `sklearn-common-pitfalls` + `skrub-encoders`
  with skills-poc2's `build-ml-pipeline` + `smoke-test-ml-pipeline`.
- **`ml-evaluation`** — `skore.evaluate()`, CV splitter choice,
  `report.diagnose()`, threshold tuning, calibration, the read-only
  audit pattern (`audit/NN_*.py` + in-process runner), and the
  iterate-from-audit-digest sourcing flow. Merges skills-poc's
  `skore-evaluation` with skills-poc2's `evaluate-ml-pipeline` +
  `audit-ml-pipeline` + `iterate-from-skore`.
- **`ml-workspace`** — workspace layout (`src/<pkg>/`,
  `experiments/`, `journal/`, `audit/`, `tests/smoke/`, `reports/`,
  `scratch/`), four-way stem pairing, design-note-first iteration
  discipline, ruff + numpydoc style. Merges skills-poc2's
  `organize-ml-workspace` + `iterate-ml-experiment` +
  `python-code-style`.

**Intentionally not shipped as built-ins:**

- `iterate-from-user` — original mechanism relied on `WebFetch`;
  too lossy as a "user pastes content" fallback. Drop in
  `.agent/skills/` if needed.
- `python-env-manager` — skope owns the env (`design/09`); the
  skill's pixi/uv/poetry detection content would actively mislead.
- `data-science-python-stack` — informational taxonomy. Load-bearing
  opinions live in `ml-pipeline` already.

The `example` placeholder skill stays in `src/skills/builtin/` to
keep the embed/loader path under test.

## Permission gating

Skills go through the permission system like tools:

```
skill   audit-data           allow
skill   iterate-*            allow
skill   experimental-*       ask
```

Denied skills are filtered out of `<available_skills>` — the model never sees them.

## Author-side rules

A SKILL.md should:
- Lead with **Stop conditions** so the agent reads them first.
- Include a **Pre-flight checklist** emitted as visible text before code runs.
- Defer explicitly to sibling skills by name (no inlining).
- Cite the relevant `*-api` skill before naming external library symbols.

These are conventions, not enforced — same as opencode.

## Open questions

1. **Hot-reload of skills**: when a SKILL.md changes mid-session, do we re-read? (Lean: yes, on every turn — skills are read fresh during context build.)
2. **Skill versions**: pin to a version per project? (Lean: no v0; track on disk via git.)
3. **Skill commands** (`Skill(name).cmd(...)` shape from skills-poc2)? (Lean: no — skill loads return text; the agent decides what to do.)

## v0 implementation decisions

This section records the concrete choices made when the system was first
built, narrowing the design above where it left room.

### Discovery and storage

- Skills live in a `src/skills/` leaf crate module (parallel to
  `src/backlog/` and `src/plans/`): `types`, `parse`, `discover`.
- **Built-in skills are embedded in the binary** via the `include_dir`
  crate, rooted at `src/skills/builtin/`. Each is a directory with a
  `SKILL.md` (plus optional `scripts/`, `references/`, `assets/`). v0
  ships a single `example` placeholder skill (with a sibling
  `references/about.md`) so the embed/loader path is covered end-to-end
  by tests; the wider catalogue (`audit-data`, `iterate-*`, …) is
  authored later from skills-poc2 and the sklearn/skrub/skore skills.
- Workspace skills follow the [agentskills.io](https://agentskills.io)
  / Claude Code convention: `WorkspacePaths::skills_dir()` returns
  `<root>/.agent/skills` when `<root>/.agent/` exists, else falls back
  to `<root>/.claude/skills` when `<root>/.claude/` exists, else `None`.
  The walk uses plain `std::fs::read_dir` over the resolved directory;
  the `ignore` crate isn't needed because the skills directory is a
  flat one-level deep tree of skill directories.
- User skills follow the same convention at the home root:
  `user_skills_dir()` in `src/skills/discover.rs` returns
  `~/.agent/skills` when it exists, else falls back to `~/.claude/skills`
  when it exists, else `None`.
- Precedence is built-in < workspace < user; **same `name` → most
  specific source wins** (later source overrides earlier).
- Project-config paths (`daemon/config.toml`) are **deferred**; there is
  no config.toml in v0.
- A single `skills.enable_builtins` boolean in `~/.skope/config.json`
  (default `true`) suppresses the built-in layer; workspace and user
  skills are unaffected. See `SkillsSettings` in `src/config.rs`.

### Authoring a built-in skill

To ship a new built-in:

1. Create `src/skills/builtin/<name>/SKILL.md` with the YAML
   frontmatter block followed by the markdown body. Required:
   `name`, `description`. Optional: `license`, `compatibility`,
   `metadata`, `allowed-tools` (space-separated string per the
   agentskills.io spec).
2. Pick a `name` that matches the directory exactly: lowercase a-z,
   0-9, hyphens; no leading/trailing/consecutive hyphens; ≤ 64 chars.
   Mismatches between frontmatter `name` and directory basename are
   skipped at discovery with a warning. Workspace and user layers
   override by `name` — collisions silently shadow built-ins, which is
   the intended escape hatch for per-workspace customisation.
3. Keep `description` to a one-line tier-1 summary (spec max 1024
   chars; longer values truncate at the listing renderer). Newlines
   in the frontmatter description are folded to spaces by
   `render_skills_block` in `src/agent/context.rs`, so multi-paragraph
   descriptions are wasted.
4. Optional: add sibling resources under `scripts/`, `references/`, or
   `assets/`. Reference them from the body using relative paths
   (`See [references/REFERENCE.md](references/REFERENCE.md)`); the
   agent resolves them against the skill's `location` and reads them
   via the normal `read` tool only when the body directs it to.
   Discovery does **not** enumerate these files anywhere.
5. Rebuild the binary. `include_dir!` re-walks the directory at compile
   time — no registration step, no allow-list. A skill author who
   prefers an on-disk crib sheet finds the same procedure in
   `src/skills/builtin/README.md`.

### Frontmatter

- `SKILL.md` is split on the leading `---` fence; the frontmatter is
  parsed with `serde_yaml` into the spec's full schema —
  required `name` and `description`, optional `license`,
  `compatibility` (≤ 500 chars), `metadata` (string→string map), and
  `allowed-tools`.
- `name` is validated against the spec: 1–64 chars, `[a-z0-9-]`, no
  leading/trailing/consecutive hyphens, and **must match the
  parent directory name**. Violations skip the skill with a warning.
- `description` over 1024 chars truncates at the listing renderer with
  a warning (the skill stays usable). `compatibility` over 500 chars
  is dropped with a warning. Both follow the
  [agentskills.io spec](https://agentskills.io/specification) limits.
- `allowed-tools` canonical form is a **space-separated string**. The
  parser also accepts a YAML list or comma-separated string (with a
  warning) for backward compatibility with pre-spec skills. It remains
  advisory metadata in v0 — surfaced to the model but not enforced by
  the gate.
- Parsing is otherwise **lenient** (mirrors the plan/backlog parsers):
  malformed YAML, missing fences, or extra unknown keys never panic;
  the discovery walker records a warning and moves on.

### Tool surface

- One tool, flat input — no op-enum, no sub-commands (open question 3):
  ```
  skill(name)
  ```
- On success it appends a `SkillLoaded { name }` journal entry (the
  entry kind and all three render surfaces already exist) and returns
  the `SKILL.md` body **verbatim** (no XML envelope, no sibling-file
  enumeration), prefixed with a single line that names the skill and
  its on-disk `location`:
  ```
  loaded skill: audit-data (from .agent/skills/audit-data)

  # audit-data
  …
  ```
  The prefix line lets the model anchor relative-path reads of
  `scripts/` / `references/` / `assets/` siblings. Resources stay on
  disk until the body references them and the agent calls `read`
  itself — the agentskills.io progressive-disclosure model.
- New typed tool errors: `UnknownSkill { name }` and `SkillBlocked
  { name }` (permission denied), each with a stable kebab-case
  discriminator like every other `ToolError`.
- The loaded body is carried across turns via the existing
  `ToolCallTrace` rehydration path (so it survives as a `tool_result`),
  and is **not** subject to read-dedupe — skill content is semantically
  meaningful.

### Tier-1 injection

- A context middleware `inject_skill_summaries` prepends the
  `<available_skills>` block, parallel to `inject_env_block` /
  `inject_plan` in `agent::context`, wired in `agent::run` next to those.
- **Permission-denied skills are filtered out of the block** so the model
  never sees a skill it cannot load.
- Workspace `skills/` is hidden from the `<env>` top-level listing (like
  `backlog.md`) so the model reaches for the structured block instead of
  globbing the directory.

### Permission gating (v0)

- Skill loads gate through the same machinery as tools, with a
  `skill <name>` scope.
- **Scope matching is exact-name in v0.** The permission store matches
  `(tool, scope)` exactly today; glob scopes (`iterate-*`,
  `experimental-*`) are deferred until the store grows glob support.
  Until then, `skill <exact-name> allow` rules are the way to persist a
  decision.
- The built-in gate matrix treats `skill` as read-only-ish: auto-allow at
  L2 and L3, with the model still able to set `require_approval=true` to
  force a prompt. Per-name `ask` rules become available once glob scopes
  land.
