//! Reading mailsift's artifact directories off disk.
//!
//! Two directories matter here, both laid out as `<year>/<name>`:
//!
//! - `reservations_dir`, holding one JSON document per booking leg,
//!   named `<provider-slug>-<number>[-<date>].json`.
//! - `tickets_dir`, holding opaque blobs (`<slug>.<ext>`) each with a
//!   `<slug>.meta.json` sidecar naming the blob and carrying the
//!   booking reference of the reservation it was extracted alongside.
//!
//! Nothing is written back: mailsift owns these directories, and
//! tripmate is a reader.
//!
//! A file that doesn't parse is reported and skipped rather than
//! failing the scan. One vendor's malformed record shouldn't hide
//! every other trip, but it shouldn't vanish silently either, so the
//! failures come back with the results for the caller to log.

use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use serde::Deserialize;

use crate::model::{Segment, parse};

/// A reservation record read from disk, with the segments it yielded.
#[derive(Debug)]
pub struct Reservation {
    pub path: PathBuf,
    pub segments: Vec<Segment>,
}

/// A filed ticket blob and what its sidecar says about it.
#[derive(Debug, Clone)]
pub struct Ticket {
    /// The blob itself, as filed by mailsift.
    pub path: PathBuf,
    pub slug: String,
    pub content_type: String,
    /// Booking reference of the reservation this ticket came in with.
    /// This is what attaches the ticket to a segment.
    pub reservation_number: Option<String>,
    pub under_name: Option<String>,
    pub provider: Option<String>,
}

/// The sidecar mailsift writes beside each ticket blob.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Sidecar {
    slug: String,
    /// Basename of the blob this sidecar describes. Trusted only as a
    /// filename; see [`load_ticket`].
    file: String,
    #[serde(default)]
    content_type: Option<String>,
    #[serde(default)]
    reservation_number: Option<String>,
    #[serde(default)]
    under_name: Option<String>,
    #[serde(default)]
    provider: Option<String>,
}

/// Everything read in one pass over the configured directories.
#[derive(Debug, Default)]
pub struct Scan {
    pub reservations: Vec<Reservation>,
    pub tickets: Vec<Ticket>,
    /// Files that couldn't be read or parsed, as `(path, reason)`.
    pub failures: Vec<(PathBuf, String)>,
}

impl Scan {
    pub fn segments(&self) -> impl Iterator<Item = &Segment> {
        self.reservations.iter().flat_map(|r| r.segments.iter())
    }
}

/// Read every reservation and ticket under the given directories.
///
/// A directory that doesn't exist is treated as empty: mailsift only
/// creates one once it has something to file, so a missing directory
/// means "nothing yet" rather than a misconfiguration.
pub fn scan(reservations_dir: Option<&Path>, tickets_dir: Option<&Path>) -> Result<Scan> {
    let mut out = Scan::default();
    if let Some(dir) = reservations_dir {
        for path in json_files(dir, &mut out.failures)? {
            match load_reservation(&path, dir) {
                Ok(r) => out.reservations.push(r),
                Err(e) => out.failures.push((path, format!("{e:#}"))),
            }
        }
    }
    if let Some(dir) = tickets_dir {
        for path in json_files(dir, &mut out.failures)? {
            // Only sidecars describe tickets; the blobs themselves are
            // reached through them. A `.ticket.json` blob would land
            // here too, which is exactly why mailsift gives sidecars
            // the `.meta.json` infix.
            if !path
                .file_name()
                .is_some_and(|n| n.to_str().is_some_and(|n| n.ends_with(".meta.json")))
            {
                continue;
            }
            match load_ticket(&path) {
                Ok(t) => out.tickets.push(t),
                Err(e) => out.failures.push((path, format!("{e:#}"))),
            }
        }
    }
    Ok(out)
}

