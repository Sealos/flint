//! Where a log session reads lines from: the API server (`Api::<Pod>::log_stream`) or, in tests,
//! a fake.

use std::sync::Arc;

use futures::future::BoxFuture;
use futures::stream::BoxStream;
use futures::{AsyncBufRead, AsyncBufReadExt as _, FutureExt as _, StreamExt as _};
use k8s_openapi::api::core::v1::{ContainerStatus, Pod};
use kube::Client;
use kube::api::{Api, LogParams};

use super::line::MAX_LINE_BYTES;
use super::session::{ContainerWait, FailedHop, LogSince, LogTarget};
use crate::api_error::{ApiError, ApiErrorKind};
use crate::api_path::{self, PathError};
use crate::cluster::{ClusterError, Target};
use crate::redact;

/// One request to the log endpoint.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct LogRequest {
    pub target: LogTarget,
    /// The pinned pod uid: opening checks the pod by that name
    /// is still the same pod, so a stream never reads a pod recreated under its name.
    pub uid: Option<String>,
    /// The `uid` check must succeed: a pod lookup that is not allowed (403) refuses the open
    /// instead of skipping the check. Required for a single-pod reconnect and a workload
    /// retry requested from a potentially stale list.
    pub confirm_uid: bool,
    pub follow: bool,
    pub tail_lines: Option<i64>,
    pub since: Option<LogSince>,
    pub previous: bool,
}

impl LogRequest {
    /// kube's parameters. Timestamps are always requested, so the UI can show or hide them
    /// without reloading and a reconnect can resume where the stream broke.
    pub fn params(&self) -> LogParams {
        LogParams {
            container: self.target.container.clone(),
            follow: self.follow,
            previous: self.previous,
            tail_lines: self.tail_lines,
            since_seconds: match self.since {
                Some(LogSince::Seconds(s)) => Some(s),
                _ => None,
            },
            since_time: match self.since {
                Some(LogSince::Time(t)) => Some(t),
                _ => None,
            },
            timestamps: true,
            ..LogParams::default()
        }
    }
}

/// One line as read, before parsing: lossily decoded, without its newline.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct RawLine {
    pub text: String,
    /// The line was longer than [`MAX_LINE_BYTES`] and was cut.
    pub truncated: bool,
}

pub(crate) type RawLines = BoxStream<'static, Result<RawLine, LogError>>;

/// A failure to read logs. The message is safe to show: kube errors go through
/// [`ClusterError::kube`] and [`crate::cluster::error_chain`], which summarise exec auth plugin errors instead of
/// quoting their command, environment, or output. A refused permission of the known form keeps the
/// names it quotes ([`redact::hide_refusal_values`]); any other server text has its quoted values
/// hidden.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct LogError {
    pub message: String,
    pub kind: ErrorKind,
    /// Read from the full error: [`LogError::message`] has its values hidden.
    pub hop: FailedHop,
}

/// The most of a refused permission's text a [`LogError`] keeps. Longer than other errors get:
/// the namespace comes last, after a pod's and a user's name of up to a few hundred characters.
const REFUSAL_CHARS: usize = 1_000;

/// What a [`LogError`] means for the stream and the session.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ErrorKind {
    /// Worth retrying after a backoff.
    Retry,
    /// Retrying cannot help (the pod or container does not exist, access is denied): the stream
    /// ends.
    Fatal,
    /// About the cluster, not one stream (it left the kubeconfig files, or the context now
    /// points at another API server): the whole session ends, a workload's included.
    Cluster,
    /// The pod was deleted.
    PodGone,
    /// A pod with a different uid now has this name.
    PodReplaced,
    /// A 404: the pod (or its log) does not exist. Retrying cannot help, as for
    /// [`ErrorKind::Fatal`]; a stream that already read the pod, or saw it being deleted, takes
    /// it as the pod's deletion.
    NotFound,
    /// A 400 saying the container has not started (and is not crash-looping). Retried after
    /// asking the pod why. Read from the whole answer: [`LogError::message`] may be cut short.
    NotStarted,
}

impl LogError {
    pub fn retry(message: impl Into<String>) -> Self {
        LogError {
            message: message.into(),
            kind: ErrorKind::Retry,
            hop: FailedHop::Unknown,
        }
    }

    pub fn fatal(message: impl Into<String>) -> Self {
        LogError {
            message: message.into(),
            kind: ErrorKind::Fatal,
            hop: FailedHop::Unknown,
        }
    }

    /// See [`ErrorKind::PodGone`].
    pub fn pod_gone(message: impl Into<String>) -> Self {
        LogError {
            message: message.into(),
            kind: ErrorKind::PodGone,
            hop: FailedHop::Unknown,
        }
    }

    pub fn pod_replaced() -> Self {
        LogError {
            kind: ErrorKind::PodReplaced,
            message: "the pod was replaced by one of the same name".into(),
            hop: FailedHop::Unknown,
        }
    }

    /// See [`ErrorKind::Cluster`].
    pub fn cluster(message: impl Into<String>) -> Self {
        LogError {
            message: message.into(),
            kind: ErrorKind::Cluster,
            hop: FailedHop::Unknown,
        }
    }

    /// See [`ErrorKind::NotStarted`].
    pub(crate) fn not_started(message: impl Into<String>) -> Self {
        LogError {
            message: message.into(),
            kind: ErrorKind::NotStarted,
            hop: FailedHop::Unknown,
        }
    }

