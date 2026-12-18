use jiff::{SignedDuration, Timestamp};
use serde_json::{Value, json};

use super::*;

const NOW: &str = "2026-11-30T12:00:00Z";

fn at(minutes: i64) -> Classifier {
    let now: Timestamp = NOW.parse().unwrap();
    Classifier::new("cluster-a", now + SignedDuration::from_secs(minutes * 60))
}

fn ago(minutes: i64) -> String {
    let now: Timestamp = NOW.parse().unwrap();
    (now - SignedDuration::from_secs(minutes * 60)).to_string()
}

fn condition(type_: &str, status: &str, reason: &str) -> Value {
    json!({"type": type_, "status": status, "reason": reason, "message": "server text"})
}

fn ready() -> Value {
    condition("Ready", "True", "ScaledObjectReady")
}

fn scaled(name: &str, conditions: Vec<Value>) -> ScaledObject {
    serde_json::from_value(json!({
        "apiVersion": "keda.sh/v1alpha1",
        "kind": "ScaledObject",
        "metadata": {"name": name, "namespace": "ns", "uid": format!("so-{name}"),
                     "creationTimestamp": ago(60)},
        "spec": {"scaleTargetRef": {"name": name}, "minReplicaCount": 1, "maxReplicaCount": 4},
        "status": {"conditions": conditions},
    }))
    .unwrap()
}

/// An HPA from one to four replicas with `conditions`, owned by the ScaledObject `owner` if any.
fn hpa(name: &str, owner: Option<&str>, conditions: Vec<Value>) -> HorizontalPodAutoscaler {
    let owners: Vec<Value> = owner
        .into_iter()
        .map(|owner| {
            json!({"apiVersion": "keda.sh/v1alpha1", "kind": "ScaledObject", "name": owner,
                   "uid": format!("so-{owner}"), "controller": true})
        })
        .collect();
    serde_json::from_value(json!({
        "metadata": {"name": name, "namespace": "ns", "uid": format!("hpa-{name}"),
                     "creationTimestamp": ago(60), "ownerReferences": owners},
        "spec": {"minReplicas": 1, "maxReplicas": 4,
                 "scaleTargetRef": {"kind": "Deployment", "name": name}},
        "status": {"desiredReplicas": 4, "conditions": conditions},
    }))
    .unwrap()
}

fn hpa_condition(type_: &str, status: &str, reason: &str) -> Value {
    json!({"type": type_, "status": status, "reason": reason, "lastTransitionTime": ago(60)})
}

fn at_maximum() -> Vec<Value> {
    vec![hpa_condition("ScalingLimited", "True", "TooManyReplicas")]
}

fn cannot_scale() -> Vec<Value> {
    vec![hpa_condition(
        "ScalingActive",
        "False",
        "FailedGetExternalMetric",
    )]
}

fn subject(problem: &Problem) -> (Scaler, &str, Option<&str>) {
    let ProblemSubject::Scaler {
        scaler, name, uid, ..
    } = &problem.id.subject
    else {
        panic!("{problem:?}");
    };
    (*scaler, name, uid.as_deref())
}

/// The problems of one pass over `scaled_objects` and `hpas`, as the feed runs it.
fn pass(
    classifier: &Classifier,
    scaled_objects: Option<&[ScaledObject]>,
    hpas: &[HorizontalPodAutoscaler],
    histories: &mut [ScalerHistory; 2],
) -> Vec<Problem> {
    let [hpa_history, keda_history] = histories;
    let found = classifier.hpas(hpas, &[], hpa_history);
    classifier.keda(scaled_objects, hpas, found, keda_history)
}

const KEDA_CANNOT: ProblemKind = ProblemKind::Scaling(Scaler::Keda, ScalingIssue::CannotScale);
const KEDA_AT_MAX: ProblemKind = ProblemKind::Scaling(Scaler::Keda, ScalingIssue::AtMaximum);

