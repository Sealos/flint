//! One cluster's problems as counted objects, so every view counts them the same way.
//!
//! [`ProblemSummariser::tally`](crate::dashboard::ProblemSummariser::tally) turns one pass's
//! problems into [`ProblemObjects`]: each object with a problem once, after the hold-down, with the
//! worst severity of its problems. The dashboard tiles ([`ProblemObjects::counts`]), the objects a
//! tile opens ([`ProblemObjects::in_category`]), the per-kind and per-namespace counts of the
//! resource lists ([`ProblemObjects::of_kind`]) and a cluster's badge ([`ProblemObjects::badge`])
//! all read the same objects.
//!
//! # Unit
//!
//! A count is a number of objects, never of problems: a pod with two crash-looping containers is
//! one failing pod, critical once.
//!
//! # Settling
//!
//! A problem still inside its hold-down is left out of every count and every object list here,
//! and listed in [`ProblemObjects::settling`] instead. Nothing downstream filters it again.
//!
//! # Unread categories
//!
//! A category that could not be read in full has no count and no tile list, since neither could
//! be told. Its known objects still count in the badge, which says it is incomplete: a short
//! Deployment shows while DaemonSets cannot be read.
//!
//! # Grouped objects
//!
//! An ExternalSecret that fails only because of its store's problem is grouped under that problem:
//! it is not counted on its tile or in the badge, which count the cause once, but it is a row of
//! its own kind's list, so it counts in [`ProblemObjects::of_kind`].

// module-tests: problem_objects_tests.rs

use std::collections::HashMap;

use crate::dashboard::{ProblemCategory, ProblemCounts};
use crate::external_secrets::{EsKind, health::Subject as EsSubject};
use crate::problems::{ProblemId, ProblemSeverity, ProblemSubject, Scaler, WorkloadKind};

/// The kind of object a problem is counted against: one resource list each.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum ObjectKind {
    Pods,
    Nodes,
    Jobs,
    Deployments,
    StatefulSets,
    DaemonSets,
    Hpas,
    ScaledObjects,
    NodePools,
    NodeClaims,
    ExternalSecrets,
    ClusterExternalSecrets,
    SecretStores,
    ClusterSecretStores,
    /// Helm releases are no resource: their rows open the cluster's Helm releases.
    HelmReleases,
    ArgoApplications,
    FluxKustomizations,
    FluxHelmReleases,
}

impl ObjectKind {
    /// Every kind, in display order.
    pub const ALL: [Self; 18] = [
        Self::Pods,
        Self::Nodes,
        Self::Jobs,
        Self::Deployments,
        Self::StatefulSets,
        Self::DaemonSets,
        Self::Hpas,
        Self::ScaledObjects,
        Self::NodePools,
        Self::NodeClaims,
        Self::ExternalSecrets,
        Self::ClusterExternalSecrets,
        Self::SecretStores,
        Self::ClusterSecretStores,
        Self::HelmReleases,
        Self::ArgoApplications,
        Self::FluxKustomizations,
        Self::FluxHelmReleases,
    ];

    /// The kind of an autoscaler's objects.
    pub const fn of_scaler(scaler: Scaler) -> Self {
        match scaler {
            Scaler::Hpa => Self::Hpas,
            Scaler::Keda => Self::ScaledObjects,
            Scaler::NodePool => Self::NodePools,
            Scaler::NodeClaim => Self::NodeClaims,
        }
    }

    /// The kind of an External Secrets resource.
    pub const fn of_external_secrets(kind: EsKind) -> Self {
        match kind {
            EsKind::ExternalSecret => Self::ExternalSecrets,
            EsKind::ClusterExternalSecret => Self::ClusterExternalSecrets,
            EsKind::SecretStore => Self::SecretStores,
            EsKind::ClusterSecretStore => Self::ClusterSecretStores,
        }
    }

    /// The tile its objects count on.
    pub const fn category(self) -> ProblemCategory {
        match self {
            Self::Pods => ProblemCategory::FailingPods,
            Self::Nodes => ProblemCategory::NotReadyNodes,
            Self::Jobs => ProblemCategory::FailedJobs,
            Self::Deployments | Self::StatefulSets | Self::DaemonSets => {
                ProblemCategory::ShortWorkloads
            }
            Self::Hpas => ProblemCategory::Hpas,
            Self::ScaledObjects => ProblemCategory::Keda,
            Self::NodePools | Self::NodeClaims => ProblemCategory::Karpenter,
            Self::ExternalSecrets
            | Self::ClusterExternalSecrets
            | Self::SecretStores
            | Self::ClusterSecretStores => ProblemCategory::ExternalSecrets,
            Self::HelmReleases => ProblemCategory::HelmReleases,
            Self::ArgoApplications => ProblemCategory::ArgoApplications,
            Self::FluxKustomizations => ProblemCategory::FluxKustomizations,
            Self::FluxHelmReleases => ProblemCategory::FluxHelmReleases,
        }
    }

