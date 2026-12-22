//! Recordings (ADR-0018) in the app: Record and Stop Recording on a workload or pod, from its
//! row's menu, the detail pane, the palette and a Home problem row (UP-110), and Stop, Star and
//! Delete and replay on the Recordings screen (UP-112). Recording reads only from the fake API.

use anyhow::{Context as _, Result};
use flint_e2e::app::{App, AppOptions};
use flint_e2e::backend::TestCluster;
use flint_e2e::fake_api::{ContainerLog, FakePod, Fault, Options};
use serde_json::{Value, json};

use crate::support::*;

/// Shows the row `name` of the open list in the detail pane, once fetched.
fn show(app: &App, name: &str) -> Result<()> {
    app.wait_for("/list/rows", Any(json!({ "name": name })))?;
    app.select_row(Some("demo"), name)?;
    app.wait_for("/detail/name", Equals(name.into()))?;
    app.wait_for("/detail/fetch", Equals("loaded".into()))?;
    Ok(())
}

/// The id of the list's row `name`.
fn row_id(app: &App, name: &str) -> Result<String> {
    let state = app.state()?;
    state["list"]["rows"]
        .as_array()
        .and_then(|rows| rows.iter().find(|r| r["name"] == name))
        .and_then(|r| r["id"].as_str())
        .map(str::to_owned)
        .with_context(|| format!("no row {name}"))
}

/// Opens the Recordings screen and waits until it lists `target` on the cluster.
fn listed(app: &App, target: &str, more: Value) -> Result<Value> {
    app.dispatch("recordings::ShowRecordings", Value::Null)?;
    let mut entry = json!({ "target": target });
    if let (Some(entry), Some(more)) = (entry.as_object_mut(), more.as_object()) {
        entry.extend(more.clone());
    }
    Ok(app.wait_for("/main/listed", Any(entry))?)
}

/// The id of the recording of `target` the screen lists.
fn recording_id(state: &Value, target: &str) -> Result<i64> {
    state["main"]["listed"]
        .as_array()
        .and_then(|listed| listed.iter().find(|r| r["target"] == target))
        .and_then(|r| r["id"].as_i64())
        .with_context(|| format!("no recording of {target}"))
}

// covers UP-110, UP-112: Record on a Deployment row's menu starts a recording, which the menu
// then offers to stop; Stop Recording ends it, and the Recordings screen lists it ended. There,
// Star keeps it and Delete removes it after asking.
#[test]
#[ignore = "app e2e: needs a GUI session (see docs/TESTING.md)"]
fn up_110_record_a_workload_from_its_row_menu() -> Result<()> {
    let cluster = TestCluster::fake(Options::default())?;
    let app = App::launch(AppOptions::new(&cluster.kubeconfig))?;
    connect(&app, &cluster.context)?;
    app.dispatch("workspace::SetNamespaces", json!({"namespaces": ["demo"]}))?;
    open_live(&app, "deployments.apps", 1)?;
    show(&app, "web")?;
    app.wait_for("/detail/record", Equals("record".into()))?;

    app.right_click(&row_id(&app, "web")?)?;
    choose_menu_entry(&app, "Record")?;
    app.wait_for(
        "/banners",
        Any(json!({"id": "recording-note", "text": "Recording Deployment web in demo"})),
    )?;
    app.wait_for("/detail/record", Equals("stop".into()))?;
    app.screenshot("up110-recording")?;

    app.right_click(&row_id(&app, "web")?)?;
    choose_menu_entry(&app, "Stop Recording")?;
    app.wait_for("/detail/record", Equals("record".into()))?;

    let state = listed(
        &app,
        "Deployment web",
        json!({"context": cluster.context, "namespace": "demo", "running": false}),
    )?;
    let id = recording_id(&state, "Deployment web")?;
    app.dispatch("recordings::OpenRecording", json!({ "id": id }))?;
    app.wait_for("/main/selected", Equals(id.into()))?;
    app.dispatch("recordings::StarSelectedRecording", Value::Null)?;
    app.wait_for("/main/listed", Any(json!({"id": id, "starred": true})))?;
    app.screenshot("up112-recording-starred")?;

    app.click(&format!("recording-delete-{id}"))?;
    app.wait_for("/dialog/title", Exists(true))?;
    app.dispatch("ui::Confirm", Value::Null)?;
    app.wait_for("/main/listed", Equals(json!([])))?;
    app.wait_for("/main/recording", Equals(Value::Null))?;
    app.quit()?;
    Ok(())
}

