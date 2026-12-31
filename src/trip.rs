//! Grouping segments into trips.
//!
//! mailsift files each booking on its own; nothing on disk says which
//! flight belongs with which hotel. Trips are inferred here, from two
//! signals.
//!
//! **Time** always applies. Segments are sorted by start and split
//! wherever the gap between consecutive ones exceeds
//! [`Grouping::max_gap`]. The gap is measured from the running end of
//! the group so far, not from the previous segment's start, so a
//! fortnight's hotel booking holds the trip open for its whole
//! duration rather than splitting on the day after check-in.
//!
//! **Home** applies when [`Home`] locations are configured, and is the
//! better signal: a trip is the span between leaving home and getting
//! back. Timing alone can't tell two trips in one week apart, and
//! can't tell which end of a journey was the point of it - so without
//! home a return leg is as likely to name the trip as the outbound
//! one. Departing home starts a trip and arriving home ends it,
//! regardless of the gap, which is what keeps a fortnight abroad as
//! one trip rather than an outbound trip plus a stray flight back.
//!
//! A trip made only of stationary segments (a restaurant booking, a
//! concert at home) isn't travel, so by default those are left out
//! unless some travel segment pulls them into a trip.

use std::collections::{BTreeSet, HashMap, HashSet};

use anyhow::Result;
use chrono::{DateTime, Datelike, Duration, NaiveDate, NaiveTime, Utc};

use crate::config::Home;
use crate::model::{Coord, Place, Segment, SegmentKind};
use crate::store::{Scan, Ticket};
use crate::trips::{Field, Store, StoredTrip};

/// Knobs for [`group`].
#[derive(Debug, Clone, Copy)]
pub struct Grouping {
    /// Longest quiet stretch that still counts as the same trip.
    pub max_gap: Duration,
    /// Whether to keep groups with neither travel nor a hotel away
    /// from home in them.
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

/// Grouping plus the home locations that turn "some segments close
/// together" into "a trip away and back".
///
/// The optional `geocode` snapshot lets the merge pass reason about
/// place proximity - two hotels within 50 km of each other count as
/// the same city even when the extractor spelled them differently
/// ("Prague" vs "Praha") or spelled neither at all. An empty
/// snapshot (the default) leaves the merge pass to do nothing,
/// matching the pre-coordinate behaviour.
#[derive(Debug, Clone, Default)]
pub struct Grouper {
    pub grouping: Grouping,
    pub home: Home,
    pub geocode: crate::geocode::Snapshot,
}

/// A group of segments that happen together, with the tickets that
/// belong to them.
#[derive(Debug)]
pub struct Trip {
    /// Stable identifier, derived from the trip's start date and
    /// destination so a URL survives a rescan.
    pub id: String,
    pub segments: Vec<Segment>,
    /// Cancelled bookings filed on this trip. Kept apart from
    /// `segments` so they are listed but play no part in the trip's
    /// dates, destination or statistics. Only a stored trip has any:
    /// the grouper never infers a trip from a cancelled booking.
    pub cancelled: Vec<Segment>,
    pub tickets: Vec<Ticket>,
    /// Home locations, so the trip can avoid naming itself after the
    /// place you left from or came back to.
    home: Home,
    /// A snapshot of the geocode cache the trip was grouped with, so
    /// `is_home` can resolve places by coordinate at title time. An
    /// empty snapshot falls through to the substring rules.
    geocode: crate::geocode::Snapshot,
    /// The stored record this trip came from, when it was read from
    /// the store rather than inferred. Its name and destinations
    /// override what would otherwise be guessed.
    pub stored: Option<StoredTrip>,
}

impl Trip {
    /// The instant the trip starts, for ordering.
    ///
    /// An inferred trip always has segments. A stored one may not -
    /// its reservations can be deleted from the archive, or it can be
    /// created empty and filled in later - so the dates recorded in
    /// the file stand in. Every accessor here follows that rule, which
    /// is what lets an empty stored trip still be listed and edited
    /// rather than panicking.
    pub fn start(&self) -> DateTime<Utc> {
        self.segments
            .iter()
            .map(|s| s.start.instant())
            .min()
            .unwrap_or_else(|| self.start_date().and_time(NaiveTime::MIN).and_utc())
    }

    pub fn end(&self) -> DateTime<Utc> {
        self.segments
            .iter()
            .map(|s| s.end.unwrap_or(s.start).instant())
            .max()
            .unwrap_or_else(|| self.end_date().and_time(NaiveTime::MIN).and_utc())
    }

    pub fn start_date(&self) -> NaiveDate {
        self.segments
            .iter()
            .min_by_key(|s| s.start.instant())
            .map(|s| s.start.date())
            .or_else(|| self.stored.as_ref().map(|t| t.start))
            .unwrap_or_else(|| NaiveDate::from_ymd_opt(1970, 1, 1).expect("valid epoch date"))
    }

    pub fn end_date(&self) -> NaiveDate {
        self.segments
            .iter()
            .map(|s| s.end.unwrap_or(s.start).date())
            .max()
            .or_else(|| self.stored.as_ref().map(|t| t.end))
            .unwrap_or_else(|| self.start_date())
    }

    /// Every segment on the trip, cancelled ones included.
    pub fn all_segments(&self) -> impl Iterator<Item = &Segment> {
        self.segments.iter().chain(&self.cancelled)
    }

    /// Whether every booking on the trip has been cancelled. Such a
    /// trip is still listed, but no longer counts as time away.
    pub fn is_cancelled(&self) -> bool {
        self.segments.is_empty() && !self.cancelled.is_empty()
    }

    /// Where the trip is to, as a single city name.
    ///
    /// Prefers where you slept: a hotel names the trip better than a
    /// transit port does, which is what turns a ferry crossing from
    /// "Trip to Harwich International" into the place it was actually
    /// going. Failing that, the last non-home place the trip travels
    /// to - the last, because the outbound leg of a multi-hop journey
    /// is usually the connection rather than the destination.
    ///
    /// Home locations are skipped throughout: the leg that brings you
    /// back is not what the trip was about. With no home configured
    /// nothing is skipped, and this falls back to the first
    /// destination as before.
    pub fn destination(&self) -> Option<std::borrow::Cow<'_, str>> {
        if let Some(p) = self.destination_places().into_iter().next() {
            return Some(p.describe());
        }
        // Nothing but home, or no travel at all: fall back to
        // wherever the trip's segments happen.
        self.segments
            .iter()
            .find_map(Segment::locality)
            .map(std::borrow::Cow::Borrowed)
    }

    /// The non-home destinations the trip visited, in order. Lodging
    /// stops win when there are any *and they carry a locality* (a
    /// Boston hotel plus a San Francisco hotel yields both cities);
    /// otherwise the trip is named by whichever non-home travel
    /// point is furthest from home.
    ///
    /// Only lodging places with a locality count: "Trip to Hotel
    /// Alegria" says less than "Trip to Lisbon" and the hotel is
    /// already on the timeline. Deduplicated by [`Place::same_as`],
    /// so a place visited twice doesn't inflate the count.
    fn destination_places(&self) -> Vec<&Place> {
        let mut out: Vec<&Place> = Vec::new();
        for place in self
            .segments
            .iter()
            .filter(|s| s.kind == SegmentKind::Lodging)
            .filter_map(|s| s.origin.as_ref())
            .filter(|p| !self.is_home(p))
            .filter(|p| p.locality.is_some())
        {
            if !out.iter().any(|existing| existing.same_as(place)) {
                out.push(place);
            }
        }
        if !out.is_empty() {
            return out;
        }

        // No lodging: the destination is the non-home place furthest
        // from home. Considers both origins and destinations of
        // travel segments so a return-only trip (Harwich -> London,
        // outbound missing from the archive) still names Harwich
        // rather than home. Falls back to the last arrival when no
        // coord resolves, so archives without geocode data name a
        // trip roughly the way they used to.
        let mut travel_places: Vec<&Place> = Vec::new();
        for segment in self.segments.iter().filter(|s| s.kind.is_travel()) {
            for place in [segment.origin.as_ref(), segment.destination.as_ref()]
                .into_iter()
                .flatten()
                .filter(|p| !self.is_home(p))
            {
                if !travel_places.iter().any(|existing| existing.same_as(place)) {
                    travel_places.push(place);
                }
            }
        }
        if travel_places.is_empty() {
            return Vec::new();
        }
        if let Some(furthest) = self.furthest_from_home(&travel_places) {
            return vec![furthest];
        }
        // No coord resolved for anything, so we can't measure
        // distance. Fall back to the previous rule: with home known,
        // the last non-home arrival is the destination (the outbound
        // legs of a multi-hop trip are just connections); without it,
        // the first arrival is the most plausible name.
        let arrivals: Vec<&Place> = self
            .segments
            .iter()
            .filter(|s| s.kind.is_travel())
            .filter_map(|s| s.destination.as_ref())
            .filter(|p| !self.is_home(p))
            .collect();
        let pick = match self.home.is_empty() {
            true => arrivals.first().copied(),
            false => arrivals.last().copied(),
        };
        pick.into_iter().collect()
    }

    /// Whichever of `candidates` is furthest from any configured
    /// home coordinate, by great-circle distance. Returns `None`
    /// when no place resolves or when the trip has no home coords
    /// to measure against.
    fn furthest_from_home<'a>(&self, candidates: &[&'a Place]) -> Option<&'a Place> {
        if self.home.coords.is_empty() {
            return None;
        }
        candidates
            .iter()
            .filter_map(|place| {
                let coord = crate::map::coord_of(place, &self.geocode)?;
                let nearest_home = self
                    .home
                    .coords
                    .iter()
                    .map(|h| coord.distance_km(h))
                    .fold(f64::INFINITY, f64::min);
                Some((*place, nearest_home))
            })
            .max_by(|a, b| a.1.partial_cmp(&b.1).unwrap_or(std::cmp::Ordering::Equal))
            .map(|(place, _)| place)
    }

    fn is_home(&self, place: &Place) -> bool {
        !self.home.is_empty() && self.home.matches(place, &self.geocode)
    }

    /// The best coordinate for a place, resolved against the geocode
    /// snapshot this trip was grouped with. See [`crate::map::coord_of`].
    pub fn coord_of(&self, place: &Place) -> Option<Coord> {
        crate::map::coord_of(place, &self.geocode)
    }

    /// Like [`Trip::coord_of`], but says why a place has no
    /// coordinate. See [`crate::map::locate`].
    pub fn locate(&self, place: &Place) -> Result<Coord, crate::map::Unlocated> {
        crate::map::locate(place, &self.geocode)
    }

    /// Whether this trip was read from the store rather than inferred.
    pub fn is_stored(&self) -> bool {
        self.stored.is_some()
    }

    /// Where the trip went, as recorded. Falls back to the inferred
    /// destinations (every non-home lodging city, or the arrival if
    /// there's no lodging) when the store has nothing to say.
    pub fn destinations(&self) -> Vec<String> {
        match self.stored.as_ref().filter(|t| !t.destinations.is_empty()) {
            Some(t) => t.destinations.clone(),
            None => self
                .destination_places()
                .into_iter()
                .map(|p| p.describe().into_owned())
                .collect(),
        }
    }

    /// Human-readable name: where you went, or what you did if the
    /// trip has no identifiable destination.
    ///
    /// Multi-stop trips are named by the common country when every
    /// destination shares one ("Trip to the US" for Boston + SF +
    /// Indianapolis) and by a joined city list otherwise ("Trip to
    /// Amsterdam and Paris") - a single foreign country is a more
    /// useful title than a list of unfamiliar towns, but a
    /// cross-border trip really is about the cities.
    pub fn title(&self) -> String {
        // A name you chose beats one inferred from the itinerary.
        if let Some(name) = self.stored.as_ref().and_then(|t| t.name.as_deref())
            && !name.trim().is_empty()
        {
            return name.to_string();
        }
        // Nothing live to name it by - every booking has been cancelled
        // or has left the archive - so go by what was recorded.
        if self.segments.is_empty()
            && let Some(stored) = self.stored.as_ref().filter(|t| !t.destinations.is_empty())
        {
            return format!("Trip to {}", join_and(&stored.destinations));
        }
        let places = self.destination_places();
        if places.is_empty() {
            // No destination in view; the whole trip may be stationary
            // (a hotel with no travel), so fall back to whatever the
            // first segment names.
            return match self.destination() {
                Some(d) => format!("Trip to {d}"),
                None => self
                    .segments
                    .first()
                    .map(Segment::summary)
                    .unwrap_or_else(|| "Trip".to_string()),
            };
        }
        if places.len() == 1 {
            return format!("Trip to {}", places[0].describe());
        }
        // Multiple stops: prefer a common country if there is one,
        // else read out the city list. `country_of` returns `None`
        // for places with no address and no IATA code, which knocks
        // the country-shortcut out - so a mixed trip where only some
        // stops resolve still reads as a city list rather than
        // silently misclassifying.
        let countries: Vec<crate::country::Country> = places
            .iter()
            .map(|p| crate::country::country_of(p))
            .collect::<Option<Vec<_>>>()
            .unwrap_or_default();
        if !countries.is_empty() && countries.iter().all(|c| c.alpha2 == countries[0].alpha2) {
            return format!("Trip to {}", countries[0].with_article());
        }
        let cities: Vec<String> = places.iter().map(|p| p.describe().into_owned()).collect();
        format!("Trip to {}", join_and(&cities))
    }

    /// Nights away, counted between the first and last date.
    pub fn nights(&self) -> i64 {
        (self.end_date() - self.start_date()).num_days().max(0)
    }

    /// Whether the trip matches a free-text `query`. Every
    /// whitespace-separated term must appear somewhere in the trip's
    /// title, destinations, id, or the years it spans; matching is
    /// case-insensitive and against substrings, so `lis`, `Lisbon`
    /// and `2026` all find the same trip.
    ///
    /// A blank query matches everything, which is what lets the index
    /// handler treat "no search" as a no-op filter.
    pub fn matches(&self, query: &str) -> bool {
        let terms: Vec<String> = query.split_whitespace().map(|t| t.to_lowercase()).collect();
        if terms.is_empty() {
            return true;
        }
        let mut haystack = self.title().to_lowercase();
        haystack.push(' ');
        haystack.push_str(&self.id.to_lowercase());
        for d in self.destinations() {
            haystack.push(' ');
            haystack.push_str(&d.to_lowercase());
        }
        for year in self.start_date().year()..=self.end_date().year() {
            haystack.push(' ');
            haystack.push_str(&year.to_string());
        }
        terms.iter().all(|t| haystack.contains(t))
    }

    /// How far off the trip is, relative to `today`. `None` for a trip
    /// that has already ended or been cancelled, so callers can skip
    /// it silently.
    pub fn countdown(&self, today: NaiveDate) -> Option<String> {
        if self.end_date() < today || self.is_cancelled() {
            return None;
        }
        let days = (self.start_date() - today).num_days();
        Some(match days {
            d if d < 0 => "Underway".to_string(),
            0 => "Departs today".to_string(),
            1 => "Departs tomorrow".to_string(),
            n => format!("Departs in {n} days"),
        })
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

    /// Every person named on any segment of this trip, in the order
    /// they first appear on the timeline and deduplicated
    /// case-insensitively. This is the "who's on the trip" summary.
    pub fn party(&self) -> Vec<String> {
        let mut seen: BTreeSet<String> = BTreeSet::new();
        let mut out: Vec<String> = Vec::new();
        for segment in &self.segments {
            for name in &segment.under_name {
                let key = name.to_lowercase();
                if seen.insert(key) {
                    out.push(name.clone());
                }
            }
        }
        out
    }

    /// Split the party into "you" and "others" using `user`. Useful
    /// for the trip page, which lists other travellers separately so
    /// they read as guests rather than aliases for the user.
    ///
    /// With an empty `user` every name is an "other": there's no way
    /// to tell what "you" is, so the safest reading is not to guess.
    pub fn party_split(&self, user: &crate::config::User) -> (Vec<String>, Vec<String>) {
        let (yours, others): (Vec<&str>, Vec<&str>) = self
            .segments
            .iter()
            .flat_map(|s| s.under_name.iter().map(String::as_str))
            .partition(|name| user.matches(name));
        (
            crate::person::distinct(yours),
            crate::person::distinct(others),
        )
    }

    /// Segments the user is on, plus segments with no `under_name` at
    /// all (which are either yours by default, or shared trip
    /// logistics). Segments booked entirely for other travellers are
    /// hidden unless `show_others` is set.
    ///
    /// With an empty `user`, or when `show_others` is true, every
    /// segment is returned unchanged: with no configured user there
    /// is nothing to filter *by*.
    pub fn visible_segments(&self, user: &crate::config::User, show_others: bool) -> Vec<&Segment> {
        visible(&self.segments, user, show_others)
    }

    /// The cancelled bookings to list, filtered the same way as
    /// [`visible_segments`](Self::visible_segments).
    pub fn visible_cancelled(
        &self,
        user: &crate::config::User,
        show_others: bool,
    ) -> Vec<&Segment> {
        visible(&self.cancelled, user, show_others)
    }

    /// The distinct booking references on this trip, each with the
    /// segments it covers, sorted by first appearance. A PNR that
    /// covers several legs (return flight, connecting train) lands as
    /// one entry with every leg listed under it. Segments without a
    /// booking reference are not included.
    pub fn bookings(&self) -> Vec<Booking<'_>> {
        bookings(&self.segments)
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

    /// The layover before this segment, if the previous travel segment
    /// arrived at the place it departs from.
    ///
    /// A layover is the wait between two travel legs at one port: you
    /// arrive at AMS, then depart from AMS. Two flights on the same
    /// booking connecting through a hub are the canonical case. A
    /// hotel or a dinner in between isn't a layover - the trip is
    /// doing something else in that time - so only consecutive travel
    /// legs count, and only when they share a place.
    ///
    /// The gap is capped: an overnight sleep between two flights is a
    /// stay, not a layover, and one calling it "26h in AMS" would read
    /// oddly.
    pub fn layover_before(&self, index: usize) -> Option<Layover> {
        let next = self.segments.get(index)?;
        if !next.kind.is_travel() {
            return None;
        }
        let prev = (0..index)
            .rev()
            .map(|i| &self.segments[i])
            .find(|s| s.kind.is_travel())?;

        let (arrival_place, arrival_time) = match (prev.destination.as_ref(), prev.end) {
            (Some(p), Some(t)) => (p, t),
            _ => return None,
        };
        let departure_place = next.origin.as_ref()?;
        if !arrival_place.same_as(departure_place) {
            return None;
        }

        let gap = next.start.instant() - arrival_time.instant();
        if gap <= Duration::zero() || gap > MAX_LAYOVER {
            return None;
        }
        Some(Layover {
            at: arrival_place.clone(),
            duration: gap,
        })
    }
}

