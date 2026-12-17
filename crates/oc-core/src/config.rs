use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::Result;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SyncMode {
    #[default]
    Local,
    Vfs,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AccountConfig {
    pub server_url: String,
    pub display_name: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SpaceSyncConfig {
    pub space_id: String,
    pub name: String,
    pub local_path: PathBuf,
    pub dav_url: String,
    #[serde(default)]
    pub mode: SyncMode,
    #[serde(default)]
    pub paused: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PerformanceConfig {
    #[serde(default = "default_debounce_ms")]
    pub debounce_ms: u64,
    #[serde(default = "default_max_concurrent")]
    pub max_concurrent_transfers: usize,
    #[serde(default = "default_fallback_poll_secs")]
    pub fallback_poll_secs: u64,
    #[serde(default = "default_tus_threshold")]
    pub tus_threshold_bytes: u64,
}

fn default_debounce_ms() -> u64 {
    150
}
fn default_max_concurrent() -> usize {
    6
}
fn default_fallback_poll_secs() -> u64 {
    60
}
fn default_tus_threshold() -> u64 {
    10_000_000
}

impl Default for PerformanceConfig {
    fn default() -> Self {
        Self {
            debounce_ms: default_debounce_ms(),
            max_concurrent_transfers: default_max_concurrent(),
            fallback_poll_secs: default_fallback_poll_secs(),
            tus_threshold_bytes: default_tus_threshold(),
        }
    }
}

/// Automatic updates from the GitHub releases of the project.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct UpdateConfig {
    /// Install new versions by themselves (checked at start, then every 12 hours).
    #[serde(default = "default_true")]
    pub enabled: bool,
    /// GitHub repository publishing the releases (`owner/name`).
    #[serde(default = "default_update_repo")]
    pub repo: String,
}

fn default_true() -> bool {
    true
}

fn default_update_repo() -> String {
    "MathisBrProton/opencloud-rs".into()
}

impl Default for UpdateConfig {
    fn default() -> Self {
        Self { enabled: true, repo: default_update_repo() }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AppConfig {
    pub account: Option<AccountConfig>,
    #[serde(default)]
    pub spaces: Vec<SpaceSyncConfig>,
    #[serde(default)]
    pub performance: PerformanceConfig,
    #[serde(default = "default_ipc_port")]
    pub ipc_port: u16,
    #[serde(default)]
    pub update: UpdateConfig,
}

impl Default for AppConfig {
    fn default() -> Self {
        Self {
            account: None,
            spaces: Vec::new(),
            performance: PerformanceConfig::default(),
            ipc_port: default_ipc_port(),
            update: UpdateConfig::default(),
        }
    }
}

fn default_ipc_port() -> u16 {
    39482
}

impl AppConfig {
    pub fn default_config_dir() -> PathBuf {
        dirs::config_dir()
            .unwrap_or_else(|| PathBuf::from("."))
            .join("opencloud-rs")
    }

    pub fn default_config_path() -> PathBuf {
        Self::default_config_dir().join("config.toml")
    }

    pub fn default_db_path() -> PathBuf {
        dirs::data_local_dir()
            .unwrap_or_else(Self::default_config_dir)
            .join("opencloud-rs")
            .join("journal.db")
    }

    pub fn load_or_default(path: &Path) -> Result<Self> {
        if !path.exists() {
            return Ok(Self::default());
        }
        let text = std::fs::read_to_string(path)?;
        let cfg: Self = toml::from_str(&text)?;
        Ok(cfg)
    }

    pub fn save_atomic(&self, path: &Path) -> Result<()> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let serialized = toml::to_string_pretty(self)?;
        let tmp = path.with_extension("toml.tmp");
        std::fs::write(&tmp, serialized)?;
        std::fs::rename(&tmp, path)?;
        Ok(())
    }
}
