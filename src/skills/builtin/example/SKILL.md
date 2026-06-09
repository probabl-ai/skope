---
name: example
description: |
  Placeholder skill that exercises the loader path. Demonstrates SKILL.md
  frontmatter, the body section, and how sibling references are surfaced.
  USE WHEN: you want to see what a working skill looks like end-to-end,
  or you are exercising the discovery / tool wiring during development.
allowed-tools: [read]
---

# example

A built-in placeholder skill. It does nothing useful on its own; its
purpose is to keep the embedded-builtin path covered by tests and to
illustrate the on-disk shape for skill authors.

## What a real skill should contain

- **Stop conditions** so the agent reads them first.
- **Pre-flight checklist** emitted as visible text before any code runs.
- Explicit deferrals to sibling skills by name (no inlining).

## See also

- `references/about.md` for a sibling-file example.
