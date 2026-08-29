use std::net::SocketAddr;
use std::path::PathBuf;

use anyhow::Result;
use chrono::Duration;
use clap::{Parser, Subcommand};
use tracing_subscriber::EnvFilter;

use tripmate::config::Config;
use tripmate::store;
use tripmate::trip::{self, Grouping};
use tripmate::web::{AppState, serve};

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
    #[command(subcommand)]
    command: Option<Command>,
}

#[derive(Subcommand)]
enum Command {
    /// Serve the web UI (the default).
    Web {
        #[arg(long, default_value = "127.0.0.1:3000")]
        listen: SocketAddr,
    },
    /// Print the inferred trips to stdout.
    List,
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

    let grouping = Grouping {
        max_gap: Duration::days(cli.max_gap_days),
        include_stationary: cli.include_stationary,
    };

    match cli.command.unwrap_or(Command::Web {
        listen: "127.0.0.1:3000".parse().expect("valid default address"),
    }) {
        Command::List => list(&config, grouping),
        Command::Web { listen } => {
            let state = AppState {
                reservations_dir: config.reservations_dir,
                tickets_dir: config.tickets_dir,
                grouping,
            };
            tokio::runtime::Runtime::new()?.block_on(serve(state, listen))
        }
    }
}

fn list(config: &Config, grouping: Grouping) -> Result<()> {
    let scan = store::scan(
        config.reservations_dir.as_deref(),
        config.tickets_dir.as_deref(),
    )?;
    for (path, reason) in &scan.failures {
        tracing::warn!(path = %path.display(), reason, "skipped unreadable artifact");
    }

    for trip in trip::group(&scan, grouping) {
        println!(
            "{}  {}  ({})",
            trip.start_date().format("%Y-%m-%d"),
            trip.title(),
            trip.id
        );
        for segment in &trip.segments {
            println!(
                "    {}  {:<10} {}",
                segment.start,
                segment.kind.label(),
                segment.summary()
            );
            for ticket in trip.tickets_for(segment) {
                println!("        ticket: {}", ticket.path.display());
            }
        }
    }
    Ok(())
}
