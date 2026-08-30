//! End-to-end test of the HTTP surface, driven against a directory
//! laid out the way mailsift files its artifacts.

use std::fs;
use std::path::Path;

use axum::body::Body;
use axum::http::{Request, StatusCode};
use tower::ServiceExt;
use tripmate::trip::Grouping;
use tripmate::web::{AppState, router};

fn write(root: &Path, rel: &str, body: &[u8]) {
    let path = root.join(rel);
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, body).unwrap();
}

/// A return flight to Lisbon with a hotel, a dinner and one boarding
/// pass: the shape mailsift produces for an ordinary trip.
fn fixture(root: &Path) {
    write(
        root,
        "reservations/2026/klm-xk9p2r-2026-05-14.json",
        br#"{"@type":"FlightReservation","reservationNumber":"XK9P2R",
            "underName":{"name":"Jelmer Vernooij"},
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
    write(
        root,
        "tickets/2026/klm-kl1023-2026-05-14.meta.json",
        br#"{"slug":"klm-kl1023-2026-05-14","file":"klm-kl1023-2026-05-14.pdf",
            "contentType":"application/pdf","reservationNumber":"XK9P2R",
            "underName":"Jelmer Vernooij","provider":"KLM"}"#,
    );
    write(
        root,
        "tickets/2026/klm-kl1023-2026-05-14.pdf",
        b"%PDF-1.4 boarding pass",
    );
}

fn app(root: &Path) -> axum::Router {
    app_based(root, "")
}

fn app_based(root: &Path, base_path: &str) -> axum::Router {
    router(AppState {
        reservations_dir: Some(root.join("reservations")),
        tickets_dir: Some(root.join("tickets")),
        grouping: Grouping::default(),
        base_path: base_path.to_string(),
    })
}

async fn get(root: &Path, uri: &str) -> (StatusCode, Vec<u8>, Option<String>) {
    get_with(app(root), uri).await
}

async fn get_with(app: axum::Router, uri: &str) -> (StatusCode, Vec<u8>, Option<String>) {
    let response = app
        .oneshot(Request::builder().uri(uri).body(Body::empty()).unwrap())
        .await
        .unwrap();
    let status = response.status();
    let content_type = response
        .headers()
        .get(axum::http::header::CONTENT_TYPE)
        .map(|v| v.to_str().unwrap().to_string());
    let body = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap()
        .to_vec();
    (status, body, content_type)
}

async fn get_text(root: &Path, uri: &str) -> (StatusCode, String) {
    let (status, body, _) = get(root, uri).await;
    (status, String::from_utf8(body).unwrap())
}

#[tokio::test]
async fn index_lists_the_trip() {
    let tmp = tempfile::tempdir().unwrap();
    fixture(tmp.path());

    let (status, body) = get_text(tmp.path(), "/").await;
    assert_eq!(status, StatusCode::OK);
    assert!(body.contains("Trip to Lisbon"), "{body}");
    assert!(body.contains("14 - 17 May 2026"), "{body}");
    assert!(body.contains("3 nights"), "{body}");
    assert!(body.contains("/trip/2026-05-14-lisbon"), "{body}");
}

#[tokio::test]
async fn trip_page_shows_every_segment_on_its_day() {
    let tmp = tempfile::tempdir().unwrap();
    fixture(tmp.path());

    let (status, body) = get_text(tmp.path(), "/trip/2026-05-14-lisbon").await;
    assert_eq!(status, StatusCode::OK);
    assert!(body.contains("Thursday 14 May 2026"), "{body}");
    assert!(body.contains("Sunday 17 May 2026"), "{body}");
    assert!(body.contains("KL1023: AMS to LIS"), "{body}");
    assert!(body.contains("KL1698: LIS to AMS"), "{body}");
    assert!(body.contains("Stay at Hotel Alegria"), "{body}");
    assert!(body.contains("Rua Garrett 12, Lisbon"), "{body}");
    assert!(body.contains("XK9P2R"), "{body}");
}

/// The boarding pass names the outbound flight, so it belongs to that
/// leg alone even though both legs share the booking reference.
#[tokio::test]
async fn the_boarding_pass_appears_once() {
    let tmp = tempfile::tempdir().unwrap();
    fixture(tmp.path());

    let (_, body) = get_text(tmp.path(), "/trip/2026-05-14-lisbon").await;
    assert_eq!(
        body.matches("/ticket/klm-kl1023-2026-05-14").count(),
        1,
        "{body}"
    );
}

