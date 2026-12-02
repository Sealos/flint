//! The orders a workload session's lines can be shown in (UP-45, #349).
//!
//! Line ids are assigned once, in arrival order, and never change. A workload session also keeps
//! two **display orders** over the same lines, so a front end switches between them at once on an
//! open tab, without reading anything again:
//!
//! - [`LogOrder::Merged`]: every stream in one timeline, by timestamp.
//! - [`LogOrder::Grouped`]: one block per pod, its containers together inside the block.
//!
//! [`LogOrder::Arrival`] is the order of the ids themselves: what a pod session always has, and
//! what a snapshot's lines are in until a front end asks for another ([`super::LogLines::ordered`]).
//!
//! A display order is a sorted set of [`LineKey`]s, one per line. A key sorts lines in that
//! order and holds the line's id, so everything that keeps lines
//! in display order (the matches of a search, the rows of a filter) stores keys, compares them
//! as numbers, and needs no lookup to know which of two lines comes first. The keys of a mode
//! never change, so a line inserted in the middle of the order moves nothing else.
//!
//! The keys live in blocks shared through `Arc`, like the lines: a snapshot clones the list of
//! blocks, and an insert copies only the block it lands in if a snapshot still holds it.
//! Inserting costs a search over the blocks and one block's memmove, whatever the line limit.

use std::collections::{HashMap, VecDeque};
use std::sync::Arc;

use super::line::{LineId, LineSource, LogLine};

/// How a session's lines are ordered for display.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum LogOrder {
    /// By line id, as the lines were read. A pod session's only order.
    #[default]
    Arrival,
    /// All streams in one timeline, by timestamp. A late or replayed line takes its place in the
    /// timeline by its own timestamp. A line without a usable timestamp stays with the previous
    /// line of its stream, and ties keep arrival order.
    Merged,
    /// One block per pod, in the order the pods first showed a line; the containers of a pod
    /// together inside its block; each stream's lines in the order they were read.
    Grouped,
}

/// Where a line stands in one [`LogOrder`]: a number that sorts lines in that order, with the
/// line's id in its low 64 bits. Keys of one order are unique, and never change.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct LineKey {
    /// What the order sorts by first: the time in the merged order, the pod and container in the
    /// grouped one.
    major: u64,
    /// What sorts lines of one `major` next: the id of the line a merged line follows (its own
    /// for a line with a timestamp).
    minor: u64,
    id: LineId,
}

impl LineKey {
    /// The key of line `id` in [`LogOrder::Arrival`].
    pub fn arrival(id: LineId) -> Self {
        LineKey {
            major: 0,
            minor: 0,
            id,
        }
    }

    /// The line this key stands for.
    pub fn id(self) -> LineId {
        self.id
    }

    #[cfg(test)]
    pub(crate) fn for_test(high: u64, id: LineId) -> Self {
        LineKey {
            major: high,
            minor: 0,
            id,
        }
    }
}

/// A key equals an id when it is that line's key in arrival order, where a key is its id.
impl PartialEq<LineId> for LineKey {
    fn eq(&self, id: &LineId) -> bool {
        *self == LineKey::arrival(*id)
    }
}

/// What a line's keys in the display orders are made of. Set when the line enters the buffer
/// ([`Sequencer`]), so a key can be worked out from the line alone, even long after it arrived.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(crate) struct Place {
    /// The timestamp the line is ordered by in [`LogOrder::Merged`], in nanoseconds: its own, or
    /// the previous line of its stream's when it has none or one too far in the future to be
    /// believed.
    time: i64,
    /// From the top: the pod's place in [`LogOrder::Grouped`] (the order the pods first showed
    /// a line) in [`POD_BITS`], the container's place within its pod in 16 bits, and in
    /// [`LEAD_BITS`] how many lines before this one the line it follows stands: 0 for a line
    /// with a timestamp of its own, more for a continuation (a stack trace's frames), which keeps
    /// with the line before it in the merged order even when another stream has the same
    /// timestamp.
    slot: u64,
}

/// Bits of [`Place::slot`] that number the pods: 16 million pods in one tab. Later pods share
/// the last number (their blocks merge in the grouped order).
const POD_BITS: u32 = 24;

/// Bits of [`Place::slot`] that hold the lead.
const LEAD_BITS: u32 = 24;

/// Most lines a continuation can stand after the line it follows: far more than a buffer holds
/// ([`crate::settings::LOG_BUFFER_LINES_RANGE`]), so a continuation is kept with its line however
/// long the stack trace. A longer lead is counted as this, and still sorts the continuation
/// before the other streams' later lines a buffer holds with it.
const MAX_LEAD: u64 = (1 << LEAD_BITS) - 1;

/// The last pod number.
const MAX_POD: u32 = (1 << POD_BITS) - 1;

