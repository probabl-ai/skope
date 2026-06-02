//! Skope-wide configuration.
//!
//! Owns the on-disk layout under `~/.skope/`:
//!
//! ```text
//! ~/.skope/
//! ├── config.json       (this module)
//! └── auth/             (provider-specific credentials, 0600)
//! ```
//!
//! Every setting resolves through the same cascade:
//!     CLI flag → env var → config.json → built-in default.
//!
//! The config file is optional. Missing fields fall through to the next
//! step in the cascade, so a partial file is fine.
//!
//! Path discovery honors `$SKOPE_HOME` for tests and unusual layouts;
//! otherwise the directory is `$HOME/.skope`.

use std::collections::HashMap;
use std::path::PathBuf;

use anyhow::{Context, Result};
use serde::Deserialize;

pub const DEFAULT_ANTHROPIC_MODEL: &str = "claude-opus-4-8";
pub const DEFAULT_OPENAI_MODEL: &str = "gpt-5.5";
pub const DEFAULT_CHATGPT_MODEL: &str = "gpt-5.5";

pub const DEFAULT_ANTHROPIC_BASE_URL: &str = "https://api.anthropic.com";
pub const DEFAULT_OPENAI_BASE_URL: &str = "https://api.openai.com/v1";
pub const DEFAULT_CHATGPT_BASE_URL: &str = "https://chatgpt.com/backend-api/codex";
pub const DEFAULT_CHATGPT_AUTH_BASE_URL: &str = "https://auth.openai.com";

/// Which LLM provider backs the agent for this daemon.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProviderKind {
    Anthropic,
    OpenAi,
    ChatGpt,
}

impl ProviderKind {
    pub fn id(self) -> &'static str {
        match self {
            Self::Anthropic => "anthropic",
            Self::OpenAi => "openai",
            Self::ChatGpt => "chatgpt",
        }
    }

    pub fn parse(s: &str) -> Result<Self, String> {
        match s {
            "anthropic" => Ok(Self::Anthropic),
            "openai" => Ok(Self::OpenAi),
            "chatgpt" => Ok(Self::ChatGpt),
            other => Err(format!(
                "unknown provider `{other}` (expected anthropic, openai, or chatgpt)"
            )),
        }
    }

    pub fn default_model(self) -> &'static str {
        match self {
            Self::Anthropic => DEFAULT_ANTHROPIC_MODEL,
            Self::OpenAi => DEFAULT_OPENAI_MODEL,
            Self::ChatGpt => DEFAULT_CHATGPT_MODEL,
        }
    }

    pub fn default_base_url(self) -> &'static str {
        match self {
            Self::Anthropic => DEFAULT_ANTHROPIC_BASE_URL,
            Self::OpenAi => DEFAULT_OPENAI_BASE_URL,
            Self::ChatGpt => DEFAULT_CHATGPT_BASE_URL,
        }
    }

    /// Env vars honored as a base_url override for this provider, in
    /// priority order. Multiple names exist for OpenAI because the SDK
    /// rebranded `OPENAI_API_BASE` to `OPENAI_BASE_URL`; tons of
    /// existing scripts and tutorials still set the older name, so we
    /// accept both.
    pub fn base_url_env_vars(self) -> &'static [&'static str] {
        match self {
            Self::Anthropic => &["ANTHROPIC_BASE_URL"],
            Self::OpenAi => &["OPENAI_BASE_URL", "OPENAI_API_BASE"],
            Self::ChatGpt => &["CHATGPT_BASE_URL"],
        }
    }
}

/// Per-provider configuration block in `config.json`. Every field is
/// optional so partial files work.
#[derive(Debug, Default, Clone, Deserialize)]
#[serde(default)]
pub struct ProviderConfig {
    pub model: Option<String>,
    pub base_url: Option<String>,
    /// Only meaningful for `chatgpt`: overrides the OAuth issuer.
    pub auth_base_url: Option<String>,
}

#[derive(Debug, Default, Clone, Deserialize)]
#[serde(default)]
pub struct SkopeConfig {
    /// Used by `main.rs` when `--provider` is not given on the CLI.
    pub default_provider: Option<String>,
    pub providers: HashMap<String, ProviderConfig>,
}

impl SkopeConfig {
    /// Read `~/.skope/config.json`. A missing file is not an error —
    /// returns an empty config so callers fall through to built-in
    /// defaults.
    pub fn load() -> Result<Self> {
        let path = config_path();
        let raw = match std::fs::read_to_string(&path) {
            Ok(s) => s,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Self::default()),
            Err(e) => {
                return Err(anyhow::Error::new(e))
                    .with_context(|| format!("read {}", path.display()))
            }
        };
        let cfg: Self = serde_json::from_str(&raw)
            .with_context(|| format!("parse {}", path.display()))?;
        Ok(cfg)
    }

    pub fn provider(&self, kind: ProviderKind) -> Option<&ProviderConfig> {
        self.providers.get(kind.id())
    }
}

