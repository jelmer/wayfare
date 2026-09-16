//! The stored trips: one YAML file per trip.
//!
//! Grouping ([`crate::trip`]) infers trips from timing and home
//! locations, which gets it right most of the time and can't get it
//! right always - only you know that a conference and the holiday
//! tacked onto the end are one trip, or two. This module is where
//! that judgement is recorded.
//!
//! Each trip is a file under the store directory, named for its id:
//!
//! ```yaml
//! id: 2026-04-rotterdam
//! name: RustWeek
//! destinations:
//!   - Netherlands
//! start: 2026-04-24
//! end: 2026-04-30
//! reservations:
//!   - 2026/eurostar-m2grpc-outbound.json
//!   - 2026/eurostar-m2grpc-return.json
//! ```
//!
//! One file per trip rather than one big index: they merge and diff
//! cleanly, a corrupt file costs you one trip rather than all of
//! them, and editing one by hand is obvious.
//!
//! A reservation is named by its path relative to the reservations
//! directory, including the year (`2026/...json`). The year matters:
//! mailsift's filenames are unique within a year but not across them,
//! and this archive already has one collision.

use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use chrono::NaiveDate;
use serde::{Deserialize, Serialize};

/// One stored trip.
///
/// Everything except `id` and `reservations` is denormalised from the
/// reservations it holds. That's deliberate: the file should be
/// readable and correctable on its own, without tripmate to interpret
/// it, and a name you chose must survive a rescan that would infer a
/// different one.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
// `default` so a hand-written file can omit a field; `load_one`
// still rejects one without an id.
#[serde(default)]
pub struct StoredTrip {
    pub id: String,
    /// What to call it. Falls back to the inferred title when unset.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    /// Where the trip went. Usually one entry - a country, unless
    /// that's the home country, in which case somewhere more useful.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub destinations: Vec<String>,
    pub start: NaiveDate,
    pub end: NaiveDate,
    /// Reservation paths relative to the reservations directory.
    /// Sorted, so a rewrite produces a stable diff.
    #[serde(default)]
    pub reservations: Vec<String>,
    /// Fields set by hand, which the automation must not overwrite.
    ///
    /// Everything else is re-derived when a trip's bookings change:
    /// adding a flight home should extend the end date and may change
    /// where the trip was to. A name or date you chose is a decision,
    /// though, and re-deriving over it would quietly undo your work -
    /// so those are listed here and left alone.
    ///
    /// Written last and omitted when empty, so an untouched trip's
    /// file stays as plain as it was.
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub pinned: BTreeSet<Field>,
}

/// A field of a trip that can be pinned by editing it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Field {
    Name,
    Destinations,
    Start,
    End,
}

impl StoredTrip {
    /// Filename this trip is stored under.
    fn file_name(&self) -> String {
        format!("{}.yaml", self.id)
    }

    /// Whether a field was set by hand and must be preserved.
    pub fn is_pinned(&self, field: Field) -> bool {
        self.pinned.contains(&field)
    }

    /// Mark a field as set by hand.
    pub fn pin(&mut self, field: Field) {
        self.pinned.insert(field);
    }
}

/// Every trip on disk, keyed by id.
#[derive(Debug, Default)]
pub struct Store {
    dir: PathBuf,
    trips: Vec<StoredTrip>,
    /// Reservation source paths the user has told the grouper to
    /// ignore. Without this, a booking taken off a trip by hand would
    /// simply be re-absorbed the next time `persist` runs.
    orphans: BTreeSet<String>,
    /// Reservation source paths the user has dismissed from the
    /// unfiled page: bookings that belong to no trip and never will,
    /// like a cancelled booking or a local restaurant reservation.
    /// Kept separate from `orphans` because the two answer different
    /// questions - an orphan is off a trip but still wants filing,
    /// a dismissed reservation wants nothing.
    dismissed: BTreeSet<String>,
    /// Files that couldn't be read or parsed, as `(path, reason)`.
    /// Reported rather than swallowed: a trip silently vanishing
    /// because of a typo would be worse than a loud complaint.
    pub failures: Vec<(PathBuf, String)>,
}

