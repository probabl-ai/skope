//! Pure rendering: `EntryKind` → styled lines for the transcript, plus
//! status-line and footer composition.
//!
//! No crossterm here. The `ui` module turns a `Line` into actual
//! terminal output (queueing `Print` + `SetForegroundColor` commands).
//! Keeping render pure makes it trivially unit-testable.

use std::collections::HashSet;

use crate::fs::journal::{CellEnvelope, CellStatus, Entry, EntryKind};

/// Styled text colors. Maps loosely onto crossterm's `Color` enum.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Style {
    Default,
    Dim,
    Red,
    Yellow,
    Green,
    Cyan,
    Magenta,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Span {
    pub style: Style,
    pub bold: bool,
    pub text: String,
}

impl Span {
    pub fn plain(text: impl Into<String>) -> Self {
        Self {
            style: Style::Default,
            bold: false,
            text: text.into(),
        }
    }

    pub fn styled(style: Style, text: impl Into<String>) -> Self {
        Self {
            style,
            bold: false,
            text: text.into(),
        }
    }

    pub fn styled_bold(style: Style, text: impl Into<String>) -> Self {
        Self {
            style,
            bold: true,
            text: text.into(),
        }
    }
}

/// One rendered line. The renderer doesn't wrap — the UI layer handles
/// soft-wrapping based on the current terminal width.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Line {
    pub spans: Vec<Span>,
}

impl Line {
    pub fn from_plain(text: impl Into<String>) -> Self {
        Self {
            spans: vec![Span::plain(text)],
        }
    }

    pub fn from_styled(style: Style, text: impl Into<String>) -> Self {
        Self {
            spans: vec![Span::styled(style, text)],
        }
    }

    pub fn from_styled_bold(style: Style, text: impl Into<String>) -> Self {
        Self {
            spans: vec![Span::styled_bold(style, text)],
        }
    }

    pub fn push(&mut self, span: Span) {
        self.spans.push(span);
    }

    pub fn push_plain(&mut self, text: impl Into<String>) {
        self.spans.push(Span::plain(text));
    }

    pub fn push_styled(&mut self, style: Style, text: impl Into<String>) {
        self.spans.push(Span::styled(style, text));
    }

    /// Total plain-text length in characters (for soft-wrap accounting).
    pub fn width(&self) -> usize {
        self.spans.iter().map(|s| s.text.chars().count()).sum()
    }

    /// Convenience for tests.
    #[cfg(test)]
    pub fn plain_text(&self) -> String {
        self.spans.iter().map(|s| s.text.as_str()).collect()
    }
}

/// Short id form: first 4 + last 4 characters of a ULID-like id, joined
/// with `…`. Keeps lines readable without losing distinguishability.
pub fn short_id(id: &str) -> String {
    let len = id.chars().count();
    if len <= 10 {
        id.to_string()
    } else {
        let head: String = id.chars().take(4).collect();
        let tail: String = id
            .chars()
            .rev()
            .take(4)
            .collect::<String>()
            .chars()
            .rev()
            .collect();
        format!("{head}…{tail}")
    }
}

/// Render plan markdown into styled lines for the centered plan window.
/// Light styling only: `#` headings bold-magenta, `**Field:**` labels
/// bold, everything else plain. No wrapping (the UI wraps to the inner
/// window width).
pub fn plan_overlay_lines(markdown: &str) -> Vec<Line> {
    let mut out = Vec::new();
    for raw in markdown.lines() {
        let line = raw.trim_end();
        if line.is_empty() {
            out.push(Line::default());
            continue;
        }
        if let Some(rest) = line.strip_prefix("### ") {
            out.push(Line::from_styled_bold(Style::Cyan, rest.to_string()));
        } else if let Some(rest) = line.strip_prefix("## ") {
            out.push(Line::from_styled_bold(Style::Magenta, rest.to_string()));
        } else if let Some(rest) = line.strip_prefix("# ") {
            out.push(Line::from_styled_bold(Style::Magenta, rest.to_string()));
        } else if let Some((label, value)) = bold_field(line) {
            let mut l = Line::default();
            l.push(Span::styled_bold(Style::Default, label));
            if !value.is_empty() {
                l.push(Span::plain(value));
            }
            out.push(l);
        } else {
            out.push(Line::from_plain(line.to_string()));
        }
    }
    out
}

