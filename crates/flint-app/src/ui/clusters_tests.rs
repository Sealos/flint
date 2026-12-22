//! View tests for the cluster sidebar: the contexts it lists, the empty and error states, and
//! which of a row's controls are enabled. The sidebar is drawn by the workspace from
//! [`ClustersModel`].

use std::cell::RefCell;
use std::path::Path;
use std::rc::Rc;
use std::sync::Arc;
use std::time::Duration;

use flint_core::{ConnectionState, Event, ServerVersion, Settings};
use gpui_kit::component::tooltip::Tooltip;
use gpui_kit::test::{TestAppContextExt as _, TestWindowExt as _};
use gpui_kit::{
    AnyWindowHandle, AppContext as _, Context, Entity, MouseButton, MouseDownEvent, PlatformInput,
    TestAppContext, WeakEntity, point, px,
};
use serde_json::json;

use super::ClustersModel;
use crate::ui::registry::ActionError;
use crate::ui::support_tests::{
    WAIT, kubeconfig_yaml, open_window_over, open_workspace, open_workspace_with,
};
use crate::ui::tooltip_text::SHOW_DELAY;
use crate::ui::workspace::Workspace;

/// Test hook: feeds an event in as the core's event stream does (`support_tests.rs`).
impl ClustersModel {
    pub(in crate::ui) fn feed(&mut self, event: Event, cx: &mut Context<Self>) {
        // A state fed in place of the core's is not in the core's store either.
        if matches!(
            event,
            Event::ConnectionChanged { .. }
                | Event::KeepWatchingChanged(_)
                | Event::SignInWaits(_)
                | Event::ActiveChanged(_)
        ) {
            self.fed_for_test = true;
        }
        self.apply(event, cx);
    }

    /// Applies no more of the core's own events: from here on the test alone says what state
    /// each cluster is in. The core runs on its own threads, so an attempt it started could
    /// otherwise replace a fed state at a time that depends on the machine's speed.
    pub(in crate::ui) fn stop_core_events(&mut self) {
        self._events = gpui_kit::Task::ready(());
    }

    /// Gives `cluster` a read of every kind that found no problem.
    pub(in crate::ui) fn publish_quiet_read_for_test(&mut self, cluster: &str) {
        self.publish_first_read_for_test(cluster);
        let feed = self
            .feed_for_test
            .get_mut(cluster)
            .expect("a listed cluster");
        let snapshot = std::sync::Arc::make_mut(&mut feed.snapshot);
        for (_, check) in &mut snapshot.kinds {
            *check = flint_core::telemetry::KindCheck::Current;
        }
        snapshot.recount_problems();
    }

    /// A stand-in for the core's store (`manager/presence.rs`) for tests that feed the model
    /// states the core never had: what the core would say of `cluster` from them. The core's
    /// own tests cover the core's rules; this only lets the views be tested from fed states.
    pub(in crate::ui) fn stand_in_presence(
        &self,
        cluster: &flint_core::ClusterSummary,
    ) -> super::Coverage {
        use super::Coverage;
        use flint_core::cluster_status::FeedSource;
        use flint_core::keep_watching::KeepWatching;
        let name = cluster.info.name.as_str();
        let view = self.keep_watching(name);
        let waiting_for = self.sign_in_waits.get(name).cloned();
        let kept_up = view.is_some_and(|view| {
            view.feed_up && view.status == KeepWatching::Watching && view.session != Some(false)
        });
        if self.active.as_deref() == Some(name) {
            match &cluster.state {
                ConnectionState::Connecting if kept_up => {
                    return Coverage::Watching {
                        source: FeedSource::Kept,
                    };
                }
                ConnectionState::Connecting => return Coverage::Connecting { waiting_for },
                // Paused, its connection stays up but nothing reads it.
                ConnectionState::Connected(_) if self.writes_paused(cluster) => {
                    return Coverage::Paused { connected: true };
                }
                ConnectionState::Connected(_) => {
                    return Coverage::Watching {
                        source: FeedSource::Slot,
                    };
                }
                ConnectionState::AwaitingConfirmation => {
                    return Coverage::Paused { connected: false };
                }
                ConnectionState::Failed(why) => return Coverage::Failed(why.clone()),
                ConnectionState::Disconnected => {}
            }
        }
        if view.is_some_and(|view| view.session == Some(false)) {
            return Coverage::OffThisSession;
        }
        let failed = match &cluster.state {
            ConnectionState::Failed(why) => Some(why.clone()),
            _ => None,
        };
        match view {
            Some(view)
                if view.status == KeepWatching::Watching && (failed.is_none() || kept_up) =>
            {
                if let Some(reason) = view.connect_failure.clone().filter(|_| !view.feed_up) {
                    Coverage::Unreachable {
                        reason,
                        retry_at: view.retry_at,
                    }
                } else if view.waiting_turn {
                    Coverage::WaitingTurn
                } else {
                    Coverage::Watching {
                        source: FeedSource::Kept,
                    }
                }
            }
            _ if waiting_for.is_some() => Coverage::NeedsSignIn {
                may_need_browser: false,
                confirming: false,
                waiting_for,
            },
            Some(view)
                if matches!(
                    view.status,
                    KeepWatching::SignInNeeded | KeepWatching::NeedsConfirming
                ) =>
            {
                Coverage::NeedsSignIn {
                    may_need_browser: view.status == KeepWatching::SignInNeeded
                        && view.may_need_browser,
                    confirming: view.status == KeepWatching::NeedsConfirming,
                    waiting_for: None,
                }
            }
            Some(view) if view.status == KeepWatching::Paused => {
                Coverage::Paused { connected: false }
            }
            _ => match (failed, &cluster.state) {
                (Some(why), _) => Coverage::Failed(why),
                (None, ConnectionState::Connected(_)) => Coverage::Idle,
                (None, _) => Coverage::NotWatched,
            },
        }
    }
}

const EKS: &str = "arn:aws:eks:eu-west-1:123456789012:cluster/payments-prod";

// covers UP-06
#[gpui_kit::test]
async fn set_appearance_preserves_the_pending_error(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace(cx, dir.path()).await;
    t.model.update(cx, |model, _| {
        let notice = "The active cluster was removed";
        model.last_error = Some(notice.to_owned());
        model.set_appearance(flint_core::Appearance::Dark);
        assert_eq!(model.last_error.as_deref(), Some(notice));
    });
}

