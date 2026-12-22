//! The ring buffer a log session fills, and the immutable views of it ([`LogLines`]) that
//! snapshots carry.
//!
//! Lines are stored in sealed blocks shared through `Arc`, plus one open tail block. A block is
//! sealed when it reaches [`CHUNK_LINES`] lines or its byte share of the budget, whichever comes
//! first. A view clones the list of block pointers and copies only the tail (cheap line clones),
//! so publishing a 100k-line buffer ten times a second costs about the same as a small one.
//!
//! A workload session's buffer also keeps the two display orders of its lines ([`LogOrder`]),
//! as sorted keys, and a view carries them: see [`super::order`].
//!
//! Two limits apply, and the buffer evicts when either is exceeded:
//! - **Lines:** exact. A view never shows more than the line limit.
//! - **Bytes:** the memory the lines take ([`LogLine::heap_bytes`]). When the stored blocks go
//!   over the budget, whole blocks are dropped from the oldest end, so memory stays within the
//!   budget plus one block (a block holds at most 1/[`BLOCKS_PER_BUDGET`] of it).

use std::collections::VecDeque;
use std::sync::Arc;

use super::line::{LineId, LogLine};
use super::order::{LineKey, LogOrder, OrderIndex, OrderView, Sequencer};

/// Most lines per sealed block.
pub const CHUNK_LINES: usize = 1024;

/// A block is sealed once it holds this fraction of the byte budget, so dropping one block
/// frees a small, predictable share of memory.
pub const BLOCKS_PER_BUDGET: usize = 32;

/// What a line's two keys in the display orders add to its memory, counted in the byte budget.
const ORDER_BYTES: usize = 2 * std::mem::size_of::<LineKey>();

/// Lines that may leave the buffer before the display orders drop their keys: views leave them
/// out at once, so only memory waits.
const PURGE_EVERY: u64 = 256;

/// Retention of the lines in a buffer or snapshot.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct LogRetention {
    pub evicted: u64,
    /// Earliest timestamp among the retained lines that have one.
    pub oldest_time: Option<jiff::Timestamp>,
}

/// The lines of a session, oldest first, bounded by a line limit and a byte budget.
#[derive(Debug)]
pub struct LogBuffer {
    limit: usize,
    budget: usize,
    /// Bytes at which the tail is sealed.
    block_bytes: usize,
    /// Sealed blocks with the id of their first line and their size in bytes.
    chunks: VecDeque<Block>,
    tail: Vec<LogLine>,
    /// Id of the first line in `tail`.
    tail_start: LineId,
    tail_bytes: usize,
    /// Bytes of all stored lines (sealed blocks and tail), evicted-but-not-freed included.
    bytes: usize,
    /// Oldest line still shown. Lines before it may still be stored until their block goes.
    first: LineId,
    /// Id the next line gets.
    next: LineId,
    /// Blocks dropped so far.
    dropped: u64,
    /// The lines carry a source (a workload's), so they have display orders. Decided by the
    /// first line.
    indexed: Option<bool>,
    sequencer: Sequencer,
    merged: OrderIndex,
    grouped: OrderIndex,
    /// Lines before this id were dropped from the display orders.
    purged_to: LineId,
}

#[derive(Debug, Clone)]
struct Block {
    start: LineId,
    bytes: usize,
    lines: Arc<[LogLine]>,
    oldest_time: Option<jiff::Timestamp>,
}

fn oldest_time(lines: &[LogLine]) -> Option<jiff::Timestamp> {
    lines.iter().filter_map(|line| line.timestamp).min()
}

// Whole sealed blocks have cached minima. Only the open tail and a partially retained
// first block need a scan, each bounded by CHUNK_LINES.
fn retention<'a>(
    blocks: impl Iterator<Item = &'a Block>,
    tail: &[LogLine],
    tail_start: LineId,
    first: LineId,
) -> LogRetention {
    let sealed = blocks.filter_map(|block| {
        if first <= block.start {
            block.oldest_time
        } else {
            oldest_time(&block.lines[(first - block.start) as usize..])
        }
    });
    let tail = &tail[first.saturating_sub(tail_start) as usize..];
    LogRetention {
        evicted: first,
        oldest_time: sealed.chain(oldest_time(tail)).min(),
    }
}

impl LogBuffer {
    /// A buffer keeping at most `limit` lines (at least one), with no byte budget to speak of.
    pub fn new(limit: usize) -> Self {
        Self::with_budget(limit, usize::MAX)
    }

