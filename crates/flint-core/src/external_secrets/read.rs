//! Reading a cluster's External Secrets resources, and which of their target Secrets exist.
//!
//! The four kinds are listed first and the Secrets after, so a resource that reports a synced
//! target was listed before the Secret list that should show it.
//!
//! Every request has its own deadline ([`READ_DEADLINE`]): one list that stalls leaves its kind
//! or target unknown and the rest of the inventory is still read. Answers are fetched as text
//! and parsed here, so an answer that cannot be parsed is reported in fixed words and is never
//! logged or kept.

use std::collections::{BTreeMap, BTreeSet};
use std::time::Duration;

use futures::StreamExt as _;
use k8s_openapi::api::core::v1::Secret;
use kube::Client;
use kube::api::{DynamicObject, ListParams};
use serde::Deserialize;
use serde::de::DeserializeOwned;
use serde_json::Value;

use super::model::{ClusterExternalSecret, ExternalSecret, SecretStore};
use super::{EsKind, EsoKinds};
use crate::SafeErrorText;
use crate::api_error::{ApiError, ApiErrorKind};
use crate::api_path;
use crate::cluster::ClusterError;
use crate::read::KindInfo;

/// How long one request may take before what it reads counts as unknown.
pub const READ_DEADLINE: Duration = Duration::from_secs(20);
/// Target Secrets checked at once.
const TARGET_CHECK_CONCURRENCY: usize = 8;
/// Target Secrets checked per inventory; the rest are unknown.
const MAX_TARGET_CHECKS: usize = 2000;
/// How long all the target checks of one inventory may take together; the targets not checked
/// by then are unknown.
pub const TARGET_CHECKS_DEADLINE: Duration = Duration::from_secs(60);
/// Objects per page of a kind's list.
const KIND_PAGE: u32 = 500;
/// Pages read per kind before it counts as unreadable.
const KIND_MAX_PAGES: usize = 40;

/// Why a list could not be read.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReadGap {
    /// RBAC does not allow listing it.
    Forbidden,
    /// No answer within the read deadline.
    TimedOut,
    /// Anything else, worded safely.
    Failed(SafeErrorText),
}

impl ReadGap {
    fn of(err: &kube::Error) -> ReadGap {
        match err {
            // Said in fixed words: a parse error can quote the answer.
            kube::Error::FromUtf8(_) | kube::Error::SerdeError(_) => unreadable_answer(),
            _ => match ApiError::from_kube(err) {
                Some(api) if api.kind() == ApiErrorKind::Forbidden => ReadGap::Forbidden,
                _ => ReadGap::Failed(ClusterError::kube_ref(err).summary()),
            },
        }
    }

    fn failed(text: &str) -> ReadGap {
        ReadGap::Failed(SafeErrorText::reduced(text))
    }
}

fn unreadable_answer() -> ReadGap {
    ReadGap::failed("the API server's answer could not be read")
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

/// Whether one target Secret exists.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TargetPresence {
    Present,
    Absent,
    Unknown(ReadGap),
}

/// Which target Secrets exist, by namespace and name: names only.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SecretPresence {
    targets: BTreeMap<(String, String), TargetPresence>,
}

impl SecretPresence {
    /// Records what the check of one Secret found.
    pub fn insert(
        &mut self,
        namespace: impl Into<String>,
        name: impl Into<String>,
        presence: TargetPresence,
    ) {
        self.targets
            .insert((namespace.into(), name.into()), presence);
    }

    /// Records that the Secret exists, or not.
    pub fn set(&mut self, namespace: impl Into<String>, name: impl Into<String>, exists: bool) {
        let presence = if exists {
            TargetPresence::Present
        } else {
            TargetPresence::Absent
        };
        self.insert(namespace, name, presence);
    }

    /// Whether the Secret exists; `None` when it was not or could not be checked.
    pub fn exists(&self, namespace: &str, name: &str) -> Option<bool> {
        match self.targets.get(&(namespace.to_owned(), name.to_owned()))? {
            TargetPresence::Present => Some(true),
            TargetPresence::Absent => Some(false),
            TargetPresence::Unknown(_) => None,
        }
    }

    /// Whether the check of the Secret is recorded, whatever it found.
    fn checked(&self, namespace: &str, name: &str) -> bool {
        self.targets
            .contains_key(&(namespace.to_owned(), name.to_owned()))
    }

