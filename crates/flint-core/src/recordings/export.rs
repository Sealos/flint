//! Exporting a time range of a recording (ADR-0018): a folder with its logs as text, its events
//! and metric samples as CSV, and a README that says what the folder covers and what it lacks.
//!
//! An export leaves Flint's data directory, so it holds no more than it needs: what the recording
//! stored, redacted once more, and the names that say where it came from. A context's name that
//! can be a server's address is hidden. Redaction is best effort, which the README says.
//!
//! Rows are read a page at a time through a [`Reader`], so an export never holds a recording in
//! memory and never blocks what is being recorded. The folder is filled under a hidden name next
//! to its destination and gets its own name only once it is whole.
// module-tests: export_tests.rs

use std::borrow::Cow;
use std::fmt::Write as _;
use std::fs::{File, OpenOptions, Permissions};
use std::io::{self, BufWriter, Read as _, Write};
use std::net::Ipv6Addr;
use std::os::unix::fs::{OpenOptionsExt as _, PermissionsExt as _};
use std::path::Path;

use jiff::Timestamp;

use super::export_read::{Losses, MAX_NAMED, Page, Rows, StreamLoss, is_full_marker};
use super::markers::{EARLIER_LOGS_MISSING, Missing};
use super::read::{Answer, Gap, Query, Reader, RecordingSummary};
use super::schema::LOSSES_VERSION;
use super::scrub::{CUT_MARKER, scrub};
use super::store::{
    EventKind, FULL_TEXT, GapReason, RecordingError, RecordingId, RecordingTarget, SampleRow,
    now_ms,
};
use super::{Missed, ReadWhole, StoredEvent, StoredLine, TrackReads};
use crate::display::single_line;
use crate::incident_history::shared_context;
use crate::logs::strip_controls;

const README_FILE: &str = "README.txt";
const LOGS_FILE: &str = "logs.txt";
const EVENTS_FILE: &str = "events.csv";
const METRICS_FILE: &str = "metrics.csv";

/// How the hidden folder an export is filled in starts.
const DRAFT_PREFIX: &str = ".flint-export-";
/// In every draft, locked while its export runs: what tells a draft left by a crash.
const DRAFT_FILE: &str = ".flint-export-draft";
const DRAFT_MARK: &str = "Flint: an unfinished recording export. Safe to delete.\n";
/// Everything a draft can hold, its mark last.
const DRAFT_FILES: [&str; 5] = [
    LOGS_FILE,
    EVENTS_FILE,
    METRICS_FILE,
    README_FILE,
    DRAFT_FILE,
];

