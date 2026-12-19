//! The watched External Secrets objects and their metadata-only target checks.

use std::borrow::Cow;
use std::collections::BTreeMap;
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
                .into_iter()
                .flatten()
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
    /// The inventory to judge, and the ExternalSecrets whose target could not be verified this
    /// pass: unread, unreadable, or last found absent before the resource's latest sync (the
    /// Secret may have been made since). Those are neither missing nor present.
    pub(super) fn external_secrets_inventory(
        &self,
        now: Timestamp,
    ) -> (Inventory, Vec<eso::Subject>) {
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
        let mut unverified = Vec::new();
        // ExternalSecrets may share a target: an absence is only published when it is fresh for
        // every one of them, so a newer sync cannot be judged by an answer older than itself.
        let mut by_target: BTreeMap<TargetName, Vec<&ExternalSecret>> = BTreeMap::new();
        for es in inventory.external_secrets.items() {
            if needs_target_check(es, now) {
                by_target
                    .entry((es.namespace.clone(), es.target.clone()))
                    .or_default()
                    .push(es);
            }
        }
        for ((namespace, target), group) in by_target {
            match self.secret_targets.get(&namespace, &target) {
                Some((read_at, presence))
                    if group.iter().all(|es| fresh_for(es, read_at, presence)) =>
                {
                    if matches!(presence, TargetPresence::Unknown(_)) {
                        unverified.extend(group.iter().map(|es| subject_of(es)));
                    }
                    inventory
                        .secrets
                        .insert(&namespace, &target, presence.clone());
                }
                _ => unverified.extend(group.iter().map(|es| subject_of(es))),
            }
        }
        (inventory, unverified)
    }
}

/// Whether a cached answer may be judged against `es`: an absence read before its latest sync
/// says nothing about the Secret that sync may have made.
fn fresh_for(es: &ExternalSecret, read_at: Timestamp, presence: &TargetPresence) -> bool {
    !matches!(presence, TargetPresence::Absent)
        || es.refresh_time.is_none_or(|synced| read_at >= synced)
}

pub(super) fn subject_of(es: &ExternalSecret) -> eso::Subject {
    eso::Subject {
        kind: EsKind::ExternalSecret,
        namespace: Some(es.namespace.clone()),
        name: es.name.clone(),
        uid: es.uid.clone(),
    }
}

type TargetName = (String, String);

#[derive(Debug, Default)]
pub(super) struct TargetChecks {
    results: TargetResults,
    cursor: Option<TargetName>,
}

/// When an answer came (monotonic, for pacing; wall clock, to compare with a sync), and the answer.
type TargetAnswer = (Instant, Timestamp, TargetPresence);

/// The answers held. A snapshot shares them: the first change after it copies the map, which
/// happens at most once per pass and only as answers come, not on watch updates. The names are
/// shared even then.
#[derive(Clone, Debug, Default)]
struct TargetResults(Arc<BTreeMap<Arc<TargetName>, TargetAnswer>>);

impl TargetResults {
    fn get(&self, target: &TargetName) -> Option<&TargetAnswer> {
        self.0.get(target)
    }

    fn insert(&mut self, target: TargetName, answer: TargetAnswer) {
        Arc::make_mut(&mut self.0).insert(Arc::new(target), answer);
    }

    fn retain(&mut self, keep: impl Fn(&TargetName, &TargetAnswer) -> bool) {
        if !self.0.iter().all(|(target, answer)| keep(target, answer)) {
            Arc::make_mut(&mut self.0).retain(|target, answer| keep(target, answer));
        }
    }

    #[cfg(test)]
    fn len(&self) -> usize {
        self.0.len()
    }
}

const TARGET_BATCH: usize = 24;
const TARGET_CONCURRENCY: usize = 4;
const BATCH_GAP: Duration = Duration::from_secs(5);
/// 24 targets per 5 seconds is at most 4.8 requests a second, so 2,000 targets take about seven
/// minutes a pass. A target is read again after fifteen minutes, so a pass never finds every
/// target due again before it ends; a smaller cluster reads each target once per interval.
const TARGET_MIN_INTERVAL: Duration = Duration::from_secs(15 * 60);

impl TargetChecks {
    /// The answers as they are now, sharing them.
    pub(super) fn snapshot(&self) -> Self {
        Self {
            results: self.results.clone(),
            cursor: None,
        }
    }

    fn get(&self, namespace: &str, name: &str) -> Option<(Timestamp, &TargetPresence)> {
        self.results
            .get(&(namespace.to_owned(), name.to_owned()))
            .map(|(_, read_at, presence)| (*read_at, presence))
    }

