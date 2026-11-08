//! Tickets a booking links to rather than carries.
//!
//! Some vendors put the ticket itself behind a URL: Eurostar's ticket
//! mails show each passenger's barcode as an image on their server,
//! which mailsift records as the ticket's `ticketToken`. A link needs a
//! connection at the gate, so for journeys still to be made a
//! background task fetches each one and keeps it under
//! `$XDG_CACHE_HOME/wayfare/ticket-images`. The API and the trip page
//! then offer that copy, and until there is one, the link.
//!
//! A ticket can change behind the same link, so a cached copy is
//! checked again until its journey is over, more often as it nears:
//! see [`Refresh`]. A vendor that sends `ETag` or `Last-Modified` is
//! asked whether it changed, and a 304 keeps the copy; one that sends
//! neither (Eurostar's barcode server) is fetched again and the copy
//! replaced if the bytes differ.
//!
//! Each entry is the body under its slug, with a `<slug>.json` naming
//! the URL, content type, validators and when it was last checked. A
//! failed fetch leaves a `<slug>.failed`, so a dead link waits as long
//! as a refresh would rather than being tried on every pass; a copy
//! fetched earlier is kept meanwhile.

use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Context, Result, bail};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

/// Content types worth keeping: what a ticket viewer can show.
const ACCEPTED: &[&str] = &[
    "application/pdf",
    "image/png",
    "image/jpeg",
    "image/gif",
    "image/webp",
];

/// No ticket comes near this; anything larger is not one.
const MAX_BYTES: usize = 5 * 1024 * 1024;

/// How long after a journey its ticket might still be wanted: a
/// delayed train, a ticket check on arrival.
const GRACE: chrono::TimeDelta = chrono::TimeDelta::days(1);

/// How long a cached copy is trusted before it is fetched again: a
/// tenth of the time until the journey, between `min` and `max`. With
/// the defaults a trip three months off is checked weekly, one three
/// weeks off every two days or so, and the last ten hours hourly.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Refresh {
    pub min: chrono::TimeDelta,
    pub max: chrono::TimeDelta,
}

impl Default for Refresh {
    fn default() -> Self {
        Refresh {
            min: chrono::TimeDelta::hours(1),
            max: chrono::TimeDelta::days(7),
        }
    }
}

impl Refresh {
    pub fn new(min: chrono::TimeDelta, max: chrono::TimeDelta) -> Result<Self> {
        if min <= chrono::TimeDelta::zero() {
            bail!("the minimum refresh interval must be positive");
        }
        if min > max {
            bail!("the minimum refresh interval is longer than the maximum");
        }
        Ok(Refresh { min, max })
    }

    /// How long to wait between fetches of a ticket for a journey that
    /// leaves at `departs`. Once it has left, the minimum.
    pub fn interval(&self, departs: DateTime<Utc>, now: DateTime<Utc>) -> chrono::TimeDelta {
        ((departs - now) / 10).clamp(self.min, self.max)
    }
}

/// A linked ticket worth having, and when its journey leaves.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Linked {
    pub url: String,
    pub departs: DateTime<Utc>,
}

/// The slug a linked ticket is served under. Derived from the URL, so
/// it is stable across restarts and can't collide with the slugs of
/// tickets mailsift filed, which never start with `linked-`.
pub fn slug(url: &str) -> String {
    let digest = Sha256::digest(url.as_bytes());
    let hex: String = digest.iter().take(10).map(|b| format!("{b:02x}")).collect();
    format!("linked-{hex}")
}

/// A ticket image on disk.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Cached {
    pub slug: String,
    pub content_type: String,
    pub path: PathBuf,
    pub fetched_at: DateTime<Utc>,
}

#[derive(Serialize, Deserialize)]
struct Meta {
    url: String,
    content_type: String,
    fetched_at: DateTime<Utc>,
    #[serde(default)]
    validators: Validators,
}

/// What a vendor said identifies this version of a ticket, to send
/// back when asking whether it changed.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Validators {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub etag: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_modified: Option<String>,
}

