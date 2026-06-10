//! Terminal lifecycle + full-frame paint.
//!
//! `Terminal::enter()` switches into the alt-screen, enables raw mode,
//! and registers a panic hook so a crash still restores cooked mode.
//! `Terminal::leave()` (also called from `Drop`) reverses everything.
//!
//! `paint()` redraws the entire visible region from an `App` snapshot.
//! We don't diff frames — the screen is small, paints are cheap, and
//! flicker isn't visible in practice.

use std::io::{self, Write};

use anyhow::{Context, Result};
use crossterm::{
    cursor::{Hide, MoveTo, Show},
    event::DisableMouseCapture,
    style::{Attribute, Color, Print, ResetColor, SetAttribute, SetForegroundColor},
    terminal::{
        disable_raw_mode, enable_raw_mode, size, Clear, ClearType, EnterAlternateScreen,
        LeaveAlternateScreen,
    },
    QueueableCommand,
};

use crate::tui::render::{self, Line, Span, Style};
use crate::tui::state::{App, Composer, Mode};

/// RAII-style guard around the raw-mode + alt-screen state. Dropping
/// it restores the terminal even on panic paths.
pub struct Terminal {
    no_color: bool,
    active: bool,
}

impl Terminal {
    pub fn enter(no_color: bool) -> Result<Self> {
        enable_raw_mode().context("enable raw mode")?;
        let mut out = io::stdout();
        out.queue(EnterAlternateScreen)
            .context("enter alt screen")?;
        out.queue(Hide).context("hide cursor")?;
        out.queue(Clear(ClearType::All)).ok();
        out.flush().ok();

        // Best-effort panic hook: restore terminal before bubbling.
        // Installed once — `enter` runs again after every `$EDITOR`
        // round-trip, and wrapping the previous hook each time would
        // stack an ever-growing chain of hooks.
        static PANIC_HOOK: std::sync::Once = std::sync::Once::new();
        PANIC_HOOK.call_once(|| {
            let old = std::panic::take_hook();
            std::panic::set_hook(Box::new(move |info| {
                let _ = restore_terminal();
                old(info);
            }));
        });

        Ok(Self {
            no_color,
            active: true,
        })
    }

    /// Whether ANSI styling is suppressed (preserved across re-entry).
    pub fn no_color(&self) -> bool {
        self.no_color
    }

    /// Whether the terminal is currently in raw/alt-screen mode. False
    /// after `leave()` (e.g. when re-entry after `$EDITOR` failed);
    /// painting in that state would spray ANSI codes over a cooked
    /// terminal.
    pub fn is_active(&self) -> bool {
        self.active
    }

    pub fn leave(&mut self) -> Result<()> {
        if !self.active {
            return Ok(());
        }
        self.active = false;
        restore_terminal()
    }

