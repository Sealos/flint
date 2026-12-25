//! User paths for the shared Home and set dashboard problem list.

use std::sync::Arc;

use flint_core::problem_list::MAX_PROBLEM_ROWS;
use flint_core::problems::{
    Problem, ProblemId, ProblemKind, ProblemOwner, ProblemReason, ProblemSubject, WorkloadKind,
};
use flint_core::telemetry::{Availability, ClusterTelemetry, KindCheck, WatchedKind};
use gpui_kit::component::{ActiveTheme as _, v_flex};
use gpui_kit::test::TestWindowExt as _;
use gpui_kit::{
    AnyWindowHandle, AppContext as _, Context, Entity, FocusHandle, InteractiveElement as _,
    IntoElement, ParentElement as _, Render, TestAppContext, Window, WindowOptions,
};
use jiff::Timestamp;

use super::super::super::focus::link_focus;
use super::super::super::switcher_model::tests::thread_cpu_time;
use super::super::cluster_card::{self, ClusterCard, ClusterRead};
use super::{CrossClusterProblems, OpenCrossClusterProblem, OpenObject, registry};

fn at(seconds: i64) -> Timestamp {
    Timestamp::from_second(seconds).unwrap()
}

fn crash(cluster: &str, pod: &str, since: i64, owner: Option<&str>) -> Problem {
    Problem {
        id: ProblemId {
            cluster: cluster.into(),
            kind: ProblemKind::CrashLoop,
            subject: ProblemSubject::Container {
                namespace: "demo".into(),
                pod: pod.into(),
                pod_uid: None,
                container: "app".into(),
            },
        },
        owner: owner.map(|name| ProblemOwner::workload(WorkloadKind::Deployment, name)),
        owner_known: true,
        configured_hold_down: None,
        affected: 0,
        reason: Some(ProblemReason::CrashLoopBackOff),
        since: Some(at(since)),
        detail: None,
    }
}

fn card(cluster: &str, problems: Vec<Problem>, settling: Vec<ProblemId>) -> ClusterCard {
    let mut telemetry =
        ClusterTelemetry::for_tests(Availability::Checked, Default::default(), false);
    let snapshot = Arc::make_mut(&mut telemetry.snapshot);
    snapshot.cluster = cluster.into();
    snapshot.problems = problems.into();
    snapshot.settling = settling;
    snapshot.unchecked.clear();
    for (_, check) in &mut snapshot.kinds {
        *check = KindCheck::Current;
    }
    snapshot.recount_problems();
    snapshot.recount_problems();
    cluster_card::card(
        ClusterRead {
            definition: 7,
            fingerprint: 7,
            cluster: cluster.into(),
            shown: cluster.into(),
            tag: None,
            blocked: None,
            telemetry: Some(telemetry),
            server: format!("https://{cluster}"),
            thresholds: Default::default(),
        },
        at(180),
    )
}

struct TestDashboard {
    problems: CrossClusterProblems,
    focus: FocusHandle,
    opened: Vec<OpenObject>,
    recorded: Vec<registry::RecordObject>,
    menus: Vec<String>,
}

impl Render for TestDashboard {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        link_focus(v_flex().id("test-dashboard"), &self.focus)
            .track_focus(&self.focus)
            .on_action(
                cx.listener(|this, action: &registry::ToggleProblemGroup, window, cx| {
                    if let Some(header) = this.problems.toggle_group(&action.row, window, cx) {
                        window.focus(&header, cx);
                    }
                    cx.notify();
                }),
            )
            .on_action(cx.listener(|this, action: &OpenCrossClusterProblem, _, _| {
                this.opened.push(action.object.clone());
            }))
            .on_action(cx.listener(|this, action: &registry::RecordObject, _, _| {
                this.recorded.push(action.clone());
            }))
            .on_action(
                cx.listener(|this, action: &registry::ShowProblemRowMenu, _, _| {
                    this.menus.push(action.row.clone());
                }),
            )
            .child(self.problems.render(&self.focus, cx.theme()))
    }
}

fn open(
    cx: &mut TestAppContext,
    problems: CrossClusterProblems,
) -> (AnyWindowHandle, Entity<TestDashboard>) {
    cx.update(|cx| {
        gpui_kit::init(cx);
        registry::init(cx);
        gpui_kit::open_window(WindowOptions::default(), cx, |window, cx| {
            cx.new(|cx| {
                let focus = cx.focus_handle();
                window.focus(&focus, cx);
                TestDashboard {
                    problems,
                    focus,
                    opened: Vec::new(),
                    recorded: Vec::new(),
                    menus: Vec::new(),
                }
            })
        })
        .unwrap()
    })
}

fn example() -> CrossClusterProblems {
    let west = card("west", vec![crash("west", "solo", 60, None)], vec![]);
    let east = card(
        "east",
        vec![
            crash("east", "web-1", 100, Some("web")),
            crash("east", "web-2", 120, Some("web")),
        ],
        vec![],
    );
    CrossClusterProblems::build([("west", Some(&west)), ("east", Some(&east))], at(180))
}

