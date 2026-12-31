# wayfare

Reads the reservations and tickets [mailsift](https://github.com/jelmer/mailsift)
extracts from email, works out which ones belong to the same trip, and
serves them as a TripIt-style timeline.

mailsift files every booking on its own, keyed by its booking
reference. Nothing on disk says that a flight, a hotel and a dinner
reservation are the same weekend away - that has to be inferred, and
inferring it is what wayfare does.

## How trips are inferred

Two signals decide where one trip ends and the next begins.

**Time** always applies. Segments are sorted by start and split
wherever the gap between consecutive ones is longer than four days
(`--max-gap-days`). The gap is measured from the running end of the
trip so far, not from the previous segment's start, so a fortnight in
one hotel holds the trip open for its whole duration rather than
splitting on the day after check-in.

**Home** applies once you say where you live, and is the better
signal: a trip is the span between leaving home and getting back.
Departing home starts a trip and arriving home ends it, whatever the
gap, so a fortnight abroad stays one trip instead of becoming an
outbound trip plus a stray flight home. It also keeps the return leg
from naming the trip - without it you get "Trip to London St Pancras"
for a journey that was really about Rotterdam.

```toml
[home]
locations = ["London"]
codes = ["LGW", "LHR"]
```

`locations` are matched as substrings of a place's name, locality or
code, because one city reaches the archive under many names: this
data has London under 17 spellings, from `London St Pancras Int'l` to
a bare `London`. The single entry above catches all of them.

`codes` cover what substrings can't - an airport whose name mentions
neither the town nor the city. They're matched whole, since a
three-letter substring would match far too much.

Both are overridable per-run with `--home` and `--home-code`.

A group with no travel in it - a restaurant booking, a concert at home -
isn't a trip, and is left out unless `--include-stationary` says
otherwise. The exception is a hotel away from home: once `[home]` is
set, a night in a hotel that says where it is, and isn't at home,
makes a trip even when the flight there never reached the archive.

Cancelled reservations never make or extend a trip and don't count
towards the statistics. They still join the trip whose days they fall
in, marked as cancelled, and one that was already on a trip stays
there; a trip whose bookings have all been cancelled is still listed,
marked, but keeps the dates it had.

Tickets are attached through the booking reference in the `.meta.json`
sidecar mailsift writes beside each blob. Both legs of a return booking
carry the same reference, so when a ticket's slug names exactly one of
them - which the `<what-it-is>-<date>` naming convention gives you - it
is shown only against that leg.

## Storing and editing trips

Every trip is a file. Trips are worked out from the reservations and
written the first time they are seen, so there is no "save this"
step - what you see is what is on disk:

```yaml
id: 2026-04-rotterdam
name: RustWeek
destinations:
  - Netherlands
start: 2026-04-24
end: 2026-04-30
reservations:
  - 2026/eurostar-m2grpc-outbound.json
  - 2026/eurostar-m2grpc-return.json
```

One file per trip, under `$XDG_DATA_HOME/wayfare/trips` (typically
`~/.local/share/wayfare/trips`). That isn't configurable: the XDG
spec exists so state lands somewhere predictable, and it is the only
directory wayfare writes to - mailsift's stay read-only. They merge
and diff cleanly, a
corrupt file costs one trip rather than all of them, and editing one
by hand is obvious. A reservation is named by its path below
`reservations_dir`, including the year - mailsift's filenames are
unique within a year but not across them.

```sh
wayfare create 2026-04-rotterdam --name RustWeek   # freeze an inferred trip
wayfare create --id 2027-01-japan --start 2027-01-10 --end 2027-01-24
wayfare merge 2026-04-rotterdam 2026-05-lisbon     # first absorbs the rest
wayfare split 2026-04-rotterdam --reservation 2026/x.json --id 2026-05-side
wayfare move 2026/x.json --to 2026-04-rotterdam
wayfare delete 2026-04-rotterdam
```

The automation only ever **adds**. A booking that arrives later joins
the trip it falls within - the hotel confirmed weeks after the flight -
but a reservation already filed is never moved between trips by
wayfare. Only you move those, and that decision then stands.

When bookings join a trip, its name, dates and destinations are
re-derived: a flight home extends the trip, a hotel names it better.
Anything you set by hand is left alone, and the file records which
fields those are:

```yaml
name: RustWeek
pinned:
  - name
  - destinations
```

Clearing a field in the UI hands it back to the automation.

Deleting a trip discards the name and dates you set; its bookings
regroup, so a trip like it reappears. The mail archive is never
touched.

The same operations are in the web UI: rename, merge and forget on a
trip's page, move or split out on each booking, and a form to create
an empty trip on the front page. Edits are POST-only and redirect
afterwards, so a reload can't repeat one. They appear only when
`trips_dir` is set.

Each form carries a CSRF token, and a cross-site `Origin` is refused
even with a valid one. The token is derived from a secret generated at
startup, so a form left open across a restart has to be reloaded -
worth it to avoid needing a session store for a single-user tool.

## Setup

wayfare reads two of mailsift's output directories:

```toml
reservations_dir = "/home/jelmer/Documents/reservations"
tickets_dir      = "/home/jelmer/Documents/tickets"
```

The keys match mailsift's own, so `~/.config/mailsift/config.toml`
works as-is and there's one place to change a path. wayfare looks for
`~/.config/wayfare/config.toml` first, then mailsift's.

`reservations_dir` needs a reasonably recent mailsift: earlier versions
converted reservations to calendar events and kept no JSON, and the
booking reference, passenger name and price only survive on this path.

The schema wayfare reads from each file is documented in
[`README.schema.md`](README.schema.md): schema.org's `Reservation`
subtypes, with pending.schema.org extensions where the base vocabulary
falls short and a `wayfare:` namespace for the handful of concepts
neither covers.

## Other travellers

A trip can carry bookings for people you're travelling with - a
partner's flight, a friend's dinner. wayfare tells them apart from
your own by matching the `underName` on each booking against your
configured names:

```toml
[user]
names = ["Jelmer Vernooij"]
emails = ["jelmer@jelmer.uk"]
```

Names are matched as case-insensitive tokens, so one entry catches
`VERNOOIJ/JELMER` (airlines), `Vernooij, Jelmer` (hotels) and
`J Vernooij` (rail). If `[user] names` is unset, wayfare falls back
to the current OS user's GECOS "real name" - the one set at account
creation - so single-user installs need no configuration at all.

Some bookings name no one and carry only an email address, either as
the `underName` itself or as a `Person` with nothing but an `email`.
List the addresses you book under in `emails` to catch those. Unlike
names, addresses are compared whole and case-insensitively -
`JELMER@JELMER.UK` matches the entry above, while a lookalike like
`jelmer@jelmer.uk.example.net` does not.

Segments booked entirely for someone else are hidden from the
timeline by default and can be revealed with a link on the trip page,
or `wayfare list --show-others`. The trip page also lists other
travellers on the trip separately ("Also travelling: ..."), and
tickets whose holder isn't you are labelled with their name.

## Live flight status

Flights on an upcoming trip can carry a live status pill (on time,
delayed, cancelled, landed) with the actual gate and terminal when
they are known. It is off by default and turns on when an API key is
set:

```toml
[flight_status]
api_key = "..."             # AeroDataBox key from RapidAPI
cache_ttl_minutes = 10      # how long a lookup stays fresh
lookahead_hours   = 24      # how far ahead of now to bother looking
```

The key comes from RapidAPI: sign up, subscribe to the AeroDataBox
listing (a free tier is available), then copy the key from your
RapidAPI app dashboard. Only flights whose scheduled departure is
within `lookahead_hours` of now are looked up, so an archive of past
trips isn't churned through the API. Results are cached under
`$XDG_CACHE_HOME/wayfare/flight-status` (one JSON file per flight
and date), so repeated page loads don't burn the free-tier quota.

Without a key, no calls are made and the timeline renders as it did
before.

The API has the same statuses at `/api/v1/trips/:id/flight-status`,
each naming the reservation `source` and `start` of the leg it is for.
Add `?others=true` to include flights booked only for other
travellers. Without a key it answers 403 with the error
`flight status not configured`.

## Linked tickets

Some vendors don't send the ticket at all, only a link to it: each
Eurostar ticket is a barcode image on Eurostar's servers, which
mailsift records as the ticket's `ticketToken`. A link is no use at a
gate with no signal, so `wayfare web` fetches each one in the
background and keeps it under `$XDG_CACHE_HOME/wayfare/ticket-images`.
Only PDFs and images are kept.

Linked tickets are listed in the API's `tickets` with the `url` they
come from. Once wayfare has a copy it is served at
`/api/v1/tickets/:slug` like a ticket mailsift filed, and `content_type`
says what it is; until then that is a 404 and a client fetches `url`
directly. The trip page does the same, showing wayfare's copy when
there is one and the vendor's otherwise.

A ticket can change behind the same link, so wayfare checks a cached
copy again. A vendor that sends `ETag` or `Last-Modified` is asked
whether it changed, and a 304 keeps the copy; one that sends neither,
like Eurostar's barcode server, is fetched again and the copy replaced
if it differs. Checks, and retries of a failed fetch, come at an
interval that follows how far off the journey is: a tenth of the time
until it leaves, between a minimum and a maximum. With the defaults a
trip three months off is checked weekly, one three weeks off every two
days or so, and from ten hours before it leaves until it is over,
hourly. The minimum is also how often wayfare looks for linked tickets
in new mail. Once a journey has been made (give or take a day) nothing
more is fetched for it; a copy already cached is kept.

```toml
[ticket_image_cache]
enabled = true              # the default; false never fetches
min_refresh_minutes = 60    # most often: around and during the journey
max_refresh_minutes = 10080 # least often: journeys months off
```

See [`config.toml.example`](config.toml.example) for a full sample
config covering every section.

## Run

```sh
wayfare web                      # http://127.0.0.1:3000
wayfare web --listen 0.0.0.0:8080
wayfare web --listen unix:/run/wayfare.sock
wayfare list                     # same grouping, on stdout
```

`--listen` can be repeated to serve several sockets at once - a unix
socket for a reverse proxy alongside a TCP port for direct access:

```sh
wayfare web --listen unix:/run/wayfare.sock --listen 127.0.0.1:3000
```

Every address is bound before any request is served, so a typo or an
already-used port fails at startup rather than leaving a server that
answers on only some of them. `--socket-mode` sets the permissions on
unix sockets (0666 by default).

Both read the directories fresh on each request, so trips appear as
mail arrives without a restart.

`wayfare web` also serves a JSON API under `/api/v1`, described by
`/api/v1/openapi.json`. Its GET responses carry an `ETag`, so a client
that polls can send `If-None-Match` and get a bodyless 304 when
nothing has changed.

Nothing is ever written back: mailsift owns those directories and
wayfare only reads them.

## Container

Images are published to `ghcr.io/jelmer/wayfare`. `latest` and `release`
both point at the most recent release; there are also tags for each
release (e.g. `v0.1.1`) and for the full id of each pushed commit.

```sh
podman run --rm -p 127.0.0.1:3000:3000 \
    -v ./config:/etc/wayfare:ro \
    -v ./reservations:/reservations:ro \
    -v ./tickets:/tickets:ro \
    -v wayfare-trips:/var/lib/wayfare \
    ghcr.io/jelmer/wayfare
```

It reads `/etc/wayfare/config.toml`, where `reservations_dir` and
`tickets_dir` should be the paths inside the container. Set `[user]
names` as well, since there is no real name to fall back to. Trips are
kept in `/var/lib/wayfare`, and the caches in `/var/cache/wayfare`.
