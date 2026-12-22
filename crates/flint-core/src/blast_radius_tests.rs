use std::sync::{Arc, Mutex};

use http::{Request, Response};
use kube::Client;
use kube::client::Body;
use serde_json::json;

use super::*;
use crate::protection::WriteRefusal;
use crate::write_actions::ActionError;

/// A request the fake API server saw.
#[derive(Debug, Clone)]
struct Seen {
    path: String,
    query: String,
    accept: String,
}

type Reply = Arc<dyn Fn(&Seen) -> (u16, Value) + Send + Sync>;

/// A client answered by `reply` after `slow`, recording what it was sent.
#[allow(
    clippy::disallowed_methods,
    reason = "a test client answered in process, which reaches no server"
)]
fn fake(reply: Reply, slow: Duration) -> (Client, Arc<Mutex<Vec<Seen>>>) {
    let log: Arc<Mutex<Vec<Seen>>> = Arc::default();
    let seen = log.clone();
    let service = tower::service_fn(move |request: Request<Body>| {
        let (seen, reply) = (seen.clone(), reply.clone());
        async move {
            let entry = Seen {
                path: request.uri().path().to_owned(),
                query: request.uri().query().unwrap_or_default().to_owned(),
                accept: request
                    .headers()
                    .get("accept")
                    .and_then(|v| v.to_str().ok())
                    .unwrap_or_default()
                    .to_owned(),
            };
            seen.lock().unwrap().push(entry.clone());
            tokio::time::sleep(slow).await;
            let (code, value) = reply(&entry);
            Ok::<_, std::convert::Infallible>(
                Response::builder()
                    .status(code)
                    .header("content-type", "application/json")
                    .body(Body::from(serde_json::to_vec(&value).unwrap()))
                    .unwrap(),
            )
        }
    });
    (Client::new(service, "default"), log)
}

/// A gate that gives the fake's client, or refuses once `closed`.
struct TestGate {
    client: Client,
    closed: bool,
    asked: usize,
}

impl ActionGate for TestGate {
    async fn client(&mut self) -> Result<Client, ActionError> {
        self.asked += 1;
        if self.closed {
            return Err(ActionError::Refused(WriteRefusal::Protected {
                cluster: "dev".into(),
            }));
        }
        Ok(self.client.clone())
    }
}

fn gate(reply: impl Fn(&Seen) -> (u16, Value) + Send + Sync + 'static) -> TestGate {
    gate_slow(reply, Duration::ZERO)
}

fn gate_slow(
    reply: impl Fn(&Seen) -> (u16, Value) + Send + Sync + 'static,
    slow: Duration,
) -> TestGate {
    let (client, _) = fake(Arc::new(reply), slow);
    TestGate {
        client,
        closed: false,
        asked: 0,
    }
}

fn status(code: u16, reason: &str) -> (u16, Value) {
    (
        code,
        json!({"kind": "Status", "apiVersion": "v1", "status": "Failure", "code": code,
               "reason": reason, "message": reason}),
    )
}

fn list_of(items: Vec<Value>) -> (u16, Value) {
    (200, json!({"kind": "List", "metadata": {}, "items": items}))
}

fn named(namespace: &str, name: &str) -> Value {
    json!({"metadata": {"name": name, "namespace": namespace}})
}

fn kind_info(group: &str, version: &str, kind: &str, plural: &str, namespaced: bool) -> KindInfo {
    let api_version = if group.is_empty() {
        version.to_owned()
    } else {
        format!("{group}/{version}")
    };
    KindInfo {
        resource: ApiResource {
            group: group.into(),
            version: version.into(),
            api_version,
            kind: kind.into(),
            plural: plural.into(),
        },
        singular: kind.to_lowercase(),
        short_names: Vec::new(),
        scale: Default::default(),
        namespaced,
        verbs: Vec::new(),
    }
}

fn target(kind: &KindInfo, namespace: Option<&str>, name: &str) -> WriteTarget {
    WriteTarget {
        cluster: "dev".into(),
        server: Some("https://example.invalid:6443".to_owned()),
        kind: kind.id(),
        namespace: namespace.map(str::to_owned),
        name: name.to_owned(),
        uid: Some("uid-1".to_owned()),
        resource_version: Some("1".to_owned()),
    }
}

async fn read_for(
    gate: &mut TestGate,
    kind: &KindInfo,
    target: &WriteTarget,
    live: &Value,
    change: ResourceChange,
    keda: Option<&KindInfo>,
) -> Result<BlastRadius, WriteError> {
    read(gate, kind, target, live, &change, keda.map(Ok)).await
}

