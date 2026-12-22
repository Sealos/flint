//! The workspace's port-forward actions: Forward Port on the selected pod or service, the panel,
//! and its Start, Stop and Open in Browser. Each refuses, saying why, under the same checks as a
//! shell; the core's gate decides again ([`flint_core::port_forward`]).
//!
//! A move that ends running forwards (a switch, leaving a set, no longer keeping a cluster
//! watched) asks first, naming them ([`Workspace::asks_before_ending_forwards`]). Confirming
//! goes through the move's whole path again, its checks included: it goes ahead without asking
//! only while it ends no forward the question did not name.

use std::cell::Cell;
use std::collections::BTreeSet;
use std::rc::Rc;

use flint_core::ClusterId;
use flint_core::handle::{AdmittedMember, SlotBinding};
use flint_core::keep_watching::{KeepWatchView, KeepWatching};
use gpui_kit::*;

use super::super::clusters::ClustersModel;
use super::super::confirm;
use super::super::dock::{DockTab, TabKey};
use super::super::dock_model::{self, TabCluster};
use super::super::port_forward_view::{self, FormBinding, FormTarget, PortForwardsView};
use super::super::registry::{
    ClearEndedForwards, CopyForwardAddress, CopyForwardUrl, ForwardPort, OpenForwardedPort,
    RestartPortForward, ShowPortForwards, StartPortForward, StopAllPortForwards, StopPortForward,
};
use super::Workspace;

/// A move that may end running port forwards, described as the core decides it
/// (`sync_forwards` in flint-core): a forward ends when its cluster is disconnected or stops
/// being kept watching, and one on a cluster not kept watching ends when the selected cluster
/// changes or the running set it was in leaves it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(in crate::ui) struct ForwardMove {
    /// What the question and an ended row call it, lowercase: `switching to "prod"`.
    pub doing: String,
    /// The cluster selected after it.
    pub active: Option<String>,
    /// The running set's members after it, when it changes them: none when it closes the set.
    pub members: Option<Vec<String>>,
    /// A cluster whose forwards all end, kept watching or not.
    pub ends: Option<String>,
}

/// The question before a [`ForwardMove`] ends forwards: its title, OK button and description id.
pub(in crate::ui) struct ForwardQuestion {
    pub title: &'static str,
    pub ok: &'static str,
    pub id: &'static str,
    /// Keep Watching would have the forwards survive the move, which the question then says.
    pub kept_by_watching: bool,
}

impl ForwardQuestion {
    /// The question before `doing` ends the forwards in `groups`.
    fn dialog(&self, doing: &str, groups: &Groups, model: &ClustersModel) -> confirm::DialogText {
        let doing = capitalized(doing);
        let mut dialog =
            port_forward_view::ending_dialog(self.title, &doing, self.ok, self.id, groups);
        let watched = |cluster: &str| model.keep_watching(cluster).cloned();
        if self.kept_by_watching
            && let Some(hint) = keep_hint(groups, watched)
        {
            dialog.text = format!("{} {hint}", dialog.text);
        }
        dialog
    }
}

/// How to keep the forwards in `groups` across a move that Keep Watching has them survive, by
/// what each cluster's own is waiting for. `None` when one of them could not be kept that way.
fn keep_hint(groups: &Groups, watched: impl Fn(&str) -> Option<KeepWatchView>) -> Option<String> {
    let mut steps: Vec<String> = Vec::new();
    for (cluster, _) in groups {
        let view = watched(cluster)?;
        let on = view.session.unwrap_or(view.saved);
        let step = match view.status {
            KeepWatching::Off if !on && view.refusal.is_none() => {
                format!("turn on Keep Watching for {cluster:?}")
            }
            KeepWatching::SignInNeeded => {
                format!("sign in to {cluster:?}, which Keep Watching waits for")
            }
            KeepWatching::NeedsConfirming => {
                format!("confirm Keep Watching for {cluster:?} again")
            }
            KeepWatching::Off | KeepWatching::Watching | KeepWatching::Paused => return None,
        };
        if !steps.contains(&step) {
            steps.push(step);
        }
    }
    (!steps.is_empty()).then(|| {
        format!(
            "To keep them running, cancel and first {}.",
            steps.join(" and ")
        )
    })
}

/// The question before a switch of cluster.
pub(in crate::ui) const SWITCH_QUESTION: ForwardQuestion = ForwardQuestion {
    title: "Switch cluster?",
    ok: "Switch",
    id: "switch-cluster-description",
    kept_by_watching: true,
};

/// The question before no longer keeping a cluster watched.
pub(in crate::ui) const STOP_WATCHING_QUESTION: ForwardQuestion = ForwardQuestion {
    title: "Stop watching?",
    ok: "Stop Watching",
    id: "stop-watching-description",
    kept_by_watching: false,
};

/// The question before turning a cluster's background sign-in off.
pub(in crate::ui) const SIGN_IN_OFF_QUESTION: ForwardQuestion = ForwardQuestion {
    title: "Turn off background sign-in?",
    ok: "Turn Off",
    id: "sign-in-off-description",
    kept_by_watching: false,
};

