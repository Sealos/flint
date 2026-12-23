//! Recordings (ADR-0018): starting and stopping capture, and the client a recording reads with.
//!
//! A recording reads through a connection that already exists, never one of its own: the
//! selected cluster's, its keep-watching connection, or its slot's while it stays connected. Each
//! keeps the credential rules it was made under, so an exec plugin runs in the background only
//! where the keep-watching consent allows it (ADR-0012). Asking for a recording's client never
//! starts a connection: with none, the recording pauses and marks the gap.
//!
//! A recording belongs to the identity of the connection it started on, made from what that
//! connection was built with. Every client it is handed later must be of the same identity, or
//! the recording ends.
// module-tests: recordings_tests.rs

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use futures::FutureExt as _;
use k8s_openapi::api::core::v1::Pod;
use k8s_openapi::jiff::Timestamp;
use kube::{Api, Client};
use tokio::sync::{OnceCell, oneshot, watch};
use tokio::task::JoinHandle;

use super::recording_culprits as culprits;
use super::{ClusterManager, Internal};
use crate::connection::member::MemberState;
use crate::handle::{FailedNext, RecordingRead};
use crate::keep_watching::KeepWatching;
use crate::keyfile::{DigestKey, load_or_make_key, read_key};
use crate::logs::{
    self, KubeLogSource, KubePodSource, LineSource, LogError, LogOptions, LogSince, LogSubject,
    LogTarget, PodPin, PodSet, SessionConfig, SessionRead, WorkloadKind, WorkloadTarget,
};
use crate::recheck::{ContextPin, Pinned};
use crate::recordings::capture::{self, Capture, Clients, Logs, Unavailable, Watched};
use crate::recordings::trigger::{
    self, AutoRecorder, Culprit, Decision, Eligibility, MAX_AUTO_PODS, Trouble, troubles_of,
};
use crate::recordings::{
    Answer, AutoRecordings, ConnectionIdentity, Contents, Gap, GapReason, IdentityMaterial, Query,
    Reader, Recorder, RecordingError, RecordingId, RecordingLosses, RecordingTarget, Retention,
    RunningRecording, Store,
};

/// The key a recording's connection identity is made with.
const IDENTITY_KEY_FILE: &str = "recording-identity.key";
/// Lines a recording's feed may hold before they are taken: more than one reconnect releases at
/// once.
const BUFFER_LINES: usize = 10_000;
/// Bytes those lines may take, shared by a recording's feeds.
const BUFFER_BYTES: usize = 32 * 1024 * 1024;
/// Most containers of one pod recorded.
const MAX_CONTAINERS: usize = 16;
/// Most recordings running at once: each holds its feeds' buffers and its held lines.
pub(crate) const MAX_RECORDINGS: usize = 8;
/// Times a start waits for an ending recording of the same target before it gives up.
const START_TRIES: usize = 3;
/// How long quitting waits for the recordings to end and the store to close.
pub(crate) const CLOSE_WAIT: Duration = Duration::from_secs(5);
/// Most failed instances whose earlier logs a recording made by hand reads: each is a request of
/// its own. An automatic one reads at most its pod limit.
const MAX_EARLIER_LOGS: usize = 100;
/// How often automatic recording looks at the clusters that opted in.
pub(super) const AUTO_RECORD_EVERY: Duration = Duration::from_secs(15);

/// What a start answers: the recording, and whether this start made it.
type StartReply = oneshot::Sender<Result<(RecordingId, bool), String>>;

/// A running capture, or one ending.
pub(super) struct Entry {
    /// Asks the capture to end; taken once asked.
    pub(super) stop: Option<oneshot::Sender<()>>,
    /// Set once the capture has ended: whether the store recorded the end.
    pub(super) ended: watch::Receiver<Option<bool>>,
    /// What it records and the server it reads from, as published, and for
    /// [`crate::recordings::RecordingSummary::server`].
    pub(super) recording: RunningRecording,
    /// The uid of the object it records, once known: a pod's once found, a workload's when its
    /// start was read with it. A start read on another object of the same name is refused
    /// rather than answered with this recording.
    pub(super) object: PodPin,
}

/// What [`RecordingsShared::claim`] found.
pub(super) enum Claim {
    /// The recording runs already.
    Running,
    /// It is ending: wait for it.
    Ending(watch::Receiver<Option<bool>>),
    /// As many recordings as may run are running.
    Full,
    /// It is the caller's to run: the entry waits for stop, and is told when it ended.
    New(oneshot::Receiver<()>, watch::Sender<Option<bool>>),
}

/// The recorder, opened on first use, and the captures running. Shared with the core's handle,
/// which closes them on quit ([`Self::close`]).
#[derive(Clone, Default)]
pub(crate) struct RecordingsShared {
    recorder: Arc<OnceCell<Arc<Recorder>>>,
    running: Arc<Mutex<HashMap<RecordingId, Entry>>>,
    /// The running recordings, published whenever one starts or ends, from any cause.
    published: Published,
    /// Recordings this process ran whose end the store did not take (it was full, or failed):
    /// still open in the file, though nothing records them. Listed as interrupted, never as
    /// running.
    unstored: Arc<Mutex<HashSet<RecordingId>>>,
    /// Counts the changes to what recordings did not capture ([`Recorder::open_telling`]).
    losses: Arc<watch::Sender<RecordingLosses>>,
    /// How automatic recording stands, published after every pass and every start.
    auto: Arc<watch::Sender<AutoRecordings>>,
}

/// The running recordings as last published, oldest first.
#[derive(Clone)]
struct Published(Arc<watch::Sender<Arc<[RunningRecording]>>>);

impl Default for Published {
    fn default() -> Self {
        Published(Arc::new(watch::channel(Arc::from(Vec::new())).0))
    }
}

#[derive(Default)]
pub(super) struct Recordings {
    shared: RecordingsShared,
    tasks: Vec<JoinHandle<()>>,
    /// Automatic recording on trouble ([`trigger`]).
    auto: AutoRecorder,
    /// Whether automatic recording has anything to look at: the ticker waits while it has not.
    auto_wanted: Option<watch::Sender<bool>>,
}

impl RecordingsShared {
    pub(super) fn running(&self) -> std::sync::MutexGuard<'_, HashMap<RecordingId, Entry>> {
        self.running.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Ends, in `store`, the recordings whose end it could not take before
    /// ([`Self::unstored`]), at the last each stored, and forgets them. Only those that no
    /// capture runs: one claimed since is never ended. Runs on the recorder's thread, before a
    /// start, a Stop of what runs nowhere, and a delete, so no start is given such a row back
    /// and Delete finds it ended. A failure leaves them to try again; a start must not go on
    /// after one ([`Self::start_row`]).
    pub(super) fn end_unstored(
        &self,
        store: &mut crate::recordings::Store,
    ) -> Result<(), crate::recordings::RecordingError> {
        let ids: Vec<RecordingId> = {
            let running = self.running();
            self.unstored()
                .iter()
                .filter(|id| !running.contains_key(id))
                .copied()
                .collect()
        };
        match store.end_unstored(&ids) {
            Ok(()) => {
                let mut left = self.unstored();
                for id in &ids {
                    left.remove(id);
                }
                Ok(())
            }
            Err(error) => {
                tracing::debug!(%error, "a recording's end is still not stored");
                Err(error)
            }
        }
    }

