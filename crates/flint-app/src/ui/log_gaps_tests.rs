//! View tests for what a log tab says it does not show: a workload's streams that failed or are
//! not read, the scope of a save, and lines kept from an earlier range.

use super::*;
use crate::ui::log_model;

fn failed(reason: &str) -> LogState {
    LogState::Ended {
        error: Some(reason.into()),
        hop: Default::default(),
        pod_deleted: false,
    }
}

/// Snapshot of a workload tab reading `streams`, `capped` more containers not read.
fn workload(streams: Vec<(&str, LogState)>, capped: usize) -> Arc<LogSnapshot> {
    let mut snapshot = (*Feed::new(10).push(0, 3).streaming()).clone();
    snapshot.pods = Some(Arc::new(PodSetStatus {
        pods: streams.len(),
        streams: streams
            .into_iter()
            .map(|(pod, state)| {
                StreamStatus::new(
                    Arc::new(LineSource::new(pod, "app")),
                    format!("uid-{pod}"),
                    state,
                )
            })
            .collect(),
        capped,
        max_streams: 32,
        ..Default::default()
    }));
    Arc::new(snapshot)
}

// covers UP-45: a workload tab is not live while some of its streams failed or are not read, and
// says how many; it is again once they are read.
#[gpui_kit::test]
async fn a_tab_with_unread_streams_is_live_only_in_part(cx: &mut TestAppContext) {
    let (core, _dir) = core();
    let (_window, view) = open_request(cx, core, workload_request());
    for (snapshot, status, text) in [
        (
            workload(
                vec![("web-1", LogState::Streaming), ("web-2", failed("no"))],
                0,
            ),
            TabStatus::Partial,
            "Streaming, 1 stream failed",
        ),
        (
            workload(vec![("web-1", LogState::Streaming)], 2),
            TabStatus::Partial,
            "Streaming, 2 not read",
        ),
        (
            workload(
                vec![
                    ("web-1", LogState::Streaming),
                    ("web-2", failed("no")),
                    ("web-3", failed("no")),
                ],
                1,
            ),
            TabStatus::Partial,
            "Streaming, 2 streams failed, 1 not read",
        ),
        (
            workload(
                vec![
                    ("web-1", LogState::Streaming),
                    ("web-2", LogState::Streaming),
                ],
                0,
            ),
            TabStatus::Live,
            "Streaming",
        ),
        // A pod's log opening for the first time: not read, and nothing went wrong.
        (
            workload(
                vec![
                    ("web-1", LogState::Streaming),
                    ("web-2", LogState::Connecting),
                ],
                0,
            ),
            TabStatus::Starting,
            "Streaming, 1 connecting",
        ),
    ] {
        feed(cx, &view, snapshot);
        view.read_with(cx, |v, _| {
            assert_eq!((v.tab_status(), v.tab_status_text()), (status, text.into()));
        });
    }
}

// covers UP-45: a dock too narrow for the streams' counts still says how many are not read, and
// lists every stream, with Retry, behind that count and in the "⋯" menu.
#[gpui_kit::test]
async fn a_narrow_tab_keeps_failed_streams_and_their_retry(cx: &mut TestAppContext) {
    let (core, _dir) = core();
    let (window, view) = open_sized(cx, core, workload_request(), 480.);
    let healthy = workload(vec![("web-1", LogState::Streaming)], 0);
    feed(cx, &view, healthy);
    // The toolbar learns its width from the first frame.
    cx.wait_for(window, WAIT, |window, _| {
        window.try_find("log-more").is_some() && window.try_find("log-streams").is_none()
    })
    .await;

    feed(
        cx,
        &view,
        workload(
            vec![("web-1", LogState::Streaming), ("web-2", failed("no"))],
            0,
        ),
    );
    draw(cx, window);
    cx.update_window(window, |_, window, _| {
        let count = window.find("log-streams");
        assert_eq!(count.label(), Some("Streams: 1 stream failed"));
        let b = count.bounds();
        assert!(f32::from(b.size.width) > 0. && f32::from(b.origin.x + b.size.width) <= 480.);
        let more = window.find("log-more").bounds();
        assert!(f32::from(more.origin.x + more.size.width) <= 480.);
    })
    .unwrap();
    for button in ["log-streams", "log-more"] {
        cx.update_window(window, |_, window, cx| window.click(button, cx))
            .unwrap();
        let entries = menu_entries(cx, window);
        for entry in ["Retry web-2/app", "web-1/app · Streaming"] {
            assert!(entries.iter().any(|e| e == entry), "{button}: {entries:?}");
        }
        press(cx, window, "escape");
    }

    // With no stream left, the message names a control that is there.
    feed(cx, &view, workload(vec![("web-2", failed("no"))], 0));
    draw(cx, window);
    assert_eq!(
        view.read_with(cx, |v, _| v.tab_status_text()),
        "Stream failed: no · See Streams in the More menu for details."
    );
}

