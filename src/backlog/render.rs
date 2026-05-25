//! Deterministic markdown writer for `backlog.md`.

use crate::backlog::types::{Backlog, BacklogItem};

pub fn render(backlog: &Backlog) -> String {
    let mut out = String::new();
    out.push_str("# Backlog\n\n");

    out.push_str("## Open\n");
    let open: Vec<&BacklogItem> = backlog.open().collect();
    if open.is_empty() {
        out.push('\n');
    } else {
        for item in open {
            out.push('\n');
            render_item(item, &mut out);
        }
    }

    let dropped: Vec<&BacklogItem> = backlog.dropped().collect();
    if !dropped.is_empty() {
        out.push_str("\n## Dropped\n");
        for item in dropped {
            out.push('\n');
            render_item(item, &mut out);
        }
    }

    out
}

fn render_item(item: &BacklogItem, out: &mut String) {
    out.push_str(&format!("- {}: {}\n", item.id, item.item));
    if !item.source.is_empty() {
        out.push_str(&format!("  - source: {}\n", item.source));
    }
    if !item.added.is_empty() {
        out.push_str(&format!("  - added: {}\n", item.added));
    }
    if !item.dropped.is_empty() {
        out.push_str(&format!("  - dropped: {}\n", item.dropped));
    }
    if !item.reason.is_empty() {
        out.push_str(&format!("  - reason: {}\n", item.reason));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backlog::parse::parse;

    #[test]
    fn round_trips_canonical_backlog() {
        let backlog = Backlog {
            items: vec![
                BacklogItem {
                    id: "B1".into(),
                    item: "log-transform target".into(),
                    source: "diagnostic from 02_baseline".into(),
                    added: "2026-05-25T13:00:00Z".into(),
                    dropped: String::new(),
                    reason: String::new(),
                },
                BacklogItem {
                    id: "B2".into(),
                    item: "try XGBoost".into(),
                    source: "user suggestion".into(),
                    added: "2026-05-25T14:00:00Z".into(),
                    dropped: "2026-05-26T10:00:00Z".into(),
                    reason: "superseded".into(),
                },
            ],
        };
        let md = render(&backlog);
        let res = parse(&md);
        assert!(res.warnings.is_empty(), "warnings: {:?}", res.warnings);
        assert_eq!(res.backlog, backlog);
    }

    #[test]
    fn empty_backlog_renders_without_panic() {
        let md = render(&Backlog::default());
        assert!(md.contains("# Backlog"));
        assert!(md.contains("## Open"));
    }
}
