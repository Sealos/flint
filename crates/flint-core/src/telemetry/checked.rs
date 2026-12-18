//! Which objects a telemetry pass judged, by hashed identity, so a list can tell a healthy row
//! from one the feed has not seen yet.

use std::borrow::Cow;
use std::hash::{DefaultHasher, Hash, Hasher};

use k8s_openapi::apimachinery::pkg::apis::meta::v1::ObjectMeta;
use kube::Resource;

use super::{Availability, KindCheck, TelemetrySnapshot, WatchedKind};
use crate::alerts::AlertSubject;
use crate::problems::{ProblemOwner, WorkloadKind};

impl TelemetrySnapshot {
    /// A comparison needs positive evidence of the workload and current checks of its pods.
    /// Include settling problems, even when they have yet to appear on the dashboard, and
    /// suppressed ones: hiding a problem does not make its workload healthy.
    pub fn healthy_workload(&self, kind: WorkloadKind, namespace: &str, name: &str) -> bool {
        let watched = match kind {
            WorkloadKind::Deployment => WatchedKind::Deployments,
            WorkloadKind::StatefulSet => WatchedKind::StatefulSets,
            WorkloadKind::DaemonSet => WatchedKind::DaemonSets,
        };
        let is_it = |ns: &str, owner: &ProblemOwner| {
            ns == namespace && owner.workload_kind() == Some(kind) && owner.name == name
        };
        matches!(
            self.availability,
            Availability::Checked | Availability::Partial
        ) && *self.kind(watched) == KindCheck::Current
            && *self.kind(WatchedKind::Pods) == KindCheck::Current
            // Pod problems reach their Deployment through the owning ReplicaSet.
            && (kind != WorkloadKind::Deployment
                || *self.kind(WatchedKind::ReplicaSets) == KindCheck::Current)
            && self.checked.saw_workload(watched, namespace, name)
            && !self.problems.iter().any(|problem| {
                problem
                    .workload()
                    .is_some_and(|(ns, owner)| is_it(ns, &owner))
            })
            && !self.suppressed.iter().any(|key| {
                matches!(&key.subject, AlertSubject::Workload { namespace, owner }
                    if is_it(namespace, owner))
            })
    }
}

/// The identities of the objects judged, per kind, sorted.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct CheckedObjects {
    workloads: [Box<[u64]>; WatchedKind::ALL.len()],
    by_kind: [Box<[u64]>; WatchedKind::ALL.len()],
}

impl CheckedObjects {
    /// Records `items` as what was judged of `kind`. `None` records nothing.
    pub(super) fn record<K: Resource>(&mut self, kind: WatchedKind, items: Option<&[K]>) {
        let keys = items
            .into_iter()
            .flatten()
            .map(|item| identity(item.meta()));
        self.record_uids(kind, keys);
        // UIDs differ across clusters. Compare needs the namespace and name too.
        if matches!(
            kind,
            WatchedKind::Deployments | WatchedKind::DaemonSets | WatchedKind::StatefulSets
        ) {
            let mut names: Vec<_> = items
                .into_iter()
                .flatten()
                .filter_map(|item| {
                    let meta = item.meta();
                    Some(workload_key(
                        meta.namespace.as_deref()?,
                        meta.name.as_deref()?,
                    ))
                })
                .collect();
            names.sort_unstable();
            self.workloads[kind as usize] = names.into();
        }
    }

    /// Whether this pass saw the named apps workload on this cluster.
    fn saw_workload(&self, kind: WatchedKind, namespace: &str, name: &str) -> bool {
        self.workloads[kind as usize]
            .binary_search(&workload_key(namespace, name))
            .is_ok()
    }

    /// Records objects by the identity a list row carries as its uid.
    pub fn record_uids<S: AsRef<str>>(
        &mut self,
        kind: WatchedKind,
        uids: impl IntoIterator<Item = S>,
    ) {
        let mut keys: Vec<u64> = uids.into_iter().map(|uid| key(uid.as_ref())).collect();
        keys.sort_unstable();
        keys.dedup();
        self.by_kind[kind as usize] = keys.into();
    }

    /// Whether the pass judged the object a row of `kind` with this uid shows.
    pub fn contains(&self, kind: WatchedKind, uid: &str) -> bool {
        self.by_kind[kind as usize].binary_search(&key(uid)).is_ok()
    }
}

