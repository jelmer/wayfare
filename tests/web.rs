//! End-to-end test of the HTTP surface, driven against a directory
//! laid out the way mailsift files its artifacts.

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

/// A return flight to Lisbon with a hotel, a dinner and one boarding
/// pass: the shape mailsift produces for an ordinary trip.
fn fixture(root: &Path) {
    write(
        root,
        "reservations/2026/klm-xk9p2r-2026-05-14.json",
        br#"{"@type":"FlightReservation","reservationNumber":"XK9P2R",
            "underName":[{"@type":"Person","name":"Jelmer Vernooij"},
                         {"@type":"Person","name":"Ada Lovelace"}],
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
            "underName":[{"@type":"Person","name":"Jelmer Vernooij"},
                         {"@type":"Person","name":"Ada Lovelace"}],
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

/// One app whose CSRF secret stays put across several requests, which
/// is what lets a test fetch a token and then use it. A fresh `app()`
/// per call would generate a new secret each time and reject its own
/// token.
fn session(root: &Path) -> axum::Router {
    app_based(root, "")
}

fn app_based(root: &Path, base_path: &str) -> axum::Router {
    router(AppState {
        trips_dir: Some(root.join("trips")),
        reservations_dir: Some(root.join("reservations")),
        tickets_dir: Some(root.join("tickets")),
        grouping: Grouper::default(),
        user: Default::default(),
        base_path: base_path.to_string(),
        csrf: Default::default(),
        flight_status: None,
        geocode: Default::default(),
        ticket_image_cache: wayfare::ticket_image::Cache::in_dir(root.join("ticket-images")),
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

async fn get_text_with(app: axum::Router, uri: &str) -> (StatusCode, String) {
    let (status, body, _) = get_with(app, uri).await;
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
    assert!(body.contains("/trip/2026-05-lisbon"), "{body}");
}

#[tokio::test]
async fn trip_page_shows_every_segment_on_its_day() {
    let tmp = tempfile::tempdir().unwrap();
    fixture(tmp.path());

    let (status, body) = get_text(tmp.path(), "/trip/2026-05-lisbon").await;
    assert_eq!(status, StatusCode::OK);
    assert!(body.contains("Thursday 14 May 2026"), "{body}");
    assert!(body.contains("Sunday 17 May 2026"), "{body}");
    assert!(body.contains("KL1023: AMS to LIS"), "{body}");
    assert!(body.contains("KL1698: LIS to AMS"), "{body}");
    assert!(body.contains("Stay at Hotel Alegria"), "{body}");
    assert!(body.contains("Rua Garrett 12, Lisbon"), "{body}");
    assert!(body.contains("XK9P2R"), "{body}");
}

/// Enriched fields - seat, cabin, price, room counts - show up on
/// the timeline and in the totals panel.
#[tokio::test]
async fn enriched_fields_reach_the_page() {
    let tmp = tempfile::tempdir().unwrap();
    fixture(tmp.path());
    write(
        tmp.path(),
        "reservations/2026/train-2026-05-14.json",
        br#"{"@type":"TrainReservation","reservationNumber":"HZJQMT",
            "totalPrice":{"price":108.00,"priceCurrency":"EUR"},
            "ticketedSeat":{"seatNumber":"43","seatSection":"4","seatingType":"Standard"},
            "reservationFor":{"@type":"TrainTrip",
              "provider":{"@type":"Organization","name":"Eurostar"},
              "departureStation":{"name":"London St Pancras"},
              "arrivalStation":{"name":"Rotterdam Centraal"},
              "departureTime":"2026-05-14T18:04:00+01:00",
              "arrivalTime":"2026-05-14T22:32:00+02:00"}}"#,
    );

    let (_, body) = get_text(tmp.path(), "/trip/2026-05-lisbon").await;
    assert!(body.contains("Seat 43 (Coach 4, Standard)"), "{body}");
    assert!(body.contains("\u{20ac}108"), "no euro price: {body}");

    let (_, index) = get_text(tmp.path(), "/").await;
    // Totals panel picks up the €108, still under a Cost row.
    assert!(index.contains("Cost"), "{index}");
    assert!(index.contains("\u{20ac}108"), "{index}");
}

/// A booking made for a party lists every traveller once on the trip
/// page, and gathers the shared PNR's legs under one entry.
/// A ticket's barcode and download link, from the reservation rather
/// than a filed blob, show on its segment.
#[tokio::test]
async fn ticket_tokens_and_links_reach_the_page() {
    let tmp = tempfile::tempdir().unwrap();
    write(
        tmp.path(),
        "reservations/2026/flix-336.json",
        br#"{"@type":"BusReservation","reservationNumber":"336",
            "reservedTicket":[{"@type":"Ticket","ticketToken":"qrCode:ABC123",
                               "downloadUrl":"https://flix.example/t/336.pdf"}],
            "reservationFor":{"@type":"BusTrip",
              "departureBusStop":{"name":"Donostia"},"arrivalBusStop":{"name":"Bayonne"},
              "departureTime":"2026-08-15T19:15:00+02:00"}}"#,
    );
    let (status, index) = get_text(tmp.path(), "/").await;
    assert_eq!(status, StatusCode::OK);
    let id = index
        .split("/trip/")
        .nth(1)
        .and_then(|rest| rest.split('"').next())
        .expect("a trip link");

    let (status, body) = get_text(tmp.path(), &format!("/trip/{id}")).await;
    assert_eq!(status, StatusCode::OK);
    assert!(
        body.contains(
            "<a href=\"https://flix.example/t/336.pdf\" rel=noreferrer>Download ticket</a>"
        ),
        "{body}"
    );
    assert!(
        body.contains("<details class=barcode><summary>Show QR code</summary><svg "),
        "{body}"
    );
}

/// A ticket the booking links to shows inline: from the vendor until
/// wayfare has a copy, and then from that.
#[tokio::test]
async fn linked_tickets_show_once_cached() {
    let tmp = tempfile::tempdir().unwrap();
    let barcode = "https://ticket.example/barcode/GGGGGG/a?s=sig";
    write(
        tmp.path(),
        "reservations/2026/eurostar-gggggg-outbound-9152.json",
        format!(
            r#"{{"@type":"TrainReservation","reservationNumber":"eurostar-GGGGGG-outbound",
                "reservedTicket":{{"@type":"Ticket","ticketToken":"{barcode}"}},
                "reservationFor":{{"@type":"TrainTrip","trainNumber":"9152",
                  "departureStation":{{"name":"Alpha"}},"arrivalStation":{{"name":"Beta"}},
                  "departureTime":"2026-10-15T18:04:00+01:00"}}}}"#
        )
        .as_bytes(),
    );
    let trip_page = || async {
        let (_, index) = get_text(tmp.path(), "/").await;
        let id = index
            .split("/trip/")
            .nth(1)
            .and_then(|rest| rest.split('"').next())
            .expect("a trip link")
            .to_string();
        get_text(tmp.path(), &format!("/trip/{id}")).await.1
    };

    // Not cached: the browser fetches it from the vendor.
    let body = trip_page().await;
    assert!(
        body.contains(&format!(
            "<details class=barcode><summary>Show ticket</summary>\
             <img src=\"{barcode}\" alt=\"Ticket\" referrerpolicy=no-referrer>\
             <a href=\"{barcode}\" rel=noreferrer>Open</a></details>"
        )),
        "{body}"
    );

    let cache = wayfare::ticket_image::Cache::in_dir(tmp.path().join("ticket-images"));
    let cached = cache.store(barcode, "image/png", b"\x89PNG").unwrap();
    let body = trip_page().await;
    assert!(
        body.contains(&format!(
            "<details class=barcode><summary>Show ticket</summary><img src=\"/ticket/{}\" alt=\"Ticket\"></details>",
            cached.slug
        )),
        "{body}"
    );
    let (status, image, content_type) = get(tmp.path(), &format!("/ticket/{}", cached.slug)).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(image, b"\x89PNG");
    assert_eq!(content_type.as_deref(), Some("image/png"));
}

#[tokio::test]
async fn trip_page_shows_the_party_and_the_bookings() {
    let tmp = tempfile::tempdir().unwrap();
    fixture(tmp.path());

    let app = router(AppState {
        trips_dir: Some(tmp.path().join("trips")),
        reservations_dir: Some(tmp.path().join("reservations")),
        tickets_dir: Some(tmp.path().join("tickets")),
        grouping: Grouper::default(),
        user: wayfare::config::User {
            names: vec!["Jelmer".to_string()],
            emails: Vec::new(),
        },
        base_path: String::new(),
        csrf: Default::default(),
        flight_status: None,
        geocode: Default::default(),
        ticket_image_cache: Default::default(),
    });
    let (status, body) = get_text_with(app, "/trip/2026-05-lisbon").await;
    assert_eq!(status, StatusCode::OK);
    // With Jelmer configured as the user, the subtitle names them
    // separately from Ada.
    assert!(
        body.contains("<span class=you>You</span>"),
        "you line missing: {body}"
    );
    assert!(
        body.contains("<span class=others>Also travelling: Ada Lovelace</span>"),
        "others line missing: {body}"
    );
    // The bookings panel gathers a shared PNR's legs into one entry,
    // rather than repeating the reference row for each leg.
    let bookings_panel = body
        .split_once("<h2>Bookings</h2>")
        .expect("bookings header missing")
        .1
        .split_once("<h2>")
        .map(|(before, _)| before)
        .unwrap_or_else(|| body.split_once("<h2>Bookings</h2>").unwrap().1);
    assert_eq!(
        bookings_panel.matches("Ref <code>XK9P2R</code>").count(),
        1,
        "PNR should appear once in the bookings panel: {bookings_panel}"
    );
    assert!(
        bookings_panel.contains("KL1023: AMS to LIS"),
        "outbound leg missing: {bookings_panel}"
    );
    assert!(
        bookings_panel.contains("KL1698: LIS to AMS"),
        "return leg missing: {bookings_panel}"
    );
}

/// A segment booked entirely for someone else is hidden by default
/// and can be revealed by following the "Show N bookings" link.
#[tokio::test]
async fn other_travellers_bookings_hide_and_reveal() {
    let tmp = tempfile::tempdir().unwrap();
    fixture(tmp.path());
    // Add a dinner booked for Ada only, on the same trip.
    write(
        tmp.path(),
        "reservations/2026/adas-dinner.json",
        br#"{"@type":"FoodEstablishmentReservation","reservationNumber":"DIN1",
            "underName":{"@type":"Person","name":"Ada Lovelace"},
            "startTime":"2026-05-15T19:00:00Z",
            "reservationFor":{"name":"Taberna","address":{"addressLocality":"Lisbon"}}}"#,
    );

    let make_app = || {
        router(AppState {
            trips_dir: Some(tmp.path().join("trips")),
            reservations_dir: Some(tmp.path().join("reservations")),
            tickets_dir: Some(tmp.path().join("tickets")),
            grouping: Grouper::default(),
            user: wayfare::config::User {
                names: vec!["Jelmer".to_string()],
                emails: Vec::new(),
            },
            base_path: String::new(),
            csrf: Default::default(),
            flight_status: None,
            geocode: Default::default(),
            ticket_image_cache: Default::default(),
        })
    };

    // Default view: Ada's dinner is hidden, and the page offers to
    // reveal it.
    let (_, body) = get_text_with(make_app(), "/trip/2026-05-lisbon").await;
    assert!(
        !body.contains("Taberna"),
        "Ada-only booking should be hidden by default: {body}"
    );
    assert!(
        body.contains("Show 1 booking for other travellers"),
        "reveal link missing: {body}"
    );

    // With ?others=1 the dinner reappears, styled as for-others.
    let (_, body) = get_text_with(make_app(), "/trip/2026-05-lisbon?others=1").await;
    assert!(
        body.contains("Taberna"),
        "dinner missing when revealed: {body}"
    );
    assert!(
        body.contains("class=\"segment food for-others\""),
        "for-others class missing: {body}"
    );
    assert!(
        body.contains("For: Ada Lovelace"),
        "traveller label missing: {body}"
    );
    assert!(
        body.contains("Hide other travellers' bookings"),
        "hide link missing: {body}"
    );
}

