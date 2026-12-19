//! One kind's list and watch. Typed, because the classifier needs the objects' status, which the
//! Table watches behind lists do not carry.
//!
//! A kind is current once its list has loaded and a watch has opened. An expired resource version
//! or a dropped stream is routine and keeps the kind current while it recovers, for at most
//! [`TelemetryTiming::relist_recovery`]. A refused list or watch, or an event that cannot be
//! read, is a failure, reported at once and retried with backoff.

use std::hash::{BuildHasher as _, RandomState};
use std::pin::pin;
use std::sync::Arc;
use std::time::{Duration, Instant};

use futures::StreamExt as _;
use k8s_openapi::NamespaceResourceScope;
use k8s_openapi::api::apps::v1::{DaemonSet, Deployment, ReplicaSet, StatefulSet};
use k8s_openapi::api::core::v1::Pod;
use kube::Client;
use kube::api::{Api, ListParams, WatchEvent, WatchParams};
use tokio::sync::{Notify, Semaphore};

use super::objects::{MAX_OBJECTS_PER_KIND, Tracked};
use super::served::Served;
use super::{CheckFailure, FailureCause, KindCheck, RequestGate, Shared, TelemetryTiming};
use crate::api_error::{ApiError, ApiErrorKind};
use crate::cluster::{ClusterError, SafeErrorText, Target, find_auth_error};
use crate::problems::{Classifier, Problem, ReplicaSetIndex, ReplicaSetRead};

/// Objects per page of a list.
pub(super) const PAGE_SIZE: u32 = 500;

/// How long a watch must have run for its end to count as routine when it delivered nothing.
const STABLE_WATCH: Duration = Duration::from_secs(5);

/// Added to the server-side watch timeout before a silent stream counts as dropped.
const WATCH_GRACE: Duration = Duration::from_secs(30);

/// How long an add-on's kind the cluster does not serve waits before discovery is asked again.
const NOT_SERVED_RECHECK: Duration = Duration::from_secs(10 * 60);

/// A delay that doubles up to a maximum, with up to 25% jitter.
#[derive(Debug)]
struct Backoff {
    next: Duration,
    min: Duration,
    max: Duration,
}

impl Backoff {
    fn new(min: Duration, max: Duration) -> Self {
        Self {
            next: min,
            min,
            max: max.max(min),
        }
    }

    fn next(&mut self) -> Duration {
        let base = self.next;
        self.next = (self.next * 2).min(self.max);
        let fraction = (RandomState::new().hash_one(0u8) % 1024) as f64 / 1024.0 * 0.25;
        base + base.mul_f64(fraction)
    }

    fn reset(&mut self) {
        self.next = self.min;
    }
}

/// How an attempt to list a kind ended, when it did not load.
enum ListEnd {
    Expired,
    TooLarge,
    /// Whole objects came where only metadata was asked for.
    WholeObjects,
    Failed(CheckFailure),
}

/// How one watch ended.
enum WatchEnd {
    /// It closed or dropped: open another from the same version.
    Ended {
        healthy: bool,
    },
    /// Its resource version is too old: list again.
    Expired,
    TooLarge,
    /// Whole objects came where only metadata was asked for.
    WholeObjects,
    Failed(CheckFailure),
}

/// What a kind's task needs.
#[derive(Clone)]
pub(super) struct KindFeed {
    pub(super) client: Client,
    pub(super) shared: Arc<Shared>,
    /// Shared by the kinds of a cluster.
    pub(super) limiter: Arc<Semaphore>,
    pub(super) requests: RequestGate,
    pub(super) target: Target,
    pub(super) timing: TelemetryTiming,
}