#[tokio::test]
async fn ticket_route_serves_the_blob() {
    let tmp = tempfile::tempdir().unwrap();
    fixture(tmp.path());

    let (status, body, content_type) = get(tmp.path(), "/ticket/klm-kl1023-2026-05-14").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body, b"%PDF-1.4 boarding pass");
    assert_eq!(content_type.as_deref(), Some("application/pdf"));
}

#[tokio::test]
async fn unknown_routes_are_not_found() {
    let tmp = tempfile::tempdir().unwrap();
    fixture(tmp.path());

    let (status, _) = get_text(tmp.path(), "/trip/nope").await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let (status, _) = get_text(tmp.path(), "/ticket/nope").await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

/// A ticket must be reachable only through a slug the scan knows, so
/// a traversal in the URL can't name a file elsewhere on disk.
#[tokio::test]
async fn the_ticket_route_does_not_serve_arbitrary_files() {
    let tmp = tempfile::tempdir().unwrap();
    fixture(tmp.path());
    fs::write(tmp.path().join("secret"), b"private").unwrap();

    let (status, _) = get_text(tmp.path(), "/ticket/..%2f..%2fsecret").await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn an_empty_archive_renders_a_hint() {
    let tmp = tempfile::tempdir().unwrap();
    let (status, body) = get_text(tmp.path(), "/").await;
    assert_eq!(status, StatusCode::OK);
    assert!(body.contains("Nothing here yet"), "{body}");
}

/// Text from an extractor reaches the page as data, never as markup.
#[tokio::test]
async fn venue_names_are_escaped() {
    let tmp = tempfile::tempdir().unwrap();
    fixture(tmp.path());
    write(
        tmp.path(),
        "reservations/2026/evil.json",
        br#"{"@type":"EventReservation","reservationNumber":"E1",
            "reservationFor":{"name":"<script>alert(1)</script>",
              "startDate":"2026-05-15T20:00:00"}}"#,
    );

    let (_, body) = get_text(tmp.path(), "/trip/2026-05-14-lisbon").await;
    assert!(!body.contains("<script>alert(1)</script>"), "{body}");
    assert!(
        body.contains("&lt;script&gt;alert(1)&lt;/script&gt;"),
        "{body}"
    );
}

/// Check-in and check-out arrive as bare dates, so the timeline must
/// not print an invented "00:00" against the stay.
#[tokio::test]
async fn a_date_only_stay_shows_no_invented_time() {
    let tmp = tempfile::tempdir().unwrap();
    fixture(tmp.path());

    let (_, body) = get_text(tmp.path(), "/trip/2026-05-14-lisbon").await;
    assert!(body.contains("all day - 17 May"), "{body}");
    assert!(!body.contains("00:00"), "{body}");
}

/// Behind `location /tripmate/`, nginx strips the prefix before
/// forwarding, so every generated link has to re-add it or the
/// browser navigates out of the mount point.
#[tokio::test]
async fn links_carry_the_base_path() {
    let tmp = tempfile::tempdir().unwrap();
    fixture(tmp.path());

    let (status, body, _) = get_with(app_based(tmp.path(), "/tripmate"), "/").await;
    assert_eq!(status, StatusCode::OK);
    let body = String::from_utf8(body).unwrap();
    assert!(
        body.contains(r#"href="/tripmate/trip/2026-05-14-lisbon""#),
        "{body}"
    );

    let (status, body, _) = get_with(
        app_based(tmp.path(), "/tripmate"),
        "/trip/2026-05-14-lisbon",
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let body = String::from_utf8(body).unwrap();
    assert!(body.contains(r#"href="/tripmate/""#), "{body}");
    assert!(
        body.contains(r#"href="/tripmate/ticket/klm-kl1023-2026-05-14""#),
        "{body}"
    );
}

/// Served at the root, links stay unprefixed.
#[tokio::test]
async fn links_are_bare_without_a_base_path() {
    let tmp = tempfile::tempdir().unwrap();
    fixture(tmp.path());

    let (_, body) = get_text(tmp.path(), "/").await;
    assert!(body.contains(r#"href="/trip/2026-05-14-lisbon""#), "{body}");
}
