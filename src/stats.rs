//! Totals across a set of trips: nights, journeys, distance travelled,
//! and countries visited.
//!
//! Nights and journey counts come from the segments as-is. Distance
//! comes from the same coordinate lookup the map uses
//! ([`crate::map::coord_of`]): the reservation's own `geo` block, the
//! bundled airport data for IATA codes, or the geocode cache. A journey
//! whose ends we can't both place counts as a journey but contributes
//! no distance, which is honest - guessing at a distance from what
//! remains would read as a fact.
//!
//! Flights and trains are summed separately as well as together with
//! buses and ferries, which only show up in the overall travel total.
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
//!
//! [`DaysAway`] counts calendar days away per month and per year, for
//! the charts on the index page, and [`past_years`] sums up past trips
//! per year for the headings on the trip list.

use std::collections::{BTreeMap, BTreeSet};

use chrono::{Datelike, NaiveDate};
use serde::Serialize;
use utoipa::ToSchema;

use crate::country::country_of;
use crate::model::{Coord, Place, Segment, SegmentKind};
use crate::trip::Trip;

/// Journeys of one kind of travel, and how far they went.
#[derive(Debug, Clone, Copy, Default, PartialEq, Serialize, ToSchema)]
pub struct Travelled {
    pub journeys: usize,
    /// Journeys whose origin or destination we could not place. While
    /// this is non-zero `distance_km` is a lower bound, and a caller
    /// should say so rather than pretend it is the whole picture.
    pub unknown_route: usize,
    /// Great-circle kilometres, summed over the journeys we could place.
    pub distance_km: u64,
}

impl Travelled {
    /// "3700 km", or "3700 km (lower bound: 2 journeys without a known
    /// route)" while some journeys are unmeasured.
    pub fn distance_label(&self) -> String {
        match self.unknown_route {
            0 => format!("{} km", self.distance_km),
            1 => format!(
                "{} km (lower bound: 1 journey without a known route)",
                self.distance_km
            ),
            n => format!(
                "{} km (lower bound: {n} journeys without a known route)",
                self.distance_km
            ),
        }
    }

    /// "3700 km", or "3700 km (lower bound)" while some journeys are
    /// unmeasured, for when the count of those is already shown.
    pub fn short_distance_label(&self) -> String {
        match self.unknown_route {
            0 => format!("{} km", self.distance_km),
            _ => format!("{} km (lower bound)", self.distance_km),
        }
    }

    fn add(&mut self, distance_km: Option<u64>) {
        self.journeys += 1;
        match distance_km {
            Some(km) => self.distance_km += km,
            None => self.unknown_route += 1,
        }
    }
}

/// One aggregate view of a set of trips.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Totals {
    /// How many trips fed into these totals.
    pub trips: usize,
    /// Nights away, summed across trips. Uses [`Trip::nights`] on each.
    pub nights: i64,
    pub flights: Travelled,
    pub trains: Travelled,
    /// Every travel segment: flights, trains, buses and ferries.
    pub travel: Travelled,
    /// ISO 3166-1 alpha-2 codes of the countries any segment touched.
    pub countries: BTreeSet<String>,
    /// Cost of the segments that carried a price, grouped by ISO 4217
    /// currency code. Kept per-currency because converting through a
    /// live rate would drift with time - the underlying numbers stay
    /// stable this way.
    pub cost: BTreeMap<String, f64>,
}

impl Totals {
    /// Aggregate over a sequence of trips. A trip whose bookings have
    /// all been cancelled didn't happen, so it isn't counted.
    pub fn of<'a>(trips: impl IntoIterator<Item = &'a Trip>) -> Self {
        let mut out = Self::default();
        for trip in trips.into_iter().filter(|t| !t.is_cancelled()) {
            out.trips += 1;
            out.nights += trip.nights();
            for segment in &trip.segments {
                out.add_segment(segment, |place| trip.coord_of(place));
            }
        }
        out
    }

    fn add_segment(&mut self, segment: &Segment, coord_of: impl Fn(&Place) -> Option<Coord>) {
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
        if !segment.kind.is_travel() {
            return;
        }
        let distance_km = match (&segment.origin, &segment.destination) {
            (Some(origin), Some(destination)) => coord_of(origin)
                .zip(coord_of(destination))
                .map(|(o, d)| o.distance_km(&d).round() as u64),
            _ => None,
        };
        self.travel.add(distance_km);
        match segment.kind {
            SegmentKind::Flight => self.flights.add(distance_km),
            SegmentKind::Train => self.trains.add(distance_km),
            _ => {}
        }
    }
}

