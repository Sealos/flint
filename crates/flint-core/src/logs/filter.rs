//! [`LogFilter`]: the lines a log tab shows when it is filtered, kept up to date snapshot by
//! snapshot, as [`super::LogSearch`] keeps its matches (#264).
//!
//! A line passes when it matches the search (with "Matching lines only"), its severity is
//! among the levels shown ([`LevelChoice`]; [`super::Severity`], the classifier that colours
//! lines) and it does not match the text to exclude. An excluded line is never shown, not even as
//! another line's context. The filter counts the lines it left out that state no level at all, so a view can say
//! so. Each passing line brings up to `context` lines before and after it, as
//! `grep -C` does, in the order the lines are shown ([`LogLines::order`]): in a merged workload
//! view, the neighbours in the timeline. Like the search, the filter scans only lines it has not
//! seen and forgets evicted ones, so following a chatty pod costs time for the new lines only;
//! the first scan of a full buffer runs off the UI thread ([`crate::CoreHandle::filter_logs`]).
//!
//! A new line can land in the middle of the order (a late line of a merged timeline, any line of
//! a grouped view), and an evicted line can leave a gap there, so the rows are found again only
//! around the positions a new or evicted line can change (`context` rows either side), and the
//! steps that turn the old rows into the new ([`RowEdit`]) are kept for a front end that shows
//! them as a list ([`LogFilter::take_edits`]). Keeping up with a full buffer costs the rows near
//! the lines that came and went, not every row (#996).

use std::collections::VecDeque;

use super::buffer::LogLines;
use super::line::{LineId, LogLine, Severity};
use super::order::{LineKey, LogOrder, RowEdit, diff_rows, merge_keys};
use super::pattern::ScanCancel;
use super::search::{SearchMatcher, SearchQuery};

/// Most lines of context a filter keeps around each passing line.
pub const MAX_CONTEXT: usize = 100;

/// Which severities a log tab shows.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum LevelChoice {
    #[default]
    All,
    /// Warnings and errors.
    WarnUp,
    Errors,
}

impl LevelChoice {
    pub const EVERY: [LevelChoice; 3] =
        [LevelChoice::All, LevelChoice::WarnUp, LevelChoice::Errors];

    /// The words every surface uses for this choice.
    pub fn label(self) -> &'static str {
        match self {
            LevelChoice::All => "All Levels",
            LevelChoice::WarnUp => "Warn+",
            LevelChoice::Errors => "Errors Only",
        }
    }

    /// The choice after this one, from all levels to errors alone and round again.
    pub fn next(self) -> Self {
        match self {
            LevelChoice::All => LevelChoice::WarnUp,
            LevelChoice::WarnUp => LevelChoice::Errors,
            LevelChoice::Errors => LevelChoice::All,
        }
    }

    fn shows(self, severity: Severity) -> bool {
        match self {
            LevelChoice::All => true,
            LevelChoice::WarnUp => severity != Severity::Normal,
            LevelChoice::Errors => severity == Severity::Error,
        }
    }
}

/// What a filtered tab shows.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct FilterSpec {
    /// Only lines matching this query (`None`: any line). An empty query matches nothing, so a
    /// front end passes `None` while the search is empty.
    pub query: Option<SearchQuery>,
    /// Only lines of these severities.
    pub levels: LevelChoice,
    /// No line matching this query, whatever else it matches. An empty query, or a pattern that
    /// does not compile, matches nothing and so excludes nothing.
    pub exclude: Option<SearchQuery>,
    /// Lines shown before and after each line that passes, up to [`MAX_CONTEXT`]. An excluded
    /// line among them is left out.
    pub context: usize,
}

impl FilterSpec {
    /// Whether this filters anything: a tab with none of these shows every line.
    pub fn is_active(&self) -> bool {
        self.picks_lines() || self.exclude.is_some()
    }

    /// Whether this picks lines out of the others, so that lines around them are context.
    pub fn picks_lines(&self) -> bool {
        self.query.is_some() || self.levels != LevelChoice::All
    }
}

