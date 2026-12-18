//! `incidents.toml`: the alert inbox's incidents, kept across restarts.
//!
//! It sits in Flint's config directory beside `settings.toml`, readable by its owner only: each
//! incident keeps the API server URL it was raised on, which may hold credentials.
//!
//! - **Shared.** Flint processes on different kubeconfigs use one config directory, so a save
//!   merges with the file under a cross-process lock, incident by incident ([`Incident::id`]).
//! - **Bounded.** At most [`MAX_PER_CLUSTER`] per context and server, so a noisy cluster cannot
//!   push out another's history, and [`MAX_INCIDENTS`] in all. The oldest go first.
//! - **Typed and versioned.** Every field is a named TOML value, under [`FORMAT_VERSION`].
//! - **Never in the way.** A file that is missing, too large, not TOML or of another version
//!   reads as no history, and one bad incident is skipped alone. Nothing here fails a start.

// module-tests: incident_history_tests.rs

use std::collections::{HashMap, HashSet};
use std::io::{self, Read as _};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use k8s_openapi::jiff::Timestamp;
use serde::{Deserialize, Serialize};

use crate::alerts::{Alert, AlertEvent, AlertKey, AlertSummary, FleetSummary};
use crate::problems::{ProblemSeverity, known_summary};
use crate::settings::{SettingsError, lock_file, write_private_atomic};

pub const INCIDENTS_FILE: &str = "incidents.toml";
pub const FORMAT_VERSION: u32 = 1;
/// The most incidents kept for one context on one server.
pub const MAX_PER_CLUSTER: usize = 20;
/// The most incidents kept in all.
pub const MAX_INCIDENTS: usize = 200;

/// A larger file is not one Flint wrote.
const MAX_FILE_BYTES: u64 = 4 * 1024 * 1024;
const MAX_SERVER_BYTES: usize = 4096;
const MAX_CONTEXT_BYTES: usize = 4096;
const MAX_TITLE_BYTES: usize = 1024;
const MAX_BODY_BYTES: usize = 4096;
const MAX_ID_BYTES: usize = 128;

/// What became of an incident's notification.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum IncidentDelivery {
    /// Notifications were off for its cluster.
    Off,
    Accepted,
    Cancelled,
    NotPermitted,
    NeedsAppBundle,
    /// No answer, including one still waited for when the app ended.
    Unanswered,
    Failed,
    /// Never sent: too many waited for the permission to notify.
    Dropped,
}

/// One incident of the inbox.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Incident {
    /// Names it in every run and process, whatever its tag is there.
    pub id: String,
    /// How many times its state changed since it was raised. Of two copies, the higher wins.
    pub revision: u32,
    /// The kubeconfig context that raised it.
    pub cluster: Arc<str>,
    /// That context's API server then, compared exactly. For matching, never for showing.
    pub server: String,
    /// When it was raised.
    pub at: Timestamp,
    /// The notification's text, as shown.
    pub title: String,
    pub body: String,
    pub delivery: IncidentDelivery,
    pub acknowledged: bool,
    pub snoozed_until: Option<Timestamp>,
    /// Its `cluster` (a fleet summary's `first`) is [`Self::cluster`].
    pub event: AlertEvent,
}

#[derive(Serialize)]
struct FileOut {
    version: u32,
    incidents: Vec<Record>,
}

#[derive(Serialize, Deserialize)]
struct Record {
    id: String,
    revision: u32,
    cluster: String,
    server: String,
    raised_at: String,
    title: String,
    body: String,
    delivery: IncidentDelivery,
    acknowledged: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    snoozed_until: Option<String>,
    event: EventRecord,
}

#[derive(Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum EventRecord {
    Raised(AlertRecord),
    Resolved(AlertRecord),
    Summary {
        new: u32,
        resolved: u32,
        untracked: u32,
        highest: Option<ProblemSeverity>,
    },
    FleetSummary {
        clusters: u32,
        new: u32,
        resolved: u32,
        untracked: u32,
        highest: Option<ProblemSeverity>,
    },
    ClusterUnavailable {
        open: u32,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        reason: Option<crate::alerts::CoverageLoss>,
    },
    ClusterAvailable,
}

