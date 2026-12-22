//! One alert pass, off the UI thread.
//!
//! [`AlertCenter`](super::AlertCenter) starts a pass with what every cluster's feed holds then
//! ([`PassInput`]) and the time. A background task judges it on a copy of the [`AlertJudge`], which
//! holds the alert engines, and answers with a [`Judged`]: what to report, and the judge as the pass
//! leaves it. The inbox stays on the UI thread, where [`AlertTracker::apply`] enters the answer.
//! That work grows with the alerts to report, not with the problems judged.
//!
//! - **Whole or not at all.** [`View`] is what decides a pass besides the feeds. It is taken again
//!   when the answer arrives. If any of it changed, the answer and its judge are dropped, the judge
//!   from before stays, and another pass starts. So what is done on the UI thread while a pass runs
//!   always wins.
//! - **What a dropped pass read still counts.** The next pass judges it first, at the time it was
//!   read, then what the feeds hold now, and all of it is taken together or dropped together. So the
//!   engines see the same readings in the same order as if no pass were ever dropped: a first
//!   healthy check is still the baseline, and a moment without data still restarts a cooldown. Only
//!   the decisions are of now: [`AlertJudge::observe`] says which readings those rule out.
//! - **One at a time, in order.** Every pass starts from the judge the last one taken left.
//! - **Never starved.** After [`MAX_DISCARDED`](super::MAX_DISCARDED) dropped in a row, one pass
//!   runs on the UI thread, where nothing changes meanwhile. So no more than that many readings are
//!   ever kept.
//! - **A panic is a failed pass.** It is shown in the Alerts view until a pass works. What it read is
//!   let go of, as reading it again could fail again.
//! - **An outage lives in the inbox.** Each pass is handed the ones open there ([`super::outage`]).
//! - **Timed by its start.** Hold-downs, cooldowns and an incident's time count from when the pass
//!   read the feeds, however late its answer is.

// module-tests: alert_pass_tests.rs

use std::borrow::Cow;
use std::collections::{BTreeSet, HashMap, HashSet};
use std::panic::AssertUnwindSafe;
use std::sync::Arc;

use flint_core::alerts::{
    AlertConfig, AlertEngine, AlertEvent, AlertKey, ClusterLimitReached, ClusterSnapshot,
    CoverageLoss, HiddenChange, OutageChange,
};
use flint_core::discovery::ClusterDiscovery;
use flint_core::problems::{Problem, ProblemKind};
use flint_core::suppressions::{Suppression, hides};
use flint_core::telemetry::{Availability, KeptCoverage, TelemetrySnapshot};
use flint_core::thresholds::Thresholds;
use gpui_kit::Task;
use jiff::{SignedDuration, Timestamp};

use super::outage::OpenOutages;
use super::{
    ALL_KINDS, AlertOrigin, AlertTracker, Reading, UNWATCHED_GRACE, coverage_loss,
    out_of_scope_kinds,
};
use crate::notifications::Notification;

/// What decides a pass for one cluster, besides what its feed holds.
#[derive(Clone, Debug, PartialEq)]
pub(super) struct Standing {
    pub(super) cluster: Arc<str>,
    pub(super) origin: AlertOrigin,
    /// What a notification calls it ([`flint_core::display::ClusterNames::with_real`]).
    pub(super) label: String,
    /// It is not known now whether it is kept watching or where it is: a file that says so can't be
    /// read, or the core has not said it yet. An outage told of it stays as it is.
    pub(super) unsure: bool,
    /// Whether to notify about it is not known: `settings.toml` can't be read. An outage is told
    /// once it reads again, if it still lasts.
    pub(super) untold: bool,
    /// The server it shows may not be its own: a kubeconfig file can't be read.
    pub(super) provisional: bool,
    /// It was paused or disconnected, and nothing of it is told until it is back. A feed that only
    /// restarts does not count.
    pub(super) left: bool,
    /// It is kept watching ([`super::kept_watching`]), so it should be readable whether or not it
    /// has been read yet: while no feed of it can read it, its outage runs, from the launch on.
    pub(super) watching: bool,
    /// Notifications are on for it. Off, its incidents are still followed and listed, and only
    /// the OS notification is left out.
    pub(super) deliver: bool,
    /// How often its notifications were turned off in this run. What was counted before the last
    /// time is never sent.
    pub(super) turned_off: u64,
    /// The suppressions set for it.
    pub(super) rules: Vec<Suppression>,
    pub(super) thresholds: Thresholds,
}

