//! The objects a feed holds: each kind cut down to what classification reads, in a store with a
//! hard limit. Server-supplied text and pod templates, which can hold credentials in environment
//! variables, are not kept.
//!
//! Watches change the stores under a lock. A pass takes a [`StoresSnapshot`] under that lock and
//! judges it without: the objects are shared, not copied.

use std::collections::{BTreeMap, HashMap};
use std::fmt::Debug;
use std::ops::Deref;

use k8s_openapi::api::apps::v1::{DaemonSet, Deployment, ReplicaSet, StatefulSet};
use k8s_openapi::api::autoscaling::v2::{
    HorizontalPodAutoscaler, HorizontalPodAutoscalerSpec, HorizontalPodAutoscalerStatus,
};
use k8s_openapi::api::batch::v1::{Job, JobStatus};
use k8s_openapi::api::core::v1::{
    ConfigMap, Container, ContainerState, ContainerStatus, Node, NodeSpec, NodeStatus, Pod,
    PodSpec, PodStatus, Secret,
};
use k8s_openapi::apimachinery::pkg::apis::meta::v1::ObjectMeta;
use kube::core::PartialObjectMeta;
use kube::{Client, Resource, api::Api};
use serde::de::DeserializeOwned;

use super::capacity::ALLOCATABLE_KEYS;
use super::chunks::{self, Chunks};
use super::external_secrets::{
    TargetChecks, WatchedClusterExternalSecret, WatchedClusterSecretStore, WatchedExternalSecret,
    WatchedSecretStore,
};
use super::pods::{ControllerCache, ControllerSlot, PodRead, PodSlot, PodTotals};
use super::served::{AddOnKind, Served};
use super::{KindCheck, WatchedKind};
use crate::autoscaler_hold::{HPA_HELD, KEDA_PAUSED, KEDA_PAUSED_REPLICAS};
use crate::helm::{Driver, OWNER_SELECTOR};
use crate::karpenter_protect::{DO_NOT_DISRUPT, NODE_POOL_LABEL};
use crate::problems::gitops::{ArgoApplication, FluxHelmRelease, FluxKustomization, GitOpsKind};
use crate::problems::{HELM_KEPT_LABELS, HelmRecord, NodeClaim, NodePool, ScaledObject, Scaler};

/// The most objects of one kind a feed holds.
pub const MAX_OBJECTS_PER_KIND: usize = 50_000;

/// An object's namespace (empty if cluster-scoped) and name.
type Key = (String, String);

fn key_of(meta: &ObjectMeta) -> Option<Key> {
    Some((
        meta.namespace.clone().unwrap_or_default(),
        meta.name.clone()?,
    ))
}

/// An object held, and what takes it back out of the totals.
#[derive(Debug)]
pub(super) struct Held<K: Tracked> {
    item: K,
    tally_slot: K::TallySlot,
}

/// The objects of one kind.
#[derive(Debug)]
pub(super) struct KindStore<K: Tracked> {
    pub(super) check: KindCheck,
    items: Chunks<Held<K>>,
    /// What the items add up to.
    totals: K::Totals,
    /// Where each object is in `items`. Empty in a [`StoresSnapshot`], which never changes.
    index: HashMap<Key, usize>,
}

/// The objects of one kind that can be relied on, as the classifier takes them.
#[derive(Debug)]
pub(super) struct Items<'a, K: Tracked>(&'a Chunks<Held<K>>);

impl<K: Tracked> Clone for Items<'_, K> {
    fn clone(&self) -> Self {
        *self
    }
}

impl<K: Tracked> Copy for Items<'_, K> {}

impl<'a, K: Tracked> Items<'a, K> {
    pub(super) fn len(self) -> usize {
        self.0.len()
    }

    pub(super) fn iter(self) -> <Self as IntoIterator>::IntoIter {
        self.into_iter()
    }
}

impl<'a, K: Tracked> IntoIterator for Items<'a, K> {
    type Item = &'a K;
    type IntoIter = std::iter::Map<chunks::Iter<'a, Held<K>>, fn(&'a Held<K>) -> &'a K>;

    fn into_iter(self) -> Self::IntoIter {
        self.0.iter().map(|held| &held.item)
    }
}

/// What a store adds up over its objects.
pub(super) trait Totals: Default + Debug + Send + Sync + 'static {
    /// What a pass reads of the totals as they are now, for a [`StoresSnapshot`]. Taken under
    /// the stores' lock, so it must not walk the objects.
    fn snapshot(&self) -> Self;
}

impl Totals for () {
    fn snapshot(&self) {}
}

impl<K: Tracked> Default for KindStore<K> {
    fn default() -> Self {
        Self {
            check: KindCheck::Starting,
            items: Chunks::default(),
            totals: K::Totals::default(),
            index: HashMap::new(),
        }
    }
}

