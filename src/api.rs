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
//!
//! Successful GETs carry an `ETag` and answer a matching
//! `If-None-Match` with 304; see [`crate::etag`].

use std::sync::Arc;

use anyhow::anyhow;
use axum::Json;
use axum::Router;
use axum::extract::{Path as AxumPath, Query, State};
use axum::http::{StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use chrono::{DateTime, FixedOffset, NaiveDate, Utc};
use serde::{Deserialize, Serialize};
use utoipa::{IntoParams, OpenApi, ToSchema};
use utoipa_axum::router::OpenApiRouter;
use utoipa_axum::routes;

use crate::edit::{self, Fields};
use crate::model::{Action, Barcode, Length, Money, Place, Seat, Segment, Timestamp};
use crate::stats::{DaysAway, Totals, Travelled, past_years};
use crate::store::{Reservations, Ticket};
use crate::trip::{Layover, Trip};
use crate::trips::{Store, StoredTrip};
use crate::web::AppState;

/// Carries the title and description for the generated OpenAPI
/// document. Paths and schemas are picked up by [`OpenApiRouter`] from
/// the `#[utoipa::path]` attributes on the handlers below, so this
/// derive doesn't repeat them.
#[derive(OpenApi)]
#[openapi(info(
    title = "wayfare API",
    description = "JSON REST API over the same edits the web forms drive.\n\n\
        Successful GET responses carry a strong `ETag` and \
        `Cache-Control: no-cache`. A GET whose `If-None-Match` names the \
        current tag (or is `*`) is answered 304 Not Modified with no body.",
))]
struct ApiDoc;

pub fn routes() -> Router<Arc<AppState>> {
    let (router, api) = OpenApiRouter::with_openapi(ApiDoc::openapi())
        .routes(routes!(list_reservations, upload_reservation))
        .routes(routes!(delete_reservation))
        .routes(routes!(list_trips, create_trip))
        .routes(routes!(get_trip, put_trip, patch_trip, delete_trip))
        .routes(routes!(trip_ical))
        .routes(routes!(trip_map))
        .routes(routes!(trip_flight_status))
        .routes(routes!(merge_trips))
        .routes(routes!(get_ticket))
        .routes(routes!(add_reservation_to_trip))
        .routes(routes!(remove_reservation_from_trip))
        .routes(routes!(stats))
        .routes(routes!(list_unfiled))
        .routes(routes!(list_dismissed))
        .routes(routes!(attach_unfiled))
        .routes(routes!(unfiled_new_trip))
        .routes(routes!(dismiss_unfiled))
        .routes(routes!(restore_dismissed))
        .split_for_parts();
    router
        .route(
            "/api/v1/openapi.json",
            get(move || async move { Json(api.clone()) }),
        )
        .layer(axum::middleware::from_fn(crate::etag::conditional_get))
}

/// A request or server failure rendered as JSON.
struct ApiError(StatusCode, String);

/// Schema of the JSON body `ApiError` renders. Only used by the
/// OpenAPI document; the runtime path assembles the body inline.
#[derive(Debug, Serialize, ToSchema)]
struct ApiErrorBody {
    error: String,
}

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
/// stale reference (404), `bad reservation path`, `does not hold` and
/// `before it starts`, `named more than once` and a missing or
/// malformed trip id are caller mistakes (400), `already exists` is a
/// clash (409), anything else is the
/// server (500).
impl From<anyhow::Error> for ApiError {
    fn from(e: anyhow::Error) -> Self {
        let message = format!("{e:#}");
        let status = if message.contains("no such trip") || message.contains("no such reservation")
        {
            StatusCode::NOT_FOUND
        } else if message.contains("bad reservation path")
            || message.contains("does not hold")
            || message.contains("before it starts")
            || message.contains("named more than once")
            || message.contains("a trip needs an id")
            || message.contains("must be ASCII alphanumeric")
        {
            StatusCode::BAD_REQUEST
        } else if message.contains("already exists") {
            StatusCode::CONFLICT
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

/// An inclusive date range to filter a listing by, from `?from=` and
/// `?to=`. Both bounds are optional: `?from=` alone is everything from
/// that date on, neither is everything.
#[derive(Debug, Default, Deserialize, IntoParams)]
#[into_params(parameter_in = Query)]
struct Range {
    #[serde(default)]
    from: Option<NaiveDate>,
    #[serde(default)]
    to: Option<NaiveDate>,
}

impl Range {
    /// Whether `start..=end` overlaps the range at all. A trip that
    /// runs over one end of the window is still a trip in that window,
    /// which is what a calendar-style query means by "in this range".
    fn overlaps(&self, start: NaiveDate, end: NaiveDate) -> bool {
        self.from.is_none_or(|from| end >= from) && self.to.is_none_or(|to| start <= to)
    }

    /// Reject a window that ends before it starts, rather than
    /// silently returning nothing for what is almost certainly a
    /// caller mistake.
    fn validate(self) -> Result<Self, ApiError> {
        match (self.from, self.to) {
            (Some(from), Some(to)) if from > to => Err(ApiError(
                StatusCode::BAD_REQUEST,
                format!("from ({from}) is after to ({to})"),
            )),
            _ => Ok(self),
        }
    }
}

#[derive(Deserialize, ToSchema)]
struct UploadReservation {
    /// Path relative to the reservations directory, e.g.
    /// `2026/klm-xk9p2r-2026-05-14.json`.
    path: String,
    /// The reservation JSON itself.
    #[schema(value_type = Object)]
    content: serde_json::Value,
}

#[derive(Serialize, ToSchema)]
struct UploadReservationResponse {
    path: String,
}

#[utoipa::path(
    post,
    path = "/api/v1/reservations",
    request_body = UploadReservation,
    responses(
        (status = 201, description = "Reservation saved", body = UploadReservationResponse),
        (status = 400, description = "Bad request", body = ApiErrorBody),
        (status = 403, description = "No reservations directory configured", body = ApiErrorBody),
    ),
    tag = "reservations",
)]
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

#[utoipa::path(
    delete,
    path = "/api/v1/reservations/{*path}",
    params(
        ("path" = String, Path, description = "Path of the reservation to delete, relative to the reservations directory"),
    ),
    responses(
        (status = 204, description = "Reservation deleted"),
        (status = 400, description = "Bad reservation path", body = ApiErrorBody),
        (status = 403, description = "No reservations directory configured", body = ApiErrorBody),
        (status = 404, description = "No such reservation", body = ApiErrorBody),
    ),
    tag = "reservations",
)]
async fn delete_reservation(
    State(state): State<Arc<AppState>>,
    AxumPath(path): AxumPath<String>,
) -> Result<StatusCode, ApiError> {
    reservations(&state)?.delete(&path)?;
    Ok(StatusCode::NO_CONTENT)
}

/// A trip as sent and received over the API. Mirrors [`StoredTrip`]
/// with owned strings; the pinned-fields set stays internal.
#[derive(Debug, Serialize, Deserialize, ToSchema)]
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
    /// Travellers named on the trip's bookings other than the
    /// configured user, each listed once. Ignored on upload.
    #[serde(default, skip_deserializing, skip_serializing_if = "Vec::is_empty")]
    #[schema(read_only)]
    others: Vec<String>,
    /// Whether every booking on the trip has been cancelled. Ignored on
    /// upload.
    #[serde(
        default,
        skip_deserializing,
        skip_serializing_if = "std::ops::Not::not"
    )]
    #[schema(read_only)]
    cancelled: bool,
    /// The trip's booking references, each with the travellers named
    /// on its legs, cancelled ones included. The legs of a booking are
    /// the trip's reservations with that `reservation_number`. Ignored
    /// on upload.
    #[serde(default, skip_deserializing, skip_serializing_if = "Vec::is_empty")]
    #[schema(read_only)]
    bookings: Vec<ApiBooking>,
}

