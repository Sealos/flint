use k8s_openapi::api::core::v1::Pod;
use serde_json::{Value, json};

use super::effective;
use crate::metrics::Usage;

fn request(spec: Value, phase: &str) -> Usage {
    let pod: Pod =
        serde_json::from_value(json!({"spec": spec, "status": {"phase": phase}})).unwrap();
    effective(&pod)
}

fn container(name: &str, cpu: &str, memory: &str) -> Value {
    json!({"name": name, "resources": {"requests": {"cpu": cpu, "memory": memory}}})
}

fn sidecar(name: &str, cpu: &str, memory: &str) -> Value {
    let mut container = container(name, cpu, memory);
    container["restartPolicy"] = json!("Always");
    container
}

fn assert_requests(usage: Usage, cpu: &str, memory: &str) {
    assert_eq!(usage.cpu, cpu.parse().unwrap());
    assert_eq!(usage.memory, memory.parse().unwrap());
}

#[test]
fn adds_app_containers_and_overhead() {
    let spec = json!({
        "containers": [container("web", "250m", "128Mi"), container("worker", "50m", "32Mi")],
        "overhead": {"cpu": "10m", "memory": "8Mi"},
    });
    assert_requests(request(spec, "Running"), "310m", "168Mi");
}

#[test]
fn takes_peak_per_resource_and_only_adds_sidecars_already_started() {
    let spec = json!({
        "containers": [container("web", "100m", "120Mi")],
        "initContainers": [
            container("early", "500m", "64Mi"),
            sidecar("mesh", "60m", "30Mi"),
            container("later", "320m", "128Mi"),
            sidecar("logger", "100m", "20Mi"),
        ],
        "overhead": {"cpu": "5m", "memory": "4Mi"},
    });
    // The early init sets the CPU peak. Both sidecars overlap the app for the memory peak.
    assert_requests(request(spec, "Pending"), "505m", "174Mi");
}

#[test]
fn adds_earlier_sidecars_to_a_later_init_peak() {
    let spec = json!({
        "containers": [container("web", "100m", "10Mi")],
        "initContainers": [
            sidecar("mesh", "50m", "10Mi"),
            container("init", "200m", "30Mi"),
        ],
    });
    assert_requests(request(spec, "Running"), "250m", "40Mi");
}

#[test]
fn pod_level_requests_override_only_resources_set_and_overhead_still_adds() {
    let mut spec = json!({
        "containers": [container("web", "100m", "32Mi")],
        "initContainers": [container("init", "500m", "64Mi")],
        "resources": {"requests": {"cpu": "250m"}},
        "overhead": {"cpu": "10m", "memory": "8Mi"},
    });
    assert_requests(request(spec.clone(), "Running"), "260m", "72Mi");
    spec["resources"]["requests"]["memory"] = json!("128Mi");
    assert_requests(request(spec, "Running"), "260m", "136Mi");
}

#[test]
fn finished_pods_and_pods_without_requests_add_nothing() {
    let spec = json!({
        "containers": [container("job", "250m", "32Mi")],
        "overhead": {"cpu": "10m", "memory": "8Mi"},
    });
    for phase in ["Succeeded", "Failed"] {
        assert_eq!(request(spec.clone(), phase), Usage::default());
    }
    assert_eq!(
        request(json!({"containers": [{"name": "web"}]}), "Running"),
        Usage::default()
    );
}

#[test]
fn a_resize_down_in_progress_still_counts_the_allocated_request() {
    let pod: Pod = serde_json::from_value(json!({
        "spec": {"containers": [container("web", "100m", "64Mi")]},
        "status": {
            "phase": "Running",
            "containerStatuses": [{
                "name": "web", "image": "i", "imageID": "i", "ready": true, "restartCount": 0,
                "allocatedResources": {"cpu": "400m", "memory": "256Mi"},
                "resources": {"requests": {"cpu": "300m", "memory": "128Mi"}},
            }],
        },
    }))
    .unwrap();
    assert_requests(effective(&pod), "400m", "256Mi");
}

#[test]
fn a_resize_up_in_progress_counts_the_new_spec_and_other_containers_are_unaffected() {
    let pod: Pod = serde_json::from_value(json!({
        "spec": {"containers": [container("web", "500m", "64Mi"), container("side", "10m", "8Mi")]},
        "status": {
            "phase": "Running",
            "containerStatuses": [{
                "name": "web", "image": "i", "imageID": "i", "ready": true, "restartCount": 0,
                "allocatedResources": {"cpu": "100m", "memory": "64Mi"},
            }],
        },
    }))
    .unwrap();
    assert_requests(effective(&pod), "510m", "72Mi");
}
