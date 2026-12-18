use std::collections::HashSet;
use std::time::{Duration, Instant};

use serde_json::{Value, json};

use super::*;

const NOW: &str = "2026-06-01T12:00:00Z";

fn now() -> Timestamp {
    NOW.parse().unwrap()
}

/// `minutes` before [`NOW`], as the API writes it.
fn ago(minutes: i64) -> String {
    (now() - SignedDuration::from_secs(minutes * 60)).to_string()
}

fn classifier() -> Classifier {
    Classifier::new("cluster-a", now())
}

fn pod_with(phase: &str, init: Value, containers: Value, extra_meta: Value) -> Pod {
    let mut metadata = json!({"name": "p", "namespace": "ns", "uid": "uid-1"});
    if let Value::Object(extra) = extra_meta {
        metadata.as_object_mut().unwrap().extend(extra);
    }
    let spec = json!({
        "initContainers": spec_containers(&init),
        "containers": spec_containers(&containers),
    });
    serde_json::from_value(json!({
        "metadata": metadata,
        "spec": spec,
        "status": {
            "phase": phase,
            "initContainerStatuses": init,
            "containerStatuses": containers,
        },
    }))
    .unwrap()
}

/// Spec entries, with no restart settings of their own, for a list of container statuses.
fn spec_containers(statuses: &Value) -> Vec<Value> {
    let statuses = statuses.as_array().unwrap();
    statuses
        .iter()
        .map(|s| json!({"name": s["name"]}))
        .collect()
}

fn status(restarts: i32, state: Value, last: Value) -> Value {
    json!({
        "name": "c", "image": "i", "imageID": "", "ready": false,
        "restartCount": restarts, "state": state, "lastState": last,
    })
}

fn waiting(reason: &str) -> Value {
    json!({"waiting": {"reason": reason}})
}

fn running(started_minutes_ago: i64) -> Value {
    json!({"running": {"startedAt": ago(started_minutes_ago)}})
}

fn ended(reason: &str, code: i32, started_minutes_ago: i64, finished_minutes_ago: i64) -> Value {
    json!({"terminated": {
        "reason": reason, "exitCode": code,
        "startedAt": ago(started_minutes_ago), "finishedAt": ago(finished_minutes_ago),
    }})
}

fn none() -> Value {
    json!({})
}

fn pod_problems(pod: &Pod) -> Vec<Problem> {
    outage_problems([pod])
}

/// The problems of `pods` with the ReplicaSets stated as unreadable.
fn outage_problems<'a>(pods: impl IntoIterator<Item = &'a Pod>) -> Vec<Problem> {
    classifier().pods_with_replica_sets(pods, &ReplicaSetIndex::unavailable())
}

#[test]
fn containers_are_classified() {
    use ProblemKind::{CrashLoop, OomKilled};
    use ProblemReason as R;
    type Expected = Option<(ProblemKind, ProblemReason)>;
    let looping = Some((CrashLoop, R::CrashLoopBackOff));
    let oom_loop = Some((CrashLoop, R::OomKilled));
    let oom = Some((OomKilled, R::OomKilled));
    let cases: Vec<(&str, &str, Value, Expected)> = vec![
        (
            "starting normally",
            "Pending",
            status(0, waiting("ContainerCreating"), none()),
            None,
        ),
        ("healthy", "Running", status(0, running(30), none()), None),
        (
            "first crashes are not yet a loop",
            "Running",
            status(2, waiting("CrashLoopBackOff"), ended("Error", 1, 2, 1)),
            None,
        ),
        (
            "back-off at the restart threshold",
            "Running",
            status(3, waiting("CrashLoopBackOff"), ended("Error", 1, 2, 1)),
            looping,
        ),
        (
            "back-off with no timing still trusts the kubelet",
            "Running",
            status(5, waiting("CrashLoopBackOff"), none()),
            looping,
        ),
        (
            "back-off after a long healthy run is a one-off",
            "Running",
            status(9, waiting("CrashLoopBackOff"), ended("Error", 1, 600, 0)),
            None,
        ),
        (
            "short run between back-offs stays a loop",
            "Running",
            status(6, running(1), ended("Error", 1, 3, 2)),
            looping,
        ),
        (
            "just exited stays a loop",
            "Running",
            status(6, ended("Error", 1, 2, 0), ended("Error", 1, 5, 4)),
            looping,
        ),
        (
            "run past the stable period has recovered",
            "Running",
            status(6, running(11), ended("Error", 1, 13, 12)),
            None,
        ),
        (
            "restart after a long run is not a loop",
            "Running",
            status(40, running(1), ended("Error", 1, 9000, 2)),
            None,
        ),
        (
            "start long after the last exit is not the same loop",
            "Running",
            status(6, running(1), ended("Error", 1, 180, 179)),
            None,
        ),
        (
            "start at the longest restart gap stays a loop",
            "Running",
            status(6, running(1), ended("Error", 1, 8, 7)),
            looping,
        ),
        (
            "start just past the longest restart gap is not a loop",
            "Running",
            status(6, running(1), ended("Error", 1, 9, 8)),
            None,
        ),
        (
            "one exit after a long healthy run is not a loop",
            "Running",
            status(6, ended("Error", 1, 2, 0), ended("Error", 1, 600, 3)),
            None,
        ),
        (
            "one exit long after the previous run is not a loop",
            "Running",
            status(6, ended("Error", 1, 2, 0), ended("Error", 1, 200, 199)),
            None,
        ),
        (
            "one exit with no previous run on record is not a loop",
            "Running",
            status(6, ended("Error", 1, 2, 0), none()),
            None,
        ),
        (
            "other waiting reasons are not a loop",
            "Running",
            status(6, waiting("ContainerCreating"), ended("Error", 1, 3, 2)),
            None,
        ),
        (
            "an OOM loop is one problem",
            "Running",
            status(
                6,
                waiting("CrashLoopBackOff"),
                ended("OOMKilled", 137, 2, 1),
            ),
            oom_loop,
        ),
        (
            "recent OOM kill, recovered",
            "Running",
            status(1, running(5), ended("OOMKilled", 137, 60, 6)),
            oom,
        ),
        (
            "OOM kill just inside the window",
            "Running",
            status(1, running(59), ended("OOMKilled", 137, 90, 59)),
            oom,
        ),
        (
            "OOM kill past the window is history",
            "Running",
            status(1, running(60), ended("OOMKilled", 137, 90, 60)),
            None,
        ),
        (
            "OOM kill with no time is not reported",
            "Running",
            status(
                1,
                running(5),
                json!({"terminated": {"reason": "OOMKilled", "exitCode": 137}}),
            ),
            None,
        ),
        (
            "a clean run after an OOM kill hides the old one",
            "Running",
            status(
                1,
                ended("Completed", 0, 5, 1),
                ended("OOMKilled", 137, 9, 8),
            ),
            None,
        ),
        (
            "failed pod whose final run was OOM killed",
            "Failed",
            status(0, ended("OOMKilled", 137, 9, 8), none()),
            oom,
        ),
        (
            "failed pod will not loop again",
            "Failed",
            status(6, ended("Error", 1, 3, 2), ended("Error", 1, 6, 5)),
            None,
        ),
        (
            "failed pod ignores an OOM in an earlier attempt",
            "Failed",
            status(1, ended("Error", 1, 3, 2), ended("OOMKilled", 137, 6, 5)),
            None,
        ),
        (
            "succeeded pod ignores an earlier OOM",
            "Succeeded",
            status(
                1,
                ended("Completed", 0, 3, 2),
                ended("OOMKilled", 137, 6, 5),
            ),
            None,
        ),
    ];
    for (name, phase, container, expected) in cases {
        let pod = pod_with(phase, json!([]), json!([container]), none());
        let got: Vec<_> = pod_problems(&pod)
            .iter()
            .map(|p| (p.kind(), p.reason.unwrap()))
            .collect();
        assert_eq!(got, expected.into_iter().collect::<Vec<_>>(), "{name}");
    }
}

#[test]
fn init_containers_are_only_problems_when_they_fail() {
    let cases = [
        (
            "still running",
            status(0, running(1), none()),
            waiting("PodInitializing"),
            0,
        ),
        (
            "finished after retries",
            status(4, ended("Completed", 0, 2, 1), ended("Error", 1, 4, 3)),
            running(1),
            0,
        ),
        (
            "crash-looping",
            status(4, waiting("CrashLoopBackOff"), ended("Error", 1, 3, 2)),
            waiting("PodInitializing"),
            1,
        ),
    ];
    for (name, init, main_state, expected) in cases {
        let main = status(0, main_state, none());
        let pod = pod_with("Pending", json!([init]), json!([main]), none());
        assert_eq!(pod_problems(&pod).len(), expected, "{name}");
    }
}

/// A running pod whose container `c` has just exited with `code` after earlier restarts.
fn exited_pod(pod_policy: Option<&str>, container: Value, code: i32) -> Pod {
    let exited = status(6, ended("Error", code, 2, 0), ended("Error", 42, 5, 4));
    let mut pod = pod_with("Running", json!([]), json!([exited]), none());
    let mut spec = json!({"containers": [container]});
    if let Some(policy) = pod_policy {
        spec["restartPolicy"] = json!(policy);
    }
    pod.spec = Some(serde_json::from_value(spec).unwrap());
    pod
}

fn exit_rule(action: &str, operator: &str, values: &[i32]) -> Value {
    json!({"action": action, "exitCodes": {"operator": operator, "values": values}})
}

