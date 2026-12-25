//! The app's view of the cluster list, updated from core events.

use super::dashboard::{
    FEED_START_TIMEOUT, FeedId,
    cluster_card::{CardState, ReadPhase, unreadable_state},
};
use flint_core::telemetry::{ClusterTelemetry, KindCheck, WatchedKind};
use std::collections::{HashMap, HashSet};
use std::ffi::OsString;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use flint_core::handle::{ActivationRefused, ReadPin};
use flint_core::keep_watching::{KeepWatchView, KeepWatching, SessionKeepWatching};
use flint_core::problems::ProblemSeverity;
use flint_core::settings::{ClusterTag, TrustState};
use flint_core::{
    Appearance, ClusterDiscovery, ClusterId, ClusterSummary, Command, ConnectionState, CoreHandle,
    Event, Protection, Settings, WatchMode,
};
use gpui_kit::base::{TestSupportExt as _, TestTextExt as _};
use gpui_kit::component::Theme;
use gpui_kit::component::tooltip::Tooltip;
use gpui_kit::*;

use super::alert_reach::Alerting;
use super::cluster_tag;
use super::connection_failure::{self, ShownDefinition};
use super::connection_route::route_text;
use super::nav::NavPanel;
use super::tooltip_text::{cap_width, shorten_path};
use super::watch_gaps::choice_against_saved;
use super::workspace::{WRITES_PAUSED_TIP, protection_text, server_text};

/// The most automatic recording starts the model keeps for the alert center to announce.
pub const MAX_AUTO_RECORDINGS_KEPT: usize = 16;

#[derive(Default)]
struct FirstReads(HashMap<String, PendingRead>);

struct PendingRead {
    generation: u64,
    feed: Option<FeedId>,
    source: Option<flint_core::cluster_status::FeedSource>,
    deadline: Instant,
    notified: bool,
}

impl FirstReads {
    fn observe(
        &mut self,
        cluster: &ClusterSummary,
        coverage: &Coverage,
        telemetry: Option<&ClusterTelemetry>,
        now: Instant,
    ) -> ReadPhase {
        let name = cluster.info.name.as_str();
        let generation = cluster.generation;
        if !matches!(
            coverage,
            Coverage::Watching { .. } | Coverage::Connecting { waiting_for: None }
                // An admitted set member can be waiting for its slot before a feed is registered.
                | Coverage::Idle | Coverage::NotWatched | Coverage::OffThisSession
        ) {
            self.0.remove(name);
            return ReadPhase::Current;
        }
        let telemetry = telemetry.filter(|t| t.generation == generation);
        let state = match telemetry {
            None => CardState::Waiting,
            Some(t) => unreadable_state(&t.snapshot.availability).unwrap_or(CardState::Live),
        };
        let phase = ReadPhase::of(Some(&state), telemetry.is_some_and(|t| t.carried));
        if phase != ReadPhase::Starting {
            self.0.remove(name);
            return phase;
        }
        // Only a registered feed has a deadline. A connect or sign-in may take up to the core's own
        // longer timeout, which reports its failure, and a deadline must never outlive the
        // connection it was started for.
        let Coverage::Watching { source } = coverage else {
            self.0.remove(name);
            return ReadPhase::Starting;
        };
        let source = Some(*source);
        let feed = telemetry.map(FeedId::of);
        if let Some(pending) = self.0.get(name)
            && pending.generation == generation
            && pending.source == source
            && pending.feed == feed
        {
            return if now >= pending.deadline {
                ReadPhase::TimedOut
            } else {
                ReadPhase::Starting
            };
        }
        self.0.insert(
            name.to_owned(),
            PendingRead {
                generation,
                source,
                feed,
                deadline: now + FEED_START_TIMEOUT,
                notified: false,
            },
        );
        ReadPhase::Starting
    }

    /// Wake even a sidebar on another screen when a silent feed misses its deadline.
    fn due(&mut self, now: Instant) -> bool {
        let mut due = false;
        for pending in self.0.values_mut() {
            if !pending.notified && now >= pending.deadline {
                pending.notified = true;
                due = true;
            }
        }
        due
    }
}

pub struct ClustersModel {
    first_reads: std::cell::RefCell<FirstReads>,
    core: CoreHandle,
    pub clusters: Vec<ClusterSummary>,
    pub shadowed: Vec<flint_core::kubeconfig::ShadowedEntry>,
    pub kubeconfig_errors: Vec<(PathBuf, String)>,
    /// Files in configured kubeconfig folders that are something else.
    pub kubeconfig_skipped: Vec<PathBuf>,
    /// Every kubeconfig path the core looked at, and whether it existed, for the empty state.
    pub kubeconfig_paths: Vec<(PathBuf, bool)>,
    /// `KUBECONFIG` as this process saw it, for the empty state.
    pub kubeconfig_env: Option<OsString>,
    /// False until the core has loaded kubeconfig once.
    pub loaded: bool,
    pub active: Option<ClusterId>,
    pub settings: Arc<Settings>,
    /// Clusters this model asked to stop trusting, by request, until the core reports that
    /// request done: the trust [`ClustersModel::settings`] holds no longer counts for what is
    /// shown.
    stopping_trust: HashMap<ClusterId, u64>,
    /// How many times each cluster has connected, for what was read on an earlier connection.
    connections: HashMap<ClusterId, u64>,
    /// The newest Trust or Stop Trusting request the core has finished.
    pub(in crate::ui) trust_settled: u64,
    /// Why `settings.toml` could not be read. While set, nothing is trusted.
    pub settings_error: Option<String>,
    /// [`Self::settings_error`] is only that the file, readable again, waits for a restart.
    pub(in crate::ui) settings_restart_needed: bool,
    /// What stopped being watched without anyone choosing it.
    pub(in crate::ui) gaps: super::watch_gaps::WatchGaps,
    /// The last error not tied to a cluster connection (for example a settings write). Cleared
    /// when the user issues the next command; if that one fails, its error replaces it.
    pub last_error: Option<String>,
    /// What keeps every alert from being shown now, as the alert center last saw it.
    pub(in crate::ui) alerts_blocked: Option<&'static str>,
    /// The latest discovery result per cluster, and why the last discovery failed, if it did:
    /// only for the cluster's current slot ([`ClusterSummary::generation`]).
    pub discovery: HashMap<ClusterId, Discovered>,
    /// Discovery of a slot newer than the cluster list the model has (the core's queue can put
    /// the list behind it, #255): used once the list catches up.
    ahead: HashMap<ClusterId, Discovered>,
    /// Each cluster's keep-watching toggle, as the core last reported it.
    keep_watching: Arc<std::collections::BTreeMap<ClusterId, KeepWatchView>>,
    /// States set by tests in place of the core's store.
    #[cfg(test)]
    presence_for_test: HashMap<ClusterId, Coverage>,
    /// Feeds set by tests in place of the core's telemetry, one per cluster.
    #[cfg(test)]
    feed_for_test: HashMap<ClusterId, ClusterTelemetry>,
    /// Whether a test fed the model a cluster's state itself, in place of the core: each
    /// cluster's state then comes from a stand-in for the core's store (`clusters_tests.rs`).
    #[cfg(test)]
    pub(in crate::ui) fed_for_test: bool,
    /// Recordings started by themselves on trouble, newest last, each with its number in this
    /// run, for the alert center to announce once. At most [`MAX_AUTO_RECORDINGS_KEPT`].
    pub auto_recordings: std::collections::VecDeque<(u64, Arc<flint_core::AutoRecording>)>,
    /// The number the next one gets.
    next_auto_recording: u64,
    /// Background sign-in clicks whose offer is awaited: only the newest one's answer counts.
    sign_in_asks: super::keep_watching::SignInAsks,
    /// The selected cluster's connection attempts, while it is not connected.
    connection_progress: Option<flint_core::ConnectionProgress>,
    /// Which cluster each cluster's sign-in waits for, as the core last reported it.
    sign_in_waits: Arc<std::collections::BTreeMap<ClusterId, flint_core::SignInWait>>,
    /// The sign-ins of several watched clusters, as the core last reported them.
    sign_in_queue: Option<Arc<flint_core::keep_watching::SignInQueueView>>,
    /// The cluster to activate once kubeconfig is loaded (`FLINT_CLUSTER`). Taken on first load.
    startup_cluster: Option<String>,
    /// How many times the person navigated (`Workspace::navigated`),
    /// for a click that waits on the core to see whether it is still the latest.
    pub(in crate::ui) navigation_epoch: u64,
    /// The cluster the person last picked, as it was when picked: asked for again, pinned, when an
    /// older request's late answer moved the selection away from it.
    pub(in crate::ui) picked: Option<PickedCluster>,
    /// Each cluster's problem counts, kept with the snapshot they were counted from: the feed
    /// publishes a new snapshot when it changes, so a redraw of the same one reads these.
    problem_counts: std::cell::RefCell<HashMap<ClusterId, CountedProblems>>,
    /// What each cluster is called on screen, kept while the cluster list and the saved names
    /// stay the same: a redraw that changed neither reads this, and does not build it again.
    names: std::cell::RefCell<Option<CachedNames>>,
    /// How many times [`Self::names`] built the names, for tests of what a redraw costs.
    #[cfg(test)]
    names_built: std::cell::Cell<usize>,
    /// Every command sent to the core, in order, for tests to check what a click asked for.
    #[cfg(test)]
    pub(in crate::ui) sent: Vec<Command>,
    _events: Task<()>,
}

/// The cluster names built for these contexts and saved names.
struct CachedNames {
    contexts: Vec<String>,
    saved: std::collections::BTreeMap<String, String>,
    names: flint_core::display::ClusterNames,
}

/// A cluster's problem counts with the snapshot they were counted from.
type CountedProblems = (
    Arc<flint_core::telemetry::TelemetrySnapshot>,
    Option<flint_core::problem_objects::SeverityCounts>,
);

/// A cluster the person picked, with the slot and identity they picked.
#[derive(Debug, Clone)]
pub(in crate::ui) struct PickedCluster {
    pub name: ClusterId,
    pub pin: ReadPin,
    pub generation: u64,
    /// `ClustersModel::navigation_epoch` when it was picked.
    pub at: u64,
}

impl ClustersModel {
    /// How many times `cluster` has connected since the app started.
    pub(in crate::ui) fn connections(&self, cluster: &str) -> u64 {
        self.connections.get(cluster).copied().unwrap_or_default()
    }

