//! The sign-ins of several clusters kept watching, one after another, asked for at once from
//! Home (#1306).
//!
//! Every run goes by the rules of a single home card's Sign in (`member_sign_in.rs`): one start
//! of one cluster's program, sealed at the click over that cluster's definition, server and
//! program, within the click's window ([`SignInClick`]), and checked against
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
//!   also of one that signed in already or was passed over. The files are read again for all of
//!   them right before each start, so a change counts before Flint is told of it.
//! - Stop holds from the click on ([`KeptGrants::stop_sign_ins`](super::KeptGrants)): whatever
//!   the manager is busy with, nothing starts after it.
//!
//! [`ClusterManager::pump_sign_ins`] compares what the queue holds with what stands after every
//! message, as `sync_keep_watching` does for the feeds.

use std::collections::VecDeque;
use std::sync::Arc;

use super::keep_watching::Sealed;
use super::member_sign_in::click_too_old;
use super::{ClusterId, ClusterManager};
use crate::cluster::SafeErrorText;
use crate::connection::policy::CredentialAccess;
use crate::handle::Event;
use crate::keep_watching::{
    KeepWatching, MAX_WATCHED_CLUSTERS, PluginConsent, SharedCredential, SignIn, SignInAsk,
    SignInQueueView, SignInResult, SignInTarget,
};
use crate::sign_in_click::SignInClick;

/// The queue on show, and what was last published of it.
#[derive(Default)]
pub(super) struct SignInQueues {
    current: Option<SignInQueue>,
    last_id: u64,
    shown: Option<Arc<SignInQueueView>>,
}

/// What a queue signs its clusters in for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum QueueFor {
    /// Their watching connections, from Home.
    Watching,
    /// Their own slots, for a fleet run (`fleet_connect.rs`), which shows where they stand: it is
    /// not on show as Home's queue, and never waits for a click. A cluster its click does not
    /// reach in time is passed over, and asks again there.
    Fleet,
}

struct SignInQueue {
    id: u64,
    signs_in: QueueFor,
    running: Option<Running>,
    waiting: VecDeque<Queued>,
    /// Those whose turn is over, the ones passed over included: a change of one still ends the
    /// queue.
    ran: Vec<Queued>,
    finished: Vec<(ClusterId, SignInResult)>,
    stopped: Option<String>,
}

impl SignInQueue {
    fn live(&self) -> bool {
        self.running.is_some() || !self.waiting.is_empty()
    }

    /// `queued`'s turn is over, with `result`.
    fn finish(&mut self, queued: Queued, result: SignInResult) {
        self.finished.push((queued.target.cluster.clone(), result));
        self.ran.push(queued);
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
    clicked: Option<SignInClick>,
}

/// What the run of one cluster of a queue goes by beyond its own click and seal.
pub(super) struct QueuedRun {
    pub queue: u64,
    /// Every other cluster of the queue, whatever became of it: the run starts only if none of
    /// them changed.
    pub others: Sealed,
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
        clicked: SignInClick,
    ) -> Result<(), String> {
        self.start_sign_in_queue(targets, clicked, QueueFor::Watching)
    }

