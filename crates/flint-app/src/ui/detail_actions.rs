//! The detail pane's registered actions ([`crate::ui::registry`]), their handlers, and the
//! checks the workspace's guards share with them. The pane's buttons, tabs and toggles dispatch
//! these actions, and so does a pod or workload row's context menu: selecting a row shows it
//! here, so Logs, Previous Logs and Shell act on the selected row (UP-47).
//!
//! Those three may be asked for before the object has loaded, from a row just selected: they
//! then wait ([`Plan::Wait`]) and run once it has, or give up after [`PENDING_TIMEOUT`]. Shell
//! on a workload always waits for a current list of its pods (see `detail_pods`). An action
//! that is refused, at once or once loaded, says why ([`DetailEvent::Refused`]).

use flint_core::action_kinds::ScalePaths;
use flint_core::autoscaler_hold::{self, HoldState, ScaledWorkload};
use flint_core::cronjob_suspend;
use flint_core::karpenter_protect::{self, Protection};
use flint_core::port_forward::{DeclaredPort, ForwardTarget, declared_ports};
use flint_core::{KindId, LogSubject, LogTarget, PodSet, SlotBinding, WorkloadPod, WorkloadTarget};
use gpui_kit::*;
use serde_json::Value;

use super::super::log_view::LogRequest;
use super::super::registry::{
    ActionError, ApplyYamlEdit, BackToYamlEdit, Bind, CancelYamlEdit, Close, EditYaml,
    GoToYamlProblem, NextYamlProblem, OnView, OpenContainerLogs, OpenContainerShell, OpenLogs,
    OpenPreviousLogs, OpenShell, PreviousYamlProblem, Refresh, ReloadYamlEdit, ReviewYamlEdit,
    RunShellCommand, ShowOverview, ShowYaml, ToggleAnnotations, ToggleIdentifiers, ToggleLabels,
    ToggleManagedFields, ToggleSecretValue,
};
use super::super::shell_command::ShellCommand;
use super::super::terminal_model::{self, BoundPod, ShellRequest};
use super::access::Gated;
use super::{
    DetailEvent, DetailTab, DetailView, Fetch, PENDING_TIMEOUT, Pending, Pods, Subject, TakeFocus,
    Waiting,
};

/// What Logs, Previous Logs or Shell does for the shown object now.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(in crate::ui) enum Plan<T> {
    /// Open this tab.
    Open(T),
    /// Wait until the pod (or the workload's pods) has loaded, then decide.
    Wait,
}

/// A tab to open.
#[derive(Debug, Clone)]
pub enum Opened {
    Logs(LogRequest),
    Shell(ShellRequest),
}

impl Opened {
    /// Whether a dialog named the pod it opens in and the connection: it is about that pod,
    /// whatever the pane shows since.
    pub(in crate::ui) fn is_bound(&self) -> bool {
        matches!(self, Opened::Shell(request) if request.on.is_some())
    }

    pub(in crate::ui) fn opening(&self) -> Opening {
        match self {
            Opened::Logs(request) if request.previous => Opening::PreviousLogs,
            Opened::Logs(_) => Opening::Logs,
            Opened::Shell(_) => Opening::Shell,
        }
    }

    fn event(self, focus: TakeFocus) -> DetailEvent {
        match self {
            Opened::Logs(request) => DetailEvent::OpenLogs(request, focus),
            Opened::Shell(request) => DetailEvent::OpenShell(request, focus),
        }
    }
}

impl<T> Plan<T> {
    fn map<U>(self, f: impl FnOnce(T) -> U) -> Plan<U> {
        match self {
            Plan::Open(t) => Plan::Open(f(t)),
            Plan::Wait => Plan::Wait,
        }
    }
}

/// Where a shell opens: a pod and its app containers, with the one picked by default first.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(in crate::ui) struct ShellPod {
    pub pod: String,
    /// The pod's uid, if known.
    pub uid: Option<String>,
    /// The app containers, in spec order.
    pub containers: Vec<String>,
    pub default: String,
    /// Those of them whose status says they are not running (waiting, crash-looping,
    /// terminated): a picker lists them disabled. Not known for a workload's pods.
    pub not_running: Vec<String>,
}

/// The pod a shell was asked for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(in crate::ui) enum PickedPod {
    /// The pod of that name when the shell opens.
    Named(String),
    /// The pod a dialog named, and the connection it was confirmed on: refused once another has
    /// its name, or the cluster is on another connection.
    Bound(BoundPod, SlotBinding),
}

impl PickedPod {
    fn name(&self) -> &str {
        match self {
            PickedPod::Named(name) => name,
            PickedPod::Bound(pod, _) => pod.name(),
        }
    }
}

/// Why an action was refused, in words for the user.
pub(in crate::ui) fn reason(error: &ActionError) -> String {
    match error {
        ActionError::Rejected { reason, .. } => reason.clone(),
        other => other.to_string(),
    }
}

/// What a refused Logs, Previous Logs or Shell was to open.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(in crate::ui) enum Opening {
    Logs,
    PreviousLogs,
    Shell,
    /// Both Logs and Shell, refused for the same reason (the pane's caption says it once).
    LogsAndShell,
    /// An ended log tab's Reconnect.
    ReconnectLogs,
    /// An ended shell tab's Restart shell.
    RestartShell,
    /// A resource action (delete, scale, restart, cordon, uncordon, drain).
    Write(super::super::resource_actions::ResourceAction),
}

impl Opening {
    /// What could not be done, as the refusal's sentence starts.
    fn cant(self) -> &'static str {
        match self {
            Opening::Logs => "Can't open the logs",
            Opening::PreviousLogs => "Can't open the previous logs",
            Opening::Shell => "Can't open a shell",
            Opening::LogsAndShell => "Can't open the logs or a shell",
            Opening::ReconnectLogs => "Can't reconnect the logs",
            Opening::RestartShell => "Can't restart the shell",
            Opening::Write(action) => action.cant(),
        }
    }
}