#[test]
fn a_ready_scaled_object_has_no_problem() {
    let fine = scaled(
        "web",
        vec![ready(), condition("Fallback", "False", "NoFallbackFound")],
    );
    assert_eq!(at(60).scaled_object(&fine), None);
}

#[test]
fn not_ready_is_a_problem_only_after_the_grace() {
    let broken = scaled(
        "web",
        vec![condition("Ready", "False", "ScaledObjectCheckFailed")],
    );
    let mut history = ScalerHistory::default();
    // KEDA's conditions carry no time: the first pass that sees the failure starts the grace.
    assert_eq!(at(0).scaled_object_seen(&broken, &mut history), None);
    assert_eq!(at(1).scaled_object_seen(&broken, &mut history), None);
    let problem = at(3).scaled_object_seen(&broken, &mut history).unwrap();
    assert_eq!(problem.kind(), KEDA_CANNOT);
    assert_eq!(problem.reason, Some(ProblemReason::ScaledObjectCheckFailed));
    assert_eq!(problem.since, Some(at(0).now));
    assert_eq!(subject(&problem), (Scaler::Keda, "web", Some("so-web")));
    assert_eq!(
        problem.summary(),
        "ScaledObject is not valid or its target does not exist"
    );
}

#[test]
fn each_known_ready_reason_is_kept_and_others_dropped() {
    for (reason, kept) in [
        (
            "ErrorGettingCurrentReplicas",
            Some(ProblemReason::ErrorGettingCurrentReplicas),
        ),
        ("TriggerError", Some(ProblemReason::TriggerError)),
        (
            "ErrorScalingTarget",
            Some(ProblemReason::ErrorScalingTarget),
        ),
        ("SomethingNew", None),
    ] {
        let broken = scaled("web", vec![condition("Ready", "False", reason)]);
        let mut history = ScalerHistory::default();
        at(0).scaled_object_seen(&broken, &mut history);
        let problem = at(5).scaled_object_seen(&broken, &mut history).unwrap();
        assert_eq!(problem.reason, kept, "{reason}");
        if kept.is_none() {
            // Flint says what it knows, and where the rest is.
            assert_eq!(
                problem.summary(),
                "ScaledObject cannot scale: see its conditions"
            );
        }
    }
}

#[test]
fn an_unknown_ready_state_is_not_a_problem() {
    let partial = scaled(
        "web",
        vec![condition("Ready", "Unknown", "PartialTriggerError")],
    );
    let mut history = ScalerHistory::default();
    at(0).scaled_object_seen(&partial, &mut history);
    assert_eq!(at(10).scaled_object_seen(&partial, &mut history), None);
}

#[test]
fn an_active_fallback_is_a_problem() {
    let falling_back = scaled(
        "web",
        vec![ready(), condition("Fallback", "True", "FallbackExists")],
    );
    let mut history = ScalerHistory::default();
    assert_eq!(at(0).scaled_object_seen(&falling_back, &mut history), None);
    let problem = at(3)
        .scaled_object_seen(&falling_back, &mut history)
        .unwrap();
    assert_eq!(problem.reason, Some(ProblemReason::FallbackExists));
    assert_eq!(
        problem.summary(),
        "Autoscaler holds its fallback replicas because its triggers fail"
    );
}

#[test]
fn a_paused_scaled_object_is_never_a_problem() {
    let paused = scaled(
        "web",
        vec![
            condition("Ready", "False", "ScaledObjectCheckFailed"),
            condition("Fallback", "True", "FallbackExists"),
            condition("Paused", "True", "ScaledObjectPaused"),
        ],
    );
    let mut history = ScalerHistory::default();
    for minute in [0, 5, 60] {
        assert_eq!(at(minute).scaled_object_seen(&paused, &mut history), None);
    }
}

