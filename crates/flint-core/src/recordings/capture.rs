//! One running recording (ADR-0018): its logs through the workload-log feed, its events and its
//! pods' usage, queued to the [`Recorder`]. Reads only.
//!
//! The cluster's client comes from [`Clients`] at every check, never kept: the manager hands out
//! the client of a connection that already exists, under that connection's own credential rules,
//! and starts none. When there is none the recording pauses with a gap until there is one again.

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use futures::FutureExt as _;
use futures::future::BoxFuture;
use k8s_openapi::api::core::v1::{Event, Pod};
use kube::api::{Api, ListParams, ObjectList};

use super::markers::{self, EARLIER_LOGS_MISSING};
use super::store::now_ms;
use super::uncaptured::{CheckReads, SPAN_STEP_MS, Since};
use super::{
    Appended, Batch, ConnectionIdentity, EventKind, EventRow, Gap, GapReason, LogRow, LogSource,
    Missed, Recorder, RecorderError, RecordingError, RecordingId, SampleRow, Store, Submitted,
};
use crate::logs::{
    Feed, LineId, LineSource, LogLines, LogState, PodPin, PodSetStatus, RESUME_GAP_NOTICE,
    SessionConfig, Tap,
};
use crate::metrics::{MetricsError, PodMetrics, fetch_pod_metrics};

/// How often events and usage are read and the connection is checked.
pub(crate) const SAMPLE_EVERY: Duration = Duration::from_secs(15);
/// How often lines taken from the feed go to the writer.
const FLUSH_EVERY: Duration = Duration::from_secs(1);
/// Lines, or bytes of them, that go to the writer at once rather than at the next flush.
const FLUSH_LINES: usize = 512;
const FLUSH_BYTES: usize = 1024 * 1024;
/// Most bytes of lines in one batch: well inside the writer's queue, which refuses a batch over
/// its whole budget.
const SUBMIT_BYTES: usize = 4 * 1024 * 1024;
/// What a held or submitted line counts for beyond its text.
const ROW_BYTES: usize = 64;
/// Most lines, and bytes of them, held while the recording is paused. Past either they are lost,
/// and so is the rest of their streams.
const HELD_LINES: usize = 20_000;
const HELD_BYTES: usize = 8 * 1024 * 1024;
/// The most one line weighs.
const MAX_ROW_BYTES: usize = crate::logs::MAX_LINE_BYTES + ROW_BYTES;
/// Most events or pods read in one list request, and most pages read in one check.
const LIST_LIMIT: u32 = 500;
const LIST_PAGES: usize = 20;
/// Most events remembered as recorded. A list cut short adds to what is remembered, up to this;
/// past it only the last list is.
const MAX_SEEN_EVENTS: usize = 2 * LIST_PAGES * LIST_LIMIT as usize;
/// How long one check's reads may take.
const READ_TIMEOUT: Duration = Duration::from_secs(10);
/// What of [`READ_TIMEOUT`] is left for the events and the usage, read side by side, however slow
/// the pods are; and for finding the workload unchanged after them. So one slow read never costs
/// the check what the others found.
const LIST_SHARE: Duration = Duration::from_secs(4);
const VERIFY_SHARE: Duration = Duration::from_secs(2);
/// How long a check waits for the store to write what it found. Past it the write stays queued,
/// and the next check first asks what became of it.
pub(super) const WRITE_WAIT: Duration = Duration::from_secs(2);
/// How long a pod's uid still claims its events after the pod was last listed, so the events of
/// a pod deleted between two checks are kept.
const RECENT_POD: Duration = Duration::from_secs(10 * 60);
/// How long a Stop waits to check the workload, for lines still waiting to be admitted.
const STOP_CHECK: Duration = Duration::from_secs(2);
/// Tries at ending the recording in the store before giving up.
const STOP_TRIES: usize = 10;
/// Most reads of each feed at a stop, for what it already has: a feed that always has more
/// cannot hold the stop back.
const STOP_POLLS: usize = 64;

/// Why there is no client now.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Unavailable {
    /// The credential expired or was refused, and nothing may sign in again in the background.
    SignInNeeded,
    /// The cluster has no connection, or it is down.
    Disconnected,
    /// The context changed or is gone, or the connection is another identity: the recording can
    /// never go on.
    Ended,
    /// The core that runs the recording is gone (its manager no longer answers): the recording
    /// ends as interrupted, as after a crash, never as if it had been stopped.
    Gone,
}

/// Why a capture's `stop` resolved.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Ending {
    /// Stop was sent: the end is stored, with what waits.
    Stop,
    /// What could send Stop is gone without sending one: the recording ends as interrupted.
    Gone,
}

/// The current client of the recording's cluster, asked for at every check. It answers only
/// with a client of the recording's own connection identity.
pub(crate) type Clients =
    Arc<dyn Fn() -> BoxFuture<'static, Result<kube::Client, Unavailable>> + Send + Sync>;

/// Told since when and why a recording is paused, or `None` once it goes on.
pub(crate) type OnPause = Arc<dyn Fn(Option<Gap>) + Send + Sync>;

/// Whose events belong to the recording, besides its pods'.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Watched {
    /// A workload by kind and name, and, when a start was read with it, its uid: the recording
    /// ends once the name is another object's, and keeps only that object's own events.
    Workload {
        kind: String,
        name: String,
        uid: Option<String>,
    },
    Pod(String),
    Selector(String),
}

/// What a recording captures and where it goes.
pub(crate) struct Capture {
    pub id: RecordingId,
    pub identity: ConnectionIdentity,
    pub namespace: String,
    pub watched: Watched,
    pub recorder: Arc<Recorder>,
    pub clients: Clients,
    pub every: Duration,
    /// Most pods whose events and usage are kept: those whose logs are read first.
    pub max_pods: usize,
    /// For a single pod, the uid its log feeds and its events and usage are all bound to:
    /// whichever finds the pod first sets it.
    pub pod_pin: PodPin,
    /// How many failed instances' logs are not read: past the most one recording reads, or of
    /// pods not told to be the recorded object's. The timeline says so.
    pub earlier_left_out: usize,
    /// Told whenever the recording pauses, with why, and when it goes on: once each.
    pub on_pause: OnPause,
    /// What it was told last.
    pub told: Mutex<Option<GapReason>>,
}

/// What a recording lost that the writer had no room to be told: it goes with the next call.
#[derive(Debug, Default, Clone)]
struct Owed {
    /// Lines lost before they reached the writer.
    lost: u64,
    /// Checks nothing of which could be kept.
    missed: Vec<CheckReads>,
}

impl Owed {
    fn is_empty(&self) -> bool {
        self.lost == 0 && self.missed.is_empty()
    }

    fn pay(&self, store: &mut Store, id: RecordingId) {
        store.count_dropped(id, self.lost);
        if !self.missed.is_empty() {
            store.note_checks(id, &self.missed);
        }
    }
}

/// What one check found.
enum Sampled {
    /// Its rows, and how its reads went.
    Read(Batch, CheckReads),
    /// Nothing of it can be kept, for this reason.
    Skipped(Missed),
}

/// One log feed of a recording, and what was taken from it.
pub(crate) struct Logs {
    feed: Box<dyn Feed>,
    tap: Tap,
    streams: Streams,
    ended: bool,
    /// For a read of a failed instance's log, the pod and container read: when the read fails,
    /// the timeline says those logs are missing.
    earlier: Option<(String, String)>,
}