/// One booking reference on a trip, as the web UI's "Bookings" panel
/// lists it.
#[derive(Debug, Serialize, ToSchema)]
struct ApiBooking {
    reference: String,
    /// The distinct travellers named on the booking's legs, the
    /// configured user included, each listed once.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    travellers: Vec<String>,
}

impl From<crate::trip::Booking<'_>> for ApiBooking {
    fn from(booking: crate::trip::Booking<'_>) -> Self {
        ApiBooking {
            reference: booking.reference.to_string(),
            travellers: crate::person::distinct(
                booking
                    .segments
                    .iter()
                    .flat_map(|s| s.under_name.iter().map(String::as_str)),
            ),
        }
    }
}

impl ApiTrip {
    /// `trips` is the grouping the trip is looked up in, for the
    /// travellers named on its bookings and whether it has been
    /// cancelled.
    fn new(t: &StoredTrip, trips: &[Trip], user: &crate::config::User) -> Self {
        let mut legs: Vec<&Segment> = trips
            .iter()
            .flat_map(|trip| trip.segments.iter().chain(&trip.cancelled))
            .filter(|s| t.reservations.contains(&s.source))
            .collect();
        legs.sort_by_key(|s| s.start.instant());
        let names = trips
            .iter()
            .flat_map(|trip| &trip.segments)
            .filter(|s| t.reservations.contains(&s.source))
            .flat_map(|s| s.under_name.iter().map(String::as_str));
        ApiTrip {
            id: t.id.clone(),
            name: t.name.clone(),
            destinations: t.destinations.clone(),
            start: t.start,
            end: t.end,
            reservations: t.reservations.clone(),
            others: others(names, user),
            cancelled: trips
                .iter()
                .find(|trip| trip.id == t.id)
                .is_some_and(Trip::is_cancelled),
            bookings: crate::trip::bookings(legs)
                .into_iter()
                .map(ApiBooking::from)
                .collect(),
        }
    }
}

/// The distinct names that aren't the user.
fn others<'a>(names: impl IntoIterator<Item = &'a str>, user: &crate::config::User) -> Vec<String> {
    crate::person::distinct(names.into_iter().filter(|name| !user.matches(name)))
}

fn store_of(state: &AppState) -> Result<Store, ApiError> {
    require_trips(state)?;
    Ok(state.store()?)
}

/// Every stored trip, optionally narrowed to those overlapping a date
/// range.
#[utoipa::path(
    get,
    path = "/api/v1/trips",
    params(Range),
    responses(
        (status = 200, description = "Matching trips", body = [ApiTrip]),
        (status = 400, description = "Invalid range", body = ApiErrorBody),
        (status = 403, description = "No trips directory configured", body = ApiErrorBody),
    ),
    tag = "trips",
)]
async fn list_trips(
    State(state): State<Arc<AppState>>,
    Query(range): Query<Range>,
) -> Result<Json<Vec<ApiTrip>>, ApiError> {
    let range = range.validate()?;
    require_trips(&state)?;
    let (store, trips) = state.view().await?;
    let out: Vec<ApiTrip> = store
        .trips()
        .iter()
        .filter(|t| range.overlaps(t.start, t.end))
        .map(|t| ApiTrip::new(t, &trips, &state.user))
        .collect();
    Ok(Json(out))
}

#[utoipa::path(
    get,
    path = "/api/v1/trips/{id}",
    params(
        ("id" = String, Path, description = "Trip id"),
    ),
    responses(
        (status = 200, description = "The trip", body = ApiTrip),
        (status = 403, description = "No trips directory configured", body = ApiErrorBody),
        (status = 404, description = "No such trip", body = ApiErrorBody),
    ),
    tag = "trips",
)]
async fn get_trip(
    State(state): State<Arc<AppState>>,
    AxumPath(id): AxumPath<String>,
) -> Result<Json<ApiTrip>, ApiError> {
    require_trips(&state)?;
    let (store, trips) = state.view().await?;
    let trip = store
        .get(&id)
        .ok_or_else(|| ApiError(StatusCode::NOT_FOUND, format!("no such trip: {id}")))?;
    Ok(Json(ApiTrip::new(trip, &trips, &state.user)))
}

/// A trip create request. Either name a trip the grouper already
/// inferred (to pin it), or supply the fields for a wholly new one.
#[derive(Deserialize, ToSchema)]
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

#[utoipa::path(
    post,
    path = "/api/v1/trips",
    request_body = CreateTripBody,
    responses(
        (status = 201, description = "Trip created", body = ApiTrip),
        (status = 400, description = "Bad request", body = ApiErrorBody),
        (status = 403, description = "No trips directory configured", body = ApiErrorBody),
        (status = 409, description = "A trip with that id already exists", body = ApiErrorBody),
    ),
    tag = "trips",
)]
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
    Ok((
        StatusCode::CREATED,
        Json(ApiTrip::new(trip, &trips, &state.user)),
    )
        .into_response())
}

/// Upload a trip verbatim. The id in the URL wins over one in the
/// body, so a caller can't quietly write to a different trip than the
/// one it thinks it is addressing.
///
/// This replaces the record wholesale, including forgetting which
/// fields were set by hand: the next booking to join the trip
/// re-derives its dates and destinations. To change a trip the way the
/// web UI's edit form does, use PATCH.
#[utoipa::path(
    put,
    path = "/api/v1/trips/{id}",
    params(
        ("id" = String, Path, description = "Trip id"),
    ),
    request_body = ApiTrip,
    responses(
        (status = 200, description = "Trip saved", body = ApiTrip),
        (status = 400, description = "Bad request", body = ApiErrorBody),
        (status = 403, description = "No trips directory configured", body = ApiErrorBody),
    ),
    tag = "trips",
)]
async fn put_trip(
    State(state): State<Arc<AppState>>,
    AxumPath(id): AxumPath<String>,
    Json(body): Json<ApiTrip>,
) -> Result<Json<ApiTrip>, ApiError> {
    require_trips(&state)?;
    // Group before saving, so refiling can't touch the trip as
    // uploaded.
    let (mut store, trips) = state.view().await?;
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
    Ok(Json(ApiTrip::new(saved, &trips, &state.user)))
}

/// A partial trip edit. A field left out is left alone.
#[derive(Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
struct PatchTripBody {
    /// The new name. An empty string or null clears it, handing the
    /// trip back to its derived title.
    #[serde(default, deserialize_with = "present")]
    #[schema(value_type = String, nullable)]
    name: Option<Option<String>>,
    /// Destinations can be replaced but not cleared.
    #[serde(default, deserialize_with = "present")]
    #[schema(value_type = Vec<String>)]
    destinations: Option<Option<Vec<String>>>,
    #[serde(default, deserialize_with = "present")]
    #[schema(value_type = NaiveDate)]
    start: Option<Option<NaiveDate>>,
    #[serde(default, deserialize_with = "present")]
    #[schema(value_type = NaiveDate)]
    end: Option<Option<NaiveDate>>,
}

