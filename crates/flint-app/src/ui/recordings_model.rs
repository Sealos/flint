//! What the Recordings screen shows (ADR-0018, UP-112), as plain data: the recordings grouped by
//! cluster, and one recording's timeline, its events and CPU and memory tracks on one time axis
//! over its log lines. Everything here comes from the local store; nothing reaches a cluster.

use std::collections::BTreeMap;
use std::sync::Arc;

use flint_core::display::ClusterNames;
use flint_core::recordings::{
    Contents, EventKind, Gap, GapReason, MAX_READ_ROWS, ReadWhole, RecordingSummary,
    RecordingTarget, StoredEvent, StoredLine, UsageSlot,
};
use jiff::Timestamp;
use jiff::tz::TimeZone;

use super::recordings_uncaptured::{FULL, incomplete_text};

/// How often a recording samples its pods' usage: one slot of a track per sample.
pub const SAMPLE_STEP_MS: i64 = 15_000;
/// Most slots a track holds: a longer recording widens each slot instead.
pub const MAX_SLOTS: usize = 2_000;
/// The shortest stretch the timeline zooms in to.
pub const MIN_SPAN_MS: i64 = 10_000;
/// Most gaps the timeline names one by one.
pub const MAX_GAP_NOTES: usize = 3;

/// What a recording follows, as a row names it: "Deployment web", "Pod web-1".
pub fn target_label(target: &RecordingTarget) -> String {
    match target {
        RecordingTarget::Workload { kind, name } => format!("{kind} {name}"),
        RecordingTarget::Pod { name } => format!("Pod {name}"),
        RecordingTarget::Selector { selector } => format!("Pods matching {selector}"),
    }
}

/// A time as a clock reads it, with the date when it is not `today`'s.
pub fn clock(at_ms: i64, today: Timestamp, zone: &TimeZone) -> String {
    let Ok(at) = Timestamp::from_millisecond(at_ms) else {
        return String::new();
    };
    let local = at.to_zoned(zone.clone());
    if local.date() == today.to_zoned(zone.clone()).date() {
        local.strftime("%H:%M:%S").to_string()
    } else {
        local.strftime("%Y-%m-%d %H:%M:%S").to_string()
    }
}

/// When a recording ran: "10:02:00 – 10:45:13", "since 10:02:00" while it still records, or
/// "from 10:02:00" when the Flint recording it stopped without ending it.
pub fn time_range_text(summary: &RecordingSummary, today: Timestamp, zone: &TimeZone) -> String {
    let from = clock(summary.started_ms, today, zone);
    match summary.ended_ms {
        Some(ended) => format!("{from} – {}", clock(ended, today, zone)),
        None if summary.abandoned => format!("from {from}"),
        None => format!("since {from}"),
    }
}

/// The state a row or header shows next to the time: still recording, paused, starred, or both;
/// full, when a starred one stores nothing more though it runs; or interrupted, when the Flint recording it is gone.
pub fn state_text(summary: &RecordingSummary) -> Option<&'static str> {
    // Ended at the last it stored once a writer opened, it still says so.
    if summary.abandoned {
        return Some(if summary.starred {
            "Interrupted · Starred"
        } else {
            "Interrupted"
        });
    }
    if summary.full() {
        return Some(FULL);
    }
    match (summary.ended_ms, summary.paused, summary.starred) {
        (None, true, true) => Some("Paused · Starred"),
        (None, true, false) => Some("Paused"),
        (None, false, true) => Some("Live · Starred"),
        (None, false, false) => Some("Live"),
        (Some(_), _, true) => Some("Starred"),
        (Some(_), _, false) => None,
    }
}

/// What a recording's context is called: its display name while it is in kubeconfig, else the
/// whole context on one line, as a short form could read as another cluster's.
pub fn shown_name(names: &ClusterNames, context: &str) -> String {
    if names.is_known(context) {
        names.of(context)
    } else {
        names.exact(context)
    }
}

