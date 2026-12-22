//! Opening a problem from a dashboard: which rows may open, and what ends a waiting click.

use std::sync::Arc;

use flint_core::keep_watching::{BackgroundSignIn, KeepWatchView, KeepWatching};
use gpui_kit::test::TestAppContextExt as _;
use gpui_kit::{AppContext as _, TestAppContext, VisualTestContext, px, size};
use serde_json::json;

use super::{ProblemActivation, Reselect};
use crate::ui::clusters::PickedCluster;
use crate::ui::registry::{OpenCrossClusterProblem, OpenObject};
use crate::ui::support_tests::{TestWorkspace, WAIT, open_workspace, standard_sections};

fn picked() -> PickedCluster {
    PickedCluster {
        name: "kind-alpha".into(),
        pin: flint_core::handle::ReadPin {
            definition: 7,
            server: Some("https://alpha.invalid".into()),
        },
        generation: 3,
        at: 0,
    }
}

#[test]
fn a_pick_is_asked_again_only_while_an_activation_is_out() {
    let mut state = ProblemActivation::default();
    state.activating(&picked());
    assert!(state.reselect.is_none());
    state.activations_out = 1;
    state.activating(&picked());
    let Reselect {
        cluster,
        pin,
        generation,
    } = state.reselect.expect("asked for again");
    assert_eq!((cluster.as_str(), generation), ("kind-alpha", 3));
    assert_eq!(pin, picked().pin);
}

#[test]
fn navigating_forgets_the_pick_and_keeps_counting_activations() {
    let mut state = ProblemActivation {
        activations_out: 2,
        adopt: true,
        ..Default::default()
    };
    state.activating(&picked());
    state.navigated();
    assert_eq!(state.epoch, 1);
    assert!(state.reselect.is_none() && state.opening_problem.is_none() && !state.adopt);
    // The answers are still to come.
    assert_eq!(state.activations_out, 2);
}

/// Home showing one card for `kind-alpha`, on its own server, with `demo/web` short there.
async fn home_with_a_row(cx: &mut TestAppContext, dir: &std::path::Path) -> TestWorkspace {
    home_with_problem(cx, dir, false).await
}

async fn home_with_problem(
    cx: &mut TestAppContext,
    dir: &std::path::Path,
    helm: bool,
) -> TestWorkspace {
    let t = open_workspace(cx, dir).await;
    show_alpha_problem(cx, &t, helm);
    t
}

fn show_alpha_problem(cx: &mut TestAppContext, t: &TestWorkspace, helm: bool) {
    use flint_core::problems::{Problem, ProblemId, ProblemKind, ProblemSubject, WorkloadKind};

    VisualTestContext::from_window(t.window, cx).simulate_resize(size(px(1100.), px(1000.)));
    t.model.update(cx, |model, cx| {
        let view = KeepWatchView {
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
        };
        model.set_keep_watching_for_test([("kind-alpha".to_owned(), view)].into());
        cx.notify();
    });
    t.dispatch(cx, "workspace::OpenHome", json!(null)).unwrap();

    let problems = vec![Problem {
        id: ProblemId {
            cluster: "kind-alpha".into(),
            kind: if helm {
                ProblemKind::HelmRelease(flint_core::problems::HelmIssue::Failed)
            } else {
                ProblemKind::WorkloadShort
            },
            subject: if helm {
                ProblemSubject::HelmRelease {
                    namespace: "demo".into(),
                    name: "web".into(),
                }
            } else {
                ProblemSubject::Workload {
                    kind: WorkloadKind::Deployment,
                    namespace: "demo".into(),
                    name: "web".into(),
                    uid: None,
                }
            },
        },
        owner: None,
        owner_known: true,
        configured_hold_down: None,
        affected: 0,
        reason: None,
        since: None,
        detail: None,
    }];
    let server = row(cx, t).object.server.expect("kind-alpha has a server");
    let card = problem_card("kind-alpha", server, problems);
    t.workspace
        .update(cx, |ws, cx| ws.show_home_cards_for_test(vec![card], cx));
    cx.run_until_parked();
}

