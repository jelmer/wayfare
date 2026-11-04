//! The geographic points shown on the maps.
//!
//! Two of them: [`stops`] plots one trip's itinerary on its own page,
//! and [`visited`] plots every place across all trips on the index.
//! Both resolve coordinates the same way; they differ in what they
//! keep. Coordinates come from three sources, in order:
//!
//! 1. A [`Place::coord`](crate::model::Place) parsed straight from the
//!    reservation's `geo` block. Extractors set this for hotels,
//!    stations and venues that carry it.
//! 2. The `airport-data` lookup by IATA code, which fills in flight
//!    endpoints regardless of what the reservation said.
//! 3. The [`crate::geocode`] cache, which the background warm-up fills
//!    from Nominatim for anything left over. A place the cache hasn't
//!    reached yet, or that Nominatim returned no hit for, is skipped;
//!    [`unlocated`] lists those so the pages can say what is missing.
//!
//! Travel legs contribute an origin point and a destination point;
//! stationary segments (a hotel, a restaurant, an event) contribute a
//! single point at their origin. Consecutive duplicates collapse - an
//! arrival at AMS followed by a departure from AMS is one dot, not two.
//!
//! On a trip map, home points are dropped when doing so still leaves
//! at least two points, since a round-trip from London to Rotterdam
//! otherwise zooms out to include London and the map loses the trip.
//! When dropping home would leave nothing worth plotting, the home
//! points stay so the map isn't empty. The world map keeps home.

use crate::config::Home;
use crate::geocode::Cache;
use crate::model::{Coord, Place, Segment};
use crate::trip::Trip;

/// One stop on the map: a resolved coordinate and a short label.
#[derive(Debug, Clone, PartialEq)]
pub struct Stop {
    pub coord: Coord,
    /// Short label - IATA code or place name - shown against the
    /// marker.
    pub label: String,
    /// Whether this stop is at one of the configured home locations.
    /// Used to decide which points to hide when the trip has other
    /// stops that read better on their own.
    pub is_home: bool,
}

/// Points to plot for a trip, in visit order.
///
/// Returns an empty vector when nothing on the trip resolves, or when
/// there is only one distinct location: a single dot in the middle of
/// an ocean isn't a map.
pub async fn stops(trip: &Trip, home: &Home, geocode: &Cache) -> Vec<Stop> {
    let snapshot = geocode.snapshot().await;
    let home = home.with_resolved_coords(&snapshot);
    let mut collected: Vec<Stop> = Vec::new();
    for segment in &trip.segments {
        for place in segment_places(segment) {
            if let Some(stop) = resolve(place, &home, geocode, &snapshot).await {
                push_dedup(&mut collected, stop);
            }
        }
    }

    let non_home = collected.iter().filter(|s| !s.is_home).count();
    // Home stays only when the trip has fewer than two other stops on
    // it - a one-way flight from home to Lisbon needs to keep both
    // ends so the line goes somewhere.
    let kept: Vec<Stop> = match non_home >= 2 {
        true => collected.into_iter().filter(|s| !s.is_home).collect(),
        false if non_home == 0 => return Vec::new(),
        false => collected,
    };

    if distinct(&kept) < 2 {
        return Vec::new();
    }
    kept
}

/// One place on the world map: a coordinate, a label and how many
/// trips reached it.
#[derive(Debug, Clone, PartialEq)]
pub struct Visit {
    pub coord: Coord,
    pub label: String,
    /// Number of trips that touched this location. Drives the marker
    /// size, so the places you keep going back to read as such.
    pub trips: usize,
}

/// Every distinct place across `trips`, for the index page's world
/// map.
///
/// Unlike [`stops`], this is not an itinerary: the points carry no
/// order and nothing is drawn between them. Home is kept - on a map
/// of everywhere you have been, where you live belongs on it.
///
/// Places collapse by coordinate, so the same airport across twenty
/// trips is one marker with a count of twenty rather than twenty
/// markers stacked on one pixel. The label is the first one seen for
/// that coordinate.
pub async fn visited(trips: &[&Trip], geocode: &Cache) -> Vec<Visit> {
    let mut out: Vec<Visit> = Vec::new();
    for trip in trips {
        // Per trip, so a return flight through the same airport
        // counts once rather than twice.
        let mut seen: Vec<Coord> = Vec::new();
        for segment in &trip.segments {
            for place in segment_places(segment) {
                let Some(coord) = coord_of_async(place, geocode).await else {
                    continue;
                };
                if seen.contains(&coord) {
                    continue;
                }
                seen.push(coord);
                match out.iter_mut().find(|v| v.coord == coord) {
                    Some(visit) => visit.trips += 1,
                    None => out.push(Visit {
                        coord,
                        label: place.label().to_string(),
                        trips: 1,
                    }),
                }
            }
        }
    }
    out
}