impl KindFeed {
    /// Lists and watches `K` until the task is stopped.
    pub(super) async fn run<K: Tracked>(self) {
        let max = self.timing.backoff_max;
        let mut backoff = Backoff::new(self.timing.backoff_min, max);
        // While set, the objects held are older than the watch that was lost.
        let mut recover_by: Option<Instant> = None;
        let recovery = self.timing.relist_recovery;
        loop {
            let mut api_version = None;
            if let Some(add_on) = K::ADD_ON {
                let served = self
                    .within_recovery::<K, _>(
                        &mut recover_by,
                        add_on.served(&self.client, &self.requests, self.timing.list_timeout),
                    )
                    .await;
                match served {
                    Served::Yes(version) => api_version = Some(version.to_owned()),
                    Served::Unknown if K::REQUIRE_DISCOVERY => {
                        self.invalidate::<K>(KindCheck::Failed(CheckFailure {
                            cause: FailureCause::Failed,
                            detail: SafeErrorText::reduced("GitOps discovery could not be checked"),
                        }));
                        tokio::time::sleep(backoff.next()).await;
                        continue;
                    }
                    Served::Unknown => {}
                    Served::No | Served::OtherVersion => {
                        let failure = if served == Served::No {
                            not_served()
                        } else {
                            other_version()
                        };
                        self.invalidate::<K>(KindCheck::Failed(failure));
                        tokio::time::sleep(NOT_SERVED_RECHECK).await;
                        continue;
                    }
                }
            }
            if let Some(kind) = K::EXTERNAL_SECRETS {
                api_version = match self
                    .within_recovery::<K, _>(
                        &mut recover_by,
                        self.shared.external_secrets_discovery.discover(
                            &self.client,
                            &self.requests,
                            self.timing.list_timeout,
                        ),
                    )
                    .await
                {
                    Ok(discovery) => {
                        match discovery.as_ref().and_then(|found| found.version_for(kind)) {
                            Some(version) => Some(version.to_owned()),
                            None => {
                                self.invalidate::<K>(KindCheck::Failed(not_served()));
                                tokio::time::sleep(NOT_SERVED_RECHECK).await;
                                continue;
                            }
                        }
                    }
                    Err(()) => {
                        self.invalidate::<K>(KindCheck::Failed(CheckFailure {
                            cause: FailureCause::Failed,
                            detail: SafeErrorText::reduced(
                                "External Secrets discovery could not be checked",
                            ),
                        }));
                        tokio::time::sleep(backoff.next()).await;
                        continue;
                    }
                };
            }
            let api = K::api(self.client.clone(), api_version.as_deref());
            let mut version = match self
                .within_recovery::<K, _>(&mut recover_by, self.list(&api))
                .await
            {
                Ok((items, version)) => {
                    recover_by = None;
                    K::store(&mut self.shared.stores()).replace(items);
                    self.shared.dirty.notify_one();
                    version
                }
                Err(ListEnd::Expired) => {
                    recover_by.get_or_insert_with(|| Instant::now() + recovery);
                    self.within_recovery::<K, _>(
                        &mut recover_by,
                        tokio::time::sleep(backoff.next()),
                    )
                    .await;
                    continue;
                }
                Err(ListEnd::TooLarge) => {
                    self.invalidate::<K>(KindCheck::TooLarge);
                    tokio::time::sleep(max).await;
                    continue;
                }
                // A server that ignores the ask would send them again on every retry.
                Err(ListEnd::WholeObjects) => {
                    self.invalidate::<K>(KindCheck::Failed(whole_objects()));
                    tokio::time::sleep(NOT_SERVED_RECHECK).await;
                    continue;
                }
                Err(ListEnd::Failed(failure)) => {
                    // A kind the cluster does not serve stays so for long: an add-on not installed.
                    let wait = match failure.cause {
                        FailureCause::NotServed if K::ADD_ON.is_some() => NOT_SERVED_RECHECK,
                        FailureCause::NotServed => max,
                        _ => backoff.next(),
                    };
                    self.invalidate::<K>(KindCheck::Failed(failure));
                    tokio::time::sleep(wait).await;
                    continue;
                }
            };
            loop {
                match self.watch(&api, &mut version).await {
                    WatchEnd::Ended { healthy: true } => backoff.reset(),
                    // Opens but delivers nothing: only a fresh list can show the kind is current.
                    WatchEnd::Ended { healthy: false } | WatchEnd::Expired => {
                        recover_by = Some(Instant::now() + recovery);
                        self.within_recovery::<K, _>(
                            &mut recover_by,
                            tokio::time::sleep(backoff.next()),
                        )
                        .await;
                        break;
                    }
                    WatchEnd::TooLarge => {
                        self.invalidate::<K>(KindCheck::TooLarge);
                        tokio::time::sleep(max).await;
                        break;
                    }
                    WatchEnd::WholeObjects => {
                        self.invalidate::<K>(KindCheck::Failed(whole_objects()));
                        tokio::time::sleep(NOT_SERVED_RECHECK).await;
                        break;
                    }
                    WatchEnd::Failed(failure) => {
                        self.invalidate::<K>(KindCheck::Failed(failure));
                        tokio::time::sleep(backoff.next()).await;
                        break;
                    }
                }
            }
        }
    }

