//! Exec auth plugins (`aws eks get-token`, `gke-gcloud-auth-plugin`, `kubelogin`, …), run by
//! Flint instead of kube so that a plugin that hangs can be ended.
//!
//! kube 5.1 runs the plugin with a blocking `Command::output()`, when it builds the client and
//! again at every token refresh. A timeout around that only stops the wait: the blocking thread
//! and the plugin process live on until the plugin exits by itself, and every retry starts
//! another. Here the plugin is a tokio child in a process group of its own. Dropping the future
//! that waits for it (a timeout, a cancelled connection attempt) kills the group, so the plugin and
//! whatever it started, and tokio reaps the plugin. No blocking thread is involved.
//!
//! The group is only ever killed while its leader (the plugin) is not reaped yet, so its id cannot
//! name another group: the output is read to its end first, and the plugin is reaped last. A
//! descendant that left the group (a caching daemon) and keeps the output open gets
//! [`DRAIN_GRACE`] after the plugin exits; then what the plugin printed is used as it is.
//!
//! A plugin that may prompt, while Flint runs in the foreground of a terminal, is given that
//! terminal once it started (its group becomes the terminal's foreground group; one such plugin at
//! a time) and Flint takes it back after:
//! the plugin can still ask for a password, and still dies with its group.
//!
//! Otherwise this follows kube's `auth_exec` (kube-client 5.1): the same arguments, environment,
//! `KUBERNETES_EXEC_INFO` and interactive handling, YAML-tolerant parsing, kube's precedence of
//! credentials, a token refreshed a minute before it expires, and kube's error values
//! ([`AuthError`]), so errors read as before.

use std::collections::HashMap;
use std::os::fd::{AsRawFd as _, OwnedFd, RawFd};
use std::path::PathBuf;
use std::process::Stdio;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use base64::Engine;
use futures::FutureExt as _;
use futures::future::{BoxFuture, Shared};
use http::header::AUTHORIZATION;
use http::{HeaderValue, Request};
use jiff::{SignedDuration, Timestamp};
use kube::client::AuthError;
use kube::config::{ExecConfig, ExecInteractiveMode};
use secrecy::{ExposeSecret as _, SecretString};
use serde::Deserialize;
use tokio::io::{AsyncRead, AsyncReadExt as _};
use tower::BoxError;
use tower::filter::{AsyncFilterLayer, AsyncPredicate};

use crate::cluster::{CONNECT_TIMEOUT, PluginProblem};
use crate::connection::policy::{
    CredentialGrant, CredentialLease, DeadlineEnd, ProgramRun, SignInSlot,
};
use crate::connection::proxy::PluginVariable;
use crate::redact;

mod run_queue;

pub(crate) use run_queue::{
    Reservation, RunQueue, SignInHold, SignInWaits, SlotWaits, Turn, UNATTENDED_DEADLINE,
    timeout_excluding_waits,
};

/// A token this close to its expiry is refreshed first, as kube does.
const REFRESH_MARGIN: SignedDuration = SignedDuration::from_secs(60);
/// The most a plugin may print on stdout: an `ExecCredential` is a few KiB.
const STDOUT_CAP: usize = 1024 * 1024;
/// The most a plugin may print on stderr when it is captured.
const STDERR_CAP: usize = 64 * 1024;
/// How long the output may stay open after the plugin exited (held by something it started).
pub(crate) const DRAIN_GRACE: Duration = Duration::from_secs(1);
/// How often a running plugin is checked for having exited, while its output is still open.
const EXIT_POLL: Duration = Duration::from_millis(25);
/// How long a run's turn or sign-in slot is kept after its plugin ended or was killed, for the
/// plugin and what it left in its group to be gone, so the next run does not meet them. A group
/// still there then is killed, and the turn or slot goes on.
const REAP_BOUND: Duration = Duration::from_secs(10);
/// How often a plugin that must prompt checks whether Flint came to the foreground.
const FOREGROUND_POLL: Duration = Duration::from_millis(100);
/// How long a prompting plugin waits for another one to give the terminal back.
pub(crate) const TERMINAL_WAIT: Duration = Duration::from_millis(1500);
/// After a refresh of a plugin that may prompt timed out, refreshes fail at once for this long,
/// so a browser login nobody completes does not open again every minute.
const PROMPT_BACK_OFF: Duration = Duration::from_secs(5 * 60);

/// How [`AuthError::AuthExec`] texts of Flint's own start, so [`problem`] can read them: kube's
/// texts there may quote the plugin's output, Flint's name only the plugin's program.
const TIMED_OUT: &str = "flint:timed-out:";
const OUT_OF_TIME: &str = "flint:out-of-time:";
const WAITED_OUT: &str = "flint:waited-out:";
const TOO_LARGE: &str = "flint:too-large:";
const RESTING: &str = "flint:resting:";
const STOPPED: &str = "flint:stopped:";
const NOT_ALLOWED: &str = "flint:not-allowed";
/// A launch check's refusal for a program that is not there to start: told as the start's own
/// "not found" ([`refused`]), so the error names the missing plugin.
pub(crate) const PROGRAM_MISSING: &str = "flint:program-missing";
const NOT_EXECUTABLE: &str = "flint:not-executable:";
const DIRECTORY: &str = "flint:directory:";

/// A launch check's refusal for a program whose file is there but may not be executed. It names
/// the program by the file name of `command`, the command as the kubeconfig sets it
/// ([`crate::redact::command_name`]), never by the path a search found: that path's directory
/// can name the home folder. A command with no file name is not named.
pub(crate) fn not_executable(command: &str) -> String {
    let name = redact::command_name(command).unwrap_or_default();
    format!("{NOT_EXECUTABLE}{name}")
}

/// A launch check's refusal for a program whose path is a directory, named as
/// [`not_executable`] names it.
pub(crate) fn directory(command: &str) -> String {
    let name = redact::command_name(command).unwrap_or_default();
    format!("{DIRECTORY}{name}")
}

/// What a plugin run returned.
#[derive(Debug)]
pub(crate) enum Credential {
    Token {
        token: SecretString,
        expires: Option<Timestamp>,
    },
    /// PEM text, as the plugin printed it.
    Certificate {
        certificate: String,
        key: SecretString,
    },
    /// A status with neither: kube sends no credential then.
    None,
}

/// What [`resolve_with_grant`] left for the client.
#[derive(Default)]
pub(crate) struct Resolved {
    /// A token with an expiry, for the client stack ([`TokenLayer`]), which refreshes it.
    pub(crate) token: Option<RefreshingToken>,
    /// The plugin's certificate and key replaced any the kubeconfig names.
    pub(crate) replaced_certificate: bool,
}

