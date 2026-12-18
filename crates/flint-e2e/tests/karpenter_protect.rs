//! Protect a node from Karpenter disruption and remove that protection (UP-140) through
//! `review_write` and `run_write`, against the fake API server. No cluster needed.

use flint_core::karpenter_protect::{DO_NOT_DISRUPT, NODE_POOL_LABEL, ProtectChange, Protection};
use flint_core::write::{
    ResourceChange, Stored, WriteAction, WriteError, WriteProposal, WriteReview, WriteTarget,
};
use flint_core::{ColumnRole, KindId, Settings, SyncState, WriteRefusal};
use flint_e2e::fake_api::{CONTEXT, FakeApiServer, Fault, Gvr, Options, Verb};
use serde_json::{Value, json};

#[allow(dead_code, reason = "this binary uses only the started core")]
mod core_support;

use core_support::{Core, WAIT};

const NODE: &str = "ip-10-0-1-7";
const PATH: &str = "/api/v1/nodes/ip-10-0-1-7";
const MERGE: &str = "application/merge-patch+json";

fn nodes() -> Gvr {
    Gvr::core("nodes")
}

/// A server with one node Karpenter launched, whose annotations are `annotations`.
async fn server_with(annotations: Value) -> FakeApiServer {
    server_with_options(annotations, Options::default()).await
}

async fn server_with_options(annotations: Value, options: Options) -> FakeApiServer {
    let server = FakeApiServer::start_with(options).await.unwrap();
    server.set_object(
        &nodes(),
        json!({
            "apiVersion": "v1",
            "kind": "Node",
            "metadata": {
                "name": NODE,
                "uid": "uid-node",
                "resourceVersion": "700",
                "labels": {NODE_POOL_LABEL: "general"},
                "annotations": annotations,
            },
            "spec": {"providerID": "aws:///eu-west-1a/i-0abc"},
        }),
    );
    server
}

fn target(server: &FakeApiServer) -> WriteTarget {
    WriteTarget {
        cluster: CONTEXT.into(),
        server: Some(server.url()),
        kind: KindId::new("", "nodes"),
        namespace: None,
        name: NODE.to_owned(),
        uid: None,
        resource_version: None,
    }
}

fn live(server: &FakeApiServer) -> Value {
    server.object(&nodes(), None, NODE).expect("the node")
}

fn annotations(server: &FakeApiServer) -> Value {
    live(server)["metadata"]["annotations"].clone()
}

fn version(server: &FakeApiServer) -> Value {
    live(server)["metadata"]["resourceVersion"].clone()
}

/// The same node with `annotations`, and a version other than the one read.
fn changed_to(server: &FakeApiServer, annotations: Value) {
    let mut changed = live(server);
    changed["metadata"]["resourceVersion"] = json!("999");
    changed["metadata"]["annotations"] = annotations;
    server.set_object(&nodes(), changed);
}

/// Every PATCH sent since `from`, as (dry run, content type, body).
fn patches(server: &FakeApiServer, from: usize) -> Vec<(bool, String, Value)> {
    server.writes()[from..]
        .iter()
        .map(|w| {
            assert_eq!((w.method.as_str(), w.path.as_str()), ("PATCH", PATH));
            (w.is_dry_run(), w.content_type.clone(), w.json().unwrap())
        })
        .collect()
}

fn change_of(review: &WriteReview) -> ResourceChange {
    let WriteAction::Resource(action) = review.action() else {
        panic!("a resource action");
    };
    action.change().clone()
}

fn proposal(change: ProtectChange) -> WriteProposal {
    WriteProposal::Disruption(change)
}

async fn review(core: &Core, server: &FakeApiServer, change: ProtectChange) -> WriteReview {
    core.handle
        .review_write(target(server), proposal(change))
        .await
        .unwrap()
}

