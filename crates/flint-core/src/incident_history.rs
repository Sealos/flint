//! `incidents.toml`: the alert inbox's incidents, kept across restarts.
//!
//! It sits in Flint's config directory beside `settings.toml`, readable by its owner only: each
//! incident keeps the API server URL it was raised on, which may hold credentials.
//!
//! - **Bounded.** At most [`MAX_PER_CLUSTER`] per context and server, so a noisy cluster cannot
//!   push out another's history, and [`MAX_INCIDENTS`] in all. The oldest go first.
//! - **Typed and versioned.** Every field is a named TOML value, under [`FORMAT_VERSION`].
//! - **Never in the way.** A file that is missing, too large, not TOML or of another version
//!   reads as no history, and one bad incident is skipped alone. Nothing here fails a start.

// module-tests: incident_history_tests.rs

use std::collections::HashMap;
use std::io::{self, Read as _};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError};

use k8s_openapi::jiff::Timestamp;
use serde::{Deserialize, Serialize};

use crate::alerts::{Alert, AlertEvent, AlertKey, AlertSummary, FleetSummary};
use crate::problems::{ProblemSeverity, known_summary};
use crate::settings::{SettingsError, write_private_atomic};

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
}

/// One incident of the inbox.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Incident {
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
            AlertEvent::ClusterUnavailable { open, .. } => {
                EventRecord::ClusterUnavailable { open: *open }
            }
            AlertEvent::ClusterAvailable { .. } => EventRecord::ClusterAvailable,
        };
        Self {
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
        if !(bounded(&self.cluster, MAX_CONTEXT_BYTES)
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
            EventRecord::ClusterUnavailable { open } => AlertEvent::ClusterUnavailable {
                cluster: Arc::clone(&cluster),
                open,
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
    let path = dir.join(INCIDENTS_FILE);
    let text = match read_bounded(&path) {
        Ok(Some(text)) => text,
        Ok(None) => return Vec::new(),
        Err(error) => {
            tracing::warn!("the incident history was not read: {error}");
            return Vec::new();
        }
    };
    let Ok(mut table) = text.parse::<toml::Table>() else {
        tracing::warn!("the incident history is not valid TOML and starts empty");
        return Vec::new();
    };
    if table.get("version").and_then(toml::Value::as_integer) != Some(FORMAT_VERSION.into()) {
        tracing::warn!("the incident history is of another version and starts empty");
        return Vec::new();
    }
    let Some(toml::Value::Array(records)) = table.remove("incidents") else {
        return Vec::new();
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
    bounded(incidents)
}

/// The file's text; `None` if there is none. Anything but a regular file of a bounded size is
/// refused, so a pipe or an endless file cannot hold up a start.
fn read_bounded(path: &Path) -> io::Result<Option<String>> {
    let metadata = match std::fs::metadata(path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error),
    };
    if !metadata.is_file() {
        return Err(io::Error::other("it is not a regular file"));
    }
    let mut text = String::new();
    std::fs::File::open(path)?
        .take(MAX_FILE_BYTES + 1)
        .read_to_string(&mut text)?;
    if text.len() as u64 > MAX_FILE_BYTES {
        return Err(io::Error::other("it is too large"));
    }
    Ok(Some(text))
}

/// Writes the history of one config directory. Clones share the order of saves, so one running
/// late never puts an older history over a newer one.
#[derive(Clone, Debug)]
pub struct IncidentStore {
    dir: PathBuf,
    /// The revision last written.
    written: Arc<Mutex<u64>>,
}

impl IncidentStore {
    pub fn new(dir: impl Into<PathBuf>) -> Self {
        Self {
            dir: dir.into(),
            written: Arc::default(),
        }
    }

    pub fn load(&self) -> Vec<Incident> {
        load(&self.dir)
    }

    /// Replaces the file with `incidents` within the bounds, unless `revision` is not newer than
    /// what was last written. Revisions start at 1. Blocks on the disk.
    pub fn save(&self, revision: u64, incidents: Vec<Incident>) -> Result<(), SettingsError> {
        let mut written = self.written.lock().unwrap_or_else(PoisonError::into_inner);
        if revision <= *written {
            return Ok(());
        }
        let file = FileOut {
            version: FORMAT_VERSION,
            incidents: bounded(incidents).iter().map(Record::of).collect(),
        };
        write_private_atomic(&self.dir.join(INCIDENTS_FILE), &toml::to_string(&file)?)?;
        *written = revision;
        Ok(())
    }
}

#[cfg(test)]
#[path = "incident_history_tests.rs"]
mod tests;
