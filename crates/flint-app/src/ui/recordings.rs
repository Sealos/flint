//! The Recordings screen (ADR-0018, UP-112): the recordings by cluster, workload and time, and a
//! recording opened as a timeline. Its events and CPU and memory tracks sit above its logs on one
//! time axis; picking an event moves the logs to that moment. Every read goes to the local store
//! through the core, which asks no cluster anything: the screen works with every cluster offline.
//! Closing the screen, or another recording, drops the reads in flight.

// module-tests: recordings_tests.rs

use std::ops::Range;
use std::sync::Arc;
use std::time::Duration;

use flint_core::handle::CoreHandle;
use flint_core::recordings::{
    Contents, MAX_LISTED, MAX_READ_ROWS, RecordingId, RecordingSummary, StoredEvent,
};
use gpui_kit::base::TestSupportExt as _;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::{ActiveTheme as _, Sizable as _, StyledExt as _, Theme, h_flex, v_flex};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use jiff::Timestamp;
use jiff::tz::TimeZone;

use super::list_usage::{cpu_amount, memory_amount};
use super::recordings_model::{
    LEAD_MS, LOOKBACK_MS, LinesRead, ListRow, MAX_GAP_NOTES, TimeAxis, Timeline, bars, clock,
    event_text, gap_text, is_full, line_at, line_text, list_rows, row_label, state_text,
    target_label, time_range_text,
};
use super::registry::{
    self, ActivateRecordingItem, BackToRecordings, Bind, CloseRecordings, OpenRecording,
    RefreshRecordings, SelectNextRecordingItem, SelectPreviousRecordingItem, ShowRecordingEvent,
};

/// The key context of the screen, where Tab, the arrows, Return and Esc move through it.
pub(in crate::ui) const RECORDINGS_KEYS: &str = "Recordings";

const ROW_HEIGHT: f32 = 26.;
const LINE_HEIGHT: f32 = 18.;
const TRACK_LABEL_WIDTH: f32 = 72.;
const EVENT_TRACK_HEIGHT: f32 = 22.;
const USAGE_TRACK_HEIGHT: f32 = 44.;
const EVENT_MARK_WIDTH: f32 = 6.;
/// How often an open timeline of a recording still running is read again.
const LIVE_REFRESH: Duration = Duration::from_secs(15);

pub const TITLE: &str = "Recordings";
pub const EMPTY: &str =
    "No recordings yet. Record a workload to keep its logs, events and usage here.";
pub const NO_LINES: &str = "No log lines in this recording.";
pub const NO_EVENTS: &str = "No events";
pub const LINES_CUT: &str = "Showing the first log lines read from this moment: the rest are \
                             read when you pick a later event.";
pub const TRACKS_CUT: &str = "This recording has more events or samples than one read holds: \
                              the tracks end early.";

/// A read in flight, done, or failed with the core's reason.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Load<T> {
    Loading,
    Ready(T),
    Failed(String),
}

/// A recording opened as a timeline.
struct Opened {
    summary: RecordingSummary,
    timeline: Load<Timeline>,
    /// The log lines read, and the time they were read over.
    lines: Load<Arc<LinesRead>>,
    /// The event the keys are on.
    event_cursor: Option<usize>,
    /// The moment the logs were moved to, and the line it found.
    moment: Option<i64>,
    moment_line: Option<usize>,
    log_scroll: UniformListScrollHandle,
    /// Dropped to end the read in flight.
    read_task: Option<Task<()>>,
    lines_task: Option<Task<()>>,
    /// Reads a running recording again every [`LIVE_REFRESH`].
    _live: Option<Task<()>>,
}

pub struct RecordingsView {
    core: CoreHandle,
    focus: FocusHandle,
    list: Load<Vec<RecordingSummary>>,
    rows: Vec<ListRow>,
    /// The recording row the keys are on: an index into `rows`.
    cursor: Option<usize>,
    list_scroll: UniformListScrollHandle,
    /// A recording asked for before the list arrived.
    pending: Option<RecordingId>,
    opened: Option<Opened>,
    list_task: Option<Task<()>>,
}

