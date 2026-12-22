//! Exporting a time range of a recording (ADR-0018): a folder with its logs as text, its events
//! and metric samples as CSV, and a README that says what the folder covers and what it lacks.
//!
//! An export leaves Flint's data directory, so it holds no more than it needs: what the recording
//! stored, redacted once more, and the names that say where it came from. It never holds the
//! server's address. Redaction is best effort, which the README says.
//!
//! Rows are read a page at a time through a [`Reader`], so an export never holds a recording in
//! memory and never blocks what is being recorded. The folder is filled under a hidden name next
//! to its destination and gets its own name only once it is whole.
// module-tests: export_tests.rs

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::fs::{File, OpenOptions, Permissions};
use std::io::{self, BufWriter, Write};
use std::os::unix::fs::{OpenOptionsExt as _, PermissionsExt as _};
use std::path::Path;

use jiff::Timestamp;

use super::read::{Answer, Contents, Gap, MAX_READ_ROWS, Query, Reader, RecordingSummary};
use super::scrub::{CUT_MARKER, scrub};
use super::store::{EventKind, GapReason, RecordingError, RecordingId, RecordingTarget, now_ms};
use super::{StoredEvent, StoredLine};
use crate::display::single_line;
use crate::logs::strip_controls;

const README_FILE: &str = "README.txt";
const LOGS_FILE: &str = "logs.txt";
const EVENTS_FILE: &str = "events.csv";
const METRICS_FILE: &str = "metrics.csv";

/// Rows of each kind one page reads. A stored text is at most 64 KiB, so a page stays small
/// whatever it holds.
const PAGE_ROWS: usize = 256;
/// How long nothing may be stored at an end of the range before the README points it out.
/// Samples come every 15 seconds.
const QUIET_MS: i64 = 60_000;
/// How far past the range a loss is looked for: a loss is marked when it is noticed, which is a
/// little after the lines it took.
const LATE_MARKER_MS: i64 = 60_000;
/// Most log streams the README names for a loss outside the range.
const MAX_NAMED_STREAMS: usize = 100;

/// The time to export: from `from_ms` up to but not including `to_ms`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ExportRange {
    pub from_ms: i64,
    pub to_ms: i64,
}

/// What an export wrote.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Exported {
    pub lines: u64,
    pub events: u64,
    pub samples: u64,
    /// Everything known to be missing from the range, a sentence each, as the README lists it.
    /// Empty does not mean complete: the README also says what an export cannot know.
    pub missing: Vec<String>,
}

#[derive(Debug, thiserror::Error)]
pub enum ExportError {
    #[error("the time range is empty")]
    EmptyRange,
    #[error("the destination already exists")]
    Exists,
    #[error("the export was cancelled")]
    Cancelled,
    #[error(transparent)]
    Recording(#[from] RecordingError),
    #[error("could not write the export: {0}")]
    Io(#[from] io::Error),
}

/// Writes `range` of recording `id` to a new folder at `folder`, readable by its owner only.
///
/// `folder` must not exist and its parent must: nothing is ever replaced. It appears whole or not
/// at all. `cancelled` is asked before every page and before the folder gets its name.
///
/// Reads and writes files for as long as it takes: never call it on the UI or an async thread.
pub fn export(
    reader: &Reader,
    id: RecordingId,
    range: ExportRange,
    folder: &Path,
    cancelled: impl Fn() -> bool,
) -> Result<Exported, ExportError> {
    if range.from_ms >= range.to_ms {
        return Err(ExportError::EmptyRange);
    }
    refuse_existing(folder)?;
    let exported_ms = now_ms();
    let summary = summary(reader, id)?;
    let before = bounds(reader, id)?;

    let parent = match folder.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent,
        _ => Path::new("."),
    };
    // Removed when dropped, so a failed or cancelled export leaves nothing.
    let draft = tempfile::Builder::new()
        .prefix(".flint-export-")
        .permissions(Permissions::from_mode(0o700))
        .tempdir_in(parent)?;

    let mut files = Files::create(draft.path(), &summary, range)?;
    let crowded = pages(reader, id, range, &cancelled, |page| files.write(&page))?;
    let lost_outside = markers_outside(reader, id, range, &cancelled)?;
    let after = bounds(reader, id)?;

    let mut missing = Vec::new();
    let coverage = Coverage {
        summary: &summary,
        range,
        exported_ms,
        before,
        after,
    };
    coverage.missing(&mut missing);
    missing.extend(files.gaps.values().map(|gap| gap_note(gap, exported_ms)));
    if files.markers > 0 {
        missing.push(format!(
            "Log lines were lost at {} marked in {LOGS_FILE} with \"{CUT_MARKER}\". After a loss, \
             that log stream stored nothing until it restarted.",
            counted(files.markers, "place", "places"),
        ));
    }
    lost_outside.missing(&mut missing);
    if let Some(first) = crowded.first() {
        missing.push(format!(
            "At {} there were {MAX_READ_ROWS} or more rows of one kind within one millisecond, \
             the first at {}. Rows past the first {MAX_READ_ROWS} of such a moment are left out.",
            counted(crowded.len() as u64, "moment", "moments"),
            time(*first),
        ));
    }

    let exported = Exported {
        lines: files.lines,
        events: files.events,
        samples: files.samples,
        missing,
    };
    files.finish()?;
    let mut readme = create(&draft.path().join(README_FILE))?;
    readme.write_all(readme_text(&coverage, &exported).as_bytes())?;
    finish(readme)?;
    File::open(draft.path())?.sync_all()?;

    if cancelled() {
        return Err(ExportError::Cancelled);
    }
    // A rename replaces an empty folder but nothing else, so a race here loses no data.
    refuse_existing(folder)?;
    std::fs::rename(draft.path(), folder)?;
    let _ = draft.keep();
    // The export is whole and in place; a parent that cannot be synced does not undo that.
    let _ = File::open(parent).and_then(|dir| dir.sync_all());
    Ok(exported)
}

/// Refuses a destination that names anything already, a dangling link included.
fn refuse_existing(folder: &Path) -> Result<(), ExportError> {
    match std::fs::symlink_metadata(folder) {
        Ok(_) => Err(ExportError::Exists),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e.into()),
    }
}

