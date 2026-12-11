//! Render journal entries as XML for LLM context.
//!
//! The renderer is a pure, streaming transformation: it walks an `Entry`
//! iterator and yields one XML block per entry. Callers can concatenate
//! (whole-journal render) or feed the chunks into a budget-aware buffer.
//!
//! Tag shape follows `design/02-journal-format.md`.

use std::fmt::Write;

use crate::files::glob::GlobResult;
use crate::files::grep::GrepResult;
use crate::files::read::ReadResult;
use crate::fs::journal::{
    ApprovalDecision, CellEnvelope, CellStatus, Display, Entry, EntryKind, PermissionDecisionKind,
    PlanStep, ResultValue, ScriptEnvelopeRecord, ScriptStatus,
};

/// Lines from the start of an output stream kept verbatim when rendering
/// for the LLM context. The `core::session::BoundedAccumulator` already
/// applies a *bytes* cap on persistence; this is a tighter *lines* cap
/// for the LLM specifically, to keep "show me the first/last bits of a
/// thousand-step CatBoost progress bar" from burning tokens.
const CTX_STREAM_HEAD_LINES: usize = 20;
const CTX_STREAM_TAIL_LINES: usize = 20;

/// Render one entry as an XML block (with a trailing newline).
pub fn render_entry(entry: &Entry) -> String {
    let mut out = String::new();
    write_entry(&mut out, entry);
    out
}

/// Streaming renderer: yields one XML block per entry.
pub fn render_stream<'a, I>(entries: I) -> impl Iterator<Item = String> + 'a
where
    I: IntoIterator<Item = &'a Entry>,
    I::IntoIter: 'a,
{
    entries.into_iter().map(render_entry)
}

/// Convenience: concatenate every entry's rendered block.
pub fn render_all<'a, I>(entries: I) -> String
where
    I: IntoIterator<Item = &'a Entry>,
{
    let mut out = String::new();
    for entry in entries {
        write_entry(&mut out, entry);
    }
    out
}

