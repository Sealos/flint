//! What the Helm releases tab makes of its cluster's connection and of a read that failed: the
//! failure in its own colour, the one button that leads on from it, and the read done again once
//! the cluster is connected.

use flint_core::ConnectionState;
use flint_core::handle::{ClusterSummary, CoreHandle};
use flint_core::helm::HelmError;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::{ActiveTheme as _, Sizable as _, v_flex};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;

use super::{HelmView, Load};
use crate::ui::registry::{self, ConnectHelmCluster, RefreshHelmReleases, ShowHelmReleases};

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

    /// Reads again because a person asked, on a new pin if core gives one: only for the
    /// definition this tab opened on, so a disconnect since is no reason to refuse. Any other
    /// answer leaves the old pin, whose read then says why. A read nobody asked for never
    /// renews a pin.
    pub(in crate::ui) fn read_again(&mut self, cx: &mut Context<Self>) {
        let old = match &self.pin {
            Some(Ok(pin)) => pin,
            _ => return self.refresh(cx),
        };
        let renewed = self.core.helm_pin_again(&self.cluster, old);
        self.list_task = None;
        self.show_reading(cx);
        self._pinning = cx.spawn(async move |this, cx| {
            let renewed = renewed.await;
            let _ = this.update(cx, |view, cx| {
                if let Ok(pin) = renewed {
                    view.pin = Some(Ok(pin));
                }
                view.refresh(cx);
            });
        });
    }

    /// Whether every read so far failed: such a tab holds nothing of the definition it opened on.
    pub(super) fn is_as_good_as_new(&self) -> bool {
        !self.showed_a_list && matches!(self.releases, Load::Failed(_))
    }

    /// Opened again by its key: a tab that is as good as new takes the pin a new one would. One
    /// that has shown a list stays on its own.
    pub(in crate::ui) fn opened_again(&mut self, cx: &mut Context<Self>) {
        if self.is_as_good_as_new() {
            self.pin = None;
            self.releases = Load::Loading;
            self._pinning = Self::pin_now(&self.core, &self.cluster, cx);
            cx.notify();
        }
    }

    /// Pins the definition `cluster` has as of this call, and reads once core has answered.
    pub(super) fn pin_now(core: &CoreHandle, cluster: &str, cx: &mut Context<Self>) -> Task<()> {
        // Asked here, not in the task, so the pin is of the definition of now.
        let pinning = core.helm_pin(cluster);
        cx.spawn(async move |this, cx| {
            let pin = pinning.await;
            let _ = this.update(cx, |view, cx| {
                view.pin = Some(pin);
                view.feed = view.feed.next(view.telemetry().as_deref());
                view.refresh(cx);
            });
        })
    }

    /// Whether `error` is only that the cluster is not connected, and it is connecting now.
    pub(super) fn is_connecting(&self, error: &HelmError) -> bool {
        self.link == Link::Connecting && matches!(error, HelmError::NotConnected | HelmError::Ended)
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
        } else if self.link == Link::Down
            && (self.failed_with(&HelmError::NotConnected) || self.failed_with(&HelmError::Ended))
        {
            Step::Connect
        } else {
            Step::Refresh
        }
    }

    pub(in crate::ui) fn offers_connect(&self) -> bool {
        self.next_step() == Step::Connect
    }

    /// Whether the button is drawn under the failure that fills the tab, not in the header.
    fn step_is_in_body(&self) -> bool {
        matches!(self.releases, Load::Failed(_)) && self.next_step() != Step::Refresh
    }

    fn step_button(&self) -> Button {
        match self.next_step() {
            Step::Refresh => Button::new("helm-refresh")
                .label("Refresh")
                .tooltip("Read the releases again (R)")
                .on_click(registry::on_click(RefreshHelmReleases)),
            Step::Connect => Button::new("helm-connect")
                .label("Connect")
                .tooltip("Select this cluster and connect to it")
                .on_click(registry::on_click(ConnectHelmCluster)),
            Step::Reopen => Button::new("helm-reopen")
                .label("Reopen")
                .tooltip("Open the releases of the cluster kubeconfig names now, in a new tab")
                .on_click(registry::on_click(ShowHelmReleases::of(
                    self.cluster.clone(),
                ))),
        }
        .xsmall()
    }

    /// The header's button, unless it is drawn under the failure.
    pub(super) fn render_header_step(&self) -> Option<Button> {
        (!self.step_is_in_body()).then(|| self.step_button().ghost())
    }

    /// The tab when no list could be read.
    pub(super) fn render_failed_list(&self, error: &HelmError, cx: &App) -> AnyElement {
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
        if self.is_connecting(error) {
            return self.message("helm-connecting", CONNECTING.to_owned(), cx);
        }
        self.colored_message(id, error.to_string(), cx.theme().danger)
    }
}

