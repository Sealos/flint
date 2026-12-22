//! What the Helm releases tab makes of its cluster's connection and of a read that failed: the
//! failure in its own colour, the one button that leads on from it, and the read done again once
//! the cluster is connected.

use flint_core::ConnectionState;
use flint_core::handle::ClusterSummary;
use flint_core::helm::HelmError;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::{ActiveTheme as _, Sizable as _, v_flex};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;

use super::{HelmView, Load};
use crate::ui::registry::{self, RefreshHelmReleases, SelectCluster, ShowHelmReleases};

/// Instead of the "not connected" error while that is being put right.
const CONNECTING: &str = "Connecting… The releases are read once the cluster is connected.";

/// The connection the tab reads through, the cluster's own: a background watch's is not used.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(in crate::ui) enum Link {
    #[default]
    Down,
    Connecting,
    /// Connected and not paused, on the slot of this generation.
    Up(u64),
    /// The context left kubeconfig.
    Gone,
}

impl Link {
    pub(in crate::ui) fn of(summary: Option<&ClusterSummary>) -> Self {
        let Some(cluster) = summary else {
            return Self::Gone;
        };
        match cluster.state {
            _ if cluster.paused || cluster.provisional => Self::Down,
            ConnectionState::Connected(_) => Self::Up(cluster.generation),
            ConnectionState::Connecting => Self::Connecting,
            _ => Self::Down,
        }
    }
}

/// What the tab's button does.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Step {
    Refresh,
    /// Selects the cluster, as the sidebar does, with every question that asks.
    Connect,
    /// Opens another tab, held to the definition kubeconfig has now. This one never moves to it.
    Reopen,
}

impl HelmView {
    pub(in crate::ui) fn cluster(&self) -> &str {
        &self.cluster
    }

    /// Takes the state of the cluster's connection, and reads again what could not be read
    /// before it was up.
    pub(in crate::ui) fn set_link(&mut self, link: Link, cx: &mut Context<Self>) {
        if self.link == link {
            return;
        }
        self.link = link;
        if matches!(link, Link::Up(_)) && !self.needs_reopen() && self.lacks_a_read() {
            self.refresh(cx);
        }
        cx.notify();
    }

    /// Whether the last read of the list or the pane failed, or has yet to answer.
    fn lacks_a_read(&self) -> bool {
        self.refreshing
            || !matches!(self.releases, Load::Ready(_))
            || self.read_error.is_some()
            || self.pane_error.is_some()
            || (self.selected.is_some() && !matches!(self.content, Load::Ready(_)))
    }

    /// Whether the last read of the list, or of the pane shown, failed with `error`.
    pub(super) fn failed_with(&self, error: &HelmError) -> bool {
        let failed = |load: Option<&HelmError>| load == Some(error);
        failed(self.releases.error())
            || failed(self.read_error.as_ref())
            || (self.selected.is_some()
                && (failed(self.content.error()) || failed(self.pane_error.as_ref())))
    }

    fn next_step(&self) -> Step {
        if self.needs_reopen() && self.link != Link::Gone {
            Step::Reopen
        } else if self.link == Link::Down && self.failed_with(&HelmError::NotConnected) {
            Step::Connect
        } else {
            Step::Refresh
        }
    }

    /// Whether the button is drawn under the failure that fills the tab, not in the header.
    fn step_is_in_body(&self) -> bool {
        matches!(self.releases, Load::Failed(_)) && self.next_step() != Step::Refresh
    }

    fn step_button(&self) -> Button {
        let cluster = self.cluster.clone();
        match self.next_step() {
            Step::Refresh => Button::new("helm-refresh")
                .label("Refresh")
                .tooltip("Read the releases again (R)")
                .on_click(registry::on_click(RefreshHelmReleases)),
            Step::Connect => Button::new("helm-connect")
                .label("Connect")
                .tooltip("Select this cluster and connect to it")
                .on_click(registry::on_click(SelectCluster { cluster })),
            Step::Reopen => Button::new("helm-reopen")
                .label("Reopen")
                .tooltip("Open the releases of the cluster kubeconfig names now, in a new tab")
                .on_click(registry::on_click(ShowHelmReleases::of(cluster))),
        }
        .xsmall()
    }

    /// The header's button, unless it is drawn under the failure.
    pub(super) fn render_header_step(&self) -> Option<Button> {
        (!self.step_is_in_body()).then(|| self.step_button().ghost())
    }