/// Put the time first so a long location cannot push it out of the header.
pub fn header_detail(
    summary: &RecordingSummary,
    names: &ClusterNames,
    today: Timestamp,
    zone: &TimeZone,
) -> String {
    format!(
        "{} · {} on {}",
        time_range_text(summary, today, zone),
        summary.namespace,
        shown_name(names, &summary.context)
    )
}

/// A row's name for assistive technology: what, where, when and its state.
pub fn row_label(
    summary: &RecordingSummary,
    names: &ClusterNames,
    today: Timestamp,
    zone: &TimeZone,
) -> String {
    let mut label = format!(
        "{} in {} on {}, {}",
        target_label(&summary.target),
        summary.namespace,
        shown_name(names, &summary.context),
        time_range_text(summary, today, zone)
    );
    if let Some(state) = state_text(summary) {
        label.push_str(", ");
        label.push_str(&state.to_lowercase());
    }
    if let Some(missing) = incomplete_text(summary) {
        label.push_str(", ");
        label.push_str(&missing.to_lowercase());
    }
    label
}

/// A row of the list: a cluster's heading, or one of its recordings.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ListRow {
    Cluster(String),
    Recording(Box<RecordingSummary>),
}

/// The recordings under their clusters, clusters by name, each cluster's newest first. A
/// context re-pointed at another cluster is another connection, so it gets a heading of its own,
/// numbered after the first.
pub fn list_rows(recordings: &[RecordingSummary], names: &ClusterNames) -> Vec<ListRow> {
    let mut by_cluster: BTreeMap<(&str, i64), Vec<&RecordingSummary>> = BTreeMap::new();
    for recording in recordings {
        by_cluster
            .entry((recording.context.as_str(), recording.cluster))
            .or_default()
            .push(recording);
    }
    let mut rows = Vec::with_capacity(recordings.len() + by_cluster.len());
    let mut previous: Option<&str> = None;
    let mut nth = 1;
    for ((context, _), mut recordings) in by_cluster {
        nth = if previous == Some(context) {
            nth + 1
        } else {
            1
        };
        previous = Some(context);
        recordings.sort_by_key(|r| (std::cmp::Reverse(r.started_ms), std::cmp::Reverse(r.id)));
        let shown = shown_name(names, context);
        rows.push(ListRow::Cluster(if nth == 1 {
            shown
        } else {
            format!("{shown} (connection {nth})")
        }));
        rows.extend(
            recordings
                .into_iter()
                .map(|r| ListRow::Recording(Box::new(r.clone()))),
        );
    }
    rows
}

/// The time a timeline spans, `from_ms` up to `to_ms`, never empty.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TimeAxis {
    pub from_ms: i64,
    pub to_ms: i64,
}

impl TimeAxis {
    /// A recording's whole run, up to `now_ms` while it still records. One a Flint that quit
    /// left unended (interrupted) never reaches now: it ends at its start here, and
    /// [`Self::spanning`] widens it to the last it stored.
    pub fn of(summary: &RecordingSummary, now_ms: i64) -> Self {
        let to = match summary.ended_ms {
            Some(ended) => ended,
            None if summary.abandoned => summary.started_ms,
            None => now_ms,
        }
        .max(summary.started_ms + 1);
        TimeAxis {
            from_ms: summary.started_ms,
            to_ms: to,
        }
    }

    /// The run widened to everything stored, `bounds` being the first and last time: the first
    /// events a recording stores keep the time Kubernetes gave them, before its start.
    pub fn spanning(self, bounds: Option<(i64, i64)>) -> Self {
        match bounds {
            Some((first, last)) => TimeAxis {
                from_ms: self.from_ms.min(first),
                to_ms: self.to_ms.max(last + 1),
            },
            None => self,
        }
    }

    pub fn span_ms(&self) -> i64 {
        self.to_ms - self.from_ms
    }

    /// Whether `at_ms` falls on the axis, its ends included.
    pub fn contains(&self, at_ms: i64) -> bool {
        (self.from_ms..=self.to_ms).contains(&at_ms)
    }