/// Runs the exec plugin of `config`'s user, if kube would, and puts its credential in `config`
/// in place of the plugin. Cancel-safe: dropping the future kills the plugin. So does `grant`
/// being revoked, and a plugin it does not allow is not started.
pub(crate) async fn resolve_with_grant(
    config: &mut kube::Config,
    context: &str,
    grant: &CredentialGrant,
    own_proxy: Option<&str>,
) -> Result<Resolved, AuthError> {
    let auth = &config.auth_info;
    // kube's precedence (`Auth::try_from`): all of these win over an exec plugin.
    let other = auth.auth_provider.is_some()
        || (auth.username.is_some() && auth.password.is_some())
        || auth.token.is_some()
        || auth.token_file.is_some();
    if other || auth.exec.is_none() {
        return Ok(Resolved::default());
    }
    let Some(exec) = config.auth_info.exec.take() else {
        return Ok(Resolved::default());
    };
    let auth = &mut config.auth_info;
    let proxy = crate::connection::proxy::plugin_setting_variables(own_proxy);
    let lease = grant.lease();
    let terminal = Terminal::acquire(exec.interactive_mode == Some(ExecInteractiveMode::Always));
    let deadline = unattended_deadline(&lease);
    let started = AtomicBool::new(false);
    lease.note_program(ProgramRun::Waiting);
    // On the heap: the deadline below holds it, and connecting futures are already deep.
    let running = Box::pin(run(&exec, &proxy, &lease, deadline, terminal, || {
        started.store(true, Ordering::Relaxed);
        lease.note_program(ProgramRun::Running);
    }));
    let credential = tokio::select! {
        biased;
        () = lease.revoked() => return Err(not_allowed()),
        credential = within_deadline(&lease, &exec, deadline, &started, running) => {
            lease.note_program(ProgramRun::Ended);
            credential?
        }
    };
    if !lease.holds() {
        return Err(not_allowed());
    }
    let invalid = match &credential {
        Credential::Token { token, .. } => bearer_value(token).err(),
        Credential::Certificate { .. } | Credential::None => None,
    };
    match invalid {
        Some(invalid) if lease.unattended() => {
            lease.note_failed();
            return Err(AuthError::InvalidBearerToken(invalid));
        }
        Some(_) => {}
        // An answer with nothing in it is no credential.
        None if matches!(credential, Credential::None) => {}
        None => lease.note_credential(),
    }
    Ok(match credential {
        Credential::Certificate { certificate, key } => {
            // kube reads these as base64; the plugin's certificate replaces any in kubeconfig.
            let base64 = base64::engine::general_purpose::STANDARD;
            auth.client_certificate_data = Some(base64.encode(certificate));
            auth.client_key_data = Some(SecretString::from(base64.encode(key.expose_secret())));
            auth.client_certificate = None;
            auth.client_key = None;
            Resolved {
                token: None,
                replaced_certificate: true,
            }
        }
        Credential::Token {
            token,
            expires: None,
        } => {
            auth.token = Some(token);
            Resolved::default()
        }
        Credential::Token {
            token,
            expires: Some(expires),
        } => Resolved {
            token: Some(RefreshingToken(Arc::new(TokenShared {
                grant: grant.clone(),
                task: std::sync::Mutex::default(),
                state: Arc::new(tokio::sync::Mutex::new(TokenState {
                    context: context.to_owned(),
                    exec,
                    token,
                    proxy,
                    expires,
                    refreshing: None,
                    resting: None,
                })),
            }))),
            replaced_certificate: false,
        },
        Credential::None => Resolved::default(),
    })
}

/// When a run under `lease` must have ended, from now: [`UNATTENDED_DEADLINE`] if it is
/// unattended, its time in the queue included. A run someone asked for has its caller's deadline.
fn unattended_deadline(lease: &CredentialLease) -> Option<tokio::time::Instant> {
    lease
        .unattended()
        .then(|| tokio::time::Instant::now() + UNATTENDED_DEADLINE)
}

/// `running`, ended at `deadline` if it has one. `started` tells whether its plugin started.
async fn within_deadline(
    lease: &CredentialLease,
    exec: &ExecConfig,
    deadline: Option<tokio::time::Instant>,
    started: &AtomicBool,
    running: impl Future<Output = Result<Credential, AuthError>>,
) -> Result<Credential, AuthError> {
    let Some(deadline) = deadline else {
        return running.await;
    };
    // A new run: what an earlier one ran into says nothing of this one.
    lease.note_deadline_end(None);
    match tokio::time::timeout_at(deadline, running).await {
        Ok(credential) => credential,
        Err(_) => Err(past_deadline(lease, exec, started.load(Ordering::Relaxed))),
    }
}

/// The error for an unattended run ended at its deadline, noted on `lease` first: one whose
/// plugin `started` may need a browser; one still waiting for its turn never ran.
fn past_deadline(lease: &CredentialLease, exec: &ExecConfig, started: bool) -> AuthError {
    let (end, prefix) = if started {
        (DeadlineEnd::Running, OUT_OF_TIME)
    } else {
        (DeadlineEnd::Waiting, WAITED_OUT)
    };
    lease.note_deadline_end(Some(end));
    let name = redact::command_name(exec.command.as_deref().unwrap_or_default());
    AuthError::AuthExec(format!("{prefix}{}", name.unwrap_or_default()))
}

/// Whether `error` ended an unattended run that never started, still waiting for its turn.
fn waited_out(error: &AuthError) -> bool {
    matches!(error, AuthError::AuthExec(text) if text.starts_with(WAITED_OUT))
}

/// What `exec`'s runs queue by: the file its command runs, symlinks resolved, so every name of
/// one program shares its turns. The command as it is if it is not found (its start then fails
/// as it would have).
fn queue_key(exec: &ExecConfig, program: &str) -> PathBuf {
    let path =
        crate::keep_watching::resolved_program(exec).unwrap_or_else(|| PathBuf::from(program));
    std::fs::canonicalize(&path).unwrap_or(path)
}

/// Waits for `exec`'s turn in `queue`. The key is read again when the turn comes, and a run
/// whose program changed meanwhile (a symlink pointed elsewhere) queues again for the new one.
async fn take_turn(queue: &RunQueue, exec: &ExecConfig, program: &str) -> Turn {
    let mut key = queue_key(exec, program);
    loop {
        let turn = queue.turn(key.clone()).await;
        let now = queue_key(exec, program);
        if now == key {
            return turn;
        }
        drop(turn);
        key = now;
    }
}

