//! Skope-wide configuration.
//!
//! Owns the per-user config and credential layout:
//!
//! ```text
//! ~/.config/skope/             (macOS and Linux)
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
//! Path discovery honors `$SKOPE_HOME`; otherwise macOS and Linux use
//! `$XDG_CONFIG_HOME/skope` (falling back to `$HOME/.config/skope`) and
//! Windows uses `%APPDATA%\skope`.

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

pub const DEFAULT_ANTHROPIC_MODEL: &str = "claude-opus-4-8";
pub const DEFAULT_OPENAI_MODEL: &str = "gpt-5.5";
pub const DEFAULT_CHATGPT_MODEL: &str = "gpt-5.6-luna";
pub const DEFAULT_PROBABL_MODEL: &str = "openrouter/openai/gpt-5.6-luna";

pub const DEFAULT_ANTHROPIC_BASE_URL: &str = "https://api.anthropic.com";
pub const DEFAULT_OPENAI_BASE_URL: &str = "https://api.openai.com/v1";
pub const DEFAULT_CHATGPT_BASE_URL: &str = "https://chatgpt.com/backend-api/codex";
pub const DEFAULT_CHATGPT_AUTH_BASE_URL: &str = "https://auth.openai.com";
pub const DEFAULT_PROBABL_BASE_URL: &str = "https://inference.eks.probabl.dev/v1";

pub const DEFAULT_AUTONOMY: &str = "L2";
pub const DEFAULT_GIT_INTEGRATION: bool = true;

pub const DEFAULT_MAX_ITERATIONS: u32 = 64;
pub const DEFAULT_MAX_RESETS: u32 = 3;
pub const DEFAULT_DOOM_REPEAT_LIMIT: u32 = 5;
pub const DEFAULT_SCRIPT_TIMEOUT_S: u32 = 600;
pub const DEFAULT_CELL_TIMEOUT_S: u64 = 600;
pub const DEFAULT_STDOUT_CAP_BYTES: usize = 32 * 1024;

/// Which LLM provider backs the agent for this daemon.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProviderKind {
    Probabl,
    Anthropic,
    OpenAi,
    ChatGpt,
    Custom,
}

impl ProviderKind {
    pub fn id(self) -> &'static str {
        match self {
            Self::Probabl => "probabl",
            Self::Anthropic => "anthropic",
            Self::OpenAi => "openai",
            Self::ChatGpt => "chatgpt",
            Self::Custom => "custom",
        }
    }

    pub fn parse(s: &str) -> Result<Self, String> {
        match s {
            "probabl" => Ok(Self::Probabl),
            "anthropic" => Ok(Self::Anthropic),
            "openai" => Ok(Self::OpenAi),
            "chatgpt" | "openai-subscription" => Ok(Self::ChatGpt),
            "custom" => Ok(Self::Custom),
            other => Err(format!(
                "unknown provider `{other}` (expected probabl, anthropic, openai-subscription, openai, or custom)"
            )),
        }
    }

    pub fn default_model(self) -> &'static str {
        match self {
            Self::Probabl => DEFAULT_PROBABL_MODEL,
            Self::Anthropic => DEFAULT_ANTHROPIC_MODEL,
            Self::OpenAi => DEFAULT_OPENAI_MODEL,
            Self::ChatGpt => DEFAULT_CHATGPT_MODEL,
            Self::Custom => "",
        }
    }

    pub fn default_base_url(self) -> &'static str {
        match self {
            Self::Probabl => DEFAULT_PROBABL_BASE_URL,
            Self::Anthropic => DEFAULT_ANTHROPIC_BASE_URL,
            Self::OpenAi => DEFAULT_OPENAI_BASE_URL,
            Self::ChatGpt => DEFAULT_CHATGPT_BASE_URL,
            Self::Custom => "",
        }
    }

    /// Env vars honored as a base_url override for this provider, in
    /// priority order. Multiple names exist for OpenAI because the SDK
    /// rebranded `OPENAI_API_BASE` to `OPENAI_BASE_URL`; tons of
    /// existing scripts and tutorials still set the older name, so we
    /// accept both.
    pub fn base_url_env_vars(self) -> &'static [&'static str] {
        match self {
            Self::Probabl => &["PROBABL_BASE_URL"],
            Self::Anthropic => &["ANTHROPIC_BASE_URL"],
            Self::OpenAi => &["OPENAI_BASE_URL", "OPENAI_API_BASE"],
            Self::ChatGpt => &["CHATGPT_BASE_URL"],
            Self::Custom => &[],
        }
    }

    pub fn api_key_env(self) -> Option<&'static str> {
        match self {
            Self::Probabl => Some("PROBABL_API_KEY"),
            Self::Anthropic => Some("ANTHROPIC_API_KEY"),
            Self::OpenAi => Some("OPENAI_API_KEY"),
            Self::ChatGpt | Self::Custom => None,
        }
    }
}

