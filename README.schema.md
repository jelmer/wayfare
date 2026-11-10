# wayfare reservation schema

wayfare reads the JSON files [mailsift](https://github.com/jelmer/mailsift)
writes for each booking. The base vocabulary is
[schema.org](https://schema.org/) - specifically the
[`Reservation`](https://schema.org/Reservation) subtypes. This document
lists the fields wayfare actually consumes, so extractor authors know
what to emit and future wayfare work has one place to look.

A file is a JSON-LD document. The `@context` should be
`https://schema.org` (or a JSON-LD object that maps the same terms).
Any property wayfare doesn't recognise is ignored, so an extractor can
carry extra fields for other consumers without breaking the scan.

## Namespaces

- **No prefix** - defined by [schema.org](https://schema.org/), or
  by Google's
  [Gmail markup](https://developers.google.com/workspace/gmail/markup/reference),
  which airlines embed in their confirmation emails.
- **`pending:`** - proposed terms hosted at
  [pending.schema.org](https://pending.schema.org/). These are on the
  vocabulary's trial track and may move to the base namespace later.
- **`wayfare:`** - wayfare-specific extensions where neither of the
  above covers the concept. Namespace URI:
  `https://jelmer.github.io/wayfare/ns#`. Reserved for cases where
  schema.org genuinely has no term - prefer a standard property when
  one exists, even if it fits imperfectly.

Unknown terms in any namespace are ignored. An extractor that wants to
carry vendor-specific data should use its own namespace.

## Reservation types

wayfare maps each JSON file's `@type` to a segment kind:

| `@type`                       | Segment kind |
| ----------------------------- | ------------ |
| `FlightReservation`           | flight       |
| `TrainReservation`            | train        |
| `BusReservation`              | bus          |
| `BoatReservation`             | boat         |
| `LodgingReservation`          | lodging      |
| `EventReservation`            | event        |
| `FoodEstablishmentReservation`| food         |

An unrecognised type is skipped rather than failing the scan.

## Common fields

These apply to every reservation type.

| Property                     | Source     | Notes                                        |
| ---------------------------- | ---------- | -------------------------------------------- |
| `@type`                      | schema.org | Required. Drives the mapping above.          |
| `reservationNumber`          | schema.org | Booking reference. Aliases: `reservationId`, `identifier`. |
| `reservationStatus`          | schema.org | Shown as the booking's status; also marks it cancelled, see below. |
| `bookingTime`                | schema.org | When the booking was made. Shown as a date.  |
| `underName`                  | schema.org | The traveler. May be a `Person`, a bare string, or an array for multi-passenger bookings. |
| `provider`                   | schema.org | Airline, train operator, hotel chain, etc.   |
| `broker`                     | schema.org | Where the booking was made, if different.    |
| `url`                        | schema.org | Vendor page for managing the booking.        |
| `totalPrice`                 | schema.org | Either a number or a `PriceSpecification`.   |
| `priceCurrency`              | schema.org | ISO 4217 code; on the `PriceSpecification` or alongside `totalPrice`. |
| `description`                | schema.org | Free-text note - hotel arrival instructions, event details. |
| `reservationFor`             | schema.org | The underlying `Thing`. Shape depends on `@type`; see below. |

### Cancellations

A cancellation is the same record with `reservationStatus` set,
written over the archived file for that booking. wayfare treats
`ReservationCancelled`, `Cancelled` and `Canceled` as cancelled,
compared case-insensitively and with or without a
`http://schema.org/` or `https://schema.org/` prefix. Any other
value, including one wayfare doesn't know, or no status at all,
means the booking stands.

A cancelled booking keeps the rest of its fields, but it no longer
shapes trips: it does not start or extend one, and it is left out of
statistics and maps. It still joins the trip whose days it falls in, or
stays on the trip it was filed on, listed as cancelled (with
`cancelled: true` in the API) and exported to the trip's iCal feed with
`STATUS:CANCELLED`. One that falls in no trip shows up among the
unfiled reservations.

## Travel-specific fields

For `FlightReservation`, `TrainReservation`, `BusReservation`,
`BoatReservation`. Placed on the reservation itself unless noted.

| Property                        | Source              | Notes                                   |
| ------------------------------- | ------------------- | --------------------------------------- |
| `ticketedSeat.seatNumber`       | schema.org          | Seat identifier as printed on a ticket. |
| `ticketedSeat.seatRow`          | schema.org          |                                         |
| `ticketedSeat.seatSection`      | schema.org          | Coach or cabin section.                 |
| `ticketedSeat.seatingType`      | schema.org          | e.g. `Standard`, `Business`.            |
| `boardingGroup`                 | schema.org          | Airline boarding zone.                  |
| `programMembershipUsed`         | schema.org          | Frequent-flyer / loyalty program used.  |
| `checkinUrl`                    | Gmail markup        | Online check-in page, shown as a "Check in" link. A `potentialAction` of `@type` `CheckInAction` works too. |

### `reservedTicket`

Any reservation may carry a `Ticket`, or a list of them with one per
passenger. The `ticketedSeat` above can also sit inside one; the first
ticket with a seat gives the booking's seat.

| Property       | Source     | Notes |
| -------------- | ---------- | ----- |
| `ticketToken`  | schema.org | A URL, shown as a link, or a barcode payload prefixed with its symbology: `qrCode:`, `aztecCode:`, `pdf417:`, `dataMatrix:`, `barcode128:` or `barcode39:`. Barcodes are drawn on the trip page. |
| `downloadUrl`  | schema.org | Shown as a "Download ticket" link. |
| `printUrl`     | schema.org | Shown as a "Print ticket" link. |

### `reservationFor`

The nested object describing the service booked. For travel, its
`@type` is `Flight`, `TrainTrip`, `BusTrip`, or `BoatTrip`.

| Property                    | Source              | Notes                                     |
| --------------------------- | ------------------- | ----------------------------------------- |
| `flightNumber` / `trainNumber` / `busNumber` / `vehicleName` | schema.org | Service identifier. |
| `airline` / `provider`      | schema.org          | Operator; a nested `Organization`.        |
| `departureAirport` / `departureStation` / `departureBusStop` / `departureBoatTerminal` | schema.org | Origin. wayfare reads all four aliases into one field. |
| `arrivalAirport` / `arrivalStation` / `arrivalBusStop` / `arrivalBoatTerminal` | schema.org | Destination. Same aliasing. |
| `departureTime`, `arrivalTime` | schema.org       | ISO-8601 timestamps.                      |
| `aircraft`                  | schema.org          | Model or `Vehicle` node.                  |
| `pending:cabinClass`        | pending.schema.org  | e.g. `Economy`, `Business`. On `Flight`.  |
| `webCheckinTime`            | Gmail markup        | When online check-in opens. On `Flight`.  |

## Lodging fields (`LodgingReservation`)

| Property                     | Source              | Notes                                    |
| ---------------------------- | ------------------- | ---------------------------------------- |
| `checkinTime` / `checkinDate`| schema.org          | wayfare accepts both spellings.          |
| `checkoutTime` / `checkoutDate` | schema.org       |                                          |
| `pending:numAdults`          | pending.schema.org  | Adult guests.                            |
| `pending:numChildren`        | pending.schema.org  | Child guests.                            |
| `wayfare:numRooms`          | wayfare            | Rooms booked. No schema.org term exists. |

### `reservationFor` (a `LodgingBusiness`)

| Property                     | Source              | Notes                                    |
| ---------------------------- | ------------------- | ---------------------------------------- |
| `name`                       | schema.org          | Hotel or property name.                  |
| `address`                    | schema.org          | Structured `PostalAddress` or bare string.|
| `telephone`                  | schema.org          | Vendor contact number.                   |

## Event and food fields

For `EventReservation` and `FoodEstablishmentReservation`.

| Property                    | Source     | Notes                                        |
| --------------------------- | ---------- | -------------------------------------------- |
| `partySize`                 | schema.org | For a restaurant booking (`FoodEstablishmentReservation`). |

### `reservationFor` (an `Event` or `FoodEstablishment`)

| Property                    | Source     | Notes                                        |
| --------------------------- | ---------- | -------------------------------------------- |
| `name`                      | schema.org | Venue or event name.                         |
| `startDate` / `endDate`     | schema.org | For events without a fixed departure/arrival. |
| `doorTime`                  | schema.org | When doors open.                             |
| `location`                  | schema.org | Structured `Place` or bare string.           |
| `address`                   | schema.org | On the location or the reservation itself.   |

## Extractor guidance

- **Prefer a canonical term.** If schema.org already covers it, use
  that name - even when it fits imperfectly. `totalPrice` on a
  restaurant booking is fine; a `wayfare:cost` alongside it is
  duplication that will drift.
- **Use `pending:` for pending.schema.org terms.** They may be
  promoted; keeping them in that namespace makes the migration a
  find-and-replace rather than a data change.
- **Emit numbers as numbers where the term allows it.**
  `totalPrice` as `"108.00"` is technically valid but readers often
  fall back to a number path first; a bare `108.00` is the safer
  shape.
- **Bare strings are accepted for nested nodes.** A `location` of
  `"Rotterdam"` and a `location: {"@type": "Place", "name":
  "Rotterdam"}` both parse. Extractors should emit the structured form
  when they have the data.
- **Do not use `wayfare:` for vendor-specific data.** That is what
  extractor-specific namespaces are for.

## Example

A Eurostar return, with seat, price and description carried through:

```json
{
  "@context": "https://schema.org",
  "@type": "TrainReservation",
  "reservationNumber": "HZJQMT",
  "underName": {"@type": "Person", "name": "Jelmer Vernooij"},
  "provider": {"@type": "Organization", "name": "Eurostar"},
  "totalPrice": {
    "@type": "PriceSpecification",
    "price": 108.00,
    "priceCurrency": "EUR"
  },
  "ticketedSeat": {
    "@type": "Seat",
    "seatNumber": "43",
    "seatSection": "4",
    "seatingType": "Standard"
  },
  "reservationFor": {
    "@type": "TrainTrip",
    "trainNumber": "ES 9114",
    "departureStation": {
      "@type": "TrainStation",
      "name": "London St Pancras Int'l"
    },
    "arrivalStation": {
      "@type": "TrainStation",
      "name": "Rotterdam Centraal"
    },
    "departureTime": "2026-10-19T18:04:00+01:00",
    "arrivalTime": "2026-10-19T22:32:00+02:00"
  }
}
```

A hotel with a note and room count:

```json
{
  "@context": {
    "@vocab": "https://schema.org/",
    "pending": "https://pending.schema.org/",
    "wayfare": "https://jelmer.github.io/wayfare/ns#"
  },
  "@type": "LodgingReservation",
  "reservationNumber": "4501379555",
  "checkinDate": "2025-06-12",
  "checkoutDate": "2025-06-13",
  "pending:numAdults": 2,
  "wayfare:numRooms": 1,
  "totalPrice": {"price": 1900, "priceCurrency": "NOK"},
  "description": "Getting into the property: Someone will meet you on location. Gi oss beskjed om ca tidspunkt for ankomst, gjerne 1 time før.",
  "reservationFor": {
    "@type": "LodgingBusiness",
    "name": "Kråen Gard",
    "address": "Hallebygda 253, 6084 Larsnes, Norway",
    "telephone": "+47 406 20 565"
  }
}
```