/// What decides a pass, besides what the feeds hold and the time.
#[derive(Clone, Debug, PartialEq)]
pub(super) struct View {
    /// How long a cluster kept watching may go without a full check.
    pub(super) grace: SignedDuration,
    pub(super) clusters: Vec<Standing>,
}

impl View {
    fn by_cluster(&self) -> HashMap<&str, &Standing> {
        self.clusters.iter().map(|c| (&*c.cluster, c)).collect()
    }
}

/// [`Reading`], holding what it reads so it can leave the UI thread.
#[derive(Clone, Debug)]
pub(super) enum Held {
    Feed {
        snapshot: Arc<TelemetrySnapshot>,
        discovery: Option<Arc<ClusterDiscovery>>,
    },
    Kept {
        snapshot: Arc<TelemetrySnapshot>,
        coverage: KeptCoverage,
    },
    SignIn,
    Moved,
    Missing,
    Lost,
    NotWatched,
}

impl Held {
    /// `reading`, with what it borrows from `snapshot` and `discovery`.
    pub(super) fn of(
        reading: Reading<'_>,
        snapshot: Option<&Arc<TelemetrySnapshot>>,
        discovery: Option<&Arc<ClusterDiscovery>>,
    ) -> Self {
        match (reading, snapshot) {
            (Reading::Feed { discovery: d, .. }, Some(snapshot)) => Self::Feed {
                snapshot: Arc::clone(snapshot),
                discovery: d.and(discovery).cloned(),
            },
            (Reading::Kept { coverage, .. }, Some(snapshot)) => Self::Kept {
                snapshot: Arc::clone(snapshot),
                coverage,
            },
            (Reading::SignIn, _) => Self::SignIn,
            (Reading::Missing, _) => Self::Missing,
            (Reading::Moved, _) => Self::Moved,
            (Reading::Lost, _) => Self::Lost,
            // A feed always comes with its snapshot.
            (Reading::NotWatched | Reading::Feed { .. } | Reading::Kept { .. }, _) => {
                Self::NotWatched
            }
        }
    }

    /// The current problems of its cluster, shown and hidden. `None` where those of `kind` cannot
    /// all be read.
    pub(super) fn problems_of(&self, kind: ProblemKind) -> Option<Vec<Problem>> {
        let (Self::Feed { snapshot, .. } | Self::Kept { snapshot, .. }) = self else {
            return None;
        };
        let vouched = snapshot_is_read(snapshot)
            && !snapshot.unchecked.contains(&kind)
            && !out_of_scope(self.reading()).contains(&kind);
        let all = snapshot.problems.iter().chain(&*snapshot.hidden);
        vouched.then(|| all.cloned().collect())
    }

    fn reading(&self) -> Reading<'_> {
        match self {
            Self::Feed {
                snapshot,
                discovery,
            } => Reading::Feed {
                snapshot,
                discovery: discovery.as_deref(),
            },
            Self::Kept { snapshot, coverage } => Reading::Kept {
                snapshot,
                coverage: *coverage,
            },
            Self::SignIn => Reading::SignIn,
            Self::Missing => Reading::Missing,
            Self::Moved => Reading::Moved,
            Self::Lost => Reading::Lost,
            Self::NotWatched => Reading::NotWatched,
        }
    }
}

