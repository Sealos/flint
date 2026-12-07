//! What the Recordings screen shows (ADR-0018, UP-112), as plain data: the recordings grouped by
//! cluster, and one recording's timeline, its events and CPU and memory tracks on one time axis
//! over its log lines. Everything here comes from the local store; nothing reaches a cluster.

use std::collections::BTreeMap;

use flint_core::recordings::{
    Contents, EventKind, Gap, GapReason, MAX_READ_ROWS, RecordingSummary, RecordingTarget,
    SampleRow, StoredEvent, StoredLine,
};
use jiff::Timestamp;
use jiff::tz::TimeZone;

/// How often a recording samples its pods' usage: one slot of a track per sample.
pub const SAMPLE_STEP_MS: i64 = 15_000;
/// Most slots a track holds: a longer recording widens each slot instead.
pub const MAX_SLOTS: usize = 2_000;
/// How far before a moment a read of the logs starts, so that the lines leading up to it show.
pub const LEAD_MS: i64 = 60_000;
/// How far before its start a timeline reads: the first events a recording stores keep the
/// time Kubernetes gave them, which can be up to an hour earlier.
pub const LOOKBACK_MS: i64 = 60 * 60 * 1000;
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

/// When a recording ran: "10:02:00 – 10:45:13", or "since 10:02:00" while it still records.
pub fn time_range_text(summary: &RecordingSummary, today: Timestamp, zone: &TimeZone) -> String {
    let from = clock(summary.started_ms, today, zone);
    match summary.ended_ms {
        Some(ended) => format!("{from} – {}", clock(ended, today, zone)),
        None => format!("since {from}"),
    }
}

/// The state a row shows next to the time: still recording, waiting, or starred.
pub fn state_text(summary: &RecordingSummary) -> Option<&'static str> {
    match (summary.ended_ms, summary.paused) {
        (None, true) => Some("Paused"),
        (None, false) => Some("Live"),
        (Some(_), _) if summary.starred => Some("Starred"),
        (Some(_), _) => None,
    }
}

/// A row's name for assistive technology: what, where, when and its state.
pub fn row_label(summary: &RecordingSummary, today: Timestamp, zone: &TimeZone) -> String {
    let mut label = format!(
        "{} in {} on {}, {}",
        target_label(&summary.target),
        summary.namespace,
        summary.context,
        time_range_text(summary, today, zone)
    );
    if let Some(state) = state_text(summary) {
        label.push_str(", ");
        label.push_str(&state.to_lowercase());
    }
    label
}

/// A row of the list: a cluster's heading, or one of its recordings.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ListRow {
    Cluster(String),
    Recording(RecordingSummary),
}