/// Waits for the app's sign-in slot, for a prompting run under `lease`: until the slot's `by` at
/// the latest, a Sign in click's window. Past it, the click is used up
/// ([`CredentialLease::spend_once`]), so the cluster asks for a sign-in again, and nothing
/// starts. A click already used up is refused before it waits for anything. The wait is counted
/// in the access's [`SlotWaits`], which the time it is bounded by leaves out.
async fn wait_for_sign_in(
    lease: &CredentialLease,
    slot: &SignInSlot,
) -> Result<SignInHold, AuthError> {
    // A refresh under a spent click (its token due) would only be refused after its turn.
    if lease.once_used()
        && let Some(refusal) = lease.launch_refusal().await
    {
        return Err(refused(refusal));
    }
    let _waiting = lease.slot_waits().waiting();
    // In the line since its connection began preparing, if it took a place then.
    let wait = lease
        .take_reservation()
        .unwrap_or_else(|| slot.queue.reserve(slot.cluster.clone()))
        .hold();
    let Some(by) = slot.by else {
        return Ok(wait.await);
    };
    if let Ok(hold) = tokio::time::timeout_at(by, wait).await {
        return Ok(hold);
    }
    lease.spend_once();
    Err(AuthError::AuthExec(
        "other sign-ins went on past its window; sign in again".to_owned(),
    ))
}

