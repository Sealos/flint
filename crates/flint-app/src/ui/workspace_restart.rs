//! Restart Shell and Reconnect Logs: an ended tab's session again, in a tab beside it, never as if
//! nothing had changed.
//!
//! - **The connection.** Each tab remembers the whole connection it was opened on ([`ReadOn`]):
//!   its context's server, user, credentials and certificate authority. With any of them changed,
//!   both are refused, saying so. The new session is bound to what was checked, so a change in
//!   between ends it before it reads or runs anything.
//! - **The pod.** A name outlives its pod. Restart Shell reads the pod first, over the connection
//!   the cluster has (nothing connects or signs in): the same one gets the shell at once, another
//!   one of that name only after a question that says so. The exec is then for the pod read, and
//!   the core reads its uid again before it sends it.
//! - A command chosen in the dialog names its pod and connection already, and the core refuses
//!   any other.

// module-tests: workspace_restart_tests.rs

use flint_core::KindId;
use flint_core::compare::{CompareTarget, ReadThrough, SideRead};
use flint_core::handle::{AdmittedMember, ReadOn, ReadPin};
use gpui_kit::*;

use super::super::confirm::{self, DialogText};
use super::super::detail::{Opening, protected_reason, refused};
use super::super::dock::{DockTab, TabKey};
use super::super::dock_model::{self, TabCluster};
use super::super::log_view::LogView;
use super::super::terminal_model::{self, PodSeen, ShellOrigin, ShellRequest};
use super::super::terminal_view::TerminalView;
use super::Workspace;
use super::forwards::ANOTHER_QUESTION_OPEN;

/// What a pod read answers in tests, given `(namespace, pod)`.
#[cfg(test)]
type PodReader =
    std::rc::Rc<dyn Fn(&str, &str) -> Result<std::sync::Arc<flint_core::ObjectDetail>, String>>;

/// Answers the pod read of Restart Shell in place of the core, in tests.
#[cfg(test)]
pub(in crate::ui) struct TestPodReader(PodReader);

#[cfg(test)]
impl Global for TestPodReader {}

/// What Restart Shell may start a shell in.
#[derive(Debug, Clone, PartialEq, Eq)]
enum InPod {
    /// The pod with this uid only.
    Exactly(String),
    /// Whichever has the name: its uid could not be read, and the question said so.
    Named,
}

impl Workspace {
    /// Starts tab `id`'s ended session again (Reconnect Logs, Restart Shell) in a new tab beside
    /// it, keeping the ended one's output. A tab opened from a cluster set's row goes back only
    /// to the server it was admitted on, once the core confirms the context never left it.
    pub(super) fn restart_tab(&mut self, id: u64, window: &mut Window, cx: &mut Context<Self>) {
        self.when_member_holds(id, window, cx, move |ws, member, window, cx| {
            match ws.dock.read(cx).tab(id).map(|t| t.item(cx).tab_key()) {
                Some(TabKey::Shell(_)) => ws.restart_shell(id, member, window, cx),
                Some(TabKey::Logs(_)) => ws.reconnect_logs(id, member, window, cx),
                // Runs no session to start again, or (merged logs) one per cluster, each retrying.
                _ => {}
            }
        });
    }

    /// Runs `then` with the set member tab `id` is pinned to, once the core confirms that its
    /// context never left it; at once for a tab with none.
    fn when_member_holds(
        &mut self,
        id: u64,
        window: &mut Window,
        cx: &mut Context<Self>,
        then: impl FnOnce(&mut Self, Option<AdmittedMember>, &mut Window, &mut Context<Self>) + 'static,
    ) {
        let Some(member) = self.sets.tab_pin(id).cloned() else {
            then(self, None, window, cx);
            return;
        };
        let opening = match self.dock.read(cx).tab(id).map(|t| t.item(cx).tab_key()) {
            Some(TabKey::Logs(_)) => Opening::ReconnectLogs,
            Some(TabKey::Shell(_)) => Opening::RestartShell,
            _ => return,
        };
        let check = self.model.read(cx).core().check_member(&member);
        self.sets.restart = cx.spawn_in(window, async move |this, cx| {
            let changed = check.await;
            let _ = this.update_in(cx, |ws, window, cx| match changed {
                Some(why) => ws.refuse(refused(opening, &why), cx),
                None => then(ws, Some(member), window, cx),
            });
        });
    }

    /// What `cluster`'s context is on now, whole, if that is known.
    pub(super) fn read_on_now(&self, cluster: &str, cx: &App) -> Option<ReadOn> {
        self.cluster_summary(cluster, cx)?.read_on()
    }