    /// `settings` are the ones loaded at startup, until the core reports its own.
    pub fn new(
        core: CoreHandle,
        settings: Settings,
        startup_cluster: Option<String>,
        cx: &mut Context<Self>,
    ) -> Self {
        let events = core.events();
        let task = cx.spawn(async move |this, cx| {
            while let Ok(event) = events.recv().await {
                if this.update(cx, |model, cx| model.apply(event, cx)).is_err() {
                    break;
                }
            }
        });
        Self {
            core,
            clusters: Vec::new(),
            shadowed: Vec::new(),
            kubeconfig_errors: Vec::new(),
            kubeconfig_skipped: Vec::new(),
            kubeconfig_paths: Vec::new(),
            kubeconfig_env: std::env::var_os("KUBECONFIG"),
            loaded: false,
            active: None,
            settings: Arc::new(settings),
            stopping_trust: HashMap::new(),
            trust_settled: 0,
            settings_error: None,
            settings_restart_needed: false,
            gaps: Default::default(),
            last_error: None,
            alerts_blocked: None,
            discovery: HashMap::new(),
            ahead: HashMap::new(),
            connection_progress: None,
            sign_in_waits: Arc::default(),
            sign_in_queue: None,
            keep_watching: Arc::default(),
            #[cfg(test)]
            presence_for_test: HashMap::new(),
            #[cfg(test)]
            feed_for_test: HashMap::new(),
            #[cfg(test)]
            fed_for_test: false,
            auto_recordings: Default::default(),
            next_auto_recording: 0,
            sign_in_asks: Default::default(),
            startup_cluster,
            navigation_epoch: 0,
            picked: None,
            first_reads: Default::default(),
            connections: Default::default(),
            problem_counts: Default::default(),
            names: Default::default(),
            #[cfg(test)]
            names_built: Default::default(),
            #[cfg(test)]
            sent: Vec::new(),
            _events: task,
        }
    }

    fn apply(&mut self, event: Event, cx: &mut Context<Self>) {
        match event {
            Event::ClustersChanged(snapshot) => {
                let counted = self.problem_counts.get_mut();
                let keep = &self.keep_watching;
                self.gaps.files_seen(&snapshot.paths);
                self.gaps.clusters_changed(
                    &self.clusters,
                    &snapshot.clusters,
                    |name| {
                        let counts = counted.get(name).and_then(|(_, counts)| *counts);
                        (counts, keep.get(name).and_then(choice_against_saved))
                    },
                    jiff::Timestamp::now(),
                );
                replace_clusters(
                    &mut self.discovery,
                    &mut self.ahead,
                    &mut self.clusters,
                    &snapshot.clusters,
                );
                self.first_reads.get_mut().0.retain(|name, pending| {
                    self.clusters
                        .iter()
                        .any(|c| c.info.name == *name && c.generation == pending.generation)
                });
                self.shadowed.clone_from(&snapshot.shadowed);
                self.kubeconfig_errors = snapshot.errors.clone();
                self.kubeconfig_skipped.clone_from(&snapshot.skipped);
                self.kubeconfig_paths = snapshot.paths.clone();
                self.loaded = true;
                self.forget_changed_dismissals();
                if let Some(requested) = self.startup_cluster.take() {
                    match startup_cluster(&requested, &self.clusters) {
                        Some(id) => {
                            tracing::info!(cluster = id, "FLINT_CLUSTER: activating");
                            self.activate(id);
                        }
                        None => tracing::warn!(
                            cluster = requested,
                            "FLINT_CLUSTER names a context that is not in the loaded kubeconfig; \
                             starting with nothing selected"
                        ),
                    }
                }
            }
            Event::KeepWatchingChanged(views) => self.keep_watching = views,
            // Read from the core's store as views draw: the change only asks them to.
            Event::ClusterStatusChanged => {}
            Event::RecordingStarted(started) => {
                if self.auto_recordings.len() == MAX_AUTO_RECORDINGS_KEPT {
                    self.auto_recordings.pop_front();
                }
                self.next_auto_recording += 1;
                self.auto_recordings
                    .push_back((self.next_auto_recording, started));
            }
            Event::ActiveChanged(active) => self.active = active,
            Event::ActiveRemoved(cluster) => self.gaps.active_removed(cluster),
            Event::ConnectionChanged { cluster, state } => {
                if matches!(state, ConnectionState::Connected(_)) {
                    *self.connections.entry(cluster.clone()).or_default() += 1;
                }
                if let Some(c) = self.clusters.iter_mut().find(|c| c.info.name == cluster) {
                    c.state = state;
                }
            }
            Event::ConnectionProgress(progress) => self.connection_progress = progress,
            Event::SignInQueueChanged(queue) => self.sign_in_queue = queue,
            Event::SignInWaits(waits) => self.sign_in_waits = waits,
            Event::WritesEnded {
                cluster,
                write_epoch,
            } => {
                if let Some(c) = self.clusters.iter_mut().find(|c| c.info.name == cluster) {
                    c.write_epoch = c.write_epoch.max(write_epoch);
                }
            }
            Event::SettingsChanged {
                settings,
                error,
                restart_needed,
                trust_settled,
            } => {
                self.note_settings(error.is_none());
                self.settings_restart_needed = restart_needed;
                self.settings = settings;
                self.settings_error = error;
                self.trust_settled = trust_settled;
                self.stopping_trust
                    .retain(|_, request| *request > trust_settled);
            }
            Event::DiscoveryChanged {
                cluster,
                generation,
                discovery,
                error,
            } => {
                let found = Discovered {
                    discovery,
                    error,
                    generation,
                };
                let current = self
                    .clusters
                    .iter()
                    .find(|c| c.info.name == cluster)
                    .map(|c| c.generation);
                match current {
                    // An older slot's: stale.
                    Some(current) if generation < current => {}
                    // A newer slot's than the list the model has: kept for when it comes.
                    Some(current) if generation > current => {
                        self.ahead.insert(cluster, found);
                    }
                    _ => {
                        self.discovery.insert(cluster, found);
                    }
                }
            }
            Event::Error(message) => {
                tracing::warn!("{message}");
                self.last_error = Some(message);
            }
        }
        cx.notify();
    }

    /// What was discovered of `cluster`'s current slot: nothing for an older one.
    pub fn discovered(&self, cluster: &str) -> Option<&Discovered> {
        let generation = self
            .clusters
            .iter()
            .find(|c| c.info.name == cluster)
            .map(|c| c.generation);
        self.discovery
            .get(cluster)
            .filter(|d| generation.is_none_or(|g| g == d.generation))
    }

    /// Selects `cluster`. One selected already is picked as it is shown, so a pick made while an
    /// edit of its kubeconfig arrives never agrees to a sign-in program nobody was asked about.
    pub fn activate(&mut self, cluster: ClusterId) {
        match self.active_cluster().filter(|c| c.info.name == cluster) {
            Some(shown) => {
                let shown = ShownDefinition::of(shown);
                self.activate_shown(shown);
            }
            None => self.send(Command::Activate(cluster)),
        }
    }

    /// Whether the selected cluster waits for a person to connect it on a changed definition.
    pub(in crate::ui) fn active_waits_for_connect(&self) -> bool {
        self.active_cluster().is_some_and(
            |c| matches!(&c.state, ConnectionState::Failed(why) if why.waits_for_connect()),
        )
    }

    /// Selects `shown` again. The core ignores it once the cluster is on another definition.
    pub(in crate::ui) fn activate_shown(&mut self, shown: ShownDefinition) {
        self.send(Command::ActivateShown {
            cluster: shown.cluster,
            generation: shown.generation,
            fingerprint: shown.fingerprint,
        });
    }

    /// The selected cluster's connection attempts, unless they are an older slot's.
    pub(in crate::ui) fn active_progress(&self) -> Option<&flint_core::ConnectionProgress> {
        let active = self.active_cluster()?;
        self.connection_progress
            .as_ref()
            .filter(|p| p.cluster == active.info.name && p.generation == active.generation)
    }

    /// Whether the selected cluster has an attempt under way or a retry waiting.
    pub(in crate::ui) fn can_cancel_connection(&self) -> bool {
        self.active_cluster()
            .is_some_and(|c| matches!(c.state, ConnectionState::Connecting))
            || self
                .active_progress()
                .is_some_and(|p| p.next_retry.is_some())
    }

    /// Stops the selected cluster's attempt and its automatic retries.
    pub(in crate::ui) fn cancel_connection(&mut self) {
        let Some(active) = self.active_cluster() else {
            return;
        };
        let command = Command::CancelConnection {
            cluster: active.info.name.clone(),
            generation: active.generation,
        };
        self.send(command);
    }

    /// Activates `cluster` only if the core still holds it as this slot and identity.
    pub fn activate_pinned(
        &mut self,
        cluster: &str,
        pin: ReadPin,
        generation: u64,
    ) -> impl Future<Output = Result<(), ActivationRefused>> + use<> {
        self.last_error = None;
        self.core.activate_pinned(cluster, pin, generation)
    }

    /// Sends a command and clears the previous command's error. The core reports a failure as an
    /// `Event::Error`, which arrives after this (both channels are FIFO).
    fn send(&mut self, command: Command) {
        self.last_error = None;
        // An Off drops the background sign-in click still awaiting its offer.
        if let Some(cluster) =
            super::keep_watching::ends_sign_in_ask(&command, &self.keep_watching, &self.settings)
        {
            self.sign_in_asks.off(cluster);
        }
        #[cfg(test)]
        self.sent.push(command.clone());
        self.core.send(command);
    }

    /// Sets the global watch mode (`cluster: None`), or a cluster's override (`mode: None`
    /// removes it). Written to `settings.toml`; the change comes back as a settings event.
    pub fn set_watch_mode(&mut self, cluster: Option<ClusterId>, mode: Option<WatchMode>) {
        self.send(Command::SetWatchMode { cluster, mode });
    }

    /// What `cluster`'s sign-in waits for, if it waits: the store's, or, while a kept feed serves
    /// the selected cluster as its own connection is made, that connection's wait.
    pub fn sign_in_wait(
        &self,
        cluster: &ClusterSummary,
        coverage: &Coverage,
    ) -> Option<flint_core::SignInWait> {
        match coverage {
            Coverage::Connecting { waiting_for } | Coverage::NeedsSignIn { waiting_for, .. } => {
                waiting_for.clone()
            }
            Coverage::Watching { .. } if matches!(cluster.state, ConnectionState::Connecting) => {
                self.sign_in_waits.get(&cluster.info.name).cloned()
            }
            _ => None,
        }
    }

    /// [`Self::sign_in_wait`] in words ("waiting for the sign-in of …").
    pub fn waiting_phrase(&self, cluster: &ClusterSummary, coverage: &Coverage) -> Option<String> {
        self.sign_in_wait(cluster, coverage)
            .map(|wait| super::connection_progress::sign_in_wait_phrase(&cluster.info.name, &wait))
    }

