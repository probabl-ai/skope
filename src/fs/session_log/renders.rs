//! Deterministic in-memory views derived from validated session-log records.

use std::collections::{HashMap, HashSet};

use super::{
    EpochId, Event, ProviderAttemptId, ProviderUsage, RequestId, RunId, SkillSummary, ToolOutcome,
    TurnId, ValidatedRecord,
};

/// All required core views for one session.
#[derive(Debug, Default)]
pub struct SessionRenders {
    context: ContextRender,
    plan: PlanRender,
    status: StatusRender,
    usage: UsageRender,
    project_journal: ProjectJournalRender,
}

impl SessionRenders {
    /// Apply one newly durable record to every core view.
    pub fn on_record(&mut self, record: &ValidatedRecord) {
        self.context.on_record(record);
        self.plan.on_record(record);
        self.status.on_record(record);
        self.usage.on_record(record);
        self.project_journal.on_record(record);
    }

    /// Provider-neutral context view.
    pub fn context(&self) -> &ContextRender {
        &self.context
    }

    /// Current plan view.
    pub fn plan(&self) -> &PlanRender {
        &self.plan
    }

    /// Current lifecycle view.
    pub fn status(&self) -> &StatusRender {
        &self.status
    }

    /// Usage view.
    pub fn usage(&self) -> &UsageRender {
        &self.usage
    }

    /// Project-journal view.
    pub fn project_journal(&self) -> &ProjectJournalRender {
        &self.project_journal
    }
}

/// Provider-neutral conversation reconstructed from complete logical units.
#[derive(Debug, Default)]
pub struct ContextRender {
    active_epoch: Option<EpochId>,
    messages: Vec<RenderedMessage>,
    pending_results: HashMap<TurnId, Vec<(u32, String, bool)>>,
    runtime: Option<RuntimeSnapshot>,
}

impl ContextRender {
    fn on_record(&mut self, record: &ValidatedRecord) {
        match record.event() {
            Event::RuntimeSnapshot {
                environment_xml,
                skills,
                ..
            } => {
                self.runtime = Some(RuntimeSnapshot {
                    environment_xml: environment_xml.clone(),
                    skills: skills.clone(),
                });
            }
            Event::UserMessage { text, .. } => {
                self.messages.push(RenderedMessage::User(text.clone()))
            }
            Event::AssistantTurn {
                turn_id,
                tool_calls,
                ..
            } => self.messages.push(RenderedMessage::Assistant {
                turn_id: *turn_id,
                tool_calls: *tool_calls,
            }),
            Event::ToolCallTerminal {
                turn_id,
                call_index,
                outcome,
                content,
                ..
            } => self.pending_results.entry(*turn_id).or_default().push((
                *call_index,
                content.clone(),
                *outcome != ToolOutcome::Ok,
            )),
            Event::ToolBatchCompleted { turn_id } => {
                if let Some(mut results) = self.pending_results.remove(turn_id) {
                    results.sort_by_key(|(call_index, _, _)| *call_index);
                    for (call_index, content, is_error) in results {
                        self.messages.push(RenderedMessage::ToolResult {
                            turn_id: *turn_id,
                            call_index,
                            content,
                            is_error,
                        });
                    }
                }
            }
            Event::ContextEpochStarted { epoch_id, .. }
            | Event::ContextCompacted { epoch_id, .. } => {
                // The V1 foundation does not yet persist summaries. These events
                // establish the reset point; summary replacement arrives with the
                // compaction payload migration.
                self.active_epoch = Some(*epoch_id);
                self.pending_results.clear();
            }
            _ => {}
        }
    }

    /// Ordered, complete provider-neutral messages.
    pub fn messages(&self) -> &[RenderedMessage] {
        &self.messages
    }

    /// Active context epoch used by the next provider request.
    pub fn active_epoch(&self) -> Option<EpochId> {
        self.active_epoch
    }

    /// Latest dynamic suffix snapshot used by a request.
    pub fn runtime(&self) -> Option<&RuntimeSnapshot> {
        self.runtime.as_ref()
    }
}

/// Dynamic request suffix captured for deterministic request reconstruction.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RuntimeSnapshot {
    environment_xml: String,
    skills: Vec<SkillSummary>,
}

impl RuntimeSnapshot {
    /// Bounded environment XML captured for the active run.
    pub fn environment_xml(&self) -> &str {
        &self.environment_xml
    }

    /// Skills captured with this runtime snapshot.
    pub fn skills(&self) -> &[SkillSummary] {
        &self.skills
    }
}

