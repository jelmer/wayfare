//! The HTTP view of the trips, and the forms that edit them.
//!
//! Reading: a list of trips, one trip's timeline, and the raw bytes of
//! a ticket blob. Editing: the same operations the CLI offers, as
//! plain forms. Pages are rendered server-side with a small enhancing
//! script that turns the per-trip and per-segment `<details>` blocks
//! into floating popovers; with JavaScript off, they still open
//! inline. There is no build step - the whole thing is a single
//! binary pointed at a few directories.
//!
//! Edits are POST-only and redirect afterwards, so a reload can't
//! repeat one and nothing that prefetches links can trigger one. They
//! are offered only when a trips directory is configured - without
//! somewhere to write, buttons would be a lie - and mailsift's own
//! directories stay read-only either way.
//!
//! The state is rebuilt from disk on every request rather than cached.
//! mailsift writes to these directories continuously, a personal
//! archive is a few thousand small files, and a stale trip list is a
//! worse failure than a few milliseconds of I/O.

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::fs;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::{Context, Result};
use axum::Form;
use axum::Router;
use axum::extract::{Path as AxumPath, Query, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{Html, IntoResponse, Response};
use axum::routing::{get, post};
use chrono::{Datelike, NaiveDate, Utc};
use serde::Deserialize;
use tracing::warn;

use crate::csrf::{self, Secret};
use crate::edit::{self, Fields};
use crate::map::{self, Stop, Visit};
use crate::model::{Money, Seat, Segment, SegmentKind};
use crate::stats::Totals;
use crate::store::{self, Reservations, Ticket};
use crate::trip::{self, Booking, Grouper, Layover, Trip, format_duration};
use crate::trips::Store;

/// How the server should listen. Mirrors mailsift's
/// `--listen unix:/path` / `host:port` convention so the two are
/// deployed the same way.
///
/// Several of these can be served at once: a unix socket for a
/// reverse proxy and a TCP port for direct access, say.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Listen {
    Tcp(SocketAddr),
    Unix(PathBuf),
}

impl Listen {
    /// Parse `unix:/path`, or fall back to a TCP `SocketAddr`.
    pub fn parse(spec: &str) -> Result<Self> {
        if let Some(path) = spec.strip_prefix("unix:") {
            if path.is_empty() {
                anyhow::bail!("listen spec {spec:?} has an empty socket path");
            }
            return Ok(Self::Unix(PathBuf::from(path)));
        }
        let addr: SocketAddr = spec
            .parse()
            .with_context(|| format!("parsing listen spec {spec:?}"))?;
        Ok(Self::Tcp(addr))
    }
}

impl std::fmt::Display for Listen {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Tcp(addr) => write!(f, "{addr}"),
            Self::Unix(path) => write!(f, "unix:{}", path.display()),
        }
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
    /// Where stored trips live, from [`crate::config::trips_dir`].
    /// Editing is offered only when this is set: without somewhere to
    /// write, the buttons would be a lie.
    pub trips_dir: Option<PathBuf>,
    pub grouping: Grouper,
    /// Whose bookings count as "yours" - anyone else on the same trip
    /// is an "other traveller". Empty means no filtering: every
    /// booking is shown as-is.
    pub user: crate::config::User,
    /// URL prefix this app is mounted under, without a trailing
    /// slash; empty when served at the root. The reverse proxy strips
    /// the prefix before forwarding, so every generated link has to
    /// re-add it or the browser navigates out of the mount point.
    pub base_path: String,
    /// Secret the edit forms' CSRF tokens are derived from. Generated
    /// per process, so tokens don't outlive a restart.
    pub csrf: Secret,
    /// Live flight-status lookups, when the feature is configured.
    /// Wrapped in `Arc` because `AppState` is `Clone`ed into each
    /// request handler.
    pub flight_status: Option<Arc<crate::flight_status::Service>>,
    /// Cached coordinates for places whose reservation didn't spell
    /// them out. Filled from disk on startup and by an optional
    /// warm-up task; read-only from here.
    pub geocode: crate::geocode::Cache,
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
    async fn trips(&self) -> Result<Vec<Trip>> {
        Ok(self.view().await?.1)
    }

    /// The store and the trips as the grouper sees them. Rebuilt per
    /// request: mailsift writes continuously and an edit made in
    /// another window shouldn't leave this one stale.
    pub(crate) async fn view(&self) -> Result<(Store, Vec<Trip>)> {
        let (store, _scan, trips) = self.view_full().await?;
        Ok((store, trips))
    }

    /// Like [`view`], but also returns the raw scan. The unfiled page
    /// needs it to answer "what did mailsift file that isn't on any
    /// trip"; every other caller only wants the trips.
    pub(crate) async fn view_full(&self) -> Result<(Store, store::Scan, Vec<Trip>)> {
        let scan = store::scan(
            self.reservations_dir.as_deref(),
            self.tickets_dir.as_deref(),
        )?;
        for (path, reason) in &scan.failures {
            warn!(path = %path.display(), reason, "skipped unreadable artifact");
        }
        let mut store = self.store()?;
        // Grouper needs a snapshot of the geocode cache so the merge
        // pass can reason about how close hotels are, and Home needs
        // resolved coordinates so a place like West Hampstead
        // Thameslink counts as London without the user having to
        // enumerate every station name. Taken per request: the
        // warm-up populates the cache over time and a later request
        // should see the richer data.
        let snapshot = self.geocode.snapshot().await;
        let grouper = Grouper {
            grouping: self.grouping.grouping,
            home: self.grouping.home.with_resolved_coords(&snapshot),
            geocode: snapshot,
        };
        // Trips are filed as they are worked out, so a booking that
        // has just arrived joins its trip without anyone asking. With
        // nowhere to write, this still renders - it just can't keep
        // what it found.
        let trips = match self.trips_dir.is_some() {
            true => trip::persist(&scan, &grouper, &mut store)?,
            false => trip::group_with(&scan, &grouper, &store),
        };
        Ok((store, scan, trips))
    }

    pub(crate) fn store(&self) -> Result<Store> {
        let Some(dir) = self.trips_dir.as_deref() else {
            return Ok(Store::default());
        };
        let store = Store::load(dir)?;
        for (path, reason) in &store.failures {
            warn!(path = %path.display(), reason, "skipped unreadable trip");
        }
        Ok(store)
    }

    /// Whether editing is available. Without a store directory the
    /// operations have nowhere to write, so the UI shouldn't offer
    /// buttons that can only fail.
    fn editable(&self) -> bool {
        self.trips_dir.is_some()
    }

    /// The hidden CSRF field every edit form carries.
    fn csrf_field(&self) -> String {
        format!(
            "<input type=hidden name=csrf value=\"{}\">",
            esc(&self.csrf.token())
        )
    }

    /// The reservations directory as a writer, if one is configured.
    pub(crate) fn reservations(&self) -> Option<Reservations> {
        self.reservations_dir.clone().map(Reservations::new)
    }
}

pub fn router(state: AppState) -> Router {
    // Editing is POST-only: a GET that changes state would be
    // followed by anything that prefetches links.
    Router::new()
        .route("/", get(index))
        .route("/trip/:id", get(show_trip))
        .route("/trip/:id/ical", get(trip_ical))
        .route("/ticket/:slug", get(ticket))
        .route("/reservation/*source", get(reservation_view))
        .route("/unfiled", get(unfiled_page))
        .route("/assets/leaflet.js", get(leaflet_js))
        .route("/assets/leaflet.css", get(leaflet_css))
        .route("/trip/:id/update", post(update_trip))
        .route("/trip/:id/delete", post(delete_trip))
        .route("/trip/:id/remove", post(remove_reservation))
        .route("/move", post(move_reservation))
        .route("/merge", post(merge_trips))
        .route("/create", post(create_trip))
        .route("/unfiled/attach", post(attach_unfiled))
        .route("/unfiled/dismiss", post(dismiss_unfiled))
        .route("/unfiled/restore", post(restore_dismissed))
        .merge(crate::api::routes())
        .with_state(Arc::new(state))
}

/// Serve the bundled Leaflet JavaScript. Compiled into the binary
/// (`include_str!`) so the map works without a network connection to
/// a CDN.
async fn leaflet_js() -> Response {
    static JS: &str = include_str!("../assets/leaflet.js");
    asset(JS, "application/javascript; charset=utf-8")
}

/// Serve the bundled Leaflet stylesheet.
async fn leaflet_css() -> Response {
    static CSS: &str = include_str!("../assets/leaflet.css");
    asset(CSS, "text/css; charset=utf-8")
}

/// Common response shape for the bundled assets: fixed content-type
/// and a long cache header, since the bytes only change on a tripmate
/// upgrade.
fn asset(body: &'static str, content_type: &'static str) -> Response {
    (
        [
            (header::CONTENT_TYPE, content_type),
            (header::CACHE_CONTROL, "public, max-age=31536000, immutable"),
        ],
        body,
    )
        .into_response()
}

/// Serve the app on every requested socket at once.
///
/// All of them are bound before any is served, so a half-usable
/// server isn't left running when the second address is already taken.
/// Ctrl-C stops them together.
pub async fn serve(state: AppState, listen: &[Listen], socket_mode: Option<u32>) -> Result<()> {
    if listen.is_empty() {
        anyhow::bail!("no listen address given");
    }
    let app = router(state);
    let mode = socket_mode.unwrap_or(DEFAULT_SOCKET_MODE);

    let mut bound = Vec::with_capacity(listen.len());
    for spec in listen {
        bound.push(bind(spec, mode).await?);
    }

    // One Ctrl-C wakes every accept loop: the signal future is
    // awaited once and the result fanned out over a watch channel,
    // since `tokio::signal::ctrl_c` can't be awaited from several
    // places at once.
    let (tx, rx) = tokio::sync::watch::channel(false);
    tokio::spawn(async move {
        shutdown().await;
        let _ = tx.send(true);
    });

    let mut tasks = Vec::with_capacity(bound.len());
    for listener in bound {
        let app = app.clone();
        let rx = rx.clone();
        tasks.push(tokio::spawn(async move { listener.serve(app, rx).await }));
    }

    // Any listener failing takes the whole server down: the remaining
    // ones would otherwise keep the process alive while silently
    // serving less than was asked for.
    let mut result = Ok(());
    for task in tasks {
        match task.await {
            Ok(Ok(())) => {}
            Ok(Err(err)) => {
                if result.is_ok() {
                    result = Err(err);
                }
            }
            Err(err) => {
                if result.is_ok() {
                    result = Err(anyhow::Error::new(err).context("listener task panicked"));
                }
            }
        }
    }
    result
}

/// A bound socket, ready to accept.
enum Bound {
    Tcp(tokio::net::TcpListener),
    Unix(tokio::net::UnixListener, PathBuf),
}

/// Bind one [`Listen`], logging what was bound. Binding is separated
/// from accepting so every address is checked before the first
/// request is served.
async fn bind(listen: &Listen, mode: u32) -> Result<Bound> {
    match listen {
        Listen::Tcp(addr) => {
            let listener = tokio::net::TcpListener::bind(addr)
                .await
                .with_context(|| format!("binding {addr}"))?;
            let bound = listener.local_addr().unwrap_or(*addr);
            tracing::info!(%bound, "listening");
            Ok(Bound::Tcp(listener))
        }
        Listen::Unix(path) => {
            // Best-effort removal of a stale socket. systemd's
            // ExecStartPre does this too, but running by hand benefits.
            let _ = fs::remove_file(path);
            let listener = tokio::net::UnixListener::bind(path)
                .with_context(|| format!("binding {}", path.display()))?;
            {
                use std::os::unix::fs::PermissionsExt;
                let mut perms = fs::metadata(path)
                    .with_context(|| format!("stat {}", path.display()))?
                    .permissions();
                perms.set_mode(mode);
                fs::set_permissions(path, perms)
                    .with_context(|| format!("chmod {}", path.display()))?;
            }
            tracing::info!(path = %path.display(), mode = format!("{mode:o}"), "listening");
            Ok(Bound::Unix(listener, path.clone()))
        }
    }
}

impl Bound {
    /// Accept until `shutdown` flips. The unix socket is unlinked on
    /// the way out so a restart doesn't trip over it.
    async fn serve(
        self,
        app: Router,
        mut shutdown: tokio::sync::watch::Receiver<bool>,
    ) -> Result<()> {
        match self {
            Self::Tcp(listener) => axum::serve(listener, app)
                .with_graceful_shutdown(async move {
                    let _ = shutdown.wait_for(|stop| *stop).await;
                })
                .await
                .context("serving HTTP"),
            Self::Unix(listener, path) => {
                let result = serve_unix(listener, app, shutdown).await;
                let _ = fs::remove_file(&path);
                result
            }
        }
    }
}

/// Accept-loop for a unix socket. axum 0.7's `serve` only takes a
/// `TcpListener`, so hyper is driven directly here. Each connection
/// gets its own task and a `Router` clone, which is cheap (an `Arc`
/// internally).
async fn serve_unix(
    listener: tokio::net::UnixListener,
    app: Router,
    mut shutdown: tokio::sync::watch::Receiver<bool>,
) -> Result<()> {
    use hyper::body::Incoming;
    use hyper::service::service_fn;
    use hyper_util::rt::{TokioExecutor, TokioIo};
    use hyper_util::server::conn::auto::Builder;
    use tower_service::Service;

    loop {
        let stream = tokio::select! {
            accepted = listener.accept() => accepted.context("accepting connection")?.0,
            _ = shutdown.wait_for(|stop| *stop) => return Ok(()),
        };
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
        let message = format!("{e:#}");
        warn!(error = message, "request failed");
        // Naming a trip or booking that doesn't exist is the caller's
        // mistake, not a server fault - a stale bookmark or a form
        // submitted after the trip was deleted in another window. So
        // is a form asking for a trip that ends before it starts.
        let status = if message.contains("no such trip") {
            StatusCode::NOT_FOUND
        } else if message.contains("before it starts") || message.contains("named more than once") {
            StatusCode::BAD_REQUEST
        } else {
            StatusCode::INTERNAL_SERVER_ERROR
        };
        Error(status, message)
    }
}