impl RecordingsView {
    pub fn new(core: CoreHandle, cx: &mut Context<Self>) -> Self {
        let mut view = Self {
            core,
            focus: cx.focus_handle(),
            list: Load::Loading,
            rows: Vec::new(),
            cursor: None,
            list_scroll: UniformListScrollHandle::new(),
            pending: None,
            opened: None,
            list_task: None,
        };
        view.read_list(cx);
        view
    }

    pub fn focus_handle(&self) -> FocusHandle {
        self.focus.clone()
    }

    /// The registered actions this screen handles, for its own element and the workspace.
    pub fn bind_actions<B: Bind<Self>>(bind: B) -> B {
        bind.bind::<RefreshRecordings>(|view, _, _, cx| view.refresh(cx))
            .bind::<BackToRecordings>(|view, _, window, cx| {
                if !view.back(cx) {
                    window.dispatch_action(Box::new(CloseRecordings), cx);
                }
            })
            .bind::<ShowRecordingEvent>(|view, action, _, cx| view.show_event(action.index, cx))
            .bind::<SelectNextRecordingItem>(|view, _, _, cx| view.step(1, cx))
            .bind::<SelectPreviousRecordingItem>(|view, _, _, cx| view.step(-1, cx))
            .bind::<ActivateRecordingItem>(|view, _, _, cx| view.activate(cx))
    }

    /// The recordings as last read.
    #[cfg(test)]
    pub fn recordings(&self) -> &Load<Vec<RecordingSummary>> {
        &self.list
    }

    /// The recording open as a timeline.
    pub fn opened_id(&self) -> Option<RecordingId> {
        self.opened.as_ref().map(|o| o.summary.id)
    }

    /// The open timeline, once read.
    #[cfg(test)]
    pub fn timeline(&self) -> Option<&Load<Timeline>> {
        self.opened.as_ref().map(|o| &o.timeline)
    }

    /// The open timeline's log lines, once read.
    #[cfg(test)]
    pub fn lines(&self) -> Option<&[flint_core::recordings::StoredLine]> {
        match &self.opened.as_ref()?.lines {
            Load::Ready(read) => Some(&read.lines),
            _ => None,
        }
    }

    /// A read of the open timeline's lines is in flight.
    #[cfg(test)]
    pub fn lines_loading(&self) -> bool {
        self.opened
            .as_ref()
            .is_some_and(|o| matches!(o.lines, Load::Loading))
    }

    /// The line the logs were moved to.
    #[cfg(test)]
    pub fn moment_line(&self) -> Option<usize> {
        self.opened.as_ref()?.moment_line
    }

    /// The recording row the keys are on.
    pub fn cursor_recording(&self) -> Option<RecordingId> {
        match self.rows.get(self.cursor?)? {
            ListRow::Recording(r) => Some(r.id),
            ListRow::Cluster(_) => None,
        }
    }

    /// The event the keys are on.
    #[cfg(test)]
    pub fn event_cursor(&self) -> Option<usize> {
        self.opened.as_ref()?.event_cursor
    }

    /// Reads the list, or the open timeline, again.
    pub fn refresh(&mut self, cx: &mut Context<Self>) {
        // The list also brings the open recording's state: still running, paused, ended.
        self.read_list(cx);
        self.read_timeline(cx);
    }

    fn read_list(&mut self, cx: &mut Context<Self>) {
        // A list already read stays on screen while it is read again.
        if !matches!(self.list, Load::Ready(_)) {
            self.list = Load::Loading;
        }
        let read = self.core.list_recordings();
        self.list_task = Some(cx.spawn(async move |this, cx| {
            let result = read.await;
            let _ = this.update(cx, |view, cx| view.set_list(result, cx));
        }));
        cx.notify();
    }

    /// Takes a read of the list: the cursor stays on its recording when it is still there.
    pub fn set_list(
        &mut self,
        result: Result<Vec<RecordingSummary>, String>,
        cx: &mut Context<Self>,
    ) {
        let kept = self.cursor_recording();
        match result {
            Ok(recordings) => {
                self.rows = list_rows(&recordings);
                if let Some(opened) = &mut self.opened
                    && let Some(now) = recordings.iter().find(|r| r.id == opened.summary.id)
                {
                    opened.summary = now.clone();
                }
                self.list = Load::Ready(recordings);
            }
            // The last list stays: say why only when there is none.
            Err(_) if matches!(self.list, Load::Ready(_)) => {}
            Err(error) => {
                self.rows.clear();
                self.list = Load::Failed(error);
            }
        }
        self.cursor = kept
            .and_then(|id| self.row_of(id))
            .or_else(|| self.recording_rows().next());
        if let Some(id) = self.pending.take() {
            self.open(id, cx);
        }
        cx.notify();
    }

