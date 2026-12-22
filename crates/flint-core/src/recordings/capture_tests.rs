//! Tests for one recording's capture: streams, deduplication, and pausing on a sign-in.

use std::collections::VecDeque;
use std::sync::Mutex;
use std::task::{Context, Poll, Waker};

use k8s_openapi::api::core::v1::ObjectReference;
use k8s_openapi::apimachinery::pkg::apis::meta::v1::{ObjectMeta, Time};
use k8s_openapi::jiff::Timestamp;

use super::*;
use crate::logs::{LogBuffer, LogLine, LogState, Output, StreamStatus};
use crate::metrics::{ContainerMetrics, Cpu, Memory, Usage};
use crate::recordings::{RecordingTarget, Retention, Store};

fn identity() -> ConnectionIdentity {
    ConnectionIdentity::for_tests(7)
}

fn tag(pod: &str, container: &str) -> Arc<LineSource> {
    Arc::new(LineSource::new(pod, container))
}

fn line(source: &Arc<LineSource>, text: &str) -> LogLine {
    let mut line = LogLine::parse(&format!("2024-05-01T12:00:00Z {text}"), false);
    line.source = Some(source.clone());
    line
}

fn open_store(dir: &std::path::Path) -> (Store, RecordingId) {
    let mut store = Store::open(dir, Retention::default()).unwrap();
    store.set_enabled(&identity(), "dev", true, 0).unwrap();
    let target = RecordingTarget::Selector {
        selector: "app=web".into(),
    };
    let id = store.start(&identity(), "demo", &target, 0).unwrap();
    (store, id)
}

/// Stores `rows` and returns every stored line as `pod/container text`.
fn stored(store: &mut Store, id: RecordingId, rows: Vec<LogRow>) -> Vec<String> {
    let batch = Batch {
        lines: rows,
        ..Batch::default()
    };
    store.append(id, &identity(), batch).unwrap();
    let contents = store.contents(id, i64::MIN, i64::MAX, 1000).unwrap();
    contents
        .lines
        .into_iter()
        .map(|l| format!("{}/{} {}", l.pod, l.container, l.text))
        .collect()
}

fn has(lines: &[String], wanted: &str) -> bool {
    lines.iter().any(|l| l == wanted)
}

#[test]
fn each_pod_container_is_a_stream_of_its_own() {
    let dir = tempfile::tempdir().unwrap();
    let (mut store, id) = open_store(dir.path());
    let (a, b) = (tag("web-1", "app"), tag("web-1", "proxy"));
    let mut buffer = LogBuffer::new(1000);
    buffer.push(line(&a, "a1"));
    buffer.push(line(&b, "b1"));
    let mut streams = Streams::new(LineSource::new("", ""));
    let mut rows = Vec::new();

    streams.take(&buffer.view(), &mut rows, 0, Room::ANY);
    streams.take(&buffer.view(), &mut rows, 0, Room::ANY);

    assert_eq!(rows.len(), 2, "each line is taken once");
    assert_eq!(rows[0].at_ms, 1_714_564_800_000, "the server's timestamp");
    let lines = stored(&mut store, id, rows);
    assert_eq!(lines, ["web-1/app a1", "web-1/proxy b1"]);
}

#[test]
fn lines_dropped_before_they_were_taken_silence_every_stream() {
    let dir = tempfile::tempdir().unwrap();
    let (mut store, id) = open_store(dir.path());
    let (a, b) = (tag("web-1", "app"), tag("web-2", "app"));
    let mut buffer = LogBuffer::new(1000);
    let mut streams = Streams::new(LineSource::new("", ""));
    let mut rows = Vec::new();
    buffer.push(line(&a, "a1"));
    buffer.push(line(&b, "b1"));
    streams.take(&buffer.view(), &mut rows, 0, Room::ANY);
    for text in ["a2", "b2", "a3", "b3"] {
        let source = if text.starts_with('a') { &a } else { &b };
        buffer.push(line(source, text));
    }

    // a2 and b2 were dropped before they were taken.
    streams.take(&buffer.view().trimmed(4), &mut rows, 0, Room::ANY);

    let lines = stored(&mut store, id, rows);
    assert!(has(&lines, "web-1/app a1") && has(&lines, "web-2/app b1"));
    assert!(
        !lines.iter().any(|l| l.ends_with("a3") || l.ends_with("b3")),
        "after a loss nothing of either stream is stored: {lines:?}"
    );
}

#[test]
fn a_reconnect_that_lost_its_place_silences_only_its_stream() {
    let dir = tempfile::tempdir().unwrap();
    let (mut store, id) = open_store(dir.path());
    let (a, b) = (tag("web-1", "app"), tag("web-2", "app"));
    let mut buffer = LogBuffer::new(1000);
    buffer.push(line(&a, "a1"));
    let mut notice = LogLine::parse(RESUME_GAP_NOTICE, false);
    notice.source = Some(a.clone());
    buffer.push(notice);
    buffer.push(line(&a, "a2"));
    buffer.push(line(&b, "b1"));
    let mut streams = Streams::new(LineSource::new("", ""));
    let mut rows = Vec::new();

    streams.take(&buffer.view(), &mut rows, 0, Room::ANY);

    let lines = stored(&mut store, id, rows);
    assert!(has(&lines, "web-1/app a1"));
    assert!(!lines.iter().any(|l| l.contains("a2")), "{lines:?}");
    assert!(
        !lines.iter().any(|l| l.contains("[flint]")),
        "the notice is not a line"
    );
    assert!(has(&lines, "web-2/app b1"), "the other stream goes on");
}

#[test]
fn a_replaced_pod_is_a_new_stream() {
    let dir = tempfile::tempdir().unwrap();
    let (mut store, id) = open_store(dir.path());
    // A StatefulSet's pod recreated under its name: the feed gives its stream a new source.
    let (old, new) = (tag("db-0", "db"), tag("db-0", "db"));
    let mut buffer = LogBuffer::new(1000);
    let mut notice = LogLine::parse(RESUME_GAP_NOTICE, false);
    notice.source = Some(old.clone());
    buffer.push(notice);
    buffer.push(line(&old, "old"));
    buffer.push(line(&new, "new"));
    let mut streams = Streams::new(LineSource::new("", ""));
    let mut rows = Vec::new();

    streams.take(&buffer.view(), &mut rows, 0, Room::ANY);

    let lines = stored(&mut store, id, rows);
    assert!(has(&lines, "db-0/db new"), "{lines:?}");
    assert!(!has(&lines, "db-0/db old"));
}

#[test]
fn streams_the_feed_dropped_are_forgotten() {
    let (a, b) = (tag("web-1", "app"), tag("web-2", "app"));
    let mut buffer = LogBuffer::new(1000);
    buffer.push(line(&a, "a1"));
    buffer.push(line(&b, "b1"));
    let mut streams = Streams::new(LineSource::new("", ""));
    streams.take(&buffer.view(), &mut Vec::new(), 0, Room::ANY);
    assert_eq!(streams.runs(), 2);

    streams.retain(&pods_streaming(&[&a]));

    assert_eq!(streams.runs(), 1);
}

#[test]
fn a_bound_recording_holds_a_new_pods_lines_until_it_is_admitted() {
    let dir = tempfile::tempdir().unwrap();
    let (mut store, id) = open_store(dir.path());
    let (ours, new, gone) = (
        tag("web-1", "app"),
        tag("web-2", "app"),
        tag("job-1", "app"),
    );
    let mut streams = Streams::new(LineSource::new("", ""));
    streams.bind();
    let mut rows = Vec::new();
    streams.admit(Some(&pods_streaming(&[&ours])), &mut rows);
    let both = pods_streaming(&[&ours, &new]);
    assert!(
        streams.unadmitted(Some(&both)),
        "a pod listed since is not admitted"
    );
    let mut buffer = LogBuffer::new(1000);
    buffer.push(line(&ours, "ours"));
    buffer.push(line(&new, "first"));
    // A pod whose stream ended and went before any list named it.
    buffer.push(line(&gone, "last words"));

    streams.take(&buffer.view(), &mut rows, 0, Room::ANY);
    assert!(streams.unadmitted(None), "lines wait");
    let lines = stored(&mut store, id, std::mem::take(&mut rows));
    assert_eq!(
        lines,
        ["web-1/app ours"],
        "only the admitted pod's line so far"
    );

    // A check finds the workload unchanged: every stream seen before is admitted, and what
    // waited is stored in order, before what follows.
    streams.admit(Some(&both), &mut rows);
    assert!(!streams.unadmitted(Some(&both)));
    buffer.push(line(&new, "second"));
    streams.take(&buffer.view(), &mut rows, 0, Room::ANY);
    let lines = stored(&mut store, id, rows);
    for wanted in [
        "web-2/app first",
        "web-2/app second",
        "job-1/app last words",
    ] {
        assert!(has(&lines, wanted), "{wanted}: {lines:?}");
    }
}

