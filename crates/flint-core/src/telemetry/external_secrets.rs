//! The watched External Secrets objects and their metadata-only target checks.

use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;
use std::time::Duration;

use futures::{StreamExt as _, stream};
use jiff::Timestamp;
use k8s_openapi::apimachinery::pkg::apis::meta::v1::ObjectMeta;
use kube::{Client, Resource, api::Api};
use serde::{Deserialize, Deserializer};
use serde_json::Value;
use tokio::time::Instant;

use super::objects::{KindStore, Stores, Tracked};
use super::{FailureCause, KindCheck, RequestGate, Shared};
use crate::external_secrets::{
    self as eso, ClusterExternalSecret, EsKind, ExternalSecret, Inventory, KindRead, ReadGap,
    SecretStore, TargetPresence, health::needs_target_check,
};

macro_rules! watched {
    ($name:ident, $model:ty, $kind:ident, $store:ident, $parse:expr) => {
        #[derive(Clone, Debug)]
        pub(super) struct $name {
            metadata: ObjectMeta,
            model: Option<$model>,
        }

        impl<'de> Deserialize<'de> for $name {
            fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
                let object = Value::deserialize(deserializer)?;
                let model = $parse(&object);
                let metadata = ObjectMeta {
                    name: object
                        .pointer("/metadata/name")
                        .and_then(Value::as_str)
                        .map(str::to_owned),
                    namespace: object
                        .pointer("/metadata/namespace")
                        .and_then(Value::as_str)
                        .map(str::to_owned),
                    uid: object
                        .pointer("/metadata/uid")
                        .and_then(Value::as_str)
                        .map(str::to_owned),
                    resource_version: object
                        .pointer("/metadata/resourceVersion")
                        .and_then(Value::as_str)
                        .map(str::to_owned),
                    ..ObjectMeta::default()
                };
                Ok(Self { metadata, model })
            }
        }

        impl Resource for $name {
            type DynamicType = String;
            type Scope = kube::core::DynamicResourceScope;

            fn group(_: &String) -> Cow<'_, str> {
                eso::GROUP.into()
            }
            fn version(version: &String) -> Cow<'_, str> {
                version.as_str().into()
            }
            fn kind(_: &String) -> Cow<'_, str> {
                EsKind::$kind.kind().into()
            }
            fn plural(_: &String) -> Cow<'_, str> {
                EsKind::$kind.plural().into()
            }
            fn meta(&self) -> &ObjectMeta {
                &self.metadata
            }
            fn meta_mut(&mut self) -> &mut ObjectMeta {
                &mut self.metadata
            }
        }

        impl Tracked for $name {
            type Extra = ();
            type Totals = ();
            type TallySlot = ();

            const EXTERNAL_SECRETS: Option<EsKind> = Some(EsKind::$kind);

            fn api(client: Client, version: Option<&str>) -> Api<Self> {
                Api::all_with(client, &version.expect("a discovered version").to_owned())
            }

            fn store(stores: &mut Stores) -> &mut KindStore<Self> {
                &mut stores.$store
            }

            // Deserialization already dropped everything the classifier does not use.
            fn trim(&mut self) {}
        }
    };
}

watched!(
    WatchedExternalSecret,
    ExternalSecret,
    ExternalSecret,
    external_secrets,
    ExternalSecret::from_object
);
watched!(
    WatchedClusterExternalSecret,
    ClusterExternalSecret,
    ClusterExternalSecret,
    cluster_external_secrets,
    ClusterExternalSecret::from_object
);
watched!(
    WatchedSecretStore,
    SecretStore,
    SecretStore,
    secret_stores,
    |obj| SecretStore::from_object(obj, false)
);
watched!(
    WatchedClusterSecretStore,
    SecretStore,
    ClusterSecretStore,
    cluster_secret_stores,
    |obj| SecretStore::from_object(obj, true)
);

fn kind_read<K: Tracked, T: Clone>(
    store: &KindStore<K>,
    model: impl Fn(&K) -> Option<&T>,
) -> KindRead<T> {
    match &store.check {
        KindCheck::Current => KindRead::Listed(
            store
                .current()
                .unwrap_or_default()
                .iter()
                .filter_map(model)
                .cloned()
                .collect(),
        ),
        KindCheck::Failed(failure) if failure.cause == FailureCause::NotServed => {
            KindRead::NotServed
        }
        KindCheck::Failed(failure) if failure.cause == FailureCause::Forbidden => {
            KindRead::Unreadable(ReadGap::Forbidden)
        }
        KindCheck::Failed(failure) => KindRead::Unreadable(ReadGap::Failed(failure.detail.clone())),
        _ => KindRead::Unreadable(ReadGap::Failed(crate::SafeErrorText::reduced(
            "the kind has not been checked",
        ))),
    }
}