impl Logs {
    /// `feed`, read into a buffer sized by `config`. Its lines without a stream of their own (a
    /// single container's) are `untagged`'s.
    pub(crate) fn new(feed: Box<dyn Feed>, config: &SessionConfig, untagged: LineSource) -> Self {
        Logs {
            feed,
            tap: Tap::new(config),
            streams: Streams::new(untagged),
            ended: false,
            earlier: None,
        }
    }

    /// [`Self::new`], for a one-time read of `pod`'s `container`'s failed instance: if it can't
    /// be read, the recording gets a marker saying so.
    pub(crate) fn earlier(
        feed: Box<dyn Feed>,
        config: &SessionConfig,
        (pod, container): (String, String),
    ) -> Self {
        Logs {
            earlier: Some((pod.clone(), container.clone())),
            ..Logs::new(feed, config, LineSource::new(&pod, &container))
        }
    }

    /// The marker for a failed instance's log that could not be read, once its read ended.
    fn missing(&self, at_ms: i64) -> Option<EventRow> {
        let (pod, container) = self.earlier.as_ref()?;
        let why = match self.tap.state() {
            LogState::Ended {
                error: Some(error), ..
            // Names a tab may show, such as a refused user's, are not stored.
            } => crate::redact::hide_server_values(error),
            LogState::PodReplaced { .. } => markers::REPLACED.to_owned(),
            _ => return None,
        };
        Some(EventRow {
            at_ms,
            kind: EventKind::Warning,
            reason: EARLIER_LOGS_MISSING.to_owned(),
            object_kind: "Pod".to_owned(),
            object_name: pod.clone(),
            message: markers::unread_message(container, &why),
            count: 1,
        })
    }
}

/// Lines taken and not yet submitted, with what they weigh.
#[derive(Default)]
struct Held {
    rows: Vec<LogRow>,
    bytes: usize,
}

impl Held {
    fn take(&mut self) -> Vec<LogRow> {
        self.bytes = 0;
        std::mem::take(&mut self.rows)
    }

    fn weigh(&mut self) {
        self.bytes = self.rows.iter().map(row_bytes).sum();
    }

    /// Drops every held row: each is counted lost on its stream's marker, and its stream stores
    /// nothing more. How many there were.
    fn lose(&mut self) -> u64 {
        let rows = self.take();
        for row in &rows {
            row.source.lose_next();
            row.source.count_lost(1);
        }
        rows.len() as u64
    }
}

fn row_bytes(row: &LogRow) -> usize {
    row.text.len() + ROW_BYTES
}

/// Runs `capture` until `stop` resolves or the recording can never go on, then ends the
/// recording. `logs` read its log streams. Says whether the store recorded the end as a stop.
/// When the core is gone ([`Ending::Gone`], [`Unavailable::Gone`]) it is ended as interrupted
/// instead, and this says false.
pub(crate) async fn run(
    capture: Capture,
    mut logs: Vec<Logs>,
    stop: impl Future<Output = Ending>,
) -> bool {
    let mut seen = Seen::starting(now_ms());
    let mut owed = Owed::default();
    // A check was skipped while the last one's write was on its way.
    let mut skipped = false;
    let mut gap: Option<GapReason> = None;
    let mut held = Held::default();
    let mut check = tokio::time::interval(capture.every);
    let mut flush = tokio::time::interval(FLUSH_EVERY);
    for timer in [&mut check, &mut flush] {
        timer.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    }
    let mut selector_known = false;
    // When the workload may be read again to admit a new pod's lines.
    let mut retry = Retry::default();
    // Ended by Stop, not because the recording can never go on.
    let mut stopped = false;
    // Ended because the core that ran it is gone.
    let mut gone = false;
    if capture.bound_workload() {
        for log in &mut logs {
            log.streams.bind();
        }
    }
    // Markers of failed instances' logs that could not be read, until the store takes rows.
    let mut markers: Vec<EventRow> = capture.left_out_marker().into_iter().collect();
    // A check's write the store did not answer in time.
    let mut late: Option<Writing> = None;
    tokio::pin!(stop);
    loop {
        // Stop and the timers come before the logs, so a busy feed never holds a check back.
        tokio::select! {
            biased;
            ending = &mut stop => {
                stopped = ending == Ending::Stop;
                gone = !stopped;
                break;
            }
            _ = check.tick() => {
                // Whether the last write was stored decides what is new: until the store says,
                // nothing is read.
                capture.pay(&mut owed);
                if !settle(&mut late, &mut seen) {
                    tracing::debug!("a recording's check waits for the last one's write");
                    skipped = true;
                    continue;
                }
                if std::mem::take(&mut skipped) {
                    seen.unread();
                }
                let known = Known::of(&logs);
                // What this check finds is remembered as recorded only once the store has it.
                let mut next = seen.clone();
                let sampled = tokio::select! {
                    biased;
                    ending = &mut stop => {
                        stopped = ending == Ending::Stop;
                        gone = !stopped;
                        break;
                    }
                    sampled = capture.sample(known, &mut next) => sampled,
                };
                match sampled {
                    Err(Unavailable::Ended) => break,
                    Err(Unavailable::Gone) => {
                        gone = true;
                        break;
                    }
                    Err(reason) => {
                        seen.unread();
                        capture.pause(&mut gap, gap_reason(reason)).await;
                    }
                    // The workload could not be checked: nothing of this check is the
                    // recording's, and it is read again next time.
                    Ok(Sampled::Skipped(why)) => {
                        tracing::debug!("a recording's check was skipped");
                        seen.unread();
                        // While paused, the gap says it already.
                        if gap.is_none() {
                            owed.missed.push(CheckReads::missed(now_ms(), why));
                            capture.pay(&mut owed);
                        }
                    }
                    Ok(Sampled::Read(batch, reads)) => {
                        // The workload was found unchanged: every pod seen before is its.
                        admit(&mut logs, &mut held);
                        retry = Retry::default();
                        capture.resume(&mut gap).await;
                        // Nothing goes while paused: the store refuses it, and the next check
                        // after the resume reads it again.
                        if gap.is_none() {
                            capture.submit(Batch {
                                lines: held.take(),
                                events: std::mem::take(&mut markers),
                                ..Batch::default()
                            });
                            // Rows queued when a stop comes are stored before the end is.
                            tokio::select! {
                                biased;
                                ending = &mut stop => {
                                    stopped = ending == Ending::Stop;
                                    gone = !stopped;
                                    break;
                                }
                                _ = capture.record(batch, reads, &mut seen, next, &mut late) => {}
                            }
                        } else {
                            seen.unread();
                        }
                    }
                }
            }
            _ = flush.tick(), if gap.is_none() && !held.rows.is_empty() => {
                capture.submit(Batch { lines: held.take(), ..Batch::default() });
            }
            () = ready(&mut logs), if logs.iter().any(|l| !l.ended) => {
                for log in &mut logs {
                    // In steps, so what is held never passes its cap: taking a whole buffer at
                    // once could hold several times that.
                    loop {
                        let room = Room {
                            lines: HELD_LINES.saturating_sub(held.rows.len()),
                            bytes: HELD_BYTES.saturating_sub(held.bytes),
                        };
                        let taken =
                            log.streams.take(&log.tap.lines(), &mut held.rows, now_ms(), room);
                        held.weigh();
                        if gap.is_none() {
                            if held.rows.len() >= FLUSH_LINES || held.bytes >= FLUSH_BYTES {
                                capture.submit(Batch { lines: held.take(), ..Batch::default() });
                            }
                        } else if held.rows.len() >= HELD_LINES
                            || held.bytes + MAX_ROW_BYTES > HELD_BYTES
                        {
                            // Paused too long: these rows are lost, and with them the rest of
                            // their streams.
                            owed.lost += held.lose();
                        }
                        if taken == 0 {
                            break;
                        }
                    }
                    owed.lost += log.streams.take_lost();
                    if let Some(pods) = log.tap.pods() {
                        log.streams.retain(pods);
                        // A workload's pods are known once its selector is: read their events
                        // and usage now, not a whole interval later.
                        if !selector_known && pods.selector.is_some() {
                            selector_known = true;
                            check.reset_immediately();
                        }
                    }
                    let was_ended = log.ended;
                    log.ended = log.tap.state().has_ended();
                    if log.ended && !was_ended {
                        markers.extend(log.missing(now_ms()));
                    }
                    if gap.is_none() && !markers.is_empty() {
                        let events = std::mem::take(&mut markers);
                        capture.submit(Batch { events, ..Batch::default() });
                    }
                }
                capture.pay(&mut owed);
                // A new pod's lines are kept only once the workload is found unchanged after
                // they were seen: a replacement under the name could match its selector. Until
                // then they are held.
                if waiting(&logs) && retry.due() {
                    let bound = tokio::select! {
                        biased;
                        ending = &mut stop => {
                            stopped = ending == Ending::Stop;
                            gone = !stopped;
                            break;
                        }
                        bound = capture.still_bound() => bound,
                    };
                    match bound {
                        Some(true) => {
                            admit(&mut logs, &mut held);
                            retry = Retry::default();
                        }
                        Some(false) => break,
                        None => retry.failed(),
                    }
                }
            }
        }
    }
    if gone {
        // Nothing is checked or kept any more: what waits is lost, as in a crash.
        owed.lost += held.lose();
        capture.interrupt(owed).await;
        return false;
    }
    // What the feeds already read goes too, not only what was taken from them: on a Stop, what
    // waits is kept if the workload is still the one recorded.
    drain(&mut logs, &mut held);
    if stopped && waiting(&logs) {
        let bound = tokio::time::timeout(STOP_CHECK, capture.still_bound()).await;
        if let Ok(Some(true)) = bound {
            admit(&mut logs, &mut held);
        }
    }
    if gap.is_none() {
        capture.submit(Batch {
            lines: held.take(),
            events: markers,
            ..Batch::default()
        });
    } else {
        owed.lost += held.lose();
    }
    for log in &mut logs {
        owed.lost += log.streams.take_lost();
    }
    // Up to its end only if the last check stands and none was missed since.
    let whole = late.is_none() && !skipped;
    let to_end = |to: Option<Since>| {
        whole && matches!(to, Some(Since::At(at)) if (0..=SPAN_STEP_MS).contains(&(now_ms() - at)))
    };
    let read = (to_end(seen.events_to), to_end(seen.usage_to));
    capture.end(owed, read).await
}