/// An entry of the inbox whose problem a suppression hid when it was last checked.
#[derive(Clone, Debug)]
pub(super) struct Suppressed {
    pub(super) server: Option<String>,
    pub(super) key: AlertKey,
    /// It had an alert of its own, and that was not held back.
    pub(super) told: bool,
}

/// [`Suppressed`] entries by cluster.
pub(super) type SuppressedEntries = HashMap<Arc<str>, Vec<Suppressed>>;

/// What was known of every cluster at one time.
pub(super) struct Seen {
    view: View,
    /// What is known of each of [`View::clusters`], in its order.
    held: Vec<Held>,
    now: Timestamp,
}

/// Everything a pass reads.
pub(super) struct PassInput {
    /// What the passes dropped since the last one taken read, oldest first.
    earlier: Vec<Seen>,
    seen: Seen,
    suppressed: SuppressedEntries,
    outages: OpenOutages,
}

impl PassInput {
    /// Brings `inbox` in line with `view`, and gathers what a pass over it reads. `earlier` is what
    /// the passes dropped before it read.
    pub(super) fn new(
        inbox: &mut AlertTracker,
        earlier: Vec<Seen>,
        view: View,
        held: Vec<Held>,
        now: Timestamp,
    ) -> Self {
        let suppressed = inbox.begin(&view, now);
        let outages = inbox.begin_outages(&view, now);
        Self {
            earlier,
            seen: Seen { view, held, now },
            suppressed,
            outages,
        }
    }

    /// Runs the pass, leaving `judge` as it is. `None` if it panicked.
    pub(super) fn judge(self, judge: &AlertJudge) -> Option<Judged> {
        // On macOS a panic that leaves a background task ends the app. Only the copy can be left
        // half done, and it is dropped.
        std::panic::catch_unwind(AssertUnwindSafe(|| {
            let mut judge = judge.clone();
            let view = &self.seen.view;
            judge.set_coverage_loss_after(view.grace);
            let mut found = Found::default();
            for seen in self.earlier.iter().chain([&self.seen]) {
                judge.observe(view, seen, &self.suppressed, &self.outages, &mut found);
            }
            Judged {
                judge: Arc::new(judge),
                earlier: self.earlier,
                seen: self.seen,
                found,
            }
        }))
        .ok()
    }
}

/// The answer of a pass. Drop it off the UI thread: it can be the last to hold a feed's snapshot,
/// and so every problem in it.
pub(super) struct Judged {
    /// The judge as the pass leaves it.
    pub(super) judge: Arc<AlertJudge>,
    earlier: Vec<Seen>,
    /// What the pass went by.
    seen: Seen,
    found: Found,
}

impl Judged {
    /// Whether it still holds, with `view` what decides a pass now.
    pub(super) fn holds(&self, view: &View) -> bool {
        self.seen.view == *view
    }

    /// When the pass read the feeds.
    pub(super) fn now(&self) -> Timestamp {
        self.seen.now
    }

    /// Drops the answer and keeps what the pass read, for the next one.
    pub(super) fn into_seen(self) -> Vec<Seen> {
        let mut seen = self.earlier;
        seen.push(self.seen);
        seen
    }
}

/// What a pass has to say about one cluster.
#[derive(Clone, Debug)]
enum Change {
    /// To enter and send.
    Tell(AlertEvent),
    /// Of an outage already told: the inbox follows it, and nothing is sent.
    Outage(OutageChange),
    /// Of a group a suppression hides or hid: the inbox follows it, and nothing is raised for it.
    Hidden(HiddenChange),
}

/// What a pass found.
#[derive(Default)]
struct Found {
    /// What to report of each cluster and when it was read, in the order to report it. A message
    /// about several clusters is with the first of them.
    changes: Vec<(Arc<str>, Change, Timestamp)>,
    /// Clusters the last reading could check for every kind of problem.
    checked: BTreeSet<Arc<str>>,
    /// The clusters whose engine was handed what the inbox lists as suppressed. Once for each
    /// pass: from then on the engine is ahead of the inbox.
    recalled: HashSet<Arc<str>>,
    /// The same for the outage the inbox holds open, or not.
    recalled_outages: HashSet<Arc<str>>,
}

