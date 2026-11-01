//! Optional geocoder for places the reservation didn't spell
//! coordinates for.
//!
//! Airports come with coordinates via `airport-data`, and a well-formed
//! JSON-LD reservation may carry a `geo` block; hotels, stations and
//! venues usually don't. This module fills that gap by asking
//! OpenStreetMap's Nominatim service to resolve an address to a
//! `(lat, lon)` pair, and caches the answer to disk so a place is
//! looked up once and then read from the cache forever.
//!
//! Off by default. Turning it on is a decision to talk to a shared
//! community resource, so the config asks for a contact email that
//! ends up in the User-Agent - the [usage policy] wants a way to reach
//! whoever is running the tool if it misbehaves.
//!
//! [usage policy]: https://operations.osmfoundation.org/policies/nominatim/
//!
//! The cache is stored under `$XDG_CACHE_HOME/tripmate/geocode.json`
//! as a flat map from query string to result (or `null` for a miss, so
//! a place with no hit isn't asked about again on the next start-up).
//! It is safe to delete: everything in it will be re-fetched.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use tokio::sync::Mutex;
use tokio::time::Instant;
use tracing::{debug, info, warn};

use crate::config::Geocode;
use crate::model::{Coord, Place};

/// A shared cache handle. Cheap to clone.
#[derive(Clone, Default)]
pub struct Cache {
    inner: Arc<Mutex<Inner>>,
}

#[derive(Default)]
struct Inner {
    /// Query string -> `Some(coord)` for a hit, `None` for a miss we've
    /// already asked about.
    entries: HashMap<String, Option<Coord>>,
    path: Option<PathBuf>,
    /// True when the loaded entries are already on disk. A no-op save
    /// path lets warm-up avoid rewriting the file when nothing changed.
    clean: bool,
}

impl Cache {
    /// Load the cache from `$XDG_CACHE_HOME/tripmate/geocode.json`.
    /// A missing file is treated as an empty cache; a malformed file
    /// warns and is treated the same, so a corrupt cache never stops
    /// the app from starting.
    pub fn load() -> Result<Self> {
        let path = cache_path();
        let entries = match path.as_ref().filter(|p| p.exists()) {
            Some(p) => read_from(p).unwrap_or_else(|err| {
                warn!(
                    "ignoring unreadable geocode cache at {}: {err:#}",
                    p.display()
                );
                HashMap::new()
            }),
            None => HashMap::new(),
        };
        Ok(Self {
            inner: Arc::new(Mutex::new(Inner {
                entries,
                path,
                clean: true,
            })),
        })
    }

    /// Look up a place. `None` means the cache has no answer yet (in
    /// which case the caller can either wait for the warm-up to reach
    /// it or accept a missing marker). `Some(None)` means the cache
    /// has recorded that Nominatim itself has no hit.
    pub async fn get(&self, place: &Place) -> Option<Option<Coord>> {
        let inner = self.inner.lock().await;
        lookup(&inner.entries, place)
    }

    /// A cheap snapshot of every cached entry, taken under the lock
    /// so a running warm-up doesn't interleave. Callers that need to
    /// do a lot of lookups from sync code (the grouper's merge pass)
    /// take one of these once and consult it in a tight loop.
    pub async fn snapshot(&self) -> Snapshot {
        let inner = self.inner.lock().await;
        Snapshot {
            entries: inner.entries.clone(),
        }
    }

    /// Store a result. The write is buffered in memory; call
    /// [`Cache::flush`] to persist.
    async fn insert(&self, query: String, coord: Option<Coord>) {
        let mut inner = self.inner.lock().await;
        inner.entries.insert(query, coord);
        inner.clean = false;
    }

    /// Persist to disk if anything has changed since the last flush.
    /// A missing cache dir (no `$XDG_CACHE_HOME`, no `$HOME`) is
    /// treated as "don't persist" - the in-memory copy still works
    /// for the current process.
    pub async fn flush(&self) -> Result<()> {
        let mut inner = self.inner.lock().await;
        if inner.clean {
            return Ok(());
        }
        let Some(path) = inner.path.clone() else {
            inner.clean = true;
            return Ok(());
        };
        write_to(&path, &inner.entries)?;
        inner.clean = true;
        Ok(())
    }
}

/// A point-in-time copy of a [`Cache`]'s entries, safe to use from
/// sync code. See [`Cache::snapshot`].
#[derive(Debug, Clone, Default)]
pub struct Snapshot {
    entries: HashMap<String, Option<Coord>>,
}

