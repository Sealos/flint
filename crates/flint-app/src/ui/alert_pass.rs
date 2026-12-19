//! One alert pass, off the UI thread.
//!
//! [`AlertCenter`](super::AlertCenter) starts a pass with what every cluster's feed holds then
//! ([`PassInput`]) and the time. [`AlertJudge`], which owns the alert engines, works it out in the
//! background and answers with a [`Judged`]. The inbox stays on the UI thread, which takes the
//! answer in [`AlertTracker::apply`]: that work grows with the alerts to report, not with the
//! problems judged.
//!
//! - **One at a time, in order.** The judge moves into the running pass and back with its answer,
//!   so a second pass can't start before. One asked for meanwhile starts once the answer is in.
//! - **What was done meanwhile wins.** [`View`] is what the UI thread knew as the pass started. It
//!   is taken again for the answer. What was judged of a cluster that changed in between is given
//!   back to the engine ([`AlertEngine::retract`]), so it changes nothing here, and a later pass
//!   reports it if it still holds. An alert of a cluster muted in between is recorded, not sent.
//! - **Timed by its start.** Hold-downs, cooldowns and an incident's time count from when the
//!   pass read the feeds, however late its answer is.
//! - **All or nothing.** A pass runs on a copy of the judge. If it panics, the judge comes back as
//!   it was before: open alerts stay open, nothing told is told again, and what the failed pass
//!   would have found is found by the next one that works.

// module-tests: alert_pass_tests.rs

use std::collections::{BTreeSet, HashMap, HashSet};
use std::panic::AssertUnwindSafe;
use std::sync::Arc;

use flint_core::alerts::{
    AlertConfig, AlertEngine, AlertEvent, AlertKey, AlertSummary, ClusterLimitReached,
    ClusterSnapshot, CoverageLoss, combine_summaries,
};
use flint_core::discovery::ClusterDiscovery;
use flint_core::problems::ProblemKind;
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

/// What the UI thread knows of one cluster, besides what its feed holds.
#[derive(Clone, Debug)]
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
    /// How often its notifications were turned off in this run.
    pub(super) turned_off: u64,
    /// The suppressions set for it.
    pub(super) rules: Vec<Suppression>,
    pub(super) thresholds: Thresholds,
}

impl Standing {
    /// Whether what a pass that started at `then` judged may still be told.
    fn still_holds(&self, then: &Self) -> bool {
        self.origin == then.origin && self.followed && (self.watching || !then.watching)
    }

    /// Whether the rules that decide what counts as a problem are those of `then`.
    fn same_rules(&self, then: &Self) -> bool {
        self.rules == then.rules && self.thresholds == then.thresholds
    }

    /// Whether what was judged under `then` may be sent: never what arose before notifications
    /// were turned off, even if they are back on.
    fn sends(&self, then: &Self) -> bool {
        self.deliver && self.turned_off == then.turned_off
    }
}

/// What the UI thread knows of every cluster at one moment.
#[derive(Clone, Debug)]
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
    pub(super) fn suppresses(&self) -> bool {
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
    pub(super) view: View,
    /// What is known of each of [`View::clusters`], in its order.
    pub(super) held: Vec<Held>,
    pub(super) unacknowledged: Vec<Unacknowledged>,
    pub(super) now: Timestamp,
}

impl PassInput {
    /// Runs the pass. The feeds' snapshots are let go of here too: the last holder of one frees
    /// every problem in it.
    pub(super) fn judge(self, judge: AlertJudge) -> Answer {
        let mut trial = judge.clone();
        // On macOS a panic that leaves a background task ends the app. What it may leave half
        // done is the copy, which is dropped.
        let judged = std::panic::catch_unwind(AssertUnwindSafe(|| {
            let readings = self.held.iter().map(Held::reading);
            Judged::of(
                &mut trial,
                self.view,
                readings,
                &self.unacknowledged,
                self.now,
            )
        }));
        match judged {
            Ok(judged) => (trial, Some(judged)),
            Err(_) => (judge, None),
        }
    }
}

/// The judge, with what the pass decided. `None` if the pass failed, with the judge as before it.
pub(super) type Answer = (AlertJudge, Option<Judged>);

/// What a pass decided.
pub(super) struct Judged {
    /// What the UI thread knew as the pass started.
    view: View,
    pub(super) now: Timestamp,
    found: Found,
}

impl Judged {
    /// A pass over the clusters of `view`, with what `readings` says of each in the same order.
    pub(super) fn of<'a>(
        judge: &mut AlertJudge,
        view: View,
        readings: impl Iterator<Item = Reading<'a>>,
        unacknowledged: &[Unacknowledged],
        now: Timestamp,
    ) -> Self {
        judge.set_coverage_loss_after(view.grace);
        let found = judge.observe(&view.clusters, readings, unacknowledged, now);
        Self { view, now, found }
    }
}

