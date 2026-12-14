//! Works out each cluster's [`Presence`] in one place and writes it to the cluster store
//! ([`crate::cluster_status`]), after every message of the manager's loop (#1261).
//!
//! It reads what the manager already decided (the slot's state, keep watching, the sign-in
//! waits, which feed runs) and changes none of it: nothing here connects or starts a feed.

// module-tests: presence_tests.rs (included from keep_watching.rs)

use std::collections::BTreeMap;

use super::ClusterManager;
use crate::cluster_status::{FeedSource, Presence, Written};
use crate::handle::ConnectionState;
use crate::handle::Event;
use crate::keep_watching::KeepWatching;
use crate::telemetry::SideNeed;

impl ClusterManager {
    /// `id`'s state, under the one name every view shows it by.
    pub(super) fn cluster_presence(&self, id: &str) -> Presence {
        let Some(slot) = self.cluster(id) else {
            return Presence::NotWatched;
        };
        let waiting_for = self.sign_in_waits.get(id).cloned();
        if self.active.as_deref() == Some(id) {
            match &slot.state {
                // A handed-over kept feed reads it while the slot connects for writes alone.
                ConnectionState::Connecting if self.kept_feed_handed_over(id) => {
                    return Presence::Watching {
                        source: FeedSource::Kept,
                    };
                }
                ConnectionState::Connecting => return Presence::Connecting { waiting_for },
                ConnectionState::Connected(_) => {
                    return Presence::Watching {
                        source: if self.kept_feed_handed_over(id) {
                            FeedSource::Kept
                        } else {
                            FeedSource::Slot
                        },
                    };
                }
                ConnectionState::AwaitingConfirmation => return Presence::Paused,
                ConnectionState::Disconnected | ConnectionState::Failed(_) => {}
            }
        }
        if self.kept_off_for_session(id) {
            return Presence::OffThisSession;
        }
        let status = self.keep_status(id);
        let failed = match &slot.state {
            ConnectionState::Failed(why) => Some(why.clone()),
            _ => None,
        };
        match status {
            // The core keeps it watched without the selected slot ever connecting: its own state
            // counts, not the slot's.
            KeepWatching::Watching if failed.is_none() => {
                if let Some(reason) = self.connect_failure(id, status) {
                    return Presence::Unreachable {
                        reason: reason.clone(),
                        retry_at: self.kept_retry_at(id),
                    };
                }
                if self.waiting_turn(id) {
                    return Presence::WaitingTurn;
                }
                let slot_reads = slot.telemetry.is_some() && !self.kept_feed_handed_over(id);
                Presence::Watching {
                    source: if slot_reads {
                        FeedSource::Slot
                    } else {
                        FeedSource::Kept
                    },
                }
            }
            _ if waiting_for.is_some() => Presence::NeedsSignIn {
                may_need_browser: false,
                confirming: false,
                waiting_for,
            },
            KeepWatching::SignInNeeded | KeepWatching::NeedsConfirming => Presence::NeedsSignIn {
                may_need_browser: status == KeepWatching::SignInNeeded && self.keep_out_of_time(id),
                confirming: status == KeepWatching::NeedsConfirming,
                waiting_for: None,
            },
            KeepWatching::Paused => Presence::Paused,
            _ => match failed {
                Some(why) => Presence::Failed(why),
                None if matches!(slot.state, ConnectionState::Connected(_)) => Presence::Idle,
                None => Presence::NotWatched,
            },
        }
    }

    /// Writes every cluster's state to the store, and says so if any changed. Also holds the
    /// Warning-event and claim reads of every cluster a feed reads for keep watching, so its card
    /// has them whatever view shows (defect 5 of #1261).
    pub(super) fn publish_cluster_status(&mut self) {
        let states: BTreeMap<_, _> = self
            .clusters
            .iter()
            .map(|slot| {
                let id = slot.info.name.clone();
                let written = Written {
                    generation: slot.generation,
                    presence: self.cluster_presence(&id),
                    selected: self.active.as_deref() == Some(id.as_str()),
                };
                (id, written)
            })
            .collect();
        let kept: Vec<String> = states
            .iter()
            .filter(|(id, written)| written.presence.watching() && self.keep_watching(id))
            .map(|(id, _)| id.clone())
            .collect();
        let board = self.telemetry.clone();
        self.kept_counts.hold_with(
            |cluster| board.want_side_reads(cluster, SideNeed::EventsAndClaims),
            kept.iter().map(String::as_str),
        );
        // Values carried over from an earlier feed stay only while the cluster is still followed.
        let followed: Vec<String> = states
            .iter()
            .filter(|(_, written)| written.presence.followed())
            .map(|(id, _)| id.clone())
            .collect();
        self.telemetry
            .retain_carried(|cluster| followed.iter().any(|id| id == cluster));
        if self.statuses.replace(states) {
            self.emit(Event::ClusterStatusChanged);
        }
    }
}
