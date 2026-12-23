//! `incidents.toml`: the alert inbox's incidents, kept across restarts.
//!
//! It sits in Flint's config directory beside `settings.toml`, readable by its owner only: each
//! incident keeps the API server URL it was raised on, which may hold credentials.
//!
//! - **Shared.** Flint processes on different kubeconfigs use one config directory, so a save
//!   merges with the file under a cross-process lock, incident by incident ([`Incident::id`]).
//! - **Bounded.** Keep the last 30 days, dropping oldest events first under size pressure.
//! - **Typed and versioned.** Every field is a named TOML value, under [`FORMAT_VERSION`].
//! - **Never in the way.** A file that is missing, too large, not TOML or of another version
//!   reads as no history, and one bad incident is skipped alone. Nothing here fails a start.

// module-tests: incident_history_tests.rs

use std::collections::{HashMap, HashSet};
use std::io::{self, Read as _};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use k8s_openapi::jiff::{SignedDuration, Timestamp};
use serde::{Deserialize, Serialize};

use crate::alerts::{Alert, AlertEvent, AlertKey, AlertSubject, AlertSummary, FleetSummary};
use crate::cluster_sets::ClusterSet;
use crate::problems::{ProblemKind, ProblemSeverity, known_summary};
use crate::recordings::RecordingId;
use crate::settings::ClusterPin;
use crate::settings::{SettingsError, lock_file, write_private_atomic};

pub const INCIDENTS_FILE: &str = "incidents.toml";
pub const FORMAT_VERSION: u32 = 1;
pub const DEFAULT_MAX_AGE: SignedDuration = SignedDuration::from_secs(30 * 86400);
/// Safety ceiling for the in-memory inbox, independent of the serialized file limit.
pub const MAX_INCIDENTS: usize = 4096;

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
    /// Never sent: a suppression hid its problem.
    Suppressed,
    /// Not sent on its own: a summary counted it.
    Summarised,
}

/// Snapshot for an object and problem on one pinned cluster. A recurrence is a
/// new raise after resolution. Repeated raises while open only advance last_seen.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct IncidentHistory {
    pub first_seen: Timestamp,
    pub last_seen: Timestamp,
    pub resolved_at: Option<Timestamp>,
    pub recurrence_count: u32,
}

impl IncidentHistory {
    pub fn new(at: Timestamp) -> Self {
        Self {
            first_seen: at,
            last_seen: at,
            resolved_at: None,
            recurrence_count: 0,
        }
    }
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
    pub history: IncidentHistory,
    pub recording: Option<RecordingId>,
    /// The notification's text, as shown.
    pub title: String,
    pub body: String,
    pub delivery: IncidentDelivery,
    pub acknowledged: bool,
    /// When it was last acknowledged or snoozed, or either undone. Of two copies, the later says
    /// which. `None` if it never was, or by a Flint that did not note it.
    pub ack_changed: Option<Timestamp>,
    /// A summary counts it, whatever [`Self::delivery`] says of sending it.
    pub in_summary: bool,
    /// The Flint that raised it notes every recovery. One before could tell a recovery only in a
    /// summary and leave this open, so nothing says that its recovery is still to be told.
    pub notes_recovery: bool,
    /// A suppression hides its problem. It is open again once nothing does.
    pub suppressed: bool,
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
    #[serde(default)]
    first_seen: Option<String>,
    #[serde(default)]
    last_seen: Option<String>,
    #[serde(default)]
    resolved_at: Option<String>,
    #[serde(default)]
    recurrence_count: u32,
    #[serde(default)]
    recording: Option<i64>,
    title: String,
    body: String,
    delivery: IncidentDelivery,
    acknowledged: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    ack_changed: Option<String>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    in_summary: bool,
    #[serde(default)]
    notes_recovery: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    suppressed: bool,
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
            first_seen: Some(incident.history.first_seen.to_string()),
            last_seen: Some(incident.history.last_seen.to_string()),
            resolved_at: incident.history.resolved_at.map(|at| at.to_string()),
            recurrence_count: incident.history.recurrence_count,
            recording: incident.recording.map(|id| id.0),
            title: incident.title.clone(),
            body: incident.body.clone(),
            delivery: incident.delivery,
            acknowledged: incident.acknowledged,
            ack_changed: incident.ack_changed.map(|at| at.to_string()),
            in_summary: incident.in_summary,
            notes_recovery: incident.notes_recovery,
            suppressed: incident.suppressed,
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
        let ack_changed = match self.ack_changed {
            Some(text) => Some(text.parse().ok()?),
            None => None,
        };
        let at = self.raised_at.parse().ok()?;
        let history = IncidentHistory {
            first_seen: self
                .first_seen
                .as_deref()
                .map(str::parse)
                .transpose()
                .ok()?
                .unwrap_or(at),
            last_seen: self
                .last_seen
                .as_deref()
                .map(str::parse)
                .transpose()
                .ok()?
                .unwrap_or(at),
            resolved_at: self
                .resolved_at
                .as_deref()
                .map(str::parse)
                .transpose()
                .ok()?,
            recurrence_count: self.recurrence_count,
        };
        Some(Incident {
            id: self.id,
            revision: self.revision,
            cluster,
            server: self.server,
            at,
            history,
            recording: self.recording.map(RecordingId),
            title: self.title,
            body: self.body,
            delivery: self.delivery,
            acknowledged: self.acknowledged,
            ack_changed,
            in_summary: self.in_summary || self.delivery == IncidentDelivery::Summarised,
            notes_recovery: self.notes_recovery,
            suppressed: self.suppressed,
            snoozed_until,
            event,
        })
    }
}