/// `$SKOPE_HOME` if set, else `$HOME/.skope`. Falls back to `.skope` in
/// the current directory if neither env var is present (degenerate but
/// keeps us crash-free on exotic systems).
pub fn skope_dir() -> PathBuf {
    if let Some(d) = std::env::var_os("SKOPE_HOME") {
        return PathBuf::from(d);
    }
    if let Some(home) = std::env::var_os("HOME") {
        return PathBuf::from(home).join(".skope");
    }
    PathBuf::from(".skope")
}

pub fn auth_dir() -> PathBuf {
    skope_dir().join("auth")
}

pub fn config_path() -> PathBuf {
    skope_dir().join("config.json")
}

pub fn auth_file(kind: ProviderKind) -> PathBuf {
    auth_dir().join(format!("{}.json", kind.id()))
}

/// Resolve the model id for `kind` via CLI → config → built-in default.
/// (Model has no conventional env var.)
pub fn resolve_model(kind: ProviderKind, cli: Option<&str>, cfg: &SkopeConfig) -> String {
    if let Some(s) = cli {
        return s.to_string();
    }
    if let Some(s) = cfg.provider(kind).and_then(|p| p.model.as_deref()) {
        return s.to_string();
    }
    kind.default_model().to_string()
}

/// Resolve the base URL for `kind` via CLI → env var(s) → config → default.
pub fn resolve_base_url(kind: ProviderKind, cli: Option<&str>, cfg: &SkopeConfig) -> String {
    if let Some(s) = cli {
        return s.to_string();
    }
    for name in kind.base_url_env_vars() {
        if let Ok(s) = std::env::var(name) {
            if !s.is_empty() {
                return s;
            }
        }
    }
    if let Some(s) = cfg.provider(kind).and_then(|p| p.base_url.as_deref()) {
        return s.to_string();
    }
    kind.default_base_url().to_string()
}

/// Resolve the OAuth issuer base URL for the ChatGPT provider.
pub fn resolve_chatgpt_auth_base_url(cli: Option<&str>, cfg: &SkopeConfig) -> String {
    if let Some(s) = cli {
        return s.to_string();
    }
    if let Ok(s) = std::env::var("CHATGPT_AUTH_BASE_URL") {
        if !s.is_empty() {
            return s;
        }
    }
    if let Some(s) = cfg
        .provider(ProviderKind::ChatGpt)
        .and_then(|p| p.auth_base_url.as_deref())
    {
        return s.to_string();
    }
    DEFAULT_CHATGPT_AUTH_BASE_URL.to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_known_provider_ids() {
        assert_eq!(ProviderKind::parse("anthropic").unwrap(), ProviderKind::Anthropic);
        assert_eq!(ProviderKind::parse("openai").unwrap(), ProviderKind::OpenAi);
        assert_eq!(ProviderKind::parse("chatgpt").unwrap(), ProviderKind::ChatGpt);
        assert!(ProviderKind::parse("bogus").is_err());
    }

    #[test]
    fn empty_config_loads_when_file_missing() {
        // Point SKOPE_HOME at an empty tempdir so config_path() resolves
        // to a non-existent file.
        let tmp = std::env::temp_dir().join(format!("skope-cfg-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        std::fs::create_dir_all(&tmp).unwrap();
        std::env::set_var("SKOPE_HOME", &tmp);
        let cfg = SkopeConfig::load().unwrap();
        assert!(cfg.default_provider.is_none());
        assert!(cfg.providers.is_empty());
        std::env::remove_var("SKOPE_HOME");
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn resolve_cascades_cli_env_config_default() {
        // Cargo runs unit tests in parallel and the env is process-wide,
        // so this test owns its env vars start to finish — clear at
        // entry and exit, every branch tested with one continuous setup.
        std::env::remove_var("OPENAI_BASE_URL");
        std::env::remove_var("OPENAI_API_BASE");

        // No CLI, no env, no config → built-in default.
        let cfg = SkopeConfig::default();
        assert_eq!(
            resolve_base_url(ProviderKind::OpenAi, None, &cfg),
            DEFAULT_OPENAI_BASE_URL
        );

        // Config wins over default.
        let mut cfg = SkopeConfig::default();
        cfg.providers.insert(
            "openai".into(),
            ProviderConfig {
                model: None,
                base_url: Some("https://config.example/v1".into()),
                auth_base_url: None,
            },
        );
        assert_eq!(
            resolve_base_url(ProviderKind::OpenAi, None, &cfg),
            "https://config.example/v1"
        );

        // Legacy OPENAI_API_BASE is honored as an env-var fallback.
        std::env::set_var("OPENAI_API_BASE", "https://legacy.example/v1");
        assert_eq!(
            resolve_base_url(ProviderKind::OpenAi, None, &cfg),
            "https://legacy.example/v1"
        );

        // OPENAI_BASE_URL takes precedence over the legacy name.
        std::env::set_var("OPENAI_BASE_URL", "https://env.example/v1");
        assert_eq!(
            resolve_base_url(ProviderKind::OpenAi, None, &cfg),
            "https://env.example/v1"
        );

        // CLI wins over env.
        assert_eq!(
            resolve_base_url(ProviderKind::OpenAi, Some("https://cli.example/v1"), &cfg),
            "https://cli.example/v1"
        );

        std::env::remove_var("OPENAI_BASE_URL");
        std::env::remove_var("OPENAI_API_BASE");
    }
}
