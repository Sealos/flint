//! Recordings (ADR-0018) against the fake API server: a workload's logs, events and pod usage
//! kept in `recordings.sqlite` with no log tab open.

use std::os::unix::fs::PermissionsExt as _;
use std::time::Duration;

use flint_core::RecordingNews;
use flint_core::handle::{Command, Event, RecordingRead};
use flint_core::recordings::{
    Answer, Contents, EventKind, GapReason, MAX_AUTO_RECORDINGS, Missed, NotRecorded, Query,
    RecordingId, RecordingTarget, Uncaptured,
};
use flint_e2e::fake_api::{
    CONTEXT, ContainerLog, FakeApiServer, FakePod, Fault, MetricsTarget, Verb,
};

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

/// What a start read on the core's context now is bound to, for the object with `uid`: its
/// server, definition and whole definition, as the cluster list shows them.
async fn read_on(core: &Core, uid: Option<String>) -> RecordingRead {
    let events = core.handle.events();
    core.handle.send(Command::ReloadKubeconfig);
    tokio::time::timeout(WAIT, async {
        loop {
            if let Event::ClustersChanged(snapshot) = events.recv().await.expect("core running")
                && let Some(cluster) = snapshot.clusters.iter().find(|c| c.info.name == CONTEXT)
            {
                return cluster
                    .recording_read(uid)
                    .expect("a server and a whole definition");
            }
        }
    })
    .await
    .expect("the clusters in time")
}

/// The uid of `name` in `demo`, of the resource `plural`, as the server holds it now.
fn uid_of(server: &FakeApiServer, plural: &str, name: &str) -> Option<String> {
    let object = server.object(&server.gvr(plural), Some("demo"), name)?;
    object["metadata"]["uid"].as_str().map(str::to_owned)
}

/// What a start of Deployment `web`, read now, is bound to.
async fn web_read(core: &Core, server: &FakeApiServer) -> RecordingRead {
    read_on(core, uid_of(server, "deployments", "web")).await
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

// covers UP-114: a refused credential pauses a recording. The running list says why, and it is
// announced once, however many checks find it still paused; nothing signs in.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_recording_that_waits_for_a_sign_in_says_so_once() {
    let server = FakeApiServer::start().await.unwrap();
    let core = Core::start_with(&server, Some("demo"), Default::default()).await;
    let read = web_read(&core, &server).await;
    let events = core.handle.events();
    server.inject(Fault::status(401).on(&server.gvr("events")));
    let id = core
        .handle
        .start_recording(CONTEXT, read, "demo", web())
        .await
        .expect("recording starts");
    let mut running = core.handle.running_recordings();
    tokio::time::timeout(WAIT, async {
        while running
            .borrow_and_update()
            .first()
            .and_then(|r| r.paused.map(|gap| gap.reason))
            != Some(GapReason::SignInNeeded)
        {
            running.changed().await.expect("core running");
        }
    })
    .await
    .expect("the pause is published");
    let listed = core.handle.list_recordings().await.unwrap();
    let open = listed[0].uncaptured.open_gap.expect("an open gap");
    assert_eq!((listed[0].id, open.reason), (id, GapReason::SignInNeeded));

    // Past the next check too, which finds the same.
    let mut news = Vec::new();
    let _ = tokio::time::timeout(Duration::from_secs(20), async {
        while let Ok(event) = events.recv().await {
            if let Event::RecordingStarted(told) = event {
                news.push((told.id, told.news));
            }
        }
    })
    .await;
    assert_eq!(news, [(id, RecordingNews::SignInNeeded)]);
    assert!(server.writes().is_empty());
}

// covers UP-110: a recording keeps a workload's logs, its pods' events and their usage, with no
// log tab open, stores credentials redacted, and writes nothing to the cluster.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_recording_keeps_a_workloads_logs_events_and_usage() {
    let server = FakeApiServer::start().await.unwrap();
    let events = server.gvr("events");
    server.set_object(&events, event("e1", "Pod", A, "BackOff"));
    // An event names the object it is about by uid too: the recording keeps only its own.
    let mut scaled = event("e2", "Deployment", "web", "RecordedScale");
    scaled["involvedObject"]["uid"] = serde_json::json!(uid_of(&server, "deployments", "web"));
    server.set_object(&events, scaled);
    server.set_object(&events, event("e3", "Pod", "someone-else", "BackOff"));
    server.set_metrics(&MetricsTarget::pod("demo", A), "250m", "64Mi");
    let core = Core::start_with(&server, Some("demo"), Default::default()).await;

    let id = core
        .handle
        .start_recording(CONTEXT, web_read(&core, &server).await, "demo", web())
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
        .start_recording(CONTEXT, web_read(&core, &server).await, "demo", web())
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

