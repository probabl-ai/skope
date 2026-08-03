//! Provider-neutral two-stage context reducer.

use std::fs::{self, OpenOptions};
use std::io::Write;
use std::sync::Arc;

use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tokio::sync::mpsc;
use ulid::Ulid;

use crate::agent::provider::{
    Message, MessageBlock, Provider, ProviderCallContext, ProviderError, ProviderEvent,
};
use crate::core::SessionHandle;
use crate::fs::session_log::ContextReductionMode;

pub const ROLLOVER_NUMERATOR: u32 = 1;
pub const ROLLOVER_DENOMINATOR: u32 = 3;
pub const COMPACTION_NUMERATOR: u32 = 3;
pub const COMPACTION_DENOMINATOR: u32 = 7;
const OUTPUT_RESERVE: u32 = 16_384;
const SERIALIZATION_RESERVE: u32 = 2_048;
const MAX_REDUCER_OUTPUT_CHARS: usize = 48_000;

const DEFAULT_CONTEXT_WINDOW: u32 = 128_000;
const GPT_5_6_CONTEXT_WINDOW: u32 = 1_050_000;
const CLAUDE_LARGE_CONTEXT_WINDOW: u32 = 1_000_000;
const CLAUDE_STANDARD_CONTEXT_WINDOW: u32 = 200_000;
const KIMI_K3_CONTEXT_WINDOW: u32 = 1_048_576;
const KIMI_K2_CONTEXT_WINDOW: u32 = 262_144;
const KIMI_LEGACY_CONTEXT_WINDOW: u32 = 131_072;
const DEEPSEEK_V4_CONTEXT_WINDOW: u32 = 1_048_576;
const DEEPSEEK_V3_CONTEXT_WINDOW: u32 = 163_840;

/// Latest normal-request usage, measured against the effective input limit.
#[derive(Debug, Clone, Copy, Serialize)]
pub struct ContextUsage {
    pub observed_tokens: u32,
    pub effective_limit: u32,
    pub estimated: bool,
}

/// Current context occupancy and rollover policy for one session.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct ContextStatus {
    pub model: String,
    pub observed_tokens: Option<u32>,
    pub effective_limit_tokens: u32,
    pub usage_ratio: Option<f64>,
    pub estimated: bool,
    pub rollover_pending: bool,
    pub rollover_threshold: f64,
    pub compaction_threshold: f64,
}

impl Default for ContextStatus {
    fn default() -> Self {
        Self::new("unknown", None, false)
    }
}

impl ContextStatus {
    pub fn new(model: &str, usage: Option<ContextUsage>, rollover_pending: bool) -> Self {
        let effective_limit_tokens = usage
            .map(|usage| usage.effective_limit)
            .unwrap_or_else(|| effective_limit(model));
        let observed_tokens = usage.map(|usage| usage.observed_tokens);
        Self {
            model: model.to_string(),
            observed_tokens,
            effective_limit_tokens,
            usage_ratio: observed_tokens
                .map(|tokens| tokens as f64 / effective_limit_tokens as f64),
            estimated: usage.is_some_and(|usage| usage.estimated),
            rollover_pending,
            rollover_threshold: ROLLOVER_NUMERATOR as f64 / ROLLOVER_DENOMINATOR as f64,
            compaction_threshold: COMPACTION_NUMERATOR as f64 / COMPACTION_DENOMINATOR as f64,
        }
    }
}

pub fn effective_limit(model: &str) -> u32 {
    raw_context_window(model) - OUTPUT_RESERVE - SERIALIZATION_RESERVE
}

