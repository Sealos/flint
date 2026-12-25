//! Connects the slots of a fleet action's clusters without selecting them
//! ([`crate::fleet_connect`]).
//!
//! One connection for a fleet run is held at a time. It names its clusters when it opens, at
//! most as many as a run takes, and can never grow. Each is pinned to the exact connection its
//! caller drew it on: [`ClusterManager::sync_fleet_connects`] compares them after every message
//! of the manager's loop, so a change, pause, removal or disconnect refuses a cluster whether it
//! waits, connects or is connected, and drops the slot connected for it. Until it is connected
//! its kept feed must also be up. One the person leaves out is let go of the same way, at once.
//!
//! A slot connected here is an ordinary background one: [`ClusterManager::ensure_connected`]
//! gives it the background role, so it starts no watch, and a credential that runs a command is
//! denied. Only a Sign in click lets one run, through the sign-in queue (`sign_in_queue.rs`), with
//! the one-run access, seals and checks of a home card's Sign in. Saved consent for background
//! sign-in is never asked.
//!
//! The slots go when the [`FleetConnection`](crate::fleet_connect::FleetConnection) is dropped,
//! so none stays connected longer than one switched away from. What is asked of the manager after
//! that gets no connection of theirs, nor of a cluster left out
//! ([`ClusterManager::release_fleet_slots`]). A connection made under a click ends sooner if its
//! credential runs out: nothing runs the command again without another click.

// module-tests: fleet_connect_tests.rs (and flint-e2e's fleet_connect.rs, on the fake API)

use std::sync::Arc;

use tokio::sync::{oneshot, watch};

use super::member_sign_in::PendingSignIn;
use super::sign_in_queue::{QueueFor, QueuedRun};
use super::{ClusterId, ClusterManager, Internal};
use crate::cluster::SafeErrorText;
use crate::cluster_sets::MAX_OPEN_TOGETHER_MEMBERS;
use crate::connection::member::ServerIdentity;
use crate::connection::policy::CredentialAccess;
use crate::fleet_connect::{
    FleetConnectRefusal, FleetConnectTarget, FleetEnd, FleetOpened, FleetSignIn, FleetSlot,
    FleetSlotState,
};
use crate::handle::{ConnectionIdentity, ConnectionState};
use crate::keep_watching::{KeepWatching, PluginConsent, SignIn, SignInTarget};
use crate::sign_in_click::SignInClick;

/// The connection held for a fleet run, if one is.
#[derive(Default)]
pub(super) struct FleetConnects {
    current: Option<Current>,
    last_id: u64,
    /// Asked, and answered once no change of the files waits to be read.
    asked: Vec<AskedLost>,
}

/// A run's question which of its clusters still to be written has lost its connection
/// ([`FleetHold`](crate::fleet_connect::FleetHold)).
struct AskedLost {
    connection: Option<u64>,
    clusters: Vec<ClusterId>,
    reply: oneshot::Sender<Option<ClusterId>>,
}

struct Current {
    id: u64,
    end: Arc<FleetEnd>,
    slots: Vec<Held>,
    shown: watch::Sender<Arc<Vec<FleetSlot>>>,
}

/// One cluster of the connection.
struct Held {
    cluster: ClusterId,
    /// What it was drawn as, and its whole definition when the connection opened.
    connection: ConnectionIdentity,
    fingerprint: Option<u64>,
    phase: Phase,
    /// The slot's attempt started here. `None` for a slot that was connected already, or that
    /// the person selected or opened in a set since: that one is not let go of here.
    made: Option<u64>,
    /// It was disconnected before this connection: marked so again once it is let go of.
    was_disconnected: bool,
}

enum Phase {
    /// Connects once no change of the files waits to be read.
    Due,
    /// Waits for a click, after the last one's sign-in failed for this reason, if it did.
    SignIn(Option<SafeErrorText>),
    /// Stands where its slot does.
    Slot,
    /// Left out by the person, until they take it back ([`ClusterManager::take_back_fleet`]).
    Left,
    /// Over, for good.
    Out(FleetSlotState),
}

/// Why a cluster is not signed in here: that would replace the connection a forward uses.
const FORWARD_RUNS: &str = "a port-forward runs on its connection; select it to sign in again";

fn refused(why: &str) -> Phase {
    Phase::Out(FleetSlotState::Refused(why.to_owned()))
}

