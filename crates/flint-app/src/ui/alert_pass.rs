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
//!   from before stays, and another pass starts from what holds now. So what is done on the UI
//!   thread while a pass runs always wins, and a dropped pass leaves no trace.
//! - **One at a time, in order.** Every pass starts from the judge the last one taken left.
//! - **Never starved.** After [`MAX_DISCARDED`](super::MAX_DISCARDED) dropped in a row, one pass
//!   runs on the UI thread, where nothing changes meanwhile.
//! - **A panic is a dropped pass.** It is shown in the Alerts view until a pass works.
//! - **Timed by its start.** Hold-downs, cooldowns and an incident's time count from when the pass
//!   read the feeds, however late its answer is.

// module-tests: alert_pass_tests.rs

use std::collections::{BTreeSet, HashMap, HashSet};
use std::panic::AssertUnwindSafe;
use std::sync::Arc;

use flint_core::alerts::{
    AlertConfig, AlertEngine, AlertEvent, AlertKey, ClusterLimitReached, ClusterSnapshot,
    CoverageLoss,
};
use flint_core::discovery::ClusterDiscovery;
use flint_core::problems::{Problem, ProblemKind};
use flint_core::suppressions::Suppression;
use flint_core::telemetry::{Availability, KeptCoverage, TelemetrySnapshot};
use flint_core::thresholds::Thresholds;
use gpui_kit::Task;
use jiff::{SignedDuration, Timestamp};

use super::{
    ALL_KINDS, AlertOrigin, AlertTracker, Delivery, Reading, UNWATCHED_GRACE, coverage_loss,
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
    /// Something reads it, or should: its reading is not [`Reading::NotWatched`], or it is kept
    /// watching.
    pub(super) followed: bool,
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
            (Reading::Lost, _) => Self::Lost,
            // A feed always comes with its snapshot.
            (Reading::NotWatched | Reading::Feed { .. } | Reading::Kept { .. }, _) => {
                Self::NotWatched
            }
        }
    }

    /// Whether its feed hides a problem under a suppression.
    fn suppresses(&self) -> bool {
        matches!(self, Self::Feed { snapshot, .. } | Self::Kept { snapshot, .. }
            if !snapshot.suppressed.is_empty())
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
            Self::Lost => Reading::Lost,
            Self::NotWatched => Reading::NotWatched,
        }
    }
}

/// An alert of the inbox that a suppression would close.
#[derive(Clone, Debug)]
pub(super) struct Unacknowledged {
    tag: String,
    cluster: Arc<str>,
    server: String,
    key: AlertKey,
}

/// Everything a pass reads.
pub(super) struct PassInput {
    view: View,
    /// What is known of each of [`View::clusters`], in its order.
    held: Vec<Held>,
    unacknowledged: Vec<Unacknowledged>,
    now: Timestamp,
}

impl PassInput {
    /// Brings `inbox` in line with `view`, and gathers what a pass over it reads.
    pub(super) fn new(
        inbox: &mut AlertTracker,
        view: View,
        held: Vec<Held>,
        now: Timestamp,
    ) -> Self {
        let suppressing = held.iter().any(Held::suppresses)
            || view
                .clusters
                .iter()
                .any(|cluster| !cluster.rules.is_empty());
        let unacknowledged = inbox.begin(&view, suppressing, now);
        Self {
            view,
            held,
            unacknowledged,
            now,
        }
    }

    /// Runs the pass, leaving `judge` as it is. `None` if it panicked. The feeds' snapshots are let
    /// go of here too: the last holder of one frees every problem in it.
    pub(super) fn judge(self, judge: &AlertJudge) -> Option<Judged> {
        // On macOS a panic that leaves a background task ends the app. Only the copy can be left
        // half done, and it is dropped.
        std::panic::catch_unwind(AssertUnwindSafe(|| {
            let readings = self.held.iter().map(Held::reading);
            Judged::of(judge, self.view, readings, &self.unacknowledged, self.now)
        }))
        .ok()
    }
}

/// The answer of a pass.
pub(super) struct Judged {
    /// The judge as the pass leaves it.
    judge: Arc<AlertJudge>,
    /// What the pass went by.
    view: View,
    pub(super) now: Timestamp,
    found: Found,
}

impl Judged {
    /// A pass over the clusters of `view`, with what `readings` says of each in the same order.
    pub(super) fn of<'a>(
        judge: &AlertJudge,
        view: View,
        readings: impl Iterator<Item = Reading<'a>>,
        unacknowledged: &[Unacknowledged],
        now: Timestamp,
    ) -> Self {
        let mut judge = judge.clone();
        judge.set_coverage_loss_after(view.grace);
        let found = judge.observe(&view.clusters, readings, unacknowledged, now);
        Self {
            judge: Arc::new(judge),
            view,
            now,
            found,
        }
    }

    /// Whether it still holds, with `view` what decides a pass now.
    pub(super) fn holds(&self, view: &View) -> bool {
        self.view == *view
    }
}

