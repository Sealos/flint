//! The links in Home's summary lines, on cards given as if read: what each shows, in cards and in
//! the compact table, and that none of them reaches a cluster.

use std::path::Path;

use flint_core::cluster_sets::ClusterSet;
use flint_core::keep_watching::{BackgroundSignIn, KeepWatchView, KeepWatching};
use flint_core::problems::{Problem, ProblemId, ProblemKind, ProblemSubject};
use flint_core::settings::ClusterPin;
use gpui_kit::test::TestWindowExt as _;
use gpui_kit::{
    AppContext as _, ElementId, SharedString, TestAppContext, VisualTestContext, point, px, size,
};
use jiff::Timestamp;
use serde_json::{Value, json};

use crate::ui::dashboard::cluster_card::{CardState, ClusterRead};
use crate::ui::home::{self, HomeRead};
use crate::ui::support_tests::{TestWorkspace, kubeconfig_yaml, open_workspace_with};
use crate::ui::view_state::Main;

/// Two healthy clusters on different versions, one read in part, one starting and one needing a
/// sign-in.
const CLUSTERS: [(&str, KeepWatching, Option<&str>); 5] = [
    ("new", KeepWatching::Watching, Some("v1.37.2")),
    ("old", KeepWatching::Watching, Some("v1.35.1")),
    ("part", KeepWatching::Watching, Some("v1.37.0")),
    ("start", KeepWatching::Watching, None),
    ("auth", KeepWatching::SignInNeeded, None),
];

const CRITICAL: &str = "home-health-critical";
const WARNINGS: &str = "home-health-warning";
const NOT_CHECKED: &str = "home-health-not-checked";
const WATCHED: &str = "home-coverage-all";
const CHECKED: &str = "home-coverage-checked";
const PARTIAL: &str = "home-coverage-partial";
const STARTING: &str = "home-coverage-starting";
const SIGN_IN: &str = "home-coverage-sign-in";
const NEWEST: &str = "kubernetes-versions-1.37";
const OLDER: &str = "kubernetes-versions-1.35";
const UNREAD: &str = "kubernetes-versions-unread";
const BEHIND: &str = "kubernetes-versions-behind-old";

fn keep_watching(status: KeepWatching) -> KeepWatchView {
    KeepWatchView {
        status,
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
        saved: false,
        route: None,
        grant_route: None,
        credential: None,
    }
}

/// Problems on `part`: `critical` critical ones, and then one warning.
fn problems(critical: usize) -> Vec<Problem> {
    let problem = |kind, pod: String| Problem {
        id: ProblemId {
            cluster: "part".into(),
            kind,
            subject: ProblemSubject::Pod {
                namespace: "apps".into(),
                name: pod,
                uid: None,
            },
        },
        owner: None,
        owner_known: true,
        affected: 0,
        reason: None,
        since: None,
        configured_hold_down: None,
        detail: None,
    };
    (0..critical)
        .map(|i| problem(ProblemKind::CrashLoop, format!("web-{i}")))
        .chain([problem(ProblemKind::OomKilled, "worker".into())])
        .collect()
}