    /// Starts a recording's row in `store`, on the recorder's thread. A row left open by an end
    /// not stored is ended first, and if that fails nothing starts: the start could otherwise
    /// be given that row back and go on with what it recorded, maybe of a replaced object.
    pub(super) fn start_row(
        &self,
        store: &mut crate::recordings::Store,
        at: &ConnectionIdentity,
        context: &str,
        namespace: &str,
        target: &RecordingTarget,
        now_ms: i64,
    ) -> Result<RecordingId, crate::recordings::RecordingError> {
        self.end_unstored(store)?;
        store.set_enabled(at, context, true, now_ms)?;
        store.start(at, namespace, target, now_ms)
    }

    /// Starts a recording's row in `store` ([`Self::start_row`]) and claims its place in the
    /// running map ([`Self::claim`]), both on the recorder's thread, so no other start comes
    /// between them. A start refused because as many recordings as may run are running leaves
    /// no row: the one it opened is ended and deleted, or, if its end can't be stored, left to
    /// [`Self::end_unstored`]. That row is always new: every other
    /// open row of this store is running, and an unstored one was ended first.
    pub(super) fn start_claim(
        &self,
        store: &mut crate::recordings::Store,
        start: &Starting,
        now_ms: i64,
    ) -> Result<(RecordingId, Claim), crate::recordings::RecordingError> {
        let id = self.start_row(
            store,
            &start.identity,
            &start.recording.context,
            &start.recording.namespace,
            &start.recording.target,
            now_ms,
        )?;
        let recording = RunningRecording {
            id,
            object: start.object.get().cloned().flatten(),
            ..start.recording.clone()
        };
        let claim = self.claim(recording, &start.object);
        if matches!(claim, Claim::Full) {
            // A row whose end the store did not take is left as one whose end is not stored:
            // listed as interrupted, and ended before the next start, so none is given it back.
            match store.stop(id, now_ms) {
                Ok(()) => {
                    if let Err(error) = store.delete(id) {
                        tracing::debug!(%error, "a recording refused for capacity kept its row");
                    }
                }
                Err(error) => {
                    tracing::debug!(%error, "a recording refused for capacity was not ended");
                    self.unstored().insert(id);
                }
            }
        }
        Ok((id, claim))
    }

    pub(super) fn unstored(&self) -> std::sync::MutexGuard<'_, HashSet<RecordingId>> {
        self.unstored.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// The running recordings, as they change: one starting or ending, from any cause (a Stop,
    /// its workload replaced, its context changed, an automatic recording), is sent at once.
    pub(crate) fn watch(&self) -> watch::Receiver<Arc<[RunningRecording]>> {
        self.published.0.subscribe()
    }

    /// How automatic recording stands, as it changes: how many run, and what fails now and is
    /// not recorded.
    pub(crate) fn watch_auto(&self) -> watch::Receiver<AutoRecordings> {
        self.auto.subscribe()
    }

    /// What the recordings did not capture, as it changes, and which of them are full.
    pub(crate) fn watch_losses(&self) -> watch::Receiver<RecordingLosses> {
        self.losses.subscribe()
    }

    fn publish_auto(&self, now: AutoRecordings) {
        self.auto.send_if_modified(|published| {
            let changed = *published != now;
            if changed {
                *published = now;
            }
            changed
        });
    }

    /// Publishes since when and why running recording `id` is paused, or that it goes on.
    fn set_paused(&self, id: RecordingId, reason: Option<Gap>) {
        let mut running = self.running();
        if let Some(entry) = running.get_mut(&id) {
            entry.recording.paused = reason;
            self.publish(&running);
        }
    }

    /// Publishes `running`, if it changed.
    fn publish(&self, running: &HashMap<RecordingId, Entry>) {
        let mut now: Vec<RunningRecording> =
            running.values().map(|e| e.recording.clone()).collect();
        now.sort_by_key(|r| r.id);
        self.published.0.send_if_modified(|published| {
            let changed = **published != *now;
            if changed {
                *published = Arc::from(now);
            }
            changed
        });
    }

    /// The recorder, opening the store in `config_dir` if it is not open.
    pub(super) async fn recorder(
        &self,
        config_dir: PathBuf,
        retention: Retention,
    ) -> Result<Arc<Recorder>, String> {
        self.recorder
            .get_or_try_init(|| {
                Recorder::open_telling(config_dir, retention, self.losses.clone())
                    .map(|r| r.map(Arc::new))
            })
            .await
            .cloned()
            .map_err(|e| e.to_string())
    }

    /// Answers `query`: through this process's store when it has opened one, else through a
    /// read-only connection, which never ends or changes what another Flint process records
    /// in the same file. A store never made stays unmade. A list names the server of every
    /// recording made on one of `connections`.
    pub(super) async fn query(
        &self,
        config_dir: PathBuf,
        query: Query,
        connections: Vec<(IdentityMaterial, String)>,
    ) -> Result<Answer, String> {
        if let Some(recorder) = self.recorder.get() {
            let ask = move |s: &mut Store| {
                let mut answer = s.query(query)?;
                s.name_servers(&mut answer, &identities(&config_dir, &connections))?;
                Ok::<_, RecordingError>(answer)
            };
            let answer = match recorder.call(ask).await {
                Ok(answer) => answer.map_err(|e| e.to_string()),
                Err(error) => Err(error.to_string()),
            };
            return answer.map(|answer| self.with_servers(answer));
        }
        tokio::task::spawn_blocking(move || match Reader::open(&config_dir)? {
            Some(reader) => {
                let mut answer = reader.query(query)?;
                reader.name_servers(&mut answer, &identities(&config_dir, &connections))?;
                Ok(answer)
            }
            None => Answer::without_store(&query),
        })
        .await
        .map_err(|e| e.to_string())?
        .map_err(|e| e.to_string())
    }

    /// `answer`, with the server each listed recording running here reads from.
    pub(super) fn with_servers(&self, mut answer: Answer) -> Answer {
        if let Answer::List(listed) = &mut answer {
            let running = self.running();
            let unstored = self.unstored();
            for summary in listed.iter_mut().filter(|s| s.ended_ms.is_none()) {
                // Its capture ended here, but the store kept it open: nothing records it.
                if !running.contains_key(&summary.id) && unstored.contains(&summary.id) {
                    summary.abandoned = true;
                }
                let entry = running.get(&summary.id);
                if let Some(entry) = entry {
                    summary.server = Some(entry.recording.server.clone());
                    // A pause the store could not take is told all the same.
                    if let Some(gap) = entry.recording.paused
                        && !summary.paused
                    {
                        summary.paused = true;
                        summary.uncaptured.open_gap = Some(gap);
                    }
                }
                summary.object = entry.and_then(|e| e.object.get().cloned().flatten());
            }
        }
        answer
    }

    /// Runs `capture` as recording `id`, whose entry is in the running map, and removes the entry
    /// once it ended.
    pub(super) async fn run(
        &self,
        id: RecordingId,
        capture: Capture,
        logs: Vec<Logs>,
        stopped: oneshot::Receiver<()>,
        ended: watch::Sender<Option<bool>>,
    ) {
        // Only a Stop that was sent stores an end as stopped. A sender dropped without one
        // means the core went away: the recording ends as interrupted.
        let stop = async move {
            match stopped.await {
                Ok(()) => capture::Ending::Stop,
                Err(_) => capture::Ending::Gone,
            }
        };
        let stored = capture::run(capture, logs, stop).await;
        if !stored {
            self.unstored().insert(id);
        }
        {
            let mut running = self.running();
            running.remove(&id);
            self.publish(&running);
        }
        let _ = ended.send(Some(stored));
    }

