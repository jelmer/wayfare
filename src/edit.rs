//! The operations that change stored trips.
//!
//! Both the CLI and the web UI drive these, so the rules live here
//! rather than in either frontend: what it means to merge two trips,
//! when an emptied trip should be dropped, and when an inferred trip
//! has to be stored before it can be edited.
//!
//! Every operation takes the current view - the [`Store`] plus the
//! trips as [`crate::trip::group_with`] sees them - and writes through
//! to the store. The view is rebuilt by the caller afterwards; these
//! don't try to keep it up to date.

use anyhow::{Context, Result, bail};
use chrono::{NaiveDate, Utc};

use crate::model::Segment;
use crate::trip::Trip;
use crate::trips::{Field, Store, StoredTrip};

/// Turn a trip - stored or inferred - into a stored record.
pub fn to_stored(trip: &Trip) -> StoredTrip {
    StoredTrip {
        id: trip.id.clone(),
        name: trip.stored.as_ref().and_then(|t| t.name.clone()),
        destinations: trip
            .stored
            .as_ref()
            .map(|t| t.destinations.clone())
            .filter(|d| !d.is_empty())
            .unwrap_or_else(|| {
                trip.destination()
                    .map(|d| vec![d.to_string()])
                    .unwrap_or_default()
            }),
        start: trip.start_date(),
        end: trip.end_date(),
        reservations: sources_of(trip),
        pinned: Default::default(),
    }
}

/// The reservation ids a trip's segments came from, deduplicated.
/// Several segments can share a file, so this isn't one per segment.
pub fn sources_of(trip: &Trip) -> Vec<String> {
    let mut out: Vec<String> = trip.all_segments().map(|s| s.source.clone()).collect();
    out.sort();
    out.dedup();
    out
}

fn find<'a>(trips: &'a [Trip], id: &str) -> Result<&'a Trip> {
    trips
        .iter()
        .find(|t| t.id == id)
        .with_context(|| format!("no such trip: {id}"))
}

/// The stored form of a trip.
///
/// Trips are filed as they are worked out, so the store normally has
/// one already; deriving it from the trip covers the gap between a
/// trip being grouped and the write landing.
fn as_stored(store: &Store, trip: &Trip) -> StoredTrip {
    store
        .get(&trip.id)
        .cloned()
        .unwrap_or_else(|| to_stored(trip))
}

/// What a caller wants to set when creating or updating a trip.
#[derive(Debug, Default)]
pub struct Fields<'a> {
    pub id: Option<&'a str>,
    pub name: Option<&'a str>,
    pub destinations: &'a [String],
    pub start: Option<NaiveDate>,
    pub end: Option<NaiveDate>,
}

/// Create an empty trip, or re-file an existing one under new fields.
pub fn create(
    store: &mut Store,
    trips: &[Trip],
    trip_id: Option<&str>,
    fields: &Fields<'_>,
) -> Result<String> {
    let mut stored = match trip_id {
        Some(wanted) => as_stored(store, find(trips, wanted)?),
        // An empty trip to fill in later has no segments to take its
        // dates from, so it has to be told them.
        None => StoredTrip {
            id: match fields.id {
                // Saving would replace the stored trip, and lose what
                // is filed on it.
                Some(id) if store.get(id).is_some() => bail!("trip {id} already exists"),
                Some(id) => id.to_string(),
                None => bail!("an id is required when creating an empty trip"),
            },
            name: None,
            destinations: Vec::new(),
            start: fields
                .start
                .context("a start date is required when creating an empty trip")?,
            end: fields
                .end
                .context("an end date is required when creating an empty trip")?,
            reservations: Vec::new(),
            pinned: Default::default(),
        },
    };

    apply(&mut stored, fields);
    let id = stored.id.clone();
    store.save(stored)?;
    Ok(id)
}

/// Update a stored trip's name, destinations or dates.
pub fn update(store: &mut Store, trips: &[Trip], id: &str, fields: &Fields<'_>) -> Result<()> {
    let trip = find(trips, id)?;
    let mut stored = as_stored(store, trip);
    apply(&mut stored, fields);
    store.save(stored)
}