    /// The next targets to read: those never read, those last read over [`TARGET_MIN_INTERVAL`]
    /// ago, and those found absent before the resource's latest sync (`candidates` maps each
    /// target to that sync).
    fn next(
        &mut self,
        candidates: BTreeMap<TargetName, Option<Timestamp>>,
        now: Instant,
    ) -> Vec<TargetName> {
        self.results.retain(|key, (at, _, _)| {
            candidates.contains_key(key) || now.duration_since(*at) < TARGET_MIN_INTERVAL
        });
        let split = self
            .cursor
            .as_ref()
            .map_or(0, |cursor| candidates.range(..=cursor).count());
        let mut candidates: Vec<_> = candidates.into_iter().collect();
        candidates.rotate_left(split);
        let batch: Vec<_> = candidates
            .into_iter()
            .filter(|(key, synced)| {
                self.results.get(key).is_none_or(|(at, read_at, presence)| {
                    now.duration_since(*at) >= TARGET_MIN_INTERVAL
                        || (matches!(presence, TargetPresence::Absent)
                            && synced.is_some_and(|synced| *read_at < synced))
                })
            })
            .map(|(key, _)| key)
            .take(TARGET_BATCH)
            .collect();
        if let Some(last) = batch.last() {
            self.cursor = Some(last.clone());
        }
        batch
    }
}

/// The targets to check, each with the latest sync of any ExternalSecret using it.
fn target_candidates<'a>(
    items: impl Iterator<Item = &'a ExternalSecret>,
    now: Timestamp,
) -> BTreeMap<TargetName, Option<Timestamp>> {
    items
        .filter(|es| needs_target_check(es, now))
        .fold(BTreeMap::new(), |mut latest, es| {
            let synced = latest
                .entry((es.namespace.clone(), es.target.clone()))
                .or_insert(es.refresh_time);
            *synced = (*synced).max(es.refresh_time);
            latest
        })
}

