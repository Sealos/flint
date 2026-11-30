//! Reading a cluster's External Secrets resources, and which of their target Secrets exist.
//!
//! The four kinds are listed first and the Secrets after, so a resource that reports a synced
//! target was listed before the Secret list that should show it.

use std::collections::{BTreeMap, BTreeSet};

use futures::StreamExt as _;
use k8s_openapi::api::core::v1::Secret;
use kube::Client;
use kube::api::ListParams;
use serde::Deserialize;
use serde_json::Value;

use super::model::{ClusterExternalSecret, ExternalSecret, SecretStore};
use super::{EsKind, EsoKinds};
use crate::SafeErrorText;
use crate::api_error::{ApiError, ApiErrorKind};
use crate::api_path;
use crate::cluster::ClusterError;
use crate::read::{KindInfo, dynamic_api};

/// Namespaces whose Secrets are listed at once.
const SECRET_LIST_CONCURRENCY: usize = 8;
/// Names per page of a namespace's Secret list.
const SECRET_PAGE: u32 = 500;
/// Pages read per namespace before its Secrets count as unknown.
const SECRET_MAX_PAGES: usize = 200;

/// Why a list could not be read.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReadGap {
    /// RBAC does not allow listing it.
    Forbidden,
    /// Anything else, worded safely.
    Failed(SafeErrorText),
}

impl ReadGap {
    fn of(err: &kube::Error) -> ReadGap {
        match ApiError::from_kube(err) {
            Some(api) if api.kind() == ApiErrorKind::Forbidden => ReadGap::Forbidden,
            _ => ReadGap::Failed(ClusterError::kube_ref(err).summary()),
        }
    }
}

/// One kind's objects, or why there are none to judge. A kind that could not be listed is never
/// counted as healthy or as missing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum KindRead<T> {
    NotServed,
    Listed(Vec<T>),
    Unreadable(ReadGap),
}

// A derive would require `T: Default`, which the object types are not.
#[allow(clippy::derivable_impls)]
impl<T> Default for KindRead<T> {
    fn default() -> Self {
        KindRead::NotServed
    }
}

impl<T> KindRead<T> {
    /// The objects, or none when not listed.
    pub fn items(&self) -> &[T] {
        match self {
            KindRead::Listed(items) => items,
            _ => &[],
        }
    }

    pub fn is_listed(&self) -> bool {
        matches!(self, KindRead::Listed(_))
    }
}

/// What a namespace's Secret list said.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NamespaceSecrets {
    /// The names of every Secret in it.
    Known(BTreeSet<String>),
    Unknown(ReadGap),
}

/// Which Secrets exist, by namespace: names only.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SecretPresence {
    namespaces: BTreeMap<String, NamespaceSecrets>,
}

impl SecretPresence {
    /// Records a namespace's list.
    pub fn insert(&mut self, namespace: impl Into<String>, secrets: NamespaceSecrets) {
        self.namespaces.insert(namespace.into(), secrets);
    }

    /// Records that `names` are every Secret in `namespace`.
    pub fn known<I, S>(&mut self, namespace: impl Into<String>, names: I)
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        self.insert(
            namespace,
            NamespaceSecrets::Known(names.into_iter().map(Into::into).collect()),
        );
    }

    /// Whether the Secret exists; `None` when its namespace was not or could not be listed.
    pub fn exists(&self, namespace: &str, name: &str) -> Option<bool> {
        match self.namespaces.get(namespace)? {
            NamespaceSecrets::Known(names) => Some(names.contains(name)),
            NamespaceSecrets::Unknown(_) => None,
        }
    }

    /// Namespaces whose Secrets could not be listed, and why.
    pub fn unknown(&self) -> impl Iterator<Item = (&str, &ReadGap)> {
        self.namespaces.iter().filter_map(|(ns, s)| match s {
            NamespaceSecrets::Unknown(gap) => Some((ns.as_str(), gap)),
            NamespaceSecrets::Known(_) => None,
        })
    }
}

/// Everything health is judged from, for one cluster.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Inventory {
    pub external_secrets: KindRead<ExternalSecret>,
    pub cluster_external_secrets: KindRead<ClusterExternalSecret>,
    pub secret_stores: KindRead<SecretStore>,
    pub cluster_secret_stores: KindRead<SecretStore>,
    /// The namespaces of `ExternalSecret`s that should have a target Secret.
    pub secrets: SecretPresence,
}

impl Inventory {
    /// What was read of `kind`, as a count-free view: listed, not served or unreadable.
    pub fn read_state(&self, kind: EsKind) -> KindRead<()> {
        fn state<T>(read: &KindRead<T>) -> KindRead<()> {
            match read {
                KindRead::NotServed => KindRead::NotServed,
                KindRead::Listed(_) => KindRead::Listed(Vec::new()),
                KindRead::Unreadable(gap) => KindRead::Unreadable(gap.clone()),
            }
        }
        match kind {
            EsKind::ExternalSecret => state(&self.external_secrets),
            EsKind::ClusterExternalSecret => state(&self.cluster_external_secrets),
            EsKind::SecretStore => state(&self.secret_stores),
            EsKind::ClusterSecretStore => state(&self.cluster_secret_stores),
        }
    }
}