/// Runs `exec` once and reads its `ExecCredential`, unless `lease` has ended by the moment it
/// would start. A prompting run waits for the app's sign-in slot first ([`wait_for_sign_in`]),
/// an unattended one for its turn in the app's queue ([`RunQueue`]), and either holds what it
/// got until its plugin is gone. Dropping the future kills the plugin's process group, or
/// leaves the queue.
async fn run(
    exec: &ExecConfig,
    proxy: &[PluginVariable],
    lease: &CredentialLease,
    deadline: Option<tokio::time::Instant>,
    terminal: impl Future<Output = Acquired>,
    on_start: impl FnOnce(),
) -> Result<Credential, AuthError> {
    let program = exec.command.as_deref().ok_or(AuthError::MissingCommand)?;
    let mut cmd = tokio::process::Command::new(program);
    if let Some(args) = &exec.args {
        cmd.args(args);
    }
    // Flint's own `PATH`, which this process's environment may not have, to find the program on and
    // to run it with. Before the kubeconfig's own `env` and `dropEnv`, so both win over it.
    if let Some(path) = crate::env_path::settled().await {
        cmd.env("PATH", &path.value);
    }
    // The proxy setting first, so the kubeconfig's own `env` wins over it.
    for (name, value) in proxy {
        match value {
            Some(value) => cmd.env(name, value),
            None => cmd.env_remove(name),
        };
    }
    if let Some(env) = &exec.env {
        cmd.envs(
            env.iter()
                .filter_map(|e| Some((e.get("name")?, e.get("value")?))),
        );
    }
    // First, before the terminal: a run that holds it must not wait behind one that waits for it.
    let sign_in = match lease.sign_in_slot() {
        Some(slot) => Some(wait_for_sign_in(lease, slot).await?),
        None => None,
    };
    // An access that takes no input never prompts, whatever the definition asks for.
    let mut interactive =
        exec.interactive_mode != Some(ExecInteractiveMode::Never) && !lease.takes_no_input();
    // Taken before the plugin starts, so a second prompting plugin waits for the first to give
    // the terminal back instead of starting in the background, where reading it stops it. With
    // `IfAvailable` it waits [`TERMINAL_WAIT`] at most: then it runs without prompting (it may
    // still have what it needs cached), rather than spend its whole timeout behind another
    // plugin's login. `Always` must prompt, so it waits as long as its caller does.
    let terminal = if interactive {
        match terminal.await {
            Acquired::Terminal(terminal) => Some(*terminal),
            // It could not prompt now: it runs without (and may have what it needs cached).
            Acquired::Busy | Acquired::Background => {
                interactive = false;
                None
            }
            Acquired::None => None,
        }
    } else {
        None
    };
    // A plugin that may not prompt gets a session of its own, without a controlling terminal:
    // opening `/dev/tty` fails, so it cannot write into another plugin's prompt or stop on
    // reading the terminal. Otherwise a group of its own. Either way a kill also ends what the
    // plugin started (`gcloud` runs Python, a shell wrapper runs the real binary).
    if interactive {
        cmd.process_group(0);
    } else {
        // SAFETY: the closure runs in the child between fork and exec and only calls setsid,
        // which is async-signal-safe. The child is no group leader yet, so setsid succeeds.
        unsafe {
            cmd.pre_exec(|| {
                if libc::setsid() == -1 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }
    }
    if interactive {
        cmd.stdin(Stdio::inherit()).stderr(Stdio::inherit());
    } else {
        let stdin = if lease.takes_no_input() {
            Stdio::null()
        } else {
            Stdio::piped()
        };
        cmd.stdin(stdin).stderr(Stdio::piped());
    }
    cmd.stdout(Stdio::piped());
    let cluster = if exec.provide_cluster_info {
        Some(
            exec.cluster
                .as_ref()
                .ok_or(AuthError::ExecMissingClusterInfo)?,
        )
    } else {
        None
    };
    let mut spec = serde_json::Map::new();
    spec.insert("interactive".into(), interactive.into());
    if let Some(cluster) = cluster {
        spec.insert(
            "cluster".into(),
            serde_json::to_value(cluster).map_err(AuthError::AuthExecSerialize)?,
        );
    }
    let info = serde_json::json!({
        "kind": "ExecCredential",
        "apiVersion": exec.api_version,
        "spec": spec,
    });
    cmd.env("KUBERNETES_EXEC_INFO", info.to_string());
    for name in exec.drop_env.iter().flatten() {
        cmd.env_remove(name);
    }
    // Last, on the environment the plugin would really get, the kubeconfig's `env` included.
    let explicit: Vec<_> = cmd
        .as_std()
        .get_envs()
        .map(|(name, value)| (name.to_owned(), value.map(ToOwned::to_owned)))
        .collect();
    for (name, address) in
        crate::connection::proxy::plugin_environment(std::env::vars_os(), &explicit)
    {
        match address {
            Some(address) => cmd.env(name, address),
            None => cmd.env_remove(name),
        };
    }
    if lease.unattended() {
        // Discourages a browser sign-in. It can't prevent one: macOS `open` needs none of these.
        cmd.env_remove("DISPLAY")
            .env_remove("WAYLAND_DISPLAY")
            .env("BROWSER", "false");
    }
    cmd.kill_on_drop(true);
    // Before the checks below, so they and the start see the files and the access as they are
    // when its turn comes. Handed to `running`, which keeps it until the plugin is gone.
    let turn = match lease.run_queue() {
        Some(queue) => Some(take_turn(queue, exec, program).await),
        None => None,
    };
    // Its own error and not `not_allowed`, which a waiting request answers by trying again while
    // the role allows it.
    if let Some(refusal) = lease.launch_refusal().await {
        return Err(refused(refusal));
    }
    // Asked here, not only by the timer around this run: a turn that came as the deadline
    // passed (a runtime that stalled, a timer polled after this) starts nothing.
    if deadline.is_some_and(|deadline| tokio::time::Instant::now() >= deadline) {
        return Err(past_deadline(lease, exec, false));
    }
    // Declared before `running`, so it is counted until its group has been killed.
    let _counted = lease.track_run();
    let mut child = lease
        .start_if_held(|| cmd.spawn())
        .ok_or_else(not_allowed)?
        .map_err(AuthError::AuthExecStart)?;
    on_start();
    // Closed at once, as `Command::output()` does.
    drop(child.stdin.take());
    let (stdout, stderr) = (child.stdout.take(), child.stderr.take());
    let pid = child.id().and_then(|id| libc::pid_t::try_from(id).ok());
    let mut running = Running {
        child: Some(child),
        pid,
        group: pid,
        killed: false,
        terminal,
        turn,
        sign_in,
    };
    // Only once it started: a plugin that cannot be started never had the terminal.
    running.hand_over_terminal();

    let (mut out, mut err) = (Vec::new(), Vec::new());
    let drained = {
        let pipes = async {
            tokio::try_join!(
                read_capped(stdout, &mut out, STDOUT_CAP, true),
                read_capped(stderr, &mut err, STDERR_CAP, false),
            )
        };
        tokio::pin!(pipes);
        tokio::select! {
            read = &mut pipes => Some(read),
            () = exited(pid) => tokio::time::timeout(DRAIN_GRACE, &mut pipes).await.ok(),
        }
    };
    let (too_large, held_open) = match drained {
        Some(Ok(_)) => (false, false),
        Some(Err(e)) if e.kind() == std::io::ErrorKind::FileTooLarge => (true, false),
        Some(Err(e)) => return Err(AuthError::AuthExecStart(e)),
        // Held open by something the plugin started: what it printed is all it will print.
        None => (false, true),
    };
    if too_large || held_open {
        // The plugin is not reaped yet, so the group id is still its own.
        running.kill_group();
    }
    let status = running.wait().await.map_err(AuthError::AuthExecStart)?;
    // Reaped: the group id may name another group from now on. (The terminal is taken back only
    // from a foreground group with the plugin's id: one in Flint's session, so not reused yet.)
    running.group = None;
    running.give_back_terminal();
    if too_large {
        return Err(AuthError::AuthExec(format!(
            "{TOO_LARGE}{}",
            redact::command_name(program).unwrap_or_default()
        )));
    }
    if !status.success() {
        // kube puts the command's `Debug` form here, environment included, and the error prints
        // this output: only the name and the exit status are kept.
        return Err(AuthError::AuthExecRun {
            cmd: redact::command_name(program).unwrap_or_default(),
            out: Box::new(std::process::Output {
                status,
                stdout: Vec::new(),
                stderr: Vec::new(),
            }),
        });
    }
    parse(&out)
}

/// Reads `pipe` to its end into `buf`, keeping at most `cap` bytes. Past them, with `fail` it
/// fails with `FileTooLarge` (stdout: no credential is that long); without, it reads on and drops
/// the rest (stderr: chatter does not cost the credential).
async fn read_capped(
    pipe: Option<impl AsyncRead + Unpin>,
    buf: &mut Vec<u8>,
    cap: usize,
    fail: bool,
) -> std::io::Result<()> {
    let Some(mut pipe) = pipe else {
        return Ok(());
    };
    let mut chunk = [0; 8192];
    loop {
        let n = pipe.read(&mut chunk).await?;
        if n == 0 {
            return Ok(());
        }
        if buf.len() + n > cap {
            if fail {
                return Err(std::io::ErrorKind::FileTooLarge.into());
            }
            let room = cap - buf.len();
            buf.extend_from_slice(&chunk[..room]);
            continue;
        }
        buf.extend_from_slice(&chunk[..n]);
    }
}

/// Resolves once process `pid` has exited, without reaping it: its group id stays its own.
async fn exited(pid: Option<libc::pid_t>) {
    let Some(pid) = pid else {
        return std::future::pending().await;
    };
    loop {
        if has_exited(pid) {
            return;
        }
        tokio::time::sleep(EXIT_POLL).await;
    }
}

/// Whether child `pid` has exited, leaving it unreaped (`WNOWAIT`).
fn has_exited(pid: libc::pid_t) -> bool {
    // SAFETY: an all-zero siginfo_t is valid; waitid only writes into it.
    let mut info: libc::siginfo_t = unsafe { std::mem::zeroed() };
    let id = libc::id_t::try_from(pid).unwrap_or_default();
    // SAFETY: `info` is valid for writes; WNOHANG makes the call return at once.
    let rc = unsafe {
        libc::waitid(
            libc::P_PID,
            id,
            &raw mut info,
            libc::WEXITED | libc::WNOHANG | libc::WNOWAIT,
        )
    };
    #[cfg(target_os = "linux")]
    // SAFETY: waitid filled `info` for a child event (or left it zeroed).
    let found = unsafe { info.si_pid() };
    #[cfg(not(target_os = "linux"))]
    let found = info.si_pid;
    // A failure (no such child) means there is nothing left to wait for.
    rc != 0 || found == pid
}

/// Who has Flint's terminal: one prompting plugin at a time.
static TERMINAL: std::sync::LazyLock<Arc<tokio::sync::Mutex<()>>> =
    std::sync::LazyLock::new(Arc::default);

/// The terminal Flint runs in the foreground of, held for one prompting plugin: it is given the
/// terminal while it runs. Released when dropped.
struct Terminal {
    fd: OwnedFd,
    _owner: tokio::sync::OwnedMutexGuard<()>,
    /// The terminal's settings when the plugin got it: put back when Flint takes it back, so a
    /// plugin killed in a password prompt does not leave echo off or the terminal raw.
    saved: Option<libc::termios>,
    /// How SIGTTOU was handled before the plugin got the terminal. Meanwhile Flint is in the
    /// background of it, where with `stty tostop` a write to it (a log line) would stop the
    /// whole app; SIGTTOU is ignored then, which lets the write through.
    ttou: Option<libc::sigaction>,
}

/// What [`Terminal::acquire`] got.
enum Acquired {
    // Boxed: `Terminal` holds termios and sigaction, which are large on Linux.
    Terminal(Box<Terminal>),
    /// Another plugin has had the terminal for [`TERMINAL_WAIT`]: this one may not prompt.
    Busy,
    /// Flint runs in the background of its terminal (a shell job): a plugin reading it would
    /// stop, and `fg` would not continue it. An `IfAvailable` plugin may not prompt then.
    Background,
    /// No terminal at all (started from Finder or the Dock): as before, the plugin inherits
    /// Flint's stdin.
    None,
}

impl Terminal {
    /// Flint's controlling terminal, once no other plugin has it and Flint is in its
    /// foreground. A plugin that must prompt (`must_prompt`, `interactiveMode: Always`) waits for
    /// both as long as its caller does, waiting for the foreground without holding the terminal
    /// (no other plugin is kept waiting meanwhile); another waits [`TERMINAL_WAIT`] for the
    /// terminal, and does not wait for Flint to come to the foreground. A terminal that hung up
    /// (`tcgetpgrp` fails) is no terminal.
    async fn acquire(must_prompt: bool) -> Acquired {
        let Ok(file) = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open("/dev/tty")
        else {
            return Acquired::None;
        };
        // SAFETY: a plain call.
        let ours = unsafe { libc::getpgrp() };
        let foreground = |fd| {
            // SAFETY: a plain call on a descriptor `acquire_on` owns.
            let group = unsafe { libc::tcgetpgrp(fd) };
            (group != -1).then_some(group == ours)
        };
        Self::acquire_on(file.into(), &TERMINAL, foreground, must_prompt).await
    }

    async fn acquire_on(
        fd: OwnedFd,
        queue: &Arc<tokio::sync::Mutex<()>>,
        foreground: impl Fn(RawFd) -> Option<bool>,
        must_prompt: bool,
    ) -> Acquired {
        loop {
            // Join the queue first: the running plugin may still have the foreground.
            let lock = queue.clone().lock_owned();
            let owner = if must_prompt {
                lock.await
            } else {
                match tokio::time::timeout(TERMINAL_WAIT, lock).await {
                    Ok(owner) => owner,
                    Err(_) => return Acquired::Busy,
                }
            };
            match foreground(fd.as_raw_fd()) {
                None => return Acquired::None,
                Some(true) => {
                    return Acquired::Terminal(Box::new(Terminal {
                        fd,
                        _owner: owner,
                        saved: None,
                        ttou: None,
                    }));
                }
                Some(false) if must_prompt => {
                    // An external job has the foreground. Let other plugins try while
                    // waiting for someone to bring Flint to the foreground (`fg`).
                    drop(owner);
                    tokio::time::sleep(FOREGROUND_POLL).await;
                }
                Some(false) => return Acquired::Background,
            }
        }
    }
}

/// Makes `group` the foreground group of the terminal `fd`, with SIGTTOU blocked in this thread
/// meanwhile (a background group may not otherwise do it).
fn set_foreground(fd: RawFd, group: libc::pid_t) {
    // SAFETY: plain calls on a valid descriptor and on signal sets this function owns.
    unsafe {
        let mut block: libc::sigset_t = std::mem::zeroed();
        let mut old: libc::sigset_t = std::mem::zeroed();
        libc::sigemptyset(&raw mut block);
        libc::sigaddset(&raw mut block, libc::SIGTTOU);
        libc::pthread_sigmask(libc::SIG_BLOCK, &raw const block, &raw mut old);
        libc::tcsetpgrp(fd, group);
        libc::pthread_sigmask(libc::SIG_SETMASK, &raw const old, std::ptr::null_mut());
    }
}

/// A running plugin. Dropped before it was reaped (`group` still set), it kills the plugin's
/// process group, takes the terminal back, then kills the plugin itself (`kill_on_drop`), which
/// tokio reaps.
struct Running {
    /// Taken only when dropped.
    child: Option<tokio::process::Child>,
    /// The plugin's pid, which is its group's id.
    pid: Option<libc::pid_t>,
    /// The plugin's group, while the plugin is not reaped.
    group: Option<libc::pid_t>,
    /// Its group was killed.
    killed: bool,
    /// The terminal the plugin was given, to take back.
    terminal: Option<Terminal>,
    /// An unattended run's turn in the queue, kept until the plugin is gone.
    turn: Option<Turn>,
    /// A prompting run's hold of the sign-in slot, kept as long.
    sign_in: Option<SignInHold>,
}

impl Running {
    /// Waits for the plugin to exit, and reaps it.
    async fn wait(&mut self) -> std::io::Result<std::process::ExitStatus> {
        match &mut self.child {
            Some(child) => child.wait().await,
            None => Err(std::io::ErrorKind::NotFound.into()),
        }
    }

    /// Gives the plugin's group the terminal, and continues it in case it read the terminal
    /// before and was stopped for it.
    fn hand_over_terminal(&mut self) {
        if let (Some(terminal), Some(pgid)) = (&mut self.terminal, self.group) {
            // SAFETY: an all-zero termios is valid; tcgetattr only writes into it.
            let mut saved: libc::termios = unsafe { std::mem::zeroed() };
            // SAFETY: a plain call on a descriptor `terminal` owns, writing into `saved`.
            if unsafe { libc::tcgetattr(terminal.fd.as_raw_fd(), &raw mut saved) } == 0 {
                terminal.saved = Some(saved);
            }
            // SAFETY: an all-zero sigaction is valid; sigaction writes the old one into it. The
            // plugin was started before, so it does not inherit the ignored disposition.
            unsafe {
                let mut ignore: libc::sigaction = std::mem::zeroed();
                ignore.sa_sigaction = libc::SIG_IGN;
                let mut old: libc::sigaction = std::mem::zeroed();
                if libc::sigaction(libc::SIGTTOU, &raw const ignore, &raw mut old) == 0 {
                    terminal.ttou = Some(old);
                }
            }
            set_foreground(terminal.fd.as_raw_fd(), pgid);
            // SAFETY: killpg takes plain integers; the plugin is not reaped.
            unsafe { libc::killpg(pgid, libc::SIGCONT) };
        }
    }

    fn kill_group(&mut self) {
        if let Some(pgid) = self.group {
            // SAFETY: killpg takes plain integers. `group` is cleared when the plugin is reaped,
            // so until then the id is its group's.
            unsafe { libc::killpg(pgid, libc::SIGKILL) };
            self.killed = true;
        }
    }

    /// Makes Flint's group the terminal's foreground group again, if the plugin's still is.
    fn give_back_terminal(&mut self) {
        if let (Some(terminal), Some(pid)) = (self.terminal.take(), self.pid) {
            give_back(&terminal, pid);
        }
    }
}

/// Takes `terminal` back for Flint's group if `plugin`'s group is its foreground group.
fn give_back(terminal: &Terminal, plugin: libc::pid_t) {
    let fd = terminal.fd.as_raw_fd();
    // SAFETY: a plain call on a descriptor `terminal` owns.
    if unsafe { libc::tcgetpgrp(fd) } == plugin {
        // SAFETY: as above.
        set_foreground(fd, unsafe { libc::getpgrp() });
        if let Some(saved) = &terminal.saved {
            // SAFETY: a plain call on a descriptor `terminal` owns; Flint is in the foreground.
            unsafe { libc::tcsetattr(fd, libc::TCSANOW, saved) };
        }
    }
    if let Some(old) = &terminal.ttou {
        // SAFETY: puts back the disposition sigaction gave; one plugin has the terminal at a time,
        // so no other hand-over changed it meanwhile.
        unsafe { libc::sigaction(libc::SIGTTOU, old, std::ptr::null_mut()) };
    }
}

impl Drop for Running {
    fn drop(&mut self) {
        self.kill_group();
        self.give_back_terminal();
        let held = (self.turn.take(), self.sign_in.take());
        if matches!(held, (None, None)) {
            return;
        }
        // Its turn or slot is kept until the plugin and its group are gone, within
        // [`REAP_BOUND`]: one killed (cancelled, timed out) until they are reaped and ended, one
        // that ended by itself until a helper it left in its group (a login's callback server)
        // has ended too. So the next run does not meet them on a cache lock or a callback port.
        // A group still there at the bound is killed before the next run goes.
        let Some(pgid) = self.pid else {
            return;
        };
        let child = self.child.take();
        if let Ok(runtime) = tokio::runtime::Handle::try_current() {
            runtime.spawn(async move {
                if tokio::time::timeout(REAP_BOUND, gone(child, pgid))
                    .await
                    .is_err()
                {
                    // SAFETY: killpg takes plain integers. A process of the group is still
                    // there, so the id is still that group's.
                    unsafe { libc::killpg(pgid, libc::SIGKILL) };
                }
                drop(held);
            });
        }
    }
}

/// Resolves once plugin `child`, if not reaped yet, is, and no process of its group `pgid` is
/// left.
async fn gone(child: Option<tokio::process::Child>, pgid: libc::pid_t) {
    if let Some(mut child) = child {
        let _ = child.wait().await;
    }
    // SAFETY: signal 0 only checks that some process of the group exists.
    while unsafe { libc::killpg(pgid, 0) } == 0 {
        tokio::time::sleep(EXIT_POLL).await;
    }
}

#[derive(Deserialize)]
struct ExecCredential {
    status: Option<ExecCredentialStatus>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ExecCredentialStatus {
    expiration_timestamp: Option<String>,
    token: Option<String>,
    client_certificate_data: Option<String>,
    client_key_data: Option<String>,
}

/// The whole error for output that is no credential. A parser's own error quotes its input.
pub(crate) const UNREADABLE_OUTPUT: &str = "the exec auth plugin's output could not be parsed";

/// Reads a plugin's output. client-go decodes it with a YAML-tolerant codec, so some plugins
/// print YAML; YAML 1.2 includes JSON.
fn parse(stdout: &[u8]) -> Result<Credential, AuthError> {
    let unreadable = || AuthError::AuthExec(UNREADABLE_OUTPUT.to_owned());
    let creds: ExecCredential = serde_saphyr::from_slice(stdout).map_err(|_| unreadable())?;
    let status = creds.status.ok_or(AuthError::ExecPluginFailed)?;
    let expires = status
        .expiration_timestamp
        .map(|t| t.parse::<Timestamp>())
        .transpose()
        .map_err(|_| unreadable())?;
    Ok(
        match (
            status.client_certificate_data,
            status.client_key_data,
            status.token,
        ) {
            (Some(certificate), Some(key), _) => Credential::Certificate {
                certificate,
                key: SecretString::from(key),
            },
            (_, _, Some(token)) => Credential::Token {
                token: SecretString::from(token),
                expires,
            },
            _ => Credential::None,
        },
    )
}

/// What an [`AuthError::AuthExec`] of Flint's own says: the plugin's program name and the
/// problem, or `None` for kube's (whose text may quote the plugin's output, so it is not shown).
pub(crate) fn problem(text: &str) -> Option<(Option<String>, PluginProblem)> {
    let named = |name: &str| (!name.is_empty()).then(|| name.to_owned());
    if let Some(name) = text.strip_prefix(TIMED_OUT) {
        return Some((named(name), PluginProblem::TimedOut));
    }
    if let Some(name) = text.strip_prefix(OUT_OF_TIME) {
        return Some((named(name), PluginProblem::TimedOutUnattended));
    }
    if let Some(name) = text.strip_prefix(WAITED_OUT) {
        return Some((named(name), PluginProblem::WaitedBehindOthers));
    }
    if let Some((until, name)) = text
        .strip_prefix(RESTING)
        .and_then(|rest| rest.split_once('|'))
    {
        let until = until.to_owned();
        return Some((named(name), PluginProblem::Resting { until }));
    }
    if text == NOT_ALLOWED {
        return Some((None, PluginProblem::NotAllowed));
    }
    if let Some(name) = text.strip_prefix(STOPPED) {
        return Some((named(name), PluginProblem::Stopped));
    }
    if let Some(name) = text.strip_prefix(NOT_EXECUTABLE) {
        return Some((named(name), PluginProblem::NotExecutable));
    }
    if let Some(name) = text.strip_prefix(DIRECTORY) {
        return Some((named(name), PluginProblem::Directory));
    }
    let name = text.strip_prefix(TOO_LARGE)?;
    Some((named(name), PluginProblem::TooLarge))
}

/// The error for a start a launch check refused with `refusal`: a missing program
/// ([`PROGRAM_MISSING`]) as the start's own "not found", anything else as Flint's text.
fn refused(refusal: String) -> AuthError {
    if refusal == PROGRAM_MISSING {
        return AuthError::AuthExecStart(std::io::ErrorKind::NotFound.into());
    }
    AuthError::AuthExec(refusal)
}

/// The error for a credential its [`CredentialGrant`] does not allow to run now.
pub(crate) fn not_allowed() -> AuthError {
    AuthError::AuthExec(NOT_ALLOWED.to_owned())
}

fn is_not_allowed(error: &AuthError) -> bool {
    matches!(error, AuthError::AuthExec(text) if text == NOT_ALLOWED)
}

/// Per context, bumped by [`retry_now`]: a rest taken before the latest bump is over.
static RETRY_EPOCHS: std::sync::LazyLock<std::sync::Mutex<HashMap<String, u64>>> =
    std::sync::LazyLock::new(Default::default);

pub(crate) fn retry_epoch(context: &str) -> u64 {
    let epochs = RETRY_EPOCHS.lock().unwrap_or_else(|e| e.into_inner());
    epochs.get(context).copied().unwrap_or_default()
}

/// Someone asked to connect to `context` now (selected or retried it): its plugin, if resting
/// after a timed-out refresh ([`PROMPT_BACK_OFF`]), may run again. Requests Flint makes by itself,
/// and other contexts, keep waiting it out.
pub fn retry_now(context: &str) {
    let mut epochs = RETRY_EPOCHS.lock().unwrap_or_else(|e| e.into_inner());
    *epochs.entry(context.to_owned()).or_default() += 1;
}

/// The client stack's layer that sets the plugin's token on each request.
pub(crate) type TokenLayer = AsyncFilterLayer<RefreshingToken>;

/// A plugin token that expires, shared by every request of one client. The first request that
/// finds it within [`REFRESH_MARGIN`] of its expiry starts a refresh: the plugin runs again in a
/// task of its own, bounded by [`CONNECT_TIMEOUT`] once it has the sign-in slot
/// ([`UNATTENDED_DEADLINE`] for a run nobody watches, its time in the queue included), and
/// stores what it got. Requests wait for that
/// one refresh; one that gives up (its own deadline) stops waiting, and the refresh goes on for
/// the next. So one client runs at most one plugin at a time, and a slow login is not restarted
/// by every short request.
#[derive(Clone)]
pub(crate) struct RefreshingToken(Arc<TokenShared>);

/// What every clone of one client's [`RefreshingToken`] shares.
struct TokenShared {
    state: Arc<tokio::sync::Mutex<TokenState>>,
    /// Whether the plugin may run: asked before a refresh starts, and ends one that is running.
    grant: CredentialGrant,
    /// The refresh task, aborted when the last clone goes (the client is dropped): its plugin is
    /// killed then, and the terminal given back, instead of running on for nobody.
    task: std::sync::Mutex<Option<tokio::task::AbortHandle>>,
}

impl Drop for TokenShared {
    fn drop(&mut self) {
        let task = self.task.get_mut().unwrap_or_else(|e| e.into_inner());
        if let Some(task) = task.take() {
            task.abort();
        }
    }
}

struct TokenState {
    /// The context the client is for: [`retry_now`] names it.
    context: String,
    exec: ExecConfig,
    /// The proxy variables its plugin starts with
    /// ([`crate::connection::proxy::plugin_setting_variables`]).
    proxy: Vec<PluginVariable>,
    token: SecretString,
    expires: Timestamp,
    /// The refresh running, which requests wait for: it resolves to the token it got or why it
    /// failed. Its task takes it down when it ends; one still here once done ended unexpectedly.
    refreshing: Option<Shared<BoxFuture<'static, Refreshed>>>,
    /// A prompting plugin whose refresh timed out rests until then (as an instant and as wall
    /// time, to say), unless [`retry_now`] was called since (the epoch it was taken at).
    resting: Option<(Instant, Timestamp, u64)>,
}

impl TokenState {
    fn fresh(&self) -> bool {
        Timestamp::now() + REFRESH_MARGIN < self.expires
    }

    fn name(&self) -> String {
        redact::command_name(self.exec.command.as_deref().unwrap_or_default()).unwrap_or_default()
    }

    /// Until when a timed-out prompting plugin rests, if it still does.
    fn rests_until(&self) -> Option<Timestamp> {
        let (until, wall, epoch) = self.resting?;
        (Instant::now() < until && epoch == retry_epoch(&self.context)).then_some(wall)
    }
}

/// On a request that may use the token held now, and must not run the plugin for a new one.
#[derive(Clone, Debug, Default)]
pub(crate) struct HeldTokenOnly(Arc<std::sync::Mutex<Option<tokio::time::Instant>>>);

impl HeldTokenOnly {
    /// The earliest expiry of any token used by this round of requests.
    pub(crate) fn expires_at(&self) -> Option<tokio::time::Instant> {
        *self
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn note_expiry(&self, expires: Timestamp) {
        let now = tokio::time::Instant::now();
        let remaining =
            Duration::try_from(Timestamp::now().duration_until(expires)).unwrap_or_default();
        let Some(expires) = now.checked_add(remaining) else {
            return;
        };
        let mut earliest = self
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        *earliest = Some(earliest.map_or(expires, |before| before.min(expires)));
    }
}

/// What a refresh got, for every request that waited for it.
type Refreshed = Result<SecretString, Arc<AuthError>>;

/// An auth error shared by the requests that waited for one refresh. It reads as the error and
/// has it as its source, so it is found and worded like kube's own.
#[derive(Debug)]
struct SharedAuthError(Arc<AuthError>);

impl std::fmt::Display for SharedAuthError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.0.fmt(f)
    }
}

impl std::error::Error for SharedAuthError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(&*self.0)
    }
}

