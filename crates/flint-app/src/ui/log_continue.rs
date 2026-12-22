//! A log tab that goes on from an ended one (Reconnect Logs, UP-40): how the ended tab was set up,
//! kept, and a line above the first one saying that a new session starts there. The line gives what
//! the reader needs to tell a gap from silence: when it reconnected, where the ended tab stopped,
//! and whether the pod is still the same one.
//!
//! The selection, the scroll position and a pause stay with the ended tab: they are about its lines.
// module-tests: log_continue_tests.rs

use flint_core::handle::ReadOn;
use flint_core::logs::LogOrder;
use flint_core::{CoreHandle, LogRange, LogSnapshot};
use gpui_kit::base::TestSupportExt as _;
use gpui_kit::component::Theme;
use gpui_kit::*;
use jiff::Timestamp;
use jiff::tz::TimeZone;

use super::{LevelChoice, LogRequest, LogView};
use crate::ui::dock::DockItem as _;

/// How many of the newest lines are looked at for one with a time.
const LAST_LINES: usize = 100;

/// How a tab is set up: what Reconnect keeps.
#[derive(Debug, Clone, PartialEq)]
struct Setup {
    range: LogRange,
    timestamps: bool,
    sources: bool,
    grouped: bool,
    wrap: bool,
    search: String,
    regex: bool,
    matching_only: bool,
    levels: LevelChoice,
    context: usize,
    /// The Exclude field: whether it is open, and its text.
    exclude: (bool, String),
}

/// What an ended tab hands to the one that goes on from it.
#[derive(Debug, Clone)]
pub(in crate::ui) struct Continuation {
    setup: Setup,
    since: Since,
}

/// Where the ended tab stopped.
#[derive(Debug, Clone, PartialEq)]
pub(super) struct Since {
    /// When it was reconnected.
    at: Timestamp,
    /// The time of its newest line, if one has a time.
    last: Option<Timestamp>,
    /// Its pod: `None` for a workload, or while it was never looked up; `Some(None)` when its uid
    /// could not be read.
    pod: Option<Option<String>>,
}

/// The time of the newest line of `snapshot`, in the order of time.
fn newest_time(snapshot: &LogSnapshot) -> Option<Timestamp> {
    let lines = match snapshot.pods {
        Some(_) => snapshot.lines.ordered(LogOrder::Merged),
        None => snapshot.lines.clone(),
    };
    let len = lines.len();
    lines
        .shown(len.saturating_sub(LAST_LINES), len)
        .filter_map(|(_, line)| line.timestamp)
        .max()
}

/// What the line above a reconnected tab's first one says. `first` is the time of the session's
/// first line, `None` while there is none, it has no time, or it left the buffer; `pod` is the uid
/// of the pod it reads, as [`Since::pod`].
fn words(
    since: &Since,
    first: Option<Timestamp>,
    pod: Option<Option<&str>>,
    tz: &TimeZone,
) -> String {
    let today = since.at.to_zoned(tz.clone()).date();
    let time = |at: Timestamp| {
        let at = at.to_zoned(tz.clone());
        match at.date() == today {
            true => at.strftime("%H:%M:%S").to_string(),
            false => at.strftime("%Y-%m-%d %H:%M:%S").to_string(),
        }
    };
    let mut text = format!(
        "Reconnected at {}: a new session starts here.",
        time(since.at)
    );
    match (&since.pod, pod) {
        (Some(Some(was)), Some(Some(now))) if was == now => {}
        (Some(Some(_)), Some(Some(_))) => {
            text.push_str(&format!(" {NEW_POD}"));
        }
        (Some(_), Some(_)) => {
            text.push_str(&format!(" {UNSURE_POD}"));
        }
        // Not looked up yet, or a workload, whose lines name their pods.
        _ => {}
    }
    if let Some(last) = since.last {
        let last_said = format!("The last line of the ended tab is from {}", time(last));
        match first {
            Some(first) if first <= last => {
                text.push_str(&format!(" {last_said}; this session starts before it."));
            }
            _ => text.push_str(&format!(" {last_said}: {MAY_MISS}")),
        }
    }
    text
}

