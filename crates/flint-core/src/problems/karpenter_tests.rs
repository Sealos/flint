use jiff::{SignedDuration, Timestamp};
use serde_json::{Value, json};

use super::*;
use crate::problems::{ProblemSeverity, ProblemSubject};

const NOW: &str = "2026-11-30T12:00:00Z";

fn at(minutes: i64) -> Classifier {
    let now: Timestamp = NOW.parse().unwrap();
    Classifier::new("cluster-a", now + SignedDuration::from_secs(minutes * 60))
}

fn ago(minutes: i64) -> String {
    let now: Timestamp = NOW.parse().unwrap();
    (now - SignedDuration::from_secs(minutes * 60)).to_string()
}

/// A condition that last changed `minutes` before minute 0.
fn condition(type_: &str, status: &str, reason: &str, minutes: i64) -> Value {
    json!({"type": type_, "status": status, "reason": reason, "message": "server text",
           "lastTransitionTime": ago(minutes)})
}

fn pool_with(spec: Value, status: Value) -> NodePool {
    serde_json::from_value(json!({
        "apiVersion": "karpenter.sh/v1",
        "kind": "NodePool",
        "metadata": {"name": "general", "uid": "np-general", "creationTimestamp": ago(600)},
        "spec": spec,
        "status": status,
    }))
    .unwrap()
}

fn healthy_conditions() -> Vec<Value> {
    vec![
        condition("Ready", "True", "Ready", 600),
        condition("NodeClassReady", "True", "Ready", 600),
        condition("ValidationSucceeded", "True", "Ready", 600),
        condition("NodeRegistrationHealthy", "True", "Ready", 600),
    ]
}

fn pool(conditions: Vec<Value>) -> NodePool {
    pool_with(
        json!({"template": {"spec": {"nodeClassRef": {"name": "default"}}},
               "limits": {"cpu": "100", "memory": "400Gi"}}),
        json!({"resources": {"cpu": "40", "memory": "160Gi", "nodes": "10"},
               "conditions": conditions}),
    )
}

/// A healthy NodePool limited to `limits` that has provisioned `resources`.
fn limited(limits: Value, resources: Value) -> NodePool {
    pool_with(
        json!({"limits": limits}),
        json!({"resources": resources, "conditions": healthy_conditions()}),
    )
}

fn claim(name: &str, created: i64, conditions: Vec<Value>) -> NodeClaim {
    serde_json::from_value(json!({
        "apiVersion": "karpenter.sh/v1",
        "kind": "NodeClaim",
        "metadata": {"name": name, "uid": format!("nc-{name}"), "creationTimestamp": ago(created),
                     "labels": {"karpenter.sh/nodepool": "general"},
                     "ownerReferences": [{"apiVersion": "karpenter.sh/v1", "kind": "NodePool",
                                          "name": "general", "uid": "np-general",
                                          "blockOwnerDeletion": true}]},
        "spec": {"nodeClassRef": {"group": "karpenter.k8s.aws", "kind": "EC2NodeClass",
                                  "name": "default"},
                 "requirements": []},
        "status": {"nodeName": format!("node-{name}"), "providerID": "aws:///zone/i-1",
                   "conditions": conditions},
    }))
    .unwrap()
}

/// A NodeClaim created 20 minutes before minute 0, registered 18 minutes before it, and
/// initialized as `initialized` says.
fn registered(name: &str, initialized: Value) -> NodeClaim {
    claim(
        name,
        20,
        vec![
            condition("Launched", "True", "Launched", 19),
            condition("Registered", "True", "Registered", 18),
            initialized,
        ],
    )
}

fn subject(problem: &Problem) -> (Scaler, &str, &str, Option<&str>) {
    let ProblemSubject::Scaler {
        scaler,
        namespace,
        name,
        uid,
    } = &problem.id.subject
    else {
        panic!("{problem:?}");
    };
    (*scaler, namespace, name, uid.as_deref())
}