// covers UP-110: replacing a pod leaves its Deployment running and keeps both pods' data
// in the same recording.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_workload_recording_follows_a_replacement_pod() {
    const NEW: &str = "web-69c6f74b8b-zz9kq";
    let server = FakeApiServer::start().await.unwrap();
    let events = server.gvr("events");
    server.set_object(&events, event("old", "Pod", A, "BeforeRollout"));
    server.set_metrics(&MetricsTarget::pod("demo", A), "250m", "64Mi");
    let core = Core::start_with(&server, Some("demo"), Default::default()).await;
    let id = core
        .handle
        .start_recording(CONTEXT, web_read(&core, &server).await, "demo", web())
        .await
        .expect("recording starts");
    server.wait_for_log_streams(2, WAIT).await.unwrap();

    server.append_log(&ContainerLog::new("demo", A), "old ready\nold draining\n");

    let kept = |c: &Contents, pod: &str, lines: [&str; 2], reason: &str, cpu, memory| {
        lines.iter().all(|text| {
            c.lines
                .iter()
                .any(|l| l.pod == pod && l.container == "nginx" && l.text == *text)
        }) && c
            .events
            .iter()
            .any(|e| e.object_kind == "Pod" && e.object_name == pod && e.reason == reason)
            && c.samples
                .iter()
                .any(|s| s.pod == pod && s.cpu_millicores == cpu && s.memory_bytes == memory)
    };
    let original = |c: &Contents| {
        kept(
            c,
            A,
            ["old ready", "old draining"],
            "BeforeRollout",
            250,
            64 << 20,
        )
    };
    until(&core, &server, id, "the original pod's data", original).await;

    let replacement = server.pod("demo", A).expect("a pod of web").sibling(NEW);
    server.replace_pod("demo", A, replacement);
    server.append_log(&ContainerLog::new("demo", B), "during rollout\n");
    server.set_object(&events, event("new", "Pod", NEW, "AfterRollout"));
    server.set_metrics(&MetricsTarget::pod("demo", NEW), "500m", "128Mi");
    server.append_log(&ContainerLog::new("demo", NEW), "new starting\nnew ready\n");

    let contents = until(&core, &server, id, "the replacement pod's data", |c| {
        c.lines
            .iter()
            .any(|l| l.pod == B && l.text == "during rollout")
            && kept(
                c,
                NEW,
                ["new starting", "new ready"],
                "AfterRollout",
                500,
                128 << 20,
            )
    })
    .await;
    assert!(
        original(&contents),
        "the first pod's data survived the handover"
    );
    // Every scripted line arrived, including the other replica's during the handover.
    // A replaced pod is no gap: gaps open only for capture pauses.
    assert!(contents.gaps.is_empty(), "{:?}", contents.gaps);
    assert!(core.handle.stop_recording(id).await, "still recording web");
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

    let read = read_on(&core, Some("cronjobs-nightly".into())).await;
    let refused = core
        .handle
        .start_recording(CONTEXT, read, "demo", target)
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

    let read = read_on(&core, uid_of(&server, "pods", "multi")).await;
    let id = core
        .handle
        .start_recording(CONTEXT, read, "demo", target)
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
        .start_recording(CONTEXT, read_on(&core, None).await, "demo", target)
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
    let read = web_read(&core, &first).await;

    second
        .write_kubeconfig(&core.dir.path().join("kubeconfig"), Some("demo"))
        .unwrap();
    core.handle.reload_kubeconfig().await.unwrap();
    let refused = core
        .handle
        .start_recording(CONTEXT, read, "demo", web())
        .await;

    let why = refused.expect_err("a start read on the old server is refused");
    assert!(why.contains("changed"), "{why}");
    assert_eq!(first.open_log_streams(), 0);
    assert_eq!(second.open_log_streams(), 0);
    let file = core.dir.path().join("config").join("recordings.sqlite");
    assert!(!file.exists(), "nothing is created for a refused recording");
}

// covers UP-110, #1200: a Record read before the context was given another user on the same
// server and proxy is refused, though its server and confirmed definition did not move: it was
// read on another connection. Nothing is recorded.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_start_read_before_another_user_on_the_same_server_is_refused() {
    let server = FakeApiServer::start().await.unwrap();
    let core = Core::start_with(&server, Some("demo"), Default::default()).await;
    let read = web_read(&core, &server).await;

    let mut config = server.kubeconfig(Some("demo"));
    for user in &mut config.auth_infos {
        let auth = user.auth_info.get_or_insert_with(Default::default);
        auth.token = Some("another-user".to_owned().into());
    }
    flint_e2e::fake_api::kubeconfig::write(&core.dir.path().join("kubeconfig"), &config).unwrap();
    core.handle.reload_kubeconfig().await.unwrap();
    let now = web_read(&core, &server).await;
    assert_eq!(
        (now.server.as_str(), now.definition),
        (read.server.as_str(), read.definition),
        "the same server and confirmed definition"
    );
    assert_ne!(
        now.fingerprint, read.fingerprint,
        "another whole definition"
    );

    let refused = core
        .handle
        .start_recording(CONTEXT, read, "demo", web())
        .await;

    let why = refused.expect_err("a start read under the old user is refused");
    assert!(why.contains("changed"), "{why}");
    assert_eq!(server.open_log_streams(), 0);
    let file = core.dir.path().join("config").join("recordings.sqlite");
    assert!(!file.exists(), "nothing is created for a refused recording");
}

