//! Feeds for clusters the person chose to keep watching (ADR-0012).
//!
//! Each runs on a connection of its own with only a read client, separate from the cluster's slot:
//! the slot's role, its write credential and the write gate never see it. Its credential access
//! allows the background role only, and ending the access kills a plugin that is running.
//!
//! [`ClusterManager::sync_keep_watching`] compares what should run with what does after every
//! message of the manager's loop, so no path that changes a definition has to remember it.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use futures::FutureExt as _;
use tokio::sync::Semaphore;
use tokio::task::AbortHandle;

use super::telemetry::reads_token_file;
use super::{ClusterManager, Internal};
use crate::ClusterId;
use crate::cluster;
use crate::connection::member::MemberState;
use crate::connection::policy::{CredentialAccess, PluginRuns, Role};
use crate::credential::CredentialSource;
use crate::handle::{ConnectionState, Event};
use crate::keep_watching::{
    ApprovalOrigin, BackgroundSignIn, KeepWatchView, KeepWatching, KeepWatchingOn,
    MAX_WATCHED_CLUSTERS, OfferTicket, PluginApproval, PluginConsent, PluginDefinition,
    PluginOffer, ProgramProblem, SavedSignIn, SessionKeepWatching, SignIn, ViewKey, WatchedCluster,
    sign_in_of, too_many_watched,
};
use crate::kubeconfig::LoadedKubeconfig;
use crate::settings::SettingsWrite;
use crate::telemetry::{DiscoveryPace, KeptDiscovery, Telemetry};

/// How long a connection that failed for a reason worth retrying waits before the next.
const RETRY_AFTER: Duration = Duration::from_secs(60);
/// Why a kept cluster's background connection failed: whether it needs a sign-in, and the
/// failure as the app may show it ([`cluster::ClusterError::summary`]).
#[derive(Debug)]
pub(super) struct KeptConnectError {
    pub sign_in: bool,
    pub reason: cluster::SafeErrorText,
}

/// How many background connections are made at once, so a launch starts no burst of plugins.
const CONCURRENT_CONNECTS: usize = 4;
/// How long a quit waits for plugins to be killed: inside GPUI's 200 ms for quit hooks.
pub(crate) const QUIT_WAIT: Duration = Duration::from_millis(100);

/// An offer a confirmation is showing, until it is approved or replaced.
struct PendingOffer {
    ticket: OfferTicket,
    consent: PluginConsent,
    fingerprint: Option<u64>,
    server: String,
    /// What its approval is for. A Settings row's is saved with its Save.
    origin: ApprovalOrigin,
    /// [`KeptGrants::revocations`] when the offer was asked for: an Off since refuses its
    /// approval. A Settings row's is counted when its Save is asked for instead.
    revocations: u64,
    /// Whether the view clicked showed the choice saved on, if known: an approval for the saved
    /// choice made from a view that has changed since is refused, and writes nothing.
    saved: Option<bool>,
    /// The route keep watching applied to, and the saved entry's, when it was asked for
    /// ([`OfferRoutes::of`]): the offer ends once either changes, a choice for the session used
    /// or dropped, or a save or reload of the settings included, so a late approval never
    /// carries over to another route.
    routes: OfferRoutes,
}

/// What [`PendingOffer::routes`] holds.
#[derive(Clone, PartialEq, Eq)]
struct OfferRoutes {
    kept: Option<String>,
    saved: Option<String>,
}

impl OfferRoutes {
    fn of(manager: &ClusterManager, id: &str) -> Self {
        OfferRoutes {
            kept: manager.kept_route(id).map(str::to_owned),
            saved: manager
                .settings
                .watched_cluster(id)
                .map(|entry| entry.server.clone()),
        }
    }
}

/// The consent a Settings save carries for a cluster it turns on, checked and sealed, to give
/// once the save writes its entry.
pub(super) struct SettingsConsent {
    entry: WatchedCluster,
    consent: PluginConsent,
    /// The switch's offer it came from.
    ticket: OfferTicket,
    /// [`KeptGrants::revocations`] when the save was asked for: a grant ended since, before the
    /// check or during it, is not brought back.
    revocations: u64,
    /// The kubeconfig files it was checked against.
    paths: Vec<PathBuf>,
}

/// Why a choice for the session is refused: the context's route changed since it was asked on,
/// such as by a proxy change.
fn route_changed(id: &str) -> String {
    format!("\"{id}\" now connects through another route. Check it and try again.")
}

/// Why a Settings row's background sign-in switch no longer counts.
fn sign_in_again(id: &str) -> String {
    format!("\"{id}\" changed. Turn its background sign-in on again, then save.")
}

/// The grants in force, shared with [`crate::CoreHandle`] so that ending one never waits for the
/// manager's queue, which a contended settings save can hold up.
#[derive(Clone, Default)]
pub(crate) struct KeptGrants(Arc<GrantsShared>);

#[derive(Default)]
struct GrantsShared {
    runs: PluginRuns,
    live: Mutex<LiveGrants>,
}

#[derive(Default)]
struct LiveGrants {
    quitting: bool,
    consents: HashMap<ClusterId, Arc<PluginConsent>>,
    /// Each running feed's access, by the attempt that made it.
    feeds: HashMap<ClusterId, (u64, CredentialAccess)>,
    /// The access of each running-set member's latest connection made under consent.
    members: HashMap<ClusterId, CredentialAccess>,
    /// The sign-in queues stopped whose Stop the manager has not handled yet.
    stopped_queues: HashSet<u64>,
    /// The sign-in queue that started a run last, and what that runs under.
    queue_run: Option<(u64, CredentialAccess)>,
    /// How many Cancels of each cluster's Sign in click are sent and not handled yet.
    cancels: HashMap<ClusterId, u32>,
    /// How many times each cluster's grant was ended, so a save under way can't bring it back.
    revocations: HashMap<ClusterId, u64>,
    /// Clusters whose background sign-in ended at its deadline still waiting for its turn, as
    /// the manager handled it, for tests that tell that end from a run that started.
    #[cfg(any(test, feature = "test-support"))]
    waited_out: std::collections::HashSet<ClusterId>,
    /// The clusters kept watching by a choice for the session (#962), as the manager last set
    /// them: the saved choice turned off leaves their port-forwards.
    session_on: HashSet<ClusterId>,
    /// Of those, the ones without a saved entry: using the saved choice again turns them off.
    session_only: HashSet<ClusterId>,
    /// The clusters kept watching by their saved choice alone, with no choice for the session,
    /// as the manager last handled: a disconnect leaves their watch and sign-in running.
    saved_only: HashSet<ClusterId>,
    /// The number given to the last choice for the session sent.
    last_session_sent: u64,
    /// The choices for the session of each cluster sent and not yet handled, by number, in the
    /// order sent, which is the order the manager handles them in.
    session_queued: HashMap<ClusterId, std::collections::VecDeque<u64>>,
    /// For each saved Off of a cluster sent while choices for the session were queued: the last
    /// of those, and the port-forwards running then. Whether they end is decided once that one
    /// is handled, by what the session's choices make of the cluster then. One started after
    /// the Off is not among them, and a choice sent after it does not decide it.
    forwards_undecided: HashMap<ClusterId, Vec<(u64, HashSet<u64>)>>,
}

impl LiveGrants {
    /// Withdraws `access`, about to be held for `id`, if it is a click's and a Cancel was sent
    /// before it was held.
    fn withdraw_canceled(&self, id: &str, access: &CredentialAccess) {
        if access.signed_in_once_access() && self.cancels.contains_key(id) {
            access.withdraw();
        }
    }
}

impl KeptGrants {
    fn live(&self) -> std::sync::MutexGuard<'_, LiveGrants> {
        self.0.live.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Ends `id`'s consent and kills its plugin, now.
    pub(crate) fn revoke(&self, id: &str) {
        let mut live = self.live();
        *live.revocations.entry(id.to_owned()).or_default() += 1;
        if let Some(consent) = live.consents.get(id) {
            consent.void();
        }
        if let Some((_, access)) = live.feeds.get(id) {
            access.revoke();
        }
        if let Some(access) = live.members.get(id) {
            access.revoke();
        }
    }

    /// The person's Stop of sign-in queue `queue`, before it is queued: its run still waiting for
    /// the sign-in slot never starts, and none follows it.
    pub(crate) fn stop_sign_ins(&self, queue: u64) {
        let mut live = self.live();
        live.stopped_queues.insert(queue);
        if let Some((running, access)) = &live.queue_run
            && *running == queue
        {
            access.withdraw();
        }
    }

    /// Whether sign-in queue `queue` was stopped and the manager has not handled that yet.
    pub(super) fn sign_ins_stopped(&self, queue: u64) -> bool {
        self.live().stopped_queues.contains(&queue)
    }

    /// The Stop of `queue` was handled: nothing is left of that queue.
    pub(super) fn stop_handled(&self, queue: u64) {
        self.live().stopped_queues.remove(&queue);
    }

    /// Holds `access`, which sign-in queue `queue` starts its next run under, for a Stop to find.
    /// One that came already finds it here.
    pub(crate) fn admit_queue_run(&self, queue: u64, access: &CredentialAccess) {
        let mut live = self.live();
        if live.stopped_queues.contains(&queue) {
            access.withdraw();
        }
        live.queue_run = Some((queue, access.clone()));
    }

    /// The person's Cancel of `id`'s Sign in click, before it is queued: the click's run never
    /// starts if it still waits for the sign-in slot. What else runs for `id` goes on.
    pub(crate) fn cancel_sign_in(&self, id: &str) {
        let mut live = self.live();
        *live.cancels.entry(id.to_owned()).or_default() += 1;
        let feed = live.feeds.get(id).map(|(_, access)| access);
        for access in feed.into_iter().chain(live.members.get(id)) {
            if access.signed_in_once_access() {
                access.withdraw();
            }
        }
    }

    /// The oldest Cancel of `id` still queued was handled.
    pub(super) fn cancel_handled(&self, id: &str) {
        let mut live = self.live();
        if let Some(sent) = live.cancels.get_mut(id) {
            *sent -= 1;
            if *sent == 0 {
                live.cancels.remove(id);
            }
        }
    }

    /// The count of running plugins a quit waits for.
    pub(crate) fn runs(&self) -> PluginRuns {
        self.0.runs.clone()
    }