    /// A buffer keeping at most `limit` lines (at least one) and about `budget` bytes. The
    /// budget is raised to at least what one line of [`MAX_LINE_BYTES`](super::MAX_LINE_BYTES)
    /// needs per block, its display-order keys included, so the newest line is always kept.
    pub fn with_budget(limit: usize, budget: usize) -> Self {
        let block_bytes = (budget / BLOCKS_PER_BUDGET).max(LogLine::max_heap_bytes() + ORDER_BYTES);
        LogBuffer {
            limit: limit.max(1),
            budget: budget.max(block_bytes),
            block_bytes,
            chunks: VecDeque::new(),
            tail: Vec::new(),
            tail_start: 0,
            tail_bytes: 0,
            bytes: 0,
            first: 0,
            next: 0,
            dropped: 0,
            indexed: None,
            sequencer: Sequencer::default(),
            merged: OrderIndex::default(),
            grouped: OrderIndex::default(),
            purged_to: 0,
        }
    }

    /// Appends a line, evicting the oldest lines if a limit is exceeded. Returns the line's id.
    pub fn push(&mut self, mut line: LogLine) -> LineId {
        let id = self.next;
        let indexed = *self.indexed.get_or_insert(line.source.is_some());
        let mut size = line.heap_bytes();
        if indexed {
            line.place = self.sequencer.place(&line);
            self.merged.insert(line.place.key(LogOrder::Merged, id));
            self.grouped.insert(line.place.key(LogOrder::Grouped, id));
            size += ORDER_BYTES;
        }
        self.tail.push(line);
        self.tail_bytes += size;
        self.bytes += size;
        self.next += 1;
        if self.tail.len() >= CHUNK_LINES || self.tail_bytes >= self.block_bytes {
            self.seal();
        }
        if self.next - self.first > self.limit as u64 {
            self.first = self.next - self.limit as u64;
        }
        // Drop whole blocks that are fully evicted by the line limit, or the oldest blocks while
        // over the byte budget.
        while let Some(block) = self.chunks.front() {
            let end = block.start + block.lines.len() as u64;
            if end > self.first && self.bytes <= self.budget {
                break;
            }
            self.bytes -= block.bytes;
            self.first = self.first.max(end);
            self.chunks.pop_front();
            self.dropped += 1;
        }
        if indexed && self.first - self.purged_to >= PURGE_EVERY {
            self.purge_orders();
        }
        id
    }

    /// Drops the keys of lines evicted since the last purge from the display orders, so a buffer
    /// that stopped receiving lines does not keep their memory after a trim.
    pub fn purge_evicted(&mut self) {
        if self.indexed == Some(true) && self.first > self.purged_to {
            self.purge_orders();
        }
    }

    /// How many keys each display order holds, evicted ones not yet purged included.
    #[cfg(test)]
    pub(crate) fn indexed_keys(&self) -> (usize, usize) {
        (self.merged.key_count(), self.grouped.key_count())
    }

    /// Drops the keys of evicted lines from the display orders, and what ordered the lines of
    /// streams no longer read once none of their lines is left.
    fn purge_orders(&mut self) {
        self.purged_to = self.first;
        self.merged.purge(self.first);
        self.grouped.purge(self.first);
        self.sequencer.reclaim(self.first);
    }