// covers #1072: a Namespace's deletion counts what it holds, kind by kind, from metadata lists,
// and a kind it may not read is said as not read, never as none.
#[tokio::test]
async fn a_namespace_counts_what_it_holds_and_says_what_it_could_not() {
    let (client, log) = fake(
        Arc::new(|seen: &Seen| match seen.path.as_str() {
            "/api/v1/namespaces/shop/pods" => list_of(vec![named("shop", "a"), named("shop", "b")]),
            "/apis/apps/v1/namespaces/shop/deployments" => list_of(vec![named("shop", "web")]),
            "/api/v1/namespaces/shop/secrets" => status(403, "Forbidden"),
            _ => list_of(Vec::new()),
        }),
        Duration::ZERO,
    );
    let mut gate = TestGate {
        client,
        closed: false,
        asked: 0,
    };
    let kind = kind_info("", "v1", "Namespace", "namespaces", false);
    let blast = read_for(
        &mut gate,
        &kind,
        &target(&kind, None, "shop"),
        &json!({}),
        ResourceChange::Delete,
        None,
    )
    .await
    .unwrap();
    let BlastRadius::Namespace(held) = blast else {
        panic!("{blast:?}");
    };
    let count = |kind: &str| held.iter().find(|h| h.kind == kind).unwrap().count.clone();
    assert_eq!(held.len(), 10);
    assert_eq!(
        count("Pods"),
        Ok(Count {
            n: 2,
            at_least: false
        })
    );
    assert_eq!(count("Deployments").unwrap().n, 1);
    assert_eq!(count("ConfigMaps").unwrap().n, 0);
    assert_eq!(count("Secrets"), Err(Gap::Forbidden));
    let seen = log.lock().unwrap();
    // One client from the gate per request, and only metadata asked for.
    assert_eq!(gate.asked, seen.len());
    assert!(
        seen.iter()
            .all(|s| s.accept.contains("PartialObjectMetadataList"))
    );
}

// covers #1072: a list longer than Flint reads is counted as at least what was read.
#[tokio::test]
async fn a_long_list_is_counted_as_at_least() {
    let mut gate = gate(|_| {
        (
            200,
            json!({"kind": "List", "metadata": {"continue": "more"},
                   "items": [named("shop", "a")]}),
        )
    });
    let resource = ApiResource::erase::<Pod>(&());
    let found = found(&mut gate, &Clock::start(), &resource, Some("shop"))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        found.count,
        Count {
            n: MAX_PAGES,
            at_least: true
        }
    );
}

fn definition_object() -> Value {
    json!({
        "spec": {
            "group": "example.com",
            "names": {"plural": "widgets", "kind": "Widget"},
            "versions": [
                {"name": "v1beta1", "served": true, "storage": false},
                {"name": "v1", "served": true, "storage": true},
            ],
        },
    })
}

// covers #1072: a definition's deletion names the custom resources it takes with it, read at
// its storage version in every namespace.
#[tokio::test]
async fn a_definition_names_its_custom_resources() {
    let (client, log) = fake(
        Arc::new(|seen: &Seen| match seen.path.as_str() {
            "/apis/example.com/v1/widgets" => {
                list_of((0..7).map(|i| named("shop", &format!("w{i}"))).collect())
            }
            _ => status(404, "NotFound"),
        }),
        Duration::ZERO,
    );
    let mut gate = TestGate {
        client,
        closed: false,
        asked: 0,
    };
    let kind = kind_info(
        "apiextensions.k8s.io",
        "v1",
        "CustomResourceDefinition",
        "customresourcedefinitions",
        false,
    );
    let blast = read_for(
        &mut gate,
        &kind,
        &target(&kind, None, "widgets.example.com"),
        &definition_object(),
        ResourceChange::Delete,
        None,
    )
    .await
    .unwrap();
    let BlastRadius::Definition { kind, objects } = blast else {
        panic!("{blast:?}");
    };
    assert_eq!(kind, "Widget");
    let objects = objects.unwrap();
    assert_eq!(objects.count.n, 7);
    assert_eq!(objects.named.len(), NAMED);
    assert_eq!(objects.named[0], "shop/w0");
    assert_eq!(log.lock().unwrap().len(), 1);
}

// covers #1072: a definition with no served version is not read as having no resources.
#[tokio::test]
async fn a_definition_without_a_served_version_is_not_read_as_empty() {
    let mut gate = gate(|_| list_of(Vec::new()));
    let kind = kind_info(
        "apiextensions.k8s.io",
        "v1",
        "CustomResourceDefinition",
        "customresourcedefinitions",
        false,
    );
    let mut live = definition_object();
    live["spec"]["versions"] = json!([{"name": "v1", "served": false, "storage": true}]);
    let blast = read_for(
        &mut gate,
        &kind,
        &target(&kind, None, "widgets.example.com"),
        &live,
        ResourceChange::Delete,
        None,
    )
    .await
    .unwrap();
    assert!(matches!(
        blast,
        BlastRadius::Definition {
            objects: Err(_),
            ..
        }
    ));
    assert_eq!(gate.asked, 0);
}