// covers UP-128
#[gpui_kit::test]
fn renders_the_cluster_object_summary_reason_age_and_group_count(cx: &mut TestAppContext) {
    let problems = example();
    let state = problems.view_state();
    let (first, second) = (problems.row_id(0), problems.row_id(1));
    let (window, _) = open(cx, problems);
    cx.update_window(window, |_, window, cx| {
        window.render_frame(cx);
        let row = window
            .try_find(first.clone())
            .expect("first problem is drawn");
        let label = row.label().expect("the row has an accessible label");
        for text in [
            "east",
            "Deployment demo/web",
            state.rows[0].summary,
            "CrashLoopBackOff",
            "1m",
            "2 problems",
        ] {
            assert!(label.contains(text), "{label}");
        }
        assert!(window.try_find(second.clone()).is_some());
    })
    .unwrap();
}

// covers UP-128
#[test]
fn caps_rows_shows_the_total_and_excludes_settling_problems() {
    let mut held = crash("east", "settling", 100, None);
    held.id.kind = ProblemKind::WorkloadShort;
    held.id.subject = ProblemSubject::Workload {
        kind: WorkloadKind::StatefulSet,
        namespace: "demo".into(),
        name: "settling".into(),
        uid: None,
    };
    assert!(held.hold_down().is_some());
    let settling = vec![held.id.clone()];
    let mut east_problems = vec![held];
    east_problems
        .extend((0..MAX_PROBLEM_ROWS as i64).map(|n| crash("east", &format!("pod-{n}"), n, None)));
    let east = card("east", east_problems, settling);
    let mut warning = crash("west", "new-warning", 170, None);
    warning.id.kind = ProblemKind::OomKilled;
    warning.reason = Some(ProblemReason::OomKilled);
    let west = card("west", vec![warning], vec![]);
    let state =
        CrossClusterProblems::build([("east", Some(&east)), ("west", Some(&west))], at(180))
            .view_state();
    assert_eq!(state.total, MAX_PROBLEM_ROWS + 1);
    assert_eq!(state.rows.len(), MAX_PROBLEM_ROWS);
    assert_eq!(state.status, "Showing 20 of 21 problem rows.");
    for (rank, row) in state.rows.iter().enumerate() {
        assert_eq!(
            row.object,
            format!("Pod demo/pod-{} (app)", MAX_PROBLEM_ROWS - 1 - rank)
        );
    }
}

// covers UP-128
#[gpui_kit::test]
fn a_list_with_everything_suppressed_says_so_and_offers_to_show_it(cx: &mut TestAppContext) {
    let mut west = card("west", vec![], vec![]);
    let clear = CrossClusterProblems::build([("west", Some(&west))], at(180));
    assert_eq!(clear.status(), "No problems found.");
    west.suppressed = 2;
    let mut east = card("east", vec![], vec![]);
    east.suppressed = 1;
    let cards = [("west", Some(&west)), ("east", Some(&east))];
    let hidden = CrossClusterProblems::build(cards, at(180));
    assert_eq!(hidden.status(), "No problems found (3 suppressed).");
    assert_eq!(hidden.suppressed(), 3);

    let mut mixed = card("mixed", vec![crash("mixed", "solo", 60, None)], vec![]);
    mixed.suppressed = 1;
    let mixed = CrossClusterProblems::build([("mixed", Some(&mixed))], at(180));
    assert_eq!(mixed.status(), "1 problem row (1 suppressed).");

    const BUTTON: &str = "cross-cluster-problems-suppressed";
    for (problems, offered) in [(clear, false), (hidden, true)] {
        let (window, _) = open(cx, problems);
        cx.update_window(window, |_, window, cx| {
            window.render_frame(cx);
            assert_eq!(window.try_find(BUTTON).is_some(), offered);
        })
        .unwrap();
    }
}

#[test]
fn home_explains_why_no_watched_cluster_has_problem_data() {
    use crate::ui::home::FleetCoverage as Coverage;

    let status = |coverage: Coverage| {
        let clusters = ["west", "east", "north", "south", "central"];
        CrossClusterProblems::build(
            clusters
                .into_iter()
                .take(coverage.watched)
                .map(|name| (name, None)),
            at(180),
        )
        .with_home_coverage(coverage)
        .status()
    };
    let names = |list: &[&str]| list.iter().map(|name| (*name).to_owned()).collect();
    assert_eq!(
        status(Coverage {
            watched: 2,
            starting: 2,
            ..Default::default()
        }),
        "No watched cluster has been read yet."
    );
    assert_eq!(
        status(Coverage {
            watched: 1,
            sign_in: 1,
            sign_in_names: names(&["n-prod"]),
            ..Default::default()
        }),
        "Sign in to n-prod to check its problems."
    );
    assert_eq!(
        status(Coverage {
            watched: 4,
            sign_in: 2,
            sign_in_names: names(&["a", "b"]),
            starting: 2,
            ..Default::default()
        }),
        "Sign in to a and b to check their problems. 2 clusters are still starting."
    );
    assert_eq!(
        status(Coverage {
            watched: 3,
            sign_in: 3,
            sign_in_names: names(&["a", "b", "c"]),
            ..Default::default()
        }),
        "Sign in to a, b and c to check their problems."
    );
    assert_eq!(
        status(Coverage {
            watched: 5,
            sign_in: 5,
            sign_in_names: names(&["a", "b", "c", "d", "e"]),
            ..Default::default()
        }),
        "Sign in to a, b, c and 2 more to check their problems."
    );
    assert_eq!(
        status(Coverage {
            watched: 2,
            sign_in: 1,
            sign_in_names: names(&["west"]),
            unavailable: 1,
            ..Default::default()
        }),
        "Sign in to west to check its problems. 1 cluster is unavailable."
    );
    assert_eq!(
        status(Coverage {
            watched: 2,
            unavailable: 2,
            ..Default::default()
        }),
        "2 clusters are unavailable."
    );
    assert_eq!(
        status(Coverage {
            watched: 2,
            partial: 2,
            ..Default::default()
        }),
        "2 clusters were only partly checked."
    );
}

