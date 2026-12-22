//! Turns what a feed holds into a [`TelemetrySnapshot`], using the shared classifier and
//! summariser, on every change and on a timer as grace periods pass.
//!
//! A pass judges a snapshot of the stores, so the watches go on changing them meanwhile.

use std::sync::Arc;
use std::sync::atomic::Ordering;

use jiff::Timestamp;
use tokio::sync::watch;

use super::capacity::{Inventory, capacity_of, unready_of};
use super::checked::CheckedObjects;
use super::objects::{Stores, Tracked};
use super::pods::PodIndex;
use super::{
    Availability, CheckFailure, KindCheck, MetricsCheck, Shared, TelemetrySnapshot,
    TelemetryTiming, VersionCheck, WatchedKind,
};
use crate::alerts::AlertKey;
use crate::dashboard::{ProblemCategory, ProblemSnapshot, ProblemSummariser};
use crate::external_secrets::{EsKind, health::needs_target_check};
use crate::held::{self, HeldKind, HeldObjects};
use crate::problems::{
    Classifier, HelmIssue, Problem, ProblemKind, ProblemWaits, ReplicaSetIndex, ReplicaSetRead,
    Scaler, ScalerHistory, ScalingIssue,
};
use crate::rollout::rollouts_of;

/// Every kind of problem.
pub(super) const ALL_PROBLEM_KINDS: [ProblemKind; ProblemKind::ALL.len()] = ProblemKind::ALL;

/// Publishes a snapshot after each change, at most once per [`TelemetryTiming::evaluate_gap`].
pub(super) async fn run(
    cluster: Arc<str>,
    shared: Arc<Shared>,
    sender: watch::Sender<Arc<TelemetrySnapshot>>,
    timing: TelemetryTiming,
    suppressions: crate::suppressions::Feed,
) {
    let mut changes = suppressions.changes();
    let mut memory = PassMemory {
        suppressions,
        ..Default::default()
    };
    let mut tick = tokio::time::interval(timing.evaluate_every);
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        tokio::select! {
            _ = changes.changed() => {}
            () = shared.dirty.notified() => {}
            _ = tick.tick() => {}
        }
        let metrics = shared.metrics();
        let version = shared.version();
        // Taken after `dirty` was cleared: a change it misses marks the feed again, so the next
        // pass sees it.
        let next = {
            let stores = shared.snapshot();
            #[cfg(test)]
            shared.during_pass.call();
            evaluate(
                &cluster,
                &stores,
                &mut memory,
                metrics,
                version,
                Timestamp::now(),
                shared.waits(),
            )
        };
        publish(&shared, &sender, next);
        tokio::time::sleep(timing.evaluate_gap).await;
    }
}

/// Publishes `next`, unless it says what is already published or the feed was stopped meanwhile.
/// Only the feed's one pass at a time publishes, so `next` is never older than what it replaces.
fn publish(
    shared: &Shared,
    sender: &watch::Sender<Arc<TelemetrySnapshot>>,
    next: TelemetrySnapshot,
) {
    // An unchanged pass keeps the published snapshot: no new `Arc`, and nothing to wake. Compared
    // without the channel's write lock, for which readers would have to wait.
    let unchanged = sender.borrow().same_as(&next);
    if unchanged {
        return;
    }
    let next = Arc::new(next);
    sender.send_if_modified(|current| {
        // Under the write lock, as `Telemetry::stop_publishing` relies on.
        if shared.stopped.load(Ordering::Acquire) {
            return false;
        }
        *current = next;
        true
    });
}

/// Called in a pass after it took its snapshot and before it judges it, so that a test can act
/// while a pass is under way.
#[cfg(test)]
#[derive(Default)]
pub(super) struct PassHook(std::sync::Mutex<Option<Box<dyn FnMut() + Send>>>);

#[cfg(test)]
impl std::fmt::Debug for PassHook {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("PassHook")
    }
}

#[cfg(test)]
impl PassHook {
    fn call(&self) {
        if let Some(hook) = self.0.lock().unwrap().as_mut() {
            hook();
        }
    }
}

/// What a feed keeps from one pass to the next.
#[derive(Default)]
pub(super) struct PassMemory {
    suppressions: crate::suppressions::Feed,
    summariser: ProblemSummariser,
    /// One per autoscaler, by [`Scaler::index`].
    scalers: [ScalerHistory; Scaler::ALL.len()],
}

/// One pass over the objects held.
fn evaluate(
    cluster: &Arc<str>,
    stores: &Stores,
    memory: &mut PassMemory,
    metrics: MetricsCheck,
    version: VersionCheck,
    now: Timestamp,
    waits: ProblemWaits,
) -> TelemetrySnapshot {
    let classifier = Classifier::new(Arc::clone(cluster), now).with_waits(waits);
    let read = stores
        .replica_sets
        .current()
        .map_or(ReplicaSetRead::Failed, ReplicaSetRead::Complete);
    let replica_sets = ReplicaSetIndex::from_read(read);

    let mut problems: Vec<Problem> = Vec::new();
    if let Some(pods) = stores.pods.current() {
        problems = classifier.pods_with_replica_sets(pods, &replica_sets);
    }
    extend(&mut problems, stores.nodes.current(), |n| {
        classifier.node(n)
    });
    extend(&mut problems, stores.jobs.current(), |j| classifier.job(j));
    extend(&mut problems, stores.deployments.current(), |d| {
        classifier.deployment(d)
    });
    extend(&mut problems, stores.stateful_sets.current(), |s| {
        classifier.stateful_set(s)
    });
    extend(&mut problems, stores.daemon_sets.current(), |d| {
        classifier.daemon_set(d)
    });
    let hpas = stores.hpas.current();
    let [hpa_history, keda_history, pool_history, claim_history] = &mut memory.scalers;
    let found = hpas.map_or_else(Vec::new, |hpas| {
        classifier.hpas(hpas, &problems, hpa_history)
    });
    let scaled_objects = stores.scaled_objects.current();
    let found = classifier.keda(
        scaled_objects,
        hpas.into_iter().flatten(),
        found,
        keda_history,
    );
    problems.extend(found);
    let claims = stores.node_claims.current();
    match stores.node_pools.current() {
        Some(pools) => problems.extend(classifier.node_pools(pools, claims, pool_history)),
        // Karpenter does not say when a NodePool reached its limit, so only passes that saw it
        // throughout can tell how long it has been there.
        None => pool_history.restart_maximum_clocks(),
    }
    if let Some(claims) = claims {
        problems.extend(classifier.node_claims(claims, claim_history));
    }

    for item in stores.argo_applications.current().into_iter().flatten() {
        classifier.gitops(&item.0, &mut problems);
    }
    for item in stores.flux_kustomizations.current().into_iter().flatten() {
        classifier.gitops(&item.0, &mut problems);
    }
    for item in stores.flux_helm_releases.current().into_iter().flatten() {
        classifier.gitops(&item.0, &mut problems);
    }
    let (external_secrets, unverified_targets) = stores.external_secrets_inventory(now);
    let targets_unchecked = !unverified_targets.is_empty();
    let (found, grouped_external_secrets) = classifier.external_secrets(&external_secrets);
    problems.extend(found);
    if let Some(records) = stores.helm_records() {
        problems.extend(classifier.helm_releases(&records));
    }

    let hidden = memory.suppressions.filter(&mut problems, now);
    let mut suppressed: std::collections::BTreeSet<AlertKey> =
        hidden.iter().map(crate::alerts::key_of).collect();
    let hidden_parents: std::collections::HashSet<_> = hidden
        .iter()
        .filter_map(|hidden| match &hidden.id.subject {
            crate::problems::ProblemSubject::ExternalSecrets(parent) => Some(parent.clone()),
            _ => None,
        })
        .collect();
    let grouped_external_secrets: Vec<_> = grouped_external_secrets
        .into_iter()
        .filter_map(|(child, parent)| (!hidden_parents.contains(&parent)).then_some(child))
        .collect();
    // Several pods can share one alert. Leave it open while any sibling still fails.
    if !suppressed.is_empty() {
        for p in &problems {
            suppressed.remove(&crate::alerts::key_of(p));
        }
    }
    let kinds = stores.checks();
    let current = |kind: WatchedKind| kinds[kind as usize].1 == KindCheck::Current;
    // An optional kind the cluster does not serve, while something else can be read: a cluster
    // that cannot be read at all may have installed it since.
    let readable = kinds.iter().any(|(_, check)| *check == KindCheck::Current);
    let absent =
        |kind: WatchedKind| readable && kinds[kind as usize].1.known(kind) && !current(kind);
    let mut unchecked_categories = unchecked_categories(&current, &absent);
    let eso_known = |kind| {
        let watched = WatchedKind::of_external_secrets(kind);
        current(watched) || absent(watched)
    };
    let all_eso_known = EsKind::ALL.into_iter().all(eso_known);
    if !all_eso_known || targets_unchecked {
        unchecked_categories.push(ProblemCategory::ExternalSecrets);
    }
    let partial = partial_kinds(&kinds);
    let unchecked: Vec<ProblemKind> = ALL_PROBLEM_KINDS
        .into_iter()
        .filter(|kind| match *kind {
            // A target that could not be verified marks its own ExternalSecret unverified
            // (below), not every missing target of the cluster.
            ProblemKind::ExternalSecrets(EsKind::ExternalSecret, _) => !all_eso_known,
            // A store or parent can report its own fault even if some children cannot be read.
            ProblemKind::ExternalSecrets(es, _) => !eso_known(es),
            _ => unchecked_categories.contains(&ProblemCategory::of_kind(*kind)),
        })
        .collect();
    let (mut objects, suppressed_count) = memory.summariser.tally_beside(
        &ProblemSnapshot {
            problems: &problems,
            unchecked: &unchecked_categories,
            warning_events: 0,
            pending_claims: 0,
        },
        &hidden,
        now,
    );
    objects.add_grouped(&grouped_external_secrets);
    let mut checked = CheckedObjects::default();
    checked.record(WatchedKind::Pods, stores.pods.current());
    checked.record(WatchedKind::Nodes, stores.nodes.current());
    checked.record(WatchedKind::Jobs, stores.jobs.current());
    checked.record(WatchedKind::Deployments, stores.deployments.current());
    checked.record(WatchedKind::StatefulSets, stores.stateful_sets.current());
    checked.record(WatchedKind::DaemonSets, stores.daemon_sets.current());
    checked.record(WatchedKind::HorizontalPodAutoscalers, stores.hpas.current());
    checked.record(
        WatchedKind::ArgoApplications,
        stores.argo_applications.current(),
    );
    checked.record(
        WatchedKind::FluxKustomizations,
        stores.flux_kustomizations.current(),
    );
    checked.record(
        WatchedKind::FluxHelmReleases,
        stores.flux_helm_releases.current(),
    );
    checked.record(WatchedKind::ScaledObjects, stores.scaled_objects.current());
    checked.record(WatchedKind::NodePools, stores.node_pools.current());
    checked.record(WatchedKind::NodeClaims, stores.node_claims.current());
    checked.record_uids(
        WatchedKind::ExternalSecrets,
        external_secrets
            .external_secrets
            .items()
            .iter()
            .filter(|es| {
                !needs_target_check(es, now)
                    || es.operator_reports_target_missing()
                    || external_secrets
                        .secrets
                        .exists(&es.namespace, &es.target)
                        .is_some()
            })
            .map(|es| {
                es.uid.as_deref().filter(|uid| !uid.is_empty()).map_or_else(
                    || std::borrow::Cow::Owned(format!("{}/{}", es.namespace, es.name)),
                    std::borrow::Cow::Borrowed,
                )
            }),
    );
    checked.record(
        WatchedKind::ClusterExternalSecrets,
        stores.cluster_external_secrets.current(),
    );
    checked.record(WatchedKind::SecretStores, stores.secret_stores.current());
    checked.record(
        WatchedKind::ClusterSecretStores,
        stores.cluster_secret_stores.current(),
    );
    let held = HeldObjects::from_fn(|kind| {
        let check = &kinds[kind.watched() as usize].1;
        match kind {
            HeldKind::ScaledObjects => {
                let items = stores.scaled_objects.current();
                let held = items.map(|items| items.into_iter().filter_map(held::scaled_object));
                held::read_of(kind, check, readable, held)
            }
            HeldKind::Hpas => {
                let items = stores.hpas.current();
                let held = items.map(|items| items.into_iter().filter_map(held::hpa));
                held::read_of(kind, check, readable, held)
            }
            HeldKind::Nodes => {
                let items = stores.nodes.current();
                let held = items.map(|items| items.into_iter().filter_map(held::node));
                held::read_of(kind, check, readable, held)
            }
        }
    });
    TelemetrySnapshot {
        cluster: Arc::clone(cluster),
        at: now,
        availability: availability(&kinds),
        kinds,
        problems: problems.into(),
        suppressed: suppressed.into_iter().collect(),
        hidden: hidden.into(),
        suppressed_count,
        partial: partial
            .into_iter()
            .filter(|kind| unchecked.contains(kind))
            .collect(),
        unchecked,
        unverified: unverified_targets
            .iter()
            .map(AlertKey::external_secret_target)
            .collect(),
        settling: objects.settling().to_vec(),
        counts: *objects.counts(),
        objects: Arc::new(objects),
        checked: Arc::new(checked),
        grouped_external_secrets: grouped_external_secrets.into(),
        metrics,
        held: Arc::new(held),
        capacity: capacity_of(stores),
        unready_nodes: unready_of(stores),
        pods: PodIndex::of(&stores.pods, &stores.replica_sets, &stores.jobs),
        inventory: Inventory::of(stores),
        rollouts: stores
            .deployments
            .current()
            .map_or_else(Vec::new, |deployments| rollouts_of(deployments, now))
            .into(),
        version,
    }
}

