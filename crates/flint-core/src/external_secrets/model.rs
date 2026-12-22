//! Typed reading of the operator's objects: only the fields health needs, from the object as
//! JSON. The field names are the operator's `v1` API, which `v1beta1` shares for all of these.
//!
//! Server-supplied text is kept only where it is a name Flint shows (object names, namespaces)
//! or a reason that is a plain identifier. Condition messages are never kept: they quote
//! provider errors.

use k8s_openapi::jiff::{SignedDuration, Timestamp};
use serde_json::Value;

use super::EsKind;
use super::duration::parse_go_duration;

/// Where a store lives: a `SecretStore` in a namespace, or a `ClusterSecretStore`. Stores of the
/// same name in different scopes are different stores.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum StoreScope {
    Namespaced(String),
    Cluster,
}

/// A store's identity: what an `ExternalSecret`'s `secretStoreRef` resolves to.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct StoreKey {
    pub scope: StoreScope,
    pub name: String,
}

impl StoreKey {
    pub fn kind(&self) -> EsKind {
        match self.scope {
            StoreScope::Namespaced(_) => EsKind::SecretStore,
            StoreScope::Cluster => EsKind::ClusterSecretStore,
        }
    }

    pub fn namespace(&self) -> Option<&str> {
        match &self.scope {
            StoreScope::Namespaced(ns) => Some(ns),
            StoreScope::Cluster => None,
        }
    }
}

/// What an object's `Ready` condition says.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Readiness {
    /// `Ready` is `True`. `reason` only when it is a plain identifier (`SecretSynced`,
    /// `SecretDeleted`, `SecretMissing`).
    Ready { reason: Option<String> },
    /// `Ready` is `False`. `reason` only when it is a plain identifier (`SecretSyncedError`);
    /// `since` is when it turned `False` (`lastTransitionTime`), where the operator says.
    NotReady {
        reason: Option<String>,
        since: Option<Timestamp>,
    },
    /// No `Ready` condition yet, or its status is `Unknown`.
    Unknown,
}

impl Readiness {
    pub fn is_not_ready(&self) -> bool {
        matches!(self, Readiness::NotReady { .. })
    }

    /// The condition's reason, whatever its status.
    pub fn reason(&self) -> Option<&str> {
        match self {
            Readiness::Ready { reason } | Readiness::NotReady { reason, .. } => reason.as_deref(),
            Readiness::Unknown => None,
        }
    }

    /// When it turned not ready, where it is not ready and the operator says when.
    pub fn not_ready_since(&self) -> Option<Timestamp> {
        match self {
            Readiness::NotReady { since, .. } => *since,
            Readiness::Ready { .. } | Readiness::Unknown => None,
        }
    }

    fn of(object: &Value) -> Readiness {
        let Some(ready) = object
            .pointer("/status/conditions")
            .and_then(Value::as_array)
            .and_then(|c| c.iter().find(|c| text(c, "type") == Some("Ready")))
        else {
            return Readiness::Unknown;
        };
        let reason = || {
            text(ready, "reason")
                .filter(|r| is_identifier(r))
                .map(str::to_owned)
        };
        match text(ready, "status") {
            Some("True") => Readiness::Ready { reason: reason() },
            Some("False") => Readiness::NotReady {
                reason: reason(),
                since: text(ready, "lastTransitionTime").and_then(|t| t.parse().ok()),
            },
            _ => Readiness::Unknown,
        }
    }
}

/// `spec.refreshPolicy`. Unset means [`RefreshPolicy::Periodic`], as the operator treats it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RefreshPolicy {
    Periodic,
    CreatedOnce,
    OnChange,
    /// A value this version of Flint does not know: never judged stale.
    Other,
}

/// `spec.refreshInterval`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RefreshInterval {
    /// Not set. The CRD defaults it to an hour, so a served object should always have one; one
    /// without is never judged stale rather than judged against a guess.
    Absent,
    /// `0` (or negative): fetched once, never refreshed.
    Disabled,
    Every(SignedDuration),
    /// Not a duration Flint can read: never judged stale.
    Unreadable,
}