/// What makes a reconnected tab's line worth a notice too: another pod, one that could not be told,
/// or lines that may be missing.
const NEW_POD: &str = "The pod was replaced: these lines are from the new pod.";
const UNSURE_POD: &str = "Flint could not check that it is still the same pod.";
const MAY_MISS: &str = "lines logged after it may be missing here.";

fn needs_saying(text: &str) -> bool {
    [NEW_POD, UNSURE_POD, MAY_MISS]
        .iter()
        .any(|said| text.contains(said))
}

impl LogView {
    /// What the tab that goes on from this one takes over.
    ///
    /// A tab that itself goes on from one, and ended before it read a line or knew its pod, passes on
    /// where that one stopped: the gap and the pod are then still those of the first.
    pub(in crate::ui) fn continuation(&self) -> Continuation {
        let before = self.continues.as_ref();
        let known = |pod: &Option<Option<String>>| matches!(pod, Some(Some(_)));
        let pod = self.session.pod_uid().map(|uid| uid.map(str::to_owned));
        let pod = match before {
            Some(before) if !known(&pod) && before.pod.is_some() => before.pod.clone(),
            _ => pod,
        };
        Continuation {
            setup: self.setup(),
            since: Since {
                at: Timestamp::now(),
                last: newest_time(&self.snapshot).or(before.and_then(|since| since.last)),
                pod,
            },
        }
    }

    fn setup(&self) -> Setup {
        Setup {
            range: self.range,
            timestamps: self.timestamps,
            sources: self.sources,
            grouped: self.grouped,
            wrap: self.wrap,
            search: self.query.text.clone(),
            regex: self.regex,
            matching_only: self.matching_only,
            levels: self.levels,
            context: self.context,
            exclude: self.exclude.field(),
        }
    }

    /// The tab for `request` that goes on from an ended one, set up as it was. It reads only while
    /// the context is still on the whole definition `read_on` names.
    pub(in crate::ui) fn continued(
        core: CoreHandle,
        request: LogRequest,
        read_on: ReadOn,
        from: Continuation,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let Continuation { setup, since } = from;
        let session = core.open_logs_read(
            &request.cluster,
            read_on,
            request.subject.clone(),
            setup.range.apply(request.options()),
        );
        let mut view = Self::with_session(core, session, request, window, cx);
        view.continues = Some(since);
        view.set_up(setup, window, cx);
        view
    }

    fn set_up(&mut self, setup: Setup, window: &mut Window, cx: &mut Context<Self>) {
        self.range = setup.range;
        self.timestamps = setup.timestamps;
        self.sources = setup.sources;
        self.grouped = setup.grouped;
        self.wrap = setup.wrap;
        self.regex = setup.regex;
        self.matching_only = setup.matching_only;
        self.levels = setup.levels;
        self.context = setup.context;
        self.search_input.update(cx, |input, cx| {
            input.set_value(setup.search.clone(), window, cx)
        });
        self.set_query(setup.search, cx);
        self.set_exclude_field(setup.exclude, window, cx);
        // Before the first lines come, so none the filter hides is ever shown.
        self.restart_filter_empty();
    }

    /// What the line above the first one says, in a tab that goes on from an ended one.
    pub(in crate::ui) fn continued_text(&self) -> Option<String> {
        let since = self.continues.as_ref()?;
        // Line 0 is the session's first; once it left the buffer, the first one held says nothing
        // of where the session started.
        let first = self
            .snapshot
            .lines
            .get(0)
            .and_then(|line| line.timestamp)
            .filter(|_| !self.is_workload());
        let mut text = words(since, first, self.session.pod_uid(), &self.tz);
        // What a workload's tab does not read is no silence either.
        if let Some(gap) = self.tab_gap() {
            text.push_str(&format!(" Not everything is read: {gap}."));
        }
        Some(text)
    }

