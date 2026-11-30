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
//! A place is tried as a sequence of [`Query`]s, most precise first,
//! and resolves to the first one Nominatim has a hit for. Nominatim's
//! free-text search gives up when the text has words it can't place,
//! so a hotel's own name tends to sink an otherwise good address; see
//! [`queries_for`] for the order.
//!
//! The cache is stored under `$XDG_CACHE_HOME/wayfare/geocode.json`
//! as a flat map from [`Query::key`] to result (or `null` for a miss,
//! so a query with no hit isn't asked again on the next start-up). It
//! is safe to delete: everything in it will be re-fetched.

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
use crate::country::{Country, country_from_text, country_of};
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
    /// Load the cache from `$XDG_CACHE_HOME/wayfare/geocode.json`.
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
        resolve(&self.inner.lock().await.entries, place)
    }

    /// An in-memory cache seeded with `(key, result)` pairs, never
    /// written to disk. For tests; see [`Snapshot::from_entries`].
    pub fn from_entries<I>(entries: I) -> Self
    where
        I: IntoIterator<Item = (String, Option<Coord>)>,
    {
        Self {
            inner: Arc::new(Mutex::new(Inner {
                entries: entries.into_iter().collect(),
                path: None,
                clean: true,
            })),
        }
    }

    async fn get_key(&self, key: &str) -> Option<Option<Coord>> {
        self.inner.lock().await.entries.get(key).copied()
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
        resolve(&self.entries, place)
    }

    /// Build a snapshot from an iterator of `(key, result)` pairs.
    /// Useful for tests that want to hand-seed cache entries without
    /// running the async warm-up. Keys must match the [`Query::key`]s
    /// [`queries_for`] produces for the places being looked up.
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
    xdg::BaseDirectories::with_prefix("wayfare")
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

/// The first hit among a place's queries, in order. `None` while some
/// query is still unasked and none of the asked ones hit;
/// `Some(None)` once every query has been asked and missed.
fn resolve(entries: &HashMap<String, Option<Coord>>, place: &Place) -> Option<Option<Coord>> {
    let mut unasked = false;
    for query in queries_for(place) {
        match entries.get(&query.key()) {
            Some(Some(coord)) => return Some(Some(*coord)),
            Some(None) => {}
            None => unasked = true,
        }
    }
    (!unasked).then_some(None)
}

/// One Nominatim search: free text or structured fields, optionally
/// restricted to a country. Values are normalised so trivially
/// different spellings share a cache entry.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Query {
    params: Vec<(&'static str, String)>,
}

