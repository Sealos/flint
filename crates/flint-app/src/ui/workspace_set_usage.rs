//! Follow the open kind's usage on the set's admitted connections.

use std::collections::BTreeMap;
use std::sync::Arc;

use flint_core::ClusterId;
use flint_core::handle::ReadPin;
use flint_core::telemetry::SideInterests;
use flint_core::thresholds::Thresholds;
use gpui_kit::*;

use super::Workspace;
use crate::ui::list_combined_usage::MemberSources;
use crate::ui::list_usage::{UsageSource, UsageSubject};

type Gates = BTreeMap<ClusterId, (Option<ReadPin>, Thresholds)>;

pub(super) struct SetUsage {
    pub sources: Arc<MemberSources>,
    gates: Arc<Gates>,
    /// How many times readings were taken away: a build started before the last time still
    /// holds them. Newer readings do not count, or a busy set would publish nothing.
    pub revoked: u64,
    follow: Task<()>,
    /// Keeps the members' pod usage polled while the open kind shows it.
    interests: SideInterests,
    covered: bool,
}

impl Default for SetUsage {
    fn default() -> Self {
        Self {
            sources: Arc::default(),
            gates: Arc::default(),
            revoked: 0,
            follow: Task::ready(()),
            interests: SideInterests::default(),
            covered: false,
        }
    }
}

impl Workspace {
    /// Home and Alerts keep the underlying panes alive. A single list and detail
    /// take their interest again when rendered. Set members are held together
    /// here, so also refresh them on uncover, even without a telemetry update.
    pub(in crate::ui::workspace) fn sync_usage_visibility(&mut self, cx: &mut Context<Self>) {
        let hidden = self.usage_panes_covered(cx);
        let set = self.sets.running.as_ref();
        let detail_alone = self.set_detail_alone();
        if (hidden || detail_alone || set.is_some())
            && let Some(list) = &self.list
            && list.read(cx).usage_interest.held()
        {
            list.update(cx, |list, _| list.usage_interest.clear());
        }
        if (hidden || (self.narrow && self.list_in_front) || self.detail_hidden_by_menu(cx))
            && let Some(detail) = &self.detail
            && detail.read(cx).usage_interest.held()
        {
            detail.update(cx, |detail, _| detail.usage_interest.clear());
        }
        if set.is_some_and(|run| run.usage.covered != (hidden || detail_alone)) {
            self.hold_set_usage(cx);
        }
    }

    pub(in crate::ui::workspace) fn usage_panes_covered(&self, cx: &App) -> bool {
        self.home_shown(cx)
            || self.local_screen_open()
            || self.dock_maximized
            || self.sets.running.as_ref().map_or_else(
                // An edit left without its list is drawn in place of these.
                || {
                    (self.dashboard.is_some() || self.external_secrets.is_some())
                        && self.edit_shown_alone(cx).is_none()
                },
                |run| run.dashboard.is_some() || run.external_secrets.is_some(),
            )
    }

    /// Replace the subscription when admission or settings change. Its first notification
    /// reads the current feeds, even if the change comes between metrics polls.
    pub(in crate::ui::workspace) fn refresh_set_usage(&mut self, cx: &mut Context<Self>) {
        self.hold_set_usage(cx);
        let Some(run) = &self.sets.running else {
            return;
        };
        let Some(subject) = UsageSubject::of(&run.kind) else {
            return;
        };
        let gates: Gates = run
            .members
            .iter()
            .map(|member| {
                let cluster = member.context();
                let pin = self.row_pin(cluster, cx);
                let thresholds = self
                    .model
                    .read(cx)
                    .settings
                    .thresholds_for(cluster, Some(member.server()));
                (cluster.to_owned(), (pin, thresholds))
            })
            .collect();
        if *run.usage.gates == gates {
            return;
        }
        let gates = Arc::new(gates);
        let core = self.model.read(cx).core();
        let mut updates = core.telemetry_updates_of(gates.keys().map(String::as_str));
        let followed = gates.clone();
        let follow = cx.spawn(async move |this, cx| {
            while updates.changed().await {
                if this.update(cx, |ws, cx| ws.hold_set_usage(cx)).is_err() {
                    break;
                }
                let Ok(Some((feeds, previous))) = this.read_with(cx, |ws, cx| {
                    let run = ws.sets.running.as_ref()?;
                    if !Arc::ptr_eq(&followed, &run.usage.gates) {
                        return None;
                    }
                    let feeds: Vec<_> = run
                        .members
                        .iter()
                        .filter_map(|member| {
                            let cluster = member.context();
                            let (pin, thresholds) = followed.get(cluster)?;
                            let may_read = pin
                                .as_ref()
                                .is_some_and(|pin| ws.row_pin_changed(cluster, pin, cx).is_none());
                            Some((
                                cluster.to_owned(),
                                ws.admitted_feed(member, may_read, cx),
                                *thresholds,
                            ))
                        })
                        .collect();
                    Some((feeds, run.usage.sources.clone()))
                }) else {
                    break;
                };
                let sources = cx
                    .background_spawn(async move {
                        let sources: MemberSources = feeds
                            .into_iter()
                            .map(|(cluster, feed, thresholds)| {
                                let source = UsageSource::after(
                                    subject,
                                    feed.as_ref(),
                                    previous.get(&cluster).map(|(s, _)| s),
                                );
                                (cluster, (source, thresholds))
                            })
                            .collect();
                        (sources != *previous).then(|| Arc::new(sources))
                    })
                    .await;
                if let Some(sources) = sources
                    && this
                        .update(cx, |ws, cx| ws.set_usage_sources(&followed, sources, cx))
                        .is_err()
                {
                    break;
                }
            }
        });
        let run = self.sets.running.as_mut().expect("open set");
        for (cluster, (pin, _)) in run.usage.gates.iter() {
            if pin.is_some() && gates.get(cluster).is_none_or(|(now, _)| now != pin) {
                Arc::make_mut(&mut run.usage.sources).remove(cluster);
                run.usage.revoked += 1;
                run.list
                    .update(cx, |list, cx| list.forget_usage(cluster, cx));
            }
        }
        run.usage.gates = gates;
        run.usage.follow = follow;
    }