    /// Retrying cannot help (a [`ErrorKind::Fatal`] or [`ErrorKind::Cluster`] error).
    pub fn is_fatal(&self) -> bool {
        !matches!(self.kind, ErrorKind::Retry | ErrorKind::NotStarted)
    }

    /// The log endpoint says the container has not started, and not because it crash-loops
    /// (which has its own wait).
    pub(crate) fn waits_for_start(&self) -> bool {
        self.kind == ErrorKind::NotStarted
    }

    /// See [`ErrorKind::Cluster`].
    pub fn is_cluster(&self) -> bool {
        self.kind == ErrorKind::Cluster
    }

    /// What `err` means for the stream. A refused permission (403) of the known form is kept in
    /// full, credentials aside ([`redact::hide_refusal_values`]).
    pub fn from_kube(err: kube::Error) -> Self {
        let forbidden =
            ApiError::from_kube(&err).is_some_and(|api| api.kind() == ApiErrorKind::Forbidden);
        let not_found =
            ApiError::from_kube(&err).is_some_and(|api| api.kind() == ApiErrorKind::NotFound);
        let fatal = ApiError::from_kube(&err).is_some_and(|api| match api.kind() {
            ApiErrorKind::Forbidden | ApiErrorKind::NotFound => true,
            // A container that is still starting is worth waiting for; a missing container
            // or previous instance is not.
            ApiErrorKind::BadRequest => !is_starting(api.message),
            _ => false,
        });
        let not_started = ApiError::from_kube(&err).is_some_and(|api| {
            api.kind() == ApiErrorKind::BadRequest
                && is_starting(api.message)
                && !api.message.contains(CRASH_LOOP)
        });
        let error = ClusterError::kube(err);
        let hop = FailedHop::of(&error.to_string());
        let message = match &error {
            ClusterError::Api(message) if forbidden => {
                redact::first_line(&redact::hide_refusal_values(message), REFUSAL_CHARS)
            }
            _ => error.summary().to_string(),
        };
        let classified = if not_started {
            LogError::not_started(message)
        } else if not_found {
            LogError {
                message,
                kind: ErrorKind::NotFound,
                hop,
            }
        } else if fatal {
            LogError::fatal(message)
        } else {
            LogError::retry(message)
        };
        LogError { hop, ..classified }
    }
}

impl From<PathError> for LogError {
    fn from(error: PathError) -> Self {
        Self::fatal(error.to_string())
    }
}

/// Whether a 400 from the log endpoint says the container has not started yet.
fn is_starting(message: &str) -> bool {
    [
        "is waiting to start",
        "ContainerCreating",
        "PodInitializing",
    ]
    .iter()
    .any(|m| message.contains(m))
}

/// What to do after a followed stream ended cleanly.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum AfterEnd {
    /// The container may run again (it restarts, or the pod is still running): reconnect.
    Restarts,
    /// As [`AfterEnd::Restarts`], but the pod's status says the container is waiting in
    /// `CrashLoopBackOff`: the kubelet restarts it after its back-off, which can take minutes.
    BackOff,
    /// The container has not started: there is no log yet, for this reason.
    NotStarted(ContainerWait),
    /// The container finished for good.
    Finished,
    /// The pod is being deleted (it has a `deletionTimestamp`) but the container has not
    /// stopped: it may still log its shutdown (or never started). Reconnect; the pod may go
    /// before the container shows as stopped.
    Terminating,
    /// The pod is being deleted (it has a `deletionTimestamp`) and the container stopped (or
    /// the pod reached Succeeded or Failed): it will not run again, though the pod and its
    /// logs may still be there.
    Deleting,
    /// The pod was deleted.
    Gone,
    Replaced,
}

pub(crate) trait LogSource: Send + Sync + 'static {
    /// Identifies a single pod before reading. A logs-only role gets `None` and reads by name.
    fn pod_uid(&self, target: &LogTarget) -> BoxFuture<'static, Result<Option<String>, LogError>>;

    /// Opens a log stream.
    fn open(&self, request: &LogRequest) -> BoxFuture<'static, Result<RawLines, LogError>>;

    /// Decides whether a followed stream that ended should be reopened. With `uid`, a pod of
    /// that name but another uid reports [`AfterEnd::Replaced`].
    fn after_end(
        &self,
        target: &LogTarget,
        uid: Option<&str>,
    ) -> BoxFuture<'static, Result<AfterEnd, LogError>>;
}

/// Hands out the cluster's current client at every (re)connect, so a session uses a fresh client
/// after the cluster reconnected, and learns when the cluster is gone.
pub(crate) type ClientLookup =
    Arc<dyn Fn() -> BoxFuture<'static, Result<Client, LogError>> + Send + Sync>;

/// The API server.
pub(crate) struct KubeLogSource {
    client: ClientLookup,
}

impl KubeLogSource {
    pub fn new(client: ClientLookup) -> Self {
        KubeLogSource { client }
    }
}