#[test]
fn a_just_exited_container_is_a_loop_only_if_it_will_restart() {
    let plain = json!({"name": "c"});
    let with_policy = |policy: &str| json!({"name": "c", "restartPolicy": policy});
    let with_rules = |policy: &str, rules: Vec<Value>| json!({"name": "c", "restartPolicy": policy, "restartPolicyRules": rules});
    let restart_on_42 = || vec![exit_rule("Restart", "In", &[42])];
    let cases = [
        ("pod default restarts", None, plain.clone(), 1, true),
        ("pod Always", Some("Always"), plain.clone(), 1, true),
        ("pod OnFailure", Some("OnFailure"), plain.clone(), 1, true),
        ("pod Never", Some("Never"), plain.clone(), 1, false),
        (
            "container Never overrides the pod",
            Some("Always"),
            with_policy("Never"),
            1,
            false,
        ),
        (
            "container Always overrides the pod",
            Some("Never"),
            with_policy("Always"),
            1,
            true,
        ),
        (
            "matching rule restarts",
            Some("Never"),
            with_rules("Never", restart_on_42()),
            42,
            true,
        ),
        (
            "unmatched rule falls back to Never",
            Some("Never"),
            with_rules("Never", restart_on_42()),
            1,
            false,
        ),
        (
            "unmatched rule falls back to OnFailure",
            Some("Never"),
            with_rules("OnFailure", restart_on_42()),
            1,
            true,
        ),
        (
            "NotIn matches other codes",
            Some("Never"),
            with_rules("Never", vec![exit_rule("Restart", "NotIn", &[42])]),
            1,
            true,
        ),
        (
            "NotIn does not match a listed code",
            Some("Never"),
            with_rules("Never", vec![exit_rule("Restart", "NotIn", &[1])]),
            1,
            false,
        ),
        (
            "matching RestartAllContainers rule restarts",
            Some("Never"),
            with_rules("Never", vec![exit_rule("RestartAllContainers", "In", &[1])]),
            1,
            true,
        ),
        (
            "unmatched RestartAllContainers rule falls back to Never",
            Some("Never"),
            with_rules(
                "Never",
                vec![exit_rule("RestartAllContainers", "In", &[42])],
            ),
            1,
            false,
        ),
        (
            "first matching rule wins",
            Some("Always"),
            with_rules(
                "Always",
                vec![
                    exit_rule("Unknown", "In", &[1]),
                    exit_rule("Restart", "In", &[1]),
                ],
            ),
            1,
            false,
        ),
        (
            "unknown operator is not a clear restart",
            Some("Always"),
            with_rules("Always", vec![exit_rule("Restart", "Unknown", &[1])]),
            1,
            false,
        ),
        (
            "rule without exit codes is not a clear restart",
            Some("Always"),
            with_rules("Always", vec![json!({"action": "Restart"})]),
            1,
            false,
        ),
        (
            "unknown policy is not a clear restart",
            None,
            with_policy("Sometimes"),
            1,
            false,
        ),
        (
            "container missing from the spec",
            Some("Always"),
            json!({"name": "other"}),
            1,
            false,
        ),
    ];
    for (name, pod_policy, container, code, expected) in cases {
        let pod = exited_pod(pod_policy, container, code);
        let looping = pod_problems(&pod)
            .iter()
            .any(|p| p.kind() == ProblemKind::CrashLoop);
        assert_eq!(looping, expected, "{name}");
    }
}

#[test]
fn a_just_exited_container_without_a_spec_is_not_a_loop() {
    let mut pod = exited_pod(Some("Always"), json!({"name": "c"}), 1);
    pod.spec = None;
    assert!(pod_problems(&pod).is_empty());
}

#[test]
fn a_restartable_init_container_uses_its_own_policy() {
    let exited = status(6, ended("Error", 1, 2, 0), ended("Error", 1, 5, 4));
    let main = json!({"name": "main", "image": "i", "imageID": "", "ready": true,
        "restartCount": 0, "state": running(30)});
    let mut pod = pod_with("Running", json!([exited]), json!([main]), none());
    pod.spec = Some(
        serde_json::from_value(json!({
            "restartPolicy": "Never",
            "initContainers": [{"name": "c", "restartPolicy": "Always"}],
            "containers": [{"name": "main"}],
        }))
        .unwrap(),
    );
    let problems = pod_problems(&pod);
    assert_eq!(problems.len(), 1);
    assert_eq!(problems[0].kind(), ProblemKind::CrashLoop);
}

#[test]
fn ephemeral_containers_report_only_their_own_oom_kill() {
    let cases = [
        (
            "recent OOM kill",
            status(0, ended("OOMKilled", 137, 9, 8), none()),
            Some(ProblemKind::OomKilled),
        ),
        (
            "old OOM kill",
            status(0, ended("OOMKilled", 137, 90, 61), none()),
            None,
        ),
        (
            "a failure is never a crash loop",
            status(6, ended("Error", 1, 2, 0), ended("Error", 1, 5, 4)),
            None,
        ),
        (
            "a back-off is never a crash loop",
            status(6, waiting("CrashLoopBackOff"), ended("Error", 1, 3, 2)),
            None,
        ),
        (
            "only the current state counts",
            status(1, running(1), ended("OOMKilled", 137, 9, 8)),
            None,
        ),
    ];
    for (name, mut ephemeral, expected) in cases {
        ephemeral["name"] = json!("debug");
        let main = status(0, running(30), none());
        let mut pod = pod_with("Running", json!([]), json!([main]), none());
        pod.status.as_mut().unwrap().ephemeral_container_statuses =
            Some(vec![serde_json::from_value(ephemeral).unwrap()]);
        let problems = pod_problems(&pod);
        assert_eq!(
            problems.iter().map(Problem::kind).next(),
            expected,
            "{name}"
        );
        if expected.is_some() {
            let ProblemSubject::Container { container, .. } = &problems[0].id.subject else {
                panic!("{name}: not a container");
            };
            assert_eq!(container, "debug", "{name}");
        }
    }
}

#[test]
fn a_deleting_pod_has_no_problems() {
    let container = status(6, waiting("CrashLoopBackOff"), ended("Error", 1, 3, 2));
    let pod = pod_with(
        "Running",
        json!([]),
        json!([container]),
        json!({"deletionTimestamp": ago(1)}),
    );
    assert!(pod_problems(&pod).is_empty());
}

fn node(created_minutes_ago: i64, ready: Option<(&str, &str, i64)>, deleting: bool) -> Node {
    let conditions: Vec<Value> = ready
        .map(|(status, reason, minutes)| {
            json!({"type": "Ready", "status": status, "reason": reason,
                   "lastTransitionTime": ago(minutes)})
        })
        .into_iter()
        .collect();
    let mut metadata = json!({
        "name": "n", "uid": "node-uid", "creationTimestamp": ago(created_minutes_ago),
    });
    if deleting {
        metadata["deletionTimestamp"] = json!(ago(1));
    }
    serde_json::from_value(json!({"metadata": metadata, "status": {"conditions": conditions}}))
        .unwrap()
}

#[test]
fn nodes_are_classified() {
    use ProblemReason as R;
    let cases = [
        (
            "ready",
            node(900, Some(("True", "KubeletReady", 800)), false),
            None,
        ),
        (
            "joining",
            node(5, Some(("False", "KubeletNotReady", 5)), false),
            None,
        ),
        ("joining with no condition yet", node(1, None, false), None),
        (
            "brief blip",
            node(900, Some(("False", "KubeletNotReady", 1)), false),
            None,
        ),
        (
            "not ready past the grace",
            node(900, Some(("False", "KubeletNotReady", 2)), false),
            Some(Some(R::KubeletNotReady)),
        ),
        (
            "stopped reporting",
            node(900, Some(("Unknown", "NodeStatusUnknown", 5)), false),
            Some(Some(R::NodeStatusUnknown)),
        ),
        (
            "an unknown reason is dropped",
            node(900, Some(("False", "SomethingCustom", 5)), false),
            Some(None),
        ),
        (
            "no condition past joining",
            node(900, None, false),
            Some(None),
        ),
        (
            "deleting",
            node(900, Some(("False", "KubeletNotReady", 5)), true),
            None,
        ),
    ];
    for (name, node, expected) in cases {
        let got = classifier().node(&node);
        assert_eq!(got.as_ref().map(|p| p.reason), expected, "{name}");
        if let Some(problem) = got {
            assert_eq!(problem.kind(), ProblemKind::NodeNotReady, "{name}");
        }
    }
}

fn job(conditions: Value, deleting: bool) -> Job {
    let mut metadata = json!({"name": "j", "namespace": "ns", "uid": "job-uid"});
    if deleting {
        metadata["deletionTimestamp"] = json!(ago(1));
    }
    serde_json::from_value(json!({"metadata": metadata, "status": {"conditions": conditions}}))
        .unwrap()
}

fn job_condition(type_: &str, status: &str, reason: &str) -> Value {
    json!({"type": type_, "status": status, "reason": reason, "lastTransitionTime": ago(5)})
}

#[test]
fn jobs_are_classified() {
    use ProblemReason as R;
    let failed = |reason| json!([job_condition("Failed", "True", reason)]);
    let cases = [
        ("running", job(json!([]), false), None),
        (
            "completed",
            job(
                json!([job_condition("Complete", "True", "CompletionsReached")]),
                false,
            ),
            None,
        ),
        (
            "still stopping its pods",
            job(
                json!([job_condition(
                    "FailureTarget",
                    "True",
                    "BackoffLimitExceeded"
                )]),
                false,
            ),
            None,
        ),
        (
            "failed condition not true",
            job(
                json!([job_condition("Failed", "False", "BackoffLimitExceeded")]),
                false,
            ),
            None,
        ),
        (
            "out of retries",
            job(failed("BackoffLimitExceeded"), false),
            Some(Some(R::BackoffLimitExceeded)),
        ),
        (
            "past its deadline",
            job(failed("DeadlineExceeded"), false),
            Some(Some(R::DeadlineExceeded)),
        ),
        (
            "pod failure policy",
            job(failed("PodFailurePolicy"), false),
            Some(Some(R::PodFailurePolicy)),
        ),
        (
            "failed indexes",
            job(failed("FailedIndexes"), false),
            Some(Some(R::FailedIndexes)),
        ),
        (
            "too many failed indexes",
            job(failed("MaxFailedIndexesExceeded"), false),
            Some(Some(R::MaxFailedIndexesExceeded)),
        ),
        (
            "an unknown reason is dropped",
            job(failed("Custom"), false),
            Some(None),
        ),
        ("deleting", job(failed("BackoffLimitExceeded"), true), None),
    ];
    for (name, job, expected) in cases {
        let got = classifier().job(&job);
        assert_eq!(got.as_ref().map(|p| p.reason), expected, "{name}");
        if let Some(problem) = got {
            assert_eq!(problem.kind(), ProblemKind::JobFailed, "{name}");
            assert_eq!(problem.since, Some(now() - SignedDuration::from_secs(300)));
        }
    }
}

fn crash_looping_pod(uid: &str, restarts: i32, finished_minutes_ago: i64) -> Pod {
    let last = ended("Error", 1, finished_minutes_ago + 1, finished_minutes_ago);
    pod_with(
        "Running",
        json!([]),
        json!([status(restarts, waiting("CrashLoopBackOff"), last)]),
        json!({"uid": uid}),
    )
}

