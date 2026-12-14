//! The app's view of the cluster list, updated from core events.

use std::collections::{HashMap, HashSet};
use std::ffi::OsString;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use flint_core::handle::{ActivationRefused, ReadPin};
use flint_core::keep_watching::{KeepWatchView, KeepWatching, SessionKeepWatching};
use flint_core::settings::{ClusterTag, TrustState};
use flint_core::{
    Appearance, ClusterDiscovery, ClusterId, ClusterSummary, Command, ConnectionState, CoreHandle,
    Event, KindId, Protection, Settings, SyncState, WatchMode,
};
use gpui_kit::base::{TestSupportExt as _, TestTextExt as _};
use gpui_kit::component::Theme;
use gpui_kit::component::tooltip::Tooltip;
use gpui_kit::*;

use super::cluster_tag;
use super::nav::NavPanel;
use super::tooltip_text::{cap_width, shorten_path};
use super::workspace::{WRITES_PAUSED_TIP, protection_text, server_text};

/// The most automatic recording starts the model keeps for the alert center to announce.
pub const MAX_AUTO_RECORDINGS_KEPT: usize = 16;

pub struct ClustersModel {
    core: CoreHandle,
    pub clusters: Vec<ClusterSummary>,
    pub kubeconfig_errors: Vec<(PathBuf, String)>,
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
    /// The newest Trust or Stop Trusting request the core has finished.
    pub(in crate::ui) trust_settled: u64,
    /// Why `settings.toml` could not be read. While set, nothing is trusted.
    pub settings_error: Option<String>,
    /// The last error not tied to a cluster connection (for example a settings write). Cleared
    /// when the user issues the next command; if that one fails, its error replaces it.
    pub last_error: Option<String>,
    /// The latest discovery result per cluster, and why the last discovery failed, if it did:
    /// only for the cluster's current slot ([`ClusterSummary::generation`]).
    pub discovery: HashMap<ClusterId, Discovered>,
    /// Discovery of a slot newer than the cluster list the model has (the core's queue can put
    /// the list behind it, #255): used once the list catches up.
    ahead: HashMap<ClusterId, Discovered>,
    /// Each cluster's keep-watching toggle, as the core last reported it.
    keep_watching: Arc<std::collections::BTreeMap<ClusterId, KeepWatchView>>,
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
    /// Every command sent to the core, in order, for tests to check what a click asked for.
    #[cfg(test)]
    pub(in crate::ui) sent: Vec<Command>,
    _events: Task<()>,
}