fn extend<'a, K: Tracked>(
    problems: &mut Vec<Problem>,
    items: Option<impl IntoIterator<Item = &'a K>>,
    classify: impl Fn(&K) -> Option<Problem>,
) {
    problems.extend(items.into_iter().flatten().filter_map(classify));
}

/// The categories this pass cannot count. Warning events and pending claims are not watched. A
/// category with several kinds behind it is known only when all of them are. ReplicaSets decide
/// who owns a pod, not whether it fails, so they do not affect any count.
fn unchecked_categories(
    current: &dyn Fn(WatchedKind) -> bool,
    absent: &dyn Fn(WatchedKind) -> bool,
) -> Vec<ProblemCategory> {
    let mut unchecked = vec![
        ProblemCategory::WarningEvents,
        ProblemCategory::PendingClaims,
    ];
    let read = [
        (ProblemCategory::FailingPods, current(WatchedKind::Pods)),
        (ProblemCategory::NotReadyNodes, current(WatchedKind::Nodes)),
        (ProblemCategory::FailedJobs, current(WatchedKind::Jobs)),
        (
            ProblemCategory::ArgoApplications,
            current(WatchedKind::ArgoApplications) || absent(WatchedKind::ArgoApplications),
        ),
        (
            ProblemCategory::FluxKustomizations,
            current(WatchedKind::FluxKustomizations) || absent(WatchedKind::FluxKustomizations),
        ),
        (
            ProblemCategory::FluxHelmReleases,
            current(WatchedKind::FluxHelmReleases) || absent(WatchedKind::FluxHelmReleases),
        ),
        (
            ProblemCategory::ShortWorkloads,
            current(WatchedKind::Deployments)
                && current(WatchedKind::StatefulSets)
                && current(WatchedKind::DaemonSets),
        ),
        // A release may be kept in either driver's objects.
        (
            ProblemCategory::HelmReleases,
            current(WatchedKind::HelmSecrets) && current(WatchedKind::HelmConfigMaps),
        ),
    ];
    unchecked.extend(read.into_iter().filter(|(_, ok)| !ok).map(|(c, _)| c));
    // Karpenter's NodePools and NodeClaims share a count, which is unknown if either is.
    for scaler in Scaler::ALL {
        let category = ProblemCategory::of_scaler(scaler);
        if !scaler_known(scaler, current, absent) && !unchecked.contains(&category) {
            unchecked.push(category);
        }
    }
    unchecked
}

/// Whether an autoscaler's problems are known. A ScaledObject's are its own and its HPA's, and
/// a cluster that does not serve an add-on's kind has none of its objects.
fn scaler_known(
    scaler: Scaler,
    current: &dyn Fn(WatchedKind) -> bool,
    absent: &dyn Fn(WatchedKind) -> bool,
) -> bool {
    let hpas = current(WatchedKind::HorizontalPodAutoscalers);
    match scaler {
        Scaler::Hpa => hpas,
        Scaler::Keda => {
            absent(WatchedKind::ScaledObjects) || (current(WatchedKind::ScaledObjects) && hpas)
        }
        Scaler::NodePool => absent(WatchedKind::NodePools) || current(WatchedKind::NodePools),
        Scaler::NodeClaim => absent(WatchedKind::NodeClaims) || current(WatchedKind::NodeClaims),
    }
}

/// The kinds whose problems found are certain though others may be missing. A ScaledObject's
/// own conditions say whether it fails even when the HPAs, which add its limits, cannot be read.
/// Not while HPAs are still starting: a first check without them would take as new every HPA
/// problem they show a moment later.
fn partial_kinds(kinds: &[(WatchedKind, KindCheck)]) -> Vec<ProblemKind> {
    let check = |kind: WatchedKind| &kinds[kind as usize].1;
    let unreadable = |kind| matches!(check(kind), KindCheck::Failed(_) | KindCheck::TooLarge);
    let mut partial = Vec::new();
    if unreadable(WatchedKind::HorizontalPodAutoscalers)
        && *check(WatchedKind::ScaledObjects) == KindCheck::Current
    {
        partial.extend([
            ProblemKind::Scaling(Scaler::Keda, ScalingIssue::CannotScale),
            ProblemKind::Scaling(Scaler::Keda, ScalingIssue::AtMaximum),
        ]);
    }
    // Releases kept in Secrets are judged without the ConfigMaps (`Stores::helm_records`).
    if unreadable(WatchedKind::HelmConfigMaps)
        && *check(WatchedKind::HelmSecrets) == KindCheck::Current
    {
        partial.extend([
            ProblemKind::HelmRelease(HelmIssue::Failed),
            ProblemKind::HelmRelease(HelmIssue::StuckPending),
        ]);
    }
    partial
}

fn availability(kinds: &[(WatchedKind, KindCheck)]) -> Availability {
    // An optional kind the cluster does not serve has nothing to check.
    let kinds: Vec<_> = kinds
        .iter()
        .filter(|(kind, check)| *check == KindCheck::Current || !check.known(*kind))
        .collect();
    let is = |check: fn(&KindCheck) -> bool| kinds.iter().any(|(_, k)| check(k));
    if kinds.iter().all(|(_, k)| *k == KindCheck::Current) {
        Availability::Checked
    } else if is(|k| *k == KindCheck::Current) {
        Availability::Partial
    } else if is(|k| *k == KindCheck::Starting) {
        Availability::Starting
    } else {
        Availability::CannotBeChecked(first_failure(kinds.into_iter()))
    }
}

fn first_failure<'a>(
    mut kinds: impl Iterator<Item = &'a (WatchedKind, KindCheck)>,
) -> Option<CheckFailure> {
    kinds.find_map(|(_, check)| match check {
        KindCheck::Failed(failure) => Some(failure.clone()),
        _ => None,
    })
}