#[test]
fn identity_survives_restarts_and_changes_with_the_object() {
    let first = pod_problems(&crash_looping_pod("uid-1", 3, 5)).remove(0);
    let later = pod_problems(&crash_looping_pod("uid-1", 9, 1)).remove(0);
    assert_eq!(first.id, later.id, "restarts and times are not identity");
    assert_ne!(first.since, later.since);

    let recreated = pod_problems(&crash_looping_pod("uid-2", 3, 5)).remove(0);
    assert_ne!(first.id, recreated.id, "a recreated pod is a new problem");

    let mut other_cluster = Vec::new();
    Classifier::new("cluster-b", now()).pod_with_replica_sets(
        &crash_looping_pod("uid-1", 3, 5),
        &ReplicaSetIndex::unavailable(),
        &mut other_cluster,
    );
    assert_ne!(
        first.id, other_cluster[0].id,
        "the cluster is part of identity"
    );
    assert_eq!(&*other_cluster[0].id.cluster, "cluster-b");
}

#[test]
fn a_loop_keeps_its_identity_through_its_short_runs() {
    let backing_off = pod_with(
        "Running",
        json!([]),
        json!([status(
            5,
            waiting("CrashLoopBackOff"),
            ended("Error", 1, 4, 3)
        )]),
        none(),
    );
    let between = pod_with(
        "Running",
        json!([]),
        json!([status(6, running(1), ended("Error", 1, 4, 3))]),
        none(),
    );
    assert_eq!(
        pod_problems(&backing_off)[0].id,
        pod_problems(&between)[0].id
    );
}

#[test]
fn a_notifier_can_tell_new_reported_and_returned_problems_apart() {
    let ids = |pods: &[&Pod]| -> HashSet<ProblemId> {
        outage_problems(pods.iter().copied())
            .into_iter()
            .map(|p| p.id)
            .collect()
    };
    let broken = crash_looping_pod("uid-1", 4, 2);
    let healthy = pod_with(
        "Running",
        json!([]),
        json!([status(4, running(30), none())]),
        none(),
    );
    let first = ids(&[&broken]);
    let again = ids(&[&broken]);
    let cleared = ids(&[&healthy]);
    let returned = ids(&[&broken]);
    assert_eq!(first.len(), 1);
    assert_eq!(first, again, "already reported");
    assert!(cleared.is_empty(), "cleared");
    assert_eq!(first, returned, "came back under the same id");
}

#[test]
fn text_never_carries_server_messages() {
    const SECRET: &str = "token=hunter2";
    let container = json!({
        "name": "c", "image": "i", "imageID": "", "ready": false, "restartCount": 6,
        "state": {"waiting": {"reason": "CrashLoopBackOff", "message": SECRET}},
        "lastState": {"terminated": {"reason": "OOMKilled", "exitCode": 137, "message": SECRET,
            "startedAt": ago(3), "finishedAt": ago(2)}},
    });
    let pod = pod_with("Running", json!([]), json!([container]), none());
    let not_ready: Node = serde_json::from_value(json!({
        "metadata": {"name": "n"},
        "status": {"conditions": [{"type": "Ready", "status": "False",
            "reason": SECRET, "message": SECRET, "lastTransitionTime": ago(9)}]},
    }))
    .unwrap();
    let failed: Job = serde_json::from_value(json!({
        "metadata": {"name": "j", "namespace": "ns"},
        "status": {"conditions": [{"type": "Failed", "status": "True",
            "reason": SECRET, "message": SECRET}]},
    }))
    .unwrap();

    let mut problems = pod_problems(&pod);
    problems.extend(classifier().node(&not_ready));
    problems.extend(classifier().job(&failed));
    assert_eq!(problems.len(), 3);
    for problem in problems {
        let printed = format!("{problem:?} {}", problem.summary());
        assert!(!printed.contains(SECRET), "{printed}");
    }
}

#[test]
fn severity_follows_the_kind() {
    assert!(ProblemSeverity::Critical > ProblemSeverity::Warning);
    for (kind, severity) in [
        (ProblemKind::CrashLoop, ProblemSeverity::Critical),
        (ProblemKind::NodeNotReady, ProblemSeverity::Critical),
        (ProblemKind::OomKilled, ProblemSeverity::Warning),
        (ProblemKind::JobFailed, ProblemSeverity::Warning),
        (ProblemKind::ImagePull, ProblemSeverity::Critical),
        (ProblemKind::WorkloadShort, ProblemSeverity::Warning),
    ] {
        assert_eq!(kind.severity(), severity, "{kind:?}");
    }
}

#[test]
fn reasons_keep_their_kubernetes_spelling() {
    for (name, reason) in [
        ("BackoffLimitExceeded", ProblemReason::BackoffLimitExceeded),
        ("DeadlineExceeded", ProblemReason::DeadlineExceeded),
        ("PodFailurePolicy", ProblemReason::PodFailurePolicy),
        ("FailedIndexes", ProblemReason::FailedIndexes),
        (
            "MaxFailedIndexesExceeded",
            ProblemReason::MaxFailedIndexesExceeded,
        ),
    ] {
        assert_eq!(ProblemReason::of_job(Some(name)), Some(reason));
        assert_eq!(reason.as_str(), name);
    }
    for (name, reason) in [
        ("KubeletNotReady", ProblemReason::KubeletNotReady),
        ("NodeStatusUnknown", ProblemReason::NodeStatusUnknown),
    ] {
        assert_eq!(ProblemReason::of_node(Some(name)), Some(reason));
        assert_eq!(reason.as_str(), name);
    }
    for (name, reason) in [
        ("ErrImagePull", ProblemReason::ErrImagePull),
        ("ImagePullBackOff", ProblemReason::ImagePullBackOff),
        ("InvalidImageName", ProblemReason::InvalidImageName),
        ("ErrImageNeverPull", ProblemReason::ErrImageNeverPull),
        ("RegistryUnavailable", ProblemReason::RegistryUnavailable),
        (
            "SignatureValidationFailed",
            ProblemReason::SignatureValidationFailed,
        ),
    ] {
        assert_eq!(ProblemReason::of_image_pull(Some(name)), Some(reason));
        assert_eq!(reason.as_str(), name);
    }
    assert_eq!(
        ProblemReason::ProgressDeadlineExceeded.as_str(),
        "ProgressDeadlineExceeded"
    );
    assert_eq!(
        ProblemReason::MinimumReplicasUnavailable.as_str(),
        "MinimumReplicasUnavailable"
    );
    assert_eq!(ProblemReason::CrashLoopBackOff.as_str(), "CrashLoopBackOff");
    assert_eq!(ProblemReason::OomKilled.as_str(), "OOMKilled");
}

fn aged_pod(phase: &str, created_seconds_ago: i64, container: Value) -> Pod {
    let created = (now() - SignedDuration::from_secs(created_seconds_ago)).to_string();
    pod_with(
        phase,
        json!([]),
        json!([container]),
        json!({"creationTimestamp": created}),
    )
}

#[test]
fn image_pull_failures_are_classified() {
    use ProblemReason as R;
    let cases: Vec<(&str, &str, i64, Value, Option<ProblemReason>)> = vec![
        (
            "failed pull past the grace",
            "Pending",
            60,
            status(0, waiting("ErrImagePull"), none()),
            Some(R::ErrImagePull),
        ),
        (
            "back-off past the grace",
            "Pending",
            600,
            status(0, waiting("ImagePullBackOff"), none()),
            Some(R::ImagePullBackOff),
        ),
        (
            "failed pull inside the grace may still clear",
            "Pending",
            59,
            status(0, waiting("ErrImagePull"), none()),
            None,
        ),
        (
            "back-off inside the grace may still clear",
            "Pending",
            59,
            status(0, waiting("ImagePullBackOff"), none()),
            None,
        ),
        (
            "an invalid name cannot clear, so it has no grace",
            "Pending",
            1,
            status(0, waiting("InvalidImageName"), none()),
            Some(R::InvalidImageName),
        ),
        (
            "an image that may not be pulled and is missing",
            "Pending",
            60,
            status(0, waiting("ErrImageNeverPull"), none()),
            Some(R::ErrImageNeverPull),
        ),
        (
            "an unavailable registry",
            "Pending",
            60,
            status(0, waiting("RegistryUnavailable"), none()),
            Some(R::RegistryUnavailable),
        ),
        (
            "a failed signature check",
            "Pending",
            60,
            status(0, waiting("SignatureValidationFailed"), none()),
            Some(R::SignatureValidationFailed),
        ),
        (
            "a missing image may still be loaded inside the grace",
            "Pending",
            59,
            status(0, waiting("ErrImageNeverPull"), none()),
            None,
        ),
        (
            "an unavailable registry may still clear inside the grace",
            "Pending",
            59,
            status(0, waiting("RegistryUnavailable"), none()),
            None,
        ),
        (
            "a failed signature check may still clear inside the grace",
            "Pending",
            59,
            status(0, waiting("SignatureValidationFailed"), none()),
            None,
        ),
        (
            "a pull still running is not a failure",
            "Pending",
            30,
            status(0, waiting("ContainerCreating"), none()),
            None,
        ),
        (
            "a failed pod will not pull again",
            "Failed",
            600,
            status(0, waiting("ImagePullBackOff"), none()),
            None,
        ),
        (
            "the current pull failure outranks an earlier OOM kill",
            "Running",
            600,
            status(
                1,
                waiting("ImagePullBackOff"),
                ended("OOMKilled", 137, 9, 8),
            ),
            Some(R::ImagePullBackOff),
        ),
    ];
    for (name, phase, age, container, expected) in cases {
        let problems = pod_problems(&aged_pod(phase, age, container));
        let got: Vec<_> = problems.iter().map(|p| (p.kind(), p.reason)).collect();
        let want: Vec<_> = expected
            .map(|reason| (ProblemKind::ImagePull, Some(reason)))
            .into_iter()
            .collect();
        assert_eq!(got, want, "{name}");
    }
}

#[test]
fn a_pull_running_past_the_threshold_is_stuck_pending_not_a_pull_failure() {
    let pod = aged_pod(
        "Pending",
        600,
        status(0, waiting("ContainerCreating"), none()),
    );
    let kinds: Vec<_> = pod_problems(&pod).iter().map(Problem::kind).collect();
    assert_eq!(kinds, [ProblemKind::PodPending]);
}

