//! The app's queue for unattended exec plugin runs: refreshes and sign-ins under a cluster's
//! keep-watching consent, which nobody watches (`docs/adr/0022-several-cloud-logins-at-once.md`).
//!
//! One `aws`, `gcloud` or `kubelogin` binary serves every context of its cloud and shares a cache
//! between them, and launch or a network change asks every kept cluster for a token at once. So
//! runs of one resolved program take turns across every connection of the app, and at most
//! [`AT_ONCE`] unattended runs of any programs go at once. None starts while a prompting sign-in
//! holds the sign-in slot ([`RunQueue::hold_sign_in`]), since an unattended run may open a
//! browser too.
//!
//! The queue only delays a run: whoever waits still checks its access and consent after its turn
//! comes, right before the program starts. Dropping the wait (the access ended, the deadline
//! passed) leaves the queue at once, and dropping a [`Turn`] lets the next run go.

use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use tokio::sync::oneshot;

/// How long an unattended run may take, its time in the queue included. A plugin still running
/// then most likely waits for a person, on a browser login nobody sees.
pub(crate) const UNATTENDED_DEADLINE: Duration = crate::keep_watching::BACKGROUND_SIGN_IN_DEADLINE;

/// The most unattended runs of any programs that go at once.
pub(crate) const AT_ONCE: usize = 2;

/// The queue every unattended run of one app waits in. Clones share it.
#[derive(Clone, Default)]
pub(crate) struct RunQueue(Arc<Mutex<Lanes>>);

#[derive(Default)]
struct Lanes {
    /// The programs running now: at most one run of each.
    running: Vec<PathBuf>,
    /// In the order they asked.
    waiting: VecDeque<Waiter>,
    next_ticket: u64,
    /// How many holds of the sign-in slot are alive.
    sign_in_holds: usize,
}

struct Waiter {
    ticket: u64,
    program: PathBuf,
    turn: oneshot::Sender<Turn>,
}

/// An unattended run's turn: `program` counts as running until this is dropped.
#[must_use]
pub(crate) struct Turn {
    queue: RunQueue,
    program: PathBuf,
}

impl Drop for Turn {
    fn drop(&mut self) {
        let next = {
            let mut lanes = self.queue.lanes();
            if let Some(at) = lanes.running.iter().position(|p| *p == self.program) {
                lanes.running.swap_remove(at);
            }
            lanes.dispatch(&self.queue)
        };
        // Outside the lock: a turn nobody took releases itself on drop.
        drop(next);
    }
}

/// Holds the sign-in slot: no unattended run starts while one is alive. Runs already going are
/// not stopped.
#[must_use]
#[cfg_attr(
    not(test),
    expect(dead_code, reason = "the prompting sign-in slot (#922) takes it")
)]
pub(crate) struct SignInHold(RunQueue);

impl Drop for SignInHold {
    fn drop(&mut self) {
        let next = {
            let mut lanes = self.0.lanes();
            lanes.sign_in_holds -= 1;
            lanes.dispatch(&self.0)
        };
        drop(next);
    }
}

impl Lanes {
    /// Gives a turn to each waiter, oldest first, that may start now. Returns the turns no one
    /// took, to be dropped once the lock is released.
    fn dispatch(&mut self, queue: &RunQueue) -> Vec<Turn> {
        let mut untaken = Vec::new();
        if self.sign_in_holds > 0 {
            return untaken;
        }
        let mut at = 0;
        while at < self.waiting.len() && self.running.len() < AT_ONCE {
            if self.running.contains(&self.waiting[at].program) {
                at += 1;
                continue;
            }
            let Some(waiter) = self.waiting.remove(at) else {
                break;
            };
            self.running.push(waiter.program.clone());
            let turn = Turn {
                queue: queue.clone(),
                program: waiter.program,
            };
            if let Err(turn) = waiter.turn.send(turn) {
                untaken.push(turn);
            }
        }
        untaken
    }
}

/// A place in the queue: dropped before its turn came, it leaves the queue.
struct Place {
    queue: RunQueue,
    ticket: u64,
}

impl Drop for Place {
    fn drop(&mut self) {
        let mut lanes = self.queue.lanes();
        lanes.waiting.retain(|waiter| waiter.ticket != self.ticket);
    }
}

impl RunQueue {
    fn lanes(&self) -> MutexGuard<'_, Lanes> {
        self.0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Waits for `program`'s turn: no other run of it going, fewer than [`AT_ONCE`] runs going,
    /// and the sign-in slot free. Turns come oldest first, but a run of a program that is free
    /// may pass an older one waiting for its own program. Cancel-safe: dropping the future leaves
    /// the queue, and a turn given meanwhile goes to the next.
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
            (place, lanes.dispatch(self))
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

    /// Holds the sign-in slot until the result is dropped.
    #[cfg_attr(
        not(test),
        expect(dead_code, reason = "the prompting sign-in slot (#922) takes it")
    )]
    pub(crate) fn hold_sign_in(&self) -> SignInHold {
        self.lanes().sign_in_holds += 1;
        SignInHold(self.clone())
    }

    /// How many runs are going and waiting now.
    #[cfg(any(test, feature = "test-support"))]
    pub(crate) fn counts(&self) -> (usize, usize) {
        let lanes = self.lanes();
        (lanes.running.len(), lanes.waiting.len())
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
        let hold = queue.hold_sign_in();
        let waiting = queue.turn(program("aws"));
        tokio::pin!(waiting);
        assert!(waiting.as_mut().now_or_never().is_none());
        drop(hold);
        let _turn = waiting.now_or_never().expect("the slot is free");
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