async fn claim_volume(
    reply: impl Fn(&Seen) -> (u16, Value) + Send + Sync + 'static,
    live: Value,
) -> Reading<Volume> {
    let mut gate = gate(reply);
    let kind = kind_info(
        "",
        "v1",
        "PersistentVolumeClaim",
        "persistentvolumeclaims",
        true,
    );
    let blast = read_for(
        &mut gate,
        &kind,
        &target(&kind, Some("shop"), "data"),
        &live,
        ResourceChange::Delete,
        None,
    )
    .await
    .unwrap();
    let BlastRadius::Claim(volume) = blast else {
        panic!("{blast:?}");
    };
    volume
}

// covers #1072: a claim's deletion says whether its volume is reclaimed, from the volume read
// live; a volume that could not be read is said as such.
#[tokio::test]
async fn a_claim_says_what_happens_to_its_volume() {
    let bound = json!({"metadata": {"name": "data", "namespace": "shop", "uid": "uid-data"},
                       "spec": {"volumeName": "pv-1"}});
    let volume = |policy: Option<&str>| {
        let mut pv = json!({"apiVersion": "v1", "kind": "PersistentVolume",
                            "metadata": {"name": "pv-1"},
                            "spec": {"claimRef": {"namespace": "shop", "name": "data",
                                                  "uid": "uid-data"}}});
        if let Some(policy) = policy {
            pv["spec"]["persistentVolumeReclaimPolicy"] = json!(policy);
        }
        pv
    };
    let deleted = volume(Some("Delete"));
    assert_eq!(
        claim_volume(
            move |seen| {
                assert_eq!(seen.path, "/api/v1/persistentvolumes/pv-1");
                (200, deleted.clone())
            },
            bound.clone()
        )
        .await,
        Ok(Volume::Bound {
            name: "pv-1".into(),
            policy: "Delete".into()
        })
    );
    let unset = volume(None);
    assert_eq!(
        claim_volume(move |_| (200, unset.clone()), bound.clone()).await,
        Ok(Volume::Bound {
            name: "pv-1".into(),
            policy: "Retain".into()
        })
    );
    // Bound to another claim, to one of the same name made again, or to none: deleting this
    // claim does not set off the volume's reclaim policy.
    for claim_ref in [
        json!({"namespace": "shop", "name": "other", "uid": "uid-data"}),
        json!({"namespace": "shop", "name": "data", "uid": "uid-old"}),
        json!({"namespace": "other", "name": "data", "uid": "uid-data"}),
        json!({"namespace": "shop", "name": "data"}),
        Value::Null,
    ] {
        let mut pv = volume(Some("Delete"));
        pv["spec"]["claimRef"] = claim_ref.clone();
        assert_eq!(
            claim_volume(move |_| (200, pv.clone()), bound.clone()).await,
            Ok(Volume::NotBoundToIt {
                name: "pv-1".into()
            }),
            "{claim_ref}"
        );
    }
    assert_eq!(
        claim_volume(|_| status(404, "NotFound"), bound.clone()).await,
        Ok(Volume::Missing {
            name: "pv-1".into()
        })
    );
    assert_eq!(
        claim_volume(|_| status(403, "Forbidden"), bound.clone()).await,
        Err(Gap::Forbidden)
    );
    assert!(matches!(
        claim_volume(|_| status(500, "InternalError"), bound).await,
        Err(Gap::Failed(_))
    ));
    assert_eq!(
        claim_volume(|_| panic!("nothing to read"), json!({"spec": {}})).await,
        Ok(Volume::Unbound)
    );
}

fn deployment() -> KindInfo {
    kind_info("apps", "v1", "Deployment", "deployments", true)
}

fn scaled_object_kind() -> KindInfo {
    kind_info("keda.sh", "v1alpha1", "ScaledObject", "scaledobjects", true)
}

fn hpa(name: &str, target: Value, extra: Value) -> Value {
    let mut hpa = json!({
        "apiVersion": "autoscaling/v2", "kind": "HorizontalPodAutoscaler",
        "metadata": {"name": name, "namespace": "shop"},
        "spec": {"scaleTargetRef": target, "minReplicas": 2, "maxReplicas": 10},
    });
    if let Some(owners) = extra.get("ownerReferences") {
        hpa["metadata"]["ownerReferences"] = owners.clone();
    }
    hpa
}

fn scaled_object(name: &str, target: Value, annotations: Value) -> Value {
    json!({
        "apiVersion": "keda.sh/v1alpha1", "kind": "ScaledObject",
        "metadata": {"name": name, "namespace": "shop", "annotations": annotations},
        "spec": {"scaleTargetRef": target},
    })
}