// covers UP-140: Protect, then Unprotect, each a server dry run at review and one write at run:
// a JSON Merge Patch of `karpenter.sh/do-not-disrupt` alone, bound to the node's uid and to the
// `resourceVersion` its recheck read. Nothing else of the node is sent or changed.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn protect_then_unprotect_send_only_the_annotation() {
    let server = server_with(json!({"team": "infra"})).await;
    let core = Core::start_with(&server, None, Settings::default()).await;
    let steps = [
        (
            ProtectChange::Protect,
            Protection::Unprotected,
            json!("true"),
            json!({"team": "infra", DO_NOT_DISRUPT: "true"}),
        ),
        (
            ProtectChange::Unprotect,
            Protection::Protected,
            Value::Null,
            json!({"team": "infra"}),
        ),
    ];
    for (change, from, sent, stored) in steps {
        let before = server.writes().len();
        let read = version(&server);
        let review = review(&core, &server, change).await;
        assert_eq!(
            change_of(&review),
            ResourceChange::Disruption {
                change,
                from,
                disrupting: false
            }
        );
        let body = json!({"metadata": {
            "uid": "uid-node", "resourceVersion": read,
            "annotations": {DO_NOT_DISRUPT: sent},
        }});
        assert_eq!(
            patches(&server, before),
            [(true, MERGE.to_owned(), body.clone())],
            "{change:?}: the review sends only its dry run"
        );
        let outcome = core.handle.run_write(review.into_intent()).await.unwrap();
        assert!(
            !matches!(outcome.stored, Stored::Altered(_)),
            "{change:?}: {:?}",
            outcome.stored
        );
        assert_eq!(
            patches(&server, before),
            [
                (true, MERGE.to_owned(), body.clone()),
                (false, MERGE.to_owned(), body)
            ],
            "{change:?}"
        );
        assert_eq!(annotations(&server), stored, "{change:?}");
        assert_eq!(
            live(&server)["spec"]["providerID"],
            "aws:///eu-west-1a/i-0abc"
        );
        assert_eq!(
            live(&server)["metadata"]["labels"],
            json!({NODE_POOL_LABEL: "general"})
        );
    }
}

// covers UP-140: a node Karpenter has already chosen to disrupt (its `karpenter.sh/disrupted`
// NoSchedule taint) can still be protected: the review says it is being replaced, read from the
// same node it reviews, and the one PATCH is the annotation alone, as for any node.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_node_karpenter_is_replacing_is_reviewed_as_such_and_still_protected() {
    let server = server_with(json!({})).await;
    let mut tainted = live(&server);
    tainted["spec"]["taints"] = json!([
        {"key": flint_core::karpenter_protect::DISRUPTED_TAINT, "effect": "NoSchedule"}
    ]);
    server.set_object(&nodes(), tainted);
    let core = Core::start_with(&server, None, Settings::default()).await;
    let review = review(&core, &server, ProtectChange::Protect).await;
    assert_eq!(
        change_of(&review),
        ResourceChange::Disruption {
            change: ProtectChange::Protect,
            from: Protection::Unprotected,
            disrupting: true,
        }
    );
    let before = server.writes().len();
    core.handle.run_write(review.into_intent()).await.unwrap();
    let sent = patches(&server, before);
    assert_eq!(sent.len(), 1, "{sent:?}");
    assert_eq!(
        sent[0].2["metadata"]["annotations"],
        json!({DO_NOT_DISRUPT: "true"})
    );
    assert_eq!(annotations(&server), json!({DO_NOT_DISRUPT: "true"}));
}

// covers UP-140: a node Karpenter does not manage is refused at review, and a node Karpenter
// stopped managing since the review is a conflict; nothing is written either way.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_node_karpenter_does_not_manage_is_refused() {
    let server = server_with(json!({})).await;
    let core = Core::start_with(&server, None, Settings::default()).await;
    let review = review(&core, &server, ProtectChange::Protect).await;
    let mut unmanaged = live(&server);
    unmanaged["metadata"]["labels"] = json!({});
    server.set_object(&nodes(), unmanaged);
    let before = server.writes().len();
    let result = core.handle.run_write(review.into_intent()).await;
    assert_eq!(result.unwrap_err(), WriteError::Conflict);
    assert!(patches(&server, before).is_empty());

    let result = core
        .handle
        .review_write(target(&server), proposal(ProtectChange::Protect))
        .await;
    assert!(
        matches!(&result, Err(WriteError::Rejected(why)) if why.contains("not managed by Karpenter")),
        "{result:?}"
    );
    assert!(patches(&server, before).is_empty());
    assert_eq!(annotations(&server), json!({}));
}

