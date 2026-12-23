//! The "Problems now" counts of a cluster dashboard (ADR-0017).
//!
//! Everything here is pure: callers pass what they already hold and the current time, and nothing
//! touches the network. [`ProblemSummariser`] turns one cluster's [`ProblemSnapshot`] into
//! [`ProblemCounts`], and [`ProblemTotals`] adds the counts of several clusters for a cluster set.
//!
//! # Counting
//!
//! A count is the number of objects its filtered list would show, so a pod with two failing
//! containers is one failing pod. [`ProblemSummariser::tally`] gives those objects as
//! [`ProblemObjects`], which every view reads so none counts differently (#1263).
//!
//! # Missing data
//!
//! A category that could not be read is unknown, never zero, and stays unknown in
//! [`ProblemCounts::level`]. Cluster-set totals report how many clusters they could not count, and
//! [`AttentionRank`] never orders an unreadable cluster as the healthiest.
//!
//! # Hold-down
//!
//! StatefulSet and DaemonSet shortfalls and undated GitOps drift or suspension count only
//! after [`Problem::hold_down`]. Keep one summariser per cluster across passes. A pass that
//! could not check the category leaves the wait running.

// module-tests: dashboard_tests.rs

use std::cmp::Reverse;
use std::collections::{HashMap, HashSet};

use k8s_openapi::api::core::v1::{Event, PersistentVolumeClaim};
use k8s_openapi::jiff::{SignedDuration, Timestamp};

use crate::problem_objects::{ObjectsBuilder, ProblemObjects};
use crate::problems::{Problem, ProblemId, ProblemKind, Scaler};
use crate::thresholds::{ThresholdLevel, ThresholdMetric, Thresholds};

/// How far back a Warning event counts.
pub const WARNING_EVENT_WINDOW: SignedDuration = SignedDuration::from_secs(60 * 60);

/// One count on the dashboard.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum ProblemCategory {
    /// Pods with a crash-looping, OOM-killed or image-pull-failing container.
    FailingPods,
    /// Nodes that are not ready.
    NotReadyNodes,
    /// Warning events in the last hour.
    WarningEvents,
    /// PersistentVolumeClaims still pending.
    PendingClaims,
    /// Jobs that finished as failed.
    FailedJobs,
    /// Deployments, StatefulSets and DaemonSets short of their desired replicas.
    ShortWorkloads,
    /// HorizontalPodAutoscalers that cannot scale or have stayed at their maximum.
    Hpas,
    /// KEDA ScaledObjects that cannot scale or have stayed at their maximum.
    Keda,
    /// Karpenter NodePools that cannot launch nodes or have stayed at a resource limit, and
    /// NodeClaims whose node is stuck on the way into the cluster: one count per autoscaler.
    Karpenter,
    /// Grouped failures across the four External Secrets kinds.
    ExternalSecrets,
    /// Helm releases whose latest revision failed or is stuck pending.
    HelmReleases,
    ArgoApplications,
    FluxKustomizations,
    FluxHelmReleases,
}

impl ProblemCategory {
    /// Every category, in display order.
    pub const ALL: [Self; 14] = [
        Self::FailingPods,
        Self::NotReadyNodes,
        Self::WarningEvents,
        Self::PendingClaims,
        Self::FailedJobs,
        Self::ShortWorkloads,
        Self::Hpas,
        Self::Keda,
        Self::Karpenter,
        Self::ExternalSecrets,
        Self::HelmReleases,
        Self::ArgoApplications,
        Self::FluxKustomizations,
        Self::FluxHelmReleases,
    ];

    /// The category of an autoscaler's problems. Each autoscaler has its own; Karpenter's
    /// NodePools and NodeClaims are one autoscaler.
    pub const fn of_scaler(scaler: Scaler) -> Self {
        match scaler {
            Scaler::Hpa => Self::Hpas,
            Scaler::Keda => Self::Keda,
            Scaler::NodePool | Scaler::NodeClaim => Self::Karpenter,
        }
    }

    /// Whether a dashboard shows this count only when it is not zero. An autoscaler's count is
    /// one: most clusters never have a problem with one, and some run none.
    pub const fn hidden_when_zero(self) -> bool {
        matches!(
            self,
            Self::Hpas
                | Self::Keda
                | Self::Karpenter
                | Self::ExternalSecrets
                | Self::HelmReleases
                | Self::ArgoApplications
                | Self::FluxKustomizations
                | Self::FluxHelmReleases
        )
    }