/// Returns the pinned provider context window before reducer safety reserves.
fn raw_context_window(model: &str) -> u32 {
    let Some((provider, model)) = normalized_model(model) else {
        return DEFAULT_CONTEXT_WINDOW;
    };

    match provider {
        "openai" if model_name_is(model, "gpt-5.6") => GPT_5_6_CONTEXT_WINDOW,
        "anthropic" => {
            if [
                "claude-opus-5",
                "claude-sonnet-5",
                "claude-opus-4-8",
                "claude-opus-4-7",
                "claude-opus-4-6",
                "claude-sonnet-4-6",
            ]
            .iter()
            .any(|name| model_name_is(model, name))
            {
                CLAUDE_LARGE_CONTEXT_WINDOW
            } else {
                CLAUDE_STANDARD_CONTEXT_WINDOW
            }
        }
        "moonshotai" if model_name_is(model, "kimi-k3") => KIMI_K3_CONTEXT_WINDOW,
        "moonshotai"
            if ["kimi-k2.7", "kimi-k2.6", "kimi-k2.5"]
                .iter()
                .any(|name| model_name_is(model, name)) =>
        {
            KIMI_K2_CONTEXT_WINDOW
        }
        "moonshotai" => KIMI_LEGACY_CONTEXT_WINDOW,
        "deepseek"
            if ["deepseek-v4-flash", "deepseek-v4-pro"]
                .iter()
                .any(|name| model_name_is(model, name)) =>
        {
            DEEPSEEK_V4_CONTEXT_WINDOW
        }
        "deepseek" => DEEPSEEK_V3_CONTEXT_WINDOW,
        _ => DEFAULT_CONTEXT_WINDOW,
    }
}

/// Removes only supported OpenRouter decorations and recognized provider routes.
fn normalized_model(model: &str) -> Option<(&str, &str)> {
    let model = model
        .strip_suffix(":free")
        .or_else(|| model.strip_suffix(":batch"))
        .unwrap_or(model);
    let model = model.strip_prefix('~').unwrap_or(model);
    let model = model.strip_prefix("openrouter/").unwrap_or(model);

    for provider in ["openai", "anthropic", "moonshotai", "deepseek"] {
        if let Some(model) = model
            .strip_prefix(provider)
            .and_then(|rest| rest.strip_prefix('/'))
        {
            return Some((provider, model.strip_prefix('~').unwrap_or(model)));
        }
    }

    if model.contains('/') {
        return None;
    }
    if model.starts_with("gpt-") {
        Some(("openai", model))
    } else if model.starts_with("claude-") {
        Some(("anthropic", model))
    } else if model.starts_with("kimi-") {
        Some(("moonshotai", model))
    } else if model.starts_with("deepseek-") {
        Some(("deepseek", model))
    } else {
        None
    }
}

fn model_name_is(model: &str, name: &str) -> bool {
    model == name
        || model
            .strip_prefix(name)
            .is_some_and(|suffix| suffix.starts_with('-'))
}

pub fn at_threshold(usage: ContextUsage, numerator: u32, denominator: u32) -> bool {
    usage.observed_tokens.saturating_mul(denominator)
        >= usage.effective_limit.saturating_mul(numerator)
}

/// Provider-reported occupancy for one normal request. Anthropic reports its
/// cache components separately; OpenAI-compatible providers report only input.
pub fn reported_prompt_usage(
    input_tokens: Option<u32>,
    cache_creation_input_tokens: Option<u32>,
    cache_read_input_tokens: Option<u32>,
) -> Option<u32> {
    (input_tokens.is_some()
        || cache_creation_input_tokens.is_some()
        || cache_read_input_tokens.is_some())
    .then(|| {
        input_tokens
            .unwrap_or(0)
            .saturating_add(cache_creation_input_tokens.unwrap_or(0))
            .saturating_add(cache_read_input_tokens.unwrap_or(0))
    })
}

pub fn estimate_messages(system: &str, messages: &[Message], tools: usize) -> u32 {
    let bytes = system.len()
        + messages
            .iter()
            .map(|m| serde_json::to_string(m).map_or(0, |s| s.len()))
            .sum::<usize>()
        + tools * 256;
    (bytes.saturating_add(3) / 4) as u32
}