/// Filename the orphan list is stored under, inside the trips dir.
/// Leading dot so `Store::load` doesn't pick it up as a trip file.
const ORPHANS_FILE: &str = ".orphans.yaml";

/// Filename the dismissed list is stored under, alongside the orphan
/// list and hidden from `Store::load` the same way.
const DISMISSED_FILE: &str = ".dismissed.yaml";

/// The on-disk shape of both sidecars: orphans and dismissals are
/// each just a list of reservation source paths.
#[derive(Debug, Default, Serialize, Deserialize)]
#[serde(default)]
struct ReservationList {
    reservations: BTreeSet<String>,
}

impl Store {
    /// Read every trip under `dir`. A missing directory is an empty
    /// store: nothing has been saved yet.
    pub fn load(dir: &Path) -> Result<Self> {
        let mut store = Store {
            dir: dir.to_path_buf(),
            ..Default::default()
        };

        let entries = match fs::read_dir(dir) {
            Ok(e) => e,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(store),
            Err(e) => return Err(e).with_context(|| format!("reading {}", dir.display())),
        };

        let mut paths: Vec<PathBuf> = Vec::new();
        for entry in entries {
            let entry = entry.with_context(|| format!("reading {}", dir.display()))?;
            let path = entry.path();
            if !path.is_file() || !path.extension().is_some_and(|e| e == "yaml" || e == "yml") {
                continue;
            }
            // Dotfiles are metadata (the orphan list, atomic-write
            // tempfiles, hand-kept scratch); trips live under their id.
            let dotfile = path
                .file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.starts_with('.'));
            if dotfile {
                continue;
            }
            paths.push(path);
        }
        // Sorted so a listing is reproducible.
        paths.sort();

        for path in paths {
            match load_one(&path) {
                Ok(trip) => store.trips.push(trip),
                Err(e) => store.failures.push((path, format!("{e:#}"))),
            }
        }

        store.orphans = read_list(dir, ORPHANS_FILE, "orphans", &mut store.failures)?;
        store.dismissed = read_list(dir, DISMISSED_FILE, "dismissed", &mut store.failures)?;

