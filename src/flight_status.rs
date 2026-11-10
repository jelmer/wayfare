//! Live flight status for flights on a trip.
//!
//! Given a flight number and a departure date, fetches current status
//! (on time, delayed, cancelled, boarded, landed) plus the actual gate
//! and terminal when the provider has them. Results are cached on disk
//! so repeated page loads don't burn through a free-tier API quota.
//!
//! Fetching is done through the [`Provider`] trait so the concrete
//! backend can be swapped or mocked. The initial implementation is
//! AeroDataBox via RapidAPI, chosen for the widest free-tier coverage
//! per request. The cache stores the normalised [`Status`] rather than
//! the provider's raw payload, so switching providers doesn't
//! invalidate stored entries wholesale.
//!
//! The feature is opt-in: without an API key in the config, no calls
//! are made and no pills are rendered.
//!
//! The AeroDataBox response for `/flights/number/{no}/{date}` is an
//! array because a codeshare number can cover multiple daily legs. We
//! pick the one whose departure airport matches the segment's origin,
//! or the earliest one when no origin is known.

use std::path::PathBuf;
use std::time::Duration;

use anyhow::{Context, Result};
use chrono::{DateTime, NaiveDate, Utc};
use serde::{Deserialize, Serialize};

use crate::config::FlightStatus as Config;

/// Normalised flight status, as wayfare renders it.
///
/// This is deliberately independent of any provider's schema so a
/// cache entry written by one backend can be read after switching to
/// another. Missing fields stay `None` rather than being invented.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Status {
    /// Coarse state. Providers use different vocabularies; we
    /// normalise to a small set the UI knows how to render.
    pub state: State,
    /// Scheduled departure time as the provider reports it. Kept for
    /// display, not compared against the reservation record.
    #[serde(default)]
    pub scheduled_departure: Option<DateTime<Utc>>,
    /// Actual or revised departure, when the provider has one.
    #[serde(default)]
    pub actual_departure: Option<DateTime<Utc>>,
    #[serde(default)]
    pub scheduled_arrival: Option<DateTime<Utc>>,
    #[serde(default)]
    pub actual_arrival: Option<DateTime<Utc>>,
    /// Departure terminal, as printed on a boarding pass.
    #[serde(default)]
    pub departure_terminal: Option<String>,
    /// Departure gate. Assigned close to departure, so often absent
    /// hours out.
    #[serde(default)]
    pub departure_gate: Option<String>,
    #[serde(default)]
    pub arrival_terminal: Option<String>,
    #[serde(default)]
    pub arrival_gate: Option<String>,
    /// When the provider was last queried. The cache reads this back
    /// to decide whether an entry is stale.
    pub fetched_at: DateTime<Utc>,
}

/// Coarse flight state, mapped from provider-specific vocabulary.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, utoipa::ToSchema)]
#[serde(rename_all = "snake_case")]
#[schema(as = FlightState)]
pub enum State {
    /// Scheduled on time.
    OnTime,
    /// Scheduled but delayed past the original time.
    Delayed,
    Cancelled,
    Diverted,
    Boarding,
    Departed,
    EnRoute,
    Landed,
    /// Fallback for provider states we don't recognise. Kept so the UI
    /// can still render something rather than dropping the pill.
    Unknown,
}

impl State {
    /// Human-readable label for the pill.
    pub fn label(self) -> &'static str {
        match self {
            State::OnTime => "On time",
            State::Delayed => "Delayed",
            State::Cancelled => "Cancelled",
            State::Diverted => "Diverted",
            State::Boarding => "Boarding",
            State::Departed => "Departed",
            State::EnRoute => "En route",
            State::Landed => "Landed",
            State::Unknown => "Status",
        }
    }

    /// Machine-readable name, used as a CSS class so the pill can be
    /// styled per state.
    pub fn as_str(self) -> &'static str {
        match self {
            State::OnTime => "on-time",
            State::Delayed => "delayed",
            State::Cancelled => "cancelled",
            State::Diverted => "diverted",
            State::Boarding => "boarding",
            State::Departed => "departed",
            State::EnRoute => "en-route",
            State::Landed => "landed",
            State::Unknown => "unknown",
        }
    }
}