    /// Takes `recording`'s place in the running map, if it has none and there is room, and
    /// publishes it.
    pub(super) fn claim(&self, recording: RunningRecording, object: &PodPin) -> Claim {
        let id = recording.id;
        let mut running = self.running();
        match running.get(&id) {
            Some(entry) if entry.stop.is_some() => Claim::Running,
            Some(entry) => Claim::Ending(entry.ended.clone()),
            None if running.len() >= MAX_RECORDINGS => Claim::Full,
            None => {
                let (stop, stopped) = oneshot::channel();
                let (ended, ended_rx) = watch::channel(None);
                running.insert(
                    id,
                    Entry {
                        stop: Some(stop),
                        ended: ended_rx,
                        recording,
                        object: object.clone(),
                    },
                );
                self.publish(&running);
                Claim::New(stopped, ended)
            }
        }
    }

    /// Ends every running recording, waiting for each to be stored, then closes the store. For
    /// quitting: nothing starts after.
    pub(crate) async fn close(&self) {
        let waits: Vec<_> = self
            .running()
            .values_mut()
            .map(|entry| {
                if let Some(stop) = entry.stop.take() {
                    let _ = stop.send(());
                }
                entry.ended.clone()
            })
            .collect();
        for mut ended in waits {
            let _ = ended.wait_for(Option::is_some).await;
        }
        if let Some(recorder) = self.recorder.get()
            && let Err(error) = recorder.shutdown().await
        {
            tracing::warn!(%error, "the recordings could not all be saved");
        }
    }
}

impl ClusterManager {
    /// The recordings, for the core's handle to close on quit.
    pub(crate) fn recordings_shared(&self) -> RecordingsShared {
        self.recordings.shared.clone()
    }

    /// Starts recording `target` in `namespace` on `cluster`, from now on, and turns recording
    /// on for the identity of the cluster's current connection. Answers with the recording,
    /// which is the running one if `target` is recorded already. Needs a connection: starting
    /// one is not a recording's to do. Refused unless `cluster` is still on what `read` says and
    /// the object still has its uid.
    pub(super) fn start_recording(
        &mut self,
        cluster: String,
        read: RecordingRead,
        namespace: String,
        target: RecordingTarget,
        reply: oneshot::Sender<Result<RecordingId, String>>,
    ) {
        if let Some(why) = self
            .recording_read_changed(&cluster, &read)
            .or_else(|| read_uid_missing(&target, read.uid.as_deref()))
        {
            let _ = reply.send(Err(why));
            return;
        }
        let (started, answer) = oneshot::channel();
        let now = Timestamp::now();
        let reading = Reading {
            since: now,
            max_pods: usize::MAX,
            previous: Vec::new(),
        };
        let object = Expected {
            uid: read.uid,
            must_bind: true,
        };
        self.begin_recording(cluster, namespace, target, (reading, object), started);
        tokio::spawn(async move {
            let answer = answer
                .await
                .unwrap_or_else(|_| Err("the recording ended".into()));
            let _ = reply.send(answer.map(|(id, _)| id));
        });
    }

    /// Starts recording what automatic recording told as failing and not recorded
    /// ([`crate::recordings::Unrecorded`]), as a recording made by hand: without its pod limit,
    /// and never ended by it. As an automatic start it reads the lead-up and the failed
    /// instances' logs, and is bound to the object found under the name now. Refused unless it is
    /// still told, on the same connection definition, and when that object can't be read.
    pub(super) fn record_unrecorded(
        &mut self,
        cluster: String,
        definition: u64,
        namespace: String,
        target: RecordingTarget,
        reply: oneshot::Sender<Result<RecordingId, String>>,
    ) {
        let on = Eligibility::Recording { definition };
        let culprits = (self.recordings.auto)
            .culprits_of_unrecorded(&cluster, definition, &namespace, &target)
            .filter(|_| self.auto_eligibility(&cluster) == on);
        let Some(previous) = culprits else {
            let _ = reply.send(Err(
                "it recovered, is recorded by now, or its cluster changed".into(),
            ));
            return;
        };
        let reading = Reading {
            since: lead_up(),
            max_pods: usize::MAX,
            previous,
        };
        let (started, answer) = oneshot::channel();
        // Never by name alone: it could then follow a replacement that takes the name.
        let object = Expected {
            uid: None,
            must_bind: true,
        };
        self.begin_recording(cluster, namespace, target, (reading, object), started);
        tokio::spawn(async move {
            let answer = answer
                .await
                .unwrap_or_else(|_| Err("the recording ended".into()));
            let _ = reply.send(answer.map(|(id, _)| id));
        });
    }

    /// Why `cluster` is no longer on what `read` says the caller read its target on, if so: its
    /// server, its confirmed definition (which another route moves too) and its whole
    /// definition, so a start on a context that moved, or that another user, token, exec plugin
    /// or TLS setting changed, records nothing.
    fn recording_read_changed(&self, cluster: &str, read: &RecordingRead) -> Option<String> {
        self.read_changed(cluster, &read.server, read.definition, read.fingerprint)
    }

    /// Why `cluster` is no longer on `server`, the confirmed `definition` and the whole
    /// definition `fingerprint` something was read on, if it is not ([`Self::recording_read_changed`]).
    pub(super) fn read_changed(
        &self,
        cluster: &str,
        server: &str,
        definition: u64,
        fingerprint: u64,
    ) -> Option<String> {
        let Some(slot) = self.cluster(cluster) else {
            return Some(format!("cluster \"{cluster}\" no longer exists"));
        };
        let now = slot.info.server.as_deref();
        let same = now == Some(server)
            && self.contexts.shown(cluster, now).definition == definition
            && slot.fingerprint == Some(fingerprint);
        (!same).then(|| format!("\"{cluster}\" changed since this was read. Try again."))
    }