/// Why Shell (and, later, any action that changes the cluster) cannot run on a protected
/// cluster (ADR-0015), as the refusals, tooltips and menus say it.
/// `shown` is the cluster's [`ClusterNames::exact`](flint_core::display::ClusterNames::exact)
/// label, which keeps its real name and tells it from its siblings. Only for display: what is
/// protected is decided elsewhere, and nothing compares this text.
pub(in crate::ui) fn protected_reason(shown: &str) -> String {
    format!("{shown} is protected (read-only in Flint) until you unlock it")
}

/// [`protected_reason`] where the Unlock entry right after it names the cluster.
pub(in crate::ui) const PROTECTED_NOTE: &str = "Protected: read-only until unlocked";

/// [`protected_reason`] as the caption under the pane's buttons, where a long cluster name
/// would crowd it out. The Shell button's tooltip still names the cluster.
pub(in crate::ui) const PROTECTED_CAPTION: &str = "Read-only: unlock to open a shell.";

/// A refusal as one sentence that names what was refused, then why: "Can't open a shell: no
/// pod of Deployment web is ready." Every refusal the strip over the dock and the pane's
/// captions show is worded here.
pub(in crate::ui) fn refused(opening: Opening, why: &str) -> String {
    let why = why.trim_end();
    // A reason cut short ends in "…", which ends the sentence too.
    let end = if why.ends_with(['.', '!', '?', '…']) {
        ""
    } else {
        "."
    };
    format!("{}: {why}{end}", opening.cant())
}

impl From<&Pending> for Opening {
    fn from(action: &Pending) -> Self {
        match action {
            Pending::Logs { previous: false } => Opening::Logs,
            Pending::Logs { previous: true } => Opening::PreviousLogs,
            Pending::Shell { .. } => Opening::Shell,
        }
    }
}

impl DetailView {
    /// Every detail action and its handler, for [`Bind`].
    pub fn bind_actions<B: Bind<Self>>(bind: B) -> B {
        Self::bind_bound_actions(Self::bind_shown_actions(bind))
    }

    /// The actions that also run while another view covers the pane: a command whose dialog
    /// already named its pod and connection, and Cancel, which brings the edit in front.
    pub fn bind_bound_actions<B: Bind<Self>>(bind: B) -> B {
        bind.bind::<CancelYamlEdit>(|view, _, window, cx| view.cancel_edit(window, cx))
            .bind::<RunShellCommand>(|view, action, window, cx| {
                let pod = action.pod.clone().zip(action.on);
                let unbound = pod.is_none();
                let shell = Pending::Shell {
                    container: action.container.clone(),
                    pod: pod.map(|(pod, on)| PickedPod::Bound(pod, on)),
                    command: action.command.clone(),
                };
                // Its guard refuses this too: without a pod it would open in whichever is first.
                if unbound {
                    let e = ActionError::unavailable::<RunShellCommand>();
                    return view.refuse(&shell, &e, cx);
                }
                view.request(shell, window, cx)
            })
    }

    /// The actions on the object the pane shows, which run only while it is on screen.
    pub fn bind_shown_actions<B: Bind<Self>>(bind: B) -> B {
        bind.bind::<Refresh>(|view, _, window, cx| view.refresh(window, cx))
            .bind::<Close>(|_, _, _, cx| cx.emit(DetailEvent::Close))
            .bind::<ShowOverview>(|view, _, window, cx| {
                view.keep_focus_from_hidden_editor(window, cx);
                view.show_tab(DetailTab::Overview, cx);
            })
            .bind::<ShowYaml>(|view, _, window, cx| {
                view.show_tab(DetailTab::Yaml, cx);
                view.focus_shown_editor(window, cx);
            })
            .bind::<ToggleManagedFields>(|view, _, window, cx| {
                if view.has_managed_fields() {
                    view.toggle_managed_fields(window, cx)
                }
            })
            .bind::<EditYaml>(|view, _, window, cx| view.start_edit(window, cx))
            .bind::<ReviewYamlEdit>(|view, _, window, cx| view.review_edit(window, cx))
            .bind::<ApplyYamlEdit>(|view, _, window, cx| view.apply_edit(window, cx))
            .bind::<ReloadYamlEdit>(|view, _, window, cx| view.reload_edit(window, cx))
            .bind::<BackToYamlEdit>(|view, _, window, cx| view.back_to_edit(window, cx))
            .bind::<GoToYamlProblem>(|view, _, window, cx| view.go_to_edit_problem(window, cx))
            .bind::<NextYamlProblem>(|view, _, window, cx| view.step_edit_problem(true, window, cx))
            .bind::<PreviousYamlProblem>(|view, _, window, cx| {
                view.step_edit_problem(false, window, cx)
            })
            .bind::<ToggleLabels>(|view, _, _, cx| {
                view.show_labels = Some(!view.labels_open());
                cx.notify();
            })
            .bind::<ToggleIdentifiers>(|view, _, _, cx| {
                view.show_identifiers = !view.show_identifiers;
                cx.notify();
            })
            .bind::<ToggleAnnotations>(|view, _, _, cx| {
                view.show_annotations = !view.show_annotations;
                cx.notify();
            })
            .bind::<ToggleSecretValue>(Self::toggle_secret_value)
            .bind::<OpenLogs>(|view, _, window, cx| {
                view.request(Pending::Logs { previous: false }, window, cx)
            })
            .bind::<OpenPreviousLogs>(|view, _, window, cx| {
                view.request(Pending::Logs { previous: true }, window, cx)
            })
            .bind::<OpenContainerLogs>(|view, action, _, cx| {
                match view.log_plan::<OpenContainerLogs>(Some(&action.container), action.previous) {
                    Ok(Plan::Open(request)) => {
                        cx.emit(DetailEvent::OpenLogs(request, TakeFocus::Yes))
                    }
                    Ok(Plan::Wait) => {}
                    Err(e) => {
                        let previous = action.previous;
                        view.refuse(&Pending::Logs { previous }, &e, cx)
                    }
                }
            })
            .bind::<OpenShell>(|view, _, window, cx| {
                view.request(
                    Pending::Shell {
                        container: None,
                        pod: None,
                        command: ShellCommand::default(),
                    },
                    window,
                    cx,
                )
            })
            .bind::<OpenContainerShell>(|view, action, window, cx| {
                let container = Some(action.container.clone());
                let pod = action.pod.clone().map(PickedPod::Named);
                let command = ShellCommand::default();
                let shell = Pending::Shell {
                    container,
                    pod,
                    command,
                };
                view.request(shell, window, cx)
            })
    }

