//! One sign-in of a cluster, asked for from the set view (a running-set member) or from its
//! fleet home card (a cluster kept watching).
//!
//! A cluster whose credential runs a program waits for a sign-in in the background unless it has
//! keep-watching consent (ADR-0012). The person can still sign it in once, now: the click is the
//! consent for that one start of its program, bound to the definition, server and program the
//! view showed. It is held in memory only until the program starts, at most [`SIGN_IN_WINDOW`]
//! after the click, and never saved. The connection it makes runs nothing more in the background
//! ([`CredentialAccess::signed_in_once`]): once its token is due, or the server refuses it, the
//! cluster waits for a sign-in again. It turns no background sign-in on.

// module-tests: keep_watching_tests.rs (and watched_sign_in_tests.rs; flint-e2e's
// member_sign_in.rs, on the fake API)

use std::sync::Arc;
use std::time::{Duration, Instant};

use super::sign_in_queue::QueuedRun;
use super::{ClusterId, ClusterManager, Internal};
use crate::cluster::SendCheck;
use crate::connection::member::{
    AttemptOutcome, MemberAction, MemberEvent, MemberState, ServerIdentity,
};
use crate::connection::policy::{CredentialAccess, Role};
use crate::handle::ConnectionState;
use crate::handle::{AdmittedMember, Event, FailedNext};
use crate::keep_watching::{KeepWatching, PluginConsent, SignIn};

/// How long a sign-in asked for waits for its program to start. Attempts start within seconds;
/// one that starts later runs nothing, and the cluster asks for a sign-in again.
const SIGN_IN_WINDOW: Duration = Duration::from_secs(60);

/// Why a member whose Sign in click was withdrawn waits for a sign-in.
const SIGN_IN_CANCELED: &str = "sign-in canceled";

/// A click made at `clicked`, as the sign-in window counts it, while that window is still open:
/// never later than now, so a click can't stretch it. `None` once it is [`SIGN_IN_WINDOW`] old.
pub(super) fn click_in_time(clicked: Instant) -> Option<Instant> {
    let asked = clicked.min(Instant::now());
    (asked.elapsed() < SIGN_IN_WINDOW).then_some(asked)
}

/// `launch`, the launch check of a sign-in clicked at `asked`, also refused once that click is
/// [`SIGN_IN_WINDOW`] old: before the files are read, and again after, since reading them may
/// take a while. Both entry points start their one plugin run under it.
fn within_window(asked: Instant, launch: SendCheck) -> SendCheck {
    SendCheck::new(move || {
        let launch = launch.clone();
        Box::pin(async move {
            let too_old = || "its sign-in was asked for too long ago; sign in again".to_owned();
            if asked.elapsed() >= SIGN_IN_WINDOW {
                return Err(too_old());
            }
            launch.refusal().await?;
            if asked.elapsed() >= SIGN_IN_WINDOW {
                return Err(too_old());
            }
            Ok(())
        })
    })
}

/// The refusal of a click [`click_in_time`] no longer counts.
pub(super) fn click_too_old(id: &str) -> String {
    format!("\"{id}\": that Sign in was clicked too long ago. Sign in again.")
}

/// A sign-in the person asked for, until the member's next attempt takes it.
pub(super) struct PendingSignIn {
    /// Sealed over the plugin definition the view showed, and the program it ran then.
    pub(super) consent: Arc<PluginConsent>,
    /// The context's whole definition when asked.
    pub(super) fingerprint: Option<u64>,
    pub(super) server: ServerIdentity,
    /// The click's instant: the sign-in window runs from here.
    pub(super) asked: Instant,
    /// For a fleet run's slot ([`ClusterManager::start_fleet_sign_in`]): the queue's run it is,
    /// and the count of the cluster's ended grants at the click. `None` for a set's member.
    pub(super) run: Option<(QueuedRun, u64)>,
}