    /// The namespace column requires an open watch to certify the list.
    async fn run_namespaced<K>(&self, namespace: &str)
    where
        K: Tracked<Scope = NamespaceResourceScope>,
    {
        let api = Api::<K>::namespaced(self.client.clone(), namespace);
        let mut backoff = Backoff::new(self.timing.backoff_min, self.timing.backoff_max);
        loop {
            let Ok((items, mut version)) = self.list(&api).await else {
                tokio::time::sleep(backoff.next()).await;
                continue;
            };
            K::store(&mut self.shared.stores()).replace(items);
            loop {
                let end = self.watch(&api, &mut version).await;
                if matches!(end, WatchEnd::Ended { healthy: true }) {
                    K::store(&mut self.shared.stores()).check = KindCheck::Starting;
                    self.shared.dirty.notify_one();
                    backoff.reset();
                    continue;
                }
                self.invalidate::<K>(KindCheck::Starting);
                tokio::time::sleep(backoff.next()).await;
                break;
            }
        }
    }

    fn invalidate<K: Tracked>(&self, check: KindCheck) {
        K::store(&mut self.shared.stores()).invalidate(check);
        self.shared.dirty.notify_one();
    }

    /// One absolute budget across backoff, discovery and listing. Keep the operation
    /// running after invalidation so the next successful watch can restore coverage.
    async fn within_recovery<K: Tracked, T>(
        &self,
        recover_by: &mut Option<Instant>,
        operation: impl Future<Output = T>,
    ) -> T {
        let Some(deadline) = *recover_by else {
            return operation.await;
        };
        // A more specific failure already invalidated these objects. Do not
        // overwrite it with an old recovery timeout, even on repeated 410s.
        if matches!(
            K::store(&mut self.shared.stores()).check,
            KindCheck::Failed(_) | KindCheck::TooLarge
        ) {
            *recover_by = None;
            return operation.await;
        }
        let mut operation = pin!(operation);
        tokio::select! {
            biased;
            () = tokio::time::sleep_until(deadline.into()) => {
                *recover_by = None;
                self.invalidate::<K>(KindCheck::Failed(CheckFailure {
                    cause: FailureCause::Failed,
                    detail: SafeErrorText::reduced("could not catch up with the cluster"),
                }));
                operation.await
            }
            result = &mut operation => result,
        }
    }

    /// Every object of `K`, trimmed, and the version to watch from.
    async fn list<K: Tracked>(
        &self,
        api: &Api<K>,
    ) -> Result<(Vec<(K, K::Extra)>, String), ListEnd> {
        let _slot = self.limiter.acquire().await.map_err(|_| {
            ListEnd::Failed(CheckFailure {
                cause: FailureCause::Failed,
                detail: SafeErrorText::reduced("the feed is stopping"),
            })
        })?;
        let mut items = Vec::new();
        let mut params = ListParams::default().limit(PAGE_SIZE);
        if let Some(labels) = K::LABELS {
            params = params.labels(labels);
        }
        loop {
            let listing = self.requests.run(api.list(&params));
            let page = tokio::time::timeout(self.timing.list_timeout, listing)
                .await
                .map_err(|_| ListEnd::Failed(timed_out()))?
                .map_err(|err| self.list_end::<K>(&err))?;
            if page.items.iter().any(Tracked::whole) {
                return Err(ListEnd::WholeObjects);
            }
            for mut item in page.items {
                let extra = item.trim();
                items.push((item, extra));
            }
            if items.len() > MAX_OBJECTS_PER_KIND {
                return Err(ListEnd::TooLarge);
            }
            match page.metadata.continue_.filter(|token| !token.is_empty()) {
                Some(token) => params = params.continue_token(&token),
                None => {
                    let version = page.metadata.resource_version.unwrap_or_default();
                    return Ok((items, version));
                }
            }
        }
    }