/// Days away within one month or year, split around `today`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct DayCount {
    /// Days up to and including today.
    pub past: u32,
    /// Days after today, on trips that are booked but haven't
    /// happened yet.
    pub planned: u32,
}

impl DayCount {
    pub fn total(&self) -> u32 {
        self.past + self.planned
    }

    fn add(&mut self, day: NaiveDate, today: NaiveDate) {
        if day <= today {
            self.past += 1;
        } else {
            self.planned += 1;
        }
    }
}

/// Calendar days away from home, per month and per year.
///
/// Both the departure and the return day count, so a day trip is one
/// day and Friday to Sunday is three. A day covered by overlapping
/// trips counts once. Trips whose bookings have all been cancelled
/// are left out.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DaysAway {
    /// Every month from the first trip's to the last one's, keyed by
    /// (year, month), including the months with no days away.
    pub months: BTreeMap<(i32, u32), DayCount>,
    /// Every year from the first trip's to the last one's.
    pub years: BTreeMap<i32, DayCount>,
}

impl DaysAway {
    pub fn of<'a>(trips: impl IntoIterator<Item = &'a Trip>, today: NaiveDate) -> Self {
        let mut days = BTreeSet::new();
        for trip in trips.into_iter().filter(|t| !t.is_cancelled()) {
            days.extend(
                trip.start_date()
                    .iter_days()
                    .take_while(|d| *d <= trip.end_date()),
            );
        }
        let mut out = Self::default();
        let (Some(first), Some(last)) = (days.first(), days.last()) else {
            return out;
        };
        let mut month = (first.year(), first.month());
        while month <= (last.year(), last.month()) {
            out.months.insert(month, DayCount::default());
            out.years.insert(month.0, DayCount::default());
            month = match month {
                (y, 12) => (y + 1, 1),
                (y, m) => (y, m + 1),
            };
        }
        for day in days {
            let month = out
                .months
                .get_mut(&(day.year(), day.month()))
                .expect("every month in range was inserted");
            month.add(day, today);
            let year = out
                .years
                .get_mut(&day.year())
                .expect("every year in range was inserted");
            year.add(day, today);
        }
        out
    }
}

/// One year of past trips, as the year headings on the trip list sum
/// it up.
#[derive(Debug)]
pub struct YearSummary<'a> {
    pub year: i32,
    pub trips: &'a [Trip],
    pub totals: Totals,
    /// Days away within the year, counted over every past trip, so a
    /// trip over New Year adds its days to both years.
    pub days: DayCount,
}