impl RefreshingToken {
    /// The `Authorization` value to send now, refreshing the token first if it is due.
    pub(crate) async fn header(&self) -> Result<HeaderValue, BoxError> {
        loop {
            let refresh = {
                let mut state = self.0.state.lock().await;
                // The margin decides whether to refresh; a refresh's own result is used as it is
                // (as kube does), even a token that expires within it.
                if state.fresh() {
                    return bearer(&state.token);
                }
                if !self.0.grant.allowed() {
                    return Err(not_allowed().into());
                }
                if let Some(until) = state.rests_until() {
                    return Err(resting(&state.name(), until).into());
                }
                // Done, yet not taken down by its task: the task ended unexpectedly.
                if state
                    .refreshing
                    .as_ref()
                    .is_some_and(|r| r.peek().is_some())
                {
                    state.refreshing = None;
                }
                match &state.refreshing {
                    Some(refresh) => refresh.clone(),
                    None => {
                        // A new token would meet the same answer, so the plugin is not run for it.
                        if self.0.grant.server_down() {
                            self.0.grant.note_failed();
                            return Err(not_allowed().into());
                        }
                        self.0.grant.refresh_starting();
                        let terminal = Terminal::acquire(
                            state.exec.interactive_mode == Some(ExecInteractiveMode::Always),
                        );
                        let refresh = self.start_refresh(
                            state.exec.clone(),
                            state.proxy.clone(),
                            state.context.clone(),
                            terminal,
                        );
                        state.refreshing = Some(refresh.clone());
                        refresh
                    }
                }
            };
            return match refresh.await {
                Ok(token) => bearer(&token),
                // That refresh was ended by a demotion, and the role has allowed it again since:
                // its task has cleared it, so this request starts or joins a new one.
                Err(error) if is_not_allowed(&error) && self.0.grant.allowed() => continue,
                Err(error) => Err(SharedAuthError(error).into()),
            };
        }
    }