/// The identity a list row has for this object: its UID, else its namespaced name.
pub(super) fn identity(meta: &ObjectMeta) -> Cow<'_, str> {
    if let Some(uid) = meta.uid.as_deref().filter(|uid| !uid.is_empty()) {
        return Cow::Borrowed(uid);
    }
    let name = meta.name.as_deref().unwrap_or_default();
    match meta.namespace.as_deref().filter(|ns| !ns.is_empty()) {
        Some(namespace) => Cow::Owned(format!("{namespace}/{name}")),
        None => Cow::Borrowed(name),
    }
}

fn workload_key(namespace: &str, name: &str) -> u64 {
    let mut hash = DefaultHasher::new();
    (namespace, name).hash(&mut hash);
    hash.finish()
}

fn key(uid: &str) -> u64 {
    let mut hasher = DefaultHasher::new();
    uid.hash(&mut hasher);
    hasher.finish()
}

#[cfg(test)]
mod tests {
    use k8s_openapi::api::core::v1::Pod;

    use super::*;

    fn pod(namespace: &str, name: &str, uid: Option<&str>) -> Pod {
        Pod {
            metadata: ObjectMeta {
                namespace: Some(namespace.to_owned()),
                name: Some(name.to_owned()),
                uid: uid.map(str::to_owned),
                ..ObjectMeta::default()
            },
            ..Pod::default()
        }
    }

    #[test]
    fn comparison_looks_up_a_workload_by_kind_namespace_and_name_even_with_a_uid() {
        use k8s_openapi::api::apps::v1::Deployment;
        let mut checked = CheckedObjects::default();
        let deployment = Deployment {
            metadata: pod("demo", "web", Some("uid")).metadata,
            ..Default::default()
        };
        let kind = WatchedKind::Deployments;
        checked.record(kind, Some(&[deployment]));
        assert!(checked.saw_workload(kind, "demo", "web"));
        assert!(!checked.saw_workload(kind, "other", "web"));
        assert!(!checked.saw_workload(WatchedKind::DaemonSets, "demo", "web"));
        let mut snapshot = TelemetrySnapshot::starting("east".into(), jiff::Timestamp::now());
        snapshot.availability = Availability::Partial;
        snapshot.checked = checked.clone().into();
        snapshot.kinds[kind as usize].1 = KindCheck::Current;
        snapshot.kinds[WatchedKind::ReplicaSets as usize].1 = KindCheck::Current;
        assert!(!snapshot.healthy_workload(WorkloadKind::Deployment, "demo", "web"));
        snapshot.kinds[WatchedKind::Pods as usize].1 = KindCheck::Current;
        assert!(snapshot.healthy_workload(WorkloadKind::Deployment, "demo", "web"));
        checked.record::<Deployment>(kind, None);
        assert!(!checked.saw_workload(kind, "demo", "web"));
    }

    #[test]
    fn deployment_comparison_requires_current_replica_sets() {
        use k8s_openapi::api::apps::v1::Deployment;

        let mut checked = CheckedObjects::default();
        let deployment = Deployment {
            metadata: pod("demo", "web", None).metadata,
            ..Default::default()
        };
        checked.record(WatchedKind::Deployments, Some(&[deployment]));
        let mut snapshot = TelemetrySnapshot::starting("east".into(), jiff::Timestamp::now());
        snapshot.availability = Availability::Partial;
        snapshot.checked = checked.into();
        snapshot.kinds[WatchedKind::Deployments as usize].1 = KindCheck::Current;
        snapshot.kinds[WatchedKind::Pods as usize].1 = KindCheck::Current;
        assert!(!snapshot.healthy_workload(WorkloadKind::Deployment, "demo", "web"));
        snapshot.kinds[WatchedKind::ReplicaSets as usize].1 = KindCheck::Current;
        assert!(snapshot.healthy_workload(WorkloadKind::Deployment, "demo", "web"));
    }

    #[test]
    fn an_object_is_known_by_the_identity_its_row_carries() {
        let mut checked = CheckedObjects::default();
        let pods = [pod("ns", "a", Some("uid-a")), pod("ns", "b", None)];
        checked.record(WatchedKind::Pods, Some(&pods));
        assert!(checked.contains(WatchedKind::Pods, "uid-a"));
        assert!(checked.contains(WatchedKind::Pods, "ns/b"));
        assert!(!checked.contains(WatchedKind::Pods, "uid-recreated"));
        assert!(!checked.contains(WatchedKind::Nodes, "uid-a"));
    }
}
