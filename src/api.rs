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
//! Errors are returned as `{ "error": "..." }` with a matching status.

use std::path::{Component, Path, PathBuf};
use std::sync::Arc;

use anyhow::{Context, Result, bail};
use axum::Json;
use axum::Router;
use axum::extract::{Path as AxumPath, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::{delete, get, post};
use chrono::NaiveDate;
use serde::{Deserialize, Serialize};

use crate::edit::{self, Fields};
use crate::trips::StoredTrip;
use crate::web::AppState;

pub fn routes() -> Router<Arc<AppState>> {
    Router::new()
        .route("/api/v1/reservations", post(upload_reservation))
        .route("/api/v1/reservations/*path", delete(delete_reservation))
        .route("/api/v1/trips", get(list_trips).post(create_trip))
        .route(
            "/api/v1/trips/:id",
            get(get_trip).put(put_trip).delete(delete_trip_route),
        )
        .route(
            "/api/v1/trips/:id/reservations",
            post(add_reservation_to_trip),
        )
        .route(
            "/api/v1/trips/:id/reservations/*reservation",
            delete(remove_reservation_from_trip),
        )
}

/// A request or server failure rendered as JSON.
struct ApiError(StatusCode, String);

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        let body = Json(serde_json::json!({ "error": self.1 }));
        (self.0, body).into_response()
    }
}

impl From<anyhow::Error> for ApiError {
    fn from(e: anyhow::Error) -> Self {
        let message = format!("{e:#}");
        let status = if message.contains("no such trip") || message.contains("no such reservation")
        {
            StatusCode::NOT_FOUND
        } else {
            StatusCode::INTERNAL_SERVER_ERROR
        };
        ApiError(status, message)
    }
}

fn bad_request(msg: impl Into<String>) -> ApiError {
    ApiError(StatusCode::BAD_REQUEST, msg.into())
}