// covers UP-01: every context once, across `KUBECONFIG`-style files and a path from settings,
// the first definition winning. An EKS ARN shows its short name, with the full context in the
// tooltip. Nothing connects until a row is clicked.
#[gpui_kit::test]
async fn the_sidebar_lists_every_context_once_without_connecting(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let extra = dir.path().join("extra.yaml");
    std::fs::write(
        dir.path().join("settings.toml"),
        format!("kubeconfig_paths = [{:?}]\n", extra.display().to_string()),
    )
    .unwrap();
    let t = open_workspace_with(cx, dir.path(), |dir, servers| {
        let server = servers.silent.as_str();
        let first = dir.join("first.yaml");
        let second = dir.join("second.yaml");
        std::fs::write(
            &first,
            kubeconfig_yaml(&[("kind-alpha", server), (EKS, "https://127.0.0.1:9")]),
        )
        .unwrap();
        // `kind-alpha` again, on another server: the first file's wins.
        std::fs::write(
            &second,
            kubeconfig_yaml(&[
                ("kind-alpha", "https://elsewhere.invalid"),
                ("gamma", server),
            ]),
        )
        .unwrap();
        std::fs::write(&extra, kubeconfig_yaml(&[("delta", server)])).unwrap();
        vec![first, second]
    })
    .await;

    let clusters: Vec<(String, Option<String>, ConnectionState)> = t.model.read_with(cx, |m, _| {
        m.clusters
            .iter()
            .map(|c| (c.info.name.clone(), c.info.server.clone(), c.state.clone()))
            .collect()
    });
    let names: Vec<&str> = clusters.iter().map(|(n, _, _)| n.as_str()).collect();
    assert_eq!(names, ["kind-alpha", EKS, "gamma", "delta"]);
    assert_eq!(clusters[0].1.as_deref(), Some(t.server.as_str()));
    assert!(
        clusters
            .iter()
            .all(|(_, _, s)| *s == ConnectionState::Disconnected)
    );

    // One row per context, in that order, each with its own status dot.
    let rows = t.ids_with_prefix(cx, "cluster-dot-");
    let expected: Vec<String> = names.iter().map(|n| format!("cluster-dot-{n}")).collect();
    assert_eq!(rows, expected);

    // The ARN's row: its short name, and the full context, server and state in the tooltip.
    let row = t.find(cx, format!("cluster-{EKS}")).unwrap();
    assert_eq!(row.label(), Some("payments-prod"));
    let tip = row.description().unwrap();
    assert!(
        tip.starts_with(&format!("{EKS}\nhttps://127.0.0.1:9\nNot connected\n")),
        "{tip}"
    );
    assert_eq!(
        t.label(cx, "cluster-kind-alpha").as_deref(),
        Some("kind-alpha")
    );

    // Nothing is selected, the navigation is hidden, and no request reached a server.
    assert_eq!(t.model.read_with(cx, |m, _| m.active.clone()), None);
    assert!(t.find(cx, "nav-edge").is_none());
    assert!(!t.available(cx).contains(&"workspace::OpenView"));
    assert!(!t.server_was_contacted());

    // A click on a row selects that cluster.
    t.click(cx, "cluster-gamma");
    let workspace = t.workspace.clone();
    cx.wait_for(t.window, WAIT, move |_, cx| {
        workspace.read(cx).shown_cluster() == Some("gamma")
    })
    .await;
    assert!(t.find(cx, "nav-edge").is_some());
}

// A searched file's path is copied by its own button, which then says so.
#[gpui_kit::test]
async fn a_searched_path_is_copied(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let first = dir.path().join("first/missing.yaml");
    let second = dir.path().join("second/missing.yaml");
    let want = second.display().to_string();
    let base = vec![first, second];
    let t = open_workspace_with(cx, dir.path(), move |_, _| base).await;
    let button = format!("copy-searched-path-{want}");
    t.click(cx, button.clone());
    cx.run_until_parked();
    assert_eq!(
        cx.read_from_clipboard().and_then(|item| item.text()),
        Some(want)
    );
    cx.update_window(t.window, |_, window, cx| window.render_frame(cx))
        .unwrap();
    assert_eq!(t.label(cx, button), Some("Copied".to_owned()));
}

// Open Settings from the empty sidebar lands on the kubeconfig paths section.
#[gpui_kit::test]
async fn the_empty_sidebar_opens_the_paths_settings(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let base = vec![dir.path().join("missing.yaml")];
    let t = open_workspace_with(cx, dir.path(), move |_, _| base).await;
    t.click(cx, "kubeconfig-open-settings");
    cx.run_until_parked();
    assert!(t.find(cx, "settings-kubeconfig-add").is_some());
}

#[gpui_kit::test]
async fn empty_main_area_opens_paths(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace_with(cx, dir.path(), |dir, _| vec![dir.join("missing.yaml")]).await;
    t.click(cx, "main-kubeconfig-paths");
    assert!(t.find(cx, "settings-kubeconfig-add").is_some());
}

#[gpui_kit::test]
async fn overlapping_kubeconfigs_name_the_winning_file(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace_with(cx, dir.path(), |dir, servers| {
        let paths = vec![dir.join("first.yaml"), dir.join("second.yaml")];
        for path in &paths {
            std::fs::write(path, kubeconfig_yaml(&[("kind-alpha", &servers.silent)])).unwrap();
        }
        paths
    })
    .await;
    let label = t.label(cx, ("kubeconfig-duplicate", 0usize)).unwrap();
    assert!(label.contains("first.yaml"), "{label}");
    assert!(label.contains(&t.server), "{label}");
}

// With contexts loaded, a configured file that is not there is still named with its actions.
#[gpui_kit::test]
async fn a_missing_file_is_named_next_to_loaded_contexts(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let missing = dir.path().join("gone.yaml");
    let shown = missing.display().to_string();
    let t = open_workspace_with(cx, dir.path(), move |dir, servers| {
        let loaded = dir.join("loaded.yaml");
        std::fs::write(&loaded, kubeconfig_yaml(&[("kind-alpha", &servers.silent)])).unwrap();
        vec![loaded, missing]
    })
    .await;
    assert_eq!(
        t.label(cx, ("searched-path", 0usize)),
        Some(format!("{shown} (not found)"))
    );
    assert_eq!(
        t.label(cx, format!("copy-searched-path-{shown}")),
        Some("Copy Path".to_owned())
    );
    assert_eq!(
        t.label(cx, "kubeconfig-open-settings"),
        Some("Open Settings".to_owned())
    );
}