// covers #1072: a scale names the HPAs and KEDA ScaledObjects whose target is the workload, and
// only those; the HPA a ScaledObject runs is said once, as the ScaledObject.
#[tokio::test]
async fn a_scale_names_the_autoscalers_that_override_it() {
    let web = json!({"apiVersion": "apps/v1", "kind": "Deployment", "name": "web"});
    let other = json!({"apiVersion": "apps/v1", "kind": "Deployment", "name": "api"});
    let keda_owned = json!({"ownerReferences": [{"apiVersion": "keda.sh/v1alpha1",
        "kind": "ScaledObject", "name": "web", "uid": "u", "controller": true}]});
    let hpas = vec![
        hpa("web", web.clone(), json!({})),
        hpa("api", other.clone(), json!({})),
        hpa("keda-hpa-web", web.clone(), keda_owned),
    ];
    let objects = vec![
        // No kind or apiVersion: KEDA means a Deployment.
        scaled_object("web", json!({"name": "web"}), json!({})),
        scaled_object("api", other, json!({})),
    ];
    let mut gate = gate(move |seen| match seen.path.as_str() {
        "/apis/autoscaling/v2/namespaces/shop/horizontalpodautoscalers" => list_of(hpas.clone()),
        "/apis/keda.sh/v1alpha1/namespaces/shop/scaledobjects" => list_of(objects.clone()),
        path => panic!("{path}"),
    });
    let kind = deployment();
    let keda = scaled_object_kind();
    let blast = read_for(
        &mut gate,
        &kind,
        &target(&kind, Some("shop"), "web"),
        &json!({}),
        ResourceChange::Scale { from: 2, to: 5 },
        Some(&keda),
    )
    .await
    .unwrap();
    let BlastRadius::Scale {
        to,
        autoscalers,
        scaled_objects,
    } = blast
    else {
        panic!("{blast:?}");
    };
    assert_eq!(to, 5);
    let autoscalers = autoscalers.unwrap();
    assert_eq!(autoscalers.len(), 1, "{autoscalers:?}");
    assert_eq!(autoscalers[0].name, "web");
    assert!(matches!(autoscalers[0].state, HoldState::Range { .. }));
    let scaled_objects = scaled_objects.unwrap().unwrap();
    assert_eq!(scaled_objects.len(), 1);
    assert_eq!(scaled_objects[0].state, HoldState::Scaling);
}

// covers #1072: without KEDA only HPAs are read, and an HPA list that fails is said as not read.
#[tokio::test]
async fn a_scale_whose_autoscalers_cannot_be_read_says_so() {
    let mut gate = gate(|_| status(403, "Forbidden"));
    let kind = deployment();
    let blast = read_for(
        &mut gate,
        &kind,
        &target(&kind, Some("shop"), "web"),
        &json!({}),
        ResourceChange::Scale { from: 2, to: 0 },
        None,
    )
    .await
    .unwrap();
    assert_eq!(
        blast,
        BlastRadius::Scale {
            to: 0,
            autoscalers: Err(Gap::Forbidden),
            scaled_objects: None,
        }
    );
    assert_eq!(gate.asked, 1);
}

#[test]
fn a_reference_names_its_target_by_kind_group_and_name() {
    let kind = deployment();
    let rs = json!({"apiVersion": "apps/v1", "kind": "ReplicaSet", "name": "web"});
    let other_group = json!({"apiVersion": "example.com/v1", "kind": "Deployment", "name": "web"});
    assert!(!targets(&rs, &kind, "web", false));
    assert!(!targets(&other_group, &kind, "web", false));
    // An HPA's reference without a kind names nothing; KEDA's means a Deployment.
    assert!(!targets(&json!({"name": "web"}), &kind, "web", false));
    assert!(targets(&json!({"name": "web"}), &kind, "web", true));
    // An empty kind or apiVersion is read as an absent one.
    let empty = json!({"name": "web", "kind": "", "apiVersion": ""});
    assert!(!targets(&empty, &kind, "web", false));
    assert!(targets(&empty, &kind, "web", true));
    let empty_kind = json!({"name": "web", "kind": "", "apiVersion": "apps/v1"});
    assert!(targets(&empty_kind, &kind, "web", true));
    let empty_version = json!({"name": "web", "kind": "Deployment", "apiVersion": ""});
    assert!(targets(&empty_version, &kind, "web", true));
    // An HPA may leave out the apiVersion of a ReplicationController alone, which is in the core
    // group; KEDA's then means apps/v1.
    let controller = kind_info(
        "",
        "v1",
        "ReplicationController",
        "replicationcontrollers",
        true,
    );
    for version in [json!(null), json!(""), json!("v1")] {
        let rc = json!({"name": "web", "kind": "ReplicationController", "apiVersion": version});
        assert!(targets(&rc, &controller, "web", false), "{rc}");
        assert_eq!(
            targets(&rc, &controller, "web", true),
            version == "v1",
            "{rc}"
        );
    }
    let bare = json!({"name": "web", "kind": "Deployment"});
    assert!(!targets(&bare, &kind, "web", false));
    let statefulset = kind_info("apps", "v1", "StatefulSet", "statefulsets", true);
    assert!(!targets(&empty, &statefulset, "web", true));
}