/// Tell an explicit `null` (`Some(None)`) apart from a missing field
/// (`None`, via `#[serde(default)]`).
fn present<'de, D, T>(d: D) -> Result<Option<Option<T>>, D::Error>
where
    D: serde::Deserializer<'de>,
    T: Deserialize<'de>,
{
    Option::<T>::deserialize(d).map(Some)
}

/// Reject a `null` for a field that can't be cleared.
fn not_null<T>(field: &str, value: Option<Option<T>>) -> Result<Option<T>, ApiError> {
    value.map_or(Ok(None), |v| {
        v.map(Some).ok_or_else(|| {
            ApiError(
                StatusCode::BAD_REQUEST,
                format!("{field} cannot be cleared"),
            )
        })
    })
}

/// Validate the destinations a PATCH sets; empty when it sets none.
///
/// `edit::update` takes an empty list to mean "leave alone", so an
/// explicit empty list is refused rather than silently doing nothing.
fn destinations_of(value: Option<Option<Vec<String>>>) -> Result<Vec<String>, ApiError> {
    let Some(destinations) = not_null("destinations", value)? else {
        return Ok(Vec::new());
    };
    let bad = |message: &str| Err(ApiError(StatusCode::BAD_REQUEST, message.to_string()));
    if destinations.is_empty() {
        return bad("destinations cannot be cleared");
    }
    if destinations.iter().any(|d| d.trim().is_empty()) {
        return bad("destinations cannot be blank");
    }
    Ok(destinations.iter().map(|d| d.trim().to_string()).collect())
}

/// Change a trip's name, destinations or dates, as the web UI's edit
/// form does. Only the fields present in the body change, and each one
/// set is pinned: bookings that join the trip later no longer
/// re-derive it. Clearing the name unpins it.
///
/// Unlike PUT, this leaves the trip's reservations and the fields not
/// mentioned alone. An inferred trip is stored first.
#[utoipa::path(
    patch,
    path = "/api/v1/trips/{id}",
    params(
        ("id" = String, Path, description = "Trip id"),
    ),
    request_body = PatchTripBody,
    responses(
        (status = 200, description = "The updated trip", body = ApiTrip),
        (status = 400, description = "Bad request, e.g. a field that can't be cleared or an end before the start", body = ApiErrorBody),
        (status = 403, description = "No trips directory configured", body = ApiErrorBody),
        (status = 404, description = "No such trip", body = ApiErrorBody),
    ),
    tag = "trips",
)]
async fn patch_trip(
    State(state): State<Arc<AppState>>,
    AxumPath(id): AxumPath<String>,
    Json(body): Json<PatchTripBody>,
) -> Result<Json<ApiTrip>, ApiError> {
    require_trips(&state)?;
    let destinations = destinations_of(body.destinations)?;
    let fields = Fields {
        id: None,
        // edit::apply treats an empty name as clearing it.
        name: body.name.as_ref().map(|n| n.as_deref().unwrap_or("")),
        destinations: &destinations,
        start: not_null("start", body.start)?,
        end: not_null("end", body.end)?,
    };
    let (mut store, trips) = state.view().await?;
    edit::update(&mut store, &trips, &id, &fields)?;
    let updated = store
        .get(&id)
        .ok_or_else(|| anyhow!("trip vanished after update: {id}"))?;
    Ok(Json(ApiTrip::new(updated, &trips, &state.user)))
}

#[utoipa::path(
    delete,
    path = "/api/v1/trips/{id}",
    params(
        ("id" = String, Path, description = "Trip id"),
    ),
    responses(
        (status = 204, description = "Trip deleted"),
        (status = 403, description = "No trips directory configured", body = ApiErrorBody),
        (status = 404, description = "No such trip", body = ApiErrorBody),
    ),
    tag = "trips",
)]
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
#[utoipa::path(
    get,
    path = "/api/v1/trips/{id}/ical",
    params(
        ("id" = String, Path, description = "Trip id"),
    ),
    responses(
        (status = 200, description = "iCalendar feed for the trip", content_type = "text/calendar"),
        (status = 404, description = "No such trip", body = ApiErrorBody),
    ),
    tag = "trips",
)]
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

#[derive(Deserialize, ToSchema)]
struct MergeBody {
    /// Trips to fold into the one in the URL. Each is deleted once its
    /// reservations have moved.
    from: Vec<String>,
    /// A name for the merged trip; it keeps its own when absent.
    #[serde(default)]
    name: Option<String>,
}

/// Combine trips into the one in the URL, which keeps its id so any
/// link to it still works. Its dates widen to cover the merged trips
/// and their destinations are added to its own.
#[utoipa::path(
    post,
    path = "/api/v1/trips/{id}/merge",
    params(
        ("id" = String, Path, description = "Trip to merge the others into"),
    ),
    request_body = MergeBody,
    responses(
        (status = 200, description = "The merged trip", body = ApiTrip),
        (status = 400, description = "Nothing to merge, or a trip named twice", body = ApiErrorBody),
        (status = 404, description = "No such trip", body = ApiErrorBody),
    ),
    tag = "trips",
)]
async fn merge_trips(
    State(state): State<Arc<AppState>>,
    AxumPath(id): AxumPath<String>,
    Json(body): Json<MergeBody>,
) -> Result<Json<ApiTrip>, ApiError> {
    require_trips(&state)?;
    if body.from.is_empty() {
        return Err(ApiError(
            StatusCode::BAD_REQUEST,
            "no trips to merge".to_string(),
        ));
    }
    let mut ids = vec![id.clone()];
    for from in body.from {
        if ids.contains(&from) {
            return Err(ApiError(
                StatusCode::BAD_REQUEST,
                format!("trip {from} named more than once"),
            ));
        }
        ids.push(from);
    }
    let (mut store, trips) = state.view().await?;
    edit::merge(&mut store, &trips, &ids, body.name.as_deref())?;
    let merged = store
        .get(&id)
        .ok_or_else(|| anyhow!("trip vanished after merge: {id}"))?;
    Ok(Json(ApiTrip::new(merged, &trips, &state.user)))
}

/// One point on a trip's map.
#[derive(Debug, Serialize, ToSchema)]
struct ApiStop {
    lat: f64,
    lon: f64,
    /// Short label - IATA code or place name - to show against the
    /// marker.
    label: String,
}

/// What the trip page plots: its stops in visit order, to be joined
/// by a line.
#[derive(Debug, Serialize, ToSchema)]
struct ApiMap {
    stops: Vec<ApiStop>,
}

/// The points the trip page's map plots, resolved the same way: from
/// the reservation, the airport list, then the geocode cache. Empty
/// when fewer than two distinct places resolve, which is when the web
/// UI shows no map either.
#[utoipa::path(
    get,
    path = "/api/v1/trips/{id}/map",
    params(
        ("id" = String, Path, description = "Trip id"),
    ),
    responses(
        (status = 200, description = "The trip's map stops", body = ApiMap),
        (status = 404, description = "No such trip", body = ApiErrorBody),
    ),
    tag = "trips",
)]
async fn trip_map(
    State(state): State<Arc<AppState>>,
    AxumPath(id): AxumPath<String>,
) -> Result<Json<ApiMap>, ApiError> {
    let (_store, trips) = state.view().await?;
    let trip = trips
        .iter()
        .find(|t| t.id == id)
        .ok_or_else(|| ApiError(StatusCode::NOT_FOUND, format!("no such trip: {id}")))?;
    let stops = crate::map::stops(trip, &state.grouping.home, &state.geocode).await;
    Ok(Json(ApiMap {
        stops: stops
            .into_iter()
            .map(|s| ApiStop {
                lat: s.coord.lat,
                lon: s.coord.lon,
                label: s.label,
            })
            .collect(),
    }))
}

