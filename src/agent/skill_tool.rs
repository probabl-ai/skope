//! `skill` tool — load a named skill on demand (tier 2).
//!
//! The tier-1 `<available_skills>` block (injected by `agent::context`)
//! gives the model a per-turn summary of every discovered skill. When
//! the model decides to use one it calls `skill(name=...)`; this tool
//! returns the full `SKILL.md` body verbatim, prefixed with a single
//! line that names the skill and its on-disk location so the model can
//! anchor relative-path reads of `scripts/` / `references/` / `assets/`
//! siblings. Per the agentskills.io progressive-disclosure model, those
//! siblings are loaded on demand via the normal `read` tool — never
//! pre-enumerated here.
//!
//! Skill loads auto-allow at L2 and L3 — the body is read-only
//! methodology, not an action. The model can still set
//! `require_approval=true` to force a prompt for sensitive skills.
//! Per-name persisted `allow` rules use the `skill` tool name with the
//! skill's exact name as the scope (see `design/07-skills.md`).

use anyhow::Result;
use schemars::JsonSchema;
use serde::Deserialize;
use serde_json::Value;

use crate::agent::provider::ToolSpec;
use crate::agent::tools::{schema, ToolError, ToolOutcome};
use crate::core::session::PermissionOutcome;
use crate::core::SessionHandle;
use crate::fs::session_log::AuditEvent;
use crate::permissions::PermissionRequest;
use crate::skills::{discover_for_session, Skill};

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SkillInput {
    /// Exact `name` from the tier-1 `<available_skills>` listing.
    pub name: String,
    /// Force a prompt even though `skill` auto-allows by default.
    #[serde(default)]
    pub require_approval: bool,
}

pub fn spec() -> ToolSpec {
    ToolSpec {
        name: "skill".into(),
        description: "Load a named skill on demand. The tier-1 `<available_skills>` block in this turn's context lists every skill you can call by `name` — pick one and call `skill(name=\"…\")` to receive its full SKILL.md body. The body may reference sibling files under `scripts/`, `references/`, or `assets/` using paths relative to the skill directory; resolve those against the skill's `location` (also in the tier-1 block) and load them with the normal `read` tool only when the body directs you to.\n\nSkills are methodology, not actions: a skill load is read-only and cheap. Load a skill only when you are about to act on the work it describes; do not pre-load speculatively. Set `require_approval=true` on a sensitive or one-shot load to force a prompt.".into(),
        input_schema: schema::<SkillInput>(),
    }
}

pub async fn dispatch(state: &SessionHandle, input: Value) -> Result<ToolOutcome> {
    let parsed: SkillInput = match serde_json::from_value(input) {
        Ok(p) => p,
        Err(e) => {
            return Ok(ToolOutcome::err(
                ToolError::BadInput {
                    message: format!("skill: {e}"),
                },
                "skill::?".into(),
            ));
        }
    };
    let SkillInput {
        name,
        require_approval,
    } = parsed;
    let doom = format!("skill::{name}");

    let (skills, warnings) =
        discover_for_session(state.workspace(), state.config().skills.enable_builtins());
    crate::skills::log_warnings_once(&warnings);
    let Some(skill) = skills.into_iter().find(|s| s.name == name) else {
        return Ok(ToolOutcome::err(
            ToolError::UnknownSkill { name: name.clone() },
            doom,
        ));
    };

    let req = PermissionRequest {
        tool: "skill".into(),
        scope: name.clone(),
        rationale: None,
        require_approval,
        ..Default::default()
    };
    let state_for_action = state.clone();
    let doom_for_action = doom.clone();
    let action = move || async move {
        let payload = render_skill_load(&skill);
        let entry = state_for_action
            .append(AuditEvent::SkillLoaded {
                name: skill.name.clone(),
            })
            .await
            .ok();
        Ok::<ToolOutcome, anyhow::Error>(ToolOutcome::ok(
            payload,
            doom_for_action,
            entry.map(|e| e.id().to_string()),
        ))
    };
    match state.run_with_permission(req, action).await? {
        PermissionOutcome::Ran(o) => Ok(o),
        PermissionOutcome::Denied { .. } => {
            Ok(ToolOutcome::err(ToolError::SkillBlocked { name }, doom))
        }
    }
}

