//! The typed view of a mailsift `.reservation.json` record.
//!
//! mailsift archives each reservation leg under
//! `<reservations_dir>/<year>/<provider-slug>-<number>[-<date>].json`,
//! keeping the extractor's schema.org payload verbatim. This module
//! reads those files back into a [`Segment`]: one dated thing that
//! happens on a trip.
//!
//! The deserialisation is deliberately forgiving. Extractors are
//! per-vendor scripts and the payloads vary; a field in a shape we
//! don't model should cost us that field, not the whole booking. What
//! we refuse is a segment with no usable start time, since a segment
//! that can't be placed on a timeline has nothing to contribute.

use std::fmt;

use chrono::{DateTime, Duration, FixedOffset, NaiveDate, NaiveDateTime, NaiveTime, Utc};
use serde::Deserialize;

/// What kind of thing a segment is. Mirrors the schema.org
/// reservation types mailsift's extractors emit.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum SegmentKind {
    Flight,
    Train,
    Bus,
    Boat,
    Lodging,
    Event,
    Food,
}

impl SegmentKind {
    /// Stable machine-readable name, used in URLs and CSS classes.
    pub fn as_str(self) -> &'static str {
        match self {
            SegmentKind::Flight => "flight",
            SegmentKind::Train => "train",
            SegmentKind::Bus => "bus",
            SegmentKind::Boat => "boat",
            SegmentKind::Lodging => "lodging",
            SegmentKind::Event => "event",
            SegmentKind::Food => "food",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            SegmentKind::Flight => "Flight",
            SegmentKind::Train => "Train",
            SegmentKind::Bus => "Bus",
            SegmentKind::Boat => "Ferry",
            SegmentKind::Lodging => "Stay",
            SegmentKind::Event => "Event",
            SegmentKind::Food => "Restaurant",
        }
    }

    /// Whether this kind moves you between places. Travel segments
    /// bound a trip; lodging and events happen inside one, and on
    /// their own only make a trip when the lodging is away from home.
    pub fn is_travel(self) -> bool {
        matches!(
            self,
            SegmentKind::Flight | SegmentKind::Train | SegmentKind::Bus | SegmentKind::Boat
        )
    }
}

/// One dated entry on a trip's timeline, parsed from a single
/// reservation record.
#[derive(Debug, Clone)]
pub struct Segment {
    /// Which reservation file this came from, relative to the
    /// reservations directory (`2026/eurostar-m2grpc-outbound.json`).
    /// This is the id a stored trip lists, and it carries the year
    /// because mailsift's filenames repeat across years.
    pub source: String,
    pub kind: SegmentKind,
    /// Booking reference, when the record carried one. Tickets are
    /// matched back to segments through this.
    pub reservation_number: Option<String>,
    /// Airline, operator, hotel or venue name.
    pub provider: Option<String>,
    /// Who the booking is for. schema.org allows `underName` to be a
    /// single person or an array of them, so a family booking lands as
    /// several names on the same segment.
    pub under_name: Vec<String>,
    /// Service identifier: flight number, train number, vehicle name.
    pub code: Option<String>,
    /// Carrier's short code (an airline's IATA code), prefixed to
    /// `code` to make the service number you'd read off a ticket.
    pub provider_code: Option<String>,
    pub start: Timestamp,
    pub end: Option<Timestamp>,
    /// Where the segment starts: departure airport/station, or the
    /// hotel/venue for a stationary segment.
    pub origin: Option<Place>,
    /// Where a travel segment ends. `None` for stationary kinds.
    pub destination: Option<Place>,
    /// Free-text detail: party size for a restaurant, event name.
    pub detail: Option<String>,
    /// Vendor page for managing the booking.
    pub url: Option<String>,
    /// Seat assignment for a travel segment, from schema.org's
    /// `ticketedSeat`. Any of its fields may be missing.
    pub seat: Option<Seat>,
    /// Cabin class for a flight, from `pending:cabinClass`. Kept as
    /// the raw string ("Business", "World Business Class", "Euro
    /// Traveller") so airline-specific naming shows through.
    pub cabin: Option<String>,
    /// Total price recorded on the booking. wayfare reads schema.org
    /// `totalPrice` (either a `PriceSpecification` or a bare number
    /// paired with `priceCurrency`).
    pub price: Option<Money>,
    /// Adult guests for a lodging booking (`pending:numAdults`).
    pub num_adults: Option<u32>,
    /// Rooms held on a lodging booking (`wayfare:numRooms`).
    pub num_rooms: Option<u32>,
    /// Actionable links the extractor carried: schema.org's `action`
    /// or `potentialAction` (`ViewAction` mostly), which vendors use
    /// to point at "View tickets" or "View booking" pages. Rendered
    /// alongside the main [`url`](Self::url) so a concert ticket
    /// links to Ticketmaster and a hotel confirmation links to the
    /// vendor's booking page.
    pub actions: Vec<Action>,
    /// Barcodes to scan at the gate or door, from each ticket's
    /// `ticketToken`. A token that is a URL is a link instead, and
    /// lands in [`actions`](Self::actions).
    pub barcodes: Vec<Barcode>,
    /// Tickets the booking links to rather than carries: a `ticketToken`
    /// that is a URL, such as Eurostar's barcode images. See
    /// [`crate::ticket_image`].
    pub ticket_urls: Vec<String>,
    /// Whether `reservationStatus` marks the booking as cancelled. A
    /// cancelled booking is kept so it can be listed, but must not
    /// shape a trip.
    pub cancelled: bool,
    /// `reservationStatus` as the record spells it, usually a
    /// schema.org URL. See [`reservation_status_label`].
    pub status: Option<String>,
    /// When the booking was made (`bookingTime`).
    pub booking_time: Option<Timestamp>,
    /// Where to check in online: Gmail markup's `checkinUrl`, or the
    /// URL of a `CheckInAction`. Kept out of [`actions`](Self::actions).
    pub checkin_url: Option<String>,
    /// When online check-in opens (`webCheckinTime` on the flight).
    pub checkin_opens: Option<Timestamp>,
}

/// A named actionable link on a segment: `name` is what the vendor
/// called the action (usually a verb phrase like "View My Tickets"),
/// `url` is where it points. `name` is optional because the schema
/// allows it, though most emitters set it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Action {
    pub name: Option<String>,
    pub url: String,
}

/// A barcode a ticket carries as data rather than as an image.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Barcode {
    pub format: BarcodeFormat,
    pub data: String,
}

/// The symbologies schema.org's `ticketToken` names by prefix.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BarcodeFormat {
    Qr,
    Aztec,
    Pdf417,
    DataMatrix,
    Code128,
    Code39,
}

impl BarcodeFormat {
    pub fn as_str(self) -> &'static str {
        match self {
            BarcodeFormat::Qr => "qr",
            BarcodeFormat::Aztec => "aztec",
            BarcodeFormat::Pdf417 => "pdf417",
            BarcodeFormat::DataMatrix => "datamatrix",
            BarcodeFormat::Code128 => "code128",
            BarcodeFormat::Code39 => "code39",
        }
    }
}

/// What a `ticketToken` holds: schema.org has it either a URL or a
/// barcode payload prefixed with its symbology (`qrCode:...`).
#[derive(Debug, PartialEq, Eq)]
enum Token {
    Link(String),
    Barcode(Barcode),
}

fn parse_token(raw: &str) -> Option<Token> {
    let raw = raw.trim();
    if raw.starts_with("https://") || raw.starts_with("http://") {
        return Some(Token::Link(raw.to_string()));
    }
    let (prefix, data) = raw.split_once(':')?;
    let format = match prefix {
        "qrCode" => BarcodeFormat::Qr,
        "aztecCode" => BarcodeFormat::Aztec,
        "pdf417" => BarcodeFormat::Pdf417,
        "dataMatrix" => BarcodeFormat::DataMatrix,
        "barcode128" => BarcodeFormat::Code128,
        "barcode39" => BarcodeFormat::Code39,
        _ => return None,
    };
    (!data.is_empty()).then(|| {
        Token::Barcode(Barcode {
            format,
            data: data.to_string(),
        })
    })
}

/// A seat on a train, plane, or bus. Fields mirror schema.org's
/// `Seat`: some carriers give only a number, others include the
/// coach/section and a class ("Standard", "First").
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Seat {
    pub number: Option<String>,
    pub section: Option<String>,
    pub row: Option<String>,
    pub class: Option<String>,
}

impl Seat {
    pub fn is_empty(&self) -> bool {
        self.number.is_none()
            && self.section.is_none()
            && self.row.is_none()
            && self.class.is_none()
    }
}

/// A monetary amount tagged with its ISO 4217 currency code.
#[derive(Debug, Clone, PartialEq)]
pub struct Money {
    pub amount: f64,
    pub currency: String,
}

/// How long a segment lasts.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Length {
    /// A stay, in nights. Check-in and check-out times are hotel-side
    /// (three in the afternoon, eleven the next morning) and reading
    /// them as raw hours undersells the stay.
    Nights(i64),
    /// Anything else, between the two instants.
    Timed(Duration),
}

impl Segment {
    /// How long the segment lasts, when its end is known and comes
    /// after its start. A timed segment needs a time of day at both
    /// ends.
    pub fn length(&self) -> Option<Length> {
        let end = self.end?;
        if self.kind == SegmentKind::Lodging {
            let nights = (end.date() - self.start.date()).num_days();
            return (nights > 0).then_some(Length::Nights(nights));
        }
        if self.start.is_date_only() || end.is_date_only() {
            return None;
        }
        let length = end.instant() - self.start.instant();
        (length.num_minutes() > 0).then_some(Length::Timed(length))
    }

    /// One-line description, the way it reads on the timeline.
    pub fn summary(&self) -> String {
        match self.kind {
            SegmentKind::Lodging => {
                let name = self.place_name().unwrap_or("Accommodation");
                match self.place_location() {
                    Some(where_) => format!("Stay at {name} in {where_}"),
                    None => format!("Stay at {name}"),
                }
            }
            SegmentKind::Event => self
                .detail
                .clone()
                .or_else(|| self.place_name().map(str::to_string))
                .unwrap_or_else(|| "Event".to_string()),
            SegmentKind::Food => {
                let name = self.place_name().unwrap_or("Restaurant");
                match self.detail.as_deref() {
                    Some(d) => format!("{name} ({d})"),
                    None => name.to_string(),
                }
            }
            _ => {
                let route = format!(
                    "{} to {}",
                    self.origin.as_ref().map_or("?", Place::label),
                    self.destination.as_ref().map_or("?", Place::label),
                );
                match self.service_code() {
                    Some(code) => format!("{code}: {route}"),
                    None => format!("{} {route}", self.kind.label()),
                }
            }
        }
    }

    /// Operator code plus service number, as printed on a ticket
    /// (`FR1234`). Falls back to whichever half is present.
    pub fn service_code(&self) -> Option<String> {
        let code = self
            .code
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let carrier = self
            .provider_code
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty());
        match (carrier, code) {
            (Some(c), Some(n)) => Some(format!("{c}{n}")),
            (Some(c), None) => Some(c.to_string()),
            (None, Some(n)) => Some(n.to_string()),
            (None, None) => None,
        }
    }

    fn place_name(&self) -> Option<&str> {
        self.origin.as_ref().and_then(|p| p.name.as_deref())
    }

    /// Where a stationary segment is, as "City, Country" - or just
    /// whichever half the reservation carried. Skipped when the
    /// locality merely repeats the place's own name, which would
    /// read as "Stay at Hotel Split in Split".
    fn place_location(&self) -> Option<String> {
        let place = self.origin.as_ref()?;
        let name = place.name.as_deref().unwrap_or_default();
        let locality = place
            .locality
            .as_deref()
            .map(str::trim)
            .filter(|l| !l.is_empty())
            .filter(|l| !name.eq_ignore_ascii_case(l));
        let country = place
            .country
            .as_deref()
            .map(str::trim)
            .filter(|c| !c.is_empty())
            .map(country_name);
        match (locality, country) {
            (Some(l), Some(c)) if l.eq_ignore_ascii_case(&c) => Some(l.to_string()),
            (Some(l), Some(c)) => Some(format!("{l}, {c}")),
            (Some(l), None) => Some(l.to_string()),
            (None, Some(c)) => Some(c),
            // No structured locality: some confirmations carry the
            // whole address as one string ("Kristian IVs gate 2,
            // Oslo, 0159, Norway"). Pick the city and country out of
            // it rather than printing the lot.
            (None, None) => place
                .address
                .as_deref()
                .and_then(flat_address_location)
                .filter(|l| !name.eq_ignore_ascii_case(l)),
        }
    }

    /// The city this segment is "at" for trip-naming purposes: where a
    /// travel segment lands, or where a stationary one happens.
    pub fn locality(&self) -> Option<&str> {
        let place = match self.kind.is_travel() {
            true => self.destination.as_ref(),
            false => self.origin.as_ref(),
        }?;
        place.locality.as_deref().or(place.name.as_deref())
    }
}