/// Live status of one flight, as the trip page's pill and notes show
/// it. Times are UTC; any of them can be missing.
#[derive(Debug, Serialize, ToSchema)]
struct ApiFlightStatus {
    /// The leg this is for: its `source` and `start` as
    /// `/api/v1/reservations` lists them. A reservation file can hold
    /// several legs, so `source` alone doesn't identify one.
    source: String,
    start: String,
    state: crate::flight_status::State,
    /// `state` as the pill words it.
    label: &'static str,
    /// What the trip page adds below the pill: how late or early the
    /// flight departs, and its terminal and gate.
    notes: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    scheduled_departure: Option<DateTime<Utc>>,
    /// Actual, or failing that revised, departure.
    #[serde(skip_serializing_if = "Option::is_none")]
    actual_departure: Option<DateTime<Utc>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    scheduled_arrival: Option<DateTime<Utc>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    actual_arrival: Option<DateTime<Utc>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    departure_terminal: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    departure_gate: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    arrival_terminal: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    arrival_gate: Option<String>,
    /// When the provider was asked. Statuses are cached for a while to
    /// save quota.
    fetched_at: DateTime<Utc>,
}

impl ApiFlightStatus {
    fn new((source, start): crate::web::StatusKey, status: crate::flight_status::Status) -> Self {
        ApiFlightStatus {
            source,
            start,
            state: status.state,
            label: status.state.label(),
            notes: crate::web::status_notes(&status),
            scheduled_departure: status.scheduled_departure,
            actual_departure: status.actual_departure,
            scheduled_arrival: status.scheduled_arrival,
            actual_arrival: status.actual_arrival,
            departure_terminal: status.departure_terminal,
            departure_gate: status.departure_gate,
            arrival_terminal: status.arrival_terminal,
            arrival_gate: status.arrival_gate,
            fetched_at: status.fetched_at,
        }
    }
}

#[derive(Debug, Serialize, ToSchema)]
struct ApiFlightStatuses {
    statuses: Vec<ApiFlightStatus>,
}

#[derive(Debug, Default, Deserialize, IntoParams)]
struct FlightStatusParams {
    /// Also look up flights booked only for other travellers, as the
    /// trip page does with `?others`.
    #[serde(default)]
    others: bool,
}

/// The error a server without flight status configured answers with.
const FLIGHT_STATUS_OFF: &str = "flight status not configured";

/// Live status of the trip's flights, looked up the way the trip page
/// does it: flights that aren't cancelled and depart within the
/// configured window of now. Lookups go to an external provider, so
/// this can be slow; results are cached for a while.
///
/// A flight the provider knows nothing about, or whose lookup failed,
/// is left out. When flight status isn't configured, the answer is a
/// 403 with the error `flight status not configured`.
#[utoipa::path(
    get,
    path = "/api/v1/trips/{id}/flight-status",
    params(
        ("id" = String, Path, description = "Trip id"),
        FlightStatusParams,
    ),
    responses(
        (status = 200, description = "Statuses of the trip's flights", body = ApiFlightStatuses),
        (status = 403, description = "Flight status not configured", body = ApiErrorBody),
        (status = 404, description = "No such trip", body = ApiErrorBody),
    ),
    tag = "trips",
)]
async fn trip_flight_status(
    State(state): State<Arc<AppState>>,
    AxumPath(id): AxumPath<String>,
    Query(params): Query<FlightStatusParams>,
) -> Result<Json<ApiFlightStatuses>, ApiError> {
    if state.flight_status.is_none() {
        return Err(ApiError(
            StatusCode::FORBIDDEN,
            FLIGHT_STATUS_OFF.to_string(),
        ));
    }
    let (_store, trips) = state.view().await?;
    let trip = trips
        .iter()
        .find(|t| t.id == id)
        .ok_or_else(|| ApiError(StatusCode::NOT_FOUND, format!("no such trip: {id}")))?;
    let visible = trip.visible_segments(&state.user, params.others);
    let mut found = crate::web::fetch_statuses(&visible, &state).await;
    let statuses = visible
        .iter()
        .filter_map(|segment| {
            let key = crate::web::status_key(segment);
            let status = found.remove(&key)?;
            Some(ApiFlightStatus::new(key, status))
        })
        .collect();
    Ok(Json(ApiFlightStatuses { statuses }))
}

#[derive(Deserialize, ToSchema)]
struct AddReservationBody {
    reservation: String,
}

#[utoipa::path(
    post,
    path = "/api/v1/trips/{id}/reservations",
    params(
        ("id" = String, Path, description = "Trip id"),
    ),
    request_body = AddReservationBody,
    responses(
        (status = 204, description = "Reservation attached to the trip"),
        (status = 400, description = "Bad request", body = ApiErrorBody),
        (status = 403, description = "No trips directory configured", body = ApiErrorBody),
        (status = 404, description = "No such trip or reservation", body = ApiErrorBody),
    ),
    tag = "trips",
)]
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

#[utoipa::path(
    delete,
    path = "/api/v1/trips/{id}/reservations/{*reservation}",
    params(
        ("id" = String, Path, description = "Trip id"),
        ("reservation" = String, Path, description = "Reservation source path to detach from the trip"),
    ),
    responses(
        (status = 204, description = "Reservation detached from the trip"),
        (status = 403, description = "No trips directory configured", body = ApiErrorBody),
        (status = 404, description = "No such trip or reservation", body = ApiErrorBody),
    ),
    tag = "trips",
)]
async fn remove_reservation_from_trip(
    State(state): State<Arc<AppState>>,
    AxumPath((id, reservation)): AxumPath<(String, String)>,
) -> Result<StatusCode, ApiError> {
    let mut store = store_of(&state)?;
    edit::remove_reservation(&mut store, &id, &reservation)?;
    Ok(StatusCode::NO_CONTENT)
}

/// Aggregate totals across a set of trips.
#[derive(Debug, Serialize, ToSchema)]
struct ApiTotals {
    trips: usize,
    nights: i64,
    /// Each carries `journeys`, `unknown_route` and `distance_km`;
    /// while `unknown_route` is non-zero the distance is a lower bound.
    flights: Travelled,
    trains: Travelled,
    /// Flights, trains, buses and ferries together.
    travel: Travelled,
    countries: Vec<String>,
    /// Cost per currency (ISO 4217 code -> amount). Kept separate
    /// rather than summed at a live rate so the numbers stay stable.
    cost: std::collections::BTreeMap<String, f64>,
}

impl From<Totals> for ApiTotals {
    fn from(t: Totals) -> Self {
        ApiTotals {
            trips: t.trips,
            nights: t.nights,
            flights: t.flights,
            trains: t.trains,
            travel: t.travel,
            countries: t.countries.into_iter().collect(),
            cost: t.cost,
        }
    }
}

/// Aggregate stats across every trip: the totals the CLI's `stats`
/// prints (overall at the top level, and split into `past` and
/// `upcoming` as `--past` and `--upcoming` select), plus what the index
/// page draws its charts, world map and year headings from.
#[derive(Debug, Serialize, ToSchema)]
struct ApiStats {
    #[serde(flatten)]
    totals: ApiTotals,
    /// Totals across the trips that are over (`stats --past`).
    past: ApiTotals,
    /// Totals across the trips still to come (`stats --upcoming`).
    upcoming: ApiTotals,
    days_away: ApiDaysAway,
    /// Every place any trip reached, for a world map. Places collapse
    /// by coordinate, so a city visited on several trips is one entry.
    visited: Vec<ApiVisit>,
    /// The trips that have ended, per year they started in, newest
    /// first.
    past_years: Vec<ApiYearSummary>,
}