impl Place {
    fn new(time: i64, pod: u32, container: u16, lead: u64) -> Self {
        Place {
            time,
            slot: u64::from(pod.min(MAX_POD)) << (16 + LEAD_BITS)
                | u64::from(container) << LEAD_BITS
                | lead.min(MAX_LEAD),
        }
    }

    fn pod(self) -> u32 {
        (self.slot >> (16 + LEAD_BITS)) as u32
    }

    fn container(self) -> u32 {
        (self.slot >> LEAD_BITS) as u32 & 0xffff
    }

    fn lead(self) -> u64 {
        self.slot & MAX_LEAD
    }

    /// The key of the line with this place and `id` in `order`.
    pub(crate) fn key(self, order: LogOrder, id: LineId) -> LineKey {
        let (major, minor) = match order {
            LogOrder::Arrival => (0, 0),
            // Flipping the sign bit makes the signed time sort as unsigned.
            LogOrder::Merged => (self.time as u64 ^ (1 << 63), id.saturating_sub(self.lead())),
            LogOrder::Grouped => (u64::from(self.pod()) << 32 | u64::from(self.container()), 0),
        };
        LineKey { major, minor, id }
    }
}

/// Works out the [`Place`] of each line as it arrives: the timestamp it is merged by, and the
/// slots of its pod and container.
///
/// A stream's slot goes once the stream is no longer read ([`Sequencer::set_live`]) and none of
/// its lines is left ([`Sequencer::reclaim`]), and a pod's with its last stream, so a tab that
/// follows pod after pod for days keeps what it needs for the pods it still shows only.
#[derive(Debug, Default)]
pub(crate) struct Sequencer {
    pods: HashMap<Box<str>, PodSlot>,
    /// By `pod/container`.
    streams: HashMap<Box<str>, StreamSlot>,
    /// The newest timestamp any stream reached, where a stream's first line without one goes.
    newest: i64,
    /// Lines placed so far: the next line's number, which is its id.
    placed: u64,
    /// The next pod's place: a pod whose slot went is never numbered again, so its number
    /// cannot be given to a pod whose lines are still shown.
    next_pod: u32,
}

#[derive(Debug)]
struct PodSlot {
    index: u32,
    containers: u16,
    /// Streams of the pod with a slot.
    streams: u16,
}

#[derive(Debug)]
struct StreamSlot {
    source: Arc<LineSource>,
    pod: u32,
    container: u16,
    /// The time of the stream's last line, if it had one.
    time: Option<i64>,
    /// The number of the stream's last line with a time of its own, which its lines without one
    /// follow.
    anchor: u64,
    /// The number of the stream's last line.
    last: u64,
    /// The stream is still read, or may be again.
    live: bool,
}

impl Sequencer {
    pub(crate) fn place(&mut self, line: &LogLine) -> Place {
        let number = self.placed;
        self.placed += 1;
        let limit = jiff::Timestamp::now()
            .as_nanosecond()
            .saturating_add(FUTURE_SLACK_NANOS);
        // A timestamp far ahead of the clock is a bad one: ordering by it would pin every later
        // line of the stream behind it, so the line is treated as having none.
        let own = line
            .timestamp
            .filter(|ts| ts.as_nanosecond() <= limit)
            .map(|ts| {
                ts.as_nanosecond()
                    .clamp(i128::from(i64::MIN), i128::from(i64::MAX)) as i64
            });
        let Some(source) = &line.source else {
            let time = own.unwrap_or(self.newest);
            self.newest = self.newest.max(time);
            return Place {
                time,
                ..Place::default()
            };
        };
        if !self.streams.contains_key(source.label()) {
            let next_pod = &mut self.next_pod;
            let pod = self.pods.entry(source.pod().into()).or_insert_with(|| {
                let index = *next_pod;
                *next_pod = next_pod.saturating_add(1);
                PodSlot {
                    index,
                    containers: 0,
                    streams: 0,
                }
            });
            let slot = StreamSlot {
                source: source.clone(),
                pod: pod.index,
                container: pod.containers,
                time: None,
                anchor: number,
                last: number,
                live: true,
            };
            pod.containers = pod.containers.saturating_add(1);
            pod.streams = pod.streams.saturating_add(1);
            self.streams.insert(source.label().into(), slot);
        }
        let slot = self
            .streams
            .get_mut(source.label())
            .expect("inserted just above");
        let time = match (own, slot.time) {
            (Some(own), _) => own,
            (None, Some(last)) => last,
            (None, None) => self.newest,
        };
        // A line without a time of its own follows the stream's last one with it.
        if own.is_some() || slot.time.is_none() {
            slot.anchor = number;
        }
        slot.time = Some(time);
        slot.last = number;
        // A line comes from a stream being read.
        slot.live = true;
        self.newest = self.newest.max(time);
        Place::new(time, slot.pod, slot.container, number - slot.anchor)
    }

