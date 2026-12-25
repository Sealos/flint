//! Exec sessions: an interactive shell (or any command) in a pod's container, over the API
//! server's WebSocket exec endpoint with a TTY.
//!
//! A front end opens one with [`crate::CoreHandle::exec`] and gets an [`ExecSession`]. The
//! session runs as its own task on the core runtime, separate from the cluster manager, so it
//! keeps running when the user switches clusters (or the kubeconfig reloads) and ends only when
//! it is closed or dropped. Output from the pod goes into a [`TerminalModel`] on the core
//! runtime; the front end reads coalesced [`ExecSnapshot`]s (at most one per [`FRAME`], the
//! first after a quiet spell at once, so typing echoes without delay) and sends keystrokes,
//! pastes, resizes, scrolling, and selections back through the session. After the command
//! exits, the screen stays readable, scrollable, and selectable until the session is closed.
//!
//! Without an explicit command, `bash` is tried first and `/bin/sh` when the container has no
//! `bash`: the runtime reports a missing executable on the exec status channel before the
//! command produces any output, which tells it apart from a shell that ran and failed. (Docker
//! prints it on the TTY and exits with 126 or 127 instead; that is recognised too.)
//!
//! A request may be for one exact pod ([`ExecRequest::in_pod`]), and one that names a command must
//! be: an exec goes by the pod's name, which a replacement may have since. The session then reads
//! the pod before each exec and sends none unless the uid is the same. The API takes no uid with an
//! exec, so a pod replaced after it was read is not caught; that read is never older than two
//! seconds when the exec is started, time asleep included (reaching the API server, or a sleep just
//! then, may add to that). Such a request also
//! names the connection it was chosen on ([`ExecRequest::on_connection`]), and no exec is sent on
//! another.
//!
//! Input is held to a byte budget ([`INPUT_BUDGET`], see `budget`): keystrokes and pastes
//! that do not fit while the command is not reading are refused ([`InputRefused`]), never
//! queued without end. Resizes and closing do not queue behind input: a resize replaces the
//! size not yet taken in, and closing is a signal of its own.
//!
//! Errors are shown through [`ClusterError::kube`] and [`crate::cluster::error_chain`], which
//! never quote exec auth plugin commands, environments, or output.

use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::task::Poll;
use std::time::Duration;

use futures::future::BoxFuture;
use futures::{FutureExt, SinkExt};
use k8s_openapi::api::core::v1::Pod;
use k8s_openapi::apimachinery::pkg::apis::meta::v1::Status;
use kube::api::{Api, AttachParams};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::sync::{mpsc, oneshot, watch};
use tokio::time::Instant;

use crate::api_error::ApiError;
use crate::cluster::{ClusterError, ClusterId};
use crate::handle::SlotBinding;
use crate::protection::{GatedClient, WriteRefusal};
use crate::recheck::Recheck;
use crate::sleep_clock;
use crate::terminal::{SelectionKind, Side, TerminalModel, TerminalSize, TerminalSnapshot};
use budget::{Charge, InputBudget};

mod budget;
#[cfg(any(test, feature = "test-support"))]
pub mod fake;

pub use budget::{INPUT_BUDGET, InputRefused};

/// The bytes bracketed paste adds around a paste (see [`TerminalModel::paste_bytes`]).
const PASTE_MARKERS: usize = b"\x1b[200~\x1b[201~".len();

/// What the API server answers an exec that arrives without its upgrade headers.
const UPGRADE_REQUIRED: &str = "Upgrade request required";

/// Commands tried in order when the request names none.
pub const DEFAULT_SHELLS: &[&str] = &["bash", "/bin/sh"];

/// The shortest time between two snapshots while output streams in: one frame at 60 Hz.
/// Terminals need a tighter budget than lists (ADR-0002's ~100 ms) or typing feels laggy.
pub const FRAME: Duration = Duration::from_millis(16);

/// How much output is read (and parsed) at once, and the size of kube's stdin and stdout pipes
/// (its default of 1 KiB splits output into many small reads).
const IO_BUFFER: usize = 64 * 1024;

/// Output up to this size is kept to recognise a missing-executable error printed on the TTY.
const EARLY_OUTPUT: usize = 4096;

/// How long to wait for the exit status after the output stream ends.
const STATUS_WAIT: Duration = Duration::from_secs(2);

/// How long output left in the pipe is read after the connection ends. kube ends the stream
/// however the connection ended (since 5.3.0), so this is only a bound on what Flint waits for a
/// stream that does not reach its end.
const DRAIN_WAIT: Duration = Duration::from_millis(250);

/// How long checking the pod a session is for ([`ExecRequest::in_pod`]) may take, from before the
/// pod is read until the write gate, asked after it, has answered. So what the read says is never
/// older than this when the exec is started; a check that takes longer starts over. Time the
/// computer sleeps counts ([`Launcher::now`]).
const POD_CHECK_WITHIN: Duration = Duration::from_secs(2);

/// How many times the pod is checked for one command before the session gives up.
const POD_CHECKS: usize = 3;

/// What to run, and where. Its `Debug` shows the server through [`crate::redact::server_url`], as a
/// kubeconfig URL can carry credentials, and only how many arguments the command has, as a
/// command typed by hand can too.
#[derive(Clone, PartialEq, Eq)]
pub struct ExecRequest {
    pub cluster: ClusterId,
    pub namespace: String,
    pub pod: String,
    /// The uid the pod must have, read right before each exec. `None` for whichever pod has the
    /// name, which a request with a `command` may not ask for.
    pub uid: Option<String>,
    /// The slot and definition of the context the exec must run on, checked when it is admitted
    /// and whenever the write gate is asked. `None` for whatever the context is then, which a
    /// request with a `command` may not ask for.
    pub on: Option<SlotBinding>,
    /// `None` lets the API server pick, which works when the pod has one container.
    pub container: Option<String>,
    /// `None` runs a shell: [`DEFAULT_SHELLS`] in order.
    /// Otherwise this one command and no other, each element sent as an argument of its own:
    /// Flint never joins them or hands them to a shell.
    pub command: Option<Vec<String>>,
    /// The terminal's size at the start; later changes go through [`ExecSession::resize`].
    pub size: TerminalSize,
    /// The server the shell is for: what its tab is labelled with, as the cluster list gave
    /// it. Refused before it starts if the context shows another one when the core takes the
    /// request. `None` for whatever it shows then.
    pub server: Option<Option<String>>,
}

impl std::fmt::Debug for ExecRequest {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let server = self
            .server
            .as_ref()
            .map(|server| server.as_deref().map(crate::redact::server_url));
        f.debug_struct("ExecRequest")
            .field("cluster", &self.cluster)
            .field("namespace", &self.namespace)
            .field("pod", &self.pod)
            .field("uid", &self.uid)
            .field("on", &self.on)
            .field("container", &self.container)
            .field("command_args", &self.command.as_ref().map(Vec::len))
            .field("size", &self.size)
            .field("server", &server)
            .finish()
    }
}

impl ExecRequest {
    /// A shell in `pod`, in its only (or default) container, at 80 by 24.
    pub fn shell(
        cluster: impl Into<ClusterId>,
        namespace: impl Into<String>,
        pod: impl Into<String>,
    ) -> Self {
        Self {
            cluster: cluster.into(),
            namespace: namespace.into(),
            pod: pod.into(),
            uid: None,
            on: None,
            container: None,
            command: None,
            size: TerminalSize::default(),
            server: None,
        }
    }

    /// For the context's definition at `server`, the one its tab shows (UP-06).
    #[must_use]
    pub fn at(mut self, server: Option<String>) -> Self {
        self.server = Some(server);
        self
    }

    /// Only for the pod with this uid, never for another that has its name since.
    #[must_use]
    pub fn in_pod(mut self, uid: impl Into<String>) -> Self {
        self.uid = Some(uid.into());
        self
    }

    /// Only on this connection of the context, never as another user it was given since.
    #[must_use]
    pub fn on_connection(mut self, on: SlotBinding) -> Self {
        self.on = Some(on);
        self
    }

    #[must_use]
    pub fn container(mut self, container: impl Into<String>) -> Self {
        self.container = Some(container.into());
        self
    }

    #[must_use]
    pub fn command(mut self, command: Vec<String>) -> Self {
        self.command = Some(command);
        self
    }

    #[must_use]
    pub fn size(mut self, size: TerminalSize) -> Self {
        self.size = size;
        self
    }

    /// Refuses a command that names no program, which nothing could run, and one that is not for
    /// an exact pod on an exact connection.
    fn check_command(&self) -> Result<(), String> {
        if self.uid.as_ref().is_some_and(String::is_empty)
            || (self.command.is_some() && self.uid.is_none())
        {
            return Err(format!(
                "pod {}'s uid is not known, so it can't be told from a replacement",
                self.pod
            ));
        }
        if self.command.is_some() && self.on.is_none() {
            return Err(format!(
                "the connection to {} this command was chosen on is not known",
                self.cluster
            ));
        }
        match &self.command {
            Some(command) if command.first().is_none_or(String::is_empty) => {
                Err("the command names no program to run".to_owned())
            }
            _ => Ok(()),
        }
    }

    /// The commands to try, in order.
    fn candidates(&self) -> Vec<Vec<String>> {
        match &self.command {
            Some(command) => vec![command.clone()],
            None => DEFAULT_SHELLS
                .iter()
                .map(|s| vec![(*s).to_owned()])
                .collect(),
        }
    }
}

/// Where a session is in its life.
#[derive(Clone, PartialEq, Eq)]
pub enum ExecState {
    /// Opening the connection (again, while falling back to the next shell).
    Connecting,
    /// The command runs; `command` is the one that started.
    Running { command: Vec<String> },
    /// The command ended. `code` is its exit code when the API server reported one.
    Exited { code: Option<i32> },
    /// The session could not start or broke off: why, and where the failure came from.
    Failed(ExecFailure),
    /// The front end closed the session.
    Closed,
}

/// Without the command's words, as [`ExecRequest`]'s: they can hold a secret.
impl std::fmt::Debug for ExecState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ExecState::Connecting => f.write_str("Connecting"),
            ExecState::Running { command } => f
                .debug_struct("Running")
                .field("command_args", &command.len())
                .finish(),
            ExecState::Exited { code } => f.debug_struct("Exited").field("code", code).finish(),
            ExecState::Failed(failure) => f.debug_tuple("Failed").field(failure).finish(),
            ExecState::Closed => f.write_str("Closed"),
        }
    }
}

/// Why a session failed: a sentence safe to show, and its [`ExecFailureKind`], so a front end
/// can word it without guessing from the text. It reads as its message (`Deref<Target = str>`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExecFailure {
    pub kind: ExecFailureKind,
    pub message: String,
}

/// Where a session's failure came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExecFailureKind {
    /// The API server, or the kubelet and container runtime behind it, refused or failed the
    /// exec, and said why (RBAC, a pod or container not found or not running, a command that
    /// failed to start).
    Server,
    /// Flint could not sign in to the cluster: the exec auth plugin is missing or failed, a
    /// client certificate or key could not be read, the kubeconfig is invalid, or the server
    /// answered 401. A local problem: the error never came from the pod.
    SignIn,
    /// Flint could not reach the API server: the cluster is not connected, or the connection
    /// was refused, reset or timed out before the exec started.
    Unreachable,
    /// The exec connection broke after the command started.
    Connection,
    /// The connection to the cluster could not be upgraded to the WebSocket an exec needs: a
    /// proxy answered the upgrade with a plain response, or stripped its `Upgrade` and
    /// `Connection` headers, so the API server answered 400 "Upgrade request required".
    Upgrade,
    /// Neither shell Flint tries is in the container.
    MissingShell,
    /// The cluster is protected (ADR-0015): Flint opens no shell in it until the user unlocks
    /// or trusts it. Nothing reached the cluster.
    Protected,
    /// The session's context was removed, or now points to another API server than the one the
    /// session opened on, so Flint ended it (the message says which). Checked every
    /// 30 s while the session connects or runs.
    ContextChanged,
    /// Refused before the shell started: the context now points to another API server than its
    /// tab was opened for. Nothing ran.
    NotStartedMoved,
    /// Refused before the shell started: the context is gone. Nothing ran.
    NotStartedRemoved,
    /// Refused before the shell started: its pin is out of date, on the same server. Nothing ran.
    NotStartedStale,
    /// Refused before the shell started: the context was given another connection (user,
    /// credentials, server) than the command was chosen on. Nothing ran.
    NotStartedReconnected,
    /// Refused before the shell started: the pod it was for ([`ExecRequest::in_pod`]) was replaced
    /// or is gone. Nothing ran.
    NotStartedReplaced,
    /// Refused before the shell started: Flint could not tell whether the pod is still the one it
    /// was for. Nothing ran.
    NotStartedUnconfirmed,
    /// Refused with its connection already open: its pin is out of date, on the same server.
    EndedStale,
    /// Anything else: no cause Flint can name (the full text says what happened).
    Other,
}

impl ExecFailure {
    pub fn new(kind: ExecFailureKind, message: impl Into<String>) -> Self {
        Self {
            kind,
            message: message.into(),
        }
    }
}

impl std::ops::Deref for ExecFailure {
    type Target = str;
    fn deref(&self) -> &str {
        &self.message
    }
}

impl std::fmt::Display for ExecFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl ExecFailureKind {
    /// Where an error starting the exec came from: from kube's error itself (an auth error
    /// anywhere in its chain, a failed upgrade), then from what core made of it. Only the API
    /// server's own `Status` is `Server`; a bare HTTP code is not the pod's.
    fn of(err: &kube::Error, error: &ClusterError) -> Self {
        use kube::client::UpgradeConnectionError as U;
        match err {
            kube::Error::UpgradeConnection(U::ProtocolSwitch(code)) if code.as_u16() == 401 => {
                return ExecFailureKind::SignIn;
            }
            kube::Error::UpgradeConnection(_) => return ExecFailureKind::Upgrade,
            // The request reached the API server without its upgrade headers: a proxy on the
            // way stripped them (`UpgradeAwareHandler` refuses a plain request this way).
            kube::Error::Api(status)
                if status.code == 400 && status.message == UPGRADE_REQUIRED =>
            {
                return ExecFailureKind::Upgrade;
            }
            _ => {}
        }
        if crate::cluster::find_auth_error(err).is_some() {
            return ExecFailureKind::SignIn;
        }
        match error {
            ClusterError::Api(_) => ExecFailureKind::Server,
            ClusterError::Http { code: 401, .. } => ExecFailureKind::SignIn,
            ClusterError::Http { .. } => ExecFailureKind::Other,
            ClusterError::Timeout { .. } | ClusterError::Transport { .. } => {
                ExecFailureKind::Unreachable
            }
            ClusterError::UnknownContext(_)
            | ClusterError::Config { .. }
            | ClusterError::ProxyRoute { .. }
            | ClusterError::ExecPluginNotFound { .. }
            | ClusterError::ExecPlugin { .. } => ExecFailureKind::SignIn,
            ClusterError::Kube(_) | ClusterError::SignIn(_) | ClusterError::ProxySettingUnknown => {
                ExecFailureKind::Other
            }
        }
    }
}

impl ExecState {
    /// Whether the remote command is gone (exited, failed, or closed). Input is then ignored,
    /// but the screen can still be scrolled and selected.
    pub fn is_finished(&self) -> bool {
        matches!(
            self,
            ExecState::Exited { .. } | ExecState::Failed(_) | ExecState::Closed
        )
    }
}

/// A session's state and screen at one moment. Immutable; shared with front ends.
#[derive(Debug, Clone, PartialEq)]
pub struct ExecSnapshot {
    pub state: ExecState,
    pub terminal: TerminalSnapshot,
    /// Input typed while a shell that turned out not to exist was tried could not be safely
    /// replayed. Set once the replacement shell shows it started, by printing or by exiting
    /// with a code, and stays set after that.
    pub input_not_replayed: bool,
}

/// What happened to a paste sent through [`ExecSession::paste_if_bracketed`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BracketedPaste {
    /// Accepted for sending with bracketed paste markers.
    Pasted,
    /// Bracketed paste was unavailable in this shell attempt, so the front end can ask
    /// before sending it with [`ExecSession::paste_confirmed`].
    Unbracketed(ShellAttempt),
    /// Dropped because the command ended or its queued input was discarded during fallback.
    Discarded,
}

/// The shell attempt a paste was asked about for, and how it took pastes then: only that shell,
/// still taking them so, gets the paste confirmed.
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct ShellAttempt {
    id: u64,
    bracketed: bool,
}

impl std::fmt::Debug for ShellAttempt {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("ShellAttempt")
    }
}

impl ShellAttempt {
    /// Whether the program took pastes bracketed: as one text, with its escape characters left
    /// out ([`TerminalModel::paste_bytes`]).
    pub fn bracketed(self) -> bool {
        self.bracketed
    }

    fn next() -> u64 {
        // Distinct across sessions as well as across fallback attempts within one session.
        static NEXT: AtomicU64 = AtomicU64::new(0);
        NEXT.fetch_add(1, Ordering::Relaxed)
    }
}

/// What happened to a paste sent through [`ExecSession::paste_confirmed`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConfirmedPaste {
    /// Accepted for sending in the confirmed shell attempt.
    Pasted,
    /// The attempt changed, ended or took pastes another way before the paste could be sent.
    Discarded,
}

/// What a front end asks of a running session. Keystrokes and pastes carry what [`Sent`]
/// says. [`Input::Resize`] and [`Input::Close`] never wait in the queue: `Session::recv` makes
/// them from the size slot and the close signal.
pub(crate) enum Input {
    Write(Vec<u8>, Sent),
    Paste(String, Sent, Option<Confirmation>),
    AskPaste(oneshot::Sender<ShellAttempt>),
    PasteIfBracketed(String, Sent, oneshot::Sender<BracketedPaste>),
    Resize(TerminalSize),
    Scroll(i32),
    ScrollToBottom,
    StartSelection {
        kind: SelectionKind,
        row: u16,
        col: u16,
        side: Side,
    },
    UpdateSelection {
        row: u16,
        col: u16,
        side: Side,
    },
    ClearSelection,
    SelectionText(oneshot::Sender<Option<String>>),
    Close,
}

/// What a confirmed paste carries: how the program took pastes when it was asked about, and whom
/// to tell once it is sent. Dropping it says it was not.
pub(crate) struct Confirmation {
    bracketed: bool,
    sent: oneshot::Sender<()>,
}

/// What a keystroke or a paste carries besides itself: the share of the input budget reserved
/// for it, and the shell attempt it was sent during (see `Session::fallback`).
pub(crate) struct Sent {
    charge: Charge,
    attempt: u64,
}

/// A front end's handle to one exec session, from [`crate::CoreHandle::exec`].
///
/// Every method returns at once and works on any executor. Dropping the session closes it.
pub struct ExecSession {
    request: ExecRequest,
    inputs: async_channel::Sender<Input>,
    /// The size the terminal should have: a newer one replaces one not taken in yet.
    size: watch::Sender<TerminalSize>,
    /// Set by [`ExecSession::close`]; dropping it closes the session too.
    close: watch::Sender<bool>,
    budget: Arc<InputBudget>,
    /// The shell attempt input sent now belongs to, as the session task numbers them.
    attempt: Arc<AtomicU64>,
    rx: watch::Receiver<Arc<ExecSnapshot>>,
}

/// The core's side of a session: what [`run`] reads from and publishes to.
pub(crate) struct SessionChannels {
    inputs: async_channel::Receiver<Input>,
    size: watch::Receiver<TerminalSize>,
    close: watch::Receiver<bool>,
    budget: Arc<InputBudget>,
    attempt: Arc<AtomicU64>,
    out: watch::Sender<Arc<ExecSnapshot>>,
    model: TerminalModel,
}