fn write_entry(out: &mut String, entry: &Entry) {
    match &entry.kind {
        EntryKind::UserIntent { text } => {
            let _ = writeln!(out, "<user_intent id=\"{}\">", escape_attr(&entry.id));
            out.push_str(&escape_text(text));
            out.push('\n');
            out.push_str("</user_intent>\n");
        }
        EntryKind::PlanProposed { steps } => {
            let _ = writeln!(
                out,
                "<plan id=\"{}\" status=\"proposed\">",
                escape_attr(&entry.id)
            );
            for step in steps {
                write_plan_step(out, step);
            }
            out.push_str("</plan>\n");
        }
        EntryKind::PlanApproved { plan_id } => {
            let _ = writeln!(
                out,
                "<plan_approved id=\"{}\" plan_id=\"{}\"/>",
                escape_attr(&entry.id),
                escape_attr(plan_id)
            );
        }
        EntryKind::AgentText { text } => {
            let _ = writeln!(out, "<agent_text id=\"{}\">", escape_attr(&entry.id));
            out.push_str(&escape_text(text));
            out.push('\n');
            out.push_str("</agent_text>\n");
        }
        EntryKind::AgentReasoning { text } => {
            let _ = writeln!(out, "<agent_reasoning id=\"{}\">", escape_attr(&entry.id));
            out.push_str(&escape_text(text));
            out.push('\n');
            out.push_str("</agent_reasoning>\n");
        }
        EntryKind::CellStarted {
            cell_id,
            language,
            code,
        } => {
            let _ = writeln!(
                out,
                "<cell id=\"{}\" language=\"{}\" status=\"started\">",
                escape_attr(cell_id),
                escape_attr(language)
            );
            out.push_str("  <code>");
            out.push_str(&escape_text(code));
            out.push_str("</code>\n");
            out.push_str("</cell>\n");
        }
        EntryKind::CellExec {
            cell_id,
            language,
            code,
            envelope,
        } => {
            write_cell_exec(out, cell_id, language, code, envelope);
        }
        EntryKind::CellAborted { cell_id, reason } => {
            let _ = writeln!(
                out,
                "<cell id=\"{}\" status=\"aborted\">",
                escape_attr(cell_id)
            );
            out.push_str("  <reason>");
            out.push_str(&escape_text(reason));
            out.push_str("</reason>\n");
            out.push_str("</cell>\n");
        }
        EntryKind::ScriptStarted {
            script_id,
            path,
            args,
        } => {
            let _ = writeln!(
                out,
                "<script id=\"{}\" path=\"{}\" args=\"{}\" status=\"started\"/>",
                escape_attr(script_id),
                escape_attr(path),
                escape_attr(&args.join(" "))
            );
        }
        EntryKind::ScriptExec {
            script_id,
            path,
            args,
            envelope,
        } => {
            write_script_exec(out, script_id, path, args, envelope);
        }
        EntryKind::ScriptAborted { script_id, reason } => {
            let _ = writeln!(
                out,
                "<script id=\"{}\" status=\"aborted\">",
                escape_attr(script_id)
            );
            out.push_str("  <reason>");
            out.push_str(&escape_text(reason));
            out.push_str("</reason>\n");
            out.push_str("</script>\n");
        }
        EntryKind::FileAuthored {
            path,
            diff,
            rationale,
        } => {
            let _ = writeln!(
                out,
                "<file_authored id=\"{}\" path=\"{}\">",
                escape_attr(&entry.id),
                escape_attr(path)
            );
            if let Some(r) = rationale {
                out.push_str("  <rationale>");
                out.push_str(&escape_text(r));
                out.push_str("</rationale>\n");
            }
            out.push_str("  <diff>\n");
            out.push_str(&escape_text(diff));
            if !diff.ends_with('\n') {
                out.push('\n');
            }
            out.push_str("  </diff>\n");
            out.push_str("</file_authored>\n");
        }
        EntryKind::SkillLoaded { name } => {
            let _ = writeln!(out, "<skill_loaded name=\"{}\"/>", escape_attr(name));
        }
        EntryKind::Approval {
            permission,
            pattern,
            decision,
        } => {
            let _ = writeln!(
                out,
                "<approval id=\"{}\" permission=\"{}\" pattern=\"{}\" decision=\"{}\"/>",
                escape_attr(&entry.id),
                escape_attr(permission),
                escape_attr(pattern),
                approval_label(*decision)
            );
        }
        EntryKind::DoomLoop { tool, repeats, key } => {
            if key.is_empty() {
                let _ = writeln!(
                    out,
                    "<doom_loop tool=\"{}\" repeats=\"{}\"/>",
                    escape_attr(tool),
                    repeats
                );
            } else {
                let _ = writeln!(
                    out,
                    "<doom_loop tool=\"{}\" repeats=\"{}\" key=\"{}\"/>",
                    escape_attr(tool),
                    repeats,
                    escape_attr(key)
                );
            }
        }
        EntryKind::ToolCall { tool, args, result } => {
            let _ = writeln!(
                out,
                "<tool_call id=\"{}\" tool=\"{}\">",
                escape_attr(&entry.id),
                escape_attr(tool)
            );
            out.push_str("  <args>");
            out.push_str(&escape_text(&args.to_string()));
            out.push_str("</args>\n");
            if let Some(r) = result {
                out.push_str("  <result>");
                out.push_str(&escape_text(&r.to_string()));
                out.push_str("</result>\n");
            }
            out.push_str("</tool_call>\n");
        }
        EntryKind::Error { message, source } => {
            let src = source.as_deref().unwrap_or("");
            let _ = writeln!(
                out,
                "<error id=\"{}\" source=\"{}\">",
                escape_attr(&entry.id),
                escape_attr(src)
            );
            out.push_str(&escape_text(message));
            out.push('\n');
            out.push_str("</error>\n");
        }
        EntryKind::AgentTurn {
            model,
            input_tokens,
            output_tokens,
            cache_creation_input_tokens,
            cache_read_input_tokens,
            duration_ms,
            stop_reason,
            tool_calls,
            tool_errors,
        } => {
            let mut header = format!(
                "<agent_turn id=\"{}\" model=\"{}\" duration_ms=\"{}\"",
                escape_attr(&entry.id),
                escape_attr(model),
                duration_ms,
            );
            if let Some(t) = input_tokens {
                let _ = write!(header, " input_tokens=\"{t}\"");
            }
            if let Some(t) = output_tokens {
                let _ = write!(header, " output_tokens=\"{t}\"");
            }
            if let Some(t) = cache_creation_input_tokens {
                let _ = write!(header, " cache_creation_input_tokens=\"{t}\"");
            }
            if let Some(t) = cache_read_input_tokens {
                let _ = write!(header, " cache_read_input_tokens=\"{t}\"");
            }
            if let Some(s) = stop_reason {
                let _ = write!(header, " stop_reason=\"{}\"", escape_attr(s));
            }
            if let Some(n) = tool_calls {
                let _ = write!(header, " tool_calls=\"{n}\"");
            }
            if let Some(n) = tool_errors {
                let _ = write!(header, " tool_errors=\"{n}\"");
            }
            header.push_str("/>\n");
            out.push_str(&header);
        }
        EntryKind::PermissionRequest {
            request_id,
            tool,
            scope,
            rationale,
        } => {
            let _ = writeln!(
                out,
                "<permission_request id=\"{}\" request_id=\"{}\" tool=\"{}\" scope=\"{}\">",
                escape_attr(&entry.id),
                escape_attr(request_id),
                escape_attr(tool),
                escape_attr(scope)
            );
            if let Some(r) = rationale {
                out.push_str("  <rationale>");
                out.push_str(&escape_text(r));
                out.push_str("</rationale>\n");
            }
            out.push_str("</permission_request>\n");
        }
        EntryKind::PermissionDecision {
            request_id,
            tool,
            scope,
            decision,
            actor,
        } => {
            let _ = writeln!(
                out,
                "<permission_decision id=\"{}\" request_id=\"{}\" tool=\"{}\" scope=\"{}\" decision=\"{}\" actor=\"{}\"/>",
                escape_attr(&entry.id),
                escape_attr(request_id),
                escape_attr(tool),
                escape_attr(scope),
                permission_decision_label(*decision),
                escape_attr(actor)
            );
        }
        EntryKind::AutonomyChanged { from, to } => {
            let _ = writeln!(
                out,
                "<autonomy_changed id=\"{}\" from=\"{}\" to=\"{}\"/>",
                escape_attr(&entry.id),
                escape_attr(from),
                escape_attr(to)
            );
        }
        EntryKind::FileRead {
            path,
            range_start,
            range_end,
            total_lines,
            returned_lines,
            truncated,
        } => {
            let mut tag = format!(
                "<file_read id=\"{}\" path=\"{}\" total_lines=\"{}\" returned_lines=\"{}\"",
                escape_attr(&entry.id),
                escape_attr(path),
                total_lines,
                returned_lines,
            );
            if let (Some(s), Some(e)) = (range_start, range_end) {
                let _ = write!(tag, " range_start=\"{s}\" range_end=\"{e}\"");
            }
            if *truncated {
                tag.push_str(" truncated=\"true\"");
            }
            tag.push_str("/>\n");
            out.push_str(&tag);
        }
        EntryKind::Glob {
            pattern,
            matches,
            truncated,
        } => {
            let mut tag = format!(
                "<glob id=\"{}\" pattern=\"{}\" matches=\"{}\"",
                escape_attr(&entry.id),
                escape_attr(pattern),
                matches
            );
            if *truncated {
                tag.push_str(" truncated=\"true\"");
            }
            tag.push_str("/>\n");
            out.push_str(&tag);
        }
        EntryKind::Grep {
            pattern,
            path,
            matches,
            truncated,
        } => {
            let mut tag = format!(
                "<grep id=\"{}\" pattern=\"{}\" matches=\"{}\"",
                escape_attr(&entry.id),
                escape_attr(pattern),
                matches
            );
            if let Some(p) = path {
                let _ = write!(tag, " path=\"{}\"", escape_attr(p));
            }
            if *truncated {
                tag.push_str(" truncated=\"true\"");
            }
            tag.push_str("/>\n");
            out.push_str(&tag);
        }
        EntryKind::FileCreated {
            path,
            bytes_written,
            snapshot_step,
            lines_added,
            rationale,
        } => {
            let _ = writeln!(
                out,
                "<file_created id=\"{}\" path=\"{}\" bytes=\"{}\" lines_added=\"{}\" snapshot=\"{}\">",
                escape_attr(&entry.id),
                escape_attr(path),
                bytes_written,
                lines_added,
                escape_attr(snapshot_step)
            );
            if let Some(r) = rationale {
                out.push_str("  <rationale>");
                out.push_str(&escape_text(r));
                out.push_str("</rationale>\n");
            }
            out.push_str("</file_created>\n");
        }
        EntryKind::FileEdited {
            path,
            bytes_before,
            bytes_after,
            snapshot_step,
            lines_added,
            lines_removed,
            rationale,
        } => {
            let _ = writeln!(
                out,
                "<file_edited id=\"{}\" path=\"{}\" bytes_before=\"{}\" bytes_after=\"{}\" lines_added=\"{}\" lines_removed=\"{}\" snapshot=\"{}\">",
                escape_attr(&entry.id),
                escape_attr(path),
                bytes_before,
                bytes_after,
                lines_added,
                lines_removed,
                escape_attr(snapshot_step)
            );
            if let Some(r) = rationale {
                out.push_str("  <rationale>");
                out.push_str(&escape_text(r));
                out.push_str("</rationale>\n");
            }
            out.push_str("</file_edited>\n");
        }
        EntryKind::FileDeleted {
            path,
            bytes_removed,
            snapshot_step,
            lines_removed,
            rationale,
        } => {
            let _ = writeln!(
                out,
                "<file_deleted id=\"{}\" path=\"{}\" bytes=\"{}\" lines_removed=\"{}\" snapshot=\"{}\">",
                escape_attr(&entry.id),
                escape_attr(path),
                bytes_removed,
                lines_removed,
                escape_attr(snapshot_step)
            );
            if let Some(r) = rationale {
                out.push_str("  <rationale>");
                out.push_str(&escape_text(r));
                out.push_str("</rationale>\n");
            }
            out.push_str("</file_deleted>\n");
        }
        EntryKind::FileMoved {
            from,
            to,
            bytes,
            snapshot_step,
            dest_snapshot_step,
            rationale,
        } => {
            let _ = writeln!(
                out,
                "<file_moved id=\"{}\" from=\"{}\" to=\"{}\" bytes=\"{}\" snapshot=\"{}\" dest_snapshot=\"{}\">",
                escape_attr(&entry.id),
                escape_attr(from),
                escape_attr(to),
                bytes,
                escape_attr(snapshot_step),
                escape_attr(dest_snapshot_step)
            );
            if let Some(r) = rationale {
                out.push_str("  <rationale>");
                out.push_str(&escape_text(r));
                out.push_str("</rationale>\n");
            }
            out.push_str("</file_moved>\n");
        }
        EntryKind::PlanCreated {
            goal,
            step_count,
            version,
            replaced_previous,
        } => {
            let replaced = if *replaced_previous {
                " replaced=\"true\""
            } else {
                ""
            };
            let _ = writeln!(
                out,
                "<plan_created id=\"{}\" version=\"{}\" steps=\"{}\"{replaced}>",
                escape_attr(&entry.id),
                version,
                step_count,
            );
            out.push_str("  <goal>");
            out.push_str(&escape_text(goal));
            out.push_str("</goal>\n");
            out.push_str("</plan_created>\n");
        }
        EntryKind::PlanUpdated {
            step_id,
            from,
            to,
            result,
            refs,
            reason,
        } => {
            let _ = writeln!(
                out,
                "<plan_updated id=\"{}\" step=\"{}\" from=\"{}\" to=\"{}\">",
                escape_attr(&entry.id),
                escape_attr(step_id),
                escape_attr(from),
                escape_attr(to),
            );
            if let Some(r) = result {
                out.push_str("  <result>");
                out.push_str(&escape_text(r));
                out.push_str("</result>\n");
            }
            if !refs.is_empty() {
                let _ = writeln!(out, "  <refs>{}</refs>", escape_text(&refs.join(",")));
            }
            if let Some(r) = reason {
                out.push_str("  <reason>");
                out.push_str(&escape_text(r));
                out.push_str("</reason>\n");
            }
            out.push_str("</plan_updated>\n");
        }
        EntryKind::PlanFinished { summary } => {
            let _ = writeln!(out, "<plan_finished id=\"{}\">", escape_attr(&entry.id));
            out.push_str("  <summary>");
            out.push_str(&escape_text(summary));
            out.push_str("</summary>\n");
            out.push_str("</plan_finished>\n");
        }
        EntryKind::BacklogAdded { id, item, source } => {
            let src = source.as_deref().unwrap_or("");
            let _ = writeln!(
                out,
                "<backlog_added id=\"{}\" item_id=\"{}\" source=\"{}\">",
                escape_attr(&entry.id),
                escape_attr(id),
                escape_attr(src),
            );
            out.push_str("  <item>");
            out.push_str(&escape_text(item));
            out.push_str("</item>\n");
            out.push_str("</backlog_added>\n");
        }
        EntryKind::BacklogDropped { id, reason } => {
            let _ = writeln!(
                out,
                "<backlog_dropped id=\"{}\" item_id=\"{}\">",
                escape_attr(&entry.id),
                escape_attr(id),
            );
            out.push_str("  <reason>");
            out.push_str(&escape_text(reason));
            out.push_str("</reason>\n");
            out.push_str("</backlog_dropped>\n");
        }
        EntryKind::BacklogRead { open, dropped } => {
            let _ = writeln!(
                out,
                "<backlog_read id=\"{}\" open=\"{}\" dropped=\"{}\"/>",
                escape_attr(&entry.id),
                open,
                dropped
            );
        }
        EntryKind::GitCommit {
            kind,
            step_id,
            outcome,
        } => {
            let kind_str = match kind {
                crate::fs::journal::GitCommitKind::Sync => "sync",
                crate::fs::journal::GitCommitKind::Step => "step",
            };
            match outcome {
                crate::fs::journal::GitCommitOutcome::Committed {
                    short_sha,
                    message,
                    files,
                    ..
                } => {
                    let _ = writeln!(
                        out,
                        "<git_commit id=\"{}\" kind=\"{}\" step=\"{}\" outcome=\"committed\" sha=\"{}\">",
                        escape_attr(&entry.id),
                        kind_str,
                        escape_attr(step_id),
                        escape_attr(short_sha),
                    );
                    out.push_str("  <message>");
                    out.push_str(&escape_text(message));
                    out.push_str("</message>\n");
                    if !files.is_empty() {
                        out.push_str("  <files>");
                        out.push_str(&escape_text(&files.join(", ")));
                        out.push_str("</files>\n");
                    }
                    out.push_str("</git_commit>\n");
                }
                crate::fs::journal::GitCommitOutcome::Clean => {
                    let _ = writeln!(
                        out,
                        "<git_commit id=\"{}\" kind=\"{}\" step=\"{}\" outcome=\"clean\"/>",
                        escape_attr(&entry.id),
                        kind_str,
                        escape_attr(step_id),
                    );
                }
            }
        }
        EntryKind::GitCommitFailed {
            kind,
            step_id,
            reason,
            details,
        } => {
            let kind_str = match kind {
                crate::fs::journal::GitCommitKind::Sync => "sync",
                crate::fs::journal::GitCommitKind::Step => "step",
            };
            let _ = writeln!(
                out,
                "<git_commit_failed id=\"{}\" kind=\"{}\" step=\"{}\">",
                escape_attr(&entry.id),
                kind_str,
                escape_attr(step_id),
            );
            out.push_str("  <reason>");
            out.push_str(&escape_text(reason));
            out.push_str("</reason>\n");
            if !details.is_empty() {
                out.push_str("  <details>");
                out.push_str(&escape_text(details));
                out.push_str("</details>\n");
            }
            out.push_str("</git_commit_failed>\n");
        }
        EntryKind::TurnBudgetReset {
            iterations_used,
            resets_remaining,
        } => {
            let _ = writeln!(
                out,
                "<turn_budget_reset id=\"{}\" iterations_used=\"{}\" resets_remaining=\"{}\"/>",
                escape_attr(&entry.id),
                iterations_used,
                resets_remaining
            );
        }
        EntryKind::TurnBudgetExhausted {
            total_iterations,
            resets_used,
        } => {
            let _ = writeln!(
                out,
                "<turn_budget_exhausted id=\"{}\" total_iterations=\"{}\" resets_used=\"{}\"/>",
                escape_attr(&entry.id),
                total_iterations,
                resets_used
            );
        }
        EntryKind::KernelRestarted {
            reason,
            old_pid,
            new_pid,
        } => {
            let reason_str = match reason {
                crate::fs::journal::KernelRestartReason::UserRequested => "user_requested",
                crate::fs::journal::KernelRestartReason::SessionResumed => "session_resumed",
            };
            let mut tag = format!(
                "<kernel_restarted id=\"{}\" reason=\"{}\"",
                escape_attr(&entry.id),
                reason_str
            );
            if let Some(p) = old_pid {
                let _ = write!(tag, " old_pid=\"{p}\"");
            }
            let _ = write!(tag, " new_pid=\"{new_pid}\"");
            tag.push_str(">\n");
            out.push_str(&tag);
            out.push_str(
                "All in-memory Python state was lost. Variables, imports and functions \
                 from earlier cells no longer exist; re-run the cells you need or \
                 reload artifacts from disk.\n",
            );
            out.push_str("</kernel_restarted>\n");
        }
        EntryKind::ContextReduced { mode, summary, .. } => {
            let mode = match mode {
                crate::fs::journal::ContextReductionMode::Rollover => "rollover",
                crate::fs::journal::ContextReductionMode::EmergencyCompaction => {
                    "emergency_compaction"
                }
            };
            let _ = writeln!(
                out,
                "<context_reduced id=\"{}\" mode=\"{}\">",
                escape_attr(&entry.id),
                mode
            );
            out.push_str(&escape_text(summary));
            out.push_str("\n</context_reduced>\n");
        }
        EntryKind::SessionHandoff { summary, .. } => {
            let _ = writeln!(out, "<session_handoff id=\"{}\">", escape_attr(&entry.id));
            out.push_str(&escape_text(summary));
            out.push_str("\n</session_handoff>\n");
        }
        EntryKind::RolloverPending { .. } => {}
        EntryKind::RolloverCheckpoint { .. } => {}
    }
}