    pub fn paint(&self, app: &mut App) -> Result<()> {
        let (cols, rows) = size().context("read terminal size")?;
        let cols = cols.max(20) as usize;
        let rows = rows.max(5) as usize;
        // Never print into the terminal's final column: writing the last
        // cell triggers an auto-wrap on most terminals, which shoves our
        // fixed-row layout down a line and corrupts subsequent paints.
        let safe_cols = cols.saturating_sub(1);
        let mut out = io::stdout();

        // Full clear on demand (Ctrl-L): wipe stray background output that
        // landed outside our managed rows, then repaint everything.
        if app.force_clear {
            out.queue(Clear(ClearType::All)).ok();
            app.force_clear = false;
        }

        // 1) header (row 0)
        out.queue(MoveTo(0, 0)).ok();
        out.queue(Clear(ClearType::CurrentLine)).ok();
        paint_line(
            &mut out,
            &render::status_line(&app.snapshot, app.replaying),
            safe_cols,
            self.no_color,
        )?;

        // 2) separator (row 1)
        out.queue(MoveTo(0, 1)).ok();
        out.queue(Clear(ClearType::CurrentLine)).ok();
        let sep: String = "─".repeat(safe_cols);
        if !self.no_color {
            out.queue(SetForegroundColor(Color::DarkGrey)).ok();
        }
        out.queue(Print(&sep)).ok();
        if !self.no_color {
            out.queue(ResetColor).ok();
        }

        // 3) transcript region (rows 2..rows-2)
        let transcript_rows = rows.saturating_sub(4);
        let lines = build_transcript(app, safe_cols);
        let total = lines.len();
        // Clamp the scroll offset to the real transcript height so
        // overshooting PageUp presses don't bank "credit" the user must
        // page back through before the view moves again.
        app.scroll_offset = app.scroll_offset.min(total.saturating_sub(transcript_rows));
        let end = total.saturating_sub(app.scroll_offset);
        let start = end.saturating_sub(transcript_rows);
        for (i, row) in (2..(2 + transcript_rows as u16)).enumerate() {
            out.queue(MoveTo(0, row)).ok();
            out.queue(Clear(ClearType::CurrentLine)).ok();
            if let Some(line) = lines.get(start + i) {
                paint_line(&mut out, line, safe_cols, self.no_color)?;
            }
        }

        // 4) bottom separator (rows - 2). When the agent is disabled or
        // rate-limited we commandeer this row for a banner — same
        // coordinates, no layout shift, but impossible to miss while
        // typing. Red disabled state wins over the yellow notice.
        let sep_row = (rows - 2) as u16;
        out.queue(MoveTo(0, sep_row)).ok();
        out.queue(Clear(ClearType::CurrentLine)).ok();
        let banner = if let Some(reason) = &app.snapshot.agent_disabled {
            Some((Color::DarkRed, format!(" ✕ agent disabled — {reason} ")))
        } else {
            app.snapshot
                .agent_notice
                .as_ref()
                .map(|notice| (Color::DarkYellow, format!(" ⚠ {notice} ")))
        };
        if let Some((color, label)) = banner {
            if !self.no_color {
                out.queue(SetForegroundColor(color)).ok();
                out.queue(SetAttribute(Attribute::Bold)).ok();
            }
            let label_w = label.chars().count();
            let dash_total = safe_cols.saturating_sub(label_w);
            let left = dash_total / 2;
            let right = dash_total - left;
            out.queue(Print(&"━".repeat(left))).ok();
            out.queue(Print(&label)).ok();
            out.queue(Print(&"━".repeat(right))).ok();
            if !self.no_color {
                out.queue(SetAttribute(Attribute::Reset)).ok();
                out.queue(ResetColor).ok();
            }
        } else {
            if !self.no_color {
                out.queue(SetForegroundColor(Color::DarkGrey)).ok();
            }
            out.queue(Print(&sep)).ok();
            if !self.no_color {
                out.queue(ResetColor).ok();
            }
        }

        // 5) input row (rows - 1)
        let input_row = (rows - 1) as u16;
        out.queue(MoveTo(0, input_row)).ok();
        out.queue(Clear(ClearType::CurrentLine)).ok();
        paint_composer(
            &mut out,
            &app.composer,
            &app.snapshot.footer_note,
            safe_cols,
            self.no_color,
        )?;

        // 6) overlays (drawn over everything when present). The plan
        // window wins over the session picker if both are somehow open.
        if let Some(overlay) = &app.plan_overlay {
            paint_plan_overlay(&mut out, overlay, cols, rows, self.no_color)?;
            // No input cursor while the window owns the screen.
            out.queue(Hide).ok();
            out.flush().ok();
            return Ok(());
        }
        if let Some(picker) = &app.session_picker {
            paint_session_picker(
                &mut out,
                picker,
                &app.snapshot.session_id,
                cols,
                rows,
                self.no_color,
            )?;
            out.queue(Hide).ok();
            out.flush().ok();
            return Ok(());
        }

        // 7) place the cursor in the input line
        let prompt_w = app.composer.mode.prompt().chars().count();
        let cursor_col = (prompt_w + app.composer.cursor).min(safe_cols.saturating_sub(1)) as u16;
        out.queue(MoveTo(cursor_col, input_row)).ok();
        out.queue(Show).ok();
        out.flush().ok();
        Ok(())
    }
}