    /// [`Self::start_recording`], reading as `reading` says, answering whether this start made
    /// the recording or found it running.
    fn begin_recording(
        &mut self,
        cluster: String,
        namespace: String,
        target: RecordingTarget,
        (mut reading, mut expected): (Reading, Expected),
        reply: StartReply,
    ) {
        if let Err(error) = check_target(&namespace, &target) {
            let _ = reply.send(Err(error));
            return;
        }
        let Some((mut subject, mut watched)) = subject_of(&namespace, &target) else {
            let _ = reply.send(Err(
                "only workloads, pods and label selectors can be recorded".into(),
            ));
            return;
        };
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
        let pin = self.session_pin(&cluster);
        let (client, material) = match self.recording_connection(&cluster, &pin) {
            Ok((client, Some(material))) => (client, material),
            Ok((_, None)) => {
                let _ = reply.send(Err(format!(
                    "\"{cluster}\" can't be recorded: its connection can't be told apart"
                )));
                return;
            }
            Err(_) => {
                let _ = reply.send(Err(format!(
                    "\"{cluster}\" can't be recorded while it is not connected"
                )));
                return;
            }
        };
        let opening = Opening {
            shared: self.recordings.shared.clone(),
            config_dir: self.config.config_dir.clone(),
            retention: self.settings.recording_retention(),
            material,
            context: cluster.clone(),
            server: self
                .cluster(&cluster)
                .and_then(|slot| slot.info.server.clone())
                .unwrap_or_default(),
            namespace: namespace.clone(),
            target,
            object: PodPin::default(),
        };
        let asking = Asking {
            internal: self.internal_tx.clone(),
            cluster,
            pin,
        };
        let routes = self.route_changes.subscribe();
        let shared = self.recordings.shared.clone();
        let paused = self.internal_tx.clone();
        let task = tokio::spawn(async move {
            // A pod's containers are read first: each is a stream of its own. The object a start
            // was read on must still be there under its uid.
            let mut opening = opening;
            let pod_pin = PodPin::default();
            let containers = match &mut subject {
                LogSubject::Pod(target) => match containers_of(client.clone(), target).await {
                    Ok((containers, uid)) => match expected.pod(&target.pod, uid, &pod_pin) {
                        Ok(()) => containers,
                        Err(error) => {
                            let _ = reply.send(Err(error));
                            return;
                        }
                    },
                    Err(error) => {
                        let _ = reply.send(Err(error));
                        return;
                    }
                },
                LogSubject::Workload(target) => {
                    if let Err(error) = expected.workload(client.clone(), target).await {
                        let _ = reply.send(Err(error));
                        return;
                    }
                    Vec::new()
                }
            };
            // What the recording is bound to: the pod's uid as its feeds find it, or the
            // workload's as read, which the capture checks at every sample.
            opening.object = match &subject {
                LogSubject::Pod(_) => pod_pin.clone(),
                LogSubject::Workload(_) => {
                    let object = PodPin::default();
                    if let Some(uid) = &expected.uid {
                        let _ = object.set(Some(uid.clone()));
                    }
                    object
                }
            };
            if let Watched::Workload { uid, .. } = &mut watched {
                uid.clone_from(&expected.uid);
            }
            // Only the bound object's own failed instances, and of those as many as one recording
            // reads. The timeline says how many are left out.
            let failed = reading.previous.len();
            if let Some(uid) = &expected.uid {
                let culprits = std::mem::take(&mut reading.previous);
                reading.previous = own_culprits(client, &subject, &watched, uid, culprits).await;
            }
            reading.previous.truncate(match reading.max_pods {
                usize::MAX => MAX_EARLIER_LOGS,
                pods => pods,
            });
            let earlier_left_out = failed - reading.previous.len();
            let (opened, id, stopped, ended) = match opening.start().await {
                Ok(Started::New(opened, id, stopped, ended)) => (opened, id, stopped, ended),
                Ok(Started::Running(id)) => {
                    let _ = reply.send(expected.same_object(&shared, id).map(|()| (id, false)));
                    return;
                }
                Err(error) => {
                    let _ = reply.send(Err(error));
                    return;
                }
            };
            let _ = reply.send(Ok((id, true)));
            let clients = asking.clients(opened.keys, opened.identity.clone());
            let max_pods = reading.max_pods;
            // A pod's container feeds and its events and usage all follow one uid: the one the
            // start was read on, when it says.
            let logs = feeds(&subject, &containers, &clients, &routes, &reading, &pod_pin);
            let capture = Capture {
                id,
                identity: opened.identity,
                namespace,
                watched,
                recorder: opened.recorder,
                clients,
                every: capture::SAMPLE_EVERY,
                max_pods,
                pod_pin,
                earlier_left_out,
                told: Default::default(),
                on_pause: {
                    let shared = shared.clone();
                    Arc::new(move |reason| {
                        shared.set_paused(id, reason);
                        if reason.is_some_and(|gap| gap.reason == GapReason::SignInNeeded) {
                            let _ = paused.send(Internal::RecordingNeedsSignIn(id));
                        }
                    })
                },
            };
            shared.run(id, capture, logs, stopped, ended).await;
        });
        self.recordings.tasks.retain(|t| !t.is_finished());
        self.recordings.tasks.push(task);
    }

    /// Ends a running recording: answered once it has ended, with whether the store recorded
    /// the end; `false` if it was not running.
    pub(super) fn stop_recording(&mut self, id: RecordingId, reply: oneshot::Sender<bool>) {
        let ended = {
            let mut running = self.recordings.shared.running();
            let Some(entry) = running.get_mut(&id) else {
                // Not running here: a row a Flint that is gone left open is ended now, so it
                // lists as ended and can be deleted. Another Flint's live one goes on.
                // So is one of this Flint's whose end the store could not take then.
                let shared = self.recordings.shared.clone();
                let config_dir = self.config.config_dir.clone();
                let retention = self.settings.recording_retention();
                tokio::spawn(async move {
                    if let Ok(recorder) = shared.recorder(config_dir, retention).await {
                        let _ = recorder
                            .call(move |store| {
                                // Tried again at the next write if it fails.
                                let _ = shared.end_unstored(store);
                                store.end_abandoned()
                            })
                            .await;
                    }
                    let _ = reply.send(false);
                });
                return;
            };
            if let Some(stop) = entry.stop.take() {
                let _ = stop.send(());
            }
            entry.ended.clone()
        };
        tokio::spawn(async move {
            let mut ended = ended;
            let stored = ended.wait_for(Option::is_some).await.ok().and_then(|v| *v);
            let _ = reply.send(stored.unwrap_or(false));
        });
    }

    /// Stars or unstars recording `id` in the store, opening it if this run has not.
    pub(super) fn star_recording(
        &self,
        id: RecordingId,
        starred: bool,
        reply: oneshot::Sender<Result<(), String>>,
    ) {
        let shared = self.recordings.shared.clone();
        let config_dir = self.config.config_dir.clone();
        let retention = self.settings.recording_retention();
        tokio::spawn(async move {
            let done = async {
                let recorder = shared.recorder(config_dir, retention).await?;
                recorder
                    .call(move |store| store.set_starred(id, starred))
                    .await
                    .map_err(|e| e.to_string())?
                    .map_err(|e| e.to_string())
            };
            let _ = reply.send(done.await);
        });
    }

    /// Deletes recording `id` and its rows from the store; refused while it runs or is ending,
    /// as its capture still writes to it.
    pub(super) fn delete_recording(
        &self,
        id: RecordingId,
        reply: oneshot::Sender<Result<(), String>>,
    ) {
        if self.recordings.shared.running().contains_key(&id) {
            let _ = reply.send(Err(
                "it is still recording: stop it before deleting it".to_owned()
            ));
            return;
        }
        let shared = self.recordings.shared.clone();
        let config_dir = self.config.config_dir.clone();
        let retention = self.settings.recording_retention();
        tokio::spawn(async move {
            let done = async {
                let recorder = shared.recorder(config_dir, retention).await?;
                recorder
                    .call(move |store| {
                        // Deleted with its rows either way.
                        let _ = shared.end_unstored(store);
                        store.delete(id)
                    })
                    .await
                    .map_err(|e| e.to_string())?
                    .map_err(|e| e.to_string())
            };
            let _ = reply.send(done.await);
        });
    }

    /// What recording `id` holds from `from_ms` up to `to_ms`, at most `limit` rows of each kind.
    /// Recordings of an earlier run can be read before any recording starts in this one.
    pub(super) fn read_recording(
        &self,
        id: RecordingId,
        (from_ms, to_ms, limit): (i64, i64, usize),
        reply: oneshot::Sender<Result<Contents, String>>,
    ) {
        let shared = self.recordings.shared.clone();
        let config_dir = self.config.config_dir.clone();
        tokio::spawn(async move {
            let query = Query::Contents {
                id,
                from_ms,
                to_ms,
                limit,
            };
            let _ = reply.send(match shared.query(config_dir, query, Vec::new()).await {
                Ok(Answer::Contents(contents)) => Ok(contents),
                Ok(_) => Err("the store answered another question".to_owned()),
                Err(error) => Err(error),
            });
        });
    }

    /// Answers `query` from the store, reading only ([`RecordingsShared::query`]).
    pub(super) fn query_recordings(
        &self,
        query: Query,
        reply: oneshot::Sender<Result<Answer, String>>,
    ) {
        let shared = self.recordings.shared.clone();
        let config_dir = self.config.config_dir.clone();
        let connections = match query {
            Query::List => self.recordable_connections(),
            _ => Vec::new(),
        };
        tokio::spawn(async move {
            let _ = reply.send(shared.query(config_dir, query, connections).await);
        });
    }