fn pod(name: &str, owner: Option<&str>, labels: Value, extra: Value) -> Value {
    let mut pod = json!({
        "apiVersion": "v1", "kind": "Pod",
        "metadata": {"name": name, "namespace": "shop", "uid": format!("uid-{name}"),
                     "labels": labels},
        "spec": {"containers": [{"name": "c"}], "nodeName": "worker"},
        "status": {"phase": "Running", "conditions": [{"type": "Ready", "status": "True"}]},
    });
    if let Some(kind) = owner {
        pod["metadata"]["ownerReferences"] = json!([{
            "apiVersion": "apps/v1", "kind": kind, "name": "owner", "uid": "o", "controller": true,
        }]);
    }
    if let Some(volumes) = extra.get("volumes") {
        pod["spec"]["volumes"] = volumes.clone();
    }
    if let Some(status) = extra.get("status") {
        pod["status"] = status.clone();
    }
    if let Some(deleting) = extra.get("deletionTimestamp") {
        pod["metadata"]["deletionTimestamp"] = deleting.clone();
    }
    pod
}

fn budget(name: &str, selector: Value, allowed: i32) -> Value {
    json!({
        "apiVersion": "policy/v1", "kind": "PodDisruptionBudget",
        "metadata": {"name": name, "namespace": "shop"},
        "spec": {"selector": selector},
        "status": {"disruptionsAllowed": allowed, "currentHealthy": 2, "desiredHealthy": 2,
                   "expectedPods": 2},
    })
}

fn node_kind() -> KindInfo {
    kind_info("", "v1", "Node", "nodes", false)
}

fn drain_change() -> ResourceChange {
    ResourceChange::Drain {
        delete_emptydir_data: false,
        force: false,
    }
}

// covers #1072: a drain counts the pods it evicts and those it leaves, and names the budgets
// that allow fewer disruptions than the pods they cover.
#[tokio::test]
async fn a_drain_counts_its_pods_and_the_budgets_that_block_them() {
    let pods = vec![
        pod(
            "web-1",
            Some("ReplicaSet"),
            json!({"app": "web"}),
            json!({}),
        ),
        pod(
            "web-2",
            Some("ReplicaSet"),
            json!({"app": "web"}),
            json!({}),
        ),
        pod(
            "api-1",
            Some("ReplicaSet"),
            json!({"app": "api"}),
            json!({}),
        ),
        pod("agent", Some("DaemonSet"), json!({}), json!({})),
        pod("bare", None, json!({"app": "web"}), json!({})),
        pod(
            "cache",
            Some("ReplicaSet"),
            json!({}),
            json!({"volumes": [{"name": "v", "emptyDir": {}}]}),
        ),
    ];
    let budgets = vec![
        budget("web", json!({"matchLabels": {"app": "web"}}), 0),
        budget("api", json!({"matchLabels": {"app": "api"}}), 1),
    ];
    let mut gate = gate(move |seen| match seen.path.as_str() {
        "/api/v1/pods" => {
            assert!(
                seen.query.contains("spec.nodeName%3Dworker"),
                "{}",
                seen.query
            );
            list_of(pods.clone())
        }
        "/apis/policy/v1/poddisruptionbudgets" => list_of(budgets.clone()),
        path => panic!("{path}"),
    });
    let kind = node_kind();
    let blast = read_for(
        &mut gate,
        &kind,
        &target(&kind, None, "worker"),
        &json!({}),
        drain_change(),
        None,
    )
    .await
    .unwrap();
    assert_eq!(
        blast,
        BlastRadius::Drain {
            pods: Ok(DrainPods {
                attempted: 3,
                unmanaged: 1,
                local_storage: 1,
                skipped: 1,
            }),
            budgets: Ok(Budgets {
                blocking: vec![Budget {
                    namespace: "shop".into(),
                    name: "web".into(),
                    allowance: Allowance::Allows(0),
                    pods: vec!["shop/web-1".into(), "shop/web-2".into()],
                }],
                overlapping: Vec::new(),
            }),
        }
    );
}

