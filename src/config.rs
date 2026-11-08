//! Where to find mailsift's artifact directories.
//!
//! The keys deliberately match mailsift's own `config.toml`
//! (`reservations_dir`, `tickets_dir`), so pointing wayfare at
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
    /// Who "you" are on the tickets. Used to tell your bookings apart
    /// from those of anyone else on the same trip.
    #[serde(default)]
    pub user: User,
    /// Live flight-status lookups. Off unless an API key is set.
    #[serde(default)]
    pub flight_status: FlightStatus,
    /// Nominatim-backed geocoding for places whose reservation didn't
    /// carry coordinates. On by default; the User-Agent already names
    /// the project so [Nominatim's usage policy] is satisfied without
    /// any setup.
    ///
    /// [Nominatim's usage policy]: https://operations.osmfoundation.org/policies/nominatim/
    #[serde(default)]
    pub geocode: Geocode,
    /// Fetching tickets a booking links to rather than carries, so they
    /// open offline. See [`crate::ticket_image`]. On by default.
    #[serde(default)]
    pub ticket_image_cache: TicketImageCache,
}

#[derive(Debug, Deserialize, Clone)]
pub struct TicketImageCache {
    #[serde(default = "default_true")]
    pub enabled: bool,
    /// The most often a cached ticket is fetched again, which it is
    /// in the last hours before its journey and during it. Also how
    /// often wayfare looks for new ones.
    #[serde(default = "default_min_refresh_minutes")]
    pub min_refresh_minutes: u32,
    /// The least often a cached ticket is fetched again, for journeys
    /// months off. In between, the interval is a tenth of the time
    /// until the journey.
    #[serde(default = "default_max_refresh_minutes")]
    pub max_refresh_minutes: u32,
}

impl Default for TicketImageCache {
    fn default() -> Self {
        Self {
            enabled: true,
            min_refresh_minutes: default_min_refresh_minutes(),
            max_refresh_minutes: default_max_refresh_minutes(),
        }
    }
}

impl TicketImageCache {
    pub fn refresh(&self) -> anyhow::Result<crate::ticket_image::Refresh> {
        crate::ticket_image::Refresh::new(
            chrono::TimeDelta::minutes(self.min_refresh_minutes.into()),
            chrono::TimeDelta::minutes(self.max_refresh_minutes.into()),
        )
        .context("[ticket_image_cache]")
    }
}

fn default_min_refresh_minutes() -> u32 {
    60
}

fn default_max_refresh_minutes() -> u32 {
    7 * 24 * 60
}

/// Configuration for the live flight-status feature.
///
/// The feature is entirely opt-in: with no `api_key`, wayfare makes no
/// outbound calls and the timeline renders as before. When a key is
/// set, the trip page fetches status for flights whose scheduled
/// departure falls within `lookahead_hours` of now, and shows a small
/// pill next to each.
#[derive(Debug, Deserialize, Clone)]
pub struct FlightStatus {
    /// AeroDataBox API key from RapidAPI. Absent means the feature is
    /// off, no calls are made, and no pills are rendered.
    #[serde(default)]
    pub api_key: Option<String>,
    /// How long a cached lookup stays fresh before it is refetched.
    /// Short enough to catch a live delay, long enough that repeated
    /// page loads don't burn the free-tier quota.
    #[serde(default = "default_ttl_minutes")]
    pub cache_ttl_minutes: u32,
    /// How far ahead of now to bother looking up. Flights further out
    /// don't have live status yet, and flights further in the past are
    /// history the user doesn't need us to spend API calls on.
    #[serde(default = "default_lookahead_hours")]
    pub lookahead_hours: u32,
}

fn default_ttl_minutes() -> u32 {
    10
}

fn default_lookahead_hours() -> u32 {
    24
}

impl Default for FlightStatus {
    fn default() -> Self {
        Self {
            api_key: None,
            cache_ttl_minutes: default_ttl_minutes(),
            lookahead_hours: default_lookahead_hours(),
        }
    }
}

impl FlightStatus {
    /// The API key, if the feature is on. Without a key we can't call
    /// the provider, so there's nothing to render either - returning
    /// the key rather than a bool keeps the check and the value that
    /// depends on it from drifting apart.
    pub fn api_key(&self) -> Option<&str> {
        self.api_key
            .as_deref()
            .map(str::trim)
            .filter(|k| !k.is_empty())
    }
}