/// The lines of one session that a [`FilterSpec`] shows, kept up to date snapshot by snapshot.
#[derive(Debug, Clone, Default)]
pub struct LogFilter {
    spec: FilterSpec,
    matcher: Option<SearchMatcher>,
    exclude: Option<SearchMatcher>,
    /// The lines that pass, in the order shown.
    passed: VecDeque<LineKey>,
    /// The lines shown: passing lines and their context, in the order shown.
    rows: VecDeque<LineKey>,
    /// The lines the text to exclude leaves out, in the order shown: context skips them.
    excluded: VecDeque<LineKey>,
    /// The lines left out for their severity that state no level, by id (scanned in that
    /// order).
    unleveled: VecDeque<LineId>,
    /// How many of `unleveled` are shown all the same, as context.
    unleveled_shown: usize,
    /// The order `passed` and `rows` are in.
    order: LogOrder,
    /// Lines below this id have been scanned.
    scanned_to: LineId,
    /// Lines below this id were dropped from the rows.
    evicted_to: LineId,
    /// Rows evicted since the last update whose neighbours may change: the windows around where
    /// they stood are found again. Empty without context, and at most [`MAX_GAPS`]: past it,
    /// `whole` is set instead.
    gaps: Vec<LineKey>,
    /// So many rows were evicted since the last update (a bulk trim) that every row is found
    /// again, rather than keeping a gap for each.
    whole: bool,
    /// The steps the rows took since a front end last took them.
    edits: Vec<RowEdit>,
    /// Counts the changes to `rows`.
    revision: u64,
    /// Ends the next scan early; each scan replaces it (see [`ScanCancel`]).
    cancel: ScanCancel,
    /// Rows and passing lines the rebuilds looked at, for tests that bound the work.
    #[cfg(test)]
    touched: usize,
    /// Rows the rebuilds moved or copied, for tests that bound the work.
    #[cfg(test)]
    moved: usize,
}

/// Most gaps an eviction keeps between updates; a bigger trim finds every row again.
const MAX_GAPS: usize = 4096;

/// Most new lines an update finds the rows around one by one; past it, the rows from the first
/// position a new line takes to the end are found again in one pass.
const NEW_WINDOWS: usize = 1024;