/// A ticket whose under_name doesn't match the configured user is
/// flagged so it doesn't read as the user's own ticket.
#[tokio::test]
async fn a_ticket_for_someone_else_is_labelled() {
    let tmp = tempfile::tempdir().unwrap();
    fixture(tmp.path());
    // A ticket sidecar for Ada, attached to the shared outbound
    // booking reference so it appears against that segment.
    write(
        tmp.path(),
        "tickets/2026/klm-kl1023-2026-05-14-ada.meta.json",
        br#"{"slug":"klm-kl1023-2026-05-14-ada",
            "file":"klm-kl1023-2026-05-14-ada.pdf",
            "contentType":"application/pdf","reservationNumber":"XK9P2R",
            "underName":"Ada Lovelace","provider":"KLM"}"#,
    );
    write(
        tmp.path(),
        "tickets/2026/klm-kl1023-2026-05-14-ada.pdf",
        b"%PDF ada",
    );

    let app = router(AppState {
        trips_dir: Some(tmp.path().join("trips")),
        reservations_dir: Some(tmp.path().join("reservations")),
        tickets_dir: Some(tmp.path().join("tickets")),
        grouping: Grouper::default(),
        user: wayfare::config::User {
            names: vec!["Jelmer".to_string()],
            emails: Vec::new(),
        },
        base_path: String::new(),
        csrf: Default::default(),
        flight_status: None,
        geocode: Default::default(),
        ticket_image_cache: Default::default(),
    });
    let (_, body) = get_text_with(app, "/trip/2026-05-lisbon?others=1").await;
    assert!(
        body.contains("<li class=for-others><a href=\"/ticket/klm-kl1023-2026-05-14-ada\""),
        "ada's ticket should carry the for-others class: {body}"
    );
    assert!(
        body.contains("(for Ada Lovelace)"),
        "ada's ticket should be labelled with her name: {body}"
    );
    // The user's own ticket stays unadorned.
    assert!(
        body.contains("<li><a href=\"/ticket/klm-kl1023-2026-05-14\""),
        "jelmer's ticket should still render normally: {body}"
    );
}

/// The boarding pass names the outbound flight, so it belongs to that
/// leg alone even though both legs share the booking reference.
#[tokio::test]
async fn the_boarding_pass_appears_once() {
    let tmp = tempfile::tempdir().unwrap();
    fixture(tmp.path());

    let (_, body) = get_text(tmp.path(), "/trip/2026-05-lisbon").await;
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
async fn trip_ical_serves_a_calendar_feed() {
    let tmp = tempfile::tempdir().unwrap();
    fixture(tmp.path());

    let (status, body, content_type) = get(tmp.path(), "/trip/2026-05-lisbon/ical").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        content_type.as_deref(),
        Some("text/calendar; charset=utf-8")
    );
    let text = String::from_utf8(body).unwrap();
    assert!(text.starts_with("BEGIN:VCALENDAR"), "{text}");
    assert!(text.contains("BEGIN:VEVENT"), "{text}");
    // The Lisbon return flight and the hotel should each show up.
    assert!(text.contains("SUMMARY:KL1023: AMS to LIS"), "{text}");
    assert!(text.contains("SUMMARY:Stay at Hotel Alegria"), "{text}");
}

#[tokio::test]
async fn trip_ical_for_a_missing_trip_is_not_found() {
    let tmp = tempfile::tempdir().unwrap();
    fixture(tmp.path());
    let (status, _, _) = get(tmp.path(), "/trip/nope/ical").await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn the_trip_page_links_to_the_ical_feed() {
    let tmp = tempfile::tempdir().unwrap();
    fixture(tmp.path());
    let (_, body) = get_text(tmp.path(), "/trip/2026-05-lisbon").await;
    assert!(
        body.contains(r#"href="/trip/2026-05-lisbon/ical""#),
        "{body}"
    );
}

/// A vendor's `action` / `potentialAction` (Ticketmaster's
/// ViewAction, a hotel's ViewBooking) renders as a link on the
/// segment so you can jump to your booking or the ticket PDF.
#[tokio::test]
async fn action_urls_render_as_segment_links() {
    let tmp = tempfile::tempdir().unwrap();
    fixture(tmp.path());
    write(
        tmp.path(),
        "reservations/2026/opeth-99.json",
        br#"{"@type":"EventReservation","reservationNumber":"99",
            "action":{"@type":"ViewAction","name":"View My Tickets",
              "url":"https://www.ticketmaster.nl/myAccount/upcomingEvents"},
            "reservationFor":{"@type":"Event","name":"Opeth",
              "startDate":"2026-05-15T19:45:00+02:00"}}"#,
    );
    let (_, body) = get_text(tmp.path(), "/trip/2026-05-lisbon").await;
    assert!(
        body.contains("View My Tickets"),
        "action label missing: {body}"
    );
    assert!(
        body.contains("https://www.ticketmaster.nl/myAccount/upcomingEvents"),
        "action URL missing: {body}"
    );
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

/// The Totals panel on the index sums the fixture's return flight
/// and its nights, and names the countries the flights touched.
#[tokio::test]
async fn index_shows_totals_across_the_trips() {
    let tmp = tempfile::tempdir().unwrap();
    fixture(tmp.path());

    let (status, body) = get_text(tmp.path(), "/").await;
    assert_eq!(status, StatusCode::OK);
    assert!(body.contains("Totals"), "{body}");
    // The fixture is a return AMS-LIS: two flights, roughly 3700 km,
    // and no trains.
    assert!(body.contains("<dt>Flights</dt><dd>2, 3"), "flights: {body}");
    assert!(body.contains("<dt>Trains</dt><dd>0</dd>"), "trains: {body}");
    assert!(body.contains("NL"), "countries: {body}");
    assert!(body.contains("PT"), "countries: {body}");
}

/// Past trips are listed under their year, each year opening with a
/// summary of the trips in it.
#[tokio::test]
async fn past_trips_are_grouped_by_year_with_a_summary() {
    let tmp = tempfile::tempdir().unwrap();
    fixture(tmp.path());

    let (status, body) = get_text(tmp.path(), "/").await;
    assert_eq!(status, StatusCode::OK);
    let past = body.split("<h2>Past</h2>").nth(1).expect("a past section");
    let year = past
        .find("<h3 class=year>2026</h3>")
        .expect("a year heading");
    let summary = past[year..]
        .split("<p class=year-summary>")
        .nth(1)
        .and_then(|rest| rest.split("</p>").next())
        .expect("a year summary");
    // The fixture: one return AMS-LIS trip, 14 to 17 May.
    assert!(
        summary.starts_with("1 trip · 4 days away · 3 nights · 2 flights · 3"),
        "{summary}"
    );
    assert!(summary.ends_with(" km · 2 countries"), "{summary}");
    assert!(past[year..].contains("Trip to Lisbon"), "{body}");
}

/// The fixture's trip is four calendar days in May 2026, all in one
/// year, so only the monthly chart appears.
#[tokio::test]
async fn index_charts_days_away() {
    let tmp = tempfile::tempdir().unwrap();
    fixture(tmp.path());

    let (status, body) = get_text(tmp.path(), "/").await;
    assert_eq!(status, StatusCode::OK);
    assert!(body.contains("<h2>Days away</h2>"), "{body}");
    assert!(body.contains("Per month"), "{body}");
    assert!(!body.contains("Per year"), "{body}");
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

    let (_, body) = get_text(tmp.path(), "/trip/2026-05-lisbon").await;
    assert!(!body.contains("<script>alert(1)</script>"), "{body}");
    assert!(
        body.contains("&lt;script&gt;alert(1)&lt;/script&gt;"),
        "{body}"
    );
}

/// A connection through a hub gets a layover row between the two
/// flights, the way tripit shows it.
#[tokio::test]
async fn a_connection_shows_the_layover_between_flights() {
    let tmp = tempfile::tempdir().unwrap();
    write(
        tmp.path(),
        "reservations/2026/kl-out-2026-07-10.json",
        br#"{"@type":"FlightReservation","reservationNumber":"CX1",
            "reservationFor":{"flightNumber":"1023",
              "airline":{"iataCode":"KL","name":"KLM"},
              "departureAirport":{"iataCode":"LHR"},
              "arrivalAirport":{"iataCode":"AMS"},
              "departureTime":"2026-07-10T07:00:00+01:00",
              "arrivalTime":"2026-07-10T09:15:00+02:00"}}"#,
    );
    write(
        tmp.path(),
        "reservations/2026/kl-onward-2026-07-10.json",
        br#"{"@type":"FlightReservation","reservationNumber":"CX1",
            "reservationFor":{"flightNumber":"877",
              "airline":{"iataCode":"KL","name":"KLM"},
              "departureAirport":{"iataCode":"AMS"},
              "arrivalAirport":{"iataCode":"NRT"},
              "departureTime":"2026-07-10T12:30:00+02:00",
              "arrivalTime":"2026-07-11T07:20:00+09:00"}}"#,
    );

    let (status, index) = get_text(tmp.path(), "/").await;
    assert_eq!(status, StatusCode::OK);
    let marker = "/trip/";
    let start = index.find(marker).expect("a trip link") + marker.len();
    let end = index[start..].find('"').expect("terminated href") + start;
    let id = &index[start..end];

    let (status, body) = get_text(tmp.path(), &format!("/trip/{id}")).await;
    assert_eq!(status, StatusCode::OK);
    assert!(body.contains("3h 15m in AMS"), "{body}");
}

/// Check-in and check-out arrive as bare dates, so the timeline must
/// not print an invented "00:00" against the stay.
#[tokio::test]
async fn a_date_only_stay_shows_no_invented_time() {
    let tmp = tempfile::tempdir().unwrap();
    fixture(tmp.path());

    let (_, body) = get_text(tmp.path(), "/trip/2026-05-lisbon").await;
    assert!(body.contains("all day - 17 May"), "{body}");
    assert!(!body.contains("00:00"), "{body}");
}

fn upcoming_flight_with_checkin(root: &Path) {
    write(
        root,
        "reservations/2099/tap-ab12cd.json",
        br#"{"@type":"FlightReservation","reservationNumber":"AB12CD",
            "checkinUrl":"https://www.flytap.com/check-in",
            "url":"https://www.flytap.com/check-in",
            "potentialAction":{"@type":"ViewAction","name":"Check in now",
              "url":"https://www.flytap.com/check-in"},
            "reservationFor":{"@type":"Flight","flightNumber":"1234",
              "departureAirport":{"iataCode":"AMS"},
              "arrivalAirport":{"iataCode":"LIS"},
              "departureTime":"2099-05-14T07:25:00+02:00",
              "arrivalTime":"2099-05-14T09:50:00+01:00",
              "webCheckinTime":"2099-05-13T05:25:00Z"}}"#,
    );
}