    /// What each cluster a recording could start on now is connected with, and its server.
    /// Connects nothing.
    fn recordable_connections(&self) -> Vec<(IdentityMaterial, String)> {
        self.clusters
            .iter()
            .filter_map(|slot| {
                let (cluster, server) = (&slot.info.name, slot.info.server.as_deref()?);
                if !self.contexts.shown(cluster, Some(server)).confirmed {
                    return None;
                }
                let pin = self.session_pin(cluster);
                let (_, material) = self.recording_client(cluster, &pin).ok()?;
                Some((material, server.to_owned()))
            })
            .collect()
    }

    /// Starts the ticker that asks for [`Self::sync_auto_recordings`] every
    /// [`AUTO_RECORD_EVERY`] while automatic recording has anything to look at.
    pub(super) fn start_auto_ticker(&mut self) {
        let (wanted_tx, mut wanted) = watch::channel(false);
        self.recordings.auto_wanted = Some(wanted_tx);
        let internal = self.internal_tx.clone();
        tokio::spawn(async move {
            loop {
                if wanted.wait_for(|on| *on).await.is_err() {
                    return;
                }
                tokio::time::sleep(AUTO_RECORD_EVERY).await;
                if internal.send(Internal::AutoRecordTick).is_err() {
                    return;
                }
            }
        });
    }

    /// Tells the ticker whether a cluster opted in or an automatic recording is tracked.
    pub(super) fn sync_auto_ticker(&self) {
        let wanted =
            !self.settings.auto_record_clusters.is_empty() || !self.recordings.auto.is_idle();
        if let Some(sender) = &self.recordings.auto_wanted {
            sender.send_if_modified(|on| std::mem::replace(on, wanted) != wanted);
        }
    }

    /// One pass of automatic recording over every cluster that opted in or has a recording
    /// tracked: starts and stops what [`AutoRecorder`] decides. Reads only.
    pub(super) fn sync_auto_recordings(&mut self) {
        let now = Instant::now();
        let mut clusters: Vec<String> = self.recordings.auto.clusters();
        for entry in &self.settings.auto_record_clusters {
            if !clusters.contains(&entry.context) {
                clusters.push(entry.context.clone());
            }
        }
        let mut decisions = Vec::new();
        for cluster in clusters {
            let eligibility = self.auto_eligibility(&cluster);
            let troubles = self.auto_troubles(&cluster);
            let running = self.recordings.shared.running();
            let alive = |id: RecordingId| running.get(&id).is_some_and(|e| e.stop.is_some());
            decisions.extend(self.recordings.auto.observe(
                &cluster,
                eligibility,
                troubles.as_ref(),
                alive,
                now,
            ));
        }
        for decision in decisions {
            match decision {
                Decision::Start {
                    cluster,
                    trouble,
                    token,
                    culprits,
                } => self.start_auto(cluster, trouble, token, culprits),
                Decision::Stop { id, .. } => {
                    let (reply, _) = oneshot::channel();
                    self.stop_recording(id, reply);
                }
            }
        }
        self.publish_auto();
    }

    fn publish_auto(&self) {
        let now = self.recordings.auto.recordings();
        self.recordings.shared.publish_auto(now);
    }

    /// Whether `cluster`'s trouble may be recorded now: opted in at the exact server it is
    /// reached at (proxy included), and kept watching. A pause or a wait for a sign-in holds.
    fn auto_eligibility(&self, cluster: &str) -> Eligibility {
        let Some(slot) = self.cluster(cluster) else {
            // Missing from a load that could not read every file says nothing about it.
            return if self.contexts.removed(cluster) {
                Eligibility::Off
            } else {
                Eligibility::Hold
            };
        };
        let grant = slot.info.grant_server();
        if !self.settings.auto_record(cluster, grant.as_deref()) {
            return Eligibility::Off;
        }
        match (self.keep_status(cluster), slot.fingerprint) {
            (KeepWatching::Watching, Some(definition)) => Eligibility::Recording { definition },
            (KeepWatching::Watching | KeepWatching::Paused | KeepWatching::SignInNeeded, _) => {
                Eligibility::Hold
            }
            (KeepWatching::Off | KeepWatching::NeedsConfirming, _) => Eligibility::Off,
        }
    }

    /// The workloads in trouble on `cluster` by its feed now, if its feed is of the slot as it
    /// is, still runs and could read the cluster.
    fn auto_troubles(&self, cluster: &str) -> Option<trigger::Troubles> {
        let slot = self.cluster(cluster)?;
        let feed = self
            .telemetry
            .get(cluster)
            .filter(|feed| !feed.stopped && feed.generation == slot.generation)
            // Values carried from an earlier feed observe nothing now: a handover is unobserved
            // time, neither a trouble nor a recovery.
            .filter(|feed| !feed.carried)?;
        let snapshot = &feed.snapshot;
        match snapshot.availability {
            crate::telemetry::Availability::Checked | crate::telemetry::Availability::Partial => {
                Some(troubles_of(
                    &snapshot.problems,
                    &snapshot.unchecked,
                    Timestamp::now(),
                ))
            }
            _ => None,
        }
    }

    /// Starts recording `trouble` on `cluster`, at most [`MAX_AUTO_PODS`] pods and the failed
    /// instances of `culprits`, and reports back as [`Internal::AutoRecordingStarted`].
    fn start_auto(
        &mut self,
        cluster: String,
        trouble: Trouble,
        token: u64,
        culprits: Vec<Culprit>,
    ) {
        let (reply, answer) = oneshot::channel();
        let internal = self.internal_tx.clone();
        let (namespace, target) = (trouble.namespace.clone(), trouble.target());
        let reading = Reading {
            since: lead_up(),
            max_pods: MAX_AUTO_PODS,
            previous: culprits,
        };
        let expected = Expected {
            uid: None,
            must_bind: false,
        };
        self.begin_recording(
            cluster.clone(),
            namespace,
            target,
            (reading, expected),
            reply,
        );
        tokio::spawn(async move {
            let result = answer
                .await
                .unwrap_or_else(|_| Err("the recording ended".into()));
            let _ = internal.send(Internal::AutoRecordingStarted {
                cluster,
                trouble,
                token,
                result,
            });
        });
    }

    /// The answer to an automatic start: a new recording is announced, once.
    pub(super) fn auto_recording_started(
        &mut self,
        cluster: String,
        trouble: Trouble,
        token: u64,
        result: Result<(RecordingId, bool), String>,
    ) {
        if let Err(error) = &result {
            tracing::info!(%error, "an automatic recording did not start");
        }
        let new = match &result {
            Ok((id, true)) => Some(*id),
            _ => None,
        };
        // Turned off or no longer watched while it started: the trigger forgets the cluster now,
        // rather than at the next pass, so the new recording is not kept. A pause only holds.
        if matches!(self.auto_eligibility(&cluster), Eligibility::Off) {
            let none = |_: RecordingId| false;
            let stops = (self.recordings.auto).observe(
                &cluster,
                Eligibility::Off,
                None,
                none,
                Instant::now(),
            );
            for stop in stops {
                if let Decision::Stop { id, .. } = stop {
                    let (reply, _) = oneshot::channel();
                    self.stop_recording(id, reply);
                }
            }
        }
        self.recordings
            .auto
            .started(&cluster, &trouble, token, result, Instant::now());
        self.publish_auto();
        let Some(id) = new else {
            return;
        };
        if !self.recordings.auto.owns(&cluster, id) {
            // Turned off, or no longer watched, while it started: it is not to run.
            let (reply, _) = oneshot::channel();
            self.stop_recording(id, reply);
            return;
        }
        self.emit(crate::handle::Event::RecordingStarted(Arc::new(
            crate::handle::AutoRecording {
                cluster,
                namespace: trouble.namespace.clone(),
                target: trouble.target(),
                id,
                news: crate::handle::RecordingNews::Started,
            },
        )));
    }