/// `spec.target.creationPolicy`: whether the operator makes the target Secret.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CreationPolicy {
    /// The default.
    Owner,
    Orphan,
    /// Merges into a Secret that must already exist.
    Merge,
    CreateOrMerge,
    /// Makes no Secret.
    None,
    /// A value this version of Flint does not know: the target is not checked.
    Other,
}

impl CreationPolicy {
    /// Whether a target Secret should exist once the resource has synced.
    pub fn expects_target(self) -> bool {
        matches!(
            self,
            CreationPolicy::Owner
                | CreationPolicy::Orphan
                | CreationPolicy::Merge
                | CreationPolicy::CreateOrMerge
        )
    }
}

/// An `ExternalSecret`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExternalSecret {
    pub namespace: String,
    pub name: String,
    pub uid: Option<String>,
    /// Every store it reads from, sorted: `spec.secretStoreRef` and the `sourceRef.storeRef` of
    /// each `data` and `dataFrom` entry. Empty when it names none (`secretStoreRef` is
    /// optional when every entry names its own source, and a generator is not a store).
    pub stores: Vec<StoreKey>,
    /// The object it writes: `spec.target.name`, or its own name.
    pub target: String,
    /// Whether that object is a Secret. `spec.target.manifest` can name another kind (a
    /// `ConfigMap`, say), whose presence is not checked.
    pub target_is_secret: bool,
    pub creation: CreationPolicy,
    /// `spec.syncWindows` is set: periodic refreshes run only inside (or outside) its windows,
    /// so a late refresh is not judged stale.
    pub sync_windows: bool,
    pub refresh_policy: RefreshPolicy,
    pub refresh_interval: RefreshInterval,
    pub ready: Readiness,
    /// `status.refreshTime`: when it last synced.
    pub refresh_time: Option<Timestamp>,
    /// The `ClusterExternalSecret` that made it, if one did.
    pub made_by: Option<String>,
}

impl ExternalSecret {
    /// `None` when the object has no name or namespace.
    pub fn from_object(object: &Value) -> Option<Self> {
        let (namespace, name, uid) = identity(object)?;
        let namespace = namespace?;
        let spec = object.get("spec").unwrap_or(&Value::Null);
        let store_ref = |r: &Value| {
            let name = text(r, "name").filter(|n| !n.is_empty())?;
            let scope = match text(r, "kind") {
                Some("ClusterSecretStore") => StoreScope::Cluster,
                // Unset means `SecretStore`, in the resource's own namespace.
                _ => StoreScope::Namespaced(namespace.clone()),
            };
            Some(StoreKey {
                scope,
                name: name.to_owned(),
            })
        };
        let entries = ["data", "dataFrom"]
            .into_iter()
            .filter_map(|field| spec.get(field).and_then(Value::as_array))
            .flatten();
        let mut stores: Vec<StoreKey> = spec
            .get("secretStoreRef")
            .into_iter()
            .chain(entries.filter_map(|e| e.pointer("/sourceRef/storeRef")))
            .filter_map(store_ref)
            .collect();
        stores.sort();
        stores.dedup();
        let target_spec = spec.get("target").unwrap_or(&Value::Null);
        let target_is_secret = target_spec
            .pointer("/manifest/kind")
            .and_then(Value::as_str)
            .is_none_or(|kind| kind.is_empty() || kind == "Secret");
        let target = text(target_spec, "name")
            .filter(|n| !n.is_empty())
            .unwrap_or(&name)
            .to_owned();
        let creation = match text(target_spec, "creationPolicy") {
            None | Some("Owner") => CreationPolicy::Owner,
            Some("Orphan") => CreationPolicy::Orphan,
            Some("Merge") => CreationPolicy::Merge,
            Some("CreateOrMerge") => CreationPolicy::CreateOrMerge,
            Some("None") => CreationPolicy::None,
            Some(_) => CreationPolicy::Other,
        };
        let refresh_policy = match text(spec, "refreshPolicy") {
            None | Some("") | Some("Periodic") => RefreshPolicy::Periodic,
            Some("CreatedOnce") => RefreshPolicy::CreatedOnce,
            Some("OnChange") => RefreshPolicy::OnChange,
            Some(_) => RefreshPolicy::Other,
        };
        let refresh_interval = match spec.get("refreshInterval") {
            None | Some(Value::Null) => RefreshInterval::Absent,
            Some(Value::String(s)) => match parse_go_duration(s) {
                Some(d) if d.is_positive() => RefreshInterval::Every(d),
                Some(_) => RefreshInterval::Disabled,
                None => RefreshInterval::Unreadable,
            },
            Some(_) => RefreshInterval::Unreadable,
        };
        let made_by = object
            .pointer("/metadata/ownerReferences")
            .and_then(Value::as_array)
            .and_then(|refs| {
                refs.iter()
                    .find(|r| text(r, "kind") == Some("ClusterExternalSecret"))
            })
            .and_then(|r| text(r, "name"))
            .map(str::to_owned);
        Some(ExternalSecret {
            ready: Readiness::of(object),
            refresh_time: object
                .pointer("/status/refreshTime")
                .and_then(Value::as_str)
                .and_then(|t| t.parse().ok()),
            namespace,
            name,
            uid,
            stores,
            target,
            target_is_secret,
            creation,
            sync_windows: spec.get("syncWindows").is_some_and(|w| !w.is_null()),
            refresh_policy,
            refresh_interval,
            made_by,
        })
    }

