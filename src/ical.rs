//! Render a trip as an iCalendar (RFC 5545) feed.
//!
//! One VEVENT per segment, wrapped in a VCALENDAR named after the
//! trip. A cancelled booking stays in the feed with `STATUS:CANCELLED`,
//! so a subscribed calendar marks the event it already has rather than
//! silently losing it. The bytes are a pure function of the trip and its segments,
//! so the server tracks no per-feed state: subscribing is just
//! polling the same URL.
//!
//! The wire format itself - escaping, line folding, CRLF, property
//! ordering - is delegated to the `icalendar` crate. What lives here
//! is the mapping from our own [`Segment`] shape to iCalendar
//! properties, and one detail that shape gets wrong on its own:
//! `DTEND` for a `DATE` value is *exclusive* under RFC 5545, so a
//! hotel checkout on the 17th has to be written as the 18th for a
//! calendar to render the stay as three nights.
//!
//! Our three [`Timestamp`] shapes each map to a different iCalendar
//! form:
//!
//! - `Zoned` becomes a UTC `DATE-TIME`. The wall-clock time is lost,
//!   but the instant is exact.
//! - `Floating` becomes a floating `DATE-TIME` (no `Z`, no `TZID`),
//!   which is what a booking that carried no offset actually meant.
//! - `Date` becomes a `DATE` value.

use chrono::Duration;
use icalendar::{Calendar, CalendarDateTime, Component, Event, EventLike, EventStatus, Property};

use crate::model::{Place, Segment, SegmentKind, Timestamp};
use crate::trip::Trip;

/// Render one trip as a complete VCALENDAR document.
pub fn trip_to_ics(trip: &Trip) -> String {
    // `Calendar::empty` skips the crate's own baked-in PRODID and
    // VERSION so the feed identifies as wayfare rather than
    // ICALENDAR-RS.
    let mut calendar = Calendar::empty();
    calendar
        .append_property(Property::new("VERSION", "2.0"))
        .append_property(Property::new("PRODID", "-//wayfare//EN"))
        .append_property(Property::new("CALSCALE", "GREGORIAN"))
        .append_property(Property::new("METHOD", "PUBLISH"))
        .name(&trip.title());
    for segment in trip.all_segments() {
        calendar.push(event_for(trip, segment));
    }
    calendar.to_string()
}

fn event_for(trip: &Trip, segment: &Segment) -> Event {
    let mut event = Event::new();
    event.uid(&uid(trip, segment));
    apply_start(&mut event, segment.start);
    if let Some(end) = segment.end {
        apply_end(&mut event, end);
    }
    event.summary(&segment.summary());
    if let Some(location) = location_of(segment) {
        event.location(&location);
    }
    if let Some(description) = description_of(segment) {
        event.description(&description);
    }
    if let Some(url) = &segment.url {
        event.url(url);
    }
    event.add_property("CATEGORIES", segment.kind.label());
    if segment.cancelled {
        event.status(EventStatus::Cancelled);
    }
    event.done()
}

/// A stable per-segment identifier.
///
/// The reservation source alone isn't unique: a return booking is one
/// file that yields two legs. Adding the start instant separates
/// them, and prefixing the trip id keeps two trips that reference the
/// same reservation (during an edit) from colliding.
fn uid(trip: &Trip, segment: &Segment) -> String {
    let instant = segment.start.instant().format("%Y%m%dT%H%M%SZ");
    format!("{}-{}-{}@wayfare", trip.id, segment.source, instant)
}

fn apply_start(event: &mut Event, ts: Timestamp) {
    match ts {
        Timestamp::Date(d) => {
            event.starts(d);
        }
        Timestamp::Zoned(_) => {
            event.starts(ts.instant());
        }
        Timestamp::Floating(dt) => {
            event.starts(CalendarDateTime::Floating(dt));
        }
    }
}