// covers #1072: budgets that cannot be read are said as not read, while the pods still count.
#[tokio::test]
async fn a_drain_whose_budgets_cannot_be_read_says_so() {
    let pods = vec![pod("web-1", Some("ReplicaSet"), json!({}), json!({}))];
    let mut gate = gate(move |seen| match seen.path.as_str() {
        "/api/v1/pods" => list_of(pods.clone()),
        _ => status(403, "Forbidden"),
    });
    let kind = node_kind();
    let blast = read_for(
        &mut gate,
        &kind,
        &target(&kind, None, "worker"),
        &json!({}),
        drain_change(),
        None,
    )
    .await
    .unwrap();
    let BlastRadius::Drain { pods, budgets } = blast else {
        panic!("{blast:?}");
    };
    assert_eq!(pods.unwrap().attempted, 1);
    assert_eq!(budgets, Err(Gap::Forbidden));
}

// covers #1072: the reads ask the review's gate for every request, and a refusal ends the
// review rather than reading as a gap.
#[tokio::test]
async fn a_gate_refusal_ends_the_review() {
    let mut gate = gate(|_| list_of(Vec::new()));
    gate.closed = true;
    let kind = node_kind();
    let result = read_for(
        &mut gate,
        &kind,
        &target(&kind, None, "worker"),
        &json!({}),
        drain_change(),
        None,
    )
    .await;
    assert!(matches!(result, Err(WriteError::Refused(_))), "{result:?}");
}

// covers #1072: reads that do not answer within the budget are said as not read in time, and
// the review goes on to its confirmation.
#[tokio::test(start_paused = true)]
async fn reads_past_the_budget_are_said_as_not_read_in_time() {
    let mut gate = gate_slow(|_| list_of(Vec::new()), BUDGET * 2);
    let kind = kind_info("", "v1", "Namespace", "namespaces", false);
    let blast = read_for(
        &mut gate,
        &kind,
        &target(&kind, None, "shop"),
        &json!({}),
        ResourceChange::Delete,
        None,
    )
    .await
    .unwrap();
    let BlastRadius::Namespace(held) = blast else {
        panic!("{blast:?}");
    };
    assert!(
        held.iter().all(|h| h.count == Err(Gap::TimedOut)),
        "{held:?}"
    );
    // Only the first was sent: none was left time for after it.
    assert_eq!(gate.asked, 1);
}

// covers #1072: changes with nothing to read beyond their object read nothing.
#[tokio::test]
async fn other_changes_read_nothing() {
    let mut gate = gate(|_| panic!("nothing to read"));
    let kind = deployment();
    for change in [ResourceChange::Delete, ResourceChange::RolloutRestart] {
        let blast = read_for(
            &mut gate,
            &kind,
            &target(&kind, Some("shop"), "web"),
            &json!({}),
            change,
            None,
        )
        .await
        .unwrap();
        assert_eq!(blast, BlastRadius::None);
    }
    assert_eq!(gate.asked, 0);
}

/// A gate that takes `slow` to give the fake's client, or fails with `error`.
struct SlowGate {
    client: Client,
    slow: Duration,
    error: Option<fn() -> ActionError>,
    asked: usize,
}

impl ActionGate for SlowGate {
    async fn client(&mut self) -> Result<Client, ActionError> {
        self.asked += 1;
        tokio::time::sleep(self.slow).await;
        match self.error {
            Some(error) => Err(error()),
            None => Ok(self.client.clone()),
        }
    }
}

fn slow_gate(slow: Duration, error: Option<fn() -> ActionError>) -> SlowGate {
    let (client, _) = fake(Arc::new(|_: &Seen| list_of(Vec::new())), Duration::ZERO);
    SlowGate {
        client,
        slow,
        error,
        asked: 0,
    }
}

async fn namespace_counts(gate: &mut impl ActionGate) -> Result<Vec<Held>, WriteError> {
    let kind = kind_info("", "v1", "Namespace", "namespaces", false);
    let change = ResourceChange::Delete;
    let target = target(&kind, None, "shop");
    match read(gate, &kind, &target, &json!({}), &change, None).await? {
        BlastRadius::Namespace(held) => Ok(held),
        other => panic!("{other:?}"),
    }
}

// covers #1072: the one deadline covers asking the gate for a client (which can present a
// credential and confirm who it is) as well as the request: a slow gate leaves the reads
// undone in time, and the review is not held past the budget.
#[tokio::test(start_paused = true)]
async fn the_deadline_covers_asking_the_gate() {
    let mut slow = slow_gate(BUDGET * 2, None);
    let started = Instant::now();
    let held = namespace_counts(&mut slow).await.unwrap();
    assert!(
        held.iter().all(|h| h.count == Err(Gap::TimedOut)),
        "{held:?}"
    );
    assert_eq!(slow.asked, 1, "no gate is asked once the time is up");
    assert!(started.elapsed() <= BUDGET + Duration::from_millis(1));

    // Each read asks the gate, and every ask counts against the one deadline.
    let mut slow = slow_gate(BUDGET * 3 / 10, None);
    let held = namespace_counts(&mut slow).await.unwrap();
    let read = held.iter().filter(|h| h.count.is_ok()).count();
    assert_eq!(read, 3, "{held:?}");
    assert!(held[read..].iter().all(|h| h.count == Err(Gap::TimedOut)));
}