    /// Has pod usage polled for exactly the members the open list shows it for: none while a
    /// screen covers the list or the kind shows no pod usage, and never for a member whose row
    /// may not be read, such as one whose context now points elsewhere.
    pub(in crate::ui::workspace) fn hold_set_usage(&mut self, cx: &mut Context<Self>) {
        let Some(run) = &self.sets.running else {
            return;
        };
        let covered = self.usage_panes_covered(cx) || self.set_detail_alone();
        let need = UsageSubject::of(&run.kind)
            .as_ref()
            .and_then(UsageSubject::need)
            .filter(|_| !covered);
        let readable: Vec<String> = match need {
            Some(_) => run
                .members
                .iter()
                .filter(|member| {
                    // The admitted endpoint's feed only: a context that now points elsewhere
                    // has none.
                    self.set_row_refusal(member.context(), cx).is_none()
                        && self.admitted_feed(member, true, cx).is_some()
                })
                .map(|member| member.context().to_owned())
                .collect(),
            None => Vec::new(),
        };
        let core = self.model.read(cx).core().clone();
        let run = self.sets.running.as_mut().expect("open set");
        run.usage.covered = covered;
        match need {
            Some(need) => {
                run.usage
                    .interests
                    .hold(&core, need, readable.iter().map(String::as_str));
            }
            None => run.usage.interests.clear(),
        }
    }

    fn set_usage_sources(
        &mut self,
        gates: &Arc<Gates>,
        sources: Arc<MemberSources>,
        cx: &mut Context<Self>,
    ) {
        let Some(run) = &mut self.sets.running else {
            return;
        };
        if !Arc::ptr_eq(gates, &run.usage.gates) {
            return;
        }
        for (cluster, (source, _)) in sources.iter() {
            if !source.has_readings()
                && run
                    .usage
                    .sources
                    .get(cluster)
                    .is_some_and(|(s, _)| s.has_readings())
            {
                run.usage.revoked += 1;
                run.list
                    .update(cx, |list, cx| list.forget_usage(cluster, cx));
            }
        }
        run.usage.sources = sources;
        self.rebuild_combined(cx);
    }
}

#[cfg(test)]
mod tests {
    use super::super::tests::{connect, open_both, open_quiet_workspace, pods_of, select_row};
    use super::{Arc, Task, Thresholds, UsageSource};
    use crate::ui::support_tests::TestWorkspace;
    use flint_core::metrics::{ContainerMetrics, PodMetrics, Usage};
    use gpui_kit::test::TestWindowExt as _;
    use gpui_kit::{App, AppContext as _, TestAppContext};
    use serde_json::Value;

    #[gpui_kit::test]
    async fn losing_a_member_revokes_its_cells_and_drops_a_late_poll(cx: &mut TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let t = open_quiet_workspace(cx, dir.path()).await;
        for cluster in ["kind-alpha", "kind-beta"] {
            connect(cx, &t, cluster);
        }
        open_both(cx, &t).await;
        let sources = Arc::new(
            ["kind-alpha", "kind-beta"]
                .map(|cluster| {
                    let metrics = PodMetrics {
                        namespace: "default".into(),
                        name: "web".into(),
                        timestamp: Some(jiff::Timestamp::from_second(100).unwrap()),
                        window: Some(jiff::SignedDuration::from_secs(10)),
                        containers: vec![ContainerMetrics {
                            name: "app".into(),
                            usage: Usage {
                                cpu: "9m".parse().unwrap(),
                                memory: "10Mi".parse().unwrap(),
                            },
                        }],
                    };
                    let samples = [(
                        (metrics.namespace.clone(), metrics.name.clone()),
                        metrics.sample(),
                    )];
                    (
                        cluster.to_owned(),
                        (
                            UsageSource::Pods(Arc::new(samples.into()), None),
                            Thresholds::default(),
                        ),
                    )
                })
                .into(),
        );
        let gates = t.workspace.update(cx, |ws, cx| {
            let run = ws.sets.running.as_mut().unwrap();
            run.usage.follow = Task::ready(());
            let gates = run.usage.gates.clone();
            ws.set_usage_sources(&gates, Arc::clone(&sources), cx);
            gates
        });
        cx.run_until_parked();
        // Newer readings leave a build in flight publishable; taking readings away does not.
        let newer = Arc::new((*sources).clone());
        t.workspace.update(cx, |ws, cx| {
            let before = ws.sets.running.as_ref().unwrap().usage.revoked;
            ws.set_usage_sources(&gates, newer, cx);
            assert_eq!(ws.sets.running.as_ref().unwrap().usage.revoked, before);
        });
        cx.run_until_parked();
        t.workspace.update(cx, |ws, cx| {
            let revoked = ws.sets.running.as_ref().unwrap().usage.revoked;
            let list = ws.sets.running.as_ref().unwrap().list.clone();
            let cpu = |cluster: &str, cx: &App| {
                list.read(cx)
                    .view_state()
                    .rows
                    .into_iter()
                    .find(|r| r.cells_by_column["Cluster"] == cluster)
                    .unwrap()
                    .cells_by_column["CPU"]
                    .clone()
            };
            assert_eq!(cpu("kind-beta", cx), "9m");
            ws.discard_member_for_test("kind-beta", cx);
            assert!(ws.sets.running.as_ref().unwrap().usage.revoked > revoked);
            ws.set_usage_sources(&gates, sources, cx);
            assert_eq!(cpu("kind-beta", cx), "");
            assert_eq!(cpu("kind-alpha", cx), "9m");
            assert!(
                !ws.sets
                    .running
                    .as_ref()
                    .unwrap()
                    .usage
                    .sources
                    .contains_key("kind-beta")
            );
        });
    }

