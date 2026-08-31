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
    /// Where you live. Used to tell a trip from the journey home;
    /// without it, trips are inferred from timing alone.
    #[serde(default)]
    pub home: Home,
}

/// Where the stored trips live: one YAML file each, under
/// `$XDG_DATA_HOME/tripmate/trips` (typically
/// `~/.local/share/tripmate/trips`).
///
/// Not configurable. The XDG spec exists so that state lands
/// somewhere predictable, and a setting would only invite it to end
/// up somewhere else. This is the one directory tripmate writes to;
/// mailsift's stay read-only.
///
/// `None` only when no home directory can be determined at all - the
/// `xdg` crate falls back to the OS user database when `HOME` is
/// unset, so this is rare.
pub fn trips_dir() -> Option<PathBuf> {
    xdg::BaseDirectories::with_prefix("tripmate")
        .get_data_home()
        .map(|d| d.join("trips"))
}

/// The places that count as home.
///
/// Matching is deliberately loose. One city reaches the archive under
/// many names - this data has "London" under 17 spellings, from
/// "London St Pancras Int'l" to a bare "London" - so a `location` is
/// matched as a substring of a place's name, locality or code. That
/// one entry catches every spelling that mentions the town.
///
/// `codes` covers what substrings can't: an airport or station whose
/// name mentions neither the town nor the city, like `LGW` for London
/// or `SVQ` for Seville. Those are compared whole, case-insensitively,
/// against a place's code and name, since a two- or three-letter
/// substring would match far too much.
#[derive(Debug, Default, Deserialize, Clone)]
pub struct Home {
    #[serde(default)]
    pub locations: Vec<String>,
    #[serde(default)]
    pub codes: Vec<String>,
}

impl Home {
    pub fn is_empty(&self) -> bool {
        self.locations.is_empty() && self.codes.is_empty()
    }

    /// Whether a place is one of the configured home locations.
    pub fn matches(&self, place: &crate::model::Place) -> bool {
        let fields: Vec<&str> = [
            place.name.as_deref(),
            place.locality.as_deref(),
            place.code.as_deref(),
        ]
        .into_iter()
        .flatten()
        .collect();

        // Substring, so "London" catches "London St Pancras Int'l".
        if self.locations.iter().any(|loc| {
            let loc = loc.trim().to_lowercase();
            !loc.is_empty()
                && fields
                    .iter()
                    .any(|f| f.to_lowercase().contains(loc.as_str()))
        }) {
            return true;
        }

        // Whole-value, since "LGW" as a substring would match noise.
        self.codes.iter().any(|code| {
            let code = code.trim();
            !code.is_empty() && fields.iter().any(|f| f.trim().eq_ignore_ascii_case(code))
        })
    }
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

/// Config files to try, in order: tripmate's own, then mailsift's.
/// Falling back to mailsift's means an existing setup needs no new
/// file, since the artifact-directory keys are the same.
fn default_paths() -> Vec<PathBuf> {
    let Some(home) = xdg::BaseDirectories::new().get_config_home() else {
        return Vec::new();
    };
    vec![
        home.join("tripmate/config.toml"),
        home.join("mailsift/config.toml"),
    ]
}