    /// Announces that recording `id` waits for a sign-in, if it still runs. It asks for none.
    pub(super) fn recording_needs_sign_in(&self, id: RecordingId) {
        let recording = match self.recordings.shared.running().get(&id) {
            Some(entry) => entry.recording.clone(),
            None => return,
        };
        self.emit(crate::handle::Event::RecordingStarted(Arc::new(
            crate::handle::AutoRecording {
                cluster: recording.context,
                namespace: recording.namespace,
                target: recording.target,
                id,
                news: crate::handle::RecordingNews::SignInNeeded,
            },
        )));
    }

    /// The client a recording of `cluster`, pinned to `pin`, reads with now, and what its
    /// connection was made with. Starts nothing: a cluster with no connection is
    /// [`Unavailable::Disconnected`], however its credential signs in. So is one whose identity
    /// can't be told: it serves no recording, which waits for a connection that does.
    pub(super) fn recording_client(
        &self,
        cluster: &str,
        pin: &ContextPin,
    ) -> Result<(Client, IdentityMaterial), Unavailable> {
        match self.recording_connection(cluster, pin)? {
            (client, Some(material)) => Ok((client, material)),
            // Nothing is read through it, so the recording only waits.
            (_, None) => Err(Unavailable::Disconnected),
        }
    }

    fn recording_connection(
        &self,
        cluster: &str,
        pin: &ContextPin,
    ) -> Result<(Client, Option<IdentityMaterial>), Unavailable> {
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
        // As for a log session: only on the endpoints it was pinned to, and never while what
        // the context is can't be told.
        if self.paused(cluster)
            || slot.info.proxy_url.as_deref() != pin.proxy()
            || slot.info.server.as_deref() != pin.server()
        {
            return Err(Unavailable::Disconnected);
        }
        // Unlike a log session, only on the whole definition it was pinned to: a changed user
        // or TLS setting on the same server is another connection.
        if pin.definition().is_none() || slot.fingerprint != pin.definition() {
            return Err(Unavailable::Ended);
        }
        let slot_client = slot
            .client
            .as_ref()
            .map(|clients| (clients.read.clone(), clients.identity));
        if self.active.as_deref() == Some(cluster)
            && let Some(client) = slot_client.clone()
        {
            return Ok(client);
        }
        if let Some(client) = self.kept_recording_client(cluster) {
            return Ok(client);
        }
        // A slot still connected in the background: its credential runs no program there.
        if let Some(client) = slot_client {
            return Ok(client);
        }
        Err(if self.waits_for_a_person(cluster) {
            Unavailable::SignInNeeded
        } else {
            Unavailable::Disconnected
        })
    }

    /// Whether only a person's sign-in connects `cluster` again, as its card or the set view says:
    /// one kept watching without, or no longer with, a background sign-in, or a member whose
    /// sign-in ran out. Tells only why; it signs in to nothing.
    fn waits_for_a_person(&self, cluster: &str) -> bool {
        let member = self.members.get(cluster).map(|member| member.state());
        matches!(
            self.keep_status(cluster),
            KeepWatching::SignInNeeded | KeepWatching::NeedsConfirming
        ) || match member {
            Some(MemberState::SignInNeeded { .. }) => true,
            Some(MemberState::Failed { .. }) => self.failed_next(cluster) == FailedNext::SignIn,
            _ => false,
        }
    }
}

/// From when a recording of trouble reads logs: what the cluster still keeps of the lead-up, as a
/// failed Job has stopped writing.
fn lead_up() -> Timestamp {
    let now = Timestamp::now();
    now.checked_sub(trigger::BACKFILL).unwrap_or(now)
}

/// Refuses what can't be recorded before anything is read: a namespace or name that is not one,
/// and a blank selector, which would match the whole namespace.
pub(super) fn check_target(namespace: &str, target: &RecordingTarget) -> Result<(), String> {
    let name = match target {
        RecordingTarget::Workload { name, .. } | RecordingTarget::Pod { name } => Some(name),
        RecordingTarget::Selector { selector } => {
            if selector.trim().is_empty() {
                return Err("a recording's label selector can't be empty".into());
            }
            None
        }
    };
    crate::api_path::validate_names(Some(namespace), name.map(String::as_str))
        .map_err(|_| format!("\"{namespace}\" or the recorded name is not a valid name"))
}

/// Those of `culprits` in pods of the object with `uid` that `subject` and `watched` name.
async fn own_culprits(
    client: Client,
    subject: &LogSubject,
    watched: &Watched,
    uid: &str,
    culprits: Vec<Culprit>,
) -> Vec<Culprit> {
    let target = match subject {
        LogSubject::Pod(target) => return culprits::of_pod(culprits, &target.pod, uid),
        LogSubject::Workload(target) => target,
    };
    let kind = match watched {
        Watched::Workload { kind, .. } => workload_kind(kind),
        _ => None,
    };
    match (kind, &target.pods) {
        (Some(kind), PodSet::Selector(selector)) => {
            let bound = (kind, uid);
            culprits::of_workload(client, &target.namespace, selector, bound, culprits).await
        }
        // Without its selector its pods can't be told.
        _ => Vec::new(),
    }
}

fn workload_kind(name: &str) -> Option<WorkloadKind> {
    [
        WorkloadKind::Deployment,
        WorkloadKind::StatefulSet,
        WorkloadKind::DaemonSet,
        WorkloadKind::ReplicaSet,
        WorkloadKind::Job,
    ]
    .into_iter()
    .find(|kind| kind.name() == name)
}

/// How a recording asks the manager for its client.
struct Asking {
    internal: tokio::sync::mpsc::UnboundedSender<Internal>,
    cluster: String,
    pin: ContextPin,
}

impl Asking {
    /// Asks the manager for the recording's client at every check, as
    /// [`Internal::RecordingClient`]. A client of another identity than `identity` ends the
    /// recording.
    fn clients(self, keys: DigestKey, identity: ConnectionIdentity) -> Clients {
        Arc::new(move || {
            let (reply, answer) = oneshot::channel();
            // A manager that no longer takes or answers this is gone with its core.
            let _ = self.internal.send(Internal::RecordingClient {
                cluster: self.cluster.clone(),
                pin: self.pin.clone(),
                reply,
            });
            let (keys, identity) = (keys.clone(), identity.clone());
            async move {
                let answer = answer.await.unwrap_or(Err(Unavailable::Gone));
                same_identity(answer, &keys, &identity)
            }
            .boxed()
        })
    }
}

/// The client in `answer` if its connection is of `identity`; otherwise the recording ends.
pub(super) fn same_identity(
    answer: Result<(Client, IdentityMaterial), Unavailable>,
    keys: &DigestKey,
    identity: &ConnectionIdentity,
) -> Result<Client, Unavailable> {
    let (client, material) = answer?;
    if ConnectionIdentity::from_material(keys, &material).as_ref() == Some(identity) {
        Ok(client)
    } else {
        Err(Unavailable::Ended)
    }
}