/// The text of the confirmation that saving `scope` opens; it is closed again.
async fn confirmation(cx: &mut TestAppContext, window: AnyWindowHandle, scope: &str) -> String {
    run(
        cx,
        window,
        "logs::SaveLines",
        serde_json::json!({ "lines": scope }),
    );
    cx.wait_for(window, WAIT, |window, _| {
        window.try_find("save-logs-description").is_some()
    })
    .await;
    let text = cx
        .update_window(window, |_, window, _| {
            let dialog = window.find("save-logs-description");
            dialog.label().unwrap_or_default().to_owned()
        })
        .unwrap();
    press(cx, window, "escape");
    cx.wait_for(window, WAIT, |window, cx| !window.has_active_dialog(cx))
        .await;
    text
}

// covers UP-46: the confirmation says whether every line, the matches or the selection is
// written, and the selection's notice names the shortcut that saves the selection alone.
#[gpui_kit::test]
async fn a_save_names_what_it_writes(cx: &mut TestAppContext) {
    let (core, _dir) = core();
    let (window, view) = open(cx, core);
    feed(cx, &view, Feed::new(100).push(0, 10).streaming());
    view.update(cx, |v, cx| v.set_query("error".into(), cx));
    cx.wait_for(window, WAIT, |_, cx| {
        let v = view.read(cx);
        !v.searching && v.search.count() == 2
    })
    .await;
    cx.update_window(window, |_, window, cx| {
        view.update(cx, |v, cx| {
            v.select(LineSelection::new(1, 3), false, window, cx)
        })
    })
    .unwrap();
    cx.run_until_parked();
    let notice = view.read_with(cx, |v, _| v.selection_text(v.selection.unwrap()));
    assert!(notice.starts_with("3 lines selected"), "{notice}");
    let key = registry::key_hint("secondary-alt-s");
    assert!(notice.contains(&format!("{key} saves them")), "{notice}");

    for (scope, start) in [
        ("all", "All 10 lines shown will be written"),
        ("matches", "2 matching lines will be written"),
        ("selection", "3 selected lines will be written"),
    ] {
        let text = confirmation(cx, window, scope).await;
        assert!(text.starts_with(start), "{scope}: {text}");
        assert!(text.contains("not redacted"), "{text}");
        assert!(!text.contains("earlier read"), "{text}");
    }
    // A filtered tab writes the rows it shows, and still says which.
    run(cx, window, "logs::CycleLogLevels", serde_json::Value::Null);
    until_rows(cx, window, &view, 2).await;
    let text = confirmation(cx, window, "all").await;
    assert!(text.starts_with("All 2 lines shown will be"), "{text}");
    assert_eq!(
        log_model::save_scope_text(SaveScope::All, 1),
        "The 1 line shown"
    );
}

// covers UP-46: while a new range has delivered nothing, a save says its lines are from the
// earlier read, and the range button is marked.
#[gpui_kit::test]
async fn a_save_after_a_failed_range_says_the_lines_are_older(cx: &mut TestAppContext) {
    let (core, _dir) = core();
    let (window, view) = open(cx, core);
    feed(cx, &view, Feed::new(10).push(0, 5).streaming());
    draw(cx, window);
    let button = |cx: &mut TestAppContext| {
        draw(cx, window);
        cx.update_window(window, |_, window, _| {
            window.find("log-range").label().map(str::to_owned)
        })
        .unwrap()
    };
    assert_eq!(button(cx).as_deref(), Some("All lines"));
    view.update(cx, |v, cx| {
        v.set_range(flint_core::LogRange::Last(300), cx);
        v.stop_streaming();
    });
    let refused = Feed::new(10).snapshot(failed("Forbidden"), false, 0);
    feed(cx, &view, refused);
    assert_eq!(button(cx).as_deref(), Some("Last 5 min, not applied yet"));
    let text = confirmation(cx, window, "all").await;
    assert!(
        text.contains("from an earlier read, not from the range now chosen (Last 5 min)"),
        "{text}"
    );
    assert!(text.ends_with("Range change failed."), "{text}");

    // Paused, the range may have lines: they are held, not missing.
    view.update(cx, |v, _| v.user_paused = true);
    let held = Feed::new(10).snapshot(LogState::Streaming, true, 7);
    feed(cx, &view, held);
    let text = confirmation(cx, window, "all").await;
    assert!(
        text.ends_with("Tab paused. New lines are held until resumed."),
        "{text}"
    );
    view.update(cx, |v, _| v.user_paused = false);

    feed(cx, &view, Feed::new(10).push(50, 52).streaming());
    assert_eq!(button(cx).as_deref(), Some("Last 5 min"));
    let text = confirmation(cx, window, "all").await;
    assert!(!text.contains("earlier read"), "{text}");
}

