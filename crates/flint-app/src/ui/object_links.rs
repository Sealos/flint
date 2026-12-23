//! The other objects an object names: its owners, the node a pod runs on, what an autoscaler
//! scales, the stores an `ExternalSecret` reads and the Secret it writes. Read from the object
//! alone, which says who it means and never whether that object exists. GPUI-free.

use flint_core::KindId;
use flint_core::display::single_line;
use flint_core::external_secrets::{self, ExternalSecret};
use flint_core::redact::hide_server_credentials;
use serde_json::Value;

use super::dashboard::HELM_RELEASES_KIND;
use super::registry::OpenRelatedObject;

/// An object named by another one of the same cluster.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ObjectLink {
    /// The API group, empty for the core group.
    pub group: String,
    pub kind: String,
    /// The namespace it is in if its kind has one.
    pub namespace: Option<String>,
    pub name: String,
    /// Which object of that name is meant, where the reference says.
    pub uid: Option<String>,
}

impl ObjectLink {
    /// The one place a reference becomes a link: `None` when it names no kind or no object.
    fn new(group: &str, kind: &str, namespace: Option<&str>, name: &str) -> Option<Self> {
        (!kind.is_empty() && !name.is_empty()).then(|| ObjectLink {
            group: group.to_owned(),
            kind: kind.to_owned(),
            namespace: namespace.map(str::to_owned),
            name: name.to_owned(),
            uid: None,
        })
    }

    /// A Helm release, which is no API object: [`HELM_RELEASES_KIND`] stands for its kind.
    pub fn helm_release(namespace: &str, name: &str) -> OpenRelatedObject {
        OpenRelatedObject {
            kind: HELM_RELEASES_KIND.to_owned(),
            namespace: Some(namespace.to_owned()),
            name: name.to_owned(),
            ..Default::default()
        }
    }

    /// The object's name as a link shows it.
    pub fn label(&self) -> String {
        shown(&self.name)
    }

    /// What opens it.
    pub fn action(&self) -> OpenRelatedObject {
        OpenRelatedObject {
            group: self.group.clone(),
            kind: self.kind.clone(),
            namespace: self.namespace.clone(),
            name: self.name.clone(),
            uid: self.uid.clone(),
        }
    }
}

/// A line of the Overview that names another object.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Related {
    pub label: &'static str,
    pub link: ObjectLink,
}

/// Text of a reference on one line, with what the credential rules hide left out.
pub fn shown(text: &str) -> String {
    hide_server_credentials(&single_line(text))
}

fn str_at<'a>(value: &'a Value, pointer: &str) -> Option<&'a str> {
    value
        .pointer(pointer)
        .and_then(Value::as_str)
        .filter(|text| !text.is_empty())
}

/// The group of an `apiVersion`: empty for the core group (`v1`).
fn group_of(api_version: &str) -> &str {
    api_version.rsplit_once('/').map_or("", |(group, _)| group)
}

/// The object an owner `reference` of an object in `namespace` names. An owner is in its object's
/// namespace, or cluster-scoped. `None` when it does not say which kind it means.
pub fn owner(reference: &Value, namespace: Option<&str>) -> Option<ObjectLink> {
    let text = |key: &str| reference.get(key).and_then(Value::as_str);
    let version = text("apiVersion").filter(|version| !version.is_empty())?;
    let link = ObjectLink::new(group_of(version), text("kind")?, namespace, text("name")?)?;
    Some(ObjectLink {
        uid: text("uid").filter(|uid| !uid.is_empty()).map(str::to_owned),
        ..link
    })
}

/// What `object` names beside its owners, in the order the Overview lists it.
pub fn related(object: &Value) -> Vec<Related> {
    let group = str_at(object, "/apiVersion").map_or("", group_of);
    let kind = str_at(object, "/kind").unwrap_or_default();
    match (group, kind) {
        ("", "Pod") => node(object).into_iter().collect(),
        ("autoscaling", "HorizontalPodAutoscaler") => {
            scales(object, group, "").into_iter().collect()
        }
        ("keda.sh", "ScaledObject") => scales(object, group, "apps").into_iter().collect(),
        (external_secrets::GROUP, "ExternalSecret") => external_secret(object),
        _ => Vec::new(),
    }
}

