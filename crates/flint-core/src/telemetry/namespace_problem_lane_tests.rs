use std::convert::Infallible;

use jiff::{SignedDuration, Timestamp};
use serde_json::json;

use super::*;
use crate::dashboard::ProblemSummariser;
use crate::namespace_problem_watch::evaluate;
use crate::problems::{ProblemWaits, WORKLOAD_HOLD_DOWN};

#[allow(
    clippy::disallowed_methods,
    reason = "the test uses an in-process transport"
)]
fn lane() -> NamespaceProblemLane {
    let service = tower::service_fn(|_: http::Request<kube::client::Body>| async {
        Ok::<_, Infallible>(http::Response::new(kube::client::Body::empty()))
    });
    NamespaceProblemLane::new(
        Client::new(service, "demo"),
        Target::default(),
        RequestGate::default(),
        Arc::new(Semaphore::new(1)),
        TelemetryTiming::default(),
    )
}

fn set_current<K: Tracked>(store: &mut super::super::objects::KindStore<K>, items: Vec<K>) {
    store.replace(
        items
            .into_iter()
            .map(|mut item| {
                let extra = item.trim();
                (item, extra)
            })
            .collect(),
    );
    store.check = KindCheck::Current;
}

#[tokio::test]
async fn certified_lanes_use_the_shared_problem_counts_and_waits() {
    let now = Timestamp::from_second(1_800_000_000).unwrap();
    let demo = lane();
    let empty = lane();
    let unreadable = lane();
    let crash = |name| {
        json!({
            "name": name, "ready": false, "restartCount": 4,
            "image": "", "imageID": "",
            "state": {"waiting": {"reason": "CrashLoopBackOff"}},
        })
    };
    let crashing = serde_json::from_value(json!({
        "metadata": {"name": "crashing", "namespace": "demo", "uid": "crash"},
        "status": {"phase": "Running", "containerStatuses": [crash("one"), crash("two")]},
    }))
    .unwrap();
    let pending = serde_json::from_value(json!({
        "metadata": {"name": "pending", "namespace": "demo", "uid": "pending",
            "creationTimestamp": (now - SignedDuration::from_secs(30)).to_string()},
        "status": {"phase": "Pending"},
    }))
    .unwrap();
    let deployment = serde_json::from_value(json!({
        "metadata": {"name": "web", "namespace": "demo", "uid": "web"},
        "spec": {"replicas": 3, "selector": {}, "template": {}},
        "status": {"replicas": 3, "updatedReplicas": 3, "availableReplicas": 1,
            "conditions": [{"type": "Available", "status": "False"}]},
    }))
    .unwrap();
    let stateful_set = serde_json::from_value(json!({
        "metadata": {"name": "db", "namespace": "demo", "uid": "db"},
        "spec": {"replicas": 3, "serviceName": "db", "selector": {}, "template": {}},
        "status": {"replicas": 3, "readyReplicas": 1, "currentReplicas": 3, "updatedReplicas": 3},
    }))
    .unwrap();
    {
        let mut stores = demo.0.shared.stores();
        set_current(&mut stores.pods, vec![crashing, pending]);
        set_current(&mut stores.deployments, vec![deployment]);
        set_current(&mut stores.stateful_sets, vec![stateful_set]);
        set_current(&mut stores.daemon_sets, vec![]);
        stores.replica_sets.invalidate(KindCheck::Failed(failure_of(
            &kube::Error::Api(Box::new(kube::core::Status {
                code: 403,
                ..Default::default()
            })),
            &Target::default(),
        )));
    }
    {
        let mut stores = empty.0.shared.stores();
        set_current(&mut stores.pods, vec![]);
        set_current(&mut stores.deployments, vec![]);
        set_current(&mut stores.stateful_sets, vec![]);
        set_current(&mut stores.daemon_sets, vec![]);
    }
    {
        let mut stores = unreadable.0.shared.stores();
        set_current(&mut stores.pods, vec![]);
        set_current(&mut stores.deployments, vec![]);
        set_current(&mut stores.stateful_sets, vec![]);
    }

    let mut summariser = ProblemSummariser::default();
    let mut pass = |now, pending_after| {
        evaluate(
            &Arc::from("cluster"),
            [
                ("demo", &demo),
                ("empty", &empty),
                ("unreadable", &unreadable),
            ]
            .into_iter(),
            &mut summariser,
            now,
            ProblemWaits {
                pending_after,
                ..Default::default()
            },
            &Default::default(),
        )
    };
    let initial = pass(now, 60);
    assert_eq!(
        initial.get("demo"),
        Some(2),
        "one failing pod and one Deployment"
    );
    assert_eq!(initial.get("empty"), Some(0));
    assert_eq!(initial.get("unreadable"), None);
    assert_eq!(
        pass(now, 10).get("demo"),
        Some(3),
        "Pending passes the new wait"
    );
    let later = now + WORKLOAD_HOLD_DOWN;
    assert_eq!(
        pass(later, 10).get("demo"),
        Some(4),
        "the StatefulSet has settled"
    );

    demo.0.shared.stores().daemon_sets.check = KindCheck::Starting;
    assert_eq!(pass(later, 10).get("demo"), None);
    demo.0.shared.stores().daemon_sets.check = KindCheck::Current;
    assert_eq!(
        pass(later, 10).get("demo"),
        Some(4),
        "another kind's gap did not restart the StatefulSet's hold-down"
    );
}