#[cfg(test)]
mod tests {
    use flint_core::ConnectionState;
    use flint_core::helm::HelmError;
    use flint_e2e::fake_api::{CONTEXT, FakeApiServer, Gvr, Options, helm_release_secret};
    use gpui_kit::test::{TestAppContextExt as _, TestWindowExt as _};
    use gpui_kit::{AppContext as _, Entity, Task, TestAppContext};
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

    // covers UP-72: a disconnect is not a kubeconfig change. Connect goes on in the same tab, and
    // so does Refresh when the cluster was connected again elsewhere. Only a click does.
    #[gpui_kit::test]
    async fn a_disconnected_cluster_goes_on_in_the_same_tab(cx: &mut TestAppContext) {
        cx.executor().allow_parking();
        let server = serve("shop");
        let dir = tempfile::tempdir().unwrap();
        let t = open_workspace_with(cx, dir.path(), |dir, _| {
            let path = dir.join("kubeconfig");
            server.write_kubeconfig(&path, Some("demo")).unwrap();
            vec![path]
        })
        .await;
        let connected = |s: &ConnectionState| matches!(s, ConnectionState::Connected(_));
        t.activate(cx, CONTEXT).await;
        t.wait_for_state(cx, CONTEXT, connected).await;
        show_releases(cx, &t);
        wait_for_row(cx, &t, "shop in demo, revision 1, deployed").await;
        let tab = active_helm(cx, &t);
        let disconnect = async |cx: &mut TestAppContext| {
            t.dispatch(
                cx,
                "workspace::DisconnectCluster",
                json!({"cluster": CONTEXT}),
            )
            .unwrap();
            t.wait_for_state(cx, CONTEXT, |s| matches!(s, ConnectionState::Disconnected))
                .await;
            // A read nobody asked for, as the problem feed starts one.
            tab.update(cx, HelmView::refresh);
            cx.wait_for(t.window, WAIT, |window, _| {
                window.try_find("helm-read-status").is_some_and(|e| {
                    e.label()
                        .is_some_and(|l| l.ends_with("This cluster was disconnected."))
                })
            })
            .await;
        };
        let wait_until_read = async |cx: &mut TestAppContext| {
            cx.wait_for(t.window, WAIT, |window, _| {
                window
                    .try_find("helm-read-status")
                    .is_some_and(|e| e.label().is_some_and(|l| l.starts_with("Read at ")))
            })
            .await;
        };

        disconnect(cx).await;
        assert!(t.find(cx, "helm-reopen").is_none());
        t.click(cx, "helm-connect");
        t.wait_for_state(cx, CONTEXT, connected).await;
        wait_until_read(cx).await;

        disconnect(cx).await;
        t.activate(cx, CONTEXT).await;
        t.wait_for_state(cx, CONTEXT, connected).await;
        // Read again once connected, but on the old pin.
        t.wait_for_element(cx, "helm-refresh").await;
        cx.wait_for(t.window, WAIT, |_, cx| !tab.read(cx).refreshing)
            .await;
        assert!(tab.read_with(cx, |view, _| view.failed_with(&HelmError::Ended)));
        t.click(cx, "helm-refresh");
        wait_until_read(cx).await;
        assert_eq!(active_helm(cx, &t), tab);
        assert_eq!(
            t.workspace
                .read_with(cx, |ws, cx| ws.dock_view().read(cx).tab_count()),
            1
        );
    }