/// How long nothing may be stored at an end of the range before the README points it out.
/// Samples come every 15 seconds.
const QUIET_MS: i64 = 60_000;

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
/// `folder` must not exist and its parent must: no file is ever replaced, only at most an empty
/// folder made there in the last moment. It appears whole or not at all. `cancelled` is asked
/// before every page and before the folder gets its name.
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
    let summary = reader.recording(id)?;
    let was_running = summary.running();
    let before = bounds(reader, id)?;

    let parent = parent_of(folder);
    // Removed when dropped, so a failed or cancelled export leaves nothing.
    let draft = tempfile::Builder::new()
        .prefix(DRAFT_PREFIX)
        .permissions(Permissions::from_mode(0o700))
        .tempdir_in(parent)?;
    let mark = mark_draft(draft.path())?;

    // The part of the range the recording ran in, and whether its events and usage were read there.
    // Asked before the rows, for rows stored later can't be here, and again after them, for rows
    // removed meanwhile can't either. One read transaction for all of it would tell the same, but
    // the writer stores nothing while a reader holds back its log.
    let ran = ran(&summary, range, exported_ms, before);
    let whole = match ran {
        Some((from_ms, to_ms)) => read_whole(reader, id, from_ms, to_ms)?,
        None => ReadWhole::default(),
    };

    let mut files = Files::create(draft.path(), &summary, range)?;
    files.pauses = reader.pauses(id, range)?;
    let (mut lines, mut events, mut samples) = (Rows::lines(), Rows::events(), Rows::samples());
    each_page(reader, id, range, &cancelled, &mut lines, |row| {
        files.write_line(&row)
    })?;
    files.write_pauses(i64::MAX)?;
    each_page(reader, id, range, &cancelled, &mut events, |row| {
        files.write_event(&row)
    })?;
    each_page(reader, id, range, &cancelled, &mut samples, |row| {
        files.write_sample(&row)
    })?;
    if cancelled() {
        return Err(ExportError::Cancelled);
    }

    let losses = if reader.version >= LOSSES_VERSION {
        let found = reader.losses(id, range, &cancelled)?;
        Some(found.ok_or(ExportError::Cancelled)?)
    } else {
        None
    };
    // Asked last, so what was lost meanwhile is told too. Fails if the recording was deleted,
    // whose rows then stopped coming.
    let mut coverage = Coverage {
        losses,
        pauses: reader.pauses(id, range)?,
        after: bounds(reader, id)?,
        summary: reader.recording(id)?,
        was_running,
        range,
        exported_ms,
        before,
        markers: files.markers,
        full_markers: files.full_markers,
        first_line: files.first_line,
        ran,
        whole,
    };
    if let Some((from_ms, to_ms)) = ran {
        let still = read_whole(reader, id, from_ms, to_ms)?;
        coverage.whole.events &= still.events;
        coverage.whole.usage &= still.usage;
    }
    let exported = Exported {
        lines: files.lines,
        events: files.events,
        samples: files.samples,
        missing: coverage.missing(),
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
    // The export is whole and in place: nothing from here on undoes that.
    let _ = std::fs::remove_file(folder.join(DRAFT_FILE));
    drop(mark);
    let _ = File::open(parent).and_then(|dir| dir.sync_all());
    Ok(exported)
}

fn parent_of(folder: &Path) -> &Path {
    match folder.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent,
        _ => Path::new("."),
    }
}

/// Marks `draft` as an export under way, for as long as the file is held.
fn mark_draft(draft: &Path) -> io::Result<File> {
    let mut mark = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(draft.join(DRAFT_FILE))?;
    // Where a file can't be locked, the cleanup can't lock it either and leaves it.
    let _ = mark.lock();
    mark.write_all(DRAFT_MARK.as_bytes())?;
    Ok(mark)
}

/// Removes from `parent` the drafts that exports left when Flint crashed or was killed, and
/// returns how many. Drafts can hold logs.
///
/// Only a folder that has both a draft's name and the mark Flint writes in it is touched, never
/// one whose export still runs, and only the files an export writes are deleted: a folder with
/// anything else in it stays.
pub fn remove_abandoned_drafts(parent: &Path) -> io::Result<usize> {
    let mut removed = 0;
    for entry in std::fs::read_dir(parent)? {
        let entry = entry?;
        let named = entry
            .file_name()
            .as_encoded_bytes()
            .starts_with(DRAFT_PREFIX.as_bytes());
        // Of the entry itself: a link is not followed.
        if !named || !entry.file_type()?.is_dir() {
            continue;
        }
        match remove_draft(&entry.path()) {
            Ok(true) => removed += 1,
            Ok(false) => {}
            // The others are still tried.
            Err(error) => tracing::debug!(%error, "an unfinished export was not removed"),
        }
    }
    Ok(removed)
}