// covers UP-110, #1200: a Record read on a workload or pod that another object of the same name
// replaced before the start is refused: the uid it was read with is not the one there now.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_start_on_an_object_replaced_under_its_name_is_refused() {
    let server = FakeApiServer::start().await.unwrap();
    server.add_pod(FakePod::new("demo", "single", &["app"]));
    let core = Core::start_with(&server, Some("demo"), Default::default()).await;

    for (plural, target) in [
        ("deployments", web()),
        (
            "pods",
            RecordingTarget::Pod {
                name: "single".into(),
            },
        ),
    ] {
        let name = match &target {
            RecordingTarget::Workload { name, .. } | RecordingTarget::Pod { name } => name.clone(),
            RecordingTarget::Selector { .. } => unreachable!(),
        };
        let read = read_on(&core, uid_of(&server, plural, &name)).await;
        // Deleted and created again under the same name: another uid.
        let gvr = server.gvr(plural);
        let mut object = server
            .object(&gvr, Some("demo"), &name)
            .expect("the object");
        object["metadata"]["uid"] = serde_json::json!(format!("{name}-replacement"));
        server.set_object(&gvr, object);

        let refused = core
            .handle
            .start_recording(CONTEXT, read, "demo", target)
            .await;

        let why = refused.expect_err("the replacement is not recorded");
        assert!(why.contains("replaced"), "{why}");
    }
    assert_eq!(server.open_log_streams(), 0);
    let file = core.dir.path().join("config").join("recordings.sqlite");
    assert!(!file.exists(), "nothing is created for a refused recording");
}