fn problem_card(
    cluster: &str,
    server: String,
    problems: Vec<flint_core::problems::Problem>,
) -> crate::ui::home::HomeCard {
    use flint_core::telemetry::{Availability, ClusterTelemetry, KindCheck};

    let mut telemetry =
        ClusterTelemetry::for_tests(Availability::Checked, Default::default(), false);
    let snapshot = Arc::make_mut(&mut telemetry.snapshot);
    snapshot.cluster = cluster.into();
    snapshot.problems = problems.into();
    snapshot.unchecked.clear();
    for (_, check) in &mut snapshot.kinds {
        *check = KindCheck::Current;
    }
    snapshot.recount_problems();
    snapshot.counts = *snapshot.objects.counts();
    let mut card = crate::ui::home::build(
        vec![crate::ui::home::HomeRead {
            last_read: None,
            read: crate::ui::dashboard::cluster_card::ClusterRead {
                definition: 0,
                fingerprint: 0,
                cluster: cluster.into(),
                shown: cluster.into(),
                tag: None,
                blocked: None,
                telemetry: Some(telemetry),
                server,
                thresholds: Default::default(),
            },
            status: KeepWatching::Watching,
            latest_alert: None,
        }],
        jiff::Timestamp::now(),
    )
    .remove(0);
    // Read from no feed the core runs, so Home keeps it.
    card.card.feed = None;
    card
}

/// The click on that row.
fn row(cx: &mut TestAppContext, t: &TestWorkspace) -> OpenCrossClusterProblem {
    let server = t.workspace.read_with(cx, |ws, cx| {
        ws.cluster_summary("kind-alpha", cx)
            .and_then(|summary| summary.info.server.clone())
    });
    OpenCrossClusterProblem {
        object: OpenObject {
            kind: "deployments".into(),
            namespace: Some("demo".into()),
            name: "web".into(),
            cluster: Some("kind-alpha".into()),
            server,
        },
        feed: None,
    }
}

#[gpui_kit::test]
async fn a_row_opens_only_while_the_dashboard_shows_it_for_its_server(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = home_with_a_row(cx, dir.path()).await;
    let shown = row(cx, &t);
    let mut other_server = shown.clone();
    other_server.object.server = Some("https://elsewhere.invalid".into());
    let mut no_server = shown.clone();
    no_server.object.server = None;
    let mut no_cluster = shown.clone();
    no_cluster.object.cluster = None;
    let mut gone = shown.clone();
    gone.object.name = "api".into();
    t.workspace.read_with(cx, |ws, cx| {
        assert!(ws.check_cross_cluster_problem(&shown, cx).is_ok());
        for refused in [&other_server, &no_server, &no_cluster, &gone] {
            let error = ws
                .check_cross_cluster_problem(refused, cx)
                .expect_err("refused");
            assert_eq!(
                error.for_person(),
                "This problem is no longer on the dashboard."
            );
        }
    });
}

fn open_large_home_set(cx: &mut TestAppContext, t: &TestWorkspace, include_alpha: bool) {
    use flint_core::cluster_sets::ClusterSet;
    use flint_core::settings::ClusterPin;

    let mut pins: Vec<_> = (0..6)
        .map(|i| ClusterPin::new(format!("other-{i}"), format!("https://other-{i}.invalid")))
        .collect();
    if include_alpha {
        pins.push(ClusterPin::new(
            "kind-alpha",
            row(cx, t).object.server.unwrap(),
        ));
    }
    let set = ClusterSet::new("prod", pins).unwrap();
    cx.update_window(t.window, |_, window, cx| {
        t.workspace.update(cx, |ws, cx| {
            ws.sets.saved.push(set);
            ws.open_home_set("prod".into(), window, cx);
        });
    })
    .unwrap();
}