/// A check's write on its way to the store.
pub(super) struct Writing {
    answer: BoxFuture<'static, Result<Result<Appended, RecordingError>, RecorderError>>,
    /// What counts as recorded once it is stored.
    next: Seen,
}

/// Takes the answer of the `late` write into `seen`, if it is there. `false` while the store has
/// not said yet.
pub(super) fn settle(late: &mut Option<Writing>, seen: &mut Seen) -> bool {
    let Some(writing) = late else {
        return true;
    };
    let Some(answer) = (&mut writing.answer).now_or_never() else {
        return false;
    };
    match late.take() {
        Some(writing) if was_stored(&answer) => *seen = writing.next,
        _ => seen.unread(),
    }
    true
}

/// Whether a check's write stored its rows: all of them are, or none.
fn was_stored(answer: &Result<Result<Appended, RecordingError>, RecorderError>) -> bool {
    match answer {
        // Rows the database could not take are not stored, though the append answered.
        Ok(Ok(appended)) if appended.unsaved == 0 => return true,
        Ok(Ok(_)) => tracing::debug!("a recording's events and usage were not all stored"),
        Ok(Err(error)) => {
            tracing::debug!(%error, "a recording's events and usage were not stored");
        }
        Err(error) => {
            tracing::debug!(%error, "a recording's events and usage were not stored yet");
        }
    }
    false
}

/// Whether a stream of `logs` waits for a check to admit it.
fn waiting(logs: &[Logs]) -> bool {
    logs.iter()
        .any(|log| log.streams.unadmitted(log.tap.pods().map(|pods| &**pods)))
}

/// Admits every stream `logs` have seen, their held lines into `held`.
fn admit(logs: &mut [Logs], held: &mut Held) {
    for log in logs {
        let pods = log.tap.pods().cloned();
        log.streams.admit(pods.as_deref(), &mut held.rows);
    }
    held.weigh();
}

/// When the workload may be read again to admit a new pod's lines: after a read that failed,
/// later each time, up to a check's interval.
struct Retry {
    failed_at: Option<tokio::time::Instant>,
    wait: Duration,
}

impl Default for Retry {
    fn default() -> Self {
        Retry {
            failed_at: None,
            wait: FLUSH_EVERY,
        }
    }
}

impl Retry {
    fn due(&self) -> bool {
        self.failed_at.is_none_or(|at| at.elapsed() >= self.wait)
    }

    fn failed(&mut self) {
        if self.failed_at.is_some() {
            self.wait = (self.wait * 2).min(SAMPLE_EVERY);
        }
        self.failed_at = Some(tokio::time::Instant::now());
    }
}

/// Takes what `logs` have read, and what their feeds have ready, into `held`, without waiting for
/// more.
fn drain(logs: &mut [Logs], held: &mut Held) {
    let mut cx = std::task::Context::from_waker(std::task::Waker::noop());
    for log in logs {
        for _ in 0..STOP_POLLS {
            log.streams
                .take(&log.tap.lines(), &mut held.rows, now_ms(), Room::ANY);
            if log.ended || log.tap.poll(&mut *log.feed, &mut cx).is_pending() {
                break;
            }
            log.ended = log.tap.state().has_ended();
        }
        log.streams
            .take(&log.tap.lines(), &mut held.rows, now_ms(), Room::ANY);
    }
    held.weigh();
}

/// `batch` in parts of at most [`SUBMIT_BYTES`] of lines each, in order. The first part has the
/// events and samples.
pub(super) fn split(mut batch: Batch) -> Vec<Batch> {
    let mut parts = Vec::new();
    let mut part = Vec::new();
    let mut bytes = 0;
    for line in std::mem::take(&mut batch.lines) {
        let size = row_bytes(&line);
        if !part.is_empty() && bytes + size > SUBMIT_BYTES {
            let lines = std::mem::take(&mut part);
            parts.push(Batch {
                lines,
                ..std::mem::take(&mut batch)
            });
            bytes = 0;
        }
        bytes += size;
        part.push(line);
    }
    batch.lines = part;
    parts.push(batch);
    parts
}

/// Ready once any of `logs` made progress.
async fn ready(logs: &mut [Logs]) {
    std::future::poll_fn(|cx| {
        let mut progressed = false;
        for log in logs.iter_mut().filter(|l| !l.ended) {
            progressed |= log.tap.poll(&mut *log.feed, cx).is_ready();
        }
        if progressed {
            std::task::Poll::Ready(())
        } else {
            std::task::Poll::Pending
        }
    })
    .await;
}

fn gap_reason(reason: Unavailable) -> GapReason {
    match reason {
        Unavailable::SignInNeeded => GapReason::SignInNeeded,
        _ => GapReason::Disconnected,
    }
}

/// What the log feeds know of the recording's pods, for a check.
#[derive(Default)]
struct Known {
    /// The workload's selector, once read.
    selector: Option<String>,
    /// The pods streamed now.
    streamed: HashSet<String>,
}