/// A pass under way.
pub(super) struct Running {
    /// Gives its answer, once: `None` if it failed.
    pub(super) answer: async_channel::Receiver<Option<Judged>>,
    /// Takes the answer on the UI thread.
    pub(super) taking: Task<()>,
}

/// Decides what to report from what each cluster's feed holds. It knows nothing of the inbox.
#[derive(Clone, Debug)]
pub struct AlertJudge {
    engine: AlertEngine,
    /// Follows the clusters whose notifications are off, so their incidents are recorded and
    /// never summarised into, or sent with, those of clusters that notify.
    quiet_engine: AlertEngine,
    /// The clusters [`Self::quiet_engine`] follows.
    pub(super) quiet: HashSet<Arc<str>>,
    pub(super) origins: HashMap<Arc<str>, AlertOrigin>,
    unwatched_since: HashMap<Arc<str>, Timestamp>,
    /// [`Standing::turned_off`] of each cluster in its last pass.
    turned_off: HashMap<Arc<str>, u64>,
    /// Makes a pass panic once it has judged every cluster.
    #[cfg(test)]
    pub(super) panics: bool,
}

impl AlertJudge {
    pub fn new(config: AlertConfig) -> Self {
        Self {
            engine: AlertEngine::new(config),
            quiet_engine: AlertEngine::new(config),
            quiet: HashSet::new(),
            origins: HashMap::new(),
            unwatched_since: HashMap::new(),
            turned_off: HashMap::new(),
            #[cfg(test)]
            panics: false,
        }
    }

    /// Whether the alert `key` of `cluster` is followed as hidden.
    pub(super) fn hides(&self, cluster: &str, key: &AlertKey) -> bool {
        self.engine.hides(cluster, key) || self.quiet_engine.hides(cluster, key)
    }

    /// Goes on with the alerts `keys` of `cluster` that a person just stopped hiding.
    pub(super) fn open_again(&mut self, cluster: &str, keys: &[AlertKey]) {
        for key in keys {
            self.engine_of(cluster).open_again(cluster, key);
        }
    }

    fn set_coverage_loss_after(&mut self, grace: SignedDuration) {
        self.engine.set_coverage_loss_after(grace);
        self.quiet_engine.set_coverage_loss_after(grace);
    }

    fn forget(&mut self, cluster: &str) {
        self.engine.forget(cluster);
        self.quiet_engine.forget(cluster);
        self.origins.remove(cluster);
        self.unwatched_since.remove(cluster);
    }

    /// Moves `cluster`'s incident state to the engine that follows it while notifications are on,
    /// if `deliver`, or off. What was open stays open there: nothing raised again, and a recovery
    /// still reported. What was waiting for a summary is dropped.
    fn carry(&mut self, cluster: &Arc<str>, deliver: bool) {
        let history = self.engine_of(cluster).take_history(cluster);
        if deliver {
            self.quiet.remove(cluster);
        } else {
            self.quiet.insert(Arc::clone(cluster));
        }
        if let Some(history) = history {
            self.engine_of(cluster).adopt_history(cluster, history);
        }
    }