    /// Ends every grant now. The future resolves once their plugins are gone, or after
    /// [`QUIT_WAIT`], and needs a tokio runtime.
    pub(crate) fn quit(&self) -> impl Future<Output = ()> + Send + 'static {
        {
            let mut live = self.live();
            live.quitting = true;
            live.consents.values().for_each(|consent| consent.void());
            live.feeds.values().for_each(|(_, access)| access.revoke());
            live.members.values().for_each(CredentialAccess::revoke);
        }
        let runs = self.0.runs.clone();
        async move {
            let _ = tokio::time::timeout(QUIT_WAIT, runs.ended()).await;
        }
    }

    fn quitting(&self) -> bool {
        self.live().quitting
    }

    /// Whether `id` is kept watching by a choice for the session alone, as the manager last
    /// handled: using the saved choice again turns it off.
    pub(crate) fn kept_for_session_only(&self, id: &str) -> bool {
        self.live().session_only.contains(id)
    }

    /// Sets the clusters kept watching by a choice for the session (`on`), and of those, the
    /// ones without a saved entry (`only`), and those kept by their saved choice alone (`saved`).
    pub(crate) fn set_session_choices(
        &self,
        on: HashSet<ClusterId>,
        only: HashSet<ClusterId>,
        saved: HashSet<ClusterId>,
    ) {
        let mut live = self.live();
        live.session_on = on;
        live.session_only = only;
        live.saved_only = saved;
    }

    /// Whether a disconnect of `id` leaves its watch running: it is kept watching by its saved
    /// choice alone, as the manager last handled, and no choice for the session of it is still
    /// queued. Anything else ends its grant at once, as before.
    pub(crate) fn kept_by_saved_choice(&self, id: &str) -> bool {
        let live = self.live();
        live.saved_only.contains(id) && !live.session_queued.contains_key(id)
    }

    /// Ends the access `id`'s consent lent outside its watch, a set member's connection, now:
    /// what a disconnect ends of a cluster that stays watched. Its consent and its kept feed's
    /// access stay.
    pub(crate) fn end_foreground(&self, id: &str) {
        let live = self.live();
        if let Some(access) = live.members.get(id) {
            access.revoke();
        }
    }

    /// The saved choice of `id` turned off, before it is queued: its sign-in ends now, and a
    /// disconnect sent after it ends its grant too. Its
    /// port-forwards end too, unless a choice for the session keeps it watching (#962): they
    /// survive as for a cluster kept watching. While a choice for the session sent before is
    /// still queued, that is decided once it is handled
    /// ([`ClusterManager::set_session_keep_watching`]), so one that turns it on keeps them.
    pub(crate) fn saved_off(&self, forwards: &super::ForwardSignals, id: &str) {
        self.revoke(id);
        self.live().saved_only.remove(id);
        let ends = {
            let mut live = self.live();
            match live.session_queued.get(id).and_then(|queued| queued.back()) {
                Some(&last) => {
                    let running = forwards.of_cluster(id).into_iter().collect();
                    live.forwards_undecided
                        .entry(id.to_owned())
                        .or_default()
                        .push((last, running));
                    false
                }
                None => !live.session_on.contains(id),
            }
        };
        if ends {
            forwards.end_cluster(id);
        }
    }

    /// A choice for the session of `id` is sent, before it is queued.
    pub(crate) fn session_sent(&self, id: &str) {
        let mut live = self.live();
        live.last_session_sent += 1;
        let sent = live.last_session_sent;
        live.session_queued
            .entry(id.to_owned())
            .or_default()
            .push_back(sent);
    }

    /// Whether port-forward `forward` of `cluster` waits for the choices for the session queued
    /// before a saved Off ([`Self::saved_off`]): until they are handled, only that decides
    /// whether it ends for keep watching.
    pub(crate) fn forward_undecided(&self, cluster: &str, forward: u64) -> bool {
        self.live()
            .forwards_undecided
            .get(cluster)
            .is_some_and(|offs| offs.iter().any(|(_, ids)| ids.contains(&forward)))
    }

    /// The oldest choice for the session of `id` still queued was handled, and shared
    /// ([`Self::set_session_choices`]). The port-forwards of each saved Off that waited for it
    /// and nothing sent after it: whether they end is decided now.
    fn session_applied(&self, id: &str) -> Vec<u64> {
        let mut live = self.live();
        let Some(queued) = live.session_queued.get_mut(id) else {
            return Vec::new();
        };
        let Some(handled) = queued.pop_front() else {
            return Vec::new();
        };
        if queued.is_empty() {
            live.session_queued.remove(id);
        }
        let Some(offs) = live.forwards_undecided.get_mut(id) else {
            return Vec::new();
        };
        let mut decided = HashSet::new();
        offs.retain(|(waits_for, ids)| {
            let due = *waits_for <= handled;
            if due {
                decided.extend(ids.iter().copied());
            }
            !due
        });
        if offs.is_empty() {
            live.forwards_undecided.remove(id);
        }
        decided.into_iter().collect()
    }

    /// How many times `id`'s grant was ended so far.
    pub(crate) fn revocations(&self, id: &str) -> u64 {
        self.live().revocations.get(id).copied().unwrap_or_default()
    }

    /// Holds `consent` for `id` only if its grant was ended exactly `revocations` times so far,
    /// checked and held under one lock: an end that comes after finds it held. Whether it did.
    fn hold_if_current(&self, id: &str, consent: &Arc<PluginConsent>, revocations: u64) -> bool {
        let mut live = self.live();
        if live.quitting || live.revocations.get(id).copied().unwrap_or_default() != revocations {
            return false;
        }
        live.consents.insert(id.to_owned(), Arc::clone(consent));
        true
    }

    /// Each cluster `writes` turn on with a Settings row's sign-in switch, and how many times its
    /// grant was ended so far: taken when the save is asked for, so an Off sent after it, while
    /// it waits or is checked, refuses that consent.
    pub(crate) fn signed_revocations(&self, writes: &[SettingsWrite]) -> HashMap<ClusterId, u64> {
        let live = self.live();
        writes
            .iter()
            .filter_map(|write| match write {
                SettingsWrite::KeepWatching {
                    context,
                    on:
                        Some(KeepWatchingOn {
                            sign_in: Some(_), ..
                        }),
                } => Some((
                    context.clone(),
                    live.revocations.get(context).copied().unwrap_or_default(),
                )),
                _ => None,
            })
            .collect()
    }

    /// Forgets every consent but those the manager still has.
    fn keep_only(&self, held: &HashMap<ClusterId, Arc<PluginConsent>>) {
        self.live()
            .consents
            .retain(|id, consent| held.get(id).is_some_and(|kept| Arc::ptr_eq(kept, consent)));
    }

    fn admit(&self, id: &str, attempt: u64, access: &CredentialAccess) {
        let mut live = self.live();
        if live.quitting {
            access.revoke();
        }
        live.withdraw_canceled(id, access);
        live.feeds.insert(id.to_owned(), (attempt, access.clone()));
    }

    /// Holds a member connection's `access`, in place of the one before it, so that ending the
    /// consent or quitting ends it too.
    pub(crate) fn admit_member(&self, id: &str, access: &CredentialAccess) {
        let mut live = self.live();
        if live.quitting {
            access.revoke();
        }
        live.withdraw_canceled(id, access);
        live.members.insert(id.to_owned(), access.clone());
    }

    /// Ends every member connection's access made under consent, and kills their plugins.
    fn revoke_members(&self) {
        self.live()
            .members
            .values()
            .for_each(CredentialAccess::revoke);
    }

    fn release(&self, id: &str, attempt: u64) {
        let mut live = self.live();
        if live.feeds.get(id).is_some_and(|(at, _)| *at == attempt) {
            live.feeds.remove(id);
        }
    }

    /// One more plugin running, until the result is dropped.
    #[cfg(test)]
    pub(crate) fn track_for_tests(&self) -> crate::connection::policy::PluginRun {
        self.0.runs.track()
    }

    /// Notes that `id`'s background sign-in ended still waiting for its turn.
    #[cfg(any(test, feature = "test-support"))]
    fn note_waited_out(&self, id: &str) {
        self.live().waited_out.insert(id.to_owned());
    }

    /// Whether the manager has handled a background sign-in of `id` that ended at its deadline
    /// still waiting for its turn, so its plugin never started.
    #[cfg(any(test, feature = "test-support"))]
    pub(crate) fn waited_out_for_tests(&self, id: &str) -> bool {
        self.live().waited_out.contains(id)
    }
}

/// What a launch found in the files as they are now.
enum LaunchVerdict {
    Same,
    /// The files were read, and do not define what was agreed to.
    Changed,
    /// They define what was agreed to for this cluster, but no longer for another one of its
    /// sign-in queue, whose seal is ended.
    OtherChanged,
    /// Something could not be read, which confirms nothing.
    Unconfirmed,
}

/// Compares the file list the saved settings name, then the definition those files give, also of
/// the `others` of its sign-in queue.
fn launch_verdict(
    config: &LaunchFiles,
    context: &str,
    consent: &PluginConsent,
    others: &Sealed,
) -> LaunchVerdict {
    let Ok(settings) = crate::settings::load_settings(&config.settings_dir) else {
        return LaunchVerdict::Unconfirmed;
    };
    let listed =
        crate::kubeconfig::paths_for_settings(&config.base, &settings, config.home.as_deref());
    if listed != config.paths {
        return LaunchVerdict::Changed;
    }
    let loaded = crate::kubeconfig::load_folders(&config.paths, &config.base, &config.known);
    if !loaded.errors.is_empty() {
        return LaunchVerdict::Unconfirmed;
    }
    let holds = |context: &str, consent: &PluginConsent| {
        matches!(
            &sign_in_of(&loaded.merged, context),
            SignIn::Plugin(definition) if consent.verify(definition)
        )
    };
    if !holds(context, consent) {
        return LaunchVerdict::Changed;
    }
    match others.iter().find(|(id, seal)| !holds(id, seal)) {
        Some((_, seal)) => {
            seal.void();
            LaunchVerdict::OtherChanged
        }
        None => LaunchVerdict::Same,
    }
}

/// Clusters, each with the seal made over its definition and program.
pub(super) type Sealed = Vec<(ClusterId, Arc<PluginConsent>)>;

/// What the files the saved settings name give `context` now, for the selected cluster's run:
/// [`LaunchVerdict::Same`] only for the whole context definition `fingerprint` and the plugin
/// definition and program `seal` was made over. Unlike a consent's check, another file list is no
/// change by itself: only what defines the context counts. A file that could not be read is no
/// reason to refuse only when it comes after every file that gave something, so it can't shadow any part
/// of the definition; otherwise nothing is confirmed.
fn selected_verdict(
    config: &LaunchFiles,
    context: &str,
    fingerprint: u64,
    seal: &PluginConsent,
) -> LaunchVerdict {
    let Ok(settings) = crate::settings::load_settings(&config.settings_dir) else {
        return LaunchVerdict::Unconfirmed;
    };
    let listed =
        crate::kubeconfig::paths_for_settings(&config.base, &settings, config.home.as_deref());
    let loaded = crate::kubeconfig::load_folders(&listed, &config.base, &config.known);
    let at = |path: &PathBuf| loaded.paths.iter().position(|p| p == path);
    let giving = loaded.defines.iter().filter(|(path, _)| loaded.gives(path));
    let last_loaded = giving.filter_map(|(path, _)| at(path)).max();
    let shadows = loaded
        .errors
        .iter()
        .any(|(path, _)| at(path).is_none_or(|at| last_loaded.is_some_and(|last| at < last)));
    if shadows {
        return LaunchVerdict::Unconfirmed;
    }
    if cluster::context_fingerprint(&loaded.merged, context) != Some(fingerprint) {
        return LaunchVerdict::Changed;
    }
    match &sign_in_of(&loaded.merged, context) {
        SignIn::Plugin(definition) if seal.verify(definition) => LaunchVerdict::Same,
        _ => LaunchVerdict::Changed,
    }
}

/// The refusal of a selected cluster's start when its program could not be sealed.
const UNCHECKED: &str = "Flint could not check its sign-in command before running it";

/// A seal over `definition` and its program for a selected cluster's start, or why it must not
/// start. With nothing to seal nothing would start, and the refusal says why, naming the plugin.
/// A retry makes a new check, so one installed or made executable since then is sealed and run.
fn launch_seal(definition: &PluginDefinition) -> Result<Arc<PluginConsent>, String> {
    match definition.program_problem() {
        Some(ProgramProblem::Missing) => {
            return Err(crate::auth_plugin::PROGRAM_MISSING.to_owned());
        }
        Some(ProgramProblem::NotExecutable) => {
            let command = definition.program_command();
            return Err(crate::auth_plugin::not_executable(command));
        }
        Some(ProgramProblem::Directory) => {
            let command = definition.program_command();
            return Err(crate::auth_plugin::directory(command));
        }
        None => {}
    }
    PluginConsent::seal(definition)
        .map(Arc::new)
        .ok_or_else(|| UNCHECKED.to_owned())
}

/// Where a launch check reads the current definition from.
#[derive(Clone)]
struct LaunchFiles {
    paths: Vec<PathBuf>,
    base: Vec<PathBuf>,
    home: Option<PathBuf>,
    settings_dir: PathBuf,
    /// The files that gave something when they last loaded.
    known: HashSet<PathBuf>,
}

/// One watched cluster's connection and feed. Dropping it ends both, and kills its plugin.
struct KeptFeed {
    id: ClusterId,
    grants: KeptGrants,
    attempt: u64,
    /// The slot this connection was made for.
    generation: Option<u64>,
    fingerprint: Option<u64>,
    runs_plugin: bool,
    /// A detected file change ended its plugin: a failed connection says nothing of the sign-in.
    interrupted: bool,
    access: CredentialAccess,
    connecting: Option<AbortHandle>,
    feed: Option<Telemetry>,
    /// The connection's read client, once up. The slot's resource watches may read through it
    /// ([`ClusterManager::sync_warm_lists`]); it has no write client.
    client: Option<kube::Client>,
    /// What the connection was made with, for a recording's identity.
    identity: Option<crate::recordings::IdentityMaterial>,
    /// The definition its connection was started from, which labels the feed it leads to.
    pin: crate::recheck::ContextPin,
    /// For a connection signed in once from the cluster's home card
    /// ([`ClusterManager::start_kept_once`]): the seal of that click. While it holds, the
    /// cluster counts as watching; it ends with this feed and is never kept or saved.
    once: Option<Arc<PluginConsent>>,
}

impl Drop for KeptFeed {
    fn drop(&mut self) {
        self.access.revoke();
        self.grants.release(&self.id, self.attempt);
        if let Some(task) = self.connecting.take() {
            task.abort();
        }
    }
}

/// A choice of keep watching for the running session only (#962), with the route it was made
/// for: like a saved entry, it holds for that route alone, and a context pointed elsewhere drops
/// it. Never written.
#[derive(Debug, Clone, PartialEq, Eq)]
enum SessionChoice {
    On(String),
    Off(Option<String>),
}

impl SessionChoice {
    fn route(&self) -> Option<&str> {
        match self {
            SessionChoice::On(route) => Some(route),
            SessionChoice::Off(route) => route.as_deref(),
        }
    }
}

