//! Recordings (ADR-0018): starting and stopping capture, and the client a recording reads with.
//!
//! A recording reads through a connection that already exists, never one of its own: the
//! selected cluster's, its keep-watching connection, or its slot's while it stays connected. Each
//! keeps the credential rules it was made under, so an exec plugin runs in the background only
//! where the keep-watching consent allows it (ADR-0012). Asking for a recording's client never
//! starts a connection: with none, the recording pauses and marks the gap.
// module-tests: recordings_tests.rs

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use futures::FutureExt as _;
use k8s_openapi::jiff::Timestamp;
use kube::config::{KubeConfigOptions, Kubeconfig};
use tokio::sync::{OnceCell, oneshot};
use tokio::task::JoinHandle;

use super::{ClusterManager, Internal};
use crate::keep_watching::KeepWatching;
use crate::keyfile::{DigestKey, load_or_make_key};
use crate::logs::{
    self, KubeLogSource, KubePodSource, LogError, LogOptions, LogSince, LogSubject, LogTarget,
    PodSet, SessionConfig, WorkloadKind, WorkloadTarget,
};
use crate::recheck::{ContextPin, Pinned};
use crate::recordings::capture::{self, Capture, Clients, Unavailable, Watched};
use crate::recordings::{
    ConnectionIdentity, Contents, Recorder, RecordingError, RecordingId, RecordingTarget,
};

/// The key a recording's connection identity is made with.
const IDENTITY_KEY_FILE: &str = "recording-identity.key";
/// Lines a recording's feed may hold before they are taken: more than one reconnect releases at
/// once.
const BUFFER_LINES: usize = 10_000;
/// Bytes those lines may take.
const BUFFER_BYTES: usize = 32 * 1024 * 1024;

/// Asks a running capture to end, and is answered once its recording has ended.
type StopSender = oneshot::Sender<oneshot::Sender<()>>;

/// The recorder, opened on the first recording, and the captures running.
#[derive(Default)]
pub(super) struct Recordings {
    recorder: Arc<OnceCell<Arc<Recorder>>>,
    running: Arc<Mutex<HashMap<RecordingId, StopSender>>>,
    tasks: Vec<JoinHandle<()>>,
}

impl Recordings {
    fn running(&self) -> std::sync::MutexGuard<'_, HashMap<RecordingId, StopSender>> {
        self.running.lock().unwrap_or_else(|e| e.into_inner())
    }
}

impl ClusterManager {
    /// Starts recording `target` in `namespace` on `cluster`, from now on, and turns recording
    /// on for the cluster's exact connection. Answers with the recording, which is the running
    /// one if `target` is recorded already.
    pub(super) fn start_recording(
        &mut self,
        cluster: String,
        namespace: String,
        target: RecordingTarget,
        reply: oneshot::Sender<Result<RecordingId, String>>,
    ) {
        let confirmed = self.cluster(&cluster).is_some_and(|slot| {
            self.contexts
                .shown(&cluster, slot.info.server.as_deref())
                .confirmed
        });
        if !confirmed {
            let _ = reply.send(Err(format!(
                "\"{cluster}\" can't be recorded until its kubeconfig entry is confirmed"
            )));
            return;
        }
        let Some((subject, watched)) = subject_of(&namespace, &target) else {
            let _ = reply.send(Err(
                "only workloads, pods and label selectors can be recorded".into(),
            ));
            return;
        };
        let pin = self.session_pin(&cluster);
        let clients = self.recording_clients(&cluster, pin);
        let lookup: logs::ClientLookup = {
            let clients = clients.clone();
            Arc::new(move || {
                clients()
                    .map(|client| {
                        client.map_err(|reason| match reason {
                            Unavailable::Ended => LogError::cluster("the recorded cluster changed"),
                            _ => LogError::retry("the recorded cluster is not connected"),
                        })
                    })
                    .boxed()
            })
        };
        let config = SessionConfig::new(BUFFER_LINES, BUFFER_BYTES);
        let read = LogOptions {
            follow: true,
            tail_lines: None,
            since: Some(LogSince::Time(Timestamp::now())),
            previous: false,
        };
        let feed = logs::feed(
            subject,
            read.into(),
            &config,
            Arc::new(KubeLogSource::new(lookup.clone())),
            Arc::new(KubePodSource::new(lookup)),
            self.route_changes.subscribe(),
            tokio::sync::mpsc::unbounded_channel().1,
        );
        let opening = Opening {
            recorder: self.recordings.recorder.clone(),
            config_dir: self.config.config_dir.clone(),
            retention: self.settings.recording_retention(),
            kubeconfig: self.kubeconfig.merged.clone(),
            context: cluster,
            namespace: namespace.clone(),
            target,
        };
        let running = self.recordings.running.clone();
        let task = tokio::spawn(async move {
            let (recorder, identity, id) = match opening.start().await {
                Ok(started) => started,
                Err(error) => {
                    let _ = reply.send(Err(error));
                    return;
                }
            };
            let (stop, stopped) = oneshot::channel::<oneshot::Sender<()>>();
            {
                let mut running = running.lock().unwrap_or_else(|e| e.into_inner());
                if running.get(&id).is_some_and(|s| !s.is_closed()) {
                    // Recorded already, by a capture that is still running.
                    let _ = reply.send(Ok(id));
                    return;
                }
                running.insert(id, stop);
            }
            let _ = reply.send(Ok(id));
            let capture = Capture {
                id,
                identity,
                namespace,
                watched,
                recorder,
                clients,
                every: capture::SAMPLE_EVERY,
            };
            let done = Arc::new(Mutex::new(None));
            let asked = done.clone();
            let stop = async move {
                if let Ok(done) = stopped.await {
                    *asked.lock().unwrap_or_else(|e| e.into_inner()) = Some(done);
                }
            };
            capture::run(capture, feed, config, stop).await;
            running
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .remove(&id);
            if let Some(done) = done.lock().unwrap_or_else(|e| e.into_inner()).take() {
                let _ = done.send(());
            }
        });
        self.recordings.tasks.retain(|t| !t.is_finished());
        self.recordings.tasks.push(task);
    }