// covers UP-02: no usable kubeconfig. The sidebar's empty state names the paths searched (and
// which are missing) and `KUBECONFIG`; a broken file is reported by name, with the path and the
// error's first line in its tooltip, next to the contexts of the valid ones. Nothing crashes.
#[gpui_kit::test]
async fn no_usable_kubeconfig_shows_what_was_searched(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let missing = dir.path().join("missing.yaml");
    let missing_path = missing.clone();
    let base = vec![missing.clone()];
    let t = open_workspace_with(cx, dir.path(), move |_, _| base).await;
    let (clusters, paths, errors) = t.model.read_with(cx, |m, _| {
        (
            m.clusters.len(),
            m.kubeconfig_paths.clone(),
            m.kubeconfig_errors.len(),
        )
    });
    assert_eq!(clusters, 0);
    assert_eq!(paths, [(missing, false)]);
    assert_eq!(errors, 0);
    assert!(t.ids_with_prefix(cx, "cluster-dot-").is_empty());
    assert!(t.find(cx, "kubeconfig-empty").is_some());
    let env = match std::env::var_os("KUBECONFIG") {
        Some(v) if !v.is_empty() => v.to_string_lossy().into_owned(),
        Some(_) => "(set but empty)".to_owned(),
        None => "(not set)".to_owned(),
    };
    assert_eq!(
        t.label(cx, "kubeconfig-env"),
        Some(format!("KUBECONFIG: {env}"))
    );
    assert_eq!(
        t.label(cx, ("searched-path", 0usize)),
        Some(format!("{} (not found)", missing_path.display()))
    );
    assert!(matches!(
        t.dispatch(
            cx,
            "workspace::SelectCluster",
            json!({"cluster": "kind-alpha"})
        ),
        Err(ActionError::Rejected { .. })
    ));

    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace_with(cx, dir.path(), |dir, servers| {
        let server = servers.silent.as_str();
        let broken = dir.join("broken.yaml");
        let good = dir.join("good.yaml");
        std::fs::write(&broken, "apiVersion: v1\nclusters: [\n").unwrap();
        std::fs::write(&good, kubeconfig_yaml(&[("good", server)])).unwrap();
        vec![broken, good]
    })
    .await;
    let (names, errors) = t.model.read_with(cx, |m, _| {
        (
            m.clusters
                .iter()
                .map(|c| c.info.name.clone())
                .collect::<Vec<_>>(),
            m.kubeconfig_errors.clone(),
        )
    });
    assert_eq!(names, ["good"]);
    assert_eq!(errors.len(), 1);
    assert!(errors[0].0.ends_with("broken.yaml"), "{errors:?}");
    assert_eq!(t.ids_with_prefix(cx, "cluster-dot-"), ["cluster-dot-good"]);
    assert!(t.find(cx, "kubeconfig-empty").is_none());
    let error = t.find(cx, "kubeconfig-error-0").unwrap();
    assert!(
        error.label().unwrap().starts_with("broken.yaml: "),
        "{error:?}"
    );
    let tip = error.description().unwrap();
    assert!(tip.starts_with(&errors[0].0.display().to_string()), "{tip}");
}

// covers UP-04: a context whose connection failed keeps its row, and nothing is watched on it.
#[gpui_kit::test]
async fn a_failed_connection_keeps_its_row(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace(cx, dir.path()).await;
    t.activate(cx, "kind-beta").await;
    t.wait_for_state(cx, "kind-beta", |s| matches!(s, ConnectionState::Failed(_)))
        .await;
    assert!(t.find(cx, "cluster-kind-beta").is_some());
    // Nothing is watched on a failed cluster, so the header's watch mode is off.
    assert_eq!(t.find(cx, "watch-mode").unwrap().disabled(), Some(true));
    assert!(t.available(cx).contains(&"workspace::SelectCluster"));
    assert!(t.find(cx, "settings-error").is_none());
}

// covers UP-12: a malformed settings.toml shows a banner at the top of the sidebar, trusts
// nothing, and disables the watch mode, whose actions are refused. Once the file is fixed, the
// banner goes.
#[gpui_kit::test]
async fn a_malformed_settings_file_shows_a_banner_and_disables_the_toggles(
    cx: &mut TestAppContext,
) {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(
        dir.path().join("settings.toml"),
        "trusted_clusters = [{ context = \"kind-alpha\" \n",
    )
    .unwrap();
    let t = open_workspace(cx, dir.path()).await;
    t.wait_for_element(cx, "settings-error").await;
    let banner = t.find(cx, "settings-error").unwrap();
    assert_eq!(
        banner.label(),
        Some(crate::ui::watch_gaps::SETTINGS_INVALID)
    );
    assert!(!banner.description().unwrap_or_default().is_empty());
    t.activate(cx, "kind-alpha").await;
    assert_eq!(t.find(cx, "watch-mode").unwrap().disabled(), Some(true));
    let available = t.available(cx);
    assert!(!available.contains(&"workspace::WatchAllKinds"));
    assert!(available.contains(&"workspace::SelectCluster"));
    let trusted = t
        .model
        .read_with(cx, |m, _| m.settings.trusted_clusters.len());
    assert_eq!(trusted, 0);

    // Fixed on disk, as the core reports it: the banner goes.
    t.feed(
        cx,
        Event::SettingsChanged {
            settings: Arc::new(Settings::default()),
            error: None,
            restart_needed: false,
            trust_settled: 0,
        },
    );
    assert!(t.find(cx, "settings-error").is_none());
}

async fn open_tooltip_workspace(
    cx: &mut TestAppContext,
    dir: &Path,
    source: &Path,
) -> (AnyWindowHandle, Entity<Workspace>, Entity<ClustersModel>) {
    cx.executor().allow_parking();
    std::fs::create_dir_all(source.parent().unwrap()).unwrap();
    std::fs::write(
        source,
        kubeconfig_yaml(&[("kind-alpha", "https://cluster.example")]),
    )
    .unwrap();
    let (window, workspace, model) = open_window_over(cx, dir, vec![source.to_owned()]);
    cx.wait_for(window, WAIT, |window, _| {
        window.try_find("cluster-kind-alpha").is_some()
    })
    .await;
    (window, workspace, model)
}

