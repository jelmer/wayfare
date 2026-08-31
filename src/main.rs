use std::fmt::Write as _;
use std::path::PathBuf;

use anyhow::Result;
use chrono::{Datelike, Duration, NaiveDate, Utc};
use clap::{Parser, Subcommand};
use tracing_subscriber::EnvFilter;

use tripmate::config::Config;
use tripmate::model::Segment;
use tripmate::store;
use tripmate::trip::{self, Grouper, Grouping, Trip};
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
    let scan = store::scan(
        config.reservations_dir.as_deref(),
        config.tickets_dir.as_deref(),
    )?;

    // Unreadable files are reported on stderr, so a redirected stdout
    // stays a clean list of trips.
    for (path, reason) in &scan.failures {
        eprintln!("skipped {}: {reason}", path.display());
    }

    let trips = trip::group(&scan, grouping);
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
        "\n  {}  {}  ({nights})",
        date_range(trip.start_date(), trip.end_date()),
        trip.title(),
    );
    println!("  id: {}", trip.id);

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