impl LogSource for KubeLogSource {
    fn pod_uid(&self, target: &LogTarget) -> BoxFuture<'static, Result<Option<String>, LogError>> {
        let client = self.client.clone();
        let target = target.clone();
        async move {
            api_path::validate_names(Some(&target.namespace), Some(&target.pod))?;
            let api: Api<Pod> = Api::namespaced(client().await?, &target.namespace);
            match api.get(&target.pod).await {
                Ok(pod) => Ok(pod.metadata.uid),
                Err(kube::Error::Api(status)) if status.code == 403 => Ok(None),
                Err(error) => Err(LogError::from_kube(error)),
            }
        }
        .boxed()
    }

    fn open(&self, request: &LogRequest) -> BoxFuture<'static, Result<RawLines, LogError>> {
        let client = self.client.clone();
        let request = request.clone();
        async move {
            let client = client().await?;
            api_path::validate_names(Some(&request.target.namespace), Some(&request.target.pod))?;
            let api: Api<Pod> = Api::namespaced(client, &request.target.namespace);
            if let Some(uid) = &request.uid {
                same_pod(
                    api.get_opt(&request.target.pod).await,
                    uid,
                    request.confirm_uid,
                )?;
            }
            let reader = api
                .log_stream(&request.target.pod, &request.params())
                .await
                .map_err(LogError::from_kube)?;
            Ok(split_lines(reader))
        }
        .boxed()
    }

    fn after_end(
        &self,
        target: &LogTarget,
        uid: Option<&str>,
    ) -> BoxFuture<'static, Result<AfterEnd, LogError>> {
        let client = self.client.clone();
        let target = target.clone();
        let uid = uid.map(str::to_owned);
        async move {
            let client = client().await?;
            api_path::validate_names(Some(&target.namespace), Some(&target.pod))?;
            let api: Api<Pod> = Api::namespaced(client, &target.namespace);
            let pod = api.get_opt(&target.pod).await;
            fate_of(pod, target.container.as_deref(), uid.as_deref())
        }
        .boxed()
    }
}

/// Whether the pod found by name is still the pod with `uid`, checked before its log is opened
/// (the log endpoint takes only a name). A 403 means the user may read logs but not get pods:
/// the check is skipped, unless `confirm` asks for it to succeed (a retry), which then refuses
/// the open rather than read by name. The pod may still be replaced between this check and the
/// open; that window is one round trip, against a reconnect that would otherwise read the new pod
/// for good.
pub(crate) fn same_pod(
    lookup: Result<Option<Pod>, kube::Error>,
    uid: &str,
    confirm: bool,
) -> Result<(), LogError> {
    match lookup {
        Ok(Some(pod)) if pod.metadata.uid.as_deref() == Some(uid) => Ok(()),
        Ok(Some(_)) => Err(LogError::pod_replaced()),
        Ok(None) => Err(LogError::pod_gone("the pod was deleted")),
        Err(kube::Error::Api(status))
            if ApiErrorKind::from_code(status.code) == ApiErrorKind::Forbidden =>
        {
            if confirm {
                Err(LogError::fatal(RETRY_UNCONFIRMED))
            } else {
                Ok(())
            }
        }
        Err(e) => Err(LogError::from_kube(e)),
    }
}

/// Why a retry did not read: the pod could not be checked to be the one listed.
pub(crate) const RETRY_UNCONFIRMED: &str = "Retry refused: getting this pod is not allowed, so it \
     could not be checked to be the pod listed, and reading by name could read a pod recreated \
     under it. Reopen the logs to read it";

/// [`fate`] from the pod lookup. A user may read `pods/log` without being allowed to get the
/// pod: a 403 then means "unknown", and the stream is reopened with backoff. With `uid`, a pod
/// of another uid is another pod (recreated under the same name), so the stream's pod is gone.
pub(crate) fn fate_of(
    lookup: Result<Option<Pod>, kube::Error>,
    container: Option<&str>,
    uid: Option<&str>,
) -> Result<AfterEnd, LogError> {
    match lookup {
        Ok(Some(pod)) if uid.is_some() && pod.metadata.uid.as_deref() != uid => {
            Ok(AfterEnd::Replaced)
        }
        Ok(pod) => Ok(fate(pod.as_ref(), container)),
        Err(kube::Error::Api(status))
            if ApiErrorKind::from_code(status.code) == ApiErrorKind::Forbidden =>
        {
            Ok(AfterEnd::Restarts)
        }
        Err(e) => Err(LogError::from_kube(e)),
    }
}

/// Whether the container of `pod` (the first one when `container` is `None`) can log again.
pub(crate) fn fate(pod: Option<&Pod>, container: Option<&str>) -> AfterEnd {
    let Some(pod) = pod else {
        return AfterEnd::Gone;
    };
    // A pod being deleted (it has a `deletionTimestamp`) never runs its containers again, but
    // one may still be shutting down and logging: until it stops, the stream is reopened.
    // The kubelet ends the stream before the pod's status shows the container stopped, so
    // `Terminating` may well be the last look before the pod goes.
    let deleting = pod.metadata.deletion_timestamp.is_some();
    let status = pod.status.as_ref();
    if matches!(
        status.and_then(|s| s.phase.as_deref()),
        Some("Succeeded" | "Failed")
    ) {
        return if deleting {
            AfterEnd::Deleting
        } else {
            AfterEnd::Finished
        };
    }
    let spec = pod.spec.as_ref();
    let name = container.map(str::to_owned).or_else(|| {
        spec.and_then(|s| s.containers.first())
            .map(|c| c.name.clone())
    });
    let pod_policy = spec
        .and_then(|s| s.restart_policy.as_deref())
        .unwrap_or("Always");
    // The container's own policy wins: a native sidecar (an init container with
    // `restartPolicy: Always`) restarts in any pod; an ordinary init container runs to success
    // once. Regular containers follow the pod.
    let regular = spec
        .into_iter()
        .flat_map(|s| s.containers.iter())
        .find(|c| Some(&c.name) == name.as_ref());
    let init = spec
        .into_iter()
        .flat_map(|s| s.init_containers.iter().flatten())
        .find(|c| Some(&c.name) == name.as_ref());
    let policy = match (regular, init) {
        (Some(c), _) => c.restart_policy.as_deref().unwrap_or(pod_policy),
        (None, Some(c)) => c.restart_policy.as_deref().unwrap_or("Once"),
        (None, None) => pod_policy,
    };
    let container_status = status
        .into_iter()
        .flat_map(|s| {
            s.container_statuses
                .iter()
                .flatten()
                .chain(s.init_container_statuses.iter().flatten())
        })
        .find(|c| Some(&c.name) == name.as_ref());
    let exit_code = container_status
        .and_then(|c| c.state.as_ref()?.terminated.as_ref())
        .map(|t| t.exit_code);
    let waiting_reason =
        container_status.and_then(|c| c.state.as_ref()?.waiting.as_ref()?.reason.as_deref());
    if deleting {
        return if exit_code.is_some() {
            AfterEnd::Deleting
        } else {
            AfterEnd::Terminating
        };
    }
    match (exit_code, policy) {
        (Some(_), "Never") | (Some(0), "OnFailure" | "Once") => AfterEnd::Finished,
        // A failed init container is retried unless the pod never restarts anything.
        (Some(_), "Once") if pod_policy == "Never" => AfterEnd::Finished,
        _ if waiting_reason == Some(CRASH_LOOP) => AfterEnd::BackOff,
        // Between restarts the status can stay `terminated` for the whole back-off, without
        // ever saying `CrashLoopBackOff`. Stopped again after a restart, it is looping.
        (Some(_), _) if container_status.is_some_and(|c| c.restart_count > 0) => AfterEnd::BackOff,
        _ => not_started(pod, container_status).map_or(AfterEnd::Restarts, AfterEnd::NotStarted),
    }
}