/// Past trips grouped under the year they started in. `past` must
/// keep a year's trips consecutive, as the newest-first order from
/// [`crate::trip::partition`] does.
pub fn past_years(past: &[Trip], today: NaiveDate) -> Vec<YearSummary<'_>> {
    let days = DaysAway::of(past, today);
    past.chunk_by(|a, b| a.start_date().year() == b.start_date().year())
        .map(|trips| {
            let year = trips[0].start_date().year();
            YearSummary {
                year,
                trips,
                totals: Totals::of(trips),
                // A year whose only trips were cancelled has no days.
                days: days.years.get(&year).copied().unwrap_or_default(),
            }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{Coord, Place, Timestamp, parse_timestamp};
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
            barcodes: Vec::new(),
            ticket_urls: Vec::new(),
            cancelled: false,
            status: None,
            booking_time: None,
            checkin_url: None,
            checkin_opens: None,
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
    fn flights_add_distance_and_countries() {
        let scan = scan_of(vec![
            flight("AMS", "LIS", "2026-05-14T07:00:00Z", "2026-05-14T09:00:00Z"),
            flight("LIS", "AMS", "2026-05-17T18:00:00Z", "2026-05-17T20:00:00Z"),
        ]);
        let trips = group(&scan, &Grouper::default());
        let totals = Totals::of(trips.iter());
        assert_eq!(totals.trips, 1);
        assert_eq!(totals.flights.journeys, 2);
        assert_eq!(totals.flights.unknown_route, 0);
        assert!(
            (3680..3720).contains(&totals.flights.distance_km),
            "AMS-LIS return should be ~3700 km, got {}",
            totals.flights.distance_km
        );
        assert_eq!(totals.trains, Travelled::default());
        assert_eq!(totals.travel, totals.flights);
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
        let expected = Travelled {
            journeys: 1,
            unknown_route: 1,
            distance_km: 0,
        };
        assert_eq!(totals.flights, expected);
        assert_eq!(totals.travel, expected);
        assert!(totals.countries.is_empty());
    }

    /// Hotels are not journeys, so they don't bring in a distance and
    /// don't bump any count.
    #[test]
    fn stays_do_not_contribute_distance() {
        let scan = scan_of(vec![
            flight("AMS", "LIS", "2026-05-14T07:00:00Z", "2026-05-14T09:00:00Z"),
            stay("Hotel", "2026-05-14T15:00:00", "2026-05-17T11:00:00"),
            flight("LIS", "AMS", "2026-05-17T18:00:00Z", "2026-05-17T20:00:00Z"),
        ]);
        let trips = group(&scan, &Grouper::default());
        let totals = Totals::of(trips.iter());
        assert_eq!(totals.flights.journeys, 2);
        assert_eq!(totals.travel.journeys, 2);
        assert_eq!(totals.nights, 3);
    }

    fn train(from: Place, to: Place, start: &str, end: &str) -> Segment {
        Segment {
            kind: SegmentKind::Train,
            provider: Some("NS".to_string()),
            code: Some("1234".to_string()),
            provider_code: None,
            origin: Some(from),
            destination: Some(to),
            ..flight("", "", start, end)
        }
    }

    fn station(name: &str, lat: f64, lon: f64) -> Place {
        Place {
            name: Some(name.to_string()),
            coord: Some(Coord { lat, lon }),
            ..Default::default()
        }
    }

    /// A train whose stations carry coordinates is measured between
    /// them and lands in both the train and the overall totals, but
    /// never among the flights.
    #[test]
    fn trains_add_their_own_distance() {
        // Amsterdam Centraal to Rotterdam Centraal is about 57 km.
        let scan = scan_of(vec![
            flight("AMS", "LIS", "2026-05-14T07:00:00Z", "2026-05-14T09:00:00Z"),
            flight("LIS", "AMS", "2026-05-17T18:00:00Z", "2026-05-17T20:00:00Z"),
            train(
                station("Amsterdam Centraal", 52.3791, 4.9003),
                station("Rotterdam Centraal", 51.9244, 4.4690),
                "2026-06-10T08:00:00",
                "2026-06-10T08:40:00",
            ),
        ]);
        let trips = group(&scan, &Grouper::default());
        let totals = Totals::of(trips.iter());
        assert_eq!(totals.flights.journeys, 2);
        assert_eq!(totals.trains.journeys, 1);
        assert_eq!(totals.trains.unknown_route, 0);
        assert!(
            (55..60).contains(&totals.trains.distance_km),
            "Amsterdam-Rotterdam should be ~57 km, got {}",
            totals.trains.distance_km
        );
        assert_eq!(totals.travel.journeys, 3);
        assert_eq!(
            totals.travel.distance_km,
            totals.flights.distance_km + totals.trains.distance_km
        );
    }

    /// A train between stations nobody could place still counts as a
    /// journey, and marks the distance as a lower bound.
    #[test]
    fn a_train_without_coordinates_is_an_unknown_route() {
        let scan = scan_of(vec![train(
            Place {
                name: Some("Somewhere".to_string()),
                ..Default::default()
            },
            Place {
                name: Some("Elsewhere".to_string()),
                ..Default::default()
            },
            "2026-06-10T08:00:00",
            "2026-06-10T08:40:00",
        )]);
        let trips = group(&scan, &Grouper::default());
        let totals = Totals::of(trips.iter());
        let expected = Travelled {
            journeys: 1,
            unknown_route: 1,
            distance_km: 0,
        };
        assert_eq!(totals.trains, expected);
        assert_eq!(totals.travel, expected);
        assert_eq!(totals.flights, Travelled::default());
        assert_eq!(
            totals.travel.distance_label(),
            "0 km (lower bound: 1 journey without a known route)"
        );
        assert_eq!(totals.travel.short_distance_label(), "0 km (lower bound)");
    }

    #[test]
    fn distance_label_counts_the_unmeasured_journeys() {
        let travelled = Travelled {
            journeys: 5,
            unknown_route: 2,
            distance_km: 3700,
        };
        assert_eq!(
            travelled.distance_label(),
            "3700 km (lower bound: 2 journeys without a known route)"
        );
        let measured = Travelled {
            unknown_route: 0,
            ..travelled
        };
        assert_eq!(measured.distance_label(), "3700 km");
    }

    /// Buses and ferries only show up in the overall total.
    #[test]
    fn buses_count_towards_travel_only() {
        let mut bus = train(
            station("Punta Arenas", -53.1638, -70.9171),
            station("El Calafate", -50.3379, -72.2648),
            "2026-06-10T08:00:00",
            "2026-06-10T14:00:00",
        );
        bus.kind = SegmentKind::Bus;
        let scan = scan_of(vec![bus]);
        let trips = group(&scan, &Grouper::default());
        let totals = Totals::of(trips.iter());
        assert_eq!(totals.flights, Travelled::default());
        assert_eq!(totals.trains, Travelled::default());
        assert_eq!(totals.travel.journeys, 1);
        assert_eq!(totals.travel.unknown_route, 0);
        assert!(
            (320..340).contains(&totals.travel.distance_km),
            "Punta Arenas-El Calafate should be ~330 km, got {}",
            totals.travel.distance_km
        );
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
        assert_eq!(totals.flights, Travelled::default());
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
        assert_eq!(totals.flights.journeys, 2);
        assert_eq!(
            totals.countries,
            ["DE", "NL", "PT"].into_iter().map(String::from).collect()
        );
    }

    /// A stored trip whose only booking was cancelled, alongside a
    /// trip that went ahead.
    fn trips_with_a_cancelled_one() -> Vec<Trip> {
        let mut cancelled = flight("AMS", "BER", "2026-06-10T08:00:00Z", "2026-06-10T10:00:00Z");
        cancelled.source = "2026/ber.json".to_string();
        cancelled.cancelled = true;
        let scan = scan_of(vec![
            flight("AMS", "LIS", "2026-05-14T07:00:00Z", "2026-05-14T09:00:00Z"),
            cancelled,
        ]);
        let tmp = tempfile::tempdir().unwrap();
        let mut store = crate::trips::Store::load(tmp.path()).unwrap();
        store
            .save(crate::trips::StoredTrip {
                id: "2026-06-ber".to_string(),
                name: None,
                destinations: vec!["Berlin".to_string()],
                start: date("2026-06-10"),
                end: date("2026-06-12"),
                reservations: vec!["2026/ber.json".to_string()],
                pinned: Default::default(),
            })
            .unwrap();
        let trips = crate::trip::group_with(&scan, &Grouper::default(), &store);
        assert_eq!(trips.len(), 2);
        trips
    }

    #[test]
    fn a_cancelled_trip_is_not_counted() {
        let trips = trips_with_a_cancelled_one();
        let totals = Totals::of(trips.iter());
        assert_eq!(totals.trips, 1);
        assert_eq!(totals.flights.journeys, 1);
        assert_eq!(totals.nights, 0);
        assert_eq!(
            totals.countries,
            ["NL", "PT"].into_iter().map(String::from).collect()
        );
    }

    #[test]
    fn a_cancelled_trip_is_not_time_away() {
        let trips = trips_with_a_cancelled_one();
        let days = DaysAway::of(trips.iter(), date("2026-12-31"));
        let past = |n| DayCount {
            past: n,
            planned: 0,
        };
        assert_eq!(days.months, [((2026, 5), past(1))].into());
        assert_eq!(days.years, [(2026, past(1))].into());
    }

    fn date(s: &str) -> NaiveDate {
        s.parse().expect("valid date")
    }

    /// The departure and return days both count, and a trip spanning
    /// a month boundary splits across both months.
    #[test]
    fn days_away_split_by_month() {
        let scan = scan_of(vec![
            flight("AMS", "LIS", "2026-05-30T07:00:00Z", "2026-05-30T09:00:00Z"),
            flight("LIS", "AMS", "2026-06-02T18:00:00Z", "2026-06-02T20:00:00Z"),
        ]);
        let trips = group(&scan, &Grouper::default());
        let days = DaysAway::of(trips.iter(), date("2026-12-31"));
        let past = |n| DayCount {
            past: n,
            planned: 0,
        };
        assert_eq!(
            days.months,
            [((2026, 5), past(2)), ((2026, 6), past(2))].into()
        );
        assert_eq!(days.years, [(2026, past(4))].into());
    }

    /// Months and years between trips are present with zero days, so
    /// a chart doesn't silently close the gap.
    #[test]
    fn days_away_fill_the_gaps() {
        let scan = scan_of(vec![
            flight("AMS", "LIS", "2025-11-14T07:00:00Z", "2025-11-14T09:00:00Z"),
            flight("AMS", "BER", "2027-02-10T08:00:00Z", "2027-02-10T10:00:00Z"),
        ]);
        let trips = group(&scan, &Grouper::default());
        let days = DaysAway::of(trips.iter(), date("2026-06-01"));
        assert_eq!(days.months.len(), 16);
        assert_eq!(days.months[&(2026, 6)], DayCount::default());
        assert_eq!(
            days.years,
            [
                (
                    2025,
                    DayCount {
                        past: 1,
                        planned: 0
                    }
                ),
                (2026, DayCount::default()),
                (
                    2027,
                    DayCount {
                        past: 0,
                        planned: 1
                    }
                ),
            ]
            .into()
        );
    }

    /// Overlapping trips don't double-count the days they share, and
    /// days after today count as planned.
    #[test]
    fn days_away_count_overlaps_once() {
        let scan = scan_of(vec![
            flight("AMS", "LIS", "2026-05-14T07:00:00Z", "2026-05-14T09:00:00Z"),
            flight("LIS", "AMS", "2026-05-17T18:00:00Z", "2026-05-17T20:00:00Z"),
        ]);
        let trips = group(&scan, &Grouper::default());
        let again = group(&scan, &Grouper::default());
        let days = DaysAway::of(trips.iter().chain(again.iter()), date("2026-05-15"));
        assert_eq!(
            days.years,
            [(
                2026,
                DayCount {
                    past: 2,
                    planned: 2
                }
            )]
            .into()
        );
    }

    /// Each year sums only the trips that started in it, but a trip
    /// over New Year adds its days to both years.
    #[test]
    fn past_years_split_on_the_start_year() {
        let scan = scan_of(vec![
            flight("AMS", "LIS", "2026-12-30T07:00:00Z", "2026-12-30T09:00:00Z"),
            flight("LIS", "AMS", "2027-01-02T18:00:00Z", "2027-01-02T20:00:00Z"),
            flight("AMS", "BER", "2025-06-10T08:00:00Z", "2025-06-10T10:00:00Z"),
        ]);
        let (_, past) = crate::trip::partition(
            group(&scan, &Grouper::default()),
            "2028-01-01T00:00:00Z".parse().unwrap(),
        );
        let years = past_years(&past, date("2028-01-01"));
        let summary: Vec<_> = years
            .iter()
            .map(|y| (y.year, y.trips.len(), y.totals.flights.journeys, y.days))
            .collect();
        let past = |n| DayCount {
            past: n,
            planned: 0,
        };
        assert_eq!(summary, vec![(2026, 1, 2, past(2)), (2025, 1, 1, past(1))]);
    }

    #[test]
    fn no_trips_no_days_away() {
        assert_eq!(
            DaysAway::of(std::iter::empty(), date("2026-05-15")),
            DaysAway::default()
        );
    }
}
