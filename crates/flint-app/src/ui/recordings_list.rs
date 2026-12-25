//! The list of the Recordings screen as plain data (UP-112): the recordings under their clusters,
//! those still running first, and the search and filters that narrow it.

use std::collections::{BTreeMap, BTreeSet, HashMap};

use flint_core::cluster_sets::ClusterSet;
use flint_core::display::ClusterNames;
use flint_core::recordings::{RecordingId, RecordingSummary, RunningRecording};
use serde::Deserialize;

use super::recordings_model::{shown_name, target_label};

/// What a filter of the list narrows by.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Deserialize)]
pub enum ListField {
    #[default]
    State,
    Cluster,
    Set,
}

impl ListField {
    pub fn label(self) -> &'static str {
        match self {
            Self::State => "State",
            Self::Cluster => "Cluster",
            Self::Set => "Set",
        }
    }
}

pub const RUNNING: &str = "Running";
pub const PAUSED: &str = "Paused";
pub const STARRED: &str = "Starred";

/// What the list is narrowed to: a search, and at most one value of each field.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ListFilter {
    pub text: String,
    /// A state's word, a kubeconfig context, or a cluster set's id.
    pub choices: BTreeMap<ListField, String>,
}

impl ListFilter {
    pub fn is_empty(&self) -> bool {
        self.text.trim().is_empty() && self.choices.is_empty()
    }

    /// Whether `recording` is listed: every word of the search is in what its row says of where
    /// and what it is, and it has every value chosen.
    pub fn matches(
        &self,
        recording: &RecordingSummary,
        names: &ClusterNames,
        sets: &[ClusterSet],
    ) -> bool {
        let row = format!(
            "{} {} {} {}",
            target_label(&recording.target),
            recording.namespace,
            shown_name(names, &recording.context),
            recording.context
        )
        .to_lowercase();
        let text = self.text.to_lowercase();
        text.split_whitespace().all(|word| row.contains(word))
            && self.choices.iter().all(|(field, value)| match field {
                ListField::State => match value.as_str() {
                    RUNNING => recording.running(),
                    PAUSED => recording.running() && recording.paused,
                    STARRED => recording.starred,
                    _ => false,
                },
                ListField::Cluster => recording.context == *value,
                ListField::Set => sets.iter().any(|set| {
                    set.id == *value
                        && set.members.iter().any(|m| {
                            m.context == recording.context
                                && recording.server.as_ref().is_none_or(|s| *s == m.server)
                        })
                }),
            })
    }
}

/// A row of the list: a cluster's heading, or one of its recordings.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ListRow {
    Cluster(String),
    Recording(Box<RecordingSummary>),
}

/// The recordings `filter` keeps under their clusters: clusters with one that still runs first,
/// then by their newest, and a cluster's own the same way. A context re-pointed at another
/// cluster is another connection, so it gets a heading of its own ([`connections`]).
pub fn list_rows(
    recordings: &[RecordingSummary],
    names: &ClusterNames,
    filter: &ListFilter,
    sets: &[ClusterSet],
) -> Vec<ListRow> {
    let connections = connections(recordings);
    let mut by_cluster: BTreeMap<(&str, i64), Vec<&RecordingSummary>> = BTreeMap::new();
    for recording in recordings.iter().filter(|r| filter.matches(r, names, sets)) {
        by_cluster
            .entry((recording.context.as_str(), recording.cluster))
            .or_default()
            .push(recording);
    }
    let first = |r: &RecordingSummary| std::cmp::Reverse((r.running(), r.started_ms, r.id));
    let mut groups: Vec<_> = by_cluster.into_values().collect();
    for group in &mut groups {
        group.sort_by_key(|r| first(r));
    }
    // Stable, so clusters alike in this stay in the order of their names.
    groups
        .sort_by_key(|group| std::cmp::Reverse(group.first().map(|r| (r.running(), r.started_ms))));
    let mut rows = Vec::with_capacity(recordings.len() + groups.len());
    for group in groups {
        rows.extend(
            group
                .first()
                .map(|r| ListRow::Cluster(cluster_label(r, names, &connections))),
        );
        rows.extend(
            group
                .into_iter()
                .map(|r| ListRow::Recording(Box::new(r.clone()))),
        );
    }
    rows
}

