//! Keeps each dock tab's cluster mark current: its colour tag and access, and whether it is
//! another cluster than the one the main area shows (UP-42). A session outlives navigation, so
//! both can change while its tab stays open.

use std::collections::BTreeSet;

use gpui_kit::{App, Context, Window};

use super::super::cluster_chip::{Elsewhere, TabMark};
use super::super::cluster_tag::ClusterMark;
use super::super::dock::DockTab;
use super::super::dock_model::TabCluster;
use super::super::registry::ShowClusterSessions;
use super::Workspace;

impl Workspace {
    /// The tab to show for what is open on `cluster`: the next one after the tab shown.
    pub(super) fn next_session_tab(&self, cluster: &str, cx: &App) -> Option<u64> {
        let now = TabCluster::new(cluster, self.shown_server(cluster, cx).as_deref());
        self.dock.read(cx).next_session_tab(&now, cx)
    }

    /// The sidebar's `N live`: shows the dock on what is open on the action's cluster, a tab at
    /// a time, without selecting that cluster.
    pub(super) fn show_cluster_sessions(
        &mut self,
        action: &ShowClusterSessions,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(id) = self.next_session_tab(&action.cluster, cx) else {
            return;
        };
        let forwards = match self.dock.read(cx).tab(id) {
            Some(DockTab::Forwards(view)) => Some(view.clone()),
            _ => None,
        };
        self.dock.update(cx, |dock, cx| dock.show(id, window, cx));
        if let Some(view) = forwards {
            let server = self.shown_server(&action.cluster, cx);
            let now = TabCluster::new(action.cluster.as_str(), server.as_deref());
            view.update(cx, |view, cx| {
                if let Some(row) = view.first_on(&now) {
                    view.show_row(row, window, cx);
                }
            });
        }
    }

    /// Tells the dock what each tab's cluster shows now, as the workspace draws, so a changed tag
    /// or selection shows in the same frame.
    pub(super) fn follow_dock_clusters(&mut self, cx: &mut Context<Self>) {
        if self.dock.read(cx).tab_count() == 0 {
            return;
        }
        self.follow_forward_clusters(cx);
        let dock = self.dock.read(cx);
        let model = self.model.read(cx);
        let marks: Vec<(u64, TabMark)> = dock
            .clusters()
            .map(|(id, cluster, shell)| {
                let mark = TabMark {
                    mark: Some(ClusterMark::of_session(model, cluster, shell)),
                    elsewhere: self.elsewhere(cluster, cx),
                };
                (id, mark)
            })
            .collect();
        if dock.has_marks(&marks) {
            return;
        }
        self.dock.update(cx, |dock, cx| dock.set_marks(marks, cx));
    }

    /// [`Self::follow_dock_clusters`] for the clusters the forwards panel names.
    fn follow_forward_clusters(&mut self, cx: &mut Context<Self>) {
        let clusters = self.dock.read(cx).forward_clusters(cx);
        if clusters.is_empty() {
            return;
        }
        let model = self.model.read(cx);
        let marks = clusters
            .into_iter()
            .map(|cluster| {
                let mut known = model.clusters.iter();
                let now = known.find(|c| c.info.name == cluster.context);
                // A server the core has not confirmed may be a fallback: it moved nothing.
                let repointed =
                    now.is_some_and(|c| c.confirmed && !cluster.is_at(c.info.server.as_deref()));
                let mark = TabMark {
                    mark: Some(ClusterMark::of_session(model, &cluster, false)),
                    elsewhere: None,
                };
                (cluster, repointed, mark)
            })
            .collect();
        self.dock
            .update(cx, |dock, cx| dock.set_forward_marks(marks, cx));
    }

    /// The marks of `clusters`, one for each server a context is on, in that order: what a
    /// question that ends something on them shows, read as it is drawn. The caller lists what the
    /// question's text names, never what happens to be open on a context of the same name.
    pub(super) fn ending_marks(
        &self,
        clusters: Vec<TabCluster>,
    ) -> impl Fn(&App) -> Vec<ClusterMark> + use<> {
        let mut each: Vec<TabCluster> = Vec::new();
        for cluster in clusters {
            if !each.contains(&cluster) {
                each.push(cluster);
            }
        }
        let model = self.model.downgrade();
        move |cx| {
            let Some(model) = model.upgrade() else {
                return Vec::new();
            };
            let model = model.read(cx);
            each.iter()
                .map(|cluster| ClusterMark::of_session(model, cluster, false))
                .collect()
        }
    }

    /// [`Self::ending_marks`] of the forwards `ends`, each on its own server.
    pub(super) fn forward_marks(
        &self,
        ends: &BTreeSet<u64>,
        cx: &App,
    ) -> impl Fn(&App) -> Vec<ClusterMark> + use<> {
        self.ending_marks(self.dock.read(cx).ending_forward_clusters(ends, cx))
    }

