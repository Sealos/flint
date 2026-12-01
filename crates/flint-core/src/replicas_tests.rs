use super::*;
use serde_json::{Value, json};
use std::cmp::Ordering;

fn facts(kind: ReplicaKind, spec: Value, status: Value) -> ReplicaFacts {
    let object = serde_json::from_value(json!({"spec": spec, "status": status})).unwrap();
    ReplicaFacts::from_object(kind, &object, Some(4))
}

#[test]
fn detects_only_the_builtin_replica_kinds() {
    for (group, name, kind, needs_object) in [
        ("apps", "ReplicaSet", ReplicaKind::ReplicaSet, false),
        (
            "",
            "ReplicationController",
            ReplicaKind::ReplicationController,
            false,
        ),
        ("apps", "Deployment", ReplicaKind::Deployment, true),
        ("apps", "StatefulSet", ReplicaKind::StatefulSet, true),
        ("apps", "DaemonSet", ReplicaKind::DaemonSet, true),
    ] {
        assert_eq!(ReplicaKind::detect(Some(group), name), Some(kind));
        assert_eq!(kind.needs_object(), needs_object);
        assert_eq!(ReplicaKind::detect(None, name), None);
        assert_eq!(ReplicaKind::detect(Some("custom.test"), name), None);
    }
    assert_eq!(ReplicaKind::detect(Some("batch"), "Job"), None);
    assert_eq!(
        ReplicaKind::detect(Some("apps"), "ReplicationController"),
        None
    );
}

#[test]
fn replica_sets_and_replication_controllers_use_counts_only() {
    for kind in [ReplicaKind::ReplicaSet, ReplicaKind::ReplicationController] {
        let facts = ReplicaFacts::from_cells(kind, 1, 2, 3);
        assert_eq!(facts.rollout(), Rollout::None);
        assert_eq!(facts.health(), Health::Amber);
        assert_eq!(facts.updated, None);
        assert_eq!(facts.text(), "1/2 · 3 current");
        assert_eq!(facts.details(), "");
    }
}

#[test]
fn deployments_and_stateful_sets_default_desired_and_use_total_replicas() {
    for kind in [ReplicaKind::Deployment, ReplicaKind::StatefulSet] {
        let omitted = facts(kind, json!({}), Value::Null);
        assert_eq!((omitted.ready, omitted.desired, omitted.current), (0, 1, 0));
        assert_eq!(omitted.updated, Some(0));
        assert_eq!(omitted.available, Some(0));
        assert_eq!(omitted.observed_generation, Some(0));
        let counted = facts(
            kind,
            json!({"replicas": 3}),
            json!({
                "replicas": 4, "currentReplicas": 2, "readyReplicas": 1,
                "updatedReplicas": 3, "availableReplicas": 1, "observedGeneration": 4,
            }),
        );
        assert_eq!((counted.ready, counted.desired, counted.current), (1, 3, 4));
        assert_eq!(counted.updated, Some(3));
        assert_eq!(counted.available, Some(1));
        assert_eq!(counted.rollout(), Rollout::RollingOut);
    }
}

#[test]
fn daemon_sets_use_the_scheduled_counts() {
    let facts = facts(
        ReplicaKind::DaemonSet,
        json!({}),
        json!({
            "numberReady": 2, "desiredNumberScheduled": 3, "currentNumberScheduled": 3,
            "updatedNumberScheduled": 3, "numberAvailable": 1, "observedGeneration": 4,
        }),
    );
    assert_eq!((facts.ready, facts.desired, facts.current), (2, 3, 3));
    assert_eq!(facts.updated, Some(3));
    assert_eq!(facts.available, Some(1));
    assert_eq!(facts.observed_generation, Some(4));
    assert_eq!(facts.rollout(), Rollout::None);
    assert_eq!(facts.health(), Health::Amber);
}