/// What a pass found.
#[derive(Default)]
struct Found {
    /// What to report of each cluster, in the order to report it. A message about several clusters
    /// is with the first of them.
    events: Vec<(Arc<str>, AlertEvent)>,
    /// Clusters this pass could check for every kind of problem.
    checked: BTreeSet<Arc<str>>,
    /// The tag of each alert in the inbox whose problem is suppressed.
    suppressed: Vec<String>,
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

    /// Judges one pass over `clusters`, every one kubeconfig lists, with what `readings` says of
    /// each in the same order.
    fn observe<'a>(
        &mut self,
        clusters: &[Standing],
        readings: impl Iterator<Item = Reading<'a>>,
        unacknowledged: &[Unacknowledged],
        now: Timestamp,
    ) -> Found {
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
        let mut found = Found::default();
        for (input, reading) in clusters.iter().zip(readings) {
            // A context that now means another cluster shares no history with the old one.
            if self
                .origins
                .get(&input.cluster)
                .is_some_and(|origin| *origin != input.origin)
            {
                self.forget(&input.cluster);
            }
            // Turning notifications on or off for a cluster carries its state to the engine of
            // its new kind. Its alerts stay listed. Off and on again since the last pass, it goes
            // through the same step, which drops what was counted for a summary.
            let turned_off = (self.turned_off).insert(Arc::clone(&input.cluster), input.turned_off);
            if self.quiet.contains(&input.cluster) == input.deliver
                || turned_off.is_some_and(|before| before != input.turned_off)
            {
                self.carry(&input.cluster, input.deliver);
            }
            let late = hide_late(input, reading, now);
            let reading = match (&late, reading) {
                (Some(snapshot), Reading::Feed { discovery, .. }) => Reading::Feed {
                    snapshot,
                    discovery,
                },
                (Some(snapshot), Reading::Kept { coverage, .. }) => {
                    Reading::Kept { snapshot, coverage }
                }
                _ => reading,
            };
            let events = match reading {
                Reading::NotWatched if !input.watching => {
                    self.note_unwatched(&input.cluster, now);
                    continue;
                }
                Reading::Lost | Reading::NotWatched | Reading::SignIn => {
                    self.unwatched_since.remove(&input.cluster);
                    self.unavailable(input, reading, now)
                }
                Reading::Feed { snapshot, .. } | Reading::Kept { snapshot, .. } => {
                    self.unwatched_since.remove(&input.cluster);
                    found.note_suppressed(input, snapshot, unacknowledged);
                    self.read(input, reading, snapshot, &mut found.checked, now)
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
            let events = events.into_iter();
            found
                .events
                .extend(events.map(|event| (Arc::clone(&input.cluster), event)));
        }
        #[cfg(test)]
        assert!(!self.panics, "a pass made to fail");
        for engine in [&mut self.engine, &mut self.quiet_engine] {
            let cluster = match engine.take_fleet_summary(now) {
                Some(AlertEvent::FleetSummary(fleet)) => {
                    (Arc::clone(&fleet.first), AlertEvent::FleetSummary(fleet))
                }
                Some(AlertEvent::Summary(one)) => {
                    (Arc::clone(&one.cluster), AlertEvent::Summary(one))
                }
                _ => continue,
            };
            found.events.push(cluster);
        }
        found
    }

    /// A pass over a cluster with a feed, whose last snapshot is `snapshot`.
    fn read(
        &mut self,
        input: &Standing,
        reading: Reading<'_>,
        snapshot: &TelemetrySnapshot,
        checked: &mut BTreeSet<Arc<str>>,
        now: Timestamp,
    ) -> Result<Vec<AlertEvent>, ClusterLimitReached> {
        let out_of_scope = match reading {
            Reading::Kept { coverage, .. } => coverage.unchecked(),
            Reading::Feed { discovery, .. } => out_of_scope_kinds(discovery),
            _ => ALL_KINDS.to_vec(),
        };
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
        engine.suppress(&input.cluster, &snapshot.suppressed);
        let ClusterSnapshot::Available {
            problems,
            unverified,
            ..
        } = snapshot.alert_snapshot()
        else {
            return self.unavailable(input, reading, now);
        };
        let pass = ClusterSnapshot::Available {
            problems,
            unchecked: &unchecked,
            unverified,
            partial: &partial,
        };
        if !input.watching {
            engine.observe(&input.cluster, now, pass)
        } else if full {
            engine.observe_full_check(&input.cluster, now, pass)
        } else {
            engine.observe_coverage_loss(&input.cluster, now, pass, coverage_loss(snapshot))
        }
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
                Reading::Feed { snapshot, .. } | Reading::Kept { snapshot, .. } => {
                    coverage_loss(snapshot)
                }
                _ => CoverageLoss::Unreachable,
            };
            self.engine_of(&input.cluster).observe_coverage_loss(
                &input.cluster,
                now,
                ClusterSnapshot::Unavailable,
                reason,
            )
        } else {
            self.engine_of(&input.cluster).observe(
                &input.cluster,
                now,
                ClusterSnapshot::Unavailable,
            )
        }
    }

    /// A cluster with no feed is unreadable at once, so its groups are unknown and no cooldown
    /// runs. Its history is dropped once that has lasted [`UNWATCHED_GRACE`].
    fn note_unwatched(&mut self, cluster: &Arc<str>, now: Timestamp) {
        if !self.origins.contains_key(cluster) {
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

/// What `reading` holds with the problems `input`'s suppressions hide left out, if it still shows
/// any: a feed follows a new rule a moment later, and until then would have them told.
fn hide_late(input: &Standing, reading: Reading<'_>, now: Timestamp) -> Option<TelemetrySnapshot> {
    let (Reading::Feed { snapshot, .. } | Reading::Kept { snapshot, .. }) = reading else {
        return None;
    };
    let server = input.origin.pin.server.as_deref()?;
    let hides =
        |problem: &Problem| (input.rules.iter()).any(|rule| rule.matches(server, problem, now));
    if !snapshot.problems.iter().any(hides) {
        return None;
    }
    let key = |problem: &Problem| {
        AlertKey::of(problem.kind(), &problem.id.subject, problem.owner.as_ref())
    };
    let (hidden, shown): (Vec<_>, Vec<_>) = snapshot.problems.iter().cloned().partition(hides);
    let mut snapshot = snapshot.clone();
    // Several problems can share one alert. It stays open while any of them shows.
    let open: HashSet<AlertKey> = shown.iter().map(key).collect();
    let hidden = hidden.iter().map(key).filter(|key| !open.contains(key));
    snapshot.suppressed.extend(hidden);
    snapshot.problems = shown.into();
    Some(snapshot)
}

impl Found {
    /// Notes which of `unacknowledged` are about a problem `snapshot` suppresses.
    fn note_suppressed(
        &mut self,
        input: &Standing,
        snapshot: &TelemetrySnapshot,
        unacknowledged: &[Unacknowledged],
    ) {
        if snapshot.suppressed.is_empty() {
            return;
        }
        let keys: HashSet<&AlertKey> = snapshot.suppressed.iter().collect();
        let server = input.origin.pin.server.as_deref();
        self.suppressed.extend(
            unacknowledged
                .iter()
                .filter(|alert| {
                    alert.cluster == input.cluster
                        && server == Some(alert.server.as_str())
                        && keys.contains(&alert.key)
                })
                .map(|alert| alert.tag.clone()),
        );
    }
}

impl AlertTracker {
    /// Brings the inbox in line with the clusters of a pass about to start, and returns the
    /// alerts a suppression may close when `suppressing`, as any feed says it has some.
    pub(super) fn begin(
        &mut self,
        view: &View,
        suppressing: bool,
        now: Timestamp,
    ) -> Vec<Unacknowledged> {
        let clusters = view.by_cluster();
        self.purge_removed(|cluster| {
            let standing = clusters.get(cluster)?;
            Some(standing.origin.pin.server.as_deref())
        });
        self.resume(now, |cluster| Some(clusters.get(cluster)?.origin.clone()));
        self.cancel_pending(|cluster| clusters.get(cluster).is_some_and(|c| !c.deliver));
        if suppressing {
            self.unacknowledged()
        } else {
            Vec::new()
        }
    }

    /// The newest raise of each alert, where that is not acknowledged: what
    /// [`Self::problem_alert`] finds for its key.
    fn unacknowledged(&self) -> Vec<Unacknowledged> {
        let mut newest = HashSet::new();
        self.recent()
            .filter_map(|recent| {
                let AlertEvent::Raised(alert) = &recent.event else {
                    return None;
                };
                let (cluster, server) = (&recent.notification.cluster, recent.server()?);
                (newest.insert((cluster, server, &alert.key)) && !recent.acknowledged).then(|| {
                    Unacknowledged {
                        tag: recent.notification.tag.clone(),
                        cluster: Arc::clone(cluster),
                        server: server.to_owned(),
                        key: alert.key.clone(),
                    }
                })
            })
            .collect()
    }

    /// Enters the answer of a pass that still [holds](Judged::holds). Returns what to send, and the
    /// judge to go on with.
    pub(super) fn apply(&mut self, judged: Judged) -> (Vec<Notification>, Arc<AlertJudge>) {
        let Judged {
            judge,
            view,
            now,
            found,
        } = judged;
        self.checked = found.checked;
        for tag in found.suppressed {
            self.acknowledge(&tag);
            if self
                .find(&tag)
                .is_some_and(|entry| entry.delivery == Delivery::AwaitingPermission)
            {
                self.delivered(&tag, Delivery::Cancelled);
            }
        }
        let clusters = view.by_cluster();
        let mut sent = Vec::new();
        for (cluster, event) in found.events {
            let Some(of) = clusters.get(&*cluster) else {
                continue;
            };
            let notification = self.enter(event, &of.origin, &of.label, of.deliver, now);
            sent.extend(of.deliver.then_some(notification));
        }
        (sent, judge)
    }
}

#[cfg(test)]
#[path = "alert_pass_tests.rs"]
mod tests;
