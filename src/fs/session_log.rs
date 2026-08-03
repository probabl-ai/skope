//! Typed, append-only session log used by the V1 context lifecycle.
//!
//! This module owns the durable envelope. A record's UUIDv7 event ID and
//! contiguous sequence are its only durable identities; legacy journal
//! envelopes are never nested in V1 records.

use std::collections::{HashMap, HashSet};
use std::fs::{self, File, OpenOptions};
use std::io::{BufRead, BufReader, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

use anyhow::{bail, ensure, Context, Result};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::fs::session::SessionId;

pub mod audit;
pub mod renders;

pub use audit::{
    ApprovalDecision, AuditEvent, CellEnvelope, CellStatus, ContextReductionMode, Display,
    GitCommitKind, GitCommitOutcome, KernelRestartReason, PermissionActor, PermissionDecision,
    PlanStep, ResultValue, ScriptEnvelopeRecord, ScriptStatus,
};

/// Maximum header line length, excluding its trailing newline.
pub const MAX_HEADER_LINE_BYTES: usize = 4 * 1024;
/// Maximum durable record line length, excluding its trailing newline.
pub const MAX_RECORD_LINE_BYTES: usize = 8 * 1024 * 1024;
/// Maximum nesting permitted in a JSONL header or record.
pub const MAX_JSON_DEPTH: usize = 64;

macro_rules! uuid_id {
    ($name:ident, $description:literal) => {
        #[doc = $description]
        #[derive(
            Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize,
        )]
        #[serde(transparent)]
        pub struct $name(Uuid);

        impl $name {
            /// Allocate a new UUIDv7 identity.
            #[allow(clippy::new_without_default)]
            pub fn new() -> Self {
                Self(Uuid::now_v7())
            }

            /// Parse and validate a UUIDv7 identity at a wire boundary.
            pub fn parse(value: &str) -> Result<Self> {
                let value = Uuid::parse_str(value).context("parse UUID")?;
                ensure!(value.get_version_num() == 7, "expected UUIDv7");
                Ok(Self(value))
            }

            fn validate(self, field: &str) -> Result<()> {
                ensure!(self.0.get_version_num() == 7, "{field} must be UUIDv7");
                Ok(())
            }
        }

        impl std::fmt::Display for $name {
            fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                self.0.fmt(formatter)
            }
        }
    };
}

uuid_id!(EventId, "Durable event identity.");
uuid_id!(RunId, "One user-initiated agent run.");
uuid_id!(TurnId, "One accepted assistant turn.");
uuid_id!(
    RequestId,
    "Logical provider request identity across retries."
);
uuid_id!(ProviderAttemptId, "One provider attempt for a request.");
uuid_id!(ExecutionId, "One claimed tool execution.");
uuid_id!(EpochId, "One active context epoch.");
uuid_id!(CompactionId, "One two-pass context reduction.");
uuid_id!(KernelBootstrapId, "One clean kernel bootstrap.");

/// Contiguous record sequence in one session log.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct Sequence(u64);

impl Sequence {
    /// First durable record sequence.
    pub const FIRST: Self = Self(1);

    /// Construct a nonzero sequence.
    pub fn new(value: u64) -> Result<Self> {
        ensure!(value != 0, "sequence must be nonzero");
        Ok(Self(value))
    }

    /// Raw sequence value.
    pub fn get(self) -> u64 {
        self.0
    }

    fn next(self) -> Result<Self> {
        Self::new(
            self.0
                .checked_add(1)
                .context("session sequence exhausted")?,
        )
    }
}

/// Single supported on-disk session-log format.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum LogFormat {
    /// Skope's typed session log.
    SkopeSession,
}

/// Single supported on-disk session-log version.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LogVersion {
    /// First typed session-log format.
    V1,
}

/// First JSONL row for every V1 session log.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LogHeader {
    /// Format discriminator.
    pub format: LogFormat,
    /// Whole-log schema version.
    pub version: LogVersion,
    /// Session this file belongs to.
    pub session_id: SessionId,
}

/// One durable event row after a [`LogHeader`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Record {
    /// Contiguous sequence allocated by the writer.
    pub seq: Sequence,
    /// Unique durable event identity.
    pub id: EventId,
    /// Typed lifecycle fact.
    pub event: Event,
}