    /// The stretch `factor` times as long (a half zooms in, two out), around `center_ms`, kept
    /// inside `within` and no shorter than [`MIN_SPAN_MS`].
    pub fn zoomed(self, factor: f64, center_ms: i64, within: TimeAxis) -> Self {
        let span = ((self.span_ms() as f64 * factor) as i64)
            .max(MIN_SPAN_MS)
            .min(within.span_ms());
        Self::inside(center_ms - span / 2, span, within)
    }

    /// The stretch moved by half its length, earlier for a negative `by` and later for a
    /// positive one, kept inside `within`.
    pub fn panned(self, by: i64, within: TimeAxis) -> Self {
        let span = self.span_ms().min(within.span_ms());
        Self::inside(self.from_ms + by.signum() * (span / 2), span, within)
    }

    fn inside(from_ms: i64, span: i64, within: TimeAxis) -> Self {
        let from_ms = from_ms.clamp(within.from_ms, within.to_ms - span);
        TimeAxis {
            from_ms,
            to_ms: from_ms + span,
        }
    }

    /// How much of a track the slots fill: the last slot reaches past the axis's end.
    pub fn slots_cover(&self) -> f32 {
        let span = (self.to_ms - self.from_ms).max(1) as f64;
        (self.slots() as f64 * self.slot_ms() as f64 / span) as f32
    }

    /// Where `at_ms` falls along the axis, from 0 to 1.
    pub fn fraction(&self, at_ms: i64) -> f32 {
        let span = (self.to_ms - self.from_ms).max(1) as f64;
        ((at_ms - self.from_ms) as f64 / span).clamp(0., 1.) as f32
    }

    /// How long one slot of a track is: a sample's step, or wider for a long recording.
    pub fn slot_ms(&self) -> i64 {
        let span = self.to_ms - self.from_ms;
        SAMPLE_STEP_MS.max(span.div_euclid(MAX_SLOTS as i64) + 1)
    }

    /// How many slots a track over the axis holds.
    pub fn slots(&self) -> usize {
        let span = (self.to_ms - self.from_ms).max(0);
        (span / self.slot_ms()) as usize + 1
    }
}

/// The pods' summed CPU (in nanocores) and memory (in bytes) in each slot of `axis`, `None`
/// where no pod was sampled, from the store's sums per slot.
pub fn usage_slots(usage: &[UsageSlot], axis: TimeAxis) -> (Vec<Option<u64>>, Vec<Option<u64>>) {
    let mut cpu = vec![None; axis.slots()];
    let mut memory = vec![None; axis.slots()];
    for slot in usage {
        let Some(at) = usize::try_from(slot.slot).ok().filter(|at| *at < cpu.len()) else {
            continue;
        };
        cpu[at] = Some(
            u64::try_from(slot.cpu_millicores)
                .unwrap_or(0)
                .saturating_mul(1_000_000),
        );
        memory[at] = Some(u64::try_from(slot.memory_bytes).unwrap_or(0));
    }
    (cpu, memory)
}

/// Most bars a track draws: wider slots are merged into one bar, keeping their highest value.
pub const MAX_BARS: usize = 240;

/// `values` as at most [`MAX_BARS`] bars, each its highest value as a fraction of the highest
/// overall, `None` where nothing was sampled; and that highest value.
pub fn bars(values: &[Option<u64>]) -> (Vec<Option<f32>>, u64) {
    let top = values.iter().flatten().copied().max().unwrap_or(0);
    let count = values.len().min(MAX_BARS);
    let bars = (0..count)
        .map(|bar| {
            let (from, to) = (bar * values.len() / count, (bar + 1) * values.len() / count);
            values[from..to]
                .iter()
                .flatten()
                .copied()
                .max()
                .map(|v| if top == 0 { 0. } else { v as f32 / top as f32 })
        })
        .collect();
    (bars, top)
}

/// The first line at or after `at_ms`, or the last line when all are before it.
pub fn line_at(lines: &[StoredLine], at_ms: i64) -> Option<usize> {
    if lines.is_empty() {
        return None;
    }
    Some(
        lines
            .partition_point(|line| line.at_ms < at_ms)
            .min(lines.len() - 1),
    )
}