// covers UP-110: the detail pane's Record, and Record Selected Object in the palette, record
// a pod; the pane then offers Stop Recording, which ends it.
#[test]
#[ignore = "app e2e: needs a GUI session (see docs/TESTING.md)"]
fn up_110_record_a_pod_from_the_detail_pane_and_the_palette() -> Result<()> {
    let cluster = TestCluster::fake(Options::default())?;
    let app = App::launch(AppOptions::new(&cluster.kubeconfig))?;
    connect(&app, &cluster.context)?;
    app.dispatch("workspace::SetNamespaces", json!({"namespaces": ["demo"]}))?;
    let state = open_live(&app, "pods", 1)?;
    let pod = row_names(&state).into_iter().next().context("a pod")?;
    show(&app, &pod)?;

    // The palette's Record Selected Object.
    app.wait_for("/detail/record", Equals("record".into()))?;
    app.dispatch("recordings::RecordSelected", Value::Null)?;
    app.wait_for("/detail/record", Equals("stop".into()))?;
    // The pane's Stop Recording.
    app.click("detail-record")?;
    app.wait_for("/detail/record", Equals("record".into()))?;
    // The pane's Record.
    app.click("detail-record")?;
    app.wait_for("/detail/record", Equals("stop".into()))?;

    let target = format!("Pod {pod}");
    let state = listed(&app, &target, json!({"running": true}))?;
    let id = recording_id(&state, &target)?;
    // Stop on the Recordings screen.
    app.dispatch("recordings::OpenRecording", json!({ "id": id }))?;
    app.wait_for("/main/selected", Equals(id.into()))?;
    app.click(&format!("recording-stop-{id}"))?;
    app.wait_for("/main/listed", Any(json!({"id": id, "running": false})))?;
    app.quit()?;
    Ok(())
}

// covers UP-110: a crash-looping pod on Home, on a cluster kept watching but not open, offers
// Record, which records it through the kept connection.
#[test]
#[ignore = "app e2e: needs a GUI session (see docs/TESTING.md)"]
fn up_110_record_a_problem_from_home() -> Result<()> {
    let cluster = TestCluster::fake(Options::default())?;
    let fake = cluster.fake_server().expect("a fake server");
    let settings = format!(
        "[[watched_clusters]]\ncontext = \"{}\"\nserver = \"{}\"\n",
        cluster.context,
        fake.url()
    );
    let app = App::launch(
        AppOptions::new(&cluster.kubeconfig)
            .settings(&settings)
            .kept_watching(&cluster.context),
    )?;
    connect(&app, &cluster.context)?;
    app.dispatch(
        "workspace::DisconnectCluster",
        json!({"cluster": cluster.context}),
    )?;
    app.wait_for("/active_cluster", Equals(Value::Null))?;
    app.dispatch("workspace::OpenHome", Value::Null)?;
    app.wait_for(
        "/main/watched",
        Any(json!({"cluster": cluster.context, "status": "watching"})),
    )?;
    fake.add_pod(
        FakePod::new("demo", "crashing", &["app"])
            .restarted("app")
            .restarted("app")
            .restarted("app")
            .restarted("app")
            .waiting("app", "CrashLoopBackOff"),
    );
    let state = app.wait_for(
        "/main/problems/rows",
        Any(json!({"object": "Pod demo/crashing (app)", "recordable": true})),
    )?;
    let row = state["main"]["problems"]["rows"]
        .as_array()
        .and_then(|rows| {
            rows.iter()
                .find(|row| row["object"] == "Pod demo/crashing (app)")
        })
        .and_then(|row| row["id"].as_str())
        .context("the problem's row")?
        .to_owned();
    app.click(&format!("{row}-record"))?;
    app.wait_for(
        "/banners",
        Any(json!({"id": "recording-note", "text": "Recording Pod crashing in demo"})),
    )?;
    listed(&app, "Pod crashing", json!({"running": true}))?;
    app.quit()?;
    Ok(())
}

