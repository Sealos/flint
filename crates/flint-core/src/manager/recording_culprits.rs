//! Whose failed instances' logs a recording may read: only those of pods that belong to the very
//! object it is bound to. A workload replaced under its name leaves pods terminating that its
//! problems still name; their logs are another object's.

use std::collections::{HashMap, HashSet};
use std::time::Duration;

use k8s_openapi::api::apps::v1::ReplicaSet;
use k8s_openapi::api::core::v1::Pod;
use k8s_openapi::apimachinery::pkg::apis::meta::v1::ObjectMeta;
use kube::api::{Api, ListParams};
use kube::core::PartialObjectMeta;
use kube::{Client, Resource};

use crate::logs::WorkloadKind;
use crate::recordings::capture::pages;
use crate::recordings::trigger::Culprit;

/// How long telling the pods apart may take. Past it none is told, and none of their logs read.
const TELL_WAIT: Duration = Duration::from_secs(5);

/// The `culprits` in the pod with `uid`, each pinned to it.
pub(super) fn of_pod(culprits: Vec<Culprit>, pod: &str, uid: &str) -> Vec<Culprit> {
    own(culprits, |name| (name == pod).then(|| uid.to_owned()))
}

/// The `culprits` in pods that the workload of `kind` with `uid` controls, each pinned to its
/// pod's uid. `selector` is the workload's own.
pub(super) async fn of_workload(
    client: Client,
    namespace: &str,
    selector: &str,
    (kind, uid): (WorkloadKind, &str),
    culprits: Vec<Culprit>,
) -> Vec<Culprit> {
    if culprits.is_empty() {
        return culprits;
    }
    let told = tokio::time::timeout(TELL_WAIT, async {
        let pods = listed::<Pod>(&client, namespace, selector).await?;
        // A Deployment's pods are its ReplicaSets'.
        let owners: HashSet<String> = if kind == WorkloadKind::Deployment {
            let sets = listed::<ReplicaSet>(&client, namespace, selector).await?;
            sets.into_iter()
                .filter(|set| controller(&set.metadata) == Some(uid))
                .filter_map(|set| set.metadata.uid)
                .collect()
        } else {
            HashSet::from([uid.to_owned()])
        };
        Ok::<_, kube::Error>((pods, owners))
    })
    .await;
    let (pods, owners) = match told {
        Ok(Ok(told)) => told,
        Ok(Err(error)) => {
            tracing::debug!(error = %crate::cluster::error_chain(&error), "failed pods not told");
            return Vec::new();
        }
        Err(_) => {
            tracing::debug!("the failed pods were not told in time");
            return Vec::new();
        }
    };
    let ours: HashMap<String, String> = pods
        .into_iter()
        .filter(|pod| controller(&pod.metadata).is_some_and(|owner| owners.contains(owner)))
        .filter_map(|pod| Some((pod.metadata.name?, pod.metadata.uid?)))
        .collect();
    own(culprits, |name| ours.get(name).cloned())
}

/// The `culprits` whose pod `uid_of` knows, and which was not another pod of that name.
fn own(culprits: Vec<Culprit>, uid_of: impl Fn(&str) -> Option<String>) -> Vec<Culprit> {
    culprits
        .into_iter()
        .filter_map(|culprit| {
            let uid = uid_of(&culprit.pod)?;
            let same = culprit.pod_uid.as_ref().is_none_or(|was| *was == uid);
            same.then_some(Culprit {
                pod_uid: Some(uid),
                ..culprit
            })
        })
        .collect()
}

fn controller(meta: &ObjectMeta) -> Option<&str> {
    let owners = meta.owner_references.as_ref()?;
    let owner = owners.iter().find(|o| o.controller == Some(true))?;
    Some(&owner.uid)
}

async fn listed<K>(
    client: &Client,
    namespace: &str,
    selector: &str,
) -> Result<Vec<PartialObjectMeta<K>>, kube::Error>
where
    K: Resource<Scope = k8s_openapi::NamespaceResourceScope>
        + Clone
        + std::fmt::Debug
        + serde::de::DeserializeOwned,
    K::DynamicType: Default,
{
    let api = Api::<K>::namespaced(client.clone(), namespace);
    let list = |p| {
        let api = api.clone();
        async move { api.list_metadata(&p).await }
    };
    // A list cut short only leaves pods untold.
    let (items, _) = pages(list, ListParams::default().labels(selector)).await?;
    Ok(items)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn culprit(pod: &str, uid: Option<&str>) -> Culprit {
        Culprit {
            pod: pod.into(),
            pod_uid: uid.map(Into::into),
            container: "app".into(),
        }
    }

    /// A server whose pods and ReplicaSets are `(name, uid, controller's uid)`.
    #[allow(clippy::disallowed_methods)] // No cluster and no credentials: a stub transport.
    fn serving(
        pods: &'static [(&str, &str, &str)],
        sets: &'static [(&str, &str, &str)],
        status: u16,
    ) -> Client {
        let service = tower::service_fn(move |request: http::Request<kube::client::Body>| {
            let path = request.uri().path();
            let of = if path.ends_with("/replicasets") {
                sets
            } else {
                pods
            };
            let items = of.iter().map(|(name, uid, owner)| {
                serde_json::json!({"metadata": {"name": name, "uid": uid, "ownerReferences": [{
                    "apiVersion": "apps/v1", "kind": "X", "name": "x", "uid": owner,
                    "controller": true,
                }]}})
            });
            let body = serde_json::json!({
                "apiVersion": "meta.k8s.io/v1", "kind": "PartialObjectMetadataList",
                "metadata": {}, "items": items.collect::<Vec<_>>(),
            });
            std::future::ready(Ok::<_, std::convert::Infallible>(
                http::Response::builder()
                    .status(status)
                    .body(kube::client::Body::from(body.to_string().into_bytes()))
                    .unwrap(),
            ))
        });
        Client::new(service, "default")
    }

    // A Deployment replaced under its name: the old one's pod still terminates and matches the
    // same selector, but its ReplicaSet is not the new one's.
    #[tokio::test]
    async fn a_replaced_workloads_pods_are_left_out() {
        let client = serving(
            &[("web-new", "p1", "rs-new"), ("web-old", "p2", "rs-old")],
            &[("new", "rs-new", "uid-new"), ("old", "rs-old", "uid-old")],
            200,
        );
        let culprits = vec![
            culprit("web-new", None),
            culprit("web-old", Some("p2")),
            culprit("web-gone", None),
        ];
        let bound = (WorkloadKind::Deployment, "uid-new");
        let kept = of_workload(client, "shop", "app=web", bound, culprits).await;
        assert_eq!(kept, [culprit("web-new", Some("p1"))]);
    }

    #[tokio::test]
    async fn another_pod_of_the_name_or_an_unread_list_is_left_out() {
        let bound = (WorkloadKind::StatefulSet, "set");
        let pods = &[("db-0", "now", "set"), ("db-1", "now-1", "set")];
        let culprits = vec![culprit("db-0", Some("before")), culprit("db-1", None)];
        let client = serving(pods, &[], 200);
        let kept = of_workload(client, "shop", "app=db", bound, culprits.clone()).await;
        assert_eq!(kept, [culprit("db-1", Some("now-1"))]);
        let refused = serving(pods, &[], 500);
        let none = of_workload(refused, "shop", "app=db", bound, culprits).await;
        assert!(none.is_empty());
    }

    #[test]
    fn a_pods_own_failed_containers_are_kept() {
        let culprits = vec![culprit("p", None), culprit("p", Some("old"))];
        assert_eq!(of_pod(culprits, "p", "u"), [culprit("p", Some("u"))]);
    }
}