const POOL_CANNOT: ProblemKind = ProblemKind::Scaling(Scaler::NodePool, ScalingIssue::CannotScale);
const POOL_AT_LIMIT: ProblemKind = ProblemKind::Scaling(Scaler::NodePool, ScalingIssue::AtMaximum);
const CLAIM_STUCK: ProblemKind = ProblemKind::Scaling(Scaler::NodeClaim, ScalingIssue::CannotScale);

#[test]
fn a_healthy_node_pool_below_its_limits_has_no_problem() {
    assert_eq!(at(0).node_pool(&pool(healthy_conditions())), None);
}

#[test]
fn a_node_pool_not_ready_is_a_problem_only_after_the_grace() {
    let broken = |minutes| {
        pool(vec![
            condition("Ready", "False", "NodeClassReady", minutes),
            condition("NodeClassReady", "False", "NodeClassNotFound", minutes),
            condition("ValidationSucceeded", "True", "Ready", 600),
        ])
    };
    assert_eq!(at(0).node_pool(&broken(1)), None);
    let problem = at(0).node_pool(&broken(3)).unwrap();
    assert_eq!(problem.kind(), POOL_CANNOT);
    assert_eq!(problem.reason, Some(ProblemReason::NodeClassNotReady));
    assert_eq!(problem.since, Some(at(-3).now));
    assert_eq!(problem.severity(), ProblemSeverity::Warning);
    assert_eq!(
        subject(&problem),
        (Scaler::NodePool, "", "general", Some("np-general"))
    );
    assert_eq!(
        problem.summary(),
        "NodePool cannot launch nodes: its NodeClass is not ready"
    );
}

#[test]
fn each_failing_node_pool_condition_gives_its_reason() {
    let failed_validation = pool(vec![
        condition("Ready", "False", "ValidationSucceeded", 10),
        condition("NodeClassReady", "True", "Ready", 600),
        condition(
            "ValidationSucceeded",
            "False",
            "NodePoolValidationFailed",
            10,
        ),
    ]);
    let problem = at(0).node_pool(&failed_validation).unwrap();
    assert_eq!(
        problem.reason,
        Some(ProblemReason::NodePoolValidationFailed)
    );

    let unknown = pool(vec![condition("Ready", "False", "Other", 10)]);
    let problem = at(0).node_pool(&unknown).unwrap();
    assert_eq!(problem.reason, None);
    assert_eq!(
        problem.summary(),
        "NodePool is not ready: see its conditions"
    );

    // Ready, but the nodes it launches keep failing: Karpenter's own call to investigate.
    let mut conditions = healthy_conditions();
    conditions[3] = condition("NodeRegistrationHealthy", "False", "RegistrationFailed", 30);
    let problem = at(0).node_pool(&pool(conditions)).unwrap();
    assert_eq!(problem.kind(), POOL_CANNOT);
    assert_eq!(
        problem.reason,
        Some(ProblemReason::NodeRegistrationUnhealthy)
    );
    assert_eq!(problem.since, Some(at(-30).now));
}

#[test]
fn an_unknown_node_pool_state_is_not_a_problem() {
    let starting = pool(vec![
        condition("Ready", "Unknown", "AwaitingReconciliation", 60),
        condition(
            "NodeRegistrationHealthy",
            "Unknown",
            "AwaitingReconciliation",
            60,
        ),
    ]);
    assert_eq!(at(0).node_pool(&starting), None);
    let bare = pool_with(json!({}), json!({}));
    assert_eq!(at(0).node_pool(&bare), None);
}