    pub fn sign_in_waits_for(&self, cluster: &str) -> Option<String> {
        self.sign_in_waits
            .get(cluster)
            .map(|wait| super::connection_progress::sign_in_wait_phrase(cluster, wait))
    }

    /// Withdraws `cluster`'s Sign in click while it waits for the sign-in slot: nothing runs.
    pub fn cancel_sign_in(&mut self, cluster: ClusterId) {
        self.send(Command::CancelSignIn(cluster));
    }

    /// Sets the sign-in waits as the core would report them.
    #[cfg(test)]
    pub fn set_sign_in_waits_for_test(
        &mut self,
        waits: std::collections::BTreeMap<ClusterId, flint_core::SignInWait>,
    ) {
        self.sign_in_waits = Arc::new(waits);
        self.fed_for_test = true;
    }

    /// `cluster`'s keep-watching toggle, once the core has reported it.
    pub fn keep_watching(&self, cluster: &str) -> Option<&KeepWatchView> {
        self.keep_watching.get(cluster)
    }

    /// Every cluster's keep-watching toggle, as the core last reported them.
    pub fn keep_watching_views(&self) -> Arc<std::collections::BTreeMap<ClusterId, KeepWatchView>> {
        self.keep_watching.clone()
    }

    /// Whether any cluster is meant to be kept watching: a session-only watch, one that waits to be
    /// confirmed on another server, and one that kubeconfig no longer lists, included. What every screen says of alerts never chosen.
    pub fn any_kept_watching(&self) -> bool {
        any_watching(&self.keep_watching)
            || self.keep_watching.values().any(watch_moved)
            || !self.missing_watches().is_empty()
    }

    /// The sign-ins of several watched clusters asked for at once, until dismissed.
    pub fn sign_in_queue(&self) -> Option<&flint_core::keep_watching::SignInQueueView> {
        self.sign_in_queue.as_deref()
    }

    /// Ends those sign-ins, or forgets them once over: nothing still waiting runs.
    pub fn stop_sign_ins(&mut self) {
        if let Some(queue) = &self.sign_in_queue {
            let id = queue.id;
            self.send(Command::StopSignInQueue(id));
        }
    }

    /// Sets the sign-in queue as the core would report it.
    #[cfg(test)]
    pub fn set_sign_in_queue_for_test(
        &mut self,
        queue: Option<flint_core::keep_watching::SignInQueueView>,
    ) {
        self.sign_in_queue = queue.map(Arc::new);
    }

    /// Sets the keep-watching toggles as the core would report them.
    #[cfg(test)]
    pub fn set_keep_watching_for_test(
        &mut self,
        views: std::collections::BTreeMap<ClusterId, KeepWatchView>,
    ) {
        self.keep_watching = Arc::new(views);
        self.fed_for_test = true;
    }

    /// Turns keeping `cluster` watched on, on `definition`, or off (`None`). This never lets an
    /// exec plugin run: that is [`Self::turn_background_sign_in`].
    pub fn set_keep_watching(&mut self, cluster: ClusterId, definition: Option<u64>) {
        self.send(Command::SetKeepWatching {
            cluster,
            definition,
        });
    }

    /// Sets keeping `cluster` watched for this session only, or uses its saved choice again.
    /// Nothing is written. Turning it on never lets an exec plugin run either.
    pub fn set_session_keep_watching(&mut self, cluster: ClusterId, choice: SessionKeepWatching) {
        self.send(Command::SetSessionKeepWatching { cluster, choice });
    }

    /// Stops everything the core runs for `cluster` until it is selected again.
    pub(in crate::ui) fn disconnect(&mut self, cluster: ClusterId) {
        self.send(Command::DisconnectCluster(cluster));
    }

    /// Before a Settings save of `writes` is sent: keep watching turned off drops that cluster's
    /// background sign-in click still awaiting its offer, as the toggle's Off does.
    pub(in crate::ui) fn settings_saving(
        &mut self,
        writes: &[flint_core::settings::SettingsWrite],
    ) {
        for write in writes {
            if let flint_core::settings::SettingsWrite::KeepWatching { context, on: None } = write {
                self.sign_in_asks.off(context);
            }
        }
    }

    /// Turns `cluster`'s background sign-in off at once: its consent ends. The toggle asks
    /// first when that ends port forwards (`Workspace::turn_off_background_sign_in`).
    pub(in crate::ui) fn revoke_background_sign_in(&mut self, cluster: ClusterId) {
        self.send(Command::RevokeBackgroundSignIn(cluster));
    }

    /// [`Self::revoke_background_sign_in`] on the way out: the consent saved for `cluster` is
    /// removed from the settings before this returns, as a quit does not wait for the core to
    /// write it (#1099).
    pub(in crate::ui) fn revoke_background_sign_in_at_quit(&mut self, cluster: &str) {
        self.last_error = None;
        #[cfg(test)]
        self.sent
            .push(Command::RevokeBackgroundSignIn(cluster.to_owned()));
        if let Err(e) = self.core.revoke_background_sign_in_now(cluster) {
            tracing::warn!("the saved background sign-in of {cluster:?} was not removed: {e}");
        }
    }

    /// For the background sign-in toggle's click handler alone: turns it on for the exact
    /// definition `shown`, or off (`None`), which takes effect at once.
    pub fn turn_background_sign_in(
        &mut self,
        cluster: ClusterId,
        shown: Option<u64>,
        cx: &mut Context<Self>,
    ) {
        let Some(shown) = shown else {
            self.revoke_background_sign_in(cluster);
            return;
        };
        if let Some(why) = super::keep_watching::SIGN_IN_BLOCKED {
            self.last_error = Some(why.to_owned());
            cx.notify();
            return;
        }
        let ask = self.sign_in_asks.ask(&cluster);
        let view = self.keep_watching.get(&cluster);
        let origin = super::keep_watching::approval_origin(view);
        let saved = view.map(|view| view.saved);
        let offer = self
            .core
            .offer_keep_watching_for(&cluster, shown, origin, saved);
        cx.spawn(async move |this, cx| {
            let offer = offer.await;
            let _ = this.update(cx, |model, cx| {
                // An answer to an older click, or one turned off since, is dropped.
                if !model.sign_in_asks.answered(&cluster, ask) {
                    return;
                }
                match offer {
                    Ok(offer) => model.send(Command::ApproveKeepWatching(offer.approve())),
                    Err(why) => {
                        model.last_error = Some(why);
                        cx.notify();
                    }
                }
            });
        })
        .detach();
    }

    /// What each cluster is called on screen. Built again only when the cluster list or the
    /// saved names changed, so a redraw shares the names of the one before (ask
    /// [`flint_core::display::ClusterNames::is_same_build`] whether they changed).
    pub fn names(&self) -> flint_core::display::ClusterNames {
        let mut cache = self.names.borrow_mut();
        if let Some(cached) = &*cache
            && cached.saved == self.settings.cluster_names
            && cached
                .contexts
                .iter()
                .map(String::as_str)
                .eq(self.clusters.iter().map(|c| c.info.name.as_str()))
        {
            return cached.names.clone();
        }
        #[cfg(test)]
        self.names_built.set(self.names_built.get() + 1);
        let names = flint_core::display::ClusterNames::new(
            self.clusters.iter().map(|c| c.info.name.as_str()),
            &self.settings.cluster_names,
        );
        *cache = Some(CachedNames {
            contexts: self.clusters.iter().map(|c| c.info.name.clone()).collect(),
            saved: self.settings.cluster_names.clone(),
            names: names.clone(),
        });
        names
    }

    /// How many times the names were built, since the model was made.
    #[cfg(test)]
    pub(in crate::ui) fn names_built(&self) -> usize {
        self.names_built.get()
    }

    pub fn set_cluster_pinned(&mut self, cluster: ClusterId, pinned: bool) {
        self.send(Command::SetClusterPinned { cluster, pinned });
    }

    pub fn is_pinned(&self, cluster: &str) -> bool {
        self.settings
            .pinned_clusters
            .iter()
            .any(|name| name == cluster)
    }

    /// The sidebar and Select Cluster share this order. An empty query includes all clusters.
    pub fn sidebar_rows(
        &self,
        query: &str,
        names: &flint_core::display::ClusterNames,
    ) -> Vec<&ClusterSummary> {
        let pins: HashSet<_> = self
            .settings
            .pinned_clusters
            .iter()
            .map(String::as_str)
            .collect();
        let mut matcher = super::palette_model::Matcher::new(query);
        let mut rows: Vec<_> = self
            .clusters
            .iter()
            .filter_map(|row| {
                let context = row.info.name.as_str();
                let points = if query.is_empty() {
                    0
                } else {
                    matcher
                        .points(context)
                        .max(matcher.points(&names.of(context)))?
                };
                Some((!pins.contains(context), std::cmp::Reverse(points), row))
            })
            .collect();
        // Stable ties retain kubeconfig order.
        rows.sort_by_key(|(unpinned, score, _)| (*unpinned, *score));
        rows.into_iter().map(|(_, _, row)| row).collect()
    }

    /// `cluster`'s state, as the core's cluster store says it.
    pub fn coverage(&self, cluster: &ClusterSummary) -> Coverage {
        let name = cluster.info.name.as_str();
        #[cfg(test)]
        if let Some(presence) = self.presence_for_test.get(name) {
            return presence.clone();
        }
        #[cfg(test)]
        if self.fed_for_test {
            return self.stand_in_presence(cluster);
        }
        // The store can be ahead of this model's list after a reload: a newer slot's state is
        // still this cluster's, and the list catches up.
        self.core
            .cluster_presence(name)
            .filter(|(generation, _)| *generation >= cluster.generation)
            .map_or(Coverage::NotWatched, |(_, presence)| presence)
    }

    /// The state of the cluster named `cluster`, as the core's store says it.
    pub fn coverage_of(&self, cluster: &str) -> Coverage {
        self.clusters
            .iter()
            .find(|summary| summary.info.name == cluster)
            .map_or(Coverage::NotWatched, |summary| self.coverage(summary))
    }

    /// The selected cluster's state, if one is selected.
    pub fn active_coverage(&self) -> Option<Coverage> {
        self.active_cluster().map(|cluster| self.coverage(cluster))
    }

    /// Sets `cluster`'s state as the core's store would, for tests.
    #[cfg(test)]
    pub fn set_presence_for_test(&mut self, cluster: &str, presence: Coverage) {
        self.presence_for_test.insert(cluster.to_owned(), presence);
    }

