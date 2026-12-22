//! Full objects and metrics shared by the UP-69 core and app tests.

use flint_e2e::fake_api::clock::FIXTURE_NOW_SECONDS;
use flint_e2e::fake_api::{FakeApiServer, FakePod, Gvr, MetricsTarget};
use k8s_openapi::jiff::Timestamp;
use serde_json::{Value, json};

pub const DEMO: &str = "demo";
pub const OTHER: &str = "other";
pub const HEALTHY: &str = "healthy";
pub const SHORT_DB: &str = "short-db";

fn ago(minutes: i64) -> String {
    Timestamp::from_second(FIXTURE_NOW_SECONDS - minutes * 60)
        .unwrap()
        .to_string()
}

pub fn populate(server: &FakeApiServer) {
    // Recorded system pods have Table rows without specs. Replace the recorded pod set with
    // full objects so the all-namespaces requests lane can tally every row.
    let pods = Gvr::core("pods");
    for row in server.rows(&pods) {
        server.remove_object(&pods, row.namespace(), row.name());
    }
    server.set_object(
        &Gvr::core("namespaces"),
        json!({
            "apiVersion": "v1",
            "kind": "Namespace",
            "metadata": {"name": OTHER, "creationTimestamp": ago(600)},
            "status": {"phase": "Active"},
        }),
    );

    let mut crashing = FakePod::new(DEMO, "crashing", &["app"])
        .restarted("app")
        .restarted("app")
        .restarted("app")
        .restarted("app")
        .waiting("app", "CrashLoopBackOff")
        .into_json();
    // Pod-level requests replace the container's requests, then overhead adds 25m and 8Mi.
    crashing["spec"]["containers"][0]["resources"] = resources("100m", "32Mi");
    crashing["spec"]["resources"] = resources("200m", "64Mi");
    crashing["spec"]["overhead"] = json!({"cpu": "25m", "memory": "8Mi"});
    server.add_pod(FakePod::from_json(aged(crashing)));

    let mut healthy = requested_pod(DEMO, HEALTHY, "150m", "96Mi");
    // CPU peaks during init at 50m + 225m. Memory peaks in steady state at 96Mi + 16Mi.
    healthy["spec"]["initContainers"] = json!([
        {"name": "sidecar", "restartPolicy": "Always", "resources": resources("50m", "16Mi")},
        {"name": "setup", "resources": resources("225m", "32Mi")},
    ]);
    server.add_pod(FakePod::from_json(aged(healthy)));
    server.add_pod(FakePod::from_json(aged(requested_pod(
        OTHER, "worker", "100m", "32Mi",
    ))));

    server.set_object(
        &Gvr::new("apps", "v1", "deployments"),
        workload(
            "Deployment",
            "short-deploy",
            json!({"replicas": 3, "selector": {}, "template": {}}),
            json!({
                "replicas": 3, "updatedReplicas": 3, "availableReplicas": 1,
                "conditions": [
                    condition("Available", "False", "MinimumReplicasUnavailable"),
                    condition("Progressing", "True", "NewReplicaSetAvailable"),
                ],
            }),
        ),
    );
    server.set_object(
        &Gvr::new("apps", "v1", "statefulsets"),
        workload(
            "StatefulSet",
            SHORT_DB,
            json!({"replicas": 3, "serviceName": "db", "selector": {}, "template": {}}),
            json!({
                "replicas": 3, "readyReplicas": 1, "availableReplicas": 1,
                "currentReplicas": 3, "updatedReplicas": 3,
            }),
        ),
    );
}

pub fn set_metrics(server: &FakeApiServer) {
    let pods = Gvr::new("metrics.k8s.io", "v1beta1", "pods");
    for row in server.rows(&pods) {
        server.remove_object(&pods, row.namespace(), row.name());
    }
    server.set_metrics(&MetricsTarget::pod(DEMO, "crashing"), "20m", "16Mi");
    server.set_metrics(&MetricsTarget::pod(DEMO, HEALTHY), "40m", "32Mi");
    server.set_metrics(&MetricsTarget::pod(OTHER, "worker"), "15m", "8Mi");
}

/// A pod created before the metrics windows open, so that its samples can be its own.
pub fn aged(mut pod: Value) -> Value {
    pod["metadata"]["creationTimestamp"] = ago(600).into();
    pod
}

pub fn requested_pod(namespace: &str, name: &str, cpu: &str, memory: &str) -> Value {
    let mut pod = FakePod::new(namespace, name, &["app"]).into_json();
    pod["spec"]["containers"][0]["resources"] = resources(cpu, memory);
    pod
}

fn resources(cpu: &str, memory: &str) -> Value {
    json!({"requests": {"cpu": cpu, "memory": memory}})
}

fn workload(kind: &str, name: &str, spec: Value, status: Value) -> Value {
    json!({
        "apiVersion": "apps/v1",
        "kind": kind,
        "metadata": {
            "name": name, "namespace": DEMO, "uid": format!("uid-{name}"),
            "creationTimestamp": ago(600),
        },
        "spec": spec,
        "status": status,
    })
}

fn condition(kind: &str, status: &str, reason: &str) -> Value {
    json!({"type": kind, "status": status, "reason": reason,
           "lastTransitionTime": ago(120), "lastUpdateTime": ago(120)})
}