        Ok(store)
    }

    /// Reservation source paths the user has excluded from grouping.
    pub fn orphans(&self) -> &BTreeSet<String> {
        &self.orphans
    }

    /// Add a reservation to the orphan list and persist. A no-op if it
    /// is already listed.
    pub fn orphan(&mut self, reservation: &str) -> Result<()> {
        if self.orphans.insert(reservation.to_string()) {
            self.write_orphans()?;
        }
        Ok(())
    }

    /// Take a reservation off the orphan list. A no-op if it wasn't on
    /// it. Called whenever the user files an orphan into a trip.
    pub fn unorphan(&mut self, reservation: &str) -> Result<()> {
        if self.orphans.remove(reservation) {
            self.write_orphans()?;
        }
        Ok(())
    }

    /// Reservation source paths the user has dismissed as belonging
    /// to no trip.
    pub fn dismissed(&self) -> &BTreeSet<String> {
        &self.dismissed
    }

    /// Dismiss a reservation from the unfiled page and persist. A
    /// no-op if it is already dismissed.
    pub fn dismiss(&mut self, reservation: &str) -> Result<()> {
        if self.dismissed.insert(reservation.to_string()) {
            self.write_dismissed()?;
        }
        Ok(())
    }

    /// Bring a dismissed reservation back to the unfiled page. A
    /// no-op if it wasn't dismissed.
    pub fn undismiss(&mut self, reservation: &str) -> Result<()> {
        if self.dismissed.remove(reservation) {
            self.write_dismissed()?;
        }
        Ok(())
    }

    fn write_orphans(&self) -> Result<()> {
        write_list(&self.dir, ORPHANS_FILE, &self.orphans, "orphans")
    }

    fn write_dismissed(&self) -> Result<()> {
        write_list(&self.dir, DISMISSED_FILE, &self.dismissed, "dismissed")
    }

    pub fn trips(&self) -> &[StoredTrip] {
        &self.trips
    }

    pub fn get(&self, id: &str) -> Option<&StoredTrip> {
        self.trips.iter().find(|t| t.id == id)
    }

    /// Which stored trip claims this reservation, if any.
    pub fn trip_for(&self, reservation: &str) -> Option<&StoredTrip> {
        self.trips
            .iter()
            .find(|t| t.reservations.iter().any(|r| r == reservation))
    }

    /// Every reservation claimed by some stored trip.
    pub fn claimed(&self) -> BTreeSet<&str> {
        self.trips
            .iter()
            .flat_map(|t| t.reservations.iter().map(String::as_str))
            .collect()
    }

    /// Write a trip, replacing any existing one with the same id.
    pub fn save(&mut self, mut trip: StoredTrip) -> Result<()> {
        if trip.id.trim().is_empty() {
            bail!("a trip needs an id");
        }
        // Reject an id that would escape the store directory or
        // collide with a dotfile; ids are generated, but a
        // hand-edited file can carry anything.
        if !trip
            .id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_'))
        {
            bail!(
                "trip id {:?} must be ASCII alphanumeric, dashes or underscores",
                trip.id
            );
        }
        // A trip that ends before it starts has no sensible rendering:
        // the date range reads backwards and the night count goes
        // negative. Refuse it here so every caller - the CLI, the web
        // forms and a hand-edited file - is held to the same rule.
        if trip.end < trip.start {
            bail!(
                "trip {:?} ends ({}) before it starts ({})",
                trip.id,
                trip.end,
                trip.start
            );
        }
        trip.reservations.sort();
        trip.reservations.dedup();

        let path = self.dir.join(trip.file_name());
        let body = serde_norway::to_string(&trip)
            .with_context(|| format!("serialising trip {}", trip.id))?;
        write_atomic(&path, body.as_bytes())?;

        match self.trips.iter_mut().find(|t| t.id == trip.id) {
            Some(existing) => *existing = trip,
            None => self.trips.push(trip),
        }
        Ok(())
    }

    /// Delete a trip. Its reservations go back to being grouped
    /// automatically; nothing in the mailsift archive is touched.
    pub fn delete(&mut self, id: &str) -> Result<()> {
        let Some(index) = self.trips.iter().position(|t| t.id == id) else {
            bail!("no such trip: {id}");
        };
        let path = self.dir.join(self.trips[index].file_name());
        match fs::remove_file(&path) {
            Ok(()) => {}
            // Already gone on disk: drop it from memory rather than
            // failing, so the store converges on what's actually there.
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(e).with_context(|| format!("removing {}", path.display())),
        }
        self.trips.remove(index);
        Ok(())
    }
}

/// Read one of the reservation-list sidecars (orphans, dismissed).
/// A missing file is an empty list; an unparsable one is reported
/// through `failures` rather than losing every trip in the directory.
fn read_list(
    dir: &Path,
    name: &str,
    what: &str,
    failures: &mut Vec<(PathBuf, String)>,
) -> Result<BTreeSet<String>> {
    let path = dir.join(name);
    match fs::read_to_string(&path) {
        Ok(body) => match serde_norway::from_str::<ReservationList>(&body) {
            Ok(file) => Ok(file.reservations),
            Err(e) => {
                failures.push((path, format!("parsing {what}: {e:#}")));
                Ok(BTreeSet::new())
            }
        },
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(BTreeSet::new()),
        Err(e) => Err(e).with_context(|| format!("reading {}", path.display())),
    }
}