impl<K: Tracked> KindStore<K> {
    /// The objects, if they can be relied on.
    pub(super) fn current(&self) -> Option<Items<'_, K>> {
        (self.check == KindCheck::Current).then_some(Items(&self.items))
    }

    /// The objects' tally slots, in no particular order.
    pub(super) fn slots(&self) -> impl Iterator<Item = &K::TallySlot> {
        self.items.iter().map(|held| &held.tally_slot)
    }

    /// This kind as it is now, sharing its objects.
    fn snapshot(&self) -> Self {
        Self {
            check: self.check.clone(),
            items: self.items.clone(),
            totals: self.totals.snapshot(),
            index: HashMap::new(),
        }
    }

    /// What the objects add up to, if they can be relied on.
    pub(super) fn current_totals(&self) -> Option<&K::Totals> {
        (self.check == KindCheck::Current).then_some(&self.totals)
    }

    /// Replaces the objects with a fresh list. The check is unchanged: a kind becomes current
    /// only when its watch opens.
    pub(super) fn replace(&mut self, items: Vec<(K, K::Extra)>) {
        self.items = Chunks::default();
        self.totals = K::Totals::default();
        self.index.clear();
        for (item, extra) in items {
            // A fresh list is already within the limit.
            let _ = self.upsert(item, extra);
        }
    }

    /// Adds or replaces an object. `false` if that would pass [`MAX_OBJECTS_PER_KIND`].
    pub(super) fn upsert(&mut self, item: K, extra: K::Extra) -> bool {
        let Some(key) = key_of(item.meta()) else {
            return true;
        };
        if let Some(&at) = self.index.get(&key) {
            let tally_slot = item.count(extra, &mut self.totals);
            let old = self.items.replace(at, Held { item, tally_slot });
            if !K::same_entry(&old.tally_slot, &self.items.get(at).tally_slot) {
                K::entries_changed(&mut self.totals);
            }
            K::uncount(&old.tally_slot, &mut self.totals);
            return true;
        }
        if self.items.len() >= MAX_OBJECTS_PER_KIND {
            return false;
        }
        let tally_slot = item.count(extra, &mut self.totals);
        K::entries_changed(&mut self.totals);
        self.index.insert(key, self.items.len());
        self.items.push(Held { item, tally_slot });
        true
    }

    pub(super) fn remove(&mut self, item: &K) {
        let Some(at) = key_of(item.meta()).and_then(|key| self.index.remove(&key)) else {
            return;
        };
        let removed = self.items.swap_remove(at);
        K::uncount(&removed.tally_slot, &mut self.totals);
        K::entries_changed(&mut self.totals);
        if at < self.items.len()
            && let Some(moved) = key_of(self.items.get(at).item.meta())
        {
            *self.index.get_mut(&moved).expect("moved item is indexed") = at;
        }
    }

    /// Records that the objects cannot be relied on, and lets them go.
    pub(super) fn invalidate(&mut self, check: KindCheck) {
        self.check = check;
        self.items = Chunks::default();
        self.totals = K::Totals::default();
        self.index = HashMap::new();
    }
}

/// The objects of a feed.
#[derive(Debug, Default)]
pub(super) struct Stores {
    pub(super) pods: KindStore<Pod>,
    pub(super) nodes: KindStore<Node>,
    pub(super) jobs: KindStore<Job>,
    pub(super) deployments: KindStore<Deployment>,
    pub(super) stateful_sets: KindStore<StatefulSet>,
    pub(super) daemon_sets: KindStore<DaemonSet>,
    pub(super) replica_sets: KindStore<ReplicaSet>,
    pub(super) hpas: KindStore<HorizontalPodAutoscaler>,
    pub(super) scaled_objects: KindStore<ScaledObject>,
    pub(super) argo_applications: KindStore<ArgoApplication>,
    pub(super) flux_kustomizations: KindStore<FluxKustomization>,
    pub(super) flux_helm_releases: KindStore<FluxHelmRelease>,
    pub(super) node_pools: KindStore<NodePool>,
    pub(super) node_claims: KindStore<NodeClaim>,
    pub(super) external_secrets: KindStore<WatchedExternalSecret>,
    pub(super) cluster_external_secrets: KindStore<WatchedClusterExternalSecret>,
    pub(super) secret_stores: KindStore<WatchedSecretStore>,
    pub(super) cluster_secret_stores: KindStore<WatchedClusterSecretStore>,
    pub(super) secret_targets: TargetChecks,
    pub(super) helm_secrets: KindStore<HelmSecret>,
    pub(super) helm_config_maps: KindStore<HelmConfigMap>,
}

/// Every kind's objects and state at one moment, sharing the objects with the [`Stores`] it was
/// taken from. Later changes of those do not reach it, and nothing can change it.
#[derive(Debug)]
pub(super) struct StoresSnapshot(Stores);

impl Deref for StoresSnapshot {
    type Target = Stores;

    fn deref(&self) -> &Stores {
        &self.0
    }
}

impl Stores {
    /// The stores as they are now. Cheap enough to take under their lock: it copies no object
    /// and walks none, only references to chunks of them and one sum per node.
    pub(super) fn snapshot(&self) -> StoresSnapshot {
        StoresSnapshot(Self {
            pods: self.pods.snapshot(),
            nodes: self.nodes.snapshot(),
            jobs: self.jobs.snapshot(),
            deployments: self.deployments.snapshot(),
            stateful_sets: self.stateful_sets.snapshot(),
            daemon_sets: self.daemon_sets.snapshot(),
            replica_sets: self.replica_sets.snapshot(),
            hpas: self.hpas.snapshot(),
            scaled_objects: self.scaled_objects.snapshot(),
            argo_applications: self.argo_applications.snapshot(),
            flux_kustomizations: self.flux_kustomizations.snapshot(),
            flux_helm_releases: self.flux_helm_releases.snapshot(),
            node_pools: self.node_pools.snapshot(),
            node_claims: self.node_claims.snapshot(),
            external_secrets: self.external_secrets.snapshot(),
            cluster_external_secrets: self.cluster_external_secrets.snapshot(),
            secret_stores: self.secret_stores.snapshot(),
            cluster_secret_stores: self.cluster_secret_stores.snapshot(),
            secret_targets: self.secret_targets.snapshot(),
            helm_secrets: self.helm_secrets.snapshot(),
            helm_config_maps: self.helm_config_maps.snapshot(),
        })
    }