fn node(pod: &Value) -> Option<Related> {
    let name = str_at(pod, "/spec/nodeName")?;
    Some(Related {
        label: "Node",
        link: ObjectLink::new("", "Node", None, name)?,
    })
}

/// The workload an autoscaler of `group` scales. A target without an `apiVersion` is in the
/// `unsaid` group, as the autoscaler's own controller reads it.
fn scales(object: &Value, group: &str, unsaid: &str) -> Option<Related> {
    let plural = match group {
        "keda.sh" => "scaledobjects",
        _ => "horizontalpodautoscalers",
    };
    let target =
        flint_core::autoscaler_hold::workload(&KindId::new(group, plural), object).target?;
    let group = str_at(object, "/spec/scaleTargetRef/apiVersion").map_or(unsaid, group_of);
    let namespace = str_at(object, "/metadata/namespace");
    Some(Related {
        label: "Scales",
        link: ObjectLink::new(group, &target.kind, namespace, &target.name)?,
    })
}

/// An `ExternalSecret`'s stores and the Secret it writes, by name only: nothing of the Secret is
/// read. A target of another kind is left out.
fn external_secret(object: &Value) -> Vec<Related> {
    let Some(es) = ExternalSecret::from_object(object) else {
        return Vec::new();
    };
    let stores = es.stores.iter().filter_map(|store| {
        Some(Related {
            label: "Store",
            link: ObjectLink::new(
                external_secrets::GROUP,
                store.kind().kind(),
                store.namespace(),
                &store.name,
            )?,
        })
    });
    let target = es
        .target_is_secret
        .then(|| ObjectLink::new("", "Secret", Some(&es.namespace), &es.target))
        .flatten()
        .map(|link| Related {
            label: "Target Secret",
            link,
        });
    stores.chain(target).collect()
}