#[test]
fn what_waits_to_be_admitted_stays_within_its_cap() {
    let dir = tempfile::tempdir().unwrap();
    let (mut store, id) = open_store(dir.path());
    let new = tag("web-2", "app");
    let mut streams = Streams::new(LineSource::new("", ""));
    streams.bind();
    let mut buffer = LogBuffer::new(PARKED_LINES + 10);
    for n in 0..PARKED_LINES + 5 {
        buffer.push(line(&new, &format!("l{n}")));
    }
    let mut rows = Vec::new();
    streams.take(&buffer.view(), &mut rows, 0, Room::ANY);
    assert!(rows.is_empty());

    streams.admit(None, &mut rows);
    assert_eq!(rows.len(), PARKED_LINES, "no more than the cap waits");
    let lines = stored(&mut store, id, rows);
    assert!(has(&lines, "web-2/app l0"), "the first lines are kept");
    assert!(
        !lines
            .iter()
            .any(|l| l.contains(&format!("l{PARKED_LINES}")))
    );
}

// Pods that come and go past the cap, while no check admits them, leave nothing behind once
// their streams are gone.
#[test]
fn gone_streams_past_the_cap_leave_nothing_waiting() {
    let mut streams = Streams::new(LineSource::new("", ""));
    streams.bind();
    let filler = tag("web-0", "app");
    let mut buffer = LogBuffer::new(PARKED_LINES + 200);
    for n in 0..PARKED_LINES {
        buffer.push(line(&filler, &format!("l{n}")));
    }
    let churned: Vec<_> = (1..=100).map(|n| tag(&format!("web-{n}"), "app")).collect();
    for source in &churned {
        buffer.push(line(source, "over the cap"));
    }
    let mut rows = Vec::new();
    streams.take(&buffer.view(), &mut rows, 0, Room::ANY);
    assert_eq!(streams.parked_streams(), 101);

    streams.retain(&pods_streaming(&[&filler]));
    assert_eq!(streams.parked_streams(), 1, "only what was parked stays");
}

fn pods_streaming(sources: &[&Arc<LineSource>]) -> PodSetStatus {
    PodSetStatus {
        streams: sources
            .iter()
            .map(|s| StreamStatus::new(Arc::clone(s), "u", LogState::Streaming))
            .collect(),
        ..PodSetStatus::default()
    }
}

fn event(uid: &str, kind: &str, name: &str, count: i32) -> Event {
    Event {
        metadata: ObjectMeta {
            uid: Some(uid.into()),
            ..ObjectMeta::default()
        },
        involved_object: ObjectReference {
            kind: Some(kind.into()),
            name: Some(name.into()),
            ..ObjectReference::default()
        },
        reason: Some("BackOff".into()),
        message: Some("Back-off restarting failed container".into()),
        type_: Some("Warning".into()),
        count: Some(count),
        last_timestamp: Some(Time(Timestamp::from_second(1_800_000_000).unwrap())),
        ..Event::default()
    }
}

#[test]
fn an_event_listed_again_unchanged_is_recorded_once() {
    let watched = Watched::Workload {
        kind: "Deployment".into(),
        name: "web".into(),
        uid: None,
    };
    let pods = Pods {
        names: HashSet::from(["web-1".to_owned()]),
        uids: HashSet::new(),
    };
    let mut seen = Seen::default();
    let list = [
        event("1", "Pod", "web-1", 1),
        event("2", "Deployment", "web", 1),
        event("3", "Pod", "other-1", 1),
        event("4", "Deployment", "other", 1),
    ];

    let first = seen.events(&list, &watched, &pods, true, 0);
    let again = seen.events(&list, &watched, &pods, true, 0);

    let names: Vec<_> = first.iter().map(|e| e.object_name.as_str()).collect();
    assert_eq!(
        names,
        ["web-1", "web"],
        "only the workload's and its pods' events"
    );
    assert_eq!(first[0].kind, EventKind::Warning);
    assert_eq!(first[0].at_ms, 1_800_000_000_000);
    assert!(again.is_empty());

    // The same event, counted again: a new row with the new count.
    let counted = seen.events(&[event("1", "Pod", "web-1", 2)], &watched, &pods, true, 0);
    assert_eq!(counted.len(), 1);
    assert_eq!(counted[0].count, 2);
}

fn metrics(pod: &str, second: i64, cpu_millis: u64) -> PodMetrics {
    PodMetrics {
        namespace: "demo".into(),
        name: pod.into(),
        timestamp: Some(Timestamp::from_second(second).unwrap()),
        window: None,
        containers: vec![ContainerMetrics {
            name: "app".into(),
            usage: Usage {
                cpu: Cpu::from_nanos(cpu_millis * 1_000_000),
                memory: Memory::from_bytes(64 << 20),
            },
        }],
    }
}

#[test]
fn a_sample_read_again_is_recorded_once() {
    let pods = HashSet::from(["web-1".to_owned()]);
    let mut seen = Seen::default();
    let list = [metrics("web-1", 100, 250), metrics("other-1", 100, 10)];

    let first = seen.samples(&list, &pods, 0);
    let again = seen.samples(&list, &pods, 0);
    let newer = seen.samples(&[metrics("web-1", 115, 300)], &pods, 0);

    assert_eq!(
        first,
        [SampleRow {
            at_ms: 100_000,
            pod: "web-1".into(),
            cpu_millicores: 250,
            memory_bytes: 64 << 20,
        }]
    );
    assert!(
        again.is_empty(),
        "metrics-server's sample until its next scrape"
    );
    assert_eq!(newer.len(), 1);
    assert_eq!(newer[0].cpu_millicores, 300);
}

/// A feed the test hands lines to.
#[derive(Clone, Default)]
struct FakeFeed(Arc<Mutex<(VecDeque<LogLine>, Option<Waker>)>>);

impl FakeFeed {
    fn send(&self, line: LogLine) {
        let mut state = self.0.lock().unwrap();
        state.0.push_back(line);
        if let Some(waker) = state.1.take() {
            waker.wake();
        }
    }
}

impl Feed for FakeFeed {
    fn poll(&mut self, cx: &mut Context<'_>, out: &mut Output) -> Poll<()> {
        let mut state = self.0.lock().unwrap();
        match state.0.pop_front() {
            Some(line) => {
                out.append(line);
                Poll::Ready(())
            }
            None => {
                state.1 = Some(cx.waker().clone());
                Poll::Pending
            }
        }
    }
}

/// A server that has nothing: every read answers 404.
#[allow(clippy::disallowed_methods)] // No cluster and no credentials: a stub transport.
fn empty_client() -> kube::Client {
    let service = tower::service_fn(|_: http::Request<kube::client::Body>| {
        std::future::ready(Ok::<_, std::convert::Infallible>(
            http::Response::builder()
                .status(404)
                .body(kube::client::Body::from(b"{}".to_vec()))
                .unwrap(),
        ))
    });
    kube::Client::new(service, "default")
}

/// Clients whose answer the test sets.
fn clients(answer: &Arc<Mutex<Result<(), Unavailable>>>) -> Clients {
    let answer = answer.clone();
    Arc::new(move || {
        let now = *answer.lock().unwrap();
        Box::pin(async move { now.map(|()| empty_client()) })
    })
}

