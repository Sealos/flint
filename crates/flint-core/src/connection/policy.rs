//! Whether a connection's credential may run now.
//!
//! Some credentials run a program: an exec plugin or an auth provider's command, at connect and
//! again whenever a token is due, on any request. A [`CredentialPolicy`] says which of them may
//! do that for a connection in a given [`Role`], and a [`CredentialGrant`] applies the answer to
//! one connection: before its credential is resolved, before a refresh starts, and while a
//! refresh runs, which a demotion ends. A denial fails closed: nothing is started or sent.
//!
//! A [`CredentialLease`] is one use of a grant. It ends at the first role the grant does not
//! allow, and a later return to an allowed role does not bring it back, however quickly it came.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};

use tokio::sync::watch;

use crate::auth_plugin::{RunQueue, SlotWaits};
use crate::cluster::{ClusterId, SendCheck, SignInStage};
use crate::credential::CredentialSource;

/// What a connection is to the app right now.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Role {
    /// The cluster the person is working in.
    Foreground,
    /// A cluster kept connected while another one is in front.
    Background,
    /// Its definition can't be confirmed for now. Reads already running go on, and the connection
    /// may return to another role when the pause ends.
    Paused,
    /// The connection was replaced or dropped. Final: no later role applies to it.
    Retired,
}

const ROLES: [Role; 4] = [
    Role::Foreground,
    Role::Background,
    Role::Paused,
    Role::Retired,
];

/// The current role, and how many times each role has been entered. The counts survive a change
/// a watcher did not get to see, which the role alone does not.
#[derive(Debug, Clone, Copy)]
struct RoleState {
    role: Role,
    entered: [u64; ROLES.len()],
}

impl RoleState {
    fn new(role: Role) -> Self {
        RoleState {
            role,
            entered: [0; ROLES.len()],
        }
    }
}

/// Which credentials may run, for a connection in a role. Asked often and from async code, so it
/// must answer at once.
pub(crate) trait CredentialPolicy: Send + Sync {
    fn may_run(&self, source: &CredentialSource, role: Role) -> bool;
}

/// Every credential may run in every role.
pub(crate) struct AlwaysAllow;

impl CredentialPolicy for AlwaysAllow {
    fn may_run(&self, _: &CredentialSource, _: Role) -> bool {
        true
    }
}

/// Credentials that run a program do so only for the foreground connection. Static credentials
/// and token files run nothing, so they are allowed in either role.
pub(crate) struct ForegroundOnly;

impl CredentialPolicy for ForegroundOnly {
    fn may_run(&self, source: &CredentialSource, role: Role) -> bool {
        !source.runs_a_command() || role == Role::Foreground
    }
}

/// A cluster the person chose to keep watching: its credential runs in the background role only,
/// so ending the access ends a running plugin. An auth provider's command can't be stopped once
/// it runs, so it never runs here.
pub(crate) struct KeptInBackground;

impl CredentialPolicy for KeptInBackground {
    fn may_run(&self, source: &CredentialSource, role: Role) -> bool {
        role == Role::Background && *source != CredentialSource::AuthProvider
    }
}

/// A running-set member the person chose to keep watching: as [`KeptInBackground`], and also
/// while it is selected, so a switch neither ends nor replaces its connection.
pub(crate) struct KeptMember;

impl CredentialPolicy for KeptMember {
    fn may_run(&self, source: &CredentialSource, role: Role) -> bool {
        matches!(role, Role::Foreground | Role::Background)
            && *source != CredentialSource::AuthProvider
    }
}

/// A running-set member the person signed in once from the set view: its credential may run in
/// the background, but the access's launch check lets its program start only once
/// ([`CredentialAccess::signed_in_once`]). An auth provider's command can't be stopped once it
/// runs, so it never runs here.
pub(crate) struct SignedInOnce;