#[tokio::test]
async fn an_upcoming_flight_links_to_check_in() {
    let tmp = tempfile::tempdir().unwrap();
    upcoming_flight_with_checkin(tmp.path());

    let (status, body) = get_text(tmp.path(), "/trip/2099-05-lis").await;
    assert_eq!(status, StatusCode::OK);
    assert!(
        body.contains(
            "<span class=notes><a href=\"https://www.flytap.com/check-in\" rel=noreferrer>\
             Check in</a> &middot; opens 13 May at 07:25</span>"
        ),
        "{body}"
    );
    assert_eq!(body.matches("https://www.flytap.com/check-in").count(), 1);

    let (status, body) = get_text(tmp.path(), "/reservation/2099/tap-ab12cd.json").await;
    assert_eq!(status, StatusCode::OK);
    assert!(
        body.contains("Check-in opens Wednesday 13 May 2099 at 07:25"),
        "{body}"
    );
    assert!(
        body.contains(
            "<div class=action-links><a class=action-link \
             href=\"https://www.flytap.com/check-in\" rel=noreferrer>Check in</a></div>"
        ),
        "{body}"
    );
}

#[tokio::test]
async fn a_past_flight_offers_no_check_in() {
    let tmp = tempfile::tempdir().unwrap();
    fixture(tmp.path());
    write(
        tmp.path(),
        "reservations/2026/klm-xk9p2r-2026-05-14.json",
        br#"{"@type":"FlightReservation","reservationNumber":"XK9P2R",
            "checkinUrl":"https://www.klm.com/check-in",
            "reservationFor":{"flightNumber":"1023",
              "airline":{"iataCode":"KL","name":"KLM"},
              "departureAirport":{"iataCode":"AMS"},
              "arrivalAirport":{"iataCode":"LIS"},
              "departureTime":"2026-05-14T07:25:00+02:00",
              "arrivalTime":"2026-05-14T09:50:00+01:00",
              "webCheckinTime":"2026-05-13T07:25:00+02:00"}}"#,
    );

    let (_, body) = get_text(tmp.path(), "/trip/2026-05-lisbon").await;
    assert!(!body.contains("klm.com/check-in"), "{body}");
    assert!(!body.contains("Check-in opens"), "{body}");
    let (_, body) = get_text(tmp.path(), "/reservation/2026/klm-xk9p2r-2026-05-14.json").await;
    assert!(!body.contains("klm.com/check-in"), "{body}");
    assert!(!body.contains("Check-in opens"), "{body}");
}