    /// Each kind's state, in the order of [`WatchedKind::ALL`].
    pub(super) fn checks(&self) -> [(WatchedKind, KindCheck); WatchedKind::ALL.len()] {
        WatchedKind::ALL.map(|kind| {
            let check = match kind {
                WatchedKind::Pods => &self.pods.check,
                WatchedKind::Nodes => &self.nodes.check,
                WatchedKind::Jobs => &self.jobs.check,
                WatchedKind::Deployments => &self.deployments.check,
                WatchedKind::StatefulSets => &self.stateful_sets.check,
                WatchedKind::DaemonSets => &self.daemon_sets.check,
                WatchedKind::ReplicaSets => &self.replica_sets.check,
                WatchedKind::HorizontalPodAutoscalers => &self.hpas.check,
                WatchedKind::ScaledObjects => &self.scaled_objects.check,
                WatchedKind::ArgoApplications => &self.argo_applications.check,
                WatchedKind::FluxKustomizations => &self.flux_kustomizations.check,
                WatchedKind::FluxHelmReleases => &self.flux_helm_releases.check,
                WatchedKind::NodePools => &self.node_pools.check,
                WatchedKind::NodeClaims => &self.node_claims.check,
                WatchedKind::ExternalSecrets => &self.external_secrets.check,
                WatchedKind::ClusterExternalSecrets => &self.cluster_external_secrets.check,
                WatchedKind::SecretStores => &self.secret_stores.check,
                WatchedKind::ClusterSecretStores => &self.cluster_secret_stores.check,
                WatchedKind::HelmSecrets => &self.helm_secrets.check,
                WatchedKind::HelmConfigMaps => &self.helm_config_maps.check,
            };
            (kind, check.clone())
        })
    }
}

impl Stores {
    /// Every Helm revision whose storage object is held, or `None` unless Helm's Secrets are
    /// current.
    ///
    /// Needs the Secrets, Helm's default driver. A Secret's revision outranks a ConfigMap's, so a
    /// release kept in Secrets is judged right even when the ConfigMaps cannot be read; those
    /// stored only in ConfigMaps are then left out, and the count stays unknown.
    pub(super) fn helm_records(&self) -> Option<Vec<HelmRecord>> {
        let secrets = self.helm_secrets.current()?;
        let config_maps = self.helm_config_maps.current();
        let records = secrets
            .iter()
            .map(|object| (Driver::Secrets, &object.metadata))
            .chain(
                config_maps
                    .into_iter()
                    .flatten()
                    .map(|object| (Driver::ConfigMaps, &object.metadata)),
            )
            .filter_map(|(driver, meta)| HelmRecord::of(driver, meta))
            .collect();
        Some(records)
    }
}

/// The metadata of one of Helm's release Secrets. Listed and watched as metadata only, so the
/// feed never receives a Secret's data.
pub(super) type HelmSecret = PartialObjectMeta<Secret>;
/// The metadata of one of the release ConfigMaps of Helm's ConfigMap driver, as metadata only.
pub(super) type HelmConfigMap = PartialObjectMeta<ConfigMap>;

/// Keeps a Helm storage object's name, namespace, times and the labels that say which revision
/// it holds and its status. Its other labels and annotations are not read.
fn trim_helm_meta(meta: &mut ObjectMeta) {
    let labels = meta.labels.take().map(|mut all| {
        all.retain(|name, _| HELM_KEPT_LABELS.contains(&name.as_str()));
        all
    });
    trim_meta(meta);
    meta.owner_references = None;
    meta.labels = labels.filter(|kept| !kept.is_empty());
}

/// Whether an item whose type is `types` is not the `PartialObjectMetadata` a metadata-only read
/// asks for. The API server sends that type on every item and event.
fn is_whole(types: Option<&kube::core::TypeMeta>) -> bool {
    types.is_none_or(|types| types.kind != "PartialObjectMetadata")
}

impl Tracked for HelmSecret {
    type Extra = ();
    type Totals = ();
    type TallySlot = ();

    const LABELS: Option<&'static str> = Some(OWNER_SELECTOR);

    fn store(stores: &mut Stores) -> &mut KindStore<Self> {
        &mut stores.helm_secrets
    }

    /// A server that ignores the metadata-only ask sends the whole object, data included.
    fn whole(&self) -> bool {
        is_whole(self.types.as_ref())
    }

    fn trim(&mut self) {
        trim_helm_meta(&mut self.metadata);
    }
}

impl Tracked for HelmConfigMap {
    type Extra = ();
    type Totals = ();
    type TallySlot = ();

    const LABELS: Option<&'static str> = Some(OWNER_SELECTOR);

    fn store(stores: &mut Stores) -> &mut KindStore<Self> {
        &mut stores.helm_config_maps
    }

