//! Persisted assignments, so a restarted daemon can restore wallpapers.

use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

use crate::cli::Fit;
use crate::util::paths;

#[derive(Debug, Default, Serialize, Deserialize)]
pub struct Store {
    #[serde(default, rename = "assignment")]
    pub assignments: Vec<Assignment>,
    /// The configuration the assignments belong to. A different configuration
    /// means the assignments are stale, and the configuration wins.
    #[serde(default)]
    pub config_generation: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Assignment {
    pub output: String,
    pub source: PathBuf,
    pub fit: Fit,
    pub fps: u32,
    #[serde(default)]
    pub once: bool,
}

impl Store {
    pub fn path() -> PathBuf {
        paths::state_dir().join("state.toml")
    }

    pub fn load() -> Self {
        let path = Self::path();
        if !path.exists() {
            return Self::default();
        }
        match std::fs::read_to_string(&path)
            .map_err(anyhow::Error::from)
            .and_then(|text| toml::from_str(&text).map_err(anyhow::Error::from))
        {
            Ok(store) => store,
            Err(err) => {
                tracing::warn!("ignoring unreadable state {}: {err:#}", path.display());
                Self::default()
            }
        }
    }

    pub fn save(&self, path: &Path) -> Result<()> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)
                .with_context(|| format!("cannot create {}", parent.display()))?;
        }
        let text = toml::to_string(self).context("cannot encode state")?;
        let tmp = path.with_extension("toml.tmp");
        std::fs::write(&tmp, text).with_context(|| format!("cannot write {}", tmp.display()))?;
        std::fs::rename(&tmp, path)
            .with_context(|| format!("cannot replace {}", path.display()))?;
        Ok(())
    }

    pub fn get(&self, output: &str) -> Option<&Assignment> {
        self.assignments
            .iter()
            .find(|assignment| assignment.output == output)
    }

    pub fn remove(&mut self, output: &str) {
        self.assignments
            .retain(|assignment| assignment.output != output);
    }

    pub fn set(&mut self, assignment: Assignment) {
        self.remove(&assignment.output);
        self.assignments.push(assignment);
    }
}