// covers UP-112, #1200: a recording another Flint left open lists as running while that Flint
// runs, and as interrupted (not running, so deletable) as soon as it is gone, never as stopped;
// a Flint opened on the same folder lists it so too and deletes it at once.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_recording_a_gone_flint_left_lists_as_interrupted_at_once() {
    use flint_core::recordings::{Answer, Query, Reader, RecordingSummary};

    let server = FakeApiServer::start().await.unwrap();
    let first = Core::start_with(&server, Some("demo"), Default::default()).await;
    let id = first
        .handle
        .start_recording(CONTEXT, web_read(&first, &server).await, "demo", web())
        .await
        .expect("recording starts");
    let config = first.dir.path().join("config");
    // Another process's view: a read-only list of the same file.
    let other = Reader::open(&config).unwrap().expect("a store");
    let listed = |reader: &Reader| -> RecordingSummary {
        let Answer::List(all) = reader.query(Query::List).unwrap() else {
            panic!("a list");
        };
        all.into_iter().find(|s| s.id == id).expect("the recording")
    };
    let live = listed(&other);
    assert!(
        live.running() && !live.abandoned,
        "its Flint runs: {live:?}"
    );

    // The first Flint stops without ending what it records, as a crash does: inside a runtime,
    // dropping the core does not wait for its recordings.
    let Core { handle, dir } = first;
    drop(handle);
    let gone = tokio::time::timeout(WAIT, async {
        loop {
            let now = listed(&other);
            if now.abandoned {
                return now;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .expect("listed as left by a gone Flint");
    // Left open, or ended as interrupted if its capture saw its core go first: never stopped.
    assert!(
        gone.ended_ms.is_none_or(|ended| ended >= gone.started_ms),
        "{gone:?}"
    );
    assert!(!gone.running());
    drop(other);

    let kubeconfig = dir.path().join("kubeconfig");
    let again = Core::start_on(dir, vec![kubeconfig], Default::default()).await;
    let summary = again
        .handle
        .list_recordings()
        .await
        .unwrap()
        .into_iter()
        .find(|s| s.id == id)
        .expect("the recording");
    assert!(summary.abandoned && !summary.running(), "{summary:?}");
    again
        .handle
        .delete_recording(id)
        .await
        .expect("a recording a gone Flint left is deleted");
    let left = again.handle.list_recordings().await.unwrap();
    assert!(left.iter().all(|s| s.id != id), "deleted");
    assert!(server.writes().is_empty(), "a recording reads only");
}

// covers #1309: Replay needs the server a recording was made on. One that ended still names it,
// and does so again in a new run once its cluster is connected as it was.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_ended_recording_names_its_server_after_a_restart() {
    let server = FakeApiServer::start().await.unwrap();
    let first = Core::start_with(&server, Some("demo"), Default::default()).await;
    let read = web_read(&first, &server).await;
    let recorded_on = read.server.clone();
    let id = first
        .handle
        .start_recording(CONTEXT, read, "demo", web())
        .await
        .expect("recording starts");
    assert!(first.handle.stop_recording(id).await);
    let named = async |core: &Core| {
        let listed = core.handle.list_recordings().await.unwrap();
        let summary = listed.into_iter().find(|s| s.id == id).expect("listed");
        assert!(summary.ended_ms.is_some(), "{summary:?}");
        summary.server
    };
    assert_eq!(named(&first).await.as_ref(), Some(&recorded_on));

    let Core { handle, dir } = first;
    drop(handle);
    let kubeconfig = dir.path().join("kubeconfig");
    let again = Core::start_on(dir, vec![kubeconfig], Default::default()).await;
    assert_eq!(named(&again).await.as_ref(), Some(&recorded_on));
    assert!(server.writes().is_empty(), "a recording reads only");
}

// covers UP-110, #1200: a workload recorded from a start read with its uid stops being recorded
// once another object takes its name: the recording ends at its next check instead of following
// the replacement's pods.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_recorded_workload_replaced_under_its_name_ends_the_recording() {
    let server = FakeApiServer::start().await.unwrap();
    let core = Core::start_with(&server, Some("demo"), Default::default()).await;
    let id = core
        .handle
        .start_recording(CONTEXT, web_read(&core, &server).await, "demo", web())
        .await
        .expect("recording starts");
    server.wait_for_log_streams(2, WAIT).await.unwrap();

    let gvr = server.gvr("deployments");
    let mut object = server.object(&gvr, Some("demo"), "web").expect("web");
    object["metadata"]["uid"] = serde_json::json!("web-replacement");
    server.set_object(&gvr, object);

    let ended = tokio::time::timeout(Duration::from_secs(45), async {
        loop {
            let listed = core.handle.list_recordings().await.unwrap();
            if let Some(ended) = listed
                .into_iter()
                .find(|s| s.id == id)
                .and_then(|s| s.ended_ms)
            {
                return ended;
            }
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
    })
    .await;
    assert!(
        ended.is_ok(),
        "the recording ended once its workload was replaced"
    );
    assert!(
        !core.handle.stop_recording(id).await,
        "nothing left to stop"
    );
    assert!(server.writes().is_empty(), "a recording reads only");
}

// covers UP-110, #1200: a pod recorded from a start read with its uid stops being recorded once
// another pod takes its name, as a workload's recording does, and lists it as running no more:
// the new pod's Record is then free to start its own.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_recorded_pod_replaced_under_its_name_ends_the_recording() {
    let server = FakeApiServer::start().await.unwrap();
    server.add_pod(FakePod::new("demo", "single", &["app"]));
    let core = Core::start_with(&server, Some("demo"), Default::default()).await;
    let target = RecordingTarget::Pod {
        name: "single".into(),
    };
    let read = read_on(&core, uid_of(&server, "pods", "single")).await;
    let id = core
        .handle
        .start_recording(CONTEXT, read, "demo", target)
        .await
        .expect("recording starts");
    // Listed with the pod it is bound to, so a row of another pod of the name stops nothing.
    let listed = core.handle.list_recordings().await.unwrap();
    let summary = listed.iter().find(|s| s.id == id).expect("listed");
    assert_eq!(summary.object, uid_of(&server, "pods", "single"));

    let gvr = server.gvr("pods");
    let mut object = server.object(&gvr, Some("demo"), "single").expect("single");
    object["metadata"]["uid"] = serde_json::json!("single-replacement");
    server.set_object(&gvr, object);
    let ended = tokio::time::timeout(Duration::from_secs(45), async {
        loop {
            let listed = core.handle.list_recordings().await.unwrap();
            if listed.iter().any(|s| s.id == id && s.ended_ms.is_some()) {
                return;
            }
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
    })
    .await;
    assert!(
        ended.is_ok(),
        "the recording ended once its pod was replaced"
    );
    assert!(server.writes().is_empty(), "a recording reads only");
}

// covers UP-110, #1200: a pod of a workload that took the recorded one's name, with the same
// selector, never has its lines stored, though it is listed long before the next check.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_replacement_workloads_pod_logs_are_never_recorded() {
    let server = FakeApiServer::start().await.unwrap();
    let core = Core::start_with(&server, Some("demo"), Default::default()).await;
    let id = core
        .handle
        .start_recording(CONTEXT, web_read(&core, &server).await, "demo", web())
        .await
        .expect("recording starts");
    server.wait_for_log_streams(2, WAIT).await.unwrap();
    server.append_log(&ContainerLog::new("demo", A), "before the replacement\n");
    until(&core, &server, id, "the recorded pod's line", |c| {
        texts(c).contains(&format!("{A}/nginx before the replacement"))
    })
    .await;

    let gvr = server.gvr("deployments");
    let mut object = server.object(&gvr, Some("demo"), "web").expect("web");
    object["metadata"]["uid"] = serde_json::json!("web-replacement");
    server.set_object(&gvr, object);
    const NEW: &str = "web-7d9f8c6b5d-zz9kq";
    let pod = server.pod("demo", A).expect("a pod of web").sibling(NEW);
    server.add_pod(pod);
    // Its stream may open before the recording ends; whatever it reads is not the recording's.
    let _ = server.wait_for_log_streams(3, Duration::from_secs(5)).await;
    server.append_log(&ContainerLog::new("demo", NEW), "from the replacement\n");

    let ended = tokio::time::timeout(Duration::from_secs(45), async {
        loop {
            let listed = core.handle.list_recordings().await.unwrap();
            if listed.iter().any(|s| s.id == id && s.ended_ms.is_some()) {
                return;
            }
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
    })
    .await;
    assert!(
        ended.is_ok(),
        "the recording ended once its workload was replaced"
    );
    let contents = core
        .handle
        .read_recording(id, i64::MIN, i64::MAX, 1000)
        .await
        .expect("the recording reads back");
    let lines = texts(&contents);
    assert!(
        !lines
            .iter()
            .any(|l| l.contains("from the replacement") || l.starts_with(NEW)),
        "no line of the replacement's pod: {lines:?}"
    );
    assert!(server.writes().is_empty(), "a recording reads only");
}

// covers UP-110, #1200: while the recorded workload cannot be read, a check keeps nothing of
// what it reads (the workload may have been replaced), and the recording goes on; once it can be
// read again, the next check stores it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_check_whose_workload_cannot_be_read_keeps_nothing() {
    let server = FakeApiServer::start().await.unwrap();
    let core = Core::start_with(&server, Some("demo"), Default::default()).await;
    let id = core
        .handle
        .start_recording(CONTEXT, web_read(&core, &server).await, "demo", web())
        .await
        .expect("recording starts");
    server.wait_for_log_streams(2, WAIT).await.unwrap();

    let deployments = server.gvr("deployments");
    server.inject(Fault::status(500).on(&deployments));
    let mut scaled = event("e9", "Deployment", "web", "WhileUnread");
    scaled["involvedObject"]["uid"] = serde_json::json!(uid_of(&server, "deployments", "web"));
    server.set_object(&server.gvr("events"), scaled);
    // More than a whole check interval.
    tokio::time::sleep(Duration::from_secs(20)).await;
    let contents = core
        .handle
        .read_recording(id, i64::MIN, i64::MAX, 1000)
        .await
        .expect("the recording reads back");
    assert!(
        !contents.events.iter().any(|e| e.reason == "WhileUnread"),
        "nothing kept while the workload could not be read"
    );
    let listed = core.handle.list_recordings().await.unwrap();
    assert!(
        listed.iter().any(|s| s.id == id && s.ended_ms.is_none()),
        "still recording"
    );

    server.clear_faults();
    until(
        &core,
        &server,
        id,
        "the event once the workload reads",
        |c| c.events.iter().any(|e| e.reason == "WhileUnread"),
    )
    .await;
    assert!(server.writes().is_empty(), "a recording reads only");
}

// covers UP-110, #1264: the core publishes the recordings it runs as they start and end: a
// recording that ends by itself (its Deployment replaced under its name) leaves the published
// list with no Stop.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn running_recordings_are_published_as_they_start_and_end_by_themselves() {
    let server = FakeApiServer::start().await.unwrap();
    let core = Core::start_with(&server, Some("demo"), Default::default()).await;
    let mut running = core.handle.running_recordings();
    assert!(running.borrow_and_update().is_empty());
    let id = core
        .handle
        .start_recording(CONTEXT, web_read(&core, &server).await, "demo", web())
        .await
        .expect("recording starts");
    let published = running.borrow_and_update().clone();
    assert_eq!(
        published.len(),
        1,
        "published by the time the start answers"
    );
    assert_eq!(
        (
            published[0].id,
            published[0].context.as_str(),
            &published[0].target
        ),
        (id, CONTEXT, &web())
    );

    let gvr = server.gvr("deployments");
    let mut object = server.object(&gvr, Some("demo"), "web").expect("web");
    object["metadata"]["uid"] = serde_json::json!("web-replacement");
    server.set_object(&gvr, object);
    tokio::time::timeout(Duration::from_secs(45), running.wait_for(|r| r.is_empty()))
        .await
        .expect("the end is published")
        .expect("the core runs");
    assert!(server.writes().is_empty(), "a recording reads only");
}