/// Behind `location /wayfare/`, nginx strips the prefix before
/// forwarding, so every generated link has to re-add it or the
/// browser navigates out of the mount point.
#[tokio::test]
async fn links_carry_the_base_path() {
    let tmp = tempfile::tempdir().unwrap();
    fixture(tmp.path());

    let (status, body, _) = get_with(app_based(tmp.path(), "/wayfare"), "/").await;
    assert_eq!(status, StatusCode::OK);
    let body = String::from_utf8(body).unwrap();
    assert!(
        body.contains(r#"href="/wayfare/trip/2026-05-lisbon""#),
        "{body}"
    );

    let (status, body, _) =
        get_with(app_based(tmp.path(), "/wayfare"), "/trip/2026-05-lisbon").await;
    assert_eq!(status, StatusCode::OK);
    let body = String::from_utf8(body).unwrap();
    assert!(body.contains(r#"href="/wayfare/""#), "{body}");
    assert!(
        body.contains(r#"href="/wayfare/ticket/klm-kl1023-2026-05-14""#),
        "{body}"
    );
}

/// Served at the root, links stay unprefixed.
#[tokio::test]
async fn links_are_bare_without_a_base_path() {
    let tmp = tempfile::tempdir().unwrap();
    fixture(tmp.path());

    let (_, body) = get_text(tmp.path(), "/").await;
    assert!(body.contains(r#"href="/trip/2026-05-lisbon""#), "{body}");
}

/// The CSRF token a rendered page carries, so a test can post the way
/// a browser would.
fn token_of(body: &str) -> String {
    let marker = "name=csrf value=\"";
    let start = body.find(marker).expect("a page with an edit form") + marker.len();
    let end = body[start..].find('"').expect("terminated value") + start;
    body[start..end].to_string()
}

/// A token from the app's own state, fetched the way a browser gets
/// one: by loading a page that has a form on it.
async fn token_from(app: &axum::Router, uri: &str) -> String {
    let (_, body, _) = get_with(app.clone(), uri).await;
    token_of(&String::from_utf8(body).unwrap())
}

/// POST a urlencoded form with a valid token, as a browser would:
/// load a page, take its token, submit it back to the same app.
async fn post(root: &Path, uri: &str, body: &str) -> (StatusCode, Option<String>) {
    let app = session(root);
    post_on(&app, uri, body).await
}

/// As `post`, but against an app the caller keeps, so several edits
/// can share one CSRF secret.
async fn post_on(app: &axum::Router, uri: &str, body: &str) -> (StatusCode, Option<String>) {
    let token = token_from(app, "/").await;
    let body = match body.is_empty() {
        true => format!("csrf={token}"),
        false => format!("{body}&csrf={token}"),
    };
    post_raw_on(app, uri, &body).await
}

/// POST exactly what is given, without adding a token.
async fn post_raw(root: &Path, uri: &str, body: &str) -> (StatusCode, Option<String>) {
    post_raw_on(&session(root), uri, body).await
}

async fn post_raw_on(app: &axum::Router, uri: &str, body: &str) -> (StatusCode, Option<String>) {
    let response = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri(uri)
                .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
                .body(Body::from(body.to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    let status = response.status();
    let location = response
        .headers()
        .get(header::LOCATION)
        .map(|v| v.to_str().unwrap().to_string());
    (status, location)
}

/// Storing an inferred trip writes a YAML file that survives a
/// rescan, which is the whole point of the store.
#[tokio::test]
async fn storing_a_trip_writes_it_to_disk() {
    let tmp = tempfile::tempdir().unwrap();
    fixture(tmp.path());

    let (status, location) = post(tmp.path(), "/trip/2026-05-lisbon/update", "").await;
    assert_eq!(status, StatusCode::SEE_OTHER);
    assert_eq!(location.as_deref(), Some("/trip/2026-05-lisbon"));

    let stored = fs::read_to_string(tmp.path().join("trips/2026-05-lisbon.yaml")).unwrap();
    assert!(stored.contains("id: 2026-05-lisbon"), "{stored}");
    assert!(
        stored.contains("2026/klm-xk9p2r-2026-05-14.json"),
        "{stored}"
    );
}

#[tokio::test]
async fn a_stored_name_shows_on_the_trip_list() {
    let tmp = tempfile::tempdir().unwrap();
    fixture(tmp.path());

    post(tmp.path(), "/trip/2026-05-lisbon/update", "").await;
    let (status, _) = post(
        tmp.path(),
        "/trip/2026-05-lisbon/update",
        "name=Holiday&destinations=Portugal&start=2026-05-14&end=2026-05-17",
    )
    .await;
    assert_eq!(status, StatusCode::SEE_OTHER);

    let (_, body) = get_text(tmp.path(), "/").await;
    assert!(body.contains("Holiday"), "{body}");
}

/// Deleting discards the name and dates; the bookings regroup, so a
/// trip like it reappears under its generated title.
#[tokio::test]
async fn deleting_a_trip_discards_its_edits() {
    let tmp = tempfile::tempdir().unwrap();
    fixture(tmp.path());

    post(tmp.path(), "/trip/2026-05-lisbon/update", "").await;
    post(
        tmp.path(),
        "/trip/2026-05-lisbon/update",
        "name=Holiday&start=2026-05-14&end=2026-05-17",
    )
    .await;

    let (status, location) = post(tmp.path(), "/trip/2026-05-lisbon/delete", "").await;
    assert_eq!(status, StatusCode::SEE_OTHER);
    assert_eq!(location.as_deref(), Some("/"));
    assert!(!tmp.path().join("trips/2026-05-lisbon.yaml").exists());

    // The trip is still there, inferred, under its generated name.
    let (_, body) = get_text(tmp.path(), "/").await;
    assert!(body.contains("Trip to Lisbon"), "{body}");
    assert!(!body.contains("Holiday"), "{body}");
}

#[tokio::test]
async fn an_unknown_trip_is_not_found_rather_than_a_server_error() {
    let tmp = tempfile::tempdir().unwrap();
    fixture(tmp.path());

    let (status, _) = post(tmp.path(), "/trip/nope/delete", "").await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

/// The move dropdown carries a "Create new trip" sentinel; picking
/// it splits the reservation out into a freshly generated trip
/// rather than filing it into an existing one.
#[tokio::test]
async fn move_to_new_trip_splits_the_reservation() {
    let tmp = tempfile::tempdir().unwrap();
    fixture(tmp.path());

    let app = session(tmp.path());
    post_on(&app, "/trip/2026-05-lisbon/update", "").await;

    let (status, location) = post_on(
        &app,
        "/move",
        "reservation=2026/hotel-alegria-h-55120.json&to=:new",
    )
    .await;
    assert_eq!(status, StatusCode::SEE_OTHER);
    let target = location.expect("redirect target");
    assert!(target.starts_with("/trip/2026-05-"), "{target}");
    let new_id = target.trim_start_matches("/trip/");
    assert!(
        tmp.path().join(format!("trips/{new_id}.yaml")).exists(),
        "split trip file missing: {new_id}"
    );
    let stored = fs::read_to_string(tmp.path().join("trips/2026-05-lisbon.yaml")).unwrap();
    assert!(
        !stored.contains("hotel-alegria-h-55120.json"),
        "hotel still on source trip: {stored}"
    );
}

/// The move popover carries one dropdown, with a "Create new trip"
/// option instead of a separate split form.
#[tokio::test]
async fn the_move_dropdown_offers_a_create_new_trip_option() {
    let tmp = tempfile::tempdir().unwrap();
    fixture(tmp.path());

    let (_, body) = get_text(tmp.path(), "/trip/2026-05-lisbon").await;
    assert!(
        body.contains(">Create new trip</option>"),
        "no create-new-trip option: {body}"
    );
    // The old separate split form is gone.
    assert!(
        !body.contains("action=\"/trip/2026-05-lisbon/split\""),
        "stale split form remains: {body}"
    );
}

/// The select carries a blank placeholder; submitting it shouldn't
/// be read as a trip named "".
#[tokio::test]
async fn moving_without_a_target_is_rejected() {
    let tmp = tempfile::tempdir().unwrap();
    fixture(tmp.path());

    let (status, _) = post(
        tmp.path(),
        "/move",
        "reservation=2026/klm-xk9p2r-2026-05-14.json&to=",
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
}

/// Removing a booking from a stored trip drops it from the record and
/// leaves the mail archive alone. If the trip loses its last booking,
/// it disappears and the redirect goes home rather than to a 404.
#[tokio::test]
async fn removing_a_reservation_takes_it_off_the_trip() {
    let tmp = tempfile::tempdir().unwrap();
    fixture(tmp.path());

    let app = session(tmp.path());
    post_on(&app, "/trip/2026-05-lisbon/update", "").await;

    let (status, location) = post_on(
        &app,
        "/trip/2026-05-lisbon/remove",
        "reservation=2026/hotel-alegria-h-55120.json",
    )
    .await;
    assert_eq!(status, StatusCode::SEE_OTHER);
    assert_eq!(location.as_deref(), Some("/trip/2026-05-lisbon"));

    let stored = fs::read_to_string(tmp.path().join("trips/2026-05-lisbon.yaml")).unwrap();
    assert!(
        !stored.contains("hotel-alegria-h-55120.json"),
        "reservation still stored: {stored}"
    );
    assert!(
        tmp.path()
            .join("reservations/2026/hotel-alegria-h-55120.json")
            .exists(),
        "mail archive should be untouched"
    );
}

/// The trip page renders one icon-only button per action rather than a
/// full inline form: no `<select name=to>` in the timeline, no split
/// input either. The forms still exist, just tucked into a popover.
#[tokio::test]
async fn segment_actions_are_icons_not_inline_forms() {
    let tmp = tempfile::tempdir().unwrap();
    fixture(tmp.path());
    // A second stored trip so the Move popover has a target to offer.
    write(
        tmp.path(),
        "reservations/2026/other-2026-08-01.json",
        br#"{"@type":"FlightReservation","reservationNumber":"OTH",
            "reservationFor":{"flightNumber":"1",
              "airline":{"iataCode":"KL","name":"KLM"},
              "departureAirport":{"iataCode":"AMS"},
              "arrivalAirport":{"iataCode":"CDG"},
              "departureTime":"2026-08-01T09:00:00+02:00",
              "arrivalTime":"2026-08-01T10:15:00+02:00"}}"#,
    );
    post(tmp.path(), "/trip/2026-05-lisbon/update", "").await;

    let (status, body) = get_text(tmp.path(), "/trip/2026-05-lisbon").await;
    assert_eq!(status, StatusCode::OK);
    assert!(body.contains("class=actions"), "no icon row: {body}");
    assert!(
        body.contains("<details class=popover>"),
        "no popover wrapper: {body}"
    );
    // The popover carries the Move and Remove forms; the timeline
    // itself no longer holds a bare Move-to select.
    assert!(body.contains("action=\"/move\""), "{body}");
    assert!(
        body.contains("action=\"/trip/2026-05-lisbon/remove\""),
        "{body}"
    );
    // The old bare-inline form should be gone from the segments.
    assert!(!body.contains("class=inline"), "{body}");
    assert!(!body.contains("Move to..."), "{body}");
}

/// The trip-metadata form now lives in an Edit popover in the header
/// rather than a panel below the timeline. The old panel is gone.
#[tokio::test]
async fn trip_editing_is_a_header_popover() {
    let tmp = tempfile::tempdir().unwrap();
    fixture(tmp.path());

    let (_, body) = get_text(tmp.path(), "/trip/2026-05-lisbon").await;
    assert!(body.contains("aria-label=\"Edit\""), "no edit icon: {body}");
    assert!(
        body.contains("action=\"/trip/2026-05-lisbon/update\""),
        "no edit form: {body}"
    );
    // No inline Edit panel below the timeline.
    assert!(
        !body.contains("<h2>Edit</h2>"),
        "edit panel remains: {body}"
    );
    // The form fields still all render inside the popover.
    for field in ["name=name", "name=destinations", "name=start", "name=end"] {
        assert!(body.contains(field), "field {field} missing: {body}");
    }
}

/// The New trip icon sits at the top of the index page rather than
/// as a bare form at the bottom. The old inline `<h2>New trip</h2>`
/// section should be gone.
#[tokio::test]
async fn new_trip_is_a_header_popover_on_the_index() {
    let tmp = tempfile::tempdir().unwrap();
    fixture(tmp.path());

    let (_, body) = get_text(tmp.path(), "/").await;
    assert!(
        body.contains("aria-label=\"New trip\""),
        "no new-trip icon: {body}"
    );
    assert!(
        body.contains("action=\"/create\""),
        "no create form: {body}"
    );
    assert!(
        !body.contains("<h2>New trip</h2>"),
        "old new-trip section remains: {body}"
    );
}

/// Delete lives in the trip header: a trash icon next to the merge
/// popover, opening a small confirmation popover rather than a full
/// form at the bottom of the page.
#[tokio::test]
async fn delete_is_a_header_popover() {
    let tmp = tempfile::tempdir().unwrap();
    fixture(tmp.path());

    let (_, body) = get_text(tmp.path(), "/trip/2026-05-lisbon").await;
    assert!(
        body.contains("aria-label=\"Delete\""),
        "no delete icon: {body}"
    );
    assert!(
        body.contains("action=\"/trip/2026-05-lisbon/delete\""),
        "no delete form: {body}"
    );
}

/// Merge lives in the trip header, not as a form dropped at the
/// bottom of the page: a popover next to the ical link.
#[tokio::test]
async fn merge_is_a_header_popover_not_an_inline_form() {
    let tmp = tempfile::tempdir().unwrap();
    fixture(tmp.path());
    write(
        tmp.path(),
        "reservations/2026/other-2026-08-01.json",
        br#"{"@type":"FlightReservation","reservationNumber":"OTH",
            "reservationFor":{"flightNumber":"1",
              "airline":{"iataCode":"KL","name":"KLM"},
              "departureAirport":{"iataCode":"AMS"},
              "arrivalAirport":{"iataCode":"CDG"},
              "departureTime":"2026-08-01T09:00:00+02:00",
              "arrivalTime":"2026-08-01T10:15:00+02:00"}}"#,
    );

    let (status, body) = get_text(tmp.path(), "/trip/2026-05-lisbon").await;
    assert_eq!(status, StatusCode::OK);
    assert!(
        body.contains("class=\"popover header-popover\""),
        "no header popover: {body}"
    );
    // Merge form still points at /merge, just from the popover.
    assert!(body.contains("action=\"/merge\""), "{body}");
}

#[tokio::test]
async fn a_malformed_date_is_rejected() {
    let tmp = tempfile::tempdir().unwrap();
    fixture(tmp.path());

    post(tmp.path(), "/trip/2026-05-lisbon/update", "").await;
    let (status, _) = post(
        tmp.path(),
        "/trip/2026-05-lisbon/update",
        "start=not-a-date",
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
}

/// Editing must never happen on a GET: anything that prefetches links
/// would start deleting trips.
#[tokio::test]
async fn edit_routes_reject_get() {
    let tmp = tempfile::tempdir().unwrap();
    fixture(tmp.path());

    for uri in [
        "/trip/2026-05-lisbon/delete",
        "/trip/2026-05-lisbon/update",
        "/trip/2026-05-lisbon/remove",
        "/move",
        "/merge",
        "/create",
    ] {
        let (status, _) = get_text(tmp.path(), uri).await;
        assert_eq!(
            status,
            StatusCode::METHOD_NOT_ALLOWED,
            "GET {uri} should not be allowed"
        );
    }
}

/// A form asking for a trip that ends before it starts is the
/// caller's mistake, not a server fault, and nothing is written.
#[tokio::test]
async fn creating_a_trip_that_ends_before_it_starts_is_refused() {
    let tmp = tempfile::tempdir().unwrap();
    fixture(tmp.path());

    let (status, _) = post(
        tmp.path(),
        "/create",
        "id=backwards&name=Backwards&start=2026-05-10&end=2026-05-01",
    )
    .await;

    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert!(!tmp.path().join("trips/backwards.yaml").exists());
}

/// The same rule holds when editing an existing trip: setting only
/// the end date must not push it before the start.
#[tokio::test]
async fn updating_a_trip_to_end_before_it_starts_is_refused() {
    let tmp = tempfile::tempdir().unwrap();
    fixture(tmp.path());
    let app = session(tmp.path());

    let (status, _) = post_on(
        &app,
        "/trip/2026-05-lisbon/update",
        "name=&destinations=&start=&end=2026-05-01",
    )
    .await;

    assert_eq!(status, StatusCode::BAD_REQUEST);
}

/// Without a place to write, the UI shouldn't offer buttons that can
/// only fail.
#[tokio::test]
async fn editing_is_hidden_and_refused_without_a_store() {
    let tmp = tempfile::tempdir().unwrap();
    fixture(tmp.path());

    let read_only = router(AppState {
        trips_dir: None,
        reservations_dir: Some(tmp.path().join("reservations")),
        tickets_dir: Some(tmp.path().join("tickets")),
        grouping: Grouper::default(),
        user: Default::default(),
        base_path: String::new(),
        csrf: Default::default(),
        flight_status: None,
        geocode: Default::default(),
        ticket_image_cache: Default::default(),
    });
    let (status, body, _) = get_with(read_only, "/trip/2026-05-lisbon").await;
    assert_eq!(status, StatusCode::OK);
    let body = String::from_utf8(body).unwrap();
    assert!(!body.contains("<form"), "no edit forms expected: {body}");

    let read_only = router(AppState {
        trips_dir: None,
        reservations_dir: Some(tmp.path().join("reservations")),
        tickets_dir: Some(tmp.path().join("tickets")),
        grouping: Grouper::default(),
        user: Default::default(),
        base_path: String::new(),
        csrf: Default::default(),
        flight_status: None,
        geocode: Default::default(),
        ticket_image_cache: Default::default(),
    });
    let response = read_only
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/trip/2026-05-lisbon/update")
                .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::FORBIDDEN);
}

/// The whole point: a POST without a token is refused, so a form on
/// another site can't act on the user's session.
#[tokio::test]
async fn a_post_without_a_token_is_refused() {
    let tmp = tempfile::tempdir().unwrap();
    fixture(tmp.path());

    let (status, _) = post_raw(tmp.path(), "/trip/2026-05-lisbon/update", "").await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert!(!tmp.path().join("trips/2026-05-lisbon.yaml").exists());
}

#[tokio::test]
async fn a_post_with_a_wrong_token_is_refused() {
    let tmp = tempfile::tempdir().unwrap();
    fixture(tmp.path());

    let (status, _) = post_raw(
        tmp.path(),
        "/trip/2026-05-lisbon/delete",
        "csrf=0000000000000000000000000000000000000000000000000000000000000000",
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
}

/// A token is only good for the process that issued it, so one
/// lifted from another instance doesn't work here.
#[tokio::test]
async fn a_token_from_another_instance_is_refused() {
    let tmp = tempfile::tempdir().unwrap();
    fixture(tmp.path());

    let stolen = token_from(&session(tmp.path()), "/").await;
    let (status, _) = post_raw(
        tmp.path(),
        "/trip/2026-05-lisbon/update",
        &format!("csrf={stolen}"),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
}

/// Browsers set Origin on a cross-site form post, so a request
/// carrying someone else's origin is refused even with a good token.
#[tokio::test]
async fn a_cross_site_origin_is_refused() {
    let tmp = tempfile::tempdir().unwrap();
    fixture(tmp.path());
    let app = session(tmp.path());
    let token = token_from(&app, "/").await;

    let response = app
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/trip/2026-05-lisbon/update")
                .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
                .header(header::HOST, "rinze.eu")
                .header(header::ORIGIN, "https://evil.example")
                .body(Body::from(format!("csrf={token}")))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::FORBIDDEN);
}

/// A same-site post carrying a matching Origin goes through.
#[tokio::test]
async fn a_same_site_origin_is_accepted() {
    let tmp = tempfile::tempdir().unwrap();
    fixture(tmp.path());
    let app = session(tmp.path());
    let token = token_from(&app, "/").await;

    let response = app
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/trip/2026-05-lisbon/update")
                .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
                .header(header::HOST, "rinze.eu")
                .header("x-forwarded-proto", "https")
                .header(header::ORIGIN, "https://rinze.eu")
                .body(Body::from(format!("csrf={token}")))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::SEE_OTHER);
}

/// An upcoming trip earns a countdown next to its dates; a past one
/// does not, so the trip list doesn't tell you a holiday last year is
/// "underway".
#[tokio::test]
async fn the_trip_list_shows_a_countdown_for_upcoming_trips() {
    let tmp = tempfile::tempdir().unwrap();
    fixture(tmp.path());
    let depart = chrono::Utc::now().date_naive() + chrono::Duration::days(30);
    let year = depart.format("%Y");
    write(
        tmp.path(),
        &format!("reservations/{year}/ba-future-outbound.json"),
        format!(
            r#"{{"@type":"FlightReservation","reservationNumber":"F-1",
                "reservationFor":{{"flightNumber":"178",
                  "airline":{{"iataCode":"BA","name":"British Airways"}},
                  "departureAirport":{{"iataCode":"LHR"}},
                  "arrivalAirport":{{"iataCode":"FCO","address":{{"addressLocality":"Rome"}}}},
                  "departureTime":"{depart}T08:00:00Z",
                  "arrivalTime":"{depart}T11:00:00Z"}}}}"#,
        )
        .as_bytes(),
    );

    let (_, body) = get_text(tmp.path(), "/").await;
    assert!(body.contains("Departs in 30 days"), "{body}");
    // The past Lisbon trip must not sprout a countdown.
    let past_start = body.find("Past").expect("a past section");
    let past = &body[past_start..];
    assert!(!past.contains("Departs"), "{past}");
    assert!(!past.contains("Underway"), "{past}");
}

/// A second fixture: a Berlin trip in a different year, so the search
/// tests have more than one trip to sift through.
fn berlin_fixture(root: &Path) {
    write(
        root,
        "reservations/2025/klm-b3-2025-09-10.json",
        br#"{"@type":"FlightReservation","reservationNumber":"B3",
            "reservationFor":{"flightNumber":"1789",
              "airline":{"iataCode":"KL","name":"KLM"},
              "departureAirport":{"iataCode":"AMS"},
              "arrivalAirport":{"iataCode":"BER","address":{"addressLocality":"Berlin"}},
              "departureTime":"2025-09-10T08:00:00Z",
              "arrivalTime":"2025-09-10T10:00:00Z"}}"#,
    );
}

#[tokio::test]
async fn the_index_has_a_search_box() {
    let tmp = tempfile::tempdir().unwrap();
    fixture(tmp.path());

    let (status, body) = get_text(tmp.path(), "/").await;
    assert_eq!(status, StatusCode::OK);
    assert!(body.contains("<form"), "search form: {body}");
    assert!(body.contains("name=q"), "search input: {body}");
}

#[tokio::test]
async fn search_filters_the_trip_list_by_destination() {
    let tmp = tempfile::tempdir().unwrap();
    fixture(tmp.path());
    berlin_fixture(tmp.path());

    let (status, body) = get_text(tmp.path(), "/?q=lisbon").await;
    assert_eq!(status, StatusCode::OK);
    assert!(body.contains("Trip to Lisbon"), "{body}");
    assert!(!body.contains("Trip to Berlin"), "{body}");
}

#[tokio::test]
async fn search_filters_by_year() {
    let tmp = tempfile::tempdir().unwrap();
    fixture(tmp.path());
    berlin_fixture(tmp.path());

    let (status, body) = get_text(tmp.path(), "/?q=2025").await;
    assert_eq!(status, StatusCode::OK);
    assert!(body.contains("Trip to Berlin"), "{body}");
    assert!(!body.contains("Trip to Lisbon"), "{body}");
}

#[tokio::test]
async fn search_filters_by_stored_name() {
    let tmp = tempfile::tempdir().unwrap();
    fixture(tmp.path());
    berlin_fixture(tmp.path());

    post(tmp.path(), "/trip/2026-05-lisbon/update", "").await;
    post(
        tmp.path(),
        "/trip/2026-05-lisbon/update",
        "name=Family+Holiday&start=2026-05-14&end=2026-05-17",
    )
    .await;

    let (status, body) = get_text(tmp.path(), "/?q=holiday").await;
    assert_eq!(status, StatusCode::OK);
    assert!(body.contains("Family Holiday"), "{body}");
    assert!(!body.contains("Trip to Berlin"), "{body}");
}

#[tokio::test]
async fn search_with_no_matches_says_so() {
    let tmp = tempfile::tempdir().unwrap();
    fixture(tmp.path());

    let (status, body) = get_text(tmp.path(), "/?q=tokyo").await;
    assert_eq!(status, StatusCode::OK);
    assert!(body.contains("No trips match"), "{body}");
    assert!(!body.contains("Trip to Lisbon"), "{body}");
}

#[tokio::test]
async fn an_empty_query_returns_every_trip() {
    let tmp = tempfile::tempdir().unwrap();
    fixture(tmp.path());
    berlin_fixture(tmp.path());

    let (status, body) = get_text(tmp.path(), "/?q=").await;
    assert_eq!(status, StatusCode::OK);
    assert!(body.contains("Trip to Lisbon"), "{body}");
    assert!(body.contains("Trip to Berlin"), "{body}");
}

/// Every edit form must carry a token, or the button silently fails.
/// A flight in the near future gets a live-status pill on the trip
/// page, driven by the configured provider.
#[tokio::test]
async fn trip_page_shows_a_flight_status_pill() {
    use chrono::Utc;
    use std::sync::Arc;
    use wayfare::flight_status::{Provider, Service, State, Status};

    let tmp = tempfile::tempdir().unwrap();
    // A flight scheduled about two hours from now, so it always
    // falls within the default 24h lookahead window regardless of
    // when the test runs.
    let now = Utc::now();
    let departs = now + chrono::Duration::hours(2);
    let arrives = departs + chrono::Duration::hours(3);
    let date = departs.format("%Y-%m-%d").to_string();
    write(
        tmp.path(),
        &format!("reservations/{}/klm-live-{}.json", departs.format("%Y"), date),
        format!(
            r#"{{"@type":"FlightReservation","reservationNumber":"LIVE01",
                "reservationFor":{{"flightNumber":"1023",
                  "airline":{{"iataCode":"KL","name":"KLM"}},
                  "departureAirport":{{"iataCode":"AMS","address":{{"addressLocality":"Amsterdam"}}}},
                  "arrivalAirport":{{"iataCode":"LIS","address":{{"addressLocality":"Lisbon"}}}},
                  "departureTime":"{}",
                  "arrivalTime":"{}"}}}}"#,
            departs.to_rfc3339(),
            arrives.to_rfc3339(),
        )
        .as_bytes(),
    );

    struct Stub {
        response: Status,
    }
    #[async_trait::async_trait]
    impl Provider for Stub {
        async fn fetch(
            &self,
            _flight_number: &str,
            _date: chrono::NaiveDate,
            _origin_iata: Option<&str>,
        ) -> anyhow::Result<Option<Status>> {
            Ok(Some(self.response.clone()))
        }
    }

    let status = Status {
        state: State::Delayed,
        scheduled_departure: Some(departs.with_timezone(&Utc)),
        actual_departure: Some(departs.with_timezone(&Utc) + chrono::Duration::minutes(25)),
        scheduled_arrival: Some(arrives.with_timezone(&Utc)),
        actual_arrival: None,
        departure_terminal: Some("2".to_string()),
        departure_gate: Some("D7".to_string()),
        arrival_terminal: None,
        arrival_gate: None,
        fetched_at: now,
    };
    let cache = tempfile::tempdir().unwrap();
    let service = Service::with_provider(
        Box::new(Stub { response: status }),
        cache.path().to_path_buf(),
        10,
        24,
    );

    let app = router(AppState {
        trips_dir: Some(tmp.path().join("trips")),
        reservations_dir: Some(tmp.path().join("reservations")),
        tickets_dir: Some(tmp.path().join("tickets")),
        grouping: Grouper::default(),
        user: Default::default(),
        base_path: String::new(),
        csrf: Default::default(),
        flight_status: Some(Arc::new(service)),
        geocode: Default::default(),
        ticket_image_cache: Default::default(),
    });

    // The trip id is derived from the flight's date, so build the
    // URL from the same date the fixture used.
    let month = departs.format("%Y-%m").to_string();
    let uri = format!("/trip/{month}-lisbon");
    let (status_code, body) = get_text_with(app, &uri).await;
    assert_eq!(status_code, StatusCode::OK, "{body}");
    assert!(body.contains("status-delayed"), "no pill: {body}");
    assert!(body.contains("Delayed"), "no label: {body}");
    assert!(body.contains("Departing 25m late"), "no delay text: {body}");
    assert!(body.contains("Terminal 2"), "no terminal: {body}");
    assert!(body.contains("Gate D7"), "no gate: {body}");
}

/// A reservation file can hold several legs, such as a connection sold
/// as one booking; each leg gets its own flight's status.
#[tokio::test]
async fn legs_of_one_booking_get_their_own_status() {
    use chrono::Utc;
    use std::sync::Arc;
    use wayfare::flight_status::{Provider, Service, State, Status};

    let tmp = tempfile::tempdir().unwrap();
    let now = Utc::now();
    let first = now + chrono::Duration::hours(2);
    let second = now + chrono::Duration::hours(5);
    let leg = |number: &str, from: &str, to: &str, departs: chrono::DateTime<Utc>| {
        format!(
            r#"{{"@type":"FlightReservation","reservationNumber":"CONN01",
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
        tmp.path(),
        &format!("reservations/{}/klm-conn01.json", first.format("%Y")),
        format!(
            "[{},{}]",
            leg("1", "AMS", "CDG", first),
            leg("2", "CDG", "LIS", second)
        )
        .as_bytes(),
    );

    struct ByNumber;
    #[async_trait::async_trait]
    impl Provider for ByNumber {
        async fn fetch(
            &self,
            flight_number: &str,
            _date: chrono::NaiveDate,
            _origin_iata: Option<&str>,
        ) -> anyhow::Result<Option<Status>> {
            Ok(Some(Status {
                state: State::OnTime,
                scheduled_departure: None,
                actual_departure: None,
                scheduled_arrival: None,
                actual_arrival: None,
                departure_terminal: None,
                departure_gate: Some(format!("G-{flight_number}")),
                arrival_terminal: None,
                arrival_gate: None,
                fetched_at: Utc::now(),
            }))
        }
    }
    let cache = tempfile::tempdir().unwrap();
    let service = Service::with_provider(Box::new(ByNumber), cache.path().to_path_buf(), 10, 24);

    let app = router(AppState {
        trips_dir: Some(tmp.path().join("trips")),
        reservations_dir: Some(tmp.path().join("reservations")),
        tickets_dir: Some(tmp.path().join("tickets")),
        grouping: Grouper::default(),
        user: Default::default(),
        base_path: String::new(),
        csrf: Default::default(),
        flight_status: Some(Arc::new(service)),
        geocode: Default::default(),
        ticket_image_cache: Default::default(),
    });
    let uri = format!("/trip/{}-lisbon", first.format("%Y-%m"));
    let (code, body) = get_text_with(app, &uri).await;
    assert_eq!(code, StatusCode::OK, "{body}");
    assert_eq!(
        (
            body.matches("Gate G-KL1 ").count(),
            body.matches("Gate G-KL2 ").count()
        ),
        (1, 1),
        "{body}"
    );
}

/// A flight far outside the lookahead window doesn't get a pill,
/// even when a provider is configured: the API isn't called and the
/// page renders as it did without the feature.
#[tokio::test]
async fn distant_flights_get_no_pill() {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicU32, Ordering};
    use wayfare::flight_status::{Provider, Service, Status};

    let tmp = tempfile::tempdir().unwrap();
    fixture(tmp.path());

    struct Counting {
        calls: AtomicU32,
    }
    #[async_trait::async_trait]
    impl Provider for Counting {
        async fn fetch(
            &self,
            _flight_number: &str,
            _date: chrono::NaiveDate,
            _origin_iata: Option<&str>,
        ) -> anyhow::Result<Option<Status>> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            Ok(None)
        }
    }
    let stub = Arc::new(Counting {
        calls: AtomicU32::new(0),
    });
    struct Wrap(Arc<Counting>);
    #[async_trait::async_trait]
    impl Provider for Wrap {
        async fn fetch(
            &self,
            fno: &str,
            date: chrono::NaiveDate,
            iata: Option<&str>,
        ) -> anyhow::Result<Option<Status>> {
            self.0.fetch(fno, date, iata).await
        }
    }
    let cache = tempfile::tempdir().unwrap();
    let service = Service::with_provider(
        Box::new(Wrap(stub.clone())),
        cache.path().to_path_buf(),
        10,
        24,
    );

    let app = router(AppState {
        trips_dir: Some(tmp.path().join("trips")),
        reservations_dir: Some(tmp.path().join("reservations")),
        tickets_dir: Some(tmp.path().join("tickets")),
        grouping: Grouper::default(),
        user: Default::default(),
        base_path: String::new(),
        csrf: Default::default(),
        flight_status: Some(Arc::new(service)),
        geocode: Default::default(),
        ticket_image_cache: Default::default(),
    });
    let (code, body) = get_text_with(app, "/trip/2026-05-lisbon").await;
    assert_eq!(code, StatusCode::OK);
    assert!(!body.contains("class=\"status "), "pill leaked in: {body}");
    assert_eq!(
        stub.calls.load(Ordering::SeqCst),
        0,
        "provider called for out-of-window flights",
    );
}

/// The index carries a world map of every place the listed trips
/// reached, including home - unlike the per-trip map, which hides it.
#[tokio::test]
async fn the_index_shows_a_world_map() {
    let tmp = tempfile::tempdir().unwrap();
    fixture(tmp.path());

    let (status, body) = get_text(tmp.path(), "/").await;
    assert_eq!(status, StatusCode::OK);
    assert!(body.contains("id=world-map"), "no map container: {body}");
    assert!(body.contains("Where you've been"), "no heading: {body}");
    assert!(
        body.contains("&quot;AMS&quot;"),
        "no AMS in payload: {body}"
    );
    assert!(
        body.contains("&quot;LIS&quot;"),
        "no LIS in payload: {body}"
    );
    assert!(
        body.contains("/assets/leaflet.js"),
        "no local leaflet: {body}"
    );
}

/// The map follows the search: a query that matches nothing leaves
/// the index with no map at all rather than one showing every place.
#[tokio::test]
async fn a_search_with_no_matches_drops_the_world_map() {
    let tmp = tempfile::tempdir().unwrap();
    fixture(tmp.path());

    let (status, body) = get_text(tmp.path(), "/?q=reykjavik").await;
    assert_eq!(status, StatusCode::OK);
    assert!(!body.contains("id=world-map"), "unexpected map: {body}");
}

/// An empty store has no map to draw.
#[tokio::test]
async fn an_empty_index_has_no_world_map() {
    let tmp = tempfile::tempdir().unwrap();

    let (status, body) = get_text(tmp.path(), "/").await;
    assert_eq!(status, StatusCode::OK);
    assert!(!body.contains("id=world-map"), "unexpected map: {body}");
}

/// The trip page renders an embedded map with the stops encoded as
/// JSON, and pulls in Leaflet from the wayfare binary rather than a
/// third-party CDN.
#[tokio::test]
async fn the_trip_page_shows_a_map() {
    let tmp = tempfile::tempdir().unwrap();
    fixture(tmp.path());

    let (_, body) = get_text(tmp.path(), "/trip/2026-05-lisbon").await;
    assert!(body.contains("id=trip-map"), "no map container: {body}");
    // AMS and LIS both resolve through the IATA lookup, and both are
    // in the embedded stops payload.
    assert!(body.contains("&quot;AMS&quot;"), "no AMS in stops: {body}");
    assert!(body.contains("&quot;LIS&quot;"), "no LIS in stops: {body}");
    // Leaflet is served from the app itself.
    assert!(
        body.contains("/assets/leaflet.js"),
        "no local leaflet: {body}"
    );
    assert!(
        body.contains("/assets/leaflet.css"),
        "no local leaflet css: {body}"
    );
}

/// With home configured, the home endpoints drop from the map so the
/// destination isn't lost in the wider view. For the Lisbon trip with
/// AMS as home, that means the AMS legs vanish from the stops payload
/// and only LIS is left.
#[tokio::test]
async fn home_endpoints_drop_from_the_map() {
    let tmp = tempfile::tempdir().unwrap();
    fixture(tmp.path());
    // A third stop, so dropping home doesn't collapse to a single
    // point and suppress the map entirely.
    write(
        tmp.path(),
        "reservations/2026/klm-xk9p2r-porto.json",
        br#"{"@type":"FlightReservation","reservationNumber":"XK9P2R",
            "reservationFor":{"flightNumber":"1500",
              "airline":{"iataCode":"KL","name":"KLM"},
              "departureAirport":{"iataCode":"LIS"},
              "arrivalAirport":{"iataCode":"OPO"},
              "departureTime":"2026-05-15T09:00:00+01:00",
              "arrivalTime":"2026-05-15T10:00:00+01:00"}}"#,
    );

    let make_app = || {
        router(AppState {
            trips_dir: Some(tmp.path().join("trips")),
            reservations_dir: Some(tmp.path().join("reservations")),
            tickets_dir: Some(tmp.path().join("tickets")),
            grouping: Grouper {
                grouping: Default::default(),
                home: wayfare::config::Home {
                    locations: vec![],
                    codes: vec!["AMS".to_string()],
                    coords: Vec::new(),
                },
                geocode: Default::default(),
            },
            user: Default::default(),
            base_path: String::new(),
            csrf: Default::default(),
            flight_status: None,
            geocode: Default::default(),
            ticket_image_cache: Default::default(),
        })
    };

    // Find the trip: the id depends on the destination, which the
    // grouper picks with home in mind, so hard-coding it would drift
    // with the naming logic.
    let (_, index) = get_text_with(make_app(), "/").await;
    let trip_url = index
        .split("href=\"")
        .find_map(|s| {
            s.strip_prefix("/trip/")
                .map(|s| s.split('"').next().unwrap())
        })
        .expect("index should link to at least one trip");

    let (_, body) = get_text_with(make_app(), &format!("/trip/{trip_url}")).await;
    assert!(body.contains("id=trip-map"), "map missing: {body}");
    assert!(body.contains("&quot;LIS&quot;"), "no LIS: {body}");
    assert!(body.contains("&quot;OPO&quot;"), "no OPO: {body}");
    assert!(
        !body.contains("&quot;AMS&quot;"),
        "AMS still on map: {body}"
    );
}

/// The bundled Leaflet assets are served with a stable content-type
/// and a long cache header, from the wayfare process itself.
#[tokio::test]
async fn the_bundled_leaflet_assets_are_served() {
    let tmp = tempfile::tempdir().unwrap();
    fixture(tmp.path());

    let (status, body, ct) = get(tmp.path(), "/assets/leaflet.js").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(ct.as_deref(), Some("application/javascript; charset=utf-8"));
    assert!(
        String::from_utf8_lossy(&body).contains("Leaflet 1.9.4"),
        "leaflet header missing"
    );

    let (status, _, ct) = get(tmp.path(), "/assets/leaflet.css").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(ct.as_deref(), Some("text/css; charset=utf-8"));
}

/// The unfiled page lists reservations that no trip has claimed. A
/// stray hotel booking with no travel around it is the classic case
/// - the grouper drops it from the trip list, but it's still on disk.
#[tokio::test]
async fn the_unfiled_page_lists_stationary_reservations() {
    let tmp = tempfile::tempdir().unwrap();
    fixture(tmp.path());
    // A hotel months away from any trip in the fixture - no travel
    // pulls it into a group, so it stays unfiled.
    write(
        tmp.path(),
        "reservations/2026/hotel-solo-h-42.json",
        br#"{"@type":"LodgingReservation","reservationNumber":"H-42",
            "checkinDate":"2026-11-14","checkoutDate":"2026-11-16",
            "reservationFor":{"name":"Hotel Solo",
              "address":{"addressLocality":"Nowhere"}}}"#,
    );

    let (status, body) = get_text(tmp.path(), "/unfiled").await;
    assert_eq!(status, StatusCode::OK);
    assert!(body.contains("Hotel Solo"), "hotel not listed: {body}");
    assert!(
        body.contains("2026/hotel-solo-h-42.json"),
        "source path missing: {body}"
    );

    // The index carries a link to the unfiled page when there's
    // something to see there.
    let (_, index) = get_text(tmp.path(), "/").await;
    assert!(
        index.contains("/unfiled"),
        "index should link to unfiled: {index}"
    );
    assert!(
        index.contains("not on any trip"),
        "index should mention the count: {index}"
    );
}

