//! Recordings (ADR-0018) against the fake API server: a workload's logs, events and pod usage
//! kept in `recordings.sqlite` with no log tab open.

use std::os::unix::fs::PermissionsExt as _;
use std::time::Duration;

use flint_core::recordings::{Contents, EventKind, RecordingId, RecordingTarget};
use flint_e2e::fake_api::{CONTEXT, ContainerLog, FakeApiServer, FakePod, MetricsTarget};

#[allow(dead_code)]
mod core_support;

use core_support::{Core, WAIT};

const A: &str = "web-69c6f74b8b-qv4xv";
const B: &str = "web-69c6f74b8b-x4gss";

fn web() -> RecordingTarget {
    RecordingTarget::Workload {
        kind: "Deployment".into(),
        name: "web".into(),
    }
}

fn event(uid: &str, kind: &str, name: &str, reason: &str) -> serde_json::Value {
    serde_json::json!({
        "apiVersion": "v1",
        "kind": "Event",
        "metadata": {"name": format!("{name}.{uid}"), "namespace": "demo", "uid": uid},
        "involvedObject": {"kind": kind, "name": name, "namespace": "demo"},
        "reason": reason,
        "message": format!("{reason} on {name}"),
        "type": "Warning",
        "count": 1,
        "lastTimestamp": "2026-12-07T10:00:00Z",
    })
}

/// Reads the recording until `done` holds. On a timeout, says what the recording held.
async fn until(
    core: &Core,
    server: &FakeApiServer,
    id: RecordingId,
    what: &str,
    done: impl Fn(&Contents) -> bool,
) -> Contents {
    let mut last = Contents::default();
    let found = tokio::time::timeout(WAIT, async {
        loop {
            let contents = core
                .handle
                .read_recording(id, i64::MIN, i64::MAX, 1000)
                .await
                .expect("the recording reads back");
            if done(&contents) {
                return contents;
            }
            last = contents;
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await;
    found.unwrap_or_else(|_| {
        panic!(
            "timed out waiting for {what}; lines {:?}, events {:?}, samples {:?}, gaps {:?}; \
             {} open log streams; log requests {:?}",
            texts(&last),
            last.events
                .iter()
                .map(|e| (&e.object_kind, &e.object_name))
                .collect::<Vec<_>>(),
            last.samples,
            last.gaps,
            server.open_log_streams(),
            server
                .log_requests()
                .iter()
                .map(|r| format!("{}?{} -> {:?}", r.path, r.query, r.status))
                .collect::<Vec<_>>()
        )
    })
}

fn texts(contents: &Contents) -> Vec<String> {
    contents
        .lines
        .iter()
        .map(|l| format!("{}/{} {}", l.pod, l.container, l.text))
        .collect()
}

// covers UP-110: a recording keeps a workload's logs, its pods' events and their usage, with no
// log tab open, stores credentials redacted, and writes nothing to the cluster.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_recording_keeps_a_workloads_logs_events_and_usage() {
    let server = FakeApiServer::start().await.unwrap();
    let events = server.gvr("events");
    server.set_object(&events, event("e1", "Pod", A, "BackOff"));
    server.set_object(&events, event("e2", "Deployment", "web", "RecordedScale"));
    server.set_object(&events, event("e3", "Pod", "someone-else", "BackOff"));
    server.set_metrics(&MetricsTarget::pod("demo", A), "250m", "64Mi");
    let core = Core::start_with(&server, Some("demo"), Default::default()).await;

    let id = core
        .handle
        .start_recording(CONTEXT, &server.url(), None, "demo", web())
        .await
        .expect("recording starts");
    server.wait_for_log_streams(2, WAIT).await.unwrap();
    let secret = "Authorization: Bearer s3cr3t-t0ken-value-0123";
    server.append_log(
        &ContainerLog::new("demo", A),
        &format!("hello from a\n{secret}\n"),
    );
    server.append_log(&ContainerLog::new("demo", B), "hello from b\n");

    let contents = until(&core, &server, id, "lines, events and samples", |c| {
        let lines = texts(c);
        lines.contains(&format!("{A}/nginx hello from a"))
            && lines.contains(&format!("{B}/nginx hello from b"))
            && lines.len() >= 3
            && c.events.iter().any(|e| e.object_name == "web")
            && !c.samples.is_empty()
    })
    .await;

    let lines = texts(&contents);
    assert!(
        !lines.iter().any(|l| l.contains("s3cr3t")),
        "credentials are stored redacted: {lines:?}"
    );
    // The fixtures hold events of their own for both pods: ours are among them, once each.
    let ours = |reason: &str, name: &str| {
        contents
            .events
            .iter()
            .filter(|e| e.reason == reason && e.object_name == name)
            .count()
    };
    assert_eq!(ours("BackOff", A), 1);
    assert_eq!(ours("RecordedScale", "web"), 1);
    assert!(
        contents
            .events
            .iter()
            .all(|e| [("Deployment", "web"), ("Pod", A), ("Pod", B)]
                .contains(&(e.object_kind.as_str(), e.object_name.as_str()))),
        "only the workload's and its pods' events"
    );
    let warning = contents.events.iter().find(|e| e.reason == "RecordedScale");
    assert_eq!(warning.map(|e| e.kind), Some(EventKind::Warning));
    let sample = &contents.samples[0];
    assert_eq!((sample.pod.as_str(), sample.cpu_millicores), (A, 250));
    assert_eq!(sample.memory_bytes, 64 << 20);
    assert!(contents.gaps.is_empty());

    // Recording the same workload again is the same recording.
    let again = core
        .handle
        .start_recording(CONTEXT, &server.url(), None, "demo", web())
        .await;
    assert_eq!(again, Ok(id));

    assert!(core.handle.stop_recording(id).await, "it was running");
    assert!(!core.handle.stop_recording(id).await, "it has ended");
    server.wait_for_log_streams(0, WAIT).await.unwrap();

    let file = core.dir.path().join("config").join("recordings.sqlite");
    let mode = std::fs::metadata(&file).unwrap().permissions().mode();
    assert_eq!(mode & 0o777, 0o600, "owner-only");
    assert!(server.writes().is_empty(), "a recording reads only");
}

// covers UP-110: a target that is not a workload, pod or selector is refused.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_unknown_workload_kind_is_not_recorded() {
    let server = FakeApiServer::start().await.unwrap();
    let core = Core::start_with(&server, Some("demo"), Default::default()).await;
    let target = RecordingTarget::Workload {
        kind: "CronJob".into(),
        name: "nightly".into(),
    };

    let refused = core
        .handle
        .start_recording(CONTEXT, &server.url(), None, "demo", target)
        .await;

    assert!(refused.is_err());
    let file = core.dir.path().join("config").join("recordings.sqlite");
    assert!(!file.exists(), "nothing is created for a refused recording");
}

// covers UP-110: a recording of one pod keeps each of its containers as a stream of its own.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_recording_of_a_pod_keeps_every_container() {
    let server = FakeApiServer::start().await.unwrap();
    server.add_pod(FakePod::new("demo", "multi", &["app", "sidecar"]));
    let core = Core::start_with(&server, Some("demo"), Default::default()).await;
    let target = RecordingTarget::Pod {
        name: "multi".into(),
    };

    let id = core
        .handle
        .start_recording(CONTEXT, &server.url(), None, "demo", target)
        .await
        .expect("recording starts");
    server.wait_for_log_streams(2, WAIT).await.unwrap();
    server.append_log(
        &ContainerLog::new("demo", "multi").container("app"),
        "one\n",
    );
    server.append_log(
        &ContainerLog::new("demo", "multi").container("sidecar"),
        "two\n",
    );

    until(&core, &server, id, "both containers' lines", |c| {
        let lines = texts(c);
        lines.contains(&"multi/app one".to_owned())
            && lines.contains(&"multi/sidecar two".to_owned())
    })
    .await;
    assert!(core.handle.stop_recording(id).await);
    assert!(server.writes().is_empty(), "a recording reads only");
}

