//! Each cluster's state and latest values, as every view shows them (#1261).
//!
//! The manager works out each cluster's [`Presence`] in one place,
//! `ClusterManager::cluster_presence`, after every message of its loop, and
//! writes it here. Front ends read it through [`crate::CoreHandle::cluster_status`], together
//! with the values of whichever feed serves the cluster, the slot's or its kept one. The sidebar,
//! the home screen and the cluster's own screens derive no state of their own from the slot,
//! the keep-watching view or the sign-in waits: they read this.
//!
//! Nothing here connects, signs in or starts a feed: it only says what the manager decided.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Instant;

use crate::cluster::{ClusterId, SafeErrorText};
use crate::handle::SignInWait;
use crate::problem_objects::{ProblemObjects, SeverityCounts};
use crate::store::SyncState;
use crate::telemetry::ClusterTelemetry;

/// Which feed reads a watched cluster.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FeedSource {
    /// The feed on the cluster's own connection: the selected cluster's, a set member's, or one
    /// left running for keep watching after the cluster was left.
    Slot,
    /// The kept-watching connection's feed, also while it serves the selected cluster.
    Kept,
}

/// A cluster's state, under one name everywhere it is shown.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Presence {
    /// Neither selected nor kept watching, and not connected.
    NotWatched,
    /// Not watched, though its connection from an earlier selection stays up for the sessions it
    /// still carries.
    Idle,
    /// Kept watching is turned off for this session alone.
    OffThisSession,
    /// The selected cluster connects, and no feed serves it yet. `waiting_for`: its sign-in
    /// waits for another one first.
    Connecting { waiting_for: Option<SignInWait> },
    /// A feed reads it.
    Watching { source: FeedSource },
    /// The selected cluster's watches lost the server, and none of them is current.
    Reconnecting { error: String },
    /// Kept watching, its background connection waiting behind other clusters' for its turn.
    WaitingTurn,
    /// Kept watching, but its background connection failed: tried again at `retry_at`, or now.
    Unreachable {
        reason: SafeErrorText,
        retry_at: Option<Instant>,
    },
    /// It needs a sign-in before anything reads it. `may_need_browser`: its background sign-in
    /// ran out of time. `waiting_for`: its sign-in waits for another one.
    NeedsSignIn {
        may_need_browser: bool,
        confirming: bool,
        waiting_for: Option<SignInWait>,
    },
    /// A kubeconfig file that may define it can't be read: nothing starts on it, and nothing
    /// reads it. `connected`: the selected cluster's connection stays up, so its views stay
    /// with its last values, stopped, and writes are refused.
    Paused { connected: bool },
    /// The selected cluster's connection failed.
    Failed(SafeErrorText),
}

impl Presence {
    /// Whether a feed reads it now, so its values are current.
    pub fn watching(&self) -> bool {
        matches!(self, Self::Watching { .. } | Self::Reconnecting { .. })
    }

    /// Whether it is paused with its connection up: its views stay, with its last values
    /// stopped.
    pub fn paused_connected(&self) -> bool {
        matches!(self, Self::Paused { connected: true })
    }

    /// Whether a feed reads it or is about to: the values an earlier feed read may stand in.
    pub fn handing_over(&self) -> bool {
        matches!(
            self,
            Self::Watching { .. }
                | Self::Reconnecting { .. }
                | Self::Connecting { .. }
                | Self::WaitingTurn
        )
    }
}

/// A cluster's state and its latest values.
///
/// Values worked out once per snapshot for every view belong here beside `telemetry`, so no
/// view works them out again: its problems, counted once per object with one settling rule
/// ([`Self::problems`], [`Self::problem_badge`], #1263).
#[derive(Debug, Clone)]
pub struct ClusterStatus {
    /// The slot this describes ([`crate::ClusterSummary::generation`]).
    pub generation: u64,
    pub presence: Presence,
    /// The values of the feed that serves it, or the last values of an earlier feed of the same
    /// slot until that one reads ([`ClusterTelemetry::carried`]). `None` while nothing has read
    /// it on this slot.
    pub telemetry: Option<ClusterTelemetry>,
}

impl ClusterStatus {
    /// Its problem objects, each counted once with the hold-down applied, as every view counts
    /// them: the tiles and the lists they open, the per-kind and per-namespace counts. `None`
    /// while nothing has read it on this slot.
    pub fn problems(&self) -> Option<&Arc<ProblemObjects>> {
        self.telemetry
            .as_ref()
            .map(|telemetry| &telemetry.snapshot.objects)
    }

