//! The connect step of a fleet action from Home (#1176, UP-103): its clusters that are only kept
//! watching get a connection of their own before anything is reviewed, because the one that
//! watches them only reads.
//!
//! The core connects them ([`flint_core::fleet_connect`]), without selecting any, and refuses
//! what is no longer as Home drew it. This dialog lists every cluster with where it stands. One
//! whose credential runs a command waits for its Sign in here: the button names the clusters and
//! the command it runs once for each, and covers several only where that run is the same in every
//! part. One that can't be connected says why and is left out; one still waiting can be left out
//! too. The core is told at once: it withdraws that cluster's sign-in, ends a command running for
//! it and disconnects what it connected, so taking it back starts over, with a click of its own.
//! Continue goes on to the review, and changes nothing.
//!
//! The connection is handed on with the plan and dropped at the end of the run, or as soon as
//! the flow is left, which lets go of the clusters connected for it.

use std::cell::RefCell;
use std::rc::Rc;

use flint_core::ConnectionState;
use flint_core::display::ClusterNames;
use flint_core::fleet::FleetObject;
use flint_core::fleet_connect::{
    FleetConnectRefusal, FleetConnectTarget, FleetConnection, FleetSignIn, FleetSlotState,
};
use flint_core::keep_watching::SignInTarget;
use flint_core::sign_in_click::SignInClick;
use gpui_kit::base::TestSupportExt as _;
use gpui_kit::component::checkbox::Checkbox;
use gpui_kit::component::{ActiveTheme as _, Disableable as _, v_flex};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;

use super::super::clusters::ClustersModel;
use super::super::confirm::{self, ConfirmState, DialogText};
use super::super::fleet_plan::{FleetChoice, UNCHOSEN};
use super::super::home_sign_in::{OnSignIns, SignInsClick, consent_button, names, row};
use super::super::registry::{self, Bind, OnView, ToggleFleetTarget};
use super::super::workspace::Workspace;
use super::{object_lines, refusal};

/// What the connect step hands on.
#[derive(Default)]
pub(in crate::ui) struct Reached {
    /// Keeps the clusters connected for this action connected. `None` if they are all connected
    /// apart from it.
    pub connection: Option<Rc<FleetConnection>>,
    /// The clusters left out here, with why.
    pub left: Vec<(String, String)>,
    /// The clusters the core did not connect, or was not asked about, with why: never in the plan,
    /// also if they are connected by then.
    pub barred: Vec<(String, String)>,
}

/// Goes on with `then` once each of `targets` is connected or left out: at once, with no dialog,
/// when all of them are connected already.
pub(super) fn first(
    ws: &mut Workspace,
    choice: FleetChoice,
    object: &FleetObject,
    targets: Vec<FleetConnectTarget>,
    window: &mut Window,
    cx: &mut Context<Workspace>,
    then: impl FnOnce(&mut Workspace, Reached, &mut Window, &mut Context<Workspace>) + 'static,
) {
    if targets.is_empty() {
        then(ws, Reached::default(), window, cx);
        return;
    }
    let model = ws.clusters_model();
    let needed = targets
        .iter()
        .any(|target| !is_up(model.read(cx), &target.cluster));
    let core = ws.core(cx).clone();
    let object = object.clone();
    let handle = window.window_handle();
    let task = cx.spawn(async move |this, cx| {
        // Asked for here, once an earlier action's review, and what it held, is gone.
        let opened = core.connect_fleet(targets).await;
        let _ = cx.update_window(handle, |_, window, cx| {
            let _ = this.update(cx, |ws, cx| match next(needed, opened) {
                Next::Refuse(why) => ws.refuse(refusal(choice, &why), cx),
                Next::Ask(connection) => {
                    open(ws, choice, &object, connection, window, cx, then);
                }
                Next::Review(reached) => then(ws, reached, window, cx),
            });
        });
    });
    ws.set_write_review(task);
}

/// What follows the core's answer.
pub(in crate::ui) enum Next {
    Refuse(String),
    /// The connect step's dialog.
    Ask(FleetConnection),
    Review(Reached),
}

