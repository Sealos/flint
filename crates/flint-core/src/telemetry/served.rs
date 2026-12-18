//! Whether a cluster serves an add-on's kind, asked of discovery before the feed lists it.
//!
//! A cluster without the add-on answers a list of its kind with not found, but an identity that
//! may not list the kind is refused whether or not the add-on is installed, so a refusal alone
//! would leave the kind unknown on every cluster without it. Discovery tells the two apart: it
//! names every group a cluster serves, and any authenticated identity may read it.

use std::time::Duration;

use k8s_openapi::apimachinery::pkg::apis::meta::v1::{APIGroup, APIGroupList, APIResourceList};
use kube::core::discovery::v2::{
    ACCEPT_AGGREGATED_DISCOVERY_V2, APIGroupDiscovery, APIGroupDiscoveryList, APIVersionDiscovery,
};
use tokio::sync::Mutex;
use tokio::time::Instant;

use super::RequestGate;
use crate::external_secrets::{EsKind, GROUP as EXTERNAL_SECRETS_GROUP};
use crate::problems::GitOpsKind;

/// What discovery says of a kind.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Served {
    /// The cluster serves it at this version: list it.
    Yes(&'static str),
    /// The cluster does not serve it: it has no objects.
    No,
    /// The cluster serves it only at versions the feed does not read: its objects are unknown.
    OtherVersion,
    /// Discovery could not tell: list it, and let the list say.
    Unknown,
}

/// An add-on kind, as discovery names it.
#[derive(Clone, Copy, Debug)]
pub(super) struct AddOnKind {
    pub(super) group: &'static str,
    /// The versions the feed can read, most wanted first.
    pub(super) versions: &'static [&'static str],
    pub(super) resource: &'static str,
    /// What to say where only another version is served.
    pub(super) other_version: Served,
}

impl AddOnKind {
    pub(super) const fn gitops(kind: GitOpsKind) -> Self {
        Self {
            group: kind.group(),
            versions: kind.versions(),
            resource: kind.resource(),
            other_version: Served::OtherVersion,
        }
    }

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
        tokio::time::timeout(timeout, requests.run(self.served_by_group(client)))
            .await
            .unwrap_or(Served::Unknown)
    }

    /// What the group's own discovery says, for a server without aggregated discovery. One
    /// request: for a kind read at one version, that version's resources, and for one read at
    /// several, the group's versions. The second is enough for Flux, whose groups hold one kind
    /// each.
    pub(super) async fn served_by_group(self, client: &kube::Client) -> Served {
        if let [version] = self.versions {
            let group_version = format!("{}/{version}", self.group);
            return self.in_group(
                version,
                client.list_api_group_resources(&group_version).await,
            );
        }
        let request = http::Request::get(format!("/apis/{}", self.group))
            .body(Vec::new())
            .expect("valid group discovery request");
        self.in_group_versions(client.request(request).await)
    }

    /// What an aggregated `/apis` list says, or `None` if it is not one.
    pub(super) fn in_aggregated(self, list: &APIGroupDiscoveryList) -> Option<Served> {
        // Every server serves some group: an empty list is not an answer.
        if list.items.is_empty() {
            return None;
        }
        let Some(group) = list.items.iter().find(|listed| {
            listed.metadata.as_ref().and_then(|m| m.name.as_deref()) == Some(self.group)
        }) else {
            return Some(Served::No);
        };
        let stale = |version: &APIVersionDiscovery| {
            version.freshness.as_deref().is_some_and(|f| f != "Current")
        };
        let lists = |version: &APIVersionDiscovery| {
            version
                .resources
                .iter()
                .any(|found| found.resource.as_deref() == Some(self.resource))
        };
        for wanted in self.versions {
            let listed = group
                .versions
                .iter()
                .find(|version| version.version.as_deref() == Some(*wanted));
            match listed {
                // A stale group may lack what it serves.
                Some(version) if stale(version) => return Some(Served::Unknown),
                Some(version) if lists(version) => return Some(Served::Yes(wanted)),
                _ => {}
            }
        }
        let elsewhere = group
            .versions
            .iter()
            .any(|version| stale(version) || lists(version));
        Some(if elsewhere {
            self.other_version
        } else {
            Served::No
        })
    }

    /// What the resources of the group at `version` say.
    fn in_group(
        self,
        version: &'static str,
        answer: Result<APIResourceList, kube::Error>,
    ) -> Served {
        match answer {
            Ok(list) if list.resources.iter().any(|r| r.name == self.resource) => {
                Served::Yes(version)
            }
            Ok(_) => Served::No,
            Err(kube::Error::Api(status)) if status.code == 404 => Served::No,
            Err(_) => Served::Unknown,
        }
    }

    /// What the group's versions say.
    fn in_group_versions(self, answer: Result<APIGroup, kube::Error>) -> Served {
        match answer {
            Ok(group) => self
                .versions
                .iter()
                .find(|wanted| group.versions.iter().any(|v| v.version == **wanted))
                .map_or(self.other_version, |version| Served::Yes(version)),
            Err(kube::Error::Api(status)) if status.code == 404 => Served::No,
            Err(_) => Served::Unknown,
        }
    }
}