/// The distinct booking references among `segments`, each with the
/// segments filed under it, in order of first appearance. Segments
/// without a booking reference are left out.
pub fn bookings<'a>(segments: impl IntoIterator<Item = &'a Segment>) -> Vec<Booking<'a>> {
    let mut bookings: Vec<Booking<'a>> = Vec::new();
    for segment in segments {
        let Some(reference) = segment.reservation_number.as_deref() else {
            continue;
        };
        match bookings.iter_mut().find(|b| b.reference == reference) {
            Some(existing) => existing.segments.push(segment),
            None => bookings.push(Booking {
                reference,
                segments: vec![segment],
            }),
        }
    }
    bookings
}

fn visible<'a>(
    segments: &'a [Segment],
    user: &crate::config::User,
    show_others: bool,
) -> Vec<&'a Segment> {
    segments
        .iter()
        .filter(|s| show_others || user.is_empty() || !is_others_only(s, user))
        .collect()
}

/// Whether a segment is booked entirely for someone other than
/// `user`. A segment with no named traveller is *not* "others only" -
/// most bookings in a personal archive carry no name at all, and
/// hiding those would empty half the timeline.
pub fn is_others_only(segment: &Segment, user: &crate::config::User) -> bool {
    !segment.under_name.is_empty() && !segment.under_name.iter().any(|n| user.matches(n))
}

/// A wait between two travel legs at one port. "3h 15m in AMS".
#[derive(Debug, Clone)]
pub struct Layover {
    pub at: Place,
    pub duration: Duration,
}

/// One booking reference and the segments filed under it. A return
/// booking, or a multi-leg itinerary sold as one, produces several
/// segments sharing a reference: gathering them here lets the trip
/// page show "here is your PNR and what it covers" in one place.
#[derive(Debug)]
pub struct Booking<'a> {
    pub reference: &'a str,
    pub segments: Vec<&'a Segment>,
}

/// A wait longer than this stops being a layover and becomes a stay:
/// twelve hours in an airport is a layover, a night in a hotel between
/// two flights is a night in a hotel.
const MAX_LAYOVER: Duration = Duration::hours(24);

/// How long after a trip's last known segment a returning-home leg
/// may still attach. Longer than the usual [`Grouping::max_gap`]
/// because a fortnight-abroad trip only has to check in via `open_until`
/// (which the departure of any leg from the group extends), but a
/// missing outbound leg means the group hasn't been extended lately
/// and a return leg weeks later shouldn't be assumed to belong to it.
/// Long enough to cover a month abroad.
const HOME_ATTACH_WINDOW: Duration = Duration::days(30);

/// Render a duration the way a traveller reads it: "3h 15m", "45m",
/// "1d 2h". Sub-minute waits round up to a minute rather than showing
/// as an empty string.
pub fn format_duration(d: Duration) -> String {
    let total_minutes = d.num_minutes().max(1);
    let days = total_minutes / (24 * 60);
    let hours = (total_minutes % (24 * 60)) / 60;
    let minutes = total_minutes % 60;
    let mut parts: Vec<String> = Vec::new();
    if days > 0 {
        parts.push(format!("{days}d"));
    }
    if hours > 0 {
        parts.push(format!("{hours}h"));
    }
    if minutes > 0 || parts.is_empty() {
        parts.push(format!("{minutes}m"));
    }
    parts.join(" ")
}

/// Join a list of items with commas and a final "and": `["Boston",
/// "SF", "Chicago"]` becomes `"Boston, SF and Chicago"`. Empty is
/// empty; a single item stands alone.
fn join_and(items: &[String]) -> String {
    match items.len() {
        0 => String::new(),
        1 => items[0].clone(),
        2 => format!("{} and {}", items[0], items[1]),
        n => format!("{} and {}", items[..n - 1].join(", "), items[n - 1]),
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
///
/// Two signals decide where one trip ends and the next begins. Timing
/// always applies: a gap longer than [`Grouping::max_gap`] splits.
/// When home locations are configured, arriving home also closes a
/// trip, which is the signal that actually matches how people think
/// about trips - you are away, and then you are back.
///
/// Without the home signal, two separate trips in one week merge into
/// one, and a trip is as likely to be named after the journey home as
/// after where it went.
pub fn group(scan: &Scan, ctx: &Grouper) -> Vec<Trip> {
    group_with(scan, ctx, &Store::default())
}

/// Group, honouring the stored trips.
///
/// Every trip is stored; this is the read side. Stored membership is
/// taken as given - the grouper never moves a reservation between
/// trips, only [`reconcile`] ever adds one - and anything not yet
/// claimed is grouped automatically so it can be shown before it has
/// been written.
pub fn group_with(scan: &Scan, ctx: &Grouper, store: &Store) -> Vec<Trip> {
    let mut tickets = tickets_by_number(&scan.tickets);
    // Orphaned reservations count as "already handled" for the
    // grouper's purposes: they must not surface in an inferred trip.
    let mut hidden = store.claimed();
    hidden.extend(store.orphans().iter().map(String::as_str));

    // Stored trips first, so their reservations don't also get
    // inferred into some other trip.
    let mut trips: Vec<Trip> = Vec::new();
    for stored in store.trips() {
        let mut segments: Vec<Segment> = scan
            .segments()
            .filter(|s| stored.reservations.iter().any(|r| r == &s.source))
            .cloned()
            .collect();
        // A stored trip whose reservations have all disappeared from
        // the archive, or have all been cancelled, has nothing left to
        // show. Keep it rather than dropping it silently - it is a
        // record you made, and the dates and name in the file still
        // say what it was.
        segments.sort_by_key(|s| (s.start.instant(), s.end.map(|e| e.instant())));
        let trip_tickets = collect_tickets(&segments, &mut tickets);
        let (cancelled, segments) = segments.into_iter().partition(|s| s.cancelled);
        trips.push(Trip {
            id: stored.id.clone(),
            segments,
            cancelled,
            tickets: trip_tickets,
            home: ctx.home.clone(),
            geocode: ctx.geocode.clone(),
            stored: Some(stored.clone()),
        });
    }

    let mut inferred = infer(scan, ctx, &hidden, &mut tickets);
    trips.append(&mut inferred);

    // Newest first: the trip you care about is usually the next one.
    trips.sort_by_key(|t| std::cmp::Reverse(t.start()));
    assign_ids(&mut trips);
    trips
}

/// Bring the store up to date with what the grouper sees, and return
/// the trips.
///
/// Every trip is stored, so a trip the grouper has just worked out
/// gets written the first time it is seen, and a reservation that
/// arrives later is added to the trip it belongs with. What this never
/// does is move a reservation that is already filed: once a booking
/// sits in a trip, only you move it. That rule is what makes the
/// automation safe to run on every page load - it can add, never
/// rearrange.
///
/// Writes only happen when something actually changed, so the ordinary
/// case of nothing new touches no files.
pub fn persist(scan: &Scan, ctx: &Grouper, store: &mut Store) -> Result<Vec<Trip>> {
    file_strays(scan, ctx, store)?;

    // Adding bookings can change what a trip is: a flight home
    // extends it, a hotel names it better. Re-derive from the trip as
    // it now stands, leaving alone whatever was set by hand.
    let regrouped = group_with(scan, ctx, store);
    for trip in &regrouped {
        let Some(stored) = &trip.stored else { continue };
        // Nothing live to derive from: every booking on it has been
        // cancelled or has left the archive. Keep what is on file.
        if trip.segments.is_empty() {
            continue;
        }
        let mut updated = stored.clone();
        let mut changed = false;

        if !updated.is_pinned(Field::Start) && updated.start != trip.start_date() {
            updated.start = trip.start_date();
            changed = true;
        }
        if !updated.is_pinned(Field::End) && updated.end != trip.end_date() {
            updated.end = trip.end_date();
            changed = true;
        }
        if !updated.is_pinned(Field::Destinations) {
            let derived: Vec<String> = trip
                .destination()
                .map(|d| vec![d.to_string()])
                .unwrap_or_default();
            if derived != updated.destinations {
                updated.destinations = derived;
                changed = true;
            }
        }
        if changed {
            store.save(updated)?;
        }
    }

    let trips = group_with(scan, ctx, store);

    for trip in &trips {
        // A trip read from the store is already filed and, by the
        // add-only rule, nothing here may change its membership.
        if trip.stored.is_some() {
            continue;
        }

        let sources = sources_of(trip);
        // This trip was grouped from reservations nothing has claimed
        // yet. Either it belongs to a trip already on file - the
        // hotel that arrives days after the flight - or it is a trip
        // in its own right.
        match absorbing_trip(store, trip, scan, ctx) {
            Some(id) => {
                let mut updated = store.get(&id).cloned().expect("id came from the store");
                updated.reservations.extend(sources);
                updated.start = updated.start.min(trip.start_date());
                updated.end = updated.end.max(trip.end_date());
                store.save(updated)?;
            }
            None => store.save(StoredTrip {
                id: trip.id.clone(),
                name: None,
                destinations: trip
                    .destination()
                    .map(|d| vec![d.to_string()])
                    .unwrap_or_default(),
                start: trip.start_date(),
                end: trip.end_date(),
                reservations: sources,
                pinned: Default::default(),
            })?,
        }
    }

    // A cancelled booking makes no trip of its own, so one whose trip
    // was only just filed above is picked up now rather than on the
    // next call.
    file_strays(scan, ctx, store)?;

    // Re-read so callers see one coherent view rather than a mix of
    // filed and not-yet-filed trips.
    Ok(group_with(scan, ctx, store))
}

/// Add each booking that falls inside a stored trip's dates to it.
///
/// A booking that falls inside an existing trip joins it, even when it
/// wouldn't make a trip by itself: a hotel arriving days after the
/// flight it belongs with, or a booking that was cancelled. Orphans
/// count as handled: a reservation the user has taken off a trip must
/// not be absorbed back into it, or the removal wouldn't stick.
fn file_strays(scan: &Scan, ctx: &Grouper, store: &mut Store) -> Result<()> {
    let mut hidden: BTreeSet<&str> = store.claimed();
    hidden.extend(store.orphans().iter().map(String::as_str));
    let mut additions: HashMap<String, Vec<String>> = HashMap::new();
    for (segment, id) in strays(scan, store, ctx, &hidden) {
        additions
            .entry(id)
            .or_default()
            .push(segment.source.clone());
    }
    for (id, sources) in additions {
        let mut stored = store.get(&id).cloned().expect("id came from the store");
        stored.reservations.extend(sources);
        store.save(stored)?;
    }
    Ok(())
}

/// The stored trip a newly grouped one belongs to, if any.
///
/// Overlapping dates are the test: a booking for days a trip already
/// covers is part of that trip, which is what makes a hotel booked
/// weeks after the flight land in the right place. Merely adjacent
/// trips are left alone - deciding that two neighbouring trips are
/// really one is the user's call, not the automation's.
/// Which stored trip should absorb the newly-grouped `trip`, if any.
///
/// The new trip must fall inside the stored trip's dates - a lone
/// hotel that arrived days after the flight and happens to fall on
/// the same days as the trip's stored reservations. Merely
/// overlapping by one shared endpoint isn't enough: a Prague flight
/// that leaves the same day a Netherlands trip ends touches at one
/// day but is a different journey.
///
/// A group carrying travel additionally requires the stored trip
/// still to be open (no returning-home leg on file yet). Once
/// sealed, later flights start their own journey; a return leg
/// arriving later still extends its outbound because the outbound
/// stored trip hasn't seen a home-return until then.
fn absorbing_trip(store: &Store, trip: &Trip, scan: &Scan, ctx: &Grouper) -> Option<String> {
    let (start, end) = (trip.start_date(), trip.end_date());
    let candidate = store
        .trips()
        .iter()
        .find(|stored| stored.start <= start && end <= stored.end);
    let stored = candidate?;
    let has_travel = trip.segments.iter().any(|s| s.kind.is_travel());
    if has_travel && stored_is_closed(stored, scan, &ctx.home, &ctx.geocode) {
        return None;
    }
    Some(stored.id.clone())
}

/// The reservation files a trip's segments came from, deduplicated:
/// several segments can share one file.
fn sources_of(trip: &Trip) -> Vec<String> {
    let mut out: Vec<String> = trip.all_segments().map(|s| s.source.clone()).collect();
    out.sort();
    out.dedup();
    out
}

/// Reservations that group into nothing on their own, but fall inside
/// a stored trip's dates.
///
/// A hotel booked weeks after the flight arrives alone, and a lone
/// stay isn't travel, so the grouper discards it. That is right when
/// there is no trip to attach it to and wrong when there is - the
/// booking would simply vanish. Collected separately so [`persist`]
/// can fold them into the trip whose days they fall in.
fn strays<'a>(
    scan: &'a Scan,
    store: &Store,
    ctx: &Grouper,
    claimed: &BTreeSet<&str>,
) -> Vec<(&'a Segment, String)> {
    // The same tolerance the grouper uses, so a booking joins a
    // stored trip exactly when it would have grouped with it had both
    // arrived together.
    //
    // Travel segments only absorb into stored trips that are still
    // "open" - i.e., whose latest known segment isn't a leg arriving
    // home. Once a trip has been sealed by a returning-home leg,
    // adding a later flight to it would extend it into a second
    // journey. A Prague flight leaving the day a Netherlands trip
    // ends must not merge with the Netherlands trip; a return flight
    // arriving after the outbound (before any home-return exists yet)
    // still does the right thing.
    //
    // Stationary segments always absorb: a lone hotel booking is
    // just a hotel, and if it fell inside a trip's dates it belongs
    // there regardless of the trip's shape.
    let slack = ctx.grouping.max_gap;
    let closed: BTreeSet<&str> = store
        .trips()
        .iter()
        .filter(|t| stored_is_closed(t, scan, &ctx.home, &ctx.geocode))
        .map(|t| t.id.as_str())
        .collect();
    let mut out = Vec::new();
    for segment in scan.segments() {
        if claimed.contains(segment.source.as_str()) {
            continue;
        }
        let (start, end) = (
            segment.start.date(),
            segment.end.unwrap_or(segment.start).date(),
        );
        let candidate = store
            .trips()
            .iter()
            .find(|t| t.start - slack <= start && end <= t.end + slack);
        if let Some(stored) = candidate {
            // A closed trip takes no new journey, but a cancelled
            // booking is not one: it never moves the trip's dates.
            if segment.kind.is_travel() && !segment.cancelled && closed.contains(stored.id.as_str())
            {
                continue;
            }
            out.push((segment, stored.id.clone()));
        }
    }
    out
}

/// Whether the stored trip's known segments look like a completed
/// journey - the last-in-time is a leg arriving home. Once closed,
/// [`strays`] refuses to fold a new travel segment into it.
fn stored_is_closed(
    stored: &StoredTrip,
    scan: &Scan,
    home: &Home,
    geocode: &crate::geocode::Snapshot,
) -> bool {
    let mut segments: Vec<&Segment> = scan
        .segments()
        .filter(|s| !s.cancelled && stored.reservations.iter().any(|r| r == &s.source))
        .collect();
    segments.sort_by_key(|s| (s.start.instant(), s.end.map(|e| e.instant())));
    segments
        .last()
        .is_some_and(|s| returns_home(s, home, geocode))
}

/// Infer trips from the reservations no stored trip has claimed.
///
/// Runs in two passes. The first ([`split_into_groups`]) walks
/// segments in time order and splits on strong signals - a long
/// quiet gap, a leg arriving home, a leg leaving home. The second
/// ([`merge_over_split_groups`], soon to be added) stitches adjacent
/// groups back together when there is evidence they belong to the
/// same trip. Splitting-then-merging is more forgiving of archives
/// with missing legs: a hotel with no flights around it, an
/// unpaired Eurostar arrival, an outbound flight that lost its
/// return.
fn infer(
    scan: &Scan,
    ctx: &Grouper,
    claimed: &std::collections::BTreeSet<&str>,
    tickets: &mut HashMap<String, Vec<Ticket>>,
) -> Vec<Trip> {
    // A cancelled booking neither starts nor extends a trip; it joins
    // the stored trip whose days it falls in (see `file_strays`), or
    // is left for the unfiled list.
    let mut segments: Vec<Segment> = scan
        .segments()
        .filter(|s| !s.cancelled && !claimed.contains(s.source.as_str()))
        .cloned()
        .collect();
    // Sort by start, then by end: a multi-night stay beginning on the
    // same day as a flight should follow the flight that got you
    // there rather than interleave arbitrarily.
    segments.sort_by_key(|s| (s.start.instant(), s.end.map(|e| e.instant())));

    let groups = split_into_groups(segments, &ctx.grouping, &ctx.home, &ctx.geocode);
    let groups = merge_by_proximity(groups, &ctx.grouping, &ctx.geocode);

    groups
        .into_iter()
        .filter(|g| {
            ctx.grouping.include_stationary
                || g.iter()
                    .any(|s| s.kind.is_travel() || stays_away(s, &ctx.home, &ctx.geocode))
        })
        .map(|segments| {
            let trip_tickets = collect_tickets(&segments, tickets);
            Trip {
                id: String::new(),
                segments,
                cancelled: Vec::new(),
                tickets: trip_tickets,
                home: ctx.home.clone(),
                geocode: ctx.geocode.clone(),
                stored: None,
            }
        })
        .collect()
}

/// First pass: walk `segments` in time order and split them into
/// candidate groups whenever there's a strong reason to. Delegates
/// each per-segment decision to [`decide_split`] so the reasons are
/// named and testable in isolation.
///
/// `segments` must already be sorted by start (then by end); [`infer`]
/// is the only caller and enforces that.
fn split_into_groups(
    segments: Vec<Segment>,
    opts: &Grouping,
    home: &Home,
    geocode: &crate::geocode::Snapshot,
) -> Vec<Vec<Segment>> {
    let mut groups: Vec<Vec<Segment>> = Vec::new();
    let mut running: Option<Running> = None;

    for segment in segments {
        let decision = decide_split(&segment, running.as_ref(), opts, home, geocode);
        if decision.starts_new_group {
            groups.push(Vec::new());
            running = Some(Running::default());
        }
        let group = groups.last_mut().expect("first segment starts a group");
        let state = running.as_mut().expect("state initialised alongside group");
        state.observe(&segment, opts, home, geocode);
        group.push(segment);
    }

    groups
}

/// The state the split loop carries from segment to segment. Kept
/// explicit so [`decide_split`] can be a pure function of
/// `(segment, running, opts, home)` and unit-tested without side
/// effects.
#[derive(Debug, Default, Clone, Copy)]
struct Running {
    /// Latest instant the current group is still considered "open"
    /// for a following segment to attach without a split. A long
    /// stay keeps this well past the stay's end so a quiet middle
    /// day doesn't split the trip.
    open_until: Option<DateTime<Utc>>,
    /// Set once the current group has definitively ended - a leg
    /// arriving home. The next segment starts a new group however
    /// soon it follows.
    closed: bool,
}

impl Running {
    /// Extend the running state to reflect `segment` having been
    /// added to the current group.
    fn observe(
        &mut self,
        segment: &Segment,
        opts: &Grouping,
        home: &Home,
        geocode: &crate::geocode::Snapshot,
    ) {
        let segment_end = segment
            .end
            .unwrap_or(segment.start)
            .instant()
            .max(segment.start.instant());
        // Grouping "keep-open" is deliberately generous: it extends
        // `max_gap` past a segment's end, so a hotel that ends on
        // Jul 7 still bridges to a train on Jul 11 (4 days).
        // Without this, a trip whose middle is quiet - hotel then a
        // rest day then the return leg - splits on the last day of
        // the stay.
        let effective_end = segment_end + opts.max_gap;
        self.open_until = Some(match self.open_until {
            Some(end) => end.max(effective_end),
            None => effective_end,
        });
        // Home closes the group; anything that reaches this point has
        // been decided in `decide_split` already, but observing it
        // here keeps the state authoritative in one place.
        self.closed = self.closed || returns_home(segment, home, geocode);
    }
}

/// One per-segment decision from [`split_into_groups`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct SplitDecision {
    starts_new_group: bool,
    #[allow(dead_code)] // read by tests and by future merge-pass logging
    reason: SplitReason,
}