    fn list_end<K: Tracked>(&self, err: &kube::Error) -> ListEnd {
        if is_expired(err) {
            ListEnd::Expired
        } else {
            ListEnd::Failed(self.read_failure::<K>(err))
        }
    }

    /// Only discovery can confirm the absence of an External Secrets or GitOps kind.
    fn read_failure<K: Tracked>(&self, err: &kube::Error) -> CheckFailure {
        let mut failure = failure_of(err, &self.target);
        let discovered = K::EXTERNAL_SECRETS.is_some() || K::REQUIRE_DISCOVERY;
        if discovered && failure.cause == FailureCause::NotServed {
            failure.cause = FailureCause::Failed;
        }
        if K::EXTERNAL_SECRETS.is_some() {
            failure.detail = SafeErrorText::reduced(match failure.cause {
                FailureCause::Forbidden => "permission denied",
                FailureCause::LoginFailed => "sign-in failed",
                _ => "the External Secrets resource could not be read",
            });
        }
        failure
    }

    /// One watch from `version`, applying its events and moving `version` along.
    async fn watch<K: Tracked>(&self, api: &Api<K>, version: &mut String) -> WatchEnd {
        // Asks for bookmarks by default, which keep `version` fresh on a quiet kind.
        let mut params = WatchParams::default().timeout(self.timing.watch_timeout_secs);
        if let Some(labels) = K::LABELS {
            params = params.labels(labels);
        }
        // Only the wait for response headers: a healthy watch may then stay quiet for long.
        let opening = self.requests.run(api.watch(&params, version));
        let stream = match tokio::time::timeout(self.timing.list_timeout, opening).await {
            Ok(Ok(stream)) => stream,
            Ok(Err(err)) if is_expired(&err) => return WatchEnd::Expired,
            Ok(Err(err)) => return WatchEnd::Failed(self.read_failure::<K>(&err)),
            Err(_) => return WatchEnd::Failed(timed_out()),
        };
        K::store(&mut self.shared.stores()).check = KindCheck::Current;
        self.shared.dirty.notify_one();

        let silence = Duration::from_secs(u64::from(self.timing.watch_timeout_secs)) + WATCH_GRACE;
        let opened = Instant::now();
        let mut progressed = false;
        let mut stream = pin!(stream);
        loop {
            let event = match tokio::time::timeout(silence, stream.next()).await {
                Ok(Some(Ok(event))) => event,
                Ok(Some(Err(err))) if is_expired(&err) => return WatchEnd::Expired,
                // The server refused, or resuming would meet the same unreadable event.
                Ok(Some(Err(err @ (kube::Error::Api(_) | kube::Error::SerdeError(_))))) => {
                    return WatchEnd::Failed(self.read_failure::<K>(&err));
                }
                // A dropped, closed or silent stream.
                Ok(Some(Err(_)) | None) | Err(_) => {
                    return WatchEnd::Ended {
                        healthy: progressed || opened.elapsed() >= STABLE_WATCH,
                    };
                }
            };
            progressed = true;
            match event {
                WatchEvent::Added(item)
                | WatchEvent::Modified(item)
                | WatchEvent::Deleted(item)
                    if item.whole() =>
                {
                    return WatchEnd::WholeObjects;
                }
                WatchEvent::Added(item) | WatchEvent::Modified(item) => {
                    advance(version, item.meta().resource_version.as_deref());
                    let mut item = item;
                    let extra = item.trim();
                    if !K::store(&mut self.shared.stores()).upsert(item, extra) {
                        return WatchEnd::TooLarge;
                    }
                }
                WatchEvent::Deleted(item) => {
                    advance(version, item.meta().resource_version.as_deref());
                    K::store(&mut self.shared.stores()).remove(&item);
                }
                WatchEvent::Bookmark(bookmark) => {
                    *version = bookmark.metadata.resource_version;
                    continue;
                }
                WatchEvent::Error(status) if status.code == 410 => return WatchEnd::Expired,
                WatchEvent::Error(status) => {
                    let err = kube::Error::Api(status);
                    return WatchEnd::Failed(self.read_failure::<K>(&err));
                }
            }
            self.shared.dirty.notify_one();
        }
    }
}

/// Typed watches and trimmed stores for one namespace's Problems column.
pub(crate) struct NamespaceProblemLane(KindFeed);