    /// Judges what was `seen` of the clusters of `view`, every one kubeconfig lists, and adds what it
    /// finds to `found`. `view` decides, and `seen` can be from before it, when a pass was dropped.
    /// Then some of it is not used:
    ///
    /// - nothing of a cluster that now has another origin, or was left since;
    /// - an outage only counts if the cluster was kept watching then too;
    /// - a suppression hides what it matches now, whatever it hid when that was read;
    /// - problems found under other thresholds are not told. They leave the cluster unknown.
    fn observe(
        &mut self,
        view: &View,
        seen: &Seen,
        suppressed: &SuppressedEntries,
        outages: &OpenOutages,
        found: &mut Found,
    ) {
        let (clusters, now) = (&view.clusters, seen.now);
        let before: HashMap<&str, (&Standing, &Held)> = (seen.view.clusters.iter())
            .zip(&seen.held)
            .map(|(then, held)| (&*then.cluster, (then, held)))
            .collect();
        let listed: HashSet<&str> = clusters.iter().map(|c| &*c.cluster).collect();
        let gone: Vec<Arc<str>> = self
            .origins
            .keys()
            .filter(|known| !listed.contains(&***known))
            .cloned()
            .collect();
        for cluster in gone {
            self.forget(&cluster);
        }
        self.quiet.retain(|known| listed.contains(&**known));
        self.turned_off.retain(|known, _| listed.contains(&**known));
        found.checked.clear();
        for input in clusters {
            let Some((then, held)) = before.get(&*input.cluster) else {
                continue;
            };
            if then.origin != input.origin || (input.left && !then.left) {
                continue;
            }
            let reading = held.reading();
            let mut input = Cow::Borrowed(input);
            if input.watching && !then.watching {
                // Not stopped since: only what was seen then says nothing of its watch.
                let input = input.to_mut();
                (input.watching, input.unsure) = (false, true);
            }
            let input = &*input;
            // A context that now means another cluster shares no history with the old one. On the
            // same server only its outage goes on: it was not checked meanwhile.
            if let Some(origin) = self.origins.get(&input.cluster)
                && *origin != input.origin
            {
                let same = origin.same_server(input.origin.pin.server.as_deref());
                if !same && input.provisional {
                    // Another server behind a file that can't be read is no move: what is known of
                    // its own stays as it was.
                    self.note_unwatched(&input.cluster, true, now);
                    continue;
                }
                if same {
                    self.engine_of(&input.cluster).restart(&input.cluster, now);
                    self.unwatched_since.remove(&input.cluster);
                    let origin = input.origin.clone();
                    self.origins.insert(Arc::clone(&input.cluster), origin);
                } else {
                    self.forget(&input.cluster);
                }
            }
            self.recall_outage(input, outages, found);
            // Turning notifications on or off for a cluster carries its state to the engine of
            // its new kind. Its alerts stay listed. Off and on again since the last pass, it goes
            // through the same step, which drops what was counted for a summary.
            let turned_off = (self.turned_off).insert(Arc::clone(&input.cluster), input.turned_off);
            if self.quiet.contains(&input.cluster) == input.deliver
                || (input.deliver && turned_off.is_some_and(|before| before != input.turned_off))
            {
                self.carry(&input.cluster, input.deliver);
            }
            let events = match reading {
                Reading::NotWatched if !input.watching => {
                    if !input.unsure {
                        self.engine_of(&input.cluster).end_outage(&input.cluster);
                        self.take_outage_changes(&input.cluster, now, found);
                    }
                    self.note_unwatched(&input.cluster, input.unsure, now);
                    continue;
                }
                Reading::Lost
                | Reading::NotWatched
                | Reading::SignIn
                | Reading::Missing
                | Reading::Moved => {
                    self.unwatched_since.remove(&input.cluster);
                    self.unavailable(input, reading, now)
                }
                Reading::Feed { snapshot, .. } | Reading::Kept { snapshot, .. } => {
                    self.unwatched_since.remove(&input.cluster);
                    let found_any = !snapshot.problems.is_empty() || !snapshot.hidden.is_empty();
                    if input.thresholds != then.thresholds && found_any {
                        self.engine_of(&input.cluster).mark_unknown(&input.cluster);
                        continue;
                    }
                    if snapshot_is_read(snapshot)
                        && found.recalled.insert(Arc::clone(&input.cluster))
                    {
                        let server = input.origin.pin.server.as_deref();
                        let listed = suppressed.get(&input.cluster);
                        let listed = listed
                            .into_iter()
                            .flatten()
                            .filter(|s| s.server.as_deref() == server);
                        self.engine_of(&input.cluster).recall(
                            &input.cluster,
                            now,
                            listed.map(|s| (&s.key, s.told)),
                        );
                    }
                    let shown = Shown::of(input, snapshot, now);
                    self.read(input, reading, snapshot, &shown, &mut found.checked, now)
                }
            };
            let events = match events {
                Ok(events) => events,
                Err(limit) => {
                    found.checked.remove(&input.cluster);
                    tracing::warn!("desktop notifications: {limit}");
                    continue;
                }
            };
            // A cluster the engine did not admit holds no entry here either.
            if self.engine_of(&input.cluster).tracks(&input.cluster) {
                self.origins
                    .insert(Arc::clone(&input.cluster), input.origin.clone());
            } else {
                // Its expected outage ended unreported, or it was never admitted.
                self.origins.remove(&input.cluster);
            }
            self.take_outage_changes(&input.cluster, now, found);
            let hidden = self
                .engine_of(&input.cluster)
                .take_hidden_changes(&input.cluster);
            let hidden = hidden.into_iter().map(Change::Hidden);
            // What is left of a group can be hidden once the part that showed has recovered.
            let (over, events): (Vec<_>, Vec<_>) =
                (events.into_iter()).partition(|event| matches!(event, AlertEvent::Resolved(_)));
            let over = over.into_iter().map(Change::Tell);
            let changes = over
                .chain(hidden)
                .chain(events.into_iter().map(Change::Tell));
            (found.changes).extend(changes.map(|change| (Arc::clone(&input.cluster), change, now)));
        }
        #[cfg(test)]
        assert!(!self.panics, "a pass made to fail");
        for engine in [&mut self.engine, &mut self.quiet_engine] {
            let event = engine.take_fleet_summary(now);
            let cluster = match &event {
                Some(AlertEvent::FleetSummary(fleet)) => &fleet.first,
                Some(AlertEvent::Summary(summary)) => &summary.cluster,
                _ => continue,
            };
            let cluster = Arc::clone(cluster);
            (found.changes).extend(event.map(|event| (cluster, Change::Tell(event), now)));
        }
    }