fn summary(reader: &Reader, id: RecordingId) -> Result<RecordingSummary, RecordingError> {
    let Answer::List(listed) = reader.query(Query::List)? else {
        unreachable!("a list answers a list");
    };
    listed
        .into_iter()
        .find(|summary| summary.id == id)
        .ok_or(RecordingError::UnknownRecording)
}

fn bounds(reader: &Reader, id: RecordingId) -> Result<Option<(i64, i64)>, RecordingError> {
    let Answer::Bounds(bounds) = reader.query(Query::Bounds { id })? else {
        unreachable!("bounds answer bounds");
    };
    Ok(bounds)
}

/// Gives `each` everything stored in `range`, in time order, a page at a time. Returns the
/// moments that held as many rows of one kind as a read returns at most: later rows of the same
/// millisecond cannot be read.
///
/// A gap that spans pages is in each of them.
fn pages(
    reader: &Reader,
    id: RecordingId,
    range: ExportRange,
    cancelled: &impl Fn() -> bool,
    mut each: impl FnMut(Contents) -> io::Result<()>,
) -> Result<Vec<i64>, ExportError> {
    let (mut at, mut limit) = (range.from_ms, PAGE_ROWS);
    let mut crowded = Vec::new();
    while at < range.to_ms {
        if cancelled() {
            return Err(ExportError::Cancelled);
        }
        let Answer::Contents(mut page) = reader.query(Query::Contents {
            id,
            from_ms: at,
            to_ms: range.to_ms,
            limit,
        })?
        else {
            unreachable!("contents answer contents");
        };
        // A kind that filled the page may have more rows at its last time: only what is before
        // the earliest such time is whole.
        let Some(whole_until) = whole_until(&page, limit) else {
            each(page)?;
            break;
        };
        if whole_until > at {
            keep_before(&mut page, whole_until);
            each(page)?;
            (at, limit) = (whole_until, PAGE_ROWS);
        } else if limit < MAX_READ_ROWS {
            // The whole page is one millisecond: read more of it.
            limit = (limit * 4).min(MAX_READ_ROWS);
        } else {
            crowded.push(at);
            at += 1; // below `to_ms`, so it cannot overflow
            keep_before(&mut page, at);
            each(page)?;
            limit = PAGE_ROWS;
        }
    }
    Ok(crowded)
}

/// The earliest last time among the kinds that filled a page of `limit`, if any did.
fn whole_until(page: &Contents, limit: usize) -> Option<i64> {
    fn last<T>(rows: &[T], limit: usize, at: impl Fn(&T) -> i64) -> Option<i64> {
        rows.last().filter(|_| rows.len() >= limit).map(at)
    }
    [
        last(&page.lines, limit, |row| row.at_ms),
        last(&page.events, limit, |row| row.at_ms),
        last(&page.samples, limit, |row| row.at_ms),
        last(&page.gaps, limit, |gap| gap.from_ms),
    ]
    .into_iter()
    .flatten()
    .min()
}