    /// The tab when no list could be read.
    pub(super) fn render_failed_list(&self, error: &HelmError, cx: &App) -> AnyElement {
        if *error == HelmError::NotConnected && self.link == Link::Connecting {
            return self.message("helm-connecting", CONNECTING.to_owned(), cx);
        }
        v_flex()
            .items_start()
            .child(self.failure("helm-error", error, cx))
            .when(self.step_is_in_body(), |el| {
                el.child(div().px_3().child(self.step_button().outline()))
            })
            .into_any_element()
    }

    /// Why a read failed, in the colour of failures: not to be taken for loading or empty.
    pub(super) fn failure(&self, id: &'static str, error: &HelmError, cx: &App) -> AnyElement {
        self.colored_message(id, error.to_string(), cx.theme().danger)
    }
}

#[cfg(test)]
mod tests {
    use flint_core::ConnectionState;
    use flint_core::helm::HelmError;
    use flint_e2e::fake_api::{CONTEXT, FakeApiServer, Gvr, Options, helm_release_secret};
    use gpui_kit::test::{TestAppContextExt as _, TestWindowExt as _};
    use gpui_kit::{AppContext as _, Entity, TestAppContext};
    use serde_json::json;

    use super::{CONNECTING, HelmView, Link, Step};
    use crate::ui::helm_view::Load;
    use crate::ui::helm_view::tests::{listed, release_with, seeded};
    use crate::ui::support_tests::{TestWorkspace, WAIT, open_workspace, open_workspace_with};

    /// A server holding the release demo/`name`.
    fn serve(name: &str) -> FakeApiServer {
        let server = FakeApiServer::start_blocking(Options::default()).unwrap();
        let record = json!({
            "name": name, "namespace": "demo", "version": 1, "info": {"status": "deployed"},
        });
        server.set_object(
            &Gvr::core("secrets"),
            helm_release_secret("demo", name, 1, "deployed", &record),
        );
        server
    }

    fn show_releases(cx: &mut TestAppContext, t: &TestWorkspace) {
        t.dispatch(
            cx,
            "workspace::ShowHelmReleases",
            json!({"cluster": CONTEXT}),
        )
        .unwrap();
    }

    async fn wait_for_row(cx: &mut TestAppContext, t: &TestWorkspace, label: &str) {
        cx.wait_for(t.window, WAIT, |window, _| {
            (0usize..)
                .map_while(|i| window.try_find(("helm-release", i)))
                .any(|row| row.label() == Some(label))
        })
        .await;
    }

    fn active_helm(cx: &mut TestAppContext, t: &TestWorkspace) -> Entity<HelmView> {
        t.workspace
            .read_with(cx, |ws, cx| ws.dock_view().read(cx).active_helm().cloned())
            .unwrap()
    }

    // covers #1466: a cluster only kept watching has no connection of its own to read through.
    // One click in the tab connects it, and the list is read without a Refresh.
    #[gpui_kit::test]
    async fn connect_leads_from_a_watched_cluster_to_its_releases(cx: &mut TestAppContext) {
        cx.executor().allow_parking();
        let server = serve("shop");
        let dir = tempfile::tempdir().unwrap();
        let t = open_workspace_with(cx, dir.path(), |dir, _| {
            let path = dir.join("kubeconfig");
            server.write_kubeconfig(&path, Some("demo")).unwrap();
            vec![path]
        })
        .await;
        t.dispatch(
            cx,
            "workspace::KeepWatchingForSession",
            json!({"cluster": CONTEXT}),
        )
        .unwrap();
        let core = t.model.read_with(cx, |model, _| model.core().clone());
        cx.wait_for(t.window, WAIT, |_, _| core.telemetry(CONTEXT).is_some())
            .await;

        show_releases(cx, &t);
        t.wait_for_element(cx, "helm-error").await;
        assert_eq!(
            t.label(cx, "helm-error"),
            Some(HelmError::NotConnected.to_string())
        );
        assert!(t.find(cx, "helm-refresh").is_none(), "it would fail again");
        t.click(cx, "helm-connect");
        wait_for_row(cx, &t, "shop in demo, revision 1, deployed").await;
        assert!(t.find(cx, "helm-connect").is_none());
        assert!(t.find(cx, "helm-refresh").is_some());
    }