/// Typed V1 lifecycle facts.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(
    tag = "type",
    content = "data",
    rename_all = "snake_case",
    deny_unknown_fields
)]
pub enum Event {
    /// One closed audit payload associated with an optional tool execution.
    ///
    /// Audit records describe effects such as files, cells, permissions, and
    /// git. They are not an envelope around the legacy journal format.
    Audit {
        /// Durable tool execution that produced this audit fact, when any.
        execution_id: Option<ExecutionId>,
        /// Typed audit payload.
        event: AuditEvent,
    },
    /// Starts or changes the active portable context epoch.
    ContextEpochStarted {
        /// New active epoch.
        epoch_id: EpochId,
        /// Epoch replaced by this event, if any.
        previous_epoch_id: Option<EpochId>,
    },
    /// Records the start of a fresh kernel for one context epoch.
    KernelBootstrapStarted {
        /// Bootstrap identity.
        bootstrap_id: KernelBootstrapId,
        /// Context epoch served by the fresh kernel.
        epoch_id: EpochId,
        /// Whether the kernel starts with no prior in-memory state.
        clean: bool,
    },
    /// Records that the fresh kernel is ready for work.
    KernelBootstrapReady {
        /// Bootstrap identity started by `KernelBootstrapStarted`.
        bootstrap_id: KernelBootstrapId,
    },
    /// Snapshot of dynamic request suffix inputs for a run.
    RuntimeSnapshot {
        run_id: RunId,
        environment_xml: String,
        skills: Vec<SkillSummary>,
    },
    /// Snapshot of user-curated project context used by later requests.
    ProjectJournalSnapshot { markdown: Option<String> },
    /// Starts a user run.
    RunStarted { run_id: RunId },
    /// Durable user input for a run.
    UserMessage { run_id: RunId, text: String },
    /// Starts one provider attempt.
    RequestStarted {
        request_id: RequestId,
        attempt_id: ProviderAttemptId,
        run_id: RunId,
        epoch_id: EpochId,
    },
    /// Accepted provider output.
    AssistantTurn {
        request_id: RequestId,
        attempt_id: ProviderAttemptId,
        run_id: RunId,
        turn_id: TurnId,
        tool_calls: u32,
        usage: Option<ProviderUsage>,
    },
    /// Terminal provider failure, including cancellation and interruption.
    ProviderAttemptFailed {
        request_id: RequestId,
        attempt_id: ProviderAttemptId,
        run_id: RunId,
        reason: String,
        usage: Option<ProviderUsage>,
    },
    /// Durable claim before a tool is invoked.
    ToolExecutionStarted {
        execution_id: ExecutionId,
        turn_id: TurnId,
        call_index: u32,
    },
    /// Terminal outcome for a tool call.
    ToolCallTerminal {
        execution_id: Option<ExecutionId>,
        turn_id: TurnId,
        call_index: u32,
        outcome: ToolOutcome,
        content: String,
    },
    /// Closes one complete tool batch.
    ToolBatchCompleted { turn_id: TurnId },
    /// Starts a durable two-pass compaction.
    ReductionDraftAccepted { compaction_id: CompactionId },
    /// Completes a compaction and activates its replacement epoch.
    ContextCompacted {
        compaction_id: CompactionId,
        epoch_id: EpochId,
    },
    /// Permanently closes a failed compaction.
    CompactionAbandoned {
        compaction_id: CompactionId,
        reason: String,
    },
    /// Replaces the authoritative current plan revision.
    PlanReplaced { revision: u64, markdown: String },
    /// Marks the current plan revision complete.
    PlanFinished { revision: u64, summary: String },
    /// Closes a run.
    RunFinished { run_id: RunId, reason: String },
}

/// Tool outcome persisted after an execution claim.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ToolOutcome {
    /// Tool completed successfully.
    Ok,
    /// Tool returned an error.
    Error,
    /// Cancellation happened before the tool was claimed.
    CancelledBeforeStart,
    /// Cancellation was requested but had no effect.
    CancelledNoEffect,
    /// A crash made the side-effect outcome unknowable.
    OutcomeUnknown,
}

/// Bounded skill metadata injected into one runtime snapshot.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SkillSummary {
    /// Stable skill name.
    pub name: String,
    /// Source location shown to the provider.
    pub location: String,
    /// Bounded skill description.
    pub description: String,
}

/// Provider-reported token usage for one terminal request attempt.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProviderUsage {
    /// Input tokens not served by cache.
    pub input_tokens: Option<u64>,
    /// Output tokens.
    pub output_tokens: Option<u64>,
    /// Provider-reported reasoning tokens.
    pub reasoning_tokens: Option<u64>,
    /// Tokens written to the provider cache.
    pub cache_write_tokens: Option<u64>,
    /// Tokens read from the provider cache.
    pub cache_read_tokens: Option<u64>,
}

/// Record that passed framing, identity, sequence, and lifecycle validation.
#[derive(Debug, Clone, PartialEq)]
pub struct ValidatedRecord(Record);

impl ValidatedRecord {
    /// Durable sequence.
    pub fn sequence(&self) -> Sequence {
        self.0.seq
    }

    /// Durable event identity.
    pub fn id(&self) -> EventId {
        self.0.id
    }

    /// Typed lifecycle fact.
    pub fn event(&self) -> &Event {
        &self.0.event
    }

