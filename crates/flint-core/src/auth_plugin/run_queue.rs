//! The app's queue for exec plugin runs (`docs/adr/0022-several-cloud-logins-at-once.md`).
//!
//! **Unattended runs** are refreshes and sign-ins under a cluster's keep-watching consent, which
//! nobody watches. One `aws`, `gcloud` or `kubelogin` binary serves every context of its cloud and
//! shares a cache between them, and launch or a network change asks every kept cluster for a token
//! at once. So runs of one resolved program take turns across every connection of the app, and at
//! most [`AT_ONCE`] unattended runs of any programs go at once.
//!
//! **Prompting runs** are a selection's sign-in and a Sign in click's run: someone is there, so
//! their program may open a browser. One app-wide sign-in slot admits one of them at a time
//! ([`RunQueue::reserve`]). A prompting run waiting for the slot goes ahead of every queued
//! unattended run: none starts while one waits or holds the slot, since an unattended run may
//! open a browser too. It still waits for the unattended runs already going, which their own
//! deadline bounds, so a prompting run never runs beside any other run.
//!
//! The queue only delays a run: whoever waits still checks its access and consent after its turn
//! comes, right before the program starts. Dropping the wait (the access ended, the deadline
//! passed, a Cancel) leaves the queue at once, and dropping a [`Turn`] or a [`SignInHold`] lets
//! the next run go.

use std::collections::{BTreeMap, VecDeque};
use std::path::PathBuf;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use tokio::sync::{oneshot, watch};

use crate::cluster::ClusterId;
use crate::handle::SignInWait;

/// How long an unattended run may take, its time in the queue included. A plugin still running
/// then most likely waits for a person, on a browser login nobody sees.
pub(crate) const UNATTENDED_DEADLINE: Duration = crate::keep_watching::BACKGROUND_SIGN_IN_DEADLINE;

/// The most unattended runs of any programs that go at once.
pub(crate) const AT_ONCE: usize = 2;

/// What each cluster waiting for the sign-in slot waits for: the one signing in now, or the
/// unattended runs already going.
pub(crate) type SignInWaits = BTreeMap<ClusterId, SignInWait>;

/// The queue every plugin run of one app waits in. Clones share it.
#[derive(Clone)]
pub(crate) struct RunQueue {
    lanes: Arc<Mutex<Lanes>>,
    /// [`SignInWaits`], as of the last change.
    waits: Arc<watch::Sender<SignInWaits>>,
}

impl Default for RunQueue {
    fn default() -> Self {
        RunQueue {
            lanes: Arc::default(),
            waits: Arc::new(watch::channel(SignInWaits::new()).0),
        }
    }
}

#[derive(Default)]
struct Lanes {
    /// The programs of the unattended runs going now: at most one run of each.
    running: Vec<PathBuf>,
    /// Unattended runs, in the order they asked.
    waiting: VecDeque<Waiter>,
    next_ticket: u64,
    /// The prompting run holding the sign-in slot: its ticket and cluster.
    signing_in: Option<(u64, ClusterId)>,
    /// Prompting runs waiting for the slot, in the order they asked.
    prompting: VecDeque<Prompting>,
}

struct Waiter {
    ticket: u64,
    program: PathBuf,
    turn: oneshot::Sender<Turn>,
}

struct Prompting {
    ticket: u64,
    cluster: ClusterId,
    hold: oneshot::Sender<SignInHold>,
}

/// An unattended run's turn: `program` counts as running until this is dropped.
#[must_use]
pub(crate) struct Turn {
    queue: RunQueue,
    program: PathBuf,
}

impl Drop for Turn {
    fn drop(&mut self) {
        let untaken = {
            let mut lanes = self.queue.lanes();
            if let Some(at) = lanes.running.iter().position(|p| *p == self.program) {
                lanes.running.swap_remove(at);
            }
            self.queue.dispatch(&mut lanes)
        };
        // Outside the lock: a turn nobody took releases itself on drop.
        drop(untaken);
    }
}

/// A prompting run's hold of the sign-in slot: no other prompting run and no unattended run
/// starts while it is alive.
#[must_use]
pub(crate) struct SignInHold {
    queue: RunQueue,
    ticket: u64,
}