#[gpui_kit::test]
async fn dashboard_counts_ignore_the_home_coverage_filter(cx: &mut TestAppContext) {
    use crate::ui::dashboard::FeedId;
    use crate::ui::dashboard::set::{TestFeeds, assemble};
    use crate::ui::home_table::CoverageFilter;
    use crate::ui::registry::OpenHomeProblemList;

    let dir = tempfile::tempdir().unwrap();
    let t = home_with_a_row(cx, dir.path()).await;
    open_large_home_set(cx, &t, true);
    let mut home = t.workspace.update(cx, |ws, cx| {
        ws.home.filter.coverage = CoverageFilter::SignIn;
        assert!(ws.home_view(cx).watched.is_empty());
        ws.home.cards[0].clone()
    });
    t.dispatch(cx, "cluster_sets::OpenClusterSetDashboard", json!(null))
        .unwrap();
    let workspace = t.workspace.clone();
    cx.wait_for(t.window, WAIT, move |_, cx| {
        workspace
            .read(cx)
            .set_dashboard()
            .is_some_and(|view| view.read(cx).model.cards.len() == 7)
    })
    .await;
    let view = t
        .workspace
        .read_with(cx, |ws, _| ws.set_dashboard().unwrap());
    let feed = FeedId::for_test("alpha");
    home.card.feed = Some(feed.clone());
    let mut action = OpenHomeProblemList {
        cluster: home.card.cluster.clone(),
        server: Some(home.card.server.clone()),
        category: "short_workloads".into(),
        kind: None,
        feed: Some(feed.clone()),
    };
    view.update(cx, |view, cx| {
        let mut feeds = TestFeeds::default();
        feeds.feeds.insert(action.cluster.clone(), feed);
        feeds.lists.insert(action.cluster.clone(), home.lists);
        view.test_feeds = Some(feeds);
        view.set_model(assemble(vec![home.card]), cx);
    });
    t.workspace.read_with(cx, |ws, cx| {
        let (_, _, destination) = ws.check_home_problem_list(&action, cx).unwrap();
        assert!(
            matches!(destination, super::Destination::List(list) if list.kind == "deployments")
        );
        action.feed = Some(FeedId::for_test("old"));
        assert!(ws.check_home_problem_list(&action, cx).is_err());
    });
}

#[gpui_kit::test]
async fn alerts_keep_live_problems_outside_the_selected_large_set(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = home_with_a_row(cx, dir.path()).await;
    let alpha = row(cx, &t);
    open_large_home_set(cx, &t, false);
    cx.update_window(t.window, |_, window, cx| {
        t.workspace.update(cx, |ws, cx| {
            assert!(!ws.home_problems(cx).contains(&alpha));
            ws.open_alerts(window, cx);
            assert!(ws.home_problems(cx).contains(&alpha));
            ws.open_home(window, cx);
            assert!(!ws.home_problems(cx).contains(&alpha));
        });
    })
    .unwrap();
}

async fn click_background_count(cx: &mut TestAppContext, t: &TestWorkspace, id: &'static str) {
    t.click(cx, id);
    t.wait_for_state(cx, "kind-alpha", |state| {
        matches!(state, flint_core::ConnectionState::Connecting)
    })
    .await;
    answered(cx, t).await;
    t.workspace
        .read_with(cx, |ws, _| assert!(ws.problem_waiting_for_test()));
    t.show_connected_alpha(cx, standard_sections());
    t.workspace.read_with(cx, |ws, cx| {
        assert_eq!(ws.shown_cluster(), Some("kind-alpha"));
        assert!(!ws.home_shown(cx));
        assert!(!ws.problem_waiting_for_test());
    });
}

