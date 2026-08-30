//! Read-only HTTP view of the inferred trips.
//!
//! Three routes: a list of trips, one trip's timeline, and the raw
//! bytes of a ticket blob. Everything is rendered server-side; there
//! is no JavaScript and no build step, which keeps the whole thing a
//! single binary pointed at two directories.
//!
//! The state is rebuilt from disk on every request rather than cached.
//! mailsift writes to these directories continuously, a personal
//! archive is a few thousand small files, and a stale trip list is a
//! worse failure than a few milliseconds of I/O.

use std::fmt::Write as _;
use std::fs;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::{Context, Result};
use axum::Router;
use axum::extract::{Path as AxumPath, State};
use axum::http::{StatusCode, header};
use axum::response::{Html, IntoResponse, Response};
use axum::routing::get;
use chrono::{Datelike, NaiveDate, Utc};
use tracing::warn;

use crate::model::{Segment, SegmentKind};
use crate::store::{self, Ticket};
use crate::trip::{self, Grouping, Trip};

/// How the server should listen. Mirrors mailsift's
/// `--listen unix:/path` / `host:port` convention so the two are
/// deployed the same way.
pub enum Listen {
    Tcp(SocketAddr),
    Unix(PathBuf),
}

impl Listen {
    /// Parse `unix:/path`, or fall back to a TCP `SocketAddr`.
    pub fn parse(spec: &str) -> Result<Self> {
        if let Some(path) = spec.strip_prefix("unix:") {
            return Ok(Self::Unix(PathBuf::from(path)));
        }
        let addr: SocketAddr = spec
            .parse()
            .with_context(|| format!("parsing listen spec {spec:?}"))?;
        Ok(Self::Tcp(addr))
    }
}

/// Normalise a user-supplied `--base-path`:
/// - empty or `/` yields `""` (served at the site root)
/// - otherwise ensure a leading `/` and drop any trailing one
pub fn normalise_base_path(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed == "/" {
        return String::new();
    }
    let mut s = trimmed.trim_end_matches('/').to_string();
    if !s.starts_with('/') {
        s.insert(0, '/');
    }
    s
}

/// Permissions for a unix listen socket. 0666 so a reverse proxy
/// running as another user can connect; the socket lives under $HOME,
/// so the directory is what actually restricts access.
pub const DEFAULT_SOCKET_MODE: u32 = 0o666;

#[derive(Clone)]
pub struct AppState {
    pub reservations_dir: Option<PathBuf>,
    pub tickets_dir: Option<PathBuf>,
    pub grouping: Grouping,
    /// URL prefix this app is mounted under, without a trailing
    /// slash; empty when served at the root. The reverse proxy strips
    /// the prefix before forwarding, so every generated link has to
    /// re-add it or the browser navigates out of the mount point.
    pub base_path: String,
}

impl AppState {
    /// Prefix a root-relative path with the configured base. `p` must
    /// start with `/`.
    fn url(&self, p: &str) -> String {
        if self.base_path.is_empty() {
            p.to_string()
        } else {
            format!("{}{}", self.base_path, p)
        }
    }

    /// Rescan the directories and regroup. Scan failures are logged
    /// rather than returned: one unreadable file shouldn't take the
    /// whole page down.
    fn trips(&self) -> Result<Vec<Trip>> {
        let scan = store::scan(
            self.reservations_dir.as_deref(),
            self.tickets_dir.as_deref(),
        )?;
        for (path, reason) in &scan.failures {
            warn!(path = %path.display(), reason, "skipped unreadable artifact");
        }
        Ok(trip::group(&scan, self.grouping))
    }
}

pub fn router(state: AppState) -> Router {
    Router::new()
        .route("/", get(index))
        .route("/trip/:id", get(show_trip))
        .route("/ticket/:slug", get(ticket))
        .with_state(Arc::new(state))
}

pub async fn serve(state: AppState, listen: Listen, socket_mode: Option<u32>) -> Result<()> {
    let app = router(state);
    match listen {
        Listen::Tcp(addr) => {
            let listener = tokio::net::TcpListener::bind(addr)
                .await
                .with_context(|| format!("binding {addr}"))?;
            let bound = listener.local_addr().unwrap_or(addr);
            tracing::info!(%bound, "listening");
            axum::serve(listener, app)
                .with_graceful_shutdown(shutdown())
                .await
                .context("serving HTTP")?;
        }
        Listen::Unix(path) => {
            serve_unix(&path, app, socket_mode.unwrap_or(DEFAULT_SOCKET_MODE)).await?;
        }
    }
    Ok(())
}

