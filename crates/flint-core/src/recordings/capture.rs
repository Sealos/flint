//! One running recording (ADR-0018): its logs through the workload-log feed, its events and its
//! pods' usage, queued to the [`Recorder`]. Reads only.
//!
//! The cluster's client comes from [`Clients`] at every check, never kept: the manager hands out
//! the client of a connection that already exists, under that connection's own credential rules,
//! and starts none. When there is none the recording pauses with a gap until there is one again.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::Duration;

use futures::future::BoxFuture;
use k8s_openapi::api::core::v1::{Event, Pod};
use kube::api::{Api, ListParams};

use super::store::now_ms;
use super::{
    Batch, ConnectionIdentity, EventKind, EventRow, GapReason, LogRow, LogSource, Recorder,
    RecordingId, SampleRow, Submitted,
};
use crate::logs::{
    Feed, LineId, LineSource, LogLines, PodSetStatus, RESUME_GAP_NOTICE, SessionConfig, Tap,
};
use crate::metrics::{MetricsError, PodMetrics, fetch_pod_metrics};

/// How often events and usage are read and the connection is checked.
pub(crate) const SAMPLE_EVERY: Duration = Duration::from_secs(15);
/// How often lines taken from the feed go to the writer.
const FLUSH_EVERY: Duration = Duration::from_secs(1);
/// Lines that go to the writer at once rather than at the next flush.
const FLUSH_LINES: usize = 512;
/// Most lines held while the recording is paused. Past it they are lost, and so is the rest of
/// their streams.
const HELD_LINES: usize = 20_000;
/// Most events or pods read in one list.
const LIST_LIMIT: u32 = 500;

/// Why there is no client now.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Unavailable {
    /// The credential expired or was refused, and nothing may sign in again in the background.
    SignInNeeded,
    /// The cluster has no connection, or it is down.
    Disconnected,
    /// The context changed or is gone: the recording can never go on.
    Ended,
}

/// The current client of the recording's cluster, asked for at every check.
pub(crate) type Clients =
    Arc<dyn Fn() -> BoxFuture<'static, Result<kube::Client, Unavailable>> + Send + Sync>;

/// Whose events belong to the recording, besides its pods'.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Watched {
    Workload { kind: String, name: String },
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
}

/// Runs `capture` until `stop` resolves or the recording can never go on, then ends the recording.
/// `feed` reads the logs; `config` sizes the buffer lines wait in until they are taken.
pub(crate) async fn run(
    capture: Capture,
    mut feed: Box<dyn Feed>,
    config: SessionConfig,
    stop: impl Future<Output = ()>,
) {
    let mut tap = Tap::new(&config);
    let mut streams = Streams::new(&capture.watched);
    let mut seen = Seen::default();
    let mut gap: Option<GapReason> = None;
    let mut held: Vec<LogRow> = Vec::new();
    let mut check = tokio::time::interval(capture.every);
    let mut flush = tokio::time::interval(FLUSH_EVERY);
    for timer in [&mut check, &mut flush] {
        timer.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    }
    let mut feed_ended = false;
    let mut selector_known = false;
    tokio::pin!(stop);
    loop {
        tokio::select! {
            biased;
            () = &mut stop => break,
            () = std::future::poll_fn(|cx| tap.poll(&mut *feed, cx)), if !feed_ended => {
                streams.take(&tap.lines(), &mut held, now_ms());
                if let Some(pods) = tap.pods() {
                    streams.retain(pods);
                    // A workload's pods are known once its selector is: read their events and
                    // usage now, not a whole interval later.
                    if !selector_known && pods.selector.is_some() {
                        selector_known = true;
                        check.reset_immediately();
                    }
                }
                feed_ended = tap.state().has_ended();
                if gap.is_none() && held.len() >= FLUSH_LINES {
                    capture.submit(Batch { lines: std::mem::take(&mut held), ..Batch::default() });
                } else if held.len() > HELD_LINES {
                    // Paused too long: these rows are lost, and with them the rest of their streams.
                    for row in held.drain(..) {
                        row.source.lose_next();
                    }
                }
            }
            _ = flush.tick(), if gap.is_none() && !held.is_empty() => {
                capture.submit(Batch { lines: std::mem::take(&mut held), ..Batch::default() });
            }
            _ = check.tick() => {
                let client = (capture.clients)().await;
                let client = match client {
                    Ok(client) => client,
                    Err(Unavailable::Ended) => break,
                    Err(reason) => {
                        capture.pause(&mut gap, gap_reason(reason)).await;
                        continue;
                    }
                };
                let mut batch = Batch::default();
                let read = capture.read(&client, &tap, &mut seen, &mut batch).await;
                match read {
                    Err(Unavailable::Ended) => break,
                    Err(reason) => capture.pause(&mut gap, gap_reason(reason)).await,
                    Ok(()) => {
                        capture.resume(&mut gap).await;
                        batch.lines = std::mem::take(&mut held);
                        capture.submit(batch);
                    }
                }
            }
        }
    }
    if gap.is_none() && !held.is_empty() {
        capture.submit(Batch {
            lines: held,
            ..Batch::default()
        });
    }
    let id = capture.id;
    match capture.recorder.call(move |s| s.stop(id, now_ms())).await {
        Ok(Ok(())) => {}
        Ok(Err(error)) => tracing::warn!(%error, "a recording could not be ended"),
        Err(error) => tracing::warn!(%error, "a recording could not be ended"),
    }
}