    /// The `Authorization` value of the token held now. Never runs the plugin: a token that is due
    /// is refused, without counting as a failure of the credential.
    async fn held_header(&self, held: &HeldTokenOnly) -> Result<HeaderValue, BoxError> {
        if !self.0.grant.allowed() {
            return Err(not_allowed().into());
        }
        let state = self.0.state.lock().await;
        if state.fresh() {
            let header = bearer(&state.token)?;
            held.note_expiry(state.expires);
            Ok(header)
        } else {
            Err(not_allowed().into())
        }
    }

    /// Runs the plugin again in a task of its own, which stores the token when it gets one. The
    /// returned future resolves to what it got, or to [`STOPPED`] if the task ended otherwise.
    /// If the grant is revoked the plugin is killed, and what it printed by then is not kept.
    fn start_refresh(
        &self,
        exec: ExecConfig,
        proxy: Vec<PluginVariable>,
        context: String,
        terminal: impl Future<Output = Acquired> + Send + 'static,
    ) -> Shared<BoxFuture<'static, Refreshed>> {
        let state = self.0.state.clone();
        // Taken here, not in the task: a demotion before its first poll still ends it.
        let lease = self.0.grant.lease();
        let name =
            redact::command_name(exec.command.as_deref().unwrap_or_default()).unwrap_or_default();
        let stopped = AuthError::AuthExec(format!("{STOPPED}{name}"));
        // From the moment it asked, its time in the queue included.
        let deadline = unattended_deadline(&lease);
        let task = tokio::spawn(async move {
            let mut started = false;
            if deadline.is_some() {
                // A new run: what an earlier one ran into says nothing of this one.
                lease.note_deadline_end(None);
            }
            // A token about to expire is refreshed by the connection's first request already.
            lease.note_program(ProgramRun::Waiting);
            let result = tokio::select! {
                biased;
                () = lease.revoked() => None,
                result = refresh_bounded(
                    &lease,
                    deadline,
                    run(&exec, &proxy, &lease, deadline, terminal, || {
                        started = true;
                        lease.note_program(ProgramRun::Running);
                    }),
                ) => Some(result),
            };
            lease.note_program(ProgramRun::Ended);
            let mut state = state.lock().await;
            state.refreshing = None;
            // Asked again with the lock held: a demotion may have come as the plugin finished.
            let Some(result) = result.filter(|_| lease.holds()) else {
                return Err(Arc::new(not_allowed()));
            };
            match result {
                Some(Ok(Credential::Token {
                    token,
                    expires: Some(expires),
                })) => {
                    if lease.unattended()
                        && let Err(invalid) = bearer_value(&token)
                    {
                        lease.note_failed();
                        return Err(Arc::new(AuthError::InvalidBearerToken(invalid)));
                    }
                    state.token = token.clone();
                    state.expires = expires;
                    state.resting = None;
                    Ok(token)
                }
                // kube's answer when a refresh no longer returns an expiring token.
                Some(Ok(_)) => {
                    lease.note_failed();
                    Err(Arc::new(AuthError::UnrefreshableTokenResponse))
                }
                // It never ran: nothing failed, and the next request tries again.
                Some(Err(e)) if waited_out(&e) => Err(Arc::new(e)),
                Some(Err(e)) => {
                    lease.note_failed();
                    Err(Arc::new(e))
                }
                None if deadline.is_some() => {
                    let error = past_deadline(&lease, &exec, started);
                    if started {
                        lease.note_failed();
                    }
                    Err(Arc::new(error))
                }
                None => {
                    lease.note_failed();
                    if started && exec.interactive_mode != Some(ExecInteractiveMode::Never) {
                        state.resting = Some((
                            Instant::now() + PROMPT_BACK_OFF,
                            Timestamp::now() + PROMPT_BACK_OFF,
                            retry_epoch(&context),
                        ));
                    }
                    Err(Arc::new(AuthError::AuthExec(format!(
                        "{TIMED_OUT}{}",
                        state.name()
                    ))))
                }
            }
        });
        let mut slot = self.0.task.lock().unwrap_or_else(|e| e.into_inner());
        *slot = Some(task.abort_handle());
        async move { task.await.unwrap_or_else(|_| Err(Arc::new(stopped))) }
            .boxed()
            .shared()
    }
}