#[cfg(test)]
mod tests {
    use crate::problems::ExternalSecretsIssue;
    use k8s_openapi::api::core::v1::{Node, NodeCondition, NodeStatus};
    use k8s_openapi::apimachinery::pkg::apis::meta::v1::ObjectMeta;

    use super::*;
    use crate::alerts::ClusterSnapshot;
    use crate::cluster::SafeErrorText;
    use crate::telemetry::{FailureCause, Telemetry};
    use k8s_openapi::api::autoscaling::v2::HorizontalPodAutoscaler;

    fn now() -> Timestamp {
        Timestamp::from_second(1_800_000_000).unwrap()
    }

    fn failure(cause: FailureCause) -> KindCheck {
        KindCheck::Failed(CheckFailure {
            cause,
            detail: SafeErrorText::reduced("refused"),
        })
    }

    fn all_current() -> Stores {
        let mut stores = Stores::default();
        stores.pods.check = KindCheck::Current;
        stores.nodes.check = KindCheck::Current;
        stores.jobs.check = KindCheck::Current;
        stores.deployments.check = KindCheck::Current;
        stores.stateful_sets.check = KindCheck::Current;
        stores.daemon_sets.check = KindCheck::Current;
        stores.replica_sets.check = KindCheck::Current;
        stores.hpas.check = KindCheck::Current;
        stores.scaled_objects.check = KindCheck::Current;
        stores.argo_applications.check = KindCheck::Current;
        stores.flux_kustomizations.check = KindCheck::Current;
        stores.flux_helm_releases.check = KindCheck::Current;
        stores.node_pools.check = KindCheck::Current;
        stores.node_claims.check = KindCheck::Current;
        stores.external_secrets.check = KindCheck::Current;
        stores.cluster_external_secrets.check = KindCheck::Current;
        stores.secret_stores.check = KindCheck::Current;
        stores.cluster_secret_stores.check = KindCheck::Current;
        stores.helm_secrets.check = KindCheck::Current;
        stores.helm_config_maps.check = KindCheck::Current;
        stores
    }

    fn pass(stores: &Stores) -> TelemetrySnapshot {
        evaluate(
            &Arc::from("one"),
            stores,
            &mut PassMemory::default(),
            MetricsCheck::Waiting,
            VersionCheck::Waiting,
            now(),
            ProblemWaits {
                pending_after: 60,
                ..ProblemWaits::default()
            },
        )
    }

    // Cordoning changes no capacity figure, so only the unready nodes tell the passes apart.
    #[test]
    fn a_cordon_alone_changes_what_a_pass_says() {
        // One set of stores throughout: the pod index is compared by identity.
        let mut stores = all_current();
        let mut pass_with = |cordoned: bool| {
            let node: Node = serde_json::from_value(serde_json::json!({
                "metadata": {"name": "a"},
                "spec": {"unschedulable": cordoned},
                "status": {"conditions": [{"type": "Ready", "status": "True"}]},
            }))
            .unwrap();
            stores.nodes.replace(vec![(node, ())]);
            stores.nodes.check = KindCheck::Current;
            pass(&stores)
        };
        let (open, again, cordoned) = (pass_with(false), pass_with(false), pass_with(true));
        assert!(open.same_as(&again), "nothing changed");
        assert_eq!(open.capacity, cordoned.capacity);
        assert!(!open.same_as(&cordoned));
    }

    /// `pod` as a store takes it, untrimmed.
    fn untrimmed(
        pod: k8s_openapi::api::core::v1::Pod,
    ) -> (k8s_openapi::api::core::v1::Pod, super::super::pods::PodRead) {
        let read = super::super::pods::PodRead::of(&pod);
        (pod, read)
    }

    fn pending_pod(created: Timestamp) -> k8s_openapi::api::core::v1::Pod {
        serde_json::from_value(serde_json::json!({
            "metadata": {
                "name": "stuck", "namespace": "ns", "uid": "stuck-uid",
                "creationTimestamp": created.to_string(),
            },
            "spec": {"containers": []},
            "status": {"phase": "Pending"},
        }))
        .unwrap()
    }

    fn shared_with(stores: Stores, pending_after: u32) -> Arc<Shared> {
        let shared = Shared::new(ProblemWaits {
            pending_after,
            ..ProblemWaits::default()
        });
        *shared.stores() = stores;
        Arc::new(shared)
    }

    async fn wait_for_pending(latest: &mut watch::Receiver<Arc<TelemetrySnapshot>>, wanted: bool) {
        tokio::time::timeout(std::time::Duration::from_secs(10), async {
            loop {
                let found = latest
                    .borrow_and_update()
                    .problems
                    .iter()
                    .any(|p| p.kind() == ProblemKind::PodPending);
                if found == wanted {
                    return;
                }
                latest.changed().await.unwrap();
            }
        })
        .await
        .expect("the pod's state to be picked up");
    }

    #[tokio::test]
    async fn the_shared_timer_moves_a_pod_in_and_out_with_no_event() {
        let created = Timestamp::now() - jiff::SignedDuration::from_secs(1);
        let mut stores = all_current();
        stores.pods.replace(vec![untrimmed(pending_pod(created))]);
        let shared = shared_with(stores, 2);
        let first = Arc::new(TelemetrySnapshot::starting("one".into(), Timestamp::now()));
        let (sender, mut latest) = watch::channel(first);
        let timing = TelemetryTiming {
            evaluate_every: std::time::Duration::from_millis(50),
            evaluate_gap: std::time::Duration::from_millis(1),
            ..TelemetryTiming::default()
        };
        let task = tokio::spawn(run(
            "one".into(),
            Arc::clone(&shared),
            sender,
            timing,
            Default::default(),
        ));
        wait_for_pending(&mut latest, true).await;

        // Stops being Pending, and nothing says so but the next tick.
        let mut running = pending_pod(created);
        running.status.as_mut().unwrap().phase = Some("Running".to_owned());
        shared.stores().pods.replace(vec![untrimmed(running)]);
        wait_for_pending(&mut latest, false).await;
        task.abort();
    }

    #[tokio::test]
    async fn an_unchanged_pass_keeps_the_published_snapshot() {
        let shared = shared_with(all_current(), 60);
        let first = Arc::new(TelemetrySnapshot::starting("one".into(), Timestamp::now()));
        let (sender, mut latest) = watch::channel(first);
        let timing = TelemetryTiming {
            evaluate_every: std::time::Duration::from_millis(5),
            evaluate_gap: std::time::Duration::from_millis(1),
            ..TelemetryTiming::default()
        };
        let task = tokio::spawn(run(
            "one".into(),
            Arc::clone(&shared),
            sender,
            timing,
            Default::default(),
        ));
        tokio::time::timeout(std::time::Duration::from_secs(5), latest.changed())
            .await
            .expect("the first pass publishes")
            .unwrap();
        let published = latest.borrow_and_update().clone();
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        assert!(
            !latest.has_changed().unwrap(),
            "nothing changed, nothing woke"
        );
        assert!(
            Arc::ptr_eq(&published, &latest.borrow()),
            "the same snapshot, not a copy"
        );
        task.abort();
    }

    #[tokio::test]
    async fn a_changed_threshold_applies_to_a_running_feed() {
        let created = Timestamp::now() - jiff::SignedDuration::from_secs(30);
        let mut stores = all_current();
        stores.pods.replace(vec![untrimmed(pending_pod(created))]);
        let shared = shared_with(stores, 60);
        let first = Arc::new(TelemetrySnapshot::starting("one".into(), Timestamp::now()));
        let (sender, mut latest) = watch::channel(first);
        // The timer is out of reach, so only the change can wake the pass.
        let timing = TelemetryTiming {
            evaluate_every: std::time::Duration::from_secs(3600),
            evaluate_gap: std::time::Duration::from_millis(1),
            ..TelemetryTiming::default()
        };
        let task = tokio::spawn(run(
            "one".into(),
            Arc::clone(&shared),
            sender,
            timing,
            Default::default(),
        ));
        wait_for_pending(&mut latest, false).await;
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;

        shared
            .pending_after
            .store(10, std::sync::atomic::Ordering::Relaxed);
        shared.dirty.notify_one();
        wait_for_pending(&mut latest, true).await;

        shared
            .pending_after
            .store(120, std::sync::atomic::Ordering::Relaxed);
        shared.dirty.notify_one();
        wait_for_pending(&mut latest, false).await;
        task.abort();
    }

    #[test]
    fn suppressed_pod_is_counted_and_alerts_again_at_expiry() {
        use crate::alerts::{AlertConfig, AlertEngine, AlertEvent};
        use crate::suppressions::{Scope, Store, Suppression};

        let mut stores = all_current();
        stores.pods.replace(vec![untrimmed(pending_pod(
            now() - jiff::SignedDuration::from_secs(600),
        ))]);
        let dir = tempfile::tempdir().unwrap();
        let store = Store::load(dir.path());
        let expiry = now() + jiff::SignedDuration::from_secs(60);
        let cluster = Arc::from("one");
        let mut memory = PassMemory {
            suppressions: store.feed(Some("server")),
            ..Default::default()
        };
        let mut engine = AlertEngine::new(AlertConfig {
            alert_on_existing: true,
            ..Default::default()
        });
        let mut observe = |at| {
            let snapshot = evaluate(
                &cluster,
                &stores,
                &mut memory,
                MetricsCheck::Waiting,
                VersionCheck::Waiting,
                at,
                ProblemWaits::default(),
            );
            let events = engine
                .observe(&cluster, at, snapshot.alert_snapshot())
                .unwrap();
            assert_eq!(
                snapshot.problem_badge().unwrap().total(),
                snapshot.counts.known_total()
            );
            assert_eq!(
                snapshot.counts.known_total() as usize + snapshot.suppressed_count,
                1,
                "a hidden problem is counted as hidden"
            );
            (snapshot.counts.known_total(), events)
        };
        let rule = Suppression {
            cluster: "one".into(),
            server: "server".into(),
            kind: ProblemKind::PodPending,
            scope: Scope::Namespace("ns".into()),
            who: "operator".into(),
            reason: "maintenance".into(),
            expires_at: expiry,
        };
        store.add(dir.path(), rule.clone(), now()).unwrap();
        assert_eq!(observe(now()), (0, vec![]));
        assert_eq!(
            observe(expiry - jiff::SignedDuration::from_secs(1)),
            (0, vec![])
        );
        let (count, events) = observe(expiry);
        assert_eq!(count, 1);
        assert!(matches!(events.as_slice(), [AlertEvent::Raised(_)]));
        store
            .add(
                dir.path(),
                Suppression {
                    expires_at: expiry + jiff::SignedDuration::from_secs(60),
                    ..rule
                },
                expiry,
            )
            .unwrap();
        assert_eq!(observe(expiry), (0, vec![]), "no false recovery");
    }