/// The question before leaving a cluster set.
pub(in crate::ui) const LEAVE_SET_QUESTION: ForwardQuestion = ForwardQuestion {
    title: "Leave the cluster set?",
    ok: "Leave Set",
    id: "leave-set-forwards-description",
    kept_by_watching: true,
};

/// Why a move that would end forwards did nothing: another question is open, which this one
/// does not wait behind.
pub(in crate::ui) const ANOTHER_QUESTION_OPEN: &str =
    "Nothing changed: answer the open question first, then try again.";

/// How long a move that went ahead has to end its forwards. The core ends them as it handles the
/// move; one still running after this was not ended by it, whether the move was refused, called
/// off or did not need to.
pub(in crate::ui) const MOVE_TAKES: std::time::Duration = std::time::Duration::from_secs(5);

/// Why an alert click did nothing: the window whose forwards it might end could not be asked.
const WINDOW_UNREACHABLE: &str =
    "The alert was not opened: Flint could not ask first about the port forwards it would end.";

/// Why an alert click did nothing: no window holds a workspace to show the alert and ask
/// first, as when a notification is clicked while Flint runs with no window and none opened.
pub(in crate::ui) const NO_WINDOW: &str = "The alert was not opened: no Flint window was open to \
     show it and ask first about the port forwards it would end.";

/// Why background sign-in was turned off without asking: another question was open, which
/// this one does not wait behind, and turning it off is the safe direction.
pub(in crate::ui) const SIGN_IN_OFF_BEHIND_QUESTION: &str =
    "another question was open, so Flint could not ask first";

/// Why background sign-in was turned off without an answer: its question closed some other way
/// than Cancel or Turn Off.
pub(in crate::ui) const SIGN_IN_OFF_UNANSWERED: &str = "its question closed without an answer";

/// What a background sign-in turned off with no answer to its question says, naming the
/// forwards in `groups` it ended.
pub(in crate::ui) fn sign_in_off_notice(cluster: &str, why: &str, groups: &Groups) -> String {
    let off = format!("Background sign-in for {cluster:?} was turned off: {why}.");
    let described = port_forward_view::describe_forwards(groups);
    match port_forward_view::count_forwards(groups) {
        0 => off,
        1 => format!("{off} It stopped 1 running port forward, {described}."),
        n => format!("{off} It stopped {n} running port forwards, {described}."),
    }
}

/// A background sign-in turned off while its forwards question is open (#1099): turned off
/// anyway unless that question is cancelled or confirmed. Dropped unsettled (the dialog closed
/// some other way, as with its window), or still unsettled at quit, it turns the sign-in off.
/// The consent saved with the cluster's entry (#1016) is then removed too: by the core once it
/// handles the Off, or, at quit, which waits for neither the core nor any task, before the quit
/// hook returns.
struct PendingSignInOff {
    state: Rc<OffState>,
    workspace: WeakEntity<Workspace>,
    app: AsyncApp,
    /// Kept until the sign-in is off: a dropped token's task holds it until it runs.
    on_quit: Option<Subscription>,
}

/// What a [`PendingSignInOff`] and its quit hook share.
struct OffState {
    cluster: String,
    settled: Cell<bool>,
    model: WeakEntity<ClustersModel>,
}

impl OffState {
    /// Settles it: whether it was not settled yet.
    fn take(&self) -> bool {
        !self.settled.replace(true)
    }

    /// Turns the sign-in off through the model, with no workspace to say so in.
    fn revoke(&self, cx: &mut App) {
        if let Some(model) = self.model.upgrade() {
            let cluster = ClusterId::from(self.cluster.as_str());
            model.update(cx, |m, _| m.revoke_background_sign_in(cluster));
        }
    }

    /// The quit hook: turns the sign-in off, its saved consent removed before this returns.
    fn revoke_at_quit(&self, cx: &mut App) {
        if self.take()
            && let Some(model) = self.model.upgrade()
        {
            model.update(cx, |m, _| {
                m.revoke_background_sign_in_at_quit(&self.cluster)
            });
        }
    }
}

impl PendingSignInOff {
    fn new(cluster: &str, model: WeakEntity<ClustersModel>, cx: &mut Context<Workspace>) -> Self {
        let state = Rc::new(OffState {
            cluster: cluster.to_owned(),
            settled: Cell::new(false),
            model,
        });
        let at_quit = state.clone();
        // No task runs after a quit, and the core's queue is not waited for: the sign-in is
        // turned off, and its saved consent removed, on the way out.
        let on_quit = App::on_app_quit(cx, move |cx| {
            at_quit.revoke_at_quit(cx);
            async {}
        });
        Self {
            state,
            workspace: cx.weak_entity(),
            app: cx.to_async(),
            on_quit: Some(on_quit),
        }
    }

    /// Answered: Cancel keeps the sign-in on, and Turn Off goes through the toggle again.
    fn settle(&self) {
        self.state.settled.set(true);
    }
}