/// Collect `<dir>/<year>/*.json`, sorted so a scan is reproducible.
///
/// Only the one year level is walked: that is the layout mailsift
/// writes, and descending further would pick up whatever else the user
/// keeps nearby.
fn json_files(dir: &Path, failures: &mut Vec<(PathBuf, String)>) -> Result<Vec<PathBuf>> {
    let mut out = Vec::new();
    for year_dir in subdirs(dir)? {
        let entries = match fs::read_dir(&year_dir) {
            Ok(e) => e,
            Err(e) => {
                failures.push((year_dir, format!("reading directory: {e}")));
                continue;
            }
        };
        for entry in entries {
            let entry = entry.with_context(|| format!("reading {}", dir.display()))?;
            let path = entry.path();
            if path.extension().is_some_and(|e| e == "json") && path.is_file() {
                out.push(path);
            }
        }
    }
    out.sort();
    Ok(out)
}

/// Year subdirectories of `dir`, or an empty list if `dir` is absent.
fn subdirs(dir: &Path) -> Result<Vec<PathBuf>> {
    let entries = match fs::read_dir(dir) {
        Ok(e) => e,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(e).with_context(|| format!("reading {}", dir.display())),
    };
    let mut out = Vec::new();
    for entry in entries {
        let entry = entry.with_context(|| format!("reading {}", dir.display()))?;
        if entry.file_type()?.is_dir() {
            out.push(entry.path());
        }
    }
    out.sort();
    Ok(out)
}

fn load_reservation(path: &Path, root: &Path) -> Result<Reservation> {
    let body = fs::read_to_string(path).with_context(|| format!("reading {}", path.display()))?;
    let doc: serde_json::Value =
        serde_json::from_str(&body).with_context(|| format!("parsing {}", path.display()))?;

    // The id a stored trip refers to: the path below the reservations
    // directory, so it survives the directory being moved.
    let source = path
        .strip_prefix(root)
        .unwrap_or(path)
        .to_string_lossy()
        .into_owned();
    let mut segments = parse(&doc);
    for segment in &mut segments {
        segment.source = source.clone();
    }
    Ok(Reservation {
        path: path.to_path_buf(),
        segments,
    })
}