/// Where cached flight-status lookups live: one JSON file per
/// (flight number, date) pair under
/// `$XDG_CACHE_HOME/wayfare/flight-status`.
pub fn flight_status_cache_dir() -> Option<PathBuf> {
    xdg::BaseDirectories::with_prefix("wayfare")
        .get_cache_home()
        .map(|d| d.join("flight-status"))
}

/// Whether to fill in missing coordinates by calling out to OpenStreetMap's
/// Nominatim service, and (optionally) how to identify ourselves when we do.
#[derive(Debug, Deserialize, Clone)]
pub struct Geocode {
    #[serde(default = "default_true")]
    pub enabled: bool,
    /// Appended to the User-Agent when set, so the Nominatim operators
    /// have a way to reach the specific person running this instance
    /// (rather than the project's maintainer). Optional: the default
    /// User-Agent already points to the project's issue tracker.
    #[serde(default)]
    pub contact_email: Option<String>,
}

impl Default for Geocode {
    fn default() -> Self {
        Self {
            enabled: true,
            contact_email: None,
        }
    }
}

fn default_true() -> bool {
    true
}

/// Where the stored trips live: one YAML file each, under
/// `$XDG_DATA_HOME/wayfare/trips` (typically
/// `~/.local/share/wayfare/trips`).
///
/// Not configurable. The XDG spec exists so that state lands
/// somewhere predictable, and a setting would only invite it to end
/// up somewhere else. This is the one directory wayfare writes to;
/// mailsift's stay read-only.
///
/// `None` only when no home directory can be determined at all - the
/// `xdg` crate falls back to the OS user database when `HOME` is
/// unset, so this is rare.
pub fn trips_dir() -> Option<PathBuf> {
    xdg::BaseDirectories::with_prefix("wayfare")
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
    /// Resolved coordinates for the entries in `locations` and
    /// `codes`. Not deserialised from the config; filled in via
    /// [`Home::with_resolved_coords`] once the geocode cache exists.
    /// Left empty when no coord lookup is available, in which case
    /// [`Home::matches`] falls back to the substring rules.
    #[serde(skip)]
    pub coords: Vec<crate::model::Coord>,
}

/// Radius in km around each configured home coordinate that counts
/// as home. Wide enough for London's metropolitan sprawl - Heathrow
/// to Marylebone is ~25 km, Gatwick to central London is ~40 km -
/// without reaching into neighbouring cities.
pub const HOME_RADIUS_KM: f64 = 40.0;

impl Home {
    pub fn is_empty(&self) -> bool {
        self.locations.is_empty() && self.codes.is_empty()
    }

    /// Return a copy of `self` with `coords` filled in from the
    /// bundled airport data (for `codes`) and the geocode
    /// `snapshot` (for `locations`). Anything that doesn't resolve
    /// falls through to the substring rules at [`matches`] time, so
    /// an empty snapshot is safe.
    pub fn with_resolved_coords(&self, snapshot: &crate::geocode::Snapshot) -> Self {
        let mut coords: Vec<crate::model::Coord> = Vec::new();
        for code in &self.codes {
            let code = code.trim().to_ascii_uppercase();
            if code.is_empty() {
                continue;
            }
            if let Some(c) = airport_coord(&code) {
                coords.push(c);
            }
        }
        for location in &self.locations {
            let location = location.trim();
            if location.is_empty() {
                continue;
            }
            // Build a Place that carries this location as both name
            // and locality, so the snapshot's queries match how the
            // warm-up recorded them.
            let stand_in = crate::model::Place {
                name: Some(location.to_string()),
                locality: Some(location.to_string()),
                ..Default::default()
            };
            if let Some(Some(c)) = snapshot.get(&stand_in) {
                coords.push(c);
            }
        }
        Self {
            locations: self.locations.clone(),
            codes: self.codes.clone(),
            coords,
        }
    }