/// Log lines read from `from_ms` up to `to_ms`. A read cut at the row limit after its last
/// line is `full`; one cut before its first line (the newest lines of a live recording, the
/// lines leading up to a moment) starts at that line instead and is `cut_before`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LinesRead {
    pub from_ms: i64,
    pub to_ms: i64,
    pub lines: Vec<StoredLine>,
    pub full: bool,
    pub cut_before: bool,
}

impl LinesRead {
    /// The first lines from `from_ms` up to `to_ms`.
    pub fn first(from_ms: i64, to_ms: i64, lines: Vec<StoredLine>) -> Self {
        LinesRead {
            from_ms,
            to_ms,
            full: is_full(lines.len()),
            lines,
            cut_before: false,
        }
    }

    /// The newest lines from `from_ms` up to `to_ms`.
    pub fn newest(from_ms: i64, to_ms: i64, lines: Vec<StoredLine>) -> Self {
        Self::around(to_ms, from_ms, lines, MAX_READ_ROWS, Vec::new(), 1, to_ms)
    }

    /// Whether the read holds the moment `at_ms`: a read cut at the row limit holds only up to
    /// its last line.
    pub fn holds(&self, at_ms: i64) -> bool {
        at_ms >= self.from_ms
            && at_ms < self.to_ms
            && (!self.full || self.lines.last().is_some_and(|last| at_ms <= last.at_ms))
    }

    /// The lines around a moment: the newest up to `lead_limit` leading up to it, read from
    /// `lead_from_ms`, then up to `after_limit` from it on, read up to `to_ms`. Leading lines cut
    /// at their limit start the read at their first line, with nothing missing after it.
    pub fn around(
        at_ms: i64,
        lead_from_ms: i64,
        lead: Vec<StoredLine>,
        lead_limit: usize,
        after: Vec<StoredLine>,
        after_limit: usize,
        to_ms: i64,
    ) -> Self {
        let cut_before = lead.len() >= lead_limit;
        // Lines stored in the same millisecond as the first one kept may have been left out.
        let from_ms = match lead.first() {
            Some(first) if cut_before => (first.at_ms + 1).min(at_ms),
            _ => lead_from_ms,
        };
        let full = after.len() >= after_limit;
        let mut lines = lead;
        lines.extend(after);
        LinesRead {
            from_ms,
            to_ms,
            lines,
            full,
            cut_before,
        }
    }
}

/// Whether a read returned as many rows of a kind as one read can.
pub fn is_full(rows: usize) -> bool {
    rows >= MAX_READ_ROWS
}

/// An event as its row reads: "Warning OOMKilled Pod web-1: message".
pub fn event_text(event: &StoredEvent) -> String {
    let kind = match event.kind {
        EventKind::Warning => "Warning",
        EventKind::Normal => "Normal",
    };
    let count = if event.count > 1 {
        format!(" (×{})", event.count)
    } else {
        String::new()
    };
    format!(
        "{kind} {} {} {}{count}: {}",
        event.reason,
        event.object_kind,
        event.object_name,
        one_line(&event.message)
    )
}

/// A log line as its row reads: pod and container, then the text.
pub fn line_text(line: &StoredLine) -> String {
    let cut = if line.truncated { " …" } else { "" };
    format!(
        "{}/{} {}{cut}",
        line.pod,
        line.container,
        one_line(&line.text)
    )
}

/// Why a gap has no data, as the timeline says it.
pub fn gap_text(gap: &Gap) -> &'static str {
    match gap.reason {
        GapReason::SignInNeeded => "Paused: sign-in needed",
        GapReason::Disconnected => "Paused: disconnected",
    }
}

/// Text that cannot break a row: control characters, newlines included, become spaces.
fn one_line(text: &str) -> String {
    text.chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect()
}