/// Why the selected container of `pod`, whose status is `container`, has not started, if it has
/// not. A pod can stay `Pending` around a container that runs (a native sidecar, while a later
/// init container blocks), so the container's own state comes first.
fn not_started(pod: &Pod, container: Option<&ContainerStatus>) -> Option<ContainerWait> {
    let state = container.and_then(|c| c.state.as_ref());
    if let Some(reason) = state.and_then(|s| s.waiting.as_ref()?.reason.as_deref()) {
        return Some(ContainerWait::NotStarted(plain_reason(reason)));
    }
    let ran = state.is_some_and(|s| s.running.is_some() || s.terminated.is_some())
        || container
            .and_then(|c| c.last_state.as_ref())
            .is_some_and(|last| last.terminated.is_some());
    let pending = pod.status.as_ref().and_then(|s| s.phase.as_deref()) == Some("Pending");
    if ran || !pending {
        return None;
    }
    let on_a_node = pod
        .spec
        .as_ref()
        .and_then(|s| s.node_name.as_deref())
        .is_some_and(|node| !node.is_empty());
    Some(if on_a_node {
        ContainerWait::NotStarted(None)
    } else {
        ContainerWait::Unscheduled
    })
}

/// `reason` if it is the one word a status reason should be. It is shown as it is.
fn plain_reason(reason: &str) -> Option<String> {
    ((1..=64).contains(&reason.len()) && reason.bytes().all(|b| b.is_ascii_alphanumeric()))
        .then(|| reason.to_owned())
}

/// The waiting reason of a container the kubelet restarts after a back-off.
pub(crate) const CRASH_LOOP: &str = "CrashLoopBackOff";

/// A line the kubelet sends as the whole log when it cannot read a container's log file: `unable
/// to retrieve container logs for containerd://…` (early in a restart, or the container was
/// removed) or `failed to try resolving symlinks in path "/var/log/pods/…": … no such file or
/// directory` (the file is gone). A real log line always starts with a timestamp (Flint asks
/// for them), so one without, saying this, is the kubelet speaking.
pub(crate) fn is_unavailable_notice(line: &str) -> bool {
    line.starts_with("unable to retrieve container logs for ")
        || line.starts_with("failed to try resolving symlinks in path ")
}

/// Whether an error opening the previous instance's log says there is no such instance (its
/// container is gone): `previous terminated container "app" in pod "p" not found`.
pub(crate) fn is_previous_missing(message: &str) -> bool {
    message.contains("previous terminated container")
}

/// Splits a byte stream into lines. Invalid UTF-8 is replaced rather than ending the stream, and
/// lines longer than [`MAX_LINE_BYTES`] are cut (the rest is read and dropped).
pub(crate) fn split_lines(reader: impl AsyncBufRead + Send + 'static) -> RawLines {
    let state = (Box::pin(reader), false);
    futures::stream::unfold(state, |(mut reader, done)| async move {
        if done {
            return None;
        }
        let mut line = Vec::new();
        let mut truncated = false;
        loop {
            let buf = match reader.fill_buf().await {
                Ok(buf) => buf,
                Err(e) => {
                    // The source does not know the server: "the connection to the API server
                    // dropped".
                    let error = LogError::retry(
                        ClusterError::stream("log stream", &e, &Target::default())
                            .summary()
                            .to_string(),
                    );
                    return Some((Err(error), (reader, true)));
                }
            };
            if buf.is_empty() {
                if line.is_empty() && !truncated {
                    return None;
                }
                let raw = RawLine {
                    text: String::from_utf8_lossy(&line).into_owned(),
                    truncated,
                };
                return Some((Ok(raw), (reader, true)));
            }
            let newline = buf.iter().position(|b| *b == b'\n');
            let content = newline.unwrap_or(buf.len());
            let room = MAX_LINE_BYTES.saturating_sub(line.len());
            truncated |= content > room;
            line.extend_from_slice(&buf[..content.min(room)]);
            reader.consume_unpin(newline.map_or(content, |at| at + 1));
            if newline.is_some() {
                break;
            }
        }
        let raw = RawLine {
            text: String::from_utf8_lossy(&line).into_owned(),
            truncated,
        };
        Some((Ok(raw), (reader, false)))
    })
    .boxed()
}