#[derive(Serialize)]
struct Artifact<'a> {
    schema_version: u8,
    mode: ContextReductionMode,
    source_session_id: &'a str,
    successor_session_id: Option<&'a str>,
    handoff_id: &'a str,
    boundary_entry_id: &'a str,
    effective_limit: u32,
    usage: ContextUsage,
    source: &'a SourceContext,
    draft: &'a str,
    final_summary: &'a str,
    source_sha256: String,
    draft_sha256: String,
    final_sha256: String,
    validation: Validation,
    created_at: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SourceContext {
    pub system: String,
    pub messages: Vec<Message>,
    pub tools: Vec<crate::agent::provider::ToolSpec>,
    pub plan_injected: bool,
}

#[derive(Serialize)]
struct Validation {
    headings_present: bool,
    warnings: Vec<String>,
}

pub struct ReducedContext {
    pub handoff_id: String,
    pub artifact: String,
    pub final_summary: String,
    pub boundary_entry_id: String,
}

#[allow(clippy::too_many_arguments)] // Reduction inputs are one-shot and mirror the design's C/D/F inputs.
pub async fn reduce(
    state: &SessionHandle,
    provider: Arc<dyn Provider>,
    source: SourceContext,
    mode: ContextReductionMode,
    usage: ContextUsage,
    cancel: Arc<tokio::sync::Notify>,
    successor: Option<&str>,
    boundary_entry_id: String,
) -> Result<ReducedContext> {
    let draft_prompt = "Create a bounded factual handoff draft from the complete source context. Preserve decisions, uncertainty, current plan, files, artifacts, failures, and next action. Do not call tools.";
    let draft = reducer_call(
        &provider,
        &reducer_system(&source)?,
        source.messages.clone(),
        draft_prompt,
        &cancel,
    )
    .await?;
    if draft.len() > MAX_REDUCER_OUTPUT_CHARS {
        bail!("reducer draft exceeds bound");
    }
    let mut second_messages = source.messages.clone();
    second_messages.push(user_text(draft_prompt));
    second_messages.push(assistant_text(&draft));
    let validation_prompt = "Compare D against the original source context C. Correct omissions and contradictions, preserve uncertainty, and emit only the complete Markdown summary with these headings: # Objective, # User Constraints, # Decisions, # Completed Work, # Current State, # Plan, # Files and Artifacts, # Failed Approaches, # Open Questions, # Next Action. Do not call tools.";
    let reducer_system = reducer_system(&source)?;
    let stage_two_tokens = estimate_messages(&reducer_system, &second_messages, 0)
        .saturating_add((validation_prompt.len() / 4) as u32);
    if stage_two_tokens > usage.effective_limit {
        bail!("reducer stage two context exceeds effective limit");
    }
    let final_summary = reducer_call(
        &provider,
        &reducer_system,
        second_messages,
        validation_prompt,
        &cancel,
    )
    .await?;
    if final_summary.len() > MAX_REDUCER_OUTPUT_CHARS {
        bail!("validated reducer output exceeds bound");
    }
    validate_summary(&final_summary)?;
    let handoff_id = Ulid::new().to_string();
    let artifact = format!("handoffs/{handoff_id}.json");
    let source_session_id = state.session_id().to_string();
    let record = Artifact {
        schema_version: 1,
        mode,
        source_session_id: &source_session_id,
        successor_session_id: successor,
        handoff_id: &handoff_id,
        boundary_entry_id: &boundary_entry_id,
        effective_limit: usage.effective_limit,
        usage,
        source: &source,
        draft: &draft,
        final_summary: &final_summary,
        source_sha256: hash(&source)?,
        draft_sha256: hash(&draft)?,
        final_sha256: hash(&final_summary)?,
        validation: Validation {
            headings_present: true,
            warnings: Vec::new(),
        },
        created_at: time::OffsetDateTime::now_utc()
            .format(&time::format_description::well_known::Rfc3339)
            .context("format handoff timestamp")?,
    };
    write_artifact(
        &state.workspace().handoffs_dir(state.session_id()),
        &handoff_id,
        &record,
    )?;
    Ok(ReducedContext {
        handoff_id,
        artifact,
        final_summary,
        boundary_entry_id,
    })
}