#[test]
fn a_flapping_node_pool_keeps_its_first_start() {
    // Each flip moves the transition time, so only the history keeps the first start.
    let broken = |minutes| {
        pool(vec![
            condition("Ready", "False", "NodeClassReady", minutes),
            condition("NodeClassReady", "False", "NodeClassNotReady", minutes),
        ])
    };
    let fine = pool(healthy_conditions());
    let mut history = ScalerHistory::default();
    assert_eq!(
        at(0).node_pool_seen(&broken(0), Some(true), &mut history),
        None
    );
    assert_eq!(at(1).node_pool_seen(&fine, Some(true), &mut history), None);
    let problem = at(2)
        .node_pool_seen(&broken(-2), Some(true), &mut history)
        .unwrap();
    assert_eq!(problem.since, Some(at(0).now));

    // Ready for a whole grace: the next failure starts over.
    at(3).node_pool_seen(&fine, Some(true), &mut history);
    at(6).node_pool_seen(&fine, Some(true), &mut history);
    assert_eq!(
        at(7).node_pool_seen(&broken(-7), Some(true), &mut history),
        None
    );
}

#[test]
fn a_node_pool_at_a_limit_is_a_problem_after_the_at_limit_wait() {
    let full = limited(
        json!({"cpu": "100", "memory": "400Gi"}),
        json!({"cpu": "100", "memory": "200Gi"}),
    );
    let mut history = ScalerHistory::default();
    // Karpenter keeps no time for it: the first pass that sees it starts the wait.
    assert_eq!(at(0).node_pool_seen(&full, Some(true), &mut history), None);
    assert_eq!(at(14).node_pool_seen(&full, Some(true), &mut history), None);
    let problem = at(16)
        .node_pool_seen(&full, Some(true), &mut history)
        .unwrap();
    assert_eq!(problem.kind(), POOL_AT_LIMIT);
    assert_eq!(problem.reason, Some(ProblemReason::AtResourceLimit));
    assert_eq!(problem.since, Some(at(0).now));
    assert_eq!(
        problem.summary(),
        "NodePool has been at one of its resource limits for longer than its threshold"
    );

    // Below again: the wait starts over.
    let room = limited(json!({"cpu": "100"}), json!({"cpu": "96"}));
    assert_eq!(at(17).node_pool_seen(&room, Some(true), &mut history), None);
    assert_eq!(at(18).node_pool_seen(&full, Some(true), &mut history), None);

    // The wait is the shared at-limit setting.
    let mut history = ScalerHistory::default();
    at(0)
        .with_at_limit_after(60)
        .node_pool_seen(&full, Some(true), &mut history);
    assert!(
        at(2)
            .with_at_limit_after(60)
            .node_pool_seen(&full, Some(true), &mut history)
            .is_some()
    );
}

#[test]
fn only_a_reached_non_zero_limit_counts() {
    let is_at_limit = |limits: Value, resources: Value| limited(limits, resources).at_limit();
    // Units differ between the limit and what was provisioned.
    assert!(is_at_limit(json!({"cpu": "8"}), json!({"cpu": "8000m"})));
    assert!(is_at_limit(
        json!({"memory": "1Gi"}),
        json!({"memory": "1073741824"})
    ));
    assert!(is_at_limit(json!({"nodes": "3"}), json!({"nodes": "4"})));
    assert!(!is_at_limit(json!({"cpu": "8"}), json!({"cpu": "7900m"})));
    // A limit of zero stops a NodePool on purpose.
    assert!(!is_at_limit(json!({"cpu": "0"}), json!({"cpu": "0"})));
    // Nothing provisioned of the resource, no limits, or a quantity Flint cannot read.
    assert!(!is_at_limit(
        json!({"nvidia.com/gpu": "4"}),
        json!({"cpu": "8"})
    ));
    assert!(!is_at_limit(json!(null), json!({"cpu": "8"})));
    assert!(!is_at_limit(json!({"cpu": "lots"}), json!({"cpu": "8"})));
    // A static NodePool keeps its replicas and does not autoscale.
    let fixed = pool_with(
        json!({"replicas": 3, "limits": {"nodes": "3"}}),
        json!({"resources": {"nodes": "3"}, "conditions": healthy_conditions()}),
    );
    assert!(!fixed.at_limit());
}