/// A hotel whose address is one flat string, the way Booking.com
/// confirmations arrive, still shows where the hotel is. The address
/// used to be dropped: only the structured PostalAddress form was
/// read, so a string address rendered as nothing at all.
#[tokio::test]
async fn a_hotel_with_a_string_address_shows_it() {
    let tmp = tempfile::tempdir().unwrap();
    fixture(tmp.path());
    write(
        tmp.path(),
        "reservations/2022/bondeheimen.json",
        br#"{"@type":"LodgingReservation",
            "reservationNumber":"booking-com-3359885509",
            "checkinTime":"2022-03-13T14:00:00","checkoutTime":"2022-03-18T12:00:00",
            "reservationFor":{"@type":"LodgingBusiness","name":"Hotell Bondeheimen",
              "address":"Kristian IVs gate 2, Oslo, 0159, Norway"}}"#,
    );

    let (status, body) = get_text(tmp.path(), "/reservation/2022/bondeheimen.json").await;
    assert_eq!(status, StatusCode::OK);
    let where_fact = where_fact_of(&body);
    assert!(
        where_fact.contains("Kristian IVs gate 2"),
        "street missing: {where_fact}"
    );
    assert!(where_fact.contains("Oslo"), "city missing: {where_fact}");
    assert!(
        where_fact.contains("Norway"),
        "country missing: {where_fact}"
    );
}

