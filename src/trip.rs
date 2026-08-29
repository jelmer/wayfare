//! Grouping segments into trips.
//!
//! mailsift files each booking on its own; nothing on disk says which
//! flight belongs with which hotel. Trips are inferred here, from the
//! one signal that is always present: time.
//!
//! Segments are sorted by start and split wherever the gap between
//! consecutive segments exceeds [`Grouping::max_gap`]. Two bookings a
//! few days apart are one trip; two bookings three weeks apart are
//! two. The gap is measured from the running end of the group so far,
//! not from the previous segment's start, so a fortnight's hotel
//! booking holds the trip open for its whole duration rather than
//! splitting on the day after check-in.
//!
//! A trip made only of stationary segments (a restaurant booking, a
//! concert at home) isn't travel, so by default those are left out
//! unless some travel segment pulls them into a trip.

use std::collections::HashMap;

use chrono::{DateTime, Duration, NaiveDate, Utc};

use crate::model::{Segment, SegmentKind};
use crate::store::{Scan, Ticket};

/// Knobs for [`group`].
#[derive(Debug, Clone, Copy)]
pub struct Grouping {
    /// Longest quiet stretch that still counts as the same trip.
    pub max_gap: Duration,
    /// Whether to keep groups that contain no travel segment.
    pub include_stationary: bool,
}

impl Default for Grouping {
    fn default() -> Self {
        Self {
            // Four days: long enough to bridge a weekend at home
            // between two legs of one trip, short enough that
            // separate trips in the same month stay separate.
            max_gap: Duration::days(4),
            include_stationary: false,
        }
    }
}

/// A group of segments that happen together, with the tickets that
/// belong to them.
#[derive(Debug)]
pub struct Trip {
    /// Stable identifier, derived from the trip's start date and
    /// destination so a URL survives a rescan.
    pub id: String,
    pub segments: Vec<Segment>,
    pub tickets: Vec<Ticket>,
}

impl Trip {
    pub fn start(&self) -> DateTime<Utc> {
        self.segments
            .iter()
            .map(|s| s.start.instant())
            .min()
            .expect("a trip is never built empty")
    }

    pub fn end(&self) -> DateTime<Utc> {
        self.segments
            .iter()
            .map(|s| s.end.unwrap_or(s.start).instant())
            .max()
            .expect("a trip is never built empty")
    }

    pub fn start_date(&self) -> NaiveDate {
        self.segments
            .iter()
            .min_by_key(|s| s.start.instant())
            .map(|s| s.start.date())
            .expect("a trip is never built empty")
    }

    pub fn end_date(&self) -> NaiveDate {
        self.segments
            .iter()
            .map(|s| s.end.unwrap_or(s.start).date())
            .max()
            .expect("a trip is never built empty")
    }

    /// Where the trip is to. Uses the destination of the first travel
    /// segment that leaves somewhere for somewhere else; failing that,
    /// wherever the trip's segments happen.
    pub fn destination(&self) -> Option<&str> {
        let outbound = self
            .segments
            .iter()
            .filter(|s| s.kind.is_travel())
            .find_map(|s| s.destination.as_ref())
            .map(|p| {
                p.locality
                    .as_deref()
                    .or(p.name.as_deref())
                    .unwrap_or(p.label())
            });
        outbound.or_else(|| self.segments.iter().find_map(Segment::locality))
    }

    /// Human-readable name: where you went, or what you did if the
    /// trip has no identifiable destination.
    pub fn title(&self) -> String {
        match self.destination() {
            Some(d) => format!("Trip to {d}"),
            None => self
                .segments
                .first()
                .map(Segment::summary)
                .unwrap_or_else(|| "Trip".to_string()),
        }
    }

    /// Nights away, counted between the first and last date.
    pub fn nights(&self) -> i64 {
        (self.end_date() - self.start_date()).num_days().max(0)
    }

    /// Tickets attached to a given segment.
    ///
    /// The sidecar's booking reference is the link, but a return
    /// booking puts the same reference on every leg, so a reference
    /// match alone would show the outbound boarding pass against the
    /// return too. Extractors are asked to name a ticket
    /// `<what-it-is>-<date>`, which in practice puts the service
    /// number and the departure date in the slug; when a slug names
    /// exactly one of the candidate segments, only that segment gets
    /// it. Slugs that distinguish nothing fall back to showing the
    /// ticket against every leg of the booking, which is better than
    /// hiding it.
    pub fn tickets_for(&self, segment: &Segment) -> Vec<&Ticket> {
        let Some(number) = segment.reservation_number.as_deref() else {
            return Vec::new();
        };
        let shared: Vec<&Segment> = self
            .segments
            .iter()
            .filter(|s| s.reservation_number.as_deref() == Some(number))
            .collect();

        self.tickets
            .iter()
            .filter(|t| t.reservation_number.as_deref() == Some(number))
            .filter(|t| match discriminate(&t.slug, &shared) {
                Some(claimed) => std::ptr::eq(claimed, segment),
                None => true,
            })
            .collect()
    }