    /// Marks which streams are still read (or may be again), by `pod/container`: the others'
    /// slots go once their lines do.
    pub(crate) fn set_live(&mut self, live: impl Fn(&str) -> bool) {
        for (label, slot) in &mut self.streams {
            slot.live = live(label);
        }
    }

    /// Drops the slots of streams no longer read whose lines all come before `first`, and of
    /// pods left without a stream.
    pub(crate) fn reclaim(&mut self, first: LineId) {
        let pods = &mut self.pods;
        self.streams.retain(|_, slot| {
            if slot.live || slot.last >= first {
                return true;
            }
            let pod = slot.source.pod();
            let emptied = pods.get_mut(pod).is_some_and(|p| {
                p.streams = p.streams.saturating_sub(1);
                p.streams == 0
            });
            if emptied {
                pods.remove(pod);
            }
            false
        });
    }

    /// How many streams and pods have a slot.
    #[cfg(test)]
    pub(crate) fn slots(&self) -> (usize, usize) {
        (self.streams.len(), self.pods.len())
    }
}

/// How far ahead of the clock a timestamp may be and still order a line: a day covers clock
/// skew between a node and this machine.
const FUTURE_SLACK_NANOS: i128 = 24 * 3600 * 1_000_000_000;

/// Most keys in a block: a full block splits in two.
const MAX_BLOCK: usize = 2048;

#[derive(Debug, Clone, Default)]
struct KeyBlock {
    /// Ascending.
    keys: Vec<LineKey>,
    /// A lower bound of the ids in the block: the block holds nothing older.
    min_id: LineId,
}

impl KeyBlock {
    fn last(&self) -> Option<LineKey> {
        self.keys.last().copied()
    }

    /// Drops the keys of lines before `first`.
    fn purge(&mut self, first: LineId) {
        self.keys.retain(|key| key.id() >= first);
        self.min_id = self.keys.iter().map(|key| key.id()).min().unwrap_or(first);
    }

    /// A block with at most this many keys is merged with a small neighbour after a purge.
    const SMALL: usize = MAX_BLOCK / 4;

    /// Gives back what the block holds room for beyond twice its keys.
    fn fit(&mut self) {
        if self.keys.capacity() > 2 * self.keys.len().max(Self::SMALL) {
            self.keys.shrink_to(self.keys.len().max(Self::SMALL));
        }
    }
}

/// The keys of one display order, growing and shrinking with the buffer.
///
/// A block holds room for at most twice its keys, or [`KeyBlock::SMALL`] of them, once a purge
/// has gone through it: a trim that drops most keys gives their memory back, rather than leaving
/// it allocated in blocks that hold a few keys each.
#[derive(Debug, Default)]
pub(crate) struct OrderIndex {
    blocks: Vec<Arc<KeyBlock>>,
}

impl OrderIndex {
    /// Adds `key`: the keys stay sorted. A key after all others, the usual case in a timeline,
    /// goes on the end without a search.
    pub(crate) fn insert(&mut self, key: LineKey) {
        let id = key.id();
        let append = self
            .blocks
            .last()
            .is_none_or(|block| block.last().is_none_or(|last| last < key));
        if append {
            match self.blocks.last_mut() {
                Some(block) if block.keys.len() < MAX_BLOCK => {
                    let block = Arc::make_mut(block);
                    block.keys.push(key);
                    block.min_id = block.min_id.min(id);
                    return;
                }
                _ => {
                    self.blocks.push(Arc::new(KeyBlock {
                        keys: vec![key],
                        min_id: id,
                    }));
                    return;
                }
            }
        }
        let mut at = self
            .blocks
            .partition_point(|block| block.last().is_some_and(|last| last < key));
        // A full block splits before the key goes in, so neither half holds room for more than
        // twice its keys.
        if self.blocks[at].keys.len() >= MAX_BLOCK {
            let block = Arc::make_mut(&mut self.blocks[at]);
            let upper = block.keys.split_off(MAX_BLOCK / 2);
            let min_id = upper.iter().map(|key| key.id()).min().unwrap_or(id);
            let lower_last = block.last();
            self.blocks.insert(
                at + 1,
                Arc::new(KeyBlock {
                    keys: upper,
                    min_id,
                }),
            );
            if lower_last.is_some_and(|last| last < key) {
                at += 1;
            }
        }
        let block = Arc::make_mut(&mut self.blocks[at]);
        let place = block.keys.partition_point(|k| *k < key);
        block.keys.insert(place, key);
        block.min_id = block.min_id.min(id);
    }

    /// How many keys the index holds, evicted ones not yet purged included.
    #[cfg(test)]
    pub(crate) fn key_count(&self) -> usize {
        self.blocks.iter().map(|block| block.keys.len()).sum()
    }