    /// [`Self::ending_marks`] of disconnecting `cluster`: itself first, on its server now, then
    /// what else ends, its own sessions and the forwards `ends`.
    pub(super) fn disconnect_marks(
        &self,
        cluster: &str,
        ends: &BTreeSet<u64>,
        cx: &App,
    ) -> impl Fn(&App) -> Vec<ClusterMark> + use<> {
        let dock = self.dock.read(cx);
        let now = TabCluster::new(cluster, self.shown_server(cluster, cx).as_deref());
        let mut clusters = vec![now];
        clusters.extend(dock.live_clusters_on(cluster, cx));
        clusters.extend(dock.ending_forward_clusters(ends, cx));
        self.ending_marks(clusters)
    }

    /// How `cluster` differs from what is selected in the main area, if it does. In a set the
    /// selected row's cluster counts, and with none selected, its members. With nothing selected
    /// there is nothing to differ from. By the server the context points at now, so one pointed
    /// elsewhere and back is the same cluster again.
    fn elsewhere(&self, cluster: &TabCluster, cx: &App) -> Option<Elsewhere> {
        let moved = || !cluster.is_at(self.shown_server(&cluster.context, cx).as_deref());
        let other = |context: &str| context != cluster.context || moved();
        if self.sets.is_open() {
            return match &self.detail {
                Some(detail) => {
                    other(&detail.read(cx).object().cluster).then_some(Elsewhere::Object)
                }
                None => (self.sets.member(&cluster.context).is_none() || moved())
                    .then_some(Elsewhere::Set),
            };
        }
        other(self.cluster.as_deref()?).then_some(Elsewhere::Cluster)
    }
}

#[cfg(test)]
mod tests {
    use flint_core::port_forward::{FakeForward, ForwardRequest, ForwardTarget};
    use flint_core::settings::ClusterTag;
    use gpui_kit::component::Theme;
    use gpui_kit::test::{TestAppContextExt as _, TestWindowExt as _};
    use gpui_kit::{AppContext as _, TestAppContext};
    use serde_json::json;

    use super::super::super::cluster_chip::CHIP_TAG;
    use super::super::super::dock_model::TabCluster;
    use super::super::super::support_tests::{
        TestWorkspace, WAIT, alpha_and_beta, open_fake_shell, open_workspace_with,
    };

    fn draw(cx: &mut TestAppContext, t: &TestWorkspace) {
        cx.run_until_parked();
        cx.update_window(t.window, |_, window, cx| window.render_frame(cx))
            .unwrap();
        cx.run_until_parked();
    }

    /// Sets or clears kind-alpha's tag as the sidebar's menu does, and waits for it.
    async fn tag_alpha(cx: &mut TestAppContext, t: &TestWorkspace, tag: Option<&str>) {
        match tag {
            Some(tag) => t.dispatch(
                cx,
                "workspace::SetClusterTag",
                json!({"cluster": "kind-alpha", "tag": tag}),
            ),
            None => t.dispatch(
                cx,
                "workspace::ClearClusterTag",
                json!({"cluster": "kind-alpha"}),
            ),
        }
        .unwrap();
        // The very tag: the one before it is a tag too.
        let wanted = tag.map(|tag| serde_json::from_value::<ClusterTag>(json!(tag)).unwrap());
        let model = t.model.clone();
        cx.wait_for(t.window, WAIT, move |_, cx| {
            let model = model.read(cx);
            let mut clusters = model.clusters.iter();
            let alpha = clusters.find(|c| c.info.name == "kind-alpha").unwrap();
            model.cluster_tag(alpha) == wanted
        })
        .await;
        draw(cx, t);
    }

    /// The accessible name of the tag in the chip `id`.
    fn chip_tag(
        cx: &mut TestAppContext,
        t: &TestWorkspace,
        id: impl Into<gpui_kit::ElementId>,
    ) -> Option<String> {
        let id = id.into();
        cx.update_window(t.window, |_, window, _| {
            assert!(window.try_find(id.clone()).is_some(), "the chip is drawn");
            window
                .within(id)
                .try_find(CHIP_TAG)
                .and_then(|tag| tag.label().map(str::to_owned))
        })
        .unwrap()
    }

