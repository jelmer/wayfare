use std::fmt::Write as _;
use std::path::PathBuf;

use anyhow::Context;
use anyhow::Result;
use chrono::{Datelike, Duration, NaiveDate, Utc};
use clap::{Parser, Subcommand};
use tracing_subscriber::EnvFilter;

use wayfare::config::Config;
use wayfare::edit;
use wayfare::listen::{Listen, serve};
use wayfare::model::Segment;
use wayfare::stats::{Totals, Travelled};
use wayfare::store;
use wayfare::trip::{self, Grouper, Grouping, Trip, format_duration};
use wayfare::trips::Store;
use wayfare::web::{AppState, normalise_base_path};

#[derive(Parser)]
#[command(version, about = "Group mailsift reservations and tickets into trips")]
struct Cli {
    /// Config file to read. Defaults to wayfare's own config, then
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
        /// to serve behind a reverse proxy. Repeat to listen on
        /// several at once, e.g. a unix socket for the proxy and a
        /// TCP port for direct access.
        #[arg(long, default_value = "127.0.0.1:3000")]
        listen: Vec<String>,
        /// URL prefix the app is mounted under, when a reverse proxy
        /// serves it from a sub-path (e.g. `/wayfare`). Generated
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
        /// Also print segments booked entirely for other travellers.
        /// Hidden by default: a personal timeline shouldn't be padded
        /// with bookings the user isn't on.
        #[arg(long)]
        show_others: bool,
    },
    /// Sum nights, flights, mileage and countries across the trips.
    Stats {
        /// Only count trips that haven't finished yet.
        #[arg(long, conflicts_with = "past")]
        upcoming: bool,
        /// Only count trips that are already over.
        #[arg(long, conflicts_with = "upcoming")]
        past: bool,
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
    config.user = std::mem::take(&mut config.user).with_gecos_default();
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
        // The CLI path doesn't build the geocode cache; the merge
        // pass consults an empty snapshot and skips coordinate
        // reasoning. `wayfare web` fills it in.
        geocode: Default::default(),
    };

    match cli.command.unwrap_or(Command::Web {
        listen: vec!["127.0.0.1:3000".to_string()],
        base_path: String::new(),
        socket_mode: None,
    }) {
        Command::List {
            upcoming,
            show_others,
        } => list(&config, &grouping, upcoming, show_others),
        Command::Stats { upcoming, past } => stats(&config, &grouping, upcoming, past),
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
        Command::Delete { trip } => delete(&trip),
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
            let flight_status =
                wayfare::flight_status::Service::from_config(&config.flight_status)?
                    .map(std::sync::Arc::new);
            let geocode_client = wayfare::geocode::Client::new(&config.geocode)?;
            let state = AppState {
                trips_dir: wayfare::config::trips_dir(),
                reservations_dir: config.reservations_dir.clone(),
                tickets_dir: config.tickets_dir.clone(),
                grouping,
                user: config.user,
                base_path: normalise_base_path(&base_path),
                csrf: Default::default(),
                flight_status,
                geocode: wayfare::geocode::Cache::load()?,
                ticket_image_cache: match config.ticket_image_cache.enabled {
                    true => wayfare::ticket_image::Cache::open()?,
                    false => Default::default(),
                },
            };
            let listen = listen
                .iter()
                .map(|spec| Listen::parse(spec))
                .collect::<Result<Vec<_>, _>>()?;
            let runtime = tokio::runtime::Runtime::new()?;
            if let Some(client) = geocode_client {
                let cache = state.geocode.clone();
                let reservations_dir = config.reservations_dir.clone();
                let tickets_dir = config.tickets_dir.clone();
                runtime.spawn(async move {
                    warm_geocode_cache(client, cache, reservations_dir, tickets_dir).await;
                });
            }
            if config.ticket_image_cache.enabled {
                let client = wayfare::ticket_image::client()?;
                let refresh = config.ticket_image_cache.refresh()?;
                let cache = state.ticket_image_cache.clone();
                let reservations_dir = config.reservations_dir.clone();
                runtime.spawn(async move {
                    warm_ticket_image_cache(client, cache, refresh, reservations_dir).await;
                });
            }
            runtime.block_on(serve(state, &listen, socket_mode))
        }
    }
}

/// Walk the archive once and fill in coordinates for every place that
/// doesn't have any. Runs as a background task alongside the web
/// server: the map (when there is one) reads whatever is in the cache
/// at render time, and gets richer as the walk progresses.
///
/// Errors are logged rather than propagated - the web server keeps
/// serving with whatever the cache already has, and the next start-up
/// gets another try.
async fn warm_geocode_cache(
    client: wayfare::geocode::Client,
    cache: wayfare::geocode::Cache,
    reservations_dir: Option<PathBuf>,
    tickets_dir: Option<PathBuf>,
) {
    let scan = match wayfare::store::scan(reservations_dir.as_deref(), tickets_dir.as_deref()) {
        Ok(scan) => scan,
        Err(err) => {
            tracing::warn!("geocode warm-up skipped, scan failed: {err:#}");
            return;
        }
    };
    let mut seen = std::collections::HashSet::new();
    let mut places = Vec::new();
    for segment in scan.segments() {
        for place in [segment.origin.as_ref(), segment.destination.as_ref()]
            .into_iter()
            .flatten()
        {
            if place.coord.is_some() {
                continue;
            }
            let keys: Vec<String> = wayfare::geocode::queries_for(place)
                .iter()
                .map(wayfare::geocode::Query::key)
                .collect();
            if keys.is_empty() || !seen.insert(keys) {
                continue;
            }
            places.push(place.clone());
        }
    }
    tracing::info!("geocoding {} place(s) in the background", places.len());
    wayfare::geocode::warm(&cache, &client, places).await;
}