    /// What covers the set's list.
    #[derive(Clone, Copy, Debug)]
    enum Cover {
        Home,
        Dashboard,
        Settings,
    }

    fn redraw(cx: &mut TestAppContext, t: &TestWorkspace) {
        t.workspace.update(cx, |_, cx| cx.notify());
        cx.update_window(t.window, |_, window, cx| window.render_frame(cx))
            .unwrap();
        cx.run_until_parked();
    }

    /// (merges of the members started, filter-and-sort jobs started) of the open set's list.
    fn costs(cx: &mut TestAppContext, t: &TestWorkspace) -> (usize, usize) {
        cx.run_until_parked();
        t.workspace.read_with(cx, |ws, cx| {
            let run = ws.sets.running.as_ref().unwrap();
            (run.merges, run.list.read(cx).computes())
        })
    }

    /// The set's list rows as (cluster, name, CPU).
    fn listed(cx: &mut TestAppContext, t: &TestWorkspace) -> Vec<(String, String, String)> {
        cx.run_until_parked();
        t.workspace.read_with(cx, |ws, cx| {
            let run = ws.sets.running.as_ref().unwrap();
            let mut rows: Vec<_> = run
                .list
                .read(cx)
                .view_state()
                .rows
                .into_iter()
                .map(|r| {
                    (
                        r.cells_by_column["Cluster"].clone(),
                        r.name,
                        r.cells_by_column.get("CPU").cloned().unwrap_or_default(),
                    )
                })
                .collect();
            rows.sort();
            rows
        })
    }

    fn cpu_sources(clusters: &[&str], cpu: &str) -> Arc<super::MemberSources> {
        Arc::new(
            clusters
                .iter()
                .map(|cluster| {
                    let metrics = PodMetrics {
                        namespace: "default".into(),
                        name: "web".into(),
                        timestamp: Some(jiff::Timestamp::from_second(100).unwrap()),
                        window: Some(jiff::SignedDuration::from_secs(10)),
                        containers: vec![ContainerMetrics {
                            name: "app".into(),
                            usage: Usage {
                                cpu: cpu.parse().unwrap(),
                                memory: "10Mi".parse().unwrap(),
                            },
                        }],
                    };
                    let samples = [(
                        (metrics.namespace.clone(), metrics.name.clone()),
                        metrics.sample(),
                    )];
                    (
                        (*cluster).to_owned(),
                        (
                            UsageSource::Pods(Arc::new(samples.into()), None),
                            Thresholds::default(),
                        ),
                    )
                })
                .collect(),
        )
    }

    async fn cover_the_set_list(cx: &mut TestAppContext, t: &TestWorkspace, cover: Cover) {
        match cover {
            Cover::Home => t.dispatch(cx, "workspace::OpenHome", Value::Null).unwrap(),
            Cover::Dashboard => t
                .dispatch(cx, "cluster_sets::OpenClusterSetDashboard", Value::Null)
                .unwrap(),
            Cover::Settings => t.dispatch(cx, "flint::OpenSettings", Value::Null).unwrap(),
        };
        redraw(cx, t);
        let shown = t.workspace.read_with(cx, |ws, cx| {
            ws.sets.running.as_ref().unwrap().list.read(cx).is_shown()
        });
        assert_eq!(shown, matches!(cover, Cover::Settings), "{cover:?}");
    }

    fn uncover_the_set_list(cx: &mut TestAppContext, t: &TestWorkspace, cover: Cover) {
        let workspace = t.workspace.clone();
        if let Cover::Settings = cover {
            t.press(cx, "escape");
        } else {
            cx.update_window(t.window, |_, window, cx| {
                workspace.update(cx, |ws, cx| match cover {
                    Cover::Dashboard => ws.close_set_dashboard(window, cx),
                    _ => ws.leave_home(),
                })
            })
            .unwrap();
        }
        redraw(cx, t);
    }