/// The places a segment contributes to the map, in the order they are
/// visited. Travel segments give origin then destination; stationary
/// ones give the single place they happen at.
pub(crate) fn segment_places(segment: &Segment) -> Vec<&Place> {
    let mut out: Vec<&Place> = Vec::new();
    if let Some(origin) = segment.origin.as_ref() {
        out.push(origin);
    }
    if segment.kind.is_travel()
        && let Some(destination) = segment.destination.as_ref()
    {
        out.push(destination);
    }
    out
}

/// Turn a [`Place`] into a [`Stop`]. Delegates to [`coord_of`] for
/// the coordinate, then wraps in a label + home flag.
async fn resolve(
    place: &Place,
    home: &Home,
    geocode: &Cache,
    snapshot: &crate::geocode::Snapshot,
) -> Option<Stop> {
    let coord = coord_of_async(place, geocode).await?;
    Some(Stop {
        coord,
        label: place.label().to_string(),
        is_home: !home.is_empty() && home.matches(place, snapshot),
    })
}

/// The best coordinate we have for a place. Tries three sources in
/// order:
///
/// 1. The reservation's own `geo` block ([`Place::coord`]).
/// 2. The bundled `airport-data` set, if the place is an airport
///    with an IATA code.
/// 3. A [`Snapshot`] of the geocode cache, which the async caller
///    took earlier under the cache's lock.
///
/// Used by the map and by the grouper's merge pass. Sync so callers
/// don't have to make the whole grouper async.
pub fn coord_of(place: &Place, geocode: &crate::geocode::Snapshot) -> Option<Coord> {
    locate(place, geocode).ok()
}

/// Why a place has no coordinate.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Unlocated {
    /// Every geocoder query for it came back empty, or there was
    /// nothing to ask (an IATA code the airport data doesn't know).
    NotFound,
    /// Some query hasn't been answered: the background warm-up hasn't
    /// reached it, the lookup failed, or geocoding is turned off.
    NotLookedUp,
}

impl Unlocated {
    /// Short badge text.
    pub fn label(self) -> &'static str {
        match self {
            Unlocated::NotFound => "Not located",
            Unlocated::NotLookedUp => "Not looked up",
        }
    }

    /// The reason, as a phrase to follow a place's name.
    pub fn reason(self) -> &'static str {
        match self {
            Unlocated::NotFound => "no match found",
            Unlocated::NotLookedUp => "not looked up",
        }
    }
}

/// Like [`coord_of`], but says why a place has no coordinate.
pub fn locate(place: &Place, geocode: &crate::geocode::Snapshot) -> Result<Coord, Unlocated> {
    if let Some(c) = place.coord {
        return Ok(c);
    }
    if let Some(c) = airport_coord(place.iata()) {
        return Ok(c);
    }
    match geocode.get(place) {
        Some(Some(c)) => Ok(c),
        Some(None) => Err(Unlocated::NotFound),
        None => Err(Unlocated::NotLookedUp),
    }
}

/// A place left off the map, and the first trip it turned up on.
#[derive(Debug, Clone)]
pub struct Miss<'a> {
    pub place: &'a Place,
    pub why: Unlocated,
    pub trip: &'a Trip,
}

/// The places of `segments` that [`stops`] and [`visited`] leave out
/// for want of a coordinate, each listed once with the trip it first
/// turned up on. Cancelled bookings aren't on the map, so they are
/// skipped.
pub fn unlocated<'a>(segments: impl IntoIterator<Item = (&'a Trip, &'a Segment)>) -> Vec<Miss<'a>> {
    let mut out: Vec<Miss<'a>> = Vec::new();
    for (trip, segment) in segments.into_iter().filter(|(_, s)| !s.cancelled) {
        for place in segment_places(segment) {
            let Err(why) = trip.locate(place) else {
                continue;
            };
            if out.iter().any(|m| same_spot(m.place, place)) {
                continue;
            }
            out.push(Miss { place, why, trip });
        }
    }
    out
}

