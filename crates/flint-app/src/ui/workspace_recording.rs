//! Record and Stop Recording on a workload or pod (ADR-0018, UP-110): from a row's menu, the
//! detail pane, the palette and a Home problem row. Each start names the row's cluster, the
//! connection it was read on (server, confirmed definition and whole definition) and the
//! object's uid, and is refused once the cluster is on another connection or the name is another
//! object's; the core then records through that cluster's existing connection, reading only,
//! exactly as automatic recording does.
//!
//! The workspace keeps the recordings running, as the local store last listed them, so the
//! row's menu and the detail pane offer Stop Recording on a workload already recorded. The list
//! is read again when the pane shows another object, when a row's menu opens, and after every
//! start and stop; a recording started meanwhile by automatic recording shows as Record until
//! then, and Record on it answers with the running recording.

// module-tests: recordings_tests.rs

use std::sync::Arc;
use std::time::Duration;

use flint_core::WorkloadKind;
use flint_core::handle::{ReadPin, RecordingRead};
use flint_core::recordings::{RecordingId, RecordingTarget, RunningRecording};
use gpui_kit::*;

use super::super::detail::{ObjectRef, Subject};
use super::super::registry::{
    ActionError, Bind, Guards, RecordObject, RecordSelected, RecordUnrecorded, StopRecordingById,
    StopSelectedRecording,
};
use super::Workspace;

/// How long the note that a recording started stays shown.
pub(in crate::ui) const RECORDING_NOTE_SHOWN: Duration = Duration::from_secs(4);

/// What the detail pane's recording button offers.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(in crate::ui) enum RecordButton {
    /// Record the object.
    Record,
    /// A start is on its way.
    Starting,
    /// The object is recorded: Stop Recording ends it.
    Stop,
}

/// Where a recording is: its cluster, the server it reads from, its namespace and what it
/// follows. A context re-pointed at another server is somewhere else.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(in crate::ui) struct RecordedAt {
    pub cluster: String,
    pub server: String,
    pub namespace: String,
    pub target: RecordingTarget,
    /// The uid of the object read: another of the same name is not this one.
    pub uid: String,
}

impl RecordedAt {
    /// Where `a` would be recorded, if it names something that can be.
    pub(in crate::ui) fn new(a: &RecordObject) -> Option<Self> {
        Some(Self {
            cluster: a.cluster.clone(),
            server: a.server.clone(),
            namespace: a.namespace.clone(),
            target: target_of(&a.kind, &a.name)?,
            uid: a.uid.clone(),
        })
    }

    /// Whether running recording `running` records this: the same name, read from the same
    /// server, and the same object when it is bound to one. A recording bound to an earlier
    /// object of the name, such as a pod since recreated, is not this one's: its Stop would end
    /// the other's.
    fn records(&self, running: &RunningRecording) -> bool {
        running.context == self.cluster
            && running.server == self.server
            && running.namespace == self.namespace
            && running.target == self.target
            && running
                .object
                .as_deref()
                .is_none_or(|bound| bound == self.uid)
    }

    /// "Deployment web in demo".
    fn label(&self) -> String {
        format!(
            "{} in {}",
            super::super::recordings_model::target_label(&self.target),
            self.namespace
        )
    }
}

/// What a Keep Watching click offers automatic recording for: the cluster, its API server and the
/// definition the click was made on.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct RecordingOffer {
    pub cluster: String,
    pub server: String,
    pub definition: u64,
}

/// The recordings the workspace knows to be running, and the starts and stops on their way.
#[derive(Default)]
pub(in crate::ui) struct RecordingActions {
    /// A saved Keep Watching click awaiting the core's acknowledgement.
    pub(super) offer: Option<RecordingOffer>,
    /// As the core last published them ([`Workspace::follow_running_recordings`]).
    running: Arc<[RunningRecording]>,
    /// Those that run and store nothing more: starred, and at their size limit.
    full: Arc<[RecordingId]>,
    starting: Vec<RecordedAt>,
    /// "Recording Deployment web in demo", for a few seconds after a start.
    note: Option<String>,
    _follow: Option<Task<()>>,
    _follow_full: Option<Task<()>>,
    _note: Option<Task<()>>,
    _calls: Vec<Task<()>>,
}