    /// Segments grouped by the day they start on, in order. This is
    /// what the timeline renders.
    pub fn by_day(&self) -> Vec<(NaiveDate, Vec<&Segment>)> {
        let mut days: Vec<(NaiveDate, Vec<&Segment>)> = Vec::new();
        for segment in &self.segments {
            let date = segment.start.date();
            match days.last_mut() {
                Some((d, list)) if *d == date => list.push(segment),
                _ => days.push((date, vec![segment])),
            }
        }
        days
    }
}

/// The single segment a ticket slug names, if it names exactly one.
///
/// A slug is matched on its service code (`kl1023`) and on its
/// departure date, since those are what the naming convention puts
/// there. Two segments matching, or none, means the slug doesn't
/// tell them apart.
fn discriminate<'a>(slug: &str, candidates: &[&'a Segment]) -> Option<&'a Segment> {
    if candidates.len() < 2 {
        return None;
    }
    let slug = slug.to_ascii_lowercase();
    let mut matched = candidates.iter().filter(|s| {
        let by_code = s
            .service_code()
            .is_some_and(|c| slug.contains(&c.to_ascii_lowercase()));
        let by_date = slug.contains(&s.start.date().format("%Y-%m-%d").to_string());
        by_code || by_date
    });
    let first = matched.next()?;
    matched.next().is_none().then_some(*first)
}

/// Group a scan's segments into trips, newest first.
pub fn group(scan: &Scan, opts: Grouping) -> Vec<Trip> {
    let mut segments: Vec<Segment> = scan.segments().cloned().collect();
    // Sort by start, then by end: a multi-night stay beginning on the
    // same day as a flight should follow the flight that got you
    // there rather than interleave arbitrarily.
    segments.sort_by_key(|s| (s.start.instant(), s.end.map(|e| e.instant())));

    let mut groups: Vec<Vec<Segment>> = Vec::new();
    // End of the group being built, so a long stay keeps the trip open
    // for its whole duration.
    let mut open_until: Option<DateTime<Utc>> = None;
    for segment in segments {
        let start = segment.start.instant();
        let segment_end = segment.end.unwrap_or(segment.start).instant().max(start);
        match open_until {
            Some(end) if start - end <= opts.max_gap => {
                groups.last_mut().expect("open group exists").push(segment);
                open_until = Some(end.max(segment_end));
            }
            _ => {
                groups.push(vec![segment]);
                open_until = Some(segment_end);
            }
        }
    }

    let mut tickets = tickets_by_number(&scan.tickets);
    let mut trips: Vec<Trip> = groups
        .into_iter()
        .filter(|g| opts.include_stationary || g.iter().any(|s| s.kind.is_travel()))
        .map(|segments| {
            let tickets = collect_tickets(&segments, &mut tickets);
            Trip {
                id: String::new(),
                segments,
                tickets,
            }
        })
        .collect();

    // Newest first: the trip you care about is usually the next one.
    trips.sort_by_key(|t| std::cmp::Reverse(t.start()));
    assign_ids(&mut trips);
    trips
}

/// Index tickets by the booking reference in their sidecar. Tickets
/// without one can't be attached to anything and are dropped here.
fn tickets_by_number(tickets: &[Ticket]) -> HashMap<String, Vec<Ticket>> {
    let mut out: HashMap<String, Vec<Ticket>> = HashMap::new();
    for ticket in tickets {
        if let Some(number) = ticket.reservation_number.as_deref() {
            out.entry(number.to_string())
                .or_default()
                .push(ticket.clone());
        }
    }
    out
}

/// Take the tickets belonging to these segments out of the index.
///
/// Removing rather than copying means a booking reference reused
/// across trips (some vendors recycle them) attaches its tickets to
/// the earliest trip that claims them instead of to every one.
fn collect_tickets(segments: &[Segment], index: &mut HashMap<String, Vec<Ticket>>) -> Vec<Ticket> {
    let mut out = Vec::new();
    for segment in segments {
        if let Some(number) = segment.reservation_number.as_deref()
            && let Some(found) = index.remove(number)
        {
            out.extend(found);
        }
    }
    out
}

