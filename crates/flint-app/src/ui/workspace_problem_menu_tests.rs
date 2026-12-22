//! The menu of a problem row on Home (#1332): reached from the keyboard, its Logs open on the
//! row's own cluster without selecting it, through the connection that cluster already has; a
//! cluster with none offers Open the cluster and starts no sign-in.

use std::sync::Arc;

use flint_core::keep_watching::{BackgroundSignIn, KeepWatchView, KeepWatching};
use flint_core::problems::{Problem, ProblemId, ProblemKind, ProblemReason, ProblemSubject};
use flint_core::telemetry::{Availability, ClusterTelemetry, KindCheck};
use flint_core::{ConnectionState, Event, LogSubject, LogTarget, ServerVersion};
use gpui_kit::test::TestAppContextExt as _;
use gpui_kit::{AppContext as _, TestAppContext, VisualTestContext, px, size};
use serde_json::json;

use super::{PROMPT_COPIED, suppression_scope};
use crate::ui::registry;
use crate::ui::support_tests::{TestWorkspace, open_workspace, standard_sections};

#[test]
fn suppression_follows_the_group_unless_the_namespace_is_selected() {
    use flint_core::problems::{ProblemOwner, Scaler, WorkloadKind};
    use flint_core::suppressions::Scope;

    let pod = ProblemSubject::Pod {
        namespace: "shop".into(),
        name: "web-1".into(),
        uid: None,
    };
    let deployment = ProblemOwner::workload(WorkloadKind::Deployment, "web");
    assert_eq!(
        suppression_scope(&pod, Some(&deployment), 3, false),
        Scope::Owner {
            namespace: "shop".into(),
            owner: deployment.clone(),
        }
    );
    assert_eq!(
        suppression_scope(&pod, Some(&deployment), 3, true),
        Scope::Namespace("shop".into())
    );
    assert_eq!(
        suppression_scope(&pod, Some(&deployment), 1, false),
        Scope::Object(pod)
    );

    let claim = ProblemSubject::Scaler {
        scaler: Scaler::NodeClaim,
        namespace: String::new(),
        name: "default-1".into(),
        uid: None,
    };
    let pool = ProblemOwner {
        group: "karpenter.sh".into(),
        kind: "NodePool".into(),
        name: "default".into(),
    };
    assert_eq!(
        suppression_scope(&claim, Some(&pool), 2, false),
        Scope::Owner {
            namespace: String::new(),
            owner: pool,
        }
    );
}

fn watching() -> KeepWatchView {
    KeepWatchView {
        status: KeepWatching::Watching,
        sign_in: BackgroundSignIn::NotNeeded,
        command: None,
        shown_sign_in: None,
        definition: Some(1),
        refusal: None,
        may_need_browser: false,
        waiting_turn: false,
        feed_up: false,
        connect_failure: None,
        retry_at: None,
        session: None,
        saved: true,
        route: None,
        grant_route: None,
        credential: None,
    }
}

fn connect_beta(cx: &mut TestAppContext, t: &TestWorkspace) {
    t.feed(
        cx,
        Event::ConnectionChanged {
            cluster: "kind-beta".into(),
            state: ConnectionState::Connected(ServerVersion {
                git_version: "v1.33.1".into(),
                platform: "linux/arm64".into(),
            }),
        },
    );
}

/// How the card was read: on kind-beta's connection now, or on one it has since left.
#[derive(Clone, Copy, PartialEq)]
enum ReadOn {
    Now,
    Earlier,
}

/// `kind-alpha` open; Home shows kept-watching `kind-beta`'s card, read on `read`, with
/// container `app` of pod `demo/web-1` crash looping. Its one problem row's element id.
async fn home_with_beta_crash(
    cx: &mut TestAppContext,
    dir: &std::path::Path,
    read: ReadOn,
) -> (TestWorkspace, String) {
    let t = open_workspace(cx, dir).await;
    VisualTestContext::from_window(t.window, cx).simulate_resize(size(px(1100.), px(1000.)));
    t.connect_alpha(cx, standard_sections()).await;
    t.model.update(cx, |model, cx| {
        model.set_keep_watching_for_test([("kind-beta".to_owned(), watching())].into());
        cx.notify();
    });
    t.dispatch(cx, "workspace::OpenHome", json!(null)).unwrap();

    show_home(cx, &t, read);
    let id = t.workspace.read_with(cx, |ws, cx| {
        let ids = ws.home_problems(cx).row_ids();
        assert_eq!(ids.len(), 1, "one problem row");
        ids[0].clone()
    });
    (t, id)
}