    #[test]
    fn a_hidden_problem_within_its_hold_down_is_not_counted_as_suppressed_yet() {
        use crate::suppressions::{Scope, Store, Suppression};

        let mut stores = all_current();
        let short = serde_json::from_value(serde_json::json!({
            "metadata": {"namespace": "ns", "name": "db", "uid": "db", "generation": 1},
            "spec": {"replicas": 2},
            "status": {"observedGeneration": 1, "replicas": 2, "readyReplicas": 1}
        }))
        .unwrap();
        stores.stateful_sets.replace(vec![(short, ())]);
        let dir = tempfile::tempdir().unwrap();
        let store = Store::load(dir.path());
        let rule = Suppression {
            cluster: "one".into(),
            server: "server".into(),
            kind: ProblemKind::WorkloadShort,
            scope: Scope::Namespace("ns".into()),
            who: "operator".into(),
            reason: "maintenance".into(),
            expires_at: now() + jiff::SignedDuration::from_hours(24),
        };
        store.add(dir.path(), rule, now()).unwrap();
        let mut memory = PassMemory {
            suppressions: store.feed(Some("server")),
            ..Default::default()
        };
        let mut counted = |minutes| {
            let snapshot = evaluate(
                &Arc::from("one"),
                &stores,
                &mut memory,
                MetricsCheck::Waiting,
                VersionCheck::Waiting,
                now() + jiff::SignedDuration::from_mins(minutes),
                ProblemWaits::default(),
            );
            (snapshot.hidden.len(), snapshot.suppressed_count)
        };
        assert_eq!(counted(0), (1, 0));
        assert_eq!(counted(60), (1, 1));
    }

    #[test]
    fn a_problem_past_its_hold_down_is_in_one_of_the_two_counts_all_the_time() {
        use crate::suppressions::{Scope, Store, Suppression};

        let mut stores = all_current();
        let short = serde_json::from_value(serde_json::json!({
            "metadata": {"namespace": "ns", "name": "db", "uid": "db", "generation": 1},
            "spec": {"replicas": 2},
            "status": {"observedGeneration": 1, "replicas": 2, "readyReplicas": 1}
        }))
        .unwrap();
        stores.stateful_sets.replace(vec![(short, ())]);
        let dir = tempfile::tempdir().unwrap();
        let store = Store::load(dir.path());
        let rule = Suppression {
            cluster: "one".into(),
            server: "server".into(),
            kind: ProblemKind::WorkloadShort,
            scope: Scope::Namespace("ns".into()),
            who: "operator".into(),
            reason: "maintenance".into(),
            expires_at: now() + jiff::SignedDuration::from_hours(24),
        };
        let mut memory = PassMemory {
            suppressions: store.feed(Some("server")),
            ..Default::default()
        };
        let mut counted = |minutes| {
            let snapshot = evaluate(
                &Arc::from("one"),
                &stores,
                &mut memory,
                MetricsCheck::Waiting,
                VersionCheck::Waiting,
                now() + jiff::SignedDuration::from_mins(minutes),
                ProblemWaits::default(),
            );
            (snapshot.counts.known_total(), snapshot.suppressed_count)
        };
        assert_eq!(counted(0), (0, 0));
        assert_eq!(counted(60), (1, 0));
        store.add(dir.path(), rule.clone(), now()).unwrap();
        assert_eq!(counted(61), (0, 1), "suppressed");
        store.remove(dir.path(), &rule.id()).unwrap();
        assert_eq!(counted(62), (1, 0), "ended");
    }

    #[test]
    fn suppressing_a_deployment_hides_all_three_crashing_pods_and_retires_their_alert() {
        use crate::alerts::{AlertConfig, AlertEngine};
        use crate::problems::{ProblemOwner, WorkloadKind};
        use crate::suppressions::{Scope, Store, Suppression};
        use serde_json::{from_value, json};

        let mut stores = all_current();
        let rs = from_value(json!({
            "metadata": {
                "namespace": "ns", "name": "web-rs", "uid": "rs",
                "ownerReferences": [{"apiVersion": "apps/v1", "kind": "Deployment",
                    "name": "web", "uid": "deployment", "controller": true}]
            }
        }))
        .unwrap();
        stores.replica_sets.replace(vec![(rs, ())]);
        let crashing_pod = |i| {
            let pod = from_value(json!({
                "metadata": {
                    "namespace": "ns", "name": format!("web-{i}"), "uid": format!("pod-{i}"),
                    "ownerReferences": [{"apiVersion": "apps/v1", "kind": "ReplicaSet",
                        "name": "web-rs", "uid": "rs", "controller": true}]
                },
                "spec": {"containers": [{"name": "app"}]},
                "status": {"phase": "Running", "containerStatuses": [{
                    "name": "app", "image": "web", "imageID": "web", "ready": false,
                    "restartCount": 5, "state": {"waiting": {"reason": "CrashLoopBackOff"}}
                }]}
            }))
            .unwrap();
            untrimmed(pod)
        };
        stores.pods.replace((0..3).map(crashing_pod).collect());
        let web = from_value(json!({
            "metadata": {"namespace": "ns", "name": "web", "uid": "deployment"}
        }))
        .unwrap();
        stores.deployments.replace(vec![(web, ())]);

        let cluster = Arc::from("one");
        let mut engine = AlertEngine::new(AlertConfig::default());
        let before = pass(&stores);
        let healthy = |snapshot: &TelemetrySnapshot| {
            snapshot.healthy_workload(WorkloadKind::Deployment, "ns", "web")
        };
        assert!(!healthy(&before));
        assert_eq!(before.counts.known_total(), 3);
        engine
            .observe(&cluster, now(), before.alert_snapshot())
            .unwrap();
        let open = engine.open(&cluster);
        assert_eq!(open.len(), 1);
        assert_eq!(open[0].affected, 3);

        let dir = tempfile::tempdir().unwrap();
        let store = Store::load(dir.path());
        let rule = Suppression {
            cluster: "one".into(),
            server: "server".into(),
            kind: ProblemKind::CrashLoop,
            scope: Scope::Owner {
                namespace: "ns".into(),
                owner: ProblemOwner::workload(WorkloadKind::Deployment, "web"),
            },
            who: "operator".into(),
            reason: "maintenance".into(),
            expires_at: now() + jiff::SignedDuration::from_secs(60),
        };
        store.add(dir.path(), rule, now()).unwrap();
        let mut memory = PassMemory {
            suppressions: store.feed(Some("server")),
            ..Default::default()
        };
        let after = evaluate(
            &cluster,
            &stores,
            &mut memory,
            MetricsCheck::Waiting,
            VersionCheck::Waiting,
            now(),
            ProblemWaits::default(),
        );
        assert!(after.problems.is_empty());
        assert_eq!(after.counts.known_total(), 0);
        assert_eq!(after.suppressed, vec![open[0].key.clone()]);
        // covers #1309: suppressed is not healthy, so Compare does not offer this cluster.
        assert!(!healthy(&after));
        assert_eq!(after.suppressed_count, 3, "each hidden pod counts");
        engine
            .observe(&cluster, now(), after.alert_snapshot())
            .unwrap();
        assert!(engine.open(&cluster).is_empty());
        stores.pods.replace(Vec::new());
        assert!(healthy(&pass(&stores)), "healthy once its pods recovered");
    }

    #[test]
    fn ten_thousand_pending_pods_are_judged_in_one_bounded_pass() {
        let created = now() - jiff::SignedDuration::from_secs(120);
        let pods = (0..10_000)
            .map(|i| {
                let mut pod = pending_pod(created);
                pod.metadata.name = Some(format!("pod-{i}"));
                pod.metadata.uid = Some(format!("uid-{i}"));
                untrimmed(pod)
            })
            .collect();
        let mut stores = all_current();
        stores.pods.replace(pods);
        let started = std::time::Instant::now();
        let snapshot = pass(&stores);
        assert_eq!(snapshot.problems.len(), 10_000);
        assert!(snapshot.checked.contains(WatchedKind::Pods, "uid-9999"));
        assert!(started.elapsed() < std::time::Duration::from_secs(5));
    }

    fn not_ready_node() -> Node {
        Node {
            metadata: ObjectMeta {
                name: Some("node-1".into()),
                uid: Some("node-1".into()),
                ..ObjectMeta::default()
            },
            status: Some(NodeStatus {
                conditions: Some(vec![NodeCondition {
                    type_: "Ready".into(),
                    status: "False".into(),
                    ..NodeCondition::default()
                }]),
                ..NodeStatus::default()
            }),
            ..Node::default()
        }
    }