fn gap_reason(reason: Unavailable) -> GapReason {
    match reason {
        Unavailable::SignInNeeded => GapReason::SignInNeeded,
        _ => GapReason::Disconnected,
    }
}

impl Capture {
    fn submit(&self, batch: Batch) {
        if batch.rows() == 0 {
            return;
        }
        if self.recorder.submit(self.id, &self.identity, batch) == Submitted::Dropped {
            tracing::debug!("the recordings queue is full; rows were dropped and counted");
        }
    }

    /// Opens a gap, unless one is open.
    async fn pause(&self, gap: &mut Option<GapReason>, reason: GapReason) {
        if gap.is_some() {
            return;
        }
        let id = self.id;
        match self
            .recorder
            .call(move |s| s.pause(id, reason, now_ms()))
            .await
        {
            Ok(Ok(())) => *gap = Some(reason),
            Ok(Err(error)) => tracing::warn!(%error, "a recording could not be paused"),
            Err(error) => tracing::warn!(%error, "a recording could not be paused"),
        }
    }

    /// Closes the open gap, if any.
    async fn resume(&self, gap: &mut Option<GapReason>) {
        if gap.is_none() {
            return;
        }
        let id = self.id;
        match self.recorder.call(move |s| s.resume(id, now_ms())).await {
            Ok(Ok(())) => *gap = None,
            Ok(Err(error)) => tracing::warn!(%error, "a recording could not be resumed"),
            Err(error) => tracing::warn!(%error, "a recording could not be resumed"),
        }
    }

    /// Reads the recording's events and its pods' usage into `batch`. A refused credential is
    /// [`Unavailable::SignInNeeded`]; any other failure leaves that part out until the next check.
    async fn read(
        &self,
        client: &kube::Client,
        tap: &Tap,
        seen: &mut Seen,
        batch: &mut Batch,
    ) -> Result<(), Unavailable> {
        let pods = self.pods(client, tap).await?;
        let events = Api::<Event>::namespaced(client.clone(), &self.namespace)
            .list(&ListParams::default().limit(LIST_LIMIT))
            .await;
        match events {
            Ok(list) => batch.events = seen.events(&list.items, &self.watched, &pods),
            Err(error) => {
                signed_out(&error)?;
                tracing::debug!(error = %crate::cluster::error_chain(&error), "events not read");
            }
        }
        match fetch_pod_metrics(client, Some(&self.namespace)).await {
            Ok(list) => batch.samples = seen.samples(&list.items, &pods, now_ms()),
            Err(MetricsError::NotInstalled) => {}
            Err(error) => tracing::debug!(%error, "pod usage not read"),
        }
        Ok(())
    }

    /// The names of the recording's pods now.
    async fn pods(&self, client: &kube::Client, tap: &Tap) -> Result<HashSet<String>, Unavailable> {
        let selector = match &self.watched {
            Watched::Pod(name) => return Ok(HashSet::from([name.clone()])),
            Watched::Selector(selector) => Some(selector.as_str()),
            Watched::Workload { .. } => tap.pods().and_then(|p| p.selector.as_deref()),
        };
        let Some(selector) = selector else {
            return Ok(HashSet::new());
        };
        let params = ListParams::default().labels(selector).limit(LIST_LIMIT);
        match Api::<Pod>::namespaced(client.clone(), &self.namespace)
            .list_metadata(&params)
            .await
        {
            Ok(list) => Ok(list
                .items
                .into_iter()
                .filter_map(|p| p.metadata.name)
                .collect()),
            Err(error) => {
                signed_out(&error)?;
                tracing::debug!(error = %crate::cluster::error_chain(&error), "pods not read");
                // The pods streamed are still the recording's.
                Ok(tap
                    .pods()
                    .map(|p| {
                        p.streams
                            .iter()
                            .map(|s| s.source.pod().to_owned())
                            .collect()
                    })
                    .unwrap_or_default())
            }
        }
    }
}