/// Give each trip a URL-safe identifier. Start date plus destination
/// is stable across rescans; a numeric suffix disambiguates the rare
/// case of two trips to the same place on the same day.
fn assign_ids(trips: &mut [Trip]) {
    let mut seen: HashMap<String, usize> = HashMap::new();
    for trip in trips.iter_mut() {
        let base = format!(
            "{}-{}",
            trip.start_date().format("%Y-%m-%d"),
            slug(trip.destination().unwrap_or("trip"))
        );
        let count = seen.entry(base.clone()).or_insert(0);
        *count += 1;
        trip.id = match *count {
            1 => base,
            n => format!("{base}-{n}"),
        };
    }
}

/// Lowercase ASCII slug, collapsing anything else to a single dash.
fn slug(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut dash = false;
    for c in s.chars() {
        if c.is_ascii_alphanumeric() {
            out.push(c.to_ascii_lowercase());
            dash = false;
        } else if !dash {
            out.push('-');
            dash = true;
        }
    }
    let trimmed = out.trim_matches('-').to_string();
    if trimmed.is_empty() {
        "trip".to_string()
    } else {
        trimmed
    }
}

/// Split trips into those still to come and those already over,
/// relative to `now`. A trip counts as upcoming until its last segment
/// has ended.
pub fn partition(trips: Vec<Trip>, now: DateTime<Utc>) -> (Vec<Trip>, Vec<Trip>) {
    let (mut upcoming, past): (Vec<Trip>, Vec<Trip>) =
        trips.into_iter().partition(|t| t.end() >= now);
    // Upcoming reads best soonest-first; past stays newest-first.
    upcoming.sort_by_key(Trip::start);
    (upcoming, past)
}