    #[test]
    fn a_healthy_read_is_zero_but_what_is_not_watched_stays_unknown() {
        let snapshot = pass(&all_current());
        assert_eq!(snapshot.availability, Availability::Checked);
        assert!(snapshot.unchecked.is_empty());
        for category in [
            ProblemCategory::FailingPods,
            ProblemCategory::NotReadyNodes,
            ProblemCategory::FailedJobs,
            ProblemCategory::ShortWorkloads,
            ProblemCategory::Hpas,
        ] {
            assert_eq!(snapshot.counts.get(category), Some(0), "{category:?}");
        }
        assert_eq!(snapshot.counts.get(ProblemCategory::WarningEvents), None);
        assert_eq!(snapshot.counts.get(ProblemCategory::PendingClaims), None);
    }

    #[test]
    fn a_kind_that_fails_is_unknown_and_never_zero() {
        let mut stores = all_current();
        stores.nodes.invalidate(failure(FailureCause::Forbidden));
        let snapshot = pass(&stores);
        assert_eq!(snapshot.availability, Availability::Partial);
        assert_eq!(snapshot.counts.get(ProblemCategory::NotReadyNodes), None);
        assert_eq!(snapshot.counts.get(ProblemCategory::FailingPods), Some(0));
        assert_eq!(snapshot.unchecked, [ProblemKind::NodeNotReady]);
    }

    #[test]
    fn one_workload_kind_failing_makes_the_workload_count_unknown() {
        let mut stores = all_current();
        stores
            .daemon_sets
            .invalidate(failure(FailureCause::Forbidden));
        let snapshot = pass(&stores);
        assert_eq!(snapshot.counts.get(ProblemCategory::ShortWorkloads), None);
        assert_eq!(snapshot.unchecked, [ProblemKind::WorkloadShort]);
    }

    #[test]
    fn a_full_read_leaves_the_badge_complete() {
        let badge = pass(&all_current()).problem_badge().expect("read");
        assert_eq!(badge.total(), 0);
        assert!(!badge.incomplete);
    }

    #[test]
    fn a_forbidden_hpa_read_is_not_checked_and_never_healthy() {
        let mut stores = all_current();
        stores.hpas.invalidate(failure(FailureCause::Forbidden));
        let snapshot = pass(&stores);
        assert_eq!(snapshot.availability, Availability::Partial);
        assert_eq!(snapshot.counts.get(ProblemCategory::Hpas), None);
        assert_eq!(snapshot.counts.get(ProblemCategory::FailingPods), Some(0));
        assert_eq!(
            snapshot.unchecked,
            [
                ProblemKind::Scaling(Scaler::Hpa, ScalingIssue::CannotScale),
                ProblemKind::Scaling(Scaler::Hpa, ScalingIssue::AtMaximum),
                ProblemKind::Scaling(Scaler::Keda, ScalingIssue::CannotScale),
                ProblemKind::Scaling(Scaler::Keda, ScalingIssue::AtMaximum),
            ]
        );
    }

    // A ScaledObject's own failure is judged from its own conditions: HPAs that cannot be read
    // leave the KEDA kinds unchecked for counts, but partial for alerts, with the failure listed.
    #[test]
    fn a_scaled_object_failure_is_found_while_hpas_cannot_be_read() {
        let condition = serde_json::json!({"type": "Ready", "status": "False",
                                           "reason": "ScaledObjectCheckFailed",
                                           "lastTransitionTime": now().to_string()});
        let scaled: crate::problems::ScaledObject = serde_json::from_value(serde_json::json!({
            "metadata": {"name": "orders", "namespace": "ns", "uid": "so-orders"},
            "status": {"conditions": [condition]},
        }))
        .unwrap();
        let keda = [
            ProblemKind::Scaling(Scaler::Keda, ScalingIssue::CannotScale),
            ProblemKind::Scaling(Scaler::Keda, ScalingIssue::AtMaximum),
        ];
        let mut stores = all_current();
        stores.scaled_objects.replace(vec![(scaled, ())]);
        stores.hpas.invalidate(failure(FailureCause::Forbidden));
        let mut memory = PassMemory::default();
        let mut pass_at = |stores: &Stores, minutes: i64| {
            evaluate(
                &Arc::from("one"),
                stores,
                &mut memory,
                MetricsCheck::Waiting,
                VersionCheck::Waiting,
                now() + jiff::SignedDuration::from_secs(minutes * 60),
                ProblemWaits::default(),
            )
        };
        assert!(pass_at(&stores, 0).problems.is_empty(), "within its grace");
        let snapshot = pass_at(&stores, 3);
        assert_eq!(snapshot.counts.get(ProblemCategory::Keda), None);
        assert!(keda.iter().all(|kind| snapshot.unchecked.contains(kind)));
        assert_eq!(snapshot.partial, keda);
        let found: Vec<ProblemKind> = snapshot.problems.iter().map(Problem::kind).collect();
        assert_eq!(found, [keda[0]]);
        // The badge keeps the failure it knows about, and says the count may be short.
        let badge = snapshot.problem_badge().expect("read");
        assert_eq!(badge.total(), 1);
        assert!(badge.incomplete);
        let ClusterSnapshot::Available { partial, .. } = snapshot.alert_snapshot() else {
            panic!("the cluster was read");
        };
        assert_eq!(partial, keda);

        // While HPAs are only starting, the kinds wait for them as before.
        stores.hpas.check = KindCheck::Starting;
        let snapshot = pass_at(&stores, 4);
        assert!(snapshot.partial.is_empty());
        assert!(keda.iter().all(|kind| snapshot.unchecked.contains(kind)));

        // Once HPAs are read, nothing is partial.
        stores.hpas.check = KindCheck::Current;
        let snapshot = pass_at(&stores, 5);
        assert!(snapshot.partial.is_empty());
        assert!(snapshot.unchecked.is_empty(), "{:?}", snapshot.unchecked);
    }

    // A release kept in Secrets is judged while the ConfigMaps cannot be read, but the count
    // stays unknown and a release kept only in ConfigMaps is not taken as healthy.
    #[test]
    fn a_failed_release_is_found_while_helm_config_maps_cannot_be_read() {
        let record: super::super::objects::HelmSecret = serde_json::from_value(serde_json::json!({
            "metadata": {"name": "sh.helm.release.v1.web.v2", "namespace": "apps",
                         "labels": {"owner": "helm", "name": "web", "version": "2",
                                    "status": "failed"}},
        }))
        .unwrap();
        let helm = [
            ProblemKind::HelmRelease(HelmIssue::Failed),
            ProblemKind::HelmRelease(HelmIssue::StuckPending),
        ];
        let mut stores = all_current();
        stores.helm_secrets.replace(vec![(record, ())]);
        stores
            .helm_config_maps
            .invalidate(failure(FailureCause::Forbidden));
        let snapshot = pass(&stores);
        assert_eq!(snapshot.counts.get(ProblemCategory::HelmReleases), None);
        assert!(helm.iter().all(|kind| snapshot.unchecked.contains(kind)));
        assert_eq!(snapshot.partial, helm);
        let found: Vec<ProblemKind> = snapshot.problems.iter().map(Problem::kind).collect();
        assert_eq!(found, [helm[0]]);

        // Without the Secrets, nothing is judged from the ConfigMaps alone.
        stores.helm_config_maps.check = KindCheck::Current;
        stores
            .helm_secrets
            .invalidate(failure(FailureCause::Forbidden));
        let snapshot = pass(&stores);
        assert!(snapshot.problems.is_empty());
        assert!(snapshot.partial.is_empty());
        assert!(helm.iter().all(|kind| snapshot.unchecked.contains(kind)));
    }

    #[test]
    fn a_forbidden_scaled_object_read_is_not_checked_and_never_healthy() {
        let mut stores = all_current();
        stores
            .scaled_objects
            .invalidate(failure(FailureCause::Forbidden));
        let snapshot = pass(&stores);
        assert_eq!(snapshot.availability, Availability::Partial);
        assert!(snapshot.partial.is_empty());
        assert_eq!(snapshot.counts.get(ProblemCategory::Keda), None);
        assert_eq!(snapshot.counts.get(ProblemCategory::Hpas), Some(0));
        assert_eq!(
            snapshot.unchecked,
            [
                ProblemKind::Scaling(Scaler::Keda, ScalingIssue::CannotScale),
                ProblemKind::Scaling(Scaler::Keda, ScalingIssue::AtMaximum),
            ]
        );
    }

    // Without KEDA there is nothing to check: the cluster is fully checked, and the count is a
    // zero that dashboards hide, even where HPAs cannot be read.
    #[test]
    fn a_cluster_without_keda_has_a_known_zero_keda_count() {
        let mut stores = all_current();
        stores
            .scaled_objects
            .invalidate(failure(FailureCause::NotServed));
        let snapshot = pass(&stores);
        assert_eq!(snapshot.availability, Availability::Checked);
        assert_eq!(snapshot.counts.get(ProblemCategory::Keda), Some(0));
        assert!(snapshot.unchecked.is_empty(), "{:?}", snapshot.unchecked);

        stores.hpas.invalidate(failure(FailureCause::Forbidden));
        let snapshot = pass(&stores);
        assert_eq!(snapshot.counts.get(ProblemCategory::Keda), Some(0));
        assert_eq!(snapshot.counts.get(ProblemCategory::Hpas), None);

        // A kind every cluster serves is never excused.
        let mut stores = all_current();
        stores.jobs.invalidate(failure(FailureCause::NotServed));
        assert_eq!(pass(&stores).availability, Availability::Partial);
    }