impl CredentialPolicy for SignedInOnce {
    fn may_run(&self, source: &CredentialSource, role: Role) -> bool {
        !source.runs_a_command()
            || (role == Role::Background && *source != CredentialSource::AuthProvider)
    }
}

/// Told once when a kept connection's credential fails or is refused.
pub(crate) type OnCredentialFailure = Arc<dyn Fn() + Send + Sync>;

/// The plugins of kept connections: how many are running, so a quit can wait for them to be
/// killed, and the queue their unattended runs wait in ([`RunQueue`]). One app has one.
#[derive(Clone)]
pub(crate) struct PluginRuns {
    count: Arc<watch::Sender<usize>>,
    queue: RunQueue,
}

impl Default for PluginRuns {
    fn default() -> Self {
        PluginRuns {
            count: Arc::new(watch::channel(0).0),
            queue: RunQueue::default(),
        }
    }
}

impl PluginRuns {
    pub(crate) fn track(&self) -> PluginRun {
        self.count.send_modify(|count| *count += 1);
        PluginRun(Arc::clone(&self.count))
    }

    /// Resolves once none is running.
    pub(crate) async fn ended(&self) {
        let mut count = self.count.subscribe();
        let _ = count.wait_for(|running| *running == 0).await;
    }

    /// The queue unattended runs wait in.
    pub(crate) fn queue(&self) -> &RunQueue {
        &self.queue
    }
}

/// One plugin counted in [`PluginRuns`], until dropped.
pub(crate) struct PluginRun(Arc<watch::Sender<usize>>);

impl Drop for PluginRun {
    fn drop(&mut self) {
        self.0.send_modify(|count| *count -= 1);
    }
}

/// What a connection's server has answered since its plugin last ran.
#[derive(Default)]
struct ServerAnswers {
    served: AtomicBool,
    unavailable: AtomicBool,
}

/// A policy and the current role of one connection. Clones share the role, so whoever holds one
/// can change it while the connection is being made or used.
#[derive(Clone)]
pub(crate) struct CredentialAccess {
    policy: Arc<dyn CredentialPolicy>,
    role: Arc<watch::Sender<RoleState>>,
    answers: Arc<ServerAnswers>,
    /// Asked right before a credential's program starts, for a caller whose answer takes a wait.
    launch_check: Option<SendCheck>,
    /// Set for a kept connection: its first failure ends this access, so nothing retries.
    on_failure: Option<OnCredentialFailure>,
    /// Counts this connection's running plugins, for a kept connection.
    plugin_runs: Option<PluginRuns>,
    /// Made by [`Self::signed_in_once`].
    once: bool,
    /// Told when a connection signed in once is used up: its refused second start, a refused
    /// token or a failed run ([`Self::signed_in_once`]).
    on_spent: Option<OnCredentialFailure>,
    /// How its latest unattended run was ended at its deadline, if it was ([`DeadlineEnd`]).
    deadline_end: Arc<AtomicU8>,
    /// The sign-in slot its prompting runs wait for: a selection's and a Sign in click's.
    sign_in_slot: Option<SignInSlot>,
    /// How long its runs waited for that slot.
    slot_waits: SlotWaits,
    /// How far its program is in the connection being made ([`ProgramRun`]).
    program: Arc<watch::Sender<ProgramRun>>,
    /// Whether one of its programs started, or its runs were withdrawn before any did
    /// ([`LAUNCH_IDLE`], [`LAUNCHED`], [`WITHDRAWN`]): set by one compare-exchange, so a start and a
    /// withdrawal never both win.
    launch: Arc<AtomicU8>,
    /// Whether one of its programs gave a credential ([`CredentialLease::note_credential`]).
    credential_given: Arc<AtomicBool>,
    /// Set once the one start of an access signed in once was asked for, or the click was used
    /// up without it ([`Self::signed_in_once`]).
    once_used: Arc<AtomicBool>,
    /// A place in the line for the sign-in slot taken before its connection prepares
    /// ([`Self::reserve_sign_in`]), for its run to wait with.
    reserved: Arc<std::sync::Mutex<Option<crate::auth_plugin::Reservation>>>,
}