impl Validators {
    fn from_headers(headers: &reqwest::header::HeaderMap) -> Self {
        let get = |name| {
            headers
                .get(name)
                .and_then(|v| v.to_str().ok())
                .map(str::to_string)
        };
        Validators {
            etag: get(reqwest::header::ETAG),
            last_modified: get(reqwest::header::LAST_MODIFIED),
        }
    }

    fn is_empty(&self) -> bool {
        self.etag.is_none() && self.last_modified.is_none()
    }
}

#[derive(Serialize, Deserialize)]
struct Failure {
    url: String,
    at: DateTime<Utc>,
    error: String,
}

/// The cache directory, or none: with no directory nothing is fetched
/// and every linked ticket stays a link.
#[derive(Debug, Clone, Default)]
pub struct Cache {
    dir: Option<PathBuf>,
}

impl Cache {
    /// The cache under `$XDG_CACHE_HOME/wayfare/ticket-images`.
    pub fn open() -> Result<Self> {
        let dir = xdg::BaseDirectories::with_prefix("wayfare")
            .get_cache_home()
            .context("no XDG cache directory")?
            .join("ticket-images");
        Ok(Self::in_dir(dir))
    }

    pub fn in_dir(dir: PathBuf) -> Self {
        Cache { dir: Some(dir) }
    }

    /// The cached image for `url`, if it has been fetched.
    pub fn get(&self, url: &str) -> Option<Cached> {
        let slug = slug(url);
        // A hash collision would hand back another URL's image.
        if self.meta(&slug)?.url != url {
            return None;
        }
        self.by_slug(&slug)
    }

    /// The cached image a slug names, for serving it.
    pub fn by_slug(&self, slug: &str) -> Option<Cached> {
        let dir = self.dir.as_ref()?;
        if !slug.starts_with("linked-") || !slug[7..].chars().all(|c| c.is_ascii_hexdigit()) {
            return None;
        }
        let meta = self.meta(slug)?;
        let path = dir.join(slug);
        path.is_file().then(|| Cached {
            slug: slug.to_string(),
            content_type: meta.content_type,
            path,
            fetched_at: meta.fetched_at,
        })
    }

    fn meta(&self, slug: &str) -> Option<Meta> {
        let path = self.dir.as_ref()?.join(format!("{slug}.json"));
        let body = std::fs::read_to_string(&path).ok()?;
        match serde_json::from_str(&body) {
            Ok(meta) => Some(meta),
            Err(err) => {
                tracing::warn!(path = %path.display(), "unreadable ticket image metadata: {err}");
                None
            }
        }
    }

    fn failed_recently(&self, url: &str, now: DateTime<Utc>, wait: chrono::TimeDelta) -> bool {
        let Some(dir) = &self.dir else { return false };
        let path = dir.join(format!("{}.failed", slug(url)));
        let Ok(body) = std::fs::read_to_string(&path) else {
            return false;
        };
        match serde_json::from_str::<Failure>(&body) {
            Ok(f) => f.url == url && now - f.at < wait,
            Err(_) => false,
        }
    }

    /// Keep `body` as the ticket at `url`, fetched now.
    pub fn store(&self, url: &str, content_type: &str, body: &[u8]) -> Result<Cached> {
        self.store_at(url, content_type, body, &Validators::default(), Utc::now())
    }

    fn store_at(
        &self,
        url: &str,
        content_type: &str,
        body: &[u8],
        validators: &Validators,
        fetched_at: DateTime<Utc>,
    ) -> Result<Cached> {
        let dir = self.dir.as_ref().context("no ticket image cache")?;
        std::fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
        let slug = slug(url);
        let path = dir.join(&slug);
        write_atomic(&path, body)?;
        self.write_meta(&Meta {
            url: url.to_string(),
            content_type: content_type.to_string(),
            fetched_at,
            validators: validators.clone(),
        })?;
        Ok(Cached {
            slug,
            content_type: content_type.to_string(),
            path,
            fetched_at,
        })
    }

    /// Note that the copy kept for `url` was found unchanged at `at`.
    fn checked(&self, url: &str, at: DateTime<Utc>) -> Result<()> {
        let mut meta = self
            .meta(&slug(url))
            .filter(|m| m.url == url)
            .context("not cached")?;
        meta.fetched_at = at;
        self.write_meta(&meta)
    }