/// An event's address hangs off the venue, not the booking. The
/// "Where" line used to show only the act's name, which doesn't say
/// where to turn up.
#[tokio::test]
async fn an_event_shows_its_venue_and_address() {
    let tmp = tempfile::tempdir().unwrap();
    fixture(tmp.path());
    write(
        tmp.path(),
        "reservations/2022/soen.json",
        br#"{"@type":"EventReservation","reservationNumber":"21430084",
            "reservationFor":{"@type":"Event","name":"Soen",
              "startDate":"2022-04-25T19:30:00+02:00",
              "location":{"@type":"Place","name":"Melkweg",
                "address":{"@type":"PostalAddress",
                  "streetAddress":"Lijnbaansgracht 234 A",
                  "addressLocality":"Amsterdam","postalCode":"1017 PH"}}}}"#,
    );

    let (status, body) = get_text(tmp.path(), "/reservation/2022/soen.json").await;
    assert_eq!(status, StatusCode::OK);
    let where_fact = where_fact_of(&body);
    assert!(
        where_fact.contains("Melkweg"),
        "venue missing: {where_fact}"
    );
    assert!(
        where_fact.contains("Lijnbaansgracht 234 A"),
        "street missing: {where_fact}"
    );
    assert!(
        where_fact.contains("Amsterdam"),
        "city missing: {where_fact}"
    );
}

/// A Booking.com reservation carries no link of its own, so the page
/// builds one to their lookup form with the confirmation number in
/// it. Other agents' references get no such link.
#[tokio::test]
async fn booking_com_reservations_link_to_the_lookup_page() {
    let tmp = tempfile::tempdir().unwrap();
    fixture(tmp.path());
    write(
        tmp.path(),
        "reservations/2022/bondeheimen.json",
        br#"{"@type":"LodgingReservation",
            "reservationNumber":"booking-com-3359885509",
            "checkinTime":"2022-03-13T14:00:00","checkoutTime":"2022-03-18T12:00:00",
            "reservationFor":{"@type":"LodgingBusiness","name":"Hotell Bondeheimen",
              "address":"Kristian IVs gate 2, Oslo, 0159, Norway"}}"#,
    );
    write(
        tmp.path(),
        "reservations/2022/elsewhere.json",
        br#"{"@type":"LodgingReservation","reservationNumber":"XYZ-99",
            "checkinTime":"2022-04-13T14:00:00","checkoutTime":"2022-04-15T12:00:00",
            "reservationFor":{"@type":"LodgingBusiness","name":"Other Hotel",
              "address":"Somewhere, Nowhere"}}"#,
    );

    let (_, body) = get_text(tmp.path(), "/reservation/2022/bondeheimen.json").await;
    assert!(
        body.contains("https://secure.booking.com/help.html?bn=3359885509"),
        "no Booking.com link: {body}"
    );
    assert!(
        body.contains("Find on Booking.com"),
        "link is unlabelled: {body}"
    );

    let (_, other) = get_text(tmp.path(), "/reservation/2022/elsewhere.json").await;
    assert!(
        !other.contains("booking.com"),
        "unrelated reference got a Booking.com link: {other}"
    );
}

