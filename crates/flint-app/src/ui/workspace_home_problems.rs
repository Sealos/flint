//! Opening a problem from a dashboard that spans clusters: whether its row may still open, and
//! the wait until its cluster is active and discovered.
//!
//! The core answers a pinned activation apart from the commands sent after it, so
//! [`ProblemActivation`] counts the activations out: a later pick is asked for again after the
//! last answer, and an object opens only once none is left to move the cluster.

// module-tests: workspace_home_problems_tests.rs

use std::sync::Arc;

use flint_core::SlotBinding;
use flint_core::handle::ReadPin;
use gpui_kit::*;

use super::super::Workspace;
use super::super::forwards::{Confirmed, ForwardMove, SWITCH_QUESTION};
use crate::ui::clusters::PickedCluster;
use crate::ui::dashboard::HELM_RELEASES_KIND;
use crate::ui::registry::{ActionError, OpenCrossClusterProblem, OpenObject};

#[cfg(test)]
#[path = "workspace_home_problems_tests.rs"]
mod tests;

/// How long a click waits for a discovery that vouches for its kind, after one that could not.
pub(in crate::ui::workspace) const PARTIAL_DISCOVERY_WAIT: std::time::Duration =
    std::time::Duration::from_secs(20);

/// The problem click being opened, and the activations asked for it.
#[derive(Default)]
pub(in crate::ui) struct ProblemActivation {
    /// The problem a click is waiting to open, until its cluster is active and discovered.
    pub(in crate::ui::workspace) opening_problem: Option<PendingProblem>,
    /// Moves on with every navigation by the person (a pick, Disconnect, Home, a set, the list,
    /// another problem click). A waiting click and an answer to it count only in the epoch they
    /// were made in.
    pub(in crate::ui) epoch: u64,
    /// Pinned activations asked for and not answered yet. The core reads them apart from the
    /// commands, so while any is out, a later selection may be undone by its arrival.
    pub(in crate::ui) activations_out: usize,
    /// The cluster picked in the sidebar while an activation was out: asked for again once the
    /// last answer is in, so the later choice wins.
    pub(in crate::ui) reselect: Option<Reselect>,
    /// Home was opened while an activation was out: the cluster it moves to is no one's
    /// navigation, so Home stays, until the next navigation.
    pub(in crate::ui) adopt: bool,
    _activate_problem: Vec<Task<()>>,
    /// Ends the wait for a fuller discovery.
    _partial_wait: Option<Task<()>>,
}

/// A cluster the person picked, asked for again (pinned to what they picked) once the
/// activations out are answered.
#[derive(Debug, Clone)]
pub(in crate::ui) struct Reselect {
    pub(in crate::ui) cluster: String,
    pub(in crate::ui) pin: ReadPin,
    pub(in crate::ui) generation: u64,
}

/// A problem click waiting for its cluster.
#[derive(Debug, Clone)]
pub(in crate::ui) struct PendingProblem {
    pub(in crate::ui) object: OpenObject,
    pub(in crate::ui) slot: SlotBinding,
    pub(in crate::ui) epoch: u64,
    /// The running set at the click. A different one opened since is not this click's.
    pub(in crate::ui) set: Option<EntityId>,
    /// The discovery that could not vouch for every API group and left the object unopened: the
    /// click waits for the next one, and is refused if that fails as well.
    pub(in crate::ui) partial: Option<Arc<flint_core::ClusterDiscovery>>,
}

impl ProblemActivation {
    /// The person navigated: a waiting click and any pick to ask again are over.
    pub(super) fn navigated(&mut self) {
        self.epoch += 1;
        self.opening_problem = None;
        self.reselect = None;
        self.adopt = false;
        self._partial_wait = None;
    }

    /// `cluster` is about to be the selection by the person's last navigation: if activations
    /// are still out, it is asked for again after them, so it wins.
    pub(in crate::ui) fn activating(&mut self, picked: &PickedCluster) {
        self.reselect = (self.activations_out > 0).then(|| Reselect {
            cluster: picked.name.clone(),
            pin: picked.pin.clone(),
            generation: picked.generation,
        });
    }
}