fn load_ticket(path: &Path) -> Result<Ticket> {
    let body = fs::read_to_string(path).with_context(|| format!("reading {}", path.display()))?;
    let sidecar: Sidecar =
        serde_json::from_str(&body).with_context(|| format!("parsing {}", path.display()))?;

    // The sidecar's `file` is data, not a path we control, so take
    // only its final component and resolve it against the sidecar's
    // own directory. A sidecar naming `../../etc/passwd` then
    // resolves to a sibling that simply doesn't exist.
    let name = Path::new(&sidecar.file)
        .file_name()
        .with_context(|| format!("{}: sidecar names no file", path.display()))?;
    let blob = path
        .parent()
        .with_context(|| format!("{}: has no parent directory", path.display()))?
        .join(name);

    Ok(Ticket {
        path: blob,
        slug: sidecar.slug,
        content_type: sidecar
            .content_type
            .unwrap_or_else(|| "application/octet-stream".to_string()),
        reservation_number: sidecar.reservation_number,
        under_name: sidecar.under_name,
        provider: sidecar.provider,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Build a mailsift-shaped directory: `<root>/<kind>/<year>/<file>`.
    fn write(root: &Path, rel: &str, body: &str) {
        let path = root.join(rel);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, body).unwrap();
    }

    #[test]
    fn reads_reservations_and_tickets() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        write(
            root,
            "reservations/2026/klm-xk9p2r-2026-05-14.json",
            r#"{"@type":"FlightReservation","reservationNumber":"XK9P2R",
                "reservationFor":{"flightNumber":"1023",
                  "airline":{"iataCode":"KL","name":"KLM"},
                  "departureAirport":{"iataCode":"AMS"},
                  "arrivalAirport":{"iataCode":"LIS"},
                  "departureTime":"2026-05-14T07:25:00+02:00"}}"#,
        );
        write(
            root,
            "tickets/2026/klm-kl1023-2026-05-14.meta.json",
            r#"{"slug":"klm-kl1023-2026-05-14","file":"klm-kl1023-2026-05-14.pdf",
                "contentType":"application/pdf","reservationNumber":"XK9P2R",
                "underName":"Jelmer Vernooij","provider":"KLM"}"#,
        );
        write(root, "tickets/2026/klm-kl1023-2026-05-14.pdf", "%PDF-1.4");

        let scan = scan(
            Some(&root.join("reservations")),
            Some(&root.join("tickets")),
        )
        .unwrap();

        assert_eq!(scan.failures.len(), 0);
        assert_eq!(scan.segments().count(), 1);
        assert_eq!(scan.tickets.len(), 1);
        let ticket = &scan.tickets[0];
        assert_eq!(ticket.slug, "klm-kl1023-2026-05-14");
        assert_eq!(ticket.reservation_number.as_deref(), Some("XK9P2R"));
        assert_eq!(ticket.content_type, "application/pdf");
        assert_eq!(
            ticket.path,
            root.join("tickets/2026/klm-kl1023-2026-05-14.pdf")
        );
    }

    /// A ticket blob may itself be named `<slug>.ticket.json`, which
    /// lands in the same directory as the sidecars. Only the
    /// `.meta.json` infix marks a real sidecar.
    #[test]
    fn a_json_ticket_blob_is_not_read_as_a_sidecar() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        write(root, "tickets/2026/pass.json", r#"{"not":"a sidecar"}"#);

        let scan = scan(None, Some(&root.join("tickets"))).unwrap();
        assert_eq!(scan.tickets.len(), 0);
        assert_eq!(scan.failures.len(), 0);
    }

    /// The sidecar's `file` is data written by an extractor, so it
    /// must not be able to name a path outside its own directory.
    #[test]
    fn a_sidecar_cannot_escape_its_directory() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        write(
            root,
            "tickets/2026/evil.meta.json",
            r#"{"slug":"evil","file":"../../../../etc/passwd"}"#,
        );

        let scan = scan(None, Some(&root.join("tickets"))).unwrap();
        assert_eq!(scan.tickets.len(), 1);
        assert_eq!(scan.tickets[0].path, root.join("tickets/2026/passwd"));
    }

    #[test]
    fn a_missing_directory_scans_as_empty() {
        let tmp = tempfile::tempdir().unwrap();
        let scan = scan(
            Some(&tmp.path().join("nope")),
            Some(&tmp.path().join("also-nope")),
        )
        .unwrap();
        assert_eq!(scan.reservations.len(), 0);
        assert_eq!(scan.tickets.len(), 0);
        assert_eq!(scan.failures.len(), 0);
    }

    /// One malformed record must not hide the rest, but it must be
    /// reported rather than vanishing.
    #[test]
    fn a_malformed_record_is_reported_and_skipped() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        write(root, "reservations/2026/broken.json", "{not json");
        write(
            root,
            "reservations/2026/good.json",
            r#"{"@type":"LodgingReservation","reservationNumber":"H1",
                "checkinDate":"2026-05-14","reservationFor":{"name":"Hotel"}}"#,
        );

        let scan = scan(Some(&root.join("reservations")), None).unwrap();
        assert_eq!(scan.segments().count(), 1);
        assert_eq!(scan.failures.len(), 1);
        assert!(
            scan.failures[0].0.ends_with("broken.json"),
            "unexpected failure path: {:?}",
            scan.failures[0]
        );
    }

    /// mailsift files under `<year>/`; a stray file at the top level
    /// isn't part of that layout.
    #[test]
    fn files_outside_a_year_directory_are_ignored() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        write(
            root,
            "reservations/stray.json",
            r#"{"@type":"EmailMessage"}"#,
        );

        let scan = scan(Some(&root.join("reservations")), None).unwrap();
        assert_eq!(scan.reservations.len(), 0);
        assert_eq!(scan.failures.len(), 0);
    }
}