/// Fetch the tickets bookings link to, now and then as often as the
/// shortest refresh interval, so ones from new mail follow and the
/// ones due a refresh get it. Like the geocode warm-up, problems are
/// logged and the server carries on without them.
async fn warm_ticket_image_cache(
    client: reqwest::Client,
    cache: wayfare::ticket_image::Cache,
    refresh: wayfare::ticket_image::Refresh,
    reservations_dir: Option<PathBuf>,
) {
    let period = refresh
        .min
        .to_std()
        .expect("Refresh::new keeps the minimum positive");
    loop {
        match wayfare::store::scan(reservations_dir.as_deref(), None) {
            Ok(scan) => {
                let wanted =
                    wayfare::ticket_image::still_needed(scan.segments(), chrono::Utc::now());
                wayfare::ticket_image::warm(&cache, &client, &refresh, wanted).await;
            }
            Err(err) => tracing::warn!("ticket image warm-up skipped, scan failed: {err:#}"),
        }
        tokio::time::sleep(period).await;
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
fn list(config: &Config, grouping: &Grouper, upcoming_only: bool, show_others: bool) -> Result<()> {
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
    print_section("Upcoming", &upcoming, &config.user, show_others);
    if !upcoming_only {
        print_section("Past", &past, &config.user, show_others);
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

/// Sum nights, flights, mileage and countries across the trips.
///
/// Which trips: everything by default, since an archive is mostly
/// past and the interesting question tends to be "what have I done in
/// total". `--upcoming` or `--past` narrows it.
fn stats(config: &Config, grouping: &Grouper, upcoming_only: bool, past_only: bool) -> Result<()> {
    let (_store, trips) = current(config, grouping)?;
    let (upcoming, past) = trip::partition(trips, Utc::now());
    let selected: Vec<&Trip> = match (upcoming_only, past_only) {
        (true, false) => upcoming.iter().collect(),
        (false, true) => past.iter().collect(),
        _ => upcoming.iter().chain(past.iter()).collect(),
    };
    let totals = Totals::of(selected.iter().copied());
    print_totals(&totals);
    Ok(())
}

/// "3 flights (1 without a known route), 3700 km (lower bound)".
fn travelled_label(t: &Travelled, one: &'static str, many: &'static str) -> String {
    let mut out = format!("{} {}", t.journeys, plural(t.journeys, one, many));
    if t.unknown_route > 0 {
        let _ = write!(out, " ({} without a known route)", t.unknown_route);
    }
    if t.journeys > 0 {
        let _ = write!(out, ", {}", t.short_distance_label());
    }
    out
}

fn print_totals(totals: &Totals) {
    let scope = format!("{} {}", totals.trips, plural(totals.trips, "trip", "trips"));
    println!("{scope}");
    println!(
        "  Nights:    {} {}",
        totals.nights,
        plural(totals.nights as usize, "night", "nights"),
    );
    println!(
        "  Flights:   {}",
        travelled_label(&totals.flights, "flight", "flights")
    );
    println!(
        "  Trains:    {}",
        travelled_label(&totals.trains, "journey", "journeys")
    );
    println!("  Distance:  {}", totals.travel.distance_label());
    let countries = match totals.countries.is_empty() {
        true => "-".to_string(),
        false => {
            let list: Vec<&str> = totals.countries.iter().map(String::as_str).collect();
            format!("{} ({})", list.len(), list.join(", "))
        }
    };
    println!("  Countries: {countries}");
    if !totals.cost.is_empty() {
        let parts: Vec<String> = totals
            .cost
            .iter()
            .map(|(cur, amount)| {
                if amount.fract() == 0.0 {
                    format!("{cur} {amount:.0}")
                } else {
                    format!("{cur} {amount:.2}")
                }
            })
            .collect();
        println!("  Cost:      {}", parts.join(", "));
    }
}

fn print_section(heading: &str, trips: &[Trip], user: &wayfare::config::User, show_others: bool) {
    if trips.is_empty() {
        return;
    }
    println!("{heading}:");
    for trip in trips {
        print_trip(trip, user, show_others);
    }
}

fn print_trip(trip: &Trip, user: &wayfare::config::User, show_others: bool) {
    let nights = match trip.nights() {
        0 => "day trip".to_string(),
        n => format!("{n} {}", plural(n as usize, "night", "nights")),
    };
    println!(
        "\n  {}  {}  ({nights}){}",
        date_range(trip.start_date(), trip.end_date()),
        trip.title(),
        if trip.is_cancelled() {
            "  [cancelled]"
        } else {
            ""
        },
    );
    if let Some(countdown) = trip.countdown(Utc::now().date_naive()) {
        println!("  {countdown}");
    }
    println!("  id: {}", trip.id);
    let destinations = trip.destinations();
    if destinations.len() > 1 {
        println!("  destinations: {}", destinations.join(", "));
    }
    let (yours, others) = trip.party_split(user);
    if !yours.is_empty() {
        println!("  you: {}", yours.join(", "));
    }
    if !others.is_empty() {
        println!("  also travelling: {}", others.join(", "));
    }

    let visible = trip.visible_segments(user, show_others);
    let cancelled = trip.visible_cancelled(user, show_others);
    let hidden = trip.all_segments().count() - visible.len() - cancelled.len();
    let mut timeline: Vec<&Segment> = visible.iter().chain(&cancelled).copied().collect();
    timeline.sort_by_key(|s| (s.start.instant(), s.end.map(|e| e.instant())));
    for (date, segments) in group_by_day(&timeline) {
        println!("    {}", date.format("%a %-d %b %Y"));
        for segment in segments {
            if let Some(layover) = trip
                .segments
                .iter()
                .position(|s| std::ptr::eq(s, segment))
                .and_then(|index| trip.layover_before(index))
            {
                println!(
                    "      {:<14} {:<10} ({} in {})",
                    "",
                    "",
                    format_duration(layover.duration),
                    layover.at.label(),
                );
            }
            print_segment(trip, segment);
        }
    }
    if hidden > 0 {
        println!(
            "    ({hidden} {} for other travellers hidden; pass --show-others to reveal)",
            plural(hidden, "booking", "bookings"),
        );
    }
}

/// Group already-selected segments by their start date, in order.
/// Matches [`crate::trip::Trip::by_day`] but for a pre-filtered slice.
fn group_by_day<'a>(segments: &[&'a Segment]) -> Vec<(NaiveDate, Vec<&'a Segment>)> {
    let mut days: Vec<(NaiveDate, Vec<&'a Segment>)> = Vec::new();
    for &segment in segments {
        let date = segment.start.date();
        match days.last_mut() {
            Some((d, list)) if *d == date => list.push(segment),
            _ => days.push((date, vec![segment])),
        }
    }
    days
}

fn print_segment(trip: &Trip, segment: &Segment) {
    println!(
        "      {:<14} {:<10} {}{}",
        time_of(segment),
        segment.kind.label(),
        segment.summary(),
        if segment.cancelled {
            "  [cancelled]"
        } else {
            ""
        },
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
    if !segment.under_name.is_empty() {
        notes.push(segment.under_name.join(", "));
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
fn open_store() -> Result<Store> {
    let dir = wayfare::config::trips_dir()
        .context("neither XDG_DATA_HOME nor HOME is set, so there is nowhere to store trips")?;
    let store = Store::load(&dir)?;
    for (path, reason) in &store.failures {
        eprintln!("skipped {}: {reason}", path.display());
    }
    Ok(store)
}

/// Load the current view of trips, filing any the grouper has just
/// worked out.
fn current(config: &Config, grouping: &Grouper) -> Result<(Store, Vec<Trip>)> {
    let mut store = open_store()?;
    let scan = store::scan(
        config.reservations_dir.as_deref(),
        config.tickets_dir.as_deref(),
    )?;
    for (path, reason) in &scan.failures {
        eprintln!("skipped {}: {reason}", path.display());
    }
    let trips = trip::persist(&scan, grouping, &mut store)?;
    Ok((store, trips))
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
    let fields = edit::Fields {
        id,
        name,
        destinations,
        start,
        end,
    };
    let id = edit::create(&mut store, &trips, trip_id, &fields)?;
    println!("stored {id}");
    Ok(())
}

fn delete(id: &str) -> Result<()> {
    let mut store = open_store()?;
    edit::delete(&mut store, id)?;
    println!("deleted {id}");
    Ok(())
}

fn move_reservations(
    config: &Config,
    grouping: &Grouper,
    reservations: &[String],
    to: &str,
) -> Result<()> {
    let (mut store, trips) = current(config, grouping)?;
    edit::move_reservations(&mut store, &trips, reservations, to)?;
    println!("moved {} reservation(s) into {to}", reservations.len());
    Ok(())
}

fn merge(config: &Config, grouping: &Grouper, ids: &[String], name: Option<&str>) -> Result<()> {
    let (mut store, trips) = current(config, grouping)?;
    let id = edit::merge(&mut store, &trips, ids, name)?;
    println!("merged {} trips into {id}", ids.len());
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
    let new_id = edit::split(&mut store, &trips, from, reservations, Some(id), name)?;
    println!(
        "split {} reservation(s) out of {from} into {new_id}",
        reservations.len()
    );
    Ok(())
}
