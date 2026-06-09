# Skills

Skills are markdown files that encode methodology. The agent loads them on demand.

Same format as Claude Code / opencode. Compatible with skills-poc2.

## File layout

A skill is a directory with a `SKILL.md` plus optional resources. In a
workspace, skills live under `.agent/skills/` (preferred) or
`.claude/skills/` (fallback when only the Claude Code layout is
present):

```
.agent/skills/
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
  <skill name="audit-data" location=".agent/skills/audit-data">Audit a tabular dataset before any modelling. ...</skill>
  <skill name="iterate-ml-experiment" location=".agent/skills/iterate-ml-experiment">...</skill>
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
2. **Workspace** — `<root>/.agent/skills/*/SKILL.md`; falls back to
   `<root>/.claude/skills/*/SKILL.md` when only the Claude Code layout
   is present.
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
  `SKILL.md` (plus optional `references/`, `templates/`). v0 ships a
  single `example` placeholder skill (with a sibling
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
- User skills come from `~/.config/skope/skills/**/SKILL.md`.
- Precedence is built-in < workspace < user; **same `name` → most
  specific source wins** (later source overrides earlier).
- Project-config paths (`daemon/config.toml`) are **deferred**; there is
  no config.toml in v0.
- A single `skills.enable_builtins` boolean in `~/.skope/config.json`
  (default `true`) suppresses the built-in layer; workspace and user
  skills are unaffected. See `SkillsSettings` in `src/config.rs`.

### Authoring a built-in skill

To ship a new built-in:

1. Create `src/skills/builtin/<name>/SKILL.md` with the YAML frontmatter
   block (`name`, `description`, optional `allowed-tools: [...]`)
   followed by the markdown body.
2. Pick a `name` that is short, stable, and unique within the built-in
   set. Workspace and user layers can override by `name` — collisions
   silently shadow built-ins, which is the intended escape hatch for
   per-workspace customisation.
3. Keep `description` to a one-line tier-1 summary. Newlines in the
   frontmatter description are folded to spaces by the
   `<available_skills>` renderer (`render_skills_block` in
   `src/agent/context.rs`), so multi-paragraph descriptions are wasted.
4. Optional: add sibling resources under `references/` / `templates/` /
   etc. Any non-`SKILL.md` file in the skill directory appears under
   `<skill_files>` when the skill loads; the model reads them via the
   normal `read` tool only when the body refers to them.
5. Rebuild the binary. `include_dir!` re-walks the directory at compile
   time — no registration step, no allow-list. A skill author who
   prefers an on-disk crib sheet finds the same procedure in
   `src/skills/builtin/README.md`.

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