fn tooltip_label(cx: &mut TestAppContext, handle: AnyWindowHandle) -> Option<String> {
    cx.update_window(handle, |_, window, cx| {
        window.render_frame(cx);
        window
            .try_find("cluster-tooltip")?
            .label()
            .map(str::to_owned)
    })
    .unwrap()
}

// An open tooltip follows the row: with the pointer resting on it through an outage and the
// recovery, it says what the row's dot says, and a routine relist does not read as trouble.
#[gpui_kit::test]
async fn an_open_tooltip_follows_the_clusters_presence(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let source = dir.path().join("configs/team/prod/kubeconfig");
    let (handle, _workspace, model) = open_tooltip_workspace(cx, dir.path(), &source).await;
    model.update(cx, |model, cx| {
        model.feed(Event::ActiveChanged(Some("kind-alpha".into())), cx);
        model.feed(
            Event::ConnectionChanged {
                cluster: "kind-alpha".into(),
                state: ConnectionState::Connected(ServerVersion {
                    git_version: "v1.33.1".into(),
                    platform: "linux/arm64".into(),
                }),
            },
            cx,
        );
    });
    cx.update_window(handle, |_, window, cx| {
        window.render_frame(cx);
        let row = window.find("cluster-kind-alpha").bounds();
        window.simulate_mouse_move(row.center(), cx);
    })
    .unwrap();
    cx.run_until_parked();
    cx.executor()
        .advance_clock(SHOW_DELAY - Duration::from_millis(1));
    assert!(tooltip_label(cx, handle).is_none());
    cx.executor().advance_clock(Duration::from_millis(1));
    cx.wait_for(handle, WAIT, |window, _| {
        window.try_find("cluster-tooltip").is_some()
    })
    .await;

    let full_source = format!("\nfrom {}", source.display());
    assert!(tooltip_label(cx, handle).unwrap().ends_with(&full_source));
    cx.update_window(handle, |_, window, _| {
        let shortened = Path::new("…").join("team").join("prod").join("kubeconfig");
        let shortened = shortened.to_string_lossy();
        assert!(
            gpui_kit::base::test_support::texts(window)
                .iter()
                .any(|text| {
                    text.text().ends_with(shortened.as_ref()) && !text.text().contains(&full_source)
                })
        );
    })
    .unwrap();

    // The core's store says what its watches say (`cluster_status.rs` tests which do).
    let mut shows = |presence: super::Coverage, wanted: &str| {
        model.update(cx, |model, cx| {
            model.set_presence_for_test("kind-alpha", presence);
            cx.notify();
        });
        cx.run_until_parked();
        let tip = tooltip_label(cx, handle).unwrap();
        assert!(tip.contains(wanted), "{wanted:?} in {tip}");
        let row = cx
            .update_window(handle, |_, window, _| {
                window
                    .find("cluster-kind-alpha")
                    .description()
                    .unwrap()
                    .to_owned()
            })
            .unwrap();
        assert_eq!(tip, row, "the tooltip and the row's description agree");
    };
    shows(
        super::Coverage::Reconnecting {
            error: "timed out".into(),
        },
        "\nReconnecting: timed out\n",
    );
    shows(
        super::Coverage::Watching {
            source: flint_core::cluster_status::FeedSource::Slot,
        },
        "\nConnected, Kubernetes v1.33.1\n",
    );

    cx.update_window(handle, |_, window, cx| {
        window.dispatch_event(
            PlatformInput::MouseDown(MouseDownEvent {
                button: MouseButton::Left,
                position: window.find("cluster-kind-alpha").bounds().center(),
                modifiers: Default::default(),
                click_count: 1,
                first_mouse: false,
            }),
            cx,
        );
    })
    .unwrap();
    assert!(tooltip_label(cx, handle).is_none());
}

// Dismissing a tooltip frees its view, and freeing the view unregisters its observers while the
// model and the watch states stay quiet, so repeated hovers leave nothing behind.
#[gpui_kit::test]
async fn a_dismissed_tooltip_stops_observing_the_cluster(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let source = dir.path().join("kubeconfig");
    let (handle, workspace, model) = open_tooltip_workspace(cx, dir.path(), &source).await;
    cx.run_until_parked();

    let opened = Rc::new(RefCell::new(Vec::<WeakEntity<Tooltip>>::new()));
    let _opened = cx.update(|cx| {
        let opened = opened.clone();
        cx.observe_new(move |_: &mut Tooltip, _, cx| opened.borrow_mut().push(cx.weak_entity()))
    });
    cx.update_window(handle, |_, window, cx| {
        let row = window.find("cluster-kind-alpha").bounds();
        window.simulate_mouse_move(row.center(), cx);
    })
    .unwrap();
    cx.executor().advance_clock(Duration::from_secs(1));
    cx.run_until_parked();
    cx.wait_for(handle, WAIT, |window, _| {
        window.try_find("cluster-tooltip").is_some()
    })
    .await;
    cx.update_window(handle, |_, window, cx| {
        window.simulate_mouse_move(point(px(5000.), px(5000.)), cx);
    })
    .unwrap();
    cx.executor().advance_clock(Duration::from_secs(1));
    cx.run_until_parked();
    assert!(tooltip_label(cx, handle).is_none());
    // The window keeps the last two frames' views, so draw past both.
    for _ in 0..2 {
        cx.update_window(handle, |_, window, cx| window.render_frame(cx))
            .unwrap();
        cx.run_until_parked();
    }
    assert!(!opened.borrow().is_empty(), "the hover opened a tooltip");
    for tooltip in opened.borrow().iter() {
        tooltip.assert_released();
    }

    let nav = workspace.read_with(cx, |w, _| w.nav_view());
    let callback = Rc::new(());
    let view = cx.update(|cx| {
        let held = callback.clone();
        super::following_tooltip(
            "kind-alpha".into(),
            &model,
            &nav,
            move |cx| {
                let _ = &held;
                cx.notify();
            },
            cx,
        )
    });
    assert!(Rc::strong_count(&callback) > 1, "the tooltip is observing");
    // Inside an update: GPUI releases a dropped entity when the effect cycle ends.
    cx.update(|_| drop(view));
    cx.run_until_parked();
    assert_eq!(
        Rc::strong_count(&callback),
        1,
        "dismissal unregisters the observers before the next notification"
    );
}

