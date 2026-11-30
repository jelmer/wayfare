//! End-to-end tests of the JSON REST API.

use std::fs;
use std::path::Path;

use axum::body::Body;
use axum::http::{Request, StatusCode, header};
use tower::ServiceExt;
use wayfare::trip::Grouper;
use wayfare::web::{AppState, router};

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
    router(state(root))
}

fn state(root: &Path) -> AppState {
    AppState {
        trips_dir: Some(root.join("trips")),
        reservations_dir: Some(root.join("reservations")),
        tickets_dir: Some(root.join("tickets")),
        grouping: Grouper::default(),
        user: Default::default(),
        base_path: String::new(),
        csrf: Default::default(),
        flight_status: None,
        geocode: Default::default(),
        ticket_image_cache: Default::default(),
    }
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

/// Creating an empty trip under the id of one already stored must not
/// replace it and lose the bookings filed on it.
#[tokio::test]
async fn creating_a_trip_under_a_taken_id_is_refused() {
    let tmp = tempfile::tempdir().unwrap();
    fixture(tmp.path());
    let (_, value) = get_json(app(tmp.path()), "/api/v1/trips/2026-05-lisbon").await;
    assert_eq!(value["reservations"].as_array().unwrap().len(), 3);

    let body = r#"{"id": "2026-05-lisbon", "start": "2027-01-05", "end": "2027-01-15"}"#;
    let (status, value) = json_body(app(tmp.path()), "POST", "/api/v1/trips", body).await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(value["error"], "trip 2026-05-lisbon already exists");

    let (_, value) = get_json(app(tmp.path()), "/api/v1/trips/2026-05-lisbon").await;
    assert_eq!(value["reservations"].as_array().unwrap().len(), 3);
    assert_eq!(value["start"], "2026-05-14");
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
async fn a_trip_map_lists_its_stops_in_order() {
    let tmp = tempfile::tempdir().unwrap();
    fixture(tmp.path());
    let (status, value) = get_json(app(tmp.path()), "/api/v1/trips/2026-05-lisbon/map").await;
    assert_eq!(status, StatusCode::OK);
    // Airports resolve from the bundled list. The hotel carries no
    // coordinates and there is no geocode cache, so it is left out,
    // and the two visits to LIS collapse into one stop.
    let labels: Vec<&str> = value["stops"]
        .as_array()
        .unwrap()
        .iter()
        .map(|s| s["label"].as_str().unwrap())
        .collect();
    assert_eq!(labels, vec!["AMS", "LIS", "AMS"]);
    let lisbon = &value["stops"][1];
    assert!(
        (lisbon["lat"].as_f64().unwrap() - 38.78).abs() < 0.1,
        "{lisbon}"
    );
    assert!(
        (lisbon["lon"].as_f64().unwrap() + 9.13).abs() < 0.1,
        "{lisbon}"
    );
}

#[tokio::test]
async fn a_map_for_a_missing_trip_is_not_found() {
    let tmp = tempfile::tempdir().unwrap();
    fixture(tmp.path());
    let (status, _) = get_json(app(tmp.path()), "/api/v1/trips/nope/map").await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

/// A boarding pass for the outbound KLM flight in [`fixture`].
fn boarding_pass(root: &Path) {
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

#[tokio::test]
async fn reservations_list_the_tickets_of_their_leg() {
    let tmp = tempfile::tempdir().unwrap();
    fixture(tmp.path());
    boarding_pass(tmp.path());

    let (status, value) = get_json(app(tmp.path()), "/api/v1/reservations").await;
    assert_eq!(status, StatusCode::OK);
    let tickets: Vec<(&str, &serde_json::Value)> = value
        .as_array()
        .unwrap()
        .iter()
        .map(|r| (r["source"].as_str().unwrap(), &r["tickets"]))
        .collect();
    // The slug names the outbound flight, so the return leg of the
    // same booking doesn't get it.
    assert_eq!(
        tickets,
        vec![
            ("2026/hotel-alegria-h-55120.json", &serde_json::Value::Null),
            (
                "2026/klm-xk9p2r-2026-05-14.json",
                &serde_json::json!([{
                    "slug": "klm-kl1023-2026-05-14",
                    "content_type": "application/pdf",
                    "under_name": "Jelmer Vernooij",
                    "provider": "KLM",
                }])
            ),
            ("2026/klm-xk9p2r-2026-05-17.json", &serde_json::Value::Null),
        ]
    );
}

#[tokio::test]
async fn reservations_give_the_exact_moment_when_zoned() {
    let tmp = tempfile::tempdir().unwrap();
    fixture(tmp.path());
    write(
        tmp.path(),
        "reservations/2026/tram.json",
        br#"{"@type":"TrainReservation","reservationNumber":"T1",
            "reservationFor":{"trainNumber":"28",
              "departureStation":{"name":"Martim Moniz"},
              "arrivalStation":{"name":"Prazeres"},
              "departureTime":"2026-05-15T10:00:00",
              "arrivalTime":"2026-05-15T10:40:00"}}"#,
    );

    let (status, value) = get_json(app(tmp.path()), "/api/v1/reservations").await;
    assert_eq!(status, StatusCode::OK);
    let times: Vec<_> = value
        .as_array()
        .unwrap()
        .iter()
        .map(|r| {
            (
                r["source"].as_str().unwrap(),
                r["start"].clone(),
                r["end"].clone(),
                r["start_at"].clone(),
                r["end_at"].clone(),
            )
        })
        .collect();
    let null = serde_json::Value::Null;
    let json = |s: &str| serde_json::Value::from(s);
    assert_eq!(
        times,
        vec![
            (
                "2026/hotel-alegria-h-55120.json",
                json("2026-05-14"),
                json("2026-05-17"),
                null.clone(),
                null.clone(),
            ),
            (
                "2026/klm-xk9p2r-2026-05-14.json",
                json("2026-05-14 07:25"),
                json("2026-05-14 09:50"),
                json("2026-05-14T07:25:00+02:00"),
                json("2026-05-14T09:50:00+01:00"),
            ),
            (
                "2026/tram.json",
                json("2026-05-15 10:00"),
                json("2026-05-15 10:40"),
                null.clone(),
                null.clone(),
            ),
            (
                "2026/klm-xk9p2r-2026-05-17.json",
                json("2026-05-17 18:40"),
                json("2026-05-17 22:55"),
                json("2026-05-17T18:40:00+01:00"),
                json("2026-05-17T22:55:00+02:00"),
            ),
        ]
    );
}

#[tokio::test]
async fn reservations_carry_their_online_checkin() {
    let tmp = tempfile::tempdir().unwrap();
    fixture(tmp.path());
    write(
        tmp.path(),
        "reservations/2026/tap-ab12cd.json",
        br#"[{"@type":"FlightReservation","reservationNumber":"AB12CD",
              "checkinUrl":"https://www.flytap.com/check-in",
              "potentialAction":{"@type":"ViewAction","name":"Check in",
                "url":"https://www.flytap.com/check-in"},
              "reservationFor":{"@type":"Flight","flightNumber":"1234",
                "departureAirport":{"iataCode":"LIS"},
                "arrivalAirport":{"iataCode":"OPO"},
                "departureTime":"2026-05-15T10:00:00+01:00",
                "webCheckinTime":"2026-05-13T10:00:00+01:00"}},
             {"@type":"FlightReservation","reservationNumber":"AB12CD",
              "reservationFor":{"@type":"Flight","flightNumber":"1235",
                "departureAirport":{"iataCode":"OPO"},
                "arrivalAirport":{"iataCode":"LIS"},
                "departureTime":"2026-05-16T10:00:00",
                "webCheckinTime":"2026-05-14T10:00:00"}}]"#,
    );

    let (status, value) = get_json(app(tmp.path()), "/api/v1/reservations").await;
    assert_eq!(status, StatusCode::OK);
    let checkins: Vec<_> = value
        .as_array()
        .unwrap()
        .iter()
        .map(|r| {
            (
                r["summary"].as_str().unwrap(),
                r["checkin_url"].clone(),
                r["checkin_opens"].clone(),
                r["actions"].clone(),
            )
        })
        .collect();
    let null = serde_json::Value::Null;
    let json = |s: &str| serde_json::Value::from(s);
    assert_eq!(
        checkins,
        vec![
            (
                "Stay at Hotel Alegria in Lisbon",
                null.clone(),
                null.clone(),
                null.clone()
            ),
            (
                "KL1023: AMS to LIS",
                null.clone(),
                null.clone(),
                null.clone()
            ),
            (
                "1234: LIS to OPO",
                json("https://www.flytap.com/check-in"),
                json("2026-05-13T10:00:00+01:00"),
                null.clone(),
            ),
            // A floating time names no single moment.
            ("1235: OPO to LIS", null.clone(), null.clone(), null.clone()),
            (
                "KL1698: LIS to AMS",
                null.clone(),
                null.clone(),
                null.clone()
            ),
        ]
    );
}

#[tokio::test]
async fn a_ticket_is_served_in_its_own_type() {
    let tmp = tempfile::tempdir().unwrap();
    fixture(tmp.path());
    boarding_pass(tmp.path());

    let response = app(tmp.path())
        .oneshot(
            Request::builder()
                .uri("/api/v1/tickets/klm-kl1023-2026-05-14")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(response.headers()[header::CONTENT_TYPE], "application/pdf");
    let body = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    assert_eq!(&body[..], b"%PDF-1.4 boarding pass");
}

#[tokio::test]
async fn a_missing_ticket_is_not_found() {
    let tmp = tempfile::tempdir().unwrap();
    fixture(tmp.path());
    boarding_pass(tmp.path());

    let (status, value) = get_json(app(tmp.path()), "/api/v1/tickets/nope").await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(value["error"], "no such ticket: nope");
}

#[tokio::test]
async fn merging_folds_trips_into_the_first() {
    let tmp = tempfile::tempdir().unwrap();
    fixture(tmp.path());
    let body = r#"{"id":"2026-06-porto","start":"2026-06-01","end":"2026-06-03"}"#;
    let (status, _) = json_body(app(tmp.path()), "POST", "/api/v1/trips", body).await;
    assert_eq!(status, StatusCode::CREATED);

    let (status, value) = json_body(
        app(tmp.path()),
        "POST",
        "/api/v1/trips/2026-06-porto/merge",
        r#"{"from":["2026-05-lisbon"],"name":"Portugal"}"#,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{value}");
    assert_eq!(value["id"], "2026-06-porto");
    assert_eq!(value["name"], "Portugal");
    assert_eq!(value["start"], "2026-05-14");
    assert_eq!(value["end"], "2026-06-03");
    assert_eq!(
        value["reservations"],
        serde_json::json!([
            "2026/hotel-alegria-h-55120.json",
            "2026/klm-xk9p2r-2026-05-14.json",
            "2026/klm-xk9p2r-2026-05-17.json",
        ])
    );

    let (status, _) = get_json(app(tmp.path()), "/api/v1/trips/2026-05-lisbon").await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn merging_needs_another_trip() {
    let tmp = tempfile::tempdir().unwrap();
    fixture(tmp.path());
    // Listing reservations files the inferred trip, so the store has
    // it to check afterwards.
    let (status, _) = get_json(app(tmp.path()), "/api/v1/reservations").await;
    assert_eq!(status, StatusCode::OK);

    for from in [r#"[]"#, r#"["2026-05-lisbon"]"#] {
        let (status, value) = json_body(
            app(tmp.path()),
            "POST",
            "/api/v1/trips/2026-05-lisbon/merge",
            &format!(r#"{{"from":{from}}}"#),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{from}: {value}");
    }
    // Neither request touched the trip.
    let (status, _) = get_json(app(tmp.path()), "/api/v1/trips/2026-05-lisbon").await;
    assert_eq!(status, StatusCode::OK);
}

#[tokio::test]
async fn merging_an_unknown_trip_is_not_found() {
    let tmp = tempfile::tempdir().unwrap();
    fixture(tmp.path());

    let (status, value) = json_body(
        app(tmp.path()),
        "POST",
        "/api/v1/trips/2026-05-lisbon/merge",
        r#"{"from":["nope"]}"#,
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{value}");
}

#[tokio::test]
async fn reservations_carry_ticket_barcodes_and_links() {
    let tmp = tempfile::tempdir().unwrap();
    write(
        tmp.path(),
        "reservations/2026/flix-336.json",
        br#"{"@type":"BusReservation","reservationNumber":"336",
            "reservedTicket":{"@type":"Ticket","ticketToken":"aztecCode:XYZ",
                              "printUrl":"https://flix.example/t/336"},
            "reservationFor":{"@type":"BusTrip",
              "departureBusStop":{"name":"Donostia"},"arrivalBusStop":{"name":"Bayonne"},
              "departureTime":"2026-08-15T19:15:00+02:00"}}"#,
    );

    let (status, value) = get_json(app(tmp.path()), "/api/v1/reservations").await;
    assert_eq!(status, StatusCode::OK);
    let leg = &value[0];
    assert_eq!(
        leg["barcodes"],
        serde_json::json!([{"format": "aztec", "data": "XYZ"}])
    );
    assert_eq!(
        leg["actions"],
        serde_json::json!([{"name": "Print ticket", "url": "https://flix.example/t/336"}])
    );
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
async fn patching_a_trip_changes_only_the_fields_given() {
    let tmp = tempfile::tempdir().unwrap();
    fixture(tmp.path());

    let (status, value) = json_body(
        app(tmp.path()),
        "PATCH",
        "/api/v1/trips/2026-05-lisbon",
        r#"{"name":" Spring break ","destinations":["Lisbon"," Sintra"],"end":"2026-05-18"}"#,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{value}");
    assert_eq!(value["name"], "Spring break");
    assert_eq!(
        value["destinations"],
        serde_json::json!(["Lisbon", "Sintra"])
    );
    assert_eq!(value["start"], "2026-05-14");
    assert_eq!(value["end"], "2026-05-18");
    assert_eq!(
        value["reservations"],
        serde_json::json!([
            "2026/hotel-alegria-h-55120.json",
            "2026/klm-xk9p2r-2026-05-14.json",
            "2026/klm-xk9p2r-2026-05-17.json",
        ])
    );
}

#[tokio::test]
async fn patched_fields_survive_regrouping() {
    let tmp = tempfile::tempdir().unwrap();
    fixture(tmp.path());

    let (status, value) = json_body(
        app(tmp.path()),
        "PATCH",
        "/api/v1/trips/2026-05-lisbon",
        r#"{"destinations":["Portugal"],"end":"2026-05-18"}"#,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{value}");

    // Every read regroups; unpinned fields would be re-derived from the
    // bookings here.
    let (status, value) = get_json(app(tmp.path()), "/api/v1/trips/2026-05-lisbon").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(value["destinations"], serde_json::json!(["Portugal"]));
    assert_eq!(value["end"], "2026-05-18");
    let stored = fs::read_to_string(tmp.path().join("trips/2026-05-lisbon.yaml")).unwrap();
    let stored: serde_json::Value = serde_norway::from_str(&stored).unwrap();
    assert_eq!(stored["pinned"], serde_json::json!(["destinations", "end"]));
}

#[tokio::test]
async fn patching_an_empty_or_null_name_clears_it() {
    for name in [r#""""#, "null"] {
        let tmp = tempfile::tempdir().unwrap();
        fixture(tmp.path());
        json_body(
            app(tmp.path()),
            "PATCH",
            "/api/v1/trips/2026-05-lisbon",
            r#"{"name":"Spring break"}"#,
        )
        .await;

        let (status, value) = json_body(
            app(tmp.path()),
            "PATCH",
            "/api/v1/trips/2026-05-lisbon",
            &format!(r#"{{"name":{name}}}"#),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{name}: {value}");
        assert_eq!(value.get("name"), None, "{name}: {value}");
        let stored = fs::read_to_string(tmp.path().join("trips/2026-05-lisbon.yaml")).unwrap();
        let stored: serde_json::Value = serde_norway::from_str(&stored).unwrap();
        assert_eq!(stored.get("pinned"), None, "{name}: {stored}");
    }
}

#[tokio::test]
async fn patching_rejects_what_it_cannot_apply() {
    let tmp = tempfile::tempdir().unwrap();
    fixture(tmp.path());

    for (body, error) in [
        (r#"{"destinations":[]}"#, "destinations cannot be cleared"),
        (r#"{"destinations":null}"#, "destinations cannot be cleared"),
        (
            r#"{"destinations":["Lisbon"," "]}"#,
            "destinations cannot be blank",
        ),
        (r#"{"start":null}"#, "start cannot be cleared"),
        (r#"{"end":null}"#, "end cannot be cleared"),
        (
            r#"{"end":"2026-05-01"}"#,
            "trip \"2026-05-lisbon\" ends (2026-05-01) before it starts (2026-05-14)",
        ),
    ] {
        let (status, value) = json_body(
            app(tmp.path()),
            "PATCH",
            "/api/v1/trips/2026-05-lisbon",
            body,
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}: {value}");
        assert_eq!(value["error"], error, "{body}");
    }

    let (status, value) = get_json(app(tmp.path()), "/api/v1/trips/2026-05-lisbon").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(value["destinations"], serde_json::json!(["Lisbon"]));
    assert_eq!(value["end"], "2026-05-17");
}

#[tokio::test]
async fn patching_refuses_fields_it_does_not_edit() {
    let tmp = tempfile::tempdir().unwrap();
    fixture(tmp.path());

    let (status, _) = call(
        app(tmp.path()),
        "PATCH",
        "/api/v1/trips/2026-05-lisbon",
        Some(r#"{"reservations":[]}"#),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
}

#[tokio::test]
async fn patching_an_unknown_trip_is_not_found() {
    let tmp = tempfile::tempdir().unwrap();
    fixture(tmp.path());

    let (status, value) = json_body(
        app(tmp.path()),
        "PATCH",
        "/api/v1/trips/nope",
        r#"{"name":"x"}"#,
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{value}");
    assert_eq!(value["error"], "no such trip: nope");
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
    assert_eq!(value["flights"]["journeys"], 2);
    assert_eq!(value["flights"]["unknown_route"], 0);
    assert_eq!(value["nights"], 3);
    // The fixture flies AMS-LIS return, whose great-circle is ~1850 km.
    let distance = value["flights"]["distance_km"].as_u64().unwrap();
    assert!((3680..3720).contains(&distance), "distance was {distance}");
    assert_eq!(
        value["trains"],
        serde_json::json!({"journeys": 0, "unknown_route": 0, "distance_km": 0})
    );
    // Nothing but the flights, so the overall travel matches them.
    assert_eq!(value["travel"], value["flights"]);
    let countries: Vec<String> = value["countries"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v.as_str().unwrap().to_string())
        .collect();
    assert_eq!(countries, vec!["NL", "PT"]);
}

#[tokio::test]
async fn stats_carry_days_away_visits_and_years() {
    let tmp = tempfile::tempdir().unwrap();
    fixture(tmp.path());

    let (status, value) = get_json(app(tmp.path()), "/api/v1/stats").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        value["days_away"],
        serde_json::json!({
            "years": [{"year": 2026, "past": 4, "planned": 0}],
            "months": [{"year": 2026, "month": 5, "past": 4, "planned": 0}],
        })
    );
    // The hotel has only an address and nothing geocoded it, so only
    // the airports make it onto the map.
    let visited: Vec<(String, usize)> = value["visited"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| {
            (
                v["label"].as_str().unwrap().to_string(),
                v["trips"].as_u64().unwrap() as usize,
            )
        })
        .collect();
    assert_eq!(
        visited,
        vec![("AMS".to_string(), 1), ("LIS".to_string(), 1)]
    );
    let years = value["past_years"].as_array().unwrap();
    assert_eq!(years.len(), 1);
    assert_eq!(years[0]["year"], 2026);
    assert_eq!(years[0]["days_away"], 4);
    assert_eq!(years[0]["trips"], 1);
    assert_eq!(years[0]["nights"], 3);
    assert_eq!(years[0]["flights"], value["flights"]);
    assert_eq!(years[0]["countries"], serde_json::json!(["NL", "PT"]));
}

/// The fixture's trip to Lisbon is over. A return flight to Berlin far
/// enough ahead never will be, whenever this runs.
#[tokio::test]
async fn stats_are_split_into_past_and_upcoming() {
    let tmp = tempfile::tempdir().unwrap();
    fixture(tmp.path());
    for (day, from, to) in [("10", "AMS", "BER"), ("12", "BER", "AMS")] {
        write(
            tmp.path(),
            &format!("reservations/2099/klm-zq4t7w-2099-06-{day}.json"),
            format!(
                r#"{{"@type":"FlightReservation","reservationNumber":"ZQ4T7W",
                    "reservationFor":{{"flightNumber":"1775",
                      "airline":{{"iataCode":"KL","name":"KLM"}},
                      "departureAirport":{{"iataCode":"{from}"}},
                      "arrivalAirport":{{"iataCode":"{to}"}},
                      "departureTime":"2099-06-{day}T09:00:00+02:00",
                      "arrivalTime":"2099-06-{day}T10:20:00+02:00"}}}}"#
            )
            .as_bytes(),
        );
    }

    let (status, value) = get_json(app(tmp.path()), "/api/v1/stats").await;
    assert_eq!(status, StatusCode::OK);

    let figures = |totals: &serde_json::Value| {
        serde_json::json!({
            "trips": totals["trips"],
            "nights": totals["nights"],
            "flights": totals["flights"]["journeys"],
            "countries": totals["countries"],
        })
    };
    assert_eq!(
        figures(&value["past"]),
        serde_json::json!({"trips": 1, "nights": 3, "flights": 2, "countries": ["NL", "PT"]})
    );
    assert_eq!(
        figures(&value["upcoming"]),
        serde_json::json!({"trips": 1, "nights": 2, "flights": 2, "countries": ["DE", "NL"]})
    );
    // The top level still covers everything.
    assert_eq!(
        figures(&value),
        serde_json::json!({"trips": 2, "nights": 5, "flights": 4, "countries": ["DE", "NL", "PT"]})
    );
    assert_eq!(
        value["flights"]["distance_km"].as_u64().unwrap(),
        value["past"]["flights"]["distance_km"].as_u64().unwrap()
            + value["upcoming"]["flights"]["distance_km"].as_u64().unwrap()
    );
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
        ticket_image_cache: Default::default(),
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
        ticket_image_cache: Default::default(),
    });
    let body = r#"{"path": "2026/x.json", "content": {}}"#;
    let (status, _) = json_body(app, "POST", "/api/v1/reservations", body).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
}

#[tokio::test]
async fn listing_trips_filters_to_an_overlapping_range() {
    let tmp = tempfile::tempdir().unwrap();
    for body in [
        r#"{"id": "2027-01-japan", "start": "2027-01-05", "end": "2027-01-15"}"#,
        r#"{"id": "2027-03-lisbon", "start": "2027-03-01", "end": "2027-03-04"}"#,
    ] {
        json_body(app(tmp.path()), "POST", "/api/v1/trips", body).await;
    }

    let (status, value) = get_json(
        app(tmp.path()),
        "/api/v1/trips?from=2027-01-10&to=2027-02-01",
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let trips = value.as_array().unwrap();
    assert_eq!(trips.len(), 1);
    assert_eq!(trips[0]["id"], "2027-01-japan");
}

#[tokio::test]
async fn a_trip_overlapping_one_end_of_the_range_is_listed() {
    let tmp = tempfile::tempdir().unwrap();
    let body = r#"{"id": "2027-01-japan", "start": "2027-01-05", "end": "2027-01-15"}"#;
    json_body(app(tmp.path()), "POST", "/api/v1/trips", body).await;

    // The range ends mid-trip: the trip is still in that window.
    let (status, value) = get_json(
        app(tmp.path()),
        "/api/v1/trips?from=2026-12-01&to=2027-01-06",
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(value.as_array().unwrap().len(), 1);
}

#[tokio::test]
async fn trip_range_bounds_are_inclusive() {
    let tmp = tempfile::tempdir().unwrap();
    let body = r#"{"id": "2027-01-japan", "start": "2027-01-05", "end": "2027-01-15"}"#;
    json_body(app(tmp.path()), "POST", "/api/v1/trips", body).await;

    // A window that is exactly the trip's last day.
    let (_, value) = get_json(
        app(tmp.path()),
        "/api/v1/trips?from=2027-01-15&to=2027-01-15",
    )
    .await;
    assert_eq!(value.as_array().unwrap().len(), 1);

    // The day after it ends.
    let (_, value) = get_json(
        app(tmp.path()),
        "/api/v1/trips?from=2027-01-16&to=2027-01-16",
    )
    .await;
    assert_eq!(value.as_array().unwrap().len(), 0);
}

#[tokio::test]
async fn one_sided_trip_ranges_are_open_ended() {
    let tmp = tempfile::tempdir().unwrap();
    for body in [
        r#"{"id": "2027-01-japan", "start": "2027-01-05", "end": "2027-01-15"}"#,
        r#"{"id": "2027-03-lisbon", "start": "2027-03-01", "end": "2027-03-04"}"#,
    ] {
        json_body(app(tmp.path()), "POST", "/api/v1/trips", body).await;
    }

    let (_, value) = get_json(app(tmp.path()), "/api/v1/trips?from=2027-02-01").await;
    let trips = value.as_array().unwrap();
    assert_eq!(trips.len(), 1);
    assert_eq!(trips[0]["id"], "2027-03-lisbon");

    let (_, value) = get_json(app(tmp.path()), "/api/v1/trips?to=2027-02-01").await;
    let trips = value.as_array().unwrap();
    assert_eq!(trips.len(), 1);
    assert_eq!(trips[0]["id"], "2027-01-japan");
}

#[tokio::test]
async fn a_backwards_range_is_a_client_error() {
    let tmp = tempfile::tempdir().unwrap();
    let (status, value) = get_json(
        app(tmp.path()),
        "/api/v1/trips?from=2027-03-01&to=2027-01-01",
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(value["error"], "from (2027-03-01) is after to (2027-01-01)");
}

/// A date axum itself can't parse is rejected by the `Query`
/// extractor, before any handler runs, so this one comes back as
/// plain text rather than the JSON error body.
#[tokio::test]
async fn an_unparseable_range_is_a_client_error() {
    let tmp = tempfile::tempdir().unwrap();
    let (status, body) = call(app(tmp.path()), "GET", "/api/v1/trips?from=lastweek", None).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(
        String::from_utf8_lossy(&body),
        "Failed to deserialize query string: from: input contains invalid characters"
    );
}

#[tokio::test]
async fn listing_reservations_returns_every_segment() {
    let tmp = tempfile::tempdir().unwrap();
    fixture(tmp.path());

    let (status, value) = get_json(app(tmp.path()), "/api/v1/reservations").await;
    assert_eq!(status, StatusCode::OK);
    let reservations = value.as_array().unwrap();
    assert_eq!(reservations.len(), 3);

    // Sorted by date: outbound flight and hotel on the 14th, return
    // on the 17th.
    assert_eq!(reservations[0]["source"], "2026/hotel-alegria-h-55120.json");
    assert_eq!(reservations[0]["kind"], "lodging");
    assert_eq!(reservations[0]["start_date"], "2026-05-14");
    assert_eq!(reservations[0]["end_date"], "2026-05-17");

    assert_eq!(reservations[1]["source"], "2026/klm-xk9p2r-2026-05-14.json");
    assert_eq!(reservations[1]["kind"], "flight");
    assert_eq!(reservations[1]["provider"], "KLM");
    assert_eq!(reservations[1]["reservation_number"], "XK9P2R");
    assert_eq!(reservations[1]["origin"]["code"], "AMS");
    assert_eq!(reservations[1]["destination"]["code"], "LIS");

    assert_eq!(reservations[2]["source"], "2026/klm-xk9p2r-2026-05-17.json");
    assert_eq!(reservations[2]["start_date"], "2026-05-17");

    // Every segment names the trip it was grouped into.
    let trip = reservations[0]["trip"].as_str().unwrap();
    assert!(!trip.is_empty());
    for r in reservations {
        assert_eq!(r["trip"], trip);
    }
}

#[tokio::test]
async fn a_place_carries_coordinates_when_the_booking_has_them() {
    let tmp = tempfile::tempdir().unwrap();
    fixture(tmp.path());
    // A second hotel, this one with a geo block. Anything placing a
    // booking on a map or a route needs the position, and an address
    // string only gets there by guessing.
    write(
        tmp.path(),
        "reservations/2026/hotel-bellevue-b-771.json",
        br#"{"@type":"LodgingReservation","reservationNumber":"B-771",
            "checkinDate":"2026-05-15","checkoutDate":"2026-05-16",
            "reservationFor":{"name":"Hotel Bellevue",
              "geo":{"latitude":38.7107,"longitude":-9.1355},
              "address":{"addressLocality":"Lisbon"}}}"#,
    );

    let (status, value) = get_json(app(tmp.path()), "/api/v1/reservations").await;
    assert_eq!(status, StatusCode::OK);
    let reservations = value.as_array().unwrap();

    let bellevue = reservations
        .iter()
        .find(|r| r["source"] == "2026/hotel-bellevue-b-771.json")
        .expect("bellevue listed");
    assert_eq!(bellevue["origin"]["coord"]["lat"], 38.7107);
    assert_eq!(bellevue["origin"]["coord"]["lon"], -9.1355);

    // The fixture hotel spelled out no geo block, so it has no
    // coordinate rather than a made-up one.
    let alegria = reservations
        .iter()
        .find(|r| r["source"] == "2026/hotel-alegria-h-55120.json")
        .expect("alegria listed");
    assert_eq!(alegria["origin"]["coord"], serde_json::Value::Null);
}

#[tokio::test]
async fn listing_reservations_filters_to_an_overlapping_range() {
    let tmp = tempfile::tempdir().unwrap();
    fixture(tmp.path());

    // Only the return leg is on the 17th; the hotel booking runs
    // through it, so it overlaps too.
    let (status, value) = get_json(
        app(tmp.path()),
        "/api/v1/reservations?from=2026-05-16&to=2026-05-18",
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let reservations = value.as_array().unwrap();
    assert_eq!(reservations.len(), 2);
    assert_eq!(reservations[0]["source"], "2026/hotel-alegria-h-55120.json");
    assert_eq!(reservations[1]["source"], "2026/klm-xk9p2r-2026-05-17.json");
}

#[tokio::test]
async fn a_range_outside_every_reservation_is_empty() {
    let tmp = tempfile::tempdir().unwrap();
    fixture(tmp.path());

    let (status, value) = get_json(
        app(tmp.path()),
        "/api/v1/reservations?from=2026-06-01&to=2026-06-30",
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(value.as_array().unwrap().len(), 0);
}

#[tokio::test]
async fn a_backwards_reservation_range_is_a_client_error() {
    let tmp = tempfile::tempdir().unwrap();
    fixture(tmp.path());

    let (status, _) = get_json(
        app(tmp.path()),
        "/api/v1/reservations?from=2026-05-18&to=2026-05-14",
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
}

/// A booking that spelled out a street address reports it, so a
/// consumer can show where to go without geocoding the name back.
#[tokio::test]
async fn a_place_carries_its_address() {
    let tmp = tempfile::tempdir().unwrap();
    fixture(tmp.path());

    let (status, value) = get_json(app(tmp.path()), "/api/v1/reservations").await;
    assert_eq!(status, StatusCode::OK);
    let hotel = &value.as_array().unwrap()[0];
    assert_eq!(hotel["source"], "2026/hotel-alegria-h-55120.json");
    assert_eq!(hotel["origin"]["address"], "Rua Garrett 12, Lisbon");
}

/// The ticket, price and booking-detail fields a consumer would show
/// next to a reservation all reach the listing.
#[tokio::test]
async fn a_reservation_carries_its_ticket_and_price_detail() {
    let tmp = tempfile::tempdir().unwrap();
    fixture(tmp.path());
    write(
        tmp.path(),
        "reservations/2026/eurostar-hzjqmt.json",
        br#"{"@type":"TrainReservation","reservationNumber":"HZJQMT",
            "underName":[{"name":"Jelmer"},{"name":"Sam"}],
            "url":"https://eurostar.example/booking/HZJQMT",
            "totalPrice":{"price":108.0,"priceCurrency":"EUR"},
            "ticketedSeat":{"seatNumber":"43","seatSection":"4","seatingType":"Standard"},
            "action":{"@type":"ViewAction","name":"View My Tickets",
              "url":"https://eurostar.example/tickets"},
            "reservationFor":{"@type":"TrainTrip",
              "trainNumber":"9114",
              "departureStation":{"name":"London St Pancras"},
              "arrivalStation":{"name":"Rotterdam Centraal"},
              "departureTime":"2026-05-15T18:04:00+01:00",
              "arrivalTime":"2026-05-15T22:32:00+02:00"}}"#,
    );

    let (status, value) = get_json(app(tmp.path()), "/api/v1/reservations").await;
    assert_eq!(status, StatusCode::OK);
    let train = value
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["source"] == "2026/eurostar-hzjqmt.json")
        .expect("train reservation");

    assert_eq!(train["service_code"], "9114");
    assert_eq!(train["under_name"], serde_json::json!(["Jelmer", "Sam"]));
    assert_eq!(train["url"], "https://eurostar.example/booking/HZJQMT");
    assert_eq!(train["seat"]["number"], "43");
    assert_eq!(train["seat"]["section"], "4");
    assert_eq!(train["seat"]["class"], "Standard");
    assert_eq!(train["price"]["amount"], 108.0);
    assert_eq!(train["price"]["currency"], "EUR");
    assert_eq!(train["actions"][0]["name"], "View My Tickets");
    assert_eq!(
        train["actions"][0]["url"],
        "https://eurostar.example/tickets"
    );
}

/// A booking with no seat reports none, rather than an empty object.
#[tokio::test]
async fn a_reservation_without_a_seat_omits_it() {
    let tmp = tempfile::tempdir().unwrap();
    fixture(tmp.path());

    let (status, value) = get_json(app(tmp.path()), "/api/v1/reservations").await;
    assert_eq!(status, StatusCode::OK);
    let hotel = &value.as_array().unwrap()[0];
    assert_eq!(hotel["source"], "2026/hotel-alegria-h-55120.json");
    assert_eq!(hotel["seat"], serde_json::Value::Null);
}

/// Serve a PNG at `/barcode` and an HTML page at `/page` on a local
/// port, standing in for a vendor's ticket server.
async fn ticket_server() -> String {
    let app = axum::Router::new()
        .route(
            "/barcode",
            axum::routing::get(|| async {
                (
                    [(header::CONTENT_TYPE, "image/png")],
                    b"\x89PNG ticket".to_vec(),
                )
            }),
        )
        .route(
            "/page",
            axum::routing::get(|| async {
                ([(header::CONTENT_TYPE, "text/html")], "<html>log in</html>")
            }),
        );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    format!("http://{addr}")
}

#[tokio::test]
async fn linked_tickets_are_served_once_fetched() {
    let tmp = tempfile::tempdir().unwrap();
    let server = ticket_server().await;
    let barcode = format!("{server}/barcode");
    let page = format!("{server}/page");
    write(
        tmp.path(),
        "reservations/2026/eurostar-gggggg-outbound-9152.json",
        format!(
            r#"{{"@type":"TrainReservation","reservationNumber":"eurostar-GGGGGG-outbound",
                "provider":{{"name":"Eurostar"}},
                "reservedTicket":[{{"@type":"Ticket","ticketToken":"{barcode}"}},
                                  {{"@type":"Ticket","ticketToken":"{page}"}}],
                "reservationFor":{{"@type":"TrainTrip","trainNumber":"9152",
                  "departureStation":{{"name":"Alpha"}},"arrivalStation":{{"name":"Beta"}},
                  "departureTime":"2026-10-15T18:04:00+01:00"}}}}"#
        )
        .as_bytes(),
    );
    let cache = wayfare::ticket_image::Cache::in_dir(tmp.path().join("cache"));
    let app = || {
        router(AppState {
            trips_dir: Some(tmp.path().join("trips")),
            reservations_dir: Some(tmp.path().join("reservations")),
            tickets_dir: None,
            grouping: Grouper::default(),
            user: Default::default(),
            base_path: String::new(),
            csrf: Default::default(),
            flight_status: None,
            geocode: Default::default(),
            ticket_image_cache: cache.clone(),
        })
    };

    // Before the fetch both are listed with where they come from, for a
    // client to fetch itself, and wayfare has neither.
    let barcode_slug = wayfare::ticket_image::slug(&barcode);
    let page_slug = wayfare::ticket_image::slug(&page);
    let (_, value) = get_json(app(), "/api/v1/reservations").await;
    assert_eq!(
        value[0]["tickets"],
        serde_json::json!([
            {"slug": barcode_slug, "url": barcode, "provider": "Eurostar"},
            {"slug": page_slug, "url": page, "provider": "Eurostar"},
        ])
    );
    assert_eq!(value[0]["actions"], serde_json::Value::Null);
    let (status, _) = call(
        app(),
        "GET",
        &format!("/api/v1/tickets/{barcode_slug}"),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    let client = wayfare::ticket_image::client().unwrap();
    let departs = "2026-10-15T17:04:00Z".parse().unwrap();
    let wanted =
        [barcode.clone(), page.clone()].map(|url| wayfare::ticket_image::Linked { url, departs });
    wayfare::ticket_image::warm(&cache, &client, &Default::default(), wanted).await;

    // The image is cached now and says what it is; the HTML page wasn't
    // a ticket, so it still isn't.
    let (_, value) = get_json(app(), "/api/v1/reservations").await;
    assert_eq!(
        value[0]["tickets"],
        serde_json::json!([
            {"slug": barcode_slug, "content_type": "image/png", "url": barcode, "provider": "Eurostar"},
            {"slug": page_slug, "url": page, "provider": "Eurostar"},
        ])
    );
    let slug = barcode_slug;

    let (status, body) = call(app(), "GET", &format!("/api/v1/tickets/{slug}"), None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body, b"\x89PNG ticket");
}

#[tokio::test]
async fn a_failed_fetch_keeps_the_link_out_of_the_error() {
    let tmp = tempfile::tempdir().unwrap();
    let server = ticket_server().await;
    let url = format!("{server}/gone?auth_token=s3cret");
    let cache = wayfare::ticket_image::Cache::in_dir(tmp.path().to_path_buf());
    let client = wayfare::ticket_image::client().unwrap();

    let wanted = wayfare::ticket_image::Linked {
        url: url.clone(),
        departs: "2026-10-15T17:04:00Z".parse().unwrap(),
    };
    wayfare::ticket_image::warm(&cache, &client, &Default::default(), [wanted]).await;

    assert_eq!(cache.get(&url), None);
    let failed = fs::read_to_string(
        tmp.path()
            .join(format!("{}.failed", wayfare::ticket_image::slug(&url))),
    )
    .unwrap();
    let failure: serde_json::Value = serde_json::from_str(&failed).unwrap();
    assert_eq!(failure["error"], "HTTP status client error (404 Not Found)");
}

/// Mark a fixture reservation as cancelled, as a vendor's cancellation
/// email does.
fn cancel(root: &Path, source: &str) {
    let path = root.join("reservations").join(source);
    let mut v: serde_json::Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    v["reservationStatus"] = serde_json::json!("http://schema.org/ReservationCancelled");
    fs::write(&path, serde_json::to_vec(&v).unwrap()).unwrap();
}

/// A cancelled booking stays on its trip and is marked, and a trip
/// whose bookings have all been cancelled is marked too.
#[tokio::test]
async fn cancellations_are_marked() {
    let tmp = tempfile::tempdir().unwrap();
    fixture(tmp.path());
    let sources = [
        "2026/klm-xk9p2r-2026-05-14.json",
        "2026/klm-xk9p2r-2026-05-17.json",
        "2026/hotel-alegria-h-55120.json",
    ];
    // Filed while the bookings are live, as a trip that is later
    // called off would have been.
    let (status, value) = get_json(app(tmp.path()), "/api/v1/trips").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(value[0]["cancelled"], serde_json::Value::Null);

    cancel(tmp.path(), sources[2]);
    let (_, value) = get_json(app(tmp.path()), "/api/v1/reservations").await;
    let cancelled: Vec<(&str, bool)> = value
        .as_array()
        .unwrap()
        .iter()
        .map(|r| {
            (
                r["source"].as_str().unwrap(),
                r.get("cancelled").is_some_and(|c| c == true),
            )
        })
        .collect();
    assert_eq!(
        cancelled,
        vec![(sources[2], true), (sources[0], false), (sources[1], false)]
    );
    let (_, value) = get_json(app(tmp.path()), "/api/v1/trips").await;
    assert_eq!(value[0]["cancelled"], serde_json::Value::Null);

    for source in &sources[..2] {
        cancel(tmp.path(), source);
    }
    let (_, value) = get_json(app(tmp.path()), "/api/v1/trips").await;
    assert_eq!(value.as_array().unwrap().len(), 1);
    assert_eq!(value[0]["cancelled"], true);
}

/// Travellers other than the configured user are listed on each
/// reservation and, once each, on the trip.
#[tokio::test]
async fn other_travellers_are_listed() {
    let tmp = tempfile::tempdir().unwrap();
    fixture(tmp.path());
    write(
        tmp.path(),
        "reservations/2026/eurostar-hzjqmt.json",
        br#"{"@type":"TrainReservation","reservationNumber":"HZJQMT",
            "underName":[{"name":"Jelmer Vernooij"},{"name":"SAM EXAMPLE"}],
            "reservationFor":{"@type":"TrainTrip",
              "trainNumber":"9114",
              "departureStation":{"name":"London St Pancras"},
              "arrivalStation":{"name":"Rotterdam Centraal"},
              "departureTime":"2026-05-15T18:04:00+01:00",
              "arrivalTime":"2026-05-15T22:32:00+02:00"}}"#,
    );
    write(
        tmp.path(),
        "reservations/2026/eurostar-qq1234.json",
        br#"{"@type":"TrainReservation","reservationNumber":"QQ1234",
            "underName":[{"name":"Sam Example"},{"name":"Cara"}],
            "reservationFor":{"@type":"TrainTrip",
              "trainNumber":"9116",
              "departureStation":{"name":"London St Pancras"},
              "arrivalStation":{"name":"Rotterdam Centraal"},
              "departureTime":"2026-05-15T19:04:00+01:00",
              "arrivalTime":"2026-05-15T23:32:00+02:00"}}"#,
    );
    let mut state = state(tmp.path());
    state.user = wayfare::config::User {
        names: vec!["Jelmer".to_string()],
        emails: Vec::new(),
    };
    let app = router(state);

    let (status, value) = get_json(app.clone(), "/api/v1/reservations").await;
    assert_eq!(status, StatusCode::OK);
    let field = |source: &str, name: &str| {
        value
            .as_array()
            .unwrap()
            .iter()
            .find(|r| r["source"] == source)
            .map(|r| r.get(name).cloned())
            .expect("reservation")
    };
    assert_eq!(
        field("2026/eurostar-hzjqmt.json", "others"),
        Some(serde_json::json!(["SAM EXAMPLE"]))
    );
    assert_eq!(field("2026/eurostar-hzjqmt.json", "for_others"), None);
    assert_eq!(
        field("2026/eurostar-qq1234.json", "others"),
        Some(serde_json::json!(["Sam Example", "Cara"]))
    );
    assert_eq!(
        field("2026/eurostar-qq1234.json", "for_others"),
        Some(serde_json::json!(true))
    );
    assert_eq!(field("2026/hotel-alegria-h-55120.json", "others"), None);

    let (status, value) = get_json(app, "/api/v1/trips").await;
    assert_eq!(status, StatusCode::OK);
    let trip = value
        .as_array()
        .unwrap()
        .iter()
        .find(|t| {
            t["reservations"]
                .as_array()
                .unwrap()
                .contains(&serde_json::json!("2026/eurostar-hzjqmt.json"))
        })
        .expect("trip with the train");
    assert_eq!(trip["others"], serde_json::json!(["Sam Example", "Cara"]));
}

/// A trip lists its booking references with the travellers on each,
/// one spelling per person, cancelled legs included.
#[tokio::test]
async fn trips_list_their_bookings() {
    let tmp = tempfile::tempdir().unwrap();
    fixture(tmp.path());
    let name = |source: &str, names: &[&str]| {
        let path = tmp.path().join("reservations").join(source);
        let mut v: serde_json::Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        v["underName"] = names
            .iter()
            .map(|n| serde_json::json!({ "name": n }))
            .collect();
        fs::write(&path, serde_json::to_vec(&v).unwrap()).unwrap();
    };
    name(
        "2026/klm-xk9p2r-2026-05-14.json",
        &["SAM EXAMPLE", "Jelmer Vernooij"],
    );
    name(
        "2026/klm-xk9p2r-2026-05-17.json",
        &["Jelmer Vernooij", "Sam Example"],
    );
    let (status, value) = get_json(app(tmp.path()), "/api/v1/trips").await;
    assert_eq!(status, StatusCode::OK);
    let id = value[0]["id"].as_str().unwrap().to_string();
    cancel(tmp.path(), "2026/klm-xk9p2r-2026-05-17.json");

    let expected = serde_json::json!([
        {"reference": "H-55120"},
        {"reference": "XK9P2R", "travellers": ["Sam Example", "Jelmer Vernooij"]},
    ]);
    let (status, value) = get_json(app(tmp.path()), "/api/v1/trips").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(value[0]["bookings"], expected);
    let (status, value) = get_json(app(tmp.path()), &format!("/api/v1/trips/{id}")).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(value["bookings"], expected);
}

/// A reservation's status is reported in words and its booking time as
/// a date; a reservation that carries neither leaves both out.
#[tokio::test]
async fn status_and_booking_date_are_reported() {
    let tmp = tempfile::tempdir().unwrap();
    fixture(tmp.path());
    let hotel = "2026/hotel-alegria-h-55120.json";
    let path = tmp.path().join("reservations").join(hotel);
    let mut v: serde_json::Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    v["reservationStatus"] = serde_json::json!("http://schema.org/ReservationPending");
    v["bookingTime"] = serde_json::json!("2026-02-03T21:15:00Z");
    fs::write(&path, serde_json::to_vec(&v).unwrap()).unwrap();

    let (status, value) = get_json(app(tmp.path()), "/api/v1/reservations").await;
    assert_eq!(status, StatusCode::OK);
    let fields: Vec<(&str, Option<&serde_json::Value>, Option<&serde_json::Value>)> = value
        .as_array()
        .unwrap()
        .iter()
        .map(|r| {
            (
                r["source"].as_str().unwrap(),
                r.get("status"),
                r.get("booked_on"),
            )
        })
        .collect();
    assert_eq!(
        fields,
        vec![
            (
                hotel,
                Some(&serde_json::json!("Pending")),
                Some(&serde_json::json!("2026-02-03"))
            ),
            ("2026/klm-xk9p2r-2026-05-14.json", None, None),
            ("2026/klm-xk9p2r-2026-05-17.json", None, None),
        ]
    );
}

/// Flights departing within a few hours of now, so they are always in
/// the flight-status window: a connection booked as one reservation,
/// and a flight booked only for Bob.
fn live_fixture(root: &Path) {
    let now = chrono::Utc::now();
    let leg = |number: &str, from: &str, to: &str, hours: i64, under: &str| {
        let departs = now + chrono::Duration::hours(hours);
        format!(
            r#"{{"@type":"FlightReservation","reservationNumber":"LIVE01",
                "underName":{{"name":"{under}"}},
                "reservationFor":{{"flightNumber":"{number}",
                  "airline":{{"iataCode":"KL","name":"KLM"}},
                  "departureAirport":{{"iataCode":"{from}"}},
                  "arrivalAirport":{{"iataCode":"{to}","address":{{"addressLocality":"Lisbon"}}}},
                  "departureTime":"{}",
                  "arrivalTime":"{}"}}}}"#,
            departs.to_rfc3339(),
            (departs + chrono::Duration::hours(1)).to_rfc3339(),
        )
    };
    write(
        root,
        "reservations/live/klm-connection.json",
        format!(
            "[{},{}]",
            leg("1", "AMS", "CDG", 2, "Ann"),
            leg("2", "CDG", "LIS", 4, "Ann")
        )
        .as_bytes(),
    );
    write(
        root,
        "reservations/live/klm-bob.json",
        leg("3", "AMS", "LIS", 3, "Bob").as_bytes(),
    );
}

/// Answers every lookup with the flight number as the gate, so a test
/// can tell which flight a status is for.
struct GateProvider;

#[async_trait::async_trait]
impl wayfare::flight_status::Provider for GateProvider {
    async fn fetch(
        &self,
        flight_number: &str,
        _date: chrono::NaiveDate,
        _origin_iata: Option<&str>,
    ) -> anyhow::Result<Option<wayfare::flight_status::Status>> {
        let at = |s: &str| s.parse::<chrono::DateTime<chrono::Utc>>().unwrap();
        Ok(Some(wayfare::flight_status::Status {
            state: wayfare::flight_status::State::Delayed,
            scheduled_departure: Some(at("2030-01-01T10:00:00Z")),
            actual_departure: Some(at("2030-01-01T10:25:00Z")),
            scheduled_arrival: None,
            actual_arrival: None,
            departure_terminal: Some("2".to_string()),
            departure_gate: Some(flight_number.to_string()),
            arrival_terminal: None,
            arrival_gate: None,
            fetched_at: at("2030-01-01T09:00:00Z"),
        }))
    }
}

/// An app over [`live_fixture`] with flight status served by
/// [`GateProvider`], plus the trip the flights were grouped into.
async fn live_app(root: &Path, cache: &Path) -> (axum::Router, String) {
    live_fixture(root);
    let mut state = state(root);
    state.user = wayfare::config::User {
        names: vec!["Ann".to_string()],
        emails: Vec::new(),
    };
    state.flight_status = Some(std::sync::Arc::new(
        wayfare::flight_status::Service::with_provider(
            Box::new(GateProvider),
            cache.to_path_buf(),
            10,
            24,
        ),
    ));
    let app = router(state);
    let (status, value) = get_json(app.clone(), "/api/v1/reservations").await;
    assert_eq!(status, StatusCode::OK);
    let trips: std::collections::BTreeSet<&str> = value
        .as_array()
        .unwrap()
        .iter()
        .map(|r| r["trip"].as_str().unwrap())
        .collect();
    assert_eq!(trips.len(), 1, "{value}");
    let trip = trips.into_iter().next().unwrap().to_string();
    (app, trip)
}

/// The start of each leg, by flight, as the reservations listing has it.
async fn starts(app: axum::Router) -> std::collections::BTreeMap<String, String> {
    let (_, value) = get_json(app, "/api/v1/reservations").await;
    value
        .as_array()
        .unwrap()
        .iter()
        .map(|r| {
            (
                r["service_code"].as_str().unwrap().to_string(),
                r["start"].as_str().unwrap().to_string(),
            )
        })
        .collect()
}

#[tokio::test]
async fn flight_status_is_listed_per_leg() {
    let tmp = tempfile::tempdir().unwrap();
    let cache = tempfile::tempdir().unwrap();
    let (app, trip) = live_app(tmp.path(), cache.path()).await;
    let starts = starts(app.clone()).await;

    let (status, value) = get_json(app, &format!("/api/v1/trips/{trip}/flight-status")).await;
    assert_eq!(status, StatusCode::OK, "{value}");
    let expected = |flight: &str| {
        serde_json::json!({
            "source": "live/klm-connection.json",
            "start": starts[flight],
            "state": "delayed",
            "label": "Delayed",
            "notes": ["Departing 25m late", format!("Terminal 2 Gate {flight}")],
            "scheduled_departure": "2030-01-01T10:00:00Z",
            "actual_departure": "2030-01-01T10:25:00Z",
            "departure_terminal": "2",
            "departure_gate": flight,
            "fetched_at": "2030-01-01T09:00:00Z",
        })
    };
    // Bob's flight is left out, as the trip page leaves it out.
    assert_eq!(
        value,
        serde_json::json!({"statuses": [expected("KL1"), expected("KL2")]})
    );
}

#[tokio::test]
async fn flight_status_of_other_travellers_on_request() {
    let tmp = tempfile::tempdir().unwrap();
    let cache = tempfile::tempdir().unwrap();
    let (app, trip) = live_app(tmp.path(), cache.path()).await;

    let (status, value) = get_json(
        app,
        &format!("/api/v1/trips/{trip}/flight-status?others=true"),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{value}");
    let gates: Vec<&str> = value["statuses"]
        .as_array()
        .unwrap()
        .iter()
        .map(|s| s["departure_gate"].as_str().unwrap())
        .collect();
    assert_eq!(gates, vec!["KL1", "KL3", "KL2"]);
}

#[tokio::test]
async fn flight_status_for_a_missing_trip_is_not_found() {
    let tmp = tempfile::tempdir().unwrap();
    let cache = tempfile::tempdir().unwrap();
    let (app, _) = live_app(tmp.path(), cache.path()).await;
    let (status, _) = get_json(app, "/api/v1/trips/nope/flight-status").await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

/// Without flight status configured the endpoint says so, rather than
/// answering with no statuses.
#[tokio::test]
async fn flight_status_when_not_configured_is_refused() {
    let tmp = tempfile::tempdir().unwrap();
    fixture(tmp.path());
    let (status, value) = get_json(
        app(tmp.path()),
        "/api/v1/trips/2026-05-lisbon/flight-status",
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert_eq!(
        value,
        serde_json::json!({"error": "flight status not configured"})
    );
}

/// Flights outside the window aren't looked up, so a trip with none in
/// it has no statuses.
#[tokio::test]
async fn distant_flights_have_no_status() {
    let tmp = tempfile::tempdir().unwrap();
    fixture(tmp.path());
    let cache = tempfile::tempdir().unwrap();
    let mut state = state(tmp.path());
    state.flight_status = Some(std::sync::Arc::new(
        wayfare::flight_status::Service::with_provider(
            Box::new(GateProvider),
            cache.path().to_path_buf(),
            10,
            24,
        ),
    ));
    let (status, value) =
        get_json(router(state), "/api/v1/trips/2026-05-lisbon/flight-status").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(value, serde_json::json!({"statuses": []}));
}

#[tokio::test]
async fn the_openapi_document_describes_flight_status() {
    let tmp = tempfile::tempdir().unwrap();
    let (status, value) = get_json(app(tmp.path()), "/api/v1/openapi.json").await;
    assert_eq!(status, StatusCode::OK);
    let responses = &value["paths"]["/api/v1/trips/{id}/flight-status"]["get"]["responses"];
    assert_eq!(
        responses["403"]["description"],
        "Flight status not configured"
    );
    assert_eq!(
        value["components"]["schemas"]["FlightState"]["enum"],
        serde_json::json!([
            "on_time",
            "delayed",
            "cancelled",
            "diverted",
            "boarding",
            "departed",
            "en_route",
            "landed",
            "unknown"
        ])
    );
}

/// A leg that connects from another at the same port carries the
/// wait, as the trip page shows it; the others don't.
#[tokio::test]
async fn a_connecting_leg_carries_its_layover() {
    let tmp = tempfile::tempdir().unwrap();
    fixture(tmp.path());
    write(
        tmp.path(),
        "reservations/2026/klm-xk9p2r-2026-05-18.json",
        br#"{"@type":"FlightReservation","reservationNumber":"XK9P2R",
            "reservationFor":{"flightNumber":"1775",
              "airline":{"iataCode":"KL","name":"KLM"},
              "departureAirport":{"iataCode":"AMS"},
              "arrivalAirport":{"iataCode":"BER"},
              "departureTime":"2026-05-18T02:10:00+02:00",
              "arrivalTime":"2026-05-18T03:25:00+02:00"}}"#,
    );
    let (status, value) = get_json(app(tmp.path()), "/api/v1/reservations").await;
    assert_eq!(status, StatusCode::OK);
    let layovers: Vec<(&str, Option<&serde_json::Value>)> = value
        .as_array()
        .unwrap()
        .iter()
        .map(|r| (r["source"].as_str().unwrap(), r.get("layover_before")))
        .collect();
    let expected = serde_json::json!({
        "place": {"label": "AMS", "code": "AMS"},
        "minutes": 195,
    });
    assert_eq!(
        layovers,
        vec![
            ("2026/hotel-alegria-h-55120.json", None),
            ("2026/klm-xk9p2r-2026-05-14.json", None),
            ("2026/klm-xk9p2r-2026-05-17.json", None),
            ("2026/klm-xk9p2r-2026-05-18.json", Some(&expected)),
        ]
    );
}

/// A hotel months away from the fixture's Lisbon trip, which no travel
/// pulls into a group, so it stays unfiled.
fn solo_hotel(root: &Path) {
    write(
        root,
        "reservations/2026/hotel-solo-h-42.json",
        br#"{"@type":"LodgingReservation","reservationNumber":"H-42",
            "checkinDate":"2026-11-14","checkoutDate":"2026-11-16",
            "reservationFor":{"name":"Hotel Solo",
              "address":{"addressLocality":"Nowhere"}}}"#,
    );
}

fn readonly_app(root: &Path) -> axum::Router {
    router(AppState {
        trips_dir: None,
        ..state(root)
    })
}

async fn unfiled_sources(app: axum::Router, uri: &str) -> Vec<String> {
    let (status, value) = get_json(app, uri).await;
    assert_eq!(status, StatusCode::OK, "{value}");
    value
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v["source"].as_str().unwrap().to_string())
        .collect()
}

#[tokio::test]
async fn unfiled_reservations_are_listed() {
    let tmp = tempfile::tempdir().unwrap();
    fixture(tmp.path());
    solo_hotel(tmp.path());

    let (status, value) = get_json(app(tmp.path()), "/api/v1/unfiled").await;
    assert_eq!(status, StatusCode::OK);
    let items = value.as_array().unwrap();
    assert_eq!(items.len(), 1);
    let item = &items[0];
    assert_eq!(item["source"], "2026/hotel-solo-h-42.json");
    assert_eq!(item["start_date"], "2026-11-14");
    assert_eq!(item["end_date"], "2026-11-16");
    assert_eq!(
        item["suggested_trips"],
        serde_json::json!(["2026-05-lisbon"])
    );
    assert_eq!(
        item["new_trip"],
        serde_json::json!({
            "id": "2026-11-nowhere",
            "name": "Trip to Nowhere",
            "destinations": ["Nowhere"],
        })
    );
    let segments = item["segments"].as_array().unwrap();
    assert_eq!(segments.len(), 1);
    assert_eq!(segments[0]["summary"], "Stay at Hotel Solo in Nowhere");
    assert_eq!(segments[0]["kind"], "lodging");
    // On no trip, so there is no trip to name.
    assert_eq!(segments[0].get("trip"), None);
}

#[tokio::test]
async fn a_readonly_deployment_lists_unfiled_but_refuses_edits() {
    let tmp = tempfile::tempdir().unwrap();
    fixture(tmp.path());
    solo_hotel(tmp.path());

    assert_eq!(
        unfiled_sources(readonly_app(tmp.path()), "/api/v1/unfiled").await,
        vec!["2026/hotel-solo-h-42.json"]
    );
    assert_eq!(
        unfiled_sources(readonly_app(tmp.path()), "/api/v1/unfiled/dismissed").await,
        Vec::<String>::new()
    );
    let reservation = r#"{"reservation": "2026/hotel-solo-h-42.json"}"#;
    let attach = r#"{"reservation": "2026/hotel-solo-h-42.json", "trip": "2026-05-lisbon"}"#;
    for (uri, body) in [
        ("/api/v1/unfiled/attach", attach),
        ("/api/v1/unfiled/new-trip", reservation),
        ("/api/v1/unfiled/dismiss", reservation),
        ("/api/v1/unfiled/restore", reservation),
    ] {
        let (status, value) = json_body(readonly_app(tmp.path()), "POST", uri, body).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{uri}");
        assert_eq!(value["error"], "no trips directory configured", "{uri}");
    }
}

#[tokio::test]
async fn attaching_an_unfiled_reservation_moves_it_onto_the_trip() {
    let tmp = tempfile::tempdir().unwrap();
    fixture(tmp.path());
    solo_hotel(tmp.path());

    let body = r#"{"reservation": "2026/hotel-solo-h-42.json", "trip": "2026-05-lisbon"}"#;
    let (status, value) = json_body(app(tmp.path()), "POST", "/api/v1/unfiled/attach", body).await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{value}");

    assert_eq!(
        unfiled_sources(app(tmp.path()), "/api/v1/unfiled").await,
        Vec::<String>::new()
    );
    let (_, trip) = get_json(app(tmp.path()), "/api/v1/trips/2026-05-lisbon").await;
    assert_eq!(
        trip["reservations"],
        serde_json::json!([
            "2026/hotel-alegria-h-55120.json",
            "2026/hotel-solo-h-42.json",
            "2026/klm-xk9p2r-2026-05-14.json",
            "2026/klm-xk9p2r-2026-05-17.json",
        ])
    );
}

#[tokio::test]
async fn attaching_needs_an_unfiled_reservation_and_a_trip() {
    let tmp = tempfile::tempdir().unwrap();
    fixture(tmp.path());
    solo_hotel(tmp.path());

    // Already on a trip.
    let body = r#"{"reservation": "2026/hotel-alegria-h-55120.json", "trip": "2026-05-lisbon"}"#;
    let (status, value) = json_body(app(tmp.path()), "POST", "/api/v1/unfiled/attach", body).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(
        value["error"],
        "no such unfiled reservation: 2026/hotel-alegria-h-55120.json"
    );

    let body = r#"{"reservation": "2026/hotel-solo-h-42.json", "trip": "nope"}"#;
    let (status, value) = json_body(app(tmp.path()), "POST", "/api/v1/unfiled/attach", body).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(value["error"], "no such trip: nope");
}

#[tokio::test]
async fn an_unfiled_reservation_becomes_a_trip_of_its_own() {
    let tmp = tempfile::tempdir().unwrap();
    fixture(tmp.path());
    solo_hotel(tmp.path());

    let body = r#"{"reservation": "2026/hotel-solo-h-42.json"}"#;
    let (status, value) =
        json_body(app(tmp.path()), "POST", "/api/v1/unfiled/new-trip", body).await;
    assert_eq!(status, StatusCode::CREATED, "{value}");
    assert_eq!(
        value,
        serde_json::json!({
            "id": "2026-11-nowhere",
            "destinations": ["Nowhere"],
            "start": "2026-11-14",
            "end": "2026-11-16",
            "reservations": ["2026/hotel-solo-h-42.json"],
            "bookings": [{"reference": "H-42"}],
        })
    );
    assert_eq!(
        unfiled_sources(app(tmp.path()), "/api/v1/unfiled").await,
        Vec::<String>::new()
    );
}

#[tokio::test]
async fn a_new_trip_takes_the_fields_given() {
    let tmp = tempfile::tempdir().unwrap();
    fixture(tmp.path());
    solo_hotel(tmp.path());

    let body = r#"{
        "reservation": "2026/hotel-solo-h-42.json",
        "id": "2026-11-away",
        "name": "Weekend away",
        "start": "2026-11-13",
        "end": "2026-11-16"
    }"#;
    let (status, value) =
        json_body(app(tmp.path()), "POST", "/api/v1/unfiled/new-trip", body).await;
    assert_eq!(status, StatusCode::CREATED, "{value}");
    assert_eq!(value["id"], "2026-11-away");
    assert_eq!(value["name"], "Weekend away");
    assert_eq!(value["start"], "2026-11-13");
    assert_eq!(
        value["reservations"],
        serde_json::json!(["2026/hotel-solo-h-42.json"])
    );
}

#[tokio::test]
async fn a_new_trip_refuses_an_id_in_use_or_a_bad_one() {
    let tmp = tempfile::tempdir().unwrap();
    fixture(tmp.path());
    solo_hotel(tmp.path());

    let body = r#"{"reservation": "2026/hotel-solo-h-42.json", "id": "2026-05-lisbon"}"#;
    let (status, value) =
        json_body(app(tmp.path()), "POST", "/api/v1/unfiled/new-trip", body).await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(value["error"], "trip 2026-05-lisbon already exists");

    let body = r#"{"reservation": "2026/hotel-solo-h-42.json", "id": "../x"}"#;
    let (status, _) = json_body(app(tmp.path()), "POST", "/api/v1/unfiled/new-trip", body).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);

    let (_, trip) = get_json(app(tmp.path()), "/api/v1/trips/2026-05-lisbon").await;
    assert_eq!(trip["reservations"].as_array().unwrap().len(), 3);
}

#[tokio::test]
async fn a_dismissed_reservation_is_listed_apart_and_can_be_restored() {
    let tmp = tempfile::tempdir().unwrap();
    fixture(tmp.path());
    solo_hotel(tmp.path());

    let body = r#"{"reservation": "2026/hotel-solo-h-42.json"}"#;
    let (status, _) = json_body(app(tmp.path()), "POST", "/api/v1/unfiled/dismiss", body).await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    assert!(
        tmp.path()
            .join("reservations/2026/hotel-solo-h-42.json")
            .exists(),
        "dismissing must not delete the reservation"
    );

    assert_eq!(
        unfiled_sources(app(tmp.path()), "/api/v1/unfiled").await,
        Vec::<String>::new()
    );
    let (status, value) = get_json(app(tmp.path()), "/api/v1/unfiled/dismissed").await;
    assert_eq!(status, StatusCode::OK);
    let items = value.as_array().unwrap();
    assert_eq!(items.len(), 1);
    assert_eq!(items[0]["source"], "2026/hotel-solo-h-42.json");
    assert_eq!(
        items[0]["segments"][0]["summary"],
        "Stay at Hotel Solo in Nowhere"
    );

    let (status, _) = json_body(app(tmp.path()), "POST", "/api/v1/unfiled/restore", body).await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    assert_eq!(
        unfiled_sources(app(tmp.path()), "/api/v1/unfiled").await,
        vec!["2026/hotel-solo-h-42.json"]
    );
    assert_eq!(
        unfiled_sources(app(tmp.path()), "/api/v1/unfiled/dismissed").await,
        Vec::<String>::new()
    );
}

#[tokio::test]
async fn a_dismissed_reservation_gone_from_the_archive_has_no_segments() {
    let tmp = tempfile::tempdir().unwrap();
    fixture(tmp.path());
    solo_hotel(tmp.path());

    let body = r#"{"reservation": "2026/hotel-solo-h-42.json"}"#;
    json_body(app(tmp.path()), "POST", "/api/v1/unfiled/dismiss", body).await;
    fs::remove_file(tmp.path().join("reservations/2026/hotel-solo-h-42.json")).unwrap();

    let (_, value) = get_json(app(tmp.path()), "/api/v1/unfiled/dismissed").await;
    assert_eq!(
        value,
        serde_json::json!([{"source": "2026/hotel-solo-h-42.json", "segments": []}])
    );
}

#[tokio::test]
async fn only_unfiled_reservations_are_dismissed_and_only_dismissed_ones_restored() {
    let tmp = tempfile::tempdir().unwrap();
    fixture(tmp.path());
    solo_hotel(tmp.path());

    let body = r#"{"reservation": "2026/hotel-alegria-h-55120.json"}"#;
    let (status, value) = json_body(app(tmp.path()), "POST", "/api/v1/unfiled/dismiss", body).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(
        value["error"],
        "no such unfiled reservation: 2026/hotel-alegria-h-55120.json"
    );

    let body = r#"{"reservation": "2026/hotel-solo-h-42.json"}"#;
    let (status, value) = json_body(app(tmp.path()), "POST", "/api/v1/unfiled/restore", body).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(
        value["error"],
        "no such dismissed reservation: 2026/hotel-solo-h-42.json"
    );
}

/// A GET with the given `If-None-Match`, returning the status, the
/// `ETag` and `Cache-Control` sent back, and the body.
async fn conditional_get(
    app: axum::Router,
    uri: &str,
    if_none_match: Option<&str>,
) -> (StatusCode, Option<String>, Option<String>, Vec<u8>) {
    let mut req = Request::builder().method("GET").uri(uri);
    if let Some(tag) = if_none_match {
        req = req.header(header::IF_NONE_MATCH, tag);
    }
    let response = app.oneshot(req.body(Body::empty()).unwrap()).await.unwrap();
    let status = response.status();
    let get = |name| {
        response
            .headers()
            .get(name)
            .map(|v: &header::HeaderValue| v.to_str().unwrap().to_string())
    };
    let etag = get(header::ETAG);
    let cache_control = get(header::CACHE_CONTROL);
    let body = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap()
        .to_vec();
    (status, etag, cache_control, body)
}

#[tokio::test]
async fn api_gets_carry_a_body_hash_etag() {
    let tmp = tempfile::tempdir().unwrap();
    fixture(tmp.path());
    let trip = r#"{"id": "2027-01-japan", "start": "2027-01-05", "end": "2027-01-15"}"#;
    json_body(app(tmp.path()), "POST", "/api/v1/trips", trip).await;
    for uri in [
        "/api/v1/trips",
        "/api/v1/trips/2027-01-japan",
        "/api/v1/reservations",
        "/api/v1/unfiled",
        "/api/v1/stats",
    ] {
        let (status, etag, cache_control, body) = conditional_get(app(tmp.path()), uri, None).await;
        assert_eq!(status, StatusCode::OK, "{uri}");
        assert_eq!(etag, Some(wayfare::etag::etag(&body)), "{uri}");
        assert_eq!(cache_control.as_deref(), Some("no-cache"), "{uri}");
    }
}

#[tokio::test]
async fn a_matching_if_none_match_is_not_modified() {
    let tmp = tempfile::tempdir().unwrap();
    fixture(tmp.path());
    let (_, etag, _, _) = conditional_get(app(tmp.path()), "/api/v1/trips", None).await;
    let etag = etag.unwrap();

    for header in [
        etag.clone(),
        format!("W/{etag}"),
        format!("\"other\", {etag}"),
        "*".to_string(),
    ] {
        let (status, sent, _, body) =
            conditional_get(app(tmp.path()), "/api/v1/trips", Some(&header)).await;
        assert_eq!(status, StatusCode::NOT_MODIFIED, "{header}");
        assert_eq!(sent.as_deref(), Some(etag.as_str()), "{header}");
        assert_eq!(body, b"", "{header}");
    }
}

#[tokio::test]
async fn a_stale_if_none_match_gets_the_body() {
    let tmp = tempfile::tempdir().unwrap();
    fixture(tmp.path());
    let (_, etag, _, expected) = conditional_get(app(tmp.path()), "/api/v1/trips", None).await;

    let (status, sent, _, body) =
        conditional_get(app(tmp.path()), "/api/v1/trips", Some("\"stale\"")).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(sent, etag);
    assert_eq!(body, expected);
}

#[tokio::test]
async fn the_etag_changes_with_the_data() {
    let tmp = tempfile::tempdir().unwrap();
    fixture(tmp.path());
    let (_, before, _, _) = conditional_get(app(tmp.path()), "/api/v1/trips", None).await;
    let before = before.unwrap();

    let trip = r#"{"id": "2027-01-japan", "start": "2027-01-05", "end": "2027-01-15"}"#;
    json_body(app(tmp.path()), "POST", "/api/v1/trips", trip).await;

    let (status, after, _, body) =
        conditional_get(app(tmp.path()), "/api/v1/trips", Some(&before)).await;
    assert_eq!(status, StatusCode::OK);
    assert_ne!(after.as_deref(), Some(before.as_str()));
    assert!(!body.is_empty());
}

#[tokio::test]
async fn errors_and_writes_carry_no_etag() {
    let tmp = tempfile::tempdir().unwrap();
    let (status, etag, _, _) =
        conditional_get(app(tmp.path()), "/api/v1/trips/no-such-trip", Some("*")).await;
    assert_eq!((status, etag), (StatusCode::NOT_FOUND, None));

    let trip = r#"{"id": "2027-01-japan", "start": "2027-01-05", "end": "2027-01-15"}"#;
    let response = app(tmp.path())
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/v1/trips")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(trip))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::CREATED);
    assert_eq!(response.headers().get(header::ETAG), None);
}

/// A timed booking says how long it lasts between its real instants,
/// a stay how many nights, and a booking without times says neither.
#[tokio::test]
async fn reservations_say_how_long_they_last() {
    let tmp = tempfile::tempdir().unwrap();
    fixture(tmp.path());
    write(
        tmp.path(),
        "reservations/2026/coliseu-e-1.json",
        br#"{"@type":"EventReservation","reservationNumber":"E-1",
            "reservationFor":{"name":"Beethoven 9",
              "startDate":"2026-05-16",
              "location":{"name":"Coliseu","address":{"addressLocality":"Lisbon"}}}}"#,
    );
    let (status, value) = get_json(app(tmp.path()), "/api/v1/reservations").await;
    assert_eq!(status, StatusCode::OK);
    let lengths: Vec<(&str, Option<&serde_json::Value>, Option<&serde_json::Value>)> = value
        .as_array()
        .unwrap()
        .iter()
        .map(|r| {
            (
                r["source"].as_str().unwrap(),
                r.get("duration_minutes"),
                r.get("nights"),
            )
        })
        .collect();
    assert_eq!(
        lengths,
        vec![
            (
                "2026/hotel-alegria-h-55120.json",
                None,
                Some(&serde_json::json!(3))
            ),
            (
                "2026/klm-xk9p2r-2026-05-14.json",
                Some(&serde_json::json!(205)),
                None
            ),
            ("2026/coliseu-e-1.json", None, None),
            (
                "2026/klm-xk9p2r-2026-05-17.json",
                Some(&serde_json::json!(195)),
                None
            ),
        ]
    );
}