fn write_plan_step(out: &mut String, step: &PlanStep) {
    match step {
        PlanStep::Cell { code } => {
            out.push_str("  <step kind=\"cell\">");
            out.push_str(&escape_text(code));
            out.push_str("</step>\n");
        }
        PlanStep::FileAuthor { path, rationale } => {
            out.push_str("  <step kind=\"file_author\" path=\"");
            out.push_str(&escape_attr(path));
            out.push_str("\">");
            if let Some(r) = rationale {
                out.push_str(&escape_text(r));
            }
            out.push_str("</step>\n");
        }
        PlanStep::ToolCall { tool, args } => {
            out.push_str("  <step kind=\"tool_call\" tool=\"");
            out.push_str(&escape_attr(tool));
            out.push_str("\">");
            out.push_str(&escape_text(&args.to_string()));
            out.push_str("</step>\n");
        }
        PlanStep::Note { text } => {
            out.push_str("  <step kind=\"note\">");
            out.push_str(&escape_text(text));
            out.push_str("</step>\n");
        }
    }
}

/// Trim a stdout/stderr blob for the LLM context: keep the first
/// `CTX_STREAM_HEAD_LINES` and the last `CTX_STREAM_TAIL_LINES`, splicing
/// an explicit elision marker in the middle. Strings shorter than the
/// head+tail threshold are returned unchanged.
///
/// The elision is line-aware so the model never sees a half-line of
/// CatBoost-style progress output.
fn render_stream_for_context(s: &str) -> String {
    if s.is_empty() {
        return String::new();
    }
    // Count lines without allocating a Vec for the whole input.
    let total_lines = s.split_inclusive('\n').count();
    if total_lines <= CTX_STREAM_HEAD_LINES + CTX_STREAM_TAIL_LINES {
        return s.to_string();
    }
    let lines: Vec<&str> = s.split_inclusive('\n').collect();
    let head: String = lines[..CTX_STREAM_HEAD_LINES].concat();
    let tail: String = lines[total_lines - CTX_STREAM_TAIL_LINES..].concat();
    let elided_lines = total_lines - CTX_STREAM_HEAD_LINES - CTX_STREAM_TAIL_LINES;
    let elided_bytes: usize = lines[CTX_STREAM_HEAD_LINES..total_lines - CTX_STREAM_TAIL_LINES]
        .iter()
        .map(|s| s.len())
        .sum();
    let mut out = head;
    if !out.ends_with('\n') {
        out.push('\n');
    }
    let _ = writeln!(
        out,
        "[\u{2026} {elided_lines} lines / {elided_bytes} bytes elided \u{2026}]"
    );
    out.push_str(&tail);
    out
}