/// A connection attempt's place in the line for the sign-in slot
/// ([`CredentialAccess::reserve_sign_in`]): dropped with the attempt, it leaves the line unless
/// its run took it.
pub(crate) struct SignInReservation(Arc<std::sync::Mutex<Option<crate::auth_plugin::Reservation>>>);

impl Drop for SignInReservation {
    fn drop(&mut self) {
        let left = self
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take();
        // Outside the lock: leaving the line hands a slot given meanwhile to the next.
        drop(left);
    }
}

/// No program of the access has started, and it was not withdrawn.
const LAUNCH_IDLE: u8 = 0;
/// A program of the access started.
const LAUNCHED: u8 = 1;
/// The access was withdrawn before any program started: none ever does.
const WITHDRAWN: u8 = 2;

/// Retires a used-up access signed in once, and tells `on_spent` the first time.
fn retire_spent(roles: &watch::Sender<RoleState>, on_spent: &OnCredentialFailure) {
    let retired = roles.send_if_modified(|state| {
        let live = state.role != Role::Retired;
        if live {
            state.role = Role::Retired;
            state.entered[Role::Retired as usize] += 1;
        }
        live
    });
    if retired {
        on_spent();
    }
}

/// The app's sign-in slot ([`RunQueue::reserve`]), as one access's prompting runs wait for it.
#[derive(Clone)]
pub(crate) struct SignInSlot {
    pub(crate) queue: RunQueue,
    /// The cluster its runs sign in, which the clusters waiting behind them are told.
    pub(crate) cluster: ClusterId,
    /// The latest a wait for the slot may end: a Sign in click's window. A run past it starts
    /// nothing.
    pub(crate) by: Option<tokio::time::Instant>,
}

/// How far the credential's program is while a connection is made. A run dropped halfway (its
/// attempt ran out of time) stays [`Self::Running`], so the attempt can say what it waited for.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(crate) enum ProgramRun {
    #[default]
    NotStarted,
    /// It is about to start: it waits for the terminal, or is checked once more.
    Waiting,
    Running,
    /// kube resolves an auth provider's credential, and may run a command of its own for it.
    Provider,
    Ended,
}

/// How an unattended run was ended at its deadline
/// ([`crate::auth_plugin::UNATTENDED_DEADLINE`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum DeadlineEnd {
    /// Its program was running: it may wait for a browser sign-in nobody sees.
    Running,
    /// It was still waiting for its turn behind other runs: its program never started.
    Waiting,
}

impl DeadlineEnd {
    fn code(end: Option<Self>) -> u8 {
        match end {
            None => 0,
            Some(DeadlineEnd::Running) => 1,
            Some(DeadlineEnd::Waiting) => 2,
        }
    }

    fn of(code: u8) -> Option<Self> {
        match code {
            1 => Some(DeadlineEnd::Running),
            2 => Some(DeadlineEnd::Waiting),
            _ => None,
        }
    }
}

impl CredentialAccess {
    pub(crate) fn new(policy: Arc<dyn CredentialPolicy>, role: Role) -> Self {
        let (role, _) = watch::channel(RoleState::new(role));
        CredentialAccess {
            policy,
            role: Arc::new(role),
            answers: Arc::default(),
            launch_check: None,
            on_failure: None,
            plugin_runs: None,
            once: false,
            on_spent: None,
            deadline_end: Arc::default(),
            sign_in_slot: None,
            slot_waits: SlotWaits::default(),
            program: Arc::new(watch::channel(ProgramRun::default()).0),
            launch: Arc::new(AtomicU8::new(LAUNCH_IDLE)),
            credential_given: Arc::default(),
            once_used: Arc::default(),
            reserved: Arc::default(),
        }
    }