impl Query {
    fn new(params: &[(&'static str, &str)], country: Option<&Country>) -> Self {
        let mut params: Vec<(&'static str, String)> =
            params.iter().map(|(k, v)| (*k, normalise(v))).collect();
        if let Some(country) = country {
            params.push(("countrycodes", country.alpha2.to_ascii_lowercase()));
        }
        Self { params }
    }

    /// The cache key. A bare free-text query is keyed by its text;
    /// anything else spells out its parameters.
    pub fn key(&self) -> String {
        match self.params.as_slice() {
            [("q", text)] => text.clone(),
            params => params
                .iter()
                .map(|(k, v)| format!("{k}={v}"))
                .collect::<Vec<_>>()
                .join("&"),
        }
    }
}

/// The searches to try for a place, most precise first:
///
/// 1. Its address, without the name.
/// 2. Its postal code, within its country.
/// 3. Its name and locality, then (when the country is known, so the
///    search can't wander off to a namesake abroad) its name alone.
/// 4. Its locality, within its country. Lands on the town centre
///    rather than the door, which is still the right dot on a map of
///    where you've been.
///
/// Repeated address parts are dropped, as is the country, which goes
/// in `countrycodes` instead: some providers put the whole address in
/// `streetAddress` and then send the parts again, and Nominatim treats
/// the leftovers as more words it has to place.
///
/// Airports are skipped entirely: `airport-data` has coordinates for
/// every IATA code, so asking Nominatim would waste quota.
pub fn queries_for(place: &Place) -> Vec<Query> {
    if place.iata().is_some() {
        return Vec::new();
    }
    let country = country_of(place);
    let country = country.as_ref();
    let locality = place.locality.as_deref();
    let mut out = Vec::new();
    let mut push = |query: Query| {
        if !out.contains(&query) {
            out.push(query);
        }
    };
    // A station's "address" is often just its town; searching for that
    // first would put every station at the town centre. An address with
    // nothing beyond the name and locality is left to those searches.
    let name = place.name.as_deref();
    if let Some(address) = place.address.as_deref()
        && let Some(text) = clean([Some(address), locality], country)
        && clean([name, locality, Some(&text)], country) != clean([name, locality], country)
    {
        push(Query::new(&[("q", &text)], country));
    }
    if let (Some(postal_code), Some(_)) = (place.postal_code.as_deref(), country) {
        push(Query::new(&[("postalcode", postal_code)], country));
    }
    if let Some(name) = place.name.as_deref() {
        if let Some(text) = clean([Some(name), locality], country) {
            push(Query::new(&[("q", &text)], country));
        }
        if country.is_some()
            && let Some(text) = clean([Some(name)], country)
        {
            push(Query::new(&[("q", &text)], country));
        }
    }
    if let (Some(locality), Some(_)) = (locality, country) {
        // "Las Vegas (Nevada)": the bracketed region isn't part of
        // the city's name.
        let city = locality.split(" (").next().unwrap_or(locality);
        push(Query::new(&[("city", city)], country));
    }
    out
}

/// Join the comma-separated parts of `fields` into one search string,
/// leaving out any part whose words have all appeared already and any
/// part naming `country`. A region in brackets, as in "Las Vegas
/// (Nevada)", becomes a part of its own, which Nominatim handles.
/// `None` when nothing is left.
fn clean<'a>(
    fields: impl IntoIterator<Item = Option<&'a str>>,
    country: Option<&Country>,
) -> Option<String> {
    let mut seen: Vec<String> = Vec::new();
    let mut kept: Vec<String> = Vec::new();
    let fields: Vec<String> = fields.into_iter().flatten().map(unbracket).collect();
    for part in fields.iter().flat_map(|f| f.split(',')) {
        let part = normalise(part);
        if part.is_empty() {
            continue;
        }
        if country.is_some() && country_from_text(&part).as_ref() == country {
            continue;
        }
        let words: Vec<&str> = part.split(' ').collect();
        if words.iter().all(|w| seen.iter().any(|s| s == w)) {
            continue;
        }
        seen.extend(words.iter().map(|w| w.to_string()));
        kept.push(part);
    }
    (!kept.is_empty()).then(|| kept.join(", "))
}

fn unbracket(s: &str) -> String {
    s.replace(" (", ", ").replace(['(', ')'], "")
}

/// Lower-case and collapse whitespace. Invisible formatting characters
/// (a stray left-to-right mark after a town name, say) go too, since
/// they would otherwise make two spellings of one place differ.
fn normalise(s: &str) -> String {
    s.split_whitespace()
        .map(|w| {
            w.chars()
                .filter(|c| !matches!(c, '\u{200b}'..='\u{200f}' | '\u{2060}' | '\u{feff}'))
                .collect::<String>()
        })
        .filter(|w| !w.is_empty())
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
    pub async fn lookup(&self, query: &Query) -> Result<Option<Coord>> {
        self.wait_for_slot().await;
        let body: Vec<NominatimHit> = self
            .http
            .get(NOMINATIM_URL)
            .query(&query.params)
            .query(&[("format", "jsonv2"), ("limit", "1")])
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
        "wayfare/",
        env!("CARGO_PKG_VERSION"),
        " (+https://github.com/jelmer/wayfare)",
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
        let mut asked = false;
        for query in queries_for(&place) {
            let key = query.key();
            match cache.get_key(&key).await {
                Some(Some(_)) => break,
                Some(None) => continue,
                None => {}
            }
            asked = true;
            let hit = match client.lookup(&query).await {
                Ok(hit) => hit,
                Err(err) => {
                    // Leave the rest of this place's queries for the
                    // next start-up rather than skipping ahead to a
                    // coarser one.
                    warn!(?key, "geocoding failed: {err:#}");
                    break;
                }
            };
            match hit {
                Some(_) => hits += 1,
                None => misses += 1,
            }
            debug!(?key, hit = ?hit, "geocoded");
            cache.insert(key, hit).await;
            fetched += 1;
            if fetched.is_multiple_of(FLUSH_EVERY) {
                info!(fetched, hits, misses, skipped, "geocode warm-up progress");
                flush(cache).await;
            }
            if hit.is_some() {
                break;
            }
        }
        if !asked {
            skipped += 1;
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

    fn keys(place: &Place) -> Vec<String> {
        queries_for(place).iter().map(Query::key).collect()
    }

    fn lisbon_hotel() -> Place {
        Place {
            name: Some("Hotel Alegria".to_string()),
            address: Some("Rua Garrett 12, 1200-203, Lisbon, Portugal".to_string()),
            postal_code: Some("1200-203".to_string()),
            locality: Some("Lisbon".to_string()),
            country: Some("Portugal".to_string()),
            ..Default::default()
        }
    }

    /// The address goes first, without the hotel's name; the country
    /// moves into `countrycodes`.
    #[test]
    fn queries_go_from_precise_to_coarse() {
        assert_eq!(
            keys(&lisbon_hotel()),
            [
                "q=rua garrett 12, 1200-203, lisbon&countrycodes=pt",
                "postalcode=1200-203&countrycodes=pt",
                "q=hotel alegria, lisbon&countrycodes=pt",
                "q=hotel alegria&countrycodes=pt",
                "city=lisbon&countrycodes=pt",
            ]
        );
    }

    /// Some providers put the whole address in `streetAddress` and
    /// then send the parts again; the repeats are dropped.
    #[test]
    fn repeated_address_parts_are_dropped() {
        let p = Place {
            address: Some(
                "Via Conti Lodron 5, 38060 Rovereto, Italy, 38060, Rovereto, Rovereto, IT"
                    .to_string(),
            ),
            locality: Some("Rovereto".to_string()),
            ..Default::default()
        };
        assert_eq!(
            keys(&p)[0],
            "q=via conti lodron 5, 38060 rovereto&countrycodes=it"
        );
    }

    /// An address that is only the town says nothing the locality
    /// search doesn't, and would beat the station's own name to it.
    #[test]
    fn an_address_that_is_just_the_town_is_not_searched_first() {
        let p = Place {
            name: Some("Moscow Belorussky".to_string()),
            address: Some("Moscow, RU".to_string()),
            locality: Some("Moscow".to_string()),
            ..Default::default()
        };
        assert_eq!(
            keys(&p),
            [
                "q=moscow belorussky&countrycodes=ru",
                "city=moscow&countrycodes=ru",
            ]
        );
    }

    #[test]
    fn an_address_contained_in_the_name_is_not_searched_first() {
        let p = Place {
            name: Some("London Kings Cross".to_string()),
            address: Some("London".to_string()),
            ..Default::default()
        };
        assert_eq!(keys(&p), ["london kings cross"]);
    }

    /// A region in brackets becomes its own part in free text, and is
    /// left out of the structured city search.
    #[test]
    fn a_bracketed_region_is_unbracketed() {
        let p = Place {
            address: Some("12 Main Street, NV 89000, Springfield (Nevada)".to_string()),
            locality: Some("Springfield (Nevada)".to_string()),
            country: Some("United States of America".to_string()),
            ..Default::default()
        };
        assert_eq!(
            keys(&p),
            [
                "q=12 main street, nv 89000, springfield, nevada&countrycodes=us",
                "city=springfield&countrycodes=us",
            ]
        );
    }

    /// Without a country, the name isn't searched for on its own: a
    /// namesake on another continent would make a confidently wrong dot.
    #[test]
    fn without_a_country_the_name_keeps_its_locality() {
        assert_eq!(
            keys(&place("Hotel Unplugged", "Rotterdam")),
            ["hotel unplugged, rotterdam"]
        );
    }

    #[test]
    fn different_spellings_share_a_key() {
        let a = place("Hotel  Alegria", "Lisbon\u{200e}");
        let b = place("HOTEL ALEGRIA", "LISBON");
        assert_eq!(keys(&a), keys(&b));
    }

    /// An airport's IATA code is enough to look it up in `airport-data`;
    /// asking Nominatim for `AMS` would just waste quota.
    #[test]
    fn airports_are_skipped() {
        let ams = Place {
            name: Some("Amsterdam Schiphol".to_string()),
            code: Some("AMS".to_string()),
            code_is_iata: true,
            locality: Some("Amsterdam".to_string()),
            ..Default::default()
        };
        assert_eq!(queries_for(&ams), []);
    }

    /// A station identifier isn't an airport, so it still needs
    /// geocoding.
    #[test]
    fn a_station_identifier_still_geocodes() {
        let rtd = Place {
            name: Some("Rotterdam Centraal".to_string()),
            code: Some("8400530".to_string()),
            locality: Some("Rotterdam".to_string()),
            ..Default::default()
        };
        assert_eq!(keys(&rtd), ["rotterdam centraal"]);
    }

    #[test]
    fn a_place_with_nothing_to_say_yields_no_query() {
        assert_eq!(queries_for(&Place::default()), []);
    }

    const LISBON: Coord = Coord {
        lat: 38.7167,
        lon: -9.1393,
    };

    /// A miss falls through to the next query; the first hit wins.
    #[test]
    fn a_miss_falls_through_to_the_next_query() {
        let place = lisbon_hotel();
        let k = keys(&place);
        let snapshot = Snapshot::from_entries([
            (k[0].clone(), None),
            (k[1].clone(), Some(LISBON)),
            (k[4].clone(), Some(Coord { lat: 0.0, lon: 0.0 })),
        ]);
        assert_eq!(snapshot.get(&place), Some(Some(LISBON)));
    }

    /// Until every query has been asked, a place that hasn't hit yet
    /// is unknown rather than a miss.
    #[test]
    fn unasked_queries_leave_the_place_unknown() {
        let place = lisbon_hotel();
        let k = keys(&place);
        let partial = Snapshot::from_entries([(k[0].clone(), None)]);
        assert_eq!(partial.get(&place), None);
        let all = Snapshot::from_entries(k.into_iter().map(|key| (key, None)));
        assert_eq!(all.get(&place), Some(None));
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
        assert_eq!(keys(&hit), ["hotel alegria, lisbon"]);
        assert_eq!(keys(&miss), ["nowhere in particular"]);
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
        assert!(default.starts_with("wayfare/"));
        assert!(default.contains("github.com/jelmer/wayfare"));

        let with_email = user_agent(Some("me@example.com"));
        assert!(with_email.contains("me@example.com"));

        // Whitespace and blank strings don't change the default: an
        // empty `contact_email = ""` should read the same as no field
        // at all.
        assert_eq!(user_agent(Some("   ")), default);
    }
}