    /// Whether a place is one of the configured home locations.
    ///
    /// Coordinate match wins when both sides resolve: a place
    /// within [`HOME_RADIUS_KM`] of any home coord is home,
    /// regardless of what its name says. That's what catches "West
    /// Hampstead Thameslink" and "Marylebone" as London even
    /// though neither string mentions the town.
    ///
    /// Falls back to the substring rules when either side hasn't
    /// been geocoded: `locations` are matched as substrings of the
    /// place's name/locality/code/address, `codes` are matched
    /// whole against name/locality/code. Case-insensitive
    /// throughout.
    pub fn matches(
        &self,
        place: &crate::model::Place,
        snapshot: &crate::geocode::Snapshot,
    ) -> bool {
        if !self.coords.is_empty()
            && let Some(place_coord) = crate::map::coord_of(place, snapshot)
            && self
                .coords
                .iter()
                .any(|home| place_coord.distance_km(home) <= HOME_RADIUS_KM)
        {
            return true;
        }

        let scalar_fields: Vec<&str> = [
            place.name.as_deref(),
            place.locality.as_deref(),
            place.code.as_deref(),
        ]
        .into_iter()
        .flatten()
        .collect();

        // Substring matching runs over address too, since a lot of
        // extractors carry the town in the address string but not in
        // the locality field (BA puts "London" in `address` on LHR).
        // For whole-string `codes`, matching an address wouldn't help
        // and could false-match on a numeric prefix, so it stays out.
        let substring_fields: Vec<&str> = scalar_fields
            .iter()
            .copied()
            .chain(place.address.as_deref())
            .collect();

        // Substring, so "London" catches "London St Pancras Int'l".
        if self.locations.iter().any(|loc| {
            let loc = loc.trim().to_lowercase();
            !loc.is_empty()
                && substring_fields
                    .iter()
                    .any(|f| f.to_lowercase().contains(loc.as_str()))
        }) {
            return true;
        }

        // Whole-value, since "LGW" as a substring would match noise.
        self.codes.iter().any(|code| {
            let code = code.trim();
            !code.is_empty()
                && scalar_fields
                    .iter()
                    .any(|f| f.trim().eq_ignore_ascii_case(code))
        })
    }
}

fn airport_coord(code: &str) -> Option<crate::model::Coord> {
    static DATA: std::sync::OnceLock<airport_data::AirportData> = std::sync::OnceLock::new();
    let data = DATA.get_or_init(airport_data::AirportData::new);
    let airport = data.get_airport_by_iata(code).ok()?;
    Some(crate::model::Coord {
        lat: airport.latitude,
        lon: airport.longitude,
    })
}

/// Names the user goes by on tickets.
///
/// Airline PNRs, boarding passes and hotel confirmations spell names
/// half a dozen different ways: `Jelmer Vernooij`, `VERNOOIJ/JELMER`,
/// `J Vernooij`, `Vernooij, Jelmer`. Rather than list every spelling,
/// entries are matched as case-insensitive tokens: a configured
/// `Jelmer` is a hit against any of those. Adding a surname on its
/// own catches records that only carry it. A configured full name
/// matches when every word of it appears in the traveller's name.
///
/// Some extractors identify the traveller by email address rather
/// than by name, so `emails` lists the addresses the user books
/// under. Those are compared whole and case-insensitively, not as
/// tokens: an address is a single opaque identifier, and substring
/// matching would let `jelmer@jelmer.uk` hit
/// `jelmer@jelmer.uk.example.net`.
///
/// When no names are configured, the GECOS field for the current OS
/// user is used - the "real name" set at account creation. That
/// covers the common case (one user, one account, name matches
/// what's on their tickets) without asking for any setup at all.
#[derive(Debug, Default, Deserialize, Clone)]
pub struct User {
    #[serde(default)]
    pub names: Vec<String>,
    #[serde(default)]
    pub emails: Vec<String>,
}

impl User {
    /// Fill in a default `names` from the OS user's GECOS field when
    /// none was configured. Silently leaves an empty list on systems
    /// without `/etc/passwd`, on containers where the user is missing,
    /// or when the field itself is blank; the caller then falls back
    /// to treating every traveller as an "other".
    pub fn with_gecos_default(mut self) -> Self {
        if self.names.is_empty()
            && let Some(name) = gecos_name()
        {
            self.names.push(name);
        }
        self
    }

    pub fn is_empty(&self) -> bool {
        self.names.is_empty() && self.emails.is_empty()
    }