async fn open_home(cx: &mut TestAppContext, dir: &Path, critical: usize) -> TestWorkspace {
    let t = open_workspace_with(cx, dir, |dir, servers| {
        let config = dir.join("config");
        let contexts = CLUSTERS.map(|(name, ..)| (name, servers.silent.as_str()));
        std::fs::write(&config, kubeconfig_yaml(&contexts)).unwrap();
        vec![config]
    })
    .await;
    t.model.update(cx, |model, cx| {
        model.set_keep_watching_for_test(
            CLUSTERS
                .map(|(name, status, _)| (name.to_owned(), keep_watching(status)))
                .into(),
        );
        cx.notify();
    });
    // The one server behind every context, as a card read from it names it.
    let server = t.workspace.read_with(cx, |ws, cx| {
        let first = ws.cluster_summary(CLUSTERS[0].0, cx).unwrap();
        first.info.server.clone().unwrap()
    });
    let reads = CLUSTERS.map(|(name, status, _)| HomeRead {
        read: ClusterRead {
            cluster: name.into(),
            shown: name.into(),
            tag: None,
            blocked: None,
            telemetry: None,
            server: server.clone(),
            definition: 0,
            fingerprint: 0,
            thresholds: Default::default(),
        },
        status,
        latest_alert: None,
        last_read: None,
    });
    let mut cards = home::build(reads.into(), Timestamp::now());
    for (card, (name, _, version)) in cards.iter_mut().zip(CLUSTERS) {
        card.card.version = version.map(Into::into);
        card.card.state = match name {
            "new" | "old" => CardState::Live,
            "part" => CardState::Partial("events".into()),
            _ => continue,
        };
        card.card.complete = card.card.state == CardState::Live;
        if name == "part" {
            card.card.problems = Some(problems(critical).into());
            card.card.recount_badge();
        }
    }
    // A cluster needing a sign-in has no card read for it.
    cards.pop();
    t.workspace
        .update(cx, |ws, cx| ws.show_home_cards_for_test(cards, cx));
    VisualTestContext::from_window(t.window, cx).simulate_resize(size(px(1100.), px(900.)));
    settle(cx, &t);
    t
}

/// Draws until what a link asked for after its frame is done.
fn settle(cx: &mut TestAppContext, t: &TestWorkspace) {
    for _ in 0..3 {
        cx.run_until_parked();
        cx.update_window(t.window, |_, window, cx| {
            window.simulate_next_frame(cx);
            window.render_frame(cx);
        })
        .unwrap();
    }
    cx.run_until_parked();
}

fn click(cx: &mut TestAppContext, t: &TestWorkspace, id: impl Into<ElementId>) {
    t.click(cx, id);
    settle(cx, t);
}

fn set_compact(cx: &mut TestAppContext, t: &TestWorkspace, wanted: bool) {
    if compact(cx, t) != wanted {
        t.dispatch(cx, "workspace::ToggleHomeLayout", Value::Null)
            .unwrap();
        settle(cx, t);
    }
    assert_eq!(compact(cx, t), wanted);
}

fn compact(cx: &mut TestAppContext, t: &TestWorkspace) -> bool {
    t.workspace.read_with(cx, |ws, cx| match ws.home_state(cx) {
        Main::Home { compact, .. } => compact,
        _ => panic!("not the home screen"),
    })
}

/// The watched clusters on screen, whichever way they are drawn, by name.
fn drawn(cx: &mut TestAppContext, t: &TestWorkspace) -> Vec<&'static str> {
    let mut names: Vec<_> = CLUSTERS
        .iter()
        .map(|(name, ..)| *name)
        .filter(|name| {
            ["home-card", "home-table-row", "home-attention"]
                .iter()
                .any(|kind| {
                    t.find(cx, ElementId::Name(format!("{kind}-{name}").into()))
                        .is_some()
                })
        })
        .collect();
    names.sort_unstable();
    names
}

fn focused(cx: &mut TestAppContext, t: &TestWorkspace, id: impl Into<ElementId>) -> bool {
    t.find(cx, id).expect("drawn").focused() == Some(true)
}

fn untouched(cx: &mut TestAppContext, t: &TestWorkspace) {
    for (name, ..) in CLUSTERS {
        assert_eq!(t.connection_attempts(name), 0, "{name} was connected");
        let client = t
            .model
            .read_with(cx, |model, _| model.core().telemetry(name).is_some());
        assert!(!client, "{name} is read");
    }
    assert!(!t.server_was_contacted(), "something connected");
    t.workspace.read_with(cx, |ws, _| {
        assert_eq!(ws.cluster, None, "a cluster was selected");
        assert_eq!(ws.home.sign_in_error, None, "a sign-in was asked for");
    });
}