/// Per-provider configuration block in `config.json`. Every field is
/// optional so partial files work.
#[derive(Debug, Default, Clone, Deserialize, Serialize)]
#[serde(default)]
pub struct ProviderConfig {
    pub model: Option<String>,
    pub base_url: Option<String>,
    /// Wire protocol for the `custom` profile (`openai` or `anthropic`).
    pub protocol: Option<String>,
    /// Only meaningful for `chatgpt`: overrides the OAuth issuer.
    pub auth_base_url: Option<String>,
}

/// Skills discovery settings.
#[derive(Debug, Default, Clone, Deserialize, Serialize)]
#[serde(default)]
pub struct SkillsSettings {
    /// Master switch for built-in skills bundled into the binary.
    /// Default = true. Set to false to expose only workspace + user
    /// skills (useful when a workspace ships its own canonical set and
    /// the bundled placeholders only add noise).
    pub enable_builtins: Option<bool>,
}

impl SkillsSettings {
    pub fn enable_builtins(&self) -> bool {
        self.enable_builtins
            .unwrap_or(DEFAULT_SKILLS_ENABLE_BUILTINS)
    }
}

pub const DEFAULT_SKILLS_ENABLE_BUILTINS: bool = true;

/// Agent / execution settings. All fields optional so an empty block (or
/// a partial one) keeps today's hardcoded defaults.
#[derive(Debug, Default, Clone, Deserialize, Serialize)]
#[serde(default)]
pub struct AgentSettings {
    /// Tool-iteration budget per "window" before the loop soft-resets.
    pub max_iterations: Option<u32>,
    /// Number of soft resets allowed before `TurnBudgetExhausted`.
    pub max_resets: Option<u32>,
    /// Identical-call streak that trips the doom-loop detector.
    pub doom_repeat_limit: Option<u32>,
    /// Default `script_run` timeout in seconds. Per-call `timeout_s` still
    /// wins; max-clamp (7200s) is not configurable.
    pub script_timeout_s: Option<u32>,
    /// Default `cell_run` timeout in seconds.
    pub cell_timeout_s: Option<u64>,
    /// Cap on the persisted stdout/stderr blob per cell/script envelope.
    pub stdout_cap_bytes: Option<usize>,
}

impl AgentSettings {
    pub fn max_iterations(&self) -> u32 {
        self.max_iterations.unwrap_or(DEFAULT_MAX_ITERATIONS)
    }
    pub fn max_resets(&self) -> u32 {
        self.max_resets.unwrap_or(DEFAULT_MAX_RESETS)
    }
    pub fn doom_repeat_limit(&self) -> u32 {
        self.doom_repeat_limit.unwrap_or(DEFAULT_DOOM_REPEAT_LIMIT)
    }
    pub fn script_timeout_s(&self) -> u32 {
        self.script_timeout_s.unwrap_or(DEFAULT_SCRIPT_TIMEOUT_S)
    }
    pub fn cell_timeout_s(&self) -> u64 {
        self.cell_timeout_s.unwrap_or(DEFAULT_CELL_TIMEOUT_S)
    }
    pub fn stdout_cap_bytes(&self) -> usize {
        self.stdout_cap_bytes.unwrap_or(DEFAULT_STDOUT_CAP_BYTES)
    }
}