#[gpui_kit::test]
async fn a_background_card_count_opens_only_its_counted_workloads(cx: &mut TestAppContext) {
    use crate::ui::list::CountedObjects;

    let dir = tempfile::tempdir().unwrap();
    let t = home_with_a_row(cx, dir.path()).await;
    assert_eq!(
        t.label(cx, "set-card-kind-alpha-failing_pods").as_deref(),
        Some("kind-alpha, Failing pods: 0")
    );
    t.click(cx, "set-card-kind-alpha-failing_pods");
    t.workspace.read_with(cx, |ws, _| {
        assert!(ws.cluster.is_none());
        assert!(!ws.problem_waiting_for_test());
    });

    click_background_count(cx, &t, "set-card-kind-alpha-short_workloads").await;
    let mut counted = CountedObjects::default();
    counted.insert(Some("demo"), "web", None);
    t.list(cx)
        .expect("opened the list")
        .read_with(cx, |list, _| {
            assert_eq!(list.kind(), &flint_core::KindId::new("apps", "deployments"));
            assert_eq!(*list.only().expect("filtered").objects, counted);
        });
}

#[gpui_kit::test]
async fn a_background_helm_count_opens_the_clusters_releases(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = home_with_problem(cx, dir.path(), true).await;
    let before = t
        .workspace
        .read_with(cx, |ws, cx| ws.dock.read(cx).tab_count());
    click_background_count(cx, &t, "set-card-kind-alpha-helm-releases").await;
    t.workspace.read_with(cx, |ws, cx| {
        assert_eq!(ws.dock.read(cx).tab_count(), before + 1);
        let view = ws.dock.read(cx).active_helm().expect("the Helm tab");
        assert!(view.read(cx).shows_problems_only());
    });
}

/// A click on a pod of `kind-beta`, with `pin_of`'s identity.
fn click_on_beta(cx: &mut TestAppContext, t: &TestWorkspace, pin_of: &str) {
    cx.update_window(t.window, |_, window, cx| {
        t.workspace.update(cx, |ws, cx| {
            let pin = ws.cluster_summary(pin_of, cx).unwrap().read_pin();
            let beta = ws.cluster_summary("kind-beta", cx).unwrap();
            let (slot, server) = (beta.slot_binding(), beta.info.server.clone());
            let object = OpenObject {
                kind: "pods".into(),
                namespace: Some("demo".into()),
                name: "web".into(),
                cluster: Some("kind-beta".into()),
                server,
            };
            ws.begin_problem(object, slot, pin, window, cx);
        });
    })
    .unwrap();
}

async fn answered(cx: &mut TestAppContext, t: &TestWorkspace) {
    let workspace = t.workspace.clone();
    cx.wait_for(t.window, WAIT, move |_, cx| {
        workspace.read(cx).home.activations_out == 0
    })
    .await;
}

// The cluster is not the one the row was drawn for any more: the click is refused out loud.
#[gpui_kit::test]
async fn a_refused_activation_ends_the_click_and_says_so(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace(cx, dir.path()).await;
    click_on_beta(cx, &t, "kind-alpha");
    answered(cx, &t).await;
    t.workspace.read_with(cx, |ws, _| {
        assert!(ws.home.opening_problem.is_none());
        assert_eq!(
            ws.action_error.as_deref(),
            Some("The problem's cluster could not be selected.")
        );
    });
}