#[derive(Deserialize)]
struct IndexParams {
    #[serde(default)]
    q: Option<String>,
}

#[derive(Deserialize)]
struct TripParams {
    /// Show segments booked entirely for other travellers on this
    /// trip. Off by default: a personal timeline shouldn't be padded
    /// with bookings the user isn't on.
    #[serde(default, deserialize_with = "truthy")]
    others: bool,
}

/// Parse the query-string flag as truthy: `?others`, `?others=1`,
/// `?others=true`. Anything else (or an absent key) is false. Kept
/// permissive because the value is set by clicking a link in the UI
/// as often as by hand-editing the URL.
fn truthy<'de, D>(de: D) -> Result<bool, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let raw: Option<String> = Option::deserialize(de)?;
    let Some(v) = raw else {
        return Ok(true);
    };
    Ok(matches!(
        v.to_ascii_lowercase().as_str(),
        "" | "1" | "true" | "yes" | "on"
    ))
}

/// The search box at the top of the index. A GET-only form so the URL
/// carries the query and the result can be bookmarked or linked to.
fn search_form(query: &str, state: &AppState) -> String {
    format!(
        "<form method=get action=\"{action}\" class=search role=search>\
         <label><span class=visually-hidden>Search trips</span>\
         <input type=search name=q value=\"{q}\" \
         placeholder=\"Search by destination, name or year\"></label>\
         <button type=submit>Search</button></form>",
        action = esc(&state.url("/")),
        q = esc(query),
    )
}

async fn index(
    State(state): State<Arc<AppState>>,
    Query(params): Query<IndexParams>,
) -> Result<Html<String>, Error> {
    let query = params.q.unwrap_or_default();
    let trimmed = query.trim();
    let (store, scan, all_trips) = state.view_full().await?;
    let unfiled_count = trip::unfiled(&scan, &all_trips, &store).len();
    let trips: Vec<Trip> = all_trips
        .into_iter()
        .filter(|t| t.matches(trimmed))
        .collect();
    let (upcoming, past) = trip::partition(trips, Utc::now());

    let mut body = String::new();
    let heading_actions = match state.editable() {
        true => format!(
            " <span class=header-actions>{}</span>",
            new_trip_popover(&state)
        ),
        false => String::new(),
    };
    let _ = write!(body, "<h1>Trips{heading_actions}</h1>");
    body.push_str(&search_form(&query, &state));
    if unfiled_count > 0 {
        let _ = write!(
            body,
            "<p class=unfiled-note><a href=\"{href}\">{unfiled_count} reservation{s} \
             not on any trip</a></p>",
            href = esc(&state.url("/unfiled")),
            s = if unfiled_count == 1 { "" } else { "s" },
        );
    }

    if upcoming.is_empty() && past.is_empty() {
        if trimmed.is_empty() {
            body.push_str(
                "<p class=empty>Nothing here yet. Point tripmate at mailsift's \
                 <code>reservations_dir</code> and the trips will appear as mail arrives.</p>",
            );
        } else {
            let _ = write!(
                body,
                "<p class=empty>No trips match <q>{}</q>.</p>",
                esc(trimmed),
            );
        }
    }
    if !upcoming.is_empty() {
        body.push_str("<h2>Upcoming</h2>");
        body.push_str(&trip_list(&upcoming, &state));
    }
    if !past.is_empty() {
        body.push_str("<h2>Past</h2>");
        body.push_str(&trip_list(&past, &state));
    }
    if !upcoming.is_empty() || !past.is_empty() {
        // Drawn from the trips in view, so a search narrows the map
        // to the matches rather than always showing everything.
        let in_view: Vec<&Trip> = upcoming.iter().chain(past.iter()).collect();
        let visits = map::visited(&in_view, &state.geocode).await;
        if !visits.is_empty() {
            body.push_str("<h2>Where you've been</h2>");
            body.push_str(&world_map_panel(&visits, &state));
        }
        body.push_str("<h2>Totals</h2>");
        body.push_str(&totals_panel(upcoming.iter().chain(past.iter())));
    }
    Ok(Html(page("Trips", &body)))
}

/// The "New trip" icon on the index. Same shape as the trip-header
/// popovers: a `<details>` whose summary is the icon and whose body
/// holds the form.
fn new_trip_popover(state: &AppState) -> String {
    format!(
        "<details class=\"popover header-popover anchor-left\">\
         <summary class=iconbtn title=\"New trip\" aria-label=\"New trip\">&#x2B;</summary>\
         <div class=popup>\
         <form method=post action=\"{action}\" class=fields>{csrf}\
         <p class=note>An empty trip to fill in later. Bookings are moved into it \
         from their own pages.</p>\
         <label>Id<input name=id required placeholder=\"2027-01-japan\"></label>\
         <label>Name<input name=name></label>\
         <label>Destinations<input name=destinations placeholder=\"comma separated\"></label>\
         <label>Start<input name=start type=date required></label>\
         <label>End<input name=end type=date required></label>\
         <button type=submit>Create</button></form></div></details>",
        action = esc(&state.url("/create")),
        csrf = state.csrf_field(),
    )
}

fn trip_list(trips: &[Trip], state: &AppState) -> String {
    let today = Utc::now().date_naive();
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
        let countdown = match trip.countdown(today) {
            Some(c) => format!("<span class=eta>{}</span>", esc(&c)),
            None => String::new(),
        };
        // Others are worth surfacing here because the timeline pages
        // are what you skim on the trip page - having to open every
        // trip to see who else is on it is what the label saves.
        let (_, others) = trip.party_split(&state.user);
        let others_line = if others.is_empty() {
            String::new()
        } else {
            format!("<span class=others>with {}</span>", esc(&others.join(", ")))
        };
        let _ = write!(
            out,
            "<li><a href=\"{href}\"><span class=when>{dates}{countdown}</span>\
             <span class=title>{title}</span>\
             <span class=meta>{nights}{others_line}</span>\
             <span class=kinds>{kinds}</span></a></li>",
            href = esc(&state.url(&format!("/trip/{}", trip.id))),
            dates = esc(&date_range(trip.start_date(), trip.end_date())),
            title = esc(&trip.title()),
            nights = esc(&nights),
        );
    }
    out.push_str("</ul>");
    out
}

/// Nights, flights, mileage and countries across the given trips,
/// rendered as a small definition list.
fn totals_panel<'a>(trips: impl IntoIterator<Item = &'a Trip>) -> String {
    let t = Totals::of(trips);
    let mut out = String::from("<dl class=totals>");
    let _ = write!(
        out,
        "<div><dt>Nights</dt><dd>{}</dd></div>\
         <div><dt>Flights</dt><dd>{flights}</dd></div>\
         <div><dt>Distance</dt><dd>{distance}</dd></div>\
         <div><dt>Countries</dt><dd>{countries}</dd></div>",
        t.nights,
        flights = if t.flights_unknown_route > 0 {
            format!(
                "{} ({} without a known route)",
                t.flights, t.flights_unknown_route
            )
        } else {
            t.flights.to_string()
        },
        distance = if t.flights_unknown_route > 0 {
            format!("{} km (lower bound)", t.distance_km)
        } else {
            format!("{} km", t.distance_km)
        },
        countries = if t.countries.is_empty() {
            "-".to_string()
        } else {
            let list: Vec<&str> = t.countries.iter().map(String::as_str).collect();
            format!("{} ({})", list.len(), list.join(", "))
        },
    );
    if !t.cost.is_empty() {
        // Per-currency because converting through a live rate would
        // drift; the recorded numbers stay stable this way.
        let parts: Vec<String> = t
            .cost
            .iter()
            .map(|(currency, amount)| {
                price_label(&Money {
                    amount: *amount,
                    currency: currency.clone(),
                })
            })
            .collect();
        let _ = write!(
            out,
            "<div><dt>Cost</dt><dd>{}</dd></div>",
            esc(&parts.join(", "))
        );
    }
    out.push_str("</dl>");
    out
}

/// The "Bookings" panel: one row per PNR, listing the segments filed
/// under it and any distinct travellers named on them. A booking
/// covering both legs of a return, or every leg of a multi-passenger
/// party, shows once with everything gathered under it.
fn bookings_panel(bookings: &[Booking<'_>]) -> String {
    let mut out = String::from("<ul class=bookings>");
    for booking in bookings {
        let mut seen: std::collections::BTreeSet<String> = std::collections::BTreeSet::new();
        let mut travellers: Vec<String> = Vec::new();
        for segment in &booking.segments {
            for name in &segment.under_name {
                if seen.insert(name.to_lowercase()) {
                    travellers.push(name.clone());
                }
            }
        }
        let _ = write!(
            out,
            "<li><div class=ref>Ref <code>{}</code></div>",
            esc(booking.reference),
        );
        if !travellers.is_empty() {
            let _ = write!(
                out,
                "<div class=party>{}</div>",
                esc(&travellers.join(", "))
            );
        }
        out.push_str("<ul class=legs>");
        for segment in &booking.segments {
            let _ = write!(
                out,
                "<li><span class=when>{}</span> <span class=summary>{}</span></li>",
                esc(&segment.start.date().format("%-d %b").to_string()),
                esc(&segment.summary()),
            );
        }
        out.push_str("</ul></li>");
    }
    out.push_str("</ul>");
    out
}

/// The travellers line under the trip title. "You" comes first,
/// and "Also travelling" lists everyone else. An entirely-untagged
/// trip renders no line at all: adding one would be inventing a
/// party where the archive just didn't say.
fn party_subtitle(yours: &[String], others: &[String]) -> String {
    if yours.is_empty() && others.is_empty() {
        return String::new();
    }
    let mut parts: Vec<String> = Vec::new();
    if !yours.is_empty() {
        parts.push("<span class=you>You</span>".to_string());
    }
    if !others.is_empty() {
        parts.push(format!(
            "<span class=others>Also travelling: {}</span>",
            esc(&others.join(", "))
        ));
    }
    format!(" &middot; {}", parts.join(" &middot; "))
}

/// Group already-selected segments by the day they start on, in the
/// same order [`Trip::by_day`] does. Used when the caller has already
/// filtered the list.
fn by_day<'a>(segments: &[&'a Segment]) -> Vec<(NaiveDate, Vec<&'a Segment>)> {
    let mut days: Vec<(NaiveDate, Vec<&'a Segment>)> = Vec::new();
    for &segment in segments {
        let date = segment.start.date();
        match days.last_mut() {
            Some((d, list)) if *d == date => list.push(segment),
            _ => days.push((date, vec![segment])),
        }
    }
    days
}

async fn show_trip(
    State(state): State<Arc<AppState>>,
    AxumPath(id): AxumPath<String>,
    Query(params): Query<TripParams>,
) -> Result<Html<String>, Error> {
    let trips = state.trips().await?;
    let trip = trips
        .iter()
        .find(|t| t.id == id)
        .ok_or_else(|| Error(StatusCode::NOT_FOUND, format!("no such trip: {id}")))?;

    let visible = trip.visible_segments(&state.user, params.others);
    let hidden = trip.segments.len() - visible.len();

    let statuses = fetch_statuses(&visible, &state).await;

    let mut body = String::new();
    let countdown = match trip.countdown(Utc::now().date_naive()) {
        Some(c) => format!(" <span class=eta>{}</span>", esc(&c)),
        None => String::new(),
    };
    let (yours, others) = trip.party_split(&state.user);
    let party_line = party_subtitle(&yours, &others);
    let actions = match state.editable() {
        true => {
            let icons = format!(
                "{edit}{merge}{delete}",
                edit = edit_popover(trip, &state),
                merge = merge_popover(trip, &trips, &state),
                delete = delete_popover(trip, &state),
            );
            match icons.is_empty() {
                true => String::new(),
                false => format!(" &middot; <span class=header-actions>{icons}</span>"),
            }
        }
        false => String::new(),
    };
    let _ = write!(
        body,
        "<p class=back><a href=\"{home}\">&larr; All trips</a></p>\
         <h1>{title}</h1><p class=subtitle>{dates}{countdown} &middot; \
         <a href=\"{ical}\" class=ical>Export iCal</a>{party_line}{actions}</p>",
        home = esc(&state.url("/")),
        title = esc(&trip.title()),
        dates = esc(&date_range(trip.start_date(), trip.end_date())),
        ical = esc(&state.url(&format!("/trip/{}/ical", trip.id))),
    );

    let stops = map::stops(trip, &state.grouping.home, &state.geocode).await;
    if !stops.is_empty() {
        body.push_str(&map_panel(&stops, &state));
    }

    body.push_str("<ol class=timeline>");
    for (date, segments) in by_day(&visible) {
        let _ = write!(
            body,
            "<li class=day><h2>{}</h2><ul class=segments>",
            esc(&date.format("%A %-d %B %Y").to_string())
        );
        for segment in segments {
            // Layover-before is answered against the full segment list
            // so a hidden layover doesn't reappear when its neighbour
            // filters out.
            let index = trip
                .segments
                .iter()
                .position(|s| std::ptr::eq(s, segment))
                .unwrap_or(0);
            if let Some(layover) = trip.layover_before(index) {
                body.push_str(&layover_entry(&layover));
            }
            let status = statuses.get(&segment.source);
            body.push_str(&segment_entry(segment, trip, &state, &trips, status));
        }
        body.push_str("</ul></li>");
    }
    body.push_str("</ol>");

    // Offer to reveal segments booked entirely for other travellers,
    // and to hide them again once shown. Only appears when there is
    // actually something to toggle.
    if params.others && !state.user.is_empty() {
        let _ = write!(
            body,
            "<p class=others-toggle><a href=\"{href}\">Hide other travellers' bookings</a></p>",
            href = esc(&state.url(&format!("/trip/{}", trip.id))),
        );
    } else if hidden > 0 {
        let _ = write!(
            body,
            "<p class=others-toggle><a href=\"{href}\">Show {hidden} booking{s} for other travellers</a></p>",
            href = esc(&state.url(&format!("/trip/{}?others=1", trip.id))),
            s = if hidden == 1 { "" } else { "s" },
        );
    }

    let bookings = trip.bookings();
    let visible_bookings: Vec<Booking<'_>> = bookings
        .into_iter()
        .filter(|b| {
            b.segments
                .iter()
                .any(|s| visible.iter().any(|v| std::ptr::eq(*v, *s)))
        })
        .collect();
    if !visible_bookings.is_empty() {
        body.push_str("<h2>Bookings</h2>");
        body.push_str(&bookings_panel(&visible_bookings));
    }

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

/// The trip-metadata editor as a header popover: rename, set the
/// destinations, adjust the dates. Sits with the other trip icons in
/// the subtitle so the read view isn't cluttered by an edit panel.
fn edit_popover(trip: &Trip, state: &AppState) -> String {
    format!(
        "<details class=\"popover header-popover\">\
         <summary class=iconbtn title=\"Edit trip\" aria-label=\"Edit\">&#x270E;</summary>\
         <div class=popup>\
         <form method=post action=\"{action}\" class=fields>{csrf}\
         <label>Name<input name=name value=\"{name}\" placeholder=\"{placeholder}\"></label>\
         <label>Destinations<input name=destinations value=\"{destinations}\" \
         placeholder=\"comma separated\"></label>\
         <label>Start<input name=start type=date value=\"{start}\"></label>\
         <label>End<input name=end type=date value=\"{end}\"></label>\
         <button type=submit>Save</button></form></div></details>",
        action = esc(&state.url(&format!("/trip/{}/update", trip.id))),
        csrf = state.csrf_field(),
        name = esc(trip
            .stored
            .as_ref()
            .and_then(|t| t.name.as_deref())
            .unwrap_or("")),
        placeholder = esc(&trip.title()),
        destinations = esc(&trip.destinations().join(", ")),
        start = esc(&trip.start_date().to_string()),
        end = esc(&trip.end_date().to_string()),
    )
}

/// The merge icon in the trip header, and the popover holding the
/// merge form. Same shape as the per-segment actions: `<details>` for
/// the no-JS case, promoted to a floating popover by the page script.
fn merge_popover(trip: &Trip, trips: &[Trip], state: &AppState) -> String {
    let others = neighbours(trip, trips);
    if others.is_empty() {
        return String::new();
    }
    format!(
        "<details class=\"popover header-popover\">\
         <summary class=iconbtn title=\"Merge in another trip\" aria-label=\"Merge\">\
         &#x22C8;</summary><div class=popup>\
         <form method=post action=\"{action}\" class=fields>{csrf}\
         <input type=hidden name=into value=\"{into}\">\
         <label>Merge in<select name=from required>\
         <option value=\"\">Pick a trip</option>{options}</select></label>\
         <button type=submit>Merge</button></form></div></details>",
        action = esc(&state.url("/merge")),
        csrf = state.csrf_field(),
        into = esc(&trip.id),
        options = trip_options(&others),
    )
}

/// The trash icon in the trip header, with a confirmation popover.
/// Only shown for stored trips: an inferred one has no record to
/// forget, and `edit::delete` would fail with `no such trip`.
fn delete_popover(trip: &Trip, state: &AppState) -> String {
    if !trip.is_stored() {
        return String::new();
    }
    format!(
        "<details class=\"popover header-popover\">\
         <summary class=\"iconbtn danger\" title=\"Delete this trip\" \
         aria-label=\"Delete\">&#x1F5D1;</summary><div class=popup>\
         <form method=post action=\"{action}\" class=\"fields danger\">{csrf}\
         <p class=note>Discards the name and dates set here. The bookings \
         are regrouped from scratch, so a trip like this one will reappear. \
         Nothing in the mail archive is touched.</p>\
         <button type=submit>Delete this trip</button></form></div></details>",
        action = esc(&state.url(&format!("/trip/{}/delete", trip.id))),
        csrf = state.csrf_field(),
    )
}

/// Other trips, closest in time first: a trip you want to merge with
/// or move a booking to is almost always one of the nearby ones.
fn neighbours<'a>(trip: &Trip, trips: &'a [Trip]) -> Vec<&'a Trip> {
    let mut others: Vec<&Trip> = trips.iter().filter(|t| t.id != trip.id).collect();
    let anchor = trip.start();
    others.sort_by_key(|t| (t.start() - anchor).abs());
    others.truncate(25);
    others
}