impl Drop for PendingSignInOff {
    fn drop(&mut self) {
        if self.state.settled.get() {
            return;
        }
        let (state, workspace) = (self.state.clone(), self.workspace.clone());
        let (app, on_quit) = (self.app.clone(), self.on_quit.take());
        // Dropped inside an update (the dialog's or its window's): turned off right after it.
        // A quit before then still has its hook, which turns it off first.
        self.app
            .foreground_executor()
            .spawn(async move {
                let _on_quit = on_quit;
                if !state.take() {
                    return;
                }
                app.update(|cx| match workspace.upgrade() {
                    Some(ws) => ws.update(cx, |ws, cx| {
                        ws.sign_in_off_unasked(&state.cluster, SIGN_IN_OFF_UNANSWERED, cx);
                    }),
                    None => state.revoke(cx),
                });
            })
            .detach();
    }
}

/// What the person confirmed on the way to a move: the forwards a question named, and whether
/// an unsaved set's Discard was answered before it. Going through the move again with it asks
/// nothing about those, and again about any forward it did not name.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(in crate::ui) struct Confirmed {
    /// The running forwards the confirmed question named, by row.
    forwards: BTreeSet<u64>,
    /// Leaving the unsaved set was confirmed before the question.
    pub(in crate::ui) leave_set: bool,
}

impl Confirmed {
    /// Nothing confirmed yet: a move asks about every forward it ends.
    pub(in crate::ui) fn none() -> Self {
        Self::default()
    }

    /// This, with leaving the unsaved set answered too if `leave_set`.
    pub(in crate::ui) fn leaving_set(&self, leave_set: bool) -> Self {
        Self {
            leave_set: self.leave_set || leave_set,
            ..self.clone()
        }
    }

    /// The running forwards the question named, by row.
    pub(in crate::ui) fn forwards(&self) -> &BTreeSet<u64> {
        &self.forwards
    }

    /// Whether every forward in `ends` was named.
    fn covers(&self, ends: &Ends) -> bool {
        ends.iter()
            .flat_map(|(_, rows)| rows)
            .all(|(id, _)| self.forwards.contains(id))
    }
}

/// The running forwards a move ends, by cluster: each row's id and line.
type Ends = Vec<(String, Vec<(u64, String)>)>;

/// Running forwards by cluster, as a question names them.
pub(in crate::ui) type Groups = Vec<(String, Vec<String>)>;

/// The lines of `ends`, as a question names them.
fn lines(ends: &Ends) -> Groups {
    ends.iter()
        .map(|(cluster, rows)| {
            let lines = rows.iter().map(|(_, line)| line.clone()).collect();
            (cluster.clone(), lines)
        })
        .collect()
}

/// `doing` with a capital first letter, to start the question's sentence.
fn capitalized(doing: &str) -> String {
    let mut chars = doing.chars();
    chars.next().map_or_else(String::new, |first| {
        first.to_uppercase().chain(chars).collect()
    })
}

/// What an alert click may do about the forwards its switch would end.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(in crate::ui) enum AlertSwitch {
    /// Nothing would end: the click goes ahead.
    Go,
    /// A question is open; confirming it runs the click.
    Asked,
    /// Nothing happens, for this reason.
    Refused(String),
}

/// Before an alert click selects `context` (#1086): asks in each window whose port forwards
/// that would end, naming them, and runs `then` once confirmed. Enter cancels. Must run outside
/// any window's update (a click or the palette holds its window: defer to get here). Fails
/// closed: no window to ask in (#1099), a window that cannot be reached, or one with another
/// question open, refuses the click.
pub(in crate::ui) fn alert_switch(
    context: &str,
    cx: &mut App,
    then: Rc<dyn Fn(&mut App)>,
) -> AlertSwitch {
    let mut asked = false;
    // Whether a window holds a workspace: with none, nothing could show the alert or ask.
    let mut reached = false;
    for handle in cx.windows() {
        let then = then.clone();
        let answer = handle.update(cx, |_, window, cx| {
            let workspace = super::super::closing::workspace(window, cx)?;
            Some(workspace.update(cx, |ws, cx| {
                ws.ask_before_alert_switch(context, &Confirmed::none(), window, cx, then)
            }))
        });
        match answer {
            Ok(None) => {}
            Ok(Some(Ok(true))) => (reached, asked) = (true, true),
            Ok(Some(Ok(false))) => reached = true,
            Ok(Some(Err(why))) => return AlertSwitch::Refused(why),
            Err(_) => return AlertSwitch::Refused(WINDOW_UNREACHABLE.to_owned()),
        }
    }
    if !reached {
        AlertSwitch::Refused(NO_WINDOW.to_owned())
    } else if asked {
        AlertSwitch::Asked
    } else {
        AlertSwitch::Go
    }
}

/// An alert's switch going ahead after [`alert_switch`]: the rows it ends say so once the core
/// stops them. Outside any window's update, as [`alert_switch`].
pub(in crate::ui) fn expect_alert_switch(context: &str, cx: &mut App) {
    each_workspace(cx, |ws, cx| {
        let mv = ws.alert_move(context);
        ws.expect_forward_ends(&mv, cx);
    });
}

/// The core refused an alert's switch to `context`: it ends nothing after all.
pub(in crate::ui) fn withdraw_alert_switch(context: &str, cx: &mut App) {
    each_workspace(cx, |ws, cx| {
        let doing = ws.alert_move(context).doing;
        ws.withdraw_forward_ends(&doing, cx);
    });
}