// covers #1416: a write notice's Open selects its cluster when another one is open, then waits to
// open its object there.
#[gpui_kit::test]
async fn a_write_notice_opens_on_a_cluster_that_is_not_selected(cx: &mut TestAppContext) {
    use crate::ui::registry::OpenWriteNotice;
    use crate::ui::resource_actions::WriteKey;
    use crate::ui::write_confirm::Tone;
    use crate::ui::write_notices::{self, Written};

    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace(cx, dir.path()).await;
    let server = t.workspace.read_with(cx, |ws, cx| {
        assert_ne!(ws.cluster.as_deref(), Some("kind-beta"));
        let beta = ws.cluster_summary("kind-beta", cx).unwrap();
        beta.info.server.clone()
    });
    let kind = flint_core::KindId::new("apps", "deployments");
    let written = Written {
        key: WriteKey::new("kind-beta", &kind, Some("demo"), "web"),
        server,
    };
    let id = cx.update(|cx| {
        write_notices::keep(&written, "Rollout failed.".to_owned(), Tone::Failed, cx);
        write_notices::kept(cx)[0].0
    });
    cx.update_window(t.window, |_, window, cx| {
        t.workspace.update(cx, |ws, cx| {
            ws.open_write_notice(&OpenWriteNotice { id }, window, cx)
        });
    })
    .unwrap();
    answered(cx, &t).await;
    let workspace = t.workspace.clone();
    cx.wait_for(t.window, WAIT, move |_, cx| {
        workspace.read(cx).cluster.as_deref() == Some("kind-beta")
    })
    .await;
    t.workspace.read_with(cx, |ws, _| {
        assert_eq!(ws.action_error, None);
        let pending = ws
            .home
            .opening_problem
            .as_ref()
            .expect("waits for discovery");
        assert_eq!(pending.cluster, "kind-beta");
    });
}

#[gpui_kit::test]
async fn a_waiting_click_is_dropped_when_the_cluster_moves_away(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace(cx, dir.path()).await;
    click_on_beta(cx, &t, "kind-beta");
    answered(cx, &t).await;
    cx.update_window(t.window, |_, window, cx| {
        t.workspace.update(cx, |ws, cx| {
            assert!(ws.home.opening_problem.is_some(), "waits for discovery");
            ws.cluster = Some("kind-alpha".into());
            assert!(!ws.finish_cross_cluster_problem(true, window, cx));
            assert!(ws.home.opening_problem.is_none());
        });
    })
    .unwrap();
}

#[gpui_kit::test]
async fn a_waiting_click_is_dropped_when_its_cluster_was_replaced(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace(cx, dir.path()).await;
    click_on_beta(cx, &t, "kind-beta");
    answered(cx, &t).await;
    cx.update_window(t.window, |_, window, cx| {
        t.workspace.update(cx, |ws, cx| {
            let pending = ws.home.opening_problem.as_mut().expect("waits");
            pending.slot.generation += 1;
            assert!(!ws.finish_cross_cluster_problem(false, window, cx));
            assert!(ws.home.opening_problem.is_none());
        });
    })
    .unwrap();
}