    /// Tells the buffer which streams (by `pod/container`) are still read, or may be again: a
    /// workload's streams of pods that still exist. What ordered the lines of the others goes
    /// with their last line.
    pub fn set_live_sources<'a>(&mut self, live: impl IntoIterator<Item = &'a str>) {
        if self.indexed != Some(true) {
            return;
        }
        let live: std::collections::HashSet<&str> = live.into_iter().collect();
        self.sequencer.set_live(|label| live.contains(label));
        self.sequencer.reclaim(self.first);
    }

    /// How many streams and pods the display orders keep a slot for.
    #[cfg(test)]
    pub(crate) fn order_slots(&self) -> (usize, usize) {
        self.sequencer.slots()
    }

    /// How many keys the display orders hold room for.
    #[cfg(test)]
    pub(crate) fn indexed_capacity(&self) -> (usize, usize) {
        (self.merged.key_capacity(), self.grouped.key_capacity())
    }

    fn seal(&mut self) {
        let lines: Arc<[LogLine]> = std::mem::take(&mut self.tail).into();
        let start = self.tail_start;
        self.tail_start += lines.len() as u64;
        self.chunks.push_back(Block {
            start,
            bytes: std::mem::take(&mut self.tail_bytes),
            oldest_time: oldest_time(&lines),
            lines,
        });
    }

    /// The id of the newest line, if any line was ever pushed.
    pub fn last_id(&self) -> Option<LineId> {
        self.next.checked_sub(1)
    }

    /// The oldest line shown.
    pub fn first_id(&self) -> LineId {
        self.first
    }

    /// Lines currently shown.
    pub fn len(&self) -> usize {
        (self.next - self.first) as usize
    }

    pub fn is_empty(&self) -> bool {
        self.next == self.first
    }

    /// Drops whole blocks from the oldest end until the stored lines take at most `bytes` (the
    /// open tail block stays), for the shared budget ([`super::LogBudget`]). Returns whether any
    /// line was dropped.
    #[cfg(test)]
    pub fn trim_to(&mut self, bytes: usize) -> bool {
        let mut trimmed = false;
        while self.detach_oldest(bytes).is_some() {
            trimmed = true;
        }
        self.purge_evicted();
        trimmed
    }

    /// Takes the oldest sealed block out while the stored lines take more than `bytes`, without
    /// freeing it: constant time, so it can run under the shared budget's lock, and the caller
    /// lets go of the lines after that.
    pub fn detach_oldest(&mut self, bytes: usize) -> Option<Arc<[LogLine]>> {
        if self.bytes <= bytes {
            return None;
        }
        let block = self.chunks.pop_front()?;
        self.bytes -= block.bytes;
        self.first = self.first.max(block.start + block.lines.len() as u64);
        self.dropped += 1;
        Some(block.lines)
    }

    /// Seals the open tail block: nothing more will be appended, so all of it can be given back.
    pub fn seal_tail(&mut self) {
        if !self.tail.is_empty() {
            self.seal();
        }
    }

    /// How many blocks were dropped so far; changes exactly when memory was released.
    pub fn dropped_blocks(&self) -> u64 {
        self.dropped
    }

    /// Bytes [`LogBuffer::detach_oldest`] can free: the sealed blocks.
    pub fn trimmable_bytes(&self) -> usize {
        self.bytes - self.tail_bytes
    }

    /// Bytes the stored lines take, by [`LogLine::heap_bytes`].
    pub fn bytes(&self) -> usize {
        self.bytes
    }

    pub fn retention(&self) -> LogRetention {
        retention(self.chunks.iter(), &self.tail, self.tail_start, self.first)
    }

    /// An immutable view of the buffer as it is now.
    pub fn view(&self) -> LogLines {
        LogLines {
            chunks: self.chunks.iter().cloned().collect(),
            tail: Arc::from(self.tail.as_slice()),
            tail_start: self.tail_start,
            first: self.first,
            retention: self.retention(),
            end: self.next,
            order: LogOrder::Arrival,
            indexed: self.indexed == Some(true),
            merged: self.merged.view(self.first),
            grouped: self.grouped.view(self.first),
        }
    }
}

/// An immutable view of a session's lines, as of one snapshot. Lines are addressed by
/// [`LineId`]: `first_id()..end_id()` are present. Cheap to clone.
#[derive(Debug, Clone, Default)]
pub struct LogLines {
    pub retention: LogRetention,
    chunks: Arc<[Block]>,
    tail: Arc<[LogLine]>,
    tail_start: LineId,
    first: LineId,
    end: LineId,
    /// The order the lines are asked for in ([`LogLines::ordered`]).
    order: LogOrder,
    /// The lines have display orders: a workload's.
    indexed: bool,
    merged: OrderView,
    grouped: OrderView,
}

impl LogLines {
    /// The oldest line present.
    pub fn first_id(&self) -> LineId {
        self.first
    }

    /// One past the newest line present. Lines with ids from the previous snapshot's `end_id()`
    /// up to this one are new.
    pub fn end_id(&self) -> LineId {
        self.end
    }

    pub fn len(&self) -> usize {
        (self.end - self.first) as usize
    }

    pub fn is_empty(&self) -> bool {
        self.end == self.first
    }

    pub fn contains(&self, id: LineId) -> bool {
        (self.first..self.end).contains(&id)
    }

    /// The line with this id, unless it was evicted or has not arrived.
    pub fn get(&self, id: LineId) -> Option<&LogLine> {
        if !self.contains(id) {
            return None;
        }
        if id >= self.tail_start {
            return self.tail.get((id - self.tail_start) as usize);
        }
        let index = self
            .chunks
            .partition_point(|block| block.start <= id)
            .checked_sub(1)?;
        let block = &self.chunks[index];
        block.lines.get((id - block.start) as usize)
    }

    /// These lines in `order`. Everything that goes by position ([`LogLines::at`],
    /// [`LogLines::iter`], [`LogLines::index_of`]) and every [`LineKey`] follows it; ids and
    /// [`LogLines::range`] do not. A pod session's lines have one order only: asking for
    /// another changes nothing.
    pub fn ordered(&self, order: LogOrder) -> LogLines {
        LogLines {
            order,
            ..self.clone()
        }
    }

    /// Whether these lines were asked for in `order` ([`LogLines::ordered`]), whether or not
    /// they have it: a front end orders each snapshot once, and checks with this.
    pub fn is_ordered_as(&self, order: LogOrder) -> bool {
        self.order == order
    }

    /// The order the lines are in: [`LogOrder::Arrival`] unless a display order was asked for
    /// ([`LogLines::ordered`]) and these lines have one.
    pub fn order(&self) -> LogOrder {
        if self.indexed {
            self.order
        } else {
            LogOrder::Arrival
        }
    }