impl Drop for SignInHold {
    fn drop(&mut self) {
        let untaken = {
            let mut lanes = self.queue.lanes();
            if lanes
                .signing_in
                .as_ref()
                .is_some_and(|(ticket, _)| *ticket == self.ticket)
            {
                lanes.signing_in = None;
            }
            self.queue.dispatch(&mut lanes)
        };
        drop(untaken);
    }
}

/// Turns and holds handed to waits that had already left: dropped once the lock is released,
/// which hands them on.
#[derive(Default)]
struct Untaken {
    turns: Vec<Turn>,
    holds: Vec<SignInHold>,
}

/// A prompting run's place in the line for the sign-in slot ([`RunQueue::reserve`]).
pub(crate) struct Reservation {
    receiver: oneshot::Receiver<SignInHold>,
    place: Place,
}

impl Reservation {
    /// Waits for the slot. Cancel-safe: dropping the future leaves the line, and a slot given meanwhile goes to the next.
    pub(crate) async fn hold(self) -> SignInHold {
        let Reservation { receiver, place } = self;
        let hold = receiver.await;
        drop(place);
        match hold {
            Ok(hold) => hold,
            // As for `turn`: this does not happen, and if it did, nothing starts.
            Err(_) => std::future::pending().await,
        }
    }
}

/// A place in the queue: dropped before its turn came, it leaves the queue.
struct Place {
    queue: RunQueue,
    ticket: u64,
}

impl Drop for Place {
    fn drop(&mut self) {
        let untaken = {
            let mut lanes = self.queue.lanes();
            lanes.waiting.retain(|waiter| waiter.ticket != self.ticket);
            let before = lanes.prompting.len();
            lanes
                .prompting
                .retain(|waiter| waiter.ticket != self.ticket);
            // A prompting run that stops waiting may free the unattended runs it held back.
            if lanes.prompting.len() == before {
                Untaken::default()
            } else {
                self.queue.dispatch(&mut lanes)
            }
        };
        drop(untaken);
    }
}

impl RunQueue {
    fn lanes(&self) -> MutexGuard<'_, Lanes> {
        self.lanes
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Hands out what may start now, then publishes who waits for whom. Prompting runs first:
    /// the oldest one waiting gets the slot once it is free and no unattended run is going.
    /// Unattended runs start only while no prompting run waits for or holds the slot, oldest
    /// first, but a run of a program that is free may pass an older one waiting for its own.
    fn dispatch(&self, lanes: &mut Lanes) -> Untaken {
        let mut untaken = Untaken::default();
        if lanes.signing_in.is_none()
            && lanes.running.is_empty()
            && let Some(waiter) = lanes.prompting.pop_front()
        {
            lanes.signing_in = Some((waiter.ticket, waiter.cluster));
            let hold = SignInHold {
                queue: self.clone(),
                ticket: waiter.ticket,
            };
            // A wait that left meanwhile: its hold's drop, once the lock is released, frees the
            // slot for the next.
            if let Err(hold) = waiter.hold.send(hold) {
                untaken.holds.push(hold);
            }
        }
        if lanes.signing_in.is_none() && lanes.prompting.is_empty() {
            let mut at = 0;
            while at < lanes.waiting.len() && lanes.running.len() < AT_ONCE {
                if lanes.running.contains(&lanes.waiting[at].program) {
                    at += 1;
                    continue;
                }
                let Some(waiter) = lanes.waiting.remove(at) else {
                    break;
                };
                lanes.running.push(waiter.program.clone());
                let turn = Turn {
                    queue: self.clone(),
                    program: waiter.program,
                };
                if let Err(turn) = waiter.turn.send(turn) {
                    untaken.turns.push(turn);
                }
            }
        }
        self.publish(lanes);
        untaken
    }

