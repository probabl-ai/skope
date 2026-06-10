//! Lenient markdown parser for `backlog.md`.
//!
//! Two sections (`## Open`, `## Dropped`). Each item is a bullet
//! `- B<N>: <text>` followed by indented `- key: value` lines.
//! Unknown keys are silently passed through; missing required keys
//! surface a warning but don't fail.

use crate::backlog::types::{Backlog, BacklogItem, BacklogWarning};

pub struct ParseResult {
    pub backlog: Backlog,
    pub warnings: Vec<BacklogWarning>,
}

pub fn parse(src: &str) -> ParseResult {
    let mut warnings = Vec::new();
    let mut backlog = Backlog::default();

    let mut current_section: Option<Section> = None;
    let mut current_item: Option<ItemBuf> = None;

    for raw in src.lines() {
        let trimmed = raw.trim_start();
        if let Some(rest) = trimmed.strip_prefix("## ") {
            // Flush any in-flight item.
            if let Some(buf) = current_item.take() {
                push_item(&mut backlog, &mut warnings, buf);
            }
            current_section = match rest.trim().to_ascii_lowercase().as_str() {
                "open" => Some(Section::Open),
                "dropped" => Some(Section::Dropped),
                _ => None,
            };
            continue;
        }
        if trimmed.starts_with("# ") {
            // Top-level title; ignored.
            continue;
        }

        let Some(section) = current_section else {
            continue;
        };

        // New item: top-level bullet (no leading spaces in raw input).
        let is_top_bullet = raw.starts_with("- ");
        let is_sub_bullet =
            (raw.starts_with("  - ") || raw.starts_with("    - ")) && current_item.is_some();

        if is_top_bullet {
            if let Some(buf) = current_item.take() {
                push_item(&mut backlog, &mut warnings, buf);
            }
            let body = &raw[2..];
            let (id, item) = split_id(body);
            current_item = Some(ItemBuf {
                id,
                item,
                section,
                source: String::new(),
                added: String::new(),
                dropped: String::new(),
                reason: String::new(),
            });
        } else if is_sub_bullet {
            let Some(buf) = current_item.as_mut() else {
                continue;
            };
            let body = raw.trim_start().strip_prefix("- ").unwrap_or("");
            if let Some((k, v)) = body.split_once(':') {
                let k = k.trim().to_ascii_lowercase();
                let v = v.trim().to_string();
                match k.as_str() {
                    "source" => buf.source = v,
                    "added" => buf.added = v,
                    "dropped" => buf.dropped = v,
                    "reason" => buf.reason = v,
                    other => warnings.push(BacklogWarning::new(
                        format!("item:{}", buf.id),
                        format!("ignored unknown key `{other}`"),
                    )),
                }
            }
        }
    }

    if let Some(buf) = current_item {
        push_item(&mut backlog, &mut warnings, buf);
    }

    // Validate per-item invariants.
    for item in &backlog.items {
        if !item.is_open() && item.reason.is_empty() {
            warnings.push(BacklogWarning::new(
                format!("item:{}", item.id),
                "dropped item has no `reason:` line",
            ));
        }
    }

    ParseResult { backlog, warnings }
}

#[derive(Clone, Copy)]
enum Section {
    Open,
    Dropped,
}

struct ItemBuf {
    id: String,
    item: String,
    section: Section,
    source: String,
    added: String,
    dropped: String,
    reason: String,
}

/// Split "B1: idea text" into ("B1", "idea text"). Tolerant: if the
/// body doesn't start with B<N>, the id stays empty and the parser
/// surfaces a warning at push time.
fn split_id(body: &str) -> (String, String) {
    if let Some(after_b) = body.strip_prefix('B') {
        if let Some((num, tail)) = after_b.split_once(':') {
            if num.trim().chars().all(|c| c.is_ascii_digit()) && !num.trim().is_empty() {
                return (format!("B{}", num.trim()), tail.trim().to_string());
            }
        }
    }
    (String::new(), body.trim().to_string())
}