#[test]
fn cannot_scale_comes_before_a_limit() {
    let mut both = limited(json!({"cpu": "10"}), json!({"cpu": "10"}));
    both.status.as_mut().unwrap().conditions = Some(vec![
        serde_json::from_value(condition(
            "NodeRegistrationHealthy",
            "False",
            "RegistrationFailed",
            30,
        ))
        .unwrap(),
    ]);
    let mut history = ScalerHistory::default();
    at(-20).node_pool_seen(&both, Some(true), &mut history);
    let problem = at(0)
        .node_pool_seen(&both, Some(true), &mut history)
        .unwrap();
    assert_eq!(problem.kind(), POOL_CANNOT);
}

// A fresh failure still in its grace does not hide a limit reached long before.
#[test]
fn a_limit_is_judged_apart_from_a_failure_in_its_grace() {
    let full = limited(json!({"cpu": "10"}), json!({"cpu": "10"}));
    let mut failing = full.clone();
    failing.status.as_mut().unwrap().conditions = Some(vec![
        serde_json::from_value(condition("Ready", "False", "NodeClassReady", 0)).unwrap(),
        serde_json::from_value(condition("NodeClassReady", "False", "NodeClassNotReady", 0))
            .unwrap(),
    ]);
    let mut history = ScalerHistory::default();
    at(-20).node_pool_seen(&full, Some(true), &mut history);
    let problem = at(0)
        .node_pool_seen(&failing, Some(true), &mut history)
        .unwrap();
    assert_eq!(problem.kind(), POOL_AT_LIMIT);
    assert_eq!(problem.since, Some(at(-20).now));
    // Both past their waits: the one that has lasted longer decides.
    let problem = at(10)
        .node_pool_seen(&failing, Some(true), &mut history)
        .unwrap();
    assert_eq!(problem.kind(), POOL_AT_LIMIT);
}

// `NodeRegistrationHealthy` stays False on a NodePool that launches nothing, so it counts only
// while a NodeClaim of the pool is on its way in, or was lately.
#[test]
fn registration_failures_count_only_while_the_pool_launches() {
    let unhealthy = [pool(vec![condition(
        "NodeRegistrationHealthy",
        "False",
        "RegistrationFailed",
        60,
    )])];
    let joining = [registered(
        "a",
        condition("Initialized", "Unknown", "StartupTaintsExist", 1),
    )];
    let joined = [registered(
        "b",
        condition("Initialized", "True", "Initialized", 10),
    )];
    let mut history = ScalerHistory::default();
    // Idle, or with only nodes that have joined: nothing launches.
    assert!(
        at(0)
            .node_pools(&unhealthy, Some(&[][..]), &mut history)
            .is_empty()
    );
    assert!(
        at(0)
            .node_pools(&unhealthy, Some(&joined[..]), &mut history)
            .is_empty()
    );

    let problems = at(1).node_pools(&unhealthy, Some(&joining[..]), &mut history);
    assert_eq!(problems.len(), 1);
    assert_eq!(
        problems[0].reason,
        Some(ProblemReason::NodeRegistrationUnhealthy)
    );
    // Still counted while the NodeClaims cannot be read, and for a while after the last launch.
    assert_eq!(
        at(2)
            .node_pools(&unhealthy, None::<&[NodeClaim]>, &mut history)
            .len(),
        1
    );
    assert_eq!(
        at(20)
            .node_pools(&unhealthy, Some(&[][..]), &mut history)
            .len(),
        1
    );
    assert!(
        at(32)
            .node_pools(&unhealthy, Some(&[][..]), &mut history)
            .is_empty()
    );
    // A NodeClaim of another pool says nothing about this one.
    let mut other = joining[0].clone();
    other.metadata.owner_references.as_mut().unwrap()[0].name = "gpu".to_owned();
    let mut history = ScalerHistory::default();
    assert!(
        at(0)
            .node_pools(&unhealthy, Some(&[other][..]), &mut history)
            .is_empty()
    );
}