/// What to do with the core's answer `opened`, `needed` saying whether this window shows a
/// cluster that is not up.
pub(in crate::ui) fn next(
    needed: bool,
    opened: Result<FleetConnection, FleetConnectRefusal>,
) -> Next {
    match opened {
        Ok(connection) if needed || still_waits(&connection) => Next::Ask(connection),
        // All connected. Held for the action even so: the core may have connected some of them
        // just now.
        Ok(connection) => {
            let barred = connection
                .slots()
                .iter()
                .filter_map(|slot| Some((slot.cluster.clone(), cant(&slot.state)?)))
                .collect();
            Next::Review(Reached {
                connection: Some(Rc::new(connection)),
                left: Vec::new(),
                barred,
            })
        }
        // Another fleet action holds clusters, none of them these.
        Err(refused) if refused.connected_apart => Next::Review(Reached::default()),
        // Also where this window shows them all connected: another action may have connected them
        // for itself, and takes them with it when it ends.
        Err(refused) => Next::Refuse(refused.why),
    }
}

/// Whether this window has heard of `cluster`'s own connection.
fn is_up(model: &ClustersModel, cluster: &str) -> bool {
    model
        .clusters
        .iter()
        .any(|c| c.info.name == cluster && matches!(c.state, ConnectionState::Connected(_)))
}

/// Whether a cluster is not up in the core, though this window may still show it connected: one
/// whose sign-in does not cover this, or that an earlier action only now let go of.
fn still_waits(connection: &FleetConnection) -> bool {
    connection.slots().iter().any(|slot| {
        matches!(
            slot.state,
            FleetSlotState::NeedsSignIn(_)
                | FleetSlotState::SignInQueued
                | FleetSlotState::Connecting
        )
    })
}

fn open(
    ws: &mut Workspace,
    choice: FleetChoice,
    object: &FleetObject,
    connection: FleetConnection,
    window: &mut Window,
    cx: &mut Context<Workspace>,
    then: impl FnOnce(&mut Workspace, Reached, &mut Window, &mut Context<Workspace>) + 'static,
) {
    let names = ws.cluster_names(cx);
    let model = ws.clusters_model();
    let view = cx.new(|cx| FleetConnects::new(connection, names, &model, cx));
    let text = dialog(choice, object);
    let read = view.clone();
    let state = move |cx: &App| {
        let (note, blocked) = connect_state(&read.read(cx).rows(cx));
        ConfirmState { note, blocked }
    };
    // Let go of at once when it is cancelled, before the dialog has faded out.
    let held = Rc::clone(&view.read(cx).connection);
    let on_cancel = move || drop(held.borrow_mut().take());
    let content = view.clone().into();
    let this = cx.weak_entity();
    let then = Rc::new(RefCell::new(Some(then)));
    let on_ok = move |window: &mut Window, cx: &mut App| {
        let rows = view.read(cx).rows(cx);
        if connect_state(&rows).1 {
            return false;
        }
        let connection = view.read(cx).connection.borrow_mut().take();
        let Some(then) = then.borrow_mut().take() else {
            return true;
        };
        // Those not taken end here, whatever became of them since they were drawn.
        if let Some(connection) = &connection {
            for row in rows.iter().filter(|row| row.out().is_some()) {
                connection.leave_out(&row.cluster);
            }
        }
        let reached = Reached {
            connection: connection.map(Rc::new),
            left: rows
                .iter()
                .filter_map(|row| Some((row.cluster.clone(), row.out()?)))
                .collect(),
            barred: Vec::new(),
        };
        let this = this.clone();
        // Once this has closed: the next step is a dialog of its own.
        window.defer(cx, move |window, cx| {
            let _ = this.update(cx, |ws, cx| then(ws, reached, window, cx));
        });
        true
    };
    confirm::open_gated_cancellable(window, cx, text, content, state, on_ok, on_cancel);
}

fn dialog(choice: FleetChoice, object: &FleetObject) -> DialogText {
    let name = confirm::title_name(&flint_core::display::single_line(&object.name));
    let verb = match choice {
        FleetChoice::Scale => "Scale",
        _ => "Restart",
    };
    DialogText {
        title: format!("{verb} {name}: connect its clusters"),
        text: format!(
            "Some of these clusters are only watched in the background, and that connection only \
             reads. Flint connects them to {}, without selecting them, and disconnects them when \
             the run ends or you cancel. A sign-in command runs only when you click its Sign in. \
             Nothing changes yet: the next step reviews and dry-runs it on each cluster, and \
             shows the plan to confirm.\n\n{}",
            choice.verb(),
            object_lines(object).join("\n")
        ),
        ok: "Continue".to_owned(),
        cancel: "Cancel".to_owned(),
        id: "fleet-connect-description",
        default_cancel: false,
    }
}

/// Why a cluster in `state` can't be connected, if it can't.
fn cant(state: &FleetSlotState) -> Option<String> {
    match state {
        FleetSlotState::Failed(why) => Some(format!("it could not be connected: {why}")),
        FleetSlotState::Refused(why) => Some(why.clone()),
        _ => None,
    }
}