// covers UP-110, #1264: a recording that ends by itself, its Deployment replaced under its name,
// shows at once on the detail pane, with no action in the app: it offers Record again.
#[test]
#[ignore = "app e2e: needs a GUI session (see docs/TESTING.md)"]
fn up_110_a_recording_that_ends_by_itself_shows_on_the_pane() -> Result<()> {
    let cluster = TestCluster::fake(Options::default())?;
    let fake = cluster.fake_server().expect("a fake server");
    let app = App::launch(AppOptions::new(&cluster.kubeconfig))?;
    connect(&app, &cluster.context)?;
    app.dispatch("workspace::SetNamespaces", json!({"namespaces": ["demo"]}))?;
    open_live(&app, "deployments.apps", 1)?;
    show(&app, "web")?;
    app.wait_for("/detail/record", Equals("record".into()))?;
    app.click("detail-record")?;
    app.wait_for("/detail/record", Equals("stop".into()))?;

    let deployments = fake.gvr("deployments");
    let mut web = fake
        .object(&deployments, Some("demo"), "web")
        .context("web")?;
    web["metadata"]["uid"] = json!("web-replacement");
    fake.set_object(&deployments, web);
    // The recording's next check finds its Deployment replaced and ends it.
    app.wait_for_within(
        "/detail/record",
        Equals("record".into()),
        std::time::Duration::from_secs(60),
    )?;
    listed(&app, "Deployment web", json!({"running": false}))?;
    app.quit()?;
    Ok(())
}

// covers UP-111, #1264: an automatic recording started on a crash-looping pod shows at once on
// the Recordings screen already open, with no action in the app.
#[test]
#[ignore = "app e2e: needs a GUI session (see docs/TESTING.md)"]
fn up_111_an_automatic_recording_shows_on_the_open_recordings_screen() -> Result<()> {
    let cluster = TestCluster::fake(Options::default())?;
    let fake = cluster.fake_server().expect("a fake server");
    let settings = format!(
        "[[watched_clusters]]\ncontext = \"{context}\"\nserver = \"{server}\"\n\n\
         [[auto_record_clusters]]\ncontext = \"{context}\"\nserver = \"{server}\"\n",
        context = cluster.context,
        server = fake.url()
    );
    let app = App::launch(
        AppOptions::new(&cluster.kubeconfig)
            .settings(&settings)
            .kept_watching(&cluster.context),
    )?;
    connect(&app, &cluster.context)?;
    app.dispatch("recordings::ShowRecordings", Value::Null)?;
    app.wait_for("/main/listed", Exists(true))?;

    fake.add_pod(
        FakePod::new("demo", "crashing", &["app"])
            .restarted("app")
            .restarted("app")
            .restarted("app")
            .restarted("app")
            .waiting("app", "CrashLoopBackOff"),
    );
    app.wait_for_within(
        "/main/listed",
        Any(json!({"target": "Pod crashing", "running": true})),
        std::time::Duration::from_secs(90),
    )?;
    app.quit()?;
    Ok(())
}

// covers UP-112: an event in the middle of a stopped recording brings the lines on both
// sides of it into view, away from the first and the last screen of logs.
#[test]
#[ignore = "app e2e: needs a GUI session (see docs/TESTING.md)"]
fn up_112_clicking_an_event_shows_the_logs_around_it() -> Result<()> {
    use flint_core::keyfile::DigestKey;
    use flint_core::recordings::{
        Batch, ConnectionIdentity, EventKind, EventRow, LogSource, RecordingTarget, Store,
    };
    use flint_e2e::scratch::Scratch;
    use std::time::SystemTime;

    let cluster = TestCluster::fake(Options::default())?;
    let fake = cluster.fake_server().expect("a fake server");
    let scratch = Scratch::new()?;
    let identity = ConnectionIdentity::of(
        &DigestKey::with_secret(&[7; 32]),
        &fake.kubeconfig(None),
        &cluster.context,
        &kube::Config::new(fake.url().parse()?),
    )
    .context("the fake cluster's recording identity")?;
    let mut store = Store::open(&scratch.config_dir(), Default::default())?;
    let end = i64::try_from(
        SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)?
            .as_millis(),
    )?;
    let start = end - 300_000;
    store.set_enabled(&identity, &cluster.context, true, start)?;
    let target = RecordingTarget::Pod { name: "web".into() };
    let id = store.start(&identity, "demo", &target, start)?;
    let source = LogSource::new("web", "nginx");
    let mut batch = Batch::default();
    // The event sits in the middle: a screen's worth of lines and more on both sides, so the
    // right view is neither the first screen nor the last.
    for i in 0..100 {
        batch
            .lines
            .push(source.row(start + i * 1000, format!("request {i}"), false));
    }
    let at = start + 101_000;
    batch
        .lines
        .push(source.row(at - 1000, "memory high".into(), false));
    batch
        .lines
        .push(source.row(at + 1000, "restarted".into(), false));
    for i in 0..100 {
        batch
            .lines
            .push(source.row(at + 2000 + i * 1000, format!("after {i}"), false));
    }
    batch.events.push(EventRow {
        at_ms: at,
        kind: EventKind::Warning,
        reason: "OOMKilled".into(),
        object_kind: "Pod".into(),
        object_name: "web".into(),
        message: "Memory limit exceeded".into(),
        count: 1,
    });
    store.append(id, &identity, batch)?;
    store.stop(id, end)?;
    drop(store);

    let app = App::launch(AppOptions::new(&cluster.kubeconfig).reuse(scratch))?;
    let state = listed(&app, "Pod web", json!({"running": false}))?;
    let id = recording_id(&state, "Pod web")?;
    app.dispatch("recordings::OpenRecording", json!({"id": id}))?;
    app.wait_for("/main/recording", Equals(id.into()))?;
    let opening = app.wait_for(
        "/main/visible_lines/0",
        Equals("web/nginx request 0".into()),
    )?;

    let around = [json!("web/nginx memory high"), json!("web/nginx restarted")];
    let first = opening["main"]["visible_lines"]
        .as_array()
        .context("opening logs")?;
    assert!(around.iter().all(|line| !first.contains(line)), "{first:?}");

    app.click_with("recording-event#0", &[])?;
    let state = app.wait_for(
        "/main/visible_lines",
        Contains("web/nginx restarted".into()),
    )?;
    let lines = state["main"]["visible_lines"]
        .as_array()
        .context("visible logs")?;
    // The view puts the line at or after the event (`restarted`) in the middle, so the lines
    // leading up to it (`memory high`) show above it and the ones after it below. The view is
    // neither the opening screen nor the end of the log.
    assert!(lines.contains(&json!("web/nginx memory high")), "{lines:?}");
    assert!(lines.contains(&json!("web/nginx restarted")), "{lines:?}");
    assert!(lines.contains(&json!("web/nginx after 0")), "{lines:?}");
    assert!(!lines.contains(&json!("web/nginx request 0")), "{lines:?}");
    assert!(!lines.contains(&json!("web/nginx after 99")), "{lines:?}");
    app.quit()?;
    Ok(())
}

