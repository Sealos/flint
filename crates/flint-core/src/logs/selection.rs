//! A selection of consecutive log lines, by [`LineId`].
//!
//! Ids never change, so a selection stays on the same lines while new lines arrive. "Consecutive"
//! is in the order the lines are shown ([`LogLines::order`]): in a merged or grouped workload
//! view, the lines between the two ends in that view, whatever their ids. When the ring buffer
//! evicts the start of a selection, [`LineSelection::clamp`] shrinks it to the lines still
//! present (or drops it when all are gone), and [`LineSelection::is_cut`] says so, so the UI can
//! tell the user. Copy uses [`LineSelection::text`]; AI log analysis (#56) sends the same lines.

use std::ops::Range;

use super::buffer::LogLines;
use super::line::{LineFormat, LineId, LogLine};
use super::order::{LineKey, LogOrder};

/// A range of lines from `anchor` (where the selection started) to `head` (where it was
/// extended to, by mouse or Shift and the arrow keys). Either may be the larger.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct LineSelection {
    pub anchor: LineId,
    pub head: LineId,
}

impl LineSelection {
    /// One line.
    pub fn line(id: LineId) -> Self {
        LineSelection {
            anchor: id,
            head: id,
        }
    }

    /// From `anchor` to `head`, inclusive.
    pub fn new(anchor: LineId, head: LineId) -> Self {
        LineSelection { anchor, head }
    }

    /// Keeps the anchor and moves the head (Shift-click).
    pub fn extend_to(self, head: LineId) -> Self {
        LineSelection { head, ..self }
    }

    /// Moves the head by `delta` lines (Shift and the arrow keys), staying on lines present in
    /// `lines`.
    pub fn move_head(self, delta: i64, lines: &LogLines) -> Self {
        if lines.is_empty() {
            return self;
        }
        if lines.order() == LogOrder::Arrival {
            let head = self
                .head
                .saturating_add_signed(delta)
                .clamp(lines.first_id(), lines.end_id() - 1);
            return self.extend_to(head);
        }
        let Some(at) = lines.index_of(self.head) else {
            return self;
        };
        let to = (at as i64 + delta).clamp(0, lines.len() as i64 - 1) as usize;
        match lines.at(to) {
            Some((id, _)) => self.extend_to(id),
            None => self,
        }
    }

    /// The lowest id selected, whatever the order shown.
    pub fn start(&self) -> LineId {
        self.anchor.min(self.head)
    }

    /// The highest id selected, whatever the order shown.
    pub fn end(&self) -> LineId {
        self.anchor.max(self.head)
    }

    /// The ids of the first and the last selected line as `lines` shows them, when some of the
    /// selection is in `lines` (see [`LineSelection::clamp`] for what remains of a cut one). In
    /// arrival order, the lowest and the highest id, present or not.
    pub fn first_last(&self, lines: &LogLines) -> Option<(LineId, LineId)> {
        self.span(lines).map(|(lo, hi)| (lo.id(), hi.id()))
    }

    /// The keys of the first and the last selected line in the order of `lines`. In a display
    /// order a cut end is gone from the order, so only the ends still present count: both, or
    /// the one left, or none.
    fn span(&self, lines: &LogLines) -> Option<(LineKey, LineKey)> {
        if lines.order() == LogOrder::Arrival {
            return Some((LineKey::arrival(self.start()), LineKey::arrival(self.end())));
        }
        match (lines.key(self.anchor), lines.key(self.head)) {
            (Some(a), Some(h)) => Some((a.min(h), a.max(h))),
            (Some(k), None) | (None, Some(k)) => Some((k, k)),
            (None, None) => None,
        }
    }

    /// Lines selected, including any no longer present, counting ids: in arrival order, the
    /// ids from one end to the other.
    pub fn len(&self) -> u64 {
        self.end() - self.start() + 1
    }

    /// A selection always holds at least one line.
    pub fn is_empty(&self) -> bool {
        false
    }

    /// Whether line `id` is selected, in the order `lines` shows.
    pub fn contains(&self, id: LineId, lines: &LogLines) -> bool {
        if lines.order() == LogOrder::Arrival {
            return (self.start()..=self.end()).contains(&id);
        }
        match (self.span(lines), lines.key(id)) {
            (Some((lo, hi)), Some(key)) => (lo..=hi).contains(&key),
            _ => false,
        }
    }

    /// The positions in `lines` of the selected lines that are present.
    fn positions(&self, lines: &LogLines) -> Range<usize> {
        if lines.is_empty() {
            return 0..0;
        }
        if lines.order() == LogOrder::Arrival {
            let last = lines.end_id() - 1;
            let (start, end) = (self.start().max(lines.first_id()), self.end().min(last));
            if start > end {
                return 0..0;
            }
            return (start - lines.first_id()) as usize..(end - lines.first_id()) as usize + 1;
        }
        match self.span(lines) {
            Some((lo, hi)) => lines.position(lo)..lines.position(hi) + 1,
            None => 0..0,
        }
    }