#[test]
fn a_deleting_node_pool_or_node_claim_has_no_problem() {
    let mut broken = pool(vec![condition("Ready", "False", "NodeClassReady", 60)]);
    broken.metadata.deletion_timestamp = Some(Time(at(-5).now));
    assert_eq!(at(0).node_pool(&broken), None);

    let mut stuck = registered(
        "a",
        condition("Initialized", "Unknown", "StartupTaintsExist", 18),
    );
    stuck.metadata.deletion_timestamp = Some(Time(at(-5).now));
    assert_eq!(at(0).node_claim(&stuck), None);
}

#[test]
fn a_node_claim_whose_node_never_initializes_is_a_problem_after_the_grace() {
    let stuck = registered(
        "a",
        condition("Initialized", "Unknown", "StartupTaintsExist", 18),
    );
    // Registered 18 minutes before minute 0: within the grace at minute -9.
    assert_eq!(at(-9).node_claim(&stuck), None);
    let problem = at(0).node_claim(&stuck).unwrap();
    assert_eq!(problem.kind(), CLAIM_STUCK);
    assert_eq!(problem.reason, Some(ProblemReason::NodeClaimNotInitialized));
    assert_eq!(problem.since, Some(at(-18).now));
    assert_eq!(
        subject(&problem),
        (Scaler::NodeClaim, "", "a", Some("nc-a"))
    );
    // Grouped under its NodePool.
    let owner = problem.owner.clone().unwrap();
    assert_eq!(
        (owner.group.as_str(), owner.kind.as_str()),
        ("karpenter.sh", "NodePool")
    );
    assert_eq!(owner.name, "general");
    assert_eq!(
        problem.summary(),
        "NodeClaim's node joined but has not finished initializing"
    );

    let fine = registered("a", condition("Initialized", "True", "Initialized", 15));
    assert_eq!(at(0).node_claim(&fine), None);
}

// A node that is not ready is the node's own problem, and a reboot is Karpenter's doing.
#[test]
fn a_node_claim_waiting_on_a_node_not_ready_or_a_reboot_is_left_to_the_node() {
    for reason in ["NodeNotReady", "Rebooting"] {
        let waiting = registered("a", condition("Initialized", "Unknown", reason, 18));
        assert_eq!(at(0).node_claim(&waiting), None, "{reason}");
    }
}

// Karpenter deletes a NodeClaim that has not launched in five minutes or registered in fifteen
// and launches another: each would be a new problem, so the NodePool reports the pattern.
#[test]
fn a_node_claim_still_launching_or_registering_is_not_a_problem() {
    let launching = claim(
        "a",
        60,
        vec![condition("Launched", "Unknown", "LaunchFailed", 60)],
    );
    assert_eq!(at(0).node_claim(&launching), None);
    let registering = claim(
        "a",
        60,
        vec![
            condition("Launched", "True", "Launched", 59),
            condition("Registered", "Unknown", "NodeNotFound", 59),
        ],
    );
    assert_eq!(at(0).node_claim(&registering), None);
    assert_eq!(at(0).node_claim(&claim("a", 60, vec![])), None);
}

#[test]
fn a_node_claim_matched_to_several_nodes_is_a_problem() {
    let doubled = claim(
        "a",
        30,
        vec![
            condition("Launched", "True", "Launched", 29),
            condition("Registered", "False", "MultipleNodesFound", 28),
        ],
    );
    let problem = at(0).node_claim(&doubled).unwrap();
    assert_eq!(problem.reason, Some(ProblemReason::MultipleNodesFound));
    assert_eq!(problem.summary(), "NodeClaim's node failed to register");
}

// Waiting does not fix a NodeClaim matched to several nodes, so it waits only the short grace.
#[test]
fn a_node_claim_matched_to_several_nodes_waits_only_the_short_grace() {
    let doubled = claim(
        "a",
        30,
        vec![
            condition("Launched", "True", "Launched", 29),
            condition("Registered", "False", "MultipleNodesFound", 3),
        ],
    );
    assert!(at(0).node_claim(&doubled).is_some());
    assert_eq!(at(-2).node_claim(&doubled), None);
}