// #1343: the two critical rows share a Pod. The warning opens a Helm tab,
// leaving no resource selection from which to infer the next row.
#[gpui_kit::test]
async fn problem_keys_follow_severity_across_watched_clusters_and_wrap(cx: &mut TestAppContext) {
    use crate::ui::support_tests::{
        CURRENT_GENERATION, discovery, kubeconfig_yaml, open_workspace_with,
    };
    use flint_core::problems::{Problem, ProblemId, ProblemKind, ProblemSubject};

    let dir = tempfile::tempdir().unwrap();
    // Neither connection should race the discovery supplied below.
    let t = open_workspace_with(cx, dir.path(), |dir, servers| {
        let path = dir.join("kubeconfig");
        std::fs::write(
            &path,
            kubeconfig_yaml(&[
                ("kind-alpha", &servers.silent),
                ("kind-beta", &servers.silent),
                ("production", &servers.silent),
            ]),
        )
        .unwrap();
        vec![path]
    })
    .await;
    show_alpha_problem(cx, &t, true);
    t.model.update(cx, |model, cx| {
        let mut view = model.keep_watching("kind-alpha").unwrap().clone();
        // Both feeds keep serving their problems while a selected slot connects.
        view.feed_up = true;
        model.set_keep_watching_for_test(
            [
                ("kind-alpha".into(), view.clone()),
                ("kind-beta".into(), view),
            ]
            .into(),
        );
        cx.notify();
    });
    let crashes = ["api", "worker"].map(|container| Problem {
        id: ProblemId {
            cluster: "kind-beta".into(),
            kind: ProblemKind::CrashLoop,
            subject: ProblemSubject::Container {
                namespace: "demo".into(),
                pod: "backend".into(),
                pod_uid: None,
                container: container.into(),
            },
        },
        owner: None,
        owner_known: true,
        configured_hold_down: None,
        affected: 0,
        reason: None,
        since: None,
        detail: None,
    });
    let beta = problem_card(
        "kind-beta",
        row(cx, &t).object.server.unwrap(),
        crashes.into(),
    );
    t.workspace.update(cx, |ws, cx| {
        let mut cards = ws.home.cards.clone();
        cards.push(beta);
        ws.show_home_cards_for_test(cards, cx);
    });
    cx.run_until_parked();
    t.press(cx, "secondary-k");
    let clusters = t.workspace.read_with(cx, |ws, cx| {
        ws.palette_view().unwrap().read(cx).view_state()
    });
    let detail = |name| {
        clusters
            .rows
            .iter()
            .find(|row| row.label == name)
            .unwrap()
            .detail
            .as_deref()
            .unwrap()
    };
    assert!(detail("kind-alpha").contains("Keep Watching"));
    assert!(detail("production").contains("Protected"));
    assert!(!detail("production").contains("Keep Watching"));
    t.press(cx, "secondary-shift-m");
    let picker = t.workspace.read_with(cx, |ws, cx| {
        ws.palette_view().unwrap().read(cx).view_state()
    });
    assert_eq!(picker.mode, "problems");
    assert_eq!(picker.rows.len(), 3);
    assert!(picker.rows[0].label.contains("backend (api)"));
    assert!(picker.rows[1].label.contains("backend (worker)"));
    assert!(picker.rows[2].label.contains("demo/web"));
    assert!(
        picker.rows[0]
            .detail
            .as_deref()
            .unwrap()
            .starts_with("Critical")
    );
    assert!(
        picker.rows[2]
            .detail
            .as_deref()
            .unwrap()
            .starts_with("Warning")
    );
    t.press(cx, "escape");

    for (key, cluster, index) in [
        ("secondary-alt-]", "kind-beta", 0),
        ("secondary-alt-]", "kind-beta", 1),
        ("secondary-alt-]", "kind-alpha", 2),
        ("secondary-alt-]", "kind-beta", 0),
        ("secondary-alt-[", "kind-alpha", 2),
        ("secondary-alt-]", "kind-beta", 0),
    ] {
        t.press(cx, key);
        answered(cx, &t).await;
        let workspace = t.workspace.clone();
        cx.wait_for(t.window, WAIT, move |_, cx| {
            workspace.read(cx).shown_cluster() == Some(cluster)
        })
        .await;
        t.feed(
            cx,
            flint_core::Event::DiscoveryChanged {
                cluster: cluster.into(),
                generation: CURRENT_GENERATION,
                discovery: Some(Arc::new(discovery(standard_sections()))),
                error: None,
            },
        );
        cx.run_until_parked();
        cx.update_window(t.window, |_, window, cx| {
            let ws = t.workspace.read(cx);
            assert!(!ws.problem_waiting_for_test());
            // A Helm release opens a tab that takes focus when it is shown again; the next
            // step below proves the keys still work from there.
            let helm_tab = index == 2 && ws.dock.read(cx).tab_count() > 0;
            assert!(
                ws.focus.is_focused(window) || helm_tab,
                "{key} {cluster} {index}"
            );
            assert_eq!(
                ws.home.cursor.as_ref(),
                Some(&ws.problem_choices(cx).0[index].value)
            );
            if cluster == "kind-beta" {
                assert_eq!(ws.list.as_ref().unwrap().read(cx).kind().plural(), "pods");
            } else {
                assert!(ws.dock.read(cx).tab_count() > 0);
            }
        })
        .unwrap();
    }
    t.press(cx, "secondary-shift-m");
    t.type_text(cx, "worker");
    t.press(cx, "enter");
    answered(cx, &t).await;
    t.workspace.read_with(cx, |ws, cx| {
        assert!(ws.palette_view().is_none());
        assert_eq!(
            ws.home.cursor.as_ref(),
            Some(&ws.problem_choices(cx).0[1].value)
        );
    });
}

