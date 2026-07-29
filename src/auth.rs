//! Provider API-key storage shared by login and daemon bootstrap.

use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};

use crate::config::{self, ProviderKind};

#[derive(Deserialize, Serialize)]
struct ApiKeyFile {
    api_key: String,
}

pub fn api_key(kind: ProviderKind) -> Result<String> {
    if let Some(name) = kind.api_key_env() {
        if let Ok(value) = std::env::var(name) {
            if !value.is_empty() {
                return Ok(value);
            }
        }
    }
    config::migrate_legacy_layout()?;
    let path = config::auth_file(kind);
    let raw = std::fs::read(&path).with_context(|| format!("read {}", path.display()))?;
    let stored: ApiKeyFile =
        serde_json::from_slice(&raw).with_context(|| format!("parse {}", path.display()))?;
    if stored.api_key.is_empty() {
        bail!("{} has an empty `api_key`", path.display());
    }
    Ok(stored.api_key)
}

pub fn available(kind: ProviderKind) -> bool {
    kind.api_key_env()
        .and_then(|name| std::env::var(name).ok())
        .is_some_and(|value| !value.is_empty())
        || config::auth_file(kind).is_file()
}

pub fn save_api_key(kind: ProviderKind, api_key: &str) -> Result<()> {
    let api_key = normalize_api_key(api_key)?;
    config::migrate_legacy_layout()?;
    let dir = config::auth_dir();
    std::fs::create_dir_all(&dir).with_context(|| format!("create {}", dir.display()))?;
    #[cfg(unix)]
    set_mode(&dir, 0o700)?;

    let path = config::auth_file(kind);
    let bytes = serde_json::to_vec_pretty(&ApiKeyFile { api_key }).context("serialize API key")?;
    config::write_atomic(&path, &bytes)?;
    #[cfg(unix)]
    set_mode(&path, 0o600)?;
    Ok(())
}

fn normalize_api_key(value: &str) -> Result<String> {
    let value = value
        .strip_suffix("\r\n")
        .or_else(|| value.strip_suffix('\n'))
        .unwrap_or(value);
    if value.is_empty() {
        bail!("API key is empty");
    }
    if value.contains(['\r', '\n']) {
        bail!("API key must be a single line");
    }
    Ok(value.to_string())
}

#[cfg(unix)]
fn set_mode(path: &std::path::Path, mode: u32) -> Result<()> {
    use std::os::unix::fs::PermissionsExt as _;
    let mut permissions = std::fs::metadata(path)?.permissions();
    permissions.set_mode(mode);
    std::fs::set_permissions(path, permissions)
        .with_context(|| format!("set permissions on {}", path.display()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalizes_one_line_keys() {
        assert_eq!(normalize_api_key("secret\n").unwrap(), "secret");
        assert_eq!(normalize_api_key("secret\r\n").unwrap(), "secret");
        assert!(normalize_api_key("").is_err());
        assert!(normalize_api_key("a\nb").is_err());
    }
}