fn keep_view(
    status: flint_core::keep_watching::KeepWatching,
    session: Option<bool>,
) -> flint_core::keep_watching::KeepWatchView {
    use flint_core::keep_watching::{BackgroundSignIn, KeepWatchView};
    KeepWatchView {
        status,
        session,
        saved: true,
        sign_in: BackgroundSignIn::NotNeeded,
        command: None,
        shown_sign_in: None,
        definition: None,
        refusal: None,
        may_need_browser: false,
        waiting_turn: false,
        feed_up: false,
        connect_failure: None,
        retry_at: None,
        route: None,
        grant_route: None,
        credential: None,
    }
}

fn connected() -> ConnectionState {
    ConnectionState::Connected(ServerVersion {
        git_version: "v1.33.1".into(),
        platform: "linux/arm64".into(),
    })
}

#[test]
fn a_watching_cluster_keeps_its_badge_and_never_reads_not_watched() {
    use super::{Coverage, CoverageView as _};
    use flint_core::cluster_status::FeedSource;
    use flint_core::keep_watching::KeepWatching;
    let off = keep_view(KeepWatching::Off, Some(false));
    assert_eq!(Coverage::OffThisSession.label(), "Off · this session");
    assert_eq!(Coverage::Paused { connected: false }.label(), "Paused");
    for coverage in [
        Coverage::Reconnecting {
            error: "retrying".into(),
        },
        Coverage::Watching {
            source: FeedSource::Kept,
        },
    ] {
        assert_eq!(coverage.label(), "Watching");
        assert!(coverage.keep_badge(&off, None).is_none());
        let background = keep_view(KeepWatching::Watching, Some(true));
        let text = format!(
            "{} {}",
            coverage.label(),
            coverage.keep_badge(&background, None).unwrap()
        );
        assert!(!text.to_lowercase().contains("not watched"), "{text}");
    }
}

// #1261: a kept cluster its background connection can't read yet never says "watching" in its
// badge: it says what that connection does, as its row and Home do.
#[test]
fn a_kept_cluster_not_read_yet_says_why_in_its_badge() {
    use super::{Coverage, CoverageView as _};
    use flint_core::keep_watching::KeepWatching;
    let kept = keep_view(KeepWatching::Watching, None);
    assert_eq!(
        Coverage::WaitingTurn.keep_badge(&kept, None).as_deref(),
        Some("waiting to connect")
    );
    let unreachable = Coverage::Unreachable {
        reason: flint_core::SafeErrorText::reduced("refused"),
        retry_at: None,
    };
    assert_eq!(
        unreachable.keep_badge(&kept, None).as_deref(),
        Some("can't reach")
    );
}

#[gpui_kit::test]
async fn a_background_watch_agrees_with_its_badge_in_both_sidebar_widths(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace(cx, dir.path()).await;
    t.model.update(cx, |m, cx| {
        m.active = Some("kind-alpha".into());
        let beta = m
            .clusters
            .iter_mut()
            .find(|c| c.info.name == "kind-beta")
            .unwrap();
        beta.state = connected();
        m.set_keep_watching_for_test(
            [(
                "kind-beta".into(),
                keep_view(flint_core::keep_watching::KeepWatching::Watching, None),
            )]
            .into(),
        );
        cx.notify();
    });
    let row = t.description(cx, "cluster-kind-beta").unwrap();
    assert!(
        row.contains("\nStarting\n") && !row.to_lowercase().contains("not watched"),
        "{row}"
    );
    assert_eq!(
        t.label(cx, "cluster-watching-kind-beta").as_deref(),
        Some("starting")
    );
    t.dispatch(cx, "workspace::ToggleClusterSidebar", json!(null))
        .unwrap();
    assert_eq!(
        t.description(cx, "collapsed-cluster-dot-kind-beta"),
        Some(row)
    );
    assert!(t.find(cx, "cluster-filter").is_none());

    // Backdate the same wait without sleeping or publishing another telemetry update.
    t.model.update(cx, |m, cx| {
        let beta = m
            .clusters
            .iter()
            .find(|c| c.info.name == "kind-beta")
            .unwrap();
        let coverage = m.coverage(beta);
        let mut reads = super::FirstReads::default();
        reads.observe(
            beta,
            &coverage,
            None,
            std::time::Instant::now() - super::FEED_START_TIMEOUT,
        );
        *m.first_reads.borrow_mut() = reads;
        assert!(m.first_read_due());
        assert_eq!(
            m.card_block(beta, &coverage, None, None),
            Some(super::CardState::Unavailable(
                "Flint could not start reading this cluster.".into()
            ))
        );
        cx.notify();
    });
    let row = t
        .description(cx, "collapsed-cluster-dot-kind-beta")
        .unwrap();
    assert!(row.contains("\nUnavailable\n"), "{row}");
    t.dispatch(cx, "workspace::ToggleClusterSidebar", json!(null))
        .unwrap();
    assert_eq!(
        t.label(cx, "cluster-watching-kind-beta").as_deref(),
        Some("unavailable")
    );
}