impl ClusterManager {
    /// Signs member `member` in once, now, if it waits for a sign-in and is still exactly what
    /// the view showed: the member admitted to the open set, on the definition `definition` and,
    /// for an exec plugin, the plugin definition `shown`, both as its
    /// [`KeepWatchView`](crate::keep_watching::KeepWatchView) names them. The sign-in window runs
    /// from `clicked`, the click's instant. Anything else is refused and runs nothing.
    pub(super) fn sign_in_member(
        &mut self,
        member: &AdmittedMember,
        definition: Option<u64>,
        shown: Option<u64>,
        clicked: Instant,
    ) -> Result<(), String> {
        let id = member.context();
        let changed = || format!("\"{id}\" changed. Check its sign-in and try again.");
        let Some(asked) = click_in_time(clicked) else {
            return Err(click_too_old(id));
        };
        if let Some(why) = self.member_changed(member) {
            return Err(why);
        }
        let Some(running) = self.members.get(id) else {
            return Err(format!("\"{id}\" is not in the open set."));
        };
        if *running.server() != ServerIdentity::new(member.server())
            || !self.member_on_its_server(id)
        {
            return Err(changed());
        }
        // One that failed waits for it too, when only its sign-in brings it back.
        let waiting = match running.state() {
            MemberState::SignInNeeded { .. } => true,
            MemberState::Failed { .. } => self.failed_next(id) == FailedNext::SignIn,
            _ => false,
        };
        let paused = running.paused().is_some();
        if let Some(why) = self.sign_in_held(id, definition, paused) {
            return Err(why);
        }
        if self.disconnects.holds(id) {
            return Err(format!(
                "\"{id}\" is disconnected. Select it to connect first."
            ));
        }
        if !waiting {
            return Err(format!("\"{id}\" is not waiting for a sign-in."));
        }
        let fingerprint = self.cluster(id).and_then(|slot| slot.fingerprint);
        match &*self.sign_in(id) {
            // Nothing runs: the attempt only tries the credential again.
            SignIn::Static => {}
            SignIn::Plugin(_) => {
                let consent = self.seal_shown_plugin(id, shown.ok_or_else(changed)?)?;
                self.signing_in.insert(
                    id.to_owned(),
                    PendingSignIn {
                        consent: Arc::new(consent),
                        fingerprint,
                        server: ServerIdentity::new(member.server()),
                        asked,
                        run: None,
                    },
                );
            }
            SignIn::Provider => {
                return Err(format!(
                    "\"{id}\" signs in through an auth provider, which Flint runs only for the \
                     selected cluster. Select it to sign in."
                ));
            }
            SignIn::Unknown => return Err(format!("\"{id}\" has a user Flint can't read.")),
        }
        let now = Instant::now();
        self.apply_member(id, MemberEvent::ConnectionLost, now);
        // Started at once, not queued behind the background attempts waiting for a slot: its run
        // goes ahead of theirs at the sign-in slot, which it would otherwise reach after them.
        self.carry_out(id, MemberAction::StartNow, now);
        self.pump_members(now);
        Ok(())
    }

    /// Withdraws `id`'s Sign in click, from its home card or the set view, while its run still
    /// waits for the sign-in slot: its connection ends before its program starts, nothing is
    /// counted as failed, and the cluster asks for a sign-in again. The withdrawal and the
    /// program's start are decided by one compare-exchange ([`CredentialAccess::withdraw`]):
    /// once its program started, the Cancel says so and changes nothing.
    pub(super) fn cancel_sign_in(&mut self, id: &str) {
        self.withdraw_sign_in(id);
        // Last: until what it is for is gone, the Cancel itself holds back every start.
        self.kept_grants().cancel_handled(id);
    }