// covers UP-140: each change is bound to the version its recheck read. A protection set or
// removed elsewhere between that read and the PATCH is a conflict, the one PATCH sent is refused
// and never retried, and the other value stays as set.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_change_after_the_recheck_is_a_conflict_not_overwritten() {
    for (from, change, elsewhere) in [
        (
            json!({}),
            ProtectChange::Protect,
            json!({DO_NOT_DISRUPT: "false"}),
        ),
        (
            json!({DO_NOT_DISRUPT: "true"}),
            ProtectChange::Unprotect,
            json!({DO_NOT_DISRUPT: "true", "owner": "ops"}),
        ),
    ] {
        let server = server_with(from).await;
        let core = Core::start_with(&server, None, Settings::default()).await;
        let review = review(&core, &server, change).await;
        let before = server.writes().len();
        let (fault, hold) = Fault::hold();
        server.inject(fault.on(&nodes()).verb(Verb::Other).times(1));
        let handle = core.handle.clone();
        let mut run = tokio::spawn(async move { handle.run_write(review.into_intent()).await });
        // A write that ends before its PATCH (its recheck failing, say) fails the test with its
        // result instead of waiting on a hold it never reaches.
        tokio::select! {
            () = hold.reached() => {}
            ended = &mut run => panic!("{change:?}: the write ended before its PATCH: {ended:?}"),
        }
        changed_to(&server, elsewhere.clone());
        hold.release();
        let result = run.await.unwrap();
        assert_eq!(result.unwrap_err(), WriteError::Conflict, "{change:?}");
        let sent = server.writes()[before..].to_vec();
        assert_eq!(sent.len(), 1, "{change:?}: one PATCH, never retried");
        assert!(!sent[0].is_dry_run());
        assert_eq!(sent[0].status, Some(409), "{change:?}");
        assert_eq!(annotations(&server), elsewhere, "{change:?}");
    }
}

// covers UP-140: a change is bound to the exact annotation its review read, not only to what it
// reads as: a `do-not-disrupt: "false"` changed to `""` is still unprotected, and a conflict.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn another_raw_value_since_the_review_is_a_conflict() {
    for change in [ProtectChange::Protect, ProtectChange::Unprotect] {
        let server = server_with(json!({DO_NOT_DISRUPT: "false"})).await;
        let core = Core::start_with(&server, None, Settings::default()).await;
        let review = review(&core, &server, change).await;
        assert_eq!(
            change_of(&review),
            ResourceChange::Disruption {
                change,
                from: Protection::Other,
                disrupting: false
            }
        );
        let mut changed = live(&server);
        changed["metadata"]["annotations"] = json!({DO_NOT_DISRUPT: ""});
        server.set_object(&nodes(), changed);
        let before = server.writes().len();
        let result = core.handle.run_write(review.into_intent()).await;
        assert_eq!(result.unwrap_err(), WriteError::Conflict, "{change:?}");
        assert!(patches(&server, before).is_empty(), "{change:?}");
        assert_eq!(annotations(&server), json!({DO_NOT_DISRUPT: ""}));
    }
}