#[cfg(test)]
mod tests {
    use super::*;
    use k8s_openapi::jiff::Timestamp;
    use serde_json::json;

    fn target() -> LogTarget {
        LogTarget {
            namespace: "ns".into(),
            pod: "p".into(),
            container: Some("c".into()),
        }
    }

    async fn collect(bytes: &[u8]) -> Vec<RawLine> {
        let reader =
            futures::io::BufReader::with_capacity(7, futures::io::Cursor::new(bytes.to_vec()));
        split_lines(reader)
            .map(|l| l.unwrap())
            .collect::<Vec<_>>()
            .await
    }

    #[tokio::test]
    async fn splits_lines_across_reads_and_keeps_a_last_line_without_newline() {
        let lines = collect(b"first line\nsecond\n\nlast").await;
        let texts: Vec<_> = lines.iter().map(|l| l.text.as_str()).collect();
        assert_eq!(texts, ["first line", "second", "", "last"]);
        assert!(lines.iter().all(|l| !l.truncated));
        assert!(collect(b"").await.is_empty());
        assert_eq!(collect(b"a\n").await.len(), 1);
        // Invalid UTF-8 does not end the stream.
        let lossy = collect(b"bad \xff byte\nnext\n").await;
        assert_eq!(lossy[0].text, "bad \u{fffd} byte");
        assert_eq!(lossy[1].text, "next");
    }

    #[tokio::test]
    async fn cuts_runaway_lines() {
        let mut bytes = vec![b'x'; MAX_LINE_BYTES + 100];
        bytes.extend_from_slice(b"\nok\n");
        let lines = collect(&bytes).await;
        assert_eq!(lines.len(), 2);
        assert_eq!(lines[0].text.len(), MAX_LINE_BYTES);
        assert!(lines[0].truncated);
        assert_eq!(lines[1].text, "ok");
    }

    // covers UP-40
    #[test]
    fn params_always_ask_for_timestamps() {
        let since: Timestamp = "2024-05-01T12:00:00Z".parse().unwrap();
        let request = LogRequest {
            target: target(),
            uid: None,
            confirm_uid: false,
            follow: true,
            tail_lines: Some(10),
            since: Some(LogSince::Time(since)),
            previous: true,
        };
        let params = request.params();
        assert!(params.timestamps && params.follow && params.previous);
        assert_eq!(params.container.as_deref(), Some("c"));
        assert_eq!(params.tail_lines, Some(10));
        assert_eq!(params.since_time, Some(since));
        assert_eq!(params.since_seconds, None);
        let seconds = LogRequest {
            since: Some(LogSince::Seconds(60)),
            ..request
        };
        assert_eq!(seconds.params().since_seconds, Some(60));
        assert_eq!(seconds.params().since_time, None);
    }

    fn api_error(code: u16, message: &str) -> kube::Error {
        kube::Error::Api(Box::new(kube::core::Status {
            code,
            reason: "BadRequest".into(),
            message: message.into(),
            ..Default::default()
        }))
    }

    fn status(code: u16, reason: &str, message: &str) -> kube::Error {
        kube::Error::Api(Box::new(kube::core::Status {
            code,
            reason: reason.into(),
            message: message.into(),
            ..Default::default()
        }))
    }

    // covers UP-40: the failing hop is read from the whole error and kept apart from its text.
    #[test]
    fn a_quoted_kubelet_address_marks_the_node_as_the_failed_hop() {
        let url = "https://10.0.1.5:10250/containerLogs/demo/p/app";
        let error = LogError::from_kube(status(
            504,
            "Timeout",
            &format!("Get \"{url}\": context deadline exceeded: i/o timeout"),
        ));
        assert_eq!(error.hop, FailedHop::Node);
        assert!(!error.message.contains(url), "{}", error.message);
    }

    // covers UP-40: a refused permission names the user, the resource and the namespace, however
    // long the names before it are, and never a credential.
    #[test]
    fn a_refusal_keeps_the_names_and_hides_credentials() {
        let user = format!("system:serviceaccount:{}:viewer", "n".repeat(63));
        let pod = "p".repeat(253);
        let error = LogError::from_kube(status(
            403,
            "Forbidden",
            &format!(
                "pods \"{pod}\" is forbidden: User \"{user}\" cannot get resource \"pods/log\" in \
                 API group \"\" in the namespace \"demo\""
            ),
        ));
        for name in [&pod, &user, "\"pods/log\"", "in the namespace \"demo\""] {
            assert!(error.message.contains(name), "{name}: {}", error.message);
        }
        assert!(error.is_fatal());

        // A list has no pod's name, and a cluster-wide one no namespace.
        for known in [
            "pods is forbidden: User \"jane\" cannot list resource \"pods\" in API group \"\" in the \
             namespace \"demo\"",
            "pods is forbidden: User \"jane\" cannot watch resource \"pods\" in API group \"\" at the \
             cluster scope",
            "deployments.apps \"web\" is forbidden: User \"a\\\"b\" cannot get resource \
             \"deployments\" in API group \"apps\" in the namespace \"demo\"",
        ] {
            let error = LogError::from_kube(status(403, "Forbidden", known));
            assert_eq!(error.message, format!("Forbidden: {known}"));
        }

        let token = "abcdefghijklmnop0123456789";
        let error = LogError::from_kube(status(
            403,
            "Forbidden",
            &format!(
                "pods is forbidden: User \"Bearer {token}\" cannot list resource \"pods\" in API \
                 group \"\" in the namespace \"demo\""
            ),
        ));
        assert!(!error.message.contains(token), "{}", error.message);

        let endless = LogError::from_kube(status(403, "Forbidden", &"x ".repeat(5_000)));
        assert!(endless.message.chars().count() <= REFUSAL_CHARS + 1);
        // Other server errors keep their quoted values hidden.
        let other = LogError::from_kube(status(500, "InternalError", "object \"abc\" failed"));
        assert!(!other.message.contains("abc"), "{}", other.message);
    }