/// Per the agentskills.io spec, activating a skill loads the SKILL.md
/// body into context verbatim. We add a single prefix line — `loaded
/// skill: <name> (from <location>)` — so the model knows which skill
/// just arrived (the call site already had the name, but the trace
/// rehydrate path may surface this body to the model many turns later)
/// and so it can anchor relative-path reads at the right directory.
/// No XML envelope, no sibling-file enumeration.
fn render_skill_load(skill: &Skill) -> String {
    let mut out = String::with_capacity(skill.body.len() + 128);
    out.push_str("loaded skill: ");
    out.push_str(&skill.name);
    out.push_str(" (from ");
    out.push_str(&skill.location);
    out.push_str(")\n\n");
    out.push_str(&skill.body);
    if !out.ends_with('\n') {
        out.push('\n');
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fs::daemon::bootstrap;
    use crate::fs::session::{SessionId, WorkspacePaths};
    use crate::kernel::{find_python, KernelHandle};
    use crate::permissions::{Autonomy, Gate, PermissionStore};
    use std::env;
    use std::sync::Arc;
    use ulid::Ulid;

    async fn tmp_state() -> Option<SessionHandle> {
        let python = find_python().ok()?;
        let kernel = KernelHandle::start(python).await.ok()?;
        let mut p = env::temp_dir();
        p.push(format!("skope-skill-tool-{}", Ulid::new()));
        std::fs::create_dir_all(&p).unwrap();
        let ws = WorkspacePaths::new(p);
        bootstrap(&ws).unwrap();
        let session = SessionId::new_now().unwrap();
        std::fs::create_dir_all(ws.session_dir(&session)).unwrap();
        let store = Arc::new(PermissionStore::load(&ws).unwrap());
        let gate = Gate::new(store, Autonomy::default());
        let cfg = Arc::new(crate::config::SkopeConfig::default());
        Some(SessionHandle::new(ws, session, kernel, None, gate, cfg).unwrap())
    }

    #[test]
    fn schema_is_flat_object_with_name() {
        let s = spec();
        let obj = s.input_schema.as_object().unwrap();
        assert_eq!(obj.get("type").and_then(|v| v.as_str()), Some("object"));
        let props = obj["properties"].as_object().unwrap();
        assert!(props.contains_key("name"));
        for forbidden in ["oneOf", "anyOf", "allOf"] {
            assert!(!obj.contains_key(forbidden), "had {forbidden}");
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn unknown_skill_returns_unknown_skill_error() {
        let Some(s) = tmp_state().await else {
            return;
        };
        let out = dispatch(&s, serde_json::json!({"name": "nope-does-not-exist"}))
            .await
            .unwrap();
        assert!(out.is_error);
        assert!(
            out.content.contains("type=\"unknown-skill\""),
            "got: {}",
            out.content
        );
        s.kernel().shutdown().await.ok();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn loads_builtin_example_and_appends_skill_loaded() {
        let Some(s) = tmp_state().await else {
            return;
        };
        let out = dispatch(&s, serde_json::json!({"name": "example"}))
            .await
            .unwrap();
        assert!(!out.is_error, "got: {}", out.content);
        // Spec-compliant payload: plain markdown, no XML envelope, no
        // pre-enumerated sibling-file list.
        assert!(
            out.content.starts_with("loaded skill: example (from "),
            "expected prefix line, got: {}",
            out.content
        );
        assert!(
            !out.content.contains("<skill_content"),
            "envelope leaked, got: {}",
            out.content
        );
        assert!(
            !out.content.contains("<skill_files>"),
            "sibling-file block leaked, got: {}",
            out.content
        );
        let entry_id = out.entry_id.expect("dispatch must record a journal entry");
        let entry = s
            .replay_records()
            .unwrap()
            .into_iter()
            .find(|record| record.id().to_string() == entry_id)
            .expect("recorded entry id must be present in the journal");
        assert!(
            matches!(entry.event(), crate::fs::session_log::Event::Audit { event: AuditEvent::SkillLoaded { name }, .. } if name == "example"),
            "expected SkillLoaded {{ name: \"example\" }}, got {:?}",
            entry.event(),
        );
        s.kernel().shutdown().await.ok();
    }

    #[test]
    fn render_skill_load_returns_body_verbatim_with_prefix() {
        let skill = Skill {
            name: "audit-data".into(),
            description: "d".into(),
            license: None,
            compatibility: None,
            metadata: Default::default(),
            allowed_tools: vec![],
            source: crate::skills::SkillSource::Workspace,
            location: ".agent/skills/audit-data".into(),
            body: "# audit-data\n\nbody\n".into(),
        };
        let payload = render_skill_load(&skill);
        assert!(payload.starts_with("loaded skill: audit-data (from .agent/skills/audit-data)\n\n"));
        assert!(payload.contains("# audit-data\n\nbody\n"));
        assert!(!payload.contains("<skill_content"));
        assert!(!payload.contains("<skill_files"));
    }

    #[test]
    fn render_skill_load_ensures_trailing_newline() {
        let skill = Skill {
            name: "x".into(),
            description: "d".into(),
            license: None,
            compatibility: None,
            metadata: Default::default(),
            allowed_tools: vec![],
            source: crate::skills::SkillSource::Workspace,
            location: "loc".into(),
            body: "body-no-newline".into(),
        };
        let payload = render_skill_load(&skill);
        assert!(payload.ends_with('\n'));
    }
}