// covers UP-128
#[gpui_kit::test]
fn names_uncovered_clusters_and_qualifies_an_empty_list(cx: &mut TestAppContext) {
    let east = card("east", vec![], vec![]);
    let none = CrossClusterProblems::build([("west", None)], at(180));
    assert_eq!(none.status(), "Problem data is unavailable.");
    let problems = CrossClusterProblems::build([("east", Some(&east)), ("west", None)], at(180));
    let (window, _) = open(cx, problems);
    cx.update_window(window, |_, window, cx| {
        window.render_frame(cx);
        let coverage = window.try_find("cross-cluster-problem-coverage").unwrap();
        assert_eq!(coverage.label(), Some("Not covered: west"));
        let status = window.try_find("cross-cluster-problem-status").unwrap();
        assert_eq!(
            status.label(),
            Some("No problems in what could be checked.")
        );
    })
    .unwrap();
}

// covers UP-128
#[gpui_kit::test]
fn clicks_open_the_object_and_the_group_owner_on_their_pinned_servers(cx: &mut TestAppContext) {
    let problems = example();
    let (first, second) = (problems.row_id(0), problems.row_id(1));
    let (window, view) = open(cx, problems);
    cx.update_window(window, |_, window, cx| {
        window.render_frame(cx);
        window.click(second, cx);
        window.click(first, cx);
    })
    .unwrap();
    view.read_with(cx, |view, _| {
        assert_eq!(
            view.opened,
            [
                OpenObject {
                    kind: "pods".into(),
                    namespace: Some("demo".into()),
                    name: "solo".into(),
                    cluster: Some("west".into()),
                    server: Some("https://west".into())
                },
                OpenObject {
                    kind: "Deployment.apps".into(),
                    namespace: Some("demo".into()),
                    name: "web".into(),
                    cluster: Some("east".into()),
                    server: Some("https://east".into())
                },
            ]
        );
    });
}

// covers UP-128
#[gpui_kit::test]
fn down_and_up_move_between_problem_rows_and_enter_opens(cx: &mut TestAppContext) {
    let (window, view) = open(cx, example());
    cx.update_window(window, |_, window, cx| {
        window.render_frame(cx);
        for key in ["down", "down", "enter", "up", "enter"] {
            window.press(key, cx);
            window.render_frame(cx);
        }
    })
    .unwrap();
    view.read_with(cx, |view, _| {
        assert_eq!(
            view.opened
                .iter()
                .map(|object| object.name.as_str())
                .collect::<Vec<_>>(),
            ["solo", "web"]
        );
    });
}

// covers UP-128
#[gpui_kit::test]
fn focus_stays_with_its_problem_when_the_list_refreshes(cx: &mut TestAppContext) {
    let (window, view) = open(cx, example());
    cx.update_window(window, |_, window, cx| {
        window.render_frame(cx);
        for key in ["down", "down"] {
            window.press(key, cx);
            window.render_frame(cx);
        }
    })
    .unwrap();
    // The focused problem clears and another takes its rank.
    let west = card("west", vec![crash("west", "other", 60, None)], vec![]);
    let east = card(
        "east",
        vec![
            crash("east", "web-1", 100, Some("web")),
            crash("east", "web-2", 120, Some("web")),
        ],
        vec![],
    );
    view.update(cx, |view, cx| {
        view.problems =
            CrossClusterProblems::build([("west", Some(&west)), ("east", Some(&east))], at(180));
        cx.notify();
    });
    cx.update_window(window, |_, window, cx| {
        window.render_frame(cx);
        window.press("enter", cx);
    })
    .unwrap();
    view.read_with(cx, |view, _| {
        assert!(view.opened.is_empty(), "{:?}", view.opened)
    });
}

// covers UP-128
#[gpui_kit::test]
fn a_cluster_stays_covered_when_its_last_problem_clears() {
    let only_deployments = |problems| {
        let mut telemetry =
            ClusterTelemetry::for_tests(Availability::Partial, Default::default(), false);
        let snapshot = Arc::make_mut(&mut telemetry.snapshot);
        snapshot.problems = problems;
        for (kind, check) in &mut snapshot.kinds {
            *check = if *kind == WatchedKind::Deployments {
                KindCheck::Current
            } else {
                KindCheck::Starting
            };
        }
        snapshot.recount_problems();
        cluster_card::card(
            ClusterRead {
                definition: 0,
                fingerprint: 0,
                cluster: "east".into(),
                shown: "east".into(),
                tag: None,
                blocked: None,
                telemetry: Some(telemetry),
                server: "https://east".into(),
                thresholds: Default::default(),
            },
            at(180),
        )
    };
    let cleared = only_deployments(Vec::new().into());
    let list = CrossClusterProblems::build([("east", Some(&cleared))], at(180));
    assert!(list.view_state().not_covered.is_empty());
    let state = list.view_state();
    assert_eq!(state.status, "No problems in what could be checked.");
    assert_eq!(state.partial, ["east"]);
}