    /// The validators the copy kept for `url` came with.
    fn validators(&self, url: &str) -> Validators {
        self.meta(&slug(url))
            .filter(|m| m.url == url)
            .map(|m| m.validators)
            .unwrap_or_default()
    }

    /// Write an entry's metadata, which also clears any failure noted
    /// for it.
    fn write_meta(&self, meta: &Meta) -> Result<()> {
        let dir = self.dir.as_ref().context("no ticket image cache")?;
        let slug = slug(&meta.url);
        write_atomic(
            &dir.join(format!("{slug}.json")),
            &serde_json::to_vec(meta)?,
        )?;
        let failed = dir.join(format!("{slug}.failed"));
        match std::fs::remove_file(&failed) {
            Ok(()) => Ok(()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(e) => Err(e).with_context(|| format!("removing {}", failed.display())),
        }
    }

    /// Whether a fresh fetch differs from the copy kept for `url`.
    fn differs(&self, url: &str, content_type: &str, body: &[u8]) -> bool {
        match self.get(url) {
            Some(cached) => {
                cached.content_type != content_type
                    || std::fs::read(&cached.path).map_or(true, |old| old != body)
            }
            None => true,
        }
    }

    fn record_failure(&self, url: &str, error: &str, now: DateTime<Utc>) -> Result<()> {
        let dir = self.dir.as_ref().context("no ticket image cache")?;
        std::fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
        let body = serde_json::to_vec(&Failure {
            url: url.to_string(),
            at: now,
            error: error.to_string(),
        })?;
        write_atomic(&dir.join(format!("{}.failed", slug(url))), &body)
    }
}

fn write_atomic(path: &Path, body: &[u8]) -> Result<()> {
    let tmp = path.with_extension("tmp");
    std::fs::write(&tmp, body).with_context(|| format!("writing {}", tmp.display()))?;
    std::fs::rename(&tmp, path)
        .with_context(|| format!("renaming {} to {}", tmp.display(), path.display()))
}

/// An HTTP client for fetching ticket images, naming wayfare in its
/// User-Agent.
pub fn client() -> Result<reqwest::Client> {
    reqwest::Client::builder()
        .user_agent(concat!(
            "wayfare/",
            env!("CARGO_PKG_VERSION"),
            " (+https://github.com/jelmer/wayfare)"
        ))
        .timeout(Duration::from_secs(30))
        .build()
        .context("building the ticket image client")
}

/// What asking for a ticket got.
#[derive(Debug, PartialEq, Eq)]
enum Fetched {
    /// The validators sent still hold.
    NotModified,
    Body {
        content_type: String,
        body: Vec<u8>,
        validators: Validators,
    },
}

/// Fetch a ticket, asking only for a newer version when `known` holds
/// validators. Errors leave the URL out: a ticket link usually carries
/// a token that shouldn't end up in the logs.
async fn fetch(client: &reqwest::Client, url: &str, known: &Validators) -> Result<Fetched> {
    let mut request = client.get(url);
    if let Some(etag) = &known.etag {
        request = request.header(reqwest::header::IF_NONE_MATCH, etag);
    }
    if let Some(last_modified) = &known.last_modified {
        request = request.header(reqwest::header::IF_MODIFIED_SINCE, last_modified);
    }
    let response = request.send().await.map_err(reqwest::Error::without_url)?;
    if response.status() == reqwest::StatusCode::NOT_MODIFIED {
        if known.is_empty() {
            bail!("not modified, though nothing was asked");
        }
        return Ok(Fetched::NotModified);
    }
    let response = response
        .error_for_status()
        .map_err(reqwest::Error::without_url)?;
    let content_type = response
        .headers()
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .map(|v| {
            v.split(';')
                .next()
                .unwrap_or("")
                .trim()
                .to_ascii_lowercase()
        })
        .unwrap_or_default();
    if !ACCEPTED.contains(&content_type.as_str()) {
        bail!("not a ticket: content type {content_type:?}");
    }
    if response
        .content_length()
        .is_some_and(|n| n > MAX_BYTES as u64)
    {
        bail!("too large for a ticket");
    }
    let validators = Validators::from_headers(response.headers());
    let body = response
        .bytes()
        .await
        .map_err(reqwest::Error::without_url)?;
    if body.len() > MAX_BYTES {
        bail!("too large for a ticket");
    }
    Ok(Fetched::Body {
        content_type,
        body: body.to_vec(),
        validators,
    })
}

/// The linked tickets worth fetching: those of journeys that haven't
/// finished yet. A ticket for a journey already made is no use, so a
/// link not fetched in time stays a link, and a failed one is no
/// longer retried. Copies already cached are kept either way.
pub fn still_needed<'a>(
    segments: impl IntoIterator<Item = &'a crate::model::Segment>,
    now: DateTime<Utc>,
) -> Vec<Linked> {
    let mut wanted: Vec<Linked> = Vec::new();
    for segment in segments {
        let ends = segment.end.unwrap_or(segment.start).instant();
        if segment.cancelled || ends + GRACE < now {
            continue;
        }
        let departs = segment.start.instant();
        for url in &segment.ticket_urls {
            // A ticket on several legs is wanted by the first of them.
            match wanted.iter_mut().find(|l| &l.url == url) {
                Some(l) => l.departs = l.departs.min(departs),
                None => wanted.push(Linked {
                    url: url.clone(),
                    departs,
                }),
            }
        }
    }
    wanted
}