async fn eventually<T>(what: &str, mut check: impl AsyncFnMut() -> Option<T>) -> T {
    for _ in 0..500 {
        if let Some(found) = check().await {
            return found;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("timed out waiting for {what}");
}

async fn contents(recorder: &Recorder, id: RecordingId) -> crate::recordings::Contents {
    recorder
        .call(move |s| s.contents(id, i64::MIN, i64::MAX, 1000))
        .await
        .unwrap()
        .unwrap()
}

fn texts(contents: &crate::recordings::Contents) -> Vec<String> {
    contents.lines.iter().map(|l| l.text.clone()).collect()
}

/// A capture of a recording in `dir`, with clients answering `answer`.
async fn capture(dir: &std::path::Path, answer: &Arc<Mutex<Result<(), Unavailable>>>) -> Capture {
    let recorder = Arc::new(
        Recorder::open(dir.to_owned(), Retention::default())
            .await
            .unwrap(),
    );
    let id = recorder
        .call(|s| {
            s.set_enabled(&identity(), "dev", true, 0)?;
            let target = RecordingTarget::Pod { name: "p".into() };
            s.start(&identity(), "demo", &target, 0)
        })
        .await
        .unwrap()
        .unwrap();
    Capture {
        id,
        identity: identity(),
        namespace: "demo".into(),
        watched: Watched::Pod("p".into()),
        recorder,
        clients: clients(answer),
        every: Duration::from_millis(20),
        max_pods: usize::MAX,
        pod_pin: PodPin::default(),
        earlier_left_out: 0,
        on_pause: Arc::new(|_| {}),
        told: Default::default(),
    }
}

// A credential that needs a sign-in pauses the recording with a gap; lines read meanwhile wait,
// and are stored once it resumes.
#[tokio::test]
async fn a_sign_in_gap_holds_lines_until_the_recording_resumes() {
    let dir = tempfile::tempdir().unwrap();
    let answer = Arc::new(Mutex::new(Ok(())));
    let mut capture = capture(dir.path(), &answer).await;
    let told = Arc::new(Mutex::new(Vec::new()));
    let telling = told.clone();
    capture.on_pause = Arc::new(move |gap| telling.lock().unwrap().push(gap.map(|gap| gap.reason)));
    let (id, recorder) = (capture.id, capture.recorder.clone());
    let feed = FakeFeed::default();
    let (stop, stopped) = tokio::sync::oneshot::channel::<()>();
    let config = SessionConfig::new(1000, 1 << 20);
    let logs = vec![Logs::new(
        Box::new(feed.clone()),
        &config,
        LineSource::new("p", "app"),
    )];
    let task = tokio::spawn(run(capture, logs, async {
        let _ = stopped.await;
        Ending::Stop
    }));
    let source = tag("p", "app");

    feed.send(line(&source, "before"));
    eventually("the first line", async || {
        texts(&contents(&recorder, id).await)
            .contains(&"before".to_owned())
            .then_some(())
    })
    .await;

    *answer.lock().unwrap() = Err(Unavailable::SignInNeeded);
    eventually("the gap", async || {
        let c = contents(&recorder, id).await;
        c.gaps.iter().any(|g| g.to_ms.is_none()).then_some(())
    })
    .await;
    feed.send(line(&source, "during"));
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(!texts(&contents(&recorder, id).await).contains(&"during".to_owned()));

    *answer.lock().unwrap() = Ok(());
    let resumed = eventually("the resume", async || {
        let c = contents(&recorder, id).await;
        texts(&c).contains(&"during".to_owned()).then_some(c)
    })
    .await;
    assert_eq!(resumed.gaps.len(), 1);
    assert_eq!(resumed.gaps[0].reason, GapReason::SignInNeeded);
    assert!(resumed.gaps[0].to_ms.is_some(), "the gap is closed");
    // Told once for the pause, however many checks found it still paused.
    assert_eq!(*told.lock().unwrap(), [Some(GapReason::SignInNeeded), None]);

    stop.send(()).unwrap();
    assert!(task.await.unwrap(), "the end is recorded");
    let info = recorder.call(move |s| s.info(id)).await.unwrap().unwrap();
    assert!(info.ended_ms.is_some(), "stopping ends the recording");
}

// A cluster found disconnected, and then to need a sign-in, says so: the pause turns into one for
// a sign-in, once, and trying to connect does not turn it back.
#[tokio::test]
async fn a_disconnected_pause_becomes_one_for_a_sign_in() {
    let dir = tempfile::tempdir().unwrap();
    let answer = Arc::new(Mutex::new(Err(Unavailable::Disconnected)));
    let mut capture = capture(dir.path(), &answer).await;
    let told = Arc::new(Mutex::new(Vec::new()));
    let telling = told.clone();
    capture.on_pause = Arc::new(move |gap| telling.lock().unwrap().push(gap.map(|gap| gap.reason)));
    let (id, recorder) = (capture.id, capture.recorder.clone());
    let (stop, stopped) = tokio::sync::oneshot::channel::<()>();
    let task = tokio::spawn(run(capture, Vec::new(), async {
        let _ = stopped.await;
        Ending::Stop
    }));
    let until = async |count: usize| {
        eventually("told", async || {
            (told.lock().unwrap().len() >= count).then_some(())
        })
        .await;
    };
    until(1).await;
    *answer.lock().unwrap() = Err(Unavailable::SignInNeeded);
    until(2).await;
    *answer.lock().unwrap() = Err(Unavailable::Disconnected);
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(
        *told.lock().unwrap(),
        [Some(GapReason::Disconnected), Some(GapReason::SignInNeeded)]
    );
    let listed = recorder.call(|s| s.recordings()).await.unwrap().unwrap();
    let paused = listed.into_iter().find(|s| s.id == id).unwrap();
    let open = paused.uncaptured.open_gap.expect("it is paused");
    assert_eq!(open.reason, GapReason::SignInNeeded);
    assert!(paused.paused);
    let gaps = contents(&recorder, id).await.gaps;
    assert_eq!(gaps.len(), 2);
    assert_eq!(gaps[0].to_ms, Some(gaps[1].from_ms), "no time between them");
    stop.send(()).unwrap();
    task.await.unwrap();
}

// A pause the store can't take, as on a full disk, is told once all the same, and so is its end:
// nothing is recorded meanwhile, whatever the file says.
#[tokio::test]
async fn a_pause_the_store_refuses_is_still_told_once() {
    let dir = tempfile::tempdir().unwrap();
    let answer = Arc::new(Mutex::new(Err(Unavailable::SignInNeeded)));
    let mut capture = capture(dir.path(), &answer).await;
    let told = Arc::new(Mutex::new(Vec::new()));
    let telling = told.clone();
    capture.on_pause = Arc::new(move |gap| telling.lock().unwrap().push(gap.map(|gap| gap.reason)));
    // The row it would mark is gone, so every pause is refused.
    let id = capture.id;
    let gone = capture.recorder.call(move |s| {
        s.stop(id, 1)?;
        s.delete(id)
    });
    gone.await.unwrap().unwrap();
    let mut gap = None;
    for _ in 0..3 {
        capture.pause(&mut gap, GapReason::SignInNeeded).await;
        assert_eq!(gap, None, "it is tried again");
    }
    capture.pause(&mut gap, GapReason::Disconnected).await;
    capture.resume(&mut gap).await;
    capture.resume(&mut gap).await;
    assert_eq!(*told.lock().unwrap(), [Some(GapReason::SignInNeeded), None]);
}

// A context that changed ends the recording: it never reads from another definition.
#[tokio::test]
async fn a_changed_context_ends_the_recording() {
    let dir = tempfile::tempdir().unwrap();
    let answer = Arc::new(Mutex::new(Err(Unavailable::Ended)));
    let capture = capture(dir.path(), &answer).await;
    let (id, recorder) = (capture.id, capture.recorder.clone());
    let config = SessionConfig::new(1000, 1 << 20);

    let logs = vec![Logs::new(
        Box::new(FakeFeed::default()),
        &config,
        LineSource::new("p", "app"),
    )];
    run(capture, logs, std::future::pending()).await;

    let info = recorder.call(move |s| s.info(id)).await.unwrap().unwrap();
    assert!(info.ended_ms.is_some());
}

// A reconnect that lost its place says so on its next line even when it held no lines back to
// show a notice for: the stream stores nothing from there on.
#[test]
fn a_lost_place_without_a_notice_silences_its_stream() {
    let dir = tempfile::tempdir().unwrap();
    let (mut store, id) = open_store(dir.path());
    let (a, b) = (tag("web-1", "app"), tag("web-2", "app"));
    let mut buffer = LogBuffer::new(1000);
    buffer.push(line(&a, "a1"));
    let mut after = line(&a, "a2");
    after.after_gap = true;
    buffer.push(after);
    buffer.push(line(&a, "a3"));
    buffer.push(line(&b, "b1"));
    let mut streams = Streams::new(LineSource::new("", ""));
    let mut rows = Vec::new();

    streams.take(&buffer.view(), &mut rows, 0, Room::ANY);

    let lines = stored(&mut store, id, rows);
    assert!(has(&lines, "web-1/app a1"));
    assert!(
        !lines.iter().any(|l| l.ends_with("a2") || l.ends_with("a3")),
        "{lines:?}"
    );
    assert!(has(&lines, "web-2/app b1"), "the other stream goes on");
}

// A pod's container recorded through its own feed is stored under its name.
#[test]
fn a_single_containers_lines_carry_its_name() {
    let dir = tempfile::tempdir().unwrap();
    let (mut store, id) = open_store(dir.path());
    let mut buffer = LogBuffer::new(1000);
    buffer.push(LogLine::parse("2024-05-01T12:00:00Z hello", false));
    let mut streams = Streams::new(LineSource::new("p", "sidecar"));
    let mut rows = Vec::new();

    streams.take(&buffer.view(), &mut rows, 0, Room::ANY);

    assert_eq!(stored(&mut store, id, rows), ["p/sidecar hello"]);
}

// A burst bigger than the writer's whole queue goes in parts it can take, in order.
#[test]
fn a_burst_is_split_into_parts_the_writer_takes() {
    let source = LogSource::new("p", "app");
    let text = "x".repeat(40 * 1024);
    let lines: Vec<LogRow> = (0..512)
        .map(|i| source.row(i, text.clone(), false))
        .collect();
    let event = event_row(&event("1", "Pod", "p", 1), "Pod", "p", 1);

    let parts = split(Batch {
        lines,
        events: vec![event],
        ..Batch::default()
    });

    assert!(parts.len() > 4, "20 MiB of lines is more than one part");
    for part in &parts {
        let bytes: usize = part.lines.iter().map(row_bytes).sum();
        assert!(bytes <= SUBMIT_BYTES);
    }
    let at: Vec<i64> = parts
        .iter()
        .flat_map(|p| p.lines.iter().map(|l| l.at_ms))
        .collect();
    assert_eq!(at, (0..512).collect::<Vec<_>>(), "every line, in order");
    assert_eq!(parts[0].events.len(), 1);
    assert!(parts[1..].iter().all(|p| p.events.is_empty()));
}

// A backlog as big as the most a paused recording holds is stored whole.
#[tokio::test]
async fn the_largest_backlog_is_stored_whole() {
    let dir = tempfile::tempdir().unwrap();
    let answer = Arc::new(Mutex::new(Ok(())));
    let capture = capture(dir.path(), &answer).await;
    let source = LogSource::new("p", "app");
    let text = "x".repeat(40 * 1024);
    let count = HELD_BYTES / row_bytes(&source.row(0, text.clone(), false));
    let source = LogSource::new("p", "app");
    let lines: Vec<LogRow> = (0..count)
        .map(|i| source.row(now_ms() + i as i64, text.clone(), false))
        .collect();

    capture.submit(Batch {
        lines,
        ..Batch::default()
    });

    capture
        .recorder
        .shutdown()
        .await
        .expect("every queued row was saved");
    let store = Store::open(dir.path(), Retention::default()).unwrap();
    let stored = store
        .contents(capture.id, i64::MIN, i64::MAX, 1000)
        .unwrap();
    assert_eq!(stored.lines.len(), count);
}

fn in_series(count: i32, second: i64) -> Event {
    let mut event = event("s", "Deployment", "web", 1);
    event.count = None;
    event.series = Some(k8s_openapi::api::core::v1::EventSeries {
        count: Some(count),
        last_observed_time: Some(k8s_openapi::apimachinery::pkg::apis::meta::v1::MicroTime(
            Timestamp::from_second(second).unwrap(),
        )),
    });
    event
}

// An event series counts and dates its occurrences in `series`: each new one is a new row.
#[test]
fn an_event_series_is_recorded_as_it_grows() {
    let watched = Watched::Workload {
        kind: "Deployment".into(),
        name: "web".into(),
        uid: None,
    };
    let mut seen = Seen::default();
    let pods = Pods::default();

    let first = seen.events(&[in_series(2, 100)], &watched, &pods, true, 0);
    let grown = seen.events(&[in_series(5, 160)], &watched, &pods, true, 0);

    assert_eq!((first[0].count, first[0].at_ms), (2, 100_000));
    assert_eq!((grown[0].count, grown[0].at_ms), (5, 160_000));
}

// A workload recorded by the uid its start was read with keeps only that object's own events: a
// replacement of the same name is another object.
#[test]
fn a_bound_workload_keeps_only_its_own_objects_events() {
    let watched = Watched::Workload {
        kind: "Deployment".into(),
        name: "web".into(),
        uid: Some("deploy-a".into()),
    };
    let of = |event_uid: &str, object_uid: Option<&str>| {
        let mut event = event(event_uid, "Deployment", "web", 1);
        event.involved_object.uid = object_uid.map(Into::into);
        event
    };
    let mut seen = Seen::default();
    let rows = seen.events(
        &[
            of("1", Some("deploy-a")),
            of("2", Some("deploy-b")),
            of("3", None),
        ],
        &watched,
        &Pods::default(),
        true,
        0,
    );
    assert_eq!(rows.len(), 1, "only the bound object's event");
}

fn pod_event(uid: &str, pod_uid: &str) -> Event {
    let mut event = event(uid, "Pod", "web-1", 1);
    event.involved_object.uid = Some(pod_uid.into());
    event
}

// A pod deleted between two checks keeps its events, by its uid; a new pod of the same name
// does not take its predecessor's.
#[test]
fn a_pods_events_follow_its_uid() {
    let watched = Watched::Selector("app=web".into());
    let mut seen = Seen::default();
    let listed = Pods {
        names: HashSet::from(["web-1".to_owned()]),
        uids: HashSet::from(["pod-a".to_owned()]),
    };
    assert!(seen.events(&[], &watched, &listed, true, 0).is_empty());

    // web-1 is gone by the next check, and an unrelated web-1 is listed instead.
    let replaced = Pods {
        names: HashSet::from(["web-1".to_owned()]),
        uids: HashSet::from(["pod-b".to_owned()]),
    };
    let rows = seen.events(
        &[pod_event("1", "pod-a"), pod_event("2", "pod-c")],
        &watched,
        &replaced,
        true,
        1_000,
    );

    assert_eq!(rows.len(), 1, "only the deleted pod's own event");
    let later = 1_000 + i64::try_from(RECENT_POD.as_millis()).unwrap() + 1;
    let forgotten = seen.events(
        &[pod_event("3", "pod-a")],
        &watched,
        &Pods::default(),
        true,
        later,
    );
    assert!(forgotten.is_empty(), "a pod gone long ago is forgotten");
}

// Taking stops at the room left, so a paused recording never holds more than its cap; the rest
// waits in the buffer.
#[test]
fn a_take_stops_at_the_room_left() {
    let a = tag("web-1", "app");
    let mut buffer = LogBuffer::new(1000);
    for text in ["one", "two", "three", "four"] {
        buffer.push(line(&a, text));
    }
    let mut streams = Streams::new(LineSource::new("", ""));
    let mut rows = Vec::new();
    let two = Room {
        lines: 2,
        bytes: usize::MAX,
    };

    assert_eq!(streams.take(&buffer.view(), &mut rows, 0, two), 2);
    let tight = Room {
        lines: usize::MAX,
        bytes: "three".len() + ROW_BYTES,
    };
    assert_eq!(streams.take(&buffer.view(), &mut rows, 0, tight), 1);
    assert_eq!(streams.take(&buffer.view(), &mut rows, 0, Room::ANY), 1);
    assert_eq!(streams.take(&buffer.view(), &mut rows, 0, Room::ANY), 0);

    let texts: Vec<_> = rows.iter().map(|r| r.text.as_str()).collect();
    assert_eq!(
        texts,
        ["one", "two", "three", "four"],
        "each once, in order"
    );
}

// Lists cut short add to what is remembered, but never past the cap.
#[test]
fn remembered_events_stay_bounded() {
    let watched = Watched::Workload {
        kind: "Deployment".into(),
        name: "web".into(),
        uid: None,
    };
    let mut seen = Seen::default();
    for round in 0..5 {
        let list: Vec<Event> = (0..LIST_PAGES * LIST_LIMIT as usize)
            .map(|i| event(&format!("{round}-{i}"), "Deployment", "web", 1))
            .collect();
        seen.events(&list, &watched, &Pods::default(), false, 0);
        assert!(seen.remembered() <= MAX_SEEN_EVENTS);
    }
}

// covers UP-111: an automatic recording keeps the events and usage of at most its pod cap, the
// pods whose logs it reads first.
#[test]
fn events_and_usage_follow_at_most_the_pod_cap() {
    let meta = |name: &str| k8s_openapi::apimachinery::pkg::apis::meta::v1::ObjectMeta {
        name: Some(name.into()),
        uid: Some(format!("uid-{name}")),
        ..Default::default()
    };
    let listed = ["a", "b", "c", "d"].map(meta);
    let streamed = std::collections::HashSet::from(["d".to_owned()]);
    let pods = super::capped(listed.clone().into_iter(), &streamed, 2);
    let mut names: Vec<_> = pods.names.into_iter().collect();
    names.sort();
    assert_eq!(names, ["a", "d"]);
    assert!(pods.uids.contains("uid-d") && !pods.uids.contains("uid-b"));
    let all = super::capped(listed.into_iter(), &streamed, usize::MAX);
    assert_eq!(all.names.len(), 4);
}

/// A feed that ends once, as `state` says, with nothing read.
struct EndingFeed(Option<LogState>);

impl Feed for EndingFeed {
    fn poll(&mut self, _: &mut Context<'_>, out: &mut Output) -> Poll<()> {
        match self.0.take() {
            Some(state) => {
                out.set_state(&state);
                Poll::Ready(())
            }
            None => Poll::Pending,
        }
    }
}

// covers UP-111: a failed instance whose log can't be read (gone with its pod, or its pod
// replaced under the same name) leaves a marker on the timeline; one read whole leaves none.
#[tokio::test]
async fn a_failed_instance_not_read_is_marked_on_the_timeline() {
    let dir = tempfile::tempdir().unwrap();
    let answer = Arc::new(Mutex::new(Ok(())));
    let capture = capture(dir.path(), &answer).await;
    let (id, recorder) = (capture.id, capture.recorder.clone());
    let config = SessionConfig::new(1000, 1 << 20);
    let earlier = |state: LogState, pod: &str| {
        Logs::earlier(
            Box::new(EndingFeed(Some(state))),
            &config,
            (pod.to_owned(), "app".to_owned()),
        )
    };
    let gone = LogState::Ended {
        error: Some("the previous instance's logs are not available: not found".into()),
        hop: Default::default(),
        pod_deleted: false,
    };
    let refused = LogState::Ended {
        error: Some(
            "Forbidden: pods \"api-3\" is forbidden: User \"jane\" cannot get resource \"pods/log\" \
             in API group \"\" in the namespace \"demo\""
                .into(),
        ),
        hop: Default::default(),
        pod_deleted: false,
    };
    let read_whole = LogState::Ended {
        error: None,
        hop: Default::default(),
        pod_deleted: false,
    };
    let replaced = LogState::PodReplaced {
        pod: "api-1".into(),
    };
    let logs = vec![
        Logs::new(
            Box::new(FakeFeed::default()),
            &config,
            LineSource::new("p", "app"),
        ),
        earlier(gone, "api-0"),
        earlier(read_whole, "api-2"),
        earlier(replaced, "api-1"),
        earlier(refused, "api-3"),
    ];
    let (stop, stopped) = tokio::sync::oneshot::channel::<()>();
    let task = tokio::spawn(run(capture, logs, async {
        let _ = stopped.await;
        Ending::Stop
    }));
    let marked = eventually("the markers", async || {
        let c = contents(&recorder, id).await;
        let mut pods: Vec<String> = c
            .events
            .iter()
            .filter(|e| e.reason == EARLIER_LOGS_MISSING)
            .map(|e| e.object_name.clone())
            .collect();
        pods.sort();
        (pods.len() >= 3).then_some((pods, c))
    })
    .await;
    assert_eq!(
        marked.0,
        ["api-0", "api-1", "api-3"],
        "the one read whole is not marked"
    );
    // A recording stores no names from a refusal: it keeps the shorter text.
    let events = &marked.1.events;
    let refused = events.iter().find(|e| e.object_name == "api-3").unwrap();
    assert!(
        refused
            .message
            .contains("User \"…\" cannot get resource \"…\""),
        "{}",
        refused.message
    );
    assert!(!refused.message.contains("jane"), "{}", refused.message);
    let message = &marked.1.events[0].message;
    assert!(message.contains("container app"), "{message}");
    stop.send(()).unwrap();
    task.await.unwrap();
}

// A stop stores what the feed had read, not only what was taken from it before the stop.
#[tokio::test]
async fn a_stop_stores_the_lines_already_read() {
    let dir = tempfile::tempdir().unwrap();
    let answer = Arc::new(Mutex::new(Ok(())));
    let capture = capture(dir.path(), &answer).await;
    let (id, recorder) = (capture.id, capture.recorder.clone());
    let feed = FakeFeed::default();
    let source = tag("p", "app");
    for text in ["one", "two", "three"] {
        feed.send(line(&source, text));
    }
    let config = SessionConfig::new(1000, 1 << 20);
    let logs = vec![Logs::new(
        Box::new(feed),
        &config,
        LineSource::new("p", "app"),
    )];

    // Stopped before the loop ever took a line.
    assert!(run(capture, logs, async { Ending::Stop }).await);

    let stored = contents(&recorder, id).await;
    assert_eq!(texts(&stored), ["one", "two", "three"]);
}

fn named_pod_event(uid: &str, pod: &str, pod_uid: &str) -> Event {
    let mut event = event(uid, "Pod", pod, 1);
    event.involved_object.uid = Some(pod_uid.into());
    event.message = Some(format!("event {uid}"));
    event
}

// Events and samples count as recorded only once the store has them: a refused write is read
// again and stored by the next check.
#[tokio::test]
async fn events_and_samples_are_remembered_only_once_stored() {
    let dir = tempfile::tempdir().unwrap();
    let answer = Arc::new(Mutex::new(Ok(())));
    let capture = capture(dir.path(), &answer).await;
    let (id, recorder) = (capture.id, capture.recorder.clone());
    let pods = Pods {
        names: HashSet::from(["p".to_owned()]),
        uids: HashSet::new(),
    };
    let check = |seen: &Seen| {
        let mut next = seen.clone();
        let batch = Batch {
            events: next.events(
                &[event("1", "Pod", "p", 1)],
                &capture.watched,
                &pods,
                true,
                0,
            ),
            samples: next.samples(&[metrics("p", 100, 250)], &pods.names, 0),
            ..Batch::default()
        };
        (batch, next)
    };
    let mut seen = Seen::default();

    // The store refuses the write: the recording is paused.
    recorder
        .call(move |s| s.pause(id, GapReason::Disconnected, 1))
        .await
        .unwrap()
        .unwrap();
    let (batch, next) = check(&seen);
    assert_eq!(batch.rows(), 2);
    assert!(
        !capture
            .record(batch, CheckReads::default(), &mut seen, next, &mut None)
            .await
    );

    // The next check finds the same rows, and stores them.
    recorder
        .call(move |s| s.resume(id, 2))
        .await
        .unwrap()
        .unwrap();
    let (batch, next) = check(&seen);
    assert_eq!(batch.rows(), 2, "read again after the refused write");
    assert!(
        capture
            .record(batch, CheckReads::default(), &mut seen, next, &mut None)
            .await
    );
    assert_eq!(check(&seen).0.rows(), 0, "recorded once");

    let stored = contents(&recorder, id).await;
    assert_eq!((stored.events.len(), stored.samples.len()), (1, 1));
}

// A single-pod recording is bound to its pod's uid: a new pod created under the same name adds
// neither its events nor its usage, while the recorded pod's own late events still count.
#[test]
fn a_single_pod_recording_is_bound_to_its_uid() {
    let watched = Watched::Pod("db-0".into());
    let pin = PodPin::default();
    let bound = |pin: &PodPin| pin.get().cloned().flatten();
    let mut seen = Seen::default();

    let first = single_pod("db-0", &pin, Some(Some("uid-a".into())));
    assert_eq!(bound(&pin).as_deref(), Some("uid-a"));
    let events = seen.events(
        &[named_pod_event("1", "db-0", "uid-a")],
        &watched,
        &first,
        true,
        0,
    );
    assert_eq!(events.len(), 1);
    assert_eq!(
        seen.samples(&[metrics("db-0", 100, 250)], &first.names, 0)
            .len(),
        1
    );

    // Deleted, and created again under the same name.
    let replaced = single_pod("db-0", &pin, Some(Some("uid-b".into())));
    assert_eq!(bound(&pin).as_deref(), Some("uid-a"), "the binding stays");
    let events = seen.events(
        &[
            named_pod_event("2", "db-0", "uid-b"),
            named_pod_event("3", "db-0", "uid-a"),
        ],
        &watched,
        &replaced,
        true,
        1_000,
    );
    let messages: Vec<_> = events.iter().map(|e| e.message.as_str()).collect();
    assert_eq!(messages, ["event 3"], "only the recorded pod's own event");
    assert!(
        seen.samples(&[metrics("db-0", 115, 300)], &replaced.names, 1_000)
            .is_empty(),
        "the new pod's usage is not the recording's"
    );

    // Gone with no successor: nothing by name either.
    let gone = single_pod("db-0", &pin, Some(None));
    assert!(gone.names.is_empty());
    assert_eq!(gone.uids, HashSet::from(["uid-a".to_owned()]));
}

// Before the pod was ever found, its events count by name.
#[test]
fn a_single_pod_not_found_yet_counts_by_name() {
    let pin = PodPin::default();
    let pods = single_pod("db-0", &pin, Some(None));
    assert!(pin.get().is_none());
    assert_eq!(pods.names, HashSet::from(["db-0".to_owned()]));
    let unread = single_pod("db-0", &pin, None);
    assert_eq!(unread.names, pods.names);
}

// Once bound, a pod that could not be read is not the recording's until its uid is seen again:
// the pod under the name may be a replacement, and its usage must not be recorded.
#[test]
fn an_unread_bound_pod_is_not_the_recordings_until_seen_again() {
    let pin = PodPin::default();
    single_pod("db-0", &pin, Some(Some("uid-a".into())));
    let unread = single_pod("db-0", &pin, None);
    assert!(unread.names.is_empty(), "no usage by name");
    assert_eq!(unread.uids, HashSet::from(["uid-a".to_owned()]));
    let mut seen = Seen::default();
    assert!(
        seen.samples(&[metrics("db-0", 100, 250)], &unread.names, 0)
            .is_empty()
    );
    let again = single_pod("db-0", &pin, Some(Some("uid-a".into())));
    assert_eq!(again.names, HashSet::from(["db-0".to_owned()]));
}

// The pod's log feed found the pod first: the events and usage follow that uid, not the pod the
// first check finds under the same name.
#[test]
fn the_uid_a_log_feed_pinned_binds_the_events_and_usage() {
    let pin = PodPin::default();
    pin.set(Some("uid-feed".into())).unwrap();
    let pods = single_pod("db-0", &pin, Some(Some("uid-new".into())));
    assert!(pods.names.is_empty());
    assert_eq!(pods.uids, HashSet::from(["uid-feed".to_owned()]));
}

// A check's events and samples are stored in one transaction: when a part fails, nothing of the
// check is stored, so reading it again stores each row once.
#[tokio::test]
async fn a_check_is_stored_whole_or_not_at_all() {
    let dir = tempfile::tempdir().unwrap();
    let answer = Arc::new(Mutex::new(Ok(())));
    let capture = capture(dir.path(), &answer).await;
    let (id, recorder) = (capture.id, capture.recorder.clone());
    let pods = Pods {
        names: HashSet::from(["p".to_owned()]),
        uids: HashSet::new(),
    };
    let check = |seen: &Seen| {
        let mut next = seen.clone();
        let batch = Batch {
            events: next.events(
                &[event("1", "Pod", "p", 1)],
                &capture.watched,
                &pods,
                true,
                0,
            ),
            samples: next.samples(&[metrics("p", 100, 250)], &pods.names, 0),
            ..Batch::default()
        };
        (batch, next)
    };
    let mut seen = Seen::default();

    // The samples' insert fails after the events' went in.
    recorder
        .call(|s| {
            s.connection().execute_batch(
                "CREATE TEMP TRIGGER no_samples BEFORE INSERT ON metric_samples
                 BEGIN SELECT RAISE(ABORT, 'refused'); END;",
            )
        })
        .await
        .unwrap()
        .unwrap();
    let (batch, next) = check(&seen);
    assert!(
        !capture
            .record(batch, CheckReads::default(), &mut seen, next, &mut None)
            .await
    );
    assert!(
        contents(&recorder, id).await.events.is_empty(),
        "nothing of it"
    );

    recorder
        .call(|s| s.connection().execute_batch("DROP TRIGGER no_samples"))
        .await
        .unwrap()
        .unwrap();
    let (batch, next) = check(&seen);
    assert!(
        capture
            .record(batch, CheckReads::default(), &mut seen, next, &mut None)
            .await
    );
    let stored = contents(&recorder, id).await;
    assert_eq!((stored.events.len(), stored.samples.len()), (1, 1));
}

/// One new event for `capture`'s pod, with what remembers it.
fn one_event(seen: &Seen, watched: &Watched) -> (Batch, Seen) {
    let pods = Pods {
        names: HashSet::from(["p".to_owned()]),
        uids: HashSet::new(),
    };
    let mut next = seen.clone();
    let list = [event("1", "Pod", "p", 1)];
    let batch = Batch {
        events: next.events(&list, watched, &pods, true, 0),
        ..Batch::default()
    };
    (batch, next)
}

// A writer busy with what was queued before does not hold a check back for long. Its write stays
// queued: the next check first asks what became of it, so the rows are stored, and once.
#[tokio::test]
async fn a_busy_writer_bounds_a_checks_wait_and_its_rows_are_stored_once() {
    let dir = tempfile::tempdir().unwrap();
    let answer = Arc::new(Mutex::new(Ok(())));
    let capture = capture(dir.path(), &answer).await;
    let (id, recorder) = (capture.id, capture.recorder.clone());
    let (release, wait) = std::sync::mpsc::channel::<()>();
    let blocked = recorder.call(move |_| {
        let _ = wait.recv();
    });
    let (mut seen, mut late) = (Seen::default(), None);

    let (batch, next) = one_event(&seen, &capture.watched);
    let reads = CheckReads::default();
    let record = capture.record(batch, reads, &mut seen, next, &mut late);
    let stored = tokio::time::timeout(WRITE_WAIT * 3, record).await;
    assert_eq!(stored, Ok(false), "the wait is bounded");
    assert!(!settle(&mut late, &mut seen), "the store has not said yet");
    assert_eq!(seen.remembered(), 0);

    drop(release);
    blocked.await.unwrap();
    eventually("the write", async || {
        settle(&mut late, &mut seen).then_some(())
    })
    .await;
    assert_eq!(seen.remembered(), 1);
    let (batch, _) = one_event(&seen, &capture.watched);
    assert_eq!(batch.rows(), 0, "stored already");
    assert_eq!(contents(&recorder, id).await.events.len(), 1);
}

// A late write the store refused is read again, and stored by a later check.
#[tokio::test]
async fn a_late_write_that_failed_is_read_again() {
    let dir = tempfile::tempdir().unwrap();
    let answer = Arc::new(Mutex::new(Ok(())));
    let capture = capture(dir.path(), &answer).await;
    let id = capture.id;
    let (release, wait) = std::sync::mpsc::channel::<()>();
    let blocked = capture.recorder.call(move |s| {
        let _ = wait.recv();
        s.pause(id, GapReason::Disconnected, 1)
    });
    let (mut seen, mut late) = (Seen::default(), None);
    let (batch, next) = one_event(&seen, &capture.watched);
    let reads = CheckReads::default();
    assert!(
        !capture
            .record(batch, reads, &mut seen, next, &mut late)
            .await
    );
    drop(release);
    blocked.await.unwrap().unwrap();
    eventually("the refusal", async || {
        settle(&mut late, &mut seen).then_some(())
    })
    .await;
    let (batch, _) = one_event(&seen, &capture.watched);
    assert_eq!(batch.rows(), 1, "not remembered as recorded");
}

// Lines dropped while they waited count on the recording, not only on their stream's marker.
#[test]
fn lines_lost_before_they_are_rows_are_counted() {
    let a = tag("web-1", "app");
    let mut buffer = LogBuffer::new(1000);
    let mut streams = Streams::new(LineSource::new("", ""));
    let mut rows = Vec::new();
    for text in ["a1", "a2", "a3"] {
        buffer.push(line(&a, text));
    }
    // Only the newest is left of three.
    streams.take(&buffer.view().trimmed(2), &mut rows, 0, Room::ANY);
    assert_eq!(streams.take_lost(), 2);
    assert_eq!(streams.take_lost(), 0, "counted once");

    let new = tag("web-2", "app");
    let mut streams = Streams::new(LineSource::new("", ""));
    streams.bind();
    let mut buffer = LogBuffer::new(PARKED_LINES + 10);
    for n in 0..PARKED_LINES + 3 {
        buffer.push(line(&new, &format!("l{n}")));
    }
    streams.take(&buffer.view(), &mut rows, 0, Room::ANY);
    assert_eq!(streams.take_lost(), 3);
}

/// A server that has the pod `p` and answers `status` to every list of events and of usage.
#[allow(clippy::disallowed_methods)] // No cluster and no credentials: a stub transport.
fn refusing_client(status: u16) -> kube::Client {
    let service = tower::service_fn(move |request: http::Request<kube::client::Body>| {
        let path = request.uri().path().to_owned();
        let (status, body) = if path.ends_with("/pods/p") {
            let pod = r#"{"apiVersion":"meta.k8s.io/v1","kind":"PartialObjectMetadata",
                          "metadata":{"name":"p","namespace":"demo","uid":"u"}}"#;
            (200, pod.to_owned())
        } else {
            let reason = if status == 403 {
                "Forbidden"
            } else {
                "InternalError"
            };
            let body = format!(
                r#"{{"apiVersion":"v1","kind":"Status","status":"Failure","message":"no",
                     "reason":"{reason}","code":{status}}}"#
            );
            (status, body)
        };
        std::future::ready(Ok::<_, std::convert::Infallible>(
            http::Response::builder()
                .status(status)
                .body(kube::client::Body::from(body.into_bytes()))
                .unwrap(),
        ))
    });
    kube::Client::new(service, "default")
}