    /// Runs Logs, Previous Logs or Shell now, or once what it needs has loaded. The latest ask
    /// wins over one still waiting.
    pub(super) fn request(&mut self, action: Pending, window: &mut Window, cx: &mut Context<Self>) {
        match self.plan(&action, false) {
            Ok(Plan::Open(opened)) => {
                self.pending = None;
                cx.emit(opened.event(TakeFocus::Yes));
            }
            Ok(Plan::Wait) => {
                let workload_shell = matches!(
                    (&action, self.subject),
                    (Pending::Shell { .. }, Subject::Workload(_))
                );
                self.wait_for(action, TakeFocus::IfStill(window.focused(cx)), cx);
                // Where focus settles once this ask is handled (a menu the ask came from gives
                // focus back as it closes) is what must still have it when the wait ends.
                let this = cx.weak_entity();
                window.defer(cx, move |window, cx| {
                    let focus = window.focused(cx);
                    let _ = this.update(cx, |view, _| {
                        if let Some(waiting) = &mut view.pending {
                            waiting.focus = TakeFocus::IfStill(focus);
                        }
                    });
                });
                if workload_shell {
                    self.list_pods(flint_core::Freshness::Current, cx);
                }
            }
            Err(e) => {
                self.pending = None;
                self.refuse(&action, &e, cx);
            }
        }
        cx.notify();
    }

    /// Waits to run `action` until what it needs has loaded, for [`PENDING_TIMEOUT`] at most.
    pub(super) fn wait_for(&mut self, action: Pending, focus: TakeFocus, cx: &mut Context<Self>) {
        let timer = cx.background_executor().timer(PENDING_TIMEOUT);
        // Replacing the wait drops this task, so it only ever ends its own wait.
        let timeout = cx.spawn(async move |this, cx| {
            timer.await;
            let _ = this.update(cx, |view, cx| view.give_up(cx));
        });
        self.pending = Some(Waiting {
            action,
            focus,
            _timeout: timeout,
        });
    }

    fn give_up(&mut self, cx: &mut Context<Self>) {
        let seconds = PENDING_TIMEOUT.as_secs();
        self.end_wait(cx, |what| {
            format!("gave up waiting for {what} ({seconds} s)")
        });
    }

    /// Whether a Logs or Shell waits that was asked for on what the pane shows. A command whose
    /// dialog named its pod is bound to that pod, not to the pane.
    pub(in crate::ui) fn waits_for_the_pane(&self) -> bool {
        self.pending.as_ref().is_some_and(|waiting| {
            !matches!(
                &waiting.action,
                Pending::Shell {
                    pod: Some(PickedPod::Bound(..)),
                    ..
                }
            )
        })
    }

    /// Drops what waits: its object left the screen, so what opened would be out of the blue.
    pub(in crate::ui) fn drop_wait(&mut self, cx: &mut Context<Self>) {
        self.end_wait(cx, |what| {
            format!("it left the screen while waiting for {what}")
        });
    }

    /// Ends the wait, saying `why` of what it waited for.
    fn end_wait(&mut self, cx: &mut Context<Self>, why: impl FnOnce(&str) -> String) {
        let Some(waiting) = self.pending.take() else {
            return;
        };
        // A list that hangs must not hold the next Shell: it starts its own.
        if let (Pending::Shell { .. }, Subject::Workload(_)) = (&waiting.action, self.subject) {
            self.listing = None;
            self.current_wanted = false;
        }
        let what = self.waiting_for(&waiting.action);
        cx.emit(DetailEvent::Refused(refused(
            Opening::from(&waiting.action),
            &why(&what),
        )));
        cx.notify();
    }

    /// What a waiting action waits for, in words.
    pub(in crate::ui) fn waiting_for(&self, action: &Pending) -> String {
        match (action, self.subject) {
            (Pending::Shell { .. }, Subject::Workload(kind)) => {
                format!(
                    "the pods of {} {} to be listed",
                    kind.name(),
                    self.object.name
                )
            }
            _ => format!("{} to load", self.object.name),
        }
    }

    /// What is waiting, if anything, and for what: for the pane to show.
    pub(in crate::ui) fn waiting(&self) -> Option<String> {
        let waiting = self.pending.as_ref()?;
        Some(format!(
            "{} opens once {}",
            action_name(&waiting.action),
            self.waiting_for(&waiting.action)
                .replace(" to be listed", " are listed")
                .replace(" to load", " has loaded")
        ))
    }

    fn refuse(&mut self, action: &Pending, error: &ActionError, cx: &mut Context<Self>) {
        cx.emit(DetailEvent::Refused(refused(action.into(), &reason(error))));
    }

    /// Runs the action waiting, now that the object has loaded (or failed to). A workload's
    /// Shell keeps waiting: it waits for its pods ([`DetailView::run_pending_listed`]).
    pub(super) fn run_pending(&mut self, cx: &mut Context<Self>) {
        self.settle(false, cx);
    }

    /// Runs the action waiting, now that a current list of the workload's pods arrived.
    pub(super) fn run_pending_listed(&mut self, cx: &mut Context<Self>) {
        self.settle(true, cx);
    }

    fn settle(&mut self, listed: bool, cx: &mut Context<Self>) {
        let Some(waiting) = &self.pending else {
            return;
        };
        match self.plan(&waiting.action, listed) {
            Ok(Plan::Wait) => {}
            Ok(Plan::Open(opened)) => {
                let waiting = self.pending.take().expect("checked above");
                cx.emit(DetailEvent::WaitEnded(opened, waiting.focus));
            }
            Err(e) => {
                let waiting = self.pending.take().expect("checked above");
                self.refuse(&waiting.action, &e, cx);
            }
        }
        cx.notify();
    }

