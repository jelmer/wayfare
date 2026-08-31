use std::fmt::Write as _;
use std::path::PathBuf;

use anyhow::Result;
use anyhow::{Context, bail};
use chrono::{Datelike, Duration, NaiveDate, Utc};
use clap::{Parser, Subcommand};
use tracing_subscriber::EnvFilter;

use tripmate::config::Config;
use tripmate::model::Segment;
use tripmate::store;
use tripmate::trip::{self, Grouper, Grouping, Trip};
use tripmate::trips::{Store, StoredTrip};
use tripmate::web::{AppState, Listen, normalise_base_path, serve};

#[derive(Parser)]
#[command(version, about = "Group mailsift reservations and tickets into trips")]
struct Cli {
    /// Config file to read. Defaults to tripmate's own config, then
    /// mailsift's, in $XDG_CONFIG_HOME.
    #[arg(long, global = true)]
    config: Option<PathBuf>,
    /// Directory holding mailsift's archived reservation JSON.
    #[arg(long, global = true)]
    reservations_dir: Option<PathBuf>,
    /// Directory holding mailsift's filed ticket blobs and sidecars.
    #[arg(long, global = true)]
    tickets_dir: Option<PathBuf>,
    /// Days of quiet that end a trip. Bookings further apart than this
    /// are treated as separate trips.
    #[arg(long, default_value_t = 4)]
    max_gap_days: i64,
    /// Also show groups with no travel in them: a restaurant booking
    /// or a concert at home.
    #[arg(long)]
    include_stationary: bool,
    /// Where you live, matched as a substring of a place's name,
    /// locality or code, so `London` catches every London station.
    /// Repeatable; overrides `[home] locations` in the config.
    #[arg(long = "home", value_name = "LOCATION")]
    home_locations: Vec<String>,
    /// Airport or station code that counts as home, for places whose
    /// name doesn't mention the town (`LGW`). Matched whole.
    /// Repeatable; overrides `[home] codes` in the config.
    #[arg(long = "home-code", value_name = "CODE")]
    home_codes: Vec<String>,
    #[command(subcommand)]
    command: Option<Command>,
}

#[derive(Subcommand)]
enum Command {
    /// Serve the web UI (the default).
    Web {
        /// Address to listen on: `host:port`, or `unix:/path/to.sock`
        /// to serve behind a reverse proxy.
        #[arg(long, default_value = "127.0.0.1:3000")]
        listen: String,
        /// URL prefix the app is mounted under, when a reverse proxy
        /// serves it from a sub-path (e.g. `/tripmate`). Generated
        /// links re-add this so they point back through the proxy.
        #[arg(long, default_value = "")]
        base_path: String,
        /// Permissions for a unix listen socket, in octal.
        #[arg(long, value_parser = parse_octal)]
        socket_mode: Option<u32>,
    },
    /// Scan the artifact directories and print the trips found, with
    /// the bookings and tickets in each.
    List {
        /// Only show trips that haven't finished yet.
        #[arg(long)]
        upcoming: bool,
    },
    /// Store an inferred trip so it can be edited, or create an empty
    /// one. Storing freezes its membership: it stops being regrouped.
    Create {
        /// Trip to store, by the id `list` shows. Omit to create an
        /// empty trip, which needs --id, --start and --end.
        trip: Option<String>,
        /// Id for a new trip. Defaults to the inferred one.
        #[arg(long)]
        id: Option<String>,
        /// What to call it.
        #[arg(long)]
        name: Option<String>,
        /// Where it went. Repeatable; usually a country.
        #[arg(long = "destination", value_name = "PLACE")]
        destinations: Vec<String>,
        #[arg(long)]
        start: Option<NaiveDate>,
        #[arg(long)]
        end: Option<NaiveDate>,
    },
    /// Forget a stored trip. Its reservations go back to being
    /// grouped automatically; nothing in the mail archive is touched.
    Delete { trip: String },
    /// Move reservations from whichever trip holds them into another.
    Move {
        /// Reservation ids, as `list --show-ids` prints them.
        #[arg(required = true)]
        reservations: Vec<String>,
        /// Trip to move them into.
        #[arg(long)]
        to: String,
    },
    /// Combine trips into the first one named.
    Merge {
        #[arg(required = true, num_args = 2..)]
        trips: Vec<String>,
        /// Name for the combined trip.
        #[arg(long)]
        name: Option<String>,
    },
    /// Split reservations out of a trip into a new one.
    Split {
        /// Trip to split.
        trip: String,
        /// Reservations to move to the new trip.
        #[arg(long = "reservation", value_name = "ID", required = true)]
        reservations: Vec<String>,
        /// Id for the new trip.
        #[arg(long)]
        id: String,
        #[arg(long)]
        name: Option<String>,
    },
}

fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(EnvFilter::try_from_default_env().unwrap_or_else(|_| "info".into()))
        .with_writer(std::io::stderr)
        .init();

    let cli = Cli::parse();
    let mut config = match &cli.config {
        Some(path) => Config::load(path)?,
        None => Config::discover()?,
    };
    // Flags win over the config file.
    if cli.reservations_dir.is_some() {
        config.reservations_dir = cli.reservations_dir.clone();
    }
    if cli.tickets_dir.is_some() {
        config.tickets_dir = cli.tickets_dir.clone();
    }
    config.validate()?;

    // Flags win over the config file, each list independently: naming
    // a home location on the command line shouldn't silently discard
    // the configured codes.
    let mut home = config.home.clone();
    if !cli.home_locations.is_empty() {
        home.locations = cli.home_locations.clone();
    }
    if !cli.home_codes.is_empty() {
        home.codes = cli.home_codes.clone();
    }
    let grouping = Grouper {
        grouping: Grouping {
            max_gap: Duration::days(cli.max_gap_days),
            include_stationary: cli.include_stationary,
        },
        home,
    };

    match cli.command.unwrap_or(Command::Web {
        listen: "127.0.0.1:3000".to_string(),
        base_path: String::new(),
        socket_mode: None,
    }) {
        Command::List { upcoming } => list(&config, &grouping, upcoming),
        Command::Create {
            trip,
            id,
            name,
            destinations,
            start,
            end,
        } => create(
            &config,
            &grouping,
            trip.as_deref(),
            id.as_deref(),
            name.as_deref(),
            &destinations,
            start,
            end,
        ),
        Command::Delete { trip } => delete(&config, &trip),
        Command::Move { reservations, to } => {
            move_reservations(&config, &grouping, &reservations, &to)
        }
        Command::Merge { trips, name } => merge(&config, &grouping, &trips, name.as_deref()),
        Command::Split {
            trip,
            reservations,
            id,
            name,
        } => split(
            &config,
            &grouping,
            &trip,
            &reservations,
            &id,
            name.as_deref(),
        ),
        Command::Web {
            listen,
            base_path,
            socket_mode,
        } => {
            let state = AppState {
                reservations_dir: config.reservations_dir,
                tickets_dir: config.tickets_dir,
                grouping,
                base_path: normalise_base_path(&base_path),
            };
            let listen = Listen::parse(&listen)?;
            tokio::runtime::Runtime::new()?.block_on(serve(state, listen, socket_mode))
        }
    }
}

/// Print every trip found on disk, with the bookings and tickets that
/// make it up.
///
/// This is the same grouping the web UI serves, rendered for a
/// terminal: enough detail to see why a trip was grouped the way it
/// was without opening a browser.
///
/// Everything found is printed by default. An archive is mostly past
/// trips, so filtering to the upcoming ones would leave the common
/// case - pointing this at a directory to see what's in it - printing
/// almost nothing.
fn list(config: &Config, grouping: &Grouper, upcoming_only: bool) -> Result<()> {
    let (_store, trips) = current(config, grouping)?;
    let scan = store::scan(
        config.reservations_dir.as_deref(),
        config.tickets_dir.as_deref(),
    )?;
    let found = trips.len();
    let (upcoming, past) = trip::partition(trips, Utc::now());
    let hidden = if upcoming_only { past.len() } else { 0 };
    let shown = found - hidden;

    if shown == 0 {
        println!("No trips found.");
    }

    // Upcoming first, since that's the one you're usually asking
    // about.
    print_section("Upcoming", &upcoming);
    if !upcoming_only {
        print_section("Past", &past);
    }

    let mut summary = format!(
        "{shown} {} from {} {}",
        plural(shown, "trip", "trips"),
        scan.reservations.len(),
        plural(scan.reservations.len(), "reservation", "reservations"),
    );
    if !scan.tickets.is_empty() {
        let _ = write!(
            summary,
            ", {} {}",
            scan.tickets.len(),
            plural(scan.tickets.len(), "ticket", "tickets")
        );
    }
    if hidden > 0 {
        let _ = write!(summary, "; {hidden} past hidden");
    }
    if !scan.failures.is_empty() {
        let _ = write!(summary, "; {} skipped", scan.failures.len());
    }
    println!("\n{summary}.");
    Ok(())
}