impl ClusterManager {
    /// Opens a connection for a fleet run over `targets`, each with how many times it had been
    /// disconnected when asked. Nothing is connected if there are more than a run takes, or while
    /// another connection is held.
    pub(super) fn connect_fleet(
        &mut self,
        targets: Vec<(FleetConnectTarget, u64)>,
    ) -> Result<FleetOpened, FleetConnectRefusal> {
        // One dropped just before this is let go of first.
        self.sync_fleet_connects();
        if targets.is_empty() {
            return Err("There is no cluster to connect.".to_owned().into());
        }
        if targets.len() > MAX_OPEN_TOGETHER_MEMBERS {
            return Err(format!(
                "A fleet action runs on at most {MAX_OPEN_TOGETHER_MEMBERS} clusters."
            )
            .into());
        }
        for (at, (target, _)) in targets.iter().enumerate() {
            if targets[..at]
                .iter()
                .any(|(earlier, _)| earlier.cluster == target.cluster)
            {
                return Err(format!("\"{}\" is named twice.", target.cluster).into());
            }
        }
        if self.fleet_connects.current.is_some() {
            return Err(FleetConnectRefusal {
                why: "Another fleet action holds its clusters. Finish or close it first."
                    .to_owned(),
                connected_apart: targets
                    .iter()
                    .all(|(target, asked)| self.connected_apart(target, *asked)),
            });
        }
        let slots: Vec<Held> = targets
            .into_iter()
            .map(|(target, asked)| self.hold_for_fleet(target, asked))
            .collect();
        self.fleet_connects.last_id += 1;
        let id = self.fleet_connects.last_id;
        let end = Arc::<FleetEnd>::default();
        let (shown, seen) = watch::channel(Arc::default());
        self.fleet_connects.current = Some(Current {
            id,
            end: Arc::clone(&end),
            slots,
            shown,
        });
        self.sync_fleet_connects();
        self.publish_fleet_connects();
        let wake = self.internal_tx.clone();
        Ok(FleetOpened::new(id, end, seen, move || {
            let _ = wake.send(Internal::FleetConnectionChanged);
        }))
    }

    /// Whether `target` is up, exactly as it was drawn, by nothing the connection held now did or
    /// acts on. `asked`: how many times it had been disconnected when asked.
    fn connected_apart(&self, target: &FleetConnectTarget, asked: u64) -> bool {
        let id = target.cluster.as_str();
        !self.other_fleet_acts_on(id)
            && !self.disconnects.count.ends_write(id, asked)
            && self.fleet_slot_changed(&self.as_drawn(target)).is_none()
            && self.can_read_slot(id)
    }

    /// Notes a run's question, answered after the sync that follows every message.
    pub(super) fn ask_fleet_lost(
        &mut self,
        connection: Option<u64>,
        clusters: Vec<ClusterId>,
        reply: oneshot::Sender<Option<ClusterId>>,
    ) {
        self.fleet_connects.asked.push(AskedLost {
            connection,
            clusters,
            reply,
        });
    }

    fn answer_fleet_lost(&mut self) {
        if self.fleet_connects.asked.is_empty() || !self.definitions_settled() {
            return;
        }
        for asked in std::mem::take(&mut self.fleet_connects.asked) {
            let lost = asked
                .clusters
                .into_iter()
                .find(|id| !self.stands_for_fleet(asked.connection, id));
            let _ = asked.reply.send(lost);
        }
    }

    /// Whether `id` can be written to now on a connection held by `connection`, or, without one,
    /// by no fleet action.
    fn stands_for_fleet(&self, connection: Option<u64>, id: &str) -> bool {
        let acts = match (&self.fleet_connects.current, connection) {
            (Some(current), Some(asked)) => {
                current.id == asked && !current.end.ended() && !current.end.is_out(id)
            }
            (None, Some(_)) => false,
            (_, None) => return !self.other_fleet_acts_on(id) && self.can_read_slot(id),
        };
        acts && self.fleet_holds(id) && self.can_read_slot(id)
    }

    /// Whether the connection held now acts on `id`.
    fn other_fleet_acts_on(&self, id: &str) -> bool {
        self.fleet_slot(id)
            .is_some_and(|held| !matches!(held.phase, Phase::Left | Phase::Out(_)))
    }