/// A cluster of the connect step as it stands now.
#[derive(Clone, Debug, PartialEq)]
struct ConnectRow {
    cluster: String,
    shown: String,
    state: FleetSlotState,
    /// Whether this window has heard of its connection too: the plan goes by that.
    up: bool,
    /// The person took it out.
    left_out: bool,
}

impl ConnectRow {
    /// Why it can't be connected, if it can't.
    fn cant(&self) -> Option<String> {
        cant(&self.state)
    }

    /// Why it does not take part, if it does not.
    fn out(&self) -> Option<String> {
        self.cant()
            .or_else(|| self.left_out.then(|| UNCHOSEN.to_owned()))
    }

    fn ready(&self) -> bool {
        self.state == FleetSlotState::Connected && self.up
    }

    fn says(&self) -> String {
        if let Some(why) = self.cant() {
            return format!("left out: {why}");
        }
        if self.left_out {
            return "left out".to_owned();
        }
        match &self.state {
            FleetSlotState::Connected => "connected".to_owned(),
            FleetSlotState::NeedsSignIn(FleetSignIn {
                failed: Some(why), ..
            }) => format!("needs a sign-in again: {why}"),
            FleetSlotState::NeedsSignIn(_) => "needs a sign-in".to_owned(),
            FleetSlotState::SignInQueued => "waits for its turn to sign in".to_owned(),
            _ => "connecting…".to_owned(),
        }
    }
}

/// What the step says beside its buttons, and whether it can't go on yet: it waits for every
/// cluster not left out.
fn connect_state(rows: &[ConnectRow]) -> (String, bool) {
    let taken: Vec<&ConnectRow> = rows.iter().filter(|row| row.out().is_none()).collect();
    if taken.is_empty() {
        return ("No cluster is left to act on.".to_owned(), true);
    }
    let waiting: Vec<String> = taken
        .iter()
        .filter(|row| !row.ready())
        .map(|row| row.shown.clone())
        .collect();
    if waiting.is_empty() {
        return (
            format!("{} of {} connected.", taken.len(), rows.len()),
            false,
        );
    }
    (format!("Waiting for {}.", names(&waiting)), true)
}

/// Clusters one click signs in: their runs are the same in every part.
#[derive(Debug, PartialEq)]
struct ConnectSignIn {
    execution: u64,
    command: String,
    shown: Vec<String>,
    targets: Vec<SignInTarget>,
}

impl ConnectSignIn {
    fn label(&self) -> String {
        match &self.shown[..] {
            [one] => format!("Sign in to {one}"),
            more => format!("Sign in to these {}", more.len()),
        }
    }

    fn text(&self) -> String {
        let after = if self.shown.len() > 1 {
            ", one after another"
        } else {
            ""
        };
        format!(
            "Runs {} once for {}{after}.",
            self.command,
            names(&self.shown)
        )
    }
}

/// The sign-ins `rows` wait for, one for each run that differs, in their order.
fn sign_ins(rows: &[ConnectRow]) -> Vec<ConnectSignIn> {
    let mut groups: Vec<ConnectSignIn> = Vec::new();
    for row in rows.iter().filter(|row| row.out().is_none()) {
        let FleetSlotState::NeedsSignIn(sign_in) = &row.state else {
            continue;
        };
        let at = groups
            .iter()
            .position(|group| group.execution == sign_in.execution)
            .unwrap_or_else(|| {
                groups.push(ConnectSignIn {
                    execution: sign_in.execution,
                    command: sign_in.command.clone(),
                    shown: Vec::new(),
                    targets: Vec::new(),
                });
                groups.len() - 1
            });
        groups[at].shown.push(row.shown.clone());
        groups[at].targets.push(sign_in.target.clone());
    }
    groups
}

/// What follows the one run a click agrees to.
const AFTER: &str = "Nothing is saved, and nothing runs it again.";

/// The content of the connect step.
pub(in crate::ui) struct FleetConnects {
    focus: FocusHandle,
    /// Taken by Continue, which hands it on, or dropped by Cancel.
    connection: Rc<RefCell<Option<FleetConnection>>>,
    names: ClusterNames,
    model: Entity<ClustersModel>,
    left_out: Vec<String>,
    /// Why the core refused the last Sign in, if it did.
    error: Option<String>,
    _changes: Task<()>,
    _connections: Subscription,
}