/// What `kind` and `name` record: a pod, or a workload whose pods the core can follow.
pub(in crate::ui) fn target_of(kind: &str, name: &str) -> Option<RecordingTarget> {
    if kind == "Pod" {
        return Some(RecordingTarget::Pod {
            name: name.to_owned(),
        });
    }
    [
        WorkloadKind::Deployment,
        WorkloadKind::StatefulSet,
        WorkloadKind::DaemonSet,
        WorkloadKind::ReplicaSet,
        WorkloadKind::Job,
    ]
    .into_iter()
    .find(|k| k.name() == kind)
    .map(|k| RecordingTarget::Workload {
        kind: k.name().to_owned(),
        name: name.to_owned(),
    })
}

/// Record for `object`, recorded as `kind`, bound to where its row was read: `server`, and the
/// cluster's `read` then, its pin and whole-definition fingerprint. Both definitions are bound
/// only while the pin is on `server`; otherwise they are 0, which [`Workspace::check_record`]
/// refuses. The row menu and the detail pane both make theirs here.
pub(in crate::ui) fn record_for(
    object: &ObjectRef,
    kind: &str,
    server: Option<String>,
    read: Option<(&ReadPin, Option<u64>)>,
) -> RecordObject {
    let read = read.filter(|(pin, _)| pin.server.is_some() && pin.server == server);
    RecordObject {
        cluster: object.cluster.clone(),
        server: server.unwrap_or_default(),
        definition: read.map_or(0, |(pin, _)| pin.definition),
        fingerprint: read.and_then(|(_, print)| print).unwrap_or(0),
        kind: kind.to_owned(),
        namespace: object.namespace.clone().unwrap_or_default(),
        name: object.name.clone(),
        uid: object.uid.to_string(),
    }
}

/// The Kubernetes kind a detail pane's subject records as, if it can be recorded.
pub(in crate::ui) fn recorded_kind(subject: Subject) -> Option<&'static str> {
    match subject {
        Subject::Pod => Some("Pod"),
        Subject::Workload(kind) => Some(kind.name()),
        Subject::Other => None,
    }
}

impl Workspace {
    pub(super) fn bind_recording_actions<B: Bind<Self>>(bind: B) -> B {
        bind.bind::<RecordObject>(|ws, a, _, cx| ws.record_object(a, cx))
            .bind::<RecordSelected>(|ws, _, _, cx| match ws.selected_record_refused(cx) {
                Some(why) => ws.refuse(why.into(), cx),
                None => match ws.selected_record(cx) {
                    Some(a) => ws.record_object(&a, cx),
                    None => ws.refuse("the detail pane shows no workload or pod".into(), cx),
                },
            })
            .bind::<RecordUnrecorded>(|ws, a, _, cx| ws.record_unrecorded(a, cx))
            .bind::<StopRecordingById>(|ws, a, _, cx| ws.stop_recording(RecordingId(a.id), cx))
            .bind::<StopSelectedRecording>(|ws, _, _, cx| match ws.selected_running(cx) {
                Some(id) => ws.stop_recording(id, cx),
                None => ws.refuse("no running recording is selected".into(), cx),
            })
    }