/// The stretch of a recording's timeline on screen, as read from the store.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Timeline {
    pub axis: TimeAxis,
    pub events: Arc<Vec<StoredEvent>>,
    pub gaps: Vec<Gap>,
    pub cpu: Vec<Option<u64>>,
    pub memory: Vec<Option<u64>>,
    /// The stretch holds more events than one read: zooming in shows the rest.
    pub events_cut: bool,
    /// Which tracks were read over the whole stretch, so that nothing there means there was
    /// nothing. Neither, until the store says so.
    pub whole: ReadWhole,
}

impl Timeline {
    pub fn new(axis: TimeAxis, contents: Contents, usage: &[UsageSlot]) -> Self {
        let (cpu, memory) = usage_slots(usage, axis);
        Timeline {
            axis,
            events_cut: is_full(contents.events.len()),
            events: Arc::new(contents.events),
            gaps: contents.gaps,
            cpu,
            memory,
            whole: ReadWhole::default(),
        }
    }

    /// [`Self::whole`], as the store said.
    pub fn read(mut self, whole: ReadWhole) -> Self {
        self.whole = whole;
        self
    }

    /// Whether no pod's usage was sampled in the stretch.
    pub fn has_no_samples(&self) -> bool {
        self.cpu.iter().chain(&self.memory).all(Option::is_none)
    }
}

#[cfg(test)]
mod tests {
    use flint_core::recordings::RecordingId;

    use super::*;

    fn summary(id: i64, context: &str, started: i64, ended: Option<i64>) -> RecordingSummary {
        RecordingSummary {
            id: RecordingId(id),
            cluster: 1,
            context: context.into(),
            namespace: "shop".into(),
            target: RecordingTarget::Workload {
                kind: "Deployment".into(),
                name: format!("web-{id}"),
            },
            started_ms: started,
            ended_ms: ended,
            starred: false,
            paused: false,
            bytes: 0,
            server: None,
            object: None,
            abandoned: false,
            uncaptured: Default::default(),
        }
    }

    fn line(at_ms: i64) -> StoredLine {
        StoredLine {
            at_ms,
            pod: "p".into(),
            container: "c".into(),
            text: "x".into(),
            truncated: false,
        }
    }

    fn slot(slot: i64, cpu: i64, memory: i64) -> UsageSlot {
        UsageSlot {
            slot,
            cpu_millicores: cpu,
            memory_bytes: memory,
        }
    }

    #[test]
    fn recordings_group_under_their_clusters_newest_first() {
        let rows = list_rows(
            &[
                summary(1, "prod", 10, Some(20)),
                summary(2, "dev", 5, None),
                summary(3, "prod", 30, None),
            ],
            &ClusterNames::default(),
        );
        let shape: Vec<String> = rows
            .iter()
            .map(|row| match row {
                ListRow::Cluster(name) => format!("[{name}]"),
                ListRow::Recording(r) => r.id.0.to_string(),
            })
            .collect();
        assert_eq!(shape, ["[dev]", "2", "[prod]", "3", "1"]);
    }

    #[test]
    fn removed_contexts_with_one_short_name_stay_apart() {
        let eu = "arn:aws:eks:eu-west-1:123456789012:cluster/payments";
        let us = "arn:aws:eks:us-east-1:123456789012:cluster/payments";
        let names = ClusterNames::default();
        let rows = list_rows(&[summary(1, eu, 0, None), summary(2, us, 0, None)], &names);
        let headings: Vec<_> = rows
            .iter()
            .filter_map(|r| match r {
                ListRow::Cluster(name) => Some(name.as_str()),
                ListRow::Recording(_) => None,
            })
            .collect();
        assert_eq!(headings, [eu, us]);
        let today = Timestamp::from_millisecond(0).unwrap();
        let zone = TimeZone::UTC;
        assert!(header_detail(&summary(1, eu, 0, None), &names, today, &zone).ends_with(eu));
        assert!(row_label(&summary(2, us, 0, None), &names, today, &zone).contains(us));
    }