/// What the manager keeps for watched clusters.
pub(super) struct KeepWatch {
    feeds: HashMap<ClusterId, KeptFeed>,
    /// Stopped after a failure, until the person acts.
    stopped: HashMap<ClusterId, Option<u64>>,
    /// Of those stopped, the ones whose unattended sign-in was ended at its deadline: it may need
    /// a browser.
    out_of_time: HashSet<ClusterId>,
    /// Agreement to run a plugin. Nothing restores an entry removed from here but a new approval,
    /// or, once per run of the app, the consent saved with the cluster's entry
    /// ([`ClusterManager::sync_saved_sign_ins`]).
    consents: HashMap<ClusterId, Arc<PluginConsent>>,
    /// The saved consent ([`SavedSignIn`]) each held consent was read back from or written as. A
    /// saved one that no held consent stands for is removed from the settings.
    saved: HashMap<ClusterId, SavedSignIn>,
    /// Consents held for the saved choice, still to be written with their entries.
    unsaved: HashSet<ClusterId>,
    /// Clusters whose saved consent was read back once this run, or that held a consent: a saved
    /// one is never read back again, so one that could not be removed brings nothing back.
    restore_tried: HashSet<ClusterId>,
    /// Clusters whose saved consent is being read back.
    restoring: HashSet<ClusterId>,
    /// Saved consents whose removal failed, and when it is tried again: not on every pass.
    clear_retry: HashMap<(ClusterId, SavedSignIn), Instant>,
    /// [`KeptGrants::revocations`] of each cluster when its consent was held: a count that moved
    /// since says its grant was ended on purpose, which a quit does not do.
    held_revocations: HashMap<ClusterId, u64>,
    /// The newest offer of each cluster.
    offers: HashMap<ClusterId, PendingOffer>,
    /// The newest offer of each Settings row's background sign-in switch, used up by the Save
    /// that carries it ([`ClusterManager::check_keep_watching_writes`]).
    settings_offers: HashMap<ClusterId, PendingOffer>,
    /// The offer each consent given by a Settings save came from, while that consent holds: the
    /// same save asked again gets the same answer, not a refusal for an offer used up.
    settings_given: HashMap<ClusterId, OfferTicket>,
    /// Names definitions in views. Without one, no toggle can be turned on.
    view_key: Option<ViewKey>,
    /// Consent a confirmed change broke. It stays void even if the change is undone later.
    voided: HashSet<ClusterId>,
    /// Stopped by the person while the settings still list them, because the write failed or
    /// the settings could not be read.
    turned_off: HashSet<ClusterId>,
    /// Choices for the running session only, which win over the saved ones. Gone on quit.
    session: HashMap<ClusterId, SessionChoice>,
    /// The route each consent was given on ([`ClusterManager::hold_consent`]).
    consent_routes: HashMap<ClusterId, String>,
    grants: KeptGrants,
    retry_at: HashMap<ClusterId, Instant>,
    /// Why each kept cluster's latest background connection failed, for one that waits to try
    /// again ([`KeepWatchView::connect_failure`]), with the definition it failed on. Gone once a
    /// feed is up, or once the definition changes.
    failures: HashMap<ClusterId, (cluster::SafeErrorText, Option<u64>)>,
    /// Clusters whose latest kept connection only waited behind other plugin runs until its
    /// deadline, and that wait for their turn again ([`KeepWatchView::waiting_turn`]).
    queued_out: HashSet<ClusterId>,
    /// Clusters whose kept connection has had its turn to connect at least once this run. One
    /// still waiting for its first is not yet expected to be readable
    /// ([`KeepWatchView::waiting_turn`]).
    tried: HashSet<ClusterId>,
    next_attempt: u64,
    connects: Arc<Semaphore>,
    discovery_pace: Arc<DiscoveryPace>,
    shown: BTreeMap<ClusterId, KeepWatchView>,
    /// How each context signs in, for the load it was read from: this is asked on every message
    /// of the manager's loop, and working it out serializes the context's entries.
    sign_ins: Option<(Arc<LoadedKubeconfig>, SignIns)>,
}

/// How each context signs in.
type SignIns = HashMap<ClusterId, Arc<SignIn>>;

impl Default for KeepWatch {
    fn default() -> Self {
        KeepWatch {
            feeds: HashMap::new(),
            stopped: HashMap::new(),
            out_of_time: HashSet::new(),
            consents: HashMap::new(),
            saved: HashMap::new(),
            unsaved: HashSet::new(),
            restore_tried: HashSet::new(),
            restoring: HashSet::new(),
            clear_retry: HashMap::new(),
            held_revocations: HashMap::new(),
            offers: HashMap::new(),
            settings_offers: HashMap::new(),
            settings_given: HashMap::new(),
            view_key: ViewKey::new(),
            voided: HashSet::new(),
            turned_off: HashSet::new(),
            session: HashMap::new(),
            consent_routes: HashMap::new(),
            grants: KeptGrants::default(),
            retry_at: HashMap::new(),
            failures: HashMap::new(),
            queued_out: HashSet::new(),
            tried: HashSet::new(),
            next_attempt: 1,
            connects: Arc::new(Semaphore::new(CONCURRENT_CONNECTS)),
            discovery_pace: Arc::default(),
            shown: BTreeMap::new(),
            sign_ins: None,
        }
    }
}

impl KeepWatch {
    /// Ends `id`'s consent and kills its plugin, now.
    pub(super) fn grants_revoke(&self, id: &str) {
        self.grants.revoke(id);
    }

    /// Whether `id` holds a consent that was ended: no plugin runs under it again.
    pub(super) fn consent_ended(&self, id: &str) -> bool {
        self.consents
            .get(id)
            .is_some_and(|consent| consent.is_void())
    }

    /// Whether `id`'s board entry belongs to a feed here, or to its last values.
    pub(super) fn holds_board_entry(&self, id: &str) -> bool {
        self.stopped.contains_key(id) || self.feeds.get(id).is_some_and(|kept| kept.feed.is_some())
    }

    /// Whether `id`'s background sign-in failed and waits for the person.
    pub(super) fn stopped(&self, id: &str) -> bool {
        self.stopped.contains_key(id)
    }

    /// Whether a kept connection of `id` is up or being made.
    pub(super) fn has_feed(&self, id: &str) -> bool {
        self.feeds.contains_key(id)
    }

    /// The key views name definitions under.
    pub(super) fn view_key(&self) -> Option<&ViewKey> {
        self.view_key.as_ref()
    }

    pub(super) fn quitting(&self) -> bool {
        self.grants.quitting()
    }
}

impl ClusterManager {
    /// The grants, for [`crate::CoreHandle`] to end without going through the queue.
    pub(crate) fn kept_grants(&self) -> KeptGrants {
        self.keep.grants.clone()
    }

    /// The kubeconfig file list changed: what was agreed to was read from the old one. Ends every
    /// plugin grant and open approval before the new files are read.
    pub(super) fn retire_plugin_grants(&mut self) {
        for consent in self.keep.consents.values() {
            consent.void();
        }
        self.keep.offers.clear();
        self.keep.feeds.retain(|_, kept| !kept.runs_plugin);
        self.keep.grants.revoke_members();
        self.drop_member_sign_ins();
        self.void_broken_consents();
    }

    /// How `id` signs in on the current load. An answer read from an older load is never used.
    pub(super) fn sign_in(&self, id: &str) -> Arc<SignIn> {
        self.keep
            .sign_ins
            .as_ref()
            .filter(|(load, _)| Arc::ptr_eq(load, &self.kubeconfig))
            .and_then(|(_, known)| known.get(id).cloned())
            .unwrap_or_else(|| Arc::new(sign_in_of(&self.kubeconfig.merged, id)))
    }

    /// Reads every context's sign-in once per load.
    fn refresh_sign_ins(&mut self) {
        let current = self
            .keep
            .sign_ins
            .as_ref()
            .is_some_and(|(load, _)| Arc::ptr_eq(load, &self.kubeconfig));
        if current {
            return;
        }
        let known = self
            .clusters
            .iter()
            .map(|slot| {
                let id = slot.info.name.clone();
                let sign_in = Arc::new(sign_in_of(&self.kubeconfig.merged, &id));
                (id, sign_in)
            })
            .collect();
        self.keep.sign_ins = Some((Arc::clone(&self.kubeconfig), known));
    }

    /// The toggle's state for `id` now. One kept watching past [`MAX_WATCHED_CLUSTERS`] is off
    /// until a slot frees ([`Self::admitted`]): nothing runs for it, so nothing says it does.
    pub(super) fn keep_status(&self, id: &str) -> KeepWatching {
        if self.is_kept(id) && !self.admitted(id) {
            return KeepWatching::Off;
        }
        self.uncapped_status(id)
    }

    /// [`Self::keep_status`] leaving out the cap: what a change of definition is judged by, so a
    /// consent it broke stays void whether or not the cluster has a slot now.
    fn uncapped_status(&self, id: &str) -> KeepWatching {
        let Some(route) = self.kept_route(id) else {
            return KeepWatching::Off;
        };
        let Some(slot) = self.cluster(id) else {
            // Missing from a load that could not read every file says nothing about it.
            return if self.contexts.removed(id) {
                KeepWatching::NeedsConfirming
            } else {
                KeepWatching::Paused
            };
        };
        let shown = slot.info.server.as_deref();
        if self.paused(id) || self.unsettled(id) || !self.contexts.shown(id, shown).confirmed {
            return KeepWatching::Paused;
        }
        if slot.info.grant_server().as_deref() != Some(route) {
            return KeepWatching::NeedsConfirming;
        }
        // Signed in once from its home card: watching on that connection alone, until it ends.
        // Background consent a change voided stays void.
        if self.once_feed_holds(id) {
            return KeepWatching::Watching;
        }
        if self.keep.voided.contains(id) || self.moved.holds_watch(id) {
            return KeepWatching::NeedsConfirming;
        }
        let agreed = match &*self.sign_in(id) {
            SignIn::Static => !self.keep.consents.contains_key(id),
            SignIn::Plugin(definition) => self
                .consent_on(id, route)
                .is_some_and(|consent| consent.holds(definition)),
            SignIn::Provider | SignIn::Unknown => false,
        };
        if !agreed {
            KeepWatching::NeedsConfirming
        } else if self.keep.stopped.contains_key(id) {
            KeepWatching::SignInNeeded
        } else {
            KeepWatching::Watching
        }
    }

    /// Whether `id` has a kept feed signed in once from its home card that still stands for the
    /// slot, the definition and the program its click sealed.
    fn once_feed_holds(&self, id: &str) -> bool {
        let (Some(kept), Some(slot)) = (self.keep.feeds.get(id), self.cluster(id)) else {
            return false;
        };
        let Some(once) = &kept.once else {
            return false;
        };
        kept.fingerprint == slot.fingerprint
            && kept.generation == Some(slot.generation)
            && matches!(&*self.sign_in(id), SignIn::Plugin(definition) if once.holds(definition))
    }

    /// Whether `id`'s kept feed may run now and its slot needs none of its own: what starting
    /// one from a click asks before anything starts. A disconnect holds the slot alone: a
    /// cluster still kept watching after it is watched in the background.
    pub(super) fn kept_feed_room(&self, id: &str) -> bool {
        !self.keep.grants.quitting()
            && !self.member_serves_keep(id)
            && self.active.as_deref() != Some(id)
            && !self.wants_telemetry(id)
    }

    /// Whether `id` is watched and may be read now, selected or not.
    pub(super) fn keep_watching(&self, id: &str) -> bool {
        self.keep_status(id) == KeepWatching::Watching
    }

    /// Whether `id` needs a feed of its own: its slot has none and can't have one, or it was
    /// selected or opened in a set and its warm feed is handed over.
    fn wants_kept_feed(&self, id: &str) -> bool {
        self.kept_feed_allowed(id)
            && (self.kept_feed_handed_over(id)
                || (self.active.as_deref() != Some(id) && !self.wants_telemetry(id)))
    }

    /// Whether `id`'s keep watching is turned off for this session alone.
    pub(super) fn kept_off_for_session(&self, id: &str) -> bool {
        matches!(self.keep.session.get(id), Some(SessionChoice::Off(_)))
    }

    /// When `id`'s failed background connection is tried again, while it waits to.
    pub(super) fn kept_retry_at(&self, id: &str) -> Option<Instant> {
        self.keep.retry_at.get(id).copied()
    }

    /// Whether `id`'s unattended sign-in was ended at its deadline: it may need a browser.
    pub(super) fn keep_out_of_time(&self, id: &str) -> bool {
        self.keep.out_of_time.contains(id)
    }

    /// Whether a kept feed may run for `id` at all, disconnected or not. One already up goes on
    /// when its cluster joins a set; none is started for a member whose slot serves keep watching.
    pub(super) fn kept_feed_allowed(&self, id: &str) -> bool {
        !self.keep.grants.quitting()
            && self.keep_watching(id)
            && (self.current_kept_feed(id).is_some() || !self.member_serves_keep(id))
    }

    /// Whether `id` is selected or a member of the open set, and its kept feed, live on the slot
    /// and definition it was started for, serves it in place of a feed on the slot. Selecting a
    /// watched cluster or opening a set with it then lists nothing again and never shows it
    /// connecting, and leaving it keeps the same feed running. A connection still being made
    /// is not handed over, and a changed definition or ended consent drops the feed, so the slot
    /// starts one of its own. The feed has only a read client: writes still go through the slot.
    pub(super) fn kept_feed_handed_over(&self, id: &str) -> bool {
        self.wants_watches(id) && self.live_kept_feed(id).is_some()
    }

    /// The attempt number of `id`'s kept connection, if it has one, and whether it is up.
    pub(super) fn kept_attempt(&self, id: &str) -> Option<(u64, bool)> {
        let kept = self.keep.feeds.get(id)?;
        Some((kept.attempt, kept.feed.is_some()))
    }

    /// The attempt number of `id`'s kept connection, if it has one, and the access it runs under.
    pub(super) fn kept_access(&self, id: &str) -> Option<(u64, CredentialAccess)> {
        let kept = self.keep.feeds.get(id)?;
        Some((kept.attempt, kept.access.clone()))
    }

    /// Whether `id`'s kept feed is up and may run now.
    pub(super) fn kept_feed_up(&self, id: &str) -> bool {
        self.live_kept_feed(id).is_some()
    }

    /// `id`'s kept feed, if it is up on the slot and whole definition it was started for and may
    /// run now.
    fn live_kept_feed(&self, id: &str) -> Option<&KeptFeed> {
        self.current_kept_feed(id)
            .filter(|_| self.kept_feed_allowed(id))
    }