/// Runs `f` on the workspace of each window that has one.
fn each_workspace(cx: &mut App, f: impl Fn(&mut Workspace, &mut Context<Workspace>)) {
    for handle in cx.windows() {
        let _ = handle.update(cx, |_, window, cx| {
            if let Some(workspace) = super::super::closing::workspace(window, cx) {
                workspace.update(cx, |ws, cx| f(ws, cx));
            }
        });
    }
}

impl Workspace {
    /// Selecting `target`, leaving the open set too if `leaves_set`.
    pub(in crate::ui) fn switch_move(&self, target: &str, leaves_set: bool) -> ForwardMove {
        ForwardMove {
            doing: format!("switching to {target:?}"),
            active: Some(target.to_owned()),
            members: leaves_set.then(Vec::new),
            ends: None,
        }
    }

    /// An alert click on `context`: it selects it, and opening the alert then leaves an open
    /// set, as a problem's click does ([`Workspace::open_alert_object`] asks no other question).
    fn alert_move(&self, context: &str) -> ForwardMove {
        self.switch_move(context, self.sets.is_open())
    }

    /// Leaving the open set for the selected cluster's own view.
    pub(in crate::ui) fn leave_set_move(&self) -> ForwardMove {
        ForwardMove {
            doing: "leaving the cluster set".to_owned(),
            active: self.cluster.clone(),
            members: Some(Vec::new()),
            ends: None,
        }
    }

    /// Opening a set whose admitted members are `contexts`, in place of the one open, if any.
    pub(in crate::ui) fn open_set_move(&self, contexts: Vec<String>) -> ForwardMove {
        ForwardMove {
            doing: "opening another cluster set".to_owned(),
            active: self.cluster.clone(),
            members: Some(contexts),
            ends: None,
        }
    }

    /// Disconnecting `cluster`, which also deselects it when selected.
    pub(in crate::ui) fn disconnect_move(&self, cluster: &str) -> ForwardMove {
        ForwardMove {
            doing: format!("disconnecting {cluster:?}"),
            active: self.cluster.clone().filter(|active| active != cluster),
            members: None,
            ends: Some(cluster.to_owned()),
        }
    }

    /// No longer keeping `cluster` watched: a forward that lived while it was kept ends with it,
    /// selected or not.
    pub(in crate::ui) fn stop_watching_move(&self, cluster: &str) -> ForwardMove {
        ForwardMove {
            doing: format!("no longer keeping {cluster:?} watched"),
            active: self.cluster.clone(),
            members: None,
            ends: Some(cluster.to_owned()),
        }
    }

    /// Turning `cluster`'s background sign-in off: a cluster kept watching only through it no
    /// longer is, and every forward kept with it ends, selected or not.
    pub(in crate::ui) fn sign_in_off_move(&self, cluster: &str) -> ForwardMove {
        ForwardMove {
            doing: format!("turning off background sign-in for {cluster:?}"),
            active: self.cluster.clone(),
            members: None,
            ends: Some(cluster.to_owned()),
        }
    }

    /// The background sign-in toggle turned off for `cluster` (#1099). The core ends every
    /// forward on it at once, a choice for the session keeping it watched or not (`end_kept_grant`
    /// in flint-core's `CoreHandle::send`), so this asks first, naming them. Only Cancel (or
    /// Enter, which cancels) keeps the sign-in on. When it cannot ask (another question is open),
    /// or the question ends any other way (its window closes, it is closed from code, Flint
    /// quits), the sign-in is turned off anyway and a notice names the forwards that ended:
    /// turning it off is the safe direction. Confirming goes through here again. Turning it off
    /// never lets a sign-in command run.
    pub(in crate::ui) fn turn_off_background_sign_in(
        &mut self,
        cluster: &str,
        confirmed: &Confirmed,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let mv = self.sign_in_off_move(cluster);
        let Some((groups, named)) = self.unconfirmed_ends(&mv, confirmed, cx) else {
            self.sign_in_off_now(cluster, cx);
            return;
        };
        if confirm::any_open(window, cx) {
            self.sign_in_off_unasked(cluster, SIGN_IN_OFF_BEHIND_QUESTION, cx);
            return;
        }
        let dialog = SIGN_IN_OFF_QUESTION.dialog(&mv.doing, &groups, self.model.read(cx));
        let model = self.model.downgrade();
        let pending = Rc::new(PendingSignInOff::new(cluster, model, cx));
        let kept = pending.clone();
        let view = cx.weak_entity();
        let cluster = cluster.to_owned();
        let marks = self.forward_marks(named.forwards(), cx);
        confirm::open_cancellable(
            window,
            cx,
            dialog,
            marks,
            move |window, cx| {
                let (pending, named, cluster) = (pending.clone(), named.clone(), cluster.clone());
                // Dropped unrun (its window gone), `pending` turns the sign-in off.
                let _ = view.update(cx, |_, cx| {
                    cx.defer_in(window, move |ws, window, cx| {
                        pending.settle();
                        ws.turn_off_background_sign_in(&cluster, &named, window, cx);
                    });
                });
            },
            move || kept.settle(),
        );
    }