    /// Borrow the durable record for serialization or projection.
    pub fn record(&self) -> &Record {
        &self.0
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RequestState {
    Active { run_id: RunId },
    Terminal,
}

#[derive(Debug, Clone, Default)]
struct ValidatorState {
    next_sequence: Option<Sequence>,
    event_ids: HashSet<EventId>,
    epochs: HashSet<EpochId>,
    active_epoch: Option<EpochId>,
    active_kernel_bootstraps: HashSet<KernelBootstrapId>,
    runs: HashSet<RunId>,
    requests: HashMap<(RequestId, ProviderAttemptId), RequestState>,
    turns: HashMap<TurnId, u32>,
    executions: HashSet<ExecutionId>,
    terminal_calls: HashSet<(TurnId, u32)>,
    batches: HashSet<TurnId>,
    compactions: HashSet<CompactionId>,
}

impl ValidatorState {
    fn validate(&mut self, record: &Record) -> Result<()> {
        record.id.validate("event id")?;
        let expected = self.next_sequence.unwrap_or(Sequence::FIRST);
        ensure!(
            record.seq == expected,
            "expected sequence {}, got {}",
            expected.get(),
            record.seq.get()
        );
        ensure!(
            self.event_ids.insert(record.id),
            "duplicate event id {}",
            record.id
        );
        self.validate_event(&record.event)?;
        self.next_sequence = Some(record.seq.next()?);
        Ok(())
    }

    fn validate_event(&mut self, event: &Event) -> Result<()> {
        match event {
            Event::Audit { execution_id, .. } => {
                if let Some(execution_id) = execution_id {
                    execution_id.validate("audit execution id")?;
                    ensure!(
                        self.executions.contains(execution_id),
                        "audit references unknown execution"
                    );
                }
            }
            Event::ContextEpochStarted {
                epoch_id,
                previous_epoch_id,
            } => {
                epoch_id.validate("epoch id")?;
                if let Some(previous_epoch_id) = previous_epoch_id {
                    previous_epoch_id.validate("previous epoch id")?;
                    ensure!(
                        Some(*previous_epoch_id) == self.active_epoch,
                        "epoch does not replace the active epoch"
                    );
                } else {
                    ensure!(self.active_epoch.is_none(), "initial epoch already exists");
                }
                ensure!(self.epochs.insert(*epoch_id), "duplicate epoch id");
                self.active_epoch = Some(*epoch_id);
            }
            Event::KernelBootstrapStarted {
                bootstrap_id,
                epoch_id,
                clean,
            } => {
                bootstrap_id.validate("kernel bootstrap id")?;
                epoch_id.validate("kernel bootstrap epoch id")?;
                ensure!(*clean, "V1 kernel bootstrap must be clean");
                ensure!(
                    Some(*epoch_id) == self.active_epoch,
                    "kernel bootstrap references inactive epoch"
                );
                ensure!(
                    self.active_kernel_bootstraps.insert(*bootstrap_id),
                    "duplicate kernel bootstrap id"
                );
            }
            Event::KernelBootstrapReady { bootstrap_id } => {
                bootstrap_id.validate("kernel bootstrap id")?;
                ensure!(
                    self.active_kernel_bootstraps.remove(bootstrap_id),
                    "kernel bootstrap ready references no active bootstrap"
                );
            }
            Event::RunStarted { run_id } => {
                run_id.validate("run id")?;
                ensure!(self.active_epoch.is_some(), "run requires an active epoch");
                ensure!(self.runs.is_empty(), "a session permits one active run");
                ensure!(self.runs.insert(*run_id), "duplicate run id");
            }
            Event::RuntimeSnapshot { run_id, .. } => {
                run_id.validate("run id")?;
                ensure!(
                    self.runs.contains(run_id),
                    "runtime snapshot references unknown run"
                );
            }
            Event::ProjectJournalSnapshot { .. } => {}
            Event::UserMessage { run_id, .. } => {
                run_id.validate("run id")?;
                ensure!(
                    self.runs.contains(run_id),
                    "user message references unknown run"
                );
            }
            Event::RequestStarted {
                request_id,
                attempt_id,
                run_id,
                epoch_id,
            } => {
                request_id.validate("request id")?;
                attempt_id.validate("provider attempt id")?;
                run_id.validate("run id")?;
                epoch_id.validate("epoch id")?;
                ensure!(self.runs.contains(run_id), "request references unknown run");
                ensure!(
                    Some(*epoch_id) == self.active_epoch,
                    "request references inactive epoch"
                );
                ensure!(
                    self.requests
                        .insert(
                            (*request_id, *attempt_id),
                            RequestState::Active { run_id: *run_id }
                        )
                        .is_none(),
                    "duplicate provider attempt"
                );
            }
            Event::AssistantTurn {
                request_id,
                attempt_id,
                run_id,
                turn_id,
                tool_calls,
                ..
            } => {
                turn_id.validate("turn id")?;
                self.terminal_request(*request_id, *attempt_id, *run_id)?;
                ensure!(
                    self.turns.insert(*turn_id, *tool_calls).is_none(),
                    "duplicate turn id"
                );
            }
            Event::ProviderAttemptFailed {
                request_id,
                attempt_id,
                run_id,
                ..
            } => self.terminal_request(*request_id, *attempt_id, *run_id)?,
            Event::ToolExecutionStarted {
                execution_id,
                turn_id,
                call_index,
            } => {
                execution_id.validate("execution id")?;
                let call_count = self.turn_calls(*turn_id)?;
                ensure!(
                    *call_index < call_count,
                    "tool call index is outside assistant turn"
                );
                ensure!(
                    self.executions.insert(*execution_id),
                    "duplicate execution id"
                );
            }
            Event::ToolCallTerminal {
                execution_id,
                turn_id,
                call_index,
                outcome,
                ..
            } => {
                let call_count = self.turn_calls(*turn_id)?;
                ensure!(
                    *call_index < call_count,
                    "tool call index is outside assistant turn"
                );
                if let Some(execution_id) = execution_id {
                    execution_id.validate("execution id")?;
                    ensure!(
                        self.executions.contains(execution_id),
                        "terminal references unknown execution"
                    );
                } else {
                    ensure!(
                        *outcome == ToolOutcome::CancelledBeforeStart,
                        "missing execution id requires cancelled-before-start"
                    );
                }
                ensure!(
                    self.terminal_calls.insert((*turn_id, *call_index)),
                    "duplicate tool terminal"
                );
            }
            Event::ToolBatchCompleted { turn_id } => {
                let call_count = self.turn_calls(*turn_id)?;
                ensure!(call_count > 0, "tool batch requires a tool-bearing turn");
                ensure!(!self.batches.contains(turn_id), "duplicate tool batch");
                for call_index in 0..call_count {
                    ensure!(
                        self.terminal_calls.contains(&(*turn_id, call_index)),
                        "tool batch has missing terminal"
                    );
                }
                self.batches.insert(*turn_id);
            }
            Event::ReductionDraftAccepted { compaction_id } => {
                compaction_id.validate("compaction id")?;
                ensure!(
                    self.compactions.insert(*compaction_id),
                    "duplicate compaction draft"
                );
            }
            Event::ContextCompacted {
                compaction_id,
                epoch_id,
            } => {
                compaction_id.validate("compaction id")?;
                epoch_id.validate("epoch id")?;
                ensure!(
                    self.compactions.remove(compaction_id),
                    "compaction has no accepted draft"
                );
                ensure!(self.epochs.insert(*epoch_id), "duplicate epoch id");
                self.active_epoch = Some(*epoch_id);
            }
            Event::CompactionAbandoned { compaction_id, .. } => {
                compaction_id.validate("compaction id")?;
                ensure!(
                    self.compactions.remove(compaction_id),
                    "compaction has no accepted draft"
                );
            }
            Event::PlanReplaced { revision, .. } => {
                ensure!(*revision != 0, "plan revision must be nonzero");
            }
            Event::PlanFinished { revision, .. } => {
                ensure!(*revision != 0, "plan revision must be nonzero");
            }
            Event::RunFinished { run_id, .. } => {
                run_id.validate("run id")?;
                ensure!(self.runs.remove(run_id), "run is not active");
                ensure!(
                    !self
                        .requests
                        .values()
                        .any(|state| matches!(state, RequestState::Active { run_id: active } if active == run_id)),
                    "run has an active provider attempt"
                );
                ensure!(
                    self.turns
                        .iter()
                        .all(|(turn_id, call_count)| *call_count == 0
                            || self.batches.contains(turn_id)),
                    "run has an incomplete tool batch"
                );
            }
        }
        Ok(())
    }

    fn terminal_request(
        &mut self,
        request_id: RequestId,
        attempt_id: ProviderAttemptId,
        run_id: RunId,
    ) -> Result<()> {
        request_id.validate("request id")?;
        attempt_id.validate("provider attempt id")?;
        run_id.validate("run id")?;
        let state = self
            .requests
            .get_mut(&(request_id, attempt_id))
            .context("provider terminal references unknown attempt")?;
        ensure!(
            *state == RequestState::Active { run_id },
            "provider attempt already has a terminal"
        );
        *state = RequestState::Terminal;
        Ok(())
    }

    fn turn_calls(&self, turn_id: TurnId) -> Result<u32> {
        turn_id.validate("turn id")?;
        self.turns
            .get(&turn_id)
            .copied()
            .context("tool event references unknown turn")
    }
}

/// V1 session-log file with validated in-memory lifecycle state.
pub struct SessionLog {
    path: PathBuf,
    header: LogHeader,
    validator: ValidatorState,
    poisoned: bool,
}

impl SessionLog {
    /// Create a new V1 log at a path that does not yet exist.
    pub fn create(path: impl Into<PathBuf>, session_id: SessionId) -> Result<Self> {
        session_id.validate("session id")?;
        let path = path.into();
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).with_context(|| format!("create {}", parent.display()))?;
        }
        let header = LogHeader {
            format: LogFormat::SkopeSession,
            version: LogVersion::V1,
            session_id,
        };
        let mut bytes = serde_json::to_vec(&header).context("serialize session log header")?;
        ensure!(
            bytes.len() <= MAX_HEADER_LINE_BYTES,
            "session log header exceeds limit"
        );
        bytes.push(b'\n');
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&path)
            .with_context(|| format!("create session log {}", path.display()))?;
        file.write_all(&bytes).context("write session log header")?;
        file.sync_data().context("sync session log header")?;
        sync_parent_directory(&path)?;
        Ok(Self {
            path,
            header,
            validator: ValidatorState::default(),
            poisoned: false,
        })
    }

    /// Open, repair a torn final line, and validate an existing V1 log.
    pub fn open(path: impl Into<PathBuf>, expected_session_id: SessionId) -> Result<Self> {
        expected_session_id.validate("expected session id")?;
        let path = path.into();
        repair_torn_tail(&path)?;
        let mut reader =
            BufReader::new(File::open(&path).with_context(|| format!("open {}", path.display()))?);
        let header_line = read_bounded_line(&mut reader, MAX_HEADER_LINE_BYTES, "header")?
            .context("session log is missing its header")?;
        let header: LogHeader = parse_json(&header_line, "header")?;
        header.session_id.validate("header session id")?;
        ensure!(
            header.format == LogFormat::SkopeSession,
            "unexpected session log format"
        );
        ensure!(
            header.version == LogVersion::V1,
            "unsupported session log version"
        );
        ensure!(
            header.session_id == expected_session_id,
            "session log header does not match its directory"
        );

        let mut validator = ValidatorState::default();
        let mut line_number = 1;
        while let Some(line) = read_bounded_line(&mut reader, MAX_RECORD_LINE_BYTES, "record")? {
            line_number += 1;
            let record: Record = parse_json(&line, &format!("record {line_number}"))?;
            validator
                .validate(&record)
                .with_context(|| format!("validate record {line_number}"))?;
        }
        Ok(Self {
            path,
            header,
            validator,
            poisoned: false,
        })
    }

    /// Reopen a poisoned writer after uncertain append recovery.
    pub fn reopen(&self) -> Result<Self> {
        Self::open(&self.path, self.header.session_id)
    }

    /// Header for this log.
    pub fn header(&self) -> &LogHeader {
        &self.header
    }

    /// Path to the durable JSONL file.
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Append one typed event and sync it before returning a validated record.
    pub fn append(&mut self, event: Event) -> Result<ValidatedRecord> {
        ensure!(
            !self.poisoned,
            "session log writer is poisoned; reopen before appending"
        );
        let record = Record {
            seq: self.validator.next_sequence.unwrap_or(Sequence::FIRST),
            id: EventId::new(),
            event,
        };
        let mut candidate = self.validator.clone();
        candidate
            .validate(&record)
            .context("validate session log append")?;
        let mut bytes = serde_json::to_vec(&record).context("serialize session log record")?;
        ensure!(
            bytes.len() <= MAX_RECORD_LINE_BYTES,
            "session log record exceeds limit"
        );
        bytes.push(b'\n');

        let result = (|| -> Result<()> {
            let mut file = OpenOptions::new()
                .append(true)
                .open(&self.path)
                .with_context(|| format!("open {} for append", self.path.display()))?;
            file.write_all(&bytes)
                .context("append session log record")?;
            file.sync_data().context("sync session log record")?;
            Ok(())
        })();
        if let Err(error) = result {
            self.poisoned = true;
            return Err(error);
        }
        self.validator = candidate;
        Ok(ValidatedRecord(record))
    }

    /// Read every validated record from the log.
    pub fn replay(&self) -> Result<Vec<ValidatedRecord>> {
        let mut reader = BufReader::new(
            File::open(&self.path).with_context(|| format!("open {}", self.path.display()))?,
        );
        let header_line = read_bounded_line(&mut reader, MAX_HEADER_LINE_BYTES, "header")?
            .context("session log is missing its header")?;
        let header: LogHeader = parse_json(&header_line, "header")?;
        ensure!(
            header == self.header,
            "session log header changed while open"
        );
        let mut validator = ValidatorState::default();
        let mut records = Vec::new();
        let mut line_number = 1;
        while let Some(line) = read_bounded_line(&mut reader, MAX_RECORD_LINE_BYTES, "record")? {
            line_number += 1;
            let record: Record = parse_json(&line, &format!("record {line_number}"))?;
            validator
                .validate(&record)
                .with_context(|| format!("validate record {line_number}"))?;
            records.push(ValidatedRecord(record));
        }
        Ok(records)
    }
}