/// The version each External Secrets kind is read at: the first version, preferred first, that
/// serves it. A mixed install can serve one kind at one version only (`ExternalSecret` at `v1`
/// with `ClusterExternalSecret` still at `v1beta1`), so the preferred version alone would call
/// it absent. An incomplete answer does not vouch for any kind.
#[derive(Clone, Debug)]
pub(super) struct ExternalSecretsDiscovery {
    versions: [Option<String>; EsKind::ALL.len()],
}

impl ExternalSecretsDiscovery {
    pub(super) fn version_for(&self, kind: EsKind) -> Option<&str> {
        self.versions[kind as usize].as_deref()
    }

    /// Reads the group's versions as aggregated discovery lists them, preferred first. `None`
    /// when any is stale or unusable: what it lacks may only be missing from the answer.
    pub(super) fn from_aggregated(group: &APIGroupDiscovery) -> Option<Self> {
        let mut versions: [Option<String>; EsKind::ALL.len()] = Default::default();
        if group.versions.is_empty() {
            return None;
        }
        for version in &group.versions {
            if version.freshness.as_deref().is_some_and(|f| f != "Current") {
                return None;
            }
            let name = version.version.as_ref()?;
            crate::api_path::validate_group_version(EXTERNAL_SECRETS_GROUP, name).ok()?;
            for kind in EsKind::ALL {
                if versions[kind as usize].is_none()
                    && version
                        .resources
                        .iter()
                        .any(|r| r.resource.as_deref() == Some(kind.plural()))
                {
                    versions[kind as usize] = Some(name.clone());
                }
            }
        }
        Some(Self { versions })
    }
}

/// The group's versions from legacy discovery, preferred first, or absence confirmed by the
/// group list.
fn external_secrets_versions(groups: APIGroupList) -> Result<Option<Vec<String>>, ()> {
    let Some(group) = groups
        .groups
        .into_iter()
        .find(|g| g.name == EXTERNAL_SECRETS_GROUP)
    else {
        return Ok(None);
    };
    let mut versions = Vec::new();
    for version in group.preferred_version.into_iter().chain(group.versions) {
        crate::api_path::validate_api_version(
            EXTERNAL_SECRETS_GROUP,
            &version.version,
            &version.group_version,
        )
        .map_err(|_| ())?;
        if !versions.contains(&version.version) {
            versions.push(version.version);
        }
    }
    if versions.is_empty() {
        return Err(());
    }
    Ok(Some(versions))
}

/// The group's preferred version from legacy discovery, or absence confirmed by the group list.
pub(super) fn external_secrets_preferred(groups: APIGroupList) -> Result<Option<String>, ()> {
    Ok(external_secrets_versions(groups)?.map(|mut versions| versions.swap_remove(0)))
}

type EsoDiscovery = Result<Option<ExternalSecretsDiscovery>, ()>;