    /// Whether the operator deleted the target on purpose (`deletionPolicy: Delete` after the
    /// provider's secret went away), so its absence is neither a missing target nor a failed
    /// sync. The operator marks this `Ready=True` with reason `SecretDeleted` (`ResourceDeleted`
    /// for a manifest target); the reason is trusted whatever the status.
    pub fn target_deleted_on_purpose(&self) -> bool {
        matches!(
            self.ready.reason(),
            Some("SecretDeleted" | "ResourceDeleted")
        )
    }

    /// Whether the operator says the target is missing: `creationPolicy: Merge` with no Secret
    /// to merge into gives `Ready=True` with reason `SecretMissing`, and keeps advancing
    /// `status.refreshTime`.
    pub fn operator_reports_target_missing(&self) -> bool {
        self.target_is_secret && self.ready.reason() == Some("SecretMissing")
    }

    /// Whether its target Secret's presence is checked: the target is a Secret and the
    /// creation policy makes or merges into one.
    pub fn checks_target(&self) -> bool {
        self.target_is_secret && self.creation.expects_target()
    }
}

/// A `ClusterExternalSecret`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClusterExternalSecret {
    pub name: String,
    pub uid: Option<String>,
    pub ready: Readiness,
    /// `status.failedNamespaces[].namespace`, sorted.
    pub failed_namespaces: Vec<String>,
    /// How many namespaces it made an `ExternalSecret` in.
    pub provisioned: usize,
}

impl ClusterExternalSecret {
    pub fn from_object(object: &Value) -> Option<Self> {
        let (_, name, uid) = identity(object)?;
        let mut failed_namespaces: Vec<String> = object
            .pointer("/status/failedNamespaces")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(|f| text(f, "namespace"))
            .map(str::to_owned)
            .collect();
        failed_namespaces.sort();
        failed_namespaces.dedup();
        Some(ClusterExternalSecret {
            ready: Readiness::of(object),
            provisioned: object
                .pointer("/status/provisionedNamespaces")
                .and_then(Value::as_array)
                .map_or(0, Vec::len),
            name,
            uid,
            failed_namespaces,
        })
    }
}

/// A `SecretStore` or `ClusterSecretStore`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SecretStore {
    pub key: StoreKey,
    pub uid: Option<String>,
    pub ready: Readiness,
    /// The backend it reads from: the one key of `spec.provider` (`aws`, `vault`), where it is a
    /// plain identifier. `None` when absent or not one.
    pub provider: Option<String>,
}