    /// What a shell of `request` opened now is on: its cluster's connection, and the uid of its
    /// pod as its dialog or the detail pane it was asked for in has it.
    pub(super) fn shell_origin(&self, request: &ShellRequest, cx: &App) -> Option<ShellOrigin> {
        let shown = || {
            let detail = self.detail.as_ref()?.read(cx);
            let object = detail.object();
            if object.cluster != request.cluster
                || object.namespace.as_deref() != Some(request.namespace.as_str())
            {
                return None;
            }
            detail
                .shell_pods()
                .into_iter()
                .chain(detail.shell_pod())
                .find(|pod| pod.pod == request.pod)?
                .uid
        };
        Some(ShellOrigin {
            read_on: self.read_on_now(&request.cluster, cx)?,
            pod: request
                .uid
                .clone()
                .or_else(shown)
                .filter(|uid| !uid.is_empty()),
        })
    }

    /// The shell tab `id` runs and what it was opened on, or why no shell may start in its place
    /// now: its cluster is not connected, paused or protected, or its context is on another
    /// connection. Asked again after every wait.
    fn restartable_shell(
        &self,
        id: u64,
        cx: &App,
    ) -> Option<Result<(ShellRequest, ShellOrigin), String>> {
        let DockTab::Shell(view) = self.dock.read(cx).tab(id)? else {
            return None;
        };
        let view = view.read(cx);
        let request = view.request().clone();
        let cluster = request.cluster.as_str();
        let refusal = self
            .sessions_blocked(cluster, cx)
            .or_else(|| self.writes_paused_why(cluster, cx))
            .or_else(|| {
                self.is_protected(cluster, cx)
                    .then(|| protected_reason(&self.cluster_names(cx).exact(cluster)))
            })
            // A context re-pointed since would put the new shell, under the same tab and title,
            // on another cluster.
            .or_else(|| self.restart_server_changed(id, cluster, cx))
            .or_else(|| self.command_context_changed(&request, cx));
        if let Some(why) = refusal {
            return Some(Err(why));
        }
        let Some(origin) = view.opened_on().cloned() else {
            return Some(Err(dock_model::origin_unknown(cluster, "this shell was")));
        };
        if self.read_on_now(cluster, cx).as_ref() != Some(&origin.read_on) {
            let now = self.shown_server(cluster, cx);
            return Some(Err(dock_model::restart_connection_changed(
                cluster,
                now.as_deref(),
            )));
        }
        Some(Ok((request, origin)))
    }

    /// Restart Shell, `member` checked: at once for a chosen command, whose pod the core checks,
    /// else once the pod was read.
    fn restart_shell(
        &mut self,
        id: u64,
        member: Option<AdmittedMember>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let (request, origin) = match self.restartable_shell(id, cx) {
            Some(Ok(shell)) => shell,
            Some(Err(why)) => {
                self.refuse(refused(Opening::RestartShell, &why), cx);
                return;
            }
            None => return,
        };
        if let Some(uid) = request.uid.clone() {
            self.start_shell_beside(id, member, InPod::Exactly(uid), window, cx);
            return;
        }
        self.clear_action_error(cx);
        // This check replaces one still under way for another tab, which no longer waits.
        let waiting: Vec<_> = self.dock.read(cx).terminals().cloned().collect();
        for shell in waiting {
            shell.update(cx, |shell, cx| shell.set_checking_pod(false, cx));
        }
        self.set_checking_pod(id, true, cx);
        let read = self.read_pod(&request, &origin.read_on, member.as_ref(), cx);
        self.restart = cx.spawn_in(window, async move |this, cx| {
            let read = read.await;
            let _ = this.update_in(cx, |ws, window, cx| {
                ws.set_checking_pod(id, false, cx);
                ws.pod_read(id, member, read, window, cx);
            });
        });
    }

    fn set_checking_pod(&self, id: u64, checking: bool, cx: &mut Context<Self>) {
        if let Some(DockTab::Shell(view)) = self.dock.read(cx).tab(id).cloned() {
            view.update(cx, |view, cx| view.set_checking_pod(checking, cx));
        }
    }

    /// Reads `request`'s pod by name, over the connection its cluster has, if that is still `on`.
    fn read_pod(
        &self,
        request: &ShellRequest,
        on: &ReadOn,
        member: Option<&AdmittedMember>,
        cx: &App,
    ) -> impl Future<Output = SideRead> + use<> {
        let target = CompareTarget {
            kind: KindId::pods(),
            namespace: Some(request.namespace.clone()),
            name: request.pod.clone(),
        };
        let pin = ReadPin {
            definition: on.definition,
            server: Some(on.server.clone()),
        };
        let (core, cluster) = (self.session_core(member, cx), request.cluster.clone());
        #[cfg(test)]
        let faked = cx
            .try_global::<TestPodReader>()
            .map(|reader| (reader.0)(&request.namespace, &request.pod));
        async move {
            #[cfg(test)]
            if let Some(faked) = faked {
                return SideRead::from_fetch(&target, faked);
            }
            let read = core.fetch_compare_object(&cluster, &pin, target.clone(), ReadThrough::Slot);
            SideRead::from_fetch(&target, read.await)
        }
    }