    /// How many keys the blocks hold room for.
    #[cfg(test)]
    pub(crate) fn key_capacity(&self) -> usize {
        self.blocks.iter().map(|block| block.keys.capacity()).sum()
    }

    /// Drops the keys of lines before `first`. Blocks left small are merged with small
    /// neighbours, and each block the purge went through gives back the room it no longer needs.
    pub(crate) fn purge(&mut self, first: LineId) {
        let mut touched = false;
        for block in &mut self.blocks {
            if block.min_id < first {
                let block = Arc::make_mut(block);
                block.purge(first);
                block.fit();
                touched = true;
            }
        }
        if !touched {
            return;
        }
        let small = |block: &KeyBlock| block.keys.len() <= KeyBlock::SMALL;
        let mut blocks: Vec<Arc<KeyBlock>> = Vec::with_capacity(self.blocks.len());
        for block in self.blocks.drain(..) {
            if block.keys.is_empty() {
                continue;
            }
            match blocks.last_mut() {
                Some(last)
                    if small(last)
                        && small(&block)
                        && last.keys.len() + block.keys.len() <= MAX_BLOCK / 2 =>
                {
                    let last = Arc::make_mut(last);
                    last.keys.extend_from_slice(&block.keys);
                    last.min_id = last.min_id.min(block.min_id);
                }
                _ => blocks.push(block),
            }
        }
        self.blocks = blocks;
    }

    /// The keys as they are, without the lines before `first`, which are left out of the view
    /// even when the index still holds them (the index drops them in batches).
    pub(crate) fn view(&self, first: LineId) -> OrderView {
        OrderView::of(self.blocks.clone()).trimmed(first)
    }
}

/// An immutable view of one display order. Cheap to clone.
#[derive(Debug, Clone, Default)]
pub(crate) struct OrderView {
    blocks: Arc<[Arc<KeyBlock>]>,
    /// The position of each block's first key.
    starts: Arc<[usize]>,
    len: usize,
}

impl OrderView {
    fn of(blocks: Vec<Arc<KeyBlock>>) -> Self {
        let mut starts = Vec::with_capacity(blocks.len());
        let mut len = 0;
        for block in &blocks {
            starts.push(len);
            len += block.keys.len();
        }
        OrderView {
            blocks: blocks.into(),
            starts: starts.into(),
            len,
        }
    }

    #[cfg(test)]
    pub(crate) fn len(&self) -> usize {
        self.len
    }

    /// The same view without the keys of lines before `first`. Blocks with none keep being
    /// shared.
    pub(crate) fn trimmed(&self, first: LineId) -> OrderView {
        if self.blocks.iter().all(|block| block.min_id >= first) {
            return self.clone();
        }
        let blocks = self
            .blocks
            .iter()
            .filter_map(|block| {
                if block.min_id >= first {
                    return Some(block.clone());
                }
                let mut copy = KeyBlock::clone(block);
                copy.purge(first);
                (!copy.keys.is_empty()).then(|| Arc::new(copy))
            })
            .collect();
        OrderView::of(blocks)
    }

    /// The key at display position `ix`.
    pub(crate) fn at(&self, ix: usize) -> Option<LineKey> {
        if ix >= self.len {
            return None;
        }
        let block = self.starts.partition_point(|start| *start <= ix) - 1;
        self.blocks[block]
            .keys
            .get(ix - self.starts[block])
            .copied()
    }

    /// How many keys sort before `key`: where it is, or would be.
    pub(crate) fn position(&self, key: LineKey) -> usize {
        let block = self
            .blocks
            .partition_point(|block| block.last().is_some_and(|last| last < key));
        match self.blocks.get(block) {
            None => self.len,
            Some(b) => self.starts[block] + b.keys.partition_point(|k| *k < key),
        }
    }

    /// The position of `key`, if the view holds it.
    pub(crate) fn index_of(&self, key: LineKey) -> Option<usize> {
        let at = self.position(key);
        (self.at(at) == Some(key)).then_some(at)
    }

    /// The blocks holding positions `from..to`: from the one holding `from` to the one holding
    /// the last position before `to`. Empty for an empty range.
    fn block_span(&self, from: usize, to: usize) -> std::ops::Range<usize> {
        let to = to.min(self.len);
        if from >= to {
            return 0..0;
        }
        let first = self.starts.partition_point(|start| *start <= from) - 1;
        first..self.starts.partition_point(|start| *start < to)
    }

    /// The keys at positions `from..to`.
    pub(crate) fn keys(&self, from: usize, to: usize) -> impl Iterator<Item = LineKey> + '_ {
        let to = to.min(self.len);
        let from = from.min(to);
        let span = self.block_span(from, to);
        self.blocks[span.clone()]
            .iter()
            .zip(span)
            .flat_map(move |(block, b)| {
                let start = self.starts[b];
                let lo = from.saturating_sub(start);
                let hi = to.saturating_sub(start).min(block.keys.len());
                block.keys[lo.min(hi)..hi].iter().copied()
            })
    }
}