/// One provider-neutral context message.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RenderedMessage {
    /// User-provided input.
    User(String),
    /// Accepted assistant output with its tool-call count.
    Assistant { turn_id: TurnId, tool_calls: u32 },
    /// Tool result released only after its batch completes.
    ToolResult {
        turn_id: TurnId,
        call_index: u32,
        content: String,
        is_error: bool,
    },
}

/// Current plan view. Plan events are added with the plan-store migration.
#[derive(Debug, Default)]
pub struct PlanRender {
    revision: Option<u64>,
    markdown: Option<String>,
    finished: bool,
}

impl PlanRender {
    fn on_record(&mut self, record: &ValidatedRecord) {
        match record.event() {
            Event::PlanReplaced { revision, markdown } => {
                self.revision = Some(*revision);
                self.markdown = Some(markdown.clone());
                self.finished = false;
            }
            Event::PlanFinished { revision, .. } if self.revision == Some(*revision) => {
                self.finished = true;
            }
            _ => {}
        }
    }

    /// Current revision, if a plan exists.
    pub fn revision(&self) -> Option<u64> {
        self.revision
    }

    /// Current Markdown, if a plan exists.
    pub fn markdown(&self) -> Option<&str> {
        self.markdown.as_deref()
    }

    /// Whether the current plan revision is finished.
    pub fn finished(&self) -> bool {
        self.finished
    }
}

/// Current run and provider-attempt lifecycle state.
#[derive(Debug, Default)]
pub struct StatusRender {
    active_run: Option<RunId>,
    active_attempts: HashSet<(RequestId, ProviderAttemptId)>,
}

impl StatusRender {
    fn on_record(&mut self, record: &ValidatedRecord) {
        match record.event() {
            Event::RunStarted { run_id } => self.active_run = Some(*run_id),
            Event::RequestStarted {
                request_id,
                attempt_id,
                ..
            } => {
                self.active_attempts.insert((*request_id, *attempt_id));
            }
            Event::AssistantTurn {
                request_id,
                attempt_id,
                ..
            }
            | Event::ProviderAttemptFailed {
                request_id,
                attempt_id,
                ..
            } => {
                self.active_attempts.remove(&(*request_id, *attempt_id));
            }
            Event::RunFinished { .. } => {
                self.active_run = None;
                self.active_attempts.clear();
            }
            _ => {}
        }
    }

    /// Active run, if any.
    pub fn active_run(&self) -> Option<RunId> {
        self.active_run
    }

    /// Number of provider attempts without a terminal event.
    pub fn active_attempt_count(&self) -> usize {
        self.active_attempts.len()
    }
}

/// Usage view. V1 records usage on provider terminal events during the provider migration.
#[derive(Debug, Default)]
pub struct UsageRender {
    completed_attempts: usize,
    usage: ProviderUsage,
}

impl UsageRender {
    fn on_record(&mut self, record: &ValidatedRecord) {
        match record.event() {
            Event::AssistantTurn { usage, .. } | Event::ProviderAttemptFailed { usage, .. } => {
                self.completed_attempts += 1;
                if let Some(usage) = usage {
                    add_usage(&mut self.usage, *usage);
                }
            }
            _ => {}
        }
    }

    /// Count of provider attempts with durable terminal records.
    pub fn completed_attempts(&self) -> usize {
        self.completed_attempts
    }

    /// Aggregate provider-reported usage. Missing source counters remain absent.
    pub fn total(&self) -> ProviderUsage {
        self.usage
    }
}

fn add_usage(total: &mut ProviderUsage, usage: ProviderUsage) {
    total.input_tokens = add_optional(total.input_tokens, usage.input_tokens);
    total.output_tokens = add_optional(total.output_tokens, usage.output_tokens);
    total.reasoning_tokens = add_optional(total.reasoning_tokens, usage.reasoning_tokens);
    total.cache_write_tokens = add_optional(total.cache_write_tokens, usage.cache_write_tokens);
    total.cache_read_tokens = add_optional(total.cache_read_tokens, usage.cache_read_tokens);
}

fn add_optional(total: Option<u64>, value: Option<u64>) -> Option<u64> {
    match (total, value) {
        (Some(total), Some(value)) => total.checked_add(value),
        (Some(total), None) => Some(total),
        (None, Some(value)) => Some(value),
        (None, None) => None,
    }
}

/// Project-journal view. Snapshot events are added with the workspace-journal migration.
#[derive(Debug, Default)]
pub struct ProjectJournalRender {
    snapshot: Option<String>,
}