/// A refresh's `running`, bounded by an unattended run's `deadline`, or else by
/// [`CONNECT_TIMEOUT`] from the moment it got the sign-in slot. `None` if it ran out of time.
async fn refresh_bounded<T>(
    lease: &CredentialLease,
    deadline: Option<tokio::time::Instant>,
    running: impl Future<Output = T>,
) -> Option<T> {
    match deadline {
        Some(deadline) => tokio::time::timeout_at(deadline, running).await.ok(),
        None => timeout_excluding_waits(lease.slot_waits(), CONNECT_TIMEOUT, running).await,
    }
}

/// The error for a request while the plugin rests until `until`: it was not run.
fn resting(name: &str, until: Timestamp) -> AuthError {
    let until = until
        .to_zoned(jiff::tz::TimeZone::system())
        .strftime("%H:%M")
        .to_string();
    AuthError::AuthExec(format!("{RESTING}{until}|{name}"))
}

fn bearer(token: &SecretString) -> Result<HeaderValue, BoxError> {
    Ok(bearer_value(token).map_err(AuthError::InvalidBearerToken)?)
}

fn bearer_value(token: &SecretString) -> Result<HeaderValue, http::header::InvalidHeaderValue> {
    let mut value = HeaderValue::try_from(format!("Bearer {}", token.expose_secret()))?;
    value.set_sensitive(true);
    Ok(value)
}

impl<B: Send + 'static> AsyncPredicate<Request<B>> for RefreshingToken {
    type Future = BoxFuture<'static, Result<Request<B>, BoxError>>;
    type Request = Request<B>;

    fn check(&mut self, mut request: Request<B>) -> Self::Future {
        let token = self.clone();
        Box::pin(async move {
            let value = if let Some(held) = request.extensions().get::<HeldTokenOnly>() {
                token.held_header(held).await?
            } else {
                token.header().await?
            };
            request.headers_mut().insert(AUTHORIZATION, value);
            Ok(request)
        })
    }
}

#[cfg(test)]
#[path = "auth_plugin_tests.rs"]
pub(crate) mod tests;