    /// What `action` does now. `listed`: a current list of a workload's pods just arrived, so
    /// a Shell into it can decide.
    fn plan(&self, action: &Pending, listed: bool) -> Result<Plan<Opened>, ActionError> {
        Ok(match action {
            Pending::Logs { previous: false } => {
                self.log_plan::<OpenLogs>(None, false)?.map(Opened::Logs)
            }
            Pending::Logs { previous: true } => self
                .log_plan::<OpenPreviousLogs>(None, true)?
                .map(Opened::Logs),
            Pending::Shell {
                container: None,
                pod: None,
                ..
            } => self
                .shell_plan::<OpenShell>(None, None, listed)?
                .map(Opened::Shell),
            Pending::Shell {
                container,
                pod,
                command,
            } => {
                let name = pod.as_ref().map(PickedPod::name);
                let plan =
                    self.shell_plan::<OpenContainerShell>(container.as_deref(), name, listed)?;
                // Against what the plan was just made from: the pods listed for it, or the pod
                // loaded.
                match (plan, pod) {
                    (Plan::Open(request), Some(PickedPod::Bound(bound, on))) => {
                        self.bound_pod(bound)
                            .unwrap_or_else(|| Err(terminal_model::uid_unknown(bound.name())))
                            .map_err(ActionError::rejected::<RunShellCommand>)?;
                        // The core checks both once more, right before the exec.
                        Plan::Open(Opened::Shell(request.running(command.clone(), bound, *on)))
                    }
                    (plan, _) => plan.map(Opened::Shell),
                }
            }
        })
    }

    /// The app containers of the fetched pod; empty for other kinds or before the fetch.
    fn pod_shell_containers(&self) -> impl Iterator<Item = &super::super::object::PodContainer> {
        self.fetched_containers().iter().filter(|c| !c.init)
    }

    /// Why the fetched pod takes no shell any more: it finished or is being deleted.
    fn pod_finished(&self) -> Option<String> {
        let Fetch::Loaded { detail, .. } = &self.fetch else {
            return None;
        };
        let object = &detail.object;
        let name = &self.object.name;
        if object
            .pointer("/metadata/deletionTimestamp")
            .is_some_and(|t| !t.is_null())
        {
            return Some(format!("pod {name} is being deleted"));
        }
        match object.pointer("/status/phase").and_then(Value::as_str) {
            Some(phase @ ("Succeeded" | "Failed")) => {
                Some(format!("pod {name} has finished ({phase})"))
            }
            _ => None,
        }
    }

    /// Where Shell opens, as far as known now: the shown pod, or the first ready pod of the
    /// workload's pods as last listed ([`WorkloadPod::first_ready`]). Shell itself lists them
    /// again first.
    pub(in crate::ui) fn shell_pod(&self) -> Option<ShellPod> {
        match self.subject {
            Subject::Pod => {
                let containers: Vec<String> = self
                    .pod_shell_containers()
                    .map(|c| c.name.clone())
                    .collect();
                let default = self
                    .pod_shell_containers()
                    .find(|c| c.default)
                    .or_else(|| self.pod_shell_containers().next())?
                    .name
                    .clone();
                let not_running = self
                    .pod_shell_containers()
                    .filter(|c| c.not_running)
                    .map(|c| c.name.clone())
                    .collect();
                Some(ShellPod {
                    pod: self.object.name.clone(),
                    uid: self.forward_uid(),
                    containers,
                    default,
                    not_running,
                })
            }
            // Listed before the workload changed, a pod named could be gone: none is named
            // until they are listed again.
            Subject::Workload(_) => match &self.pods {
                Pods::Listed(pods) if !self.pods_stale => shell_pod_of(pods),
                _ => None,
            },
            Subject::Other => None,
        }
    }

    /// [`Self::shell_pod`], or the shown pod when `pod` is its name: another name is refused
    /// (a pod's shell opens in that pod only).
    fn shell_pod_named<A: Action>(
        &self,
        pod: Option<&str>,
    ) -> Result<Option<ShellPod>, ActionError> {
        match pod {
            Some(name) if name != self.object.name => Err(ActionError::rejected::<A>(format!(
                "a pod's shell opens in that pod only, not in {name}"
            ))),
            _ => Ok(self.shell_pod()),
        }
    }

    /// The ready pods of the workload shown, as last listed, by name: what a Shell pod picker
    /// offers, the first being the one Shell opens in. Empty for a pod, and until the pods are
    /// listed.
    pub(in crate::ui) fn shell_pods(&self) -> Vec<ShellPod> {
        match (&self.subject, &self.pods) {
            (Subject::Workload(_), Pods::Listed(pods)) if !self.pods_stale => {
                let mut ready: Vec<&WorkloadPod> = pods
                    .iter()
                    .filter(|p| p.ready && p.default_container.is_some())
                    .collect();
                ready.sort_by(|a, b| a.name.cmp(&b.name));
                ready.into_iter().filter_map(shell_pod_from).collect()
            }
            _ => Vec::new(),
        }
    }

    /// Where Forward Port goes on this object: its namespace, a pod or service, and the ports
    /// it declares once fetched. `None` for any other kind.
    pub(in crate::ui) fn forward_target(
        &self,
    ) -> Option<(String, ForwardTarget, Vec<DeclaredPort>)> {
        let name = self.object.name.clone();
        let target = if self.object.kind == KindId::pods() {
            ForwardTarget::Pod(name)
        } else if self.object.kind == KindId::new("", "services") {
            ForwardTarget::Service(name)
        } else {
            return None;
        };
        let ports = match &self.fetch {
            Fetch::Loaded { detail, .. } => declared_ports(&detail.object),
            _ => Vec::new(),
        };
        Some((self.object.namespace.clone()?, target, ports))
    }