impl SecretStore {
    /// `cluster` says which of the two kinds the object was listed as. `None` when a
    /// namespaced store has no namespace, or the object no name.
    pub fn from_object(object: &Value, cluster: bool) -> Option<Self> {
        let (namespace, name, uid) = identity(object)?;
        let scope = if cluster {
            StoreScope::Cluster
        } else {
            StoreScope::Namespaced(namespace?)
        };
        Some(SecretStore {
            key: StoreKey { scope, name },
            uid,
            ready: Readiness::of(object),
            provider: provider_of(object),
        })
    }
}

/// The name of the store's backend: the only key of `spec.provider` (the operator allows one).
fn provider_of(object: &Value) -> Option<String> {
    let provider = object.pointer("/spec/provider")?.as_object()?;
    let mut keys = provider.keys().filter(|k| is_identifier(k));
    let first = keys.next()?;
    keys.next().is_none().then(|| first.clone())
}

/// Namespace, name and uid. `None` without a name.
fn identity(object: &Value) -> Option<(Option<String>, String, Option<String>)> {
    let metadata = object.get("metadata")?;
    let name = text(metadata, "name").filter(|n| !n.is_empty())?;
    Some((
        text(metadata, "namespace")
            .filter(|n| !n.is_empty())
            .map(str::to_owned),
        name.to_owned(),
        text(metadata, "uid").map(str::to_owned),
    ))
}

fn text<'a>(value: &'a Value, key: &str) -> Option<&'a str> {
    value.get(key).and_then(Value::as_str)
}