impl Stores {
    pub(super) fn external_secrets_inventory(&self, now: Timestamp) -> (Inventory, bool) {
        let mut inventory = Inventory {
            external_secrets: kind_read(&self.external_secrets, |item| item.model.as_ref()),
            cluster_external_secrets: kind_read(&self.cluster_external_secrets, |item| {
                item.model.as_ref()
            }),
            secret_stores: kind_read(&self.secret_stores, |item| item.model.as_ref()),
            cluster_secret_stores: kind_read(&self.cluster_secret_stores, |item| {
                item.model.as_ref()
            }),
            ..Inventory::default()
        };
        let mut unchecked = false;
        for es in inventory.external_secrets.items() {
            if !needs_target_check(es, now) {
                continue;
            }
            match self.secret_targets.get(&es.namespace, &es.target) {
                Some(presence) => {
                    unchecked |= matches!(presence, TargetPresence::Unknown(_));
                    inventory
                        .secrets
                        .insert(&es.namespace, &es.target, presence.clone());
                }
                None => unchecked = true,
            }
        }
        (inventory, unchecked)
    }
}

type TargetName = (String, String);

#[derive(Debug, Default)]
pub(super) struct TargetChecks {
    results: BTreeMap<TargetName, (Instant, TargetPresence)>,
    cursor: Option<TargetName>,
}

const TARGET_BATCH: usize = 24;
const TARGET_CONCURRENCY: usize = 4;
const BATCH_GAP: Duration = Duration::from_secs(5);
const TARGET_MIN_INTERVAL: Duration = Duration::from_secs(5 * 60);

impl TargetChecks {
    fn get(&self, namespace: &str, name: &str) -> Option<&TargetPresence> {
        self.results
            .get(&(namespace.to_owned(), name.to_owned()))
            .map(|(_, presence)| presence)
    }

    fn next(&mut self, candidates: BTreeSet<TargetName>, now: Instant) -> Vec<TargetName> {
        self.results.retain(|key, (at, _)| {
            candidates.contains(key) || now.duration_since(*at) < TARGET_MIN_INTERVAL
        });
        let split = self
            .cursor
            .as_ref()
            .map_or(0, |cursor| candidates.range(..=cursor).count());
        let mut candidates: Vec<_> = candidates.into_iter().collect();
        candidates.rotate_left(split);
        let batch: Vec<_> = candidates
            .into_iter()
            .filter(|key| {
                self.results
                    .get(key)
                    .is_none_or(|(at, _)| now.duration_since(*at) >= TARGET_MIN_INTERVAL)
            })
            .take(TARGET_BATCH)
            .collect();
        if let Some(last) = batch.last() {
            self.cursor = Some(last.clone());
        }
        batch
    }
}

