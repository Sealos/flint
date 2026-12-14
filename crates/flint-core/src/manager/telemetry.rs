//! Runs a telemetry feed for each wanted cluster, on the connection it already has.
//!
//! [`ClusterManager::sync_telemetry`] compares what should run with what does after every message
//! of the manager's loop, so no path that pauses, drops or replaces a connection has to remember
//! the feed. A feed never connects: it starts only from a slot's live connection, and its client
//! is that connection's read client, so it is bound by the same credential grant.

// module-tests: ../manager.rs

use std::sync::Arc;

use kube::config::Kubeconfig;
use tokio::sync::watch;

use super::{Cluster, ClusterManager};
use crate::ClusterId;
use crate::cluster;
use crate::connection::policy::Role;
use crate::credential::CredentialSource;
use crate::handle::ConnectionState;
use crate::telemetry::{SideInterest, SideNeed, Telemetry};

/// What a held board entry says while keep watching connects in place of a feed that stopped.
const HANDING_OVER: &str = "connecting in the background";

/// A running feed and the connection attempt it follows.
pub(super) struct SlotFeed {
    pub(super) attempt: u64,
    /// Held to keep it running: dropping it stops its tasks.
    feed: Telemetry,
}

/// An overview showing, and the slot it was opened on.
pub(super) struct OpenOverview {
    cluster: ClusterId,
    generation: u64,
    /// Tells a bound overview whether it may read this slot's feed.
    live: Option<watch::Sender<bool>>,
    /// Keeps the slot's Warning events and claims polled while the overview holds this slot.
    _counts: SideInterest,
}

impl ClusterManager {
    /// Records an overview only if `cluster` is still the slot `generation`.
    pub(super) fn open_overview_on(
        &mut self,
        id: u64,
        cluster: ClusterId,
        generation: u64,
        live: watch::Sender<bool>,
    ) {
        if self
            .cluster(&cluster)
            .is_some_and(|slot| slot.generation == generation)
        {
            live.send_replace(true);
            let counts = self
                .telemetry
                .want_side_reads(&cluster, SideNeed::EventsAndClaims);
            let overview = OpenOverview {
                cluster,
                generation,
                live: Some(live),
                _counts: counts,
            };
            self.overviews.insert(id, overview);
        }
    }

    /// Ends every overview whose slot is gone, before a later slot's feed can be listed.
    fn end_replaced_overviews(&mut self) {
        let clusters = &self.clusters;
        self.overviews.retain(|_, overview| {
            let holds = clusters
                .iter()
                .any(|c| c.info.name == overview.cluster && c.generation == overview.generation);
            if !holds && let Some(live) = &overview.live {
                live.send_replace(false);
            }
            holds
        });
    }

    pub(super) fn close_overview(&mut self, id: u64) {
        self.overviews.remove(&id);
    }

    /// Whether `id` should have a feed now: it is selected or in the running set, its connection
    /// is up and not paused, and that connection's credential can go on being used in its role.
    /// A credential that runs a program is used only in the foreground, unless background sign-in
    /// was consented to. A selected cluster whose kept feed was handed over needs none.
    ///
    /// The watch mode does not matter: problem detection runs in On view too (#715), on the
    /// connection the cluster already has. It never connects, so a cluster neither selected nor
    /// in the running set gets a feed only by keep watching.
    pub(super) fn wants_telemetry(&self, id: &str) -> bool {
        (self.wants_watches(id) || self.slot_feed_serves_keep(id))
            && !self.kept_feed_handed_over(id)
            && self.can_read_slot(id)
    }