    const fn index(self) -> usize {
        self as usize
    }
}

/// One object with at least one counted problem.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProblemObject {
    pub kind: ObjectKind,
    /// `None` for a cluster-scoped object.
    pub namespace: Option<String>,
    pub name: String,
    /// Tells a recreated object from the one before, where the server gave one.
    pub uid: Option<String>,
    /// The worst severity of its problems.
    pub severity: ProblemSeverity,
    /// Grouped under another object's problem: listed with its kind, but not counted on a tile or
    /// in the badge. See the [module docs](self#grouped-objects).
    pub grouped: bool,
}

impl ProblemObject {
    /// The tile it counts on.
    pub const fn category(&self) -> ProblemCategory {
        self.kind.category()
    }

    /// The object a problem is about: the pod of a container, the workload of a shortfall.
    pub fn of_subject(subject: &ProblemSubject, severity: ProblemSeverity) -> Self {
        let owned = |namespace: &str| Some(namespace.to_owned()).filter(|n| !n.is_empty());
        let (kind, namespace, name, uid) = match subject {
            ProblemSubject::Container {
                namespace,
                pod,
                pod_uid,
                ..
            } => (ObjectKind::Pods, owned(namespace), pod, pod_uid),
            ProblemSubject::Pod {
                namespace,
                name,
                uid,
            } => (ObjectKind::Pods, owned(namespace), name, uid),
            ProblemSubject::Node { name, uid } => (ObjectKind::Nodes, None, name, uid),
            ProblemSubject::Job {
                namespace,
                name,
                uid,
            } => (ObjectKind::Jobs, owned(namespace), name, uid),
            ProblemSubject::Workload {
                kind,
                namespace,
                name,
                uid,
            } => {
                let kind = match kind {
                    WorkloadKind::Deployment => ObjectKind::Deployments,
                    WorkloadKind::StatefulSet => ObjectKind::StatefulSets,
                    WorkloadKind::DaemonSet => ObjectKind::DaemonSets,
                };
                (kind, owned(namespace), name, uid)
            }
            ProblemSubject::Scaler {
                scaler,
                namespace,
                name,
                uid,
            } => (ObjectKind::of_scaler(*scaler), owned(namespace), name, uid),
            ProblemSubject::ExternalSecrets(subject) => {
                return Self::of_external_secrets(subject, severity, false);
            }
            ProblemSubject::GitOps {
                kind,
                namespace,
                name,
                uid,
            } => (
                match kind {
                    crate::problems::GitOpsKind::ArgoApplication => ObjectKind::ArgoApplications,
                    crate::problems::GitOpsKind::FluxKustomization => {
                        ObjectKind::FluxKustomizations
                    }
                    crate::problems::GitOpsKind::FluxHelmRelease => ObjectKind::FluxHelmReleases,
                },
                owned(namespace),
                name,
                uid,
            ),
            ProblemSubject::HelmRelease { namespace, name } => {
                (ObjectKind::HelmReleases, owned(namespace), name, &None)
            }
        };
        Self {
            kind,
            namespace,
            name: name.clone(),
            uid: uid.clone().filter(|uid| !uid.is_empty()),
            severity,
            grouped: false,
        }
    }

    fn of_external_secrets(subject: &EsSubject, severity: ProblemSeverity, grouped: bool) -> Self {
        Self {
            kind: ObjectKind::of_external_secrets(subject.kind),
            namespace: subject.namespace.clone().filter(|n| !n.is_empty()),
            name: subject.name.clone(),
            uid: subject.uid.clone().filter(|uid| !uid.is_empty()),
            severity,
            grouped,
        }
    }