    /// Whether `name` looks like one of the configured user names.
    ///
    /// Each configured entry is split on whitespace, commas and
    /// slashes into tokens; a candidate matches when every token
    /// appears (as a case-insensitive substring) somewhere in it. So
    /// `Jelmer Vernooij` in the config matches `VERNOOIJ/JELMER`,
    /// `Vernooij, Jelmer` and `J Vernooij`, but not a bare `Jelmer
    /// Ashton` who shares only one name.
    ///
    /// A configured email address matches only a candidate equal to
    /// it, ignoring case and surrounding space. Addresses are
    /// identifiers rather than names, so no token or substring
    /// matching applies to them.
    pub fn matches(&self, name: &str) -> bool {
        if self
            .emails
            .iter()
            .any(|configured| crate::email::same_address(configured, name))
        {
            return true;
        }
        let candidate = name.to_lowercase();
        self.names.iter().any(|configured| {
            let tokens: Vec<String> = configured
                .split(|c: char| c.is_whitespace() || c == ',' || c == '/')
                .map(|t| t.trim().to_lowercase())
                .filter(|t| !t.is_empty())
                .collect();
            !tokens.is_empty() && tokens.iter().all(|t| candidate.contains(t.as_str()))
        })
    }
}

/// The GECOS "real name" field for the current OS user, via the
/// `pwd` crate's safe wrapper around `getpwuid`. GECOS is by
/// convention `Full Name,Office,Phone,...`, so only the first
/// comma-separated component is kept.
///
/// `None` when there is no matching passwd entry, when the field is
/// blank, or on a platform where `pwd` can't reach a user database -
/// in each case the caller falls back to "no configured names".
#[cfg(unix)]
fn gecos_name() -> Option<String> {
    let entry = pwd::Passwd::current_user()?;
    let gecos = entry.gecos?;
    let name = gecos.split(',').next()?.trim();
    (!name.is_empty()).then(|| name.to_string())
}