    /// This access, its runs waiting for the app's sign-in slot in `queue` first, for `cluster`:
    /// the selected cluster's, whose program may prompt. A kept connection's runs never take the
    /// slot: they wait in the unattended queue. `check`, if given, is asked once the slot came,
    /// right before the program starts: the definition may have changed during the wait.
    pub(crate) fn prompting(
        mut self,
        queue: RunQueue,
        cluster: ClusterId,
        check: Option<SendCheck>,
    ) -> Self {
        self.sign_in_slot = Some(SignInSlot {
            queue,
            cluster,
            by: None,
        });
        if check.is_some() {
            self.launch_check = check;
        }
        self
    }

    /// Whether a program of this access has been started.
    pub(crate) fn launched(&self) -> bool {
        self.launch.load(Ordering::SeqCst) == LAUNCHED
    }

    /// How far the sign-in of the connection being made is, or was when it ran out of time. None
    /// if it has not begun or is over.
    pub(crate) fn sign_in_stage(&self) -> Option<SignInStage> {
        match *self.program.borrow() {
            ProgramRun::NotStarted | ProgramRun::Ended => None,
            ProgramRun::Waiting => Some(SignInStage::Waiting),
            ProgramRun::Running => Some(SignInStage::Running),
            ProgramRun::Provider => Some(SignInStage::Provider),
        }
    }

    /// How far its program is, now and as it changes.
    pub(crate) fn program_runs(&self) -> watch::Receiver<ProgramRun> {
        self.program.subscribe()
    }

    /// Whether a program of this access ran and gave a credential, so a failure after it is not
    /// the program's.
    pub(crate) fn credential_given(&self) -> bool {
        self.credential_given.load(Ordering::SeqCst)
    }

    /// Withdraws this access's runs if none of its programs has started: from then on none
    /// starts. `false` if one already started, which the withdrawal can no longer stop.
    pub(crate) fn withdraw(&self) -> bool {
        match self.launch.compare_exchange(
            LAUNCH_IDLE,
            WITHDRAWN,
            Ordering::SeqCst,
            Ordering::SeqCst,
        ) {
            Ok(_) => true,
            Err(now) => now == WITHDRAWN,
        }
    }

    /// Takes this access's place in the line for the sign-in slot now, before its connection
    /// prepares (reads files, resolves its route), so no unattended run starts ahead of it
    /// meanwhile. Its run waits with that place ([`CredentialLease::take_reservation`]). The
    /// place is left once the result is dropped, if no run took it. `None` for an access whose
    /// runs take no slot, or one that has a place already.
    pub(crate) fn reserve_sign_in(&self) -> Option<SignInReservation> {
        let slot = self.sign_in_slot.as_ref().filter(|_| !self.unattended())?;
        let mut reserved = self
            .reserved
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if reserved.is_some() {
            return None;
        }
        *reserved = Some(slot.queue.reserve(slot.cluster.clone()));
        Some(SignInReservation(Arc::clone(&self.reserved)))
    }

    /// Access for a connection kept in the background with the person's consent. The first
    /// failure of its credential ends it and calls `on_failure`. `check` is asked right before
    /// each start of its program, and `runs` counts those running.
    pub(crate) fn consented(
        on_failure: OnCredentialFailure,
        check: Option<SendCheck>,
        runs: PluginRuns,
    ) -> Self {
        Self::kept(Arc::new(KeptInBackground), on_failure, check, runs)
    }

    /// [`Self::consented`], for a running-set member's own connection ([`KeptMember`]).
    pub(crate) fn consented_member(
        on_failure: OnCredentialFailure,
        check: Option<SendCheck>,
        runs: PluginRuns,
    ) -> Self {
        Self::kept(Arc::new(KeptMember), on_failure, check, runs)
    }

    fn kept(
        policy: Arc<dyn CredentialPolicy>,
        on_failure: OnCredentialFailure,
        check: Option<SendCheck>,
        runs: PluginRuns,
    ) -> Self {
        CredentialAccess {
            on_failure: Some(on_failure),
            launch_check: check,
            plugin_runs: Some(runs),
            ..Self::new(policy, Role::Background)
        }
    }