// A row that says "unavailable" shows no problem badge from the feed that stopped; Home drops its
// counts the same way. A carried feed that is still inside its deadline keeps the badge.
#[gpui_kit::test]
async fn an_unavailable_sidebar_row_hides_its_problem_badge(cx: &mut TestAppContext) {
    use super::{Coverage, ReadPhase};
    use flint_core::cluster_status::FeedSource;
    use flint_core::problems::{Problem, ProblemId, ProblemKind, ProblemSubject};
    use flint_core::telemetry::{Availability, ClusterTelemetry, KindCheck};
    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace(cx, dir.path()).await;
    t.model.update(cx, |m, _| {
        let beta = m
            .clusters
            .iter()
            .find(|c| c.info.name == "kind-beta")
            .unwrap()
            .clone();
        let coverage = Coverage::Watching {
            source: FeedSource::Kept,
        };
        m.set_presence_for_test("kind-beta", coverage.clone());
        let mut feed =
            ClusterTelemetry::for_tests(Availability::Checked, Default::default(), false);
        feed.generation = beta.generation;
        let snapshot = Arc::make_mut(&mut feed.snapshot);
        snapshot.cluster = "kind-beta".into();
        snapshot.problems = [Problem {
            id: ProblemId {
                cluster: "kind-beta".into(),
                kind: ProblemKind::CrashLoop,
                subject: ProblemSubject::Pod {
                    namespace: "demo".into(),
                    name: "api".into(),
                    uid: None,
                },
            },
            owner: None,
            owner_known: true,
            configured_hold_down: None,
            affected: 1,
            reason: None,
            since: None,
            detail: None,
        }]
        .into();
        snapshot.unchecked.clear();
        for (_, check) in &mut snapshot.kinds {
            *check = KindCheck::Current;
        }
        snapshot.recount_problems();
        // Carried values from an earlier feed: starting, not yet checked.
        feed.carried = true;
        m.feed_for_test.insert("kind-beta".into(), feed);

        let (phase, badge) = m.sidebar_read(&beta, &coverage);
        assert_eq!(phase, ReadPhase::Starting);
        assert!(badge.is_some(), "inside the deadline the badge stays");

        let mut reads = super::FirstReads::default();
        let feed = m.feed_for_test.get("kind-beta").cloned();
        reads.observe(
            &beta,
            &coverage,
            feed.as_ref(),
            std::time::Instant::now() - super::FEED_START_TIMEOUT,
        );
        *m.first_reads.borrow_mut() = reads;
        let (phase, badge) = m.sidebar_read(&beta, &coverage);
        assert_eq!(phase, ReadPhase::TimedOut);
        assert_eq!(badge, None, "unavailable shows no badge");
    });
}

// The owner saw rows jump as a cluster connected: a connecting row had no chip under its name
// while watching ones did. Every state keeps the chip's slot, filled or empty.
#[gpui_kit::test]
async fn a_sidebar_row_keeps_its_height_as_its_cluster_connects(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace(cx, dir.path()).await;
    let set = |cx: &mut TestAppContext, state: ConnectionState, kept: bool| {
        t.model.update(cx, |m, cx| {
            // The selected cluster, so its own connection is what the row shows.
            m.active = Some("kind-beta".into());
            let beta = m
                .clusters
                .iter_mut()
                .find(|c| c.info.name == "kind-beta")
                .unwrap();
            beta.state = state;
            let kept = kept.then(|| {
                (
                    "kind-beta".into(),
                    keep_view(flint_core::keep_watching::KeepWatching::Watching, None),
                )
            });
            m.set_keep_watching_for_test(kept.into_iter().collect());
            cx.notify();
        });
    };
    let height = |cx: &mut TestAppContext| {
        t.find(cx, "cluster-kind-beta")
            .expect("the row is drawn")
            .bounds()
            .size
            .height
    };

    set(cx, ConnectionState::Disconnected, false);
    let disconnected = height(cx);
    assert!(
        t.label(cx, "cluster-state-kind-beta").is_none(),
        "an empty slot"
    );

    set(cx, ConnectionState::Connecting, false);
    assert_eq!(
        t.label(cx, "cluster-state-kind-beta").as_deref(),
        Some("connecting…")
    );
    assert_eq!(height(cx), disconnected, "connecting");

    set(cx, connected(), true);
    assert_eq!(
        t.label(cx, "cluster-watching-kind-beta").as_deref(),
        Some("starting")
    );
    assert_eq!(height(cx), disconnected, "connected and watching");

    set(cx, connected(), false);
    assert_eq!(height(cx), disconnected, "connected, not kept watching");
}

#[gpui_kit::test]
async fn sidebar_search_ranks_both_names_and_moves_over_visible_rows(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(
        dir.path().join("settings.toml"),
        "pinned_clusters = ['removed', 'p-r-o-d']\n[cluster_names]\nprod = 'Payments'\n",
    )
    .unwrap();
    let t = open_workspace_with(cx, dir.path(), |dir, servers| {
        let path = dir.join("config");
        std::fs::write(
            &path,
            kubeconfig_yaml(
                &["xprod", "staging", "prod", "p-r-o-d"]
                    .map(|name| (name, servers.silent.as_str())),
            ),
        )
        .unwrap();
        vec![path]
    })
    .await;
    let rows = |cx: &mut TestAppContext| t.ids_with_prefix(cx, "cluster-dot-");
    let all = [
        "cluster-dot-p-r-o-d",
        "cluster-dot-xprod",
        "cluster-dot-staging",
        "cluster-dot-prod",
    ];
    assert_eq!(rows(cx), all);
    assert_eq!(
        t.label(cx, "cluster-pin-p-r-o-d").as_deref(),
        Some("Pinned")
    );
    t.click(cx, "cluster-filter");
    t.type_text(cx, "PAY");
    assert_eq!(rows(cx), ["cluster-dot-prod"]);
    t.type_text(cx, "zzz");
    assert!(rows(cx).is_empty());
    assert_eq!(
        t.label(cx, "cluster-filter-empty").as_deref(),
        Some("No clusters match")
    );
    assert_eq!(
        t.workspace.read_with(cx, |ws, cx| ws.sidebar_cursor(cx)),
        None
    );
    t.press(cx, "escape");
    assert_eq!(rows(cx), all);
    t.type_text(cx, "prod");
    assert_eq!(
        rows(cx),
        [
            "cluster-dot-p-r-o-d",
            "cluster-dot-prod",
            "cluster-dot-xprod"
        ]
    );
    t.press(cx, "down");
    assert_eq!(
        t.workspace
            .read_with(cx, |ws, cx| ws.sidebar_cursor(cx))
            .as_deref(),
        Some("prod")
    );
    t.press(cx, "down");
    t.press(cx, "enter");
    let workspace = t.workspace.clone();
    cx.wait_for(t.window, WAIT, move |_, cx| {
        workspace.read(cx).shown_cluster() == Some("xprod")
    })
    .await;
}