#[test]
fn a_flapping_failure_keeps_its_first_start() {
    let broken = scaled("web", vec![condition("Ready", "False", "TriggerError")]);
    let fine = scaled("web", vec![ready()]);
    let mut history = ScalerHistory::default();
    at(0).scaled_object_seen(&broken, &mut history);
    // Ready for a moment, shorter than a grace: the failure goes on from minute 0.
    assert_eq!(at(1).scaled_object_seen(&fine, &mut history), None);
    let problem = at(2).scaled_object_seen(&broken, &mut history).unwrap();
    assert_eq!(problem.since, Some(at(0).now));

    // Ready for a whole grace: the next failure starts over.
    at(3).scaled_object_seen(&fine, &mut history);
    at(6).scaled_object_seen(&fine, &mut history);
    assert_eq!(at(7).scaled_object_seen(&broken, &mut history), None);
}

// Seconds, not minutes: a failure at 0 s, ready at 115 s, failing again at 121 s goes on from
// 0 s, as the recovery was shorter than the grace. One whose recovery outlasted the grace starts
// over, even with no pass at the moment the grace ran out.
#[test]
fn a_new_failure_restarts_the_grace_only_after_a_whole_recovery() {
    let at_secs = |secs: i64| {
        let now: Timestamp = NOW.parse().unwrap();
        Classifier::new("cluster-a", now + SignedDuration::from_secs(secs))
    };
    let broken = scaled("web", vec![condition("Ready", "False", "TriggerError")]);
    let fine = scaled("web", vec![ready()]);

    let mut history = ScalerHistory::default();
    assert_eq!(at_secs(0).scaled_object_seen(&broken, &mut history), None);
    assert_eq!(at_secs(115).scaled_object_seen(&fine, &mut history), None);
    let problem = at_secs(121)
        .scaled_object_seen(&broken, &mut history)
        .unwrap();
    assert_eq!(problem.since, Some(at_secs(0).now));

    let mut history = ScalerHistory::default();
    at_secs(0).scaled_object_seen(&broken, &mut history);
    at_secs(10).scaled_object_seen(&fine, &mut history);
    // Ready from 10 s to 300 s with no pass between: a new failure, with its own grace.
    assert_eq!(at_secs(300).scaled_object_seen(&broken, &mut history), None);
    assert_eq!(at_secs(419).scaled_object_seen(&broken, &mut history), None);
    let problem = at_secs(420)
        .scaled_object_seen(&broken, &mut history)
        .unwrap();
    assert_eq!(problem.since, Some(at_secs(300).now));
}

#[test]
fn pause_annotations_pause_as_keda_reads_them() {
    let broken = || scaled("web", vec![condition("Ready", "False", "TriggerError")]);
    let with = |name: &str, value: &str| {
        let mut object = broken();
        object.metadata.annotations = Some([(name.to_owned(), value.to_owned())].into());
        object
    };
    for paused in [
        with("autoscaling.keda.sh/paused", "true"),
        with("autoscaling.keda.sh/paused", "yes"),
        with("autoscaling.keda.sh/paused-replicas", "0"),
        with("autoscaling.keda.sh/paused-replicas", "3"),
    ] {
        assert!(paused.is_paused(), "{:?}", paused.metadata.annotations);
        let mut history = ScalerHistory::default();
        at(0).scaled_object_seen(&paused, &mut history);
        assert_eq!(at(10).scaled_object_seen(&paused, &mut history), None);
    }
    // A false, which only some KEDA versions follow, and a count KEDA cannot read do not count.
    for scaling in [
        broken(),
        with("autoscaling.keda.sh/paused", "false"),
        with("autoscaling.keda.sh/paused-replicas", "many"),
    ] {
        assert!(!scaling.is_paused(), "{:?}", scaling.metadata.annotations);
    }

    // Its HPA's problem goes with it.
    let mut held = with("autoscaling.keda.sh/paused-replicas", "2");
    held.status = Some(ScaledObjectStatus::default());
    let hpas = [hpa("keda-hpa-web", Some("web"), at_maximum())];
    assert!(pass(&at(0), Some(&[held][..]), &hpas, &mut Default::default()).is_empty());
}