// covers UP-128
#[test]
fn no_problems_found_only_when_every_cluster_was_fully_checked() {
    let east = card("east", vec![], vec![]);
    let west = card("west", vec![], vec![]);
    let all = CrossClusterProblems::build([("east", Some(&east)), ("west", Some(&west))], at(180));
    let state = all.view_state();
    assert_eq!(state.status, "No problems found.");
    assert!(state.partial.is_empty() && state.not_covered.is_empty());
    // One cluster with no data: the empty list says what was checked, and names the other.
    let gap = CrossClusterProblems::build([("east", Some(&east)), ("west", None)], at(180));
    let state = gap.view_state();
    assert_eq!(state.status, "No problems in what could be checked.");
    assert_eq!(state.not_covered, ["west"]);
}

#[test]
fn only_starting_gaps_are_muted() {
    use cluster_card::CardState;
    let live = card("live", vec![], vec![]);
    let mut new = card("new", vec![], vec![]);
    new.take_down(CardState::Waiting);
    let list = |other: &ClusterCard| {
        CrossClusterProblems::build(
            [
                ("live", Some(&live)),
                ("new", Some(&new)),
                ("other", Some(other)),
            ],
            at(180),
        )
    };
    let mut other = card("other", vec![], vec![]);
    other.problems = None;
    other.carried = true;
    assert!(list(&other).only_starting);
    other.take_down(CardState::Unavailable("timed out".into()));
    assert!(!list(&other).only_starting);
    other.take_down(CardState::Blocked("sign in".into()));
    assert!(!list(&other).only_starting);
}

// covers UP-128
#[test]
fn coverage_uses_card_names_and_the_watched_name_until_a_card_arrives() {
    let prod = "arn:aws:eks:eu-west-1:123456789012:cluster/payments";
    let qa = "arn:aws:eks:eu-west-1:123456789012:cluster/qa";
    let names = flint_core::display::ClusterNames::new([prod, qa], &Default::default());
    let mut missing = card(prod, vec![], vec![]);
    missing.shown = "t-prod".into();
    missing.problems = None;
    let problems = CrossClusterProblems::build_with_names(
        [(prod, Some(&missing)), (qa, None)],
        at(180),
        &names,
    );
    assert_eq!(
        problems.not_covered.text.as_deref(),
        Some("Not covered: t-prod, qa")
    );
    assert_eq!(problems.view_state().not_covered, [prod, qa]);
}

// covers UP-128
#[gpui_kit::test]
fn a_partly_read_cluster_is_named_beside_the_list(cx: &mut TestAppContext) {
    let mut partial = card("east", vec![], vec![]);
    partial.shown = "t-qa".into();
    partial.state = cluster_card::CardState::Partial("Pods could not be read.".into());
    let west = card("west", vec![crash("west", "web", 100, None)], vec![]);
    let problems =
        CrossClusterProblems::build([("east", Some(&partial)), ("west", Some(&west))], at(180));
    assert_eq!(problems.view_state().partial, ["east"]);
    let (window, _) = open(cx, problems);
    cx.update_window(window, |_, window, cx| {
        window.render_frame(cx);
        let partly = window.try_find("cross-cluster-problem-partial").unwrap();
        assert_eq!(partly.label(), Some("Partly checked: t-qa"));
    })
    .unwrap();
}

// covers UP-128
#[test]
fn a_list_past_the_cap_shows_every_row_only_where_it_is_expandable() {
    let many = card(
        "east",
        (0..MAX_PROBLEM_ROWS as i64 + 3)
            .map(|n| crash("east", &format!("pod-{n}"), n, None))
            .collect(),
        vec![],
    );
    let build = || CrossClusterProblems::build([("east", Some(&many))], at(180));
    // A list that does not offer more stays at the cap, whatever its flag says.
    let capped = build().view_state();
    assert_eq!(capped.rows.len(), MAX_PROBLEM_ROWS);
    assert_eq!(capped.total, MAX_PROBLEM_ROWS + 3);
    assert_eq!(capped.status, "Showing 20 of 23 problem rows.");
    let offered = build().expandable(false).view_state();
    assert_eq!(offered.rows.len(), MAX_PROBLEM_ROWS);
    assert!(!offered.expanded);
    let all = build().expandable(true).view_state();
    assert_eq!(all.rows.len(), MAX_PROBLEM_ROWS + 3);
    assert!(all.expanded);
    assert_eq!(all.status, "23 problem rows.");
    // A row past the cap opens only once it is shown.
    let hidden = build().expandable(false);
    let last = build().expandable(true).rows.pop().unwrap();
    let action = OpenCrossClusterProblem {
        object: last.open,
        feed: last.feed,
    };
    assert!(!hidden.contains(&action));
    assert!(build().expandable(true).contains(&action));
}

fn crash_of(namespace: &str, pod: &str, container: &str) -> Problem {
    let mut problem = crash("east", pod, 100, None);
    problem.id.subject = ProblemSubject::Container {
        namespace: namespace.into(),
        pod: pod.into(),
        pod_uid: None,
        container: container.into(),
    };
    problem
}