    /// The pod a dialog that names one opens a shell in, with its containers: the one of that
    /// name, or what [`Self::shell_pod`] gives. `Err` says why none can be named now: it is not
    /// loaded or listed (yet), or its uid is not known.
    pub(in crate::ui) fn shell_target(
        &self,
        pod: Option<&str>,
    ) -> Result<(ShellPod, BoundPod), String> {
        let found = match self.subject {
            Subject::Other => None,
            Subject::Pod => match &self.fetch {
                Fetch::Loading => return Err(format!("{} is still loading", self.object.name)),
                Fetch::Failed(e) => return Err(format!("the pod could not be fetched: {e}")),
                Fetch::Loaded { .. } => self.shell_pod_named::<RunShellCommand>(pod),
            }
            .map_err(|e| reason(&e))?,
            Subject::Workload(kind) => match &self.pods {
                Pods::Failed(e) => return Err(self.list_failed(kind, e)),
                Pods::Listed(pods) if !self.pods_stale => {
                    shell_pod_in::<RunShellCommand>(pods, pod).map_err(|e| reason(&e))?
                }
                _ => {
                    return Err(format!(
                        "the pods of {} {} are still being listed",
                        kind.name(),
                        self.object.name
                    ));
                }
            },
        };
        let found = found.ok_or_else(|| self.no_shell_pod())?;
        let bound = BoundPod::new(&found.pod, found.uid.as_deref())
            .ok_or_else(|| terminal_model::uid_unknown(&found.pod))?;
        Ok((found, bound))
    }

    /// Whether `bound` is still the pod of its name, as last loaded or listed (a list older than
    /// the workload counts: Shell lists the pods again anyway); `Err` says why not. `None` while
    /// nothing is loaded or listed to tell by.
    pub(in crate::ui) fn bound_pod(&self, bound: &BoundPod) -> Option<Result<(), String>> {
        let gone = || Err(format!("pod {} is gone", bound.name()));
        Some(match (self.subject, &self.fetch, &self.pods) {
            (Subject::Pod, Fetch::Loaded { .. }, _) if self.object.name != bound.name() => gone(),
            (Subject::Pod, Fetch::Loaded { .. }, _) => bound.check(self.forward_uid().as_deref()),
            (Subject::Workload(_), _, Pods::Listed(pods)) => {
                match pods.iter().find(|p| p.name == bound.name()) {
                    Some(pod) => bound.check(pod.uid.as_deref()),
                    None => gone(),
                }
            }
            _ => return None,
        })
    }

    /// Whether [`RunShellCommand`] can be asked for now: what [`Self::shell_check`] asks of the pod
    /// it names, which must still be that pod.
    pub(in crate::ui) fn bound_shell_check(
        &self,
        action: &RunShellCommand,
    ) -> Result<(), ActionError> {
        let (Some(pod), Some(_)) = (&action.pod, action.on) else {
            return Err(ActionError::unavailable::<RunShellCommand>());
        };
        self.shell_check::<RunShellCommand>(action.container.as_deref(), Some(pod.name()))?;
        self.bound_pod(pod)
            .unwrap_or(Ok(()))
            .map_err(ActionError::rejected::<RunShellCommand>)
    }

    /// The uid of the pod shown, once loaded: a forward reaches that pod and no other.
    pub(in crate::ui) fn forward_uid(&self) -> Option<String> {
        if self.object.kind != KindId::pods() {
            return None;
        }
        match &self.fetch {
            Fetch::Loaded { detail, .. } => detail
                .object
                .pointer("/metadata/uid")
                .and_then(serde_json::Value::as_str)
                .map(str::to_owned),
            _ => None,
        }
    }

    /// Whether Forward Port can be asked for now, as far as known. It opens a channel into the
    /// cluster, so it is refused as a shell is.
    pub(in crate::ui) fn forward_check<A: Action>(&self) -> Result<(), ActionError> {
        if self.forward_target().is_none() {
            return Err(ActionError::rejected::<A>(
                "a port forward reaches a pod or a service",
            ));
        }
        if self.object.kind == KindId::pods()
            && matches!(self.fetch, Fetch::Loading | Fetch::Loaded { .. })
            && self.forward_uid().is_none()
        {
            return Err(ActionError::rejected::<A>(format!(
                "{} is still loading",
                self.object.name
            )));
        }
        if self.gone {
            return Err(ActionError::rejected::<A>(format!(
                "{} was deleted",
                self.object.name
            )));
        }
        if self.protected {
            return Err(ActionError::rejected::<A>(protected_reason(
                &self.cluster_label,
            )));
        }
        if let Some(why) = self.access.forbidden(Gated::PortForward) {
            return Err(ActionError::rejected::<A>(why));
        }
        if let Fetch::Failed(e) = &self.fetch {
            return Err(ActionError::rejected::<A>(format!(
                "{} could not be fetched: {e}",
                self.object.name
            )));
        }
        if self.subject == Subject::Pod
            && let Some(why) = self.pod_finished()
        {
            return Err(ActionError::rejected::<A>(why));
        }
        Ok(())
    }

    /// Whether [`Self::forward_check`] refuses because the cluster is protected.
    pub(in crate::ui) fn forward_protected(&self) -> bool {
        !self.gone && self.protected && self.forward_target().is_some()
    }

    /// Whether [`Self::shell_check`] refuses because the cluster is protected: the decision the
    /// menu and captions shorten their text on.
    pub(in crate::ui) fn shell_protected(&self) -> bool {
        !self.gone
            && self.protected
            && self.row_writes_paused.is_none()
            && self.subject != Subject::Other
    }