/// Whether two places would be looked up the same way. Unlike
/// [`Place::same_as`] this keeps two hotels in one town apart.
fn same_spot(a: &Place, b: &Place) -> bool {
    a.label() == b.label() && a.address == b.address && a.locality == b.locality
}

/// Async companion to [`coord_of`] that takes the cache directly
/// (no snapshot needed). Handy for one-off lookups.
async fn coord_of_async(place: &Place, geocode: &Cache) -> Option<Coord> {
    if let Some(c) = place.coord {
        return Some(c);
    }
    if let Some(c) = airport_coord(place.iata()) {
        return Some(c);
    }
    geocode.get(place).await.flatten()
}

/// Look up an IATA code in the bundled airport dataset.
fn airport_coord(code: Option<&str>) -> Option<Coord> {
    let code = code?.to_ascii_uppercase();
    let airport = airports().get_airport_by_iata(&code).ok()?;
    Some(Coord {
        lat: airport.latitude,
        lon: airport.longitude,
    })
}

fn airports() -> &'static airport_data::AirportData {
    static DATA: std::sync::OnceLock<airport_data::AirportData> = std::sync::OnceLock::new();
    DATA.get_or_init(airport_data::AirportData::new)
}

/// Append `stop` unless it duplicates the previous one. A layover at
/// AMS looks like an arrival at AMS then a departure from AMS; the two
/// share coordinates and would draw as one marker anyway.
fn push_dedup(out: &mut Vec<Stop>, stop: Stop) {
    if out.last().is_some_and(|s| s.coord == stop.coord) {
        return;
    }
    out.push(stop);
}