/// The keep-watching state of `clusters`, each as its status says.
fn watch(cx: &mut TestAppContext, t: &TestWorkspace, clusters: &[(&str, KeepWatching)]) {
    t.model.update(cx, |model, cx| {
        let of = |status| KeepWatchView {
            status,
            sign_in: BackgroundSignIn::NotNeeded,
            command: None,
            shown_sign_in: None,
            definition: Some(1),
            refusal: None,
            may_need_browser: false,
            waiting_turn: false,
            feed_up: status == KeepWatching::Watching,
            connect_failure: None,
            retry_at: None,
            session: None,
            saved: true,
            route: None,
            grant_route: None,
            credential: None,
        };
        let views = clusters
            .iter()
            .map(|(name, status)| ((*name).to_owned(), of(*status)));
        model.set_keep_watching_for_test(views.collect());
        cx.notify();
    });
    cx.run_until_parked();
}

fn picker(cx: &mut TestAppContext, t: &TestWorkspace) -> crate::ui::view_state::PaletteState {
    t.press(cx, "secondary-shift-m");
    let state = t.workspace.read_with(cx, |ws, cx| {
        ws.palette_view().unwrap().read(cx).view_state()
    });
    t.press(cx, "escape");
    state
}

/// What Next Problem says when it opens nothing.
fn next_refusal(cx: &mut TestAppContext, t: &TestWorkspace) -> String {
    t.press(cx, "secondary-alt-]");
    t.workspace
        .read_with(cx, |ws, _| ws.action_error.clone())
        .expect("it says why")
}

#[gpui_kit::test]
async fn go_to_problem_says_when_no_cluster_is_watched(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace(cx, dir.path()).await;
    watch(cx, &t, &[]);
    let state = picker(cx, &t);
    assert!(state.rows.is_empty());
    let footer = state.footer.unwrap();
    assert!(footer.starts_with("No clusters are watched."), "{footer}");
    assert_eq!(next_refusal(cx, &t), footer);
}

#[gpui_kit::test]
async fn go_to_problem_names_a_cluster_it_could_not_check(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = home_with_a_row(cx, dir.path()).await;
    let both = [
        ("kind-alpha", KeepWatching::Watching),
        ("kind-beta", KeepWatching::SignInNeeded),
    ];
    watch(cx, &t, &both);
    let state = picker(cx, &t);
    assert_eq!(
        state.footer.as_deref(),
        Some("Checked 1 of 2 watched clusters. Not checked: kind-beta (sign-in needed).")
    );
    assert_eq!(state.rows.len(), 2, "{:?}", state.rows);
    assert!(state.rows[0].label.contains("demo/web"));
    assert_eq!(state.rows[1].label, "kind-beta · Not checked");

    // With no problem elsewhere, neither reads as an all-clear.
    let server = row(cx, &t).object.server.unwrap();
    let mut calm = problem_card("kind-alpha", server, Vec::new());
    calm.card.suppressed = 1;
    t.workspace
        .update(cx, |ws, cx| ws.show_home_cards_for_test(vec![calm], cx));
    let text = "No problems in what could be checked. Checked 1 of 2 watched clusters. \
                Not checked: kind-beta (sign-in needed). 1 suppressed.";
    let state = picker(cx, &t);
    assert_eq!(state.footer.as_deref(), Some(text));
    assert_eq!(state.rows.len(), 1);
    assert_eq!(next_refusal(cx, &t), text);

    // Its row opens the cluster, as the sidebar does.
    t.press(cx, "secondary-shift-m");
    t.type_text(cx, "beta");
    t.press(cx, "enter");
    let workspace = t.workspace.clone();
    cx.wait_for(t.window, WAIT, move |_, cx| {
        workspace.read(cx).shown_cluster() == Some("kind-beta")
    })
    .await;
}