    /// Whether [`OpenShell`] (no container) or [`OpenContainerShell`] (a container) can be
    /// asked for now, as far as known: what the guards, the row menu and the pane's button
    /// show. Asked for while the object or a workload's pods are not known yet, it waits.
    pub(in crate::ui) fn shell_check<A: Action>(
        &self,
        container: Option<&str>,
        pod: Option<&str>,
    ) -> Result<(), ActionError> {
        if self.gone {
            return Err(ActionError::rejected::<A>(format!(
                "{} was deleted",
                self.object.name
            )));
        }
        // Before protection: no unlock would allow a shell while this holds.
        if self.subject != Subject::Other
            && let Some(why) = &self.row_writes_paused
        {
            return Err(ActionError::rejected::<A>(why.clone()));
        }
        if self.shell_protected() {
            return Err(ActionError::rejected::<A>(protected_reason(
                &self.cluster_label,
            )));
        }
        if self.subject != Subject::Other
            && let Some(why) = self.access.forbidden(Gated::Shell)
        {
            return Err(ActionError::rejected::<A>(why));
        }
        let target = match self.subject {
            Subject::Other => {
                return Err(ActionError::rejected::<A>(
                    "a shell opens in a pod or a workload's pod",
                ));
            }
            Subject::Pod => match &self.fetch {
                Fetch::Loading => return Ok(()),
                Fetch::Failed(e) => {
                    return Err(ActionError::rejected::<A>(format!(
                        "the pod could not be fetched: {e}"
                    )));
                }
                Fetch::Loaded { .. } => {
                    if let Some(why) = self.pod_finished() {
                        return Err(ActionError::rejected::<A>(why));
                    }
                    self.shell_pod_named::<A>(pod)?
                }
            },
            // Not known, or not to be trusted (listed before the workload changed, or the list
            // failed): Shell lists the pods when asked, so it may run.
            Subject::Workload(_) if self.pods_stale => return Ok(()),
            Subject::Workload(_) => match &self.pods {
                Pods::NotListed | Pods::Failed(_) => return Ok(()),
                Pods::Listed(pods) => shell_pod_in::<A>(pods, pod)?,
            },
        };
        let Some(target) = target else {
            return Err(ActionError::rejected::<A>(self.no_shell_pod()));
        };
        check_container::<A>(&target, container).map(|_| ())
    }

    /// The pod a Shell picker offers, when it has several containers and a shell can open in
    /// one of them now (the default one may not be running while another is).
    pub(in crate::ui) fn shell_picker(&self) -> Option<ShellPod> {
        let pod = self.shell_pod()?;
        let open = pod.containers.iter().any(|c| {
            self.shell_check::<OpenContainerShell>(Some(c), None)
                .is_ok()
        });
        (pod.containers.len() > 1 && open).then_some(pod)
    }

    fn list_failed(&self, kind: flint_core::WorkloadKind, error: &str) -> String {
        format!(
            "the pods of {} {} could not be listed: {error}",
            kind.name(),
            self.object.name
        )
    }

    fn no_shell_pod(&self) -> String {
        match self.subject {
            Subject::Workload(kind) => {
                format!("no pod of {} {} is ready", kind.name(), self.object.name)
            }
            _ => "the pod has no app container".to_owned(),
        }
    }

    /// The shell tab [`OpenShell`] and [`OpenContainerShell`] open: the named container (or the
    /// default one) of the shown pod, once it has loaded, or of the first ready pod of a
    /// workload, once its pods were just listed (`listed`) and never from a list before. A
    /// deleted or finished pod, or a failed list, has no shell.
    pub(in crate::ui) fn shell_plan<A: Action>(
        &self,
        container: Option<&str>,
        pod: Option<&str>,
        listed: bool,
    ) -> Result<Plan<ShellRequest>, ActionError> {
        if self.gone {
            return Err(ActionError::rejected::<A>(format!(
                "{} was deleted",
                self.object.name
            )));
        }
        let target = match self.subject {
            Subject::Other => {
                return Err(ActionError::rejected::<A>(
                    "a shell opens in a pod or a workload's pod",
                ));
            }
            Subject::Pod => match &self.fetch {
                Fetch::Loading => return Ok(Plan::Wait),
                Fetch::Failed(e) => {
                    return Err(ActionError::rejected::<A>(format!(
                        "the pod could not be fetched: {e}"
                    )));
                }
                Fetch::Loaded { .. } => {
                    if let Some(why) = self.pod_finished() {
                        return Err(ActionError::rejected::<A>(why));
                    }
                    self.shell_pod_named::<A>(pod)?
                }
            },
            Subject::Workload(_) if !listed => return Ok(Plan::Wait),
            Subject::Workload(kind) => match &self.pods {
                Pods::Listed(pods) => shell_pod_in::<A>(pods, pod)?,
                Pods::Failed(e) => {
                    return Err(ActionError::rejected::<A>(self.list_failed(kind, e)));
                }
                Pods::NotListed => return Ok(Plan::Wait),
            },
        };
        let Some(target) = target else {
            return Err(ActionError::rejected::<A>(self.no_shell_pod()));
        };
        let container = check_container::<A>(&target, container)?;
        Ok(Plan::Open(ShellRequest {
            cluster: self.object.cluster.clone(),
            namespace: self.object.namespace.clone().unwrap_or_default(),
            pod: target.pod,
            container: Some(container),
            command: ShellCommand::default(),
            uid: None,
            on: None,
        }))
    }

    /// Whether the object shown was deleted.
    pub(in crate::ui) fn is_gone(&self) -> bool {
        self.gone
    }

    /// Whether the node shown is cordoned, once fetched; `Err` says why it is not known.
    pub(in crate::ui) fn node_cordoned(&self) -> Result<bool, String> {
        match &self.fetch {
            Fetch::Loading => Err(format!("{} is still loading", self.object.name)),
            Fetch::Failed(e) => Err(format!("the node could not be fetched: {e}")),
            Fetch::Loaded { detail, .. } => Ok(detail
                .object
                .pointer("/spec/unschedulable")
                .and_then(Value::as_bool)
                .unwrap_or(false)),
        }
    }

    /// How the autoscaler shown is paused, once fetched (`None`: its kind has no pause); `Err`
    /// says why it is not known.
    pub(in crate::ui) fn hold_state(&self) -> Result<Option<HoldState>, String> {
        match &self.fetch {
            Fetch::Loading => Err(format!("{} is still loading", self.object.name)),
            Fetch::Failed(e) => Err(format!("it could not be fetched: {e}")),
            Fetch::Loaded { detail, .. } => {
                Ok(autoscaler_hold::state(&self.object.kind, &detail.object))
            }
        }
    }

    /// What the autoscaler shown scales, as last fetched: nothing known until then.
    pub(in crate::ui) fn scaled_workload(&self) -> ScaledWorkload {
        match &self.fetch {
            Fetch::Loaded { detail, .. } => {
                autoscaler_hold::workload(&self.object.kind, &detail.object)
            }
            _ => ScaledWorkload::default(),
        }
    }

