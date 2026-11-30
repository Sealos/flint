//! Whether a cluster serves an add-on's kind, asked of discovery before the feed lists it.
//!
//! A cluster without the add-on answers a list of its kind with not found, but an identity that
//! may not list the kind is refused whether or not the add-on is installed, so a refusal alone
//! would leave the kind unknown on every cluster without it. Discovery tells the two apart: it
//! names every group a cluster serves, and any authenticated identity may read it.

use std::time::Duration;

use k8s_openapi::apimachinery::pkg::apis::meta::v1::APIResourceList;
use kube::core::discovery::v2::{ACCEPT_AGGREGATED_DISCOVERY_V2, APIGroupDiscoveryList};

use super::RequestGate;

/// What discovery says of a kind.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Served {
    /// The cluster serves it: list it.
    Yes,
    /// The cluster does not serve it: it has no objects.
    No,
    /// Discovery could not tell: list it, and let the list say.
    Unknown,
}

/// An add-on kind, as discovery names it.
#[derive(Clone, Copy, Debug)]
pub(super) struct AddOnKind {
    pub(super) group: &'static str,
    pub(super) version: &'static str,
    pub(super) resource: &'static str,
}

impl AddOnKind {
    /// Asks aggregated discovery, or the group's own discovery on a server without it. At most
    /// two requests, each within `timeout`.
    pub(super) async fn served(
        self,
        client: &kube::Client,
        requests: &RequestGate,
        timeout: Duration,
    ) -> Served {
        let request = http::Request::get("/apis")
            .header(http::header::ACCEPT, ACCEPT_AGGREGATED_DISCOVERY_V2)
            .body(Vec::new())
            .expect("valid aggregated discovery request");
        let aggregated = requests.run(client.request_text(request));
        let answer = match tokio::time::timeout(timeout, aggregated).await {
            Ok(Ok(body)) => serde_json::from_str::<APIGroupDiscoveryList>(&body)
                .ok()
                .and_then(|list| self.in_aggregated(&list)),
            Ok(Err(kube::Error::Api(status))) if matches!(status.code, 404 | 406) => None,
            Ok(Err(_)) | Err(_) => return Served::Unknown,
        };
        if let Some(served) = answer {
            return served;
        }
        let group_version = format!("{}/{}", self.group, self.version);
        let by_group = requests.run(client.list_api_group_resources(&group_version));
        match tokio::time::timeout(timeout, by_group).await {
            Ok(answer) => self.in_group(answer),
            Err(_) => Served::Unknown,
        }
    }

    /// What an aggregated `/apis` list says, or `None` if it is not one.
    fn in_aggregated(self, list: &APIGroupDiscoveryList) -> Option<Served> {
        // Every server serves some group: an empty list is not an answer.
        if list.items.is_empty() {
            return None;
        }
        let Some(group) = list.items.iter().find(|listed| {
            listed.metadata.as_ref().and_then(|m| m.name.as_deref()) == Some(self.group)
        }) else {
            return Some(Served::No);
        };
        let Some(version) = group
            .versions
            .iter()
            .find(|version| version.version.as_deref() == Some(self.version))
        else {
            return Some(Served::No);
        };
        // A stale group may lack what it serves.
        if version.freshness.as_deref().is_some_and(|f| f != "Current") {
            return Some(Served::Unknown);
        }
        let listed = version
            .resources
            .iter()
            .any(|found| found.resource.as_deref() == Some(self.resource));
        Some(if listed { Served::Yes } else { Served::No })
    }

    /// What the group's own discovery says.
    fn in_group(self, answer: Result<APIResourceList, kube::Error>) -> Served {
        match answer {
            Ok(list) if list.resources.iter().any(|r| r.name == self.resource) => Served::Yes,
            Ok(_) => Served::No,
            Err(kube::Error::Api(status)) if status.code == 404 => Served::No,
            Err(_) => Served::Unknown,
        }
    }
}

#[cfg(test)]
mod tests {
    use serde_json::{Value, json};

    use super::*;

    const KEDA: AddOnKind = AddOnKind {
        group: "keda.sh",
        version: "v1alpha1",
        resource: "scaledobjects",
    };

    fn group(name: &str, version: &str, resources: &[&str], freshness: &str) -> Value {
        let resources: Vec<Value> = resources.iter().map(|r| json!({"resource": r})).collect();
        json!({"metadata": {"name": name},
               "versions": [{"version": version, "resources": resources, "freshness": freshness}]})
    }

    fn aggregated(groups: Vec<Value>) -> Option<Served> {
        let list: APIGroupDiscoveryList = serde_json::from_value(json!({"items": groups})).unwrap();
        KEDA.in_aggregated(&list)
    }

    #[test]
    fn aggregated_discovery_says_whether_the_kind_is_served() {
        let apps = || group("apps", "v1", &["deployments"], "Current");
        assert_eq!(aggregated(vec![]), None, "an empty list is no answer");
        assert_eq!(aggregated(vec![apps()]), Some(Served::No));
        let keda = |version, resources: &[&str], freshness| {
            aggregated(vec![
                apps(),
                group("keda.sh", version, resources, freshness),
            ])
        };
        assert_eq!(
            keda("v1alpha1", &["scaledobjects", "scaledjobs"], "Current"),
            Some(Served::Yes)
        );
        assert_eq!(
            keda("v1alpha1", &["scaledjobs"], "Current"),
            Some(Served::No)
        );
        assert_eq!(keda("v2", &["scaledobjects"], "Current"), Some(Served::No));
        assert_eq!(
            keda("v1alpha1", &["scaledjobs"], "Stale"),
            Some(Served::Unknown)
        );
    }

    #[test]
    fn group_discovery_says_whether_the_kind_is_served() {
        let list = |names: &[&str]| -> APIResourceList {
            let resources: Vec<Value> = names
                .iter()
                .map(|name| {
                    json!({"name": name, "kind": "X", "namespaced": true,
                           "singularName": "", "verbs": ["list"]})
                })
                .collect();
            serde_json::from_value(json!({"groupVersion": "keda.sh/v1alpha1",
                                          "resources": resources}))
            .unwrap()
        };
        let status = |code| {
            kube::Error::Api(Box::new(kube::core::Status {
                code,
                ..kube::core::Status::default()
            }))
        };
        assert_eq!(KEDA.in_group(Ok(list(&["scaledobjects"]))), Served::Yes);
        assert_eq!(KEDA.in_group(Ok(list(&["scaledjobs"]))), Served::No);
        assert_eq!(KEDA.in_group(Err(status(404))), Served::No);
        assert_eq!(KEDA.in_group(Err(status(403))), Served::Unknown);
        assert_eq!(KEDA.in_group(Err(status(500))), Served::Unknown);
    }
}