#[cfg(not(unix))]
fn gecos_name() -> Option<String> {
    None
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
    /// there isn't one. Checks wayfare's own config first, then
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

/// Config files to try, in order: wayfare's own, then mailsift's.
/// Falling back to mailsift's means an existing setup needs no new
/// file, since the artifact-directory keys are the same.
fn default_paths() -> Vec<PathBuf> {
    let Some(home) = xdg::BaseDirectories::new().get_config_home() else {
        return Vec::new();
    };
    vec![
        home.join("wayfare/config.toml"),
        home.join("mailsift/config.toml"),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    fn user(names: &[&str]) -> User {
        User {
            names: names.iter().map(|s| (*s).to_string()).collect(),
            emails: Vec::new(),
        }
    }

    #[test]
    fn matches_case_insensitively() {
        assert!(user(&["Jelmer"]).matches("JELMER VERNOOIJ"));
        assert!(user(&["Jelmer"]).matches("jelmer"));
        assert!(!user(&["Jelmer"]).matches("Ada Lovelace"));
    }

    /// Airlines print `VERNOOIJ/JELMER` and hotels write
    /// `Vernooij, Jelmer`; a configured full name should read them
    /// as the same person as `Jelmer Vernooij`.
    #[test]
    fn matches_across_common_name_orderings() {
        let u = user(&["Jelmer Vernooij"]);
        assert!(u.matches("Jelmer Vernooij"));
        assert!(u.matches("VERNOOIJ/JELMER"));
        assert!(u.matches("Vernooij, Jelmer"));
        assert!(!u.matches("Jelmer Ashton"));
    }

    /// Some extractors put the booking under the traveller's email
    /// address instead of their name, so a configured address has to
    /// match it regardless of the case either side is written in.
    #[test]
    fn matches_a_configured_email_address() {
        let u = User {
            names: Vec::new(),
            emails: vec!["jelmer@jelmer.uk".to_string()],
        };
        assert!(u.matches("JELMER@JELMER.UK"));
        assert!(u.matches("jelmer@jelmer.uk"));
        assert!(u.matches(" jelmer@jelmer.uk "));
        assert!(!u.matches("someone-else@example.com"));
    }

    /// Addresses are identifiers, not names: matching them as
    /// substrings the way names are matched would let a lookalike
    /// domain read as the user.
    #[test]
    fn email_matching_is_not_a_substring_match() {
        let u = User {
            names: Vec::new(),
            emails: vec!["jelmer@jelmer.uk".to_string()],
        };
        assert!(!u.matches("jelmer@jelmer.uk.example.net"));
        assert!(!u.matches("not-jelmer@jelmer.uk"));
    }

    /// An email-only config still identifies the user, so traveller
    /// filtering has to stay switched on.
    #[test]
    fn a_user_with_only_an_email_is_not_empty() {
        let u = User {
            names: Vec::new(),
            emails: vec!["jelmer@jelmer.uk".to_string()],
        };
        assert!(!u.is_empty());
    }

    #[test]
    fn empty_user_matches_nothing() {
        assert!(!User::default().matches("Jelmer"));
        assert!(User::default().is_empty());
    }

    /// The GECOS fallback should not overwrite a configured list, so
    /// an explicit `names = []` in the TOML stays empty when the user
    /// meant "no configured names".
    #[test]
    fn with_gecos_default_leaves_a_configured_list_alone() {
        let u = user(&["Ada"]).with_gecos_default();
        assert_eq!(u.names, vec!["Ada".to_string()]);
    }

    fn home_with(locations: &[&str], codes: &[&str]) -> Home {
        Home {
            locations: locations.iter().map(|s| (*s).to_string()).collect(),
            codes: codes.iter().map(|s| (*s).to_string()).collect(),
            coords: Vec::new(),
        }
    }

    /// Some extractors put the town in the `address` field but leave
    /// `locality` blank (BA does this on airports: `name: "Heathrow"`,
    /// `address: "London"`). A home configured as `["London"]` has to
    /// catch that or every BA flight home reads as an away trip.
    #[test]
    fn home_matches_a_town_in_the_address() {
        let heathrow = crate::model::Place {
            name: Some("Heathrow".to_string()),
            address: Some("London".to_string()),
            ..Default::default()
        };
        assert!(
            home_with(&["London"], &[]).matches(&heathrow, &crate::geocode::Snapshot::default())
        );
    }

    /// The `codes` list keeps its whole-string rule - we don't want
    /// a three-letter airport code accidentally matching part of a
    /// street address.
    #[test]
    fn home_codes_still_ignore_the_address() {
        let numeric_address = crate::model::Place {
            name: Some("Somewhere".to_string()),
            address: Some("100 High Street, Camden".to_string()),
            ..Default::default()
        };
        assert!(
            !home_with(&[], &["100"])
                .matches(&numeric_address, &crate::geocode::Snapshot::default())
        );
    }

    /// A place with a known coordinate matches home when it falls
    /// inside HOME_RADIUS_KM of a home coordinate - catches
    /// "Marylebone" and "West Hampstead Thameslink" as London
    /// without the user having to enumerate every station name.
    #[test]
    fn home_matches_by_coordinate_proximity() {
        // A home whose LHR entry resolves via airport-data.
        let mut home = home_with(&[], &["LHR"]);
        home = home.with_resolved_coords(&crate::geocode::Snapshot::default());
        assert!(
            !home.coords.is_empty(),
            "LHR should resolve via airport-data"
        );
        // Central London (Marylebone-ish), ~20 km from Heathrow.
        let marylebone = crate::model::Place {
            name: Some("Marylebone".to_string()),
            coord: Some(crate::model::Coord {
                lat: 51.5223,
                lon: -0.1633,
            }),
            ..Default::default()
        };
        assert!(home.matches(&marylebone, &crate::geocode::Snapshot::default()));

        // Somewhere well outside 40 km, e.g. Cambridge - shouldn't
        // match.
        let cambridge = crate::model::Place {
            name: Some("Cambridge".to_string()),
            coord: Some(crate::model::Coord {
                lat: 52.2053,
                lon: 0.1218,
            }),
            ..Default::default()
        };
        assert!(!home.matches(&cambridge, &crate::geocode::Snapshot::default()));
    }

    #[test]
    fn ticket_image_refresh_bounds_come_from_the_config() {
        let config: Config = toml::from_str(
            "[ticket_image_cache]\nmin_refresh_minutes = 30\nmax_refresh_minutes = 1440\n",
        )
        .unwrap();
        assert_eq!(
            config.ticket_image_cache.refresh().unwrap(),
            crate::ticket_image::Refresh {
                min: chrono::TimeDelta::minutes(30),
                max: chrono::TimeDelta::minutes(1440),
            }
        );
        assert_eq!(
            Config::default().ticket_image_cache.refresh().unwrap(),
            crate::ticket_image::Refresh::default()
        );

        let backwards: Config = toml::from_str(
            "[ticket_image_cache]\nmin_refresh_minutes = 600\nmax_refresh_minutes = 60\n",
        )
        .unwrap();
        assert!(backwards.ticket_image_cache.refresh().is_err());
    }
}