#[derive(Debug, Default, Clone, Deserialize, Serialize)]
#[serde(default)]
pub struct SkopeConfig {
    /// Used by `main.rs` when `--provider` is not given on the CLI.
    pub default_provider: Option<String>,
    pub providers: HashMap<String, ProviderConfig>,
    /// Default autonomy level (`L2` or `L3`) when `--autonomy` is not on
    /// the CLI.
    pub autonomy: Option<String>,
    /// Optional path to a system prompt file. When set, replaces the
    /// built-in `include_str!("agent/system.md")` for all sessions.
    pub system_prompt_path: Option<PathBuf>,
    /// Master switch for skope's git automation: `false` disables both
    /// the workspace `git init` bootstrap and plan-step auto-commits.
    /// Default = true.
    pub git_integration: Option<bool>,
    /// Workspace-relative paths the agent may write to. Each entry is a
    /// literal file or a directory prefix (e.g. `"notebooks/"`). When
    /// unset, the whole workspace is writable except the block-list dirs
    /// (`.skope/`, `.git/`, `target/`, …; see
    /// `files::paths::is_writable_path`). Set it to clamp writes to
    /// specific subtrees.
    pub writable: Option<Vec<String>>,
    pub agent: AgentSettings,
    /// Skills discovery settings. See `SkillsSettings`.
    pub skills: SkillsSettings,
}

impl SkopeConfig {
    /// Read the platform config file. A missing file is not an error —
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
        let cfg: Self =
            serde_json::from_str(&raw).with_context(|| format!("parse {}", path.display()))?;
        Ok(cfg)
    }

    pub fn provider(&self, kind: ProviderKind) -> Option<&ProviderConfig> {
        self.providers.get(kind.id())
    }

    /// Whether skope is allowed to touch git in this workspace
    /// (`ensure_repo()` at startup and plan-step commits).
    pub fn git_integration_enabled(&self) -> bool {
        self.git_integration.unwrap_or(DEFAULT_GIT_INTEGRATION)
    }

    /// Effective writable allow-list. `None` (the default) means the whole
    /// workspace is writable except the block-list dirs.
    pub fn writable_allow_list(&self) -> Option<&[String]> {
        self.writable.as_deref()
    }
}

/// Resolve the autonomy level via CLI → config → built-in default.
/// Returns the raw string; the caller parses it with `Autonomy::parse`.
pub fn resolve_autonomy(cli: Option<&str>, cfg: &SkopeConfig) -> String {
    if let Some(s) = cli {
        return s.to_string();
    }
    if let Some(s) = cfg.autonomy.as_deref() {
        if !s.is_empty() {
            return s.to_string();
        }
    }
    DEFAULT_AUTONOMY.to_string()
}

/// `$SKOPE_HOME` if set, otherwise the platform config directory.
pub fn skope_dir() -> PathBuf {
    if let Some(d) = nonempty_env("SKOPE_HOME") {
        return PathBuf::from(d);
    }

    #[cfg(windows)]
    {
        nonempty_env("APPDATA")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from("."))
            .join("skope")
    }
    #[cfg(not(windows))]
    {
        if let Some(xdg) = nonempty_env("XDG_CONFIG_HOME") {
            let path = PathBuf::from(xdg);
            if path.is_absolute() {
                return path.join("skope");
            }
        }
        home_dir()
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from("."))
            .join(".config")
            .join("skope")
    }
}

pub(crate) fn home_dir() -> Option<std::ffi::OsString> {
    std::env::var_os("HOME").or_else(|| std::env::var_os("USERPROFILE"))
}

