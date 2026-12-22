//! What the Recordings screen says a recording did not capture (ADR-0018), as plain data: rows
//! lost, a starred recording at its size limit, pods left out, events or usage that could not be
//! read, and the failing workloads automatic recording left out. "No events" is said only when
//! Flint read the events and none matched.

use flint_core::display::ClusterNames;
use flint_core::recordings::{
    AutoRecordings, MAX_AUTO_FOR, MAX_AUTO_JOBS, MAX_AUTO_PODS, MAX_AUTO_RECORDINGS, Missed,
    NotRecorded, RecordingSummary, RecordingTarget, RunningRecording, TrackReads, Unrecorded,
};
use jiff::Timestamp;
use jiff::tz::TimeZone;

use super::log_model::thousands;
use super::recordings_model::{clock, shown_name, target_label};
use super::registry::RecordUnrecorded;

/// The state of a starred recording that reached its size limit while it runs.
pub const FULL: &str = "Full: no longer recording";
pub const NO_EVENTS: &str = "No events";
/// None are stored, but part of the stretch was not read, or not kept: there may have been some.
pub const NO_EVENTS_KEPT: &str = "No events recorded";
pub const NO_SAMPLES: &str = "No samples";
pub const NO_SAMPLES_KEPT: &str = "No samples recorded";

/// Most failing workloads the screen names; the rest are counted.
pub const MAX_NAMED: usize = 50;

/// "1 row", "1,234 rows".
fn counted(n: u64, one: &str, many: &str) -> String {
    format!("{} {}", thousands(n), if n == 1 { one } else { many })
}

/// What a row and the header say is missing: "Capture incomplete: 12 rows lost".
pub fn incomplete_text(summary: &RecordingSummary) -> Option<String> {
    let missing = &summary.uncaptured;
    let mut parts = Vec::new();
    if missing.dropped_rows > 0 {
        let rows = counted(missing.dropped_rows, "row", "rows");
        parts.push(format!("{rows} lost"));
    }
    if missing.pods_left_out > 0 {
        let pods = counted(missing.pods_left_out, "pod", "pods");
        parts.push(format!("{pods} left out"));
    }
    (!parts.is_empty()).then(|| format!("Capture incomplete: {}", parts.join(", ")))
}

/// A track of a recording's timeline that is read from the cluster.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Track {
    Events,
    Usage,
}

impl Track {
    fn name(self) -> &'static str {
        match self {
            Track::Events => "Events",
            Track::Usage => "Usage",
        }
    }
}

/// Why a check did not read a track, after a colon; nothing when all that is known is that it
/// failed.
fn why(missed: Missed) -> &'static str {
    match missed {
        Missed::Denied => ": access denied",
        Missed::NotInstalled => ": metrics-server is not installed",
        Missed::TooMany => ": the namespace has more than one check reads",
        Missed::PodsDenied => ": access to its pods denied",
        Missed::PodsFailed => ": its pods could not be listed",
        Missed::WorkloadDenied => ": access to the workload denied",
        Missed::WorkloadFailed => ": the workload could not be read",
        Missed::Failed => "",
    }
}

fn never_read(track: Track, reads: &TrackReads) -> String {
    let missed = reads.last_missed.map_or(Missed::Failed, |(why, _)| why);
    let verb = match missed {
        Missed::TooMany => "could not all be read",
        _ => "could not be read",
    };
    format!("{} {verb}{}", track.name(), why(missed))
}

/// What the Events track says when the stretch shown has none. `whole` says every moment of the
/// stretch was read and kept: only then were there none.
pub fn no_events_text(summary: &RecordingSummary, whole: bool) -> String {
    let reads = summary.uncaptured.events.as_ref();
    empty_text(Track::Events, reads, whole, NO_EVENTS, NO_EVENTS_KEPT)
}