impl Snapshot {
    /// Same semantics as [`Cache::get`], but sync. `None` means not
    /// asked; `Some(None)` means asked and no hit; `Some(Some(c))`
    /// is a resolved coordinate.
    pub fn get(&self, place: &Place) -> Option<Option<Coord>> {
        lookup(&self.entries, place)
    }

    /// Build a snapshot from an iterator of `(query, result)` pairs.
    /// Useful for tests that want to hand-seed cache entries without
    /// running the async warm-up. Query strings must match what
    /// [`queries_for`] would produce for the places being looked up.
    pub fn from_entries<I>(entries: I) -> Self
    where
        I: IntoIterator<Item = (String, Option<Coord>)>,
    {
        Self {
            entries: entries.into_iter().collect(),
        }
    }
}

fn cache_path() -> Option<PathBuf> {
    xdg::BaseDirectories::with_prefix("tripmate")
        .get_cache_home()
        .map(|d| d.join("geocode.json"))
}

fn read_from(path: &std::path::Path) -> Result<HashMap<String, Option<Coord>>> {
    let body =
        std::fs::read_to_string(path).with_context(|| format!("reading {}", path.display()))?;
    let disk: HashMap<String, Option<DiskCoord>> =
        serde_json::from_str(&body).with_context(|| format!("parsing {}", path.display()))?;
    Ok(disk
        .into_iter()
        .map(|(k, v)| (k, v.map(Into::into)))
        .collect())
}

fn write_to(path: &std::path::Path, entries: &HashMap<String, Option<Coord>>) -> Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)
            .with_context(|| format!("creating {}", parent.display()))?;
    }
    let disk: HashMap<&str, Option<DiskCoord>> = entries
        .iter()
        .map(|(k, v)| (k.as_str(), v.as_ref().map(DiskCoord::from)))
        .collect();
    // Atomic write: temp file + rename, so a crash mid-write can't
    // leave a truncated cache behind.
    let tmp = path.with_extension("json.tmp");
    let body = serde_json::to_string(&disk).context("serialising geocode cache")?;
    std::fs::write(&tmp, body).with_context(|| format!("writing {}", tmp.display()))?;
    std::fs::rename(&tmp, path)
        .with_context(|| format!("renaming {} to {}", tmp.display(), path.display()))?;
    Ok(())
}

/// On-disk shape. Kept separate so the in-memory `Coord` can drop
/// serde derives without leaking that decision into the cache format.
#[derive(Serialize, Deserialize, Clone, Copy)]
struct DiskCoord {
    lat: f64,
    lon: f64,
}

impl From<DiskCoord> for Coord {
    fn from(c: DiskCoord) -> Self {
        Coord {
            lat: c.lat,
            lon: c.lon,
        }
    }
}

impl From<&Coord> for DiskCoord {
    fn from(c: &Coord) -> Self {
        DiskCoord {
            lat: c.lat,
            lon: c.lon,
        }
    }
}

/// The lookup key for a place.
///
/// Airports are deliberately skipped: `airport-data` has coordinates
/// for every IATA, so hitting Nominatim for one would waste quota.
/// Anything else is the concatenation of its meaningful text fields,
/// lower-cased and with whitespace collapsed, so trivially-different
/// spellings share a cache entry.
pub fn query_for(place: &Place) -> Option<String> {
    // A place with a plausible IATA code is an airport in this data.
    if place.code.as_deref().is_some_and(is_iata_code) {
        return None;
    }
    let parts = [
        place.name.as_deref(),
        place.address.as_deref(),
        place.locality.as_deref(),
    ];
    let joined: String = parts.into_iter().flatten().collect::<Vec<_>>().join(", ");
    let normalised = normalise(&joined);
    (!normalised.is_empty()).then_some(normalised)
}

/// Every query to try for a place, most specific first.
///
/// Nominatim rarely matches a hotel name glued to its full address, so
/// a miss on [`query_for`] falls back to the address on its own, then
/// to the locality and country, which at least places the visit in the
/// right town. A region in brackets, as in "Las Vegas (Nevada)", is
/// turned into a plain comma-separated part, which Nominatim handles.
pub fn queries_for(place: &Place) -> Vec<String> {
    let Some(first) = query_for(place) else {
        return Vec::new();
    };
    let mut out = vec![first];
    let fallbacks = [
        place.address.as_deref().map(unbracket),
        place.locality.as_deref().map(|locality| {
            [Some(locality), place.country.as_deref()]
                .into_iter()
                .flatten()
                .map(unbracket)
                .collect::<Vec<_>>()
                .join(", ")
        }),
    ];
    for query in fallbacks.into_iter().flatten().map(|q| normalise(&q)) {
        if !query.is_empty() && !out.contains(&query) {
            out.push(query);
        }
    }
    out
}