impl Known {
    fn of(logs: &[Logs]) -> Self {
        let mut known = Known::default();
        for pods in logs.iter().filter_map(|l| l.tap.pods()) {
            if known.selector.is_none() {
                known.selector.clone_from(&pods.selector);
            }
            known
                .streamed
                .extend(pods.streams.iter().map(|s| s.source.pod().to_owned()));
        }
        known
    }
}

/// The pods a check found: by name, with each one's uid where it was listed.
#[derive(Default)]
pub(crate) struct Pods {
    pub names: HashSet<String>,
    pub uids: HashSet<String>,
}

/// Whether a check knows which pods are the recording's.
enum PodsTold {
    Yes,
    /// The workload's selector is not read yet.
    NotYet,
    /// They could not be read.
    No(Missed),
}

impl PodsTold {
    /// How a track that was read went. What is read is matched with the pods, so without their
    /// list a new pod's rows were left out: the track was not read whole.
    fn read(&self) -> Option<Result<(), Missed>> {
        match self {
            PodsTold::Yes => Some(Ok(())),
            PodsTold::NotYet => None,
            PodsTold::No(missed) => Some(Err(*missed)),
        }
    }
}

impl Capture {
    /// Queues `batch`, in parts the writer's queue can take.
    fn submit(&self, batch: Batch) {
        for part in split(batch) {
            self.send(part);
        }
    }

    fn send(&self, batch: Batch) {
        if batch.rows() == 0 {
            return;
        }
        if self.recorder.submit(self.id, &self.identity, batch) == Submitted::Dropped {
            tracing::debug!("the recordings queue is full; rows were dropped and counted");
        }
    }

    /// Writes a check's events and samples, and how its reads went, waiting at most
    /// [`WRITE_WAIT`] for the store. Only once the store has them is `next` what was recorded:
    /// rows the store did not take are read again next check. A write not answered by then is
    /// left in `late`, for [`settle`]: it is neither lost nor made twice. Says whether the rows
    /// are stored.
    pub(super) async fn record(
        &self,
        batch: Batch,
        reads: CheckReads,
        seen: &mut Seen,
        next: Seen,
        late: &mut Option<Writing>,
    ) -> bool {
        let (id, identity) = (self.id, self.identity.clone());
        let answer = self
            .recorder
            .call(move |s| s.append_check(id, &identity, batch, reads));
        let mut writing = Writing {
            answer: answer.boxed(),
            next,
        };
        match tokio::time::timeout(WRITE_WAIT, &mut writing.answer).await {
            Ok(answer) => {
                let stored = was_stored(&answer);
                if stored {
                    *seen = writing.next;
                } else {
                    seen.unread();
                }
                stored
            }
            Err(_) => {
                tracing::debug!("the recordings writer is busy; a check's write waits");
                *late = Some(writing);
                false
            }
        }
    }

    /// Tells the store what is `owed`. Never waits: with no room in the writer's queue it stays
    /// owed, for the next call.
    fn pay(&self, owed: &mut Owed) {
        if owed.is_empty() {
            return;
        }
        let (id, debt) = (self.id, std::mem::take(owed));
        let sent = debt.clone();
        let call = self.recorder.call(move |s| sent.pay(s, id));
        if let Some(Err(RecorderError::Busy)) = call.now_or_never() {
            *owed = debt;
        }
    }

    /// The marker saying how many failed instances' logs are not read, if any.
    fn left_out_marker(&self) -> Option<EventRow> {
        if self.earlier_left_out == 0 {
            return None;
        }
        let (object_kind, object_name) = match &self.watched {
            Watched::Workload { kind, name, .. } => (kind.clone(), name.clone()),
            Watched::Pod(name) => ("Pod".to_owned(), name.clone()),
            Watched::Selector(selector) => ("Pods".to_owned(), selector.clone()),
        };
        Some(EventRow {
            at_ms: now_ms(),
            kind: EventKind::Warning,
            reason: EARLIER_LOGS_MISSING.to_owned(),
            object_kind,
            object_name,
            message: markers::left_out_message(self.earlier_left_out),
            count: 1,
        })
    }

