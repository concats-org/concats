use serde::{Deserialize, Serialize};

/// Top-level application configuration.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Config {
    /// Sync settings.
    #[serde(default)]
    pub sync: SyncConfig,
}

/// Configuration for syncing session refs to a remote.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct SyncConfig {
    /// When true, automatically push the session ref after each turn.
    pub auto_push: bool,
    /// Git remote name to push to.
    pub remote: String,
}

impl Default for SyncConfig {
    fn default() -> Self {
        Self {
            auto_push: false,
            remote: "origin".into(),
        }
    }
}