/// A Pod's addresses as its status gives them, both families: "10.244.0.7, fd00::7".
pub fn pod_ips(pod: &Value) -> Option<String> {
    let all: Vec<&str> = pod
        .pointer("/status/podIPs")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|ip| str_at(ip, "/ip"))
        .collect();
    let text = if all.is_empty() {
        str_at(pod, "/status/podIP")?.to_owned()
    } else {
        all.join(", ")
    };
    Some(shown(&text))
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn link(group: &str, kind: &str, namespace: Option<&str>, name: &str) -> ObjectLink {
        ObjectLink::new(group, kind, namespace, name).unwrap()
    }

    fn named(object: &Value) -> Vec<(&'static str, ObjectLink)> {
        related(object)
            .into_iter()
            .map(|related| (related.label, related.link))
            .collect()
    }

    // covers #1445: an owner keeps its group and uid, so exactly that object can be opened.
    #[test]
    fn an_owner_keeps_its_group_and_uid() {
        let reference = json!({"apiVersion": "apps/v1", "kind": "ReplicaSet", "name": "web-1",
                               "uid": "rs-1"});
        let found = owner(&reference, Some("demo")).unwrap();
        assert_eq!(found.uid.as_deref(), Some("rs-1"));
        assert_eq!(
            ObjectLink { uid: None, ..found },
            link("apps", "ReplicaSet", Some("demo"), "web-1")
        );
        let core = json!({"apiVersion": "v1", "kind": "Node", "name": "n1", "uid": "n"});
        assert_eq!(owner(&core, None).unwrap().group, "");
        for incomplete in [
            json!({"kind": "ReplicaSet", "name": "web-1"}),
            json!({"apiVersion": "apps/v1", "name": "web-1"}),
            json!({"apiVersion": "apps/v1", "kind": "ReplicaSet"}),
        ] {
            assert_eq!(owner(&incomplete, None), None, "{incomplete}");
        }
    }

    #[test]
    fn a_pod_names_its_node_and_every_address() {
        let pod = json!({"apiVersion": "v1", "kind": "Pod", "spec": {"nodeName": "n1"},
                         "status": {"podIP": "10.0.0.7",
                                    "podIPs": [{"ip": "10.0.0.7"}, {"ip": "fd00::7"}]}});
        assert_eq!(named(&pod), [("Node", link("", "Node", None, "n1"))]);
        assert_eq!(pod_ips(&pod).as_deref(), Some("10.0.0.7, fd00::7"));
        let old = json!({"status": {"podIP": "10.0.0.7"}});
        assert_eq!(pod_ips(&old).as_deref(), Some("10.0.0.7"));
        // Not scheduled yet.
        let pending = json!({"apiVersion": "v1", "kind": "Pod", "spec": {}});
        assert_eq!(named(&pending), []);
        assert_eq!(pod_ips(&pending), None);
    }

    #[test]
    fn an_autoscaler_names_what_it_scales() {
        let scaler = |version: &str, kind: &str, target: Value| {
            named(&json!({"apiVersion": version, "kind": kind,
                          "metadata": {"namespace": "demo", "name": "s"},
                          "spec": {"scaleTargetRef": target}}))
        };
        let web = |group| [("Scales", link(group, "Deployment", Some("demo"), "web"))];
        let full = json!({"apiVersion": "apps/v1", "kind": "Deployment", "name": "web"});
        let hpa = "HorizontalPodAutoscaler";
        assert_eq!(scaler("autoscaling/v2", hpa, full.clone()), web("apps"));
        assert_eq!(
            scaler("keda.sh/v1alpha1", "ScaledObject", full),
            web("apps")
        );
        // KEDA reads a bare name as a Deployment of apps/v1.
        let bare = json!({"name": "web"});
        assert_eq!(
            scaler("keda.sh/v1alpha1", "ScaledObject", bare.clone()),
            web("apps")
        );
        assert_eq!(scaler("autoscaling/v2", hpa, bare), []);
        // The HPA controller reads a missing apiVersion as the core group.
        let core = json!({"kind": "ReplicationController", "name": "old"});
        assert_eq!(
            scaler("autoscaling/v2", hpa, core),
            [(
                "Scales",
                link("", "ReplicationController", Some("demo"), "old")
            )]
        );
        let custom = json!({"apiVersion": "argoproj.io/v1alpha1", "kind": "Rollout", "name": "r"});
        assert_eq!(
            scaler("autoscaling/v2", hpa, custom),
            [("Scales", link("argoproj.io", "Rollout", Some("demo"), "r"))]
        );
    }

    #[test]
    fn an_external_secret_names_its_stores_and_target() {
        let es = |spec: Value| {
            named(
                &json!({"apiVersion": "external-secrets.io/v1", "kind": "ExternalSecret",
                          "metadata": {"namespace": "demo", "name": "db"}, "spec": spec}),
            )
        };
        let group = external_secrets::GROUP;
        assert_eq!(
            es(
                json!({"secretStoreRef": {"name": "vault", "kind": "ClusterSecretStore"},
                      "target": {"name": "db-creds"},
                      "data": [{"sourceRef": {"storeRef": {"name": "local"}}}]})
            ),
            [
                ("Store", link(group, "SecretStore", Some("demo"), "local")),
                ("Store", link(group, "ClusterSecretStore", None, "vault")),
                (
                    "Target Secret",
                    link("", "Secret", Some("demo"), "db-creds")
                ),
            ]
        );
        // A target of another kind is not a Secret to open.
        assert_eq!(
            es(json!({"target": {"manifest": {"kind": "ConfigMap"}}})),
            []
        );
    }

    #[test]
    fn a_reference_is_shown_on_one_line() {
        assert_eq!(link("", "Node", None, "a\nb").label(), single_line("a\nb"));
        assert!(!shown("a\nb").contains('\n'));
    }
}