    /// Publishes [`SignInWaits`] if they changed. Every prompting run waiting is shown, one of
    /// the cluster signing in now (a refresh behind its own sign-in) too.
    fn publish(&self, lanes: &Lanes) {
        let waits_for = match &lanes.signing_in {
            Some((_, holder)) => SignInWait::Behind(holder.clone()),
            None => SignInWait::Background,
        };
        let waits: SignInWaits = lanes
            .prompting
            .iter()
            .map(|waiter| (waiter.cluster.clone(), waits_for.clone()))
            .collect();
        self.waits.send_if_modified(|shown| {
            let changed = *shown != waits;
            if changed {
                *shown = waits;
            }
            changed
        });
    }

    /// Waits for `program`'s turn: no other run of it going, fewer than [`AT_ONCE`] runs going,
    /// and no prompting run waiting for or holding the sign-in slot. Turns come oldest first, but
    /// a run of a program that is free may pass an older one waiting for its own program.
    /// Cancel-safe: dropping the future leaves the queue, and a turn given meanwhile goes to the
    /// next.
    pub(crate) async fn turn(&self, program: PathBuf) -> Turn {
        let (sender, receiver) = oneshot::channel();
        let (place, untaken) = {
            let mut lanes = self.lanes();
            let ticket = lanes.next_ticket;
            lanes.next_ticket += 1;
            lanes.waiting.push_back(Waiter {
                ticket,
                program,
                turn: sender,
            });
            let place = Place {
                queue: self.clone(),
                ticket,
            };
            (place, self.dispatch(&mut lanes))
        };
        drop(untaken);
        let turn = receiver.await;
        drop(place);
        match turn {
            Ok(turn) => turn,
            // Each waiter is sent its turn before it leaves the queue, so this does not happen;
            // if it did, nothing starts, and the run's deadline ends the wait.
            Err(_) => std::future::pending().await,
        }
    }

    /// Waits for the sign-in slot, for a prompting run of `cluster`: no other prompting run
    /// holding it or asking before, and no unattended run going. From the moment it asks, no
    /// unattended run starts. Cancel-safe: dropping the future leaves the queue, and a slot given
    /// meanwhile goes to the next. The slot is held until the result is dropped.
    #[cfg(test)]
    pub(crate) async fn sign_in(&self, cluster: ClusterId) -> SignInHold {
        self.reserve(cluster).hold().await
    }

    /// A place in the line for the sign-in slot, for a prompting run of `cluster`, taken now:
    /// from now on no unattended run starts ahead of it, while its caller still prepares. Its
    /// [`Reservation::hold`] waits for the slot; dropping it leaves the line, and a slot given
    /// meanwhile goes to the next.
    pub(crate) fn reserve(&self, cluster: ClusterId) -> Reservation {
        let (sender, receiver) = oneshot::channel();
        let (place, untaken) = {
            let mut lanes = self.lanes();
            let ticket = lanes.next_ticket;
            lanes.next_ticket += 1;
            lanes.prompting.push_back(Prompting {
                ticket,
                cluster,
                hold: sender,
            });
            let place = Place {
                queue: self.clone(),
                ticket,
            };
            (place, self.dispatch(&mut lanes))
        };
        drop(untaken);
        Reservation { receiver, place }
    }

    /// Who waits for whom to sign in, now and as it changes.
    pub(crate) fn sign_in_waits(&self) -> watch::Receiver<SignInWaits> {
        self.waits.subscribe()
    }

    /// How many unattended runs are going and waiting now.
    #[cfg(any(test, feature = "test-support"))]
    pub(crate) fn counts(&self) -> (usize, usize) {
        let lanes = self.lanes();
        (lanes.running.len(), lanes.waiting.len())
    }
}

/// How long the runs of one access have spent waiting for the sign-in slot, which the time they
/// are bounded by leaves out ([`timeout_excluding_waits`]). Clones share it.
#[derive(Clone, Default)]
pub(crate) struct SlotWaits(Arc<Mutex<WaitClock>>);

#[derive(Default)]
struct WaitClock {
    /// Waits that ended.
    waited: Duration,
    /// Waits going now, and since when one has been.
    waiting: usize,
    since: Option<tokio::time::Instant>,
}

impl SlotWaits {
    fn clock(&self) -> MutexGuard<'_, WaitClock> {
        self.0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// All the time spent waiting, the wait going now included.
    fn total(&self) -> Duration {
        let clock = self.clock();
        clock.waited + clock.since.map_or(Duration::ZERO, |since| since.elapsed())
    }