impl NamespaceProblemLane {
    pub(crate) fn new(
        client: Client,
        target: Target,
        requests: RequestGate,
        limiter: Arc<Semaphore>,
        timing: TelemetryTiming,
    ) -> Self {
        Self(KindFeed {
            client,
            shared: Arc::new(Shared::new(Default::default())),
            limiter,
            requests,
            target,
            timing,
        })
    }

    pub(crate) async fn run(&self, namespace: &str, changed: &Notify) {
        let feed = &self.0;
        tokio::join!(
            feed.run_namespaced::<Pod>(namespace),
            feed.run_namespaced::<ReplicaSet>(namespace),
            feed.run_namespaced::<Deployment>(namespace),
            feed.run_namespaced::<StatefulSet>(namespace),
            feed.run_namespaced::<DaemonSet>(namespace),
            async {
                loop {
                    feed.shared.dirty.notified().await;
                    changed.notify_one();
                }
            },
        );
    }

    /// Appends the problems of every kind that can be relied on, so a hold-down keeps running
    /// while another kind reconnects. Returns whether all of them could be checked, which is what
    /// certifies the namespace's count.
    pub(crate) fn classify(&self, classifier: &Classifier, problems: &mut Vec<Problem>) -> bool {
        let stores = self.0.shared.stores();
        let read = stores
            .replica_sets
            .current()
            .map_or(ReplicaSetRead::Failed, ReplicaSetRead::Complete);
        let replica_sets = ReplicaSetIndex::from_read(read);
        let pods = stores.pods.current();
        let deployments = stores.deployments.current();
        let stateful_sets = stores.stateful_sets.current();
        let daemon_sets = stores.daemon_sets.current();
        if let Some(pods) = pods {
            problems.extend(classifier.pods_with_replica_sets(pods, &replica_sets));
        }
        problems.extend(
            deployments
                .into_iter()
                .flatten()
                .filter_map(|d| classifier.deployment(d)),
        );
        problems.extend(
            stateful_sets
                .into_iter()
                .flatten()
                .filter_map(|s| classifier.stateful_set(s)),
        );
        problems.extend(
            daemon_sets
                .into_iter()
                .flatten()
                .filter_map(|d| classifier.daemon_set(d)),
        );
        pods.is_some() && deployments.is_some() && stateful_sets.is_some() && daemon_sets.is_some()
    }
}

fn advance(version: &mut String, next: Option<&str>) {
    if let Some(next) = next {
        next.clone_into(version);
    }
}

fn is_expired(err: &kube::Error) -> bool {
    ApiError::from_kube(err).is_some_and(|api| api.kind() == ApiErrorKind::Gone)
}

/// An add-on's kind that discovery says the cluster does not serve.
fn not_served() -> CheckFailure {
    CheckFailure {
        cause: FailureCause::NotServed,
        detail: SafeErrorText::reduced("the cluster does not serve it"),
    }
}

/// An add-on's kind that the cluster serves only at versions the feed does not read. Its objects
/// exist unseen, so unlike [`not_served`] this does not count as none.
fn other_version() -> CheckFailure {
    CheckFailure {
        cause: FailureCause::Failed,
        detail: SafeErrorText::reduced(
            "the cluster serves it only at an API version not read here",
        ),
    }
}

fn whole_objects() -> CheckFailure {
    CheckFailure {
        cause: FailureCause::Failed,
        detail: SafeErrorText::reduced(
            "the cluster sent whole objects where only metadata was asked for",
        ),
    }
}

pub(super) fn timed_out() -> CheckFailure {
    CheckFailure {
        cause: FailureCause::Failed,
        detail: SafeErrorText::reduced("timed out reading the cluster"),
    }
}

pub(super) fn failure_of(err: &kube::Error, target: &Target) -> CheckFailure {
    let cause = match ApiError::from_kube(err).map(|api| api.kind()) {
        Some(ApiErrorKind::Unauthorized) => FailureCause::LoginFailed,
        Some(ApiErrorKind::Forbidden) => FailureCause::Forbidden,
        Some(ApiErrorKind::NotFound) => FailureCause::NotServed,
        // A refresh that fails reaches here wrapped in the client's service error.
        _ if find_auth_error(err).is_some() => FailureCause::LoginFailed,
        _ => FailureCause::Failed,
    };
    CheckFailure {
        cause,
        detail: ClusterError::kube_ref(err).for_target(target).summary(),
    }
}