    /// [`Self::continued_text`] for the notice line, while the reader is past the line it stands on.
    pub(super) fn continued_notice(&self) -> Option<String> {
        let past = self.row_count() > 0 && self.list.logical_scroll_top().item_ix > 0;
        self.continued_text()
            .filter(|text| past && needs_saying(text))
    }

    /// Measures the first row again when it, or the line above it, changed since the last frame.
    pub(super) fn measure_continued(&mut self) {
        let Some(text) = self.continued_text() else {
            return;
        };
        let now = Some((self.row_id(0), text));
        if self.continued_drawn != now {
            self.continued_drawn = now;
            if self.list.item_count() > 0 {
                self.list.remeasure_items(0..1);
            }
        }
    }

    /// The line above the first one.
    pub(super) fn render_continued(&self, theme: &Theme) -> Option<impl IntoElement + use<>> {
        self.continued_text().map(|text| {
            div()
                .id("log-continued")
                .w_full()
                .flex_none()
                .px_2()
                .py_1()
                .border_b_1()
                .border_color(theme.border)
                .text_xs()
                .text_color(theme.muted_foreground)
                .role(Role::Label)
                .aria_label(text.clone())
                .child(text)
                .test_support()
        })
    }
}

#[cfg(test)]
mod tests {
    // Not `*`, which brings GPUI's own `test` attribute.
    use super::{Since, TimeZone, Timestamp, words};

    fn at(time: &str) -> Timestamp {
        format!("2026-12-22T{time}Z").parse().unwrap()
    }

    fn since(last: Option<&str>, pod: Option<Option<&str>>) -> Since {
        Since {
            at: at("14:03:05"),
            last: last.map(at),
            pod: pod.map(|uid| uid.map(str::to_owned)),
        }
    }

    // covers UP-40: a gap between the ended tab and the new session is said, and lines the new one
    // reads again are not called missing.
    #[test]
    fn the_line_tells_a_gap_from_silence() {
        let said = |last, first: Option<&str>| {
            words(&since(last, None), first.map(at), None, &TimeZone::UTC)
        };
        let start = "Reconnected at 14:03:05: a new session starts here.";
        assert_eq!(said(None, Some("14:00:00")), start);
        let gap = format!(
            "{start} The last line of the ended tab is from 13:50:10: lines logged after it may \
             be missing here."
        );
        assert_eq!(said(Some("13:50:10"), Some("13:58:00")), gap);
        // Nothing read yet, or the first line left the buffer.
        assert_eq!(said(Some("13:50:10"), None), gap);
        assert_eq!(
            said(Some("13:50:10"), Some("13:40:00")),
            format!(
                "{start} The last line of the ended tab is from 13:50:10; this session starts \
                 before it."
            )
        );
        let earlier = Since {
            last: Some("2026-12-21T23:00:00Z".parse().unwrap()),
            ..since(None, None)
        };
        let text = words(&earlier, None, None, &TimeZone::UTC);
        assert!(text.contains("from 2026-12-21 23:00:00"), "{text}");
    }

    // covers UP-40: another pod under the same name is named as such, and one that could not be
    // told apart is not taken for the same.
    #[test]
    fn the_line_names_a_replaced_pod() {
        let said = |was, now| words(&since(None, was), None, now, &TimeZone::UTC);
        let replaced = "The pod was replaced: these lines are from the new pod.";
        let unsure = "Flint could not check that it is still the same pod.";
        assert!(said(Some(Some("a")), Some(Some("b"))).ends_with(replaced));
        for (was, now) in [(Some(None), Some(Some("b"))), (Some(Some("a")), Some(None))] {
            assert!(said(was, now).ends_with(unsure), "{was:?} {now:?}");
        }
        for (was, now) in [
            (Some(Some("a")), Some(Some("a"))),
            (Some(Some("a")), None),
            (None, None),
        ] {
            let text = said(was, now);
            assert!(!text.contains("pod"), "{text}");
        }
    }
}