    /// Ends a running recording: answered once it has ended, with `false` if it was not running.
    pub(super) fn stop_recording(&mut self, id: RecordingId, reply: oneshot::Sender<bool>) {
        let Some(stop) = self.recordings.running().remove(&id) else {
            let _ = reply.send(false);
            return;
        };
        let (done, ended) = oneshot::channel();
        if stop.send(done).is_err() {
            let _ = reply.send(false);
            return;
        }
        tokio::spawn(async move {
            let _ = reply.send(ended.await.is_ok());
        });
    }

    /// What recording `id` holds from `from_ms` up to `to_ms`, at most `limit` rows of each kind.
    pub(super) fn read_recording(
        &self,
        id: RecordingId,
        (from_ms, to_ms, limit): (i64, i64, usize),
        reply: oneshot::Sender<Result<Contents, String>>,
    ) {
        let Some(recorder) = self.recordings.recorder.get().cloned() else {
            let _ = reply.send(Err(RecordingError::UnknownRecording.to_string()));
            return;
        };
        tokio::spawn(async move {
            let read = recorder.call(move |s| s.contents(id, from_ms, to_ms, limit));
            let _ = reply.send(match read.await {
                Ok(contents) => contents.map_err(|e| e.to_string()),
                Err(error) => Err(error.to_string()),
            });
        });
    }

    /// Asks the manager for the recording's client at every check, as [`Internal::RecordingClient`].
    fn recording_clients(&self, cluster: &str, pin: ContextPin) -> Clients {
        let internal = self.internal_tx.clone();
        let cluster = cluster.to_owned();
        Arc::new(move || {
            let (reply, answer) = oneshot::channel();
            let _ = internal.send(Internal::RecordingClient {
                cluster: cluster.clone(),
                pin: pin.clone(),
                reply,
            });
            async move { answer.await.unwrap_or(Err(Unavailable::Ended)) }.boxed()
        })
    }

    /// The client a recording of `cluster`, pinned to `pin`, reads with now. Starts nothing: a
    /// cluster with no connection is [`Unavailable::Disconnected`], however its credential signs
    /// in.
    pub(super) fn recording_client(
        &self,
        cluster: &str,
        pin: &ContextPin,
    ) -> Result<kube::Client, Unavailable> {
        if self.contexts.check(Pinned::Logs, cluster, pin).is_some() {
            return Err(Unavailable::Ended);
        }
        let Some(slot) = self.cluster(cluster) else {
            return Err(if self.contexts.removed(cluster) {
                Unavailable::Ended
            } else {
                Unavailable::Disconnected
            });
        };
        // As for a log session: only on the definition it was pinned to, and never while what
        // the context is can't be told.
        if self.paused(cluster)
            || slot.info.proxy_url.as_deref() != pin.proxy()
            || slot.info.server.as_deref() != pin.server()
        {
            return Err(Unavailable::Disconnected);
        }
        let slot_client = slot.client.as_ref().map(|clients| clients.read.clone());
        if self.active.as_deref() == Some(cluster)
            && let Some(client) = slot_client.clone()
        {
            return Ok(client);
        }
        if let Some((_, client)) = self.kept_read_client(cluster) {
            return Ok(client);
        }
        // A slot still connected in the background: its credential runs no program there.
        if let Some(client) = slot_client {
            return Ok(client);
        }
        Err(match self.keep_status(cluster) {
            KeepWatching::SignInNeeded => Unavailable::SignInNeeded,
            _ => Unavailable::Disconnected,
        })
    }
}

