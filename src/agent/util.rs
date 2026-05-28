//! Small shared helpers for the agent tool modules.

use time::OffsetDateTime;

use crate::agent::tools::ToolError;

/// Current UTC time as an RFC 3339 string, or `"?"` if formatting fails
/// (which it never should for a valid `OffsetDateTime`).
pub fn rfc3339_now() -> String {
    OffsetDateTime::now_utc()
        .format(&time::format_description::well_known::Rfc3339)
        .unwrap_or_else(|_| "?".into())
}

/// Pull a required `Option<T>` field out of a tool input, returning a
/// well-shaped `ToolError::BadInput` if it's missing. `prefix` is the tool
/// name (e.g. `"plan"` / `"backlog"`) used in the message.
pub fn req<T>(field: Option<T>, prefix: &str, op: &str, name: &str) -> Result<T, ToolError> {
    field.ok_or_else(|| ToolError::BadInput {
        message: format!("{prefix}.{op}: `{name}` is required"),
    })
}
