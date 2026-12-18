//! Discovery for a feed on a kept-watching connection, which has no slot to hold it.
//!
//! It runs inside the feed, on the feed's client, so it ends with the feed. It reuses the token
//! that connection holds and never runs an exec plugin: while the token is due it finds nothing,
//! and every kind stays unchecked. Each round asks only whether the resources problems are read
//! from are served, and what it found is kept as a [`KeptCoverage`] of fixed size.
//!
//! A round sends at most thirteen requests, one at a time, and every feed takes
//! its turns from one [`DiscoveryPace`]. Every request and every publication asks the connection's
//! grant first, so ending the grant stops discovery without waiting for the manager.

use std::sync::Arc;
use std::time::Duration;

use kube::core::discovery::v2::{
    ACCEPT_AGGREGATED_DISCOVERY_V2, APIGroupDiscovery, APIGroupDiscoveryList,
};
use ring::digest::{self, Digest};
use tokio::sync::{Mutex, watch};
use tokio::time::Instant;

use super::RequestGate;
use super::served::{AddOnKind, ExternalSecretsDiscovery, Served, external_secrets_preferred};
use crate::auth_plugin::HeldTokenOnly;
use crate::cluster;
use crate::connection::policy::{CredentialGrant, CredentialLease};
use crate::external_secrets::GROUP as EXTERNAL_SECRETS_GROUP;
use crate::problems::{GitOpsKind, ProblemKind, Scaler};
use crate::read::DISCOVERY_REQUEST_TIMEOUT;

const RETRY_MIN: Duration = Duration::from_secs(1);
const RETRY_MAX: Duration = Duration::from_secs(60);
const REVALIDATE_MIN: Duration = Duration::from_secs(30);
const REVALIDATE_MAX: Duration = Duration::from_secs(300);
/// How long a partial round's answer counts, from when the round started.
const COVERAGE_LIFETIME: Duration = Duration::from_secs(55);
/// The longest one round may take, waiting for its turns included.
const ROUND_TIMEOUT: Duration = Duration::from_secs(25);
/// The shortest time between two discovery requests of any feeds.
const REQUEST_GAP: Duration = Duration::from_millis(50);
/// Two aggregated requests, then one per pinned group and GitOps kind, and up to two for the
/// operator's preferred version on a server without aggregated discovery.
#[cfg(test)]
const MAX_REQUESTS_PER_ROUND: usize = 4 + GROUPS.len() + GITOPS.len();

const PODS: u32 = 1 << 0;
const NODES: u32 = 1 << 1;
const REPLICA_SETS: u32 = 1 << 2;
const DEPLOYMENTS: u32 = 1 << 3;
const STATEFUL_SETS: u32 = 1 << 4;
const DAEMON_SETS: u32 = 1 << 5;
const JOBS: u32 = 1 << 6;
const HPAS: u32 = 1 << 7;
const SCALED_OBJECTS: u32 = 1 << 8;
const NODE_POOLS: u32 = 1 << 9;
const NODE_CLAIMS: u32 = 1 << 10;
// One complete discovery answer vouches for the entire optional group.
const EXTERNAL_SECRETS: u32 = 1 << 11;
const SECRETS: u32 = 1 << 12;
const CONFIG_MAPS: u32 = 1 << 13;
const ARGO_APPLICATIONS: u32 = 1 << 14;
const FLUX_KUSTOMIZATIONS: u32 = 1 << 15;
const FLUX_HELM_RELEASES: u32 = 1 << 16;

/// A group the feed reads, at the version it reads, with the resources problems come from.
///
/// A resource's bit says discovery vouches for it: it is served, or it belongs to an `optional`
/// group, from an add-on, and a complete answer shows it is not served, so it has no objects.
struct Group {
    name: &'static str,
    version: &'static str,
    resources: &'static [(&'static str, u32)],
    optional: bool,
}

impl Group {
    /// Every resource's bit.
    fn all(&self) -> u32 {
        self.resources.iter().fold(0, |all, (_, bit)| all | bit)
    }
}

const GROUPS: [Group; 6] = [
    Group {
        name: "",
        version: "v1",
        resources: &[
            ("pods", PODS),
            ("nodes", NODES),
            ("secrets", SECRETS),
            ("configmaps", CONFIG_MAPS),
        ],
        optional: false,
    },
    Group {
        name: "apps",
        version: "v1",
        resources: &[
            ("replicasets", REPLICA_SETS),
            ("deployments", DEPLOYMENTS),
            ("statefulsets", STATEFUL_SETS),
            ("daemonsets", DAEMON_SETS),
        ],
        optional: false,
    },
    Group {
        name: "batch",
        version: "v1",
        resources: &[("jobs", JOBS)],
        optional: false,
    },
    Group {
        name: "autoscaling",
        version: "v2",
        resources: &[("horizontalpodautoscalers", HPAS)],
        optional: false,
    },
    Group {
        name: "keda.sh",
        version: "v1alpha1",
        resources: &[("scaledobjects", SCALED_OBJECTS)],
        optional: true,
    },
    Group {
        name: "karpenter.sh",
        version: "v1",
        resources: &[("nodepools", NODE_POOLS), ("nodeclaims", NODE_CLAIMS)],
        optional: true,
    },
];

/// The GitOps kinds, each in a group of its own, and read at one of several versions. A kind's
/// bit says it is served at a version the feed reads, or confirmed missing.
const GITOPS: [(AddOnKind, u32); 3] = [
    (
        AddOnKind::gitops(GitOpsKind::ArgoApplication),
        ARGO_APPLICATIONS,
    ),
    (
        AddOnKind::gitops(GitOpsKind::FluxKustomization),
        FLUX_KUSTOMIZATIONS,
    ),
    (
        AddOnKind::gitops(GitOpsKind::FluxHelmRelease),
        FLUX_HELM_RELEASES,
    ),
];

