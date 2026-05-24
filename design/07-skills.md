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
  <skill name="audit-data" location=".skope/skills/audit-data/">
    Audit a tabular dataset before any modelling. ...
  </skill>
  <skill name="iterate-ml-experiment" location=".skope/skills/iterate-ml-experiment/">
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
2. **Workspace** — `.skope/skills/**/SKILL.md` in the current workspace.
3. **User** — `~/.skope/skills/**/SKILL.md`.
4. **Project-config paths** — anything listed in `.skope/config.toml`.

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