    // covers UP-40: only a refusal of the known form is shown in full. Any other has its quoted
    // values hidden, and so has a reason added after the known part.
    #[test]
    fn a_refusal_of_another_form_hides_its_quoted_values() {
        for other in [
            "admission webhook \"policy.example\" denied the request: value \"hunter2\"",
            "pods \"web\" is forbidden: value \"hunter2\" is not allowed",
            "note \"hunter2\": pods is forbidden: User \"jane\" cannot list resource \"pods\" in API \
             group \"\" in the namespace \"demo\"",
            "pods is forbidden: User \"jane\" cannot list resource \"hunter2 x\" in API group \"\" in \
             the namespace \"demo\"",
        ] {
            let error = LogError::from_kube(status(403, "Forbidden", other));
            assert!(!error.message.contains("hunter2"), "{}", error.message);
            assert!(!error.message.contains("jane"), "{}", error.message);
        }
        let known = "pods is forbidden: User \"jane\" cannot list resource \"pods\" in API group \"\" in \
                     the namespace \"demo\"";
        let error = LogError::from_kube(status(
            403,
            "Forbidden",
            &format!("{known}: RBAC: role \"hunter2\" not found"),
        ));
        assert_eq!(
            error.message,
            format!("Forbidden: {known}: RBAC: role \"…\" not found")
        );
    }

    // covers UP-40
    #[test]
    fn a_failure_word_inside_a_quoted_value_does_not_mark_a_hop() {
        let quoted = status(
            500,
            "InternalError",
            "object \"connection-refused-timed-out\" could not be saved",
        );
        assert_eq!(LogError::from_kube(quoted).hop, FailedHop::Unknown);
        let elsewhere = status(
            504,
            "Timeout",
            "Get \"https://10.0.0.1:6443/x\": i/o timeout",
        );
        assert_eq!(LogError::from_kube(elsewhere).hop, FailedHop::Unknown);
    }

    // covers UP-40
    #[test]
    fn errors_say_whether_retrying_helps() {
        let starting = LogError::from_kube(api_error(
            400,
            "container \"c\" in pod \"p\" is waiting to start: ContainerCreating",
        ));
        assert!(!starting.is_fatal());
        assert!(starting.waits_for_start());
        // Told from the whole answer: a long pod name pushes the words past the shown message.
        let long = LogError::from_kube(api_error(
            400,
            &format!(
                "container c in pod {} is waiting to start: image can't be pulled",
                "p".repeat(253)
            ),
        ));
        assert!(
            !long.message.contains("waiting to start"),
            "{}",
            long.message
        );
        assert!(long.waits_for_start());
        let looping = LogError::from_kube(api_error(
            400,
            "container \"c\" in pod \"p\" is waiting to start: CrashLoopBackOff",
        ));
        assert!(!looping.is_fatal() && !looping.waits_for_start());
        let missing = LogError::from_kube(api_error(400, "container x is not valid for pod p"));
        assert!(missing.is_fatal());
        assert!(missing.message.contains("not valid"), "{}", missing.message);
        let not_found = LogError::from_kube(api_error(404, "pods \"p\" not found"));
        assert!(not_found.is_fatal());
        assert_eq!(not_found.kind, ErrorKind::NotFound);
        assert_eq!(missing.kind, ErrorKind::Fatal);
        assert!(!LogError::from_kube(api_error(500, "boom")).is_fatal());
    }

    // covers UP-40
    #[test]
    fn exec_plugin_errors_never_reach_the_message() {
        use std::os::unix::process::ExitStatusExt;
        let err = kube::Error::Auth(kube::client::AuthError::AuthExecRun {
            cmd: "aws eks get-token AWS_SECRET_ACCESS_KEY=s3cr3t".into(),
            out: Box::new(std::process::Output {
                status: std::process::ExitStatus::from_raw(1 << 8),
                stdout: b"token-abc".to_vec(),
                stderr: b"s3cr3t".to_vec(),
            }),
        });
        let error = LogError::from_kube(err);
        assert!(!error.is_fatal());
        assert!(error.message.starts_with("authentication failed"));
        assert!(!error.message.contains("s3cr3t") && !error.message.contains("token-abc"));
    }

    fn pod(value: serde_json::Value) -> Pod {
        serde_json::from_value(value).unwrap()
    }

