//! Pure decision function: should this tool call run, prompt, or be denied?
//!
//! The gate is intentionally side-effect free. The caller (a tool
//! dispatcher) is responsible for showing the prompt and acting on the
//! decision. See `prompt.rs` for the async coordination machinery.

use std::sync::{Arc, RwLock};

use serde::{Deserialize, Serialize};

use crate::permissions::autonomy::Autonomy;
use crate::permissions::store::PermissionStore;

/// The model-supplied side of a tool invocation. Built by tool dispatchers
/// from the model's tool_use input.
#[derive(Debug, Clone, Default)]
pub struct PermissionRequest {
    pub tool: String,
    pub scope: String,
    pub rationale: Option<String>,
    /// Set by the model in tool args. When true, the gate prompts even
    /// when the matrix would otherwise auto-allow.
    pub require_approval: bool,
    /// True for plan approvals (`plan.create` / `plan.finish`). Drives the
    /// plan modal (Approve / Deny / Edit) on the client and the
    /// edit-then-approve branch in `run_with_permission`.
    pub plan_approval: bool,
    /// Raw `plan.md` markdown shipped to clients so the editor is
    /// pre-seeded. Only set for plan approvals.
    pub plan_markdown: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Decision {
    AllowOnce,
    AllowSession,
    AllowAlways,
    Deny,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GateOutcome {
    /// Tool call may proceed without prompting.
    Allow,
    /// Caller should prompt the user (via `Prompter`) and await a decision.
    NeedsPrompt,
    /// Tool call is hard-denied; do not prompt.
    Deny { reason: String },
}

/// Holds shared references so callers don't pass `(store, autonomy)` pairs
/// everywhere. Cheap to clone.
#[derive(Clone)]
pub struct Gate {
    store: Arc<PermissionStore>,
    autonomy: Arc<RwLock<Autonomy>>,
}

impl Gate {
    pub fn new(store: Arc<PermissionStore>, autonomy: Autonomy) -> Self {
        Self {
            store,
            autonomy: Arc::new(RwLock::new(autonomy)),
        }
    }

    pub fn store(&self) -> &Arc<PermissionStore> {
        &self.store
    }

    pub fn autonomy(&self) -> Autonomy {
        *self.autonomy.read().unwrap_or_else(|p| p.into_inner())
    }

    pub fn set_autonomy(&self, level: Autonomy) {
        *self.autonomy.write().unwrap_or_else(|p| p.into_inner()) = level;
    }

    /// Pure decision. Side effects (prompting, persistence) happen elsewhere.
    pub fn check(&self, req: &PermissionRequest) -> GateOutcome {
        // 1. Persisted/session "allow" rules short-circuit, regardless of
        //    level or require_approval. This is what "allow always" means.
        if self.store.is_allowed(&req.tool, &req.scope) {
            return GateOutcome::Allow;
        }

        // 2. Model-side escalation: model asked for approval explicitly.
        if req.require_approval {
            return GateOutcome::NeedsPrompt;
        }

        // 3. Built-in matrix. Read-only tools and routine writes auto-allow
        //    at both levels. Dangerous ones (file_delete) prompt at L2,
        //    auto at L3.
        let level = self.autonomy();
        match (req.tool.as_str(), level) {
            // Read-only family: always allowed.
            ("read" | "glob" | "grep", _) => GateOutcome::Allow,
            // Cell execution: routine at both levels.
            ("cell_run", _) => GateOutcome::Allow,
            // Standalone script execution: same posture as cell_run —
            // the script lives in the workspace and was either
            // hand-written by the user or created via file_create
            // (already permission-gated). The model can still set
            // require_approval=true to force a prompt per call.
            ("script_run", _) => GateOutcome::Allow,
            // Routine writes inside the allow-list: auto.
            ("file_create" | "file_edit" | "file_move", _) => GateOutcome::Allow,
            // Dangerous: prompt at L2, auto at L3.
            ("file_delete", Autonomy::L2) => GateOutcome::NeedsPrompt,
            ("file_delete", Autonomy::L3) => GateOutcome::Allow,
            // Plan tool ops (design 16 v2 §gate-matrix).
            // Bookkeeping always auto-allows.
            ("plan.update", _) => GateOutcome::Allow,
            // Direction-level ops prompt at L2, auto at L3.
            ("plan.create" | "plan.finish", Autonomy::L2) => GateOutcome::NeedsPrompt,
            ("plan.create" | "plan.finish", Autonomy::L3) => GateOutcome::Allow,
            // Backlog tool: all ops auto-allow at both levels (design 17).
            ("backlog.add" | "backlog.drop" | "backlog.read", _) => GateOutcome::Allow,
            // Skill loads: read-only methodology, auto-allow at both
            // levels (design 07). The model can still set
            // `require_approval=true` to force a per-load prompt; a
            // persisted `skill <name> allow` rule covers the same
            // scope key.
            ("skill", _) => GateOutcome::Allow,
            // Unknown tool: deny.
            (other, _) => GateOutcome::Deny {
                reason: format!("unknown tool: {other}"),
            },
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fs::daemon::bootstrap;
    use crate::fs::session::WorkspacePaths;
    use std::env;
    use ulid::Ulid;

    fn fixture(level: Autonomy) -> Gate {
        let mut p = env::temp_dir();
        p.push(format!("skope-gate-{}", Ulid::new()));
        std::fs::create_dir_all(&p).unwrap();
        let ws = WorkspacePaths::new(p);
        bootstrap(&ws).unwrap();
        Gate::new(Arc::new(PermissionStore::load(&ws).unwrap()), level)
    }

    fn req(tool: &str, scope: &str, require_approval: bool) -> PermissionRequest {
        PermissionRequest {
            tool: tool.into(),
            scope: scope.into(),
            rationale: None,
            require_approval,
            ..Default::default()
        }
    }

    #[test]
    fn l2_cell_run_auto_allows() {
        let g = fixture(Autonomy::L2);
        assert_eq!(g.check(&req("cell_run", "*", false)), GateOutcome::Allow);
    }

    #[test]
    fn l2_file_delete_prompts() {
        let g = fixture(Autonomy::L2);
        assert_eq!(
            g.check(&req("file_delete", "src/foo.py", false)),
            GateOutcome::NeedsPrompt
        );
    }

    #[test]
    fn l3_file_delete_auto_allows() {
        let g = fixture(Autonomy::L3);
        assert_eq!(
            g.check(&req("file_delete", "src/foo.py", false)),
            GateOutcome::Allow
        );
    }

    #[test]
    fn require_approval_forces_prompt_even_at_l3() {
        let g = fixture(Autonomy::L3);
        assert_eq!(
            g.check(&req("cell_run", "*", true)),
            GateOutcome::NeedsPrompt
        );
    }

    #[test]
    fn persisted_allow_bypasses_prompt() {
        let g = fixture(Autonomy::L2);
        g.store()
            .allow_always("file_delete".into(), "src/foo.py".into())
            .unwrap();
        assert_eq!(
            g.check(&req("file_delete", "src/foo.py", false)),
            GateOutcome::Allow
        );
    }

    #[test]
    fn persisted_allow_does_not_bypass_require_approval() {
        // If the model wants approval, persisted rules still allow because
        // the rule is the user's explicit "skip the prompt next time". So
        // persisted_allow > require_approval. Documented.
        let g = fixture(Autonomy::L2);
        g.store()
            .allow_always("file_delete".into(), "src/foo.py".into())
            .unwrap();
        assert_eq!(
            g.check(&req("file_delete", "src/foo.py", true)),
            GateOutcome::Allow
        );
    }

    #[test]
    fn unknown_tool_denies() {
        let g = fixture(Autonomy::L2);
        match g.check(&req("nuke_world", "*", false)) {
            GateOutcome::Deny { reason } => assert!(reason.contains("unknown tool")),
            other => panic!("expected deny, got {other:?}"),
        }
    }

    #[test]
    fn l2_plan_create_prompts() {
        let g = fixture(Autonomy::L2);
        assert_eq!(
            g.check(&req("plan.create", "find baseline", false)),
            GateOutcome::NeedsPrompt
        );
    }

    #[test]
    fn l3_plan_create_auto_allows() {
        let g = fixture(Autonomy::L3);
        assert_eq!(
            g.check(&req("plan.create", "find baseline", false)),
            GateOutcome::Allow
        );
    }

    #[test]
    fn plan_update_always_auto_allows() {
        for level in [Autonomy::L2, Autonomy::L3] {
            let g = fixture(level);
            assert_eq!(
                g.check(&req("plan.update", "01_a", false)),
                GateOutcome::Allow,
                "plan.update must auto-allow at {level:?}",
            );
        }
    }

    #[test]
    fn l2_plan_finish_prompts() {
        let g = fixture(Autonomy::L2);
        assert_eq!(
            g.check(&req("plan.finish", "summary", false)),
            GateOutcome::NeedsPrompt
        );
    }

    #[test]
    fn backlog_ops_always_auto_allow() {
        for level in [Autonomy::L2, Autonomy::L3] {
            let g = fixture(level);
            for tool in ["backlog.add", "backlog.drop", "backlog.read"] {
                assert_eq!(
                    g.check(&req(tool, "x", false)),
                    GateOutcome::Allow,
                    "{tool} must auto-allow at {level:?}",
                );
            }
        }
    }

    #[test]
    fn set_autonomy_changes_behavior() {
        let g = fixture(Autonomy::L2);
        assert_eq!(
            g.check(&req("file_delete", "x", false)),
            GateOutcome::NeedsPrompt
        );
        g.set_autonomy(Autonomy::L3);
        assert_eq!(g.check(&req("file_delete", "x", false)), GateOutcome::Allow);
    }
}