impl ExecSession {
    pub(crate) fn new(request: ExecRequest) -> (Self, SessionChannels) {
        let model = TerminalModel::new(request.size);
        let first = Arc::new(ExecSnapshot {
            state: ExecState::Connecting,
            terminal: model.snapshot(),
            input_not_replayed: false,
        });
        let (out, mut rx) = watch::channel(first);
        rx.mark_changed();
        // Unbounded, so sending never blocks the UI; the input budget bounds what it holds,
        // and other messages are small and come at human speed.
        let (inputs_tx, inputs) = async_channel::unbounded();
        let (size_tx, size) = watch::channel(request.size);
        let (close_tx, close) = watch::channel(false);
        let budget = InputBudget::new(INPUT_BUDGET);
        let attempt = Arc::new(AtomicU64::new(ShellAttempt::next()));
        (
            Self {
                request,
                inputs: inputs_tx,
                size: size_tx,
                close: close_tx,
                budget: budget.clone(),
                attempt: attempt.clone(),
                rx,
            },
            SessionChannels {
                inputs,
                size,
                close,
                budget,
                attempt,
                out,
                model,
            },
        )
    }

    /// What this session was opened with.
    pub fn request(&self) -> &ExecRequest {
        &self.request
    }

    fn send(&self, input: Input) {
        // Fails only once the session task has ended; there is nothing left to tell. The
        // input's charge is given back as it is dropped.
        let _ = self.inputs.try_send(input);
    }

    /// Reserves `bytes` of the input budget for input sent now. The shell attempt is read
    /// first, so input reserved while one shell runs is never counted as the next one's.
    fn reserve(&self, bytes: usize) -> Result<Sent, InputRefused> {
        let attempt = self.attempt.load(Ordering::Acquire);
        self.reserve_for(bytes, attempt)
    }

    fn reserve_for(&self, bytes: usize, attempt: u64) -> Result<Sent, InputRefused> {
        Ok(Sent {
            charge: budget::reserve(&self.budget, bytes)?,
            attempt,
        })
    }

    /// Sends keystrokes (already encoded for the terminal) to the command, and scrolls the view
    /// back to the bottom. Ignored once the command has finished. Refused, and nothing sent,
    /// when they do not fit in what the session holds for a command that is not reading its
    /// input ([`INPUT_BUDGET`]).
    pub fn write(&self, bytes: impl Into<Vec<u8>>) -> Result<(), InputRefused> {
        let bytes = bytes.into();
        if bytes.is_empty() {
            return Ok(());
        }
        let sent = self.reserve(bytes.len())?;
        self.send(Input::Write(bytes, sent));
        Ok(())
    }

    /// Pastes `text`, bracketed when the program asked for it (see
    /// [`TerminalModel::paste_bytes`]). Refused whole, as [`ExecSession::write`] is.
    pub fn paste(&self, text: impl Into<String>) -> Result<(), InputRefused> {
        let text = text.into();
        let sent = self.reserve(text.len() + PASTE_MARKERS)?;
        self.send(Input::Paste(text, sent, None));
        Ok(())
    }

    /// Pastes `text` only if the program has bracketed paste on when the paste reaches it, and
    /// reports what happened. A front end asks before pasting several lines that would each
    /// run; deciding from its last snapshot could miss the program turning the mode off
    /// (bash does while it runs a command). Refused at once, as [`ExecSession::paste`] is.
    pub fn paste_if_bracketed(
        &self,
        text: impl Into<String>,
    ) -> Result<impl Future<Output = BracketedPaste> + Send + 'static, InputRefused> {
        let text = text.into();
        let sent = self.reserve(text.len() + PASTE_MARKERS)?;
        let (reply, rx) = oneshot::channel();
        self.send(Input::PasteIfBracketed(text, sent, reply));
        Ok(async move { rx.await.unwrap_or(BracketedPaste::Discarded) })
    }

    /// The shell there is now and how it takes pastes, from its live mode, for a paste the front
    /// end asks about in any mode: [`ExecSession::paste_confirmed`] sends it to that shell in that
    /// mode only. `None` once the command has finished.
    pub fn ask_paste(&self) -> impl Future<Output = Option<ShellAttempt>> + Send + 'static {
        let (reply, rx) = oneshot::channel();
        self.send(Input::AskPaste(reply));
        async move { rx.await.ok() }
    }

    /// Pastes `text` only in the shell attempt for which the front end asked, and only while the
    /// program takes pastes as it did then. Refused at once if it exceeds the input budget. The
    /// result also covers either changing after the input was queued.
    pub fn paste_confirmed(
        &self,
        text: impl Into<String>,
        attempt: ShellAttempt,
    ) -> Result<impl Future<Output = ConfirmedPaste> + Send + 'static, InputRefused> {
        let (reply, rx) = oneshot::channel();
        if attempt.id == self.attempt.load(Ordering::Acquire) {
            let text = text.into();
            let sent = self.reserve_for(text.len() + PASTE_MARKERS, attempt.id)?;
            let confirmation = Confirmation {
                bracketed: attempt.bracketed,
                sent: reply,
            };
            self.send(Input::Paste(text, sent, Some(confirmation)));
        }
        Ok(async move {
            match rx.await {
                Ok(()) => ConfirmedPaste::Pasted,
                Err(_) => ConfirmedPaste::Discarded,
            }
        })
    }

    /// How many bytes of input wait for the command to read them (or for the session to take
    /// them in): at most [`INPUT_BUDGET`], plus a little for the terminal's own replies.
    pub fn queued_input(&self) -> usize {
        self.budget.used()
    }

    /// Resizes the terminal and tells the pod's TTY. Never waits behind input: a size not
    /// taken in yet is replaced.
    pub fn resize(&self, size: TerminalSize) {
        self.size.send_if_modified(|current| {
            let changed = *current != size;
            *current = size;
            changed
        });
    }

    /// Scrolls the view by `lines`: positive goes up into the history.
    pub fn scroll(&self, lines: i32) {
        self.send(Input::Scroll(lines));
    }

    pub fn scroll_to_bottom(&self) {
        self.send(Input::ScrollToBottom);
    }

    /// Starts a selection at screen cell (`row`, `col`).
    pub fn start_selection(&self, kind: SelectionKind, row: u16, col: u16, side: Side) {
        self.send(Input::StartSelection {
            kind,
            row,
            col,
            side,
        });
    }

    /// Extends the selection to screen cell (`row`, `col`).
    pub fn update_selection(&self, row: u16, col: u16, side: Side) {
        self.send(Input::UpdateSelection { row, col, side });
    }

    pub fn clear_selection(&self) {
        self.send(Input::ClearSelection);
    }

    /// The selected text, for copying. `None` without a selection or once the session ended.
    pub fn selection_text(&self) -> impl Future<Output = Option<String>> + Send + 'static {
        let (reply, rx) = oneshot::channel();
        self.send(Input::SelectionText(reply));
        async move { rx.await.ok().flatten() }
    }

    /// Ends the session and its connection, before any input still waiting. The pod is sent
    /// nothing, so the command may go on there. Dropping the session does the same.
    pub fn close(&self) {
        self.close.send_replace(true);
    }

    /// Waits until a snapshot newer than the last one read with [`ExecSession::latest`] is
    /// published. The first call resolves at once. Returns `false` once the session task has
    /// ended (after [`ExecSession::close`], or when the core stopped).
    pub async fn changed(&mut self) -> bool {
        self.rx.changed().await.is_ok()
    }

    /// The newest snapshot, marking it as seen.
    pub fn latest(&mut self) -> Arc<ExecSnapshot> {
        self.rx.borrow_and_update().clone()
    }

    /// The newest snapshot, without marking it as seen.
    pub fn peek(&self) -> Arc<ExecSnapshot> {
        self.rx.borrow().clone()
    }

    /// A reader of this session's snapshots that a task can wait on while the session itself
    /// stays with whoever sends it input (a view). Its first [`ExecUpdates::changed`] resolves
    /// at once.
    pub fn updates(&self) -> ExecUpdates {
        let mut rx = self.rx.clone();
        rx.mark_changed();
        ExecUpdates { rx }
    }
}

/// Reads an [`ExecSession`]'s snapshots from elsewhere; see [`ExecSession::updates`].
#[derive(Debug)]
pub struct ExecUpdates {
    rx: watch::Receiver<Arc<ExecSnapshot>>,
}

impl ExecUpdates {
    /// Waits until a snapshot newer than the last one read with [`ExecUpdates::latest`] is
    /// published. Returns `false` once the session task has ended. Works on any executor.
    pub async fn changed(&mut self) -> bool {
        self.rx.changed().await.is_ok()
    }

    /// The newest snapshot, marking it as seen.
    pub fn latest(&mut self) -> Arc<ExecSnapshot> {
        self.rx.borrow_and_update().clone()
    }
}

impl std::fmt::Debug for ExecSession {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ExecSession")
            .field("request", &self.request)
            .finish_non_exhaustive()
    }
}

/// A started remote command: its TTY's streams, resize channel, and exit status.
pub(crate) struct Process {
    stdin: Pin<Box<dyn AsyncWrite + Send>>,
    stdout: Pin<Box<dyn AsyncRead + Send>>,
    resize: Option<futures::channel::mpsc::Sender<kube::api::TerminalSize>>,
    /// Resolves with the status the API server sends when the command ends, if it sends one.
    status: BoxFuture<'static, Option<Status>>,
    /// Resolves when the connection is gone, with why it broke, if it did. Dropping it, at any
    /// point, closes the connection.
    finish: BoxFuture<'static, Result<(), String>>,
}

/// Why a command could not be started.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct LaunchError {
    message: String,
    kind: ExecFailureKind,
    /// The container has no such executable: try the next shell.
    missing_command: bool,
}

impl LaunchError {
    fn new(message: String) -> Self {
        Self {
            message,
            // Not `Connection`, which is a command that started and was cut off.
            kind: ExecFailureKind::Other,
            missing_command: false,
        }
    }

    /// A kube error from starting `executable`, without exec plugin details (see
    /// [`ClusterError::kube`]). Only an error status from the API server can say the
    /// executable is missing; a local error such as a missing auth plugin or certificate file
    /// ("No such file or directory") must not make the next shell be tried.
    fn kube(err: kube::Error, executable: &str) -> Self {
        let from_server = matches!(err, kube::Error::Api(_));
        // Classified from kube's error as well as core's, which keeps less of it. The kubelet's
        // plain-text refusal of a stopped container is the server's reason here, and only here.
        let error = match ApiError::from_kube(&err).and_then(|api| api.kubelet_refusal()) {
            Some(reason) => ClusterError::Api(reason),
            None => ClusterError::kube_ref(&err),
        };
        let kind = ExecFailureKind::of(&err, &error);
        let message = error.to_string();
        let missing_command = from_server && is_missing_command(&message, executable);
        Self {
            kind: if missing_command {
                ExecFailureKind::MissingShell
            } else {
                kind
            },
            missing_command,
            message,
        }
    }
}

/// Starts commands in one container. A seam so the session logic is testable without a cluster.
pub(crate) trait Launcher: Send + Sync + 'static {
    fn launch(&self, command: Vec<String>) -> BoxFuture<'static, Result<Process, LaunchError>>;
    /// Reads the pod and compares its uid with `uid`.
    fn confirm(&self, uid: &str) -> BoxFuture<'static, Result<(), ExecFailure>>;
    /// The time a read is dated with: it goes on while the computer sleeps. `None` if it can't be
    /// read, which dates nothing.
    fn now(&self) -> Option<Duration> {
        sleep_clock::now()
    }
}

/// Runs commands with `Api::<Pod>::exec`.
struct KubeLauncher {
    api: Api<Pod>,
    pod: String,
    container: Option<String>,
}

impl Launcher for KubeLauncher {
    /// Through the client the exec uses, so a sign-in it needs is done by then.
    fn confirm(&self, uid: &str) -> BoxFuture<'static, Result<(), ExecFailure>> {
        let api = self.api.clone();
        let pod = self.pod.clone();
        let uid = uid.to_owned();
        async move {
            let read = api.get(&pod).await;
            same_pod(&pod, &uid, read)
        }
        .boxed()
    }

    fn launch(&self, command: Vec<String>) -> BoxFuture<'static, Result<Process, LaunchError>> {
        let api = self.api.clone();
        let pod = self.pod.clone();
        let mut params = AttachParams::interactive_tty()
            .max_stdin_buf_size(IO_BUFFER)
            .max_stdout_buf_size(IO_BUFFER);
        if let Some(container) = &self.container {
            params = params.container(container.clone());
        }
        async move {
            let executable = command.first().cloned().unwrap_or_default();
            let mut attached = api
                .exec(&pod, command, &params)
                .await
                .map_err(|e| LaunchError::kube(e, &executable))?;
            let missing = || LaunchError::new("the exec connection has no terminal".to_owned());
            let stdin = attached.stdin().ok_or_else(missing)?;
            let stdout = attached.stdout().ok_or_else(missing)?;
            // Resolves once kube's task has the status or has ended without one (its sender
            // lives in that task), so it says the connection ended without joining the task.
            let status = attached.take_status().ok_or_else(missing)?.shared();
            let ended = status.clone();
            let resize = attached.terminal_size();
            // `join` closes the command's stdin and waits for kube's task: join only once the task
            // is ending. Dropping `finish` before then (the session was closed) drops `attached`,
            // which aborts the task and closes the WebSocket.
            let finish = async move {
                ended.await;
                attached
                    .join()
                    .await
                    .map_err(|e| crate::cluster::error_chain(&e))
            };
            Ok(Process {
                stdin: Box::pin(stdin),
                stdout: Box::pin(stdout),
                resize,
                status: status.boxed(),
                finish: finish.boxed(),
            })
        }
        .boxed()
    }
}

/// Whether `read`, what reading `pod` gave, is the pod with `uid`.
fn same_pod(pod: &str, uid: &str, read: Result<Pod, kube::Error>) -> Result<(), ExecFailure> {
    use ExecFailureKind as K;
    let (kind, why) = match read {
        Ok(now) => match now.metadata.uid.as_deref() {
            Some(now) if now == uid => return Ok(()),
            Some(now) if !now.is_empty() => (
                K::NotStartedReplaced,
                format!("pod {pod} was replaced by another pod with the same name"),
            ),
            _ => (
                K::NotStartedUnconfirmed,
                format!("the server gave pod {pod} without a uid"),
            ),
        },
        Err(kube::Error::Api(status)) if status.code == 404 => {
            (K::NotStartedReplaced, format!("pod {pod} is gone"))
        }
        Err(kube::Error::Api(status)) if status.code == 403 => (
            K::NotStartedUnconfirmed,
            format!("your access does not allow reading pod {pod}"),
        ),
        Err(error) => {
            let error = LaunchError::kube(error, "");
            let kind = match error.kind {
                kind @ (K::SignIn | K::Unreachable) => kind,
                _ => K::NotStartedUnconfirmed,
            };
            (
                kind,
                format!("pod {pod} could not be read: {}", error.message),
            )
        }
    };
    Err(ExecFailure::new(kind, why))
}

/// Says why a session must end because its context changed ([`crate::recheck::reason`]), or
/// `None` while the context still points at the API server the session opened on.
pub(crate) type ContextCheck = Arc<dyn Fn() -> BoxFuture<'static, Option<String>> + Send + Sync>;

/// Asks the write gate whether a session's cluster may run a command now.
pub(crate) type LaunchCheck =
    Arc<dyn Fn() -> BoxFuture<'static, Result<(), WriteRefusal>> + Send + Sync>;

/// Runs a session's [`ContextCheck`] every so often (see [`crate::recheck`]), and holds its
/// [`LaunchCheck`].
pub(crate) struct ContextWatch {
    check: ContextCheck,
    launch: LaunchCheck,
    recheck: Recheck<Option<String>>,
}

impl ContextWatch {
    pub fn new(check: ContextCheck, launch: LaunchCheck, every: Duration) -> Self {
        Self {
            check,
            launch,
            recheck: Recheck::new(every),
        }
    }

    /// What the write gate says about running a command now.
    fn may_launch(&self) -> BoxFuture<'static, Result<(), WriteRefusal>> {
        (self.launch)()
    }

    /// Resolves with why the session must end, once a check says so. Cancel-safe: the timer
    /// and a check in flight carry over to the next call.
    async fn changed(&mut self) -> String {
        let Self { check, recheck, .. } = self;
        std::future::poll_fn(|cx| {
            loop {
                if let Some(reason) = std::task::ready!(recheck.poll_check(cx, || check())) {
                    return Poll::Ready(reason);
                }
            }
        })
        .await
    }
}

/// Runs a session on the core runtime: with a client, against the cluster, while `watch` finds
/// its context unchanged; without one, the session fails at once with the given reason (the
/// cluster is not connected, say).
pub(crate) async fn start(
    client: Result<(GatedClient, ContextWatch), WriteRefusal>,
    request: ExecRequest,
    channels: SessionChannels,
) {
    match client {
        Ok((client, watch)) => {
            let names =
                crate::api_path::validate_names(Some(&request.namespace), Some(&request.pod))
                    .map_err(|error| error.to_string());
            if let Err(error) = names.and_then(|()| request.check_command()) {
                let mut session = Session::new(channels);
                let failure = ExecFailure::new(ExecFailureKind::Other, error);
                session.set_state(ExecState::Failed(failure));
                session.linger().await;
                return;
            }
            let launcher = KubeLauncher {
                api: Api::namespaced(client.into_client(), &request.namespace),
                pod: request.pod.clone(),
                container: request.container.clone(),
            };
            run(launcher, request, channels, watch).await;
        }
        Err(refusal) => {
            let mut session = Session::new(channels);
            session.set_state(ExecState::Failed(refused(&refusal, false)));
            session.linger().await;
        }
    }
}

/// What came of asking the write gate.
enum GateAnswer {
    Open,
    Refused(WriteRefusal),
    /// The session was closed before the gate answered.
    Closed,
}

/// Asks the write gate, taking in what is typed meanwhile. Input goes first, so a session closed
/// by the time the gate answers counts as closed.
async fn ask_gate(
    session: &mut Session,
    mut answer: BoxFuture<'static, Result<(), WriteRefusal>>,
    pending: &mut Replay,
) -> GateAnswer {
    loop {
        tokio::select! {
            biased;
            input = session.next_input() => {
                if session.handle_offline(input, Some(&mut *pending)) == Flow::Close {
                    return GateAnswer::Closed;
                }
            }
            result = &mut answer => {
                return match result {
                    Ok(()) => GateAnswer::Open,
                    Err(refusal) => GateAnswer::Refused(refusal),
                };
            }
        }
    }
}

/// What came of reading the pod a session is for.
enum PodAnswer {
    /// It is that pod, and the write gate, asked after the read, is open.
    Same,
    Failed(ExecFailure),
    /// The session was closed first.
    Closed,
}

/// Whether what was read at `since` is no older than [`POD_CHECK_WITHIN`] at `now`. Without both
/// times it counts as older.
fn within_check(since: Option<Duration>, now: Option<Duration>) -> bool {
    let age = since
        .zip(now)
        .and_then(|(since, now)| now.checked_sub(since));
    age.is_some_and(|age| age <= POD_CHECK_WITHIN)
}