/// Checks only eligible targets, once per distinct namespace/name. A cluster starts at most
/// 24 checks per batch, with four in flight and five seconds between batches. A cached target
/// waits at least five minutes between checks. Round-robin ordering gives a large inventory
/// time to finish without making every watch event fan out into Secret requests.
pub(super) async fn check_targets(
    client: Client,
    requests: RequestGate,
    shared: Arc<Shared>,
    deadline: Duration,
) {
    loop {
        let batch = {
            let mut stores = shared.stores();
            let now = Timestamp::now();
            let candidates = stores
                .external_secrets
                .current()
                .into_iter()
                .flatten()
                .filter_map(|item| item.model.as_ref())
                .filter(|es| needs_target_check(es, now))
                .map(|es| (es.namespace.clone(), es.target.clone()))
                .collect();
            stores.secret_targets.next(candidates, Instant::now())
        };
        let mut checks = stream::iter(batch)
            .map(|(namespace, name)| {
                let client = &client;
                let requests = &requests;
                let shared = &shared;
                async move {
                    if shared.stores().external_secrets.check != KindCheck::Current {
                        return None;
                    }
                    let presence = tokio::time::timeout(
                        deadline,
                        requests.run(eso::target_presence(client, &namespace, &name, deadline)),
                    )
                    .await
                    .unwrap_or(TargetPresence::Unknown(ReadGap::TimedOut));
                    Some(((namespace, name), presence))
                }
            })
            .buffer_unordered(TARGET_CONCURRENCY);
        while let Some(result) = checks.next().await {
            let Some((key, result)) = result else {
                continue;
            };
            let mut stores = shared.stores();
            if stores.external_secrets.check == KindCheck::Current {
                stores
                    .secret_targets
                    .results
                    .insert(key, (Instant::now(), result));
                shared.dirty.notify_one();
            }
        }
        tokio::time::sleep(BATCH_GAP).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // covers UP-141
    #[test]
    fn up_141_target_batches_rotate_and_never_repeat_early() {
        let all: BTreeSet<_> = (0..2000)
            .map(|i| ("demo".to_owned(), format!("target-{i:04}")))
            .collect();
        let now = Instant::now();
        let mut checks = TargetChecks::default();
        let mut seen = BTreeSet::new();
        while seen.len() < all.len() {
            let batch = checks.next(all.clone(), now);
            assert_eq!(batch.len(), TARGET_BATCH.min(all.len() - seen.len()));
            for target in batch {
                assert!(seen.insert(target.clone()));
                checks.results.insert(target, (now, TargetPresence::Absent));
            }
        }
        assert!(
            checks
                .next(all.clone(), now + TARGET_MIN_INTERVAL - BATCH_GAP)
                .is_empty()
        );
        assert_eq!(
            checks.next(all, now + TARGET_MIN_INTERVAL).len(),
            TARGET_BATCH
        );
    }
    // covers UP-141
    #[tokio::test]
    #[expect(
        clippy::disallowed_methods,
        reason = "the test client uses an in-memory API"
    )]
    async fn up_141_target_poll_requests_only_named_metadata_and_preserves_unchecked() {
        use kube::client::Body;
        use serde_json::json;
        use std::sync::Mutex;

        let requests = Arc::new(Mutex::new(Vec::new()));
        let seen = Arc::clone(&requests);
        let service = tower::service_fn(move |request: http::Request<Body>| {
            let query = request
                .uri()
                .query()
                .unwrap()
                .trim_start_matches('&')
                .to_owned();
            let forbidden = query.contains("forbidden");
            assert_eq!(request.method(), http::Method::GET);
            assert_eq!(request.uri().path(), "/api/v1/namespaces/demo/secrets");
            assert!(
                request.headers()[http::header::ACCEPT]
                    .to_str()
                    .unwrap()
                    .contains("as=PartialObjectMetadataList")
            );
            seen.lock().unwrap().push(query);
            async move {
                let (code, response) = if forbidden {
                    (
                        403,
                        json!({"kind": "Status", "status": "Failure", "reason": "Forbidden",
                        "message": "permission denied", "code": 403}),
                    )
                } else {
                    (200, json!({"items": []}))
                };
                Ok::<_, std::convert::Infallible>(
                    http::Response::builder()
                        .status(code)
                        .body(Body::from(response.to_string().into_bytes()))
                        .unwrap(),
                )
            }
        });
        let client = Client::new(service, "default");
        let shared = Arc::new(Shared::new(crate::problems::ProblemWaits::default()));
        let es = |name: &str, reason: &str| {
            serde_json::from_value(json!({
                "metadata": {"namespace": "demo", "name": name},
                "status": {
                    "refreshTime": "2020-01-01T00:00:00Z",
                    "conditions": [{"type": "Ready", "status": "True", "reason": reason}],
                },
            }))
            .unwrap()
        };
        {
            let mut stores = shared.stores();
            stores.external_secrets.replace(vec![
                (es("missing", "SecretSynced"), ()),
                (es("forbidden", "SecretSynced"), ()),
                (es("deleted", "SecretDeleted"), ()),
            ]);
            stores.external_secrets.check = KindCheck::Current;
        }
        let task = tokio::spawn(check_targets(
            client,
            RequestGate::default(),
            Arc::clone(&shared),
            Duration::from_secs(1),
        ));
        tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                if shared.stores().secret_targets.results.len() == 2 {
                    break;
                }
                shared.dirty.notified().await;
            }
        })
        .await
        .unwrap();
        task.abort();

        let (inventory, unchecked) = shared.stores().external_secrets_inventory(Timestamp::now());
        assert!(unchecked);
        assert_eq!(inventory.secrets.exists("demo", "missing"), Some(false));
        assert_eq!(inventory.secrets.exists("demo", "forbidden"), None);
        assert_eq!(
            inventory.assess(Timestamp::now()).targets_unchecked[0].gap,
            ReadGap::Forbidden
        );
        let mut requests = requests.lock().unwrap().clone();
        requests.sort_unstable();
        assert_eq!(
            requests,
            [
                "fieldSelector=metadata.name%3Dforbidden",
                "fieldSelector=metadata.name%3Dmissing"
            ]
        );
    }
}