    /// Whether `id`'s slot feed, still running on the connection it was started on, goes on
    /// serving keep watching after the cluster was left: its board entry and values stay, and no
    /// kept connection is made while it reads. It only carries a running feed over, never
    /// starts one: [`Self::can_read_slot`] still decides whether the slot may be read in the
    /// background, so a credential that runs a program without background consent is not read
    /// here, and its kept feed takes over under that consent instead.
    fn slot_feed_serves_keep(&self, id: &str) -> bool {
        self.kept_feed_allowed(id)
            && self.cluster(id).is_some_and(|slot| {
                slot.telemetry
                    .as_ref()
                    .is_some_and(|feed| feed.attempt == slot.attempt)
            })
    }

    fn can_read_slot(&self, id: &str) -> bool {
        let Some(slot) = self.cluster(id) else {
            return false;
        };
        let Some(credential) = slot.write_credential.as_ref() else {
            return false;
        };
        if slot.client.is_none()
            || !matches!(slot.state, ConnectionState::Connected(_))
            || credential.spent()
        {
            return false;
        }
        // The slot's access answers for a revoked grant, which the role computed here can't show.
        if credential.runs_a_command() && !slot.access.grant(CredentialSource::Plugin).allowed() {
            return false;
        }
        match self.connection_role(id) {
            Role::Foreground => true,
            // A member's connection made under background sign-in consent already runs its
            // plugin: its feed reads through the same client and serves keep watching. One a
            // single sign-in from the set view made reads through it too, and runs nothing more.
            Role::Background => {
                !credential.runs_a_command()
                    || slot.access.unattended()
                    || slot.access.signed_in_once_access()
            }
            Role::Paused | Role::Retired => false,
        }
    }

    pub(super) fn sync_namespace_requests(&mut self) {
        for index in 0..self.clusters.len() {
            let id = self.clusters[index].info.name.clone();
            if !self.can_read_slot(&id) {
                self.clusters[index].namespace_requests.stop();
                continue;
            }
            if !self.wants_watches(&id) || !self.clusters[index].namespace_requests.needs_task() {
                continue;
            }
            let target = cluster::Target::of(&self.kubeconfig.merged, &id);
            let requests = self
                .telemetry
                .request_gate(reads_token_file(&self.kubeconfig.merged, &id));
            let slot = &mut self.clusters[index];
            if let Some(client) = slot.client.as_ref() {
                slot.namespace_requests.start(
                    client.read.clone(),
                    target,
                    requests,
                    slot.watches.scope_updates(),
                );
            }
        }
    }

    pub(super) fn sync_namespace_problems(&mut self) {
        for index in 0..self.clusters.len() {
            let id = self.clusters[index].info.name.clone();
            if !self.can_read_slot(&id) {
                self.clusters[index].namespace_problems.stop();
                continue;
            }
            if !self.wants_watches(&id) {
                self.clusters[index].namespace_problems.stop();
                continue;
            }
            if !self.clusters[index].namespace_problems.needs_task() {
                continue;
            }
            let target = cluster::Target::of(&self.kubeconfig.merged, &id);
            let requests = self
                .telemetry
                .request_gate(reads_token_file(&self.kubeconfig.merged, &id));
            let waits = self.problem_waits(&id);
            let slot = &mut self.clusters[index];
            if let Some(client) = slot.client.as_ref() {
                slot.namespace_problems.start(
                    client.read.clone(),
                    target,
                    requests,
                    slot.watches.scope_updates(),
                    waits,
                );
            }
        }
    }

    /// Stops every feed no longer wanted or on an older connection, and starts those missing.
    pub(super) fn sync_telemetry(&mut self) {
        self.stop_unwanted_telemetry();
        for index in 0..self.clusters.len() {
            let id = self.clusters[index].info.name.clone();
            if self.clusters[index].telemetry.is_none() && self.wants_telemetry(&id) {
                self.start_telemetry(index, &id);
            }
        }
        self.sync_histories();
    }