// covers UP-128
#[gpui_kit::test]
async fn the_suppressed_count_opens_the_suppressed_list(cx: &mut TestAppContext) {
    const SUPPRESSED: &str = "home-health-suppressed";
    let dir = tempfile::tempdir().unwrap();
    let t = open_home(cx, dir.path(), 1).await;
    cx.update(|cx| crate::ui::alert_center::install(&t.model, cx));
    assert!(t.find(cx, SUPPRESSED).is_none());
    let rule = t.workspace.update(cx, |ws, cx| {
        let mut cards = ws.home.cards.clone();
        cards[0].card.suppressed = 2;
        ws.show_home_cards_for_test(cards, cx);
        let rule = flint_core::suppressions::Suppression {
            cluster: "new".into(),
            server: "https://new".into(),
            kind: ProblemKind::CrashLoop,
            scope: flint_core::suppressions::Scope::Namespace("apps".into()),
            reason: "maintenance".into(),
            who: "operator".into(),
            expires_at: Timestamp::now() + jiff::SignedDuration::from_hours(1),
        };
        let core = ws.model.read(cx).core();
        core.suppress_problem(rule.clone()).unwrap();
        rule
    });
    settle(cx, &t);
    assert_eq!(
        t.label(cx, "home-health").as_deref(),
        Some("1 critical · 1 warning · 2 suppressed · 2 not checked")
    );
    click(cx, &t, SUPPRESSED);
    assert_eq!(
        t.label(cx, "alerts-suppressed").as_deref(),
        Some("1 suppression in force")
    );
    let end = format!("end-suppression-{}", rule.id());
    assert!(focused(cx, &t, SharedString::from(end)));
    untouched(cx, &t);
}

#[gpui_kit::test]
async fn each_count_shows_exactly_the_clusters_it_counts_and_clears_again(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_home(cx, dir.path(), 1).await;
    assert_eq!(
        t.label(cx, "home-coverage").as_deref(),
        Some("5 watched · 2 fully checked · 1 partly checked · 1 starting · 1 sign-in needed")
    );
    assert_eq!(
        t.label(cx, "home-health").as_deref(),
        Some("1 critical · 1 warning · 2 not checked")
    );
    assert_eq!(
        t.label(cx, "kubernetes-versions").as_deref(),
        Some("Kubernetes 1.37 (2), 1.35 (1) · Behind 1.37: old · 2 not read yet")
    );
    let counts: [(ElementId, usize, &[&str]); 8] = [
        (NOT_CHECKED.into(), 2, &["auth", "start"]),
        (CHECKED.into(), 2, &["new", "old"]),
        (PARTIAL.into(), 1, &["part"]),
        (STARTING.into(), 1, &["start"]),
        (SIGN_IN.into(), 1, &["auth"]),
        (NEWEST.into(), 2, &["new", "part"]),
        (OLDER.into(), 1, &["old"]),
        (UNREAD.into(), 2, &["auth", "start"]),
    ];
    for in_table in [false, true] {
        set_compact(cx, &t, in_table);
        // The healthy clusters are folded, and still show when counted.
        let all = drawn(cx, &t);
        assert_eq!(all, ["auth", "part", "start"]);
        for (id, count, wanted) in &counts {
            let label = t.label(cx, id.clone()).unwrap();
            assert!(label.contains(&count.to_string()), "{label}");
            click(cx, &t, id.clone());
            assert_eq!(drawn(cx, &t), *wanted, "{label}, table: {in_table}");
            assert_eq!(wanted.len(), *count);
            assert!(t.find(cx, "home-filter-clear").is_some(), "{label}");
            assert!(t.find(cx, "home-filter-count").is_some(), "{label}");

            click(cx, &t, id.clone());
            assert_eq!(drawn(cx, &t), all, "{label} again");
            assert!(t.find(cx, "home-filter-clear").is_none(), "{label}");
        }
    }
    untouched(cx, &t);
}

