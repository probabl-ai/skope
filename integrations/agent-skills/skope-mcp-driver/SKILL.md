---
name: skope-mcp-driver
description: Drive Skope or Skore MCP data-science experiments, continue experiment sequences, handle Skope task gates, and observe context rollover. Use when a persistent Skope MCP server is available.
license: Apache-2.0
compatibility: Requires a configured Skope MCP server that exposes task_start, task_status, task_resolve, and task_stop.
metadata:
  author: probabl
  version: "1.0"
---

# Skope MCP Driver

Drive one meaningful data-science experiment at a time through the persistent
Skope agent. Use the Skope MCP tools exposed by the host. The host can prefix
their names, for example `skope_task_status` instead of `task_status`.

## State Loop

Call `task_status` before choosing the next action.

- `idle`: Read the result. Start the next useful experiment with `task_start`.
- `running`: Wait, then call `task_status` again.
- `gate`: Inspect the requested plan or write, then answer with `task_resolve`.
- Never call `task_start` while the state is `running` or `gate`.
- Never call `task_stop` solely because polling took too long.

## Polling

Use direct in-chat polling. Do not create scripts or use the MCP HTTP endpoint.

1. After `task_start` or `task_resolve`, run `sleep 15` with a 20-second Bash
   timeout, then call `task_status`.
2. Continue at 15-second intervals while the plan, note, session, or state is
   changing.
3. After four unchanged `running` responses, poll every 30 seconds with a
   35-second Bash timeout.
4. Reset to 15 seconds when progress resumes.
5. Return immediately on `gate`, `idle`, an error, or a changed `session.id`.
6. After 20 minutes without meaningful progress, report the current status and
   wait for user direction. Do not cancel the task automatically.
7. After three failed status calls, report the failure and stop polling.

Do not narrate routine polling. Report only task completion, gates, errors,
rollover, or material experiment progress.

## Gates

- Approve a plan only when it matches the user's requested experiment and uses
  valid data-science methodology.
- Approve `plan.finish` after checking the reported results.
- Approve writes only when they are necessary, within the user's scope, and
  preserve the project's conventions.
- Deny unrelated, unsafe, or destructive work.
- Edit a plan only for a specific correction.

## Experiment Sequence

Run natural data-science work, not artificial context-filling tasks. Each
`task_start` is one top-level experiment. Choose the next experiment from the
last completed result.

Prefer this sequence when applicable:

1. Inspect the dataset, target, splits, and leakage risks.
2. Build a reproducible baseline.
3. Compare a justified alternative model or feature set.
4. Validate with appropriate temporal, grouped, or cross-validation splits.
5. Assess calibration, thresholds, errors, and relevant subgroups.
6. Test robustness and uncertainty where the decision requires it.
7. Synthesize the evidence and recommend the next action.

Keep models, metrics, validation choices, limitations, and next steps explicit
in each task result. Do not overwrite prior artifacts or rely on transient
kernel state for a later top-level task.

## Context Rollover

After each status response, observe `session.id` and the `context` fields,
especially `observed_tokens`, `usage_ratio`, and `rollover_pending`.

When rollover is pending:

1. Let the active experiment finish normally.
2. Start the next ordinary experiment as a new top-level task.
3. Verify that `session.id` changes.
4. Confirm that prior conclusions and the current plan carried over.
5. Treat the Python kernel as fresh after the handoff.

Do not generate filler solely to trigger rollover.

## Stop Conditions

Stop and report rather than guessing when:

- the MCP tools are unavailable;
- no suitable dataset or scientifically useful next experiment exists;
- validation cannot support the requested conclusion;
- a gate conflicts with the user's scope; or
- the user asks to cancel or pause.