    // covers UP-42, UP-83: a tag set, changed and cleared while a shell and a forward are open
    // shows at once on the shell's tab, in its toolbar, on its strip and over the forward, in
    // both themes. The forwards tab holds several clusters, so it wears no one's.
    #[gpui_kit::test]
    async fn open_tabs_follow_their_clusters_tag(cx: &mut TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let t = open_workspace_with(cx, dir.path(), alpha_and_beta).await;
        t.activate(cx, "kind-alpha").await;
        t.dispatch(cx, "port_forward::ShowPortForwards", json!(null))
            .unwrap();
        let (forwards, view) = t.workspace.read_with(cx, |ws, cx| {
            let dock = ws.dock.read(cx);
            (dock.active_id().unwrap(), dock.forwards().unwrap().clone())
        });
        let (forward, _running) = FakeForward::new(ForwardRequest {
            cluster: "kind-alpha".into(),
            namespace: "demo".into(),
            target: ForwardTarget::Pod("web".into()),
            remote_port: 8080,
            local_port: None,
            server: Some(Some(t.server.clone())),
            uid: None,
            on: None,
        });
        let row = cx
            .update_window(t.window, |_, window, cx| {
                view.update(cx, |view, cx| view.adopt_for_tests(forward, window, cx))
            })
            .unwrap();
        let group = ("forward-group-cluster", row);
        draw(cx, &t);
        let tab = |id: u64| ("dock-tab-cluster", id as usize);
        assert!(t.find(cx, tab(forwards)).is_none());
        assert_eq!(chip_tag(cx, &t, group), None);
        for mode in [
            gpui_kit::component::ThemeMode::Light,
            gpui_kit::component::ThemeMode::Dark,
        ] {
            cx.update(|cx| Theme::change(mode, None, cx));
            tag_alpha(cx, &t, Some("red")).await;
            let red = Some("Colour tag: Red".to_owned());
            assert_eq!(chip_tag(cx, &t, group), red);
            let heading = t.label(cx, ("forward-group", row)).unwrap();
            assert_eq!(heading, "kind-alpha: 1 starting, colour tag Red");
        }

        let (shell, _fake) = open_fake_shell(cx, &t);
        draw(cx, &t);
        let red = Some("Colour tag: Red".to_owned());
        assert_eq!(chip_tag(cx, &t, tab(shell)), red);
        assert_eq!(chip_tag(cx, &t, "terminal-cluster"), red);
        assert_eq!(t.label(cx, "terminal-cluster-tag"), red);
        let label = t.label(cx, ("dock-tab", shell as usize)).unwrap();
        assert!(label.ends_with(", colour tag Red"), "{label}");

        tag_alpha(cx, &t, Some("blue")).await;
        let blue = Some("Colour tag: Blue".to_owned());
        assert_eq!(chip_tag(cx, &t, "terminal-cluster"), blue);
        t.dispatch(cx, "dock::ActivateTab", json!({"tab": forwards}))
            .unwrap();
        draw(cx, &t);
        assert_eq!(chip_tag(cx, &t, group), blue);
        t.dispatch(cx, "dock::ActivateTab", json!({"tab": shell}))
            .unwrap();

        tag_alpha(cx, &t, None).await;
        assert_eq!(chip_tag(cx, &t, tab(shell)), None);
        assert_eq!(chip_tag(cx, &t, "terminal-cluster"), None);
        assert!(t.find(cx, "terminal-cluster-tag").is_none());
        let label = t.label(cx, ("dock-tab", shell as usize)).unwrap();
        assert!(!label.contains("colour tag"), "{label}");
    }

    // covers UP-42: the toolbar says when the shell's cluster is not the selected one.
    #[gpui_kit::test]
    async fn a_shell_says_when_another_cluster_is_selected(cx: &mut TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let t = open_workspace_with(cx, dir.path(), alpha_and_beta).await;
        t.activate(cx, "kind-alpha").await;
        let (_, _fake) = open_fake_shell(cx, &t);
        draw(cx, &t);
        assert_eq!(t.label(cx, "terminal-elsewhere"), None);
        t.activate(cx, "kind-beta").await;
        draw(cx, &t);
        assert_eq!(
            t.label(cx, "terminal-elsewhere").as_deref(),
            Some("Not the selected cluster")
        );
        t.activate(cx, "kind-alpha").await;
        draw(cx, &t);
        assert_eq!(t.label(cx, "terminal-elsewhere"), None);
    }

    // covers UP-42: ending a shell asks with its cluster's mark, which follows its tag.
    #[gpui_kit::test]
    async fn the_end_shell_question_shows_the_clusters_mark(cx: &mut TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let t = open_workspace_with(cx, dir.path(), alpha_and_beta).await;
        t.activate(cx, "kind-alpha").await;
        tag_alpha(cx, &t, Some("red")).await;
        let (shell, _fake) = open_fake_shell(cx, &t);
        draw(cx, &t);
        t.dispatch(cx, "dock::CloseTab", json!({"tab": shell}))
            .unwrap();
        t.wait_for_element(cx, "close-shell-description").await;
        draw(cx, &t);
        let mark = t.label(cx, ("confirm-cluster-mark", 0usize)).unwrap();
        assert_eq!(mark, "kind-alpha: colour tag Red");
    }

