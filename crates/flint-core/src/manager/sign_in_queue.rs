//! The sign-ins of several clusters kept watching, one after another, asked for at once from
//! Home (#1306).
//!
//! Every run goes by the rules of a single home card's Sign in (`member_sign_in.rs`): one start
//! of one cluster's program, sealed at the click over that cluster's definition, server and
//! program, within [`SIGN_IN_WINDOW`](super::member_sign_in) of the click, and checked against
//! the files right before the program starts. The queue only decides when each of them starts,
//! and which of them one click may ask for:
//!
//! - A click asks for the runs of clusters whose plugin runs are the same in every part
//!   ([`SharedCredential::execution`](crate::keep_watching::SharedCredential)), all named beside
//!   the button. Before a run no click asked for, the queue waits for one ([`SignInAsk`]).
//! - Every cluster gets a seal of its own when the queue starts, so what changes before its turn
//!   or its click is noticed. A seal without a click runs nothing.
//! - A click's window is not stretched: one whose cluster's turn comes too late is asked again.
//! - A change of the definition, server or program of any cluster in the queue ends all of it,
//!   also of one that signed in already.
//!
//! [`ClusterManager::pump_sign_ins`] compares what the queue holds with what stands after every
//! message, as `sync_keep_watching` does for the feeds.

use std::collections::VecDeque;
use std::sync::Arc;
use std::time::Instant;

use super::member_sign_in::{click_in_time, click_too_old};
use super::{ClusterId, ClusterManager};
use crate::cluster::SafeErrorText;
use crate::connection::policy::CredentialAccess;
use crate::handle::Event;
use crate::keep_watching::{
    KeepWatching, MAX_WATCHED_CLUSTERS, PluginConsent, SharedCredential, SignIn, SignInAsk,
    SignInQueueView, SignInResult, SignInTarget,
};

/// The queue on show, and what was last published of it.
#[derive(Default)]
pub(super) struct SignInQueues {
    current: Option<SignInQueue>,
    last_id: u64,
    shown: Option<Arc<SignInQueueView>>,
}

struct SignInQueue {
    id: u64,
    running: Option<Running>,
    waiting: VecDeque<Queued>,
    /// Those whose turn is over: a change of one still ends the queue.
    ran: Vec<Queued>,
    finished: Vec<(ClusterId, SignInResult)>,
    stopped: Option<String>,
}

impl SignInQueue {
    fn live(&self) -> bool {
        self.running.is_some() || !self.waiting.is_empty()
    }
}

struct Running {
    queued: Queued,
    /// Its kept connection's attempt, and what that runs under.
    attempt: u64,
    access: CredentialAccess,
    /// How it ended, where its feed being gone does not say ([`queued_connect_failed`]).
    ///
    /// [`queued_connect_failed`]: ClusterManager::queued_connect_failed
    ended: Option<SignInResult>,
}

impl Running {
    fn cluster(&self) -> &ClusterId {
        &self.queued.target.cluster
    }

    /// Whether its click ran out before its program started, behind another sign-in: nothing ran.
    fn ran_out_waiting(&self) -> bool {
        in_time(&self.queued).is_none() && !self.access.launched()
    }
}

struct Queued {
    target: SignInTarget,
    /// The count of the cluster's ended grants when the queue was asked for.
    revoked: u64,
    execution: u64,
    /// The command as a click is shown it.
    command: String,
    /// Made when the queue was asked for, over the definition and the program as they were then.
    /// It lets nothing run by itself: that takes `clicked`.
    seal: Arc<PluginConsent>,
    /// When the click that asked for this run was made, if one was.
    clicked: Option<Instant>,
}

/// Why a queued cluster does not sign in.
enum Refusal {
    /// What it was drawn with no longer stands: the whole queue ends.
    Changed(String),
    /// It needs no sign-in here now: the queue goes on without it.
    Passed(String),
}

