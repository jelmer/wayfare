//! JSON REST API over the same edits the web forms drive.
//!
//! The HTML pages under [`crate::web`] are what a person uses; this
//! module is what a script uses. The two mount into the same
//! [`crate::web::AppState`] and touch the same files, so an edit made
//! through either shows up in the other on the next render.
//!
//! CSRF isn't applied here. The tokens on the forms exist because a
//! browser will attach cookies to any request it is talked into
//! making; the API takes no cookies and no session, so the concern
//! doesn't apply. Access control is the listen socket - a unix socket
//! under $HOME, or a localhost port - the same as it is for the CLI.
//!
//! Handlers stay thin: request parsing, then a single call into
//! [`crate::store::Reservations`], [`crate::trips::Store`] or
//! [`crate::edit`]. The filesystem work lives there, not here.
//!
//! Errors are returned as `{ "error": "..." }` with a matching status.

use std::sync::Arc;

use anyhow::anyhow;
use axum::Json;
use axum::Router;
use axum::extract::{Path as AxumPath, State};
use axum::http::{StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::{delete, get, post};
use chrono::NaiveDate;
use serde::{Deserialize, Serialize};

use crate::edit::{self, Fields};
use crate::stats::Totals;
use crate::store::Reservations;
use crate::trips::{Store, StoredTrip};
use crate::web::AppState;

pub fn routes() -> Router<Arc<AppState>> {
    Router::new()
        .route("/api/v1/reservations", post(upload_reservation))
        .route("/api/v1/reservations/*path", delete(delete_reservation))
        .route("/api/v1/trips", get(list_trips).post(create_trip))
        .route(
            "/api/v1/trips/:id",
            get(get_trip).put(put_trip).delete(delete_trip),
        )
        .route("/api/v1/trips/:id/ical", get(trip_ical))
        .route(
            "/api/v1/trips/:id/reservations",
            post(add_reservation_to_trip),
        )
        .route(
            "/api/v1/trips/:id/reservations/*reservation",
            delete(remove_reservation_from_trip),
        )
        .route("/api/v1/stats", get(stats))
}

/// A request or server failure rendered as JSON.
struct ApiError(StatusCode, String);

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        let body = Json(serde_json::json!({ "error": self.1 }));
        (self.0, body).into_response()
    }
}

/// Map an [`anyhow::Error`] to an HTTP status by looking at its
/// message.
///
/// The store and reservations types both bail with distinctive
/// prefixes exactly so this mapping stays honest: `no such ...` is a
/// stale reference (404), `bad reservation path` and `does not hold`
/// are caller mistakes (400), anything else is the server (500).
impl From<anyhow::Error> for ApiError {
    fn from(e: anyhow::Error) -> Self {
        let message = format!("{e:#}");
        let status = if message.contains("no such trip") || message.contains("no such reservation")
        {
            StatusCode::NOT_FOUND
        } else if message.contains("bad reservation path") || message.contains("does not hold") {
            StatusCode::BAD_REQUEST
        } else {
            StatusCode::INTERNAL_SERVER_ERROR
        };
        ApiError(status, message)
    }
}

fn reservations(state: &AppState) -> Result<Reservations, ApiError> {
    state.reservations().ok_or_else(|| {
        ApiError(
            StatusCode::FORBIDDEN,
            "no reservations directory configured".to_string(),
        )
    })
}

fn require_trips(state: &AppState) -> Result<(), ApiError> {
    match state.trips_dir.is_some() {
        true => Ok(()),
        false => Err(ApiError(
            StatusCode::FORBIDDEN,
            "no trips directory configured".to_string(),
        )),
    }
}

#[derive(Deserialize)]
struct UploadReservation {
    /// Path relative to the reservations directory, e.g.
    /// `2026/klm-xk9p2r-2026-05-14.json`.
    path: String,
    /// The reservation JSON itself.
    content: serde_json::Value,
}

async fn upload_reservation(
    State(state): State<Arc<AppState>>,
    Json(body): Json<UploadReservation>,
) -> Result<Response, ApiError> {
    let rel = reservations(&state)?.save(&body.path, &body.content)?;
    Ok((
        StatusCode::CREATED,
        Json(serde_json::json!({ "path": rel.to_string_lossy() })),
    )
        .into_response())
}

async fn delete_reservation(
    State(state): State<Arc<AppState>>,
    AxumPath(path): AxumPath<String>,
) -> Result<StatusCode, ApiError> {
    reservations(&state)?.delete(&path)?;
    Ok(StatusCode::NO_CONTENT)
}

/// A trip as sent and received over the API. Mirrors [`StoredTrip`]
/// with owned strings; the pinned-fields set stays internal.
#[derive(Debug, Serialize, Deserialize)]
struct ApiTrip {
    id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    name: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    destinations: Vec<String>,
    start: NaiveDate,
    end: NaiveDate,
    #[serde(default)]
    reservations: Vec<String>,
}

impl From<&StoredTrip> for ApiTrip {
    fn from(t: &StoredTrip) -> Self {
        ApiTrip {
            id: t.id.clone(),
            name: t.name.clone(),
            destinations: t.destinations.clone(),
            start: t.start,
            end: t.end,
            reservations: t.reservations.clone(),
        }
    }
}

fn store_of(state: &AppState) -> Result<Store, ApiError> {
    require_trips(state)?;
    Ok(state.store()?)
}

async fn list_trips(State(state): State<Arc<AppState>>) -> Result<Json<Vec<ApiTrip>>, ApiError> {
    let store = store_of(&state)?;
    let out: Vec<ApiTrip> = store.trips().iter().map(ApiTrip::from).collect();
    Ok(Json(out))
}