    /// Counts a wait from now until the result is dropped.
    pub(crate) fn waiting(&self) -> Waiting {
        let mut clock = self.clock();
        clock.waiting += 1;
        if clock.since.is_none() {
            clock.since = Some(tokio::time::Instant::now());
        }
        Waiting(self.clone())
    }
}

/// A wait for the sign-in slot, counted in [`SlotWaits`] until dropped.
pub(crate) struct Waiting(SlotWaits);

impl Drop for Waiting {
    fn drop(&mut self) {
        let mut clock = self.0.clock();
        clock.waiting = clock.waiting.saturating_sub(1);
        if clock.waiting == 0
            && let Some(since) = clock.since.take()
        {
            clock.waited += since.elapsed();
        }
    }
}

/// `running`, ended once it has taken `timeout` beyond the time `waits` count from now on: a
/// prompting run's wait for the sign-in slot does not use up the time its connection or refresh
/// has, so once it starts it has all of it. `None` if it ran out of time.
pub(crate) async fn timeout_excluding_waits<F: Future>(
    waits: &SlotWaits,
    timeout: Duration,
    running: F,
) -> Option<F::Output> {
    let start = tokio::time::Instant::now();
    let before = waits.total();
    let deadline = || start + timeout + waits.total().saturating_sub(before);
    tokio::pin!(running);
    loop {
        if let Ok(output) = tokio::time::timeout_at(deadline(), running.as_mut()).await {
            return Some(output);
        }
        if tokio::time::Instant::now() >= deadline() {
            return None;
        }
    }
}

#[cfg(test)]
mod tests {
    use futures::FutureExt as _;

    use super::*;

    fn program(name: &str) -> PathBuf {
        PathBuf::from(format!("/bin/{name}"))
    }

    #[tokio::test]
    async fn runs_of_one_program_take_turns() {
        let queue = RunQueue::default();
        let first = queue.turn(program("aws")).await;
        let second = queue.turn(program("aws"));
        tokio::pin!(second);
        assert!(second.as_mut().now_or_never().is_none(), "aws is running");
        assert_eq!(queue.counts(), (1, 1));
        drop(first);
        let _second = second
            .now_or_never()
            .expect("its turn once the first ended");
        assert_eq!(queue.counts(), (1, 0));
    }

    #[tokio::test]
    async fn at_most_two_runs_go_at_once() {
        let queue = RunQueue::default();
        let aws = queue.turn(program("aws")).await;
        let _gcloud = queue.turn(program("gcloud")).await;
        let third = queue.turn(program("kubelogin"));
        tokio::pin!(third);
        assert!(third.as_mut().now_or_never().is_none());
        assert_eq!(queue.counts(), (AT_ONCE, 1));
        drop(aws);
        let _third = third.now_or_never().expect("a run ended");
    }

    #[tokio::test]
    async fn a_free_program_passes_one_waiting_for_its_own() {
        let queue = RunQueue::default();
        let aws = queue.turn(program("aws")).await;
        let second_aws = queue.turn(program("aws"));
        let gcloud = queue.turn(program("gcloud"));
        tokio::pin!(second_aws, gcloud);
        assert!(second_aws.as_mut().now_or_never().is_none());
        let gcloud = gcloud
            .now_or_never()
            .expect("gcloud is free, and one place is");
        // Both places taken now: the second aws run waits for a place as well as for aws.
        drop(aws);
        assert!(second_aws.as_mut().now_or_never().is_some());
        drop(gcloud);
    }

    #[tokio::test]
    async fn a_dropped_wait_leaves_the_queue() {
        let queue = RunQueue::default();
        let first = queue.turn(program("aws")).await;
        {
            let ended = queue.turn(program("aws"));
            tokio::pin!(ended);
            assert!(ended.as_mut().now_or_never().is_none());
            assert_eq!(queue.counts(), (1, 1));
        }
        assert_eq!(queue.counts(), (1, 0), "an ended access waits no more");
        drop(first);
        assert_eq!(queue.counts(), (0, 0), "and is not started");
        let _next = queue
            .turn(program("aws"))
            .now_or_never()
            .expect("the program is free again");
    }