    async fn a_covered_set_list_merges_nothing_until_it_is_shown(
        cx: &mut TestAppContext,
        cover: Cover,
    ) {
        let dir = tempfile::tempdir().unwrap();
        let t = open_quiet_workspace(cx, dir.path()).await;
        for cluster in ["kind-alpha", "kind-beta"] {
            connect(cx, &t, cluster);
        }
        open_both(cx, &t).await;
        t.workspace.update(cx, |ws, _| {
            ws.sets.running.as_mut().unwrap().usage.follow = Task::ready(());
        });
        cover_the_set_list(cx, &t, cover).await;
        let before = costs(cx, &t);

        // Rows, readings and a later reading arrive while the list is covered; a pod goes.
        let gates = t.workspace.read_with(cx, |ws, _| {
            ws.sets.running.as_ref().unwrap().usage.gates.clone()
        });
        let workspace = t.workspace.clone();
        cx.update_window(t.window, |_, window, cx| {
            workspace.update(cx, |ws, cx| {
                ws.feed_member(pods_of("kind-alpha", &[("default", "api", 1)]), window, cx);
                ws.feed_member(
                    pods_of("kind-beta", &[("default", "web", 2), ("default", "job", 1)]),
                    window,
                    cx,
                );
                ws.set_usage_sources(&gates, cpu_sources(&["kind-beta"], "9m"), cx);
                ws.set_usage_sources(&gates, cpu_sources(&["kind-beta"], "12m"), cx);
            })
        })
        .unwrap();
        assert_eq!(costs(cx, &t), before, "{cover:?}: a covered list worked");
        let rows = listed(cx, &t);
        assert!(
            rows.is_empty(),
            "{cover:?}: a covered list reported rows: {rows:?}"
        );
        let selected = t.workspace.read_with(cx, |ws, cx| {
            ws.sets
                .running
                .as_ref()
                .unwrap()
                .list
                .read(cx)
                .selected_object()
        });
        assert!(selected.is_none());

        uncover_the_set_list(cx, &t, cover);
        assert_eq!(
            costs(cx, &t),
            (before.0 + 1, before.1 + 1),
            "{cover:?}: one merge and one compute when shown"
        );
        assert_eq!(
            listed(cx, &t),
            [
                ("kind-alpha".to_owned(), "api".to_owned(), String::new()),
                ("kind-beta".to_owned(), "job".to_owned(), "—".to_owned()),
                ("kind-beta".to_owned(), "web".to_owned(), "12m".to_owned()),
            ],
            "{cover:?}: the newest rows, and no pod that was removed"
        );
        // A selection works again on the rows that are listed.
        select_row(cx, &t, "kind-beta");

        // Shown again with nothing changed meanwhile: nothing to do.
        let settled = costs(cx, &t);
        cover_the_set_list(cx, &t, cover).await;
        uncover_the_set_list(cx, &t, cover);
        assert_eq!(costs(cx, &t), settled, "{cover:?}");
    }

    #[gpui_kit::test]
    async fn home_over_the_set_list_merges_nothing_until_it_is_shown(cx: &mut TestAppContext) {
        a_covered_set_list_merges_nothing_until_it_is_shown(cx, Cover::Home).await;
    }

    #[gpui_kit::test]
    async fn the_dashboard_over_the_set_list_merges_nothing_until_it_is_shown(
        cx: &mut TestAppContext,
    ) {
        a_covered_set_list_merges_nothing_until_it_is_shown(cx, Cover::Dashboard).await;
    }

    // Settings leaves the list in view around its modal, so the list stays live.
    #[gpui_kit::test]
    async fn settings_over_the_set_list_leaves_it_live(cx: &mut TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let t = open_quiet_workspace(cx, dir.path()).await;
        for cluster in ["kind-alpha", "kind-beta"] {
            connect(cx, &t, cluster);
        }
        open_both(cx, &t).await;
        t.dispatch(cx, "flint::OpenSettings", Value::Null).unwrap();
        redraw(cx, &t);
        feed(cx, &t, "kind-alpha", &[("default", "api", 1)]);
        let names: Vec<_> = listed(cx, &t)
            .into_iter()
            .map(|(cluster, name, _)| (cluster, name))
            .collect();
        let pair = |cluster: &str, name: &str| (cluster.to_owned(), name.to_owned());
        assert_eq!(names, [pair("kind-alpha", "api"), pair("kind-beta", "web")]);
    }

    // Not parked after it is shown: the merge has not landed, so no old row is current.
    #[gpui_kit::test]
    async fn a_set_list_shown_again_reports_no_current_rows_until_the_merge_lands(
        cx: &mut TestAppContext,
    ) {
        let dir = tempfile::tempdir().unwrap();
        let t = open_quiet_workspace(cx, dir.path()).await;
        for cluster in ["kind-alpha", "kind-beta"] {
            connect(cx, &t, cluster);
        }
        open_both(cx, &t).await;
        select_row(cx, &t, "kind-beta");
        cover_the_set_list(cx, &t, Cover::Home).await;
        let workspace = t.workspace.clone();
        cx.update_window(t.window, |_, window, cx| {
            workspace.update(cx, |ws, cx| {
                ws.feed_member(pods_of("kind-alpha", &[("default", "api", 1)]), window, cx);
            })
        })
        .unwrap();
        cx.run_until_parked();
        let workspace = t.workspace.clone();
        cx.update_window(t.window, |_, window, cx| {
            workspace.update(cx, |ws, _| ws.leave_home());
            window.render_frame(cx);
        })
        .unwrap();
        let current = |cx: &mut TestAppContext| {
            t.workspace.read_with(cx, |ws, cx| {
                let list = ws.sets.running.as_ref().unwrap().list.read(cx);
                (
                    list.is_shown(),
                    list.is_out_of_date(),
                    list.selected_object().is_some(),
                    list.view_state().rows.len(),
                )
            })
        };
        assert_eq!(
            current(cx),
            (true, true, false, 0),
            "before the merge lands"
        );
        cx.run_until_parked();
        let (shown, out_of_date, _, rows) = current(cx);
        assert!(
            shown && !out_of_date && rows == 2,
            "{shown} {out_of_date} {rows}"
        );
    }