// A count replaces the filters in its way, the sidebar's included, so it shows what it counted.
#[gpui_kit::test]
async fn a_count_replaces_every_other_filter(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_home(cx, dir.path(), 1).await;
    click(cx, &t, OLDER);
    assert!(t.find(cx, "home-filter-version").is_some());
    t.click(cx, "cluster-filter");
    t.type_text(cx, "old");
    settle(cx, &t);
    assert!(t.find(cx, "home-filter-query").is_some());

    click(cx, &t, NEWEST);
    assert_eq!(drawn(cx, &t), ["new", "part"]);
    assert!(t.find(cx, "home-filter-query").is_none());
    click(cx, &t, SIGN_IN);
    assert_eq!(drawn(cx, &t), ["auth"]);
    assert!(t.find(cx, "home-filter-version").is_none());
    click(cx, &t, "home-filter-clear");
    assert_eq!(drawn(cx, &t), ["auth", "part", "start"]);

    // Text left in a collapsed sidebar's filter does not come back to hide them.
    t.click(cx, "cluster-filter");
    t.type_text(cx, "old");
    let toggle_sidebar = "workspace::ToggleClusterSidebar";
    t.dispatch(cx, toggle_sidebar, Value::Null).unwrap();
    click(cx, &t, NEWEST);
    t.dispatch(cx, toggle_sidebar, Value::Null).unwrap();
    settle(cx, &t);
    assert_eq!(drawn(cx, &t), ["new", "part"]);
    untouched(cx, &t);
}

#[gpui_kit::test]
async fn watched_clears_the_filter_and_shows_every_cluster(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_home(cx, dir.path(), 1).await;
    for in_table in [false, true] {
        set_compact(cx, &t, in_table);
        click(cx, &t, SIGN_IN);
        assert_eq!(drawn(cx, &t), ["auth"]);
        click(cx, &t, WATCHED);
        assert_eq!(drawn(cx, &t), ["auth", "new", "old", "part", "start"]);
        assert!(t.find(cx, "home-filter-clear").is_none());
        // Focus goes to the first cluster, so the click shows also when nothing was hidden.
        assert!(focused(cx, &t, "home-open-auth"));
        // A filter that shows the healthy clusters anyway offers no fold that would do nothing.
        assert!(t.find(cx, "home-healthy-fold").is_some());
        click(cx, &t, CHECKED);
        assert_eq!(drawn(cx, &t), ["new", "old"]);
        assert!(t.find(cx, "home-healthy-fold").is_none());
        click(cx, &t, CHECKED);
    }
    untouched(cx, &t);
}

#[gpui_kit::test]
async fn a_cluster_behind_is_focused_though_folded_or_filtered_out(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_home(cx, dir.path(), 1).await;
    for in_table in [false, true] {
        set_compact(cx, &t, in_table);
        click(cx, &t, SIGN_IN);
        assert_eq!(drawn(cx, &t), ["auth"]);
        click(cx, &t, BEHIND);
        assert!(drawn(cx, &t).contains(&"old"));
        assert!(focused(cx, &t, "home-open-old"), "table: {in_table}");
    }
    untouched(cx, &t);
}