/// Calendar days away from home. Departure and return day both
/// count, and a day covered by overlapping trips counts once.
/// `past` is days up to and including today, `planned` the days
/// after it.
#[derive(Debug, Serialize, ToSchema)]
struct ApiDaysAway {
    /// Every year from the first trip's to the last one's, oldest
    /// first, including years with no days away.
    years: Vec<ApiYearDays>,
    /// Every month in the same range, oldest first.
    months: Vec<ApiMonthDays>,
}

#[derive(Debug, Serialize, ToSchema)]
struct ApiYearDays {
    year: i32,
    past: u32,
    planned: u32,
}

#[derive(Debug, Serialize, ToSchema)]
struct ApiMonthDays {
    year: i32,
    /// 1 to 12.
    month: u32,
    past: u32,
    planned: u32,
}

impl From<DaysAway> for ApiDaysAway {
    fn from(d: DaysAway) -> Self {
        ApiDaysAway {
            years: d
                .years
                .into_iter()
                .map(|(year, c)| ApiYearDays {
                    year,
                    past: c.past,
                    planned: c.planned,
                })
                .collect(),
            months: d
                .months
                .into_iter()
                .map(|((year, month), c)| ApiMonthDays {
                    year,
                    month,
                    past: c.past,
                    planned: c.planned,
                })
                .collect(),
        }
    }
}

/// A place on the world map.
#[derive(Debug, Serialize, ToSchema)]
struct ApiVisit {
    lat: f64,
    lon: f64,
    label: String,
    /// How many trips touched this place.
    trips: usize,
}

/// One year of past trips, as the index page's year headings sum it
/// up.
#[derive(Debug, Serialize, ToSchema)]
struct ApiYearSummary {
    year: i32,
    /// Days away within the year, past and planned together. Counted
    /// over every past trip, so a trip over New Year adds its days
    /// to both years.
    days_away: u32,
    #[serde(flatten)]
    totals: ApiTotals,
}

#[utoipa::path(
    get,
    path = "/api/v1/stats",
    responses(
        (status = 200, description = "Aggregate stats over every trip", body = ApiStats),
    ),
    tag = "stats",
)]
async fn stats(State(state): State<Arc<AppState>>) -> Result<Json<ApiStats>, ApiError> {
    let (_, trips) = state.view().await?;
    let now = Utc::now();
    let today = now.date_naive();
    let all: Vec<&Trip> = trips.iter().collect();
    let visited = crate::map::visited(&all, &state.geocode)
        .await
        .into_iter()
        .map(|v| ApiVisit {
            lat: v.coord.lat,
            lon: v.coord.lon,
            label: v.label,
            trips: v.trips,
        })
        .collect();
    let days_away = DaysAway::of(trips.iter(), today).into();
    let totals = Totals::of(trips.iter()).into();
    let (upcoming, past) = crate::trip::partition(trips, now);
    let past_years = past_years(&past, today)
        .into_iter()
        .map(|y| ApiYearSummary {
            year: y.year,
            days_away: y.days.total(),
            totals: y.totals.into(),
        })
        .collect();
    Ok(Json(ApiStats {
        totals,
        past: Totals::of(past.iter()).into(),
        upcoming: Totals::of(upcoming.iter()).into(),
        days_away,
        visited,
        past_years,
    }))
}

/// A place on a reservation, flattened to the fields a caller can act
/// on. `label` is what the timeline prints; the parts are kept
/// alongside it so a consumer can group by locality without parsing
/// the label back apart.
#[derive(Debug, Serialize, ToSchema)]
struct ApiPlace {
    label: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    code: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    locality: Option<String>,
    /// The postal address, when the booking carried one. Hotels and
    /// venues usually do; airports and stations are named by code
    /// instead and leave this empty.
    #[serde(skip_serializing_if = "Option::is_none")]
    address: Option<String>,
    /// Where the place is, when the booking spelled it out or an
    /// airport lookup supplied it. Absent for the many hotels whose
    /// confirmation mail carries only an address, so a consumer that
    /// needs a position has to be ready to do without one.
    #[serde(skip_serializing_if = "Option::is_none")]
    coord: Option<ApiCoord>,
}

/// A latitude/longitude pair. Mirrors [`Coord`], which is not
/// `Serialize` because it compares by bit pattern.
#[derive(Debug, Serialize, ToSchema)]
struct ApiCoord {
    lat: f64,
    lon: f64,
}

impl From<&Place> for ApiPlace {
    fn from(p: &Place) -> Self {
        ApiPlace {
            label: p.label().to_string(),
            name: p.name.clone(),
            code: p.code.clone(),
            locality: p.locality.clone(),
            address: p.address.clone(),
            coord: p.coord.map(|c| ApiCoord {
                lat: c.lat,
                lon: c.lon,
            }),
        }
    }
}

/// A seat on a ticket. Mirrors [`Seat`]; every field is optional
/// because carriers differ in how much of one they record.
#[derive(Debug, Serialize, ToSchema)]
struct ApiSeat {
    #[serde(skip_serializing_if = "Option::is_none")]
    number: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    section: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    row: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    class: Option<String>,
}

impl From<&Seat> for ApiSeat {
    fn from(s: &Seat) -> Self {
        ApiSeat {
            number: s.number.clone(),
            section: s.section.clone(),
            row: s.row.clone(),
            class: s.class.clone(),
        }
    }
}

/// An amount and its ISO 4217 currency, kept as a pair rather than a
/// formatted string so a caller can do arithmetic on it.
#[derive(Debug, Serialize, ToSchema)]
struct ApiMoney {
    amount: f64,
    currency: String,
}

impl From<&Money> for ApiMoney {
    fn from(m: &Money) -> Self {
        ApiMoney {
            amount: m.amount,
            currency: m.currency.clone(),
        }
    }
}

/// A named link the vendor attached to the booking.
#[derive(Debug, Serialize, ToSchema)]
struct ApiAction {
    #[serde(skip_serializing_if = "Option::is_none")]
    name: Option<String>,
    url: String,
}

impl From<&Action> for ApiAction {
    fn from(a: &Action) -> Self {
        ApiAction {
            name: a.name.clone(),
            url: a.url.clone(),
        }
    }
}

/// A barcode from a ticket's `ticketToken`.
#[derive(Debug, Serialize, ToSchema)]
struct ApiBarcode {
    /// `qr`, `aztec`, `pdf417`, `datamatrix`, `code128` or `code39`.
    #[schema(value_type = String)]
    format: &'static str,
    /// What the barcode encodes, to be drawn by the client.
    data: String,
}

impl From<&Barcode> for ApiBarcode {
    fn from(b: &Barcode) -> Self {
        ApiBarcode {
            format: b.format.as_str(),
            data: b.data.clone(),
        }
    }
}