    /// A server that ignores the metadata-only ask sends the whole object, data included.
    fn whole(&self) -> bool {
        is_whole(self.types.as_ref())
    }

    fn trim(&mut self) {
        trim_helm_meta(&mut self.metadata);
    }
}

/// A kind the feed watches.
pub(super) trait Tracked:
    Resource<DynamicType: Default> + Clone + DeserializeOwned + Debug + Send + Sync + 'static
{
    /// What trimming reads for [`Self::Totals`]. Handed to the store and not kept.
    type Extra: Clone + Debug + Send + Sync + 'static;

    /// What a store adds up over its objects.
    type Totals: Totals;

    /// What the store keeps to take this object back out of the totals.
    type TallySlot: Default + Debug + Send + Sync + 'static;

    /// Set for a kind an add-on serves, which the feed lists only where discovery says it is
    /// served.
    const ADD_ON: Option<AddOnKind> = None;
    /// Only discovery can say whether the kind is served: skip even a probing list when it is
    /// inconclusive, and take a list that is not found as a failure.
    const REQUIRE_DISCOVERY: bool = false;

    const EXTERNAL_SECRETS: Option<crate::external_secrets::EsKind> = None;

    /// The label selector the feed lists and watches with, if it reads only some objects.
    const LABELS: Option<&'static str> = None;

    /// Whether this is more than was asked for: a whole object where only its metadata was.
    /// The feed then refuses the read rather than keep what came.
    fn whole(&self) -> bool {
        false
    }

    fn api(client: Client, _version: Option<&str>) -> Api<Self> {
        Api::all_with(client, &Self::DynamicType::default())
    }

    /// This kind's store.
    fn store(stores: &mut Stores) -> &mut KindStore<Self>;

    /// Drops everything the feed does not read, and returns [`Self::Extra`].
    fn trim(&mut self) -> Self::Extra;

    /// Adds this object to `totals` and returns its tally slot.
    fn count(&self, _extra: Self::Extra, _totals: &mut Self::Totals) -> Self::TallySlot {
        Self::TallySlot::default()
    }

    /// Takes this object out of `totals` using the slot returned by [`Self::count`].
    fn uncount(_slot: &Self::TallySlot, _totals: &mut Self::Totals) {}

    /// Whether an update left what the slots publish as it was. `false` makes the store call
    /// [`Self::entries_changed`].
    fn same_entry(_old: &Self::TallySlot, _new: &Self::TallySlot) -> bool {
        true
    }

    /// An object came or left, or an update changed what its slot publishes.
    fn entries_changed(_totals: &mut Self::Totals) {}
}

/// The labels or annotations of `all` named in `names`, if there are any.
fn kept(all: Option<BTreeMap<String, String>>, names: &[&str]) -> Option<BTreeMap<String, String>> {
    let mut all = all?;
    all.retain(|name, _| names.contains(&name.as_str()));
    (!all.is_empty()).then_some(all)
}

fn trim_meta(meta: &mut ObjectMeta) {
    *meta = ObjectMeta {
        name: meta.name.take(),
        namespace: meta.namespace.take(),
        uid: meta.uid.take(),
        generation: meta.generation,
        creation_timestamp: meta.creation_timestamp.take(),
        deletion_timestamp: meta.deletion_timestamp.take(),
        owner_references: meta.owner_references.take(),
        ..ObjectMeta::default()
    };
}

/// What restart decisions read of a container.
fn trim_container(container: &mut Container) {
    *container = Container {
        name: std::mem::take(&mut container.name),
        restart_policy: container.restart_policy.take(),
        restart_policy_rules: container.restart_policy_rules.take(),
        ..Container::default()
    };
}

fn trim_state(state: &mut Option<ContainerState>) {
    let Some(state) = state else { return };
    if let Some(waiting) = &mut state.waiting {
        waiting.message = None;
    }
    if let Some(terminated) = &mut state.terminated {
        terminated.message = None;
        terminated.container_id = None;
    }
}

fn trim_container_status(status: &mut ContainerStatus) {
    let (mut state, mut last_state) = (status.state.take(), status.last_state.take());
    trim_state(&mut state);
    trim_state(&mut last_state);
    *status = ContainerStatus {
        name: std::mem::take(&mut status.name),
        restart_count: status.restart_count,
        state,
        last_state,
        ..ContainerStatus::default()
    };
}

impl Tracked for Pod {
    type Extra = PodRead;
    type Totals = PodTotals;
    type TallySlot = PodSlot;

    fn store(stores: &mut Stores) -> &mut KindStore<Self> {
        &mut stores.pods
    }

    fn trim(&mut self) -> PodRead {
        let read = PodRead::of(self);
        trim_meta(&mut self.metadata);
        self.spec = self.spec.take().map(|mut spec| {
            spec.containers.iter_mut().for_each(trim_container);
            let mut init = spec.init_containers.take();
            init.iter_mut().flatten().for_each(trim_container);
            PodSpec {
                containers: spec.containers,
                init_containers: init,
                restart_policy: spec.restart_policy,
                ..PodSpec::default()
            }
        });
        self.status = self.status.take().map(|status| {
            let mut trimmed = PodStatus {
                phase: status.phase,
                container_statuses: status.container_statuses,
                init_container_statuses: status.init_container_statuses,
                ephemeral_container_statuses: status.ephemeral_container_statuses,
                ..PodStatus::default()
            };
            for list in [
                &mut trimmed.container_statuses,
                &mut trimmed.init_container_statuses,
                &mut trimmed.ephemeral_container_statuses,
            ] {
                list.iter_mut().flatten().for_each(trim_container_status);
            }
            trimmed
        });
        read
    }