    /// The tab shown, with nothing left to read by itself: no longer told of problems, and
    /// `shop`'s pane read (the fixtures' own release, listed first, has a record that can't be).
    async fn quiet_helm(cx: &mut TestAppContext, t: &TestWorkspace) -> Entity<HelmView> {
        let view = active_helm(cx, t);
        view.update(cx, |view, cx| {
            view._problem_updates = Task::ready(());
            view.select_named("demo", "shop", cx);
        });
        cx.wait_for(t.window, WAIT, |window, _| {
            window
                .try_find("helm-pane-release")
                .is_some_and(|e| e.label() == Some("demo/shop, revision 1"))
        })
        .await;
        assert!(!view.read_with(cx, |view, _| view.lacks_a_read()));
        view
    }

    /// Disconnects the cluster and selects it again, with nothing asked of its Helm tab, and
    /// stores a new revision that only a read finds.
    async fn reconnect_elsewhere(
        cx: &mut TestAppContext,
        t: &TestWorkspace,
        server: &FakeApiServer,
        revision: u64,
    ) {
        t.dispatch(
            cx,
            "workspace::DisconnectCluster",
            json!({"cluster": CONTEXT}),
        )
        .unwrap();
        t.wait_for_state(cx, CONTEXT, |s| matches!(s, ConnectionState::Disconnected))
            .await;
        t.activate(cx, CONTEXT).await;
        t.wait_for_state(cx, CONTEXT, |s| matches!(s, ConnectionState::Connected(_)))
            .await;
        let record = json!({
            "name": "shop", "namespace": "demo", "version": revision,
            "info": {"status": "deployed"},
        });
        let secret = helm_release_secret("demo", "shop", revision, "deployed", &record);
        server.set_object(&Gvr::core("secrets"), secret);
    }

    // covers UP-72: one Refresh is enough after a disconnect the tab did not notice: the cluster
    // is connected, and the tab reads on. So is opening the releases again, below.
    #[gpui_kit::test]
    async fn one_click_reads_on_after_a_disconnect_elsewhere(cx: &mut TestAppContext) {
        cx.executor().allow_parking();
        let server = serve("shop");
        let dir = tempfile::tempdir().unwrap();
        let t = open_workspace_with(cx, dir.path(), |dir, _| {
            let path = dir.join("kubeconfig");
            server.write_kubeconfig(&path, Some("demo")).unwrap();
            vec![path]
        })
        .await;
        t.activate(cx, CONTEXT).await;
        t.wait_for_state(cx, CONTEXT, |s| matches!(s, ConnectionState::Connected(_)))
            .await;
        show_releases(cx, &t);
        wait_for_row(cx, &t, "shop in demo, revision 1, deployed").await;
        quiet_helm(cx, &t).await;

        reconnect_elsewhere(cx, &t, &server, 2).await;
        t.click(cx, "helm-refresh");
        wait_for_row(cx, &t, "shop in demo, revision 2, deployed").await;
    }

    #[gpui_kit::test]
    async fn opening_the_releases_reads_on_after_a_disconnect(cx: &mut TestAppContext) {
        cx.executor().allow_parking();
        let server = serve("shop");
        let dir = tempfile::tempdir().unwrap();
        let t = open_workspace_with(cx, dir.path(), |dir, _| {
            let path = dir.join("kubeconfig");
            server.write_kubeconfig(&path, Some("demo")).unwrap();
            vec![path]
        })
        .await;
        t.activate(cx, CONTEXT).await;
        t.wait_for_state(cx, CONTEXT, |s| matches!(s, ConnectionState::Connected(_)))
            .await;
        show_releases(cx, &t);
        wait_for_row(cx, &t, "shop in demo, revision 1, deployed").await;
        let tab = quiet_helm(cx, &t).await;

        reconnect_elsewhere(cx, &t, &server, 2).await;
        t.dispatch(
            cx,
            "workspace::ShowHelmReleases",
            json!({"cluster": CONTEXT, "namespace": "demo", "name": "shop"}),
        )
        .unwrap();
        wait_for_row(cx, &t, "shop in demo, revision 2, deployed").await;
        assert_eq!(active_helm(cx, &t), tab);
    }

