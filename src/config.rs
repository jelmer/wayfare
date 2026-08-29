//! Where to find mailsift's artifact directories.
//!
//! The keys deliberately match mailsift's own `config.toml`
//! (`reservations_dir`, `tickets_dir`), so pointing tripmate at
//! mailsift's config file works and there is one place to change a
//! path.

use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use serde::Deserialize;

#[derive(Debug, Default, Deserialize)]
pub struct Config {
    /// Archive of reservation JSON, as written by mailsift's
    /// `reservations_dir`.
    #[serde(default)]
    pub reservations_dir: Option<PathBuf>,
    /// Filed ticket blobs and their sidecars, as written by
    /// mailsift's `tickets_dir`.
    #[serde(default)]
    pub tickets_dir: Option<PathBuf>,
}

impl Config {
    pub fn load(path: &Path) -> Result<Self> {
        let body = std::fs::read_to_string(path)
            .with_context(|| format!("reading config {}", path.display()))?;
        // mailsift's own config carries keys we don't know about;
        // serde ignores unknown fields, which is what lets one file
        // serve both tools.
        toml::from_str(&body).with_context(|| format!("parsing config {}", path.display()))
    }

    /// Look for a config in the usual place, returning defaults when
    /// there isn't one. Checks tripmate's own config first, then
    /// mailsift's, so an existing mailsift setup needs no new file.
    pub fn discover() -> Result<Self> {
        for candidate in default_paths() {
            if candidate.exists() {
                return Config::load(&candidate);
            }
        }
        Ok(Config::default())
    }

    /// Fail early when there's nothing to read, rather than serving an
    /// empty page that looks like "no trips yet".
    pub fn validate(&self) -> Result<()> {
        if self.reservations_dir.is_none() && self.tickets_dir.is_none() {
            bail!(
                "no reservations_dir or tickets_dir configured; pass --reservations-dir \
                 or set it in {}",
                default_paths()
                    .first()
                    .map(|p| p.display().to_string())
                    .unwrap_or_else(|| "the config file".to_string())
            );
        }
        Ok(())
    }
}

fn config_home() -> Option<PathBuf> {
    std::env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".config")))
}

fn default_paths() -> Vec<PathBuf> {
    let Some(home) = config_home() else {
        return Vec::new();
    };
    vec![
        home.join("tripmate/config.toml"),
        home.join("mailsift/config.toml"),
    ]
}