    fn count(&self, read: PodRead, totals: &mut PodTotals) -> PodSlot {
        totals.count(self, read)
    }

    fn uncount(slot: &PodSlot, totals: &mut PodTotals) {
        totals.uncount(slot);
    }

    fn same_entry(old: &PodSlot, new: &PodSlot) -> bool {
        old.publishes_as(new)
    }

    fn entries_changed(totals: &mut PodTotals) {
        totals.changed();
    }
}

impl Tracked for Node {
    type Extra = ();
    type Totals = ();
    type TallySlot = ();

    fn store(stores: &mut Stores) -> &mut KindStore<Self> {
        &mut stores.nodes
    }

    /// Keeps what says Karpenter leaves the node alone ([`crate::held`]), beside its owners.
    fn trim(&mut self) {
        let pool = kept(self.metadata.labels.take(), &[NODE_POOL_LABEL]);
        let protection = kept(self.metadata.annotations.take(), &[DO_NOT_DISRUPT]);
        trim_meta(&mut self.metadata);
        self.metadata.labels = pool;
        self.metadata.annotations = protection;
        self.spec = self
            .spec
            .take()
            .filter(|spec| spec.unschedulable == Some(true))
            .map(|_| NodeSpec {
                unschedulable: Some(true),
                ..NodeSpec::default()
            });
        self.status = self.status.take().map(|status| {
            let mut conditions = status.conditions;
            for condition in conditions.iter_mut().flatten() {
                condition.message = None;
            }
            let allocatable = status.allocatable.map(|list| {
                list.into_iter()
                    .filter(|(name, _)| ALLOCATABLE_KEYS.contains(&name.as_str()))
                    .collect()
            });
            NodeStatus {
                conditions,
                allocatable,
                ..NodeStatus::default()
            }
        });
    }
}

impl Tracked for Job {
    type Extra = ();
    type Totals = ControllerCache;
    type TallySlot = ControllerSlot;

    fn count(&self, (): (), totals: &mut ControllerCache) -> ControllerSlot {
        ControllerSlot::of(self.meta(), totals)
    }

    fn same_entry(old: &ControllerSlot, new: &ControllerSlot) -> bool {
        old == new
    }

    fn entries_changed(totals: &mut ControllerCache) {
        totals.changed();
    }

    fn store(stores: &mut Stores) -> &mut KindStore<Self> {
        &mut stores.jobs
    }

    fn trim(&mut self) {
        trim_meta(&mut self.metadata);
        self.spec = None;
        self.status = self.status.take().map(|status| {
            let mut conditions = status.conditions;
            for condition in conditions.iter_mut().flatten() {
                condition.message = None;
            }
            JobStatus {
                conditions,
                ..JobStatus::default()
            }
        });
    }
}

impl Tracked for Deployment {
    type Extra = ();
    type Totals = ();
    type TallySlot = ();

    fn store(stores: &mut Stores) -> &mut KindStore<Self> {
        &mut stores.deployments
    }

    fn trim(&mut self) {
        trim_meta(&mut self.metadata);
        self.spec.template = Default::default();
        self.spec.selector = Default::default();
        if let Some(status) = &mut self.status {
            for condition in status.conditions.iter_mut().flatten() {
                condition.message = None;
            }
        }
    }
}

impl Tracked for StatefulSet {
    type Extra = ();
    type Totals = ();
    type TallySlot = ();

    fn store(stores: &mut Stores) -> &mut KindStore<Self> {
        &mut stores.stateful_sets
    }

    fn trim(&mut self) {
        trim_meta(&mut self.metadata);
        self.spec.template = Default::default();
        self.spec.selector = Default::default();
        self.spec.volume_claim_templates = None;
        if let Some(status) = &mut self.status {
            status.conditions = None;
        }
    }
}

impl Tracked for DaemonSet {
    type Extra = ();
    type Totals = ();
    type TallySlot = ();

    fn store(stores: &mut Stores) -> &mut KindStore<Self> {
        &mut stores.daemon_sets
    }

    fn trim(&mut self) {
        trim_meta(&mut self.metadata);
        self.spec.template = Default::default();
        self.spec.selector = Default::default();
        if let Some(status) = &mut self.status {
            status.conditions = None;
        }
    }
}

impl Tracked for ReplicaSet {
    type Extra = ();
    type Totals = ControllerCache;
    type TallySlot = ControllerSlot;

    fn count(&self, (): (), totals: &mut ControllerCache) -> ControllerSlot {
        ControllerSlot::of(self.meta(), totals)
    }

    fn same_entry(old: &ControllerSlot, new: &ControllerSlot) -> bool {
        old == new
    }

    fn entries_changed(totals: &mut ControllerCache) {
        totals.changed();
    }

    fn store(stores: &mut Stores) -> &mut KindStore<Self> {
        &mut stores.replica_sets
    }

    fn trim(&mut self) {
        trim_meta(&mut self.metadata);
        self.spec = Default::default();
        self.status = None;
    }
}

impl Tracked for HorizontalPodAutoscaler {
    type Extra = ();
    type Totals = ();
    type TallySlot = ();