    /// Whether its count opens a list of the objects behind it. Helm releases are no resource
    /// list: their problem rows open the cluster's Helm releases instead.
    pub const fn has_list(self) -> bool {
        !matches!(self, Self::HelmReleases)
    }

    /// The category a classified problem counts under.
    pub const fn of_kind(kind: ProblemKind) -> Self {
        match kind {
            ProblemKind::CrashLoop
            | ProblemKind::OomKilled
            | ProblemKind::ImagePull
            | ProblemKind::PodPending => Self::FailingPods,
            ProblemKind::NodeNotReady => Self::NotReadyNodes,
            ProblemKind::JobFailed => Self::FailedJobs,
            ProblemKind::WorkloadShort => Self::ShortWorkloads,
            ProblemKind::Scaling(scaler, _) => Self::of_scaler(scaler),
            ProblemKind::ExternalSecrets(..) => Self::ExternalSecrets,
            ProblemKind::HelmRelease(_) => Self::HelmReleases,
            ProblemKind::GitOps(crate::problems::GitOpsKind::ArgoApplication, _) => {
                Self::ArgoApplications
            }
            ProblemKind::GitOps(crate::problems::GitOpsKind::FluxKustomization, _) => {
                Self::FluxKustomizations
            }
            ProblemKind::GitOps(crate::problems::GitOpsKind::FluxHelmRelease, _) => {
                Self::FluxHelmReleases
            }
        }
    }

    /// The configurable threshold of this category. Without one, any count needs attention.
    pub const fn threshold(self) -> Option<ThresholdMetric> {
        match self {
            Self::WarningEvents => Some(ThresholdMetric::WarningEventsLastHour),
            Self::FailingPods
            | Self::NotReadyNodes
            | Self::PendingClaims
            | Self::FailedJobs
            | Self::ShortWorkloads
            | Self::Hpas
            | Self::Keda
            | Self::Karpenter
            | Self::ExternalSecrets
            | Self::ArgoApplications
            | Self::FluxKustomizations
            | Self::FluxHelmReleases
            | Self::HelmReleases => None,
        }
    }

    pub(crate) const fn index(self) -> usize {
        self as usize
    }
}

/// What is known about one cluster's problems at one moment.
#[derive(Clone, Copy, Debug)]
pub struct ProblemSnapshot<'a> {
    /// The classifier's problems for this cluster.
    pub problems: &'a [Problem],
    /// Categories that could not be read. Their counts and problems are ignored.
    pub unchecked: &'a [ProblemCategory],
    /// From [`count_recent_warnings`].
    pub warning_events: u32,
    /// From [`count_pending_claims`].
    pub pending_claims: u32,
}

impl ProblemSnapshot<'static> {
    /// A snapshot of a cluster that could not be read at all.
    pub const fn unavailable() -> Self {
        Self {
            problems: &[],
            unchecked: &ProblemCategory::ALL,
            warning_events: 0,
            pending_claims: 0,
        }
    }
}

/// One cluster's counts. A category is `None` when it could not be read.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ProblemCounts {
    counts: [Option<u32>; ProblemCategory::ALL.len()],
}

impl ProblemCounts {
    /// The counts `count` gives each category, `None` for one that could not be read.
    pub fn from_fn(count: impl Fn(ProblemCategory) -> Option<u32>) -> Self {
        Self {
            counts: ProblemCategory::ALL.map(count),
        }
    }

    /// The count of `category`, if it could be read.
    pub fn get(&self, category: ProblemCategory) -> Option<u32> {
        self.counts[category.index()]
    }

    /// The sum of every known count, saturating at `u32::MAX`.
    ///
    /// An unknown category adds nothing, so an unreadable cluster totals zero like a healthy one.
    /// Do not order clusters by this; use [`Self::attention_rank`].
    pub fn known_total(&self) -> u32 {
        self.counts
            .iter()
            .flatten()
            .fold(0, |total, count| total.saturating_add(*count))
    }

    /// Known problems for card status and ordering. A high warning-event rate counts as
    /// one problem, regardless of how many events were seen in the hour.
    pub fn problem_total(&self, thresholds: &Thresholds) -> u32 {
        ProblemCategory::ALL.into_iter().fold(0, |total, category| {
            let count = match category {
                ProblemCategory::WarningEvents => {
                    u32::from(self.level(category, thresholds) == ThresholdLevel::Warning)
                }
                _ => self.get(category).unwrap_or_default(),
            };
            total.saturating_add(count)
        })
    }