    /// Gives `cluster` a first read as the core's feed would: a checked snapshot of its current
    /// generation, for tests.
    #[cfg(test)]
    pub(in crate::ui) fn publish_first_read_for_test(&mut self, cluster: &str) {
        use flint_core::telemetry::Availability;
        let Some(generation) = self
            .clusters
            .iter()
            .find(|c| c.info.name == cluster)
            .map(|c| c.generation)
        else {
            return;
        };
        let mut feed =
            ClusterTelemetry::for_tests(Availability::Checked, Default::default(), false);
        // The stand-in starts as a feed that has checked no kind yet.
        Arc::make_mut(&mut feed.snapshot).unchecked.clear();
        feed.generation = generation;
        self.feed_for_test.insert(cluster.to_owned(), feed);
    }

    pub(super) fn first_read_due(&self) -> bool {
        self.first_reads.borrow_mut().due(Instant::now())
    }

    /// Home, set members and the sidebar share a deadline for the same run of a feed.
    pub(super) fn card_block(
        &self,
        cluster: &ClusterSummary,
        coverage: &Coverage,
        telemetry: Option<&ClusterTelemetry>,
        blocked: Option<CardState>,
    ) -> Option<CardState> {
        if let Some(state) = blocked {
            if matches!(state, CardState::Paused(_)) || !coverage.watching() {
                self.first_reads.borrow_mut().0.remove(&cluster.info.name);
            }
            return Some(state);
        }
        self.read_phase(cluster, coverage, telemetry)
            .timeout_state()
    }

    fn read_phase(
        &self,
        cluster: &ClusterSummary,
        coverage: &Coverage,
        telemetry: Option<&ClusterTelemetry>,
    ) -> ReadPhase {
        self.first_reads
            .borrow_mut()
            .observe(cluster, coverage, telemetry, Instant::now())
    }

    pub fn sidebar_status(&self, cluster: &ClusterSummary) -> SidebarStatus {
        let coverage = self.coverage(cluster);
        let (phase, problems) = self.sidebar_read(cluster, &coverage);
        SidebarStatus {
            details: cluster_details(self, cluster, &coverage, phase, problems),
            muted: Alerting::at(self, cluster, &coverage, phase).marked(self),
            phase,
            coverage,
            problems,
            pinned: self.is_pinned(&cluster.info.name),
        }
    }

    fn sidebar_read(
        &self,
        cluster: &ClusterSummary,
        coverage: &Coverage,
    ) -> (ReadPhase, Option<ProblemBadge>) {
        let feed = self.current_feed(cluster, coverage);
        let phase = self.phase_with(cluster, coverage, feed.as_ref());
        // A row that says "unavailable" carries no badge from the feed that stopped.
        let problems = (phase != ReadPhase::TimedOut)
            .then_some(())
            .and(feed.as_ref())
            .and_then(|feed| self.counts_for(cluster, feed))
            .and_then(ProblemBadge::from_counts)
            // Loading is not failing: no "partial" until every kind has answered or failed.
            .filter(|badge| !(badge.partial_only() && feed.as_ref().is_some_and(still_loading)));
        (phase, problems)
    }

    fn phase_with(
        &self,
        cluster: &ClusterSummary,
        coverage: &Coverage,
        feed: Option<&ClusterTelemetry>,
    ) -> ReadPhase {
        match coverage {
            Coverage::Idle | Coverage::NotWatched | Coverage::OffThisSession => {
                self.first_reads.borrow_mut().0.remove(&cluster.info.name);
                ReadPhase::Current
            }
            _ => coverage.display_phase(self.read_phase(cluster, coverage, feed)),
        }
    }

    /// How far `cluster`'s feed has read it, as its sidebar row says.
    pub(super) fn phase_of(&self, cluster: &ClusterSummary, coverage: &Coverage) -> ReadPhase {
        let feed = self.current_feed(cluster, coverage);
        self.phase_with(cluster, coverage, feed.as_ref())
    }

    /// Keep the name separate so status changes never affect matching or recency.
    pub(super) fn picker_detail(&self, cluster: &ClusterSummary, show_context: bool) -> String {
        let coverage = self.coverage(cluster);
        let loading = self
            .current_feed(cluster, &coverage)
            .is_some_and(|feed| still_loading(&feed));
        let health = match self.problem_counts(cluster, &coverage, true) {
            Some(counts) if counts.critical > 0 => "Critical",
            Some(counts) if counts.warning > 0 => "Warning",
            Some(counts) if counts.incomplete && loading => "Loading",
            Some(counts) if counts.incomplete => "Partial",
            Some(_) => "Healthy",
            None if coverage.watching() => "Unknown",
            None => coverage.label(),
        };
        let mut parts = vec![health];
        if let Some(view) = self.keep_watching(&cluster.info.name)
            && view.status == KeepWatching::Watching
            && view.session != Some(false)
        {
            parts.push("Keep Watching");
        }
        if self.protection(cluster) == Protection::Protected {
            parts.push("Protected");
        }
        if show_context {
            parts.push(&cluster.info.name);
        }
        parts.join(" · ")
    }

    /// `cluster`'s problem counts, zero counts and their incomplete flag included. `None`
    /// while nothing reads it, or its feed has not checked it. `current_only`: also `None` for
    /// values an earlier feed read, carried over until the feed serving it now reads it.
    pub(super) fn problem_counts(
        &self,
        cluster: &ClusterSummary,
        coverage: &Coverage,
        current_only: bool,
    ) -> Option<flint_core::problem_objects::SeverityCounts> {
        let feed = self
            .current_feed(cluster, coverage)
            .filter(|feed| !(current_only && feed.carried))?;
        self.counts_for(cluster, &feed)
    }

    fn current_feed(
        &self,
        cluster: &ClusterSummary,
        coverage: &Coverage,
    ) -> Option<ClusterTelemetry> {
        if !coverage.watching() {
            return None;
        }
        #[cfg(test)]
        if let Some(feed) = self.feed_for_test.get(&cluster.info.name) {
            return Some(feed.clone());
        }
        self.core
            .cluster_status(&cluster.info.name)
            .filter(|status| status.generation == cluster.generation)?
            .telemetry
    }

    /// The feed of the cluster called `cluster`, whichever slot it is of.
    pub(in crate::ui) fn feed_of(&self, cluster: &str) -> Option<ClusterTelemetry> {
        #[cfg(test)]
        if let Some(feed) = self.feed_for_test.get(cluster) {
            return Some(feed.clone());
        }
        self.core.telemetry(cluster)
    }

    fn counts_for(
        &self,
        cluster: &ClusterSummary,
        feed: &ClusterTelemetry,
    ) -> Option<flint_core::problem_objects::SeverityCounts> {
        let mut cache = self.problem_counts.borrow_mut();
        if let Some((seen, counts)) = cache.get(&cluster.info.name)
            && Arc::ptr_eq(seen, &feed.snapshot)
        {
            return *counts;
        }
        let counts = feed.snapshot.problem_badge();
        cache.insert(
            cluster.info.name.clone(),
            (Arc::clone(&feed.snapshot), counts),
        );
        counts
    }

    /// Sets the name shown for `cluster` (`None` removes it). Written to `settings.toml`; the
    /// change comes back as a settings event.
    pub fn set_cluster_name(&mut self, cluster: ClusterId, name: Option<String>) {
        self.send(Command::SetClusterName { cluster, name });
    }

    /// The colour tag of `cluster`, at the server it points at now.
    pub fn cluster_tag(&self, cluster: &ClusterSummary) -> Option<ClusterTag> {
        self.settings
            .cluster_tag(&cluster.info.name, cluster.info.server.as_deref())
    }

    /// Sets the colour tag of `cluster` at `server` (`None` removes it). The core writes
    /// `settings.toml`; the change comes back as a settings event.
    pub fn set_cluster_tag(&mut self, cluster: ClusterId, server: String, tag: Option<ClusterTag>) {
        self.send(Command::SetClusterTag {
            cluster,
            server,
            tag,
        });
    }

    /// Sets the appearance. Written to `settings.toml`; the change comes back as a settings
    /// event, and the window follows it.
    pub fn set_appearance(&mut self, appearance: Appearance) {
        // Not `send`: changing the theme is not an answer to the last error (a removed cluster,
        // a failed write), so its notice stays.
        self.core.send(Command::SetAppearance(appearance));
    }

    /// Sets the base text size in pixels. Written to `settings.toml`; the change comes back as a
    /// settings event.
    pub fn set_text_size(&mut self, size: u32) {
        // Not `send`, as for the appearance: a text size is no answer to the last error.
        self.core.send(Command::SetTextSize(size));
    }

    /// Turns desktop notifications on or off. Written to `settings.toml`; the change comes back
    /// as a settings event.
    pub fn set_desktop_notifications(&mut self, enabled: bool) {
        self.send(Command::SetDesktopNotifications(enabled));
    }

    /// Sets whether `cluster` at `server` posts desktop alerts (`None` follows the global
    /// setting). Written to `settings.toml`; the change comes back as a settings event.
    pub fn set_cluster_alerts(
        &mut self,
        cluster: ClusterId,
        server: String,
        enabled: Option<bool>,
    ) {
        self.send(Command::SetClusterAlerts {
            cluster,
            server,
            enabled,
        });
    }

    /// Sets one threshold, for all clusters or one context at one server (`None` clears it).
    /// Written to `settings.toml`; the change comes back as a settings event.
    pub fn set_threshold(
        &mut self,
        cluster: Option<flint_core::settings::ClusterPin>,
        metric: flint_core::thresholds::ThresholdMetric,
        value: Option<u32>,
    ) {
        self.send(Command::SetThreshold {
            cluster,
            metric,
            value,
        });
    }

    /// Tells the core which namespaces the user filters `cluster` on, for kinds the user may not
    /// list in all namespaces.
    pub fn set_namespace_filter(&mut self, cluster: ClusterId, namespaces: Vec<String>) {
        self.core.send(Command::SetNamespaceFilter {
            cluster,
            namespaces,
        });
    }

    pub fn core(&self) -> &CoreHandle {
        &self.core
    }

    pub fn active_cluster(&self) -> Option<&ClusterSummary> {
        let active = self.active.as_deref()?;
        self.clusters.iter().find(|c| c.info.name == active)
    }

    /// Whether Flint may change `cluster` now (ADR-0015). The core keeps the same check for
    /// every action that changes a cluster; this one is for showing it.
    pub fn protection(&self, cluster: &ClusterSummary) -> Protection {
        let without_its_trust = self
            .stopping_trust
            .contains_key(&cluster.info.name)
            .then(|| {
                let mut settings = (*self.settings).clone();
                settings
                    .trusted_clusters
                    .retain(|pin| pin.context != cluster.info.name);
                settings
            });
        flint_core::protection::protection(
            without_its_trust.as_ref().unwrap_or(&self.settings),
            self.core.unlocks(),
            &cluster.info.name,
            cluster.info.server.as_deref(),
            cluster.info.proxy_url.as_deref(),
        )
    }