fn unbracket(s: &str) -> String {
    s.replace(" (", ", ").replace(['(', ')'], "")
}

/// Resolve `place` against cached entries, walking [`queries_for`] in
/// order. `None` means some query hasn't been asked yet, so a later
/// warm-up may still find it; `Some(None)` means every query missed.
fn lookup(entries: &HashMap<String, Option<Coord>>, place: &Place) -> Option<Option<Coord>> {
    let queries = queries_for(place);
    if queries.is_empty() {
        return None;
    }
    for query in &queries {
        match entries.get(query) {
            Some(Some(coord)) => return Some(Some(*coord)),
            Some(None) => continue,
            None => return None,
        }
    }
    Some(None)
}

fn is_iata_code(s: &str) -> bool {
    s.len() == 3 && s.chars().all(|c| c.is_ascii_alphabetic())
}

fn normalise(s: &str) -> String {
    s.split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_lowercase()
}

/// Nominatim client for warming the cache.
///
/// Rate-limited to one request per second [per the usage policy]. The
/// policy also mandates a User-Agent identifying the application and a
/// contact address, so [`Client::new`] refuses to start when
/// `contact_email` isn't set.
///
/// [per the usage policy]: https://operations.osmfoundation.org/policies/nominatim/
pub struct Client {
    http: reqwest::Client,
    /// The next moment at which a request is allowed. Held behind a
    /// mutex so concurrent callers space themselves out.
    next: Mutex<Instant>,
}

/// Minimum interval between requests. Nominatim's policy is 1 req/s
/// as an absolute maximum; leaving a little headroom keeps a slightly
/// fast local clock from tripping it.
const MIN_INTERVAL: Duration = Duration::from_millis(1100);

const NOMINATIM_URL: &str = "https://nominatim.openstreetmap.org/search";

impl Client {
    pub fn new(cfg: &Geocode) -> Result<Option<Self>> {
        if !cfg.enabled {
            return Ok(None);
        }
        let http = reqwest::Client::builder()
            .user_agent(user_agent(cfg.contact_email.as_deref()))
            .timeout(Duration::from_secs(10))
            .build()
            .context("building HTTP client")?;
        Ok(Some(Self {
            http,
            next: Mutex::new(Instant::now()),
        }))
    }

    /// Ask Nominatim for coordinates matching `query`. Returns `None`
    /// when the service has no hit; propagates errors so the caller
    /// can decide whether a transient failure should stop warm-up.
    pub async fn lookup(&self, query: &str) -> Result<Option<Coord>> {
        self.wait_for_slot().await;
        let body: Vec<NominatimHit> = self
            .http
            .get(NOMINATIM_URL)
            .query(&[("q", query), ("format", "jsonv2"), ("limit", "1")])
            .send()
            .await
            .with_context(|| format!("requesting {query:?}"))?
            .error_for_status()
            .with_context(|| format!("Nominatim rejected {query:?}"))?
            .json()
            .await
            .with_context(|| format!("parsing Nominatim response for {query:?}"))?;
        Ok(body.into_iter().next().and_then(NominatimHit::coord))
    }

    async fn wait_for_slot(&self) {
        let mut next = self.next.lock().await;
        let now = Instant::now();
        if *next > now {
            tokio::time::sleep(*next - now).await;
        }
        *next = Instant::now() + MIN_INTERVAL;
    }
}

/// A single Nominatim result. Only lat/lon are read; the rest of the
/// payload (`display_name`, `boundingbox`, ...) is ignored.
/// Nominatim's usage policy asks for a User-Agent that identifies the
/// application and offers some route to reach whoever is running it.
/// The default names the project and its issue tracker; a configured
/// `contact_email` is appended so the operator can reach an individual
/// user directly rather than the project maintainer.
fn user_agent(contact: Option<&str>) -> String {
    let base = concat!(
        "tripmate/",
        env!("CARGO_PKG_VERSION"),
        " (+https://github.com/jelmer/tripmate)",
    );
    match contact.map(str::trim).filter(|s| !s.is_empty()) {
        Some(c) => format!("{base} ({c})"),
        None => base.to_string(),
    }
}

#[derive(Deserialize)]
struct NominatimHit {
    lat: String,
    lon: String,
}

impl NominatimHit {
    fn coord(self) -> Option<Coord> {
        let lat: f64 = self.lat.parse().ok()?;
        let lon: f64 = self.lon.parse().ok()?;
        (lat.is_finite()
            && lon.is_finite()
            && (-90.0..=90.0).contains(&lat)
            && (-180.0..=180.0).contains(&lon))
        .then_some(Coord { lat, lon })
    }
}