    #[tokio::test]
    async fn no_run_starts_while_the_sign_in_slot_is_held() {
        let queue = RunQueue::default();
        let hold = queue.sign_in("a".into()).await;
        let waiting = queue.turn(program("aws"));
        tokio::pin!(waiting);
        assert!(waiting.as_mut().now_or_never().is_none());
        drop(hold);
        let _turn = waiting.now_or_never().expect("the slot is free");
    }

    #[tokio::test]
    async fn one_prompting_run_holds_the_slot_at_a_time() {
        let queue = RunQueue::default();
        let first = queue.sign_in("a".into()).await;
        let second = queue.sign_in("b".into());
        tokio::pin!(second);
        assert!(second.as_mut().now_or_never().is_none(), "a is signing in");
        drop(first);
        let _second = second.now_or_never().expect("the slot is free");
    }

    #[tokio::test]
    async fn a_prompting_run_goes_ahead_of_queued_unattended_runs() {
        let queue = RunQueue::default();
        let aws = queue.turn(program("aws")).await;
        let second_aws = queue.turn(program("aws"));
        tokio::pin!(second_aws);
        assert!(second_aws.as_mut().now_or_never().is_none());
        let prompting = queue.sign_in("a".into());
        tokio::pin!(prompting);
        assert!(
            prompting.as_mut().now_or_never().is_none(),
            "it waits for the unattended run going"
        );
        let gcloud = queue.turn(program("gcloud"));
        tokio::pin!(gcloud);
        assert!(
            gcloud.as_mut().now_or_never().is_none(),
            "nothing new starts while a prompting run waits"
        );
        drop(aws);
        assert!(
            second_aws.as_mut().now_or_never().is_none(),
            "the queued unattended run stays behind it"
        );
        let hold = prompting.now_or_never().expect("its turn comes first");
        assert!(gcloud.as_mut().now_or_never().is_none());
        drop(hold);
        assert!(second_aws.now_or_never().is_some());
        assert!(gcloud.now_or_never().is_some());
    }

    #[tokio::test]
    async fn a_cancelled_wait_for_the_slot_leaves_it() {
        let queue = RunQueue::default();
        let first = queue.sign_in("a".into()).await;
        let mut waits = queue.sign_in_waits();
        {
            let cancelled = queue.sign_in("b".into());
            tokio::pin!(cancelled);
            assert!(cancelled.as_mut().now_or_never().is_none());
            assert_eq!(
                *waits.borrow_and_update(),
                behind(&[("b", "a")]),
                "b waits for the sign-in of a"
            );
        }
        assert!(
            waits.borrow_and_update().is_empty(),
            "the Cancel ended b's wait"
        );
        drop(first);
        let unattended = queue.turn(program("aws")).now_or_never();
        assert!(unattended.is_some(), "nobody is left waiting for the slot");
        drop(unattended);
        let _next = queue
            .sign_in("c".into())
            .now_or_never()
            .expect("b holds no slot");
    }

    #[tokio::test]
    async fn the_waits_name_who_is_signing_in() {
        let queue = RunQueue::default();
        let waits = queue.sign_in_waits();
        let first = queue.sign_in("a".into()).await;
        assert!(waits.borrow().is_empty());
        let second = queue.sign_in("b".into());
        let third = queue.sign_in("c".into());
        tokio::pin!(second, third);
        assert!(second.as_mut().now_or_never().is_none());
        assert!(third.as_mut().now_or_never().is_none());
        assert_eq!(*waits.borrow(), behind(&[("b", "a"), ("c", "a")]));
        drop(first);
        let second = second.now_or_never().expect("b asked first");
        assert_eq!(*waits.borrow(), behind(&[("c", "b")]));
        drop(second);
        let _third = third.now_or_never().expect("c is next");
        assert!(waits.borrow().is_empty());
    }