    /// How the node shown is protected from Karpenter disruption, once fetched; `Err` says why it
    /// is not known, or that the object shown is not a node.
    pub(in crate::ui) fn node_protection(&self) -> Result<Protection, String> {
        if self.object.kind.as_str() != "nodes" {
            return Err(format!("{} is not a node", self.object.name));
        }
        match &self.fetch {
            Fetch::Loading => Err(format!("{} is still loading", self.object.name)),
            Fetch::Failed(e) => Err(format!("the node could not be fetched: {e}")),
            Fetch::Loaded { detail, .. } => Ok(karpenter_protect::state(&detail.object)),
        }
    }

    /// Whether the CronJob shown is suspended, once fetched (`None`: its `spec.suspend` can't be
    /// read); `Err` says why it is not known, or that the object shown is not a CronJob.
    pub(in crate::ui) fn cron_job_suspended(&self) -> Result<Option<bool>, String> {
        if !cronjob_suspend::is_cron_jobs(&self.object.kind) {
            return Err(format!("{} is not a CronJob", self.object.name));
        }
        match &self.fetch {
            Fetch::Loading => Err(format!("{} is still loading", self.object.name)),
            Fetch::Failed(e) => Err(format!("the CronJob could not be fetched: {e}")),
            Fetch::Loaded { detail, .. } => Ok(cronjob_suspend::suspended(&detail.object)),
        }
    }

    /// The replica count of the workload shown at `paths`, once fetched: what the scale dialog
    /// starts from.
    pub(in crate::ui) fn replicas(&self, paths: &ScalePaths) -> Option<u32> {
        match &self.fetch {
            Fetch::Loaded { detail, .. } => paths.replicas(&detail.object),
            _ => None,
        }
    }

    /// Fetches the object once more after the fetch running now, if one is: what that one
    /// returns may predate something that happened while it ran.
    pub(in crate::ui) fn fetch_again_after_running(&mut self) {
        if self.fetching {
            self.refetch = true;
        }
    }

    /// The fetched object, if its fetch began after `at`: a copy at least that recent.
    pub(in crate::ui) fn fetched_since(&self, at: jiff::Timestamp) -> Option<&Value> {
        match &self.fetch {
            Fetch::Loaded { detail, .. } if self.fetched_at.is_some_and(|f| f > at) => {
                Some(&detail.object)
            }
            _ => None,
        }
    }

    /// The containers Logs can pick from: the fetched pod's, none while RBAC forbids its logs.
    pub(in crate::ui) fn log_containers(&self) -> &[super::super::object::PodContainer] {
        if self.access.forbidden(Gated::Logs).is_some() {
            return &[];
        }
        self.fetched_containers()
    }

    /// The containers of a workload's pod template its Logs can pick one of; none while RBAC
    /// forbids its logs, or before the fetch.
    pub(in crate::ui) fn workload_log_containers(&self) -> &[super::super::object::PodContainer] {
        if self.access.forbidden(Gated::Logs).is_some() {
            return &[];
        }
        match &self.fetch {
            Fetch::Loaded { overview, .. } => &overview.template_containers,
            _ => &[],
        }
    }

    /// The containers [`OpenContainerLogs`] can name: the pod's, or the workload's template's.
    pub(in crate::ui) fn container_log_choices(&self) -> &[super::super::object::PodContainer] {
        match self.subject {
            Subject::Workload(_) => self.workload_log_containers(),
            _ => self.log_containers(),
        }
    }

    /// The fetched pod's containers; empty for other kinds or before the fetch.
    fn fetched_containers(&self) -> &[super::super::object::PodContainer] {
        match &self.fetch {
            Fetch::Loaded { overview, .. } => &overview.containers,
            _ => &[],
        }
    }

    /// The log tab [`OpenLogs`], [`OpenPreviousLogs`] and [`OpenContainerLogs`] open: for a
    /// pod, the named container (or the default one), and its previous instance only if it ran
    /// before (waiting for the pod to load when no container is named); for a workload, every
    /// container of its pods, merged (UP-45), or the named one of each.
    pub(in crate::ui) fn log_plan<A: Action>(
        &self,
        container: Option<&str>,
        previous: bool,
    ) -> Result<Plan<LogRequest>, ActionError> {
        if self.subject != Subject::Other
            && let Some(why) = self.access.forbidden(Gated::Logs)
        {
            return Err(ActionError::rejected::<A>(why));
        }
        let cluster = self.object.cluster.clone();
        let namespace = self.object.namespace.clone().unwrap_or_default();
        // Logs go by name, which a replacement pod or workload may already have.
        if self.gone && self.subject != Subject::Other {
            return Err(ActionError::rejected::<A>(format!(
                "{} was deleted",
                self.object.name
            )));
        }
        match self.subject {
            Subject::Workload(kind) => {
                if previous {
                    return Err(ActionError::rejected::<A>(format!(
                        "a {}'s logs merge its pods; open one pod for its previous instance",
                        kind.name()
                    )));
                }
                // One container of every pod, named in the pod template.
                let container = match container {
                    None => None,
                    Some(name) => {
                        if !matches!(self.fetch, Fetch::Loaded { .. }) {
                            return Err(ActionError::rejected::<A>(
                                "the containers are not known yet (still loading)",
                            ));
                        }
                        if !self
                            .workload_log_containers()
                            .iter()
                            .any(|c| c.name == name)
                        {
                            return Err(ActionError::rejected::<A>(format!(
                                "the {}'s pods have no container {name}",
                                kind.name()
                            )));
                        }
                        Some(name.to_owned())
                    }
                };
                return Ok(Plan::Open(LogRequest {
                    cluster,
                    subject: LogSubject::Workload(WorkloadTarget {
                        namespace,
                        pods: PodSet::Workload {
                            kind,
                            name: self.object.name.clone(),
                        },
                        container,
                    }),
                    previous: false,
                }));
            }
            Subject::Other => {
                return Err(ActionError::rejected::<A>(
                    "only pods and workloads have logs",
                ));
            }
            Subject::Pod => {}
        }
        match &self.fetch {
            Fetch::Loading if container.is_none() => return Ok(Plan::Wait),
            Fetch::Loading => {
                return Err(ActionError::rejected::<A>(
                    "the containers are not known yet (still loading)",
                ));
            }
            Fetch::Failed(e) => {
                return Err(ActionError::rejected::<A>(format!(
                    "the pod could not be fetched: {e}"
                )));
            }
            Fetch::Loaded { .. } => {}
        }
        let containers = self.log_containers();
        let found = match container {
            Some(name) => containers.iter().find(|c| c.name == name),
            None => containers.iter().find(|c| c.default),
        };
        let Some(found) = found else {
            return Err(ActionError::rejected::<A>(match container {
                Some(name) => format!("the pod has no container {name}"),
                None => "the pod has no app container".to_owned(),
            }));
        };
        if previous && !found.has_previous {
            return Err(ActionError::rejected::<A>(format!(
                "container {} has not restarted, so it has no previous logs",
                found.name
            )));
        }
        Ok(Plan::Open(LogRequest {
            cluster,
            subject: LogSubject::Pod(LogTarget {
                namespace,
                pod: self.object.name.clone(),
                container: Some(found.name.clone()),
            }),
            previous,
        }))
    }