    /// [`Self::start_sign_ins`], for `signs_in`. A fleet run's click covers every target or none:
    /// it is refused if one of their runs differs.
    pub(super) fn start_sign_in_queue(
        &mut self,
        targets: Vec<(SignInTarget, u64)>,
        clicked: SignInClick,
        signs_in: QueueFor,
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
        if !clicked.in_time() {
            return Err(click_too_old(&first.cluster));
        }
        let mut waiting: Vec<Queued> = Vec::new();
        let mut ran: Vec<Queued> = Vec::new();
        let mut finished = Vec::new();
        for (target, revoked) in targets.into_iter().take(MAX_WATCHED_CLUSTERS) {
            let listed = |q: &Queued| q.target.cluster == target.cluster;
            if waiting.iter().any(listed) || ran.iter().any(listed) {
                continue;
            }
            let (credential, command) = self.queued_definition(&target)?;
            if signs_in == QueueFor::Fleet && credential.execution != agreed {
                return Err(
                    "These clusters sign in with different commands. Sign in to each.".to_owned(),
                );
            }
            // One passed over is sealed too: a change of it still ends the queue.
            let seal = target
                .shown
                .and_then(|shown| self.seal_shown_plugin(&target.cluster, shown).ok())
                .ok_or_else(|| {
                    let id = &target.cluster;
                    format!("\"{id}\": its sign-in command can't be checked.")
                })?;
            let refusal = self.queued_refusal(signs_in, &target, revoked);
            let queued = Queued {
                target,
                revoked,
                execution: credential.execution,
                command,
                seal: Arc::new(seal),
                clicked: (credential.execution == agreed).then_some(clicked),
            };
            match refusal {
                Ok(()) => waiting.push(queued),
                Err(Refusal::Changed(why)) => return Err(why),
                Err(Refusal::Passed(why)) => {
                    let cluster = queued.target.cluster.clone();
                    self.say_skipped(signs_in, &cluster, &why);
                    finished.push((cluster, SignInResult::Skipped(why)));
                    ran.push(queued);
                }
            }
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
            signs_in,
            running: None,
            waiting: waiting.into(),
            ran,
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
        clicked: SignInClick,
    ) -> Result<(), String> {
        let Some(current) = &mut self.sign_in_queue.current else {
            return Err("That sign-in was stopped.".to_owned());
        };
        let asked = next_ask(current)
            .filter(|ask| current.id == queue && ask.targets == targets)
            .ok_or("The sign-ins changed. Check them and try again.")?;
        let first = &asked.targets[0].cluster;
        if !clicked.in_time() {
            return Err(click_too_old(first));
        }
        let execution = current.waiting.front().map(|q| q.execution);
        for queued in &mut current.waiting {
            if Some(queued.execution) == execution {
                queued.clicked = Some(clicked);
            }
        }
        self.pump_sign_ins();
        Ok(())
    }

    /// Why `target` can't sign in from the queue now, if so. `revoked`: the count of its ended
    /// grants when asked for.
    fn queued_refusal(
        &self,
        signs_in: QueueFor,
        target: &SignInTarget,
        revoked: u64,
    ) -> Result<(), Refusal> {
        let id = target.cluster.as_str();
        self.queued_definition(target).map_err(Refusal::Changed)?;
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
        let waiting = match signs_in {
            QueueFor::Watching => {
                matches!(
                    self.keep_status(id),
                    KeepWatching::NeedsConfirming | KeepWatching::SignInNeeded
                ) && !self.keep.has_feed(id)
            }
            QueueFor::Fleet => self.fleet_waits_for_sign_in(id),
        };
        if !waiting {
            return passed("it is not waiting for a sign-in");
        }
        Ok(())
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
        if !queue.live() {
            return;
        }
        if self.kept_grants().sign_ins_stopped(queue.id) {
            self.end_queue(queue, String::new());
        }
        // Files being read may define something else: nothing is judged or started meanwhile.
        if !self.definitions_settled() {
            return;
        }
        if let Some(why) = self.queue_changed(queue) {
            self.end_queue(queue, why);
        }
        if let Some(running) = &queue.running {
            let Some(result) = self.queued_result(queue.signs_in, running) else {
                return;
            };
            let again = queue.stopped.is_none() && running.ran_out_waiting();
            if let Some(Running { queued, .. }) = queue.running.take() {
                if again {
                    queue.waiting.push_front(queued);
                } else {
                    queue.finish(queued, result);
                }
            }
        }
        // All of them, not just the next: what is asked for names only those still to sign in.
        for queued in std::mem::take(&mut queue.waiting) {
            match self.queued_refusal(queue.signs_in, &queued.target, queued.revoked) {
                Ok(()) => queue.waiting.push_back(queued),
                Err(Refusal::Passed(why)) => {
                    self.say_skipped(queue.signs_in, &queued.target.cluster, &why);
                    queue.finish(queued, SignInResult::Skipped(why));
                }
                Err(Refusal::Changed(why)) => return self.end_queue(queue, why),
            }
        }
        // `None` waits for a click ([`next_ask`]).
        while let Some(asked) = queue.waiting.front().and_then(in_time) {
            let Some(next) = queue.waiting.pop_front() else {
                return;
            };
            let cluster = next.target.cluster.clone();
            let run = QueuedRun {
                queue: queue.id,
                others: queue
                    .waiting
                    .iter()
                    .chain(&queue.ran)
                    .map(|q| (q.target.cluster.clone(), Arc::clone(&q.seal)))
                    .collect(),
            };
            let seal = Arc::clone(&next.seal);
            let started = match queue.signs_in {
                QueueFor::Watching => self
                    .start_kept_once(&cluster, seal, asked, next.revoked, Some(run))
                    .then(|| self.kept_access(&cluster))
                    .flatten(),
                QueueFor::Fleet => {
                    self.start_fleet_sign_in(&cluster, seal, asked, next.revoked, run)
                }
            };
            if let Some((attempt, access)) = started {
                queue.running = Some(Running {
                    queued: next,
                    attempt,
                    access,
                    ended: None,
                });
                return;
            }
            let why = match queue.signs_in {
                QueueFor::Watching => "it can't sign in now",
                QueueFor::Fleet => self.fleet_sign_in_blocked(&cluster),
            };
            self.say_skipped(queue.signs_in, &cluster, why);
            queue.finish(next, SignInResult::Skipped(why.to_owned()));
        }
        if queue.signs_in == QueueFor::Fleet {
            for queued in std::mem::take(&mut queue.waiting) {
                let why = click_too_old(&queued.target.cluster);
                self.say_skipped(queue.signs_in, &queued.target.cluster, &why);
                queue.finish(queued, SignInResult::Skipped(why));
            }
        }
    }

    /// Tells the fleet action why `id`'s turn passed: its queue is shown nowhere else.
    fn say_skipped(&mut self, signs_in: QueueFor, id: &str, why: &str) {
        if signs_in == QueueFor::Fleet && !why.is_empty() {
            self.fleet_sign_in_skipped(id, why);
        }
    }

    /// Whether a fleet run's queue still has `id` to sign in.
    pub(super) fn fleet_queue_has(&self, id: &str) -> bool {
        self.sign_in_queue.current.as_ref().is_some_and(|queue| {
            queue.signs_in == QueueFor::Fleet
                && queue.waiting.iter().any(|q| q.target.cluster == id)
        })
    }

    /// Takes `id` out of a fleet run's queue, waiting or running: the click on it is withdrawn,
    /// and the queue goes on with the others.
    pub(super) fn leave_fleet_queue(&mut self, id: &str) {
        let queue = self.sign_in_queue.current.as_ref();
        if queue.is_some_and(|queue| queue.signs_in == QueueFor::Fleet) {
            self.queued_sign_in_canceled(id);
        }
    }

    /// Ends a fleet run's queue with that run: nothing waiting in it starts.
    pub(super) fn close_fleet_queue(&mut self) {
        let fleets = |queue: &mut SignInQueue| queue.signs_in == QueueFor::Fleet;
        if let Some(mut queue) = self.sign_in_queue.current.take_if(fleets) {
            self.end_queue(&mut queue, String::new());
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

    /// Whether `running`'s connection is up, or `None` once it is gone.
    fn queued_attempt_up(&self, signs_in: QueueFor, running: &Running) -> Option<bool> {
        let id = running.cluster();
        match signs_in {
            QueueFor::Watching => self
                .kept_attempt(id)
                .filter(|(attempt, _)| *attempt == running.attempt)
                .map(|(_, up)| up),
            QueueFor::Fleet => self.fleet_attempt_up(id, running.attempt),
        }
    }

    /// How `running` went, once it is over.
    fn queued_result(&self, signs_in: QueueFor, running: &Running) -> Option<SignInResult> {
        let id = running.cluster().as_str();
        match self.queued_attempt_up(signs_in, running) {
            Some(up) => up.then_some(SignInResult::SignedIn),
            _ if self.active.as_deref() == Some(id) || self.members.contains_key(id) => {
                Some(SignInResult::Skipped("it was opened meanwhile".to_owned()))
            }
            _ if self.kept_route(id).is_none() => {
                Some(SignInResult::Skipped("it was stopped".to_owned()))
            }
            _ if !running.access.launched() => Some(SignInResult::Skipped(
                "its sign-in did not start".to_owned(),
            )),
            // Its feed was dropped with its definition.
            _ if self.queued_definition(&running.queued.target).is_err() => {
                Some(SignInResult::Skipped("it changed meanwhile".to_owned()))
            }
            _ => Some(running.ended.clone().unwrap_or(SignInResult::Failed)),
        }
    }

    /// The connection `attempt` of `id` failed, which is no failed sign-in if the files being
    /// read again ended it (`interrupted`), or if its program ran and only reading the cluster
    /// failed with the credential it gave (`unread`).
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
            if interrupted {
                running.ended = Some(read_again());
            } else if let Some(why) = unread {
                running.ended = Some(SignInResult::Unread(why));
            }
        }
    }

    /// Ends `queue` early: nothing waiting in it starts. The one signing in now is withdrawn,
    /// unless its program has started: then the queue still waits to say how it went.
    fn end_queue(&mut self, queue: &mut SignInQueue, why: String) {
        for queued in queue.waiting.drain(..) {
            self.say_skipped(queue.signs_in, &queued.target.cluster, &why);
        }
        let stopped = queue.stopped.get_or_insert(why).clone();
        let withdrawn = queue.running.as_ref().is_some_and(|running| {
            let id = running.cluster();
            self.queued_attempt_up(queue.signs_in, running).is_some()
                && match queue.signs_in {
                    QueueFor::Watching => self.cancel_kept_sign_in(id) == Some(true),
                    QueueFor::Fleet => self.withdraw_fleet_sign_in(id, running.attempt),
                }
        });
        if withdrawn {
            let skipped = SignInResult::Skipped("withdrawn before it started".to_owned());
            if let Some(running) = queue.running.take() {
                self.say_skipped(queue.signs_in, running.cluster(), &stopped);
                queue.finish(running.queued, skipped);
            }
        }
    }

    /// Ends a live queue because of `why`, at once.
    pub(super) fn end_sign_in_queue(&mut self, why: String) {
        if let Some(mut queue) = self.sign_in_queue.current.take() {
            if queue.live() {
                // Its plugin may be ended with this.
                if let Some(running) = &mut queue.running {
                    running.ended.get_or_insert_with(read_again);
                }
                self.end_queue(&mut queue, why);
            }
            self.sign_in_queue.current = Some(queue);
            self.publish_sign_in_queue();
        }
    }

    /// The person's Stop of queue `id`, or the Dismiss of one that is over.
    pub(super) fn close_sign_in_queue(&mut self, id: u64) {
        if let Some(mut queue) = self.sign_in_queue.current.take_if(|queue| queue.id == id) {
            self.end_queue(&mut queue, String::new());
        }
        self.kept_grants().stop_handled(id);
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
            queue.finish(queued, SignInResult::Skipped("canceled".to_owned()));
        }
    }

    pub(super) fn sign_in_queue_view(&self) -> Option<SignInQueueView> {
        let queue = self
            .sign_in_queue
            .current
            .as_ref()
            .filter(|queue| queue.signs_in == QueueFor::Watching)?;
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

/// The result of a sign-in whose plugin ended because Flint read the kubeconfig again.
fn read_again() -> SignInResult {
    SignInResult::Skipped("the kubeconfig was read again meanwhile".to_owned())
}

/// When `queued`'s run was asked for, while that click is still in its window.
fn in_time(queued: &Queued) -> Option<SignInClick> {
    queued.clicked.filter(SignInClick::in_time)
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