/// Draw a centered, bordered plan window over the whole interface.
fn paint_plan_overlay(
    out: &mut impl Write,
    overlay: &crate::tui::state::PlanOverlay,
    cols: usize,
    rows: usize,
    no_color: bool,
) -> Result<()> {
    // Window geometry: centered, fills the available terminal space
    // (minus a small margin so the borders don't collide with the
    // status header / input row). Only a floor — no upper cap, so the
    // window grows with the terminal.
    let box_w = cols.saturating_sub(6).max(20);
    let box_h = rows.saturating_sub(4).max(8);
    let x0 = (cols.saturating_sub(box_w)) / 2;
    let y0 = (rows.saturating_sub(box_h)) / 2;
    let inner_w = box_w.saturating_sub(4); // 2 border + 2 padding
    let body_h = box_h.saturating_sub(4); // top border+title, bottom border+legend

    let is_approval = overlay.request_id.is_some();
    let title = if is_approval {
        "Plan — approval"
    } else {
        "Plan"
    };
    let legend = if is_approval {
        "[a]pprove  [d]eny  [e]dit  ·  ↑/↓ scroll  PgUp/PgDn page  Home/End"
    } else {
        "↑/↓ scroll  ·  PgUp/PgDn page  ·  Home/End  ·  Esc close"
    };

    // Build + wrap the body lines, then apply scroll.
    let mut body: Vec<Line> = Vec::new();
    for line in render::plan_overlay_lines(&overlay.markdown) {
        for w in wrap(line, inner_w) {
            body.push(w);
        }
    }
    let max_scroll = body.len().saturating_sub(body_h);
    let scroll = overlay.scroll.min(max_scroll);

    let border = |out: &mut dyn Write| -> Result<()> {
        if !no_color {
            out.queue(SetForegroundColor(Color::Magenta)).ok();
        }
        Ok(())
    };
    let reset = |out: &mut dyn Write| {
        if !no_color {
            out.queue(ResetColor).ok();
        }
    };

    // Top border with title.
    let top = format!("┌─ {title} ").chars().collect::<String>();
    let top_fill = box_w.saturating_sub(top.chars().count() + 1);
    out.queue(MoveTo(x0 as u16, y0 as u16)).ok();
    border(out)?;
    out.queue(Print(&top)).ok();
    out.queue(Print(&"─".repeat(top_fill))).ok();
    out.queue(Print("┐")).ok();
    reset(out);

    // Body rows.
    for i in 0..body_h {
        let row = (y0 + 1 + i) as u16;
        out.queue(MoveTo(x0 as u16, row)).ok();
        border(out)?;
        out.queue(Print("│ ")).ok();
        reset(out);
        if let Some(line) = body.get(scroll + i) {
            paint_line(out, line, inner_w, no_color)?;
            // pad to inner_w
            let used = line.width().min(inner_w);
            if used < inner_w {
                out.queue(Print(&" ".repeat(inner_w - used))).ok();
            }
        } else {
            out.queue(Print(&" ".repeat(inner_w))).ok();
        }
        border(out)?;
        out.queue(Print(" │")).ok();
        reset(out);
    }

    // Legend row + bottom border.
    let legend_row = (y0 + 1 + body_h) as u16;
    out.queue(MoveTo(x0 as u16, legend_row)).ok();
    border(out)?;
    out.queue(Print("│ ")).ok();
    reset(out);
    if !no_color {
        out.queue(SetForegroundColor(Color::DarkGrey)).ok();
    }
    let legend_txt = take_chars(legend, inner_w);
    out.queue(Print(&legend_txt)).ok();
    let lused = legend_txt.chars().count();
    if lused < inner_w {
        out.queue(Print(&" ".repeat(inner_w - lused))).ok();
    }
    reset(out);
    border(out)?;
    out.queue(Print(" │")).ok();
    reset(out);

    let bottom_row = (y0 + 2 + body_h) as u16;
    out.queue(MoveTo(x0 as u16, bottom_row)).ok();
    border(out)?;
    out.queue(Print("└")).ok();
    out.queue(Print(&"─".repeat(box_w.saturating_sub(2)))).ok();
    out.queue(Print("┘")).ok();
    reset(out);

    Ok(())
}