/// Apply the fields a caller set, pinning each one it touches.
///
/// Pinning is what stops the automation re-deriving over a decision:
/// once you name a trip or fix its dates, later bookings extend the
/// trip without rewriting what you chose.
fn apply(stored: &mut StoredTrip, fields: &Fields<'_>) {
    if let Some(id) = fields.id {
        stored.id = id.to_string();
    }
    if let Some(name) = fields.name {
        match name.trim().is_empty() {
            // Clearing the name hands it back to the automation,
            // which is the only way to unpin a field.
            true => {
                stored.name = None;
                stored.pinned.remove(&Field::Name);
            }
            false => {
                stored.name = Some(name.trim().to_string());
                stored.pin(Field::Name);
            }
        }
    }
    if !fields.destinations.is_empty() {
        stored.destinations = fields.destinations.to_vec();
        stored.pin(Field::Destinations);
    }
    if let Some(start) = fields.start {
        stored.start = start;
        stored.pin(Field::Start);
    }
    if let Some(end) = fields.end {
        stored.end = end;
        stored.pin(Field::End);
    }
}

/// Forget a stored trip. Its reservations go back to being grouped
/// automatically; the mail archive is untouched.
pub fn delete(store: &mut Store, id: &str) -> Result<()> {
    store.delete(id)
}

/// Refuse a list that names the same reservation twice.
///
/// A duplicate is a caller mistake, and taking one at face value
/// miscounts: `split` compares the list against what the trip holds
/// to decide whether anything would be left, and `move_reservations`
/// decides the same way whether a source trip has been emptied.
fn reject_duplicates(reservations: &[String]) -> Result<()> {
    let mut seen = std::collections::HashSet::with_capacity(reservations.len());
    for reservation in reservations {
        if !seen.insert(reservation.as_str()) {
            bail!("reservation {reservation} named more than once");
        }
    }
    Ok(())
}

/// Move reservations into `to`, taking them out of whatever holds
/// them.
///
/// A reservation only leaves a trip that is stored, so any inferred
/// trip losing one is stored first - otherwise the grouper would put
/// it straight back on the next run.
pub fn move_reservations(
    store: &mut Store,
    trips: &[Trip],
    reservations: &[String],
    to: &str,
) -> Result<()> {
    reject_duplicates(reservations)?;
    let target_trip = find(trips, to)?;
    let mut target = as_stored(store, target_trip);

    for reservation in reservations {
        if store.trip_for(reservation).is_some() {
            continue;
        }
        let Some(source) = trips
            .iter()
            .find(|t| t.id != to && sources_of(t).iter().any(|s| s == reservation))
        else {
            continue;
        };
        store.save(as_stored(store, source))?;
    }

    for reservation in reservations {
        if let Some(holder) = store.trip_for(reservation).map(|t| t.id.clone())
            && holder != to
        {
            let mut from = store.get(&holder).cloned().expect("holder is in the store");
            from.reservations.retain(|r| r != reservation);
            // A trip that has lost its last reservation is an empty
            // record with nothing to show; drop it rather than leave
            // it cluttering the list.
            match from.reservations.is_empty() {
                true => store.delete(&holder)?,
                false => store.save(from)?,
            }
        }
        target.reservations.push(reservation.clone());
        // A reservation being filed on purpose is neither an orphan
        // nor dismissed: it has just been given a trip.
        store.unorphan(reservation)?;
        store.undismiss(reservation)?;
    }

    store.save(target)
}

/// Take a reservation off a stored trip and orphan it, so the
/// grouper won't sweep it back in on the next run.
///
/// A trip that loses its last reservation is dropped rather than left
/// as an empty record - the same rule [`move_reservations`] applies
/// to a source trip.
pub fn remove_reservation(store: &mut Store, trip_id: &str, reservation: &str) -> Result<()> {
    let mut trip = store
        .get(trip_id)
        .cloned()
        .with_context(|| format!("no such trip: {trip_id}"))?;
    let before = trip.reservations.len();
    trip.reservations.retain(|r| r != reservation);
    if trip.reservations.len() == before {
        bail!("trip {trip_id} does not hold reservation {reservation}");
    }
    match trip.reservations.is_empty() {
        true => store.delete(trip_id)?,
        false => store.save(trip)?,
    }
    store.orphan(reservation)
}