/// Checks only eligible targets, once per distinct namespace/name. A cluster starts at most
/// 24 checks per batch, with four in flight and five seconds between batches. A cached target
/// waits at least fifteen minutes between checks. Round-robin ordering gives a large inventory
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
            let candidates = target_candidates(
                stores
                    .external_secrets
                    .current()
                    .into_iter()
                    .flatten()
                    .filter_map(|item| item.model.as_ref()),
                now,
            );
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
                    .insert(key, (Instant::now(), Timestamp::now(), result));
                shared.dirty.notify_one();
            }
        }
        tokio::time::sleep(BATCH_GAP).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn synced_json(name: &str, target: &str, refresh: &str) -> serde_json::Value {
        serde_json::json!({
            "metadata": {"namespace": "demo", "name": name},
            "spec": {"target": {"name": target}},
            "status": {
                "refreshTime": refresh,
                "conditions": [{"type": "Ready", "status": "True", "reason": "SecretSynced"}],
            },
        })
    }

    fn synced_at(name: &str, target: &str, refresh: &str) -> ExternalSecret {
        ExternalSecret::from_object(&synced_json(name, target, refresh)).unwrap()
    }

    // covers UP-141
    #[test]
    fn up_141_a_shared_target_is_rechecked_against_the_latest_sync_of_any_user() {
        let newer = synced_at("newer", "shared", "2020-01-02T00:00:00Z");
        let older = synced_at("older", "shared", "2020-01-01T00:00:00Z");
        let key = ("demo".to_owned(), "shared".to_owned());
        for items in [[&newer, &older], [&older, &newer]] {
            let candidates = target_candidates(items.into_iter(), Timestamp::now());
            assert_eq!(
                candidates,
                BTreeMap::from([(key.clone(), newer.refresh_time)])
            );
        }
        // An absence read between the two syncs is due again whichever resource comes last.
        let read_at = "2020-01-01T12:00:00Z".parse().unwrap();
        let now = Instant::now();
        let mut checks = TargetChecks::default();
        checks
            .results
            .insert(key.clone(), (now, read_at, TargetPresence::Absent));
        let candidates = target_candidates([&newer, &older].into_iter(), Timestamp::now());
        assert_eq!(checks.next(candidates, now), [key]);
    }

    // covers UP-141
    #[test]
    fn up_141_an_absence_stale_for_one_user_of_a_shared_target_is_published_for_none() {
        let shared = Arc::new(Shared::new(crate::problems::ProblemWaits::default()));
        let key = ("demo".to_owned(), "shared".to_owned());
        {
            let mut stores = shared.stores();
            stores.external_secrets.replace(vec![
                (
                    serde_json::from_value(synced_json("older", "shared", "2020-01-01T00:00:00Z"))
                        .unwrap(),
                    (),
                ),
                (
                    serde_json::from_value(synced_json("newer", "shared", "2020-01-02T00:00:00Z"))
                        .unwrap(),
                    (),
                ),
            ]);
            stores.external_secrets.check = KindCheck::Current;
            stores.secret_targets.results.insert(
                key,
                (
                    Instant::now(),
                    "2020-01-01T12:00:00Z".parse().unwrap(),
                    TargetPresence::Absent,
                ),
            );
        }
        let (inventory, unverified) = shared.stores().external_secrets_inventory(Timestamp::now());
        let mut names: Vec<_> = unverified.iter().map(|s| s.name.as_str()).collect();
        names.sort_unstable();
        assert_eq!(names, ["newer", "older"]);
        assert_eq!(inventory.secrets.exists("demo", "shared"), None);
    }

    #[test]
    fn a_snapshot_keeps_the_answers_of_its_moment() {
        let target = |name: &str| ("demo".to_owned(), name.to_owned());
        let answer = |presence| (Instant::now(), Timestamp::now(), presence);
        let mut stores = Stores::default();
        let results = &mut stores.secret_targets.results;
        results.insert(target("a"), answer(TargetPresence::Absent));
        let snapshot = stores.snapshot();
        let results = &mut stores.secret_targets.results;
        results.insert(target("a"), answer(TargetPresence::Present));
        results.insert(target("b"), answer(TargetPresence::Present));
        let then = &snapshot.secret_targets;
        assert_eq!(then.get("demo", "a").unwrap().1, &TargetPresence::Absent);
        assert!(then.get("demo", "b").is_none());
        let held = &stores.secret_targets;
        assert_eq!(held.get("demo", "a").unwrap().1, &TargetPresence::Present);
        // Dropping what no pass asks for any more leaves the snapshot alone too.
        let later = Instant::now() + TARGET_MIN_INTERVAL;
        stores.secret_targets.next(BTreeMap::new(), later);
        assert_eq!(stores.secret_targets.results.len(), 0);
        assert!(snapshot.secret_targets.get("demo", "a").is_some());
    }

    // covers UP-141
    #[test]
    fn up_141_target_batches_rotate_and_never_repeat_early() {
        let all: BTreeMap<_, Option<Timestamp>> = (0..2000)
            .map(|i| (("demo".to_owned(), format!("target-{i:04}")), None))
            .collect();
        let now = Instant::now();
        let mut checks = TargetChecks::default();
        let mut seen = std::collections::BTreeSet::new();
        while seen.len() < all.len() {
            let batch = checks.next(all.clone(), now);
            assert_eq!(batch.len(), TARGET_BATCH.min(all.len() - seen.len()));
            for target in batch {
                assert!(seen.insert(target.clone()));
                checks
                    .results
                    .insert(target, (now, Timestamp::now(), TargetPresence::Absent));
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
    #[test]
    fn up_141_the_pass_over_a_large_inventory_ends_before_its_targets_are_due_again() {
        let requests_per_second = TARGET_BATCH as f64 / BATCH_GAP.as_secs_f64();
        let pass = Duration::from_secs_f64(2000.0 / requests_per_second);
        assert!(pass < TARGET_MIN_INTERVAL, "{pass:?}");
    }

    // covers UP-141
    #[test]
    fn up_141_an_absence_read_before_the_latest_sync_is_read_again_and_not_judged() {
        let read_at = Timestamp::from_second(1_000).unwrap();
        let synced = Timestamp::from_second(1_100).unwrap();
        let key = ("demo".to_owned(), "target".to_owned());
        let now = Instant::now();
        let mut checks = TargetChecks::default();
        checks
            .results
            .insert(key.clone(), (now, read_at, TargetPresence::Absent));
        let due = |checks: &mut TargetChecks, synced| {
            checks.next(BTreeMap::from([(key.clone(), synced)]), now)
        };
        assert!(due(&mut checks, Some(read_at)).is_empty());
        assert_eq!(
            due(&mut checks, Some(synced)).as_slice(),
            std::slice::from_ref(&key)
        );

        let es = ExternalSecret::from_object(&serde_json::json!({
            "metadata": {"namespace": "demo", "name": "app"},
            "spec": {"target": {"name": "target"}},
            "status": {
                "refreshTime": "1970-01-01T00:18:20Z",
                "conditions": [{"type": "Ready", "status": "True", "reason": "SecretSynced"}],
            },
        }))
        .unwrap();
        assert_eq!(es.refresh_time, Some(synced));
        assert!(!fresh_for(&es, read_at, &TargetPresence::Absent));
        assert!(fresh_for(&es, synced, &TargetPresence::Absent));
        assert!(fresh_for(&es, read_at, &TargetPresence::Present));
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

        let (inventory, unverified) = shared.stores().external_secrets_inventory(Timestamp::now());
        // Only the forbidden one is unverified; the confirmed absence still counts.
        assert_eq!(
            unverified
                .iter()
                .map(|s| s.name.as_str())
                .collect::<Vec<_>>(),
            ["forbidden"]
        );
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
