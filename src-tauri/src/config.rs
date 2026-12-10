//! Persistent configuration: the Unison binary and the sync profiles.

use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};
use std::fs;

use crate::paths;

#[derive(Serialize, Deserialize, Clone, Debug, Default)]
#[serde(default)]
pub struct AppConfig {
    /// Explicit path to the unison binary. `None` means auto-detect.
    pub unison_path: Option<String>,
    pub profiles: Vec<Profile>,
}

#[derive(Serialize, Deserialize, Clone, Copy, Debug, Default, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum ConflictPolicy {
    /// Leave conflicting files untouched (Unison's batch-mode default).
    #[default]
    Skip,
    /// The most recently modified copy wins.
    Newer,
    /// The first folder's copy wins.
    Root1,
    /// The second folder's copy wins.
    Root2,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
#[serde(default)]
pub struct Schedule {
    pub enabled: bool,
    pub hour: u8,
    pub minute: u8,
}

impl Default for Schedule {
    fn default() -> Self {
        Schedule { enabled: false, hour: 9, minute: 0 }
    }
}

#[derive(Serialize, Deserialize, Clone, Debug)]
#[serde(default)]
pub struct Profile {
    pub id: String,
    pub name: String,
    pub root1: String,
    pub root2: String,
    pub conflict: ConflictPolicy,
    /// Unison ignore patterns, e.g. `Name .DS_Store` or `Path build`.
    pub ignore: Vec<String>,
    pub preserve_times: bool,
    pub fastcheck: bool,
    /// Additional raw Unison arguments, shell-quoted.
    pub extra_args: String,
    pub schedule: Schedule,
}

impl Default for Profile {
    fn default() -> Self {
        Profile {
            id: String::new(),
            name: String::new(),
            root1: String::new(),
            root2: String::new(),
            conflict: ConflictPolicy::default(),
            ignore: vec!["Name .DS_Store".into(), "Name Thumbs.db".into()],
            preserve_times: true,
            fastcheck: true,
            extra_args: String::new(),
            schedule: Schedule::default(),
        }
    }
}

impl Profile {
    pub fn validate(&self) -> Result<()> {
        if self.name.trim().is_empty() {
            bail!("Give this sync a name.");
        }
        if self.root1.trim().is_empty() || self.root2.trim().is_empty() {
            bail!("Both folders are required.");
        }
        if self.root1.trim() == self.root2.trim() {
            bail!("The two folders must be different.");
        }
        if self.schedule.hour > 23 || self.schedule.minute > 59 {
            bail!("The scheduled time is not valid.");
        }
        shell_words::split(&self.extra_args)
            .map_err(|e| anyhow::anyhow!("Extra arguments could not be parsed: {e}"))?;
        Ok(())
    }
}

impl AppConfig {
    pub fn profile(&self, id: &str) -> Option<&Profile> {
        self.profiles.iter().find(|p| p.id == id)
    }
}

pub fn load() -> Result<AppConfig> {
    let path = paths::config_file();
    match fs::read_to_string(&path) {
        Ok(text) => serde_json::from_str(&text)
            .with_context(|| format!("Could not read {}", path.display())),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(AppConfig::default()),
        Err(e) => Err(e).with_context(|| format!("Could not read {}", path.display())),
    }
}

/// Writes atomically so a headless scheduled run never sees a half-written file.
pub fn save(cfg: &AppConfig) -> Result<()> {
    let path = paths::config_file();
    fs::create_dir_all(paths::config_dir())?;
    let tmp = path.with_extension("json.tmp");
    fs::write(&tmp, serde_json::to_vec_pretty(cfg)?)?;
    fs::rename(&tmp, &path)?;
    Ok(())
}
