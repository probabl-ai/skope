//! Lenient SKILL.md parser.
//!
//! Splits the file on the leading `---` fence; the frontmatter is YAML
//! (`name`, `description`, optional `allowed-tools`). Mirrors the
//! lenient pattern of `plans::parse` and `backlog::parse`: malformed
//! input warns and degrades instead of panicking.

use serde::Deserialize;

use crate::skills::types::SkillWarning;

#[derive(Debug, Default)]
pub struct ParsedFrontmatter {
    pub name: String,
    pub description: String,
    pub allowed_tools: Vec<String>,
}

pub struct ParseResult {
    pub frontmatter: ParsedFrontmatter,
    pub body: String,
    pub warnings: Vec<SkillWarning>,
}

#[derive(Debug, Default, Deserialize)]
struct RawFrontmatter {
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    description: Option<String>,
    #[serde(default, rename = "allowed-tools")]
    allowed_tools: Option<serde_yaml::Value>,
}

/// Parse a SKILL.md source. `scope` is used to label warnings (typically
/// a path or skill name).
pub fn parse(src: &str, scope: &str) -> ParseResult {
    let mut warnings = Vec::new();

    let (fm_text, body) = split_frontmatter(src);
    let body = body.trim_start_matches('\n').to_string();

    if fm_text.is_empty() {
        warnings.push(SkillWarning::new(
            format!("frontmatter:{scope}"),
            "no `---` fenced frontmatter; skill will be skipped",
        ));
        return ParseResult {
            frontmatter: ParsedFrontmatter::default(),
            body,
            warnings,
        };
    }

    let raw: RawFrontmatter = match serde_yaml::from_str(fm_text) {
        Ok(r) => r,
        Err(e) => {
            warnings.push(SkillWarning::new(
                format!("frontmatter:{scope}"),
                format!("malformed YAML: {e}"),
            ));
            return ParseResult {
                frontmatter: ParsedFrontmatter::default(),
                body,
                warnings,
            };
        }
    };

    let name = raw.name.unwrap_or_default().trim().to_string();
    let description = raw.description.unwrap_or_default().trim().to_string();
    let allowed_tools = match raw.allowed_tools {
        None => Vec::new(),
        Some(serde_yaml::Value::Sequence(seq)) => seq
            .into_iter()
            .filter_map(|v| match v {
                serde_yaml::Value::String(s) => Some(s),
                _ => None,
            })
            .collect(),
        Some(serde_yaml::Value::String(s)) => s
            .split(',')
            .map(|t| t.trim().to_string())
            .filter(|t| !t.is_empty())
            .collect(),
        Some(_) => {
            warnings.push(SkillWarning::new(
                format!("frontmatter:{scope}"),
                "`allowed-tools` must be a list or comma-separated string; ignored",
            ));
            Vec::new()
        }
    };

    if name.is_empty() {
        warnings.push(SkillWarning::new(
            format!("frontmatter:{scope}"),
            "missing `name`; skill will be skipped",
        ));
    }
    if description.is_empty() {
        warnings.push(SkillWarning::new(
            format!("frontmatter:{scope}"),
            "missing `description`; tier-1 listing will be empty",
        ));
    }

    ParseResult {
        frontmatter: ParsedFrontmatter {
            name,
            description,
            allowed_tools,
        },
        body,
        warnings,
    }
}

/// Split a `---`-fenced YAML frontmatter from the markdown body.
/// Returns `(frontmatter_text, body)`. Either may be empty.
fn split_frontmatter(src: &str) -> (&str, &str) {
    let stripped = src.strip_prefix('\u{feff}').unwrap_or(src);
    let after_fence = match stripped.strip_prefix("---\n") {
        Some(s) => s,
        None => return ("", src),
    };
    // Locate the closing fence — a `---` on its own line.
    let mut search = 0usize;
    while let Some(rel) = after_fence[search..].find("\n---") {
        let abs = search + rel + 1; // start of "---"
                                    // Accept if the closing fence is followed by EOL or EOF.
        let tail_start = abs + 3;
        let tail = &after_fence[tail_start..];
        if tail.is_empty() || tail.starts_with('\n') {
            let fm = &after_fence[..abs - 1]; // exclude the preceding newline
                                              // body begins after the closing fence + its newline (if any)
            let body = if let Some(rest) = tail.strip_prefix('\n') {
                rest
            } else {
                tail
            };
            return (fm, body);
        }
        search = abs + 3;
    }
    ("", src)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_canonical_frontmatter() {
        let src = "---\nname: audit-data\ndescription: Audit a dataset.\nallowed-tools: [read, cell_run]\n---\n\n# audit-data\n\nbody\n";
        let res = parse(src, "test");
        assert!(res.warnings.is_empty(), "warnings: {:?}", res.warnings);
        assert_eq!(res.frontmatter.name, "audit-data");
        assert_eq!(res.frontmatter.description, "Audit a dataset.");
        assert_eq!(res.frontmatter.allowed_tools, vec!["read", "cell_run"]);
        assert!(res.body.starts_with("# audit-data"));
    }

    #[test]
    fn parses_multiline_description() {
        let src = "---\nname: x\ndescription: |\n  line one\n  line two\n---\nbody\n";
        let res = parse(src, "test");
        assert!(res.warnings.is_empty(), "warnings: {:?}", res.warnings);
        assert!(res.frontmatter.description.contains("line one"));
        assert!(res.frontmatter.description.contains("line two"));
    }

    #[test]
    fn missing_fence_warns() {
        let src = "no frontmatter here\nbody\n";
        let res = parse(src, "test");
        assert!(res.warnings.iter().any(|w| w.message.contains("no `---`")));
        assert!(res.frontmatter.name.is_empty());
    }

    #[test]
    fn malformed_yaml_warns() {
        let src = "---\nname: x\n  bad: : :\n---\nbody\n";
        let res = parse(src, "test");
        assert!(res
            .warnings
            .iter()
            .any(|w| w.message.contains("malformed YAML")));
    }

    #[test]
    fn missing_name_warns() {
        let src = "---\ndescription: only desc\n---\nbody\n";
        let res = parse(src, "test");
        assert!(res
            .warnings
            .iter()
            .any(|w| w.message.contains("missing `name`")));
    }

    #[test]
    fn missing_description_warns_but_keeps_name() {
        let src = "---\nname: x\n---\nbody\n";
        let res = parse(src, "test");
        assert_eq!(res.frontmatter.name, "x");
        assert!(res
            .warnings
            .iter()
            .any(|w| w.message.contains("missing `description`")));
    }

    #[test]
    fn extra_unknown_keys_are_ignored() {
        let src = "---\nname: x\ndescription: d\nfuture-key: whatever\n---\nbody\n";
        let res = parse(src, "test");
        assert!(res.warnings.is_empty(), "warnings: {:?}", res.warnings);
        assert_eq!(res.frontmatter.name, "x");
    }

    #[test]
    fn allowed_tools_comma_string() {
        let src = "---\nname: x\ndescription: d\nallowed-tools: read, cell_run, glob\n---\nbody\n";
        let res = parse(src, "test");
        assert_eq!(
            res.frontmatter.allowed_tools,
            vec!["read", "cell_run", "glob"]
        );
    }

    #[test]
    fn body_starts_after_closing_fence() {
        let src = "---\nname: x\ndescription: d\n---\n# heading\n\ncontent\n";
        let res = parse(src, "test");
        assert!(res.body.starts_with("# heading"));
    }
}