#[test]
fn an_image_pull_keeps_its_identity_between_retries() {
    let failed = aged_pod("Pending", 600, status(0, waiting("ErrImagePull"), none()));
    let backing_off = aged_pod(
        "Pending",
        600,
        status(0, waiting("ImagePullBackOff"), none()),
    );
    assert_eq!(
        pod_problems(&failed)[0].id,
        pod_problems(&backing_off)[0].id
    );
}

#[test]
fn a_debug_container_with_a_bad_image_is_not_a_problem() {
    let mut pod = aged_pod("Running", 600, status(0, running(5), none()));
    let debug = serde_json::from_value(status(0, waiting("ImagePullBackOff"), none())).unwrap();
    pod.status.as_mut().unwrap().ephemeral_container_statuses = Some(vec![debug]);
    assert!(pod_problems(&pod).is_empty());
}

/// An object created an hour before [`NOW`], with `extra` merged into its metadata.
fn workload_meta(extra: Value) -> Value {
    let mut meta = json!({
        "name": "w", "namespace": "ns", "uid": "uid-w", "generation": 2,
        "creationTimestamp": ago(60),
    });
    meta.as_object_mut()
        .unwrap()
        .extend(extra.as_object().unwrap().clone());
    meta
}

fn condition(type_: &str, status: &str, reason: &str, minutes_ago: i64) -> Value {
    json!({"type": type_, "status": status, "reason": reason, "lastTransitionTime": ago(minutes_ago)})
}

fn deployment(
    meta: Value,
    spec: Value,
    available: i32,
    updated: i32,
    conditions: Value,
) -> Deployment {
    let mut full_spec = json!({"selector": {}, "template": {}});
    full_spec
        .as_object_mut()
        .unwrap()
        .extend(spec.as_object().unwrap().clone());
    serde_json::from_value(json!({
        "metadata": workload_meta(meta),
        "spec": full_spec,
        "status": {
            "observedGeneration": 2, "availableReplicas": available,
            "updatedReplicas": updated, "conditions": conditions,
        },
    }))
    .unwrap()
}

#[test]
fn deployments_are_classified() {
    use ProblemReason as R;
    let settled = condition("Progressing", "True", "NewReplicaSetAvailable", 30);
    let rolling = condition("Progressing", "True", "ReplicaSetUpdated", 1);
    let stalled = condition("Progressing", "False", "ProgressDeadlineExceeded", 3);
    let down = condition("Available", "False", "MinimumReplicasUnavailable", 3);
    let just_down = condition("Available", "False", "MinimumReplicasUnavailable", 1);
    let up = condition("Available", "True", "MinimumReplicasAvailable", 30);
    let three = json!({"replicas": 3});
    type Case = (
        &'static str,
        Value,
        Value,
        i32,
        i32,
        Value,
        Option<Option<ProblemReason>>,
    );
    let cases: Vec<Case> = vec![
        (
            "healthy",
            none(),
            three.clone(),
            3,
            3,
            json!([settled, up]),
            None,
        ),
        (
            "settled and down past the grace",
            none(),
            three.clone(),
            1,
            3,
            json!([settled, down]),
            Some(Some(R::MinimumReplicasUnavailable)),
        ),
        (
            "settled and only just down",
            none(),
            three.clone(),
            1,
            3,
            json!([settled, just_down]),
            None,
        ),
        (
            "short within maxUnavailable stays available",
            none(),
            json!({"replicas": 100}),
            90,
            100,
            json!([settled, up]),
            None,
        ),
        (
            "a rollout is moving, even with Available false",
            none(),
            three.clone(),
            1,
            1,
            json!([rolling, down]),
            None,
        ),
        (
            "a stalled rollout is reported",
            none(),
            three.clone(),
            2,
            1,
            json!([stalled, up]),
            Some(Some(R::ProgressDeadlineExceeded)),
        ),
        (
            "a rollout stopped by a create error is reported once down",
            none(),
            three.clone(),
            1,
            1,
            json!([
                condition("Progressing", "False", "ReplicaSetCreateError", 5),
                down
            ]),
            Some(Some(R::MinimumReplicasUnavailable)),
        ),
        (
            "a stalled rollout that has caught up is not",
            none(),
            three.clone(),
            3,
            3,
            json!([stalled, up]),
            None,
        ),
        (
            "paused mid-rollout",
            none(),
            json!({"replicas": 3, "paused": true}),
            1,
            1,
            json!([stalled, down]),
            None,
        ),
        (
            "scaled to zero",
            none(),
            json!({"replicas": 0}),
            0,
            0,
            json!([settled, down]),
            None,
        ),
        (
            "replicas defaults to one",
            none(),
            json!({}),
            0,
            1,
            json!([settled, down]),
            Some(Some(R::MinimumReplicasUnavailable)),
        ),
        (
            "no progress deadline, mid-rollout",
            none(),
            three.clone(),
            1,
            1,
            json!([down]),
            None,
        ),
        (
            "no progress deadline, settled",
            none(),
            three.clone(),
            1,
            3,
            json!([down]),
            Some(Some(R::MinimumReplicasUnavailable)),
        ),
        (
            "the controller has not seen the new spec",
            json!({"generation": 3}),
            three.clone(),
            1,
            3,
            json!([settled, down]),
            None,
        ),
        (
            "first start",
            json!({"creationTimestamp": ago(4)}),
            three.clone(),
            1,
            3,
            json!([settled, down]),
            None,
        ),
        (
            "deleting",
            json!({"deletionTimestamp": ago(1)}),
            three.clone(),
            1,
            3,
            json!([settled, down]),
            None,
        ),
    ];
    for (name, meta, spec, available, updated, conditions, expected) in cases {
        let object = deployment(meta, spec, available, updated, conditions);
        let got = classifier().deployment(&object);
        assert_eq!(got.as_ref().map(|p| p.reason), expected, "{name}");
        if let Some(problem) = got {
            assert_eq!(problem.kind(), ProblemKind::WorkloadShort, "{name}");
        }
    }
}

#[test]
fn a_stalled_rollout_is_judged_by_its_new_replicas() {
    let stalled = || {
        json!([condition(
            "Progressing",
            "False",
            "ProgressDeadlineExceeded",
            3
        )])
    };
    let rolling = json!([condition("Progressing", "True", "ReplicaSetUpdated", 1)]);
    // (name, conditions, total, available, updated, reported)
    let cases = [
        (
            "old pods still serve every replica",
            stalled(),
            4,
            3,
            1,
            true,
        ),
        (
            "new pods are up but an old one remains",
            stalled(),
            4,
            3,
            3,
            true,
        ),
        (
            "every replica is new and available",
            stalled(),
            3,
            3,
            3,
            false,
        ),
        ("scaling down after catching up", stalled(), 5, 5, 5, false),
        (
            "a moving rollout with old pods serving",
            rolling,
            4,
            3,
            1,
            false,
        ),
    ];
    for (name, conditions, total, available, updated, expected) in cases {
        let mut object = deployment(
            none(),
            json!({"replicas": 3}),
            available,
            updated,
            conditions,
        );
        object.status.as_mut().unwrap().replicas = Some(total);
        let got = classifier().deployment(&object);
        assert_eq!(got.is_some(), expected, "{name}");
        if let Some(problem) = got {
            assert_eq!(
                problem.reason,
                Some(ProblemReason::ProgressDeadlineExceeded),
                "{name}"
            );
        }
    }
}

fn stateful_set(meta: Value, spec: Value, status: Value) -> StatefulSet {
    let mut full_spec = json!({"selector": {}, "serviceName": "s", "template": {}});
    full_spec
        .as_object_mut()
        .unwrap()
        .extend(spec.as_object().unwrap().clone());
    let mut full_status = json!({
        "observedGeneration": 2, "replicas": 3, "readyReplicas": 1, "updatedReplicas": 3,
        "currentRevision": "r1", "updateRevision": "r1",
    });
    full_status
        .as_object_mut()
        .unwrap()
        .extend(status.as_object().unwrap().clone());
    serde_json::from_value(json!({
        "metadata": workload_meta(meta),
        "spec": full_spec,
        "status": full_status,
    }))
    .unwrap()
}

#[test]
fn stateful_sets_are_classified() {
    let three = || json!({"replicas": 3});
    let new_revision = || json!({"updateRevision": "r2", "updatedReplicas": 1});
    let partitioned = json!({"replicas": 3, "updateStrategy": {
        "type": "RollingUpdate", "rollingUpdate": {"partition": 2},
    }});
    let on_delete = json!({"replicas": 3, "updateStrategy": {"type": "OnDelete"}});
    let cases: Vec<(&str, Value, Value, Value, bool)> = vec![
        ("settled and short", none(), three(), none(), true),
        (
            "healthy",
            none(),
            three(),
            json!({"readyReplicas": 3}),
            false,
        ),
        ("scaling up", none(), three(), json!({"replicas": 2}), false),
        (
            "every existing pod is ready but the next was not created",
            none(),
            three(),
            json!({"replicas": 2, "readyReplicas": 2}),
            true,
        ),
        (
            "no pod could be created",
            none(),
            three(),
            json!({"replicas": 0, "readyReplicas": 0}),
            true,
        ),
        (
            "a parallel set creates all its pods at once, so a gap is not ordering",
            none(),
            json!({"replicas": 3, "podManagementPolicy": "Parallel"}),
            json!({"replicas": 2}),
            true,
        ),
        (
            "a rollout that is short of a pod is still moving",
            none(),
            three(),
            json!({"replicas": 2, "readyReplicas": 2, "updateRevision": "r2", "updatedReplicas": 1}),
            false,
        ),
        ("rolling out", none(), three(), new_revision(), false),
        (
            "the last replica of a rollout is still starting",
            none(),
            three(),
            json!({"updateRevision": "r2", "updatedReplicas": 3}),
            false,
        ),
        (
            "a partition is done rolling",
            none(),
            partitioned.clone(),
            new_revision(),
            true,
        ),
        (
            "a partition still rolling",
            none(),
            partitioned,
            json!({"updateRevision": "r2", "updatedReplicas": 0}),
            false,
        ),
        (
            "OnDelete is never rolling",
            none(),
            on_delete,
            new_revision(),
            true,
        ),
        (
            "scaled to zero",
            none(),
            json!({"replicas": 0}),
            json!({"replicas": 0, "readyReplicas": 0}),
            false,
        ),
        (
            "stale status",
            json!({"generation": 3}),
            three(),
            none(),
            false,
        ),
        (
            "first start",
            json!({"creationTimestamp": ago(4)}),
            three(),
            none(),
            false,
        ),
        (
            "deleting",
            json!({"deletionTimestamp": ago(1)}),
            three(),
            none(),
            false,
        ),
    ];
    for (name, meta, spec, status, expected) in cases {
        let got = classifier().stateful_set(&stateful_set(meta, spec, status));
        assert_eq!(got.is_some(), expected, "{name}");
    }
}