    pub(super) fn recording_guards(guards: Guards<Self>) -> Guards<Self> {
        guards
            .add::<RecordObject>(|_, _| true, |ws, a, cx| ws.check_record(a, cx).map(drop))
            .when::<RecordSelected>(|ws, cx| {
                ws.selected_record_refused(cx).is_none()
                    && ws
                        .selected_record(cx)
                        .is_some_and(|a| ws.check_record(&a, cx).is_ok())
            })
            .add::<RecordUnrecorded>(
                |_, _| true,
                |_, a, _| match target_of(&a.kind, &a.name) {
                    Some(_) => Ok(()),
                    None => Err(ActionError::rejected::<RecordUnrecorded>(
                        "only workloads and pods can be recorded",
                    )),
                },
            )
            .add::<StopRecordingById>(
                |_, _| true,
                // One another Flint runs, or whose end was not stored, is listed as running too:
                // its Stop says so, or ends it there.
                |ws, a, cx| match ws.is_running(RecordingId(a.id))
                    || ws.listed_recording(a.id, cx) == Some(true)
                {
                    true => Ok(()),
                    false => Err(ActionError::rejected::<StopRecordingById>(
                        "it is not running",
                    )),
                },
            )
            .when::<StopSelectedRecording>(|ws, cx| ws.selected_running(cx).is_some())
    }

    /// The start `a` asks for, if it may run now: a workload or pod with a namespace and a
    /// name, on a cluster still on the connection the row was read on.
    pub(in crate::ui) fn check_record(
        &self,
        a: &RecordObject,
        cx: &App,
    ) -> Result<RecordedAt, ActionError> {
        let Some(target) = target_of(&a.kind, &a.name) else {
            return Err(ActionError::rejected::<RecordObject>(
                "only workloads and pods can be recorded",
            ));
        };
        if a.namespace.trim().is_empty() || a.name.trim().is_empty() {
            return Err(ActionError::rejected::<RecordObject>(
                "give the namespace and the name",
            ));
        }
        if self.detail_shows_gone(a, cx) {
            return Err(ActionError::rejected::<RecordObject>(
                "it was deleted: a recording would follow whatever takes its name",
            ));
        }
        if let Some(why) = self.record_moved(a, cx) {
            return Err(ActionError::rejected::<RecordObject>(why));
        }
        if a.uid.trim().is_empty() {
            return Err(ActionError::rejected::<RecordObject>(
                "it was not read with its uid: a recording would follow whatever takes its name",
            ));
        }
        // Whether it is connected is the core's to say: a cluster kept watching records
        // through its kept connection while another cluster is open.
        Ok(RecordedAt {
            cluster: a.cluster.clone(),
            server: a.server.clone(),
            namespace: a.namespace.clone(),
            target,
            uid: a.uid.clone(),
        })
    }

    /// Why `a` can't be recorded on the connection it was read on: its cluster is gone, has no
    /// server, or was re-pointed or given another user or credential since. `None` while it
    /// still is that connection.
    fn record_moved(&self, a: &RecordObject, cx: &App) -> Option<String> {
        let shown = self.cluster_names(cx).exact(&a.cluster);
        let Some(summary) = self.cluster_summary(&a.cluster, cx) else {
            return Some(format!("no kubeconfig context named {shown}"));
        };
        let Some(server) = summary.info.server.as_deref() else {
            return Some(format!("{shown} has no server to record from"));
        };
        // Another user, token, exec plugin or TLS setting on the same server keeps the
        // definition but not the fingerprint: it is another connection.
        let moved = server != a.server
            || (a.definition != 0 && summary.definition != a.definition)
            || (a.fingerprint != 0 && summary.fingerprint != Some(a.fingerprint));
        if moved {
            return Some(format!("{shown} has changed since this row was read"));
        }
        (a.definition == 0 || a.fingerprint == 0)
            .then(|| format!("{shown} is not on the connection this was read on"))
    }

    /// Whether the detail pane shows what `a` names, marked deleted.
    fn detail_shows_gone(&self, a: &RecordObject, cx: &App) -> bool {
        self.detail.as_ref().is_some_and(|detail| {
            let detail = detail.read(cx);
            let object = detail.object();
            detail.is_gone()
                && object.cluster == a.cluster
                && object.namespace.as_deref().unwrap_or_default() == a.namespace
                && object.name == a.name
        })
    }