/// The resources `kind` is read from. A pod's owner is read through its ReplicaSet.
const fn needs(kind: ProblemKind) -> u32 {
    match kind {
        ProblemKind::CrashLoop
        | ProblemKind::OomKilled
        | ProblemKind::ImagePull
        | ProblemKind::PodPending => PODS | REPLICA_SETS,
        ProblemKind::NodeNotReady => NODES,
        ProblemKind::JobFailed => JOBS,
        ProblemKind::WorkloadShort => DEPLOYMENTS | STATEFUL_SETS | DAEMON_SETS,
        ProblemKind::Scaling(Scaler::Hpa, _) => HPAS,
        // A ScaledObject's own conditions, and its HPA's.
        ProblemKind::Scaling(Scaler::Keda, _) => SCALED_OBJECTS | HPAS,
        ProblemKind::Scaling(Scaler::NodePool, _) => NODE_POOLS,
        ProblemKind::Scaling(Scaler::NodeClaim, _) => NODE_CLAIMS,
        ProblemKind::ExternalSecrets(..) => EXTERNAL_SECRETS,
        ProblemKind::GitOps(GitOpsKind::ArgoApplication, _) => ARGO_APPLICATIONS,
        ProblemKind::GitOps(GitOpsKind::FluxKustomization, _) => FLUX_KUSTOMIZATIONS,
        ProblemKind::GitOps(GitOpsKind::FluxHelmRelease, _) => FLUX_HELM_RELEASES,
        // Helm keeps a release in Secrets, or in ConfigMaps.
        ProblemKind::HelmRelease(_) => SECRETS | CONFIG_MAPS,
    }
}

/// Which resources a kept connection last confirmed, and until when that counts.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct KeptCoverage {
    served: u32,
    until: Option<Instant>,
}

impl KeptCoverage {
    /// Vouches for nothing.
    pub(crate) const NONE: Self = Self {
        served: 0,
        until: None,
    };

    /// Whether discovery vouches for `kind` now.
    pub fn vouches_for(&self, kind: ProblemKind) -> bool {
        let needed = needs(kind);
        self.until.is_some_and(|until| Instant::now() < until) && self.served & needed == needed
    }

    /// The kinds of problem discovery cannot vouch for now.
    pub fn unchecked(&self) -> Vec<ProblemKind> {
        ProblemKind::ALL
            .into_iter()
            .filter(|kind| !self.vouches_for(*kind))
            .collect()
    }

    fn complete(served: u32) -> bool {
        ProblemKind::ALL
            .iter()
            .all(|kind| served & needs(*kind) == needs(*kind))
    }
}

/// Spaces the discovery requests of every kept feed.
#[derive(Debug)]
pub(crate) struct DiscoveryPace {
    next: Mutex<Option<Instant>>,
    gap: Duration,
}

impl Default for DiscoveryPace {
    fn default() -> Self {
        Self {
            next: Mutex::new(None),
            gap: REQUEST_GAP,
        }
    }
}

impl DiscoveryPace {
    /// Waits for the next free turn.
    async fn turn(&self) {
        let at = {
            let mut next = self.next.lock().await;
            let now = Instant::now();
            let at = next.map_or(now, |next| next.max(now));
            *next = Some(at + self.gap);
            at
        };
        tokio::time::sleep_until(at).await;
    }
}

/// A fingerprint and resource bits for each endpoint, kept only for the life of the feed.
#[derive(Default)]
struct DiscoveryCache {
    core: CachedDiscovery,
    apis: CachedDiscovery,
}

#[derive(Default)]
struct CachedDiscovery(Option<(Digest, Option<u32>)>);

enum AggregatedError {
    Unsupported,
    Unavailable,
}

impl CachedDiscovery {
    /// Returns the served bits (or no aggregated core groups) and whether the body was unchanged.
    fn read(
        &mut self,
        body: &str,
        decode: impl FnOnce(&str) -> Result<Option<u32>, serde_json::Error>,
    ) -> Result<(Option<u32>, bool), serde_json::Error> {
        let fingerprint = digest::digest(&digest::SHA256, body.as_bytes());
        if let Some((last, served)) = &self.0
            && last.as_ref() == fingerprint.as_ref()
        {
            return Ok((*served, true));
        }
        let served = decode(body)?;
        self.0 = Some((fingerprint, served));
        Ok((served, false))
    }
}

/// What a kept feed needs to run discovery.
pub(crate) struct KeptDiscovery {
    pub(crate) client: kube::Client,
    pub(crate) requests: RequestGate,
    /// The kept connection's grant, which every request and publication asks.
    pub(crate) grant: CredentialGrant,
    /// Shared by every kept feed, so a launch with many watched clusters is no burst.
    pub(crate) pace: Arc<DiscoveryPace>,
}

impl KeptDiscovery {
    /// Keeps `found` current until the feed ends. What could not be read vouches for nothing.
    pub(super) async fn follow(
        self,
        found: watch::Sender<KeptCoverage>,
        version: watch::Sender<u64>,
    ) {
        let publish = |coverage: KeptCoverage| {
            let before = found.send_replace(coverage);
            if before.served != coverage.served
                || before.until.is_some() != coverage.until.is_some()
            {
                version.send_modify(|count| *count += 1);
            }
        };
        let mut wait = RETRY_MIN;
        let mut revalidate: Option<Duration> = None;
        let mut cache = DiscoveryCache::default();
        loop {
            let lease = self.grant.lease();
            let started = Instant::now();
            let held = HeldTokenOnly::default();
            let client = granted(
                cluster::reusing_held_token(self.client.clone(), held.clone()),
                &lease,
            );
            // What the round confirmed so far, so one slow group leaves only its own kinds
            // unchecked when the round runs out of time.
            let mut so_far = 0;
            let round = tokio::select! {
                biased;
                () = lease.revoked() => None,
                served = tokio::time::timeout(
                    ROUND_TIMEOUT,
                    self.served(&client, &mut cache, &mut so_far),
                ) => Some(served),
            };
            let served = match round {
                Some(Ok(served)) => served,
                Some(Err(_)) => Some((so_far, false)),
                None => None,
            };
            let served = served.filter(|_| lease.holds());
            let expires = held.expires_at();
            let finished = Instant::now();
            let (pause, until) = match served {
                Some((bits, unchanged)) if KeptCoverage::complete(bits) => {
                    wait = RETRY_MIN;
                    let pause = revalidate
                        .filter(|_| unchanged)
                        .map_or(REVALIDATE_MIN, |last| (last * 2).min(REVALIDATE_MAX));
                    // Keep the original cadence as a held token approaches expiry.
                    let pause = expires.map_or(pause, |at| {
                        let remaining = at.saturating_duration_since(finished + COVERAGE_LIFETIME);
                        pause.min(remaining.max(REVALIDATE_MIN))
                    });
                    revalidate = Some(pause);
                    (pause, finished + pause + ROUND_TIMEOUT)
                }
                _ => {
                    revalidate = None;
                    let pause = wait;
                    wait = wait.saturating_mul(2).min(RETRY_MAX);
                    (pause, started + COVERAGE_LIFETIME)
                }
            };
            publish(
                served.map_or(KeptCoverage::NONE, |(served, _)| KeptCoverage {
                    served,
                    until: Some(expires.map_or(until, |at| until.min(at))),
                }),
            );
            if tokio::time::timeout(pause, lease.revoked()).await.is_ok() {
                publish(KeptCoverage::NONE);
                revalidate = None;
                cache = DiscoveryCache::default();
                tokio::time::sleep(wait).await;
            }
        }
    }