    fn store(stores: &mut Stores) -> &mut KindStore<Self> {
        &mut stores.hpas
    }

    /// Keeps the replica bounds, the target, a saved hold and the conditions without their
    /// messages, which carry server-supplied text. The metrics and behaviour are not read.
    fn trim(&mut self) {
        let held = kept(self.metadata.annotations.take(), &[HPA_HELD]);
        trim_meta(&mut self.metadata);
        self.metadata.annotations = held;
        self.spec = HorizontalPodAutoscalerSpec {
            min_replicas: self.spec.min_replicas,
            max_replicas: self.spec.max_replicas,
            scale_target_ref: std::mem::take(&mut self.spec.scale_target_ref),
            ..HorizontalPodAutoscalerSpec::default()
        };
        self.status = self.status.take().map(|status| {
            let mut conditions = status.conditions;
            for condition in conditions.iter_mut().flatten() {
                condition.message = None;
            }
            HorizontalPodAutoscalerStatus {
                conditions,
                ..HorizontalPodAutoscalerStatus::default()
            }
        });
    }
}

macro_rules! track_gitops {
    ($kind:ident,$store:ident) => {
        impl Tracked for $kind {
            type Extra = ();
            type Totals = ();
            type TallySlot = ();
            const REQUIRE_DISCOVERY: bool = true;
            const ADD_ON: Option<AddOnKind> = Some(AddOnKind::gitops(GitOpsKind::$kind));
            fn api(client: Client, version: Option<&str>) -> Api<Self> {
                Api::all_with(client, &version.expect("a discovered version").to_owned())
            }
            fn store(stores: &mut Stores) -> &mut KindStore<Self> {
                &mut stores.$store
            }
            fn trim(&mut self) {
                trim_meta(self.meta_mut());
            }
        }
    };
}
track_gitops!(ArgoApplication, argo_applications);
track_gitops!(FluxKustomization, flux_kustomizations);
track_gitops!(FluxHelmRelease, flux_helm_releases);
impl Tracked for ScaledObject {
    type Extra = ();
    type Totals = ();
    type TallySlot = ();

    const ADD_ON: Option<AddOnKind> = Some(AddOnKind {
        group: Scaler::Keda.group(),
        versions: &["v1alpha1"],
        resource: Scaler::Keda.resource(),
        other_version: Served::No,
    });

    fn store(stores: &mut Stores) -> &mut KindStore<Self> {
        &mut stores.scaled_objects
    }

    /// Keeps the conditions, with only a failing one's message and that reduced
    /// ([`failing_message`]), and KEDA's pause annotations. The spec is not read.
    fn trim(&mut self) {
        let pauses = kept(self.metadata.annotations.take(), &KEDA_PAUSE_ANNOTATIONS);
        trim_meta(&mut self.metadata);
        self.metadata.annotations = pauses;
        if let Some(status) = &mut self.status {
            for condition in status.conditions.iter_mut().flatten() {
                let failing = match condition.type_.as_str() {
                    "Ready" => condition.status == "False",
                    "Fallback" => condition.status == "True",
                    _ => false,
                };
                condition.message = failing_message(condition.message.take(), failing);
            }
        }
    }
}

impl Tracked for NodePool {
    type Extra = ();
    type Totals = ();
    type TallySlot = ();

    const ADD_ON: Option<AddOnKind> = Some(AddOnKind {
        group: Scaler::NodePool.group(),
        versions: &[crate::problems::KARPENTER_VERSION],
        resource: Scaler::NodePool.resource(),
        other_version: Served::No,
    });

    fn store(stores: &mut Stores) -> &mut KindStore<Self> {
        &mut stores.node_pools
    }

    /// Keeps the limits, whether it is static, what it has provisioned and the conditions, with
    /// only a failing one's message and that reduced ([`failing_message`]). The templates are
    /// not read.
    fn trim(&mut self) {
        trim_meta(&mut self.metadata);
        if let Some(status) = &mut self.status {
            trim_karpenter_conditions(status.conditions.as_mut());
        }
    }
}

impl Tracked for NodeClaim {
    type Extra = ();
    type Totals = ();
    type TallySlot = ();

    const ADD_ON: Option<AddOnKind> = Some(AddOnKind {
        group: Scaler::NodeClaim.group(),
        versions: &[crate::problems::KARPENTER_VERSION],
        resource: Scaler::NodeClaim.resource(),
        other_version: Served::No,
    });

    fn store(stores: &mut Stores) -> &mut KindStore<Self> {
        &mut stores.node_claims
    }

    /// Keeps the conditions, with only a failing one's message and that reduced
    /// ([`failing_message`]), and the owner reference naming its NodePool. The spec is not read.
    fn trim(&mut self) {
        trim_meta(&mut self.metadata);
        if let Some(status) = &mut self.status {
            trim_karpenter_conditions(status.conditions.as_mut());
        }
    }
}

/// A Karpenter condition is failing when it is not `True`: `Unknown` is how a NodeClaim waits.
fn trim_karpenter_conditions(conditions: Option<&mut Vec<crate::problems::KarpenterCondition>>) {
    for condition in conditions.into_iter().flatten() {
        let failing = condition.status != "True";
        condition.message = failing_message(condition.message.take(), failing);
    }
}