// covers #1072: a gate that fails to give a client for something other than a refusal leaves
// the read undone; a refusal of any kind still ends the review.
#[tokio::test]
async fn a_gate_failure_is_a_gap_and_a_refusal_ends_the_review() {
    let mut failing = slow_gate(
        Duration::ZERO,
        Some(|| ActionError::Failed("could not reach it".into())),
    );
    let held = namespace_counts(&mut failing).await.unwrap();
    assert!(
        held.iter().all(|h| matches!(h.count, Err(Gap::Failed(_)))),
        "{held:?}"
    );
    let refusals: [fn() -> ActionError; 4] = [
        || ActionError::ConnectionChanged,
        || ActionError::KubeconfigUnreadable,
        || ActionError::Credential(WriteError::IdentityUnverified),
        || {
            ActionError::Refused(WriteRefusal::Protected {
                cluster: "dev".into(),
            })
        },
    ];
    for refusal in refusals {
        let mut refusing = slow_gate(Duration::ZERO, Some(refusal));
        let result = namespace_counts(&mut refusing).await;
        assert!(result.is_err(), "{result:?}");
        assert_eq!(refusing.asked, 1);
    }
}

// covers #1072: a list answer without `items` is not an empty list; a `null` one is.
#[tokio::test]
async fn a_list_without_items_is_not_empty() {
    let resource = ApiResource::erase::<Pod>(&());
    let mut missing = gate(|_| (200, json!({"kind": "PodList", "metadata": {}})));
    let result = found(&mut missing, &Clock::start(), &resource, Some("shop"))
        .await
        .unwrap();
    assert!(matches!(result, Err(Gap::Failed(_))), "{result:?}");
    let mut null = gate(|_| {
        (
            200,
            json!({"kind": "PodList", "metadata": {}, "items": null}),
        )
    });
    let result = found(&mut null, &Clock::start(), &resource, Some("shop"))
        .await
        .unwrap();
    assert_eq!(result.unwrap().count.n, 0);
}

// covers #1072: Secrets are counted from a metadata list only; a server that sends whole
// Secrets instead leaves them uncounted rather than read with their data.
#[tokio::test]
async fn secrets_are_never_counted_from_their_data() {
    let secrets = ApiResource::erase::<Secret>(&());
    let mut whole = gate(|_| {
        (
            200,
            json!({"kind": "SecretList", "metadata": {},
                   "items": [{"metadata": {"name": "token", "namespace": "shop"},
                              "data": {"key": "c2VjcmV0"}}]}),
        )
    });
    let result = found(&mut whole, &Clock::start(), &secrets, Some("shop"))
        .await
        .unwrap();
    assert!(matches!(result, Err(Gap::Failed(_))), "{result:?}");
    let mut metadata = gate(|_| {
        (
            200,
            json!({"kind": "PartialObjectMetadataList", "apiVersion": "meta.k8s.io/v1",
                   "metadata": {}, "items": [named("shop", "token")]}),
        )
    });
    let counted = found(&mut metadata, &Clock::start(), &secrets, Some("shop"))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(counted.count.n, 1);
    // Other kinds a server sends whole are still counted by name.
    let config_maps = ApiResource::erase::<ConfigMap>(&());
    let mut whole = gate(|_| {
        (
            200,
            json!({"kind": "ConfigMapList", "metadata": {}, "items": [named("shop", "a")]}),
        )
    });
    let counted = found(&mut whole, &Clock::start(), &config_maps, Some("shop"))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(counted.count.n, 1);
}

fn budget_with(name: &str, selector: Value, extra: Value) -> Value {
    let mut budget = budget(name, selector, 0);
    for (key, value) in extra.as_object().unwrap() {
        match key.as_str() {
            "generation" => budget["metadata"]["generation"] = value.clone(),
            "unhealthyPodEvictionPolicy" => {
                budget["spec"]["unhealthyPodEvictionPolicy"] = value.clone();
            }
            status => budget["status"][status] = value.clone(),
        }
    }
    budget
}