    #[test]
    fn a_forbidden_karpenter_read_is_not_checked_and_never_healthy() {
        let mut stores = all_current();
        stores
            .node_claims
            .invalidate(failure(FailureCause::Forbidden));
        let snapshot = pass(&stores);
        assert_eq!(snapshot.availability, Availability::Partial);
        // One count for both kinds: unknown while either is.
        assert_eq!(snapshot.counts.get(ProblemCategory::Karpenter), None);
        assert_eq!(
            snapshot.unchecked,
            [
                ProblemKind::Scaling(Scaler::NodePool, ScalingIssue::CannotScale),
                ProblemKind::Scaling(Scaler::NodePool, ScalingIssue::AtMaximum),
                ProblemKind::Scaling(Scaler::NodeClaim, ScalingIssue::CannotScale),
            ]
        );
    }

    // Without Karpenter there is nothing to check: its count is a zero that dashboards hide.
    #[test]
    fn a_cluster_without_karpenter_has_known_zero_karpenter_counts() {
        let mut stores = all_current();
        stores
            .node_pools
            .invalidate(failure(FailureCause::NotServed));
        stores
            .node_claims
            .invalidate(failure(FailureCause::NotServed));
        let snapshot = pass(&stores);
        assert_eq!(snapshot.availability, Availability::Checked);
        assert_eq!(snapshot.counts.get(ProblemCategory::Karpenter), Some(0));
        assert!(snapshot.unchecked.is_empty(), "{:?}", snapshot.unchecked);
    }

    #[test]
    fn node_pool_and_node_claim_problems_share_the_karpenter_count() {
        let ago =
            |minutes: i64| (now() - jiff::SignedDuration::from_secs(minutes * 60)).to_string();
        let condition = |type_: &str, status: &str, reason: &str| {
            serde_json::json!({"type": type_, "status": status, "reason": reason,
                               "lastTransitionTime": ago(60)})
        };
        let pool: crate::problems::NodePool = serde_json::from_value(serde_json::json!({
            "metadata": {"name": "general", "uid": "np-general", "creationTimestamp": ago(600)},
            "status": {"conditions": [condition("Ready", "False", "NodeClassReady"),
                                      condition("NodeClassReady", "False", "NodeClassNotFound")]},
        }))
        .unwrap();
        let claim = |name: &str, initialized: serde_json::Value| {
            let claim: crate::problems::NodeClaim = serde_json::from_value(serde_json::json!({
                "metadata": {"name": name, "uid": format!("nc-{name}"),
                             "creationTimestamp": ago(90)},
                "status": {"conditions": [condition("Registered", "True", "Registered"),
                                          initialized]},
            }))
            .unwrap();
            (claim, ())
        };
        let mut stores = all_current();
        stores.node_pools.replace(vec![(pool, ())]);
        stores.node_claims.replace(vec![
            claim(
                "stuck",
                condition("Initialized", "Unknown", "StartupTaintsExist"),
            ),
            claim("fine", condition("Initialized", "True", "Initialized")),
            claim(
                "not-ready",
                condition("Initialized", "Unknown", "NodeNotReady"),
            ),
        ]);
        let snapshot = pass(&stores);
        assert_eq!(snapshot.counts.get(ProblemCategory::Karpenter), Some(2));
        assert_eq!(snapshot.counts.get(ProblemCategory::Hpas), Some(0));
        assert!(
            snapshot
                .checked
                .contains(WatchedKind::NodeClaims, "nc-fine")
        );
        assert!(
            snapshot
                .checked
                .contains(WatchedKind::NodePools, "np-general")
        );
    }

    // Karpenter does not say when a NodePool reached its limit: a pass that could not read the
    // NodePools breaks the watch on it, so the at-limit wait starts again.
    #[test]
    fn a_node_pool_outage_restarts_its_at_limit_wait() {
        let full: crate::problems::NodePool = serde_json::from_value(serde_json::json!({
            "metadata": {"name": "general", "uid": "np-general"},
            "spec": {"limits": {"cpu": "10"}},
            "status": {"resources": {"cpu": "10"}},
        }))
        .unwrap();
        let mut stores = all_current();
        stores.node_pools.replace(vec![(full.clone(), ())]);
        let mut memory = PassMemory::default();
        let waits = ProblemWaits {
            at_limit_after: 60,
            ..ProblemWaits::default()
        };
        let mut pass_at = |stores: &Stores, seconds: i64| {
            let now = now() + jiff::SignedDuration::from_secs(seconds);
            let snapshot = evaluate(
                &Arc::from("one"),
                stores,
                &mut memory,
                MetricsCheck::Waiting,
                VersionCheck::Waiting,
                now,
                waits,
            );
            snapshot.counts.get(ProblemCategory::Karpenter)
        };
        assert_eq!(pass_at(&stores, 0), Some(0));
        assert_eq!(pass_at(&stores, 90), Some(1), "watched past the wait");

        stores.node_pools.invalidate(failure(FailureCause::Failed));
        assert_eq!(pass_at(&stores, 100), None);
        stores.node_pools.check = KindCheck::Current;
        stores.node_pools.replace(vec![(full, ())]);
        assert_eq!(pass_at(&stores, 110), Some(0), "the wait starts over");
        assert_eq!(pass_at(&stores, 180), Some(1));
    }

    // #1428: holds are listed from the objects as a watch keeps them, and change no problem.
    #[test]
    fn holds_are_listed_apart_from_problems() {
        use crate::held::{HeldKind, HeldRead};
        fn kept<K: Tracked<Extra = ()> + serde::de::DeserializeOwned>(
            object: serde_json::Value,
        ) -> (K, ()) {
            let mut object: K = serde_json::from_value(object).unwrap();
            object.trim();
            (object, ())
        }
        let mut stores = all_current();
        let before = pass(&stores);
        stores.scaled_objects.replace(vec![
            kept(
                serde_json::json!({"metadata": {"name": "paused", "namespace": "ns",
                "uid": "so", "annotations": {"autoscaling.keda.sh/paused": "true"}}}),
            ),
            kept(serde_json::json!({"metadata": {"name": "scaling", "namespace": "ns"}})),
        ]);
        let saved = r#"{"minReplicas":2,"maxReplicas":10,"heldReplicas":3}"#;
        stores.hpas.replace(vec![kept(serde_json::json!({
            "metadata": {"name": "held", "namespace": "ns", "uid": "hpa",
                         "annotations": {"flint.dev/held-replicas": saved}},
            "spec": {"minReplicas": 3, "maxReplicas": 3,
                     "scaleTargetRef": {"kind": "Deployment", "name": "web"}},
        }))]);
        stores.nodes.replace(vec![kept(serde_json::json!({
            "metadata": {"name": "n", "uid": "node",
                         "labels": {"karpenter.sh/nodepool": "general"},
                         "annotations": {"karpenter.sh/do-not-disrupt": "true"}},
            "status": {"conditions": [{"type": "Ready", "status": "True"}]},
        }))]);
        let snapshot = pass(&stores);
        for kind in HeldKind::ALL {
            let HeldRead::Known(held) = snapshot.held.get(kind) else {
                panic!("{kind:?} was read");
            };
            assert_eq!(held.len(), 1, "{kind:?}");
        }
        assert!(snapshot.problems.is_empty(), "{:?}", snapshot.problems);
        assert_eq!(snapshot.counts, before.counts);
        assert!(!snapshot.same_as(&before), "a new hold is published");

        stores.hpas.invalidate(failure(FailureCause::Forbidden));
        let snapshot = pass(&stores);
        assert_eq!(*snapshot.held.get(HeldKind::Hpas), HeldRead::Unchecked);
    }

    // Without KEDA nothing is paused, as long as the cluster can be read at all: while it can't,
    // KEDA may have been installed since.
    #[test]
    fn an_absent_kind_holds_nothing_only_while_the_cluster_is_read() {
        use crate::held::{HeldKind, HeldRead};
        let absent = || failure(FailureCause::NotServed);
        let mut stores = all_current();
        stores.scaled_objects.invalidate(absent());
        let held = |stores: &Stores| pass(stores).held.get(HeldKind::ScaledObjects).clone();
        assert_eq!(held(&stores), HeldRead::Known(Vec::new()));

        let mut stores = Stores::default();
        stores.scaled_objects.invalidate(absent());
        stores.pods.invalidate(failure(FailureCause::LoginFailed));
        stores.hpas.invalidate(failure(FailureCause::LoginFailed));
        assert_eq!(held(&stores), HeldRead::Unchecked);
    }

    #[test]
    fn hpa_and_keda_problems_are_counted_apart() {
        let condition = |type_: &str, status: &str, reason: &str| {
            serde_json::json!({"type": type_, "status": status, "reason": reason,
                               "lastTransitionTime": (now() - jiff::SignedDuration::from_secs(3600)).to_string()})
        };
        let hpa = |name: &str, owner: Option<&str>| {
            let owners: Vec<serde_json::Value> = owner
                .into_iter()
                .map(|owner| {
                    serde_json::json!({"apiVersion": "keda.sh/v1alpha1", "kind": "ScaledObject",
                                       "name": owner, "uid": format!("so-{owner}"),
                                       "controller": true})
                })
                .collect();
            let hpa: HorizontalPodAutoscaler = serde_json::from_value(serde_json::json!({
                "metadata": {"name": name, "namespace": "ns", "uid": format!("uid-{name}"),
                             "ownerReferences": owners},
                "spec": {"minReplicas": 1, "maxReplicas": 4,
                         "scaleTargetRef": {"kind": "Deployment", "name": name}},
                "status": {"desiredReplicas": 4,
                           "conditions": [condition("ScalingLimited", "True", "TooManyReplicas")]},
            }))
            .unwrap();
            (hpa, ())
        };
        let scaled = |name: &str, conditions: serde_json::Value| {
            let scaled: crate::problems::ScaledObject = serde_json::from_value(serde_json::json!({
                "metadata": {"name": name, "namespace": "ns", "uid": format!("so-{name}")},
                "status": {"conditions": conditions},
            }))
            .unwrap();
            (scaled, ())
        };
        let mut stores = all_current();
        stores
            .hpas
            .replace(vec![hpa("plain", None), hpa("keda-hpa-full", Some("full"))]);
        stores.scaled_objects.replace(vec![
            scaled(
                "full",
                serde_json::json!([condition("Ready", "True", "ScaledObjectReady")]),
            ),
            scaled(
                "paused",
                serde_json::json!([condition("Paused", "True", "ScaledObjectPaused")]),
            ),
        ]);
        let snapshot = pass(&stores);
        assert_eq!(snapshot.counts.get(ProblemCategory::Hpas), Some(1));
        assert_eq!(snapshot.counts.get(ProblemCategory::Keda), Some(1));
        assert!(
            snapshot
                .checked
                .contains(WatchedKind::ScaledObjects, "so-paused")
        );
    }