#[test]
fn each_rollout_signal_is_sufficient_and_unknown_signals_are_ignored() {
    let kind = ReplicaKind::Deployment;
    let counts = ReplicaFacts::from_cells(kind, 0, 3, 3);
    for (updated, current, generation, observed, rollout) in [
        (Some(2), 3, Some(4), Some(4), Rollout::RollingOut),
        (Some(3), 4, Some(4), Some(4), Rollout::RollingOut),
        (Some(3), 3, Some(4), Some(3), Rollout::RollingOut),
        (None, 4, Some(4), Some(3), Rollout::RollingOut),
        (Some(3), 3, Some(4), Some(4), Rollout::None),
        (None, 4, Some(4), None, Rollout::None),
        (Some(3), 3, None, Some(0), Rollout::None),
    ] {
        let facts = ReplicaFacts {
            updated,
            current,
            generation,
            observed_generation: observed,
            ..counts.clone()
        };
        assert_eq!(facts.rollout(), rollout);
        assert_eq!(
            facts.health(),
            if rollout == Rollout::RollingOut {
                Health::Amber
            } else {
                Health::Red
            }
        );
    }
    let new = facts(kind, json!({"replicas": 3}), json!({}));
    assert_eq!(new.health(), Health::Amber);
    assert_eq!(new.text(), "0/3 · 0 current ↻ rolling out");
    assert_eq!(new.details(), "0 up-to-date\n0 available\nrolling out");
}

#[test]
fn a_paused_deployment_wins_over_stuck_and_a_stuck_one_uses_its_progress_message() {
    let kind = ReplicaKind::Deployment;
    let spec = json!({"replicas": 1});
    let paused_spec = json!({"replicas": 1, "paused": true});
    let paused = facts(kind, paused_spec.clone(), json!({}));
    assert_eq!(paused.rollout(), Rollout::Paused);
    assert_eq!(paused.health(), Health::Red);
    assert_eq!(paused.text(), "0/1 · 0 current paused");
    assert_eq!(paused.details(), "0 up-to-date\n0 available\npaused");

    for (message, detail) in [
        ("Pods could not start", "Pods could not start"),
        ("", "Progress deadline exceeded"),
    ] {
        let status = json!({"replicas": 1, "readyReplicas": 1, "observedGeneration": 4,
            "conditions": [
            {"type": "Available", "reason": "ProgressDeadlineExceeded", "message": "wrong condition"},
            {"type": "Progressing", "reason": "ProgressDeadlineExceeded", "message": message}
        ]});
        let stuck = facts(kind, spec.clone(), status.clone());
        assert_eq!(stuck.rollout(), Rollout::Stuck);
        assert_eq!(stuck.health(), Health::Red);
        assert_eq!(stuck.text(), "1/1 stuck");
        assert_eq!(
            stuck.details(),
            format!("0 up-to-date\n0 available\n{detail}")
        );
        // pausing the stuck rollout, or editing the spec, takes the old deadline off the row
        assert_eq!(
            facts(kind, paused_spec.clone(), status.clone()).rollout(),
            Rollout::Paused
        );
        let edited = json!({"observedGeneration": 3, "replicas": 1, "readyReplicas": 1,
            "conditions": status["conditions"]});
        let edited = facts(kind, spec.clone(), edited);
        assert!(edited.stuck.is_some());
        assert_eq!(edited.rollout(), Rollout::RollingOut);
        assert_eq!(edited.health(), Health::Green);
        assert_eq!(
            facts(ReplicaKind::StatefulSet, spec.clone(), status).stuck,
            None
        );
    }
}