    /// What tells two objects apart: the same object reported twice has the same key.
    fn key(&self) -> ObjectKey {
        ObjectKey {
            kind: self.kind,
            namespace: self.namespace.clone(),
            name: self.name.clone(),
            uid: self.uid.clone(),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct ObjectKey {
    kind: ObjectKind,
    namespace: Option<String>,
    name: String,
    uid: Option<String>,
}

/// The objects of one kind with problems, as its list counts them.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct KindTally {
    count: u32,
    worst: Option<ProblemSeverity>,
    by_namespace: HashMap<String, (u32, ProblemSeverity)>,
}

impl KindTally {
    /// How many objects of the kind have a problem.
    pub fn count(&self) -> u32 {
        self.count
    }

    /// How many are in `namespace`. Zero for a cluster-scoped kind.
    pub fn in_namespace(&self, namespace: &str) -> u32 {
        self.by_namespace
            .get(namespace)
            .map_or(0, |&(count, _)| count)
    }

    /// How many are in `namespaces`; all of them when none is chosen or the kind is
    /// cluster-scoped.
    pub fn in_namespaces(&self, namespaces: &[String]) -> u32 {
        self.summary_in_namespaces(namespaces).0
    }

    /// The count and worst severity in the same scope as [`Self::in_namespaces`].
    pub fn summary_in_namespaces(&self, namespaces: &[String]) -> (u32, Option<ProblemSeverity>) {
        if namespaces.is_empty() || self.by_namespace.is_empty() {
            return (self.count, self.worst);
        }
        namespaces
            .iter()
            .filter_map(|namespace| self.by_namespace.get(namespace))
            .fold((0u32, None), |(total, worst), &(count, severity)| {
                (total.saturating_add(count), worst.max(Some(severity)))
            })
    }

    fn add(&mut self, object: &ProblemObject) {
        self.count = self.count.saturating_add(1);
        self.worst = self.worst.max(Some(object.severity));
        if let Some(namespace) = &object.namespace {
            let (count, worst) = self
                .by_namespace
                .entry(namespace.clone())
                .or_insert((0, object.severity));
            *count = count.saturating_add(1);
            *worst = (*worst).max(object.severity);
        }
    }
}

/// A cluster's problem objects by severity, for its badge.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct SeverityCounts {
    pub critical: u32,
    pub warning: u32,
    /// Some category could not be read, so there may be more than these.
    pub incomplete: bool,
}

impl SeverityCounts {
    pub fn total(&self) -> u32 {
        self.critical.saturating_add(self.warning)
    }
}

/// One cluster's problems at one moment, counted once. See the [module docs](self).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProblemObjects {
    /// Each object once, in the order its first problem came.
    objects: Vec<ProblemObject>,
    counts: ProblemCounts,
    by_kind: [KindTally; ObjectKind::ALL.len()],
    settling: Vec<ProblemId>,
}

impl Default for ProblemObjects {
    fn default() -> Self {
        Self::unavailable()
    }
}

impl ProblemObjects {
    /// Nothing could be read: every count unknown, no objects.
    pub fn unavailable() -> Self {
        Self {
            objects: Vec::new(),
            counts: ProblemCounts::from_fn(|_| None),
            by_kind: Default::default(),
            settling: Vec::new(),
        }
    }

    /// The objects of `problems` with every category read, leaving out the `settling` ones. For a
    /// pass whose hold-downs were already judged elsewhere. Tests only: a feed's pass comes from
    /// the summariser.
    #[cfg(any(test, feature = "test-support"))]
    pub fn from_problems(problems: &[crate::problems::Problem], settling: &[ProblemId]) -> Self {
        let mut objects = ObjectsBuilder::new();
        for problem in problems {
            if settling.contains(&problem.id) {
                objects.settling(&problem.id);
            } else {
                objects.add(&problem.id.subject, problem.severity());
            }
        }
        objects.finish(|_| true, 0, 0)
    }

    /// The tile counts.
    pub fn counts(&self) -> &ProblemCounts {
        &self.counts
    }

    /// Every object with a counted problem, grouped ones included, in no meaningful order.
    pub fn objects(&self) -> &[ProblemObject] {
        &self.objects
    }

    /// The objects `category`'s tile counts, which its list shows. `None` when the category could
    /// not be read, as its count is. Warning events and pending claims are counted by the caller
    /// and have no objects here, so theirs is always empty.
    pub fn in_category(
        &self,
        category: ProblemCategory,
    ) -> Option<impl Iterator<Item = &ProblemObject>> {
        self.counts.get(category)?;
        Some(
            self.objects
                .iter()
                .filter(move |object| !object.grouped && object.category() == category),
        )
    }

    /// The objects of `kind` with a problem, grouped ones included. Whether the kind could be
    /// read is the caller's: [`TelemetrySnapshot::kind_problems`](crate::telemetry::TelemetrySnapshot::kind_problems) answers it.
    pub fn of_kind(&self, kind: ObjectKind) -> &KindTally {
        &self.by_kind[kind.index()]
    }

    /// Per namespace, how many objects the tiles in `categories` count.
    pub fn by_namespace(&self, categories: &[ProblemCategory]) -> HashMap<String, u32> {
        let mut counts = HashMap::<String, u32>::new();
        for object in self.counted() {
            if let Some(namespace) = &object.namespace
                && categories.contains(&object.category())
            {
                let count = counts.entry(namespace.clone()).or_default();
                *count = count.saturating_add(1);
            }
        }
        counts
    }