#[test]
fn an_hpa_of_a_deleted_scaled_object_stays_an_hpa() {
    let objects = [scaled("other", vec![ready()])];
    let hpas = [hpa("keda-hpa-web", Some("web"), at_maximum())];
    let found = pass(&at(0), Some(&objects[..]), &hpas, &mut Default::default());
    assert_eq!(found.len(), 1, "{found:#?}");
    assert_eq!(
        found[0].kind(),
        ProblemKind::Scaling(Scaler::Hpa, ScalingIssue::AtMaximum)
    );
    assert_eq!(
        subject(&found[0]),
        (Scaler::Hpa, "keda-hpa-web", Some("hpa-keda-hpa-web"))
    );
}

#[test]
fn a_deleting_scaled_object_has_no_problem() {
    let mut broken = scaled("web", vec![condition("Ready", "False", "TriggerError")]);
    broken.metadata.deletion_timestamp = Some(
        k8s_openapi::apimachinery::pkg::apis::meta::v1::Time(at(0).now),
    );
    let mut history = ScalerHistory::default();
    at(0).scaled_object_seen(&broken, &mut history);
    assert_eq!(at(10).scaled_object_seen(&broken, &mut history), None);
}

#[test]
fn an_owned_hpa_at_its_maximum_is_one_keda_problem() {
    let objects = [scaled("web", vec![ready()])];
    let hpas = [
        // Named unlike its ScaledObject: the owner reference matches, not the name.
        hpa("keda-hpa-web", Some("web"), at_maximum()),
        hpa("plain", None, at_maximum()),
    ];
    let mut histories = Default::default();
    let found = pass(&at(0), Some(&objects[..]), &hpas, &mut histories);
    let mut kinds: Vec<_> = found.iter().map(|p| (p.kind(), subject(p))).collect();
    kinds.sort();
    assert_eq!(
        kinds,
        [
            (
                ProblemKind::Scaling(Scaler::Hpa, ScalingIssue::AtMaximum),
                (Scaler::Hpa, "plain", Some("hpa-plain"))
            ),
            (KEDA_AT_MAX, (Scaler::Keda, "web", Some("so-web"))),
        ]
    );
}

#[test]
fn an_hpa_named_like_a_scaled_object_but_not_owned_stays_an_hpa() {
    let objects = [scaled("web", vec![ready()])];
    let hpas = [hpa("web", None, at_maximum())];
    let found = pass(&at(0), Some(&objects[..]), &hpas, &mut Default::default());
    assert_eq!(found.len(), 1);
    assert_eq!(subject(&found[0]).0, Scaler::Hpa);
}

#[test]
fn a_scaled_object_has_one_problem_with_its_own_failure_first() {
    let objects = [scaled(
        "web",
        vec![condition("Ready", "False", "TriggerError")],
    )];
    let hpas = [hpa("keda-hpa-web", Some("web"), cannot_scale())];
    let mut histories = Default::default();
    pass(&at(0), Some(&objects[..]), &hpas, &mut histories);
    let found = pass(&at(5), Some(&objects[..]), &hpas, &mut histories);
    assert_eq!(found.len(), 1, "{found:#?}");
    assert_eq!(found[0].kind(), KEDA_CANNOT);
    assert_eq!(found[0].reason, Some(ProblemReason::TriggerError));

    // Without its own failure, its HPA's cannot scale wins over at its maximum.
    let objects = [scaled("web", vec![ready()])];
    let mut conditions = cannot_scale();
    conditions.extend(at_maximum());
    let hpas = [hpa("keda-hpa-web", Some("web"), conditions)];
    let found = pass(&at(10), Some(&objects[..]), &hpas, &mut Default::default());
    assert_eq!(found.len(), 1, "{found:#?}");
    assert_eq!(found[0].kind(), KEDA_CANNOT);
    assert_eq!(
        found[0].reason,
        Some(ProblemReason::FailedGetExternalMetric)
    );
}