    /// How many selected lines are in `lines`, without visiting them: what the selection hint
    /// and the copy note count, every frame if need be.
    pub fn present_len(&self, lines: &LogLines) -> u64 {
        self.positions(lines).len() as u64
    }

    /// Whether some selected lines are no longer (or not yet) in `lines`.
    pub fn is_cut(&self, lines: &LogLines) -> bool {
        !(lines.contains(self.start()) && lines.contains(self.end()))
    }

    /// The part of the selection still present in `lines`, keeping its direction; `None` when
    /// none of it is. In a display order, a selection with one end gone keeps the other end's
    /// line only: where the lost end stood among the lines shown is not known any more.
    pub fn clamp(self, lines: &LogLines) -> Option<Self> {
        if lines.order() != LogOrder::Arrival {
            return match (lines.contains(self.anchor), lines.contains(self.head)) {
                (true, true) => Some(self),
                (true, false) => Some(LineSelection::line(self.anchor)),
                (false, true) => Some(LineSelection::line(self.head)),
                (false, false) => None,
            };
        }
        let last = lines.end_id().checked_sub(1)?;
        if lines.is_empty() || self.end() < lines.first_id() || self.start() > last {
            return None;
        }
        let fit = |id: LineId| id.clamp(lines.first_id(), last);
        Some(LineSelection {
            anchor: fit(self.anchor),
            head: fit(self.head),
        })
    }

    /// Like [`LineSelection::clamp`], for `lines` that follow `previous`, the snapshot the
    /// selection was last clamped to. In a display order, where an end that left the buffer
    /// stood among the lines is known from `previous`, so what remains is every selected line
    /// still present between the two ends, not just the one end left.
    pub fn clamp_since(self, lines: &LogLines, previous: &LogLines) -> Option<Self> {
        if lines.order() == LogOrder::Arrival || previous.order() != lines.order() {
            return self.clamp(lines);
        }
        let (Some(a), Some(h)) = (previous.key(self.anchor), previous.key(self.head)) else {
            return self.clamp(lines);
        };
        let (lo, hi) = (a.min(h), a.max(h));
        let start = lines.position(lo);
        let at_hi = lines.position(hi);
        let end = at_hi + usize::from(lines.keys(at_hi, at_hi + 1).next() == Some(hi));
        if start >= end {
            return None;
        }
        let first = lines.at(start)?.0;
        let last = lines.at(end - 1)?.0;
        Some(if a <= h {
            LineSelection::new(first, last)
        } else {
            LineSelection::new(last, first)
        })
    }