fn nonempty_env(name: &str) -> Option<std::ffi::OsString> {
    std::env::var_os(name).filter(|value| !value.is_empty())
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

/// Update only the fields owned by `skope login`, preserving unrelated JSON.
pub fn save_login_config(kind: ProviderKind, custom: Option<(&str, &str, &str)>) -> Result<()> {
    let path = config_path();
    let mut value = match std::fs::read(&path) {
        Ok(bytes) => serde_json::from_slice::<serde_json::Value>(&bytes)
            .with_context(|| format!("parse {}", path.display()))?,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            serde_json::Value::Object(serde_json::Map::new())
        }
        Err(error) => return Err(error).with_context(|| format!("read {}", path.display())),
    };
    let root = value
        .as_object_mut()
        .ok_or_else(|| anyhow::anyhow!("{} must contain a JSON object", path.display()))?;
    root.insert(
        "default_provider".into(),
        serde_json::Value::String(kind.id().into()),
    );
    if let Some((protocol, base_url, model)) = custom {
        let providers = root
            .entry("providers")
            .or_insert_with(|| serde_json::Value::Object(serde_json::Map::new()))
            .as_object_mut()
            .ok_or_else(|| {
                anyhow::anyhow!("`providers` in {} must be an object", path.display())
            })?;
        providers.insert(
            "custom".into(),
            serde_json::json!({
                "protocol": protocol,
                "base_url": base_url,
                "model": model,
            }),
        );
    }
    let bytes = serde_json::to_vec_pretty(&value).context("serialize config")?;
    write_atomic(&path, &bytes)
}

/// Write `bytes` to `path` atomically, owner-only. Every file this module
/// writes holds either config or a credential, so the temp file is created
/// 0600 up front — a post-rename `chmod` would leave the secret readable
/// for the window between the two calls.
pub(crate) fn write_atomic(path: &Path, bytes: &[u8]) -> Result<()> {
    let parent = path.parent().context("config path has no parent")?;
    std::fs::create_dir_all(parent).with_context(|| format!("create {}", parent.display()))?;
    let tmp = parent.join(format!(".skope-config-{}.tmp", ulid::Ulid::new()));
    if let Err(error) = write_private(&tmp, bytes) {
        let _ = std::fs::remove_file(&tmp);
        return Err(error).with_context(|| format!("write {}", tmp.display()));
    }
    if let Err(error) = crate::platform::replace_file(&tmp, path) {
        let _ = std::fs::remove_file(&tmp);
        return Err(error)
            .with_context(|| format!("replace {} with {}", path.display(), tmp.display()));
    }
    Ok(())
}