/// A live flight-status backend.
///
/// The trait exists so the AeroDataBox client can be swapped for a
/// stub in tests and, later, for an alternative provider without
/// touching the caller.
#[async_trait::async_trait]
pub trait Provider: Send + Sync {
    /// Fetch status for a single flight leg. `origin_iata` is used to
    /// pick between multiple legs sharing the same flight number
    /// (return codeshares), when the provider returns more than one.
    ///
    /// Returns `Ok(None)` when the provider has no record of this
    /// flight - a valid outcome, not an error.
    async fn fetch(
        &self,
        flight_number: &str,
        date: NaiveDate,
        origin_iata: Option<&str>,
    ) -> Result<Option<Status>>;
}

/// AeroDataBox on RapidAPI.
///
/// Uses the `/flights/number/{flightNumber}/{date}` endpoint, which
/// returns an array (a return codeshare can have multiple daily
/// legs). We pick the leg whose departure airport matches the
/// segment's origin, or the first one otherwise.
pub struct AeroDataBoxProvider {
    api_key: String,
    client: reqwest::Client,
    host: String,
}

impl AeroDataBoxProvider {
    pub fn new(api_key: String) -> Result<Self> {
        let client = reqwest::Client::builder()
            .timeout(Duration::from_secs(10))
            .build()
            .context("building HTTP client")?;
        Ok(Self {
            api_key,
            client,
            host: "aerodatabox.p.rapidapi.com".to_string(),
        })
    }
}

#[async_trait::async_trait]
impl Provider for AeroDataBoxProvider {
    async fn fetch(
        &self,
        flight_number: &str,
        date: NaiveDate,
        origin_iata: Option<&str>,
    ) -> Result<Option<Status>> {
        let url = format!(
            "https://{host}/flights/number/{no}/{date}",
            host = self.host,
            no = flight_number,
            date = date,
        );
        let resp = self
            .client
            .get(&url)
            .header("X-RapidAPI-Key", &self.api_key)
            .header("X-RapidAPI-Host", &self.host)
            .send()
            .await
            .with_context(|| format!("requesting {url}"))?;

        let status = resp.status();
        if status == reqwest::StatusCode::NOT_FOUND {
            return Ok(None);
        }
        if !status.is_success() {
            let body = resp.text().await.unwrap_or_default();
            anyhow::bail!("AeroDataBox returned {status}: {body}");
        }
        let legs: Vec<AdbLeg> = resp
            .json()
            .await
            .with_context(|| format!("parsing response from {url}"))?;
        Ok(pick_leg(legs, origin_iata).map(|leg| leg.into_status(Utc::now())))
    }
}

/// Choose the leg matching the departure airport we know about, or
/// the first leg otherwise.
fn pick_leg(legs: Vec<AdbLeg>, origin_iata: Option<&str>) -> Option<AdbLeg> {
    if let Some(iata) = origin_iata
        && let Some(matched) = legs
            .iter()
            .position(|l| l.departure.airport.iata.as_deref() == Some(iata))
    {
        return legs.into_iter().nth(matched);
    }
    legs.into_iter().next()
}