fn daemon_set(meta: Value, strategy: &str, status: Value) -> DaemonSet {
    let mut full_status = json!({
        "observedGeneration": 2, "desiredNumberScheduled": 3, "currentNumberScheduled": 3,
        "numberReady": 2, "numberMisscheduled": 0, "updatedNumberScheduled": 3,
    });
    full_status
        .as_object_mut()
        .unwrap()
        .extend(status.as_object().unwrap().clone());
    serde_json::from_value(json!({
        "metadata": workload_meta(meta),
        "spec": {"selector": {}, "template": {}, "updateStrategy": {"type": strategy}},
        "status": full_status,
    }))
    .unwrap()
}

#[test]
fn daemon_sets_are_classified() {
    const ROLLING: &str = "RollingUpdate";
    let cases: Vec<(&str, Value, &str, Value, bool)> = vec![
        ("settled and short", none(), ROLLING, none(), true),
        ("healthy", none(), ROLLING, json!({"numberReady": 3}), false),
        (
            "placing on a new node",
            none(),
            ROLLING,
            json!({"currentNumberScheduled": 2, "updatedNumberScheduled": 2, "numberReady": 2}),
            true,
        ),
        (
            "rolling out",
            none(),
            ROLLING,
            json!({"updatedNumberScheduled": 1}),
            false,
        ),
        (
            "rolling out while a node has no pod",
            none(),
            ROLLING,
            json!({"currentNumberScheduled": 2, "updatedNumberScheduled": 1}),
            false,
        ),
        (
            "OnDelete with a node missing a pod",
            none(),
            "OnDelete",
            json!({"currentNumberScheduled": 2, "updatedNumberScheduled": 1}),
            false,
        ),
        (
            "OnDelete is never rolling",
            none(),
            "OnDelete",
            json!({"updatedNumberScheduled": 1}),
            true,
        ),
        (
            "no matching nodes",
            none(),
            ROLLING,
            json!({"desiredNumberScheduled": 0, "currentNumberScheduled": 0, "numberReady": 0}),
            false,
        ),
        (
            "stale status",
            json!({"generation": 3}),
            ROLLING,
            none(),
            false,
        ),
        (
            "first start",
            json!({"creationTimestamp": ago(4)}),
            ROLLING,
            none(),
            false,
        ),
        (
            "deleting",
            json!({"deletionTimestamp": ago(1)}),
            ROLLING,
            none(),
            false,
        ),
    ];
    for (name, meta, strategy, status, expected) in cases {
        let got = classifier().daemon_set(&daemon_set(meta, strategy, status));
        assert_eq!(got.is_some(), expected, "{name}");
        if let Some(problem) = got {
            assert_eq!(problem.hold_down(), Some(WORKLOAD_HOLD_DOWN), "{name}");
        }
    }
}

#[test]
fn only_workloads_without_timestamps_need_a_hold_down() {
    let three = json!({"replicas": 3});
    let set = classifier()
        .stateful_set(&stateful_set(none(), three.clone(), none()))
        .unwrap();
    let daemon = classifier()
        .daemon_set(&daemon_set(none(), "RollingUpdate", none()))
        .unwrap();
    let stalled = json!([condition(
        "Progressing",
        "False",
        "ProgressDeadlineExceeded",
        3
    )]);
    let timed = classifier()
        .deployment(&deployment(none(), three, 1, 1, stalled))
        .unwrap();
    assert_eq!(set.hold_down(), Some(WORKLOAD_HOLD_DOWN));
    assert_eq!(daemon.hold_down(), Some(WORKLOAD_HOLD_DOWN));
    assert_eq!(timed.hold_down(), None);
}

#[test]
fn workload_identity_ignores_counts_and_separates_kinds() {
    let short = stateful_set(none(), json!({"replicas": 3}), none());
    let shorter = stateful_set(none(), json!({"replicas": 3}), json!({"readyReplicas": 0}));
    let recreated = stateful_set(json!({"uid": "uid-new"}), json!({"replicas": 3}), none());
    let id = |set: &StatefulSet| classifier().stateful_set(set).unwrap().id;
    assert_eq!(id(&short), id(&shorter));
    assert_ne!(id(&short), id(&recreated));
    let daemon = classifier().daemon_set(&daemon_set(none(), "RollingUpdate", none()));
    assert_ne!(id(&short), daemon.unwrap().id);
}

#[test]
fn new_kinds_never_carry_server_messages() {
    const SECRET: &str = "token=hunter2";
    let container = json!({
        "name": "c", "image": SECRET, "imageID": "", "ready": false, "restartCount": 0,
        "state": {"waiting": {"reason": "ErrImagePull", "message": SECRET}},
    });
    let pod = aged_pod("Pending", 600, container);
    let stalled = json!([{"type": "Progressing", "status": "False", "message": SECRET,
        "reason": "ProgressDeadlineExceeded", "lastTransitionTime": ago(3)}]);
    let unknown = json!([
        condition("Progressing", "True", "NewReplicaSetAvailable", 30),
        {"type": "Available", "status": "False", "reason": SECRET, "message": SECRET,
            "lastTransitionTime": ago(3)},
    ]);
    let three = json!({"replicas": 3});
    let mut problems = pod_problems(&pod);
    problems.extend(classifier().deployment(&deployment(none(), three.clone(), 1, 1, stalled)));
    problems.extend(classifier().deployment(&deployment(none(), three, 1, 3, unknown)));
    assert_eq!(problems.len(), 3);
    for problem in problems {
        let printed = format!("{problem:?} {}", problem.summary());
        assert!(!printed.contains(SECRET), "{printed}");
    }
}

#[test]
fn ten_thousand_pods_classify_quickly() {
    const PODS: usize = 10_000;
    const BROKEN_EVERY: usize = 10;
    // Far above the few milliseconds this takes, so a loaded CI runner cannot fail it, but low
    // enough to catch a pass that stops being linear.
    const LIMIT: Duration = Duration::from_secs(2);

    let healthy = pod_with(
        "Running",
        json!([]),
        json!([status(0, running(30), none())]),
        none(),
    );
    let broken = crash_looping_pod("uid-broken", 6, 1);
    let pods: Vec<Pod> = (0..PODS)
        .map(|i| {
            let mut pod = if i % BROKEN_EVERY == 0 {
                broken.clone()
            } else {
                healthy.clone()
            };
            pod.metadata.name = Some(format!("p-{i}"));
            pod.metadata.uid = Some(format!("uid-{i}"));
            pod
        })
        .collect();

    let started = Instant::now();
    let problems = outage_problems(&pods);
    let elapsed = started.elapsed();

    assert_eq!(problems.len(), PODS / BROKEN_EVERY);
    let distinct: HashSet<_> = problems.iter().map(|p| &p.id).collect();
    assert_eq!(
        distinct.len(),
        problems.len(),
        "every problem has its own id"
    );
    assert!(elapsed < LIMIT, "took {elapsed:?}");
}

