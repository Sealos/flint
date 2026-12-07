//! A cluster's feed polls Warning events, claims and pod usage only while something reads them
//! (#1157): a watched cluster with no view open sends none of those requests, and its problems
//! are still checked. Against the fake API server.

use std::time::Duration;

use flint_core::Settings;
use flint_core::telemetry::{Availability, SideNeed, SideRead, UsageRead};
use flint_e2e::fake_api::{CONTEXT, FakeApiServer, Gvr, RequestRecord};

#[allow(dead_code)]
mod core_support;

use core_support::{Core, WAIT};

/// Long enough for every poll of a feed to have run at least once if it was going to.
const QUIET: Duration = Duration::from_secs(2);

fn is_warning_list(request: &RequestRecord) -> bool {
    request.is_about(&Gvr::core("events"))
        && request.parsed_query().field_selector.as_deref() == Some("type=Warning")
}

fn is_claim_list(request: &RequestRecord) -> bool {
    request.path == Gvr::core("persistentvolumeclaims").collection_path(None)
}

fn is_pod_usage(request: &RequestRecord) -> bool {
    request.path == "/apis/metrics.k8s.io/v1beta1/pods"
}

fn is_node_usage(request: &RequestRecord) -> bool {
    request.path == "/apis/metrics.k8s.io/v1beta1/nodes"
}

/// The side polls among `server`'s requests so far: Warning events, claims, pod usage.
fn side_polls(server: &FakeApiServer) -> [usize; 3] {
    let requests = server.requests();
    let count = |pred: fn(&RequestRecord) -> bool| requests.iter().filter(|r| pred(r)).count();
    [
        count(is_warning_list),
        count(is_claim_list),
        count(is_pod_usage),
    ]
}

/// Waits until the cluster's feed has checked every kind once.
async fn until_checked(core: &Core) {
    let mut updates = core.handle.telemetry_updates();
    tokio::time::timeout(WAIT, async {
        while updates.changed().await {
            let checked = core
                .handle
                .telemetry(CONTEXT)
                .is_some_and(|feed| feed.snapshot.availability == Availability::Checked);
            if checked {
                return;
            }
        }
        panic!("the core stopped");
    })
    .await
    .expect("the feed checks the cluster");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_feed_nobody_reads_sends_no_side_polls_until_a_reader_comes() {
    let server = FakeApiServer::start().await.unwrap();
    let core = Core::start_with(&server, None, Settings::default()).await;
    until_checked(&core).await;
    server
        .wait_for_request(WAIT, is_node_usage)
        .await
        .expect("node usage is always polled");
    tokio::time::sleep(QUIET).await;
    assert_eq!(
        side_polls(&server),
        [0, 0, 0],
        "no view open: no Warning events, claims or pod usage read"
    );

    // An open dashboard reads the events and claims at once, and not pod usage.
    let dashboard = core
        .handle
        .want_side_reads(CONTEXT, SideNeed::EventsAndClaims);
    server
        .wait_for_request(WAIT, is_warning_list)
        .await
        .unwrap();
    server.wait_for_request(WAIT, is_claim_list).await.unwrap();
    assert_eq!(side_polls(&server)[2], 0, "pod usage is still unread");
    let mut updates = core.handle.telemetry_updates();
    tokio::time::timeout(WAIT, async {
        loop {
            let reads = core.handle.telemetry(CONTEXT).expect("feed").reads;
            if reads.warning_events.current().is_some() && reads.pending_claims.current().is_some()
            {
                return;
            }
            assert!(updates.changed().await, "the core stopped");
        }
    })
    .await
    .expect("the dashboard's counts arrive");

    // A usage column reads pod usage.
    let usage = core.handle.want_side_reads(CONTEXT, SideNeed::PodUsage);
    server.wait_for_request(WAIT, is_pod_usage).await.unwrap();

    // Once both close, what they read is forgotten and nothing more is sent.
    drop((dashboard, usage));
    tokio::time::timeout(WAIT, async {
        loop {
            let reads = core.handle.telemetry(CONTEXT).expect("feed").reads;
            if reads.warning_events == SideRead::Waiting
                && reads.pending_claims == SideRead::Waiting
                && reads.pod_usage == UsageRead::Waiting
            {
                return;
            }
            assert!(updates.changed().await, "the core stopped");
        }
    })
    .await
    .expect("the reads are dropped once nobody reads them");
    let closed = side_polls(&server);
    tokio::time::sleep(QUIET).await;
    assert_eq!(side_polls(&server), closed, "no poll after the last reader");
}