fn remove_draft(draft: &Path) -> io::Result<bool> {
    let path = draft.join(DRAFT_FILE);
    match std::fs::symlink_metadata(&path) {
        Ok(found) if found.is_file() => {}
        Ok(_) => return Ok(false),
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(false),
        Err(e) => return Err(e),
    }
    let mark = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(&path)?;
    if mark.try_lock().is_err() {
        return Ok(false);
    }
    let mut text = String::new();
    (&mark)
        .take(DRAFT_MARK.len() as u64 + 1)
        .read_to_string(&mut text)?;
    if text != DRAFT_MARK {
        return Ok(false);
    }
    for entry in std::fs::read_dir(draft)? {
        let name = entry?.file_name();
        if !DRAFT_FILES.iter().any(|file| name == *file) {
            return Ok(false);
        }
    }
    // The mark goes last, so a removal cut short can be finished later.
    for file in [
        LOGS_FILE,
        EVENTS_FILE,
        METRICS_FILE,
        README_FILE,
        DRAFT_FILE,
    ] {
        match std::fs::remove_file(draft.join(file)) {
            Err(e) if e.kind() != io::ErrorKind::NotFound => return Err(e),
            _ => {}
        }
    }
    std::fs::remove_dir(draft)?;
    Ok(true)
}

/// Refuses a destination that names anything already, a dangling link included.
fn refuse_existing(folder: &Path) -> Result<(), ExportError> {
    match std::fs::symlink_metadata(folder) {
        Ok(_) => Err(ExportError::Exists),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e.into()),
    }
}

fn bounds(reader: &Reader, id: RecordingId) -> Result<Option<(i64, i64)>, RecordingError> {
    let Answer::Bounds(bounds) = reader.query(Query::Bounds { id })? else {
        unreachable!("bounds answer bounds");
    };
    Ok(bounds)
}

fn read_whole(
    reader: &Reader,
    id: RecordingId,
    from_ms: i64,
    to_ms: i64,
) -> Result<ReadWhole, RecordingError> {
    let Answer::ReadWhole(whole) = reader.query(Query::ReadWhole { id, from_ms, to_ms })? else {
        unreachable!("a stretch answers whether it was read");
    };
    Ok(whole)
}

/// Gives `each` every row of one kind in `range`, in time order, a page at a time.
fn each_page<T>(
    reader: &Reader,
    id: RecordingId,
    range: ExportRange,
    cancelled: &impl Fn() -> bool,
    rows: &mut Rows<T>,
    mut each: impl FnMut(T) -> io::Result<()>,
) -> Result<(), ExportError> {
    loop {
        if cancelled() {
            return Err(ExportError::Cancelled);
        }
        let Page { rows: page, more } = rows.next(reader, id, range)?;
        page.into_iter().try_for_each(&mut each)?;
        if !more {
            return Ok(());
        }
    }
}

/// Whether a line is the store's own mark of a loss. Only those are stored as truncated, so a
/// container that logs the same text is not taken for one.
fn is_marker(line: &StoredLine) -> bool {
    line.truncated && line.text.starts_with(CUT_MARKER)
}