    fn withdraw_sign_in(&mut self, id: &str) {
        let started = || Event::Error(format!("\"{id}\"'s sign-in already started."));
        // The selected cluster's own sign-in waiting: its Cancel, as in the main area.
        if self.active.as_deref() == Some(id) {
            let Some(slot) = self
                .cluster(id)
                .filter(|slot| matches!(slot.state, ConnectionState::Connecting))
            else {
                return;
            };
            if !slot.access.withdraw() {
                self.emit(started());
                return;
            }
            let generation = slot.generation;
            self.cancel_connection(id, generation);
            return;
        }
        match self.cancel_kept_sign_in(id) {
            Some(true) => {
                self.queued_sign_in_canceled(id);
                self.publish_keep_watching();
                return;
            }
            Some(false) => {
                self.emit(started());
                return;
            }
            // Withdrawn at the click already, and gone since: no queue runs it either.
            None => match self.cancel_fleet_sign_in(id) {
                Some(false) => {
                    self.emit(started());
                    return;
                }
                _ => self.queued_sign_in_canceled(id),
            },
        }
        let Some(slot) = self.cluster(id) else {
            return;
        };
        let queued = self.members.contains_key(id)
            && slot.access.signed_in_once_access()
            && matches!(slot.state, ConnectionState::Connecting);
        if !queued {
            return;
        }
        if !slot.access.withdraw() {
            self.emit(started());
            return;
        }
        slot.access.revoke();
        let reason = crate::cluster::SafeErrorText::reduced(SIGN_IN_CANCELED);
        let attempt = self.stop_attempt(id, reason.clone());
        let outcome = AttemptOutcome::AuthRejected(reason.clone());
        self.finish_member_attempt(id, attempt, outcome, Instant::now());
        self.emit(Event::ConnectionChanged {
            cluster: id.to_owned(),
            state: ConnectionState::Failed(reason),
        });
        self.reconcile(id);
    }

    /// Why `id` can't sign in once now, if so: held under an old proxy setting, paused (also
    /// when `paused` says so), not confirmed, on another definition than `definition`,
    /// or selected. Both entry points ask this; a set member's also asks whether it was
    /// disconnected.
    fn sign_in_held(&self, id: &str, definition: Option<u64>, paused: bool) -> Option<String> {
        if let Some(why) = self.sign_in_changed(id, definition, paused) {
            return Some(why);
        }
        (self.active.as_deref() == Some(id))
            .then(|| format!("\"{id}\" is selected: it signs in as the selected cluster."))
    }

    /// [`Self::sign_in_held`] leaving out whether `id` is selected: why what its Sign in was
    /// drawn with no longer stands.
    pub(super) fn sign_in_changed(
        &self,
        id: &str,
        definition: Option<u64>,
        paused: bool,
    ) -> Option<String> {
        let Some(slot) = self.cluster(id) else {
            return Some(format!("cluster \"{id}\" no longer exists"));
        };
        // Loaded under a proxy setting no longer in use: nothing starts on it until a load
        // replaces it.
        if slot.proxy_generation != crate::connection::proxy::generation() {
            return Some(format!(
                "\"{id}\" is reconnecting under the new proxy setting. Try again once it has."
            ));
        }
        if paused
            || self.paused(id)
            || self.unsettled(id)
            || !self
                .contexts
                .shown(id, slot.info.server.as_deref())
                .confirmed
        {
            return Some(format!(
                "\"{id}\" can't sign in while a kubeconfig file defining it is unreadable."
            ));
        }
        if slot.fingerprint.is_none() || slot.fingerprint != definition {
            return Some(format!(
                "\"{id}\" changed. Check its sign-in and try again."
            ));
        }
        None
    }