fn write_cell_exec(
    out: &mut String,
    cell_id: &str,
    language: &str,
    code: &str,
    envelope: &CellEnvelope,
) {
    let mut header = format!(
        "<cell id=\"{}\" language=\"{}\" status=\"{}\"",
        escape_attr(cell_id),
        escape_attr(language),
        cell_status_label(envelope.status)
    );
    if let Some(ms) = envelope.duration_ms {
        let _ = write!(header, " duration_ms=\"{ms}\"");
    }
    header.push_str(">\n");
    out.push_str(&header);

    out.push_str("  <code>");
    out.push_str(&escape_text(code));
    out.push_str("</code>\n");

    if !envelope.stdout.is_empty() {
        out.push_str("  <stdout>");
        out.push_str(&escape_text(&render_stream_for_context(&envelope.stdout)));
        out.push_str("</stdout>\n");
    }
    if !envelope.stderr.is_empty() {
        out.push_str("  <stderr>");
        out.push_str(&escape_text(&render_stream_for_context(&envelope.stderr)));
        out.push_str("</stderr>\n");
    }
    if let Some(r) = &envelope.result {
        write_result(out, r);
    }
    if let Some(intro) = &envelope.introspection {
        write_introspection(out, intro);
    }
    for d in &envelope.displays {
        write_display(out, d);
    }

    out.push_str("</cell>\n");
}