    /// A pass over a cluster with a feed, whose last snapshot is `snapshot` and shows `shown`.
    fn read(
        &mut self,
        input: &Standing,
        reading: Reading<'_>,
        snapshot: &TelemetrySnapshot,
        shown: &Shown<'_>,
        checked: &mut BTreeSet<Arc<str>>,
        now: Timestamp,
    ) -> Result<Vec<AlertEvent>, ClusterLimitReached> {
        let out_of_scope = out_of_scope(reading);
        let mut unchecked = snapshot.unchecked.clone();
        // A kind out of scope is not vouched for at all, even in part.
        let partial: Vec<ProblemKind> = snapshot
            .partial
            .iter()
            .filter(|kind| !out_of_scope.contains(kind))
            .copied()
            .collect();
        for kind in out_of_scope {
            if !unchecked.contains(&kind) {
                unchecked.push(kind);
            }
        }
        let full = snapshot.availability == Availability::Checked
            && unchecked.is_empty()
            && snapshot.unverified.is_empty();
        if full {
            checked.insert(Arc::clone(&input.cluster));
        }
        let engine = self.engine_of(&input.cluster);
        if matches!(snapshot.alert_snapshot(), ClusterSnapshot::Unavailable) {
            return self.unavailable(input, reading, now);
        }
        let pass = ClusterSnapshot::Available {
            problems: &shown.problems,
            unchecked: &unchecked,
            unverified: &snapshot.unverified,
            partial: &partial,
            hidden: &shown.hidden,
        };
        if input.unsure {
            engine.observe_unsure(&input.cluster, now, pass)
        } else if !input.watching {
            engine.observe(&input.cluster, now, pass)
        } else if full {
            engine.observe_full_check(&input.cluster, now, pass)
        } else if input.untold {
            engine.observe_untold_loss(&input.cluster, now, pass, coverage_loss(snapshot))
        } else {
            engine.observe_coverage_loss(&input.cluster, now, pass, coverage_loss(snapshot))
        }
    }