    // covers UP-40
    #[test]
    fn a_pod_being_deleted_is_deleting_once_its_container_stopped() {
        for phase in ["Succeeded", "Failed"] {
            let done = pod(json!({
                "metadata": {"deletionTimestamp": "2024-05-01T12:00:00Z"},
                "spec": {"containers": [{"name": "app"}]},
                "status": {"phase": phase},
            }));
            assert_eq!(fate(Some(&done), None), AfterEnd::Deleting, "{phase}");
        }
        let terminating = |state: serde_json::Value| {
            pod(json!({
                "metadata": {"deletionTimestamp": "2024-05-01T12:00:00Z"},
                "spec": {"restartPolicy": "Always", "containers": [{"name": "app"}]},
                "status": {"phase": "Running", "containerStatuses": [
                    {"name": "app", "image": "i", "imageID": "", "ready": false, "restartCount": 0,
                     "state": state}]},
            }))
        };
        // Still shutting down (and maybe logging), or never started: the stream is reopened,
        // not ended.
        let running = terminating(json!({"running": {}}));
        assert_eq!(fate(Some(&running), Some("app")), AfterEnd::Terminating);
        let waiting = terminating(json!({"waiting": {"reason": "ContainerCreating"}}));
        assert_eq!(fate(Some(&waiting), Some("app")), AfterEnd::Terminating);
        // Stopped: the pod is going and the container will not run again.
        let stopped = terminating(json!({"terminated": {"exitCode": 0}}));
        assert_eq!(fate(Some(&stopped), Some("app")), AfterEnd::Deleting);
        assert_eq!(fate(Some(&stopped), None), AfterEnd::Deleting);
    }

    // covers UP-40
    #[test]
    fn a_finished_container_is_not_reconnected() {
        assert_eq!(fate(None, None), AfterEnd::Gone);
        let done = pod(json!({"status": {"phase": "Succeeded"}}));
        assert_eq!(fate(Some(&done), None), AfterEnd::Finished);

        let terminated = |policy: &str, code: i32| {
            pod(json!({
                "spec": {"restartPolicy": policy, "containers": [{"name": "app"}, {"name": "side"}]},
                "status": {"phase": "Running", "containerStatuses": [
                    {"name": "app", "image": "i", "imageID": "", "ready": false, "restartCount": 0,
                     "state": {"terminated": {"exitCode": code}}},
                    {"name": "side", "image": "i", "imageID": "", "ready": true, "restartCount": 0,
                     "state": {"running": {}}}
                ]}
            }))
        };
        assert_eq!(
            fate(Some(&terminated("Never", 1)), None),
            AfterEnd::Finished
        );
        assert_eq!(
            fate(Some(&terminated("OnFailure", 0)), Some("app")),
            AfterEnd::Finished
        );
        assert_eq!(
            fate(Some(&terminated("OnFailure", 1)), Some("app")),
            AfterEnd::Restarts
        );
        assert_eq!(
            fate(Some(&terminated("Always", 0)), Some("app")),
            AfterEnd::Restarts
        );
        assert_eq!(
            fate(Some(&terminated("Never", 0)), Some("side")),
            AfterEnd::Restarts,
            "the sidecar still runs"
        );
    }

    // covers UP-40: a pod that cannot start says why, from its status and its node.
    #[test]
    fn a_pod_that_has_not_started_says_why() {
        let pending = |node: Option<&str>, statuses: serde_json::Value| {
            let mut spec = json!({"restartPolicy": "Always", "containers": [{"name": "app"}]});
            if let Some(node) = node {
                spec["nodeName"] = node.into();
            }
            pod(
                json!({"spec": spec, "status": {"phase": "Pending", "containerStatuses": statuses}}),
            )
        };
        let in_state = |state: serde_json::Value| {
            json!([{"name": "app", "image": "i", "imageID": "", "ready": false,
                    "restartCount": 0, "state": state}])
        };
        let waiting = |reason: &str| in_state(json!({"waiting": {"reason": reason}}));
        let not_started = |reason: Option<&str>| {
            AfterEnd::NotStarted(ContainerWait::NotStarted(reason.map(str::to_owned)))
        };
        // No node yet, whether or not the scheduler has said so.
        assert_eq!(
            fate(Some(&pending(None, json!([]))), Some("app")),
            AfterEnd::NotStarted(ContainerWait::Unscheduled)
        );
        assert_eq!(
            fate(
                Some(&pending(Some("n"), waiting("ImagePullBackOff"))),
                Some("app")
            ),
            not_started(Some("ImagePullBackOff"))
        );
        assert_eq!(
            fate(Some(&pending(Some("n"), json!([]))), Some("app")),
            not_started(None)
        );
        // Shown as it is, so anything but one plain word is left out.
        assert_eq!(
            fate(
                Some(&pending(Some("n"), waiting("not\nplain"))),
                Some("app")
            ),
            not_started(None)
        );
        // A native sidecar runs while the pod is still Pending: its stream just reconnects.
        let running = in_state(json!({"running": {"startedAt": "2024-05-01T12:00:00Z"}}));
        assert_eq!(
            fate(Some(&pending(Some("n"), running)), Some("app")),
            AfterEnd::Restarts
        );
    }

