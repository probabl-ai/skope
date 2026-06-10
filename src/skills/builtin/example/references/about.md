# about

This file exists only so the `example` built-in skill has a sibling
resource. The skill's body references it by relative path; when the
agent decides to follow the reference it uses the normal `read` tool,
anchored at the skill's reported `location`. This pattern mirrors the
agentskills.io progressive-disclosure model: resources are loaded only
when required, never pre-enumerated at activation time.