fn repair_torn_tail(path: &Path) -> Result<()> {
    let mut file = OpenOptions::new()
        .read(true)
        .write(true)
        .open(path)
        .with_context(|| format!("open {} for repair", path.display()))?;
    let length = file.metadata()?.len();
    if length == 0 {
        return Ok(());
    }
    file.seek(SeekFrom::End(-1))?;
    let mut final_byte = [0_u8; 1];
    file.read_exact(&mut final_byte)?;
    if final_byte == [b'\n'] {
        return Ok(());
    }
    let truncate_at = last_newline_offset(&mut file, length)?;
    file.set_len(truncate_at)?;
    file.sync_data().context("sync repaired session log")?;
    Ok(())
}

fn last_newline_offset(file: &mut File, length: u64) -> Result<u64> {
    const CHUNK_BYTES: usize = 8 * 1024;
    let mut end = length;
    let mut buffer = [0_u8; CHUNK_BYTES];
    while end > 0 {
        let start = end.saturating_sub(CHUNK_BYTES as u64);
        let bytes_to_read = (end - start) as usize;
        file.seek(SeekFrom::Start(start))?;
        file.read_exact(&mut buffer[..bytes_to_read])?;
        if let Some(index) = buffer[..bytes_to_read]
            .iter()
            .rposition(|byte| *byte == b'\n')
        {
            return Ok(start + index as u64 + 1);
        }
        end = start;
    }
    Ok(0)
}