impl FleetConnects {
    fn new(
        connection: FleetConnection,
        names: ClusterNames,
        model: &Entity<ClustersModel>,
        cx: &mut Context<Self>,
    ) -> Self {
        let mut changes = connection.changes();
        FleetConnects {
            focus: cx.focus_handle(),
            connection: Rc::new(RefCell::new(Some(connection))),
            names,
            model: model.clone(),
            left_out: Vec::new(),
            error: None,
            _changes: cx.spawn(async move |this, cx| {
                while changes.changed().await.is_ok() {
                    if this.update(cx, |_, cx| cx.notify()).is_err() {
                        return;
                    }
                }
            }),
            _connections: cx.observe(model, |_, _, cx| cx.notify()),
        }
    }

    /// Every cluster as it stands now. None once the step is over.
    fn rows(&self, cx: &App) -> Vec<ConnectRow> {
        let connection = self.connection.borrow();
        let Some(connection) = connection.as_ref() else {
            return Vec::new();
        };
        let slots = connection.slots();
        let model = self.model.read(cx);
        slots
            .iter()
            .map(|slot| ConnectRow {
                cluster: slot.cluster.clone(),
                shown: self.names.exact(&slot.cluster),
                state: slot.state.clone(),
                up: is_up(model, &slot.cluster),
                left_out: self.left_out.contains(&slot.cluster),
            })
            .collect()
    }

    /// For a click on one of this step's Sign in buttons alone: the consent for one run for each
    /// cluster the button named. The core refuses it if any of them changed since, and nothing
    /// runs; why shows here.
    fn sign_in_fleet_clusters(&mut self, click: SignInsClick, cx: &mut Context<Self>) {
        let SignInsClick::Start(targets) = click else {
            return;
        };
        let clicked = SignInClick::now();
        let connection = self.connection.borrow();
        let Some(asked) = connection.as_ref().map(|c| c.sign_in(targets, clicked)) else {
            return;
        };
        self.error = None;
        cx.spawn(async move |this, cx| {
            if let Err(why) = asked.await {
                let _ = this.update(cx, |this, cx| {
                    this.error = Some(why);
                    cx.notify();
                });
            }
        })
        .detach();
        cx.notify();
    }

    /// Every action of the list and its handler, for [`Bind`]. Signing in is none of them.
    pub(in crate::ui) fn bind_actions<B: Bind<Self>>(bind: B) -> B {
        bind.bind::<ToggleFleetTarget>(|this, action, _, cx| {
            let rows = this.rows(cx);
            // One that can't be connected stays out, however it is asked.
            let Some(row) = rows
                .iter()
                .find(|row| row.cluster == action.cluster && row.cant().is_none())
            else {
                return;
            };
            let connection = this.connection.borrow();
            let Some(connection) = connection.as_ref() else {
                return;
            };
            if row.left_out {
                connection.take_back(&row.cluster);
                this.left_out.retain(|cluster| *cluster != row.cluster);
            } else {
                connection.leave_out(&row.cluster);
                this.left_out.push(row.cluster.clone());
            }
            cx.notify();
        })
    }
}

impl Render for FleetConnects {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let rows = self.rows(cx);
        let theme = cx.theme().clone();
        let this = cx.weak_entity();
        let on_sign_ins: OnSignIns = Rc::new(move |click, cx| {
            let _ = this.update(cx, |this, cx| this.sign_in_fleet_clusters(click, cx));
        });
        let element = v_flex()
            .id("fleet-connects")
            .track_focus(&self.focus)
            .mt_2()
            .gap_1()
            .children(rows.iter().enumerate().map(|(i, row)| {
                let says = row.says();
                v_flex()
                    .child(
                        Checkbox::new(("fleet-connect", i))
                            .label(row.shown.clone())
                            .checked(row.out().is_none())
                            .disabled(row.cant().is_some())
                            .on_click(registry::on_click_in(
                                self.focus.clone(),
                                ToggleFleetTarget {
                                    cluster: row.cluster.clone(),
                                },
                            )),
                    )
                    .child(
                        div()
                            .id(("fleet-connect-says", i))
                            .aria_label(says.clone())
                            .pl_6()
                            .text_xs()
                            .text_color(theme.muted_foreground)
                            .child(says)
                            .test_support(),
                    )
            }))
            .children(sign_ins(&rows).into_iter().enumerate().map(|(i, group)| {
                let text = group.text();
                let click = SignInsClick::Start(group.targets.clone());
                let button = consent_button(
                    format!("fleet-connect-sign-in-{i}"),
                    group.label(),
                    &text,
                    AFTER,
                    click,
                    &on_sign_ins,
                );
                let id = format!("fleet-connect-sign-in-text-{i}");
                row(id, vec![text, AFTER.to_owned()], vec![button], &theme)
            }))
            .when_some(self.error.clone(), |el, error| {
                el.child(
                    div()
                        .id("fleet-connect-error")
                        .aria_label(error.clone())
                        .text_xs()
                        .text_color(theme.danger)
                        .child(error)
                        .test_support(),
                )
            });
        Self::bind_actions(OnView::new(element, cx)).into_element()
    }
}