// covers UP-40: the details and the copied error of a refused log name the user and the
// namespace, as the API server sent them.
#[gpui_kit::test]
async fn a_refused_log_names_who_was_refused_where(cx: &mut TestAppContext) {
    use flint_e2e::fake_api::{Fault, Gvr};
    let pod = LogSubject::Pod(LogTarget {
        namespace: "demo".into(),
        pod: "talker".into(),
        container: Some("app".into()),
    });
    let (_server, _dir, window, view) = on_fake_api_with(cx, pod, |server| {
        server.inject(
            Fault::forbidden()
                .on(&Gvr::new("", "v1", "pods"))
                .named("talker")
                .subresource("log"),
        );
    });
    let deadline = std::time::Instant::now() + WAIT;
    while !view.read_with(cx, |v, _| v.session.peek().state.has_ended()) {
        assert!(std::time::Instant::now() < deadline, "never refused");
        std::thread::sleep(Duration::from_millis(50));
    }
    let ended = view.read_with(cx, |v, _| v.session.peek());
    feed(cx, &view, ended);
    draw(cx, window);
    view.update(cx, |v, cx| {
        v.toggle_error_details(cx);
        v.copy_error(cx);
    });
    draw(cx, window);
    let copied = cx.read_from_clipboard().and_then(|c| c.text()).unwrap();
    // Under the line that says what was read, where and when.
    let (_, copied) = copied.split_once('\n').expect("a line above the error");
    let details = drawn_texts(cx, window);
    assert!(details.iter().any(|text| text == copied), "{details:?}");
    for name in [
        "User \"flint-e2e\"",
        "resource \"pods/log\"",
        "in the namespace \"demo\"",
    ] {
        assert!(copied.contains(name), "{name}: {copied}");
    }
}

/// The tab's status and text once it has taken its session's newest snapshot.
fn tab_now(cx: &mut TestAppContext, view: &Entity<LogView>) -> (TabStatus, String) {
    view.update(cx, |v, cx| {
        let snapshot = v.session.peek();
        v.set_snapshot(snapshot, cx);
        (v.tab_status(), v.tab_status_text())
    })
}

/// The logs of every pod labelled `app=talker`.
fn talkers() -> LogSubject {
    LogSubject::Workload(WorkloadTarget {
        namespace: "demo".into(),
        pods: PodSet::Selector("app=talker".into()),
        container: None,
    })
}

/// `fault` for the log of `pod` alone.
fn on_log_of(fault: flint_e2e::fake_api::Fault, pod: &str) -> flint_e2e::fake_api::Fault {
    fault
        .on(&flint_e2e::fake_api::Gvr::new("", "v1", "pods"))
        .named(pod)
        .subresource("log")
}

fn state_of(pods: &PodSetStatus, pod: &str) -> Option<LogState> {
    let stream = pods.streams.iter().find(|s| s.source.pod() == pod)?;
    Some(stream.state.clone())
}

// covers UP-45: a stream whose request fails again and again never ends, and is not read either.
#[gpui_kit::test]
async fn a_stream_that_keeps_failing_to_open_is_not_read(cx: &mut TestAppContext) {
    use flint_e2e::fake_api::{FakePod, Fault};
    let (server, _dir, _window, view) = on_fake_api_with(cx, talkers(), |server| {
        server.add_pod(FakePod::new("demo", "slow", &["app"]).label("app", "talker"));
        server.inject(on_log_of(Fault::status(500), "slow"));
    });
    until_pods(cx, &view, |p| {
        p.live() == 1
            && matches!(
                state_of(p, "slow"),
                Some(LogState::Reconnecting { error: Some(_), .. })
            )
    })
    .await;
    let (dot, text) = tab_now(cx, &view);
    assert_eq!(dot, TabStatus::Partial, "{text}");
    assert_eq!(text, "Streaming, 1 not read");

    server.clear_faults();
    until_pods(cx, &view, |p| p.live() == 2).await;
    assert_eq!(tab_now(cx, &view), (TabStatus::Live, "Streaming".into()));
}