#[gpui_kit::test]
async fn problem_counts_go_to_the_first_problem_of_their_severity(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    // More critical rows than the list shows at first, so the warning is below them.
    let critical = flint_core::problem_list::MAX_PROBLEM_ROWS;
    let t = open_home(cx, dir.path(), critical).await;
    let focused_row = |cx: &mut TestAppContext, warning: bool| {
        let ids = t
            .workspace
            .read_with(cx, |ws, cx| ws.home_problems(cx).row_ids());
        let rows: Vec<String> = ids
            .into_iter()
            .filter(|id| focused(cx, &t, ElementId::Name(id.clone().into())))
            .collect();
        assert_eq!(rows.len(), 1, "{rows:?}");
        assert_eq!(rows[0].contains("worker"), warning, "{rows:?}");
        let row = t
            .find(cx, ElementId::Name(rows[0].clone().into()))
            .unwrap()
            .bounds();
        let view = t.find(cx, "home").unwrap().bounds();
        assert!(
            row.top() >= view.top() - px(1.) && row.bottom() <= view.bottom() + px(1.),
            "{row:?} outside {view:?}"
        );
    };
    click(cx, &t, WARNINGS);
    focused_row(cx, true);
    // Back up to the summary, as the person scrolls to click it.
    t.workspace.update(cx, |ws, cx| {
        ws.home.scroll.set_offset(point(px(0.), px(0.)));
        cx.notify();
    });
    settle(cx, &t);
    click(cx, &t, CRITICAL);
    focused_row(cx, false);
    assert_eq!(drawn(cx, &t), ["auth", "part", "start"], "no cluster hides");
    untouched(cx, &t);
}

#[gpui_kit::test]
async fn a_count_of_zero_is_plain_text(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_home(cx, dir.path(), 0).await;
    assert_eq!(
        t.label(cx, "home-health").as_deref(),
        Some("0 critical · 1 warning · 2 not checked")
    );
    assert!(t.find(cx, CRITICAL).is_none());
    assert!(t.find(cx, WARNINGS).is_some());
}

// Up and Down reach the links, as Home's other controls; Enter and Space work them, and focus
// stays on a filter so the same key clears it.
#[gpui_kit::test]
async fn the_links_work_from_the_keyboard(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_home(cx, dir.path(), 1).await;
    let home = t.workspace.read_with(cx, |ws, _| ws.home_focus.clone());
    cx.update_window(t.window, |_, window, cx| window.focus(&home, cx))
        .unwrap();
    for _ in 0..3 {
        t.press(cx, "down");
    }
    for key in ["enter", "space"] {
        assert!(focused(cx, &t, NOT_CHECKED));
        t.press(cx, key);
        settle(cx, &t);
        assert_eq!(drawn(cx, &t), ["auth", "start"], "{key}");
        assert!(focused(cx, &t, NOT_CHECKED), "{key} keeps focus");
        t.press(cx, key);
        settle(cx, &t);
        assert_eq!(drawn(cx, &t), ["auth", "part", "start"], "{key} again");
    }
    untouched(cx, &t);
}

// Counts come and go as clusters are read: focus stays with the count it was on.
#[gpui_kit::test]
async fn focus_stays_with_its_count_when_another_goes(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_home(cx, dir.path(), 1).await;
    let home = t.workspace.read_with(cx, |ws, _| ws.home_focus.clone());
    cx.update_window(t.window, |_, window, cx| window.focus(&home, cx))
        .unwrap();
    for _ in 0..20 {
        t.press(cx, "down");
        if focused(cx, &t, SIGN_IN) {
            break;
        }
    }
    assert!(focused(cx, &t, SIGN_IN));
    // The starting cluster is no longer watched, and its count before this one goes.
    t.model.update(cx, |model, cx| {
        model.set_keep_watching_for_test(
            CLUSTERS
                .into_iter()
                .filter(|(name, ..)| *name != "start")
                .map(|(name, status, _)| (name.to_owned(), keep_watching(status)))
                .collect(),
        );
        cx.notify();
    });
    settle(cx, &t);
    assert!(t.find(cx, STARTING).is_none());
    assert!(focused(cx, &t, SIGN_IN));
}

// In a window too short for all of Home, a filter's result is brought into view.
#[gpui_kit::test]
async fn a_filtered_cluster_scrolls_into_view(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_home(cx, dir.path(), 12).await;
    VisualTestContext::from_window(t.window, cx).simulate_resize(size(px(1100.), px(420.)));
    settle(cx, &t);
    let visible = |cx: &mut TestAppContext, id: &'static str| {
        let view = t.find(cx, "home").unwrap().bounds();
        let at = t.find(cx, id).unwrap().bounds();
        at.top() >= view.top() - px(1.) && at.bottom() <= view.bottom() + px(1.)
    };
    assert!(!visible(cx, "home-filter-coverage"));
    click(cx, &t, SIGN_IN);
    assert!(visible(cx, "home-attention-auth"));
    assert!(visible(cx, "home-filter-clear"));
}