    /// `id`'s kept feed, if it is up on the slot and whole definition it was started for, whether
    /// or not it may still run.
    fn current_kept_feed(&self, id: &str) -> Option<&KeptFeed> {
        let slot = self.cluster(id);
        let fingerprint = slot.and_then(|slot| slot.fingerprint);
        let generation = slot.map(|slot| slot.generation);
        self.keep.feeds.get(id).filter(|kept| {
            kept.feed.is_some() && kept.fingerprint == fingerprint && kept.generation == generation
        })
    }

    /// The read client of `id`'s live kept feed ([`Self::live_kept_feed`]), with the attempt that
    /// made it. Reads only: the kept connection has no write client.
    pub(super) fn kept_read_client(&self, id: &str) -> Option<(u64, kube::Client)> {
        let kept = self.live_kept_feed(id)?;
        Some((kept.attempt, kept.client.clone()?))
    }

    /// [`Self::kept_read_client`] with what its connection was made with, if that can be told.
    pub(super) fn kept_recording_client(
        &self,
        id: &str,
    ) -> Option<(kube::Client, Option<crate::recordings::IdentityMaterial>)> {
        let kept = self.live_kept_feed(id)?;
        Some((kept.client.clone()?, kept.identity))
    }

    /// Whether `id` is a member of the open set with background sign-in consent that is up or
    /// still connecting. Its slot then connects under that consent and can serve keep watching, so
    /// no kept connection is started beside it. A kept feed already up when the set opened goes on
    /// instead ([`Self::kept_feed_allowed`]). A member waiting for a sign-in makes no connection,
    /// and leaving the set ends it: the kept feed takes over in both cases.
    fn member_serves_keep(&self, id: &str) -> bool {
        self.member_on_its_server(id)
            && self.member_consent(id).is_some()
            && self
                .members
                .get(id)
                .is_some_and(|member| !matches!(member.state(), MemberState::SignInNeeded { .. }))
    }

    /// Member `id`'s connection made under consent in the background failed. Like a kept feed's
    /// first failure, keep watching then waits for a sign-in, so no kept feed runs the plugin
    /// again until the person acts.
    pub(super) fn member_signed_out(&mut self, id: &str) {
        if self.keep_watching(id) && self.member_consent(id).is_some() {
            // The member's current access, whose run just failed.
            let out_of_time = self
                .cluster(id)
                .is_some_and(|slot| slot.access.unattended() && slot.access.ran_out_of_time());
            self.stop_kept(id, out_of_time);
        }
    }

    /// Whether no change of the kubeconfig files is waiting to be read.
    pub(super) fn definitions_settled(&self) -> bool {
        !self.change_queued() && !self.reader.busy(&self.kubeconfig_paths)
    }

    /// A kubeconfig file changed: no kept plugin runs until the new definitions are read, and one
    /// running now is killed. [`Self::sync_keep_watching`] lets those still agreed to go on.
    pub(super) fn suspend_kept_plugins(&mut self) {
        for kept in self.keep.feeds.values_mut() {
            if kept.runs_plugin {
                kept.interrupted = true;
                kept.access.set_role(Role::Paused);
            }
        }
        // A member's too. One still connecting ends: its result reports the ended consent, so
        // no token from before the read brings it up.
        for id in self.consented_members(true) {
            if let Some(slot) = self.cluster(&id) {
                slot.access.set_role(Role::Paused);
            }
        }
        // And one signed in once, from the set view or for a fleet run: its program stops until
        // the files are read.
        for id in self.signed_in_once_slots() {
            if let Some(slot) = self.cluster(&id) {
                slot.access.set_role(Role::Paused);
            }
        }
    }

    /// Members whose connection was made under consent: up, and also those still connecting
    /// with `connecting`.
    fn consented_members(&self, connecting: bool) -> Vec<ClusterId> {
        self.clusters
            .iter()
            .filter(|slot| {
                slot.access.unattended()
                    && self.members.contains_key(&slot.info.name)
                    && match slot.state {
                        ConnectionState::Connected(_) => true,
                        ConnectionState::Connecting => connecting,
                        _ => false,
                    }
            })
            .map(|slot| slot.info.name.clone())
            .collect()
    }

    /// Stops the feeds no longer wanted, starts those missing, and reports any change.
    pub(super) fn sync_keep_watching(&mut self) {
        self.refresh_sign_ins();
        self.void_broken_consents();
        self.end_unconsented_members();
        // Over the cap, a file edited by hand or a reload keeps and starts only the first ones.
        let mut watched = self.kept_clusters();
        watched.truncate(MAX_WATCHED_CLUSTERS);
        let running: Vec<ClusterId> = self.keep.feeds.keys().cloned().collect();
        for id in running {
            let slot = self.cluster(&id);
            let current = slot.and_then(|slot| slot.fingerprint);
            let generation = slot.map(|slot| slot.generation);
            let same =
                self.keep.feeds.get(&id).is_some_and(|kept| {
                    kept.fingerprint == current && kept.generation == generation
                });
            if !same || !self.wants_kept_feed(&id) || !watched.contains(&id) {
                self.keep.feeds.remove(&id);
            }
        }
        let settled = self.definitions_settled();
        if settled {
            for kept in self.keep.feeds.values().filter(|kept| kept.runs_plugin) {
                kept.access.set_role(Role::Background);
            }
            for id in self
                .consented_members(false)
                .into_iter()
                .chain(self.signed_in_once_slots())
            {
                if let Some(slot) = self.cluster(&id) {
                    slot.access.set_role(self.connection_role(&id));
                }
            }
        }
        self.keep
            .stopped
            .retain(|id, _| watched.iter().any(|name| name == id));
        // A failure, and the wait after it, hold only while the cluster still wants this kept
        // connection for the definition it failed on. One served by its slot or a set member,
        // paused or turned off says so by itself; a changed definition, such as a server fixed in
        // the files, says nothing of the old failure. Either way it is tried at once when it
        // wants the connection again.
        let ended: Vec<ClusterId> = self
            .keep
            .failures
            .iter()
            .filter(|(id, (_, failed_on))| {
                !watched.contains(*id)
                    || !self.wants_kept_feed(id)
                    || self.cluster(id).and_then(|slot| slot.fingerprint) != *failed_on
            })
            .map(|(id, _)| id.clone())
            .collect();
        for id in ended {
            self.keep.failures.remove(&id);
            self.keep.retry_at.remove(&id);
        }
        self.keep
            .queued_out
            .retain(|id| watched.iter().any(|name| name == id));
        let now = Instant::now();
        for id in &watched {
            let due = self.keep.retry_at.get(id).is_none_or(|at| now >= *at);
            if settled && due && !self.keep.feeds.contains_key(id) && self.wants_kept_feed(id) {
                self.keep.retry_at.remove(id);
                self.start_kept(id);
            }
        }
        self.sync_warm_lists();
        self.sync_fleet_connects();
        self.pump_sign_ins();
        self.publish_fleet_connects();
        self.publish_keep_watching();
    }

    /// Removes consent a confirmed definition no longer matches, or whose entry is gone, for
    /// good. A paused context is not judged: what it shows may only be a fallback.
    fn void_broken_consents(&mut self) {
        self.drop_moved_session_choices();
        // What is saved may have changed since: a save, a reload or a file edited by hand.
        self.share_session_choices();
        let unkept: Vec<ClusterId> = self
            .keep
            .consents
            .keys()
            .filter(|id| !self.is_kept(id))
            .cloned()
            .collect();
        for id in unkept {
            self.keep.consents.remove(&id);
        }
        let settings = &self.settings;
        // Unreadable settings hide every entry: what was turned off stays off once they are back.
        if self.settings_error.is_none() {
            self.keep
                .turned_off
                .retain(|id| settings.watched_cluster(id).is_some());
        }
        let clusters = &self.clusters;
        let moved: Vec<ClusterId> = self
            .keep
            .offers
            .iter()
            .filter(|(id, offer)| offer.routes != OfferRoutes::of(self, id))
            .map(|(id, _)| id.clone())
            .collect();
        for id in moved {
            self.keep.offers.remove(&id);
        }
        self.keep
            .offers
            .retain(|id, _| clusters.iter().any(|slot| slot.info.name == *id));
        self.keep
            .settings_offers
            .retain(|id, _| clusters.iter().any(|slot| slot.info.name == *id));
        let consents = &self.keep.consents;
        self.keep
            .settings_given
            .retain(|id, _| consents.contains_key(id));
        let broken: Vec<ClusterId> = self
            .keep
            .consents
            .iter()
            .filter(|(id, consent)| {
                consent.is_void() || self.uncapped_status(id) == KeepWatching::NeedsConfirming
            })
            .map(|(id, _)| id.clone())
            .collect();
        // A quit voids every consent: that is no change of the cluster, and its saved consent
        // stays for the next launch, which checks it again.
        let quitting = self.keep.grants.quitting();
        for id in broken {
            self.keep.consents.remove(&id);
            self.keep.offers.remove(&id);
            if !quitting {
                self.keep.voided.insert(id);
            }
        }
        self.keep.grants.keep_only(&self.keep.consents);
    }

    /// Asked right before each start of `id`'s plugin: the saved file list and the files as they
    /// are now must still define what was agreed to, whether or not a change has been noticed.
    /// A confirmed difference ends the consent at once, so undoing it later brings nothing back.
    pub(super) fn launch_check(&self, id: &str, consent: Arc<PluginConsent>) -> cluster::SendCheck {
        self.launch_check_among(id, consent, Vec::new())
    }

    /// [`Self::launch_check`] for a run of a sign-in queue with `others` in it: the same read of
    /// the files must still define each of them as sealed too. The seal of one it does not is
    /// ended, which ends the queue ([`Self::pump_sign_ins`]).
    pub(super) fn launch_check_among(
        &self,
        id: &str,
        consent: Arc<PluginConsent>,
        others: Sealed,
    ) -> cluster::SendCheck {
        let files = self.launch_files();
        let others = Arc::new(others);
        let context = id.to_owned();
        let wake = self.internal_tx.clone();
        cluster::SendCheck::new(move || {
            let (files, context, consent) = (files.clone(), context.clone(), consent.clone());
            let (wake, others) = (wake.clone(), Arc::clone(&others));
            Box::pin(async move {
                let judged = Arc::clone(&consent);
                let verdict = tokio::task::spawn_blocking(move || {
                    launch_verdict(&files, &context, &judged, &others)
                })
                .await
                .unwrap_or(LaunchVerdict::Unconfirmed);
                match verdict {
                    LaunchVerdict::Same => return Ok(()),
                    LaunchVerdict::Changed => {
                        consent.void();
                        let _ = wake.send(Internal::KeepWatchRetry);
                    }
                    LaunchVerdict::OtherChanged => {
                        let _ = wake.send(Internal::KeepWatchRetry);
                        return Err("another cluster of its sign-ins changed".to_owned());
                    }
                    LaunchVerdict::Unconfirmed => {}
                }
                Err("its definition is no longer the one confirmed".to_owned())
            })
        })
    }

    /// Where a launch check reads the current definition from.
    fn launch_files(&self) -> LaunchFiles {
        LaunchFiles {
            paths: self.kubeconfig_paths.clone(),
            base: self.config.kubeconfig_base.clone(),
            home: self.config.home.clone(),
            settings_dir: self.config.config_dir.clone(),
            known: self.contexts.files_that_mattered(),
        }
    }

    /// The check the selected cluster's plugin run asks once the sign-in slot came, right before
    /// it starts: the files as they are then must still give the context the whole definition
    /// (`fingerprint`) its attempt started on, and the same plugin definition and program
    /// ([`selected_verdict`]). A slot wait can be long, and the definition may change during it.
    /// Files that define something else do not matter. `None` for a cluster whose credential
    /// runs no plugin; anything that can't be confirmed refuses the start. While Flint's `PATH` is
    /// not known yet, the program is sealed the moment it is, before anything could start it.
    pub(super) fn selected_launch_check(&self, id: &str) -> Option<cluster::SendCheck> {
        let sign_in = self.sign_in(id);
        let SignIn::Plugin(definition) = &*sign_in else {
            return None;
        };
        let seal = if crate::env_path::pending() {
            let sign_in = Arc::clone(&sign_in);
            let sealing = tokio::spawn(async move {
                crate::env_path::settled().await;
                match &*sign_in {
                    SignIn::Plugin(definition) => launch_seal(definition),
                    _ => Err(UNCHECKED.to_owned()),
                }
            });
            async move { sealing.await.unwrap_or_else(|_| Err(UNCHECKED.to_owned())) }.boxed()
        } else {
            std::future::ready(launch_seal(definition)).boxed()
        }
        .shared();
        let fingerprint = self.cluster(id).and_then(|slot| slot.fingerprint);
        let (files, context) = (self.launch_files(), id.to_owned());
        Some(cluster::SendCheck::new(move || {
            let (files, context, seal) = (files.clone(), context.clone(), seal.clone());
            Box::pin(async move {
                let seal = seal.await?;
                let fingerprint = fingerprint.ok_or(UNCHECKED)?;
                let verdict = tokio::task::spawn_blocking(move || {
                    selected_verdict(&files, &context, fingerprint, &seal)
                })
                .await
                .unwrap_or(LaunchVerdict::Unconfirmed);
                match verdict {
                    LaunchVerdict::Same => Ok(()),
                    _ => Err("its definition changed while it waited; try again".to_owned()),
                }
            })
        }))
    }