fn write_private(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    use std::io::Write as _;

    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        options.mode(0o600);
    }
    let mut file = options.open(path)?;
    file.write_all(bytes)?;
    file.sync_all()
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
        assert_eq!(
            ProviderKind::parse("anthropic").unwrap(),
            ProviderKind::Anthropic
        );
        assert_eq!(ProviderKind::parse("openai").unwrap(), ProviderKind::OpenAi);
        assert_eq!(
            ProviderKind::parse("chatgpt").unwrap(),
            ProviderKind::ChatGpt
        );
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
    fn skills_settings_round_trip() {
        // Disabled in the file → accessor returns false; absent → true.
        let off: SkopeConfig =
            serde_json::from_str(r#"{"skills": {"enable_builtins": false}}"#).unwrap();
        assert!(!off.skills.enable_builtins());
        let on: SkopeConfig = serde_json::from_str(r#"{"skills": {}}"#).unwrap();
        assert!(on.skills.enable_builtins());
        let bare: SkopeConfig = serde_json::from_str("{}").unwrap();
        assert!(bare.skills.enable_builtins());
    }

    #[test]
    fn partial_file_keeps_defaults() {
        // Only `agent.doom_repeat_limit` set; every other field falls
        // through to its built-in default.
        let raw = r#"{"agent": {"doom_repeat_limit": 9}}"#;
        let cfg: SkopeConfig = serde_json::from_str(raw).unwrap();
        assert_eq!(cfg.agent.doom_repeat_limit(), 9);
        assert_eq!(cfg.agent.max_iterations(), DEFAULT_MAX_ITERATIONS);
        assert_eq!(cfg.agent.max_resets(), DEFAULT_MAX_RESETS);
        assert_eq!(cfg.agent.script_timeout_s(), DEFAULT_SCRIPT_TIMEOUT_S);
        assert_eq!(cfg.agent.cell_timeout_s(), DEFAULT_CELL_TIMEOUT_S);
        assert_eq!(cfg.agent.stdout_cap_bytes(), DEFAULT_STDOUT_CAP_BYTES);
        assert!(cfg.git_integration_enabled());
        assert!(cfg.autonomy.is_none());
        assert!(cfg.system_prompt_path.is_none());
        // Unset writable → workspace-wide (None).
        assert!(cfg.writable_allow_list().is_none());
    }

    #[test]
    fn full_shape_round_trips() {
        let raw = r#"{
            "autonomy": "L3",
            "system_prompt_path": "/tmp/sp.md",
            "git_integration": false,
            "writable": ["notebooks/", "data/"],
            "agent": {
                "max_iterations": 128,
                "max_resets": 1,
                "doom_repeat_limit": 8,
                "script_timeout_s": 30,
                "cell_timeout_s": 45,
                "stdout_cap_bytes": 8192
            }
        }"#;
        let cfg: SkopeConfig = serde_json::from_str(raw).unwrap();
        assert_eq!(cfg.autonomy.as_deref(), Some("L3"));
        assert_eq!(
            cfg.system_prompt_path.as_deref(),
            Some(std::path::Path::new("/tmp/sp.md"))
        );
        assert!(!cfg.git_integration_enabled());
        assert_eq!(
            cfg.writable_allow_list(),
            Some(["notebooks/".to_string(), "data/".to_string()].as_slice())
        );
        assert_eq!(cfg.agent.max_iterations(), 128);
        assert_eq!(cfg.agent.max_resets(), 1);
        assert_eq!(cfg.agent.doom_repeat_limit(), 8);
        assert_eq!(cfg.agent.script_timeout_s(), 30);
        assert_eq!(cfg.agent.cell_timeout_s(), 45);
        assert_eq!(cfg.agent.stdout_cap_bytes(), 8192);
    }

    #[test]
    fn resolve_autonomy_cascade() {
        // No CLI, no config → default.
        let cfg = SkopeConfig::default();
        assert_eq!(resolve_autonomy(None, &cfg), DEFAULT_AUTONOMY);

        // Config wins over default.
        let cfg = SkopeConfig {
            autonomy: Some("L3".into()),
            ..SkopeConfig::default()
        };
        assert_eq!(resolve_autonomy(None, &cfg), "L3");
        // CLI wins over config.
        assert_eq!(resolve_autonomy(Some("L2"), &cfg), "L2");

        // Empty config string falls through to the default.
        let cfg = SkopeConfig {
            autonomy: Some(String::new()),
            ..SkopeConfig::default()
        };
        assert_eq!(resolve_autonomy(None, &cfg), DEFAULT_AUTONOMY);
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
                protocol: None,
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

    /// `write_atomic` carries credentials, so the bytes must land
    /// owner-only — never briefly world-readable before a `chmod`.
    #[test]
    fn write_atomic_creates_owner_only_files() {
        let dir = std::env::temp_dir().join(format!("skope-write-{}", ulid::Ulid::new()));
        let path = dir.join("auth").join("probabl.json");
        write_atomic(&path, b"{\"api_key\":\"secret\"}").unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), b"{\"api_key\":\"secret\"}");

        // Rewriting an existing file keeps the mode.
        write_atomic(&path, b"{\"api_key\":\"rotated\"}").unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), b"{\"api_key\":\"rotated\"}");

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            let mode = std::fs::metadata(&path).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o600, "got mode {:o}", mode & 0o777);
        }

        // No temp files left behind.
        let leftovers: Vec<_> = std::fs::read_dir(path.parent().unwrap())
            .unwrap()
            .filter_map(|entry| entry.ok().map(|entry| entry.file_name()))
            .filter(|name| name.to_string_lossy().ends_with(".tmp"))
            .collect();
        assert!(leftovers.is_empty(), "leftover temp files: {leftovers:?}");

        let _ = std::fs::remove_dir_all(&dir);
    }
}
