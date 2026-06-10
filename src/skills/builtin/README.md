# Built-in skills

Each subdirectory here is a single skill, embedded into the binary at
compile time via `include_dir!`. Skills follow the
[agentskills.io specification](https://agentskills.io/specification):
a directory with a `SKILL.md` and optional `scripts/`, `references/`,
or `assets/` subdirectories. Sibling files are referenced from the
body using relative paths and loaded on demand via the normal `read`
tool — they are not enumerated at activation time.

To add a new built-in:

1. Create `<name>/SKILL.md` with YAML frontmatter. The `name` field
   must match the directory name (lowercase a-z, 0-9, hyphens; no
   leading/trailing/consecutive hyphens; ≤ 64 chars):

   ```markdown
   ---
   name: <name>
   description: |
     One-line tier-1 summary describing what the skill does and when to
     use it. Newlines fold to spaces in the <available_skills> block.
   allowed-tools: read cell_run         # optional, space-separated
   license: Apache-2.0                  # optional
   compatibility: Requires Python 3.14+ # optional, ≤ 500 chars
   metadata:                            # optional, string-to-string
     author: probabl-ai
     version: "1.0"
   ---

   # <name>

   Markdown body. See `design/07-skills.md` for author-side conventions
   (stop conditions first, pre-flight checklist, defer to sibling
   skills by name). Reference siblings by relative path:

       See [references/REFERENCE.md](references/REFERENCE.md) for ...
   ```

2. Pick a `name` that's short, stable, and unique within the built-in
   set. Workspace (`<root>/.agent/skills/`) and user (`~/.agent/skills/`
   or `~/.claude/skills/`) layers override by `name` — collisions
   silently shadow built-ins. That's the intended escape hatch for
   workspace customisation.

3. Optional: add sibling resources under `scripts/`, `references/`,
   `assets/`. Reference them from the body using relative paths; the
   agent reads them on demand once the body directs it to.

4. Rebuild. `include_dir!` re-walks at compile time; no registration.

This `README.md` lives at the top level of `builtin/` — discovery only
iterates subdirectories, so the file is ignored at runtime. It is here
as a crib sheet for authors, not as a skill.

Users can disable the entire built-in layer with
`{"skills": {"enable_builtins": false}}` in `~/.skope/config.json`. The
workspace and user layers continue to load.
