# tripmate

Reads the reservations and tickets [mailsift](https://github.com/jelmer/mailsift)
extracts from email, works out which ones belong to the same trip, and
serves them as a TripIt-style timeline.

mailsift files every booking on its own, keyed by its booking
reference. Nothing on disk says that a flight, a hotel and a dinner
reservation are the same weekend away - that has to be inferred, and
inferring it is what tripmate does.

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
otherwise. Cancelled reservations are ignored.

Tickets are attached through the booking reference in the `.meta.json`
sidecar mailsift writes beside each blob. Both legs of a return booking
carry the same reference, so when a ticket's slug names exactly one of
them - which the `<what-it-is>-<date>` naming convention gives you - it
is shown only against that leg.

## Setup

tripmate reads two of mailsift's output directories:

```toml
reservations_dir = "/home/jelmer/Documents/reservations"
tickets_dir      = "/home/jelmer/Documents/tickets"
```

The keys match mailsift's own, so `~/.config/mailsift/config.toml`
works as-is and there's one place to change a path. tripmate looks for
`~/.config/tripmate/config.toml` first, then mailsift's.

`reservations_dir` needs a reasonably recent mailsift: earlier versions
converted reservations to calendar events and kept no JSON, and the
booking reference, passenger name and price only survive on this path.

## Run

```sh
tripmate web                      # http://127.0.0.1:3000
tripmate web --listen 0.0.0.0:8080
tripmate list                     # same grouping, on stdout
```

Both read the directories fresh on each request, so trips appear as
mail arrives without a restart.

Nothing is ever written back: mailsift owns those directories and
tripmate only reads them.
