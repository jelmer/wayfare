//! Totals across a set of trips: nights, flights, distance flown, and
//! countries visited.
//!
//! Nights and flight counts come from the segments as-is. Distance
//! comes from an IATA lookup ([`airport_data`]): a flight whose codes
//! we can't resolve counts as a flight but contributes no miles,
//! which is honest - guessing at a distance from what remains would
//! read as a fact.
//!
//! Non-flight travel (train, bus, ferry) is left out of the distance
//! total: without station or port coordinates in the reservation there
//! is nothing to measure it from.
//!
//! Countries are aggregated across every segment's origin and
//! destination that [`crate::country::country_of`] can place: an
//! airport with a known IATA code, a station or terminal with an
//! `addressCountry`, a hotel whose address ends in a country. A
//! flight to Lisbon and back to Amsterdam counts both PT and NL, so
//! home is included as long as it is somewhere flown from or to, and
//! the total reads as "countries you set foot in" rather than
//! "countries away from home". A place that names only a city
//! contributes nothing rather than a guess.

use std::collections::{BTreeMap, BTreeSet};

use crate::country::country_of;
use crate::model::{Segment, SegmentKind};
use crate::trip::Trip;

/// One aggregate view of a set of trips.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Totals {
    /// How many trips fed into these totals.
    pub trips: usize,
    /// Nights away, summed across trips. Uses [`Trip::nights`] on each.
    pub nights: i64,
    /// Flight segments across the trips.
    pub flights: usize,
    /// Distance flown in kilometres, summed across every flight whose
    /// origin and destination both resolve to a known IATA airport.
    pub distance_km: u64,
    /// ISO 3166-1 alpha-2 codes of the countries any segment touched.
    pub countries: BTreeSet<String>,
    /// How many flights the IATA lookup didn't recognise, so a caller
    /// can say "distance is a lower bound" rather than pretend it is
    /// the whole picture.
    pub flights_unknown_route: usize,
    /// Cost of the segments that carried a price, grouped by ISO 4217
    /// currency code. Kept per-currency because converting through a
    /// live rate would drift with time - the underlying numbers stay
    /// stable this way.
    pub cost: BTreeMap<String, f64>,
}

impl Totals {
    /// Aggregate over a sequence of trips.
    pub fn of<'a>(trips: impl IntoIterator<Item = &'a Trip>) -> Self {
        let mut out = Self::default();
        for trip in trips {
            out.trips += 1;
            out.nights += trip.nights();
            for segment in &trip.segments {
                out.add_segment(segment);
            }
        }
        out
    }

    fn add_segment(&mut self, segment: &Segment) {
        if let Some(price) = &segment.price {
            *self.cost.entry(price.currency.clone()).or_default() += price.amount;
        }
        for place in [&segment.origin, &segment.destination]
            .into_iter()
            .flatten()
        {
            if let Some(country) = country_of(place) {
                self.countries.insert(country.alpha2.to_string());
            }
        }
        if segment.kind != SegmentKind::Flight {
            return;
        }
        self.flights += 1;

        let data = airports();
        let lookup = |place: Option<&crate::model::Place>| -> Option<&airport_data::Airport> {
            let code = place?.code.as_deref()?.to_ascii_uppercase();
            data.get_airport_by_iata(&code).ok()
        };
        let origin = lookup(segment.origin.as_ref());
        let destination = lookup(segment.destination.as_ref());
        match (origin, destination) {
            (Some(o), Some(d)) => {
                self.distance_km +=
                    haversine_km(o.latitude, o.longitude, d.latitude, d.longitude).round() as u64;
            }
            _ => self.flights_unknown_route += 1,
        }
    }
}

/// The shared IATA lookup. Loaded lazily so tests and short-lived
/// commands don't pay for it up front.
fn airports() -> &'static airport_data::AirportData {
    static DATA: std::sync::OnceLock<airport_data::AirportData> = std::sync::OnceLock::new();
    DATA.get_or_init(airport_data::AirportData::new)
}