/// A place a segment departs from, arrives at, or happens in.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Place {
    pub name: Option<String>,
    /// Airport IATA code, or a station identifier.
    pub code: Option<String>,
    /// Whether `code` came from an `iataCode`. Station identifiers can
    /// look exactly like one (NS uses "ASD" for Amsterdam Centraal), so
    /// the shape of the code alone doesn't make a place an airport.
    pub code_is_iata: bool,
    pub locality: Option<String>,
    /// The country the place is in, as the reservation spelled it -
    /// a name ("Croatia") or an ISO code ("HR"), whichever arrived.
    pub country: Option<String>,
    pub address: Option<String>,
    /// Postal code, when the reservation gave one as its own field.
    /// Also part of `address`; kept apart so the geocoder can search
    /// on it alone.
    pub postal_code: Option<String>,
    /// Latitude/longitude in degrees, when the reservation carries a
    /// `geo` block. Airports get coordinates separately via
    /// `airport-data`, so this is typically populated only for stations,
    /// hotels and venues that spelled them out in JSON-LD.
    pub coord: Option<Coord>,
}

/// A `(latitude, longitude)` pair in decimal degrees.
#[derive(Debug, Clone, Copy)]
pub struct Coord {
    pub lat: f64,
    pub lon: f64,
}

impl PartialEq for Coord {
    /// Compares by bit pattern rather than value equality so `Place`
    /// can stay `PartialEq`. NaN coordinates would not compare equal
    /// even to themselves; parsing rejects them so they never land
    /// here.
    fn eq(&self, other: &Self) -> bool {
        self.lat.to_bits() == other.lat.to_bits() && self.lon.to_bits() == other.lon.to_bits()
    }
}

impl Coord {
    /// Great-circle distance in km between two coordinates. Uses the
    /// mean Earth radius (6371 km), which is what aviation distances
    /// are quoted against.
    pub fn distance_km(&self, other: &Coord) -> f64 {
        let r = 6371.0_f64;
        let (phi1, phi2) = (self.lat.to_radians(), other.lat.to_radians());
        let dphi = (other.lat - self.lat).to_radians();
        let dlambda = (other.lon - self.lon).to_radians();
        let a =
            (dphi / 2.0).sin().powi(2) + phi1.cos() * phi2.cos() * (dlambda / 2.0).sin().powi(2);
        2.0 * r * a.sqrt().asin()
    }
}

impl Place {
    /// Human-readable name for a trip title: the town when known,
    /// else the place's own name with station/terminal suffixes
    /// trimmed off ("Rotterdam Centraal" -> "Rotterdam"). Prefers
    /// the locality because a station name reads worse than the city
    /// it is in.
    pub fn describe(&self) -> std::borrow::Cow<'_, str> {
        if let Some(locality) = self.locality.as_deref() {
            return std::borrow::Cow::Borrowed(locality);
        }
        if let Some(name) = self.name.as_deref() {
            return match strip_station_suffix(name) {
                Some(short) => std::borrow::Cow::Owned(short),
                None => std::borrow::Cow::Borrowed(name),
            };
        }
        std::borrow::Cow::Borrowed(self.label())
    }

    /// The IATA code, when this place is an airport.
    pub fn iata(&self) -> Option<&str> {
        self.code.as_deref().filter(|_| self.code_is_iata)
    }

    /// Shortest unambiguous label: the code when there is one (`AMS`),
    /// otherwise the name.
    pub fn label(&self) -> &str {
        self.code
            .as_deref()
            .or(self.name.as_deref())
            .or(self.locality.as_deref())
            .unwrap_or("?")
    }

    fn is_empty(&self) -> bool {
        self.name.is_none()
            && self.code.is_none()
            && self.locality.is_none()
            && self.address.is_none()
            && self.coord.is_none()
    }

    /// Whether two places name the same location. The code (an IATA or
    /// station id) is definitive when both sides have one; failing
    /// that, an exact match of locality or name has to do. Used to
    /// spot a connection: you arrive at AMS and depart from AMS.
    pub fn same_as(&self, other: &Place) -> bool {
        fn eq(a: Option<&str>, b: Option<&str>) -> bool {
            match (a, b) {
                (Some(a), Some(b)) => a.eq_ignore_ascii_case(b),
                _ => false,
            }
        }
        eq(self.code.as_deref(), other.code.as_deref())
            || eq(self.locality.as_deref(), other.locality.as_deref())
            || eq(self.name.as_deref(), other.name.as_deref())
    }
}

/// Take a station or terminal name and return just the town, or
/// `None` if there's nothing recognisable to strip. `"Rotterdam
/// Centraal"` becomes `Some("Rotterdam")`; `"Paris Gare du Nord"`
/// becomes `Some("Paris")`; a bare `"Amsterdam"` stays untouched.
///
/// The list of markers is deliberately short. Extractors sometimes
/// spell station names oddly, and it's better to leave an unfamiliar
/// name alone than to slice off the wrong half - `"Rowlands
/// Castle"`, a real place, shouldn't become `"Rowlands"`.
fn strip_station_suffix(name: &str) -> Option<String> {
    // Words that mark the *rest* of the name as a station/terminal
    // qualifier, once the town has been said. Everything before the
    // first hit is the town. Compared case-insensitively; anything
    // punctuated (like `Int'l` or `St.`) is normalised first.
    const MARKERS: &[&str] = &[
        "centraal",
        "central",
        "hbf",
        "hauptbahnhof",
        "gare",
        "estacion",
        "estación",
        "stazione",
        "station",
        "terminal",
        "airport",
        "int'l",
        "intl",
        "international",
        "thameslink",
        "st",
        "midi",
        "zuid",
        "nord",
        "sud",
    ];

    let cleaned: Vec<&str> = name.split_whitespace().collect();
    if cleaned.len() < 2 {
        return None;
    }
    for (i, token) in cleaned.iter().enumerate().skip(1) {
        let norm = token.trim_matches(|c: char| !c.is_alphanumeric());
        if MARKERS.iter().any(|m| norm.eq_ignore_ascii_case(m)) {
            let head = cleaned[..i].join(" ");
            if !head.is_empty() {
                return Some(head);
            }
        }
    }
    None
}

/// A reservation timestamp, which may or may not carry a UTC offset.
///
/// Travel times are inherently local: a flight leaving at 08:00 leaves
/// at 08:00 local whatever the reader's timezone, and many extractors
/// have no offset to give. Keeping the two cases apart means a zoned
/// time can be ordered exactly while a floating one is displayed as
/// written rather than silently shifted.
///
/// `Date` is the third case, and it exists so the renderer doesn't
/// invent precision the booking never had: a check-in given as
/// `2026-05-14` sorts as that day's midnight but must not be shown as
/// "00:00", which reads as a time the hotel told you.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Timestamp {
    Zoned(DateTime<FixedOffset>),
    Floating(NaiveDateTime),
    Date(NaiveDate),
}

impl Timestamp {
    /// The instant to sort and compare by. A floating time is treated
    /// as UTC: without a zone there is nothing better to assume, and
    /// segments of one trip are usually hours apart, far more than the
    /// error this introduces.
    pub fn instant(self) -> DateTime<Utc> {
        match self {
            Timestamp::Zoned(dt) => dt.with_timezone(&Utc),
            Timestamp::Floating(dt) => dt.and_utc(),
            Timestamp::Date(d) => d.and_time(NaiveTime::MIN).and_utc(),
        }
    }

    /// The local wall-clock time, which is what a traveller reads off
    /// a ticket.
    pub fn naive(self) -> NaiveDateTime {
        match self {
            Timestamp::Zoned(dt) => dt.naive_local(),
            Timestamp::Floating(dt) => dt,
            Timestamp::Date(d) => d.and_time(NaiveTime::MIN),
        }
    }

    /// Whether the booking gave a day but no time of day.
    pub fn is_date_only(self) -> bool {
        matches!(self, Timestamp::Date(_))
    }

    pub fn date(self) -> NaiveDate {
        self.naive().date()
    }

    /// The exact moment, with the offset the booking gave. Floating
    /// times and bare dates have none.
    pub fn zoned(self) -> Option<DateTime<FixedOffset>> {
        match self {
            Timestamp::Zoned(dt) => Some(dt),
            Timestamp::Floating(_) | Timestamp::Date(_) => None,
        }
    }
}

impl fmt::Display for Timestamp {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Timestamp::Date(d) => write!(f, "{}", d.format("%Y-%m-%d")),
            _ => write!(f, "{}", self.naive().format("%Y-%m-%d %H:%M")),
        }
    }
}

/// Parse the date-time spellings that reach us through mailsift's
/// extractors: RFC 3339, naive ISO 8601 with or without seconds, and
/// date-only values (which lodging extractors emit for check-in and
/// check-out days).
pub fn parse_timestamp(raw: &str) -> Option<Timestamp> {
    let s = raw.trim();
    if s.is_empty() {
        return None;
    }
    if let Ok(dt) = DateTime::parse_from_rfc3339(s) {
        return Some(Timestamp::Zoned(dt));
    }
    // `2026-04-10T08:00:00Z` without the colon in the offset, and
    // other near-misses chrono's RFC 3339 parser rejects.
    if let Some(trimmed) = s.strip_suffix('Z')
        && let Ok(dt) = DateTime::parse_from_rfc3339(&format!("{trimmed}+00:00"))
    {
        return Some(Timestamp::Zoned(dt));
    }
    for fmt in [
        "%Y-%m-%dT%H:%M:%S%.f",
        "%Y-%m-%dT%H:%M",
        "%Y-%m-%d %H:%M:%S",
    ] {
        if let Ok(dt) = NaiveDateTime::parse_from_str(s, fmt) {
            return Some(Timestamp::Floating(dt));
        }
    }
    // Date-only, as most lodging extractors give check-in and
    // check-out. Kept distinct so it isn't rendered as midnight.
    if let Ok(d) = NaiveDate::parse_from_str(s, "%Y-%m-%d") {
        return Some(Timestamp::Date(d));
    }
    parse_instant_localizable(s)
}

/// Tebi serialises times as the debug representation of its internal
/// `InstantLocalizable` type rather than as ISO 8601. mailsift already
/// understands it on the calendar path; we need it here too or those
/// restaurant bookings lose their start time. The year is two digits
/// and is read as `20YY`.
fn parse_instant_localizable(s: &str) -> Option<Timestamp> {
    let inner = s
        .strip_prefix("InstantLocalizable(instant ")?
        .split_once(',')
        .map(|(head, _)| head)?
        .trim();
    let (date_part, time_part) = inner.strip_suffix('Z')?.split_once('T')?;
    let (year, rest) = date_part.split_once('-')?;
    if year.len() != 2 || !year.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    DateTime::parse_from_rfc3339(&format!("20{year}-{rest}T{time_part}+00:00"))
        .ok()
        .map(Timestamp::Zoned)
}

/// The wire shape of one reservation record, as archived by mailsift.
///
/// Every field is optional and every nested node tolerates being a
/// bare string instead of an object, because that is what extractors
/// actually emit. `@type` drives the mapping to a [`SegmentKind`]; an
/// unrecognised type yields `None` rather than an error, so a future
/// mailsift kind passes through quietly instead of failing a scan.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Record {
    #[serde(rename = "@type", default)]
    type_: Option<String>,
    #[serde(default)]
    reservation_number: Option<Scalar>,
    #[serde(default)]
    reservation_id: Option<Scalar>,
    #[serde(default)]
    identifier: Option<Scalar>,
    #[serde(default)]
    under_name: People,
    #[serde(default)]
    provider: Option<Node>,
    #[serde(default)]
    broker: Option<Node>,
    #[serde(default, deserialize_with = "lenient")]
    reservation_for: For,
    /// Lodging check-in. Most extractors emit the date-only
    /// `checkinDate` spelling instead, so accept both.
    #[serde(default, alias = "checkinDate")]
    checkin_time: Option<Scalar>,
    #[serde(default, alias = "checkoutDate")]
    checkout_time: Option<Scalar>,
    #[serde(default)]
    start_time: Option<Scalar>,
    #[serde(default)]
    end_time: Option<Scalar>,
    #[serde(default)]
    party_size: Option<Scalar>,
    #[serde(default)]
    url: Option<Scalar>,
    /// Schema.org's `Action` or list of actions - vendors use this
    /// to point at "View tickets" or "View booking" pages.
    /// `potentialAction` is the canonical spelling; some extractors
    /// spell it just `action`, so we accept both.
    #[serde(default, alias = "potentialAction")]
    action: Actions,
    /// Gmail's flight markup puts the online check-in page here.
    #[serde(default)]
    checkin_url: Option<Scalar>,
    /// Gmail documents this on the `Flight`; accepted on the
    /// reservation too, in case an extractor flattens it.
    #[serde(default)]
    web_checkin_time: Option<Scalar>,
    #[serde(default)]
    reservation_status: Option<Scalar>,
    #[serde(default)]
    booking_time: Option<Scalar>,
    #[serde(default)]
    ticketed_seat: Option<TicketedSeat>,
    /// `reservedTicket` wraps the seat, ticket number and passenger
    /// name for reservations where those live under a `Ticket` node
    /// (FlixBus, some rail extractors) rather than at the top level.
    #[serde(default)]
    reserved_ticket: ReservedTickets,
    #[serde(default)]
    total_price: Option<Price>,
    /// Alongside a bare-number `totalPrice`; ignored when the price
    /// is a `PriceSpecification` (which carries its own currency).
    #[serde(default)]
    price_currency: Option<Scalar>,
    #[serde(default, rename = "pending:numAdults")]
    num_adults: Option<Scalar>,
    #[serde(default, rename = "wayfare:numRooms")]
    num_rooms: Option<Scalar>,
}