    #[test]
    fn hpas_that_cannot_scale_or_sit_at_their_maximum_are_counted() {
        let hpa = |name: &str, condition: serde_json::Value| {
            let hpa: HorizontalPodAutoscaler = serde_json::from_value(serde_json::json!({
                "metadata": {"name": name, "namespace": "ns", "uid": format!("uid-{name}")},
                "spec": {"minReplicas": 1, "maxReplicas": 4,
                         "scaleTargetRef": {"kind": "Deployment", "name": name}},
                "status": {"desiredReplicas": 4, "conditions": [condition]},
            }))
            .unwrap();
            (hpa, ())
        };
        let since = (now() - jiff::SignedDuration::from_secs(3600)).to_string();
        let condition = |type_: &str, status: &str, reason: &str| {
            serde_json::json!({"type": type_, "status": status, "reason": reason,
                               "lastTransitionTime": since})
        };
        let mut stores = all_current();
        stores.hpas.replace(vec![
            hpa(
                "stuck",
                condition("ScalingActive", "False", "FailedGetResourceMetric"),
            ),
            hpa(
                "full",
                condition("ScalingLimited", "True", "TooManyReplicas"),
            ),
            hpa(
                "fine",
                condition("ScalingActive", "True", "ValidMetricFound"),
            ),
        ]);
        let snapshot = pass(&stores);
        assert_eq!(snapshot.counts.get(ProblemCategory::Hpas), Some(2));
        assert_eq!(
            snapshot.counts.get(ProblemCategory::ShortWorkloads),
            Some(0)
        );
        assert!(
            snapshot
                .checked
                .contains(WatchedKind::HorizontalPodAutoscalers, "uid-fine")
        );
    }

    #[test]
    fn replica_sets_failing_leaves_pod_counts_known() {
        let mut stores = all_current();
        stores
            .replica_sets
            .invalidate(failure(FailureCause::Failed));
        let snapshot = pass(&stores);
        assert_eq!(snapshot.availability, Availability::Partial);
        assert_eq!(snapshot.counts.get(ProblemCategory::FailingPods), Some(0));
        assert!(snapshot.unchecked.is_empty());
    }

    #[test]
    fn no_kind_readable_means_it_cannot_be_checked() {
        let mut stores = Stores::default();
        let login = failure(FailureCause::LoginFailed);
        stores.pods.invalidate(login.clone());
        stores.nodes.invalidate(login.clone());
        stores.jobs.invalidate(login.clone());
        stores.deployments.invalidate(login.clone());
        stores.stateful_sets.invalidate(login.clone());
        stores.daemon_sets.invalidate(login.clone());
        stores.replica_sets.invalidate(login.clone());
        stores.hpas.invalidate(login.clone());
        stores.scaled_objects.invalidate(login.clone());
        stores.argo_applications.invalidate(login.clone());
        stores.flux_kustomizations.invalidate(login.clone());
        stores.flux_helm_releases.invalidate(login.clone());
        stores.node_pools.invalidate(login.clone());
        stores.node_claims.invalidate(login.clone());
        stores.external_secrets.invalidate(login.clone());
        stores.cluster_external_secrets.invalidate(login.clone());
        stores.secret_stores.invalidate(login.clone());
        stores.cluster_secret_stores.invalidate(login.clone());
        stores.helm_secrets.invalidate(login.clone());
        stores.helm_config_maps.invalidate(login);
        let snapshot = pass(&stores);
        let Availability::CannotBeChecked(Some(first)) = &snapshot.availability else {
            panic!("{:?}", snapshot.availability);
        };
        assert_eq!(first.cause, FailureCause::LoginFailed);
        assert!(matches!(
            snapshot.alert_snapshot(),
            crate::alerts::ClusterSnapshot::Unavailable
        ));
        for category in ProblemCategory::ALL {
            assert_eq!(snapshot.counts.get(category), None, "{category:?}");
        }

        // KEDA found missing earlier tells nothing about a cluster that cannot be read now.
        stores
            .scaled_objects
            .invalidate(failure(FailureCause::NotServed));
        let snapshot = pass(&stores);
        assert!(matches!(
            snapshot.availability,
            Availability::CannotBeChecked(_)
        ));
        assert_eq!(snapshot.counts.get(ProblemCategory::Keda), None);
    }

    #[test]
    fn a_kind_still_starting_keeps_the_cluster_starting_until_something_is_read() {
        let mut stores = Stores::default();
        stores.nodes.invalidate(failure(FailureCause::Forbidden));
        assert_eq!(pass(&stores).availability, Availability::Starting);
    }

    #[test]
    fn gitops_counts_each_object_once_and_checks_each_api_independently() {
        let mut stores = all_current();
        let app = serde_json::from_value(serde_json::json!({
            "metadata": {"namespace": "ops", "name": "web", "uid": "web-uid"},
            "status": {"health": {"status": "Degraded"}, "operationState": {"phase": "Error"}}
        }))
        .unwrap();
        stores.argo_applications.replace(vec![(app, ())]);
        stores
            .flux_kustomizations
            .invalidate(failure(FailureCause::NotServed));
        stores
            .flux_helm_releases
            .invalidate(failure(FailureCause::Forbidden));
        let snapshot = pass(&stores);
        assert_eq!(snapshot.problems.len(), 2);
        assert!(
            snapshot
                .checked
                .contains(WatchedKind::ArgoApplications, "web-uid")
        );
        assert_eq!(
            snapshot.counts.get(ProblemCategory::ArgoApplications),
            Some(1)
        );
        assert_eq!(
            snapshot.counts.get(ProblemCategory::FluxKustomizations),
            Some(0)
        );
        assert_eq!(snapshot.counts.get(ProblemCategory::FluxHelmReleases), None);
        assert_eq!(snapshot.unchecked.len(), 3);
        assert!(
            snapshot
                .unchecked
                .iter()
                .all(|kind| ProblemCategory::of_kind(*kind) == ProblemCategory::FluxHelmReleases)
        );
    }

    #[test]
    fn a_held_problem_is_classified_and_counted() {
        let mut stores = all_current();
        stores.nodes.replace(vec![(not_ready_node(), ())]);
        let snapshot = pass(&stores);
        assert_eq!(snapshot.problems.len(), 1);
        assert_eq!(snapshot.problems[0].kind(), ProblemKind::NodeNotReady);
        assert_eq!(snapshot.counts.get(ProblemCategory::NotReadyNodes), Some(1));
    }

    // covers UP-141
    #[test]
    fn up_141_optional_kinds_distinguish_absent_and_unreadable() {
        let mut stores = all_current();
        for check in [
            &mut stores.external_secrets.check,
            &mut stores.cluster_external_secrets.check,
            &mut stores.secret_stores.check,
            &mut stores.cluster_secret_stores.check,
        ] {
            *check = failure(FailureCause::NotServed);
        }
        for kind in EsKind::ALL {
            assert!(WatchedKind::of_external_secrets(kind).optional());
        }
        let snapshot = pass(&stores);
        assert_eq!(snapshot.availability, Availability::Checked);
        assert_eq!(
            snapshot.counts.get(ProblemCategory::ExternalSecrets),
            Some(0)
        );
        assert!(snapshot.unchecked.is_empty());

        stores.secret_stores.check = failure(FailureCause::Forbidden);
        let snapshot = pass(&stores);
        assert_eq!(snapshot.availability, Availability::Partial);
        assert_eq!(snapshot.counts.get(ProblemCategory::ExternalSecrets), None);
        assert!(snapshot.unchecked.contains(&ProblemKind::ExternalSecrets(
            EsKind::SecretStore,
            ExternalSecretsIssue::StoreNotReady,
        )));
        assert!(!snapshot.unchecked.contains(&ProblemKind::ExternalSecrets(
            EsKind::ClusterSecretStore,
            ExternalSecretsIssue::StoreNotReady,
        )));
    }

    /// Stops every pass of a feed after its snapshot, until let go.
    struct Gate {
        entered: std::sync::mpsc::Receiver<()>,
        go: std::sync::mpsc::Sender<()>,
    }

    impl Gate {
        fn new(shared: &Shared) -> Self {
            let (enter, entered) = std::sync::mpsc::channel();
            let (go, going) = std::sync::mpsc::channel();
            let hook = move || {
                // Either fails once the test is done with the gate, which then stays open.
                if enter.send(()).is_ok() {
                    let _ = going.recv();
                }
            };
            *shared.during_pass.0.lock().unwrap() = Some(Box::new(hook));
            Self { entered, go }
        }

        /// Returns once a pass has its snapshot and waits to judge it.
        fn wait_for_pass(&self) {
            self.entered
                .recv_timeout(std::time::Duration::from_secs(10))
                .expect("a pass to begin");
        }

        fn let_go(&self) {
            self.go.send(()).unwrap();
        }
    }