/// One reservation as the API reports it.
///
/// This is a segment, not a reservation file: a return booking is two
/// legs under one reference, and it is the leg that has the dates a
/// range query asks about. `source` names the file, so several entries
/// can share one.
#[derive(Debug, Serialize, ToSchema)]
struct ApiReservation {
    source: String,
    #[schema(value_type = String)]
    kind: &'static str,
    /// The trip this segment was grouped into, so a caller can follow
    /// it to `/api/v1/trips/:id`. Absent for an unfiled or dismissed
    /// reservation, which is on no trip.
    #[serde(skip_serializing_if = "Option::is_none")]
    trip: Option<String>,
    /// One-line description, as the timeline prints it.
    summary: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    provider: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    reservation_number: Option<String>,
    /// Local wall-clock time as the booking gives it: `YYYY-MM-DD HH:MM`,
    /// or `YYYY-MM-DD` when it names a day but no time of day.
    start: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    end: Option<String>,
    /// The exact moment `start` names, as RFC 3339 with the offset the
    /// booking gave. Absent when the booking carries no offset (a
    /// floating time) or no time of day (a bare date): those name no
    /// single moment, and the iCalendar feed exports them as floating
    /// `DATE-TIME` and `DATE` values respectively.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schema(value_type = Option<String>, format = DateTime)]
    start_at: Option<DateTime<FixedOffset>>,
    /// The exact moment `end` names, on the same terms as `start_at`.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schema(value_type = Option<String>, format = DateTime)]
    end_at: Option<DateTime<FixedOffset>>,
    /// The dates the segment covers, which are what `?from=`/`?to=`
    /// match against.
    start_date: NaiveDate,
    end_date: NaiveDate,
    /// How long a timed booking lasts, in minutes, between the real
    /// instants: `start` and `end` are wall-clock times, so a flight
    /// across time zones can't be measured from them. Absent for a
    /// stay, and when either end lacks a time of day.
    #[serde(skip_serializing_if = "Option::is_none")]
    duration_minutes: Option<i64>,
    /// How many nights a stay lasts. Only set for lodging, which is
    /// counted in nights instead of `duration_minutes`.
    #[serde(skip_serializing_if = "Option::is_none")]
    nights: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    origin: Option<ApiPlace>,
    #[serde(skip_serializing_if = "Option::is_none")]
    destination: Option<ApiPlace>,
    /// Service number as printed on a ticket (`KL1234`), carrier code
    /// and number already joined.
    #[serde(skip_serializing_if = "Option::is_none")]
    service_code: Option<String>,
    /// Who the booking is for. A family booking names several people.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    under_name: Vec<String>,
    /// Those in `under_name` other than the configured user, each
    /// listed once.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    others: Vec<String>,
    /// Whether the booking names travellers but not the configured
    /// user.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    for_others: bool,
    /// Whether the booking has been cancelled. A cancelled booking
    /// stays on its trip, but no longer shapes it.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    cancelled: bool,
    /// `reservationStatus` in words, as the web page shows it:
    /// "Confirmed", "Pending", "Hold". Use `cancelled` to tell whether
    /// the booking is off; it also understands spellings this passes
    /// through unchanged.
    #[serde(skip_serializing_if = "Option::is_none")]
    status: Option<String>,
    /// The day the booking was made, when the confirmation says.
    #[serde(skip_serializing_if = "Option::is_none")]
    booked_on: Option<NaiveDate>,
    /// Free-text detail: party size for a restaurant, the event name.
    #[serde(skip_serializing_if = "Option::is_none")]
    detail: Option<String>,
    /// Vendor page for managing the booking.
    #[serde(skip_serializing_if = "Option::is_none")]
    url: Option<String>,
    /// Further vendor links ("View My Tickets"), separate from `url`.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    actions: Vec<ApiAction>,
    /// The airline's online check-in page. Not repeated in `actions`.
    #[serde(skip_serializing_if = "Option::is_none")]
    checkin_url: Option<String>,
    /// When online check-in opens, as RFC 3339. Absent when the booking
    /// doesn't say, or gives the time without an offset.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schema(value_type = Option<String>, format = DateTime)]
    checkin_opens: Option<DateTime<FixedOffset>>,
    /// Barcodes the booking carries as data, to draw and scan.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    barcodes: Vec<ApiBarcode>,
    #[serde(skip_serializing_if = "Option::is_none")]
    seat: Option<ApiSeat>,
    /// Cabin class as the airline words it ("World Business Class").
    #[serde(skip_serializing_if = "Option::is_none")]
    cabin: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    price: Option<ApiMoney>,
    #[serde(skip_serializing_if = "Option::is_none")]
    num_adults: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    num_rooms: Option<u32>,
    /// Tickets for this leg. A return booking's tickets are split
    /// between its legs when their slugs say which is which, and
    /// shown on every leg when they don't. A reservation on no trip
    /// lists only the tickets it links to.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    tickets: Vec<ApiTicket>,
    /// The wait at this leg's origin since the previous travel leg
    /// arrived there, as the trip page shows it ("3h 15m in AMS").
    /// Present only on a travel leg that connects from another.
    #[serde(skip_serializing_if = "Option::is_none")]
    layover_before: Option<ApiLayover>,
}

/// A wait between two travel legs at one port. Mirrors [`Layover`].
/// Computed by the server because the reservation times are local to
/// each port, so a client can't subtract them across time zones.
#[derive(Debug, Serialize, ToSchema)]
struct ApiLayover {
    place: ApiPlace,
    /// Length of the wait in whole minutes.
    minutes: i64,
}

impl From<&Layover> for ApiLayover {
    fn from(l: &Layover) -> Self {
        ApiLayover {
            place: ApiPlace::from(&l.at),
            minutes: l.duration.num_minutes(),
        }
    }
}

impl ApiReservation {
    /// `trip` is the trip the segment was grouped into, if any.
    fn new(
        segment: &Segment,
        trip: Option<&Trip>,
        images: &crate::ticket_image::Cache,
        user: &crate::config::User,
    ) -> Self {
        let mut tickets: Vec<ApiTicket> = trip
            .map(|t| t.tickets_for(segment))
            .unwrap_or_default()
            .into_iter()
            .map(ApiTicket::from)
            .collect();
        tickets.extend(segment.ticket_urls.iter().map(|url| ApiTicket {
            slug: crate::ticket_image::slug(url),
            content_type: images.get(url).map(|cached| cached.content_type),
            url: Some(url.clone()),
            under_name: None,
            provider: segment.provider.clone(),
        }));
        let actions: Vec<ApiAction> = segment.actions.iter().map(ApiAction::from).collect();
        // Cancelled segments aren't in `trip.segments`, and unfiled ones
        // have no trip, so neither gets one.
        let layover_before = trip.and_then(|trip| {
            trip.segments
                .iter()
                .position(|s| std::ptr::eq(s, segment))
                .and_then(|index| trip.layover_before(index))
        });
        let length = segment.length();
        ApiReservation {
            source: segment.source.clone(),
            kind: segment.kind.as_str(),
            trip: trip.map(|t| t.id.clone()),
            summary: segment.summary(),
            provider: segment.provider.clone(),
            reservation_number: segment.reservation_number.clone(),
            start: segment.start.to_string(),
            end: segment.end.map(|e| e.to_string()),
            start_at: segment.start.zoned(),
            end_at: segment.end.and_then(Timestamp::zoned),
            start_date: segment.start.date(),
            end_date: segment.end.unwrap_or(segment.start).date(),
            duration_minutes: match length {
                Some(Length::Timed(d)) => Some(d.num_minutes()),
                _ => None,
            },
            nights: match length {
                Some(Length::Nights(n)) => Some(n),
                _ => None,
            },
            origin: segment.origin.as_ref().map(ApiPlace::from),
            destination: segment.destination.as_ref().map(ApiPlace::from),
            service_code: segment.service_code(),
            under_name: segment.under_name.clone(),
            others: others(segment.under_name.iter().map(String::as_str), user),
            for_others: crate::trip::is_others_only(segment, user),
            cancelled: segment.cancelled,
            status: segment
                .status
                .as_deref()
                .map(crate::model::reservation_status_label),
            booked_on: segment.booking_time.map(|t| t.date()),
            detail: segment.detail.clone(),
            url: segment.url.clone(),
            actions,
            checkin_url: segment.checkin_url.clone(),
            checkin_opens: segment.checkin_opens.and_then(Timestamp::zoned),
            barcodes: segment.barcodes.iter().map(ApiBarcode::from).collect(),
            // An all-empty Seat is what a booking with no seat
            // information parses to; report it as absent rather than
            // as an object with nothing in it.
            seat: segment
                .seat
                .as_ref()
                .filter(|s| !s.is_empty())
                .map(ApiSeat::from),
            cabin: segment.cabin.clone(),
            price: segment.price.as_ref().map(ApiMoney::from),
            num_adults: segment.num_adults,
            num_rooms: segment.num_rooms,
            tickets,
            layover_before: layover_before.as_ref().map(ApiLayover::from),
        }
    }
}