    /// Access for a running-set member's connection the person asked to sign in once, now
    /// ([`SignedInOnce`]). The person who clicked is there, so its program may open a browser,
    /// but it runs in the background with no input ([`Self::takes_no_input`]): it can't prompt,
    /// and its stdin is null. Before its one start, `verify`
    /// must accept the definition, and that start uses the click up whatever `verify` answers.
    /// Any later start is refused and retires the access for good, and `on_spent` is told, so
    /// nothing retries it and the member asks for a sign-in again. A token the server refuses,
    /// or a failed run, retires it the same way. The manager never keeps this access on a
    /// selected cluster.
    /// Its running program is counted in `runs`, so a quit waits for it to be killed.
    /// Its run is a prompting run of `cluster`: it waits for the app's sign-in slot first, until
    /// `window_ends` at the latest (the click's window), and then starts nothing if it is past.
    pub(crate) fn signed_in_once(
        verify: SendCheck,
        on_spent: OnCredentialFailure,
        runs: PluginRuns,
        cluster: ClusterId,
        window_ends: std::time::Instant,
    ) -> Self {
        let mut access = Self::new(Arc::new(SignedInOnce), Role::Background);
        let used = Arc::clone(&access.once_used);
        access.once = true;
        access.sign_in_slot = Some(SignInSlot {
            queue: runs.queue().clone(),
            cluster,
            by: Some(tokio::time::Instant::from_std(window_ends)),
        });
        access.plugin_runs = Some(runs);
        access.on_spent = Some(Arc::clone(&on_spent));
        // Weak: the check is held by the access it looks at.
        let roles = Arc::downgrade(&access.role);
        access.launch_check = Some(SendCheck::new(move || {
            let first = !used.swap(true, Ordering::SeqCst);
            if !first && let Some(roles) = roles.upgrade() {
                retire_spent(&roles, &on_spent);
            }
            let verify = verify.clone();
            Box::pin(async move {
                if first {
                    verify.refusal().await
                } else {
                    Err("its sign-in already ran once; sign in again".to_owned())
                }
            })
        }));
        access
    }

    /// [`Self::signed_in_once`] for `cluster`, with a check that refuses nothing.
    #[cfg(test)]
    pub(crate) fn clicked_for_tests(cluster: &str) -> Self {
        Self::signed_in_once(
            SendCheck::new(|| Box::pin(async { Ok(()) })),
            Arc::new(|| {}),
            PluginRuns::default(),
            cluster.to_owned(),
            std::time::Instant::now() + std::time::Duration::from_secs(60),
        )
    }

    /// Whether this is the access of a member signed in once ([`Self::signed_in_once`]).
    pub(crate) fn signed_in_once_access(&self) -> bool {
        self.once
    }

    /// Whether its program runs with no input: it may not prompt, and its stdin is null. A kept
    /// connection's ([`Self::unattended`]) and a member's signed in once.
    pub(crate) fn takes_no_input(&self) -> bool {
        self.unattended() || self.once
    }

    /// Whether this is a kept connection's access: nobody answers its program's prompts.
    pub(crate) fn unattended(&self) -> bool {
        self.on_failure.is_some()
    }

    /// How its latest unattended run was ended at its deadline
    /// ([`crate::auth_plugin::UNATTENDED_DEADLINE`]), if it was. A later run clears it.
    pub(crate) fn deadline_end(&self) -> Option<DeadlineEnd> {
        DeadlineEnd::of(self.deadline_end.load(Ordering::Relaxed))
    }

    /// Whether its latest unattended run was ended at its deadline while its program ran: its
    /// sign-in may need a browser.
    pub(crate) fn ran_out_of_time(&self) -> bool {
        self.deadline_end() == Some(DeadlineEnd::Running)
    }