/// What a pass found.
#[derive(Default)]
pub(super) struct Found {
    /// What to report of each cluster, in the order to report it.
    events: Vec<(Arc<str>, AlertEvent)>,
    /// The summaries the app-wide budget held back, of the clusters that notify and of those that
    /// do not.
    fleet: [Vec<AlertSummary>; 2],
    /// Clusters this pass could check for every kind of problem.
    checked: BTreeSet<Arc<str>>,
    /// The cluster and tag of each alert in the inbox whose problem is suppressed.
    suppressed: Vec<(Arc<str>, String)>,
}

/// A pass under way.
pub(super) struct Running {
    /// Gives the judge back with its answer, once.
    pub(super) answer: async_channel::Receiver<Answer>,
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

    /// Moves `cluster`'s incident state to the engine of its new kind, so what was open stays
    /// open there: nothing raised again, and a recovery still reported.
    fn switch_engine(&mut self, cluster: &Arc<str>, deliver: bool) {
        let (from, to) = if deliver {
            (&mut self.quiet_engine, &mut self.engine)
        } else {
            (&mut self.engine, &mut self.quiet_engine)
        };
        if let Some(history) = from.take_history(cluster) {
            to.adopt_history(cluster, history);
        }
        if deliver {
            self.quiet.remove(cluster);
        } else {
            self.quiet.insert(Arc::clone(cluster));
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
            // its new kind. Its alerts stay listed.
            if self.quiet.contains(&input.cluster) == input.deliver {
                self.switch_engine(&input.cluster, input.deliver);
            }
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
        found.fleet = [
            self.engine.take_fleet_summaries(now),
            self.quiet_engine.take_fleet_summaries(now),
        ];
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
                .map(|alert| (Arc::clone(&input.cluster), alert.tag.clone())),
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

    /// Takes the answer of a pass, with `now` what the UI thread knows as it arrives. Returns what
    /// to send. What no longer holds goes back to `judge`; see the [module docs](self).
    pub(super) fn apply(
        &mut self,
        judged: Judged,
        now: &View,
        judge: &mut AlertJudge,
    ) -> Vec<Notification> {
        let Judged {
            view,
            now: at,
            found,
        } = judged;
        let (then, current) = (view.by_cluster(), now.by_cluster());
        // Each cluster as the pass saw it and as it is, if what was judged of it still holds.
        let standing = |cluster: &str| {
            let (then, now) = (*then.get(cluster)?, *current.get(cluster)?);
            now.still_holds(then).then_some((then, now))
        };
        self.checked = found.checked;
        self.checked.retain(|cluster| standing(cluster).is_some());
        for (cluster, tag) in found.suppressed {
            if standing(&cluster).is_some_and(|(then, now)| now.same_rules(then)) {
                self.acknowledge(&tag);
                if self
                    .find(&tag)
                    .is_some_and(|entry| entry.delivery == Delivery::AwaitingPermission)
                {
                    self.delivered(&tag, Delivery::Cancelled);
                }
            }
        }
        let mut sent = Vec::new();
        let mut unused = Vec::new();
        for (cluster, event) in found.events {
            let held = standing(&cluster).filter(|(then, current)| match &event {
                AlertEvent::Raised(_) | AlertEvent::Resolved(_) => current.same_rules(then),
                AlertEvent::ClusterUnavailable { .. } => {
                    !current.watching || now.grace == view.grace
                }
                _ => true,
            });
            let Some((then, now)) = held else {
                unused.push((cluster, event));
                continue;
            };
            // A summary counts what arose while notifications were off.
            let summary = matches!(event, AlertEvent::Summary(_));
            let send = now.sends(then) && (then.deliver || !summary);
            let notification = self.enter(event, &now.origin, &now.label, send, at);
            sent.extend(send.then_some(notification));
        }
        for (cluster, event) in unused.iter().rev() {
            judge.engine_of(cluster).retract(event);
        }
        let engines = [&mut judge.engine, &mut judge.quiet_engine];
        for (engine, held) in engines.into_iter().zip(found.fleet) {
            if held.is_empty() {
                continue;
            }
            let (mut to_send, mut to_record, mut unused) = (Vec::new(), Vec::new(), Vec::new());
            for summary in held {
                match standing(&summary.cluster) {
                    Some((then, now)) if then.deliver && now.sends(then) => to_send.push(summary),
                    Some(_) => to_record.push(summary),
                    None => unused.push(summary),
                }
            }
            let told = !to_send.is_empty() || !to_record.is_empty();
            engine.hold_again(unused, told);
            for (summaries, send) in [(to_send, true), (to_record, false)] {
                let Some(first) = summaries.first().map(|s| Arc::clone(&s.cluster)) else {
                    continue;
                };
                if let (Some(event), Some((_, now))) =
                    (combine_summaries(summaries), standing(&first))
                {
                    let notification = self.enter(event, &now.origin, &now.label, send, at);
                    sent.extend(send.then_some(notification));
                }
            }
        }
        sent
    }
}

#[cfg(test)]
#[path = "alert_pass_tests.rs"]
mod tests;