fn keep_before(page: &mut Contents, until: i64) {
    page.lines.retain(|row| row.at_ms < until);
    page.events.retain(|row| row.at_ms < until);
    page.samples.retain(|row| row.at_ms < until);
    page.gaps.retain(|gap| gap.from_ms < until);
}

/// Whether a line is the store's own mark of a loss. Only those are stored as truncated, so a
/// container that logs the same text is not taken for one.
fn is_marker(line: &StoredLine) -> bool {
    line.truncated && line.text.starts_with(CUT_MARKER)
}

/// Log streams with a loss marked outside the range, which can still have cost lines inside it.
#[derive(Default)]
struct LostOutside {
    /// The last such loss of each pod and container.
    streams: BTreeMap<(String, String), i64>,
    /// There were more streams than are named.
    more: bool,
}

impl LostOutside {
    fn note(&mut self, line: StoredLine) {
        let stream = (line.pod, line.container);
        if self.streams.len() >= MAX_NAMED_STREAMS && !self.streams.contains_key(&stream) {
            self.more = true;
            return;
        }
        self.streams.insert(stream, line.at_ms);
    }

    fn missing(&self, missing: &mut Vec<String>) {
        for ((pod, container), at_ms) in &self.streams {
            missing.push(format!(
                "{}/{} lost log lines, marked at {}, outside this range. After a loss a log \
                 stream stores nothing until it restarts, so its lines in this range can be \
                 missing.",
                label(pod),
                label(container),
                time(*at_ms),
            ));
        }
        if self.more {
            missing.push("More log streams than named here lost lines outside this range.".into());
        }
    }
}

/// The losses marked before `range`, whose streams may not have restarted by then, and just
/// after it, where a loss of its last lines is marked.
fn markers_outside(
    reader: &Reader,
    id: RecordingId,
    range: ExportRange,
    cancelled: &impl Fn() -> bool,
) -> Result<LostOutside, ExportError> {
    let mut lost = LostOutside::default();
    let around = [
        (i64::MIN, range.from_ms),
        (range.to_ms, range.to_ms.saturating_add(LATE_MARKER_MS)),
    ];
    for (from_ms, to_ms) in around {
        let outside = ExportRange { from_ms, to_ms };
        pages(reader, id, outside, cancelled, |page| {
            page.lines
                .into_iter()
                .filter(is_marker)
                .for_each(|line| lost.note(line));
            Ok(())
        })?;
    }
    Ok(lost)
}

/// The files being filled, and what went into them.
struct Files {
    logs: BufWriter<File>,
    events_csv: BufWriter<File>,
    metrics_csv: BufWriter<File>,
    lines: u64,
    events: u64,
    samples: u64,
    /// Loss markers among the lines, not counted as lines.
    markers: u64,
    /// The pauses met so far, by when they began.
    gaps: BTreeMap<i64, Gap>,
}

impl Files {
    fn create(dir: &Path, summary: &RecordingSummary, range: ExportRange) -> io::Result<Self> {
        let mut logs = create(&dir.join(LOGS_FILE))?;
        let mut events_csv = create(&dir.join(EVENTS_FILE))?;
        let mut metrics_csv = create(&dir.join(METRICS_FILE))?;
        // Said here too, for when this file is passed on alone.
        writeln!(
            logs,
            "# {}, from {} to {}. Can be incomplete and can hold secrets: see {README_FILE}.",
            subject(summary),
            time(range.from_ms),
            time(range.to_ms),
        )?;
        write!(
            events_csv,
            "time,type,reason,object_kind,object_name,count,message\r\n"
        )?;
        write!(metrics_csv, "time,pod,cpu_millicores,memory_bytes\r\n")?;
        Ok(Files {
            logs,
            events_csv,
            metrics_csv,
            lines: 0,
            events: 0,
            samples: 0,
            markers: 0,
            gaps: BTreeMap::new(),
        })
    }

    fn write(&mut self, page: &Contents) -> io::Result<()> {
        let mut gaps = Vec::new();
        for gap in &page.gaps {
            // The latest read of a gap wins: it can have closed since.
            if self.gaps.insert(gap.from_ms, *gap).is_none() {
                gaps.push(gap);
            }
        }
        let mut gaps = gaps.into_iter().peekable();
        for line in &page.lines {
            while let Some(gap) = gaps.next_if(|gap| gap.from_ms <= line.at_ms) {
                self.write_gap(gap)?;
            }
            self.write_line(line)?;
        }
        gaps.try_for_each(|gap| self.write_gap(gap))?;
        for event in &page.events {
            self.write_event(event)?;
        }
        for sample in &page.samples {
            write!(
                self.metrics_csv,
                "{},{},{},{}\r\n",
                time(sample.at_ms),
                csv(&sample.pod),
                sample.cpu_millicores,
                sample.memory_bytes,
            )?;
            self.samples += 1;
        }
        Ok(())
    }