    /// Whether its latest unattended run was ended at its deadline before its program started,
    /// still waiting behind other runs: nothing ran, so it is tried again.
    pub(crate) fn waited_out(&self) -> bool {
        self.deadline_end() == Some(DeadlineEnd::Waiting)
    }

    /// Ends a kept connection's access, or one signed in once, after a failure, telling its
    /// owner the first time. Does nothing for any other connection.
    fn credential_failed(&self) {
        let Some(on_failure) = self.on_failure.as_ref().or(self.on_spent.as_ref()) else {
            return;
        };
        let first = self.role.send_if_modified(|state| {
            let live = state.role != Role::Retired;
            if live {
                state.role = Role::Retired;
                state.entered[Role::Retired as usize] += 1;
            }
            live
        });
        if first {
            on_failure();
        }
    }

    /// [`AlwaysAllow`], for a connection in the foreground.
    pub(crate) fn always() -> Self {
        Self::new(Arc::new(AlwaysAllow), Role::Foreground)
    }

    /// How long its runs waited for the sign-in slot, which the time a connection has leaves
    /// out.
    pub(crate) fn slot_waits(&self) -> &SlotWaits {
        &self.slot_waits
    }

    /// [`Self::always`], with `check` asked right before a credential's program starts.
    pub(crate) fn always_checked(check: SendCheck) -> Self {
        CredentialAccess {
            launch_check: Some(check),
            ..Self::always()
        }
    }

    /// Changes the role, unless this access is retired. A refresh the new role does not allow is
    /// ended.
    pub(crate) fn set_role(&self, role: Role) {
        self.role.send_if_modified(|state| {
            let changed = state.role != role && state.role != Role::Retired;
            if changed {
                state.role = role;
                state.entered[role as usize] += 1;
            }
            changed
        });
    }

    /// Ends this access for good, for every clone of every client made under it.
    pub(crate) fn revoke(&self) {
        self.set_role(Role::Retired);
    }

    /// This access, for a connection whose credential comes from `source`.
    pub(crate) fn grant(&self, source: CredentialSource) -> CredentialGrant {
        CredentialGrant {
            access: self.clone(),
            source,
            refused: Arc::new(AtomicBool::new(false)),
        }
    }
}

/// [`CredentialAccess`] applied to one connection's credential.
#[derive(Clone)]
pub(crate) struct CredentialGrant {
    access: CredentialAccess,
    source: CredentialSource,
    /// A server answered 401 while this connection was in the background.
    refused: Arc<AtomicBool>,
}

impl CredentialGrant {
    fn allows(&self, role: Role) -> bool {
        self.access.policy.may_run(&self.source, role)
    }

    /// Whether this connection's credential can start a program.
    pub(crate) fn runs_a_command(&self) -> bool {
        self.source.runs_a_command()
    }

    /// Records a 401. The foreground has its own sign-in path, so only one outside it counts.
    pub(crate) fn note_refused(&self) {
        if self.access.role.borrow().role != Role::Foreground {
            self.refused.store(true, Ordering::Relaxed);
            self.access.credential_failed();
        }
    }

    /// A run of the credential's program failed.
    pub(crate) fn note_failed(&self) {
        self.access.credential_failed();
    }

    /// Records how the server answered a request.
    pub(crate) fn note_response(&self, status: http::StatusCode) {
        let answers = &self.access.answers;
        if status == http::StatusCode::UNAUTHORIZED {
            self.note_refused();
        } else if status == http::StatusCode::SERVICE_UNAVAILABLE {
            answers.unavailable.store(true, Ordering::Relaxed);
        } else if status.is_success() {
            answers.served.store(true, Ordering::Relaxed);
        }
    }

    /// Whether a kept connection's server has answered only 503 since its plugin last ran. One
    /// API that is down, as a missing metrics server is, does not count: others still answer.
    pub(crate) fn server_down(&self) -> bool {
        let answers = &self.access.answers;
        self.unattended()
            && answers.unavailable.load(Ordering::Relaxed)
            && !answers.served.load(Ordering::Relaxed)
    }