fn trip_options(trips: &[&Trip]) -> String {
    let mut out = String::new();
    for trip in trips {
        let _ = write!(
            out,
            "<option value=\"{id}\">{label}</option>",
            id = esc(&trip.id),
            label = esc(&format!(
                "{} - {}",
                date_range(trip.start_date(), trip.end_date()),
                trip.title()
            )),
        );
    }
    out
}

/// The map panel: an OpenStreetMap tile container plus the trip's
/// stops encoded as JSON for the Leaflet init script to plot. Leaflet's
/// CSS and JS are bundled in the binary and only referenced on pages
/// that actually draw a map, so the index and map-less trips don't
/// pay for them.
///
/// Tiles come from OpenStreetMap's public tile server at page-view
/// time, which is what the OSM attribution requires acknowledging.
fn map_panel(stops: &[Stop], state: &AppState) -> String {
    let points: Vec<serde_json::Value> = stops
        .iter()
        .map(|s| {
            serde_json::json!({
                "lat": s.coord.lat,
                "lon": s.coord.lon,
                "label": s.label,
            })
        })
        .collect();
    let payload = serde_json::to_string(&points).unwrap_or_else(|_| "[]".to_string());
    format!(
        "<link rel=stylesheet href=\"{css}\">\
         <div class=trip-map id=trip-map data-stops='{payload}'></div>\
         <script src=\"{js}\" defer></script>",
        css = esc(&state.url("/assets/leaflet.css")),
        js = esc(&state.url("/assets/leaflet.js")),
        payload = esc(&payload),
    )
}

/// The index page's world map: every place any trip reached, drawn
/// as markers with no line between them. Sized by visit count, so
/// the cities you return to stand out from the ones you passed
/// through once.
///
/// Shares Leaflet and the tile source with [`map_panel`], but takes
/// a separate container id - the two never appear on the same page,
/// and the init script keys off the id to decide which to draw.
fn world_map_panel(visits: &[Visit], state: &AppState) -> String {
    let points: Vec<serde_json::Value> = visits
        .iter()
        .map(|v| {
            serde_json::json!({
                "lat": v.coord.lat,
                "lon": v.coord.lon,
                "label": v.label,
                "trips": v.trips,
            })
        })
        .collect();
    let payload = serde_json::to_string(&points).unwrap_or_else(|_| "[]".to_string());
    format!(
        "<link rel=stylesheet href=\"{css}\">\
         <div class=\"trip-map world-map\" id=world-map data-stops='{payload}'></div>\
         <script src=\"{js}\" defer></script>",
        css = esc(&state.url("/assets/leaflet.css")),
        js = esc(&state.url("/assets/leaflet.js")),
        payload = esc(&payload),
    )
}

/// The "3h 15m in AMS" row shown between two connecting travel legs.
fn layover_entry(layover: &Layover) -> String {
    format!(
        "<li class=layover><span class=time></span>\
         <div class=detail><span class=summary>{duration} in {place}</span></div></li>",
        duration = esc(&format_duration(layover.duration)),
        place = esc(layover.at.label()),
    )
}

/// Render a seat as a single note. Number is the anchor; coach/row
/// and class are pulled in when the extractor has them.
fn seat_label(seat: &Seat) -> String {
    let mut head = match &seat.number {
        Some(n) => format!("Seat {n}"),
        None => "Seat".to_string(),
    };
    let extras: Vec<String> = [
        seat.section.as_ref().map(|s| format!("Coach {s}")),
        seat.row.as_ref().map(|r| format!("Row {r}")),
        seat.class.clone(),
    ]
    .into_iter()
    .flatten()
    .collect();
    if !extras.is_empty() {
        head.push_str(" (");
        head.push_str(&extras.join(", "));
        head.push(')');
    }
    head
}

/// Room and guest counts on a lodging booking: "1 room, 2 adults".
/// Renders whichever of the two are present; nothing when both are
/// missing, so the caller can skip the note entirely.
fn room_label(segment: &Segment) -> Option<String> {
    let mut parts: Vec<String> = Vec::new();
    if let Some(rooms) = segment.num_rooms {
        parts.push(match rooms {
            1 => "1 room".to_string(),
            n => format!("{n} rooms"),
        });
    }
    if let Some(adults) = segment.num_adults {
        parts.push(match adults {
            1 => "1 adult".to_string(),
            n => format!("{n} adults"),
        });
    }
    (!parts.is_empty()).then(|| parts.join(", "))
}

/// Format a price with a currency symbol when we recognise it and
/// the ISO code otherwise. Trailing `.00` is dropped so a whole-number
/// price reads cleanly.
fn price_label(price: &Money) -> String {
    let amount = if price.amount.fract() == 0.0 {
        format!("{:.0}", price.amount)
    } else {
        format!("{:.2}", price.amount)
    };
    let symbol = match price.currency.as_str() {
        "EUR" => Some("€"),
        "GBP" => Some("£"),
        "USD" => Some("$"),
        "JPY" => Some("¥"),
        _ => None,
    };
    match symbol {
        Some(s) => format!("{s}{amount}"),
        None => format!("{} {}", price.currency, amount),
    }
}

/// Fetch live status for every visible Flight segment in the trip's
/// lookahead window, concurrently. Returns a map keyed by
/// `segment.source` so the renderer can pull the right entry per row.
///
/// When the feature is off, when no segments qualify, or when the
/// provider has nothing to say, the map is empty and the page renders
/// as it did before.
async fn fetch_statuses(
    visible: &[&Segment],
    state: &AppState,
) -> std::collections::HashMap<String, crate::flight_status::Status> {
    let mut out = std::collections::HashMap::new();
    let Some(service) = state.flight_status.as_ref() else {
        return out;
    };
    let now = Utc::now();
    let mut jobs = Vec::new();
    for segment in visible {
        if segment.kind != SegmentKind::Flight {
            continue;
        }
        if !service.is_in_window(segment.start.instant(), now) {
            continue;
        }
        let Some((flight, date)) = crate::flight_status::key_for(segment) else {
            continue;
        };
        let origin = segment
            .origin
            .as_ref()
            .and_then(|p| p.code.as_deref())
            .map(str::to_string);
        let source = segment.source.clone();
        let service = service.clone();
        jobs.push(tokio::spawn(async move {
            let status = service.lookup(&flight, date, origin.as_deref(), now).await;
            (source, status)
        }));
    }
    // A trip has at most a handful of flights, so spawning one task
    // per lookup is fine.
    for job in jobs {
        match job.await {
            Ok((source, Some(status))) => {
                out.insert(source, status);
            }
            Ok((_, None)) => {}
            Err(err) => tracing::warn!(error = %err, "flight-status task"),
        }
    }
    out
}

