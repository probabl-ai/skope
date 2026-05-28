# Skills

Skills are markdown files that encode methodology. The agent loads them on demand.

Same format as Claude Code / opencode. Compatible with skills-poc2.

## File layout

A skill is a directory with a `SKILL.md` plus optional resources:

```
skills/
└── audit-data/
    ├── SKILL.md
    ├── references/
    │   └── leakage-checks.md
    └── templates/
        └── data-readme.md
```

`SKILL.md` has YAML frontmatter and a markdown body:

```markdown
---
name: audit-data
description: |
  Audit a tabular dataset before any modelling.
  Produces data/README.md with schema, target, groups, leakage findings.
  USE WHEN: a new dataset enters the workspace, or data/README.md is missing.
allowed-tools: [read, cell.exec, file.author]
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
  <skill name="audit-data" location="skills/audit-data/">
    Audit a tabular dataset before any modelling. ...
  </skill>
  <skill name="iterate-ml-experiment" location="skills/iterate-ml-experiment/">
    ...
  </skill>
</available_skills>
```

**Tier 2 — full content on demand.** When the agent decides to use a skill, it calls the `skill(name)` tool. The tool returns the full SKILL.md content plus a sampled list of related files in the skill's directory.

```xml
<skill_content name="audit-data">
... full SKILL.md body ...
</skill_content>
<skill_files>
- references/leakage-checks.md
- templates/data-readme.md
</skill_files>
```

The agent then reads referenced files via the normal `read` tool.

## Discovery

Skills are discovered from these locations, in order:

1. **Built-in** — bundled in the binary.
2. **Workspace** — `skills/**/SKILL.md` in the current workspace.
3. **User** — `~/.config/skope/skills/**/SKILL.md`.
4. **Project-config paths** — anything listed in `daemon/config.toml`.

Later sources override earlier ones (same `name` → most specific wins).

## Built-in skill set (v0 plan)

Reanchored from skills-poc2 around skore:

**Lifecycle**
- `audit-data` — produce `data/README.md`
- `build-ml-pipeline` — declare a skrub DataOps pipeline
- `evaluate-ml-pipeline` — run `skore.evaluate`
- `trace-experiment` — capture report + update `plan/PLAN.md`

**Iteration**
- `iterate-ml-experiment` — drive the propose→approve→record loop
- `iterate-from-diagnostic` — source next experiment from skore diagnosis
- `iterate-from-methodology` — audit splitter/leakage/baseline
- `iterate-from-literature` — find papers/blogs
- `iterate-from-user` — talk to the user

**Workspace / tooling**
- `organize-ml-workspace` — scaffold src/, experiments/, plan/, reports/
- `python-code-style` — ruff lint + format

**API references**
- `skore-api` — generated from skore source
- `skrub-api` — public API index
- `sklearn-api` — public API index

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
  `SKILL.md` (plus optional `references/`, `templates/`). The initial
  set is seeded by adapting existing skills (skills-poc2 and the
  sklearn / skrub / skore skills) rather than authored from scratch.
- Workspace skills are discovered under `<workspace>/skills/**/SKILL.md`
  using the `ignore` walker already used by `files::glob`. A
  `WorkspacePaths::skills_dir()` accessor returns `<root>/skills`.
- User skills come from `~/.config/skope/skills/**/SKILL.md`.
- Precedence is built-in < workspace < user; **same `name` → most
  specific source wins** (later source overrides earlier).
- Project-config paths (`daemon/config.toml`) are **deferred**; there is
  no config.toml in v0.

### Frontmatter

- `SKILL.md` is split on the leading `---` fence; the frontmatter block
  is parsed with `serde_yaml` into `{ name, description, allowed-tools? }`.
- Parsing is **lenient** (mirrors the plan/backlog parsers): a malformed
  or missing frontmatter block warns and the skill is skipped, never
  panics. `allowed-tools` is advisory metadata in v0 — it is surfaced to
  the model but not enforced by the gate.

### Tool surface

- One tool, flat input — no op-enum, no sub-commands (open question 3):
  ```
  skill(name)
  ```
- On success it appends a `SkillLoaded { name }` journal entry (the entry
  kind and all three render surfaces already exist) and returns:
  ```xml
  <skill_content name="…">… full SKILL.md body …</skill_content>
  <skill_files>
  - references/…
  - templates/…
  </skill_files>
  ```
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