/// Split a `**Label:** value` line into a bold `**Label:**` and the rest.
fn bold_field(line: &str) -> Option<(String, String)> {
    let rest = line.strip_prefix("**")?;
    let close = rest.find("**")?;
    let label = format!("{} ", &rest[..close]); // include trailing space
    let value = rest[close + 2..].to_string();
    Some((label, value))
}

/// Render one journal entry into one or more lines.
pub fn format_entry(entry: &Entry, expanded: &HashSet<String>) -> Vec<Line> {
    use EntryKind as K;
    let id = short_id(&entry.id);
    match &entry.kind {
        K::UserIntent { text } => vec![prefixed("> user", Style::Magenta, text)],
        K::AgentText { text } => vec![prefixed("agent", Style::Cyan, text)],
        K::AgentReasoning { text } => {
            if expanded.contains(&entry.id) {
                let mut out = vec![Line::from_styled(
                    Style::Dim,
                    format!("agent (reasoning, {id})"),
                )];
                for ln in text.lines() {
                    out.push(Line::from_plain(format!("  {ln}")));
                }
                out
            } else {
                let n = text.lines().count();
                vec![Line::from_styled(
                    Style::Dim,
                    format!("agent (reasoning, {n} lines, /show {id})"),
                )]
            }
        }
        K::AgentTurn {
            model,
            input_tokens,
            output_tokens,
            duration_ms,
            stop_reason,
            tool_calls,
            tool_errors,
        } => {
            let mut parts = vec![format!("agent_turn · {model}")];
            if let (Some(i), Some(o)) = (input_tokens, output_tokens) {
                parts.push(format!("in/out {i}/{o}"));
            }
            parts.push(format!("{duration_ms}ms"));
            if let Some(s) = stop_reason {
                parts.push(format!("stop={s}"));
            }
            if let Some(t) = tool_calls {
                parts.push(format!("tools={t}"));
            }
            if let Some(e) = tool_errors {
                if *e > 0 {
                    parts.push(format!("errors={e}"));
                }
            }
            vec![Line::from_styled(Style::Dim, parts.join(" · "))]
        }
        K::CellStarted {
            cell_id,
            language,
            code,
        } => {
            let mut out = vec![Line::from_styled(
                Style::Dim,
                format!("[cell {} {language} · running]", short_id(cell_id)),
            )];
            for ln in code.lines() {
                out.push(Line::from_plain(format!("  {ln}")));
            }
            out
        }
        K::CellExec {
            cell_id,
            language,
            code,
            envelope,
        } => format_cell_exec(cell_id, language, code, envelope),
        K::CellAborted { cell_id, reason } => vec![Line::from_styled(
            Style::Red,
            format!("cell {} aborted · {reason}", short_id(cell_id)),
        )],
        K::ScriptStarted {
            script_id,
            path,
            args,
        } => {
            let argstr = if args.is_empty() {
                String::new()
            } else {
                format!(" {}", args.join(" "))
            };
            vec![Line::from_styled(
                Style::Dim,
                format!("[script {} {path}{argstr}]", short_id(script_id)),
            )]
        }
        K::ScriptExec {
            script_id, path, ..
        } => vec![Line::from_styled(
            Style::Dim,
            format!("script {} {path} · done", short_id(script_id)),
        )],
        K::ScriptAborted { script_id, reason } => vec![Line::from_styled(
            Style::Red,
            format!("script {} aborted · {reason}", short_id(script_id)),
        )],
        K::FileRead {
            path,
            returned_lines,
            total_lines,
            truncated,
            ..
        } => {
            let trunc = if *truncated { " (truncated)" } else { "" };
            vec![Line::from_styled(
                Style::Dim,
                format!("read {path} · {returned_lines}/{total_lines} lines{trunc}"),
            )]
        }
        K::FileCreated {
            path,
            bytes_written,
            lines_added,
            ..
        } => vec![Line::from_styled(
            Style::Green,
            format!("created {path} · +{lines_added} lines, {bytes_written}B"),
        )],
        K::FileEdited {
            path,
            lines_added,
            lines_removed,
            ..
        } => vec![Line::from_styled(
            Style::Default,
            format!("edited {path} · +{lines_added} -{lines_removed}"),
        )],
        K::FileDeleted {
            path,
            lines_removed,
            ..
        } => vec![Line::from_styled(
            Style::Red,
            format!("deleted {path} · -{lines_removed}"),
        )],
        K::FileMoved { from, to, .. } => vec![Line::from_styled(
            Style::Default,
            format!("moved {from} → {to}"),
        )],
        K::Glob {
            pattern,
            matches,
            truncated,
        } => vec![Line::from_styled(
            Style::Dim,
            format!(
                "glob {pattern} · {matches} matches{}",
                if *truncated { " (truncated)" } else { "" }
            ),
        )],
        K::Grep {
            pattern,
            path,
            matches,
            truncated,
        } => {
            let in_path = path
                .as_ref()
                .map(|p| format!(" in {p}"))
                .unwrap_or_default();
            vec![Line::from_styled(
                Style::Dim,
                format!(
                    "grep /{pattern}/{in_path} · {matches} hits{}",
                    if *truncated { " (truncated)" } else { "" }
                ),
            )]
        }
        K::PermissionRequest {
            request_id,
            tool,
            scope,
            rationale,
        } => {
            // Plan approvals are decided in the centered window, not inline.
            // Leave a single breadcrumb in the transcript for history.
            if tool == "plan.create" || tool == "plan.finish" {
                let verb = if tool == "plan.finish" {
                    "finish"
                } else {
                    "create"
                };
                return vec![Line::from_styled(
                    Style::Yellow,
                    format!("[plan {verb}] approval requested — see plan window"),
                )];
            }
            let mut out = vec![Line {
                spans: vec![
                    Span::styled(Style::Yellow, "[perm "),
                    Span::styled(Style::Yellow, short_id(request_id)),
                    Span::styled(Style::Yellow, "] "),
                    Span::plain(format!("{tool} · {scope}")),
                ],
            }];
            if let Some(r) = rationale {
                out.push(Line::from_styled(Style::Dim, format!("  {r}")));
            }
            out.push(Line::from_styled(
                Style::Dim,
                "  [a]llow once  [s]ession  [w]always  [d]eny".to_string(),
            ));
            out
        }
        K::PermissionDecision {
            request_id,
            decision,
            actor,
            tool,
            scope,
        } => {
            let style = match decision {
                crate::fs::journal::PermissionDecisionKind::Deny => Style::Red,
                _ => Style::Green,
            };
            vec![Line::from_styled(
                style,
                format!(
                    "perm {} · {tool} · {scope} → {} ({actor})",
                    short_id(request_id),
                    crate::tui::state::App::decision_label(*decision),
                ),
            )]
        }
        K::AutonomyChanged { from, to } => vec![Line::from_styled(
            Style::Dim,
            format!("autonomy {from} → {to}"),
        )],
        K::PlanCreated {
            goal,
            step_count,
            version,
            ..
        } => vec![Line::from_styled(
            Style::Default,
            format!("plan v{version} · {step_count} steps · {goal}"),
        )],
        K::PlanUpdated {
            step_id, from, to, ..
        } => vec![Line::from_styled(
            Style::Default,
            format!("plan step {step_id}: {from} → {to}"),
        )],
        K::PlanFinished { summary } => vec![Line::from_styled(
            Style::Green,
            format!("plan finished · {summary}"),
        )],
        K::BacklogAdded { id, item, .. } => vec![Line::from_styled(
            Style::Default,
            format!("backlog +{id} · {item}"),
        )],
        K::BacklogDropped { id, reason } => vec![Line::from_styled(
            Style::Dim,
            format!("backlog -{id} · {reason}"),
        )],
        K::BacklogRead { open, dropped } => vec![Line::from_styled(
            Style::Dim,
            format!("backlog read · {open} open / {dropped} dropped"),
        )],
        K::GitCommit {
            short_sha, message, ..
        } => vec![Line::from_styled(
            Style::Dim,
            format!("git {short_sha} · {message}"),
        )],
        K::GitCommitFailed { reason, .. } => vec![Line::from_styled(
            Style::Yellow,
            format!("git commit failed · {reason}"),
        )],
        K::SkillLoaded { name } => vec![Line::from_styled(
            Style::Dim,
            format!("skill loaded · {name}"),
        )],
        K::TurnBudgetReset {
            iterations_used,
            resets_remaining,
        } => vec![Line::from_styled(
            Style::Yellow,
            format!("turn budget reset · used={iterations_used} resets_left={resets_remaining}"),
        )],
        K::TurnBudgetExhausted {
            total_iterations,
            resets_used,
        } => vec![Line::from_styled(
            Style::Yellow,
            format!("turn budget exhausted · total={total_iterations} resets={resets_used}"),
        )],
        K::DoomLoop { tool, repeats } => vec![Line::from_styled(
            Style::Yellow,
            format!("doom loop · {tool} ×{repeats}"),
        )],
        K::Error { message, source } => {
            let src = source
                .as_ref()
                .map(|s| format!(" ({s})"))
                .unwrap_or_default();
            vec![Line::from_styled(
                Style::Red,
                format!("error{src}: {message}"),
            )]
        }
        // Unknown / less-interesting variants: short one-liner with the
        // type name. Matches web's `renderGeneric` collapsing behavior.
        other => vec![Line::from_styled(
            Style::Dim,
            format!("[{}] {}", other.type_name(), id),
        )],
    }
}