#[derive(Serialize, Deserialize)]
struct AlertRecord {
    affected: u32,
    summary: String,
    key: AlertKey,
}

impl Record {
    fn of(incident: &Incident) -> Self {
        let alert = |alert: &Alert| AlertRecord {
            affected: alert.affected,
            summary: alert.summary.to_owned(),
            key: alert.key.clone(),
        };
        let event = match &incident.event {
            AlertEvent::Raised(a) => EventRecord::Raised(alert(a)),
            AlertEvent::Resolved(a) => EventRecord::Resolved(alert(a)),
            AlertEvent::Summary(s) => EventRecord::Summary {
                new: s.new,
                resolved: s.resolved,
                untracked: s.untracked,
                highest: s.highest,
            },
            AlertEvent::FleetSummary(s) => EventRecord::FleetSummary {
                clusters: s.clusters,
                new: s.new,
                resolved: s.resolved,
                untracked: s.untracked,
                highest: s.highest,
            },
            AlertEvent::ClusterUnavailable { open, reason, .. } => {
                EventRecord::ClusterUnavailable {
                    open: *open,
                    reason: *reason,
                }
            }
            AlertEvent::ClusterAvailable { .. } => EventRecord::ClusterAvailable,
        };
        Self {
            id: incident.id.clone(),
            revision: incident.revision,
            cluster: incident.cluster.to_string(),
            server: incident.server.clone(),
            raised_at: incident.at.to_string(),
            title: incident.title.clone(),
            body: incident.body.clone(),
            delivery: incident.delivery,
            acknowledged: incident.acknowledged,
            snoozed_until: incident.snoozed_until.map(|until| until.to_string()),
            event,
        }
    }

    /// The incident, unless something in it is not as Flint writes it.
    fn incident(self) -> Option<Incident> {
        let bounded = |text: &str, max: usize| {
            !text.is_empty() && text.len() <= max && !text.chars().any(char::is_control)
        };
        if !(bounded(&self.id, MAX_ID_BYTES)
            && bounded(&self.cluster, MAX_CONTEXT_BYTES)
            && bounded(&self.server, MAX_SERVER_BYTES)
            && bounded(&self.title, MAX_TITLE_BYTES)
            && bounded(&self.body, MAX_BODY_BYTES))
        {
            return None;
        }
        let cluster: Arc<str> = self.cluster.into();
        let alert = |record: AlertRecord| {
            if !record.key.subject.is_bounded() {
                return None;
            }
            Some(Alert {
                cluster: Arc::clone(&cluster),
                affected: record.affected,
                // Only Flint's own wording is ever read back: it goes into prompts.
                summary: known_summary(&record.summary)?,
                key: record.key,
            })
        };
        let event = match self.event {
            EventRecord::Raised(record) => AlertEvent::Raised(alert(record)?),
            EventRecord::Resolved(record) => AlertEvent::Resolved(alert(record)?),
            EventRecord::Summary {
                new,
                resolved,
                untracked,
                highest,
            } => AlertEvent::Summary(AlertSummary {
                cluster: Arc::clone(&cluster),
                new,
                resolved,
                untracked,
                highest,
            }),
            EventRecord::FleetSummary {
                clusters,
                new,
                resolved,
                untracked,
                highest,
            } => AlertEvent::FleetSummary(FleetSummary {
                first: Arc::clone(&cluster),
                clusters,
                new,
                resolved,
                untracked,
                highest,
            }),
            EventRecord::ClusterUnavailable { open, reason } => AlertEvent::ClusterUnavailable {
                cluster: Arc::clone(&cluster),
                open,
                reason,
            },
            EventRecord::ClusterAvailable => AlertEvent::ClusterAvailable {
                cluster: Arc::clone(&cluster),
            },
        };
        let snoozed_until = match self.snoozed_until {
            Some(text) => Some(text.parse().ok()?),
            None => None,
        };
        Some(Incident {
            id: self.id,
            revision: self.revision,
            cluster,
            server: self.server,
            at: self.raised_at.parse().ok()?,
            title: self.title,
            body: self.body,
            delivery: self.delivery,
            acknowledged: self.acknowledged,
            snoozed_until,
            event,
        })
    }
}