    #[test]
    fn recordings_show_cluster_names_but_keep_the_context() {
        let context = "arn:aws:eks:eu-west-1:123456789012:cluster/payments";
        let names = ClusterNames::new(
            [context],
            &BTreeMap::from([(context.into(), "blue".into())]),
        );
        let recording = summary(1, context, 60_000, Some(120_000));
        let today = Timestamp::from_millisecond(0).unwrap();
        let zone = TimeZone::UTC;
        let rows = list_rows(std::slice::from_ref(&recording), &names);
        assert_eq!(rows[0], ListRow::Cluster("blue".into()));
        assert_eq!(rows[1], ListRow::Recording(Box::new(recording.clone())));
        assert_eq!(
            row_label(&recording, &names, today, &zone),
            "Deployment web-1 in shop on blue, 00:01:00 – 00:02:00"
        );
        assert_eq!(
            header_detail(&recording, &names, today, &zone),
            "00:01:00 – 00:02:00 · shop on blue"
        );
        assert_eq!(
            header_detail(&recording, &ClusterNames::default(), today, &zone),
            format!("00:01:00 – 00:02:00 · shop on {context}")
        );
    }

    #[test]
    fn rows_say_what_where_when_and_whether_live() {
        let zone = TimeZone::UTC;
        let today = Timestamp::from_millisecond(0).unwrap();
        let live = summary(1, "dev", 60_000, None);
        assert_eq!(
            row_label(&live, &ClusterNames::default(), today, &zone),
            "Deployment web-1 in shop on dev, since 00:01:00, live"
        );
        let ended = summary(2, "dev", 60_000, Some(120_000));
        assert_eq!(time_range_text(&ended, today, &zone), "00:01:00 – 00:02:00");
        assert_eq!(state_text(&ended), None);
        let ended_starred = RecordingSummary {
            starred: true,
            ..ended
        };
        assert_eq!(state_text(&ended_starred), Some("Starred"));
        let live_starred = RecordingSummary {
            starred: true,
            ..live.clone()
        };
        assert_eq!(state_text(&live_starred), Some("Live · Starred"));
        assert_eq!(
            row_label(&live_starred, &ClusterNames::default(), today, &zone),
            "Deployment web-1 in shop on dev, since 00:01:00, live · starred"
        );
        let paused = RecordingSummary {
            paused: true,
            ..live
        };
        assert_eq!(state_text(&paused), Some("Paused"));
        let paused_starred = RecordingSummary {
            starred: true,
            ..paused
        };
        assert_eq!(state_text(&paused_starred), Some("Paused · Starred"));
        // Left open by a Flint that is gone: not live, whatever its gap says.
        let interrupted = RecordingSummary {
            abandoned: true,
            ..paused_starred
        };
        assert!(!interrupted.running());
        assert_eq!(state_text(&interrupted), Some("Interrupted · Starred"));
        assert_eq!(time_range_text(&interrupted, today, &zone), "from 00:01:00");
        // Ended later at the last it stored, it still says it was interrupted.
        let ended_interrupted = RecordingSummary {
            ended_ms: Some(interrupted.started_ms + 1_000),
            paused: false,
            ..interrupted.clone()
        };
        assert_eq!(
            state_text(&ended_interrupted),
            Some("Interrupted · Starred")
        );
        // Starred and at its size limit: it runs, and is never shown as live.
        let mut full = live_starred;
        full.uncaptured.full_ms = Some(90_000);
        full.uncaptured.dropped_rows = 12;
        assert_eq!(state_text(&full), Some(FULL));
        assert_eq!(
            row_label(&full, &ClusterNames::default(), today, &zone),
            "Deployment web-1 in shop on dev, since 00:01:00, full: no longer recording, \
             capture incomplete: 12 rows lost"
        );
        full.ended_ms = Some(120_000);
        assert_eq!(state_text(&full), Some("Starred"));
        assert_eq!(
            target_label(&RecordingTarget::Selector {
                selector: "app=db".into()
            }),
            "Pods matching app=db"
        );
    }

