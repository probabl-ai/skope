//! Render V1 audit events and tool results as XML for LLM context.

use std::fmt::Write;

use crate::files::glob::GlobResult;
use crate::files::grep::GrepResult;
use crate::files::read::ReadResult;
use crate::fs::session_log::{AuditEvent, CellEnvelope, CellStatus, Display, ResultValue};

const CTX_STREAM_HEAD_LINES: usize = 20;
const CTX_STREAM_TAIL_LINES: usize = 20;

/// Render one V1 audit event as an XML block for provider context.
pub fn render_audit_event(id: &str, event: &AuditEvent) -> String {
    let mut out = String::new();
    match event {
        AuditEvent::UserIntent { text } => write_text_event(&mut out, "user_intent", id, text),
        AuditEvent::AgentText { text } => write_text_event(&mut out, "agent_text", id, text),
        AuditEvent::AgentReasoning { text } => {
            write_text_event(&mut out, "agent_reasoning", id, text)
        }
        AuditEvent::CellExec {
            cell_id,
            language,
            code,
            envelope,
        } => write_cell_exec(&mut out, cell_id, language, code, envelope),
        AuditEvent::ToolCall { tool, args, result } => {
            if !matches!(
                tool.as_str(),
                crate::agent::context::PROVIDER_BATCH_START
                    | crate::agent::context::PROVIDER_BATCH_RESULT
                    | crate::agent::context::PROVIDER_BATCH_COMPLETED
            ) {
                let _ = writeln!(
                    out,
                    "<tool_call id=\"{}\" tool=\"{}\">",
                    escape_attr(id),
                    escape_attr(tool)
                );
                let _ = writeln!(out, "  <args>{}</args>", escape_text(&args.to_string()));
                if let Some(result) = result {
                    let _ = writeln!(
                        out,
                        "  <result>{}</result>",
                        escape_text(&result.to_string())
                    );
                }
                out.push_str("</tool_call>\n");
            }
        }
        AuditEvent::FileRead {
            path,
            range_start,
            range_end,
            total_lines,
            returned_lines,
            truncated,
        } => {
            let mut tag = format!(
                "<file_read id=\"{}\" path=\"{}\" total_lines=\"{}\" returned_lines=\"{}\"",
                escape_attr(id),
                escape_attr(path),
                total_lines,
                returned_lines
            );
            if let (Some(start), Some(end)) = (range_start, range_end) {
                let _ = write!(tag, " range_start=\"{start}\" range_end=\"{end}\"");
            }
            if *truncated {
                tag.push_str(" truncated=\"true\"");
            }
            tag.push_str("/>\n");
            out.push_str(&tag);
        }
        AuditEvent::Glob {
            pattern,
            matches,
            truncated,
        } => {
            let mut tag = format!(
                "<glob id=\"{}\" pattern=\"{}\" matches=\"{}\"",
                escape_attr(id),
                escape_attr(pattern),
                matches
            );
            if *truncated {
                tag.push_str(" truncated=\"true\"");
            }
            tag.push_str("/>\n");
            out.push_str(&tag);
        }
        AuditEvent::Grep {
            pattern,
            path,
            matches,
            truncated,
        } => {
            let mut tag = format!(
                "<grep id=\"{}\" pattern=\"{}\" matches=\"{}\"",
                escape_attr(id),
                escape_attr(pattern),
                matches
            );
            if let Some(path) = path {
                let _ = write!(tag, " path=\"{}\"", escape_attr(path));
            }
            if *truncated {
                tag.push_str(" truncated=\"true\"");
            }
            tag.push_str("/>\n");
            out.push_str(&tag);
        }
        AuditEvent::SkillLoaded { name } => {
            let _ = writeln!(out, "<skill_loaded name=\"{}\"/>", escape_attr(name));
        }
        AuditEvent::AgentTurn { .. }
        | AuditEvent::RolloverPending { .. }
        | AuditEvent::RolloverCheckpoint { .. } => {}
        _ => {
            let data = serde_json::to_string(event).unwrap_or_default();
            let _ = writeln!(
                out,
                "<audit id=\"{}\" type=\"{}\">{}</audit>",
                escape_attr(id),
                event.type_name(),
                escape_text(&data)
            );
        }
    }
    out
}

fn write_text_event(out: &mut String, tag: &str, id: &str, text: &str) {
    let _ = writeln!(out, "<{tag} id=\"{}\">", escape_attr(id));
    out.push_str(&escape_text(text));
    out.push_str(&format!("\n</{tag}>\n"));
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
    let _ = writeln!(out, "  <code>{}</code>", escape_text(code));
    if !envelope.stdout.is_empty() {
        let _ = writeln!(
            out,
            "  <stdout>{}</stdout>",
            escape_text(&render_stream_for_context(&envelope.stdout))
        );
    }
    if !envelope.stderr.is_empty() {
        let _ = writeln!(
            out,
            "  <stderr>{}</stderr>",
            escape_text(&render_stream_for_context(&envelope.stderr))
        );
    }
    if let Some(result) = &envelope.result {
        write_result(out, result);
    }
    if let Some(introspection) = &envelope.introspection {
        write_introspection(out, introspection);
    }
    for display in &envelope.displays {
        write_display(out, display);
    }
    out.push_str("</cell>\n");
}