    /// How many categories could not be read.
    fn unknown_categories(&self) -> usize {
        self.counts.iter().filter(|count| count.is_none()).count()
    }

    /// This cluster's place in a worst-first order. See [`AttentionRank`].
    pub fn attention_rank(&self, thresholds: &Thresholds) -> AttentionRank {
        AttentionRank {
            known_problems: Reverse(self.problem_total(thresholds)),
            unknown_categories: Reverse(self.unknown_categories()),
        }
    }

    /// How `category` stands against `thresholds`.
    pub fn level(&self, category: ProblemCategory, thresholds: &Thresholds) -> ThresholdLevel {
        let count = self.get(category);
        match (category.threshold(), count) {
            (Some(metric), _) => thresholds.evaluate(metric, count.map(u64::from)),
            (None, None) => ThresholdLevel::Unknown,
            (None, Some(0)) => ThresholdLevel::Healthy,
            (None, Some(_)) => ThresholdLevel::Warning,
        }
    }

    /// The level of the category that needs the most attention.
    pub fn overall_level(&self, thresholds: &Thresholds) -> ThresholdLevel {
        ProblemCategory::ALL
            .into_iter()
            .map(|category| self.level(category, thresholds))
            .max()
            .unwrap_or(ThresholdLevel::Unknown)
    }
}

/// A sort key that puts the cluster needing the most attention first, so an ascending sort is
/// worst first.
///
/// Clusters compare by known problems, most first, then by unknown categories, most first. A
/// confirmed problem therefore outranks missing data: one known problem sorts ahead of a fully
/// unreadable cluster, while any unknown category sorts ahead of a fully healthy cluster.
///
/// Clusters with the same two numbers rank equal, whichever categories they fall in. Known
/// problems saturate as in [`ProblemCounts::problem_total`]. Callers that need a stable display
/// order break ties themselves, for example by cluster name.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct AttentionRank {
    // The derived order compares fields top to bottom, so their order is the ranking.
    known_problems: Reverse<u32>,
    unknown_categories: Reverse<usize>,
}

/// Counts added across clusters.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ProblemTotals {
    known: [u32; ProblemCategory::ALL.len()],
    unknown_clusters: [u32; ProblemCategory::ALL.len()],
}

impl ProblemTotals {
    /// Adds one cluster's counts.
    pub fn add(&mut self, counts: &ProblemCounts) {
        for category in ProblemCategory::ALL {
            let index = category.index();
            match counts.get(category) {
                Some(count) => self.known[index] = self.known[index].saturating_add(count),
                None => {
                    self.unknown_clusters[index] = self.unknown_clusters[index].saturating_add(1)
                }
            }
        }
    }

    /// The sum over the clusters that could read `category`.
    pub fn known(&self, category: ProblemCategory) -> u32 {
        self.known[category.index()]
    }

    /// How many clusters could not read `category`, so [`Self::known`] may be an undercount.
    pub fn unknown_clusters(&self, category: ProblemCategory) -> u32 {
        self.unknown_clusters[category.index()]
    }
}

impl<'a> FromIterator<&'a ProblemCounts> for ProblemTotals {
    fn from_iter<I: IntoIterator<Item = &'a ProblemCounts>>(clusters: I) -> Self {
        let mut totals = Self::default();
        for counts in clusters {
            totals.add(counts);
        }
        totals
    }
}

/// Summarises successive snapshots of one cluster. See the [module docs](self#hold-down).
#[derive(Clone, Debug, Default)]
pub struct ProblemSummariser {
    /// When each problem with a hold-down was first seen. Holds only currently open problems.
    first_seen: HashMap<ProblemId, Timestamp>,
}

impl ProblemSummariser {
    /// The counts of `snapshot`, taken at `now`.
    pub fn summarise(&mut self, snapshot: &ProblemSnapshot<'_>, now: Timestamp) -> ProblemCounts {
        *self.tally(snapshot, now).counts()
    }

    /// The objects of `snapshot` with a counted problem, taken at `now`, and the counts they add
    /// up to. A problem inside its hold-down is left out and listed as settling.
    pub fn tally(&mut self, snapshot: &ProblemSnapshot<'_>, now: Timestamp) -> ProblemObjects {
        self.tally_beside(snapshot, &[], now).0
    }