    pub(super) fn register_actions<E: InteractiveElement>(element: E, cx: &Context<Self>) -> E {
        Self::bind_actions(OnView::new(element, cx)).into_element()
    }

    pub(super) fn show_tab(&mut self, tab: DetailTab, cx: &mut Context<Self>) {
        if self.tab != tab {
            self.tab = tab;
            cx.notify();
        }
    }

    /// [`ToggleManagedFields`] needs a fetched object that has managedFields.
    pub(in crate::ui) fn has_managed_fields(&self) -> bool {
        matches!(&self.fetch, Fetch::Loaded { detail, .. } if detail.managed_fields.is_some())
    }

    /// [`ToggleSecretValue`] applies to Secrets only.
    pub(in crate::ui) fn is_secret(&self) -> bool {
        self.is_secret
    }

    /// [`ToggleSecretValue`] takes a key of the fetched Secret's data.
    pub(in crate::ui) fn check_secret_key(
        &self,
        action: &ToggleSecretValue,
    ) -> Result<(), ActionError> {
        let known = match &self.fetch {
            Fetch::Loaded { overview, .. } => overview
                .secret
                .as_ref()
                .is_some_and(|s| s.entries.iter().any(|e| e.key == action.key)),
            _ => false,
        };
        if known {
            Ok(())
        } else {
            Err(ActionError::rejected::<ToggleSecretValue>(format!(
                "the Secret has no key {}",
                action.key
            )))
        }
    }

    fn toggle_secret_value(
        &mut self,
        action: &ToggleSecretValue,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.is_secret || self.check_secret_key(action).is_err() {
            return;
        }
        if !self.revealed.remove(&action.key) {
            self.revealed.insert(action.key.clone());
        }
        cx.notify();
    }
}

fn shell_pod_of(pods: &[WorkloadPod]) -> Option<ShellPod> {
    shell_pod_from(WorkloadPod::first_ready(pods)?)
}

/// The pod of `pods` named `name`, which must be ready, or the first ready one without a name.
fn shell_pod_in<A: Action>(
    pods: &[WorkloadPod],
    name: Option<&str>,
) -> Result<Option<ShellPod>, ActionError> {
    let Some(name) = name else {
        return Ok(shell_pod_of(pods));
    };
    match pods.iter().find(|p| p.name == name) {
        None => Err(ActionError::rejected::<A>(format!("pod {name} is gone"))),
        Some(p) if !p.ready => Err(ActionError::rejected::<A>(format!(
            "pod {name} is not ready"
        ))),
        Some(p) => Ok(shell_pod_from(p)),
    }
}

fn shell_pod_from(pod: &WorkloadPod) -> Option<ShellPod> {
    Some(ShellPod {
        pod: pod.name.clone(),
        uid: pod.uid.clone(),
        containers: pod.containers.clone(),
        default: pod.default_container.clone()?,
        not_running: Vec::new(),
    })
}

/// The container a shell opens in: `container` if `target` has it, else its default one.
fn check_container<A: Action>(
    target: &ShellPod,
    container: Option<&str>,
) -> Result<String, ActionError> {
    match container {
        Some(name) if !target.containers.iter().any(|c| c == name) => Err(
            ActionError::rejected::<A>(format!("pod {} has no app container {name}", target.pod)),
        ),
        // The picker lists it disabled; the key (or the palette) says why, the same way.
        Some(name) if target.not_running.iter().any(|c| c == name) => Err(not_running::<A>(name)),
        Some(name) => Ok(name.to_owned()),
        None if target.not_running.contains(&target.default) => {
            Err(not_running::<A>(&target.default))
        }
        None => Ok(target.default.clone()),
    }
}

fn not_running<A: Action>(container: &str) -> ActionError {
    ActionError::rejected::<A>(format!("container {container} is not running"))
}

/// An action's name, as the menu and the palette say it.
fn action_name(action: &Pending) -> &'static str {
    match action {
        Pending::Logs { previous: false } => "Logs",
        Pending::Logs { previous: true } => "Previous Logs",
        Pending::Shell { .. } => "Shell",
    }
}

#[cfg(test)]
mod tests {
    use crate::ui::registry::{Scope, tests::assert_binds_scope};

    #[test]
    fn every_detail_action_is_bound() {
        assert_binds_scope(Scope::Detail, super::DetailView::bind_actions);
    }

    #[test]
    fn a_refusal_is_a_sentence_naming_what_was_refused() {
        use super::{Opening, refused};
        assert_eq!(
            refused(Opening::Shell, "no pod of Deployment notready is ready"),
            "Can't open a shell: no pod of Deployment notready is ready."
        );
        assert_eq!(
            refused(Opening::Logs, "the server said no."),
            "Can't open the logs: the server said no."
        );
        assert_eq!(
            refused(Opening::Shell, "the pods could not be listed: a very long…"),
            "Can't open a shell: the pods could not be listed: a very long…"
        );
        assert_eq!(
            refused(Opening::PreviousLogs, "container app has not restarted "),
            "Can't open the previous logs: container app has not restarted."
        );
    }
}

#[cfg(test)]
#[path = "detail_tests.rs"]
mod view_tests;