    // covers UP-72: after an edit of the kubeconfig that keeps the server, and also once it is
    // put back, opening the releases leaves the old tab as it is, though it has not noticed.
    #[gpui_kit::test]
    async fn opening_the_releases_leaves_a_tab_on_older_credentials_alone(cx: &mut TestAppContext) {
        cx.executor().allow_parking();
        let server = serve("shop");
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("kubeconfig");
        let t = open_workspace_with(cx, dir.path(), |_, _| {
            server.write_kubeconfig(&file, Some("demo")).unwrap();
            vec![file.clone()]
        })
        .await;
        let connected = |s: &ConnectionState| matches!(s, ConnectionState::Connected(_));
        t.activate(cx, CONTEXT).await;
        t.wait_for_state(cx, CONTEXT, connected).await;
        show_releases(cx, &t);
        wait_for_row(cx, &t, "shop in demo, revision 1, deployed").await;
        let old = quiet_helm(cx, &t).await;
        old.update(cx, |view, cx| view.set_filter("shop".into(), cx));

        let first = std::fs::read_to_string(&file).unwrap();
        let mut config = serde_json::to_value(server.kubeconfig(Some("demo"))).unwrap();
        config["users"][0]["user"]["token"] = "second".into();
        let core = t.model.read_with(cx, |model, _| model.core().clone());
        for (tabs, kubeconfig) in [(2, config.to_string()), (3, first)] {
            let generation = |cx: &mut TestAppContext| {
                t.model
                    .read_with(cx, |m, _| m.clusters.first().map(|c| c.generation))
            };
            let before = generation(cx);
            std::fs::write(&file, kubeconfig).unwrap();
            core.reload_kubeconfig().await.unwrap();
            cx.wait_for(t.window, WAIT, |_, cx| {
                t.model.read(cx).clusters.first().map(|c| c.generation) != before
            })
            .await;
            t.activate(cx, CONTEXT).await;
            t.wait_for_state(cx, CONTEXT, connected).await;
            t.dispatch(
                cx,
                "workspace::ShowHelmReleases",
                json!({"cluster": CONTEXT, "namespace": "demo", "name": "podinfo"}),
            )
            .unwrap();
            wait_for_row(cx, &t, "shop in demo, revision 1, deployed").await;
            let count = t
                .workspace
                .read_with(cx, |ws, cx| ws.dock_view().read(cx).tab_count());
            assert_eq!(count, tabs);
            assert_ne!(active_helm(cx, &t), old);
            old.read_with(cx, |view, _| {
                assert_eq!(view.chosen, Some(("demo".into(), "shop".into())));
                assert_eq!(view.filter, "shop");
            });
        }
    }

    // covers UP-72: Reopen shows the tab it opened before, also while that one can't read.
    #[gpui_kit::test]
    async fn reopen_adds_one_tab_for_a_definition(cx: &mut TestAppContext) {
        use crate::ui::support_tests::kubeconfig_yaml;
        cx.executor().allow_parking();
        let server = serve("shop");
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("kubeconfig");
        let mut refused = String::new();
        let t = open_workspace_with(cx, dir.path(), |_, servers| {
            refused = servers.refused.clone();
            server.write_kubeconfig(&file, Some("demo")).unwrap();
            vec![file.clone()]
        })
        .await;
        t.activate(cx, CONTEXT).await;
        t.wait_for_state(cx, CONTEXT, |s| matches!(s, ConnectionState::Connected(_)))
            .await;
        show_releases(cx, &t);
        wait_for_row(cx, &t, "shop in demo, revision 1, deployed").await;

        std::fs::write(&file, kubeconfig_yaml(&[(CONTEXT, &refused)])).unwrap();
        let core = t.model.read_with(cx, |model, _| model.core().clone());
        core.reload_kubeconfig().await.unwrap();
        t.dispatch(cx, "workspace::RefreshHelmReleases", json!({}))
            .unwrap();
        for _ in 0..2 {
            t.wait_for_element(cx, "helm-reopen").await;
            t.click(cx, "helm-reopen");
            cx.wait_for(t.window, WAIT, |window, _| {
                window.try_find("helm-error").is_some()
                    || window.try_find("helm-connecting").is_some()
            })
            .await;
            let tabs = t
                .workspace
                .read_with(cx, |ws, cx| ws.dock_view().read(cx).tab_count());
            assert_eq!(tabs, 2);
            t.dispatch(cx, "dock::PrevTab", json!(null)).unwrap();
        }
    }