    /// Whether the core refuses writes on `cluster`'s definition now. The core's published state
    /// answers first, so this is never behind the gate; the summary only keeps it paused longer.
    pub fn writes_paused(&self, cluster: &ClusterSummary) -> bool {
        cluster.provisional
            || self
                .core
                .definition_holds()
                .writes_paused(&cluster.info.name)
    }

    /// Whether the core starts nothing new on `cluster` now: no connection, log stream or shell.
    pub fn sessions_paused(&self, cluster: &ClusterSummary) -> bool {
        cluster.paused
            || self
                .core
                .definition_holds()
                .sessions_paused(&cluster.info.name)
    }

    /// [`ClustersModel::protection`] of the context named `cluster`; protected if there is none.
    pub fn protection_of(&self, cluster: &str) -> Protection {
        self.clusters
            .iter()
            .find(|c| c.info.name == cluster)
            .map_or(Protection::Protected, |c| self.protection(c))
    }

    pub fn trust(&self, cluster: &ClusterSummary) -> TrustState {
        self.settings
            .trust(&cluster.info.name, cluster.info.grant_server().as_deref())
    }

    /// Unlocks `cluster` at `server`, the URL the user confirmed, until Flint quits or Lock
    /// Again. It takes effect at once, in the core too.
    pub fn unlock(&mut self, cluster: &str, server: &str, cx: &mut Context<Self>) {
        self.core.unlock(cluster, server);
        cx.notify();
    }

    /// Locks `cluster` again (Lock Again).
    pub fn lock(&mut self, cluster: &str, cx: &mut Context<Self>) {
        self.core.lock(cluster);
        cx.notify();
    }

    /// Trusts `cluster` at `server`, the URL the user confirmed. Written to `settings.toml`;
    /// the change comes back as a settings event.
    pub fn trust_cluster(&mut self, cluster: ClusterId, server: String) {
        self.last_error = None;
        self.stopping_trust.remove(&cluster);
        self.core.trust(&cluster, &server);
    }

    /// Stops trusting `cluster` (or removes a stale trust), and locks it: the user wants it
    /// protected, even if it was also unlocked for this session. It is protected from this
    /// moment, in the core's gate too, before `settings.toml` is written.
    pub fn untrust_cluster(&mut self, cluster: ClusterId, cx: &mut Context<Self>) {
        self.last_error = None;
        let request = self.core.untrust(&cluster);
        self.stopping_trust.insert(cluster, request);
        cx.notify();
    }
}

/// A cluster's discovery, as the last `DiscoveryChanged` event left it.
#[derive(Debug, Clone, Default)]
pub struct Discovered {
    pub discovery: Option<Arc<ClusterDiscovery>>,
    pub error: Option<String>,
    /// The generation of the slot it is for ([`ClusterSummary::generation`]).
    pub generation: u64,
}

/// Keeps the discovery of each cluster's current slot only: a context that left kubeconfig, or
/// started over in the core (a new generation: re-pointed, changed, back after being removed),
/// loses what was discovered of its old slot. Generations, not a comparison with the list
/// before, so it holds however many lists the model skipped (#255). Discovery that came ahead of
/// its list is used once the list has its slot.
fn forget_stale(
    discovery: &mut HashMap<ClusterId, Discovered>,
    ahead: &mut HashMap<ClusterId, Discovered>,
    now: &[ClusterSummary],
) {
    let generation = |id: &str| now.iter().find(|c| c.info.name == id).map(|c| c.generation);
    discovery.retain(|id, d| generation(id) == Some(d.generation));
    ahead.retain(|id, d| generation(id).is_some_and(|g| d.generation >= g));
    let caught_up: Vec<ClusterId> = ahead
        .iter()
        .filter(|(id, d)| generation(id) == Some(d.generation))
        .map(|(id, _)| id.clone())
        .collect();
    for id in caught_up {
        if let Some(d) = ahead.remove(&id) {
            discovery.insert(id, d);
        }
    }
}

/// Replaces the cluster list with `now`, keeping only the discovery of its slots
/// ([`forget_stale`]).
fn replace_clusters(
    discovery: &mut HashMap<ClusterId, Discovered>,
    ahead: &mut HashMap<ClusterId, Discovered>,
    clusters: &mut Vec<ClusterSummary>,
    now: &[ClusterSummary],
) {
    forget_stale(discovery, ahead, now);
    *clusters = now.to_vec();
}

/// The cluster `FLINT_CLUSTER` selects: the context with exactly that name, or none.
pub fn startup_cluster(requested: &str, clusters: &[ClusterSummary]) -> Option<ClusterId> {
    clusters
        .iter()
        .find(|c| c.info.name == requested)
        .map(|c| c.info.name.clone())
}

/// A cluster's state, as the core's cluster store says it ([`ClustersModel::coverage`]). The
/// sidebar, Home and the cluster's own screens read it and work out none of their own.
pub type Coverage = flint_core::cluster_status::Presence;

impl SidebarStatus {
    pub fn marker(&self, theme: &Theme) -> Div {
        self.coverage.marker(theme, self.phase)
    }
}

pub struct SidebarStatus {
    pub phase: ReadPhase,
    pub coverage: Coverage,
    pub problems: Option<ProblemBadge>,
    pub pinned: bool,
    /// Its own setting turns its alerts off while alerts are on in general.
    pub muted: bool,
    pub details: String,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ProblemBadge {
    pub critical: usize,
    pub warning: usize,
    /// Some checks could not run, so there may be more than the count.
    pub incomplete: bool,
}

pub(super) fn problem_count_label(count: usize) -> String {
    let noun = if count == 1 { "problem" } else { "problems" };
    format!("{count} {noun}")
}

/// What a row says when nothing was found and not everything was checked.
pub(super) const PARTLY_CHECKED: &str =
    "Some checks couldn't run, so there may be problems Flint cannot see";

/// Cluster and kind counts share a pill. Totals and unknown counts stay plain.
pub(super) fn problem_pill(
    id: String,
    text: String,
    label: String,
    tooltip: String,
    color: Hsla,
) -> impl IntoElement + Styled {
    div()
        .id(SharedString::from(id))
        .aria_label(label)
        .flex_none()
        .text_xs()
        .font_features(super::list::tabular_figures())
        .px_1()
        .rounded_sm()
        .bg(color.opacity(0.14))
        .text_color(color)
        .child(text)
        .tooltip(move |window, cx| Tooltip::new(tooltip.clone()).build(window, cx))
        .test_support()
}

impl ProblemBadge {
    pub fn element(self, name: &str, theme: &Theme) -> impl IntoElement + Styled + use<> {
        problem_pill(
            format!("cluster-problems-{name}"),
            self.pill_text(),
            self.label(),
            self.tooltip(),
            self.color(theme),
        )
    }

    pub(super) fn from_counts(badge: flint_core::problem_objects::SeverityCounts) -> Option<Self> {
        let counts = Self {
            critical: badge.critical as usize,
            warning: badge.warning as usize,
            incomplete: badge.incomplete,
        };
        (counts.count() > 0 || counts.incomplete).then_some(counts)
    }

    /// Nothing was found and not everything was checked, so it is not known to be healthy.
    pub fn partial_only(self) -> bool {
        self.count() == 0 && self.incomplete
    }

    pub fn count(self) -> usize {
        self.critical + self.warning
    }

    /// What the sidebar's pill reads: [`Self::text`], or "partial" for none found.
    pub fn pill_text(self) -> String {
        if self.partial_only() {
            "partial".to_owned()
        } else {
            self.text()
        }
    }

    /// The count, marked "+" when some checks could not run.
    pub fn text(self) -> String {
        let marker = if self.incomplete { "+" } else { "" };
        format!("{}{marker}", self.count())
    }

    pub fn tooltip(self) -> String {
        if self.partial_only() {
            return PARTLY_CHECKED.to_owned();
        }
        let mut tip = problem_count_label(self.count());
        if self.incomplete {
            tip.push_str(", some checks couldn't run");
        }
        tip
    }

    pub fn label(self) -> String {
        if self.partial_only() {
            return PARTLY_CHECKED.to_owned();
        }
        let incomplete = if self.incomplete {
            ", some checks couldn't run"
        } else {
            ""
        };
        format!("{}{incomplete}", self.counted())
    }

    /// Its lines in the row's tooltip.
    pub fn details(self) -> String {
        if self.partial_only() {
            return PARTLY_CHECKED.to_owned();
        }
        let incomplete = if self.incomplete {
            "\nSome checks couldn't run, so there may be more"
        } else {
            ""
        };
        format!("{}{incomplete}", self.counted())
    }

    fn counted(self) -> String {
        format!(
            "{}, {} critical",
            problem_count_label(self.count()),
            self.critical
        )
    }

    pub(super) fn color(self, theme: &Theme) -> Hsla {
        // Muted, not amber: an RBAC-limited cluster stays this way.
        if self.partial_only() {
            return theme.muted_foreground;
        }
        let severity = if self.critical > 0 {
            ProblemSeverity::Critical
        } else {
            ProblemSeverity::Warning
        };
        super::theme::severity_color(Some(severity), theme)
    }
}

/// The sidebar's count: [`TelemetrySnapshot::problem_badge`], shown when it finds one or when
/// some checks could not run.
///
/// [`TelemetrySnapshot::problem_badge`]: flint_core::telemetry::TelemetrySnapshot::problem_badge
#[cfg(test)]
pub fn sidebar_problem_counts(
    snapshot: &flint_core::telemetry::TelemetrySnapshot,
) -> Option<ProblemBadge> {
    snapshot.problem_badge().and_then(ProblemBadge::from_counts)
}

/// One slow breath of the reconnecting dot. The app has no reduced-motion setting to follow, so
/// the pulse stays slow and shallow: at its dimmest the dot still has 3:1 contrast (UP-32).
const PULSE_PERIOD: Duration = Duration::from_millis(2400);
const PULSE_MIN_OPACITY: f32 = 0.85;

/// The shape of a cluster's presence marker. Shape carries the state without colour.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DotShape {
    Filled,
    Ring,
    Bars,
    Square,
    Dash,
}

/// Whether `feed` is still loading and nothing has failed yet, an External Secrets target
/// included.
fn still_loading(feed: &ClusterTelemetry) -> bool {
    let snapshot = &feed.snapshot;
    let kinds = || {
        snapshot
            .kinds
            .iter()
            .filter(|(kind, _)| *kind != WatchedKind::ReplicaSets)
    };
    kinds().any(|(_, check)| *check == KindCheck::Starting)
        && kinds().all(|(kind, check)| *check == KindCheck::Starting || check.known(*kind))
        && snapshot.unverified.is_empty()
}