impl ClusterManager {
    /// Starts a queue over `targets`, each with the count of its ended grants at the click, made
    /// at `clicked`: the consent for one run for each whose execution is the first one's.
    pub(super) fn start_sign_ins(
        &mut self,
        targets: Vec<(SignInTarget, u64)>,
        clicked: Instant,
    ) -> Result<(), String> {
        if self
            .sign_in_queue
            .current
            .as_ref()
            .is_some_and(SignInQueue::live)
        {
            return Err("Other clusters are still signing in. Stop them first.".to_owned());
        }
        // What the click covers is fixed by the target it named first, before any is passed over:
        // it never moves on to another run.
        let Some((first, _)) = targets.first() else {
            return Err("There is no cluster to sign in to.".to_owned());
        };
        let agreed = self.queued_definition(first)?.0.execution;
        let asked = click_in_time(clicked).ok_or_else(|| click_too_old(&first.cluster))?;
        let mut waiting: Vec<Queued> = Vec::new();
        let mut finished = Vec::new();
        for (target, revoked) in targets.into_iter().take(MAX_WATCHED_CLUSTERS) {
            if waiting.iter().any(|q| q.target.cluster == target.cluster) {
                continue;
            }
            let found = self.queued_refusal(&target, revoked).and_then(|found| {
                let unchecked = || Refusal::Passed("its sign-in command can't be checked".into());
                let shown = target.shown.ok_or_else(unchecked)?;
                let seal = self.seal_shown_plugin(&target.cluster, shown);
                Ok((found, seal.map_err(|_| unchecked())?))
            });
            let ((credential, command), seal) = match found {
                Ok(found) => found,
                Err(Refusal::Changed(why)) => return Err(why),
                Err(Refusal::Passed(why)) => {
                    finished.push((target.cluster, SignInResult::Skipped(why)));
                    continue;
                }
            };
            waiting.push(Queued {
                target,
                revoked,
                execution: credential.execution,
                command,
                seal: Arc::new(seal),
                clicked: (credential.execution == agreed).then_some(asked),
            });
        }
        if waiting.is_empty() {
            return Err("None of these clusters can sign in now.".to_owned());
        }
        // Runs one click can ask for come together, those of this click first.
        let order: Vec<u64> = std::iter::once(agreed)
            .chain(waiting.iter().map(|q| q.execution))
            .collect();
        waiting.sort_by_key(|q| order.iter().position(|execution| *execution == q.execution));
        self.sign_in_queue.last_id += 1;
        self.sign_in_queue.current = Some(SignInQueue {
            id: self.sign_in_queue.last_id,
            running: None,
            waiting: waiting.into(),
            ran: Vec::new(),
            finished,
            stopped: None,
        });
        self.pump_sign_ins();
        Ok(())
    }

    /// The click on what queue `queue` asks, if it still asks exactly that ([`SignInAsk`]).
    pub(super) fn allow_sign_ins(
        &mut self,
        queue: u64,
        targets: &[SignInTarget],
        clicked: Instant,
    ) -> Result<(), String> {
        let Some(current) = &mut self.sign_in_queue.current else {
            return Err("That sign-in was stopped.".to_owned());
        };
        let asked = next_ask(current)
            .filter(|ask| current.id == queue && ask.targets == targets)
            .ok_or("The sign-ins changed. Check them and try again.")?;
        let first = &asked.targets[0].cluster;
        let clicked = click_in_time(clicked).ok_or_else(|| click_too_old(first))?;
        let execution = current.waiting.front().map(|q| q.execution);
        for queued in &mut current.waiting {
            if Some(queued.execution) == execution {
                queued.clicked = Some(clicked);
            }
        }
        self.pump_sign_ins();
        Ok(())
    }

    /// Why `target` can't sign in from the queue now, or else its credential and command.
    /// `revoked`: the count of its ended grants when asked for.
    fn queued_refusal(
        &self,
        target: &SignInTarget,
        revoked: u64,
    ) -> Result<(SharedCredential, String), Refusal> {
        let id = target.cluster.as_str();
        let found = self.queued_definition(target).map_err(Refusal::Changed)?;
        let passed = |why: &str| Err(Refusal::Passed(why.to_owned()));
        if self.active.as_deref() == Some(id) {
            return passed("it is selected, and signs in as the selected cluster");
        }
        if self.members.contains_key(id) {
            return passed("it is in the open set, and signs in from the set view");
        }
        if self.kept_route(id).is_none()
            || !self.admitted(id)
            || self.kept_grants().revocations(id) != revoked
        {
            return passed("it was stopped");
        }
        let waiting = matches!(
            self.keep_status(id),
            KeepWatching::NeedsConfirming | KeepWatching::SignInNeeded
        );
        if !waiting || self.keep.has_feed(id) {
            return passed("it is not waiting for a sign-in");
        }
        Ok(found)
    }

    /// The credential and command of `target`, if everything it was drawn with still stands: its
    /// server, route, whole definition and plugin definition. Otherwise why not.
    fn queued_definition(
        &self,
        target: &SignInTarget,
    ) -> Result<(SharedCredential, String), String> {
        let id = target.cluster.as_str();
        let changed = || format!("\"{id}\" changed. Check its sign-in and try again.");
        let slot = self
            .cluster(id)
            .ok_or_else(|| format!("cluster \"{id}\" no longer exists"))?;
        if slot.info.server.as_deref() != Some(&target.server) {
            return Err(changed());
        }
        if let Some(why) = self.sign_in_changed(id, target.definition, false) {
            return Err(why);
        }
        // One no longer kept watching has no route: it is passed over, not changed.
        let route = self.kept_route(id);
        if route.is_some() && route != slot.info.grant_server().as_deref() {
            return Err(changed());
        }
        let sign_in = self.sign_in(id);
        let (SignIn::Plugin(definition), Some(key)) = (&*sign_in, self.keep.view_key()) else {
            return Err(changed());
        };
        if Some(key.name(definition)) != target.shown {
            return Err(changed());
        }
        Ok((key.credential(definition), definition.command.clone()))
    }