fn prefixed(prefix: &str, prefix_style: Style, text: &str) -> Line {
    let mut line = Line::default();
    line.push_styled(prefix_style, format!("{prefix}: "));
    line.push_plain(text.to_string());
    line
}

fn format_cell_exec(
    cell_id: &str,
    language: &str,
    code: &str,
    envelope: &CellEnvelope,
) -> Vec<Line> {
    let (status_label, status_style) = match envelope.status {
        CellStatus::Ok => ("ok", Style::Green),
        CellStatus::Error => ("error", Style::Red),
        CellStatus::Aborted => ("aborted", Style::Yellow),
    };
    let duration = envelope
        .duration_ms
        .map(|m| format!(" · {m}ms"))
        .unwrap_or_default();

    let mut out = vec![Line {
        spans: vec![
            Span::styled(Style::Dim, "[cell "),
            Span::styled(Style::Dim, short_id(cell_id)),
            Span::styled(Style::Dim, format!(" {language} · ")),
            Span::styled(status_style, status_label.to_string()),
            Span::styled(Style::Dim, duration),
            Span::styled(Style::Dim, "]"),
        ],
    }];
    for ln in code.lines() {
        out.push(Line::from_plain(format!("  {ln}")));
    }
    if !envelope.stdout.is_empty() {
        out.push(Line::from_styled(Style::Dim, "  stdout:".to_string()));
        for ln in envelope.stdout.lines().take(20) {
            out.push(Line::from_plain(format!("    {ln}")));
        }
        if envelope.stdout.lines().count() > 20 {
            out.push(Line::from_styled(Style::Dim, "    …".to_string()));
        }
    }
    if !envelope.stderr.is_empty() {
        out.push(Line::from_styled(Style::Yellow, "  stderr:".to_string()));
        for ln in envelope.stderr.lines().take(20) {
            out.push(Line::from_plain(format!("    {ln}")));
        }
        if envelope.stderr.lines().count() > 20 {
            out.push(Line::from_styled(Style::Dim, "    …".to_string()));
        }
    }
    if let Some(result) = &envelope.result {
        let preview = result.preview.clone().unwrap_or_default();
        let title = result.title.as_deref().unwrap_or(&result.ty);
        let snippet = first_line_truncated(&preview, 200);
        out.push(Line::from_styled(
            Style::Default,
            format!("  result: {title} · {snippet}"),
        ));
    }
    for (i, display) in envelope.displays.iter().enumerate() {
        let dims = match (display.width, display.height) {
            (Some(w), Some(h)) => format!(" {w}x{h}"),
            _ => String::new(),
        };
        out.push(Line::from_styled(
            Style::Dim,
            format!(
                "  display #{i} · {}{dims} (image rendering planned)",
                display.mime
            ),
        ));
    }
    out
}