/// The nested `ticketedSeat` node. Every field is optional - some
/// extractors emit just a number, others include coach and class.
#[derive(Debug, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
struct TicketedSeat {
    #[serde(default)]
    seat_number: Option<Scalar>,
    #[serde(default)]
    seat_section: Option<Scalar>,
    #[serde(default)]
    seat_row: Option<Scalar>,
    #[serde(default)]
    seating_type: Option<Scalar>,
}

/// A nested `reservedTicket` node. Only the fields we use downstream
/// are pulled out; the rest of the ticket is left to the raw-JSON
/// view.
#[derive(Debug, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
struct ReservedTicket {
    #[serde(default)]
    ticketed_seat: Option<TicketedSeat>,
    #[serde(default)]
    ticket_token: Option<Scalar>,
    #[serde(default)]
    download_url: Option<Scalar>,
    #[serde(default)]
    print_url: Option<Scalar>,
}

/// `reservedTicket` as one `Ticket` or a list of them: Eurostar lists
/// one per passenger. A ticket of a shape we don't model is skipped
/// rather than taking the booking down with it, as [`lenient`] does
/// for other nested nodes.
#[derive(Debug, Default)]
struct ReservedTickets(Vec<ReservedTicket>);

impl<'de> Deserialize<'de> for ReservedTickets {
    fn deserialize<D>(de: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        let items = match serde_json::Value::deserialize(de)? {
            serde_json::Value::Null => Vec::new(),
            serde_json::Value::Array(items) => items,
            other => vec![other],
        };
        Ok(ReservedTickets(
            items
                .into_iter()
                .filter_map(|item| serde_json::from_value(item).ok())
                .collect(),
        ))
    }
}

/// `totalPrice` may be a `PriceSpecification` object or a bare
/// number; either shape parses here.
#[derive(Debug, Deserialize)]
#[serde(untagged)]
enum Price {
    Spec {
        #[serde(default)]
        price: Option<Scalar>,
        #[serde(default, rename = "priceCurrency")]
        currency: Option<Scalar>,
    },
    Number(serde_json::Number),
    Text(String),
    Other(serde::de::IgnoredAny),
}

impl Price {
    fn resolve(&self, fallback_currency: Option<&str>) -> Option<Money> {
        let (raw, currency) = match self {
            Price::Spec { price, currency } => {
                let amount = scalar(price)?;
                let cur = scalar(currency).or_else(|| fallback_currency.map(str::to_string));
                (amount, cur?)
            }
            Price::Number(n) => (n.to_string(), fallback_currency?.to_string()),
            Price::Text(s) => (s.clone(), fallback_currency?.to_string()),
            Price::Other(_) => return None,
        };
        let amount = raw.trim().parse::<f64>().ok()?;
        Some(Money { amount, currency })
    }
}

/// The nested `reservationFor` node, flattened across every
/// reservation type. Which fields are populated depends on the type;
/// the serde aliases absorb schema.org's per-mode spellings of the
/// same concept (`departureStation` vs `departureBusStop`).
#[derive(Debug, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
struct For {
    #[serde(default)]
    name: Option<Scalar>,
    #[serde(default)]
    flight_number: Option<Scalar>,
    #[serde(default)]
    train_number: Option<Scalar>,
    #[serde(default)]
    bus_number: Option<Scalar>,
    #[serde(default)]
    vehicle_name: Option<Scalar>,
    #[serde(default)]
    airline: Option<Node>,
    /// The vendor of the trip. Schema.org's `provider`, with
    /// `busCompany` accepted as its bus-specific alias — FlixBus and
    /// friends emit that instead.
    #[serde(default, alias = "busCompany")]
    provider: Option<Node>,
    #[serde(
        default,
        alias = "departureStation",
        alias = "departureBusStop",
        alias = "departureBoatTerminal"
    )]
    departure_airport: Option<Node>,
    #[serde(
        default,
        alias = "arrivalStation",
        alias = "arrivalBusStop",
        alias = "arrivalBoatTerminal"
    )]
    arrival_airport: Option<Node>,
    #[serde(default)]
    departure_time: Option<Scalar>,
    #[serde(default)]
    arrival_time: Option<Scalar>,
    #[serde(default)]
    start_date: Option<Scalar>,
    #[serde(default)]
    end_date: Option<Scalar>,
    #[serde(default)]
    door_time: Option<Scalar>,
    #[serde(default)]
    location: Option<Node>,
    #[serde(default)]
    address: Option<Node>,
    /// Coordinates on the `reservationFor` object itself. A
    /// `LodgingBusiness` or a venue is a Place, so it carries its own
    /// `geo` rather than nesting one under `location`.
    #[serde(default)]
    geo: Option<Node>,
    #[serde(default)]
    url: Option<Scalar>,
    #[serde(default, rename = "pending:cabinClass")]
    cabin_class: Option<Scalar>,
    #[serde(default)]
    web_checkin_time: Option<Scalar>,
}

/// A value that ought to be a string but is routinely a number:
/// booking references are often all digits, and flight numbers arrive
/// both ways. Anything else degrades to `None`.
#[derive(Debug, Deserialize)]
#[serde(untagged)]
enum Scalar {
    Text(String),
    Number(serde_json::Number),
    Other(serde::de::IgnoredAny),
}

impl Scalar {
    fn get(&self) -> Option<String> {
        let s = match self {
            Scalar::Text(s) => s.trim().to_string(),
            Scalar::Number(n) => n.to_string(),
            Scalar::Other(_) => return None,
        };
        (!s.is_empty()).then_some(s)
    }
}

fn scalar(v: &Option<Scalar>) -> Option<String> {
    v.as_ref().and_then(Scalar::get)
}

/// First populated scalar from a list of candidates.
fn first(candidates: [&Option<Scalar>; 4]) -> Option<String> {
    candidates.into_iter().find_map(scalar)
}

/// A list of people the booking is for, as they arrive in `underName`.
/// schema.org permits one Person or an array of them, and extractors
/// use both shapes; we accept either and also a bare string.
#[derive(Debug, Default)]
struct People(Vec<String>);

impl<'de> Deserialize<'de> for People {
    fn deserialize<D>(de: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        let value = serde_json::Value::deserialize(de)?;
        let nodes: Vec<Node> = match value {
            serde_json::Value::Null => return Ok(People::default()),
            serde_json::Value::Array(items) => items
                .into_iter()
                .filter_map(|item| serde_json::from_value::<Node>(item).ok())
                .collect(),
            other => serde_json::from_value::<Node>(other)
                .map(|n| vec![n])
                .unwrap_or_default(),
        };
        let names: Vec<String> = nodes.iter().filter_map(Node::name).collect();
        Ok(People(names))
    }
}

/// `action` / `potentialAction` from schema.org. May be a single
/// object or an array; each entry is a `ViewAction` (or similar)
/// with a `name` and either a `url` scalar or a `target` list. We
/// collect every https URL we can find and pair it with the
/// action's name. A `CheckInAction` is set aside in `checkin`, since
/// it is shown as its own link rather than as a generic one.
#[derive(Debug, Default)]
struct Actions {
    links: Vec<Action>,
    checkin: Option<String>,
}

impl<'de> Deserialize<'de> for Actions {
    fn deserialize<D>(de: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        let value = serde_json::Value::deserialize(de)?;
        let items = match value {
            serde_json::Value::Null => return Ok(Actions::default()),
            serde_json::Value::Array(items) => items,
            other => vec![other],
        };
        let mut out = Actions::default();
        for item in items {
            let Ok(node) = serde_json::from_value::<ActionNode>(item) else {
                continue;
            };
            if node.type_.as_deref() == Some("CheckInAction") {
                out.checkin = out.checkin.or_else(|| node.urls().into_iter().next());
                continue;
            }
            let name = scalar(&node.name);
            for url in node.urls() {
                out.links.push(Action {
                    name: name.clone(),
                    url,
                });
            }
        }
        Ok(out)
    }
}

/// One entry in an `action` / `potentialAction` payload. The URL
/// lives either at `url` (a scalar) or `target` (a scalar or a list
/// of scalars, some of which may be app-scheme URLs we ignore).
#[derive(Debug, Deserialize, Default)]
struct ActionNode {
    #[serde(rename = "@type", default)]
    type_: Option<String>,
    #[serde(default)]
    name: Option<Scalar>,
    #[serde(default)]
    url: Option<Scalar>,
    #[serde(default)]
    target: Option<serde_json::Value>,
}

impl ActionNode {
    /// Every https URL this action carries. `target` is picked apart
    /// as either a bare string or a list; anything else is dropped.
    fn urls(&self) -> Vec<String> {
        let mut out: Vec<String> = Vec::new();
        if let Some(url) = scalar(&self.url).filter(|s| is_http_url(s)) {
            out.push(url);
        }
        match &self.target {
            Some(serde_json::Value::String(s)) => {
                if is_http_url(s) && !out.iter().any(|u| u == s) {
                    out.push(s.clone());
                }
            }
            Some(serde_json::Value::Array(items)) => {
                for item in items {
                    if let serde_json::Value::String(s) = item
                        && is_http_url(s)
                        && !out.iter().any(|u| u == s)
                    {
                        out.push(s.clone());
                    }
                }
            }
            _ => {}
        }
        out
    }
}

/// The "city, country" of an address given as one comma-separated
/// string, for a summary line that shouldn't carry the street.
///
/// These run street-first and country-last, with the postcode just
/// before the country ("Bizetlaan 1, Zuidwest, Utrecht, 3533 KC,
/// Netherlands"). So the country is the last part and the city is
/// the last part before the postcode - which skips the borough when
/// there is one, and copes with the postcode being fused onto the
/// city ("4783 Saint-Vith") by trimming it off.
fn flat_address_location(address: &str) -> Option<String> {
    let parts: Vec<&str> = address
        .split(',')
        .map(str::trim)
        .filter(|p| !p.is_empty())
        .collect();
    // Street plus one other part is the least that can carry a city.
    if parts.len() < 2 {
        return None;
    }
    let (country, rest) = parts.split_last()?;
    // Everything before the country, minus any standalone postcode,
    // and never the street - which is the first part.
    let city = rest
        .iter()
        .skip(1)
        .rev()
        .find(|p| !is_postcode(p))
        .map(|p| strip_leading_postcode(p));
    match city {
        Some(city) if !city.is_empty() => Some(format!("{city}, {country}")),
        _ => Some(country.to_string()),
    }
}

/// Drop a postcode that shares its part with the city, as Belgian
/// and Norwegian addresses spell it ("4783 Saint-Vith").
fn strip_leading_postcode(part: &str) -> &str {
    match part.split_once(' ') {
        Some((head, tail)) if is_postcode(head) && !tail.trim().is_empty() => tail.trim(),
        _ => part,
    }
}

/// True for an address part that is a postcode rather than a place:
/// it has a digit in it and no lower-case letters, which covers
/// "3512 BL", "0159", "SW1A 1AA" and "75008" without catching a
/// place name.
fn is_postcode(part: &str) -> bool {
    part.chars().any(|c| c.is_ascii_digit())
        && !part.chars().any(|c| c.is_lowercase())
        && part
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c.is_whitespace() || c == '-')
}

/// Expand a two-letter country code to its display name, leaving
/// anything else alone. Reservations spell the country either way
/// ("HR" or "Croatia"), and the long form is what reads well in a
/// summary line.
fn country_name(raw: &str) -> String {
    match raw.len() == 2 {
        true => crate::country::Country::from_alpha2(raw)
            .map(|c| c.display.to_string())
            .unwrap_or_else(|| raw.to_string()),
        false => raw.to_string(),
    }
}

/// True for the only URL schemes we will ever put in an `href`.
/// Anything else (`javascript:`, `data:`) is dropped rather than
/// rendered.
pub fn is_http_url<S: AsRef<str>>(s: S) -> bool {
    let s = s.as_ref();
    s.starts_with("https://") || s.starts_with("http://")
}