    /// Brings the engine in line with the inbox about the outage of `input`'s cluster, once for each
    /// pass: from then on the engine is ahead of the inbox. One that the inbox holds open goes on,
    /// and one it does not is over, whatever the engine still knows from a pass that was dropped.
    fn recall_outage(&mut self, input: &Standing, outages: &OpenOutages, found: &mut Found) {
        let cluster = &input.cluster;
        if !found.recalled_outages.insert(Arc::clone(cluster)) {
            return;
        }
        let open = outages.get(cluster);
        let Some(open) = open.filter(|open| input.origin.same_server(open.server.as_deref()))
        else {
            self.engine_of(cluster).let_go_of_outage(cluster);
            return;
        };
        // The engine it goes to is the one that follows the cluster from here on.
        self.engine_of(cluster)
            .recall_outage(cluster, open.since, open.reason);
        if self.engine_of(cluster).tracks(cluster) {
            let origin = self.origins.entry(Arc::clone(cluster));
            origin.or_insert_with(|| input.origin.clone());
        }
    }

    fn take_outage_changes(&mut self, cluster: &Arc<str>, now: Timestamp, found: &mut Found) {
        let changes = self.engine_of(cluster).take_outage_changes(cluster);
        let changes = changes.into_iter().map(Change::Outage);
        (found.changes).extend(changes.map(|change| (Arc::clone(cluster), change, now)));
    }

    /// The engine that follows `cluster`: the quiet one while its notifications are off.
    fn engine_of(&mut self, cluster: &str) -> &mut AlertEngine {
        if self.quiet.contains(cluster) {
            &mut self.quiet_engine
        } else {
            &mut self.engine
        }
    }

    /// A pass that could not read `input`'s cluster. One kept watching starts its outage even if
    /// it has never been read.
    fn unavailable(
        &mut self,
        input: &Standing,
        reading: Reading<'_>,
        now: Timestamp,
    ) -> Result<Vec<AlertEvent>, ClusterLimitReached> {
        if input.watching {
            let reason = match reading {
                Reading::SignIn => CoverageLoss::SignIn,
                Reading::Missing => CoverageLoss::NotInKubeconfig,
                Reading::Moved => CoverageLoss::Moved,
                Reading::Feed { snapshot, .. } | Reading::Kept { snapshot, .. } => {
                    coverage_loss(snapshot)
                }
                _ => CoverageLoss::Unreachable,
            };
            let (engine, unread) = (self.engine_of(&input.cluster), ClusterSnapshot::Unavailable);
            if input.untold {
                engine.observe_untold_loss(&input.cluster, now, unread, reason)
            } else {
                engine.observe_coverage_loss(&input.cluster, now, unread, reason)
            }
        } else {
            let (engine, unread) = (self.engine_of(&input.cluster), ClusterSnapshot::Unavailable);
            if input.unsure {
                engine.observe_unsure(&input.cluster, now, unread)
            } else {
                engine.observe(&input.cluster, now, unread)
            }
        }
    }

    /// A cluster with no feed is unreadable at once, so its groups are unknown and no cooldown
    /// runs. Its history is dropped once that has lasted [`UNWATCHED_GRACE`]. While it is `unsure`
    /// whether it is watched, an outage is no part of that: it stays, told or not.
    fn note_unwatched(&mut self, cluster: &Arc<str>, unsure: bool, now: Timestamp) {
        if !self.origins.contains_key(cluster) {
            return;
        }
        let stays = unsure && self.engine_of(cluster).has_outage(cluster);
        if stays {
            self.engine_of(cluster).pause(cluster, now);
            let since = *(self.unwatched_since.entry(Arc::clone(cluster))).or_insert(now);
            if now.duration_since(since) >= UNWATCHED_GRACE {
                self.engine_of(cluster).restart(cluster, now);
            }
            return;
        }
        // An outage only expected has no history to keep: a later one starts its own timer.
        if self.engine_of(cluster).expected_only(cluster) {
            self.forget(cluster);
            return;
        }
        self.engine_of(cluster).mark_unknown(cluster);
        let since = *self
            .unwatched_since
            .entry(Arc::clone(cluster))
            .or_insert(now);
        if now.duration_since(since) >= UNWATCHED_GRACE {
            self.forget(cluster);
        }
    }
}