/// Home showing kind-alpha's quiet card and kind-beta's, read on `read`, with container `app`
/// of pod `demo/web-1` crash looping.
fn show_home(cx: &mut TestAppContext, t: &TestWorkspace, read: ReadOn) {
    show_crash(cx, t, read, None);
}

fn show_crash(
    cx: &mut TestAppContext,
    t: &TestWorkspace,
    read: ReadOn,
    since: Option<jiff::Timestamp>,
) {
    let problem = Problem {
        id: ProblemId {
            cluster: "kind-beta".into(),
            kind: ProblemKind::CrashLoop,
            subject: ProblemSubject::Container {
                namespace: "demo".into(),
                pod: "web-1".into(),
                pod_uid: Some("uid-web-1".into()),
                container: "app".into(),
            },
        },
        owner: None,
        owner_known: true,
        configured_hold_down: None,
        affected: 0,
        reason: Some(ProblemReason::CrashLoopBackOff),
        detail: None,
        since,
    };
    show_problem(cx, t, read, problem);
}

/// Home as [`show_home`] draws it, with `problem` on kind-beta.
fn show_problem(cx: &mut TestAppContext, t: &TestWorkspace, read: ReadOn, problem: Problem) {
    let mut telemetry =
        ClusterTelemetry::for_tests(Availability::Checked, Default::default(), false);
    let snapshot = Arc::make_mut(&mut telemetry.snapshot);
    snapshot.cluster = "kind-beta".into();
    snapshot.problems = vec![problem].into();
    snapshot.unchecked.clear();
    for (_, check) in &mut snapshot.kinds {
        *check = KindCheck::Current;
    }
    snapshot.recount_problems();
    snapshot.counts = *snapshot.objects.counts();
    let beta = home_card(cx, t, "kind-beta", telemetry, KeepWatching::Watching, read);
    // Home draws its cached rows only while every cluster it shows has a card: the open one too.
    let mut quiet = ClusterTelemetry::for_tests(Availability::Checked, Default::default(), false);
    Arc::make_mut(&mut quiet.snapshot).cluster = "kind-alpha".into();
    let alpha = home_card(cx, t, "kind-alpha", quiet, KeepWatching::Off, ReadOn::Now);
    let cards = vec![alpha, beta];
    t.workspace
        .update(cx, |ws, cx| ws.show_home_cards_for_test(cards, cx));
    cx.run_until_parked();
}

/// `cluster`'s Home card showing `telemetry`, read on its connection as `read` says, from no
/// feed the core runs, so Home keeps it.
fn home_card(
    cx: &mut TestAppContext,
    t: &TestWorkspace,
    cluster: &str,
    telemetry: ClusterTelemetry,
    status: KeepWatching,
    read: ReadOn,
) -> crate::ui::home::HomeCard {
    let (server, definition, fingerprint) = t.workspace.read_with(cx, |ws, cx| {
        let summary = ws.cluster_summary(cluster, cx).expect("a cluster");
        (
            summary.info.server.clone().expect("a server"),
            summary.definition,
            summary.fingerprint.expect("a whole-definition fingerprint"),
        )
    });
    let fingerprint = match read {
        ReadOn::Now => fingerprint,
        // Another user or token on the same server and definition.
        ReadOn::Earlier => fingerprint.wrapping_add(1),
    };
    let mut card = crate::ui::home::build(
        vec![crate::ui::home::HomeRead {
            last_read: None,
            read: crate::ui::dashboard::cluster_card::ClusterRead {
                definition,
                fingerprint,
                cluster: cluster.into(),
                shown: cluster.into(),
                tag: None,
                blocked: None,
                telemetry: Some(telemetry),
                server,
                thresholds: Default::default(),
            },
            status,
            latest_alert: None,
        }],
        jiff::Timestamp::now(),
    )
    .remove(0);
    card.card.feed = None;
    card
}

/// The log tabs open, by cluster and what they read.
fn log_tabs(cx: &mut TestAppContext, t: &TestWorkspace) -> Vec<(String, LogSubject, bool)> {
    t.workspace.read_with(cx, |ws, cx| {
        let beta = ws
            .cluster_summary("kind-beta", cx)
            .and_then(|summary| summary.info.server.clone());
        ws.dock
            .read(cx)
            .log_views()
            .map(|view| {
                let view = view.read(cx);
                assert_eq!(
                    view.pinned_server(),
                    Some(beta.as_deref()),
                    "pinned to the server the row was read from"
                );
                let request = view.request();
                (
                    request.cluster.clone(),
                    request.subject.clone(),
                    request.previous,
                )
            })
            .collect()
    })
}