// covers UP-110: a blank selector would match the whole namespace, so it is refused.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_blank_selector_is_not_recorded() {
    let server = FakeApiServer::start().await.unwrap();
    let core = Core::start_with(&server, Some("demo"), Default::default()).await;
    let target = RecordingTarget::Selector {
        selector: " ".into(),
    };

    let refused = core
        .handle
        .start_recording(CONTEXT, &server.url(), None, "demo", target)
        .await;

    assert!(refused.is_err());
    let file = core.dir.path().join("config").join("recordings.sqlite");
    assert!(!file.exists(), "nothing is created for a refused recording");
}

// covers UP-110: a Record read from a context's old server is refused once the core has moved the
// context to another server, even before the screen has heard: nothing is recorded on either.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_start_read_before_a_repoint_is_refused() {
    let first = FakeApiServer::start().await.unwrap();
    let second = FakeApiServer::start().await.unwrap();
    let core = Core::start_with(&first, Some("demo"), Default::default()).await;

    second
        .write_kubeconfig(&core.dir.path().join("kubeconfig"), Some("demo"))
        .unwrap();
    core.handle.reload_kubeconfig().await.unwrap();
    let refused = core
        .handle
        .start_recording(CONTEXT, &first.url(), None, "demo", web())
        .await;

    let why = refused.expect_err("a start read on the old server is refused");
    assert!(why.contains("changed"), "{why}");
    assert_eq!(first.open_log_streams(), 0);
    assert_eq!(second.open_log_streams(), 0);
    let file = core.dir.path().join("config").join("recordings.sqlite");
    assert!(!file.exists(), "nothing is created for a refused recording");
}