// covers UP-128
#[test]
fn row_ids_stay_apart_whatever_the_names_hold() {
    let east = card(
        "east",
        vec![
            crash_of("team-a", "web", "app"),
            crash_of("team", "a-web", "app"),
            crash_of("ops", "web-api", "app"),
            crash_of("ops-web", "api", "app"),
            crash_of("demo", "bare", "app"),
            crash_of("demo", "bare", "sidecar"),
        ],
        vec![],
    );
    let list = CrossClusterProblems::build([("east", Some(&east))], at(180));
    let ids: std::collections::HashSet<_> = list
        .view_state()
        .rows
        .into_iter()
        .map(|row| row.id)
        .collect();
    assert_eq!(ids.len(), 6, "{ids:?}");
}

// covers UP-128
#[test]
fn a_cluster_with_unverified_alerts_is_not_called_fully_checked() {
    let mut east = card("east", vec![], vec![]);
    east.complete = false;
    let list = CrossClusterProblems::build([("east", Some(&east))], at(180));
    let state = list.view_state();
    assert_eq!(state.partial, ["east"]);
    assert_eq!(state.status, "No problems in what could be checked.");
}

// covers UP-103: a workload with problem rows on several clusters is one group, each cluster once,
// with the server and feed its row was read from; a row about one pod, or a workload with rows on
// one cluster only, makes none.
#[test]
fn a_workload_with_rows_on_several_clusters_is_one_group() {
    let crashing = |cluster: &str, owner: &str| {
        vec![
            crash(cluster, &format!("{owner}-1"), 100, Some(owner)),
            crash(cluster, &format!("{owner}-2"), 110, Some(owner)),
        ]
    };
    let cards = [
        card("a", crashing("a", "web"), vec![]),
        card("b", crashing("b", "web"), vec![]),
        card("c", vec![crash("c", "lone", 100, None)], vec![]),
        card("d", crashing("d", "api"), vec![]),
    ];
    let list = CrossClusterProblems::build(
        cards.iter().map(|card| (card.cluster.as_str(), Some(card))),
        at(180),
    );
    let groups = list.workload_groups();
    assert_eq!(groups.len(), 1, "{groups:?}");
    // One on a single cluster is no group, and is found when asked for by name.
    let mut api = groups[0].workload.clone();
    api.name = "api".to_owned();
    let on = list.workload_on(&api);
    assert_eq!(on.len(), 1);
    assert_eq!(on[0].cluster, "d");
    assert_eq!(list.workload_on(&groups[0].workload), groups[0].on);
    let group = &groups[0];
    assert_eq!(group.workload.label(), "Deployment demo/web");
    assert_eq!(group.workload.plural(), "deployments");
    let mut on: Vec<(&str, Option<&str>)> = group
        .on
        .iter()
        .map(|on| (on.cluster.as_str(), on.server.as_deref()))
        .collect();
    on.sort_unstable();
    assert_eq!(on, [("a", Some("https://a")), ("b", Some("https://b"))]);
    assert!(group.on.iter().all(|on| on.feed.is_some()));
    assert!(
        group.on.iter().all(|on| on.uid.is_none()),
        "no row says one"
    );
}

/// A short-replicas problem on the Deployment `name` itself, with `uid` if known.
fn short(cluster: &str, name: &str, uid: Option<&str>, since: i64) -> Problem {
    Problem {
        id: ProblemId {
            cluster: cluster.into(),
            kind: ProblemKind::WorkloadShort,
            subject: ProblemSubject::Workload {
                kind: WorkloadKind::Deployment,
                namespace: "demo".into(),
                name: name.into(),
                uid: uid.map(Into::into),
            },
        },
        owner: None,
        owner_known: true,
        configured_hold_down: None,
        affected: 0,
        reason: None,
        since: Some(at(since)),
        detail: None,
    }
}

// #1344: the header only expands. Each ordinary row retains its own keyboard actions.
#[gpui_kit::test]
fn expanding_a_problem_keeps_actions_on_each_member(cx: &mut TestAppContext) {
    let a = card("a", vec![short("a", "web", Some("uid-a"), 120)], vec![]);
    let b = card("b", vec![short("b", "web", Some("uid-b"), 100)], vec![]);
    let build =
        || CrossClusterProblems::build([("a", Some(&a)), ("b", Some(&b)), ("c", None)], at(180));
    let problems = cx.update(|cx| build().with_focus(&CrossClusterProblems::default(), cx));
    let state = problems.view_state();
    assert_eq!(state.total, 1);
    assert_eq!(state.rows[0].object, "Deployment demo/web");
    assert!(
        state.rows[0]
            .description
            .contains("on 2 of 3 watched clusters")
    );
    let (first, second) = (problems.row_id(0), problems.row_id(1));
    assert!(problems.row_target(&first).is_none());
    let (window, view) = open(cx, problems);
    cx.update_window(window, |_, window, cx| {
        window.render_frame(cx);
        for key in [
            "down",
            "enter",
            "down",
            "shift-f10",
            "down",
            "shift-f10",
            "r",
            "enter",
        ] {
            window.press(key, cx);
            window.render_frame(cx);
        }
    })
    .unwrap();
    cx.update_window(window, |_, window, cx| {
        let view = view.read(cx);
        assert_eq!(view.menus, [first, second.clone()]);
        assert_eq!(view.opened.len(), 1);
        assert_eq!(view.opened[0].cluster.as_deref(), Some("b"));
        assert_eq!(view.recorded[0].uid, "uid-b");
        assert_eq!(view.recorded[0].server, "https://b");
        let mut refreshed = build().keep_focus_of(&view.problems);
        let target = refreshed.row_target(&second).unwrap();
        assert_eq!(target.read.unwrap().server, "https://b");
        assert_eq!(target.alert.cluster.as_ref(), "b");
        assert!(refreshed.contains(&target.open));
        let _ = refreshed.toggle_group(&state.rows[0].id, window, cx);
        assert!(refreshed.row_target(&second).is_none());
        assert!(!refreshed.contains(&target.open));
    })
    .unwrap();
}