// covers UP-112: a recording made where events are forbidden says so on its timeline, instead of
// showing none.
#[test]
#[ignore = "app e2e: needs a GUI session (see docs/TESTING.md)"]
fn up_112_a_recording_without_events_access_says_so() -> Result<()> {
    let cluster = TestCluster::fake(Options::default())?;
    let fake = cluster.fake_server().expect("a fake server");
    let app = App::launch(AppOptions::new(&cluster.kubeconfig))?;
    connect(&app, &cluster.context)?;
    app.dispatch("workspace::SetNamespaces", json!({"namespaces": ["demo"]}))?;
    open_live(&app, "deployments.apps", 1)?;
    show(&app, "web")?;
    fake.inject(Fault::forbidden().on(&fake.gvr("events")));
    app.wait_for("/detail/record", Equals("record".into()))?;
    app.click("detail-record")?;
    app.wait_for("/detail/record", Equals("stop".into()))?;

    let state = listed(&app, "Deployment web", json!({"running": true}))?;
    let id = recording_id(&state, "Deployment web")?;
    app.dispatch("recordings::OpenRecording", json!({ "id": id }))?;
    app.wait_for_within(
        "/main/notes",
        Contains("Events could not be read: access denied".into()),
        std::time::Duration::from_secs(45),
    )?;
    app.screenshot("up112-events-denied")?;
    app.quit()?;
    Ok(())
}

// covers UP-111: more failing workloads than automatic recording takes are named on the
// Recordings screen, and Record there records one of them.
#[test]
#[ignore = "app e2e: needs a GUI session (see docs/TESTING.md)"]
fn up_111_a_failing_workload_past_the_limit_is_named_and_recorded() -> Result<()> {
    let cluster = TestCluster::fake(Options::default())?;
    let fake = cluster.fake_server().expect("a fake server");
    for n in 0..4 {
        let mut pod = FakePod::new("demo", &format!("failing-{n}"), &["app"]);
        for _ in 0..4 {
            pod = pod.restarted("app");
        }
        fake.add_pod(pod.waiting("app", "CrashLoopBackOff"));
    }
    let settings = format!(
        "[[watched_clusters]]\ncontext = \"{context}\"\nserver = \"{server}\"\n\n\
         [[auto_record_clusters]]\ncontext = \"{context}\"\nserver = \"{server}\"\n",
        context = cluster.context,
        server = fake.url()
    );
    let app = App::launch(
        AppOptions::new(&cluster.kubeconfig)
            .settings(&settings)
            .kept_watching(&cluster.context),
    )?;
    connect(&app, &cluster.context)?;
    app.dispatch("recordings::ShowRecordings", Value::Null)?;
    let state = app.wait_for_within(
        "/main/not_recorded/0",
        Exists(true),
        std::time::Duration::from_secs(90),
    )?;
    let named = state["main"]["not_recorded"][0]
        .as_str()
        .context("a workload named")?
        .to_owned();
    assert!(
        named.contains("all 4 automatic recordings were in use"),
        "{named}"
    );
    app.screenshot("up111-not-recorded")?;

    let target = named
        .split(" in demo")
        .next()
        .context("its name")?
        .to_owned();
    app.click("recordings-record-0")?;
    app.wait_for(
        "/main/listed",
        Any(json!({"target": target, "running": true})),
    )?;
    app.wait_for("/main/not_recorded", Equals(json!([])))?;
    app.quit()?;
    Ok(())
}