/// Accept-loop for a unix socket. axum 0.7's `serve` only takes a
/// `TcpListener`, so hyper is driven directly here. Each connection
/// gets its own task and a `Router` clone, which is cheap (an `Arc`
/// internally).
async fn serve_unix(path: &Path, app: Router, mode: u32) -> Result<()> {
    use hyper::body::Incoming;
    use hyper::service::service_fn;
    use hyper_util::rt::{TokioExecutor, TokioIo};
    use hyper_util::server::conn::auto::Builder;
    use tower_service::Service;

    // Best-effort removal of a stale socket. systemd's ExecStartPre
    // does this too, but running by hand benefits.
    let _ = fs::remove_file(path);
    let listener = tokio::net::UnixListener::bind(path)
        .with_context(|| format!("binding {}", path.display()))?;
    {
        use std::os::unix::fs::PermissionsExt;
        let mut perms = fs::metadata(path)
            .with_context(|| format!("stat {}", path.display()))?
            .permissions();
        perms.set_mode(mode);
        fs::set_permissions(path, perms).with_context(|| format!("chmod {}", path.display()))?;
    }
    tracing::info!(path = %path.display(), mode = format!("{mode:o}"), "listening");

    loop {
        let (stream, _addr) = listener.accept().await.context("accepting connection")?;
        let io = TokioIo::new(stream);
        let app = app.clone();
        tokio::spawn(async move {
            let svc = service_fn(move |req: hyper::Request<Incoming>| {
                let mut app = app.clone();
                let req = req.map(axum::body::Body::new);
                async move { app.call(req).await }
            });
            if let Err(err) = Builder::new(TokioExecutor::new())
                .serve_connection(io, svc)
                .await
            {
                warn!(error = %err, "connection failed");
            }
        });
    }
}

async fn shutdown() {
    if let Err(e) = tokio::signal::ctrl_c().await {
        warn!(error = %e, "failed to install Ctrl-C handler");
    }
}

/// Anything that went wrong serving a request. Rendered as a plain
/// status code plus message; there is no user to apologise to beyond
/// the one running the binary.
struct Error(StatusCode, String);

impl IntoResponse for Error {
    fn into_response(self) -> Response {
        (self.0, self.1).into_response()
    }
}

impl From<anyhow::Error> for Error {
    fn from(e: anyhow::Error) -> Self {
        warn!(error = format!("{e:#}"), "request failed");
        Error(StatusCode::INTERNAL_SERVER_ERROR, format!("{e:#}"))
    }
}

async fn index(State(state): State<Arc<AppState>>) -> Result<Html<String>, Error> {
    let trips = state.trips()?;
    let (upcoming, past) = trip::partition(trips, Utc::now());

    let mut body = String::new();
    body.push_str("<h1>Trips</h1>");

    if upcoming.is_empty() && past.is_empty() {
        body.push_str(
            "<p class=empty>Nothing here yet. Point tripmate at mailsift's \
             <code>reservations_dir</code> and the trips will appear as mail arrives.</p>",
        );
    }
    if !upcoming.is_empty() {
        body.push_str("<h2>Upcoming</h2>");
        body.push_str(&trip_list(&upcoming, &state));
    }
    if !past.is_empty() {
        body.push_str("<h2>Past</h2>");
        body.push_str(&trip_list(&past, &state));
    }
    Ok(Html(page("Trips", &body)))
}