    /// `target` as it was drawn, with its definition now.
    fn as_drawn(&self, target: &FleetConnectTarget) -> Held {
        let cluster = target.cluster.clone();
        Held {
            fingerprint: self.cluster(&cluster).and_then(|slot| slot.fingerprint),
            connection: target.connection.clone(),
            phase: Phase::Slot,
            made: None,
            was_disconnected: false,
            cluster,
        }
    }

    /// `target` as the connection holds it: where it starts from. Connects nothing.
    fn hold_for_fleet(&mut self, target: FleetConnectTarget, asked: u64) -> Held {
        let mut held = self.as_drawn(&target);
        // A disconnect asked for since the click ends it, also one not run yet.
        if self.disconnects.count.ends_write(&held.cluster, asked) {
            held.phase = refused("it was disconnected");
        } else {
            self.enter_fleet(&mut held);
        }
        held
    }

    /// Puts `held` where it starts from as things stand now. Connects nothing.
    fn enter_fleet(&mut self, held: &mut Held) {
        let id = held.cluster.clone();
        held.phase = if let Some(why) = self.fleet_slot_changed(held) {
            refused(&why)
        } else if self.leads(&id) {
            Phase::Slot
        } else {
            self.first_phase(&id)
        };
        // A slot up with no list of its kinds: a review needs one.
        if matches!(held.phase, Phase::Slot)
            && self.can_read_slot(&id)
            && self
                .cluster(&id)
                .is_some_and(|slot| slot.discovery.is_none() && !slot.discovering)
        {
            self.start_discovery(&id);
        }
    }

    /// Takes `cluster` of connection `connection` back in, left out `seen` times by then: it
    /// starts over, so one that signs in with a command waits for another click.
    pub(super) fn take_back_fleet(&mut self, connection: u64, cluster: &str, seen: u64) {
        // Lets go of what it had first, if that was not done yet.
        self.sync_fleet_connects();
        let current = &mut self.fleet_connects.current;
        let Some(mut current) = current.take_if(|current| current.id == connection) else {
            return;
        };
        current.end.take_back(cluster, seen);
        let left = current
            .slots
            .iter_mut()
            .find(|held| held.cluster == cluster && matches!(held.phase, Phase::Left));
        if let Some(held) = left.filter(|_| !current.end.is_out(cluster)) {
            self.enter_fleet(held);
        }
        self.fleet_connects.current = Some(current);
    }

    /// Where `id`, neither selected nor in the open set, starts from.
    fn first_phase(&self, id: &str) -> Phase {
        let connecting = self
            .cluster(id)
            .is_some_and(|slot| matches!(slot.state, ConnectionState::Connecting));
        if connecting || self.can_read_slot(id) {
            return Phase::Slot;
        }
        if let Some(why) = self.feed_gone(id) {
            return refused(why);
        }
        match &*self.sign_in(id) {
            SignIn::Static => Phase::Due,
            // Signing in replaces the connection it was left with, which a forward still uses.
            SignIn::Plugin(_) if self.forward_needs(id) => refused(FORWARD_RUNS),
            SignIn::Plugin(_) => Phase::SignIn(None),
            SignIn::Provider => refused(
                "it signs in through an auth provider, which runs only for the selected cluster",
            ),
            SignIn::Unknown => refused("its user can't be read"),
        }
    }