/// A condition reason worth keeping: `SecretSyncedError`, `InvalidProviderConfig`.
fn is_identifier(reason: &str) -> bool {
    (1..=64).contains(&reason.len())
        && reason.starts_with(|c: char| c.is_ascii_alphabetic())
        && reason.bytes().all(|b| b.is_ascii_alphanumeric())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn reads_an_external_secret_with_defaults() {
        let es = ExternalSecret::from_object(&json!({
            "metadata": {"name": "db", "namespace": "shop", "uid": "u1"},
            "spec": {"secretStoreRef": {"name": "vault"}},
        }))
        .unwrap();
        assert_eq!(es.target, "db");
        assert_eq!(es.creation, CreationPolicy::Owner);
        assert_eq!(es.refresh_policy, RefreshPolicy::Periodic);
        assert_eq!(es.refresh_interval, RefreshInterval::Absent);
        assert_eq!(es.ready, Readiness::Unknown);
        assert_eq!(es.refresh_time, None);
        assert_eq!(
            es.stores,
            [StoreKey {
                scope: StoreScope::Namespaced("shop".into()),
                name: "vault".into()
            }]
        );
        assert!(es.target_is_secret);
        assert!(!es.sync_windows);
        assert!(es.checks_target());
    }

    #[test]
    fn reads_the_stores_of_every_data_entry() {
        let es = ExternalSecret::from_object(&json!({
            "metadata": {"name": "db", "namespace": "shop"},
            "spec": {
                "data": [
                    {"secretKey": "a", "sourceRef": {"storeRef": {"name": "vault"}}},
                    {"secretKey": "b", "sourceRef": {"storeRef":
                        {"name": "global", "kind": "ClusterSecretStore"}}},
                    {"secretKey": "c", "remoteRef": {"key": "c"}},
                ],
                "dataFrom": [
                    {"sourceRef": {"storeRef": {"name": "vault"}}},
                    {"sourceRef": {"generatorRef": {"name": "token", "kind": "Password"}}},
                ],
            },
        }))
        .unwrap();
        let stores: Vec<(EsKind, &str)> = es
            .stores
            .iter()
            .map(|k| (k.kind(), k.name.as_str()))
            .collect();
        assert_eq!(
            stores,
            [
                (EsKind::SecretStore, "vault"),
                (EsKind::ClusterSecretStore, "global"),
            ]
        );
    }

    #[test]
    fn reads_the_target_kind_and_sync_windows() {
        let with = |target: Value| {
            ExternalSecret::from_object(&json!({
                "metadata": {"name": "a", "namespace": "n"},
                "spec": {"target": target,
                    "syncWindows": {"kind": "deny", "windows": [{"schedule": "0 9 * * *"}]}},
            }))
            .unwrap()
        };
        let config_map = with(json!({"manifest": {"apiVersion": "v1", "kind": "ConfigMap"}}));
        assert!(!config_map.target_is_secret);
        assert!(!config_map.checks_target());
        assert!(config_map.sync_windows);
        assert!(with(json!({"manifest": {"apiVersion": "v1", "kind": "Secret"}})).checks_target());
    }

    #[test]
    fn reads_the_operator_s_target_reasons() {
        let with = |status: &str, reason: &str| {
            ExternalSecret::from_object(&json!({
                "metadata": {"name": "a", "namespace": "n"},
                "status": {"conditions": [{"type": "Ready", "status": status, "reason": reason}]},
            }))
            .unwrap()
        };
        assert!(with("True", "SecretDeleted").target_deleted_on_purpose());
        assert!(with("False", "SecretDeleted").target_deleted_on_purpose());
        assert!(with("True", "ResourceDeleted").target_deleted_on_purpose());
        assert!(!with("True", "SecretSynced").target_deleted_on_purpose());
        assert!(with("True", "SecretMissing").operator_reports_target_missing());
        assert!(!with("True", "SecretSynced").operator_reports_target_missing());
        assert_eq!(
            with("True", "SecretSynced").ready,
            Readiness::Ready {
                reason: Some("SecretSynced".into())
            }
        );
    }

    #[test]
    fn reads_every_field_health_needs() {
        let es = ExternalSecret::from_object(&json!({
            "metadata": {"name": "db", "namespace": "shop", "uid": "u1",
                "ownerReferences": [{"kind": "ClusterExternalSecret", "name": "shared"}]},
            "spec": {
                "secretStoreRef": {"name": "vault", "kind": "ClusterSecretStore"},
                "target": {"name": "db-creds", "creationPolicy": "Merge"},
                "refreshInterval": "15m",
                "refreshPolicy": "Periodic",
            },
            "status": {
                "refreshTime": "2026-11-30T10:00:00Z",
                "conditions": [{"type": "Ready", "status": "False",
                    "reason": "SecretSyncedError", "message": "provider said: token abc"}],
            },
        }))
        .unwrap();
        assert_eq!(es.target, "db-creds");
        assert_eq!(es.creation, CreationPolicy::Merge);
        assert_eq!(
            es.refresh_interval,
            RefreshInterval::Every(SignedDuration::from_mins(15))
        );
        assert_eq!(es.stores[0].scope, StoreScope::Cluster);
        assert_eq!(es.made_by.as_deref(), Some("shared"));
        assert_eq!(
            es.ready,
            Readiness::NotReady {
                reason: Some("SecretSyncedError".into()),
                since: None,
            }
        );
        assert_eq!(
            es.refresh_time,
            Some("2026-11-30T10:00:00Z".parse().unwrap())
        );
        assert!(!format!("{es:?}").contains("token abc"));
    }

    #[test]
    fn reads_policies_and_intervals() {
        let with = |spec: Value| {
            ExternalSecret::from_object(
                &json!({"metadata": {"name": "a", "namespace": "n"}, "spec": spec}),
            )
            .unwrap()
        };
        assert_eq!(
            with(json!({"refreshInterval": "0"})).refresh_interval,
            RefreshInterval::Disabled
        );
        assert_eq!(
            with(json!({"refreshInterval": "0s"})).refresh_interval,
            RefreshInterval::Disabled
        );
        assert_eq!(
            with(json!({"refreshInterval": "soon"})).refresh_interval,
            RefreshInterval::Unreadable
        );
        assert_eq!(
            with(json!({"refreshInterval": 60})).refresh_interval,
            RefreshInterval::Unreadable
        );
        assert_eq!(
            with(json!({"refreshPolicy": "CreatedOnce"})).refresh_policy,
            RefreshPolicy::CreatedOnce
        );
        assert_eq!(
            with(json!({"refreshPolicy": "OnChange"})).refresh_policy,
            RefreshPolicy::OnChange
        );
        assert_eq!(
            with(json!({"refreshPolicy": "Someday"})).refresh_policy,
            RefreshPolicy::Other
        );
        assert_eq!(
            with(json!({"target": {"creationPolicy": "None"}})).creation,
            CreationPolicy::None
        );
        assert_eq!(
            with(json!({"target": {"creationPolicy": "Later"}})).creation,
            CreationPolicy::Other
        );
        assert!(
            with(json!({"secretStoreRef": {"name": ""}}))
                .stores
                .is_empty()
        );
    }

    #[test]
    fn reads_when_a_resource_turned_not_ready() {
        let since = |status: &str, at: Value| {
            Readiness::of(&json!({"status": {"conditions": [
                {"type": "Ready", "status": status, "lastTransitionTime": at}]}}))
            .not_ready_since()
        };
        let at = "2026-11-30T10:00:00Z";
        assert_eq!(since("False", json!(at)), Some(at.parse().unwrap()));
        assert_eq!(since("False", json!("lately")), None);
        assert_eq!(since("False", Value::Null), None);
        assert_eq!(since("True", json!(at)), None, "ready since then");
    }

    #[test]
    fn drops_reasons_that_are_not_identifiers() {
        let ready = |reason: &str| {
            Readiness::of(&json!({"status": {"conditions": [
                {"type": "Ready", "status": "False", "reason": reason}]}}))
        };
        assert_eq!(
            ready("has spaces"),
            Readiness::NotReady {
                reason: None,
                since: None,
            }
        );
        assert_eq!(
            ready("InvalidProviderConfig"),
            Readiness::NotReady {
                reason: Some("InvalidProviderConfig".into()),
                since: None,
            }
        );
        assert_eq!(
            Readiness::of(&json!({"status": {"conditions": [
                {"type": "Ready", "status": "Unknown"}]}})),
            Readiness::Unknown
        );
    }

    #[test]
    fn needs_a_name_and_a_namespace_where_scoped() {
        assert!(ExternalSecret::from_object(&json!({"metadata": {"name": "a"}})).is_none());
        assert!(ExternalSecret::from_object(&json!({"metadata": {"namespace": "n"}})).is_none());
        assert!(SecretStore::from_object(&json!({"metadata": {"name": "a"}}), false).is_none());
        let cluster = SecretStore::from_object(&json!({"metadata": {"name": "a"}}), true).unwrap();
        assert_eq!(cluster.key.kind(), EsKind::ClusterSecretStore);
        assert_eq!(cluster.key.namespace(), None);
    }

    #[test]
    fn names_a_stores_provider_only_when_it_is_one_identifier() {
        let provider = |spec: Value| {
            SecretStore::from_object(&json!({"metadata": {"name": "a"}, "spec": spec}), true)
                .unwrap()
                .provider
        };
        assert_eq!(
            provider(json!({"provider": {"vault": {"server": "https://v"}}})).as_deref(),
            Some("vault")
        );
        assert_eq!(provider(json!({})), None);
        assert_eq!(provider(json!({"provider": {}})), None);
        assert_eq!(
            provider(json!({"provider": {"aws": {}, "gcpsm": {}}})),
            None
        );
        assert_eq!(provider(json!({"provider": {"has space": {}}})), None);
    }

    #[test]
    fn reads_a_cluster_external_secret() {
        let ces = ClusterExternalSecret::from_object(&json!({
            "metadata": {"name": "shared"},
            "status": {
                "failedNamespaces": [{"namespace": "b", "reason": "x"}, {"namespace": "a"}],
                "provisionedNamespaces": ["c", "d", "e"],
                "conditions": [{"type": "Ready", "status": "True"}],
            },
        }))
        .unwrap();
        assert_eq!(ces.failed_namespaces, ["a", "b"]);
        assert_eq!(ces.provisioned, 3);
        assert_eq!(ces.ready, Readiness::Ready { reason: None });
    }
}