// #1410: the row of a partly checked cluster with no problem differs from a healthy one, and
// the picker agrees.
#[gpui_kit::test]
async fn a_partly_checked_row_with_no_problem_is_marked(cx: &mut TestAppContext) {
    use super::{Coverage, PARTLY_CHECKED};
    use flint_core::cluster_status::FeedSource;
    use flint_core::telemetry::{Availability, ClusterTelemetry, KindCheck, WatchedKind};
    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace(cx, dir.path()).await;
    let beta = t.model.update(cx, |m, cx| {
        let beta = m
            .clusters
            .iter()
            .find(|c| c.info.name == "kind-beta")
            .unwrap()
            .clone();
        m.set_presence_for_test(
            "kind-beta",
            Coverage::Watching {
                source: FeedSource::Kept,
            },
        );
        let mut feed =
            ClusterTelemetry::for_tests(Availability::Partial, Default::default(), false);
        feed.generation = beta.generation;
        // Its problem objects count no category, so the badge is zero and incomplete.
        let snapshot = Arc::make_mut(&mut feed.snapshot);
        snapshot.cluster = "kind-beta".into();
        for (kind, check) in &mut snapshot.kinds {
            *check = if *kind == WatchedKind::Nodes {
                KindCheck::Failed(flint_core::telemetry::CheckFailure {
                    cause: flint_core::telemetry::FailureCause::Forbidden,
                    detail: flint_core::SafeErrorText::reduced("forbidden"),
                })
            } else {
                KindCheck::Current
            };
        }
        m.feed_for_test.insert("kind-beta".into(), feed);
        cx.notify();
        beta
    });
    t.wait_for_label(cx, "cluster-problems-kind-beta", PARTLY_CHECKED)
        .await;
    t.model.read_with(cx, |m, _| {
        assert!(m.sidebar_status(&beta).details.contains(PARTLY_CHECKED));
        let picker = m.picker_detail(&beta, false);
        assert!(picker.starts_with("Partial"), "{picker}");
    });
    // While a kind is still loading nothing has failed yet: no mark, and no claim of health.
    t.model.update(cx, |m, cx| {
        let feed = m.feed_for_test.get_mut("kind-beta").unwrap();
        for (kind, check) in &mut Arc::make_mut(&mut feed.snapshot).kinds {
            if *kind == WatchedKind::Nodes {
                *check = KindCheck::Starting;
            }
        }
        cx.notify();
    });
    cx.run_until_parked();
    t.model.read_with(cx, |m, _| {
        let status = m.sidebar_status(&beta);
        assert_eq!(status.problems, None);
        let picker = m.picker_detail(&beta, false);
        assert!(picker.starts_with("Loading"), "{picker}");
    });
}

#[test]
fn sidebar_counts_only_settled_problems_in_a_covered_feed() {
    use super::{ProblemBadge, sidebar_problem_counts};
    use flint_core::dashboard::{ProblemSnapshot, ProblemSummariser};
    use flint_core::problems::{Problem, ProblemId, ProblemKind, ProblemSubject};
    use flint_core::telemetry::{Availability, KindCheck, TelemetrySnapshot, WatchedKind};
    let problem = |kind, name: &str| Problem {
        id: ProblemId {
            cluster: "demo".into(),
            kind,
            subject: ProblemSubject::Pod {
                namespace: "demo".into(),
                name: name.into(),
                uid: None,
            },
        },
        owner: None,
        owner_known: true,
        configured_hold_down: None,
        affected: 1,
        reason: None,
        since: None,
        detail: None,
    };
    let crit = problem(ProblemKind::CrashLoop, "api");
    let warn = problem(ProblemKind::PodPending, "worker");
    let at = jiff::Timestamp::UNIX_EPOCH;
    let mut snapshot = TelemetrySnapshot {
        suppressed: Vec::new(),
        hidden: Default::default(),
        suppressed_count: 0,
        cluster: "demo".into(),
        at,
        availability: Availability::Partial,
        kinds: WatchedKind::ALL.map(|kind| (kind, KindCheck::Starting)),
        problems: [crit.clone(), warn.clone()].into(),
        unchecked: Vec::new(),
        unverified: Vec::new(),
        partial: Vec::new(),
        settling: Vec::new(),
        checked: Arc::default(),
        grouped_external_secrets: Arc::default(),
        objects: Arc::default(),
        counts: ProblemSummariser::default().summarise(&ProblemSnapshot::unavailable(), at),
        metrics: Default::default(),
        held: Default::default(),
        capacity: None,
        unready_nodes: Default::default(),
        pods: None,
        inventory: Default::default(),
        rollouts: Arc::default(),
        version: Default::default(),
    };
    snapshot.recount_problems();
    snapshot.kinds[WatchedKind::ReplicaSets as usize].1 = KindCheck::Current;
    assert_eq!(sidebar_problem_counts(&snapshot), None);
    snapshot.kinds[WatchedKind::Pods as usize].1 = KindCheck::Current;
    let theme = crate::ui::theme::tests::resolved(
        crate::ui::theme::themes(&crate::ui::accent::CANDIDATES[0]).0,
    );
    let both = sidebar_problem_counts(&snapshot).unwrap();
    assert_eq!(
        both,
        ProblemBadge {
            critical: 1,
            warning: 1,
            incomplete: false,
        }
    );
    assert_eq!(both.tooltip(), "2 problems");
    let partial = ProblemBadge {
        incomplete: true,
        ..both
    };
    assert_eq!(partial.text(), "2+");
    assert_eq!(partial.tooltip(), "2 problems, some checks couldn't run");
    assert_eq!(both.label(), "2 problems, 1 critical");
    use gpui_kit::Styled as _;
    assert_eq!(
        both.element("demo", &theme).text_style().color,
        Some(theme.danger)
    );
    snapshot.settling.push(crit.id);
    snapshot.recount_problems();
    let remaining = sidebar_problem_counts(&snapshot).unwrap();
    assert_eq!(remaining.tooltip(), "1 problem");
    assert_eq!(remaining.label(), "1 problem, 0 critical");
    assert_eq!(
        remaining.element("demo", &theme).text_style().color,
        Some(theme.warning)
    );
    snapshot.settling.push(warn.id);
    snapshot.recount_problems();
    assert_eq!(sidebar_problem_counts(&snapshot), None);
    snapshot.settling.clear();
    snapshot.recount_problems();
    snapshot.availability = Availability::CannotBeChecked(None);
    assert_eq!(sidebar_problem_counts(&snapshot), None);
}