/// `incidents`, oldest first and within [`MAX_PER_CLUSTER`] and [`MAX_INCIDENTS`].
pub fn bounded(mut incidents: Vec<Incident>) -> Vec<Incident> {
    // Stable, so incidents of one instant keep their order.
    incidents.sort_by_key(|incident| incident.at);
    let mut per_cluster: HashMap<(Arc<str>, String), usize> = HashMap::new();
    let mut kept: Vec<Incident> = incidents
        .into_iter()
        .rev()
        .filter(|incident| {
            let count = per_cluster
                .entry((Arc::clone(&incident.cluster), incident.server.clone()))
                .or_default();
            *count += 1;
            *count <= MAX_PER_CLUSTER
        })
        .take(MAX_INCIDENTS)
        .collect();
    kept.reverse();
    kept
}

/// The incidents kept in `dir`, oldest first. What cannot be read is logged, without its
/// content, and left out.
pub fn load(dir: &Path) -> Vec<Incident> {
    match read(&dir.join(INCIDENTS_FILE)) {
        Ok(incidents) => incidents.unwrap_or_default(),
        Err(error) => {
            tracing::warn!("the incident history was not read: {error}");
            Vec::new()
        }
    }
}

/// The incidents in the file at `path`; `None` if there is no history there, whether no file or
/// content that is not one. An error leaves unknown what it holds.
fn read(path: &Path) -> io::Result<Option<Vec<Incident>>> {
    let text = match read_bounded(path) {
        Ok(Some(text)) => text,
        Ok(None) => return Ok(None),
        Err(error) if matches!(error.kind(), io::ErrorKind::InvalidData) => {
            tracing::warn!("the incident history is unusable and starts empty: {error}");
            return Ok(None);
        }
        Err(error) => return Err(error),
    };
    let Ok(mut table) = text.parse::<toml::Table>() else {
        tracing::warn!("the incident history is not valid TOML and starts empty");
        return Ok(None);
    };
    if table.get("version").and_then(toml::Value::as_integer) != Some(FORMAT_VERSION.into()) {
        tracing::warn!("the incident history is of another version and starts empty");
        return Ok(None);
    }
    let Some(toml::Value::Array(records)) = table.remove("incidents") else {
        return Ok(None);
    };
    let total = records.len();
    let incidents: Vec<Incident> = records
        .into_iter()
        .filter_map(|value| value.try_into::<Record>().ok()?.incident())
        .collect();
    if incidents.len() != total {
        tracing::warn!(
            "{} unusable incidents were left out of the incident history",
            total - incidents.len()
        );
    }
    Ok(Some(bounded(incidents)))
}

/// The file's text; `None` if there is none. Anything but a regular file of a bounded size is
/// refused as invalid data, so a pipe or an endless file cannot hold up a start.
fn read_bounded(path: &Path) -> io::Result<Option<String>> {
    let invalid = |why| io::Error::new(io::ErrorKind::InvalidData, why);
    let metadata = match std::fs::metadata(path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error),
    };
    if !metadata.is_file() {
        return Err(invalid("it is not a regular file"));
    }
    let mut text = String::new();
    std::fs::File::open(path)?
        .take(MAX_FILE_BYTES + 1)
        .read_to_string(&mut text)?;
    if text.len() as u64 > MAX_FILE_BYTES {
        return Err(invalid("it is too large"));
    }
    Ok(Some(text))
}

