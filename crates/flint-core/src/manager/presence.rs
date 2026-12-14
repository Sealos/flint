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
use crate::telemetry::{CarryAs, SideNeed};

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
                // Paused, its connection stays up but nothing reads it: its views stay with its
                // last values, stopped, and writes are refused.
                ConnectionState::Connected(_) if self.paused(id) => {
                    return Presence::Paused { connected: true };
                }
                ConnectionState::Connected(_) => {
                    return Presence::Watching {
                        source: if self.kept_feed_handed_over(id) {
                            FeedSource::Kept
                        } else {
                            FeedSource::Slot
                        },
                    };
                }
                ConnectionState::AwaitingConfirmation => {
                    return Presence::Paused { connected: false };
                }
                // The selected cluster's own failure comes first, with its Retry: no background
                // choice hides it.
                ConnectionState::Failed(why) => return Presence::Failed(why.clone()),
                ConnectionState::Disconnected => {}
            }
        }
        let status = self.keep_status(id);
        // A running set's member is read by its slot's feed while the set runs, whatever its
        // background choice: no background state hides that a feed reads it. A slot feed serving
        // keep watching is said below.
        if slot.telemetry.is_some()
            && (status != KeepWatching::Watching || self.kept_off_for_session(id))
        {
            return Presence::Watching {
                source: FeedSource::Slot,
            };
        }
        if self.kept_off_for_session(id) {
            return Presence::OffThisSession;
        }
        let failed = match &slot.state {
            ConnectionState::Failed(why) => Some(why.clone()),
            _ => None,
        };
        // A kept feed that is up reads it, whatever an earlier selection's connection did.
        let kept_up = self.kept_feed_up(id);
        match status {
            // The core keeps it watched without the selected slot ever connecting: its own state
            // counts, not the slot's.
            KeepWatching::Watching
                if failed.is_none() || kept_up || self.connect_failure(id, status).is_some() =>
            {
                if let Some(reason) = self.connect_failure(id, status) {
                    return Presence::Unreachable {
                        reason: reason.clone(),
                        retry_at: self.kept_retry_at(id),
                    };
                }
                if self.waiting_turn(id) {
                    return Presence::WaitingTurn;
                }
                // Watching only while a feed reads it: its kept one, or its slot's serving keep
                // watching. Until then its kept connection is being made.
                if kept_up {
                    Presence::Watching {
                        source: FeedSource::Kept,
                    }
                } else if slot.telemetry.is_some() {
                    Presence::Watching {
                        source: FeedSource::Slot,
                    }
                } else {
                    Presence::Connecting { waiting_for }
                }
            }
            // Its own reason for a sign-in comes first; a queued sign-in only adds what it waits
            // for.
            KeepWatching::SignInNeeded | KeepWatching::NeedsConfirming => Presence::NeedsSignIn {
                may_need_browser: status == KeepWatching::SignInNeeded && self.keep_out_of_time(id),
                confirming: status == KeepWatching::NeedsConfirming,
                waiting_for,
            },
            _ if waiting_for.is_some() => Presence::NeedsSignIn {
                may_need_browser: false,
                confirming: false,
                waiting_for,
            },
            KeepWatching::Paused => Presence::Paused { connected: false },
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
        // Values carried over from an earlier feed stay only while another feed of the same slot
        // takes over: once it can't (unreachable, a sign-in needed, failed, no longer followed),
        // they go, and readers see the cluster unread, as they would without them.
        // A paused cluster whose connection stays up keeps them too, as they are: stopped.
        let keep: BTreeMap<&str, (u64, CarryAs)> = states
            .iter()
            .filter_map(|(id, written)| {
                let carry = if written.presence.handing_over() {
                    CarryAs::HandingOver
                } else if written.presence.paused_connected() {
                    CarryAs::Stopped
                } else {
                    return None;
                };
                Some((id.as_str(), (written.generation, carry)))
            })
            .collect();
        self.telemetry.retain_carried(|cluster, generation| {
            keep.get(cluster)
                .filter(|(kept, _)| *kept == generation)
                .map(|(_, carry)| *carry)
        });
        if self.statuses.replace(states) {
            self.emit(Event::ClusterStatusChanged);
        }
    }
}
