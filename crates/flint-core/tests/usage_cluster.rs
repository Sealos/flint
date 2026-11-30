//! UP-61 against the dev cluster: the readings the pod and node lists show come from the real
//! metrics-server (installed by `scripts/cluster-fixtures.sh`) and follow it as it scrapes again.
//! Ignored by default; run with `--include-ignored` and `FLINT_TEST_KUBECONFIG` pointing at the
//! throwaway kind cluster (`scripts/dev-cluster.sh`). Read-only: nothing is created.
//!
//! The metrics-server missing is the fake API server's case
//! (`flint-e2e/tests/dashboard_usage.rs`): a kind cluster built with it cannot lose it.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use flint_core::metrics_trend::TrendStore;
use flint_core::telemetry::{Telemetry, TelemetryTiming, UsageRead, start_for_tests};

/// A scrape comes about every 15 s, and the first can take a minute after the server starts.
const WAIT: Duration = Duration::from_secs(120);

/// Waits until `read` returns a value, polling the feed's side reads.
async fn until<T>(what: &str, feed: &Telemetry, read: impl Fn(&Telemetry) -> Option<T>) -> T {
    tokio::time::timeout(WAIT, async {
        loop {
            if let Some(found) = read(feed) {
                return found;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("timed out on {what}: {:#?}", feed.side_reads()))
}

// covers UP-61: node and pod readings arrive from metrics-server, are real figures, and a later
// scrape replaces them.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "needs the dev cluster: set FLINT_TEST_KUBECONFIG and pass --include-ignored"]
async fn up_61_metrics_from_metrics_server() {
    let path = std::path::PathBuf::from(
        std::env::var_os("FLINT_TEST_KUBECONFIG").expect("FLINT_TEST_KUBECONFIG is not set"),
    );
    let kubeconfig = kube::config::Kubeconfig::read_from(&path).unwrap();
    let context = flint_core::kubeconfig::load(&[path]).contexts[0]
        .name
        .clone();
    let timing = TelemetryTiming {
        metrics_every: Duration::from_millis(500),
        ..TelemetryTiming::default()
    };
    let store = Arc::new(Mutex::new(TrendStore::new()));
    let feed = start_for_tests(&kubeconfig, &context, store, timing)
        .await
        .unwrap();

    let nodes = until("node readings", &feed, |feed| {
        match feed.side_reads().node_usage {
            UsageRead::Current(nodes) if !nodes.is_empty() => Some(nodes),
            _ => None,
        }
    })
    .await;
    let (name, usage) = nodes.iter().next().unwrap();
    assert!(!name.is_empty());
    assert!(usage.cpu.millis() > 0, "{name} uses no CPU: {usage:?}");
    assert!(usage.memory.bytes() > 0, "{name} uses no memory: {usage:?}");

    // The control plane's own pods are always there, and metrics-server reports them.
    let pods = until("pod readings", &feed, |feed| {
        match feed.side_reads().pod_usage {
            UsageRead::Current(pods)
                if pods.keys().any(|(namespace, _)| namespace == "kube-system") =>
            {
                Some(pods)
            }
            _ => None,
        }
    })
    .await;
    assert!(pods.values().all(|sample| sample.usage.memory.bytes() > 0));

    // Refresh: metrics-server scrapes again and the feed shows a newer window for every pod
    // checked: a missing pod or an empty reading is not a refresh.
    let first: Vec<_> = pods
        .iter()
        .filter(|((namespace, _), _)| namespace == "kube-system")
        .filter_map(|(key, sample)| Some((key.clone(), sample.window_start()?)))
        .collect();
    assert!(!first.is_empty(), "no kube-system pod reported a window");
    until("a newer window for every pod", &feed, |feed| {
        let UsageRead::Current(now) = feed.side_reads().pod_usage else {
            return None;
        };
        first
            .iter()
            .all(|(key, start)| {
                now.get(key)
                    .and_then(|sample| sample.window_start())
                    .is_some_and(|newer| newer > *start)
            })
            .then_some(())
    })
    .await;

    // The feed publishes a node reading only when it changes, so one that differs from the
    // first is from a later scrape.
    until("a newer node reading", &feed, |feed| {
        match feed.side_reads().node_usage {
            UsageRead::Current(now) if !now.is_empty() && *now != *nodes => Some(()),
            _ => None,
        }
    })
    .await;
    feed.stop().await;
}