    // covers UP-40: a crash-looping container is waited for as the kubelet's back-off, not as a
    // broken connection; the kubelet's "unable to retrieve" answer is told apart from a line.
    #[test]
    fn a_crash_looping_container_is_in_back_off() {
        let waiting = |reason: &str| {
            pod(json!({
                "spec": {"restartPolicy": "Always", "containers": [{"name": "app"}]},
                "status": {"phase": "Running", "containerStatuses": [
                    {"name": "app", "image": "i", "imageID": "", "ready": false, "restartCount": 4,
                     "state": {"waiting": {"reason": reason}},
                     "lastState": {"terminated": {"exitCode": 1}}}]},
            }))
        };
        assert_eq!(
            fate(Some(&waiting("CrashLoopBackOff")), Some("app")),
            AfterEnd::BackOff
        );
        assert_eq!(
            fate(Some(&waiting("CrashLoopBackOff")), None),
            AfterEnd::BackOff
        );
        // The same loop while the status still shows the last exit; a first exit is not a loop.
        let stopped = |restarts: i32| {
            pod(json!({
                "spec": {"restartPolicy": "Always", "containers": [{"name": "app"}]},
                "status": {"phase": "Running", "containerStatuses": [
                    {"name": "app", "image": "i", "imageID": "", "ready": false,
                     "restartCount": restarts,
                     "state": {"terminated": {"exitCode": 1}}}]},
            }))
        };
        assert_eq!(fate(Some(&stopped(2)), Some("app")), AfterEnd::BackOff);
        assert_eq!(fate(Some(&stopped(0)), Some("app")), AfterEnd::Restarts);
        assert_eq!(
            fate(Some(&waiting("ContainerCreating")), Some("app")),
            AfterEnd::NotStarted(ContainerWait::NotStarted(Some("ContainerCreating".into())))
        );
        assert!(is_unavailable_notice(
            "unable to retrieve container logs for containerd://c54f232e5b"
        ));
        assert!(!is_unavailable_notice(
            "2024-05-01T12:00:00Z unable to retrieve container logs for x"
        ));
        assert!(is_unavailable_notice(
            "failed to try resolving symlinks in path \"/var/log/pods/demo_p_1/app/0.log\": \
             lstat /var/log/pods/demo_p_1/app/0.log: no such file or directory"
        ));
        assert!(is_previous_missing(
            "BadRequest: previous terminated container \"app\" in pod \"p\" not found"
        ));
    }

    fn with_init(pod_policy: &str, sidecar: bool, code: i32) -> Pod {
        let mut init = json!({"name": "init"});
        if sidecar {
            init["restartPolicy"] = json!("Always");
        }
        pod(json!({
            "spec": {"restartPolicy": pod_policy, "initContainers": [init],
                     "containers": [{"name": "app"}]},
            "status": {"phase": "Running", "initContainerStatuses": [
                {"name": "init", "image": "i", "imageID": "", "ready": false, "restartCount": 0,
                 "state": {"terminated": {"exitCode": code}}}
            ]}
        }))
    }

    // covers UP-40
    #[test]
    fn the_containers_own_restart_policy_decides() {
        let init = Some("init");
        // A native sidecar restarts even in a pod that restarts nothing else.
        assert_eq!(
            fate(Some(&with_init("Never", true, 1)), init),
            AfterEnd::Restarts
        );
        assert_eq!(
            fate(Some(&with_init("OnFailure", true, 0)), init),
            AfterEnd::Restarts
        );
        // An ordinary init container that succeeded is done, even in an Always pod.
        assert_eq!(
            fate(Some(&with_init("Always", false, 0)), init),
            AfterEnd::Finished
        );
        // A failed one is retried, unless the pod never restarts.
        assert_eq!(
            fate(Some(&with_init("Always", false, 1)), init),
            AfterEnd::Restarts
        );
        assert_eq!(
            fate(Some(&with_init("Never", false, 1)), init),
            AfterEnd::Finished
        );
    }

    // covers UP-40
    #[test]
    fn a_forbidden_pod_lookup_falls_back_to_reconnecting() {
        let forbidden = Err(api_error(403, "pods \"p\" is forbidden"));
        assert_eq!(fate_of(forbidden, None, None), Ok(AfterEnd::Restarts));
        assert_eq!(fate_of(Ok(None), None, None), Ok(AfterEnd::Gone));
        // Before opening a pod set's stream, the pod by that name must still be the same pod.
        let named = |uid: &str| Ok(Some(pod(json!({"metadata": {"uid": uid}}))));
        assert_eq!(same_pod(named("u1"), "u1", false), Ok(()));
        let replaced = same_pod(named("u2"), "u1", false).unwrap_err();
        assert_eq!(replaced.kind, ErrorKind::PodReplaced);
        assert!(replaced.is_fatal());
        assert_eq!(
            same_pod(Ok(None), "u1", false).unwrap_err().kind,
            ErrorKind::PodGone
        );
        assert_eq!(
            same_pod(Err(api_error(403, "forbidden")), "u1", false),
            Ok(())
        );
        assert!(
            !same_pod(Err(api_error(500, "boom")), "u1", false)
                .unwrap_err()
                .is_fatal()
        );
        // A retry must confirm the pod: a lookup it may not make refuses it, and never falls
        // back to reading by name.
        let refused = same_pod(Err(api_error(403, "forbidden")), "u1", true).unwrap_err();
        assert!(refused.is_fatal());
        assert_eq!(refused.message, RETRY_UNCONFIRMED);
        assert_eq!(same_pod(named("u1"), "u1", true), Ok(()));
        assert!(same_pod(Err(api_error(500, "boom")), "u1", true).is_err());
        // A pod recreated under the same name is another pod.
        let running = || Ok(Some(pod(json!({"metadata": {"uid": "new"}}))));
        assert_eq!(
            fate_of(running(), None, Some("old")),
            Ok(AfterEnd::Replaced)
        );
        assert_eq!(
            fate_of(running(), None, Some("new")),
            Ok(AfterEnd::Restarts)
        );
        assert_eq!(fate_of(running(), None, None), Ok(AfterEnd::Restarts));
        let missing = fate_of(Err(api_error(500, "boom")), None, None).unwrap_err();
        assert!(!missing.is_fatal());
    }
}