    fn row_of(&self, id: RecordingId) -> Option<usize> {
        self.rows
            .iter()
            .position(|row| matches!(row, ListRow::Recording(r) if r.id == id))
    }

    fn recording_rows(&self) -> impl Iterator<Item = usize> + '_ {
        self.rows
            .iter()
            .enumerate()
            .filter(|(_, row)| matches!(row, ListRow::Recording(_)))
            .map(|(ix, _)| ix)
    }

    /// Opens recording `id` as a timeline. Asked for before the list is read, it opens once the
    /// list arrives; a recording no longer listed opens nothing.
    pub fn open(&mut self, id: RecordingId, cx: &mut Context<Self>) {
        let Load::Ready(recordings) = &self.list else {
            // Only a read on its way opens it later: a failed list waits for the next ask.
            if matches!(self.list, Load::Loading) {
                self.pending = Some(id);
            }
            return;
        };
        let Some(summary) = recordings.iter().find(|r| r.id == id).cloned() else {
            return;
        };
        self.cursor = self.row_of(id).or(self.cursor);
        self.opened = Some(Opened {
            summary,
            timeline: Load::Loading,
            lines: Load::Loading,
            event_cursor: None,
            moment: None,
            moment_line: None,
            log_scroll: UniformListScrollHandle::new(),
            read_task: None,
            lines_task: None,
            _live: None,
        });
        self.read_timeline(cx);
        self.follow_live(cx);
        cx.notify();
    }

    /// Back from a timeline to the list. `false` when no timeline was open.
    pub fn back(&mut self, cx: &mut Context<Self>) -> bool {
        if self.opened.take().is_none() {
            return false;
        }
        self.read_list(cx);
        true
    }

    /// While the open recording still runs, its timeline is read again now and then.
    fn follow_live(&mut self, cx: &mut Context<Self>) {
        let Some(opened) = &mut self.opened else {
            return;
        };
        if opened.summary.ended_ms.is_some() {
            return;
        }
        let id = opened.summary.id;
        opened._live = Some(cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor().timer(LIVE_REFRESH).await;
                // Until it ends: the list read brings its end.
                let still = this
                    .update(cx, |view, cx| {
                        let running = view
                            .opened
                            .as_ref()
                            .is_some_and(|o| o.summary.id == id && o.summary.ended_ms.is_none());
                        if running {
                            view.refresh(cx);
                        }
                        running
                    })
                    .unwrap_or(false);
                if !still {
                    break;
                }
            }
        }));
    }

    /// Reads the open recording's whole run: its events, samples and gaps, and its first lines.
    /// It reads from before the start too, where its first events can be.
    fn read_timeline(&mut self, cx: &mut Context<Self>) {
        let Some(opened) = &mut self.opened else {
            return;
        };
        let now_ms = Timestamp::now().as_millisecond();
        let axis = TimeAxis::of(&opened.summary, now_ms);
        let id = opened.summary.id;
        let read = self.core.read_recording(
            id,
            axis.from_ms.saturating_sub(LOOKBACK_MS),
            axis.to_ms + 1,
            MAX_READ_ROWS,
        );
        opened.read_task = Some(cx.spawn(async move |this, cx| {
            let result = read.await;
            let _ = this.update(cx, |view, cx| view.set_contents(id, axis, result, cx));
        }));
    }

    /// Takes a read of recording `id` over `axis`, from an hour before it. The logs keep the
    /// moment they were moved to.
    pub fn set_contents(
        &mut self,
        id: RecordingId,
        axis: TimeAxis,
        result: Result<Contents, String>,
        cx: &mut Context<Self>,
    ) {
        let Some(opened) = self.opened.as_mut().filter(|o| o.summary.id == id) else {
            return;
        };
        match result {
            Ok(mut contents) => {
                let axis = axis.reaching(&contents);
                let lines = std::mem::take(&mut contents.lines);
                opened.timeline = Load::Ready(Timeline::new(axis, contents));
                let count = opened.event_count().unwrap_or(0);
                opened.event_cursor = opened.event_cursor.filter(|ix| *ix < count);
                // A moment the logs were moved to keeps its own read of lines.
                if opened.moment.is_none() {
                    opened.lines = Load::Ready(Arc::new(LinesRead {
                        from_ms: axis.from_ms,
                        to_ms: axis.to_ms + 1,
                        full: is_full(lines.len()),
                        lines,
                    }));
                }
            }
            Err(_) if matches!(opened.timeline, Load::Ready(_)) => {}
            Err(error) => {
                opened.timeline = Load::Failed(error.clone());
                opened.lines = Load::Failed(error);
            }
        }
        cx.notify();
    }

    /// Moves the logs to the moment of event `index`. When the lines read do not hold it, it
    /// reads the minute leading up to it and the lines from it on.
    pub fn show_event(&mut self, index: usize, cx: &mut Context<Self>) {
        let Some(opened) = &mut self.opened else {
            return;
        };
        let Load::Ready(timeline) = &opened.timeline else {
            return;
        };
        let Some(event) = timeline.events.get(index) else {
            return;
        };
        let at_ms = event.at_ms;
        let axis = timeline.axis;
        opened.event_cursor = Some(index);
        opened.moment = Some(at_ms);
        let held = matches!(&opened.lines, Load::Ready(read) if read.holds(at_ms));
        if held {
            opened.lines_task = None;
            opened.place_moment(cx);
            return;
        }
        let lead_from = (at_ms - LEAD_MS).max(axis.from_ms);
        let to_ms = axis.to_ms + 1;
        let id = opened.summary.id;
        let half = MAX_READ_ROWS / 2;
        let lead = self.core.read_recording(id, lead_from, at_ms, half);
        let after = self.core.read_recording(id, at_ms, to_ms, half);
        opened.lines = Load::Loading;
        opened.lines_task = Some(cx.spawn(async move |this, cx| {
            let result = match (lead.await, after.await) {
                (Ok(lead), Ok(after)) => {
                    let lead_full = lead.lines.len() >= half;
                    let after_full = after.lines.len() >= half;
                    Ok(LinesRead::around(
                        at_ms,
                        lead_from,
                        lead.lines,
                        lead_full,
                        after.lines,
                        after_full,
                        to_ms,
                    ))
                }
                (Err(error), _) | (_, Err(error)) => Err(error),
            };
            let _ = this.update(cx, |view, cx| view.set_lines(id, result, cx));
        }));
        cx.notify();
    }

    /// Takes a read of lines of recording `id`, made to show a moment.
    pub fn set_lines(
        &mut self,
        id: RecordingId,
        result: Result<LinesRead, String>,
        cx: &mut Context<Self>,
    ) {
        let Some(opened) = self.opened.as_mut().filter(|o| o.summary.id == id) else {
            return;
        };
        match result {
            Ok(read) => {
                opened.lines = Load::Ready(Arc::new(read));
                opened.place_moment(cx);
            }
            Err(error) => opened.lines = Load::Failed(error),
        }
        cx.notify();
    }

    /// Moves the keys' place: over the recordings in the list, or the events of a timeline.
    pub fn step(&mut self, by: isize, cx: &mut Context<Self>) {
        if let Some(opened) = &mut self.opened {
            let Some(count) = opened.event_count().filter(|c| *c > 0) else {
                return;
            };
            let at = opened
                .event_cursor
                .map_or(if by > 0 { -1 } else { 0 }, |c| c as isize);
            opened.event_cursor = Some((at + by).rem_euclid(count as isize) as usize);
            cx.notify();
            return;
        }
        let rows: Vec<usize> = self.recording_rows().collect();
        if rows.is_empty() {
            return;
        }
        let at = self
            .cursor
            .and_then(|c| rows.iter().position(|r| *r == c))
            .map_or(if by > 0 { -1 } else { 0 }, |p| p as isize);
        let next = rows[(at + by).rem_euclid(rows.len() as isize) as usize];
        self.cursor = Some(next);
        self.list_scroll
            .scroll_to_item(next, ScrollStrategy::Nearest);
        cx.notify();
    }

    /// Return: opens the recording the keys are on, or moves the logs to their event.
    pub fn activate(&mut self, cx: &mut Context<Self>) {
        if let Some(opened) = &self.opened {
            if let Some(ix) = opened.event_cursor {
                self.show_event(ix, cx);
            }
            return;
        }
        if let Some(id) = self.cursor_recording() {
            self.open(id, cx);
        }
    }

    fn message(id: &'static str, text: String, theme: &Theme) -> AnyElement {
        div()
            .id(id)
            .p_3()
            .text_sm()
            .text_color(theme.muted_foreground)
            .aria_label(text.clone())
            .child(text)
            .test_support()
            .into_any_element()
    }

    fn render_rows(
        &mut self,
        range: Range<usize>,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) -> Vec<AnyElement> {
        let theme = cx.theme().clone();
        let zone = TimeZone::system();
        let today = Timestamp::now();
        range
            .filter_map(|ix| {
                let row = self.rows.get(ix)?;
                Some(match row {
                    ListRow::Cluster(name) => div()
                        .id(("recordings-cluster", ix))
                        .h(px(ROW_HEIGHT))
                        .px_3()
                        .pt_2()
                        .text_xs()
                        .font_semibold()
                        .text_color(theme.muted_foreground)
                        .aria_label(format!("Cluster {name}"))
                        .child(name.clone())
                        .test_support()
                        .into_any_element(),
                    ListRow::Recording(recording) => {
                        let cursor = self.cursor == Some(ix);
                        h_flex()
                            .id(("recording-row", ix))
                            .role(gpui_kit::accesskit::Role::Button)
                            .aria_label(row_label(recording, today, &zone))
                            .h(px(ROW_HEIGHT))
                            .px_3()
                            .gap_2()
                            .text_sm()
                            .cursor_pointer()
                            .border_1()
                            .border_color(super::theme::cursor_ring(&theme, cursor))
                            .when(cursor, |el| el.bg(theme.list_active))
                            .when(!cursor, |el| el.hover(|el| el.bg(theme.list_hover)))
                            .on_click(registry::on_click(OpenRecording { id: recording.id.0 }))
                            .children(state_text(recording).map(|state| {
                                let color = match state {
                                    "Live" => theme.success,
                                    "Paused" => theme.warning,
                                    _ => theme.muted_foreground,
                                };
                                div().flex_none().text_xs().text_color(color).child(state)
                            }))
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .truncate()
                                    .child(target_label(&recording.target)),
                            )
                            .child(
                                div()
                                    .flex_none()
                                    .text_xs()
                                    .text_color(theme.muted_foreground)
                                    .child(recording.namespace.clone()),
                            )
                            .child(
                                div()
                                    .flex_none()
                                    .text_xs()
                                    .text_color(theme.muted_foreground)
                                    .child(time_range_text(recording, today, &zone)),
                            )
                            .test_support()
                            .into_any_element()
                    }
                })
            })
            .collect()
    }

    fn render_list(&self, theme: &Theme, cx: &mut Context<Self>) -> AnyElement {
        match &self.list {
            Load::Loading => Self::message("recordings-loading", "Loading…".into(), theme),
            Load::Failed(error) => Self::message("recordings-error", error.clone(), theme),
            Load::Ready(recordings) if recordings.is_empty() => {
                Self::message("recordings-empty", EMPTY.into(), theme)
            }
            Load::Ready(_) => uniform_list(
                "recordings-rows",
                self.rows.len(),
                cx.processor(Self::render_rows),
            )
            .track_scroll(&self.list_scroll)
            .size_full()
            .into_any_element(),
        }
    }

    fn render_lines(
        &mut self,
        range: Range<usize>,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) -> Vec<AnyElement> {
        let Some(opened) = &self.opened else {
            return Vec::new();
        };
        let Load::Ready(lines) = &opened.lines else {
            return Vec::new();
        };
        let theme = cx.theme();
        let zone = TimeZone::system();
        let today = Timestamp::now();
        range
            .filter_map(|ix| {
                let line = lines.lines.get(ix)?;
                let moment = opened.moment_line == Some(ix);
                Some(
                    h_flex()
                        .id(("recording-line", ix))
                        .h(px(LINE_HEIGHT))
                        .px_2()
                        .gap_2()
                        .whitespace_nowrap()
                        .text_xs()
                        .font_family(theme.mono_font_family.clone())
                        .when(moment, |el| el.bg(theme.selection))
                        .child(
                            div()
                                .flex_none()
                                .text_color(theme.muted_foreground)
                                .child(clock(line.at_ms, today, &zone)),
                        )
                        .child(SharedString::from(line_text(line)))
                        .into_any_element(),
                )
            })
            .collect()
    }

    fn render_timeline(
        &self,
        opened: &Opened,
        theme: &Theme,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let zone = TimeZone::system();
        let today = Timestamp::now();
        let tracks = match &opened.timeline {
            Load::Loading => Self::message("recording-loading", "Loading…".into(), theme),
            Load::Failed(error) => Self::message("recording-error", error.clone(), theme),
            Load::Ready(timeline) => {
                let moment = opened.moment.map(|at| timeline.axis.fraction(at));
                let selected = opened
                    .event_cursor
                    .and_then(|ix| timeline.events.get(ix))
                    .map(event_text);
                v_flex()
                    .id("recording-tracks")
                    .flex_none()
                    .px_3()
                    .py_2()
                    .gap_1()
                    .border_b_1()
                    .border_color(theme.border)
                    .child(
                        h_flex()
                            .text_xs()
                            .text_color(theme.muted_foreground)
                            .child(div().w(px(TRACK_LABEL_WIDTH)).flex_none())
                            .child(
                                div()
                                    .flex_1()
                                    .child(clock(timeline.axis.from_ms, today, &zone)),
                            )
                            .child(div().flex_none().child(clock(
                                timeline.axis.to_ms,
                                today,
                                &zone,
                            ))),
                    )
                    .child(track(
                        "Events",
                        EVENT_TRACK_HEIGHT,
                        moment,
                        theme,
                        self.event_marks(timeline, opened.event_cursor, theme),
                    ))
                    .child(track(
                        "CPU",
                        USAGE_TRACK_HEIGHT,
                        moment,
                        theme,
                        usage_plot(
                            "recording-cpu",
                            timeline.axis,
                            &timeline.cpu,
                            cpu_amount,
                            theme.info,
                            theme,
                        ),
                    ))
                    .child(track(
                        "Memory",
                        USAGE_TRACK_HEIGHT,
                        moment,
                        theme,
                        usage_plot(
                            "recording-memory",
                            timeline.axis,
                            &timeline.memory,
                            memory_amount,
                            theme.primary,
                            theme,
                        ),
                    ))
                    .children(timeline.gaps.iter().take(MAX_GAP_NOTES).map(|gap| {
                        let to = gap
                            .to_ms
                            .map_or_else(|| "now".to_owned(), |to| clock(to, today, &zone));
                        div().text_xs().text_color(theme.warning).child(format!(
                            "{} from {} to {to}",
                            gap_text(gap),
                            clock(gap.from_ms, today, &zone)
                        ))
                    }))
                    .when(timeline.gaps.len() > MAX_GAP_NOTES, |el| {
                        let more = timeline.gaps.len() - MAX_GAP_NOTES;
                        el.child(div().text_xs().text_color(theme.warning).child(format!(
                            "and {more} more {}",
                            if more == 1 { "pause" } else { "pauses" }
                        )))
                    })
                    .when(timeline.tracks_cut, |el| {
                        el.child(div().text_xs().text_color(theme.warning).child(TRACKS_CUT))
                    })
                    .child(
                        div()
                            .id("recording-selected-event")
                            .text_xs()
                            .truncate()
                            .text_color(theme.muted_foreground)
                            .map(|el| {
                                let text = selected.unwrap_or_else(|| {
                                    if timeline.events.is_empty() {
                                        NO_EVENTS.to_owned()
                                    } else {
                                        "Pick an event to move the logs to its moment \
                                         (Tab, then Return)."
                                            .to_owned()
                                    }
                                });
                                el.aria_label(text.clone()).child(text)
                            })
                            .test_support(),
                    )
                    .test_support()
                    .into_any_element()
            }
        };
        let logs = match &opened.lines {
            Load::Loading => Self::message("recording-lines-loading", "Loading…".into(), theme),
            Load::Failed(error) => Self::message("recording-lines-error", error.clone(), theme),
            Load::Ready(read) if read.lines.is_empty() => {
                Self::message("recording-lines-empty", NO_LINES.into(), theme)
            }
            Load::Ready(read) => v_flex()
                .size_full()
                .when(read.full, |el| {
                    el.child(
                        div()
                            .px_2()
                            .text_xs()
                            .text_color(theme.muted_foreground)
                            .child(LINES_CUT),
                    )
                })
                .child(
                    uniform_list(
                        "recording-lines",
                        read.lines.len(),
                        cx.processor(Self::render_lines),
                    )
                    .track_scroll(&opened.log_scroll)
                    .flex_1()
                    .min_h_0(),
                )
                .into_any_element(),
        };
        v_flex()
            .flex_1()
            .min_h_0()
            .child(tracks)
            .child(
                div()
                    .px_3()
                    .py_1()
                    .text_xs()
                    .font_semibold()
                    .text_color(theme.muted_foreground)
                    .border_b_1()
                    .border_color(theme.border)
                    .child("Logs"),
            )
            .child(div().id("recording-logs").flex_1().min_h_0().child(logs))
            .into_any_element()
    }

    /// The events on the track, each at its moment, the one the keys are on ringed.
    fn event_marks(&self, timeline: &Timeline, cursor: Option<usize>, theme: &Theme) -> AnyElement {
        div()
            .size_full()
            .relative()
            .children(timeline.events.iter().enumerate().map(|(ix, event)| {
                event_mark(
                    ix,
                    event,
                    timeline.axis.fraction(event.at_ms),
                    cursor == Some(ix),
                    theme,
                )
            }))
            .into_any_element()
    }

    fn render_header(&self, theme: &Theme) -> AnyElement {
        let zone = TimeZone::system();
        let today = Timestamp::now();
        let (title, detail, state) = match &self.opened {
            Some(opened) => {
                let s = &opened.summary;
                (
                    target_label(&s.target),
                    format!(
                        "{} on {} · {}",
                        s.namespace,
                        s.context,
                        time_range_text(s, today, &zone)
                    ),
                    state_text(s),
                )
            }
            None => {
                let count = match &self.list {
                    Load::Ready(r) if r.len() == 1 => "1 recording".to_owned(),
                    Load::Ready(r) if r.len() >= MAX_LISTED => {
                        format!("the newest {MAX_LISTED} recordings")
                    }
                    Load::Ready(r) => format!("{} recordings", r.len()),
                    _ => String::new(),
                };
                (TITLE.to_owned(), count, None)
            }
        };
        h_flex()
            .id("recordings-header")
            .flex_none()
            .px_3()
            .py_1()
            .gap_2()
            .border_b_1()
            .border_color(theme.border)
            .when(self.opened.is_some(), |el| {
                el.child(
                    Button::new("recording-back")
                        .ghost()
                        .xsmall()
                        .label("All Recordings")
                        .tooltip("Back to the list of recordings (Esc)")
                        .on_click(registry::on_click(BackToRecordings)),
                )
            })
            .child(
                div()
                    .id("recordings-title")
                    .flex_none()
                    .font_semibold()
                    .aria_label(title.clone())
                    .child(title)
                    .test_support(),
            )
            .children(state.map(|state| {
                div()
                    .flex_none()
                    .text_xs()
                    .text_color(if state == "Live" {
                        theme.success
                    } else {
                        theme.warning
                    })
                    .child(state)
            }))
            .child(
                div()
                    .id("recordings-detail")
                    .flex_1()
                    .min_w_0()
                    .truncate()
                    .text_xs()
                    .text_color(theme.muted_foreground)
                    .aria_label(detail.clone())
                    .child(detail)
                    .test_support(),
            )
            .child(
                Button::new("recordings-refresh")
                    .ghost()
                    .xsmall()
                    .label("Refresh")
                    .tooltip("Read the recordings again from this computer's store")
                    .on_click(registry::on_click(RefreshRecordings)),
            )
            .child(
                Button::new("recordings-close")
                    .ghost()
                    .xsmall()
                    .label("Close")
                    .on_click(registry::on_click(CloseRecordings)),
            )
            .into_any_element()
    }
}

