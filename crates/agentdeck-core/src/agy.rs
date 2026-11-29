//! Agy adapter: a single Google account per OS user (M7 keyring experiment).
//!
//! Temp-HOME `agy mcp list` shows no servers (config is per-HOME `~/.gemini`)
//! while temp-HOME `agy models` still lists the full catalog; blocking the
//! session bus flips it to "Please sign in". The only keyring entry is
//! `service=gemini username=antigravity`. So credentials live in the shared
//! OS keyring, NOT per-HOME: a second login dir never yields a second
//! account. Treat agy as single-account; login dirs separate profile only.
//! There is no login CLI: `agentdeck login` prints the manual IDE step.

use std::fs;
use std::path::{Path, PathBuf};

use anyhow::Context;
use serde::Serialize;
use serde_json::{Map, Value};

/// Printed by `agentdeck login` for agy instances (no CLI login exists).
pub const LOGIN_HINT: &str =
    "agy has no login CLI: sign in with your Google account in the Antigravity IDE";

/// The login dir holding `~/.gemini` for a registry home.
pub fn gemini_home(home: &Path) -> PathBuf {
    home.join(".gemini")
}

pub(crate) fn parse_mcp_config(bytes: &[u8]) -> anyhow::Result<Value> {
    let config: Value = if bytes.iter().all(u8::is_ascii_whitespace) {
        Value::Object(Map::new())
    } else {
        serde_json::from_slice(bytes)?
    };
    anyhow::ensure!(
        config.is_object() && config.get("mcpServers").is_none_or(Value::is_object),
        "MCP config and its mcpServers section must be objects"
    );
    Ok(config)
}

pub(crate) fn read_mcp_config(path: &Path) -> anyhow::Result<(Option<Vec<u8>>, Value)> {
    let old = match fs::read(path) {
        Ok(bytes) => Some(bytes),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
        Err(e) => return Err(e).with_context(|| format!("cannot read {}", path.display())),
    };
    let config = parse_mcp_config(old.as_deref().unwrap_or_default())
        .with_context(|| format!("invalid MCP config {}", path.display()))?;
    Ok((old, config))
}

#[derive(Debug, Clone, Serialize)]
pub enum Drift {
    NoHome { home: PathBuf },
    NoGeminiDir { dir: PathBuf },
    NoMcpConfig { path: PathBuf },
}

impl Drift {
    pub fn describe(&self) -> String {
        match self {
            Drift::NoHome { home } => {
                format!("login dir {} missing", home.display())
            }
            Drift::NoGeminiDir { dir } => {
                format!("{} missing (never signed in here)", dir.display())
            }
            Drift::NoMcpConfig { path } => {
                format!("{} missing (IDE MCP config absent)", path.display())
            }
        }
    }
}

/// Read-only check of one agy login dir. Never touches the keyring.
pub fn check(home: &Path) -> anyhow::Result<Vec<Drift>> {
    if fs::symlink_metadata(home).is_err() {
        return Ok(vec![Drift::NoHome {
            home: home.to_path_buf(),
        }]);
    }
    let gemini = gemini_home(home);
    if fs::symlink_metadata(&gemini).is_err() {
        return Ok(vec![Drift::NoGeminiDir { dir: gemini }]);
    }
    let mcp = gemini.join("config/mcp_config.json");
    if fs::symlink_metadata(&mcp).is_err() {
        return Ok(vec![Drift::NoMcpConfig { path: mcp }]);
    }
    Ok(vec![])
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    static N: AtomicU64 = AtomicU64::new(0);

    fn tmp() -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "agentdeck-agy-{}-{}",
            std::process::id(),
            N.fetch_add(1, Ordering::SeqCst)
        ));
        let _ = fs::remove_dir_all(&dir);
        dir
    }

    #[test]
    fn check_reports_layout_problems() {
        let base = tmp();
        let home = base.join("home");
        assert!(matches!(
            check(&home).unwrap().as_slice(),
            [Drift::NoHome { .. }]
        ));
        fs::create_dir_all(&home).unwrap();
        assert!(matches!(
            check(&home).unwrap().as_slice(),
            [Drift::NoGeminiDir { .. }]
        ));
        fs::create_dir_all(home.join(".gemini")).unwrap();
        assert!(matches!(
            check(&home).unwrap().as_slice(),
            [Drift::NoMcpConfig { .. }]
        ));
        fs::create_dir_all(home.join(".gemini/config")).unwrap();
        fs::write(home.join(".gemini/config/mcp_config.json"), "{}").unwrap();
        assert!(check(&home).unwrap().is_empty());
        let _ = fs::remove_dir_all(&base);
    }
}