async fn get_trip(
    State(state): State<Arc<AppState>>,
    AxumPath(id): AxumPath<String>,
) -> Result<Json<ApiTrip>, ApiError> {
    let store = store_of(&state)?;
    let trip = store
        .get(&id)
        .ok_or_else(|| ApiError(StatusCode::NOT_FOUND, format!("no such trip: {id}")))?;
    Ok(Json(ApiTrip::from(trip)))
}

/// A trip create request. Either name a trip the grouper already
/// inferred (to pin it), or supply the fields for a wholly new one.
#[derive(Deserialize)]
struct CreateTripBody {
    /// If set, an inferred trip to store under these fields.
    #[serde(default)]
    trip: Option<String>,
    id: Option<String>,
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    destinations: Vec<String>,
    #[serde(default)]
    start: Option<NaiveDate>,
    #[serde(default)]
    end: Option<NaiveDate>,
}

async fn create_trip(
    State(state): State<Arc<AppState>>,
    Json(body): Json<CreateTripBody>,
) -> Result<Response, ApiError> {
    require_trips(&state)?;
    let (mut store, trips) = state.view().await?;
    let fields = Fields {
        id: body.id.as_deref(),
        name: body.name.as_deref(),
        destinations: &body.destinations,
        start: body.start,
        end: body.end,
    };
    let id = edit::create(&mut store, &trips, body.trip.as_deref(), &fields)?;
    let trip = store
        .get(&id)
        .ok_or_else(|| anyhow!("trip vanished after create: {id}"))?;
    Ok((StatusCode::CREATED, Json(ApiTrip::from(trip))).into_response())
}

/// Upload a trip verbatim. The id in the URL wins over one in the
/// body, so a caller can't quietly write to a different trip than the
/// one it thinks it is addressing.
async fn put_trip(
    State(state): State<Arc<AppState>>,
    AxumPath(id): AxumPath<String>,
    Json(body): Json<ApiTrip>,
) -> Result<Json<ApiTrip>, ApiError> {
    let mut store = store_of(&state)?;
    let stored = StoredTrip {
        id: id.clone(),
        name: body.name,
        destinations: body.destinations,
        start: body.start,
        end: body.end,
        reservations: body.reservations,
        pinned: Default::default(),
    };
    store.save(stored)?;
    let saved = store
        .get(&id)
        .ok_or_else(|| anyhow!("trip vanished after save: {id}"))?;
    Ok(Json(ApiTrip::from(saved)))
}

async fn delete_trip(
    State(state): State<Arc<AppState>>,
    AxumPath(id): AxumPath<String>,
) -> Result<StatusCode, ApiError> {
    let mut store = store_of(&state)?;
    edit::delete(&mut store, &id)?;
    Ok(StatusCode::NO_CONTENT)
}

/// Serve a trip as an iCalendar feed.
///
/// The web module has the same handler for the browser-facing URL;
/// this one exposes it under `/api/v1/` so a scripted consumer has
/// a symmetric address to hit alongside the JSON endpoints.
async fn trip_ical(
    State(state): State<Arc<AppState>>,
    AxumPath(id): AxumPath<String>,
) -> Result<Response, ApiError> {
    let (_store, trips) = state.view().await?;
    let trip = trips
        .iter()
        .find(|t| t.id == id)
        .ok_or_else(|| ApiError(StatusCode::NOT_FOUND, format!("no such trip: {id}")))?;
    let body = crate::ical::trip_to_ics(trip);
    Ok((
        [(
            header::CONTENT_TYPE,
            "text/calendar; charset=utf-8".to_string(),
        )],
        body,
    )
        .into_response())
}

#[derive(Deserialize)]
struct AddReservationBody {
    reservation: String,
}

async fn add_reservation_to_trip(
    State(state): State<Arc<AppState>>,
    AxumPath(id): AxumPath<String>,
    Json(body): Json<AddReservationBody>,
) -> Result<StatusCode, ApiError> {
    require_trips(&state)?;
    let (mut store, trips) = state.view().await?;
    edit::move_reservations(
        &mut store,
        &trips,
        std::slice::from_ref(&body.reservation),
        &id,
    )?;
    Ok(StatusCode::NO_CONTENT)
}

async fn remove_reservation_from_trip(
    State(state): State<Arc<AppState>>,
    AxumPath((id, reservation)): AxumPath<(String, String)>,
) -> Result<StatusCode, ApiError> {
    let mut store = store_of(&state)?;
    edit::remove_reservation(&mut store, &id, &reservation)?;
    Ok(StatusCode::NO_CONTENT)
}

/// Aggregate totals across every trip, as the CLI's `stats` prints
/// and the index page shows.
#[derive(Debug, Serialize)]
struct ApiStats {
    trips: usize,
    nights: i64,
    flights: usize,
    flights_unknown_route: usize,
    distance_km: u64,
    countries: Vec<String>,
    /// Cost per currency (ISO 4217 code -> amount). Kept separate
    /// rather than summed at a live rate so the numbers stay stable.
    cost: std::collections::BTreeMap<String, f64>,
}

impl From<Totals> for ApiStats {
    fn from(t: Totals) -> Self {
        ApiStats {
            trips: t.trips,
            nights: t.nights,
            flights: t.flights,
            flights_unknown_route: t.flights_unknown_route,
            distance_km: t.distance_km,
            countries: t.countries.into_iter().collect(),
            cost: t.cost,
        }
    }
}

async fn stats(State(state): State<Arc<AppState>>) -> Result<Json<ApiStats>, ApiError> {
    let (_, trips) = state.view().await?;
    Ok(Json(ApiStats::from(Totals::of(trips.iter()))))
}