    /// Goes on with Restart Shell once the pod was read: the pod the shell was in gets another at
    /// once, any other only after a question. Dropped, saying so, when the tab left the screen
    /// meanwhile.
    fn pod_read(
        &mut self,
        id: u64,
        member: Option<AdmittedMember>,
        read: SideRead,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let shell = match self.restartable_shell(id, cx) {
            // Closed meanwhile.
            None => return,
            Some(_) if self.dock.read(cx).shown_tab() != Some(id) => {
                Err("its tab left the screen while its pod was checked".to_owned())
            }
            Some(shell) => shell,
        };
        let seen = shell.and_then(|(request, origin)| {
            let seen = PodSeen::of(&request.pod, origin.pod.as_deref(), read)?;
            Ok((request, seen))
        });
        match seen {
            Err(why) => self.refuse(refused(Opening::RestartShell, &why), cx),
            Ok((_, PodSeen::Same(uid))) => {
                self.start_shell_beside(id, member, InPod::Exactly(uid), window, cx)
            }
            Ok((request, seen)) => self.ask_to_restart(id, request, seen, window, cx),
        }
    }

    /// Asks before a shell starts in a pod that is not, or may not be, the one tab `id`'s was in.
    /// Enter cancels. Confirming asks every check again and starts it in the pod asked about only.
    fn ask_to_restart(
        &mut self,
        id: u64,
        request: ShellRequest,
        seen: PodSeen,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if confirm::any_open(window, cx) {
            self.refuse(ANOTHER_QUESTION_OPEN.to_owned(), cx);
            return;
        }
        let (title, text) = terminal_model::new_pod_question(&request, &seen);
        let dialog = DialogText {
            title,
            text,
            ok: "Open Shell".into(),
            cancel: "Cancel".into(),
            id: "restart-shell-description",
            default_cancel: true,
        };
        let pod = match seen {
            PodSeen::Same(uid) | PodSeen::Other { uid, .. } | PodSeen::Unsure { uid } => {
                InPod::Exactly(uid)
            }
            PodSeen::Unread { .. } => InPod::Named,
        };
        let dock = self.dock.downgrade();
        let marks = move |cx: &App| {
            let mark = dock.upgrade().and_then(|dock| dock.read(cx).tab_mark(id));
            mark.into_iter().collect()
        };
        let view = cx.weak_entity();
        confirm::open_session_input(window, cx, dialog, 0, marks, move |window, cx| {
            let pod = pod.clone();
            let _ = view.update(cx, |_, cx| {
                cx.defer_in(window, move |ws, window, cx| {
                    ws.when_member_holds(id, window, cx, move |ws, member, window, cx| {
                        ws.start_shell_beside(id, member, pod, window, cx);
                    });
                });
            });
        });
    }

    /// Starts tab `id`'s shell again beside it, in `pod`, after every check but the pod's.
    fn start_shell_beside(
        &mut self,
        id: u64,
        member: Option<AdmittedMember>,
        pod: InPod,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let (request, origin) = match self.restartable_shell(id, cx) {
            Some(Ok(shell)) => shell,
            Some(Err(why)) => {
                self.refuse(refused(Opening::RestartShell, &why), cx);
                return;
            }
            None => return,
        };
        self.clear_action_error(cx);
        let key = TabKey::Shell(request.clone());
        let cluster = self.tab_cluster(&key, cx);
        let mut exec = request
            .exec_request(Default::default())
            .at(Some(origin.read_on.server.clone()));
        let pod = match pod {
            InPod::Exactly(uid) => {
                exec = exec.in_pod(uid.clone());
                Some(uid)
            }
            InPod::Named => None,
        };
        // On the connection just checked, and no other.
        if let Some(on) = self.slot_on(&request.cluster, cx) {
            exec = exec.on_connection(on);
        }
        let core = self.session_core(member.as_ref(), cx);
        let origin = ShellOrigin {
            read_on: origin.read_on,
            pod,
        };
        let opened = self.dock.update(cx, |dock, cx| {
            let build = move |window: &mut Window, cx: &mut Context<_>| {
                let session = core.exec(exec);
                DockTab::Shell(cx.new(|cx| {
                    let mut view = TerminalView::new(session, request, window, cx);
                    view.set_opened_on(Some(origin));
                    view
                }))
            };
            dock.open_beside(id, cluster, build, window, cx)
        });
        if let Some(opened) = opened {
            self.sets.keep_tab_pin(opened, member);
        }
    }