    /// `id`'s background sign-in consent, if it holds for the definition shown now. A pause does
    /// not end it: a paused connection runs nothing anyway. Once its background sign-in failed it
    /// covers nothing until the person acts, so no path to a member's connection runs it again.
    pub(super) fn member_consent(&self, id: &str) -> Option<Arc<PluginConsent>> {
        if self.keep.stopped.contains_key(id) {
            return None;
        }
        let consent = self.keep.consents.get(id).filter(|c| !c.is_void())?;
        // Past the cap nothing runs in the background, a member's connection included.
        if !self.admitted(id) {
            return None;
        }
        // Given for the route keep watching was turned on for: another proxy is another route,
        // even before a pass of `sync_keep_watching` voids it.
        let route = self.kept_route(id)?;
        if self.cluster(id)?.info.grant_server().as_deref() != Some(route) {
            return None;
        }
        // And the route it was given on: one given for the saved route does not carry over to
        // the session's choice on another, nor back.
        self.consent_on(id, route)?;
        match &*self.sign_in(id) {
            SignIn::Plugin(definition) if consent.holds(definition) => Some(Arc::clone(consent)),
            _ => None,
        }
    }

    /// A seal over `id`'s plugin definition and the program it runs now, if `shown` names that
    /// definition in a view ([`KeepWatchView::shown_sign_in`]): what a view showed is what runs.
    pub(super) fn seal_shown_plugin(&self, id: &str, shown: u64) -> Result<PluginConsent, String> {
        let sign_in = self.sign_in(id);
        let SignIn::Plugin(definition) = &*sign_in else {
            return Err(format!("\"{id}\" does not sign in through a command."));
        };
        if self.keep.view_key.as_ref().map(|key| key.name(definition)) != Some(shown) {
            return Err(format!(
                "\"{id}\" changed. Check its sign-in and try again."
            ));
        }
        PluginConsent::seal(definition)
            .ok_or_else(|| "Flint could not record this choice.".to_owned())
    }

    /// Access for a connection of running-set member `id` made in the background under
    /// `consent`: the keep-watching rules, with the same launch check and plugin count as a
    /// kept feed, and ended with that consent. It stays allowed while the member is selected.
    pub(super) fn member_access(
        &self,
        id: &str,
        attempt: u64,
        consent: Arc<PluginConsent>,
    ) -> CredentialAccess {
        let failed = self.internal_tx.clone();
        let cluster = id.to_owned();
        let access = CredentialAccess::consented_member(
            Arc::new(move || {
                let _ = failed.send(Internal::MemberCredentialFailed {
                    cluster: cluster.clone(),
                    attempt,
                });
            }),
            Some(self.launch_check(id, consent)),
            self.keep.grants.0.runs.clone(),
        );
        self.keep.grants.admit_member(id, &access);
        access
    }

    /// Ends the connections members made under a consent that no longer holds: turned off,
    /// voided by a change, or gone with its entry.
    fn end_unconsented_members(&mut self) {
        let mut ended = self.consented_members(true);
        ended.retain(|id| self.member_consent(id).is_none());
        let now = Instant::now();
        for id in ended {
            // Ended here whatever the credential shows now: one that no longer runs a command
            // is not demoted below, and its access would otherwise go on.
            if let Some(slot) = self.cluster(&id) {
                slot.access.revoke();
            }
            if self.active.as_deref() == Some(id.as_str()) {
                self.reconnect_selected(&id);
            } else {
                self.demote_member(&id, now);
            }
        }
    }

    /// A new kept connection's attempt number.
    pub(super) fn next_kept_attempt(&mut self) -> u64 {
        let attempt = self.keep.next_attempt;
        self.keep.next_attempt += 1;
        attempt
    }

    fn start_kept(&mut self, id: &str) {
        let attempt = self.next_kept_attempt();
        let runs_plugin = matches!(&*self.sign_in(id), SignIn::Plugin(_));
        let check = self
            .kept_route(id)
            .and_then(|route| self.consent_on(id, route))
            .filter(|_| runs_plugin)
            .map(|consent| self.launch_check(id, Arc::clone(consent)));
        let failed = self.internal_tx.clone();
        let cluster_name = id.to_owned();
        let access = CredentialAccess::consented(
            Arc::new(move || {
                let _ = failed.send(Internal::KeepWatchFailed {
                    cluster: cluster_name.clone(),
                    attempt,
                });
            }),
            check,
            self.keep.grants.0.runs.clone(),
        );
        self.launch_kept(id, attempt, access, None);
    }

    /// Starts `id`'s kept connection, attempt `attempt`, under `access`, with no input for its
    /// program. `once` is the seal of a click that signs it in once ([`KeptFeed::once`]), with
    /// the count of `id`'s ended grants at the click: one ended since, even by a request still
    /// queued, ends this access before anything starts.
    pub(super) fn launch_kept(
        &mut self,
        id: &str,
        attempt: u64,
        access: CredentialAccess,
        once: Option<(Arc<PluginConsent>, u64)>,
    ) {
        let runs_plugin = matches!(&*self.sign_in(id), SignIn::Plugin(_));
        self.keep.grants.admit(id, attempt, &access);
        // After the admission: an end of the grant from now on finds this access there.
        if once
            .as_ref()
            .is_some_and(|(_, revoked)| self.keep.grants.revocations(id) != *revoked)
        {
            access.revoke();
        }
        let once = once.map(|(consent, _)| consent);
        let mut kubeconfig = self.kubeconfig.merged.clone();
        cluster::disable_interactive_exec(&mut kubeconfig);
        let proxy_generation = self.kubeconfig.proxy_generation;
        // Read with the config it connects from: the connection may finish after a reload.
        let shown = self.cluster(id).and_then(|slot| slot.info.server.clone());
        let pin = self.contexts.pin(id, shown.as_deref());
        let (name, task_access) = (id.to_owned(), access.clone());
        // A Sign in click's connection takes no permit: queued behind kept connections waiting
        // for theirs, it would not reach the sign-in slot, which goes ahead of them.
        let connects = (!access.signed_in_once_access()).then(|| Arc::clone(&self.keep.connects));
        let internal = self.internal_tx.clone();
        let task = tokio::spawn(async move {
            let _turn = match connects {
                Some(connects) => match connects.acquire_owned().await {
                    Ok(permit) => Some(permit),
                    Err(_) => return,
                },
                None => None,
            };
            let _ = internal.send(Internal::KeepWatchStarted {
                cluster: name.clone(),
                attempt,
            });
            // Under the proxy setting this load chose its routes with.
            let result = crate::connection::proxy::pinned_to(
                proxy_generation,
                cluster::connect_read_only_with_policy(
                    &kubeconfig,
                    &name,
                    cluster::CONNECT_TIMEOUT,
                    &task_access,
                ),
            )
            .await
            .map_err(|error| KeptConnectError {
                sign_in: super::running_set::needs_sign_in(&error),
                reason: error.summary(),
            });
            let _ = internal.send(Internal::KeepWatchConnected {
                cluster: name,
                attempt,
                result,
            });
        });
        let fingerprint = self.cluster(id).and_then(|slot| slot.fingerprint);
        let generation = self.cluster(id).map(|slot| slot.generation);
        self.keep.feeds.insert(
            id.to_owned(),
            KeptFeed {
                id: id.to_owned(),
                grants: self.keep.grants.clone(),
                attempt,
                generation,
                fingerprint,
                runs_plugin,
                interrupted: false,
                access,
                connecting: Some(task.abort_handle()),
                feed: None,
                client: None,
                identity: None,
                pin,
                once,
            },
        );
    }

    /// Gives each background feed its problem waits.
    pub(super) fn apply_kept_problem_waits(&self) {
        for (id, kept) in &self.keep.feeds {
            if let Some(feed) = &kept.feed {
                feed.set_waits(self.problem_waits(id));
            }
        }
    }

    /// A background connection finished. A plugin's cluster never retries by itself, unless its
    /// sign-in only waited behind others' until its deadline: its plugin never ran.
    pub(super) fn kept_connected(
        &mut self,
        id: &str,
        attempt: u64,
        result: Result<
            (kube::Client, Option<crate::recordings::IdentityMaterial>),
            KeptConnectError,
        >,
    ) {
        let waits = self.problem_waits(id);
        let current = self.cluster(id).and_then(|slot| slot.fingerprint);
        let hours = self.history_hours(id);
        let Some(kept) = self.keep.feeds.get_mut(id) else {
            return;
        };
        if kept.attempt != attempt {
            return;
        }
        kept.connecting = None;
        if let Err(error) = &result {
            let interrupted = kept.interrupted;
            let unread =
                (!error.sign_in && kept.access.credential_given()).then(|| error.reason.clone());
            self.queued_connect_failed(id, attempt, interrupted, unread);
        }
        let Some(kept) = self.keep.feeds.get_mut(id) else {
            return;
        };
        match result {
            Ok((client, identity)) => {
                self.keep.failures.remove(id);
                self.keep.queued_out.remove(id);
                kept.identity = identity;
                let target = cluster::Target::of(&self.kubeconfig.merged, id);
                let requests = self
                    .telemetry
                    .request_gate(reads_token_file(&self.kubeconfig.merged, id));
                // The cluster's history, which the slot's feed may have written until now. A
                // connection made for a definition the slot no longer has writes into none: the
                // next sync drops it.
                let fingerprint = kept.fingerprint.filter(|print| current == Some(*print));
                // One the person asked for from Home works: the background sign-in no longer
                // waits for that, and a set with the cluster does not ask again. One made in the
                // background is no act of the person.
                if fingerprint.is_some() && kept.access.signed_in_once_access() {
                    self.keep.stopped.remove(id);
                }
                let trends = self.histories.store(id, fingerprint);
                super::history::set_hours(&trends, hours);
                let discovery = KeptDiscovery {
                    client: client.clone(),
                    requests: requests.clone(),
                    grant: kept.access.grant(CredentialSource::Plugin),
                    pace: Arc::clone(&self.keep.discovery_pace),
                };
                kept.client = Some(client.clone());
                let mut feed = Telemetry::start(
                    id.into(),
                    client,
                    target,
                    Arc::clone(&trends),
                    self.telemetry_timing,
                    requests,
                    waits,
                    self.telemetry.side_demand(id),
                    self.telemetry.suppressions.feed(kept.pin.server()),
                );
                // A slot gone by now has no generation a summary could match.
                let generation = kept.generation.unwrap_or(u64::MAX);
                self.telemetry.publish_kept(
                    id,
                    generation,
                    kept.pin.clone(),
                    &mut feed,
                    trends,
                    discovery,
                );
                kept.feed = Some(feed);
            }
            // A sign-in that only waited behind others ran nothing: it is tried again below.
            Err(error)
                if !kept.interrupted
                    && !kept.access.waited_out()
                    && (error.sign_in || kept.runs_plugin) =>
            {
                let out_of_time = kept.access.ran_out_of_time();
                self.stop_kept(id, out_of_time);
                self.hold_pending_member(id);
            }
            // A kubeconfig change ended its plugin, which says nothing of the sign-in. The next
            // sync starts it again once the files are read, only if its consent still holds for
            // what they define now: no wait, so a launch's first read of the files, which the
            // watcher asks for as it starts, does not keep a watched cluster unread for a minute.
            Err(_) if kept.interrupted => {
                self.keep.feeds.remove(id);
            }
            // Its sign-in waited behind other plugin runs until its deadline and never started:
            // nothing of the cluster was tried, so it takes its turn again at the next sync, with
            // no wait. The run still waits in the queue and is checked against its consent right
            // before it starts, and each such wait lasts the whole deadline, so this never loops.
            Err(_) if kept.access.waited_out() => {
                #[cfg(any(test, feature = "test-support"))]
                self.keep.grants.note_waited_out(id);
                self.keep.feeds.remove(id);
                self.keep.failures.remove(id);
                self.keep.queued_out.insert(id.to_owned());
            }
            Err(error) => {
                let failed_on = kept.fingerprint;
                self.keep.feeds.remove(id);
                self.keep.queued_out.remove(id);
                self.keep
                    .failures
                    .insert(id.to_owned(), (error.reason, failed_on));
                self.keep
                    .retry_at
                    .insert(id.to_owned(), Instant::now() + RETRY_AFTER);
                let internal = self.internal_tx.clone();
                tokio::spawn(async move {
                    tokio::time::sleep(RETRY_AFTER).await;
                    let _ = internal.send(Internal::KeepWatchRetry);
                });
            }
        }
    }

    /// Attempt `attempt` of `id`'s kept connection had its turn and started connecting.
    pub(super) fn kept_started(&mut self, id: &str, attempt: u64) {
        if self
            .keep
            .feeds
            .get(id)
            .is_some_and(|kept| kept.attempt == attempt)
        {
            self.keep.tried.insert(id.to_owned());
        }
    }

    /// Whether `id`'s kept connection is waiting for its first turn to connect this run, behind
    /// others: nothing has tried to reach it yet.
    pub(super) fn waiting_turn(&self, id: &str) -> bool {
        self.keep.feeds.get(id).is_some_and(|kept| {
            kept.connecting.is_some()
                && (!self.keep.tried.contains(id)
                    // A retry after its sign-in only waited behind others waits again, until its
                    // program starts.
                    || (self.keep.queued_out.contains(id) && !kept.access.launched()))
        })
    }

