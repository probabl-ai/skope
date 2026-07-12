//! Lenient SKILL.md parser.
//!
//! Splits the file on the leading `---` fence; the frontmatter is YAML
//! per the agentskills.io specification (required `name`,
//! `description`; optional `license`, `compatibility`, `metadata`,
//! `allowed-tools`). Mirrors the lenient pattern of `plans::parse` and
//! `backlog::parse`: malformed input warns and degrades instead of
//! panicking. `name` is the only field that gates discovery — every
//! other validation failure surfaces as a warning but keeps the skill
//! usable.

use std::collections::BTreeMap;

use serde::Deserialize;

use crate::skills::types::SkillWarning;

const NAME_MAX: usize = 64;
const DESCRIPTION_MAX: usize = 1024;
const COMPATIBILITY_MAX: usize = 500;

#[derive(Debug, Default)]
pub struct ParsedFrontmatter {
    pub name: String,
    pub description: String,
    pub license: Option<String>,
    pub compatibility: Option<String>,
    pub metadata: BTreeMap<String, String>,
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
    #[serde(default)]
    license: Option<String>,
    #[serde(default)]
    compatibility: Option<String>,
    #[serde(default)]
    metadata: Option<serde_yaml::Value>,
    #[serde(default, rename = "allowed-tools")]
    allowed_tools: Option<serde_yaml::Value>,
}

/// Parse a SKILL.md source. `scope` is used to label warnings (typically
/// a path or skill name).
pub fn parse(src: &str, scope: &str) -> ParseResult {
    let mut warnings = Vec::new();
    let warn = |warnings: &mut Vec<SkillWarning>, msg: String| {
        warnings.push(SkillWarning::new(format!("frontmatter:{scope}"), msg));
    };

    let (fm_text, body) = split_frontmatter(src);
    let body = body.trim_start_matches('\n').to_string();

    if fm_text.is_empty() {
        warn(
            &mut warnings,
            "no `---` fenced frontmatter; skill will be skipped".into(),
        );
        return ParseResult {
            frontmatter: ParsedFrontmatter::default(),
            body,
            warnings,
        };
    }

    let raw: RawFrontmatter = match serde_yaml::from_str(fm_text) {
        Ok(r) => r,
        Err(e) => {
            warn(&mut warnings, format!("malformed YAML: {e}"));
            return ParseResult {
                frontmatter: ParsedFrontmatter::default(),
                body,
                warnings,
            };
        }
    };

    // --- name (required, hard gate) -----------------------------------
    let name = raw.name.unwrap_or_default().trim().to_string();
    if name.is_empty() {
        warn(
            &mut warnings,
            "missing `name`; skill will be skipped".into(),
        );
    } else if let Some(msg) = validate_name(&name) {
        warn(&mut warnings, format!("{msg}; skill will be skipped"));
        return ParseResult {
            frontmatter: ParsedFrontmatter {
                name: String::new(),
                ..Default::default()
            },
            body,
            warnings,
        };
    }

    // --- description (required, soft gate) ----------------------------
    let mut description = raw.description.unwrap_or_default().trim().to_string();
    if description.is_empty() {
        warn(
            &mut warnings,
            "missing `description`; tier-1 listing will be empty".into(),
        );
    } else if description.chars().count() > DESCRIPTION_MAX {
        warn(
            &mut warnings,
            format!(
                "`description` exceeds {DESCRIPTION_MAX} chars (spec max); truncating for tier-1 listing"
            ),
        );
        let truncated: String = description.chars().take(DESCRIPTION_MAX).collect();
        description = truncated;
    }

    // --- license (optional) -------------------------------------------
    let license = raw
        .license
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());

    // --- compatibility (optional, length-bounded) ---------------------
    let compatibility = match raw.compatibility {
        Some(s) if !s.trim().is_empty() => {
            let s = s.trim().to_string();
            if s.chars().count() > COMPATIBILITY_MAX {
                warn(
                    &mut warnings,
                    format!(
                        "`compatibility` exceeds {COMPATIBILITY_MAX} chars (spec max); ignored"
                    ),
                );
                None
            } else {
                Some(s)
            }
        }
        _ => None,
    };

    // --- metadata (optional, string→string map) -----------------------
    let metadata = match raw.metadata {
        None | Some(serde_yaml::Value::Null) => BTreeMap::new(),
        Some(serde_yaml::Value::Mapping(m)) => parse_metadata(m, &mut warnings, scope),
        Some(_) => {
            warn(
                &mut warnings,
                "`metadata` must be a mapping; ignored".into(),
            );
            BTreeMap::new()
        }
    };

    // --- allowed-tools (optional) -------------------------------------
    let allowed_tools = parse_allowed_tools(raw.allowed_tools, &mut warnings, scope);

    ParseResult {
        frontmatter: ParsedFrontmatter {
            name,
            description,
            license,
            compatibility,
            metadata,
            allowed_tools,
        },
        body,
        warnings,
    }
}