    /// Takes the queue as far as it goes now: notes how the running sign-in went, ends the queue
    /// if anything in it changed, and starts the next one a click still asks for.
    pub(super) fn pump_sign_ins(&mut self) {
        if let Some(mut queue) = self.sign_in_queue.current.take() {
            if !self.keep.quitting() {
                self.pump_queue(&mut queue);
            }
            self.sign_in_queue.current = Some(queue);
        }
        self.publish_sign_in_queue();
    }

    fn pump_queue(&mut self, queue: &mut SignInQueue) {
        // Files being read may define something else: nothing is judged or started meanwhile.
        if !queue.live() || !self.definitions_settled() {
            return;
        }
        if let Some(why) = self.queue_changed(queue) {
            self.end_queue(queue, why);
        }
        if let Some(running) = &queue.running {
            let Some(result) = self.queued_result(running) else {
                return;
            };
            let again = result == SignInResult::Failed
                && queue.stopped.is_none()
                && running.ran_out_waiting();
            if let Some(Running { queued, .. }) = queue.running.take() {
                if again {
                    queue.waiting.push_front(queued);
                } else {
                    queue.finished.push((queued.target.cluster.clone(), result));
                    queue.ran.push(queued);
                }
            }
        }
        while let Some(next) = queue.waiting.front() {
            match self.queued_refusal(&next.target, next.revoked) {
                Err(Refusal::Changed(why)) => return self.end_queue(queue, why),
                Err(Refusal::Passed(why)) => {
                    let cluster = next.target.cluster.clone();
                    queue.waiting.pop_front();
                    queue.finished.push((cluster, SignInResult::Skipped(why)));
                    continue;
                }
                Ok(_) => {}
            }
            let Some(asked) = in_time(next) else {
                // Waits for a click ([`next_ask`]).
                return;
            };
            let Some(next) = queue.waiting.pop_front() else {
                return;
            };
            let cluster = next.target.cluster.clone();
            if self.start_kept_once(&cluster, Arc::clone(&next.seal), asked, next.revoked)
                && let Some((attempt, access)) = self.kept_access(&cluster)
            {
                queue.running = Some(Running {
                    queued: next,
                    attempt,
                    access,
                    ended: None,
                });
                return;
            }
            let why = "it can't sign in now".to_owned();
            queue.finished.push((cluster, SignInResult::Skipped(why)));
        }
    }

    /// Why something in `queue` is no longer what its clicks were made on, if so.
    fn queue_changed(&self, queue: &SignInQueue) -> Option<String> {
        let running = queue.running.as_ref().map(|r| &r.queued);
        running
            .into_iter()
            .chain(&queue.waiting)
            .chain(&queue.ran)
            .find_map(|Queued { target, seal, .. }| {
                if let Err(why) = self.queued_definition(target) {
                    return Some(why);
                }
                // Ended for another program too, also by the check right before its program starts.
                let id = &target.cluster;
                let holds = matches!(
                    &*self.sign_in(id),
                    SignIn::Plugin(definition) if seal.holds(definition)
                );
                (!holds).then(|| format!("\"{id}\" changed. Check its sign-in and try again."))
            })
    }

    /// How `running` went, once it is over.
    fn queued_result(&self, running: &Running) -> Option<SignInResult> {
        let id = running.cluster().as_str();
        match self.kept_attempt(id) {
            Some((attempt, up)) if attempt == running.attempt => {
                up.then_some(SignInResult::SignedIn)
            }
            _ if self.active.as_deref() == Some(id) || self.members.contains_key(id) => {
                Some(SignInResult::Skipped("it was opened meanwhile".to_owned()))
            }
            _ if self.kept_route(id).is_none() => {
                Some(SignInResult::Skipped("it was stopped".to_owned()))
            }
            _ => Some(running.ended.clone().unwrap_or(SignInResult::Failed)),
        }
    }