    /// Why `id`'s latest background connection failed, while it is kept watching with no feed
    /// up and waits to try again: a feed that came up since, or a stop, clears it.
    pub(super) fn connect_failure(
        &self,
        id: &str,
        status: KeepWatching,
    ) -> Option<&cluster::SafeErrorText> {
        let fed = self
            .keep
            .feeds
            .get(id)
            .is_some_and(|kept| kept.feed.is_some());
        (status == KeepWatching::Watching && !fed)
            .then(|| self.keep.failures.get(id).map(|(why, _)| why))
            .flatten()
    }

    /// The credential of attempt `attempt` failed or was refused. A feed handed over to the
    /// selected cluster only ends: the slot's foreground connection, which works on its own,
    /// starts a feed in its place, so alerts go on and keep watching stays on. The same for a set
    /// member whose slot can be read; with no such connection, the member waits for a sign-in too
    /// ([`Self::hold_pending_member`]). Leaving the cluster starts a kept feed again, and a failure
    /// then waits for a sign-in as usual.
    pub(super) fn kept_failed(&mut self, id: &str, attempt: u64) {
        if self
            .keep
            .feeds
            .get(id)
            .is_none_or(|kept| kept.attempt != attempt)
        {
            return;
        }
        let slot_takes_over = self.active.as_deref() == Some(id) || self.can_read_slot(id);
        if slot_takes_over && self.kept_feed_handed_over(id) {
            self.keep.feeds.remove(id);
        } else {
            let out_of_time = self
                .keep
                .feeds
                .get(id)
                .is_some_and(|kept| kept.access.ran_out_of_time());
            self.stop_kept(id, out_of_time);
            self.hold_pending_member(id);
        }
    }

    /// Ends `id`'s kept feed signed in once from its home card if its program has not started
    /// (its run still waits for the sign-in slot), and leaves the cluster waiting for a sign-in,
    /// with nothing counted as failed. `Some(true)` if it did, `Some(false)` if its program had
    /// already started (decided with the start, [`CredentialAccess::withdraw`]), `None` without
    /// such a feed.
    pub(super) fn cancel_kept_sign_in(&mut self, id: &str) -> Option<bool> {
        let kept = self.keep.feeds.get(id).filter(|kept| kept.once.is_some())?;
        if !kept.access.withdraw() {
            return Some(false);
        }
        kept.access.revoke();
        if self.keep.stopped.contains_key(id) {
            self.keep.feeds.remove(id);
        } else {
            self.stop_kept(id, false);
        }
        Some(true)
    }

    /// Stops `id` until the person acts, keeping its last values in memory, marked with their age.
    /// `out_of_time`: the access that failed ran out of time in a background sign-in, read from
    /// that access alone, so an older one's says nothing of this failure.
    fn stop_kept(&mut self, id: &str, out_of_time: bool) {
        self.telemetry.hold(id);
        self.keep.failures.remove(id);
        self.keep.queued_out.remove(id);
        let fingerprint = self.cluster(id).and_then(|slot| slot.fingerprint);
        self.keep.stopped.insert(id.to_owned(), fingerprint);
        if out_of_time {
            self.keep.out_of_time.insert(id.to_owned());
        } else {
            self.keep.out_of_time.remove(id);
        }
        self.keep.feeds.remove(id);
        self.drop_stale_warm_lists(id);
    }

    /// The person selected `id`, which is acting on a stopped watch.
    pub(super) fn keep_watching_acted_on(&mut self, id: &str) {
        self.keep.stopped.remove(id);
        self.keep.retry_at.remove(id);
        self.keep.failures.remove(id);
    }

    /// Turns watching off (`None`), at once and whether or not the settings can be written, or on
    /// for a credential that runs nothing, on the definition `shown`.
    pub(super) async fn set_keep_watching(&mut self, id: ClusterId, shown: Option<u64>) {
        let Some(shown) = shown else {
            // Before the settings write below: nothing reads through the kept connection after.
            self.stop_keep_watching_now(&id);
            let name = id.clone();
            self.write_settings("keep watching", move |dir| {
                crate::settings::set_watched_cluster(dir, &name, None)
            })
            .await;
            self.stopped_keep_watching_written(&id);
            return;
        };
        let entry = match self.watch_entry(&id, shown, true) {
            Ok(entry) => entry,
            Err(why) => {
                self.emit(Event::Error(why));
                return;
            }
        };
        self.save_watched(id, entry, None).await;
    }

    /// Stops `id`'s watch at once, whether or not its entry can then be removed: no feed, offer
    /// or consent is left, and it stays off until [`Self::stopped_keep_watching_written`]. A
    /// choice for the session still decides whether it is kept watching, but its consent ended
    /// with the grant ([`crate::CoreHandle::send`]): a sign-in command runs again only once its
    /// background sign-in is turned on again.
    fn stop_keep_watching_now(&mut self, id: &ClusterId) {
        self.end_kept_now(id);
        self.keep.turned_off.insert(id.clone());
        // A slot feed left running for keep watching stops with it, before the settings write.
        self.stop_unwanted_telemetry();
    }

    /// Ends `id`'s feed, offer and consent at once.
    fn end_kept_now(&mut self, id: &str) {
        self.keep.consents.remove(id);
        self.keep.offers.remove(id);
        self.keep.settings_offers.remove(id);
        self.keep.settings_given.remove(id);
        self.keep.feeds.remove(id);
        self.drop_stale_warm_lists(id);
        self.keep_watching_acted_on(id);
        self.keep.voided.remove(id);
    }

    /// After the write that removes `id`'s entry: once it is gone, nothing holds it off.
    fn stopped_keep_watching_written(&mut self, id: &str) {
        if self.settings.watched_cluster(id).is_none() {
            self.keep.turned_off.remove(id);
        }
    }

    /// Before the write that adds `id`'s entry: a stop or a turn-off before it no longer counts.
    fn starting_keep_watching(&mut self, id: &str) {
        self.moved.lift_watch(id);
        self.keep_watching_acted_on(id);
        self.keep.voided.remove(id);
        self.keep.turned_off.remove(id);
    }

    /// Checks the keep-watching writes of a Settings save ([`SettingsWrite::KeepWatching`]) as
    /// the overview's toggle is checked: each turned on must still be the definition and server
    /// it was asked on and be one Flint can watch, and the clusters watched once the save is in
    /// may not pass [`MAX_WATCHED_CLUSTERS`]. A save that turns one on may not also change the
    /// kubeconfig files, since it was checked against the definitions the files give now. A
    /// row's background sign-in switch ([`KeepWatchingOn::sign_in`]) must still be the newest
    /// offer, over the same definition, server and program: the program is read again here, so
    /// a replaced one refuses. Its grant may not have been ended since the save was asked for:
    /// `revoked` holds [`KeptGrants::revocations`] then ([`KeptGrants::signed_revocations`]).
    /// The same consent asked again once given, by a save retried, is answered as before. `Err`
    /// refuses the whole save, and has no other effect; `Ok` holds the consents to give once it
    /// is written ([`Self::wrote_keep_watching`]), the offers they came from used up.
    pub(super) async fn check_keep_watching_writes(
        &mut self,
        writes: &[SettingsWrite],
        revoked: &HashMap<ClusterId, u64>,
    ) -> Result<Vec<SettingsConsent>, String> {
        self.void_broken_consents();
        let mut kept: HashSet<&str> = self
            .settings
            .watched_clusters
            .iter()
            .map(|entry| entry.context.as_str())
            .collect();
        let mut turns_on = false;
        let mut signs_in = Vec::new();
        for write in writes {
            let SettingsWrite::KeepWatching { context, on } = write else {
                continue;
            };
            match on {
                None => {
                    kept.remove(context.as_str());
                }
                Some(on) => {
                    turns_on = true;
                    let entry = self.settings_entry(context, on)?;
                    if let Some(approval) = &on.sign_in {
                        let asked = revoked
                            .get(context)
                            .copied()
                            .filter(|asked| *asked == self.keep.grants.revocations(context))
                            .ok_or_else(|| sign_in_again(context))?;
                        if self.settings_offer_holds(context, on, approval)? {
                            signs_in.push((entry, asked));
                        }
                    }
                    kept.insert(context.as_str());
                }
            }
        }
        // The session's choices win over what is saved, and count toward the cap too.
        for (id, choice) in &self.keep.session {
            match choice {
                SessionChoice::On(_) => kept.insert(id.as_str()),
                SessionChoice::Off(_) => kept.remove(id.as_str()),
            };
        }
        if turns_on && kept.len() > MAX_WATCHED_CLUSTERS {
            return Err(too_many_watched());
        }
        if turns_on && self.moves_kubeconfig(writes) {
            return Err("Save the kubeconfig files first, then turn on Keep watching.".to_owned());
        }
        if signs_in.is_empty() {
            return Ok(Vec::new());
        }
        // Nothing is used up until every check above passed: a refused save changes nothing.
        let mut sealed = Vec::new();
        for (entry, asked) in signs_in {
            let Some(offer) = self.keep.settings_offers.remove(&entry.context) else {
                return Err(sign_in_again(&entry.context));
            };
            let sign_in = self.sign_in(&entry.context);
            sealed.push((entry, asked, offer, sign_in));
        }
        // The program is read off the manager's thread; an unchanged one is not read again.
        let verified = tokio::task::spawn_blocking(move || {
            sealed
                .into_iter()
                .map(|(entry, asked, offer, sign_in)| {
                    let same = matches!(
                        &*sign_in,
                        SignIn::Plugin(definition) if offer.consent.verify(definition)
                    );
                    (entry, asked, offer, same)
                })
                .collect::<Vec<_>>()
        })
        .await
        .map_err(|_| "Flint could not check the sign-in command.".to_owned())?;
        let mut consents = Vec::new();
        for (entry, asked, offer, same) in verified {
            // Ended while the program was read: the later choice wins.
            if !same || self.keep.grants.revocations(&entry.context) != asked {
                return Err(sign_in_again(&entry.context));
            }
            consents.push(SettingsConsent {
                revocations: asked,
                paths: self.kubeconfig_paths.clone(),
                ticket: offer.ticket,
                entry,
                consent: offer.consent,
            });
        }
        Ok(consents)
    }

    /// Whether the newest offer of `id`'s Settings switch is `approval`, over the definition and
    /// server `on` was asked on, and its seal still holds for the definition shown now: `true`.
    /// `false` when that offer was already given by a save written before, whose consent and
    /// entry still hold: a save asked again gets the same answer.
    fn settings_offer_holds(
        &self,
        id: &str,
        on: &KeepWatchingOn,
        approval: &PluginApproval,
    ) -> Result<bool, String> {
        if approval.context != id {
            return Err(sign_in_again(id));
        }
        let Some(offer) = self
            .keep
            .settings_offers
            .get(id)
            .filter(|offer| offer.ticket == approval.ticket)
        else {
            let given = self.keep.settings_given.get(id) == Some(&approval.ticket)
                && self.keep.consents.contains_key(id)
                && self
                    .settings
                    .watched_cluster(id)
                    .is_some_and(|entry| entry.server == on.server);
            return if given {
                Ok(false)
            } else {
                Err(sign_in_again(id))
            };
        };
        if offer.fingerprint != Some(on.definition) || offer.server != on.server {
            return Err(sign_in_again(id));
        }
        match &*self.sign_in(id) {
            SignIn::Plugin(definition) if offer.consent.holds(definition) => Ok(true),
            _ => Err(sign_in_again(id)),
        }
    }

    /// A Settings save refused before anything of it was written: what it turned off is still
    /// turned off, as the toggle's Off is whether or not its write lands. Its grant was already
    /// ended ([`crate::CoreHandle::write_settings`]); its feed stops too, and it stays off until
    /// its entry is gone.
    pub(super) fn refused_keep_watching(&mut self, writes: &[SettingsWrite]) {
        for write in writes {
            if let SettingsWrite::KeepWatching { context, on: None } = write {
                self.stop_keep_watching_now(context);
                self.stopped_keep_watching_written(context);
            }
        }
    }

    /// Whether saving `writes` would change the kubeconfig files read.
    fn moves_kubeconfig(&self, writes: &[SettingsWrite]) -> bool {
        let mut after = (*self.settings).clone();
        for write in writes {
            write.apply(&mut after);
        }
        crate::kubeconfig::paths_for_settings(
            &self.config.kubeconfig_base,
            &after,
            self.config.home.as_deref(),
        ) != self.kubeconfig_paths
    }

    /// An offer for `id`'s background sign-in from a Settings row's switch, if `shown` still
    /// names its definition and nothing but the cap refuses it, which its Save counts. It seals
    /// the definition and the program it runs now, as the overview's toggle does; nothing runs
    /// until a Save carrying it writes the entry. Replaces any earlier one.
    pub(super) fn offer_settings_sign_in(
        &mut self,
        id: &str,
        shown: u64,
    ) -> Result<PluginOffer, String> {
        self.void_broken_consents();
        self.keep.settings_offers.remove(id);
        let Some(slot) = self.cluster(id) else {
            return Err(format!("cluster \"{id}\" no longer exists"));
        };
        let fingerprint = slot.fingerprint;
        let Some(server) = slot.info.grant_server() else {
            return Err(format!("\"{id}\" names no server."));
        };
        if let Some(why) = self.watch_refusal(id) {
            return Err(why);
        }
        let consent = self.seal_shown_plugin(id, shown)?;
        let ticket =
            OfferTicket::new().ok_or_else(|| "Flint could not record this choice.".to_owned())?;
        self.keep.settings_offers.insert(
            id.to_owned(),
            PendingOffer {
                ticket: ticket.clone(),
                consent,
                fingerprint,
                server,
                origin: ApprovalOrigin::Saved,
                revocations: self.keep.grants.revocations(id),
                saved: None,
                routes: OfferRoutes::of(self, id),
            },
        );
        Ok(PluginOffer {
            context: id.to_owned(),
            ticket,
        })
    }