/// What a cluster says that is read while its watch waits to be confirmed on another server or
/// proxy ([`watch_moved`]): connected, and not watched.
pub(super) fn moved_word(
    coverage: &Coverage,
    view: Option<&KeepWatchView>,
) -> Option<&'static str> {
    (coverage.watching() && view.is_some_and(watch_moved))
        .then_some("connected · watch not confirmed")
}

/// Whether `view`'s cluster is kept watched in the background now.
pub(super) fn kept_watching(view: Option<&KeepWatchView>) -> bool {
    view.is_some_and(|view| view.status == KeepWatching::Watching && view.session != Some(false))
}

/// The words for a cluster's state, in lower case. The sidebar's chip, badge and tooltip, Home
/// and the set bar all take them from here, so no two places differ. Only a cluster `kept`
/// watching is said to be watched: one that is only read, as the selected cluster or a set's
/// member, is "connected". `unread` is what a feed with no current values says instead
/// ("starting", "unavailable"). `session` is the choice for this session, if one is set.
pub(super) fn state_words(
    coverage: &Coverage,
    kept: bool,
    session: Option<bool>,
    unread: Option<&str>,
) -> String {
    let word = match (unread, coverage) {
        (Some(word), _) => word.to_owned(),
        (None, Coverage::Watching { .. }) if !kept => "connected".to_owned(),
        (None, Coverage::Reconnecting { .. }) if kept => "watching · reconnecting…".to_owned(),
        (None, Coverage::Reconnecting { .. }) => "reconnecting…".to_owned(),
        _ => coverage.word().to_owned(),
    };
    let fed = matches!(
        coverage,
        Coverage::Watching { .. } | Coverage::Reconnecting { .. }
    );
    // "off · this session" says it already. A session that turned watching off did not choose
    // the state of a cluster read anyway, and neither did one that keeps nothing watched.
    if matches!(coverage, Coverage::OffThisSession) || session == Some(false) || (fed && !kept) {
        word
    } else {
        super::keep_watching::for_session(&word, session)
    }
}

/// How a cluster's state is shown: its words, its dot and its name in the automation state. A
/// table of the store's states, deciding none.
pub trait CoverageView {
    /// Keep connection details until a feed is up or its first read times out.
    fn display_phase(&self, phase: ReadPhase) -> ReadPhase;
    fn label(&self) -> &'static str;
    /// [`Self::label`] in a sentence's case, as Home's cards and rows say it.
    fn word(&self) -> &'static str;
    /// A background choice may outlive its connection or be superseded by an active watch.
    /// `unread` as in [`state_words`].
    fn keep_badge(&self, view: &KeepWatchView, unread: Option<&str>) -> Option<String>;
    /// The sidebar row's chip for a cluster with no keep-watching badge: what its connection is
    /// doing, and whether that is said in amber. `None` leaves the chip's slot empty, at the
    /// same height, so a row never changes height as its cluster connects.
    fn state_chip(&self) -> Option<(String, bool)>;
    fn dot(&self, theme: &Theme) -> (Hsla, DotShape);
    fn read_dot(&self, theme: &Theme, phase: ReadPhase) -> (Hsla, DotShape) {
        match phase {
            ReadPhase::Starting => (theme.muted_foreground, DotShape::Ring),
            ReadPhase::Unavailable | ReadPhase::TimedOut => (theme.warning, DotShape::Square),
            ReadPhase::Current => self.dot(theme),
        }
    }
    /// The row's marker, in the footprint of a dot, so rows do not shift between states.
    fn marker(&self, theme: &Theme, phase: ReadPhase) -> Div;
    fn pulses(&self) -> bool;
    /// Its name in the automation state.
    #[cfg(any(test, feature = "automation"))]
    fn name(&self) -> &'static str;
}

impl CoverageView for Coverage {
    fn display_phase(&self, phase: ReadPhase) -> ReadPhase {
        if self.watching() || (matches!(self, Self::Connecting { .. }) && phase.warning()) {
            phase
        } else {
            ReadPhase::Current
        }
    }

    fn word(&self) -> &'static str {
        match self {
            Self::Watching { .. } | Self::Reconnecting { .. } => "watching",
            Self::Unreachable { .. } => "can't reach",
            Self::WaitingTurn => "waiting to connect",
            Self::Connecting { .. } => "connecting…",
            Self::OffThisSession => "off · this session",
            Self::NeedsSignIn { .. } => "sign-in needed",
            Self::Paused { .. } => "paused",
            Self::NotWatched | Self::Idle => "not watched",
            Self::Failed(why) => connection_failure::word(why.kind()),
        }
    }

    fn label(&self) -> &'static str {
        match self {
            Self::Watching { .. } | Self::Reconnecting { .. } => "Watching",
            Self::Unreachable { .. } => "Can't reach",
            Self::WaitingTurn => "Waiting to connect",
            Self::Connecting { .. } => "Connecting…",
            Self::OffThisSession => "Off · this session",
            Self::NeedsSignIn { .. } => "Sign-in needed",
            Self::Paused { .. } => "Paused",
            Self::NotWatched | Self::Idle => "Not watched",
            Self::Failed(why) => connection_failure::label(why.kind()),
        }
    }

    fn state_chip(&self) -> Option<(String, bool)> {
        let amber = match self {
            Self::Connecting { .. }
            | Self::Reconnecting { .. }
            | Self::Unreachable { .. }
            | Self::NeedsSignIn { .. }
            | Self::Failed(_) => true,
            Self::WaitingTurn
            | Self::Watching { .. }
            | Self::Paused { .. }
            | Self::OffThisSession => false,
            Self::NotWatched | Self::Idle => return None,
        };
        let mut words = state_words(self, false, None, None);
        if matches!(self, Self::Unreachable { .. }) {
            words.push_str(" · retrying");
        }
        Some((words, amber))
    }

    fn keep_badge(&self, view: &KeepWatchView, unread: Option<&str>) -> Option<String> {
        let kept = kept_watching(Some(view));
        let shown = match self {
            // Kept watching, also while nothing reads it yet: the badge says what it does.
            Self::Unreachable { .. }
            | Self::WaitingTurn
            | Self::Watching { .. }
            | Self::Reconnecting { .. } => kept,
            Self::NeedsSignIn { .. } => matches!(
                view.status,
                KeepWatching::NeedsConfirming | KeepWatching::SignInNeeded
            ),
            Self::Paused { .. } | Self::OffThisSession => {
                super::keep_watching::session_badge(view).is_some()
            }
            Self::Connecting { .. } | Self::NotWatched | Self::Idle | Self::Failed(_) => false,
        };
        shown.then(|| state_words(self, kept, view.session, unread))
    }

    fn dot(&self, theme: &Theme) -> (Hsla, DotShape) {
        match self {
            Self::Watching { .. } => (theme.success, DotShape::Filled),
            Self::Connecting { .. } | Self::Reconnecting { .. } | Self::WaitingTurn => {
                (theme.warning, DotShape::Filled)
            }
            Self::Unreachable { .. } => (theme.warning, DotShape::Square),
            Self::NeedsSignIn { .. } => (theme.warning, DotShape::Ring),
            Self::Paused { .. } => (theme.muted_foreground, DotShape::Bars),
            Self::OffThisSession | Self::NotWatched | Self::Idle => {
                (theme.muted_foreground, DotShape::Dash)
            }
            // Nothing failed: it needs a person, as a sign-in does.
            Self::Failed(why) if why.waits_for_connect() => (theme.warning, DotShape::Ring),
            Self::Failed(_) => (theme.danger, DotShape::Square),
        }
    }

    fn marker(&self, theme: &Theme, phase: ReadPhase) -> Div {
        let (color, shape) = self.read_dot(theme, phase);
        match shape {
            DotShape::Filled if self.pulses() => div().size_2().child(
                super::theme::status_dot(color, true)
                    .size_2()
                    .with_animation(
                        "reconnecting-pulse",
                        Animation::new(PULSE_PERIOD)
                            .repeat()
                            .with_easing(pulsating_between(PULSE_MIN_OPACITY, 1.)),
                        |dot, opacity| dot.opacity(opacity),
                    ),
            ),
            DotShape::Filled => super::theme::status_dot(color, true).size_2(),
            DotShape::Ring => super::theme::status_dot(color, false).size_2(),
            DotShape::Square => div().size_2().bg(color),
            DotShape::Bars => div()
                .size_2()
                .flex()
                .justify_between()
                .child(div().w(px(2.)).h_full().bg(color))
                .child(div().w(px(2.)).h_full().bg(color)),
            DotShape::Dash => div()
                .size_2()
                .flex()
                .items_center()
                .justify_center()
                .child(div().w_2().h(px(2.)).rounded_full().bg(color)),
        }
    }

    fn pulses(&self) -> bool {
        matches!(
            self,
            Self::Connecting { .. } | Self::Reconnecting { .. } | Self::WaitingTurn
        )
    }

    #[cfg(any(test, feature = "automation"))]
    fn name(&self) -> &'static str {
        match self {
            Self::Connecting { .. } => "connecting",
            Self::OffThisSession => "off",
            Self::Watching { .. } => "live",
            Self::Unreachable { .. } => "unreachable",
            Self::WaitingTurn => "waiting_turn",
            Self::Reconnecting { .. } => "reconnecting",
            Self::NeedsSignIn { .. } => "needs_sign_in",
            Self::Paused { .. } => "paused",
            Self::Failed(_) => "failed",
            Self::Idle => "idle",
            Self::NotWatched => "not_connected",
        }
    }
}

/// The row's status while reconnecting. A watch error can carry the server's own message, so
/// only its safe summary is shown.
fn reconnecting_text(error: &str) -> String {
    format!(
        "Reconnecting: {}",
        flint_core::redact::safe_error_summary(error)
    )
}

/// A cluster row's accessible description, including the full kubeconfig path.
fn cluster_details(
    model: &ClustersModel,
    cluster: &ClusterSummary,
    coverage: &Coverage,
    phase: ReadPhase,
    problems: Option<ProblemBadge>,
) -> String {
    let details = cluster_details_without_source(model, cluster, coverage, phase, problems);
    format!("{details}\nfrom {}", cluster.info.source.display())
}