fn render_stream_for_context(value: &str) -> String {
    let lines: Vec<&str> = value.split_inclusive('\n').collect();
    if lines.len() <= CTX_STREAM_HEAD_LINES + CTX_STREAM_TAIL_LINES {
        return value.to_string();
    }
    let head: String = lines[..CTX_STREAM_HEAD_LINES].concat();
    let tail: String = lines[lines.len() - CTX_STREAM_TAIL_LINES..].concat();
    let elided = &lines[CTX_STREAM_HEAD_LINES..lines.len() - CTX_STREAM_TAIL_LINES];
    format!(
        "{head}[... {} lines / {} bytes elided ...]\n{tail}",
        elided.len(),
        elided.iter().map(|line| line.len()).sum::<usize>()
    )
}

fn write_display(out: &mut String, display: &Display) {
    let mut tag = format!("  <display mime=\"{}\"", escape_attr(&display.mime));
    if let Some(bytes) = display.bytes {
        let _ = write!(tag, " bytes=\"{bytes}\"");
    }
    if let Some(width) = display.width {
        let _ = write!(tag, " width=\"{width}\"");
    }
    if let Some(height) = display.height {
        let _ = write!(tag, " height=\"{height}\"");
    }
    if display.truncated {
        tag.push_str(" truncated=\"true\"");
    }
    tag.push_str("/>\n");
    out.push_str(&tag);
}

fn write_result(out: &mut String, result: &ResultValue) {
    let mut tag = format!("  <result type=\"{}\"", escape_attr(&result.ty));
    if let Some(title) = &result.title {
        let _ = write!(tag, " title=\"{}\"", escape_attr(title));
    }
    if let Some(handle) = &result.handle {
        let _ = write!(tag, " handle=\"{}\"", escape_attr(handle));
    }
    if result.preview_truncated {
        tag.push_str(" truncated=\"true\"");
    }
    let _ = writeln!(
        tag,
        ">{}</result>",
        result
            .preview
            .as_deref()
            .map(escape_text)
            .unwrap_or_default()
    );
    out.push_str(&tag);
}

fn write_introspection(out: &mut String, value: &serde_json::Value) {
    let kind = value
        .get("kind")
        .and_then(|kind| kind.as_str())
        .unwrap_or("unknown");
    let mut value = value.clone();
    if let Some(object) = value.as_object_mut() {
        object.remove("kind");
    }
    let _ = writeln!(
        out,
        "  <introspection kind=\"{}\">{}</introspection>",
        escape_attr(kind),
        escape_text(&serde_json::to_string(&value).unwrap_or_default())
    );
}

fn cell_status_label(status: CellStatus) -> &'static str {
    match status {
        CellStatus::Ok => "ok",
        CellStatus::Error => "error",
        CellStatus::Aborted => "aborted",
    }
}

/// Render a `read` tool result as XML for the LLM tool-result payload.
pub fn render_read(result: &ReadResult) -> String {
    let mut out = format!(
        "<read path=\"{}\" total_lines=\"{}\" returned_lines=\"{}\"",
        escape_attr(&result.path_relative),
        result.total_lines,
        result.returned_lines
    );
    if result.truncated {
        out.push_str(" truncated=\"true\"");
    }
    let _ = writeln!(out, ">\n{}</read>", escape_text(&result.content));
    out
}

/// Render a `glob` tool result as XML.
pub fn render_glob(result: &GlobResult) -> String {
    let mut out = format!(
        "<glob pattern=\"{}\" matches=\"{}\"",
        escape_attr(&result.pattern),
        result.matches.len()
    );
    if result.truncated {
        out.push_str(" truncated=\"true\"");
    }
    out.push_str(">\n");
    for path in &result.matches {
        let _ = writeln!(out, "  <path>{}</path>", escape_text(path));
    }
    out.push_str("</glob>\n");
    out
}

/// Render a `grep` tool result as XML.
pub fn render_grep(result: &GrepResult) -> String {
    let mut out = format!(
        "<grep pattern=\"{}\" matches=\"{}\"",
        escape_attr(&result.pattern),
        result.matches.len()
    );
    if result.truncated {
        out.push_str(" truncated=\"true\"");
    }
    out.push_str(">\n");
    for matched in &result.matches {
        let _ = writeln!(
            out,
            "  <match path=\"{}\" line=\"{}\">{}</match>",
            escape_attr(&matched.path),
            matched.line_number,
            escape_text(&matched.line)
        );
    }
    out.push_str("</grep>\n");
    out
}

fn escape_attr(value: &str) -> String {
    value
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}
fn escape_text(value: &str) -> String {
    value
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}