fn user_text(text: &str) -> Message {
    Message {
        role: crate::agent::provider::Role::User,
        content: vec![MessageBlock::Text { text: text.into() }],
    }
}

fn assistant_text(text: &str) -> Message {
    Message {
        role: crate::agent::provider::Role::Assistant,
        content: vec![MessageBlock::Text { text: text.into() }],
    }
}

/// Reducer calls cannot expose callable tools, but C still includes their
/// exact descriptions as deterministic reducer-only system text.
fn reducer_system(source: &SourceContext) -> Result<String> {
    let tools =
        serde_json::to_string(&source.tools).context("serialize reducer tool descriptions")?;
    Ok(format!(
        "{}\n\n<reducer_tool_descriptions>{tools}</reducer_tool_descriptions>",
        source.system
    ))
}

async fn reducer_call(
    provider: &Arc<dyn Provider>,
    system: &str,
    mut messages: Vec<Message>,
    prompt: &str,
    cancel: &Arc<tokio::sync::Notify>,
) -> Result<String> {
    messages.push(user_text(prompt));
    let (tx, mut rx) = mpsc::channel(32);
    let p = provider.clone();
    let system = system.to_string();
    let run_id = Ulid::new().to_string();
    let provider_context = ProviderCallContext {
        run_id: format!("reducer:{run_id}"),
        context_id: format!("reducer:{run_id}"),
    };
    let mut task = tokio::spawn(async move {
        p.stream(&provider_context, &system, messages, Vec::new(), tx)
            .await
    });
    let mut text = String::new();
    loop {
        tokio::select! {
            _ = cancel.notified() => { task.abort(); let _ = (&mut task).await; bail!("context reduction cancelled"); }
            event = rx.recv() => match event {
                Some(ProviderEvent::TextDelta { delta }) => text.push_str(&delta),
                Some(ProviderEvent::ToolUse { .. }) => { task.abort(); let _ = (&mut task).await; bail!("reducer attempted a tool call"); }
                Some(ProviderEvent::Done { .. }) => {}
                None => break,
            }
        }
    }
    match task.await {
        Ok(Ok(())) if !text.trim().is_empty() => Ok(text),
        Ok(Ok(())) => bail!("reducer returned an empty summary"),
        Ok(Err(ProviderError::Cancelled)) => bail!("context reduction cancelled"),
        Ok(Err(e)) => bail!("context reduction provider error: {e}"),
        Err(e) => bail!("context reduction task failed: {e}"),
    }
}

fn validate_summary(summary: &str) -> Result<()> {
    for heading in [
        "Objective",
        "User Constraints",
        "Decisions",
        "Completed Work",
        "Current State",
        "Plan",
        "Files and Artifacts",
        "Failed Approaches",
        "Open Questions",
        "Next Action",
    ] {
        if !summary.contains(&format!("# {heading}")) {
            bail!("validated summary is missing #{heading}");
        }
    }
    Ok(())
}

fn hash(value: &impl Serialize) -> Result<String> {
    let bytes = serde_json::to_vec(value).context("serialize reduction hash input")?;
    Ok(format!("{:x}", Sha256::digest(bytes)))
}