    /// Turns `cluster`'s background sign-in off now: the rows of the forwards it ends say so.
    fn sign_in_off_now(&mut self, cluster: &str, cx: &mut Context<Self>) {
        let mv = self.sign_in_off_move(cluster);
        self.expect_forward_ends(&mv, cx);
        let cluster = ClusterId::from(cluster);
        self.model
            .update(cx, |m, _| m.revoke_background_sign_in(cluster));
    }

    /// Turns `cluster`'s background sign-in off with no answer to its question, for `why`, and
    /// says so, naming the forwards that ended.
    fn sign_in_off_unasked(&mut self, cluster: &str, why: &str, cx: &mut Context<Self>) {
        let mv = self.sign_in_off_move(cluster);
        let groups = lines(&self.forward_ends(&mv, cx));
        self.sign_in_off_now(cluster, cx);
        self.refuse(sign_in_off_notice(cluster, why, &groups), cx);
    }

    /// Whether `mv` ends the forwards on `cluster`.
    fn move_ends(&self, mv: &ForwardMove, cluster: &str, cx: &App) -> bool {
        if mv.ends.as_deref() == Some(cluster) {
            return true;
        }
        let kept = self
            .model
            .read(cx)
            .keep_watching(cluster)
            .is_some_and(|view| view.status == KeepWatching::Watching);
        if kept {
            return false;
        }
        // The core ends every forward of a cluster not kept watching when the selection
        // changes, a first selection too, also those on other members of an open set.
        let switched = self.cluster != mv.active;
        let left_set = mv.members.as_ref().is_some_and(|members| {
            self.sets.has_member(Some(cluster))
                && !members.iter().any(|m| m == cluster)
                && mv.active.as_deref() != Some(cluster)
        });
        switched || left_set
    }

    /// The running forwards `mv` would end, by cluster, with their rows.
    fn forward_ends(&self, mv: &ForwardMove, cx: &App) -> Ends {
        let Some(view) = self.forwards(cx) else {
            return Ends::new();
        };
        let groups = view.read(cx).running_groups().into_iter();
        groups
            .map(|(cluster, rows)| (cluster.context, rows))
            .filter(|(cluster, _)| self.move_ends(mv, cluster, cx))
            .collect()
    }

    /// The forwards `mv` would end, all of them as the question names them, with what
    /// confirming that question confirms; `None` when it ends none that `confirmed` did not
    /// name.
    pub(in crate::ui) fn unconfirmed_ends(
        &self,
        mv: &ForwardMove,
        confirmed: &Confirmed,
        cx: &App,
    ) -> Option<(Groups, Confirmed)> {
        let ends = self.forward_ends(mv, cx);
        if confirmed.covers(&ends) {
            return None;
        }
        let named = Confirmed {
            forwards: ends
                .iter()
                .flat_map(|(_, rows)| rows.iter().map(|(id, _)| *id))
                .collect(),
            leave_set: confirmed.leave_set || self.sets.leave_confirmed(),
        };
        Some((lines(&ends), named))
    }

    /// `mv` goes ahead now: the rows it ends say so once the core stops them. Rows it does not
    /// end keep what an earlier move said. Withdrawn after [`MOVE_TAKES`], whatever came of it.
    pub(in crate::ui) fn expect_forward_ends(&self, mv: &ForwardMove, cx: &mut App) {
        let ends = self.forward_ends(mv, cx);
        if let Some(view) = self.forwards(cx) {
            let id = view.update(cx, |view, cx| {
                cx.notify();
                view.expect_end(&mv.doing, |context| {
                    ends.iter().any(|(ended, _)| ended == context)
                })
            });
            let over = cx.background_executor().timer(MOVE_TAKES);
            let view = view.downgrade();
            cx.spawn(async move |cx| {
                over.await;
                let _ = view.update(cx, |view, _| view.move_over(id));
            })
            .detach();
        }
    }

    /// The move `doing` was refused: its rows no longer expect it.
    pub(in crate::ui) fn withdraw_forward_ends(&self, doing: &str, cx: &mut App) {
        if let Some(view) = self.forwards(cx) {
            view.update(cx, |view, _| view.withdraw_end(doing));
        }
    }

    /// Runs `f` with an unsaved set's Discard taken as answered when `confirmed` says it was,
    /// so going through a move again after its forwards question does not ask that again.
    pub(in crate::ui) fn with_confirmed<R>(
        &mut self,
        confirmed: &Confirmed,
        f: impl FnOnce(&mut Self) -> R,
    ) -> R {
        let before = self.sets.leave_confirmed();
        if confirmed.leave_set {
            self.sets.set_leave_confirmed(true);
        }
        let result = f(self);
        self.sets.set_leave_confirmed(before);
        result
    }