/// [`Unavailable::SignInNeeded`] for an error that says the credential is no good.
fn signed_out(error: &kube::Error) -> Result<(), Unavailable> {
    match error {
        kube::Error::Auth(_) => Err(Unavailable::SignInNeeded),
        kube::Error::Api(status) if status.code == 401 => Err(Unavailable::SignInNeeded),
        _ => Ok(()),
    }
}

/// Each log stream's run, so every line of a stream goes through the same [`LogSource`].
pub(super) struct Streams {
    /// The id of the next line to take.
    next: LineId,
    /// By the address of the stream's [`LineSource`], which is held here so the address is not
    /// reused while the entry lives.
    runs: HashMap<usize, (Arc<LineSource>, LogSource)>,
    /// What lines without a source (a single pod's) are tagged as.
    untagged: Arc<LineSource>,
}

impl Streams {
    pub(super) fn new(watched: &Watched) -> Self {
        let pod = match watched {
            Watched::Pod(name) => name.as_str(),
            _ => "",
        };
        Streams {
            next: 0,
            runs: HashMap::new(),
            untagged: Arc::new(LineSource::new(pod, "")),
        }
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
    /// where its stream left off: lines may be missing there.
    pub(super) fn take(&mut self, lines: &LogLines, out: &mut Vec<LogRow>, now_ms: i64) {
        if lines.first_id() > self.next {
            for (_, run) in self.runs.values() {
                run.lose_next();
            }
            self.next = lines.first_id();
        }
        for (_, line) in lines.range(self.next, lines.end_id()) {
            let tag = line.source.clone().unwrap_or_else(|| self.untagged.clone());
            let run = self.run(&tag);
            if line.timestamp.is_none() && &*line.text == RESUME_GAP_NOTICE {
                run.lose_next();
                continue;
            }
            let at_ms = line.timestamp.map_or(now_ms, |t| t.as_millisecond());
            out.push(run.row(at_ms, line.text.to_string(), line.truncated));
        }
        self.next = self.next.max(lines.end_id());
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
    }

    #[cfg(test)]
    pub(super) fn runs(&self) -> usize {
        self.runs.len()
    }
}

/// What was recorded already, so a row read again is not stored twice.
#[derive(Default)]
pub(super) struct Seen {
    /// Each event's uid and count as last listed: one listed again unchanged is not new.
    events: HashSet<(String, i32)>,
    /// Each pod's last sample time: metrics-server answers with the same sample until its next
    /// scrape.
    samples: HashMap<String, i64>,
}

impl Seen {
    /// Rows for the events of `watched` or of `pods` not recorded before.
    pub(super) fn events(
        &mut self,
        list: &[Event],
        watched: &Watched,
        pods: &HashSet<String>,
    ) -> Vec<EventRow> {
        let mut rows = Vec::new();
        let mut listed = HashSet::new();
        for event in list {
            let object = &event.involved_object;
            let (Some(kind), Some(name)) = (object.kind.as_deref(), object.name.as_deref()) else {
                continue;
            };
            let ours = match watched {
                Watched::Workload { kind: k, name: n } => kind == k && name == n,
                Watched::Pod(_) | Watched::Selector(_) => false,
            } || (kind == "Pod" && pods.contains(name));
            let Some(uid) = event.metadata.uid.clone() else {
                continue;
            };
            if !ours {
                continue;
            }
            let count = event.count.unwrap_or(1);
            let key = (uid, count);
            if !self.events.contains(&key) {
                rows.push(event_row(event, kind, name, count));
            }
            listed.insert(key);
        }
        // An event gone from the list does not come back: only what is listed needs remembering.
        self.events = listed;
        rows
    }

    /// Rows for the samples of `pods` newer than the last recorded for each.
    pub(super) fn samples(
        &mut self,
        list: &[PodMetrics],
        pods: &HashSet<String>,
        now_ms: i64,
    ) -> Vec<SampleRow> {
        self.samples.retain(|pod, _| pods.contains(pod));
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

fn event_row(event: &Event, kind: &str, name: &str, count: i32) -> EventRow {
    let at_ms = event
        .last_timestamp
        .as_ref()
        .map(|t| t.0)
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