/// Why the split pass decided (or didn't decide) to break a group
/// before this segment. Named so the merge pass and tests can talk
/// about the same rules.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SplitReason {
    /// The current segment continues the running group.
    Continue,
    /// First segment overall, or the running group has been closed
    /// by a home arrival.
    NoRunningGroup,
    /// The running group has already ended - a leg brought us home.
    PreviousClosed,
    /// A leg leaving home starts a new trip, even if the last one
    /// only ended yesterday.
    LeavesHome,
    /// The gap between the running group's end and this segment
    /// exceeds [`Grouping::max_gap`].
    GapTooLong,
    /// A leg arriving home would normally attach to the running
    /// group, but the group's tail is too stale (see
    /// [`HOME_ATTACH_WINDOW`]) - probably the outbound leg is
    /// missing from the archive.
    StaleHomeArrival,
}

/// The pure per-segment split decision.
///
/// Split if any of the rules fires; otherwise continue the running
/// group. Order matters when several fire at once - the most
/// specific reason wins so it reads correctly in traces.
fn decide_split(
    segment: &Segment,
    running: Option<&Running>,
    opts: &Grouping,
    home: &Home,
    geocode: &crate::geocode::Snapshot,
) -> SplitDecision {
    let Some(state) = running else {
        return SplitDecision {
            starts_new_group: true,
            reason: SplitReason::NoRunningGroup,
        };
    };
    if state.closed {
        return SplitDecision {
            starts_new_group: true,
            reason: SplitReason::PreviousClosed,
        };
    }
    let returning = returns_home(segment, home, geocode) && !leaves_home(segment, home, geocode);
    if returning {
        // Arriving home extends the current group only while its
        // tail is recent. Departing home falls through to the
        // `leaves_home` rule below because it's a stronger signal.
        let within_home_window = state
            .open_until
            .is_some_and(|end| segment.start.instant() - end <= HOME_ATTACH_WINDOW);
        return match within_home_window {
            true => SplitDecision {
                starts_new_group: false,
                reason: SplitReason::Continue,
            },
            false => SplitDecision {
                starts_new_group: true,
                reason: SplitReason::StaleHomeArrival,
            },
        };
    }
    if leaves_home(segment, home, geocode) {
        return SplitDecision {
            starts_new_group: true,
            reason: SplitReason::LeavesHome,
        };
    }
    let within_gap = state
        .open_until
        .is_some_and(|end| segment.start.instant() - end <= opts.max_gap);
    match within_gap {
        true => SplitDecision {
            starts_new_group: false,
            reason: SplitReason::Continue,
        },
        false => SplitDecision {
            starts_new_group: true,
            reason: SplitReason::GapTooLong,
        },
    }
}

/// Second pass: stitch adjacent groups back together when their
/// stationary places are close enough on the map to look like one
/// trip. The split pass is deliberately conservative because it only
/// looks one segment ahead; this pass reads whole-group evidence.
///
/// Only proximity matters here. Two adjacent groups merge when any
/// stationary place in one is within [`MERGE_RADIUS_KM`] of any
/// stationary place in the other, using coordinates the extractor
/// carried, the bundled `airport-data` set, or the geocode cache
/// (in that order). No coordinates on either side means no merge -
/// we don't guess.
///
/// Bounded in time so two unrelated trips to the same city months
/// apart stay separate.
///
/// Runs to a fixed point: after merging once, the rules are checked
/// again in case that merge exposed a new pair.
fn merge_by_proximity(
    mut groups: Vec<Vec<Segment>>,
    opts: &Grouping,
    geocode: &crate::geocode::Snapshot,
) -> Vec<Vec<Segment>> {
    let mut merged_any = true;
    while merged_any {
        merged_any = false;
        let mut i = 0;
        while i + 1 < groups.len() {
            if should_merge(&groups[i], &groups[i + 1], opts, geocode) {
                let follower = groups.remove(i + 1);
                groups[i].extend(follower);
                // Both halves were already in start order and the
                // second half starts after the first, so no re-sort
                // is needed.
                merged_any = true;
                // Don't advance i - the newly-merged group might
                // absorb the next one too.
            } else {
                i += 1;
            }
        }
    }
    groups
}

/// How close two stationary places have to be (in km) to count as
/// the same city for merge purposes. Wide enough to catch an
/// airport and its city centre (Prague vs PRG is about 15 km,
/// London Heathrow to central London is about 25 km) but narrow
/// enough that separate cities in a dense region stay separate
/// (Amsterdam and Utrecht are 40 km apart).
const MERGE_RADIUS_KM: f64 = 50.0;

/// The gap between two groups within which the merge pass is
/// willing to reunite them at all. Groups further apart than this in
/// time are always kept separate, no matter how close their
/// stationary places are - two Rotterdam trips six months apart
/// aren't one trip.
const MERGE_TIME_WINDOW: Duration = Duration::days(14);

/// Whether the two adjacent groups look like fragments of one trip
/// under the [`merge_by_proximity`] rules.
fn should_merge(
    left: &[Segment],
    right: &[Segment],
    _opts: &Grouping,
    geocode: &crate::geocode::Snapshot,
) -> bool {
    if left.is_empty() || right.is_empty() {
        return false;
    }
    let right_start = right[0].start.instant();
    let left_end = last_end(left);
    if right_start - left_end > MERGE_TIME_WINDOW {
        return false;
    }
    shares_a_nearby_place(left, right, geocode)
}

/// Whether the two groups have any pair of stationary places whose
/// coordinates come within [`MERGE_RADIUS_KM`] of each other. Only
/// stationary segments (lodging, event, food) count - a shared
/// transit airport isn't evidence you were "in" the city.
fn shares_a_nearby_place(
    left: &[Segment],
    right: &[Segment],
    geocode: &crate::geocode::Snapshot,
) -> bool {
    let left_coords: Vec<Coord> = stationary_coords(left, geocode);
    let right_coords: Vec<Coord> = stationary_coords(right, geocode);
    for l in &left_coords {
        for r in &right_coords {
            if haversine_km(l.lat, l.lon, r.lat, r.lon) <= MERGE_RADIUS_KM {
                return true;
            }
        }
    }
    false
}

/// The resolved coordinates of every stationary place in `group`
/// that we can place on a map. Places without a coordinate drop out;
/// travel origins/destinations are excluded because passing through
/// an airport isn't evidence of being in that city.
fn stationary_coords(group: &[Segment], geocode: &crate::geocode::Snapshot) -> Vec<Coord> {
    let mut out: Vec<Coord> = Vec::new();
    for segment in group {
        if segment.kind.is_travel() {
            continue;
        }
        if let Some(place) = segment.origin.as_ref()
            && let Some(coord) = crate::map::coord_of(place, geocode)
        {
            out.push(coord);
        }
    }
    out
}

/// Last instant covered by `group` (a segment's end, or its start
/// if it has none). Panics on empty; callers filter.
fn last_end(group: &[Segment]) -> DateTime<Utc> {
    group
        .iter()
        .map(|s| s.end.unwrap_or(s.start).instant().max(s.start.instant()))
        .max()
        .expect("group is non-empty")
}

/// Great-circle distance between two `(lat, lon)` pairs in degrees,
/// in km. Duplicated from `stats.rs` for now; see [`crate::stats`].
fn haversine_km(lat1: f64, lon1: f64, lat2: f64, lon2: f64) -> f64 {
    let r = 6371.0_f64;
    let (phi1, phi2) = (lat1.to_radians(), lat2.to_radians());
    let dphi = (lat2 - lat1).to_radians();
    let dlambda = (lon2 - lon1).to_radians();
    let a = (dphi / 2.0).sin().powi(2) + phi1.cos() * phi2.cos() * (dlambda / 2.0).sin().powi(2);
    2.0 * r * a.sqrt().asin()
}

/// Whether this segment ends the trip by bringing you home.
///
/// Only travel counts: a hotel or a dinner in your own city doesn't
/// end anything, and a trip that starts at home would otherwise close
/// on its own first leg.
fn returns_home(segment: &Segment, home: &Home, geocode: &crate::geocode::Snapshot) -> bool {
    if home.is_empty() || !segment.kind.is_travel() {
        return false;
    }
    segment
        .destination
        .as_ref()
        .is_some_and(|p| home.matches(p, geocode))
}

/// Whether this is a night somewhere other than home, which makes a
/// trip even when the travel there was never booked by mail (or
/// predates the extractors).
///
/// Needs a home to compare against and a hotel that says where it is:
/// a listing titled "Bright studio near the tube" could be anywhere,
/// home included.
fn stays_away(segment: &Segment, home: &Home, geocode: &crate::geocode::Snapshot) -> bool {
    if home.is_empty() || segment.kind != SegmentKind::Lodging {
        return false;
    }
    segment.origin.as_ref().is_some_and(|p| {
        let located = p.locality.is_some()
            || p.address.is_some()
            || crate::map::coord_of(p, geocode).is_some();
        located && !home.matches(p, geocode)
    })
}