    /// The selected lines present in `lines`, first shown first.
    pub fn lines<'a>(&self, lines: &'a LogLines) -> impl Iterator<Item = (LineId, &'a LogLine)> {
        let at = self.positions(lines);
        lines.shown(at.start, at.end)
    }

    /// The selected lines as shown, one per line, without redaction: what copy puts on the
    /// clipboard. `timestamps` matches the view's timestamp toggle; lines of a workload session
    /// keep their `[pod/container]` prefix ([`LineSelection::text_as`] can leave it out).
    pub fn text(&self, lines: &LogLines, timestamps: bool) -> String {
        self.text_as(
            lines,
            LineFormat {
                timestamps,
                source: true,
            },
        )
    }

    /// The selected lines as [`LogLine::display_as`] shows them with `format`, one per line,
    /// without redaction.
    pub fn text_as(&self, lines: &LogLines, format: LineFormat) -> String {
        let mut out = String::new();
        for (i, (_, line)) in self.lines(lines).enumerate() {
            if i > 0 {
                out.push('\n');
            }
            out.push_str(&line.display_as(format));
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::logs::buffer::LogBuffer;

    fn buffer(limit: usize, count: u64) -> LogBuffer {
        let mut buffer = LogBuffer::new(limit);
        for n in 0..count {
            buffer.push(LogLine::parse(
                &format!("2024-05-01T12:00:0{}Z line {n}", n % 10),
                false,
            ));
        }
        buffer
    }

    #[test]
    fn a_trim_that_removes_both_ends_keeps_the_rows_between_in_a_display_order() {
        let mut buf = LogBuffer::new(3);
        // Ids 0 and 1 sit at the two ends of the timeline, the others between.
        for (n, sec) in [1, 5, 2, 3, 4].into_iter().enumerate() {
            let mut line = LogLine::parse(&format!("2024-05-01T12:00:0{sec}Z line {n}"), false);
            line.source = Some(std::sync::Arc::new(crate::logs::LineSource::new("p", "c")));
            buf.push(line);
        }
        // The same lines before the trim: the ends are present there.
        let mut early = LogBuffer::new(10);
        for (n, sec) in [1, 5, 2, 3, 4].into_iter().enumerate() {
            let mut line = LogLine::parse(&format!("2024-05-01T12:00:0{sec}Z line {n}"), false);
            line.source = Some(std::sync::Arc::new(crate::logs::LineSource::new("p", "c")));
            early.push(line);
        }
        let before = early.view().ordered(LogOrder::Merged);
        let now = buf.view().ordered(LogOrder::Merged);
        assert_eq!(now.first_id(), 2);
        let sel = LineSelection::new(0, 1);
        // The old rule had nothing left; the rows between the ends are still there.
        assert_eq!(sel.clamp(&now), None);
        let kept = sel.clamp_since(&now, &before).expect("rows remain");
        assert_eq!(kept, LineSelection::new(2, 4));
        assert_eq!(
            kept.text(&now, false),
            "[p/c] line 2\n[p/c] line 3\n[p/c] line 4"
        );
        let reversed = LineSelection::new(1, 0).clamp_since(&now, &before);
        assert_eq!(reversed, Some(LineSelection::new(4, 2)));
    }

    // covers UP-40
    #[test]
    fn selects_and_copies_in_either_direction() {
        let lines = buffer(10, 5).view();
        let down = LineSelection::line(1).extend_to(3);
        let up = LineSelection::new(3, 1);
        assert_eq!((down.start(), down.end(), down.len()), (1, 3, 3));
        assert_eq!(down.text(&lines, false), up.text(&lines, false));
        assert_eq!(down.text(&lines, false), "line 1\nline 2\nline 3");
        assert_eq!(
            LineSelection::line(0).text(&lines, true),
            "2024-05-01T12:00:00Z line 0"
        );
        assert!(down.contains(2, &lines) && !down.contains(4, &lines));
        assert!(!down.is_empty());
    }

    // covers UP-40
    #[test]
    fn shift_arrows_stay_on_present_lines() {
        let lines = buffer(10, 5).view();
        let sel = LineSelection::line(3);
        assert_eq!(sel.move_head(1, &lines), LineSelection::new(3, 4));
        assert_eq!(sel.move_head(5, &lines), LineSelection::new(3, 4));
        assert_eq!(sel.move_head(-10, &lines), LineSelection::new(3, 0));
        let empty = LogLines::default();
        assert_eq!(sel.move_head(1, &empty), sel);
    }

    // covers UP-40
    #[test]
    fn eviction_shrinks_then_drops_the_selection() {
        let mut buf = buffer(4, 4);
        let sel = LineSelection::new(3, 1);
        assert!(!sel.is_cut(&buf.view()));
        assert_eq!(sel.clamp(&buf.view()), Some(sel));

        // Lines 0 and 1 are evicted: the selection keeps 2..=3 and its direction.
        buf.push(LogLine::parse("line 4", false));
        buf.push(LogLine::parse("line 5", false));
        let view = buf.view();
        assert!(sel.is_cut(&view));
        assert_eq!(sel.clamp(&view), Some(LineSelection::new(3, 2)));
        assert_eq!(sel.text(&view, false), "line 2\nline 3");
        assert_eq!(sel.present_len(&view), 2);

        for n in 6..10 {
            buf.push(LogLine::parse(&format!("line {n}"), false));
        }
        assert_eq!(sel.clamp(&buf.view()), None);
        assert_eq!(sel.text(&buf.view(), false), "");
        assert_eq!(sel.present_len(&buf.view()), 0);
        assert_eq!(LineSelection::line(0).clamp(&LogLines::default()), None);
    }

    // covers UP-40: the count matches the lines visited, cut at either end or not.
    #[test]
    fn present_len_counts_without_visiting_the_lines() {
        let mut buf = buffer(6, 6);
        for n in 6..9 {
            buf.push(LogLine::parse(&format!("line {n}"), false));
        }
        // Lines 3..=8 are present.
        let view = buf.view();
        for (a, h) in [
            (0, 2),
            (0, 4),
            (4, 6),
            (5, 12),
            (9, 12),
            (3, 8),
            (0, 20),
            (7, 7),
        ] {
            let sel = LineSelection::new(h, a);
            assert_eq!(
                sel.present_len(&view),
                sel.lines(&view).count() as u64,
                "{a}..={h}"
            );
        }
        assert_eq!(LineSelection::line(0).present_len(&LogLines::default()), 0);
    }

    // covers UP-45
    #[test]
    fn copy_keeps_or_drops_the_source_prefix() {
        let mut buf = LogBuffer::new(10);
        let source = std::sync::Arc::new(super::super::LineSource::new("web-1", "app"));
        for text in ["2024-05-01T12:00:00Z a", "2024-05-01T12:00:01Z b"] {
            let mut line = LogLine::parse(text, false);
            line.source = Some(source.clone());
            buf.push(line);
        }
        let view = buf.view();
        let sel = LineSelection::new(0, 1);
        assert_eq!(sel.text(&view, false), "[web-1/app] a\n[web-1/app] b");
        let bare = LineFormat {
            timestamps: true,
            source: false,
        };
        assert_eq!(
            sel.text_as(&view, bare),
            "2024-05-01T12:00:00Z a\n2024-05-01T12:00:01Z b"
        );
    }
}