#[cfg(test)]
#[path = "namespace_problem_lane_tests.rs"]
mod namespace_problem_lane_tests;

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test(start_paused = true)]
    #[expect(clippy::disallowed_methods, reason = "in-process transport")]
    async fn absent_gitops_crds_only_request_discovery() {
        use crate::problems::gitops::{ArgoApplication, FluxHelmRelease, FluxKustomization};
        let paths = Arc::new(std::sync::Mutex::new(Vec::new()));
        let seen = Arc::clone(&paths);
        let service = tower::service_fn(move |request: http::Request<kube::client::Body>| {
            seen.lock().unwrap().push(request.uri().path().to_owned());
            async {
                // The Argo group exists but only serves Workflows. Both Flux groups are absent.
                let body = serde_json::json!({"items": [{
                    "metadata": {"name": "argoproj.io"},
                    "versions": [{"version": "v1alpha1", "resources": [{"resource": "workflows"}]}]
                }]});
                Ok::<_, std::convert::Infallible>(http::Response::new(kube::client::Body::from(
                    body.to_string().into_bytes(),
                )))
            }
        });
        let shared = Arc::new(Shared::new(Default::default()));
        let feed = KindFeed {
            client: Client::new(service, "demo"),
            shared: Arc::clone(&shared),
            limiter: Arc::new(Semaphore::new(1)),
            requests: RequestGate::default(),
            target: Target::default(),
            timing: TelemetryTiming::default(),
        };
        let tasks = [
            tokio::spawn(feed.clone().run::<ArgoApplication>()),
            tokio::spawn(feed.clone().run::<FluxKustomization>()),
            tokio::spawn(feed.run::<FluxHelmRelease>()),
        ];
        tokio::time::sleep(Duration::from_secs(1)).await;
        for task in tasks {
            task.abort();
        }
        assert_eq!(*paths.lock().unwrap(), ["/apis"; 3]);
        let stores = shared.stores();
        for check in [
            &stores.argo_applications.check,
            &stores.flux_kustomizations.check,
            &stores.flux_helm_releases.check,
        ] {
            assert_eq!(check, &KindCheck::Failed(not_served()));
        }
    }

    /// The requests of one GitOps kind's feed and how it ended up, on a server that answers
    /// `answers` by path, 404 to the rest, and leaves watches open.
    #[expect(clippy::disallowed_methods, reason = "in-process transport")]
    async fn gitops_feed<K: Tracked>(
        answers: Vec<(&'static str, serde_json::Value)>,
    ) -> (Vec<String>, Arc<Shared>) {
        use hyper::body::{Bytes, Frame};
        let paths = Arc::new(std::sync::Mutex::new(Vec::new()));
        let seen = Arc::clone(&paths);
        let service = tower::service_fn(move |request: http::Request<kube::client::Body>| {
            let path = request.uri().path().to_owned();
            let watch = request.uri().query().is_some_and(|q| q.contains("watch"));
            let body = answers
                .iter()
                .find(|(at, _)| *at == path)
                .map(|(_, body)| body.to_string());
            seen.lock().unwrap().push(path);
            async move {
                let (code, body) = match body {
                    Some(body) => (200, body),
                    None => (404, r#"{"kind":"Status","code":404}"#.to_owned()),
                };
                let frame = (!watch)
                    .then(|| Ok::<_, std::convert::Infallible>(Frame::data(Bytes::from(body))));
                let stream = futures::stream::iter(frame)
                    .chain(futures::stream::pending())
                    .take(if watch { usize::MAX } else { 1 });
                Ok::<_, std::convert::Infallible>(
                    http::Response::builder()
                        .status(code)
                        .body(http_body_util::StreamBody::new(stream))
                        .unwrap(),
                )
            }
        });
        let shared = Arc::new(Shared::new(Default::default()));
        let feed = KindFeed {
            client: Client::new(service, "demo"),
            shared: Arc::clone(&shared),
            limiter: Arc::new(Semaphore::new(1)),
            requests: RequestGate::default(),
            target: Target::default(),
            timing: TelemetryTiming::default(),
        };
        let task = tokio::spawn(feed.run::<K>());
        tokio::time::sleep(Duration::from_millis(100)).await;
        task.abort();
        let paths = paths.lock().unwrap().clone();
        (paths, shared)
    }

    const HELM_V2BETA2: &str = "/apis/helm.toolkit.fluxcd.io/v2beta2/helmreleases";
    const KUSTOMIZE_V1BETA2: &str = "/apis/kustomize.toolkit.fluxcd.io/v1beta2/kustomizations";

    fn failing(kind: &str, api_version: &str) -> serde_json::Value {
        serde_json::json!({
            "kind": format!("{kind}List"), "apiVersion": api_version,
            "metadata": {"resourceVersion": "1"},
            "items": [{
                "apiVersion": api_version, "kind": kind,
                "metadata": {"namespace": "ops", "name": "shop", "uid": "one"},
                "status": {"conditions": [{"type": "Ready", "status": "False",
                                           "message": "upgrade failed"}]}
            }]
        })
    }

    fn aggregated(group: &str, versions: &[&str], resource: &str) -> serde_json::Value {
        let versions: Vec<_> = versions
            .iter()
            .map(|version| {
                serde_json::json!({"version": version, "freshness": "Current",
                                   "resources": [{"resource": resource}]})
            })
            .collect();
        serde_json::json!({"items": [{"metadata": {"name": group}, "versions": versions}]})
    }

    /// The problems a feed's GitOps objects raise.
    fn gitops_problems<'a>(
        items: impl IntoIterator<Item = &'a crate::problems::gitops::Object>,
    ) -> usize {
        let classifier = Classifier::new("demo", jiff::Timestamp::now());
        let mut problems = Vec::new();
        for item in items {
            classifier.gitops(item, &mut problems);
        }
        problems.len()
    }

    #[tokio::test(start_paused = true)]
    async fn gitops_older_flux_versions_are_read_where_they_are_served() {
        use crate::problems::gitops::{FluxHelmRelease, FluxKustomization};
        let (paths, shared) = gitops_feed::<FluxHelmRelease>(vec![
            (
                "/apis",
                aggregated("helm.toolkit.fluxcd.io", &["v2beta2"], "helmreleases"),
            ),
            (
                HELM_V2BETA2,
                failing("HelmRelease", "helm.toolkit.fluxcd.io/v2beta2"),
            ),
        ])
        .await;
        assert_eq!(paths, ["/apis", HELM_V2BETA2, HELM_V2BETA2]);
        {
            let stores = shared.stores();
            let items = stores.flux_helm_releases.current().expect("it was read");
            assert_eq!(gitops_problems(items.iter().map(|item| &item.0)), 1);
        }

        let (paths, shared) = gitops_feed::<FluxKustomization>(vec![
            (
                "/apis",
                aggregated(
                    "kustomize.toolkit.fluxcd.io",
                    &["v1beta2", "v1beta1"],
                    "kustomizations",
                ),
            ),
            (
                KUSTOMIZE_V1BETA2,
                failing("Kustomization", "kustomize.toolkit.fluxcd.io/v1beta2"),
            ),
        ])
        .await;
        assert_eq!(paths, ["/apis", KUSTOMIZE_V1BETA2, KUSTOMIZE_V1BETA2]);
        let stores = shared.stores();
        let items = stores.flux_kustomizations.current().expect("it was read");
        assert_eq!(gitops_problems(items.iter().map(|item| &item.0)), 1);
    }

    // One group request, as before: it names the versions served.
    #[tokio::test(start_paused = true)]
    async fn gitops_older_flux_versions_are_found_without_aggregated_discovery() {
        use crate::problems::gitops::FluxHelmRelease;
        const GROUP: &str = "/apis/helm.toolkit.fluxcd.io";
        let group = |version: &str| {
            let version = serde_json::json!({
                "groupVersion": format!("helm.toolkit.fluxcd.io/{version}"), "version": version});
            serde_json::json!({"kind": "APIGroup", "apiVersion": "v1",
                               "name": "helm.toolkit.fluxcd.io",
                               "versions": [version], "preferredVersion": version})
        };
        let (paths, shared) = gitops_feed::<FluxHelmRelease>(vec![
            (GROUP, group("v2beta2")),
            (
                HELM_V2BETA2,
                failing("HelmRelease", "helm.toolkit.fluxcd.io/v2beta2"),
            ),
        ])
        .await;
        assert_eq!(paths, ["/apis", GROUP, HELM_V2BETA2, HELM_V2BETA2]);
        assert!(shared.stores().flux_helm_releases.current().is_some());

        let (paths, shared) = gitops_feed::<FluxHelmRelease>(vec![(GROUP, group("v3"))]).await;
        assert_eq!(paths, ["/apis", GROUP]);
        assert_unknown(&shared.stores().flux_helm_releases.check);

        let (paths, shared) = gitops_feed::<FluxHelmRelease>(vec![]).await;
        assert_eq!(paths, ["/apis", GROUP]);
        assert_eq!(
            shared.stores().flux_helm_releases.check,
            KindCheck::Failed(not_served())
        );
    }

    /// Failed for another reason than absence, which would count as a known zero.
    fn assert_unknown(check: &KindCheck) {
        assert!(
            matches!(check, KindCheck::Failed(failure) if failure.cause == FailureCause::Failed),
            "{check:?}"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn gitops_kinds_served_only_at_an_unread_version_are_unknown() {
        use crate::problems::gitops::{ArgoApplication, FluxHelmRelease};
        let (paths, shared) = gitops_feed::<FluxHelmRelease>(vec![(
            "/apis",
            aggregated("helm.toolkit.fluxcd.io", &["v3"], "helmreleases"),
        )])
        .await;
        assert_eq!(paths, ["/apis"]);
        assert_unknown(&shared.stores().flux_helm_releases.check);

        let (paths, shared) = gitops_feed::<ArgoApplication>(vec![(
            "/apis",
            aggregated("argoproj.io", &["v1"], "applications"),
        )])
        .await;
        assert_eq!(paths, ["/apis"]);
        assert_unknown(&shared.stores().argo_applications.check);
    }

    // The version may have been dropped since discovery named it.
    #[tokio::test(start_paused = true)]
    async fn gitops_absence_is_only_confirmed_by_discovery() {
        use crate::problems::gitops::FluxHelmRelease;
        let (paths, shared) = gitops_feed::<FluxHelmRelease>(vec![(
            "/apis",
            aggregated("helm.toolkit.fluxcd.io", &["v2"], "helmreleases"),
        )])
        .await;
        assert_eq!(
            paths[..2],
            ["/apis", "/apis/helm.toolkit.fluxcd.io/v2/helmreleases"]
        );
        assert_unknown(&shared.stores().flux_helm_releases.check);
    }

    fn api_error(code: u16) -> kube::Error {
        kube::Error::Api(Box::new(kube::core::Status {
            code,
            ..Default::default()
        }))
    }

    #[test]
    fn backoff_doubles_to_its_maximum_with_bounded_jitter_and_resets() {
        let (min, max) = (Duration::from_secs(1), Duration::from_secs(4));
        let mut backoff = Backoff::new(min, max);
        for base in [1.0, 2.0, 4.0, 4.0] {
            let delay = backoff.next().as_secs_f64();
            assert!((base..=base * 1.25).contains(&delay), "{delay} from {base}");
        }
        backoff.reset();
        assert!(backoff.next() <= min.mul_f64(1.25));
    }

    #[test]
    fn failures_keep_their_cause() {
        let target = Target::default();
        for (code, cause) in [
            (401, FailureCause::LoginFailed),
            (403, FailureCause::Forbidden),
            (404, FailureCause::NotServed),
            (500, FailureCause::Failed),
        ] {
            assert_eq!(failure_of(&api_error(code), &target).cause, cause);
        }
    }

    #[test]
    fn a_credential_failure_wrapped_by_the_client_is_a_login_failure() {
        let auth = crate::auth_plugin::not_allowed();
        let wrapped = kube::Error::Service(Box::new(kube::Error::Auth(auth)));
        assert_eq!(
            failure_of(&wrapped, &Target::default()).cause,
            FailureCause::LoginFailed
        );
    }

    #[test]
    fn only_a_gone_status_is_expired() {
        assert!(is_expired(&api_error(410)));
        assert!(!is_expired(&api_error(404)));
    }
}