/// Whether this segment sets out from home, which starts a trip.
fn leaves_home(segment: &Segment, home: &Home, geocode: &crate::geocode::Snapshot) -> bool {
    if home.is_empty() || !segment.kind.is_travel() {
        return false;
    }
    segment
        .origin
        .as_ref()
        .is_some_and(|p| home.matches(p, geocode))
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

/// Give each trip a URL-safe identifier: month and destination, as in
/// `2026-04-rotterdam`.
///
/// Month rather than full date, because the day is the part most
/// likely to move. Adding an earlier flight to a trip shifts its start
/// date and would rewrite a day-precise id, invalidating any link or
/// stored reference to it; the month survives all but the trips that
/// straddle a month boundary.
///
/// Collisions are rare - two of 73 trips in a real archive - and take
/// a numeric suffix in date order, so the earlier trip keeps the bare
/// id.
fn assign_ids(trips: &mut [Trip]) {
    // Assign in chronological order so the suffixes don't reshuffle
    // when a later trip appears. `trips` arrives newest-first.
    let mut order: Vec<usize> = (0..trips.len()).collect();
    order.sort_by_key(|&i| trips[i].start());

    let mut seen: HashMap<String, usize> = HashMap::new();
    // A stored trip's id is fixed - it names the file and is what any
    // link or edit refers to - so reserve it before generating any,
    // and an inferred trip that would collide takes a suffix instead.
    for trip in trips.iter() {
        if trip.is_stored() {
            *seen.entry(trip.id.clone()).or_insert(0) += 1;
        }
    }

    for i in order {
        if trips[i].is_stored() {
            continue;
        }
        let trip = &mut trips[i];
        let base = format!(
            "{}-{}",
            trip.start_date().format("%Y-%m"),
            slug(
                &trip
                    .destination()
                    .unwrap_or(std::borrow::Cow::Borrowed("trip"))
            )
        );
        let count = seen.entry(base.clone()).or_insert(0);
        *count += 1;
        trip.id = match *count {
            1 => base,
            n => format!("{base}-{n}"),
        };
    }
}

/// An id for a trip made of `segments`, in the same shape
/// [`assign_ids`] gives inferred trips: `YYYY-MM-{destination}`,
/// with a numeric suffix if it collides with any of `existing`.
///
/// Used when splitting reservations out of a trip into a new one:
/// the caller would otherwise have to invent an id, and the shape
/// that matches the rest of the store is the same one an inferred
/// version of the split-off trip would carry.
pub fn default_id(source: &Trip, segments: &[&Segment], existing: &[Trip]) -> String {
    let start = segments
        .iter()
        .map(|s| s.start.instant())
        .min()
        .unwrap_or_else(Utc::now);

    // Reuse `Trip::destination` so the same rules apply (lodging
    // wins over arrivals, home is filtered out).
    let stand_in = Trip {
        id: String::new(),
        segments: segments.iter().map(|s| (*s).clone()).collect(),
        cancelled: Vec::new(),
        tickets: Vec::new(),
        home: source.home.clone(),
        geocode: source.geocode.clone(),
        stored: None,
    };
    let destination = stand_in
        .destination()
        .unwrap_or(std::borrow::Cow::Borrowed("trip"));

    let base = format!("{}-{}", start.format("%Y-%m"), slug(&destination));
    let taken: HashSet<&str> = existing.iter().map(|t| t.id.as_str()).collect();
    if !taken.contains(base.as_str()) {
        return base;
    }
    (2..)
        .map(|n| format!("{base}-{n}"))
        .find(|candidate| !taken.contains(candidate.as_str()))
        .expect("range is infinite")
}

/// Lowercase ASCII slug, collapsing anything else to a single dash.
pub(crate) fn slug(s: &str) -> String {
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

/// A reservation on disk that isn't showing up on any trip page.
///
/// The scan finds every reservation mailsift has filed; some of them
/// don't reach a trip - a solitary hotel booking with no travel
/// around it, a segment the user has taken off a trip and left
/// orphaned. The web UI would otherwise have nowhere to show them,
/// so [`unfiled`] surfaces them together with the same segments the
/// timeline would have rendered.
#[derive(Debug, Clone)]
pub struct Unfiled {
    /// The reservation's source id (its path under the reservations
    /// directory, like `2026/foo.json`) - what stored trips refer to
    /// and what an attach action moves.
    pub source: String,
    /// The segments this reservation yielded, in scan order.
    pub segments: Vec<Segment>,
}

impl Unfiled {
    /// Earliest segment start, for sorting nearest-in-time first and
    /// for suggesting trips.
    pub fn start(&self) -> DateTime<Utc> {
        self.segments
            .iter()
            .map(|s| s.start.instant())
            .min()
            .unwrap_or_else(Utc::now)
    }

    /// Latest segment end (or start), for the same suggest logic.
    pub fn end(&self) -> DateTime<Utc> {
        self.segments
            .iter()
            .map(|s| s.end.unwrap_or(s.start).instant())
            .max()
            .unwrap_or_else(|| self.start())
    }
}

/// Every reservation the trip pages aren't showing.
///
/// Anything whose source path appears on some trip is filed. What's
/// left is a mix of things: user-orphaned reservations
/// ([`Store::orphans`]), stationary-only groups the grouper dropped
/// (a solo hotel booking, a lone restaurant), and anything else the
/// scan found but no trip claimed. All three read the same way to
/// the user - "on disk, not on any trip" - so they land here
/// together and can be attached from one place.
///
/// Reservations the user has dismissed are left out: they are on
/// disk and on no trip by choice, so listing them would mean
/// dismissing them again every time.
///
/// Sorted newest first, matching how the past trips read on the
/// index.
pub fn unfiled(scan: &Scan, trips: &[Trip], store: &Store) -> Vec<Unfiled> {
    let filed: std::collections::BTreeSet<&str> = trips
        .iter()
        .flat_map(Trip::all_segments)
        .map(|s| s.source.as_str())
        .collect();
    let dismissed = store.dismissed();

    // A reservation can produce more than one segment (a return
    // booking, a multi-leg itinerary sold as one). Group by source so
    // the UI shows one entry per reservation, not one per leg.
    let mut by_source: std::collections::BTreeMap<String, Vec<Segment>> =
        std::collections::BTreeMap::new();
    for segment in scan.segments() {
        if filed.contains(segment.source.as_str()) || dismissed.contains(&segment.source) {
            continue;
        }
        by_source
            .entry(segment.source.clone())
            .or_default()
            .push(segment.clone());
    }

    let mut out: Vec<Unfiled> = by_source
        .into_iter()
        .map(|(source, segments)| Unfiled { source, segments })
        .collect();
    out.sort_by_key(|u| std::cmp::Reverse(u.start()));
    out
}

/// The fields to prefill on a "start a new trip from this
/// reservation" form. Derived the same way the grouper would name a
/// trip built around these segments, so the suggestion matches what
/// would happen if the user just attached the reservation and let
/// automation take over.
#[derive(Debug, Clone)]
pub struct Suggested {
    pub id: String,
    pub title: Option<String>,
    pub destinations: Vec<String>,
}

/// Suggested id/title/destinations for a new trip whose only
/// reservation is `item`. Uses [`Trip::title`], [`Trip::destination`]
/// and [`default_id`] against a stand-in trip, so the suggested
/// values match what the grouper would produce on its own once the
/// reservation joins a trip.
pub fn suggested_for(item: &Unfiled, home: &Home, existing: &[Trip]) -> Suggested {
    let stand_in = Trip {
        id: String::new(),
        segments: item.segments.clone(),
        cancelled: Vec::new(),
        tickets: Vec::new(),
        home: home.clone(),
        geocode: crate::geocode::Snapshot::default(),
        stored: None,
    };
    let title = stand_in.destination().map(|d| format!("Trip to {d}"));
    let destinations: Vec<String> = stand_in
        .destination()
        .map(|d| vec![d.to_string()])
        .unwrap_or_default();
    let segment_refs: Vec<&Segment> = item.segments.iter().collect();
    let id = default_id(&stand_in, &segment_refs, existing);
    Suggested {
        id,
        title,
        destinations,
    }
}

/// Trips ranked by how close in time they are to a reservation, so
/// the attach UI can suggest the likely home for a stray booking
/// first.
///
/// The distance is measured to the nearest edge of the trip: a
/// reservation that falls *inside* a trip is distance zero, one
/// that falls just before or just after gets that gap in days, and
/// so on. Ties break by trip start, so a same-day tie is stable
/// across renders.
pub fn suggest_trips_for<'a>(u: &Unfiled, trips: &'a [Trip]) -> Vec<&'a Trip> {
    let mut ranked: Vec<(chrono::Duration, &Trip)> =
        trips.iter().map(|t| (distance(u, t), t)).collect();
    ranked.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.start().cmp(&b.1.start())));
    ranked.into_iter().map(|(_, t)| t).collect()
}