/// Keep the newest events in the inclusive age window, and those still needed whatever their age and
/// number. Stable ordering preserves the order of simultaneous alerts. Replay after merging so saves are idempotent.
pub fn bounded_at(
    mut incidents: Vec<Incident>,
    now: Timestamp,
    max_age: SignedDuration,
) -> Vec<Incident> {
    // One still marked is needed once its suppression ends, and an outage until it does.
    let needed = |i: &Incident| i.suppressed || i.is_open_outage();
    incidents.retain(|i| needed(i) || now.duration_since(i.at) <= max_age);
    incidents.sort_by_key(in_order);
    let mut over = incidents.len().saturating_sub(MAX_INCIDENTS);
    incidents.retain(|i| {
        let goes = over > 0 && !needed(i);
        over -= usize::from(goes);
        !goes
    });
    // The bound holds even if every one is needed.
    incidents.drain(..over);
    track(&mut incidents);
    incidents
}

pub fn bounded(incidents: Vec<Incident>) -> Vec<Incident> {
    bounded_at(incidents, Timestamp::now(), DEFAULT_MAX_AGE)
}

/// What incidents are ordered by. One pass can find a problem recovered and there again: the
/// recovery came first, as a problem is only over after a while. Files have been written the other
/// way round.
fn in_order(incident: &Incident) -> (Timestamp, bool) {
    let recovery = matches!(
        incident.event,
        AlertEvent::Resolved(_) | AlertEvent::ClusterAvailable { .. }
    );
    (incident.at, !recovery)
}

fn alert_of(event: &AlertEvent) -> Option<&Alert> {
    match event {
        AlertEvent::Raised(alert) | AlertEvent::Resolved(alert) => Some(alert),
        _ => None,
    }
}

/// Keep notification ids and acknowledgement state separate. Each raise in an
/// episode gets its resolution, even when it came from another process. A raise that says itself
/// when it was over keeps that: its recovery had no event of its own, or that aged out.
fn track(incidents: &mut [Incident]) {
    let mut groups = HashMap::new();
    for (index, incident) in incidents.iter().enumerate() {
        if let Some(alert) = alert_of(&incident.event) {
            groups
                .entry((&incident.cluster, &incident.server, &alert.key))
                .or_insert_with(Vec::new)
                .push(index);
        }
    }
    let groups: Vec<_> = groups.into_values().collect();
    for mut indices in groups {
        let raised = |i: &Incident| matches!(i.event, AlertEvent::Raised(_));
        indices.sort_by_key(|&index| in_order(&incidents[index]));
        // The first retained record can carry information from before the cutoff.
        let mut history = incidents[indices[0]].history;
        history.resolved_at = None;
        // The raises of the episode, and when the latest of them says it was over.
        let mut start = 0;
        let mut over: Option<Timestamp> = None;
        for (pos, &index) in indices.iter().enumerate() {
            let (at, own) = (incidents[index].at, incidents[index].history.resolved_at);
            if raised(&incidents[index]) {
                if over.is_some_and(|over| over <= at) {
                    history.resolved_at = over;
                    for &earlier in &indices[start..pos] {
                        incidents[earlier].history = history;
                    }
                    start = pos;
                    over = None;
                }
                if history.resolved_at.take().is_some() {
                    history.recurrence_count = history.recurrence_count.saturating_add(1);
                }
                history.last_seen = at;
                // A file that listed the recovery after the recurrence says this one was over the
                // moment it was raised. It was not.
                over = over.max(own.filter(|over| *over > at));
            } else {
                history.resolved_at = Some(at);
                for &earlier in &indices[start..=pos] {
                    incidents[earlier].history = history;
                }
                start = pos + 1;
                over = None;
            }
        }
        if start < indices.len() {
            history.resolved_at = over;
            for &earlier in &indices[start..] {
                incidents[earlier].history = history;
            }
        }
    }
}