    fn write_gap(&mut self, gap: &Gap) -> io::Result<()> {
        writeln!(
            self.logs,
            "# {} paused: {}",
            time(gap.from_ms),
            reason(gap.reason)
        )
    }

    fn write_line(&mut self, line: &StoredLine) -> io::Result<()> {
        if is_marker(line) {
            self.markers += 1;
        } else {
            self.lines += 1;
        }
        // As Save logs writes a line. Redacted again: an older Flint may have known fewer kinds
        // of credentials when it stored it.
        writeln!(
            self.logs,
            "[{}/{}] {} {}",
            label(&line.pod),
            label(&line.container),
            time(line.at_ms),
            scrub(&strip_controls(&line.text)),
        )
    }

    fn write_event(&mut self, event: &StoredEvent) -> io::Result<()> {
        let kind = match event.kind {
            EventKind::Normal => "Normal",
            EventKind::Warning => "Warning",
        };
        write!(
            self.events_csv,
            "{},{kind},{},{},{},{},{}\r\n",
            time(event.at_ms),
            csv(&scrub(&plain(&event.reason))),
            csv(&event.object_kind),
            csv(&event.object_name),
            event.count,
            csv(&scrub(&plain(&event.message))),
        )?;
        self.events += 1;
        Ok(())
    }

    fn finish(self) -> io::Result<()> {
        finish(self.logs)?;
        finish(self.events_csv)?;
        finish(self.metrics_csv)
    }
}

/// A new file only its owner can read.
fn create(path: &Path) -> io::Result<BufWriter<File>> {
    OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)
        .map(BufWriter::new)
}

fn finish(file: BufWriter<File>) -> io::Result<()> {
    file.into_inner()
        .map_err(io::IntoInnerError::into_error)?
        .sync_all()
}

/// What the recording covers of the range.
struct Coverage<'a> {
    summary: &'a RecordingSummary,
    range: ExportRange,
    exported_ms: i64,
    /// The first and last time anything was stored, before and after the rows were read.
    before: Option<(i64, i64)>,
    after: Option<(i64, i64)>,
}

impl Coverage<'_> {
    fn missing(&self, missing: &mut Vec<String>) {
        let (from, to) = (self.range.from_ms, self.range.to_ms);
        let started = self.summary.started_ms;
        if started > from {
            missing.push(format!(
                "The recording started at {}, after the start of this range.",
                time(started)
            ));
        }
        match self.summary.ended_ms {
            Some(ended) if ended < to => missing.push(format!(
                "The recording ended at {}, before the end of this range.",
                time(ended)
            )),
            None if self.summary.running() && to > self.exported_ms - QUIET_MS => {
                missing.push(format!(
                    "The recording had not ended when it was exported, at {}. What it stored after \
                 that is not here.",
                    time(self.exported_ms)
                ))
            }
            _ => {}
        }
        if self.summary.abandoned && self.before.is_none_or(|(_, last)| last < to) {
            missing.push(
                "The recording was interrupted: Flint stopped without ending it, so its last \
                 data can be missing."
                    .into(),
            );
        }

        // The part of the range the recording ran in.
        let start = from.max(started);
        let end = to.min(match (self.summary.ended_ms, self.before) {
            (Some(ended), _) => ended,
            (None, Some((_, last))) if self.summary.abandoned => last,
            (None, _) => self.exported_ms,
        });
        let nothing = |from: i64, to: i64| {
            format!(
                "Nothing is stored from {} to {}: it was removed by the storage limits, or \
                 nothing was captured.",
                time(from),
                time(to)
            )
        };
        match self.before {
            _ if start >= end => {}
            None => missing.push(nothing(start, end)),
            Some((first, last)) => {
                if first.saturating_sub(start) > QUIET_MS {
                    missing.push(nothing(start, first.min(end)));
                }
                if end.saturating_sub(last) > QUIET_MS {
                    missing.push(nothing(last.max(start), end));
                }
            }
        }

        // The storage limits remove the oldest first, maybe ahead of what was being read.
        if let Some((first, _)) = self.before
            && first < to
            && self.after.is_none_or(|(now, _)| now > first.max(from))
        {
            missing.push(
                "The storage limits removed older data while it was being exported, so some of \
                 it can be missing."
                    .into(),
            );
        }
    }
}