fn apply_end(event: &mut Event, ts: Timestamp) {
    match ts {
        Timestamp::Date(d) => {
            // DTEND for a DATE is exclusive: a stay ending on the
            // 17th is emitted as the 18th so a calendar renders the
            // right number of nights. The add can only fail past
            // chrono's date range, well beyond any real booking.
            let exclusive = d.checked_add_signed(Duration::days(1)).unwrap_or(d);
            event.ends(exclusive);
        }
        Timestamp::Zoned(_) => {
            event.ends(ts.instant());
        }
        Timestamp::Floating(dt) => {
            event.ends(CalendarDateTime::Floating(dt));
        }
    }
}

/// The LOCATION for a segment: address of the place a stay or event
/// is at, or a "Origin to Destination" line for travel.
fn location_of(segment: &Segment) -> Option<String> {
    if segment.kind.is_travel() {
        let origin = segment.origin.as_ref().map(Place::describe);
        let destination = segment.destination.as_ref().map(Place::describe);
        match (origin, destination) {
            (Some(o), Some(d)) => Some(format!("{o} to {d}")),
            (Some(o), None) => Some(o.to_string()),
            (None, Some(d)) => Some(d.to_string()),
            (None, None) => None,
        }
    } else {
        let place = segment.origin.as_ref()?;
        place
            .address
            .clone()
            .or_else(|| place.name.clone())
            .or_else(|| place.locality.clone())
    }
}

