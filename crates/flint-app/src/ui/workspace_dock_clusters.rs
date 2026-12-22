//! Keeps each dock tab's cluster mark current: its colour tag and access, and whether it is
//! another cluster than the one the main area shows (UP-42). A session outlives navigation, so
//! both can change while its tab stays open.

use gpui_kit::{App, Context};

use super::super::cluster_chip::{Elsewhere, TabMark};
use super::super::cluster_tag::ClusterMark;
use super::super::dock_model::TabCluster;
use super::Workspace;

impl Workspace {
    /// Tells the dock what each tab's cluster shows now, as the workspace draws, so a changed tag
    /// or selection shows in the same frame.
    pub(super) fn follow_dock_clusters(&mut self, cx: &mut Context<Self>) {
        let dock = self.dock.read(cx);
        if dock.tab_count() == 0 {
            return;
        }
        let model = self.model.read(cx);
        let marks: Vec<(u64, TabMark)> = dock
            .clusters()
            .map(|(id, cluster, repointed)| {
                let mark = TabMark {
                    mark: Some(ClusterMark::of_session(model, cluster)),
                    elsewhere: self.elsewhere(cluster, repointed, cx),
                };
                (id, mark)
            })
            .collect();
        if dock.has_marks(&marks) {
            return;
        }
        self.dock.update(cx, |dock, cx| dock.set_marks(marks, cx));
    }

    /// How `cluster` differs from what is selected in the main area, if it does. In a set the
    /// selected row's cluster counts, and with none selected, its members. With nothing selected
    /// there is nothing to differ from.
    fn elsewhere(&self, cluster: &TabCluster, repointed: bool, cx: &App) -> Option<Elsewhere> {
        let other = |context: &str| repointed || context != cluster.context;
        if self.sets.is_open() {
            return match &self.detail {
                Some(detail) => {
                    other(&detail.read(cx).object().cluster).then_some(Elsewhere::Object)
                }
                None => (repointed || self.sets.member(&cluster.context).is_none())
                    .then_some(Elsewhere::Set),
            };
        }
        other(self.cluster.as_deref()?).then_some(Elsewhere::Cluster)
    }
}

#[cfg(test)]
mod tests {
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
        let (model, wanted) = (t.model.clone(), tag.is_some());
        cx.wait_for(t.window, WAIT, move |_, cx| {
            let model = model.read(cx);
            let mut clusters = model.clusters.iter();
            let alpha = clusters.find(|c| c.info.name == "kind-alpha").unwrap();
            model.cluster_tag(alpha).is_some() == wanted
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

    // covers UP-42, UP-83: a tag set, changed and cleared while a shell and a forwards tab are
    // open shows at once on the tabs, in the shell's toolbar, on its strip and in the form, in
    // both themes.
    #[gpui_kit::test]
    async fn open_tabs_follow_their_clusters_tag(cx: &mut TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let t = open_workspace_with(cx, dir.path(), alpha_and_beta).await;
        t.activate(cx, "kind-alpha").await;
        t.dispatch(cx, "port_forward::ShowPortForwards", json!(null))
            .unwrap();
        let forwards = t
            .workspace
            .read_with(cx, |ws, cx| ws.dock.read(cx).active_id().unwrap());
        draw(cx, &t);
        let tab = |id: u64| ("dock-tab-cluster", id as usize);
        assert_eq!(chip_tag(cx, &t, tab(forwards)), None);
        assert_eq!(chip_tag(cx, &t, "forward-cluster"), None);
        for mode in [
            gpui_kit::component::ThemeMode::Light,
            gpui_kit::component::ThemeMode::Dark,
        ] {
            cx.update(|cx| Theme::change(mode, None, cx));
            tag_alpha(cx, &t, Some("red")).await;
            let red = Some("Colour tag: Red".to_owned());
            assert_eq!(chip_tag(cx, &t, tab(forwards)), red);
            assert_eq!(chip_tag(cx, &t, "forward-cluster"), red);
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
        assert_eq!(chip_tag(cx, &t, tab(forwards)), blue);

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
        assert!(mark.starts_with("kind-alpha: colour tag Red, "), "{mark}");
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
            let mark = super::ClusterMark::of_session(model, &old);
            assert_eq!(mark.tag, None);
            let now = TabCluster::new("kind-alpha", Some(&t.server));
            let mark = super::ClusterMark::of_session(model, &now);
            assert_eq!(mark.tag, Some(ClusterTag::Red));
        });
    }
}