    /// Every object with a known problem past its hold-down, once, by its worst severity. Unlike
    /// the tile counts it keeps the known problems of a category that could not be read in full,
    /// such as a short Deployment while DaemonSets cannot be read, and says the count is
    /// incomplete instead: a watching tool must not hide a problem it knows about.
    pub fn badge(&self) -> SeverityCounts {
        let mut counts = SeverityCounts {
            // Warning events and pending claims are the caller's, and have no objects here.
            incomplete: ProblemCategory::ALL.into_iter().any(|category| {
                !matches!(
                    category,
                    ProblemCategory::WarningEvents | ProblemCategory::PendingClaims
                ) && self.counts.get(category).is_none()
            }),
            ..SeverityCounts::default()
        };
        for object in self.objects.iter().filter(|object| !object.grouped) {
            match object.severity {
                ProblemSeverity::Critical => counts.critical = counts.critical.saturating_add(1),
                ProblemSeverity::Warning => counts.warning = counts.warning.saturating_add(1),
            }
        }
        counts
    }

    /// Problems found but not counted yet, because their hold-down has not passed.
    pub fn settling(&self) -> &[ProblemId] {
        &self.settling
    }

    /// The objects a tile counts, in categories that could be read.
    fn counted(&self) -> impl Iterator<Item = &ProblemObject> {
        self.objects
            .iter()
            .filter(|object| !object.grouped && self.counts.get(object.category()).is_some())
    }

    /// Adds ExternalSecrets grouped under another problem, as rows of their own kinds.
    pub fn add_grouped<'a>(&mut self, subjects: impl IntoIterator<Item = &'a EsSubject>) {
        let mut seen: std::collections::HashSet<ObjectKey> =
            self.objects.iter().map(ProblemObject::key).collect();
        for subject in subjects {
            // A grouped failure is a warning: its cause is counted, and graded, on its own.
            let object =
                ProblemObject::of_external_secrets(subject, ProblemSeverity::Warning, true);
            if seen.insert(object.key()) {
                self.by_kind[object.kind.index()].add(&object);
                self.objects.push(object);
            }
        }
    }
}

/// Builds [`ProblemObjects`] from one pass, deduplicating objects as problems come in.
pub(crate) struct ObjectsBuilder {
    objects: Vec<ProblemObject>,
    index: HashMap<ObjectKey, usize>,
    settling: Vec<ProblemId>,
}

impl ObjectsBuilder {
    pub(crate) fn new() -> Self {
        Self {
            objects: Vec::new(),
            index: HashMap::new(),
            settling: Vec::new(),
        }
    }

    /// A problem still inside its hold-down.
    pub(crate) fn settling(&mut self, id: &ProblemId) {
        self.settling.push(id.clone());
    }

    /// A counted problem about `subject`.
    pub(crate) fn add(&mut self, subject: &ProblemSubject, severity: ProblemSeverity) {
        let object = ProblemObject::of_subject(subject, severity);
        match self.index.entry(object.key()) {
            std::collections::hash_map::Entry::Occupied(at) => {
                let known = &mut self.objects[*at.get()];
                known.severity = known.severity.max(severity);
            }
            std::collections::hash_map::Entry::Vacant(at) => {
                at.insert(self.objects.len());
                self.objects.push(object);
            }
        }
    }

    /// The objects, with `known(category)` telling which categories could be read, and the
    /// counts of the two tiles that have no objects here.
    pub(crate) fn finish(
        self,
        known: impl Fn(ProblemCategory) -> bool,
        warning_events: u32,
        pending_claims: u32,
    ) -> ProblemObjects {
        let mut by_kind: [KindTally; ObjectKind::ALL.len()] = Default::default();
        let mut tiles = [0u32; ProblemCategory::ALL.len()];
        for object in &self.objects {
            by_kind[object.kind.index()].add(object);
            let tile = &mut tiles[object.category().index()];
            *tile = tile.saturating_add(1);
        }
        tiles[ProblemCategory::WarningEvents.index()] = warning_events;
        tiles[ProblemCategory::PendingClaims.index()] = pending_claims;
        ProblemObjects {
            counts: ProblemCounts::from_fn(|category| {
                known(category).then_some(tiles[category.index()])
            }),
            objects: self.objects,
            by_kind,
            settling: self.settling,
        }
    }
}

#[cfg(test)]
#[path = "problem_objects_tests.rs"]
mod tests;