fn write_artifact(dir: &std::path::Path, id: &str, artifact: &Artifact<'_>) -> Result<()> {
    fs::create_dir_all(dir).with_context(|| format!("create {}", dir.display()))?;
    let target = dir.join(format!("{id}.json"));
    let temp = dir.join(format!(".{id}.tmp"));
    let bytes = serde_json::to_vec_pretty(artifact).context("serialize handoff artifact")?;
    let mut file = OpenOptions::new()
        .create_new(true)
        .write(true)
        .open(&temp)
        .with_context(|| format!("create {}", temp.display()))?;
    file.write_all(&bytes)?;
    file.sync_all()?;
    fs::rename(&temp, &target)
        .with_context(|| format!("rename handoff artifact {}", target.display()))?;
    // Directory syncing is not supported uniformly on the development
    // platforms, so sync the renamed artifact before a journal can reference it.
    // Keep the write-capable handle: Windows rejects FlushFileBuffers on a
    // read-only handle.
    file.sync_all()
        .with_context(|| format!("sync {} after rename", target.display()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::SessionHandle;
    use crate::fs::daemon::bootstrap;
    use crate::fs::session::{SessionId, WorkspacePaths};
    use crate::kernel::{find_python, KernelHandle};
    use crate::permissions::{Autonomy, Gate, PermissionStore};
    use async_trait::async_trait;
    use std::sync::Mutex;

    struct Fake {
        replies: Mutex<Vec<String>>,
        calls: Mutex<Vec<Vec<Message>>>,
        systems: Mutex<Vec<String>>,
    }
    #[async_trait]
    impl Provider for Fake {
        fn model(&self) -> &str {
            "fake-model"
        }
        async fn stream(
            &self,
            _: &ProviderCallContext,
            system: &str,
            messages: Vec<Message>,
            tools: Vec<crate::agent::provider::ToolSpec>,
            events: mpsc::Sender<ProviderEvent>,
        ) -> Result<(), ProviderError> {
            if !tools.is_empty() {
                return Err(ProviderError::Permanent("tools exposed".into()));
            }
            self.calls
                .lock()
                .map_err(|_| ProviderError::Permanent("calls lock".into()))?
                .push(messages);
            self.systems
                .lock()
                .map_err(|_| ProviderError::Permanent("systems lock".into()))?
                .push(system.into());
            let reply = self
                .replies
                .lock()
                .map_err(|_| ProviderError::Permanent("reply lock".into()))?
                .remove(0);
            events
                .send(ProviderEvent::TextDelta { delta: reply })
                .await
                .map_err(|_| ProviderError::Cancelled)
        }
    }
    async fn state() -> Option<SessionHandle> {
        let python = find_python().ok()?;
        let kernel = KernelHandle::start(python).await.ok()?;
        let root = std::env::temp_dir().join(format!("skope-reducer-{}", Ulid::new()));
        std::fs::create_dir_all(&root).ok()?;
        let workspace = WorkspacePaths::new(root);
        bootstrap(&workspace).ok()?;
        let id = SessionId::new_now().ok()?;
        std::fs::create_dir_all(workspace.session_dir(&id)).ok()?;
        let store = Arc::new(PermissionStore::load(&workspace).ok()?);
        SessionHandle::new(
            workspace,
            id,
            kernel,
            None,
            Gate::new(store, Autonomy::default()),
            Arc::new(crate::config::SkopeConfig::default()),
        )
        .ok()
    }
    #[test]
    fn thresholds_are_inclusive() {
        let limit = 210;
        assert!(!at_threshold(
            ContextUsage {
                observed_tokens: 69,
                effective_limit: limit,
                estimated: false
            },
            1,
            3
        ));
        assert!(at_threshold(
            ContextUsage {
                observed_tokens: 70,
                effective_limit: limit,
                estimated: false
            },
            1,
            3
        ));
        assert!(!at_threshold(
            ContextUsage {
                observed_tokens: 89,
                effective_limit: limit,
                estimated: false
            },
            3,
            7
        ));
        assert!(at_threshold(
            ContextUsage {
                observed_tokens: 90,
                effective_limit: limit,
                estimated: false
            },
            3,
            7
        ));
    }

    #[test]
    fn cache_fields_drive_exact_prompt_thresholds() {
        let limit = 210;
        let rollover = ContextUsage {
            observed_tokens: reported_prompt_usage(Some(20), Some(20), Some(30)).unwrap_or(0),
            effective_limit: limit,
            estimated: false,
        };
        assert_eq!(rollover.observed_tokens, 70);
        assert!(at_threshold(rollover, 1, 3));
        let compact = ContextUsage {
            observed_tokens: reported_prompt_usage(Some(40), Some(20), Some(30)).unwrap_or(0),
            effective_limit: limit,
            estimated: false,
        };
        assert_eq!(compact.observed_tokens, 90);
        assert!(at_threshold(compact, 3, 7));
    }

    #[tokio::test]
    async fn stage_two_reuses_original_context_and_invalid_final_is_not_persisted() {
        let Some(state) = state().await else {
            return;
        };
        let provider = Arc::new(Fake {
            replies: Mutex::new(vec!["draft".into(), "not a valid final".into()]),
            calls: Mutex::new(Vec::new()),
            systems: Mutex::new(Vec::new()),
        });
        let source = SourceContext {
            system: "system".into(),
            messages: vec![user_text("original C")],
            tools: vec![crate::agent::provider::ToolSpec {
                name: "read".into(),
                description: "read source files".into(),
                input_schema: serde_json::json!({"type": "object"}),
            }],
            plan_injected: false,
        };
        let result = reduce(
            &state,
            provider.clone(),
            source,
            ContextReductionMode::Rollover,
            ContextUsage {
                observed_tokens: 1,
                effective_limit: 100_000,
                estimated: false,
            },
            Arc::new(tokio::sync::Notify::new()),
            None,
            String::new(),
        )
        .await;
        assert!(result.is_err());
        {
            let calls = provider.calls.lock().unwrap_or_else(|p| p.into_inner());
            assert_eq!(calls.len(), 2);
            assert_eq!(calls[0].len(), 2);
            assert_eq!(calls[1].len(), 4);
            assert_eq!(
                serde_json::to_string(&calls[1][..1])
                    .unwrap_or_else(|e| panic!("serialize prefix: {e}")),
                serde_json::to_string(&calls[0][..1])
                    .unwrap_or_else(|e| panic!("serialize C: {e}")),
                "stage two must receive exact C"
            );
            assert_eq!(calls[1][1].role, crate::agent::provider::Role::User);
            assert_eq!(calls[1][2].role, crate::agent::provider::Role::Assistant);
            assert_eq!(calls[1][3].role, crate::agent::provider::Role::User);
            assert!(
                matches!(&calls[1][2].content[0], MessageBlock::Text { text } if text == "draft")
            );
            let systems = provider.systems.lock().unwrap_or_else(|p| p.into_inner());
            assert_eq!(systems.len(), 2);
            assert_eq!(systems[0], systems[1]);
            assert!(systems[0].contains("read source files"));
        }
        assert!(
            !state.workspace().handoffs_dir(state.session_id()).exists(),
            "draft must never be applied or persisted alone"
        );
        state.kernel().shutdown().await.ok();
    }

    #[tokio::test]
    async fn successful_reduction_persists_an_artifact() {
        let Some(state) = state().await else {
            return;
        };
        let provider = Arc::new(Fake {
            replies: Mutex::new(vec![
                "draft".into(),
                "# Objective\n# User Constraints\n# Decisions\n# Completed Work\n# Current State\n# Plan\n# Files and Artifacts\n# Failed Approaches\n# Open Questions\n# Next Action".into(),
            ]),
            calls: Mutex::new(Vec::new()),
            systems: Mutex::new(Vec::new()),
        });
        let reduced = reduce(
            &state,
            provider,
            SourceContext {
                system: "system".into(),
                messages: vec![user_text("original C")],
                tools: Vec::new(),
                plan_injected: false,
            },
            ContextReductionMode::Rollover,
            ContextUsage {
                observed_tokens: 1,
                effective_limit: 100_000,
                estimated: false,
            },
            Arc::new(tokio::sync::Notify::new()),
            None,
            String::new(),
        )
        .await
        .unwrap_or_else(|error| panic!("reduce: {error}"));

        assert!(state
            .workspace()
            .session_dir(state.session_id())
            .join(reduced.artifact)
            .is_file());
        state.kernel().shutdown().await.ok();
    }

    #[test]
    fn model_context_windows_are_pinned_by_provider_and_model() {
        let cases = [
            ("gpt-5.6", GPT_5_6_CONTEXT_WINDOW),
            ("gpt-5.6-terra", GPT_5_6_CONTEXT_WINDOW),
            ("gpt-5.6-pro", GPT_5_6_CONTEXT_WINDOW),
            ("claude-opus-4-8", CLAUDE_LARGE_CONTEXT_WINDOW),
            ("claude-sonnet-4-6", CLAUDE_LARGE_CONTEXT_WINDOW),
            ("claude-haiku-4-5", CLAUDE_STANDARD_CONTEXT_WINDOW),
            ("kimi-k3", KIMI_K3_CONTEXT_WINDOW),
            ("kimi-k2.7", KIMI_K2_CONTEXT_WINDOW),
            ("kimi-k2", KIMI_LEGACY_CONTEXT_WINDOW),
            ("deepseek-v4-flash", DEEPSEEK_V4_CONTEXT_WINDOW),
            ("deepseek-v4-pro", DEEPSEEK_V4_CONTEXT_WINDOW),
            ("deepseek-v3.2", DEEPSEEK_V3_CONTEXT_WINDOW),
            ("deepseek-v3", DEEPSEEK_V3_CONTEXT_WINDOW),
        ];

        for (model, window) in cases {
            assert_eq!(raw_context_window(model), window, "{model}");
            assert_eq!(effective_limit(model), window - 18_432, "{model}");
        }
    }

    #[test]
    fn model_routes_and_decorations_preserve_known_windows() {
        let cases = [
            ("openrouter/openai/gpt-5.6-luna", GPT_5_6_CONTEXT_WINDOW),
            ("openai/gpt-5.6-sol", GPT_5_6_CONTEXT_WINDOW),
            (
                "~openrouter/openai/gpt-5.6-terra:free",
                GPT_5_6_CONTEXT_WINDOW,
            ),
            (
                "anthropic/claude-opus-4-8:batch",
                CLAUDE_LARGE_CONTEXT_WINDOW,
            ),
            ("openrouter/moonshotai/kimi-k3", KIMI_K3_CONTEXT_WINDOW),
            ("deepseek/deepseek-v4-pro:free", DEEPSEEK_V4_CONTEXT_WINDOW),
        ];
        for (model, window) in cases {
            assert_eq!(raw_context_window(model), window, "{model}");
            assert_eq!(
                effective_limit(model),
                window - OUTPUT_RESERVE - SERIALIZATION_RESERVE,
                "{model}"
            );
        }
    }

    #[test]
    fn model_family_and_unknown_fallbacks_are_conservative() {
        let cases = [
            ("claude-future", CLAUDE_STANDARD_CONTEXT_WINDOW),
            ("moonshotai/kimi-future", KIMI_LEGACY_CONTEXT_WINDOW),
            ("kimi-k2.4", KIMI_LEGACY_CONTEXT_WINDOW),
            ("deepseek-future", DEEPSEEK_V3_CONTEXT_WINDOW),
            ("gpt-5.60", DEFAULT_CONTEXT_WINDOW),
            ("openai/claude-opus-4-8", DEFAULT_CONTEXT_WINDOW),
            ("arbitrary/claude-opus-4-8", DEFAULT_CONTEXT_WINDOW),
            ("unknown-model", DEFAULT_CONTEXT_WINDOW),
        ];

        for (model, window) in cases {
            assert_eq!(raw_context_window(model), window, "{model}");
        }
    }

    #[test]
    fn repo_provider_defaults_have_expected_limits() {
        let cases = [
            (
                crate::config::DEFAULT_ANTHROPIC_MODEL,
                CLAUDE_LARGE_CONTEXT_WINDOW,
            ),
            (crate::config::DEFAULT_PROBABL_MODEL, GPT_5_6_CONTEXT_WINDOW),
            (crate::config::DEFAULT_OPENAI_MODEL, DEFAULT_CONTEXT_WINDOW),
            (crate::config::DEFAULT_CHATGPT_MODEL, DEFAULT_CONTEXT_WINDOW),
        ];

        for (model, window) in cases {
            assert_eq!(raw_context_window(model), window, "{model}");
            assert_eq!(
                effective_limit(model),
                window - OUTPUT_RESERVE - SERIALIZATION_RESERVE,
                "{model}"
            );
        }
    }
}