    /// [`Self::tally`], and how many of `hidden`, the problems suppressions leave out of
    /// `snapshot`, would be counted if nothing hid them. A hold-down goes on as a problem moves
    /// between the two.
    pub fn tally_beside(
        &mut self,
        snapshot: &ProblemSnapshot<'_>,
        hidden: &[Problem],
        now: Timestamp,
    ) -> (ProblemObjects, usize) {
        let unchecked = |category: ProblemCategory| snapshot.unchecked.contains(&category);
        let mut objects = ObjectsBuilder::new();
        let mut held = HashSet::new();
        let mut suppressed = 0;
        let shown = snapshot.problems.iter().map(|problem| (problem, true));
        for (problem, shows) in shown.chain(hidden.iter().map(|problem| (problem, false))) {
            // The wait runs even while the category's total is unknown: another kind in it may be
            // unreadable, and that says nothing about how long this problem has lasted.
            if let Some(hold_down) = problem.hold_down() {
                held.insert(&problem.id);
                let first = self.first_seen.entry(problem.id.clone()).or_insert(now);
                // A clock that moved back must not leave the wait longer than it should be.
                *first = (*first).min(now);
                if now.duration_since(*first) < hold_down {
                    if shows {
                        objects.settling(&problem.id);
                    }
                    continue;
                }
            }
            if shows {
                objects.add(&problem.id.subject, problem.severity());
            } else {
                suppressed += 1;
            }
        }
        self.first_seen
            .retain(|id, _| held.contains(id) || unchecked(ProblemCategory::of_kind(id.kind)));
        let objects = objects.finish(
            |category| !unchecked(category),
            snapshot.warning_events,
            snapshot.pending_claims,
        );
        (objects, suppressed)
    }

    /// Whether `problem`, from the pass just summarised, is not counted yet because its hold-down
    /// has not passed. One this summariser has no start time for has not been held at all.
    pub fn is_settling(&self, problem: &Problem, now: Timestamp) -> bool {
        problem.hold_down().is_some_and(|hold_down| {
            self.first_seen
                .get(&problem.id)
                .is_none_or(|first| now.duration_since(*first) < hold_down)
        })
    }
}

/// Failing pods and short workloads per namespace, from the counted objects of one pass.
///
/// These are the objects the dashboard's two pod and workload counts add up, so a namespace's
/// count and the cluster's agree, and a shortfall still inside its hold-down is left out as it is
/// there. `None` when the pass could not check either category, because a count that could not
/// be read must not show as zero.
pub fn namespace_problems(
    objects: &ProblemObjects,
    unchecked: &[ProblemKind],
) -> Option<HashMap<String, u32>> {
    let column = [
        ProblemCategory::FailingPods,
        ProblemCategory::ShortWorkloads,
    ];
    if unchecked
        .iter()
        .any(|kind| column.contains(&ProblemCategory::of_kind(*kind)))
    {
        return None;
    }
    Some(objects.by_namespace(&column))
}

/// How many of `events` are Warnings last seen within [`WARNING_EVENT_WINDOW`] of `now`.
///
/// Counts event objects, as the filtered list shows them, not their repeat counts. A time ahead
/// of `now` (clock skew) counts as recent, and an event with no time at all does not count.
pub fn count_recent_warnings<'a>(
    events: impl IntoIterator<Item = &'a Event>,
    now: Timestamp,
) -> u32 {
    saturating_count(events.into_iter().filter(|event| {
        event.type_.as_deref() == Some("Warning")
            && last_seen(event).is_some_and(|seen| now.duration_since(seen) < WARNING_EVENT_WINDOW)
    }))
}

/// How many of `claims` are pending and not being deleted.
pub fn count_pending_claims<'a>(
    claims: impl IntoIterator<Item = &'a PersistentVolumeClaim>,
) -> u32 {
    saturating_count(claims.into_iter().filter(|claim| {
        claim.metadata.deletion_timestamp.is_none()
            && claim
                .status
                .as_ref()
                .is_some_and(|status| status.phase.as_deref() == Some("Pending"))
    }))
}

/// The latest time an event records.
pub(crate) fn last_seen(event: &Event) -> Option<Timestamp> {
    let series = event.series.as_ref();
    [
        series
            .and_then(|s| s.last_observed_time.as_ref())
            .map(|t| t.0),
        event.last_timestamp.as_ref().map(|t| t.0),
        event.event_time.as_ref().map(|t| t.0),
        event.metadata.creation_timestamp.as_ref().map(|t| t.0),
    ]
    .into_iter()
    .flatten()
    .max()
}

fn saturating_count<T>(items: impl Iterator<Item = T>) -> u32 {
    u32::try_from(items.count()).unwrap_or(u32::MAX)
}

#[cfg(test)]
#[path = "dashboard_tests.rs"]
mod tests;