fn require_reservations(state: &AppState) -> Result<&Path, ApiError> {
    state.reservations_dir.as_deref().ok_or_else(|| {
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

/// A path a caller named for a reservation, checked to stay inside
/// the reservations directory.
///
/// Reservations are stored as `<year>/<name>.json`; anything else
/// would live outside the layout mailsift uses and outside what the
/// store references. `..`, absolute paths and Windows-style prefixes
/// are refused rather than resolved.
fn safe_reservation_path(rel: &str) -> Result<PathBuf, ApiError> {
    let path = Path::new(rel);
    let mut out = PathBuf::new();
    for component in path.components() {
        match component {
            Component::Normal(part) => out.push(part),
            _ => return Err(bad_request(format!("bad reservation path: {rel:?}"))),
        }
    }
    if out.as_os_str().is_empty() {
        return Err(bad_request("empty reservation path"));
    }
    if path.extension().and_then(|e| e.to_str()) != Some("json") {
        return Err(bad_request(format!(
            "reservation path must end in .json: {rel:?}"
        )));
    }
    Ok(out)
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
    let dir = require_reservations(&state)?;
    let rel = safe_reservation_path(&body.path)?;
    let full = dir.join(&rel);

    let parent = full
        .parent()
        .ok_or_else(|| bad_request(format!("no parent directory for {:?}", body.path)))?;
    std::fs::create_dir_all(parent).with_context(|| format!("creating {}", parent.display()))?;

    let serialised = serde_json::to_vec_pretty(&body.content).context("serialising reservation")?;
    write_atomic(&full, &serialised)?;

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
    let dir = require_reservations(&state)?;
    let rel = safe_reservation_path(&path)?;
    let full = dir.join(&rel);

    match std::fs::remove_file(&full) {
        Ok(()) => Ok(StatusCode::NO_CONTENT),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Err(ApiError(
            StatusCode::NOT_FOUND,
            format!("no such reservation: {path}"),
        )),
        Err(e) => Err(ApiError(
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("removing {}: {e}", full.display()),
        )),
    }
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

async fn list_trips(State(state): State<Arc<AppState>>) -> Result<Json<Vec<ApiTrip>>, ApiError> {
    require_trips(&state)?;
    let store = state.store_for_api()?;
    let out: Vec<ApiTrip> = store.trips().iter().map(ApiTrip::from).collect();
    Ok(Json(out))
}

async fn get_trip(
    State(state): State<Arc<AppState>>,
    AxumPath(id): AxumPath<String>,
) -> Result<Json<ApiTrip>, ApiError> {
    require_trips(&state)?;
    let store = state.store_for_api()?;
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
    let (mut store, trips) = state.view_for_api()?;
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
        .ok_or_else(|| anyhow::anyhow!("trip vanished after create: {id}"))
        .map_err(ApiError::from)?;
    Ok((StatusCode::CREATED, Json(ApiTrip::from(trip))).into_response())
}

/// Upload a trip verbatim. The id in the URL wins over one in the
/// body, so a caller can't quietly write to a different trip than the
/// one it thinks it is addressing.
async fn put_trip(
    State(state): State<Arc<AppState>>,
    AxumPath(id): AxumPath<String>,
    Json(mut body): Json<ApiTrip>,
) -> Result<Json<ApiTrip>, ApiError> {
    require_trips(&state)?;
    body.id = id;
    let mut store = state.store_for_api()?;
    let stored = StoredTrip {
        id: body.id.clone(),
        name: body.name.clone(),
        destinations: body.destinations.clone(),
        start: body.start,
        end: body.end,
        reservations: body.reservations.clone(),
        pinned: Default::default(),
    };
    store.save(stored)?;
    let saved = store
        .get(&body.id)
        .ok_or_else(|| anyhow::anyhow!("trip vanished after save: {}", body.id))
        .map_err(ApiError::from)?;
    Ok(Json(ApiTrip::from(saved)))
}

async fn delete_trip_route(
    State(state): State<Arc<AppState>>,
    AxumPath(id): AxumPath<String>,
) -> Result<StatusCode, ApiError> {
    require_trips(&state)?;
    let mut store = state.store_for_api()?;
    edit::delete(&mut store, &id)?;
    Ok(StatusCode::NO_CONTENT)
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
    let (mut store, trips) = state.view_for_api()?;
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
    require_trips(&state)?;
    let mut store = state.store_for_api()?;
    remove(&mut store, &id, &reservation)?;
    Ok(StatusCode::NO_CONTENT)
}

/// Take a reservation off a stored trip, dropping the trip when it
/// has nothing left. Mirrors what [`edit::move_reservations`] does to
/// a source trip, without needing a destination.
fn remove(store: &mut crate::trips::Store, id: &str, reservation: &str) -> Result<()> {
    let mut trip = store
        .get(id)
        .cloned()
        .with_context(|| format!("no such trip: {id}"))?;
    let before = trip.reservations.len();
    trip.reservations.retain(|r| r != reservation);
    if trip.reservations.len() == before {
        bail!("trip {id} does not hold reservation {reservation}");
    }
    match trip.reservations.is_empty() {
        true => store.delete(id),
        false => store.save(trip),
    }
}

/// Atomic file write, so an interrupted upload can't leave a
/// half-written file behind. Same shape as [`crate::trips`] uses.
fn write_atomic(path: &Path, body: &[u8]) -> Result<()> {
    let parent = path
        .parent()
        .with_context(|| format!("{} has no parent directory", path.display()))?;
    std::fs::create_dir_all(parent).with_context(|| format!("creating {}", parent.display()))?;
    let tmp = parent.join(format!(
        ".{}.tmp",
        path.file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("upload")
    ));
    std::fs::write(&tmp, body).with_context(|| format!("writing {}", tmp.display()))?;
    std::fs::rename(&tmp, path).with_context(|| format!("renaming into {}", path.display()))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn safe_paths_stay_inside() {
        assert!(safe_reservation_path("2026/klm-abc.json").is_ok());
        assert!(safe_reservation_path("../etc/passwd.json").is_err());
        assert!(safe_reservation_path("/etc/passwd.json").is_err());
        assert!(safe_reservation_path("2026/../../etc/passwd.json").is_err());
        assert!(safe_reservation_path("").is_err());
        assert!(safe_reservation_path("2026/no-extension").is_err());
        assert!(safe_reservation_path("2026/wrong.yaml").is_err());
    }
}