    /// Why Record Selected Object can't record the pane's object, though it shows one: another
    /// screen covers it, so it is not what the person is looking at, or it was deleted, so a
    /// recording by name would follow whatever takes the name next.
    fn selected_record_refused(&self, cx: &App) -> Option<&'static str> {
        match self.shown_detail(cx) {
            Err(why) => Some(why),
            Ok(detail) => detail.read(cx).is_gone().then_some("it was deleted"),
        }
    }

    /// The fingerprint of the whole definition `cluster`'s rows are read on: a set member's
    /// when it was admitted, the open cluster's for the slot its rows were opened on (a changed
    /// definition is a new slot). `None` when no row of it is read now.
    pub(in crate::ui) fn read_fingerprint(&self, cluster: &str, cx: &App) -> Option<u64> {
        match self.sets.member(cluster) {
            Some(member) => member.fingerprint(),
            None => self
                .cluster_summary(cluster, cx)
                .filter(|summary| {
                    self.cluster.as_deref() == Some(cluster)
                        && self.generation == Some(summary.generation)
                })
                .and_then(|summary| summary.fingerprint),
        }
    }

    /// Record for the workload or pod the detail pane shows, bound to the server it was read
    /// from: a cluster set's row keeps the server it was admitted on, any other the one its
    /// cluster is on now. The definitions are bound only while the cluster is still on that
    /// server; on another the start is refused anyway.
    pub(in crate::ui) fn selected_record(&self, cx: &App) -> Option<RecordObject> {
        let detail = self.detail.as_ref()?.read(cx);
        let kind = recorded_kind(detail.subject())?;
        let object = detail.object();
        // The binding a row's actions use: a set member's only while it is on the server and
        // endpoint it was admitted on, the open cluster's only for the slot it was opened on.
        let pin = self.row_pin(&object.cluster, cx);
        let summary = self.cluster_summary(&object.cluster, cx);
        let now = pin
            .as_ref()
            .and_then(|p| p.server.clone())
            .or_else(|| summary.and_then(|summary| summary.info.server.clone()));
        let server = detail.row_server().map(str::to_owned).or(now);
        // The fingerprint the pane's object was read on, not the cluster's now: a token changed
        // since on the same server is another connection, which the check refuses.
        let fingerprint = detail.read_fingerprint();
        Some(record_for(
            object,
            kind,
            server,
            pin.as_ref().map(|pin| (pin, fingerprint)),
        ))
    }

    /// The running recording of `at`, if the workspace knows of one: same cluster, namespace
    /// and target, read from the same server.
    pub(in crate::ui) fn running_recording(&self, at: &RecordedAt) -> Option<RecordingId> {
        self.recording_actions
            .running
            .iter()
            .find(|running| at.records(running))
            .map(|running| running.id)
    }

    /// Which of the recordings this Flint runs are full.
    pub(super) fn full_recordings(&self) -> &[RecordingId] {
        &self.recording_actions.full
    }

    /// The recordings this Flint runs now, and which of them are paused.
    pub(super) fn running_recordings(&self) -> &[RunningRecording] {
        &self.recording_actions.running
    }

    fn is_running(&self, id: RecordingId) -> bool {
        self.recording_actions.running.iter().any(|r| r.id == id)
    }

    /// Where the detail pane's object would be recorded, if it can be.
    fn detail_recorded_at(&self, cx: &App) -> Option<RecordedAt> {
        RecordedAt::new(&self.selected_record(cx)?)
    }

    /// What Record offers for `at`: Record, a start on its way, or Stop Recording.
    pub(in crate::ui) fn record_state(&self, at: &RecordedAt) -> RecordButton {
        if self.running_recording(at).is_some() {
            RecordButton::Stop
        } else if self.recording_actions.starting.contains(at) {
            RecordButton::Starting
        } else {
            RecordButton::Record
        }
    }

    /// What the detail pane's recording button offers for its object, if it can be recorded.
    /// A pane read before its cluster was given another user or credential stops nothing:
    /// it offers Record, which is refused. One whose cluster only waits for a sign-in, is
    /// paused or is disconnected, on the same connection, still stops: stopping is always safe.
    pub(in crate::ui) fn record_button(&self, cx: &App) -> Option<RecordButton> {
        let state = self.record_state(&self.detail_recorded_at(cx)?);
        Some(match state {
            RecordButton::Stop if !self.detail_same_connection(cx) => RecordButton::Record,
            state => state,
        })
    }

    /// Says the detail pane's object's name is being recorded, as a running recording read now
    /// would: bound to the object's uid, or to `bound` in its place.
    #[cfg(test)]
    pub(in crate::ui) fn pretend_detail_recorded(&mut self, bound: Option<&str>, cx: &App) {
        let Some(at) = self.detail_recorded_at(cx) else {
            return;
        };
        self.recording_actions.running = Arc::from(vec![RunningRecording {
            id: RecordingId(1),
            context: at.cluster,
            server: at.server,
            namespace: at.namespace,
            target: at.target,
            object: Some(bound.map_or(at.uid, str::to_owned)),
            paused: None,
        }]);
    }

    /// Takes `running` as the core would publish it, without reading the store again.
    #[cfg(test)]
    pub(in crate::ui) fn pretend_running(
        &mut self,
        running: Vec<RunningRecording>,
        cx: &mut Context<Self>,
    ) {
        self.recording_actions.running = Arc::from(running);
        cx.notify();
    }

    /// Whether the detail pane's object was read on the connection its cluster is defined
    /// with now: the same server and the same whole definition, whether or not a session can
    /// run on it now (a set member waiting for a sign-in, paused or disconnected still is).
    /// What a Stop of its recording needs.
    fn detail_same_connection(&self, cx: &App) -> bool {
        let Some(detail) = self.detail.as_ref().map(|d| d.read(cx)) else {
            return false;
        };
        let cluster = &detail.object().cluster;
        let now = self
            .cluster_summary(cluster, cx)
            .and_then(|summary| summary.info.server.clone());
        let read_on = detail.row_server().map(str::to_owned).or(now);
        self.same_connection(cluster, read_on.as_deref(), detail.read_fingerprint(), cx)
    }

    /// Whether something of `cluster` read from `server` on the whole definition `fingerprint`
    /// is on the connection the cluster is defined with now, whether or not a session can run
    /// on it now. What a Stop of its recording needs: the detail pane and a row menu both ask.
    pub(in crate::ui) fn same_connection(
        &self,
        cluster: &str,
        server: Option<&str>,
        fingerprint: Option<u64>,
        cx: &App,
    ) -> bool {
        let Some(summary) = self.cluster_summary(cluster, cx) else {
            return false;
        };
        let now = summary.info.server.as_deref();
        now.is_some()
            && now == server
            && fingerprint.is_some()
            && summary.fingerprint == fingerprint
    }

    /// Why the detail pane's object is not on the connection it was read on, if it is not
    /// ([`Self::record_moved`]): its Record is then disabled, saying so. `None` when it only
    /// can't run a session now: the pane says why it can't (sign-in, paused, disconnected).
    fn detail_read_moved(&self, cx: &App) -> Option<String> {
        if self.detail_same_connection(cx) {
            return None;
        }
        match self.selected_record(cx) {
            Some(record) => self.record_moved(&record, cx),
            None => Some("It can't be recorded".into()),
        }
    }

    /// The recording Stop Recording ends: the one selected on the Recordings screen while it is
    /// open, else the running recording of the object the detail pane shows.
    pub(in crate::ui) fn selected_running(&self, cx: &App) -> Option<RecordingId> {
        if let Some(view) = &self.recordings {
            return view
                .read(cx)
                .selected()
                .filter(|summary| summary.running())
                .map(|summary| summary.id);
        }
        if self.shown_detail(cx).is_err() || !self.detail_same_connection(cx) {
            return None;
        }
        self.running_recording(&self.detail_recorded_at(cx)?)
    }

    /// The note shown for a moment after a recording starts.
    pub(in crate::ui) fn recording_note(&self) -> Option<&str> {
        self.recording_actions.note.as_deref()
    }

    /// Starts recording what `a` names, if it may.
    pub(in crate::ui) fn record_object(&mut self, a: &RecordObject, cx: &mut Context<Self>) {
        let at = match self.check_record(a, cx) {
            Ok(at) => at,
            Err(e) => {
                let why = super::super::detail::reason(&e);
                self.refuse(format!("Can't record {}: {why}", a.name), cx);
                return;
            }
        };
        if self.recording_actions.starting.contains(&at) {
            return;
        }
        let core = self.model.read(cx).core().clone();
        let read = RecordingRead {
            server: at.server.clone(),
            definition: a.definition,
            fingerprint: a.fingerprint,
            uid: Some(a.uid.clone()),
        };
        let started = core.start_recording(&at.cluster, read, &at.namespace, at.target.clone());
        let published = core.running_recordings();
        self.recording_actions.starting.push(at.clone());
        self.tell_detail_recording(cx);
        let task = cx.spawn(async move |this, cx| {
            let started = started.await;
            let _ = this.update(cx, |ws, cx| {
                // The core published the start before answering: take it now, so Starting turns
                // straight into Stop rather than into Record until the follower catches up.
                let running = published.borrow().clone();
                ws.recording_actions.starting.retain(|s| *s != at);
                ws.set_running_recordings(running, cx);
                ws.tell_detail_recording(cx);
                match started {
                    Ok(_) => ws.show_recording_note(format!("Recording {}", at.label()), cx),
                    Err(why) => ws.refuse(format!("Can't record {}: {why}", at.label()), cx),
                }
            });
        });
        self.keep_call(task);
        cx.notify();
    }

    /// Records a failing workload that automatic recording left out. The core checks that it
    /// still is, on the same connection.
    fn record_unrecorded(&mut self, a: &RecordUnrecorded, cx: &mut Context<Self>) {
        let Some(target) = target_of(&a.kind, &a.name) else {
            return;
        };
        let label = format!(
            "{} in {}",
            super::super::recordings_model::target_label(&target),
            a.namespace
        );
        let core = self.model.read(cx).core().clone();
        let started = core.record_unrecorded(&a.cluster, a.definition, &a.namespace, target);
        let task = cx.spawn(async move |this, cx| {
            let started = started.await;
            let _ = this.update(cx, |ws, cx| match started {
                Ok(_) => ws.show_recording_note(format!("Recording {label}"), cx),
                Err(why) => ws.refuse(format!("Can't record {label}: {why}"), cx),
            });
        });
        self.keep_call(task);
    }

    /// Ends recording `id`; what it recorded stays.
    pub(in crate::ui) fn stop_recording(&mut self, id: RecordingId, cx: &mut Context<Self>) {
        let core = self.model.read(cx).core().clone();
        let ran_here = self.is_running(id);
        let stopped = core.stop_recording(id);
        let task = cx.spawn(async move |this, cx| {
            let stopped = stopped.await;
            // Not running here: say whether it ended, another Flint on this computer runs it, or
            // it ran here and stopped without its end saved (it lists as interrupted).
            let listed = match stopped {
                true => None,
                false => core
                    .list_recordings()
                    .await
                    .ok()
                    .and_then(|all| all.into_iter().find(|s| s.id == id)),
            };
            let elsewhere = listed.as_ref().is_some_and(|s| s.running());
            let unsaved = ran_here && listed.as_ref().is_some_and(|s| s.abandoned);
            let _ = this.update(cx, |ws, cx| {
                match (stopped, elsewhere) {
                    (true, _) => {}
                    (false, true) => ws.refuse(
                        "The recording runs in another Flint window or app: stop it there".into(),
                        cx,
                    ),
                    (false, false) if unsaved => ws.refuse(
                        "The recording stopped, but its end could not be saved: it lists as \
                         interrupted"
                            .into(),
                        cx,
                    ),
                    (false, false) => ws.refuse("The recording had already ended".into(), cx),
                }
                // Its end, published before Stop answered, shows at once.
                let running = core.running_recordings().borrow().clone();
                ws.set_running_recordings(running, cx);
            });
        });
        self.keep_call(task);
    }

    fn keep_call(&mut self, task: Task<()>) {
        let calls = &mut self.recording_actions._calls;
        calls.retain(|t| !t.is_ready());
        calls.push(task);
    }

    fn show_recording_note(&mut self, note: String, cx: &mut Context<Self>) {
        self.recording_actions.note = Some(note);
        let shown = cx.background_executor().timer(RECORDING_NOTE_SHOWN);
        self.recording_actions._note = Some(cx.spawn(async move |this, cx| {
            shown.await;
            let _ = this.update(cx, |ws, cx| {
                ws.recording_actions.note = None;
                cx.notify();
            });
        }));
        cx.notify();
    }

    /// Follows the recordings the core runs, as it publishes them: a start or an end from any
    /// cause (a Stop, an automatic start, a replaced workload, a changed context) shows at once
    /// on the detail pane, the row menu and the Recordings screen.
    pub(super) fn follow_running_recordings(&mut self, cx: &mut Context<Self>) {
        let mut running = self.model.read(cx).core().running_recordings();
        self.recording_actions._follow = Some(cx.spawn(async move |this, cx| {
            loop {
                let now = running.borrow_and_update().clone();
                if this
                    .update(cx, |ws, cx| ws.set_running_recordings(now, cx))
                    .is_err()
                {
                    break;
                }
                if running.changed().await.is_err() {
                    break;
                }
            }
        }));
        let mut losses = self.model.read(cx).core().recording_losses();
        self.recording_actions._follow_full = Some(cx.spawn(async move |this, cx| {
            loop {
                let full = losses.borrow_and_update().full.clone();
                let told = this.update(cx, |ws, cx| {
                    // Rows are lost every second: only another set of full ones is drawn.
                    if ws.recording_actions.full != full {
                        ws.recording_actions.full = full;
                        cx.notify();
                    }
                });
                if told.is_err() || losses.changed().await.is_err() {
                    break;
                }
            }
        }));
    }

    fn set_running_recordings(&mut self, running: Arc<[RunningRecording]>, cx: &mut Context<Self>) {
        // Every change the channel sent is read again from the store, even when what runs now
        // looks the same: a recording that started and ended between two reads coalesces into
        // one unchanged list, yet is a new row on the Recordings screen.
        if let Some(view) = self.recordings.clone() {
            view.update(cx, |view, cx| view.refresh_running(cx));
        }
        self.home.recordings_dirty = true;
        cx.notify();
        if self.recording_actions.running == running {
            return;
        }
        self.recording_actions.running = running;
        self.tell_detail_recording(cx);
    }

    /// Whether a Keep Watching click still waits to offer automatic recording.
    #[cfg(test)]
    pub(in crate::ui) fn recording_offer_waits(&self) -> bool {
        self.recording_actions.offer.is_some()
    }

    /// Tells the detail pane what its recording button offers.
    pub(in crate::ui) fn tell_detail_recording(&mut self, cx: &mut Context<Self>) {
        let Some(detail) = self.detail.clone() else {
            return;
        };
        let button = self.record_button(cx);
        let moved = button.and_then(|_| self.detail_read_moved(cx));
        detail.update(cx, |d, cx| d.set_record_button(button, moved, cx));
    }
}
