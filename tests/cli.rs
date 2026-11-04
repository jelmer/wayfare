//! End-to-end test of the command line, driven against a directory
//! laid out the way mailsift files its artifacts.
//!
//! These run the real binary, so they cover the argument parsing and
//! the output formatting in `main.rs` that the HTTP tests never reach.
//! `XDG_DATA_HOME` points at a temporary directory, so a run never
//! touches the trips the developer actually has on disk.

use std::fs;
use std::path::Path;
use std::process::Command;

fn write(root: &Path, rel: &str, body: &[u8]) {
    let path = root.join(rel);
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, body).unwrap();
}

/// A return flight to Lisbon with a hotel: enough to make one trip.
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

struct Output {
    status: Option<i32>,
    stdout: String,
    stderr: String,
}

/// Run the binary against `root`, with its trip store inside `root`
/// so nothing leaks into the developer's own data directory.
fn run(root: &Path, args: &[&str]) -> Output {
    let out = Command::new(env!("CARGO_BIN_EXE_tripmate"))
        .args(args)
        .arg("--reservations-dir")
        .arg(root.join("reservations"))
        .arg("--tickets-dir")
        .arg(root.join("tickets"))
        .env("XDG_DATA_HOME", root.join("data"))
        .env("XDG_CONFIG_HOME", root.join("config"))
        .env_remove("XDG_CACHE_HOME")
        .output()
        .expect("binary runs");
    Output {
        status: out.status.code(),
        stdout: String::from_utf8(out.stdout).expect("utf-8 stdout"),
        stderr: String::from_utf8(out.stderr).expect("utf-8 stderr"),
    }
}

#[test]
fn list_prints_the_inferred_trip() {
    let tmp = tempfile::tempdir().unwrap();
    fixture(tmp.path());

    let out = run(tmp.path(), &["list"]);

    assert_eq!(out.status, Some(0), "stderr: {}", out.stderr);
    assert!(out.stdout.contains("Lisbon"), "stdout: {}", out.stdout);
    assert!(
        out.stdout.contains("1 trip from 3 reservations"),
        "stdout: {}",
        out.stdout
    );
}

#[test]
fn list_on_an_empty_archive_says_so() {
    let tmp = tempfile::tempdir().unwrap();
    fs::create_dir_all(tmp.path().join("reservations")).unwrap();

    let out = run(tmp.path(), &["list"]);

    assert_eq!(out.status, Some(0), "stderr: {}", out.stderr);
    assert!(out.stdout.contains("No trips found."), "{}", out.stdout);
}

#[test]
fn stats_sums_the_archive() {
    let tmp = tempfile::tempdir().unwrap();
    fixture(tmp.path());

    let out = run(tmp.path(), &["stats"]);

    assert_eq!(out.status, Some(0), "stderr: {}", out.stderr);
    assert!(out.stdout.contains("1 trip"), "{}", out.stdout);
    assert!(out.stdout.contains("Nights:"), "{}", out.stdout);
    assert!(
        out.stdout.contains("Flights:   2 flights, 3"),
        "{}",
        out.stdout
    );
    assert!(
        out.stdout.contains("Trains:    0 journeys"),
        "{}",
        out.stdout
    );
    assert!(out.stdout.contains("Distance:  3"), "{}", out.stdout);
}

/// `create` freezes an inferred trip, which is what makes it editable.
#[test]
fn create_then_delete_round_trips_through_the_store() {
    let tmp = tempfile::tempdir().unwrap();
    fixture(tmp.path());
    let trips = tmp.path().join("data/tripmate/trips");

    let out = run(
        tmp.path(),
        &[
            "create",
            "--id",
            "lisbon",
            "--name",
            "Holiday",
            "--start",
            "2026-05-14",
            "--end",
            "2026-05-17",
        ],
    );
    assert_eq!(out.status, Some(0), "stderr: {}", out.stderr);
    assert!(out.stdout.contains("stored lisbon"), "{}", out.stdout);

    let yaml = fs::read_to_string(trips.join("lisbon.yaml")).expect("trip file written");
    assert!(yaml.contains("name: Holiday"), "{yaml}");

    let out = run(tmp.path(), &["delete", "lisbon"]);
    assert_eq!(out.status, Some(0), "stderr: {}", out.stderr);
    assert!(!trips.join("lisbon.yaml").exists(), "file should be gone");
}

/// The store refuses a trip that ends before it starts, and the CLI
/// reports it rather than writing the file anyway.
#[test]
fn create_rejects_a_trip_that_ends_before_it_starts() {
    let tmp = tempfile::tempdir().unwrap();
    fixture(tmp.path());

    let out = run(
        tmp.path(),
        &[
            "create",
            "--id",
            "backwards",
            "--start",
            "2026-05-17",
            "--end",
            "2026-05-14",
        ],
    );

    assert_eq!(out.status, Some(1));
    assert!(
        out.stderr
            .contains("ends (2026-05-14) before it starts (2026-05-17)"),
        "stderr: {}",
        out.stderr
    );
    assert!(
        !tmp.path()
            .join("data/tripmate/trips/backwards.yaml")
            .exists(),
        "nothing should be written"
    );
}

#[test]
fn deleting_an_unknown_trip_fails() {
    let tmp = tempfile::tempdir().unwrap();
    fixture(tmp.path());

    let out = run(tmp.path(), &["delete", "nope"]);

    assert_eq!(out.status, Some(1));
    assert!(out.stderr.contains("no such trip: nope"), "{}", out.stderr);
}

/// An id that could escape the store directory is refused.
#[test]
fn create_rejects_a_traversing_id() {
    let tmp = tempfile::tempdir().unwrap();
    fixture(tmp.path());

    let out = run(
        tmp.path(),
        &[
            "create",
            "--id",
            "../escape",
            "--start",
            "2026-05-14",
            "--end",
            "2026-05-17",
        ],
    );

    assert_eq!(out.status, Some(1));
    assert!(
        out.stderr.contains("must be ASCII"),
        "stderr: {}",
        out.stderr
    );
}

#[test]
fn an_unparseable_date_is_rejected_by_the_parser() {
    let tmp = tempfile::tempdir().unwrap();
    fixture(tmp.path());

    let out = run(
        tmp.path(),
        &["create", "--id", "x", "--start", "not-a-date"],
    );

    assert_eq!(out.status, Some(2), "clap exits 2 on a bad argument");
}

#[test]
fn list_marks_a_cancelled_booking() {
    let tmp = tempfile::tempdir().unwrap();
    fixture(tmp.path());
    let out = run(tmp.path(), &["list"]);
    assert_eq!(out.status, Some(0), "stderr: {}", out.stderr);

    write(
        tmp.path(),
        "reservations/2026/hotel-alegria-h-55120.json",
        br#"{"@type":"LodgingReservation","reservationNumber":"H-55120",
            "reservationStatus":"Canceled",
            "checkinDate":"2026-05-14","checkoutDate":"2026-05-17",
            "reservationFor":{"name":"Hotel Alegria",
              "address":{"streetAddress":"Rua Garrett 12","addressLocality":"Lisbon"}}}"#,
    );
    let out = run(tmp.path(), &["list"]);
    assert_eq!(out.status, Some(0), "stderr: {}", out.stderr);
    let lines: Vec<&str> = out
        .stdout
        .lines()
        .filter(|l| l.contains("Hotel Alegria"))
        .collect();
    assert_eq!(
        lines,
        vec!["      all day        Stay       Stay at Hotel Alegria in Lisbon  [cancelled]"]
    );
}