/// Draw the centered session-picker window. Mirrors `paint_plan_overlay`'s
/// geometry; rows come from `render::session_picker_lines` (one per session)
/// and scroll follows the selected row so it stays visible.
fn paint_session_picker(
    out: &mut impl Write,
    picker: &crate::tui::state::SessionPicker,
    current_id: &str,
    cols: usize,
    rows: usize,
    no_color: bool,
) -> Result<()> {
    let box_w = cols.saturating_sub(6).max(20);
    let box_h = rows.saturating_sub(4).max(8);
    let x0 = (cols.saturating_sub(box_w)) / 2;
    let y0 = (rows.saturating_sub(box_h)) / 2;
    let inner_w = box_w.saturating_sub(4);
    let body_h = box_h.saturating_sub(4);

    let title = "Sessions";
    let legend = "↑/↓ j/k select  ·  Enter switch  ·  n new session  ·  Esc close";

    let now = time::OffsetDateTime::now_utc();
    let body: Vec<Line> = render::session_picker_lines(picker, current_id, now);
    // Window the rows so the selected one stays visible.
    let scroll = if body_h == 0 {
        0
    } else {
        picker
            .selected
            .saturating_sub(body_h - 1)
            .min(body.len().saturating_sub(body_h))
    };

    let border = |out: &mut dyn Write| -> Result<()> {
        if !no_color {
            out.queue(SetForegroundColor(Color::Magenta)).ok();
        }
        Ok(())
    };
    let reset = |out: &mut dyn Write| {
        if !no_color {
            out.queue(ResetColor).ok();
        }
    };

    let top = format!("┌─ {title} ").chars().collect::<String>();
    let top_fill = box_w.saturating_sub(top.chars().count() + 1);
    out.queue(MoveTo(x0 as u16, y0 as u16)).ok();
    border(out)?;
    out.queue(Print(&top)).ok();
    out.queue(Print(&"─".repeat(top_fill))).ok();
    out.queue(Print("┐")).ok();
    reset(out);

    for i in 0..body_h {
        let row = (y0 + 1 + i) as u16;
        out.queue(MoveTo(x0 as u16, row)).ok();
        border(out)?;
        out.queue(Print("│ ")).ok();
        reset(out);
        if let Some(line) = body.get(scroll + i) {
            paint_line(out, line, inner_w, no_color)?;
            let used = line.width().min(inner_w);
            if used < inner_w {
                out.queue(Print(&" ".repeat(inner_w - used))).ok();
            }
        } else {
            out.queue(Print(&" ".repeat(inner_w))).ok();
        }
        border(out)?;
        out.queue(Print(" │")).ok();
        reset(out);
    }

    let legend_row = (y0 + 1 + body_h) as u16;
    out.queue(MoveTo(x0 as u16, legend_row)).ok();
    border(out)?;
    out.queue(Print("│ ")).ok();
    reset(out);
    if !no_color {
        out.queue(SetForegroundColor(Color::DarkGrey)).ok();
    }
    let legend_txt = take_chars(legend, inner_w);
    out.queue(Print(&legend_txt)).ok();
    let lused = legend_txt.chars().count();
    if lused < inner_w {
        out.queue(Print(&" ".repeat(inner_w - lused))).ok();
    }
    reset(out);
    border(out)?;
    out.queue(Print(" │")).ok();
    reset(out);

    let bottom_row = (y0 + 2 + body_h) as u16;
    out.queue(MoveTo(x0 as u16, bottom_row)).ok();
    border(out)?;
    out.queue(Print("└")).ok();
    out.queue(Print(&"─".repeat(box_w.saturating_sub(2)))).ok();
    out.queue(Print("┘")).ok();
    reset(out);

    Ok(())
}

impl Drop for Terminal {
    fn drop(&mut self) {
        if self.active {
            let _ = restore_terminal();
        }
    }
}

fn restore_terminal() -> Result<()> {
    let mut out = io::stdout();
    out.queue(Show).ok();
    out.queue(LeaveAlternateScreen).ok();
    out.queue(DisableMouseCapture).ok();
    out.flush().ok();
    disable_raw_mode().context("disable raw mode")?;
    Ok(())
}

