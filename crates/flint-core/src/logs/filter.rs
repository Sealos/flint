//! [`LogFilter`]: the lines a log tab shows when it is filtered, kept up to date snapshot by
//! snapshot, as [`super::LogSearch`] keeps its matches (#264).
//!
//! A line passes when it matches the search (with "Matching lines only") and, with "Errors and
//! warnings", its severity is a warning or an error ([`super::Severity`], the classifier that
//! colours lines). Each passing line brings up to `context` lines before and after it, as
//! `grep -C` does, in the order the lines are shown ([`LogLines::order`]): in a merged workload
//! view, the neighbours in the timeline. Like the search, the filter scans only lines it has not
//! seen and forgets evicted ones, so following a chatty pod costs time for the new lines only;
//! the first scan of a full buffer runs off the UI thread ([`crate::CoreHandle::filter_logs`]).
//!
//! A new line can land in the middle of the order (a late line of a merged timeline, any line of
//! a grouped view), so the rows are found again from the first position a new line can change,
//! and the steps that turn the old rows into the new ([`RowEdit`]) are kept for a front end that
//! shows them as a list ([`LogFilter::take_edits`]).

use std::collections::VecDeque;

use super::buffer::LogLines;
use super::line::{LineId, LogLine, Severity};
use super::order::{LineKey, LogOrder, RowEdit, diff_rows, merge_keys};
use super::pattern::ScanCancel;
use super::search::{SearchMatcher, SearchQuery};

/// Most lines of context a filter keeps around each passing line.
pub const MAX_CONTEXT: usize = 100;

/// What a filtered tab shows.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct FilterSpec {
    /// Only lines matching this query (`None`: any line). An empty query matches nothing, so a
    /// front end passes `None` while the search is empty.
    pub query: Option<SearchQuery>,
    /// Only warnings and errors.
    pub errors_only: bool,
    /// Lines shown before and after each line that passes, up to [`MAX_CONTEXT`].
    pub context: usize,
}

impl FilterSpec {
    /// Whether this filters anything: a tab with neither toggle shows every line.
    pub fn is_active(&self) -> bool {
        self.query.is_some() || self.errors_only
    }
}

/// The lines of one session that a [`FilterSpec`] shows, kept up to date snapshot by snapshot.
#[derive(Debug, Clone, Default)]
pub struct LogFilter {
    spec: FilterSpec,
    matcher: Option<SearchMatcher>,
    /// The lines that pass, in the order shown.
    passed: VecDeque<LineKey>,
    /// The lines shown: passing lines and their context, in the order shown.
    rows: VecDeque<LineKey>,
    /// The order `passed` and `rows` are in.
    order: LogOrder,
    /// Lines below this id have been scanned.
    scanned_to: LineId,
    /// Lines below this id were dropped from the rows.
    evicted_to: LineId,
    /// A passing line was evicted: the context it brought is found again.
    stale: bool,
    /// The steps the rows took since a front end last took them.
    edits: Vec<RowEdit>,
    /// Counts the changes to `rows`.
    revision: u64,
    /// Ends the next scan early; each scan replaces it (see [`ScanCancel`]).
    cancel: ScanCancel,
}

impl LogFilter {
    pub fn new(mut spec: FilterSpec) -> Self {
        spec.context = spec.context.min(MAX_CONTEXT);
        LogFilter {
            matcher: spec.query.as_ref().map(SearchQuery::matcher),
            spec,
            ..LogFilter::default()
        }
    }

    pub fn spec(&self) -> &FilterSpec {
        &self.spec
    }

    /// Stops the next scan of this filter or of a clone made from it now: the scan ends at the
    /// next line, [`LogFilter::pending`] counts the lines it left, and a later
    /// [`LogFilter::update`] scans them. See [`ScanCancel`].
    pub fn cancel_handle(&self) -> ScanCancel {
        self.cancel.clone()
    }

    /// Whether `line` passes, context aside.
    fn passes(&self, line: &LogLine) -> bool {
        let severe =
            !self.spec.errors_only || matches!(line.severity, Severity::Warning | Severity::Error);
        severe && self.matcher.as_ref().is_none_or(|m| m.matches_line(line))
    }