async fn read_one(capture: &Capture, seen: &mut Seen) -> (Batch, CheckReads) {
    match capture.sample(Known::default(), seen).await {
        Ok(Sampled::Read(batch, reads)) => (batch, reads),
        Ok(Sampled::Skipped(why)) => panic!("skipped: {why:?}"),
        Err(why) => panic!("no client: {why:?}"),
    }
}

// Events and usage the cluster refuses, or fails to answer, are told as that, each on its track.
#[tokio::test]
async fn a_check_says_why_events_and_usage_were_not_read() {
    for (status, why) in [(403, Missed::Denied), (500, Missed::Failed)] {
        let dir = tempfile::tempdir().unwrap();
        let answer = Arc::new(Mutex::new(Ok(())));
        let mut capture = capture(dir.path(), &answer).await;
        capture.clients =
            Arc::new(move || Box::pin(std::future::ready(Ok(refusing_client(status)))));
        let (batch, reads) = read_one(&capture, &mut Seen::starting(now_ms())).await;
        assert_eq!(batch.rows(), 0);
        assert_eq!(reads.events, Some(Err(why)), "{status}");
        assert_eq!(reads.usage, Some(Err(why)), "{status}");
        assert_eq!((reads.events_since, reads.usage_since), (None, None));
    }
}