    /// One request, on its turn and within its limit. `None` if it took too long.
    async fn ask<T>(
        &self,
        request: impl Future<Output = Result<T, kube::Error>>,
    ) -> Option<Result<T, kube::Error>> {
        self.pace.turn().await;
        self.requests
            .run(tokio::time::timeout(DISCOVERY_REQUEST_TIMEOUT, request))
            .await
            .ok()
    }

    /// The resources served now and whether both aggregated responses were unchanged.
    ///
    /// `so_far` gathers each answer as it arrives, for a round that runs out of time.
    async fn served(
        &self,
        client: &kube::Client,
        cache: &mut DiscoveryCache,
        so_far: &mut u32,
    ) -> Option<(u32, bool)> {
        match self.served_aggregated(client, cache, so_far).await {
            Ok(coverage) => Some(coverage),
            Err(AggregatedError::Unsupported) => {
                cache.apis = CachedDiscovery::default();
                *so_far = 0;
                Some((self.served_by_group(client, so_far).await, false))
            }
            Err(AggregatedError::Unavailable) => None,
        }
    }

    /// An empty core list or an unsupported response calls for per-group discovery.
    async fn served_aggregated(
        &self,
        client: &kube::Client,
        cache: &mut DiscoveryCache,
        so_far: &mut u32,
    ) -> Result<(u32, bool), AggregatedError> {
        let (core, core_unchanged) = self
            .aggregated(client, "/api", &mut cache.core, served_in_core)
            .await?;
        *so_far = core;
        let (apis, apis_unchanged) = self
            .aggregated(client, "/apis", &mut cache.apis, |list| {
                Some(served_in_apis(list))
            })
            .await?;
        Ok((core | apis, core_unchanged && apis_unchanged))
    }

    async fn aggregated(
        &self,
        client: &kube::Client,
        path: &str,
        cache: &mut CachedDiscovery,
        project: impl FnOnce(&APIGroupDiscoveryList) -> Option<u32>,
    ) -> Result<(u32, bool), AggregatedError> {
        let request = http::Request::get(path)
            .header(http::header::ACCEPT, ACCEPT_AGGREGATED_DISCOVERY_V2)
            .body(Vec::new())
            .expect("valid aggregated discovery request");
        let answer = self
            .ask(async {
                let body = client.request_text(request).await?;
                cache
                    .read(&body, |body| {
                        serde_json::from_str(body).map(|list| project(&list))
                    })
                    .map_err(kube::Error::SerdeError)
            })
            .await;
        match answer {
            Some(Ok((Some(served), unchanged))) => Ok((served, unchanged)),
            Some(Ok((None, _))) => Err(AggregatedError::Unsupported),
            Some(Err(error)) if not_aggregated(&error) => Err(AggregatedError::Unsupported),
            _ => Err(AggregatedError::Unavailable),
        }
    }

    /// For a server without aggregated discovery: one request per group problems are read from,
    /// however many groups it has. A group that cannot be read vouches for none of its resources.
    async fn served_by_group(&self, client: &kube::Client, served: &mut u32) -> u32 {
        for group in &GROUPS {
            let answer = if group.name.is_empty() {
                self.ask(client.list_core_api_resources(group.version))
                    .await
            } else {
                let version = format!("{}/{}", group.name, group.version);
                self.ask(client.list_api_group_resources(&version)).await
            };
            match &answer {
                // Whatever it lists, an add-on's group answered in full.
                Some(Ok(_)) if group.optional => *served |= group.all(),
                Some(Err(kube::Error::Api(status))) if group.optional && status.code == 404 => {
                    *served |= group.all();
                }
                _ => {}
            }
            if let Some(Ok(list)) = answer.filter(|_| !group.optional) {
                for (name, bit) in group.resources {
                    if list.resources.iter().any(|found| found.name == *name) {
                        *served |= bit;
                    }
                }
            }
        }
        for (kind, bit) in GITOPS {
            let answer = self
                .ask(async { Ok(kind.served_by_group(client).await) })
                .await;
            if let Some(Ok(Served::Yes(_) | Served::No)) = answer {
                *served |= bit;
            }
        }
        // This group follows the preferred version instead of pinning one version.
        if let Some(Ok(groups)) = self.ask(client.list_api_groups()).await {
            match external_secrets_preferred(groups) {
                Ok(None) => *served |= EXTERNAL_SECRETS,
                Ok(Some(version)) => {
                    let version = format!("{EXTERNAL_SECRETS_GROUP}/{version}");
                    if matches!(
                        self.ask(client.list_api_group_resources(&version)).await,
                        Some(Ok(_))
                    ) {
                        *served |= EXTERNAL_SECRETS;
                    }
                }
                Err(()) => {}
            }
        }
        *served
    }
}

/// `client`, whose every request first asks `lease`.
#[expect(
    clippy::disallowed_methods,
    reason = "wraps a client build_client made, refusing requests once its grant has ended"
)]
fn granted(client: kube::Client, lease: &CredentialLease) -> kube::Client {
    let namespace = client.default_namespace().to_owned();
    let lease = lease.clone();
    let service = tower::service_fn(move |request: http::Request<kube::client::Body>| {
        let (client, lease) = (client.clone(), lease.clone());
        async move {
            if !lease.holds() {
                return Err(kube::Error::Service("the grant has ended".into()));
            }
            client.send(request).await
        }
    });
    kube::Client::new(service, namespace)
}