    // covers #1466: a tab whose cluster is defined otherwise now offers another tab on the new
    // definition, and never moves there itself.
    #[gpui_kit::test]
    async fn reopen_reads_the_new_definition_in_another_tab(cx: &mut TestAppContext) {
        cx.executor().allow_parking();
        let (first, second) = (serve("shop"), serve("bank"));
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("kubeconfig");
        let path = file.clone();
        let t = open_workspace_with(cx, dir.path(), |_, _| {
            first.write_kubeconfig(&path, Some("demo")).unwrap();
            vec![path.clone()]
        })
        .await;
        t.activate(cx, CONTEXT).await;
        t.wait_for_state(cx, CONTEXT, |s| matches!(s, ConnectionState::Connected(_)))
            .await;
        show_releases(cx, &t);
        wait_for_row(cx, &t, "shop in demo, revision 1, deployed").await;
        let old = active_helm(cx, &t);

        second.write_kubeconfig(&file, Some("demo")).unwrap();
        let core = t.model.read_with(cx, |model, _| model.core().clone());
        core.reload_kubeconfig().await.unwrap();
        t.activate(cx, CONTEXT).await;
        t.wait_for_state(cx, CONTEXT, |s| matches!(s, ConnectionState::Connected(_)))
            .await;
        t.dispatch(cx, "workspace::RefreshHelmReleases", json!({}))
            .unwrap();
        t.wait_for_element(cx, "helm-reopen").await;
        assert!(t.find(cx, "helm-refresh").is_none());
        let kept = old.read_with(cx, |view, _| view.row_labels());
        assert!(kept.iter().any(|row| row.starts_with("shop ")), "{kept:?}");

        t.click(cx, "helm-reopen");
        wait_for_row(cx, &t, "bank in demo, revision 1, deployed").await;
        assert_ne!(active_helm(cx, &t), old);
        let kept = old.read_with(cx, |view, _| view.row_labels());
        assert!(!kept.iter().any(|row| row.starts_with("bank ")), "{kept:?}");
        assert!(t.find(cx, "helm-refresh").is_some());
    }

    #[gpui_kit::test]
    async fn the_button_follows_the_failure_and_the_connection(cx: &mut TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let t = open_workspace(cx, dir.path()).await;
        let view = seeded(cx, &t, vec![release_with("web", "deployed")]);
        view.update(cx, |view, cx| {
            let mut step = |link, error: Option<HelmError>| {
                view.link = link;
                view.read_error = error;
                view.next_step()
            };
            let down = Some(HelmError::NotConnected);
            assert_eq!(step(Link::Down, None), Step::Refresh);
            assert_eq!(step(Link::Down, down.clone()), Step::Connect);
            assert_eq!(step(Link::Connecting, down.clone()), Step::Refresh);
            assert_eq!(step(Link::Up(1), down), Step::Refresh);
            assert_eq!(step(Link::Down, Some(HelmError::Forbidden)), Step::Refresh);
            assert_eq!(step(Link::Up(1), Some(HelmError::Changed)), Step::Reopen);
            // No definition to open.
            assert_eq!(step(Link::Gone, Some(HelmError::Changed)), Step::Refresh);

            // A pane that could not be read asks for the same, with the list still fine.
            step(Link::Down, None);
            view.content = Load::Failed(HelmError::NotConnected);
            assert_eq!(view.next_step(), Step::Connect);
            view.content = Load::Failed(HelmError::Changed);
            assert_eq!(view.next_step(), Step::Reopen);

            view.list_loaded(Ok(listed(Vec::new())), cx);
            assert_eq!(view.next_step(), Step::Refresh);
        });
    }

    #[gpui_kit::test]
    async fn connecting_is_said_in_place_of_the_error(cx: &mut TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let t = open_workspace(cx, dir.path()).await;
        let view = seeded(cx, &t, Vec::new());
        view.update(cx, |view, cx| {
            view.releases = Load::Failed(HelmError::NotConnected);
            cx.notify();
        });
        assert!(t.find(cx, "helm-connect").is_some());
        // The workspace says what the core knows on its next notice, so not through it here.
        cx.update_window(t.window, |_, window, cx| {
            view.update(cx, |view, cx| view.set_link(Link::Connecting, cx));
            window.render_frame(cx);
            let note = window.try_find("helm-connecting").expect("the note");
            assert_eq!(note.label(), Some(CONNECTING));
            assert!(window.try_find("helm-connect").is_none());
            assert!(window.try_find("helm-error").is_none());
        })
        .unwrap();
    }
}
