//! Detect whether CLI output may prompt a human or must be machine-readable.

use std::io::IsTerminal as _;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    Interactive,
    Machine,
}

const AGENT_MARKERS: &[&str] = &[
    "AI_AGENT",
    "AGENT",
    "OPENCODE",
    "OPENCODE_PID",
    "OPENCODE_CLIENT",
    "CLAUDECODE",
    "CLAUDE_CODE",
    "CLAUDE_CODE_ENTRYPOINT",
    "CODEX_THREAD_ID",
    "CODEX_SANDBOX",
    "CODEX_CI",
    "GEMINI_CLI",
    "CURSOR_AGENT",
    "CLINE_ACTIVE",
    "AUGMENT_AGENT",
    "ANTIGRAVITY_AGENT",
    "ANTIGRAVITY_CLI_ALIAS",
    "TRAE_AI_SHELL_ID",
    "QODER_AGENT",
    "QODER_CLI",
    "OPENCLAW_SHELL",
    "JUNIE_SHIM_PATH",
    "JUNIE_DATA",
];

const CI_MARKERS: &[&str] = &[
    "CI",
    "CONTINUOUS_INTEGRATION",
    "GITHUB_ACTIONS",
    "GITLAB_CI",
    "BUILDKITE",
    "CIRCLECI",
    "TF_BUILD",
    "JENKINS_URL",
    "TEAMCITY_VERSION",
    "CODEBUILD_BUILD_ID",
];

pub fn detect() -> Mode {
    detect_with(
        std::io::stdin().is_terminal(),
        std::io::stderr().is_terminal(),
        |name| std::env::var(name).ok(),
    )
}

fn detect_with(stdin_tty: bool, stderr_tty: bool, env: impl Fn(&str) -> Option<String>) -> Mode {
    if truthy(env("SKOPE_INTERACTIVE")) && stdin_tty && stderr_tty {
        return Mode::Interactive;
    }
    if truthy(env("SKOPE_NONINTERACTIVE"))
        || AGENT_MARKERS.iter().any(|name| truthy(env(name)))
        || CI_MARKERS.iter().any(|name| truthy(env(name)))
        || !stdin_tty
        || !stderr_tty
    {
        return Mode::Machine;
    }
    Mode::Interactive
}

fn truthy(value: Option<String>) -> bool {
    value.is_some_and(|value| {
        let value = value.trim();
        !value.is_empty()
            && !matches!(
                value.to_ascii_lowercase().as_str(),
                "0" | "false" | "no" | "off"
            )
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    fn mode(stdin_tty: bool, stderr_tty: bool, vars: &[(&str, &str)]) -> Mode {
        let vars: HashMap<&str, &str> = vars.iter().copied().collect();
        detect_with(stdin_tty, stderr_tty, |name| {
            vars.get(name).map(|value| (*value).into())
        })
    }

    #[test]
    fn terminal_without_markers_is_interactive() {
        assert_eq!(mode(true, true, &[]), Mode::Interactive);
    }

    #[test]
    fn agents_ci_and_pipes_are_machine_mode() {
        assert_eq!(mode(true, true, &[("OPENCODE", "1")]), Mode::Machine);
        assert_eq!(mode(true, true, &[("CI", "true")]), Mode::Machine);
        assert_eq!(mode(false, true, &[]), Mode::Machine);
    }

    #[test]
    fn interactive_override_requires_a_terminal() {
        let vars = &[("OPENCODE", "1"), ("SKOPE_INTERACTIVE", "1")];
        assert_eq!(mode(true, true, vars), Mode::Interactive);
        assert_eq!(mode(false, true, vars), Mode::Machine);
    }
}