fn beta_web_1() -> LogSubject {
    LogSubject::Pod(LogTarget {
        namespace: "demo".into(),
        pod: "web-1".into(),
        container: Some("app".into()),
    })
}

fn menu_open(cx: &mut TestAppContext, t: &TestWorkspace, row: &str) -> bool {
    let owner = gpui_kit::ElementId::from(gpui_kit::SharedString::from(format!("row-menu-{row}")));
    t.find(cx, "popup-menu")
        .is_some_and(|popup| popup.path().contains(&owner))
}

fn row_focused(cx: &mut TestAppContext, t: &TestWorkspace) -> bool {
    let workspace = t.workspace.clone();
    cx.update_window(t.window, |_, window, cx| {
        let handle = workspace.read(cx).home_problems(cx).handle_for_test(0);
        handle.is_focused(window)
    })
    .unwrap()
}

// The palette offers Show Row Menu from a problem's row, with a list open behind Home or none.
#[gpui_kit::test]
async fn a_problem_row_offers_its_menu_in_the_palette(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let (t, id) = home_with_beta_crash(cx, dir.path(), ReadOn::Now).await;
    let menu = "resource_list::ShowRowMenu";
    t.focus_workspace(cx);
    assert!(!t.available(cx).contains(&menu), "nothing has a menu there");
    let workspace = t.workspace.clone();
    cx.update_window(t.window, |_, window, cx| {
        let handle = workspace.read(cx).home_problems(cx).handle_for_test(0);
        window.focus(&handle, cx);
    })
    .unwrap();
    cx.run_until_parked();
    assert!(t.available(cx).contains(&menu));
    t.dispatch(cx, menu, json!(null)).unwrap();
    assert!(menu_open(cx, &t, &id));
}

// The issue's check: the keyboard reaches the problem row, and its menu opens Logs for that object
// without switching the active cluster. Escape gives focus back to the row.
#[gpui_kit::test]
async fn tab_reaches_a_problem_row_whose_menu_opens_its_logs_in_place(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let (t, row) = home_with_beta_crash(cx, dir.path(), ReadOn::Now).await;
    connect_beta(cx, &t);
    t.workspace.update(cx, |ws, cx| {
        assert_eq!(ws.shown_cluster(), Some("kind-alpha"));
        assert!(ws.home_shown(cx));
    });
    // Tab into Home, where P jumps to its problem list (#1302).
    let mut presses = 0;
    loop {
        t.press(cx, "p");
        if row_focused(cx, &t) {
            break;
        }
        assert!(presses < 60, "the keyboard never reached the problem row");
        t.press(cx, "tab");
        presses += 1;
    }
    t.press(cx, "shift-f10");
    assert!(menu_open(cx, &t, &row), "the row-menu key opens its menu");
    // Its label, then Open, then Logs.
    t.press(cx, "down");
    t.press(cx, "down");
    t.press(cx, "enter");
    assert_eq!(
        log_tabs(cx, &t),
        [("kind-beta".to_owned(), beta_web_1(), false)],
        "the crashing container's logs, on its own cluster"
    );
    t.workspace.update(cx, |ws, cx| {
        assert_eq!(ws.action_error, None);
        assert_eq!(
            ws.shown_cluster(),
            Some("kind-alpha"),
            "the active cluster stays"
        );
        assert!(ws.home_shown(cx), "Home stays");
    });

    t.dispatch(cx, "home::ShowProblemRowMenu", json!({ "row": row }))
        .unwrap();
    assert!(menu_open(cx, &t, &row));
    t.press(cx, "escape");
    assert!(!menu_open(cx, &t, &row));
}

// The previous instance is a pod's, read the same way.
#[gpui_kit::test]
async fn previous_logs_read_the_rows_pod_on_its_cluster(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let (t, row) = home_with_beta_crash(cx, dir.path(), ReadOn::Now).await;
    connect_beta(cx, &t);
    t.dispatch(
        cx,
        "home::OpenProblemLogs",
        json!({ "row": row, "previous": true }),
    )
    .unwrap();
    assert_eq!(
        log_tabs(cx, &t),
        [("kind-beta".to_owned(), beta_web_1(), true)]
    );
    t.workspace.read_with(cx, |ws, _| {
        assert_eq!(ws.shown_cluster(), Some("kind-alpha"))
    });
}