/// Reads the pod, then asks the write gate again, taking in what is typed meanwhile. The read is
/// dated from before it is sent, since its answer may have been on the way for long: when the two
/// together take longer than [`POD_CHECK_WITHIN`], both are asked again. The timer that ends a slow
/// read stands still while the computer sleeps, so an answer is also dated by [`Launcher::now`].
async fn confirm_pod(
    launcher: &impl Launcher,
    (pod, uid): (&str, &str),
    session: &mut Session,
    watch: &mut ContextWatch,
    pending: &mut Replay,
) -> PodAnswer {
    for _ in 0..POD_CHECKS {
        let since = launcher.now();
        let until = Instant::now() + POD_CHECK_WITHIN;
        let mut read = launcher.confirm(uid);
        let answer = loop {
            tokio::select! {
                biased;
                input = session.next_input() => {
                    if session.handle_offline(input, Some(&mut *pending)) == Flow::Close {
                        return PodAnswer::Closed;
                    }
                }
                reason = watch.changed() => return PodAnswer::Failed(context_changed(reason)),
                result = &mut read => break Some(result),
                () = tokio::time::sleep_until(until) => break None,
            }
        };
        match answer {
            None => continue,
            // From before a sleep: a slow answer, which says nothing of the pod or the server now.
            Some(_) if !within_check(since, launcher.now()) => continue,
            Some(Ok(())) => {}
            Some(Err(failure)) => return PodAnswer::Failed(failure),
        }
        match ask_gate(session, watch.may_launch(), pending).await {
            GateAnswer::Open if within_check(since, launcher.now()) => return PodAnswer::Same,
            GateAnswer::Open => {}
            GateAnswer::Refused(refusal) => return PodAnswer::Failed(refused(&refusal, false)),
            GateAnswer::Closed => return PodAnswer::Closed,
        }
    }
    PodAnswer::Failed(ExecFailure::new(
        ExecFailureKind::NotStartedUnconfirmed,
        format!(
            "checking that pod {pod} is still the same took longer than {} s, {POD_CHECKS} times",
            POD_CHECK_WITHIN.as_secs()
        ),
    ))
}

/// How a session shows a refusal from the write gate. `connected`: its connection was open, so
/// it cannot say that nothing started.
fn refused(refusal: &WriteRefusal, connected: bool) -> ExecFailure {
    let kind = match refusal {
        WriteRefusal::Protected { .. } => ExecFailureKind::Protected,
        WriteRefusal::Moved { .. } | WriteRefusal::Removed { .. } if connected => {
            ExecFailureKind::ContextChanged
        }
        WriteRefusal::Moved { .. } => ExecFailureKind::NotStartedMoved,
        WriteRefusal::Removed { .. } => ExecFailureKind::NotStartedRemoved,
        WriteRefusal::Stale { .. }
        | WriteRefusal::Unsettled { .. }
        | WriteRefusal::Reconnected { .. }
            if connected =>
        {
            ExecFailureKind::EndedStale
        }
        WriteRefusal::Reconnected { .. } => ExecFailureKind::NotStartedReconnected,
        WriteRefusal::Stale { .. } | WriteRefusal::Unsettled { .. } => {
            ExecFailureKind::NotStartedStale
        }
        WriteRefusal::NotConnected { .. }
        | WriteRefusal::FleetActionOnly { .. }
        | WriteRefusal::Stopped => ExecFailureKind::Unreachable,
    };
    ExecFailure::new(kind, refusal.to_string())
}

/// The session task: tries each candidate command, drives the one that starts, then keeps the
/// screen available until the front end closes the session. Ends the command, closing its
/// connection, when `watch` finds the context changed.
pub(crate) async fn run(
    launcher: impl Launcher,
    request: ExecRequest,
    channels: SessionChannels,
    mut watch: ContextWatch,
) {
    let mut session = Session::new(channels);
    let candidates = request.candidates();
    // Typed before the command started; sent once it has.
    let mut pending = Replay::default();
    let mut input_not_replayed = false;
    for (i, command) in candidates.iter().enumerate() {
        let last = i + 1 == candidates.len();
        session.set_state(ExecState::Connecting);
        // Every command asks the gate, before it is launched and before it is handed the input.
        match ask_gate(&mut session, watch.may_launch(), &mut pending).await {
            GateAnswer::Open => {}
            GateAnswer::Refused(refusal) => {
                session.set_state(ExecState::Failed(refused(&refusal, false)));
                break;
            }
            GateAnswer::Closed => {
                session.set_state(ExecState::Closed);
                return;
            }
        }
        // The last step before the exec, which goes by the pod's name.
        if let Some(uid) = &request.uid {
            let pod = (request.pod.as_str(), uid.as_str());
            match confirm_pod(&launcher, pod, &mut session, &mut watch, &mut pending).await {
                PodAnswer::Same => {}
                PodAnswer::Failed(failure) => {
                    session.set_state(ExecState::Failed(failure));
                    break;
                }
                PodAnswer::Closed => {
                    session.set_state(ExecState::Closed);
                    return;
                }
            }
        }
        let mut launch = launcher.launch(command.clone());
        let launched = loop {
            tokio::select! {
                result = &mut launch => break Some(result),
                input = session.next_input() => {
                    if session.handle_offline(input, Some(&mut pending)) == Flow::Close {
                        session.set_state(ExecState::Closed);
                        return;
                    }
                }
                reason = watch.changed() => {
                    session.set_state(ExecState::Failed(context_changed(reason)));
                    break None;
                }
            }
        };
        // The context changed: the connection being opened is dropped.
        let Some(launched) = launched else { break };
        let process = match launched {
            Ok(process) => process,
            Err(e) if e.missing_command && !last => {
                tracing::debug!(?command, "command not in the container; trying the next");
                input_not_replayed |= session.fallback(&mut pending);
                continue;
            }
            Err(e) => {
                session.set_state(ExecState::Failed(ExecFailure::new(e.kind, e.message)));
                break;
            }
        };
        // Leaving this turn of the loop drops the process, which closes its connection.
        match ask_gate(&mut session, watch.may_launch(), &mut pending).await {
            GateAnswer::Open => {}
            GateAnswer::Refused(refusal) => {
                session.set_state(ExecState::Failed(refused(&refusal, true)));
                break;
            }
            GateAnswer::Closed => {
                session.set_state(ExecState::Closed);
                return;
            }
        }
        session.set_state(ExecState::Running {
            command: command.clone(),
        });
        let executable = command.first().map_or("", String::as_str);
        match session
            .drive(
                process,
                executable,
                &mut pending,
                !last,
                input_not_replayed,
                &mut watch,
            )
            .await
        {
            Outcome::MissingCommand(_) if !last => {
                tracing::debug!(?command, "command not in the container; trying the next");
                input_not_replayed |= session.fallback(&mut pending);
                // Some runtimes print the error on the TTY: start the next shell on a clean
                // screen.
                session.reset_screen();
                continue;
            }
            Outcome::MissingCommand(message) => session.set_state(ExecState::Failed(
                ExecFailure::new(ExecFailureKind::MissingShell, message),
            )),
            Outcome::Done(ExecState::Closed) => {
                session.set_state(ExecState::Closed);
                return;
            }
            Outcome::Done(state) => session.set_state(state),
        }
        break;
    }
    // No command will take it any more: give its bytes back.
    drop(pending);
    session.linger().await;
}

#[derive(Debug, PartialEq, Eq)]
enum Flow {
    Continue,
    Close,
}

#[derive(Debug, PartialEq, Eq)]
enum Outcome {
    /// The command does not exist in the container; nothing ran.
    MissingCommand(String),
    Done(ExecState),
}

/// Where a running command's input goes: bytes to the task that writes the pod's stdin, and
/// sizes to the task that resizes its TTY. Each has its own task, so a slow upload never stops
/// output from being read (kube's message loop does both on one task), and a resize never
/// waits behind bytes the pod does not read.
struct ToPod {
    stdin: mpsc::UnboundedSender<Chunk>,
    size: watch::Sender<TerminalSize>,
}

/// Bytes for the pod's stdin, with their share of the input budget.
struct Chunk {
    bytes: Vec<u8>,
    charge: Charge,
}

impl ToPod {
    fn write(&self, bytes: Vec<u8>, charge: Charge) {
        // Fails once the writer is gone; dropping the chunk gives its bytes back.
        let _ = self.stdin.send(Chunk { bytes, charge });
    }
}

/// Input kept for the next command to try, while the one starting may turn out not to exist,
/// and before any started, everything typed. All of it is charged to the session's budget, so
/// a copy of input already sent counts twice.
#[derive(Default)]
struct Replay {
    bytes: Vec<u8>,
    charge: Option<Charge>,
    /// Replies for confirmed pastes buffered while the shell starts. If there are any, the
    /// batch can only be sent in this attempt. Replaying around a gap could run something
    /// never typed.
    confirmations: Vec<oneshot::Sender<()>>,
    /// Some input could not be kept for replay, so none of it is kept.
    dropped: bool,
}

impl Replay {
    fn is_empty(&self) -> bool {
        self.bytes.is_empty()
    }

    /// Keeps `bytes`, with what was reserved for them.
    fn take_in(&mut self, bytes: Vec<u8>, charge: Charge) {
        if self.dropped {
            return;
        }
        self.bytes.extend(bytes);
        match &mut self.charge {
            Some(held) => held.absorb(charge),
            None => self.charge = Some(charge),
        }
    }

    /// Keeps a copy of `bytes`, sent to the command, if the budget has room for it; otherwise
    /// drops everything kept.
    fn keep(&mut self, bytes: &[u8], budget: &Arc<InputBudget>) {
        if self.dropped || bytes.is_empty() {
            return;
        }
        match budget::reserve(budget, bytes.len()) {
            Ok(charge) => self.take_in(bytes.to_vec(), charge),
            Err(_) => self.drop_all(),
        }
    }

    /// Hands over what is kept, keeping nothing.
    fn take(&mut self) -> Option<(Vec<u8>, Charge)> {
        let bytes = std::mem::take(&mut self.bytes);
        self.charge.take().map(|charge| (bytes, charge))
    }

    fn write_to(&mut self, to_pod: &ToPod) {
        if let Some((bytes, charge)) = self.take() {
            to_pod.write(bytes, charge);
        }
        for reply in self.confirmations.drain(..) {
            let _ = reply.send(());
        }
    }

    fn clear(&mut self) {
        drop(self.take());
        self.confirmations.clear();
    }

    fn drop_all(&mut self) {
        self.clear();
        self.dropped = true;
    }
}

struct Session {
    model: TerminalModel,
    state: ExecState,
    inputs: async_channel::Receiver<Input>,
    size: watch::Receiver<TerminalSize>,
    /// The handle can still send sizes.
    sizing: bool,
    close: watch::Receiver<bool>,
    budget: Arc<InputBudget>,
    attempt: Arc<AtomicU64>,
    current_attempt: u64,
    /// Ordinary input can cross attempts while its replay is intact.
    first_replayable_attempt: u64,
    out: watch::Sender<Arc<ExecSnapshot>>,
    last_publish: Option<Instant>,
    /// Output arrived since the last snapshot.
    dirty: bool,
    /// See [`ExecSnapshot::input_not_replayed`].
    input_not_replayed: bool,
}

impl Session {
    fn new(channels: SessionChannels) -> Self {
        let current_attempt = channels.attempt.load(Ordering::Acquire);
        Self {
            model: channels.model,
            state: ExecState::Connecting,
            inputs: channels.inputs,
            size: channels.size,
            sizing: true,
            close: channels.close,
            budget: channels.budget,
            attempt: channels.attempt,
            current_attempt,
            first_replayable_attempt: current_attempt,
            out: channels.out,
            last_publish: None,
            dirty: false,
            input_not_replayed: false,
        }
    }

    fn publish(&mut self) {
        self.dirty = false;
        self.last_publish = Some(Instant::now());
        self.out.send_replace(Arc::new(ExecSnapshot {
            state: self.state.clone(),
            terminal: self.model.snapshot(),
            input_not_replayed: self.input_not_replayed,
        }));
    }

    fn set_state(&mut self, state: ExecState) {
        if state != self.state {
            self.state = state;
            self.publish();
        }
    }

    /// Output, scrolling or a selection changed the screen: publish now if the last snapshot is
    /// a frame old, else when it is (see `deadline`).
    fn screen_changed(&mut self) {
        match self.last_publish {
            Some(at) if at.elapsed() < FRAME => self.dirty = true,
            _ => self.publish(),
        }
    }

    /// When the held-back output must be published.
    fn deadline(&self) -> Option<Instant> {
        self.dirty
            .then(|| self.last_publish.map_or_else(Instant::now, |at| at + FRAME))
    }

    /// Starts the next attempt. If replay was dropped, also discard ordinary input still
    /// queued from earlier attempts so the next shell does not receive only part of it.
    fn fallback(&mut self, pending: &mut Replay) -> bool {
        self.current_attempt = ShellAttempt::next();
        self.attempt.store(self.current_attempt, Ordering::Release);
        if !pending.confirmations.is_empty() {
            pending.drop_all();
        }
        let dropped = std::mem::take(&mut pending.dropped);
        if dropped {
            self.first_replayable_attempt = self.current_attempt;
        }
        dropped
    }

    /// This attempt and how it takes pastes, for a question about one.
    fn asked(&self) -> ShellAttempt {
        ShellAttempt {
            id: self.current_attempt,
            bracketed: self.model.bracketed_paste(),
        }
    }

    /// Whether the queued input can still be sent to this shell attempt. A confirmed paste also
    /// needs the mode its question described.
    fn is_stale(&self, input: &Result<Input, async_channel::RecvError>) -> bool {
        match input {
            Ok(Input::Paste(_, sent, Some(asked))) => {
                sent.attempt != self.current_attempt
                    || asked.bracketed != self.model.bracketed_paste()
            }
            Ok(
                Input::Write(_, sent)
                | Input::Paste(_, sent, _)
                | Input::PasteIfBracketed(_, sent, _),
            ) => sent.attempt < self.first_replayable_attempt,
            _ => false,
        }
    }

    /// What the front end asks next: closing first, then a new size, then queued input, so
    /// neither of the first two waits behind input. Cancel-safe.
    async fn recv(&mut self) -> Result<Input, async_channel::RecvError> {
        loop {
            tokio::select! {
                biased;
                // Dropping the handle drops the sender, which closes too.
                _ = self.close.wait_for(|closed| *closed) => return Ok(Input::Close),
                changed = self.size.changed(), if self.sizing => match changed {
                    Ok(()) => return Ok(Input::Resize(*self.size.borrow_and_update())),
                    Err(_) => self.sizing = false,
                },
                input = self.inputs.recv() => return input,
            }
        }
    }

    /// The next input, publishing held-back screen changes when their frame is due meanwhile.
    async fn next_input(&mut self) -> Result<Input, async_channel::RecvError> {
        loop {
            let Some(deadline) = self.deadline() else {
                return self.recv().await;
            };
            tokio::select! {
                input = self.recv() => return input,
                () = tokio::time::sleep_until(deadline) => self.publish(),
            }
        }
    }

    /// Handles input that does not need the remote command. `pending` collects keystrokes while
    /// the command starts; `None` drops them (the command has finished), giving their bytes
    /// back.
    fn handle_offline(
        &mut self,
        input: Result<Input, async_channel::RecvError>,
        pending: Option<&mut Replay>,
    ) -> Flow {
        if self.is_stale(&input) {
            // Dropping it gives its bytes back and resolves a bracketed paste as discarded.
            return Flow::Continue;
        }
        let Ok(input) = input else {
            // The session handle is gone.
            return Flow::Close;
        };
        match input {
            Input::Write(bytes, sent) => {
                if let Some(pending) = pending {
                    pending.take_in(bytes, sent.charge);
                }
            }
            Input::Paste(text, Sent { mut charge, .. }, reply) => {
                if let Some(pending) = pending.filter(|pending| !pending.dropped) {
                    let bytes = self.model.paste_bytes(&text);
                    charge.set(bytes.len());
                    if let Some(Confirmation { sent, .. }) = reply {
                        if bytes.is_empty() {
                            let _ = sent.send(());
                            return Flow::Continue;
                        }
                        pending.confirmations.push(sent);
                    }
                    pending.take_in(bytes, charge);
                }
            }
            Input::PasteIfBracketed(_, _, reply) => {
                let result = if pending.is_some() {
                    // The command is starting and can still take confirmed input.
                    BracketedPaste::Unbracketed(self.asked())
                } else {
                    BracketedPaste::Discarded
                };
                let _ = reply.send(result);
            }
            // Only while the command starts: a finished one takes no paste, which dropping says.
            Input::AskPaste(reply) => {
                if pending.is_some() {
                    let _ = reply.send(self.asked());
                }
            }
            Input::Resize(size) => {
                self.model.resize(size);
                self.screen_changed();
            }
            Input::Scroll(lines) => {
                self.model.scroll(lines);
                self.screen_changed();
            }
            Input::ScrollToBottom => {
                self.model.scroll_to_bottom();
                self.screen_changed();
            }
            Input::StartSelection {
                kind,
                row,
                col,
                side,
            } => {
                self.model.start_selection(kind, row, col, side);
                self.screen_changed();
            }
            Input::UpdateSelection { row, col, side } => {
                self.model.update_selection(row, col, side);
                self.screen_changed();
            }
            Input::ClearSelection => {
                self.model.clear_selection();
                self.screen_changed();
            }
            Input::SelectionText(reply) => {
                let _ = reply.send(self.model.selection_text());
            }
            Input::Close => return Flow::Close,
        }
        Flow::Continue
    }

    /// Handles input while the command runs. `unconfirmed` keeps a copy of keystrokes until the
    /// command shows it exists, for the next shell if it does not.
    fn handle_live(
        &mut self,
        input: Result<Input, async_channel::RecvError>,
        to_pod: &ToPod,
        unconfirmed: Option<&mut Replay>,
    ) -> Flow {
        if self.is_stale(&input) {
            return Flow::Continue;
        }
        let (bytes, mut charge, confirmation) = match input {
            Ok(Input::Write(bytes, sent)) => (bytes, sent.charge, None),
            Ok(Input::Paste(text, sent, reply)) => {
                (self.model.paste_bytes(&text), sent.charge, reply)
            }
            Ok(Input::PasteIfBracketed(text, sent, reply)) => {
                if !self.model.bracketed_paste() {
                    let _ = reply.send(BracketedPaste::Unbracketed(self.asked()));
                    return Flow::Continue;
                }
                let _ = reply.send(BracketedPaste::Pasted);
                (self.model.paste_bytes(&text), sent.charge, None)
            }
            Ok(Input::AskPaste(reply)) => {
                let _ = reply.send(self.asked());
                return Flow::Continue;
            }
            other => return self.handle_live_control(other, to_pod),
        };
        charge.set(bytes.len());
        if !bytes.is_empty() {
            self.follow_output();
            if let Some(unconfirmed) = unconfirmed {
                if confirmation.is_some() {
                    // The confirmed paste cannot be replayed. Do not replay around it.
                    unconfirmed.drop_all();
                } else {
                    unconfirmed.keep(&bytes, &self.budget);
                }
            }
            to_pod.write(bytes, charge);
        }
        if let Some(confirmation) = confirmation {
            let _ = confirmation.sent.send(());
        }
        Flow::Continue
    }

    fn handle_live_control(
        &mut self,
        input: Result<Input, async_channel::RecvError>,
        to_pod: &ToPod,
    ) -> Flow {
        match input {
            Ok(Input::Resize(size)) => {
                // The TTY gets the size the screen really has.
                let size = size.normalized();
                if size != self.model.size() {
                    to_pod.size.send_replace(size);
                }
                self.handle_offline(Ok(Input::Resize(size)), None)
            }
            other => self.handle_offline(other, None),
        }
    }

    /// Sends the terminal's `reply` to a query (a cursor position report) to the program. A
    /// reply may go a little past the input budget; past that, the program is not reading its
    /// input and the reply is dropped.
    fn reply(&self, reply: Vec<u8>, to_pod: &ToPod) {
        if reply.is_empty() {
            return;
        }
        match budget::reserve_reply(&self.budget, reply.len()) {
            Some(charge) => to_pod.write(reply, charge),
            None => tracing::debug!("terminal reply dropped: the command is not reading input"),
        }
    }