#[cfg(unix)]
fn sync_parent_directory(path: &Path) -> Result<()> {
    let parent = path
        .parent()
        .context("session log has no parent directory")?;
    File::open(parent)
        .with_context(|| format!("open session log parent {}", parent.display()))?
        .sync_all()
        .with_context(|| format!("sync session log parent {}", parent.display()))
}

#[cfg(not(unix))]
fn sync_parent_directory(_: &Path) -> Result<()> {
    Ok(())
}

fn read_bounded_line(
    reader: &mut BufReader<File>,
    limit: usize,
    kind: &str,
) -> Result<Option<Vec<u8>>> {
    let mut line = Vec::new();
    loop {
        let available = reader.fill_buf().context("read session log")?;
        if available.is_empty() {
            if line.is_empty() {
                return Ok(None);
            }
            bail!("unterminated {kind} line survived torn-tail repair");
        }
        if let Some(newline) = available.iter().position(|byte| *byte == b'\n') {
            ensure!(
                line.len() + newline <= limit,
                "{kind} line exceeds {limit} bytes"
            );
            line.extend_from_slice(&available[..newline]);
            reader.consume(newline + 1);
            return Ok(Some(line));
        }
        ensure!(
            line.len() + available.len() <= limit,
            "{kind} line exceeds {limit} bytes"
        );
        line.extend_from_slice(available);
        let consumed = available.len();
        reader.consume(consumed);
    }
}