impl Workspace {
    /// A row can only open while the dashboard still shows data from its cluster and server.
    pub(in crate::ui::workspace) fn check_cross_cluster_problem(
        &self,
        action: &OpenCrossClusterProblem,
        cx: &App,
    ) -> Result<(ReadPin, SlotBinding), ActionError> {
        let refused = || {
            ActionError::rejected::<OpenCrossClusterProblem>(
                "this problem is no longer on the dashboard",
            )
        };
        let cluster = action.object.cluster.as_deref().ok_or_else(refused)?;
        let summary = self.cluster_summary(cluster, cx).ok_or_else(refused)?;
        if summary.paused
            || summary.info.server.is_none()
            || summary.info.server != action.object.server
        {
            return Err(refused());
        }
        let shown = if self.home_shown(cx) {
            self.home_view(cx).problems.contains(action)
        } else if let Some(view) = self.set_dashboard() {
            self.card_is_current(&view, cluster, cx)
                && view.read(cx).model.problems.contains(action)
        } else {
            false
        };
        if !shown {
            return Err(refused());
        }
        Ok((summary.read_pin(), summary.slot_binding()))
    }

    pub(in crate::ui::workspace) fn open_cross_cluster_problem(
        &mut self,
        action: &OpenCrossClusterProblem,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.open_problem_confirmed(action, &Confirmed::none(), window, cx);
    }

    /// [`Self::open_cross_cluster_problem`], again after `confirmed` was: the row must still be
    /// on the dashboard shown, for its cluster and server, and only a forward the question did
    /// not name asks again.
    fn open_problem_confirmed(
        &mut self,
        action: &OpenCrossClusterProblem,
        confirmed: &Confirmed,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.with_confirmed(confirmed, |ws| {
            ws.open_problem_checked(action, confirmed, window, cx)
        });
    }

    fn open_problem_checked(
        &mut self,
        action: &OpenCrossClusterProblem,
        confirmed: &Confirmed,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Ok((pin, slot)) = self.check_cross_cluster_problem(action, cx) else {
            return;
        };
        let again = action.clone();
        if self.asks_before_leaving(window, cx, move |ws, window, cx| {
            ws.open_cross_cluster_problem(&again, window, cx);
        }) {
            return;
        }
        let again = action.clone();
        if self.asks_before_leaving_set(window, cx, move |ws, window, cx| {
            ws.open_cross_cluster_problem(&again, window, cx);
        }) {
            return;
        }
        let mv = self.problem_move(&action.object);
        let again = action.clone();
        if self.asks_before_ending_forwards(
            &mv,
            &SWITCH_QUESTION,
            confirmed,
            window,
            cx,
            move |ws, confirmed, window, cx| {
                ws.open_problem_confirmed(&again, confirmed, window, cx);
            },
        ) {
            return;
        }
        self.expect_forward_ends(&mv, cx);
        self.begin_problem(action.object.clone(), slot, pin, window, cx);
    }

    /// Opening a problem on `object`'s cluster: [`Self::begin_problem`] selects it and leaves an
    /// open set.
    fn problem_move(&self, object: &OpenObject) -> ForwardMove {
        let cluster = object.cluster.as_deref().unwrap_or_default();
        self.switch_move(cluster, self.sets.is_open())
    }