/// What to do about a URL on this pass.
#[derive(Debug, PartialEq, Eq)]
enum Due {
    Fetch,
    Refresh,
    Wait,
}

fn due(cache: &Cache, linked: &Linked, refresh: &Refresh, now: DateTime<Utc>) -> Due {
    let wait = refresh.interval(linked.departs, now);
    if cache.failed_recently(&linked.url, now, wait) {
        return Due::Wait;
    }
    match cache.get(&linked.url) {
        None => Due::Fetch,
        Some(cached) if now - cached.fetched_at >= wait => Due::Refresh,
        Some(_) => Due::Wait,
    }
}

/// Fetch every ticket not cached yet, and fetch again those whose
/// [`Refresh`] interval has passed, one at a time. A failure is logged
/// and recorded, and doesn't stop the walk or drop the copy already
/// there.
pub async fn warm(
    cache: &Cache,
    client: &reqwest::Client,
    refresh: &Refresh,
    wanted: impl IntoIterator<Item = Linked>,
) {
    let mut tally = Tally::default();
    for linked in wanted {
        update(cache, client, refresh, &linked, Utc::now(), &mut tally).await;
    }
    if tally.fetched + tally.failed > 0 {
        tracing::info!(
            fetched = tally.fetched,
            unchanged = tally.unchanged,
            changed = tally.changed,
            failed = tally.failed,
            "ticket images warmed"
        );
    }
}

#[derive(Debug, Default, PartialEq, Eq)]
struct Tally {
    fetched: usize,
    unchanged: usize,
    changed: usize,
    failed: usize,
}