/// How many distinct coordinates are in the list. A trip whose only
/// travel is a hotel stay produces the same point twice; that isn't a
/// map.
fn distinct(stops: &[Stop]) -> usize {
    let mut seen: Vec<Coord> = Vec::new();
    for stop in stops {
        if !seen.iter().any(|c| c == &stop.coord) {
            seen.push(stop.coord);
        }
    }
    seen.len()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{Place, Segment, SegmentKind, Timestamp, parse_timestamp};
    use crate::store::{Reservation, Scan};
    use crate::trip::{Grouper, group};

    fn ts(s: &str) -> Timestamp {
        parse_timestamp(s).expect("valid timestamp")
    }

    fn flight(from: &str, to: &str, start: &str, end: &str) -> Segment {
        Segment {
            source: format!("2026/{from}-{to}-{start}.json"),
            kind: SegmentKind::Flight,
            reservation_number: Some(format!("{from}{to}")),
            provider: Some("KLM".to_string()),
            under_name: Vec::new(),
            code: Some("100".to_string()),
            provider_code: Some("KL".to_string()),
            start: ts(start),
            end: Some(ts(end)),
            origin: Some(Place {
                code: Some(from.to_string()),
                code_is_iata: true,
                ..Default::default()
            }),
            destination: Some(Place {
                code: Some(to.to_string()),
                code_is_iata: true,
                ..Default::default()
            }),
            detail: None,
            url: None,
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

    fn hotel(name: &str, coord: Coord, start: &str, end: &str) -> Segment {
        Segment {
            source: format!("2026/{name}-{start}.json"),
            kind: SegmentKind::Lodging,
            reservation_number: Some(name.to_string()),
            provider: Some(name.to_string()),
            under_name: Vec::new(),
            code: None,
            provider_code: None,
            start: ts(start),
            end: Some(ts(end)),
            origin: Some(Place {
                name: Some(name.to_string()),
                locality: Some(name.to_string()),
                coord: Some(coord),
                ..Default::default()
            }),
            destination: None,
            detail: None,
            url: None,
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

    fn one_trip(segments: Vec<Segment>) -> Trip {
        let scan = Scan {
            reservations: vec![Reservation {
                path: "test".into(),
                segments,
            }],
            tickets: Vec::new(),
            failures: Vec::new(),
        };
        let mut trips = group(&scan, &Grouper::default());
        assert_eq!(trips.len(), 1, "expected exactly one trip");
        trips.remove(0)
    }

    fn london_home() -> Home {
        Home {
            locations: vec!["London".to_string()],
            codes: vec!["LGW".to_string(), "LHR".to_string()],
            coords: Vec::new(),
        }
    }

    /// Run `stops` under a tokio current-thread runtime, so each test
    /// stays a plain `#[test]` without pulling in `#[tokio::test]`.
    fn plot(trip: &Trip, home: &Home) -> Vec<Stop> {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("runtime")
            .block_on(stops(trip, home, &Cache::default()))
    }

    /// A round-trip with home on both ends drops the home points so
    /// the map centres on the destination rather than zooming out to
    /// fit London.
    #[test]
    fn home_points_drop_when_the_trip_has_other_stops() {
        let trip = one_trip(vec![
            flight("LHR", "AMS", "2026-05-14T08:00:00Z", "2026-05-14T10:00:00Z"),
            flight("AMS", "LIS", "2026-05-14T12:00:00Z", "2026-05-14T15:00:00Z"),
            flight("LIS", "LHR", "2026-05-17T18:00:00Z", "2026-05-17T22:00:00Z"),
        ]);
        let stops = plot(&trip, &london_home());
        let labels: Vec<&str> = stops.iter().map(|s| s.label.as_str()).collect();
        assert_eq!(labels, ["AMS", "LIS"]);
        assert!(stops.iter().all(|s| !s.is_home));
    }

    /// A trip whose every stop is at home doesn't need a map. The
    /// home-drop rule would leave nothing, and drawing the two London
    /// airports as a trip would misread as "you went somewhere."
    #[test]
    fn a_trip_entirely_at_home_gets_no_map() {
        let trip = one_trip(vec![flight(
            "LGW",
            "LHR",
            "2026-05-14T08:00:00Z",
            "2026-05-14T09:00:00Z",
        )]);
        assert!(plot(&trip, &london_home()).is_empty());
    }

    /// A one-way trip has one home endpoint and one non-home one -
    /// dropping home leaves only one point, so both stay.
    #[test]
    fn a_one_way_leg_from_home_keeps_both_points() {
        let trip = one_trip(vec![flight(
            "LHR",
            "LIS",
            "2026-05-14T08:00:00Z",
            "2026-05-14T11:00:00Z",
        )]);
        let stops = plot(&trip, &london_home());
        let labels: Vec<&str> = stops.iter().map(|s| s.label.as_str()).collect();
        assert_eq!(labels, ["LHR", "LIS"]);
    }

    /// A `geo` block on the reservation is enough on its own - no
    /// airport lookup involved.
    #[test]
    fn a_geo_block_places_a_hotel() {
        let trip = one_trip(vec![
            flight("LHR", "LIS", "2026-05-14T08:00:00Z", "2026-05-14T11:00:00Z"),
            hotel(
                "Alegria",
                Coord {
                    lat: 38.72,
                    lon: -9.14,
                },
                "2026-05-14T15:00:00",
                "2026-05-17T11:00:00",
            ),
            flight("LIS", "LHR", "2026-05-17T18:00:00Z", "2026-05-17T22:00:00Z"),
        ]);
        let stops = plot(&trip, &london_home());
        let labels: Vec<&str> = stops.iter().map(|s| s.label.as_str()).collect();
        // Home dropped; LIS then Alegria then LIS. The two adjacent
        // LIS points collapse.
        assert_eq!(labels, ["LIS", "Alegria", "LIS"]);
    }

    /// A place with no coordinates and no recognised IATA code drops
    /// out silently: the alternative is a marker in the middle of the
    /// Atlantic. When only one distinct location remains, `stops`
    /// returns nothing so the caller doesn't draw a map with one dot.
    #[test]
    fn unresolvable_places_disappear() {
        // ZZ9 isn't a real IATA code, and the hotel carries no coord;
        // the whole trip resolves to just the two LHR points, which
        // collapse to a single location.
        let unresolvable = Segment {
            origin: Some(Place {
                name: Some("Somewhere".to_string()),
                code: Some("ZZ9".to_string()),
                ..Default::default()
            }),
            ..hotel(
                "Somewhere",
                Coord { lat: 0.0, lon: 0.0 },
                "2026-05-14T15:00:00",
                "2026-05-17T11:00:00",
            )
        };
        let mut unresolvable = unresolvable;
        unresolvable.origin.as_mut().unwrap().coord = None;
        let trip = one_trip(vec![
            flight("LHR", "LHR", "2026-05-14T08:00:00Z", "2026-05-14T11:00:00Z"),
            unresolvable,
        ]);
        assert!(plot(&trip, &london_home()).is_empty());
    }

    /// Run `visited` under the same current-thread runtime trick as
    /// `plot`.
    fn world(trips: &[&Trip]) -> Vec<Visit> {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("runtime")
            .block_on(visited(trips, &Cache::default()))
    }

    /// The same airport on the outbound and the return is one marker
    /// counted once, not two markers or a count of two.
    #[test]
    fn a_return_trip_counts_each_place_once() {
        let trip = one_trip(vec![
            flight("LHR", "LIS", "2026-05-14T08:00:00Z", "2026-05-14T11:00:00Z"),
            flight("LIS", "LHR", "2026-05-17T18:00:00Z", "2026-05-17T22:00:00Z"),
        ]);
        let visits = world(&[&trip]);
        let mut seen: Vec<(&str, usize)> =
            visits.iter().map(|v| (v.label.as_str(), v.trips)).collect();
        seen.sort();
        assert_eq!(seen, [("LHR", 1), ("LIS", 1)]);
    }

    /// Two trips through the same airport collapse to one marker
    /// whose count is two - that is what sizes the dot.
    #[test]
    fn repeat_visits_accumulate_across_trips() {
        let first = one_trip(vec![flight(
            "LHR",
            "LIS",
            "2026-05-14T08:00:00Z",
            "2026-05-14T11:00:00Z",
        )]);
        let second = one_trip(vec![flight(
            "LHR",
            "AMS",
            "2026-08-02T08:00:00Z",
            "2026-08-02T10:00:00Z",
        )]);
        let visits = world(&[&first, &second]);
        let mut seen: Vec<(&str, usize)> =
            visits.iter().map(|v| (v.label.as_str(), v.trips)).collect();
        seen.sort();
        assert_eq!(seen, [("AMS", 1), ("LHR", 2), ("LIS", 1)]);
    }

    /// Home is kept: the world map is about everywhere you have been,
    /// and the trip map's reason for hiding home does not apply.
    #[test]
    fn home_stays_on_the_world_map() {
        // Two non-home stops, so the trip map's home-drop rule fires.
        let trip = one_trip(vec![
            flight("LHR", "AMS", "2026-05-14T08:00:00Z", "2026-05-14T10:00:00Z"),
            flight("AMS", "LIS", "2026-05-14T12:00:00Z", "2026-05-14T15:00:00Z"),
            flight("LIS", "LHR", "2026-05-17T18:00:00Z", "2026-05-17T22:00:00Z"),
        ]);
        assert_eq!(
            plot(&trip, &london_home())
                .iter()
                .map(|s| s.label.as_str())
                .collect::<Vec<_>>(),
            ["AMS", "LIS"]
        );
        let visits = world(&[&trip]);
        let mut labels: Vec<&str> = visits.iter().map(|v| v.label.as_str()).collect();
        labels.sort();
        assert_eq!(labels, ["AMS", "LHR", "LIS"]);
    }

    /// A hotel's own `geo` block lands on the map alongside the
    /// flight endpoints that carried you there.
    #[test]
    fn a_geo_block_lands_on_the_world_map() {
        let trip = one_trip(vec![
            flight("LHR", "LIS", "2026-05-14T08:00:00Z", "2026-05-14T11:00:00Z"),
            hotel(
                "Alegria",
                Coord {
                    lat: 38.72,
                    lon: -9.14,
                },
                "2026-05-14T15:00:00",
                "2026-05-17T11:00:00",
            ),
        ]);
        let visits = world(&[&trip]);
        let mut labels: Vec<&str> = visits.iter().map(|v| v.label.as_str()).collect();
        labels.sort();
        assert_eq!(labels, ["Alegria", "LHR", "LIS"]);
        assert!(visits.iter().all(|v| v.trips == 1));
    }

    /// Places that resolve to nothing are left off rather than
    /// plotted at the origin.
    #[test]
    fn unresolvable_places_stay_off_the_world_map() {
        let mut stay = hotel(
            "Somewhere",
            Coord { lat: 0.0, lon: 0.0 },
            "2026-05-14T15:00:00",
            "2026-05-17T11:00:00",
        );
        stay.origin.as_mut().unwrap().coord = None;
        let trip = one_trip(vec![
            flight("LHR", "LIS", "2026-05-14T08:00:00Z", "2026-05-14T11:00:00Z"),
            stay,
        ]);
        let visits = world(&[&trip]);
        let mut labels: Vec<&str> = visits.iter().map(|v| v.label.as_str()).collect();
        labels.sort();
        assert_eq!(labels, ["LHR", "LIS"]);
    }

    /// No trips, no map.
    #[test]
    fn no_trips_produce_no_points() {
        assert_eq!(world(&[]), Vec::new());
    }

    /// No home configured: every point stays.
    #[test]
    fn without_home_no_filtering_happens() {
        let trip = one_trip(vec![
            flight("LHR", "AMS", "2026-05-14T08:00:00Z", "2026-05-14T10:00:00Z"),
            flight("AMS", "LHR", "2026-05-15T18:00:00Z", "2026-05-15T20:00:00Z"),
        ]);
        let stops = plot(&trip, &Home::default());
        let labels: Vec<&str> = stops.iter().map(|s| s.label.as_str()).collect();
        assert_eq!(labels, ["LHR", "AMS", "LHR"]);
    }

    fn unplaced_hotel(name: &str, start: &str, end: &str) -> Segment {
        let mut segment = hotel(name, Coord { lat: 0.0, lon: 0.0 }, start, end);
        segment.origin.as_mut().unwrap().coord = None;
        segment
    }

    fn keys(place: &Place) -> Vec<String> {
        crate::geocode::queries_for(place)
            .iter()
            .map(crate::geocode::Query::key)
            .collect()
    }

    #[test]
    fn locate_tells_unasked_from_missed() {
        let place = unplaced_hotel(
            "Gasthof Zum Eber",
            "2026-06-01T15:00:00",
            "2026-06-02T11:00:00",
        )
        .origin
        .unwrap();
        let empty = crate::geocode::Snapshot::default();
        assert_eq!(locate(&place, &empty), Err(Unlocated::NotLookedUp));

        let mut entries: Vec<(String, Option<Coord>)> =
            keys(&place).into_iter().map(|k| (k, None)).collect();
        let last = entries.pop().unwrap();
        let partial = crate::geocode::Snapshot::from_entries(entries.clone());
        assert_eq!(locate(&place, &partial), Err(Unlocated::NotLookedUp));

        entries.push(last);
        let missed = crate::geocode::Snapshot::from_entries(entries);
        assert_eq!(locate(&place, &missed), Err(Unlocated::NotFound));
    }

    #[test]
    fn an_unknown_airport_is_not_found() {
        let segment = flight("ZZX", "AMS", "2026-06-01T08:00:00Z", "2026-06-01T10:00:00Z");
        let place = segment.origin.unwrap();
        assert_eq!(
            locate(&place, &crate::geocode::Snapshot::default()),
            Err(Unlocated::NotFound)
        );
    }

    /// Each place is listed once however often it comes up, cancelled
    /// bookings aren't listed, and places that resolve aren't either.
    #[test]
    fn unlocated_lists_each_missing_place_once() {
        let mut cancelled = unplaced_hotel(
            "Pension Abgesagt",
            "2026-06-03T15:00:00",
            "2026-06-04T11:00:00",
        );
        cancelled.cancelled = true;
        let trip = one_trip(vec![
            flight("AMS", "VIE", "2026-06-01T08:00:00Z", "2026-06-01T10:00:00Z"),
            unplaced_hotel(
                "Gasthof Zum Eber",
                "2026-06-01T15:00:00",
                "2026-06-02T11:00:00",
            ),
            unplaced_hotel(
                "Gasthof Zum Eber",
                "2026-06-02T15:00:00",
                "2026-06-03T11:00:00",
            ),
            cancelled,
            flight("VIE", "AMS", "2026-06-04T08:00:00Z", "2026-06-04T10:00:00Z"),
        ]);
        let misses = unlocated(trip.segments.iter().map(|s| (&trip, s)));
        let found: Vec<(&str, Unlocated)> =
            misses.iter().map(|m| (m.place.label(), m.why)).collect();
        assert_eq!(found, [("Gasthof Zum Eber", Unlocated::NotLookedUp)]);
    }
}