/// Combine trips into the first one named, which keeps its id so any
/// link to it still works.
pub fn merge(
    store: &mut Store,
    trips: &[Trip],
    ids: &[String],
    name: Option<&str>,
) -> Result<String> {
    if ids.len() < 2 {
        bail!("merging takes at least two trips");
    }
    let mut selected = Vec::new();
    for id in ids {
        selected.push(find(trips, id)?);
    }

    let mut target = as_stored(store, selected[0]);
    if let Some(name) = name.map(str::trim).filter(|n| !n.is_empty()) {
        target.name = Some(name.to_string());
    }

    for trip in &selected[1..] {
        target.reservations.extend(sources_of(trip));
        target.start = target.start.min(trip.start_date());
        target.end = target.end.max(trip.end_date());
        for d in trip.destinations() {
            if !target.destinations.iter().any(|existing| existing == &d) {
                target.destinations.push(d);
            }
        }
        // Normally filed already; skip the delete when a trip was
        // grouped but not yet written, since there is no file to
        // remove and its reservations are moving anyway.
        if store.get(&trip.id).is_some() {
            store.delete(&trip.id)?;
        }
    }

    let id = target.id.clone();
    store.save(target)?;
    Ok(id)
}

/// Split reservations out of a trip into a new one.
///
/// A `None` id asks for one to be generated - the same
/// `YYYY-MM-{destination}` shape the grouper gives an inferred trip,
/// so a split-off booking gets an id that matches the rest of the
/// store and the caller doesn't have to invent one.
pub fn split(
    store: &mut Store,
    trips: &[Trip],
    from: &str,
    reservations: &[String],
    id: Option<&str>,
    name: Option<&str>,
) -> Result<String> {
    if reservations.is_empty() {
        bail!("splitting takes at least one reservation");
    }
    reject_duplicates(reservations)?;
    let source = find(trips, from)?;
    let mut stored = as_stored(store, source);

    let held = sources_of(source);
    for reservation in reservations {
        if !held.iter().any(|r| r == reservation) {
            bail!("{from} does not hold {reservation}");
        }
    }
    if reservations.len() == held.len() {
        bail!("splitting off every reservation would leave {from} empty; rename it instead");
    }

    // Dates are recomputed from what each side keeps, so neither trip
    // is left claiming days it no longer covers. Cancelled bookings
    // don't count, except that a trip split off from nothing but
    // cancelled bookings takes the dates they were booked for.
    let moving = |s: &&Segment| reservations.iter().any(|r| r == &s.source);
    let moved: Vec<&Segment> = source.segments.iter().filter(moving).collect();
    let kept: Vec<&Segment> = source.segments.iter().filter(|s| !moving(s)).collect();
    let moved = match moved.is_empty() {
        true => source.cancelled.iter().filter(moving).collect(),
        false => moved,
    };

    let new_id = match id {
        Some(id) => id.to_string(),
        None => crate::trip::default_id(source, &moved, trips),
    };

    let (new_start, new_end) = span(&moved).unwrap_or_else(|| {
        let today = Utc::now().date_naive();
        (today, today)
    });
    let new = StoredTrip {
        id: new_id.clone(),
        name: name
            .map(str::trim)
            .filter(|n| !n.is_empty())
            .map(str::to_string),
        destinations: Vec::new(),
        start: new_start,
        end: new_end,
        reservations: reservations.to_vec(),
        pinned: Default::default(),
    };

    stored.reservations.retain(|r| !reservations.contains(r));
    // With only cancelled bookings left, there is nothing to take
    // dates from, so the trip keeps the ones it had.
    if let Some((start, end)) = span(&kept) {
        stored.start = start;
        stored.end = end;
    }
    // Destinations were recorded for the whole trip; what's left may
    // no longer go to all of them. Clearing lets them be inferred
    // afresh from what the trip still holds.
    stored.destinations.clear();

    store.save(stored)?;
    store.save(new)?;
    for reservation in reservations {
        store.unorphan(reservation)?;
    }
    Ok(new_id)
}