fn print_section(heading: &str, trips: &[Trip]) {
    if trips.is_empty() {
        return;
    }
    println!("{heading}:");
    for trip in trips {
        print_trip(trip);
    }
}

fn print_trip(trip: &Trip) {
    let nights = match trip.nights() {
        0 => "day trip".to_string(),
        n => format!("{n} {}", plural(n as usize, "night", "nights")),
    };
    println!(
        "\n  {}  {}  ({nights}){}",
        date_range(trip.start_date(), trip.end_date()),
        trip.title(),
        if trip.is_stored() { "  [stored]" } else { "" },
    );
    println!("  id: {}", trip.id);
    let destinations = trip.destinations();
    if destinations.len() > 1 {
        println!("  destinations: {}", destinations.join(", "));
    }

    for (date, segments) in trip.by_day() {
        println!("    {}", date.format("%a %-d %b %Y"));
        for segment in segments {
            print_segment(trip, segment);
        }
    }
}

fn print_segment(trip: &Trip, segment: &Segment) {
    println!(
        "      {:<14} {:<10} {}",
        time_of(segment),
        segment.kind.label(),
        segment.summary(),
    );

    // The identifying details a booking is looked up by, on their own
    // line so the summary column stays readable.
    let mut notes: Vec<String> = Vec::new();
    if segment.kind.is_travel()
        && let Some(provider) = &segment.provider
    {
        notes.push(provider.clone());
    }
    if let Some(number) = &segment.reservation_number {
        notes.push(format!("ref {number}"));
    }
    if let Some(name) = &segment.under_name {
        notes.push(name.clone());
    }
    if !notes.is_empty() {
        println!("      {:<14} {:<10} {}", "", "", notes.join(" - "));
    }

    println!("      {:<14} {:<10} id: {}", "", "", segment.source);

    for ticket in trip.tickets_for(segment) {
        println!(
            "      {:<14} {:<10} ticket: {}",
            "",
            "",
            ticket.path.display()
        );
    }
}

/// A segment's times, or "all day" when the booking gave only a date.
fn time_of(segment: &Segment) -> String {
    let start = segment.start;
    let left = match start.is_date_only() {
        true => "all day".to_string(),
        false => start.naive().format("%H:%M").to_string(),
    };
    match segment.end {
        Some(end) if end.date() == start.date() && !end.is_date_only() => {
            format!("{left}-{}", end.naive().format("%H:%M"))
        }
        _ => left,
    }
}

/// `14-17 May 2026`, collapsing the parts the two dates share.
fn date_range(start: NaiveDate, end: NaiveDate) -> String {
    if start == end {
        return start.format("%-d %b %Y").to_string();
    }
    if start.year() == end.year() && start.month() == end.month() {
        return format!("{}-{}", start.format("%-d"), end.format("%-d %b %Y"));
    }
    if start.year() == end.year() {
        return format!("{}-{}", start.format("%-d %b"), end.format("%-d %b %Y"));
    }
    format!("{}-{}", start.format("%-d %b %Y"), end.format("%-d %b %Y"))
}

fn plural(n: usize, one: &'static str, many: &'static str) -> &'static str {
    if n == 1 { one } else { many }
}

/// Parse an octal permission mode like `660`.
fn parse_octal(s: &str) -> Result<u32, String> {
    u32::from_str_radix(s.trim_start_matches("0o"), 8)
        .map_err(|e| format!("invalid octal mode {s:?}: {e}"))
}

/// Open the trip store the config points at.
fn open_store(config: &Config) -> Result<(PathBuf, Store)> {
    let dir = config
        .trips_dir
        .clone()
        .or_else(tripmate::config::default_trips_dir)
        .context("no trips_dir configured and no HOME to derive one from")?;
    let store = Store::load(&dir)?;
    for (path, reason) in &store.failures {
        eprintln!("skipped {}: {reason}", path.display());
    }
    Ok((dir, store))
}

/// Load the current view of trips: stored ones plus whatever the
/// grouper infers from what's left.
fn current(config: &Config, grouping: &Grouper) -> Result<(Store, Vec<Trip>)> {
    let (_dir, store) = open_store(config)?;
    let scan = store::scan(
        config.reservations_dir.as_deref(),
        config.tickets_dir.as_deref(),
    )?;
    for (path, reason) in &scan.failures {
        eprintln!("skipped {}: {reason}", path.display());
    }
    let trips = trip::group_with(&scan, grouping, &store);
    Ok((store, trips))
}