    /// Stops every feed no longer wanted or on an older connection and takes it off the board.
    /// Starts nothing, so a load can call it before saying what changed.
    pub(super) fn stop_unwanted_telemetry(&mut self) {
        self.end_replaced_overviews();
        for index in 0..self.clusters.len() {
            let id = self.clusters[index].info.name.clone();
            let wanted = self.wants_telemetry(&id);
            let slot = &mut self.clusters[index];
            if slot
                .telemetry
                .as_ref()
                .is_some_and(|feed| !wanted || feed.attempt != slot.attempt)
            {
                slot.telemetry = None;
                // Left while kept watching, with a kept feed still to come: its last values
                // stay until that feed lists its own, so its card and row never blank.
                if self.awaits_kept_feed(&id) {
                    self.telemetry.hold_as(&id, HANDING_OVER);
                }
            }
        }
        let running: Vec<&str> = self
            .clusters
            .iter()
            .filter(|slot| slot.telemetry.is_some())
            .map(|slot| slot.info.name.as_str())
            .collect();
        // A held entry stays only while keep watching still waits for its own feed: once that
        // feed lists its entry in place of the held one, or is no longer wanted, it goes.
        let awaiting: Vec<String> = self
            .clusters
            .iter()
            .map(|slot| slot.info.name.clone())
            .filter(|id| self.awaits_kept_feed(id))
            .collect();
        let keep = &self.keep;
        self.telemetry.retain(|cluster| {
            running.contains(&cluster)
                || keep.holds_board_entry(cluster)
                || awaiting.iter().any(|id| id == cluster)
        });
    }

    /// How long a pod on `id` may stay Pending and an autoscaler at its limit, at the server the
    /// context points to now.
    pub(super) fn problem_waits(&self, id: &str) -> crate::problems::ProblemWaits {
        let server = self
            .cluster(id)
            .and_then(|slot| slot.info.server.as_deref());
        crate::problems::ProblemWaits::of(&self.settings.thresholds_for(id, server))
    }

    /// Gives every running feed its problem waits, so a change applies without a restart.
    pub(super) fn apply_problem_waits(&self) {
        for slot in &self.clusters {
            let waits = self.problem_waits(&slot.info.name);
            if let Some(running) = &slot.telemetry {
                running.feed.set_waits(waits);
            }
            slot.namespace_problems.set_waits(waits);
        }
        self.apply_kept_problem_waits();
    }

    fn start_telemetry(&mut self, index: usize, id: &str) {
        let target = cluster::Target::of(&self.kubeconfig.merged, id);
        let timing = self.telemetry_timing;
        let waits = self.problem_waits(id);
        let requests = self
            .telemetry
            .request_gate(reads_token_file(&self.kubeconfig.merged, id));
        let pin = self
            .contexts
            .pin(id, self.clusters[index].info.server.as_deref());
        if self.clusters[index].client.is_none() {
            return;
        }
        // The cluster's history, which a feed before this one may have written.
        let trends = self.history_store(id, self.clusters[index].fingerprint);
        let slot: &mut Cluster = &mut self.clusters[index];
        let generation = slot.generation;
        let Some(client) = slot.client.as_ref().map(|clients| clients.read.clone()) else {
            return;
        };
        let mut feed = Telemetry::start(
            id.into(),
            client,
            target,
            Arc::clone(&trends),
            timing,
            requests,
            waits,
            self.telemetry.side_demand(id),
        );
        self.telemetry
            .publish(id, generation, pin, &mut feed, trends);
        slot.telemetry = Some(SlotFeed {
            attempt: slot.attempt,
            feed,
        });
    }
}

/// Whether `context`'s user names a token file, which the client rereads as it expires.
pub(super) fn reads_token_file(config: &Kubeconfig, context: &str) -> bool {
    let user = config
        .contexts
        .iter()
        .find(|named| named.name == context)
        .and_then(|named| named.context.as_ref())
        .and_then(|context| context.user.as_deref());
    user.is_some_and(|user| {
        config.auth_infos.iter().any(|named| {
            named.name == user
                && named
                    .auth_info
                    .as_ref()
                    .is_some_and(|auth| auth.token_file.is_some())
        })
    })
}