/// What to write over a file holding `theirs`: `ours`, with what other processes added or
/// changed. `held` is what this process held when it last read or wrote the file, which tells
/// an incident one side removed from one the other has not seen.
fn merged(held: &HashSet<String>, ours: Vec<Incident>, theirs: Vec<Incident>) -> Vec<Incident> {
    let mut theirs: HashMap<String, Incident> = theirs
        .into_iter()
        .map(|incident| (incident.id.clone(), incident))
        .collect();
    let mut merged: Vec<Incident> = ours
        .into_iter()
        .filter_map(|incident| match theirs.remove(&incident.id) {
            Some(other) => Some(newer(incident, other)),
            // Gone from the file though it was there: another process removed it.
            None => (!held.contains(&incident.id)).then_some(incident),
        })
        .collect();
    merged.extend(
        theirs
            .into_values()
            .filter(|other| !held.contains(&other.id)),
    );
    // One order whatever the map gave, for incidents of one instant.
    merged.sort_by(|a, b| a.id.cmp(&b.id));
    merged
}

/// Of two copies of one incident, the one changed more often. An acknowledgement is never
/// taken back, so either copy's counts.
fn newer(ours: Incident, theirs: Incident) -> Incident {
    let acknowledged = ours.acknowledged || theirs.acknowledged;
    let mut newer = if theirs.revision > ours.revision {
        theirs
    } else {
        ours
    };
    newer.acknowledged = acknowledged;
    if acknowledged {
        newer.snoozed_until = None;
    }
    newer
}

/// The file's text for `incidents`, holding only what [`read`] takes back: an incident with a
/// field outside its bounds is left out, and the oldest go until the text is within `max_bytes`.
fn render(mut incidents: Vec<Incident>, max_bytes: u64) -> Result<String, toml::ser::Error> {
    incidents.retain(|incident| Record::of(incident).incident().is_some());
    let mut incidents = bounded(incidents);
    loop {
        let file = FileOut {
            version: FORMAT_VERSION,
            incidents: incidents.iter().map(Record::of).collect(),
        };
        let text = toml::to_string(&file)?;
        if text.len() as u64 <= max_bytes || incidents.is_empty() {
            return Ok(text);
        }
        incidents.drain(..(incidents.len() / 8).max(1));
    }
}

/// Reads and writes the history of one config directory. Clones share the order of saves, so one
/// running late never puts an older history over a newer one.
#[derive(Clone, Debug)]
pub struct IncidentStore {
    dir: PathBuf,
    seen: Arc<Mutex<Seen>>,
}

#[derive(Debug, Default)]
struct Seen {
    /// The revision last written.
    written: u64,
    /// The ids this process held when it last read or wrote the file.
    held: HashSet<String>,
}

impl IncidentStore {
    pub fn new(dir: impl Into<PathBuf>) -> Self {
        Self {
            dir: dir.into(),
            seen: Arc::default(),
        }
    }

    pub fn load(&self) -> Vec<Incident> {
        let incidents = load(&self.dir);
        self.seen().held = ids(&incidents);
        incidents
    }

    fn seen(&self) -> MutexGuard<'_, Seen> {
        self.seen.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Saves `incidents`, all this process holds, merged with what other processes saved and
    /// within the bounds. Nothing is written unless `revision` is newer than what was last
    /// written. Revisions start at 1. Blocks on the disk and on another process saving.
    pub fn save(&self, revision: u64, incidents: Vec<Incident>) -> Result<(), SettingsError> {
        let mut seen = self.seen();
        if revision <= seen.written {
            return Ok(());
        }
        let path = self.dir.join(INCIDENTS_FILE);
        let write_error = |source| SettingsError::Write {
            path: path.clone(),
            source,
        };
        let _lock = lock_file(&path).map_err(write_error)?;
        let held = ids(&incidents);
        let incidents = match read(&path).map_err(write_error)? {
            Some(theirs) => merged(&seen.held, incidents, theirs),
            None => incidents,
        };
        write_private_atomic(&path, &render(incidents, MAX_FILE_BYTES)?)?;
        seen.written = revision;
        seen.held = held;
        Ok(())
    }
}

fn ids(incidents: &[Incident]) -> HashSet<String> {
    incidents.iter().map(|i| i.id.clone()).collect()
}

#[cfg(test)]
#[path = "incident_history_tests.rs"]
mod tests;