/// Validate the `name` field per agentskills.io spec.
/// Returns `Some(reason)` on failure, `None` if valid.
fn validate_name(name: &str) -> Option<String> {
    if name.chars().count() > NAME_MAX {
        return Some(format!("name `{name}` exceeds {NAME_MAX} chars (spec max)"));
    }
    if name.starts_with('-') || name.ends_with('-') {
        return Some(format!("name `{name}` must not start or end with a hyphen"));
    }
    let mut prev_hyphen = false;
    for c in name.chars() {
        match c {
            'a'..='z' | '0'..='9' => prev_hyphen = false,
            '-' => {
                if prev_hyphen {
                    return Some(format!(
                        "name `{name}` must not contain consecutive hyphens"
                    ));
                }
                prev_hyphen = true;
            }
            _ => {
                return Some(format!(
                    "name `{name}` may only contain lowercase a-z, 0-9, and hyphens"
                ));
            }
        }
    }
    None
}

fn parse_metadata(
    map: serde_yaml::Mapping,
    warnings: &mut Vec<SkillWarning>,
    scope: &str,
) -> BTreeMap<String, String> {
    let mut out = BTreeMap::new();
    for (k, v) in map {
        let key = match k {
            serde_yaml::Value::String(s) => s,
            other => {
                warnings.push(SkillWarning::new(
                    format!("frontmatter:{scope}"),
                    format!("metadata key {other:?} is not a string; ignored"),
                ));
                continue;
            }
        };
        let value = match v {
            serde_yaml::Value::String(s) => s,
            serde_yaml::Value::Bool(b) => b.to_string(),
            serde_yaml::Value::Number(n) => n.to_string(),
            serde_yaml::Value::Null => String::new(),
            other => {
                warnings.push(SkillWarning::new(
                    format!("frontmatter:{scope}"),
                    format!("metadata value for `{key}` is not scalar ({other:?}); ignored"),
                ));
                continue;
            }
        };
        out.insert(key, value);
    }
    out
}

/// Parse `allowed-tools`. Canonical form per spec is a space-separated
/// string (e.g. `Bash(git:*) Bash(jq:*) Read`). We also accept legacy
/// YAML-list and comma-separated string forms with a warning, since
/// pre-spec authored skills (including the bundled `example`) and the
/// wider ecosystem still use them.
fn parse_allowed_tools(
    raw: Option<serde_yaml::Value>,
    warnings: &mut Vec<SkillWarning>,
    scope: &str,
) -> Vec<String> {
    let warn = |warnings: &mut Vec<SkillWarning>, msg: String| {
        warnings.push(SkillWarning::new(format!("frontmatter:{scope}"), msg));
    };
    match raw {
        None | Some(serde_yaml::Value::Null) => Vec::new(),
        Some(serde_yaml::Value::String(s)) => {
            // Spec form: space-separated. If a comma is present, treat
            // as legacy comma-separated and warn — the user clearly
            // meant individual tools.
            if s.contains(',') {
                warn(
                    warnings,
                    "`allowed-tools` is comma-separated; spec form is a space-separated string"
                        .into(),
                );
                s.split(',')
                    .map(|t| t.trim().to_string())
                    .filter(|t| !t.is_empty())
                    .collect()
            } else {
                s.split_whitespace().map(|t| t.to_string()).collect()
            }
        }
        Some(serde_yaml::Value::Sequence(seq)) => {
            warn(
                warnings,
                "`allowed-tools` is a YAML list; spec form is a space-separated string".into(),
            );
            seq.into_iter()
                .filter_map(|v| match v {
                    serde_yaml::Value::String(s) => Some(s),
                    _ => None,
                })
                .collect()
        }
        Some(_) => {
            warn(
                warnings,
                "`allowed-tools` must be a space-separated string; ignored".into(),
            );
            Vec::new()
        }
    }
}