/// Great-circle distance in kilometres between two `(lat, lon)` points
/// in degrees. Earth radius taken as the mean 6371 km, which is what
/// aviation distances are normally quoted against.
fn haversine_km(lat1: f64, lon1: f64, lat2: f64, lon2: f64) -> f64 {
    let r = 6371.0_f64;
    let (phi1, phi2) = (lat1.to_radians(), lat2.to_radians());
    let dphi = (lat2 - lat1).to_radians();
    let dlambda = (lon2 - lon1).to_radians();
    let a = (dphi / 2.0).sin().powi(2) + phi1.cos() * phi2.cos() * (dlambda / 2.0).sin().powi(2);
    2.0 * r * a.sqrt().asin()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{Place, Timestamp, parse_timestamp};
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

    fn stay(name: &str, start: &str, end: &str) -> Segment {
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

    fn scan_of(segments: Vec<Segment>) -> Scan {
        Scan {
            reservations: vec![Reservation {
                path: "test".into(),
                segments,
            }],
            tickets: Vec::new(),
            failures: Vec::new(),
        }
    }

    #[test]
    fn haversine_matches_known_distance() {
        // AMS (52.309, 4.763) to LIS (38.770, -9.128) is about 1850 km.
        let d = haversine_km(52.309069, 4.763385, 38.770043, -9.128165);
        assert!(
            (1840.0..1860.0).contains(&d),
            "AMS-LIS should be ~1850 km, got {d}"
        );
    }

    #[test]
    fn flights_add_distance_and_countries() {
        let scan = scan_of(vec![
            flight("AMS", "LIS", "2026-05-14T07:00:00Z", "2026-05-14T09:00:00Z"),
            flight("LIS", "AMS", "2026-05-17T18:00:00Z", "2026-05-17T20:00:00Z"),
        ]);
        let trips = group(&scan, &Grouper::default());
        let totals = Totals::of(trips.iter());
        assert_eq!(totals.trips, 1);
        assert_eq!(totals.flights, 2);
        assert_eq!(totals.flights_unknown_route, 0);
        assert!(
            (3680..3720).contains(&totals.distance_km),
            "AMS-LIS return should be ~3700 km, got {}",
            totals.distance_km
        );
        assert_eq!(
            totals.countries,
            ["NL", "PT"].into_iter().map(String::from).collect()
        );
    }

    /// A flight we can't resolve counts, but doesn't invent a distance.
    #[test]
    fn an_unknown_route_still_counts_as_a_flight() {
        // XXX and ZZZ are unassigned by IATA and don't appear in the
        // lookup, so a leg between them has no coordinates to measure.
        let scan = scan_of(vec![flight(
            "XXX",
            "ZZZ",
            "2026-05-14T07:00:00Z",
            "2026-05-14T09:00:00Z",
        )]);
        let trips = group(&scan, &Grouper::default());
        let totals = Totals::of(trips.iter());
        assert_eq!(totals.flights, 1);
        assert_eq!(totals.flights_unknown_route, 1);
        assert_eq!(totals.distance_km, 0);
        assert!(totals.countries.is_empty());
    }

    /// Trains, hotels and the like are not flights, so they don't
    /// bring in a distance and don't bump the flight count.
    #[test]
    fn non_flight_segments_do_not_contribute_distance() {
        let scan = scan_of(vec![
            flight("AMS", "LIS", "2026-05-14T07:00:00Z", "2026-05-14T09:00:00Z"),
            stay("Hotel", "2026-05-14T15:00:00", "2026-05-17T11:00:00"),
            flight("LIS", "AMS", "2026-05-17T18:00:00Z", "2026-05-17T20:00:00Z"),
        ]);
        let trips = group(&scan, &Grouper::default());
        let totals = Totals::of(trips.iter());
        assert_eq!(totals.flights, 2);
        assert_eq!(totals.nights, 3);
    }

    /// A hotel whose address ends in a country name puts that
    /// country on the list, even though no flight went there.
    #[test]
    fn lodging_addresses_count_towards_countries() {
        let mut hotel = stay("Ryokan", "2026-05-14T15:00:00", "2026-05-17T11:00:00");
        hotel.origin.as_mut().unwrap().address = Some("1-1 Chiyoda, Tokyo, Japan".to_string());
        let scan = scan_of(vec![
            flight("AMS", "LIS", "2026-05-14T07:00:00Z", "2026-05-14T09:00:00Z"),
            hotel,
        ]);
        let trips = group(&scan, &Grouper::default());
        let totals = Totals::of(trips.iter());
        assert_eq!(
            totals.countries,
            ["JP", "NL", "PT"].into_iter().map(String::from).collect()
        );
    }

    /// A bus terminal with a structured `addressCountry` counts the
    /// same way as an airport code would.
    #[test]
    fn a_places_country_field_counts() {
        let mut bus = flight("XXX", "ZZZ", "2026-05-14T07:00:00Z", "2026-05-14T09:00:00Z");
        bus.kind = SegmentKind::Bus;
        bus.origin = Some(Place {
            name: Some("Terminal Bus-Sur Punta Arenas".to_string()),
            country: Some("Chile".to_string()),
            ..Default::default()
        });
        bus.destination = Some(Place {
            name: Some("Terminal El Calafate".to_string()),
            country: Some("AR".to_string()),
            ..Default::default()
        });
        let scan = scan_of(vec![bus]);
        let trips = group(&scan, &Grouper::default());
        let totals = Totals::of(trips.iter());
        assert_eq!(totals.flights, 0);
        assert_eq!(
            totals.countries,
            ["AR", "CL"].into_iter().map(String::from).collect()
        );
    }

    #[test]
    fn totals_sum_across_trips() {
        let scan = scan_of(vec![
            flight("AMS", "LIS", "2026-05-14T07:00:00Z", "2026-05-14T09:00:00Z"),
            flight("AMS", "BER", "2026-06-10T08:00:00Z", "2026-06-10T10:00:00Z"),
        ]);
        let trips = group(&scan, &Grouper::default());
        assert_eq!(trips.len(), 2);
        let totals = Totals::of(trips.iter());
        assert_eq!(totals.trips, 2);
        assert_eq!(totals.flights, 2);
        assert_eq!(
            totals.countries,
            ["DE", "NL", "PT"].into_iter().map(String::from).collect()
        );
    }
}