    /// A feed of only the passes over `shared`, the first at once and the others only on a change.
    fn passes_of(shared: &Arc<Shared>) -> Telemetry {
        let first = Arc::new(TelemetrySnapshot::starting("one".into(), Timestamp::now()));
        let (sender, latest) = watch::channel(first);
        let timing = TelemetryTiming {
            evaluate_every: std::time::Duration::from_secs(3600),
            evaluate_gap: std::time::Duration::from_millis(1),
            ..TelemetryTiming::default()
        };
        let mut tasks = tokio::task::JoinSet::new();
        tasks.spawn(run(
            "one".into(),
            Arc::clone(shared),
            sender,
            timing,
            Default::default(),
        ));
        Telemetry {
            latest,
            side: watch::channel(Default::default()).1,
            shared: Arc::clone(shared),
            tasks,
        }
    }

    /// What a watch event for `pod` does. Fails rather than waits if the stores are locked.
    fn watch_event(shared: &Shared, pod: k8s_openapi::api::core::v1::Pod) {
        let (pod, read) = untrimmed(pod);
        let mut stores = shared
            .stores
            .try_lock()
            .expect("the stores are free while a pass judges");
        assert!(stores.pods.upsert(pod, read));
        drop(stores);
        shared.dirty.notify_one();
    }

    fn long_pending() -> k8s_openapi::api::core::v1::Pod {
        pending_pod(Timestamp::now() - jiff::SignedDuration::from_secs(600))
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 1)]
    async fn a_watch_update_does_not_wait_for_a_pass_and_another_pass_shows_it() {
        let shared = shared_with(all_current(), 60);
        let gate = Gate::new(&shared);
        let feed = passes_of(&shared);
        let mut latest = feed.latest.clone();

        gate.wait_for_pass();
        watch_event(&shared, long_pending());
        assert_eq!(latest.borrow().availability, Availability::Starting);
        gate.let_go();

        // Nothing but the change during the first pass can have started this one.
        gate.wait_for_pass();
        let first = latest.borrow_and_update().clone();
        assert_eq!(first.availability, Availability::Checked);
        assert!(first.problems.is_empty(), "the moment its pass began");
        assert_eq!(first.inventory.pods, Some(0));
        gate.let_go();
        wait_for_pending(&mut latest, true).await;
        assert_eq!(latest.borrow().inventory.pods, Some(1));
        feed.stop().await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 1)]
    async fn a_feed_dropped_during_a_pass_publishes_nothing() {
        let shared = shared_with(all_current(), 60);
        let gate = Gate::new(&shared);
        let feed = passes_of(&shared);
        let mut latest = feed.latest.clone();
        gate.wait_for_pass();
        drop(feed);
        gate.let_go();
        let end = tokio::time::timeout(std::time::Duration::from_secs(10), latest.changed());
        assert!(end.await.expect("the task to end").is_err(), "no change");
        assert_eq!(latest.borrow().availability, Availability::Starting);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 1)]
    async fn a_feed_stopped_during_a_pass_publishes_nothing() {
        let shared = shared_with(all_current(), 60);
        let gate = Gate::new(&shared);
        let feed = passes_of(&shared);
        let latest = feed.latest.clone();
        gate.wait_for_pass();
        let mut stop = Box::pin(feed.stop());
        assert!(futures::poll!(stop.as_mut()).is_pending(), "the pass runs");
        gate.let_go();
        tokio::time::timeout(std::time::Duration::from_secs(10), stop)
            .await
            .expect("the task to end");
        assert_eq!(latest.borrow().availability, Availability::Starting);
    }

    /// `count` pods over 50 nodes, every tenth one Pending for long.
    fn large_stores(count: usize) -> Stores {
        let mut stores = all_current();
        let nodes = (0..50).map(|i| {
            let mut node = not_ready_node();
            node.metadata.name = Some(format!("node-{i}"));
            node.metadata.uid = Some(format!("node-{i}"));
            (node, ())
        });
        stores.nodes.replace(nodes.collect());
        stores
            .pods
            .replace((0..count).map(|i| untrimmed(spread_pod(i))).collect());
        stores
    }

    fn spread_pod(i: usize) -> k8s_openapi::api::core::v1::Pod {
        let phase = if i.is_multiple_of(10) {
            "Pending"
        } else {
            "Running"
        };
        serde_json::from_value(serde_json::json!({
            "metadata": {
                "name": format!("pod-{i}"), "namespace": "ns", "uid": format!("uid-{i}"),
                "creationTimestamp": (now() - jiff::SignedDuration::from_secs(600)).to_string(),
                "ownerReferences": [{"apiVersion": "apps/v1", "kind": "ReplicaSet",
                    "name": "web", "uid": "rs", "controller": true}],
            },
            "spec": {"nodeName": format!("node-{}", i % 50), "containers": [{
                "name": "app", "resources": {"requests": {"cpu": "1"}}}]},
            "status": {"phase": phase},
        }))
        .unwrap()
    }

    #[test]
    fn a_snapshot_stays_at_one_moment_of_every_kind_while_the_stores_change() {
        let replica_set = |deployment: &str| {
            let set = serde_json::from_value(serde_json::json!({
                "metadata": {"namespace": "ns", "name": "web", "uid": "rs",
                    "ownerReferences": [{"apiVersion": "apps/v1", "kind": "Deployment",
                        "name": deployment, "uid": "d", "controller": true}]},
            }));
            vec![(set.unwrap(), ())]
        };
        let mut stores = large_stores(300);
        stores.replica_sets.replace(replica_set("web"));
        let snapshot = stores.snapshot();
        let before = pass(&snapshot);
        assert!(before.same_as(&pass(&stores)), "it says what the stores do");
        assert_eq!(before.problems.len(), 30 + 50);
        assert_eq!(before.inventory.pods, Some(300));

        // One pod leaves, one recovers on another node, a workload changes hands, nodes are lost.
        stores.pods.remove(&spread_pod(0));
        let mut recovered = spread_pod(11);
        recovered.metadata.name = Some("pod-10".into());
        recovered.metadata.uid = Some("uid-10".into());
        let (recovered, read) = untrimmed(recovered);
        assert!(stores.pods.upsert(recovered, read));
        stores.replica_sets.replace(replica_set("other"));
        let changed = pass(&stores);
        stores.nodes.invalidate(failure(FailureCause::Forbidden));
        let lost = pass(&stores);

        assert!(before.same_as(&pass(&snapshot)), "unchanged by any of it");
        assert_eq!(changed.problems.len(), 28 + 50);
        assert_eq!(changed.inventory.pods, Some(299));
        // The stores build their own pod index anew while a snapshot still shares the old one.
        let indexed = |snapshot: &TelemetrySnapshot| {
            let pods = snapshot.pods.as_ref().unwrap();
            (pods.get("uid-0").is_some(), pods.len())
        };
        assert_eq!(
            [indexed(&before), indexed(&changed)],
            [(true, 300), (false, 299)]
        );
        let pods_on = |snapshot: &TelemetrySnapshot, node: &str| {
            snapshot.capacity.as_ref().unwrap().node(node).unwrap().pods
        };
        assert_eq!(
            [pods_on(&before, "node-10"), pods_on(&before, "node-11")],
            [Some(6), Some(6)]
        );
        assert_eq!(
            [pods_on(&changed, "node-10"), pods_on(&changed, "node-11")],
            [Some(5), Some(7)]
        );
        let workload = |snapshot: &TelemetrySnapshot| {
            let pods = snapshot.pods.as_ref().unwrap();
            let pod = pods.get("uid-20").unwrap();
            pods.workload_of(pod).unwrap().name.to_string()
        };
        assert_eq!(
            [workload(&before), workload(&changed)],
            ["web", "other"].map(String::from)
        );
        assert_eq!(lost.capacity, None);
        assert_eq!(lost.counts.get(ProblemCategory::NotReadyNodes), None);
        assert_eq!(
            lost.kind(WatchedKind::Nodes),
            &failure(FailureCause::Forbidden)
        );
        // A kind that cannot be read is as unknown in a snapshot as in the stores.
        assert!(lost.same_as(&pass(&stores.snapshot())));
    }

    // Passes with the stores unchanged between them share one index, so the next pass is not
    // taken as a change and the index is not built again.
    #[test]
    fn passes_over_unchanged_stores_share_the_pod_index() {
        let mut stores = large_stores(300);
        let first = pass(&stores.snapshot());
        let second = pass(&stores.snapshot());
        assert!(first.same_as(&second));
        stores.pods.remove(&spread_pod(1));
        assert_ne!(pass(&stores.snapshot()).pods, first.pods);
    }

    /// How long a pass holds the stores' lock, how long it takes, and what a watch update costs.
    #[test]
    #[ignore = "measurement: run with --release --ignored --nocapture"]
    fn measure_a_pass_and_an_update_over_10k_pods() {
        let mut stores = large_stores(10_000);
        let rounds = 20;
        let (mut locked, mut judged) = (std::time::Duration::ZERO, std::time::Duration::ZERO);
        let (mut first, mut again) = (std::time::Duration::ZERO, std::time::Duration::ZERO);
        let update = |stores: &mut Stores, i: usize| {
            let (pod, read) = untrimmed(spread_pod(i));
            let started = std::time::Instant::now();
            assert!(stores.pods.upsert(pod, read));
            started.elapsed()
        };
        for round in 0..rounds {
            let started = std::time::Instant::now();
            let snapshot = stores.snapshot();
            locked += started.elapsed();
            let started = std::time::Instant::now();
            let _ = pass(&snapshot);
            judged += started.elapsed();
            let at = round * 400;
            first += update(&mut stores, at);
            again += update(&mut stores, at + 1);
        }
        let rounds = rounds as u32;
        eprintln!(
            "10,000 pods: lock held {:?}, pass {:?}, first update of a chunk during a pass {:?}, \
             next one {:?}",
            locked / rounds,
            judged / rounds,
            first / rounds,
            again / rounds,
        );
    }
}