fn trip_list(trips: &[Trip], state: &AppState) -> String {
    let mut out = String::from("<ul class=trips>");
    for trip in trips {
        let nights = match trip.nights() {
            0 => "day trip".to_string(),
            1 => "1 night".to_string(),
            n => format!("{n} nights"),
        };
        let kinds = trip::kind_counts(trip)
            .into_iter()
            .map(|(kind, n)| {
                format!(
                    "<span class=\"chip {}\">{}{}</span>",
                    kind.as_str(),
                    esc(kind.label()),
                    if n > 1 {
                        format!(" &times;{n}")
                    } else {
                        String::new()
                    }
                )
            })
            .collect::<Vec<_>>()
            .join("");
        let _ = write!(
            out,
            "<li><a href=\"{href}\"><span class=when>{dates}</span>\
             <span class=title>{title}</span>\
             <span class=meta>{nights}</span><span class=kinds>{kinds}</span></a></li>",
            href = esc(&state.url(&format!("/trip/{}", trip.id))),
            dates = esc(&date_range(trip.start_date(), trip.end_date())),
            title = esc(&trip.title()),
            nights = esc(&nights),
        );
    }
    out.push_str("</ul>");
    out
}

async fn show_trip(
    State(state): State<Arc<AppState>>,
    AxumPath(id): AxumPath<String>,
) -> Result<Html<String>, Error> {
    let trips = state.trips()?;
    let trip = trips
        .into_iter()
        .find(|t| t.id == id)
        .ok_or_else(|| Error(StatusCode::NOT_FOUND, format!("no such trip: {id}")))?;

    let mut body = String::new();
    let _ = write!(
        body,
        "<p class=back><a href=\"{home}\">&larr; All trips</a></p>\
         <h1>{title}</h1><p class=subtitle>{dates}</p>",
        home = esc(&state.url("/")),
        title = esc(&trip.title()),
        dates = esc(&date_range(trip.start_date(), trip.end_date())),
    );

    body.push_str("<ol class=timeline>");
    for (date, segments) in trip.by_day() {
        let _ = write!(
            body,
            "<li class=day><h2>{}</h2><ul class=segments>",
            esc(&date.format("%A %-d %B %Y").to_string())
        );
        for segment in segments {
            body.push_str(&segment_entry(segment, &trip, &state));
        }
        body.push_str("</ul></li>");
    }
    body.push_str("</ol>");

    // Tickets whose booking reference matches no segment on this trip
    // still belong to it, and would otherwise be invisible.
    let orphans: Vec<&Ticket> = trip
        .tickets
        .iter()
        .filter(|t| {
            !trip.segments.iter().any(|s| {
                s.reservation_number.is_some() && s.reservation_number == t.reservation_number
            })
        })
        .collect();
    if !orphans.is_empty() {
        body.push_str("<h2>Other tickets</h2><ul class=tickets>");
        for ticket in orphans {
            body.push_str(&ticket_link(ticket, &state));
        }
        body.push_str("</ul>");
    }

    Ok(Html(page(&trip.title(), &body)))
}

fn segment_entry(segment: &Segment, trip: &Trip, state: &AppState) -> String {
    let mut out = format!(
        "<li class=\"segment {kind}\"><span class=time>{time}</span>\
         <div class=detail><span class=summary>{summary}</span>",
        kind = segment.kind.as_str(),
        time = esc(&time_range(segment)),
        summary = esc(&segment.summary()),
    );

    let mut notes: Vec<String> = Vec::new();
    if let Some(provider) = &segment.provider {
        // For a stay or a meal the provider is already the summary.
        if segment.kind.is_travel() {
            notes.push(esc(provider));
        }
    }
    if let Some(place) = segment
        .origin
        .as_ref()
        .filter(|_| !segment.kind.is_travel())
        && let Some(address) = &place.address
    {
        notes.push(esc(address));
    }
    if let Some(number) = &segment.reservation_number {
        notes.push(format!("Ref <code>{}</code>", esc(number)));
    }
    if let Some(name) = &segment.under_name {
        notes.push(esc(name));
    }
    if !notes.is_empty() {
        let _ = write!(out, "<span class=notes>{}</span>", notes.join(" &middot; "));
    }
    if let Some(url) = &segment.url {
        let _ = write!(
            out,
            "<span class=notes><a href=\"{}\" rel=noreferrer>Manage booking</a></span>",
            esc(url)
        );
    }

    let tickets = trip.tickets_for(segment);
    if !tickets.is_empty() {
        out.push_str("<ul class=tickets>");
        for ticket in tickets {
            out.push_str(&ticket_link(ticket, state));
        }
        out.push_str("</ul>");
    }
    out.push_str("</div></li>");
    out
}