    /// Secrets that could not be checked, by namespace and name, and why.
    pub fn unknown(&self) -> impl Iterator<Item = (&str, &str, &ReadGap)> {
        self.targets.iter().filter_map(|((ns, name), p)| match p {
            TargetPresence::Unknown(gap) => Some((ns.as_str(), name.as_str(), gap)),
            TargetPresence::Present | TargetPresence::Absent => None,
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
    /// The target Secrets of the `ExternalSecret`s that should have one.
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

/// [`read_inventory_within`] with [`READ_DEADLINE`] for each request.
pub async fn read_inventory(client: &Client, kinds: &EsoKinds) -> Inventory {
    read_inventory_within(client, kinds, READ_DEADLINE).await
}

/// Lists the served kinds, then checks the target Secret of every `ExternalSecret` that should
/// have one. Never fails as a whole: each request that fails or takes longer than `deadline`
/// leaves its kind unreadable or its target unknown. It reads only what it needs: each target
/// check is a metadata list narrowed to the target's name (see the module docs of
/// [`external_secrets`](super)).
pub async fn read_inventory_within(
    client: &Client,
    kinds: &EsoKinds,
    deadline: Duration,
) -> Inventory {
    let mut inventory = read_kinds_within(client, kinds, deadline).await;
    let targets = targets_to_check(&inventory.external_secrets);
    inventory.secrets =
        check_targets_within(client, targets, deadline, TARGET_CHECKS_DEADLINE).await;
    inventory
}

/// The first half of [`read_inventory_within`]: the served kinds' lists, with no target checked
/// (`secrets` is empty), so they can be shown before the checks end.
pub async fn read_kinds_within(client: &Client, kinds: &EsoKinds, deadline: Duration) -> Inventory {
    let (external_secrets, cluster_external_secrets, secret_stores, cluster_secret_stores) = futures::join!(
        list_kind(
            client,
            kinds.get(EsKind::ExternalSecret),
            deadline,
            ExternalSecret::from_object
        ),
        list_kind(
            client,
            kinds.get(EsKind::ClusterExternalSecret),
            deadline,
            ClusterExternalSecret::from_object
        ),
        list_kind(client, kinds.get(EsKind::SecretStore), deadline, |o| {
            SecretStore::from_object(o, false)
        }),
        list_kind(
            client,
            kinds.get(EsKind::ClusterSecretStore),
            deadline,
            |o| { SecretStore::from_object(o, true) }
        ),
    );
    Inventory {
        external_secrets,
        cluster_external_secrets,
        secret_stores,
        cluster_secret_stores,
        secrets: SecretPresence::default(),
    }
}

/// The target Secrets, by namespace and name, of the listed `ExternalSecret`s that should have
/// one.
pub fn targets_to_check(external_secrets: &KindRead<ExternalSecret>) -> BTreeSet<(String, String)> {
    external_secrets
        .items()
        .iter()
        .filter(|es| es.checks_target())
        .map(|es| (es.namespace.clone(), es.target.clone()))
        .collect()
}

/// The second half of [`read_inventory_within`]: whether each of `targets` exists. Each check
/// has `deadline`, and all of them together `total`: a target not checked by then is unknown.
pub async fn check_targets_within(
    client: &Client,
    targets: BTreeSet<(String, String)>,
    deadline: Duration,
    total: Duration,
) -> SecretPresence {
    let end = tokio::time::Instant::now() + total;
    let mut secrets = SecretPresence::default();
    let mut checks = futures::stream::iter(targets.iter().cloned().enumerate())
        .map(|(i, (ns, name))| async move {
            let presence = if i < MAX_TARGET_CHECKS {
                target_presence(client, &ns, &name, deadline).await
            } else {
                TargetPresence::Unknown(ReadGap::failed("too many target Secrets to check"))
            };
            (ns, name, presence)
        })
        .buffer_unordered(TARGET_CHECK_CONCURRENCY);
    while let Ok(Some((ns, name, presence))) = tokio::time::timeout_at(end, checks.next()).await {
        secrets.insert(ns, name, presence);
    }
    drop(checks);
    for (ns, name) in targets {
        if !secrets.checked(&ns, &name) {
            secrets.insert(ns, name, TargetPresence::Unknown(ReadGap::TimedOut));
        }
    }
    secrets
}

/// A list page. The item type decides what is parsed: a target check's items keep their name
/// and nothing else. An empty metadata-only list's `items` is `null`, as the API server writes
/// it.
#[derive(Deserialize)]
struct Page<T> {
    #[serde(default)]
    metadata: ListMeta,
    #[serde(
        default = "Vec::new",
        deserialize_with = "null_as_empty",
        bound(deserialize = "T: Deserialize<'de>")
    )]
    items: Vec<T>,
}

/// An empty list when `items` is `null`.
fn null_as_empty<'de, D, T>(deserializer: D) -> Result<Vec<T>, D::Error>
where
    D: serde::Deserializer<'de>,
    T: Deserialize<'de>,
{
    Ok(Option::<Vec<T>>::deserialize(deserializer)?.unwrap_or_default())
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

/// Sends `request` and parses its answer, within `deadline`. The answer is fetched as text so
/// that nothing logs it when it does not parse, and dropped once parsed; the parse error is not
/// kept either, as it can quote the answer.
async fn fetch<T: DeserializeOwned>(
    client: &Client,
    request: http::Request<Vec<u8>>,
    deadline: Duration,
) -> Result<T, ReadGap> {
    let text = match tokio::time::timeout(deadline, client.request_text(request)).await {
        Err(_) => return Err(ReadGap::TimedOut),
        Ok(Err(err)) => return Err(ReadGap::of(&err)),
        Ok(Ok(text)) => text,
    };
    let parsed = serde_json::from_str(&text);
    drop(text);
    parsed.map_err(|_| unreadable_answer())
}

async fn list_kind<T>(
    client: &Client,
    kind: Option<&KindInfo>,
    deadline: Duration,
    parse: impl Fn(&Value) -> Option<T>,
) -> KindRead<T> {
    let Some(kind) = kind else {
        return KindRead::NotServed;
    };
    if let Err(err) = api_path::validate_resource_path(&kind.resource, None, None) {
        return KindRead::Unreadable(ReadGap::failed(&err.to_string()));
    }
    let url = <DynamicObject as kube::Resource>::url_path(&kind.resource, None);
    let mut items = Vec::new();
    let mut token: Option<String> = None;
    for _ in 0..KIND_MAX_PAGES {
        let mut params = ListParams::default().limit(KIND_PAGE);
        if let Some(token) = &token {
            params = params.continue_token(token);
        }
        let request = match kube::core::Request::new(&url).list(&params) {
            Ok(request) => request,
            Err(err) => return KindRead::Unreadable(ReadGap::failed(&err.to_string())),
        };
        let page: Page<Value> = match fetch(client, request, deadline).await {
            Ok(page) => page,
            Err(gap) => return KindRead::Unreadable(gap),
        };
        items.extend(page.items.iter().filter_map(&parse));
        token = page.metadata.continue_.filter(|t| !t.is_empty());
        if token.is_none() {
            return KindRead::Listed(items);
        }
    }
    KindRead::Unreadable(ReadGap::failed("too many objects to list"))
}

/// Whether the Secret `name` exists in `namespace`: a metadata list narrowed to that name
/// (`fieldSelector=metadata.name=...`), parsed into names. Every other field the server sends
/// (labels, annotations, and `data` from a server that ignores the metadata-only request) is
/// skipped by the parser without being kept, and only an item of exactly that name counts, in
/// case the server ignores the field selector too.
pub(crate) async fn target_presence(
    client: &Client,
    namespace: &str,
    name: &str,
    deadline: Duration,
) -> TargetPresence {
    if !api_path::is_dns1123_label(namespace) || !api_path::is_dns1123_subdomain(name) {
        return TargetPresence::Unknown(ReadGap::failed("not a valid Secret name"));
    }
    let url = <Secret as kube::Resource>::url_path(&(), Some(namespace));
    let params = ListParams::default().fields(&format!("metadata.name={name}"));
    let request = match kube::core::Request::new(&url).list_metadata(&params) {
        Ok(request) => request,
        Err(err) => return TargetPresence::Unknown(ReadGap::failed(&err.to_string())),
    };
    match fetch::<Page<NamedItem>>(client, request, deadline).await {
        Ok(page) if page.items.iter().any(|i| i.metadata.name == name) => TargetPresence::Present,
        // Without a `limit` the server sends every match at once, so a continue token means
        // the answer is not the whole list.
        Ok(page)
            if page
                .metadata
                .continue_
                .as_deref()
                .is_some_and(|t| !t.is_empty()) =>
        {
            TargetPresence::Unknown(ReadGap::failed("the Secret list was cut short"))
        }
        Ok(_) => TargetPresence::Absent,
        Err(gap) => TargetPresence::Unknown(gap),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_name_list_keeps_names_and_skips_everything_else() {
        let page: Page<NamedItem> = serde_json::from_value(serde_json::json!({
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
    fn an_empty_metadata_list_with_null_items_names_nothing() {
        let page: Page<NamedItem> = serde_json::from_value(serde_json::json!({
            "kind": "PartialObjectMetadataList",
            "metadata": {},
            "items": null,
        }))
        .unwrap();
        assert!(page.items.is_empty());
        assert!(page.metadata.continue_.is_none());
    }

    #[test]
    fn presence_says_unknown_for_unchecked_targets() {
        let mut presence = SecretPresence::default();
        presence.set("shop", "db", true);
        presence.set("shop", "cache", false);
        presence.insert("ops", "db", TargetPresence::Unknown(ReadGap::Forbidden));
        assert_eq!(presence.exists("shop", "db"), Some(true));
        assert_eq!(presence.exists("shop", "cache"), Some(false));
        assert_eq!(presence.exists("shop", "other"), None);
        assert_eq!(presence.exists("ops", "db"), None);
        assert_eq!(
            presence.unknown().collect::<Vec<_>>(),
            [("ops", "db", &ReadGap::Forbidden)]
        );
    }

    #[test]
    fn a_parse_error_is_worded_without_the_answer() {
        let err = serde_json::from_str::<u32>("\"SENTINEL\"").unwrap_err();
        let gap = ReadGap::of(&kube::Error::SerdeError(err));
        assert_eq!(gap, unreadable_answer());
        assert!(!format!("{gap:?}").contains("SENTINEL"));
    }
}