/// Turn a trip - stored or inferred - into a stored record.
fn to_stored(trip: &Trip) -> StoredTrip {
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
fn sources_of(trip: &Trip) -> Vec<String> {
    let mut out: Vec<String> = trip.segments.iter().map(|s| s.source.clone()).collect();
    out.sort();
    out.dedup();
    out
}

#[allow(clippy::too_many_arguments)]
fn create(
    config: &Config,
    grouping: &Grouper,
    trip_id: Option<&str>,
    id: Option<&str>,
    name: Option<&str>,
    destinations: &[String],
    start: Option<NaiveDate>,
    end: Option<NaiveDate>,
) -> Result<()> {
    let (mut store, trips) = current(config, grouping)?;

    let mut stored = match trip_id {
        Some(wanted) => {
            let trip = trips
                .iter()
                .find(|t| t.id == wanted)
                .with_context(|| format!("no such trip: {wanted}"))?;
            if trip.is_stored() {
                bail!("{wanted} is already stored; edit it with move/merge/split");
            }
            to_stored(trip)
        }
        // An empty trip to fill in later needs its own dates, since
        // there are no segments to take them from.
        None => StoredTrip {
            id: id
                .context("--id is required when creating an empty trip")?
                .to_string(),
            name: None,
            destinations: Vec::new(),
            start: start.context("--start is required when creating an empty trip")?,
            end: end.context("--end is required when creating an empty trip")?,
            reservations: Vec::new(),
        },
    };

    if let Some(id) = id {
        stored.id = id.to_string();
    }
    if let Some(name) = name {
        stored.name = Some(name.to_string());
    }
    if !destinations.is_empty() {
        stored.destinations = destinations.to_vec();
    }
    if let Some(start) = start {
        stored.start = start;
    }
    if let Some(end) = end {
        stored.end = end;
    }

    let id = stored.id.clone();
    store.save(stored)?;
    println!("stored {id}");
    Ok(())
}

fn delete(config: &Config, id: &str) -> Result<()> {
    let (_dir, mut store) = open_store(config)?;
    store.delete(id)?;
    println!("deleted {id}");
    Ok(())
}

/// Move reservations into `to`, taking them out of whatever holds
/// them.
///
/// A reservation only leaves a trip that is stored. Taking one out of
/// an *inferred* trip means storing that trip first, or the grouper
/// would simply put it back on the next run.
fn move_reservations(
    config: &Config,
    grouping: &Grouper,
    reservations: &[String],
    to: &str,
) -> Result<()> {
    let (mut store, trips) = current(config, grouping)?;

    let target = trips
        .iter()
        .find(|t| t.id == to)
        .with_context(|| format!("no such trip: {to}"))?;
    let mut target = match target.is_stored() {
        true => store.get(to).cloned().expect("stored trip is in the store"),
        false => to_stored(target),
    };

    // Freeze any inferred trip that is losing a reservation, so the
    // grouper doesn't undo the move next time it runs.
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

    let count = reservations.len();
    store.save(target)?;
    println!("moved {count} reservation(s) into {to}");
    Ok(())
}

fn merge(config: &Config, grouping: &Grouper, ids: &[String], name: Option<&str>) -> Result<()> {
    let (mut store, trips) = current(config, grouping)?;

    let mut selected = Vec::new();
    for id in ids {
        let trip = trips
            .iter()
            .find(|t| &t.id == id)
            .with_context(|| format!("no such trip: {id}"))?;
        selected.push(trip);
    }

    // The first named trip absorbs the rest, keeping its id so any
    // link to it still works.
    let mut target = match selected[0].is_stored() {
        true => store
            .get(&selected[0].id)
            .cloned()
            .expect("stored trip is in the store"),
        false => to_stored(selected[0]),
    };
    if let Some(name) = name {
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
    println!("merged {} trips into {id}", selected.len());
    Ok(())
}

fn split(
    config: &Config,
    grouping: &Grouper,
    from: &str,
    reservations: &[String],
    id: &str,
    name: Option<&str>,
) -> Result<()> {
    let (mut store, trips) = current(config, grouping)?;

    let source = trips
        .iter()
        .find(|t| t.id == from)
        .with_context(|| format!("no such trip: {from}"))?;
    let mut stored = match source.is_stored() {
        true => store
            .get(from)
            .cloned()
            .expect("stored trip is in the store"),
        false => to_stored(source),
    };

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

    let new = StoredTrip {
        id: id.to_string(),
        name: name.map(str::to_string),
        destinations: Vec::new(),
        start: span(&moved).0,
        end: span(&moved).1,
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
    store.save(new)?;
    println!(
        "split {} reservation(s) out of {from} into {id}",
        reservations.len()
    );
    Ok(())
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