/// Lists the served kinds, then the Secret names of every namespace with an `ExternalSecret`
/// that should have a target. Never fails as a whole: each list that fails is recorded as
/// unreadable. No Secret values are requested or parsed (see the module docs of
/// [`external_secrets`](super)).
pub async fn read_inventory(client: &Client, kinds: &EsoKinds) -> Inventory {
    let (external_secrets, cluster_external_secrets, secret_stores, cluster_secret_stores) = futures::join!(
        list_kind(
            client,
            kinds.get(EsKind::ExternalSecret),
            ExternalSecret::from_object
        ),
        list_kind(
            client,
            kinds.get(EsKind::ClusterExternalSecret),
            ClusterExternalSecret::from_object
        ),
        list_kind(client, kinds.get(EsKind::SecretStore), |o| {
            SecretStore::from_object(o, false)
        }),
        list_kind(client, kinds.get(EsKind::ClusterSecretStore), |o| {
            SecretStore::from_object(o, true)
        }),
    );
    let namespaces: BTreeSet<String> = external_secrets
        .items()
        .iter()
        .filter(|es| es.creation.expects_target())
        .map(|es| es.namespace.clone())
        .collect();
    let mut secrets = SecretPresence::default();
    let mut lists = futures::stream::iter(namespaces)
        .map(|ns| async move {
            let names = secret_names(client, &ns).await;
            (ns, names)
        })
        .buffer_unordered(SECRET_LIST_CONCURRENCY);
    while let Some((ns, names)) = lists.next().await {
        secrets.insert(ns, names);
    }
    drop(lists);
    Inventory {
        external_secrets,
        cluster_external_secrets,
        secret_stores,
        cluster_secret_stores,
        secrets,
    }
}

async fn list_kind<T>(
    client: &Client,
    kind: Option<&KindInfo>,
    parse: impl Fn(&Value) -> Option<T>,
) -> KindRead<T> {
    let Some(kind) = kind else {
        return KindRead::NotServed;
    };
    let api = match dynamic_api(client, kind, None, None) {
        Ok(api) => api,
        Err(err) => {
            return KindRead::Unreadable(ReadGap::Failed(SafeErrorText::reduced(&err.to_string())));
        }
    };
    match api.list(&ListParams::default()).await {
        Ok(list) => KindRead::Listed(
            list.items
                .iter()
                .filter_map(|o| serde_json::to_value(o).ok())
                .filter_map(|o| parse(&o))
                .collect(),
        ),
        Err(err) => KindRead::Unreadable(ReadGap::of(&err)),
    }
}

/// A metadata list of Secrets, parsed into names. Every other field the server sends (labels,
/// annotations, and `data` from a server that ignores the metadata-only request) is skipped by
/// the parser without being kept.
#[derive(Deserialize)]
struct NameList {
    #[serde(default)]
    metadata: ListMeta,
    #[serde(default)]
    items: Vec<NamedItem>,
}

#[derive(Deserialize, Default)]
struct ListMeta {
    #[serde(default, rename = "continue")]
    continue_: Option<String>,
}

#[derive(Deserialize)]
struct NamedItem {
    metadata: ItemName,
}

#[derive(Deserialize)]
struct ItemName {
    name: String,
}

/// The names of every Secret in `namespace`, read page by page from metadata lists.
async fn secret_names(client: &Client, namespace: &str) -> NamespaceSecrets {
    if !api_path::is_dns1123_label(namespace) {
        return NamespaceSecrets::Unknown(ReadGap::Failed(SafeErrorText::reduced(
            "not a valid namespace name",
        )));
    }
    let url = <Secret as kube::Resource>::url_path(&(), Some(namespace));
    let mut names = BTreeSet::new();
    let mut token: Option<String> = None;
    for _ in 0..SECRET_MAX_PAGES {
        let mut params = ListParams::default().limit(SECRET_PAGE);
        if let Some(token) = &token {
            params = params.continue_token(token);
        }
        let request = match kube::core::Request::new(&url).list_metadata(&params) {
            Ok(request) => request,
            Err(err) => {
                return NamespaceSecrets::Unknown(ReadGap::Failed(SafeErrorText::reduced(
                    &err.to_string(),
                )));
            }
        };
        let page: NameList = match client.request(request).await {
            Ok(page) => page,
            Err(err) => return NamespaceSecrets::Unknown(ReadGap::of(&err)),
        };
        names.extend(page.items.into_iter().map(|i| i.metadata.name));
        token = page.metadata.continue_.filter(|t| !t.is_empty());
        if token.is_none() {
            return NamespaceSecrets::Known(names);
        }
    }
    NamespaceSecrets::Unknown(ReadGap::Failed(SafeErrorText::reduced(
        "too many Secrets to list",
    )))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_name_list_keeps_names_and_skips_everything_else() {
        let page: NameList = serde_json::from_value(serde_json::json!({
            "kind": "PartialObjectMetadataList",
            "metadata": {"continue": "next"},
            "items": [{
                "metadata": {"name": "db", "annotations": {"note": "SENTINEL"}},
                "data": {"password": "U0VOVElORUw="},
                "stringData": {"password": "SENTINEL"},
            }],
        }))
        .unwrap();
        assert_eq!(page.metadata.continue_.as_deref(), Some("next"));
        assert_eq!(page.items.len(), 1);
        assert_eq!(page.items[0].metadata.name, "db");
    }

    #[test]
    fn presence_says_unknown_for_unlisted_namespaces() {
        let mut presence = SecretPresence::default();
        presence.known("shop", ["db"]);
        presence.insert("ops", NamespaceSecrets::Unknown(ReadGap::Forbidden));
        assert_eq!(presence.exists("shop", "db"), Some(true));
        assert_eq!(presence.exists("shop", "cache"), Some(false));
        assert_eq!(presence.exists("ops", "db"), None);
        assert_eq!(presence.exists("other", "db"), None);
        assert_eq!(
            presence.unknown().collect::<Vec<_>>(),
            [("ops", &ReadGap::Forbidden)]
        );
    }
}