    /// Why Reconnect would read another connection than the one `log` was opened on, if it would.
    pub(super) fn reconnect_moved(&self, log: &Entity<LogView>, cx: &App) -> Option<String> {
        let log = log.read(cx);
        let cluster = log.request().cluster.as_str();
        let now = self.read_on_now(cluster, cx);
        let Some(was) = log.opened_on() else {
            return Some(dock_model::reconnect_unknown(cluster));
        };
        if now.as_ref() == Some(was) {
            return None;
        }
        let shown = self.shown_server(cluster, cx);
        let at = TabCluster::new(cluster, Some(&was.server));
        Some(match at.is_at(shown.as_deref()) {
            true => dock_model::reconnect_connection_changed(cluster, shown.as_deref()),
            false => {
                dock_model::reconnect_server_changed(cluster, Some(&was.server), shown.as_deref())
            }
        })
    }

    /// The connection log tab `view`, opened on `cluster`, was opened on, while its context is still
    /// on all of it: what an action on the pods it lists reads. `None` once anything changed.
    pub(super) fn log_tab_on(
        &self,
        repointed: bool,
        cluster: &TabCluster,
        view: &Entity<LogView>,
        cx: &App,
    ) -> Option<ReadOn> {
        let log = view.read(cx);
        let now = self.tab_cluster(&TabKey::Logs(log.request().clone()), cx);
        let same = !repointed
            && now == cluster.clone().unbound()
            && self.reconnect_moved(view, cx).is_none();
        log.opened_on().filter(|_| same).cloned()
    }

    /// Reconnect Logs, `member` checked: the logs again beside the ended tab, set up as it was.
    fn reconnect_logs(
        &mut self,
        id: u64,
        member: Option<AdmittedMember>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(DockTab::Logs(view)) = self.dock.read(cx).tab(id).cloned() else {
            return;
        };
        let request = view.read(cx).request().clone();
        let refusal = self
            .sessions_blocked(&request.cluster, cx)
            .or_else(|| self.reconnect_moved(&view, cx));
        if let Some(why) = refusal {
            self.refuse(refused(Opening::ReconnectLogs, &why), cx);
            return;
        }
        let Some(read_on) = view.read(cx).opened_on().cloned() else {
            return;
        };
        self.clear_action_error(cx);
        let cluster = self.tab_cluster(&TabKey::Logs(request.clone()), cx);
        let core = self.session_core(member.as_ref(), cx);
        let from = view.read(cx).continuation();
        let opened = self.dock.update(cx, |dock, cx| {
            let build = move |window: &mut Window, cx: &mut Context<_>| {
                DockTab::Logs(
                    cx.new(|cx| LogView::continued(core, request, read_on, from, window, cx)),
                )
            };
            dock.open_beside(id, cluster, build, window, cx)
        });
        if let Some(opened) = opened {
            self.sets.keep_tab_pin(opened, member);
        }
    }

    /// Open New Logs: the shown tab's logs on the connection its context has now, as if opened for
    /// the first time. Always a new tab: the one shown answers for the same logs once it read them
    /// to their end (Previous Logs), but on the other connection.
    pub(super) fn open_new_logs(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let dock = self.dock.read(cx);
        let Some((id, view)) = dock.shown_tab().zip(dock.active_log()) else {
            return;
        };
        let view = view.read(cx);
        if !view.offers_new_logs() {
            return;
        }
        let request = view.request().clone();
        let member = match self.sessions_blocked(&request.cluster, cx) {
            Some(why) => Err(why),
            None => self.session_member(&request.cluster, cx),
        };
        let member = match member {
            Ok(member) => member,
            Err(why) => {
                self.refuse(refused(Opening::Logs, &why), cx);
                return;
            }
        };
        self.clear_action_error(cx);
        let server = match &member {
            Some(member) => Some(member.server().to_owned()),
            None => self.shown_server(&request.cluster, cx),
        };
        let on = self.read_on_now(&request.cluster, cx);
        let cluster = self.tab_cluster(&TabKey::Logs(request.clone()), cx);
        let core = self.session_core(member.as_ref(), cx);
        let opened = self.dock.update(cx, |dock, cx| {
            let build = move |window: &mut Window, cx: &mut Context<_>| {
                DockTab::Logs(cx.new(|cx| {
                    let mut view = LogView::at(core, request, server, window, cx);
                    view.set_opened_on(on);
                    view
                }))
            };
            dock.open_beside(id, cluster, build, window, cx)
        });
        if let Some(opened) = opened {
            self.sets.keep_tab_pin(opened, member);
        }
    }
}

#[cfg(test)]
#[path = "workspace_restart_tests.rs"]
mod tests;
#[cfg(test)]
pub(in crate::ui) use tests::{answer_pod_reads, web};