    /// The plugin is about to run again: only answers from now on say anything of its token.
    pub(crate) fn refresh_starting(&self) {
        let answers = &self.access.answers;
        answers.served.store(false, Ordering::Relaxed);
        answers.unavailable.store(false, Ordering::Relaxed);
    }

    /// Whether nobody is looking at this connection: a kept one. Its program gets no stdin, and
    /// a credential it can't use counts as a failure.
    pub(crate) fn unattended(&self) -> bool {
        self.access.on_failure.is_some()
    }

    /// [`CredentialAccess::takes_no_input`].
    pub(crate) fn takes_no_input(&self) -> bool {
        self.access.takes_no_input()
    }

    /// Whether a 401 was recorded since this was last asked.
    pub(crate) fn take_refused(&self) -> bool {
        self.refused.swap(false, Ordering::Relaxed)
    }

    /// Whether the credential may run now.
    pub(crate) fn allowed(&self) -> bool {
        // Copied out, so the policy runs without the channel's lock.
        let role = self.access.role.borrow().role;
        self.allows(role)
    }

    /// Whether some role would stop this credential.
    fn can_be_denied(&self) -> bool {
        !ROLES.iter().all(|role| self.allows(*role))
    }

    /// One use of the credential, from now until the grant is first denied.
    pub(crate) fn lease(&self) -> CredentialLease {
        let state = *self.access.role.borrow();
        CredentialLease {
            began_allowed: self.allows(state.role),
            entered: state.entered,
            grant: self.clone(),
        }
    }

    /// Resolves once the credential may no longer run, at once if it may not now.
    #[cfg(test)]
    pub(crate) async fn revoked(&self) {
        self.lease().revoked().await;
    }
}

/// One use of a [`CredentialGrant`]: a login, a refresh, a write's check, or the life of a
/// connection whose command cannot be stopped. Once ended it stays ended.
#[derive(Clone)]
pub(crate) struct CredentialLease {
    grant: CredentialGrant,
    began_allowed: bool,
    /// [`RoleState::entered`] when it began.
    entered: [u64; ROLES.len()],
}

impl CredentialLease {
    fn holds_in(&self, state: &RoleState) -> bool {
        self.began_allowed
            && ROLES.iter().all(|role| {
                self.grant.allows(*role)
                    || state.entered[*role as usize] == self.entered[*role as usize]
            })
    }

    /// Whether no role the grant denies has been entered since this began.
    pub(crate) fn holds(&self) -> bool {
        let state = *self.grant.access.role.borrow();
        self.holds_in(&state)
    }

    /// Runs `start` if this still holds. No lock is kept while it runs, since `start` can stall
    /// (a spawn from a network mount) and a role change must never wait on it. A change that lands
    /// after this check finds `start` already begun, and [`Self::revoked`] then ends what it began.
    /// An access withdrawn ([`CredentialAccess::withdraw`]) starts nothing, and once one start
    /// won, a withdrawal loses: one compare-exchange decides.
    pub(crate) fn start_if_held<T>(&self, start: impl FnOnce() -> T) -> Option<T> {
        if !self.holds() {
            return None;
        }
        let launch = &self.grant.access.launch;
        match launch.compare_exchange(LAUNCH_IDLE, LAUNCHED, Ordering::SeqCst, Ordering::SeqCst) {
            Ok(_) | Err(LAUNCHED) => Some(start()),
            Err(_) => None,
        }
    }

    /// Records how far the program of the connection being made is ([`ProgramRun`]).
    pub(crate) fn note_program(&self, run: ProgramRun) {
        self.grant.access.program.send_replace(run);
    }

    /// A program of the access ran and gave a credential Flint can use.
    pub(crate) fn note_credential(&self) {
        let access = &self.grant.access;
        access.credential_given.store(true, Ordering::SeqCst);
    }