/// The files being filled, and what went into them.
struct Files {
    logs: BufWriter<File>,
    events_csv: BufWriter<File>,
    metrics_csv: BufWriter<File>,
    lines: u64,
    /// The time of the first line here.
    first_line: Option<i64>,
    events: u64,
    samples: u64,
    /// Loss markers among the lines, not counted as lines: of streams that then stored nothing,
    /// and of lines a full recording had no room for.
    markers: u64,
    full_markers: u64,
    /// The pauses to mark in the logs, and how many are.
    pauses: Vec<Gap>,
    paused: usize,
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
            first_line: None,
            events: 0,
            samples: 0,
            markers: 0,
            full_markers: 0,
            pauses: Vec::new(),
            paused: 0,
        })
    }

    /// Marks the pauses that began by `until_ms` and are not marked yet.
    fn write_pauses(&mut self, until_ms: i64) -> io::Result<()> {
        while let Some(gap) = self.pauses.get(self.paused)
            && gap.from_ms <= until_ms
        {
            writeln!(
                self.logs,
                "# {} paused: {}",
                time(gap.from_ms),
                reason(gap.reason)
            )?;
            self.paused += 1;
        }
        Ok(())
    }

    fn write_sample(&mut self, sample: &SampleRow) -> io::Result<()> {
        write!(
            self.metrics_csv,
            "{},{},{},{}\r\n",
            time(sample.at_ms),
            csv(&label(&sample.pod)),
            sample.cpu_millicores,
            sample.memory_bytes,
        )?;
        self.samples += 1;
        Ok(())
    }

    fn write_line(&mut self, line: &StoredLine) -> io::Result<()> {
        self.write_pauses(line.at_ms)?;
        if is_marker(line) && is_full_marker(&line.text) {
            self.full_markers += 1;
        } else if is_marker(line) {
            self.markers += 1;
        } else if line.text != FULL_TEXT {
            self.lines += 1;
            self.first_line.get_or_insert(line.at_ms);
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
        // Of an event Flint wrote itself, the reason and not the technical detail behind it.
        let message = if event.reason == EARLIER_LOGS_MISSING {
            Cow::Owned(Missing::read(&event.message).message())
        } else {
            Cow::Borrowed(event.message.as_str())
        };
        write!(
            self.events_csv,
            "{},{kind},{},{},{},{},{}\r\n",
            time(event.at_ms),
            csv(&scrub(&plain(&event.reason))),
            csv(&label(&event.object_kind)),
            csv(&label(&event.object_name)),
            event.count,
            csv(&scrub(&plain(&message))),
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

/// The part of `range` a recording ran in, if any. `before` is when it stored its first and last.
fn ran(
    summary: &RecordingSummary,
    range: ExportRange,
    exported_ms: i64,
    before: Option<(i64, i64)>,
) -> Option<(i64, i64)> {
    let start = range.from_ms.max(summary.started_ms);
    let end = match (summary.ended_ms, before) {
        (Some(ended), _) => ended,
        (None, Some((_, last))) if summary.abandoned => last,
        (None, _) => exported_ms,
    };
    let end = end.min(range.to_ms);
    (start < end).then_some((start, end))
}

/// What the recording covers of the range, and what it lost.
struct Coverage {
    /// As it was once every row was read.
    summary: RecordingSummary,
    /// It still recorded when the export began.
    was_running: bool,
    range: ExportRange,
    exported_ms: i64,
    /// The first and last time anything was stored, before and after the rows were read.
    before: Option<(i64, i64)>,
    after: Option<(i64, i64)>,
    pauses: Vec<Gap>,
    /// Loss markers written to the logs, as [`Files`] counts them.
    markers: u64,
    full_markers: u64,
    first_line: Option<i64>,
    /// The part of the range the recording ran in, if any.
    ran: Option<(i64, i64)>,
    /// Whether events and usage were read over all of [`Self::ran`], and are still kept.
    whole: ReadWhole,
    /// `None` when the store is too old to find them.
    losses: Option<Losses>,
}

impl Coverage {
    /// Everything known to be missing, a sentence each.
    fn missing(&self) -> Vec<String> {
        let mut missing = Vec::new();
        self.ends(&mut missing);
        missing.extend(
            self.pauses
                .iter()
                .map(|gap| gap_note(gap, self.exported_ms)),
        );
        self.lost_logs(&mut missing);
        self.uncaptured(&mut missing);
        missing
    }

    /// When the recording reached its size limit, if that was before the range ended and it has
    /// had no room since.
    fn full_since(&self) -> Option<i64> {
        let full = self.summary.uncaptured.full_ms;
        full.filter(|full| *full < self.range.to_ms)
    }

    /// Where the recording does not reach over the range.
    fn ends(&self, missing: &mut Vec<String>) {
        let (from, to) = (self.range.from_ms, self.range.to_ms);
        let started = self.summary.started_ms;
        if started > from {
            missing.push(format!(
                "The recording started at {}, after the start of this range.",
                time(started)
            ));
        }
        if self.was_running && to > self.exported_ms.saturating_sub(QUIET_MS) {
            missing.push(format!(
                "The recording had not ended when it was exported, at {}. What it stored after \
                 that is not here.",
                time(self.exported_ms)
            ));
        } else if let Some(ended) = self.summary.ended_ms.filter(|ended| *ended < to) {
            missing.push(format!(
                "The recording ended at {}, before the end of this range.",
                time(ended)
            ));
        }
        // Its end is the last it stored: what it had not stored yet can be of a range that ends
        // a little before that too.
        let end = self.summary.ended_ms.or(self.before.map(|(_, last)| last));
        if self.summary.abandoned && end.is_none_or(|end| end < to.saturating_add(QUIET_MS)) {
            missing.push(
                "The recording was interrupted: Flint stopped without ending it, so lines, \
                 events and usage of its last moments may be missing."
                    .into(),
            );
        }

        let nothing = |from: i64, to: i64| {
            format!(
                "Nothing is stored from {} to {}: it was removed by the storage limits, or \
                 nothing was captured.",
                time(from),
                time(to)
            )
        };
        match (self.ran, self.before) {
            (None, _) => {}
            (Some((start, end)), None) => missing.push(nothing(start, end)),
            (Some((start, end)), Some((first, last))) => {
                if first.saturating_sub(start) > QUIET_MS {
                    missing.push(nothing(start, first.min(end)));
                }
                if end.saturating_sub(last) > QUIET_MS {
                    missing.push(nothing(last.max(start), end));
                }
            }
        }

        // However little it was: nothing else says so.
        if let Some(upto) = self.summary.uncaptured.logs_evicted_ms
            && upto >= from
        {
            missing.push(format!(
                "The storage limits removed the logs up to {}.",
                time(upto)
            ));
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

    fn lost_logs(&self, missing: &mut Vec<String>) {
        if self.markers > 0 {
            missing.push(format!(
                "Log lines were lost at {} marked in {LOGS_FILE} with \"{CUT_MARKER}\". After a \
                 loss, that log stream stored nothing until it restarted.",
                counted(self.markers, "place", "places"),
            ));
        }
        let Some(losses) = &self.losses else {
            missing.push(
                "An older Flint wrote the recordings file last. Logs lost before or after this \
                 range, or removed by the storage limits, were not looked for and may be missing."
                    .into(),
            );
            return;
        };
        if losses.inside > self.markers + self.full_markers {
            missing
                .push("More log lines of this range were lost while it was being exported.".into());
        }
        // Once for the recording, however many streams it had no room for.
        if self.full_since().is_none() {
            if let Some(at_ms) = losses.full_before {
                missing.push(format!(
                    "The recording was full before this range, noticed at {}, and is not known \
                     to have had room again before it.",
                    time(at_ms)
                ));
            } else if self.full_markers > 0 {
                missing.push(format!(
                    "The recording was full for a time, and log lines lost meanwhile are marked \
                     in {LOGS_FILE}."
                ));
            } else if let Some(at_ms) = losses.full_after {
                missing.push(format!(
                    "The recording was full, noticed at {}, after this range. Log lines lost \
                     then may include lines of this range.",
                    time(at_ms)
                ));
            }
        }
        let stream = |loss: &StreamLoss| format!("{}/{}", label(&loss.pod), label(&loss.container));
        for loss in &losses.before {
            missing.push(format!(
                "{} lost log lines before this range, noticed at {}. After a loss a log stream \
                 stores nothing until it restarts, and it is not known to have restarted before \
                 this range.",
                stream(loss),
                time(loss.at_ms),
            ));
        }
        for loss in &losses.after {
            missing.push(format!(
                "{} lost log lines, noticed at {}, after this range. They may include lines of \
                 this range.",
                stream(loss),
                time(loss.at_ms),
            ));
        }
        for lost in &losses.unread {
            let of = match lost.object_kind.as_str() {
                "Pod" => label(&lost.object_name),
                kind => format!("{} {}", label(kind), label(&lost.object_name)),
            };
            let what = match &lost.what {
                Missing::LeftOut(count) => format!(
                    "The logs of {} of {of} were left out",
                    counted(*count, "more failed container", "more failed containers")
                ),
                Missing::Unread { why, .. } => format!(
                    "The log of a failed container of {of} could not be read{}",
                    why.map_or(String::new(), |why| format!(" ({why})"))
                ),
            };
            missing.push(format!(
                "{what}, noticed at {}. That may include lines of this range.",
                time(lost.at_ms),
            ));
        }
        if losses.more {
            missing.push(format!(
                "These are at least the losses there were: only those nearest to this range are \
                 looked at, and at most {MAX_NAMED} of each kind are named."
            ));
        }
    }

    /// How many rows of a track there are. As on a timeline, "no events" is said only when every
    /// moment of the range was read.
    fn kept(&self, count: u64, whole: bool, one: &str, many: &str) -> String {
        let whole = whole && self.ran == Some((self.range.from_ms, self.range.to_ms));
        match (count, whole) {
            (0, true) => format!("no {many}"),
            (0, false) => format!("no {many} recorded, though there may have been some"),
            (_, true) => counted(count, one, many),
            (_, false) => format!("{}, maybe not all there were", counted(count, one, many)),
        }
    }

    /// What the store counts for the whole recording.
    fn uncaptured(&self, missing: &mut Vec<String>) {
        let lost = self.summary.uncaptured;
        if lost.dropped_rows > 0 {
            missing.push(format!(
                "{} of logs, events or usage could not be stored over the whole recording. When \
                 is not known for all of them, so some may be of this range.",
                counted(lost.dropped_rows, "row", "rows"),
            ));
        }
        if let Some(full) = self.full_since() {
            missing.push(format!(
                "The recording reached its size limit at {} and stored nothing after.",
                time(full)
            ));
        }
        if lost.pods_left_out > 0 {
            missing.push(format!(
                "Up to {} at once left out at the recording's pod limit.",
                counted(lost.pods_left_out, "pod was", "pods were"),
            ));
        }
        // A range the recording did not run in was not read either: `whole` is false then.
        let (from, to) = self.ran.unwrap_or((self.range.from_ms, self.range.to_ms));
        for (what, whole, reads) in [
            ("events", self.whole.events, lost.events),
            ("CPU and memory", self.whole.usage, lost.usage),
        ] {
            if whole {
                continue;
            }
            missing.push(format!(
                "The {what} are not known to have been read and kept over all of {} to {}. Where \
                 none are here, some can still have been missed.",
                time(from),
                time(to),
            ));
            missing.extend(reads.and_then(|reads| self.unread(what, reads)));
        }
    }

    /// What checks that could not read a track cost the range. Checks that failed only before it
    /// cost it nothing: one within it read the track again.
    fn unread(&self, what: &str, reads: TrackReads) -> Option<String> {
        let (why, at_ms) = reads
            .last_missed
            .filter(|(_, at)| *at >= self.range.from_ms || reads.missing_since_ms.is_some())?;
        let why = match why {
            Missed::Denied => "access denied",
            Missed::Failed => "the read failed",
            Missed::NotInstalled => "the cluster has no metrics-server",
            Missed::TooMany => "the list was too long to read whole",
            Missed::PodsDenied => "access to its pods denied",
            Missed::PodsFailed => "its pods could not be read",
            Missed::WorkloadDenied => "access to the workload denied",
            Missed::WorkloadFailed => "the workload could not be read",
        };
        let since = reads.missing_since_ms.map_or(String::new(), |since| {
            format!(" No check has read them since {}.", time(since))
        });
        Some(format!(
            "The {what} of the recording could not be read in {} of {}, last at {}: {why}.{since}",
            reads.missed,
            counted(reads.missed.saturating_add(reads.read), "check", "checks"),
            time(at_ms),
        ))
    }
}

/// What no export can tell.
const UNKNOWN: [&str; 2] = [
    "Rows lost while the recordings file could not be written, until Flint has saved their count.",
    "The oldest pauses, when a recording paused very often.",
];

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

fn readme_text(coverage: &Coverage, exported: &Exported) -> String {
    let summary = &coverage.summary;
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
         In the CSV files, a ' is added before text that a spreadsheet could run as a formula.\n\
         \n\
         Known to be missing\n",
        target(&summary.target),
        cluster(&summary.context),
        label(&summary.namespace),
        time(coverage.range.from_ms),
        time(coverage.range.to_ms),
        time(coverage.exported_ms),
        match coverage.first_line {
            Some(first) => format!(
                "{}, the first at {}",
                counted(exported.lines, "log line", "log lines"),
                time(first)
            ),
            None => "no log lines recorded".to_owned(),
        },
        coverage.kept(
            exported.events,
            coverage.whole.events,
            "Kubernetes event",
            "Kubernetes events"
        ),
        coverage.kept(
            exported.samples,
            coverage.whole.usage,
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
    text.push_str("\nNot known to this export\n");
    for sentence in UNKNOWN {
        let _ = writeln!(text, "- {sentence}");
    }
    text
}

/// What was recorded and where, on one line.
fn subject(summary: &RecordingSummary) -> String {
    format!(
        "{} in {} on {}",
        target(&summary.target),
        label(&summary.namespace),
        cluster(&summary.context)
    )
}

fn target(target: &RecordingTarget) -> String {
    match target {
        RecordingTarget::Workload { kind, name } => format!("{} {}", label(kind), label(name)),
        RecordingTarget::Pod { name } => format!("Pod {}", label(name)),
        RecordingTarget::Selector { selector } => format!("Pods matching {}", label(selector)),
    }
}

/// A context's name, hidden as a whole when it can hold the server's address: by the rule of the
/// incident handover, and when anything in it reads as an address. A name hidden for nothing
/// costs less than one shown by mistake.
fn cluster(context: &str) -> String {
    let shown = shared_context(context);
    if shown != context || holds_address(shown) {
        return "[redacted] (its name can be the server's address)".to_owned();
    }
    label(shown)
}

/// Whether anywhere in `name` there is a dot between two letters or digits, a port, or an IPv6
/// address.
fn holds_address(name: &str) -> bool {
    let bytes = name.as_bytes();
    let dotted = bytes.windows(3).any(|around| {
        around[1] == b'.' && around[0].is_ascii_alphanumeric() && around[2].is_ascii_alphanumeric()
    });
    // A longer number after a colon is an account's, not a port.
    let port = name.split(':').skip(1).any(|after| {
        let digits = after.bytes().take_while(u8::is_ascii_digit).count();
        let ends = after.as_bytes().get(digits);
        (1..=5).contains(&digits) && ends.is_none_or(|next| !next.is_ascii_alphanumeric())
    });
    let ipv6 = name.contains("::")
        || name
            .split(|c: char| !(c.is_ascii_hexdigit() || c == ':'))
            .any(|part| part.parse::<Ipv6Addr>().is_ok());
    dotted || port || ipv6
}

/// A name on one line, redacted as log text is.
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
/// chose, so a quote goes before whatever a spreadsheet would run as a formula: at the start, and
/// after each character that some spreadsheets split fields or rows at, whatever is quoted.
fn csv(text: &str) -> String {
    const FORMULA: [char; 8] = [
        '=', '+', '-', '@', '\u{ff1d}', '\u{ff0b}', '\u{ff0d}', '\u{ff20}',
    ];
    let mut field = String::with_capacity(text.len() + 2);
    let mut starts = true;
    for c in text.chars() {
        if starts && FORMULA.contains(&c) {
            field.push('\'');
        }
        starts = matches!(c, ';' | '\t' | '\n' | '\r' | '|')
            || (starts && (c.is_whitespace() || c == '"'));
        field.push(c);
    }
    if field.contains([',', '"', '\n', '\r', ';', '\t']) {
        format!("\"{}\"", field.replace('"', "\"\""))
    } else {
        field
    }
}

#[cfg(test)]
#[path = "export_tests.rs"]
mod tests;