// The actions refuse what they do not know, and do nothing away from Home's summary.
#[gpui_kit::test]
async fn unknown_names_change_nothing(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_home(cx, dir.path(), 1).await;
    for (action, args) in [
        (
            "workspace::FilterHomeCoverage",
            json!({"coverage": "other"}),
        ),
        ("workspace::FilterHomeVersion", json!({"version": "latest"})),
        ("workspace::FocusHomeCluster", json!({"cluster": "other"})),
        ("workspace::ShowHomeProblems", json!({"severity": "other"})),
    ] {
        // A name outside the action's choices may be refused before it runs.
        let _ = t.dispatch(cx, action, args);
        settle(cx, &t);
        assert_eq!(drawn(cx, &t), ["auth", "part", "start"], "{action}");
    }
    untouched(cx, &t);
}

/// Opens a set of six on Home: the five clusters but `left_out`, and as many not in kubeconfig.
fn open_large_set(cx: &mut TestAppContext, t: &TestWorkspace, left_out: &str) {
    let names: Vec<_> = CLUSTERS
        .iter()
        .map(|(name, ..)| *name)
        .filter(|name| *name != left_out)
        .collect();
    open_set_of(cx, t, &names);
}

/// Opens a set of six on Home: `names`, and as many not in kubeconfig.
fn open_set_of(cx: &mut TestAppContext, t: &TestWorkspace, names: &[&str]) {
    let pins = t.workspace.read_with(cx, |ws, cx| {
        let pin = |name: &&str| {
            let server = ws.cluster_summary(name, cx)?.info.server.clone()?;
            Some(ClusterPin::new(*name, server))
        };
        let gone = |i| ClusterPin::new(format!("gone-{i}"), "https://gone.example:6443");
        names
            .iter()
            .filter_map(pin)
            .chain((0..6 - names.len()).map(gone))
            .collect::<Vec<_>>()
    });
    assert_eq!(pins.len(), 6);
    cx.update_window(t.window, |_, window, cx| {
        t.workspace.update(cx, |ws, cx| {
            ws.sets.saved = vec![ClusterSet::new("prod", pins).unwrap()];
            ws.open_home_set("prod".into(), window, cx);
        });
    })
    .unwrap();
    settle(cx, t);
}

fn set_filter(cx: &mut TestAppContext, t: &TestWorkspace) -> Option<String> {
    t.workspace
        .read_with(cx, |ws, cx| ws.home_filter(cx).set.clone())
}