    // The merge fails while the list was covered: it keeps saying it is loading, shows no old
    // row as current, tries once more, and recovers when the rows can be merged.
    #[gpui_kit::test]
    async fn a_failed_merge_leaves_a_covered_list_loading_and_recovers(cx: &mut TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let t = open_quiet_workspace(cx, dir.path()).await;
        for cluster in ["kind-alpha", "kind-beta"] {
            connect(cx, &t, cluster);
        }
        open_both(cx, &t).await;
        cover_the_set_list(cx, &t, Cover::Home).await;
        let before = costs(cx, &t).0;
        let workspace = t.workspace.clone();
        cx.update_window(t.window, |_, window, cx| {
            workspace.update(cx, |ws, cx| {
                // The same cluster twice cannot be merged.
                let run = ws.sets.running.as_mut().unwrap();
                let twice = run.snapshots[0].clone();
                run.snapshots.push(twice);
                ws.feed_member(pods_of("kind-alpha", &[("default", "api", 1)]), window, cx);
            })
        })
        .unwrap();
        uncover_the_set_list(cx, &t, Cover::Home);
        let state = |cx: &mut TestAppContext| {
            t.workspace.read_with(cx, |ws, cx| {
                let list = ws.sets.running.as_ref().unwrap().list.read(cx);
                (list.is_out_of_date(), list.view_state().rows.len())
            })
        };
        assert_eq!(state(cx), (true, 0), "old rows shown as current");
        assert_eq!(costs(cx, &t).0, before + 2, "one try and one more");

        // Fixed: the next change merges and the list is current again.
        let workspace = t.workspace.clone();
        cx.update_window(t.window, |_, window, cx| {
            workspace.update(cx, |ws, cx| {
                ws.sets.running.as_mut().unwrap().snapshots.pop();
                ws.feed_member(pods_of("kind-alpha", &[("default", "api", 1)]), window, cx);
            })
        })
        .unwrap();
        let merges = costs(cx, &t).0;
        assert_eq!(merges, before + 3, "the recovery cost one merge");
        assert_eq!(state(cx), (false, 2));
        let owed = t.workspace.read_with(cx, |ws, cx| {
            ws.sets
                .running
                .as_ref()
                .unwrap()
                .list
                .read(cx)
                .is_source_owed()
        });
        assert!(!owed, "a merge that succeeded still owed one");
    }

    /// A set with `kind-beta`'s row selected and its detail alone in a narrow window.
    async fn narrow_with_a_detail_open(
        cx: &mut TestAppContext,
        dir: &std::path::Path,
    ) -> TestWorkspace {
        use gpui_kit::{px, size};
        let t = open_quiet_workspace(cx, dir).await;
        for cluster in ["kind-alpha", "kind-beta"] {
            connect(cx, &t, cluster);
        }
        open_both(cx, &t).await;
        select_row(cx, &t, "kind-beta");
        cx.run_until_parked();
        gpui_kit::VisualTestContext::from_window(t.window, cx)
            .simulate_resize(size(px(500.), px(700.)));
        redraw(cx, &t);
        redraw(cx, &t);
        let alone = t.workspace.read_with(cx, |ws, _| ws.set_detail_alone());
        assert!(alone, "a narrow window shows the detail alone");
        t
    }

    fn feed(cx: &mut TestAppContext, t: &TestWorkspace, cluster: &str, rows: &[(&str, &str, i64)]) {
        let workspace = t.workspace.clone();
        let snapshot = pods_of(cluster, rows);
        cx.update_window(t.window, |_, window, cx| {
            workspace.update(cx, |ws, cx| ws.feed_member(snapshot, window, cx))
        })
        .unwrap();
        redraw(cx, t);
    }

    // The detail on screen keeps its list working: a deleted object is marked gone.
    #[gpui_kit::test]
    async fn a_detail_alone_in_a_narrow_window_learns_its_object_is_gone(cx: &mut TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let t = narrow_with_a_detail_open(cx, dir.path()).await;
        feed(cx, &t, "kind-beta", &[("default", "api", 2)]);
        let gone = t.workspace.read_with(cx, |ws, cx| {
            ws.detail_view().is_some_and(|d| d.read(cx).is_gone())
        });
        assert!(gone, "the deleted object was still shown as live");
    }

    // Stepping through the rows still works after an update behind a narrow window's detail.
    #[gpui_kit::test]
    async fn stepping_works_after_an_update_behind_a_narrow_detail(cx: &mut TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let t = narrow_with_a_detail_open(cx, dir.path()).await;
        feed(
            cx,
            &t,
            "kind-alpha",
            &[("default", "web", 1), ("default", "zed", 1)],
        );
        let selected = |cx: &mut TestAppContext| {
            t.workspace.read_with(cx, |ws, cx| {
                ws.sets
                    .running
                    .as_ref()
                    .unwrap()
                    .list
                    .read(cx)
                    .selected()
                    .cloned()
            })
        };
        // A step moves the detail, and the layout then gives it focus again: focus the list
        // before each key, as one pressing it with the list in front would have it.
        let step = |cx: &mut TestAppContext, action: &str| {
            let workspace = t.workspace.clone();
            cx.update_window(t.window, |_, window, cx| {
                let handle = workspace
                    .read(cx)
                    .sets
                    .running
                    .as_ref()
                    .unwrap()
                    .list
                    .read(cx)
                    .focus_handle()
                    .clone();
                window.focus(&handle, cx);
            })
            .unwrap();
            t.dispatch(cx, action, Value::Null).unwrap();
        };
        let before = selected(cx);
        step(cx, "resource_list::SelectFirst");
        let first = selected(cx);
        assert!(
            first.is_some() && first != before,
            "stepping did nothing: {before:?} {first:?}"
        );
    }