    /// The connection `attempt` of `id` failed, which is no failed sign-in if the files being
    /// read again ended it (`interrupted`), or if its program ran and only reading the cluster
    /// failed (`unread`).
    pub(super) fn queued_connect_failed(
        &mut self,
        id: &str,
        attempt: u64,
        interrupted: bool,
        unread: Option<SafeErrorText>,
    ) {
        let queue = self.sign_in_queue.current.as_mut();
        let running = queue.and_then(|queue| queue.running.as_mut());
        if let Some(running) = running.filter(|r| r.cluster() == id && r.attempt == attempt) {
            running.ended = if interrupted {
                let why = "the kubeconfig was read again meanwhile";
                Some(SignInResult::Skipped(why.to_owned()))
            } else {
                unread.map(SignInResult::Unread)
            };
        }
    }

    /// Ends `queue` early: nothing waiting in it starts. The one signing in now is withdrawn,
    /// unless its program has started: then the queue still waits to say how it went.
    fn end_queue(&mut self, queue: &mut SignInQueue, why: String) {
        queue.waiting.clear();
        queue.stopped.get_or_insert(why);
        if let Some(running) = &queue.running
            && self.kept_attempt(running.cluster()).map(|(at, _)| at) == Some(running.attempt)
            && self.cancel_kept_sign_in(running.cluster()) == Some(true)
        {
            let skipped = SignInResult::Skipped("withdrawn before it started".to_owned());
            queue.finished.push((running.cluster().clone(), skipped));
            queue.running = None;
        }
    }

    /// Ends a live queue because of `why`, at once.
    pub(super) fn end_sign_in_queue(&mut self, why: String) {
        if let Some(mut queue) = self.sign_in_queue.current.take() {
            if queue.live() {
                self.end_queue(&mut queue, why);
            }
            self.sign_in_queue.current = Some(queue);
            self.publish_sign_in_queue();
        }
    }

    /// The person's Stop of queue `id`, or the Dismiss of one that is over.
    pub(super) fn close_sign_in_queue(&mut self, id: u64) {
        if self.sign_in_queue.current.as_ref().map(|queue| queue.id) != Some(id) {
            return;
        }
        if let Some(mut queue) = self.sign_in_queue.current.take() {
            self.end_queue(&mut queue, String::new());
        }
        self.publish_sign_in_queue();
        self.publish_keep_watching();
    }

    /// `id`'s Sign in was withdrawn before its program started: the queue goes on without it. Also
    /// one clicked on its own card while it waits here: its Cancel withdraws this click too.
    pub(super) fn queued_sign_in_canceled(&mut self, id: &str) {
        let Some(queue) = &mut self.sign_in_queue.current else {
            return;
        };
        let running = queue.running.take_if(|running| running.cluster() == id);
        let at = queue.waiting.iter().position(|q| q.target.cluster == id);
        let waiting = at.and_then(|at| queue.waiting.remove(at));
        if let Some(queued) = running.map(|running| running.queued).or(waiting) {
            let skipped = SignInResult::Skipped("canceled".to_owned());
            queue.finished.push((id.to_owned(), skipped));
            queue.ran.push(queued);
        }
    }

    pub(super) fn sign_in_queue_view(&self) -> Option<SignInQueueView> {
        let queue = self.sign_in_queue.current.as_ref()?;
        Some(SignInQueueView {
            id: queue.id,
            running: queue.running.as_ref().map(|r| r.cluster().clone()),
            waiting: queue
                .waiting
                .iter()
                .map(|q| q.target.cluster.clone())
                .collect(),
            asks: next_ask(queue),
            finished: queue.finished.clone(),
            stopped: queue.stopped.clone(),
        })
    }

    fn publish_sign_in_queue(&mut self) {
        let view = self.sign_in_queue_view();
        if view.as_ref() != self.sign_in_queue.shown.as_deref() {
            let view = view.map(Arc::new);
            self.sign_in_queue.shown.clone_from(&view);
            self.emit(Event::SignInQueueChanged(view));
        }
    }
}

/// When `queued`'s run was asked for, while that click is still in its window.
fn in_time(queued: &Queued) -> Option<Instant> {
    click_in_time(queued.clicked?)
}

/// What `queue` waits for a click on: the runs of its next cluster and of every other one whose
/// run is the same. `None` while one signs in, or while a click still asks for the next.
fn next_ask(queue: &SignInQueue) -> Option<SignInAsk> {
    let next = queue.waiting.front().filter(|_| queue.running.is_none())?;
    if in_time(next).is_some() {
        return None;
    }
    Some(SignInAsk {
        command: next.command.clone(),
        targets: queue
            .waiting
            .iter()
            .filter(|queued| queued.execution == next.execution)
            .map(|queued| queued.target.clone())
            .collect(),
        again: next.clicked.is_some(),
    })
}

#[cfg(test)]
#[path = "sign_in_queue_tests.rs"]
mod tests;