    /// The click on a problem, once the dashboard it is on and anything open have agreed.
    pub(in crate::ui::workspace) fn begin_problem(
        &mut self,
        object: OpenObject,
        slot: SlotBinding,
        pin: ReadPin,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let cluster = object
            .cluster
            .clone()
            .expect("a problem row names its cluster");
        self.navigated(cx);
        let epoch = self.home.epoch;
        self.home.opening_problem = Some(PendingProblem {
            object,
            slot,
            epoch,
            set: self.sets.running.as_ref().map(|r| r.list.entity_id()),
            partial: None,
        });
        // Opened at once only with no activation out: a later answer to an earlier one would
        // move the cluster away from the object just opened. With one out, this click's own
        // activation is asked for behind it, and the object opens when that is answered.
        if self.home.activations_out == 0 && self.finish_cross_cluster_problem(false, window, cx) {
            return;
        }
        self.activate_for_problem(&cluster, pin, slot.generation, epoch, window, cx);
    }

    /// Asks the core to activate the click's cluster, if it is still the slot and identity the
    /// row was drawn for. The answer comes apart from the commands after it, so a pick made
    /// since is asked again once the answer is in.
    fn activate_for_problem(
        &mut self,
        cluster: &str,
        pin: ReadPin,
        generation: u64,
        epoch: u64,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(picked) = self.picked(cluster, cx) {
            self.model
                .update(cx, |model, _| model.picked = Some(picked));
        }
        let answer = self.model.update(cx, |model, _| {
            model.activate_pinned(cluster, pin, generation)
        });
        if self.home.activations_out == 0 {
            self.home._activate_problem.clear();
        }
        self.home.activations_out += 1;
        let refused_cluster = cluster.to_owned();
        let task = cx.spawn_in(window, async move |this, cx| {
            let answer = answer.await;
            let _ = this.update_in(cx, |ws, window, cx| {
                ws.home.activations_out -= 1;
                if let Err(error) = answer
                    && ws
                        .home
                        .opening_problem
                        .as_ref()
                        .is_some_and(|pending| pending.epoch == epoch)
                {
                    ws.home.opening_problem = None;
                    tracing::warn!(?error, "problem's cluster could not be selected");
                    // It ends no forward after all.
                    let doing = ws.switch_move(&refused_cluster, false).doing;
                    ws.withdraw_forward_ends(&doing, cx);
                    ws.refuse(
                        "The problem's cluster could not be selected.".to_owned(),
                        cx,
                    );
                }
                if ws.home.activations_out == 0 {
                    if let Some(again) = ws.home.reselect.take() {
                        ws.reselect(again, cx);
                    } else {
                        // The cluster may already be the active one, with nothing else to say
                        // it changed.
                        ws.finish_cross_cluster_problem(false, window, cx);
                    }
                }
            });
        });
        self.home._activate_problem.push(task);
    }

    /// Whether a problem click is waiting for its cluster.
    #[cfg(test)]
    pub(in crate::ui) fn problem_waiting_for_test(&self) -> bool {
        self.home.opening_problem.is_some()
    }

    /// A click on a problem of `cluster`'s pod `demo/web`, as a row of the dashboard would make it.
    #[cfg(test)]
    pub(in crate::ui) fn begin_problem_for_test(
        &mut self,
        cluster: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let summary = self
            .cluster_summary(cluster, cx)
            .expect("cluster is listed");
        let (pin, slot, server) = (
            summary.read_pin(),
            summary.slot_binding(),
            summary.info.server.clone(),
        );
        let object = OpenObject {
            kind: "pods".into(),
            namespace: Some("demo".into()),
            name: "web".into(),
            cluster: Some(cluster.to_owned()),
            server,
        };
        self.begin_problem(object, slot, pin, window, cx);
    }

    /// Asks again for the cluster the person picked while activations were out. Pinned to what
    /// they picked: if that changed since, or was disconnected, nothing moves.
    fn reselect(&mut self, again: Reselect, cx: &mut Context<Self>) {
        let answer = self.model.update(cx, |model, _| {
            model.activate_pinned(&again.cluster, again.pin, again.generation)
        });
        cx.spawn(async move |_, _| {
            if let Err(error) = answer.await {
                tracing::warn!(?error, "the picked cluster was not selected again");
            }
        })
        .detach();
    }

