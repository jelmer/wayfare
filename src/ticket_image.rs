//! Tickets a booking links to rather than carries.
//!
//! Some vendors put the ticket itself behind a URL: Eurostar's ticket
//! mails show each passenger's barcode as an image on their server,
//! which mailsift records as the ticket's `ticketToken`. A link needs a
//! connection at the gate, so a background task fetches each one once,
//! for journeys still to be made, and keeps it under
//! `$XDG_CACHE_HOME/wayfare/ticket-images`. A
//! cached image is then listed and served like a ticket mailsift
//! filed; one not fetched yet is shown as a link.
//!
//! Vendors send no validators (Eurostar's barcodes come without
//! `ETag` or `Last-Modified`), so to notice a ticket changing behind
//! the same link, a cached copy is fetched again until its journey is
//! over, and replaced when the bytes differ. How often follows how far
//! off the journey is: see [`Refresh`].
//!
//! Each entry is the body under its slug, with a `<slug>.json` naming
//! the URL, content type and when it was fetched. A failed fetch leaves
//! a `<slug>.failed`, so a dead link waits as long as a refresh would
//! rather than being tried on every pass; a copy fetched earlier is
//! kept meanwhile.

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
        self.store_at(url, content_type, body, Utc::now())
    }

    fn store_at(
        &self,
        url: &str,
        content_type: &str,
        body: &[u8],
        fetched_at: DateTime<Utc>,
    ) -> Result<Cached> {
        let dir = self.dir.as_ref().context("no ticket image cache")?;
        std::fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
        let slug = slug(url);
        let path = dir.join(&slug);
        write_atomic(&path, body)?;
        let meta = serde_json::to_vec(&Meta {
            url: url.to_string(),
            content_type: content_type.to_string(),
            fetched_at,
        })?;
        write_atomic(&dir.join(format!("{slug}.json")), &meta)?;
        let failed = dir.join(format!("{slug}.failed"));
        match std::fs::remove_file(&failed) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(e).with_context(|| format!("removing {}", failed.display())),
        }
        Ok(Cached {
            slug,
            content_type: content_type.to_string(),
            path,
            fetched_at,
        })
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

/// Fetch a ticket. Errors leave the URL out: a ticket link usually
/// carries a token that shouldn't end up in the logs.
async fn fetch(client: &reqwest::Client, url: &str) -> Result<(String, Vec<u8>)> {
    let response = client
        .get(url)
        .send()
        .await
        .and_then(reqwest::Response::error_for_status)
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
    let body = response
        .bytes()
        .await
        .map_err(reqwest::Error::without_url)?;
    if body.len() > MAX_BYTES {
        bail!("too large for a ticket");
    }
    Ok((content_type, body.to_vec()))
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
    let (mut fetched, mut changed, mut failed) = (0usize, 0usize, 0usize);
    for linked in wanted {
        let url = linked.url.as_str();
        let due = due(cache, &linked, refresh, Utc::now());
        if due == Due::Wait {
            continue;
        }
        match fetch(client, url).await {
            Ok((content_type, body)) => {
                if due == Due::Refresh && cache.differs(url, &content_type, &body) {
                    changed += 1;
                    tracing::info!(slug = slug(url), "linked ticket changed");
                }
                match cache.store(url, &content_type, &body) {
                    Ok(_) => fetched += 1,
                    Err(err) => tracing::warn!("caching ticket image: {err:#}"),
                }
            }
            Err(err) => {
                failed += 1;
                tracing::warn!(slug = slug(url), "fetching ticket image: {err:#}");
                if let Err(err) = cache.record_failure(url, &format!("{err:#}"), Utc::now()) {
                    tracing::warn!("recording ticket image failure: {err:#}");
                }
            }
        }
    }
    if fetched + failed > 0 {
        tracing::info!(fetched, changed, failed, "ticket images warmed");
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

        cache.store_at(url, "image/png", b"one", now).unwrap();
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
}