/// What the CPU and Memory tracks say when the stretch shown has no sample.
pub fn no_samples_text(summary: &RecordingSummary, whole: bool) -> String {
    let reads = summary.uncaptured.usage.as_ref();
    empty_text(Track::Usage, reads, whole, NO_SAMPLES, NO_SAMPLES_KEPT)
}

fn empty_text(
    track: Track,
    reads: Option<&TrackReads>,
    whole: bool,
    none: &str,
    none_kept: &str,
) -> String {
    match reads {
        _ if whole => none.to_owned(),
        Some(reads) if reads.read == 0 && reads.missed > 0 => never_read(track, reads),
        _ => none_kept.to_owned(),
    }
}

/// The notes under a recording's tracks. `no_events` and `no_samples` say the stretch shown has
/// none: the track itself then says it when none could ever be read.
pub fn notes(
    summary: &RecordingSummary,
    no_events: bool,
    no_samples: bool,
    today: Timestamp,
    zone: &TimeZone,
) -> Vec<String> {
    let missing = &summary.uncaptured;
    let mut notes = Vec::new();
    if let Some(at) = missing.full_ms {
        let at = clock(at, today, zone);
        notes.push(if summary.running() {
            format!(
                "Full since {at}: it reached its size limit, and nothing after that is kept from \
                 any container, nor events or usage. Unstar it to record again in place of its \
                 oldest data."
            )
        } else {
            format!(
                "It reached its size limit at {at}: nothing after that was kept from any \
                 container, nor events or usage."
            )
        });
    }
    if missing.pods_left_out > 0 {
        notes.push(format!(
            "An automatic recording follows at most {MAX_AUTO_PODS} pods: up to {} left out at \
             once.",
            counted(missing.pods_left_out, "pod was", "pods were")
        ));
    }
    for (track, reads, empty) in [
        (Track::Events, &missing.events, no_events),
        (Track::Usage, &missing.usage, no_samples),
    ] {
        let Some(reads) = reads.as_ref().filter(|r| r.missed > 0) else {
            continue;
        };
        if reads.read == 0 && empty {
            continue;
        }
        let Some((missed, at)) = reads.last_missed else {
            continue;
        };
        let (name, why) = (track.name(), why(missed));
        notes.push(match reads.missing_since_ms.filter(|_| summary.running()) {
            Some(since) => {
                let since = clock(since, today, zone);
                format!("{name} could not all be read since {since}{why}")
            }
            None => {
                let of = thousands(reads.read + reads.missed);
                let at = clock(at, today, zone);
                format!(
                    "{name} could not all be read in {} of {of} checks, last at {at}{why}",
                    thousands(reads.missed)
                )
            }
        });
    }
    notes
}

/// The failing workloads not recorded now: those automatic recording told, but for any recorded
/// by hand since.
pub fn not_recorded<'a>(
    auto: &'a AutoRecordings,
    running: &'a [RunningRecording],
) -> impl Iterator<Item = &'a Unrecorded> {
    auto.unrecorded.iter().filter(|u| {
        !running
            .iter()
            .any(|r| r.context == u.cluster && r.namespace == u.namespace && r.target == u.target)
    })
}

/// "4 of 4 automatic recordings in use; 3 failing workloads not recorded".
pub fn auto_text(in_use: usize, left_out: usize) -> String {
    let workloads = counted(left_out as u64, "failing workload", "failing workloads");
    format!(
        "{in_use} of {MAX_AUTO_RECORDINGS} automatic recordings in use; {workloads} not recorded"
    )
}