fn gap_note(gap: &Gap, exported_ms: i64) -> String {
    let until = match gap.to_ms {
        Some(to) => time(to),
        None => format!("the time of the export, {}", time(exported_ms)),
    };
    format!(
        "Paused from {} to {until}: {}.",
        time(gap.from_ms),
        reason(gap.reason)
    )
}

fn reason(reason: GapReason) -> &'static str {
    match reason {
        GapReason::SignInNeeded => "a sign-in was needed",
        GapReason::Disconnected => "the cluster was disconnected",
    }
}

fn readme_text(coverage: &Coverage<'_>, exported: &Exported) -> String {
    let summary = coverage.summary;
    let mut text = String::new();
    let _ = write!(
        text,
        "Flint recording export\n\
         \n\
         {}\n\
         Cluster:   {}\n\
         Namespace: {}\n\
         From:      {}\n\
         To:        {} (not included)\n\
         Exported:  {}\n\
         Times are in UTC.\n\
         \n\
         This export can hold secrets\n\
         Flint replaced the credentials it recognized in logs and events. That is best effort: \
         others, and personal data, can remain. Read it before you share it.\n\
         \n\
         Files\n\
         - {LOGS_FILE}: {}\n\
         - {EVENTS_FILE}: {}\n\
         - {METRICS_FILE}: {}\n\
         In the CSV files, text that a spreadsheet could run as a formula starts with an added '.\n\
         \n\
         Known to be missing\n",
        target(&summary.target),
        label(&summary.context),
        label(&summary.namespace),
        time(coverage.range.from_ms),
        time(coverage.range.to_ms),
        time(coverage.exported_ms),
        counted(exported.lines, "log line", "log lines"),
        counted(exported.events, "Kubernetes event", "Kubernetes events"),
        counted(
            exported.samples,
            "CPU and memory sample",
            "CPU and memory samples"
        ),
    );
    if exported.missing.is_empty() {
        text.push_str("- Nothing that this export knows of.\n");
    }
    for sentence in &exported.missing {
        let _ = writeln!(text, "- {sentence}");
    }
    text.push_str(
        "\n\
         Not known to this export\n\
         - Whether events and usage could be read all the time. None here does not mean there \
         were none.\n\
         - Rows that were not stored because the recording was full or the disk was busy.\n\
         - Pods left out at a recording's pod limit.\n\
         - The oldest pauses, when a recording paused very often.\n",
    );
    text
}

/// What was recorded and where, on one line.
fn subject(summary: &RecordingSummary) -> String {
    format!(
        "{} in {} on {}",
        target(&summary.target),
        label(&summary.namespace),
        label(&summary.context)
    )
}

fn target(target: &RecordingTarget) -> String {
    match target {
        RecordingTarget::Workload { kind, name } => format!("{} {}", label(kind), label(name)),
        RecordingTarget::Pod { name } => format!("Pod {}", label(name)),
        RecordingTarget::Selector { selector } => format!("Pods matching {}", label(selector)),
    }
}

/// A name on one line. A context's name can be anything, a URL with a password included.
fn label(name: &str) -> String {
    single_line(&scrub(name))
}

fn counted(count: u64, one: &str, many: &str) -> String {
    format!("{count} {}", if count == 1 { one } else { many })
}

/// A time as RFC 3339 in UTC with milliseconds, which sorts as text.
fn time(at_ms: i64) -> String {
    match Timestamp::from_millisecond(at_ms) {
        Ok(at) => format!("{at:.3}"),
        // Outside the years a timestamp can have.
        Err(_) => format!("{at_ms} ms"),
    }
}

/// `text` without terminal control sequences, its line breaks kept.
fn plain(text: &str) -> String {
    let lines = text.replace("\r\n", "\n").replace('\r', "\n");
    let lines: Vec<_> = lines.split('\n').map(strip_controls).collect();
    lines.join("\n")
}

/// `text` as one CSV field (RFC 4180). Events hold text that anyone who can write to the cluster
/// chose, so one that a spreadsheet would run as a formula gets a quote before it.
fn csv(text: &str) -> String {
    const FORMULA: [char; 8] = [
        '=', '+', '-', '@', '\u{ff1d}', '\u{ff0b}', '\u{ff0d}', '\u{ff20}',
    ];
    let quote = if text.trim_start().starts_with(FORMULA) {
        "'"
    } else {
        ""
    };
    if text.contains([',', '"', '\n', '\r']) {
        format!("\"{quote}{}\"", text.replace('"', "\"\""))
    } else {
        format!("{quote}{text}")
    }
}

#[cfg(test)]
#[path = "export_tests.rs"]
mod tests;