/// The `<dd>` of the "Where" row, so a test can assert on the
/// address without matching the rest of the page.
fn where_fact_of(body: &str) -> String {
    let after = body
        .split("<dt>Where</dt>")
        .nth(1)
        .unwrap_or_else(|| panic!("no Where fact: {body}"));
    let dd = after
        .split("<dd>")
        .nth(1)
        .unwrap_or_else(|| panic!("no dd after Where: {after}"));
    dd[..dd.find("</dd>").expect("unterminated dd")].to_string()
}

/// Each unfiled booking links to its reservation page, so the
/// details behind a one-line summary can be read without first
/// filing it onto a trip.
#[tokio::test]
async fn unfiled_bookings_link_to_their_reservation_page() {
    let tmp = tempfile::tempdir().unwrap();
    fixture(tmp.path());
    write(
        tmp.path(),
        "reservations/2026/hotel-solo-h-42.json",
        br#"{"@type":"LodgingReservation","reservationNumber":"H-42",
            "checkinDate":"2026-11-14","checkoutDate":"2026-11-16",
            "reservationFor":{"name":"Hotel Solo",
              "address":{"addressLocality":"Nowhere"}}}"#,
    );

    let (status, body) = get_text(tmp.path(), "/unfiled").await;
    assert_eq!(status, StatusCode::OK);
    assert!(
        body.contains("href=\"/reservation/2026/hotel-solo-h-42.json\""),
        "no link to the reservation page: {body}"
    );

    // And that page really does render the booking.
    let (status, detail) = get_text(tmp.path(), "/reservation/2026/hotel-solo-h-42.json").await;
    assert_eq!(status, StatusCode::OK);
    assert!(detail.contains("Hotel Solo"), "detail page empty: {detail}");
}

/// Dismissing is one click: the button submits its own form rather
/// than opening a popover to confirm. Nothing is deleted, and the
/// dismissed section offers it back, so there is nothing to confirm.
#[tokio::test]
async fn dismissing_takes_one_click_with_no_confirmation() {
    let tmp = tempfile::tempdir().unwrap();
    fixture(tmp.path());
    write(
        tmp.path(),
        "reservations/2026/dentist.json",
        br#"{"@type":"FoodEstablishmentReservation","reservationNumber":"D-1",
            "startTime":"2026-11-14T15:00:00",
            "reservationFor":{"name":"Corner Bistro",
              "address":{"addressLocality":"Nowhere"}}}"#,
    );

    let (_, body) = get_text(tmp.path(), "/unfiled").await;
    let form = body
        .split("<form method=post action=\"/unfiled/dismiss\"")
        .nth(1)
        .unwrap_or_else(|| panic!("no dismiss form: {body}"));
    let form = &form[..form.find("</form>").expect("unterminated form")];
    assert!(
        form.contains("title=\"Dismiss this item\""),
        "wrong hover text: {form}"
    );
    // The submit button is the icon itself - no popover in between,
    // and nothing for the user to confirm.
    assert!(
        form.contains("<button type=submit class=iconbtn"),
        "dismiss is not a direct submit: {form}"
    );
    assert!(
        !form.contains("<details"),
        "dismiss still pops over: {form}"
    );
    assert!(!form.contains("<p class=note>"), "asks to confirm: {form}");
}

/// Dismissing an unfiled booking takes it off the list and keeps it
/// off across reloads, without touching the reservation on disk.
#[tokio::test]
async fn dismissing_an_unfiled_reservation_hides_it() {
    let tmp = tempfile::tempdir().unwrap();
    fixture(tmp.path());
    write(
        tmp.path(),
        "reservations/2026/dentist.json",
        br#"{"@type":"FoodEstablishmentReservation","reservationNumber":"D-1",
            "startTime":"2026-11-14T15:00:00",
            "reservationFor":{"name":"Corner Bistro",
              "address":{"addressLocality":"Nowhere"}}}"#,
    );

    let app = session(tmp.path());
    let (_, before) = get_text_with(app.clone(), "/unfiled").await;
    assert!(before.contains("Corner Bistro"), "not listed: {before}");

    let (status, location) =
        post_on(&app, "/unfiled/dismiss", "reservation=2026/dentist.json").await;
    assert_eq!(status, StatusCode::SEE_OTHER);
    assert_eq!(location.as_deref(), Some("/unfiled"));

    let (_, after) = get_text_with(app, "/unfiled").await;
    assert!(
        after.contains("Dismissed (1)"),
        "no dismissed section: {after}"
    );
    // The reservation is still on disk, just not asking to be filed.
    assert!(
        tmp.path().join("reservations/2026/dentist.json").exists(),
        "dismissing must not delete the reservation"
    );
}

/// A dismissal can be taken back from the same page, and the booking
/// returns to the unfiled list.
#[tokio::test]
async fn a_dismissed_reservation_can_be_restored() {
    let tmp = tempfile::tempdir().unwrap();
    fixture(tmp.path());
    write(
        tmp.path(),
        "reservations/2026/dentist.json",
        br#"{"@type":"FoodEstablishmentReservation","reservationNumber":"D-1",
            "startTime":"2026-11-14T15:00:00",
            "reservationFor":{"name":"Corner Bistro",
              "address":{"addressLocality":"Nowhere"}}}"#,
    );

    let app = session(tmp.path());
    post_on(&app, "/unfiled/dismiss", "reservation=2026/dentist.json").await;

    let (status, location) =
        post_on(&app, "/unfiled/restore", "reservation=2026/dentist.json").await;
    assert_eq!(status, StatusCode::SEE_OTHER);
    assert_eq!(location.as_deref(), Some("/unfiled"));

    let (_, body) = get_text_with(app, "/unfiled").await;
    assert!(
        !body.contains("Dismissed ("),
        "dismissed section should be gone: {body}"
    );
    assert!(
        body.contains("Corner Bistro"),
        "not back on the list: {body}"
    );
}

/// Dismissing is an edit, so it needs a token like every other one.
#[tokio::test]
async fn dismissing_without_a_token_is_rejected() {
    let tmp = tempfile::tempdir().unwrap();
    fixture(tmp.path());
    let (status, _) = post_raw(
        tmp.path(),
        "/unfiled/dismiss",
        "reservation=2026/dentist.json",
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
}

/// Attaching a dismissed booking to a trip clears the dismissal: it
/// has a trip now, so it must not linger in the dismissed list.
#[tokio::test]
async fn attaching_a_dismissed_reservation_clears_the_dismissal() {
    let tmp = tempfile::tempdir().unwrap();
    fixture(tmp.path());
    write(
        tmp.path(),
        "reservations/2026/late-hotel.json",
        br#"{"@type":"LodgingReservation","reservationNumber":"L-1",
            "checkinDate":"2026-05-20","checkoutDate":"2026-05-21",
            "reservationFor":{"name":"Late Checkout Hotel",
              "address":{"addressLocality":"Lisbon"}}}"#,
    );

    let app = session(tmp.path());
    let (status, _) = post_on(&app, "/unfiled/dismiss", "reservation=2026/late-hotel.json").await;
    assert_eq!(status, StatusCode::SEE_OTHER);
    let dismissed = tmp.path().join("trips/.dismissed.yaml");
    assert!(dismissed.exists(), "dismissal wasn't recorded");

    let (status, _) = post_on(
        &app,
        "/unfiled/attach",
        "reservation=2026/late-hotel.json&to=2026-05-lisbon",
    )
    .await;
    assert_eq!(status, StatusCode::SEE_OTHER);

    // The list is empty again, so the file goes with it.
    assert!(
        !dismissed.exists(),
        "dismissal should be cleared once the booking is filed"
    );
    let (_, body) = get_text_with(app, "/unfiled").await;
    assert!(
        !body.contains("Dismissed ("),
        "dismissal should be cleared once filed: {body}"
    );
}

/// Attaching an unfiled reservation to an existing trip moves it in
/// and redirects to the trip page. The reservation appears on the
/// trip afterwards.
#[tokio::test]
async fn attaching_an_unfiled_reservation_moves_it_onto_the_trip() {
    let tmp = tempfile::tempdir().unwrap();
    fixture(tmp.path());
    // Same solitary hotel, three days after the Lisbon trip ends -
    // still stationary, so unfiled by default.
    write(
        tmp.path(),
        "reservations/2026/late-hotel.json",
        br#"{"@type":"LodgingReservation","reservationNumber":"L-1",
            "checkinDate":"2026-05-20","checkoutDate":"2026-05-21",
            "reservationFor":{"name":"Late Checkout Hotel",
              "address":{"addressLocality":"Lisbon"}}}"#,
    );

    let app = session(tmp.path());
    let (status, location) = post_on(
        &app,
        "/unfiled/attach",
        "reservation=2026/late-hotel.json&to=2026-05-lisbon",
    )
    .await;
    assert_eq!(status, StatusCode::SEE_OTHER);
    assert_eq!(location.as_deref(), Some("/trip/2026-05-lisbon"));

    let (_, body) = get_text_with(app, "/trip/2026-05-lisbon").await;
    assert!(
        body.contains("Late Checkout Hotel"),
        "hotel didn't appear on the trip: {body}"
    );
}

/// The unfiled page lets you start a new trip from a reservation,
/// prefilled with its dates. Submitting the create form moves the
/// reservation into the new trip in one step.
#[tokio::test]
async fn creating_a_trip_from_an_unfiled_reservation_attaches_it() {
    let tmp = tempfile::tempdir().unwrap();
    fixture(tmp.path());
    write(
        tmp.path(),
        "reservations/2027/berlin-hotel.json",
        br#"{"@type":"LodgingReservation","reservationNumber":"B-99",
            "checkinDate":"2027-03-10","checkoutDate":"2027-03-14",
            "reservationFor":{"name":"Berlin Retreat",
              "address":{"addressLocality":"Berlin"}}}"#,
    );

    let app = session(tmp.path());
    // No id in the form - the unfiled popover leaves that to the
    // server, which derives the same shape the grouper would use.
    let (status, location) = post_on(
        &app,
        "/create",
        "start=2027-03-10&end=2027-03-14&reservation=2027/berlin-hotel.json",
    )
    .await;
    assert_eq!(status, StatusCode::SEE_OTHER);
    assert_eq!(location.as_deref(), Some("/trip/2027-03-berlin"));

    let (_, body) = get_text_with(app, "/trip/2027-03-berlin").await;
    assert!(
        body.contains("Berlin Retreat"),
        "the reservation should be on the new trip: {body}"
    );
    // And it's off the unfiled list.
    let (_, unfiled_body) = get_text(tmp.path(), "/unfiled").await;
    assert!(
        !unfiled_body.contains("Berlin Retreat"),
        "reservation should no longer be unfiled: {unfiled_body}"
    );
}