    /// Catches up with `lines`: drops rows that were evicted and scans lines not seen yet.
    /// Pass snapshots of one session only, in order. Snapshots shown in another order than the
    /// last one start the filter over.
    pub fn update(&mut self, lines: &LogLines) {
        if lines.order() != self.order {
            self.restart(lines.order());
        }
        let first = lines.first_id();
        self.evict(first);
        let from = self.scanned_to.max(first);
        let mut reached = lines.end_id();
        let cancel = std::mem::take(&mut self.cancel);
        let mut passing = Vec::new();
        let mut lowest: Option<LineKey> = None;
        for (id, line) in lines.range(from, lines.end_id()) {
            if cancel.claim() {
                reached = id;
                break;
            }
            let key = lines.key_of(id, line);
            lowest = Some(lowest.map_or(key, |low| low.min(key)));
            if self.passes(line) {
                passing.push(key);
            }
        }
        self.scanned_to = self.scanned_to.max(reached);
        let from_pos = match (self.stale, lowest) {
            (true, _) => 0,
            (false, Some(low)) => lines.position(low).saturating_sub(self.spec.context),
            (false, None) => return,
        };
        merge_keys(&mut self.passed, &mut passing);
        self.stale = false;
        self.rebuild(lines, from_pos);
    }

    /// Starts over, with nothing scanned, for lines in `order`.
    fn restart(&mut self, order: LogOrder) {
        if !self.rows.is_empty() {
            self.edits.push(RowEdit::Remove {
                at: 0,
                count: self.rows.len(),
            });
        }
        self.revision += 1;
        self.passed.clear();
        self.rows.clear();
        self.scanned_to = 0;
        self.evicted_to = 0;
        self.stale = false;
        self.order = order;
    }

    /// Finds the rows from position `from_pos` on again, and keeps the steps from the old rows
    /// to the new. A row before it depends on lines before it only.
    fn rebuild(&mut self, lines: &LogLines, from_pos: usize) {
        let context = self.spec.context;
        let len = lines.len();
        let from_pos = from_pos.min(len);
        let key_at = |pos: usize| lines.keys(pos, pos + 1).next();
        let cut_key = key_at(from_pos);
        let cut = cut_key.map_or(self.rows.len(), |key| {
            self.rows.partition_point(|row| *row < key)
        });
        let old: Vec<LineKey> = self.rows.range(cut..).copied().collect();
        let mut new: Vec<LineKey> = Vec::new();
        if context == 0 {
            let start = cut_key.map_or(self.passed.len(), |key| {
                self.passed.partition_point(|pass| *pass < key)
            });
            new.extend(self.passed.range(start..).copied());
        } else {
            // Passing lines up to `context` before the cut bring rows after it.
            let first_pass = key_at(from_pos.saturating_sub(context))
                .map_or(self.passed.len(), |key| {
                    self.passed.partition_point(|pass| *pass < key)
                });
            // The windows around the passing lines, joined where they touch.
            let mut window: Option<(usize, usize)> = None;
            let mut next = from_pos;
            for pass in self.passed.range(first_pass..) {
                let at = lines.position(*pass);
                let lo = at.saturating_sub(context).max(next);
                let hi = (at + context + 1).min(len);
                if lo >= hi {
                    continue;
                }
                match &mut window {
                    Some((_, end)) if lo <= *end => *end = hi,
                    _ => {
                        if let Some((from, to)) = window.replace((lo, hi)) {
                            new.extend(lines.keys(from, to));
                        }
                    }
                }
                next = hi;
            }
            if let Some((from, to)) = window {
                new.extend(lines.keys(from, to));
            }
        }
        let steps = diff_rows(&old, &new, cut);
        if !steps.is_empty() {
            self.revision += 1;
        }
        self.edits.extend(steps);
        self.rows.truncate(cut);
        self.rows.extend(new);
    }

