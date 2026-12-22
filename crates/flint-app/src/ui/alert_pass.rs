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
//! - **Timed by its start.** Hold-downs, cooldowns and an incident's time count from when the pass
//!   read the feeds, however late its answer is.

// module-tests: alert_pass_tests.rs

use std::borrow::Cow;
use std::collections::{BTreeSet, HashMap, HashSet};
use std::panic::AssertUnwindSafe;
use std::sync::Arc;

use flint_core::alerts::{
    AlertConfig, AlertEngine, AlertEvent, AlertKey, ClusterLimitReached, ClusterSnapshot,
    CoverageLoss,
};
use flint_core::discovery::ClusterDiscovery;
use flint_core::problems::{Problem, ProblemKind};
use flint_core::settings::server_identity;
use flint_core::suppressions::Suppression;
use flint_core::telemetry::{Availability, KeptCoverage, TelemetrySnapshot};
use flint_core::thresholds::Thresholds;
use gpui_kit::Task;
use jiff::{SignedDuration, Timestamp};

use super::{
    ALL_KINDS, AlertOrigin, AlertTracker, Delivery, Reading, RecentAlert, UNWATCHED_GRACE,
    coverage_loss, out_of_scope_kinds,
};
use crate::notifications::Notification;

/// Whether kubeconfig lists a cluster.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Presence {
    Listed,
    /// A kubeconfig file that can't be read could still define or change it: nothing new is known.
    Paused,
    /// It is kept watching, and its context is gone.
    Missing,
}

/// What decides a pass for one cluster, besides what its feed holds.
#[derive(Clone, Debug, PartialEq)]
pub(super) struct Standing {
    pub(super) cluster: Arc<str>,
    pub(super) origin: AlertOrigin,
    /// What a notification calls it ([`flint_core::display::ClusterNames::with_real`]).
    pub(super) label: String,
    /// Whether kubeconfig lists it.
    pub(super) presence: Presence,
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
            Self::Missing => Reading::Missing,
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
    unacknowledged: Vec<Unacknowledged>,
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
        let suppressing = held
            .iter()
            .chain(earlier.iter().flat_map(|seen| &seen.held))
            .any(Held::suppresses)
            || view
                .clusters
                .iter()
                .any(|cluster| !cluster.rules.is_empty());
        let unacknowledged = inbox.begin(&view, suppressing, now);
        Self {
            earlier,
            seen: Seen { view, held, now },
            unacknowledged,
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
                judge.observe(view, seen, &self.unacknowledged, &mut found);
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

/// What a pass found.
#[derive(Default)]
struct Found {
    /// What to report of each cluster and when it was read, in the order to report it. A message
    /// about several clusters is with the first of them.
    events: Vec<(Arc<str>, AlertEvent, Timestamp)>,
    /// Clusters the last reading could check for every kind of problem.
    checked: BTreeSet<Arc<str>>,
    /// The tag of each alert in the inbox whose problem is suppressed.
    suppressed: Vec<String>,
    /// Clusters no longer missing from kubeconfig whose alert saying so is over.
    back: BTreeSet<Arc<str>>,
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
    /// The clusters whose context was gone when kubeconfig was last known.
    missing: HashSet<Arc<str>>,
    /// The clusters back on the server they left, and since when, until a full check or until
    /// their outage is told again for what keeps it going now.
    returned: HashMap<Arc<str>, Timestamp>,
    /// [`View::grace`] of the last pass.
    grace: SignedDuration,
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
            missing: HashSet::new(),
            returned: HashMap::new(),
            grace: config.coverage_loss_after,
            unwatched_since: HashMap::new(),
            turned_off: HashMap::new(),
            #[cfg(test)]
            panics: false,
        }
    }

    fn set_coverage_loss_after(&mut self, grace: SignedDuration) {
        self.grace = grace;
        self.engine.set_coverage_loss_after(grace);
        self.quiet_engine.set_coverage_loss_after(grace);
    }