fn paint_line(out: &mut impl Write, line: &Line, cols: usize, no_color: bool) -> Result<()> {
    let mut written = 0usize;
    for span in &line.spans {
        if written >= cols {
            break;
        }
        let remaining = cols - written;
        let s = take_chars(&span.text, remaining);
        // Bold makes terminals use the *bright* ANSI slot, which Solarized
        // repurposes as monotone greys — so only bold uncolored text; colored
        // spans render in their true normal-slot hue.
        let emit_bold = span.bold && span.style == Style::Default;
        if !no_color {
            out.queue(SetForegroundColor(style_to_color(span.style)))
                .ok();
            if emit_bold {
                out.queue(SetAttribute(Attribute::Bold)).ok();
            }
        }
        out.queue(Print(&s)).ok();
        if !no_color && emit_bold {
            // Reset bold immediately so it doesn't bleed into the next
            // span (color is reset per-span via SetForegroundColor).
            out.queue(SetAttribute(Attribute::NormalIntensity)).ok();
        }
        written += s.chars().count();
    }
    if !no_color {
        out.queue(ResetColor).ok();
        out.queue(SetAttribute(Attribute::Reset)).ok();
    }
    Ok(())
}

fn paint_composer(
    out: &mut impl Write,
    composer: &Composer,
    footer_note: &Option<String>,
    cols: usize,
    no_color: bool,
) -> Result<()> {
    // Footer note (errors, transient messages) is shown on the right
    // half when present.
    let prompt = composer.mode.prompt();
    let prompt_style = match composer.mode {
        Mode::Ask => Style::Magenta,
        Mode::Code => Style::Yellow,
    };
    let mut line = Line::default();
    line.push(Span::styled(prompt_style, prompt));
    line.push(Span::plain(composer.buffer.clone()));

    // While typing a slash command, show matching commands as a dim hint
    // on the right (display-only). It takes precedence over the footer note
    // since the user is mid-command.
    let suggestions = crate::tui::input::slash_suggestions(&composer.buffer);
    if !suggestions.is_empty() {
        let hint = suggestions
            .iter()
            .map(|c| format!("/{c}"))
            .collect::<Vec<_>>()
            .join("  ");
        let used = line.width();
        let hint_w = hint.chars().count() + 3;
        if cols > used + hint_w + 4 {
            let pad = cols.saturating_sub(used + hint_w);
            line.push(Span::plain(" ".repeat(pad)));
            line.push(Span::styled(Style::Dim, format!(" · {hint}")));
        }
    } else if let Some(note) = footer_note {
        // pad to right side
        let used = line.width();
        let note_w = note.chars().count() + 3; // " · "
        if cols > used + note_w + 4 {
            let pad = cols.saturating_sub(used + note_w);
            line.push(Span::plain(" ".repeat(pad)));
            line.push(Span::styled(Style::Red, format!(" · {note}")));
        }
    }
    paint_line(out, &line, cols, no_color)
}

fn take_chars(s: &str, max: usize) -> String {
    s.chars().take(max).collect()
}

fn style_to_color(style: Style) -> Color {
    match style {
        Style::Default => Color::Reset,
        Style::Dim => Color::DarkGrey,
        // Use the *normal* ANSI slots (crossterm's `Dark*` variants = slots
        // 1-6), not the bright ones (`Red`/`Green`/… = slots 9-14). Solarized
        // repurposes the bright slots as monotone greys, which washed every
        // accent out to "just text".
        Style::Red => Color::DarkRed,
        Style::Yellow => Color::DarkYellow,
        Style::Green => Color::DarkGreen,
        Style::Cyan => Color::DarkCyan,
        Style::Magenta => Color::DarkMagenta,
    }
}