#[cfg(test)]
mod tests {
    use super::{
        ConnectRow, FleetChoice, FleetConnectRefusal, FleetObject, FleetSignIn, FleetSlotState,
        Next, SignInTarget, connect_state, dialog, next, sign_ins,
    };

    fn at(cluster: &str, state: FleetSlotState) -> ConnectRow {
        ConnectRow {
            cluster: cluster.to_owned(),
            shown: cluster.to_owned(),
            up: state == FleetSlotState::Connected,
            state,
            left_out: false,
        }
    }

    fn needs(cluster: &str, execution: u64) -> ConnectRow {
        at(
            cluster,
            FleetSlotState::NeedsSignIn(FleetSignIn {
                command: format!("login-{execution}"),
                target: SignInTarget {
                    cluster: cluster.to_owned(),
                    server: "https://c".to_owned(),
                    definition: Some(1),
                    shown: Some(execution),
                },
                execution,
                failed: None,
            }),
        )
    }

    // covers UP-103: the step goes on once every cluster is connected or left out, and never
    // with none.
    #[test]
    fn it_waits_for_every_cluster_not_left_out() {
        let mut rows = vec![
            at("a", FleetSlotState::Connected),
            at("b", FleetSlotState::Connecting),
            needs("c", 1),
            at("d", FleetSlotState::Refused("it changed".to_owned())),
        ];
        assert_eq!(
            connect_state(&rows),
            ("Waiting for b and c.".to_owned(), true)
        );
        rows[2].left_out = true;
        rows[1].state = FleetSlotState::Connected;
        assert!(connect_state(&rows).1, "this window has not heard of it");
        rows[1].up = true;
        assert_eq!(
            connect_state(&rows),
            ("2 of 4 connected.".to_owned(), false)
        );
        let out: Vec<_> = rows.iter().map(ConnectRow::out).collect();
        assert_eq!(
            out,
            [
                None,
                None,
                Some("you left it out".to_owned()),
                Some("it changed".to_owned())
            ]
        );
        assert!(connect_state(&rows[2..]).1);
        assert!(connect_state(&[]).1);
    }

    // covers UP-103: a button names every cluster it signs in and the command, and covers
    // several only where their runs are the same.
    #[test]
    fn a_sign_in_covers_only_the_same_run() {
        let mut rows = vec![needs("a", 1), needs("b", 2), needs("c", 1), needs("d", 3)];
        rows[3].left_out = true;
        let groups = sign_ins(&rows);
        let texts: Vec<_> = groups.iter().map(|g| (g.label(), g.text())).collect();
        assert_eq!(
            texts,
            [
                (
                    "Sign in to these 2".to_owned(),
                    "Runs login-1 once for a and c, one after another.".to_owned()
                ),
                (
                    "Sign in to b".to_owned(),
                    "Runs login-2 once for b.".to_owned()
                ),
            ]
        );
        assert_eq!(groups[0].targets.len(), 2);
    }

    // covers UP-103: an action goes on beside another that holds none of its clusters, and is
    // refused on any it holds, whatever this window shows.
    #[test]
    fn another_action_refuses_only_the_clusters_it_holds() {
        let refused = |connected_apart| {
            Err(FleetConnectRefusal {
                why: "held".to_owned(),
                connected_apart,
            })
        };
        for needed in [false, true] {
            let Next::Review(reached) = next(needed, refused(true)) else {
                panic!("refused on clusters nobody holds");
            };
            assert!(reached.connection.is_none() && reached.left.is_empty());
            assert!(matches!(next(needed, refused(false)), Next::Refuse(why) if why == "held"));
        }
    }

    // covers UP-103: a Scale's step says scale.
    #[test]
    fn the_dialog_says_the_action() {
        let object = FleetObject {
            kind: flint_core::KindId::new("apps", "deployments"),
            namespace: Some("demo".to_owned()),
            name: "web".to_owned(),
        };
        let scale = dialog(FleetChoice::Scale, &object);
        assert_eq!(scale.title, "Scale web: connect its clusters");
        assert!(!scale.text.to_lowercase().contains("restart"));
        let restart = dialog(FleetChoice::RolloutRestart, &object);
        assert!(restart.title.starts_with("Restart web"));
        assert!(!restart.text.to_lowercase().contains("scale"));
    }
}
