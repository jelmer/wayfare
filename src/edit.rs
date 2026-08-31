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
use crate::trips::{Store, StoredTrip};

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
    }
}

/// The reservation ids a trip's segments came from, deduplicated.
/// Several segments can share a file, so this isn't one per segment.
pub fn sources_of(trip: &Trip) -> Vec<String> {
    let mut out: Vec<String> = trip.segments.iter().map(|s| s.source.clone()).collect();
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

/// The stored form of a trip, storing it first if it was inferred.
fn as_stored(store: &Store, trip: &Trip) -> StoredTrip {
    match trip.is_stored() {
        true => store
            .get(&trip.id)
            .cloned()
            .unwrap_or_else(|| to_stored(trip)),
        false => to_stored(trip),
    }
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

/// Store an inferred trip, or create an empty one.
///
/// Storing freezes the trip's membership: from here the grouper
/// leaves it alone and it is yours to edit.
pub fn create(
    store: &mut Store,
    trips: &[Trip],
    trip_id: Option<&str>,
    fields: &Fields<'_>,
) -> Result<String> {
    let mut stored = match trip_id {
        Some(wanted) => {
            let trip = find(trips, wanted)?;
            if trip.is_stored() {
                bail!("{wanted} is already stored; edit it with move, merge or split");
            }
            to_stored(trip)
        }
        // An empty trip to fill in later has no segments to take its
        // dates from, so it has to be told them.
        None => StoredTrip {
            id: fields
                .id
                .context("an id is required when creating an empty trip")?
                .to_string(),
            name: None,
            destinations: Vec::new(),
            start: fields
                .start
                .context("a start date is required when creating an empty trip")?,
            end: fields
                .end
                .context("an end date is required when creating an empty trip")?,
            reservations: Vec::new(),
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

fn apply(stored: &mut StoredTrip, fields: &Fields<'_>) {
    if let Some(id) = fields.id {
        stored.id = id.to_string();
    }
    if let Some(name) = fields.name {
        // An empty name means "go back to the inferred title" rather
        // than a trip literally called "".
        stored.name = match name.trim().is_empty() {
            true => None,
            false => Some(name.trim().to_string()),
        };
    }
    if !fields.destinations.is_empty() {
        stored.destinations = fields.destinations.to_vec();
    }
    if let Some(start) = fields.start {
        stored.start = start;
    }
    if let Some(end) = fields.end {
        stored.end = end;
    }
}

/// Forget a stored trip. Its reservations go back to being grouped
/// automatically; the mail archive is untouched.
pub fn delete(store: &mut Store, id: &str) -> Result<()> {
    store.delete(id)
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
        if !source.is_stored() {
            store.save(to_stored(source))?;
        }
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
    }

    store.save(target)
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
            if !target.destinations.iter().any(|existing| existing == d) {
                target.destinations.push(d.to_string());
            }
        }
        if trip.is_stored() {
            store.delete(&trip.id)?;
        }
    }

    let id = target.id.clone();
    store.save(target)?;
    Ok(id)
}

/// Split reservations out of a trip into a new one.
pub fn split(
    store: &mut Store,
    trips: &[Trip],
    from: &str,
    reservations: &[String],
    id: &str,
    name: Option<&str>,
) -> Result<()> {
    if reservations.is_empty() {
        bail!("splitting takes at least one reservation");
    }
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
    // is left claiming days it no longer covers.
    let moved: Vec<&Segment> = source
        .segments
        .iter()
        .filter(|s| reservations.iter().any(|r| r == &s.source))
        .collect();
    let kept: Vec<&Segment> = source
        .segments
        .iter()
        .filter(|s| !reservations.iter().any(|r| r == &s.source))
        .collect();

    let (new_start, new_end) = span(&moved);
    let new = StoredTrip {
        id: id.to_string(),
        name: name
            .map(str::trim)
            .filter(|n| !n.is_empty())
            .map(str::to_string),
        destinations: Vec::new(),
        start: new_start,
        end: new_end,
        reservations: reservations.to_vec(),
    };

    stored.reservations.retain(|r| !reservations.contains(r));
    let (start, end) = span(&kept);
    stored.start = start;
    stored.end = end;
    // Destinations were recorded for the whole trip; what's left may
    // no longer go to all of them. Clearing lets them be inferred
    // afresh from what the trip still holds.
    stored.destinations.clear();

    store.save(stored)?;
    store.save(new)
}

/// First and last date covered by some segments.
fn span(segments: &[&Segment]) -> (NaiveDate, NaiveDate) {
    let start = segments
        .iter()
        .map(|s| s.start.date())
        .min()
        .unwrap_or_else(|| Utc::now().date_naive());
    let end = segments
        .iter()
        .map(|s| s.end.unwrap_or(s.start).date())
        .max()
        .unwrap_or(start);
    (start, end)
}