// A cluster kept watching but not connected (its sign-in is not saved, say) has no connection to
// read logs on: Logs are refused, saying to open the cluster, the menu offers Open the cluster,
// and nothing connects or signs in.
#[gpui_kit::test]
async fn a_cluster_without_a_connection_offers_open_the_cluster(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let (t, row) = home_with_beta_crash(cx, dir.path(), ReadOn::Now).await;
    let state = |cx: &mut TestAppContext| {
        t.workspace.read_with(cx, |ws, cx| {
            ws.cluster_summary("kind-beta", cx)
                .map(|summary| summary.state.clone())
        })
    };
    let before = state(cx);
    assert!(
        matches!(before, Some(ConnectionState::Disconnected)),
        "{before:?}"
    );
    let refused = t
        .dispatch(cx, "home::OpenProblemLogs", json!({ "row": row }))
        .expect_err("refused");
    let why = refused.for_person();
    assert!(why.contains("Open the cluster to sign in"), "{why}");
    let entries = t.workspace.read_with(cx, |ws, cx| {
        let target = ws
            .problem_row::<registry::ShowProblemRowMenu>(&row, cx)
            .unwrap();
        ws.problem_menu_entries(&target, cx)
    });
    assert!(entries.needs_open, "Open the cluster stands in for Logs");
    assert!(entries.logs.is_err());
    t.dispatch(cx, "home::ShowProblemRowMenu", json!({ "row": row }))
        .unwrap();
    cx.run_until_parked();
    assert!(menu_open(cx, &t, &row), "the menu opens all the same");
    assert!(
        matches!(state(cx), Some(ConnectionState::Disconnected)),
        "nothing connected"
    );
    assert!(log_tabs(cx, &t).is_empty());
}

// A row read on another definition of the cluster (another user or token on the same server) is
// not this connection's: its Logs and Investigate are refused.
#[gpui_kit::test]
async fn a_row_read_on_another_definition_opens_nothing(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let (t, row) = home_with_beta_crash(cx, dir.path(), ReadOn::Earlier).await;
    connect_beta(cx, &t);
    for (action, args) in [
        ("home::OpenProblemLogs", json!({ "row": row })),
        ("home::InvestigateProblem", json!({ "row": row })),
    ] {
        let why = t.dispatch(cx, action, args).expect_err(action).for_person();
        assert!(why.contains("has changed since this row was read"), "{why}");
    }
    assert!(log_tabs(cx, &t).is_empty());
    let gone = t
        .dispatch(cx, "home::OpenProblemLogs", json!({ "row": "no-such-row" }))
        .expect_err("refused")
        .for_person();
    assert_eq!(gone, "This problem is no longer on the dashboard.");
}

// Investigate copies a read-only prompt naming the row's context and object, and selects
// nothing.
#[gpui_kit::test]
async fn investigate_copies_a_prompt_for_the_row(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let (t, row) = home_with_beta_crash(cx, dir.path(), ReadOn::Now).await;
    t.dispatch(cx, "home::InvestigateProblem", json!({ "row": row }))
        .unwrap();
    let copied = cx
        .read_from_clipboard()
        .and_then(|item| item.text())
        .expect("a prompt was copied");
    for line in [
        "cluster: \"kind-beta\"",
        "namespace: \"demo\"",
        "kind: \"Pod\"",
        "name: \"web-1\"",
        "do not change anything",
    ] {
        assert!(copied.contains(line), "{line} in {copied}");
    }
    t.workspace.read_with(cx, |ws, cx| {
        assert_eq!(ws.copied_name.as_deref(), Some(PROMPT_COPIED));
        assert_eq!(ws.shown_cluster(), Some("kind-alpha"));
        assert!(ws.home_shown(cx));
    });
}

// Snooze finds no inbox entry for a problem that raised no alert, and says so.
#[gpui_kit::test]
async fn snooze_needs_an_alert_for_the_problem(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let (t, row) = home_with_beta_crash(cx, dir.path(), ReadOn::Now).await;
    let entries = t.workspace.read_with(cx, |ws, cx| {
        let target = ws
            .problem_row::<registry::ShowProblemRowMenu>(&row, cx)
            .unwrap();
        ws.problem_menu_entries(&target, cx)
    });
    assert_eq!(entries.snooze, None);
    assert!(entries.record.is_some(), "a pod read with its uid records");
}