#[test]
fn owners_are_read_from_metadata() {
    type Expected = Option<(&'static str, &'static str, &'static str)>;
    let refs = |api: &str, kind: &str, name: &str, controller: bool| {
        json!([{
            "apiVersion": api, "kind": kind, "name": name, "uid": "u", "controller": controller,
        }])
    };
    let rs = |name: &str| refs("apps/v1", "ReplicaSet", name, true);
    let rs_meta = |name: &str, owners: serde_json::Value| {
        Some(json!({"name": name, "uid": "u", "ownerReferences": owners}))
    };
    let deployment_refs = refs("apps/v1", "Deployment", "web", true);
    let owned_by_deployment = |deployment: &str, rs_name: &str| {
        rs_meta(rs_name, refs("apps/v1", "Deployment", deployment, true))
    };
    let cases: Vec<(&str, serde_json::Value, Option<serde_json::Value>, Expected)> = vec![
        (
            "deployment",
            rs("web-abc12"),
            owned_by_deployment("web", "web-abc12"),
            Some(("apps", "Deployment", "web")),
        ),
        (
            "hyphenated deployment",
            rs("my-web-abc12"),
            owned_by_deployment("my-web", "my-web-abc12"),
            Some(("apps", "Deployment", "my-web")),
        ),
        (
            "no replicaset metadata",
            rs("web-abc12"),
            None,
            Some(("apps", "ReplicaSet", "web-abc12")),
        ),
        (
            "orphaned replicaset",
            rs("web-abc12"),
            rs_meta("web-abc12", json!([])),
            Some(("apps", "ReplicaSet", "web-abc12")),
        ),
        (
            "deployment reference is not the controller",
            rs("web-abc12"),
            rs_meta("web-abc12", refs("apps/v1", "Deployment", "web", false)),
            Some(("apps", "ReplicaSet", "web-abc12")),
        ),
        (
            "replicaset owned by another kind",
            rs("web-abc12"),
            rs_meta("web-abc12", refs("apps/v1", "StatefulSet", "web", true)),
            Some(("apps", "ReplicaSet", "web-abc12")),
        ),
        (
            "metadata of a different replicaset",
            rs("web-abc12"),
            owned_by_deployment("web", "web-other"),
            Some(("apps", "ReplicaSet", "web-abc12")),
        ),
        (
            "same name with another uid",
            rs("web-abc12"),
            Some(json!({"name": "web-abc12", "uid": "new", "ownerReferences": deployment_refs})),
            Some(("apps", "ReplicaSet", "web-abc12")),
        ),
        (
            "same name and uid in another namespace",
            rs("web-abc12"),
            Some(json!({
                "name": "web-abc12", "namespace": "other", "uid": "u",
                "ownerReferences": deployment_refs,
            })),
            Some(("apps", "ReplicaSet", "web-abc12")),
        ),
        (
            "other api group",
            refs("example.io/v1", "ReplicaSet", "web-abc12", true),
            owned_by_deployment("web", "web-abc12"),
            Some(("example.io", "ReplicaSet", "web-abc12")),
        ),
        (
            "statefulset",
            refs("apps/v1", "StatefulSet", "db", true),
            None,
            Some(("apps", "StatefulSet", "db")),
        ),
        (
            "core group",
            refs("v1", "ReplicationController", "rc", true),
            None,
            Some(("", "ReplicationController", "rc")),
        ),
        (
            "not a controller",
            refs("apps/v1", "StatefulSet", "db", false),
            None,
            None,
        ),
        ("no owners", json!([]), None, None),
    ];
    for (case, owners, replica_set, expected) in cases {
        let meta: ObjectMeta = serde_json::from_value(json!({"ownerReferences": owners})).unwrap();
        let replica_set: Option<ObjectMeta> =
            replica_set.map(|rs| serde_json::from_value(rs).unwrap());
        let expected = expected.map(|(group, kind, name)| ProblemOwner {
            group: group.into(),
            kind: kind.into(),
            name: name.into(),
        });
        assert_eq!(
            ProblemOwner::of_meta(&meta, replica_set.as_ref()),
            expected,
            "{case}"
        );
    }
}

/// A crash-looping pod in `namespace` whose controller is ReplicaSet `web-abc12` with `rs_uid`.
fn replica_set_pod(namespace: &str, rs_uid: &str) -> Pod {
    let mut pod = crash_looping_pod("uid-1", CRASH_LOOP_MIN_RESTARTS, 1);
    pod.metadata.namespace = Some(namespace.to_owned());
    pod.metadata.owner_references = serde_json::from_value(json!([{
        "apiVersion": "apps/v1", "kind": "ReplicaSet", "name": "web-abc12",
        "uid": rs_uid, "controller": true,
    }]))
    .unwrap();
    pod
}

fn replica_set_meta(namespace: &str, uid: &str, deployment: &str) -> ObjectMeta {
    serde_json::from_value(json!({
        "name": "web-abc12", "namespace": namespace, "uid": uid,
        "ownerReferences": [{
            "apiVersion": "apps/v1", "kind": "Deployment", "name": deployment,
            "uid": "deployment-uid", "controller": true,
        }],
    }))
    .unwrap()
}

fn owner(group: &str, kind: &str, name: &str) -> Option<ProblemOwner> {
    Some(ProblemOwner {
        group: group.into(),
        kind: kind.into(),
        name: name.into(),
    })
}

#[test]
fn a_pod_problem_resolves_its_replica_set_to_the_deployment() {
    let pod = replica_set_pod("ns", "rs-uid");
    let fallback = owner("apps", "ReplicaSet", "web-abc12");
    let cases = [
        (
            "matching metadata",
            vec![replica_set_meta("ns", "rs-uid", "web")],
            owner("apps", "Deployment", "web"),
        ),
        ("no metadata", vec![], fallback.clone()),
        (
            "same name in another namespace",
            vec![replica_set_meta("other", "rs-other", "elsewhere")],
            fallback.clone(),
        ),
        (
            "recreated with a new uid",
            vec![replica_set_meta("ns", "rs-new", "web")],
            fallback.clone(),
        ),
        (
            "uid in another namespace",
            vec![replica_set_meta("other", "rs-uid", "elsewhere")],
            fallback,
        ),
    ];
    for (case, replica_sets, expected) in cases {
        let index: ReplicaSetIndex<'_> = replica_sets.iter().collect();
        let problems = classifier().pods_with_replica_sets([&pod], &index);
        assert_eq!(problems.len(), 1, "{case}");
        assert_eq!(problems[0].owner, expected, "{case}");
    }
}

#[test]
fn an_owner_is_carried_for_every_subject_and_is_not_identity() {
    let pod = replica_set_pod("ns", "rs-uid");
    let plain = outage_problems([&pod]);
    assert_eq!(plain[0].owner, owner("apps", "ReplicaSet", "web-abc12"));

    let replica_sets = [replica_set_meta("ns", "rs-uid", "web")];
    let index: ReplicaSetIndex<'_> = replica_sets.iter().collect();
    let resolved = classifier().pods_with_replica_sets([&pod], &index);
    assert_eq!(plain[0].id, resolved[0].id, "the owner is not in the id");
    assert_eq!(plain[0].hold_down(), resolved[0].hold_down());

    let mut job_pod = crash_looping_pod("uid-1", CRASH_LOOP_MIN_RESTARTS, 1);
    job_pod.metadata.owner_references = serde_json::from_value(json!([{
        "apiVersion": "batch/v1", "kind": "Job", "name": "backup", "uid": "j", "controller": true,
    }]))
    .unwrap();
    assert_eq!(
        outage_problems([&job_pod])[0].owner,
        owner("batch", "Job", "backup")
    );

    let conditions = json!([job_condition("Failed", "True", "BackoffLimitExceeded")]);
    let mut failed = job(conditions, false);
    assert_eq!(classifier().job(&failed).unwrap().owner, None);
    failed.metadata.owner_references = serde_json::from_value(json!([{
        "apiVersion": "batch/v1", "kind": "CronJob", "name": "nightly", "uid": "c",
        "controller": true,
    }]))
    .unwrap();
    assert_eq!(
        classifier().job(&failed).unwrap().owner,
        owner("batch", "CronJob", "nightly")
    );

    let down = node(60, Some(("False", "KubeletNotReady", 30)), false);
    assert_eq!(classifier().node(&down).unwrap().owner, None);

    let meta = ObjectMeta {
        name: Some("db".into()),
        namespace: Some("ns".into()),
        ..ObjectMeta::default()
    };
    for (kind, expected) in [
        (WorkloadKind::Deployment, "Deployment"),
        (WorkloadKind::StatefulSet, "StatefulSet"),
        (WorkloadKind::DaemonSet, "DaemonSet"),
    ] {
        let problem = classifier().workload(kind, &meta, None, None).unwrap();
        assert_eq!(problem.owner, owner("apps", expected, "db"));
    }
}

fn resolved(pod: &Pod, index: &ReplicaSetIndex<'_>) -> (Option<ProblemOwner>, bool) {
    let problem = classifier().pods_with_replica_sets([pod], index).remove(0);
    (problem.owner, problem.owner_known)
}

#[test]
fn an_index_tells_a_read_replica_set_from_an_unknown_one() {
    let pod = replica_set_pod("ns", "rs-uid");
    let replica_set = owner("apps", "ReplicaSet", "web-abc12");

    let read = [replica_set_meta("ns", "rs-uid", "web")];
    let index: ReplicaSetIndex<'_> = read.iter().collect();
    assert_eq!(
        resolved(&pod, &index),
        (owner("apps", "Deployment", "web"), true)
    );

    let mut orphan = replica_set_meta("ns", "rs-uid", "web");
    orphan.owner_references = None;
    let orphans = [orphan];
    let index: ReplicaSetIndex<'_> = orphans.iter().collect();
    assert_eq!(
        resolved(&pod, &index),
        (replica_set.clone(), true),
        "read with no Deployment: the ReplicaSet is the real owner"
    );

    let elsewhere = [replica_set_meta("other", "rs-uid", "web")];
    let recreated = [replica_set_meta("ns", "rs-new", "web")];
    for index in [
        ReplicaSetIndex::unavailable(),
        std::iter::empty::<&ObjectMeta>().collect(),
        elsewhere.iter().collect(),
        recreated.iter().collect(),
    ] {
        assert_eq!(resolved(&pod, &index), (replica_set.clone(), false));
    }
    assert!(
        !outage_problems([&pod])[0].owner_known,
        "an outage cannot pass a ReplicaSet off as a known owner"
    );
}

/// A ReplicaSet object as a caller would hold it, controlled by Deployment `web`.
fn typed_replica_set(namespace: &str, uid: &str) -> ReplicaSet {
    ReplicaSet {
        metadata: replica_set_meta(namespace, uid, "web"),
        ..ReplicaSet::default()
    }
}

#[test]
fn a_complete_read_resolves_a_pod_through_its_replica_set_to_the_deployment() {
    let pod = replica_set_pod("ns", "rs-uid");
    let read = [typed_replica_set("ns", "rs-uid")];
    let index = ReplicaSetIndex::from_read(ReplicaSetRead::Complete(&read));
    assert_eq!(
        resolved(&pod, &index),
        (owner("apps", "Deployment", "web"), true)
    );
}

#[test]
fn a_replica_set_missing_from_a_complete_read_is_an_unknown_owner() {
    let pod = replica_set_pod("ns", "rs-uid");
    let others = [typed_replica_set("ns", "rs-other")];
    for read in [&others[..], &[]] {
        let index = ReplicaSetIndex::from_read(ReplicaSetRead::Complete(read));
        assert_eq!(
            resolved(&pod, &index),
            (owner("apps", "ReplicaSet", "web-abc12"), false)
        );
    }
}

#[test]
fn a_partial_or_failed_read_resolves_no_owner() {
    let pod = replica_set_pod("ns", "rs-uid");
    let held = [typed_replica_set("ns", "rs-uid")];
    for read in [ReplicaSetRead::Partial(&held), ReplicaSetRead::Failed] {
        let index = ReplicaSetIndex::from_read(read);
        assert_eq!(
            resolved(&pod, &index),
            (owner("apps", "ReplicaSet", "web-abc12"), false),
            "{read:?}"
        );
    }
}

#[test]
fn an_outage_leaves_crash_oom_and_image_pull_unchecked_rather_than_healthy() {
    use crate::alerts::{AlertConfig, AlertEngine, ClusterSnapshot, OpenAlertState};

    let with_owner = |container: Value, uid: &str, rs_uid: &str| {
        let mut pod = pod_with(
            "Running",
            json!([]),
            json!([container]),
            json!({"uid": uid, "creationTimestamp": ago(30)}),
        );
        pod.metadata.owner_references = replica_set_pod("ns", rs_uid).metadata.owner_references;
        pod
    };
    let pods = [
        with_owner(
            status(5, waiting("CrashLoopBackOff"), ended("Error", 1, 4, 3)),
            "uid-crash",
            "rs-crash",
        ),
        with_owner(
            status(1, running(5), ended("OOMKilled", 137, 20, 6)),
            "uid-oom",
            "rs-oom",
        ),
        with_owner(
            status(0, waiting("ImagePullBackOff"), none()),
            "uid-pull",
            "rs-pull",
        ),
    ];
    let read = [
        typed_replica_set("ns", "rs-crash"),
        typed_replica_set("ns", "rs-oom"),
        typed_replica_set("ns", "rs-pull"),
    ];
    let complete = ReplicaSetIndex::from_read(ReplicaSetRead::Complete(&read));
    let found = classifier().pods_with_replica_sets(&pods, &complete);
    let kinds: Vec<_> = found.iter().map(Problem::kind).collect();
    assert_eq!(
        kinds,
        [
            ProblemKind::CrashLoop,
            ProblemKind::OomKilled,
            ProblemKind::ImagePull
        ]
    );

    let mut engine = AlertEngine::new(AlertConfig {
        cooldown: SignedDuration::from_secs(10 * 60),
        burst_limit: 10,
        burst_window: SignedDuration::from_secs(5 * 60),
        unavailable_after: SignedDuration::from_secs(2 * 60),
        coverage_loss_after: SignedDuration::from_secs(10 * 60),
        alert_on_existing: false,
    });
    let cluster: Arc<str> = Arc::from("cluster-a");
    let at = |minute: i64| now() + SignedDuration::from_secs(minute * 60);
    let baseline = engine
        .observe(&cluster, at(0), ClusterSnapshot::complete(&[]))
        .unwrap();
    assert!(baseline.is_empty());
    let raised = engine
        .observe(&cluster, at(1), ClusterSnapshot::complete(&found))
        .unwrap();
    assert_eq!(raised.len(), 3);

    for read in [ReplicaSetRead::Partial(&read), ReplicaSetRead::Failed] {
        let index = ReplicaSetIndex::from_read(read);
        let during = classifier().pods_with_replica_sets(&pods, &index);
        assert_eq!(during.len(), 3, "the problems are still reported");
        assert!(during.iter().all(|problem| !problem.owner_known));
        for minute in 2..=30 {
            let events = engine
                .observe(&cluster, at(minute), ClusterSnapshot::complete(&during))
                .unwrap();
            assert!(events.is_empty(), "minute {minute}: {events:?}");
        }
        let open = engine.open("cluster-a");
        assert_eq!(open.len(), 3, "nothing resolves during an outage");
        assert!(
            open.iter()
                .all(|alert| alert.state == OpenAlertState::Unknown)
        );
    }
}

#[test]
fn only_a_replica_set_owner_can_be_unknown() {
    let mut stateful = crash_looping_pod("uid-1", CRASH_LOOP_MIN_RESTARTS, 1);
    stateful.metadata.owner_references = serde_json::from_value(json!([{
        "apiVersion": "apps/v1", "kind": "StatefulSet", "name": "db", "uid": "s",
        "controller": true,
    }]))
    .unwrap();
    let bare = crash_looping_pod("uid-2", CRASH_LOOP_MIN_RESTARTS, 1);
    for pod in [&stateful, &bare] {
        assert!(outage_problems([pod])[0].owner_known);
    }
}

/// A Pending pod created `seconds` before [`NOW`].
fn pending_for(seconds: i64) -> Pod {
    let created = (now() - SignedDuration::from_secs(seconds)).to_string();
    pod_with(
        "Pending",
        json!([]),
        json!([]),
        json!({"creationTimestamp": created}),
    )
}

fn pending_kinds(classifier: &Classifier, pod: &Pod) -> Vec<ProblemKind> {
    classifier.pods([pod]).iter().map(Problem::kind).collect()
}

#[test]
fn a_pod_is_a_problem_only_past_the_default_pending_threshold() {
    assert!(pending_kinds(&classifier(), &pending_for(299)).is_empty());
    assert!(
        pending_kinds(&classifier(), &pending_for(300)).is_empty(),
        "exactly at the threshold is not longer than it"
    );
    assert_eq!(
        pending_kinds(&classifier(), &pending_for(301)),
        [ProblemKind::PodPending]
    );
}

#[test]
fn a_changed_threshold_moves_a_pod_in_and_out_of_problems() {
    let pod = pending_for(90);
    assert_eq!(
        pending_kinds(&classifier().with_pending_after(30), &pod),
        [ProblemKind::PodPending]
    );
    assert!(pending_kinds(&classifier().with_pending_after(120), &pod).is_empty());
}

#[test]
fn a_pending_pod_without_a_creation_time_is_not_over_the_threshold() {
    let pod = pod_with("Pending", json!([]), json!([]), json!({}));
    assert!(pending_kinds(&classifier().with_pending_after(1), &pod).is_empty());
}

#[test]
fn a_pending_pod_created_ahead_of_the_clock_is_not_over_the_threshold() {
    assert!(pending_kinds(&classifier().with_pending_after(1), &pending_for(-600)).is_empty());
}

#[test]
fn a_terminating_pending_pod_is_not_a_problem() {
    let mut pod = pending_for(600);
    pod.metadata.deletion_timestamp = Some(Time(now()));
    assert!(pending_kinds(&classifier(), &pod).is_empty());
}

#[test]
fn only_the_pending_phase_counts() {
    for phase in ["Running", "Succeeded", "Failed", "Unknown"] {
        let mut pod = pending_for(600);
        pod.status.as_mut().unwrap().phase = Some(phase.to_owned());
        assert!(pending_kinds(&classifier(), &pod).is_empty(), "{phase}");
    }
}

#[test]
fn a_container_problem_is_reported_instead_of_pending() {
    let created = (now() - SignedDuration::from_secs(600)).to_string();
    let pod = pod_with(
        "Pending",
        json!([]),
        json!([status(0, waiting("ImagePullBackOff"), json!({}))]),
        json!({"creationTimestamp": created}),
    );
    assert_eq!(pending_kinds(&classifier(), &pod), [ProblemKind::ImagePull]);
}

fn hpa(min: Option<i32>, max: i32, conditions: Value) -> HorizontalPodAutoscaler {
    serde_json::from_value(json!({
        "metadata": {"name": "web", "namespace": "ns", "uid": "hpa-uid",
                     "creationTimestamp": ago(60)},
        "spec": {"minReplicas": min, "maxReplicas": max,
                 "scaleTargetRef": {"kind": "Deployment", "name": "web"}},
        "status": {"desiredReplicas": max, "conditions": conditions},
    }))
    .unwrap()
}

/// A condition `minutes` after its last transition.
fn hpa_condition(type_: &str, status: &str, reason: &str, minutes: i64) -> Value {
    json!({"type": type_, "status": status, "reason": reason, "lastTransitionTime": ago(minutes)})
}

/// The conditions of an HPA that can scale and is within its range.
fn healthy_hpa_conditions() -> Vec<Value> {
    vec![
        hpa_condition("AbleToScale", "True", "ReadyForNewScale", 60),
        hpa_condition("ScalingActive", "True", "ValidMetricFound", 60),
        hpa_condition("ScalingLimited", "False", "DesiredWithinRange", 60),
    ]
}

/// The healthy conditions with `condition` in place of the one of its type.
fn hpa_with(condition: Value) -> Value {
    let mut conditions = healthy_hpa_conditions();
    for existing in &mut conditions {
        if existing["type"] == condition["type"] {
            *existing = condition.clone();
        }
    }
    Value::Array(conditions)
}

fn hpa_problem(classifier: &Classifier, hpa: &HorizontalPodAutoscaler) -> Option<ProblemKind> {
    classifier.hpa(hpa).map(|problem| problem.kind())
}

const HPA_CANNOT_SCALE: ProblemKind = ProblemKind::Scaling(Scaler::Hpa, ScalingIssue::CannotScale);
const HPA_AT_MAXIMUM: ProblemKind = ProblemKind::Scaling(Scaler::Hpa, ScalingIssue::AtMaximum);

#[test]
fn an_hpa_that_cannot_scale_is_a_problem_past_its_grace() {
    use ProblemReason as R;
    let cases = [
        ("AbleToScale", "FailedGetScale", Some(R::FailedGetScale)),
        (
            "AbleToScale",
            "FailedUpdateScale",
            Some(R::FailedUpdateScale),
        ),
        (
            "ScalingActive",
            "FailedGetResourceMetric",
            Some(R::FailedGetResourceMetric),
        ),
        (
            "ScalingActive",
            "FailedGetExternalMetric",
            Some(R::FailedGetExternalMetric),
        ),
        ("ScalingActive", "InvalidSelector", Some(R::InvalidSelector)),
        ("ScalingActive", "SomethingNew", None),
    ];
    for (type_, reason, expected) in cases {
        let stuck = hpa(
            Some(1),
            5,
            hpa_with(hpa_condition(type_, "False", reason, 3)),
        );
        let problem = classifier().hpa(&stuck).expect(reason);
        assert_eq!(problem.kind(), HPA_CANNOT_SCALE, "{reason}");
        assert_eq!(problem.reason, expected, "{reason}");
        assert_eq!(problem.severity(), ProblemSeverity::Warning);
        assert_eq!(problem.since.unwrap().to_string(), ago(3));
        assert_eq!(
            problem.id.subject,
            ProblemSubject::Scaler {
                scaler: Scaler::Hpa,
                namespace: "ns".into(),
                name: "web".into(),
                uid: Some("hpa-uid".into()),
            }
        );
        assert!(problem.owner.is_none() && problem.owner_known);

        let fresh = hpa(
            Some(1),
            5,
            hpa_with(hpa_condition(type_, "False", reason, 1)),
        );
        assert_eq!(
            hpa_problem(&classifier(), &fresh),
            None,
            "{reason} within grace"
        );
    }
    let update = hpa_with(hpa_condition(
        "AbleToScale",
        "False",
        "FailedUpdateScale",
        3,
    ));
    assert_eq!(
        classifier()
            .hpa(&hpa(Some(1), 5, update))
            .unwrap()
            .summary(),
        "Autoscaler cannot change its target's replicas"
    );
}

#[test]
fn an_hpa_turned_off_by_a_target_at_zero_is_not_a_problem() {
    let disabled = hpa_with(hpa_condition(
        "ScalingActive",
        "False",
        "ScalingDisabled",
        600,
    ));
    assert_eq!(hpa_problem(&classifier(), &hpa(Some(1), 5, disabled)), None);
    // Turned off, it is not at its maximum either, whatever it said before.
    let mut conditions = healthy_hpa_conditions();
    conditions[1] = hpa_condition("ScalingActive", "False", "ScalingDisabled", 600);
    conditions[2] = hpa_condition("ScalingLimited", "True", "TooManyReplicas", 600);
    assert_eq!(
        hpa_problem(&classifier(), &hpa(Some(1), 5, Value::Array(conditions))),
        None
    );
}

#[test]
fn an_hpa_at_its_maximum_is_a_problem_only_past_the_at_limit_wait() {
    let limited = |minutes| {
        hpa(
            Some(2),
            10,
            hpa_with(hpa_condition(
                "ScalingLimited",
                "True",
                "TooManyReplicas",
                minutes,
            )),
        )
    };
    assert_eq!(hpa_problem(&classifier(), &limited(14)), None);
    let problem = classifier().hpa(&limited(16)).unwrap();
    assert_eq!(problem.kind(), HPA_AT_MAXIMUM);
    assert_eq!(problem.reason, Some(ProblemReason::TooManyReplicas));
    assert_eq!(problem.severity(), ProblemSeverity::Warning);
    assert_eq!(problem.since.unwrap().to_string(), ago(16));

    // The wait is adjustable.
    let short = classifier().with_at_limit_after(5 * 60);
    assert_eq!(hpa_problem(&short, &limited(6)), Some(HPA_AT_MAXIMUM));
    let long = classifier().with_waits(ProblemWaits {
        pending_after: 300,
        at_limit_after: 3600,
        ..Default::default()
    });
    assert_eq!(hpa_problem(&long, &limited(16)), None);

    // At its minimum, or within its range, is not at its maximum.
    let at_minimum = hpa(
        Some(2),
        10,
        hpa_with(hpa_condition(
            "ScalingLimited",
            "True",
            "TooFewReplicas",
            600,
        )),
    );
    assert_eq!(hpa_problem(&classifier(), &at_minimum), None);
    let within = hpa(Some(2), 10, Value::Array(healthy_hpa_conditions()));
    assert_eq!(hpa_problem(&classifier(), &within), None);
}

#[test]
fn an_hpa_whose_minimum_equals_its_maximum_is_never_at_its_maximum() {
    let pinned = |min| {
        hpa(
            min,
            3,
            hpa_with(hpa_condition(
                "ScalingLimited",
                "True",
                "TooManyReplicas",
                600,
            )),
        )
    };
    assert_eq!(hpa_problem(&classifier(), &pinned(Some(3))), None);
    assert_eq!(
        hpa_problem(&classifier(), &pinned(Some(2))),
        Some(HPA_AT_MAXIMUM)
    );
    // With no minimum set, the API's default of one applies.
    let one = hpa(
        None,
        1,
        hpa_with(hpa_condition(
            "ScalingLimited",
            "True",
            "TooManyReplicas",
            600,
        )),
    );
    assert_eq!(hpa_problem(&classifier(), &one), None);

    // It can still be unable to scale.
    let mut conditions = healthy_hpa_conditions();
    conditions[1] = hpa_condition("ScalingActive", "False", "FailedGetResourceMetric", 10);
    conditions[2] = hpa_condition("ScalingLimited", "True", "TooManyReplicas", 600);
    let stuck = hpa(Some(3), 3, Value::Array(conditions));
    assert_eq!(hpa_problem(&classifier(), &stuck), Some(HPA_CANNOT_SCALE));
}

#[test]
fn an_hpa_has_at_most_one_problem_and_none_while_deleting_or_unread() {
    let mut conditions = healthy_hpa_conditions();
    conditions[0] = hpa_condition("AbleToScale", "False", "FailedGetScale", 10);
    conditions[2] = hpa_condition("ScalingLimited", "True", "TooManyReplicas", 600);
    let both = hpa(Some(1), 5, Value::Array(conditions));
    assert_eq!(hpa_problem(&classifier(), &both), Some(HPA_CANNOT_SCALE));

    let mut deleting = both.clone();
    deleting.metadata.deletion_timestamp = Some(Time(now()));
    assert_eq!(hpa_problem(&classifier(), &deleting), None);

    let mut unread = both;
    unread.status = None;
    assert_eq!(hpa_problem(&classifier(), &unread), None);
}

#[test]
fn a_stuck_hpa_without_a_transition_time_is_judged_by_its_age() {
    let stuck = |created: i64| {
        let mut hpa = hpa(
            Some(1),
            5,
            json!([{"type": "ScalingActive", "status": "False", "reason": "FailedGetPodsMetric"}]),
        );
        hpa.metadata.creation_timestamp = Some(Time(ago(created).parse().unwrap()));
        hpa
    };
    assert_eq!(hpa_problem(&classifier(), &stuck(1)), None);
    assert_eq!(
        hpa_problem(&classifier(), &stuck(3)),
        Some(HPA_CANNOT_SCALE)
    );
}

/// A classifier `minutes` after [`now`].
fn classifier_at(minutes: i64) -> Classifier {
    Classifier::new("cluster-a", now() + SignedDuration::from_secs(minutes * 60))
}

/// A condition whose last transition was `minutes` after [`now`].
fn hpa_condition_at(type_: &str, status: &str, reason: &str, minutes: i64) -> Value {
    hpa_condition(type_, status, reason, -minutes)
}

/// Each pass's problem of `hpa`, with the time it counts from.
fn hpa_pass(
    history: &mut ScalerHistory,
    minute: i64,
    hpa: &HorizontalPodAutoscaler,
) -> Option<(ProblemKind, Timestamp)> {
    classifier_at(minute)
        .hpa_seen(hpa, history)
        .map(|problem| (problem.kind(), problem.since.unwrap()))
}

// The controller sets AbleToScale back to True before each write, so a write that keeps failing
// shows False with a new transition time on every reconcile.
#[test]
fn an_hpa_whose_scale_writes_keep_failing_is_reported_past_its_grace() {
    let failing_at = |minute: i64| {
        hpa(
            Some(1),
            5,
            hpa_with(hpa_condition_at(
                "AbleToScale",
                "False",
                "FailedUpdateScale",
                minute,
            )),
        )
    };
    let healthy = hpa(Some(1), 5, Value::Array(healthy_hpa_conditions()));
    let history = &mut ScalerHistory::default();
    for minute in 0..2 {
        let found = hpa_pass(history, minute, &failing_at(minute));
        assert_eq!(found, None, "minute {minute}");
    }
    assert_eq!(
        hpa_pass(history, 3, &failing_at(3)),
        Some((HPA_CANNOT_SCALE, now())),
        "counted from the first failure seen"
    );

    // A short recovery does not restart the grace.
    assert_eq!(hpa_pass(history, 4, &healthy), None);
    assert_eq!(
        hpa_pass(history, 5, &failing_at(5)),
        Some((HPA_CANNOT_SCALE, now()))
    );

    // A recovery that lasts a whole grace does.
    assert_eq!(hpa_pass(history, 6, &healthy), None);
    assert_eq!(hpa_pass(history, 8, &healthy), None);
    assert_eq!(hpa_pass(history, 9, &failing_at(9)), None);
}

#[test]
fn an_hpa_whose_limit_reason_flips_to_too_many_counts_from_the_flip() {
    // The controller keeps the transition time when only the reason changes.
    let limited = |reason: &str| {
        hpa(
            Some(2),
            10,
            hpa_with(hpa_condition("ScalingLimited", "True", reason, 600)),
        )
    };
    let history = &mut ScalerHistory::default();
    assert_eq!(hpa_pass(history, 0, &limited("TooFewReplicas")), None);
    assert_eq!(hpa_pass(history, 1, &limited("TooManyReplicas")), None);
    assert_eq!(hpa_pass(history, 14, &limited("TooManyReplicas")), None);
    assert_eq!(
        hpa_pass(history, 15, &limited("TooManyReplicas")),
        Some((HPA_AT_MAXIMUM, now())),
        "from the last pass that saw another reason"
    );
    // Leaving the maximum starts over.
    assert_eq!(hpa_pass(history, 17, &limited("TooFewReplicas")), None);
    assert_eq!(hpa_pass(history, 18, &limited("TooManyReplicas")), None);
}

#[test]
fn the_oldest_failing_condition_of_an_hpa_decides() {
    let mut conditions = healthy_hpa_conditions();
    conditions[0] = hpa_condition("AbleToScale", "False", "FailedUpdateScale", 1);
    conditions[1] = hpa_condition("ScalingActive", "False", "FailedGetPodsMetric", 10);
    let problem = classifier()
        .hpa(&hpa(Some(1), 5, Value::Array(conditions)))
        .unwrap();
    assert_eq!(problem.kind(), HPA_CANNOT_SCALE);
    assert_eq!(problem.reason, Some(ProblemReason::FailedGetPodsMetric));
    assert_eq!(problem.since.unwrap().to_string(), ago(10));
}

#[test]
fn an_hpa_short_of_metrics_is_left_to_its_troubled_workload() {
    let stuck = |reason: &str, target: &str| {
        let mut hpa = hpa(
            Some(1),
            5,
            hpa_with(hpa_condition("ScalingActive", "False", reason, 10)),
        );
        hpa.spec.scale_target_ref.api_version = Some("apps/v1".into());
        hpa.spec.scale_target_ref.name = target.into();
        hpa.metadata.name = Some(format!("{reason}-{target}"));
        hpa.metadata.uid = Some(format!("{reason}-{target}"));
        hpa
    };
    let workload = classifier().problem(
        ProblemKind::WorkloadShort,
        ProblemSubject::Workload {
            kind: WorkloadKind::Deployment,
            namespace: "ns".into(),
            name: "web".into(),
            uid: Some("d".into()),
        },
        None,
        None,
        None,
    );
    let hpas = [
        stuck("FailedGetResourceMetric", "web"),
        stuck("FailedGetResourceMetric", "api"),
        stuck("FailedGetScale", "web"),
    ];
    let names = |found: Vec<Problem>| -> Vec<String> {
        found
            .into_iter()
            .map(|problem| match problem.id.subject {
                ProblemSubject::Scaler { name, .. } => name,
                other => panic!("{other:?}"),
            })
            .collect()
    };
    let mut history = ScalerHistory::default();
    let found = classifier().hpas(&hpas, std::slice::from_ref(&workload), &mut history);
    assert_eq!(
        names(found),
        ["FailedGetResourceMetric-api", "FailedGetScale-web"]
    );
    assert_eq!(history.len(), 3, "the one left out is still remembered");

    // Once the workload recovers it is reported, and a deleted HPA is forgotten.
    let found = classifier_at(1).hpas(&hpas[..1], &[], &mut history);
    assert_eq!(names(found), ["FailedGetResourceMetric-web"]);
    assert_eq!(history.len(), 1);
}