/// Persist one of those lists, removing the file when the list is
/// empty so an untouched trips directory stays clean.
fn write_list(dir: &Path, name: &str, list: &BTreeSet<String>, what: &str) -> Result<()> {
    let path = dir.join(name);
    if list.is_empty() {
        return match fs::remove_file(&path) {
            Ok(()) => Ok(()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(e) => Err(e).with_context(|| format!("removing {}", path.display())),
        };
    }
    let body = serde_norway::to_string(&ReservationList {
        reservations: list.clone(),
    })
    .with_context(|| format!("serialising {what}"))?;
    write_atomic(&path, body.as_bytes())
}

fn load_one(path: &Path) -> Result<StoredTrip> {
    let body = fs::read_to_string(path).with_context(|| format!("reading {}", path.display()))?;
    let trip: StoredTrip =
        serde_norway::from_str(&body).with_context(|| format!("parsing {}", path.display()))?;
    if trip.id.trim().is_empty() {
        bail!("{}: trip has no id", path.display());
    }
    Ok(trip)
}

/// Write via a temporary file and rename, so an interrupted write
/// can't leave a half-written trip behind. Mirrors what mailsift does
/// for its own artifacts.
fn write_atomic(path: &Path, body: &[u8]) -> Result<()> {
    let parent = path
        .parent()
        .with_context(|| format!("{} has no parent directory", path.display()))?;
    fs::create_dir_all(parent).with_context(|| format!("creating {}", parent.display()))?;

    let tmp = parent.join(format!(
        ".{}.tmp",
        path.file_name().and_then(|n| n.to_str()).unwrap_or("trip")
    ));
    fs::write(&tmp, body).with_context(|| format!("writing {}", tmp.display()))?;
    fs::rename(&tmp, path).with_context(|| format!("renaming into {}", path.display()))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn trip(id: &str, reservations: &[&str]) -> StoredTrip {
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

    #[test]
    fn a_saved_trip_reads_back() {
        let tmp = tempfile::tempdir().unwrap();
        let mut store = Store::load(tmp.path()).unwrap();
        assert_eq!(store.trips().len(), 0);

        let mut t = trip("2026-05-lisbon", &["2026/klm-a.json"]);
        t.name = Some("Holiday".to_string());
        t.destinations = vec!["Portugal".to_string()];
        store.save(t.clone()).unwrap();

        let reloaded = Store::load(tmp.path()).unwrap();
        assert_eq!(reloaded.failures.len(), 0);
        assert_eq!(reloaded.trips(), &[t]);
    }

    /// The file is meant to be read and corrected by hand, so its
    /// shape is part of the contract.
    #[test]
    fn the_yaml_is_readable() {
        let tmp = tempfile::tempdir().unwrap();
        let mut store = Store::load(tmp.path()).unwrap();
        let mut t = trip("2026-05-lisbon", &["2026/klm-a.json"]);
        t.name = Some("Holiday".to_string());
        t.destinations = vec!["Portugal".to_string()];
        store.save(t).unwrap();

        let body = fs::read_to_string(tmp.path().join("2026-05-lisbon.yaml")).unwrap();
        assert_eq!(
            body,
            "id: 2026-05-lisbon\n\
             name: Holiday\n\
             destinations:\n\
             - Portugal\n\
             start: 2026-05-14\n\
             end: 2026-05-17\n\
             reservations:\n\
             - 2026/klm-a.json\n"
        );
    }

    #[test]
    fn saving_the_same_id_replaces_rather_than_duplicates() {
        let tmp = tempfile::tempdir().unwrap();
        let mut store = Store::load(tmp.path()).unwrap();
        store.save(trip("t1", &["2026/a.json"])).unwrap();
        store.save(trip("t1", &["2026/b.json"])).unwrap();

        assert_eq!(store.trips().len(), 1);
        assert_eq!(store.trips()[0].reservations, vec!["2026/b.json"]);
        let reloaded = Store::load(tmp.path()).unwrap();
        assert_eq!(reloaded.trips().len(), 1);
    }

    #[test]
    fn reservations_are_sorted_and_deduped() {
        let tmp = tempfile::tempdir().unwrap();
        let mut store = Store::load(tmp.path()).unwrap();
        store
            .save(trip("t1", &["2026/b.json", "2026/a.json", "2026/b.json"]))
            .unwrap();
        assert_eq!(
            store.trips()[0].reservations,
            vec!["2026/a.json", "2026/b.json"]
        );
    }

    #[test]
    fn deleting_removes_the_file() {
        let tmp = tempfile::tempdir().unwrap();
        let mut store = Store::load(tmp.path()).unwrap();
        store.save(trip("t1", &["2026/a.json"])).unwrap();
        assert!(tmp.path().join("t1.yaml").exists());

        store.delete("t1").unwrap();
        assert!(!tmp.path().join("t1.yaml").exists());
        assert_eq!(store.trips().len(), 0);
        assert!(store.delete("t1").is_err(), "deleting twice should fail");
    }

    #[test]
    fn trip_for_finds_the_claimant() {
        let tmp = tempfile::tempdir().unwrap();
        let mut store = Store::load(tmp.path()).unwrap();
        store.save(trip("t1", &["2026/a.json"])).unwrap();
        store.save(trip("t2", &["2026/b.json"])).unwrap();

        assert_eq!(
            store.trip_for("2026/a.json").map(|t| t.id.as_str()),
            Some("t1")
        );
        assert_eq!(
            store.trip_for("2026/b.json").map(|t| t.id.as_str()),
            Some("t2")
        );
        assert_eq!(store.trip_for("2026/c.json"), None);
        assert_eq!(
            store.claimed().into_iter().collect::<Vec<_>>(),
            vec!["2026/a.json", "2026/b.json"]
        );
    }

    /// An id names a file, so it must not be able to escape the store
    /// directory - these files are hand-editable.
    #[test]
    fn a_traversing_id_is_refused() {
        let tmp = tempfile::tempdir().unwrap();
        let mut store = Store::load(tmp.path()).unwrap();
        for bad in ["../escape", "a/b", "", "  "] {
            assert!(
                store.save(trip(bad, &[])).is_err(),
                "should refuse id {bad:?}"
            );
        }
    }

    /// One unparseable file must not hide every other trip, but it
    /// must be reported.
    #[test]
    fn a_broken_file_is_reported_not_swallowed() {
        let tmp = tempfile::tempdir().unwrap();
        fs::write(tmp.path().join("broken.yaml"), "id: [this is not a string").unwrap();
        fs::write(
            tmp.path().join("good.yaml"),
            "id: good\nstart: 2026-05-14\nend: 2026-05-17\nreservations: []\n",
        )
        .unwrap();

        let store = Store::load(tmp.path()).unwrap();
        assert_eq!(store.trips().len(), 1);
        assert_eq!(store.trips()[0].id, "good");
        assert_eq!(store.failures.len(), 1);
        assert!(store.failures[0].0.ends_with("broken.yaml"));
    }

    /// Deleting a trip must not disturb the others.
    #[test]
    fn deleting_leaves_other_trips_alone() {
        let tmp = tempfile::tempdir().unwrap();
        let mut store = Store::load(tmp.path()).unwrap();
        store.save(trip("t1", &["2026/a.json"])).unwrap();
        store.save(trip("t2", &["2026/b.json"])).unwrap();

        store.delete("t1").unwrap();
        let reloaded = Store::load(tmp.path()).unwrap();
        assert_eq!(reloaded.trips().len(), 1);
        assert_eq!(reloaded.trips()[0].id, "t2");
    }

    /// A half-written file would be worse than no write at all, so
    /// the temporary file must not be left behind or picked up.
    #[test]
    fn writing_leaves_no_temporary_file() {
        let tmp = tempfile::tempdir().unwrap();
        let mut store = Store::load(tmp.path()).unwrap();
        store.save(trip("t1", &["2026/a.json"])).unwrap();

        let names: Vec<String> = fs::read_dir(tmp.path())
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(names, vec!["t1.yaml".to_string()]);
    }

    #[test]
    fn a_missing_directory_is_an_empty_store() {
        let tmp = tempfile::tempdir().unwrap();
        let store = Store::load(&tmp.path().join("nope")).unwrap();
        assert_eq!(store.trips().len(), 0);
        assert_eq!(store.failures.len(), 0);
    }

    #[test]
    fn orphans_persist_across_reload() {
        let tmp = tempfile::tempdir().unwrap();
        let mut store = Store::load(tmp.path()).unwrap();
        store.orphan("2026/a.json").unwrap();
        store.orphan("2026/b.json").unwrap();

        let reloaded = Store::load(tmp.path()).unwrap();
        assert_eq!(reloaded.failures.len(), 0);
        assert_eq!(
            reloaded.orphans().iter().cloned().collect::<Vec<_>>(),
            vec!["2026/a.json".to_string(), "2026/b.json".to_string()]
        );
    }

    #[test]
    fn unorphaning_the_last_entry_removes_the_file() {
        let tmp = tempfile::tempdir().unwrap();
        let mut store = Store::load(tmp.path()).unwrap();
        store.orphan("2026/a.json").unwrap();
        assert!(tmp.path().join(ORPHANS_FILE).exists());

        store.unorphan("2026/a.json").unwrap();
        assert!(!tmp.path().join(ORPHANS_FILE).exists());
        assert!(store.orphans().is_empty());
    }

    /// Dismissals are kept in their own file, so a reservation can
    /// be dismissed and orphaned at once without the two lists
    /// treading on each other.
    #[test]
    fn dismissals_persist_separately_from_orphans() {
        let tmp = tempfile::tempdir().unwrap();
        let mut store = Store::load(tmp.path()).unwrap();
        store.orphan("2026/a.json").unwrap();
        store.dismiss("2026/a.json").unwrap();
        store.dismiss("2026/b.json").unwrap();

        let reloaded = Store::load(tmp.path()).unwrap();
        assert_eq!(reloaded.failures.len(), 0);
        assert_eq!(
            reloaded.dismissed().iter().cloned().collect::<Vec<_>>(),
            vec!["2026/a.json".to_string(), "2026/b.json".to_string()]
        );
        assert_eq!(
            reloaded.orphans().iter().cloned().collect::<Vec<_>>(),
            vec!["2026/a.json".to_string()]
        );
    }

    #[test]
    fn undismissing_the_last_entry_removes_the_file() {
        let tmp = tempfile::tempdir().unwrap();
        let mut store = Store::load(tmp.path()).unwrap();
        store.dismiss("2026/a.json").unwrap();
        assert!(tmp.path().join(DISMISSED_FILE).exists());

        store.undismiss("2026/a.json").unwrap();
        assert!(!tmp.path().join(DISMISSED_FILE).exists());
        assert!(store.dismissed().is_empty());
    }

    /// A trip that ends before it starts is nonsense the rest of the
    /// code has no answer for: the header renders "10 - 1 May 2026"
    /// and the night count goes negative. The API already refuses a
    /// backwards `?from=`/`?to=` range, so refuse it here too.
    #[test]
    fn a_trip_cannot_end_before_it_starts() {
        let tmp = tempfile::tempdir().unwrap();
        let mut store = Store::load(tmp.path()).unwrap();
        let mut t = trip("backwards", &[]);
        t.start = NaiveDate::from_ymd_opt(2026, 5, 10).unwrap();
        t.end = NaiveDate::from_ymd_opt(2026, 5, 1).unwrap();

        let err = store.save(t).unwrap_err().to_string();
        assert_eq!(
            err,
            "trip \"backwards\" ends (2026-05-01) before it starts (2026-05-10)"
        );
        assert_eq!(store.trips().len(), 0);
        assert!(!tmp.path().join("backwards.yaml").exists());
    }

    /// A single-day trip is ordinary, not backwards.
    #[test]
    fn a_trip_may_start_and_end_on_the_same_day() {
        let tmp = tempfile::tempdir().unwrap();
        let mut store = Store::load(tmp.path()).unwrap();
        let mut t = trip("day-trip", &[]);
        t.end = t.start;

        store.save(t).unwrap();
        assert_eq!(store.trips().len(), 1);
    }

    /// The orphan file lives inside the trips dir but must not be
    /// picked up as a trip. Its leading dot is what keeps it out.
    #[test]
    fn the_orphan_file_is_not_read_as_a_trip() {
        let tmp = tempfile::tempdir().unwrap();
        let mut store = Store::load(tmp.path()).unwrap();
        store.orphan("2026/a.json").unwrap();

        let reloaded = Store::load(tmp.path()).unwrap();
        assert_eq!(reloaded.trips().len(), 0);
        assert_eq!(reloaded.failures.len(), 0);
    }
}