    #[test]
    fn another_day_shows_its_date() {
        let zone = TimeZone::UTC;
        let today = Timestamp::from_second(3 * 86_400).unwrap();
        assert_eq!(clock(60_000, today, &zone), "1970-01-01 00:01:00");
    }

    #[test]
    fn a_live_recordings_axis_runs_to_now() {
        let axis = TimeAxis::of(&summary(1, "dev", 1_000, None), 61_000);
        assert_eq!((axis.from_ms, axis.to_ms), (1_000, 61_000));
        assert_eq!(axis.fraction(31_000), 0.5);
        assert_eq!(axis.fraction(0), 0.);
        assert_eq!(axis.fraction(99_000), 1.);
        // A recording that has not run yet still has an axis.
        let empty = TimeAxis::of(&summary(1, "dev", 1_000, Some(1_000)), 0);
        assert!(empty.to_ms > empty.from_ms);
    }

    // An interrupted recording's run ends at the last it stored, however much later it is
    // opened, and an empty one still has an axis.
    #[test]
    fn an_interrupted_recordings_axis_ends_at_its_last_row() {
        let interrupted = RecordingSummary {
            abandoned: true,
            ..summary(1, "dev", 1_000, None)
        };
        let run = TimeAxis::of(&interrupted, 9_000_000);
        assert!(run.to_ms > run.from_ms);
        assert!(run.to_ms < 9_000_000, "not up to now");
        let span = run.spanning(Some((500, 31_000)));
        assert_eq!((span.from_ms, span.to_ms), (500, 31_001));
        assert_eq!(run.spanning(None), run);
    }

    #[test]
    fn a_long_recording_widens_its_slots() {
        let week = TimeAxis {
            from_ms: 0,
            to_ms: 7 * 86_400_000,
        };
        assert!(week.slots() <= MAX_SLOTS + 1);
        let minute = TimeAxis {
            from_ms: 0,
            to_ms: 60_000,
        };
        assert_eq!(minute.slot_ms(), SAMPLE_STEP_MS);
        assert_eq!(minute.slots(), 5);
    }

    #[test]
    fn usage_fills_the_slots_read_and_keeps_gaps() {
        let axis = TimeAxis {
            from_ms: 0,
            to_ms: 45_000,
        };
        // Slots past the axis, or before it, are left out.
        let (cpu, memory) = usage_slots(
            &[
                slot(0, 170, 30),
                slot(2, 10, 1),
                slot(9, 1, 1),
                slot(-1, 1, 1),
            ],
            axis,
        );
        assert_eq!(cpu, [Some(170_000_000), None, Some(10_000_000), None]);
        assert_eq!(memory, [Some(30), None, Some(1), None]);
    }

    #[test]
    fn bars_keep_gaps_and_peaks() {
        let (few, top) = bars(&[Some(5), None, Some(10)]);
        assert_eq!(few, [Some(0.5), None, Some(1.)]);
        assert_eq!(top, 10);
        let mut many = vec![None; MAX_BARS * 3];
        many[7] = Some(4);
        let (merged, _) = bars(&many);
        assert_eq!(merged.len(), MAX_BARS);
        assert_eq!(merged[2], Some(1.));
        assert_eq!(merged.iter().flatten().count(), 1);
    }

    #[test]
    fn a_moment_finds_the_first_line_at_or_after_it() {
        let lines = [line(10), line(20), line(20), line(30)];
        assert_eq!(line_at(&lines, 0), Some(0));
        assert_eq!(line_at(&lines, 20), Some(1));
        assert_eq!(line_at(&lines, 21), Some(3));
        assert_eq!(line_at(&lines, 99), Some(3));
        assert_eq!(line_at(&[], 5), None);
    }

    #[test]
    fn a_cut_read_holds_only_up_to_its_last_line() {
        let read = |full, to_ms| LinesRead {
            from_ms: 0,
            to_ms,
            lines: vec![line(10), line(20)],
            full,
            cut_before: false,
        };
        assert!(read(false, 100).holds(99));
        // A live recording's later lines are not in an earlier read.
        assert!(!read(false, 100).holds(100));
        assert!(!read(true, 100).holds(99));
        assert!(read(true, 100).holds(15));
        assert!(!read(false, 100).holds(-5));
    }