/// Which connection of its context each recording that is not on the first one was made on, from
/// 2 on: the same name then means another cluster.
pub fn connections(recordings: &[RecordingSummary]) -> HashMap<RecordingId, usize> {
    let mut clusters: BTreeMap<&str, BTreeSet<i64>> = BTreeMap::new();
    for r in recordings {
        clusters.entry(&r.context).or_default().insert(r.cluster);
    }
    recordings
        .iter()
        .filter_map(|r| {
            let nth = clusters[r.context.as_str()].range(..r.cluster).count() + 1;
            (nth > 1).then_some((r.id, nth))
        })
        .collect()
}

/// What a recording's cluster is called: its name, with which connection of it when that is not
/// the first.
pub fn cluster_label(
    recording: &RecordingSummary,
    names: &ClusterNames,
    connections: &HashMap<RecordingId, usize>,
) -> String {
    let shown = shown_name(names, &recording.context);
    match connections.get(&recording.id) {
        Some(nth) => format!("{shown} (connection {nth})"),
        None => shown,
    }
}

/// "Deployment web in shop on prod": the recording an action acts on.
pub fn full_label(
    recording: &RecordingSummary,
    names: &ClusterNames,
    connections: &HashMap<RecordingId, usize>,
) -> String {
    format!(
        "{} in {} on {}",
        target_label(&recording.target),
        recording.namespace,
        cluster_label(recording, names, connections)
    )
}

/// The sidebar's entry: how many recordings run here, and how many of them are paused or `full`,
/// so record nothing.
pub fn entry_label(title: &str, running: &[RunningRecording], full: &[RecordingId]) -> String {
    let is_full = |r: &&RunningRecording| full.contains(&r.id);
    // One that is both is full, as its row says: it records nothing once it goes on either.
    let paused = (running.iter())
        .filter(|r| r.paused.is_some() && !is_full(r))
        .count();
    let full = running.iter().filter(is_full).count();
    let states: Vec<String> = [
        (running.len() - paused - full, "running"),
        (paused, "paused"),
        (full, "full"),
    ]
    .into_iter()
    .filter(|(n, _)| *n > 0)
    .map(|(n, state)| format!("{n} {state}"))
    .collect();
    if states.is_empty() {
        return title.to_owned();
    }
    format!("{title} ({})", states.join(", "))
}

#[cfg(test)]
mod tests {
    use flint_core::recordings::{Gap, GapReason, RecordingTarget};
    use flint_core::settings::ClusterPin;

    use super::*;

    fn summary(id: i64, context: &str, started: i64, ended: Option<i64>) -> RecordingSummary {
        RecordingSummary {
            id: RecordingId(id),
            cluster: 1,
            context: context.into(),
            namespace: "shop".into(),
            target: RecordingTarget::Workload {
                kind: "Deployment".into(),
                name: format!("web-{id}"),
            },
            started_ms: started,
            ended_ms: ended,
            starred: false,
            paused: false,
            bytes: 0,
            server: None,
            object: None,
            abandoned: false,
            uncaptured: Default::default(),
        }
    }

    fn shape(recordings: &[RecordingSummary], filter: &ListFilter, sets: &[ClusterSet]) -> String {
        list_rows(recordings, &ClusterNames::default(), filter, sets)
            .iter()
            .map(|row| match row {
                ListRow::Cluster(name) => format!("[{name}]"),
                ListRow::Recording(r) => r.id.0.to_string(),
            })
            .collect::<Vec<_>>()
            .join(" ")
    }

    fn chosen(field: ListField, value: &str) -> ListFilter {
        ListFilter {
            choices: BTreeMap::from([(field, value.to_owned())]),
            ..ListFilter::default()
        }
    }

    // covers UP-112
    #[test]
    fn running_recordings_come_first_then_the_newest() {
        let recordings = [
            summary(1, "alpha", 10, Some(20)),
            summary(2, "beta", 90, Some(95)),
            summary(3, "zeta", 5, None),
            summary(4, "zeta", 80, Some(85)),
            summary(5, "alpha", 30, Some(40)),
        ];
        assert_eq!(
            shape(&recordings, &ListFilter::default(), &[]),
            "[zeta] 3 4 [beta] 2 [alpha] 5 1"
        );
    }