    /// Ends the recording in the store, trying again while the writer is busy. Says whether it
    /// was recorded.
    async fn end(&self, mut owed: Owed, (events, usage): (bool, bool)) -> bool {
        let id = self.id;
        for _ in 0..STOP_TRIES {
            let debt = std::mem::take(&mut owed);
            let sent = debt.clone();
            let ended = self.recorder.call(move |s| {
                sent.pay(s, id);
                s.stop(id, now_ms())?;
                s.read_to_end(id, events, usage);
                Ok::<_, RecordingError>(())
            });
            match ended.await {
                Ok(Ok(())) => return true,
                Ok(Err(error)) => tracing::warn!(%error, "a recording could not be ended"),
                Err(RecorderError::Closed) => return false,
                Err(error) => {
                    // The writer never took the call.
                    owed = debt;
                    tracing::debug!(%error, "a recording could not be ended yet");
                }
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        false
    }

    /// Ends the recording as interrupted, once: the core that ran it is gone, so there is no
    /// waiting for a busy writer.
    async fn interrupt(&self, owed: Owed) {
        let id = self.id;
        let ended = self.recorder.call(move |s| {
            owed.pay(s, id);
            s.interrupt(id)
        });
        match ended.await {
            Ok(Ok(())) | Err(super::RecorderError::Closed) => {}
            Ok(Err(error)) => tracing::warn!(%error, "a recording could not be ended"),
            Err(error) => tracing::debug!(%error, "a recording could not be ended"),
        }
    }

    /// Opens a gap, unless one is open. One opened while the cluster was disconnected becomes one
    /// for a sign-in once that is what it waits for, and stays so until the recording goes on:
    /// trying to connect does not make it another pause.
    async fn pause(&self, gap: &mut Option<GapReason>, reason: GapReason) {
        if *gap == Some(GapReason::SignInNeeded) || *gap == Some(reason) {
            return;
        }
        let (id, from_ms) = (self.id, now_ms());
        let paused = self.recorder.call(move |s| s.pause(id, reason, from_ms));
        let paused = paused.await;
        // Also when the store could not take it, as on a full disk: nothing is recorded either way.
        if matches!(paused, Ok(Ok(()))) {
            self.tell(Some(Gap {
                from_ms,
                to_ms: None,
                reason,
            }));
        }
        match paused {
            Ok(Ok(())) => *gap = Some(reason),
            Ok(Err(error)) => tracing::warn!(%error, "a recording could not be paused"),
            Err(error) => tracing::warn!(%error, "a recording could not be paused"),
        }
    }

    /// Tells of a pause, or that it ended, unless that was told: a pause that waits for a sign-in
    /// stays one, as in [`Self::pause`].
    fn tell(&self, gap: Option<Gap>) {
        let reason = gap.map(|gap| gap.reason);
        let mut told = self.told.lock().unwrap_or_else(|e| e.into_inner());
        let same = *told == reason;
        if same || (*told == Some(GapReason::SignInNeeded) && reason.is_some()) {
            return;
        }
        *told = reason;
        drop(told);
        (self.on_pause)(gap);
    }

    /// Closes the open gap, if any. The gap stays open if the store did not take it.
    async fn resume(&self, gap: &mut Option<GapReason>) {
        if gap.is_none() {
            // One the store never took ends too.
            self.tell(None);
            return;
        }
        let id = self.id;
        match self.recorder.call(move |s| s.resume(id, now_ms())).await {
            Ok(Ok(())) => {
                *gap = None;
                self.tell(None);
            }
            Ok(Err(error)) => tracing::warn!(%error, "a recording could not be resumed"),
            Err(error) => tracing::warn!(%error, "a recording could not be resumed"),
        }
    }

    /// One check: the recording's events and its pods' usage not recorded yet, and how each read
    /// went. A refused credential is [`Unavailable::SignInNeeded`]; any other failure leaves only
    /// that part out until the next check. [`Sampled::Skipped`] when the workload the recording
    /// is bound to could not be checked, before or after the read: its selector may match a
    /// replacement's pods by then.
    async fn sample(&self, known: Known, seen: &mut Seen) -> Result<Sampled, Unavailable> {
        let end = tokio::time::Instant::now() + READ_TIMEOUT;
        let lists_end = end - VERIFY_SHARE;
        let pods_end = lists_end - LIST_SHARE;
        let Ok(client) = tokio::time::timeout_at(pods_end, (self.clients)()).await else {
            return Ok(Sampled::Skipped(Missed::Failed));
        };
        let client = client?;
        if let Some(why) = self.check_workload(&client, pods_end).await? {
            return Ok(Sampled::Skipped(why));
        }
        let (pods, told, left_out) = self.pods(&client, known, pods_end).await?;
        let now = now_ms();
        let api = Api::<Event>::namespaced(client.clone(), &self.namespace);
        let events = pages(
            |p| {
                let api = api.clone();
                async move { api.list(&p).await }
            },
            ListParams::default(),
        );
        let usage = fetch_pod_metrics(&client, Some(&self.namespace));
        // Side by side: one that hangs never costs the check the other.
        let (events, usage) = tokio::join!(
            tokio::time::timeout_at(lists_end, events),
            tokio::time::timeout_at(lists_end, usage),
        );
        let mut batch = Batch::default();
        let mut reads = CheckReads {
            at_ms: now,
            pods_left_out: left_out,
            ..CheckReads::default()
        };
        match events {
            Ok(Ok((events, complete))) => {
                batch.events = seen.events(&events, &self.watched, &pods, complete, now);
                reads.events = if !complete {
                    Some(Err(Missed::TooMany))
                } else if matches!(self.watched, Watched::Pod(_)) {
                    // One pod's events are told by the uid it is bound to, or its name.
                    Some(Ok(()))
                } else {
                    told.read()
                };
            }
            Ok(Err(error)) => {
                signed_out(&error)?;
                reads.events = Some(Err(Missed::of_kube(&error)));
                tracing::debug!(error = %crate::cluster::error_chain(&error), "events not read");
            }
            Err(_) => {
                reads.events = Some(Err(Missed::Failed));
                tracing::debug!("events were not read in time");
            }
        }
        match usage {
            Ok(Ok(list)) => {
                if matches!(told, PodsTold::Yes) {
                    seen.keep_samples_of(&pods.names);
                }
                batch.samples = seen.samples(&list.items, &pods.names, now);
                reads.usage = told.read();
            }
            Ok(Err(error)) => {
                reads.usage = Some(Err(Missed::of_metrics(&error)));
                if !matches!(error, MetricsError::NotInstalled) {
                    tracing::debug!(%error, "pod usage not read");
                }
            }
            Err(_) => {
                reads.usage = Some(Err(Missed::Failed));
                tracing::debug!("pod usage was not read in time");
            }
        }
        // Pods left out had events and usage of their own.
        let all_pods = left_out.is_none_or(|n| n == 0);
        reads.events_since = covered(&mut seen.events_to, reads.events, all_pods, now);
        reads.usage_since = covered(&mut seen.usage_to, reads.usage, all_pods, now);
        if self.bound_workload()
            && let Some(why) = self.check_workload(&client, end).await?
        {
            return Ok(Sampled::Skipped(why));
        }
        Ok(Sampled::Read(batch, reads))
    }

    /// The recording follows a workload by the uid it was started with.
    fn bound_workload(&self) -> bool {
        matches!(&self.watched, Watched::Workload { uid: Some(_), .. })
    }

    /// Whether the workload the recording follows still has its uid: `None` when that could
    /// not be read in time, so nothing is admitted until it is.
    async fn still_bound(&self) -> Option<bool> {
        let read = async {
            let client = (self.clients)().await.ok()?;
            match self.check_workload_read(&client).await {
                Ok(same) => Some(same),
                Err(error) => {
                    tracing::debug!(error = %crate::cluster::error_chain(&error), "workload not read");
                    None
                }
            }
        };
        tokio::time::timeout(READ_TIMEOUT, read)
            .await
            .ok()
            .flatten()
    }

    /// Whether the workload is still the one the recording was started on, by uid; `true` when
    /// it is not bound to one.
    async fn check_workload_read(&self, client: &kube::Client) -> Result<bool, kube::Error> {
        let Watched::Workload {
            kind,
            name,
            uid: Some(uid),
        } = &self.watched
        else {
            return Ok(true);
        };
        let found = workload_uid(client.clone(), &self.namespace, kind, name).await?;
        Ok(found.as_deref() == Some(uid.as_str()))
    }

    /// Ends the recording once the workload it was started on, by uid, is gone or another object
    /// took its name: its selector could match the replacement's pods. Why, when it could not be
    /// read by `until`, which says nothing either way: nothing read now is kept.
    async fn check_workload(
        &self,
        client: &kube::Client,
        until: tokio::time::Instant,
    ) -> Result<Option<Missed>, Unavailable> {
        match tokio::time::timeout_at(until, self.check_workload_read(client)).await {
            Ok(Ok(true)) => Ok(None),
            Ok(Ok(false)) => Err(Unavailable::Ended),
            Ok(Err(error)) => {
                signed_out(&error)?;
                tracing::debug!(error = %crate::cluster::error_chain(&error), "workload not read");
                Ok(Some(Missed::of_workload(&error)))
            }
            Err(_) => {
                tracing::debug!("the workload was not read in time");
                Ok(Some(Missed::WorkloadFailed))
            }
        }
    }

    /// The recording's pods now. A single pod is bound to the uid of [`Capture::pod_pin`], and
    /// [`Unavailable::Ended`] once that pod is gone or replaced. Also whether they could be told,
    /// and how many were left out at the pod limit, when they were listed. Not read by `until`
    /// is not read.
    async fn pods(
        &self,
        client: &kube::Client,
        known: Known,
        until: tokio::time::Instant,
    ) -> Result<(Pods, PodsTold, Option<usize>), Unavailable> {
        let selector = match &self.watched {
            Watched::Pod(name) => {
                let api = Api::<Pod>::namespaced(client.clone(), &self.namespace);
                let mut told = PodsTold::Yes;
                let read = tokio::time::timeout_at(until, api.get_metadata_opt(name)).await;
                let found = match read {
                    Ok(Ok(pod)) => Some(pod.and_then(|p| p.metadata.uid)),
                    Err(_) => {
                        tracing::debug!("the pod was not read in time");
                        told = PodsTold::No(Missed::PodsFailed);
                        None
                    }
                    Ok(Err(error)) => {
                        signed_out(&error)?;
                        tracing::debug!(error = %crate::cluster::error_chain(&error), "pod not read");
                        told = PodsTold::No(Missed::of_pods(&error));
                        None
                    }
                };
                let pods = single_pod(name, &self.pod_pin, found.clone());
                // The pod it was bound to is gone, or another took its name: it ends, as a
                // workload's recording does. Not read says nothing either way.
                let bound = self.pod_pin.get().cloned().flatten();
                if let (Some(bound), Some(now)) = (bound, found)
                    && now.as_deref() != Some(bound.as_str())
                {
                    return Err(Unavailable::Ended);
                }
                return Ok((pods, told, None));
            }
            Watched::Selector(selector) => Some(selector.clone()),
            Watched::Workload { .. } => known.selector,
        };
        let Some(selector) = selector.filter(|s| !s.trim().is_empty()) else {
            return Ok((Pods::default(), PodsTold::NotYet, None));
        };
        let api = Api::<Pod>::namespaced(client.clone(), &self.namespace);
        let params = ListParams::default().labels(&selector);
        let listed = pages(
            |p| {
                let api = api.clone();
                async move { api.list_metadata(&p).await }
            },
            params,
        );
        let missed = match tokio::time::timeout_at(until, listed).await {
            Ok(Ok((list, complete))) => {
                let left_out = list.len().saturating_sub(self.max_pods);
                let listed = list.into_iter().map(|p| p.metadata);
                let pods = capped(listed, &known.streamed, self.max_pods);
                let told = if complete {
                    PodsTold::Yes
                } else {
                    PodsTold::No(Missed::TooMany)
                };
                return Ok((pods, told, Some(left_out)));
            }
            Ok(Err(error)) => {
                signed_out(&error)?;
                tracing::debug!(error = %crate::cluster::error_chain(&error), "pods not read");
                Missed::of_pods(&error)
            }
            Err(_) => {
                tracing::debug!("the pods were not read in time");
                Missed::PodsFailed
            }
        };
        // The pods streamed are still the recording's.
        let pods = Pods {
            names: known.streamed,
            uids: HashSet::new(),
        };
        Ok((pods, PodsTold::No(missed), None))
    }
}

/// From when on a check that read a track says all that happened, `to` being up to when the last
/// one did; and moves `to` on. A check that did not read it whole says nothing, and the next one
/// starts anew.
fn covered(
    to: &mut Option<Since>,
    read: Option<Result<(), Missed>>,
    all_pods: bool,
    at_ms: i64,
) -> Option<Since> {
    if !(read? == Ok(()) && all_pods) {
        *to = None;
        return None;
    }
    let near = |last: i64| (0..=SPAN_STEP_MS).contains(&(at_ms - last));
    let since = match *to {
        Some(Since::Start(last) | Since::At(last)) if near(last) => to.take(),
        _ => None,
    };
    *to = Some(Since::At(at_ms));
    Some(since.unwrap_or(Since::At(at_ms)))
}

/// The uid of workload `name` of `kind` in `namespace` now; `None` when there is none.
async fn workload_uid(
    client: kube::Client,
    namespace: &str,
    kind: &str,
    name: &str,
) -> Result<Option<String>, kube::Error> {
    use k8s_openapi::api::apps::v1::{DaemonSet, Deployment, ReplicaSet, StatefulSet};
    use k8s_openapi::api::batch::v1::Job;
    async fn of<K>(
        client: kube::Client,
        namespace: &str,
        name: &str,
    ) -> Result<Option<String>, kube::Error>
    where
        K: kube::Resource<Scope = k8s_openapi::NamespaceResourceScope>
            + Clone
            + std::fmt::Debug
            + serde::de::DeserializeOwned,
        K::DynamicType: Default,
    {
        let meta = Api::<K>::namespaced(client, namespace)
            .get_metadata_opt(name)
            .await?;
        Ok(meta.and_then(|m| m.metadata.uid))
    }
    match kind {
        "Deployment" => of::<Deployment>(client, namespace, name).await,
        "StatefulSet" => of::<StatefulSet>(client, namespace, name).await,
        "DaemonSet" => of::<DaemonSet>(client, namespace, name).await,
        "ReplicaSet" => of::<ReplicaSet>(client, namespace, name).await,
        "Job" => of::<Job>(client, namespace, name).await,
        // Not a kind a recording follows: nothing to tell.
        _ => Ok(None),
    }
}

/// The recording's pod `name`, `found` with this uid now, or not read (`None`). The first uid
/// found, here or by the pod's log feeds, binds the recording through `pin`: from then on only
/// the pod with that uid is the recording's. A new pod of the same name is not, and neither are
/// its events or usage; nor is the pod under that name when it could not be read.
pub(crate) fn single_pod(name: &str, pin: &PodPin, found: Option<Option<String>>) -> Pods {
    if let Some(Some(uid)) = &found {
        let _ = pin.set(Some(uid.clone()));
    }
    let Some(Some(uid)) = pin.get().cloned() else {
        // Not bound yet: by name, as the pod's events say.
        return Pods {
            names: HashSet::from([name.to_owned()]),
            uids: HashSet::new(),
        };
    };
    let ours = matches!(&found, Some(Some(now)) if *now == uid);
    Pods {
        names: if ours {
            HashSet::from([name.to_owned()])
        } else {
            HashSet::new()
        },
        uids: HashSet::from([uid]),
    }
}

/// At most `max` of the pods `listed`: those `streamed` first, then the rest by name.
fn capped(
    listed: impl Iterator<Item = k8s_openapi::apimachinery::pkg::apis::meta::v1::ObjectMeta>,
    streamed: &HashSet<String>,
    max: usize,
) -> Pods {
    let mut listed: Vec<_> = listed.filter(|meta| meta.name.is_some()).collect();
    listed.sort_by_key(|meta| {
        (
            !streamed.contains(meta.name.as_deref().unwrap_or("")),
            meta.name.clone(),
        )
    });
    let mut pods = Pods::default();
    for meta in listed.into_iter().take(max) {
        pods.names.extend(meta.name);
        pods.uids.extend(meta.uid);
    }
    pods
}

/// Every page of a list, up to [`LIST_PAGES`] of [`LIST_LIMIT`] items, and whether that was all.
pub(crate) async fn pages<T, F, Fut>(
    list: F,
    params: ListParams,
) -> Result<(Vec<T>, bool), kube::Error>
where
    T: Clone,
    F: Fn(ListParams) -> Fut,
    Fut: Future<Output = Result<ObjectList<T>, kube::Error>>,
{
    let mut params = params.limit(LIST_LIMIT);
    let mut items = Vec::new();
    for _ in 0..LIST_PAGES {
        let page = list(params.clone()).await?;
        items.extend(page.items);
        match page.metadata.continue_.filter(|t| !t.is_empty()) {
            Some(token) => params = params.continue_token(&token),
            None => return Ok((items, true)),
        }
    }
    Ok((items, false))
}

/// [`Unavailable::SignInNeeded`] for an error that says the credential is no good.
fn signed_out(error: &kube::Error) -> Result<(), Unavailable> {
    match error {
        kube::Error::Auth(_) => Err(Unavailable::SignInNeeded),
        kube::Error::Api(status) if status.code == 401 => Err(Unavailable::SignInNeeded),
        _ => Ok(()),
    }
}

/// How many more lines, and bytes of them, one take may add.
#[derive(Debug, Clone, Copy)]
pub(super) struct Room {
    pub lines: usize,
    pub bytes: usize,
}

impl Room {
    pub(super) const ANY: Room = Room {
        lines: usize::MAX,
        bytes: usize::MAX,
    };
}

/// Each log stream's run, so every line of a stream goes through the same [`LogSource`].
pub(super) struct Streams {
    /// The id of the next line to take.
    next: LineId,
    /// By the address of the stream's [`LineSource`], which is held here so the address is not
    /// reused while the entry lives.
    runs: HashMap<usize, (Arc<LineSource>, LogSource)>,
    /// What lines without a source (a single container's) are tagged as.
    untagged: Arc<LineSource>,
    /// For a recording bound to a workload's uid, the streams whose lines it keeps: those seen
    /// before a check found the workload still had that uid, by the address of their
    /// [`LineSource`], held so the address is not reused. `None` keeps every stream's lines.
    admitted: Option<HashMap<usize, Arc<LineSource>>>,
    /// Lines of streams not admitted yet, held until a check admits them, by the same key. A
    /// stream whose pod is gone before any check stays here until one does.
    parked: HashMap<usize, Parked>,
    /// Lines and bytes parked in all, at most [`PARKED_LINES`] and [`PARKED_BYTES`].
    parked_lines: usize,
    parked_bytes: usize,
    /// Lines lost before they became rows, not counted on the recording yet.
    lost: u64,
}

/// Most lines, and bytes of them, held for streams not admitted yet. Past either, a stream's
/// further lines are lost, and with them the rest of its run.
const PARKED_LINES: usize = 5_000;
const PARKED_BYTES: usize = 2 * 1024 * 1024;

/// A stream's lines held until it is admitted.
struct Parked {
    tag: Arc<LineSource>,
    lines: Vec<ParkedLine>,
    /// A line was dropped at the cap: from there on the stream stores nothing.
    lost: bool,
    /// Lines were missed after the last one parked: what follows is after a loss.
    loss_pending: bool,
}

impl Parked {
    fn new(tag: &Arc<LineSource>) -> Self {
        Parked {
            tag: tag.clone(),
            lines: Vec::new(),
            lost: false,
            loss_pending: false,
        }
    }
}

struct ParkedLine {
    at_ms: i64,
    text: String,
    truncated: bool,
    /// Lines may be missing before this one.
    after_loss: bool,
}

impl Streams {
    pub(super) fn new(untagged: LineSource) -> Self {
        Streams {
            next: 0,
            runs: HashMap::new(),
            untagged: Arc::new(untagged),
            admitted: None,
            parked: HashMap::new(),
            parked_lines: 0,
            parked_bytes: 0,
            lost: 0,
        }
    }

    /// Keeps only the lines of streams [`Self::admit`] admits from now on; the others' wait.
    pub(super) fn bind(&mut self) {
        self.admitted.get_or_insert_with(HashMap::new);
    }

    /// Whether a stream waits to be admitted: lines are parked for it, or `pods` lists it.
    pub(super) fn unadmitted(&self, pods: Option<&PodSetStatus>) -> bool {
        self.admitted.as_ref().is_some_and(|admitted| {
            !self.parked.is_empty()
                || pods.is_some_and(|pods| {
                    pods.streams
                        .iter()
                        .any(|s| !admitted.contains_key(&(Arc::as_ptr(&s.source) as usize)))
                })
        })
    }

    /// Admits every stream seen so far, listed in `pods` or with lines parked: the workload was
    /// found unchanged after they were seen. Their parked lines become rows in `out`, in order.
    pub(super) fn admit(&mut self, pods: Option<&PodSetStatus>, out: &mut Vec<LogRow>) {
        let Some(admitted) = &mut self.admitted else {
            return;
        };
        for stream in pods.iter().flat_map(|p| p.streams.iter()) {
            admitted.insert(Arc::as_ptr(&stream.source) as usize, stream.source.clone());
        }
        let parked = std::mem::take(&mut self.parked);
        (self.parked_lines, self.parked_bytes) = (0, 0);
        for (key, parked) in parked {
            if let Some(admitted) = &mut self.admitted {
                admitted.insert(key, parked.tag.clone());
            }
            let run = self.run(&parked.tag);
            for line in parked.lines {
                if line.after_loss {
                    run.lose_next();
                }
                out.push(run.row(line.at_ms, line.text, line.truncated));
            }
            if parked.lost || parked.loss_pending {
                run.lose_next();
            }
        }
    }

    /// Holds `line` of a stream not admitted yet, within the caps.
    fn park(&mut self, tag: &Arc<LineSource>, line: ParkedLine) {
        let key = Arc::as_ptr(tag) as usize;
        let size = line.text.len() + ROW_BYTES;
        let full = self.parked_lines >= PARKED_LINES || self.parked_bytes + size > PARKED_BYTES;
        let parked = self.parked.entry(key).or_insert_with(|| Parked::new(tag));
        if full || parked.lost {
            parked.lost = true;
            self.lost += 1;
            return;
        }
        let mut line = line;
        line.after_loss |= std::mem::take(&mut parked.loss_pending);
        parked.lines.push(line);
        self.parked_lines += 1;
        self.parked_bytes += size;
    }

    /// The lines lost before they became rows since the last call.
    fn take_lost(&mut self) -> u64 {
        std::mem::take(&mut self.lost)
    }

    fn run(&mut self, tag: &Arc<LineSource>) -> &LogSource {
        let key = Arc::as_ptr(tag) as usize;
        &self
            .runs
            .entry(key)
            .or_insert_with(|| (tag.clone(), LogSource::new(tag.pod(), tag.container())))
            .1
    }

    /// Makes rows of the lines `lines` has that were not taken yet. Lines the buffer dropped
    /// before they were taken are a loss in every stream. So is a reconnect that could not find
    /// where its stream left off: lines may be missing before its next line, whether or not the
    /// view was told.
    ///
    /// Takes no more than `room` allows, and says how many lines it took: the rest wait in the
    /// buffer for the next call.
    pub(super) fn take(
        &mut self,
        lines: &LogLines,
        out: &mut Vec<LogRow>,
        now_ms: i64,
        room: Room,
    ) -> usize {
        if lines.first_id() > self.next {
            for (_, run) in self.runs.values() {
                run.lose_next();
            }
            for parked in self.parked.values_mut() {
                parked.loss_pending = true;
            }
            self.lost += lines.first_id() - self.next;
            self.next = lines.first_id();
        }
        let (mut taken, mut rows, mut bytes) = (0, 0, 0);
        for (id, line) in lines.range(self.next, lines.end_id()) {
            let size = line.text.len() + ROW_BYTES;
            if rows >= room.lines || bytes + size > room.bytes {
                self.next = id;
                return taken;
            }
            taken += 1;
            let tag = line.source.clone().unwrap_or_else(|| self.untagged.clone());
            if !self.admits(&tag) {
                // A stream of a pod that may be another workload's: held until a check says.
                let notice = line.timestamp.is_none() && &*line.text == RESUME_GAP_NOTICE;
                if notice {
                    self.park_loss(&tag);
                } else {
                    let at_ms = line.timestamp.map_or(now_ms, |t| t.as_millisecond());
                    self.park(
                        &tag,
                        ParkedLine {
                            at_ms,
                            text: line.text.to_string(),
                            truncated: line.truncated,
                            after_loss: line.after_gap,
                        },
                    );
                }
                continue;
            }
            let run = self.run(&tag);
            if line.timestamp.is_none() && &*line.text == RESUME_GAP_NOTICE {
                run.lose_next();
                continue;
            }
            if line.after_gap {
                run.lose_next();
            }
            let at_ms = line.timestamp.map_or(now_ms, |t| t.as_millisecond());
            out.push(run.row(at_ms, line.text.to_string(), line.truncated));
            rows += 1;
            bytes += size;
        }
        self.next = self.next.max(lines.end_id());
        taken
    }

    /// Lines of a stream not admitted yet were missed: what follows is after a loss.
    fn park_loss(&mut self, tag: &Arc<LineSource>) {
        let key = Arc::as_ptr(tag) as usize;
        // The next parked line, or the run once admitted, starts after the loss.
        self.parked
            .entry(key)
            .or_insert_with(|| Parked::new(tag))
            .loss_pending = true;
    }

    fn admits(&self, tag: &Arc<LineSource>) -> bool {
        let key = Arc::as_ptr(tag) as usize;
        self.admitted
            .as_ref()
            .is_none_or(|admitted| admitted.contains_key(&key) || Arc::ptr_eq(tag, &self.untagged))
    }

    /// Forgets the runs of streams the feed dropped: they send nothing more.
    pub(super) fn retain(&mut self, pods: &PodSetStatus) {
        let live: HashSet<usize> = pods
            .streams
            .iter()
            .map(|s| Arc::as_ptr(&s.source) as usize)
            .collect();
        let untagged = Arc::as_ptr(&self.untagged) as usize;
        self.runs
            .retain(|key, _| live.contains(key) || *key == untagged);
        if let Some(admitted) = &mut self.admitted {
            admitted.retain(|key, _| live.contains(key));
        }
        // A gone stream's mark of lost lines means nothing more: it sends no line it would come
        // before. What it parked stays, for an admission to keep, and is within the caps: so at
        // most one entry a parked line, and one a live stream.
        self.parked
            .retain(|key, parked| live.contains(key) || !parked.lines.is_empty());
    }

    #[cfg(test)]
    pub(super) fn runs(&self) -> usize {
        self.runs.len()
    }

    #[cfg(test)]
    pub(super) fn parked_streams(&self) -> usize {
        self.parked.len()
    }
}

/// What was recorded already, so a row read again is not stored twice.
#[derive(Default, Clone)]
pub(super) struct Seen {
    /// Each event's uid and count as last listed: one listed again unchanged is not new.
    events: HashSet<(String, i32)>,
    /// The uids of the recording's pods, with when each was last listed.
    pods: HashMap<String, i64>,
    /// Each pod's last sample time: metrics-server answers with the same sample until its next
    /// scrape.
    samples: HashMap<String, i64>,
    /// Up to when every event, and every sample, was read, by a run of checks with no break.
    events_to: Option<Since>,
    usage_to: Option<Since>,
}

impl Seen {
    /// Of a recording that starts at `now_ms`: its first check reads what happened since.
    fn starting(now_ms: i64) -> Self {
        Seen {
            events_to: Some(Since::Start(now_ms)),
            usage_to: Some(Since::Start(now_ms)),
            ..Seen::default()
        }
    }

    /// A check was skipped, or nothing of it was stored: what the next one reads does not go on
    /// from the last.
    fn unread(&mut self) {
        (self.events_to, self.usage_to) = (None, None);
    }

    /// Rows for the events of `watched` or of its pods not recorded before. A pod's event
    /// counts by the pod's uid while it was listed lately, so a pod deleted since keeps its
    /// events and a new pod of the same name does not take its predecessor's; by name where the
    /// pod or the event has no uid. `complete` says the list held every event.
    pub(super) fn events(
        &mut self,
        list: &[Event],
        watched: &Watched,
        pods: &Pods,
        complete: bool,
        now_ms: i64,
    ) -> Vec<EventRow> {
        let recent = i64::try_from(RECENT_POD.as_millis()).unwrap_or(i64::MAX);
        for uid in &pods.uids {
            self.pods.insert(uid.clone(), now_ms);
        }
        self.pods
            .retain(|_, seen| now_ms.saturating_sub(*seen) <= recent);
        let mut rows = Vec::new();
        let mut listed = HashSet::new();
        for event in list {
            let object = &event.involved_object;
            let (Some(kind), Some(name)) = (object.kind.as_deref(), object.name.as_deref()) else {
                continue;
            };
            let ours = match watched {
                Watched::Workload {
                    kind: k,
                    name: n,
                    uid: bound,
                } => {
                    kind == k
                        && name == n
                        && bound
                            .as_deref()
                            .is_none_or(|bound| object.uid.as_deref() == Some(bound))
                }
                Watched::Pod(_) | Watched::Selector(_) => false,
            } || (kind == "Pod"
                && match object.uid.as_deref() {
                    Some(uid) if !pods.uids.is_empty() || !self.pods.is_empty() => {
                        self.pods.contains_key(uid)
                    }
                    _ => pods.names.contains(name),
                });
            let Some(uid) = event.metadata.uid.clone() else {
                continue;
            };
            if !ours {
                continue;
            }
            let count = event_count(event);
            let key = (uid, count);
            if !self.events.contains(&key) {
                rows.push(event_row(event, kind, name, count));
            }
            listed.insert(key);
        }
        // An event gone from the list does not come back: only what is listed needs
        // remembering. A list cut short keeps what it did not reach.
        if complete || self.events.len() + listed.len() > MAX_SEEN_EVENTS {
            self.events = listed;
        } else {
            self.events.extend(listed);
        }
        rows
    }

    #[cfg(test)]
    pub(super) fn remembered(&self) -> usize {
        self.events.len()
    }

    /// Forgets the last sample times of all but `pods`, the recording's as listed now. Not for a
    /// check that could not tell the pods: the same scrape would then be stored again.
    pub(super) fn keep_samples_of(&mut self, pods: &HashSet<String>) {
        self.samples.retain(|pod, _| pods.contains(pod));
    }

    /// Rows for the samples of `pods` newer than the last recorded for each.
    pub(super) fn samples(
        &mut self,
        list: &[PodMetrics],
        pods: &HashSet<String>,
        now_ms: i64,
    ) -> Vec<SampleRow> {
        let mut rows = Vec::new();
        for metrics in list.iter().filter(|m| pods.contains(&m.name)) {
            let at_ms = metrics.timestamp.map_or(now_ms, |t| t.as_millisecond());
            if self
                .samples
                .get(&metrics.name)
                .is_some_and(|&last| last >= at_ms)
            {
                continue;
            }
            self.samples.insert(metrics.name.clone(), at_ms);
            let usage = metrics.total();
            rows.push(SampleRow {
                at_ms,
                pod: metrics.name.clone(),
                cpu_millicores: i64::try_from(usage.cpu.millis()).unwrap_or(i64::MAX),
                memory_bytes: i64::try_from(usage.memory.bytes()).unwrap_or(i64::MAX),
            });
        }
        rows
    }
}

/// How many times the event happened: an event series counts in `series`.
fn event_count(event: &Event) -> i32 {
    event
        .series
        .as_ref()
        .and_then(|s| s.count)
        .or(event.count)
        .unwrap_or(1)
}

fn event_row(event: &Event, kind: &str, name: &str, count: i32) -> EventRow {
    let at_ms = event
        .series
        .as_ref()
        .and_then(|s| s.last_observed_time.as_ref())
        .map(|t| t.0)
        .or_else(|| event.last_timestamp.as_ref().map(|t| t.0))
        .or_else(|| event.event_time.as_ref().map(|t| t.0))
        .or_else(|| event.first_timestamp.as_ref().map(|t| t.0))
        .or_else(|| event.metadata.creation_timestamp.as_ref().map(|t| t.0))
        .map_or_else(now_ms, |t| t.as_millisecond());
    EventRow {
        at_ms,
        kind: if event.type_.as_deref() == Some("Warning") {
            EventKind::Warning
        } else {
            EventKind::Normal
        },
        reason: event.reason.clone().unwrap_or_default(),
        object_kind: kind.to_owned(),
        object_name: name.to_owned(),
        message: event.message.clone().unwrap_or_default(),
        count: i64::from(count),
    }
}

#[cfg(test)]
#[path = "capture_tests.rs"]
mod tests;