    /// The count its badge shows and its card is ordered by:
    /// [`TelemetrySnapshot::problem_badge`](crate::telemetry::TelemetrySnapshot::problem_badge).
    pub fn problem_badge(&self) -> Option<SeverityCounts> {
        self.telemetry
            .as_ref()
            .and_then(|telemetry| telemetry.snapshot.problem_badge())
    }
}

/// What the manager last wrote for one cluster.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Written {
    pub generation: u64,
    pub presence: Presence,
    /// It is the selected cluster: its watches may say it is reconnecting.
    pub selected: bool,
}

/// Every cluster's [`Written`] state. The manager writes it; clones read it.
#[derive(Clone, Debug, Default)]
pub(crate) struct ClusterStore(Arc<Mutex<BTreeMap<ClusterId, Written>>>);

impl ClusterStore {
    /// Replaces every cluster's state. Whether anything changed.
    pub(crate) fn replace(&self, states: BTreeMap<ClusterId, Written>) -> bool {
        let mut held = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        let changed = *held != states;
        *held = states;
        changed
    }

    pub(crate) fn get(&self, cluster: &str) -> Option<Written> {
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(cluster)
            .cloned()
    }
}

/// `presence` with what the selected cluster's watches say now: a feed may read it while every
/// watch has lost the server. The first such kind by kind ID gives the error, so it is stable.
pub(crate) fn with_watches(
    presence: Presence,
    selected: bool,
    states: &[(crate::read::KindId, SyncState)],
) -> Presence {
    if !selected || !matches!(presence, Presence::Watching { .. }) {
        return presence;
    }
    if states.iter().any(|(_, state)| state.is_current()) {
        return presence;
    }
    // Sorted by kind already.
    states
        .iter()
        .find_map(|(_, state)| match state {
            SyncState::Reconnecting { error: Some(error) } => Some(Presence::Reconnecting {
                error: error.clone(),
            }),
            _ => None,
        })
        .unwrap_or(presence)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::read::KindId;

    #[test]
    fn the_store_says_whether_anything_changed() {
        let store = ClusterStore::default();
        let state = |presence| {
            BTreeMap::from([(
                "a".to_owned(),
                Written {
                    generation: 1,
                    presence,
                    selected: false,
                },
            )])
        };
        assert!(store.replace(state(Presence::NotWatched)));
        assert!(!store.replace(state(Presence::NotWatched)));
        assert!(store.replace(state(Presence::WaitingTurn)));
        assert_eq!(store.get("a").unwrap().presence, Presence::WaitingTurn);
        assert!(store.get("b").is_none());
    }

    #[test]
    fn only_the_selected_clusters_watches_say_it_reconnects() {
        let watching = Presence::Watching {
            source: FeedSource::Slot,
        };
        let lost = [(
            KindId::pods(),
            SyncState::Reconnecting {
                error: Some("timed out".into()),
            },
        )];
        assert_eq!(
            with_watches(watching.clone(), true, &lost),
            Presence::Reconnecting {
                error: "timed out".into()
            }
        );
        assert_eq!(with_watches(watching.clone(), false, &lost), watching);
        let mixed = [lost[0].clone(), (KindId::namespaces(), SyncState::Synced)];
        assert_eq!(with_watches(watching.clone(), true, &mixed), watching);
        assert_eq!(
            with_watches(Presence::WaitingTurn, true, &lost),
            Presence::WaitingTurn
        );
    }

    // A relist has no error, and a refusal being retried is the server answering: neither is
    // connection trouble, even on the only watched kind.
    #[test]
    fn a_routine_relist_or_a_retried_refusal_is_not_connection_trouble() {
        let watching = Presence::Watching {
            source: FeedSource::Slot,
        };
        let retrying = |cause| SyncState::RetryingRefusal {
            error: "refused".into(),
            cause,
        };
        for state in [
            SyncState::Reconnecting { error: None },
            retrying(Some(crate::RefusalCause::Denied)),
            retrying(None),
        ] {
            let states = [(KindId::pods(), state)];
            assert_eq!(with_watches(watching.clone(), true, &states), watching);
        }
    }
}