// covers UP-111, #1264: on a cluster kept watching with automatic recording on, a crash-looping
// pod starts a recording by itself, which the core publishes with no action in the app.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_automatic_start_is_published() {
    let server = FakeApiServer::start().await.unwrap();
    let settings = flint_core::Settings {
        watched_clusters: vec![flint_core::keep_watching::WatchedCluster::new(
            CONTEXT.to_owned(),
            server.url(),
        )],
        auto_record_clusters: vec![flint_core::settings::AutoRecordCluster {
            context: CONTEXT.to_owned(),
            server: server.url(),
        }],
        ..flint_core::Settings::default()
    };
    // The fake cluster's pod `crash-loop` is crash-looping from the start.
    let core = Core::start_with(&server, Some("demo"), settings).await;
    let mut running = core.handle.running_recordings();
    let crash_loop = RecordingTarget::Pod {
        name: "crash-loop".into(),
    };
    let published = tokio::time::timeout(
        Duration::from_secs(90),
        running.wait_for(|r| r.iter().any(|r| r.target == crash_loop)),
    )
    .await
    .expect("an automatic start is published")
    .expect("the core runs")
    .clone();
    let recording = published.iter().find(|r| r.target == crash_loop).unwrap();
    assert_eq!(recording.context, CONTEXT);
    assert!(server.writes().is_empty(), "a recording reads only");
}