// With a large set open on Home the counts cover its members alone, so a count keeps the set.
#[gpui_kit::test]
async fn the_links_stay_within_a_large_set_open_on_home(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_home(cx, dir.path(), 1).await;
    open_large_set(cx, &t, "new");
    assert_eq!(
        t.label(cx, "home-coverage").as_deref(),
        Some(
            "4 watched · 1 fully checked · 1 partly checked · 1 starting · 1 sign-in needed · \
             2 not watched"
        )
    );
    let counts: [(ElementId, &[&str]); 7] = [
        (NOT_CHECKED.into(), &["auth", "start"]),
        (CHECKED.into(), &["old"]),
        (PARTIAL.into(), &["part"]),
        (SIGN_IN.into(), &["auth"]),
        (NEWEST.into(), &["part"]),
        (OLDER.into(), &["old"]),
        (UNREAD.into(), &["auth", "start"]),
    ];
    for in_table in [false, true] {
        set_compact(cx, &t, in_table);
        let all = drawn(cx, &t);
        assert_eq!(all, ["auth", "part", "start"]);
        for (id, wanted) in &counts {
            click(cx, &t, id.clone());
            assert_eq!(drawn(cx, &t), *wanted, "{id:?}, table: {in_table}");
            assert_eq!(set_filter(cx, &t).as_deref(), Some("prod"), "{id:?}");
            click(cx, &t, id.clone());
            assert_eq!(drawn(cx, &t), all, "{id:?} again");
            assert_eq!(set_filter(cx, &t).as_deref(), Some("prod"), "{id:?} again");
        }
        click(cx, &t, SIGN_IN);
        click(cx, &t, WATCHED);
        assert_eq!(drawn(cx, &t), ["auth", "old", "part", "start"]);
        assert_eq!(set_filter(cx, &t).as_deref(), Some("prod"));
        click(cx, &t, SIGN_IN);
        click(cx, &t, BEHIND);
        assert!(focused(cx, &t, "home-open-old"), "table: {in_table}");
        assert_eq!(set_filter(cx, &t).as_deref(), Some("prod"));
        t.dispatch(cx, "workspace::ToggleHomeHealthy", Value::Null)
            .unwrap();
        settle(cx, &t);
    }
    // Clear filters leaves the set too.
    click(cx, &t, "home-filter-clear");
    assert_eq!(set_filter(cx, &t), None);
    assert_eq!(
        t.label(cx, "home-coverage").as_deref(),
        Some("5 watched · 2 fully checked · 1 partly checked · 1 starting · 1 sign-in needed")
    );
    untouched(cx, &t);
}

// Asked for by name, a cluster outside the set still shows: the set's filter gives way.
#[gpui_kit::test]
async fn a_cluster_outside_the_large_set_is_shown_when_asked_for(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_home(cx, dir.path(), 1).await;
    open_large_set(cx, &t, "new");
    assert!(!drawn(cx, &t).contains(&"new"));
    t.dispatch(
        cx,
        "workspace::FocusHomeCluster",
        json!({ "cluster": "new" }),
    )
    .unwrap();
    settle(cx, &t);
    assert!(focused(cx, &t, "home-open-new"));
    assert_eq!(set_filter(cx, &t), None);
    untouched(cx, &t);
}

// The large set's dashboard covers the summary: its links do nothing to Home under it.
#[gpui_kit::test]
async fn the_links_do_nothing_under_a_large_sets_dashboard(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_home(cx, dir.path(), 1).await;
    open_large_set(cx, &t, "new");
    t.dispatch(cx, "cluster_sets::OpenClusterSetDashboard", Value::Null)
        .unwrap();
    t.wait_for_element(cx, "back-to-set-filter").await;
    let before = t.workspace.read_with(cx, |ws, cx| ws.home_filter(cx));
    t.dispatch(
        cx,
        "workspace::FilterHomeCoverage",
        json!({ "coverage": "checked" }),
    )
    .unwrap();
    settle(cx, &t);
    let after = t.workspace.read_with(cx, |ws, cx| ws.home_filter(cx));
    assert!(before == after, "the filter changed out of sight");
    untouched(cx, &t);
}

// Members nobody reads are never a count of 0: with none watched the counts give way, and with
// some, what is not watched is said beside them.
#[gpui_kit::test]
async fn a_large_sets_unwatched_members_never_read_as_zero(cx: &mut TestAppContext) {
    const COUNTS: [&str; 4] = [
        "home-health",
        "home-coverage",
        "kubernetes-versions",
        "cross-cluster-problem-status",
    ];
    let dir = tempfile::tempdir().unwrap();
    let t = open_home(cx, dir.path(), 1).await;
    open_set_of(cx, &t, &[]);
    for id in COUNTS {
        assert_eq!(t.label(cx, id), None, "{id}");
    }
    let note = t.label(cx, "home-set-not-watched").expect("says so");
    assert!(note.contains("None of this set's 6 clusters"), "{note}");

    // Read in full, with no problem.
    t.workspace.update(cx, |ws, cx| {
        let mut cards = ws.home.cards.clone();
        let new = cards.iter_mut().find(|c| c.cluster() == "new").unwrap();
        new.card.problems = Some(Vec::new().into());
        ws.show_home_cards_for_test(cards, cx);
    });
    open_set_of(cx, &t, &["new"]);
    assert_eq!(t.label(cx, "home-set-not-watched"), None);
    assert_eq!(
        COUNTS.map(|id| t.label(cx, id)),
        [
            Some("0 critical · 0 warnings · 5 not watched".to_owned()),
            Some("1 watched · 1 fully checked · 5 not watched".to_owned()),
            t.label(cx, "kubernetes-versions"),
            Some("No problems found. 5 clusters in this set are not watched.".to_owned()),
        ]
    );
    untouched(cx, &t);
}