/// A failing workload not recorded, where, and why.
pub fn not_recorded_text(left_out: &Unrecorded, names: &ClusterNames) -> String {
    let why = match &left_out.why {
        NotRecorded::AllInUse => {
            format!("all {MAX_AUTO_RECORDINGS} automatic recordings were in use")
        }
        NotRecorded::JobsInUse => {
            format!("the {MAX_AUTO_JOBS} automatic recordings for failed Jobs were in use")
        }
        NotRecorded::StartFailed(why) => format!("it could not start: {why}"),
        NotRecorded::LongestReached => format!(
            "its recording ended after {} hours, the longest",
            MAX_AUTO_FOR.as_secs() / 3600
        ),
    };
    format!(
        "{} in {} on {}: {why}",
        target_label(&left_out.target),
        left_out.namespace,
        shown_name(names, &left_out.cluster)
    )
}

/// Record for a failing workload not recorded, if it can be.
pub fn record_of(left_out: &Unrecorded) -> Option<RecordUnrecorded> {
    let (kind, name) = match &left_out.target {
        RecordingTarget::Workload { kind, name } => (kind.as_str(), name),
        RecordingTarget::Pod { name } => ("Pod", name),
        RecordingTarget::Selector { .. } => return None,
    };
    Some(RecordUnrecorded {
        cluster: left_out.cluster.clone(),
        definition: left_out.definition,
        kind: kind.to_owned(),
        namespace: left_out.namespace.clone(),
        name: name.clone(),
    })
}

#[cfg(test)]
mod tests {
    use flint_core::recordings::{RecordingId, Uncaptured};

    use super::*;

    fn summary(uncaptured: Uncaptured) -> RecordingSummary {
        RecordingSummary {
            id: RecordingId(1),
            cluster: 1,
            context: "prod".into(),
            namespace: "shop".into(),
            target: RecordingTarget::Pod { name: "p".into() },
            started_ms: 0,
            ended_ms: None,
            starred: false,
            paused: false,
            bytes: 0,
            server: None,
            object: None,
            abandoned: false,
            uncaptured,
        }
    }

    fn reads(read: u64, missed: Option<(u64, Missed)>) -> Option<TrackReads> {
        Some(TrackReads {
            read,
            missed: missed.map_or(0, |(n, _)| n),
            last_missed: missed.map(|(_, why)| (why, 60_000)),
            missing_since_ms: missed.filter(|_| read == 0).map(|_| 0),
        })
    }

    fn with_events(events: Option<TrackReads>) -> RecordingSummary {
        summary(Uncaptured {
            events,
            ..Uncaptured::default()
        })
    }

    fn with_usage(usage: Option<TrackReads>) -> RecordingSummary {
        summary(Uncaptured {
            usage,
            ..Uncaptured::default()
        })
    }

    fn noted(summary: &RecordingSummary, no_events: bool) -> Vec<String> {
        let today = Timestamp::from_millisecond(0).unwrap();
        notes(summary, no_events, true, today, &TimeZone::UTC)
    }

    #[test]
    fn no_events_is_said_only_of_a_stretch_read_whole() {
        let text = |events, whole| no_events_text(&with_events(events), whole);
        assert_eq!(text(reads(5, None), true), NO_EVENTS);
        assert_eq!(text(reads(5, None), false), NO_EVENTS_KEPT);
        assert_eq!(text(None, false), NO_EVENTS_KEPT, "an older recording");
        let missed = |why| text(reads(0, Some((5, why))), false);
        assert_eq!(
            missed(Missed::Denied),
            "Events could not be read: access denied"
        );
        assert_eq!(missed(Missed::Failed), "Events could not be read");
        assert_eq!(
            missed(Missed::PodsDenied),
            "Events could not be read: access to its pods denied"
        );
        let some = reads(4, Some((1, Missed::Failed)));
        assert_eq!(text(some, false), NO_EVENTS_KEPT);
    }

    #[test]
    fn denied_usage_is_told_from_a_missing_metrics_server() {
        let text = |usage, whole| no_samples_text(&with_usage(usage), whole);
        assert_eq!(text(reads(5, None), true), NO_SAMPLES);
        assert_eq!(text(None, false), NO_SAMPLES_KEPT, "no guess at why");
        assert_eq!(
            text(reads(0, Some((5, Missed::NotInstalled))), false),
            "Usage could not be read: metrics-server is not installed"
        );
        assert_eq!(
            text(reads(0, Some((5, Missed::Denied))), false),
            "Usage could not be read: access denied"
        );
    }