/// What the store says recording `id` did not capture, once `done` holds.
async fn uncaptured_until(
    core: &Core,
    id: RecordingId,
    done: impl Fn(&Uncaptured) -> bool,
) -> Uncaptured {
    let mut last = None;
    let found = tokio::time::timeout(WAIT, async {
        loop {
            let listed = core.handle.list_recordings().await.expect("a list");
            let summary = listed.into_iter().find(|s| s.id == id).expect("listed");
            if done(&summary.uncaptured) {
                return summary.uncaptured;
            }
            last = Some(summary.uncaptured);
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await;
    found.unwrap_or_else(|_| panic!("timed out; last {last:?}"))
}

// covers UP-112: a recording made where events are forbidden says so, rather than that there were
// none, and its usage, read all the same, is not blamed.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_recording_without_events_access_says_they_could_not_be_read() {
    let server = FakeApiServer::start().await.unwrap();
    server.set_metrics(&MetricsTarget::pod("demo", A), "250m", "64Mi");
    let core = Core::start_with(&server, Some("demo"), Default::default()).await;
    let read = web_read(&core, &server).await;
    server.inject(Fault::forbidden().on(&server.gvr("events")));
    let id = core
        .handle
        .start_recording(CONTEXT, read, "demo", web())
        .await
        .expect("recording starts");

    let missing = uncaptured_until(&core, id, |u| {
        u.events.is_some() && u.usage.is_some_and(|usage| usage.read > 0)
    })
    .await;
    let events = missing.events.unwrap();
    assert_eq!(events.read, 0);
    assert_eq!(events.last_missed.map(|(why, _)| why), Some(Missed::Denied));
    assert!(events.missing_since_ms.is_some());
    assert_eq!(missing.usage.map(|usage| usage.missed), Some(0));
    assert!(server.writes().is_empty(), "a recording reads only");
}

// covers UP-111: with every automatic recording in use, one more failing workload is told as not
// recorded, with why, and can be recorded by hand.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_failing_workload_past_the_limit_is_told_and_can_be_recorded() {
    let server = FakeApiServer::start().await.unwrap();
    // With the fake cluster's own `crash-loop`, one more than may be recorded.
    for n in 0..MAX_AUTO_RECORDINGS {
        let mut pod = FakePod::new("demo", &format!("failing-{n}"), &["app"]);
        for _ in 0..4 {
            pod = pod.restarted("app");
        }
        server.add_pod(pod.waiting("app", "CrashLoopBackOff"));
    }
    let settings = flint_core::Settings {
        watched_clusters: vec![flint_core::keep_watching::WatchedCluster::new(
            CONTEXT.to_owned(),
            server.url(),
        )],
        auto_record_clusters: vec![flint_core::settings::AutoRecordCluster {
            context: CONTEXT.to_owned(),
            server: server.url(),
        }],
        ..flint_core::Settings::default()
    };
    let core = Core::start_with(&server, Some("demo"), settings).await;
    let mut auto = core.handle.auto_recordings();
    let told = tokio::time::timeout(
        Duration::from_secs(90),
        auto.wait_for(|a| a.in_use == MAX_AUTO_RECORDINGS && !a.unrecorded.is_empty()),
    )
    .await
    .expect("the workload left out is told")
    .expect("the core runs")
    .clone();
    let left_out = &told.unrecorded[0];
    assert_eq!(left_out.why, NotRecorded::AllInUse);
    assert_eq!(left_out.cluster, CONTEXT);

    let record = |definition| {
        core.handle.record_unrecorded(
            CONTEXT,
            definition,
            &left_out.namespace,
            left_out.target.clone(),
        )
    };
    let moved = record(left_out.definition.wrapping_add(1)).await;
    assert!(moved.is_err(), "another connection than it failed on");
    let id = record(left_out.definition).await.expect("it is recorded");
    let running = core.handle.running_recordings().borrow().clone();
    assert!(
        running
            .iter()
            .any(|r| r.id == id && r.target == left_out.target)
    );
    assert!(server.writes().is_empty(), "a recording reads only");
}

/// What the store says recording `id` did not capture, once `done` holds, however long it takes.
async fn uncaptured_within(
    core: &Core,
    id: RecordingId,
    done: impl Fn(&Uncaptured) -> bool,
) -> Uncaptured {
    loop {
        let listed = core.handle.list_recordings().await.expect("a list");
        let summary = listed.into_iter().find(|s| s.id == id).expect("listed");
        if done(&summary.uncaptured) {
            return summary.uncaptured;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

/// Settings of a cluster kept watching that records its trouble.
fn records_trouble(server: &FakeApiServer) -> flint_core::Settings {
    flint_core::Settings {
        watched_clusters: vec![flint_core::keep_watching::WatchedCluster::new(
            CONTEXT.to_owned(),
            server.url(),
        )],
        auto_record_clusters: vec![flint_core::settings::AutoRecordCluster {
            context: CONTEXT.to_owned(),
            server: server.url(),
        }],
        ..flint_core::Settings::default()
    }
}

// covers UP-111: a workload left out whose object can't be read is not recorded by name, which
// could follow a replacement.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_left_out_workload_that_cannot_be_read_is_not_recorded() {
    let server = FakeApiServer::start().await.unwrap();
    let failing = |name: &str| {
        let mut pod = FakePod::new("demo", name, &["app"]);
        for _ in 0..4 {
            pod = pod.restarted("app");
        }
        pod.waiting("app", "CrashLoopBackOff")
    };
    let sets = ["a", "b", "c", "d", "e"];
    for name in sets {
        server.add_pod(failing(&format!("{name}-0")).owner("StatefulSet", name));
    }
    // No such StatefulSet can be read: each automatic start goes on by name.
    server.inject(
        Fault::forbidden()
            .on(&server.gvr("statefulsets"))
            .verb(Verb::Get),
    );
    let core = Core::start_with(&server, Some("demo"), records_trouble(&server)).await;
    let mut auto = core.handle.auto_recordings();
    let is_set = |target: &RecordingTarget| matches!(target, RecordingTarget::Workload { kind, .. } if kind == "StatefulSet");
    let told = tokio::time::timeout(
        Duration::from_secs(90),
        auto.wait_for(|a| a.unrecorded.iter().any(|u| is_set(&u.target))),
    )
    .await
    .expect("a StatefulSet is left out")
    .expect("the core runs")
    .clone();
    let left_out = told.unrecorded.iter().find(|u| is_set(&u.target)).unwrap();
    let answer = core
        .handle
        .record_unrecorded(
            CONTEXT,
            left_out.definition,
            &left_out.namespace,
            left_out.target.clone(),
        )
        .await;
    assert!(answer.is_err(), "not recorded by name: {answer:?}");
    let running = core.handle.running_recordings().borrow().clone();
    assert!(running.iter().all(|r| r.target != left_out.target));
}

async fn events_read_whole(core: &Core, id: RecordingId, from_ms: i64, to_ms: i64) -> bool {
    let query = Query::ReadWhole { id, from_ms, to_ms };
    match core.handle.query_recordings(query).await {
        Ok(Answer::ReadWhole(whole)) => whole.events,
        other => panic!("not an answer: {other:?}"),
    }
}

// covers UP-112: events count as read only with the pods they belong to. While the pods can't be
// listed, a new pod's events are left out: the time is not read whole, and the pods are named.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn events_count_as_read_only_with_the_pods_they_belong_to() {
    let server = FakeApiServer::start().await.unwrap();
    let core = Core::start_with(&server, Some("demo"), Default::default()).await;
    let read = web_read(&core, &server).await;
    let id = core
        .handle
        .start_recording(CONTEXT, read, "demo", web())
        .await
        .expect("recording starts");
    server.wait_for_log_streams(2, WAIT).await.unwrap();
    uncaptured_until(&core, id, |u| u.events.is_some_and(|e| e.read > 0)).await;
    let listed = core.handle.list_recordings().await.expect("a list");
    let started = listed.iter().find(|s| s.id == id).unwrap().started_ms;
    assert!(events_read_whole(&core, id, started, started + 1_000).await);

    // The streams go on; only the check's list is refused from here on.
    server.inject(Fault::forbidden().on(&server.gvr("pods")).verb(Verb::List));
    let missing = tokio::time::timeout(
        Duration::from_secs(45),
        uncaptured_within(&core, id, |u| u.events.is_some_and(|e| e.missed > 0)),
    )
    .await
    .expect("the check that missed is told");
    let (why, at) = missing.events.and_then(|e| e.last_missed).unwrap();
    assert_eq!(why, Missed::PodsDenied);
    assert!(!events_read_whole(&core, id, started, at).await);
}

// covers UP-113: the core tells when a starred recording fills, with no list read or action; once
// unstarred, the very streams that were open record again.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_starred_recording_that_fills_is_told_and_records_again_unstarred() {
    let server = FakeApiServer::start().await.unwrap();
    let settings = flint_core::Settings {
        recordings: flint_core::settings::RecordingSettings {
            recording_mb: 10,
            ..Default::default()
        },
        ..flint_core::Settings::default()
    };
    let core = Core::start_with(&server, Some("demo"), settings).await;
    let read = web_read(&core, &server).await;
    let id = core
        .handle
        .start_recording(CONTEXT, read, "demo", web())
        .await
        .expect("recording starts");
    server.wait_for_log_streams(2, WAIT).await.unwrap();
    core.handle.star_recording(id, true).await.expect("starred");
    let mut losses = core.handle.recording_losses();
    losses.mark_unchanged();

    let log = ContainerLog::new("demo", A);
    let line = "x".repeat(40 * 1024);
    for _ in 0..30 {
        server.append_log(&log, &format!("{line}\n").repeat(10));
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    tokio::time::timeout(WAIT, losses.changed())
        .await
        .expect("the loss is told")
        .expect("the core runs");
    let full = uncaptured_until(&core, id, |u| u.full_ms.is_some()).await;
    assert!(full.dropped_rows > 0);
    let named = |full: &'static str, want: Vec<RecordingId>| {
        let mut losses = losses.clone();
        async move {
            tokio::time::timeout(WAIT, losses.wait_for(|now| *now.full == *want))
                .await
                .expect(full)
                .expect("the core runs");
        }
    };
    named("it is named as full", vec![id]).await;

    core.handle
        .star_recording(id, false)
        .await
        .expect("unstarred");
    named("it is no longer named as full", Vec::new()).await;
    let opened = server.log_requests().len();
    server.append_log(&log, "recorded again\n");
    let start = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as i64
        - 60_000;
    let again = tokio::time::timeout(WAIT, async {
        loop {
            let read = core.handle.read_recording(id, start, i64::MAX, 5_000).await;
            if texts(&read.expect("reads back")).contains(&format!("{A}/nginx recorded again")) {
                return;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await;
    assert!(again.is_ok(), "the stream records again");
    assert_eq!(server.log_requests().len(), opened, "the same stream");
}

// covers UP-111: Record on a left-out workload replaced a moment ago reads the failed logs of its
// own pods only, never those of the earlier object's pod still terminating, and says so.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_replaced_workloads_failed_logs_are_not_read_into_the_new_ones() {
    let server = FakeApiServer::start().await.unwrap();
    let failing = |name: &str, set: &str| {
        let mut pod = FakePod::new("demo", name, &["app"]).label("app", set);
        for _ in 0..4 {
            pod = pod.restarted("app");
        }
        pod.waiting("app", "CrashLoopBackOff")
            .owner("StatefulSet", set)
    };
    // Four that take every automatic recording, then the one left out.
    for set in ["a", "b", "c", "d"] {
        server.add_pod(failing(&format!("{set}-0"), set));
    }
    let own = failing("z-1", "z");
    let uid = own.as_json()["metadata"]["ownerReferences"][0]["uid"].clone();
    let mut old = failing("z-0", "z").into_json();
    old["metadata"]["ownerReferences"][0]["uid"] = serde_json::json!("the-earlier-z");
    server.add_pod(own);
    server.add_pod(FakePod::from_json(old));
    let set = serde_json::json!({
        "apiVersion": "apps/v1", "kind": "StatefulSet",
        "metadata": {"name": "z", "namespace": "demo", "uid": uid},
        "spec": {"selector": {"matchLabels": {"app": "z"}}, "serviceName": "z",
                 "template": {"metadata": {"labels": {"app": "z"}}}},
    });
    server.set_object(&server.gvr("statefulsets"), set);
    let core = Core::start_with(&server, Some("demo"), records_trouble(&server)).await;
    let z = RecordingTarget::Workload {
        kind: "StatefulSet".into(),
        name: "z".into(),
    };
    let mut auto = core.handle.auto_recordings();
    let told = tokio::time::timeout(
        Duration::from_secs(90),
        auto.wait_for(|a| a.unrecorded.iter().any(|u| u.target == z)),
    )
    .await
    .expect("z is left out")
    .expect("the core runs")
    .clone();
    let left_out = told.unrecorded.iter().find(|u| u.target == z).unwrap();
    let id = core
        .handle
        .record_unrecorded(CONTEXT, left_out.definition, "demo", z.clone())
        .await
        .expect("it is recorded");
    let contents = until(&core, &server, id, "the marker", |c| {
        c.events.iter().any(|e| e.reason == "FailedLogsMissing")
    })
    .await;
    let earlier = |pod: &str| {
        let path = format!("/pods/{pod}/log");
        let requests = server.log_requests();
        let mut of_pod = requests.iter().filter(|r| r.path.ends_with(&path));
        of_pod.any(|r| r.query.contains("previous=true"))
    };
    tokio::time::timeout(WAIT, async {
        while !earlier("z-1") {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .expect("its own pod's failed logs are read");
    assert!(!earlier("z-0"), "the earlier object's are not");
    let marker = contents.events.iter().find(|e| e.object_name == "z");
    let marker = marker.expect("the marker names the workload");
    assert!(marker.message.contains("1 more"), "{}", marker.message);
}