    /// Typing scrolls the view back to the bottom, as in any terminal.
    fn follow_output(&mut self) {
        if self.model.display_offset() != 0 {
            self.model.scroll_to_bottom();
            self.publish();
        }
    }

    /// Forgets the screen, keeping its size.
    fn reset_screen(&mut self) {
        self.model = TerminalModel::new(self.model.size());
        self.publish();
    }

    /// Streams one started command (running `executable`) until it ends or the session is
    /// closed. `pending` holds keystrokes typed before it started, which are sent first. When
    /// another shell would be tried if this one turns out not to exist (`fallback`), `pending`
    /// keeps them (with what is typed next) until the output shows the command started (it
    /// cannot be a runtime's launch error any more), as long as the input budget has room for
    /// the copy; otherwise it is emptied at once. When `watch` finds the context changed, the
    /// session ends at once: returning drops the connection, as closing the session does.
    async fn drive(
        &mut self,
        process: Process,
        executable: &str,
        pending: &mut Replay,
        fallback: bool,
        input_not_replayed: bool,
        watch: &mut ContextWatch,
    ) -> Outcome {
        let Process {
            stdin,
            mut stdout,
            resize,
            status,
            mut finish,
        } = process;
        let (stdin_tx, stdin_rx) = mpsc::unbounded_channel();
        // The API server starts the TTY at a default size; the resizer sets ours right away.
        let (size_tx, mut size_rx) = watch::channel(self.model.size());
        size_rx.mark_changed();
        let to_pod = ToPod {
            stdin: stdin_tx,
            size: size_tx,
        };
        let writer = AbortOnDrop(tokio::spawn(write_remote(stdin, stdin_rx)));
        let resizer = resize.map(|tx| AbortOnDrop(tokio::spawn(resize_remote(tx, size_rx))));
        let attempt_only = !pending.confirmations.is_empty();
        if fallback && !attempt_only {
            if !pending.is_empty() {
                match budget::reserve(&self.budget, pending.bytes.len()) {
                    Ok(charge) => to_pod.write(pending.bytes.clone(), charge),
                    // No room for a copy: send what was typed, and keep nothing for the next.
                    Err(_) => {
                        pending.write_to(&to_pod);
                        pending.drop_all();
                    }
                }
            }
        } else {
            pending.write_to(&to_pod);
            if fallback {
                pending.drop_all();
            }
        }
        let mut pending = fallback.then_some(pending);
        let mut buf = vec![0; IO_BUFFER];
        let mut saw_output = false;
        // The command has shown it started: its output cannot be a launch error any more.
        let mut started = false;
        // The first output, for runtimes that print a missing executable on the TTY.
        let mut early = Vec::new();
        // How the connection ended, once it has, and until when the output left in the pipe
        // is still read. kube's message loop can stop on an error without ending the output
        // stream, so the stream alone cannot tell that the connection is gone.
        let mut connection: Option<(Result<(), String>, Instant)> = None;
        loop {
            let deadline = self.deadline();
            let sync = self.model.sync_deadline().map(Instant::from_std);
            let drained = connection.as_ref().map(|(_, until)| *until);
            tokio::select! {
                read = stdout.read(&mut buf) => match read {
                    // End of output; a read error ends it too, and `finish` says why.
                    Ok(0) | Err(_) => break,
                    Ok(n) => {
                        saw_output = true;
                        if early.len() <= EARLY_OUTPUT {
                            early.extend_from_slice(&buf[..n]);
                        }
                        if !started && !could_be_launch_error(&early) {
                            started = true;
                            // An attached connection can still report a missing executable.
                            self.input_not_replayed |= input_not_replayed;
                            // No next shell: what was kept for it is given back.
                            if let Some(pending) = pending.take() {
                                pending.clear();
                            }
                        }
                        let reply = self.model.advance(&buf[..n]);
                        self.reply(reply, &to_pod);
                        self.screen_changed();
                    }
                },
                input = self.recv() => {
                    if self.handle_live(input, &to_pod, pending.as_deref_mut()) == Flow::Close {
                        return Outcome::Done(ExecState::Closed);
                    }
                }
                result = &mut finish, if connection.is_none() => {
                    connection = Some((result, Instant::now() + DRAIN_WAIT));
                }
                // Never on another server than the one the session opened on.
                reason = watch.changed(), if connection.is_none() => {
                    self.model.end_sync();
                    return Outcome::Done(ExecState::Failed(context_changed(reason)));
                }
                // The connection is gone and the output stream never ended.
                () = tokio::time::sleep_until(drained.unwrap_or_else(Instant::now)),
                    if drained.is_some() => break,
                () = tokio::time::sleep_until(deadline.unwrap_or_else(Instant::now)),
                    if deadline.is_some() => self.publish(),
                // A synchronized update the program never ended (it was interrupted, say).
                () = tokio::time::sleep_until(sync.unwrap_or_else(Instant::now)),
                    if sync.is_some() => {
                    let reply = self.model.end_sync();
                    self.reply(reply, &to_pod);
                    self.screen_changed();
                }
            }
        }
        drop(to_pod);
        drop(writer);
        drop(resizer);
        // Output held back for a synchronized update belongs on the final screen.
        self.model.end_sync();
        self.publish();
        let ending = async {
            let status = tokio::time::timeout(STATUS_WAIT, status)
                .await
                .ok()
                .flatten();
            let result = match (&status, connection) {
                (Some(_), _) => Ok(()),
                (None, Some((result, _))) => result,
                (None, None) => tokio::time::timeout(STATUS_WAIT, finish)
                    .await
                    .unwrap_or(Ok(())),
            };
            (status, result)
        };
        tokio::pin!(ending);
        let (status, result) = loop {
            tokio::select! {
                ended = &mut ending => break ended,
                input = self.next_input() => {
                    if self.handle_offline(input, pending.as_deref_mut()) == Flow::Close {
                        return Outcome::Done(ExecState::Closed);
                    }
                }
            }
        };
        let early = (early.len() <= EARLY_OUTPUT).then_some(early.as_slice());
        let ended = outcome(status.as_ref(), result, executable, saw_output, early);
        // An exit code shows the command ran, even if it printed nothing. A runtime can report
        // 126 or 127 for a command it could not start, so those need output that shows it did.
        if let Outcome::Done(ExecState::Exited { code: Some(code) }) = ended
            && (started || !matches!(code, 126 | 127))
        {
            self.input_not_replayed |= input_not_replayed;
        }
        ended
    }

    /// After the command is gone: keeps the screen scrollable and selectable until the front end
    /// closes the session.
    async fn linger(&mut self) {
        loop {
            let input = self.next_input().await;
            if self.handle_offline(input, None) == Flow::Close {
                if !self.state.is_finished() {
                    self.set_state(ExecState::Closed);
                }
                return;
            }
        }
    }
}

impl Drop for Session {
    /// Closes the input queue and empties it without sending anything: the handle keeps its
    /// sender, so what waits there would otherwise stay, holding its bytes of the budget and
    /// leaving a bracketed paste unanswered (dropping its reply resolves it as discarded).
    fn drop(&mut self) {
        self.inputs.close();
        while self.inputs.try_recv().is_ok() {}
    }
}

fn context_changed(reason: String) -> ExecFailure {
    ExecFailure::new(ExecFailureKind::ContextChanged, reason)
}

/// A spawned task that is aborted when this is dropped, so the work stops with whoever waits
/// for it.
pub(crate) struct AbortOnDrop<T>(pub tokio::task::JoinHandle<T>);

impl<T> Drop for AbortOnDrop<T> {
    fn drop(&mut self) {
        self.0.abort();
    }
}

/// Writes input to the pod's stdin, giving each chunk's bytes back to the budget once kube's
/// pipe has taken them. Aborting it, or its ending, drops the chunks still queued, which gives
/// theirs back too.
async fn write_remote(
    mut stdin: Pin<Box<dyn AsyncWrite + Send>>,
    mut rx: mpsc::UnboundedReceiver<Chunk>,
) {
    while let Some(Chunk { bytes, charge }) = rx.recv().await {
        if stdin.write_all(&bytes).await.is_err() || stdin.flush().await.is_err() {
            return;
        }
        drop(charge);
    }
    let _ = stdin.shutdown().await;
}

/// Tells the pod's TTY the newest size, first the one it starts with. Sizes set while one is
/// being sent replace each other, so only the newest follows.
async fn resize_remote(
    mut tx: futures::channel::mpsc::Sender<kube::api::TerminalSize>,
    mut sizes: watch::Receiver<TerminalSize>,
) {
    while sizes.changed().await.is_ok() {
        let size = *sizes.borrow_and_update();
        let size = kube::api::TerminalSize {
            width: size.cols,
            height: size.rows,
        };
        if tx.send(size).await.is_err() {
            return;
        }
    }
}

/// How a command that started `executable` ended, from the exec status (if the server sent
/// one), the connection's result, whether the command printed anything, and all it printed if
/// that was little (`early`).
fn outcome(
    status: Option<&Status>,
    connection: Result<(), String>,
    executable: &str,
    saw_output: bool,
    early: Option<&[u8]>,
) -> Outcome {
    let Some(status) = status else {
        return Outcome::Done(match connection {
            Ok(()) => ExecState::Exited { code: None },
            Err(e) => ExecState::Failed(ExecFailure::new(
                ExecFailureKind::Connection,
                format!("the exec connection broke: {e}"),
            )),
        });
    };
    if status.status.as_deref() == Some("Success") {
        return Outcome::Done(ExecState::Exited { code: Some(0) });
    }
    if status.reason.as_deref() == Some("NonZeroExitCode") {
        let code = exit_code(status);
        // Docker prints "OCI runtime exec failed: ... executable file not found" on the TTY
        // and exits with 126 or 127 instead of reporting it on the status channel. A command
        // that ran and printed "No such file or directory" itself keeps its exit code.
        if matches!(code, Some(126 | 127))
            && let Some(early) = early
            && could_be_launch_error(early)
        {
            let printed = String::from_utf8_lossy(early);
            if is_missing_command(&printed, executable) {
                return Outcome::MissingCommand(printed.trim().to_owned());
            }
        }
        return Outcome::Done(ExecState::Exited { code });
    }
    let message = status_message(status);
    if !saw_output && is_missing_command(&message, executable) {
        Outcome::MissingCommand(message)
    } else {
        Outcome::Done(ExecState::Failed(ExecFailure::new(
            ExecFailureKind::Server,
            message,
        )))
    }
}

/// The exit code in a `NonZeroExitCode` status (a cause with reason `ExitCode`).
fn exit_code(status: &Status) -> Option<i32> {
    status
        .details
        .as_ref()?
        .causes
        .as_ref()?
        .iter()
        .find(|c| c.reason.as_deref() == Some("ExitCode"))?
        .message
        .as_deref()?
        .parse()
        .ok()
}

/// `"<reason>: <message>"`, as [`ClusterError::kube`] formats API errors.
fn status_message(status: &Status) -> String {
    let reason = status.reason.as_deref().filter(|r| !r.is_empty());
    let message = status.message.as_deref().filter(|m| !m.is_empty());
    match (reason, message) {
        (Some(r), Some(m)) => format!("{r}: {m}"),
        (Some(r), None) => r.to_owned(),
        (None, Some(m)) => m.to_owned(),
        (None, None) => format!(
            "the command failed (HTTP {})",
            status
                .code
                .map_or_else(|| "?".to_owned(), |c| c.to_string())
        ),
    }
}

/// Whether an exec error says `executable` does not exist in the container: it says so in
/// the container runtime's words (runc and crun through containerd or CRI-O, and Docker) and
/// names that executable, as `exec: "bash": executable file not found in $PATH` or
/// `stat /bin/sh: no such file or directory`.
fn is_missing_command(message: &str, executable: &str) -> bool {
    let lower = message.to_ascii_lowercase();
    let missing = lower.contains("executable file not found")
        || lower.contains("no such file or directory")
        || lower.contains("not found in $path");
    let named = !executable.is_empty()
        && [
            format!("\"{executable}\""),
            format!("`{executable}`"),
            format!("stat {executable}:"),
        ]
        .iter()
        .any(|form| message.contains(form.as_str()));
    missing && named
}

/// How Docker's launch errors begin when it prints them on the TTY.
const LAUNCH_ERROR_PREFIX: &[u8] = b"OCI runtime exec failed";

/// Whether `early`, everything the command printed so far, is (or could still turn into) a
/// launch error printed on the TTY.
fn could_be_launch_error(early: &[u8]) -> bool {
    let start = early
        .iter()
        .position(|b| !b.is_ascii_whitespace())
        .unwrap_or(early.len());
    let text = &early[start..];
    if text.len() < LAUNCH_ERROR_PREFIX.len() {
        LAUNCH_ERROR_PREFIX.starts_with(text)
    } else {
        text.starts_with(LAUNCH_ERROR_PREFIX)
    }
}

#[cfg(test)]
mod tests {
    use std::collections::VecDeque;
    use std::sync::Mutex;

    use k8s_openapi::apimachinery::pkg::apis::meta::v1::{StatusCause, StatusDetails};
    use tokio::io::DuplexStream;

    use super::*;

    /// The pod's side of a fake process.
    struct Remote {
        /// What the session writes to the command's stdin.
        stdin: DuplexStream,
        /// Where the command's output is written.
        stdout: Option<Box<dyn AsyncWrite + Send + Unpin>>,
        resizes: futures::channel::mpsc::Receiver<kube::api::TerminalSize>,
        status: Option<oneshot::Sender<Status>>,
        /// Ends the connection with a result; dropping it ends it cleanly.
        finish: Option<oneshot::Sender<Result<(), String>>>,
    }

    impl Remote {
        async fn print(&mut self, bytes: &[u8]) {
            self.stdout
                .as_mut()
                .unwrap()
                .write_all(bytes)
                .await
                .unwrap();
        }

        /// Ends the command with `status`, as the API server does.
        fn exit(&mut self, status: Status) {
            let _ = self.status.take().unwrap().send(status);
            self.stdout = None;
            self.finish = None;
        }

        /// Breaks the connection as kube 5.1's message loop does when the WebSocket fails: it
        /// returns the error without sending a status or ending the output stream.
        fn break_connection(&mut self, error: &str) {
            self.status = None;
            self.stdout = None;
            let _ = self.finish.take().unwrap().send(Err(error.to_owned()));
        }

        async fn read_stdin(&mut self, len: usize) -> Vec<u8> {
            let mut buf = vec![0; len];
            tokio::time::timeout(Duration::from_secs(5), self.stdin.read_exact(&mut buf))
                .await
                .expect("stdin in time")
                .unwrap();
            buf
        }

        async fn next_resize(&mut self) -> (u16, u16) {
            use futures::StreamExt;
            let size = tokio::time::timeout(Duration::from_secs(5), self.resizes.next())
                .await
                .expect("a resize in time")
                .expect("resize channel open");
            (size.width, size.height)
        }
    }

    /// A fake process whose output stream ends when the remote drops it, as a duplex does.
    fn process() -> (Process, Remote) {
        let (remote_stdout, stdout) = tokio::io::duplex(IO_BUFFER);
        process_with(Box::pin(stdout), Box::new(remote_stdout))
    }

    /// A fake process with an output pipe that does not end by itself: a simplex, whose reader
    /// never reaches the end when the writer is dropped without being shut down. kube up to 5.2
    /// left its pipe so when the connection broke.
    fn kube_like_process() -> (Process, Remote) {
        let (stdout, remote_stdout) =
            tokio::io::split(tokio::io::SimplexStream::new_unsplit(IO_BUFFER));
        process_with(Box::pin(stdout), Box::new(remote_stdout))
    }

    fn process_with(
        stdout: Pin<Box<dyn AsyncRead + Send>>,
        remote_stdout: Box<dyn AsyncWrite + Send + Unpin>,
    ) -> (Process, Remote) {
        let (stdin, remote_stdin) = tokio::io::duplex(IO_BUFFER);
        let (resize_tx, resizes) = futures::channel::mpsc::channel(10);
        let (status_tx, status_rx) = oneshot::channel();
        let (finish_tx, finish_rx) = oneshot::channel();
        let process = Process {
            stdin: Box::pin(stdin),
            stdout,
            resize: Some(resize_tx),
            status: status_rx.map(Result::ok).boxed(),
            finish: finish_rx.map(|r| r.unwrap_or(Ok(()))).boxed(),
        };
        let remote = Remote {
            stdin: remote_stdin,
            stdout: Some(remote_stdout),
            resizes,
            status: Some(status_tx),
            finish: Some(finish_tx),
        };
        (process, remote)
    }

    #[derive(Clone, Default)]
    struct FakeLauncher {
        results: Arc<Mutex<VecDeque<Result<Process, LaunchError>>>>,
        launched: Arc<Mutex<Vec<Vec<String>>>>,
        /// The uid the pod has now, and how many times it was read.
        pod: Arc<Mutex<(String, usize)>>,
        /// How long the answers of the next reads are on the way; then none is.
        read_delays: Arc<Mutex<VecDeque<Duration>>>,
        clock: FakeClock,
    }

    /// The runtime's clock and how long the computer slept, which that one does not count.
    #[derive(Clone, Default)]
    struct FakeClock {
        started: Arc<std::sync::OnceLock<Instant>>,
        slept: Arc<Mutex<Duration>>,
        broken: bool,
    }

    impl FakeClock {
        fn sleep(&self, time: Duration) {
            *self.slept.lock().unwrap() += time;
        }
    }

    impl FakeLauncher {
        fn push(&self, result: Result<Process, LaunchError>) {
            self.results.lock().unwrap().push_back(result);
        }

        fn launched(&self) -> Vec<Vec<String>> {
            self.launched.lock().unwrap().clone()
        }
    }

    impl Launcher for FakeLauncher {
        fn confirm(&self, uid: &str) -> BoxFuture<'static, Result<(), ExecFailure>> {
            let mut pod = self.pod.lock().unwrap();
            pod.1 += 1;
            let same = pod.0 == uid;
            let delay = self.read_delays.lock().unwrap().pop_front();
            async move {
                tokio::time::sleep(delay.unwrap_or_default()).await;
                let replaced = || ExecFailure::new(ExecFailureKind::NotStartedReplaced, "other");
                same.then_some(()).ok_or_else(replaced)
            }
            .boxed()
        }

        fn now(&self) -> Option<Duration> {
            let awake = self.clock.started.get_or_init(Instant::now).elapsed();
            (!self.clock.broken).then(|| awake + *self.clock.slept.lock().unwrap())
        }