/// Why pod `pod` could not be read, as the cluster summary says it: a server or proxy that
/// echoes a credential in its answer never has it shown.
pub(super) fn read_error(pod: &str, error: kube::Error) -> String {
    format!(
        "\"{pod}\" can't be read: {}",
        crate::cluster::ClusterError::kube(error).summary()
    )
}

/// The names of the containers of the pod `target` names, and its uid.
async fn containers_of(
    client: Client,
    target: &LogTarget,
) -> Result<(Vec<String>, Option<String>), String> {
    let pod = Api::<Pod>::namespaced(client, &target.namespace)
        .get(&target.pod)
        .await
        .map_err(|e| read_error(&target.pod, e))?;
    let uid = pod.metadata.uid.clone();
    let containers: Vec<String> = pod
        .spec
        .map(|spec| spec.containers.into_iter().map(|c| c.name).collect())
        .unwrap_or_default();
    if containers.is_empty() {
        return Err(format!("\"{}\" has no containers", target.pod));
    }
    Ok((containers.into_iter().take(MAX_CONTAINERS).collect(), uid))
}

/// Why a manual start of `target` can't be bound to the object read, if so: a workload or pod
/// is recorded only with the uid it was read with, and a selector names no one object.
fn read_uid_missing(target: &RecordingTarget, uid: Option<&str>) -> Option<String> {
    let given = uid.is_some_and(|uid| !uid.trim().is_empty());
    match target {
        RecordingTarget::Selector { .. } if uid.is_some() => {
            Some("a label selector names no one object to bind to".into())
        }
        RecordingTarget::Selector { .. } => None,
        RecordingTarget::Workload { name, .. } | RecordingTarget::Pod { name } if !given => {
            Some(format!("\"{name}\" was not read with its uid. Try again."))
        }
        _ => None,
    }
}

/// The object a start was read on, if it says: its uid. An automatic start says none: it is
/// bound to the object found under the name when it starts.
pub(super) struct Expected {
    pub uid: Option<String>,
    /// Whether a start that can't be bound to a uid is refused, rather than recorded by name.
    pub must_bind: bool,
}

impl Expected {
    /// Whether pod `name`, read with `found` as its uid, is the one the start was read on. `pin`
    /// binds the recording's feeds, events and usage to that uid from the start, or for an
    /// automatic start to the uid found, so a pod that later takes the name is never recorded.
    pub(super) fn pod(
        &mut self,
        name: &str,
        found: Option<String>,
        pin: &PodPin,
    ) -> Result<(), String> {
        match &self.uid {
            Some(uid) if found.as_deref() != Some(uid.as_str()) => return Err(replaced(name)),
            Some(_) => {}
            None => self.uid.clone_from(&found),
        }
        self.bound(name)?;
        if let Some(uid) = &self.uid {
            let _ = pin.set(Some(uid.clone()));
        }
        Ok(())
    }

    /// Whether the workload `target` names is the one the start was read on. The recording
    /// follows that workload's own selector, read from it now, rather than whatever takes the
    /// name later. An automatic start is bound to the workload found now; if it cannot be read
    /// the start goes on unbound, by name, as the log feed resolves it.
    async fn workload(
        &mut self,
        client: Client,
        target: &mut WorkloadTarget,
    ) -> Result<(), String> {
        let PodSet::Workload { kind, name } = &target.pods else {
            return match self.uid {
                Some(_) => Err("a label selector names no one object to bind to".into()),
                None => Ok(()),
            };
        };
        let (kind, name) = (*kind, name.clone());
        let object = match workload_object(client, &target.namespace, kind, &name).await {
            Ok(object) => object,
            Err(error) if self.must_bind || self.uid.is_some() => return Err(error),
            Err(error) => {
                tracing::debug!(%error, "an automatic recording's workload was not read");
                return Ok(());
            }
        };
        let found = object.pointer("/metadata/uid").and_then(|u| u.as_str());
        match &self.uid {
            Some(uid) if found != Some(uid.as_str()) => return Err(replaced(&name)),
            Some(_) => {}
            None => self.uid = found.map(str::to_owned),
        }
        self.bound(&name)?;
        target.pods = PodSet::of_workload(kind, &name, &object);
        Ok(())
    }

    /// Refuses a start of `name` that must be bound to a uid and has none.
    fn bound(&self, name: &str) -> Result<(), String> {
        if self.must_bind && self.uid.as_deref().is_none_or(str::is_empty) {
            return Err(format!("\"{name}\" was read without its uid"));
        }
        Ok(())
    }

    /// Whether running recording `id` may answer this start: only when both are bound to the
    /// same object. One bound to an earlier object of the same name, or to none (it could not be
    /// read when it started, so it follows whatever has the name), is refused.
    pub(super) fn same_object(
        &self,
        shared: &RecordingsShared,
        id: RecordingId,
    ) -> Result<(), String> {
        let bound = shared
            .running()
            .get(&id)
            .and_then(|entry| entry.object.get().cloned().flatten());
        match (&self.uid, bound) {
            (Some(uid), Some(bound)) if bound == *uid => Ok(()),
            (None, None) => Ok(()),
            (_, Some(_)) => Err(
                "an earlier object of that name is still recorded: stop that recording first"
                    .into(),
            ),
            (_, None) => Err(
                "a recording of that name not bound to one object is running: stop it first".into(),
            ),
        }
    }
}

fn replaced(name: &str) -> String {
    format!("\"{name}\" was deleted or replaced since it was read")
}

/// Workload `name` of `kind` in `namespace`, as read now.
async fn workload_object(
    client: Client,
    namespace: &str,
    kind: WorkloadKind,
    name: &str,
) -> Result<serde_json::Value, String> {
    use k8s_openapi::api::apps::v1::{DaemonSet, Deployment, ReplicaSet, StatefulSet};
    use k8s_openapi::api::batch::v1::Job;
    async fn get<K>(
        client: Client,
        namespace: &str,
        name: &str,
    ) -> Result<serde_json::Value, String>
    where
        K: kube::Resource<Scope = k8s_openapi::NamespaceResourceScope>
            + Clone
            + std::fmt::Debug
            + serde::de::DeserializeOwned
            + serde::Serialize,
        K::DynamicType: Default,
    {
        let object = Api::<K>::namespaced(client, namespace)
            .get(name)
            .await
            .map_err(|e| read_error(name, e))?;
        serde_json::to_value(object).map_err(|e| format!("\"{name}\" can't be read: {e}"))
    }
    match kind {
        WorkloadKind::Deployment => get::<Deployment>(client, namespace, name).await,
        WorkloadKind::StatefulSet => get::<StatefulSet>(client, namespace, name).await,
        WorkloadKind::DaemonSet => get::<DaemonSet>(client, namespace, name).await,
        WorkloadKind::ReplicaSet => get::<ReplicaSet>(client, namespace, name).await,
        WorkloadKind::Job => get::<Job>(client, namespace, name).await,
    }
}

/// What a recording reads.
pub(super) struct Reading {
    /// Logs written since then, as far as the cluster still keeps them.
    pub since: Timestamp,
    /// Most pods read, with their events and usage.
    pub max_pods: usize,
    /// Containers whose previous, failed instance's logs are read once as well.
    pub previous: Vec<Culprit>,
}

/// One log feed a recording opens.
#[derive(Debug)]
pub(super) struct FeedPlan {
    pub subject: LogSubject,
    pub read: SessionRead,
    /// The stream of lines without one of their own (a single container's).
    pub untagged: LineSource,
    /// For a failed instance's log: the pod and container, whose read failing is marked.
    pub earlier: Option<(String, String)>,
}