#[test]
fn a_paused_scaled_object_hides_its_hpas_problems() {
    let objects = [scaled(
        "web",
        vec![ready(), condition("Paused", "True", "ScaledObjectPaused")],
    )];
    let hpas = [hpa("keda-hpa-web", Some("web"), at_maximum())];
    assert!(pass(&at(0), Some(&objects[..]), &hpas, &mut Default::default()).is_empty());
}

// Unread ScaledObjects say nothing of its pause, or whether it still exists: the HPA keeps its
// problem, counted where it can be.
#[test]
fn an_owned_hpa_stays_an_hpa_while_scaled_objects_cannot_be_read() {
    let hpas = [hpa("keda-hpa-web", Some("web"), at_maximum())];
    let found = pass(&at(0), None, &hpas, &mut Default::default());
    assert_eq!(found.len(), 1);
    assert_eq!(
        found[0].kind(),
        ProblemKind::Scaling(Scaler::Hpa, ScalingIssue::AtMaximum)
    );
    assert_eq!(subject(&found[0]).0, Scaler::Hpa);
}

#[test]
fn min_equal_to_max_is_never_at_its_maximum_under_keda_either() {
    let objects = [scaled("web", vec![ready()])];
    let mut pinned = hpa("keda-hpa-web", Some("web"), at_maximum());
    pinned.spec.min_replicas = Some(4);
    let found = pass(
        &at(0),
        Some(&objects[..]),
        &[pinned],
        &mut Default::default(),
    );
    assert!(found.is_empty(), "{found:#?}");
}

#[test]
fn deleted_scaled_objects_are_forgotten_only_after_a_full_read() {
    let broken = [scaled(
        "web",
        vec![condition("Ready", "False", "TriggerError")],
    )];
    let mut histories: [ScalerHistory; 2] = Default::default();
    pass(&at(0), Some(&broken[..]), &[], &mut histories);
    assert_eq!(histories[1].len(), 1);
    // ScaledObjects unreadable: nothing is forgotten.
    pass(&at(1), None, &[], &mut histories);
    assert_eq!(histories[1].len(), 1);
    pass(&at(2), Some(&[][..]), &[], &mut histories);
    assert!(histories[1].is_empty());
}

#[test]
fn a_scaled_object_reads_from_its_api_with_only_what_problems_need() {
    use kube::Resource as _;
    assert_eq!(
        ScaledObject::url_path(&(), Some("ns")),
        "/apis/keda.sh/v1alpha1/namespaces/ns/scaledobjects"
    );
    assert_eq!(Scaler::Keda.group(), "keda.sh");
    assert_eq!(Scaler::Keda.kind(), "ScaledObject");
    assert_eq!(Scaler::Keda.resource(), "scaledobjects");
    assert_eq!(Scaler::ALL[Scaler::Keda.index()], Scaler::Keda);
}

#[test]
fn a_scaled_object_that_cannot_scale_shows_its_condition_message() {
    let broken = scaled(
        "web",
        vec![
            json!({"type": "Ready", "status": "False", "reason": "SomethingNew",
                    "message": "Target resource doesn't exist"}),
        ],
    );
    let mut history = ScalerHistory::default();
    at(0).scaled_object_seen(&broken, &mut history);
    let problem = at(5).scaled_object_seen(&broken, &mut history).unwrap();
    assert_eq!(
        problem.description(),
        "ScaledObject cannot scale: Target resource doesn't exist"
    );
    // Notifications keep Flint's own words.
    assert_eq!(
        problem.summary(),
        "ScaledObject cannot scale: see its conditions"
    );

    let silent = scaled(
        "api",
        vec![json!({"type": "Ready", "status": "False", "reason": "SomethingNew"})],
    );
    at(0).scaled_object_seen(&silent, &mut history);
    let problem = at(5).scaled_object_seen(&silent, &mut history).unwrap();
    assert_eq!(problem.detail, None);
}