/// Fetch or refresh one ticket if it is due at `now`.
async fn update(
    cache: &Cache,
    client: &reqwest::Client,
    refresh: &Refresh,
    linked: &Linked,
    now: DateTime<Utc>,
    tally: &mut Tally,
) {
    let url = linked.url.as_str();
    let due = due(cache, linked, refresh, now);
    let known = match due {
        Due::Wait => return,
        Due::Fetch => Validators::default(),
        Due::Refresh => cache.validators(url),
    };
    let result = match fetch(client, url, &known).await {
        Ok(Fetched::NotModified) => {
            tally.unchanged += 1;
            cache.checked(url, now)
        }
        Ok(Fetched::Body {
            content_type,
            body,
            validators,
        }) => {
            tally.fetched += 1;
            if due == Due::Refresh {
                if cache.differs(url, &content_type, &body) {
                    tally.changed += 1;
                    tracing::info!(slug = slug(url), "linked ticket changed");
                } else {
                    tally.unchanged += 1;
                }
            }
            cache
                .store_at(url, &content_type, &body, &validators, now)
                .map(|_| ())
        }
        Err(err) => {
            tally.failed += 1;
            tracing::warn!(slug = slug(url), "fetching ticket image: {err:#}");
            cache.record_failure(url, &format!("{err:#}"), now)
        }
    };
    if let Err(err) = result {
        tracing::warn!(slug = slug(url), "updating the ticket image cache: {err:#}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn slugs_are_stable_and_distinct() {
        let a = slug("https://ticket.example/barcode/A");
        assert_eq!(a, slug("https://ticket.example/barcode/A"));
        assert_ne!(a, slug("https://ticket.example/barcode/B"));
        assert!(a.starts_with("linked-") && a.len() == 27, "{a}");
    }

    #[test]
    fn stored_images_are_found_by_url_and_slug() {
        let tmp = tempfile::tempdir().unwrap();
        let cache = Cache::in_dir(tmp.path().join("ticket-images"));
        let url = "https://ticket.example/barcode/A?s=sig";
        assert_eq!(cache.get(url), None);

        let stored = cache.store(url, "image/png", b"PNG").unwrap();

        assert_eq!(cache.get(url), Some(stored.clone()));
        assert_eq!(cache.by_slug(&stored.slug), Some(stored.clone()));
        assert_eq!(std::fs::read(&stored.path).unwrap(), b"PNG");
        assert_eq!(cache.get("https://ticket.example/barcode/B"), None);
    }

    #[test]
    fn slugs_from_elsewhere_are_not_looked_up() {
        let tmp = tempfile::tempdir().unwrap();
        let cache = Cache::in_dir(tmp.path().to_path_buf());
        assert_eq!(cache.by_slug("../etc/passwd"), None);
        assert_eq!(cache.by_slug("linked-../x"), None);
        assert_eq!(cache.by_slug("klm-kl1023-2026-05-14"), None);
    }

    #[test]
    fn a_failure_waits_before_another_try() {
        let tmp = tempfile::tempdir().unwrap();
        let cache = Cache::in_dir(tmp.path().to_path_buf());
        let url = "https://ticket.example/barcode/gone";
        let at = Utc::now();
        let day = chrono::TimeDelta::days(1);
        cache.record_failure(url, "404", at).unwrap();

        assert!(cache.failed_recently(url, at + chrono::TimeDelta::hours(23), day));
        assert!(!cache.failed_recently(url, at + chrono::TimeDelta::hours(25), day));
        // A later success clears it.
        cache.store(url, "image/png", b"PNG").unwrap();
        assert!(!cache.failed_recently(url, at, day));
    }

    #[test]
    fn without_a_directory_nothing_is_cached() {
        let cache = Cache::default();
        assert_eq!(cache.get("https://ticket.example/a"), None);
        assert!(
            cache
                .store("https://ticket.example/a", "image/png", b"x")
                .is_err()
        );
    }

    fn leg(start: &str, end: Option<&str>, url: &str) -> crate::model::Segment {
        let doc = serde_json::json!({
            "@type": "TrainReservation",
            "reservedTicket": {"@type": "Ticket", "ticketToken": url},
            "reservationFor": {
                "@type": "TrainTrip",
                "departureStation": {"name": "Alpha"},
                "arrivalStation": {"name": "Beta"},
                "departureTime": start,
                "arrivalTime": end,
            },
        });
        crate::model::parse(&doc).pop().expect("a segment")
    }

    #[test]
    fn only_journeys_not_yet_made_are_fetched() {
        let now = "2026-11-08T12:00:00Z".parse::<DateTime<Utc>>().unwrap();
        let legs = [
            leg(
                "2026-10-15T18:04:00+01:00",
                Some("2026-10-15T22:32:00+01:00"),
                "https://t.example/past",
            ),
            // Arrived this morning: still within the day's grace.
            leg(
                "2026-11-08T06:00:00+01:00",
                Some("2026-11-08T09:00:00+01:00"),
                "https://t.example/today",
            ),
            leg("2026-11-20T18:04:00+01:00", None, "https://t.example/soon"),
        ];

        let urls: Vec<String> = still_needed(&legs, now)
            .iter()
            .map(|l| l.url.clone())
            .collect();
        assert_eq!(urls, ["https://t.example/today", "https://t.example/soon"]);
    }

    fn at(s: &str) -> DateTime<Utc> {
        s.parse().unwrap()
    }

    #[test]
    fn refreshes_come_closer_together_as_the_journey_nears() {
        let refresh = Refresh::default();
        let departs = at("2027-02-01T08:00:00Z");
        let interval = |now: &str| refresh.interval(departs, at(now));
        // Months off: the weekly maximum.
        assert_eq!(interval("2026-11-01T08:00:00Z"), chrono::TimeDelta::days(7));
        // Twenty days off: every two days.
        assert_eq!(interval("2027-01-12T08:00:00Z"), chrono::TimeDelta::days(2));
        // Two days off: every 4.8 hours.
        assert_eq!(
            interval("2027-01-30T08:00:00Z"),
            chrono::TimeDelta::minutes(288)
        );
        // The last hours, and once it has left: the hourly minimum.
        assert_eq!(
            interval("2027-02-01T05:00:00Z"),
            chrono::TimeDelta::hours(1)
        );
        assert_eq!(
            interval("2027-02-01T10:00:00Z"),
            chrono::TimeDelta::hours(1)
        );
    }

    #[test]
    fn the_bounds_must_make_sense() {
        let hour = chrono::TimeDelta::hours(1);
        assert!(Refresh::new(hour, hour).is_ok());
        assert!(Refresh::new(hour * 2, hour).is_err());
        assert!(Refresh::new(chrono::TimeDelta::zero(), hour).is_err());
    }

    #[test]
    fn a_cached_copy_is_refreshed_and_kept_through_failures() {
        let tmp = tempfile::tempdir().unwrap();
        let cache = Cache::in_dir(tmp.path().to_path_buf());
        let refresh = Refresh::default();
        // Twenty days off, so a refresh every two days at first, and a
        // little more often as the days pass.
        let linked = Linked {
            url: "https://ticket.example/barcode/A".to_string(),
            departs: at("2027-01-21T12:00:00Z"),
        };
        let url = linked.url.as_str();
        let now = at("2027-01-01T12:00:00Z");
        assert_eq!(due(&cache, &linked, &refresh, now), Due::Fetch);

        cache
            .store_at(url, "image/png", b"one", &Validators::default(), now)
            .unwrap();
        let soon = now + chrono::TimeDelta::hours(40);
        assert_eq!(due(&cache, &linked, &refresh, soon), Due::Wait);
        let later = now + chrono::TimeDelta::hours(49);
        assert_eq!(due(&cache, &linked, &refresh, later), Due::Refresh);
        assert!(!cache.differs(url, "image/png", b"one"));
        assert!(cache.differs(url, "image/png", b"two"));

        // A refresh that fails keeps the copy and waits its interval.
        cache.record_failure(url, "503", later).unwrap();
        assert_eq!(
            due(
                &cache,
                &linked,
                &refresh,
                later + chrono::TimeDelta::hours(1)
            ),
            Due::Wait
        );
        assert_eq!(std::fs::read(cache.get(url).unwrap().path).unwrap(), b"one");
    }

    /// A vendor serving `/etag` with validators, answering 304 when
    /// they are sent back, and `/plain` with none and a body that
    /// changes after the first request. Records the conditional
    /// headers each request carried.
    async fn vendor() -> (
        String,
        std::sync::Arc<std::sync::Mutex<Vec<(String, Option<String>, Option<String>)>>>,
    ) {
        use axum::http::{HeaderMap, StatusCode, header};
        use axum::response::IntoResponse;
        type Seen = std::sync::Arc<std::sync::Mutex<Vec<(String, Option<String>, Option<String>)>>>;
        let seen: Seen = Default::default();
        let record = |seen: &Seen, path: &str, headers: &HeaderMap| {
            let get = |name: header::HeaderName| {
                headers.get(name).map(|v| v.to_str().unwrap().to_string())
            };
            let mut seen = seen.lock().unwrap();
            seen.push((
                path.to_string(),
                get(header::IF_NONE_MATCH),
                get(header::IF_MODIFIED_SINCE),
            ));
            seen.len()
        };
        let etag_seen = seen.clone();
        let plain_seen = seen.clone();
        let app = axum::Router::new()
            .route(
                "/etag",
                axum::routing::get(move |headers: HeaderMap| async move {
                    record(&etag_seen, "/etag", &headers);
                    if headers
                        .get(header::IF_NONE_MATCH)
                        .is_some_and(|v| v == "\"v1\"")
                    {
                        return StatusCode::NOT_MODIFIED.into_response();
                    }
                    (
                        [
                            (header::CONTENT_TYPE, "image/png"),
                            (header::ETAG, "\"v1\""),
                            (header::LAST_MODIFIED, "Sun, 04 Oct 2026 22:09:53 GMT"),
                        ],
                        "PNG v1",
                    )
                        .into_response()
                }),
            )
            .route(
                "/plain",
                axum::routing::get(move |headers: HeaderMap| async move {
                    let n = record(&plain_seen, "/plain", &headers);
                    let body = if n == 1 { "PNG one" } else { "PNG two" };
                    ([(header::CONTENT_TYPE, "image/png")], body).into_response()
                }),
            );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        (format!("http://{addr}"), seen)
    }

    #[tokio::test]
    async fn a_vendor_with_validators_is_asked_whether_the_ticket_changed() {
        let tmp = tempfile::tempdir().unwrap();
        let cache = Cache::in_dir(tmp.path().to_path_buf());
        let client = client().unwrap();
        let refresh = Refresh::default();
        let (server, seen) = vendor().await;
        let linked = Linked {
            url: format!("{server}/etag"),
            departs: at("2027-02-01T08:00:00Z"),
        };
        let first = at("2027-01-01T08:00:00Z");
        let mut tally = Tally::default();

        update(&cache, &client, &refresh, &linked, first, &mut tally).await;
        // A week on, past the refresh interval: asked with the validators,
        // and the 304 keeps the copy but counts as checked.
        let later = first + chrono::TimeDelta::days(7);
        update(&cache, &client, &refresh, &linked, later, &mut tally).await;

        assert_eq!(
            *seen.lock().unwrap(),
            vec![
                ("/etag".to_string(), None, None),
                (
                    "/etag".to_string(),
                    Some("\"v1\"".to_string()),
                    Some("Sun, 04 Oct 2026 22:09:53 GMT".to_string())
                ),
            ]
        );
        assert_eq!(
            tally,
            Tally {
                fetched: 1,
                unchanged: 1,
                changed: 0,
                failed: 0
            }
        );
        let cached = cache.get(&linked.url).unwrap();
        assert_eq!(cached.fetched_at, later);
        assert_eq!(std::fs::read(cached.path).unwrap(), b"PNG v1");
    }

    #[tokio::test]
    async fn a_vendor_without_validators_is_fetched_again_and_compared() {
        let tmp = tempfile::tempdir().unwrap();
        let cache = Cache::in_dir(tmp.path().to_path_buf());
        let client = client().unwrap();
        let refresh = Refresh::default();
        let (server, seen) = vendor().await;
        let linked = Linked {
            url: format!("{server}/plain"),
            departs: at("2027-02-01T08:00:00Z"),
        };
        let first = at("2027-01-01T08:00:00Z");
        let mut tally = Tally::default();

        update(&cache, &client, &refresh, &linked, first, &mut tally).await;
        let later = first + chrono::TimeDelta::days(7);
        update(&cache, &client, &refresh, &linked, later, &mut tally).await;

        assert_eq!(
            *seen.lock().unwrap(),
            vec![
                ("/plain".to_string(), None, None),
                ("/plain".to_string(), None, None)
            ]
        );
        assert_eq!(
            tally,
            Tally {
                fetched: 2,
                unchanged: 0,
                changed: 1,
                failed: 0
            }
        );
        let cached = cache.get(&linked.url).unwrap();
        assert_eq!(std::fs::read(cached.path).unwrap(), b"PNG two");
    }
}