impl Opened {
    fn event_count(&self) -> Option<usize> {
        match &self.timeline {
            Load::Ready(timeline) => Some(timeline.events.len()),
            _ => None,
        }
    }

    /// Finds the moment's line in the lines read, and scrolls to it.
    fn place_moment(&mut self, cx: &mut Context<RecordingsView>) {
        let (Some(at_ms), Load::Ready(read)) = (self.moment, &self.lines) else {
            return;
        };
        self.moment_line = line_at(&read.lines, at_ms);
        if let Some(line) = self.moment_line {
            self.log_scroll.scroll_to_item(line, ScrollStrategy::Top);
        }
        cx.notify();
    }
}

/// One track: its label, then what it plots, with the moment the logs show marked across it.
fn track(
    label: &'static str,
    height: f32,
    moment: Option<f32>,
    theme: &Theme,
    plot: AnyElement,
) -> impl IntoElement {
    h_flex()
        .h(px(height))
        .child(
            div()
                .w(px(TRACK_LABEL_WIDTH))
                .flex_none()
                .text_xs()
                .text_color(theme.muted_foreground)
                .child(label),
        )
        .child(
            div()
                .flex_1()
                .min_w_0()
                .h_full()
                .relative()
                .border_b_1()
                .border_color(theme.border)
                .child(plot)
                .children(moment.map(|at| {
                    div()
                        .absolute()
                        .top_0()
                        .bottom_0()
                        .left(relative(at))
                        .w(px(1.))
                        .bg(theme.ring)
                })),
        )
}