    // covers UP-72: a tab that never showed a list is opened again as a new one would be, on the
    // credentials of now; one that has shown a list never is.
    #[gpui_kit::test]
    async fn a_tab_that_never_read_takes_a_new_pin_when_opened_again(cx: &mut TestAppContext) {
        cx.executor().allow_parking();
        let server = serve("shop");
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("kubeconfig");
        let t = open_workspace_with(cx, dir.path(), |_, _| {
            server.write_kubeconfig(&file, Some("demo")).unwrap();
            vec![file.clone()]
        })
        .await;
        let core = t.model.read_with(cx, |model, _| model.core().clone());
        let connected = |s: &ConnectionState| matches!(s, ConnectionState::Connected(_));
        // Another token on the same server.
        let sign_in_as = async |token: &str| {
            let mut config = serde_json::to_value(server.kubeconfig(Some("demo"))).unwrap();
            config["users"][0]["user"]["token"] = token.into();
            std::fs::write(&file, config.to_string()).unwrap();
            core.reload_kubeconfig().await.unwrap();
        };
        let tabs = |cx: &mut TestAppContext| {
            t.workspace
                .read_with(cx, |ws, cx| ws.dock_view().read(cx).tab_count())
        };
        show_releases(cx, &t);
        t.wait_for_element(cx, "helm-error").await;
        let tab = active_helm(cx, &t);

        sign_in_as("second").await;
        t.activate(cx, CONTEXT).await;
        t.wait_for_state(cx, CONTEXT, connected).await;
        t.wait_for_element(cx, "helm-reopen").await;
        t.click(cx, "helm-reopen");
        wait_for_row(cx, &t, "shop in demo, revision 1, deployed").await;
        assert_eq!(active_helm(cx, &t), tab);
        assert_eq!(tabs(cx), 1);

        // It has shown a list now: from here on it stays on its definition.
        let pin = tab.read_with(cx, |view, _| view.pin.clone());
        sign_in_as("third").await;
        t.activate(cx, CONTEXT).await;
        t.wait_for_state(cx, CONTEXT, connected).await;
        t.dispatch(cx, "workspace::RefreshHelmReleases", json!({}))
            .unwrap();
        t.wait_for_element(cx, "helm-reopen").await;
        t.click(cx, "helm-reopen");
        t.wait_for_element(cx, "helm-refresh").await;
        assert_eq!(tabs(cx), 2);
        assert_ne!(active_helm(cx, &t), tab);
        assert!(tab.read_with(cx, |view, _| view.pin == pin));
    }

    // covers UP-72: a list still shown says that its cluster is connecting too.
    #[gpui_kit::test]
    async fn connecting_is_said_above_a_list_kept(cx: &mut TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let t = open_workspace(cx, dir.path()).await;
        let view = seeded(cx, &t, vec![release_with("web", "deployed")]);
        view.update(cx, |view, cx| {
            view.list_loaded(Err(HelmError::NotConnected), cx)
        });
        assert!(t.find(cx, "helm-connect").is_some());
        cx.update_window(t.window, |_, window, cx| {
            view.update(cx, |view, cx| view.set_link(Link::Connecting, cx));
            window.render_frame(cx);
            let status = window.try_find("helm-read-status").expect("the status");
            let status = status.label().unwrap();
            assert!(status.starts_with("List from "), "{status}");
            assert!(status.ends_with("Connecting…"), "{status}");
            assert!(window.try_find("helm-connect").is_none());
        })
        .unwrap();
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
            let ended = Some(HelmError::Ended);
            assert_eq!(step(Link::Down, ended.clone()), Step::Connect);
            assert_eq!(step(Link::Up(1), ended), Step::Refresh);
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