fn first_line_truncated(s: &str, max: usize) -> String {
    let first = s.lines().next().unwrap_or("");
    if first.chars().count() <= max {
        first.to_string()
    } else {
        let mut out: String = first.chars().take(max.saturating_sub(1)).collect();
        out.push('…');
        out
    }
}

/// Build the one-line status banner shown at the top of the screen.
pub fn status_line(snapshot: &crate::tui::state::Snapshot, replaying: bool) -> Line {
    let mut line = Line::default();
    line.push(Span::styled_bold(Style::Cyan, "skope"));
    line.push_styled(Style::Dim, " · ".to_string());
    if !snapshot.session_id.is_empty() {
        line.push_styled(
            Style::Dim,
            format!("session {} · ", short_id(&snapshot.session_id)),
        );
    }
    if snapshot.pid != 0 {
        line.push_styled(Style::Dim, format!("pid {} · ", snapshot.pid));
    }

    // Autonomy: L2 cyan (calm/gated), L3 yellow (auto-allow, heads up).
    let autonomy = if snapshot.autonomy.is_empty() {
        "L2"
    } else {
        snapshot.autonomy.as_str()
    };
    let autonomy_style = if autonomy == "L3" {
        Style::Yellow
    } else {
        Style::Cyan
    };
    line.push(Span::styled_bold(autonomy_style, autonomy.to_string()));
    line.push_styled(Style::Dim, " · ".to_string());

    // agent: running (green bold) / idle (dim)
    line.push_styled(Style::Dim, "agent: ".to_string());
    push_run_state(&mut line, snapshot.agent_running);
    line.push_styled(Style::Dim, " · ".to_string());

    // cell: running (green bold) / idle (dim)
    line.push_styled(Style::Dim, "cell: ".to_string());
    push_run_state(&mut line, snapshot.cell_running);

    if replaying {
        line.push(Span::styled_bold(Style::Yellow, "  · replaying…"));
    }
    line.push_styled(Style::Dim, "   [F2 auto | Tab mode | F10 quit]".to_string());
    line
}