/// First and last date covered by some segments, if there are any.
fn span(segments: &[&Segment]) -> Option<(NaiveDate, NaiveDate)> {
    let start = segments.iter().map(|s| s.start.date()).min()?;
    let end = segments
        .iter()
        .map(|s| s.end.unwrap_or(s.start).date())
        .max()?;
    Some((start, end))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{Place, SegmentKind, Timestamp, parse_timestamp};
    use crate::store::{Reservation, Scan};
    use crate::trip::{Grouper, Grouping, group};

    fn ts(s: &str) -> Timestamp {
        parse_timestamp(s).expect("valid timestamp")
    }

    /// A flight from `from` to `to`, filed under `source`.
    fn flight(source: &str, from: &str, to: &str, start: &str, end: &str) -> Segment {
        Segment {
            source: source.to_string(),
            kind: SegmentKind::Flight,
            reservation_number: Some(source.to_string()),
            provider: Some("KLM".to_string()),
            under_name: Vec::new(),
            code: Some("100".to_string()),
            provider_code: Some("KL".to_string()),
            start: ts(start),
            end: Some(ts(end)),
            origin: Some(Place {
                code: Some(from.to_string()),
                code_is_iata: true,
                locality: Some(from.to_string()),
                ..Default::default()
            }),
            destination: Some(Place {
                code: Some(to.to_string()),
                code_is_iata: true,
                locality: Some(to.to_string()),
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

    /// Group segments the way the application does, so these tests
    /// run against the same trips the CLI and the web UI edit.
    fn trips_of(segments: Vec<Segment>) -> Vec<Trip> {
        let scan = Scan {
            reservations: vec![Reservation {
                path: "test".into(),
                segments,
            }],
            tickets: Vec::new(),
            failures: Vec::new(),
        };
        let ctx = Grouper {
            grouping: Grouping {
                include_stationary: true,
                ..Grouping::default()
            },
            ..Grouper::default()
        };
        group(&scan, &ctx)
    }

    /// Two trips far enough apart that the grouper keeps them apart.
    fn two_trips() -> Vec<Trip> {
        trips_of(vec![
            flight(
                "2026/a.json",
                "AMS",
                "LIS",
                "2026-05-14T07:25:00Z",
                "2026-05-14T09:50:00Z",
            ),
            flight(
                "2026/b.json",
                "LIS",
                "AMS",
                "2026-05-17T18:40:00Z",
                "2026-05-17T22:55:00Z",
            ),
            flight(
                "2026/c.json",
                "AMS",
                "PRG",
                "2026-09-01T09:00:00Z",
                "2026-09-01T11:00:00Z",
            ),
        ])
    }

    /// The Lisbon trip (`2026/a.json` + `2026/b.json`) and the Prague
    /// one (`2026/c.json`). Selected by id rather than position: the
    /// grouper doesn't promise an order.
    const LISBON: &str = "2026-05-lis";
    const PRAGUE: &str = "2026-09-prg";

    fn store_in(dir: &std::path::Path) -> Store {
        Store::load(dir).expect("empty store")
    }

    #[test]
    fn creating_an_empty_trip_needs_an_id_and_dates() {
        let tmp = tempfile::tempdir().unwrap();
        let mut store = store_in(tmp.path());

        let err = create(&mut store, &[], None, &Fields::default())
            .unwrap_err()
            .to_string();
        assert_eq!(err, "an id is required when creating an empty trip");

        let err = create(
            &mut store,
            &[],
            None,
            &Fields {
                id: Some("2027-01-japan"),
                ..Fields::default()
            },
        )
        .unwrap_err()
        .to_string();
        assert_eq!(err, "a start date is required when creating an empty trip");
    }

    #[test]
    fn editing_a_field_pins_it_and_clearing_the_name_unpins() {
        let tmp = tempfile::tempdir().unwrap();
        let mut store = store_in(tmp.path());
        let trips = two_trips();
        let id = LISBON.to_string();

        update(
            &mut store,
            &trips,
            &id,
            &Fields {
                name: Some("Holiday"),
                ..Fields::default()
            },
        )
        .unwrap();
        let stored = store.get(&id).expect("trip was stored");
        assert_eq!(stored.name, Some("Holiday".to_string()));
        assert!(stored.is_pinned(Field::Name));

        update(
            &mut store,
            &trips,
            &id,
            &Fields {
                name: Some("  "),
                ..Fields::default()
            },
        )
        .unwrap();
        let stored = store.get(&id).expect("trip is still stored");
        assert_eq!(stored.name, None);
        assert!(!stored.is_pinned(Field::Name));
    }

    #[test]
    fn an_unknown_trip_is_named_in_the_error() {
        let tmp = tempfile::tempdir().unwrap();
        let mut store = store_in(tmp.path());

        let err = update(&mut store, &[], "nope", &Fields::default())
            .unwrap_err()
            .to_string();
        assert_eq!(err, "no such trip: nope");
    }

    #[test]
    fn moving_a_reservation_takes_it_off_the_trip_that_held_it() {
        let tmp = tempfile::tempdir().unwrap();
        let mut store = store_in(tmp.path());
        let trips = two_trips();
        let (from, to) = (LISBON.to_string(), PRAGUE.to_string());

        move_reservations(&mut store, &trips, &["2026/a.json".to_string()], &to).unwrap();

        assert_eq!(
            store.get(&to).expect("target stored").reservations,
            vec!["2026/a.json".to_string(), "2026/c.json".to_string()]
        );
        assert_eq!(
            store.get(&from).expect("source stored").reservations,
            vec!["2026/b.json".to_string()]
        );
    }

    /// A trip that has lost its last reservation is an empty record
    /// with nothing to show, so it goes rather than lingering.
    #[test]
    fn a_trip_emptied_by_a_move_is_dropped() {
        let tmp = tempfile::tempdir().unwrap();
        let mut store = store_in(tmp.path());
        let trips = two_trips();
        let (from, to) = (PRAGUE.to_string(), LISBON.to_string());

        move_reservations(&mut store, &trips, &["2026/c.json".to_string()], &to).unwrap();

        assert!(store.get(&from).is_none(), "emptied trip should be gone");
    }

    /// Naming the same reservation twice is a caller mistake; taking
    /// it at face value would double-count it when deciding whether
    /// the source trip has been emptied.
    #[test]
    fn moving_the_same_reservation_twice_is_refused() {
        let tmp = tempfile::tempdir().unwrap();
        let mut store = store_in(tmp.path());
        let trips = two_trips();
        let to = PRAGUE.to_string();

        let err = move_reservations(
            &mut store,
            &trips,
            &["2026/a.json".to_string(), "2026/a.json".to_string()],
            &to,
        )
        .unwrap_err()
        .to_string();
        assert_eq!(err, "reservation 2026/a.json named more than once");
    }

    #[test]
    fn splitting_off_every_reservation_is_refused() {
        let tmp = tempfile::tempdir().unwrap();
        let mut store = store_in(tmp.path());
        let trips = two_trips();
        let id = LISBON.to_string();

        let err = split(
            &mut store,
            &trips,
            &id,
            &["2026/a.json".to_string(), "2026/b.json".to_string()],
            Some("new"),
            None,
        )
        .unwrap_err()
        .to_string();
        assert_eq!(
            err,
            format!("splitting off every reservation would leave {id} empty; rename it instead")
        );
    }

    /// Without this, naming one reservation twice passes the
    /// "not every reservation" check by counting it as two and
    /// empties the trip it was meant to preserve.
    #[test]
    fn splitting_the_same_reservation_twice_is_refused() {
        let tmp = tempfile::tempdir().unwrap();
        let mut store = store_in(tmp.path());
        let trips = two_trips();
        let id = LISBON.to_string();

        let err = split(
            &mut store,
            &trips,
            &id,
            &["2026/a.json".to_string(), "2026/a.json".to_string()],
            Some("new"),
            None,
        )
        .unwrap_err()
        .to_string();
        assert_eq!(err, "reservation 2026/a.json named more than once");
    }

    #[test]
    fn splitting_recomputes_the_dates_on_both_sides() {
        let tmp = tempfile::tempdir().unwrap();
        let mut store = store_in(tmp.path());
        let trips = two_trips();
        let id = LISBON.to_string();

        let new_id = split(
            &mut store,
            &trips,
            &id,
            &["2026/b.json".to_string()],
            Some("return-leg"),
            Some("Return"),
        )
        .unwrap();
        assert_eq!(new_id, "return-leg");

        let kept = store.get(&id).expect("source stored");
        assert_eq!(kept.reservations, vec!["2026/a.json".to_string()]);
        assert_eq!(kept.end, NaiveDate::from_ymd_opt(2026, 5, 14).unwrap());

        let new = store.get("return-leg").expect("new trip stored");
        assert_eq!(new.name, Some("Return".to_string()));
        assert_eq!(new.start, NaiveDate::from_ymd_opt(2026, 5, 17).unwrap());
    }

    #[test]
    fn splitting_a_reservation_the_trip_does_not_hold_is_refused() {
        let tmp = tempfile::tempdir().unwrap();
        let mut store = store_in(tmp.path());
        let trips = two_trips();
        let id = LISBON.to_string();

        let err = split(
            &mut store,
            &trips,
            &id,
            &["2026/c.json".to_string()],
            Some("new"),
            None,
        )
        .unwrap_err()
        .to_string();
        assert_eq!(err, format!("{id} does not hold 2026/c.json"));
    }

    #[test]
    fn merging_keeps_the_first_id_and_absorbs_the_rest() {
        let tmp = tempfile::tempdir().unwrap();
        let mut store = store_in(tmp.path());
        let trips = two_trips();
        let (first, second) = (LISBON.to_string(), PRAGUE.to_string());

        let id = merge(&mut store, &trips, &[first.clone(), second.clone()], None).unwrap();
        assert_eq!(id, first);

        let merged = store.get(&first).expect("merged trip stored");
        assert_eq!(
            merged.reservations,
            vec![
                "2026/a.json".to_string(),
                "2026/b.json".to_string(),
                "2026/c.json".to_string()
            ]
        );
        assert!(store.get(&second).is_none(), "absorbed trip should be gone");
    }

    #[test]
    fn merging_needs_at_least_two_trips() {
        let tmp = tempfile::tempdir().unwrap();
        let mut store = store_in(tmp.path());
        let trips = two_trips();

        let err = merge(&mut store, &trips, &[LISBON.to_string()], None)
            .unwrap_err()
            .to_string();
        assert_eq!(err, "merging takes at least two trips");
    }

    /// Removing orphans the reservation, so the grouper won't sweep
    /// it straight back into the trip it was just taken off.
    #[test]
    fn removing_a_reservation_orphans_it() {
        let tmp = tempfile::tempdir().unwrap();
        let mut store = store_in(tmp.path());
        let trips = two_trips();
        let id = LISBON.to_string();
        let lisbon = trips.iter().find(|t| t.id == LISBON).expect("Lisbon trip");
        store.save(to_stored(lisbon)).unwrap();

        remove_reservation(&mut store, &id, "2026/a.json").unwrap();

        assert_eq!(
            store.get(&id).expect("trip stored").reservations,
            vec!["2026/b.json".to_string()]
        );
        assert!(store.orphans().contains("2026/a.json"));
    }

    #[test]
    fn removing_a_reservation_the_trip_does_not_hold_is_refused() {
        let tmp = tempfile::tempdir().unwrap();
        let mut store = store_in(tmp.path());
        let trips = two_trips();
        let id = LISBON.to_string();
        let lisbon = trips.iter().find(|t| t.id == LISBON).expect("Lisbon trip");
        store.save(to_stored(lisbon)).unwrap();

        let err = remove_reservation(&mut store, &id, "2026/zz.json")
            .unwrap_err()
            .to_string();
        assert_eq!(
            err,
            format!("trip {id} does not hold reservation 2026/zz.json")
        );
    }

    /// A stored Lisbon trip holding `2026/a.json` and `2026/b.json`,
    /// plus `2026/x.json`, an onward flight that has been cancelled.
    /// The Prague trip is inferred as usual.
    fn trips_with_a_cancellation(store: &mut Store) -> Vec<Trip> {
        let mut onward = flight(
            "2026/x.json",
            "LIS",
            "OPO",
            "2026-05-20T09:00:00Z",
            "2026-05-20T10:00:00Z",
        );
        onward.cancelled = true;
        let mut segments: Vec<Segment> = two_trips().into_iter().flat_map(|t| t.segments).collect();
        segments.push(onward);
        store
            .save(StoredTrip {
                id: LISBON.to_string(),
                name: None,
                destinations: vec!["Lisbon".to_string()],
                start: NaiveDate::from_ymd_opt(2026, 5, 14).unwrap(),
                end: NaiveDate::from_ymd_opt(2026, 5, 20).unwrap(),
                reservations: vec![
                    "2026/a.json".to_string(),
                    "2026/b.json".to_string(),
                    "2026/x.json".to_string(),
                ],
                pinned: Default::default(),
            })
            .unwrap();
        let scan = Scan {
            reservations: vec![Reservation {
                path: "test".into(),
                segments,
            }],
            tickets: Vec::new(),
            failures: Vec::new(),
        };
        crate::trip::group_with(&scan, &Grouper::default(), store)
    }

    #[test]
    fn splitting_off_a_cancelled_booking_takes_its_booked_dates() {
        let tmp = tempfile::tempdir().unwrap();
        let mut store = store_in(tmp.path());
        let trips = trips_with_a_cancellation(&mut store);

        split(
            &mut store,
            &trips,
            LISBON,
            &["2026/x.json".to_string()],
            Some("onward"),
            None,
        )
        .unwrap();

        let kept = store.get(LISBON).unwrap();
        assert_eq!(kept.start, NaiveDate::from_ymd_opt(2026, 5, 14).unwrap());
        assert_eq!(kept.end, NaiveDate::from_ymd_opt(2026, 5, 17).unwrap());
        let new = store.get("onward").unwrap();
        assert_eq!(new.reservations, vec!["2026/x.json".to_string()]);
        assert_eq!(new.start, NaiveDate::from_ymd_opt(2026, 5, 20).unwrap());
        assert_eq!(new.end, NaiveDate::from_ymd_opt(2026, 5, 20).unwrap());
    }

    #[test]
    fn splitting_leaving_only_cancelled_bookings_keeps_the_dates() {
        let tmp = tempfile::tempdir().unwrap();
        let mut store = store_in(tmp.path());
        let trips = trips_with_a_cancellation(&mut store);

        split(
            &mut store,
            &trips,
            LISBON,
            &["2026/a.json".to_string(), "2026/b.json".to_string()],
            Some("live"),
            None,
        )
        .unwrap();

        let kept = store.get(LISBON).unwrap();
        assert_eq!(kept.reservations, vec!["2026/x.json".to_string()]);
        assert_eq!(kept.start, NaiveDate::from_ymd_opt(2026, 5, 14).unwrap());
        assert_eq!(kept.end, NaiveDate::from_ymd_opt(2026, 5, 20).unwrap());
    }

    #[test]
    fn merging_carries_cancelled_bookings_along() {
        let tmp = tempfile::tempdir().unwrap();
        let mut store = store_in(tmp.path());
        let trips = trips_with_a_cancellation(&mut store);

        merge(
            &mut store,
            &trips,
            &[PRAGUE.to_string(), LISBON.to_string()],
            None,
        )
        .unwrap();

        let merged = store.get(PRAGUE).unwrap();
        assert_eq!(
            merged.reservations,
            vec![
                "2026/a.json".to_string(),
                "2026/b.json".to_string(),
                "2026/c.json".to_string(),
                "2026/x.json".to_string(),
            ]
        );
    }
}