/// A track of summed usage over the axis, as bars from the bottom, with its peak named; or a
/// note when nothing was sampled.
fn usage_plot(
    label: &'static str,
    axis: TimeAxis,
    values: &[Option<u64>],
    format: fn(u64) -> String,
    color: Hsla,
    theme: &Theme,
) -> AnyElement {
    let (bars, top) = bars(values);
    let cover = axis.slots_cover();
    if bars.iter().all(Option::is_none) {
        return div()
            .text_xs()
            .text_color(theme.muted_foreground)
            .child("No samples (is metrics-server installed?)")
            .into_any_element();
    }
    let peak = format!("peak {}", format(top));
    div()
        .id(label)
        .size_full()
        .relative()
        .aria_label(format!("{label}, {peak}"))
        .overflow_hidden()
        .child(
            // The last slot reaches past the axis's end: the bars share the events' scale.
            h_flex()
                .h_full()
                .w(relative(cover))
                .items_end()
                .children(bars.into_iter().map(|bar| {
                    div()
                        .flex_1()
                        .h(relative(bar.unwrap_or(0.)))
                        .when(bar.is_some(), |el| el.bg(color))
                })),
        )
        .child(
            div()
                .absolute()
                .top_0()
                .right_0()
                .text_xs()
                .text_color(theme.muted_foreground)
                .child(peak),
        )
        .into_any_element()
}