fn push_item(backlog: &mut Backlog, warnings: &mut Vec<BacklogWarning>, mut buf: ItemBuf) {
    if buf.id.is_empty() {
        let id = backlog.next_id();
        warnings.push(BacklogWarning::new(
            "item:?",
            format!("missing `B<N>:` prefix; auto-assigned `{id}`"),
        ));
        buf.id = id;
    } else if backlog.items.iter().any(|i| i.id == buf.id) {
        // Duplicate explicit id (hand-edited file, or a collision with
        // an earlier auto-assigned id). Reassign so `item_mut(id)`
        // lookups and drop-by-id stay unambiguous.
        let id = backlog.next_id();
        warnings.push(BacklogWarning::new(
            format!("item:{}", buf.id),
            format!("duplicate id `{}`; reassigned `{id}`", buf.id),
        ));
        buf.id = id;
    }
    if buf.item.is_empty() {
        warnings.push(BacklogWarning::new(
            format!("item:{}", buf.id),
            "empty item text; kept the row but content is missing",
        ));
    }
    // Items in the Dropped section must have a dropped timestamp; if
    // the parser sees none, synthesize an empty one (parser is lenient
    // but the item still serialises as "dropped" because of section).
    if matches!(buf.section, Section::Dropped) && buf.dropped.is_empty() {
        // Mark with a sentinel so is_open() returns false. Using "?"
        // keeps the file readable and matches the render placeholder.
        buf.dropped = "?".into();
    }
    backlog.items.push(BacklogItem {
        id: buf.id,
        item: buf.item,
        source: buf.source,
        added: buf.added,
        dropped: buf.dropped,
        reason: buf.reason,
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_canonical_backlog() {
        let src = r#"# Backlog

## Open

- B1: log-transform target
  - source: diagnostic from 02_baseline
  - added: 2026-05-25T13:00:00Z

- B3: grouped CV by passenger_id
  - source: methodology concern
  - added: 2026-05-26T09:00:00Z

## Dropped

- B2: try XGBoost
  - source: user suggestion
  - added: 2026-05-25T14:00:00Z
  - dropped: 2026-05-26T10:00:00Z
  - reason: superseded by HistGradientBoosting baseline
"#;
        let res = parse(src);
        assert!(res.warnings.is_empty(), "warnings: {:?}", res.warnings);
        assert_eq!(res.backlog.items.len(), 3);

        let open: Vec<_> = res.backlog.open().collect();
        assert_eq!(open.len(), 2);
        assert_eq!(open[0].id, "B1");
        assert_eq!(open[0].item, "log-transform target");
        assert_eq!(open[0].source, "diagnostic from 02_baseline");

        let dropped: Vec<_> = res.backlog.dropped().collect();
        assert_eq!(dropped.len(), 1);
        assert_eq!(dropped[0].id, "B2");
        assert_eq!(
            dropped[0].reason,
            "superseded by HistGradientBoosting baseline"
        );
    }

    #[test]
    fn warns_on_dropped_without_reason() {
        let src = r#"# Backlog
## Dropped
- B1: x
  - dropped: 2026-05-25T14:00:00Z
"#;
        let res = parse(src);
        assert!(res.warnings.iter().any(|w| w.message.contains("reason")));
    }

    #[test]
    fn duplicate_ids_are_reassigned_with_a_warning() {
        // Hand-edited file with B1 twice; lookups by id must stay
        // unambiguous, so the second one is reassigned.
        let src = r#"# Backlog
## Open
- B1: first
- B1: second
"#;
        let res = parse(src);
        assert_eq!(res.backlog.items.len(), 2);
        assert_eq!(res.backlog.items[0].id, "B1");
        assert_eq!(res.backlog.items[1].id, "B2");
        assert!(
            res.warnings.iter().any(|w| w.message.contains("duplicate")),
            "{:?}",
            res.warnings
        );
    }

    #[test]
    fn next_id_skips_used_across_sections() {
        let src = r#"# Backlog
## Open
- B1: a
## Dropped
- B3: c
  - dropped: 2026-05-25T14:00:00Z
  - reason: r
"#;
        let res = parse(src);
        assert_eq!(res.backlog.next_id(), "B4");
    }

    #[test]
    fn empty_file_is_handled() {
        let res = parse("");
        assert_eq!(res.backlog.items.len(), 0);
        assert!(res.warnings.is_empty());
    }

    #[test]
    fn parses_id_with_zero_padding() {
        let src = r#"# Backlog
## Open
- B07: padded
  - added: 2026-05-25T13:00:00Z
"#;
        let res = parse(src);
        assert_eq!(res.backlog.items.len(), 1);
        assert_eq!(res.backlog.items[0].id, "B07");
    }
}