    // covers UP-42: a shell keeps the tag of the server it runs on. Its context's new server has
    // another tag, which is not the shell's.
    #[gpui_kit::test]
    async fn a_repointed_context_lends_its_new_tag_to_no_old_shell(cx: &mut TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let t = open_workspace_with(cx, dir.path(), alpha_and_beta).await;
        tag_alpha(cx, &t, Some("red")).await;
        t.model.read_with(cx, |model, _| {
            let old = TabCluster::new("kind-alpha", Some("https://127.0.0.1:1"));
            let mark = super::ClusterMark::of_session(model, &old, true);
            assert_eq!(mark.tag, None);
            let now = TabCluster::new("kind-alpha", Some(&t.server));
            let mark = super::ClusterMark::of_session(model, &now, true);
            assert_eq!(mark.tag, Some(ClusterTag::Red));
        });
    }

    /// Points kind-alpha at `server`, as a kubeconfig reload does.
    fn point_alpha_at(cx: &mut TestAppContext, t: &TestWorkspace, server: &str) {
        t.model.update(cx, |model, cx| {
            let mut clusters = model.clusters.iter_mut();
            let alpha = clusters.find(|c| c.info.name == "kind-alpha").unwrap();
            alpha.info.server = Some(server.to_owned());
            cx.notify();
        });
        draw(cx, t);
    }

    // covers UP-42: a context pointed at another server under a live shell takes its colour with
    // it, and the toolbar says the shell is elsewhere only while the context is.
    #[gpui_kit::test]
    async fn a_re_pointed_live_shell_wears_no_other_servers_colour(cx: &mut TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let t = open_workspace_with(cx, dir.path(), alpha_and_beta).await;
        t.activate(cx, "kind-alpha").await;
        let (shell, mut fake) = open_fake_shell(cx, &t);
        draw(cx, &t);
        assert_eq!(t.label(cx, "terminal-elsewhere"), None);

        // The other server has a tag of its own; the shell's has none.
        point_alpha_at(cx, &t, "https://127.0.0.1:7443");
        tag_alpha(cx, &t, Some("blue")).await;
        assert!(fake.is_closed(), "its session ended");
        assert_eq!(chip_tag(cx, &t, ("dock-tab-cluster", shell as usize)), None);
        assert!(t.find(cx, "terminal-cluster-tag").is_none());
        assert_eq!(
            t.label(cx, "terminal-elsewhere").as_deref(),
            Some("Not the selected cluster")
        );

        let server = t.server.clone();
        point_alpha_at(cx, &t, &server);
        assert_eq!(t.label(cx, "terminal-elsewhere"), None, "it points back");
    }

    // covers UP-42: the open tab list shows each tab's tag, and follows a change.
    #[gpui_kit::test]
    async fn the_open_tab_list_follows_the_tag(cx: &mut TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let t = open_workspace_with(cx, dir.path(), alpha_and_beta).await;
        t.activate(cx, "kind-alpha").await;
        let (shell, _fake) = open_fake_shell(cx, &t);
        tag_alpha(cx, &t, Some("red")).await;
        t.dispatch(cx, "dock::ShowTabList", json!(null)).unwrap();
        draw(cx, &t);
        let tag = ("dock-tab-list-tag", shell as usize);
        assert_eq!(t.label(cx, tag).as_deref(), Some("Colour tag: Red"));
        tag_alpha(cx, &t, Some("blue")).await;
        assert_eq!(t.label(cx, tag).as_deref(), Some("Colour tag: Blue"));
        tag_alpha(cx, &t, None).await;
        assert!(t.find(cx, tag).is_none());
    }

    // covers UP-42, UP-54: Lock Again leaves an open shell taking input, so a question about it
    // never shows a lock as if it did not.
    #[gpui_kit::test]
    async fn a_locked_clusters_open_shell_is_not_called_read_only(cx: &mut TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("settings.toml"),
            "protect_local_clusters = true\n",
        )
        .unwrap();
        let t = open_workspace_with(cx, dir.path(), alpha_and_beta).await;
        t.activate(cx, "kind-alpha").await;
        let locked = t
            .model
            .read_with(cx, |model, _| model.protection_of("kind-alpha"));
        assert_eq!(locked, flint_core::Protection::Protected);
        let (shell, _fake) = open_fake_shell(cx, &t);
        draw(cx, &t);
        t.dispatch(cx, "dock::CloseTab", json!({"tab": shell}))
            .unwrap();
        t.wait_for_element(cx, "close-shell-description").await;
        draw(cx, &t);
        assert_eq!(
            t.label(cx, ("confirm-cluster-mark", 0usize)).as_deref(),
            Some("kind-alpha: no colour tag, locked, but this shell still takes input")
        );
    }
}