// #1410: nothing found and not everything checked is not a healthy row.
#[test]
fn a_partly_checked_cluster_with_no_problem_still_has_a_badge() {
    use super::ProblemBadge;
    use flint_core::problem_objects::SeverityCounts;
    assert_eq!(ProblemBadge::from_counts(SeverityCounts::default()), None);
    let partial = ProblemBadge::from_counts(SeverityCounts {
        incomplete: true,
        ..Default::default()
    })
    .expect("a partial mark");
    let words = "Some checks couldn't run, so there may be problems Flint cannot see";
    assert_eq!(partial.pill_text(), "partial");
    // The menu bar's count keeps its digits.
    assert_eq!(partial.text(), "0+");
    assert_eq!(partial.tooltip(), words);
    assert_eq!(partial.label(), words);
    assert_eq!(partial.details(), words);
    let theme = crate::ui::theme::tests::resolved(
        crate::ui::theme::themes(&crate::ui::accent::CANDIDATES[0]).0,
    );
    use gpui_kit::Styled as _;
    assert_eq!(
        partial.element("demo", &theme).text_style().color,
        Some(theme.muted_foreground)
    );
}

#[gpui_kit::test]
async fn sidebar_badge_follows_the_feed_while_a_cluster_is_open(cx: &mut TestAppContext) {
    use flint_e2e::fake_api::{CONTEXT, FakeApiServer, Gvr, Options, WatchStep};
    cx.executor().allow_parking();
    let server = FakeApiServer::start_blocking(Options::default()).unwrap();
    let jobs = Gvr::new("batch", "v1", "jobs");
    server.set_object(&jobs, json!({
        "apiVersion": "batch/v1", "kind": "Job",
        "metadata": {"name": "nightly", "namespace": "demo", "uid": "job-1", "resourceVersion": "1"},
        "status": {"conditions": [{"type": "Failed", "status": "True", "reason": "BackoffLimitExceeded"}]},
    }));
    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace_with(cx, dir.path(), |dir, _| {
        let config = dir.join("kubeconfig");
        server.write_kubeconfig(&config, Some("demo")).unwrap();
        vec![config]
    })
    .await;
    t.activate(cx, CONTEXT).await;
    let id = format!("cluster-problems-{CONTEXT}");
    let model = t.model.clone();
    t.wait_for_label(cx, id.clone(), "3 problems, 2 critical")
        .await;
    server.force_delete_pod("demo", "crash-loop");
    server.force_delete_pod("demo", "broken-image");
    t.wait_for_label(cx, id.clone(), "1 problem, 0 critical")
        .await;
    assert!(
        t.description(cx, format!("cluster-{CONTEXT}"))
            .unwrap()
            .contains("1 problem, 0 critical")
    );
    server.remove_object(&jobs, Some("demo"), "nightly");
    server.send_watch(&jobs, WatchStep::Expired);
    cx.wait_for(t.window, WAIT, move |window, cx| {
        model
            .read(cx)
            .core()
            .telemetry(CONTEXT)
            .is_some_and(|feed| {
                feed.snapshot.kind(flint_core::telemetry::WatchedKind::Jobs)
                    == &flint_core::telemetry::KindCheck::Current
                    && feed.snapshot.problems.is_empty()
            })
            && window.try_find(id.clone()).is_none()
    })
    .await;
}

#[gpui_kit::test]
async fn the_cluster_filter_has_a_shortcut_a_tab_stop_and_esc_leaves_it(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace(cx, dir.path()).await;
    let in_filter = |cx: &mut TestAppContext| {
        let ws = t.workspace.clone();
        cx.update_window(t.window, |_, window, cx| {
            let filter = ws.read(cx).cluster_filter_focus_for_test(cx);
            let sidebar = ws.read(cx).sidebar_focus_for_test();
            (filter.is_focused(window), sidebar.is_focused(window))
        })
        .unwrap()
    };
    t.dispatch(cx, "sidebar::FocusClusterFilter", json!(null))
        .unwrap();
    assert_eq!(in_filter(cx), (true, false));
    // Back to the rows, then Tab: the filter is the next stop after them.
    cx.update_window(t.window, |_, window, cx| {
        let rows = t.workspace.read(cx).sidebar_focus_for_test();
        window.focus(&rows, cx);
    })
    .unwrap();
    t.dispatch(cx, "workspace::FocusNextPane", json!(null))
        .unwrap();
    assert_eq!(in_filter(cx), (true, false));
    // From the filter, Tab steps into the sidebar's buttons and Shift-Tab returns to the filter.
    t.dispatch(cx, "workspace::FocusNextPane", json!(null))
        .unwrap();
    assert_eq!(t.find(cx, "open-home").unwrap().focused(), Some(true));
    t.dispatch(cx, "workspace::FocusPreviousPane", json!(null))
        .unwrap();
    assert_eq!(in_filter(cx), (true, false));
    t.dispatch(cx, "workspace::FocusPreviousPane", json!(null))
        .unwrap();
    assert_eq!(in_filter(cx), (false, true));
    // Esc clears what the filter holds and stays; with it empty, Esc leaves it for the rows.
    t.dispatch(cx, "sidebar::FocusClusterFilter", json!(null))
        .unwrap();
    t.type_text(cx, "zzz");
    t.press(cx, "escape");
    assert_eq!(in_filter(cx), (true, false));
    t.press(cx, "escape");
    assert_eq!(in_filter(cx), (false, true));
}

// A cluster read while its watch waits to be confirmed on another server is not said to be
// watched, and says why.
#[test]
fn a_moved_watch_that_is_read_says_it_is_not_confirmed() {
    use super::{Coverage, moved_word, state_words};
    use flint_core::cluster_status::FeedSource;
    use flint_core::keep_watching::KeepWatching;
    let mut view = keep_view(KeepWatching::NeedsConfirming, None);
    view.route = Some("https://new.example".into());
    view.grant_route = Some("https://old.example".into());
    let slot = Coverage::Watching {
        source: FeedSource::Slot,
    };
    let word = moved_word(&slot, Some(&view));
    assert_eq!(
        state_words(&slot, false, None, word),
        "connected · watch not confirmed"
    );
    assert_eq!(moved_word(&Coverage::NotWatched, Some(&view)), None);
    view.grant_route = view.route.clone();
    assert_eq!(moved_word(&slot, Some(&view)), None);
}
