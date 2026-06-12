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

/// Human-readable session label: the slug tail of a `YYYY-MM-DD-HHMMSS-slug`
/// id (e.g. `calm-river`). Falls back to `short_id` for ids that don't have
/// the canonical 4-dash shape. `short_id` mangles session ids into
/// `2026…iver`, so the status line and pickers use this instead.
pub fn session_label(id: &str) -> String {
    let dashes = id.bytes().filter(|b| *b == b'-').count();
    if dashes >= 4 {
        // slug = everything after the 4th dash (date has 3, time joins with 1).
        let mut seen = 0;
        for (i, b) in id.bytes().enumerate() {
            if b == b'-' {
                seen += 1;
                if seen == 4 {
                    return id[i + 1..].to_string();
                }
            }
        }
    }
    short_id(id)
}

/// Coarse "time ago" for session lists: `now`, `12m`, `18h`, `3d`. Takes an
/// RFC3339 timestamp and the current time; returns `"—"` on a parse failure.
pub fn relative_time(rfc3339: &str, now: time::OffsetDateTime) -> String {
    let Ok(then) =
        time::OffsetDateTime::parse(rfc3339, &time::format_description::well_known::Rfc3339)
    else {
        return "—".to_string();
    };
    let secs = (now - then).whole_seconds().max(0);
    if secs < 60 {
        "now".to_string()
    } else if secs < 3600 {
        format!("{}m", secs / 60)
    } else if secs < 86_400 {
        format!("{}h", secs / 3600)
    } else {
        format!("{}d", secs / 86_400)
    }
}