/// A schema.org node: a `Place`, `Organization`, `Person` or
/// `Airport`. May be given as a bare string, and the `Other` arm keeps
/// an unexpected array or number from failing the whole record.
///
/// `Object` is deserialised through [`object_only`] rather than
/// directly: serde fills a struct from a JSON *array* positionally, so
/// `["Ann", "Bob"]` in `underName` would otherwise deserialise to a
/// node named Ann with Bob as its IATA code. An array of names is a
/// shape we don't model here (see [`People`] for the underName path),
/// and it has to reach `Other`.
#[derive(Debug, Deserialize)]
#[serde(untagged)]
enum Node {
    Text(String),
    #[serde(deserialize_with = "object_only")]
    Object(Box<NodeFields>),
    Other(serde::de::IgnoredAny),
}

/// Deserialise a node's fields, rejecting anything that isn't a JSON
/// object so the untagged enum falls through to the next arm.
fn object_only<'de, D>(de: D) -> Result<Box<NodeFields>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    use serde::de::Error as _;
    match serde_json::Value::deserialize(de)? {
        v @ serde_json::Value::Object(_) => serde_json::from_value(v)
            .map(Box::new)
            .map_err(D::Error::custom),
        _ => Err(D::Error::custom("not an object")),
    }
}

#[derive(Debug, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
struct NodeFields {
    #[serde(default)]
    name: Option<Scalar>,
    #[serde(default)]
    email: Option<Scalar>,
    #[serde(default)]
    iata_code: Option<Scalar>,
    #[serde(default)]
    identifier: Option<Scalar>,
    #[serde(default)]
    address: Option<Node>,
    #[serde(default)]
    address_locality: Option<Scalar>,
    #[serde(default)]
    address_region: Option<Scalar>,
    #[serde(default)]
    address_country: Option<Scalar>,
    #[serde(default)]
    street_address: Option<Scalar>,
    #[serde(default)]
    postal_code: Option<Scalar>,
    #[serde(default)]
    location: Option<Node>,
    #[serde(default)]
    geo: Option<Node>,
    #[serde(default)]
    latitude: Option<Scalar>,
    #[serde(default)]
    longitude: Option<Scalar>,
}

impl Node {
    fn name(&self) -> Option<String> {
        match self {
            Node::Text(s) => {
                let t = s.trim();
                (!t.is_empty()).then(|| t.to_string())
            }
            // A Person identified only by email carries no name;
            // fall back to the address so the traveller is still
            // recorded, and so it can be matched against the
            // configured addresses.
            Node::Object(o) => scalar(&o.name).or_else(|| scalar(&o.email)),
            Node::Other(_) => None,
        }
    }

    /// Short code: an airport's IATA code, or a station identifier.
    fn code(&self) -> Option<String> {
        match self {
            Node::Object(o) => scalar(&o.iata_code).or_else(|| scalar(&o.identifier)),
            _ => None,
        }
    }

    /// Render the node as a postal address line. A bare string node is
    /// already one; an object is joined from its parts.
    fn address_line(&self) -> Option<String> {
        match self {
            Node::Text(s) => {
                let t = s.trim();
                (!t.is_empty()).then(|| t.to_string())
            }
            Node::Object(o) => {
                let parts: Vec<String> = [
                    &o.street_address,
                    &o.postal_code,
                    &o.address_locality,
                    &o.address_region,
                    &o.address_country,
                ]
                .into_iter()
                .filter_map(scalar)
                .collect();
                (!parts.is_empty()).then(|| parts.join(", "))
            }
            Node::Other(_) => None,
        }
    }

    fn locality(&self) -> Option<String> {
        match self {
            Node::Object(o) => scalar(&o.address_locality).or_else(|| {
                o.address
                    .as_ref()
                    .and_then(Node::locality)
                    .or_else(|| o.location.as_ref().and_then(Node::locality))
            }),
            _ => None,
        }
    }

    /// The postal code, looked up the same way as [`Node::locality`].
    fn postal_code(&self) -> Option<String> {
        match self {
            Node::Object(o) => scalar(&o.postal_code).or_else(|| {
                o.address
                    .as_ref()
                    .and_then(Node::postal_code)
                    .or_else(|| o.location.as_ref().and_then(Node::postal_code))
            }),
            _ => None,
        }
    }

    /// The country, looked up the same way as [`Node::locality`].
    fn country(&self) -> Option<String> {
        match self {
            Node::Object(o) => scalar(&o.address_country).or_else(|| {
                o.address
                    .as_ref()
                    .and_then(Node::country)
                    .or_else(|| o.location.as_ref().and_then(Node::country))
            }),
            _ => None,
        }
    }

    /// A `(lat, lon)` pair extracted from the node's own `latitude` and
    /// `longitude` (which is what a `GeoCoordinates` object looks like),
    /// or from a nested `geo`, `location`, or `address` block. Missing,
    /// non-numeric, out-of-range or NaN values yield `None`.
    fn coord(&self) -> Option<Coord> {
        match self {
            Node::Object(o) => match (parse_deg(&o.latitude), parse_deg(&o.longitude)) {
                (Some(lat), Some(lon))
                    if (-90.0..=90.0).contains(&lat) && (-180.0..=180.0).contains(&lon) =>
                {
                    Some(Coord { lat, lon })
                }
                _ => o
                    .geo
                    .as_ref()
                    .and_then(Node::coord)
                    .or_else(|| o.location.as_ref().and_then(Node::coord))
                    .or_else(|| o.address.as_ref().and_then(Node::coord)),
            },
            _ => None,
        }
    }

    /// Collapse the node into a [`Place`], following one level of
    /// nesting into `address` / `location` for the fields that
    /// commonly live there.
    fn place(&self) -> Place {
        let nested_address = match self {
            Node::Object(o) => o
                .address
                .as_ref()
                .and_then(Node::address_line)
                .or_else(|| o.location.as_ref().and_then(Node::address_line)),
            _ => None,
        };
        Place {
            name: self.name(),
            code: self.code(),
            code_is_iata: matches!(self, Node::Object(o) if scalar(&o.iata_code).is_some()),
            locality: self.locality(),
            country: self.country(),
            postal_code: self.postal_code(),
            address: nested_address.or_else(|| match self {
                // A bare-string node is an address only when it isn't
                // already serving as the name.
                Node::Text(_) => None,
                _ => self.address_line(),
            }),
            coord: self.coord(),
        }
    }
}

/// Parse a `latitude` or `longitude` scalar as decimal degrees. Both a
/// JSON number and a numeric string are accepted, since extractors have
/// used both. Rejects NaN and infinities.
fn parse_deg(s: &Option<Scalar>) -> Option<f64> {
    let value: f64 = match s.as_ref()? {
        Scalar::Number(n) => n.as_f64()?,
        Scalar::Text(t) => t.trim().parse().ok()?,
        Scalar::Other(_) => return None,
    };
    value.is_finite().then_some(value)
}

/// Deserialise a nested node into `For`, falling back to the empty
/// struct for shapes we don't model. Keeps one odd value from sinking
/// an otherwise-usable booking.
fn lenient<'de, D>(de: D) -> Result<For, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let value = serde_json::Value::deserialize(de)?;
    Ok(serde_json::from_value(value).unwrap_or_default())
}

fn kind_for(type_: &str) -> Option<SegmentKind> {
    match type_ {
        "FlightReservation" => Some(SegmentKind::Flight),
        "TrainReservation" => Some(SegmentKind::Train),
        "BusReservation" => Some(SegmentKind::Bus),
        "BoatReservation" => Some(SegmentKind::Boat),
        "LodgingReservation" => Some(SegmentKind::Lodging),
        "EventReservation" => Some(SegmentKind::Event),
        "FoodEstablishmentReservation" => Some(SegmentKind::Food),
        _ => None,
    }
}

/// Split a document into its legs. Extractors emitting JSON-LD
/// sometimes wrap even a single booking in an array, and mailsift
/// files each leg separately, so both shapes reach us.
fn legs(doc: serde_json::Value) -> Vec<serde_json::Value> {
    match doc {
        serde_json::Value::Array(items) => items,
        other => vec![other],
    }
}

/// Parse an archived reservation document into segments.
///
/// Legs whose `@type` we don't recognise, and legs with no usable
/// start time, are skipped: neither can be placed on a timeline.
pub fn parse(doc: &serde_json::Value) -> Vec<Segment> {
    legs(doc.clone())
        .into_iter()
        .filter_map(|leg| serde_json::from_value::<Record>(leg).ok())
        .filter_map(segment_from)
        .collect()
}

fn segment_from(r: Record) -> Option<Segment> {
    let kind = kind_for(r.type_.as_deref()?)?;

    let status = scalar(&r.reservation_status);
    let cancelled = status.as_deref().is_some_and(is_cancelled_status);
    let booking_time = scalar(&r.booking_time).and_then(|raw| {
        let parsed = parse_timestamp(&raw);
        if parsed.is_none() {
            tracing::debug!(raw, "bookingTime wayfare can't parse");
        }
        parsed
    });

    let f = r.reservation_for;

    // Each kind keeps its times in a different pair of fields, and
    // several accept aliases. Resolve both ends here so the rest of
    // the mapping is kind-independent.
    let (start_raw, end_raw) = match kind {
        SegmentKind::Lodging => (
            first([&r.checkin_time, &f.start_date, &r.start_time, &NONE]),
            first([&r.checkout_time, &f.end_date, &r.end_time, &NONE]),
        ),
        SegmentKind::Event => (
            first([&f.start_date, &f.door_time, &r.start_time, &NONE]),
            first([&f.end_date, &r.end_time, &NONE, &NONE]),
        ),
        SegmentKind::Food => (
            first([&r.start_time, &f.start_date, &NONE, &NONE]),
            first([&r.end_time, &f.end_date, &NONE, &NONE]),
        ),
        _ => (
            first([&f.departure_time, &r.start_time, &NONE, &NONE]),
            first([&f.arrival_time, &r.end_time, &NONE, &NONE]),
        ),
    };

    let start = parse_timestamp(&start_raw?)?;
    let end = end_raw.as_deref().and_then(parse_timestamp);

    // Where the segment happens. Travel has two ends; a stay, event or
    // meal has one, which may be given as `reservationFor` itself or
    // nested under `location`.
    let (origin, destination) = if kind.is_travel() {
        (
            f.departure_airport.as_ref().map(Node::place),
            f.arrival_airport.as_ref().map(Node::place),
        )
    } else {
        let mut place = Place {
            name: scalar(&f.name),
            ..Default::default()
        };
        for node in [f.location.as_ref(), f.address.as_ref(), f.geo.as_ref()]
            .into_iter()
            .flatten()
        {
            let extra = node.place();
            place.name = place.name.or(extra.name);
            if place.code.is_none() {
                place.code = extra.code;
                place.code_is_iata = extra.code_is_iata;
            }
            place.locality = place.locality.or(extra.locality);
            place.country = place.country.or(extra.country);
            place.address = place.address.or(extra.address);
            place.postal_code = place.postal_code.or(extra.postal_code);
            place.coord = place.coord.or(extra.coord);
        }
        // An `address` given as one bare string is an address, not a
        // name. `Node::place` treats a lone string as a name, since
        // that is right everywhere else, so fill it in here where we
        // know what the field meant.
        if place.address.is_none()
            && let Some(Node::Text(flat)) = f.address.as_ref()
        {
            let flat = flat.trim();
            if !flat.is_empty() {
                place.address = Some(flat.to_string());
            }
        }
        (Some(place), None)
    };

    let provider = [
        f.airline.as_ref(),
        f.provider.as_ref(),
        r.provider.as_ref(),
        r.broker.as_ref(),
    ]
    .into_iter()
    .flatten()
    .find_map(Node::name)
    .or_else(|| match kind.is_travel() {
        // For a stay or a meal the venue name is the provider.
        false => origin.as_ref().and_then(|p| p.name.clone()),
        true => None,
    });

    let provider_code = [f.airline.as_ref(), f.provider.as_ref()]
        .into_iter()
        .flatten()
        .find_map(Node::code);

    // For an event, the thing you're going to see is the headline; for
    // a meal, the party size is the useful extra.
    let detail = match kind {
        SegmentKind::Event => scalar(&f.name),
        SegmentKind::Food => scalar(&r.party_size).map(|p| match p.parse::<u64>() {
            Ok(1) => "1 person".to_string(),
            Ok(n) => format!("{n} people"),
            Err(_) => p,
        }),
        _ => None,
    };

    // With a ticket per passenger, the first seat stands for the
    // booking, as the top-level `ticketedSeat` would.
    let seat_source = r.ticketed_seat.as_ref().or_else(|| {
        r.reserved_ticket
            .0
            .iter()
            .find_map(|t| t.ticketed_seat.as_ref())
    });
    let checkin_url = scalar(&r.checkin_url)
        .filter(|u| is_http_url(u))
        .or(r.action.checkin);
    let (mut actions, barcodes, ticket_urls) = ticket_links(&r.action.links, &r.reserved_ticket.0);
    // The check-in page gets its own link; a vendor that also lists it
    // as a plain action shouldn't make it show twice.
    actions.retain(|a| Some(&a.url) != checkin_url.as_ref());
    let checkin_opens =
        first([&f.web_checkin_time, &r.web_checkin_time, &NONE, &NONE]).and_then(|raw| {
            let parsed = parse_timestamp(&raw);
            if parsed.is_none() {
                tracing::debug!(raw, "webCheckinTime wayfare can't parse");
            }
            parsed
        });
    let seat = seat_source.and_then(|s| {
        let seat = Seat {
            number: scalar(&s.seat_number),
            section: scalar(&s.seat_section),
            row: scalar(&s.seat_row),
            class: scalar(&s.seating_type),
        };
        (!seat.is_empty()).then_some(seat)
    });

    let cabin = scalar(&f.cabin_class);

    let price = r
        .total_price
        .as_ref()
        .and_then(|p| p.resolve(scalar(&r.price_currency).as_deref()));

    let num_adults = scalar(&r.num_adults).and_then(|s| s.parse().ok());
    let num_rooms = scalar(&r.num_rooms).and_then(|s| s.parse().ok());

    Some(Segment {
        // Filled in by the store, which is what knows the path.
        source: String::new(),
        kind,
        reservation_number: first([
            &r.reservation_number,
            &r.reservation_id,
            &r.identifier,
            &NONE,
        ]),
        provider,
        under_name: r.under_name.0,
        code: first([
            &f.flight_number,
            &f.train_number,
            &f.bus_number,
            &f.vehicle_name,
        ]),
        provider_code,
        start,
        end,
        origin: origin.filter(|p| !p.is_empty()),
        destination: destination.filter(|p| !p.is_empty()),
        detail,
        url: first([&r.url, &f.url, &NONE, &NONE])
            .filter(|u| u.starts_with("https://") || u.starts_with("http://")),
        seat,
        cabin,
        price,
        num_adults,
        num_rooms,
        actions,
        barcodes,
        ticket_urls,
        cancelled,
        status,
        booking_time,
        checkin_url,
        checkin_opens,
    })
}