/// An event on its track: a mark at its moment, warnings in the warning color.
fn event_mark(
    ix: usize,
    event: &StoredEvent,
    at: f32,
    cursor: bool,
    theme: &Theme,
) -> impl IntoElement {
    let color = match event.kind {
        flint_core::recordings::EventKind::Warning => theme.warning,
        flint_core::recordings::EventKind::Normal => theme.info,
    };
    div()
        .id(("recording-event", ix))
        .role(gpui_kit::accesskit::Role::Button)
        .aria_label(event_text(event))
        .absolute()
        .top_0()
        .bottom_0()
        .left(relative(at))
        .w(px(EVENT_MARK_WIDTH))
        .ml(px(-EVENT_MARK_WIDTH / 2.))
        .rounded(px(2.))
        .bg(color)
        .cursor_pointer()
        .border_1()
        .border_color(super::theme::cursor_ring(theme, cursor))
        .on_click(registry::on_click(ShowRecordingEvent { index: ix }))
        .test_support()
}

impl Focusable for RecordingsView {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus.clone()
    }
}

impl Render for RecordingsView {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme().clone();
        let body = match &self.opened {
            Some(opened) => self.render_timeline(opened, &theme, cx),
            None => div()
                .flex_1()
                .min_h_0()
                .child(self.render_list(&theme, cx))
                .into_any_element(),
        };
        let element = v_flex()
            .id("recordings-view")
            .key_context(RECORDINGS_KEYS)
            .aria_label(TITLE)
            .track_focus(&self.focus)
            .size_full()
            .child(self.render_header(&theme))
            .child(body)
            .test_support();
        Self::bind_actions(registry::OnView::new(element, cx)).into_element()
    }
}