    /// Drops the rows before `first` (evicted from the buffer) without scanning anything, and
    /// says how many went: a view keeps its list to the lines present between scans.
    pub fn evict(&mut self, first: LineId) -> usize {
        if first <= self.evicted_to {
            return 0;
        }
        self.evicted_to = first;
        let passes = self.passed.len();
        let before = self.rows.len();
        if self.order == LogOrder::Arrival {
            let drop = self.passed.partition_point(|key| key.id() < first);
            self.passed.drain(..drop);
            let drop = self.rows.partition_point(|key| key.id() < first);
            if drop > 0 {
                self.rows.drain(..drop);
                self.edits.push(RowEdit::Remove { at: 0, count: drop });
            }
        } else {
            self.passed.retain(|key| key.id() >= first);
            let mut kept = VecDeque::with_capacity(before);
            let mut run = 0;
            for key in self.rows.drain(..) {
                if key.id() < first {
                    run += 1;
                    continue;
                }
                if run > 0 {
                    self.edits.push(RowEdit::Remove {
                        at: kept.len(),
                        count: run,
                    });
                    run = 0;
                }
                kept.push_back(key);
            }
            if run > 0 {
                self.edits.push(RowEdit::Remove {
                    at: kept.len(),
                    count: run,
                });
            }
            self.rows = kept;
        }
        if self.rows.len() != before {
            self.revision += 1;
        }
        // The context a passing line brought goes with it.
        self.stale |= self.spec.context > 0 && self.passed.len() < passes;
        // In a display order the oldest line is not the first row: an evicted context row can
        // leave a neighbour that was shown for it, or hidden because of it, so the windows are
        // found again.
        self.stale |=
            self.spec.context > 0 && self.order != LogOrder::Arrival && self.rows.len() < before;
        before - self.rows.len()
    }

    /// The steps the rows took since the last call, in order: each one's position is in the
    /// rows as the steps before it left them. A front end that shows the rows as a list applies
    /// them to it, so the rows it measured and the place it is scrolled to stay with their lines.
    pub fn take_edits(&mut self) -> Vec<RowEdit> {
        std::mem::take(&mut self.edits)
    }

    /// How many lines of `lines` the next [`LogFilter::update`] would scan: all of them when
    /// they are shown in another order than the filter was made for.
    pub fn pending(&self, lines: &LogLines) -> u64 {
        let scanned = if lines.order() == self.order {
            self.scanned_to
        } else {
            0
        };
        lines.end_id().saturating_sub(scanned.max(lines.first_id()))
    }

    /// Changes whenever the rows do: a front end that keeps something found from them can tell it
    /// is out of date.
    pub fn revision(&self) -> u64 {
        self.revision
    }

    /// The lines shown, first shown first.
    pub fn rows(&self) -> &VecDeque<LineKey> {
        &self.rows
    }