fn parse_json<T: for<'de> Deserialize<'de>>(line: &[u8], context: &str) -> Result<T> {
    validate_json_shape(line).with_context(|| format!("validate JSON {context}"))?;
    serde_json::from_slice(line).with_context(|| format!("parse JSON {context}"))
}

fn validate_json_shape(line: &[u8]) -> Result<()> {
    let mut deserializer = serde_json::Deserializer::from_slice(line);
    JsonShape::validate(&mut deserializer, 0)?;
    deserializer.end().context("trailing JSON data")?;
    Ok(())
}

struct JsonShape;

impl JsonShape {
    fn validate<'de, D>(deserializer: D, depth: usize) -> Result<(), D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        use serde::de::{Error, MapAccess, SeqAccess, Visitor};

        struct ShapeVisitor {
            depth: usize,
        }

        impl<'de> Visitor<'de> for ShapeVisitor {
            type Value = ();

            fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                formatter.write_str("a JSON value without duplicate object keys")
            }

            fn visit_bool<E>(self, _: bool) -> Result<Self::Value, E>
            where
                E: Error,
            {
                Ok(())
            }

            fn visit_i64<E>(self, _: i64) -> Result<Self::Value, E>
            where
                E: Error,
            {
                Ok(())
            }

            fn visit_u64<E>(self, _: u64) -> Result<Self::Value, E>
            where
                E: Error,
            {
                Ok(())
            }

            fn visit_f64<E>(self, _: f64) -> Result<Self::Value, E>
            where
                E: Error,
            {
                Ok(())
            }

            fn visit_str<E>(self, _: &str) -> Result<Self::Value, E>
            where
                E: Error,
            {
                Ok(())
            }

            fn visit_string<E>(self, _: String) -> Result<Self::Value, E>
            where
                E: Error,
            {
                Ok(())
            }

            fn visit_none<E>(self) -> Result<Self::Value, E>
            where
                E: Error,
            {
                Ok(())
            }