// A workload's logs across clusters cover every cluster with a row for it (#1345), drawn or not:
// in a collapsed group, or under another kind of problem.
#[test]
fn the_reads_of_a_workload_include_rows_not_drawn() {
    let a = card("a", vec![short("a", "web", None, 120)], vec![]);
    let b = card("b", vec![short("b", "web", None, 100)], vec![]);
    let c = card(
        "c",
        vec![
            crash("c", "web-1", 100, Some("web")),
            crash("c", "web-2", 100, Some("web")),
        ],
        vec![],
    );
    let problems =
        CrossClusterProblems::build([("a", Some(&a)), ("b", Some(&b)), ("c", Some(&c))], at(180));
    let drawn = problems.row_ids();
    assert_eq!(drawn.len(), 1, "a and b are in a collapsed group");
    let subject = problems.row_target(&drawn[0]).unwrap().logs.unwrap();
    let mut reads: Vec<_> = problems
        .reads_of(&subject)
        .map(|(cluster, read)| (cluster, read.expect("what it was read on").server))
        .collect();
    reads.sort();
    let read = |cluster: &str| (cluster.to_owned(), format!("https://{cluster}"));
    assert_eq!(reads, [read("a"), read("b"), read("c")]);
}

#[gpui_kit::test]
fn clicking_to_collapse_a_group_returns_member_focus_to_its_header(cx: &mut TestAppContext) {
    let a = card("a", vec![short("a", "web", None, 120)], vec![]);
    let b = card("b", vec![short("b", "web", None, 100)], vec![]);
    let problems = cx.update(|cx| {
        CrossClusterProblems::build([("a", Some(&a)), ("b", Some(&b))], at(180))
            .with_focus(&CrossClusterProblems::default(), cx)
    });
    let header = problems.entries[0].header().unwrap();
    let id = gpui_kit::SharedString::from(header.id.clone());
    let handle = header.handle.clone().unwrap();
    let member = problems.handle_for_test(header.members[0]);
    let member_id = problems.row_id(header.members[0]);
    let (window, view) = open(cx, problems);
    cx.update_window(window, |_, window, cx| {
        window.render_frame(cx);
        for key in ["down", "enter", "down"] {
            window.press(key, cx);
            window.render_frame(cx);
        }
        assert!(member.is_focused(window));
        window.click(id, cx);
        window.render_frame(cx);
        assert!(window.try_find(member_id).is_none());
        assert!(handle.is_focused(window));
        assert!(view.read(cx).focus.contains_focused(window, cx));
    })
    .unwrap();
}

// covers UP-103: each cluster of a group carries the workload's uid where one of its rows says
// it, even when its first row is about the workload's pods, so a fleet action from Home binds
// that cluster's review to it.
#[test]
fn a_group_carries_each_clusters_workload_uid() {
    let cards = [
        card("a", vec![short("a", "web", Some("uid-a"), 100)], vec![]),
        card(
            "b",
            vec![
                crash("b", "web-1", 170, Some("web")),
                crash("b", "web-2", 170, Some("web")),
                short("b", "web", Some("uid-b"), 100),
            ],
            vec![],
        ),
        card("c", vec![short("c", "web", None, 100)], vec![]),
    ];
    let list = CrossClusterProblems::build(
        cards.iter().map(|card| (card.cluster.as_str(), Some(card))),
        at(180),
    );
    let groups = list.workload_groups();
    assert_eq!(groups.len(), 1, "{groups:?}");
    let mut uids: Vec<(&str, Option<&str>)> = groups[0]
        .on
        .iter()
        .map(|on| (on.cluster.as_str(), on.uid.as_deref()))
        .collect();
    uids.sort_unstable();
    assert_eq!(
        uids,
        [("a", Some("uid-a")), ("b", Some("uid-b")), ("c", None)]
    );
}

/// The CPU time that building and grouping `each` problems on each of 5 clusters takes.
fn grouping_time(each: usize) -> std::time::Duration {
    let cards: Vec<ClusterCard> = ["a", "b", "c", "d", "e"]
        .iter()
        .map(|cluster| {
            let problems = (0..each)
                .map(|i| short(cluster, &format!("web-{i}"), None, 100))
                .collect();
            card(cluster, problems, vec![])
        })
        .collect();
    let started = thread_cpu_time();
    let list = CrossClusterProblems::build(
        cards.iter().map(|card| (card.cluster.as_str(), Some(card))),
        at(180),
    );
    let groups = list.workload_groups();
    let took = thread_cpu_time() - started;
    assert_eq!(groups.len(), each);
    assert!(groups.iter().all(|group| group.on.len() == 5));
    let again = list.workload_groups();
    assert!(std::ptr::eq(groups, again), "not worked out again");
    took
}