/// The booking's actions plus each ticket's download and print links,
/// the barcodes its tokens carry and the tickets they link to. A link
/// already among the actions isn't repeated.
fn ticket_links(
    actions: &[Action],
    tickets: &[ReservedTicket],
) -> (Vec<Action>, Vec<Barcode>, Vec<String>) {
    let mut actions = actions.to_vec();
    let mut barcodes = Vec::new();
    let mut ticket_urls: Vec<String> = Vec::new();
    let mut add_link = |name: &str, url: String| {
        if !actions.iter().any(|a| a.url == url) {
            actions.push(Action {
                name: Some(name.to_string()),
                url,
            });
        }
    };
    for ticket in tickets {
        let web = |v: &Option<Scalar>| {
            scalar(v).filter(|u| u.starts_with("https://") || u.starts_with("http://"))
        };
        if let Some(url) = web(&ticket.download_url) {
            add_link("Download ticket", url);
        }
        if let Some(url) = web(&ticket.print_url) {
            add_link("Print ticket", url);
        }
        match scalar(&ticket.ticket_token)
            .as_deref()
            .and_then(parse_token)
        {
            Some(Token::Link(url)) if !ticket_urls.contains(&url) => ticket_urls.push(url),
            Some(Token::Link(_)) => {}
            Some(Token::Barcode(b)) if !barcodes.contains(&b) => barcodes.push(b),
            Some(Token::Barcode(_)) => {}
            None => {
                if let Some(raw) = scalar(&ticket.ticket_token) {
                    tracing::debug!(
                        prefix = raw.split(':').next().unwrap_or(""),
                        "ticketToken in a format wayfare can't show"
                    );
                }
            }
        }
    }
    (actions, barcodes, ticket_urls)
}

/// Trim `http://schema.org/ReservationConfirmed` down to the
/// human-friendly tail ("Confirmed"). Any other value passes through
/// unchanged.
pub fn reservation_status_label(raw: &str) -> String {
    let tail = raw.rsplit('/').next().unwrap_or(raw);
    tail.strip_prefix("Reservation").unwrap_or(tail).to_string()
}

/// Whether a `reservationStatus` value means the booking is off.
///
/// schema.org spells the status as a URL; extractors also emit the
/// bare name and plain-English spellings. The vocabulary is open, so
/// anything unrecognised reads as not cancelled.
fn is_cancelled_status(status: &str) -> bool {
    let name = ["http://schema.org/", "https://schema.org/"]
        .iter()
        .find_map(|prefix| strip_prefix_ignore_case(status, prefix))
        .unwrap_or(status);
    ["ReservationCancelled", "Cancelled", "Canceled"]
        .iter()
        .any(|c| name.eq_ignore_ascii_case(c))
}

fn strip_prefix_ignore_case<'a>(s: &'a str, prefix: &str) -> Option<&'a str> {
    let head = s.get(..prefix.len())?;
    head.eq_ignore_ascii_case(prefix)
        .then(|| &s[prefix.len()..])
}