    /// Wait for the pinned activation and discovery, then use the single-cluster row handler.
    pub(in crate::ui::workspace) fn finish_cross_cluster_problem(
        &mut self,
        moved: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        let Some(PendingProblem {
            object, slot, set, ..
        }) = self.home.opening_problem.as_ref()
        else {
            return false;
        };
        let cluster = object
            .cluster
            .as_deref()
            .expect("a problem row names its cluster");
        let current = self.cluster_summary(cluster, cx).is_some_and(|summary| {
            !summary.paused
                && summary.slot_binding() == *slot
                && summary.info.server == object.server
        });
        let active = self.cluster.as_deref() == Some(cluster);
        // Another set opened since the click is not the click's to close.
        let other_set = self
            .sets
            .running
            .as_ref()
            .is_some_and(|running| Some(running.list.entity_id()) != *set);
        // The cluster moves to one that is not the click's while its own activation, or an
        // earlier click's, is still out.
        let moved_away = moved && !active && self.home.activations_out == 0;
        if !current || other_set || moved_away {
            self.home.opening_problem = None;
            return false;
        }
        // An activation still out moves the cluster when it is answered: wait for the last.
        if self.home.activations_out > 0 {
            return false;
        }
        if !active
            || self
                .model
                .read(cx)
                .discovered(cluster)
                .is_none_or(|found| found.discovery.is_none())
        {
            return false;
        }
        // A discovery that could not vouch for every API group proves nothing about a kind it
        // lacks: the click waits for the next one, and is refused if that lacks it too.
        // A Helm release is no discovered kind: its tab opens whatever discovery holds.
        if object.kind != HELM_RELEASES_KIND
            && self.nav_entry(&object.kind, cx).is_none()
            && let Some(found) = self
                .model
                .read(cx)
                .discovered(cluster)
                .and_then(|found| found.discovery.clone())
            && !found.incomplete_groups.is_empty()
            && let Some(pending) = self.home.opening_problem.as_mut()
            && pending
                .partial
                .as_ref()
                .is_none_or(|seen| Arc::ptr_eq(seen, &found))
        {
            let epoch = pending.epoch;
            let first = pending.partial.is_none();
            pending.partial = Some(found);
            if first {
                self.give_up_on_partial_discovery(epoch, window, cx);
            }
            return false;
        }
        let object = self
            .home
            .opening_problem
            .take()
            .expect("checked above")
            .object;
        // An open set is left below, so the cluster's own rules decide, not what the set says of
        // its member.
        if let Err(error) = self.check_open_object_alone(&object, cx) {
            self.refuse(error.for_person(), cx);
            return true;
        }
        self.sidebar_cursor = object.cluster.clone();
        self.leave_home();
        self.list_in_front = false;
        if self.sets.is_open() {
            self.close_list(cx);
        }
        self.open_object(&object, window, cx);
        cx.notify();
        true
    }

    /// Bounds the wait for a fuller discovery: the click is refused when none came in time,
    /// instead of waiting silently for good. Moves on with the next navigation or click.
    fn give_up_on_partial_discovery(
        &mut self,
        epoch: u64,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.home._partial_wait = Some(cx.spawn_in(window, async move |this, cx| {
            cx.background_executor().timer(PARTIAL_DISCOVERY_WAIT).await;
            let _ = this.update_in(cx, |ws, window, cx| {
                let waiting = ws
                    .home
                    .opening_problem
                    .as_ref()
                    .is_some_and(|pending| pending.epoch == epoch && pending.partial.is_some());
                if !waiting {
                    return;
                }
                let pending = ws.home.opening_problem.take().expect("checked above");
                match ws.check_open_object_alone(&pending.object, cx) {
                    Err(error) => ws.refuse(error.for_person(), cx),
                    // The kind arrived without a change that said so: open it now.
                    Ok(()) => {
                        ws.home.opening_problem = Some(PendingProblem {
                            partial: None,
                            ..pending
                        });
                        ws.finish_cross_cluster_problem(false, window, cx);
                    }
                }
            });
        }));
    }
}
