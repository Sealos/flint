//! How far back a log tab reads: the choice behind a range menu, and the [`LogOptions`] it
//! opens a session with.

use k8s_openapi::jiff::Timestamp;

use super::session::{LogOptions, LogSince};

/// How much of a log a session asks for first. Changing it means opening a new session.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
pub enum LogRange {
    /// As many lines as the buffer holds.
    #[default]
    Buffer,
    /// The newest this many lines (per container in a workload session): `tailLines`.
    Tail(i64),
    /// The last this many seconds: `sinceSeconds`.
    Last(i64),
    /// From this time on: `sinceTime`.
    Since(Timestamp),
}

impl LogRange {
    /// What a range menu offers, in order.
    pub const PRESETS: [LogRange; 6] = [
        LogRange::Buffer,
        LogRange::Tail(100),
        LogRange::Tail(1_000),
        LogRange::Last(5 * 60),
        LogRange::Last(60 * 60),
        LogRange::Last(24 * 60 * 60),
    ];

    /// `options` asking for this range: its tail and start replace whatever `options` had.
    pub fn apply(self, options: LogOptions) -> LogOptions {
        let (tail_lines, since) = match self {
            LogRange::Buffer => (None, None),
            LogRange::Tail(n) => (Some(n), None),
            LogRange::Last(seconds) => (None, Some(LogSince::Seconds(seconds))),
            LogRange::Since(at) => (None, Some(LogSince::Time(at))),
        };
        LogOptions {
            tail_lines,
            since,
            ..options
        }
    }

    /// Whether the server accepts it: `sinceSeconds` and `tailLines` must be above zero.
    pub fn is_valid(self) -> bool {
        match self {
            LogRange::Buffer | LogRange::Since(_) => true,
            LogRange::Tail(n) | LogRange::Last(n) => n > 0,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_range_sets_the_tail_and_the_start_and_keeps_the_rest() {
        let base = LogOptions {
            follow: false,
            previous: true,
            tail_lines: Some(7),
            since: Some(LogSince::Seconds(9)),
            buffer_share: 2,
        };
        let at: Timestamp = "2024-05-01T12:00:00Z".parse().unwrap();
        let of = |range: LogRange| range.apply(base.clone());
        let buffer = of(LogRange::Buffer);
        assert_eq!((buffer.tail_lines, buffer.since), (None, None));
        let tail = of(LogRange::Tail(100));
        assert_eq!((tail.tail_lines, tail.since), (Some(100), None));
        let last = of(LogRange::Last(3600));
        assert_eq!(
            (last.tail_lines, last.since),
            (None, Some(LogSince::Seconds(3600)))
        );
        let since = of(LogRange::Since(at));
        assert_eq!(since.since, Some(LogSince::Time(at)));
        assert!(!since.follow && since.previous, "the rest is kept");
        assert_eq!(
            LogRange::default().apply(LogOptions::default()),
            LogOptions::default()
        );
    }

    #[test]
    fn only_positive_counts_are_valid() {
        assert!(LogRange::PRESETS.iter().all(|r| r.is_valid()));
        assert!(!LogRange::Tail(0).is_valid());
        assert!(!LogRange::Last(-1).is_valid());
    }
}