        fn launch(&self, command: Vec<String>) -> BoxFuture<'static, Result<Process, LaunchError>> {
            self.launched.lock().unwrap().push(command);
            let result = self
                .results
                .lock()
                .unwrap()
                .pop_front()
                .expect("a scripted launch");
            async move { result }.boxed()
        }
    }

    fn open(launcher: &FakeLauncher, request: ExecRequest) -> ExecSession {
        let never: ContextCheck = Arc::new(|| async { None }.boxed());
        open_watched(launcher, request, never)
    }

    /// How often [`open_watched`] sessions check their context.
    const CHECK_EVERY: Duration = Duration::from_millis(20);

    fn open_watched(
        launcher: &(impl Launcher + Clone),
        request: ExecRequest,
        check: ContextCheck,
    ) -> ExecSession {
        let (session, channels) = ExecSession::new(request.clone());
        let allowed: LaunchCheck = Arc::new(|| async { Ok(()) }.boxed());
        let watch = ContextWatch::new(check, allowed, CHECK_EVERY);
        tokio::spawn(run(launcher.clone(), request, channels, watch));
        session
    }

    /// A context the test re-points or removes, as kubeconfig reloads record it in the cluster
    /// manager, and how many checks a session pinned to it (at `https://staging`) made, as
    /// [`ContextCheck`] does through the manager.
    #[derive(Clone)]
    struct FakeContext {
        history: Arc<Mutex<crate::recheck::ContextHistory>>,
        pin: crate::recheck::ContextPin,
        checks: Arc<std::sync::atomic::AtomicUsize>,
    }

    impl FakeContext {
        fn new() -> Self {
            let mut history = crate::recheck::ContextHistory::default();
            history.record(&Self::load(Some("https://staging")));
            let pin = history.pin("main", Some("https://staging"));
            Self {
                history: Arc::new(Mutex::new(history)),
                pin,
                checks: Arc::default(),
            }
        }

        /// A complete load of one file where `main` points to `server`, or is gone (`None`).
        fn load(server: Option<&str>) -> crate::kubeconfig::LoadedKubeconfig {
            let file = std::path::PathBuf::from("kubeconfig");
            let contexts = server
                .map(|server| crate::kubeconfig::ContextInfo {
                    name: "main".to_owned(),
                    cluster: None,
                    user: None,
                    namespace: None,
                    server: Some(server.to_owned()),
                    proxy_url: None,
                    proxy_source: None,
                    source: file.clone(),
                })
                .into_iter()
                .collect();
            crate::kubeconfig::LoadedKubeconfig {
                merged: Default::default(),
                contexts,
                paths: vec![file],
                errors: Vec::new(),
                defines: Vec::new(),
                shadowed: Vec::new(),
                cluster_sources: Default::default(),
                user_sources: Default::default(),
                blank: Vec::new(),
                folders: Vec::new(),
                skipped: Vec::new(),
                proxy_generation: 0,
            }
        }

        /// A kubeconfig reload where `main` points to `server`, or is gone (`None`).
        fn point_to(&self, server: Option<&'static str>) {
            self.history.lock().unwrap().record(&Self::load(server));
        }

        fn check(&self) -> ContextCheck {
            let context = self.clone();
            Arc::new(move || {
                context
                    .checks
                    .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                let reason = context.history.lock().unwrap().check(
                    crate::recheck::Pinned::Shell,
                    "main",
                    &context.pin,
                );
                async move { reason }.boxed()
            })
        }

        async fn checked(&self, times: usize) {
            tokio::time::timeout(Duration::from_secs(5), async {
                while self.checks.load(std::sync::atomic::Ordering::SeqCst) < times {
                    tokio::time::sleep(CHECK_EVERY).await;
                }
            })
            .await
            .expect("the session checks its context");
        }
    }

    /// Waits until the connection is dropped: kube's task, and with it the WebSocket, is gone.
    async fn connection_closed(remote: &mut Remote) {
        tokio::time::timeout(
            Duration::from_secs(5),
            remote.finish.as_mut().expect("still connected").closed(),
        )
        .await
        .expect("the connection was closed");
    }

    // covers UP-41: a kubeconfig URL can carry credentials, so a request's debug output shows
    // only what may be shown of it, however it is formatted.
    #[test]
    fn a_requests_debug_output_hides_credentials_in_the_server() {
        let url = "https://user:hunter2@example.invalid:6443/base?token=abc123#part";
        let request = ExecRequest::shell("dev", "demo", "web").at(Some(url.to_owned()));
        for text in [format!("{request:?}"), format!("{request:#?}")] {
            for secret in ["user", "hunter2", "abc123", "part"] {
                assert!(
                    !text.contains(secret),
                    "a credential part of the URL shows in the request's debug output"
                );
            }
            assert!(text.contains("https://example.invalid:6443/base"), "{text}");
            assert!(text.contains("dev") && text.contains("web"), "{text}");
        }
        // Unset, and set to a context with no server, stay apart.
        let unset = format!("{:?}", ExecRequest::shell("dev", "demo", "web"));
        assert!(unset.contains("server: None"), "{unset}");
        let none = format!("{:?}", ExecRequest::shell("dev", "demo", "web").at(None));
        assert!(none.contains("server: Some(None)"), "{none}");
    }

    fn request() -> ExecRequest {
        ExecRequest::shell("kind", "ns", "pod").size(TerminalSize::new(40, 5))
    }

    async fn wait_for(
        session: &mut ExecSession,
        what: &str,
        pred: impl Fn(&ExecSnapshot) -> bool,
    ) -> Arc<ExecSnapshot> {
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                let snap = session.latest();
                if pred(&snap) {
                    return snap;
                }
                assert!(session.changed().await, "session ended waiting for {what}");
            }
        })
        .await
        .unwrap_or_else(|_| panic!("timed out waiting for {what}: {:?}", session.peek().state))
    }

    fn status(status: &str, reason: &str, message: &str) -> Status {
        Status {
            status: Some(status.to_owned()),
            reason: Some(reason.to_owned()),
            message: Some(message.to_owned()),
            ..Default::default()
        }
    }

    fn exit_status(code: &str) -> Status {
        Status {
            details: Some(StatusDetails {
                causes: Some(vec![StatusCause {
                    reason: Some("ExitCode".to_owned()),
                    message: Some(code.to_owned()),
                    ..Default::default()
                }]),
                ..Default::default()
            }),
            ..status(
                "Failure",
                "NonZeroExitCode",
                "command terminated with non-zero exit code",
            )
        }
    }

    /// An error status from the API server, as `Api::exec` returns when the upgrade fails.
    fn api_error(message: &str) -> kube::Error {
        kube::Error::Api(Box::new(kube::core::Status {
            code: 500,
            reason: "InternalError".into(),
            message: message.into(),
            ..Default::default()
        }))
    }

    const NOT_FOUND: &str = "Internal error occurred: error executing command in container: \
        failed to exec in container: OCI runtime exec failed: exec failed: unable to start \
        container process: exec: \"bash\": executable file not found in $PATH";

    // covers UP-41
    #[tokio::test]
    async fn output_reaches_the_screen_and_input_reaches_the_command() {
        let launcher = FakeLauncher::default();
        let (proc_, mut remote) = process();
        launcher.push(Ok(proc_));
        let mut session = open(&launcher, request());
        wait_for(&mut session, "running", |s| {
            s.state
                == ExecState::Running {
                    command: vec!["bash".into()],
                }
        })
        .await;
        assert_eq!(remote.next_resize().await, (40, 5), "the size is set first");
        remote.print(b"root@pod:/# ").await;
        let snap = wait_for(&mut session, "the prompt", |s| {
            s.terminal.row_text(0) == "root@pod:/#"
        })
        .await;
        assert_eq!(snap.terminal.cursor.unwrap().col, 12);
        session.write(b"ls\r".to_vec()).unwrap();
        assert_eq!(remote.read_stdin(3).await, b"ls\r");
        session.paste("a\nb").unwrap();
        assert_eq!(remote.read_stdin(3).await, b"a\rb");
        // A paste that waits for bracketed paste mode is refused while it is off, and sent
        // bracketed once the program turns it on.
        assert!(matches!(
            session.paste_if_bracketed("c\nd").unwrap().await,
            BracketedPaste::Unbracketed(_)
        ));
        remote.print(b"\x1b[?2004h").await;
        wait_for(&mut session, "bracketed paste", |s| {
            s.terminal
                .mode
                .contains(crate::terminal::TermMode::BRACKETED_PASTE)
        })
        .await;
        assert_eq!(
            session.paste_if_bracketed("c\nd").unwrap().await,
            BracketedPaste::Pasted
        );
        assert_eq!(remote.read_stdin(9).await, b"\x1b[200~c\nd");
        assert_eq!(launcher.launched(), vec![vec!["bash".to_owned()]]);
    }

    // covers UP-41
    #[tokio::test]
    async fn terminal_queries_are_answered_to_the_command() {
        let launcher = FakeLauncher::default();
        let (proc_, mut remote) = process();
        launcher.push(Ok(proc_));
        let _session = open(&launcher, request());
        remote.next_resize().await;
        remote.print(b"ab\x1b[6n").await;
        assert_eq!(remote.read_stdin(6).await, b"\x1b[1;3R");
    }

    // covers UP-41
    #[tokio::test]
    async fn resizes_reach_the_tty_and_the_screen() {
        let launcher = FakeLauncher::default();
        let (proc_, mut remote) = process();
        launcher.push(Ok(proc_));
        let mut session = open(&launcher, request());
        assert_eq!(remote.next_resize().await, (40, 5));
        session.resize(TerminalSize::new(100, 30));
        assert_eq!(remote.next_resize().await, (100, 30));
        wait_for(&mut session, "the new size", |s| {
            s.terminal.size == TerminalSize::new(100, 30)
        })
        .await;
    }

    // covers UP-41
    #[tokio::test(start_paused = true)]
    async fn output_bursts_are_published_at_most_once_per_frame() {
        let launcher = FakeLauncher::default();
        let (proc_, mut remote) = process();
        launcher.push(Ok(proc_));
        let mut session = open(&launcher, request());
        remote.next_resize().await;
        // After a quiet spell, output is published at once (typing echoes without delay).
        tokio::time::sleep(FRAME * 2).await;
        session.latest();
        remote.print(b"a").await;
        tokio::time::sleep(Duration::from_millis(1)).await;
        assert!(session.rx.has_changed().unwrap());
        assert_eq!(session.latest().terminal.row_text(0), "a");
        // More output within the frame is held back, then published together.
        remote.print(b"b").await;
        tokio::time::sleep(Duration::from_millis(1)).await;
        remote.print(b"c").await;
        tokio::time::sleep(Duration::from_millis(1)).await;
        assert!(!session.rx.has_changed().unwrap(), "held back");
        tokio::time::sleep(FRAME).await;
        assert!(session.rx.has_changed().unwrap());
        assert_eq!(session.latest().terminal.row_text(0), "abc");
    }

    // covers UP-41
    #[tokio::test]
    async fn a_container_without_bash_falls_back_to_sh() {
        let launcher = FakeLauncher::default();
        let (bash, mut bash_remote) = process();
        let (sh, mut sh_remote) = process();
        launcher.push(Ok(bash));
        launcher.push(Ok(sh));
        let mut session = open(&launcher, request());
        // Typed while bash was being tried: it goes to the shell that starts.
        session.write(b"x".to_vec()).unwrap();
        bash_remote.next_resize().await;
        bash_remote.exit(status("Failure", "InternalError", NOT_FOUND));
        wait_for(&mut session, "sh", |s| {
            s.state
                == ExecState::Running {
                    command: vec!["/bin/sh".into()],
                }
        })
        .await;
        assert_eq!(sh_remote.next_resize().await, (40, 5));
        assert_eq!(sh_remote.read_stdin(1).await, b"x");
        assert_eq!(
            launcher.launched(),
            vec![vec!["bash".to_owned()], vec!["/bin/sh".to_owned()]]
        );
    }

    #[tokio::test]
    async fn a_paste_confirmed_after_fallback_is_discarded() {
        let launcher = FakeLauncher::default();
        let (bash, mut bash_remote) = process();
        let (sh, mut sh_remote) = process();
        launcher.push(Ok(bash));
        launcher.push(Ok(sh));
        let mut session = open(&launcher, request());
        bash_remote.next_resize().await;

        let text = "echo a\necho b\n";
        let BracketedPaste::Unbracketed(attempt) = session.paste_if_bracketed(text).unwrap().await
        else {
            panic!("bash should ask for confirmation");
        };
        bash_remote.exit(status("Failure", "InternalError", NOT_FOUND));
        wait_for(
            &mut session,
            "sh",
            |s| matches!(&s.state, ExecState::Running { command } if command == &["/bin/sh"]),
        )
        .await;

        assert_eq!(
            session.paste_confirmed(text, attempt).unwrap().await,
            ConfirmedPaste::Discarded
        );
        assert_eq!(session.queued_input(), 0);
        session.write(b"q".to_vec()).unwrap();
        assert_eq!(sh_remote.read_stdin(1).await, b"q");
    }

    #[tokio::test]
    async fn a_confirmed_paste_reaches_its_shell_but_is_never_replayed() {
        let launcher = FakeLauncher::default();
        let (bash, mut bash_remote) = process();
        let (sh, mut sh_remote) = process();
        launcher.push(Ok(bash));
        launcher.push(Ok(sh));
        let session = open(&launcher, request());
        bash_remote.next_resize().await;

        let BracketedPaste::Unbracketed(attempt) =
            session.paste_if_bracketed("a\nb").unwrap().await
        else {
            panic!("bash should ask for confirmation");
        };
        assert_eq!(
            session.paste_confirmed("a\nb", attempt).unwrap().await,
            ConfirmedPaste::Pasted
        );
        assert_eq!(bash_remote.read_stdin(3).await, b"a\rb");
        session.write(b"c".to_vec()).unwrap();
        assert_eq!(bash_remote.read_stdin(1).await, b"c");
        bash_remote.exit(status("Failure", "InternalError", NOT_FOUND));

        sh_remote.next_resize().await;
        session.write(b"q".to_vec()).unwrap();
        assert_eq!(sh_remote.read_stdin(1).await, b"q", "no partial replay");
    }

    // covers UP-41
    #[tokio::test]
    async fn a_missing_command_reported_at_connect_also_falls_back() {
        let launcher = FakeLauncher::default();
        let (sh, _sh_remote) = process();
        launcher.push(Err(LaunchError::kube(api_error(NOT_FOUND), "bash")));
        launcher.push(Ok(sh));
        let mut session = open(&launcher, request());
        wait_for(
            &mut session,
            "sh",
            |s| matches!(&s.state, ExecState::Running { command } if command == &["/bin/sh"]),
        )
        .await;
    }

    // covers UP-41: a command can hold a secret, so a request's debug output only counts it.
    #[test]
    fn a_requests_debug_output_hides_its_command() {
        let request = request().command(vec!["sh".into(), "-c".into(), "hunter2".into()]);
        let text = format!("{request:?}");
        assert!(!text.contains("hunter2"), "{text}");
        assert!(text.contains("command_args: Some(3)"), "{text}");
        let command = vec!["mysql".into(), "-phunter2".into()];
        let text = format!("{:?}", ExecState::Running { command });
        assert_eq!(text, "Running { command_args: 2 }");
    }

    // covers UP-41: a command must name a program; no command at all is the default shell. (That
    // nothing is launched for one is in `flint-e2e`'s `tests/core.rs`.)
    #[test]
    fn a_command_without_a_program_is_refused() {
        let on = SlotBinding {
            generation: 1,
            definition: 1,
        };
        for command in [vec![], vec![String::new(), "-i".to_owned()]] {
            let error = request()
                .in_pod("uid")
                .on_connection(on)
                .command(command)
                .check_command();
            assert!(error.unwrap_err().contains("names no program"));
        }
        assert!(request().check_command().is_ok());
        let unconnected = request().in_pod("uid").command(vec!["sh".into()]);
        assert!(unconnected.check_command().is_err(), "on no connection");
        let sh = || request().on_connection(on).command(vec!["sh".into()]);
        assert!(sh().in_pod("uid").check_command().is_ok());
        assert!(sh().check_command().is_err(), "for no exact pod");
        assert!(sh().in_pod("").check_command().is_err());
        assert!(request().in_pod("").check_command().is_err());
    }

    /// Runs a command for pod `uid-1` with a gate that calls `asked` with the number of each ask.
    fn open_bound(
        launcher: &FakeLauncher,
        asked: impl Fn(usize) -> BoxFuture<'static, Result<(), WriteRefusal>> + Send + Sync + 'static,
    ) -> ExecSession {
        let request = request().in_pod("uid-1").command(vec!["zsh".into()]);
        let (session, channels) = ExecSession::new(request.clone());
        let never: ContextCheck = Arc::new(|| async { None }.boxed());
        let asks = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let gate: LaunchCheck = Arc::new(move || asked(1 + asks.fetch_add(1, Ordering::SeqCst)));
        let watch = ContextWatch::new(never, gate, CHECK_EVERY);
        tokio::spawn(run(launcher.clone(), request, channels, watch));
        session
    }

    // covers UP-41: a pod replaced while the write gate is asked, before the pod is read or after,
    // gets no exec: an answer that took long makes the read too old, and the pod is read again.
    #[tokio::test(start_paused = true)]
    async fn a_pod_replaced_while_the_gate_answers_gets_no_exec() {
        for (slow, reads) in [(1, 1), (2, 2)] {
            let launcher = FakeLauncher::default();
            launcher.pod.lock().unwrap().0 = "uid-1".into();
            let pod = launcher.pod.clone();
            let mut session = open_bound(&launcher, move |ask| {
                let pod = pod.clone();
                async move {
                    if ask == slow {
                        tokio::time::sleep(POD_CHECK_WITHIN * 2).await;
                        pod.lock().unwrap().0 = "uid-2".into();
                    }
                    Ok(())
                }
                .boxed()
            });
            let snap = wait_for(&mut session, "the refusal", |s| s.state.is_finished()).await;
            assert!(
                matches!(&snap.state, ExecState::Failed(f)
                    if f.kind == ExecFailureKind::NotStartedReplaced),
                "{:?}",
                snap.state
            );
            assert_eq!(launcher.launched(), Vec::<Vec<String>>::new());
            assert_eq!(launcher.pod.lock().unwrap().1, reads);
        }
    }

    /// [`open_bound`] with a gate that is always open, and what its end looks like.
    async fn read_slowly(launcher: &FakeLauncher, delays: &[Duration]) -> ExecState {
        launcher.pod.lock().unwrap().0 = "uid-1".into();
        launcher.read_delays.lock().unwrap().extend(delays);
        let mut session = open_bound(launcher, |_| async { Ok(()) }.boxed());
        // The pod is replaced once the first read was answered, with that answer on the way.
        tokio::time::sleep(Duration::from_millis(1)).await;
        launcher.pod.lock().unwrap().0 = "uid-2".into();
        tokio::time::sleep(POD_CHECK_WITHIN * 3).await;
        let ended = |s: &ExecSnapshot| s.state != ExecState::Connecting;
        wait_for(&mut session, "the end", ended).await.state.clone()
    }

    // covers UP-41: the pod is dated from before it is read, so an answer long on the way says
    // nothing of the pod now: it is read again, and found replaced.
    #[tokio::test(start_paused = true)]
    async fn an_answer_long_on_the_way_is_not_believed() {
        let launcher = FakeLauncher::default();
        let late = POD_CHECK_WITHIN + Duration::from_millis(1);
        let state = read_slowly(&launcher, &[late]).await;
        assert!(
            matches!(&state, ExecState::Failed(f) if f.kind == ExecFailureKind::NotStartedReplaced),
            "{state:?}"
        );
        assert_eq!(launcher.launched(), Vec::<Vec<String>>::new());
        assert_eq!(launcher.pod.lock().unwrap().1, 2);

        // Never answered in time: given up, with nothing sent.
        let launcher = FakeLauncher::default();
        let state = read_slowly(&launcher, &[late; POD_CHECKS]).await;
        assert!(
            matches!(&state, ExecState::Failed(f)
                if f.kind == ExecFailureKind::NotStartedUnconfirmed),
            "{state:?}"
        );
        assert_eq!(launcher.launched(), Vec::<Vec<String>>::new());
        assert_eq!(launcher.pod.lock().unwrap().1, POD_CHECKS);
    }

    // covers UP-41: the computer sleeps for an hour, with the read's answer on the way or while the
    // write gate is asked, and the pod is replaced meanwhile. The runtime's clock stood still, yet
    // the old answer is not believed: the pod is read again, and found replaced.
    #[tokio::test(start_paused = true)]
    async fn an_answer_from_before_a_sleep_is_not_believed() {
        for slept_at_gate in [false, true] {
            let launcher = FakeLauncher::default();
            let (zsh, _remote) = process();
            launcher.push(Ok(zsh));
            launcher.pod.lock().unwrap().0 = "uid-1".into();
            let on_the_way = Duration::from_millis(100);
            launcher.read_delays.lock().unwrap().push_back(on_the_way);
            let sleeper = launcher.clone();
            let sleep = move || {
                sleeper.clock.sleep(Duration::from_secs(3600));
                sleeper.pod.lock().unwrap().0 = "uid-2".into();
            };
            let at_gate = sleep.clone();
            let mut session = open_bound(&launcher, move |ask| {
                if slept_at_gate && ask == 2 {
                    at_gate();
                }
                async { Ok(()) }.boxed()
            });
            if !slept_at_gate {
                tokio::time::sleep(on_the_way / 2).await;
                assert_eq!(launcher.pod.lock().unwrap().1, 1, "the read is on the way");
                sleep();
            }
            let ended = |s: &ExecSnapshot| s.state != ExecState::Connecting;
            let state = wait_for(&mut session, "the end", ended).await.state.clone();
            assert!(
                matches!(&state, ExecState::Failed(f)
                    if f.kind == ExecFailureKind::NotStartedReplaced),
                "slept at the gate: {slept_at_gate}, {state:?}"
            );
            assert_eq!(launcher.launched(), Vec::<Vec<String>>::new());
            assert_eq!(launcher.pod.lock().unwrap().1, 2);
        }
    }

    // covers UP-41: a sleep costs a repeat, not the command, when the pod is still the same.
    #[tokio::test(start_paused = true)]
    async fn the_same_pod_after_a_sleep_runs_the_command() {
        let launcher = FakeLauncher::default();
        let (zsh, _remote) = process();
        launcher.push(Ok(zsh));
        launcher.pod.lock().unwrap().0 = "uid-1".into();
        let clock = launcher.clock.clone();
        let mut session = open_bound(&launcher, move |ask| {
            if ask == 2 {
                clock.sleep(POD_CHECK_WITHIN + Duration::from_millis(1));
            }
            async { Ok(()) }.boxed()
        });
        let ended = |s: &ExecSnapshot| s.state != ExecState::Connecting;
        let state = wait_for(&mut session, "the end", ended).await.state.clone();
        assert!(matches!(&state, ExecState::Running { .. }), "{state:?}");
        assert_eq!(launcher.launched(), [vec!["zsh".to_owned()]]);
        assert_eq!(launcher.pod.lock().unwrap().1, 2);
    }

    // covers UP-41: with no clock to date a read by, nothing is sent.
    #[tokio::test(start_paused = true)]
    async fn a_read_that_cannot_be_dated_is_not_believed() {
        let mut launcher = FakeLauncher::default();
        launcher.clock.broken = true;
        let state = read_slowly(&launcher, &[]).await;
        assert!(
            matches!(&state, ExecState::Failed(f)
                if f.kind == ExecFailureKind::NotStartedUnconfirmed),
            "{state:?}"
        );
        assert_eq!(launcher.launched(), Vec::<Vec<String>>::new());
    }

    // A clock that went back says nothing of how old a read is.
    #[test]
    fn a_read_is_dated_by_both_times() {
        let at = |millis| Some(Duration::from_millis(millis));
        assert!(within_check(at(5_000), at(5_000)));
        assert!(within_check(at(5_000), at(7_000)));
        assert!(!within_check(at(5_000), at(7_001)));
        assert!(!within_check(at(5_000), at(4_999)));
        assert!(!within_check(None, at(5_000)));
        assert!(!within_check(at(5_000), None));
    }

    // covers UP-41: a slow but healthy cluster still runs the command.
    #[tokio::test(start_paused = true)]
    async fn a_slow_read_within_the_limit_runs_the_command() {
        let launcher = FakeLauncher::default();
        let (zsh, _remote) = process();
        launcher.push(Ok(zsh));
        let state = read_slowly(&launcher, &[Duration::from_millis(1500)]).await;
        assert!(matches!(&state, ExecState::Running { .. }), "{state:?}");
        assert_eq!(launcher.launched(), [vec!["zsh".to_owned()]]);
        assert_eq!(launcher.pod.lock().unwrap().1, 1);
    }

    // covers UP-41, UP-54: the gate is asked again after the pod is read, so one that closed
    // meanwhile refuses.
    #[tokio::test]
    async fn the_gate_is_asked_again_after_the_pod_is_read() {
        let launcher = FakeLauncher::default();
        launcher.pod.lock().unwrap().0 = "uid-1".into();
        let mut session = open_bound(&launcher, |ask| {
            let answer = if ask == 1 {
                Ok(())
            } else {
                Err(WriteRefusal::Stopped)
            };
            async move { answer }.boxed()
        });
        wait_for(&mut session, "the refusal", |s| s.state.is_finished()).await;
        assert_eq!(launcher.launched(), Vec::<Vec<String>>::new());
        assert_eq!(launcher.pod.lock().unwrap().1, 1);
    }

    // covers UP-41: only the same uid passes.
    #[test]
    fn only_the_same_uid_is_the_same_pod() {
        use ExecFailureKind as K;
        let pod = |uid: Option<&str>| {
            let mut pod = Pod::default();
            pod.metadata.uid = uid.map(str::to_owned);
            Ok(pod)
        };
        assert_eq!(same_pod("web", "a", pod(Some("a"))), Ok(()));
        for (read, kind) in [
            (pod(Some("b")), K::NotStartedReplaced),
            (pod(None), K::NotStartedUnconfirmed),
            (pod(Some("")), K::NotStartedUnconfirmed),
        ] {
            assert_eq!(same_pod("web", "a", read).unwrap_err().kind, kind);
        }
    }

    // covers UP-41
    #[tokio::test]
    async fn an_explicit_command_does_not_fall_back() {
        let launcher = FakeLauncher::default();
        let (zsh, mut remote) = process();
        launcher.push(Ok(zsh));
        let mut session = open(&launcher, request().command(vec!["zsh".into()]));
        remote.next_resize().await;
        remote.exit(status("Failure", "InternalError", NOT_FOUND));
        let snap = wait_for(&mut session, "failure", |s| s.state.is_finished()).await;
        let ExecState::Failed(message) = &snap.state else {
            panic!("{:?}", snap.state);
        };
        assert!(message.contains("executable file not found"), "{message}");
        assert_eq!(launcher.launched(), vec![vec!["zsh".to_owned()]]);
    }

    // covers UP-41
    #[tokio::test]
    async fn exit_codes_are_reported_and_the_screen_stays_readable() {
        let launcher = FakeLauncher::default();
        let (proc_, mut remote) = process();
        launcher.push(Ok(proc_));
        let mut session = open(&launcher, request());
        remote.next_resize().await;
        remote.print(b"bye").await;
        remote.exit(exit_status("3"));
        let snap = wait_for(&mut session, "exit", |s| s.state.is_finished()).await;
        assert_eq!(snap.state, ExecState::Exited { code: Some(3) });
        assert_eq!(snap.terminal.row_text(0), "bye");
        // Still selectable after the exit.
        session.start_selection(SelectionKind::Lines, 0, 0, Side::Left);
        assert_eq!(session.selection_text().await.as_deref(), Some("bye\n"));
        session.close();
        let snap = wait_for(&mut session, "unchanged", |_| true).await;
        assert_eq!(snap.state, ExecState::Exited { code: Some(3) });
    }

    // covers UP-41
    #[tokio::test]
    async fn closing_the_session_closes_the_command() {
        let launcher = FakeLauncher::default();
        let (proc_, mut remote) = process();
        launcher.push(Ok(proc_));
        let mut session = open(&launcher, request());
        remote.next_resize().await;
        session.close();
        wait_for(&mut session, "closed", |s| s.state == ExecState::Closed).await;
        // The writer is gone: stdin reaches end of file.
        let mut rest = Vec::new();
        tokio::time::timeout(Duration::from_secs(5), remote.stdin.read_to_end(&mut rest))
            .await
            .expect("stdin closed")
            .unwrap();
        assert!(rest.is_empty());
        assert!(!session.changed().await, "the session task ended");
    }

    // covers UP-06, UP-41: `aws eks update-kubeconfig --alias main` re-points `main` while a
    // shell on it runs. The shell ends with the reason and its connection is closed, so it
    // never goes on running on a server `main` no longer means.
    #[tokio::test]
    async fn a_re_pointed_context_ends_the_shell_and_closes_its_connection() {
        let launcher = FakeLauncher::default();
        let (proc_, mut remote) = process();
        launcher.push(Ok(proc_));
        let context = FakeContext::new();
        let mut session = open_watched(&launcher, request(), context.check());
        remote.next_resize().await;
        remote.print(b"staging$ ").await;
        wait_for(&mut session, "output", |s| {
            s.terminal.row_text(0) == "staging$"
        })
        .await;
        // Checks that find the context unchanged leave the shell running.
        context.checked(3).await;
        assert!(matches!(session.peek().state, ExecState::Running { .. }));

        context.point_to(Some("https://production"));
        let snap = wait_for(&mut session, "the end", |s| s.state.is_finished()).await;
        assert_eq!(
            snap.state,
            ExecState::Failed(ExecFailure::new(
                ExecFailureKind::ContextChanged,
                "\"main\" now points to a different API server; open the shell again to run \
                 one there"
            ))
        );
        connection_closed(&mut remote).await;
        let mut rest = Vec::new();
        tokio::time::timeout(Duration::from_secs(5), remote.stdin.read_to_end(&mut rest))
            .await
            .expect("stdin closed")
            .unwrap();
        // The screen stays readable, and keystrokes go nowhere.
        assert_eq!(snap.terminal.row_text(0), "staging$");
        session.write(b"rm -rf /tmp/x\r".to_vec()).unwrap();
        session.close();
        wait_for(&mut session, "closed", |s| s.state.is_finished()).await;
        assert!(!session.changed().await, "the session task ended");
        assert!(rest.is_empty());
    }

    // covers UP-06, UP-41
    #[tokio::test]
    async fn a_removed_context_ends_the_shell() {
        let launcher = FakeLauncher::default();
        let (proc_, mut remote) = process();
        launcher.push(Ok(proc_));
        let context = FakeContext::new();
        let mut session = open_watched(&launcher, request(), context.check());
        remote.next_resize().await;
        context.point_to(None);
        let snap = wait_for(&mut session, "the end", |s| s.state.is_finished()).await;
        assert_eq!(
            snap.state,
            ExecState::Failed(ExecFailure::new(
                ExecFailureKind::ContextChanged,
                "\"main\" is no longer in your kubeconfig files"
            ))
        );
        connection_closed(&mut remote).await;
    }

    // covers UP-06, UP-41: a connection still being opened when the context moves is dropped,
    // and no shell starts.
    #[tokio::test]
    async fn a_context_that_moves_while_connecting_stops_the_connect() {
        /// A launch that never finishes, and says when it is dropped.
        #[derive(Clone)]
        struct Hanging(Arc<Mutex<Option<oneshot::Sender<()>>>>);
        impl Launcher for Hanging {
            fn confirm(&self, _: &str) -> BoxFuture<'static, Result<(), ExecFailure>> {
                async { Ok(()) }.boxed()
            }

            fn launch(&self, _: Vec<String>) -> BoxFuture<'static, Result<Process, LaunchError>> {
                let dropped = self.0.lock().unwrap().take();
                async move {
                    let _dropped = dropped;
                    std::future::pending().await
                }
                .boxed()
            }
        }
        let (dropped, connect_dropped) = oneshot::channel();
        let launcher = Hanging(Arc::new(Mutex::new(Some(dropped))));
        let context = FakeContext::new();
        let mut session = open_watched(&launcher, request(), context.check());
        context.checked(2).await;
        assert_eq!(session.peek().state, ExecState::Connecting);
        context.point_to(Some("https://production"));
        let snap = wait_for(&mut session, "the end", |s| s.state.is_finished()).await;
        let ExecState::Failed(failure) = &snap.state else {
            panic!("{:?}", snap.state);
        };
        assert_eq!(failure.kind, ExecFailureKind::ContextChanged);
        tokio::time::timeout(Duration::from_secs(5), connect_dropped)
            .await
            .expect("the connect was dropped")
            .unwrap_err();
    }

    // covers UP-41
    #[tokio::test]
    async fn dropping_the_session_closes_the_command() {
        let launcher = FakeLauncher::default();
        let (proc_, mut remote) = process();
        launcher.push(Ok(proc_));
        let session = open(&launcher, request());
        remote.next_resize().await;
        drop(session);
        let mut rest = Vec::new();
        tokio::time::timeout(Duration::from_secs(5), remote.stdin.read_to_end(&mut rest))
            .await
            .expect("stdin closed")
            .unwrap();
    }

    // covers UP-41
    #[tokio::test]
    async fn a_broken_connection_fails_the_session_even_if_output_never_ends() {
        let launcher = FakeLauncher::default();
        let (proc_, mut remote) = kube_like_process();
        launcher.push(Ok(proc_));
        let mut session = open(&launcher, request());
        remote.next_resize().await;
        remote.print(b"partial").await;
        wait_for(&mut session, "output", |s| {
            s.terminal.row_text(0) == "partial"
        })
        .await;
        remote.print(b" line").await;
        remote.break_connection(
            "WebSocket protocol error: Connection reset without closing handshake",
        );
        let snap = wait_for(&mut session, "failure", |s| s.state.is_finished()).await;
        let ExecState::Failed(message) = &snap.state else {
            panic!("{:?}", snap.state);
        };
        assert!(
            message.starts_with("the exec connection broke: ") && message.contains("reset"),
            "{message}"
        );
        assert_eq!(message.kind, ExecFailureKind::Connection);
        // Output already in the pipe still reaches the screen.
        assert_eq!(snap.terminal.row_text(0), "partial line");
    }

    // covers UP-41
    #[tokio::test]
    async fn a_clean_close_with_kube_like_output_ends_the_session() {
        let launcher = FakeLauncher::default();
        let (proc_, mut remote) = kube_like_process();
        launcher.push(Ok(proc_));
        let mut session = open(&launcher, request());
        remote.next_resize().await;
        remote.print(b"bye").await;
        // The server closes the WebSocket without a status; the stream is not shut down.
        remote.status = None;
        remote.stdout = None;
        remote.finish = None;
        let snap = wait_for(&mut session, "exit", |s| s.state.is_finished()).await;
        assert_eq!(snap.state, ExecState::Exited { code: None });
        assert_eq!(snap.terminal.row_text(0), "bye");
    }

    // covers UP-41
    #[tokio::test]
    async fn scrolling_back_and_typing_returns_to_the_bottom() {
        let launcher = FakeLauncher::default();
        let (proc_, mut remote) = process();
        launcher.push(Ok(proc_));
        let mut session = open(&launcher, request());
        remote.next_resize().await;
        for i in 0..10 {
            remote.print(format!("l{i}\r\n").as_bytes()).await;
        }
        wait_for(&mut session, "output", |s| s.terminal.history_lines > 0).await;
        session.scroll(2);
        wait_for(&mut session, "scrolled", |s| s.terminal.display_offset == 2).await;
        session.write(b"q".to_vec()).unwrap();
        wait_for(&mut session, "bottom", |s| s.terminal.display_offset == 0).await;
    }

    // covers UP-41, UP-04
    #[tokio::test]
    async fn connect_errors_fail_the_session_without_secrets() {
        use std::os::unix::process::ExitStatusExt;
        let auth = kube::Error::Auth(kube::client::AuthError::AuthExecRun {
            cmd: "aws eks get-token AWS_SECRET_ACCESS_KEY=s3cr3t".to_owned(),
            out: Box::new(std::process::Output {
                status: std::process::ExitStatus::from_raw(1 << 8),
                stdout: b"token-abc".to_vec(),
                stderr: b"s3cr3t".to_vec(),
            }),
        });
        let launcher = FakeLauncher::default();
        launcher.push(Err(LaunchError::kube(auth, "bash")));
        let mut session = open(&launcher, request());
        let snap = wait_for(&mut session, "failure", |s| s.state.is_finished()).await;
        let ExecState::Failed(message) = &snap.state else {
            panic!("{:?}", snap.state);
        };
        assert!(message.starts_with("authentication failed"), "{message}");
        // A local error: Flint could not sign in, the pod never answered.
        assert_eq!(message.kind, ExecFailureKind::SignIn);
        assert!(!message.contains("s3cr3t") && !message.contains("token-abc"));
        assert_eq!(launcher.launched().len(), 1, "auth errors are not retried");
    }

    // covers UP-41
    #[tokio::test]
    async fn without_a_client_the_session_fails_at_once() {
        let (mut session, channels) = ExecSession::new(request());
        let refusal = WriteRefusal::NotConnected {
            cluster: "dev".into(),
        };
        tokio::spawn(start(Err(refusal.clone()), request(), channels));
        let snap = wait_for(&mut session, "failure", |s| s.state.is_finished()).await;
        assert_eq!(
            snap.state,
            ExecState::Failed(ExecFailure::new(
                ExecFailureKind::Unreachable,
                refusal.to_string()
            ))
        );
    }

    // covers UP-54: on a protected cluster the session fails at once, saying so, and nothing
    // reaches the cluster.
    #[tokio::test]
    async fn on_a_protected_cluster_the_session_is_refused() {
        let (mut session, channels) = ExecSession::new(request());
        let refusal = WriteRefusal::Protected {
            cluster: "dev".into(),
        };
        tokio::spawn(start(Err(refusal.clone()), request(), channels));
        let snap = wait_for(&mut session, "failure", |s| s.state.is_finished()).await;
        assert_eq!(
            snap.state,
            ExecState::Failed(ExecFailure::new(
                ExecFailureKind::Protected,
                refusal.to_string()
            ))
        );
    }

    // covers UP-41
    #[tokio::test]
    async fn a_missing_command_printed_on_the_tty_falls_back_on_a_clean_screen() {
        let launcher = FakeLauncher::default();
        let (bash, mut bash_remote) = process();
        let (sh, mut sh_remote) = process();
        launcher.push(Ok(bash));
        launcher.push(Ok(sh));
        let mut session = open(&launcher, request());
        bash_remote.next_resize().await;
        bash_remote
            .print(b"OCI runtime exec failed: exec: \"bash\": executable file not found in $PATH")
            .await;
        wait_for(&mut session, "the diagnostic", |s| {
            s.terminal.text().contains("OCI runtime")
        })
        .await;
        // Typed after the diagnostic appeared: still replayed to the shell that starts.
        session.write(b"y".to_vec()).unwrap();
        assert_eq!(bash_remote.read_stdin(1).await, b"y");
        bash_remote.exit(exit_status("126"));
        let snap = wait_for(
            &mut session,
            "sh",
            |s| matches!(&s.state, ExecState::Running { command } if command == &["/bin/sh"]),
        )
        .await;
        assert_eq!(snap.terminal.text().trim(), "", "the error is cleared");
        sh_remote.next_resize().await;
        assert_eq!(sh_remote.read_stdin(1).await, b"y");
    }

    // covers UP-41
    #[tokio::test]
    async fn a_command_that_ran_keeps_its_exit_code() {
        let launcher = FakeLauncher::default();
        let (proc_, mut remote) = process();
        launcher.push(Ok(proc_));
        let mut session = open(
            &launcher,
            request().command(vec!["bash".into(), "-c".into(), "/missing".into()]),
        );
        remote.next_resize().await;
        remote
            .print(b"bash: line 1: /missing: No such file or directory\r\n")
            .await;
        remote.exit(exit_status("127"));
        let snap = wait_for(&mut session, "exit", |s| s.state.is_finished()).await;
        assert_eq!(snap.state, ExecState::Exited { code: Some(127) });
    }

    // covers UP-41
    #[tokio::test(start_paused = true)]
    async fn the_last_change_of_a_burst_is_published_after_exit() {
        let launcher = FakeLauncher::default();
        let (proc_, mut remote) = process();
        launcher.push(Ok(proc_));
        let mut session = open(&launcher, request());
        remote.next_resize().await;
        for i in 0..10 {
            remote.print(format!("l{i}\r\n").as_bytes()).await;
        }
        remote.exit(exit_status("1"));
        wait_for(&mut session, "exit", |s| s.state.is_finished()).await;
        // Two scrolls within one frame: the second is held back, then published.
        session.scroll(1);
        session.scroll(1);
        tokio::time::sleep(FRAME * 3).await;
        assert_eq!(session.latest().terminal.display_offset, 2);
    }

    // covers UP-41
    #[tokio::test]
    async fn narrow_sizes_reach_the_tty_normalized() {
        let launcher = FakeLauncher::default();
        let (proc_, mut remote) = process();
        launcher.push(Ok(proc_));
        let session = open(&launcher, request());
        assert_eq!(remote.next_resize().await, (40, 5));
        session.resize(TerminalSize { cols: 1, rows: 5 });
        assert_eq!(remote.next_resize().await, (2, 5));
    }

    // covers UP-41
    #[tokio::test]
    async fn an_unfinished_synchronized_update_is_shown_after_its_timeout() {
        let launcher = FakeLauncher::default();
        let (proc_, mut remote) = process();
        launcher.push(Ok(proc_));
        let mut session = open(&launcher, request());
        remote.next_resize().await;
        // The program began an update and was interrupted before ending it.
        remote.print(b"\x1b[?2026hprompt$ ").await;
        wait_for(&mut session, "the held-back prompt", |s| {
            s.terminal.row_text(0) == "prompt$"
        })
        .await;
    }

    // covers UP-41
    #[tokio::test]
    async fn an_unfinished_synchronized_update_is_shown_at_exit() {
        let launcher = FakeLauncher::default();
        let (proc_, mut remote) = process();
        launcher.push(Ok(proc_));
        let mut session = open(&launcher, request());
        remote.next_resize().await;
        remote.print(b"\x1b[?2026hbye").await;
        remote.exit(status("Success", "", ""));
        let snap = wait_for(&mut session, "exit", |s| s.state.is_finished()).await;
        assert_eq!(snap.terminal.row_text(0), "bye");
    }

    /// Waits until the session holds `bytes` of input.
    async fn queued(session: &ExecSession, bytes: usize) {
        tokio::time::timeout(Duration::from_secs(5), async {
            while session.queued_input() != bytes {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .unwrap_or_else(|_| panic!("{} bytes queued, not {bytes}", session.queued_input()));
    }

    /// The largest paste a shell tab sends.
    const PASTE: usize = 256 * 1024;

    // covers UP-41 (#256): a pod that stops reading its stdin holds at most the input budget,
    // the rest is refused and said so, and a resize and closing still reach it at once.
    #[tokio::test]
    async fn a_pod_that_stops_reading_holds_at_most_the_budget() {
        let launcher = FakeLauncher::default();
        let (proc_, mut remote) = process();
        launcher.push(Ok(proc_));
        let mut session = open(&launcher, request());
        assert_eq!(remote.next_resize().await, (40, 5));
        wait_for(&mut session, "running", |s| {
            matches!(s.state, ExecState::Running { .. })
        })
        .await;
        // From here on the pod reads nothing: its stdin pipe fills, and the writer waits.
        let paste = "x".repeat(PASTE);
        let mut accepted = 0;
        for _ in 0..8 {
            match session.paste(paste.clone()) {
                Ok(()) => accepted += 1,
                Err(refused) => {
                    assert_eq!(refused.bytes, PASTE + PASTE_MARKERS);
                    assert!(refused.queued + refused.bytes > INPUT_BUDGET, "{refused:?}");
                }
            }
            assert!(session.queued_input() <= INPUT_BUDGET);
        }
        assert_eq!(accepted, 3);
        // Once the session has taken them in, they hold what they are (no paste markers).
        queued(&session, 3 * PASTE).await;
        // A keystroke that fits is taken; one more is refused.
        let room = INPUT_BUDGET - session.queued_input();
        session.write(vec![b'y'; room]).unwrap();
        assert_eq!(
            session.write(b"z".to_vec()),
            Err(InputRefused {
                bytes: 1,
                queued: INPUT_BUDGET
            })
        );

        // A resize does not wait behind the input.
        session.resize(TerminalSize::new(100, 30));
        let resized = tokio::time::timeout(Duration::from_secs(1), remote.next_resize()).await;
        assert_eq!(resized.expect("the resize reached the TTY"), (100, 30));
        // Nor does closing; and every byte held is given back.
        session.close();
        tokio::time::timeout(
            Duration::from_secs(1),
            wait_for(&mut session, "closed", |s| s.state == ExecState::Closed),
        )
        .await
        .expect("closed at once");
        queued(&session, 0).await;
    }

    // covers UP-41 (#256): input a pod never read is given back when the command exits, and
    // input sent afterwards is dropped without being held.
    #[tokio::test]
    async fn input_a_pod_never_read_is_given_back_when_it_exits() {
        let launcher = FakeLauncher::default();
        let (proc_, mut remote) = process();
        launcher.push(Ok(proc_));
        let mut session = open(&launcher, request());
        remote.next_resize().await;
        // More than the stdin pipe takes: the writer waits with a chunk in hand, more queued.
        for _ in 0..3 {
            session.paste("x".repeat(PASTE)).unwrap();
        }
        queued(&session, 3 * PASTE).await;
        remote.exit(exit_status("1"));
        wait_for(&mut session, "exit", |s| s.state.is_finished()).await;
        queued(&session, 0).await;
        session.paste("x".repeat(PASTE)).unwrap();
        queued(&session, 0).await;
    }

    /// Launches that wait until the test hands over each process.
    #[derive(Clone, Default)]
    struct GatedLauncher(Arc<Mutex<VecDeque<oneshot::Receiver<Process>>>>);

    impl GatedLauncher {
        fn gate(&self) -> oneshot::Sender<Process> {
            let (tx, rx) = oneshot::channel();
            self.0.lock().unwrap().push_back(rx);
            tx
        }
    }

    impl Launcher for GatedLauncher {
        fn confirm(&self, _: &str) -> BoxFuture<'static, Result<(), ExecFailure>> {
            async { Ok(()) }.boxed()
        }

        fn launch(&self, _: Vec<String>) -> BoxFuture<'static, Result<Process, LaunchError>> {
            let rx = self.0.lock().unwrap().pop_front().expect("a gated launch");
            async move {
                rx.await
                    .map_err(|_| LaunchError::new("no process".to_owned()))
            }
            .boxed()
        }
    }

    use std::sync::atomic::{AtomicBool, Ordering};

    /// Launches that wait for the result the test hands over, and record what they ran.
    #[derive(Clone, Default)]
    #[allow(clippy::type_complexity, reason = "a test's queue of scripted results")]
    struct ScriptedLauncher {
        results: Arc<Mutex<VecDeque<oneshot::Receiver<Result<Process, LaunchError>>>>>,
        launched: Arc<Mutex<Vec<Vec<String>>>>,
    }

    impl ScriptedLauncher {
        fn next(&self) -> oneshot::Sender<Result<Process, LaunchError>> {
            let (tx, rx) = oneshot::channel();
            self.results.lock().unwrap().push_back(rx);
            tx
        }

        fn launches(&self) -> usize {
            self.launched.lock().unwrap().len()
        }

        async fn launched(&self, times: usize) {
            tokio::time::timeout(Duration::from_secs(5), async {
                while self.launches() < times {
                    tokio::task::yield_now().await;
                }
            })
            .await
            .expect("the launch");
        }
    }

    impl Launcher for ScriptedLauncher {
        fn confirm(&self, _: &str) -> BoxFuture<'static, Result<(), ExecFailure>> {
            async { Ok(()) }.boxed()
        }

        fn launch(&self, command: Vec<String>) -> BoxFuture<'static, Result<Process, LaunchError>> {
            self.launched.lock().unwrap().push(command);
            let rx = self.results.lock().unwrap().pop_front();
            async move {
                match rx {
                    Some(rx) => rx
                        .await
                        .unwrap_or_else(|_| Err(LaunchError::new("no result".to_owned()))),
                    None => Err(LaunchError::new("no scripted launch".to_owned())),
                }
            }
            .boxed()
        }
    }

    /// A session whose launches ask a gate the test closes with the returned flag.
    fn open_gated(launcher: &ScriptedLauncher) -> (ExecSession, Arc<AtomicBool>) {
        let closed = Arc::new(AtomicBool::new(false));
        let gate = closed.clone();
        let launch: LaunchCheck = Arc::new(move || {
            let closed = gate.load(Ordering::SeqCst);
            async move { if closed { Err(protected()) } else { Ok(()) } }.boxed()
        });
        let (session, channels) = ExecSession::new(request());
        let never: ContextCheck = Arc::new(|| async { None }.boxed());
        let watch = ContextWatch::new(never, launch, CHECK_EVERY);
        tokio::spawn(run(launcher.clone(), request(), channels, watch));
        (session, closed)
    }

    // covers UP-06: a stale pin on the same server is refused without claiming the server moved.
    #[test]
    fn a_stale_refusal_does_not_say_the_server_moved() {
        let stale = WriteRefusal::Stale {
            cluster: "dev".into(),
        };
        assert_eq!(
            refused(&stale, false).kind,
            ExecFailureKind::NotStartedStale
        );
        assert_eq!(refused(&stale, true).kind, ExecFailureKind::EndedStale);
        assert!(!stale.to_string().contains("another server"));
    }

    fn protected() -> WriteRefusal {
        WriteRefusal::Protected {
            cluster: "dev".into(),
        }
    }

    fn refused_as_protected() -> ExecState {
        ExecState::Failed(ExecFailure::new(
            ExecFailureKind::Protected,
            protected().to_string(),
        ))
    }

    // covers UP-41: a shell that never started is not one whose connection broke, which the tab
    // warns may still be running.
    #[tokio::test]
    async fn a_launch_that_failed_is_no_broken_connection() {
        let launcher = ScriptedLauncher::default();
        let bash = launcher.next();
        let (mut session, _gate) = open_gated(&launcher);
        bash.send(Err(LaunchError::new("no terminal".to_owned())))
            .ok()
            .unwrap();
        let snap = wait_for(&mut session, "the failure", |s| s.state.is_finished()).await;
        let ExecState::Failed(failure) = &snap.state else {
            panic!("{:?}", snap.state);
        };
        assert_eq!(failure.kind, ExecFailureKind::Other);
    }

    // covers UP-54: the next shell asks the gate before it is launched.
    #[tokio::test]
    async fn each_shell_launch_checks_the_gate() {
        let launcher = ScriptedLauncher::default();
        let bash = launcher.next();
        let (mut session, gate) = open_gated(&launcher);
        launcher.launched(1).await;
        session.write(b"typed".to_vec()).unwrap();
        gate.store(true, Ordering::SeqCst);
        let mut missing = LaunchError::new("no bash".to_owned());
        missing.missing_command = true;
        bash.send(Err(missing)).ok().unwrap();

        let snap = wait_for(&mut session, "the refusal", |s| s.state.is_finished()).await;
        assert_eq!(snap.state, refused_as_protected());
        assert_eq!(launcher.launches(), 1, "/bin/sh is not launched");
    }

    // covers UP-54: a command that started is handed nothing unless the gate still allows it.
    #[tokio::test]
    async fn a_launched_shell_checks_the_gate_before_it_gets_input() {
        let launcher = ScriptedLauncher::default();
        let bash = launcher.next();
        let (mut session, gate) = open_gated(&launcher);
        launcher.launched(1).await;
        session.write(b"typed".to_vec()).unwrap();
        gate.store(true, Ordering::SeqCst);
        let (process, mut remote) = process();
        bash.send(Ok(process)).ok().unwrap();

        let snap = wait_for(&mut session, "the refusal", |s| s.state.is_finished()).await;
        assert_eq!(snap.state, refused_as_protected());
        let mut received = Vec::new();
        tokio::time::timeout(
            Duration::from_secs(5),
            tokio::io::AsyncReadExt::read_to_end(&mut remote.stdin, &mut received),
        )
        .await
        .expect("the connection is closed")
        .unwrap();
        assert!(received.is_empty(), "no input is replayed");
        assert_eq!(launcher.launches(), 1);
    }

    // covers UP-54: with the gate closed, nothing is launched at all.
    #[tokio::test]
    async fn a_closed_gate_launches_nothing() {
        let launcher = ScriptedLauncher::default();
        let closed = Arc::new(AtomicBool::new(true));
        let gate = closed.clone();
        let launch: LaunchCheck = Arc::new(move || {
            let closed = gate.load(Ordering::SeqCst);
            async move { if closed { Err(protected()) } else { Ok(()) } }.boxed()
        });
        let (mut session, channels) = ExecSession::new(request());
        let never: ContextCheck = Arc::new(|| async { None }.boxed());
        let watch = ContextWatch::new(never, launch, CHECK_EVERY);
        tokio::spawn(run(launcher.clone(), request(), channels, watch));
        let snap = wait_for(&mut session, "the refusal", |s| s.state.is_finished()).await;
        assert_eq!(snap.state, refused_as_protected());
        assert_eq!(launcher.launches(), 0);
    }

    // covers UP-41: a session closed while the gate answers ends there, and its input goes nowhere.
    #[tokio::test]
    async fn closing_while_the_gate_answers_sends_nothing() {
        let launcher = ScriptedLauncher::default();
        let bash = launcher.next();
        let (answer, held) = oneshot::channel::<()>();
        let held = Arc::new(Mutex::new(Some(held)));
        let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let counted = calls.clone();
        let launch: LaunchCheck = Arc::new(move || {
            let call = counted.fetch_add(1, Ordering::SeqCst);
            let wait = (call == 1).then(|| held.lock().unwrap().take()).flatten();
            async move {
                if let Some(wait) = wait {
                    let _ = wait.await;
                }
                Ok(())
            }
            .boxed()
        });
        let (mut session, channels) = ExecSession::new(request());
        let never: ContextCheck = Arc::new(|| async { None }.boxed());
        let watch = ContextWatch::new(never, launch, CHECK_EVERY);
        tokio::spawn(run(launcher.clone(), request(), channels, watch));
        launcher.launched(1).await;
        session.write(b"typed".to_vec()).unwrap();
        // The session takes it in while the command starts.
        for _ in 0..20 {
            tokio::task::yield_now().await;
        }
        let (process, mut remote) = process();
        bash.send(Ok(process)).ok().unwrap();
        tokio::time::timeout(Duration::from_secs(5), async {
            while calls.load(Ordering::SeqCst) < 2 {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("the second gate check");

        // It does not wait for the gate's answer.
        session.close();
        let snap = wait_for(&mut session, "closed", |s| s.state == ExecState::Closed).await;
        assert_eq!(snap.state, ExecState::Closed);
        let mut received = Vec::new();
        tokio::time::timeout(
            Duration::from_secs(5),
            tokio::io::AsyncReadExt::read_to_end(&mut remote.stdin, &mut received),
        )
        .await
        .expect("the connection is closed")
        .unwrap();
        assert!(
            received.is_empty(),
            "sent {:?}",
            String::from_utf8_lossy(&received)
        );
        drop(answer);
    }

    // covers UP-41 (#256): pastes before the shell starts, while another shell could still
    // be tried, stay within the budget. With no room left for a copy for the next shell, the
    // first one gets them and the next one nothing, which the snapshot says.
    #[tokio::test]
    async fn pastes_before_launch_stay_within_the_budget() {
        let launcher = GatedLauncher::default();
        let bash = launcher.gate();
        let sh = launcher.gate();
        let mut session = open_watched(&launcher, request(), Arc::new(|| async { None }.boxed()));
        let paste = "x".repeat(600 * 1024);
        session.paste(paste.clone()).unwrap();
        assert!(session.paste(paste.clone()).is_err(), "over the budget");
        assert!(session.queued_input() <= INPUT_BUDGET);

        let (bash_proc, mut bash_remote) = process();
        bash.send(bash_proc).ok().unwrap();
        bash_remote.next_resize().await;
        // bash gets what was typed, though it is not kept for /bin/sh.
        assert_eq!(bash_remote.read_stdin(paste.len()).await, paste.as_bytes());
        queued(&session, 0).await;
        bash_remote.exit(status("Failure", "InternalError", NOT_FOUND));

        let snap = wait_for(&mut session, "connecting to sh", |s| {
            s.state == ExecState::Connecting
        })
        .await;
        assert!(!snap.input_not_replayed);
        let (sh_proc, mut sh_remote) = process();
        sh.send(sh_proc).ok().unwrap();
        sh_remote.next_resize().await;
        assert!(!session.peek().input_not_replayed);
        sh_remote.print(b"$ ").await;
        let snap = wait_for(&mut session, "the sh prompt", |s| {
            s.terminal.row_text(0) == "$"
        })
        .await;
        assert!(snap.input_not_replayed, "the snapshot says so");
        session.write(b"q".to_vec()).unwrap();
        assert_eq!(
            sh_remote.read_stdin(1).await,
            b"q",
            "nothing replayed before it"
        );
    }

    #[tokio::test]
    async fn discarded_input_is_not_announced_when_the_fallback_shell_is_missing() {
        for fallback_attaches in [false, true] {
            let launcher = GatedLauncher::default();
            let bash = launcher.gate();
            let sh = launcher.gate();
            let mut session =
                open_watched(&launcher, request(), Arc::new(|| async { None }.boxed()));
            let (bash_proc, mut bash_remote) = process();
            let paste = "x".repeat(600 * 1024);
            session.paste(paste.clone()).unwrap();
            bash.send(bash_proc).ok().unwrap();
            assert_eq!(bash_remote.read_stdin(paste.len()).await, paste.as_bytes());
            queued(&session, 0).await;
            bash_remote.exit(status("Failure", "InternalError", NOT_FOUND));

            if fallback_attaches {
                let (sh_proc, mut sh_remote) = process();
                sh.send(sh_proc).ok().unwrap();
                sh_remote.exit(status(
                    "Failure",
                    "InternalError",
                    "stat /bin/sh: no such file or directory",
                ));
            } else {
                drop(sh);
            }
            let snap = wait_for(&mut session, "failed launch", |s| s.state.is_finished()).await;
            assert!(matches!(snap.state, ExecState::Failed(_)));
            assert!(!snap.input_not_replayed);
        }
    }

    #[tokio::test]
    async fn a_fallback_shell_that_exits_silently_records_the_lost_input() {
        let launcher = GatedLauncher::default();
        let bash = launcher.gate();
        let sh = launcher.gate();
        let mut session = open_watched(&launcher, request(), Arc::new(|| async { None }.boxed()));
        let (bash_proc, mut bash_remote) = process();
        let paste = "x".repeat(600 * 1024);
        session.paste(paste.clone()).unwrap();
        bash.send(bash_proc).ok().unwrap();
        assert_eq!(bash_remote.read_stdin(paste.len()).await, paste.as_bytes());
        queued(&session, 0).await;
        bash_remote.exit(status("Failure", "InternalError", NOT_FOUND));

        let (sh_proc, mut sh_remote) = process();
        sh.send(sh_proc).ok().unwrap();
        sh_remote.exit(status("Success", "", ""));
        let snap = wait_for(&mut session, "sh exited", |s| s.state.is_finished()).await;
        assert_eq!(snap.state, ExecState::Exited { code: Some(0) });
        assert!(snap.input_not_replayed);
    }

    #[tokio::test]
    async fn a_fallback_the_runtime_could_not_start_records_no_loss() {
        let printed: [&[u8]; 2] = [b"", b"OCI runtime exec failed: permission denied\r\n"];
        for output in printed {
            let launcher = GatedLauncher::default();
            let bash = launcher.gate();
            let sh = launcher.gate();
            let mut session =
                open_watched(&launcher, request(), Arc::new(|| async { None }.boxed()));
            let (bash_proc, mut bash_remote) = process();
            let paste = "x".repeat(600 * 1024);
            session.paste(paste.clone()).unwrap();
            bash.send(bash_proc).ok().unwrap();
            assert_eq!(bash_remote.read_stdin(paste.len()).await, paste.as_bytes());
            queued(&session, 0).await;
            bash_remote.exit(status("Failure", "InternalError", NOT_FOUND));

            let (sh_proc, mut sh_remote) = process();
            sh.send(sh_proc).ok().unwrap();
            if !output.is_empty() {
                sh_remote.print(output).await;
            }
            sh_remote.exit(exit_status("126"));
            let snap = wait_for(&mut session, "sh ended", |s| s.state.is_finished()).await;
            assert_eq!(snap.state, ExecState::Exited { code: Some(126) });
            assert!(!snap.input_not_replayed);
        }
    }

    // covers UP-41 (#256): input sent while a shell may still turn out missing is kept for
    // the next one only while the budget has room for the copy.
    #[tokio::test]
    async fn a_copy_kept_for_the_next_shell_stays_within_the_budget() {
        let launcher = FakeLauncher::default();
        let (bash, mut bash_remote) = process();
        let (sh, mut sh_remote) = process();
        launcher.push(Ok(bash));
        launcher.push(Ok(sh));
        let mut session = open(&launcher, request());
        bash_remote.next_resize().await;
        wait_for(&mut session, "bash", |s| {
            matches!(s.state, ExecState::Running { .. })
        })
        .await;
        // bash has printed nothing: it may not exist. A small paste is kept for /bin/sh...
        session.paste("ab").unwrap();
        assert_eq!(bash_remote.read_stdin(2).await, b"ab");
        queued(&session, 2).await;
        // ...but not one whose copy does not fit beside it: then nothing is kept.
        let paste = "x".repeat(600 * 1024);
        session.paste(paste.clone()).unwrap();
        assert_eq!(bash_remote.read_stdin(paste.len()).await, paste.as_bytes());
        queued(&session, 0).await;
        bash_remote.exit(status("Failure", "InternalError", NOT_FOUND));
        sh_remote.next_resize().await;
        sh_remote.print(b"$ ").await;
        let snap = wait_for(&mut session, "the sh prompt", |s| {
            s.terminal.row_text(0) == "$"
        })
        .await;
        assert!(snap.input_not_replayed);
        session.write(b"q".to_vec()).unwrap();
        assert_eq!(sh_remote.read_stdin(1).await, b"q");
    }

    /// A session's task side, driven by the test, with somewhere for live input to go.
    fn session_parts() -> (ExecSession, Session, ToPod, mpsc::UnboundedReceiver<Chunk>) {
        let (session, channels) = ExecSession::new(request());
        let core = Session::new(channels);
        let (stdin, rx) = mpsc::unbounded_channel();
        let to_pod = ToPod {
            stdin,
            size: watch::channel(core.model.size()).0,
        };
        (session, core, to_pod, rx)
    }

    #[tokio::test]
    async fn a_confirmed_paste_in_the_queue_cannot_race_a_shell_change() {
        let (session, mut core, to_pod, mut stdin) = session_parts();
        let mut pending = Replay::default();
        let bracketed = session.paste_if_bracketed("a\nb").unwrap();
        let input = core.recv().await;
        core.handle_offline(input, Some(&mut pending));
        let BracketedPaste::Unbracketed(attempt) = bracketed.await else {
            panic!("bash should ask for confirmation");
        };
        let confirmed = session.paste_confirmed("a\nb", attempt).unwrap();
        assert!(session.queued_input() > 0, "queued before fallback");

        assert!(!core.fallback(&mut pending));
        let input = core.recv().await;
        core.handle_live(input, &to_pod, None);

        assert_eq!(confirmed.await, ConfirmedPaste::Discarded);
        assert!(stdin.try_recv().is_err());
        assert_eq!(session.queued_input(), 0);
    }

    // covers UP-41: a paste confirmed for one way of taking pastes is not sent the other way, even
    // when the program changes it with the paste already queued.
    #[tokio::test]
    async fn a_confirmed_paste_needs_the_mode_it_was_asked_in() {
        let (session, mut core, to_pod, mut stdin) = session_parts();
        let (on, off) = (b"\x1b[?2004h".as_slice(), b"\x1b[?2004l".as_slice());
        for (asked_in, then, sent) in [
            (off, on, None),
            (on, off, None),
            (off, off, Some(b"a\rb".as_slice())),
            (on, on, Some(b"\x1b[200~a\nb\x1b[201~".as_slice())),
        ] {
            let _ = core.model.advance(asked_in);
            let asking = session.ask_paste();
            let input = core.recv().await;
            core.handle_live(input, &to_pod, None);
            let asked = asking.await.expect("a running shell answers");
            assert_eq!(asked.bracketed(), asked_in == on);
            let confirmed = session.paste_confirmed("a\nb", asked).unwrap();
            let _ = core.model.advance(then);
            let input = core.recv().await;
            core.handle_live(input, &to_pod, None);
            let want = match sent {
                Some(_) => ConfirmedPaste::Pasted,
                None => ConfirmedPaste::Discarded,
            };
            assert_eq!(confirmed.await, want);
            let got = stdin.try_recv().ok();
            assert_eq!(got.as_ref().map(|chunk| chunk.bytes.as_slice()), sent);
        }
        let asking = session.ask_paste();
        let input = core.recv().await;
        core.handle_offline(input, None);
        assert_eq!(asking.await, None, "a finished one takes none");
    }

    #[tokio::test]
    async fn a_confirmed_paste_buffered_while_connecting_is_attempt_local() {
        let (session, mut core, to_pod, mut stdin) = session_parts();
        for connects in [true, false] {
            let mut pending = Replay::default();
            let bracketed = session.paste_if_bracketed("a\nb").unwrap();
            let input = core.recv().await;
            core.handle_offline(input, Some(&mut pending));
            let BracketedPaste::Unbracketed(attempt) = bracketed.await else {
                panic!("the connecting shell should ask for confirmation");
            };
            let confirmed = session.paste_confirmed("a\nb", attempt).unwrap();
            let input = core.recv().await;
            core.handle_offline(input, Some(&mut pending));

            if connects {
                pending.write_to(&to_pod);
                assert_eq!(confirmed.await, ConfirmedPaste::Pasted);
                assert_eq!(stdin.try_recv().unwrap().bytes, b"a\rb");
            } else {
                assert!(core.fallback(&mut pending));
                assert_eq!(confirmed.await, ConfirmedPaste::Discarded);
                assert!(pending.is_empty());
                assert!(stdin.try_recv().is_err());
            }
        }
    }

    // covers UP-41 (#256): when what was typed for bash was too large to keep for /bin/sh,
    // input sent for bash and still queued is dropped, not sent to /bin/sh without its
    // beginning; input sent once /bin/sh is tried still goes to it.
    #[tokio::test]
    async fn input_queued_for_a_shell_whose_replay_was_dropped_never_reaches_the_next() {
        let (session, mut core, to_pod, mut stdin) = session_parts();
        // Sent while bash was tried; the session task has not taken them in yet.
        session.write(b" /tmp/a\r".to_vec()).unwrap();
        let while_connecting = session.paste_if_bracketed("a\nb").unwrap();
        let while_running = session.paste_if_bracketed("c\nd").unwrap();
        session.write(b"z".to_vec()).unwrap();
        let mut pending = Replay::default();
        pending.drop_all();
        assert!(core.fallback(&mut pending));
        // Sent once /bin/sh is tried.
        session.write(b"ls\r".to_vec()).unwrap();
        session.write(b"pwd\r".to_vec()).unwrap();

        for _ in 0..2 {
            let input = core.recv().await;
            assert_eq!(
                core.handle_offline(input, Some(&mut pending)),
                Flow::Continue
            );
        }
        assert!(pending.is_empty(), "nothing from bash's attempt is kept");
        assert_eq!(while_connecting.await, BracketedPaste::Discarded);
        let _ = core.model.advance(b"\x1b[?2004h");
        for _ in 0..2 {
            let input = core.recv().await;
            core.handle_live(input, &to_pod, None);
        }
        assert_eq!(while_running.await, BracketedPaste::Discarded);
        assert!(stdin.try_recv().is_err(), "nor sent to a running shell");
        for _ in 0..2 {
            let input = core.recv().await;
            core.handle_offline(input, Some(&mut pending));
        }
        assert_eq!(pending.bytes, b"ls\rpwd\r");
        assert_eq!(
            session.queued_input(),
            7,
            "the dropped input's bytes came back"
        );
    }

    // covers UP-41 (#256): closing a session while input still waits in its queue gives that
    // input's bytes back and answers a waiting bracketed paste.
    #[tokio::test]
    async fn closing_with_input_queued_gives_it_back_and_answers_pastes() {
        let launcher = FakeLauncher::default();
        let (proc_, mut remote) = process();
        launcher.push(Ok(proc_));
        let mut session = open(&launcher, request());
        remote.next_resize().await;
        wait_for(&mut session, "running", |s| {
            matches!(s.state, ExecState::Running { .. })
        })
        .await;
        // All sent before the session task runs again: closing goes first, so these are
        // still queued when it ends.
        let pasted = session.paste_if_bracketed("a\nb").unwrap();
        session.paste("x".repeat(PASTE)).unwrap();
        session.close();
        let answered = tokio::time::timeout(Duration::from_secs(1), pasted).await;
        assert_eq!(
            answered.expect("the paste is answered"),
            BracketedPaste::Discarded
        );
        queued(&session, 0).await;
        wait_for(&mut session, "closed", |s| s.state == ExecState::Closed).await;
    }

    // covers UP-41 (#256): an empty paste without bracketed paste queues nothing for the pod.
    #[tokio::test]
    async fn an_empty_paste_sends_nothing() {
        let (session, mut core, to_pod, mut stdin) = session_parts();
        session.paste("").unwrap();
        let input = core.recv().await;
        assert_eq!(core.handle_live(input, &to_pod, None), Flow::Continue);
        assert!(stdin.try_recv().is_err(), "no empty chunk");
        assert_eq!(session.queued_input(), 0);
    }

    #[test]
    fn only_server_errors_can_mean_a_missing_command() {
        let local = kube::Error::Service(Box::new(std::io::Error::new(
            std::io::ErrorKind::NotFound,
            "No such file or directory (os error 2)",
        )));
        let local = LaunchError::kube(local, "bash");
        assert!(!local.missing_command);
        // Not the container's, nor known to be signing in: no cause to name.
        assert_eq!(local.kind, ExecFailureKind::Other);
        // The exec auth plugin is not on PATH ("… not found on PATH").
        let plugin = kube::Error::Auth(kube::client::AuthError::AuthExecStart(
            std::io::Error::from(std::io::ErrorKind::NotFound),
        ));
        assert_eq!(
            LaunchError::kube(plugin, "bash").kind,
            ExecFailureKind::SignIn
        );
        assert_eq!(
            LaunchError::kube(api_error(NOT_FOUND), "bash").kind,
            ExecFailureKind::MissingShell
        );
        assert_eq!(
            LaunchError::kube(api_error("pods \"web\" is forbidden"), "bash").kind,
            ExecFailureKind::Server
        );
        assert!(LaunchError::kube(api_error(NOT_FOUND), "bash").missing_command);
        assert!(!LaunchError::kube(api_error(NOT_FOUND), "/bin/sh").missing_command);
    }

    // covers UP-41: where an exec failure came from is decided by its real cause: an auth error
    // anywhere in kube's chain signs in, a failed WebSocket upgrade (a proxy answering 200) is
    // its own, a bare HTTP code is not the pod's, and the catch-all names nothing.
    #[test]
    fn exec_failures_are_classified_by_their_cause() {
        use kube::client::UpgradeConnectionError as U;
        let kind = |err: kube::Error| LaunchError::kube(err, "bash").kind;
        assert_eq!(
            kind(kube::Error::UpgradeConnection(U::ProtocolSwitch(
                http::StatusCode::OK
            ))),
            ExecFailureKind::Upgrade
        );
        assert_eq!(
            kind(kube::Error::UpgradeConnection(
                U::MissingUpgradeWebSocketHeader
            )),
            ExecFailureKind::Upgrade
        );
        assert_eq!(
            kind(kube::Error::UpgradeConnection(U::ProtocolSwitch(
                http::StatusCode::UNAUTHORIZED
            ))),
            ExecFailureKind::SignIn
        );
        // A token file Flint could not read is an auth error: signing in.
        assert_eq!(
            kind(kube::Error::Auth(kube::client::AuthError::ReadTokenFile(
                std::io::Error::from(std::io::ErrorKind::NotFound),
                "/var/run/token".into()
            ))),
            ExecFailureKind::SignIn
        );
        // A proxy that strips the upgrade headers leaves the API server's 400; any other 400 is
        // the server's own refusal.
        let bad_request = |message: &str| {
            kube::Error::Api(Box::new(kube::core::Status {
                code: 400,
                reason: "BadRequest".into(),
                message: message.into(),
                ..Default::default()
            }))
        };
        assert_eq!(
            kind(bad_request("Upgrade request required")),
            ExecFailureKind::Upgrade
        );
        assert_eq!(
            kind(bad_request("container app is not valid for pod web")),
            ExecFailureKind::Server
        );
        // The kubelet refuses a stopped container before the upgrade in plain text, which kube
        // wraps in a `Status` of its own: the kubelet's phrase is the server's reason, any
        // other plain body stays a bare HTTP code.
        let plain = |message: &str| {
            kube::Error::Api(Box::new(kube::core::Status {
                code: 500,
                reason: "Failed to parse error data".into(),
                message: message.into(),
                ..Default::default()
            }))
        };
        let stopped = LaunchError::kube(plain("container not found (\"job\")"), "bash");
        assert_eq!(stopped.kind, ExecFailureKind::Server);
        assert_eq!(stopped.message, "container not found (\"job\")");
        assert!(!stopped.missing_command);
        let other = LaunchError::kube(plain("<html>secret page</html>"), "bash");
        assert_eq!(other.kind, ExecFailureKind::Other);
        assert!(!other.message.contains("secret"), "{}", other.message);
        let any = kube::Error::LinesCodecMaxLineLengthExceeded;
        let http = |code| ClusterError::Http { code, server: None };
        // A bare 404 (a proxy's page, a wrong server path) is not a pod problem; a bare 401
        // is signing in.
        assert_eq!(
            ExecFailureKind::of(&any, &http(404)),
            ExecFailureKind::Other
        );
        assert_eq!(
            ExecFailureKind::of(&any, &http(401)),
            ExecFailureKind::SignIn
        );
        assert_eq!(
            ExecFailureKind::of(&any, &ClusterError::Kube("something odd".into())),
            ExecFailureKind::Other
        );
    }

    #[test]
    fn outcomes_follow_the_exec_status() {
        let ok = status("Success", "", "");
        assert_eq!(
            outcome(Some(&ok), Ok(()), "bash", true, None),
            Outcome::Done(ExecState::Exited { code: Some(0) })
        );
        assert_eq!(
            outcome(Some(&exit_status("127")), Ok(()), "bash", false, None),
            Outcome::Done(ExecState::Exited { code: Some(127) })
        );
        let missing = status("Failure", "InternalError", NOT_FOUND);
        assert!(matches!(
            outcome(Some(&missing), Ok(()), "bash", false, None),
            Outcome::MissingCommand(_)
        ));
        // Once the command printed something, it ran: no fallback.
        assert!(matches!(
            outcome(Some(&missing), Ok(()), "bash", true, None),
            Outcome::Done(ExecState::Failed(_))
        ));
        assert_eq!(
            outcome(None, Ok(()), "bash", true, None),
            Outcome::Done(ExecState::Exited { code: None })
        );
        // Exit codes 126 and 127 mean a missing command only when the output says so.
        let printed: &[u8] = b"OCI runtime exec failed: exec failed: exec: \"bash\": \
            executable file not found in $PATH: unknown\r\n";
        let exit = |code| {
            outcome(
                Some(&exit_status(code)),
                Ok(()),
                "bash",
                true,
                Some(printed),
            )
        };
        assert!(matches!(exit("127"), Outcome::MissingCommand(_)));
        assert_eq!(
            exit("1"),
            Outcome::Done(ExecState::Exited { code: Some(1) })
        );
        // Another executable's launch error is not this one's.
        assert_eq!(
            outcome(
                Some(&exit_status("127")),
                Ok(()),
                "zsh",
                true,
                Some(printed)
            ),
            Outcome::Done(ExecState::Exited { code: Some(127) })
        );
        // A command that ran and failed to find a file keeps its exit code.
        let ran: &[u8] = b"bash: line 1: /missing: No such file or directory\r\n";
        assert_eq!(
            outcome(Some(&exit_status("127")), Ok(()), "bash", true, Some(ran)),
            Outcome::Done(ExecState::Exited { code: Some(127) })
        );
        assert_eq!(
            outcome(None, Err("reset".into()), "bash", true, None),
            Outcome::Done(ExecState::Failed(ExecFailure::new(
                ExecFailureKind::Connection,
                "the exec connection broke: reset"
            )))
        );
    }

    #[test]
    fn missing_commands_are_recognised_by_runtime_wording_and_name() {
        assert!(is_missing_command(NOT_FOUND, "bash"));
        assert!(
            !is_missing_command(NOT_FOUND, "/bin/sh"),
            "another executable"
        );
        assert!(is_missing_command(
            "exec failed: unable to start container process: exec: \"/bin/sh\": stat /bin/sh: no such file or directory",
            "/bin/sh"
        ));
        assert!(is_missing_command(
            "executable file `bash` not found in $PATH: No such file or directory",
            "bash"
        ));
        assert!(!is_missing_command(
            "NotFound: pods \"web\" not found",
            "bash"
        ));
        assert!(!is_missing_command(
            "BadRequest: container sidecar is not valid for pod web",
            "bash"
        ));
        assert!(!is_missing_command(
            "bash: /missing: No such file or directory",
            "bash"
        ));
    }

    #[test]
    fn launch_errors_are_recognised_from_their_first_bytes() {
        assert!(could_be_launch_error(b""));
        assert!(could_be_launch_error(b"\r\nOCI run"));
        assert!(could_be_launch_error(b"OCI runtime exec failed: exec: x"));
        assert!(!could_be_launch_error(b"root@pod:/# "));
        assert!(!could_be_launch_error(b"OCI rx"));
    }

    #[test]
    fn status_messages_name_reason_and_message() {
        assert_eq!(
            status_message(&status("Failure", "Forbidden", "no")),
            "Forbidden: no"
        );
        assert_eq!(
            status_message(&Status {
                code: Some(500),
                ..Default::default()
            }),
            "the command failed (HTTP 500)"
        );
    }

    #[test]
    fn requests_default_to_bash_then_sh() {
        let request = ExecRequest::shell("c", "ns", "p").container("app");
        assert_eq!(request.container.as_deref(), Some("app"));
        assert_eq!(
            request.candidates(),
            vec![vec!["bash".to_owned()], vec!["/bin/sh".to_owned()]]
        );
        let request = request.command(vec!["top".into()]);
        assert_eq!(request.candidates(), vec![vec!["top".to_owned()]]);
    }
}