/// The message a problem may show of a condition: none unless it is `failing`, and then only
/// what [`crate::redact::safe_server_error`] keeps (credentials, bearer and quoted values
/// hidden, one line of at most 200 characters), so the feed holds no more server text than the
/// window shows.
fn failing_message(message: Option<String>, failing: bool) -> Option<String> {
    message
        .filter(|_| failing)
        .map(|message| crate::redact::safe_server_error(&message))
}

/// The annotations that pause a KEDA ScaledObject.
const KEDA_PAUSE_ANNOTATIONS: [&str; 2] = [KEDA_PAUSED, KEDA_PAUSED_REPLICAS];

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn pod(name: &str) -> Pod {
        serde_json::from_value(json!({
            "metadata": {"name": name, "namespace": "demo", "uid": name,
                         "annotations": {"note": "secret-looking"}},
            "spec": {"restartPolicy": "Always", "containers": [{
                "name": "app", "image": "app:1",
                "env": [{"name": "TOKEN", "value": "hunter2"}],
                "restartPolicy": "Always"
            }]},
            "status": {"phase": "Running", "containerStatuses": [{
                "name": "app", "image": "app:1", "imageID": "x", "ready": false,
                "restartCount": 4,
                "state": {"waiting": {"reason": "CrashLoopBackOff", "message": "server text"}}
            }]}
        }))
        .unwrap()
    }

    fn read(name: &str) -> (Pod, PodRead) {
        let mut pod = pod(name);
        let read = pod.trim();
        (pod, read)
    }

    #[test]
    fn a_trimmed_pod_keeps_what_classification_reads_and_no_template_values() {
        let mut trimmed = pod("a");
        let _ = trimmed.trim();
        let text = serde_json::to_string(&trimmed).unwrap();
        for gone in ["hunter2", "TOKEN", "secret-looking", "server text", "app:1"] {
            assert!(!text.contains(gone), "{gone} was kept: {text}");
        }
        let status = trimmed.status.as_ref().unwrap();
        let container = &status.container_statuses.as_ref().unwrap()[0];
        assert_eq!(container.restart_count, 4);
        let waiting = container.state.as_ref().unwrap().waiting.as_ref().unwrap();
        assert_eq!(waiting.reason.as_deref(), Some("CrashLoopBackOff"));
        let spec = trimmed.spec.as_ref().unwrap();
        assert_eq!(spec.restart_policy.as_deref(), Some("Always"));
        assert_eq!(spec.containers[0].restart_policy.as_deref(), Some("Always"));
    }

    #[test]
    fn a_trimmed_hpa_keeps_its_bounds_and_conditions_and_no_server_text() {
        let mut hpa: HorizontalPodAutoscaler = serde_json::from_value(json!({
            "metadata": {"name": "web", "namespace": "demo", "uid": "u",
                         "annotations": {"note": "secret-looking"}},
            "spec": {"minReplicas": 2, "maxReplicas": 5,
                     "scaleTargetRef": {"kind": "Deployment", "name": "web"},
                     "metrics": [{"type": "External", "external": {
                         "metric": {"name": "queue"}, "target": {"type": "Value", "value": "1"}}}]},
            "status": {"currentReplicas": 5, "desiredReplicas": 5, "conditions": [{
                "type": "ScalingLimited", "status": "True", "reason": "TooManyReplicas",
                "message": "server text"}]}
        }))
        .unwrap();
        hpa.trim();
        let text = serde_json::to_string(&hpa).unwrap();
        for gone in ["secret-looking", "server text", "queue"] {
            assert!(!text.contains(gone), "{gone} was kept: {text}");
        }
        assert_eq!((hpa.spec.min_replicas, hpa.spec.max_replicas), (Some(2), 5));
        assert_eq!(hpa.spec.scale_target_ref.name, "web");
        let conditions = hpa.status.unwrap().conditions.unwrap();
        assert_eq!(conditions[0].reason.as_deref(), Some("TooManyReplicas"));
    }

    #[test]
    fn trimmed_karpenter_objects_keep_their_limits_and_conditions_and_no_server_text() {
        let condition = json!({"type": "Ready", "status": "False", "reason": "NodeClassReady",
                               "message": "token \"hunter2\" refused\nsecond line"});
        let mut pool: NodePool = serde_json::from_value(json!({
            "metadata": {"name": "general", "uid": "u", "labels": {"team": "secret-looking"}},
            "spec": {"limits": {"cpu": "100"},
                     "template": {"spec": {"nodeClassRef": {"name": "private-class"}}}},
            "status": {"resources": {"cpu": "40"}, "conditions": [condition.clone()]}
        }))
        .unwrap();
        pool.trim();
        let mut claim: NodeClaim = serde_json::from_value(json!({
            "metadata": {"name": "general-x", "uid": "c",
                         "ownerReferences": [{"apiVersion": "karpenter.sh/v1", "kind": "NodePool",
                                              "name": "general", "uid": "u"}]},
            "spec": {"requirements": [{"key": "secret-looking", "operator": "Exists"}]},
            "status": {"providerID": "aws:///zone/i-secret", "conditions": [condition]}
        }))
        .unwrap();
        claim.trim();
        let text = serde_json::to_string(&(&pool, &claim)).unwrap();
        for gone in [
            "secret-looking",
            "hunter2",
            "second line",
            "private-class",
            "i-secret",
        ] {
            assert!(!text.contains(gone), "{gone} was kept: {text}");
        }
        // A failing condition keeps its message as the window shows it, reduced.
        let pool_conditions = pool.status.as_ref().unwrap().conditions.as_ref().unwrap();
        assert_eq!(
            pool_conditions[0].message.as_deref(),
            Some("token \"…\" refused")
        );
        let mut healthy: NodePool = serde_json::from_value(json!({
            "metadata": {"name": "ok", "uid": "ok"},
            "status": {"conditions": [{"type": "Ready", "status": "True", "reason": "Ready",
                                       "message": "server text"}]}
        }))
        .unwrap();
        healthy.trim();
        let healthy = healthy.status.unwrap().conditions.unwrap();
        assert_eq!(
            healthy[0].message, None,
            "a healthy condition keeps no message"
        );
        assert!(pool.spec.limits.is_some());
        assert!(pool.status.unwrap().resources.is_some());
        assert_eq!(claim.metadata.owner_references.unwrap().len(), 1);
        let conditions = claim.status.unwrap().conditions.unwrap();
        assert_eq!(conditions[0].reason.as_deref(), Some("NodeClassReady"));
    }

    #[test]
    fn a_trimmed_scaled_object_keeps_its_conditions_and_pause_and_no_server_text() {
        let mut scaled: ScaledObject = serde_json::from_value(json!({
            "metadata": {"name": "web", "namespace": "demo", "uid": "u",
                         "annotations": {"note": "secret-looking",
                                         "autoscaling.keda.sh/paused": "true"}},
            "spec": {"scaleTargetRef": {"name": "web"},
                     "triggers": [{"type": "kafka", "metadata": {"topic": "queue"}}]},
            "status": {"conditions": [{
                "type": "Ready", "status": "False", "reason": "TriggerError",
                "message": "trigger \"queue\" failed"}, {
                "type": "Active", "status": "False", "reason": "ScalerNotActive",
                "message": "server text"}]}
        }))
        .unwrap();
        scaled.trim();
        let text = serde_json::to_string(&scaled).unwrap();
        for gone in ["secret-looking", "server text", "queue", "kafka"] {
            assert!(!text.contains(gone), "{gone} was kept: {text}");
        }
        assert!(text.contains("trigger \\\"…\\\" failed"), "{text}");
        let annotations = scaled.metadata.annotations.unwrap();
        assert_eq!(annotations.len(), 1);
        let conditions = scaled.status.unwrap().conditions.unwrap();
        assert_eq!(conditions[0].reason.as_deref(), Some("TriggerError"));
    }

    #[test]
    fn the_store_replaces_removes_and_keeps_its_index() {
        let mut store = KindStore::<Pod>::default();
        store.replace(vec![read("a"), read("b"), read("c")]);
        store.remove(&pod("a"));
        let (b, extra) = read("b");
        assert!(store.upsert(b, extra));
        store.remove(&pod("c"));
        store.check = KindCheck::Current;
        let names: Vec<_> = store
            .current()
            .unwrap()
            .iter()
            .map(|p| p.metadata.name.as_deref().unwrap())
            .collect();
        assert_eq!(names, ["b"]);
    }

    #[test]
    fn the_store_refuses_a_new_object_past_the_limit_but_updates_a_held_one() {
        let mut store = KindStore::<ReplicaSet>::default();
        let set = |i: usize| ReplicaSet {
            metadata: ObjectMeta {
                name: Some(format!("rs-{i}")),
                namespace: Some("demo".into()),
                ..ObjectMeta::default()
            },
            ..ReplicaSet::default()
        };
        for i in 0..MAX_OBJECTS_PER_KIND {
            assert!(store.upsert(set(i), ()));
        }
        assert!(!store.upsert(set(MAX_OBJECTS_PER_KIND), ()));
        assert!(store.upsert(set(0), ()));
    }

    #[test]
    fn objects_held_are_not_current_until_the_check_says_so() {
        let mut store = KindStore::<Pod>::default();
        store.replace(vec![read("a")]);
        assert!(store.current().is_none());
        store.check = KindCheck::Current;
        assert_eq!(store.current().map(Items::len), Some(1));
        store.invalidate(KindCheck::TooLarge);
        assert!(store.current().is_none());
    }

    // Two counts read a trimmed node: held objects its label and annotation, capacity left its
    // cordon. Neither may trim away what the other keeps.
    #[test]
    fn a_trimmed_node_keeps_its_cordon_and_what_holds_it() {
        let mut node: Node = serde_json::from_value(serde_json::json!({
            "metadata": {
                "name": "a",
                "labels": {NODE_POOL_LABEL: "general", "other": "dropped"},
                "annotations": {DO_NOT_DISRUPT: "true", "other": "dropped"},
            },
            "spec": {"unschedulable": true, "podCIDR": "10.0.0.0/24"},
        }))
        .unwrap();
        node.trim();
        let spec = node.spec.unwrap();
        assert_eq!(spec.unschedulable, Some(true));
        assert_eq!(spec.pod_cidr, None);
        let labels = node.metadata.labels.unwrap();
        assert_eq!(labels.len(), 1, "{labels:?}");
        assert_eq!(labels[NODE_POOL_LABEL], "general");
        let annotations = node.metadata.annotations.unwrap();
        assert_eq!(annotations.len(), 1, "{annotations:?}");
        assert_eq!(annotations[DO_NOT_DISRUPT], "true");
    }
}