/// The recordings under their clusters, clusters by name, each cluster's newest first. A
/// context re-pointed at another cluster is another connection, so it gets a heading of its own,
/// numbered after the first.
pub fn list_rows(recordings: &[RecordingSummary]) -> Vec<ListRow> {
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
        rows.push(ListRow::Cluster(if nth == 1 {
            context.to_owned()
        } else {
            format!("{context} (connection {nth})")
        }));
        rows.extend(recordings.into_iter().cloned().map(ListRow::Recording));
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
    /// A recording's whole run, up to `now_ms` while it still records.
    pub fn of(summary: &RecordingSummary, now_ms: i64) -> Self {
        let to = summary
            .ended_ms
            .unwrap_or(now_ms)
            .max(summary.started_ms + 1);
        TimeAxis {
            from_ms: summary.started_ms,
            to_ms: to,
        }
    }

    /// The axis widened back to the earliest of `contents`, read from before the start.
    pub fn reaching(self, contents: &Contents) -> Self {
        let earliest = [
            contents.events.first().map(|e| e.at_ms),
            contents.lines.first().map(|l| l.at_ms),
            contents.samples.first().map(|s| s.at_ms),
        ]
        .into_iter()
        .flatten()
        .min();
        TimeAxis {
            from_ms: earliest.map_or(self.from_ms, |at| at.min(self.from_ms)),
            ..self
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
/// where no pod was sampled. A pod sampled twice in one slot counts with its higher sample.
pub fn usage_slots(samples: &[SampleRow], axis: TimeAxis) -> (Vec<Option<u64>>, Vec<Option<u64>>) {
    let slots = axis.slots();
    let slot_ms = axis.slot_ms();
    let mut per_pod: Vec<BTreeMap<&str, (u64, u64)>> = vec![BTreeMap::new(); slots];
    for sample in samples {
        if sample.at_ms < axis.from_ms || sample.at_ms > axis.to_ms {
            continue;
        }
        let slot = (((sample.at_ms - axis.from_ms) / slot_ms) as usize).min(slots - 1);
        let cpu = u64::try_from(sample.cpu_millicores)
            .unwrap_or(0)
            .saturating_mul(1_000_000);
        let memory = u64::try_from(sample.memory_bytes).unwrap_or(0);
        let entry = per_pod[slot].entry(sample.pod.as_str()).or_default();
        entry.0 = entry.0.max(cpu);
        entry.1 = entry.1.max(memory);
    }
    per_pod
        .into_iter()
        .map(|pods| {
            if pods.is_empty() {
                (None, None)
            } else {
                let (cpu, memory) = pods.values().fold((0u64, 0u64), |(c, m), (pc, pm)| {
                    (c.saturating_add(*pc), m.saturating_add(*pm))
                });
                (Some(cpu), Some(memory))
            }
        })
        .unzip()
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

/// Log lines read from `from_ms` up to `to_ms`; a read cut at the row limit is `full`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LinesRead {
    pub from_ms: i64,
    pub to_ms: i64,
    pub lines: Vec<StoredLine>,
    pub full: bool,
}

impl LinesRead {
    /// Whether the read holds the moment `at_ms`: a read cut at the row limit holds only up to
    /// its last line.
    pub fn holds(&self, at_ms: i64) -> bool {
        at_ms >= self.from_ms
            && at_ms < self.to_ms
            && (!self.full || self.lines.last().is_some_and(|last| at_ms <= last.at_ms))
    }

    /// The lines around a moment: those leading up to it, read from `lead_from_ms`, then those
    /// from it on, read up to `to_ms`. Leading lines cut at the row limit would leave a hole
    /// before the moment, so they are left out.
    pub fn around(
        at_ms: i64,
        lead_from_ms: i64,
        lead: Vec<StoredLine>,
        lead_full: bool,
        after: Vec<StoredLine>,
        after_full: bool,
        to_ms: i64,
    ) -> Self {
        let (from_ms, mut lines) = if lead_full {
            (at_ms, Vec::new())
        } else {
            (lead_from_ms, lead)
        };
        lines.extend(after);
        LinesRead {
            from_ms,
            to_ms,
            lines,
            full: after_full,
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

/// A recording's timeline as read from the store.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Timeline {
    pub axis: TimeAxis,
    pub events: Vec<StoredEvent>,
    pub gaps: Vec<Gap>,
    pub cpu: Vec<Option<u64>>,
    pub memory: Vec<Option<u64>>,
    /// The events or samples reached the row limit: the tracks end early.
    pub tracks_cut: bool,
}

impl Timeline {
    pub fn new(axis: TimeAxis, contents: Contents) -> Self {
        let (cpu, memory) = usage_slots(&contents.samples, axis);
        Timeline {
            axis,
            tracks_cut: is_full(contents.events.len()) || is_full(contents.samples.len()),
            events: contents.events,
            gaps: contents.gaps,
            cpu,
            memory,
        }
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

    fn sample(at_ms: i64, pod: &str, cpu: i64, memory: i64) -> SampleRow {
        SampleRow {
            at_ms,
            pod: pod.into(),
            cpu_millicores: cpu,
            memory_bytes: memory,
        }
    }

    #[test]
    fn recordings_group_under_their_clusters_newest_first() {
        let rows = list_rows(&[
            summary(1, "prod", 10, Some(20)),
            summary(2, "dev", 5, None),
            summary(3, "prod", 30, None),
        ]);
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
    fn rows_say_what_where_when_and_whether_live() {
        let zone = TimeZone::UTC;
        let today = Timestamp::from_millisecond(0).unwrap();
        let live = summary(1, "dev", 60_000, None);
        assert_eq!(
            row_label(&live, today, &zone),
            "Deployment web-1 in shop on dev, since 00:01:00, live"
        );
        let ended = summary(2, "dev", 60_000, Some(120_000));
        assert_eq!(time_range_text(&ended, today, &zone), "00:01:00 – 00:02:00");
        assert_eq!(state_text(&ended), None);
        let paused = RecordingSummary {
            paused: true,
            ..live
        };
        assert_eq!(state_text(&paused), Some("Paused"));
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
    fn usage_sums_pods_per_slot_and_keeps_gaps() {
        let axis = TimeAxis {
            from_ms: 0,
            to_ms: 45_000,
        };
        let (cpu, memory) = usage_slots(
            &[
                sample(0, "a", 100, 10),
                sample(1_000, "b", 50, 20),
                // The same pod twice in a slot counts once, with its higher sample.
                sample(2_000, "a", 120, 5),
                sample(31_000, "a", 10, 1),
                // Outside the axis.
                sample(90_000, "a", 999, 999),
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
        };
        assert!(read(false, 100).holds(99));
        // A live recording's later lines are not in an earlier read.
        assert!(!read(false, 100).holds(100));
        assert!(!read(true, 100).holds(99));
        assert!(read(true, 100).holds(15));
        assert!(!read(false, 100).holds(-5));
    }

    #[test]
    fn lines_around_a_moment_skip_a_cut_lead() {
        let whole = LinesRead::around(50, 0, vec![line(40)], false, vec![line(50)], false, 99);
        assert_eq!((whole.from_ms, whole.lines.len()), (0, 2));
        assert!(whole.holds(10));
        let cut = LinesRead::around(50, 0, vec![line(1)], true, vec![line(50)], true, 99);
        assert_eq!((cut.from_ms, cut.lines.len(), cut.full), (50, 1, true));
        assert_eq!(line_at(&cut.lines, 50), Some(0));
    }

    #[test]
    fn the_axis_reaches_back_to_events_from_before_the_start() {
        let axis = TimeAxis {
            from_ms: 1_000,
            to_ms: 2_000,
        };
        let contents = Contents {
            events: vec![StoredEvent {
                at_ms: 400,
                kind: EventKind::Warning,
                reason: "OOMKilled".into(),
                object_kind: "Pod".into(),
                object_name: "p".into(),
                message: String::new(),
                count: 1,
            }],
            ..Contents::default()
        };
        assert_eq!(axis.reaching(&contents).from_ms, 400);
        assert_eq!(axis.reaching(&Contents::default()), axis);
        let minute = TimeAxis {
            from_ms: 0,
            to_ms: 60_000,
        };
        // Five 15-second slots over a minute: they reach 75 s.
        assert_eq!(minute.slots_cover(), 1.25);
    }

    #[test]
    fn a_repointed_context_gets_its_own_heading() {
        let mut other = summary(2, "dev", 5, None);
        other.cluster = 2;
        let rows = list_rows(&[summary(1, "dev", 0, None), other]);
        assert_eq!(rows[0], ListRow::Cluster("dev".into()));
        assert_eq!(rows[2], ListRow::Cluster("dev (connection 2)".into()));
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