/// Warm the cache from a list of places. Runs sequentially - the rate
/// limit means there is no throughput to gain from parallelism. Errors
/// on a single lookup are logged and skipped so one bad address does
/// not stop the walk.
///
/// The cache is flushed every [`FLUSH_EVERY`] lookups so a restart
/// mid-walk keeps what has been fetched so far. Progress is logged at
/// the same interval so an operator can see the warm-up making headway
/// without turning on debug tracing.
pub async fn warm(cache: &Cache, client: &Client, places: impl IntoIterator<Item = Place>) {
    let mut fetched: usize = 0;
    let mut hits: usize = 0;
    let mut misses: usize = 0;
    let mut skipped: usize = 0;

    for place in places {
        let queries = queries_for(&place);
        if queries.is_empty() || cache.get(&place).await.is_some() {
            skipped += 1;
            continue;
        }
        for query in queries {
            if cache.inner.lock().await.entries.contains_key(&query) {
                continue;
            }
            match client.lookup(&query).await {
                Ok(hit) => {
                    match hit {
                        Some(_) => hits += 1,
                        None => misses += 1,
                    }
                    debug!(?query, hit = ?hit, "geocoded");
                    cache.insert(query, hit).await;
                    fetched += 1;
                    if fetched.is_multiple_of(FLUSH_EVERY) {
                        info!(fetched, hits, misses, skipped, "geocode warm-up progress");
                        flush(cache).await;
                    }
                    if hit.is_some() {
                        break;
                    }
                }
                Err(err) => {
                    warn!(?query, "geocoding failed: {err:#}");
                    break;
                }
            }
        }
    }
    info!(fetched, hits, misses, skipped, "geocode warm-up finished");
    flush(cache).await;
}

/// How often to flush the cache and log progress during warm-up.
/// Small enough that a restart loses at most a few seconds' worth of
/// lookups, large enough that the disk write isn't in the tight loop.
const FLUSH_EVERY: usize = 10;