/// How a stubbed server answers a list of pods, of events and of usage: after a delay in
/// seconds, with a status.
#[derive(Clone, Copy)]
struct Answers {
    pods: (u64, u16),
    events: (u64, u16),
    usage: (u64, u16),
}

/// A server with the pods `web-0` to `web-11` and one event, of `web-0`.
#[allow(clippy::disallowed_methods)] // No cluster and no credentials: a stub transport.
fn answering(answers: Answers) -> Clients {
    let service = tower::service_fn(move |request: http::Request<kube::client::Body>| {
        let path = request.uri().path().to_owned();
        let pods = (0..12).map(|n| {
            serde_json::json!({"metadata": {"name": format!("web-{n}"), "uid": format!("u{n}")}})
        });
        let event = serde_json::json!({
            "metadata": {"name": "e", "namespace": "demo", "uid": "e"},
            "involvedObject": {"kind": "Pod", "name": "web-0", "uid": "u0"},
            "reason": "BackOff", "message": "m", "type": "Warning", "count": 1,
        });
        let ((wait, status), kind, items) = if path.starts_with("/apis/metrics.k8s.io") {
            (answers.usage, "PodMetricsList", Vec::new())
        } else if path.ends_with("/events") {
            (answers.events, "EventList", vec![event])
        } else {
            (answers.pods, "PartialObjectMetadataList", pods.collect())
        };
        let body = if status == 200 {
            serde_json::json!({"apiVersion": "v1", "kind": kind, "metadata": {}, "items": items})
        } else {
            serde_json::json!({
                "apiVersion": "v1", "kind": "Status", "status": "Failure", "message": "no",
                "reason": "Forbidden", "code": status,
            })
        };
        async move {
            tokio::time::sleep(Duration::from_secs(wait)).await;
            Ok::<_, std::convert::Infallible>(
                http::Response::builder()
                    .status(status)
                    .body(kube::client::Body::from(body.to_string().into_bytes()))
                    .unwrap(),
            )
        }
    });
    let client = kube::Client::new(service, "default");
    Arc::new(move || Box::pin(std::future::ready(Ok(client.clone()))))
}