/// Exact, intersecting filters. Time bounds are inclusive and apply to the event.
#[derive(Default)]
pub struct IncidentFilter<'a> {
    pub cluster: Option<&'a str>,
    pub set: Option<&'a ClusterSet>,
    pub namespace: Option<&'a str>,
    pub workload: Option<&'a str>,
    pub kind: Option<ProblemKind>,
    pub from: Option<Timestamp>,
    pub until: Option<Timestamp>,
}

impl Incident {
    /// It is the outage of a watched cluster, and not over: see [`crate::alerts::OutageChange`].
    pub fn is_open_outage(&self) -> bool {
        let outage = matches!(
            self.event,
            AlertEvent::ClusterUnavailable {
                reason: Some(_),
                ..
            }
        );
        outage && self.history.resolved_at.is_none()
    }

    fn subject(&self) -> Option<(Option<&str>, &str)> {
        Some(match &alert_of(&self.event)?.key.subject {
            AlertSubject::Workload { namespace, owner } => {
                (Some(namespace.as_str()), owner.name.as_str())
            }
            AlertSubject::Node { name } => (None, name),
            AlertSubject::ExternalSecrets {
                namespace, name, ..
            } => (namespace.as_deref(), name),
            AlertSubject::Pod { namespace, name }
            | AlertSubject::Job { namespace, name }
            | AlertSubject::GitOps {
                namespace, name, ..
            }
            | AlertSubject::HelmRelease { namespace, name }
            | AlertSubject::Scaler {
                namespace, name, ..
            } => ((!namespace.is_empty()).then_some(namespace.as_str()), name),
        })
    }
}

/// Name of the controller or standalone pod or job, when applicable.
pub fn workload(event: &AlertEvent) -> Option<&str> {
    match &alert_of(event)?.key.subject {
        AlertSubject::Workload { owner, .. } => Some(&owner.name),
        AlertSubject::Pod { name, .. } | AlertSubject::Job { name, .. } => Some(name),
        _ => None,
    }
}

impl IncidentFilter<'_> {
    pub fn matches(&self, i: &Incident) -> bool {
        let fleet = matches!(i.event, AlertEvent::FleetSummary(_));
        self.cluster.is_none_or(|c| !fleet && c == &*i.cluster)
            && self.set.is_none_or(|s| {
                !fleet && s.members.iter().any(|p| p.matches(&i.cluster, &i.server))
            })
            && self.from.is_none_or(|at| i.at >= at)
            && self.until.is_none_or(|at| i.at <= at)
            && self
                .kind
                .is_none_or(|kind| alert_of(&i.event).is_some_and(|a| a.key.kind == kind))
            && self
                .namespace
                .is_none_or(|ns| i.subject().and_then(|s| s.0) == Some(ns))
            && self
                .workload
                .is_none_or(|name| workload(&i.event) == Some(name))
    }

    pub fn query<'a>(&self, incidents: &'a [Incident]) -> Vec<&'a Incident> {
        incidents.iter().filter(|i| self.matches(i)).collect()
    }
}

/// Oldest first, excluding fleet-wide summaries and repointed contexts.
pub fn timeline<'a>(incidents: &'a [Incident], cluster: &ClusterPin) -> Vec<&'a Incident> {
    let mut rows = IncidentFilter {
        cluster: Some(&cluster.context),
        ..Default::default()
    }
    .query(incidents);
    rows.retain(|i| cluster.matches(&i.cluster, &i.server));
    rows.sort_by_key(|i| in_order(i));
    rows
}