// A large set that leaves a watched cluster out has a list of its own: built once, kept across
// draws, and never shown for other members or other cards.
#[gpui_kit::test]
async fn a_large_sets_problem_list_is_built_once_per_change(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_home(cx, dir.path(), 1).await;
    let builds = |cx: &mut TestAppContext| {
        t.workspace
            .read_with(cx, |ws, _| ws.home.scoped_builds.get())
    };
    let counts = |cx: &mut TestAppContext| {
        t.workspace
            .read_with(cx, |ws, cx| ws.home_view(cx).problems.problem_counts())
    };
    open_large_set(cx, &t, "new");
    let built = builds(cx);
    assert!(built > 0);
    for _ in 0..3 {
        t.workspace.update(cx, |_, cx| cx.notify());
        settle(cx, &t);
        assert_eq!(counts(cx), (1, 1));
    }
    assert_eq!(builds(cx), built, "a redraw builds nothing");

    // Other members, under the same name.
    open_large_set(cx, &t, "part");
    assert_eq!(counts(cx), (0, 0));
    assert_eq!(builds(cx), built + 1);
    open_large_set(cx, &t, "new");
    assert_eq!(counts(cx), (1, 1));
    let built = builds(cx);

    // Another read of the same clusters.
    t.workspace.update(cx, |ws, cx| {
        let mut cards = ws.home.cards.clone();
        let part = cards.iter_mut().find(|c| c.cluster() == "part").unwrap();
        part.card.problems = Some(problems(3).into());
        ws.show_home_cards_for_test(cards, cx);
    });
    settle(cx, &t);
    assert_eq!(counts(cx), (3, 1));
    assert_eq!(builds(cx), built + 1);

    // A card no longer its cluster's takes its problems with it.
    t.workspace.update(cx, |ws, _| {
        let at = ws.home.cards.iter().position(|c| c.cluster() == "part");
        ws.home.cards[at.unwrap()].status = KeepWatching::SignInNeeded;
    });
    assert_eq!(counts(cx), (0, 0));
    untouched(cx, &t);
}

// The read behind Home's cards builds the set's list with them, off the UI thread.
#[gpui_kit::test]
async fn reading_the_cards_builds_the_large_sets_list_with_them(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_home(cx, dir.path(), 1).await;
    open_large_set(cx, &t, "new");
    let read = t.workspace.update(cx, |ws, cx| {
        ws.home.frozen = false;
        ws.refresh_home(cx);
        ws.home.cards_read
    });
    settle(cx, &t);
    let (now, builds) = t.workspace.read_with(cx, |ws, _| {
        (ws.home.cards_read, ws.home.scoped_builds.get())
    });
    assert!(now > read, "the cards were read");
    t.workspace.update(cx, |ws, cx| ws.refresh_home(cx));
    settle(cx, &t);
    t.workspace.read_with(cx, |ws, cx| {
        assert!(ws.home.cards_read > now, "and again");
        assert_eq!(ws.home_view(cx).problems.problem_counts(), (0, 0));
        assert_eq!(ws.home.scoped_builds.get(), builds, "built with the cards");
    });
    untouched(cx, &t);
}