async fn following_web(dir: &std::path::Path, answers: Answers) -> Capture {
    let answer = Arc::new(Mutex::new(Ok(())));
    Capture {
        clients: answering(answers),
        watched: Watched::Selector("app=web".into()),
        ..capture(dir, &answer).await
    }
}

// A refused pod list leaves out a new pod's events though the events were read: they were not
// read whole, and what failed is the pods, not the events.
#[tokio::test]
async fn a_refused_pod_list_is_told_as_that() {
    let dir = tempfile::tempdir().unwrap();
    let refused = Answers {
        pods: (0, 403),
        events: (0, 200),
        usage: (0, 200),
    };
    let capture = following_web(dir.path(), refused).await;
    let mut seen = Seen::starting(now_ms());
    // Another pod is known from before.
    let before = Pods {
        names: HashSet::new(),
        uids: HashSet::from(["old".to_owned()]),
    };
    seen.events(&[], &capture.watched, &before, true, now_ms());
    let (batch, reads) = read_one(&capture, &mut seen).await;
    assert!(batch.events.is_empty(), "the new pod's event is left out");
    assert_eq!(reads.events, Some(Err(Missed::PodsDenied)));
    assert_eq!(reads.usage, Some(Err(Missed::PodsDenied)));
    assert_eq!(reads.events_since, None);
}