/// Segment kinds present in a trip, for the summary line on the trip
/// list.
pub fn kind_counts(trip: &Trip) -> Vec<(SegmentKind, usize)> {
    let mut counts: Vec<(SegmentKind, usize)> = Vec::new();
    for segment in &trip.segments {
        match counts.iter_mut().find(|(k, _)| *k == segment.kind) {
            Some((_, n)) => *n += 1,
            None => counts.push((segment.kind, 1)),
        }
    }
    counts.sort_by_key(|(k, _)| *k);
    counts
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{Place, Timestamp, parse_timestamp};
    use crate::store::Reservation;

    fn ts(s: &str) -> Timestamp {
        parse_timestamp(s).expect("valid timestamp")
    }

    fn travel(number: &str, from: &str, to: &str, start: &str, end: &str) -> Segment {
        Segment {
            kind: SegmentKind::Flight,
            reservation_number: Some(number.to_string()),
            provider: Some("KLM".to_string()),
            under_name: None,
            code: Some("100".to_string()),
            provider_code: Some("KL".to_string()),
            start: ts(start),
            end: Some(ts(end)),
            origin: Some(Place {
                code: Some(from.to_string()),
                locality: Some(from.to_string()),
                ..Default::default()
            }),
            destination: Some(Place {
                code: Some(to.to_string()),
                locality: Some(to.to_string()),
                ..Default::default()
            }),
            detail: None,
            url: None,
        }
    }

    fn stay(number: &str, name: &str, start: &str, end: &str) -> Segment {
        Segment {
            kind: SegmentKind::Lodging,
            reservation_number: Some(number.to_string()),
            provider: Some(name.to_string()),
            under_name: None,
            code: None,
            provider_code: None,
            start: ts(start),
            end: Some(ts(end)),
            origin: Some(Place {
                name: Some(name.to_string()),
                ..Default::default()
            }),
            destination: None,
            detail: None,
            url: None,
        }
    }

    fn scan_of(segments: Vec<Segment>, tickets: Vec<Ticket>) -> Scan {
        Scan {
            reservations: vec![Reservation {
                path: "test".into(),
                segments,
            }],
            tickets,
            failures: Vec::new(),
        }
    }

    fn ticket(slug: &str, number: &str) -> Ticket {
        Ticket {
            path: format!("/tickets/{slug}.pdf").into(),
            slug: slug.to_string(),
            content_type: "application/pdf".to_string(),
            reservation_number: Some(number.to_string()),
            under_name: None,
            provider: None,
        }
    }

    #[test]
    fn nearby_segments_form_one_trip() {
        let scan = scan_of(
            vec![
                travel(
                    "A",
                    "AMS",
                    "LIS",
                    "2026-05-14T07:25:00Z",
                    "2026-05-14T09:50:00Z",
                ),
                stay(
                    "H",
                    "Hotel Alegria",
                    "2026-05-14T15:00:00",
                    "2026-05-18T11:00:00",
                ),
                travel(
                    "A",
                    "LIS",
                    "AMS",
                    "2026-05-18T18:40:00Z",
                    "2026-05-18T22:55:00Z",
                ),
            ],
            Vec::new(),
        );
        let trips = group(&scan, Grouping::default());
        assert_eq!(trips.len(), 1);
        assert_eq!(trips[0].segments.len(), 3);
        assert_eq!(trips[0].title(), "Trip to LIS");
        assert_eq!(trips[0].nights(), 4);
        assert_eq!(trips[0].id, "2026-05-14-lis");
    }

    #[test]
    fn a_long_gap_splits_trips() {
        let scan = scan_of(
            vec![
                travel(
                    "A",
                    "AMS",
                    "LIS",
                    "2026-05-14T07:00:00Z",
                    "2026-05-14T09:00:00Z",
                ),
                travel(
                    "B",
                    "AMS",
                    "BER",
                    "2026-06-10T08:00:00Z",
                    "2026-06-10T10:00:00Z",
                ),
            ],
            Vec::new(),
        );
        let trips = group(&scan, Grouping::default());
        assert_eq!(trips.len(), 2);
        // Newest first.
        assert_eq!(trips[0].title(), "Trip to BER");
        assert_eq!(trips[1].title(), "Trip to LIS");
    }

    /// A long stay must hold the trip open for its whole duration.
    /// Measuring the gap from the previous segment's *start* would
    /// split a fortnight's hotel booking off from the flight home.
    #[test]
    fn a_long_stay_keeps_the_trip_open() {
        let scan = scan_of(
            vec![
                travel(
                    "A",
                    "AMS",
                    "LIS",
                    "2026-05-01T07:00:00Z",
                    "2026-05-01T09:00:00Z",
                ),
                stay("H", "Hotel", "2026-05-01T15:00:00", "2026-05-20T11:00:00"),
                travel(
                    "A",
                    "LIS",
                    "AMS",
                    "2026-05-20T18:00:00Z",
                    "2026-05-20T20:00:00Z",
                ),
            ],
            Vec::new(),
        );
        let trips = group(&scan, Grouping::default());
        assert_eq!(trips.len(), 1);
        assert_eq!(trips[0].segments.len(), 3);
        assert_eq!(trips[0].nights(), 19);
    }

    #[test]
    fn a_stationary_group_is_excluded_by_default() {
        let mut dinner = stay("D", "Taberna", "2026-05-15T19:30:00", "2026-05-15T21:30:00");
        dinner.kind = SegmentKind::Food;
        let scan = scan_of(vec![dinner], Vec::new());
        assert_eq!(group(&scan, Grouping::default()).len(), 0);

        let opts = Grouping {
            include_stationary: true,
            ..Grouping::default()
        };
        assert_eq!(group(&scan, opts).len(), 1);
    }

    /// Both legs of a return booking carry one reference, so a
    /// reference match alone showed the outbound boarding pass
    /// against the return leg too.
    #[test]
    fn a_slug_naming_one_leg_claims_the_ticket() {
        let mut out = travel(
            "A",
            "AMS",
            "LIS",
            "2026-05-14T07:25:00Z",
            "2026-05-14T09:50:00Z",
        );
        out.code = Some("1023".to_string());
        let mut back = travel(
            "A",
            "LIS",
            "AMS",
            "2026-05-17T18:40:00Z",
            "2026-05-17T22:55:00Z",
        );
        back.code = Some("1698".to_string());

        let scan = scan_of(vec![out, back], vec![ticket("klm-kl1023-2026-05-14", "A")]);
        let trips = group(&scan, Grouping::default());
        let trip = &trips[0];
        assert_eq!(trip.tickets_for(&trip.segments[0]).len(), 1);
        assert_eq!(trip.tickets_for(&trip.segments[1]).len(), 0);
    }

    /// A slug that distinguishes nothing shows against every leg
    /// rather than being hidden.
    #[test]
    fn an_ambiguous_slug_shows_on_every_leg() {
        let scan = scan_of(
            vec![
                travel(
                    "A",
                    "AMS",
                    "LIS",
                    "2026-05-14T07:25:00Z",
                    "2026-05-14T09:50:00Z",
                ),
                travel(
                    "A",
                    "LIS",
                    "AMS",
                    "2026-05-17T18:40:00Z",
                    "2026-05-17T22:55:00Z",
                ),
            ],
            vec![ticket("boarding-pass", "A")],
        );
        let trips = group(&scan, Grouping::default());
        let trip = &trips[0];
        assert_eq!(trip.tickets_for(&trip.segments[0]).len(), 1);
        assert_eq!(trip.tickets_for(&trip.segments[1]).len(), 1);
    }

    #[test]
    fn a_ticket_matches_only_its_own_booking() {
        let scan = scan_of(
            vec![travel(
                "A",
                "AMS",
                "LIS",
                "2026-05-14T07:00:00Z",
                "2026-05-14T09:00:00Z",
            )],
            vec![ticket("other", "SOMETHING-ELSE")],
        );
        let trips = group(&scan, Grouping::default());
        assert_eq!(trips[0].tickets_for(&trips[0].segments[0]).len(), 0);
    }

    #[test]
    fn days_group_segments_in_order() {
        let scan = scan_of(
            vec![
                travel(
                    "A",
                    "AMS",
                    "LIS",
                    "2026-05-14T07:00:00Z",
                    "2026-05-14T09:00:00Z",
                ),
                stay("H", "Hotel", "2026-05-14T15:00:00", "2026-05-16T11:00:00"),
                travel(
                    "A",
                    "LIS",
                    "AMS",
                    "2026-05-16T18:00:00Z",
                    "2026-05-16T20:00:00Z",
                ),
            ],
            Vec::new(),
        );
        let trips = group(&scan, Grouping::default());
        let days = trips[0].by_day();
        assert_eq!(days.len(), 2);
        assert_eq!(days[0].0, NaiveDate::from_ymd_opt(2026, 5, 14).unwrap());
        assert_eq!(days[0].1.len(), 2);
        assert_eq!(days[1].0, NaiveDate::from_ymd_opt(2026, 5, 16).unwrap());
        assert_eq!(days[1].1.len(), 1);
    }

    #[test]
    fn two_trips_to_one_place_on_one_day_get_distinct_ids() {
        let mut a = travel(
            "A",
            "AMS",
            "LIS",
            "2026-05-14T07:00:00Z",
            "2026-05-14T09:00:00Z",
        );
        a.reservation_number = Some("A".into());
        let mut b = travel(
            "B",
            "AMS",
            "LIS",
            "2026-05-14T20:00:00Z",
            "2026-05-14T22:00:00Z",
        );
        b.reservation_number = Some("B".into());
        // Force separate groups by using a gap shorter than the day.
        let scan = scan_of(vec![a, b], Vec::new());
        let opts = Grouping {
            max_gap: Duration::hours(1),
            ..Grouping::default()
        };
        let trips = group(&scan, opts);
        assert_eq!(trips.len(), 2);
        assert_eq!(trips[0].id, "2026-05-14-lis");
        assert_eq!(trips[1].id, "2026-05-14-lis-2");
    }

    #[test]
    fn partition_splits_on_the_trip_end() {
        let scan = scan_of(
            vec![
                travel(
                    "A",
                    "AMS",
                    "LIS",
                    "2026-05-14T07:00:00Z",
                    "2026-05-14T09:00:00Z",
                ),
                travel(
                    "B",
                    "AMS",
                    "BER",
                    "2026-09-10T08:00:00Z",
                    "2026-09-10T10:00:00Z",
                ),
            ],
            Vec::new(),
        );
        let trips = group(&scan, Grouping::default());
        let now = ts("2026-07-01T00:00:00Z").instant();
        let (upcoming, past) = partition(trips, now);
        assert_eq!(upcoming.len(), 1);
        assert_eq!(upcoming[0].title(), "Trip to BER");
        assert_eq!(past.len(), 1);
        assert_eq!(past[0].title(), "Trip to LIS");
    }

    #[test]
    fn kind_counts_tally_each_kind() {
        let scan = scan_of(
            vec![
                travel(
                    "A",
                    "AMS",
                    "LIS",
                    "2026-05-14T07:00:00Z",
                    "2026-05-14T09:00:00Z",
                ),
                stay("H", "Hotel", "2026-05-14T15:00:00", "2026-05-16T11:00:00"),
                travel(
                    "A",
                    "LIS",
                    "AMS",
                    "2026-05-16T18:00:00Z",
                    "2026-05-16T20:00:00Z",
                ),
            ],
            Vec::new(),
        );
        let trips = group(&scan, Grouping::default());
        assert_eq!(
            kind_counts(&trips[0]),
            vec![(SegmentKind::Flight, 2), (SegmentKind::Lodging, 1)]
        );
    }
}