/// Padding for [`first`]'s fixed-size candidate list, so callers with
/// fewer than four candidates don't need a second helper.
const NONE: Option<Scalar> = None;

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn one(v: serde_json::Value) -> Segment {
        let mut segments = parse(&v);
        assert_eq!(segments.len(), 1, "expected exactly one segment");
        segments.pop().unwrap()
    }

    #[test]
    fn flight_reads_route_and_times() {
        let s = one(json!({
            "@type": "FlightReservation",
            "reservationNumber": "XK9P2R",
            "underName": {"name": "Jelmer Vernooij"},
            "reservationFor": {
                "flightNumber": "1023",
                "airline": {"iataCode": "KL", "name": "KLM"},
                "departureAirport": {"iataCode": "AMS", "address": {"addressLocality": "Amsterdam"}},
                "arrivalAirport": {"iataCode": "LIS", "address": {"addressLocality": "Lisbon"}},
                "departureTime": "2026-05-14T07:25:00+02:00",
                "arrivalTime": "2026-05-14T09:50:00+01:00"
            }
        }));
        assert_eq!(s.kind, SegmentKind::Flight);
        assert_eq!(s.summary(), "KL1023: AMS to LIS");
        assert_eq!(s.reservation_number.as_deref(), Some("XK9P2R"));
        assert_eq!(s.under_name, vec!["Jelmer Vernooij".to_string()]);
        assert_eq!(s.provider.as_deref(), Some("KLM"));
        assert_eq!(s.locality(), Some("Lisbon"));
        assert_eq!(s.start.naive().to_string(), "2026-05-14 07:25:00");
        assert_eq!(s.end.unwrap().naive().to_string(), "2026-05-14 09:50:00");
    }

    /// Most lodging extractors emit `checkinDate` / `checkoutDate`
    /// rather than schema.org's `checkinTime` / `checkoutTime`.
    /// Missing the aliases dropped every hotel from every trip.
    #[test]
    fn lodging_accepts_date_aliases() {
        let s = one(json!({
            "@type": "LodgingReservation",
            "reservationNumber": "H-55120",
            "checkinDate": "2026-05-14",
            "checkoutDate": "2026-05-18",
            "reservationFor": {
                "name": "Hotel Alegria",
                "address": {
                    "streetAddress": "Rua Garrett 12",
                    "addressLocality": "Lisbon",
                    "addressCountry": "Portugal"
                }
            }
        }));
        assert_eq!(s.kind, SegmentKind::Lodging);
        assert_eq!(s.summary(), "Stay at Hotel Alegria in Lisbon, Portugal");
        assert_eq!(
            s.start.date(),
            NaiveDate::from_ymd_opt(2026, 5, 14).unwrap()
        );
        assert_eq!(
            s.end.unwrap().date(),
            NaiveDate::from_ymd_opt(2026, 5, 18).unwrap()
        );
        assert_eq!(s.locality(), Some("Lisbon"));
        assert_eq!(
            s.origin.unwrap().address.as_deref(),
            Some("Rua Garrett 12, Lisbon, Portugal")
        );
    }

    #[test]
    fn a_flight_lasts_between_its_instants() {
        let s = one(json!({
            "@type": "FlightReservation",
            "reservationFor": {
                "departureAirport": {"iataCode": "AMS"},
                "arrivalAirport": {"iataCode": "LIS"},
                "departureTime": "2026-05-14T07:25:00+02:00",
                "arrivalTime": "2026-05-14T09:50:00+01:00"
            }
        }));
        assert_eq!(s.length(), Some(Length::Timed(Duration::minutes(205))));
    }

    #[test]
    fn a_stay_lasts_nights() {
        let s = one(json!({
            "@type": "LodgingReservation",
            "checkinTime": "2026-05-14T15:00:00",
            "checkoutTime": "2026-05-18T11:00:00",
            "reservationFor": {"name": "Hotel Alegria"}
        }));
        assert_eq!(s.length(), Some(Length::Nights(4)));
    }

    #[test]
    fn a_length_needs_times_in_order() {
        let mut s = one(json!({
            "@type": "EventReservation",
            "reservationFor": {
                "name": "Beethoven 9",
                "startDate": "2026-05-16T20:00:00",
                "endDate": "2026-05-16"
            }
        }));
        assert_eq!(s.length(), None);
        s.end = None;
        assert_eq!(s.length(), None);
        s.end = parse_timestamp("2026-05-16T19:00:00");
        assert_eq!(s.length(), None);
        s.end = parse_timestamp("2026-05-16T22:15:00");
        assert_eq!(s.length(), Some(Length::Timed(Duration::minutes(135))));
    }

    /// A hotel is itself a Place, so its coordinates sit on
    /// `reservationFor` rather than under a nested `location`.
    #[test]
    fn a_lodging_carries_its_own_coordinates() {
        let s = one(json!({
            "@type": "LodgingReservation",
            "reservationNumber": "B-771",
            "checkinDate": "2026-05-15",
            "checkoutDate": "2026-05-16",
            "reservationFor": {
                "@type": "LodgingBusiness",
                "name": "Hotel Bellevue",
                "geo": {"@type": "GeoCoordinates", "latitude": 38.7107, "longitude": -9.1355}
            }
        }));
        let coord = s.origin.unwrap().coord.expect("hotel coordinates");
        assert_eq!(coord.lat, 38.7107);
        assert_eq!(coord.lon, -9.1355);
    }

    /// Schema.org spells coordinates as a nested `geo` object; the
    /// station or venue reads as a Place whose coord matches.
    #[test]
    fn coordinates_come_through_a_geo_block() {
        let s = one(json!({
            "@type": "TrainReservation",
            "reservationNumber": "ES-2200",
            "reservationFor": {
                "trainNumber": "9114",
                "departureStation": {
                    "name": "London St Pancras",
                    "geo": {"@type": "GeoCoordinates", "latitude": 51.5322, "longitude": -0.1265}
                },
                "arrivalStation": {
                    "name": "Paris Gare du Nord",
                    "geo": {"latitude": "48.8809", "longitude": "2.3553"}
                },
                "departureTime": "2026-07-01T09:01:00+01:00",
                "arrivalTime": "2026-07-01T12:20:00+02:00"
            }
        }));
        let origin = s.origin.unwrap().coord.unwrap();
        assert_eq!(origin.lat, 51.5322);
        assert_eq!(origin.lon, -0.1265);
        let destination = s.destination.unwrap().coord.unwrap();
        assert_eq!(destination.lat, 48.8809);
        assert_eq!(destination.lon, 2.3553);
    }

    /// A station identifier can collide with an IATA code - NS calls
    /// Amsterdam Centraal "ASD", which is also an airport in the
    /// Bahamas - so only an `iataCode` makes a place an airport.
    #[test]
    fn a_station_identifier_is_not_an_airport_code() {
        let s = one(json!({
            "@type": "TrainReservation",
            "reservationNumber": "NS-1",
            "reservationFor": {
                "trainNumber": "1234",
                "departureStation": {"name": "Amsterdam Centraal", "identifier": "ASD"},
                "arrivalStation": {"name": "Utrecht Centraal", "identifier": "UT"},
                "departureTime": "2026-07-01T09:00:00+02:00",
                "arrivalTime": "2026-07-01T09:30:00+02:00"
            }
        }));
        let origin = s.origin.unwrap();
        assert_eq!(origin.code.as_deref(), Some("ASD"));
        assert_eq!(origin.iata(), None);
        let snapshot = crate::geocode::Snapshot::default();
        assert_eq!(crate::map::coord_of(&origin, &snapshot), None);
        assert_eq!(crate::country::country_of(&origin), None);
        let keys: Vec<String> = crate::geocode::queries_for(&origin)
            .iter()
            .map(crate::geocode::Query::key)
            .collect();
        assert_eq!(keys, ["amsterdam centraal"]);
    }

    #[test]
    fn an_iata_code_is_an_airport_code() {
        let s = one(json!({
            "@type": "FlightReservation",
            "reservationNumber": "KL-1",
            "reservationFor": {
                "flightNumber": "100",
                "departureAirport": {"iataCode": "AMS"},
                "arrivalAirport": {"iataCode": "LIS"},
                "departureTime": "2026-07-01T09:00:00+02:00",
                "arrivalTime": "2026-07-01T11:00:00+01:00"
            }
        }));
        assert_eq!(s.origin.unwrap().iata(), Some("AMS"));
    }

    /// The postal code is kept on its own, for the geocoder.
    #[test]
    fn a_lodging_keeps_its_postal_code() {
        let s = one(json!({
            "@type": "LodgingReservation",
            "reservationNumber": "H-1",
            "reservationFor": {
                "name": "Hotel Alegria",
                "address": {
                    "streetAddress": "Rua Garrett 12",
                    "postalCode": "1200-203",
                    "addressLocality": "Lisbon",
                    "addressCountry": "PT"
                }
            },
            "checkinTime": "2026-07-01T15:00:00+01:00",
            "checkoutTime": "2026-07-03T11:00:00+01:00"
        }));
        let place = s.origin.unwrap();
        assert_eq!(place.postal_code.as_deref(), Some("1200-203"));
        assert_eq!(
            place.address.as_deref(),
            Some("Rua Garrett 12, 1200-203, Lisbon, PT")
        );
    }

    /// For a hotel, `geo` sits under `location`; the compose loop
    /// folds it into the top-level Place alongside name and address.
    #[test]
    fn a_hotel_geo_under_location_is_folded_in() {
        let s = one(json!({
            "@type": "LodgingReservation",
            "reservationNumber": "H-9001",
            "checkinDate": "2026-05-14",
            "checkoutDate": "2026-05-18",
            "reservationFor": {
                "name": "Hotel Alegria",
                "location": {
                    "address": {"addressLocality": "Lisbon"},
                    "geo": {"latitude": 38.7167, "longitude": -9.1393}
                }
            }
        }));
        let coord = s.origin.unwrap().coord.unwrap();
        assert_eq!(coord.lat, 38.7167);
        assert_eq!(coord.lon, -9.1393);
    }

    /// Nonsensical values are dropped rather than propagated: they'd
    /// place a marker in the wrong hemisphere at best, off the map at
    /// worst.
    #[test]
    fn out_of_range_or_non_numeric_coordinates_are_dropped() {
        let s = one(json!({
            "@type": "TrainReservation",
            "reservationFor": {
                "departureStation": {
                    "name": "Nowhere",
                    "geo": {"latitude": 200.0, "longitude": 0.0}
                },
                "arrivalStation": {
                    "name": "Elsewhere",
                    "geo": {"latitude": "N/A", "longitude": "N/A"}
                },
                "departureTime": "2026-07-01T09:00:00",
                "arrivalTime": "2026-07-01T12:00:00"
            }
        }));
        assert_eq!(s.origin.unwrap().coord, None);
        assert_eq!(s.destination.unwrap().coord, None);
    }

    #[test]
    fn train_reads_station_names_and_operator() {
        let s = one(json!({
            "@type": "TrainReservation",
            "reservationNumber": "NS-4410",
            "reservationFor": {
                "trainNumber": "IC 848",
                "provider": {"name": "NS"},
                "departureStation": {"name": "Utrecht Centraal"},
                "arrivalStation": {"name": "Berlin Hbf"},
                "departureTime": "2026-06-10T08:02:00",
                "arrivalTime": "2026-06-10T14:47:00"
            }
        }));
        assert_eq!(s.kind, SegmentKind::Train);
        assert_eq!(s.summary(), "IC 848: Utrecht Centraal to Berlin Hbf");
        assert_eq!(s.provider.as_deref(), Some("NS"));
    }

    #[test]
    fn food_renders_party_size_and_tebi_timestamp() {
        let s = one(json!({
            "@type": "FoodEstablishmentReservation",
            "reservationNumber": "TB-7781",
            "startTime": "InstantLocalizable(instant 26-05-15T19:30:00Z, timeZone=Europe/Lisbon, style=ShortDateTime)",
            "partySize": 2,
            "reservationFor": {"@type": "FoodEstablishment", "name": "Taberna Real"}
        }));
        assert_eq!(s.kind, SegmentKind::Food);
        assert_eq!(s.summary(), "Taberna Real (2 people)");
        assert_eq!(s.start.naive().to_string(), "2026-05-15 19:30:00");
    }

    #[test]
    fn food_party_size_of_one_is_singular() {
        let s = one(json!({
            "@type": "FoodEstablishmentReservation",
            "startTime": "2026-01-02T19:00:00Z",
            "partySize": 1,
            "reservationFor": {"name": "Diner"}
        }));
        assert_eq!(s.summary(), "Diner (1 person)");
    }

    #[test]
    fn event_uses_its_name_and_venue() {
        let s = one(json!({
            "@type": "EventReservation",
            "reservationNumber": "E-1",
            "reservationFor": {
                "name": "Beethoven 9",
                "startDate": "2026-05-16T20:00:00",
                "location": {"name": "Coliseu", "address": {"addressLocality": "Lisbon"}}
            }
        }));
        assert_eq!(s.kind, SegmentKind::Event);
        assert_eq!(s.summary(), "Beethoven 9");
        assert_eq!(s.locality(), Some("Lisbon"));
    }

    #[test]
    fn cancelled_reservation_is_kept_and_marked() {
        let v = json!({
            "@type": "FlightReservation",
            "reservationNumber": "ZZ0000",
            "reservationStatus": "http://schema.org/ReservationCancelled",
            "reservationFor": {
                "flightNumber": "9",
                "departureAirport": {"iataCode": "AMS"},
                "arrivalAirport": {"iataCode": "CDG"},
                "departureTime": "2026-05-15T10:00:00Z"
            }
        });
        let s = one(v);
        assert!(s.cancelled);
        assert_eq!(s.reservation_number.as_deref(), Some("ZZ0000"));
    }

    #[test]
    fn cancelled_status_spellings() {
        let cases = [
            ("ReservationCancelled", true),
            ("https://schema.org/ReservationCancelled", true),
            ("HTTP://SCHEMA.ORG/reservationcancelled", true),
            ("Cancelled", true),
            ("canceled", true),
            ("http://schema.org/Canceled", true),
            ("http://schema.org/ReservationConfirmed", false),
            ("ReservationPending", false),
            ("ReservationHold", false),
            ("http://example.com/Cancelled", false),
            ("SomethingNew", false),
        ];
        for (status, expected) in cases {
            let v = json!({
                "@type": "LodgingReservation",
                "reservationStatus": status,
                "checkinDate": "2026-05-15",
                "reservationFor": {"name": "Hotel"}
            });
            assert_eq!(one(v).cancelled, expected, "{status}");
        }
    }

    #[test]
    fn missing_status_is_not_cancelled() {
        let v = json!({
            "@type": "LodgingReservation",
            "checkinDate": "2026-05-15",
            "reservationFor": {"name": "Hotel"}
        });
        assert!(!one(v).cancelled);
    }

    #[test]
    fn confirmed_reservation_is_kept() {
        let v = json!({
            "@type": "FlightReservation",
            "reservationStatus": "http://schema.org/ReservationConfirmed",
            "reservationFor": {
                "departureAirport": {"iataCode": "AMS"},
                "arrivalAirport": {"iataCode": "CDG"},
                "departureTime": "2026-05-15T10:00:00Z"
            }
        });
        assert!(!one(v).cancelled);
    }

    #[test]
    fn reservation_status_label_trims_url_and_prefix() {
        assert_eq!(
            reservation_status_label("http://schema.org/ReservationConfirmed"),
            "Confirmed"
        );
        assert_eq!(
            reservation_status_label("https://schema.org/ReservationCancelled"),
            "Cancelled"
        );
        // Non-URL passes through unchanged: some extractors emit the
        // bare word already.
        assert_eq!(reservation_status_label("Confirmed"), "Confirmed");
    }

    #[test]
    fn status_and_booking_time_are_kept() {
        let v = json!({
            "@type": "LodgingReservation",
            "reservationStatus": "http://schema.org/ReservationPending",
            "bookingTime": "2026-03-01T09:30:00Z",
            "checkinDate": "2026-05-15",
            "reservationFor": {"name": "Hotel"}
        });
        let s = one(v);
        assert_eq!(
            s.status.as_deref(),
            Some("http://schema.org/ReservationPending")
        );
        assert_eq!(
            s.booking_time.map(|t| t.date()),
            NaiveDate::from_ymd_opt(2026, 3, 1)
        );
    }

    #[test]
    fn unparseable_booking_time_is_dropped() {
        let v = json!({
            "@type": "LodgingReservation",
            "bookingTime": "last Tuesday",
            "checkinDate": "2026-05-15",
            "reservationFor": {"name": "Hotel"}
        });
        assert!(one(v).booking_time.is_none());
    }

    #[test]
    fn array_document_yields_one_segment_per_leg() {
        let v = json!([
            {"@type": "FlightReservation", "reservationNumber": "A",
             "reservationFor": {"departureAirport": {"iataCode": "AMS"},
                "arrivalAirport": {"iataCode": "LIS"},
                "departureTime": "2026-05-14T07:25:00Z"}},
            {"@type": "FlightReservation", "reservationNumber": "A",
             "reservationFor": {"departureAirport": {"iataCode": "LIS"},
                "arrivalAirport": {"iataCode": "AMS"},
                "departureTime": "2026-05-18T18:40:00Z"}}
        ]);
        let segments = parse(&v);
        assert_eq!(segments.len(), 2);
        assert_eq!(segments[0].summary(), "Flight AMS to LIS");
        assert_eq!(segments[1].summary(), "Flight LIS to AMS");
    }

    #[test]
    fn unknown_type_is_skipped() {
        assert_eq!(parse(&json!({"@type": "EmailMessage"})).len(), 0);
    }

    #[test]
    fn segment_without_a_start_time_is_skipped() {
        let v = json!({
            "@type": "FlightReservation",
            "reservationNumber": "A",
            "reservationFor": {"departureAirport": {"iataCode": "AMS"}}
        });
        assert_eq!(parse(&v).len(), 0);
    }

    /// An unmodelled shape in one field must cost that field only.
    /// An untagged enum without its catch-all arm would fail the
    /// whole document here.
    #[test]
    fn odd_node_shape_does_not_sink_the_record() {
        let s = one(json!({
            "@type": "FlightReservation",
            "reservationNumber": "A",
            "underName": 42,
            "reservationFor": {
                "airline": 42,
                "departureAirport": {"iataCode": "AMS"},
                "arrivalAirport": {"iataCode": "LIS"},
                "departureTime": "2026-05-14T07:25:00Z"
            }
        }));
        assert!(s.under_name.is_empty());
        assert_eq!(s.summary(), "Flight AMS to LIS");
    }

    /// An array of passenger names is a schema.org-valid shape for
    /// A booking that identifies the traveller only by email address
    /// still has to record them, both as a bare string and as a
    /// Person carrying nothing but an `email`.
    #[test]
    fn under_name_accepts_an_email_address() {
        let trip = json!({
            "departureStation": {"name": "London Paddington"},
            "arrivalStation": {"name": "Swansea"},
            "departureTime": "2016-08-12T17:45:00+01:00",
        });

        let s = one(json!({
            "@type": "TrainReservation",
            "underName": "JELMER@JELMER.UK",
            "reservationFor": trip,
        }));
        assert_eq!(s.under_name, vec!["JELMER@JELMER.UK".to_string()]);

        let s = one(json!({
            "@type": "TrainReservation",
            "underName": {"@type": "Person", "email": "JELMER@JELMER.UK"},
            "reservationFor": trip,
        }));
        assert_eq!(s.under_name, vec!["JELMER@JELMER.UK".to_string()]);
    }

    /// `underName` (a booking made for a party), and every named person
    /// should reach the segment. Nested `Person` objects are unwrapped
    /// through their `name`.
    #[test]
    fn under_name_accepts_an_array_of_travellers() {
        let s = one(json!({
            "@type": "FlightReservation",
            "underName": [
                "Ann",
                {"@type": "Person", "name": "Bob"}
            ],
            "reservationFor": {
                "departureAirport": {"iataCode": "AMS"},
                "arrivalAirport": {"iataCode": "LIS"},
                "departureTime": "2026-05-14T07:25:00Z"
            }
        }));
        assert_eq!(s.under_name, vec!["Ann".to_string(), "Bob".to_string()]);
    }

    /// Nested arrays elsewhere - here `departureAirport: ["AMS", "LIS"]`
    /// - must still fall through rather than being read positionally.
    #[test]
    fn array_node_is_not_read_positionally() {
        let s = one(json!({
            "@type": "FlightReservation",
            "reservationFor": {
                "departureAirport": ["AMS", "LIS"],
                "arrivalAirport": {"iataCode": "LIS"},
                "departureTime": "2026-05-14T07:25:00Z"
            }
        }));
        assert_eq!(s.origin, None);
        assert_eq!(s.summary(), "Flight ? to LIS");
    }

    #[test]
    fn numeric_booking_reference_becomes_a_string() {
        let s = one(json!({
            "@type": "LodgingReservation",
            "reservationNumber": 9999999999_u64,
            "checkinDate": "2026-05-14",
            "reservationFor": {"name": "Hotel"}
        }));
        assert_eq!(s.reservation_number.as_deref(), Some("9999999999"));
    }

    #[test]
    fn bare_string_nodes_are_accepted() {
        let s = one(json!({
            "@type": "TrainReservation",
            "reservationNumber": "X1",
            "provider": "Nederlandse Spoorwegen",
            "reservationFor": {
                "departureStation": "Utrecht Centraal",
                "arrivalStation": "Amsterdam Centraal",
                "departureTime": "2026-05-14T08:00:00"
            }
        }));
        assert_eq!(s.provider.as_deref(), Some("Nederlandse Spoorwegen"));
        assert_eq!(s.summary(), "Train Utrecht Centraal to Amsterdam Centraal");
    }

    /// A hotel summary names the city and country, so a list of
    /// bookings says where each stay is without opening it.
    #[test]
    fn lodging_summary_says_where_the_hotel_is() {
        let s = one(json!({
            "@type": "LodgingReservation",
            "checkinDate": "2026-05-14", "checkoutDate": "2026-05-16",
            "reservationFor": {"name": "Hotel Jadran", "address": {
                "addressLocality": "Split", "addressCountry": "Croatia"}}
        }));
        assert_eq!(s.summary(), "Stay at Hotel Jadran in Split, Croatia");
    }

    /// A two-letter country code is expanded, so the summary reads
    /// as prose rather than as the raw ISO code.
    #[test]
    fn lodging_summary_expands_a_country_code() {
        let s = one(json!({
            "@type": "LodgingReservation",
            "checkinDate": "2026-05-14", "checkoutDate": "2026-05-16",
            "reservationFor": {"name": "Hotel Jadran", "address": {
                "addressLocality": "Split", "addressCountry": "HR"}}
        }));
        assert_eq!(s.summary(), "Stay at Hotel Jadran in Split, Croatia");
    }

    /// Half an address is still worth saying.
    #[test]
    fn lodging_summary_copes_with_a_partial_address() {
        let s = one(json!({
            "@type": "LodgingReservation",
            "checkinDate": "2026-05-14", "checkoutDate": "2026-05-16",
            "reservationFor": {"name": "Hotel Solo", "address": {
                "addressLocality": "Nowhere"}}
        }));
        assert_eq!(s.summary(), "Stay at Hotel Solo in Nowhere");
    }

    /// A flat, one-string address still yields a location: drop the
    /// street and any postcode, keep the city and country.
    #[test]
    fn lodging_summary_reads_a_flat_address() {
        let s = one(json!({
            "@type": "LodgingReservation",
            "checkinTime": "2022-03-13T14:00:00", "checkoutTime": "2022-03-18T12:00:00",
            "reservationFor": {"name": "Hotell Bondeheimen",
                "address": "Kristian IVs gate 2, Oslo, 0159, Norway"}
        }));
        assert_eq!(s.summary(), "Stay at Hotell Bondeheimen in Oslo, Norway");
    }

    /// A flat address names the city and the country, and nothing
    /// else: no street, no postcode, and not the borough either.
    #[test]
    fn lodging_summary_keeps_only_city_and_country() {
        let s = one(json!({
            "@type": "LodgingReservation",
            "checkinTime": "2022-03-13T14:00:00", "checkoutTime": "2022-03-18T12:00:00",
            "reservationFor": {"name": "ibis Utrecht",
                "address": "Bizetlaan 1, Zuidwest, Utrecht, 3533 KC, Netherlands"}
        }));
        assert_eq!(s.summary(), "Stay at ibis Utrecht in Utrecht, Netherlands");
    }

    /// The deepest shape in my archive: street, two levels of
    /// borough, city, postcode, country.
    #[test]
    fn lodging_summary_picks_the_city_out_of_a_long_address() {
        let s = one(json!({
            "@type": "LodgingReservation",
            "checkinTime": "2022-03-13T14:00:00", "checkoutTime": "2022-03-18T12:00:00",
            "reservationFor": {"name": "Some Flat",
                "address": "198 West End Lane, West Hampstead, Camden, London, \
                            NW6 1SG, United Kingdom"}
        }));
        assert_eq!(s.summary(), "Stay at Some Flat in London, United Kingdom");
    }

    /// Belgian and Norwegian addresses fuse the postcode onto the
    /// city, so it has to come off the front of that part.
    #[test]
    fn lodging_summary_strips_a_postcode_fused_to_the_city() {
        let s = one(json!({
            "@type": "LodgingReservation",
            "checkinTime": "2022-03-13T14:00:00", "checkoutTime": "2022-03-18T12:00:00",
            "reservationFor": {"name": "Gasthof",
                "address": "168 Wiesenbach, 4783 Saint-Vith, Belgium"}
        }));
        assert_eq!(s.summary(), "Stay at Gasthof in Saint-Vith, Belgium");
    }

    /// With only a street and a country there is no city to find,
    /// so the country stands on its own rather than the street
    /// leaking into the summary.
    #[test]
    fn lodging_summary_falls_back_to_the_country_alone() {
        let s = one(json!({
            "@type": "LodgingReservation",
            "checkinTime": "2022-03-13T14:00:00", "checkoutTime": "2022-03-18T12:00:00",
            "reservationFor": {"name": "Remote Cabin",
                "address": "Hallebygda 253, Norway"}
        }));
        assert_eq!(s.summary(), "Stay at Remote Cabin in Norway");
    }

    /// A hotel with no address at all reads as it always did.
    #[test]
    fn lodging_summary_without_an_address_is_unchanged() {
        let s = one(json!({
            "@type": "LodgingReservation",
            "checkinDate": "2026-05-14", "checkoutDate": "2026-05-16",
            "reservationFor": {"name": "Hotel Solo"}
        }));
        assert_eq!(s.summary(), "Stay at Hotel Solo");
    }

    /// When the hotel is named after its town, saying both would
    /// read as "Stay at Hotel Split in Split".
    #[test]
    fn lodging_summary_avoids_repeating_the_name() {
        let s = one(json!({
            "@type": "LodgingReservation",
            "checkinDate": "2026-05-14", "checkoutDate": "2026-05-16",
            "reservationFor": {"name": "Split", "address": {
                "addressLocality": "Split", "addressCountry": "Croatia"}}
        }));
        assert_eq!(s.summary(), "Stay at Split in Croatia");
    }

    #[test]
    fn non_http_urls_are_dropped() {
        let s = one(json!({
            "@type": "FoodEstablishmentReservation",
            "startTime": "2026-01-02T19:00:00Z",
            "url": "javascript:alert(1)",
            "reservationFor": {"name": "Diner"}
        }));
        assert_eq!(s.url, None);
    }

    #[test]
    fn timestamps_parse_in_every_spelling() {
        assert_eq!(
            parse_timestamp("2026-05-14T07:25:00+02:00")
                .unwrap()
                .naive()
                .to_string(),
            "2026-05-14 07:25:00"
        );
        assert_eq!(
            parse_timestamp("2026-05-14T07:25:00Z")
                .unwrap()
                .naive()
                .to_string(),
            "2026-05-14 07:25:00"
        );
        assert_eq!(
            parse_timestamp("2026-05-14T07:25")
                .unwrap()
                .naive()
                .to_string(),
            "2026-05-14 07:25:00"
        );
        // A date-only value keeps that it had no time of day, while
        // still sorting as that day.
        let date_only = parse_timestamp("2026-05-14").unwrap();
        assert!(date_only.is_date_only());
        assert_eq!(date_only.to_string(), "2026-05-14");
        assert_eq!(date_only.naive().to_string(), "2026-05-14 00:00:00");
        // A written-out midnight is a real time, not a date.
        assert!(
            !parse_timestamp("2026-05-14T00:00:00")
                .unwrap()
                .is_date_only()
        );
        assert_eq!(parse_timestamp(""), None);
        assert_eq!(parse_timestamp("not a date"), None);
    }

    /// The new fields extractors emit under schema.org, pending, and
    /// wayfare namespaces all reach the Segment.
    #[test]
    fn enriched_train_reservation_is_parsed() {
        let s = one(json!({
            "@context": "https://schema.org",
            "@type": "TrainReservation",
            "reservationNumber": "HZJQMT",
            "totalPrice": {"price": 108.0, "priceCurrency": "EUR"},
            "ticketedSeat": {
                "seatNumber": "43",
                "seatSection": "4",
                "seatingType": "Standard",
            },
            "reservationFor": {
                "@type": "TrainTrip",
                "departureStation": {"name": "London St Pancras"},
                "arrivalStation": {"name": "Rotterdam Centraal"},
                "departureTime": "2026-10-19T18:04:00+01:00",
                "arrivalTime": "2026-10-19T22:32:00+02:00",
            },
        }));
        let seat = s.seat.as_ref().expect("seat");
        assert_eq!(seat.number.as_deref(), Some("43"));
        assert_eq!(seat.section.as_deref(), Some("4"));
        assert_eq!(seat.class.as_deref(), Some("Standard"));
        let price = s.price.as_ref().expect("price");
        assert_eq!(price.amount, 108.0);
        assert_eq!(price.currency, "EUR");
    }

    /// FlixBus emits the operator as `busCompany` rather than
    /// schema.org's `provider`, and puts the seat inside a
    /// `reservedTicket` block. Both need to land on the Segment.
    #[test]
    fn bus_reservation_reads_company_and_reserved_ticket_seat() {
        let s = one(json!({
            "@type": "BusReservation",
            "reservationNumber": "3369500560",
            "reservedTicket": {
                "@type": "Ticket",
                "ticketNumber": "3369500560",
                "ticketedSeat": {
                    "@type": "Seat",
                    "seatNumber": "11B",
                    "seatingType": "Coach"
                }
            },
            "reservationFor": {
                "@type": "BusTrip",
                "busCompany": {"name": "Flix"},
                "busNumber": "N703",
                "departureBusStop": {"name": "Donostia"},
                "arrivalBusStop": {"name": "Bayonne"},
                "departureTime": "2026-08-15T19:15:00+02:00",
                "arrivalTime": "2026-08-15T20:25:00+02:00",
            },
        }));
        assert_eq!(s.provider.as_deref(), Some("Flix"));
        let seat = s.seat.as_ref().expect("seat");
        assert_eq!(seat.number.as_deref(), Some("11B"));
        assert_eq!(seat.class.as_deref(), Some("Coach"));
    }

    /// Eurostar lists one `reservedTicket` per passenger. Two of them
    /// used to fail to parse as a single ticket and lose the booking.
    #[test]
    fn reserved_ticket_list_keeps_the_booking_and_its_seat() {
        let ticket = |seat: &str| {
            json!({
                "@type": "Ticket",
                "ticketNumber": "1",
                "ticketedSeat": {"@type": "Seat", "seatNumber": seat, "seatSection": "7"},
            })
        };
        let trip = json!({
            "@type": "TrainTrip",
            "trainNumber": "9167",
            "provider": {"name": "Eurostar"},
            "departureStation": {"name": "Paris Gare du Nord"},
            "arrivalStation": {"name": "London St Pancras"},
            "departureTime": "2023-05-02T18:13:00+02:00",
        });
        for tickets in [vec![ticket("61")], vec![ticket("61"), ticket("62")]] {
            let s = one(json!({
                "@type": "TrainReservation",
                "reservationNumber": "ABC",
                "reservedTicket": tickets,
                "reservationFor": trip,
            }));
            let seat = s.seat.as_ref().expect("seat");
            assert_eq!(seat.number.as_deref(), Some("61"));
            assert_eq!(seat.section.as_deref(), Some("7"));
        }
    }

    #[test]
    fn ticket_tokens_become_barcodes_or_links() {
        let s = one(json!({
            "@type": "BusReservation",
            "reservationNumber": "336",
            "potentialAction": {"@type": "ViewAction", "name": "Manage", "url": "https://flix.example/manage"},
            "reservedTicket": [
                {"@type": "Ticket", "ticketToken": "qrCode:ABC123"},
                {"@type": "Ticket", "ticketToken": "qrCode:ABC123"},
                {"@type": "Ticket", "ticketToken": "aztecCode:XYZ"},
                {"@type": "Ticket", "ticketToken": "https://flix.example/t/1",
                 "downloadUrl": "https://flix.example/t/1.pdf", "printUrl": "https://flix.example/manage"},
                {"@type": "Ticket", "ticketToken": "carrierSpecific:nope"},
            ],
            "reservationFor": {
                "@type": "BusTrip",
                "departureBusStop": {"name": "Donostia"},
                "arrivalBusStop": {"name": "Bayonne"},
                "departureTime": "2026-08-15T19:15:00+02:00",
            },
        }));
        assert_eq!(
            s.barcodes,
            vec![
                Barcode {
                    format: BarcodeFormat::Qr,
                    data: "ABC123".to_string()
                },
                Barcode {
                    format: BarcodeFormat::Aztec,
                    data: "XYZ".to_string()
                },
            ]
        );
        let links: Vec<(Option<&str>, &str)> = s
            .actions
            .iter()
            .map(|a| (a.name.as_deref(), a.url.as_str()))
            .collect();
        // The print link is the manage page already there, so it isn't
        // listed twice.
        assert_eq!(
            links,
            vec![
                (Some("Manage"), "https://flix.example/manage"),
                (Some("Download ticket"), "https://flix.example/t/1.pdf"),
            ]
        );
        // The URL token is the ticket itself, for wayfare to fetch.
        assert_eq!(s.ticket_urls, vec!["https://flix.example/t/1".to_string()]);
    }

    #[test]
    fn parse_token_reads_the_schema_org_prefixes() {
        assert_eq!(
            parse_token("pdf417:A:B"),
            Some(Token::Barcode(Barcode {
                format: BarcodeFormat::Pdf417,
                data: "A:B".to_string()
            }))
        );
        assert_eq!(parse_token("qrCode:"), None);
        assert_eq!(parse_token("ABC"), None);
    }

    /// A bare-number totalPrice pairs with priceCurrency at the top
    /// level, so extractors that don't emit a PriceSpecification
    /// still parse correctly.
    #[test]
    fn bare_number_price_pairs_with_currency() {
        let s = one(json!({
            "@type": "LodgingReservation",
            "totalPrice": 1900,
            "priceCurrency": "NOK",
            "checkinDate": "2025-06-12",
            "checkoutDate": "2025-06-13",
            "reservationFor": {"@type": "LodgingBusiness", "name": "Kråen Gard"},
        }));
        let price = s.price.as_ref().expect("price");
        assert_eq!(price.amount, 1900.0);
        assert_eq!(price.currency, "NOK");
    }

    /// `pending:cabinClass` on the Flight, and `pending:numAdults` +
    /// `wayfare:numRooms` on a LodgingReservation, are read through
    /// their prefixed keys.
    #[test]
    fn cabin_and_room_counts_are_parsed() {
        let flight = one(json!({
            "@type": "FlightReservation",
            "reservationFor": {
                "@type": "Flight",
                "pending:cabinClass": "Business",
                "airline": {"iataCode": "KL", "name": "KLM"},
                "flightNumber": "1000",
                "departureAirport": {"iataCode": "LHR"},
                "arrivalAirport": {"iataCode": "AMS"},
                "departureTime": "2026-05-14T07:25:00",
                "arrivalTime": "2026-05-14T09:50:00",
            },
        }));
        assert_eq!(flight.cabin.as_deref(), Some("Business"));

        let hotel = one(json!({
            "@type": "LodgingReservation",
            "pending:numAdults": 2,
            "wayfare:numRooms": 1,
            "checkinDate": "2025-06-12",
            "checkoutDate": "2025-06-13",
            "reservationFor": {"@type": "LodgingBusiness", "name": "H"},
        }));
        assert_eq!(hotel.num_adults, Some(2));
        assert_eq!(hotel.num_rooms, Some(1));
    }

    /// A zoned time is ordered by its instant, not its wall clock: a
    /// 07:25+02:00 departure is 05:25 UTC.
    #[test]
    fn zoned_timestamp_orders_by_instant() {
        let zoned = parse_timestamp("2026-05-14T07:25:00+02:00").unwrap();
        assert_eq!(zoned.instant().to_string(), "2026-05-14 05:25:00 UTC");
        assert_eq!(zoned.naive().to_string(), "2026-05-14 07:25:00");
    }

    /// Station names carry the town first; stripping the qualifier
    /// gets us "Rotterdam" out of "Rotterdam Centraal" so trip
    /// titles read as places rather than platforms.
    #[test]
    fn strip_station_suffix_finds_the_town() {
        assert_eq!(
            strip_station_suffix("Rotterdam Centraal"),
            Some("Rotterdam".to_string())
        );
        assert_eq!(
            strip_station_suffix("London St Pancras Int'l"),
            Some("London".to_string())
        );
        assert_eq!(
            strip_station_suffix("Paris Gare du Nord"),
            Some("Paris".to_string())
        );
        assert_eq!(
            strip_station_suffix("Copenhagen Terminal 2"),
            Some("Copenhagen".to_string())
        );
        assert_eq!(
            strip_station_suffix("Amsterdam Airport Schiphol"),
            Some("Amsterdam".to_string())
        );
    }

    /// A name without any recognisable marker is left alone - it's
    /// better to keep "Rowlands Castle" whole than to slice off
    /// "Castle" and call the trip "Rowlands".
    #[test]
    fn strip_station_suffix_leaves_unfamiliar_names() {
        assert_eq!(strip_station_suffix("Rowlands Castle"), None);
        assert_eq!(strip_station_suffix("Amsterdam"), None);
    }

    /// Place::describe reaches for the town via the suffix stripper
    /// when no locality is given but the name looks stationy.
    #[test]
    fn describe_strips_station_names() {
        let p = Place {
            name: Some("Rotterdam Centraal".to_string()),
            ..Default::default()
        };
        assert_eq!(p.describe(), "Rotterdam");
    }

    /// A locality set on the place beats any name-based inference.
    #[test]
    fn describe_prefers_the_configured_locality() {
        let p = Place {
            name: Some("Rotterdam Centraal".to_string()),
            locality: Some("Rotterdam-Zuid".to_string()),
            ..Default::default()
        };
        assert_eq!(p.describe(), "Rotterdam-Zuid");
    }

    /// A Ticketmaster-style ViewAction shows up as one action with
    /// its name and URL preserved.
    #[test]
    fn a_view_action_with_a_url_becomes_a_segment_action() {
        let s = one(json!({
            "@type": "EventReservation",
            "reservationNumber": "TM-1",
            "action": {
                "@type": "ViewAction",
                "name": "View My Tickets",
                "url": "https://www.ticketmaster.nl/myAccount/upcomingEvents"
            },
            "reservationFor": {
                "@type": "Event",
                "name": "Opeth",
                "startDate": "2022-11-20T19:45:00+01:00"
            }
        }));
        assert_eq!(s.actions.len(), 1);
        assert_eq!(s.actions[0].name.as_deref(), Some("View My Tickets"));
        assert_eq!(
            s.actions[0].url,
            "https://www.ticketmaster.nl/myAccount/upcomingEvents"
        );
    }

    /// `potentialAction` (the canonical schema.org spelling) with a
    /// `target` list of URLs: we take the https ones and drop
    /// android-app://` / `ios-app://` entries.
    #[test]
    fn potential_action_target_list_keeps_only_web_urls() {
        let s = one(json!({
            "@type": "LodgingReservation",
            "reservationNumber": "H-1",
            "checkinDate": "2026-05-14",
            "checkoutDate": "2026-05-18",
            "reservationFor": {"@type": "LodgingBusiness", "name": "Hotel"},
            "potentialAction": {
                "@type": "ViewAction",
                "name": "View Booking",
                "target": [
                    "https://www.hoteltonight.com/now",
                    "android-app://com.hoteltonight.android.prod/",
                    "ios-app://com.hoteltonight.prod/"
                ]
            }
        }));
        assert_eq!(s.actions.len(), 1);
        assert_eq!(s.actions[0].url, "https://www.hoteltonight.com/now");
        assert_eq!(s.actions[0].name.as_deref(), Some("View Booking"));
    }

    /// Both spellings and both url shapes together: multiple actions
    /// come through as separate entries.
    #[test]
    fn multiple_actions_all_come_through() {
        let s = one(json!({
            "@type": "EventReservation",
            "reservationNumber": "E-1",
            "action": [
                {"@type": "ViewAction", "name": "View", "url": "https://a.example/"},
                {"@type": "DownloadAction", "name": "Download", "url": "https://b.example/pdf"}
            ],
            "reservationFor": {"@type": "Event", "name": "Show", "startDate": "2026-05-14T20:00:00"}
        }));
        assert_eq!(s.actions.len(), 2);
        assert_eq!(s.actions[0].url, "https://a.example/");
        assert_eq!(s.actions[1].url, "https://b.example/pdf");
    }

    /// Gmail's flight markup: `checkinUrl` on the reservation and
    /// `webCheckinTime` on the flight.
    #[test]
    fn checkin_url_and_opening_time_are_read() {
        let s = one(json!({
            "@type": "FlightReservation",
            "reservationNumber": "XK9P2R",
            "checkinUrl": "https://www.klm.com/check-in",
            "reservationFor": {
                "@type": "Flight",
                "flightNumber": "1023",
                "departureAirport": {"iataCode": "AMS"},
                "arrivalAirport": {"iataCode": "LIS"},
                "departureTime": "2026-05-14T07:25:00+02:00",
                "webCheckinTime": "2026-05-13T05:25:00Z"
            }
        }));
        assert_eq!(
            s.checkin_url.as_deref(),
            Some("https://www.klm.com/check-in")
        );
        assert_eq!(
            s.checkin_opens,
            Some(Timestamp::Zoned(
                DateTime::parse_from_rfc3339("2026-05-13T05:25:00+00:00").unwrap()
            ))
        );
    }

    #[test]
    fn checkin_action_is_kept_apart_from_other_actions() {
        let s = one(json!({
            "@type": "FlightReservation",
            "potentialAction": [
                {"@type": "CheckInAction", "name": "Check in",
                 "target": ["android-app://com.airline/", "https://airline.example/ci"]},
                {"@type": "ViewAction", "name": "View booking",
                 "url": "https://airline.example/booking"}
            ],
            "reservationFor": {"departureTime": "2026-05-14T07:25:00+02:00"}
        }));
        assert_eq!(s.checkin_url.as_deref(), Some("https://airline.example/ci"));
        assert_eq!(
            s.actions,
            vec![Action {
                name: Some("View booking".to_string()),
                url: "https://airline.example/booking".to_string(),
            }]
        );
    }

    /// `checkinUrl` wins over a `CheckInAction`, and an action that
    /// points at the same page isn't listed again.
    #[test]
    fn checkin_url_is_not_repeated_among_actions() {
        let s = one(json!({
            "@type": "FlightReservation",
            "checkinUrl": "https://airline.example/ci",
            "potentialAction": [
                {"@type": "CheckInAction", "url": "https://airline.example/other"},
                {"@type": "ViewAction", "name": "Check in now",
                 "url": "https://airline.example/ci"}
            ],
            "reservationFor": {"departureTime": "2026-05-14T07:25:00+02:00"}
        }));
        assert_eq!(s.checkin_url.as_deref(), Some("https://airline.example/ci"));
        assert_eq!(s.actions, vec![]);
    }

    #[test]
    fn non_http_checkin_url_is_dropped() {
        let s = one(json!({
            "@type": "FlightReservation",
            "checkinUrl": "javascript:alert(1)",
            "reservationFor": {"departureTime": "2026-05-14T07:25:00+02:00",
                               "webCheckinTime": "not a time"}
        }));
        assert_eq!(s.checkin_url, None);
        assert_eq!(s.checkin_opens, None);
    }

    /// In a file with several legs, each leg keeps its own check-in.
    #[test]
    fn each_leg_keeps_its_own_checkin() {
        let segments = parse(&json!([
            {
                "@type": "FlightReservation",
                "checkinUrl": "https://airline.example/ci/1",
                "reservationFor": {"departureTime": "2026-05-14T07:25:00+02:00",
                                   "webCheckinTime": "2026-05-13T07:25:00+02:00"}
            },
            {
                "@type": "FlightReservation",
                "reservationFor": {"departureTime": "2026-05-17T18:40:00+01:00",
                                   "webCheckinTime": "2026-05-16T18:40:00+01:00"}
            }
        ]));
        let got: Vec<_> = segments
            .iter()
            .map(|s| {
                (
                    s.checkin_url.as_deref(),
                    s.checkin_opens.map(|t| t.to_string()),
                )
            })
            .collect();
        assert_eq!(
            got,
            vec![
                (
                    Some("https://airline.example/ci/1"),
                    Some("2026-05-13 07:25".to_string())
                ),
                (None, Some("2026-05-16 18:40".to_string())),
            ]
        );
    }
}