    /// The keys of the order the lines are in.
    fn keys_in_order(&self) -> Option<&OrderView> {
        match self.order() {
            LogOrder::Arrival => None,
            LogOrder::Merged => Some(&self.merged),
            LogOrder::Grouped => Some(&self.grouped),
        }
    }

    /// The key of line `id` in the order the lines are in, if the line is present.
    pub fn key(&self, id: LineId) -> Option<LineKey> {
        self.get(id).map(|line| self.key_of(id, line))
    }

    /// The key of `line`, which has id `id`.
    pub(crate) fn key_of(&self, id: LineId, line: &LogLine) -> LineKey {
        line.place.key(self.order(), id)
    }

    /// The `index`-th line present (0 is the first shown, the oldest in arrival order), for
    /// virtualized lists.
    pub fn at(&self, index: usize) -> Option<(LineId, &LogLine)> {
        let id = match self.keys_in_order() {
            None => self.first.checked_add(index as u64)?,
            Some(keys) => keys.at(index)?.id(),
        };
        self.get(id).map(|line| (id, line))
    }

    /// Where line `id` is shown: the opposite of [`LogLines::at`].
    pub fn index_of(&self, id: LineId) -> Option<usize> {
        match self.keys_in_order() {
            None => self.contains(id).then(|| (id - self.first) as usize),
            Some(keys) => keys.index_of(self.key(id)?),
        }
    }

    /// How many lines are shown before `key`, whether or not its line is still present.
    pub fn position(&self, key: LineKey) -> usize {
        match self.keys_in_order() {
            None => (key.id().clamp(self.first, self.end) - self.first) as usize,
            Some(keys) => keys.position(key),
        }
    }