// covers UP-113: a starred recording that fills while the list is on screen turns from Live to
// full there, with no action in the app.
#[test]
#[ignore = "app e2e: needs a GUI session (see docs/TESTING.md)"]
fn up_113_a_recording_that_fills_shows_on_the_open_list() -> Result<()> {
    let cluster = TestCluster::fake(Options::default())?;
    let fake = cluster.fake_server().expect("a fake server");
    let app = App::launch(
        AppOptions::new(&cluster.kubeconfig).settings("[recordings]\nrecording_mb = 10\n"),
    )?;
    connect(&app, &cluster.context)?;
    app.dispatch("workspace::SetNamespaces", json!({"namespaces": ["demo"]}))?;
    let state = open_live(&app, "pods", 1)?;
    let pod = row_names(&state)
        .into_iter()
        .find(|name| name.starts_with("web-"))
        .context("a pod of web")?;
    show(&app, &pod)?;
    app.wait_for("/detail/record", Equals("record".into()))?;
    app.click("detail-record")?;
    app.wait_for("/detail/record", Equals("stop".into()))?;
    let target = format!("Pod {pod}");
    let state = listed(&app, &target, json!({"running": true}))?;
    let id = recording_id(&state, &target)?;
    app.dispatch("recordings::StarSelectedRecording", Value::Null)?;
    app.wait_for(
        "/main/listed",
        Any(json!({"id": id, "state": "Live · Starred"})),
    )?;

    let log = ContainerLog::new("demo", &pod);
    let lines = format!("{}\n", "x".repeat(40 * 1024)).repeat(10);
    for _ in 0..30 {
        fake.append_log(&log, &lines);
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    app.wait_for(
        "/main/listed",
        Any(json!({"id": id, "state": "Full: no longer recording"})),
    )?;
    app.screenshot("up113-full")?;
    app.quit()?;
    Ok(())
}

// covers UP-112, UP-114: a recording whose credential is refused says that it waits for a
// sign-in, on the list, the timeline and the sidebar, and offers the way to one; the list can be
// narrowed to it.
#[test]
#[ignore = "app e2e: needs a GUI session (see docs/TESTING.md)"]
fn up_114_a_paused_recording_says_why() -> Result<()> {
    let cluster = TestCluster::fake(Options::default())?;
    let fake = cluster.fake_server().expect("a fake server");
    let app = App::launch(AppOptions::new(&cluster.kubeconfig))?;
    connect(&app, &cluster.context)?;
    app.dispatch("workspace::SetNamespaces", json!({"namespaces": ["demo"]}))?;
    open_live(&app, "deployments.apps", 1)?;
    show(&app, "web")?;
    app.wait_for("/detail/record", Equals("record".into()))?;
    app.click("detail-record")?;
    app.wait_for("/detail/record", Equals("stop".into()))?;
    fake.inject(Fault::status(401).on(&fake.gvr("events")));

    app.dispatch("recordings::ShowRecordings", Value::Null)?;
    let state = app.wait_for_within(
        "/main/listed",
        Any(json!({"target": "Deployment web", "state": "Paused: sign-in needed"})),
        std::time::Duration::from_secs(45),
    )?;
    let id = recording_id(&state, "Deployment web")?;
    app.dispatch(
        "recordings::SetRecordingFilter",
        json!({"field": "State", "value": "Paused"}),
    )?;
    app.wait_for("/main/selected", Equals(id.into()))?;
    app.screenshot("up114-paused-list")?;
    app.dispatch("recordings::OpenRecording", json!({ "id": id }))?;
    app.wait_for("/main/recording", Equals(id.into()))?;
    app.screenshot("up114-paused-timeline")?;
    app.quit()?;
    Ok(())
}