fn distance(u: &Unfiled, trip: &Trip) -> chrono::Duration {
    let u_start = u.start();
    let u_end = u.end();
    let t_start = trip.start();
    let t_end = trip.end();
    // Overlap - or the reservation entirely inside the trip - is zero.
    if u_end >= t_start && u_start <= t_end {
        chrono::Duration::zero()
    } else if u_end < t_start {
        t_start - u_end
    } else {
        u_start - t_end
    }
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
    use crate::config::Home;
    use crate::model::{Place, Timestamp, parse_timestamp};
    use crate::store::Reservation;
    use crate::trips::{Field, Store, StoredTrip};

    fn ts(s: &str) -> Timestamp {
        parse_timestamp(s).expect("valid timestamp")
    }

    fn travel(number: &str, from: &str, to: &str, start: &str, end: &str) -> Segment {
        Segment {
            source: format!("2026/{number}-{start}.json"),
            kind: SegmentKind::Flight,
            reservation_number: Some(number.to_string()),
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

    fn stay(number: &str, name: &str, start: &str, end: &str) -> Segment {
        Segment {
            source: format!("2026/{number}-{start}.json"),
            kind: SegmentKind::Lodging,
            reservation_number: Some(number.to_string()),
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

    /// A lodging segment with the fields the multi-destination title
    /// tests need to feed into `country_of`: a locality (so the trip
    /// picks the hotel over any travel arrival) and an address (so
    /// country resolution finds a country tail).
    fn stay_with(
        number: &str,
        name: &str,
        locality: Option<&str>,
        address: Option<&str>,
        start: &str,
        end: &str,
    ) -> Segment {
        let mut s = stay(number, name, start, end);
        let origin = s.origin.as_mut().expect("stay sets origin");
        origin.locality = locality.map(str::to_string);
        origin.address = address.map(str::to_string);
        s
    }

    /// Group `segments` into a single trip, panicking if the grouper
    /// produces anything else. Saves each title-test from repeating
    /// the same scan / assert_eq(1) dance. Includes stationary
    /// groups so a hotel-only itinerary still comes out as a trip.
    fn single_trip(segments: Vec<Segment>) -> Trip {
        let scan = scan_of(segments, Vec::new());
        let ctx = Grouper {
            grouping: Grouping {
                include_stationary: true,
                ..Grouping::default()
            },
            ..Grouper::default()
        };
        let mut trips = group(&scan, &ctx);
        assert_eq!(trips.len(), 1, "expected one trip");
        trips.remove(0)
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
        let trips = group(&scan, &Grouper::default());
        assert_eq!(trips.len(), 1);
        assert_eq!(trips[0].segments.len(), 3);
        assert_eq!(trips[0].title(), "Trip to LIS");
        assert_eq!(trips[0].nights(), 4);
        assert_eq!(trips[0].id, "2026-05-lis");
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
        let trips = group(&scan, &Grouper::default());
        assert_eq!(trips.len(), 2);
        // Newest first.
        assert_eq!(trips[0].title(), "Trip to BER");
        assert_eq!(trips[1].title(), "Trip to LIS");
    }

    /// A hotel that checks out just before the return leg should
    /// still be part of the trip. Even when checkout + max_gap
    /// literally overshoots the next travel segment by a few hours,
    /// grouping is generous - it's clearly the same trip.
    #[test]
    fn a_short_gap_after_a_hotel_still_holds_the_trip_open() {
        let scan = scan_of(
            vec![
                travel(
                    "OUT",
                    "LDN",
                    "PAR",
                    "2025-07-06T10:31:00Z",
                    "2025-07-06T13:49:00Z",
                ),
                stay(
                    "H",
                    "Hotel Brest",
                    "2025-07-06T15:00:00",
                    "2025-07-07T12:00:00",
                ),
                travel(
                    "RET",
                    "PAR",
                    "BREST",
                    "2025-07-11T13:30:00Z",
                    "2025-07-11T21:45:00Z",
                ),
            ],
            Vec::new(),
        );
        let trips = group(&scan, &Grouper::default());
        assert_eq!(trips.len(), 1, "hotel + long gap should not split");
        assert_eq!(trips[0].segments.len(), 3);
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
        let trips = group(&scan, &Grouper::default());
        assert_eq!(trips.len(), 1);
        assert_eq!(trips[0].segments.len(), 3);
        assert_eq!(trips[0].nights(), 19);
    }

    #[test]
    fn a_stationary_group_is_excluded_by_default() {
        let mut dinner = stay("D", "Taberna", "2026-05-15T19:30:00", "2026-05-15T21:30:00");
        dinner.kind = SegmentKind::Food;
        let scan = scan_of(vec![dinner], Vec::new());
        assert_eq!(group(&scan, &Grouper::default()).len(), 0);

        let opts = Grouper {
            grouping: Grouping {
                include_stationary: true,
                ..Grouping::default()
            },
            ..Grouper::default()
        };
        assert_eq!(group(&scan, &opts).len(), 1);
    }

    #[test]
    fn a_hotel_away_from_home_is_a_trip() {
        let hotel = stay_with(
            "H",
            "ibis Hamburg",
            None,
            Some("Holzdamm 4, 20099 Hamburg, Germany"),
            "2026-12-27T15:00:00",
            "2026-12-30T12:00:00",
        );
        let scan = scan_of(vec![hotel], Vec::new());
        let trips = group(&scan, &home_of(&["London"], &[]));
        assert_eq!(trips.len(), 1);
        assert_eq!(trips[0].nights(), 3);
    }

    #[test]
    fn a_hotel_at_home_is_not_a_trip() {
        let hotel = stay_with(
            "H",
            "Euro Hotel Clapham",
            Some("London"),
            None,
            "2026-12-27T15:00:00",
            "2026-12-28T11:00:00",
        );
        let scan = scan_of(vec![hotel], Vec::new());
        assert_eq!(group(&scan, &home_of(&["London"], &[])).len(), 0);
    }

    /// Without an address there's no telling whether it's at home.
    #[test]
    fn a_hotel_with_no_location_is_not_a_trip() {
        let hotel = stay(
            "H",
            "Bright studio near the tube",
            "2026-12-27T15:00:00",
            "2026-12-28T11:00:00",
        );
        let scan = scan_of(vec![hotel], Vec::new());
        assert_eq!(group(&scan, &home_of(&["London"], &[])).len(), 0);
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
        let trips = group(&scan, &Grouper::default());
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
        let trips = group(&scan, &Grouper::default());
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
        let trips = group(&scan, &Grouper::default());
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
        let trips = group(&scan, &Grouper::default());
        let days = trips[0].by_day();
        assert_eq!(days.len(), 2);
        assert_eq!(days[0].0, NaiveDate::from_ymd_opt(2026, 5, 14).unwrap());
        assert_eq!(days[0].1.len(), 2);
        assert_eq!(days[1].0, NaiveDate::from_ymd_opt(2026, 5, 16).unwrap());
        assert_eq!(days[1].1.len(), 1);
    }

    /// The id is what a stored edit or a bookmarked URL refers to,
    /// so adding an earlier leg to a trip must not rewrite it. A
    /// day-precise id would change here; a month-precise one holds.
    #[test]
    fn an_earlier_leg_does_not_change_the_id() {
        let later = travel(
            "A",
            "AMS",
            "LIS",
            "2026-05-14T07:00:00Z",
            "2026-05-14T09:00:00Z",
        );
        let scan = scan_of(vec![later.clone()], Vec::new());
        let before = group(&scan, &Grouper::default())[0].id.clone();

        // An earlier leg joins the same trip. It arrives at the same
        // destination, so only the trip's start date moves - which is
        // exactly the part a day-precise id would bake in.
        let earlier = travel(
            "A",
            "BER",
            "LIS",
            "2026-05-12T07:00:00Z",
            "2026-05-12T09:00:00Z",
        );
        let scan = scan_of(vec![earlier, later], Vec::new());
        let trips = group(&scan, &Grouper::default());
        assert_eq!(trips.len(), 1, "expected one trip");
        assert_eq!(trips[0].id, before);
    }

    /// Two trips to the same place in one month share a base id, so
    /// the later one takes a suffix. Chronological order means the
    /// earlier trip keeps the bare id however they are listed.
    #[test]
    fn two_trips_to_one_place_in_a_month_get_distinct_ids() {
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
        let opts = Grouper {
            grouping: Grouping {
                max_gap: Duration::hours(1),
                ..Grouping::default()
            },
            ..Grouper::default()
        };
        let trips = group(&scan, &opts);
        assert_eq!(trips.len(), 2);
        // trips is newest-first, so trips[1] is the earlier one and
        // keeps the bare id.
        assert_eq!(trips[1].id, "2026-05-lis");
        assert_eq!(trips[0].id, "2026-05-lis-2");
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
        let trips = group(&scan, &Grouper::default());
        let now = ts("2026-07-01T00:00:00Z").instant();
        let (upcoming, past) = partition(trips, now);
        assert_eq!(upcoming.len(), 1);
        assert_eq!(upcoming[0].title(), "Trip to BER");
        assert_eq!(past.len(), 1);
        assert_eq!(past[0].title(), "Trip to LIS");
    }

    #[test]
    fn matches_finds_trips_by_title_destination_and_year() {
        let scan = scan_of(
            vec![travel(
                "A",
                "AMS",
                "LIS",
                "2026-05-14T07:00:00Z",
                "2026-05-14T09:00:00Z",
            )],
            Vec::new(),
        );
        let trip = &group(&scan, &Grouper::default())[0];
        assert!(trip.matches(""));
        assert!(trip.matches("lis"));
        assert!(trip.matches("LIS"));
        assert!(trip.matches("Trip to LIS"));
        assert!(trip.matches("2026"));
        assert!(trip.matches("lis 2026"));
        assert!(!trip.matches("berlin"));
        assert!(!trip.matches("lis 2027"));
    }

    #[test]
    fn countdown_names_the_gap_before_departure() {
        let scan = scan_of(
            vec![travel(
                "A",
                "AMS",
                "LIS",
                "2026-05-14T07:00:00Z",
                "2026-05-14T09:00:00Z",
            )],
            Vec::new(),
        );
        let trip = &group(&scan, &Grouper::default())[0];
        assert_eq!(
            trip.countdown(NaiveDate::from_ymd_opt(2026, 5, 10).unwrap()),
            Some("Departs in 4 days".to_string()),
        );
        assert_eq!(
            trip.countdown(NaiveDate::from_ymd_opt(2026, 5, 13).unwrap()),
            Some("Departs tomorrow".to_string()),
        );
        assert_eq!(
            trip.countdown(NaiveDate::from_ymd_opt(2026, 5, 14).unwrap()),
            Some("Departs today".to_string()),
        );
    }

    #[test]
    fn countdown_says_underway_once_the_trip_has_started() {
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
                    "LIS",
                    "AMS",
                    "2026-05-17T18:00:00Z",
                    "2026-05-17T20:00:00Z",
                ),
            ],
            Vec::new(),
        );
        let trip = &group(&scan, &Grouper::default())[0];
        assert_eq!(
            trip.countdown(NaiveDate::from_ymd_opt(2026, 5, 15).unwrap()),
            Some("Underway".to_string()),
        );
    }

    #[test]
    fn countdown_is_silent_for_a_past_trip() {
        let scan = scan_of(
            vec![travel(
                "A",
                "AMS",
                "LIS",
                "2026-05-14T07:00:00Z",
                "2026-05-14T09:00:00Z",
            )],
            Vec::new(),
        );
        let trip = &group(&scan, &Grouper::default())[0];
        assert_eq!(
            trip.countdown(NaiveDate::from_ymd_opt(2026, 6, 1).unwrap()),
            None,
        );
    }

    fn home_of(locations: &[&str], codes: &[&str]) -> Grouper {
        Grouper {
            home: Home {
                locations: locations.iter().map(|s| s.to_string()).collect(),
                codes: codes.iter().map(|s| s.to_string()).collect(),
                coords: Vec::new(),
            },
            ..Grouper::default()
        }
    }

    /// Two separate trips a day apart merge under time-only
    /// grouping; arriving home is what tells them apart.
    #[test]
    fn arriving_home_ends_a_trip() {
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
                    "A",
                    "LIS",
                    "AMS",
                    "2026-05-15T18:00:00Z",
                    "2026-05-15T20:00:00Z",
                ),
                travel(
                    "B",
                    "AMS",
                    "BER",
                    "2026-05-16T08:00:00Z",
                    "2026-05-16T10:00:00Z",
                ),
                travel(
                    "B",
                    "BER",
                    "AMS",
                    "2026-05-17T18:00:00Z",
                    "2026-05-17T20:00:00Z",
                ),
            ],
            Vec::new(),
        );
        // Without home these are one four-day run.
        assert_eq!(group(&scan, &Grouper::default()).len(), 1);

        let trips = group(&scan, &home_of(&["AMS"], &[]));
        assert_eq!(trips.len(), 2);
        assert_eq!(trips[0].title(), "Trip to BER");
        assert_eq!(trips[1].title(), "Trip to LIS");
    }

    /// A return-home leg only extends a trip whose tail is still
    /// recent. A Eurostar today shouldn't merge with a group that
    /// ended a month ago in the home city (which happens when the
    /// outbound leg is missing from the archive).
    #[test]
    fn a_stale_home_arrival_does_not_extend_the_trip() {
        let scan = scan_of(
            vec![
                // A local hop within the home area a month ago.
                travel(
                    "L",
                    "AMS",
                    "AMS",
                    "2026-05-14T10:00:00Z",
                    "2026-05-14T11:00:00Z",
                ),
                // A Eurostar-style return from somewhere abroad, a
                // month later.
                travel(
                    "E",
                    "PAR",
                    "AMS",
                    "2026-06-20T18:00:00Z",
                    "2026-06-20T20:00:00Z",
                ),
            ],
            Vec::new(),
        );
        let trips = group(&scan, &home_of(&["AMS"], &[]));
        // Should be two separate trips, not one merged.
        assert_eq!(trips.len(), 2, "stale home arrival should not merge");
    }

    /// The return leg must not name the trip.
    #[test]
    fn a_trip_is_named_after_the_far_end() {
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
                    "A",
                    "LIS",
                    "AMS",
                    "2026-05-17T18:00:00Z",
                    "2026-05-17T20:00:00Z",
                ),
            ],
            Vec::new(),
        );
        let trips = group(&scan, &home_of(&["AMS"], &[]));
        assert_eq!(trips.len(), 1);
        assert_eq!(trips[0].title(), "Trip to LIS");
    }

    /// A connection shouldn't name the trip either: with home known,
    /// the far end wins over the port you changed at.
    #[test]
    fn a_connection_does_not_name_the_trip() {
        let mut leg1 = travel(
            "A",
            "LDN",
            "HARWICH",
            "2026-05-10T18:00:00Z",
            "2026-05-10T19:30:00Z",
        );
        leg1.kind = SegmentKind::Train;
        let mut leg2 = travel(
            "A",
            "HARWICH",
            "HOEK",
            "2026-05-10T23:00:00Z",
            "2026-05-11T07:00:00Z",
        );
        leg2.kind = SegmentKind::Boat;
        let scan = scan_of(vec![leg1, leg2], Vec::new());

        let trips = group(&scan, &home_of(&["LDN"], &[]));
        assert_eq!(trips[0].title(), "Trip to HOEK");
    }

    /// Multiple lodging cities in the same country read as a single
    /// country trip: "Trip to the US" for Boston + SF, not the
    /// list.
    #[test]
    fn a_multi_stop_trip_in_one_country_names_the_country() {
        let hotel_boston = stay_with(
            "BOS",
            "Marriott Boston",
            Some("Boston"),
            Some("100 Main St, Boston, MA 02110, USA"),
            "2020-02-10T15:00:00",
            "2020-02-12T11:00:00",
        );
        let hotel_sf = stay_with(
            "SFO",
            "Marriott San Francisco",
            Some("San Francisco"),
            Some("1 Market St, San Francisco, CA 94105, USA"),
            "2020-02-13T15:00:00",
            "2020-02-15T11:00:00",
        );
        let trip = single_trip(vec![hotel_boston, hotel_sf]);
        assert_eq!(trip.title(), "Trip to the US");
    }

    /// A trip that crosses borders falls back to a city list rather
    /// than trying to pick a country.
    #[test]
    fn a_multi_country_trip_reads_out_the_cities() {
        let hotel_ams = stay_with(
            "H1",
            "NH Amsterdam",
            Some("Amsterdam"),
            Some("Main St, Amsterdam, Netherlands"),
            "2026-05-10T15:00:00",
            "2026-05-11T11:00:00",
        );
        let hotel_paris = stay_with(
            "H2",
            "Ibis Paris",
            Some("Paris"),
            Some("Rue de Rivoli, Paris, France"),
            "2026-05-11T15:00:00",
            "2026-05-13T11:00:00",
        );
        let trip = single_trip(vec![hotel_ams, hotel_paris]);
        assert_eq!(trip.title(), "Trip to Amsterdam and Paris");
    }

    /// A single lodging stop reads unchanged.
    #[test]
    fn a_single_stop_trip_still_uses_the_town() {
        let hotel = stay_with(
            "H",
            "Hotel Solo",
            Some("Utrecht"),
            Some("Bizetlaan 1, Utrecht, Netherlands"),
            "2026-05-10T15:00:00",
            "2026-05-12T11:00:00",
        );
        let trip = single_trip(vec![hotel]);
        assert_eq!(trip.title(), "Trip to Utrecht");
    }

    /// A trip whose only segment is a return leg from a faraway
    /// port should be named after where it came from, not the home
    /// station it arrives at. Reproduces the case where an outbound
    /// leg is missing from the archive and only the return is on
    /// file.
    #[test]
    fn a_return_only_trip_names_the_furthest_place() {
        // Home coords for London.
        let home_coord = crate::model::Coord {
            lat: 51.5074,
            lon: -0.1278,
        };
        // A single train from Harwich to London Liverpool Street
        // (both non-lodging). Harwich is far; Liverpool Street is
        // home. Neither carries a coord in the JSON, but we seed the
        // geocode Snapshot with Harwich's coord so the "furthest"
        // rule can measure the distance.
        let mut train = travel(
            "T",
            "Harwich International",
            "London Liverpool Street",
            "2024-05-09T06:33:00Z",
            "2024-05-09T08:00:00Z",
        );
        train.kind = SegmentKind::Train;
        // Harwich is ~110km east of London.
        train.origin.as_mut().unwrap().coord = Some(crate::model::Coord {
            lat: 51.9472,
            lon: 1.2560,
        });
        // The destination is home; matched by locality substring.

        let scan = scan_of(vec![train], Vec::new());
        let ctx = Grouper {
            grouping: Grouping {
                include_stationary: true,
                ..Grouping::default()
            },
            home: Home {
                locations: vec!["London".to_string()],
                codes: vec![],
                // Pre-resolved home coord, as if with_resolved_coords
                // had run against a warm cache.
                coords: vec![home_coord],
            },
            geocode: crate::geocode::Snapshot::default(),
        };
        let trips = group(&scan, &ctx);
        assert_eq!(trips.len(), 1);
        // Should name the trip after Harwich, not the home
        // Liverpool Street destination.
        let title = trips[0].title();
        assert!(
            title.contains("Harwich"),
            "expected the trip to name Harwich, got {title:?}"
        );
        assert!(
            !title.contains("Liverpool"),
            "trip shouldn't name a home station: {title:?}"
        );
    }

    /// One city reaches the data under many names, so a home location
    /// matches as a substring.
    #[test]
    fn home_matches_any_spelling_of_the_town() {
        let home = Home {
            locations: vec!["London".to_string()],
            codes: Vec::new(),
            coords: Vec::new(),
        };
        let snap = crate::geocode::Snapshot::default();
        for spelling in [
            "London St Pancras Int'l",
            "London Kings Cross",
            "london victoria",
            "London",
        ] {
            let place = Place {
                name: Some(spelling.to_string()),
                ..Default::default()
            };
            assert!(home.matches(&place, &snap), "should match {spelling:?}");
        }
        let away = Place {
            name: Some("Paris Nord".to_string()),
            ..Default::default()
        };
        assert!(!home.matches(&away, &snap));
    }

    /// A code is matched whole: as a substring "LGW" would hit
    /// unrelated names.
    #[test]
    fn home_codes_match_whole_values_only() {
        let home = Home {
            locations: Vec::new(),
            codes: vec!["LGW".to_string()],
            coords: Vec::new(),
        };
        let snap = crate::geocode::Snapshot::default();
        let gatwick = Place {
            code: Some("LGW".to_string()),
            code_is_iata: true,
            ..Default::default()
        };
        assert!(home.matches(&gatwick, &snap));

        let other = Place {
            name: Some("LGWX Terminal".to_string()),
            ..Default::default()
        };
        assert!(!home.matches(&other, &snap));
    }

    /// A hotel or dinner in your own city doesn't end a trip - only
    /// travelling home does.
    #[test]
    fn a_stay_at_home_does_not_end_a_trip() {
        let scan = scan_of(
            vec![
                travel(
                    "A",
                    "AMS",
                    "LIS",
                    "2026-05-14T07:00:00Z",
                    "2026-05-14T09:00:00Z",
                ),
                stay("H", "AMS", "2026-05-15T15:00:00", "2026-05-16T11:00:00"),
                travel(
                    "A",
                    "LIS",
                    "AMS",
                    "2026-05-17T18:00:00Z",
                    "2026-05-17T20:00:00Z",
                ),
            ],
            Vec::new(),
        );
        let trips = group(&scan, &home_of(&["AMS"], &[]));
        assert_eq!(trips.len(), 1);
        assert_eq!(trips[0].segments.len(), 3);
    }

    /// A one-way trip out never arrives home, so timing still has to
    /// close it.
    #[test]
    fn a_gap_still_splits_when_no_leg_comes_home() {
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
                    "LIS",
                    "BER",
                    "2026-06-20T08:00:00Z",
                    "2026-06-20T10:00:00Z",
                ),
            ],
            Vec::new(),
        );
        assert_eq!(group(&scan, &home_of(&["AMS"], &[])).len(), 2);
    }

    /// A long stay abroad puts the flight home well beyond the gap,
    /// but it still belongs to the trip it ends rather than becoming
    /// a trip of its own named after home.
    #[test]
    fn a_late_return_leg_rejoins_its_trip() {
        let scan = scan_of(
            vec![
                travel(
                    "A",
                    "LDN",
                    "LIS",
                    "2026-05-01T07:00:00Z",
                    "2026-05-01T09:00:00Z",
                ),
                travel(
                    "A",
                    "LIS",
                    "LDN",
                    "2026-05-20T18:00:00Z",
                    "2026-05-20T20:00:00Z",
                ),
            ],
            Vec::new(),
        );
        // Nineteen days apart: timing alone makes these two trips.
        assert_eq!(group(&scan, &Grouper::default()).len(), 2);

        let trips = group(&scan, &home_of(&["LDN"], &[]));
        assert_eq!(trips.len(), 1);
        assert_eq!(trips[0].segments.len(), 2);
        assert_eq!(trips[0].title(), "Trip to LIS");
    }

    /// Leaving home starts a trip even when the previous one only
    /// just ended.
    #[test]
    fn departing_home_starts_a_new_trip() {
        let scan = scan_of(
            vec![
                travel(
                    "A",
                    "LIS",
                    "LDN",
                    "2026-05-10T18:00:00Z",
                    "2026-05-10T20:00:00Z",
                ),
                travel(
                    "B",
                    "LDN",
                    "BER",
                    "2026-05-11T08:00:00Z",
                    "2026-05-11T10:00:00Z",
                ),
            ],
            Vec::new(),
        );
        let trips = group(&scan, &home_of(&["LDN"], &[]));
        assert_eq!(trips.len(), 2);
        assert_eq!(trips[0].title(), "Trip to BER");
    }

    fn stored_trip(id: &str, reservations: &[&str]) -> StoredTrip {
        StoredTrip {
            id: id.to_string(),
            name: None,
            destinations: Vec::new(),
            start: NaiveDate::from_ymd_opt(2026, 5, 14).unwrap(),
            end: NaiveDate::from_ymd_opt(2026, 5, 17).unwrap(),
            reservations: reservations.iter().map(|s| s.to_string()).collect(),
            pinned: Default::default(),
        }
    }

    fn store_of(trips: Vec<StoredTrip>) -> (tempfile::TempDir, Store) {
        let tmp = tempfile::tempdir().unwrap();
        let mut store = Store::load(tmp.path()).unwrap();
        for t in trips {
            store.save(t).unwrap();
        }
        (tmp, store)
    }

    /// A stored trip overrides the grouper: two segments the timing
    /// would split are held together because that decision was
    /// recorded.
    #[test]
    fn a_stored_trip_overrides_the_grouping() {
        let a = travel(
            "A",
            "AMS",
            "LIS",
            "2026-05-14T07:00:00Z",
            "2026-05-14T09:00:00Z",
        );
        let b = travel(
            "B",
            "AMS",
            "BER",
            "2026-06-20T08:00:00Z",
            "2026-06-20T10:00:00Z",
        );
        let (sources, scan) = (
            vec![a.source.clone(), b.source.clone()],
            scan_of(vec![a, b], Vec::new()),
        );
        // Six weeks apart: inference makes these two trips.
        assert_eq!(group(&scan, &Grouper::default()).len(), 2);

        let (_tmp, store) = store_of(vec![stored_trip(
            "my-trip",
            &[sources[0].as_str(), sources[1].as_str()],
        )]);
        let trips = group_with(&scan, &Grouper::default(), &store);
        assert_eq!(trips.len(), 1);
        assert_eq!(trips[0].id, "my-trip");
        assert_eq!(trips[0].segments.len(), 2);
    }

    /// Reservations no trip has claimed yet still group, which is
    /// what lets a new booking be shown before it has been filed.
    #[test]
    fn unclaimed_reservations_still_group() {
        let a = travel(
            "A",
            "AMS",
            "LIS",
            "2026-05-14T07:00:00Z",
            "2026-05-14T09:00:00Z",
        );
        let b = travel(
            "B",
            "AMS",
            "BER",
            "2026-06-20T08:00:00Z",
            "2026-06-20T10:00:00Z",
        );
        let claimed = a.source.clone();
        let scan = scan_of(vec![a, b], Vec::new());

        let (_tmp, store) = store_of(vec![stored_trip("kept", &[claimed.as_str()])]);
        let trips = group_with(&scan, &Grouper::default(), &store);
        assert_eq!(trips.len(), 2);
        // The claimed one keeps the id it was filed under; the other
        // gets a generated one.
        assert!(trips.iter().any(|t| t.id == "kept"));
        assert!(trips.iter().any(|t| t.id != "kept"));
    }

    /// A claimed reservation must not also appear in an inferred
    /// trip, or it would show up twice.
    #[test]
    fn a_claimed_reservation_is_not_also_inferred() {
        let a = travel(
            "A",
            "AMS",
            "LIS",
            "2026-05-14T07:00:00Z",
            "2026-05-14T09:00:00Z",
        );
        let source = a.source.clone();
        let scan = scan_of(vec![a], Vec::new());

        let (_tmp, store) = store_of(vec![stored_trip("kept", &[source.as_str()])]);
        let trips = group_with(&scan, &Grouper::default(), &store);
        assert_eq!(trips.len(), 1);
        assert_eq!(trips[0].segments.len(), 1);
    }

    #[test]
    fn a_stored_name_beats_the_inferred_title() {
        let a = travel(
            "A",
            "AMS",
            "LIS",
            "2026-05-14T07:00:00Z",
            "2026-05-14T09:00:00Z",
        );
        let source = a.source.clone();
        let scan = scan_of(vec![a], Vec::new());

        let mut stored = stored_trip("kept", &[source.as_str()]);
        stored.name = Some("Conference".to_string());
        stored.destinations = vec!["Portugal".to_string()];
        let (_tmp, store) = store_of(vec![stored]);

        let trips = group_with(&scan, &Grouper::default(), &store);
        assert_eq!(trips[0].title(), "Conference");
        assert_eq!(trips[0].destinations(), vec!["Portugal"]);
    }

    /// A stored trip whose reservations have vanished from the
    /// archive is still listed, using the dates in its own file.
    #[test]
    fn an_empty_stored_trip_survives() {
        let scan = scan_of(Vec::new(), Vec::new());
        let (_tmp, store) = store_of(vec![stored_trip("orphan", &["2026/gone.json"])]);

        let trips = group_with(&scan, &Grouper::default(), &store);
        assert_eq!(trips.len(), 1);
        assert_eq!(trips[0].segments.len(), 0);
        assert_eq!(
            trips[0].start_date(),
            NaiveDate::from_ymd_opt(2026, 5, 14).unwrap()
        );
        assert_eq!(trips[0].nights(), 3);
    }

    /// An inferred trip must not take a stored trip's id.
    #[test]
    fn an_inferred_trip_yields_a_stored_id() {
        let a = travel(
            "A",
            "AMS",
            "LIS",
            "2026-05-14T07:00:00Z",
            "2026-05-14T09:00:00Z",
        );
        let scan = scan_of(vec![a], Vec::new());
        // Store a trip that claims nothing, but owns the id the
        // inferred trip would otherwise generate.
        let (_tmp, store) = store_of(vec![stored_trip("2026-05-lis", &[])]);

        let trips = group_with(&scan, &Grouper::default(), &store);
        let ids: Vec<&str> = trips.iter().map(|t| t.id.as_str()).collect();
        assert_eq!(ids.len(), 2);
        assert!(ids.contains(&"2026-05-lis"), "stored id kept: {ids:?}");
        assert!(ids.contains(&"2026-05-lis-2"), "inferred suffixed: {ids:?}");
    }

    /// The point of storing on read: a booking that arrives later
    /// joins the trip it belongs with, without anyone asking.
    #[test]
    fn a_new_reservation_joins_its_trip() {
        let tmp = tempfile::tempdir().unwrap();
        let mut store = Store::load(tmp.path()).unwrap();

        let flight = travel(
            "A",
            "AMS",
            "LIS",
            "2026-05-14T07:00:00Z",
            "2026-05-14T09:00:00Z",
        );
        let scan = scan_of(vec![flight.clone()], Vec::new());
        let trips = persist(&scan, &Grouper::default(), &mut store).unwrap();
        assert_eq!(trips.len(), 1);
        let id = trips[0].id.clone();
        assert_eq!(store.get(&id).unwrap().reservations.len(), 1);

        // The hotel for the same trip arrives in a later mail.
        let hotel = stay("H", "Hotel", "2026-05-14T15:00:00", "2026-05-16T11:00:00");
        let scan = scan_of(vec![flight, hotel], Vec::new());
        let trips = persist(&scan, &Grouper::default(), &mut store).unwrap();

        assert_eq!(trips.len(), 1, "should still be one trip");
        assert_eq!(trips[0].id, id, "and keep its id");
        assert_eq!(store.get(&id).unwrap().reservations.len(), 2);
    }

    /// Automation only ever adds. A booking moved out of a trip by
    /// hand must not be swept back in on the next run.
    #[test]
    fn automation_never_moves_an_existing_reservation() {
        let tmp = tempfile::tempdir().unwrap();
        let mut store = Store::load(tmp.path()).unwrap();

        let a = travel(
            "A",
            "AMS",
            "LIS",
            "2026-05-14T07:00:00Z",
            "2026-05-14T09:00:00Z",
        );
        let b = travel(
            "B",
            "LIS",
            "OPO",
            "2026-05-15T07:00:00Z",
            "2026-05-15T09:00:00Z",
        );
        let (a_source, b_source) = (a.source.clone(), b.source.clone());
        let scan = scan_of(vec![a, b], Vec::new());

        // Both group into one trip to begin with.
        let trips = persist(&scan, &Grouper::default(), &mut store).unwrap();
        assert_eq!(trips.len(), 1);
        let first = trips[0].id.clone();

        // Split the second booking out by hand.
        let mut moved = store.get(&first).cloned().unwrap();
        moved.reservations.retain(|r| r != &b_source);
        store.save(moved).unwrap();
        store
            .save(StoredTrip {
                id: "side-trip".to_string(),
                name: None,
                destinations: Vec::new(),
                start: NaiveDate::from_ymd_opt(2026, 5, 15).unwrap(),
                end: NaiveDate::from_ymd_opt(2026, 5, 15).unwrap(),
                reservations: vec![b_source.clone()],
                pinned: Default::default(),
            })
            .unwrap();

        // Running again must leave that decision alone.
        let trips = persist(&scan, &Grouper::default(), &mut store).unwrap();
        assert_eq!(trips.len(), 2, "the split must survive: {trips:?}");
        assert_eq!(store.get(&first).unwrap().reservations, vec![a_source]);
        assert_eq!(store.get("side-trip").unwrap().reservations, vec![b_source]);
    }

    /// A reservation the user has orphaned must not be swept back into
    /// any trip on the next run, even one whose dates would otherwise
    /// pull it in as a stray.
    #[test]
    fn an_orphaned_reservation_stays_out() {
        let tmp = tempfile::tempdir().unwrap();
        let mut store = Store::load(tmp.path()).unwrap();

        let flight = travel(
            "F",
            "AMS",
            "LIS",
            "2026-05-14T07:00:00Z",
            "2026-05-14T09:00:00Z",
        );
        let hotel = stay("H", "Hotel", "2026-05-14", "2026-05-17");
        let hotel_source = hotel.source.clone();
        let scan = scan_of(vec![flight, hotel], Vec::new());

        // First run groups the flight and the hotel together.
        let trips = persist(&scan, &Grouper::default(), &mut store).unwrap();
        assert_eq!(trips.len(), 1);
        let id = trips[0].id.clone();
        assert!(
            store.get(&id).unwrap().reservations.contains(&hotel_source),
            "hotel should have joined on first run"
        );

        // Orphan the hotel and take it off the trip.
        let mut without_hotel = store.get(&id).cloned().unwrap();
        without_hotel.reservations.retain(|r| r != &hotel_source);
        store.save(without_hotel).unwrap();
        store.orphan(&hotel_source).unwrap();

        // Re-running must leave that decision alone.
        persist(&scan, &Grouper::default(), &mut store).unwrap();
        assert!(
            !store.get(&id).unwrap().reservations.contains(&hotel_source),
            "the hotel was orphaned; persist re-added it"
        );
    }

    /// `default_id` gives the same shape as the grouper: the split-off
    /// booking should read like a trip it would have inferred on its
    /// own.
    #[test]
    fn a_default_id_matches_the_grouper_shape() {
        let scan = scan_of(
            vec![travel(
                "A",
                "AMS",
                "LIS",
                "2026-05-14T07:00:00Z",
                "2026-05-14T09:00:00Z",
            )],
            Vec::new(),
        );
        let trips = group_with(&scan, &Grouper::default(), &Store::default());
        let source = &trips[0];
        let segment: Vec<&Segment> = source.segments.iter().collect();
        let generated = default_id(source, &segment, &[]);
        // Same rule as `assign_ids`: YYYY-MM plus the destination slug.
        assert_eq!(generated, "2026-05-lis");
    }

    /// A collision picks the next free numeric suffix, so splitting
    /// off a booking whose ideal id is already taken doesn't overwrite
    /// the trip that has it.
    #[test]
    fn default_id_suffixes_around_collisions() {
        let scan = scan_of(
            vec![travel(
                "A",
                "AMS",
                "LIS",
                "2026-05-14T07:00:00Z",
                "2026-05-14T09:00:00Z",
            )],
            Vec::new(),
        );
        let trips = group_with(&scan, &Grouper::default(), &Store::default());
        let source = &trips[0];
        let segment: Vec<&Segment> = source.segments.iter().collect();

        // Two trips already carry the ideal id and its -2 sibling.
        let taken = vec![
            Trip {
                id: "2026-05-lis".to_string(),
                segments: Vec::new(),
                cancelled: Vec::new(),
                tickets: Vec::new(),
                home: Home::default(),
                geocode: crate::geocode::Snapshot::default(),
                stored: None,
            },
            Trip {
                id: "2026-05-lis-2".to_string(),
                segments: Vec::new(),
                cancelled: Vec::new(),
                tickets: Vec::new(),
                home: Home::default(),
                geocode: crate::geocode::Snapshot::default(),
                stored: None,
            },
        ];
        assert_eq!(default_id(source, &segment, &taken), "2026-05-lis-3");
    }

    /// Nothing new means nothing written, so an ordinary page load
    /// doesn't churn the store.
    #[test]
    fn an_unchanged_store_is_not_rewritten() {
        let tmp = tempfile::tempdir().unwrap();
        let mut store = Store::load(tmp.path()).unwrap();
        let scan = scan_of(
            vec![travel(
                "A",
                "AMS",
                "LIS",
                "2026-05-14T07:00:00Z",
                "2026-05-14T09:00:00Z",
            )],
            Vec::new(),
        );
        persist(&scan, &Grouper::default(), &mut store).unwrap();

        let path = std::fs::read_dir(tmp.path())
            .unwrap()
            .next()
            .unwrap()
            .unwrap()
            .path();
        let before = std::fs::metadata(&path).unwrap().modified().unwrap();

        persist(&scan, &Grouper::default(), &mut store).unwrap();
        let after = std::fs::metadata(&path).unwrap().modified().unwrap();
        assert_eq!(before, after, "an unchanged trip should not be rewritten");
    }

    /// Adding a booking changes what the trip is, so its dates and
    /// destination follow along.
    #[test]
    fn adding_a_booking_re_derives_the_trip() {
        let tmp = tempfile::tempdir().unwrap();
        let mut store = Store::load(tmp.path()).unwrap();

        let out = travel(
            "A",
            "AMS",
            "LIS",
            "2026-05-14T07:00:00Z",
            "2026-05-14T09:00:00Z",
        );
        let scan = scan_of(vec![out.clone()], Vec::new());
        let id = persist(&scan, &Grouper::default(), &mut store).unwrap()[0]
            .id
            .clone();
        assert_eq!(
            store.get(&id).unwrap().end,
            NaiveDate::from_ymd_opt(2026, 5, 14).unwrap()
        );

        // The flight home arrives later and extends the trip.
        let back = travel(
            "A",
            "LIS",
            "AMS",
            "2026-05-17T18:00:00Z",
            "2026-05-17T20:00:00Z",
        );
        let scan = scan_of(vec![out, back], Vec::new());
        persist(&scan, &Grouper::default(), &mut store).unwrap();

        assert_eq!(
            store.get(&id).unwrap().end,
            NaiveDate::from_ymd_opt(2026, 5, 17).unwrap(),
            "the end date should follow the new booking"
        );
    }

    /// A name or date you set is a decision; re-deriving over it
    /// would quietly undo your work.
    #[test]
    fn a_field_set_by_hand_is_not_re_derived() {
        let tmp = tempfile::tempdir().unwrap();
        let mut store = Store::load(tmp.path()).unwrap();

        let out = travel(
            "A",
            "AMS",
            "LIS",
            "2026-05-14T07:00:00Z",
            "2026-05-14T09:00:00Z",
        );
        let scan = scan_of(vec![out.clone()], Vec::new());
        let id = persist(&scan, &Grouper::default(), &mut store).unwrap()[0]
            .id
            .clone();

        // Name it and fix its end date by hand.
        let mut edited = store.get(&id).cloned().unwrap();
        edited.name = Some("Conference".to_string());
        edited.pin(Field::Name);
        edited.end = NaiveDate::from_ymd_opt(2026, 5, 20).unwrap();
        edited.pin(Field::End);
        edited.destinations = vec!["Portugal".to_string()];
        edited.pin(Field::Destinations);
        store.save(edited).unwrap();

        // A later booking must not overwrite any of it.
        let back = travel(
            "A",
            "LIS",
            "AMS",
            "2026-05-17T18:00:00Z",
            "2026-05-17T20:00:00Z",
        );
        let scan = scan_of(vec![out, back], Vec::new());
        let trips = persist(&scan, &Grouper::default(), &mut store).unwrap();

        let stored = store.get(&id).unwrap();
        assert_eq!(stored.name.as_deref(), Some("Conference"));
        assert_eq!(stored.end, NaiveDate::from_ymd_opt(2026, 5, 20).unwrap());
        assert_eq!(stored.destinations, vec!["Portugal".to_string()]);
        assert_eq!(trips[0].title(), "Conference");
        // The booking still joined, even though the fields held.
        assert_eq!(stored.reservations.len(), 2);
    }

    /// Pinning is per field: naming a trip shouldn't freeze its dates
    /// too.
    #[test]
    fn pinning_one_field_leaves_the_others_derived() {
        let tmp = tempfile::tempdir().unwrap();
        let mut store = Store::load(tmp.path()).unwrap();

        let out = travel(
            "A",
            "AMS",
            "LIS",
            "2026-05-14T07:00:00Z",
            "2026-05-14T09:00:00Z",
        );
        let scan = scan_of(vec![out.clone()], Vec::new());
        let id = persist(&scan, &Grouper::default(), &mut store).unwrap()[0]
            .id
            .clone();

        let mut edited = store.get(&id).cloned().unwrap();
        edited.name = Some("Conference".to_string());
        edited.pin(Field::Name);
        store.save(edited).unwrap();

        let back = travel(
            "A",
            "LIS",
            "AMS",
            "2026-05-17T18:00:00Z",
            "2026-05-17T20:00:00Z",
        );
        let scan = scan_of(vec![out, back], Vec::new());
        persist(&scan, &Grouper::default(), &mut store).unwrap();

        let stored = store.get(&id).unwrap();
        assert_eq!(stored.name.as_deref(), Some("Conference"), "name held");
        assert_eq!(
            stored.end,
            NaiveDate::from_ymd_opt(2026, 5, 17).unwrap(),
            "but the end date still followed"
        );
    }

    #[test]
    fn format_duration_reads_naturally() {
        assert_eq!(format_duration(Duration::minutes(45)), "45m");
        assert_eq!(format_duration(Duration::minutes(60)), "1h");
        assert_eq!(format_duration(Duration::minutes(195)), "3h 15m");
        assert_eq!(format_duration(Duration::hours(26)), "1d 2h");
        assert_eq!(format_duration(Duration::hours(24)), "1d");
        assert_eq!(format_duration(Duration::seconds(30)), "1m");
    }

    #[test]
    fn a_connection_at_a_hub_is_a_layover() {
        let out = travel(
            "A",
            "AMS",
            "CDG",
            "2026-05-14T07:00:00Z",
            "2026-05-14T08:30:00Z",
        );
        let onward = travel(
            "A",
            "CDG",
            "LIS",
            "2026-05-14T11:45:00Z",
            "2026-05-14T13:30:00Z",
        );
        let trip = Trip {
            id: "t".into(),
            segments: vec![out, onward],
            cancelled: Vec::new(),
            tickets: Vec::new(),
            home: Home::default(),
            geocode: crate::geocode::Snapshot::default(),
            stored: None,
        };
        assert!(trip.layover_before(0).is_none());
        let layover = trip.layover_before(1).expect("layover expected");
        assert_eq!(layover.at.label(), "CDG");
        assert_eq!(format_duration(layover.duration), "3h 15m");
    }

    /// Two flights that don't share a hub aren't a connection - the
    /// gap between AMS-LIS and LIS-BER isn't a layover, it's the trip.
    #[test]
    fn different_places_yield_no_layover() {
        let a = travel(
            "A",
            "AMS",
            "LIS",
            "2026-05-14T07:00:00Z",
            "2026-05-14T09:00:00Z",
        );
        let b = travel(
            "B",
            "LIS",
            "AMS",
            "2026-05-17T18:00:00Z",
            "2026-05-17T20:00:00Z",
        );
        let trip = Trip {
            id: "t".into(),
            segments: vec![a, b],
            cancelled: Vec::new(),
            tickets: Vec::new(),
            home: Home::default(),
            geocode: crate::geocode::Snapshot::default(),
            stored: None,
        };
        assert!(trip.layover_before(1).is_none());
    }

    /// A hotel between two flights breaks the connection: it's not a
    /// layover in the airport, it's the destination.
    #[test]
    fn a_stay_in_between_is_not_a_layover() {
        let out = travel(
            "A",
            "AMS",
            "LIS",
            "2026-05-14T07:00:00Z",
            "2026-05-14T09:00:00Z",
        );
        let hotel = stay("H", "Hotel", "2026-05-14T15:00:00", "2026-05-16T11:00:00");
        let back = travel(
            "A",
            "LIS",
            "AMS",
            "2026-05-16T18:00:00Z",
            "2026-05-16T20:00:00Z",
        );
        let trip = Trip {
            id: "t".into(),
            segments: vec![out, hotel, back],
            cancelled: Vec::new(),
            tickets: Vec::new(),
            home: Home::default(),
            geocode: crate::geocode::Snapshot::default(),
            stored: None,
        };
        assert!(trip.layover_before(2).is_none());
    }

    /// A night in the airport isn't a layover - it's a stay. Twelve
    /// hours is a layover; twenty-six is not.
    #[test]
    fn a_very_long_gap_is_not_a_layover() {
        let out = travel(
            "A",
            "AMS",
            "CDG",
            "2026-05-14T07:00:00Z",
            "2026-05-14T08:30:00Z",
        );
        let onward = travel(
            "A",
            "CDG",
            "LIS",
            "2026-05-15T10:35:00Z",
            "2026-05-15T12:20:00Z",
        );
        let trip = Trip {
            id: "t".into(),
            segments: vec![out, onward],
            cancelled: Vec::new(),
            tickets: Vec::new(),
            home: Home::default(),
            geocode: crate::geocode::Snapshot::default(),
            stored: None,
        };
        assert!(trip.layover_before(1).is_none());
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
        let trips = group(&scan, &Grouper::default());
        assert_eq!(
            kind_counts(&trips[0]),
            vec![(SegmentKind::Flight, 2), (SegmentKind::Lodging, 1)]
        );
    }

    #[test]
    fn party_collects_distinct_travellers_across_segments() {
        let mut outbound = travel(
            "A",
            "AMS",
            "LIS",
            "2026-05-14T07:00:00Z",
            "2026-05-14T09:00:00Z",
        );
        outbound.under_name = vec!["Ann".to_string(), "Bob".to_string()];
        let mut hotel = stay("H", "Hotel", "2026-05-14T15:00:00", "2026-05-16T11:00:00");
        hotel.under_name = vec!["ann".to_string()];
        let mut inbound = travel(
            "A",
            "LIS",
            "AMS",
            "2026-05-16T18:00:00Z",
            "2026-05-16T20:00:00Z",
        );
        inbound.under_name = vec!["Bob".to_string(), "Cara".to_string()];

        let scan = scan_of(vec![outbound, hotel, inbound], Vec::new());
        let trips = group(&scan, &Grouper::default());
        assert_eq!(
            trips[0].party(),
            vec!["Ann".to_string(), "Bob".to_string(), "Cara".to_string()]
        );
    }

    #[test]
    fn bookings_group_legs_sharing_a_reference() {
        let mut outbound = travel(
            "PNR1",
            "AMS",
            "LIS",
            "2026-05-14T07:00:00Z",
            "2026-05-14T09:00:00Z",
        );
        outbound.under_name = vec!["Ann".to_string()];
        let hotel = stay("H99", "Hotel", "2026-05-14T15:00:00", "2026-05-16T11:00:00");
        let mut inbound = travel(
            "PNR1",
            "LIS",
            "AMS",
            "2026-05-16T18:00:00Z",
            "2026-05-16T20:00:00Z",
        );
        inbound.under_name = vec!["Ann".to_string()];

        let scan = scan_of(vec![outbound, hotel, inbound], Vec::new());
        let trips = group(&scan, &Grouper::default());
        let bookings = trips[0].bookings();
        assert_eq!(bookings.len(), 2);
        assert_eq!(bookings[0].reference, "PNR1");
        assert_eq!(bookings[0].segments.len(), 2);
        assert_eq!(bookings[1].reference, "H99");
        assert_eq!(bookings[1].segments.len(), 1);
    }

    #[test]
    fn party_split_separates_you_from_others() {
        let user = crate::config::User {
            names: vec!["Ann".to_string()],
            emails: Vec::new(),
        };
        let mut outbound = travel(
            "A",
            "AMS",
            "LIS",
            "2026-05-14T07:00:00Z",
            "2026-05-14T09:00:00Z",
        );
        outbound.under_name = vec!["Ann Smith".to_string(), "Bob".to_string()];
        let mut hotel = stay("H", "Hotel", "2026-05-14T15:00:00", "2026-05-16T11:00:00");
        hotel.under_name = vec!["Cara".to_string()];

        let scan = scan_of(vec![outbound, hotel], Vec::new());
        let trips = group(&scan, &Grouper::default());
        let (yours, others) = trips[0].party_split(&user);
        assert_eq!(yours, vec!["Ann Smith".to_string()]);
        assert_eq!(others, vec!["Bob".to_string(), "Cara".to_string()]);
    }

    /// Your address counts as you, and one traveller written several
    /// ways by different vendors is listed once.
    #[test]
    fn party_split_merges_spellings_of_one_traveller() {
        let user = crate::config::User {
            names: vec!["Sam Traveller".to_string()],
            emails: vec!["traveller@example.com".to_string()],
        };
        let mut outbound = travel(
            "A",
            "AMS",
            "LIS",
            "2026-05-14T07:00:00Z",
            "2026-05-14T09:00:00Z",
        );
        outbound.under_name = vec![
            "TRAVELLER@EXAMPLE.COM".to_string(),
            "EXAMPLE/ADA MS".to_string(),
        ];
        let mut hotel = stay("H", "Hotel", "2026-05-14T15:00:00", "2026-05-16T11:00:00");
        hotel.under_name = vec!["ms Ada Example".to_string(), "Sam Traveller".to_string()];
        let mut dinner = stay("D", "Dinner", "2026-05-15T19:00:00", "2026-05-15T21:00:00");
        dinner.under_name = vec!["Ada Example".to_string()];

        let scan = scan_of(vec![outbound, hotel, dinner], Vec::new());
        let trips = group(&scan, &Grouper::default());
        let (yours, others) = trips[0].party_split(&user);
        assert_eq!(
            yours,
            vec![
                "TRAVELLER@EXAMPLE.COM".to_string(),
                "Sam Traveller".to_string()
            ]
        );
        assert_eq!(others, vec!["Ada Example".to_string()]);
    }

    /// Untagged segments (no `under_name` at all) stay visible: most
    /// of a personal archive is booked with no name attached, and
    /// hiding those would empty the timeline.
    #[test]
    fn visible_segments_hide_others_but_keep_untagged() {
        let user = crate::config::User {
            names: vec!["Ann".to_string()],
            emails: Vec::new(),
        };
        let mut mine = travel(
            "M",
            "AMS",
            "LIS",
            "2026-05-14T07:00:00Z",
            "2026-05-14T09:00:00Z",
        );
        mine.under_name = vec!["Ann".to_string()];
        let untagged = stay("H", "Hotel", "2026-05-14T15:00:00", "2026-05-16T11:00:00");
        let mut theirs = travel(
            "T",
            "LIS",
            "AMS",
            "2026-05-16T18:00:00Z",
            "2026-05-16T20:00:00Z",
        );
        theirs.under_name = vec!["Bob".to_string()];

        let scan = scan_of(vec![mine, untagged, theirs], Vec::new());
        let trips = group(&scan, &Grouper::default());
        let visible = trips[0].visible_segments(&user, false);
        assert_eq!(visible.len(), 2);
        assert!(
            visible
                .iter()
                .any(|s| s.reservation_number.as_deref() == Some("M"))
        );
        assert!(
            visible
                .iter()
                .any(|s| s.reservation_number.as_deref() == Some("H"))
        );
        // With show_others the whole timeline reappears.
        assert_eq!(trips[0].visible_segments(&user, true).len(), 3);
        // With no configured user, nothing is filtered.
        assert_eq!(
            trips[0]
                .visible_segments(&crate::config::User::default(), false)
                .len(),
            3
        );
    }

    /// A solitary hotel booking with no travel around it drops out
    /// of the trip list by default; the unfiled view surfaces it
    /// again so the user can attach it to a trip or turn it into one.
    #[test]
    fn a_stationary_reservation_is_unfiled() {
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
                    "2026-05-18T18:40:00Z",
                    "2026-05-18T22:55:00Z",
                ),
                // A wholly-different booking, months later, with no
                // travel to pull it into a trip.
                stay(
                    "H",
                    "Hotel Solo",
                    "2026-11-14T15:00:00",
                    "2026-11-16T11:00:00",
                ),
            ],
            Vec::new(),
        );
        let trips = group(&scan, &Grouper::default());
        let unfiled = unfiled(&scan, &trips, &Store::default());
        let sources: Vec<&str> = unfiled.iter().map(|u| u.source.as_str()).collect();
        assert_eq!(sources, ["2026/H-2026-11-14T15:00:00.json"]);
    }

    /// Reservations that *are* on a trip don't reappear in unfiled -
    /// the flight bookings that anchor a Lisbon trip stay filed.
    #[test]
    fn reservations_on_a_trip_are_filed() {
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
                    "B",
                    "LIS",
                    "AMS",
                    "2026-05-18T18:40:00Z",
                    "2026-05-18T22:55:00Z",
                ),
            ],
            Vec::new(),
        );
        let trips = group(&scan, &Grouper::default());
        assert!(unfiled(&scan, &trips, &Store::default()).is_empty());
    }

    /// The closest trip in date is suggested first. A hotel booked
    /// just after one trip and long before another belongs at the top
    /// of the recent trip's suggest list.
    #[test]
    fn suggest_ranks_by_date_distance() {
        let scan = scan_of(
            vec![
                travel(
                    "May",
                    "AMS",
                    "LIS",
                    "2026-05-14T07:00:00Z",
                    "2026-05-14T09:00:00Z",
                ),
                travel(
                    "May-r",
                    "LIS",
                    "AMS",
                    "2026-05-16T18:00:00Z",
                    "2026-05-16T20:00:00Z",
                ),
                travel(
                    "Oct",
                    "AMS",
                    "LIS",
                    "2026-10-01T07:00:00Z",
                    "2026-10-01T09:00:00Z",
                ),
                travel(
                    "Oct-r",
                    "LIS",
                    "AMS",
                    "2026-10-03T18:00:00Z",
                    "2026-10-03T20:00:00Z",
                ),
            ],
            Vec::new(),
        );
        let trips = group(&scan, &Grouper::default());
        assert_eq!(trips.len(), 2);

        let item = Unfiled {
            source: "2026/hotel.json".to_string(),
            // A stray hotel three days after the May trip ends.
            segments: vec![stay(
                "H",
                "Hotel Solo",
                "2026-05-19T15:00:00",
                "2026-05-20T11:00:00",
            )],
        };
        let ranked = suggest_trips_for(&item, &trips);
        // May trip first (3 days away), October second (~4 months).
        assert!(ranked[0].start_date() < NaiveDate::from_ymd_opt(2026, 6, 1).unwrap());
    }

    /// The first segment ever seen has nothing to attach to.
    #[test]
    fn decide_split_starts_the_first_group() {
        let seg = travel(
            "A",
            "AMS",
            "LIS",
            "2026-05-14T07:00:00Z",
            "2026-05-14T09:00:00Z",
        );
        let out = decide_split(
            &seg,
            None,
            &Grouping::default(),
            &Home::default(),
            &crate::geocode::Snapshot::default(),
        );
        assert_eq!(out.reason, SplitReason::NoRunningGroup);
        assert!(out.starts_new_group);
    }

    /// Once a leg has arrived home, the running state is closed and
    /// the next segment always starts a new group.
    #[test]
    fn decide_split_closed_previous_always_splits() {
        let seg = travel(
            "A",
            "AMS",
            "BER",
            "2026-05-15T08:00:00Z",
            "2026-05-15T10:00:00Z",
        );
        let state = Running {
            open_until: Some(seg.start.instant() - chrono::Duration::hours(1)),
            closed: true,
        };
        let out = decide_split(
            &seg,
            Some(&state),
            &Grouping::default(),
            &home_of(&["AMS"], &[]).home,
            &crate::geocode::Snapshot::default(),
        );
        assert_eq!(out.reason, SplitReason::PreviousClosed);
        assert!(out.starts_new_group);
    }

    /// Departing home starts a new trip even when the last one only
    /// just ended.
    #[test]
    fn decide_split_leaving_home_starts_a_new_trip() {
        let seg = travel(
            "A",
            "AMS",
            "LIS",
            "2026-05-15T08:00:00Z",
            "2026-05-15T10:00:00Z",
        );
        let state = Running {
            open_until: Some(seg.start.instant() - chrono::Duration::hours(1)),
            closed: false,
        };
        let out = decide_split(
            &seg,
            Some(&state),
            &Grouping::default(),
            &home_of(&["AMS"], &[]).home,
            &crate::geocode::Snapshot::default(),
        );
        assert_eq!(out.reason, SplitReason::LeavesHome);
        assert!(out.starts_new_group);
    }

    /// A short quiet stretch (under max_gap) between two away
    /// segments doesn't split.
    #[test]
    fn decide_split_within_the_gap_continues() {
        let seg = travel(
            "A",
            "LIS",
            "OPO",
            "2026-05-16T09:00:00Z",
            "2026-05-16T10:00:00Z",
        );
        let state = Running {
            open_until: Some(seg.start.instant() - chrono::Duration::hours(4)),
            closed: false,
        };
        let out = decide_split(
            &seg,
            Some(&state),
            &Grouping::default(),
            &Home::default(),
            &crate::geocode::Snapshot::default(),
        );
        assert_eq!(out.reason, SplitReason::Continue);
        assert!(!out.starts_new_group);
    }

    /// Beyond max_gap the split is triggered by the quiet stretch.
    #[test]
    fn decide_split_beyond_the_gap_splits() {
        let seg = travel(
            "A",
            "LIS",
            "OPO",
            "2026-06-16T09:00:00Z",
            "2026-06-16T10:00:00Z",
        );
        let state = Running {
            open_until: Some(seg.start.instant() - chrono::Duration::days(30)),
            closed: false,
        };
        let out = decide_split(
            &seg,
            Some(&state),
            &Grouping::default(),
            &Home::default(),
            &crate::geocode::Snapshot::default(),
        );
        assert_eq!(out.reason, SplitReason::GapTooLong);
        assert!(out.starts_new_group);
    }

    /// A returning-home leg extends a still-warm group.
    #[test]
    fn decide_split_returning_home_continues_a_warm_group() {
        let seg = travel(
            "A",
            "LIS",
            "AMS",
            "2026-05-17T18:00:00Z",
            "2026-05-17T20:00:00Z",
        );
        let state = Running {
            open_until: Some(seg.start.instant() - chrono::Duration::hours(6)),
            closed: false,
        };
        let out = decide_split(
            &seg,
            Some(&state),
            &Grouping::default(),
            &home_of(&["AMS"], &[]).home,
            &crate::geocode::Snapshot::default(),
        );
        assert_eq!(out.reason, SplitReason::Continue);
        assert!(!out.starts_new_group);
    }

    /// A Netherlands trip followed by a Prague trip in the same
    /// week shouldn't collapse into one, even without a home leg
    /// between them. Reproduces the false merge seen on the deployed
    /// data (Krumlov trip absorbing two Almere/Holtmühle hotels).
    #[test]
    fn a_dutch_trip_then_a_czech_one_stays_split() {
        // Netherlands hotels (Almere and Venlo), coordinates seeded
        // by hand so the test doesn't depend on the geocode cache.
        let mut hotel_nl_1 = stay(
            "N1",
            "Bastion Hotel Almere",
            "2024-04-29T14:00:00",
            "2024-04-30T12:00:00",
        );
        hotel_nl_1.origin.as_mut().unwrap().coord = Some(crate::model::Coord {
            lat: 52.376,
            lon: 5.221,
        });
        let mut hotel_nl_2 = stay(
            "N2",
            "Bilderberg Château Holtmühle",
            "2024-05-02T15:00:00",
            "2024-05-03T11:00:00",
        );
        hotel_nl_2.origin.as_mut().unwrap().coord = Some(crate::model::Coord {
            lat: 51.379,
            lon: 6.104,
        });

        // Czech hotel with a Prague coordinate.
        let mut hotel_cz = stay(
            "C1",
            "Congress & Wellness Hotel Olsanka",
            "2024-05-09T14:00:00",
            "2024-05-11T00:00:00",
        );
        hotel_cz.origin.as_mut().unwrap().coord = Some(crate::model::Coord {
            lat: 50.079,
            lon: 14.454,
        });

        // Return-home train from Harwich to London (home). Fires the
        // split pass's PreviousClosed rule at the Prague hotel.
        let mut train_home = travel(
            "T",
            "Harwich",
            "London Liverpool Street",
            "2024-05-09T06:33:00Z",
            "2024-05-09T08:00:00Z",
        );
        train_home.kind = SegmentKind::Train;

        let scan = scan_of(
            vec![hotel_nl_1, hotel_nl_2, train_home, hotel_cz],
            Vec::new(),
        );
        let ctx = Grouper {
            grouping: Grouping {
                include_stationary: true,
                ..Grouping::default()
            },
            home: Home {
                locations: vec!["London".to_string()],
                codes: vec!["LHR".to_string()],
                coords: Vec::new(),
            },
            geocode: crate::geocode::Snapshot::default(),
        };
        let trips = group(&scan, &ctx);
        assert!(
            trips.len() >= 2,
            "Netherlands and Czech trips should stay separate, got {} trip(s)",
            trips.len(),
        );
    }

    /// A Rotterdam hotel and a Rotterdam-arriving train days later
    /// merge on shared coordinates - the split pass fragmented them
    /// because of the intervening quiet stretch, and the merge pass
    /// stitches them back on the map-proximity rule.
    #[test]
    fn a_shared_city_merges_on_coordinates() {
        let mut hotel = stay(
            "H",
            "Rotterdam Hotel",
            "2026-05-14T15:00:00",
            "2026-05-16T11:00:00",
        );
        hotel.origin.as_mut().unwrap().coord = Some(crate::model::Coord {
            lat: 51.925,
            lon: 4.469,
        });

        // A train days later arriving at Rotterdam via its IATA-coded
        // airport (RTM). airport-data resolves that to Rotterdam
        // The Hague Airport, ~5 km from central Rotterdam.
        let mut train = travel(
            "T",
            "AMS",
            "RTM",
            "2026-05-19T09:00:00Z",
            "2026-05-19T10:00:00Z",
        );
        train.kind = SegmentKind::Train;

        let scan = scan_of(vec![hotel, train], Vec::new());
        let ctx = Grouper {
            grouping: Grouping {
                include_stationary: true,
                ..Grouping::default()
            },
            ..Grouper::default()
        };
        let trips = group(&scan, &ctx);
        assert_eq!(
            trips.len(),
            1,
            "shared-city merge should collapse to one trip"
        );
    }

    /// Regression for the Krakow deploy: a Netherlands hotel run
    /// followed by a return home followed by a Prague flight the
    /// same day. `persist`'s absorb rule used to fold the Prague
    /// trip into the Netherlands one on the day-overlap alone. The
    /// tightened rule only absorbs stationary strays, so a
    /// travel-carrying new trip stays separate.
    #[test]
    fn persist_does_not_absorb_a_travelling_trip() {
        let tmp = tempfile::tempdir().unwrap();
        let mut store = Store::load(tmp.path()).unwrap();
        let ctx = Grouper {
            home: Home {
                locations: vec!["London".to_string()],
                codes: vec!["LHR".to_string()],
                coords: Vec::new(),
            },
            ..Grouper::default()
        };

        // First run: only the Netherlands hotels + train home.
        // Groups into one trip and stores it.
        let mut nl_train = travel(
            "T",
            "Harwich",
            "London Liverpool Street",
            "2024-05-09T06:33:00Z",
            "2024-05-09T08:00:00Z",
        );
        nl_train.kind = SegmentKind::Train;
        let scan1 = scan_of(
            vec![
                stay(
                    "N1",
                    "Bastion Almere",
                    "2024-04-29T14:00:00",
                    "2024-04-30T12:00:00",
                ),
                stay(
                    "N2",
                    "Holtmuhle",
                    "2024-05-02T15:00:00",
                    "2024-05-03T11:00:00",
                ),
                nl_train,
            ],
            Vec::new(),
        );
        let trips = persist(&scan1, &ctx, &mut store).unwrap();
        assert_eq!(trips.len(), 1, "one Netherlands trip after first run");

        // Second run: adds a Prague flight+bus arriving May 9-11.
        // Under the old rule these dates overlap the stored NL
        // trip so they'd get folded in. Under the new rule the
        // Prague pair carries travel, so absorption is refused and
        // the Prague pair becomes its own trip.
        let mut bus = travel(
            "B",
            "Prague",
            "Krumlov",
            "2024-05-11T11:25:00Z",
            "2024-05-11T14:15:00Z",
        );
        bus.kind = SegmentKind::Bus;
        let scan2 = scan_of(
            vec![
                stay(
                    "N1",
                    "Bastion Almere",
                    "2024-04-29T14:00:00",
                    "2024-04-30T12:00:00",
                ),
                stay(
                    "N2",
                    "Holtmuhle",
                    "2024-05-02T15:00:00",
                    "2024-05-03T11:00:00",
                ),
                travel(
                    "T",
                    "Harwich",
                    "London Liverpool Street",
                    "2024-05-09T06:33:00Z",
                    "2024-05-09T08:00:00Z",
                ),
                travel(
                    "BA",
                    "LHR",
                    "PRG",
                    "2024-05-09T20:00:00Z",
                    "2024-05-09T23:00:00Z",
                ),
                bus,
            ],
            Vec::new(),
        );
        let trips = persist(&scan2, &ctx, &mut store).unwrap();
        assert!(
            trips.len() >= 2,
            "the Prague trip should not be absorbed; got {} trip(s)",
            trips.len(),
        );
    }

    /// Two Rotterdam hotels seven months apart don't merge, even
    /// with identical coordinates. The MERGE_TIME_WINDOW bound
    /// stops far-apart trips collapsing.
    #[test]
    fn far_apart_shared_cities_do_not_merge() {
        let mut hotel_may = stay(
            "H1",
            "Rotterdam Hotel",
            "2026-05-14T15:00:00",
            "2026-05-16T11:00:00",
        );
        hotel_may.origin.as_mut().unwrap().coord = Some(crate::model::Coord {
            lat: 51.925,
            lon: 4.469,
        });
        let mut hotel_dec = stay(
            "H2",
            "Rotterdam Hotel",
            "2026-12-14T15:00:00",
            "2026-12-16T11:00:00",
        );
        hotel_dec.origin.as_mut().unwrap().coord = Some(crate::model::Coord {
            lat: 51.925,
            lon: 4.469,
        });

        let scan = scan_of(vec![hotel_may, hotel_dec], Vec::new());
        let ctx = Grouper {
            grouping: Grouping {
                include_stationary: true,
                ..Grouping::default()
            },
            ..Grouper::default()
        };
        let trips = group(&scan, &ctx);
        assert_eq!(trips.len(), 2, "seven-month gap should stay split");
    }

    /// A returning-home leg attached to a group whose tail is too
    /// stale (a month+) means the outbound is missing; split.
    #[test]
    fn decide_split_stale_home_arrival_splits() {
        let seg = travel(
            "A",
            "LIS",
            "AMS",
            "2026-06-17T18:00:00Z",
            "2026-06-17T20:00:00Z",
        );
        let state = Running {
            open_until: Some(seg.start.instant() - chrono::Duration::days(45)),
            closed: false,
        };
        let out = decide_split(
            &seg,
            Some(&state),
            &Grouping::default(),
            &home_of(&["AMS"], &[]).home,
            &crate::geocode::Snapshot::default(),
        );
        assert_eq!(out.reason, SplitReason::StaleHomeArrival);
        assert!(out.starts_new_group);
    }

    fn cancelled(mut segment: Segment) -> Segment {
        segment.cancelled = true;
        segment
    }

    #[test]
    fn a_cancelled_booking_makes_no_trip() {
        let flight = cancelled(travel(
            "A",
            "AMS",
            "LIS",
            "2026-05-14T07:00:00Z",
            "2026-05-14T09:00:00Z",
        ));
        let source = flight.source.clone();
        let scan = scan_of(vec![flight], Vec::new());
        let trips = group(&scan, &Grouper::default());
        assert_eq!(trips.len(), 0);

        let unfiled: Vec<String> = unfiled(&scan, &trips, &Store::default())
            .into_iter()
            .map(|u| u.source)
            .collect();
        assert_eq!(unfiled, vec![source]);
    }

    #[test]
    fn a_cancelled_booking_does_not_bridge_two_trips() {
        let out = travel(
            "A",
            "AMS",
            "LIS",
            "2026-05-01T07:00:00Z",
            "2026-05-01T09:00:00Z",
        );
        let hotel = cancelled(stay(
            "H",
            "Hotel",
            "2026-05-03T15:00:00",
            "2026-05-12T11:00:00",
        ));
        let later = travel(
            "B",
            "AMS",
            "BER",
            "2026-05-14T07:00:00Z",
            "2026-05-14T09:00:00Z",
        );
        let scan = scan_of(vec![out, hotel, later], Vec::new());
        let trips = group(&scan, &Grouper::default());
        let spans: Vec<(NaiveDate, NaiveDate)> = trips
            .iter()
            .map(|t| (t.start_date(), t.end_date()))
            .collect();
        assert_eq!(
            spans,
            vec![
                (
                    NaiveDate::from_ymd_opt(2026, 5, 14).unwrap(),
                    NaiveDate::from_ymd_opt(2026, 5, 14).unwrap()
                ),
                (
                    NaiveDate::from_ymd_opt(2026, 5, 1).unwrap(),
                    NaiveDate::from_ymd_opt(2026, 5, 1).unwrap()
                ),
            ]
        );
    }

    /// A booking already filed on a trip stays on it when cancelled,
    /// but the trip's dates and name follow only what is still booked.
    /// A booking cancelled before its trip was ever filed still
    /// belongs to the trip whose days it falls in, without changing
    /// them.
    #[test]
    fn a_cancelled_booking_joins_the_trip_it_falls_in() {
        let tmp = tempfile::tempdir().unwrap();
        let mut store = Store::load(tmp.path()).unwrap();
        let out = travel(
            "A",
            "AMS",
            "LIS",
            "2026-05-14T07:00:00Z",
            "2026-05-14T09:00:00Z",
        );
        let back = travel(
            "B",
            "LIS",
            "AMS",
            "2026-05-20T18:00:00Z",
            "2026-05-20T20:00:00Z",
        );
        let hotel = cancelled(stay(
            "H",
            "Hotel",
            "2026-05-15T15:00:00",
            "2026-05-17T11:00:00",
        ));
        let hotel_source = hotel.source.clone();
        let scan = scan_of(vec![out, back, hotel], Vec::new());

        let trips = persist(&scan, &Grouper::default(), &mut store).unwrap();
        assert_eq!(trips.len(), 1);
        let trip = &trips[0];
        assert_eq!(trip.segments.len(), 2);
        let cancelled_sources: Vec<&str> =
            trip.cancelled.iter().map(|s| s.source.as_str()).collect();
        assert_eq!(cancelled_sources, vec![hotel_source.as_str()]);
        assert_eq!(
            (trip.start_date(), trip.end_date()),
            (
                NaiveDate::from_ymd_opt(2026, 5, 14).unwrap(),
                NaiveDate::from_ymd_opt(2026, 5, 20).unwrap()
            )
        );
        assert_eq!(unfiled(&scan, &trips, &store).len(), 0);
    }

    #[test]
    fn a_stored_trip_keeps_a_cancelled_booking_without_its_dates() {
        let tmp = tempfile::tempdir().unwrap();
        let mut store = Store::load(tmp.path()).unwrap();
        let flight = travel(
            "A",
            "AMS",
            "LIS",
            "2026-05-14T07:00:00Z",
            "2026-05-14T09:00:00Z",
        );
        let hotel = stay("H", "Hotel", "2026-05-14T15:00:00", "2026-05-17T11:00:00");
        let hotel_source = hotel.source.clone();
        let scan = scan_of(vec![flight.clone(), hotel.clone()], Vec::new());
        let trips = persist(&scan, &Grouper::default(), &mut store).unwrap();
        assert_eq!(trips.len(), 1);
        let id = trips[0].id.clone();
        assert_eq!(
            store.get(&id).unwrap().end,
            NaiveDate::from_ymd_opt(2026, 5, 17).unwrap()
        );

        let scan = scan_of(vec![flight, cancelled(hotel)], Vec::new());
        let trips = persist(&scan, &Grouper::default(), &mut store).unwrap();
        assert_eq!(trips.len(), 1);
        let trip = &trips[0];
        assert_eq!(trip.id, id);
        assert_eq!(trip.segments.len(), 1);
        let cancelled_sources: Vec<&str> =
            trip.cancelled.iter().map(|s| s.source.as_str()).collect();
        assert_eq!(cancelled_sources, vec![hotel_source.as_str()]);
        assert!(!trip.is_cancelled());
        assert_eq!(
            trip.end_date(),
            NaiveDate::from_ymd_opt(2026, 5, 14).unwrap()
        );
        let stored = store.get(&id).unwrap();
        assert_eq!(stored.end, NaiveDate::from_ymd_opt(2026, 5, 14).unwrap());
        assert_eq!(stored.reservations.len(), 2);
        assert_eq!(unfiled(&scan, &trips, &store).len(), 0);
    }

    /// A trip whose bookings have all been cancelled stays on file as
    /// it was, marked cancelled.
    #[test]
    fn a_trip_with_only_cancelled_bookings_keeps_its_record() {
        let tmp = tempfile::tempdir().unwrap();
        let mut store = Store::load(tmp.path()).unwrap();
        let flight = travel(
            "A",
            "AMS",
            "LIS",
            "2026-05-14T07:00:00Z",
            "2026-05-14T09:00:00Z",
        );
        let scan = scan_of(vec![flight.clone()], Vec::new());
        let trips = persist(&scan, &Grouper::default(), &mut store).unwrap();
        let id = trips[0].id.clone();
        let before = store.get(&id).cloned().unwrap();

        let scan = scan_of(vec![cancelled(flight)], Vec::new());
        let trips = persist(&scan, &Grouper::default(), &mut store).unwrap();
        assert_eq!(trips.len(), 1);
        assert!(trips[0].is_cancelled());
        assert_eq!(
            trips[0].countdown(NaiveDate::from_ymd_opt(2026, 5, 1).unwrap()),
            None
        );
        assert_eq!(trips[0].segments.len(), 0);
        assert_eq!(trips[0].cancelled.len(), 1);
        let after = store.get(&id).unwrap();
        assert_eq!(after.start, before.start);
        assert_eq!(after.end, before.end);
        assert_eq!(after.destinations, before.destinations);
        assert_eq!(after.reservations, before.reservations);
        assert_eq!(trips[0].title(), "Trip to LIS");
    }

    /// A cancelled booking that falls inside a stored trip's dates
    /// joins it, without moving them.
    #[test]
    fn a_cancelled_stray_joins_the_trip_without_moving_it() {
        let tmp = tempfile::tempdir().unwrap();
        let mut store = Store::load(tmp.path()).unwrap();
        let out = travel(
            "A",
            "AMS",
            "LIS",
            "2026-05-14T07:00:00Z",
            "2026-05-14T09:00:00Z",
        );
        let back = travel(
            "B",
            "LIS",
            "AMS",
            "2026-05-17T07:00:00Z",
            "2026-05-17T09:00:00Z",
        );
        let scan = scan_of(vec![out.clone(), back.clone()], Vec::new());
        let trips = persist(&scan, &Grouper::default(), &mut store).unwrap();
        let id = trips[0].id.clone();

        let hotel = cancelled(stay(
            "H",
            "Hotel",
            "2026-05-14T15:00:00",
            "2026-05-17T11:00:00",
        ));
        let hotel_source = hotel.source.clone();
        let scan = scan_of(vec![out, back, hotel], Vec::new());
        let trips = persist(&scan, &Grouper::default(), &mut store).unwrap();
        assert_eq!(trips.len(), 1);
        let stored = store.get(&id).unwrap();
        assert_eq!(stored.reservations.len(), 3);
        assert!(stored.reservations.contains(&hotel_source));
        assert_eq!(
            (stored.start, stored.end),
            (
                NaiveDate::from_ymd_opt(2026, 5, 14).unwrap(),
                NaiveDate::from_ymd_opt(2026, 5, 17).unwrap()
            )
        );
        assert_eq!(unfiled(&scan, &trips, &store).len(), 0);
    }
}