            fn visit_unit<E>(self) -> Result<Self::Value, E>
            where
                E: Error,
            {
                Ok(())
            }

            fn visit_seq<A>(self, mut sequence: A) -> Result<Self::Value, A::Error>
            where
                A: SeqAccess<'de>,
            {
                let depth = self
                    .depth
                    .checked_add(1)
                    .ok_or_else(|| A::Error::custom("JSON depth overflow"))?;
                if depth > MAX_JSON_DEPTH {
                    return Err(A::Error::custom("JSON nesting exceeds limit"));
                }
                while sequence.next_element_seed(ShapeSeed { depth })?.is_some() {}
                Ok(())
            }

            fn visit_map<A>(self, mut map: A) -> Result<Self::Value, A::Error>
            where
                A: MapAccess<'de>,
            {
                let depth = self
                    .depth
                    .checked_add(1)
                    .ok_or_else(|| A::Error::custom("JSON depth overflow"))?;
                if depth > MAX_JSON_DEPTH {
                    return Err(A::Error::custom("JSON nesting exceeds limit"));
                }
                let mut keys = HashSet::new();
                while let Some(key) = map.next_key::<String>()? {
                    if !keys.insert(key.clone()) {
                        return Err(A::Error::custom(format!("duplicate JSON key {key:?}")));
                    }
                    map.next_value_seed(ShapeSeed { depth })?;
                }
                Ok(())
            }
        }

        deserializer.deserialize_any(ShapeVisitor { depth })
    }
}

struct ShapeSeed {
    depth: usize,
}

impl<'de> serde::de::DeserializeSeed<'de> for ShapeSeed {
    type Value = ();

    fn deserialize<D>(self, deserializer: D) -> Result<Self::Value, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        JsonShape::validate(deserializer, self.depth)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_path(name: &str) -> PathBuf {
        std::env::temp_dir().join(format!("skope-session-log-{name}-{}", Uuid::now_v7()))
    }

    fn seeded_log() -> (PathBuf, SessionId, SessionLog, EpochId, RunId) {
        let path = temp_path("seeded");
        let session_id = SessionId::new_now().unwrap();
        let mut log = SessionLog::create(&path, session_id).unwrap();
        let epoch_id = EpochId::new();
        let run_id = RunId::new();
        log.append(Event::ContextEpochStarted {
            epoch_id,
            previous_epoch_id: None,
        })
        .unwrap();
        log.append(Event::RunStarted { run_id }).unwrap();
        (path, session_id, log, epoch_id, run_id)
    }

    #[test]
    fn append_replay_and_reopen_are_deterministic() {
        let (path, session_id, mut log, epoch_id, run_id) = seeded_log();
        log.append(Event::UserMessage {
            run_id,
            text: "Inspect app.rs".into(),
        })
        .unwrap();
        let request_id = RequestId::new();
        let attempt_id = ProviderAttemptId::new();
        log.append(Event::RequestStarted {
            request_id,
            attempt_id,
            run_id,
            epoch_id,
        })
        .unwrap();
        let turn_id = TurnId::new();
        log.append(Event::AssistantTurn {
            request_id,
            attempt_id,
            run_id,
            turn_id,
            tool_calls: 0,
            usage: None,
        })
        .unwrap();
        log.append(Event::RunFinished {
            run_id,
            reason: "completed".into(),
        })
        .unwrap();

        let replay = log.replay().unwrap();
        assert_eq!(replay.len(), 6);
        assert_eq!(replay.last().unwrap().sequence().get(), 6);
        let reopened = SessionLog::open(&path, session_id).unwrap();
        assert_eq!(reopened.replay().unwrap(), replay);
        let _ = fs::remove_file(path);
    }