    fn forget(&mut self, cluster: &str) {
        self.engine.forget(cluster);
        self.quiet_engine.forget(cluster);
        self.origins.remove(cluster);
        self.missing.remove(cluster);
        self.returned.remove(cluster);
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
    /// - what a rule hid that has gone since is neither closed nor counted as recovered;
    /// - problems found under other thresholds are not told. They leave the cluster unknown.
    fn observe(
        &mut self,
        view: &View,
        seen: &Seen,
        unacknowledged: &[Unacknowledged],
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
        self.missing.retain(|known| listed.contains(&**known));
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
                input.to_mut().watching = false;
            }
            let input = &*input;
            match input.presence {
                Presence::Missing => {
                    self.missing.insert(Arc::clone(&input.cluster));
                }
                // It may be back or still gone: what was told of it stands until that is known.
                Presence::Paused if self.missing.contains(&input.cluster) => {
                    self.engine_of(&input.cluster).mark_unknown(&input.cluster);
                    continue;
                }
                Presence::Paused => {}
                Presence::Listed if self.missing.remove(&input.cluster) => {
                    self.returned(input, now, found);
                }
                Presence::Listed => {}
            }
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
                || (input.deliver && turned_off.is_some_and(|before| before != input.turned_off))
            {
                self.carry(&input.cluster, input.deliver);
            }
            let events = match reading {
                Reading::NotWatched if !input.watching => {
                    self.note_unwatched(&input.cluster, now);
                    if !self.origins.contains_key(&input.cluster) {
                        found.back.insert(Arc::clone(&input.cluster));
                    }
                    continue;
                }
                Reading::Lost | Reading::NotWatched | Reading::SignIn | Reading::Missing => {
                    self.unwatched_since.remove(&input.cluster);
                    self.retell_overdue(&input.cluster, now, found);
                    self.unavailable(input, reading, now)
                }
                Reading::Feed { snapshot, .. } | Reading::Kept { snapshot, .. } => {
                    self.unwatched_since.remove(&input.cluster);
                    if input.thresholds != then.thresholds && !snapshot.problems.is_empty() {
                        self.engine_of(&input.cluster).mark_unknown(&input.cluster);
                        continue;
                    }
                    let shown = Shown::of(input, snapshot, input.rules != then.rules, now);
                    found.note_suppressed(input, &shown.suppressed, unacknowledged);
                    self.read(input, reading, snapshot, &shown, found, now)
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
                .extend(events.map(|event| (Arc::clone(&input.cluster), event, now)));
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
            (found.events).extend(event.map(|event| (cluster, event, now)));
        }
    }

    /// A pass over a cluster with a feed, whose last snapshot is `snapshot` and shows `shown`.
    fn read(
        &mut self,
        input: &Standing,
        reading: Reading<'_>,
        snapshot: &TelemetrySnapshot,
        shown: &Shown<'_>,
        found: &mut Found,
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
            && shown.unverified.is_empty();
        if full {
            found.checked.insert(Arc::clone(&input.cluster));
            self.returned.remove(&input.cluster);
        } else {
            self.retell_overdue(&input.cluster, now, found);
        }
        let engine = self.engine_of(&input.cluster);
        engine.suppress(&input.cluster, &shown.suppressed);
        if matches!(snapshot.alert_snapshot(), ClusterSnapshot::Unavailable) {
            return self.unavailable(input, reading, now);
        }
        let pass = ClusterSnapshot::Available {
            problems: &shown.problems,
            unchecked: &unchecked,
            unverified: &shown.unverified,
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

    /// `input`'s cluster is in kubeconfig again. On the server it left, in a new slot, it goes on
    /// with its history, so the outage told meanwhile ends with its next full check. On another
    /// server nothing of it carries over.
    fn returned(&mut self, input: &Standing, now: Timestamp, found: &mut Found) {
        let cluster = &input.cluster;
        // One gone before this run is known by its saved entry, which may lack a trailing slash.
        let identity = |origin: &AlertOrigin| {
            let server = origin.pin.server.as_deref();
            server.map(|server| server_identity(server).to_owned())
        };
        match self.origins.get_mut(cluster) {
            Some(origin) if identity(origin) == identity(&input.origin) => {
                *origin = input.origin.clone();
                self.returned.insert(Arc::clone(cluster), now);
            }
            _ => {
                self.forget(cluster);
                found.back.insert(Arc::clone(cluster));
            }
        }
    }

    /// Ends the report that `cluster` left kubeconfig once it has been back for [`View::grace`] with no full
    /// check, so what keeps it from being checked now is told instead.
    fn retell_overdue(&mut self, cluster: &Arc<str>, now: Timestamp, found: &mut Found) {
        if (self.returned.get(cluster)).is_some_and(|back| now.duration_since(*back) >= self.grace)
        {
            self.returned.remove(cluster);
            self.engine_of(cluster).retell_outage(cluster);
            found.back.insert(Arc::clone(cluster));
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
                Reading::Missing => CoverageLoss::NotInKubeconfig,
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

/// What a reading shows under the suppressions that hold now.
struct Shown<'a> {
    problems: Cow<'a, [Problem]>,
    suppressed: Cow<'a, [AlertKey]>,
    unverified: Cow<'a, [AlertKey]>,
}

impl<'a> Shown<'a> {
    /// What `snapshot` shows. The problems `input`'s suppressions hide are left out if it still
    /// shows any: a feed follows a new rule a moment later, and until then would have them told. With
    /// `rules_changed` since it was read, what it hid is unknown, as the rule may have gone.
    fn of(
        input: &Standing,
        snapshot: &'a TelemetrySnapshot,
        rules_changed: bool,
        now: Timestamp,
    ) -> Self {
        let mut shown = Self {
            problems: Cow::Borrowed(&snapshot.problems),
            suppressed: Cow::Borrowed(&snapshot.suppressed),
            unverified: Cow::Borrowed(&snapshot.unverified),
        };
        if rules_changed && !snapshot.suppressed.is_empty() {
            let hidden = std::mem::take(&mut shown.suppressed);
            shown.unverified.to_mut().extend_from_slice(&hidden);
        }
        let server = input.origin.pin.server.as_deref();
        let hides = |problem: &Problem| {
            server.is_some_and(|server| {
                (input.rules.iter()).any(|rule| rule.matches(server, problem, now))
            })
        };
        if input.rules.is_empty() || !snapshot.problems.iter().any(hides) {
            return shown;
        }
        let (hidden, open): (Vec<_>, Vec<_>) = snapshot.problems.iter().cloned().partition(hides);
        let key = |problem: &Problem| {
            AlertKey::of(problem.kind(), &problem.id.subject, problem.owner.as_ref())
        };
        // Several problems can share one alert. It stays open while any of them shows.
        let keys: HashSet<AlertKey> = open.iter().map(key).collect();
        let hidden = hidden.iter().map(key).filter(|key| !keys.contains(key));
        shown.suppressed.to_mut().extend(hidden);
        shown.problems = Cow::Owned(open);
        shown
    }
}

impl Found {
    /// Notes which of `unacknowledged` are about a `suppressed` problem.
    fn note_suppressed(
        &mut self,
        input: &Standing,
        suppressed: &[AlertKey],
        unacknowledged: &[Unacknowledged],
    ) {
        if suppressed.is_empty() {
            return;
        }
        let keys: HashSet<&AlertKey> = suppressed.iter().collect();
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

    /// Closes what says that `cluster` is not in kubeconfig.
    fn close_missing(&mut self, cluster: &str) {
        let missing = |alert: &&mut RecentAlert| {
            &*alert.notification.cluster == cluster
                && !alert.acknowledged
                && matches!(
                    alert.event,
                    AlertEvent::ClusterUnavailable {
                        reason: Some(CoverageLoss::NotInKubeconfig),
                        ..
                    }
                )
        };
        for alert in self.recent.iter_mut().filter(missing) {
            alert.acknowledged = true;
            alert.snoozed_until = None;
            alert.changed();
        }
    }

    /// Enters the answer of a pass that still [holds](Judged::holds), and returns what to send.
    /// [`Judged::judge`] is the judge to go on with.
    pub(super) fn apply(&mut self, judged: &mut Judged) -> Vec<Notification> {
        let found = std::mem::take(&mut judged.found);
        for cluster in found.checked.union(&found.back) {
            self.close_missing(cluster);
        }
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
        let clusters = judged.seen.view.by_cluster();
        let mut sent = Vec::new();
        for (cluster, event, now) in found.events {
            let Some(of) = clusters.get(&*cluster) else {
                continue;
            };
            let notification = self.enter(event, &of.origin, &of.label, of.deliver, now);
            sent.extend(of.deliver.then_some(notification));
        }
        sent
    }
}

#[cfg(test)]
#[path = "alert_pass_tests.rs"]
mod tests;