fn cluster_details_without_source(
    model: &ClustersModel,
    cluster: &ClusterSummary,
    coverage: &Coverage,
    phase: ReadPhase,
    problems: Option<ProblemBadge>,
) -> String {
    let name = &cluster.info.name;
    // The connection's own details (its server's version), beside the state the store names.
    let state = match (coverage, &cluster.state) {
        (Coverage::Reconnecting { error }, _) => reconnecting_text(error),
        (Coverage::Failed(why), _) => connection_failure::line(why),
        (_, ConnectionState::Connected(v)) => format!("Connected, Kubernetes {}", v.git_version),
        (_, other) => state_label(other).to_owned(),
    };
    let wait = model
        .waiting_phrase(cluster, coverage)
        .map_or_else(String::new, |phrase| {
            format!(
                "\n{}",
                super::connection_progress::sign_in_wait_text(&phrase)
            )
        });
    let problems = problems.map_or_else(String::new, |badge| format!("\n{}", badge.details()));
    let pin = if model.is_pinned(name) {
        "\nPinned"
    } else {
        ""
    };
    let state = match coverage {
        _ if phase != ReadPhase::Current => format!(
            "{state}\n{}{wait}{problems}{pin}",
            if phase == ReadPhase::Starting {
                "Starting"
            } else {
                "Unavailable"
            }
        ),
        Coverage::Connecting { .. } => format!("{}{wait}{problems}{pin}", coverage.label()),
        // Its title says it already.
        Coverage::Failed(_) => format!("{state}{wait}{problems}{pin}"),
        _ => {
            // As the row's chip or badge says it; not repeated under "Connected, Kubernetes …".
            let view = model.keep_watching(name);
            let kept = kept_watching(view);
            let words = state_words(coverage, kept, None, moved_word(coverage, view));
            let words = if words == "connected" && state.starts_with("Connected") {
                String::new()
            } else {
                format!("\n{}", super::palette::capitalized(&words))
            };
            format!("{state}{words}{wait}{problems}{pin}")
        }
    };
    let alerts = match Alerting::at(model, cluster, coverage, phase) {
        Alerting::NotWatched => String::new(),
        alerts => format!("\nAlerts {}", alerts.words()),
    };
    let tag_line = model
        .cluster_tag(cluster)
        .map_or_else(String::new, |t| format!("\n{}", cluster_tag::tag_text(t)));
    let route = route_text(&cluster.info).map_or_else(String::new, |route| format!("\n{route}"));
    format!(
        "{name}\n{}\n{state}{alerts}\n{}{route}{tag_line}",
        server_text(cluster.info.server.as_deref()),
        if model.writes_paused(cluster) {
            WRITES_PAUSED_TIP.to_owned()
        } else {
            protection_text(
                model.protection(cluster),
                &model.trust(cluster),
                cluster.info.server.as_deref(),
            )
        }
    )
}

/// A cluster row's tooltip. It stays open while the row's state changes, so it follows the
/// model and the watch states rather than keeping the text it opened with.
pub fn cluster_tooltip(
    cluster: ClusterId,
    model: &Entity<ClustersModel>,
    nav: &Entity<NavPanel>,
    cx: &mut App,
) -> AnyView {
    following_tooltip(cluster, model, nav, |cx| cx.notify(), cx).into()
}

/// Builds the tooltip view, calling `on_change` when the model or the watch states change. The
/// view owns both subscriptions, so dismissing it unregisters them at once.
fn following_tooltip(
    cluster: ClusterId,
    model: &Entity<ClustersModel>,
    nav: &Entity<NavPanel>,
    on_change: impl Fn(&mut Context<Tooltip>) + Clone + 'static,
    cx: &mut App,
) -> Entity<Tooltip> {
    cx.new(|cx: &mut Context<Tooltip>| {
        let on_model_change = on_change.clone();
        let subscriptions = [
            cx.observe(model, move |_, _, cx| on_model_change(cx)),
            cx.observe(nav, move |_, _, cx| on_change(cx)),
        ];
        let (model, nav) = (model.downgrade(), nav.downgrade());
        let home = std::env::home_dir();
        cap_width(Tooltip::element(move |_, cx| {
            // Moved into the content, which the view owns and drops with itself.
            let _owned = &subscriptions;
            let (label, text) = model
                .upgrade()
                .zip(nav.upgrade())
                .and_then(|(model, nav)| {
                    let model = model.read(cx);
                    let row = model.clusters.iter().find(|c| c.info.name == cluster)?;
                    // Read again as the watches change: the store says when they lost the server.
                    let _ = nav.read(cx);
                    let coverage = model.coverage(row);
                    let (phase, problems) = model.sidebar_read(row, &coverage);
                    let details =
                        cluster_details_without_source(model, row, &coverage, phase, problems);
                    let source = &row.info.source;
                    Some((
                        format!("{details}\nfrom {}", source.display()),
                        format!("{details}\nfrom {}", shorten_path(source, home.as_deref())),
                    ))
                })
                .unwrap_or_default();
            let text = SharedString::from(text);
            div()
                .id("cluster-tooltip")
                .aria_label(label)
                .child(text.clone().test_text(text))
                .test_support()
        }))
    })
}

/// A connection state's name in the automation state: `disconnected`, `connecting`,
/// `connected`, `failed` or `waiting`. The e2e tests read these words.
#[cfg(any(test, feature = "automation"))]
pub fn state_name(state: &ConnectionState) -> &'static str {
    match state {
        ConnectionState::Disconnected => "disconnected",
        ConnectionState::Connecting => "connecting",
        ConnectionState::Connected(_) => "connected",
        ConnectionState::Failed(_) => "failed",
        ConnectionState::AwaitingConfirmation => "waiting",
    }
}

/// Whether no connection is coming on its own for now, so the views of one have nothing to show.
/// Whether the selected cluster's connection stopped, as the store says: it failed, or a
/// kubeconfig file that may define it can't be read. Its views then say why instead of loading.
pub fn connection_stopped(coverage: &Coverage) -> bool {
    matches!(
        coverage,
        Coverage::Failed(_) | Coverage::Paused { connected: false }
    )
}

/// A short label for a connection state.
pub fn state_label(state: &ConnectionState) -> &'static str {
    match state {
        ConnectionState::Disconnected => "Not connected",
        ConnectionState::Connecting => "Connecting",
        ConnectionState::Connected(_) => "Connected",
        ConnectionState::Failed(_) => "Connection failed",
        ConnectionState::AwaitingConfirmation => "Waiting for kubeconfig to be confirmed",
    }
}

#[cfg(test)]
mod tests {
    // Not `super::*`: that brings in `gpui_kit::test`, which shadows the std `#[test]`.
    use super::{
        Coverage, CoverageView as _, Discovered, forget_stale, reconnecting_text, replace_clusters,
        startup_cluster, state_name,
    };
    use flint_core::cluster_status::FeedSource;
    use flint_core::kubeconfig::ContextInfo;
    use flint_core::{ClusterSummary, ConnectionState, ServerVersion};
    use std::collections::HashMap;
    use std::path::PathBuf;

    fn cluster(name: &str) -> ClusterSummary {
        ClusterSummary {
            info: ContextInfo {
                name: name.into(),
                cluster: None,
                user: None,
                namespace: None,
                server: None,
                proxy_url: None,
                proxy_source: None,
                source: PathBuf::from("/k"),
            },
            state: ConnectionState::Disconnected,
            generation: 1,
            definition: 1,
            endpoint: 1,
            fingerprint: Some(1),
            write_epoch: 0,
            confirmed: true,
            provisional: false,
            paused: false,
        }
    }

    fn at(name: &str, generation: u64) -> ClusterSummary {
        ClusterSummary {
            generation,
            ..cluster(name)
        }
    }

    fn found(generation: u64) -> Discovered {
        Discovered {
            generation,
            ..Discovered::default()
        }
    }

    // covers UP-06: what a list keeps is decided by generations: a context gone, or one whose slot
    // is newer (re-pointed, changed, back after being removed, even at the same server), loses
    // what was discovered of its old slot.
    #[test]
    fn only_the_current_slots_discovery_is_kept() {
        let mut discovery: HashMap<String, Discovered> = [
            ("kept", found(1)),
            ("removed", found(1)),
            ("started-over", found(1)),
        ]
        .into_iter()
        .map(|(name, d)| (name.to_owned(), d))
        .collect();
        let mut ahead = HashMap::new();
        forget_stale(
            &mut discovery,
            &mut ahead,
            &[at("kept", 1), at("started-over", 2), at("new", 3)],
        );
        let mut left: Vec<&str> = discovery.keys().map(String::as_str).collect();
        left.sort();
        assert_eq!(left, ["kept"]);
    }

    // covers UP-06: discovery of a slot newer than the list the model has (the queue put the list
    // behind it) is held, then used once the list catches up; a list that skipped a slot in
    // between (A to B and back) still drops the oldest.
    #[test]
    fn discovery_ahead_of_its_list_waits_for_it() {
        let mut discovery: HashMap<String, Discovered> = HashMap::new();
        let mut ahead: HashMap<String, Discovered> = HashMap::new();
        let mut clusters = Vec::new();
        replace_clusters(&mut discovery, &mut ahead, &mut clusters, &[at("a", 1)]);
        discovery.insert("a".into(), found(1));
        ahead.insert("a".into(), found(3));
        replace_clusters(&mut discovery, &mut ahead, &mut clusters, &[at("a", 2)]);
        assert!(discovery.is_empty(), "the old slot's kinds go");
        assert!(ahead.contains_key("a"), "a newer slot's wait");
        replace_clusters(&mut discovery, &mut ahead, &mut clusters, &[at("a", 3)]);
        assert_eq!(discovery["a"].generation, 3);
        assert!(ahead.is_empty());
        replace_clusters(&mut discovery, &mut ahead, &mut clusters, &[]);
        assert!(discovery.is_empty(), "a removed context is forgotten");
    }

    // covers UP-03, UP-91
    #[test]
    fn flint_cluster_selects_only_the_exact_name() {
        let clusters = [cluster("kind-flint-dev"), cluster("prod")];
        assert_eq!(
            startup_cluster("kind-flint-dev", &clusters).as_deref(),
            Some("kind-flint-dev")
        );
        assert_eq!(startup_cluster("kind-flint", &clusters), None);
        assert_eq!(startup_cluster("KIND-FLINT-DEV", &clusters), None);
        assert_eq!(startup_cluster("", &clusters), None);
        assert_eq!(startup_cluster("prod", &[]), None);
    }

    fn watching() -> Coverage {
        Coverage::Watching {
            source: FeedSource::Slot,
        }
    }

    fn unreachable() -> Coverage {
        Coverage::Unreachable {
            reason: flint_core::SafeErrorText::reduced("refused"),
            retry_at: None,
        }
    }

    fn needs_sign_in() -> Coverage {
        Coverage::NeedsSignIn {
            may_need_browser: false,
            confirming: false,
            waiting_for: None,
        }
    }