/// A ticket for a booking: a boarding pass, a rail ticket, an event
/// e-ticket. The file itself is at `/api/v1/tickets/:slug`.
///
/// A ticket the booking only links to (Eurostar's barcodes) also has
/// `url`. wayfare fetches those itself, but until it has, `content_type`
/// is absent and `/api/v1/tickets/:slug` is a 404, and a client should
/// fetch `url` directly instead.
#[derive(Debug, Serialize, ToSchema)]
struct ApiTicket {
    slug: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    content_type: Option<String>,
    /// Where a linked ticket comes from.
    #[serde(skip_serializing_if = "Option::is_none")]
    url: Option<String>,
    /// Who the ticket is for, when its sidecar says.
    #[serde(skip_serializing_if = "Option::is_none")]
    under_name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    provider: Option<String>,
}

impl From<&Ticket> for ApiTicket {
    fn from(t: &Ticket) -> Self {
        ApiTicket {
            slug: t.slug.clone(),
            content_type: Some(t.content_type.clone()),
            url: None,
            under_name: t.under_name.clone(),
            provider: t.provider.clone(),
        }
    }
}

/// Serve a ticket's file, as the web UI's `/ticket/:slug` does.
///
/// The slug is looked up against the scan rather than joined onto the
/// tickets directory, so a request can only ever reach a file mailsift
/// actually filed.
#[utoipa::path(
    get,
    path = "/api/v1/tickets/{slug}",
    params(
        ("slug" = String, Path, description = "Ticket slug, from a reservation's `tickets`"),
    ),
    responses(
        (status = 200, description = "The ticket, in its own content type"),
        (status = 404, description = "No such ticket", body = ApiErrorBody),
    ),
    tag = "reservations",
)]
async fn get_ticket(
    State(state): State<Arc<AppState>>,
    AxumPath(slug): AxumPath<String>,
) -> Result<Response, ApiError> {
    if let Some(cached) = state.ticket_image_cache.by_slug(&slug) {
        return Ok(crate::web::linked_ticket_response(&cached)?);
    }
    let scan = crate::store::scan(
        state.reservations_dir.as_deref(),
        state.tickets_dir.as_deref(),
    )?;
    let ticket = scan
        .tickets
        .into_iter()
        .find(|t| t.slug == slug)
        .ok_or_else(|| ApiError(StatusCode::NOT_FOUND, format!("no such ticket: {slug}")))?;
    // A sidecar whose blob has gone is a ticket that isn't there.
    let body = std::fs::read(&ticket.path).map_err(|e| {
        ApiError(
            StatusCode::NOT_FOUND,
            format!("no such ticket: {slug}: {}: {e}", ticket.path.display()),
        )
    })?;
    Ok(([(header::CONTENT_TYPE, ticket.content_type)], body).into_response())
}

/// Every reservation across every trip, optionally narrowed to those
/// overlapping a date range.
///
/// Read through the grouper rather than the trip store so a booking
/// that has only just arrived is listed, and so each entry can say
/// which trip it landed on.
#[utoipa::path(
    get,
    path = "/api/v1/reservations",
    params(Range),
    responses(
        (status = 200, description = "Matching reservations", body = [ApiReservation]),
        (status = 400, description = "Invalid range", body = ApiErrorBody),
    ),
    tag = "reservations",
)]
async fn list_reservations(
    State(state): State<Arc<AppState>>,
    Query(range): Query<Range>,
) -> Result<Json<Vec<ApiReservation>>, ApiError> {
    let range = range.validate()?;
    let (_store, trips) = state.view().await?;
    let mut out: Vec<ApiReservation> = trips
        .iter()
        .flat_map(|trip| {
            trip.all_segments().map(|segment| {
                ApiReservation::new(segment, Some(trip), &state.ticket_image_cache, &state.user)
            })
        })
        .filter(|r| range.overlaps(r.start_date, r.end_date))
        .collect();
    out.sort_by(|a, b| (a.start_date, &a.source, a.kind).cmp(&(b.start_date, &b.source, b.kind)));
    Ok(Json(out))
}

/// What to prefill when turning an unfiled reservation into a trip: the
/// values the grouper would pick for a trip of just this reservation.
#[derive(Debug, Serialize, ToSchema)]
struct ApiSuggestedTrip {
    id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    name: Option<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    destinations: Vec<String>,
}

/// A reservation mailsift filed that no trip has claimed, as the web
/// UI's unfiled page lists it.
#[derive(Debug, Serialize, ToSchema)]
struct ApiUnfiled {
    /// The reservation's source path, which the attach, new-trip and
    /// dismiss requests take.
    source: String,
    /// The dates its segments cover.
    start_date: NaiveDate,
    end_date: NaiveDate,
    /// Its segments, in scan order.
    segments: Vec<ApiReservation>,
    /// Up to 25 trip ids to attach it to, closest in time first.
    suggested_trips: Vec<String>,
    /// Fields for a new trip built around it.
    new_trip: ApiSuggestedTrip,
}

/// A reservation dismissed from the unfiled list.
#[derive(Debug, Serialize, ToSchema)]
struct ApiDismissed {
    source: String,
    /// Empty when the reservation has since left the archive.
    segments: Vec<ApiReservation>,
}

fn segments_of<'a>(
    state: &AppState,
    segments: impl IntoIterator<Item = &'a Segment>,
) -> Vec<ApiReservation> {
    segments
        .into_iter()
        .map(|s| ApiReservation::new(s, None, &state.ticket_image_cache, &state.user))
        .collect()
}

/// Reservations no trip has claimed, latest first. Dismissed ones are
/// left out; they are at `/api/v1/unfiled/dismissed`.
#[utoipa::path(
    get,
    path = "/api/v1/unfiled",
    responses(
        (status = 200, description = "Unfiled reservations", body = [ApiUnfiled]),
    ),
    tag = "unfiled",
)]
async fn list_unfiled(
    State(state): State<Arc<AppState>>,
) -> Result<Json<Vec<ApiUnfiled>>, ApiError> {
    let (store, scan, trips) = state.view_full().await?;
    let out = crate::trip::unfiled(&scan, &trips, &store)
        .iter()
        .map(|item| {
            let suggested = crate::trip::suggested_for(item, &state.grouping.home, &trips);
            ApiUnfiled {
                source: item.source.clone(),
                start_date: item.start().date_naive(),
                end_date: item.end().date_naive(),
                segments: segments_of(&state, &item.segments),
                suggested_trips: crate::trip::suggest_trips_for(item, &trips)
                    .into_iter()
                    .take(25)
                    .map(|t| t.id.clone())
                    .collect(),
                new_trip: ApiSuggestedTrip {
                    id: suggested.id,
                    name: suggested.title,
                    destinations: suggested.destinations,
                },
            }
        })
        .collect();
    Ok(Json(out))
}