/// `value` as text that leaves Flint may name it: hidden when it is a URL or holds anything but
/// letters, digits and `punctuation`.
fn name<'n>(value: &'n str, punctuation: &[u8]) -> &'n str {
    if !value.is_empty()
        && !value.contains("://")
        && value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || punctuation.contains(&b))
    {
        value
    } else {
        "[redacted]"
    }
}

/// A context's name as text that leaves Flint may hold it.
pub(crate) fn shared_context(context: &str) -> &str {
    name(context, b"-_.:/@")
}

/// Plain text only. Never copy notification text, URLs, ids or recording contents.
pub fn handover<'a>(incidents: impl IntoIterator<Item = &'a Incident>) -> String {
    use std::fmt::Write as _;
    let mut text = String::new();
    for i in incidents {
        let cluster = if matches!(i.event, AlertEvent::FleetSummary(_)) {
            "Fleet"
        } else {
            shared_context(&i.cluster)
        };
        let _ = write!(text, "{} {cluster} ", i.at);
        if let (Some(alert), Some((ns, object))) = (alert_of(&i.event), i.subject()) {
            if let Some(ns) = ns {
                let _ = write!(text, "{}/", name(ns, b"-_.:"));
            }
            let h = i.history;
            let summary = known_summary(alert.summary).unwrap_or_else(|| alert.key.kind.summary());
            let _ = write!(
                text,
                "{} {:?} - {summary} ({} affected, first {}, last {}, recurrences {})",
                name(object, b"-_.:"),
                alert.key.kind,
                alert.affected,
                h.first_seen,
                h.last_seen,
                h.recurrence_count
            );
            if let Some(at) = h.resolved_at {
                let _ = write!(text, " resolved {at}");
            }
        } else {
            text.push_str(&i.event.text());
        }
        text.push('\n');
    }
    text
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
    merged.sort_by(|a, b| in_run(&a.id).cmp(&in_run(&b.id)));
    merged
}

/// An incident's ID as its run and its number there, which order the incidents of one run. The
/// number has no leading zeros, so the text alone would put the tenth before the ninth.
fn in_run(id: &str) -> (&str, u64, &str) {
    id.rsplit_once('-')
        .and_then(|(run, number)| Some((run, number.parse().ok()?, id)))
        .unwrap_or((id, 0, id))
}

/// Of two copies of one incident, the one changed more often. A recovery is never taken back, so
/// either copy's counts. Whether it is acknowledged and its snooze travel together: see
/// [`later_acknowledgement`].
fn newer(ours: Incident, theirs: Incident) -> Incident {
    let (acknowledged, snoozed_until) = later_acknowledgement(&ours, &theirs);
    let ack_changed = ours.ack_changed.max(theirs.ack_changed);
    let recording = ours.recording.or(theirs.recording);
    let resolved_at = ours.history.resolved_at.or(theirs.history.resolved_at);
    let mut newer = if theirs.revision > ours.revision {
        theirs
    } else {
        ours
    };
    newer.acknowledged = acknowledged;
    newer.ack_changed = ack_changed;
    newer.snoozed_until = snoozed_until;
    newer.recording = newer.recording.or(recording);
    newer.history.resolved_at = newer.history.resolved_at.or(resolved_at);
    newer
}

/// Whether the incident of these two copies is acknowledged, and until when it is snoozed: both as
/// the copy where either changed later says. One acknowledged at a time not noted, by an older
/// Flint, stays acknowledged, and without a later one the snooze is that of the copy changed more
/// often.
fn later_acknowledgement(ours: &Incident, theirs: &Incident) -> (bool, Option<Timestamp>) {
    let later = match (ours.ack_changed, theirs.ack_changed) {
        (Some(a), Some(b)) if a > b => ours,
        (Some(a), Some(b)) if a < b => theirs,
        (Some(_), None) if !theirs.acknowledged => ours,
        (None, Some(_)) if !ours.acknowledged => theirs,
        _ => {
            let acknowledged = ours.acknowledged || theirs.acknowledged;
            let latest = if theirs.revision > ours.revision {
                theirs
            } else {
                ours
            };
            return (acknowledged, latest.snoozed_until.filter(|_| !acknowledged));
        }
    };
    (later.acknowledged, later.snoozed_until)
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