// Drift is replaced at the pace disruption budgets allow, which may be never on purpose.
#[test]
fn a_drifted_node_claim_is_not_a_problem() {
    // Its node would otherwise be stuck initializing.
    let mut drifted = registered(
        "a",
        condition("Initialized", "Unknown", "StartupTaintsExist", 18),
    );
    assert!(at(0).node_claim(&drifted).is_some());
    let conditions = drifted
        .status
        .as_mut()
        .unwrap()
        .conditions
        .as_mut()
        .unwrap();
    conditions.push(
        serde_json::from_value(condition("Drifted", "True", "NodePoolDrifted", 600)).unwrap(),
    );
    assert_eq!(at(0).node_claim(&drifted), None);
}

#[test]
fn deleted_node_pools_and_claims_are_forgotten() {
    let broken = [pool(vec![condition(
        "Ready",
        "False",
        "NodeClassReady",
        60,
    )])];
    let stuck = [registered(
        "a",
        condition("Initialized", "Unknown", "StartupTaintsExist", 18),
    )];
    let mut pools = ScalerHistory::default();
    let mut claims = ScalerHistory::default();
    assert_eq!(
        at(0)
            .node_pools(&broken, None::<&[NodeClaim]>, &mut pools)
            .len(),
        1
    );
    assert_eq!(at(0).node_claims(&stuck, &mut claims).len(), 1);
    assert_eq!((pools.len(), claims.len()), (1, 1));
    at(1).node_pools(&[], None::<&[NodeClaim]>, &mut pools);
    at(1).node_claims(&[], &mut claims);
    assert!(pools.is_empty() && claims.is_empty());
}

#[test]
fn node_pools_and_claims_read_from_karpenter_v1_with_only_what_problems_need() {
    use kube::Resource as _;
    assert_eq!(
        NodePool::url_path(&(), None),
        "/apis/karpenter.sh/v1/nodepools"
    );
    assert_eq!(
        NodeClaim::url_path(&(), None),
        "/apis/karpenter.sh/v1/nodeclaims"
    );
    for scaler in [Scaler::NodePool, Scaler::NodeClaim] {
        assert_eq!(scaler.group(), "karpenter.sh");
        assert_eq!(Scaler::ALL[scaler.index()], scaler);
    }
    assert_eq!(Scaler::NodePool.kind(), "NodePool");
    assert_eq!(Scaler::NodeClaim.resource(), "nodeclaims");
    // The templates and requirements are never kept.
    let text = serde_json::to_string(&pool(healthy_conditions())).unwrap();
    assert!(!text.contains("nodeClassRef"), "{text}");
    let initialized = condition("Initialized", "True", "Initialized", 15);
    let text = serde_json::to_string(&registered("a", initialized)).unwrap();
    assert!(
        !text.contains("requirements") && !text.contains("providerID"),
        "{text}"
    );
}

/// A condition with its own message.
fn told(type_: &str, status: &str, reason: &str, message: &str) -> Value {
    json!({"type": type_, "status": status, "reason": reason, "message": message,
           "lastTransitionTime": ago(30)})
}

fn at_limit_problem(pool: &NodePool) -> Problem {
    let mut history = ScalerHistory::default();
    at(0).node_pool_seen(pool, Some(true), &mut history);
    at(16)
        .node_pool_seen(pool, Some(true), &mut history)
        .unwrap()
}

#[test]
fn a_node_pool_at_a_limit_says_which_limit() {
    // Both limits reached: the first by name is the one shown, in Karpenter's own quantities.
    let full = limited(
        json!({"cpu": "96", "memory": "400Gi"}),
        json!({"cpu": "96", "memory": "400Gi"}),
    );
    let problem = at_limit_problem(&full);
    assert_eq!(
        problem.detail,
        Some(ProblemDetail::Limit(ResourceLimit {
            resource: "cpu".into(),
            used: "96".into(),
            limit: "96".into(),
        }))
    );
    assert_eq!(
        problem.description(),
        "NodePool has been at one of its resource limits for longer than its threshold \u{2014} now at its cpu limit (96 of 96)"
    );
    // The summary stays Flint's own, for notifications.
    assert_eq!(
        problem.summary(),
        "NodePool has been at one of its resource limits for longer than its threshold"
    );

    let memory = limited(
        json!({"cpu": "96", "memory": "1Gi"}),
        json!({"cpu": "40", "memory": "1073741824"}),
    );
    assert_eq!(
        at_limit_problem(&memory).description(),
        "NodePool has been at one of its resource limits for longer than its threshold \u{2014} now at its memory limit (1073741824 of 1Gi)"
    );
}