    // The rule for a set's list and detail agrees with the frame, and a covered set's selection
    // stays, whatever key is pressed.
    #[gpui_kit::test]
    async fn a_covered_sets_selection_stays(cx: &mut TestAppContext) {
        for cover in [Cover::Home, Cover::Dashboard, Cover::Settings] {
            let dir = tempfile::tempdir().unwrap();
            let t = open_quiet_workspace(cx, dir.path()).await;
            for cluster in ["kind-alpha", "kind-beta"] {
                connect(cx, &t, cluster);
            }
            open_both(cx, &t).await;
            select_row(cx, &t, "kind-beta");
            redraw(cx, &t);
            let state = |cx: &mut TestAppContext| {
                t.workspace.read_with(cx, |ws, cx| {
                    let run = ws.sets.running.as_ref().unwrap();
                    (
                        ws.drawn_panes(cx).list,
                        ws.shown_detail(cx).is_ok(),
                        run.list.read(cx).selected().cloned(),
                    )
                })
            };
            let before = state(cx);
            assert!(before.0 && before.1 && before.2.is_some());
            cover_the_set_list(cx, &t, cover).await;
            // The dashboard clears the selection as it opens.
            let covered = state(cx);
            if !matches!(cover, Cover::Settings) {
                t.focus_workspace(cx);
                for key in ["home", "end", "up", "down", "escape"] {
                    t.press(cx, key);
                }
            }
            for action in ["SelectFirst", "SelectLast", "CloseDetail"] {
                let name = format!("resource_list::{action}");
                assert!(t.dispatch(cx, &name, Value::Null).is_err(), "{name}");
            }
            let after = state(cx);
            assert!(!after.1, "{cover:?} leaves the object out of reach");
            assert_eq!(after.2, covered.2, "{cover:?} moved the selection");
        }
    }

    // Home, End and the arrows step through a set's rows one after another with only the detail on
    // screen, with no focus set by hand between them.
    #[gpui_kit::test]
    async fn keys_step_more_than_once_behind_a_narrow_detail(cx: &mut TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let t = narrow_with_a_detail_open(cx, dir.path()).await;
        feed(
            cx,
            &t,
            "kind-alpha",
            &[("default", "web", 1), ("default", "zed", 1)],
        );
        let shown = |cx: &mut TestAppContext| {
            redraw(cx, &t);
            let alone = t.workspace.read_with(cx, |ws, _| ws.set_detail_alone());
            assert!(alone, "the detail stays alone in front");
            t.workspace.read_with(cx, |ws, cx| {
                let detail = ws.detail_view().unwrap();
                let object = detail.read(cx).object();
                (object.cluster.to_string(), object.name.clone())
            })
        };
        let mut seen = Vec::new();
        for key in ["home", "end", "home", "down", "up", "end"] {
            t.press(cx, key);
            seen.push(shown(cx));
        }
        let (first, last) = (seen[0].clone(), seen[1].clone());
        assert_ne!(first, last, "{seen:?}");
        assert_eq!(seen[2], first, "{seen:?}");
        assert_ne!(seen[3], first, "{seen:?}");
        assert_eq!(seen[4], first, "{seen:?}");
        assert_eq!(seen[5], last, "{seen:?}");
    }

    // Discard on an unapplied edit opens the row asked for, though the list updated meanwhile.
    #[gpui_kit::test]
    async fn discard_opens_the_chosen_row_after_an_update(cx: &mut TestAppContext) {
        use super::super::super::unapplied_tests::{answered, asked, type_edit};
        let dir = tempfile::tempdir().unwrap();
        let t = narrow_with_a_detail_open(cx, dir.path()).await;
        cx.update_window(t.window, |_, window, _| window.activate_window())
            .unwrap();
        let detail = t.detail(cx).expect("the row's detail");
        type_edit(cx, &t, &detail, "default", "web");
        feed(
            cx,
            &t,
            "kind-alpha",
            &[("default", "web", 1), ("default", "zed", 1)],
        );
        t.dispatch(
            cx,
            "combined_list::SelectCombinedRow",
            serde_json::json!({ "cluster": "kind-alpha", "uid": "uid-zed" }),
        )
        .unwrap();
        asked(cx, &t).await;
        t.click(cx, "ok");
        answered(cx, &t).await;
        let shown = t.workspace.read_with(cx, |ws, cx| {
            ws.detail_view().map(|d| d.read(cx).object().name.clone())
        });
        assert_eq!(shown.as_deref(), Some("zed"));
    }

    /// One step of the random test: what is done to a set whose list may be covered.
    #[derive(Clone, Copy, Debug)]
    enum Step {
        Cover,
        Uncover,
        FeedAlpha(u8),
        FeedBeta(u8),
        Park,
        DropBeta,
    }

