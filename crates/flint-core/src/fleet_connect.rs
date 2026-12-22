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
//! [`FleetConnection::leave_out`] does the same for one cluster. One with a static credential
//! that a port-forward uses goes with the last forward instead. A cluster that was disconnected
//! before the action is so again once its slot goes, unless the person chose it meanwhile.
//!
//! A cluster whose credential is an exec plugin waits for a Sign in click of its own
//! ([`FleetConnection::sign_in`]), also when its background sign-in is turned on: that consent
//! is for watching. It grants nothing on the write path: every write asks the gate as before.

// module-tests: manager/fleet_connect_tests.rs (and flint-e2e's fleet_connect.rs)

use std::collections::HashMap;
use std::future::Future;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use tokio::sync::{oneshot, watch};

use crate::cluster::{ClusterId, SafeErrorText};
use crate::connection::policy::CredentialAccess;
use crate::core_queue::CoreQueue;
use crate::handle::{ConnectionIdentity, Request};
use crate::keep_watching::SignInTarget;
use crate::manager::KeptGrants;
use crate::sign_in_click::SignInClick;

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
    /// Left out by the person ([`FleetConnection::leave_out`]): nothing runs or connects for it.
    LeftOut,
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

/// Why [`CoreHandle::connect_fleet`](crate::CoreHandle::connect_fleet) connected nothing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FleetConnectRefusal {
    pub why: String,
    /// Refused only because another fleet action holds clusters, none of them asked for here:
    /// each of these is connected apart from that action, exactly as asked, so there is nothing
    /// to connect or to hold for them.
    pub connected_apart: bool,
}

impl From<String> for FleetConnectRefusal {
    fn from(why: String) -> Self {
        Self {
            why,
            connected_apart: false,
        }
    }
}

/// The end of a [`FleetConnection`], and which of its clusters are left out, known at once to
/// what runs for it, before the manager takes it up.
#[derive(Default)]
pub(crate) struct FleetEnd(Mutex<Ending>);

#[derive(Default)]
struct Ending {
    ended: bool,
    /// What its sign-ins run under, each for its cluster.
    accesses: Vec<(ClusterId, CredentialAccess)>,
    /// How often each cluster was left out, and the last of those that was taken back.
    left: HashMap<ClusterId, Left>,
}

/// Counted, so taking a cluster back never undoes a later leaving out the manager has not seen.
#[derive(Default)]
struct Left {
    out: u64,
    back: u64,
}

impl Ending {
    fn is_out(&self, cluster: &str) -> bool {
        self.left
            .get(cluster)
            .is_some_and(|left| left.out > left.back)
    }
}

impl FleetEnd {
    fn lock(&self) -> MutexGuard<'_, Ending> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub(crate) fn ended(&self) -> bool {
        self.lock().ended
    }

    /// Holds `cluster`'s `access` for the end, or its leaving out, to revoke. One that came
    /// already revokes it here.
    pub(crate) fn admit(&self, cluster: &str, access: &CredentialAccess) {
        let mut ending = self.lock();
        if ending.ended || ending.is_out(cluster) {
            access.revoke();
            return;
        }
        ending.accesses.push((cluster.to_owned(), access.clone()));
    }

    /// Whether `cluster` is left out now.
    pub(crate) fn is_out(&self, cluster: &str) -> bool {
        self.lock().is_out(cluster)
    }

    /// Leaves `cluster` out: no sign-in of it starts from now on, and one running is ended.
    pub(crate) fn leave_out(&self, cluster: &str) {
        let mut ending = self.lock();
        ending.left.entry(cluster.to_owned()).or_default().out += 1;
        ending.accesses.retain(|(of, access)| {
            let stays = of != cluster;
            if !stays {
                access.revoke();
            }
            stays
        });
    }

    /// How often `cluster` was left out, for [`Self::take_back`].
    fn times_out(&self, cluster: &str) -> u64 {
        self.lock().left.get(cluster).map_or(0, |left| left.out)
    }

    /// Takes `cluster` back in from the first `seen` times it was left out.
    pub(crate) fn take_back(&self, cluster: &str, seen: u64) {
        if let Some(left) = self.lock().left.get_mut(cluster) {
            left.back = left.back.max(seen);
        }
    }

    /// Ends it: no sign-in of it starts from now on, and one running is ended.
    pub(crate) fn end(&self) {
        let mut ending = self.lock();
        ending.ended = true;
        for (_, access) in ending.accesses.drain(..) {
            access.revoke();
        }
    }
}