// #1332: a menu open on a row closes once its row is read again on another connection, so
// what it offers is never run on a definition it was not built for.
#[gpui_kit::test]
async fn a_row_read_again_on_another_connection_closes_its_menu(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let (t, row) = home_with_beta_crash(cx, dir.path(), ReadOn::Now).await;
    t.dispatch(cx, "home::ShowProblemRowMenu", json!({ "row": row }))
        .unwrap();
    cx.run_until_parked();
    assert!(menu_open(cx, &t, &row), "the menu opens");
    show_home(cx, &t, ReadOn::Earlier);
    cx.run_until_parked();
    cx.run_until_parked();
    assert!(!menu_open(cx, &t, &row), "the menu closed with its read");
}

// #1332: a cluster kept watching in the background has no connection of its slot's own, but its
// live kept feed reads: Logs open through it, and nothing connects.
#[gpui_kit::test]
async fn a_live_kept_feed_opens_logs_with_no_connection_of_its_own(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let (t, row) = home_with_beta_crash(cx, dir.path(), ReadOn::Now).await;
    t.model.update(cx, |model, cx| {
        let up = KeepWatchView {
            feed_up: true,
            ..watching()
        };
        model.set_keep_watching_for_test([("kind-beta".to_owned(), up)].into());
        cx.notify();
    });
    let entries = t.workspace.read_with(cx, |ws, cx| {
        let target = ws
            .problem_row::<registry::ShowProblemRowMenu>(&row, cx)
            .unwrap();
        ws.problem_menu_entries(&target, cx)
    });
    assert!(!entries.needs_open, "{:?}", entries.logs);
    assert!(entries.logs.is_ok(), "{:?}", entries.logs);

    t.dispatch(cx, "home::OpenProblemLogs", json!({ "row": row }))
        .unwrap();
    assert_eq!(
        log_tabs(cx, &t),
        [("kind-beta".to_owned(), beta_web_1(), false)]
    );
    t.workspace.read_with(cx, |ws, cx| {
        let state = ws.cluster_summary("kind-beta", cx).map(|c| c.state.clone());
        assert!(
            matches!(state, Some(ConnectionState::Disconnected)),
            "nothing connected: {state:?}"
        );
        assert_eq!(ws.shown_cluster(), Some("kind-alpha"));
    });
}

// #1332: a problem row's logs never show in a log tab that is not bound to the row's read, such
// as one opened from the cluster for the same container; opened again, they show their own tab.
#[gpui_kit::test]
async fn a_problem_rows_logs_never_reuse_an_unbound_tab(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let (t, row) = home_with_beta_crash(cx, dir.path(), ReadOn::Now).await;
    // Each log tab's own lookup connects kind-beta, which fails here.
    t.stop_core_events(cx);
    connect_beta(cx, &t);
    let workspace = t.workspace.clone();
    cx.update_window(t.window, |_, window, cx| {
        workspace.update(cx, |ws, cx| {
            let server = ws
                .cluster_summary("kind-beta", cx)
                .and_then(|summary| summary.info.server.clone());
            let request = crate::ui::log_view::LogRequest {
                cluster: "kind-beta".into(),
                subject: beta_web_1(),
                previous: false,
            };
            ws.open_logs_bound(request, None, server, true, window, cx);
        })
    })
    .unwrap();
    cx.run_until_parked();
    assert_eq!(log_tabs(cx, &t).len(), 1, "the cluster's own tab");

    for _ in 0..2 {
        t.dispatch(cx, "home::OpenProblemLogs", json!({ "row": row }))
            .unwrap();
        cx.run_until_parked();
    }
    assert_eq!(
        log_tabs(cx, &t),
        [
            ("kind-beta".to_owned(), beta_web_1(), false),
            ("kind-beta".to_owned(), beta_web_1(), false)
        ],
        "one tab of its own, shown again the second time"
    );
}