/// Build the body lines for the session-picker overlay. One line per
/// session: `▸`/` ` selection marker, slug (bold cyan when selected), a
/// `●` active marker, then dim relative-time · entry-count · title. The UI
/// layer handles the window chrome, scrolling, and width clamping.
pub fn session_picker_lines(
    picker: &crate::tui::state::SessionPicker,
    current_id: &str,
    now: time::OffsetDateTime,
) -> Vec<Line> {
    if picker.loading {
        return vec![Line::from_styled(Style::Dim, "loading…".to_string())];
    }
    if picker.sessions.is_empty() {
        return vec![Line::from_styled(
            Style::Dim,
            "no sessions yet — press n to start one".to_string(),
        )];
    }
    let mut out = Vec::with_capacity(picker.sessions.len());
    for (i, m) in picker.sessions.iter().enumerate() {
        let selected = i == picker.selected;
        let active = m.id == current_id;
        let mut line = Line::default();
        line.push(Span::styled(
            if selected { Style::Cyan } else { Style::Dim },
            if selected { "▸ " } else { "  " },
        ));
        let slug = session_label(&m.id);
        if selected {
            line.push(Span::styled_bold(Style::Cyan, slug));
        } else {
            line.push(Span::plain(slug));
        }
        if active {
            line.push(Span::styled_bold(Style::Green, " ●"));
        }
        let when = m
            .last_active
            .as_deref()
            .map(|t| relative_time(t, now))
            .unwrap_or_else(|| "—".to_string());
        line.push(Span::styled(
            Style::Dim,
            format!("   {when} · {} entries", m.entries),
        ));
        match &m.title {
            Some(t) if !t.is_empty() => {
                line.push(Span::styled(Style::Dim, format!("   {t}")));
            }
            _ => {
                line.push(Span::styled(Style::Dim, "   (no prompt yet)".to_string()));
            }
        }
        out.push(line);
    }
    out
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

/// Light markdown rendering for agent messages: split on newlines, apply
/// per-line styling (headings, bullets, indented code) and inline spans
/// (`**bold**`, `` `code` ``). One source line → one `Line`. Empty lines
/// pass through as `Line::default()` so the gutter step renders paragraph
/// breaks as connected blank rows. Single-pass — cheap enough to call on
/// every streaming token.
pub fn agent_text_lines(text: &str) -> Vec<Line> {
    let mut out: Vec<Line> = Vec::new();
    for raw in text.lines() {
        out.push(agent_text_line(raw));
    }
    if out.is_empty() {
        out.push(Line::default());
    }
    out
}

fn agent_text_line(raw: &str) -> Line {
    let line = raw.trim_end_matches(['\r']);
    if line.trim().is_empty() {
        return Line::default();
    }
    // Indented code block (4 spaces or a tab at the very start).
    if line.starts_with("    ") || line.starts_with('\t') {
        return Line::from_styled(Style::Dim, line.to_string());
    }
    // Headings — drop the `#` markers, keep the rest styled.
    if let Some(rest) = line.strip_prefix("### ") {
        return Line::from_styled_bold(Style::Cyan, rest.to_string());
    }
    if let Some(rest) = line.strip_prefix("## ") {
        return Line::from_styled_bold(Style::Magenta, rest.to_string());
    }
    if let Some(rest) = line.strip_prefix("# ") {
        return Line::from_styled_bold(Style::Magenta, rest.to_string());
    }
    // Unordered list: `- ` / `* ` → `• `.
    let bullet = line.strip_prefix("- ").or_else(|| line.strip_prefix("* "));
    if let Some(rest) = bullet {
        let mut l = Line::default();
        l.push(Span::plain("• ".to_string()));
        for span in parse_inline_spans(rest) {
            l.push(span);
        }
        return l;
    }
    Line {
        spans: parse_inline_spans(line),
    }
}

/// Parse inline `**bold**` and `` `code` `` spans. Unclosed delimiters are
/// treated as plain text. No escapes, no nesting — kept intentionally small.
fn parse_inline_spans(s: &str) -> Vec<Span> {
    let mut out: Vec<Span> = Vec::new();
    let mut buf = String::new();
    let bytes = s.as_bytes();
    let mut i = 0;
    while i < s.len() {
        if bytes[i] == b'*' && i + 1 < s.len() && bytes[i + 1] == b'*' {
            if let Some(rel) = s[i + 2..].find("**") {
                if !buf.is_empty() {
                    out.push(Span::plain(std::mem::take(&mut buf)));
                }
                let inner = &s[i + 2..i + 2 + rel];
                out.push(Span::styled_bold(Style::Default, inner.to_string()));
                i += 2 + rel + 2;
                continue;
            }
        }
        if bytes[i] == b'`' {
            if let Some(rel) = s[i + 1..].find('`') {
                if !buf.is_empty() {
                    out.push(Span::plain(std::mem::take(&mut buf)));
                }
                let inner = &s[i + 1..i + 1 + rel];
                out.push(Span::styled(Style::Yellow, inner.to_string()));
                i += 1 + rel + 1;
                continue;
            }
        }
        // Append next char (UTF-8 aware).
        let ch = s[i..].chars().next().expect("byte index inside str");
        buf.push(ch);
        i += ch.len_utf8();
    }
    if !buf.is_empty() {
        out.push(Span::plain(buf));
    }
    if out.is_empty() {
        out.push(Span::plain(String::new()));
    }
    out
}

/// Threshold past which long content (commit messages, plan summaries,
/// permission scopes, etc.) gets extracted onto its own body line. Below
/// the threshold it stays inline next to the tag.
const INLINE_BODY_BUDGET: usize = 60;

/// Render a tool-call entry as `[tag] inline-summary` followed by an
/// optional body. The body becomes one `Line` per source line so the
/// existing `gutter()` in `ui.rs` adds `│ ` to continuation rows.
fn tagged(label: &str, style: Style, summary: impl Into<String>, body: Option<&str>) -> Vec<Line> {
    let mut head = Line::default();
    head.push(Span::styled_bold(style, format!("[{label}]")));
    let summary = summary.into();
    if !summary.is_empty() {
        head.push(Span::plain(format!(" {summary}")));
    }
    let mut out = vec![head];
    if let Some(text) = body.filter(|s| !s.trim().is_empty()) {
        for raw in text.lines() {
            if raw.trim().is_empty() {
                out.push(Line::default());
            } else {
                out.push(Line::from_plain(raw.to_string()));
            }
        }
    }
    out
}

/// `true` when `s` is long enough or multi-line enough to warrant moving
/// it onto its own body line instead of inlining next to the tag.
fn needs_body(s: &str) -> bool {
    s.contains('\n') || s.chars().count() > INLINE_BODY_BUDGET
}

/// Render one journal entry into one or more lines.
pub fn format_entry(entry: &Entry, expanded: &HashSet<String>) -> Vec<Line> {
    use EntryKind as K;
    let id = short_id(&entry.id);
    match &entry.kind {
        K::UserIntent { text } => vec![prefixed("> user", Style::Magenta, text)],
        K::AgentText { text } => agent_text_block(text),
        K::AgentReasoning { text } => {
            if expanded.contains(&entry.id) {
                let mut out = tagged("reasoning", Style::Dim, id.to_string(), None);
                for ln in text.lines() {
                    out.push(Line::from_styled(Style::Dim, ln.to_string()));
                }
                out
            } else {
                let n = text.lines().count();
                tagged(
                    "reasoning",
                    Style::Dim,
                    format!("{n} lines · /show {id}"),
                    None,
                )
            }
        }
        K::AgentTurn {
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
            let mut parts = vec![format!("agent_turn · {model}")];
            if let (Some(i), Some(o)) = (input_tokens, output_tokens) {
                parts.push(format!("in/out {i}/{o}"));
            }
            match (cache_read_input_tokens, cache_creation_input_tokens) {
                (Some(r), Some(w)) => parts.push(format!("cache {r}r/{w}w")),
                (Some(r), None) => parts.push(format!("cache {r}r")),
                (None, Some(w)) => parts.push(format!("cache {w}w")),
                (None, None) => {}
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
            let mut out = vec![Line::from_styled_bold(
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
        K::CellAborted { cell_id, reason } => tagged(
            &format!("cell {} aborted", short_id(cell_id)),
            Style::Red,
            String::new(),
            Some(reason),
        ),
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
            tagged(
                &format!("script {}", short_id(script_id)),
                Style::Dim,
                format!("{path}{argstr}"),
                None,
            )
        }
        K::ScriptExec {
            script_id, path, ..
        } => tagged(
            &format!("script {}", short_id(script_id)),
            Style::Dim,
            format!("{path} · done"),
            None,
        ),
        K::ScriptAborted { script_id, reason } => tagged(
            &format!("script {} aborted", short_id(script_id)),
            Style::Red,
            String::new(),
            Some(reason),
        ),
        K::FileRead {
            path,
            returned_lines,
            total_lines,
            truncated,
            ..
        } => {
            let trunc = if *truncated { " (truncated)" } else { "" };
            tagged(
                "read",
                Style::Dim,
                format!("{path} · {returned_lines}/{total_lines} lines{trunc}"),
                None,
            )
        }
        K::FileCreated {
            path,
            bytes_written,
            lines_added,
            ..
        } => tagged(
            "create",
            Style::Green,
            format!("{path} · +{lines_added} lines, {bytes_written}B"),
            None,
        ),
        K::FileEdited {
            path,
            lines_added,
            lines_removed,
            ..
        } => tagged(
            "edit",
            Style::Cyan,
            format!("{path} · +{lines_added} -{lines_removed}"),
            None,
        ),
        K::FileDeleted {
            path,
            lines_removed,
            ..
        } => tagged(
            "delete",
            Style::Red,
            format!("{path} · -{lines_removed}"),
            None,
        ),
        K::FileMoved { from, to, .. } => {
            tagged("move", Style::Cyan, format!("{from} → {to}"), None)
        }
        K::Glob {
            pattern,
            matches,
            truncated,
        } => tagged(
            "glob",
            Style::Dim,
            format!(
                "{pattern} · {matches} matches{}",
                if *truncated { " (truncated)" } else { "" }
            ),
            None,
        ),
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
            tagged(
                "grep",
                Style::Dim,
                format!(
                    "/{pattern}/{in_path} · {matches} hits{}",
                    if *truncated { " (truncated)" } else { "" }
                ),
                None,
            )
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
                return tagged(
                    &format!("plan {verb}"),
                    Style::Yellow,
                    "approval requested — see plan window",
                    None,
                );
            }
            let mut out = tagged(
                &format!("perm {}", short_id(request_id)),
                Style::Yellow,
                format!("{tool} · {scope}"),
                rationale.as_deref(),
            );
            out.push(Line::from_styled(
                Style::Dim,
                "[a]llow once  [s]ession  [w]always  [d]eny".to_string(),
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
            let label = crate::tui::state::App::decision_label(*decision);
            if needs_body(scope) {
                tagged(
                    &format!("perm {}", short_id(request_id)),
                    style,
                    format!("{tool} → {label} ({actor})"),
                    Some(scope),
                )
            } else {
                tagged(
                    &format!("perm {}", short_id(request_id)),
                    style,
                    format!("{tool} · {scope} → {label} ({actor})"),
                    None,
                )
            }
        }
        K::AutonomyChanged { from, to } => {
            tagged("autonomy", Style::Cyan, format!("{from} → {to}"), None)
        }
        K::PlanCreated {
            goal,
            step_count,
            version,
            ..
        } => {
            let summary = format!("{step_count} steps");
            let body = if goal.is_empty() {
                None
            } else {
                Some(goal.as_str())
            };
            tagged(&format!("plan v{version}"), Style::Green, summary, body)
        }
        K::PlanUpdated {
            step_id, from, to, ..
        } => tagged(
            "plan",
            Style::Cyan,
            format!("step {step_id}: {from} → {to}"),
            None,
        ),
        K::PlanFinished { summary } => tagged(
            "plan ✓ finished",
            Style::Green,
            String::new(),
            Some(summary),
        ),
        K::BacklogAdded { id, item, .. } => tagged(
            &format!("backlog +{id}"),
            Style::Default,
            String::new(),
            Some(item),
        ),
        K::BacklogDropped { id, reason } => tagged(
            &format!("backlog -{id}"),
            Style::Dim,
            String::new(),
            Some(reason),
        ),
        K::BacklogRead { open, dropped } => tagged(
            "backlog read",
            Style::Dim,
            format!("{open} open / {dropped} dropped"),
            None,
        ),
        K::GitCommit {
            kind,
            outcome,
            step_id,
            ..
        } => {
            let kind_str = match kind {
                crate::fs::journal::GitCommitKind::Sync => "sync",
                crate::fs::journal::GitCommitKind::Step => "step",
            };
            match outcome {
                crate::fs::journal::GitCommitOutcome::Committed {
                    short_sha, message, ..
                } => tagged(
                    &format!("git {short_sha}"),
                    Style::Cyan,
                    String::new(),
                    Some(message),
                ),
                crate::fs::journal::GitCommitOutcome::Clean => tagged(
                    &format!("git clean ({kind_str})"),
                    Style::Dim,
                    format!("step {step_id} — nothing to commit"),
                    None,
                ),
            }
        }
        K::GitCommitFailed { reason, .. } => {
            tagged("git failed", Style::Yellow, String::new(), Some(reason))
        }
        K::SkillLoaded { name } => tagged("skill", Style::Dim, name.clone(), None),
        K::TurnBudgetReset {
            iterations_used,
            resets_remaining,
        } => tagged(
            "budget reset",
            Style::Yellow,
            format!("used={iterations_used} resets_left={resets_remaining}"),
            None,
        ),
        K::TurnBudgetExhausted {
            total_iterations,
            resets_used,
        } => tagged(
            "budget exhausted",
            Style::Yellow,
            format!("total={total_iterations} resets={resets_used}"),
            None,
        ),
        K::DoomLoop { tool, repeats, key } => tagged(
            "doom loop",
            Style::Yellow,
            if key.is_empty() {
                format!("{tool} ×{repeats}")
            } else {
                format!("{tool} ×{repeats} [{key}]")
            },
            None,
        ),
        K::Error { message, source } => {
            let label = match source {
                Some(s) => format!("error: {s}"),
                None => "error".to_string(),
            };
            tagged(&label, Style::Red, String::new(), Some(message))
        }
        K::KernelRestarted { .. } => tagged(
            "kernel restarted",
            Style::Yellow,
            String::new(),
            Some(
                "In-memory state from the previous session is gone. \
                 Re-run the cells you need, or reload artifacts from disk.",
            ),
        ),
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
            Span::styled_bold(Style::Dim, "[cell "),
            Span::styled_bold(Style::Dim, short_id(cell_id)),
            Span::styled_bold(Style::Dim, format!(" {language} · ")),
            Span::styled_bold(status_style, status_label.to_string()),
            Span::styled_bold(Style::Dim, duration),
            Span::styled_bold(Style::Dim, "]"),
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
            format!("session {} · ", session_label(&snapshot.session_id)),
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

    // agent: running (green bold) / idle (dim) / disabled (red bold) /
    // rate-limited (yellow bold)
    line.push_styled(Style::Dim, "agent: ".to_string());
    if snapshot.agent_disabled.is_some() {
        line.push(Span::styled_bold(Style::Red, "DISABLED".to_string()));
    } else if snapshot.agent_notice.is_some() {
        line.push(Span::styled_bold(Style::Yellow, "RATE-LIMITED".to_string()));
    } else {
        push_run_state(&mut line, snapshot.agent_running);
    }
    line.push_styled(Style::Dim, " · ".to_string());

    // cell: running (green bold) / idle (dim)
    line.push_styled(Style::Dim, "cell: ".to_string());
    push_run_state(&mut line, snapshot.cell_running);

    // plan: progress summary + active step (matches the web `plan` indicator).
    if let Some(plan) = &snapshot.plan {
        line.push_styled(Style::Dim, " · ".to_string());
        push_plan_summary(&mut line, plan);
    }

    if replaying {
        line.push(Span::styled_bold(Style::Yellow, "  · replaying…"));
    }
    line.push_styled(Style::Dim, "   [F2 auto | Tab mode | F10 quit]".to_string());
    line
}

/// Append the plan portion of the status line: `plan: D/T · step <id> (in_progress)`.
/// When no steps exist, render `plan: empty`. When all steps are done/abandoned,
/// render `plan: D/T · done`. When a step is running, highlight it green-bold.
fn push_plan_summary(line: &mut Line, plan: &crate::plans::Plan) {
    line.push_styled(Style::Dim, "plan: ".to_string());
    let total = plan.steps.len();
    if total == 0 {
        line.push_styled(Style::Dim, "empty".to_string());
        return;
    }
    let (done, in_progress, _planned, _abandoned) = plan.progress();
    line.push(Span::styled_bold(Style::Default, format!("{done}/{total}")));

    if let Some(step) = plan.active_step() {
        line.push_styled(Style::Dim, " · ".to_string());
        line.push(Span::styled_bold(Style::Green, step.id.clone()));
        line.push_styled(Style::Dim, " (in_progress)".to_string());
    } else if plan.is_complete() {
        line.push_styled(Style::Dim, " · ".to_string());
        line.push(Span::styled_bold(Style::Green, "done".to_string()));
    } else if in_progress == 0 {
        // Have steps, none in progress and not all complete: waiting for the
        // agent to start one (or for approval at L2).
        line.push_styled(Style::Dim, " · idle".to_string());
    }
}

/// Push a `running` (green bold) or `idle` (dim) state token onto a line.
fn push_run_state(line: &mut Line, running: bool) {
    if running {
        line.push(Span::styled_bold(Style::Green, "running"));
    } else {
        line.push_styled(Style::Dim, "idle".to_string());
    }
}

/// Build the streaming-agent placeholder lines shown while tokens are
/// arriving but the final `agent_text` hasn't yet. Same multi-line layout
/// as a finalized `AgentText`, plus a `▎` cursor on the last line.
pub fn streaming_lines(text: &str) -> Vec<Line> {
    let mut lines = agent_text_block(text);
    // Append the cursor to the last non-empty line if possible; otherwise
    // append a new line carrying just the cursor next to the prefix.
    if let Some(last) = lines.last_mut() {
        last.push(Span::styled(Style::Dim, "▎".to_string()));
    } else {
        let mut l = Line::default();
        l.push(Span::styled(Style::Cyan, "> agent: ".to_string()));
        l.push(Span::styled(Style::Dim, "▎".to_string()));
        lines.push(l);
    }
    lines
}

/// Render the agent-text block: light-markdown lines with `> agent: ` cyan
/// prefix prepended to the first non-empty line. Leading blank lines are
/// stripped so the prefix always sits on the first visible row.
fn agent_text_block(text: &str) -> Vec<Line> {
    let mut lines = agent_text_lines(text);
    // Drop leading empty lines (otherwise the gutter prints a blank bar
    // before the header).
    while lines.first().is_some_and(|l| l.spans.is_empty()) {
        lines.remove(0);
    }
    let prefix = Span::styled(Style::Cyan, "> agent: ".to_string());
    if let Some(first) = lines.first_mut() {
        first.spans.insert(0, prefix);
    } else {
        lines.push(Line {
            spans: vec![prefix],
        });
    }
    lines
}

/// Live cell-streaming card (replaces the static `cell_started` rendering
/// once stdout/stderr has arrived).
pub fn streaming_cell_lines(cell_id: &str, code: &str, stdout: &str, stderr: &str) -> Vec<Line> {
    let mut out = vec![Line {
        spans: vec![
            Span::styled_bold(Style::Dim, "[cell "),
            Span::styled_bold(Style::Dim, short_id(cell_id)),
            Span::styled_bold(Style::Dim, " python · "),
            Span::styled_bold(Style::Green, "running"),
            Span::styled_bold(Style::Dim, "]"),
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
    fn session_label_extracts_slug() {
        assert_eq!(session_label("2026-06-10-091422-calm-river"), "calm-river");
        // Multi-word slugs keep all trailing segments.
        assert_eq!(
            session_label("2026-06-10-091422-bright-fox-2"),
            "bright-fox-2"
        );
        // Non-canonical falls back to short_id (no panic).
        assert_eq!(session_label("weird"), "weird");
    }

    #[test]
    fn relative_time_buckets() {
        use time::macros::datetime;
        let now = datetime!(2026-06-10 12:00:00 UTC);
        assert_eq!(relative_time("2026-06-10T11:59:30Z", now), "now");
        assert_eq!(relative_time("2026-06-10T11:48:00Z", now), "12m");
        assert_eq!(relative_time("2026-06-09T18:00:00Z", now), "18h");
        assert_eq!(relative_time("2026-06-07T12:00:00Z", now), "3d");
        assert_eq!(relative_time("not-a-time", now), "—");
    }

    #[test]
    fn session_picker_lines_marks_selected_and_active() {
        use crate::fs::session::SessionMeta;
        use crate::tui::state::SessionPicker;
        use time::macros::datetime;
        let now = datetime!(2026-06-10 12:00:00 UTC);
        let picker = SessionPicker {
            sessions: vec![
                SessionMeta {
                    id: "2026-06-10-091422-calm-river".into(),
                    last_active: Some("2026-06-10T11:48:00Z".into()),
                    entries: 87,
                    title: Some("fit a baseline".into()),
                },
                SessionMeta {
                    id: "2026-06-09-183001-bright-fox".into(),
                    last_active: None,
                    entries: 0,
                    title: None,
                },
            ],
            selected: 0,
            loading: false,
        };
        let lines = session_picker_lines(&picker, "2026-06-09-183001-bright-fox", now);
        assert_eq!(lines.len(), 2);
        let first = lines[0].plain_text();
        assert!(first.starts_with("▸ calm-river"), "{first}");
        assert!(first.contains("12m"), "{first}");
        assert!(first.contains("87 entries"), "{first}");
        assert!(first.contains("fit a baseline"), "{first}");
        let second = lines[1].plain_text();
        // The active (current) session is the second row → green ● marker.
        assert!(second.contains("bright-fox ●"), "{second}");
        assert!(second.contains("(no prompt yet)"), "{second}");
    }

    #[test]
    fn session_picker_lines_loading_and_empty() {
        use crate::tui::state::SessionPicker;
        use time::macros::datetime;
        let now = datetime!(2026-06-10 12:00:00 UTC);
        let loading = SessionPicker {
            sessions: Vec::new(),
            selected: 0,
            loading: true,
        };
        assert_eq!(
            session_picker_lines(&loading, "x", now)[0].plain_text(),
            "loading…"
        );
        let empty = SessionPicker {
            sessions: Vec::new(),
            selected: 0,
            loading: false,
        };
        assert!(session_picker_lines(&empty, "x", now)[0]
            .plain_text()
            .contains("no sessions yet"));
    }

    #[test]
    fn kernel_restarted_renders_banner() {
        let lines = format_entry(
            &entry(EntryKind::KernelRestarted {
                reason: crate::fs::journal::KernelRestartReason::UserRequested,
                old_pid: Some(1),
                new_pid: 2,
            }),
            &HashSet::new(),
        );
        let joined: String = lines
            .iter()
            .map(|l| l.plain_text())
            .collect::<Vec<_>>()
            .join("\n");
        assert!(joined.contains("[kernel restarted]"), "{joined}");
        assert!(joined.contains("In-memory state"), "{joined}");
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
        assert_eq!(lines[0].plain_text(), "> agent: ok");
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

    fn make_step(id: &str, status: crate::plans::StepStatus) -> crate::plans::PlanStep {
        crate::plans::PlanStep {
            id: id.into(),
            status,
            question: String::new(),
            method: String::new(),
            risks: String::new(),
            result: String::new(),
            refs: Vec::new(),
            reason: String::new(),
            commit_sha: String::new(),
            sync_commit_sha: String::new(),
        }
    }

    #[test]
    fn status_shows_plan_progress_and_active_step() {
        use crate::plans::StepStatus;
        let plan = crate::plans::Plan {
            goal: "ship".into(),
            steps: vec![
                make_step("01_setup", StepStatus::Done),
                make_step("02_train", StepStatus::InProgress),
                make_step("03_eval", StepStatus::Planned),
            ],
            ..Default::default()
        };
        let line = status_line(
            &Snapshot {
                plan: Some(plan),
                ..Default::default()
            },
            false,
        );
        let plain: String = line.spans.iter().map(|s| s.text.as_str()).collect();
        assert!(plain.contains("plan: "), "{plain}");
        assert!(plain.contains("1/3"), "{plain}");
        assert!(plain.contains("02_train"), "{plain}");
        // Active step id should be green + bold.
        let span = span_with(&line, "02_train").expect("active step span");
        assert_eq!(span.style, Style::Green);
        assert!(span.bold);
    }

    #[test]
    fn status_plan_complete_shows_done() {
        use crate::plans::StepStatus;
        let plan = crate::plans::Plan {
            steps: vec![
                make_step("01", StepStatus::Done),
                make_step("02", StepStatus::Abandoned),
            ],
            ..Default::default()
        };
        let line = status_line(
            &Snapshot {
                plan: Some(plan),
                ..Default::default()
            },
            false,
        );
        let plain: String = line.spans.iter().map(|s| s.text.as_str()).collect();
        assert!(plain.contains("1/2"), "{plain}");
        assert!(plain.contains("done"), "{plain}");
    }

    #[test]
    fn status_omits_plan_section_when_no_plan() {
        let line = status_line(&Snapshot::default(), false);
        let plain: String = line.spans.iter().map(|s| s.text.as_str()).collect();
        assert!(!plain.contains("plan:"), "{plain}");
    }

    #[test]
    fn agent_text_multi_paragraph_splits_into_lines() {
        let lines = format_entry(
            &entry(EntryKind::AgentText {
                text: "first line\n\nsecond paragraph".into(),
            }),
            &HashSet::new(),
        );
        assert_eq!(lines.len(), 3, "got: {lines:?}");
        assert_eq!(lines[0].plain_text(), "> agent: first line");
        assert_eq!(lines[1].plain_text(), "");
        assert_eq!(lines[2].plain_text(), "second paragraph");
    }

    #[test]
    fn agent_text_bullet_rewrites_to_bullet_char() {
        let lines = format_entry(
            &entry(EntryKind::AgentText {
                text: "Steps:\n- do the thing\n- do another".into(),
            }),
            &HashSet::new(),
        );
        let joined: String = lines
            .iter()
            .map(|l| l.plain_text())
            .collect::<Vec<_>>()
            .join("\n");
        assert!(joined.contains("• do the thing"), "{joined}");
        assert!(joined.contains("• do another"), "{joined}");
    }

    #[test]
    fn agent_text_inline_code_styled_yellow() {
        let lines = format_entry(
            &entry(EntryKind::AgentText {
                text: "Use `cargo test` here".into(),
            }),
            &HashSet::new(),
        );
        let code = lines[0]
            .spans
            .iter()
            .find(|s| s.text == "cargo test")
            .expect("inline code span");
        assert_eq!(code.style, Style::Yellow);
        assert!(!code.bold);
    }

    #[test]
    fn agent_text_heading_styled_bold_magenta() {
        let lines = format_entry(
            &entry(EntryKind::AgentText {
                text: "# Summary\nbody".into(),
            }),
            &HashSet::new(),
        );
        assert_eq!(lines.len(), 2);
        // First line: "> agent: " cyan prefix + "Summary" magenta bold.
        let heading = lines[0]
            .spans
            .iter()
            .find(|s| s.text == "Summary")
            .expect("heading span");
        assert_eq!(heading.style, Style::Magenta);
        assert!(heading.bold);
    }

    #[test]
    fn agent_text_bold_inline() {
        let lines = format_entry(
            &entry(EntryKind::AgentText {
                text: "this is **important** info".into(),
            }),
            &HashSet::new(),
        );
        let bold = lines[0]
            .spans
            .iter()
            .find(|s| s.text == "important")
            .expect("bold span");
        assert!(bold.bold);
    }

    #[test]
    fn agent_text_indented_code_block_dimmed() {
        let lines = format_entry(
            &entry(EntryKind::AgentText {
                text: "Try this:\n\n    let x = 1;".into(),
            }),
            &HashSet::new(),
        );
        let code = lines
            .iter()
            .flat_map(|l| l.spans.iter())
            .find(|s| s.text.contains("let x = 1;"))
            .expect("indented code span");
        assert_eq!(code.style, Style::Dim);
    }

    #[test]
    fn tagged_short_entry_is_single_line() {
        let lines = format_entry(
            &entry(EntryKind::FileRead {
                path: "src/main.rs".into(),
                range_start: None,
                range_end: None,
                total_lines: 40,
                returned_lines: 12,
                truncated: false,
            }),
            &HashSet::new(),
        );
        assert_eq!(lines.len(), 1, "{lines:?}");
        let text = lines[0].plain_text();
        assert!(text.starts_with("[read]"), "{text}");
        assert!(text.contains("src/main.rs"));
        assert!(text.contains("12/40 lines"));
    }

    #[test]
    fn tagged_long_body_splits_into_multiline_block() {
        let long_msg = "fix(stacking): rebalance OOF weights so the stacker isn't ".to_string()
            + "drowning in correlated bases — also writes the equal-avg "
            + "submission as a fallback artefact for the next Kaggle upload";
        let lines = format_entry(
            &entry(EntryKind::GitCommit {
                kind: crate::fs::journal::GitCommitKind::Step,
                step_id: "04_submission".into(),
                outcome: crate::fs::journal::GitCommitOutcome::Committed {
                    sha: "ef4f12abcd1234567890".into(),
                    short_sha: "ef4f12a".into(),
                    message: long_msg.clone(),
                    files: Vec::new(),
                },
            }),
            &HashSet::new(),
        );
        assert!(lines.len() >= 2, "expected header + body, got {lines:?}");
        assert!(lines[0].plain_text().starts_with("[git ef4f12a]"));
        let body: String = lines[1..]
            .iter()
            .map(|l| l.plain_text())
            .collect::<Vec<_>>()
            .join("\n");
        assert!(body.contains("stacking"), "body lost: {body}");
        // The header tag must be bold + cyan (edit category).
        let tag = lines[0]
            .spans
            .iter()
            .find(|s| s.text.starts_with("[git"))
            .expect("git tag");
        assert_eq!(tag.style, Style::Cyan);
        assert!(tag.bold);
    }

    #[test]
    fn permission_decision_long_scope_extracts_to_body() {
        use crate::fs::journal::PermissionDecisionKind;
        let long_scope = "Stacked HGB+CatBoost+v6_te under shared GKF; \
            LR-meta 0.8154±0.0070 vs v6 0.8151±0.0050 (noise). Equal-avg \
            0.8158±0.0048 marginally better. Submissions written.";
        let lines = format_entry(
            &entry(EntryKind::PermissionDecision {
                request_id: "01KS123456789ABCDEFGH".into(),
                decision: PermissionDecisionKind::AllowOnce,
                actor: "user".into(),
                tool: "plan.finish".into(),
                scope: long_scope.into(),
            }),
            &HashSet::new(),
        );
        assert!(lines.len() >= 2, "expected header + body, got {lines:?}");
        let head = lines[0].plain_text();
        assert!(head.starts_with("[perm "), "{head}");
        assert!(head.contains("plan.finish"));
        assert!(head.contains("allow_once"));
        assert!(head.contains("user"));
        // Long scope must NOT be inlined.
        assert!(
            !head.contains("Equal-avg"),
            "scope leaked into head: {head}"
        );
        // Body carries the scope text.
        let body: String = lines[1..]
            .iter()
            .map(|l| l.plain_text())
            .collect::<Vec<_>>()
            .join("\n");
        assert!(body.contains("Equal-avg"), "{body}");
    }

    #[test]
    fn permission_decision_short_scope_stays_inline() {
        use crate::fs::journal::PermissionDecisionKind;
        let lines = format_entry(
            &entry(EntryKind::PermissionDecision {
                request_id: "01K".into(),
                decision: PermissionDecisionKind::AllowOnce,
                actor: "user".into(),
                tool: "files.write".into(),
                scope: "workspace".into(),
            }),
            &HashSet::new(),
        );
        assert_eq!(lines.len(), 1, "{lines:?}");
        let text = lines[0].plain_text();
        assert!(text.contains("workspace"));
        assert!(text.contains("→ allow_once"));
    }

    #[test]
    fn palette_categories_apply_expected_styles() {
        use crate::fs::journal::PermissionDecisionKind;
        let deny = format_entry(
            &entry(EntryKind::PermissionDecision {
                request_id: "01K".into(),
                decision: PermissionDecisionKind::Deny,
                actor: "user".into(),
                tool: "files.write".into(),
                scope: "workspace".into(),
            }),
            &HashSet::new(),
        );
        let deny_tag = deny[0]
            .spans
            .iter()
            .find(|s| s.text.starts_with("[perm"))
            .expect("perm tag");
        assert_eq!(deny_tag.style, Style::Red, "deny → red");
        assert!(deny_tag.bold);

        let finished = format_entry(
            &entry(EntryKind::PlanFinished {
                summary: "done".into(),
            }),
            &HashSet::new(),
        );
        let fin_tag = finished[0]
            .spans
            .iter()
            .find(|s| s.text.contains("plan"))
            .expect("plan tag");
        assert_eq!(fin_tag.style, Style::Green, "plan finished → green");
        assert!(fin_tag.bold);

        let edited = format_entry(
            &entry(EntryKind::FileEdited {
                path: "x.rs".into(),
                bytes_before: 100,
                bytes_after: 110,
                snapshot_step: "00".into(),
                lines_added: 1,
                lines_removed: 0,
                rationale: None,
            }),
            &HashSet::new(),
        );
        let edit_tag = edited[0]
            .spans
            .iter()
            .find(|s| s.text == "[edit]")
            .expect("edit tag");
        assert_eq!(edit_tag.style, Style::Cyan, "edit → cyan");
        assert!(edit_tag.bold);

        let req = format_entry(
            &entry(EntryKind::PermissionRequest {
                request_id: "01K".into(),
                tool: "files.write".into(),
                scope: "workspace".into(),
                rationale: None,
            }),
            &HashSet::new(),
        );
        let req_tag = req[0]
            .spans
            .iter()
            .find(|s| s.text.starts_with("[perm"))
            .expect("perm request tag");
        assert_eq!(req_tag.style, Style::Yellow, "perm request → yellow");
        assert!(req_tag.bold);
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
        assert_eq!(badge.style, Style::Green);
    }
}