    /// Asks before `mv` ends running port forwards that `confirmed` did not name, naming each
    /// by cluster; Enter cancels. Returns whether the caller must stop: it asked, or another
    /// question is open, which refuses the move with a notice. Otherwise the caller goes ahead,
    /// calling [`Self::expect_forward_ends`] as it does. Confirming runs `again` with what was
    /// confirmed, once the dialog has closed: the caller's whole path, its checks included.
    pub(in crate::ui) fn asks_before_ending_forwards(
        &mut self,
        mv: &ForwardMove,
        question: &ForwardQuestion,
        confirmed: &Confirmed,
        window: &mut Window,
        cx: &mut Context<Self>,
        again: impl Fn(&mut Self, &Confirmed, &mut Window, &mut Context<Self>) + 'static,
    ) -> bool {
        let Some((groups, named)) = self.unconfirmed_ends(mv, confirmed, cx) else {
            return false;
        };
        if confirm::any_open(window, cx) {
            self.refuse(ANOTHER_QUESTION_OPEN.to_owned(), cx);
            return true;
        }
        let dialog = question.dialog(&mv.doing, &groups, self.model.read(cx));
        let view = cx.weak_entity();
        let again = Rc::new(again);
        let marks = self.forward_marks(named.forwards(), cx);
        confirm::open_marked(window, cx, dialog, marks, move |window, cx| {
            let (again, named) = (again.clone(), named.clone());
            let _ = view.update(cx, |_, cx| {
                cx.defer_in(window, move |ws, window, cx| again(ws, &named, window, cx));
            });
        });
        true
    }

    /// [`alert_switch`] in this window: `Ok(true)` once it asked, `Ok(false)` when the switch
    /// ends nothing `confirmed` did not name. Confirming asks again if more would end by then,
    /// else runs `then` outside this update.
    fn ask_before_alert_switch(
        &mut self,
        context: &str,
        confirmed: &Confirmed,
        window: &mut Window,
        cx: &mut Context<Self>,
        then: Rc<dyn Fn(&mut App)>,
    ) -> Result<bool, String> {
        let mv = self.alert_move(context);
        let Some((groups, named)) = self.unconfirmed_ends(&mv, confirmed, cx) else {
            return Ok(false);
        };
        if confirm::any_open(window, cx) {
            return Err(ANOTHER_QUESTION_OPEN.to_owned());
        }
        let dialog = SWITCH_QUESTION.dialog(&mv.doing, &groups, self.model.read(cx));
        let view = cx.weak_entity();
        let context = context.to_owned();
        let marks = self.forward_marks(named.forwards(), cx);
        confirm::open_marked(window, cx, dialog, marks, move |window, cx| {
            let (then, named, context) = (then.clone(), named.clone(), context.clone());
            let _ = view.update(cx, |_, cx| {
                cx.defer_in(window, move |ws, window, cx| {
                    match ws.ask_before_alert_switch(&context, &named, window, cx, then.clone()) {
                        Ok(true) => {}
                        // Outside the workspace's update: the activation reads other entities.
                        Ok(false) => cx.defer(move |cx| then(cx)),
                        Err(why) => ws.refuse(why, cx),
                    }
                });
            });
        });
        Ok(true)
    }

    /// The window's forwards panel, once it was opened.
    pub(super) fn forwards(&self, cx: &App) -> Option<Entity<PortForwardsView>> {
        self.dock.read(cx).forwards().cloned()
    }

    /// The panel, if it holds forward `id`.
    fn forward_view(&self, id: u64, cx: &App) -> Option<Entity<PortForwardsView>> {
        self.forwards(cx).filter(|view| view.read(cx).has_row(id))
    }

    /// Stops every forward in this window.
    pub(super) fn stop_forwards(&mut self, cx: &mut Context<Self>) {
        if let Some(view) = self.forwards(cx) {
            view.update(cx, |view, cx| view.stop_all(cx));
        }
    }

    /// How many forwards in this window have not ended: what closing it would stop.
    pub fn running_forwards(&self, cx: &App) -> usize {
        self.forwards(cx).map_or(0, |view| view.read(cx).running())
    }

    /// How many connections are open through them.
    pub fn forward_connections(&self, cx: &App) -> usize {
        self.forwards(cx)
            .map_or(0, |view| view.read(cx).connections())
    }

    pub(super) fn any_forward_running(&self, cx: &App) -> bool {
        self.running_forwards(cx) > 0
    }

    pub(super) fn has_forward(&self, id: u64, cx: &App) -> bool {
        self.forward_view(id, cx).is_some()
    }

    pub(super) fn forward_url(&self, id: u64, cx: &App) -> Option<String> {
        self.forward_view(id, cx)?.read(cx).url(id)
    }

    pub(super) fn forward_address(&self, id: u64, cx: &App) -> Option<String> {
        self.forward_view(id, cx)?.read(cx).address(id)
    }

    pub(super) fn forward_http_url(&self, id: u64, cx: &App) -> Option<String> {
        self.forward_view(id, cx)?.read(cx).http_url(id)
    }

    pub(super) fn copy_forward_address(
        &mut self,
        action: &CopyForwardAddress,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let address = self.forward_address(action.id, cx);
        self.copy_forward(address, cx);
    }

    pub(super) fn copy_forward_url(
        &mut self,
        action: &CopyForwardUrl,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let url = self.forward_http_url(action.id, cx);
        self.copy_forward(url, cx);
    }

    fn copy_forward(&mut self, what: Option<String>, cx: &mut Context<Self>) {
        if let Some(what) = what {
            cx.write_to_clipboard(ClipboardItem::new_string(what.clone()));
            self.show_copied(what, cx);
        }
    }