    /// Where line `id` is among the rows, if it is shown.
    pub fn index_of(&self, lines: &LogLines, id: LineId) -> Option<usize> {
        let key = lines.key(id)?;
        self.rows.binary_search(&key).ok()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::logs::buffer::LogBuffer;

    fn buffer(lines: &[&str], limit: usize) -> LogBuffer {
        let mut buffer = LogBuffer::new(limit);
        for text in lines {
            buffer.push(LogLine::parse(text, false));
        }
        buffer
    }

    fn rows(filter: &LogFilter) -> Vec<LineId> {
        filter.rows().iter().map(|key| key.id()).collect()
    }

    fn matching(text: &str, context: usize) -> FilterSpec {
        FilterSpec {
            query: Some(SearchQuery::new(text)),
            errors_only: false,
            context,
        }
    }

    #[test]
    fn evicting_a_context_row_in_a_display_order_finds_the_windows_again() {
        // Merged: ids 0..4 arrive, id 0 sorts in the middle of the order. One line of context.
        let mut buffer = LogBuffer::new(100);
        for (n, text) in ["1", "2", "3 hit", "4"].iter().enumerate() {
            let mut line = LogLine::parse(
                &format!("2026-01-01T00:00:{:02}Z {text}", [2, 1, 3, 4][n]),
                false,
            );
            line.source = Some(std::sync::Arc::new(crate::logs::LineSource::new("p", "c")));
            buffer.push(line);
        }
        let mut filter = LogFilter::new(matching("hit", 1));
        filter.update(&buffer.view().ordered(LogOrder::Merged));
        // Merged order is ids 1, 0, 2, 3; the hit (id 2) shows ids 0, 2, 3.
        assert_eq!(rows(&filter), [0, 2, 3]);
        // Evict id 0, a context row that is not the oldest row: the window is the same lines
        // a fresh filter finds.
        let mut trimmed = buffer.view().ordered(LogOrder::Merged).trimmed(1);
        filter.update(&trimmed);
        let mut fresh = LogFilter::new(matching("hit", 1));
        fresh.update(&trimmed);
        assert_eq!(rows(&filter), rows(&fresh));
        assert_eq!(rows(&filter), [1, 2, 3]);
        trimmed = trimmed.trimmed(2);
        filter.update(&trimmed);
        let mut fresh = LogFilter::new(matching("hit", 1));
        fresh.update(&trimmed);
        assert_eq!(rows(&filter), rows(&fresh));
    }

    // covers UP-48
    #[test]
    fn matching_lines_only_with_context_around_each() {
        let mut lines = buffer(
            &[
                "a", "b", "GET /x", "c", "d", "e", "GET /y", "GET /z", "f", "g", "h",
            ],
            100,
        );
        let mut filter = LogFilter::new(matching("get", 0));
        filter.update(&lines.view());
        assert_eq!(rows(&filter), [2, 6, 7]);

        // One line of context: neighbours once, overlapping context merged.
        let mut filter = LogFilter::new(matching("get", 1));
        filter.update(&lines.view());
        assert_eq!(rows(&filter), [1, 2, 3, 5, 6, 7, 8]);
        assert_eq!(filter.index_of(&lines.view(), 5), Some(3));
        assert_eq!(filter.index_of(&lines.view(), 4), None);

        // Following: new lines are scanned, the after-context carries over, and lines before a
        // new match come in.
        lines.push(LogLine::parse("i", false));
        lines.push(LogLine::parse("GET /w", false));
        filter.update(&lines.view());
        assert_eq!(rows(&filter), [1, 2, 3, 5, 6, 7, 8, 11, 12]);
        lines.push(LogLine::parse("after", false));
        lines.push(LogLine::parse("not shown", false));
        filter.update(&lines.view());
        assert_eq!(*filter.rows().back().unwrap(), 13);
        assert_eq!(filter.pending(&lines.view()), 0);
    }

    // covers UP-48: rows of evicted lines go without a scan, the rest stay.
    #[test]
    fn evicting_drops_only_the_rows_before_the_first_line() {
        let lines = buffer(&["GET /a", "b", "GET /c", "d", "GET /e"], 100);
        let mut filter = LogFilter::new(matching("get", 0));
        filter.update(&lines.view());
        assert_eq!(filter.evict(3), 2);
        assert_eq!(rows(&filter), [4]);
        assert_eq!(filter.evict(3), 0);
        assert_eq!(filter.pending(&lines.view()), 0, "nothing to scan again");
    }

    // covers UP-48
    #[test]
    fn errors_only_reuses_the_severity_classifier_and_combines_with_a_search() {
        let lines = buffer(
            &[
                "INFO starting",
                "WARN slow request /a",
                "ERROR failed /b",
                "DEBUG noise",
                "level=error msg=\"db down\" path=/a",
                "fine",
            ],
            100,
        );
        let mut errors = LogFilter::new(FilterSpec {
            errors_only: true,
            ..FilterSpec::default()
        });
        errors.update(&lines.view());
        assert_eq!(rows(&errors), [1, 2, 4]);

        let mut both = LogFilter::new(FilterSpec {
            query: Some(SearchQuery::new("/a")),
            errors_only: true,
            context: 0,
        });
        both.update(&lines.view());
        assert_eq!(rows(&both), [1, 4]);
        assert!(!FilterSpec::default().is_active());
        assert!(both.spec().is_active());
    }

    // covers UP-48
    #[test]
    fn evicted_rows_go_and_context_never_reaches_before_the_buffer() {
        let mut lines = buffer(&["x", "x", "hit", "x", "x"], 4);
        let mut filter = LogFilter::new(matching("hit", 3));
        filter.update(&lines.view());
        // The buffer starts at line 1: the context stops there.
        assert_eq!(rows(&filter), [1, 2, 3, 4]);
        for _ in 0..3 {
            lines.push(LogLine::parse("x", false));
        }
        filter.update(&lines.view());
        // Lines 0..4 are evicted, the hit with them: so is the context it brought.
        assert_eq!(rows(&filter), Vec::<LineId>::new());
        // A gap: lines evicted unscanned end the after-context of the hit before them.
        let mut gap = buffer(&["x", "hit"], 4);
        let mut filter = LogFilter::new(matching("hit", 3));
        filter.update(&gap.view());
        assert_eq!(rows(&filter), [0, 1]);
        for _ in 0..10 {
            gap.push(LogLine::parse("x", false));
        }
        filter.update(&gap.view());
        assert!(filter.rows().is_empty(), "{:?}", filter.rows());
        // Context is capped.
        let wide = LogFilter::new(matching("hit", 10_000));
        assert_eq!(wide.spec().context, MAX_CONTEXT);
    }

    // #309: a regex filters like a plain query, and a cancelled scan leaves the rest pending.
    #[test]
    fn a_regex_filter_keeps_context_and_stops_when_cancelled() {
        let lines = buffer(&["a", "status=500", "b", "status=200", "c"], 100);
        let spec = FilterSpec {
            query: Some(SearchQuery {
                regex: true,
                ..SearchQuery::new(r"status=5\d\d")
            }),
            errors_only: false,
            context: 1,
        };
        let mut filter = LogFilter::new(spec.clone());
        filter.update(&lines.view());
        assert_eq!(rows(&filter), [0, 1, 2]);

        let mut cancelled = LogFilter::new(spec);
        cancelled.cancel_handle().cancel();
        cancelled.update(&lines.view());
        assert!(cancelled.rows().is_empty());
        assert_eq!(cancelled.pending(&lines.view()), 5);
        cancelled.update(&lines.view());
        assert_eq!(rows(&cancelled), [0, 1, 2]);
        assert_eq!(cancelled.pending(&lines.view()), 0);
    }

    // #309: wherever a cancel lands, the rows and their context are those of an unbroken scan.
    #[test]
    fn a_filter_cancelled_while_running_resumes_with_the_same_rows() {
        let texts: Vec<&str> = (0..20_000)
            .map(|n| if n % 7 == 0 { "hit" } else { "no" })
            .collect();
        let lines = buffer(&texts, 20_000).view();
        let mut whole = LogFilter::new(matching("hit", 2));
        whole.update(&lines);
        for _ in 0..8 {
            let mut filter = LogFilter::new(matching("hit", 2));
            let cancel = filter.cancel_handle();
            let scan = std::thread::spawn({
                let lines = lines.clone();
                move || {
                    filter.update(&lines);
                    filter
                }
            });
            cancel.cancel();
            let mut filter = scan.join().unwrap();
            filter.update(&lines);
            assert_eq!(filter.pending(&lines), 0);
            assert_eq!(filter.rows(), whole.rows());
        }
    }

    // #309: lines evicted while a scan was stopped end the context, as any other gap does.
    #[test]
    fn a_cancelled_filter_resumes_across_eviction() {
        let mut lines = buffer(&["hit", "x"], 4);
        let mut filter = LogFilter::new(matching("hit", 1));
        filter.cancel_handle().cancel();
        filter.update(&lines.view());
        assert_eq!(filter.pending(&lines.view()), 2);
        for text in ["x", "x", "x", "x", "hit", "x"] {
            lines.push(LogLine::parse(text, false));
        }
        filter.update(&lines.view());
        assert_eq!(rows(&filter), [5, 6, 7]);
        assert_eq!(filter.pending(&lines.view()), 0);
    }
}