    /// The keys of the lines shown at positions `from..to`.
    pub fn keys(&self, from: usize, to: usize) -> Box<dyn Iterator<Item = LineKey> + '_> {
        match self.keys_in_order() {
            None => {
                let end = self.len();
                let (from, to) = (from.min(end), to.min(end));
                let first = self.first;
                Box::new((from..to.max(from)).map(move |ix| LineKey::arrival(first + ix as u64)))
            }
            Some(keys) => Box::new(keys.keys(from, to)),
        }
    }

    /// The lines shown at positions `from..to`.
    pub fn shown(&self, from: usize, to: usize) -> impl Iterator<Item = (LineId, &LogLine)> {
        self.keys(from, to)
            .filter_map(|key| self.get(key.id()).map(|line| (key.id(), line)))
    }

    /// The lines with ids in `from..to` that are present, in arrival order whatever the order
    /// shown: what a scan for new lines walks.
    pub fn range(&self, from: LineId, to: LineId) -> impl Iterator<Item = (LineId, &LogLine)> {
        let (from, to) = (from.max(self.first), to.min(self.end));
        (from..to.max(from)).filter_map(|id| self.get(id).map(|line| (id, line)))
    }

    /// Every line present, in the order shown.
    pub fn iter(&self) -> impl Iterator<Item = (LineId, &LogLine)> {
        self.shown(0, self.len())
    }

    /// The same view without lines before `first`, releasing the blocks that held only those.
    /// A paused session trims its frozen view to the live buffer's oldest line this way, so the
    /// pause never keeps evicted blocks alive.
    pub fn trimmed(&self, first: LineId) -> LogLines {
        let first = first.min(self.end);
        if first <= self.first {
            return self.clone();
        }
        // Keep the block holding `first` and everything after it.
        let keep_from = self
            .chunks
            .partition_point(|block| block.start + block.lines.len() as u64 <= first);
        let chunks = &self.chunks[keep_from..];
        // A tail none of whose lines remain is let go too: a paused view must not keep a block
        // the buffer has dropped (it keeps `end`, for the held-back count).
        let tail = if first >= self.tail_start + self.tail.len() as u64 {
            Arc::from(Vec::new())
        } else {
            self.tail.clone()
        };
        LogLines {
            chunks: chunks.into(),
            tail,
            tail_start: self.tail_start,
            first,
            retention: retention(chunks.iter(), &self.tail, self.tail_start, first),
            end: self.end,
            order: self.order,
            indexed: self.indexed,
            merged: self.merged.trimmed(first),
            grouped: self.grouped.trimmed(first),
        }
    }

    /// Sealed blocks this view holds (for tests and memory accounting).
    pub fn blocks(&self) -> usize {
        self.chunks.len()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::logs::MAX_LINE_BYTES;

    fn line(n: u64) -> LogLine {
        LogLine::parse(&format!("line {n}"), false)
    }

    fn texts(lines: &LogLines) -> Vec<String> {
        lines.iter().map(|(_, l)| l.text.to_string()).collect()
    }

    #[test]
    fn retention_counts_line_evictions_and_shared_budget_trims() {
        let mut buffer = LogBuffer::new(2);
        for second in 0..4 {
            buffer.push(LogLine::parse(
                &format!("2024-05-01T12:00:0{second}Z line"),
                false,
            ));
        }
        let retained = buffer.view().retention;
        assert_eq!(retained.evicted, 2);
        assert_eq!(
            retained.oldest_time,
            Some("2024-05-01T12:00:02Z".parse().unwrap())
        );
        buffer.seal_tail();
        assert!(buffer.trim_to(0));
        assert_eq!(
            buffer.retention(),
            LogRetention {
                evicted: 4,
                oldest_time: None
            }
        );
    }

    #[test]
    fn retention_finds_the_earliest_timestamp_across_blocks_and_the_tail() {
        let mut buffer = LogBuffer::new(6);
        let stamped = |second| LogLine::parse(&format!("2024-05-01T12:00:0{second}Z line"), false);
        buffer.push(stamped(1));
        buffer.push(line(1));
        buffer.push(stamped(7));
        buffer.seal_tail();
        buffer.push(stamped(6));
        buffer.push(stamped(3));
        buffer.seal_tail();
        buffer.push(stamped(5));
        buffer.push(line(6)); // Evicts the minimum from part of the first block.

        let view = buffer.view();
        assert_eq!(view.retention.oldest_time, stamped(3).timestamp);
        assert_eq!(view.trimmed(4).retention.oldest_time, stamped(3).timestamp);
        assert_eq!(view.trimmed(5).retention.oldest_time, stamped(5).timestamp);
        assert_eq!(view.trimmed(6).retention.oldest_time, None);
        buffer.push(stamped(2));
        assert_eq!(buffer.retention().oldest_time, stamped(2).timestamp);
    }

    // covers UP-40, UP-42: a paused view whose open tail block was later sealed and dropped
    // lets go of it too, keeping its end for the held-back count (#254).
    #[test]
    fn a_trimmed_view_lets_go_of_a_tail_with_no_lines_left() {
        let mut buffer = LogBuffer::new(10_000);
        for n in 0..10 {
            buffer.push(line(n));
        }
        // Paused here: the view holds the open tail, lines 0..10.
        let paused = buffer.view();
        assert_eq!(paused.tail.len(), 10);
        // The tail fills, is sealed, and the buffer drops it.
        for n in 10..(CHUNK_LINES as u64 * 2) {
            buffer.push(line(n));
        }
        assert!(buffer.trim_to(0));
        let trimmed = paused.trimmed(buffer.first_id());
        assert!(trimmed.tail.is_empty(), "the frozen tail is let go");
        assert!(trimmed.is_empty());
        assert_eq!(
            trimmed.end_id(),
            10,
            "the end stays, for the held-back count"
        );
        // A tail with lines left is kept.
        let partial = buffer.view().trimmed(buffer.first_id());
        assert_eq!(partial.tail.len(), buffer.view().tail.len());
    }

    // covers UP-40
    #[test]
    fn keeps_at_most_the_limit_and_ids_survive_eviction() {
        let mut buffer = LogBuffer::new(3);
        for n in 0..5 {
            assert_eq!(buffer.push(line(n)), n);
        }
        assert_eq!(buffer.len(), 3);
        assert_eq!(buffer.last_id(), Some(4));
        let view = buffer.view();
        assert_eq!((view.first_id(), view.end_id(), view.len()), (2, 5, 3));
        assert_eq!(texts(&view), ["line 2", "line 3", "line 4"]);
        assert!(view.get(1).is_none(), "evicted");
        assert!(view.get(5).is_none(), "not arrived");
        assert_eq!(view.at(0).map(|(id, _)| id), Some(2));
        assert_eq!(
            view.range(0, 4).map(|(id, _)| id).collect::<Vec<_>>(),
            [2, 3]
        );
        assert_eq!(view.range(4, 2).count(), 0);
    }

    // covers UP-40
    #[test]
    fn whole_chunks_are_freed_and_views_stay_frozen() {
        let limit = CHUNK_LINES + 10;
        let mut buffer = LogBuffer::new(limit);
        for n in 0..(3 * CHUNK_LINES as u64 + 5) {
            buffer.push(line(n));
        }
        // Memory: at most the limit plus one chunk.
        let kept: usize =
            buffer.chunks.iter().map(|b| b.lines.len()).sum::<usize>() + buffer.tail.len();
        assert!(kept <= limit + CHUNK_LINES, "{kept}");
        let view = buffer.view();
        assert_eq!(view.len(), limit);
        for (i, (id, l)) in view.iter().enumerate() {
            assert_eq!(id, view.first_id() + i as u64);
            assert_eq!(&*l.text, format!("line {id}"));
        }
        // A view does not change when the buffer moves on.
        let before = texts(&view);
        for n in 0..(2 * CHUNK_LINES as u64) {
            buffer.push(line(10_000 + n));
        }
        assert_eq!(texts(&view), before);
        assert_eq!(buffer.view().len(), limit);
    }

    // covers UP-40
    #[test]
    fn the_byte_budget_evicts_whole_blocks_of_long_lines() {
        let budget = 4 * 1024 * 1024;
        let mut buffer = LogBuffer::with_budget(100_000, budget);
        let long = "x".repeat(MAX_LINE_BYTES);
        for n in 0..1000u64 {
            buffer.push(LogLine::parse(&format!("{n} {long}"), false));
            assert!(
                buffer.bytes() <= budget + buffer.block_bytes,
                "{} bytes after line {n}",
                buffer.bytes()
            );
        }
        // Far fewer than the line limit: the budget decided.
        let view = buffer.view();
        assert!(view.len() < 100, "{}", view.len());
        assert!(view.len() > 30, "{}", view.len());
        assert_eq!(view.end_id(), 1000);
        // Lines are evicted from the oldest end only, ids intact.
        for (id, l) in view.iter() {
            assert!(l.text.starts_with(&format!("{id} ")));
        }
        // Each block holds about 1/32 of the budget, so one long line can seal a block.
        assert!(buffer.block_bytes >= LogLine::max_heap_bytes());
    }

    // covers UP-40
    #[test]
    fn short_lines_hit_the_line_limit_before_the_budget() {
        let mut buffer = LogBuffer::with_budget(500, 64 * 1024 * 1024);
        for n in 0..5000 {
            buffer.push(line(n));
        }
        assert_eq!(buffer.len(), 500);
        assert!(buffer.bytes() < 1024 * 1024);
    }

    // covers UP-40
    #[test]
    fn a_tiny_budget_still_keeps_the_newest_line() {
        let mut buffer = LogBuffer::with_budget(10, 1);
        let long = "y".repeat(MAX_LINE_BYTES);
        for _ in 0..5 {
            buffer.push(LogLine::parse(&long, true));
        }
        let view = buffer.view();
        assert!(!view.is_empty());
        assert_eq!(view.end_id(), 5);
        assert!(buffer.bytes() <= 2 * LogLine::max_heap_bytes());
    }

    // covers UP-40
    #[test]
    fn trimming_a_view_releases_blocks_before_the_new_first_line() {
        let mut buffer = LogBuffer::new(10 * CHUNK_LINES);
        for n in 0..(3 * CHUNK_LINES as u64 + 7) {
            buffer.push(line(n));
        }
        let view = buffer.view();
        assert_eq!(view.blocks(), 3);
        let at = CHUNK_LINES as u64 + 5;
        let trimmed = view.trimmed(at);
        assert_eq!(trimmed.blocks(), 2);
        assert_eq!(trimmed.first_id(), at);
        assert_eq!(trimmed.end_id(), view.end_id());
        assert_eq!(&*trimmed.get(at).unwrap().text, format!("line {at}"));
        assert!(trimmed.get(at - 1).is_none());
        // On a block boundary the whole earlier block goes.
        assert_eq!(view.trimmed(2 * CHUNK_LINES as u64).blocks(), 1);
        // Past the end: empty, nothing kept.
        let gone = view.trimmed(u64::MAX);
        assert!(gone.is_empty());
        assert_eq!(gone.blocks(), 0);
        assert_eq!(view.trimmed(0).len(), view.len());
    }

    #[test]
    fn an_empty_buffer_has_an_empty_view() {
        let buffer = LogBuffer::new(0);
        assert!(buffer.is_empty());
        assert_eq!(buffer.last_id(), None);
        let view = buffer.view();
        assert!(view.is_empty());
        assert!(view.at(0).is_none());
        assert!(LogLines::default().iter().next().is_none());
    }

    fn tagged(buffer: &mut LogBuffer, pod: &str, container: &str, raw: &str) -> LineId {
        let mut line = LogLine::parse(raw, false);
        line.source = Some(Arc::new(crate::logs::LineSource::new(pod, container)));
        buffer.push(line)
    }

    fn ids(lines: &LogLines) -> Vec<LineId> {
        lines.iter().map(|(id, _)| id).collect()
    }

    fn at(sec: u32) -> String {
        format!("2026-01-01T00:00:{sec:02}Z")
    }

    #[test]
    fn a_trim_purges_the_display_keys_of_the_lines_it_dropped() {
        let mut b = LogBuffer::new(10 * CHUNK_LINES);
        for n in 0..(3 * CHUNK_LINES + 7) {
            tagged(&mut b, "a", "app", &format!("{} line {n}", at(1)));
        }
        let before = b.merged.key_count();
        assert_eq!(before, 3 * CHUNK_LINES + 7);
        // Fewer lines than PURGE_EVERY went since the last purge, so a push would not purge.
        assert!(b.trim_to(0));
        let kept = b.len();
        assert!(kept < before);
        assert_eq!(b.merged.key_count(), kept);
        assert_eq!(b.grouped.key_count(), kept);
    }

    #[test]
    fn merged_orders_by_timestamp_and_a_late_line_takes_its_place() {
        let mut b = LogBuffer::new(100);
        tagged(&mut b, "a", "app", &format!("{} a1", at(1)));
        tagged(&mut b, "b", "app", &format!("{} b3", at(3)));
        tagged(&mut b, "a", "app", &format!("{} a5", at(5)));
        // A slow pod's line, read last, belongs between the others.
        let late = tagged(&mut b, "b", "app", &format!("{} b4", at(4)));
        assert_eq!(late, 3, "ids stay in arrival order");
        let view = b.view();
        assert_eq!(ids(&view), [0, 1, 2, 3], "arrival by default");
        let merged = view.ordered(LogOrder::Merged);
        assert_eq!(ids(&merged), [0, 1, 3, 2]);
        assert_eq!(merged.index_of(3), Some(2));
        assert_eq!(merged.at(2).map(|(id, _)| id), Some(3));
    }

    #[test]
    fn merged_keeps_untimestamped_lines_with_their_stream_and_ties_in_arrival_order() {
        let mut b = LogBuffer::new(100);
        tagged(&mut b, "a", "app", &format!("{} a-first", at(1)));
        tagged(&mut b, "b", "app", &format!("{} b-first", at(1)));
        tagged(&mut b, "a", "app", "trace line one");
        tagged(&mut b, "b", "app", &format!("{} b-second", at(2)));
        tagged(&mut b, "a", "app", "trace line two");
        tagged(&mut b, "a", "app", &format!("{} a-back", at(0)));
        let merged = b.view().ordered(LogOrder::Merged);
        let texts: Vec<String> = merged.iter().map(|(_, l)| l.text.to_string()).collect();
        // Equal times keep arrival order; a trace stays right after its stream's line, ahead of
        // another stream's line of the same time; a late line of the same stream takes its own
        // place.
        assert_eq!(
            texts,
            [
                "a-back",
                "a-first",
                "trace line one",
                "trace line two",
                "b-first",
                "b-second"
            ]
        );
    }

    #[test]
    fn grouped_puts_a_new_line_in_its_pods_block_with_containers_together() {
        let mut b = LogBuffer::new(100);
        tagged(&mut b, "a", "app", &format!("{} a1", at(1)));
        tagged(&mut b, "b", "app", &format!("{} b1", at(2)));
        tagged(&mut b, "a", "sidecar", &format!("{} a-side", at(3)));
        tagged(&mut b, "a", "app", &format!("{} a2", at(4)));
        tagged(&mut b, "b", "app", &format!("{} b2", at(5)));
        let grouped = b.view().ordered(LogOrder::Grouped);
        let texts: Vec<String> = grouped.iter().map(|(_, l)| l.text.to_string()).collect();
        assert_eq!(texts, ["a1", "a2", "a-side", "b1", "b2"]);
        assert_eq!(ids(&b.view()), [0, 1, 2, 3, 4], "ids never change");
    }

    #[test]
    fn trimming_keeps_both_orders_consistent() {
        let mut b = LogBuffer::new(4);
        for n in 0..12u32 {
            let pod = if n % 2 == 0 { "a" } else { "b" };
            tagged(&mut b, pod, "app", &format!("{} line {n}", at(n)));
        }
        let view = b.view();
        for order in [LogOrder::Merged, LogOrder::Grouped] {
            let shown = view.ordered(order);
            assert_eq!(shown.len(), 4);
            assert_eq!(ids(&shown).len(), 4, "{order:?}");
            for (ix, (id, _)) in shown.iter().enumerate() {
                assert!(id >= 8);
                assert_eq!(shown.index_of(id), Some(ix));
            }
        }
        assert_eq!(ids(&view.ordered(LogOrder::Merged)), [8, 9, 10, 11]);
        assert_eq!(ids(&view.ordered(LogOrder::Grouped)), [8, 10, 9, 11]);
    }

    #[test]
    fn a_trim_by_the_budget_leaves_no_evicted_line_in_the_orders() {
        let mut b = LogBuffer::new(100_000);
        for n in 0..(3 * CHUNK_LINES as u32) {
            tagged(&mut b, "a", "app", &format!("{} line {n}", at(n % 60)));
        }
        assert!(b.trim_to(0));
        for n in 0..20u32 {
            tagged(&mut b, "a", "app", &format!("{} more {n}", at(n)));
        }
        let view = b.view().ordered(LogOrder::Merged);
        assert_eq!(view.len(), b.len());
        assert!(view.iter().all(|(id, _)| id >= b.first_id()));
        let trimmed = view.trimmed(b.first_id() + 10);
        assert_eq!(ids(&trimmed).len(), view.len() - 10);
    }

    #[test]
    fn searches_filters_and_selections_follow_the_display_order() {
        use crate::logs::{FilterSpec, LineSelection, LogFilter, LogSearch, SearchQuery};
        let mut b = LogBuffer::new(100);
        tagged(&mut b, "a", "app", &format!("{} hit a1", at(1)));
        tagged(&mut b, "a", "app", &format!("{} a-note", at(5)));
        tagged(&mut b, "b", "app", &format!("{} b-pre", at(2)));
        tagged(&mut b, "b", "app", &format!("{} hit b3", at(3)));
        let merged = b.view().ordered(LogOrder::Merged);
        // Display order: a1 (0), b-pre (2), b3 (3), a-note (1).
        assert_eq!(ids(&merged), [0, 2, 3, 1]);
        let mut search = LogSearch::new(SearchQuery::new("hit"));
        search.update(&merged);
        let found: Vec<LineId> = search.matches().iter().map(|k| k.id()).collect();
        assert_eq!(found, [0, 3]);
        assert_eq!(search.next_after(&merged, Some(2)), Some(3));
        assert_eq!(search.prev_before(&merged, Some(2)), Some(0));
        let mut filter = LogFilter::new(FilterSpec {
            query: Some(SearchQuery::new("hit b3")),
            levels: super::super::LevelChoice::All,
            context: 1,
        });
        filter.update(&merged);
        let rows: Vec<LineId> = filter.rows().iter().map(|k| k.id()).collect();
        assert_eq!(rows, [2, 3, 1], "context follows the timeline");
        let sel = LineSelection::new(2, 1);
        assert_eq!(sel.text(&merged, false).lines().count(), 3);
        assert!(sel.contains(3, &merged) && !sel.contains(0, &merged));
        // Another order starts the filter over.
        let grouped = b.view().ordered(LogOrder::Grouped);
        filter.update(&grouped);
        let rows: Vec<LineId> = filter.rows().iter().map(|k| k.id()).collect();
        assert_eq!(rows, [2, 3], "in the block of pod b only");
    }

    // #1001: a tiny budget keeps the newest line of a workload too, whose display-order keys
    // add to it.
    #[test]
    fn a_tiny_budget_keeps_the_newest_sourced_line() {
        let mut buffer = LogBuffer::with_budget(10, 1);
        let long = "y".repeat(MAX_LINE_BYTES);
        for n in 0..5 {
            let id = tagged(&mut buffer, "pod", "app", &long);
            assert_eq!(buffer.len(), 1, "line {n}");
            assert!(buffer.view().get(id).is_some());
        }
    }

    // #997: a tab following pod after pod keeps slots for the streams it still shows or reads
    // only.
    #[test]
    fn slots_of_departed_streams_go_with_their_lines() {
        let mut b = LogBuffer::new(1_000);
        for pod in 0..50 {
            let name = format!("web-{pod}");
            // Only the newest pod is still read.
            b.set_live_sources([format!("{name}/app").as_str()]);
            for n in 0..100 {
                tagged(&mut b, &name, "app", &format!("{} line {n}", at(n % 60)));
            }
        }
        b.purge_evicted();
        // 1,000 lines are the last ten pods' (the newest among them still read).
        assert_eq!(b.order_slots(), (10, 10));
        // A stream no longer read keeps its slot while its lines are shown.
        b.set_live_sources([]);
        assert_eq!(b.order_slots(), (10, 10));
        b.seal_tail();
        assert!(b.trim_to(0));
        assert!(b.is_empty());
        assert_eq!(b.order_slots(), (0, 0));
    }

    // #1001: a trim that drops lines spread over the whole merged order gives back the room
    // their keys took.
    #[test]
    fn a_trim_gives_back_the_room_of_interleaved_keys() {
        let mut b = LogBuffer::new(200_000);
        let time = |secs: u32| {
            format!(
                "2026-01-01T{:02}:{:02}:{:02}Z",
                secs / 3600,
                secs / 60 % 60,
                secs % 60
            )
        };
        for n in 0..99_000u32 {
            tagged(&mut b, "a", "app", &format!("{} a {n}", time(n / 10)));
        }
        // The other pod's lines land between the first pod's, across the whole timeline.
        for n in 0..1_000u32 {
            tagged(&mut b, "b", "app", &format!("{} b {n}", time(n * 9)));
        }
        assert!(b.trim_to(0));
        let kept = b.len();
        assert!(kept < 1_000);
        let (merged, grouped) = b.indexed_capacity();
        assert!(
            merged <= 8_192 && grouped <= 8_192,
            "{merged} and {grouped} for {kept}"
        );
    }
}