    #[test]
    fn lines_around_a_moment_keep_the_newest_leading_ones() {
        let whole = LinesRead::around(50, 0, vec![line(40)], 2, vec![line(50)], 2, 99);
        assert_eq!((whole.from_ms, whole.lines.len()), (0, 2));
        assert!(!whole.cut_before && !whole.full);
        assert!(whole.holds(10));
        // Cut leading lines still lead up to the moment: the read starts after their first.
        let cut = LinesRead::around(50, 0, vec![line(30), line(40)], 2, vec![line(50)], 1, 99);
        assert_eq!((cut.from_ms, cut.lines.len()), (31, 3));
        assert!(cut.cut_before && cut.full);
        assert_eq!(line_at(&cut.lines, 50), Some(2));
        assert!(cut.holds(40) && !cut.holds(30));
        let newest = LinesRead::newest(0, 99, vec![line(98)]);
        assert_eq!((newest.from_ms, newest.to_ms, newest.full), (0, 99, false));
    }

    #[test]
    fn the_axis_spans_everything_stored_and_zooms_inside_it() {
        let run = TimeAxis {
            from_ms: 1_000,
            to_ms: 2_000,
        };
        // An event stored before the start, a line after the end.
        let span = run.spanning(Some((400, 2_500)));
        assert_eq!((span.from_ms, span.to_ms), (400, 2_501));
        assert_eq!(run.spanning(None), run);
        let minute = TimeAxis {
            from_ms: 0,
            to_ms: 60_000,
        };
        // Five 15-second slots over a minute: they reach 75 s.
        assert_eq!(minute.slots_cover(), 1.25);
        let hour = TimeAxis {
            from_ms: 0,
            to_ms: 3_600_000,
        };
        let zoomed = hour.zoomed(0.5, 100_000, hour);
        assert_eq!((zoomed.from_ms, zoomed.to_ms), (0, 1_800_000));
        let later = zoomed.panned(1, hour);
        assert_eq!((later.from_ms, later.to_ms), (900_000, 2_700_000));
        assert_eq!(later.panned(1, hour).panned(1, hour).to_ms, 3_600_000);
        assert_eq!(later.zoomed(8., 0, hour), hour);
        assert_eq!(hour.zoomed(0., 50_000, hour).span_ms(), MIN_SPAN_MS);
        assert!(hour.contains(3_600_000) && !hour.contains(-1));
    }

    #[test]
    fn a_repointed_context_gets_its_own_heading() {
        let context = "arn:aws:eks:eu-west-1:123456789012:cluster/payments";
        let names = ClusterNames::new(
            [context],
            &BTreeMap::from([(context.into(), "blue".into())]),
        );
        let mut other = summary(2, context, 5, None);
        other.cluster = 2;
        let rows = list_rows(&[summary(1, context, 0, None), other], &names);
        assert_eq!(rows[0], ListRow::Cluster("blue".into()));
        assert_eq!(rows[2], ListRow::Cluster("blue (connection 2)".into()));
    }

    #[test]
    fn event_and_line_text_stay_on_one_row() {
        let event = StoredEvent {
            at_ms: 0,
            kind: EventKind::Warning,
            reason: "OOMKilled".into(),
            object_kind: "Pod".into(),
            object_name: "web-1".into(),
            message: "out of\nmemory".into(),
            count: 3,
        };
        assert_eq!(
            event_text(&event),
            "Warning OOMKilled Pod web-1 (×3): out of memory"
        );
        let cut = StoredLine {
            text: "a\tb".into(),
            truncated: true,
            ..line(0)
        };
        assert_eq!(line_text(&cut), "p/c a b …");
        assert_eq!(
            gap_text(&Gap {
                from_ms: 0,
                to_ms: None,
                reason: GapReason::SignInNeeded
            }),
            "Paused: sign-in needed"
        );
    }
}