#[derive(Debug, Deserialize)]
struct AdbLeg {
    #[serde(default)]
    status: Option<String>,
    departure: AdbEndpoint,
    arrival: AdbEndpoint,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct AdbEndpoint {
    airport: AdbAirport,
    #[serde(default)]
    scheduled_time: Option<AdbTime>,
    #[serde(default)]
    revised_time: Option<AdbTime>,
    #[serde(default)]
    actual_time: Option<AdbTime>,
    #[serde(default)]
    terminal: Option<String>,
    #[serde(default)]
    gate: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct AdbAirport {
    #[serde(default)]
    iata: Option<String>,
}

/// AeroDataBox timestamps come as `{ "utc": "...", "local": "..." }`.
/// Only `utc` is needed for the pill.
#[derive(Debug, Deserialize)]
struct AdbTime {
    #[serde(default)]
    utc: Option<String>,
}

impl AdbTime {
    fn parse(&self) -> Option<DateTime<Utc>> {
        let s = self.utc.as_deref()?.trim();
        // AeroDataBox emits UTC as `YYYY-MM-DD HH:MMZ` (space, no
        // seconds), which chrono's RFC3339 parser refuses. Strip the
        // trailing Z and parse as naive, then treat as UTC. Fall back
        // to RFC3339 in case the format tightens later.
        if let Some(body) = s.strip_suffix('Z') {
            for fmt in ["%Y-%m-%d %H:%M", "%Y-%m-%d %H:%M:%S"] {
                if let Ok(naive) = chrono::NaiveDateTime::parse_from_str(body, fmt) {
                    return Some(DateTime::<Utc>::from_naive_utc_and_offset(naive, Utc));
                }
            }
        }
        DateTime::parse_from_rfc3339(s)
            .ok()
            .map(|t| t.with_timezone(&Utc))
    }
}

impl AdbLeg {
    fn into_status(self, fetched_at: DateTime<Utc>) -> Status {
        let scheduled_departure = self
            .departure
            .scheduled_time
            .as_ref()
            .and_then(AdbTime::parse);
        let actual_departure = self
            .departure
            .actual_time
            .as_ref()
            .and_then(AdbTime::parse)
            .or_else(|| {
                self.departure
                    .revised_time
                    .as_ref()
                    .and_then(AdbTime::parse)
            });
        let scheduled_arrival = self
            .arrival
            .scheduled_time
            .as_ref()
            .and_then(AdbTime::parse);
        let actual_arrival = self
            .arrival
            .actual_time
            .as_ref()
            .and_then(AdbTime::parse)
            .or_else(|| self.arrival.revised_time.as_ref().and_then(AdbTime::parse));

        let state = classify(
            self.status.as_deref(),
            scheduled_departure,
            actual_departure,
        );

        Status {
            state,
            scheduled_departure,
            actual_departure,
            scheduled_arrival,
            actual_arrival,
            departure_terminal: self.departure.terminal,
            departure_gate: self.departure.gate,
            arrival_terminal: self.arrival.terminal,
            arrival_gate: self.arrival.gate,
            fetched_at,
        }
    }
}

/// Turn AeroDataBox's status text into our coarse state.
///
/// The provider's vocabulary changes over time and varies by carrier
/// feed, so unmatched strings still get a best-effort classification
/// from the scheduled-vs-actual times rather than `Unknown`.
fn classify(
    raw: Option<&str>,
    scheduled: Option<DateTime<Utc>>,
    actual: Option<DateTime<Utc>>,
) -> State {
    if let Some(s) = raw {
        let s = s.trim().to_ascii_lowercase();
        match s.as_str() {
            "canceled" | "cancelled" => return State::Cancelled,
            "diverted" => return State::Diverted,
            "boarding" | "gatechange" | "gate_change" => return State::Boarding,
            "departed" | "departedearly" | "departedlate" => return State::Departed,
            "enroute" | "en_route" | "in_air" | "inair" => return State::EnRoute,
            "arrived" | "landed" | "arrivedearly" | "arrivedlate" => return State::Landed,
            "expected" | "checkin" | "check_in" | "scheduled" => {
                // Fall through to the time-based check below.
            }
            _ => return State::Unknown,
        }
    }
    match (scheduled, actual) {
        (Some(s), Some(a)) if a > s + chrono::Duration::minutes(5) => State::Delayed,
        (Some(_), _) => State::OnTime,
        _ => State::Unknown,
    }
}

/// On-disk cache of fetched statuses.
///
/// One JSON file per (flight number, date), under a directory the
/// caller provides (typically `$XDG_CACHE_HOME/wayfare/flight-status`).
/// The file layout is `<date>/<flight>.json` so a browse of the cache
/// groups by day, mirroring the reservations directory.
pub struct Cache {
    root: PathBuf,
    ttl: chrono::Duration,
}

impl Cache {
    pub fn new(root: PathBuf, ttl_minutes: u32) -> Self {
        Self {
            root,
            ttl: chrono::Duration::minutes(ttl_minutes as i64),
        }
    }

    /// Read a fresh entry, if one exists. A stale entry - fetched
    /// longer ago than the TTL - is treated as absent, not returned.
    pub fn get(&self, flight_number: &str, date: NaiveDate, now: DateTime<Utc>) -> Option<Status> {
        let path = self.path_for(flight_number, date);
        let bytes = std::fs::read(&path).ok()?;
        let status: Status = serde_json::from_slice(&bytes).ok()?;
        if now.signed_duration_since(status.fetched_at) > self.ttl {
            return None;
        }
        Some(status)
    }

    /// Write an entry, replacing any previous one for the same key.
    pub fn put(&self, flight_number: &str, date: NaiveDate, status: &Status) -> Result<()> {
        let path = self.path_for(flight_number, date);
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)
                .with_context(|| format!("creating {}", parent.display()))?;
        }
        let bytes = serde_json::to_vec_pretty(status).context("serialising status")?;
        std::fs::write(&path, bytes).with_context(|| format!("writing {}", path.display()))?;
        Ok(())
    }