    fn connecting() -> Coverage {
        Coverage::Connecting { waiting_for: None }
    }

    #[test]
    fn a_watching_marker_only_turns_green_after_reading() {
        use super::{DotShape, ReadPhase};
        let theme = gpui_kit::component::Theme::default();
        let marker = |phase| watching().read_dot(&theme, phase);
        assert_eq!(
            marker(ReadPhase::Starting),
            (theme.muted_foreground, DotShape::Ring)
        );
        assert_eq!(
            marker(ReadPhase::TimedOut),
            (theme.warning, DotShape::Square)
        );
        assert_eq!(
            marker(ReadPhase::Current),
            (theme.success, DotShape::Filled)
        );
    }

    #[test]
    fn one_first_read_deadline_per_generation_and_feed() {
        use super::{FEED_START_TIMEOUT, FirstReads, ReadPhase};
        use flint_core::telemetry::{Availability, ClusterTelemetry};
        use std::time::{Duration, Instant};

        let mut reads = FirstReads::default();
        let mut c = cluster("prod");
        let start = Instant::now();
        let end = start + FEED_START_TIMEOUT;
        let kept = Coverage::Watching {
            source: FeedSource::Kept,
        };
        let feed = || {
            let mut t =
                ClusterTelemetry::for_tests(Availability::Starting, Default::default(), false);
            t.generation = 1;
            t
        };
        for t in [None, Some(feed())] {
            let mut reads = FirstReads::default();
            assert_eq!(
                reads.observe(&c, &kept, t.as_ref(), start),
                ReadPhase::Starting
            );
            assert!(!reads.due(end - Duration::from_millis(1)));
            assert_eq!(
                reads
                    .observe(&c, &kept, t.as_ref(), end - Duration::from_millis(1))
                    .word(),
                Some("starting")
            );
            assert!(reads.due(end));
            assert!(!reads.due(end));
            let expired = reads.observe(&c, &kept, t.as_ref(), end);
            assert_eq!(expired, ReadPhase::TimedOut);
            assert_eq!(
                expired.timeout_state(),
                Some(super::CardState::Unavailable(
                    "Flint could not start reading this cluster.".into()
                ))
            );
            assert_eq!(
                reads.observe(&c, &kept, Some(&feed()), end),
                ReadPhase::Starting
            );
        }
        let mut t = feed();
        std::sync::Arc::make_mut(&mut t.snapshot).availability = Availability::Checked;
        t.carried = true;
        assert_eq!(
            reads.observe(&c, &kept, Some(&t), start),
            ReadPhase::Starting
        );
        assert_eq!(reads.observe(&c, &kept, Some(&t), end), ReadPhase::TimedOut);
        t.carried = false;
        assert_eq!(reads.observe(&c, &kept, Some(&t), end), ReadPhase::Current);
        assert_eq!(reads.observe(&c, &kept, None, end), ReadPhase::Starting);
        c.generation += 1;
        assert_eq!(
            reads.observe(&c, &kept, Some(&t), end + FEED_START_TIMEOUT),
            ReadPhase::Starting
        );
    }

    #[test]
    fn a_connect_has_no_deadline_and_leaving_clears_it() {
        use super::{FEED_START_TIMEOUT, FirstReads, ReadPhase};
        let c = cluster("qa");
        let start = std::time::Instant::now();
        let late = start + FEED_START_TIMEOUT * 2;
        let connecting = Coverage::Connecting { waiting_for: None };
        for before in [connecting, Coverage::Idle, Coverage::NotWatched] {
            let mut reads = FirstReads::default();
            assert_eq!(reads.observe(&c, &before, None, start), ReadPhase::Starting);
            assert_eq!(reads.observe(&c, &before, None, late), ReadPhase::Starting);
            assert!(!reads.due(late));
            // Becoming a watch starts a fresh deadline, not one from the earlier attempt.
            assert_eq!(
                reads.observe(&c, &watching(), None, late),
                ReadPhase::Starting
            );
        }
        let mut reads = FirstReads::default();
        reads.observe(&c, &watching(), None, start);
        reads.observe(&c, &Coverage::Idle, None, start + FEED_START_TIMEOUT / 2);
        assert_eq!(
            reads.observe(&c, &watching(), None, late),
            ReadPhase::Starting
        );
    }

    #[test]
    fn a_pause_or_sign_in_cancels_the_deadline() {
        use super::{FEED_START_TIMEOUT, FirstReads, ReadPhase};
        let c = cluster("qa");
        let start = std::time::Instant::now();
        for blocked in [needs_sign_in(), Coverage::Paused { connected: false }] {
            let mut reads = FirstReads::default();
            reads.observe(&c, &watching(), None, start);
            reads.observe(&c, &blocked, None, start + FEED_START_TIMEOUT);
            assert!(!reads.due(start + FEED_START_TIMEOUT));
            assert_eq!(
                reads.observe(&c, &watching(), None, start + FEED_START_TIMEOUT),
                ReadPhase::Starting
            );
        }
    }

    // covers UP-32: connecting, reconnecting and waiting for a turn share a pulse.
    #[test]
    fn only_connecting_reconnecting_and_waiting_pulse() {
        let theme = gpui_kit::component::Theme::default();
        let reconnecting = Coverage::Reconnecting {
            error: "dropped".into(),
        };
        assert!(connecting().pulses());
        assert_eq!(connecting().dot(&theme), reconnecting.dot(&theme));
        assert!(reconnecting.pulses());
        assert_eq!(reconnecting.dot(&theme).0, theme.warning);
        assert!(Coverage::WaitingTurn.pulses());
        for quiet in [
            Coverage::OffThisSession,
            Coverage::NotWatched,
            Coverage::Idle,
            needs_sign_in(),
            watching(),
            unreachable(),
            Coverage::Paused { connected: false },
            Coverage::Failed(flint_core::SafeErrorText::reduced("refused")),
        ] {
            assert!(!quiet.pulses(), "{quiet:?}");
        }
    }

    // covers UP-32: the dimmest frame of the pulse stays readable on the row it is drawn on.
    #[test]
    fn the_pulse_keeps_three_to_one_at_its_dimmest() {
        use crate::ui::accent::CANDIDATES;
        use crate::ui::theme::tests::{contrast, resolved};
        use crate::ui::theme::themes;
        for accent in CANDIDATES {
            let (light, dark) = themes(&accent);
            for theme in [resolved(light), resolved(dark)] {
                let dimmest = theme.warning.opacity(super::PULSE_MIN_OPACITY);
                for row in [theme.sidebar, theme.sidebar.blend(theme.list_active)] {
                    let ratio = contrast(dimmest, row, theme.background);
                    assert!(ratio >= 3.0, "{}: {ratio:.2}:1", accent.name);
                }
            }
        }
    }

    // covers UP-32: not connected reads without colour or a tooltip, by its shape.
    #[test]
    fn not_connected_has_its_own_shape() {
        let theme = gpui_kit::component::Theme::default();
        let shape = |p: Coverage| p.dot(&theme).1;
        let not_connected = shape(Coverage::NotWatched);
        assert_ne!(not_connected, shape(watching()));
        assert_ne!(not_connected, shape(needs_sign_in()));
        assert_ne!(not_connected, shape(unreachable()));
        assert_ne!(not_connected, shape(Coverage::Paused { connected: false }));
        assert_ne!(
            shape(watching()),
            shape(Coverage::Paused { connected: false })
        );
    }

    // #1261: a kept cluster whose background connection failed, or that waits for its turn, is
    // not said to be watching, and reads apart from a live one without colour.
    #[test]
    fn unreachable_and_waiting_are_not_watching() {
        let theme = gpui_kit::component::Theme::default();
        for not_live in [unreachable(), Coverage::WaitingTurn] {
            assert!(!not_live.watching(), "{not_live:?}");
            assert_ne!(not_live.label(), "Watching");
            assert!(
                not_live.dot(&theme).1 != watching().dot(&theme).1 || not_live.pulses(),
                "{not_live:?}"
            );
        }
        assert_eq!(unreachable().label(), "Can't reach");
        assert_eq!(Coverage::WaitingTurn.label(), "Waiting to connect");
    }

    // #1261: the selected cluster reading its handed-over kept feed is watching, not connecting.
    #[test]
    fn a_kept_feed_reads_as_watching_whatever_serves_it() {
        let kept = Coverage::Watching {
            source: FeedSource::Kept,
        };
        assert!(kept.watching());
        assert_eq!(kept.label(), watching().label());
        assert_eq!(kept.name(), "live");
        assert!(!connecting().watching());
        assert_eq!(connecting().label(), "Connecting…");
    }

    #[test]
    fn reconnecting_text_shows_only_a_safe_summary() {
        let text = reconnecting_text("denied for \"s3cret-value\"\nsecond line");
        assert!(text.starts_with("Reconnecting: denied for"), "{text}");
        assert!(!text.contains("s3cret-value"), "{text}");
        assert!(!text.contains("second line"), "{text}");
    }

    // The automation state's words for a connection; the e2e tests read them.
    #[test]
    fn connection_states_have_fixed_names() {
        let connected = ConnectionState::Connected(ServerVersion {
            git_version: "v1.31.0".into(),
            platform: "linux/arm64".into(),
        });
        let failed = ConnectionState::Failed(flint_core::SafeErrorText::reduced("refused"));
        assert_eq!(
            [
                ConnectionState::Disconnected,
                ConnectionState::Connecting,
                connected,
                failed,
                ConnectionState::AwaitingConfirmation,
            ]
            .each_ref()
            .map(state_name),
            [
                "disconnected",
                "connecting",
                "connected",
                "failed",
                "waiting"
            ]
        );
    }
}

#[cfg(test)]
#[path = "clusters_tests.rs"]
mod view_tests;

/// A sign-in failure leaves Keep Watching on. A changed route must not inherit
/// the previous server's watch.
pub(super) fn watch_enabled(view: &KeepWatchView) -> bool {
    match view.status {
        KeepWatching::Watching | KeepWatching::SignInNeeded => true,
        KeepWatching::NeedsConfirming => view.route.is_some() && view.route == view.grant_route,
        KeepWatching::Paused | KeepWatching::Off => false,
    }
}

/// Whether a watch waits to be confirmed because its context has another server or proxy now.
pub(super) fn watch_moved(view: &KeepWatchView) -> bool {
    view.status == KeepWatching::NeedsConfirming
        && view.route.is_some()
        && view.grant_route.is_some()
        && view.route != view.grant_route
}

/// Whether any of `views` is a cluster kept watching now.
pub fn any_watching(views: &std::collections::BTreeMap<ClusterId, KeepWatchView>) -> bool {
    views.values().any(watch_enabled)
}