// covers #1309
#[gpui_kit::test]
async fn replay_is_only_on_the_matching_problem_and_carries_its_start(cx: &mut TestAppContext) {
    use flint_core::recordings::{RecordingId, RecordingSummary, RecordingTarget};
    let dir = tempfile::tempdir().unwrap();
    let (t, _) = home_with_beta_crash(cx, dir.path(), ReadOn::Now).await;
    show_crash(
        cx,
        &t,
        ReadOn::Now,
        Some(jiff::Timestamp::from_millisecond(60_000).unwrap()),
    );
    let id = t
        .workspace
        .read_with(cx, |ws, cx| ws.home_problems(cx).row_ids()[0].clone());
    let replay = |cx: &mut TestAppContext| {
        t.workspace.read_with(cx, |ws, cx| {
            let row = ws.home_problems(cx).row_target(&id).unwrap();
            ws.problem_menu_entries(&row, cx).replay
        })
    };
    assert_eq!(replay(cx), None);
    let mut recording = RecordingSummary {
        id: RecordingId(42),
        cluster: 1,
        context: "kind-alpha".into(),
        namespace: "demo".into(),
        target: RecordingTarget::Pod {
            name: "web-1".into(),
        },
        started_ms: 0,
        ended_ms: Some(90_000),
        starred: false,
        paused: false,
        bytes: 100,
        server: None,
        object: None,
        abandoned: false,
        uncaptured: Default::default(),
    };
    t.workspace.update(cx, |ws, cx| {
        ws.set_home_recordings_for_test(vec![recording.clone()], cx)
    });
    assert_eq!(replay(cx), None);
    recording.context = "kind-beta".into();
    // Ended, on a server that can't be told, then on another one: the context was re-pointed.
    for server in [None, Some("https://elsewhere.example".to_owned())] {
        recording.server = server;
        t.workspace.update(cx, |ws, cx| {
            ws.set_home_recordings_for_test(vec![recording.clone()], cx)
        });
        assert_eq!(replay(cx), None);
    }
    recording.server = t.workspace.read_with(cx, |ws, cx| {
        (ws.cluster_summary("kind-beta", cx).unwrap().info.server).clone()
    });
    t.workspace.update(cx, |ws, cx| {
        ws.set_home_recordings_for_test(vec![recording], cx)
    });
    assert_eq!(
        replay(cx),
        Some(registry::OpenRecording {
            id: 42,
            at_ms: Some(60_000)
        })
    );

    // The core can tell an earlier run's server only once its cluster is connected: they are
    // listed again then. This core holds none.
    cx.run_until_parked();
    let listed = |ws: &crate::ui::workspace::Workspace| ws.incident_recordings().len();
    assert_eq!(t.workspace.read_with(cx, |ws, _| listed(ws)), 1);
    t.model.update(cx, |model, cx| {
        let up = KeepWatchView {
            feed_up: true,
            ..watching()
        };
        model.set_keep_watching_for_test([("kind-beta".to_owned(), up)].into());
        cx.notify();
    });
    let workspace = t.workspace.clone();
    cx.wait_for(t.window, crate::ui::support_tests::WAIT, move |_, cx| {
        listed(workspace.read(cx)) == 0
    })
    .await;
}

// covers #1309: a GitOps resource is no apps workload and nothing records it.
#[gpui_kit::test]
async fn a_gitops_problem_offers_neither_replay_nor_compare(cx: &mut TestAppContext) {
    use flint_core::problems::{GitOpsIssue, GitOpsKind};
    let dir = tempfile::tempdir().unwrap();
    let (t, _) = home_with_beta_crash(cx, dir.path(), ReadOn::Now).await;
    let kinds = [
        (GitOpsKind::ArgoApplication, GitOpsIssue::Degraded),
        (
            GitOpsKind::FluxKustomization,
            GitOpsIssue::ReconciliationFailed,
        ),
        (GitOpsKind::FluxHelmRelease, GitOpsIssue::NotReady),
    ];
    for (kind, issue) in kinds {
        let problem = Problem {
            id: ProblemId {
                cluster: "kind-beta".into(),
                kind: ProblemKind::GitOps(kind, issue),
                subject: ProblemSubject::GitOps {
                    kind,
                    namespace: "demo".into(),
                    name: "web".into(),
                    uid: Some("uid-web".into()),
                },
            },
            owner: None,
            owner_known: true,
            configured_hold_down: None,
            affected: 0,
            reason: None,
            detail: None,
            since: None,
        };
        show_problem(cx, &t, ReadOn::Now, problem);
        t.workspace.read_with(cx, |ws, cx| {
            let list = ws.home_problems(cx);
            let row = list.row_target(&list.row_ids()[0]).unwrap();
            assert_eq!(row.kind, ProblemKind::GitOps(kind, issue));
            assert_eq!(row.workload, None);
            let entries = ws.problem_menu_entries(&row, cx);
            assert_eq!(entries.replay, None);
            assert_eq!(entries.compare, None);
        });
    }
}