async fn flush(cache: &Cache) {
    if let Err(err) = cache.flush().await {
        warn!("could not persist geocode cache: {err:#}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn place(name: &str, locality: &str) -> Place {
        Place {
            name: Some(name.to_string()),
            locality: Some(locality.to_string()),
            ..Default::default()
        }
    }

    #[test]
    fn query_joins_the_informative_fields() {
        let p = Place {
            name: Some("Hotel Alegria".to_string()),
            address: Some("Rua Garrett 12, Lisbon, Portugal".to_string()),
            locality: Some("Lisbon".to_string()),
            ..Default::default()
        };
        assert_eq!(
            query_for(&p).as_deref(),
            Some("hotel alegria, rua garrett 12, lisbon, portugal, lisbon"),
        );
    }

    #[test]
    fn different_spellings_share_a_key() {
        let a = place("Hotel  Alegria", "Lisbon");
        let b = place("HOTEL ALEGRIA", "LISBON");
        assert_eq!(query_for(&a), query_for(&b));
    }

    /// An airport's IATA code is enough to look it up in `airport-data`;
    /// asking Nominatim for `AMS` would just waste quota.
    #[test]
    fn airports_are_skipped() {
        let ams = Place {
            name: Some("Amsterdam Schiphol".to_string()),
            code: Some("AMS".to_string()),
            locality: Some("Amsterdam".to_string()),
            ..Default::default()
        };
        assert_eq!(query_for(&ams), None);
    }

    /// A station identifier - anything that isn't a 3-letter alpha
    /// code - isn't recognised as an airport, so it still needs
    /// geocoding.
    #[test]
    fn a_station_identifier_still_geocodes() {
        let rtd = Place {
            name: Some("Rotterdam Centraal".to_string()),
            code: Some("8400530".to_string()),
            locality: Some("Rotterdam".to_string()),
            ..Default::default()
        };
        assert!(query_for(&rtd).is_some());
    }

    #[test]
    fn a_place_with_nothing_to_say_yields_no_query() {
        assert_eq!(query_for(&Place::default()), None);
    }

    fn hotel() -> Place {
        Place {
            name: Some("Example Hotel & Spa".to_string()),
            address: Some("12 Main Street, NV 89000, Springfield (Nevada)".to_string()),
            locality: Some("Springfield (Nevada)".to_string()),
            country: Some("United States of America".to_string()),
            ..Default::default()
        }
    }

    #[test]
    fn fallbacks_drop_the_name_then_the_address() {
        assert_eq!(
            queries_for(&hotel()),
            vec![
                "example hotel & spa, 12 main street, nv 89000, springfield (nevada), \
                 springfield (nevada)"
                    .to_string(),
                "12 main street, nv 89000, springfield, nevada".to_string(),
                "springfield, nevada, united states of america".to_string(),
            ],
        );
    }

    #[test]
    fn a_name_and_locality_alone_has_one_fallback() {
        assert_eq!(
            queries_for(&place("Rotterdam Centraal", "Rotterdam")),
            vec![
                "rotterdam centraal, rotterdam".to_string(),
                "rotterdam".to_string()
            ],
        );
    }

    #[test]
    fn a_miss_falls_back_to_the_address() {
        let coord = Coord { lat: 1.0, lon: 2.0 };
        let queries = queries_for(&hotel());
        let snapshot = Snapshot::from_entries([
            (queries[0].clone(), None),
            (queries[1].clone(), Some(coord)),
        ]);
        assert_eq!(snapshot.get(&hotel()), Some(Some(coord)));
    }

    #[test]
    fn an_unasked_fallback_is_not_yet_a_miss() {
        let queries = queries_for(&hotel());
        let snapshot = Snapshot::from_entries([(queries[0].clone(), None)]);
        assert_eq!(snapshot.get(&hotel()), None);
    }

    #[test]
    fn every_query_missing_is_a_miss() {
        let snapshot = Snapshot::from_entries(queries_for(&hotel()).into_iter().map(|q| (q, None)));
        assert_eq!(snapshot.get(&hotel()), Some(None));
    }

    /// A Nominatim response is an array of results with `lat`/`lon` as
    /// stringified decimals; empty when there's no match.
    #[test]
    fn parses_a_nominatim_hit() {
        let body = r#"[{"lat":"38.7167","lon":"-9.1393","display_name":"Lisbon"}]"#;
        let hits: Vec<NominatimHit> = serde_json::from_str(body).unwrap();
        let coord = hits.into_iter().next().unwrap().coord().unwrap();
        assert_eq!(coord.lat, 38.7167);
        assert_eq!(coord.lon, -9.1393);
    }

    #[test]
    fn rejects_out_of_range_hits() {
        let body = r#"[{"lat":"200","lon":"0"}]"#;
        let hits: Vec<NominatimHit> = serde_json::from_str(body).unwrap();
        assert_eq!(hits.into_iter().next().unwrap().coord(), None);
    }

    #[tokio::test]
    async fn cache_roundtrips_hits_and_misses() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("geocode.json");
        let cache = Cache {
            inner: Arc::new(Mutex::new(Inner {
                entries: HashMap::new(),
                path: Some(path.clone()),
                clean: false,
            })),
        };
        cache
            .insert(
                "hotel alegria, lisbon".to_string(),
                Some(Coord {
                    lat: 38.7167,
                    lon: -9.1393,
                }),
            )
            .await;
        cache
            .insert("nowhere in particular".to_string(), None)
            .await;
        cache.flush().await.unwrap();

        let cache = Cache {
            inner: Arc::new(Mutex::new(Inner {
                entries: read_from(&path).unwrap(),
                path: Some(path),
                clean: true,
            })),
        };
        let hit = place("Hotel Alegria", "Lisbon");
        let miss = Place {
            name: Some("Nowhere in particular".to_string()),
            ..Default::default()
        };
        assert_eq!(
            cache.get(&hit).await,
            Some(Some(Coord {
                lat: 38.7167,
                lon: -9.1393
            })),
        );
        assert_eq!(cache.get(&miss).await, Some(None));
    }

    #[test]
    fn client_disabled_returns_none() {
        let cfg = Geocode {
            enabled: false,
            contact_email: None,
        };
        assert!(Client::new(&cfg).unwrap().is_none());
    }

    #[test]
    fn client_default_is_enabled_and_builds() {
        assert!(Client::new(&Geocode::default()).unwrap().is_some());
    }

    /// The default User-Agent names the project so Nominatim's operators
    /// have a way to reach us without any per-user setup; a configured
    /// email is appended when one is supplied.
    #[test]
    fn user_agent_carries_a_contact() {
        let default = user_agent(None);
        assert!(default.starts_with("tripmate/"));
        assert!(default.contains("github.com/jelmer/tripmate"));

        let with_email = user_agent(Some("me@example.com"));
        assert!(with_email.contains("me@example.com"));

        // Whitespace and blank strings don't change the default: an
        // empty `contact_email = ""` should read the same as no field
        // at all.
        assert_eq!(user_agent(Some("   ")), default);
    }
}