/// Compose the transcript: rendered journal entries + live placeholders
/// (streaming agent text, running cells with live stdout/stderr).
///
/// Each entry becomes a "block". Multi-line blocks get a dim `│ ` gutter
/// on their continuation lines so the block reads as a unit; one-liners
/// stay bare. Blocks are separated by one blank line. Body lines are
/// soft-wrapped first and the gutter is applied to every resulting row, so
/// the bar stays unbroken even when text wraps.
fn build_transcript(app: &App, cols: usize) -> Vec<Line> {
    use crate::fs::journal::EntryKind;
    let mut blocks: Vec<Vec<Line>> = Vec::new();

    // Cells that have a terminal entry (exec/aborted). Their
    // `CellStarted` header is superseded by the final card and must not
    // render on its own.
    let finalized: std::collections::HashSet<&str> = app
        .entries
        .iter()
        .filter_map(|e| match &e.kind {
            EntryKind::CellExec { cell_id, .. } | EntryKind::CellAborted { cell_id, .. } => {
                Some(cell_id.as_str())
            }
            _ => None,
        })
        .collect();

    for entry in &app.entries {
        if let EntryKind::CellStarted { cell_id, .. } = &entry.kind {
            // Suppress the started-header when:
            //  - the cell is currently streaming (re-rendered live below), or
            //  - the cell has already finished (the exec/aborted card supersedes it).
            if app.running_cells.iter().any(|c| c == cell_id)
                || finalized.contains(cell_id.as_str())
            {
                continue;
            }
        }
        blocks.push(render::format_entry(entry, &app.expanded));
    }

    // Live cell card(s).
    for cell_id in &app.running_cells {
        let code = app
            .entries
            .iter()
            .find_map(|e| match &e.kind {
                crate::fs::journal::EntryKind::CellStarted {
                    cell_id: cid, code, ..
                } if cid == cell_id => Some(code.clone()),
                _ => None,
            })
            .unwrap_or_default();
        let stdout = app.cell_stdout.get(cell_id).cloned().unwrap_or_default();
        let stderr = app.cell_stderr.get(cell_id).cloned().unwrap_or_default();
        blocks.push(render::streaming_cell_lines(
            cell_id, &code, &stdout, &stderr,
        ));
    }

    // Streaming agent placeholder (replaced on `agent_text` arrival).
    if let Some(text) = &app.streaming_agent {
        blocks.push(render::streaming_lines(text));
    }

    // Fresh, settled session with nothing to show: a quiet hint.
    if blocks.is_empty() && !app.replaying {
        blocks.push(vec![Line::from_styled(
            Style::Dim,
            "new session — type a prompt · /sessions to switch · /help".to_string(),
        )]);
    }

    assemble_blocks(blocks, cols)
}

/// Apply wrapping + gutters + blank-line separators to a list of blocks.
///
/// The header (first line) of a multi-line block stays bare; every body row
/// is wrapped narrow and then gets the `│ ` gutter, so the bar runs unbroken
/// down all wrapped rows. One-liner blocks pass through bare.
fn assemble_blocks(blocks: Vec<Vec<Line>>, cols: usize) -> Vec<Line> {
    let mut out: Vec<Line> = Vec::new();
    let last = blocks.len().saturating_sub(1);
    let body_cols = cols.saturating_sub(2); // room for the "│ " prefix
    for (i, block) in blocks.into_iter().enumerate() {
        let is_multi = block.len() > 1;
        for (j, line) in block.into_iter().enumerate() {
            if j == 0 || !is_multi {
                // Header (or a one-liner block): bare, wrapped at full width.
                out.extend(wrap(line, cols));
            } else {
                // Continuation: wrap narrow, then bar EVERY wrapped row so the
                // vertical line stays unbroken when text wraps.
                for w in wrap(line, body_cols) {
                    out.push(with_gutter(w));
                }
            }
        }
        // Blank line between blocks, but not after the final one (so the
        // transcript tail hugs the input separator).
        if i != last {
            out.push(Line::default());
        }
    }
    out
}

/// Prefix one already-wrapped row with the dim `│ ` gutter.
fn with_gutter(mut line: Line) -> Line {
    let mut spans = Vec::with_capacity(line.spans.len() + 1);
    spans.push(Span::styled(Style::Dim, "│ ".to_string()));
    spans.append(&mut line.spans);
    Line { spans }
}