    /// The kind a set shows. Pods have usage readings, whose follow-up merges can hide a missed
    /// merge; deployments have none, so nothing else starts a merge.
    #[derive(Clone, Copy, Debug)]
    enum Flavor {
        Pods,
        Deployments,
    }

    fn kind_of(flavor: Flavor) -> flint_core::KindId {
        match flavor {
            Flavor::Pods => flint_core::KindId::pods(),
            Flavor::Deployments => flint_core::KindId::new("apps", "deployments"),
        }
    }

    fn snap(
        flavor: Flavor,
        cluster: &str,
        rows: &[(&str, &str, i64)],
    ) -> Arc<flint_core::KindSnapshot> {
        let mut s = (*crate::ui::support_tests::objects(
            kind_of(flavor),
            rows,
            flint_core::SyncState::Synced,
            1,
        ))
        .clone();
        s.cluster = cluster.into();
        Arc::new(s)
    }

    fn draw_now(cx: &mut TestAppContext, t: &TestWorkspace) {
        t.workspace.update(cx, |_, cx| cx.notify());
        cx.update_window(t.window, |_, window, cx| window.render_frame(cx))
            .unwrap();
    }

    /// Covers the set's list with Home, or shows it again, and draws once, without letting work
    /// that was started finish. Asserts the list followed: a cover that does nothing would make
    /// every test around it pass.
    fn set_cover(cx: &mut TestAppContext, t: &TestWorkspace, covered: bool) {
        let workspace = t.workspace.clone();
        cx.update_window(t.window, |_, window, cx| {
            if covered {
                crate::ui::registry::dispatch("workspace::OpenHome", Value::Null, window, cx)
                    .unwrap();
            } else {
                workspace.update(cx, |ws, _| ws.leave_home());
            }
        })
        .unwrap();
        draw_now(cx, t);
        let shown = t.workspace.read_with(cx, |ws, cx| {
            ws.sets.running.as_ref().unwrap().list.read(cx).is_shown()
        });
        assert_eq!(shown, !covered, "the list did not follow the cover");
    }

    fn rows_of(variant: u8) -> Vec<(&'static str, &'static str, i64)> {
        let extra = ["a", "b", "c"][usize::from(variant % 3)];
        vec![("default", "web", 1), ("default", extra, 1)]
    }

    fn feed_one(
        cx: &mut TestAppContext,
        t: &TestWorkspace,
        flavor: Flavor,
        cluster: &str,
        rows: &[(&str, &str, i64)],
    ) {
        let workspace = t.workspace.clone();
        let snapshot = snap(flavor, cluster, rows);
        cx.update_window(t.window, |_, window, cx| {
            workspace.update(cx, |ws, cx| ws.feed_member(snapshot, window, cx))
        })
        .unwrap();
    }

    /// A set of both members showing `flavor`'s kind with `rows_of(0)` each, nothing owed. The
    /// members' own feeds are stopped, as they would overwrite what the test feeds.
    async fn open_set_of(
        cx: &mut TestAppContext,
        dir: &std::path::Path,
        flavor: Flavor,
    ) -> TestWorkspace {
        let t = open_quiet_workspace(cx, dir).await;
        for cluster in ["kind-alpha", "kind-beta"] {
            connect(cx, &t, cluster);
        }
        open_both(cx, &t).await;
        if let Flavor::Deployments = flavor {
            let workspace = t.workspace.clone();
            cx.update_window(t.window, |_, window, cx| {
                workspace.update(cx, |ws, cx| {
                    ws.show_set_kind(kind_of(flavor), "Deployments".into(), window, cx)
                })
            })
            .unwrap();
        }
        t.workspace.update(cx, |ws, _| {
            ws.sets.running.as_mut().unwrap()._feeds.clear();
        });
        for cluster in ["kind-alpha", "kind-beta"] {
            feed_one(cx, &t, flavor, cluster, &rows_of(0));
        }
        cx.run_until_parked();
        let (out_of_date, names) = state_of_list(cx, &t);
        assert!(!out_of_date, "{flavor:?}: the set did not open current");
        assert_eq!(
            names,
            [
                "kind-alpha/a",
                "kind-alpha/web",
                "kind-beta/a",
                "kind-beta/web"
            ],
            "{flavor:?}"
        );
        t
    }

    fn state_of_list(cx: &mut TestAppContext, t: &TestWorkspace) -> (bool, Vec<String>) {
        let out_of_date = t.workspace.read_with(cx, |ws, cx| {
            ws.sets
                .running
                .as_ref()
                .unwrap()
                .list
                .read(cx)
                .is_out_of_date()
        });
        let names = listed(cx, t)
            .into_iter()
            .map(|(cluster, name, _)| format!("{cluster}/{name}"))
            .collect();
        (out_of_date, names)
    }

    fn building(cx: &mut TestAppContext, t: &TestWorkspace) -> bool {
        t.workspace
            .read_with(cx, |ws, _| ws.sets.running.as_ref().unwrap().building)
    }