fn segment_entry(
    segment: &Segment,
    trip: &Trip,
    state: &AppState,
    trips: &[Trip],
    status: Option<&crate::flight_status::Status>,
) -> String {
    let others_only = trip::is_others_only(segment, &state.user);
    let extra_class = if others_only { " for-others" } else { "" };
    let mut out = format!(
        "<li class=\"segment {kind}{extra_class}\"><span class=time>{time}</span>\
         <div class=detail><span class=summary>{summary}{pill}</span>",
        kind = segment.kind.as_str(),
        time = esc(&time_range(segment)),
        summary = esc(&segment.summary()),
        pill = status.map(status_pill).unwrap_or_default(),
    );

    let mut notes: Vec<String> = Vec::new();
    if let Some(status) = status {
        notes.extend(status_notes(status));
    }
    if let Some(provider) = &segment.provider {
        // For a stay or a meal the provider is already the summary.
        if segment.kind.is_travel() {
            notes.push(esc(provider));
        }
    }
    if let Some(cabin) = &segment.cabin {
        notes.push(esc(cabin));
    }
    if let Some(place) = segment
        .origin
        .as_ref()
        .filter(|_| !segment.kind.is_travel())
        && let Some(address) = &place.address
    {
        notes.push(esc(address));
    }
    if let Some(seat) = &segment.seat {
        notes.push(esc(&seat_label(seat)));
    }
    if let Some(rooms) = room_label(segment) {
        notes.push(esc(&rooms));
    }
    if let Some(price) = &segment.price {
        notes.push(esc(&price_label(price)));
    }
    if let Some(number) = &segment.reservation_number {
        notes.push(format!("Ref <code>{}</code>", esc(number)));
    }
    if !segment.under_name.is_empty() {
        // Prefix with "For:" when the segment is booked for someone
        // else on the trip, so it doesn't read as though the user is
        // travelling under that name.
        let label = if others_only { "For: " } else { "" };
        notes.push(format!("{label}{}", esc(&segment.under_name.join(", "))));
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
    // Vendor-provided actions (Ticketmaster's ViewAction, hotel
    // ViewBookings, etc.) render as their own labelled links. The
    // extractor's name for the action reads better than any generic
    // string we'd invent, so we use it as the label - fall back to
    // "Open" when the action didn't carry one.
    for action in &segment.actions {
        let label = action.name.as_deref().unwrap_or("Open");
        let _ = write!(
            out,
            "<span class=notes><a href=\"{}\" rel=noreferrer>{}</a></span>",
            esc(&action.url),
            esc(label),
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
    // The details link is always available; the move/remove icons
    // only when the trip is stored and there's somewhere to move to.
    // Both live in the same row so they align.
    out.push_str(&segment_actions(segment, trip, state, trips));

    out.push_str("</div></li>");
    out
}

/// The status pill shown next to a flight's summary line. Kind is the
/// coarse state; the exact delay minutes and gate/terminal go into the
/// notes row underneath, so the pill stays short at a glance.
fn status_pill(status: &crate::flight_status::Status) -> String {
    format!(
        " <span class=\"status status-{cls}\" title=\"as of {fetched}\">{label}</span>",
        cls = status.state.as_str(),
        label = esc(status.state.label()),
        fetched = esc(&status.fetched_at.format("%H:%M UTC").to_string()),
    )
}

/// Extra flight-status detail worth putting in the notes row: delay
/// amount, and any assigned gate/terminal. Skipped when the provider
/// gave us nothing beyond the pill.
fn status_notes(status: &crate::flight_status::Status) -> Vec<String> {
    let mut notes = Vec::new();
    if let (Some(sched), Some(actual)) = (status.scheduled_departure, status.actual_departure) {
        let delta = actual.signed_duration_since(sched);
        let mins = delta.num_minutes();
        if mins.abs() >= 1 {
            let label = if mins > 0 {
                format!("Departing {} late", trip::format_duration(delta))
            } else {
                format!("Departing {} early", trip::format_duration(-delta))
            };
            notes.push(esc(&label));
        }
    }
    let mut gate = String::new();
    if let Some(t) = &status.departure_terminal {
        gate.push_str(&format!("Terminal {}", esc(t)));
    }
    if let Some(g) = &status.departure_gate {
        if !gate.is_empty() {
            gate.push(' ');
        }
        gate.push_str(&format!("Gate {}", esc(g)));
    }
    if !gate.is_empty() {
        notes.push(gate);
    }
    notes
}

/// The icon row and its popup forms. Each `<details>` is the popup;
/// its `<summary>` is the icon. This works without JavaScript (it
/// opens inline) and JS enhances it into a floating popover so it
/// doesn't push the timeline around.
fn segment_actions(segment: &Segment, trip: &Trip, state: &AppState, trips: &[Trip]) -> String {
    let others = neighbours(trip, trips);
    let editable = state.editable();
    let can_move = editable && !others.is_empty();
    let can_split = editable && trip.segments.len() > 1;
    let can_remove = editable && trip.is_stored();

    let mut out = String::from("<div class=actions>");
    let _ = write!(
        out,
        "<a href=\"{href}\" class=iconbtn title=\"View booking details\" \
         aria-label=\"Details\">&#x2139;</a>",
        href = esc(&state.url(&format!("/reservation/{}", segment.source))),
    );

    if can_move || can_split {
        // One dropdown covers both moving to an existing trip and
        // splitting into a new one - "Create new trip" is a sentinel
        // option the /move handler dispatches on.
        let new_option = match can_split {
            true => format!(
                "<option value=\"{sentinel}\">Create new trip</option>",
                sentinel = MOVE_TO_NEW_TRIP,
            ),
            false => String::new(),
        };
        let _ = write!(
            out,
            "<details class=popover><summary class=iconbtn title=\"Move to another trip\" \
             aria-label=\"Move\">&#x279C;</summary><div class=popup>\
             <form method=post action=\"{action}\" class=fields>{csrf}\
             <input type=hidden name=reservation value=\"{reservation}\">\
             <label>Move to<select name=to required>\
             <option value=\"\">Pick a trip</option>{new_option}{options}</select></label>\
             <button type=submit>Move</button></form></div></details>",
            action = esc(&state.url("/move")),
            csrf = state.csrf_field(),
            reservation = esc(&segment.source),
            options = trip_options(&others),
        );
    }

    if can_remove {
        let _ = write!(
            out,
            "<details class=popover><summary class=\"iconbtn danger\" \
             title=\"Remove from this trip\" aria-label=\"Remove\">&#x2715;</summary>\
             <div class=popup>\
             <form method=post action=\"{action}\" class=\"fields danger\">{csrf}\
             <input type=hidden name=reservation value=\"{reservation}\">\
             <p class=note>Take this booking off the trip. It will stay off until you \
             move it into one; the mail archive is untouched.</p>\
             <button type=submit>Remove</button></form></div></details>",
            action = esc(&state.url(&format!("/trip/{}/remove", trip.id))),
            csrf = state.csrf_field(),
            reservation = esc(&segment.source),
        );
    }

    out.push_str("</div>");
    out
}

fn ticket_link(ticket: &Ticket, state: &AppState) -> String {
    // A ticket is "for someone else" only when we know both who and
    // who *you* are, and the two don't match. An unknown holder or an
    // unconfigured user renders neutrally rather than flagging every
    // ticket in the archive.
    let for_other = match (&ticket.under_name, state.user.is_empty()) {
        (Some(name), false) => !state.user.matches(name),
        _ => false,
    };
    let class = if for_other { " class=for-others" } else { "" };
    let suffix = match (&ticket.under_name, for_other) {
        (Some(name), true) => format!(" <span class=for>(for {})</span>", esc(name)),
        _ => String::new(),
    };
    format!(
        "<li{class}><a href=\"{href}\">{label}</a>{suffix}</li>",
        href = esc(&state.url(&format!("/ticket/{}", ticket.slug))),
        label = esc(&ticket.slug),
    )
}

/// Reservations that never landed on a trip page. Rendered so you
/// can attach them to an existing trip or start a new one from them,
/// with nearby-in-date trips suggested first.
///
/// Read-only, so no CSRF. The forms it renders POST to
/// `/unfiled/attach`, `/unfiled/dismiss`, `/unfiled/restore` and
/// `/create`, which are token-checked.
async fn unfiled_page(State(state): State<Arc<AppState>>) -> Result<Html<String>, Error> {
    let (store, scan, trips) = state.view_full().await?;
    let items = trip::unfiled(&scan, &trips, &store);

    let mut body = String::new();
    let _ = write!(
        body,
        "<p class=back><a href=\"{home}\">&larr; All trips</a></p>\
         <h1>Unfiled</h1>\
         <p class=subtitle>Reservations mailsift filed but no trip has claimed. \
         Attach one to a trip, or turn it into a new trip.</p>",
        home = esc(&state.url("/")),
    );

    if items.is_empty() {
        body.push_str("<p class=empty>Nothing unfiled - every reservation is on a trip.</p>");
    } else {
        body.push_str("<ul class=unfiled>");
        for item in &items {
            body.push_str(&unfiled_entry(item, &trips, &state));
        }
        body.push_str("</ul>");
    }

    body.push_str(&dismissed_section(&scan, &store, &state));
    Ok(Html(page("Unfiled", &body)))
}

/// The dismissed reservations, listed under the unfiled ones so a
/// dismissal can be taken back. Collapsed by default: this is a
/// record of decisions already made, not a list that wants working
/// through.
///
/// A dismissed reservation that has since left the archive is listed
/// by its source path alone - we can't summarise segments that are no
/// longer there, and dropping it silently would strand the entry with
/// no way to undo it.
fn dismissed_section(scan: &store::Scan, store: &Store, state: &AppState) -> String {
    let dismissed = store.dismissed();
    if dismissed.is_empty() {
        return String::new();
    }

    let mut by_source: BTreeMap<&str, Vec<&Segment>> = BTreeMap::new();
    for segment in scan.segments() {
        if dismissed.contains(&segment.source) {
            by_source.entry(&segment.source).or_default().push(segment);
        }
    }

    let mut out = format!(
        "<details class=dismissed-list><summary>Dismissed ({count})</summary>\
         <p class=subtitle>Not part of any trip. Nothing here was deleted.</p>\
         <ul class=unfiled>",
        count = dismissed.len(),
    );
    for source in dismissed {
        let summaries: Vec<String> = by_source
            .get(source.as_str())
            .map(|segments| segments.iter().map(|s| s.summary()).collect())
            .unwrap_or_default();
        let _ = write!(
            out,
            "<li class=unfiled-item><div class=meta>\
             <span class=source>{source}</span></div><ul class=segments-plain>",
            source = esc(source),
        );
        for summary in &summaries {
            let _ = write!(
                out,
                "<li><a class=summary href=\"{href}\">{summary}</a></li>",
                href = esc(&state.url(&format!("/reservation/{source}"))),
                summary = esc(summary),
            );
        }
        if summaries.is_empty() {
            out.push_str("<li><span class=summary>No longer in the archive</span></li>");
        }
        out.push_str("</ul>");
        if state.editable() {
            let _ = write!(
                out,
                "<div class=actions><form method=post action=\"{action}\">{csrf}\
                 <input type=hidden name=reservation value=\"{reservation}\">\
                 <button type=submit>Restore</button></form></div>",
                action = esc(&state.url("/unfiled/restore")),
                csrf = state.csrf_field(),
                reservation = esc(source),
            );
        }
        out.push_str("</li>");
    }
    out.push_str("</ul></details>");
    out
}

/// One row on the unfiled page: the date and summary of each segment
/// the reservation carries, plus (if editing is enabled) the forms to
/// attach or split it off into a new trip.
fn unfiled_entry(item: &trip::Unfiled, trips: &[Trip], state: &AppState) -> String {
    let dates = span_label(item);
    let details = esc(&state.url(&format!("/reservation/{}", item.source)));
    let mut out = format!(
        "<li class=unfiled-item><div class=meta>\
         <span class=when>{dates}</span> \
         <span class=source>{source}</span></div>\
         <ul class=segments-plain>",
        dates = esc(&dates),
        source = esc(&item.source),
    );
    // The whole summary is the link to the booking, so clicking the
    // row reads the way it does on a trip page - where the same
    // reservation page sits behind an icon.
    for segment in &item.segments {
        let _ = write!(
            out,
            "<li><a class=summary href=\"{details}\">{}</a></li>",
            esc(&segment.summary())
        );
    }
    out.push_str("</ul>");
    if state.editable() {
        out.push_str(&unfiled_actions(item, trips, state));
    }
    out.push_str("</li>");
    out
}

/// The `<time>` label for an unfiled item: one date if it starts and
/// ends the same day, else a range.
fn span_label(item: &trip::Unfiled) -> String {
    let start = item.start().date_naive();
    let end = item.end().date_naive();
    date_range(start, end)
}

/// Attach and split-off forms for one unfiled item, laid out the same
/// way the per-segment actions on a trip are: two `<details>` popovers
/// that promote to floating popups when JS is on.
fn unfiled_actions(item: &trip::Unfiled, trips: &[Trip], state: &AppState) -> String {
    let suggested = trip::suggest_trips_for(item, trips);
    let has_trips = !suggested.is_empty();
    let mut out = String::from("<div class=actions>");

    if has_trips {
        let options = trip_options(&suggested.iter().take(25).copied().collect::<Vec<_>>());
        let _ = write!(
            out,
            "<details class=popover><summary class=iconbtn title=\"Attach to a trip\" \
             aria-label=\"Attach\">&#x279C;</summary><div class=popup>\
             <form method=post action=\"{action}\" class=fields>{csrf}\
             <input type=hidden name=reservation value=\"{reservation}\">\
             <label>Attach to<select name=to required>\
             <option value=\"\">Pick a trip</option>{options}</select></label>\
             <button type=submit>Attach</button></form></div></details>",
            action = esc(&state.url("/unfiled/attach")),
            csrf = state.csrf_field(),
            reservation = esc(&item.source),
        );
    }

    // Start a new trip from this reservation. Same shape as the "New
    // trip" popover on the index, but the id is generated by the
    // server - the user just tweaks name / destinations if they want.
    let start = item.start().date_naive();
    let end = item.end().date_naive();
    let suggested = trip::suggested_for(item, &state.grouping.home, trips);
    let _ = write!(
        out,
        "<details class=popover><summary class=iconbtn title=\"Start a new trip from this\" \
         aria-label=\"New trip\">&#x2B;</summary><div class=popup>\
         <form method=post action=\"{action}\" class=fields>{csrf}\
         <input type=hidden name=reservation value=\"{reservation}\">\
         <p class=note>A new trip built around this reservation. You can add more later.</p>\
         <label>Name<input name=name value=\"{name}\" placeholder=\"{name_hint}\"></label>\
         <label>Destinations<input name=destinations value=\"{destinations}\" \
         placeholder=\"comma separated\"></label>\
         <label>Start<input name=start type=date value=\"{start}\" required></label>\
         <label>End<input name=end type=date value=\"{end}\" required></label>\
         <button type=submit>Create</button></form></div></details>",
        action = esc(&state.url("/create")),
        csrf = state.csrf_field(),
        reservation = esc(&item.source),
        name = esc(suggested.title.as_deref().unwrap_or("")),
        name_hint = esc(suggested.title.as_deref().unwrap_or("Trip name")),
        destinations = esc(&suggested.destinations.join(", ")),
        start = esc(&start.to_string()),
        end = esc(&end.to_string()),
    );

    // Dismissing submits straight away rather than asking first:
    // nothing is deleted and the dismissed section at the bottom of
    // the page offers it back, so a confirmation would only be in
    // the way.
    let _ = write!(
        out,
        "<form method=post action=\"{action}\" class=inline>{csrf}\
         <input type=hidden name=reservation value=\"{reservation}\">\
         <button type=submit class=iconbtn title=\"Dismiss this item\" \
         aria-label=\"Dismiss\">&#x2715;</button></form>",
        action = esc(&state.url("/unfiled/dismiss")),
        csrf = state.csrf_field(),
        reservation = esc(&item.source),
    );

    out.push_str("</div>");
    out
}

/// Serve a trip's timeline as an iCalendar feed.
///
/// The URL is stable across scans, so a calendar client can
/// subscribe to it and pick up new bookings as they land. No CSRF -
/// this is a read, and the URL is meant to be given to another
/// service.
async fn trip_ical(
    State(state): State<Arc<AppState>>,
    AxumPath(id): AxumPath<String>,
) -> Result<Response, Error> {
    let trips = state.trips().await?;
    let trip = trips
        .iter()
        .find(|t| t.id == id)
        .ok_or_else(|| Error(StatusCode::NOT_FOUND, format!("no such trip: {id}")))?;
    let body = crate::ical::trip_to_ics(trip);
    Ok((
        [
            (
                header::CONTENT_TYPE,
                "text/calendar; charset=utf-8".to_string(),
            ),
            (
                header::CONTENT_DISPOSITION,
                format!("inline; filename=\"{}.ics\"", trip.id),
            ),
        ],
        body,
    )
        .into_response())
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

#[derive(Debug, serde::Deserialize, Default)]
struct ReservationParams {
    format: Option<String>,
}

/// Serve either the rendered detail page for a reservation or its raw
/// JSON when `?format=json` is set. The path segment is validated by
/// [`crate::store::validate_reservation_path`], so `..` and anything
/// but `<year>/<slug>.json` are rejected before touching disk.
async fn reservation_view(
    State(state): State<Arc<AppState>>,
    AxumPath(source): AxumPath<String>,
    Query(params): Query<ReservationParams>,
) -> Result<Response, Error> {
    let dir = state.reservations_dir.as_deref().ok_or_else(|| {
        Error(
            StatusCode::NOT_FOUND,
            "no reservations directory configured".to_string(),
        )
    })?;
    let rel = store::validate_reservation_path(&source)
        .map_err(|e| Error(StatusCode::BAD_REQUEST, format!("{e:#}")))?;
    let full = dir.join(&rel);
    let bytes = std::fs::read(&full).map_err(|e| {
        let status = match e.kind() {
            std::io::ErrorKind::NotFound => StatusCode::NOT_FOUND,
            _ => StatusCode::INTERNAL_SERVER_ERROR,
        };
        Error(status, format!("{}: {e}", full.display()))
    })?;

    if params.format.as_deref() == Some("json") {
        return Ok((
            [
                (header::CONTENT_TYPE, "application/json".to_string()),
                (
                    header::CONTENT_DISPOSITION,
                    format!("inline; filename=\"{}\"", esc_filename(&rel)),
                ),
            ],
            bytes,
        )
            .into_response());
    }

    let value: serde_json::Value =
        serde_json::from_slice(&bytes).map_err(|e| anyhow::anyhow!("parsing {source}: {e}"))?;

    let (_, _, all_trips) = state.view_full().await?;
    let containing = all_trips
        .iter()
        .find(|t| t.segments.iter().any(|s| s.source == source));

    let body = reservation_page_body(&source, &value, containing, &state);
    Ok(Html(page("Reservation", &body)).into_response())
}

/// Filename that safely fits inside a `Content-Disposition` header
/// value. Reservations are `<year>/<slug>.json`; the slug is
/// extractor-generated and stays within `A-Za-z0-9._-`, so a straight
/// substitution is enough - but be defensive against a future extractor
/// that ships a fancier filename.
fn esc_filename(rel: &Path) -> String {
    let name = rel
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("reservation.json");
    name.replace(['"', '\\', '\r', '\n'], "_")
}

fn reservation_page_body(
    source: &str,
    value: &serde_json::Value,
    containing: Option<&Trip>,
    state: &AppState,
) -> String {
    let mut out = String::new();
    let back_href = match containing {
        Some(trip) => state.url(&format!("/trip/{}", trip.id)),
        None => state.url("/"),
    };
    let back_label = match containing {
        Some(trip) => format!("&larr; {}", esc(&trip.title())),
        None => "&larr; All trips".to_string(),
    };
    let _ = write!(
        out,
        "<p class=back><a href=\"{href}\">{label}</a></p>",
        href = esc(&back_href),
        label = back_label,
    );

    // The parsed segment gives us the same fields the timeline
    // renders from; the JSON is only consulted for a few extras the
    // segment model doesn't carry (address, phone, cancellation URL).
    // A reservation currently absent from any trip still has parseable
    // segments, so fall back to a fresh parse rather than only
    // rendering "Not on any trip" - the archive is the source of
    // truth, not the current grouping.
    let fallback_segments = match containing {
        Some(_) => Vec::new(),
        None => crate::model::parse(value),
    };
    let segment = containing
        .and_then(|t| t.segments.iter().find(|s| s.source == source))
        .or_else(|| fallback_segments.first());
    let extras = ReservationExtras::from_json(value);

    let today = Utc::now().date_naive();
    render_hero(&mut out, segment, &extras, today);

    out.push_str("<dl class=facts>");
    render_when_fact(&mut out, segment, today);
    render_where_fact(&mut out, segment, &extras);
    render_booking_fact(&mut out, segment, &extras, value);
    render_who_fact(&mut out, segment, &extras);
    render_price_fact(&mut out, segment);
    render_status_fact(&mut out, &extras);
    out.push_str("</dl>");

    render_action_links(&mut out, segment, &extras);

    if let Some(trip) = containing {
        let siblings: Vec<&Segment> = trip
            .segments
            .iter()
            .filter(|s| s.source != source)
            .filter(|s| matches_reservation_number(s, value))
            .collect();
        if !siblings.is_empty() {
            out.push_str("<h2>Other legs on this booking</h2><ul class=related>");
            for sibling in siblings {
                let _ = write!(
                    out,
                    "<li><a href=\"{href}\">{when} &middot; {summary}</a></li>",
                    href = esc(&state.url(&format!("/reservation/{}", sibling.source))),
                    when = esc(&sibling.start.date().format("%-d %b %Y").to_string()),
                    summary = esc(&sibling.summary()),
                );
            }
            out.push_str("</ul>");
        }
    }

    let raw_href = format!(
        "{}?format=json",
        state.url(&format!("/reservation/{source}"))
    );
    let _ = write!(
        out,
        "<p class=raw-link><a href=\"{href}\" rel=noreferrer>View raw JSON</a> \
         &middot; <code>{source}</code></p>",
        href = esc(&raw_href),
        source = esc(source),
    );

    out
}

/// Fields the pretty view wants that aren't on [`Segment`]: address
/// lines, contact details, ticket downloads, cancel links. Pulled
/// straight from the schema.org JSON so extractor changes turn up on
/// the page without a `Segment` round trip.
#[derive(Debug, Default)]
struct ReservationExtras {
    address_lines: Vec<String>,
    /// The venue an event is held at (`reservationFor.location`),
    /// which is a different thing from the event's own name.
    venue: Option<String>,
    /// The hotel's or venue's own page, when the reservation carries
    /// one. Booking.com confirmations put their listing URL here.
    place_url: Option<String>,
    country: Option<String>,
    phone: Option<String>,
    email: Option<String>,
    passenger_email: Option<String>,
    cancel_url: Option<String>,
    modify_url: Option<String>,
    ticket_token: Option<String>,
    ticket_number: Option<String>,
    /// The `reservationStatus` URL, tail-trimmed and title-cased.
    /// Useful when a booking has been cancelled or held pending.
    status: Option<String>,
    /// `bookingTime` if the extractor kept it, ready to render as a
    /// date. Serves as a rough "when did I book this?" for a
    /// last-minute vs long-ago check.
    booking_time: Option<String>,
}

impl ReservationExtras {
    fn from_json(value: &serde_json::Value) -> Self {
        let mut extras = Self::default();
        let for_ = value.get("reservationFor");

        if let Some(place) = for_ {
            let address = place.get("address").or(Some(place));
            if let Some(a) = address {
                extras.address_lines = address_lines(a);
                extras.country = a
                    .get("addressCountry")
                    .and_then(|v| v.as_str())
                    .map(str::to_string);
            }
            extras.phone = place
                .get("telephone")
                .and_then(|v| v.as_str())
                .map(str::to_string);
            extras.place_url = string_field(place, "url").filter(|u| crate::model::is_http_url(u));
        }

        // An event's address hangs off the venue, not the booking:
        // `reservationFor` is the gig, `reservationFor.location` is
        // the hall it is in. Without this the "Where" line shows the
        // band's name and nothing else.
        if extras.address_lines.is_empty()
            && let Some(location) = for_.and_then(|f| f.get("location"))
        {
            let address = location.get("address").or(Some(location));
            if let Some(a) = address {
                extras.address_lines = address_lines(a);
                extras.country = a
                    .get("addressCountry")
                    .and_then(|v| v.as_str())
                    .map(str::to_string);
            }
            extras.venue = string_field(location, "name");
            if extras.phone.is_none() {
                extras.phone = string_field(location, "telephone");
            }
        }

        // Bus/train stops carry the address on the departure endpoint;
        // pick the departure side when the top-level didn't have one.
        if extras.address_lines.is_empty()
            && let Some(dep) = for_.and_then(|f| {
                f.get("departureBusStop")
                    .or_else(|| f.get("departureStation"))
            })
        {
            let address = dep.get("address").or(Some(dep));
            if let Some(a) = address {
                extras.address_lines = address_lines(a);
                extras.country = a
                    .get("addressCountry")
                    .and_then(|v| v.as_str())
                    .map(str::to_string);
            }
        }

        extras.cancel_url = value
            .get("cancelReservationUrl")
            .and_then(|v| v.as_str())
            .map(str::to_string);
        extras.modify_url = value
            .get("modifyReservationUrl")
            .and_then(|v| v.as_str())
            .map(str::to_string);

        if let Some(under) = value.get("underName") {
            extras.email = under
                .get("email")
                .and_then(|v| v.as_str())
                .map(str::to_string);
        }
        if let Some(ticket) = value.get("reservedTicket") {
            extras.ticket_token = ticket
                .get("ticketToken")
                .and_then(|v| v.as_str())
                .filter(|s| s.starts_with("http"))
                .map(str::to_string);
            extras.ticket_number = ticket
                .get("ticketNumber")
                .and_then(|v| v.as_str())
                .map(str::to_string);
            if extras.passenger_email.is_none()
                && let Some(email) = ticket
                    .get("underName")
                    .and_then(|u| u.get("email"))
                    .and_then(|v| v.as_str())
            {
                extras.passenger_email = Some(email.to_string());
            }
        }

        extras.status = value
            .get("reservationStatus")
            .and_then(|v| v.as_str())
            .map(reservation_status_label);
        extras.booking_time = value
            .get("bookingTime")
            .and_then(|v| v.as_str())
            .and_then(pretty_booking_time);

        extras
    }
}

/// Trim `http://schema.org/ReservationConfirmed` down to the
/// human-friendly tail ("Confirmed"). Any other URL passes through
/// unchanged.
fn reservation_status_label(raw: &str) -> String {
    let tail = raw.rsplit('/').next().unwrap_or(raw);
    tail.strip_prefix("Reservation").unwrap_or(tail).to_string()
}

/// `"2026-06-25T22:02:50Z"` → `"25 June 2026"`, or None if the
/// timestamp doesn't parse. The time of day is dropped: "when was
/// this booked?" is a date-scale question.
fn pretty_booking_time(raw: &str) -> Option<String> {
    let ts = crate::model::parse_timestamp(raw)?;
    Some(ts.date().format("%-d %B %Y").to_string())
}

/// Ordered address lines pulled from a `PostalAddress`-like object.
/// Duplicates and empties are dropped, and any line already
/// case-insensitively contained in a previous line is skipped so a
/// `streetAddress` that already spells out the locality doesn't
/// produce two near-identical lines.
fn address_lines(address: &serde_json::Value) -> Vec<String> {
    // Some extractors hand back the whole address as one string
    // ("Kristian IVs gate 2, Oslo, 0159, Norway") rather than a
    // PostalAddress. Split it on commas so it reads as the same
    // stack of lines a structured address renders to.
    if let Some(flat) = address.as_str() {
        return flat
            .split(',')
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .collect();
    }

    let street = string_field(address, "streetAddress");
    let locality_line = [
        string_field(address, "postalCode"),
        string_field(address, "addressLocality"),
    ]
    .into_iter()
    .flatten()
    .collect::<Vec<_>>()
    .join(" ");
    let locality_line = if locality_line.trim().is_empty() {
        None
    } else {
        Some(locality_line)
    };
    let region = string_field(address, "addressRegion");
    let mut lines: Vec<String> = Vec::new();
    for candidate in [street, locality_line, region].into_iter().flatten() {
        let candidate_lower = candidate.to_lowercase();
        let subsumed = lines
            .iter()
            .any(|existing| existing.to_lowercase().contains(&candidate_lower));
        if !subsumed {
            lines.push(candidate);
        }
    }
    lines
}

fn string_field(value: &serde_json::Value, key: &str) -> Option<String> {
    value
        .get(key)
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
}

/// The blue header block: kind label, main summary, and a short date
/// line.
fn render_hero(
    out: &mut String,
    segment: Option<&Segment>,
    extras: &ReservationExtras,
    today: NaiveDate,
) {
    let Some(seg) = segment else {
        // Reservation is on disk but not on any current trip - could
        // be unfiled, or the trip was regrouped since we last saw it.
        out.push_str("<h1>Reservation</h1><p class=subtitle>Not on any trip.</p>");
        let _ = extras;
        return;
    };
    let kind_label = seg.kind.label();
    let title = seg.summary();
    let date_line = hero_date_line(seg, today);
    let _ = write!(
        out,
        "<div class=\"hero {kind}\"><span class=kind-label>{kind_label}</span>\
         <h1>{title}</h1><p class=hero-date>{date}</p></div>",
        kind = seg.kind.as_str(),
        title = esc(&title),
        date = date_line,
    );
}

/// Already-escaped hero date line: date range plus optional countdown,
/// joined by a mid-dot.
fn hero_date_line(seg: &Segment, today: NaiveDate) -> String {
    let start = seg.start.date();
    let end = seg.end.map(|t| t.date()).unwrap_or(start);
    let mut parts: Vec<String> = vec![esc(&date_range_long(start, end))];
    if let Some(countdown) = countdown_label(seg, today) {
        parts.push(esc(&countdown));
    }
    parts.join(" &middot; ")
}

/// `Sunday 9 - Friday 14 August 2026`, spelling weekdays out so the
/// date reads naturally when a hero doesn't have room for the icon
/// row's compact form.
fn date_range_long(start: NaiveDate, end: NaiveDate) -> String {
    if start == end {
        return start.format("%A %-d %B %Y").to_string();
    }
    if start.year() == end.year() && start.month() == end.month() {
        return format!(
            "{} - {}",
            start.format("%A %-d"),
            end.format("%A %-d %B %Y")
        );
    }
    if start.year() == end.year() {
        return format!(
            "{} - {}",
            start.format("%A %-d %B"),
            end.format("%A %-d %B %Y")
        );
    }
    format!(
        "{} - {}",
        start.format("%A %-d %B %Y"),
        end.format("%A %-d %B %Y")
    )
}

fn countdown_label(seg: &Segment, today: NaiveDate) -> Option<String> {
    let start = seg.start.date();
    let end = seg.end.map(|t| t.date()).unwrap_or(start);
    if end < today {
        return None;
    }
    let days = (start - today).num_days();
    match days {
        d if d < 0 => Some("in progress".to_string()),
        0 => Some("today".to_string()),
        1 => Some("tomorrow".to_string()),
        d => Some(format!("in {d} days")),
    }
}

fn render_when_fact(out: &mut String, segment: Option<&Segment>, _today: NaiveDate) {
    let Some(seg) = segment else {
        return;
    };
    let mut lines: Vec<String> = Vec::new();

    let start_date = seg.start.date();
    let end_date = seg.end.map(|t| t.date()).unwrap_or(start_date);
    let start_time = seg.start.naive().format("%H:%M").to_string();
    let (start_label, end_label) = match seg.kind {
        // For a stay the two endpoints are events with distinct
        // vocabulary (arrive/leave); framing the checkout as "Arrives"
        // reads as a second inbound flight.
        SegmentKind::Lodging => ("Check-in", "Check-out"),
        _ => ("Departs", "Arrives"),
    };
    match (seg.start.is_date_only(), seg.end) {
        (true, _) => lines.push(date_range_long(start_date, end_date)),
        (false, None) => lines.push(format!(
            "{} at {}",
            start_date.format("%A %-d %B %Y"),
            start_time,
        )),
        (false, Some(end)) if end.date() == start_date => lines.push(format!(
            "{} · {} - {}",
            start_date.format("%A %-d %B %Y"),
            start_time,
            end.naive().format("%H:%M"),
        )),
        (false, Some(end)) => {
            lines.push(format!(
                "{start_label} {} at {}",
                start_date.format("%A %-d %B %Y"),
                start_time,
            ));
            let end_time = end.naive().format("%H:%M").to_string();
            lines.push(format!(
                "{end_label} {} at {}",
                end.date().format("%A %-d %B %Y"),
                end_time,
            ));
        }
    }

    if let Some(dur) = duration_label(seg) {
        lines.push(dur);
    }

    render_fact(out, "When", &lines);
}

fn duration_label(seg: &Segment) -> Option<String> {
    let end = seg.end?;
    // Lodging is always counted in nights: the check-in and check-out
    // times are hotel-side (three in the afternoon, eleven the next
    // morning) and reading them as raw hours undersells the stay.
    if seg.kind == SegmentKind::Lodging {
        let nights = (end.date() - seg.start.date()).num_days();
        return match nights {
            n if n > 0 => Some(format!("{n} night{}", if n == 1 { "" } else { "s" })),
            _ => None,
        };
    }
    if seg.start.is_date_only() || end.is_date_only() {
        return None;
    }
    let minutes = (end.instant() - seg.start.instant()).num_minutes();
    if minutes <= 0 {
        return None;
    }
    let hours = minutes / 60;
    let mins = minutes % 60;
    match (hours, mins) {
        (0, m) => Some(format!("{m}m")),
        (h, 0) => Some(format!("{h}h")),
        (h, m) => Some(format!("{h}h {m}m")),
    }
}

fn render_where_fact(out: &mut String, segment: Option<&Segment>, extras: &ReservationExtras) {
    let Some(seg) = segment else {
        return;
    };
    let mut lines: Vec<String> = Vec::new();
    if seg.kind.is_travel() {
        let from = seg
            .origin
            .as_ref()
            .map(crate::model::Place::label)
            .unwrap_or("?");
        let to = seg
            .destination
            .as_ref()
            .map(crate::model::Place::label)
            .unwrap_or("?");
        lines.push(format!("{} &rarr; {}", esc(from), esc(to)));
        if let Some(origin) = seg.origin.as_ref()
            && let Some(code) = &origin.code
        {
            lines.push(format!("Departs from {}", esc(code)));
        }
    } else if let Some(place) = seg.origin.as_ref()
        && let Some(name) = &place.name
    {
        lines.push(esc(name));
    }
    // For an event the line above is the event's own name, so name
    // the venue too - "Soen" alone doesn't say where to turn up.
    if let Some(venue) = &extras.venue
        && !lines.iter().any(|l| l == &esc(venue))
    {
        lines.push(esc(venue));
    }
    // Extras carry the postal address the Place model doesn't; the
    // locality inside them subsumes place.locality, which is why the
    // stationary branch above doesn't push it.
    for line in &extras.address_lines {
        lines.push(esc(line));
    }
    if let Some(iso) = &extras.country {
        let country_display = crate::country::Country::from_alpha2(iso)
            .map(|c| c.display.to_string())
            .unwrap_or_else(|| iso.clone());
        if !lines
            .iter()
            .any(|l| l.to_lowercase().contains(&country_display.to_lowercase()))
        {
            lines.push(esc(&country_display));
        }
    }
    if let Some(phone) = &extras.phone {
        lines.push(format!(
            "<a href=\"tel:{}\">{}</a>",
            esc(&phone.replace(' ', "")),
            esc(phone),
        ));
    }
    render_fact_raw(out, "Where", &lines);
}

fn render_booking_fact(
    out: &mut String,
    segment: Option<&Segment>,
    extras: &ReservationExtras,
    _value: &serde_json::Value,
) {
    let Some(seg) = segment else {
        return;
    };
    let mut lines: Vec<String> = Vec::new();
    if let Some(number) = &seg.reservation_number {
        lines.push(format!("Reference <code>{}</code>", esc(number)));
    }
    if let Some(provider) = &seg.provider {
        lines.push(esc(provider));
    }
    if let Some(service) = seg.service_code() {
        lines.push(format!("Service {}", esc(&service)));
    }
    if let Some(cabin) = &seg.cabin {
        lines.push(esc(cabin));
    }
    if let Some(seat) = &seg.seat {
        lines.push(esc(&seat_label(seat)));
    }
    if let Some(rooms) = room_label(seg) {
        lines.push(esc(&rooms));
    }
    if let Some(number) = &extras.ticket_number {
        lines.push(format!("Ticket {}", esc(number)));
    }
    render_fact_raw(out, "Booking", &lines);
}

fn render_who_fact(out: &mut String, segment: Option<&Segment>, extras: &ReservationExtras) {
    let Some(seg) = segment else {
        return;
    };
    let mut lines: Vec<String> = Vec::new();
    if !seg.under_name.is_empty() {
        lines.push(esc(&seg.under_name.join(", ")));
    }
    for email in [&extras.email, &extras.passenger_email] {
        if let Some(email) = email
            && !lines.iter().any(|l| l.contains(email.as_str()))
        {
            lines.push(format!(
                "<a href=\"mailto:{}\">{}</a>",
                esc(email),
                esc(email),
            ));
        }
    }
    render_fact_raw(out, "Traveller", &lines);
}

fn render_price_fact(out: &mut String, segment: Option<&Segment>) {
    let Some(seg) = segment else {
        return;
    };
    if let Some(price) = &seg.price {
        render_fact(out, "Price", &[price_label(price)]);
    }
}

fn render_status_fact(out: &mut String, extras: &ReservationExtras) {
    let mut lines: Vec<String> = Vec::new();
    // Only surface a status that says something beyond "yes, this
    // booking exists" - "Confirmed" is the default reading of any
    // reservation on the page.
    if let Some(status) = &extras.status
        && !status.eq_ignore_ascii_case("Confirmed")
    {
        lines.push(esc(status));
    }
    if let Some(booked) = &extras.booking_time {
        lines.push(format!("Booked on {}", esc(booked)));
    }
    render_fact_raw(out, "Status", &lines);
}

/// Render a fact row where lines are already-escaped HTML.
fn render_fact_raw(out: &mut String, label: &str, lines: &[String]) {
    if lines.is_empty() {
        return;
    }
    let _ = write!(
        out,
        "<div><dt>{label}</dt><dd>{}</dd></div>",
        lines.join("<br>"),
    );
}

/// Render a fact row from plain (unescaped) values.
fn render_fact(out: &mut String, label: &str, lines: &[String]) {
    if lines.is_empty() {
        return;
    }
    let escaped: Vec<String> = lines.iter().map(|l| esc(l)).collect();
    render_fact_raw(out, label, &escaped);
}

fn render_action_links(out: &mut String, segment: Option<&Segment>, extras: &ReservationExtras) {
    let mut links: Vec<(String, String)> = Vec::new();
    if let Some(seg) = segment {
        if let Some(url) = &seg.url {
            links.push(("Manage booking".to_string(), url.clone()));
        }
        for action in &seg.actions {
            let label = action.name.clone().unwrap_or_else(|| "Open".to_string());
            links.push((label, action.url.clone()));
        }
    }
    if let Some(url) = &extras.modify_url
        && !links.iter().any(|(_, u)| u == url)
    {
        links.push(("Modify booking".to_string(), url.clone()));
    }
    if let Some(url) = &extras.cancel_url
        && !links.iter().any(|(_, u)| u == url)
    {
        links.push(("Cancel booking".to_string(), url.clone()));
    }
    if let Some(url) = &extras.ticket_token {
        links.push(("Download ticket".to_string(), url.clone()));
    }
    // The hotel's own listing, when the confirmation carried one.
    // Booking.com puts its property page here, which is the more
    // useful destination than anything we could synthesise.
    if let Some(url) = &extras.place_url
        && !links.iter().any(|(_, u)| u == url)
    {
        let label = match url.contains("booking.com") {
            true => "View on Booking.com",
            false => "View property",
        };
        links.push((label.to_string(), url.clone()));
    }

    // Failing that, a Booking.com booking still has a
    // `booking-com-<number>` reference, so point at their lookup form
    // with the confirmation number filled in. It also wants the PIN
    // from the confirmation mail, which the extractor doesn't keep -
    // hence "Find on", not "Manage": it gets you to the form, not
    // past it.
    if let Some(seg) = segment
        && let Some(number) = booking_com_number(seg)
        && !links.iter().any(|(_, u)| u.contains("booking.com"))
    {
        links.push((
            "Find on Booking.com".to_string(),
            format!("https://secure.booking.com/help.html?bn={number}"),
        ));
    }
    if links.is_empty() {
        return;
    }
    out.push_str("<div class=action-links>");
    for (label, url) in links {
        let _ = write!(
            out,
            "<a class=action-link href=\"{}\" rel=noreferrer>{}</a>",
            esc(&url),
            esc(&label),
        );
    }
    out.push_str("</div>");
}

/// The bare confirmation number of a Booking.com reservation.
///
/// mailsift files these as `booking-com-<digits>`; anything else is
/// some other agent's reference and gets no link.
fn booking_com_number(segment: &Segment) -> Option<&str> {
    let number = segment.reservation_number.as_deref()?;
    let rest = number.strip_prefix("booking-com-")?;
    match !rest.is_empty() && rest.chars().all(|c| c.is_ascii_digit()) {
        true => Some(rest),
        false => None,
    }
}

/// True when `segment` shares its booking reference with the
/// reservation at hand. Used to surface the other legs of a return or
/// multi-passenger booking on the detail page.
fn matches_reservation_number(segment: &Segment, value: &serde_json::Value) -> bool {
    let Some(seg_ref) = &segment.reservation_number else {
        return false;
    };
    let Some(here) = value.get("reservationNumber").and_then(|v| v.as_str()) else {
        return false;
    };
    seg_ref == here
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
         <body><main>{body}</main><script>{SCRIPT}</script></body></html>",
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
.trips .when{color:var(--dim);font-size:.9rem;display:flex;flex-direction:column;gap:.1rem}\
.eta{color:var(--accent);font-size:.85rem}\
.trips .eta{font-size:.8rem}\
.trips .title{font-weight:600}\
.trips .meta{color:var(--dim);font-size:.85rem;display:flex;flex-direction:column;gap:.1rem}\
.trips .others{font-size:.8rem}\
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
.status{display:inline-block;margin-left:.5rem;padding:.05rem .45rem;border-radius:99px;\
font-size:.7rem;font-weight:500;letter-spacing:.02em;vertical-align:.1rem;background:var(--line);color:var(--dim)}\
.status-on-time,.status-boarding,.status-departed,.status-en-route,.status-landed{background:#204b30;color:#a7dcb2}\
.status-delayed{background:#5a3b18;color:#f0c98a}\
.status-cancelled,.status-diverted{background:#5a2222;color:#f3a8a8}\
.layover{display:grid;grid-template-columns:8rem 1fr;gap:1rem;padding:.15rem 1rem .15rem 1rem;color:var(--dim);font-size:.85rem;font-style:italic;margin:.1rem 0}\
.layover .summary{font-weight:normal}\
.tickets{margin-top:.35rem;font-size:.85rem}\
.tickets li{margin-top:.15rem}\
.subtitle .party{color:var(--dim)}\
.subtitle .you{color:var(--dim)}\
.subtitle .others{color:var(--dim)}\
.segment.for-others{opacity:.7;border-left-style:dashed}\
.others-toggle{margin:1rem 0;font-size:.9rem}\
.tickets .for-others .for{color:var(--dim);font-style:italic}\
.bookings{display:flex;flex-direction:column;gap:.5rem}\
.bookings>li{background:var(--card);border:1px solid var(--line);border-radius:6px;padding:.6rem .85rem}\
.bookings .ref{font-size:.85rem;color:var(--dim)}\
.bookings .party{font-size:.85rem;color:var(--dim);margin-top:.1rem}\
.bookings .legs{margin-top:.3rem;font-size:.85rem}\
.bookings .legs li{display:flex;gap:.6rem;padding:.05rem 0}\
.bookings .legs .when{color:var(--dim);min-width:4rem}\
.totals{display:grid;grid-template-columns:repeat(auto-fit,minmax(9rem,1fr));gap:.5rem;\
padding:.85rem 1rem;background:var(--card);border:1px solid var(--line);border-radius:8px;margin:0}\
.totals dt{color:var(--dim);font-size:.75rem;text-transform:uppercase;letter-spacing:.06em}\
.totals dd{margin:.1rem 0 0;font-weight:600;font-variant-numeric:tabular-nums}\
.edit{display:flex;flex-direction:column;gap:.75rem}\
.edit form{background:var(--card);border:1px solid var(--line);border-radius:6px;padding:.85rem 1rem}\
.edit .fields{display:flex;flex-wrap:wrap;gap:.6rem;align-items:flex-end}\
.edit label{display:flex;flex-direction:column;gap:.2rem;font-size:.8rem;color:var(--dim)}\
.edit .note{margin:0 0 .6rem;color:var(--dim);font-size:.85rem}\
.edit .danger{border-color:#a5544a}\
input,select{font:inherit;padding:.3rem .4rem;border:1px solid var(--line);border-radius:4px;\
background:var(--bg);color:var(--fg)}\
button{font:inherit;padding:.35rem .8rem;border:1px solid var(--line);border-radius:4px;\
background:var(--bg);color:var(--fg);cursor:pointer}\
button:hover{border-color:var(--accent)}\
.danger button{border-color:#a5544a;color:#c06a5e}\
.actions{display:flex;gap:.25rem;margin-top:.4rem}\
.actions a.iconbtn{text-decoration:none}\
.actions form.inline{display:contents}\
.hero{background:var(--card);border:1px solid var(--line);border-left:4px solid var(--accent);border-radius:6px;padding:1rem 1.15rem;margin:0 0 1.5rem}\
.hero h1{margin:.1rem 0 .35rem}\
.hero .kind-label{display:inline-block;font-size:.75rem;text-transform:uppercase;letter-spacing:.08em;color:var(--dim);font-weight:600}\
.hero .hero-date{margin:0;color:var(--dim)}\
.hero.flight{border-left-color:#2f6fb2}\
.hero.train{border-left-color:#4f9a5e}\
.hero.bus{border-left-color:#b08a3a}\
.hero.boat{border-left-color:#3f9aa8}\
.hero.lodging{border-left-color:#9a6bb5}\
.hero.event{border-left-color:#c2643f}\
.hero.food{border-left-color:#bf5d76}\
.facts{display:grid;grid-template-columns:7rem 1fr;gap:.35rem 1rem;margin:0 0 1.5rem}\
.facts dt{color:var(--dim);font-size:.85rem;text-transform:uppercase;letter-spacing:.05em;font-weight:600}\
.facts dd{margin:0;overflow-wrap:anywhere}\
.facts div{display:contents}\
.action-links{display:flex;flex-wrap:wrap;gap:.5rem;margin:0 0 1.5rem}\
.action-link{display:inline-block;padding:.4rem .8rem;border:1px solid var(--line);border-radius:6px;background:var(--card);color:var(--accent);text-decoration:none;font-size:.9rem}\
.action-link:hover{border-color:var(--accent)}\
.related{margin:0;font-size:.9rem}\
.related li{margin:.15rem 0}\
.raw-link{margin-top:2rem;color:var(--dim);font-size:.85rem}\
.raw-link a{color:var(--dim)}\
.popover{position:relative}\
.iconbtn{display:inline-block;padding:.1rem .45rem;font-size:.9rem;line-height:1.2;color:var(--dim);background:none;border:1px solid transparent;border-radius:4px;cursor:pointer;user-select:none;list-style:none}\
.iconbtn::-webkit-details-marker{display:none}\
.iconbtn::marker{content:''}\
.iconbtn:hover{color:var(--fg);border-color:var(--line);background:var(--card)}\
.iconbtn.danger:hover{color:#c06a5e;border-color:#a5544a}\
.popover[open]>.iconbtn{color:var(--fg);border-color:var(--line);background:var(--card)}\
.popup{margin-top:.35rem;padding:.75rem .9rem;border:1px solid var(--line);border-radius:6px;background:var(--card)}\
.popover.floating>.popup{position:absolute;top:100%;left:0;z-index:20;min-width:16rem;max-width:24rem;box-shadow:0 4px 14px rgba(0,0,0,.15)}\
.header-actions{display:inline-flex;gap:.2rem;vertical-align:middle}\
.header-popover{display:inline-block;vertical-align:middle}\
.header-popover.floating>.popup{left:auto;right:0;max-width:30rem}\
.header-popover.anchor-left.floating>.popup{left:0;right:auto}\
.popup form.fields{display:flex;flex-wrap:wrap;gap:.5rem;align-items:flex-end;margin:0}\
.popup form.fields+form.fields{margin-top:.55rem;padding-top:.55rem;border-top:1px solid var(--line)}\
.popup .note{margin:0 0 .55rem;color:var(--dim);font-size:.85rem}\
.popup label{display:flex;flex-direction:column;gap:.2rem;font-size:.8rem;color:var(--dim)}\
.search{display:flex;gap:.4rem;margin:0 0 1rem}\
.search label{flex:1;display:flex}\
.search input{flex:1;width:100%;padding:.4rem .6rem}\
.visually-hidden{position:absolute;width:1px;height:1px;padding:0;margin:-1px;overflow:hidden;clip:rect(0 0 0 0);white-space:nowrap;border:0}\
.trip-map{height:20rem;margin:0 0 1.25rem;border:1px solid var(--line);border-radius:8px;background:var(--card);overflow:hidden}\
.trip-map .leaflet-container{background:var(--card);height:100%;width:100%;font:inherit}\
.trip-map .trip-map-dot{width:.7rem;height:.7rem;background:var(--accent);border:2px solid var(--card);border-radius:99px;box-shadow:0 0 0 1px var(--accent)}\
.trip-map .trip-map-label{font:600 .75rem/1.1 system-ui,-apple-system,Segoe UI,sans-serif;color:var(--fg);padding:.15rem .4rem;background:var(--card);border:1px solid var(--line);border-radius:4px;white-space:nowrap}\
.world-map{height:24rem}\
.world-map .world-map-dot{background:var(--accent);border:2px solid var(--card);border-radius:99px;opacity:.85;transform:translate(-50%,-50%)}\
.unfiled-note{margin:0 0 1rem;font-size:.9rem;color:var(--dim)}\
.unfiled{display:flex;flex-direction:column;gap:.6rem}\
.unfiled-item{background:var(--card);border:1px solid var(--line);border-radius:6px;padding:.7rem 1rem}\
.unfiled-item .meta{display:flex;justify-content:space-between;gap:1rem;font-size:.85rem;color:var(--dim);margin-bottom:.35rem}\
.unfiled-item .source{font-family:ui-monospace,SFMono-Regular,Menlo,monospace;font-size:.8rem;overflow:hidden;text-overflow:ellipsis;white-space:nowrap}\
.segments-plain{font-size:.9rem}\
.segments-plain li{padding:.05rem 0}\
.segments-plain .summary{font-weight:600}\
.segments-plain a.summary{color:inherit;text-decoration:none}\
.segments-plain a.summary:hover{color:var(--accent);text-decoration:underline}\
.dismissed-list{margin-top:1.5rem;border-top:1px solid var(--line);padding-top:1rem}\
.dismissed-list>summary{cursor:pointer;font-size:.9rem;color:var(--dim)}\
.dismissed-list>summary:hover{color:var(--fg)}\
.dismissed-list .subtitle{margin:.4rem 0 .8rem}\
.dismissed-list .unfiled-item{opacity:.75}\
.dismissed-list .unfiled-item:hover{opacity:1}\
";

/// Turns the per-segment `<details>` popovers into floating popups:
/// only one is open at a time, and a click or Escape outside closes
/// them. Without this the popovers still work; they just expand
/// inline and don't auto-close.
const SCRIPT: &str = "\
for(let p of document.querySelectorAll('details.popover'))p.classList.add('floating');\
document.addEventListener('click',e=>{\
for(let p of document.querySelectorAll('details.popover[open]'))\
if(!p.contains(e.target))p.open=false;\
});\
document.addEventListener('toggle',e=>{\
if(!e.target.matches('details.popover')||!e.target.open)return;\
for(let p of document.querySelectorAll('details.popover[open]'))\
if(p!==e.target)p.open=false;\
},true);\
document.addEventListener('keydown',e=>{\
if(e.key!=='Escape')return;\
for(let p of document.querySelectorAll('details.popover[open]'))p.open=false;\
});\
window.addEventListener('load',()=>{\
let el=document.getElementById('trip-map')||document.getElementById('world-map');\
if(!el||typeof L==='undefined')return;\
let stops;try{stops=JSON.parse(el.dataset.stops||'[]')}catch(e){return}\
let world=el.id==='world-map';\
if(stops.length<(world?1:2))return;\
let map=L.map(el,{scrollWheelZoom:false,attributionControl:true});\
L.tileLayer('https://tile.openstreetmap.org/{z}/{x}/{y}.png',\
{maxZoom:19,attribution:'&copy; <a href=\"https://www.openstreetmap.org/copyright\">OpenStreetMap</a>'}).addTo(map);\
let latlngs=stops.map(s=>[s.lat,s.lon]);\
let esc=t=>String(t).replace(/[&<>]/g,c=>({'&':'&amp;','<':'&lt;','>':'&gt;'}[c]));\
/* The world map is a scatter of unrelated places; joining them in\
   trip order would draw a journey that never happened. */\
if(!world)L.polyline(latlngs,{color:'#3d7ebd',weight:3,opacity:.8}).addTo(map);\
for(let s of stops){\
let icon;\
if(world){\
/* Area grows with visits, capped so one much-repeated city stays\
   a dot rather than a blob covering its neighbours. */\
let d=Math.min(.55+Math.sqrt(s.trips||1)*.25,1.5);\
icon=L.divIcon({className:'',iconSize:null,\
html:'<div class=world-map-dot style=\"width:'+d+'rem;height:'+d+'rem\"></div>'});\
}else{\
icon=L.divIcon({className:'',iconSize:null,\
html:'<div class=trip-map-dot></div><div class=trip-map-label>'+esc(s.label)+'</div>'});\
}\
let m=L.marker([s.lat,s.lon],{icon}).addTo(map);\
if(world)m.bindTooltip(esc(s.label)+(s.trips>1?' ('+s.trips+' trips)':''));\
}\
map.fitBounds(L.latLngBounds(latlngs),{padding:[24,24]});\
/* A single place would otherwise fill the frame at street level. */\
if(world&&map.getZoom()>6)map.setZoom(6);\
});\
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
    fn address_lines_dedupe_and_order() {
        // A short street address plus a distinct locality and region
        // produces three separate lines.
        let value: serde_json::Value = serde_json::from_str(
            r#"{
                "streetAddress": "R. Do Lago 40 568",
                "postalCode": "4890",
                "addressLocality": "Veade",
                "addressRegion": "Braga"
            }"#,
        )
        .unwrap();
        assert_eq!(
            address_lines(&value),
            vec![
                "R. Do Lago 40 568".to_string(),
                "4890 Veade".to_string(),
                "Braga".to_string(),
            ]
        );
    }

    #[test]
    fn address_lines_skip_lines_already_in_street() {
        // Booking.com sometimes packs the whole address into
        // streetAddress; the locality below is already spelled out,
        // so it doesn't earn its own line.
        let value: serde_json::Value = serde_json::from_str(
            r#"{
                "streetAddress": "R. Do Lago 40 568, 4890 Veade, Portugal",
                "postalCode": "4890",
                "addressLocality": "Veade",
                "addressRegion": "Braga"
            }"#,
        )
        .unwrap();
        assert_eq!(
            address_lines(&value),
            vec![
                "R. Do Lago 40 568, 4890 Veade, Portugal".to_string(),
                "Braga".to_string(),
            ]
        );
    }

    #[test]
    fn extras_pulls_bus_stop_address_when_top_level_empty() {
        let value: serde_json::Value = serde_json::from_str(
            r#"{
                "@type": "BusReservation",
                "reservationFor": {
                    "departureBusStop": {
                        "address": {
                            "addressCountry": "ES",
                            "addressLocality": "Donostia",
                            "streetAddress": "Paseo 1"
                        }
                    }
                }
            }"#,
        )
        .unwrap();
        let extras = ReservationExtras::from_json(&value);
        assert_eq!(
            extras.address_lines,
            vec!["Paseo 1".to_string(), "Donostia".to_string()]
        );
        assert_eq!(extras.country.as_deref(), Some("ES"));
    }

    #[test]
    fn reservation_status_label_trims_url_and_prefix() {
        assert_eq!(
            reservation_status_label("http://schema.org/ReservationConfirmed"),
            "Confirmed"
        );
        assert_eq!(
            reservation_status_label("https://schema.org/ReservationCancelled"),
            "Cancelled"
        );
        // Non-URL passes through unchanged: some extractors emit the
        // bare word already.
        assert_eq!(reservation_status_label("Confirmed"), "Confirmed");
    }

    #[test]
    fn duration_label_formats_hours_and_minutes() {
        let mut seg = Segment {
            source: String::new(),
            kind: SegmentKind::Train,
            reservation_number: None,
            provider: None,
            under_name: Vec::new(),
            code: None,
            provider_code: None,
            start: crate::model::parse_timestamp("2026-09-07T18:04:00").unwrap(),
            end: Some(crate::model::parse_timestamp("2026-09-07T22:32:00").unwrap()),
            origin: None,
            destination: None,
            detail: None,
            url: None,
            seat: None,
            cabin: None,
            price: None,
            num_adults: None,
            num_rooms: None,
            actions: Vec::new(),
        };
        assert_eq!(duration_label(&seg).as_deref(), Some("4h 28m"));
        seg.kind = SegmentKind::Lodging;
        seg.start = crate::model::parse_timestamp("2026-08-09").unwrap();
        seg.end = Some(crate::model::parse_timestamp("2026-08-14").unwrap());
        assert_eq!(duration_label(&seg).as_deref(), Some("5 nights"));
    }

    #[test]
    fn listen_spec_picks_transport() {
        assert_eq!(
            Listen::parse("unix:/run/tripmate.sock").unwrap(),
            Listen::Unix(PathBuf::from("/run/tripmate.sock"))
        );
        assert_eq!(
            Listen::parse("127.0.0.1:3000").unwrap(),
            Listen::Tcp("127.0.0.1:3000".parse().unwrap())
        );
        assert_eq!(
            Listen::parse("not-an-address").unwrap_err().to_string(),
            "parsing listen spec \"not-an-address\""
        );
        assert_eq!(
            Listen::parse("unix:").unwrap_err().to_string(),
            "listen spec \"unix:\" has an empty socket path"
        );
    }

    #[test]
    fn listen_spec_round_trips_through_display() {
        for spec in ["127.0.0.1:3000", "unix:/run/tripmate.sock"] {
            assert_eq!(Listen::parse(spec).unwrap().to_string(), spec);
        }
    }
}

/// Where to send the browser after an edit.
///
/// POST-then-redirect, so a reload doesn't repeat the operation and
/// the back button behaves.
fn redirect(state: &AppState, to: &str) -> Response {
    (
        StatusCode::SEE_OTHER,
        [(header::LOCATION, state.url(to))],
        (),
    )
        .into_response()
}

/// Refuse an edit when there is nowhere to store it.
fn require_store(state: &AppState) -> Result<(), Error> {
    match state.editable() {
        true => Ok(()),
        false => Err(Error(
            StatusCode::FORBIDDEN,
            "nowhere to store trips: neither XDG_DATA_HOME nor HOME is set".to_string(),
        )),
    }
}

/// Run an edit against a freshly built view and write it through.
async fn with_store<F>(state: &AppState, f: F) -> Result<(), Error>
where
    F: FnOnce(&mut Store, &[Trip]) -> Result<()>,
{
    require_store(state)?;
    let (mut store, trips) = state.view().await?;
    f(&mut store, &trips)?;
    Ok(())
}

/// The CSRF token every edit form carries. Flattened into each form
/// struct so no handler can forget to accept it.
#[derive(Deserialize)]
struct Csrf {
    #[serde(default)]
    csrf: String,
}

/// Reject a request whose token or origin doesn't check out.
///
/// Called at the top of every handler that writes. The origin check
/// runs first because it is the cheaper of the two and catches the
/// ordinary cross-site form post outright.
fn check_csrf(state: &AppState, headers: &HeaderMap, token: &str) -> Result<(), Error> {
    let header = |name: &str| headers.get(name).and_then(|v| v.to_str().ok());
    // Behind a TLS-terminating proxy the connection here is plain
    // HTTP, so the scheme the browser used comes from the proxy.
    let scheme = header("x-forwarded-proto").unwrap_or("http");
    if !csrf::origin_allowed(header("origin"), header("host"), scheme) {
        return Err(Error(
            StatusCode::FORBIDDEN,
            "request came from another site".to_string(),
        ));
    }
    if !state.csrf.verify(token) {
        return Err(Error(
            StatusCode::FORBIDDEN,
            "this form has expired; reload the page and try again".to_string(),
        ));
    }
    Ok(())
}

#[derive(Deserialize)]
struct TripForm {
    #[serde(flatten)]
    csrf: Csrf,
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    destinations: Option<String>,
    #[serde(default)]
    start: Option<String>,
    #[serde(default)]
    end: Option<String>,
}

/// Split a comma-separated destinations field into entries.
fn destinations_of(raw: Option<&str>) -> Vec<String> {
    raw.map(|d| {
        d.split(',')
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .collect()
    })
    .unwrap_or_default()
}

/// Parse an optional `YYYY-MM-DD` form field.
fn date_of(raw: Option<&str>) -> Result<Option<NaiveDate>, Error> {
    let Some(raw) = raw.map(str::trim).filter(|s| !s.is_empty()) else {
        return Ok(None);
    };
    NaiveDate::parse_from_str(raw, "%Y-%m-%d")
        .map(Some)
        .map_err(|e| Error(StatusCode::BAD_REQUEST, format!("bad date {raw:?}: {e}")))
}

async fn update_trip(
    State(state): State<Arc<AppState>>,
    AxumPath(id): AxumPath<String>,
    headers: HeaderMap,
    Form(form): Form<TripForm>,
) -> Result<Response, Error> {
    check_csrf(&state, &headers, &form.csrf.csrf)?;
    let destinations = destinations_of(form.destinations.as_deref());
    let start = date_of(form.start.as_deref())?;
    let end = date_of(form.end.as_deref())?;
    with_store(&state, |store, trips| {
        edit::update(
            store,
            trips,
            &id,
            &Fields {
                id: None,
                name: form.name.as_deref(),
                destinations: &destinations,
                start,
                end,
            },
        )
    })
    .await?;
    Ok(redirect(&state, &format!("/trip/{id}")))
}

async fn delete_trip(
    State(state): State<Arc<AppState>>,
    AxumPath(id): AxumPath<String>,
    headers: HeaderMap,
    Form(form): Form<Csrf>,
) -> Result<Response, Error> {
    check_csrf(&state, &headers, &form.csrf)?;
    with_store(&state, |store, _| edit::delete(store, &id)).await?;
    Ok(redirect(&state, "/"))
}

#[derive(Deserialize)]
struct RemoveForm {
    #[serde(flatten)]
    csrf: Csrf,
    reservation: String,
}

async fn remove_reservation(
    State(state): State<Arc<AppState>>,
    AxumPath(id): AxumPath<String>,
    headers: HeaderMap,
    Form(form): Form<RemoveForm>,
) -> Result<Response, Error> {
    check_csrf(&state, &headers, &form.csrf.csrf)?;
    with_store(&state, |store, _| {
        edit::remove_reservation(store, &id, &form.reservation)
    })
    .await?;
    // If the removal emptied the trip, the record is gone; the show
    // handler will either redirect back to an inferred version or
    // 404. Sending the browser back to the trip is the right thing
    // either way - a 404 is honest, and an inferred trip is what the
    // user expects to see after nudging one booking out.
    let target = match state.trips().await?.iter().any(|t| t.id == id) {
        true => format!("/trip/{id}"),
        false => "/".to_string(),
    };
    Ok(redirect(&state, &target))
}

#[derive(Deserialize)]
struct MoveForm {
    #[serde(flatten)]
    csrf: Csrf,
    reservation: String,
    to: String,
}

/// Sentinel `to` value that asks the /move handler to split the
/// reservation into a fresh trip rather than file it into an
/// existing one. A leading `:` keeps it out of the valid trip id
/// space (ids are ASCII alphanumeric plus `-` and `_`).
const MOVE_TO_NEW_TRIP: &str = ":new";

async fn move_reservation(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Form(form): Form<MoveForm>,
) -> Result<Response, Error> {
    check_csrf(&state, &headers, &form.csrf.csrf)?;
    let to = form.to.trim();
    // The select carries a blank placeholder option; submitting it
    // means no trip was chosen.
    if to.is_empty() {
        return Err(Error(
            StatusCode::BAD_REQUEST,
            "pick a trip to move the booking to".to_string(),
        ));
    }
    require_store(&state)?;
    let (mut store, trips) = state.view().await?;
    let target = match to {
        MOVE_TO_NEW_TRIP => {
            let from = store
                .trip_for(&form.reservation)
                .map(|t| t.id.clone())
                .or_else(|| {
                    trips
                        .iter()
                        .find(|t| t.segments.iter().any(|s| s.source == form.reservation))
                        .map(|t| t.id.clone())
                })
                .ok_or_else(|| {
                    Error(
                        StatusCode::BAD_REQUEST,
                        format!("no trip holds {}", form.reservation),
                    )
                })?;
            edit::split(
                &mut store,
                &trips,
                &from,
                std::slice::from_ref(&form.reservation),
                None,
                None,
            )?
        }
        id => {
            edit::move_reservations(
                &mut store,
                &trips,
                std::slice::from_ref(&form.reservation),
                id,
            )?;
            id.to_string()
        }
    };
    Ok(redirect(&state, &format!("/trip/{target}")))
}

#[derive(Deserialize)]
struct MergeForm {
    #[serde(flatten)]
    csrf: Csrf,
    into: String,
    from: String,
    #[serde(default)]
    name: Option<String>,
}

async fn merge_trips(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Form(form): Form<MergeForm>,
) -> Result<Response, Error> {
    check_csrf(&state, &headers, &form.csrf.csrf)?;
    let into = form.into.clone();
    with_store(&state, |store, trips| {
        edit::merge(
            store,
            trips,
            &[form.into.clone(), form.from.clone()],
            form.name.as_deref(),
        )
        .map(|_| ())
    })
    .await?;
    Ok(redirect(&state, &format!("/trip/{into}")))
}

#[derive(Deserialize)]
struct CreateForm {
    #[serde(flatten)]
    csrf: Csrf,
    /// Optional. Required for the empty-trip form on the index; the
    /// unfiled create-from-reservation form leaves it blank and lets
    /// the server derive an id from the reservation's segments.
    #[serde(default)]
    id: Option<String>,
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    destinations: Option<String>,
    start: String,
    end: String,
    /// Optional: an unfiled reservation to move into the new trip in
    /// the same step. Comes from the "Start a new trip from this"
    /// popover on the unfiled page.
    #[serde(default)]
    reservation: Option<String>,
}

async fn create_trip(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Form(form): Form<CreateForm>,
) -> Result<Response, Error> {
    check_csrf(&state, &headers, &form.csrf.csrf)?;
    let destinations = destinations_of(form.destinations.as_deref());
    let start = date_of(Some(&form.start))?;
    let end = date_of(Some(&form.end))?;
    let reservation = form
        .reservation
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    let explicit_id = form
        .id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);

    // Derive an id from the seeding reservation when none was given.
    // Only the unfiled "Start a new trip from this" form takes that
    // path; the empty-trip form on the index still requires an id.
    let id = match (explicit_id, reservation.as_deref()) {
        (Some(id), _) => id,
        (None, Some(source)) => {
            let (store, scan, trips) = state.view_full().await?;
            let item = trip::unfiled(&scan, &trips, &store)
                .into_iter()
                .find(|u| u.source == source)
                .ok_or_else(|| {
                    Error(
                        StatusCode::BAD_REQUEST,
                        format!("no unfiled reservation {source}"),
                    )
                })?;
            trip::suggested_for(&item, &state.grouping.home, &trips).id
        }
        (None, None) => {
            return Err(Error(
                StatusCode::BAD_REQUEST,
                "a trip needs an id".to_string(),
            ));
        }
    };

    with_store(&state, |store, trips| {
        edit::create(
            store,
            trips,
            None,
            &Fields {
                id: Some(&id),
                name: form.name.as_deref(),
                destinations: &destinations,
                start,
                end,
            },
        )?;
        // Attach the seeding reservation after the trip exists so the
        // grouper has somewhere to move it to. `move_reservations`
        // needs the up-to-date view, so rebuild before calling it.
        if let Some(reservation) = reservation.as_deref() {
            let refreshed = crate::trip::group_with(
                &crate::store::scan(
                    state.reservations_dir.as_deref(),
                    state.tickets_dir.as_deref(),
                )?,
                &state.grouping,
                store,
            );
            edit::move_reservations(
                store,
                &refreshed,
                std::slice::from_ref(&reservation.to_string()),
                &id,
            )?;
        }
        Ok(())
    })
    .await?;
    Ok(redirect(&state, &format!("/trip/{id}")))
}

#[derive(Deserialize)]
struct AttachForm {
    #[serde(flatten)]
    csrf: Csrf,
    reservation: String,
    to: String,
}

/// Move an unfiled reservation onto an existing trip.
///
/// Thin wrapper over [`edit::move_reservations`]: the source trip is
/// worked out by the store itself, which knows whether the
/// reservation is currently orphaned or on another (inferred) trip.
async fn attach_unfiled(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Form(form): Form<AttachForm>,
) -> Result<Response, Error> {
    check_csrf(&state, &headers, &form.csrf.csrf)?;
    let to = form.to.trim();
    if to.is_empty() {
        return Err(Error(
            StatusCode::BAD_REQUEST,
            "pick a trip to attach the booking to".to_string(),
        ));
    }
    let to_owned = to.to_string();
    with_store(&state, |store, trips| {
        edit::move_reservations(
            store,
            trips,
            std::slice::from_ref(&form.reservation),
            &to_owned,
        )
    })
    .await?;
    Ok(redirect(&state, &format!("/trip/{to}")))
}

#[derive(Deserialize)]
struct DismissForm {
    #[serde(flatten)]
    csrf: Csrf,
    reservation: String,
}

/// Take a reservation off the unfiled page for good.
///
/// Nothing is deleted: the reservation stays in the archive and the
/// dismissal is a note in the trips directory, undone by
/// [`restore_dismissed`]. A dismissed reservation is also orphaned,
/// or the grouper would be free to pull it onto an inferred trip
/// later and it would reappear as something the user never filed.
async fn dismiss_unfiled(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Form(form): Form<DismissForm>,
) -> Result<Response, Error> {
    check_csrf(&state, &headers, &form.csrf.csrf)?;
    let reservation = form.reservation.clone();
    with_store(&state, move |store, _| {
        store.orphan(&reservation)?;
        store.dismiss(&reservation)
    })
    .await?;
    Ok(redirect(&state, "/unfiled"))
}

/// Put a dismissed reservation back on the unfiled page.
///
/// The matching un-orphan lets the grouper consider it again, so a
/// restored booking can land on a trip by itself rather than waiting
/// to be filed by hand.
async fn restore_dismissed(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Form(form): Form<DismissForm>,
) -> Result<Response, Error> {
    check_csrf(&state, &headers, &form.csrf.csrf)?;
    let reservation = form.reservation.clone();
    with_store(&state, move |store, _| {
        store.undismiss(&reservation)?;
        store.unorphan(&reservation)
    })
    .await?;
    Ok(redirect(&state, "/unfiled"))
}