/// Soft-wrap a single logical line at `cols`, breaking on word boundaries
/// where possible. Whitespace runs are the break candidates; a word longer
/// than `cols` falls back to hard char-break so we never loop forever on a
/// giant URL or token. Span style/bold are preserved on each emitted chunk.
fn wrap(line: Line, cols: usize) -> Vec<Line> {
    if cols == 0 {
        return vec![line];
    }
    if line.width() <= cols {
        return vec![line];
    }
    let mut out: Vec<Line> = Vec::new();
    let mut cur = Line::default();
    let mut cur_w = 0usize;

    for span in line.spans {
        let style = span.style;
        let bold = span.bold;
        let chars: Vec<char> = span.text.chars().collect();
        let mut i = 0;
        while i < chars.len() {
            let start = i;
            let is_space = chars[i].is_whitespace();
            while i < chars.len() && chars[i].is_whitespace() == is_space {
                i += 1;
            }
            let tok_w = i - start;
            let tok: String = chars[start..i].iter().collect();

            if is_space {
                if cur_w == 0 {
                    // Skip leading whitespace on a fresh line.
                    continue;
                }
                if cur_w + tok_w <= cols {
                    cur.spans.push(Span {
                        style,
                        bold,
                        text: tok,
                    });
                    cur_w += tok_w;
                } else {
                    // Wrap at this space; drop it.
                    out.push(std::mem::take(&mut cur));
                    cur_w = 0;
                }
                continue;
            }

            if tok_w > cols {
                // Oversized word: hard-break across rows.
                let mut j = 0;
                while j < tok_w {
                    if cur_w == cols {
                        out.push(std::mem::take(&mut cur));
                        cur_w = 0;
                    }
                    let room = cols - cur_w;
                    let take = room.min(tok_w - j);
                    let chunk: String = chars[start + j..start + j + take].iter().collect();
                    cur.spans.push(Span {
                        style,
                        bold,
                        text: chunk,
                    });
                    cur_w += take;
                    j += take;
                }
                continue;
            }

            if cur_w + tok_w > cols {
                out.push(std::mem::take(&mut cur));
                cur_w = 0;
            }
            cur.spans.push(Span {
                style,
                bold,
                text: tok,
            });
            cur_w += tok_w;
        }
    }
    if !cur.spans.is_empty() {
        out.push(cur);
    }
    if out.is_empty() {
        out.push(Line::default());
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn line(s: &str) -> Line {
        Line::from_plain(s)
    }

    #[test]
    fn colored_bold_span_is_not_brightened() {
        // A colored + bold span must NOT emit the bold SGR (\x1b[1m), since
        // bold brightens to Solarized's monotone slots. It must still emit
        // the cyan foreground code.
        let l = Line {
            spans: vec![Span::styled_bold(Style::Cyan, "x")],
        };
        let mut out: Vec<u8> = Vec::new();
        paint_line(&mut out, &l, 80, false).unwrap();
        let s = String::from_utf8(out).unwrap();
        assert!(
            !s.contains("\x1b[1m"),
            "colored span should not be bold: {s:?}"
        );
        // DarkCyan = normal ANSI slot 6 (not bright slot 14).
        assert!(s.contains("\x1b[38;5;6m"), "missing dark-cyan fg: {s:?}");
    }

    #[test]
    fn uncolored_bold_span_stays_bold() {
        // Bold with the default color is pure weight emphasis (no palette
        // collision), so it should still emit the bold SGR.
        let l = Line {
            spans: vec![Span::styled_bold(Style::Default, "x")],
        };
        let mut out: Vec<u8> = Vec::new();
        paint_line(&mut out, &l, 80, false).unwrap();
        let s = String::from_utf8(out).unwrap();
        assert!(
            s.contains("\x1b[1m"),
            "default bold span should emit bold: {s:?}"
        );
    }

    #[test]
    fn wrap_short_line_passes_through() {
        assert_eq!(wrap(line("hi"), 80).len(), 1);
    }

    #[test]
    fn wrap_long_line_splits() {
        let l = line(&"x".repeat(120));
        let wrapped = wrap(l, 40);
        assert_eq!(wrapped.len(), 3);
        for w in &wrapped {
            assert!(w.width() <= 40);
        }
    }

    #[test]
    fn wrap_breaks_on_word_boundaries() {
        // "foo bar baz" at width 5 should wrap at spaces, not mid-word.
        let wrapped = wrap(line("foo bar baz"), 5);
        let texts: Vec<String> = wrapped.iter().map(|l| l.plain_text()).collect();
        for t in &texts {
            assert!(t.chars().count() <= 5, "line too wide: {t:?}");
            assert!(!t.starts_with(' '), "leading space: {t:?}");
        }
        // No word should be split.
        let joined = texts.join(" ");
        assert!(joined.contains("foo"));
        assert!(joined.contains("bar"));
        assert!(joined.contains("baz"));
        assert!(!texts.iter().any(|t| t.contains("fo") && !t.contains("foo")));
    }

    #[test]
    fn wrap_oversize_token_hard_breaks() {
        // A single token longer than the column width must still split.
        let wrapped = wrap(line("verylongword"), 4);
        assert!(wrapped.len() >= 3);
        for w in &wrapped {
            assert!(w.width() <= 4);
        }
        let joined: String = wrapped
            .iter()
            .map(|l| l.plain_text())
            .collect::<Vec<_>>()
            .join("");
        assert_eq!(joined, "verylongword");
    }

    #[test]
    fn wrap_never_exceeds_width() {
        for w in 1..=64 {
            let l = line(&"abcdefghij".repeat(20));
            for piece in wrap(l, w) {
                assert!(piece.width() <= w, "width {} > {w}", piece.width());
            }
        }
    }

    #[test]
    fn one_liner_block_stays_bare() {
        let out = assemble_blocks(vec![vec![line("just one")]], 80);
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].plain_text(), "just one");
        assert!(!out[0].plain_text().contains('│'));
    }

    #[test]
    fn continuation_lines_get_bars() {
        let block = vec![line("header"), line("body1"), line("body2")];
        let out = assemble_blocks(vec![block], 80);
        assert_eq!(out.len(), 3);
        assert_eq!(out[0].plain_text(), "header"); // header bare
        assert!(out[1].plain_text().starts_with("│ "));
        assert!(out[2].plain_text().starts_with("│ "));
    }

    #[test]
    fn wrapped_continuation_keeps_bar() {
        // A continuation line long enough to wrap must carry the gutter on
        // EVERY wrapped row, not just the first — otherwise the vertical
        // line breaks where text wraps.
        let body = "word ".repeat(20); // ~100 cols of text
        let block = vec![line("header"), line(body.trim())];
        let out = assemble_blocks(vec![block], 20);
        // Header bare, then ≥2 wrapped body rows, all barred.
        assert_eq!(out[0].plain_text(), "header");
        let body_rows = &out[1..];
        assert!(body_rows.len() >= 2, "expected wrapping: {body_rows:?}");
        for row in body_rows {
            assert!(
                row.plain_text().starts_with("│ "),
                "wrapped row lost its bar: {:?}",
                row.plain_text()
            );
        }
    }

    #[test]
    fn assemble_inserts_blank_line_between_blocks_not_after_last() {
        let blocks = vec![vec![line("a")], vec![line("b")]];
        let out = assemble_blocks(blocks, 80);
        // a, <blank>, b  — no trailing blank
        assert_eq!(out.len(), 3);
        assert_eq!(out[0].plain_text(), "a");
        assert_eq!(out[1].plain_text(), "");
        assert_eq!(out[2].plain_text(), "b");
    }

    #[test]
    fn finished_cell_does_not_duplicate_started_header() {
        use crate::fs::journal::{CellEnvelope, CellStatus, Entry, EntryKind};
        use crate::transport::proto::Event;
        use crate::tui::state::{apply_event, App};

        let mut app = App::default();
        // Cell starts…
        apply_event(
            &mut app,
            &Event::JournalEntry {
                entry: Box::new(
                    Entry::new(EntryKind::CellStarted {
                        cell_id: "c1".into(),
                        language: "python".into(),
                        code: "import pandas as pd".into(),
                    })
                    .unwrap(),
                ),
            },
        );
        // …then finishes.
        apply_event(
            &mut app,
            &Event::JournalEntry {
                entry: Box::new(
                    Entry::new(EntryKind::CellExec {
                        cell_id: "c1".into(),
                        language: "python".into(),
                        code: "import pandas as pd".into(),
                        envelope: Box::new(CellEnvelope {
                            status: CellStatus::Ok,
                            stdout: String::new(),
                            stderr: String::new(),
                            duration_ms: Some(881),
                            result: None,
                            introspection: None,
                            displays: Vec::new(),
                        }),
                    })
                    .unwrap(),
                ),
            },
        );

        let lines = build_transcript(&app, 120);
        let joined: String = lines
            .iter()
            .map(|l| l.plain_text())
            .collect::<Vec<_>>()
            .join("\n");
        // Exactly one cell header, and it's the finished (ok) one.
        let headers = joined.matches("[cell ").count();
        assert_eq!(headers, 1, "transcript:\n{joined}");
        assert!(joined.contains("ok"), "transcript:\n{joined}");
        assert!(!joined.contains("· running]"), "transcript:\n{joined}");
    }
}