/// What starting a recording needs off the manager's loop.
struct Opening {
    recorder: Arc<OnceCell<Arc<Recorder>>>,
    config_dir: PathBuf,
    retention: crate::recordings::Retention,
    kubeconfig: Kubeconfig,
    context: String,
    namespace: String,
    target: RecordingTarget,
}

impl Opening {
    /// Opens the store if it is not open, works out the connection's identity, turns recording on
    /// for it and starts the recording.
    async fn start(self) -> Result<(Arc<Recorder>, ConnectionIdentity, RecordingId), String> {
        let Opening {
            recorder,
            config_dir,
            retention,
            kubeconfig,
            context,
            namespace,
            target,
        } = self;
        let recorder = recorder
            .get_or_try_init(|| {
                Recorder::open(config_dir.clone(), retention).map(|r| r.map(Arc::new))
            })
            .await
            .map_err(|e| e.to_string())?
            .clone();
        let identity = identity_of(config_dir, kubeconfig, context.clone())
            .await
            .ok_or_else(|| {
                format!("\"{context}\" can't be recorded: its connection can't be told apart")
            })?;
        let at = identity.clone();
        let started = recorder.call(move |s| {
            let now = Timestamp::now().as_millisecond();
            s.set_enabled(&at, &context, true, now)?;
            s.start(&at, &namespace, &target, now)
        });
        let id = started
            .await
            .map_err(|e| e.to_string())?
            .map_err(|e| e.to_string())?;
        Ok((recorder, identity, id))
    }
}

/// The identity of `context`'s whole connection definition, as kube's loader reads it. Reading it
/// runs no credential program. `None` when it can't be made: no key, or a certificate or key
/// named by file rather than held in the kubeconfig.
async fn identity_of(
    config_dir: PathBuf,
    kubeconfig: Kubeconfig,
    context: String,
) -> Option<ConnectionIdentity> {
    let options = KubeConfigOptions {
        context: Some(context.clone()),
        ..KubeConfigOptions::default()
    };
    let prepared = kube::Config::from_custom_kubeconfig(kubeconfig.clone(), &options)
        .await
        .ok()?;
    let keys = tokio::task::spawn_blocking(move || digest_key(&config_dir))
        .await
        .ok()??;
    ConnectionIdentity::of(&keys, &kubeconfig, &context, &prepared)
}

fn digest_key(config_dir: &Path) -> Option<DigestKey> {
    match load_or_make_key(config_dir, IDENTITY_KEY_FILE) {
        Ok(secret) => Some(DigestKey::with_secret(&secret)),
        Err(error) => {
            tracing::warn!(%error, "the recording identity key could not be read");
            None
        }
    }
}

/// The log subject and the objects whose events a recording of `target` keeps.
pub(super) fn subject_of(
    namespace: &str,
    target: &RecordingTarget,
) -> Option<(LogSubject, Watched)> {
    Some(match target {
        RecordingTarget::Workload { kind, name } => {
            let kind = [
                WorkloadKind::Deployment,
                WorkloadKind::StatefulSet,
                WorkloadKind::DaemonSet,
                WorkloadKind::ReplicaSet,
                WorkloadKind::Job,
            ]
            .into_iter()
            .find(|k| k.name() == kind)?;
            let subject = WorkloadTarget {
                namespace: namespace.to_owned(),
                pods: PodSet::Workload {
                    kind,
                    name: name.clone(),
                },
                container: None,
            };
            let watched = Watched::Workload {
                kind: kind.name().to_owned(),
                name: name.clone(),
            };
            (subject.into(), watched)
        }
        RecordingTarget::Pod { name } => {
            let subject = LogTarget {
                namespace: namespace.to_owned(),
                pod: name.clone(),
                container: None,
            };
            (subject.into(), Watched::Pod(name.clone()))
        }
        RecordingTarget::Selector { selector } => {
            let subject = WorkloadTarget {
                namespace: namespace.to_owned(),
                pods: PodSet::Selector(selector.clone()),
                container: None,
            };
            (subject.into(), Watched::Selector(selector.clone()))
        }
    })
}