    /// Whether this is the access of a click whose one start was already asked for or used up
    /// ([`CredentialAccess::signed_in_once`]): a run under it can only be refused.
    pub(crate) fn once_used(&self) -> bool {
        let access = &self.grant.access;
        access.once && access.once_used.load(Ordering::SeqCst)
    }

    /// Uses up the click of an access signed in once without starting anything: retires it and
    /// tells its `on_spent`, so the cluster asks for a sign-in again. Nothing for another access.
    pub(crate) fn spend_once(&self) {
        let access = &self.grant.access;
        if !access.once {
            return;
        }
        access.once_used.store(true, Ordering::SeqCst);
        if let Some(on_spent) = &access.on_spent {
            retire_spent(&access.role, on_spent);
        }
    }

    /// Why the credential's program must not start now, if the access has a check that says so.
    pub(crate) async fn launch_refusal(&self) -> Option<String> {
        match &self.grant.access.launch_check {
            Some(check) => check.refusal().await.err(),
            None => None,
        }
    }

    /// [`CredentialGrant::unattended`].
    pub(crate) fn unattended(&self) -> bool {
        self.grant.unattended()
    }

    /// [`CredentialAccess::takes_no_input`].
    pub(crate) fn takes_no_input(&self) -> bool {
        self.grant.takes_no_input()
    }

    /// Counts a plugin as running until the returned value is dropped, for a kept connection.
    pub(crate) fn track_run(&self) -> Option<PluginRun> {
        self.grant
            .access
            .plugin_runs
            .as_ref()
            .map(PluginRuns::track)
    }

    /// [`CredentialGrant::note_failed`].
    pub(crate) fn note_failed(&self) {
        self.grant.note_failed();
    }

    /// How an unattended run ended at its deadline ([`CredentialAccess::deadline_end`]), or
    /// `None` as a new one begins. Set before a failure is told, so whoever hears of it can say
    /// why.
    pub(crate) fn note_deadline_end(&self, end: Option<DeadlineEnd>) {
        self.grant
            .access
            .deadline_end
            .store(DeadlineEnd::code(end), Ordering::Relaxed);
    }

    /// The sign-in slot this lease's program waits for before it starts: a prompting run's, which
    /// someone asked for. `None` for a kept connection's, whose run nobody watches.
    pub(crate) fn sign_in_slot(&self) -> Option<&SignInSlot> {
        let access = &self.grant.access;
        access
            .sign_in_slot
            .as_ref()
            .filter(|_| !access.unattended())
    }

    /// The place in the line for the sign-in slot its access took before preparing, if one is
    /// still there ([`CredentialAccess::reserve_sign_in`]).
    pub(crate) fn take_reservation(&self) -> Option<crate::auth_plugin::Reservation> {
        self.grant
            .access
            .reserved
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take()
    }

    /// How long this lease's access has waited for the sign-in slot.
    pub(crate) fn slot_waits(&self) -> &SlotWaits {
        &self.grant.access.slot_waits
    }

    /// The queue this lease's program waits in before it starts: a kept connection's, whose run
    /// nobody watches. `None` for a run someone asked for.
    pub(crate) fn run_queue(&self) -> Option<&RunQueue> {
        let access = &self.grant.access;
        access
            .plugin_runs
            .as_ref()
            .filter(|_| access.unattended())
            .map(PluginRuns::queue)
    }

    /// Whether the credential behind this can be stopped by a role at all.
    pub(crate) fn can_be_denied(&self) -> bool {
        self.grant.can_be_denied()
    }

    /// Resolves once this has ended, at once if it already has.
    pub(crate) async fn revoked(&self) {
        let mut changes = self.grant.access.role.subscribe();
        loop {
            let state = *changes.borrow_and_update();
            if !self.holds_in(&state) || changes.changed().await.is_err() {
                return;
            }
        }
    }
}

#[cfg(test)]
#[path = "policy_tests.rs"]
mod tests;