async fn discover_external_secrets(
    client: &kube::Client,
    requests: &RequestGate,
    timeout: Duration,
) -> EsoDiscovery {
    let request = http::Request::get("/apis")
        .header(http::header::ACCEPT, ACCEPT_AGGREGATED_DISCOVERY_V2)
        .body(Vec::new())
        .expect("valid aggregated discovery request");
    match tokio::time::timeout(timeout, requests.run(client.request_text(request))).await {
        Ok(Ok(body)) => {
            if let Some(list) = serde_json::from_str::<APIGroupDiscoveryList>(&body)
                .ok()
                .filter(|list| !list.items.is_empty())
            {
                return list
                    .items
                    .iter()
                    .find(|g| {
                        g.metadata.as_ref().and_then(|m| m.name.as_deref())
                            == Some(EXTERNAL_SECRETS_GROUP)
                    })
                    .map(|group| ExternalSecretsDiscovery::from_aggregated(group).ok_or(()))
                    .transpose();
            }
            // Older servers may have sent the legacy group list to the same request.
            if let Ok(groups) = serde_json::from_str::<APIGroupList>(&body) {
                return read_external_secrets_version(client, requests, timeout, groups).await;
            }
        }
        Ok(Err(kube::Error::Api(status))) if matches!(status.code, 404 | 406) => {}
        _ => return Err(()),
    }
    let groups = tokio::time::timeout(timeout, requests.run(client.list_api_groups()))
        .await
        .map_err(|_| ())?
        .map_err(|_| ())?;
    read_external_secrets_version(client, requests, timeout, groups).await
}

async fn read_external_secrets_version(
    client: &kube::Client,
    requests: &RequestGate,
    timeout: Duration,
    groups: APIGroupList,
) -> EsoDiscovery {
    let Some(versions) = external_secrets_versions(groups)? else {
        return Ok(None);
    };
    let mut found: [Option<String>; EsKind::ALL.len()] = Default::default();
    // Later versions are asked about only for the kinds the earlier ones did not serve.
    for version in versions {
        if found.iter().all(Option::is_some) {
            break;
        }
        let group_version = format!("{EXTERNAL_SECRETS_GROUP}/{version}");
        let list = tokio::time::timeout(
            timeout,
            requests.run(client.list_api_group_resources(&group_version)),
        )
        .await
        .map_err(|_| ())?
        .map_err(|_| ())?;
        for kind in EsKind::ALL {
            if found[kind as usize].is_none()
                && list.resources.iter().any(|r| r.name == kind.plural())
            {
                found[kind as usize] = Some(version.clone());
            }
        }
    }
    Ok(Some(ExternalSecretsDiscovery { versions: found }))
}

/// Shares a discovery round across the four tasks starting, retrying or rechecking together.
#[derive(Debug, Default)]
pub(super) struct ExternalSecretsDiscoveryCache(Mutex<Option<(Instant, EsoDiscovery)>>);

impl ExternalSecretsDiscoveryCache {
    pub(super) async fn discover(
        &self,
        client: &kube::Client,
        requests: &RequestGate,
        timeout: Duration,
    ) -> EsoDiscovery {
        let mut cached = self.0.lock().await;
        if let Some((at, answer)) = &*cached
            && at.elapsed() < Duration::from_secs(2)
        {
            return answer.clone();
        }
        let answer = discover_external_secrets(client, requests, timeout).await;
        *cached = Some((Instant::now(), answer.clone()));
        answer
    }
}

#[cfg(test)]
mod tests {
    use serde_json::{Value, json};

    use super::*;

    const KEDA: AddOnKind = AddOnKind {
        group: "keda.sh",
        versions: &["v1alpha1"],
        resource: "scaledobjects",
        other_version: Served::No,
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
            Some(Served::Yes("v1alpha1"))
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
        assert_eq!(
            KEDA.in_group("v1alpha1", Ok(list(&["scaledobjects"]))),
            Served::Yes("v1alpha1")
        );
        assert_eq!(
            KEDA.in_group("v1alpha1", Ok(list(&["scaledjobs"]))),
            Served::No
        );
        assert_eq!(KEDA.in_group("v1alpha1", Err(status(404))), Served::No);
        assert_eq!(KEDA.in_group("v1alpha1", Err(status(403))), Served::Unknown);
        assert_eq!(KEDA.in_group("v1alpha1", Err(status(500))), Served::Unknown);
    }