/// The feeds of a recording of `subject` as `reading` says: one for a workload or selector, one
/// per container of a pod, all from `reading.since` on and following, and all pinned through
/// `pod_pin` to one pod's uid, the one the recording's events and usage follow; and one per culprit,
/// reading its failed (previous) instance once, pinned to the pod's uid when known so a pod
/// replaced under the same name is refused rather than read.
pub(super) fn feed_plans(
    subject: &LogSubject,
    containers: &[String],
    reading: &Reading,
    pod_pin: &PodPin,
) -> Vec<FeedPlan> {
    let read = LogOptions {
        follow: true,
        tail_lines: None,
        since: Some(LogSince::Time(reading.since)),
        previous: false,
        buffer_share: 1,
    };
    // The instance that crashed or was killed has usually restarted by now: what led up to it
    // is only on the previous instance's log. Read once, never followed.
    let earlier = LogOptions {
        follow: false,
        previous: true,
        ..read.clone()
    };
    let namespace = match subject {
        LogSubject::Pod(target) => target.namespace.clone(),
        LogSubject::Workload(target) => target.namespace.clone(),
    };
    let mut plans: Vec<FeedPlan> = match subject {
        LogSubject::Pod(target) => containers
            .iter()
            .map(|container| FeedPlan {
                subject: LogTarget {
                    container: Some(container.clone()),
                    ..target.clone()
                }
                .into(),
                read: SessionRead {
                    options: read.clone(),
                    pod_pin: pod_pin.clone(),
                },
                untagged: LineSource::new(&target.pod, container),
                earlier: None,
            })
            .collect(),
        LogSubject::Workload(_) => vec![FeedPlan {
            subject: subject.clone(),
            read: read.clone().into(),
            untagged: LineSource::new("", ""),
            earlier: None,
        }],
    };
    plans.extend(reading.previous.iter().map(|culprit| {
        let read = SessionRead::from(earlier.clone());
        if let Some(uid) = &culprit.pod_uid {
            let _ = read.pod_pin.set(Some(uid.clone()));
        }
        FeedPlan {
            subject: LogTarget {
                namespace: namespace.clone(),
                pod: culprit.pod.clone(),
                container: Some(culprit.container.clone()),
            }
            .into(),
            read,
            untagged: LineSource::new(&culprit.pod, &culprit.container),
            earlier: Some((culprit.pod.clone(), culprit.container.clone())),
        }
    }));
    plans
}

/// The log feeds of a recording of `subject`, as [`feed_plans`] lays them out.
fn feeds(
    subject: &LogSubject,
    containers: &[String],
    clients: &Clients,
    routes: &watch::Receiver<u64>,
    reading: &Reading,
    pod_pin: &PodPin,
) -> Vec<Logs> {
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
    let plans = feed_plans(subject, containers, reading, pod_pin);
    let bytes = (BUFFER_BYTES / plans.len().max(1)).max(1024 * 1024);
    let config = SessionConfig {
        max_pods: reading.max_pods,
        ..SessionConfig::new(BUFFER_LINES, bytes)
    };
    plans
        .into_iter()
        .map(|plan| {
            let feed = logs::feed(
                plan.subject,
                plan.read,
                &config,
                Arc::new(KubeLogSource::new(lookup.clone())),
                Arc::new(KubePodSource::new(lookup.clone())),
                routes.clone(),
                tokio::sync::mpsc::unbounded_channel().1,
            );
            match plan.earlier {
                Some(read) => Logs::earlier(feed, &config, read),
                None => Logs::new(feed, &config, plan.untagged),
            }
        })
        .collect()
}

/// What starting a recording needs off the manager's loop.
struct Opening {
    shared: RecordingsShared,
    config_dir: PathBuf,
    retention: Retention,
    material: IdentityMaterial,
    context: String,
    /// The server the connection reads from.
    server: String,
    namespace: String,
    target: RecordingTarget,
    /// What the recording is bound to ([`Entry::object`]).
    object: PodPin,
}

/// What a start claims: the recording, but for its id, which its row gives, and the object it
/// is bound to, read as it is claimed ([`RecordingsShared::start_claim`]).
pub(super) struct Starting {
    pub(super) identity: ConnectionIdentity,
    pub(super) recording: RunningRecording,
    /// What the recording is bound to ([`Entry::object`]).
    pub(super) object: PodPin,
}

/// The store and identity a recording was started with.
struct Opened {
    recorder: Arc<Recorder>,
    keys: DigestKey,
    identity: ConnectionIdentity,
}

enum Started {
    /// Recording `id`, newly running: its entry waits for stop, and is told when it ended.
    New(
        Box<Opened>,
        RecordingId,
        oneshot::Receiver<()>,
        watch::Sender<Option<bool>>,
    ),
    /// Already recorded by a capture that is running.
    Running(RecordingId),
}

impl Opening {
    /// Opens the store if it is not open, works out the connection's identity, turns recording on
    /// for it and starts the recording. A recording of the same target that is ending is waited
    /// for, so its end never ends the new one.
    async fn start(self) -> Result<Started, String> {
        let recorder = self
            .shared
            .recorder(self.config_dir.clone(), self.retention)
            .await?;
        let config_dir = self.config_dir.clone();
        let keys = tokio::task::spawn_blocking(move || digest_key(&config_dir))
            .await
            .ok()
            .flatten()
            .ok_or("the recording identity key could not be read")?;
        let identity = ConnectionIdentity::from_material(&keys, &self.material)
            .ok_or("the recording identity key could not be read")?;
        let starting = Arc::new(Starting {
            identity: identity.clone(),
            recording: RunningRecording {
                id: RecordingId(0),
                context: self.context.clone(),
                server: self.server.clone(),
                namespace: self.namespace.clone(),
                target: self.target.clone(),
                object: None,
                paused: None,
            },
            object: self.object.clone(),
        });
        for _ in 0..START_TRIES {
            let (shared, start) = (self.shared.clone(), starting.clone());
            let (id, claim) = recorder
                .call(move |s| shared.start_claim(s, &start, Timestamp::now().as_millisecond()))
                .await
                .map_err(|e| e.to_string())?
                .map_err(|e| e.to_string())?;
            let mut ending = match claim {
                Claim::Running => return Ok(Started::Running(id)),
                Claim::Ending(ending) => ending,
                Claim::Full => {
                    return Err(format!(
                        "at most {MAX_RECORDINGS} recordings can run at once; stop one first"
                    ));
                }
                Claim::New(stopped, ended) => {
                    let opened = Opened {
                        recorder,
                        keys,
                        identity,
                    };
                    return Ok(Started::New(Box::new(opened), id, stopped, ended));
                }
            };
            let _ = ending.wait_for(Option::is_some).await;
        }
        Err("the recording is still ending; try again".into())
    }
}

/// The identities of `connections`, each with its server. None without a key: then nothing was
/// recorded, and none is made to look.
fn identities(
    config_dir: &Path,
    connections: &[(IdentityMaterial, String)],
) -> Vec<(ConnectionIdentity, String)> {
    if connections.is_empty() {
        return Vec::new();
    }
    let Ok(secret) = read_key(&config_dir.join(IDENTITY_KEY_FILE)) else {
        return Vec::new();
    };
    let keys = DigestKey::with_secret(&secret);
    connections
        .iter()
        .filter_map(|(material, server)| {
            let identity = ConnectionIdentity::from_material(&keys, material)?;
            Some((identity, server.clone()))
        })
        .collect()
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
            let kind = workload_kind(kind)?;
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
                uid: None,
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