    /// Before a checked Settings save is written: clusters it turns off stop at once, as the
    /// toggle stops them, and those it turns on may start once their entry is in.
    pub(super) fn writing_keep_watching(&mut self, writes: &[SettingsWrite]) {
        for write in writes {
            if let SettingsWrite::KeepWatching { context, on } = write {
                match on {
                    None => self.stop_keep_watching_now(context),
                    Some(_) => self.starting_keep_watching(context),
                }
            }
        }
    }

    /// After a Settings save, `written` or not: a cluster it turned off stays off until its
    /// entry is gone, and each of `consents` is given only if the save wrote its entry, its grant
    /// was not ended meanwhile, and the kubeconfig files are the ones it was checked against.
    pub(super) fn wrote_keep_watching(
        &mut self,
        writes: &[SettingsWrite],
        consents: Vec<SettingsConsent>,
        written: bool,
    ) {
        for write in writes {
            if let SettingsWrite::KeepWatching { context, on: None } = write {
                self.stopped_keep_watching_written(context);
            }
        }
        if !written {
            return;
        }
        for given in consents {
            let saved = self
                .settings
                .watched_cluster(&given.entry.context)
                .is_some_and(|entry| entry.same_route(&given.entry));
            // Off for the session wins over the saved choice: nothing is held for it.
            if !saved || self.kubeconfig_paths != given.paths || !self.is_kept(&given.entry.context)
            {
                continue;
            }
            // Checked under the grants' lock, so an Off sent from now on finds it held and ends it.
            let id = given.entry.context;
            if self.hold_consent(&id, &given.entry.server, given.consent, given.revocations) {
                // Given for the saved choice: saved with the entry ([`Self::sync_saved_sign_ins`]).
                self.keep.unsaved.insert(id.clone());
                self.keep.settings_given.insert(id, given.ticket);
            }
        }
    }

    /// The entry for turning `id` on from Settings, if it still has exactly the definition and
    /// server `on` was asked on and nothing but the cap refuses it, which the caller counts.
    fn settings_entry(&self, id: &str, on: &KeepWatchingOn) -> Result<WatchedCluster, String> {
        let Some(slot) = self.cluster(id) else {
            return Err(format!("cluster \"{id}\" no longer exists"));
        };
        if slot.fingerprint != Some(on.definition)
            || slot.info.grant_server().as_deref() != Some(on.server.as_str())
        {
            return Err(format!(
                "\"{id}\" changed since Keep watching was turned on. Turn it on again."
            ));
        }
        if let Some(why) = self.watch_refusal(id) {
            return Err(why);
        }
        Ok(WatchedCluster::new(id, on.server.clone()))
    }

    /// Writes `id`'s entry, and holds `consent` only if the entry is there afterwards and its
    /// grant was ended exactly the count it carries so far ([`KeptGrants::hold_if_current`]).
    async fn save_watched(
        &mut self,
        id: ClusterId,
        entry: WatchedCluster,
        consent: Option<(PluginConsent, u64)>,
    ) {
        self.starting_keep_watching(&id);
        let server = entry.server.clone();
        let name = id.clone();
        self.write_settings("keep watching", move |dir| {
            crate::settings::set_watched_cluster(dir, &name, Some(entry))
        })
        .await;
        let saved = self
            .settings
            .watched_cluster(&id)
            .is_some_and(|entry| entry.server == server);
        let Some((consent, revocations)) = consent.filter(|_| saved) else {
            return;
        };
        // Turned off since the offer was asked for, or off for the session: nothing is held.
        if self.hold_consent(&id, &server, consent, revocations) {
            // For the saved choice: saved with the entry ([`Self::sync_saved_sign_ins`]).
            self.keep.unsaved.insert(id);
        }
    }

    /// Whether a choice for the session keeps `id` watching, whatever its sign-in waits for, and
    /// it has a slot under the cap ([`Self::admitted`]).
    pub(super) fn kept_by_choice(&self, id: &str) -> bool {
        matches!(self.keep.session.get(id), Some(SessionChoice::On(_))) && self.admitted(id)
    }

    /// Whether `id` is among the first [`MAX_WATCHED_CLUSTERS`] kept watching
    /// ([`Self::kept_clusters`]): only those run, keep their port-forwards across a switch and
    /// use a background sign-in consent. One past it keeps its choice and resumes once a slot
    /// frees.
    pub(super) fn admitted(&self, id: &str) -> bool {
        self.kept_clusters()
            .iter()
            .take(MAX_WATCHED_CLUSTERS)
            .any(|kept| kept == id)
    }

    /// Whether `id` is kept watching: by the session's choice if one is set, else by its saved
    /// entry, unless it was turned off.
    fn is_kept(&self, id: &str) -> bool {
        self.kept_route(id).is_some()
    }

    /// The route `id` is kept watching for, if it is ([`Self::is_kept`]). A choice for the
    /// session wins over the saved one.
    pub(super) fn kept_route(&self, id: &str) -> Option<&str> {
        match self.keep.session.get(id) {
            Some(SessionChoice::On(route)) => Some(route),
            Some(SessionChoice::Off(_)) => None,
            None if self.keep.turned_off.contains(id) => None,
            None => self
                .settings
                .watched_cluster(id)
                .map(|entry| entry.server.as_str()),
        }
    }

    /// The clusters kept watching, saved ones first in their saved order, then those on for the
    /// session alone. Uncapped: a caller takes the first [`MAX_WATCHED_CLUSTERS`].
    pub(super) fn kept_clusters(&self) -> Vec<ClusterId> {
        let mut kept: Vec<ClusterId> = self
            .settings
            .watched_clusters
            .iter()
            .map(|entry| entry.context.clone())
            .filter(|id| !matches!(self.keep.session.get(id), Some(SessionChoice::Off(_))))
            .collect();
        let mut session: Vec<ClusterId> = self
            .keep
            .session
            .iter()
            .filter(|(id, choice)| matches!(choice, SessionChoice::On(_)) && !kept.contains(*id))
            .map(|(id, _)| id.clone())
            .collect();
        session.sort();
        kept.extend(session);
        kept
    }

    /// Sets `id`'s keep watching for the running session only, or drops that choice, as a
    /// command sent through the handle ([`KeptGrants::session_sent`]). Nothing is written.
    /// Turning it on is checked as the saved toggle is, over the definition and route `On` was
    /// asked on, and lets no exec plugin run: that takes the background sign-in toggle. Once no
    /// other choice for the session is queued for `id`, a saved Off sent meanwhile ends its
    /// port-forwards unless the session keeps it watching ([`KeptGrants::saved_off`]).
    pub(super) fn set_session_keep_watching(&mut self, id: ClusterId, choice: SessionKeepWatching) {
        self.apply_session_keep_watching(id.clone(), choice);
        let undecided = self.keep.grants.session_applied(&id);
        if !undecided.is_empty() && !self.kept_by_choice(&id) {
            self.forward_signals().end(&undecided);
        }
    }

    fn apply_session_keep_watching(&mut self, id: ClusterId, choice: SessionKeepWatching) {
        match choice {
            SessionKeepWatching::On { definition, route } => {
                match self.watch_entry(&id, definition, false) {
                    // Sent before a proxy change and handled after it: not the route it was
                    // asked on.
                    Ok(entry) if entry.server != route => {
                        self.emit(Event::Error(route_changed(&id)));
                    }
                    Ok(entry) => {
                        self.moved.lift_watch(&id);
                        self.keep_watching_acted_on(&id);
                        self.keep.voided.remove(&id);
                        self.keep
                            .session
                            .insert(id, SessionChoice::On(entry.server));
                    }
                    Err(why) => self.emit(Event::Error(why)),
                }
            }
            SessionKeepWatching::Off { route } => {
                // Its grant was ended when it was sent, whatever the route now, and so is all
                // it held: a refused Off leaves no consent, offer or feed of the grant behind.
                self.keep.grants_revoke(&id);
                self.end_kept_now(&id);
                if self.cluster(&id).and_then(|slot| slot.info.grant_server()) != route {
                    self.emit(Event::Error(route_changed(&id)));
                    return;
                }
                self.keep.session.insert(id, SessionChoice::Off(route));
            }
            SessionKeepWatching::UseSaved => {
                let was_kept = self.is_kept(&id);
                let Some(choice) = self.keep.session.remove(&id) else {
                    return;
                };
                // A saved on coming back counts toward the cap as a turn on does, over what is
                // kept watching now, the session's alone included.
                if !was_kept
                    && self.is_kept(&id)
                    && self.kept_clusters().len() > MAX_WATCHED_CLUSTERS
                {
                    self.keep.session.insert(id, choice);
                    self.emit(Event::Error(too_many_watched()));
                    return;
                }
                if was_kept && !self.is_kept(&id) {
                    self.keep.grants_revoke(&id);
                    self.end_kept_now(&id);
                } else if !was_kept && self.is_kept(&id) {
                    self.keep_watching_acted_on(&id);
                }
            }
        }
        self.share_session_choices();
    }

    /// Tells the grants which clusters a choice for the session keeps watching with a slot under
    /// the cap, so their port-forwards survive a saved Off, which are on for the session alone,
    /// and which their saved choice alone keeps watching, so a disconnect leaves those running.
    fn share_session_choices(&self) {
        let on: HashSet<ClusterId> = self
            .keep
            .session
            .keys()
            .filter(|id| self.kept_by_choice(id))
            .cloned()
            .collect();
        let only = self
            .keep
            .session
            .iter()
            .filter(|(_, choice)| matches!(choice, SessionChoice::On(_)))
            .map(|(id, _)| id)
            .filter(|id| {
                self.settings.watched_cluster(id).is_none() || self.keep.turned_off.contains(*id)
            })
            .cloned()
            .collect();
        let saved = self
            .settings
            .watched_clusters
            .iter()
            .map(|entry| &entry.context)
            .filter(|id| self.kept_by_saved_choice(id))
            .cloned()
            .collect();
        self.keep.grants.set_session_choices(on, only, saved);
    }

    /// Whether `id` is kept watching by its saved choice, with no choice for the session over
    /// it or one on for the saved entry's route: a disconnect leaves its watch running, and
    /// ends only that choice for the session.
    pub(super) fn kept_by_saved_choice(&self, id: &str) -> bool {
        if self.keep.turned_off.contains(id) {
            return false;
        }
        let Some(saved) = self.settings.watched_cluster(id) else {
            return false;
        };
        match self.keep.session.get(id) {
            None => true,
            Some(SessionChoice::On(route)) => *route == saved.server,
            Some(SessionChoice::Off(_)) => false,
        }
    }

    /// Forgets `id`'s choice for the session to keep it watching, as a disconnect does. A choice
    /// to stop watching it for the session stays: a disconnect does not start a watch.
    pub(super) fn forget_session_keep_watching(&mut self, id: &str) {
        if matches!(self.keep.session.get(id), Some(SessionChoice::On(_))) {
            self.keep.session.remove(id);
            self.share_session_choices();
        }
    }

    /// Drops the session's choices for contexts now confirmed on another route, or removed: a
    /// context pointed elsewhere does not inherit them. One whose definition can't be confirmed
    /// now is kept, as a saved entry is.
    fn drop_moved_session_choices(&mut self) {
        let moved: Vec<ClusterId> = self
            .keep
            .session
            .iter()
            .filter(|(id, choice)| self.session_choice_moved(id, choice))
            .map(|(id, _)| id.clone())
            .collect();
        if moved.is_empty() {
            return;
        }
        for id in moved {
            self.keep.session.remove(&id);
        }
    }

    fn session_choice_moved(&self, id: &str, choice: &SessionChoice) -> bool {
        let Some(slot) = self.cluster(id) else {
            return self.contexts.removed(id);
        };
        let shown = slot.info.server.as_deref();
        if self.paused(id) || self.unsettled(id) || !self.contexts.shown(id, shown).confirmed {
            return false;
        }
        slot.info.grant_server().as_deref() != choice.route()
    }

    /// Holds `consent` for `id`, on for the session alone on `route`, if its grant was ended
    /// exactly `revocations` times so far: nothing is written. An Off sent after the approval, or
    /// a quit under way, leaves it unheld.
    fn hold_session_consent(
        &mut self,
        id: ClusterId,
        route: &str,
        consent: PluginConsent,
        revocations: u64,
    ) {
        if !matches!(self.keep.session.get(&id), Some(SessionChoice::On(on)) if on == route) {
            self.emit(Event::Error(format!(
                "\"{id}\" changed. Check its sign-in and try again."
            )));
            return;
        }
        if !self.hold_consent(&id, route, consent, revocations) {
            return;
        }
        self.keep_watching_acted_on(&id);
        self.keep.voided.remove(&id);
    }

    /// `id`'s consent, if it was given on `route` ([`Self::hold_consent`]): a consent is used only
    /// on the route it was given on.
    fn consent_on(&self, id: &str, route: &str) -> Option<&Arc<PluginConsent>> {
        let consent = self.keep.consents.get(id)?;
        (self.keep.consent_routes.get(id).map(String::as_str) == Some(route)).then_some(consent)
    }