// covers UP-103: grouping a long list by workload is one pass, worked out when the list is
// built, and asking again costs nothing. Two sizes are compared instead of setting a time limit,
// which a busy runner exceeds.
#[test]
fn grouping_a_long_problem_list_is_linear_and_built_once() {
    const RUNS: usize = 3;
    const MOST_RUNS: usize = 10;
    // Four times the rows take about 4 times as long, and 16 times if each looked at all others.
    const MOST: f64 = 8.0;
    // The sizes take turns and each keeps its fastest run. Growth over the limit is measured
    // again: load passes, a slow lookup stays.
    let mut fastest = [std::time::Duration::MAX; 2];
    let mut growth = f64::MAX;
    let mut runs = 0;
    while runs < RUNS || (runs < MOST_RUNS && growth >= MOST) {
        for (fastest, each) in fastest.iter_mut().zip([2_500, 10_000]) {
            *fastest = grouping_time(each).min(*fastest);
        }
        growth = fastest[1].as_secs_f64() / fastest[0].as_secs_f64();
        runs += 1;
    }
    eprintln!("grouping: {fastest:?}, growth {growth:.1} in {runs} runs");
    assert!(growth < MOST, "{fastest:?}: {growth:.1} times");
}

// covers UP-110, #1200: a row grouping several pods under a Job or a bare ReplicaSet names that
// owner by name only, so it offers no Record: a recording by name would follow whatever takes the
// name next. A pod alone, whose uid the row says, records that pod, bound to the server, the
// definition and the whole definition its card was read from, and to its uid.
#[test]
fn only_an_object_the_row_read_with_its_uid_is_recorded() {
    let owned = |cluster: &str, pod: &str, group: &str, kind: &str, name: &str| Problem {
        owner: Some(ProblemOwner {
            group: group.into(),
            kind: kind.into(),
            name: name.into(),
        }),
        ..crash(cluster, pod, 100, None)
    };
    let with_uid = |pod: &str, uid: Option<&str>| {
        let mut problem = crash("jobs", pod, 100, None);
        problem.id.subject = ProblemSubject::Container {
            namespace: "demo".into(),
            pod: pod.into(),
            pod_uid: uid.map(Into::into),
            container: "app".into(),
        };
        problem
    };
    let jobs = card(
        "jobs",
        vec![
            owned("jobs", "nightly-a", "batch", "Job", "nightly"),
            owned("jobs", "nightly-b", "batch", "Job", "nightly"),
            owned("jobs", "rs-a", "apps", "ReplicaSet", "bare-rs"),
            owned("jobs", "rs-b", "apps", "ReplicaSet", "bare-rs"),
            with_uid("solo", Some("uid-solo")),
            with_uid("unknown", None),
        ],
        vec![],
    );
    let list = CrossClusterProblems::build([("jobs", Some(&jobs))], at(180));

    let recorded: Vec<&registry::RecordObject> = list
        .rows
        .iter()
        .filter_map(|row| row.record.as_ref())
        .collect();
    assert_eq!(
        recorded,
        [&registry::RecordObject {
            cluster: "jobs".into(),
            server: "https://jobs".into(),
            definition: 7,
            fingerprint: 7,
            kind: "Pod".into(),
            namespace: "demo".into(),
            name: "solo".into(),
            uid: "uid-solo".into(),
        }]
    );
}

// A card read before its context's definition was known offers no Record: it could not be
// bound to the connection it was read on.
#[test]
fn a_card_of_an_unknown_definition_records_nothing() {
    let solo = || {
        let mut problem = crash("west", "solo", 60, None);
        problem.id.subject = ProblemSubject::Container {
            namespace: "demo".into(),
            pod: "solo".into(),
            pod_uid: Some("uid-solo".into()),
            container: "app".into(),
        };
        problem
    };
    let known = card("west", vec![solo()], vec![]);
    let list = CrossClusterProblems::build([("west", Some(&known))], at(180));
    assert!(list.rows.iter().all(|row| row.record.is_some()));
    // Neither without the definition, nor without the whole definition's fingerprint.
    for unknown in [
        |card: &mut ClusterCard| card.definition = 0,
        |card: &mut ClusterCard| card.fingerprint = 0,
    ] {
        let mut west = card("west", vec![solo()], vec![]);
        unknown(&mut west);
        let list = CrossClusterProblems::build([("west", Some(&west))], at(180));
        assert!(list.rows.iter().all(|row| row.record.is_none()));
    }
}

// #1302: a focused problem row that can be recorded offers Record Focused Problem and starts
// recording on R; a row without Record offers neither.
#[gpui_kit::test]
fn a_focused_problem_row_can_be_recorded_from_the_keyboard(cx: &mut TestAppContext) {
    let pod = |name: &str, age: i64, uid: Option<&str>| {
        let mut problem = crash("west", name, age, None);
        problem.id.subject = ProblemSubject::Container {
            namespace: "demo".into(),
            pod: name.into(),
            pod_uid: uid.map(Into::into),
            container: "app".into(),
        };
        problem
    };
    let west = card(
        "west",
        vec![
            pod("recordable", 120, Some("uid-rec")),
            pod("no-uid", 60, None),
        ],
        vec![],
    );
    let list = CrossClusterProblems::build([("west", Some(&west))], at(180));
    let (window, view) = open(cx, list);
    let can_record = |window: &Window, cx: &gpui_kit::App| {
        registry::available(window, cx).any(|spec| spec.name == "home::RecordProblemRow")
    };
    cx.update_window(window, |_, window, cx| {
        window.render_frame(cx);
        assert!(
            !can_record(window, cx),
            "unavailable before a row has focus"
        );
        window.press("down", cx);
        window.render_frame(cx);
        assert!(
            can_record(window, cx),
            "command palette offers Record Focused Problem on a recordable row"
        );
        window.press("r", cx);
    })
    .unwrap();
    assert_eq!(
        view.read_with(cx, |v, _| v.recorded.clone()),
        [registry::RecordObject {
            cluster: "west".into(),
            server: "https://west".into(),
            definition: 7,
            fingerprint: 7,
            kind: "Pod".into(),
            namespace: "demo".into(),
            name: "recordable".into(),
            uid: "uid-rec".into(),
        }]
    );
    cx.update_window(window, |_, window, cx| {
        window.press("down", cx);
        window.render_frame(cx);
        assert!(
            !can_record(window, cx),
            "non-recordable row does not offer Record Focused Problem"
        );
        window.press("r", cx);
    })
    .unwrap();
    assert_eq!(
        view.read_with(cx, |v, _| v.recorded.len()),
        1,
        "R on a non-recordable row dispatches nothing"
    );
}