    /// Clear Ended: the rows of forwards that ended go; none that runs is touched.
    pub(super) fn clear_ended_forwards(
        &mut self,
        _: &ClearEndedForwards,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(view) = self.forwards(cx) {
            view.update(cx, |view, cx| view.clear_ended(window, cx));
        }
    }

    /// The forwards tab shown, when its form has a target.
    pub(super) fn can_start_forward(&self, cx: &App) -> bool {
        self.dock
            .read(cx)
            .active_forwards()
            .is_some_and(|view| view.read(cx).can_start())
    }

    /// Why `cluster` takes no new forward now, if so.
    fn forward_blocked(&self, cluster: &str, cx: &App) -> Option<String> {
        if let Some(reason) = self.sessions_blocked(cluster, cx) {
            return Some(reason);
        }
        if self.is_protected(cluster, cx) {
            let shown = self.cluster_names(cx).exact(cluster);
            return Some(super::protected_reason(&shown));
        }
        if let Err(why) = self.session_member(cluster, cx) {
            return Some(why);
        }
        if let Some(why) = self.writes_paused_why(cluster, cx) {
            return Some(why);
        }
        // As the core decides it: such a forward would end at the next change of cluster.
        let stays = self.forwards_stay(cluster, cx) != dock_model::ForwardsStay::Unneeded;
        (!stays).then(|| {
            let shown = self.cluster_names(cx).exact(cluster);
            format!(
                "{shown} is neither selected, nor in the open set, nor kept watching, so the \
                 forward would end at the next change of cluster; select {shown} or keep \
                 watching it"
            )
        })
    }

    /// What keeps a forward on `cluster` running now.
    pub(super) fn forwards_stay(&self, cluster: &str, cx: &App) -> dock_model::ForwardsStay {
        use dock_model::ForwardsStay;
        let kept = self.model.read(cx).keep_watching(cluster);
        if kept.is_some_and(|view| view.status == KeepWatching::Watching) {
            ForwardsStay::KeptWatching
        } else if self.sets.has_member(Some(cluster)) {
            ForwardsStay::InSet
        } else if self.cluster.as_deref() == Some(cluster) {
            ForwardsStay::Selected
        } else {
            ForwardsStay::Unneeded
        }
    }

    /// The connection a forward on `cluster`, admitted as `member` if in a set, starts through
    /// now: what its row keeps, and what Restart compares with.
    pub(in crate::ui) fn forward_binding(
        &self,
        cluster: &str,
        member: Option<AdmittedMember>,
        cx: &App,
    ) -> FormBinding {
        FormBinding {
            core: self.session_core(member.as_ref(), cx),
            server: match &member {
                Some(member) => Some(member.server().to_owned()),
                None => self.shown_server(cluster, cx),
            },
            on: self.slot_on(cluster, cx),
            member,
        }
    }

    /// Why a forward started on `binding` does not start again on `cluster`: the context was
    /// re-pointed or otherwise changed since (another user, say), so the same name may reach
    /// another cluster or identity. `None` while it is still on the server, slot and definition
    /// the forward started on.
    fn forward_restart_moved(
        &self,
        cluster: &str,
        binding: &FormBinding,
        member: Option<&AdmittedMember>,
        cx: &App,
    ) -> Option<String> {
        let now = match member {
            Some(member) => Some(member.server().to_owned()),
            None => self.shown_server(cluster, cx),
        };
        let normal = |s: &Option<String>| s.as_deref().map(dock_model::normalize_server);
        if normal(&binding.server) != normal(&now) {
            return Some(dock_model::forward_restart_server_changed(
                cluster,
                binding.server.as_deref(),
                now.as_deref(),
            ));
        }
        let on = self.slot_on(cluster, cx);
        (on.is_none() || on != binding.on)
            .then(|| dock_model::forward_restart_context_changed(cluster, now.as_deref()))
    }

    /// The slot and definition `cluster` is on now, as the cluster list shows it.
    pub(in crate::ui) fn slot_on(&self, cluster: &str, cx: &App) -> Option<SlotBinding> {
        self.cluster_summary(cluster, cx).map(|c| SlotBinding {
            generation: c.generation,
            definition: c.definition,
        })
    }