// covers UP-45: a container that waited for a free stream is not read until its log is, also once
// it has its turn.
#[gpui_kit::test]
async fn a_queued_container_stays_unread_until_its_log_opens(cx: &mut TestAppContext) {
    use flint_core::logs::MAX_STREAMS;
    use flint_e2e::fake_api::{FakePod, Fault};
    let (hold, held) = Fault::hold();
    let (server, _dir, _window, view) = on_fake_api_with(cx, talkers(), |server| {
        // `talker` is there already, and `zz` comes last.
        for n in 1..MAX_STREAMS {
            let name = format!("p{n:02}");
            server.add_pod(FakePod::new("demo", &name, &["app"]).label("app", "talker"));
        }
        server.add_pod(FakePod::new("demo", "zz", &["app"]).label("app", "talker"));
        server.inject(on_log_of(hold, "zz"));
    });
    until_pods(cx, &view, |p| p.live() == MAX_STREAMS && p.capped == 1).await;
    let waiting = (TabStatus::Partial, "Streaming, 1 not read".to_owned());
    assert_eq!(tab_now(cx, &view), waiting);

    server.delete_pod("demo", "p01");
    server.finish_delete("demo", "p01");
    until_pods(cx, &view, |p| {
        p.capped == 0 && state_of(p, "zz") == Some(LogState::Connecting)
    })
    .await;
    assert_eq!(tab_now(cx, &view), waiting);

    held.release();
    until_pods(cx, &view, |p| p.live() == MAX_STREAMS).await;
    assert_eq!(tab_now(cx, &view).0, TabStatus::Live);
}

// covers UP-45: a container that restarts cleanly leaves nothing unread: the tab stays green.
#[gpui_kit::test]
async fn a_clean_restart_does_not_turn_the_tab_amber(cx: &mut TestAppContext) {
    use flint_e2e::fake_api::ContainerLog;
    let (server, _dir, _window, view) = on_fake_api(cx, talkers());
    until_pods(cx, &view, |p| p.live() == 1).await;
    assert_eq!(tab_now(cx, &view).0, TabStatus::Live);

    server.crash_container("demo", "talker", "app");
    until_pods(cx, &view, |p| p.live() == 0).await;
    assert_eq!(tab_now(cx, &view), (TabStatus::Live, "Streaming".into()));
    server.start_container("demo", "talker", "app");
    server.append_log(&ContainerLog::new("demo", "talker"), "again\n");
    let deadline = std::time::Instant::now() + WAIT;
    loop {
        assert_eq!(tab_now(cx, &view), (TabStatus::Live, "Streaming".into()));
        if view.read_with(cx, |v, _| {
            v.snapshot.pods.as_ref().is_some_and(|p| p.live() == 1)
        }) {
            break;
        }
        assert!(std::time::Instant::now() < deadline, "never read again");
        std::thread::sleep(Duration::from_millis(5));
    }
}

// covers UP-45: Retry alone does not make a tab complete: it stays amber until the stream it
// asked for again is read.
#[gpui_kit::test]
async fn a_tab_stays_amber_until_a_retried_stream_is_read(cx: &mut TestAppContext) {
    use flint_e2e::fake_api::{FakePod, Fault, Gvr};
    let talkers = LogSubject::Workload(WorkloadTarget {
        namespace: "demo".into(),
        pods: PodSet::Selector("app=talker".into()),
        container: None,
    });
    let log = |fault: Fault| {
        fault
            .on(&Gvr::new("", "v1", "pods"))
            .named("refused")
            .subresource("log")
    };
    let (server, _dir, _window, view) = on_fake_api_with(cx, talkers, |server| {
        server.add_pod(FakePod::new("demo", "refused", &["app"]).label("app", "talker"));
        server.inject(log(Fault::forbidden()));
    });
    let status = |cx: &mut TestAppContext| tab_now(cx, &view);
    until_pods(cx, &view, |p| p.failed() == 1 && p.live() == 1).await;
    assert_eq!(status(cx).0, TabStatus::Partial);

    let (hold, held) = Fault::hold();
    server.clear_faults();
    server.inject(log(hold));
    let uid = view.read_with(cx, |v, _| {
        let pods = v.session.peek().pods.clone().unwrap();
        let refused = pods.streams.iter().find(|s| s.source.pod() == "refused");
        refused.unwrap().uid.clone()
    });
    view.read_with(cx, |v, _| v.retry_stream("refused", &uid, "app"));
    until_pods(cx, &view, |p| p.failed() == 0 && p.live() == 1).await;
    let (dot, text) = status(cx);
    assert_eq!(dot, TabStatus::Partial, "{text}");
    assert!(text.ends_with(", 1 not read"), "{text}");

    held.release();
    until_pods(cx, &view, |p| p.live() == 2).await;
    assert_eq!(status(cx), (TabStatus::Live, "Streaming".into()));
}