/// The create-from popover on the unfiled page prefills the name
/// and destinations from what the grouper would infer, and drops
/// the id input entirely (the server derives one).
#[tokio::test]
async fn create_from_unfiled_prefills_name_and_destinations() {
    let tmp = tempfile::tempdir().unwrap();
    fixture(tmp.path());
    write(
        tmp.path(),
        "reservations/2027/berlin-hotel.json",
        br#"{"@type":"LodgingReservation","reservationNumber":"B-99",
            "checkinDate":"2027-03-10","checkoutDate":"2027-03-14",
            "reservationFor":{"name":"Berlin Retreat",
              "address":{"addressLocality":"Berlin"}}}"#,
    );

    let (_, body) = get_text(tmp.path(), "/unfiled").await;
    // Name prefilled from the inferred title.
    assert!(
        body.contains("name=name value=\"Trip to Berlin\""),
        "name field should be prefilled: {body}"
    );
    // Destinations prefilled from the inferred destination.
    assert!(
        body.contains("name=destinations value=\"Berlin\""),
        "destinations field should be prefilled: {body}"
    );
    // No id input - the server derives one from the reservation.
    let has_id_input = body.contains("name=id ");
    assert!(!has_id_input, "id input should be removed: {body}");
}

/// The read-only search form on the index is exempt: a GET form
/// doesn't change state, so cross-site posts don't apply.
#[tokio::test]
async fn every_edit_form_carries_a_token() {
    let tmp = tempfile::tempdir().unwrap();
    fixture(tmp.path());

    for uri in ["/", "/trip/2026-05-lisbon"] {
        let (_, body) = get_text(tmp.path(), uri).await;
        let post_forms = body.matches("method=post").count();
        let tokens = body.matches("name=csrf").count();
        assert!(post_forms > 0, "{uri} should have forms");
        assert_eq!(
            post_forms, tokens,
            "{uri}: {post_forms} post forms but {tokens} tokens"
        );
    }
}

const HOTEL_CANCELLED: &[u8] = br#"{"@type":"LodgingReservation","reservationNumber":"H-55120",
    "reservationStatus":"https://schema.org/ReservationCancelled",
    "checkinDate":"2026-05-14","checkoutDate":"2026-05-17",
    "reservationFor":{"name":"Hotel Alegria",
      "address":{"streetAddress":"Rua Garrett 12","addressLocality":"Lisbon"}}}"#;

/// A booking cancelled after it was filed stays on its trip, marked.
#[tokio::test]
async fn a_cancelled_booking_stays_on_its_trip_struck_through() {
    let tmp = tempfile::tempdir().unwrap();
    fixture(tmp.path());
    let (status, _) = get_text(tmp.path(), "/").await;
    assert_eq!(status, StatusCode::OK);

    write(
        tmp.path(),
        "reservations/2026/hotel-alegria-h-55120.json",
        HOTEL_CANCELLED,
    );
    let (status, body) = get_text(tmp.path(), "/trip/2026-05-lisbon").await;
    assert_eq!(status, StatusCode::OK);
    assert!(
        body.contains(
            "<li class=\"segment lodging cancelled\"><span class=time>all day - 17 May</span>\
             <div class=detail><span class=summary>Stay at Hotel Alegria in Lisbon</span> \
             <span class=\"status status-cancelled\">Cancelled</span>"
        ),
        "{body}"
    );
    assert_eq!(body.matches("status-cancelled\">Cancelled").count(), 1);

    let (_, ical) = get_text(tmp.path(), "/trip/2026-05-lisbon/ical").await;
    assert_eq!(ical.matches("BEGIN:VEVENT").count(), 3);
    assert_eq!(ical.matches("STATUS:CANCELLED").count(), 1);
}

/// A trip whose every booking was cancelled is still listed, marked
/// cancelled, but no longer counts as time away.
#[tokio::test]
async fn a_wholly_cancelled_trip_is_marked_on_the_index() {
    let tmp = tempfile::tempdir().unwrap();
    fixture(tmp.path());
    let (status, _) = get_text(tmp.path(), "/").await;
    assert_eq!(status, StatusCode::OK);

    for rel in [
        "reservations/2026/klm-xk9p2r-2026-05-14.json",
        "reservations/2026/klm-xk9p2r-2026-05-17.json",
    ] {
        let path = tmp.path().join(rel);
        let body = fs::read_to_string(&path).unwrap().replacen(
            "{",
            "{\"reservationStatus\":\"Cancelled\",",
            1,
        );
        fs::write(path, body).unwrap();
    }
    write(
        tmp.path(),
        "reservations/2026/hotel-alegria-h-55120.json",
        HOTEL_CANCELLED,
    );

    let (status, body) = get_text(tmp.path(), "/").await;
    assert_eq!(status, StatusCode::OK);
    assert!(
        body.contains(
            "<li class=cancelled><a href=\"/trip/2026-05-lisbon\">\
             <span class=when>14 - 17 May 2026</span>\
             <span class=title>Trip to Lisbon \
             <span class=\"status status-cancelled\">Cancelled</span></span>"
        ),
        "{body}"
    );
    assert!(!body.contains("<h2>Days away</h2>"), "{body}");
    assert!(!body.contains("not on any trip"), "{body}");
}

/// A booking that was cancelled before it was ever filed makes no
/// trip, and is listed as cancelled among the unfiled ones.
#[tokio::test]
async fn an_unfiled_cancelled_booking_is_marked() {
    let tmp = tempfile::tempdir().unwrap();
    write(
        tmp.path(),
        "reservations/2026/klm-zz-2026-09-01.json",
        br#"{"@type":"FlightReservation","reservationNumber":"ZZ",
            "reservationStatus":"http://schema.org/ReservationCancelled",
            "reservationFor":{"flightNumber":"1275",
              "airline":{"iataCode":"KL","name":"KLM"},
              "departureAirport":{"iataCode":"AMS"},
              "arrivalAirport":{"iataCode":"PRG"},
              "departureTime":"2026-09-01T09:00:00+02:00",
              "arrivalTime":"2026-09-01T10:30:00+02:00"}}"#,
    );

    let (_, index) = get_text(tmp.path(), "/").await;
    assert!(index.contains("Nothing here yet."), "{index}");

    let (status, body) = get_text(tmp.path(), "/unfiled").await;
    assert_eq!(status, StatusCode::OK);
    assert!(
        body.contains(
            "<li class=cancelled><a class=summary \
             href=\"/reservation/2026/klm-zz-2026-09-01.json\">KL1275: AMS to PRG</a> \
             <span class=\"status status-cancelled\">Cancelled</span></li>"
        ),
        "{body}"
    );
}

/// A flight to Vienna and a hotel there with no `geo` block, so the
/// hotel's only way onto the map is the geocoder.
fn unplaced_hotel_fixture(root: &Path) {
    write(
        root,
        "reservations/2026/os-q7m4t2-2026-09-03.json",
        br#"{"@type":"FlightReservation","reservationNumber":"Q7M4T2",
            "reservationFor":{"flightNumber":"372",
              "airline":{"iataCode":"OS","name":"Austrian"},
              "departureAirport":{"iataCode":"AMS"},
              "arrivalAirport":{"iataCode":"VIE"},
              "departureTime":"2026-09-03T08:00:00+02:00",
              "arrivalTime":"2026-09-03T10:00:00+02:00"}}"#,
    );
    write(
        root,
        "reservations/2026/gasthof-g-81234.json",
        br#"{"@type":"LodgingReservation","reservationNumber":"G-81234",
            "checkinDate":"2026-09-03","checkoutDate":"2026-09-05",
            "reservationFor":{"name":"Gasthof Zum Eber",
              "address":{"streetAddress":"Erfundene Gasse 9","addressLocality":"Vienna",
                         "addressCountry":"AT"}}}"#,
    );
}

/// A geocode cache that has asked about every place in the archive
/// under `root` and found nothing.
fn cache_of_misses(root: &Path) -> wayfare::geocode::Cache {
    let scan = wayfare::store::scan(
        Some(&root.join("reservations")),
        Some(&root.join("tickets")),
    )
    .unwrap();
    let entries: Vec<(String, Option<wayfare::model::Coord>)> = scan
        .segments()
        .flat_map(|s| [s.origin.as_ref(), s.destination.as_ref()])
        .flatten()
        .flat_map(wayfare::geocode::queries_for)
        .map(|q| (q.key(), None))
        .collect();
    wayfare::geocode::Cache::from_entries(entries)
}

fn app_with_cache(root: &Path, geocode: wayfare::geocode::Cache) -> axum::Router {
    router(AppState {
        trips_dir: Some(root.join("trips")),
        reservations_dir: Some(root.join("reservations")),
        tickets_dir: Some(root.join("tickets")),
        grouping: Grouper::default(),
        user: Default::default(),
        base_path: String::new(),
        csrf: Default::default(),
        flight_status: None,
        geocode,
        ticket_image_cache: Default::default(),
    })
}

/// Every substring of `body` running from `start` up to and including
/// the next `end`.
fn fragments<'a>(body: &'a str, start: &str, end: &str) -> Vec<&'a str> {
    body.match_indices(start)
        .map(|(i, _)| {
            let rest = &body[i..];
            &rest[..rest.find(end).unwrap() + end.len()]
        })
        .collect()
}

#[tokio::test]
async fn a_place_not_looked_up_yet_is_flagged() {
    let tmp = tempfile::tempdir().unwrap();
    unplaced_hotel_fixture(tmp.path());

    let (_, body) = get_text(tmp.path(), "/trip/2026-09-vienna").await;
    assert_eq!(
        fragments(&body, "<span class=flag", "</span>"),
        [
            "<span class=flag>Not looked up</span>",
            "<span class=flag title=\"Not on the map. Gasthof Zum Eber: not looked up\">\
             Not looked up</span>",
        ]
    );
    assert_eq!(
        fragments(&body, "<details class=unlocated>", "</details>"),
        [
            "<details class=unlocated><summary>1 place not on the map (1 not looked up)</summary>\
             <ul><li>Gasthof Zum Eber <span class=where>Erfundene Gasse 9, Vienna, AT</span> \
             <span class=flag>Not looked up</span></li></ul></details>"
        ]
    );
}

#[tokio::test]
async fn a_place_the_geocoder_missed_is_flagged() {
    let tmp = tempfile::tempdir().unwrap();
    unplaced_hotel_fixture(tmp.path());
    let app = || app_with_cache(tmp.path(), cache_of_misses(tmp.path()));

    let (_, body) = get_text_with(app(), "/trip/2026-09-vienna").await;
    assert_eq!(
        fragments(&body, "<span class=flag title", "</span>"),
        [
            "<span class=flag title=\"Not on the map. Gasthof Zum Eber: no match found\">\
          Not located</span>"
        ]
    );

    let (_, index) = get_text_with(app(), "/").await;
    assert_eq!(
        fragments(&index, "<details class=unlocated>", "</details>"),
        [
            "<details class=unlocated><summary>1 place not on the map (1 not located)</summary>\
             <ul><li>Gasthof Zum Eber <span class=where>Erfundene Gasse 9, Vienna, AT</span> \
             <span class=flag>Not located</span> &middot; \
             <a href=\"/trip/2026-09-vienna\">Trip to Vienna</a></li></ul></details>"
        ]
    );
}

/// Every place resolving means nothing to flag.
#[tokio::test]
async fn airports_alone_are_not_flagged() {
    let tmp = tempfile::tempdir().unwrap();
    unplaced_hotel_fixture(tmp.path());
    fs::remove_file(tmp.path().join("reservations/2026/gasthof-g-81234.json")).unwrap();

    let (_, index) = get_text(tmp.path(), "/").await;
    assert_eq!(
        fragments(&index, "class=unlocated", ">"),
        Vec::<&str>::new()
    );
    assert_eq!(fragments(&index, "class=flag", ">"), Vec::<&str>::new());
}