async fn drain_budgets(pods: Vec<Value>, budgets: Vec<Value>) -> (DrainPods, Reading<Budgets>) {
    let mut gate = gate(move |seen| match seen.path.as_str() {
        "/api/v1/pods" => list_of(pods.clone()),
        "/apis/policy/v1/poddisruptionbudgets" => list_of(budgets.clone()),
        path => panic!("{path}"),
    });
    let kind = node_kind();
    let blast = read_for(
        &mut gate,
        &kind,
        &target(&kind, None, "worker"),
        &json!({}),
        drain_change(),
        None,
    )
    .await
    .unwrap();
    let BlastRadius::Drain { pods, budgets } = blast else {
        panic!("{blast:?}");
    };
    (pods.unwrap(), budgets)
}

// covers #1072: only evictions that use a budget's allowance count against it: finished,
// pending and terminating pods are evicted without asking a budget, as are unready pods under
// AlwaysAllow, or under IfHealthyBudget while the budget is healthy.
#[tokio::test]
async fn a_budget_counts_only_evictions_that_use_its_allowance() {
    let web = || json!({"app": "web"});
    let rs = Some("ReplicaSet");
    let unready = json!({"status": {"phase": "Running",
                                    "conditions": [{"type": "Ready", "status": "False"}]}});
    let pods = vec![
        pod("ready", rs, web(), json!({})),
        pod("done", rs, web(), json!({"status": {"phase": "Succeeded"}})),
        pod("failed", rs, web(), json!({"status": {"phase": "Failed"}})),
        pod(
            "pending",
            rs,
            web(),
            json!({"status": {"phase": "Pending"}}),
        ),
        pod(
            "leaving",
            rs,
            web(),
            json!({"deletionTimestamp": "2026-01-01T00:00:00Z"}),
        ),
        pod("unready", rs, web(), unready),
    ];
    let selector = || json!({"matchLabels": {"app": "web"}});
    // A healthy budget under the default policy: the unready pod goes freely.
    let (counted, budgets) = drain_budgets(
        pods.clone(),
        vec![budget_with("web", selector(), json!({}))],
    )
    .await;
    assert_eq!(counted.attempted, 6);
    let budgets = budgets.unwrap();
    assert_eq!(budgets.blocking.len(), 1);
    assert_eq!(budgets.blocking[0].pods, ["shop/ready"]);
    assert_eq!(budgets.kept(), 1);
    // AlwaysAllow, even while unhealthy.
    let always = budget_with(
        "web",
        selector(),
        json!({"unhealthyPodEvictionPolicy": "AlwaysAllow", "currentHealthy": 1}),
    );
    let budgets = drain_budgets(pods.clone(), vec![always]).await.1.unwrap();
    assert_eq!(budgets.blocking[0].pods, ["shop/ready"]);
    // IfHealthyBudget while unhealthy: the unready pod uses the allowance too.
    let unhealthy = budget_with(
        "web",
        selector(),
        json!({"unhealthyPodEvictionPolicy": "IfHealthyBudget", "currentHealthy": 1}),
    );
    let budgets = drain_budgets(pods, vec![unhealthy]).await.1.unwrap();
    assert_eq!(budgets.blocking[0].pods, ["shop/ready", "shop/unready"]);
    assert_eq!(budgets.kept(), 2);
}

// covers #1072: a pod more than one budget covers is refused by the Eviction API, and a budget
// whose status is older than its spec is still being processed, not an allowance.
#[tokio::test]
async fn overlapping_and_unprocessed_budgets_block_evictions() {
    let rs = Some("ReplicaSet");
    let pods = vec![
        pod(
            "both",
            rs,
            json!({"app": "web", "tier": "front"}),
            json!({}),
        ),
        pod("api-1", rs, json!({"app": "api"}), json!({})),
        pod("api-2", rs, json!({"app": "api"}), json!({})),
    ];
    let generous =
        |name: &str, selector: Value| budget_with(name, selector, json!({"disruptionsAllowed": 5}));
    let budgets = vec![
        generous("web", json!({"matchLabels": {"app": "web"}})),
        generous("front", json!({"matchLabels": {"tier": "front"}})),
        budget_with(
            "api",
            json!({"matchLabels": {"app": "api"}}),
            json!({"disruptionsAllowed": 5, "generation": 3, "observedGeneration": 2}),
        ),
    ];
    let (counted, budgets) = drain_budgets(pods, budgets).await;
    assert_eq!(counted.attempted, 3);
    assert_eq!(
        budgets.unwrap(),
        Budgets {
            blocking: vec![Budget {
                namespace: "shop".into(),
                name: "api".into(),
                allowance: Allowance::Processing,
                pods: vec!["shop/api-1".into(), "shop/api-2".into()],
            }],
            overlapping: vec![Overlap {
                pod: "shop/both".into(),
                budgets: vec!["front".into(), "web".into()],
            }],
        }
    );
}
