//! Tool definitions for `tools/list` and dispatch for `tools/call`.
//!
//! Four tools, four parameters, no tuning knobs. Every tool declares the
//! same `outputSchema` — the envelope — and returns it as `structuredContent`.
//! See `design/30-mcp-schema.md` § 3.

use anyhow::{bail, Context, Result};
use serde_json::{json, Value};

use super::bridge::Call;
use super::envelope::Envelope;

/// The `outputSchema` every tool shares: the envelope, derived from the type
/// that actually serializes it, so the two cannot drift.
pub fn output_schema() -> Value {
    crate::agent::tools::schema::<Envelope>()
}

/// The full set of tool definitions for `tools/list`.
pub fn definitions() -> Value {
    let out = output_schema();
    json!([
        {
            "name": "skope_start",
            "description": "Give skope work, in words. Call it again for each new \
    task. Waits until skope reaches its next checkpoint, so the reply is news: \
    state=gate (answer with skope_resolve), state=idle (finished — read \
    plan.steps[].result and summary), or state=running (25 minutes passed with no \
    checkpoint). Refuses while a run is in flight or a gate is pending.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "prompt": { "type": "string", "description": "What skope should do." }
                },
                "required": ["prompt"],
                "additionalProperties": false
            },
            "outputSchema": out,
        },
        {
            "name": "skope_status",
            "description": "Everything readable, right now: state, the pending gate, \
    what changed since your last envelope, and the plan with every step's status \
    and one-line result. After a run finishes this is the whole report — no log \
    fetch needed. Never blocks, never advances anything.",
            "inputSchema": {
                "type": "object", "properties": {}, "additionalProperties": false
            },
            "outputSchema": out,
        },
        {
            "name": "skope_resolve",
            "description": "Answer the pending gate, or the run stays parked. \
    approve continues (on a write gate it allows that tool and scope for the rest \
    of the session); deny refuses it; edit replaces plan.md and re-returns the same \
    gate. Waits to the next checkpoint, like skope_start.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "decision": { "type": "string", "enum": ["approve", "deny", "edit"] },
                    "plan": {
                        "type": "string",
                        "description": "Replacement plan.md text. Required when decision is edit."
                    }
                },
                "required": ["decision"],
                "additionalProperties": false
            },
            "outputSchema": out,
        },
        {
            "name": "skope_stop",
            "description": "Cancel the in-flight run, or one detached job by id. \
    Jobs keep running when a run is cancelled; cancelling a job leaves the run \
    alone.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "job": {
                        "type": "string",
                        "description": "Job id, e.g. j-01JC…. Omit to cancel the run."
                    }
                },
                "additionalProperties": false
            },
            "outputSchema": out,
        }
    ])
}

/// Dispatch one `tools/call`. `Err` reaches the host as an `isError` result,
/// which is what the model reads and recovers from.
pub async fn call(call: &Call, name: &str, args: &Value) -> Result<Envelope> {
    match name {
        "skope_start" => call.start(str_arg(args, "prompt")?).await,
        "skope_status" => call.status().await,
        "skope_resolve" => {
            let decision = str_arg(args, "decision")?;
            call.resolve(&decision, opt_str_arg(args, "plan")).await
        }
        "skope_stop" => call.stop(opt_str_arg(args, "job")).await,
        other => bail!("unknown tool `{other}`"),
    }
}

/// True for a name this server serves. Lets the stdio loop answer an unknown
/// tool with `-32602` instead of an `isError` result.
pub fn is_known(name: &str) -> bool {
    matches!(
        name,
        "skope_start" | "skope_status" | "skope_resolve" | "skope_stop"
    )
}

fn str_arg(args: &Value, key: &str) -> Result<String> {
    args.get(key)
        .and_then(Value::as_str)
        .map(str::to_string)
        .with_context(|| format!("missing required string argument `{key}`"))
}

fn opt_str_arg(args: &Value, key: &str) -> Option<String> {
    args.get(key).and_then(Value::as_str).map(str::to_string)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn four_tools_each_with_both_schemas() {
        let defs = definitions();
        let list = defs.as_array().expect("array");
        assert_eq!(list.len(), 4);
        for t in list {
            let name = t["name"].as_str().expect("name");
            assert!(is_known(name), "{name} missing from is_known");
            assert_eq!(t["inputSchema"]["type"], "object");
            assert_eq!(
                t["outputSchema"]["type"], "object",
                "{name} must declare the envelope as its outputSchema"
            );
        }
    }

    #[test]
    fn output_schema_describes_the_envelope() {
        let s = output_schema();
        let props = &s["properties"];
        for key in ["state", "cursor", "plan", "since"] {
            assert!(props.get(key).is_some(), "missing `{key}` in {s}");
        }
        // The three states are the host's whole mental model; they must be
        // enumerated rather than left as a free string.
        let states = s["properties"]["state"]["enum"]
            .as_array()
            .cloned()
            .unwrap_or_default();
        assert_eq!(states.len(), 3, "state enum was {states:?}");
    }

    #[test]
    fn no_tool_takes_a_number() {
        // The surface is deliberately free of tuning knobs: every parameter
        // is semantic, so there is nothing for a model to guess.
        for t in definitions().as_array().expect("array") {
            let props = t["inputSchema"]["properties"].clone();
            for (name, spec) in props.as_object().cloned().unwrap_or_default() {
                assert_eq!(
                    spec["type"], "string",
                    "{}.{name} is not a string",
                    t["name"]
                );
            }
        }
    }
}
