# Built-in skills

Each subdirectory here is a single skill, embedded into the binary at
compile time via `include_dir!`. To add a new built-in:

1. Create `<name>/SKILL.md` with YAML frontmatter:

   ```markdown
   ---
   name: <name>
   description: |
     One-line tier-1 summary. Newlines fold to spaces in the
     <available_skills> block; multi-paragraph descriptions are wasted.
   allowed-tools: [read, cell_run]   # optional; advisory only in v0
   ---

   # <name>

   Markdown body. See `design/07-skills.md` for author-side conventions
   (stop conditions first, pre-flight checklist, defer to sibling
   skills by name).
   ```

2. Pick a `name` that's short, stable, and unique within the built-in
   set. Workspace (`<root>/.agent/skills/`) and user
   (`~/.config/skope/skills/`) layers override by `name` — collisions
   silently shadow built-ins. That's the intended escape hatch for
   workspace customisation.

3. Optional: add sibling resources under `references/`, `templates/`,
   etc. Any file in the skill directory other than `SKILL.md` is listed
   under `<skill_files>` when the skill loads.

4. Rebuild. `include_dir!` re-walks at compile time; no registration.

This `README.md` lives at the top level of `builtin/` — discovery only
iterates subdirectories, so the file is ignored at runtime. It is here
as a crib sheet for authors, not as a skill.

Users can disable the entire built-in layer with
`{"skills": {"enable_builtins": false}}` in `~/.skope/config.json`. The
workspace and user layers continue to load.