    /// Holds `consent` for `id` on `route` (its server with its proxy), if `id` is kept watching
    /// on that route and its grant was ended exactly `revocations` times so far, under the
    /// grants' lock ([`KeptGrants::hold_if_current`]). Whether it did. It is then used only
    /// while `id` still has that route ([`Self::member_consent`]).
    fn hold_consent(
        &mut self,
        id: &str,
        route: &str,
        consent: PluginConsent,
        revocations: u64,
    ) -> bool {
        if self.kept_route(id) != Some(route) {
            return false;
        }
        let consent = Arc::new(consent);
        if !self.keep.grants.hold_if_current(id, &consent, revocations) {
            return false;
        }
        // A new consent stands for no saved one until it is written, and the one saved before
        // is never read back after it.
        self.keep.saved.remove(id);
        self.keep.unsaved.remove(id);
        self.keep.restore_tried.insert(id.to_owned());
        self.keep
            .held_revocations
            .insert(id.to_owned(), revocations);
        self.keep.consents.insert(id.to_owned(), consent);
        self.keep
            .consent_routes
            .insert(id.to_owned(), route.to_owned());
        true
    }

    /// The background sign-in toggle was turned off: no new launch, and the watch stops.
    pub(super) fn revoke_background_sign_in(&mut self, id: &str) {
        self.keep.consents.remove(id);
        self.keep.offers.remove(id);
        self.keep.settings_offers.remove(id);
        self.keep.settings_given.remove(id);
        self.keep.feeds.remove(id);
        self.drop_stale_warm_lists(id);
        self.keep.stopped.remove(id);
        self.keep.retry_at.remove(id);
        self.keep.failures.remove(id);
    }

    /// [`Self::offer_keep_watching_at`] for the saved choice, counted now.
    #[cfg(test)]
    pub(super) fn offer_keep_watching(
        &mut self,
        id: &str,
        shown: u64,
    ) -> Result<PluginOffer, String> {
        let revocations = self.keep.grants.revocations(id);
        self.offer_keep_watching_at(id, shown, (ApprovalOrigin::Saved, None), revocations)
    }

    /// An offer to turn on `id`'s background sign-in, if `shown` still names its definition, for
    /// `origin`, clicked on a view that showed the choice `saved` on, if known. Its approval is
    /// refused if `id`'s grant was ended since it was asked for, when it had been ended
    /// `revocations` times, or for the saved choice once that is no longer `saved`. Replaces any earlier offer. A refused one leaves
    /// nothing that could be approved later.
    pub(super) fn offer_keep_watching_at(
        &mut self,
        id: &str,
        shown: u64,
        (origin, saved): (ApprovalOrigin, Option<bool>),
        revocations: u64,
    ) -> Result<PluginOffer, String> {
        self.void_broken_consents();
        self.keep.offers.remove(id);
        let Some(slot) = self.cluster(id) else {
            return Err(format!("cluster \"{id}\" no longer exists"));
        };
        let fingerprint = slot.fingerprint;
        let server = slot.info.grant_server();
        if let Some(why) = self.keep_refusal(id) {
            return Err(why);
        }
        if !self.is_kept(id) {
            return Err(format!("Turn on Keep Watching for \"{id}\" first."));
        }
        let Some(server) = server else {
            return Err(format!("\"{id}\" names no server."));
        };
        let consent = self.seal_shown_plugin(id, shown)?;
        let ticket =
            OfferTicket::new().ok_or_else(|| "Flint could not record this choice.".to_owned())?;
        self.keep.offers.insert(
            id.to_owned(),
            PendingOffer {
                ticket: ticket.clone(),
                consent,
                fingerprint,
                server,
                origin,
                revocations,
                saved,
                routes: OfferRoutes::of(self, id),
            },
        );
        Ok(PluginOffer {
            context: id.to_owned(),
            ticket,
        })
    }

    /// The person turned the toggle on. The offer is used up here, whether or not it still holds.
    pub(super) async fn approve_keep_watching(&mut self, approval: PluginApproval) {
        self.void_broken_consents();
        let PluginApproval { context, ticket } = approval;
        if self
            .keep
            .offers
            .get(&context)
            .is_none_or(|offer| offer.ticket != ticket)
        {
            self.emit(Event::Error(format!(
                "\"{context}\": turn its background sign-in on again."
            )));
            return;
        }
        let Some(offer) = self.keep.offers.remove(&context) else {
            return;
        };
        // Counted when the offer was asked for: an Off after the click wins, before anything is
        // written. An approval for the saved choice asked over a saved state changed since (a
        // saved Off handled meanwhile, the session still on) writes nothing back.
        let revocations = offer.revocations;
        let stale = self.keep.grants.revocations(&context) != revocations
            || (offer.origin == ApprovalOrigin::Saved
                && offer.saved.is_some_and(|saved| {
                    saved != self.settings.watched_cluster(&context).is_some()
                }));
        if stale {
            self.emit(Event::Error(format!(
                "\"{context}\" changed. Check its sign-in and try again."
            )));
            return;
        }
        match (offer.origin, self.approved_entry(&context, &offer)) {
            // For the session: held as the saved toggle's is, and nothing is written.
            (ApprovalOrigin::Session, Ok(entry)) => {
                self.hold_session_consent(context, &entry.server, offer.consent, revocations);
            }
            // For the saved choice: written, a choice for the session set or not.
            (ApprovalOrigin::Saved, Ok(entry)) => {
                self.save_watched(context, entry, Some((offer.consent, revocations)))
                    .await;
            }
            (_, Err(why)) => self.emit(Event::Error(why)),
        }
    }

    /// The entry for `id`, if it is still exactly what `offer` showed and nothing refuses it.
    fn approved_entry(&self, id: &str, offer: &PendingOffer) -> Result<WatchedCluster, String> {
        let changed = || format!("\"{id}\" changed. Check its sign-in and try again.");
        let Some(slot) = self.cluster(id) else {
            return Err(format!("cluster \"{id}\" no longer exists"));
        };
        if !self.is_kept(id) {
            return Err(format!("Turn on Keep Watching for \"{id}\" first."));
        }
        if slot.fingerprint != offer.fingerprint
            || slot.info.grant_server().as_deref() != Some(offer.server.as_str())
        {
            return Err(changed());
        }
        if let Some(why) = self.keep_refusal(id) {
            return Err(why);
        }
        match &*self.sign_in(id) {
            SignIn::Plugin(definition) if offer.consent.holds(definition) => {
                Ok(WatchedCluster::new(id, offer.server.clone()))
            }
            _ => Err(changed()),
        }
    }

    /// The entry for watching `id`, if the definition is still the one the request was made on.
    /// For an exec plugin this runs nothing until its background sign-in toggle is turned on.
    /// `saved`: the entry is for the saved choice ([`Self::saved_refusal`]), else for the
    /// session's ([`Self::keep_refusal`]).
    fn watch_entry(&self, id: &str, shown: u64, saved: bool) -> Result<WatchedCluster, String> {
        let Some(slot) = self.cluster(id) else {
            return Err(format!("cluster \"{id}\" no longer exists"));
        };
        if slot.fingerprint != Some(shown) {
            return Err(format!(
                "\"{id}\" changed since this was confirmed. Confirm it again."
            ));
        }
        let refusal = if saved {
            self.saved_refusal(id)
        } else {
            self.keep_refusal(id)
        };
        if let Some(why) = refusal {
            return Err(why);
        }
        let Some(server) = slot.info.grant_server() else {
            return Err(format!("\"{id}\" names no server."));
        };
        Ok(WatchedCluster::new(id, server))
    }

    /// Why `id`'s saved choice cannot be turned on now, if so: [`Self::keep_refusal`], except
    /// that while the session keeps `id` off, saving it on starts nothing, so the cap leaves it
    /// out, as a Settings save counts it ([`Self::check_keep_watching_writes`]). Using the saved
    /// choice again later is checked against the cap then.
    fn saved_refusal(&self, id: &str) -> Option<String> {
        if matches!(self.keep.session.get(id), Some(SessionChoice::Off(_))) {
            return self.watch_refusal(id);
        }
        self.keep_refusal(id)
    }

    /// Why `id` cannot be turned on now, if so.
    fn keep_refusal(&self, id: &str) -> Option<String> {
        if let Some(why) = self.watch_refusal(id) {
            return Some(why);
        }
        self.cluster(id)?;
        let others = self
            .kept_clusters()
            .iter()
            .filter(|kept| *kept != id)
            .count();
        (others >= MAX_WATCHED_CLUSTERS).then(too_many_watched)
    }

    /// Why `id` cannot be turned on now, if so, leaving out the cap.
    fn watch_refusal(&self, id: &str) -> Option<String> {
        let slot = self.cluster(id)?;
        if slot.info.server.is_none() {
            return Some(format!("\"{id}\" names no server."));
        }
        // One its saved choice keeps watching stays watched after a disconnect: it is turned on,
        // and its background sign-in agreed to, as for a cluster never selected.
        if self.disconnects.holds(id) && !self.kept_by_saved_choice(id) {
            return Some(format!(
                "\"{id}\" is disconnected. Select it to connect first."
            ));
        }
        if self.paused(id)
            || self.unsettled(id)
            || !self
                .contexts
                .shown(id, slot.info.server.as_deref())
                .confirmed
        {
            return Some(format!(
                "\"{id}\" can't be watched while a kubeconfig file defining it is unreadable."
            ));
        }
        match &*self.sign_in(id) {
            SignIn::Provider => Some(format!(
                "\"{id}\" signs in through an auth provider, which Flint runs only for the \
                 selected cluster."
            )),
            SignIn::Unknown => Some(format!("\"{id}\" has a user Flint can't read.")),
            SignIn::Static | SignIn::Plugin(_) => None,
        }
    }

    /// Every cluster's toggle as it stands.
    pub(super) fn keep_watching_views(&self) -> BTreeMap<ClusterId, KeepWatchView> {
        self.clusters
            .iter()
            .map(|slot| {
                let id = slot.info.name.clone();
                let found = self.sign_in(&id);
                let (sign_in, command, shown_sign_in, credential) = match &*found {
                    SignIn::Static => (BackgroundSignIn::NotNeeded, None, None, None),
                    SignIn::Provider | SignIn::Unknown => {
                        (BackgroundSignIn::Unavailable, None, None, None)
                    }
                    SignIn::Plugin(definition) => {
                        let on = self
                            .keep
                            .consents
                            .get(&id)
                            .is_some_and(|consent| consent.holds(definition));
                        (
                            if on {
                                BackgroundSignIn::On
                            } else {
                                BackgroundSignIn::Off
                            },
                            Some(definition.command.clone()),
                            self.keep.view_key.as_ref().map(|key| key.name(definition)),
                            self.keep
                                .view_key
                                .as_ref()
                                .map(|key| key.credential(definition)),
                        )
                    }
                };
                let status = self.keep_status(&id);
                let view = KeepWatchView {
                    status,
                    may_need_browser: status == KeepWatching::SignInNeeded
                        && self.keep.out_of_time.contains(&id),
                    waiting_turn: self.waiting_turn(&id),
                    feed_up: self.live_kept_feed(&id).is_some(),
                    connect_failure: self.connect_failure(&id, status).cloned(),
                    retry_at: self
                        .connect_failure(&id, status)
                        .and(self.keep.retry_at.get(&id).copied()),
                    sign_in,
                    command,
                    shown_sign_in,
                    definition: slot.fingerprint,
                    // What the keep-watching button checks: it saves.
                    refusal: self.saved_refusal(&id),
                    session: self
                        .keep
                        .session
                        .get(&id)
                        .map(|choice| matches!(choice, SessionChoice::On(_))),
                    saved: self.settings.watched_cluster(&id).is_some(),
                    route: self.kept_route(&id).map(str::to_owned),
                    grant_route: slot.info.grant_server(),
                    credential,
                };
                (id, view)
            })
            .collect()
    }

    pub(super) fn publish_keep_watching(&mut self) {
        let views = self.keep_watching_views();
        if views != self.keep.shown {
            self.keep.shown = views.clone();
            self.emit(Event::KeepWatchingChanged(Arc::new(views)));
        }
    }
}

// The consent saved with a keep-watching entry (#1016).
#[path = "saved_sign_in.rs"]
mod saved_sign_in;

#[cfg(test)]
#[path = "keep_watching_tests.rs"]
pub(super) mod tests;

// Each cluster's one state (`presence.rs`) and the slot feed handed to keep watching
// (`telemetry.rs`): #1261.
#[cfg(test)]
#[path = "presence_tests.rs"]
mod presence_tests;

// The fleet home card's one sign-in (`member_sign_in.rs`), which runs on a kept connection.
#[cfg(test)]
#[path = "watched_sign_in_tests.rs"]
mod watched_sign_in_tests;

// Keep watching saved from the Settings view.
#[cfg(test)]
#[path = "keep_watching_settings_tests.rs"]
mod settings_tests;

// A watched cluster whose context leaves kubeconfig (#1397).
#[cfg(test)]
#[path = "missing_watch_tests.rs"]
mod missing_watch_tests;

// Keep watching for the running session only (#962).
#[cfg(test)]
#[path = "keep_watching_session_tests.rs"]
mod session_tests;