/// Asks the core, before a fleet run's turn on a cluster, whether the clusters still to be written
/// have the connection that run is on. The turn's write reads the live object first, so another
/// action that takes a cluster during that read is not noticed: that write still goes only to the
/// target it was reviewed for, through the write gate. From [`FleetConnection::hold`], or
/// [`CoreHandle::connected_apart`](crate::CoreHandle::connected_apart) for a run that holds none.
#[derive(Debug, Clone)]
pub struct FleetHold {
    /// `None`: each is connected by nothing a fleet action holds.
    connection: Option<u64>,
    requests: CoreQueue<Request>,
}

impl FleetHold {
    pub(crate) fn apart(requests: CoreQueue<Request>) -> Self {
        Self {
            connection: None,
            requests,
        }
    }

    /// The first of `clusters` without a usable connection of this kind, if there is one. While
    /// a changed kubeconfig file is read it waits for that; without an answer in time, the first
    /// one counts as lost.
    pub(crate) async fn lost(&self, clusters: Vec<ClusterId>) -> Option<ClusterId> {
        let first = clusters.first()?.clone();
        let (reply, answer) = tokio::sync::oneshot::channel();
        let sent = self.requests.push(Request::FleetLost {
            connection: self.connection,
            clusters,
            reply,
        });
        if sent.is_err() {
            return Some(first);
        }
        match tokio::time::timeout(HOLD_ANSWER, answer).await {
            Ok(Ok(lost)) => lost,
            _ => Some(first),
        }
    }
}

/// How long a run waits to hear whether its connections stand.
const HOLD_ANSWER: Duration = Duration::from_secs(10);

/// What the manager keeps of a [`FleetConnection`] it answered with.
pub(crate) struct FleetOpened {
    pub(crate) id: u64,
    pub(crate) end: Arc<FleetEnd>,
    pub(crate) slots: watch::Receiver<Arc<Vec<FleetSlot>>>,
    /// Has the manager look at what ended or was left out.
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

    /// [`FleetConnection::leave_out`].
    pub(crate) fn leave_out(&self, cluster: &str) {
        self.end.leave_out(cluster);
        (self.wake)();
    }

    /// How often `cluster` was left out so far, as taking it back names it.
    pub(crate) fn times_out(&self, cluster: &str) -> u64 {
        self.end.times_out(cluster)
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

    /// What a run on these clusters asks before each write ([`FleetPreview::on`]). It keeps nothing
    /// connected: this connection must be held as long as the run.
    ///
    /// [`FleetPreview::on`]: crate::fleet::FleetPreview::on
    pub fn hold(&self) -> FleetHold {
        FleetHold {
            connection: Some(self.opened.id),
            requests: self.requests.clone(),
        }
    }

    /// Leaves `cluster` out. From this call on, no sign-in of it starts and a command running for
    /// it is ended, and its slot is let go of as the whole connection's are. A click it waited
    /// its turn on is withdrawn. The other clusters go on.
    pub fn leave_out(&self, cluster: &str) {
        self.opened.leave_out(cluster);
    }

    /// Takes `cluster` back in after [`Self::leave_out`], under every check of the start: it
    /// connects again only as it was drawn, and one that signs in with a command waits for a new
    /// click.
    pub fn take_back(&self, cluster: &str) {
        // A core that stopped connects nothing.
        let _ = self.requests.push(Request::TakeBackFleet {
            connection: self.opened.id,
            cluster: cluster.to_owned(),
            seen: self.opened.times_out(cluster),
        });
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
        clicked: SignInClick,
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