    #[test]
    fn a_repointed_context_is_named_as_another_connection_whatever_is_filtered() {
        let mut moved = summary(2, "prod", 50, None);
        moved.cluster = 7;
        let recordings = [summary(1, "prod", 10, Some(20)), moved.clone()];
        assert_eq!(
            shape(&recordings, &ListFilter::default(), &[]),
            "[prod (connection 2)] 2 [prod] 1"
        );
        let only = ListFilter {
            text: "web-2".into(),
            ..ListFilter::default()
        };
        assert_eq!(shape(&recordings, &only, &[]), "[prod (connection 2)] 2");
        assert_eq!(
            full_label(&moved, &ClusterNames::default(), &connections(&recordings)),
            "Deployment web-2 in shop on prod (connection 2)"
        );
    }

    #[test]
    fn the_list_narrows_by_words_state_cluster_and_set() {
        let mut paused = summary(1, "prod", 10, None);
        paused.paused = true;
        let mut starred = summary(2, "dev", 20, Some(30));
        starred.starred = true;
        starred.namespace = "billing".into();
        let recordings = [paused, starred, summary(3, "prod", 40, None)];
        let text = |text: &str| ListFilter {
            text: text.into(),
            ..ListFilter::default()
        };
        assert_eq!(shape(&recordings, &text("BILLING"), &[]), "[dev] 2");
        assert_eq!(shape(&recordings, &text("prod web-3"), &[]), "[prod] 3");
        assert_eq!(shape(&recordings, &text("nothing"), &[]), "");
        let state = |state: &str| shape(&recordings, &chosen(ListField::State, state), &[]);
        assert_eq!(state(RUNNING), "[prod] 3 1");
        assert_eq!(state(PAUSED), "[prod] 1");
        assert_eq!(state(STARRED), "[dev] 2");
        assert_eq!(
            shape(&recordings, &chosen(ListField::Cluster, "dev"), &[]),
            "[dev] 2"
        );
        let set = ClusterSet {
            id: "s1".into(),
            name: "Live".into(),
            members: vec![ClusterPin::new("prod", "https://prod.test")],
        };
        let by_set = chosen(ListField::Set, "s1");
        assert_eq!(shape(&recordings, &by_set, &[set]), "[prod] 3 1");
        assert_eq!(shape(&recordings, &by_set, &[]), "", "a set since deleted");
    }

    #[test]
    fn the_sidebar_tells_running_from_paused() {
        let running = |paused| RunningRecording {
            id: RecordingId(1),
            context: "dev".into(),
            server: "s".into(),
            namespace: "demo".into(),
            target: RecordingTarget::Pod { name: "p".into() },
            object: None,
            paused,
        };
        let label = |of: &[RunningRecording]| entry_label("Recordings", of, &[]);
        assert_eq!(label(&[]), "Recordings");
        assert_eq!(label(&[running(None)]), "Recordings (1 running)");
        let paused = running(Some(Gap {
            from_ms: 1,
            to_ms: None,
            reason: GapReason::SignInNeeded,
        }));
        assert_eq!(
            label(std::slice::from_ref(&paused)),
            "Recordings (1 paused)"
        );
        assert_eq!(
            label(&[running(None), paused]),
            "Recordings (1 running, 1 paused)"
        );
    }

    // covers UP-113: one that is full runs, but records nothing more.
    #[test]
    fn the_sidebar_tells_running_from_full() {
        let running = |id| RunningRecording {
            id: RecordingId(id),
            context: "dev".into(),
            server: "s".into(),
            namespace: "demo".into(),
            target: RecordingTarget::Pod { name: "p".into() },
            object: None,
            paused: None,
        };
        let both = [running(1), running(2)];
        // One that has ended since is still listed as full: it is not counted.
        let full = [RecordingId(2), RecordingId(3)];
        assert_eq!(
            entry_label("Recordings", &both, &full),
            "Recordings (1 running, 1 full)"
        );
        assert_eq!(
            entry_label("Recordings", &both[1..], &full),
            "Recordings (1 full)"
        );
        let mut paused = running(2);
        paused.paused = Some(Gap {
            from_ms: 1,
            to_ms: None,
            reason: GapReason::Disconnected,
        });
        assert_eq!(
            entry_label("Recordings", &[paused], &full),
            "Recordings (1 full)"
        );
    }
}