// Slow pods and a metrics API that hangs do not cost the check its events.
#[tokio::test]
async fn a_slow_read_never_costs_the_check_the_others() {
    let dir = tempfile::tempdir().unwrap();
    let slow = Answers {
        pods: (3, 200),
        events: (1, 200),
        usage: (3600, 200),
    };
    let capture = following_web(dir.path(), slow).await;
    tokio::time::pause();
    let started = tokio::time::Instant::now();
    let (batch, reads) = read_one(&capture, &mut Seen::starting(now_ms())).await;
    assert!(started.elapsed() <= READ_TIMEOUT);
    assert_eq!(batch.events.len(), 1);
    assert_eq!(reads.events, Some(Ok(())));
    assert!(matches!(reads.events_since, Some(Since::Start(_))));
    assert_eq!(reads.usage, Some(Err(Missed::Failed)));
}

/// A server with the pod `p`, read only while `readable`, and one scrape of its usage.
#[allow(clippy::disallowed_methods)] // No cluster and no credentials: a stub transport.
fn one_scrape(readable: Arc<std::sync::atomic::AtomicBool>) -> Clients {
    let service = tower::service_fn(move |request: http::Request<kube::client::Body>| {
        let path = request.uri().path().to_owned();
        let readable = readable.load(std::sync::atomic::Ordering::SeqCst);
        let (status, body) = if path.starts_with("/apis/metrics.k8s.io") {
            let usage = serde_json::json!({"cpu": "250m", "memory": "64Mi"});
            let item = serde_json::json!({
                "metadata": {"name": "p", "namespace": "demo"},
                "timestamp": "2026-12-22T10:00:00Z", "window": "15s",
                "containers": [{"name": "app", "usage": usage}],
            });
            (200, serde_json::json!({"items": [item]}))
        } else if path.ends_with("/events") {
            (200, serde_json::json!({"metadata": {}, "items": []}))
        } else if readable {
            let meta = serde_json::json!({"name": "p", "namespace": "demo", "uid": "u"});
            (200, serde_json::json!({"metadata": meta}))
        } else {
            let status = serde_json::json!({
                "apiVersion": "v1", "kind": "Status", "status": "Failure", "message": "no",
                "reason": "InternalError", "code": 500,
            });
            (500, status)
        };
        std::future::ready(Ok::<_, std::convert::Infallible>(
            http::Response::builder()
                .status(status)
                .body(kube::client::Body::from(body.to_string().into_bytes()))
                .unwrap(),
        ))
    });
    let client = kube::Client::new(service, "default");
    Arc::new(move || Box::pin(std::future::ready(Ok(client.clone()))))
}