    // Whatever order covering, showing, member changes and merges come in, a list shown again
    // with all the work done is current and shows what a fresh merge of the members shows.
    #[gpui_kit::test]
    async fn a_shown_list_ends_current_after_any_order_of_events(cx: &mut TestAppContext) {
        let mut seed = 0x9e37_79b9_u64;
        let mut next = move || {
            seed = seed
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            (seed >> 33) as u32
        };
        for round in 0..120 {
            let flavor = if round % 2 == 0 {
                Flavor::Deployments
            } else {
                Flavor::Pods
            };
            let dir = tempfile::tempdir().unwrap();
            let t = open_set_of(cx, dir.path(), flavor).await;
            let (mut alpha, mut beta, mut beta_left) = (rows_of(0), rows_of(0), false);
            let mut log = Vec::new();
            for _ in 0..10 {
                let step = match next() % 7 {
                    0 | 1 => Step::Cover,
                    2 => Step::Uncover,
                    3 => Step::FeedAlpha((next() % 3) as u8),
                    4 => Step::FeedBeta((next() % 3) as u8),
                    5 => Step::Park,
                    _ => Step::DropBeta,
                };
                log.push(step);
                let workspace = t.workspace.clone();
                match step {
                    Step::Cover => set_cover(cx, &t, true),
                    Step::Uncover => set_cover(cx, &t, false),
                    Step::FeedAlpha(v) => {
                        alpha = rows_of(v);
                        feed_one(cx, &t, flavor, "kind-alpha", &alpha);
                    }
                    Step::FeedBeta(v) if !beta_left => {
                        beta = rows_of(v);
                        feed_one(cx, &t, flavor, "kind-beta", &beta);
                    }
                    Step::FeedBeta(_) => {}
                    Step::Park => cx.run_until_parked(),
                    Step::DropBeta if !beta_left => {
                        beta_left = true;
                        workspace.update(cx, |ws, cx| ws.discard_member_for_test("kind-beta", cx));
                    }
                    Step::DropBeta => {}
                }
            }
            // Shown again, all the work done.
            set_cover(cx, &t, false);
            redraw(cx, &t);
            redraw(cx, &t);
            let (out_of_date, shown) = state_of_list(cx, &t);
            assert!(
                !out_of_date,
                "round {round} {flavor:?}: still loading after {log:?}"
            );
            let mut expected: Vec<String> = alpha
                .iter()
                .map(|r| format!("kind-alpha/{}", r.1))
                .collect();
            if !beta_left {
                expected.extend(beta.iter().map(|r| format!("kind-beta/{}", r.1)));
            }
            expected.sort();
            assert_eq!(shown, expected, "round {round} {flavor:?}: {log:?}");
        }
    }

    // Changed while covered, shown and covered again before the merge lands, then shown again
    // with nothing more arriving: the list must still end current.
    async fn covered_again_before_its_merge_lands(cx: &mut TestAppContext, flavor: Flavor) {
        let dir = tempfile::tempdir().unwrap();
        let t = open_set_of(cx, dir.path(), flavor).await;
        let cover = |cx: &mut TestAppContext, covered: bool| set_cover(cx, &t, covered);
        cover(cx, true);
        feed_one(cx, &t, flavor, "kind-alpha", &rows_of(1));
        cover(cx, false);
        assert!(building(cx, &t), "the merge should be in flight");
        cover(cx, true);
        assert!(building(cx, &t), "still in flight when covered again");
        cx.run_until_parked();
        cover(cx, false);
        redraw(cx, &t);
        redraw(cx, &t);
        let (out_of_date, names) = state_of_list(cx, &t);
        assert!(!out_of_date, "{flavor:?}: still loading");
        assert_eq!(
            names,
            [
                "kind-alpha/b",
                "kind-alpha/web",
                "kind-beta/a",
                "kind-beta/web"
            ]
        );
    }

    #[gpui_kit::test]
    async fn a_pod_list_covered_again_before_its_merge_lands_ends_current(cx: &mut TestAppContext) {
        covered_again_before_its_merge_lands(cx, Flavor::Pods).await;
    }

    #[gpui_kit::test]
    async fn a_list_without_usage_covered_again_before_its_merge_lands_ends_current(
        cx: &mut TestAppContext,
    ) {
        covered_again_before_its_merge_lands(cx, Flavor::Deployments).await;
    }

    // A kind shown while the list is covered, after a change that is owed a merge, and nothing
    // more arriving: shown again, the list is current (it has no rows of the new kind yet).
    #[gpui_kit::test]
    async fn a_kind_switched_while_covered_ends_current(cx: &mut TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let t = open_set_of(cx, dir.path(), Flavor::Pods).await;
        set_cover(cx, &t, true);
        feed_one(cx, &t, Flavor::Pods, "kind-alpha", &rows_of(1));
        let workspace = t.workspace.clone();
        cx.update_window(t.window, |_, window, cx| {
            workspace.update(cx, |ws, cx| {
                ws.show_set_kind(
                    kind_of(Flavor::Deployments),
                    "Deployments".into(),
                    window,
                    cx,
                )
            })
        })
        .unwrap();
        t.workspace.update(cx, |ws, _| {
            ws.sets.running.as_mut().unwrap()._feeds.clear();
        });
        cx.run_until_parked();
        set_cover(cx, &t, false);
        redraw(cx, &t);
        redraw(cx, &t);
        let (out_of_date, names) = state_of_list(cx, &t);
        assert!(!out_of_date, "still loading");
        assert!(names.is_empty(), "{names:?}");
        // And its rows, when they come, are shown.
        for cluster in ["kind-alpha", "kind-beta"] {
            feed_one(
                cx,
                &t,
                Flavor::Deployments,
                cluster,
                &[("default", "shop", 1)],
            );
        }
        redraw(cx, &t);
        let (out_of_date, names) = state_of_list(cx, &t);
        assert!(!out_of_date);
        assert_eq!(names, ["kind-alpha/shop", "kind-beta/shop"]);
    }
}