#[test]
fn a_limit_that_does_not_read_as_a_resource_is_not_shown() {
    let odd = limited(
        json!({"cpu has spaces": "4"}),
        json!({"cpu has spaces": "4"}),
    );
    let problem = at_limit_problem(&odd);
    assert_eq!(problem.detail, None);
    assert_eq!(problem.description(), problem.summary());
    assert!(ResourceLimit::new("nvidia.com/gpu", "4", "4").is_some());
    assert!(ResourceLimit::new("cpu", "4 \u{202e}", "4").is_none());
    assert!(ResourceLimit::new("", "4", "4").is_none());
    assert!(ResourceLimit::new("cpu", &"9".repeat(33), "4").is_none());
}

#[test]
fn a_node_pool_that_cannot_scale_shows_its_condition_message() {
    // The condition that names the cause, not Ready's pointer to it.
    let class = pool(vec![
        told("Ready", "False", "NodeClassReady", "NodeClassReady=False"),
        told(
            "NodeClassReady",
            "False",
            "NodeClassNotFound",
            "EC2NodeClass default not found",
        ),
    ]);
    let problem = at(0).node_pool(&class).unwrap();
    assert_eq!(
        problem.description(),
        "NodePool cannot launch nodes: its NodeClass is not ready \u{2014} EC2NodeClass default not found"
    );

    // With no known reason, the message takes the place of "see its conditions".
    let unknown = pool(vec![told(
        "Ready",
        "False",
        "Other",
        "waiting on the quota",
    )]);
    let problem = at(0).node_pool(&unknown).unwrap();
    assert_eq!(
        problem.summary(),
        "NodePool is not ready: see its conditions"
    );
    assert_eq!(
        problem.description(),
        "NodePool is not ready: waiting on the quota"
    );

    // No message, or only spaces: the summary alone.
    let silent = pool(vec![told("Ready", "False", "Other", "  ")]);
    let problem = at(0).node_pool(&silent).unwrap();
    assert_eq!(problem.detail, None);
    assert_eq!(
        problem.description(),
        "NodePool is not ready: see its conditions"
    );
}

#[test]
fn a_condition_message_is_reduced_like_any_server_text() {
    let leaky = pool(vec![told(
        "Ready",
        "False",
        "Other",
        "assume role failed: token \"hunter2-secret\" Authorization: Bearer abcdefghijklmnop\nsecond line",
    )]);
    let description = at(0).node_pool(&leaky).unwrap().description().into_owned();
    assert!(description.starts_with("NodePool is not ready: assume role failed"));
    assert!(!description.contains("hunter2-secret"), "{description}");
    assert!(!description.contains("abcdefghijklmnop"), "{description}");
    assert!(!description.contains("second line"), "{description}");

    let long = pool(vec![told("Ready", "False", "Other", &"x".repeat(5_000))]);
    let description = at(0).node_pool(&long).unwrap().description().into_owned();
    assert!(description.chars().count() < 300, "{}", description.len());
}

#[test]
fn a_stuck_node_claim_shows_its_condition_message() {
    let stuck = registered(
        "a",
        json!({"type": "Initialized", "status": "Unknown", "reason": "StartupTaintsExist",
               "message": "StartupTaint \"node.cilium.io/agent-not-ready\" remains",
               "lastTransitionTime": ago(18)}),
    );
    let problem = at(0).node_claim(&stuck).unwrap();
    assert_eq!(
        problem.description(),
        "NodeClaim's node joined but has not finished initializing \u{2014} StartupTaint \"…\" remains"
    );
}