// A check that could not read the recorded pod does not forget its last sample: the same scrape,
// listed again once the pod is read, is not stored twice.
#[tokio::test]
async fn a_scrape_seen_before_a_failed_pod_read_is_not_stored_again() {
    let dir = tempfile::tempdir().unwrap();
    let answer = Arc::new(Mutex::new(Ok(())));
    let readable = Arc::new(std::sync::atomic::AtomicBool::new(true));
    let mut capture = capture(dir.path(), &answer).await;
    capture.clients = one_scrape(readable.clone());
    let mut seen = Seen::starting(now_ms());
    let (first, _) = read_one(&capture, &mut seen).await;
    assert_eq!(first.samples.len(), 1);

    readable.store(false, std::sync::atomic::Ordering::SeqCst);
    let (unread, reads) = read_one(&capture, &mut seen).await;
    assert!(unread.samples.is_empty());
    assert_eq!(reads.usage, Some(Err(Missed::PodsFailed)));

    readable.store(true, std::sync::atomic::Ordering::SeqCst);
    let (again, reads) = read_one(&capture, &mut seen).await;
    assert_eq!(reads.usage, Some(Ok(())));
    assert!(again.samples.is_empty(), "the same scrape");
}

// A run of checks that read a track covers the time between them. A miss, a skipped check, pods
// left out or a long sleep start it anew.
#[test]
fn a_run_of_checks_covers_the_time_between_them() {
    let ok = Some(Ok(()));
    let mut to = Some(Since::Start(0));
    assert_eq!(covered(&mut to, ok, true, 10), Some(Since::Start(0)));
    assert_eq!(covered(&mut to, None, true, 20), None, "pods not known yet");
    assert_eq!(covered(&mut to, ok, true, 15_000), Some(Since::At(10)));
    let late = 15_000 + SPAN_STEP_MS + 1;
    assert_eq!(covered(&mut to, ok, true, late), Some(Since::At(late)));
    let missed = Some(Err(Missed::Failed));
    assert_eq!(covered(&mut to, missed, true, late + 1), None);
    assert_eq!(
        covered(&mut to, ok, true, late + 2),
        Some(Since::At(late + 2))
    );
    assert_eq!(covered(&mut to, ok, false, late + 3), None, "pods left out");
    assert_eq!(to, None);
}

// What the writer's queue had no room for is told with the next call, not lost.
#[tokio::test]
async fn what_a_full_queue_refused_is_told_later() {
    let dir = tempfile::tempdir().unwrap();
    let answer = Arc::new(Mutex::new(Ok(())));
    let capture = capture(dir.path(), &answer).await;
    let (id, recorder) = (capture.id, capture.recorder.clone());
    let (release, wait) = std::sync::mpsc::channel::<()>();
    let (entered, running) = tokio::sync::oneshot::channel();
    drop(recorder.call(move |_| {
        let _ = entered.send(());
        let _ = wait.recv();
    }));
    running.await.unwrap();
    // Calls until none more is taken.
    let mut full = false;
    for _ in 0..10_000 {
        if let Some(Err(RecorderError::Busy)) = recorder.call(|_| ()).now_or_never() {
            full = true;
            break;
        }
    }
    assert!(full);
    let mut owed = Owed {
        lost: 7,
        missed: vec![CheckReads::missed(5, Missed::Failed)],
    };
    capture.pay(&mut owed);
    assert_eq!(owed.lost, 7, "still owed");
    owed.lost += 1;

    drop(release);
    // Room again, once the writer has taken what waited.
    eventually("room in the queue", async || {
        recorder.call(|_| ()).await.ok()
    })
    .await;
    capture.pay(&mut owed);
    assert!(owed.is_empty());
    let listed = recorder.call(|s| s.recordings()).await.unwrap().unwrap();
    let missing = listed.into_iter().find(|s| s.id == id).unwrap().uncaptured;
    assert_eq!(missing.dropped_rows, 8);
    assert_eq!(missing.events.map(|e| e.missed), Some(1));
}

// Failed instances past the most one recording reads are told on the timeline.
#[tokio::test]
async fn failed_instances_left_out_are_marked() {
    let dir = tempfile::tempdir().unwrap();
    let answer = Arc::new(Mutex::new(Ok(())));
    let mut capture = capture(dir.path(), &answer).await;
    capture.earlier_left_out = 3;
    let (id, recorder) = (capture.id, capture.recorder.clone());
    assert!(run(capture, Vec::new(), async { Ending::Stop }).await);
    let events = contents(&recorder, id).await.events;
    assert_eq!(events.len(), 1);
    assert_eq!(events[0].reason, EARLIER_LOGS_MISSING);
    assert!(
        events[0].message.contains("3 more"),
        "{}",
        events[0].message
    );
}

// covers UP-111: a check of a workload with more pods than its limit says how many it left out,
// and never that their events were read.
#[tokio::test]
async fn a_check_counts_the_pods_past_the_limit() {
    let dir = tempfile::tempdir().unwrap();
    let fine = Answers {
        pods: (0, 200),
        events: (0, 200),
        usage: (0, 200),
    };
    let mut capture = following_web(dir.path(), fine).await;
    capture.max_pods = 10;
    let (_, reads) = read_one(&capture, &mut Seen::starting(now_ms())).await;
    assert_eq!(reads.pods_left_out, Some(2));
    assert_eq!(reads.events, Some(Ok(())));
    assert_eq!(reads.events_since, None);
}