impl LogFilter {
    pub fn new(mut spec: FilterSpec) -> Self {
        spec.context = spec.context.min(MAX_CONTEXT);
        LogFilter {
            matcher: spec.query.as_ref().map(SearchQuery::matcher),
            exclude: spec.exclude.as_ref().map(SearchQuery::matcher),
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

    /// Whether `line` matches the search, if the filter has one.
    fn matches(&self, line: &LogLine) -> bool {
        self.matcher.as_ref().is_none_or(|m| m.matches_line(line))
    }

    /// Whether `line` is one to leave out. Flint's own notices never are.
    fn excludes(&self, line: &LogLine) -> bool {
        !line.notice && self.exclude.as_ref().is_some_and(|m| m.matches_line(line))
    }

    /// `keys` without the excluded lines.
    fn without_excluded(
        &self,
        keys: impl Iterator<Item = LineKey>,
    ) -> impl Iterator<Item = LineKey> {
        keys.filter(|key| self.excluded.is_empty() || self.excluded.binary_search(key).is_err())
    }

    /// How many lines the severity filter left out that state no level: they may be of any.
    /// A line shown as context is not left out.
    pub fn hidden_without_level(&self) -> usize {
        self.unleveled.len() - self.unleveled_shown
    }

    /// Whether `key`'s line is one of `unleveled`.
    fn is_unleveled(unleveled: &VecDeque<LineId>, key: &LineKey) -> bool {
        unleveled.binary_search(&key.id()).is_ok()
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
        let mut excluded = Vec::new();
        let mut arrived = Vec::new();
        let mut lowest: Option<LineKey> = None;
        for (id, line) in lines.range(from, lines.end_id()) {
            if cancel.claim() {
                reached = id;
                break;
            }
            let key = lines.key_of(id, line);
            lowest = Some(lowest.map_or(key, |low| low.min(key)));
            if arrived.len() <= NEW_WINDOWS {
                arrived.push(key);
            }
            if self.excludes(line) {
                excluded.push(key);
                continue;
            }
            // Context aside: a line is shown for its severity, or as Flint's own notice.
            let severe = line.notice || self.spec.levels.shows(line.severity);
            if severe {
                if self.matches(line) {
                    passing.push(key);
                }
            } else if !line.leveled && self.matches(line) {
                self.unleveled.push_back(id);
                // Already there as context, if an earlier scan stopped short of it.
                if self.rows.binary_search(&key).is_ok() {
                    self.unleveled_shown += 1;
                }
            }
        }
        self.scanned_to = self.scanned_to.max(reached);
        merge_keys(&mut self.passed, &mut passing);
        merge_keys(&mut self.excluded, &mut excluded);
        let context = self.spec.context;
        // The rows that can change: `context` either side of where an evicted row stood, and of
        // each new line (which brings its window if it passes, and moves its neighbours apart
        // if it does not).
        let mut spans: Vec<(usize, usize)> = if std::mem::take(&mut self.whole) {
            vec![(0, lines.len())]
        } else {
            self.gaps
                .iter()
                .map(|key| {
                    let at = lines.position(*key);
                    (at.saturating_sub(context), at + context)
                })
                .collect()
        };
        // A trim's gaps are many: their room goes with them.
        if self.gaps.capacity() > 256 {
            self.gaps = Vec::new();
        } else {
            self.gaps.clear();
        }
        match lowest {
            Some(low) if arrived.len() > NEW_WINDOWS => {
                spans.push((lines.position(low).saturating_sub(context), lines.len()));
            }
            _ => spans.extend(arrived.iter().map(|key| {
                let at = lines.position(*key);
                (at.saturating_sub(context), at + context + 1)
            })),
        }
        spans.sort_unstable();
        let mut joined: Vec<(usize, usize)> = Vec::new();
        for (lo, hi) in spans {
            match joined.last_mut() {
                Some((_, end)) if lo <= *end => *end = (*end).max(hi),
                _ => joined.push((lo, hi)),
            }
        }
        self.rebuild(lines, &joined);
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
        self.excluded.clear();
        self.unleveled.clear();
        self.unleveled_shown = 0;
        self.scanned_to = 0;
        self.evicted_to = 0;
        self.gaps.clear();
        self.whole = false;
        self.order = order;
    }

    /// Finds the rows at the positions of `spans` (ascending, apart) again, and keeps the steps
    /// from the old rows to the new. The rows outside them are left as they are: a row depends
    /// on the lines `context` positions either side of it only. The rows are changed in one
    /// pass over them when splicing each span in turn would move more.
    fn rebuild(&mut self, lines: &LogLines, spans: &[(usize, usize)]) {
        // Each changed span: where its rows are, and the rows it has now.
        let mut parts: Vec<(usize, usize, Vec<LineKey>)> = Vec::new();
        // How far the rows of a span stand from where they stood, after the spans before it.
        let mut shift: isize = 0;
        for &(lo, hi) in spans {
            let (cut, cut_end, new) = self.span_rows(lines, lo, hi);
            let old: Vec<LineKey> = self.rows.range(cut..cut_end).copied().collect();
            let steps = diff_rows(&old, &new, cut.saturating_add_signed(shift));
            if steps.is_empty() {
                continue;
            }
            self.edits.extend(steps);
            let unleveled = &self.unleveled;
            let count = |keys: &[LineKey]| {
                keys.iter()
                    .filter(|key| Self::is_unleveled(unleveled, key))
                    .count()
            };
            self.unleveled_shown = self.unleveled_shown + count(&new) - count(&old);
            shift += new.len() as isize - (cut_end - cut) as isize;
            parts.push((cut, cut_end, new));
        }
        if parts.is_empty() {
            return;
        }
        self.revision += 1;
        let len = self.rows.len();
        let spliced: usize = parts
            .iter()
            .map(|(cut, end, new)| {
                let side = if end - cut == new.len() {
                    0
                } else {
                    (*cut).min(len - end)
                };
                side + new.len()
            })
            .sum();
        let added: usize = parts.iter().map(|(_, _, new)| new.len()).sum();
        if spliced <= len + added {
            // From the last span back, so the places of the ones before it stay.
            for (cut, end, new) in parts.into_iter().rev() {
                let moved = splice_rows(&mut self.rows, cut..end, new);
                #[cfg(test)]
                {
                    self.moved += moved;
                }
                #[cfg(not(test))]
                let _ = moved;
            }
            return;
        }
        let mut rows = VecDeque::with_capacity(len.saturating_add_signed(shift));
        let mut from = 0;
        for (cut, end, new) in parts {
            rows.extend(self.rows.range(from..cut).copied());
            rows.extend(new);
            from = end;
        }
        rows.extend(self.rows.range(from..).copied());
        #[cfg(test)]
        {
            self.moved += rows.len();
        }
        self.rows = rows;
    }

    /// The rows at positions `lo..hi` as they are now: where the rows there stand among the
    /// rows kept (`cut..cut_end`), and the rows that belong there.
    fn span_rows(
        &mut self,
        lines: &LogLines,
        lo: usize,
        hi: usize,
    ) -> (usize, usize, Vec<LineKey>) {
        let context = self.spec.context;
        let len = lines.len();
        let hi = hi.min(len);
        let lo = lo.min(hi);
        let key_at = |pos: usize| lines.keys(pos, pos + 1).next();
        let row_at = |rows: &VecDeque<LineKey>, key: Option<LineKey>| {
            key.map_or(rows.len(), |key| rows.partition_point(|row| *row < key))
        };
        let (lo_key, hi_key) = (key_at(lo), key_at(hi));
        let cut = row_at(&self.rows, lo_key);
        let cut_end = row_at(&self.rows, hi_key).max(cut);
        let mut new: Vec<LineKey> = Vec::new();
        let first_pass = |passed: &VecDeque<LineKey>, key: Option<LineKey>| {
            key.map_or(passed.len(), |key| {
                passed.partition_point(|pass| *pass < key)
            })
        };
        let mut visited = 0;
        if context == 0 {
            let start = first_pass(&self.passed, lo_key);
            let end = first_pass(&self.passed, hi_key).max(start);
            new.extend(self.passed.range(start..end).copied());
        } else {
            // Passing lines up to `context` either side of the span bring rows inside it.
            let start = first_pass(&self.passed, key_at(lo.saturating_sub(context)));
            // The windows around the passing lines, joined where they touch.
            let mut window: Option<(usize, usize)> = None;
            let mut next = lo;
            for pass in self.passed.range(start..) {
                let at = lines.position(*pass);
                if at >= hi + context {
                    break;
                }
                visited += 1;
                let from = at.saturating_sub(context).max(next);
                let to = (at + context + 1).min(hi);
                if from >= to {
                    continue;
                }
                match &mut window {
                    Some((_, end)) if from <= *end => *end = to,
                    _ => {
                        if let Some((from, to)) = window.replace((from, to)) {
                            new.extend(self.without_excluded(lines.keys(from, to)));
                        }
                    }
                }
                next = to;
            }
            if let Some((from, to)) = window {
                new.extend(self.without_excluded(lines.keys(from, to)));
            }
        }
        #[cfg(test)]
        {
            self.touched += visited + (cut_end - cut) + new.len();
        }
        #[cfg(not(test))]
        let _ = visited;
        (cut, cut_end, new)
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
        let context = self.spec.context > 0;
        // The evicted lines shown as context are no longer counted among them.
        let gone = self.unleveled.partition_point(|id| *id < first);
        if self.unleveled_shown > 0 {
            let shown = self
                .rows
                .iter()
                .filter(|key| key.id() < first && Self::is_unleveled(&self.unleveled, key))
                .count();
            self.unleveled_shown -= shown;
        }
        self.unleveled.drain(..gone);
        if self.order == LogOrder::Arrival {
            let drop = self.passed.partition_point(|key| key.id() < first);
            self.passed.drain(..drop);
            let drop = self.excluded.partition_point(|key| key.id() < first);
            self.excluded.drain(..drop);
            let drop = self.rows.partition_point(|key| key.id() < first);
            // The context an evicted passing line brought goes with it: the rows at the front
            // are found again. An evicted row before a passing line still present changes
            // nothing.
            if context
                && self.passed.len() < passes
                && let Some(key) = drop.checked_sub(1).and_then(|at| self.rows.get(at))
            {
                self.gaps.push(*key);
            }
            if drop > 0 {
                self.rows.drain(..drop);
                self.edits.push(RowEdit::Remove { at: 0, count: drop });
            }
        } else {
            self.passed.retain(|key| key.id() >= first);
            // An excluded line took a place in its neighbours' context without being a row.
            let mut left = Vec::new();
            self.excluded.retain(|key| {
                let stays = key.id() >= first;
                if !stays && context {
                    left.push(*key);
                }
                stays
            });
            let mut kept = VecDeque::with_capacity(before);
            let mut run = 0;
            for key in self.rows.drain(..) {
                if key.id() < first {
                    // In a display order the oldest line is not the first row: an evicted row
                    // can leave a neighbour that was shown for it, or hidden because of it.
                    if context {
                        left.push(key);
                    }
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
            for key in left {
                self.keep_gap(key);
            }
        }
        if self.rows.len() != before {
            self.revision += 1;
        }
        before - self.rows.len()
    }

    /// Has the rows around an evicted line found again at the next update, or every row once there
    /// are too many such lines.
    fn keep_gap(&mut self, key: LineKey) {
        if self.gaps.len() < MAX_GAPS {
            self.gaps.push(key);
        } else {
            self.whole = true;
        }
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

/// Replaces the rows in `range` with `new`, moving the rows on the shorter side of it only.
/// Returns how many rows it wrote.
fn splice_rows(
    rows: &mut VecDeque<LineKey>,
    range: std::ops::Range<usize>,
    new: Vec<LineKey>,
) -> usize {
    let written = new.len();
    if range.len() == new.len() {
        for (row, key) in rows.range_mut(range).zip(new) {
            *row = key;
        }
        return written;
    }
    let at = range.start;
    rows.drain(range);
    if at <= rows.len() - at {
        let before: Vec<LineKey> = rows.drain(..at).collect();
        for key in before.iter().copied().chain(new).rev() {
            rows.push_front(key);
        }
        written + before.len()
    } else {
        let after: Vec<LineKey> = rows.drain(at..).collect();
        rows.extend(new);
        rows.extend(after.iter().copied());
        written + after.len()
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
            context,
            ..FilterSpec::default()
        }
    }

    fn excluding(text: &str) -> Option<SearchQuery> {
        Some(SearchQuery::new(text))
    }

    // covers UP-48: an excluded line is hidden as it arrives, combines with a search and the
    // levels, and never comes back as context.
    #[test]
    fn excluded_lines_are_hidden_with_every_other_filter() {
        let mut lines = buffer(
            &[
                "GET /healthz 200",
                "GET /a 200",
                "ERROR GET /healthz 500",
                "ERROR GET /b 500",
                "GET /healthz 200",
                "plain",
            ],
            100,
        );
        let alone = FilterSpec {
            exclude: excluding("/HEALTHZ"),
            ..FilterSpec::default()
        };
        assert!(alone.is_active() && !alone.picks_lines());
        let mut filter = LogFilter::new(alone.clone());
        filter.update(&lines.view());
        assert_eq!(rows(&filter), [1, 3, 5]);

        let mut with_search = LogFilter::new(FilterSpec {
            exclude: excluding("/healthz"),
            ..matching("get", 1)
        });
        with_search.update(&lines.view());
        assert_eq!(
            rows(&with_search),
            [1, 3],
            "context skips line 2 and line 4"
        );

        let mut errors = LogFilter::new(FilterSpec {
            levels: LevelChoice::Errors,
            ..alone
        });
        errors.update(&lines.view());
        assert_eq!(rows(&errors), [3]);
        assert_eq!(
            errors.hidden_without_level(),
            2,
            "excluded lines are not counted as left out for their level"
        );

        lines.push(LogLine::parse("GET /healthz 200", false));
        lines.push(LogLine::parse("GET /c 200", false));
        filter.update(&lines.view());
        with_search.update(&lines.view());
        assert_eq!(rows(&filter), [1, 3, 5, 7]);
        assert_eq!(rows(&with_search), [1, 3, 7]);
    }

    // covers UP-48: a pattern that cannot be used hides nothing, and neither does an empty one.
    #[test]
    fn an_unusable_exclude_pattern_hides_nothing() {
        let lines = buffer(&["(a", "b"], 100);
        for text in ["(a", ""] {
            let mut filter = LogFilter::new(FilterSpec {
                exclude: Some(SearchQuery {
                    regex: true,
                    ..SearchQuery::new(text)
                }),
                ..FilterSpec::default()
            });
            filter.update(&lines.view());
            assert_eq!(rows(&filter), [0, 1], "{text:?}");
        }
    }

    // covers UP-48: a full buffer keeps its excluded lines hidden while the oldest lines go.
    #[test]
    fn excluding_from_a_full_buffer_follows_evictions() {
        const LIMIT: usize = 20_000;
        let mut lines = LogBuffer::new(LIMIT);
        let push = |lines: &mut LogBuffer, range: std::ops::Range<usize>| {
            for n in range {
                let text = match n % 4 {
                    0 => format!("request {n}"),
                    _ => format!("GET /healthz {n}"),
                };
                lines.push(LogLine::parse(&text, false));
            }
        };
        let spec = FilterSpec {
            exclude: excluding("healthz"),
            ..matching("request", 2)
        };
        push(&mut lines, 0..LIMIT);
        let mut filter = LogFilter::new(spec.clone());
        filter.update(&lines.view());
        assert_eq!(filter.rows().len(), LIMIT / 4);
        push(&mut lines, LIMIT..LIMIT + 5_002);
        filter.update(&lines.view());
        assert!(rows(&filter).iter().all(|id| id % 4 == 0 && *id >= 5_002));
        assert_eq!(filter.excluded.len() + filter.rows().len(), LIMIT);
        assert_eq!(rows(&filter), fresh_rows(&spec, &lines.view()));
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
            levels: LevelChoice::WarnUp,
            ..FilterSpec::default()
        });
        errors.update(&lines.view());
        assert_eq!(rows(&errors), [1, 2, 4]);

        let mut both = LogFilter::new(FilterSpec {
            query: Some(SearchQuery::new("/a")),
            levels: LevelChoice::WarnUp,
            ..FilterSpec::default()
        });
        both.update(&lines.view());
        assert_eq!(rows(&both), [1, 4]);
        assert!(!FilterSpec::default().is_active());
        assert!(both.spec().is_active());
    }

    // covers UP-48
    #[test]
    fn errors_alone_leave_warnings_out_and_count_the_lines_with_no_level() {
        let mut lines = buffer(
            &[
                "WARN slow",
                "ERROR failed",
                "plain output",
                r#"{"level":"info","msg":"ok"}"#,
                "INFO started",
                "more output /a",
            ],
            7,
        );
        let errors = FilterSpec {
            levels: LevelChoice::Errors,
            ..FilterSpec::default()
        };
        let mut filter = LogFilter::new(errors.clone());
        filter.update(&lines.view());
        assert_eq!(rows(&filter), [1]);
        assert_eq!(filter.hidden_without_level(), 2);
        // Warnings and errors leave out the same unleveled lines.
        let mut warn = LogFilter::new(FilterSpec {
            levels: LevelChoice::WarnUp,
            ..FilterSpec::default()
        });
        warn.update(&lines.view());
        assert_eq!(rows(&warn), [0, 1]);
        assert_eq!(warn.hidden_without_level(), 2);
        // With a search, only the lines it matches are counted.
        let mut searched = LogFilter::new(FilterSpec {
            query: Some(SearchQuery::new("/a")),
            ..errors
        });
        searched.update(&lines.view());
        assert_eq!(searched.hidden_without_level(), 1);
        // Evicted lines are no longer counted.
        for text in ["x", "ERROR again", "ERROR more", "ERROR last"] {
            lines.push(LogLine::parse(text, false));
        }
        filter.update(&lines.view());
        assert_eq!(filter.hidden_without_level(), 2);
        let mut all = LogFilter::new(matching("output", 0));
        all.update(&lines.view());
        assert_eq!(all.hidden_without_level(), 0);
    }

    // covers UP-48
    #[test]
    fn a_line_shown_as_context_is_not_counted_as_left_out() {
        let trace = [
            "plain one",
            "plain two",
            "ERROR failed",
            "  at frame one",
            "  at frame two",
            "plain three",
        ];
        let mut lines = buffer(&trace, 8);
        let spec = FilterSpec {
            levels: LevelChoice::Errors,
            context: 1,
            ..FilterSpec::default()
        };
        let mut filter = LogFilter::new(spec.clone());
        filter.update(&lines.view());
        assert_eq!(rows(&filter), [1, 2, 3]);
        assert_eq!(filter.hidden_without_level(), 3);
        // As lines come and go, the count stays what a fresh filter finds.
        for text in [
            "plain",
            "ERROR again",
            "plain",
            "plain",
            "ERROR last",
            "plain",
        ] {
            lines.push(LogLine::parse(text, false));
            filter.update(&lines.view());
            let mut fresh = LogFilter::new(spec.clone());
            fresh.update(&lines.view());
            assert_eq!(rows(&filter), rows(&fresh), "{text}");
            assert_eq!(
                filter.hidden_without_level(),
                fresh.hidden_without_level(),
                "{text}"
            );
        }
    }

    // covers UP-48: Flint's own notice about the stream is no line a severity filter may drop.
    #[test]
    fn a_stream_notice_stays_under_errors_only() {
        let mut lines = buffer(&["ok"], 10);
        let mut notice = LogLine::parse("lines may repeat", false);
        notice.severity = Severity::Warning;
        notice.leveled = true;
        notice.notice = true;
        lines.push(notice);
        let mut filter = LogFilter::new(FilterSpec {
            levels: LevelChoice::Errors,
            ..FilterSpec::default()
        });
        filter.update(&lines.view());
        assert_eq!(rows(&filter), [1]);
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
            context: 1,
            ..FilterSpec::default()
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

    fn sourced(pod: &str, secs: u64, text: &str) -> LogLine {
        let mut line = LogLine::parse(
            &format!(
                "2026-01-01T{:02}:{:02}:{:02}Z {text}",
                secs / 3600,
                secs / 60 % 60,
                secs % 60
            ),
            false,
        );
        line.source = Some(std::sync::Arc::new(crate::logs::LineSource::new(pod, "c")));
        line
    }

    fn fresh_rows(spec: &FilterSpec, lines: &LogLines) -> Vec<LineId> {
        let mut fresh = LogFilter::new(spec.clone());
        fresh.update(lines);
        rows(&fresh)
    }

    // #996: on a full buffer with context, a line in and a passing line out find the rows near
    // them again, not every row: the work does not grow with the buffer.
    #[test]
    fn keeping_up_with_a_full_buffer_touches_only_the_rows_near_the_change() {
        for order in [LogOrder::Arrival, LogOrder::Merged, LogOrder::Grouped] {
            let limit = 20_000;
            let mut buffer = LogBuffer::new(limit);
            // Two pods interleaved by time; every tenth line of each passes.
            let push = |buffer: &mut LogBuffer, n: u64| {
                let pod = if n.is_multiple_of(2) { "a" } else { "b" };
                let text = if n % 20 < 2 { "hit" } else { "no" };
                buffer.push(sourced(pod, n, text));
            };
            for n in 0..limit as u64 {
                push(&mut buffer, n);
            }
            let spec = matching("hit", 3);
            let mut filter = LogFilter::new(spec.clone());
            filter.update(&buffer.view().ordered(order));
            assert!(filter.rows().len() > 5_000);
            for n in limit as u64..limit as u64 + 40 {
                push(&mut buffer, n);
                let lines = buffer.view().ordered(order);
                filter.touched = 0;
                filter.update(&lines);
                assert!(
                    filter.touched < 200,
                    "{order:?}: {} rows touched for one line in and one out",
                    filter.touched
                );
                assert_eq!(
                    rows(&filter),
                    fresh_rows(&spec, &lines),
                    "{order:?} after {n}"
                );
            }
        }
    }

    // #996: whatever lines come and go, in whatever order, the rows kept up to date are the rows
    // a fresh filter finds.
    #[test]
    fn rows_kept_up_to_date_are_the_rows_of_a_fresh_filter() {
        let mut seed: u64 = 0x2545_f491_4f6c_dd1d;
        let mut next = move |below: u64| {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed % below
        };
        for order in [LogOrder::Arrival, LogOrder::Merged, LogOrder::Grouped] {
            for (context, exclude) in [
                (0, None),
                (1, None),
                (3, None),
                (1, Some("skip")),
                (3, Some("skip")),
            ] {
                let mut buffer = LogBuffer::new(300);
                let spec = FilterSpec {
                    exclude: exclude.and_then(excluding),
                    ..matching("hit", context)
                };
                let mut filter = LogFilter::new(spec.clone());
                let mut n = 0u64;
                // Where a trim cut the session: later snapshots never bring those lines back.
                let mut floor = 0;
                for round in 0..60 {
                    for _ in 0..next(40) {
                        let pod = ["a", "b", "c"][next(3) as usize];
                        // Mostly forward in time, some late lines.
                        let secs = (n + 50).saturating_sub(next(60));
                        let text = match next(6) {
                            0 => "hit",
                            1 | 2 => "skip",
                            _ => "no",
                        };
                        buffer.push(sourced(pod, secs, text));
                        n += 1;
                    }
                    let view = buffer.view().ordered(order);
                    if round % 7 == 3 {
                        floor = floor.max(view.first_id() + next(80));
                        // Rows of lines a trim drops go before the next update, as a snapshot
                        // does.
                        filter.evict(floor.min(view.end_id()));
                    }
                    let lines = view.trimmed(floor.max(view.first_id()));
                    filter.update(&lines);
                    assert_eq!(
                        rows(&filter),
                        fresh_rows(&spec, &lines),
                        "{order:?}, context {context}, exclude {exclude:?}, round {round}"
                    );
                }
            }
        }
    }

    // Late matching lines scattered over a large merged view: the rows are changed in one pass,
    // not moved once per window.
    #[test]
    fn scattered_late_lines_move_the_rows_once() {
        let n = 20_000u64;
        for context in [0, 2] {
            let mut buffer = LogBuffer::new(100_000);
            for i in 0..n {
                buffer.push(sourced("a", 2 * i, "hit"));
            }
            let spec = matching("hit", context);
            let mut filter = LogFilter::new(spec.clone());
            filter.update(&buffer.view().ordered(LogOrder::Merged));
            // Each between two old lines, spread over the whole timeline.
            for k in 0..200 {
                buffer.push(sourced("b", 2 * (k * 97 + 13) + 1, "hit"));
            }
            let lines = buffer.view().ordered(LogOrder::Merged);
            filter.moved = 0;
            filter.update(&lines);
            let count = filter.rows().len();
            assert_eq!(count, n as usize + 200);
            assert!(
                filter.moved <= 2 * count,
                "context {context}: {} rows moved for {count} rows",
                filter.moved
            );
            assert_eq!(rows(&filter), fresh_rows(&spec, &lines));
        }
    }

    // A bulk trim keeps no gap per evicted row: it finds every row again, and its room goes.
    #[test]
    fn a_bulk_trim_finds_every_row_again_without_a_gap_per_row() {
        let mut buffer = LogBuffer::new(100_000);
        // Two pods interleaved by time: a trim of the first leaves a gap at every other row.
        for i in 0..10_000u64 {
            buffer.push(sourced("a", 2 * i, if i % 5 == 0 { "hit" } else { "no" }));
        }
        for i in 0..10_000u64 {
            buffer.push(sourced(
                "b",
                2 * i + 1,
                if i % 7 == 0 { "hit" } else { "no" },
            ));
        }
        let spec = matching("hit", 1);
        let mut filter = LogFilter::new(spec.clone());
        filter.update(&buffer.view().ordered(LogOrder::Merged));
        let trimmed = buffer.view().ordered(LogOrder::Merged).trimmed(10_000);
        filter.evict(trimmed.first_id());
        assert!(filter.gaps.len() <= MAX_GAPS);
        assert!(filter.whole);
        filter.update(&trimmed);
        assert_eq!(filter.gaps.capacity(), 0);
        assert!(!filter.whole);
        assert_eq!(rows(&filter), fresh_rows(&spec, &trimmed));
    }
}