    /// Signs cluster `id`, kept watching, in once, now, from its fleet home card, if it waits for
    /// a sign-in and is still exactly what the card showed: at `server`, on the definition
    /// `definition` and the plugin definition `shown`, as its
    /// [`KeepWatchView`](crate::keep_watching::KeepWatchView) names them. Its kept connection
    /// starts at once, with access for that one start of the plugin
    /// ([`Self::start_kept_once`]). `revoked` is the count of `id`'s ended grants at the click:
    /// a stop or disconnect since refuses it. The sign-in window runs from `clicked`, the click's
    /// instant. Anything else is refused and runs nothing. A member of the open set signs in from
    /// the set view ([`Self::sign_in_member`]).
    pub(super) fn sign_in_watched(
        &mut self,
        id: &str,
        server: &str,
        definition: Option<u64>,
        shown: Option<u64>,
        revoked: u64,
        clicked: Instant,
    ) -> Result<(), String> {
        let changed = || format!("\"{id}\" changed. Check its sign-in and try again.");
        let Some(asked) = click_in_time(clicked) else {
            return Err(click_too_old(id));
        };
        let Some(slot) = self.cluster(id) else {
            return Err(format!("cluster \"{id}\" no longer exists"));
        };
        if slot.info.server.as_deref() != Some(server) {
            return Err(changed());
        }
        let grant_server = slot.info.grant_server();
        if let Some(why) = self.sign_in_held(id, definition, false) {
            return Err(why);
        }
        if self.members.contains_key(id) {
            return Err(format!(
                "\"{id}\" is in the open set. Sign it in from the set view."
            ));
        }
        // Kept watching for the route it has now: another route is turned on again, not signed
        // in.
        let route = self.kept_route(id);
        if route.is_none() || route != grant_server.as_deref() {
            return Err(changed());
        }
        // Past the cap, a file edited by hand starts only the first ones.
        if !self.admitted(id) {
            return Err(crate::keep_watching::too_many_watched());
        }
        if self.kept_grants().revocations(id) != revoked {
            return Err(format!("\"{id}\" was stopped. Sign in again."));
        }
        let waiting = matches!(
            self.keep_status(id),
            KeepWatching::NeedsConfirming | KeepWatching::SignInNeeded
        );
        if !waiting || self.keep.has_feed(id) {
            return Err(format!("\"{id}\" is not waiting for a sign-in."));
        }
        let consent = match &*self.sign_in(id) {
            SignIn::Plugin(_) => self.seal_shown_plugin(id, shown.ok_or_else(changed)?)?,
            SignIn::Static => {
                return Err(format!(
                    "\"{id}\" runs no sign-in command. Select it to connect."
                ));
            }
            SignIn::Provider => {
                return Err(format!(
                    "\"{id}\" signs in through an auth provider, which Flint runs only for the \
                     selected cluster. Select it to sign in."
                ));
            }
            SignIn::Unknown => return Err(format!("\"{id}\" has a user Flint can't read.")),
        };
        if !self.start_kept_once(id, Arc::new(consent), asked, revoked, None) {
            return Err(format!("\"{id}\" can't sign in now."));
        }
        Ok(())
    }

    /// Starts `id`'s kept connection under `consent`, the seal of a click at `asked`, with access
    /// for one start of its plugin and no input ([`CredentialAccess::signed_in_once`]). Right
    /// before the plugin starts, the click must be under [`SIGN_IN_WINDOW`] old and the files as
    /// they are then must still define what it sealed ([`within_window`]). A second start is
    /// refused and stops the feed as a failure ([`Self::kept_failed`]), so nothing retries it and
    /// the cluster waits for a sign-in again. Returns whether the feed started: nothing starts
    /// for a cluster whose kept feed may not run now. `queued`: the sign-in queue it runs for.
    pub(super) fn start_kept_once(
        &mut self,
        id: &str,
        consent: Arc<PluginConsent>,
        asked: Instant,
        revoked: u64,
        queued: Option<QueuedRun>,
    ) -> bool {
        if !self.kept_feed_room(id) {
            return false;
        }
        let (queue, others) = queued.map(|run| (run.queue, run.others)).unzip();
        let check = self.launch_check_among(id, Arc::clone(&consent), others.unwrap_or_default());
        let verify = within_window(asked, check);
        let attempt = self.next_kept_attempt();
        let spent = self.internal_tx.clone();
        let cluster = id.to_owned();
        let access = CredentialAccess::signed_in_once(
            verify,
            Arc::new(move || {
                let _ = spent.send(Internal::KeepWatchFailed {
                    cluster: cluster.clone(),
                    attempt,
                });
            }),
            self.kept_grants().runs(),
            id.to_owned(),
            asked + SIGN_IN_WINDOW,
        );
        if let Some(queue) = queue {
            self.kept_grants().admit_queue_run(queue, &access);
        }
        self.launch_kept(id, attempt, access, Some((consent, revoked)));
        self.publish_keep_watching();
        true
    }