/// One step of changing a list of rows into another, applied in order: each step's position is
/// in the list as the steps before it left it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RowEdit {
    /// `count` rows leave, starting at `at`.
    Remove { at: usize, count: usize },
    /// `count` rows arrive, starting at `at`.
    Insert { at: usize, count: usize },
}

/// The steps that turn the sorted `old` keys into the sorted `new`, which start at row `base`.
pub fn diff_rows(old: &[LineKey], new: &[LineKey], base: usize) -> Vec<RowEdit> {
    let mut edits: Vec<RowEdit> = Vec::new();
    let (mut i, mut j, mut at) = (0, 0, base);
    while i < old.len() || j < new.len() {
        let (removed, inserted) = match (old.get(i), new.get(j)) {
            (Some(o), Some(n)) if o == n => {
                i += 1;
                j += 1;
                at += 1;
                continue;
            }
            (Some(o), Some(n)) if o < n => (true, false),
            (Some(_), None) => (true, false),
            _ => (false, true),
        };
        if removed {
            let count = old[i..]
                .iter()
                .take_while(|o| new.get(j).is_none_or(|n| *o < n))
                .count();
            i += count;
            edits.push(RowEdit::Remove { at, count });
        } else if inserted {
            let count = new[j..]
                .iter()
                .take_while(|n| old.get(i).is_none_or(|o| *n < o))
                .count();
            j += count;
            edits.push(RowEdit::Insert { at, count });
            at += count;
        }
    }
    edits
}