/// Split a `---`-fenced YAML frontmatter from the markdown body.
/// Returns `(frontmatter_text, body)`. Either may be empty.
fn split_frontmatter(src: &str) -> (&str, &str) {
    let stripped = src.strip_prefix('\u{feff}').unwrap_or(src);
    let after_fence = stripped
        .strip_prefix("---\n")
        .or_else(|| stripped.strip_prefix("---\r\n"));
    let Some(after_fence) = after_fence else {
        return ("", src);
    };
    let mut offset = 0;
    for line in after_fence.split_inclusive('\n') {
        if line.trim_end_matches(['\r', '\n']) == "---" {
            let fm = after_fence[..offset].trim_end_matches(['\r', '\n']);
            let body = &after_fence[offset + line.len()..];
            return (fm, body);
        }
        offset += line.len();
    }
    ("", src)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_canonical_frontmatter() {
        // Spec-canonical: name, description, allowed-tools as a
        // space-separated string.
        let src = "---\nname: audit-data\ndescription: Audit a dataset.\nallowed-tools: read cell_run\n---\n\n# audit-data\n\nbody\n";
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
    fn parses_crlf_frontmatter() {
        let src = "---\r\nname: x\r\ndescription: d\r\n---\r\nbody\r\n";
        let res = parse(src, "test");
        assert!(res.warnings.is_empty(), "warnings: {:?}", res.warnings);
        assert_eq!(res.frontmatter.name, "x");
        assert_eq!(res.body, "body\r\n");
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
    fn body_starts_after_closing_fence() {
        let src = "---\nname: x\ndescription: d\n---\n# heading\n\ncontent\n";
        let res = parse(src, "test");
        assert!(res.body.starts_with("# heading"));
    }

    // -- name validation (spec §SKILL.md format → `name`) --------------

    #[test]
    fn name_rejects_uppercase() {
        let src = "---\nname: Foo\ndescription: d\n---\nbody\n";
        let res = parse(src, "test");
        assert!(res.frontmatter.name.is_empty(), "expected skip");
        assert!(res
            .warnings
            .iter()
            .any(|w| w.message.contains("lowercase a-z")));
    }

    #[test]
    fn name_rejects_leading_hyphen() {
        let src = "---\nname: -foo\ndescription: d\n---\nbody\n";
        let res = parse(src, "test");
        assert!(res.frontmatter.name.is_empty());
        assert!(res
            .warnings
            .iter()
            .any(|w| w.message.contains("must not start or end with a hyphen")));
    }

    #[test]
    fn name_rejects_trailing_hyphen() {
        let src = "---\nname: foo-\ndescription: d\n---\nbody\n";
        let res = parse(src, "test");
        assert!(res.frontmatter.name.is_empty());
        assert!(res
            .warnings
            .iter()
            .any(|w| w.message.contains("must not start or end with a hyphen")));
    }

    #[test]
    fn name_rejects_consecutive_hyphens() {
        let src = "---\nname: foo--bar\ndescription: d\n---\nbody\n";
        let res = parse(src, "test");
        assert!(res.frontmatter.name.is_empty());
        assert!(res
            .warnings
            .iter()
            .any(|w| w.message.contains("consecutive hyphens")));
    }

    #[test]
    fn name_rejects_over_64_chars() {
        let too_long = "a".repeat(65);
        let src = format!("---\nname: {too_long}\ndescription: d\n---\nbody\n");
        let res = parse(&src, "test");
        assert!(res.frontmatter.name.is_empty());
        assert!(res.warnings.iter().any(|w| w.message.contains("64 chars")));
    }

    #[test]
    fn name_accepts_64_chars() {
        let edge = "a".repeat(64);
        let src = format!("---\nname: {edge}\ndescription: d\n---\nbody\n");
        let res = parse(&src, "test");
        assert_eq!(res.frontmatter.name, edge);
    }

    // -- description validation (spec §SKILL.md format → `description`) -

    #[test]
    fn description_over_1024_chars_truncates_and_warns() {
        // Use ASCII so `chars().count()` and len() agree.
        let huge = "a".repeat(1500);
        let src = format!("---\nname: x\ndescription: {huge}\n---\nbody\n");
        let res = parse(&src, "test");
        // The skill is kept (name is fine); description was truncated.
        assert_eq!(res.frontmatter.name, "x");
        assert_eq!(res.frontmatter.description.chars().count(), 1024);
        assert!(res
            .warnings
            .iter()
            .any(|w| w.message.contains("1024") && w.message.contains("truncating")));
    }

    // -- license / compatibility / metadata round-trips ---------------

    #[test]
    fn license_round_trip() {
        let src = "---\nname: x\ndescription: d\nlicense: Apache-2.0\n---\nbody\n";
        let res = parse(src, "test");
        assert_eq!(res.frontmatter.license.as_deref(), Some("Apache-2.0"));
    }

    #[test]
    fn compatibility_round_trip_under_limit() {
        let src = "---\nname: x\ndescription: d\ncompatibility: Requires Python 3.14+ and uv\n---\nbody\n";
        let res = parse(src, "test");
        assert_eq!(
            res.frontmatter.compatibility.as_deref(),
            Some("Requires Python 3.14+ and uv")
        );
        assert!(res.warnings.is_empty(), "warnings: {:?}", res.warnings);
    }

    #[test]
    fn compatibility_over_500_chars_is_dropped_with_warning() {
        let huge = "x".repeat(501);
        let src = format!("---\nname: x\ndescription: d\ncompatibility: {huge}\n---\nbody\n");
        let res = parse(&src, "test");
        assert_eq!(res.frontmatter.compatibility, None);
        assert!(res.warnings.iter().any(|w| w.message.contains("500")));
    }

    #[test]
    fn metadata_round_trip_string_values() {
        let src = "---\nname: x\ndescription: d\nmetadata:\n  author: example-org\n  version: \"1.0\"\n---\nbody\n";
        let res = parse(src, "test");
        assert_eq!(
            res.frontmatter.metadata.get("author"),
            Some(&"example-org".to_string())
        );
        assert_eq!(
            res.frontmatter.metadata.get("version"),
            Some(&"1.0".to_string())
        );
        assert!(res.warnings.is_empty(), "warnings: {:?}", res.warnings);
    }

    #[test]
    fn metadata_coerces_numeric_and_bool_values() {
        let src = "---\nname: x\ndescription: d\nmetadata:\n  count: 3\n  beta: true\n---\nbody\n";
        let res = parse(src, "test");
        assert_eq!(
            res.frontmatter.metadata.get("count"),
            Some(&"3".to_string())
        );
        assert_eq!(
            res.frontmatter.metadata.get("beta"),
            Some(&"true".to_string())
        );
    }

    #[test]
    fn metadata_non_mapping_warns_and_keeps_skill() {
        let src = "---\nname: x\ndescription: d\nmetadata: not-a-map\n---\nbody\n";
        let res = parse(src, "test");
        assert_eq!(res.frontmatter.name, "x");
        assert!(res.frontmatter.metadata.is_empty());
        assert!(res
            .warnings
            .iter()
            .any(|w| w.message.contains("metadata") && w.message.contains("mapping")));
    }

    // -- allowed-tools parsing forms ----------------------------------

    #[test]
    fn allowed_tools_space_separated_string_no_warning() {
        let src = "---\nname: x\ndescription: d\nallowed-tools: read cell_run glob\n---\nbody\n";
        let res = parse(src, "test");
        assert_eq!(
            res.frontmatter.allowed_tools,
            vec!["read", "cell_run", "glob"]
        );
        assert!(res.warnings.is_empty(), "warnings: {:?}", res.warnings);
    }

    #[test]
    fn allowed_tools_legacy_yaml_list_accepted_with_warning() {
        let src = "---\nname: x\ndescription: d\nallowed-tools: [read, cell_run]\n---\nbody\n";
        let res = parse(src, "test");
        assert_eq!(res.frontmatter.allowed_tools, vec!["read", "cell_run"]);
        assert!(res.warnings.iter().any(|w| w.message.contains("YAML list")));
    }

    #[test]
    fn allowed_tools_legacy_comma_string_accepted_with_warning() {
        let src = "---\nname: x\ndescription: d\nallowed-tools: read, cell_run, glob\n---\nbody\n";
        let res = parse(src, "test");
        assert_eq!(
            res.frontmatter.allowed_tools,
            vec!["read", "cell_run", "glob"]
        );
        assert!(res
            .warnings
            .iter()
            .any(|w| w.message.contains("comma-separated")));
    }
}