// A row is bound to the cluster it was listed for: the same name on another slot is another one.
#[gpui_kit::test]
async fn an_unchecked_clusters_row_does_not_open_its_replacement(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace(cx, dir.path()).await;
    watch(cx, &t, &[("kind-beta", KeepWatching::SignInNeeded)]);
    let picked = t
        .workspace
        .read_with(cx, |ws, cx| ws.problem_choices(cx).0[0].value.clone());
    t.model.update(cx, |model, cx| {
        let beta = model
            .clusters
            .iter_mut()
            .find(|c| c.info.name == "kind-beta");
        beta.unwrap().generation += 1;
        cx.notify();
    });
    t.dispatch(cx, "workspace::SelectProblem", json!({"problem": picked}))
        .unwrap();
    cx.run_until_parked();
    t.workspace.read_with(cx, |ws, _| {
        assert_eq!(ws.shown_cluster(), None);
        let why = ws.action_error.as_deref().unwrap();
        assert!(why.starts_with("This cluster changed"), "{why}");
        assert!(ws.home.opening_problem.is_none());
    });
}

#[test]
fn a_feed_with_every_problem_kind_denied_is_unavailable_and_not_starting() {
    use flint_core::telemetry::{Availability, ClusterTelemetry, KindCheck, WatchedKind};

    let why = |availability, current: &[WatchedKind], carried| {
        let mut telemetry = ClusterTelemetry::for_tests(availability, Default::default(), false);
        let snapshot = Arc::make_mut(&mut telemetry.snapshot);
        for (kind, check) in &mut snapshot.kinds {
            *check = if current.contains(kind) {
                KindCheck::Current
            } else {
                KindCheck::TooLarge
            };
        }
        super::unread(snapshot, carried)
    };
    assert_eq!(why(Availability::Starting, &[], false), Some("starting"));
    // Only ReplicaSets can be read, and they hold no problem.
    let owners = [WatchedKind::ReplicaSets];
    let denied = why(Availability::Partial, &owners, false);
    assert_eq!(denied, Some("unavailable"));
    let none = why(Availability::CannotBeChecked(None), &[], false);
    assert_eq!(none, Some("unavailable"));
    let pods = [WatchedKind::Pods];
    assert_eq!(why(Availability::Partial, &pods, false), None);
    assert_eq!(why(Availability::Partial, &pods, true), Some("starting"));
}

/// A paused cluster takes no pinned request. Its row opens it all the same, as the sidebar does.
#[gpui_kit::test]
async fn a_paused_clusters_row_opens_it_as_the_sidebar_does(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace(cx, dir.path()).await;
    watch(cx, &t, &[("kind-beta", KeepWatching::Paused)]);
    t.model.update(cx, |model, cx| {
        let beta = model
            .clusters
            .iter_mut()
            .find(|c| c.info.name == "kind-beta");
        beta.unwrap().paused = true;
        model.sent.clear();
        cx.notify();
    });
    let picked = t.workspace.read_with(cx, |ws, cx| {
        let row = ws.problem_choices(cx).0.remove(0);
        assert_eq!(row.detail.as_deref(), Some("Open the cluster: paused"));
        row.value
    });
    t.dispatch(cx, "workspace::SelectProblem", json!({"problem": picked}))
        .unwrap();
    t.model.read_with(cx, |model, _| {
        let asked = |command: &flint_core::Command| {
            matches!(command, flint_core::Command::Activate(name) if name == "kind-beta")
        };
        assert!(model.sent.iter().any(asked), "{:?}", model.sent);
    });
}
