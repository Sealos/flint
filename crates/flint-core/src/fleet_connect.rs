//! Connecting clusters for a fleet action without selecting them (#1176, UP-103).
//!
//! A cluster only kept watching has a connection that reads. A write needs the cluster's own
//! slot, with its write credential. [`CoreHandle::connect_fleet`](crate::CoreHandle::connect_fleet)
//! connects the slots of the clusters of one run, at most as many as a run takes, each only on
//! exactly the connection its caller drew it on. The active cluster does not move and no watch
//! starts.
//!
//! The [`FleetConnection`] it returns is what keeps those slots connected. Once it is dropped
//! (the dialog closed, the run over, the window gone), every slot connected for it is put back
//! with no connection, and a sign-in command still running for it is ended. A slot that was
//! connected before, or that the person selected or opened in a set meanwhile, is left alone.
//!
//! A cluster whose credential is an exec plugin waits for a Sign in click of its own
//! ([`FleetConnection::sign_in`]), also when its background sign-in is turned on: that consent
//! is for watching. It grants nothing on the write path: every write asks the gate as before.

// module-tests: manager/fleet_connect_tests.rs (and flint-e2e's fleet_connect.rs)

use std::future::Future;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Instant;

use tokio::sync::{oneshot, watch};

use crate::cluster::{ClusterId, SafeErrorText};
use crate::connection::policy::CredentialAccess;
use crate::core_queue::CoreQueue;
use crate::handle::{ConnectionIdentity, Request};
use crate::keep_watching::SignInTarget;
use crate::manager::KeptGrants;

/// A cluster to connect for a fleet action, as its caller drew it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FleetConnectTarget {
    pub cluster: ClusterId,
    /// [`ClusterSummary::connection_identity`](crate::ClusterSummary::connection_identity) then:
    /// its slot, whole definition and server. Anything else by now, or later while it connects
    /// or is connected, refuses it for good.
    pub connection: ConnectionIdentity,
}

/// One cluster of a [`FleetConnection`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FleetSlot {
    pub cluster: ClusterId,
    pub state: FleetSlotState,
}

/// Where a cluster of a [`FleetConnection`] stands.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum FleetSlotState {
    Connecting,
    /// Its own connection is up and its API is known: a write can be reviewed on it.
    Connected,
    /// Its credential runs a command, which waits for a click.
    NeedsSignIn(FleetSignIn),
    /// Agreed to, behind another sign-in: nothing ran for it yet.
    SignInQueued,
    /// It could not be connected, and why. Nothing retries it.
    Failed(SafeErrorText),
    /// It is not, or no longer, what was drawn, or can't be connected from here, and why.
    Refused(String),
}

/// The sign-in a cluster waits for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FleetSignIn {
    /// The command, as a click is shown it.
    pub command: String,
    /// What the click sends back ([`FleetConnection::sign_in`]).
    pub target: SignInTarget,
    /// The same only for clusters whose runs are the same in every part: those alone may share a
    /// click ([`SharedCredential::execution`](crate::keep_watching::SharedCredential)).
    pub execution: u64,
    /// Why the last sign-in did not connect it, if one was asked for.
    pub failed: Option<SafeErrorText>,
}

/// The end of a [`FleetConnection`], known at once to what runs for it, before the manager
/// takes it up.
#[derive(Default)]
pub(crate) struct FleetEnd(Mutex<Ending>);

#[derive(Default)]
struct Ending {
    ended: bool,
    /// What its sign-ins run under.
    accesses: Vec<CredentialAccess>,
}

impl FleetEnd {
    fn lock(&self) -> MutexGuard<'_, Ending> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub(crate) fn ended(&self) -> bool {
        self.lock().ended
    }

    /// Holds `access` for the end to revoke. One that came already revokes it here.
    pub(crate) fn admit(&self, access: &CredentialAccess) {
        let mut ending = self.lock();
        if ending.ended {
            access.revoke();
        }
        ending.accesses.push(access.clone());
    }

    /// Ends it: no sign-in of it starts from now on, and one running is ended.
    pub(crate) fn end(&self) {
        let mut ending = self.lock();
        ending.ended = true;
        for access in ending.accesses.drain(..) {
            access.revoke();
        }
    }
}

/// What the manager keeps of a [`FleetConnection`] it answered with.
pub(crate) struct FleetOpened {
    pub(crate) id: u64,
    pub(crate) end: Arc<FleetEnd>,
    pub(crate) slots: watch::Receiver<Arc<Vec<FleetSlot>>>,
    /// Has the manager look for an ended connection.
    wake: Box<dyn Fn() + Send + Sync>,
}

impl FleetOpened {
    pub(crate) fn new(
        id: u64,
        end: Arc<FleetEnd>,
        slots: watch::Receiver<Arc<Vec<FleetSlot>>>,
        wake: impl Fn() + Send + Sync + 'static,
    ) -> Self {
        Self {
            id,
            end,
            slots,
            wake: Box::new(wake),
        }
    }
}

impl Drop for FleetOpened {
    /// The connection is over, or nobody took the answer.
    fn drop(&mut self) {
        self.end.end();
        (self.wake)();
    }
}

/// The clusters connected for one fleet run. Dropping it lets go of them.
#[must_use = "dropping it disconnects the clusters connected for it"]
pub struct FleetConnection {
    opened: FleetOpened,
    requests: CoreQueue<Request>,
    kept: KeptGrants,
}

impl std::fmt::Debug for FleetConnection {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_tuple("FleetConnection")
            .field(&self.opened.id)
            .finish()
    }
}

impl FleetConnection {
    pub(crate) fn new(opened: FleetOpened, requests: CoreQueue<Request>, kept: KeptGrants) -> Self {
        Self {
            opened,
            requests,
            kept,
        }
    }

    /// Where each cluster stands now, in the order asked.
    pub fn slots(&self) -> Arc<Vec<FleetSlot>> {
        self.opened.slots.borrow().clone()
    }

    /// Moves each time [`Self::slots`] changes. Closed once the core stopped.
    pub fn changes(&self) -> watch::Receiver<Arc<Vec<FleetSlot>>> {
        self.opened.slots.clone()
    }

    /// For a click on a Sign in that names each of `targets` and their command, alone: the
    /// consent for one run of the command for each, one after another, through the same queue,
    /// seals and checks as Home's sign-ins
    /// ([`CoreHandle::start_sign_ins`](crate::CoreHandle::start_sign_ins)). No input, nothing
    /// saved, no second run. Refused, and nothing runs, unless each is a cluster of this
    /// connection that waits for a sign-in, as `targets` shows it, and all of their runs are the
    /// same in every part. A cluster whose turn comes more than a minute after `clicked` runs
    /// nothing and waits for another click.
    pub fn sign_in(
        &self,
        targets: Vec<SignInTarget>,
        clicked: Instant,
    ) -> impl Future<Output = Result<(), String>> + Send + 'static {
        let targets = targets
            .into_iter()
            .map(|target| {
                let revoked = self.kept.revocations(&target.cluster);
                (target, revoked)
            })
            .collect();
        let (reply, rx) = oneshot::channel();
        let sent = self.requests.push(Request::SignInFleet {
            connection: self.opened.id,
            targets,
            clicked,
            reply,
        });
        async move {
            if sent.is_err() {
                return Err("the core is not running".to_owned());
            }
            rx.await
                .unwrap_or_else(|_| Err("the core stopped before answering".to_owned()))
        }
    }
}