/// A cluster's problem counts with the snapshot they were counted from.
type CountedProblems = (
    Arc<flint_core::telemetry::TelemetrySnapshot>,
    Option<ProblemBadge>,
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
            kubeconfig_errors: Vec::new(),
            kubeconfig_paths: Vec::new(),
            kubeconfig_env: std::env::var_os("KUBECONFIG"),
            loaded: false,
            active: None,
            settings: Arc::new(settings),
            stopping_trust: HashMap::new(),
            trust_settled: 0,
            settings_error: None,
            last_error: None,
            discovery: HashMap::new(),
            ahead: HashMap::new(),
            connection_progress: None,
            sign_in_waits: Arc::default(),
            keep_watching: Arc::default(),
            auto_recordings: Default::default(),
            next_auto_recording: 0,
            sign_in_asks: Default::default(),
            startup_cluster,
            navigation_epoch: 0,
            picked: None,
            problem_counts: Default::default(),
            #[cfg(test)]
            sent: Vec::new(),
            _events: task,
        }
    }

    fn apply(&mut self, event: Event, cx: &mut Context<Self>) {
        match event {
            Event::ClustersChanged(snapshot) => {
                replace_clusters(
                    &mut self.discovery,
                    &mut self.ahead,
                    &mut self.clusters,
                    &snapshot.clusters,
                );
                self.kubeconfig_errors = snapshot.errors.clone();
                self.kubeconfig_paths = snapshot.paths.clone();
                self.loaded = true;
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
            Event::RecordingStarted(started) => {
                if self.auto_recordings.len() == MAX_AUTO_RECORDINGS_KEPT {
                    self.auto_recordings.pop_front();
                }
                self.next_auto_recording += 1;
                self.auto_recordings
                    .push_back((self.next_auto_recording, started));
            }
            Event::ActiveChanged(active) => self.active = active,
            Event::ConnectionChanged { cluster, state } => {
                if let Some(c) = self.clusters.iter_mut().find(|c| c.info.name == cluster) {
                    c.state = state;
                }
            }
            Event::ConnectionProgress(progress) => self.connection_progress = progress,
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
                trust_settled,
            } => {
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

    pub fn activate(&mut self, cluster: ClusterId) {
        self.send(Command::Activate(cluster));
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

    /// What `cluster`'s sign-in waits for, if it waits, as a lowercase phrase ("waiting for the
    /// sign-in of …"): one sign-in that may prompt runs at a time.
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
    }

    /// `cluster`'s keep-watching toggle, once the core has reported it.
    pub fn keep_watching(&self, cluster: &str) -> Option<&KeepWatchView> {
        self.keep_watching.get(cluster)
    }

    /// Every cluster's keep-watching toggle, as the core last reported them.
    pub fn keep_watching_views(&self) -> Arc<std::collections::BTreeMap<ClusterId, KeepWatchView>> {
        self.keep_watching.clone()
    }

    /// Whether `cluster` is kept watching now and may be read, a session-only watch included.
    pub fn keep_watching_now(&self, cluster: &str) -> bool {
        self.keep_watching(cluster).is_some_and(|view| {
            view.status == KeepWatching::Watching && view.session != Some(false)
        })
    }

    /// Whether any cluster is kept watching now, a session-only watch included.
    pub fn any_kept_watching(&self) -> bool {
        any_watching(&self.keep_watching)
    }

    /// Sets the keep-watching toggles as the core would report them.
    #[cfg(test)]
    pub fn set_keep_watching_for_test(
        &mut self,
        views: std::collections::BTreeMap<ClusterId, KeepWatchView>,
    ) {
        self.keep_watching = Arc::new(views);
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

    /// What each cluster is called on screen.
    pub fn names(&self) -> flint_core::display::ClusterNames {
        flint_core::display::ClusterNames::new(
            self.clusters.iter().map(|c| c.info.name.as_str()),
            &self.settings.cluster_names,
        )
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

    pub fn coverage<'a>(
        &self,
        cluster: &ClusterSummary,
        states: &'a HashMap<KindId, SyncState>,
    ) -> Coverage<'a> {
        let name = &cluster.info.name;
        Coverage::of(
            &cluster.state,
            self.active.as_ref() == Some(name),
            states,
            self.keep_watching(name),
            self.sign_in_waits.contains_key(name),
        )
    }

    pub fn sidebar_status<'a>(
        &self,
        cluster: &ClusterSummary,
        states: &'a HashMap<KindId, SyncState>,
    ) -> SidebarStatus<'a> {
        let coverage = self.coverage(cluster, states);
        let problems = self.sidebar_problems(cluster, coverage);
        SidebarStatus {
            coverage,
            problems,
            pinned: self.is_pinned(&cluster.info.name),
            details: cluster_details(self, cluster, coverage, problems),
        }
    }

    fn sidebar_problems(
        &self,
        cluster: &ClusterSummary,
        coverage: Coverage<'_>,
    ) -> Option<ProblemBadge> {
        if !coverage.watching() {
            return None;
        }
        let feed = self
            .core
            .telemetry(&cluster.info.name)
            .filter(|feed| feed.generation == cluster.generation)?;
        let mut cache = self.problem_counts.borrow_mut();
        if let Some((seen, counts)) = cache.get(&cluster.info.name)
            && Arc::ptr_eq(seen, &feed.snapshot)
        {
            return *counts;
        }
        let counts = sidebar_problem_counts(&feed.snapshot);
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

/// What Flint is currently watching on a cluster. Only the active cluster owns the nav watch states.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Coverage<'a> {
    Connecting,
    OffThisSession,
    Watching,
    /// Kept watching, but its background connection failed and waits to try again: no feed
    /// reads it ([`KeepWatchView::connect_failure`]).
    CantReach,
    /// Kept watching, its background connection still waiting behind other clusters' for its
    /// first turn ([`KeepWatchView::waiting_turn`]).
    WaitingTurn,
    Reconnecting {
        error: &'a str,
    },
    NeedsSignIn,
    Paused,
    NotWatched,
    Unavailable,
}

pub struct SidebarStatus<'a> {
    pub coverage: Coverage<'a>,
    pub problems: Option<ProblemBadge>,
    pub pinned: bool,
    pub details: String,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ProblemBadge {
    pub critical: usize,
    pub warning: usize,
}

impl ProblemBadge {
    pub fn element(self, name: &str, theme: &Theme) -> impl IntoElement + Styled + use<> {
        div()
            .id(SharedString::from(format!("cluster-problems-{name}")))
            .aria_label(self.label())
            .flex_none()
            .text_xs()
            .px_1()
            .rounded_sm()
            .bg(self.color(theme).opacity(0.14))
            .text_color(self.color(theme))
            .child(self.count().to_string())
            .test_support()
    }

    pub fn count(self) -> usize {
        self.critical + self.warning
    }

    pub fn label(self) -> String {
        let count = self.count();
        let noun = if count == 1 { "problem" } else { "problems" };
        format!("{count} {noun}, {} critical", self.critical)
    }

    fn color(self, theme: &Theme) -> Hsla {
        if self.critical > 0 {
            theme.danger
        } else {
            theme.warning
        }
    }
}

pub fn sidebar_problem_counts(
    snapshot: &flint_core::telemetry::TelemetrySnapshot,
) -> Option<ProblemBadge> {
    use flint_core::problems::ProblemSeverity;
    use flint_core::telemetry::{Availability, KindCheck, WatchedKind};
    if !matches!(
        snapshot.availability,
        Availability::Checked | Availability::Partial
    ) || !snapshot
        .kinds
        .iter()
        .any(|(kind, check)| *kind != WatchedKind::ReplicaSets && *check == KindCheck::Current)
    {
        return None;
    }
    let settling: HashSet<_> = snapshot.settling.iter().collect();
    let mut counts = ProblemBadge::default();
    for problem in snapshot
        .problems
        .iter()
        .filter(|p| !settling.contains(&p.id))
    {
        match problem.severity() {
            ProblemSeverity::Critical => counts.critical += 1,
            ProblemSeverity::Warning => counts.warning += 1,
        }
    }
    (counts.count() > 0).then_some(counts)
}

/// Whether `view`'s kept feed serves its cluster now: it is up on the slot it was started for, so
/// selecting the cluster reads it at once, while the slot connects for writes alone.
pub(super) fn kept_feed_serves(view: &KeepWatchView) -> bool {
    view.status == KeepWatching::Watching && view.feed_up && view.session != Some(false)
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

impl<'a> Coverage<'a> {
    pub fn of(
        state: &ConnectionState,
        active: bool,
        states: &'a HashMap<KindId, SyncState>,
        view: Option<&KeepWatchView>,
        sign_in_waits: bool,
    ) -> Self {
        if active {
            match state {
                // Its kept feed was handed over: it reads that feed while the slot connects
                // for writes alone, so it is watched, as before it was selected.
                ConnectionState::Connecting if view.is_some_and(kept_feed_serves) => {
                    return Self::Watching;
                }
                ConnectionState::Connecting => return Self::Connecting,
                ConnectionState::Connected(_) => {
                    return reconnecting(states).unwrap_or(Self::Watching);
                }
                _ => {}
            }
        }
        if view.is_some_and(|v| v.session == Some(false)) {
            return Self::OffThisSession;
        }
        match view.map(|view| view.status) {
            // The core keeps it watched without the foreground slot ever connecting, so its own
            // status counts, not the slot's.
            // Its card on Home says the same of it ([`super::home::unreachable_reason`]).
            Some(KeepWatching::Watching) if !matches!(state, ConnectionState::Failed(_)) => {
                match view {
                    Some(view) if view.connect_failure.is_some() => Self::CantReach,
                    Some(view) if view.waiting_turn => Self::WaitingTurn,
                    _ => Self::Watching,
                }
            }
            _ if sign_in_waits => Self::NeedsSignIn,
            Some(KeepWatching::SignInNeeded | KeepWatching::NeedsConfirming) => Self::NeedsSignIn,
            Some(KeepWatching::Paused) => Self::Paused,
            _ if matches!(state, ConnectionState::Failed(_)) => Self::Unavailable,
            _ => Self::NotWatched,
        }
    }

    pub fn watching(self) -> bool {
        matches!(self, Self::Watching | Self::Reconnecting { .. })
    }

    fn label(self) -> &'static str {
        match self {
            Self::Watching | Self::Reconnecting { .. } => "Watching",
            Self::CantReach => "Can't reach",
            Self::WaitingTurn => "Waiting to connect",
            Self::Connecting => "Connecting…",
            Self::OffThisSession => "Off · this session",
            Self::NeedsSignIn => "Sign-in needed",
            Self::Paused => "Paused",
            Self::NotWatched => "Not watched",
            Self::Unavailable => "Unavailable",
        }
    }

    /// A background choice may outlive its connection or be superseded by an active watch.
    pub fn keep_badge(self, view: &KeepWatchView) -> Option<String> {
        let matches = match self {
            Self::Watching | Self::Reconnecting { .. } => {
                view.status == KeepWatching::Watching && view.session != Some(false)
            }
            Self::NeedsSignIn => matches!(
                view.status,
                KeepWatching::NeedsConfirming | KeepWatching::SignInNeeded
            ),
            Self::CantReach | Self::WaitingTurn => {
                view.status == KeepWatching::Watching && view.session != Some(false)
            }
            Self::Paused | Self::OffThisSession => true,
            Self::Connecting | Self::NotWatched | Self::Unavailable => false,
        };
        matches
            .then(|| super::keep_watching::session_badge(view))
            .flatten()
    }

    pub fn dot(self, theme: &Theme) -> (Hsla, DotShape) {
        match self {
            Self::Watching => (theme.success, DotShape::Filled),
            Self::Connecting | Self::Reconnecting { .. } => (theme.warning, DotShape::Filled),
            Self::CantReach => (theme.warning, DotShape::Square),
            Self::WaitingTurn => (theme.muted_foreground, DotShape::Filled),
            Self::NeedsSignIn => (theme.warning, DotShape::Ring),
            Self::Paused => (theme.muted_foreground, DotShape::Bars),
            Self::OffThisSession | Self::NotWatched => (theme.muted_foreground, DotShape::Dash),
            Self::Unavailable => (theme.danger, DotShape::Square),
        }
    }

    /// The row's marker, in the footprint of a dot, so rows do not shift between states.
    pub fn marker(self, theme: &Theme) -> Div {
        let (color, shape) = self.dot(theme);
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

    fn pulses(self) -> bool {
        matches!(self, Self::Connecting | Self::Reconnecting { .. })
    }

    /// Its name in the automation state.
    #[cfg(any(test, feature = "automation"))]
    pub fn name(self, state: &ConnectionState) -> &'static str {
        match self {
            Self::Connecting => "connecting",
            Self::OffThisSession => "off",
            Self::Watching => "live",
            Self::CantReach => "unreachable",
            Self::WaitingTurn => "waiting_turn",
            Self::Reconnecting { .. } => "reconnecting",
            Self::NeedsSignIn => "needs_sign_in",
            Self::Paused => "paused",
            Self::Unavailable => "failed",
            Self::NotWatched => match state {
                ConnectionState::Connected(_) => "idle",
                ConnectionState::Connecting => "connecting",
                _ => "not_connected",
            },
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

/// The cluster is reconnecting when a watched kind reports a connection error and no kind is
/// synced. A routine relist has no error and a refusal is the server answering, so neither is
/// connection trouble. Use the first such kind by kind ID so the tooltip is stable.
fn reconnecting(states: &HashMap<KindId, SyncState>) -> Option<Coverage<'_>> {
    if states.values().any(SyncState::is_current) {
        return None;
    }
    let (_, error) = states
        .iter()
        .filter_map(|(kind, state)| match state {
            SyncState::Reconnecting { error: Some(error) } => Some((kind, error.as_str())),
            _ => None,
        })
        .min_by_key(|(kind, _)| *kind)?;
    Some(Coverage::Reconnecting { error })
}

/// A cluster row's accessible description, including the full kubeconfig path.
fn cluster_details(
    model: &ClustersModel,
    cluster: &ClusterSummary,
    coverage: Coverage<'_>,
    problems: Option<ProblemBadge>,
) -> String {
    let details = cluster_details_without_source(model, cluster, coverage, problems);
    format!("{details}\nfrom {}", cluster.info.source.display())
}

fn cluster_details_without_source(
    model: &ClustersModel,
    cluster: &ClusterSummary,
    coverage: Coverage<'_>,
    problems: Option<ProblemBadge>,
) -> String {
    let name = &cluster.info.name;
    let state = match (coverage, &cluster.state) {
        (Coverage::Reconnecting { error }, _) => reconnecting_text(error),
        (_, ConnectionState::Connected(v)) => format!("Connected, Kubernetes {}", v.git_version),
        (_, ConnectionState::Failed(message)) => format!("Connection failed: {message}"),
        (_, other) => state_label(other).to_owned(),
    };
    let wait = model
        .sign_in_waits_for(name)
        .map_or_else(String::new, |wait| {
            format!("\n{}", super::connection_progress::sign_in_wait_text(&wait))
        });
    let problems = problems.map_or_else(String::new, |badge| format!("\n{}", badge.label()));
    let pin = if model.is_pinned(name) {
        "\nPinned"
    } else {
        ""
    };
    let state = match coverage {
        Coverage::Connecting => format!("{}{wait}{problems}{pin}", coverage.label()),
        _ => format!("{state}\n{}{wait}{problems}{pin}", coverage.label()),
    };
    let tag_line = model
        .cluster_tag(cluster)
        .map_or_else(String::new, |t| format!("\n{}", cluster_tag::tag_text(t)));
    format!(
        "{name}\n{}\n{state}\n{}{tag_line}",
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
                    let coverage = model.coverage(row, nav.read(cx).states());
                    let details = cluster_details_without_source(
                        model,
                        row,
                        coverage,
                        model.sidebar_problems(row, coverage),
                    );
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
pub fn connection_stopped(state: &ConnectionState) -> bool {
    matches!(
        state,
        ConnectionState::Failed(_) | ConnectionState::AwaitingConfirmation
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
        Coverage, Discovered, forget_stale, reconnecting, reconnecting_text, replace_clusters,
        startup_cluster, state_name,
    };
    use flint_core::kubeconfig::ContextInfo;
    use flint_core::{ClusterSummary, ConnectionState, KindId, ServerVersion, SyncState};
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
                source: PathBuf::from("/k"),
            },
            state: ConnectionState::Disconnected,
            generation: 1,
            definition: 1,
            endpoint: 1,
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

    // covers UP-32: connecting and reconnecting share a pulse.
    #[test]
    fn only_connecting_and_reconnecting_pulse() {
        let theme = gpui_kit::component::Theme::default();
        let reconnecting = Coverage::Reconnecting { error: "dropped" };
        assert!(Coverage::Connecting.pulses());
        assert_eq!(Coverage::Connecting.dot(&theme), reconnecting.dot(&theme));
        assert!(reconnecting.pulses());
        assert_eq!(reconnecting.dot(&theme).0, theme.warning);
        for quiet in [
            Coverage::OffThisSession,
            Coverage::NotWatched,
            Coverage::NeedsSignIn,
            Coverage::Watching,
            Coverage::Paused,
            Coverage::Unavailable,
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
        assert_ne!(not_connected, shape(Coverage::Watching));
        assert_ne!(not_connected, shape(Coverage::NeedsSignIn));
        assert_ne!(not_connected, shape(Coverage::Unavailable));
        assert_ne!(not_connected, shape(Coverage::Paused));
        assert_ne!(shape(Coverage::Watching), shape(Coverage::Paused));
    }

    // covers UP-24: a cluster switched away from stops its watches, so its dot must not say live.
    #[test]
    fn without_a_background_watch_only_the_active_connected_cluster_is_live() {
        let connected = ConnectionState::Connected(ServerVersion {
            git_version: "v1.31.0".into(),
            platform: "linux/arm64".into(),
        });
        assert_eq!(
            Coverage::of(&connected, true, &HashMap::new(), None, false),
            Coverage::Watching
        );
        let states = HashMap::from([(
            KindId::pods(),
            SyncState::Reconnecting {
                error: Some("timed out".into()),
            },
        )]);
        assert_eq!(
            Coverage::of(&connected, true, &states, None, false),
            Coverage::Reconnecting { error: "timed out" }
        );
        assert_eq!(
            Coverage::of(&connected, false, &states, None, false),
            Coverage::NotWatched
        );
        let failed = ConnectionState::Failed(flint_core::SafeErrorText::reduced("refused"));
        assert_eq!(
            Coverage::of(&failed, true, &states, None, false),
            Coverage::Unavailable
        );
        let connecting = Coverage::of(&ConnectionState::Connecting, true, &states, None, false);
        assert_eq!(connecting, Coverage::Connecting);
        assert_eq!(connecting.label(), "Connecting…");
        assert!(!connecting.watching());
        assert_eq!(
            Coverage::of(&ConnectionState::Connecting, false, &states, None, false),
            Coverage::NotWatched
        );
        assert_eq!(
            Coverage::of(&ConnectionState::Disconnected, true, &states, None, false),
            Coverage::NotWatched
        );
    }

    #[test]
    fn connection_trouble_requires_a_reconnecting_kind_and_no_synced_kind() {
        assert_eq!(reconnecting(&HashMap::new()), None);
        let pods = KindId::pods();
        let mut states = HashMap::from([
            (KindId::new("", "configmaps"), SyncState::Idle),
            (KindId::new("", "nodes"), SyncState::Loading),
            (KindId::new("", "namespaces"), SyncState::Unavailable),
            (
                KindId::new("", "secrets"),
                SyncState::Failed {
                    error: "forbidden".into(),
                    cause: Some(flint_core::RefusalCause::Denied),
                },
            ),
        ]);
        assert_eq!(reconnecting(&states), None);
        states.insert(
            pods,
            SyncState::Reconnecting {
                error: Some("timed out".into()),
            },
        );
        assert_eq!(
            reconnecting(&states),
            Some(Coverage::Reconnecting { error: "timed out" })
        );
        states.insert(KindId::new("", "nodes"), SyncState::Synced);
        assert_eq!(reconnecting(&states), None);
    }

    // A relist has no error, and a refusal being retried is the server answering, whatever its
    // cause: neither is connection trouble, even on the only watched kind.
    #[test]
    fn a_routine_relist_or_a_retried_refusal_is_not_connection_trouble() {
        let retrying = |cause| SyncState::RetryingRefusal {
            error: "refused".into(),
            cause,
        };
        for state in [
            SyncState::Reconnecting { error: None },
            retrying(Some(flint_core::RefusalCause::Denied)),
            retrying(Some(flint_core::RefusalCause::NotFound)),
            retrying(None),
        ] {
            let states = HashMap::from([(KindId::pods(), state)]);
            assert_eq!(reconnecting(&states), None, "{states:?}");
        }
    }

    #[test]
    fn reconnecting_text_shows_only_a_safe_summary() {
        let text = reconnecting_text("denied for \"s3cret-value\"\nsecond line");
        assert!(text.starts_with("Reconnecting: denied for"), "{text}");
        assert!(!text.contains("s3cret-value"), "{text}");
        assert!(!text.contains("second line"), "{text}");
    }

    #[test]
    fn reconnecting_uses_the_first_kind_with_an_error() {
        let states = HashMap::from([
            (
                KindId::new("", "configmaps"),
                SyncState::Reconnecting { error: None },
            ),
            (
                KindId::pods(),
                SyncState::Reconnecting {
                    error: Some("timed out".into()),
                },
            ),
            (
                KindId::new("", "nodes"),
                SyncState::Reconnecting {
                    error: Some("connection dropped".into()),
                },
            ),
        ]);
        assert_eq!(
            reconnecting(&states),
            Some(Coverage::Reconnecting {
                error: "connection dropped"
            })
        );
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

/// Whether any of `views` is a cluster kept watching now.
pub fn any_watching(
    views: &std::collections::BTreeMap<ClusterId, flint_core::keep_watching::KeepWatchView>,
) -> bool {
    views
        .values()
        .any(|v| v.status == flint_core::keep_watching::KeepWatching::Watching)
}