    // A prompting run that waits only for unattended runs going says so, and a cluster's run
    // behind its own sign-in is shown too.
    #[tokio::test]
    async fn the_waits_show_background_runs_and_a_clusters_own_sign_in() {
        let queue = RunQueue::default();
        let waits = queue.sign_in_waits();
        let aws = queue.turn(program("aws")).await;
        let prompting = queue.sign_in("a".into());
        tokio::pin!(prompting);
        assert!(prompting.as_mut().now_or_never().is_none());
        assert_eq!(
            *waits.borrow(),
            SignInWaits::from([("a".to_owned(), SignInWait::Background)])
        );
        drop(aws);
        let hold = prompting.now_or_never().expect("the unattended run ended");
        let refresh = queue.sign_in("a".into());
        tokio::pin!(refresh);
        assert!(refresh.as_mut().now_or_never().is_none());
        assert_eq!(*waits.borrow(), behind(&[("a", "a")]), "not hidden");
        drop(hold);
        let _refresh = refresh.now_or_never().expect("its own sign-in ended");
        assert!(waits.borrow().is_empty());
    }

    // A prompting run's place taken before its connection prepares holds back every unattended
    // run from then on, and waiting with it takes the slot; dropped unused, it holds nothing.
    #[tokio::test]
    async fn a_reserved_place_goes_ahead_while_its_caller_prepares() {
        let queue = RunQueue::default();
        let place = queue.reserve("a".into());
        let unattended = queue.turn(program("aws"));
        tokio::pin!(unattended);
        assert!(
            unattended.as_mut().now_or_never().is_none(),
            "nothing overtakes the reserved place"
        );
        let hold = place.hold().now_or_never().expect("its slot");
        assert!(unattended.as_mut().now_or_never().is_none());
        drop(hold);
        let turn = unattended.now_or_never().expect("after the sign-in");
        drop(turn);

        let unused = queue.reserve("b".into());
        drop(unused);
        let _turn = queue
            .turn(program("aws"))
            .now_or_never()
            .expect("an unused place holds nothing");
    }

    /// Waits of each cluster behind the sign-in of another.
    fn behind(waits: &[(&str, &str)]) -> SignInWaits {
        waits
            .iter()
            .map(|(waiting, holder)| ((*waiting).to_owned(), SignInWait::Behind((*holder).into())))
            .collect()
    }

    #[tokio::test(start_paused = true)]
    async fn a_wait_for_the_slot_past_its_deadline_gets_nothing() {
        let queue = RunQueue::default();
        let first = queue.sign_in("a".into()).await;
        let waited = tokio::time::timeout(Duration::from_secs(60), queue.sign_in("b".into())).await;
        assert!(waited.is_err());
        assert!(queue.sign_in_waits().borrow().is_empty());
        drop(first);
        let _next = queue
            .sign_in("c".into())
            .now_or_never()
            .expect("the slot is free, and b holds none of it");
    }

    #[tokio::test(start_paused = true)]
    async fn a_started_prompting_run_keeps_its_whole_time() {
        let queue = RunQueue::default();
        let waits = SlotWaits::default();
        let first = queue.sign_in("a".into()).await;
        let timeout = Duration::from_secs(60);
        let run = async {
            let hold = {
                let _waiting = waits.waiting();
                queue.sign_in("b".into()).await
            };
            // Started once the slot came: it runs for most of its own time.
            tokio::time::sleep(timeout - Duration::from_secs(1)).await;
            drop(hold);
        };
        let ended = async {
            tokio::time::sleep(Duration::from_secs(45)).await;
            drop(first);
        };
        let (finished, ()) = tokio::join!(timeout_excluding_waits(&waits, timeout, run), ended);
        assert!(finished.is_some(), "45 s of waiting did not count");

        let never = timeout_excluding_waits(&waits, timeout, std::future::pending::<()>());
        let started = tokio::time::Instant::now();
        assert!(never.await.is_none());
        assert_eq!(
            started.elapsed(),
            timeout,
            "without a wait, the plain timeout"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn a_queued_wait_ends_at_its_deadline() {
        let queue = RunQueue::default();
        let _first = queue.turn(program("aws")).await;
        let waited = tokio::time::timeout(UNATTENDED_DEADLINE, queue.turn(program("aws"))).await;
        assert!(waited.is_err());
        assert_eq!(queue.counts(), (1, 0));
    }
}