    // covers UP-141
    #[test]
    fn up_141_a_kind_served_only_at_an_older_version_is_read_there() {
        let mixed = json!({"metadata": {"name": EXTERNAL_SECRETS_GROUP}, "versions": [
            {"version": "v1", "freshness": "Current",
             "resources": [{"resource": "externalsecrets"}, {"resource": "secretstores"}]},
            {"version": "v1beta1", "freshness": "Current",
             "resources": [{"resource": "externalsecrets"},
                           {"resource": "clusterexternalsecrets"}]},
        ]});
        let found = ExternalSecretsDiscovery::from_aggregated(
            &serde_json::from_value(mixed.clone()).unwrap(),
        )
        .unwrap();
        assert_eq!(found.version_for(EsKind::ExternalSecret), Some("v1"));
        assert_eq!(found.version_for(EsKind::SecretStore), Some("v1"));
        assert_eq!(
            found.version_for(EsKind::ClusterExternalSecret),
            Some("v1beta1")
        );
        assert_eq!(found.version_for(EsKind::ClusterSecretStore), None);
        // A stale older version could hold what the answer lacks: no kind is vouched for.
        let mut stale = mixed;
        stale["versions"][1]["freshness"] = json!("Stale");
        assert!(
            ExternalSecretsDiscovery::from_aggregated(&serde_json::from_value(stale).unwrap())
                .is_none()
        );
    }

    // covers UP-141
    #[tokio::test]
    #[expect(
        clippy::disallowed_methods,
        reason = "the test client uses an in-memory API"
    )]
    async fn up_141_legacy_discovery_checks_the_other_versions_for_missing_kinds() {
        use kube::client::Body;
        use std::sync::Mutex;

        let asked = std::sync::Arc::new(Mutex::new(Vec::new()));
        let seen = std::sync::Arc::clone(&asked);
        let service = tower::service_fn(move |request: http::Request<Body>| {
            let path = request.uri().path().to_owned();
            seen.lock().unwrap().push(path.clone());
            let resources: &[&str] = match path.as_str() {
                "/apis/external-secrets.io/v1" => &["externalsecrets", "secretstores"],
                "/apis/external-secrets.io/v1beta1" => &["clusterexternalsecrets"],
                _ => &[],
            };
            let resources: Vec<Value> = resources
                .iter()
                .map(|name| {
                    json!({"name": name, "kind": "X", "namespaced": true,
                           "singularName": "", "verbs": ["list"]})
                })
                .collect();
            let body =
                json!({"kind": "APIResourceList", "groupVersion": "x", "resources": resources});
            async move {
                Ok::<_, std::convert::Infallible>(
                    http::Response::builder()
                        .status(200)
                        .body(Body::from(body.to_string().into_bytes()))
                        .unwrap(),
                )
            }
        });
        let client = kube::Client::new(service, "default");
        let groups: APIGroupList = serde_json::from_value(json!({"groups": [{
            "name": EXTERNAL_SECRETS_GROUP,
            "versions": [
                {"groupVersion": "external-secrets.io/v1", "version": "v1"},
                {"groupVersion": "external-secrets.io/v1beta1", "version": "v1beta1"},
            ],
            "preferredVersion": {"groupVersion": "external-secrets.io/v1", "version": "v1"},
        }]}))
        .unwrap();
        let found = read_external_secrets_version(
            &client,
            &RequestGate::default(),
            Duration::from_secs(1),
            groups,
        )
        .await
        .unwrap()
        .unwrap();
        assert_eq!(found.version_for(EsKind::SecretStore), Some("v1"));
        assert_eq!(
            found.version_for(EsKind::ClusterExternalSecret),
            Some("v1beta1")
        );
        assert_eq!(found.version_for(EsKind::ClusterSecretStore), None);
        assert_eq!(asked.lock().unwrap().len(), 2);
    }
}