    #[test]
    fn checks_that_missed_are_noted_once() {
        let some = with_events(reads(197, Some((3, Missed::Denied))));
        assert_eq!(
            noted(&some, true),
            ["Events could not all be read in 3 of 200 checks, last at 00:01:00: access denied"]
        );
        // None ever read: the empty track says so itself, and a track with a marker is noted.
        let none = with_events(reads(0, Some((3, Missed::Denied))));
        assert!(noted(&none, true).is_empty());
        assert_eq!(
            noted(&none, false),
            ["Events could not all be read since 00:00:00: access denied"]
        );
        assert!(noted(&with_events(reads(5, None)), true).is_empty());
    }

    #[test]
    fn what_was_lost_is_counted() {
        assert_eq!(incomplete_text(&summary(Uncaptured::default())), None);
        let mut lossy = summary(Uncaptured {
            dropped_rows: 1_234,
            ..Uncaptured::default()
        });
        assert_eq!(
            incomplete_text(&lossy).as_deref(),
            Some("Capture incomplete: 1,234 rows lost")
        );
        lossy.uncaptured.dropped_rows = 1;
        lossy.uncaptured.pods_left_out = 3;
        assert_eq!(
            incomplete_text(&lossy).as_deref(),
            Some("Capture incomplete: 1 row lost, 3 pods left out")
        );
        let pods = "An automatic recording follows at most 10 pods: up to 3 pods were left out \
                    at once.";
        assert_eq!(noted(&lossy, true), [pods]);
        lossy.uncaptured.pods_left_out = 0;
        lossy.uncaptured.full_ms = Some(60_000);
        assert!(noted(&lossy, true)[0].starts_with("Full since 00:01:00"));
        lossy.ended_ms = Some(90_000);
        assert!(noted(&lossy, true)[0].starts_with("It reached its size limit at 00:01:00"));
    }

    #[test]
    fn a_workload_left_out_says_where_and_why_until_it_is_recorded() {
        let left_out = |name: &str, why| Unrecorded {
            cluster: "prod".into(),
            definition: 7,
            namespace: "shop".into(),
            target: RecordingTarget::Workload {
                kind: "Deployment".into(),
                name: name.into(),
            },
            why,
        };
        let auto = AutoRecordings {
            in_use: 4,
            unrecorded: vec![
                left_out("web", NotRecorded::AllInUse),
                left_out("api", NotRecorded::StartFailed("no room".into())),
            ],
        };
        let names = ClusterNames::default();
        let texts: Vec<_> = not_recorded(&auto, &[])
            .map(|u| not_recorded_text(u, &names))
            .collect();
        assert_eq!(
            texts,
            [
                "Deployment web in shop on prod: all 4 automatic recordings were in use",
                "Deployment api in shop on prod: it could not start: no room",
            ]
        );
        assert_eq!(
            auto_text(auto.in_use, 2),
            "4 of 4 automatic recordings in use; 2 failing workloads not recorded"
        );
        let longest = left_out("db", NotRecorded::LongestReached);
        assert!(not_recorded_text(&longest, &names).contains("after 4 hours"));
        let by_hand = RunningRecording {
            id: RecordingId(9),
            context: "prod".into(),
            server: String::new(),
            namespace: "shop".into(),
            target: auto.unrecorded[0].target.clone(),
            object: None,
            paused: None,
        };
        let left: Vec<_> = not_recorded(&auto, std::slice::from_ref(&by_hand)).collect();
        assert_eq!(left, [&auto.unrecorded[1]]);
        let record = record_of(left[0]).unwrap();
        assert_eq!((record.kind.as_str(), record.definition), ("Deployment", 7));
    }
}
