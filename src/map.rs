//! The set of geographic points shown on a trip's map.
//!
//! The trip page renders an embedded map when it can plot at least
//! two distinct locations along the itinerary. Coordinates come from
//! three sources, in order:
//!
//! 1. A [`Place::coord`](crate::model::Place) parsed straight from the
//!    reservation's `geo` block. Extractors set this for hotels,
//!    stations and venues that carry it.
//! 2. The `airport-data` lookup by IATA code, which fills in flight
//!    endpoints regardless of what the reservation said.
//! 3. The [`crate::geocode`] cache, which the background warm-up fills
//!    from Nominatim for anything left over. A place the cache hasn't
//!    reached yet, or that Nominatim returned no hit for, is skipped.
//!
//! Travel legs contribute an origin point and a destination point;
//! stationary segments (a hotel, a restaurant, an event) contribute a
//! single point at their origin. Consecutive duplicates collapse - an
//! arrival at AMS followed by a departure from AMS is one dot, not two.
//!
//! Home points are dropped when doing so still leaves at least two
//! points on the map, since a round-trip from London to Rotterdam
//! otherwise zooms out to include London and the map loses the trip.
//! When dropping home would leave nothing worth plotting, the home
//! points stay so the map isn't empty.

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

/// The places a segment contributes to the map, in the order they are
/// visited. Travel segments give origin then destination; stationary
/// ones give the single place they happen at.
fn segment_places(segment: &Segment) -> Vec<&Place> {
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
/// 2. The bundled `airport-data` set, if `place.code` is an IATA
///    code.
/// 3. A [`Snapshot`] of the geocode cache, which the async caller
///    took earlier under the cache's lock.
///
/// Used by the map and by the grouper's merge pass. Sync so callers
/// don't have to make the whole grouper async.
pub fn coord_of(place: &Place, geocode: &crate::geocode::Snapshot) -> Option<Coord> {
    if let Some(c) = place.coord {
        return Some(c);
    }
    if let Some(c) = airport_coord(place.code.as_deref()) {
        return Some(c);
    }
    // `Some(None)` means Nominatim was asked and had no hit; treat
    // it as unresolved.
    geocode.get(place).flatten()
}

/// Async companion to [`coord_of`] that takes the cache directly
/// (no snapshot needed). Handy for one-off lookups.
async fn coord_of_async(place: &Place, geocode: &Cache) -> Option<Coord> {
    if let Some(c) = place.coord {
        return Some(c);
    }
    if let Some(c) = airport_coord(place.code.as_deref()) {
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
                ..Default::default()
            }),
            destination: Some(Place {
                code: Some(to.to_string()),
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
}