/// The DESCRIPTION line: provider, booking reference, passenger and
/// party size, joined by newlines. Empty when there's nothing to add
/// beyond the summary.
fn description_of(segment: &Segment) -> Option<String> {
    let mut parts: Vec<String> = Vec::new();
    if segment.kind.is_travel()
        && let Some(provider) = &segment.provider
    {
        parts.push(provider.clone());
    }
    if let Some(number) = &segment.reservation_number {
        parts.push(format!("Ref {number}"));
    }
    if !segment.under_name.is_empty() {
        parts.push(segment.under_name.join(", "));
    }
    if segment.kind == SegmentKind::Food
        && let Some(detail) = &segment.detail
    {
        parts.push(detail.clone());
    }
    (!parts.is_empty()).then(|| parts.join("\n"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{Place, parse_timestamp};
    use crate::store::{Reservation, Scan};
    use crate::trip::{Grouper, group};

    fn ts(s: &str) -> Timestamp {
        parse_timestamp(s).expect("valid timestamp")
    }

    fn flight() -> Segment {
        Segment {
            source: "2026/klm-a.json".to_string(),
            kind: SegmentKind::Flight,
            reservation_number: Some("XK9P2R".to_string()),
            provider: Some("KLM".to_string()),
            under_name: vec!["Jelmer".to_string()],
            code: Some("1023".to_string()),
            provider_code: Some("KL".to_string()),
            start: ts("2026-05-14T07:25:00+02:00"),
            end: Some(ts("2026-05-14T09:50:00+01:00")),
            origin: Some(Place {
                code: Some("AMS".to_string()),
                code_is_iata: true,
                locality: Some("Amsterdam".to_string()),
                ..Default::default()
            }),
            destination: Some(Place {
                code: Some("LIS".to_string()),
                code_is_iata: true,
                locality: Some("Lisbon".to_string()),
                ..Default::default()
            }),
            detail: None,
            url: Some("https://klm.example/booking".to_string()),
            seat: None,
            cabin: None,
            price: None,
            num_adults: None,
            num_rooms: None,
            actions: Vec::new(),
            barcodes: Vec::new(),
            ticket_urls: Vec::new(),
            cancelled: false,
            status: None,
            booking_time: None,
            checkin_url: None,
            checkin_opens: None,
        }
    }

    /// Wrap segments into a scan and let the grouper build a trip.
    /// The `Trip` struct has private fields, and this is how the rest
    /// of the crate constructs one in tests.
    fn trip_of(segments: Vec<Segment>) -> Trip {
        let scan = Scan {
            reservations: vec![Reservation {
                path: "test".into(),
                segments,
            }],
            tickets: Vec::new(),
            failures: Vec::new(),
        };
        let mut ctx = Grouper::default();
        // Include lodging-only fixtures, which are stationary and
        // would otherwise be filtered.
        ctx.grouping.include_stationary = true;
        let mut trips = group(&scan, &ctx);
        assert_eq!(trips.len(), 1, "fixture didn't produce one trip");
        trips.pop().expect("one trip")
    }

    fn body(trip: &Trip) -> String {
        trip_to_ics(trip)
    }

    #[test]
    fn zoned_times_are_emitted_as_utc() {
        let text = body(&trip_of(vec![flight()]));
        // 07:25 +02:00 is 05:25Z; 09:50 +01:00 is 08:50Z.
        assert!(
            text.contains("DTSTART:20260514T052500Z"),
            "missing DTSTART: {text}"
        );
        assert!(
            text.contains("DTEND:20260514T085000Z"),
            "missing DTEND: {text}"
        );
    }

    #[test]
    fn floating_times_stay_floating() {
        let mut s = flight();
        s.start = ts("2026-05-14T07:25:00");
        s.end = Some(ts("2026-05-14T09:50:00"));
        let text = body(&trip_of(vec![s]));
        assert!(text.contains("DTSTART:20260514T072500"));
        assert!(text.contains("DTEND:20260514T095000"));
        // No trailing Z on a floating value: that would misread as UTC.
        assert!(!text.contains("DTSTART:20260514T072500Z"));
    }

    /// A hotel checkout on the 17th is the 18th on the wire: DTEND
    /// for a DATE is exclusive. Every spec-compliant calendar renders
    /// the stay as three nights this way.
    #[test]
    fn date_only_dtend_is_exclusive() {
        let mut s = flight();
        s.kind = SegmentKind::Lodging;
        s.start = ts("2026-05-14");
        s.end = Some(ts("2026-05-17"));
        s.origin = Some(Place {
            name: Some("Hotel Alegria".to_string()),
            ..Default::default()
        });
        s.destination = None;
        let text = body(&trip_of(vec![s]));
        assert!(text.contains("DTSTART;VALUE=DATE:20260514"));
        assert!(text.contains("DTEND;VALUE=DATE:20260518"));
    }

    #[test]
    fn envelope_and_headers_are_present() {
        let text = body(&trip_of(vec![flight()]));
        assert!(text.starts_with("BEGIN:VCALENDAR"));
        assert!(text.trim_end().ends_with("END:VCALENDAR"));
        assert!(text.contains("VERSION:2.0"));
        assert!(text.contains("PRODID:-//wayfare//EN"));
        assert!(text.contains("BEGIN:VEVENT"));
        assert!(text.contains("END:VEVENT"));
    }

    #[test]
    fn only_our_prodid_appears() {
        // The `icalendar` crate defaults to its own PRODID; we
        // override it so the feed identifies as wayfare. Regression
        // guard against the two coexisting.
        let text = body(&trip_of(vec![flight()]));
        assert_eq!(
            text.matches("PRODID:").count(),
            1,
            "duplicate PRODID lines: {text}"
        );
        assert!(!text.contains("ICALENDAR-RS"), "{text}");
    }

    #[test]
    fn lines_end_with_crlf() {
        let text = body(&trip_of(vec![flight()]));
        // RFC 5545 mandates CRLF line endings; a lone LF trips up
        // strict parsers.
        assert!(text.contains("\r\n"));
        assert!(
            !text.replace("\r\n", "").contains('\n'),
            "found a bare LF: {text:?}"
        );
    }

    #[test]
    fn a_semicolon_in_a_value_is_escaped() {
        let mut s = flight();
        s.provider = Some("KLM; Air France".to_string());
        let text = body(&trip_of(vec![s]));
        assert!(text.contains("KLM\\; Air France"), "not escaped: {text}");
    }

    #[test]
    fn a_newline_in_description_is_escaped() {
        // The description joins several fields with newlines and
        // those must reach the wire as literal `\n`.
        let text = body(&trip_of(vec![flight()]));
        assert!(text.contains("KLM\\nRef XK9P2R"), "not escaped: {text}");
    }

    #[test]
    fn a_long_line_is_folded() {
        let mut s = flight();
        s.provider = Some("A".repeat(200));
        let text = body(&trip_of(vec![s]));
        for line in text.split("\r\n") {
            assert!(
                line.len() <= 75,
                "line longer than 75 octets: {} ({line})",
                line.len()
            );
        }
        // Continuation lines start with a space.
        assert!(
            text.contains("\r\n "),
            "no folded continuation found: {text}"
        );
    }

    #[test]
    fn location_for_travel_names_both_ends() {
        let text = body(&trip_of(vec![flight()]));
        assert!(text.contains("LOCATION:Amsterdam to Lisbon"), "{text}");
    }

    #[test]
    fn location_for_a_stay_is_its_address() {
        let mut s = flight();
        s.kind = SegmentKind::Lodging;
        s.origin = Some(Place {
            name: Some("Hotel Alegria".to_string()),
            address: Some("Rua Garrett 12, Lisbon".to_string()),
            ..Default::default()
        });
        s.destination = None;
        let text = body(&trip_of(vec![s]));
        assert!(text.contains("LOCATION:Rua Garrett 12\\, Lisbon"), "{text}");
    }

    #[test]
    fn segments_get_stable_unique_uids() {
        // A return booking: two legs, same reservation number,
        // different start times. Same-file legs also happen in
        // practice; the start instant is what has to distinguish them.
        let mut a = flight();
        a.source = "2026/return.json".to_string();
        a.start = ts("2026-05-14T07:25:00Z");
        a.end = Some(ts("2026-05-14T09:25:00Z"));
        let mut b = flight();
        b.source = "2026/return.json".to_string();
        b.start = ts("2026-05-17T18:40:00Z");
        b.end = Some(ts("2026-05-17T20:40:00Z"));
        let text = body(&trip_of(vec![a, b]));
        let uids: Vec<&str> = text
            .lines()
            .filter_map(|l| l.strip_prefix("UID:"))
            .collect();
        assert_eq!(uids.len(), 2);
        assert_ne!(uids[0], uids[1], "return-leg UIDs collided: {text}");
        assert!(uids[0].ends_with("@wayfare"));
    }

    #[test]
    fn each_segment_gets_one_event() {
        let mut a = flight();
        a.source = "2026/a.json".to_string();
        a.reservation_number = Some("A".to_string());
        let mut b = flight();
        b.source = "2026/b.json".to_string();
        b.reservation_number = Some("B".to_string());
        b.start = ts("2026-05-15T07:25:00+02:00");
        b.end = Some(ts("2026-05-15T09:50:00+01:00"));
        let text = body(&trip_of(vec![a, b]));
        assert_eq!(text.matches("BEGIN:VEVENT").count(), 2);
        assert_eq!(text.matches("END:VEVENT").count(), 2);
    }

    #[test]
    fn calendar_name_is_the_trip_title() {
        let text = body(&trip_of(vec![flight()]));
        assert!(text.contains("X-WR-CALNAME:"), "{text}");
    }

    fn status_lines(text: &str) -> Vec<&str> {
        text.lines().filter(|l| l.starts_with("STATUS:")).collect()
    }

    #[test]
    fn a_cancelled_booking_is_exported_as_cancelled() {
        let mut trip = trip_of(vec![flight()]);
        let mut gone = flight();
        gone.source = "2026/gone.json".to_string();
        gone.start = ts("2026-05-15T07:25:00+02:00");
        gone.end = Some(ts("2026-05-15T09:50:00+01:00"));
        gone.cancelled = true;
        trip.cancelled.push(gone);
        let text = body(&trip);
        assert_eq!(text.matches("BEGIN:VEVENT").count(), 2);
        assert_eq!(status_lines(&text), vec!["STATUS:CANCELLED"]);
    }

    #[test]
    fn a_confirmed_booking_has_no_status() {
        let text = body(&trip_of(vec![flight()]));
        assert_eq!(status_lines(&text), Vec::<&str>::new());
    }
}