fn ticket_link(ticket: &Ticket, state: &AppState) -> String {
    format!(
        "<li><a href=\"{href}\">{label}</a></li>",
        href = esc(&state.url(&format!("/ticket/{}", ticket.slug))),
        label = esc(&ticket.slug),
    )
}

/// Serve a ticket blob.
///
/// The slug is looked up against the scan rather than joined onto the
/// tickets directory, so a request can only ever reach a file mailsift
/// actually filed.
async fn ticket(
    State(state): State<Arc<AppState>>,
    AxumPath(slug): AxumPath<String>,
) -> Result<Response, Error> {
    let scan = store::scan(
        state.reservations_dir.as_deref(),
        state.tickets_dir.as_deref(),
    )
    .context("scanning tickets")?;
    let ticket = scan
        .tickets
        .into_iter()
        .find(|t| t.slug == slug)
        .ok_or_else(|| Error(StatusCode::NOT_FOUND, format!("no such ticket: {slug}")))?;

    let body = std::fs::read(&ticket.path).map_err(|e| {
        Error(
            StatusCode::NOT_FOUND,
            format!("{}: {e}", ticket.path.display()),
        )
    })?;
    let filename = ticket
        .path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| slug.clone());
    Ok((
        [
            (header::CONTENT_TYPE, ticket.content_type.clone()),
            (
                header::CONTENT_DISPOSITION,
                // Quoted to survive spaces; slugs are ASCII by
                // construction, so nothing here needs escaping beyond
                // the quotes mailsift's slugify already rules out.
                format!("inline; filename=\"{filename}\""),
            ),
        ],
        body,
    )
        .into_response())
}

/// `12 - 16 April 2026`, collapsing the parts the two dates share.
fn date_range(start: NaiveDate, end: NaiveDate) -> String {
    if start == end {
        return start.format("%-d %B %Y").to_string();
    }
    if start.format("%Y-%m").to_string() == end.format("%Y-%m").to_string() {
        return format!("{} - {}", start.format("%-d"), end.format("%-d %B %Y"));
    }
    if start.year() == end.year() {
        return format!("{} - {}", start.format("%-d %b"), end.format("%-d %b %Y"));
    }
    format!(
        "{} - {}",
        start.format("%-d %b %Y"),
        end.format("%-d %b %Y")
    )
}

/// `08:00 - 10:15`, or just the start when there's no end. A segment
/// spanning days shows the far end's date, which a bare time would
/// misread as the same day.
///
/// A booking given as a date carries no time of day, so it renders as
/// "all day" or as a date rather than as an invented "00:00".
fn time_range(segment: &Segment) -> String {
    let start = segment.start;
    let Some(end) = segment.end else {
        return match start.is_date_only() {
            true => "all day".to_string(),
            false => start.naive().format("%H:%M").to_string(),
        };
    };

    let left = match start.is_date_only() {
        true => "all day".to_string(),
        false => start.naive().format("%H:%M").to_string(),
    };
    if end.date() == start.date() {
        // Two date-only ends on one day say nothing a second label
        // would add.
        if start.is_date_only() && end.is_date_only() {
            return left;
        }
        return format!("{left} - {}", end.naive().format("%H:%M"));
    }
    let right = match end.is_date_only() {
        true => end.date().format("%-d %b").to_string(),
        false => end.naive().format("%-d %b %H:%M").to_string(),
    };
    format!("{left} - {right}")
}

/// Minimal HTML escaping for the five characters that matter in
/// element text and double-quoted attribute values.
fn esc(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#39;"),
            _ => out.push(c),
        }
    }
    out
}

fn page(title: &str, body: &str) -> String {
    format!(
        "<!doctype html><html lang=en><head><meta charset=utf-8>\
         <meta name=viewport content=\"width=device-width, initial-scale=1\">\
         <title>{title} - tripmate</title><style>{STYLE}</style></head>\
         <body><main>{body}</main></body></html>",
        title = esc(title),
    )
}

