//! What a destructive change reaches beyond its object (#1072), as `review_write_with_blast`
//! reads it from the fake API server: only reads, made through the review's gate, and a read
//! that fails is said as not read. `review_write`, which fleet reviews use, reads none of it.
//! No cluster needed.

use flint_core::blast_radius::{AutoscalerKind, BlastRadius, Count, Gap};
use flint_core::write::{WriteProposal, WriteTarget};
use flint_core::{KindId, Settings};
use flint_e2e::fake_api::{CONTEXT, FakeApiServer, Fault, Gvr, Options, Verb};
use serde_json::json;

#[allow(dead_code, reason = "this binary uses only the started core")]
mod core_support;

use core_support::Core;

fn target(
    server: &FakeApiServer,
    kind: KindId,
    namespace: Option<&str>,
    name: &str,
) -> WriteTarget {
    WriteTarget {
        cluster: CONTEXT.into(),
        server: Some(server.url()),
        kind,
        namespace: namespace.map(str::to_owned),
        name: name.to_owned(),
        uid: None,
        resource_version: None,
    }
}

// covers #1072: a Namespace's deletion is reviewed with counts of what it holds, read with
// metadata lists only; a kind the server refuses is said as not read, and nothing is written.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_namespace_deletion_counts_what_it_holds() {
    let server = FakeApiServer::start_with(Options {
        whole_metadata_lists: true,
        ..Options::default()
    })
    .await
    .unwrap();
    let core = Core::start_with(&server, Some("demo"), Settings::default()).await;
    server.inject(
        Fault::forbidden()
            .on(&Gvr::core("configmaps"))
            .verb(Verb::List),
    );
    let review = core
        .handle
        .review_write_with_blast(
            target(&server, KindId::namespaces(), None, "demo"),
            WriteProposal::Delete,
        )
        .await
        .unwrap();
    let BlastRadius::Namespace(held) = review.blast() else {
        panic!("{:?}", review.blast());
    };
    let count = |kind: &str| held.iter().find(|h| h.kind == kind).unwrap().count.clone();
    let exactly = |n| Ok(Count { n, at_least: false });
    assert_eq!(count("Pods"), exactly(7));
    assert_eq!(count("Deployments"), exactly(2));
    // This server answers a metadata-only list with whole objects, as one that ignores the ask
    // would: Secrets are then not counted, rather than read with their data.
    assert!(
        matches!(count("Secrets"), Err(Gap::Failed(_))),
        "{:?}",
        count("Secrets")
    );
    assert_eq!(count("ConfigMaps"), Err(Gap::Forbidden));
    assert!(server.writes().is_empty(), "a review writes nothing");
    let secrets = server
        .requests()
        .into_iter()
        .filter(|r| r.path == "/api/v1/namespaces/demo/secrets")
        .collect::<Vec<_>>();
    assert!(!secrets.is_empty());
    assert!(
        secrets
            .iter()
            .all(|r| r.accept.contains("as=PartialObjectMetadataList")),
        "Secrets are counted from their metadata only"
    );
}

// covers #1072: a scale is reviewed with the HorizontalPodAutoscaler that will set the count
// back.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_scale_names_the_autoscaler_that_overrides_it() {
    let server = FakeApiServer::start().await.unwrap();
    server.set_object(
        &Gvr::new("autoscaling", "v2", "horizontalpodautoscalers"),
        json!({
            "apiVersion": "autoscaling/v2",
            "kind": "HorizontalPodAutoscaler",
            "metadata": {"name": "web", "namespace": "demo", "uid": "uid-hpa",
                         "resourceVersion": "100"},
            "spec": {
                "scaleTargetRef": {"apiVersion": "apps/v1", "kind": "Deployment", "name": "web"},
                "minReplicas": 2,
                "maxReplicas": 6,
            },
        }),
    );
    let core = Core::start_with(&server, Some("demo"), Settings::default()).await;
    let review = core
        .handle
        .review_write_with_blast(
            target(
                &server,
                KindId::new("apps", "deployments"),
                Some("demo"),
                "web",
            ),
            WriteProposal::Scale { to: 5 },
        )
        .await
        .unwrap();
    let BlastRadius::Scale {
        to,
        autoscalers,
        scaled_objects,
    } = review.blast()
    else {
        panic!("{:?}", review.blast());
    };
    assert_eq!(*to, 5);
    let autoscalers = autoscalers.as_ref().unwrap();
    assert_eq!(autoscalers.len(), 1);
    assert_eq!(autoscalers[0].kind, AutoscalerKind::HorizontalPodAutoscaler);
    assert_eq!(autoscalers[0].name, "web");
    // The recorded cluster serves no KEDA.
    assert_eq!(*scaled_objects, None);
    assert!(server.writes().iter().all(|w| w.is_dry_run()));
}

// covers #1072: `review_write`, the review a fleet action makes of each member, reads nothing
// beyond its object: no counts, so no latency and no member failed by a refused read.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_review_without_blast_reads_nothing_beyond_its_object() {
    let server = FakeApiServer::start().await.unwrap();
    let core = Core::start_with(&server, Some("demo"), Settings::default()).await;
    let review = core
        .handle
        .review_write(
            target(&server, KindId::namespaces(), None, "demo"),
            WriteProposal::Delete,
        )
        .await
        .unwrap();
    assert_eq!(*review.blast(), BlastRadius::None);
    let counted = server
        .requests()
        .into_iter()
        .filter(|r| r.path == "/api/v1/namespaces/demo/secrets")
        .count();
    assert_eq!(counted, 0, "no list was sent to count what it holds");
}