/// The kinds a check with `reading` does not vouch for.
fn out_of_scope(reading: Reading<'_>) -> Vec<ProblemKind> {
    match reading {
        Reading::Kept { coverage, .. } => coverage.unchecked(),
        Reading::Feed { discovery, .. } => out_of_scope_kinds(discovery),
        _ => ALL_KINDS.to_vec(),
    }
}

/// Whether `snapshot` read anything of its cluster.
fn snapshot_is_read(snapshot: &TelemetrySnapshot) -> bool {
    !matches!(snapshot.alert_snapshot(), ClusterSnapshot::Unavailable)
}

/// What a reading shows and hides under the suppressions that hold now. Its feed follows a rule
/// set or ended a moment later, so what it hid itself is judged again.
struct Shown<'a> {
    problems: Cow<'a, [Problem]>,
    hidden: Cow<'a, [Problem]>,
}

impl<'a> Shown<'a> {
    fn of(input: &Standing, snapshot: &'a TelemetrySnapshot, now: Timestamp) -> Self {
        let server = input.origin.pin.server.as_deref();
        let hidden = |problem: &Problem| {
            server.is_some_and(|server| hides(&input.rules, server, problem, now))
        };
        let (problems, held) = (&*snapshot.problems, &*snapshot.hidden);
        if !problems.iter().any(hidden) && held.iter().all(hidden) {
            return Self {
                problems: Cow::Borrowed(problems),
                hidden: Cow::Borrowed(held),
            };
        }
        let all = problems.iter().chain(held).cloned();
        let (hidden, problems): (Vec<_>, Vec<_>) = all.partition(hidden);
        Self {
            problems: Cow::Owned(problems),
            hidden: Cow::Owned(hidden),
        }
    }
}

impl AlertTracker {
    /// Brings the inbox in line with the clusters of a pass about to start, and returns what it
    /// lists as suppressed.
    pub(super) fn begin(&mut self, view: &View, now: Timestamp) -> SuppressedEntries {
        let clusters = view.by_cluster();
        self.purge_removed(|cluster| {
            let standing = clusters.get(cluster)?;
            Some(standing.origin.pin.server.as_deref())
        });
        self.resume(now, |cluster| Some(clusters.get(cluster)?.origin.clone()));
        self.cancel_pending(|cluster| clusters.get(cluster).is_some_and(|c| !c.deliver));
        self.suppressed_entries()
    }

    /// Enters the answer of a pass that still [holds](Judged::holds), and returns what to send.
    /// [`Judged::judge`] is the judge to go on with.
    pub(super) fn apply(&mut self, judged: &mut Judged) -> Vec<Notification> {
        let found = std::mem::take(&mut judged.found);
        self.checked = found.checked;
        let clusters = judged.seen.view.by_cluster();
        let mut sent = Vec::new();
        for (cluster, change, now) in found.changes {
            let Some(of) = clusters.get(&*cluster) else {
                continue;
            };
            match change {
                Change::Tell(event) => {
                    self.close_recovered(&event, &of.origin, now);
                    let notification = self.enter(event, &of.origin, &of.label, of.deliver, now);
                    sent.extend(of.deliver.then_some(notification));
                }
                Change::Outage(change) => self.follow_outage(change, &cluster, of, now),
                Change::Hidden(change) => {
                    self.follow_hidden(change, &cluster, of, now);
                }
            }
        }
        sent
    }
}

#[cfg(test)]
#[path = "alert_pass_tests.rs"]
mod tests;