fn write_script_exec(
    out: &mut String,
    script_id: &str,
    path: &str,
    args: &[String],
    envelope: &ScriptEnvelopeRecord,
) {
    let mut header = format!(
        "<script_exec id=\"{}\" path=\"{}\" status=\"{}\" duration_ms=\"{}\"",
        escape_attr(script_id),
        escape_attr(path),
        script_status_label(envelope.status),
        envelope.duration_ms,
    );
    if !args.is_empty() {
        let _ = write!(header, " args=\"{}\"", escape_attr(&args.join(" ")));
    }
    if let Some(code) = envelope.exit_code {
        let _ = write!(header, " exit_code=\"{code}\"");
    }
    header.push_str(">\n");
    out.push_str(&header);

    if !envelope.stdout.is_empty() {
        out.push_str("  <stdout>");
        out.push_str(&escape_text(&render_stream_for_context(&envelope.stdout)));
        out.push_str("</stdout>\n");
    }
    if !envelope.stderr.is_empty() {
        out.push_str("  <stderr>");
        out.push_str(&escape_text(&render_stream_for_context(&envelope.stderr)));
        out.push_str("</stderr>\n");
    }
    out.push_str("</script_exec>\n");
}

fn script_status_label(s: ScriptStatus) -> &'static str {
    match s {
        ScriptStatus::Ok => "ok",
        ScriptStatus::Error => "error",
        ScriptStatus::TimedOut => "timed_out",
        ScriptStatus::Aborted => "aborted",
    }
}

/// Render a display as a compact placeholder for the agent's context. The
/// LLM doesn't benefit from base64 bytes; show only metadata so it knows
/// "an image was shown to the user".
fn write_display(out: &mut String, d: &Display) {
    let mut tag = format!("  <display mime=\"{}\"", escape_attr(&d.mime));
    if let Some(b) = d.bytes {
        let _ = write!(tag, " bytes=\"{b}\"");
    }
    if let Some(w) = d.width {
        let _ = write!(tag, " width=\"{w}\"");
    }
    if let Some(h) = d.height {
        let _ = write!(tag, " height=\"{h}\"");
    }
    if d.truncated {
        tag.push_str(" truncated=\"true\"");
    }
    tag.push_str("/>\n");
    out.push_str(&tag);
}

fn write_result(out: &mut String, r: &ResultValue) {
    let mut header = format!("  <result type=\"{}\"", escape_attr(&r.ty));
    if let Some(t) = &r.title {
        let _ = write!(header, " title=\"{}\"", escape_attr(t));
    }
    if let Some(h) = &r.handle {
        let _ = write!(header, " handle=\"{}\"", escape_attr(h));
    }
    if r.preview_truncated {
        header.push_str(" truncated=\"true\"");
    }
    header.push('>');
    out.push_str(&header);
    if let Some(p) = &r.preview {
        out.push_str(&escape_text(p));
    }
    out.push_str("</result>\n");
}

fn write_introspection(out: &mut String, value: &serde_json::Value) {
    let kind = value
        .get("kind")
        .and_then(|k| k.as_str())
        .unwrap_or("unknown");
    out.push_str(&format!("  <introspection kind=\"{}\">", escape_attr(kind)));
    // Serialize remaining keys (excluding `kind`) as compact JSON.
    let mut filtered = value.clone();
    if let Some(obj) = filtered.as_object_mut() {
        obj.remove("kind");
    }
    let body = serde_json::to_string(&filtered).unwrap_or_default();
    out.push_str(&escape_text(&body));
    out.push_str("</introspection>\n");
}

fn cell_status_label(s: CellStatus) -> &'static str {
    match s {
        CellStatus::Ok => "ok",
        CellStatus::Error => "error",
        CellStatus::Aborted => "aborted",
    }
}

fn approval_label(d: ApprovalDecision) -> &'static str {
    match d {
        ApprovalDecision::Allow => "allow",
        ApprovalDecision::AllowAlways => "allow_always",
        ApprovalDecision::Deny => "deny",
        ApprovalDecision::DenyAlways => "deny_always",
    }
}

fn permission_decision_label(d: PermissionDecisionKind) -> &'static str {
    match d {
        PermissionDecisionKind::AllowOnce => "allow_once",
        PermissionDecisionKind::AllowSession => "allow_session",
        PermissionDecisionKind::AllowAlways => "allow_always",
        PermissionDecisionKind::Deny => "deny",
    }
}

/// Render a `read` tool result as XML for the LLM tool_result payload.
pub fn render_read(r: &ReadResult) -> String {
    let mut out = String::new();
    let mut tag = format!(
        "<read path=\"{}\" total_lines=\"{}\" returned_lines=\"{}\"",
        escape_attr(&r.path_relative),
        r.total_lines,
        r.returned_lines
    );
    if r.truncated {
        tag.push_str(" truncated=\"true\"");
    }
    tag.push_str(">\n");
    out.push_str(&tag);
    out.push_str(&escape_text(&r.content));
    if !r.content.ends_with('\n') {
        out.push('\n');
    }
    out.push_str("</read>\n");
    out
}