    /// Opens (or shows) the forwards panel. It only lists: nothing connects, signs in or starts.
    pub(super) fn open_forwards(
        &mut self,
        focus: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<Entity<PortForwardsView>> {
        self.open_tab(
            TabKey::Forwards,
            // Each forward names its own cluster.
            TabCluster::new("", None),
            |window, cx| DockTab::Forwards(cx.new(|cx| PortForwardsView::new(window, cx))),
            focus,
            window,
            cx,
        );
        let view = self.forwards(cx)?;
        // With the dock hidden the panel is not drawn, but the sidebar's count and a failure's
        // notice are.
        self._forwards = Some(cx.observe(&view, |_, _, cx| cx.notify()));
        Some(view)
    }

    /// Forward Port: the panel, its form on the selected pod or service.
    pub(super) fn forward_port(
        &mut self,
        _: &ForwardPort,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let detail = match self.shown_detail(cx) {
            Ok(detail) => detail,
            Err(why) => return self.refuse(port_forward_view::refused(why), cx),
        };
        let (cluster, target, uid, checked) = {
            let detail = detail.read(cx);
            (
                detail.object().cluster.clone(),
                detail.forward_target(),
                detail.forward_uid(),
                detail.forward_check::<ForwardPort>(),
            )
        };
        if let Err(e) = checked {
            let why = super::super::detail::reason(&e);
            self.refuse(port_forward_view::refused(&why), cx);
            return;
        }
        if let Some(why) = self.forward_blocked(&cluster, cx) {
            self.refuse(port_forward_view::refused(&why), cx);
            return;
        }
        let Some((namespace, target, ports)) = target else {
            return;
        };
        let member = match self.session_member(&cluster, cx) {
            Ok(member) => member,
            Err(why) => {
                self.refuse(port_forward_view::refused(&why), cx);
                return;
            }
        };
        let binding = self.forward_binding(&cluster, member, cx);
        if let Some(view) = self.open_forwards(true, window, cx) {
            let form = FormTarget {
                cluster,
                namespace,
                target,
                uid,
                ports,
            };
            view.update(cx, |view, cx| view.set_target(form, binding, window, cx));
        }
    }

    /// Show Port Forwards: the window's panel, with a cluster selected or on Home.
    pub(super) fn show_port_forwards(
        &mut self,
        _: &ShowPortForwards,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.open_forwards(true, window, cx);
    }

    pub(super) fn start_port_forward(
        &mut self,
        _: &StartPortForward,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(view) = self.dock.read(cx).active_forwards().cloned() else {
            return;
        };
        let Some(TabCluster {
            context: cluster, ..
        }) = view.read(cx).form_cluster()
        else {
            return;
        };
        if let Some(why) = self.forward_blocked(&cluster, cx) {
            self.refuse(port_forward_view::refused(&why), cx);
            return;
        }
        // The set around this cluster changed since its target was selected.
        let member = self.session_member(&cluster, cx).ok().flatten();
        if !view.read(cx).form_bound_to(member.as_ref()) {
            view.update(cx, |view, cx| view.clear_form(cx));
            let why = "its cluster's connection changed; select the target again";
            self.refuse(port_forward_view::refused(why), cx);
            return;
        }
        view.update(cx, |view, cx| view.start(window, cx));
    }

    pub(super) fn stop_port_forward(
        &mut self,
        action: &StopPortForward,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(view) = self.forward_view(action.id, cx) {
            view.update(cx, |view, cx| view.stop(action.id, window, cx));
        }
    }

    /// Stop All Port Forwards: names the running forwards by cluster and asks first. Enter
    /// cancels.
    pub(super) fn stop_all_port_forwards(
        &mut self,
        _: &StopAllPortForwards,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let groups = self.dock.read(cx).forward_groups(cx);
        if groups.is_empty() {
            return;
        }
        if confirm::any_open(window, cx) {
            return;
        }
        let dialog = port_forward_view::ending_dialog(
            "Stop all port forwards?",
            "Stop All Port Forwards",
            "Stop Forwards",
            "stop-all-forwards-description",
            &groups,
        );
        let view = cx.weak_entity();
        let running: BTreeSet<u64> = self
            .forwards(cx)
            .into_iter()
            .flat_map(|view| view.read(cx).running_groups())
            .flat_map(|(_, rows)| rows)
            .map(|(id, _)| id)
            .collect();
        let marks = self.forward_marks(&running, cx);
        confirm::open_marked(window, cx, dialog, marks, move |_, cx| {
            let _ = view.update(cx, |ws, cx| ws.stop_forwards(cx));
        });
    }

    /// Whether forward `id` ended and can start again.
    pub(super) fn can_restart_forward(&self, id: u64, cx: &App) -> bool {
        self.forward_view(id, cx)
            .is_some_and(|view| view.read(cx).can_restart_row(id))
    }

    /// Restart: starts an ended forward again under the checks a new one takes.
    pub(super) fn restart_port_forward(
        &mut self,
        action: &RestartPortForward,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(view) = self.forward_view(action.id, cx) else {
            return;
        };
        let Some(cluster) = view.read(cx).row_context(action.id).cloned() else {
            return;
        };
        if let Some(why) = self.forward_blocked(&cluster, cx) {
            self.refuse(port_forward_view::refused(&why), cx);
            return;
        }
        let member = self.session_member(&cluster, cx).ok().flatten();
        let id = action.id;
        // A forward starts again only on the cluster it started on: a context re-pointed since
        // (another server, or moved and back) may reach another cluster under the same name.
        // Refused here, before anything reaches either server.
        let Some(binding) = view.read(cx).row_binding(id).cloned() else {
            return;
        };
        if let Some(why) = self.forward_restart_moved(&cluster, &binding, member.as_ref(), cx) {
            self.refuse(port_forward_view::refused(&why), cx);
            return;
        }
        let restarted = view.update(cx, |view, cx| view.restart(id, member.as_ref(), window, cx));
        if let Err(why) = restarted {
            self.refuse(port_forward_view::refused(&why), cx);
        }
    }

    pub(super) fn open_forwarded_port(
        &mut self,
        action: &OpenForwardedPort,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(url) = self.forward_url(action.id, cx) {
            cx.open_url(&url);
        }
    }
}

#[cfg(test)]
#[path = "workspace_forwards_tests.rs"]
mod tests;
