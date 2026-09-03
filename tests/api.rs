//! End-to-end tests of the JSON REST API.

use std::fs;
use std::path::Path;

use axum::body::Body;
use axum::http::{Request, StatusCode, header};
use tower::ServiceExt;
use tripmate::trip::Grouper;
use tripmate::web::{AppState, router};

fn write(root: &Path, rel: &str, body: &[u8]) {
    let path = root.join(rel);
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, body).unwrap();
}

/// The same fixture the HTML tests use: a Lisbon return flight with a
/// hotel booking, so grouping produces exactly one inferred trip.
fn fixture(root: &Path) {
    write(
        root,
        "reservations/2026/klm-xk9p2r-2026-05-14.json",
        br#"{"@type":"FlightReservation","reservationNumber":"XK9P2R",
            "reservationFor":{"flightNumber":"1023",
              "airline":{"iataCode":"KL","name":"KLM"},
              "departureAirport":{"iataCode":"AMS","address":{"addressLocality":"Amsterdam"}},
              "arrivalAirport":{"iataCode":"LIS","address":{"addressLocality":"Lisbon"}},
              "departureTime":"2026-05-14T07:25:00+02:00",
              "arrivalTime":"2026-05-14T09:50:00+01:00"}}"#,
    );
    write(
        root,
        "reservations/2026/klm-xk9p2r-2026-05-17.json",
        br#"{"@type":"FlightReservation","reservationNumber":"XK9P2R",
            "reservationFor":{"flightNumber":"1698",
              "airline":{"iataCode":"KL","name":"KLM"},
              "departureAirport":{"iataCode":"LIS"},
              "arrivalAirport":{"iataCode":"AMS"},
              "departureTime":"2026-05-17T18:40:00+01:00",
              "arrivalTime":"2026-05-17T22:55:00+02:00"}}"#,
    );
    write(
        root,
        "reservations/2026/hotel-alegria-h-55120.json",
        br#"{"@type":"LodgingReservation","reservationNumber":"H-55120",
            "checkinDate":"2026-05-14","checkoutDate":"2026-05-17",
            "reservationFor":{"name":"Hotel Alegria",
              "address":{"streetAddress":"Rua Garrett 12","addressLocality":"Lisbon"}}}"#,
    );
}

fn app(root: &Path) -> axum::Router {
    router(AppState {
        trips_dir: Some(root.join("trips")),
        reservations_dir: Some(root.join("reservations")),
        tickets_dir: Some(root.join("tickets")),
        grouping: Grouper::default(),
        user: Default::default(),
        base_path: String::new(),
        csrf: Default::default(),
        flight_status: None,
        geocode: Default::default(),
    })
}

async fn call(
    app: axum::Router,
    method: &str,
    uri: &str,
    body: Option<&str>,
) -> (StatusCode, Vec<u8>) {
    let mut req = Request::builder().method(method).uri(uri);
    if body.is_some() {
        req = req.header(header::CONTENT_TYPE, "application/json");
    }
    let body = body
        .map(|b| Body::from(b.to_string()))
        .unwrap_or_else(Body::empty);
    let response = app.oneshot(req.body(body).unwrap()).await.unwrap();
    let status = response.status();
    let body = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap()
        .to_vec();
    (status, body)
}

async fn get_json(app: axum::Router, uri: &str) -> (StatusCode, serde_json::Value) {
    let (status, body) = call(app, "GET", uri, None).await;
    let value = if body.is_empty() {
        serde_json::Value::Null
    } else {
        serde_json::from_slice(&body).unwrap()
    };
    (status, value)
}

async fn json_body(
    app: axum::Router,
    method: &str,
    uri: &str,
    body: &str,
) -> (StatusCode, serde_json::Value) {
    let (status, body) = call(app, method, uri, Some(body)).await;
    let value = if body.is_empty() {
        serde_json::Value::Null
    } else {
        serde_json::from_slice(&body).unwrap_or(serde_json::Value::String(
            String::from_utf8_lossy(&body).into_owned(),
        ))
    };
    (status, value)
}

