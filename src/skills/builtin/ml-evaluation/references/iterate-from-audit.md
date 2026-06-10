# Iterate from the audit digest

Source the **next** ML experiment proposal by reading the audit
digest at `scratch/audit/<stem>/audit.md` (produced by the
`audit-pattern.md` flow). For every row in the digest's
`## Checks summary` whose `severity` is `issue` or `tip`, draft a
Backlog row whose `Item` is the mitigation the docs recommend.

Stops at "Backlog candidates returned"; never writes per-experiment
design notes, never picks the "winning" finding — the user picks via
the backlog.

## What this consumes

- **`## Checks summary`** — a DataFrame whose rows each have `code`,
  `severity` (`passed` / `issue` / `tip`), and `documentation_url`.
  Each `issue` / `tip` row → one Backlog candidate, with the
  `documentation_url` driving the `Item` text.
- **`## Metrics summary`** — task-appropriate headline metrics
  (regression / classification / multiclass). Used to ground the
  human summary paragraph ("the run achieved X but the SKD003 check
  flagged Y"). Does not drive Backlog rows on its own.

Nothing else. Deeper accessors (residuals, importance, calibration)
are out of scope here — they belong inside a fresh experiment, not
in the sourcing step.

## Why read the digest, not re-walk the Project

The audit already opened the Project, loaded the report, called the
two accessors, and rendered the output as markdown. Re-doing that
work here would duplicate cost, risk drift between two walks, and
require Project credentials this step shouldn't need. Reading the
digest as text is cheaper and deterministic.

## Stop conditions

- **Don't write `journal/` files** from this step. Backlog candidates
  are returned as conversation text; skope's `backlog` tool or the
  user owns the durable write.
- **Don't re-open the skore Project.** The audit already did. Reading
  the digest as text is the contract. If the digest is missing,
  re-execute the audit runner first (see `audit-pattern.md`); never
  call `project.get(...)` from here.
- **Only `## Checks summary` rows drive candidates.** The metrics
  summary is context for the human paragraph; it does not produce
  candidates on its own.
- **Dedup against existing Backlog by source citation.** Read the
  backlog before emitting; skip any candidate whose source already
  appears.
- **Don't author acceptance criteria.** Backlog rows are experiment
  ideas, not goals with target deltas. The user judges the result
  after the run.
- **No Python execution from this step.** Reading the digest is a
  `read` call; following the `documentation_url` is a web fetch if
  available, otherwise ask the user to paste the relevant content.

## Capability gap (skope-specific)

The original `iterate-from-skore` flow followed each check's
`documentation_url` via `WebFetch` to draft the mitigation. **Skope
has no web-fetch tool.** Two fallbacks, in order:

1. If web access is available in the cell context (e.g. `requests`
   library is installed and the workspace allows outbound HTTP),
   fetch the page in a `cell_run` and read the body.
2. Otherwise, ask the user to paste the relevant section of the
   linked page. The check `code` (e.g. `SKD003`) is enough for the
   user to find the right doc.

Mark the candidate explicitly if the mitigation was inferred from
the check code alone (no fetched page).

## The inspection loop

1. **Locate the digest.** Audit digest for the latest `done`
   experiment lives at `scratch/audit/<stem>/audit.md`. If multiple
   `done` experiments exist, default to the most recent.
2. **Read the digest as text** via the `read` tool.
3. **Walk `## Checks summary`.** For every row whose `severity` is
   `issue` or `tip`:
   - Follow `documentation_url` if web access is available;
     otherwise infer the mitigation from the check `code` and note
     the fallback in the candidate.
   - Draft the `Item` from the page's recommended mitigation, phrased
     as a one-line experiment idea.
   - **Citation**: `audit:<stem>:checks.<code>` (e.g.
     `audit:01_baseline:checks.SKD003`).
4. **Dedup against the backlog.** `backlog(op="read")`; drop
   candidates whose citation already exists.
5. **Read the `## Metrics summary`** for context only.
6. **Return** the candidate block.

## Output shape

```
Backlog candidates (from: audit digest of <prev_stem>):
  - Item:    <one-line experiment idea derived from the docs URL>
    Source:  audit:<prev_stem>:checks.<code>
  - Item:    ...
    Source:  ...

Dropped as duplicates (already in Backlog): <N>

Summary:
  <one paragraph: counts, top 2-3 highlights, headline metrics for
  context, doc URLs of the surfaced checks. Dense, not chatty.>
```

The user then promotes a candidate via the `backlog` tool or
proposes a different direction.

### Empty-checks outcome

If the digest's checks summary has no `issue` / `tip` rows (only
`passed`), return zero candidate rows and a summary that says so
explicitly: "the report looks clean on the checks surface; no
actionable findings on this turn."

### Inaccessible-digest fallback

If the digest at `scratch/audit/<stem>/audit.md` cannot be read,
return zero rows and a summary that explains the access failure.
Don't fabricate findings from memory; don't re-run probes. Recovery
is to re-execute the audit runner.