    fn path_for(&self, flight_number: &str, date: NaiveDate) -> PathBuf {
        let safe = flight_number.replace(|c: char| !c.is_ascii_alphanumeric(), "_");
        self.root
            .join(date.format("%Y-%m-%d").to_string())
            .join(format!("{safe}.json"))
    }
}

/// Compose the pieces the caller needs to look up a flight: cache,
/// provider, and a bit of policy (the lookahead window). Held on
/// [`crate::web::AppState`] when the feature is enabled.
pub struct Service {
    cache: Cache,
    provider: Box<dyn Provider>,
    lookahead: chrono::Duration,
}

impl Service {
    pub fn from_config(config: &Config) -> Result<Option<Self>> {
        // No key means the feature is off, which is the default.
        let Some(api_key) = config.api_key().map(str::to_string) else {
            return Ok(None);
        };
        let Some(dir) = crate::config::flight_status_cache_dir() else {
            tracing::warn!("no cache directory available; flight status disabled");
            return Ok(None);
        };
        let provider: Box<dyn Provider> = Box::new(AeroDataBoxProvider::new(api_key)?);
        Ok(Some(Self {
            cache: Cache::new(dir, config.cache_ttl_minutes),
            provider,
            lookahead: chrono::Duration::hours(config.lookahead_hours as i64),
        }))
    }

    /// Build a service around a caller-supplied provider. Exposed for
    /// tests and for callers that want to swap in a different backend
    /// without going through the config path.
    pub fn with_provider(
        provider: Box<dyn Provider>,
        cache_dir: PathBuf,
        ttl_minutes: u32,
        lookahead_hours: u32,
    ) -> Self {
        Self {
            cache: Cache::new(cache_dir, ttl_minutes),
            provider,
            lookahead: chrono::Duration::hours(lookahead_hours as i64),
        }
    }

    /// Whether a flight scheduled at `scheduled` is close enough to
    /// now to be worth looking up. Flights further out don't have live
    /// status yet, and flights further in the past don't need one.
    pub fn is_in_window(&self, scheduled: DateTime<Utc>, now: DateTime<Utc>) -> bool {
        let gap = scheduled.signed_duration_since(now);
        gap.abs() <= self.lookahead
    }

    /// Look up a flight, using the cache and refreshing when stale.
    /// Errors from the provider are logged and turned into `None` so
    /// one API failure doesn't take the trip page down.
    pub async fn lookup(
        &self,
        flight_number: &str,
        date: NaiveDate,
        origin_iata: Option<&str>,
        now: DateTime<Utc>,
    ) -> Option<Status> {
        if let Some(cached) = self.cache.get(flight_number, date, now) {
            return Some(cached);
        }
        match self.provider.fetch(flight_number, date, origin_iata).await {
            Ok(Some(status)) => {
                if let Err(err) = self.cache.put(flight_number, date, &status) {
                    tracing::warn!(error = %err, "caching flight status");
                }
                Some(status)
            }
            Ok(None) => None,
            Err(err) => {
                tracing::warn!(error = %err, flight_number, %date, "fetching flight status");
                None
            }
        }
    }
}