/// Render a `glob` tool result.
pub fn render_glob(r: &GlobResult) -> String {
    let mut out = String::new();
    let mut tag = format!(
        "<glob pattern=\"{}\" matches=\"{}\"",
        escape_attr(&r.pattern),
        r.matches.len()
    );
    if r.truncated {
        tag.push_str(" truncated=\"true\"");
    }
    tag.push_str(">\n");
    out.push_str(&tag);
    for m in &r.matches {
        out.push_str("  <path>");
        out.push_str(&escape_text(m));
        out.push_str("</path>\n");
    }
    out.push_str("</glob>\n");
    out
}

/// Render a `grep` tool result.
pub fn render_grep(r: &GrepResult) -> String {
    let mut out = String::new();
    let mut tag = format!(
        "<grep pattern=\"{}\" matches=\"{}\"",
        escape_attr(&r.pattern),
        r.matches.len()
    );
    if r.truncated {
        tag.push_str(" truncated=\"true\"");
    }
    tag.push_str(">\n");
    out.push_str(&tag);
    for m in &r.matches {
        let _ = writeln!(
            out,
            "  <match path=\"{}\" line=\"{}\">{}</match>",
            escape_attr(&m.path),
            m.line_number,
            escape_text(&m.line)
        );
    }
    out.push_str("</grep>\n");
    out
}