    /// Takes the sign-in asked for `id`, as the access of its attempt starting now in `role`, if
    /// it still holds: asked within [`SIGN_IN_WINDOW`], on the same definition and server,
    /// confirmed, and for the program the click saw. A fleet run's slot takes its turn in the
    /// sign-in queue here too. A selected member signs in as the selected cluster and uses none.
    /// Anything else leaves the attempt without it, so the plugin is refused and the cluster
    /// waits for a sign-in again.
    pub(super) fn take_member_sign_in(
        &mut self,
        id: &str,
        role: Role,
        attempt: u64,
    ) -> Option<CredentialAccess> {
        let pending = self.signing_in.remove(id)?;
        if role != Role::Background {
            return None;
        }
        let slot = self.cluster(id)?;
        let in_time = pending.asked.elapsed() < SIGN_IN_WINDOW;
        // A member's slot shows the server the member is bound to; a fleet run's, the one sealed.
        let on_server = match &pending.run {
            Some(_) => slot
                .info
                .server
                .as_deref()
                .is_some_and(|server| ServerIdentity::new(server) == pending.server),
            None => {
                self.member_on_its_server(id)
                    && self
                        .members
                        .get(id)
                        .is_some_and(|member| *member.server() == pending.server)
            }
        };
        let holds = slot.fingerprint == pending.fingerprint
            && on_server
            && !self.paused(id)
            && !self.unsettled(id)
            && self
                .contexts
                .shown(id, slot.info.server.as_deref())
                .confirmed
            && matches!(
                &*self.sign_in(id),
                SignIn::Plugin(definition) if pending.consent.holds(definition)
            );
        if !in_time || !holds {
            if holds {
                // A member with standing keep-watching consent signs in under it instead
                // (`request_member_attempt`): nothing to sign in again.
                if self.member_consent(id).is_none() {
                    self.emit(Event::Error(format!(
                        "\"{id}\" did not start its sign-in in time. Sign in again."
                    )));
                }
            } else {
                self.emit(Event::Error(format!(
                    "\"{id}\" changed before its sign-in started. Sign in again."
                )));
            }
            return None;
        }
        // The launch check reads the files again right before the program starts, as a
        // background sign-in's does, and the click must still be in its window then.
        let (run, revoked) = pending.run.unzip();
        let (queue, others) = run.map(|run| (run.queue, run.others)).unzip();
        let check = self.launch_check_among(id, pending.consent, others.unwrap_or_default());
        let check = within_window(pending.asked, check);
        let spent = self.internal_tx.clone();
        let grants = self.kept_grants();
        let cluster = id.to_owned();
        let access = CredentialAccess::signed_in_once(
            check,
            Arc::new(move || {
                let _ = spent.send(Internal::MemberSignInSpent {
                    cluster: cluster.clone(),
                    attempt,
                });
            }),
            grants.runs(),
            id.to_owned(),
            pending.asked + SIGN_IN_WINDOW,
        );
        // Held with the members' grants: a quit or a new kubeconfig file list kills its program.
        grants.admit_member(id, &access);
        if let Some(queue) = queue {
            grants.admit_queue_run(queue, &access);
            self.admit_fleet_sign_in(id, &access);
        }
        // After the admission: an end of the grant from now on finds this access there.
        if revoked.is_some_and(|count| grants.revocations(id) != count) {
            access.revoke();
        }
        Some(access)
    }

    /// Clusters whose slot's connection one sign-in made, from the set view or for a fleet run:
    /// up, and also those still connecting.
    pub(super) fn signed_in_once_slots(&self) -> Vec<ClusterId> {
        self.clusters
            .iter()
            .filter(|slot| {
                slot.access.signed_in_once_access()
                    && matches!(
                        slot.state,
                        ConnectionState::Connected(_) | ConnectionState::Connecting
                    )
            })
            .map(|slot| slot.info.name.clone())
            .collect()
    }

    /// Forgets a sign-in asked for `id` and not yet started.
    pub(super) fn drop_member_sign_in(&mut self, id: &str) {
        self.signing_in.remove(id);
    }

    /// Forgets every sign-in asked for and not yet started: what they were asked on is gone.
    pub(super) fn drop_member_sign_ins(&mut self) {
        self.signing_in.clear();
        self.end_sign_in_queue("Flint is reading its clusters again. Sign in again.".to_owned());
    }
}