#[test]
fn a_starting_deployment_stays_rolling_out_until_progressing_reports_it_complete() {
    let kind = ReplicaKind::Deployment;
    let spec = json!({"replicas": 3});
    for (reason, rollout, health) in [
        ("ReplicaSetUpdated", Rollout::RollingOut, Health::Amber),
        ("NewReplicaSetCreated", Rollout::RollingOut, Health::Amber),
        ("FoundNewReplicaSet", Rollout::RollingOut, Health::Amber),
        ("NewReplicaSetAvailable", Rollout::None, Health::Red),
    ] {
        // every pod exists and is up to date, none is ready yet
        let starting = facts(
            kind,
            spec.clone(),
            json!({"replicas": 3, "updatedReplicas": 3, "observedGeneration": 4,
                "conditions": [{"type": "Progressing", "reason": reason}]}),
        );
        assert_eq!(starting.rollout(), rollout, "{reason}");
        assert_eq!(starting.health(), health, "{reason}");
    }
    let wrong_condition = facts(
        kind,
        spec,
        json!({"replicas": 3, "updatedReplicas": 3, "observedGeneration": 4,
            "conditions": [{"type": "Available", "reason": "ReplicaSetUpdated"}]}),
    );
    assert_eq!(wrong_condition.rollout(), Rollout::None);
}

#[test]
fn partitioned_and_on_delete_workloads_show_the_strategy_without_a_marker() {
    for (kind, ty, partition, update, rollout, detail) in [
        (
            ReplicaKind::StatefulSet,
            "RollingUpdate",
            2,
            UpdateMode::Partitioned,
            Rollout::Partitioned,
            "partitioned",
        ),
        (
            ReplicaKind::StatefulSet,
            "OnDelete",
            0,
            UpdateMode::OnDelete,
            Rollout::OnDelete,
            "on delete",
        ),
        (
            ReplicaKind::DaemonSet,
            "OnDelete",
            0,
            UpdateMode::OnDelete,
            Rollout::OnDelete,
            "on delete",
        ),
    ] {
        let facts = facts(
            kind,
            json!({"replicas": 3, "updateStrategy": {
                "type": ty, "rollingUpdate": {"partition": partition}
            }}),
            json!({"replicas": 3, "desiredNumberScheduled": 3, "currentNumberScheduled": 3}),
        );
        assert_eq!(facts.update, update);
        assert_eq!(facts.rollout(), rollout);
        assert_eq!(facts.health(), Health::Red);
        assert_eq!(facts.text(), "0/3");
        assert_eq!(facts.details(), detail);
    }
    let unpartitioned = facts(
        ReplicaKind::StatefulSet,
        json!({"updateStrategy": {"type": "RollingUpdate"}}),
        json!({}),
    );
    assert_eq!(unpartitioned.rollout(), Rollout::RollingOut);
}

#[test]
fn health_then_ready_share_order_the_keys() {
    let counts = |ready, desired, current| {
        ReplicaFacts::from_cells(ReplicaKind::ReplicaSet, ready, desired, current)
    };
    let red = counts(0, 2, 2);
    let amber_low = counts(1, 4, 4);
    let amber_high = counts(2, 3, 3);
    let green = counts(3, 3, 3);
    let surge = counts(4, 3, 4);
    let extreme = counts(i64::MAX, 1, i64::MAX);
    let grey = counts(0, 0, 0);
    assert_eq!(surge.health(), Health::Green);
    assert_eq!(surge.text(), "4/3 · 4 current");
    assert_eq!(grey.health(), Health::Grey);
    assert_eq!(grey.sort_cmp(&counts(0, 0, 3)), Ordering::Equal);
    let ordered = [red, amber_low, amber_high, green, surge, extreme, grey];
    assert!(
        ordered
            .windows(2)
            .all(|pair| pair[0].sort_cmp(&pair[1]) == Ordering::Less
                && pair[1].sort_cmp(&pair[0]) == Ordering::Greater)
    );
    // shares a millionth apart are not tied by rounding
    let near = counts(1_000_000, 3_000_001, 3_000_001);
    let third = counts(333_333, 1_000_000, 1_000_000);
    assert_eq!(near.sort_cmp(&third), Ordering::Greater);
    assert_eq!(third.sort_cmp(&near), Ordering::Less);
    assert_eq!(counts(2, 4, 4).sort_cmp(&counts(1, 2, 2)), Ordering::Equal);
    assert!(!short_of_desired_not_rolling_out(1, 2, true));
    assert!(short_of_desired_not_rolling_out(1, 2, false));
    assert!(!short_of_desired_not_rolling_out(0, 0, false));
}