/// Push a `running` (green bold) or `idle` (dim) state token onto a line.
fn push_run_state(line: &mut Line, running: bool) {
    if running {
        line.push(Span::styled_bold(Style::Green, "running"));
    } else {
        line.push_styled(Style::Dim, "idle".to_string());
    }
}

/// Build the streaming-agent placeholder line shown while tokens are
/// arriving but the final `agent_text` hasn't yet.
pub fn streaming_line(text: &str) -> Line {
    let mut line = Line::default();
    line.push_styled(Style::Cyan, "agent: ".to_string());
    line.push_plain(text.to_string());
    line.push_styled(Style::Dim, "▎".to_string());
    line
}

/// Live cell-streaming card (replaces the static `cell_started` rendering
/// once stdout/stderr has arrived).
pub fn streaming_cell_lines(cell_id: &str, code: &str, stdout: &str, stderr: &str) -> Vec<Line> {
    let mut out = vec![Line {
        spans: vec![
            Span::styled(Style::Dim, "[cell "),
            Span::styled(Style::Dim, short_id(cell_id)),
            Span::styled(Style::Dim, " python · "),
            Span::styled_bold(Style::Yellow, "running"),
            Span::styled(Style::Dim, "]"),
        ],
    }];
    for ln in code.lines() {
        out.push(Line::from_plain(format!("  {ln}")));
    }
    if !stdout.is_empty() {
        out.push(Line::from_styled(Style::Dim, "  stdout:".to_string()));
        for ln in stdout
            .lines()
            .rev()
            .take(10)
            .collect::<Vec<_>>()
            .into_iter()
            .rev()
        {
            out.push(Line::from_plain(format!("    {ln}")));
        }
    }
    if !stderr.is_empty() {
        out.push(Line::from_styled(Style::Yellow, "  stderr:".to_string()));
        for ln in stderr
            .lines()
            .rev()
            .take(10)
            .collect::<Vec<_>>()
            .into_iter()
            .rev()
        {
            out.push(Line::from_plain(format!("    {ln}")));
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fs::journal::{Entry, EntryKind};

    fn entry(kind: EntryKind) -> Entry {
        Entry::new(kind).unwrap()
    }

    #[test]
    fn user_intent_renders() {
        let lines = format_entry(
            &entry(EntryKind::UserIntent {
                text: "hi there".into(),
            }),
            &HashSet::new(),
        );
        assert_eq!(lines.len(), 1);
        assert_eq!(lines[0].plain_text(), "> user: hi there");
    }

    #[test]
    fn agent_text_renders_with_prefix() {
        let lines = format_entry(
            &entry(EntryKind::AgentText { text: "ok".into() }),
            &HashSet::new(),
        );
        assert_eq!(lines[0].plain_text(), "agent: ok");
    }

    #[test]
    fn agent_reasoning_collapsed_by_default() {
        let e = entry(EntryKind::AgentReasoning {
            text: "line1\nline2\nline3".into(),
        });
        let id = e.id.clone();
        let lines = format_entry(&e, &HashSet::new());
        assert_eq!(lines.len(), 1);
        assert!(lines[0].plain_text().contains("3 lines"));
        // Expand via the explicit set:
        let mut expanded = HashSet::new();
        expanded.insert(id);
        let lines = format_entry(&e, &expanded);
        assert!(lines.len() > 1);
    }

    #[test]
    fn permission_request_renders_hotkey_legend() {
        let lines = format_entry(
            &entry(EntryKind::PermissionRequest {
                request_id: "01ABCDEFGHIJKLMNOPQR".into(),
                tool: "files.write".into(),
                scope: "workspace".into(),
                rationale: Some("write report.md".into()),
            }),
            &HashSet::new(),
        );
        assert!(lines
            .iter()
            .any(|l| l.plain_text().contains("[a]llow once")));
        assert!(lines.iter().any(|l| l.plain_text().contains("files.write")));
        assert!(lines
            .iter()
            .any(|l| l.plain_text().contains("write report.md")));
    }

    #[test]
    fn cell_exec_includes_status_duration_code() {
        let e = entry(EntryKind::CellExec {
            cell_id: "01ABCDEFGHIJKLMNOPQR".into(),
            language: "python".into(),
            code: "print(1+1)".into(),
            envelope: Box::new(CellEnvelope {
                status: CellStatus::Ok,
                stdout: "2\n".into(),
                stderr: String::new(),
                duration_ms: Some(42),
                result: None,
                introspection: None,
                displays: Vec::new(),
            }),
        });
        let lines = format_entry(&e, &HashSet::new());
        let joined: String = lines
            .iter()
            .map(|l| l.plain_text())
            .collect::<Vec<_>>()
            .join("\n");
        assert!(joined.contains("cell"));
        assert!(joined.contains("ok"));
        assert!(joined.contains("42ms"));
        assert!(joined.contains("print(1+1)"));
        assert!(joined.contains("2"));
    }

    #[test]
    fn short_id_keeps_short_ids_intact() {
        assert_eq!(short_id("abc"), "abc");
        assert_eq!(short_id("0123456789AB"), "0123…89AB");
    }

    use crate::tui::state::Snapshot;

    /// Find the span whose text equals `needle` (exact match).
    fn span_with<'a>(line: &'a Line, needle: &str) -> Option<&'a Span> {
        line.spans.iter().find(|s| s.text == needle)
    }

    #[test]
    fn status_running_states_are_green_bold() {
        let snap = Snapshot {
            agent_running: true,
            cell_running: true,
            autonomy: "L2".into(),
            ..Default::default()
        };
        let line = status_line(&snap, false);
        // Two "running" spans (agent + cell), both green + bold.
        let running: Vec<&Span> = line.spans.iter().filter(|s| s.text == "running").collect();
        assert_eq!(running.len(), 2);
        for s in running {
            assert_eq!(s.style, Style::Green);
            assert!(s.bold, "running should be bold");
        }
    }

    #[test]
    fn status_idle_states_are_dim() {
        let snap = Snapshot {
            agent_running: false,
            cell_running: false,
            autonomy: "L2".into(),
            ..Default::default()
        };
        let line = status_line(&snap, false);
        let idle: Vec<&Span> = line.spans.iter().filter(|s| s.text == "idle").collect();
        assert_eq!(idle.len(), 2);
        for s in idle {
            assert_eq!(s.style, Style::Dim);
            assert!(!s.bold);
        }
    }

    #[test]
    fn status_autonomy_l3_is_yellow_l2_is_cyan() {
        let l3 = status_line(
            &Snapshot {
                autonomy: "L3".into(),
                ..Default::default()
            },
            false,
        );
        assert_eq!(span_with(&l3, "L3").unwrap().style, Style::Yellow);

        let l2 = status_line(
            &Snapshot {
                autonomy: "L2".into(),
                ..Default::default()
            },
            false,
        );
        assert_eq!(span_with(&l2, "L2").unwrap().style, Style::Cyan);
    }

    #[test]
    fn streaming_cell_running_badge_is_bold() {
        let lines = streaming_cell_lines("01ABCDEFGHIJ", "x=1", "", "");
        let badge = lines[0]
            .spans
            .iter()
            .find(|s| s.text == "running")
            .expect("running badge present");
        assert!(badge.bold);
        assert_eq!(badge.style, Style::Yellow);
    }
}