impl ProjectJournalRender {
    fn on_record(&mut self, record: &ValidatedRecord) {
        if let Event::ProjectJournalSnapshot { markdown } = record.event() {
            self.snapshot = markdown.clone();
        }
    }

    /// Latest captured Markdown, if the journal is present.
    pub fn snapshot(&self) -> Option<&str> {
        self.snapshot.as_deref()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fs::session_log::{
        EpochId, Event, ProviderAttemptId, RequestId, RunId, SessionId, SessionLog,
    };

    #[test]
    fn tool_results_are_released_only_after_batch_completion() {
        let path = std::env::temp_dir().join(format!("skope-render-{}", uuid::Uuid::now_v7()));
        let mut log = SessionLog::create(&path, SessionId::new_now().unwrap()).unwrap();
        let epoch_id = EpochId::new();
        let run_id = RunId::new();
        let request_id = RequestId::new();
        let attempt_id = ProviderAttemptId::new();
        let turn_id = TurnId::new();
        let mut renders = SessionRenders::default();
        for event in [
            Event::ContextEpochStarted {
                epoch_id,
                previous_epoch_id: None,
            },
            Event::RunStarted { run_id },
            Event::UserMessage {
                run_id,
                text: "inspect".into(),
            },
            Event::RequestStarted {
                request_id,
                attempt_id,
                run_id,
                epoch_id,
            },
            Event::AssistantTurn {
                request_id,
                attempt_id,
                run_id,
                turn_id,
                tool_calls: 1,
                usage: None,
            },
            Event::ToolCallTerminal {
                execution_id: None,
                turn_id,
                call_index: 0,
                outcome: ToolOutcome::CancelledBeforeStart,
                content: "cancelled".into(),
            },
        ] {
            let record = log.append(event).unwrap();
            renders.on_record(&record);
        }
        assert_eq!(renders.context().messages().len(), 2);
        let batch = log.append(Event::ToolBatchCompleted { turn_id }).unwrap();
        renders.on_record(&batch);
        assert_eq!(renders.context().messages().len(), 3);
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn plan_runtime_journal_and_usage_replay() {
        let path = std::env::temp_dir().join(format!("skope-render-{}", uuid::Uuid::now_v7()));
        let mut log = SessionLog::create(&path, SessionId::new_now().unwrap()).unwrap();
        let epoch_id = EpochId::new();
        let run_id = RunId::new();
        let request_id = RequestId::new();
        let attempt_id = ProviderAttemptId::new();
        let turn_id = TurnId::new();
        let usage = ProviderUsage {
            input_tokens: Some(10),
            output_tokens: Some(4),
            ..ProviderUsage::default()
        };
        let mut renders = SessionRenders::default();
        for event in [
            Event::ContextEpochStarted {
                epoch_id,
                previous_epoch_id: None,
            },
            Event::RunStarted { run_id },
            Event::RuntimeSnapshot {
                run_id,
                environment_xml: "<env/>".into(),
                skills: vec![SkillSummary {
                    name: "review".into(),
                    location: "skills/review".into(),
                    description: "Review code".into(),
                }],
            },
            Event::ProjectJournalSnapshot {
                markdown: Some("# Current State".into()),
            },
            Event::PlanReplaced {
                revision: 1,
                markdown: "# Plan".into(),
            },
            Event::PlanFinished {
                revision: 1,
                summary: "done".into(),
            },
            Event::RequestStarted {
                request_id,
                attempt_id,
                run_id,
                epoch_id,
            },
            Event::AssistantTurn {
                request_id,
                attempt_id,
                run_id,
                turn_id,
                tool_calls: 0,
                usage: Some(usage),
            },
            Event::RunFinished {
                run_id,
                reason: "completed".into(),
            },
        ] {
            let record = log.append(event).unwrap();
            renders.on_record(&record);
        }
        assert_eq!(renders.plan().markdown(), Some("# Plan"));
        assert!(renders.plan().finished());
        assert_eq!(
            renders.project_journal().snapshot(),
            Some("# Current State")
        );
        assert_eq!(
            renders.context().runtime().unwrap().environment_xml(),
            "<env/>"
        );
        assert_eq!(renders.usage().total().input_tokens, Some(10));
        assert_eq!(renders.status().active_run(), None);
        assert_eq!(renders.context().active_epoch(), Some(epoch_id));
        let _ = std::fs::remove_file(path);
    }
}