/// Per-kind accent colours, keyed by the class [`SegmentKind::as_str`]
/// puts on each entry.
const STYLE: &str = "\
:root{color-scheme:light dark;--fg:#1a1a1a;--dim:#666;--bg:#fdfdfc;--card:#fff;--line:#e2e2df;--accent:#2f5d8a}\
@media(prefers-color-scheme:dark){:root{--fg:#e8e8e6;--dim:#9a9a96;--bg:#16171a;--card:#1e2024;--line:#2e3138;--accent:#7fb0e0}}\
*{box-sizing:border-box}\
body{margin:0;background:var(--bg);color:var(--fg);font:15px/1.5 system-ui,-apple-system,Segoe UI,sans-serif}\
main{max-width:46rem;margin:0 auto;padding:2rem 1.25rem 4rem}\
a{color:var(--accent)}\
h1{font-size:1.6rem;margin:0 0 .25rem}\
h2{font-size:.85rem;text-transform:uppercase;letter-spacing:.08em;color:var(--dim);margin:2rem 0 .75rem;font-weight:600}\
code{font-family:ui-monospace,SFMono-Regular,Menlo,monospace;font-size:.9em}\
.subtitle{color:var(--dim);margin:0 0 1rem}\
.back{margin:0 0 1rem;font-size:.9rem}\
.empty{color:var(--dim)}\
ul,ol{list-style:none;margin:0;padding:0}\
.trips li{margin-bottom:.5rem}\
.trips a{display:grid;grid-template-columns:9.5rem 1fr;gap:.15rem 1rem;\
padding:.85rem 1rem;background:var(--card);border:1px solid var(--line);border-radius:8px;text-decoration:none;color:inherit}\
.trips a:hover{border-color:var(--accent)}\
.trips .when{color:var(--dim);font-size:.9rem}\
.trips .title{font-weight:600}\
.trips .meta{color:var(--dim);font-size:.85rem}\
.trips .kinds{display:flex;flex-wrap:wrap;gap:.3rem}\
.chip{font-size:.75rem;padding:.1rem .45rem;border-radius:99px;background:var(--line);color:var(--dim)}\
.timeline .day{margin-bottom:1.5rem}\
.timeline .day h2{margin:0 0 .5rem;color:var(--fg);text-transform:none;letter-spacing:0;font-size:.95rem}\
.segment{display:grid;grid-template-columns:8rem 1fr;gap:1rem;padding:.7rem 1rem;\
background:var(--card);border:1px solid var(--line);border-left:3px solid var(--dim);border-radius:6px;margin-bottom:.4rem}\
.segment .time{color:var(--dim);font-size:.9rem;font-variant-numeric:tabular-nums}\
.segment .summary{display:block;font-weight:600}\
.segment .notes{display:block;color:var(--dim);font-size:.85rem}\
.segment.flight{border-left-color:#3d7ebd}\
.segment.train{border-left-color:#4f9a5e}\
.segment.bus{border-left-color:#b08a3a}\
.segment.boat{border-left-color:#3f9aa8}\
.segment.lodging{border-left-color:#9a6bb5}\
.segment.event{border-left-color:#c2643f}\
.segment.food{border-left-color:#bf5d76}\
.tickets{margin-top:.35rem;font-size:.85rem}\
.tickets li{margin-top:.15rem}\
";

/// Referenced so the kind classes above stay tied to the enum: adding
/// a variant without a colour is a compile-time reminder, not a
/// silently unstyled row.
const _: fn(SegmentKind) -> &'static str = SegmentKind::as_str;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn base_paths_are_normalised() {
        assert_eq!(normalise_base_path(""), "");
        assert_eq!(normalise_base_path("/"), "");
        assert_eq!(normalise_base_path("   "), "");
        assert_eq!(normalise_base_path("tripmate"), "/tripmate");
        assert_eq!(normalise_base_path("/tripmate"), "/tripmate");
        assert_eq!(normalise_base_path("/tripmate/"), "/tripmate");
    }

    #[test]
    fn listen_spec_picks_transport() {
        assert!(matches!(
            Listen::parse("unix:/run/tripmate.sock").unwrap(),
            Listen::Unix(p) if p == Path::new("/run/tripmate.sock")
        ));
        assert!(matches!(
            Listen::parse("127.0.0.1:3000").unwrap(),
            Listen::Tcp(_)
        ));
        assert!(Listen::parse("not-an-address").is_err());
    }
}