// #1332: a row's Logs read the controller a group is under, else the container it is about; only
// a pod has a previous instance. Its alert is the one its problems raise.
#[test]
fn a_rows_logs_and_alert_follow_what_it_is_about() {
    use flint_core::alerts::{AlertKey, AlertSubject};
    use flint_core::{LogSubject, LogTarget, PodSet, WorkloadTarget};

    let problems = example();
    let target = |index: usize| {
        problems
            .row_target(&problems.row_id(index))
            .expect("a drawn row")
    };
    let (group, solo) = match target(0).cluster.as_str() {
        "east" => (target(0), target(1)),
        _ => (target(1), target(0)),
    };
    assert_eq!(
        group.logs,
        Ok(LogSubject::Workload(WorkloadTarget {
            namespace: "demo".into(),
            pods: PodSet::Workload {
                kind: flint_core::WorkloadKind::Deployment,
                name: "web".into(),
            },
            container: None,
        }))
    );
    assert!(!group.has_previous());
    assert_eq!(
        group.alert.key,
        AlertKey {
            kind: ProblemKind::CrashLoop,
            subject: AlertSubject::Workload {
                namespace: "demo".into(),
                owner: ProblemOwner::workload(WorkloadKind::Deployment, "web"),
            },
        }
    );
    assert_eq!(group.alert.affected, 2);
    assert_eq!(
        solo.logs,
        Ok(LogSubject::Pod(LogTarget {
            namespace: "demo".into(),
            pod: "solo".into(),
            container: Some("app".into()),
        }))
    );
    assert!(solo.has_previous());
    assert_eq!(
        solo.alert.key.subject,
        AlertSubject::Pod {
            namespace: "demo".into(),
            name: "solo".into(),
        }
    );
    let read = solo.read.expect("read on a known connection");
    assert_eq!(
        (read.server.as_str(), read.definition, read.fingerprint),
        ("https://west", 7, 7)
    );
    assert!(problems.row_target("no-such-row").is_none());
}

// #1332: the row-menu key on a focused row and its menu button both ask for that row's menu;
// the button is no tab stop, so Down and Up still move between rows.
#[gpui_kit::test]
fn the_row_menu_key_and_button_ask_for_the_rows_menu(cx: &mut TestAppContext) {
    let problems = example();
    let (first, second) = (problems.row_id(0), problems.row_id(1));
    let (window, view) = open(cx, problems);
    cx.update_window(window, |_, window, cx| {
        window.render_frame(cx);
        window.press("down", cx);
        window.press("shift-f10", cx);
        window.press("down", cx);
        window.press("menu", cx);
        window.render_frame(cx);
        window.click(gpui_kit::SharedString::from(format!("{first}-menu")), cx);
    })
    .unwrap();
    assert_eq!(
        view.read_with(cx, |v, _| v.menus.clone()),
        [first.clone(), second, first]
    );
}

// #1332: a pod's row does not say which container to read, so its Logs ask for the pod's
// detail rather than read one the row never named.
#[test]
fn a_pod_rows_logs_wait_for_a_container() {
    let mut pending = crash("west", "stuck", 60, None);
    pending.id.kind = ProblemKind::PodPending;
    pending.id.subject = ProblemSubject::Pod {
        namespace: "demo".into(),
        name: "stuck".into(),
        uid: None,
    };
    pending.reason = None;
    let west = card("west", vec![pending], vec![]);
    let problems = CrossClusterProblems::build([("west", Some(&west))], at(180));
    let row = problems
        .row_target(&problems.row_id(0))
        .expect("a drawn row");
    assert!(row.logs.is_err(), "{:?}", row.logs);
    assert!(!row.has_previous());
}

// #1408: a set's dashboard reads members that need not be kept watching.
#[test]
fn a_sets_grouped_rows_call_no_cluster_watched() {
    let a = card("a", vec![short("a", "web", Some("uid-a"), 120)], vec![]);
    let b = card("b", vec![short("b", "web", Some("uid-b"), 100)], vec![]);
    let state = CrossClusterProblems::build([("a", Some(&a)), ("b", Some(&b))], at(180))
        .of_set()
        .view_state();
    let description = &state.rows[0].description;
    assert!(description.contains("on 2 of 2 clusters"), "{description}");
    assert!(!description.contains("watched"), "{description}");
}