/// Whether a request failed because the server has no aggregated discovery.
fn not_aggregated(error: &kube::Error) -> bool {
    match error {
        kube::Error::Api(status) => matches!(status.code, 404 | 406),
        kube::Error::SerdeError(_) => true,
        _ => false,
    }
}

fn served_in_core(core: &APIGroupDiscoveryList) -> Option<u32> {
    core.items
        .first()
        .map(|listed| served_of(listed, &GROUPS[0]))
}

fn served_in_apis(apis: &APIGroupDiscoveryList) -> u32 {
    let mut served = 0;
    for group in &GROUPS[1..] {
        let listed = apis.items.iter().find(|listed| {
            listed.metadata.as_ref().and_then(|m| m.name.as_deref()) == Some(group.name)
        });
        match listed {
            Some(listed) => served |= served_of(listed, group),
            // The list names every group served: an add-on missing from it is not installed.
            None if group.optional => served |= group.all(),
            None => {}
        }
    }
    for (kind, bit) in GITOPS {
        if let Some(Served::Yes(_) | Served::No) = kind.in_aggregated(apis) {
            served |= bit;
        }
    }
    let eso = apis.items.iter().find(|listed| {
        listed.metadata.as_ref().and_then(|m| m.name.as_deref()) == Some(EXTERNAL_SECRETS_GROUP)
    });
    if eso.is_none_or(|listed| ExternalSecretsDiscovery::from_aggregated(listed).is_some()) {
        served |= EXTERNAL_SECRETS;
    }
    served
}