// covers UP-140, UP-54: a protected cluster refuses each change at review, and RBAC refusing the
// patch refuses it at the dry run; nothing is stored either way.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_protected_cluster_or_a_forbidden_patch_refuses_the_change() {
    let server = server_with(json!({})).await;
    let settings = Settings {
        protect_local_clusters: true,
        ..Settings::default()
    };
    let core = Core::start_with(&server, None, settings).await;
    let protected = WriteError::Refused(WriteRefusal::Protected {
        cluster: CONTEXT.to_owned(),
    });
    for change in [ProtectChange::Protect, ProtectChange::Unprotect] {
        let result = core
            .handle
            .review_write(target(&server), proposal(change))
            .await;
        assert_eq!(result.unwrap_err(), protected, "{change:?}");
    }
    assert!(server.writes().is_empty(), "no write reached the server");

    let server = server_with(json!({})).await;
    server.inject(Fault::forbidden_as("patch").on(&nodes()).verb(Verb::Other));
    let core = Core::start_with(&server, None, Settings::default()).await;
    let result = core
        .handle
        .review_write(target(&server), proposal(ProtectChange::Protect))
        .await;
    assert!(
        matches!(&result, Err(WriteError::Failed(why)) if why.contains("cannot patch")),
        "{result:?}"
    );
    assert_eq!(annotations(&server), json!({}));
}

// covers UP-140: a PATCH that fails is sent once: nothing retries it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_failed_patch_is_sent_once() {
    let server = server_with(json!({})).await;
    let core = Core::start_with(&server, None, Settings::default()).await;
    let review = review(&core, &server, ProtectChange::Protect).await;
    let before = server.writes().len();
    server.inject(Fault::status(500).on(&nodes()).verb(Verb::Other));
    let result = core.handle.run_write(review.into_intent()).await;
    assert!(result.is_err(), "{result:?}");
    let sent = patches(&server, before);
    assert_eq!(sent.len(), 1, "{sent:?}");
    assert!(!sent[0].0, "the one PATCH is the write");
    assert_eq!(annotations(&server), json!({}));
}

// covers UP-140: a cluster that does not keep the annotation sent (a mutating webhook dropping
// it) is told as altered, not as protected.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_dropped_annotation_is_an_altered_outcome() {
    let options = Options {
        dropped_annotation: Some(DO_NOT_DISRUPT),
        ..Options::default()
    };
    let server = server_with_options(json!({}), options).await;
    let core = Core::start_with(&server, None, Settings::default()).await;
    let review = review(&core, &server, ProtectChange::Protect).await;
    let outcome = core.handle.run_write(review.into_intent()).await.unwrap();
    assert!(
        matches!(&outcome.stored, Stored::Altered(why) if why.contains(DO_NOT_DISRUPT)),
        "{:?}",
        outcome.stored
    );
    assert_eq!(annotations(&server), json!({}));
}

// covers UP-140: the node list shows the NodePool each Karpenter node came from and marks a
// protected one, from the list's own metadata, before any node is opened.
#[tokio::test]
async fn up_140_the_node_list_shows_node_pools_and_protection() {
    let server = server_with(json!({DO_NOT_DISRUPT: "true"})).await;
    let core = Core::start_with(&server, None, Settings::default()).await;
    let mut nodes = core.handle.subscribe(CONTEXT, &KindId::new("", "nodes"));
    let snapshot = tokio::time::timeout(WAIT, async {
        loop {
            let snapshot = nodes.latest();
            if snapshot.state == SyncState::Synced
                && snapshot.rows.iter().any(|row| &*row.name == NODE)
            {
                return snapshot;
            }
            assert!(nodes.changed().await, "core stopped");
        }
    })
    .await
    .expect("the node list syncs");
    let pool = snapshot
        .columns
        .iter()
        .position(|column| column.role == ColumnRole::NodePool)
        .expect("a NodePool column");
    let (karpenter, others): (Vec<_>, Vec<_>) =
        snapshot.rows.iter().partition(|row| &*row.name == NODE);
    assert_eq!(karpenter[0].cell_text(pool, 0), "general");
    assert!(karpenter[0].protected_from_disruption());
    // The recorded cluster's own nodes have no NodePool and no protection.
    assert!(!others.is_empty());
    for row in others {
        assert_eq!(row.cell_text(pool, 0), "", "{}", row.name);
        assert!(!row.protected_from_disruption(), "{}", row.name);
    }
    // Reading the list wrote nothing.
    assert!(server.writes().is_empty());
}