/// Read the flight number and departure date from a segment. Returns
/// `None` for anything we can't confidently look up (no service code,
/// no date).
pub fn key_for(segment: &crate::model::Segment) -> Option<(String, NaiveDate)> {
    let code = segment.service_code()?;
    // AeroDataBox wants no space between the airline code and the
    // number; service_code() already produces that shape.
    let date = segment.start.instant().date_naive();
    Some((code, date))
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;
    use serde_json::json;

    fn utc(y: i32, m: u32, d: u32, h: u32, mi: u32) -> DateTime<Utc> {
        Utc.with_ymd_and_hms(y, m, d, h, mi, 0).unwrap()
    }

    #[test]
    fn cache_round_trip() {
        let tmp = tempfile::tempdir().unwrap();
        let cache = Cache::new(tmp.path().to_path_buf(), 10);
        let now = utc(2026, 3, 5, 12, 0);
        let status = Status {
            state: State::OnTime,
            scheduled_departure: Some(utc(2026, 3, 5, 14, 30)),
            actual_departure: None,
            scheduled_arrival: Some(utc(2026, 3, 5, 16, 45)),
            actual_arrival: None,
            departure_terminal: Some("2".to_string()),
            departure_gate: None,
            arrival_terminal: None,
            arrival_gate: None,
            fetched_at: now,
        };
        cache
            .put(
                "KL1023",
                NaiveDate::from_ymd_opt(2026, 3, 5).unwrap(),
                &status,
            )
            .unwrap();
        let got = cache
            .get("KL1023", NaiveDate::from_ymd_opt(2026, 3, 5).unwrap(), now)
            .unwrap();
        assert_eq!(got, status);
    }

    #[test]
    fn cache_expires_after_ttl() {
        let tmp = tempfile::tempdir().unwrap();
        let cache = Cache::new(tmp.path().to_path_buf(), 10);
        let fetched = utc(2026, 3, 5, 12, 0);
        let status = Status {
            state: State::OnTime,
            scheduled_departure: None,
            actual_departure: None,
            scheduled_arrival: None,
            actual_arrival: None,
            departure_terminal: None,
            departure_gate: None,
            arrival_terminal: None,
            arrival_gate: None,
            fetched_at: fetched,
        };
        cache
            .put("KL1", NaiveDate::from_ymd_opt(2026, 3, 5).unwrap(), &status)
            .unwrap();
        assert!(
            cache
                .get("KL1", NaiveDate::from_ymd_opt(2026, 3, 5).unwrap(), fetched)
                .is_some(),
            "fresh entry should be returned",
        );
        let later = fetched + chrono::Duration::minutes(11);
        assert!(
            cache
                .get("KL1", NaiveDate::from_ymd_opt(2026, 3, 5).unwrap(), later)
                .is_none(),
            "stale entry should be treated as absent",
        );
    }

    /// Flight numbers with punctuation (rare, but not impossible) must
    /// still land on a safe path.
    #[test]
    fn cache_path_is_sanitised() {
        let tmp = tempfile::tempdir().unwrap();
        let cache = Cache::new(tmp.path().to_path_buf(), 10);
        let p = cache.path_for("../evil", NaiveDate::from_ymd_opt(2026, 1, 1).unwrap());
        assert!(p.starts_with(tmp.path()));
        assert!(p.to_string_lossy().ends_with("__evil.json"));
    }

    #[test]
    fn adb_leg_parses_status_and_times() {
        let raw = json!({
            "status": "EnRoute",
            "departure": {
                "airport": {"iata": "AMS"},
                "scheduledTime": {"utc": "2026-03-05 14:30Z"},
                "actualTime": {"utc": "2026-03-05 14:45Z"},
                "terminal": "2",
                "gate": "D7"
            },
            "arrival": {
                "airport": {"iata": "LIS"},
                "scheduledTime": {"utc": "2026-03-05 16:45Z"}
            }
        });
        let leg: AdbLeg = serde_json::from_value(raw).unwrap();
        let now = utc(2026, 3, 5, 15, 0);
        let s = leg.into_status(now);
        assert_eq!(s.state, State::EnRoute);
        assert_eq!(s.scheduled_departure, Some(utc(2026, 3, 5, 14, 30)));
        assert_eq!(s.actual_departure, Some(utc(2026, 3, 5, 14, 45)));
        assert_eq!(s.departure_terminal.as_deref(), Some("2"));
        assert_eq!(s.departure_gate.as_deref(), Some("D7"));
        assert_eq!(s.fetched_at, now);
    }

    /// When AeroDataBox doesn't name a state, the times decide.
    #[test]
    fn classify_falls_back_to_delta() {
        let sched = utc(2026, 3, 5, 14, 30);
        let on_time = sched + chrono::Duration::minutes(3);
        let delayed = sched + chrono::Duration::minutes(20);
        assert_eq!(classify(None, Some(sched), Some(on_time)), State::OnTime);
        assert_eq!(classify(None, Some(sched), Some(delayed)), State::Delayed);
        assert_eq!(classify(None, Some(sched), None), State::OnTime);
        assert_eq!(classify(None, None, None), State::Unknown);
        assert_eq!(
            classify(Some("Cancelled"), Some(sched), None),
            State::Cancelled,
        );
    }

    /// A return codeshare comes back as multiple legs sharing a flight
    /// number; the matching origin picks the right one.
    #[test]
    fn pick_leg_matches_origin() {
        let raw = json!([
            {
                "departure": {"airport": {"iata": "LIS"}},
                "arrival": {"airport": {"iata": "AMS"}}
            },
            {
                "departure": {"airport": {"iata": "AMS"}},
                "arrival": {"airport": {"iata": "LIS"}}
            }
        ]);
        let legs: Vec<AdbLeg> = serde_json::from_value(raw).unwrap();
        let leg = pick_leg(legs, Some("AMS")).unwrap();
        assert_eq!(leg.arrival.airport.iata.as_deref(), Some("LIS"));
    }

    /// Without an origin hint we just take the first leg.
    #[test]
    fn pick_leg_falls_back_to_first() {
        let raw = json!([
            {
                "departure": {"airport": {"iata": "LIS"}},
                "arrival": {"airport": {"iata": "AMS"}}
            }
        ]);
        let legs: Vec<AdbLeg> = serde_json::from_value(raw).unwrap();
        let leg = pick_leg(legs, None).unwrap();
        assert_eq!(leg.departure.airport.iata.as_deref(), Some("LIS"));
    }

    struct StubProvider {
        response: Option<Status>,
        calls: std::sync::Mutex<u32>,
    }

    #[async_trait::async_trait]
    impl Provider for StubProvider {
        async fn fetch(
            &self,
            _flight_number: &str,
            _date: NaiveDate,
            _origin_iata: Option<&str>,
        ) -> Result<Option<Status>> {
            *self.calls.lock().unwrap() += 1;
            Ok(self.response.clone())
        }
    }

    #[tokio::test]
    async fn service_caches_between_lookups() {
        let tmp = tempfile::tempdir().unwrap();
        let now = utc(2026, 3, 5, 12, 0);
        let status = Status {
            state: State::OnTime,
            scheduled_departure: Some(utc(2026, 3, 5, 14, 30)),
            actual_departure: None,
            scheduled_arrival: None,
            actual_arrival: None,
            departure_terminal: None,
            departure_gate: None,
            arrival_terminal: None,
            arrival_gate: None,
            fetched_at: now,
        };
        let stub = std::sync::Arc::new(StubProvider {
            response: Some(status.clone()),
            calls: std::sync::Mutex::new(0),
        });
        let service = Service::with_provider(
            Box::new(StubProviderRef(stub.clone())),
            tmp.path().to_path_buf(),
            10,
            24,
        );
        let date = NaiveDate::from_ymd_opt(2026, 3, 5).unwrap();
        let first = service.lookup("KL1023", date, Some("AMS"), now).await;
        assert_eq!(first.as_ref().map(|s| s.state), Some(State::OnTime));
        let second = service.lookup("KL1023", date, Some("AMS"), now).await;
        assert!(second.is_some());
        assert_eq!(
            *stub.calls.lock().unwrap(),
            1,
            "second lookup should be served from the cache",
        );
    }

    /// Wrapper so the service can own a Box while tests keep an Arc
    /// for inspection.
    struct StubProviderRef(std::sync::Arc<StubProvider>);

    #[async_trait::async_trait]
    impl Provider for StubProviderRef {
        async fn fetch(
            &self,
            flight_number: &str,
            date: NaiveDate,
            origin_iata: Option<&str>,
        ) -> Result<Option<Status>> {
            self.0.fetch(flight_number, date, origin_iata).await
        }
    }
}