fn served_of(listed: &APIGroupDiscovery, group: &Group) -> u32 {
    let Some(version) = listed
        .versions
        .iter()
        .find(|version| version.version.as_deref() == Some(group.version))
    else {
        return if group.optional { group.all() } else { 0 };
    };
    if version.freshness.as_deref().is_some_and(|f| f != "Current") {
        return 0;
    }
    if group.optional {
        return group.all();
    }
    group
        .resources
        .iter()
        .filter(|(name, _)| {
            version
                .resources
                .iter()
                .any(|found| found.resource.as_deref() == Some(name))
        })
        .fold(0, |served, (_, bit)| served | bit)
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex as StdMutex;

    use http::{Request, Response};
    use kube::client::Body;
    use serde_json::{Value, json};

    use super::*;
    use crate::connection::policy::{CredentialAccess, PluginRuns};
    use crate::credential::CredentialSource;
    use crate::external_secrets::EsKind;
    use crate::problems::ExternalSecretsIssue;

    const AGGREGATED: &str = "as=APIGroupDiscoveryList";

    fn group(name: &str, resources: &[&str]) -> Value {
        group_at(name, "v1", resources)
    }

    fn group_at(name: &str, version: &str, resources: &[&str]) -> Value {
        let resources: Vec<Value> = resources.iter().map(|r| json!({"resource": r})).collect();
        json!({"metadata": {"name": name},
               "versions": [{"version": version, "resources": resources, "freshness": "Current"}]})
    }

    fn core() -> Value {
        json!({"items": [group("", &["pods", "nodes", "secrets", "configmaps"])]})
    }

    fn apis(batch: &[&str]) -> Value {
        json!({"items": [
            group("apps", &["replicasets", "deployments", "statefulsets", "daemonsets"]),
            group("batch", batch),
            group_at("autoscaling", "v2", &["horizontalpodautoscalers"]),
        ]})
    }

    /// A path whose answer waits, and what tells it to go on.
    type Held = (String, Arc<tokio::sync::Notify>);

    /// Answers by path, and records each request.
    #[derive(Clone, Default)]
    struct Fake {
        seen: Arc<StdMutex<Vec<(String, Instant)>>>,
        answers: Arc<StdMutex<std::collections::HashMap<String, (u16, Value)>>>,
        /// Holds answers to this path until told to go on.
        hold: Arc<StdMutex<Option<Held>>>,
        /// How long answers to each path take.
        slow: Arc<StdMutex<std::collections::HashMap<String, Duration>>>,
    }

    impl Fake {
        fn aggregated(batch: &[&str]) -> Self {
            let fake = Self::default();
            fake.answer("/api", 200, core());
            fake.answer("/apis", 200, apis(batch));
            fake
        }

        fn answer(&self, path: &str, status: u16, body: Value) {
            self.answers
                .lock()
                .unwrap()
                .insert(path.to_owned(), (status, body));
        }

        fn paths(&self) -> Vec<String> {
            let seen = self.seen.lock().unwrap();
            seen.iter().map(|(path, _)| path.clone()).collect()
        }

        #[expect(
            clippy::disallowed_methods,
            reason = "a client on an in-memory service, which reaches no server"
        )]
        fn client(&self) -> kube::Client {
            let fake = self.clone();
            let service = tower::service_fn(move |request: Request<Body>| {
                let fake = fake.clone();
                async move {
                    let path = request.uri().path().to_owned();
                    let accept = request
                        .headers()
                        .get(http::header::ACCEPT)
                        .and_then(|value| value.to_str().ok())
                        .unwrap_or_default()
                        .to_owned();
                    fake.seen
                        .lock()
                        .unwrap()
                        .push((path.clone(), Instant::now()));
                    let held = fake.hold.lock().unwrap().clone();
                    if let Some((_, go)) = held.filter(|(at, _)| *at == path) {
                        go.notified().await;
                    }
                    let slow = fake.slow.lock().unwrap().get(&path).copied();
                    if let Some(slow) = slow {
                        tokio::time::sleep(slow).await;
                    }
                    let found = fake.answers.lock().unwrap().get(&path).cloned();
                    let plain =
                        matches!(path.as_str(), "/api" | "/apis") && !accept.contains(AGGREGATED);
                    let (status, body) = found.filter(|_| !plain).unwrap_or_else(|| {
                        let gone = json!({"kind": "Status", "apiVersion": "v1", "code": 404,
                                          "status": "Failure", "message": "not found",
                                          "reason": "NotFound"});
                        (404, gone)
                    });
                    Ok::<_, std::convert::Infallible>(
                        Response::builder()
                            .status(status)
                            .body(Body::from(body.to_string().into_bytes()))
                            .unwrap(),
                    )
                }
            });
            kube::Client::new(service, "default")
        }
    }

    fn access() -> CredentialAccess {
        CredentialAccess::consented(Arc::new(|| {}), None, PluginRuns::default())
    }

    struct Running {
        found: watch::Receiver<KeptCoverage>,
        task: tokio::task::JoinHandle<()>,
    }

    impl Drop for Running {
        fn drop(&mut self) {
            self.task.abort();
        }
    }

    fn follow(fake: &Fake, access: &CredentialAccess, pace: &Arc<DiscoveryPace>) -> Running {
        let discovery = KeptDiscovery {
            client: fake.client(),
            requests: RequestGate::default(),
            grant: access.grant(CredentialSource::Plugin),
            pace: Arc::clone(pace),
        };
        let (sender, found) = watch::channel(KeptCoverage::NONE);
        let (version, _) = watch::channel(0);
        let task = tokio::spawn(discovery.follow(sender, version));
        Running { found, task }
    }

    async fn until(found: &watch::Receiver<KeptCoverage>, done: impl Fn(&KeptCoverage) -> bool) {
        for _ in 0..10_000 {
            if done(&found.borrow()) {
                return;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("never reached: {:?}", *found.borrow());
    }

    #[tokio::test(start_paused = true)]
    async fn a_grant_ended_during_a_request_stops_the_next_and_publishes_nothing() {
        let fake = Fake::aggregated(&["jobs"]);
        let go = Arc::new(tokio::sync::Notify::new());
        *fake.hold.lock().unwrap() = Some(("/api".to_owned(), Arc::clone(&go)));
        let access = access();
        let running = follow(&fake, &access, &Arc::default());
        while fake.paths().is_empty() {
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
        access.revoke();
        go.notify_waiters();
        tokio::time::sleep(Duration::from_secs(120)).await;
        assert_eq!(
            fake.paths(),
            ["/api"],
            "nothing follows the end of the grant"
        );
        assert_eq!(
            running.found.borrow().unchecked().len(),
            ProblemKind::ALL.len()
        );
    }

    // An exec token with no expiry never reaches the held-token check: the grant answers for it.
    #[tokio::test(start_paused = true)]
    async fn ending_the_grant_withdraws_coverage_already_published() {
        let fake = Fake::aggregated(&["jobs"]);
        let access = access();
        let running = follow(&fake, &access, &Arc::default());
        until(&running.found, |c| c.unchecked().is_empty()).await;
        let sent = fake.paths().len();
        access.revoke();
        tokio::time::sleep(Duration::from_millis(1)).await;
        assert_eq!(
            running.found.borrow().unchecked().len(),
            ProblemKind::ALL.len()
        );
        tokio::time::sleep(Duration::from_secs(300)).await;
        assert_eq!(fake.paths().len(), sent, "no request after the grant ended");
    }

    #[tokio::test(start_paused = true)]
    async fn coverage_lapses_by_itself_and_is_revalidated() {
        let fake = Fake::aggregated(&["jobs"]);
        let access = access();
        let running = follow(&fake, &access, &Arc::default());
        until(&running.found, |c| c.unchecked().is_empty()).await;
        let first = *running.found.borrow();
        assert!(first.until.is_some());
        tokio::time::sleep(COVERAGE_LIFETIME + Duration::from_secs(1)).await;
        assert_eq!(first.unchecked().len(), ProblemKind::ALL.len(), "it lapsed");
        assert!(fake.paths().len() > 2, "it was read again");
        assert!(running.found.borrow().unchecked().is_empty());
    }

    #[test]
    fn unchanged_aggregated_body_is_not_decoded_again() {
        let mut cache = CachedDiscovery::default();
        let decode =
            |body: &str| serde_json::from_str(body).map(|list| Some(served_in_apis(&list)));
        let original = apis(&["jobs"]).to_string();
        let changed = apis(&["cronjobs"]).to_string();
        // KEDA is not installed, which the full list confirms.
        let expected = REPLICA_SETS
            | DEPLOYMENTS
            | STATEFUL_SETS
            | DAEMON_SETS
            | HPAS
            | SCALED_OBJECTS
            | NODE_POOLS
            | NODE_CLAIMS
            | ARGO_APPLICATIONS
            | FLUX_KUSTOMIZATIONS
            | FLUX_HELM_RELEASES
            | EXTERNAL_SECRETS;
        assert_eq!(
            cache.read(&original, decode).unwrap(),
            (Some(expected | JOBS), false)
        );
        assert_eq!(
            cache
                .read(&original, |_| panic!("unchanged body was decoded"))
                .unwrap(),
            (Some(expected | JOBS), true)
        );
        assert_eq!(
            cache.read(&changed, decode).unwrap(),
            (Some(expected), false)
        );
    }

    #[tokio::test(start_paused = true)]
    async fn unchanged_rounds_back_off_and_a_changed_body_resets_the_interval() {
        let fake = Fake::aggregated(&["jobs"]);
        let mut running = follow(&fake, &access(), &Arc::default());
        running.found.changed().await.unwrap();

        for (seconds, change) in [
            (30, false),
            (60, false),
            (120, false),
            (240, false),
            (300, false),
            (300, true),
            (30, false),
        ] {
            let found = &mut running.found;
            let early = Duration::from_secs(seconds - 1);
            assert!(tokio::time::timeout(early, found.changed()).await.is_err());
            assert!(
                found.borrow().unchecked().is_empty(),
                "coverage lapsed between rounds"
            );
            if change {
                // Change the document without changing consumer coverage.
                let mut changed = apis(&["jobs"]);
                changed["items"]
                    .as_array_mut()
                    .unwrap()
                    .push(group("metrics.k8s.io", &["pods"]));
                fake.answer("/apis", 200, changed);
            }
            tokio::time::timeout(Duration::from_secs(2), found.changed())
                .await
                .expect("round ran at the expected interval")
                .unwrap();
            assert!(found.borrow().unchecked().is_empty());
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_token_no_longer_held_withdraws_coverage_when_it_is_next_read() {
        let fake = Fake::aggregated(&["jobs"]);
        let access = access();
        let running = follow(&fake, &access, &Arc::default());
        until(&running.found, |c| c.unchecked().is_empty()).await;
        fake.answer("/api", 500, json!({}));
        until(&running.found, |c| {
            c.unchecked().len() == ProblemKind::ALL.len()
        })
        .await;
    }

    #[tokio::test(start_paused = true)]
    async fn a_resource_that_disappears_makes_only_its_kinds_unchecked() {
        let fake = Fake::aggregated(&["jobs"]);
        let access = access();
        let running = follow(&fake, &access, &Arc::default());
        until(&running.found, |c| c.unchecked().is_empty()).await;
        fake.answer("/apis", 200, apis(&["cronjobs"]));
        until(&running.found, |c| !c.vouches_for(ProblemKind::JobFailed)).await;
        assert_eq!(running.found.borrow().unchecked(), [ProblemKind::JobFailed]);
    }

    #[tokio::test(start_paused = true)]
    async fn a_server_without_aggregated_discovery_gets_only_the_required_groups() {
        let fake = Fake::default();
        // A legacy server with many groups, none of which is ever asked for.
        let names: Vec<Value> = (0..100)
            .map(|at| json!({"name": format!("g{at}.example")}))
            .collect();
        fake.answer(
            "/apis",
            200,
            json!({"kind": "APIGroupList", "groups": names}),
        );
        fake.answer("/api/v1", 200, json!({"groupVersion": "v1", "resources": [
            {"name": "pods", "singularName": "pod", "namespaced": true, "kind": "Pod", "verbs": []},
            {"name": "nodes", "singularName": "node", "namespaced": false, "kind": "Node",
             "verbs": []},
            {"name": "secrets", "singularName": "secret", "namespaced": true, "kind": "Secret",
             "verbs": []},
            {"name": "configmaps", "singularName": "configmap", "namespaced": true,
             "kind": "ConfigMap", "verbs": []},
        ]}));
        fake.answer("/apis/apps/v1", 500, json!({}));
        fake.answer("/apis/batch/v1", 200, json!({"groupVersion": "batch/v1", "resources": [
            {"name": "jobs", "singularName": "job", "namespaced": true, "kind": "Job", "verbs": []},
        ]}));
        let access = access();
        let running = follow(&fake, &access, &Arc::default());
        until(&running.found, |c| c.vouches_for(ProblemKind::JobFailed)).await;
        let round: Vec<String> = fake.paths().into_iter().take(4).collect();
        assert_eq!(
            round,
            ["/api", "/api/v1", "/apis/apps/v1", "/apis/batch/v1"]
        );
        assert!(round.len() <= MAX_REQUESTS_PER_ROUND);
        assert!(
            !running
                .found
                .borrow()
                .vouches_for(ProblemKind::WorkloadShort)
        );
        assert!(!running.found.borrow().vouches_for(ProblemKind::CrashLoop));
        assert!(
            running
                .found
                .borrow()
                .vouches_for(ProblemKind::NodeNotReady)
        );
        assert!(fake.paths().iter().all(|path| !path.contains("example")));
    }

    // Each request stays within its own limit, yet together they outlast the round.
    #[tokio::test(start_paused = true)]
    async fn a_round_out_of_time_keeps_the_groups_it_finished() {
        let fake = Fake::default();
        let resources = |group_version: &str, names: &[(&str, &str)]| {
            let resources: Vec<Value> = names
                .iter()
                .map(|(name, kind)| {
                    json!({"name": name, "singularName": "", "namespaced": true,
                                           "kind": kind, "verbs": []})
                })
                .collect();
            json!({"groupVersion": group_version, "resources": resources})
        };
        fake.answer(
            "/api/v1",
            200,
            resources(
                "v1",
                &[
                    ("pods", "Pod"),
                    ("nodes", "Node"),
                    ("secrets", "Secret"),
                    ("configmaps", "ConfigMap"),
                ],
            ),
        );
        fake.answer(
            "/apis/apps/v1",
            200,
            resources(
                "apps/v1",
                &[
                    ("replicasets", "ReplicaSet"),
                    ("deployments", "Deployment"),
                    ("statefulsets", "StatefulSet"),
                    ("daemonsets", "DaemonSet"),
                ],
            ),
        );
        fake.answer(
            "/apis/batch/v1",
            200,
            resources("batch/v1", &[("jobs", "Job")]),
        );
        fake.answer(
            "/apis/autoscaling/v2",
            200,
            resources(
                "autoscaling/v2",
                &[("horizontalpodautoscalers", "HorizontalPodAutoscaler")],
            ),
        );
        let slow = DISCOVERY_REQUEST_TIMEOUT - Duration::from_secs(1);
        for path in ["/api/v1", "/apis/apps/v1", "/apis/autoscaling/v2"] {
            fake.slow.lock().unwrap().insert(path.to_owned(), slow);
        }
        assert!(slow * 3 > ROUND_TIMEOUT);
        let running = follow(&fake, &access(), &Arc::default());
        until(&running.found, |c| c.vouches_for(ProblemKind::JobFailed)).await;
        let found = *running.found.borrow();
        assert_eq!(
            found.unchecked(),
            [
                ProblemKind::Scaling(Scaler::Hpa, crate::problems::ScalingIssue::CannotScale),
                ProblemKind::Scaling(Scaler::Hpa, crate::problems::ScalingIssue::AtMaximum),
                ProblemKind::Scaling(Scaler::Keda, crate::problems::ScalingIssue::CannotScale),
                ProblemKind::Scaling(Scaler::Keda, crate::problems::ScalingIssue::AtMaximum),
                ProblemKind::Scaling(Scaler::NodePool, crate::problems::ScalingIssue::CannotScale),
                ProblemKind::Scaling(Scaler::NodePool, crate::problems::ScalingIssue::AtMaximum),
                ProblemKind::Scaling(
                    Scaler::NodeClaim,
                    crate::problems::ScalingIssue::CannotScale
                ),
                ProblemKind::ExternalSecrets(
                    EsKind::ExternalSecret,
                    ExternalSecretsIssue::SyncFailed
                ),
                ProblemKind::ExternalSecrets(
                    EsKind::ExternalSecret,
                    ExternalSecretsIssue::TargetMissing
                ),
                ProblemKind::ExternalSecrets(EsKind::ExternalSecret, ExternalSecretsIssue::Stale),
                ProblemKind::ExternalSecrets(
                    EsKind::ClusterExternalSecret,
                    ExternalSecretsIssue::SyncFailed
                ),
                ProblemKind::ExternalSecrets(
                    EsKind::ClusterExternalSecret,
                    ExternalSecretsIssue::NamespacesFailing
                ),
                ProblemKind::ExternalSecrets(
                    EsKind::SecretStore,
                    ExternalSecretsIssue::StoreNotReady
                ),
                ProblemKind::ExternalSecrets(
                    EsKind::ClusterSecretStore,
                    ExternalSecretsIssue::StoreNotReady
                ),
            ]
            .into_iter()
            .chain(
                ProblemKind::ALL
                    .into_iter()
                    .filter(|kind| matches!(kind, ProblemKind::GitOps(..)))
            )
            .collect::<Vec<_>>(),
            "only the kinds read from the groups the round did not reach are unchecked"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn requests_of_every_feed_are_spaced() {
        let pace = Arc::new(DiscoveryPace::default());
        let fakes: Vec<Fake> = (0..32).map(|_| Fake::aggregated(&["jobs"])).collect();
        let access = access();
        let running: Vec<Running> = fakes.iter().map(|f| follow(f, &access, &pace)).collect();
        for feed in &running {
            until(&feed.found, |c| c.unchecked().is_empty()).await;
        }
        let mut times: Vec<Instant> = fakes
            .iter()
            .flat_map(|fake| {
                let seen = fake.seen.lock().unwrap();
                seen.iter().map(|(_, at)| *at).collect::<Vec<_>>()
            })
            .collect();
        times.sort();
        assert!(times.len() >= 64);
        for pair in times.windows(2) {
            assert!(pair[1] - pair[0] >= REQUEST_GAP, "{:?}", pair[1] - pair[0]);
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_grant_ended_while_waiting_for_a_turn_sends_nothing() {
        let pace = Arc::new(DiscoveryPace {
            next: Mutex::new(Some(Instant::now() + Duration::from_secs(10))),
            gap: REQUEST_GAP,
        });
        let fake = Fake::aggregated(&["jobs"]);
        let access = access();
        let running = follow(&fake, &access, &pace);
        tokio::time::sleep(Duration::from_secs(1)).await;
        assert!(fake.paths().is_empty(), "it is still waiting for its turn");
        access.revoke();
        tokio::time::sleep(Duration::from_secs(120)).await;
        assert!(fake.paths().is_empty(), "{:?}", fake.paths());
        assert_eq!(
            running.found.borrow().unchecked().len(),
            ProblemKind::ALL.len()
        );
    }

    fn list(body: Value) -> APIGroupDiscoveryList {
        serde_json::from_value(body).unwrap()
    }

    // However many groups a server reports, only those problems are read from count.
    // covers UP-141
    #[test]
    fn up_141_only_the_groups_problems_are_read_from_count() {
        let all = PODS
            | NODES
            | REPLICA_SETS
            | DEPLOYMENTS
            | STATEFUL_SETS
            | DAEMON_SETS
            | JOBS
            | HPAS
            | SCALED_OBJECTS
            | NODE_POOLS
            | NODE_CLAIMS
            | ARGO_APPLICATIONS
            | FLUX_KUSTOMIZATIONS
            | FLUX_HELM_RELEASES
            | EXTERNAL_SECRETS
            | SECRETS
            | CONFIG_MAPS;
        let core = served_in_core(&list(core())).unwrap();
        let mut reported = apis(&["jobs"]);
        let items = reported["items"].as_array_mut().unwrap();
        items.extend((0..10_000).map(|at| group(&format!("g{at}.example"), &["things"])));
        let mut metrics = group("metrics.k8s.io", &["pods"]);
        metrics["versions"][0]["freshness"] = "Stale".into();
        items.push(metrics);
        assert_eq!(core | served_in_apis(&list(reported.clone())), all);

        let batch = reported["items"]
            .as_array_mut()
            .unwrap()
            .iter_mut()
            .find(|group| group["metadata"]["name"] == "batch")
            .unwrap();
        batch["versions"][0]["freshness"] = "Stale".into();
        assert_eq!(core | served_in_apis(&list(reported)), all & !JOBS);

        let renamed = json!({"items": [group("APPS", &["deployments"])]});
        assert_eq!(served_in_apis(&list(renamed)) & DEPLOYMENTS, 0);

        // Autoscalers are read at v2, so a server serving only v1 vouches for none.
        let old = json!({"items": [group("autoscaling", &["horizontalpodautoscalers"])]});
        assert_eq!(served_in_apis(&list(old)) & HPAS, 0);
    }

    // KEDA is an add-on: served or confirmed missing, discovery vouches for it. Only an answer
    // that cannot be trusted leaves it unchecked.
    // Karpenter is an add-on like KEDA: served or confirmed missing, both its kinds are vouched
    // for, and only the group's own kinds depend on it.
    #[test]
    fn karpenter_is_vouched_for_when_served_or_confirmed_missing() {
        let karpenter = NODE_POOLS | NODE_CLAIMS;
        let with = |group: Value| {
            let mut reported = apis(&["jobs"]);
            reported["items"].as_array_mut().unwrap().push(group);
            served_in_apis(&list(reported)) & karpenter
        };
        assert_eq!(
            with(group_at("karpenter.sh", "v1", &["nodepools", "nodeclaims"])),
            karpenter
        );
        assert_eq!(
            served_in_apis(&list(apis(&["jobs"]))) & karpenter,
            karpenter
        );
        let mut stale = group_at("karpenter.sh", "v1", &["nodepools", "nodeclaims"]);
        stale["versions"][0]["freshness"] = "Stale".into();
        assert_eq!(with(stale), 0);
        let pool = ProblemKind::Scaling(Scaler::NodePool, crate::problems::ScalingIssue::AtMaximum);
        let claim = ProblemKind::Scaling(
            Scaler::NodeClaim,
            crate::problems::ScalingIssue::CannotScale,
        );
        assert_eq!((needs(pool), needs(claim)), (NODE_POOLS, NODE_CLAIMS));
    }

    #[test]
    fn keda_is_vouched_for_when_served_or_confirmed_missing() {
        let with = |keda: Value| {
            let mut reported = apis(&["jobs"]);
            reported["items"].as_array_mut().unwrap().push(keda);
            served_in_apis(&list(reported)) & SCALED_OBJECTS
        };
        let keda = || group_at("keda.sh", "v1alpha1", &["scaledobjects", "scaledjobs"]);
        assert_eq!(with(keda()), SCALED_OBJECTS);
        assert_eq!(
            served_in_apis(&list(apis(&["jobs"]))) & SCALED_OBJECTS,
            SCALED_OBJECTS
        );
        assert_eq!(
            with(group_at("keda.sh", "v1alpha1", &["scaledjobs"])),
            SCALED_OBJECTS
        );
        assert_eq!(
            with(group_at("keda.sh", "v2", &["scaledobjects"])),
            SCALED_OBJECTS
        );
        let mut stale = keda();
        stale["versions"][0]["freshness"] = "Stale".into();
        assert_eq!(with(stale), 0);
        assert!(
            needs(ProblemKind::Scaling(
                Scaler::Keda,
                crate::problems::ScalingIssue::CannotScale
            )) & HPAS
                != 0
        );
    }

    #[test]
    fn gitops_is_vouched_for_at_a_version_the_feed_reads() {
        const ALL: u32 = ARGO_APPLICATIONS | FLUX_KUSTOMIZATIONS | FLUX_HELM_RELEASES;
        let with = |group: Value| {
            let mut reported = apis(&["jobs"]);
            reported["items"].as_array_mut().unwrap().push(group);
            served_in_apis(&list(reported)) & ALL
        };
        let helm = |version| group_at("helm.toolkit.fluxcd.io", version, &["helmreleases"]);
        for version in ["v2", "v2beta2", "v2beta1"] {
            assert_eq!(with(helm(version)), ALL, "{version}");
        }
        assert_eq!(with(helm("v3")), ALL & !FLUX_HELM_RELEASES);
        let mut stale = helm("v2beta2");
        stale["versions"][0]["freshness"] = "Stale".into();
        assert_eq!(with(stale), ALL & !FLUX_HELM_RELEASES);
        let kustomize =
            |version| group_at("kustomize.toolkit.fluxcd.io", version, &["kustomizations"]);
        for version in ["v1", "v1beta2", "v1beta1"] {
            assert_eq!(with(kustomize(version)), ALL, "{version}");
        }
        assert_eq!(with(kustomize("v2")), ALL & !FLUX_KUSTOMIZATIONS);
        // Argo Workflows shares the group and says nothing of Applications.
        assert_eq!(
            with(group_at("argoproj.io", "v1alpha1", &["workflows"])),
            ALL
        );
        assert_eq!(
            with(group_at("argoproj.io", "v1", &["applications"])),
            ALL & !ARGO_APPLICATIONS
        );
    }

    #[tokio::test(start_paused = true)]
    async fn gitops_versions_are_checked_without_aggregated_discovery() {
        const GROUP: &str = "/apis/helm.toolkit.fluxcd.io";
        let helm = ProblemKind::GitOps(
            GitOpsKind::FluxHelmRelease,
            crate::problems::GitOpsIssue::NotReady,
        );
        // Read after Flux's groups, so it shows that the round passed them.
        let eso =
            ProblemKind::ExternalSecrets(EsKind::SecretStore, ExternalSecretsIssue::StoreNotReady);
        for (version, vouched) in [(Some("v2beta2"), true), (Some("v3"), false), (None, true)] {
            let fake = Fake::default();
            fake.answer(
                "/api/v1",
                200,
                json!({"groupVersion": "v1", "resources": []}),
            );
            if let Some(version) = version {
                let version = json!({"version": version,
                                     "groupVersion": format!("helm.toolkit.fluxcd.io/{version}")});
                fake.answer(
                    GROUP,
                    200,
                    json!({"kind": "APIGroup", "apiVersion": "v1",
                           "name": "helm.toolkit.fluxcd.io",
                           "versions": [version], "preferredVersion": version}),
                );
            }
            let running = follow(&fake, &access(), &Arc::default());
            until(&running.found, |c| c.until.is_some()).await;
            let found = *running.found.borrow();
            assert_eq!(found.vouches_for(helm), vouched, "{version:?}");
            assert!(!found.vouches_for(eso), "the fake lists no groups");
            let asked = |path: &str| fake.paths().iter().filter(|at| *at == path).count();
            assert_eq!(asked(GROUP), 1);
            assert!(fake.paths().len() <= MAX_REQUESTS_PER_ROUND);
        }
    }

    // covers UP-141
    #[test]
    fn up_141_coverage_is_a_small_fixed_size_value() {
        assert!(size_of::<KeptCoverage>() <= 32);
        assert_eq!(MAX_REQUESTS_PER_ROUND, 13);
    }

    // covers UP-141
    #[test]
    fn up_141_kept_coverage_vouches_for_an_absent_or_current_external_secrets_group() {
        use crate::external_secrets::EsKind;
        use crate::problems::ExternalSecretsIssue;
        let kind =
            ProblemKind::ExternalSecrets(EsKind::SecretStore, ExternalSecretsIssue::StoreNotReady);
        let covered = |json| {
            KeptCoverage {
                served: served_in_apis(&serde_json::from_value(json).unwrap()),
                until: Some(Instant::now() + COVERAGE_LIFETIME),
            }
            .vouches_for(kind)
        };

        assert!(covered(apis(&["jobs"])));
        let mut list = apis(&["jobs"]);
        let mut group = group_at(EXTERNAL_SECRETS_GROUP, "v1beta1", &["secretstores"]);
        list["items"].as_array_mut().unwrap().push(group.clone());
        assert!(covered(list));
        group["versions"][0]["freshness"] = json!("Stale");
        let mut list = apis(&["jobs"]);
        list["items"].as_array_mut().unwrap().push(group);
        assert!(!covered(list));
    }
}