/// Inserts the sorted `new` keys into the sorted `keys`, in one pass when some of them go before
/// the last, and by appending when none do.
pub(crate) fn merge_keys(keys: &mut VecDeque<LineKey>, new: &mut Vec<LineKey>) {
    if new.is_empty() {
        return;
    }
    new.sort_unstable();
    if keys.back().is_none_or(|back| *back < new[0]) {
        keys.extend(new.drain(..));
        return;
    }
    let mut merged = VecDeque::with_capacity(keys.len() + new.len());
    let mut old = std::mem::take(keys).into_iter().peekable();
    let mut new = new.drain(..).peekable();
    loop {
        let take_old = match (old.peek(), new.peek()) {
            (Some(o), Some(n)) => o < n,
            (Some(_), None) => true,
            (None, Some(_)) => false,
            (None, None) => break,
        };
        merged.extend(if take_old { old.next() } else { new.next() });
    }
    *keys = merged;
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(high: u64, id: LineId) -> LineKey {
        LineKey::for_test(high, id)
    }

    fn keys(view: &OrderView) -> Vec<LineKey> {
        view.keys(0, view.len()).collect()
    }

    #[test]
    fn a_key_sorts_by_its_order_and_holds_the_id() {
        let early = Place::new(-5, 1, 0, 0);
        let late = Place::new(5, 0, 3, 0);
        assert!(early.key(LogOrder::Merged, 9) < late.key(LogOrder::Merged, 1));
        assert!(late.key(LogOrder::Grouped, 9) < early.key(LogOrder::Grouped, 1));
        assert!(early.key(LogOrder::Merged, 1) < early.key(LogOrder::Merged, 2));
        assert_eq!(late.key(LogOrder::Grouped, 77).id(), 77);
        assert_eq!(LineKey::arrival(5).id(), 5);
    }

    #[test]
    fn inserting_keeps_the_keys_sorted_across_blocks_and_splits_full_ones() {
        let mut index = OrderIndex::default();
        // Evens first, then the odds between them: every odd lands in the middle.
        let n = 3 * MAX_BLOCK as u64;
        for i in 0..n {
            index.insert(key(i * 2, i));
        }
        for i in 0..n {
            index.insert(key(i * 2 + 1, n + i));
        }
        let view = index.view(0);
        assert_eq!(view.len(), 2 * n as usize);
        let all = keys(&view);
        assert!(all.windows(2).all(|w| w[0] < w[1]));
        assert!(index.blocks.iter().all(|b| b.keys.len() <= MAX_BLOCK));
        assert!(index.blocks.len() > 3);
        for (ix, k) in all.iter().enumerate() {
            assert_eq!(view.index_of(*k), Some(ix));
            assert_eq!(view.at(ix), Some(*k));
        }
        // A key between two others is where it would be.
        assert_eq!(view.position(key(7, 0)), 7);
        assert_eq!(view.index_of(key(7, 0)), None);
        assert_eq!(view.position(key(u64::MAX, 0)), view.len());
    }

    #[test]
    fn a_view_does_not_change_when_the_index_does() {
        let mut index = OrderIndex::default();
        for i in 0..10 {
            index.insert(key(i * 10, i));
        }
        let view = index.view(0);
        index.insert(key(5, 10));
        index.purge(5);
        assert_eq!(view.len(), 10);
        assert_eq!(index.view(0).len(), 6);
    }

    #[test]
    fn a_view_leaves_out_lines_before_the_first_without_a_purge() {
        let mut index = OrderIndex::default();
        // Ids 0..6 with the oldest in the middle of the order.
        for (high, id) in [(1, 3), (2, 0), (3, 4), (4, 1), (5, 5), (6, 2)] {
            index.insert(key(high, id));
        }
        let view = index.view(3);
        let ids: Vec<_> = keys(&view).iter().map(|k| k.id()).collect();
        assert_eq!(ids, [3, 4, 5]);
        assert_eq!(view.len(), 3);
        index.purge(3);
        assert_eq!(index.view(3).len(), 3);
    }

    #[test]
    fn keys_can_be_read_from_the_middle_of_a_view() {
        let mut index = OrderIndex::default();
        for i in 0..(2 * MAX_BLOCK as u64 + 10) {
            index.insert(key(i, i));
        }
        let view = index.view(0);
        let from = MAX_BLOCK - 3;
        let got: Vec<_> = view.keys(from, from + 8).map(|k| k.id()).collect();
        assert_eq!(got, (from as u64..from as u64 + 8).collect::<Vec<_>>());
        assert_eq!(view.keys(5, 5).count(), 0);
        assert_eq!(view.keys(view.len() + 3, view.len() + 9).count(), 0);
    }

    // Every line carries a place: its size is part of what the byte budget counts per line.
    #[test]
    fn a_place_stays_small() {
        assert_eq!(std::mem::size_of::<Place>(), 16);
    }

    #[test]
    fn a_range_visits_only_the_blocks_it_covers() {
        let mut index = OrderIndex::default();
        let n = 6 * MAX_BLOCK as u64;
        for i in 0..n {
            index.insert(key(i, i));
        }
        let view = index.view(0);
        assert!(view.blocks.len() >= 6);
        let at = |ix: usize| view.starts.partition_point(|s| *s <= ix) - 1;
        // A small range inside one block, and one across two, stop at the block holding `to`.
        assert_eq!(view.block_span(10, 20), 0..1);
        let edge = view.starts[1];
        assert_eq!(view.block_span(edge - 2, edge + 2), 0..2);
        assert_eq!(view.block_span(edge - 2, edge), 0..1);
        assert_eq!(view.block_span(edge, edge + 1), 1..2);
        assert_eq!(view.block_span(5, 5), 0..0);
        assert_eq!(view.block_span(0, view.len() + 10), 0..view.blocks.len());
        assert_eq!(view.block_span(view.len() + 1, view.len() + 9), 0..0);
        let last = view.len() - 1;
        assert_eq!(view.block_span(last, last + 1), at(last)..view.blocks.len());
        assert_eq!(view.keys(edge - 2, edge + 2).count(), 4);
    }

    #[test]
    fn a_continuation_stays_with_its_line_when_another_stream_has_the_same_time() {
        let mut seq = Sequencer::default();
        let a = Some(("pod-a", "app"));
        let b = Some(("pod-b", "app"));
        let places = [
            seq.place(&line(a, "2026-01-01T00:00:10Z a start")),
            seq.place(&line(b, "2026-01-01T00:00:10Z b start")),
            seq.place(&line(a, "  at frame one")),
            seq.place(&line(a, "  at frame two")),
        ];
        let mut ids: Vec<u64> = (0..4).collect();
        ids.sort_by_key(|id| places[*id as usize].key(LogOrder::Merged, *id));
        assert_eq!(ids, [0, 2, 3, 1]);
        // A next line of the stream with its own time is not a continuation.
        let next = seq.place(&line(a, "2026-01-01T00:00:10Z a next"));
        assert!(places[3].key(LogOrder::Merged, 3) < next.key(LogOrder::Merged, 4));
    }

    fn apply(old: &[u64], edits: &[RowEdit], new: &[u64]) -> Vec<u64> {
        let mut rows = old.to_vec();
        let mut fresh = new.iter().copied().filter(|n| !old.contains(n));
        for edit in edits {
            match *edit {
                RowEdit::Remove { at, count } => {
                    rows.drain(at..at + count);
                }
                RowEdit::Insert { at, count } => {
                    let added: Vec<u64> = fresh.by_ref().take(count).collect();
                    rows.splice(at..at, added);
                }
            }
        }
        rows
    }

    #[test]
    fn a_diff_turns_the_old_rows_into_the_new_in_runs() {
        let to_keys = |v: &[u64]| v.iter().map(|n| key(*n, *n)).collect::<Vec<_>>();
        let cases: [(&[u64], &[u64]); 6] = [
            (&[1, 2, 3], &[1, 2, 3]),
            (&[1, 2, 3], &[]),
            (&[], &[4, 5]),
            (&[1, 3, 5, 7], &[0, 1, 2, 3, 6, 7, 8]),
            (&[1, 2, 3, 4], &[3, 4, 9]),
            (&[2, 4, 6], &[1, 3, 5, 7]),
        ];
        for (old, new) in cases {
            let edits = diff_rows(&to_keys(old), &to_keys(new), 0);
            assert_eq!(
                apply(old, &edits, new),
                new,
                "{old:?} to {new:?}: {edits:?}"
            );
        }
        // Rows from another base shift every step.
        let edits = diff_rows(&to_keys(&[1]), &to_keys(&[1, 2]), 10);
        assert_eq!(edits, [RowEdit::Insert { at: 11, count: 1 }]);
        // A run is one step.
        let edits = diff_rows(&to_keys(&[1, 5]), &to_keys(&[1, 2, 3, 4, 5]), 0);
        assert_eq!(edits, [RowEdit::Insert { at: 1, count: 3 }]);
    }

    #[test]
    fn merging_sorted_keys_appends_or_interleaves() {
        let mut keys: VecDeque<LineKey> = [1, 3, 5].iter().map(|n| key(*n, *n)).collect();
        let mut after = vec![key(9, 9), key(7, 7)];
        merge_keys(&mut keys, &mut after);
        let ids: Vec<_> = keys.iter().map(|k| k.id()).collect();
        assert_eq!(ids, [1, 3, 5, 7, 9]);
        let mut between = vec![key(8, 8), key(2, 2), key(0, 0)];
        merge_keys(&mut keys, &mut between);
        let ids: Vec<_> = keys.iter().map(|k| k.id()).collect();
        assert_eq!(ids, [0, 1, 2, 3, 5, 7, 8, 9]);
    }

    fn line(source: Option<(&str, &str)>, raw: &str) -> LogLine {
        let mut line = LogLine::parse(raw, false);
        line.source = source.map(|(p, c)| Arc::new(super::super::line::LineSource::new(p, c)));
        line
    }

    #[test]
    fn a_sequencer_keeps_each_stream_in_order_and_numbers_pods_by_first_line() {
        let mut seq = Sequencer::default();
        let a = ("pod-b", "app");
        let first = seq.place(&line(Some(a), "2026-01-01T00:00:10Z one"));
        let none = seq.place(&line(Some(a), "no timestamp"));
        let back = seq.place(&line(Some(a), "2026-01-01T00:00:05Z earlier"));
        assert_eq!(none.time, first.time, "stays with the previous line");
        assert!(back.time < first.time, "a late line takes its own place");
        let other = seq.place(&line(
            Some(("pod-a", "app")),
            "2026-01-01T00:00:07Z other pod",
        ));
        assert!(other.time < first.time);
        assert_eq!(
            (first.pod(), other.pod()),
            (0, 1),
            "by first line, not by name"
        );
        let sidecar = seq.place(&line(Some(("pod-b", "sidecar")), "2026-01-01T00:00:11Z x"));
        assert_eq!((sidecar.pod(), sidecar.container()), (0, 1));
        assert_eq!(seq.place(&line(Some(a), "again")).container(), 0);
        // A first line without a timestamp goes where the newest line is.
        let orphan = seq.place(&line(Some(("pod-c", "app")), "no timestamp"));
        assert_eq!(orphan.time, sidecar.time);
    }

    #[test]
    fn a_replayed_line_after_a_reconnect_lands_at_its_own_timestamp() {
        let mut seq = Sequencer::default();
        let s = Some(("pod", "app"));
        let one = seq.place(&line(s, "2026-01-01T00:00:01Z one"));
        let two = seq.place(&line(s, "2026-01-01T00:00:02Z two"));
        let three = seq.place(&line(s, "2026-01-01T00:00:03Z three"));
        // The stream reconnects and sends the last two lines again.
        let again = seq.place(&line(s, "2026-01-01T00:00:02Z two"));
        let again3 = seq.place(&line(s, "2026-01-01T00:00:03Z three"));
        assert_eq!((again.time, again3.time), (two.time, three.time));
        assert!(one.time < again.time);
        // Same time: arrival order decides, through the id.
        assert!(two.key(LogOrder::Merged, 1) < again.key(LogOrder::Merged, 3));
        // A line without a timestamp follows the replayed line it came after.
        let tail = seq.place(&line(s, "continued"));
        assert_eq!(tail.time, three.time);
    }

    #[test]
    fn a_future_dated_line_does_not_pin_the_lines_after_it() {
        let mut seq = Sequencer::default();
        let s = Some(("pod", "app"));
        let before = seq.place(&line(s, "2026-01-01T00:00:01Z before"));
        let future = seq.place(&line(s, "2999-01-01T00:00:00Z future"));
        let after = seq.place(&line(s, "2026-01-01T00:00:02Z after"));
        assert_eq!(future.time, before.time, "treated as having no timestamp");
        assert!(after.time > before.time && after.time < i64::MAX / 2);
        assert_eq!(seq.newest, after.time);
    }

    // #1001: a continuation more than 65,535 lines after the line it follows still keeps with
    // it, ahead of another stream's line with the same time that came in between.
    #[test]
    fn a_far_continuation_stays_with_its_line() {
        let mut seq = Sequencer::default();
        let a = Some(("pod-a", "app"));
        let start = seq.place(&line(a, "2026-01-01T00:00:10Z a start"));
        let other = seq.place(&line(Some(("pod-b", "app")), "2026-01-01T00:00:10Z b"));
        let far = 70_000u64;
        let mut last = start;
        for _ in 2..=far {
            last = seq.place(&line(a, "  at frame"));
        }
        assert_eq!(last.lead(), far);
        assert!(start.key(LogOrder::Merged, 0) < last.key(LogOrder::Merged, far));
        assert!(last.key(LogOrder::Merged, far) < other.key(LogOrder::Merged, 1));
        // Past the most a lead holds, it saturates rather than wraps.
        let place = Place::new(0, u32::MAX, 300, u64::MAX);
        assert_eq!(
            (place.pod(), place.container(), place.lead()),
            (MAX_POD, 300, MAX_LEAD)
        );
        // Every container of a pod keeps its own block.
        let grouped = |container| Place::new(0, 7, container, 0).key(LogOrder::Grouped, 0);
        assert!(grouped(256) < grouped(257) && grouped(257) < grouped(u16::MAX));
        assert!(MAX_LEAD > u64::from(*crate::settings::LOG_BUFFER_LINES_RANGE.end()));
    }

    // #997: a stream's slot goes once it is no longer read and none of its lines is left; a pod's
    // goes with its last stream, and a new pod never takes the number of an old one.
    #[test]
    fn slots_of_departed_streams_go_with_their_lines() {
        let mut seq = Sequencer::default();
        for n in 0..100u64 {
            let pod = format!("pod-{n}");
            seq.place(&line(Some((&pod, "app")), "2026-01-01T00:00:10Z x"));
            seq.place(&line(Some((&pod, "sidecar")), "2026-01-01T00:00:10Z x"));
        }
        assert_eq!(seq.slots(), (200, 100));
        // Nothing is read any more but pod-99; lines before 150 are gone.
        seq.set_live(|label| label.starts_with("pod-99/"));
        seq.reclaim(150);
        // pod-75 to pod-99 keep a line (ids 150..200).
        assert_eq!(seq.slots(), (50, 25));
        // pod-99 is still read: it keeps its slots after its lines go.
        seq.reclaim(1_000);
        assert_eq!(seq.slots(), (2, 1));
        let kept = seq.place(&line(Some(("pod-99", "app")), "2026-01-01T00:00:11Z x"));
        assert_eq!((kept.pod(), kept.container()), (99, 0));
        let new = seq.place(&line(Some(("pod-0", "app")), "2026-01-01T00:00:11Z x"));
        assert_eq!(
            (new.pod(), new.container()),
            (100, 0),
            "a number is never reused"
        );
    }

    // #1001: a purge that leaves few keys gives their room back, wherever they were.
    #[test]
    fn a_purge_gives_back_the_room_of_the_keys_it_drops() {
        let mut index = OrderIndex::default();
        let n = 100_000u64;
        // Interleaved: every hundredth key outlives the purge, spread over every block.
        for i in 0..n {
            let survivor = i % 100 == 0;
            let id = if survivor { n + i } else { i };
            index.insert(key(i, id));
        }
        index.purge(n);
        let left = index.key_count();
        assert_eq!(left, 1_000);
        assert!(
            index.key_capacity() <= 4 * MAX_BLOCK,
            "{} keys of room for {left} keys",
            index.key_capacity()
        );
        let all = keys(&index.view(0));
        assert_eq!(all.len(), left);
        assert!(all.windows(2).all(|w| w[0] < w[1]));
        // Mid-order inserts into full blocks never leave a block holding room for more than
        // twice its keys.
        let mut index = OrderIndex::default();
        for i in 0..4 * MAX_BLOCK as u64 {
            index.insert(key(i * 2, i));
        }
        for i in 0..4 * MAX_BLOCK as u64 {
            index.insert(key(i * 2 + 1, i));
        }
        assert!(
            index
                .blocks
                .iter()
                .all(|b| b.keys.capacity() <= 2 * b.keys.len().max(MAX_BLOCK / 2))
        );
    }
}
