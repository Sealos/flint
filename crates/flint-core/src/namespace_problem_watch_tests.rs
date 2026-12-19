use std::convert::Infallible;
use std::sync::atomic::AtomicUsize;

use futures::StreamExt as _;
use http_body_util::StreamBody;
use hyper::body::{Bytes, Frame};
use kube::client::Body;
use serde_json::json;

use super::*;
use crate::namespace_request_watch::{IDLE, idle};

#[derive(Default)]
struct Access {
    cluster_wide: AtomicBool,
    probed: Notify,
    namespaced_reads: AtomicUsize,
}

#[allow(
    clippy::disallowed_methods,
    reason = "the test uses an in-process transport"
)]
fn client(access: Arc<Access>) -> kube::Client {
    let service = tower::service_fn(move |request: http::Request<Body>| {
        let access = access.clone();
        async move {
            let path = request.uri().path();
            let query = request.uri().query().unwrap_or_default();
            let watching = query.split('&').any(|pair| pair == "watch=true");
            let code = if path == "/api/v1/pods" {
                assert!(query.split('&').any(|pair| pair == "limit=1"));
                access.probed.notify_one();
                if access.cluster_wide.load(Ordering::Relaxed) {
                    200
                } else {
                    403
                }
            } else {
                assert!(path.contains("/namespaces/"));
                access.namespaced_reads.fetch_add(1, Ordering::Relaxed);
                200
            };
            let body = if code == 403 {
                json!({"kind": "Status", "apiVersion": "v1", "status": "Failure",
                    "message": "forbidden", "reason": "Forbidden", "code": 403})
            } else {
                json!({"metadata": {"resourceVersion": "1"}, "items": []})
            };
            let frame = (!watching)
                .then(|| Ok::<_, Infallible>(Frame::data(Bytes::from(body.to_string()))));
            let stream = futures::stream::iter(frame)
                .chain(futures::stream::pending())
                .take(if watching { usize::MAX } else { 1 });
            Ok::<_, Infallible>(
                http::Response::builder()
                    .status(code)
                    .body(StreamBody::new(stream))
                    .unwrap(),
            )
        }
    });
    kube::Client::new(service, "demo")
}

async fn until_counts(
    rx: &mut watch::Receiver<Arc<NamespaceProblemCounts>>,
    expected: NamespaceProblemCounts,
) {
    timeout(RECHECK_ACCESS, rx.wait_for(|counts| **counts == expected))
        .await
        .expect("problem counts to update")
        .unwrap();
}

#[tokio::test(start_paused = true)]
async fn lanes_follow_scope_only_while_cluster_wide_access_is_denied() {
    let access = Arc::new(Access::default());
    access.cluster_wide.store(true, Ordering::Relaxed);
    let mut watch = ProblemWatch::new("cluster".into());
    let mut rx = watch.subscribe();
    let (scope, scope_rx) = watch::channel(Arc::from(["demo".to_owned()]) as Arc<[String]>);
    watch.start(
        client(access.clone()),
        Target::default(),
        RequestGate::default(),
        scope_rx,
        ProblemWaits::default(),
        Default::default(),
    );

    timeout(RECHECK_ACCESS, access.probed.notified())
        .await
        .unwrap();
    tokio::time::advance(RECHECK_ACCESS / 2).await;
    assert_eq!(access.namespaced_reads.load(Ordering::Relaxed), 0);
    assert_eq!(**rx.borrow(), NamespaceProblemCounts::default());

    access.cluster_wide.store(false, Ordering::Relaxed);
    until_counts(&mut rx, NamespaceProblemCounts::for_tests([("demo", 0)])).await;
    scope.send_replace(Arc::from(["other".to_owned()]));
    until_counts(&mut rx, NamespaceProblemCounts::for_tests([("other", 0)])).await;

    access.cluster_wide.store(true, Ordering::Relaxed);
    until_counts(&mut rx, NamespaceProblemCounts::default()).await;
}

#[tokio::test(start_paused = true)]
async fn the_idle_grace_keeps_running_while_a_viewer_is_open() {
    let watch = Arc::new(ProblemWatch::new("cluster".into()));
    assert!(!watch.needs_task());
    let first = watch.subscribe();
    assert!(watch.needs_task());
    let watch_for_task = watch.clone();
    let task = tokio::spawn(async move {
        idle(&watch_for_task.totals, &watch_for_task.opened).await;
    });
    drop(first);
    tokio::task::yield_now().await;
    tokio::time::advance(IDLE / 2).await;
    let reopened = watch.subscribe();
    tokio::time::advance(IDLE).await;
    assert!(!task.is_finished());
    drop(reopened);
    tokio::task::yield_now().await;
    tokio::time::advance(IDLE - Duration::from_secs(1)).await;
    assert!(!task.is_finished());
    tokio::time::advance(Duration::from_secs(1)).await;
    task.await.unwrap();
}

#[test]
fn equal_or_stopped_reports_do_not_wake_viewers() {
    let watch = ProblemWatch::new("cluster".into());
    let mut rx = watch.subscribe();
    let report = Reports {
        totals: watch.totals.clone(),
        current: Arc::new(AtomicBool::new(true)),
    };
    let counts = || NamespaceProblemCounts {
        counts: HashMap::from([("demo".into(), 0)]),
    };
    report.send(counts());
    assert!(rx.has_changed().unwrap());
    assert_eq!(rx.borrow_and_update().get("demo"), Some(0));
    report.send(counts());
    assert!(!rx.has_changed().unwrap());
    report.current.store(false, Ordering::Release);
    report.send(NamespaceProblemCounts::default());
    assert!(!rx.has_changed().unwrap());
}