/// Reservations dismissed from the unfiled list, by source path.
#[utoipa::path(
    get,
    path = "/api/v1/unfiled/dismissed",
    responses(
        (status = 200, description = "Dismissed reservations", body = [ApiDismissed]),
    ),
    tag = "unfiled",
)]
async fn list_dismissed(
    State(state): State<Arc<AppState>>,
) -> Result<Json<Vec<ApiDismissed>>, ApiError> {
    let (store, scan, _trips) = state.view_full().await?;
    let out = store
        .dismissed()
        .iter()
        .map(|source| ApiDismissed {
            source: source.clone(),
            segments: segments_of(&state, scan.segments().filter(|s| &s.source == source)),
        })
        .collect();
    Ok(Json(out))
}

#[derive(Deserialize, ToSchema)]
struct AttachUnfiledBody {
    reservation: String,
    /// The trip to attach it to.
    trip: String,
}

/// The unfiled reservation `source`, or a 404 naming it.
fn find_unfiled(
    store: &Store,
    scan: &crate::store::Scan,
    trips: &[Trip],
    source: &str,
) -> Result<crate::trip::Unfiled, ApiError> {
    crate::trip::unfiled(scan, trips, store)
        .into_iter()
        .find(|u| u.source == source)
        .ok_or_else(|| {
            ApiError(
                StatusCode::NOT_FOUND,
                format!("no such unfiled reservation: {source}"),
            )
        })
}

/// Move an unfiled reservation onto an existing trip.
#[utoipa::path(
    post,
    path = "/api/v1/unfiled/attach",
    request_body = AttachUnfiledBody,
    responses(
        (status = 204, description = "Reservation attached to the trip"),
        (status = 403, description = "No trips directory configured", body = ApiErrorBody),
        (status = 404, description = "No such unfiled reservation, or no such trip", body = ApiErrorBody),
    ),
    tag = "unfiled",
)]
async fn attach_unfiled(
    State(state): State<Arc<AppState>>,
    Json(body): Json<AttachUnfiledBody>,
) -> Result<StatusCode, ApiError> {
    require_trips(&state)?;
    let (mut store, scan, trips) = state.view_full().await?;
    find_unfiled(&store, &scan, &trips, &body.reservation)?;
    edit::move_reservations(
        &mut store,
        &trips,
        std::slice::from_ref(&body.reservation),
        &body.trip,
    )?;
    Ok(StatusCode::NO_CONTENT)
}

/// A new trip built around an unfiled reservation. Every field but
/// `reservation` is optional: the id defaults to the one in the
/// listing's `new_trip` and the dates to those the reservation covers,
/// and without a name or destinations the trip is named the way an
/// inferred one would be.
#[derive(Deserialize, ToSchema)]
struct UnfiledNewTripBody {
    reservation: String,
    #[serde(default)]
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

/// Turn an unfiled reservation into a trip of its own.
#[utoipa::path(
    post,
    path = "/api/v1/unfiled/new-trip",
    request_body = UnfiledNewTripBody,
    responses(
        (status = 201, description = "Trip created", body = ApiTrip),
        (status = 400, description = "Bad request", body = ApiErrorBody),
        (status = 403, description = "No trips directory configured", body = ApiErrorBody),
        (status = 404, description = "No such unfiled reservation", body = ApiErrorBody),
        (status = 409, description = "A trip with that id already exists", body = ApiErrorBody),
    ),
    tag = "unfiled",
)]
async fn unfiled_new_trip(
    State(state): State<Arc<AppState>>,
    Json(body): Json<UnfiledNewTripBody>,
) -> Result<Response, ApiError> {
    require_trips(&state)?;
    let (mut store, scan, trips) = state.view_full().await?;
    let item = find_unfiled(&store, &scan, &trips, &body.reservation)?;
    let id = match body.id {
        Some(id) => id,
        None => crate::trip::suggested_for(&item, &state.grouping.home, &trips).id,
    };
    let fields = Fields {
        id: Some(&id),
        name: body.name.as_deref(),
        destinations: &body.destinations,
        start: Some(body.start.unwrap_or_else(|| item.start().date_naive())),
        end: Some(body.end.unwrap_or_else(|| item.end().date_naive())),
    };
    edit::create(&mut store, &trips, None, &fields)?;
    state.file_into_new(&mut store, &body.reservation, &id)?;
    let (store, trips) = state.view().await?;
    let trip = store
        .get(&id)
        .ok_or_else(|| anyhow!("trip vanished after create: {id}"))?;
    Ok((
        StatusCode::CREATED,
        Json(ApiTrip::new(trip, &trips, &state.user)),
    )
        .into_response())
}

#[derive(Deserialize, ToSchema)]
struct UnfiledReservationBody {
    reservation: String,
}

/// Take a reservation off the unfiled list, as belonging to no trip.
/// Nothing is deleted, and `/api/v1/unfiled/restore` undoes it.
#[utoipa::path(
    post,
    path = "/api/v1/unfiled/dismiss",
    request_body = UnfiledReservationBody,
    responses(
        (status = 204, description = "Reservation dismissed"),
        (status = 403, description = "No trips directory configured", body = ApiErrorBody),
        (status = 404, description = "No such unfiled reservation", body = ApiErrorBody),
    ),
    tag = "unfiled",
)]
async fn dismiss_unfiled(
    State(state): State<Arc<AppState>>,
    Json(body): Json<UnfiledReservationBody>,
) -> Result<StatusCode, ApiError> {
    require_trips(&state)?;
    let (mut store, scan, trips) = state.view_full().await?;
    find_unfiled(&store, &scan, &trips, &body.reservation)?;
    // Orphaned too, as the web UI does, or the grouper could pull it
    // onto an inferred trip later.
    store.orphan(&body.reservation)?;
    store.dismiss(&body.reservation)?;
    Ok(StatusCode::NO_CONTENT)
}

/// Put a dismissed reservation back on the unfiled list, where the
/// grouper may file it on a trip again.
#[utoipa::path(
    post,
    path = "/api/v1/unfiled/restore",
    request_body = UnfiledReservationBody,
    responses(
        (status = 204, description = "Reservation restored"),
        (status = 403, description = "No trips directory configured", body = ApiErrorBody),
        (status = 404, description = "No such dismissed reservation", body = ApiErrorBody),
    ),
    tag = "unfiled",
)]
async fn restore_dismissed(
    State(state): State<Arc<AppState>>,
    Json(body): Json<UnfiledReservationBody>,
) -> Result<StatusCode, ApiError> {
    let mut store = store_of(&state)?;
    if !store.dismissed().contains(&body.reservation) {
        return Err(ApiError(
            StatusCode::NOT_FOUND,
            format!("no such dismissed reservation: {}", body.reservation),
        ));
    }
    store.undismiss(&body.reservation)?;
    store.unorphan(&body.reservation)?;
    Ok(StatusCode::NO_CONTENT)
}