    /// Why `id` is no longer read by a live kept feed, if so: nothing connects without one.
    fn feed_gone(&self, id: &str) -> Option<&'static str> {
        if self.kept_feed_up(id) {
            return None;
        }
        Some(if self.keep_status(id) == KeepWatching::Off {
            "it is no longer watched in the background"
        } else {
            "it is not being read in the background now"
        })
    }

    /// Whether `held` still waits for its connection: nothing started it yet, or the attempt
    /// started here is under way.
    fn not_up_yet(&self, held: &Held) -> bool {
        match held.phase {
            Phase::Due | Phase::SignIn(_) => true,
            Phase::Slot => held.made.is_some_and(|made| {
                self.cluster(&held.cluster).is_some_and(|slot| {
                    slot.attempt == made && matches!(slot.state, ConnectionState::Connecting)
                })
            }),
            Phase::Left | Phase::Out(_) => false,
        }
    }

    /// Whether `id` is selected or in the open set, which connect it by rules of their own.
    pub(super) fn leads(&self, id: &str) -> bool {
        self.active.as_deref() == Some(id) || self.members.contains_key(id)
    }

    /// Why `held` is no longer exactly what it was drawn as, if so.
    fn fleet_slot_changed(&self, held: &Held) -> Option<String> {
        let id = held.cluster.as_str();
        let Some(slot) = self.cluster(id) else {
            return Some("it is no longer in the kubeconfig".to_owned());
        };
        let confirmed = self
            .contexts
            .shown(id, slot.info.server.as_deref())
            .confirmed;
        if self.paused(id) || self.unsettled(id) || !confirmed {
            return Some("a kubeconfig file defining it can't be read".to_owned());
        }
        if slot.fingerprint.is_some()
            && slot.fingerprint == held.fingerprint
            && self.connection_of(id).as_ref() == Some(&held.connection)
        {
            return None;
        }
        Some(if self.disconnects.holds(id) {
            "it was disconnected".to_owned()
        } else {
            "it changed since it was shown".to_owned()
        })
    }

    /// Takes every cluster as far as it goes now, or lets go of all of them once the connection
    /// was dropped.
    pub(super) fn sync_fleet_connects(&mut self) {
        self.release_fleet_slots();
        let Some(mut current) = self.fleet_connects.current.take() else {
            return;
        };
        let settled = self.definitions_settled();
        for held in &mut current.slots {
            // One left out this moment starts nothing either; its slot goes with the next message.
            if matches!(held.phase, Phase::Left | Phase::Out(_))
                || current.end.is_out(&held.cluster)
            {
                continue;
            }
            self.sync_fleet_slot(held, settled);
        }
        self.fleet_connects.current = Some(current);
    }

    fn sync_fleet_slot(&mut self, held: &mut Held, settled: bool) {
        if let Some(why) = self.fleet_slot_changed(held) {
            self.drop_fleet_slot(held);
            held.phase = refused(&why);
            return;
        }
        if self.leads(&held.cluster) {
            // Chosen meanwhile: its connection is the selection's or the set's from here on.
            held.made = None;
            held.was_disconnected = false;
            held.phase = Phase::Slot;
            return;
        }
        // While the files are read, no sign-in or connection of it starts either.
        if settled
            && self.not_up_yet(held)
            && let Some(why) = self.feed_gone(&held.cluster)
        {
            self.leave_fleet_queue(&held.cluster);
            self.drop_fleet_slot(held);
            held.phase = refused(why);
            return;
        }
        match held.phase {
            Phase::Due if settled => {
                self.start_fleet_slot(held);
                if held.made.is_none() {
                    // Nothing to drop, but a disconnect lifted for it holds again.
                    self.drop_fleet_slot(held);
                    let why = SafeErrorText::reduced("it can't be connected now");
                    held.phase = Phase::Out(FleetSlotState::Failed(why));
                }
            }
            // A file being read stops its command for that while: that is no end of it.
            Phase::Slot if settled => self.follow_fleet_slot(held),
            _ => {}
        }
    }

    /// Starts `held`'s slot, in the background role, and notes the attempt if one started.
    fn start_fleet_slot(&mut self, held: &mut Held) {
        let id = held.cluster.clone();
        if self.disconnects.holds(&id) {
            held.was_disconnected = true;
            self.disconnects.lift(&id);
        }
        self.ensure_connected(&id);
        if let Some(slot) = self.cluster(&id)
            && matches!(slot.state, ConnectionState::Connecting)
        {
            held.made = Some(slot.attempt);
            held.phase = Phase::Slot;
        }
    }

    /// Notes that `held`'s connection failed or ended, if it did.
    fn follow_fleet_slot(&mut self, held: &mut Held) {
        let id = held.cluster.as_str();
        let Some(slot) = self.cluster(id) else {
            return;
        };
        let why = match &slot.state {
            ConnectionState::Connecting => return,
            ConnectionState::Connected(_) if self.can_read_slot(id) => {
                if slot.discovery.is_some() || slot.discovering {
                    return;
                }
                SafeErrorText::reduced("the kinds it serves could not be read")
            }
            // Its one run was used, and its credential ran out or was refused.
            ConnectionState::Connected(_) => super::running_set::sign_in_spent(),
            ConnectionState::Failed(why) => why.clone(),
            _ => SafeErrorText::reduced("its connection ended"),
        };
        self.drop_fleet_slot(held);
        held.phase = match &*self.sign_in(&held.cluster) {
            SignIn::Plugin(_) => Phase::SignIn(Some(why)),
            _ => Phase::Out(FleetSlotState::Failed(why)),
        };
    }

    /// Puts `held`'s slot back with no connection, if what it has was started here, and as
    /// disconnected as it was before, whether anything was started or not. While a port-forward
    /// still needs the cluster, such as one a proxy change holds, that waits for it: marked now,
    /// nothing could connect it again for the forward.
    fn drop_fleet_slot(&mut self, held: &mut Held) {
        let id = held.cluster.clone();
        let ours = held.made.take().is_some_and(|made| {
            !self.leads(&id)
                && self.cluster(&id).is_some_and(|slot| {
                    slot.attempt == made || matches!(slot.state, ConnectionState::Failed(_))
                })
        });
        if ours {
            self.drop_background_attempt(&id);
        }
        if std::mem::take(&mut held.was_disconnected) && !self.leads(&id) {
            if self.forward_needs(&id) {
                self.disconnects.mark_after_forwards(&id);
            } else {
                self.disconnects.mark(&id);
            }
        }
    }

    /// Lets go of every slot of the connection if it was dropped, or else of those of clusters left
    /// out of it, and starts nothing. Also asked before a message that may give a client out: both
    /// are known before the manager reads of them. Goes before
    /// [`Self::release_background_slots`], which leaves alone what a fleet connection still holds.
    pub(super) fn release_fleet_slots(&mut self) {
        let Some(mut current) = self.fleet_connects.current.take() else {
            return;
        };
        if current.end.ended() {
            self.let_go_of_fleet(current);
            return;
        }
        for held in &mut current.slots {
            if !matches!(held.phase, Phase::Left | Phase::Out(_))
                && current.end.is_out(&held.cluster)
            {
                self.leave_fleet_queue(&held.cluster);
                self.let_go_of_fleet_slot(held);
                held.phase = Phase::Left;
            }
        }
        self.fleet_connects.current = Some(current);
    }

    /// The connection was dropped: ends its sign-ins and every slot it connected.
    fn let_go_of_fleet(&mut self, current: Current) {
        self.close_fleet_queue();
        for mut held in current.slots {
            self.let_go_of_fleet_slot(&mut held);
        }
    }

    /// Ends `held`'s slot, if it was connected here. One with a static credential that a
    /// port-forward was started on meanwhile goes when that forward does, and the cluster is as
    /// disconnected as before only then; none starts on one signed in here
    /// ([`Self::signed_in_for_fleet`]).
    fn let_go_of_fleet_slot(&mut self, held: &mut Held) {
        let id = held.cluster.as_str();
        if let Some(made) = held.made
            && self.forward_needs(id)
            && !self.leads(id)
            && self
                .cluster(id)
                .is_some_and(|slot| slot.attempt == made && !slot.access.signed_in_once_access())
        {
            self.hand_slot_to_forwards(id, made);
            held.made = None;
        }
        self.drop_fleet_slot(held);
    }

    /// Whether `id`'s connection is one a click signed in for the fleet action alone: it ends
    /// with that action, whatever runs on it.
    pub(super) fn signed_in_for_fleet(&self, id: &str) -> bool {
        !self.leads(id)
            && self
                .fleet_slot(id)
                .and_then(|held| held.made)
                .is_some_and(|made| {
                    self.cluster(id).is_some_and(|slot| {
                        slot.attempt == made && slot.access.signed_in_once_access()
                    })
                })
    }

    /// Whether the connection holds `id`'s slot: started here or not, it is in use.
    pub(super) fn fleet_holds(&self, id: &str) -> bool {
        self.fleet_slot(id)
            .is_some_and(|held| matches!(held.phase, Phase::Slot))
    }

    fn fleet_slot(&self, id: &str) -> Option<&Held> {
        let current = self.fleet_connects.current.as_ref()?;
        current.slots.iter().find(|held| held.cluster == id)
    }

    fn fleet_slot_mut(&mut self, id: &str) -> Option<&mut Held> {
        let current = self.fleet_connects.current.as_mut()?;
        current.slots.iter_mut().find(|held| held.cluster == id)
    }

    /// The sign-in `id` waits for a click on, as it is shown now.
    fn fleet_sign_in(&self, id: &str) -> Option<FleetSignIn> {
        let Phase::SignIn(failed) = &self.fleet_slot(id)?.phase else {
            return None;
        };
        let slot = self.cluster(id)?;
        let sign_in = self.sign_in(id);
        let (SignIn::Plugin(definition), Some(key)) = (&*sign_in, self.keep.view_key()) else {
            return None;
        };
        Some(FleetSignIn {
            command: definition.command.clone(),
            target: SignInTarget {
                cluster: id.to_owned(),
                server: slot.info.server.clone()?,
                definition: slot.fingerprint,
                shown: Some(key.name(definition)),
            },
            execution: key.credential(definition).execution,
            failed: failed.clone(),
        })
    }

    /// A click on the Sign in naming `targets`, each with the count of its ended grants then, in
    /// connection `connection`.
    pub(super) fn sign_in_fleet(
        &mut self,
        connection: u64,
        targets: Vec<(SignInTarget, u64)>,
        clicked: SignInClick,
    ) -> Result<(), String> {
        self.sync_fleet_connects();
        if self
            .fleet_connects
            .current
            .as_ref()
            .is_none_or(|current| current.id != connection)
        {
            return Err("That fleet action is over.".to_owned());
        }
        let as_shown = targets.iter().all(|(target, _)| {
            self.fleet_sign_in(&target.cluster)
                .is_some_and(|sign_in| sign_in.target == *target)
        });
        if !as_shown {
            return Err("The sign-ins changed. Check them and try again.".to_owned());
        }
        self.start_sign_in_queue(targets, clicked, QueueFor::Fleet)
    }

    /// Whether `id` waits for a sign-in here.
    pub(super) fn fleet_waits_for_sign_in(&self, id: &str) -> bool {
        self.fleet_slot(id)
            .is_some_and(|held| matches!(held.phase, Phase::SignIn(_)))
    }

    /// Starts `id`'s slot for its turn in the sign-in queue: one run of its command, under
    /// `consent`, the seal of the click at `asked` ([`Self::take_member_sign_in`]). `None` if
    /// nothing started; otherwise the attempt and what it runs under.
    pub(super) fn start_fleet_sign_in(
        &mut self,
        id: &str,
        consent: Arc<PluginConsent>,
        asked: SignInClick,
        revoked: u64,
        run: QueuedRun,
    ) -> Option<(u64, CredentialAccess)> {
        // Left out, though the loop has not seen it yet.
        let current = self.fleet_connects.current.as_ref();
        let left_out = current.is_none_or(|current| current.end.is_out(id));
        if left_out
            || !self.fleet_waits_for_sign_in(id)
            || self.leads(id)
            || self.forward_needs(id)
            || !self.kept_feed_up(id)
        {
            return None;
        }
        let slot = self.cluster(id)?;
        let pending = PendingSignIn {
            consent,
            fingerprint: slot.fingerprint,
            server: ServerIdentity::new(slot.info.server.clone()?),
            asked,
            run: Some((run, revoked)),
        };
        match slot.state {
            ConnectionState::Connecting => return None,
            // Left by a selection: its command may not run any more.
            ConnectionState::Connected(_) => self.drop_background_attempt(id),
            _ => {}
        }
        if self.disconnects.holds(id) {
            if let Some(held) = self.fleet_slot_mut(id) {
                held.was_disconnected = true;
            }
            self.disconnects.lift(id);
        }
        self.signing_in.insert(id.to_owned(), pending);
        self.ensure_connected(id);
        self.signing_in.remove(id);
        let slot = self.cluster(id)?;
        let (attempt, access) = (slot.attempt, slot.access.clone());
        let started = matches!(slot.state, ConnectionState::Connecting);
        let held = self.fleet_slot_mut(id)?;
        if started {
            held.made = Some(attempt);
            held.phase = Phase::Slot;
        } else if std::mem::take(&mut held.was_disconnected) && !self.leads(id) {
            self.disconnects.mark(id);
        }
        (started && access.signed_in_once_access()).then_some((attempt, access))
    }

    /// Why [`Self::start_fleet_sign_in`] started nothing for `id`, for its line.
    pub(super) fn fleet_sign_in_blocked(&self, id: &str) -> &'static str {
        if self.forward_needs(id) {
            FORWARD_RUNS
        } else {
            "it can't sign in now"
        }
    }

    /// `id`'s turn passed without its command, because of `why`: its line says so beside the
    /// button it still waits for.
    pub(super) fn fleet_sign_in_skipped(&mut self, id: &str, why: &str) {
        if let Some(held) = self.fleet_slot_mut(id)
            && matches!(held.phase, Phase::SignIn(_))
        {
            held.phase = Phase::SignIn(Some(SafeErrorText::reduced(why)));
        }
    }

    /// Holds `access`, which a sign-in of `id` for this connection runs under, for its end, or
    /// `id`'s leaving out, to revoke.
    pub(super) fn admit_fleet_sign_in(&self, id: &str, access: &CredentialAccess) {
        match &self.fleet_connects.current {
            Some(current) => current.end.admit(id, access),
            None => access.revoke(),
        }
    }

    /// How the slot sign-in `attempt` of `id` stands: whether it is up, or `None` once it is no
    /// longer the slot's.
    pub(super) fn fleet_attempt_up(&self, id: &str, attempt: u64) -> Option<bool> {
        self.fleet_slot(id)
            .filter(|held| held.made == Some(attempt))?;
        let slot = self.cluster(id).filter(|slot| slot.attempt == attempt)?;
        Some(matches!(slot.state, ConnectionState::Connected(_)))
    }

    /// Withdraws the slot sign-in `attempt` of `id` if its program has not started: it waits for
    /// a click again. Whether it did.
    pub(super) fn withdraw_fleet_sign_in(&mut self, id: &str, attempt: u64) -> bool {
        let withdrawn = self.fleet_attempt_up(id, attempt) == Some(false)
            && self.cluster(id).is_some_and(|slot| slot.access.withdraw());
        if withdrawn {
            self.drop_background_attempt(id);
            let mut marked = false;
            if let Some(held) = self.fleet_slot_mut(id) {
                held.made = None;
                held.phase = Phase::SignIn(None);
                marked = std::mem::take(&mut held.was_disconnected);
            }
            if marked {
                self.disconnects.mark(id);
            }
        }
        withdrawn
    }

    /// Tells the holder of the connection where each cluster stands, once what the files say now
    /// is known: one that connected while a change waits to be read is not called connected yet.
    pub(super) fn publish_fleet_connects(&mut self) {
        self.answer_fleet_lost();
        let Some(current) = &self.fleet_connects.current else {
            return;
        };
        let slots: Vec<FleetSlot> = current
            .slots
            .iter()
            .map(|held| FleetSlot {
                cluster: held.cluster.clone(),
                state: self.fleet_slot_state(held),
            })
            .collect();
        current.shown.send_if_modified(|shown| {
            let changed = **shown != slots && (shown.is_empty() || self.definitions_settled());
            if changed {
                *shown = Arc::new(slots);
            }
            changed
        });
    }

    fn fleet_slot_state(&self, held: &Held) -> FleetSlotState {
        let id = held.cluster.as_str();
        match &held.phase {
            Phase::Out(state) => state.clone(),
            Phase::Left => FleetSlotState::LeftOut,
            Phase::Due => FleetSlotState::Connecting,
            Phase::SignIn(_) if self.fleet_queue_has(id) => FleetSlotState::SignInQueued,
            Phase::SignIn(_) => match self.fleet_sign_in(id) {
                Some(sign_in) => FleetSlotState::NeedsSignIn(sign_in),
                None => FleetSlotState::Refused("its sign-in command can't be checked".to_owned()),
            },
            Phase::Slot => match self.cluster(id) {
                Some(slot) if self.can_read_slot(id) && slot.discovery.is_some() => {
                    FleetSlotState::Connected
                }
                Some(slot) => match &slot.state {
                    ConnectionState::Failed(why) => FleetSlotState::Failed(why.clone()),
                    ConnectionState::Connected(_) | ConnectionState::Connecting => {
                        FleetSlotState::Connecting
                    }
                    // Selected or in a set, which nothing connects now: no more is done here.
                    _ => FleetSlotState::Refused("it is not connected".to_owned()),
                },
                None => FleetSlotState::Connecting,
            },
        }
    }

    /// Ends `id`'s slot sign-in for a Cancel of its click, if it is one of this connection's
    /// and its program has not started. `None` without one.
    pub(super) fn cancel_fleet_sign_in(&mut self, id: &str) -> Option<bool> {
        let attempt = self.fleet_slot(id)?.made?;
        self.cluster(id)
            .filter(|slot| slot.access.signed_in_once_access())?;
        self.fleet_attempt_up(id, attempt).filter(|up| !up)?;
        Some(self.withdraw_fleet_sign_in(id, attempt))
    }
}

#[cfg(test)]
#[path = "fleet_connect_tests.rs"]
mod tests;