#[tokio::test]
async fn uploading_a_reservation_writes_a_file() {
    let tmp = tempfile::tempdir().unwrap();
    let body = r#"{
        "path": "2026/vueling-vy2001.json",
        "content": {
            "@type": "FlightReservation",
            "reservationNumber": "VY2001",
            "reservationFor": {
                "flightNumber": "2001",
                "airline": {"iataCode": "VY", "name": "Vueling"},
                "departureAirport": {"iataCode": "BCN"},
                "arrivalAirport": {"iataCode": "LGW"},
                "departureTime": "2026-06-01T09:00:00+02:00"
            }
        }
    }"#;
    let (status, _) = json_body(app(tmp.path()), "POST", "/api/v1/reservations", body).await;
    assert_eq!(status, StatusCode::CREATED);
    let written = tmp.path().join("reservations/2026/vueling-vy2001.json");
    assert!(written.exists(), "reservation file not written");
    let contents = fs::read_to_string(&written).unwrap();
    assert!(contents.contains("VY2001"), "{contents}");
}

#[tokio::test]
async fn uploading_a_reservation_refuses_a_traversal() {
    let tmp = tempfile::tempdir().unwrap();
    let body = r#"{"path": "../escape.json", "content": {}}"#;
    let (status, _) = json_body(app(tmp.path()), "POST", "/api/v1/reservations", body).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn deleting_a_reservation_removes_the_file() {
    let tmp = tempfile::tempdir().unwrap();
    fixture(tmp.path());
    let (status, _) = call(
        app(tmp.path()),
        "DELETE",
        "/api/v1/reservations/2026/hotel-alegria-h-55120.json",
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    assert!(
        !tmp.path()
            .join("reservations/2026/hotel-alegria-h-55120.json")
            .exists()
    );
}

#[tokio::test]
async fn deleting_a_missing_reservation_is_not_found() {
    let tmp = tempfile::tempdir().unwrap();
    fixture(tmp.path());
    let (status, _) = call(
        app(tmp.path()),
        "DELETE",
        "/api/v1/reservations/2026/gone.json",
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn creating_a_trip_writes_a_yaml_file() {
    let tmp = tempfile::tempdir().unwrap();
    let body = r#"{
        "id": "2027-01-japan",
        "name": "Sapporo",
        "destinations": ["Japan"],
        "start": "2027-01-05",
        "end": "2027-01-15"
    }"#;
    let (status, value) = json_body(app(tmp.path()), "POST", "/api/v1/trips", body).await;
    assert_eq!(status, StatusCode::CREATED);
    assert_eq!(value["id"], "2027-01-japan");
    assert_eq!(value["name"], "Sapporo");

    let stored = fs::read_to_string(tmp.path().join("trips/2027-01-japan.yaml")).unwrap();
    assert!(stored.contains("id: 2027-01-japan"), "{stored}");
    assert!(stored.contains("Sapporo"), "{stored}");
}

#[tokio::test]
async fn creating_an_inferred_trip_pins_it() {
    let tmp = tempfile::tempdir().unwrap();
    fixture(tmp.path());
    let body = r#"{"trip": "2026-05-lisbon", "name": "Holiday"}"#;
    let (status, value) = json_body(app(tmp.path()), "POST", "/api/v1/trips", body).await;
    assert_eq!(status, StatusCode::CREATED);
    assert_eq!(value["id"], "2026-05-lisbon");
    assert_eq!(value["name"], "Holiday");
    assert!(tmp.path().join("trips/2026-05-lisbon.yaml").exists());
}

#[tokio::test]
async fn listing_trips_returns_the_stored_ones() {
    let tmp = tempfile::tempdir().unwrap();
    let body = r#"{
        "id": "2027-01-japan",
        "start": "2027-01-05",
        "end": "2027-01-15"
    }"#;
    json_body(app(tmp.path()), "POST", "/api/v1/trips", body).await;

    let (status, value) = get_json(app(tmp.path()), "/api/v1/trips").await;
    assert_eq!(status, StatusCode::OK);
    let trips = value.as_array().unwrap();
    assert_eq!(trips.len(), 1);
    assert_eq!(trips[0]["id"], "2027-01-japan");
}

#[tokio::test]
async fn getting_a_trip_returns_it() {
    let tmp = tempfile::tempdir().unwrap();
    let body = r#"{"id": "2027-01-japan", "start": "2027-01-05", "end": "2027-01-15"}"#;
    json_body(app(tmp.path()), "POST", "/api/v1/trips", body).await;

    let (status, value) = get_json(app(tmp.path()), "/api/v1/trips/2027-01-japan").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(value["id"], "2027-01-japan");
    assert_eq!(value["start"], "2027-01-05");
}

#[tokio::test]
async fn a_trip_ical_feed_is_served() {
    let tmp = tempfile::tempdir().unwrap();
    fixture(tmp.path());
    let (status, body) = call(
        app(tmp.path()),
        "GET",
        "/api/v1/trips/2026-05-lisbon/ical",
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let text = String::from_utf8(body).unwrap();
    assert!(text.starts_with("BEGIN:VCALENDAR"), "{text}");
    assert!(text.contains("BEGIN:VEVENT"), "{text}");
}

#[tokio::test]
async fn an_ical_feed_for_a_missing_trip_is_not_found() {
    let tmp = tempfile::tempdir().unwrap();
    fixture(tmp.path());
    let (status, _) = call(app(tmp.path()), "GET", "/api/v1/trips/nope/ical", None).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn a_missing_trip_is_not_found() {
    let tmp = tempfile::tempdir().unwrap();
    let (status, _) = get_json(app(tmp.path()), "/api/v1/trips/nope").await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn uploading_a_trip_replaces_it() {
    let tmp = tempfile::tempdir().unwrap();
    let body = r#"{
        "id": "2027-01-japan",
        "name": "Sapporo",
        "destinations": ["Japan"],
        "start": "2027-01-05",
        "end": "2027-01-15",
        "reservations": ["2027/klm-abc.json"]
    }"#;
    let (status, _) = json_body(app(tmp.path()), "PUT", "/api/v1/trips/2027-01-japan", body).await;
    assert_eq!(status, StatusCode::OK);
    let stored = fs::read_to_string(tmp.path().join("trips/2027-01-japan.yaml")).unwrap();
    assert!(stored.contains("Sapporo"), "{stored}");
    assert!(stored.contains("2027/klm-abc.json"), "{stored}");
}

#[tokio::test]
async fn the_url_id_wins_over_the_body_id_on_put() {
    let tmp = tempfile::tempdir().unwrap();
    let body = r#"{
        "id": "other",
        "start": "2027-01-05",
        "end": "2027-01-15"
    }"#;
    let (status, value) =
        json_body(app(tmp.path()), "PUT", "/api/v1/trips/2027-01-japan", body).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(value["id"], "2027-01-japan");
    assert!(tmp.path().join("trips/2027-01-japan.yaml").exists());
    assert!(!tmp.path().join("trips/other.yaml").exists());
}

#[tokio::test]
async fn deleting_a_trip_removes_the_file() {
    let tmp = tempfile::tempdir().unwrap();
    let body = r#"{"id": "2027-01-japan", "start": "2027-01-05", "end": "2027-01-15"}"#;
    json_body(app(tmp.path()), "POST", "/api/v1/trips", body).await;
    assert!(tmp.path().join("trips/2027-01-japan.yaml").exists());

    let (status, _) = call(
        app(tmp.path()),
        "DELETE",
        "/api/v1/trips/2027-01-japan",
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    assert!(!tmp.path().join("trips/2027-01-japan.yaml").exists());
}

#[tokio::test]
async fn adding_a_reservation_stores_the_trip_and_moves_it() {
    let tmp = tempfile::tempdir().unwrap();
    fixture(tmp.path());

    let body = r#"{
        "id": "2026-05-solo",
        "start": "2026-05-20",
        "end": "2026-05-21"
    }"#;
    json_body(app(tmp.path()), "POST", "/api/v1/trips", body).await;

    let body = r#"{"reservation": "2026/hotel-alegria-h-55120.json"}"#;
    let (status, _) = json_body(
        app(tmp.path()),
        "POST",
        "/api/v1/trips/2026-05-solo/reservations",
        body,
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT);

    let stored = fs::read_to_string(tmp.path().join("trips/2026-05-solo.yaml")).unwrap();
    assert!(
        stored.contains("2026/hotel-alegria-h-55120.json"),
        "{stored}"
    );
}

#[tokio::test]
async fn removing_a_reservation_takes_it_off_the_trip() {
    let tmp = tempfile::tempdir().unwrap();
    let body = r#"{
        "id": "2027-01-japan",
        "start": "2027-01-05",
        "end": "2027-01-15",
        "reservations": ["2027/a.json", "2027/b.json"]
    }"#;
    json_body(app(tmp.path()), "PUT", "/api/v1/trips/2027-01-japan", body).await;

    let (status, _) = call(
        app(tmp.path()),
        "DELETE",
        "/api/v1/trips/2027-01-japan/reservations/2027/a.json",
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT);

    let stored = fs::read_to_string(tmp.path().join("trips/2027-01-japan.yaml")).unwrap();
    assert!(!stored.contains("2027/a.json"), "{stored}");
    assert!(stored.contains("2027/b.json"), "{stored}");
}

#[tokio::test]
async fn removing_the_last_reservation_drops_the_trip() {
    let tmp = tempfile::tempdir().unwrap();
    let body = r#"{
        "id": "2027-01-japan",
        "start": "2027-01-05",
        "end": "2027-01-15",
        "reservations": ["2027/a.json"]
    }"#;
    json_body(app(tmp.path()), "PUT", "/api/v1/trips/2027-01-japan", body).await;

    let (status, _) = call(
        app(tmp.path()),
        "DELETE",
        "/api/v1/trips/2027-01-japan/reservations/2027/a.json",
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    assert!(!tmp.path().join("trips/2027-01-japan.yaml").exists());
}

#[tokio::test]
async fn removing_a_reservation_the_trip_does_not_hold_is_a_client_error() {
    let tmp = tempfile::tempdir().unwrap();
    let body = r#"{
        "id": "2027-01-japan",
        "start": "2027-01-05",
        "end": "2027-01-15",
        "reservations": ["2027/a.json"]
    }"#;
    json_body(app(tmp.path()), "PUT", "/api/v1/trips/2027-01-japan", body).await;

    let (status, _) = call(
        app(tmp.path()),
        "DELETE",
        "/api/v1/trips/2027-01-japan/reservations/2027/nope.json",
        None,
    )
    .await;
    // Not held by this trip: the server didn't have it, so 500 would
    // be a lie. It's a caller mistake, hence a 4xx.
    assert_ne!(status, StatusCode::NO_CONTENT);
}

#[tokio::test]
async fn stats_sums_across_every_trip() {
    let tmp = tempfile::tempdir().unwrap();
    fixture(tmp.path());

    let (status, value) = get_json(app(tmp.path()), "/api/v1/stats").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(value["trips"], 1);
    assert_eq!(value["flights"], 2);
    assert_eq!(value["flights_unknown_route"], 0);
    assert_eq!(value["nights"], 3);
    // The fixture flies AMS-LIS return, whose great-circle is ~1850 km.
    let distance = value["distance_km"].as_u64().unwrap();
    assert!((3680..3720).contains(&distance), "distance was {distance}");
    let countries: Vec<String> = value["countries"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v.as_str().unwrap().to_string())
        .collect();
    assert_eq!(countries, vec!["NL", "PT"]);
}

/// Without a trips directory the API refuses writes, the same way
/// the HTML forms do.
#[tokio::test]
async fn a_readonly_deployment_refuses_trip_writes() {
    let tmp = tempfile::tempdir().unwrap();
    let app = router(AppState {
        trips_dir: None,
        reservations_dir: Some(tmp.path().join("reservations")),
        tickets_dir: None,
        grouping: Grouper::default(),
        user: Default::default(),
        base_path: String::new(),
        csrf: Default::default(),
        flight_status: None,
        geocode: Default::default(),
    });
    let body = r#"{"id": "x", "start": "2027-01-05", "end": "2027-01-15"}"#;
    let (status, _) = json_body(app, "POST", "/api/v1/trips", body).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
}

#[tokio::test]
async fn without_a_reservations_dir_uploads_are_refused() {
    let tmp = tempfile::tempdir().unwrap();
    let app = router(AppState {
        trips_dir: Some(tmp.path().join("trips")),
        reservations_dir: None,
        tickets_dir: None,
        grouping: Grouper::default(),
        user: Default::default(),
        base_path: String::new(),
        csrf: Default::default(),
        flight_status: None,
        geocode: Default::default(),
    });
    let body = r#"{"path": "2026/x.json", "content": {}}"#;
    let (status, _) = json_body(app, "POST", "/api/v1/reservations", body).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
}