    #[test]
    fn final_torn_record_is_truncated() {
        let (path, session_id, mut log, _epoch_id, run_id) = seeded_log();
        log.append(Event::UserMessage {
            run_id,
            text: "durable".into(),
        })
        .unwrap();
        drop(log);
        let mut file = OpenOptions::new().append(true).open(&path).unwrap();
        file.write_all(br#"{"seq":4"#).unwrap();
        drop(file);

        let reopened = SessionLog::open(&path, session_id).unwrap();
        assert_eq!(reopened.replay().unwrap().len(), 3);
        assert_eq!(fs::read(&path).unwrap().last(), Some(&b'\n'));
        let _ = fs::remove_file(path);
    }

    #[test]
    fn every_prefix_of_a_final_record_is_repaired() {
        let path = temp_path("prefixes");
        let session_id = SessionId::new_now().unwrap();
        let epoch_id = EpochId::new();
        let record = Record {
            seq: Sequence::FIRST,
            id: EventId::new(),
            event: Event::ContextEpochStarted {
                epoch_id,
                previous_epoch_id: None,
            },
        };
        let record = serde_json::to_vec(&record).unwrap();

        for prefix_len in 1..=record.len() {
            let case_path = path.with_extension(prefix_len.to_string());
            let log = SessionLog::create(&case_path, session_id).unwrap();
            drop(log);
            OpenOptions::new()
                .append(true)
                .open(&case_path)
                .unwrap()
                .write_all(&record[..prefix_len])
                .unwrap();
            let reopened = SessionLog::open(&case_path, session_id).unwrap();
            assert!(reopened.replay().unwrap().is_empty(), "prefix {prefix_len}");
            let _ = fs::remove_file(case_path);
        }
    }

    #[test]
    fn complete_malformed_record_fails_closed() {
        let (path, session_id, log, _epoch_id, _run_id) = seeded_log();
        drop(log);
        fs::OpenOptions::new()
            .append(true)
            .open(&path)
            .unwrap()
            .write_all(b"not-json\n")
            .unwrap();
        assert!(SessionLog::open(&path, session_id).is_err());
        let _ = fs::remove_file(path);
    }

    #[test]
    fn duplicate_json_keys_fail_before_deserialization() {
        assert!(validate_json_shape(br#"{"a":1,"a":2}"#).is_err());
    }

    #[test]
    fn unknown_event_field_fails_closed() {
        let (path, session_id, log, _epoch_id, _run_id) = seeded_log();
        drop(log);
        fs::OpenOptions::new()
            .append(true)
            .open(&path)
            .unwrap()
            .write_all(b"{\"seq\":3,\"id\":\"019cce8a-a2e4-7ce4-9a15-19b8f5f81b55\",\"event\":{\"type\":\"run_started\",\"data\":{\"run_id\":\"019cce8a-a2e4-7ce4-9a15-19b8f5f81b55\",\"extra\":true}}}\n")
            .unwrap();
        assert!(SessionLog::open(&path, session_id).is_err());
        let _ = fs::remove_file(path);
    }

    #[test]
    fn sequence_gap_fails_closed() {
        let (path, session_id, log, _epoch_id, _run_id) = seeded_log();
        drop(log);
        fs::OpenOptions::new()
            .append(true)
            .open(&path)
            .unwrap()
            .write_all(
                format!(
                    "{{\"seq\":4,\"id\":\"{}\",\"event\":{{\"type\":\"run_started\",\"data\":{{\"run_id\":\"{}\"}}}}}}\n",
                    EventId::new(),
                    RunId::new()
                )
                .as_bytes(),
            )
            .unwrap();
        assert!(SessionLog::open(&path, session_id).is_err());
        let _ = fs::remove_file(path);
    }

    #[test]
    fn tool_recovery_shape_requires_batch() {
        let (path, _session_id, mut log, epoch_id, run_id) = seeded_log();
        let request_id = RequestId::new();
        let attempt_id = ProviderAttemptId::new();
        let turn_id = TurnId::new();
        log.append(Event::RequestStarted {
            request_id,
            attempt_id,
            run_id,
            epoch_id,
        })
        .unwrap();
        log.append(Event::AssistantTurn {
            request_id,
            attempt_id,
            run_id,
            turn_id,
            tool_calls: 1,
            usage: None,
        })
        .unwrap();
        log.append(Event::ToolCallTerminal {
            execution_id: None,
            turn_id,
            call_index: 0,
            outcome: ToolOutcome::CancelledBeforeStart,
            content: "cancelled".into(),
        })
        .unwrap();
        assert!(log.append(Event::ToolBatchCompleted { turn_id }).is_ok());
        assert!(log
            .append(Event::RunFinished {
                run_id,
                reason: "completed".into(),
            })
            .is_ok());
        let _ = fs::remove_file(path);
    }

    #[test]
    fn audit_records_use_the_v1_identity_without_a_legacy_envelope() {
        let (path, _session_id, mut log, _epoch_id, _run_id) = seeded_log();
        let record = log
            .append(Event::Audit {
                execution_id: None,
                event: AuditEvent::SkillLoaded {
                    name: "review".into(),
                },
            })
            .unwrap();

        let json = serde_json::to_value(record.record()).unwrap();
        assert_eq!(json.pointer("/event/type").unwrap(), "audit");
        assert_eq!(
            json.pointer("/event/data/event/type").unwrap(),
            "skill_loaded"
        );
        assert!(json.pointer("/event/data/entry").is_none());
        assert!(json.pointer("/event/data/event/id").is_none());
        assert!(json.pointer("/event/data/event/ts").is_none());
        let _ = fs::remove_file(path);
    }

    #[test]
    fn audit_execution_must_follow_its_durable_claim() {
        let (path, _session_id, mut log, _epoch_id, _run_id) = seeded_log();
        assert!(log
            .append(Event::Audit {
                execution_id: Some(ExecutionId::new()),
                event: AuditEvent::SkillLoaded {
                    name: "review".into(),
                },
            })
            .is_err());
        let _ = fs::remove_file(path);
    }
}