fn escape_attr(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

fn escape_text(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fs::journal::{Entry, EntryKind, PlanStep, ResultValue};

    fn entry(kind: EntryKind) -> Entry {
        Entry {
            id: "01TEST".into(),
            ts: "2026-05-24T14:30:12Z".into(),
            kind,
        }
    }

    #[test]
    fn renders_user_intent() {
        let e = entry(EntryKind::UserIntent {
            text: "hello <world>".into(),
        });
        let xml = render_entry(&e);
        assert_eq!(
            xml,
            "<user_intent id=\"01TEST\">\nhello &lt;world&gt;\n</user_intent>\n"
        );
    }

    #[test]
    fn renders_plan_with_steps() {
        let e = entry(EntryKind::PlanProposed {
            steps: vec![
                PlanStep::Cell {
                    code: "df.shape".into(),
                },
                PlanStep::FileAuthor {
                    path: "src/x.py".into(),
                    rationale: Some("codify".into()),
                },
            ],
        });
        let xml = render_entry(&e);
        assert!(xml.contains("<plan id=\"01TEST\" status=\"proposed\">"));
        assert!(xml.contains("<step kind=\"cell\">df.shape</step>"));
        assert!(xml.contains("<step kind=\"file_author\" path=\"src/x.py\">codify</step>"));
        assert!(xml.ends_with("</plan>\n"));
    }

    #[test]
    fn renders_cell_exec_with_envelope() {
        let e = entry(EntryKind::CellExec {
            cell_id: "c1".into(),
            language: "python".into(),
            code: "1+1".into(),
            envelope: Box::new(CellEnvelope {
                status: CellStatus::Ok,
                stdout: "2\n".into(),
                stderr: String::new(),
                duration_ms: Some(7),
                result: Some(ResultValue {
                    ty: "int".into(),
                    title: None,
                    preview: Some("2".into()),
                    preview_truncated: false,
                    bytes_estimate: None,
                    handle: None,
                }),
                introspection: Some(serde_json::json!({"kind": "scalar", "value": 2})),
                displays: Vec::new(),
            }),
        });
        let xml = render_entry(&e);
        assert!(
            xml.contains("<cell id=\"c1\" language=\"python\" status=\"ok\" duration_ms=\"7\">")
        );
        assert!(xml.contains("<code>1+1</code>"));
        assert!(xml.contains("<stdout>2\n</stdout>"));
        assert!(xml.contains("<result type=\"int\">2</result>"));
        assert!(xml.contains("<introspection kind=\"scalar\">"));
    }

    #[test]
    fn cell_exec_renders_short_stdout_verbatim() {
        // Below the head+tail threshold: no elision marker, exact text.
        let mut s = String::new();
        for i in 0..10 {
            s.push_str(&format!("line{i}\n"));
        }
        let e = entry(EntryKind::CellExec {
            cell_id: "c1".into(),
            language: "python".into(),
            code: "x".into(),
            envelope: Box::new(CellEnvelope {
                status: CellStatus::Ok,
                stdout: s.clone(),
                stderr: String::new(),
                duration_ms: None,
                result: None,
                introspection: None,
                displays: Vec::new(),
            }),
        });
        let xml = render_entry(&e);
        assert!(xml.contains(&format!("<stdout>{s}</stdout>")));
        assert!(!xml.contains("elided"));
    }

    #[test]
    fn script_exec_renders_short_stdout_verbatim() {
        let e = entry(EntryKind::ScriptExec {
            script_id: "s1".into(),
            path: "experiments/x.py".into(),
            args: vec!["--n".into(), "10".into()],
            envelope: Box::new(ScriptEnvelopeRecord {
                status: ScriptStatus::Ok,
                exit_code: Some(0),
                stdout: "hello\n".into(),
                stderr: String::new(),
                duration_ms: 42,
            }),
        });
        let xml = render_entry(&e);
        assert!(xml.contains("<script_exec"), "{xml}");
        assert!(xml.contains("path=\"experiments/x.py\""), "{xml}");
        assert!(xml.contains("status=\"ok\""), "{xml}");
        assert!(xml.contains("duration_ms=\"42\""), "{xml}");
        assert!(xml.contains("exit_code=\"0\""), "{xml}");
        assert!(xml.contains("args=\"--n 10\""), "{xml}");
        assert!(xml.contains("<stdout>hello\n</stdout>"), "{xml}");
        assert!(!xml.contains("elided"), "{xml}");
    }

    #[test]
    fn script_exec_renders_long_stdout_with_elision() {
        let mut s = String::new();
        for i in 0..1000 {
            s.push_str(&format!("step {i}\n"));
        }
        let e = entry(EntryKind::ScriptExec {
            script_id: "s1".into(),
            path: "experiments/x.py".into(),
            args: Vec::new(),
            envelope: Box::new(ScriptEnvelopeRecord {
                status: ScriptStatus::Ok,
                exit_code: Some(0),
                stdout: s,
                stderr: String::new(),
                duration_ms: 1,
            }),
        });
        let xml = render_entry(&e);
        assert!(xml.contains("lines / "), "expected elision marker: {xml}");
        assert!(xml.contains("step 0\n"), "missing head: {xml}");
        assert!(xml.contains("step 999\n"), "missing tail: {xml}");
        assert!(!xml.contains("step 500\n"), "found elided line");
    }

    #[test]
    fn script_exec_includes_exit_code_for_errors() {
        let e = entry(EntryKind::ScriptExec {
            script_id: "s1".into(),
            path: "experiments/x.py".into(),
            args: Vec::new(),
            envelope: Box::new(ScriptEnvelopeRecord {
                status: ScriptStatus::Error,
                exit_code: Some(3),
                stdout: String::new(),
                stderr: "Traceback…\n".into(),
                duration_ms: 5,
            }),
        });
        let xml = render_entry(&e);
        assert!(xml.contains("status=\"error\""), "{xml}");
        assert!(xml.contains("exit_code=\"3\""), "{xml}");
        assert!(xml.contains("<stderr>Traceback…\n</stderr>"), "{xml}");
    }

    #[test]
    fn script_exec_timed_out_has_no_exit_code() {
        let e = entry(EntryKind::ScriptExec {
            script_id: "s1".into(),
            path: "experiments/x.py".into(),
            args: Vec::new(),
            envelope: Box::new(ScriptEnvelopeRecord {
                status: ScriptStatus::TimedOut,
                exit_code: None,
                stdout: String::new(),
                stderr: String::new(),
                duration_ms: 1000,
            }),
        });
        let xml = render_entry(&e);
        assert!(xml.contains("status=\"timed_out\""), "{xml}");
        assert!(!xml.contains("exit_code="), "{xml}");
    }

    #[test]
    fn cell_exec_elides_long_stdout_for_context() {
        // CatBoost-style: a thousand progress lines should collapse to
        // head + marker + tail.
        let mut s = String::new();
        for i in 0..1000 {
            s.push_str(&format!("step {i}\tloss=0.{i:04}\n"));
        }
        let e = entry(EntryKind::CellExec {
            cell_id: "c1".into(),
            language: "python".into(),
            code: "x".into(),
            envelope: Box::new(CellEnvelope {
                status: CellStatus::Ok,
                stdout: s,
                stderr: String::new(),
                duration_ms: None,
                result: None,
                introspection: None,
                displays: Vec::new(),
            }),
        });
        let xml = render_entry(&e);
        assert!(xml.contains("lines / "), "expected elision marker: {xml}");
        assert!(xml.contains("bytes elided"), "{xml}");
        // First and last lines must survive.
        assert!(xml.contains("step 0\tloss=0.0000\n"), "missing head: {xml}");
        assert!(
            xml.contains("step 999\tloss=0.0999\n"),
            "missing tail: {xml}"
        );
        // No middle line: pick one well inside the elided range.
        assert!(
            !xml.contains("step 500\tloss=0.0500\n"),
            "found elided line"
        );
    }

    #[test]
    fn renders_result_with_handle_and_title() {
        let e = entry(EntryKind::CellExec {
            cell_id: "c2".into(),
            language: "python".into(),
            code: "df".into(),
            envelope: Box::new(CellEnvelope {
                status: CellStatus::Ok,
                stdout: String::new(),
                stderr: String::new(),
                duration_ms: None,
                result: Some(ResultValue {
                    ty: "pandas.DataFrame".into(),
                    title: Some("DataFrame · 10000×12".into()),
                    preview: Some("(rows...)".into()),
                    preview_truncated: true,
                    bytes_estimate: Some(832_184),
                    handle: Some("v-9f1".into()),
                }),
                introspection: Some(serde_json::json!({
                    "kind": "dataframe",
                    "rows": 10000,
                    "cols": 12,
                })),
                displays: Vec::new(),
            }),
        });
        let xml = render_entry(&e);
        assert!(
            xml.contains(
                "<result type=\"pandas.DataFrame\" title=\"DataFrame · 10000×12\" handle=\"v-9f1\" truncated=\"true\">"
            ),
            "got {xml}"
        );
        assert!(xml.contains("<introspection kind=\"dataframe\">"));
    }

    #[test]
    fn renders_skill_loaded_self_closing() {
        let e = entry(EntryKind::SkillLoaded {
            name: "audit-data".into(),
        });
        let xml = render_entry(&e);
        assert_eq!(xml, "<skill_loaded name=\"audit-data\"/>\n");
    }

    #[test]
    fn streaming_api_yields_one_block_per_entry() {
        let entries = [
            entry(EntryKind::UserIntent { text: "a".into() }),
            entry(EntryKind::AgentText { text: "b".into() }),
            entry(EntryKind::SkillLoaded { name: "s".into() }),
        ];
        let blocks: Vec<String> = render_stream(entries.iter()).collect();
        assert_eq!(blocks.len(), 3);
        assert!(blocks[0].starts_with("<user_intent"));
        assert!(blocks[1].starts_with("<agent_text"));
        assert!(blocks[2].starts_with("<skill_loaded"));
    }

    #[test]
    fn render_all_concatenates() {
        let entries = [
            entry(EntryKind::UserIntent { text: "a".into() }),
            entry(EntryKind::AgentText { text: "b".into() }),
        ];
        let full = render_all(entries.iter());
        let stream: String = render_stream(entries.iter()).collect();
        assert_eq!(full, stream);
    }

    #[test]
    fn renders_plan_created_with_goal_and_version() {
        let e = entry(EntryKind::PlanCreated {
            goal: "find baseline".into(),
            step_count: 3,
            version: 2,
            replaced_previous: true,
        });
        let xml = render_entry(&e);
        assert!(xml.contains("<plan_created"), "{xml}");
        assert!(xml.contains("version=\"2\""), "{xml}");
        assert!(xml.contains("steps=\"3\""), "{xml}");
        assert!(xml.contains("replaced=\"true\""), "{xml}");
        assert!(xml.contains("<goal>find baseline</goal>"), "{xml}");
    }

    #[test]
    fn renders_plan_updated_with_refs() {
        let e = entry(EntryKind::PlanUpdated {
            step_id: "01_a".into(),
            from: "in_progress".into(),
            to: "done".into(),
            result: Some("50k rows".into()),
            refs: vec!["01HQM".into(), "01HQN".into()],
            reason: None,
        });
        let xml = render_entry(&e);
        assert!(xml.contains("<plan_updated"), "{xml}");
        assert!(xml.contains("step=\"01_a\""), "{xml}");
        assert!(xml.contains("from=\"in_progress\" to=\"done\""), "{xml}");
        assert!(xml.contains("<result>50k rows</result>"), "{xml}");
        assert!(xml.contains("<refs>01HQM,01HQN</refs>"), "{xml}");
    }

    #[test]
    fn renders_plan_finished_with_summary() {
        let e = entry(EntryKind::PlanFinished {
            summary: "baseline AUC 0.82".into(),
        });
        let xml = render_entry(&e);
        assert!(xml.contains("<plan_finished"), "{xml}");
        assert!(
            xml.contains("<summary>baseline AUC 0.82</summary>"),
            "{xml}"
        );
    }

    #[test]
    fn renders_backlog_read_with_counts() {
        let e = entry(EntryKind::BacklogRead {
            open: 3,
            dropped: 1,
        });
        let xml = render_entry(&e);
        assert!(xml.contains("<backlog_read"), "{xml}");
        assert!(xml.contains("open=\"3\""), "{xml}");
        assert!(xml.contains("dropped=\"1\""), "{xml}");
        assert!(xml.ends_with("/>\n"), "{xml}");
    }

    #[test]
    fn renders_backlog_added_and_dropped() {
        let added = entry(EntryKind::BacklogAdded {
            id: "B1".into(),
            item: "log target".into(),
            source: Some("diagnostic".into()),
        });
        let xml = render_entry(&added);
        assert!(xml.contains("<backlog_added"), "{xml}");
        assert!(xml.contains("item_id=\"B1\""), "{xml}");
        assert!(xml.contains("source=\"diagnostic\""), "{xml}");

        let dropped = entry(EntryKind::BacklogDropped {
            id: "B1".into(),
            reason: "superseded".into(),
        });
        let xml = render_entry(&dropped);
        assert!(xml.contains("<backlog_dropped"), "{xml}");
        assert!(xml.contains("item_id=\"B1\""), "{xml}");
        assert!(xml.contains("<reason>superseded</reason>"), "{xml}");
    }

    #[test]
    fn backlog_read_type_name_is_stable() {
        let k = EntryKind::BacklogRead {
            open: 2,
            dropped: 0,
        };
        assert_eq!(k.type_name(), "backlog_read");
    }

    #[test]
    fn type_name_covers_new_plan_and_backlog_variants() {
        let cases = [
            (
                EntryKind::PlanCreated {
                    goal: "g".into(),
                    step_count: 1,
                    version: 1,
                    replaced_previous: false,
                },
                "plan_created",
            ),
            (
                EntryKind::PlanUpdated {
                    step_id: "01".into(),
                    from: "planned".into(),
                    to: "approved".into(),
                    result: None,
                    refs: Vec::new(),
                    reason: None,
                },
                "plan_updated",
            ),
            (
                EntryKind::PlanFinished {
                    summary: "s".into(),
                },
                "plan_finished",
            ),
            (
                EntryKind::BacklogAdded {
                    id: "B1".into(),
                    item: "x".into(),
                    source: None,
                },
                "backlog_added",
            ),
            (
                EntryKind::BacklogDropped {
                    id: "B1".into(),
                    reason: "r".into(),
                },
                "backlog_dropped",
            ),
        ];
        for (kind, name) in cases {
            assert_eq!(kind.type_name(), name);
        }
    }

    #[test]
    fn renders_kernel_restarted_with_state_loss_notice() {
        let e = entry(EntryKind::KernelRestarted {
            reason: crate::fs::journal::KernelRestartReason::SessionResumed,
            old_pid: None,
            new_pid: 4321,
        });
        let xml = render_entry(&e);
        assert!(xml.contains("<kernel_restarted"), "{xml}");
        assert!(xml.contains("reason=\"session_resumed\""), "{xml}");
        assert!(xml.contains("new_pid=\"4321\""), "{xml}");
        assert!(!xml.contains("old_pid="), "{xml}");
        assert!(xml.contains("in-memory Python state was lost"), "{xml}");
    }

    #[test]
    fn escapes_special_chars_in_attrs() {
        let e = entry(EntryKind::FileAuthored {
            path: "src/<x>.py".into(),
            diff: "a < b".into(),
            rationale: None,
        });
        let xml = render_entry(&e);
        assert!(xml.contains("path=\"src/&lt;x&gt;.py\""));
        assert!(xml.contains("a &lt; b"));
    }

    #[test]
    fn agent_turn_renders_tool_errors_when_present() {
        let e = entry(EntryKind::AgentTurn {
            model: "m".into(),
            input_tokens: None,
            output_tokens: None,
            cache_creation_input_tokens: Some(800),
            cache_read_input_tokens: Some(11000),
            duration_ms: 1,
            stop_reason: None,
            tool_calls: Some(7),
            tool_errors: Some(3),
        });
        let xml = render_entry(&e);
        assert!(xml.contains("tool_calls=\"7\""), "{xml}");
        assert!(xml.contains("tool_errors=\"3\""), "{xml}");
        assert!(xml.contains("cache_creation_input_tokens=\"800\""), "{xml}");
        assert!(xml.contains("cache_read_input_tokens=\"11000\""), "{xml}");
    }

    #[test]
    fn agent_turn_omits_tool_errors_when_none() {
        let e = entry(EntryKind::AgentTurn {
            model: "m".into(),
            input_tokens: None,
            output_tokens: None,
            cache_creation_input_tokens: None,
            cache_read_input_tokens: None,
            duration_ms: 1,
            stop_reason: None,
            tool_calls: Some(7),
            tool_errors: None,
        });
        let xml = render_entry(&e);
        assert!(xml.contains("tool_calls=\"7\""), "{xml}");
        assert!(!xml.contains("tool_errors="), "{xml}");
        assert!(!xml.contains("cache_creation_input_tokens="), "{xml}");
        assert!(!xml.contains("cache_read_input_tokens="), "{xml}");
    }
}
