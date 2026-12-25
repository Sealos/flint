//! The Recordings screen (ADR-0018, UP-112): the recordings by cluster, workload and time, and a
//! recording opened as a timeline. Its events and CPU and memory tracks sit above its logs on one
//! time axis; picking an event moves the logs to that moment. The timeline shows a stretch of
//! the recording, the whole run at first: zooming in and moving the stretch reach every event,
//! sample and line, however many there are. Every read goes to the local store through the
//! core, which asks no cluster anything: the screen works with every cluster offline. Closing
//! the screen, or another recording, drops the reads in flight.

// module-tests: recordings_tests.rs

use std::collections::{BTreeSet, HashMap};
use std::ops::Range;
use std::sync::Arc;
use std::time::Duration;

use flint_core::cluster_sets::ClusterSet;
use flint_core::display::{ClusterNames, middle_truncate};
use flint_core::handle::CoreHandle;
use flint_core::recordings::{
    Answer, AutoRecordings, Contents, MAX_LISTED, MAX_READ_ROWS, Query, RecordingId,
    RecordingSummary, StoredEvent, StoredLine, UsageSlot,
};
use gpui_kit::base::TestSupportExt as _;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::input::{Input, InputEvent, InputState};
use gpui_kit::component::menu::{DropdownMenu as _, PopupMenuItem};
use gpui_kit::component::tooltip::Tooltip;
use gpui_kit::component::{
    ActiveTheme as _, Disableable as _, Sizable as _, StyledExt as _, Theme, h_flex, v_flex,
};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use jiff::Timestamp;
use jiff::tz::TimeZone;

use super::confirm::{self, DialogText};
use super::list_usage::{cpu_amount, memory_amount};
use super::menu_fit;
use super::recordings_list::{
    ListField, ListFilter, ListRow, PAUSED, RUNNING, STARRED, cluster_label, connections,
    full_label, list_rows,
};
use super::recordings_model::{
    LinesRead, MAX_GAP_NOTES, TimeAxis, Timeline, bars, clock, event_text, gap_text, header_detail,
    line_at, line_text, named_gaps, row_label, shown_name, shown_range, shown_state, target_label,
};
use super::recordings_uncaptured::{
    self as uncaptured, incomplete_text, no_events_text, no_samples_text,
};
use super::registry::{
    self, ActivateRecordingItem, BackToRecordings, Bind, ClearRecordingFilters, CloseRecordings,
    DeleteRecordingById, DeleteSelectedRecording, FocusRecordingFilter, JumpToNewestInRecording,
    OpenHome, OpenRecording, RefreshRecordings, SelectNextRecordingItem,
    SelectPreviousRecordingItem, SetRecordingFilter, ShowEarlierInRecording, ShowLaterInRecording,
    ShowRecordingEvent, StarRecordingById, StarSelectedRecording, StopRecordingById,
    ZoomInRecording, ZoomOutRecording,
};
use super::settings_view::{Section, ShowSettingsSection};

/// Colour of a recording's state label in both the list row and the timeline header.
pub(in crate::ui) fn state_color(state: &str, theme: &Theme) -> Hsla {
    if state.starts_with("Live") {
        theme.success
    } else if state.starts_with("Paused") || state.starts_with("Full") {
        theme.warning
    } else {
        theme.muted_foreground
    }
}

/// The key context of the screen, where Tab, the arrows, Return and Esc move through it.
pub(in crate::ui) const RECORDINGS_KEYS: &str = "Recordings";

const ROW_HEIGHT: f32 = 26.;
const LINE_HEIGHT: f32 = 18.;
const TRACK_LABEL_WIDTH: f32 = 72.;
const EVENT_TRACK_HEIGHT: f32 = 22.;
const USAGE_TRACK_HEIGHT: f32 = 44.;
const EVENT_MARK_WIDTH: f32 = 6.;
/// The most room the failing workloads not recorded take above the list; more scroll.
const AUTO_MAX_HEIGHT: f32 = 160.;
/// How often an open timeline of a recording still running is read again.
const LIVE_REFRESH: Duration = Duration::from_secs(15);
/// How often, at most, the list is read again for recordings losing rows.
const LOSS_REFRESH: Duration = Duration::from_secs(2);
/// Most lines a read around a moment takes on each side of it.
const HALF_READ: usize = MAX_READ_ROWS / 2;

pub const TITLE: &str = "Recordings";
pub const EMPTY: &str = "No recordings yet. To keep a workload's or pod's logs, events and usage \
     here, right-click it in a list and choose Record, or use Record in its detail pane or on a \
     problem on Home. Automatic recording on trouble is turned on per cluster in Settings.";
/// Said in place of the rows when the search and filters leave none.
pub const NO_MATCH: &str = "No recordings match this search and these filters.";
const FILTER_HINT: &str = "Search workload or cluster…";
/// The most of a filter's value its button shows.
const FILTER_CHARS: usize = 22;
pub const NO_LINES: &str = "No log lines in this stretch.";
pub const LINES_CUT: &str =
    "Showing the first lines of this stretch: zoom in, or pick a later event, for the rest.";
pub const LINES_CUT_BEFORE: &str =
    "Showing the newest lines of this stretch: zoom in, or pick an earlier event, for the rest.";
pub const EVENTS_CUT: &str =
    "This stretch has more events than one read holds: zoom in to see them all.";
const NOT_LISTED: &str = "it is no longer among the recordings listed";
const OTHER_ANSWER: &str = "the store answered another question";

/// A read in flight, done, or failed with the core's reason.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Load<T> {
    Loading,
    Ready(T),
    Failed(String),
}

/// One read of an open recording: its whole run, the stretch shown and what that holds.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Stretch {
    pub span: TimeAxis,
    /// The stretch shown when zoomed in; `None` shows the whole run.
    pub view: Option<TimeAxis>,
    pub timeline: Timeline,
    pub lines: LineUpdate,
    /// Whether this is a refresh of the view already shown, not a read of another stretch after
    /// zoom or pan.
    pub refresh: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LineUpdate {
    Replace(LinesRead),
    Keep,
    Tail {
        after: Option<i64>,
        last: Option<i64>,
        lines: Vec<StoredLine>,
    },
}

/// A recording opened as a timeline.
struct Opened {
    /// As the list said when the stretch shown was read: what is drawn is all of those two reads,
    /// and changes with both or not at all.
    summary: RecordingSummary,
    /// As the list said last: what the actions act on.
    latest: RecordingSummary,
    /// The whole run, once read.
    span: Option<TimeAxis>,
    /// The stretch shown when zoomed in; `None` shows the whole run.
    view: Option<TimeAxis>,
    /// The stretch asked for by a zoom or a move, until it is read: what is shown changes only
    /// once its data is here.
    asked: Option<TimeAxis>,
    /// When the older of the two reads shown was made, and why neither could be made since.
    read_ms: i64,
    unread: Option<String>,
    timeline: Load<Timeline>,
    /// The log lines read, and the time they were read over.
    lines: Load<LinesRead>,
    tail: Option<i64>,
    marks: Option<Entity<EventMarks>>,
    /// The event the keys are on, kept by what it is as the events are read again.
    event_cursor: Option<usize>,
    /// The moment the logs were moved to, and the line it found.
    moment: Option<i64>,
    moment_line: Option<usize>,
    /// The next read moves the logs to their newest line.
    to_newest: bool,
    log_scroll: UniformListScrollHandle,
    /// Dropped to end the read in flight.
    read_task: Option<Task<()>>,
    lines_task: Option<Task<()>>,
    /// Reads a running recording again every [`LIVE_REFRESH`].
    _live: Option<Task<()>>,
}

pub struct RecordingsView {
    core: CoreHandle,
    names: ClusterNames,
    focus: FocusHandle,
    list: Load<Vec<RecordingSummary>>,
    /// When the list was read, and why it could not be read since.
    read_ms: i64,
    unread: Option<String>,
    filter: ListFilter,
    /// Made at the first draw: it needs the window.
    filter_input: Option<(Entity<InputState>, Subscription)>,
    /// The field is to be emptied, or focused, at the next draw.
    clear_input: bool,
    focus_input: bool,
    /// The saved cluster sets, for their filter.
    sets: Vec<ClusterSet>,
    /// [`connections`] of the recordings listed.
    connections: HashMap<RecordingId, usize>,
    rows: Vec<ListRow>,
    /// The recording the keys are on in the list.
    cursor: Option<RecordingId>,
    list_scroll: UniformListScrollHandle,
    /// A recording asked for before the list arrived.
    pending: Option<(RecordingId, Option<i64>)>,
    /// The open timeline is read again once the list read now brings its state.
    reread: bool,
    /// Read the open recording's timeline again only if the list read now shows it changed:
    /// another recording starting or ending leaves an ended one, and its place, as they are.
    reread_if_changed: bool,
    opened: Option<Opened>,
    list_task: Option<Task<()>>,
    /// Why the last star or delete failed, shown under the header until the next one.
    failed: Option<String>,
    /// Star and delete calls on their way.
    calls: Vec<Task<()>>,
    /// How automatic recording stands, as the core last published it.
    auto: AutoRecordings,
    _follow_auto: Task<()>,
    /// Reads the list again as recordings lose rows or fill.
    _follow_losses: Task<()>,
}

impl RecordingsView {
    pub fn new(core: CoreHandle, names: ClusterNames, cx: &mut Context<Self>) -> Self {
        let mut published = core.auto_recordings();
        let auto = published.borrow_and_update().clone();
        let follow_auto = cx.spawn(async move |this, cx| {
            while published.changed().await.is_ok() {
                let now = published.borrow_and_update().clone();
                if this.update(cx, |view, cx| view.set_auto(now, cx)).is_err() {
                    break;
                }
            }
        });
        let mut losses = core.recording_losses();
        losses.mark_unchanged();
        let follow_losses = cx.spawn(async move |this, cx| {
            while losses.changed().await.is_ok() {
                losses.mark_unchanged();
                if this
                    .update(cx, |view, cx| view.refresh_running(cx))
                    .is_err()
                {
                    break;
                }
                // A full recording loses rows every second: read it now and then.
                cx.background_executor().timer(LOSS_REFRESH).await;
            }
        });
        let mut view = Self {
            core,
            names,
            focus: cx.focus_handle(),
            list: Load::Loading,
            read_ms: 0,
            unread: None,
            filter: ListFilter::default(),
            filter_input: None,
            clear_input: false,
            focus_input: false,
            sets: Vec::new(),
            connections: HashMap::new(),
            rows: Vec::new(),
            cursor: None,
            list_scroll: UniformListScrollHandle::new(),
            pending: None,
            reread: false,
            reread_if_changed: false,
            opened: None,
            list_task: None,
            failed: None,
            calls: Vec::new(),
            auto,
            _follow_auto: follow_auto,
            _follow_losses: follow_losses,
        };
        view.read_list(cx);
        view
    }

    pub fn set_names(&mut self, names: ClusterNames, cx: &mut Context<Self>) {
        if self.names != names {
            self.names = names;
            self.fill_rows();
            cx.notify();
        }
    }

    /// Takes the saved cluster sets, for the list's filter.
    pub fn set_sets(&mut self, sets: &[ClusterSet], cx: &mut Context<Self>) {
        if self.sets != sets {
            self.sets = sets.to_vec();
            // A set deleted since is no filter any more.
            let gone = |id: &String| !sets.iter().any(|set| set.id == *id);
            if self.filter.choices.get(&ListField::Set).is_some_and(gone) {
                self.filter.choices.remove(&ListField::Set);
            }
            self.fill_rows();
            cx.notify();
        }
    }

    /// Fills the rows from the list as last read. The cursor stays on its recording while that
    /// is still shown.
    fn fill_rows(&mut self) {
        let Load::Ready(recordings) = &self.list else {
            self.rows.clear();
            self.cursor = None;
            return;
        };
        self.connections = connections(recordings);
        self.rows = list_rows(recordings, &self.names, &self.filter, &self.sets);
        self.cursor = self
            .cursor
            .filter(|id| self.row_of(*id).is_some())
            .or_else(|| self.recording_ids().next());
    }

    /// Narrows the list to what `change` leaves chosen.
    pub fn change_filter(&mut self, change: impl FnOnce(&mut ListFilter), cx: &mut Context<Self>) {
        change(&mut self.filter);
        self.fill_rows();
        cx.notify();
    }

    pub fn focus_handle(&self) -> FocusHandle {
        self.focus.clone()
    }

    /// Takes how automatic recording stands now.
    pub fn set_auto(&mut self, auto: AutoRecordings, cx: &mut Context<Self>) {
        self.auto = auto;
        cx.notify();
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
            .bind::<ZoomInRecording>(|view, _, _, cx| view.zoom(0.5, cx))
            .bind::<ZoomOutRecording>(|view, _, _, cx| view.zoom(2., cx))
            .bind::<ShowEarlierInRecording>(|view, _, _, cx| view.pan(-1, cx))
            .bind::<ShowLaterInRecording>(|view, _, _, cx| view.pan(1, cx))
            .bind::<JumpToNewestInRecording>(|view, _, _, cx| view.jump_to_newest(cx))
            .bind::<SetRecordingFilter>(|view, action, _, cx| {
                view.change_filter(
                    |filter| {
                        match action.value.clone() {
                            Some(value) => filter.choices.insert(action.field, value),
                            None => filter.choices.remove(&action.field),
                        };
                    },
                    cx,
                )
            })
            .bind::<ClearRecordingFilters>(|view, _, _, cx| {
                view.clear_input = true;
                view.change_filter(|filter| *filter = ListFilter::default(), cx)
            })
            .bind::<FocusRecordingFilter>(|view, _, _, cx| {
                view.focus_input = view.opened.is_none();
                cx.notify();
            })
            .bind::<StarRecordingById>(|view, action, _, cx| {
                view.star(RecordingId(action.id), action.starred, cx)
            })
            .bind::<DeleteRecordingById>(|view, action, window, cx| {
                view.ask_delete(RecordingId(action.id), window, cx)
            })
            .bind::<StarSelectedRecording>(|view, _, _, cx| view.star_selected(cx))
            .bind::<DeleteSelectedRecording>(|view, _, window, cx| {
                view.ask_delete_selected(window, cx)
            })
    }

    /// The recording the screen's actions act on: the one open as a timeline, else the one the
    /// keys are on in the list.
    pub fn selected(&self) -> Option<&RecordingSummary> {
        if let Some(opened) = &self.opened {
            return Some(&opened.latest);
        }
        let Load::Ready(recordings) = &self.list else {
            return None;
        };
        let id = self.cursor?;
        recordings.iter().find(|r| r.id == id)
    }

    /// The recording `id`, as last read, wherever it is in the list or hidden by a filter.
    pub fn recording(&self, id: RecordingId) -> Option<&RecordingSummary> {
        if let Some(opened) = self.opened.as_ref().filter(|o| o.summary.id == id) {
            return Some(&opened.latest);
        }
        match &self.list {
            Load::Ready(recordings) => recordings.iter().find(|r| r.id == id),
            _ => None,
        }
    }

    /// "Deployment web in shop on prod".
    fn full_label(&self, recording: &RecordingSummary) -> String {
        full_label(recording, &self.names, &self.connections)
    }

    /// Stars the selected recording, or unstars it.
    pub fn star_selected(&mut self, cx: &mut Context<Self>) {
        if let Some(selected) = self.selected() {
            self.star(selected.id, !selected.starred, cx);
        }
    }

    /// Stars recording `id`, or unstars it.
    fn star(&mut self, id: RecordingId, starred: bool, cx: &mut Context<Self>) {
        let named = self.recording(id).map(|r| self.full_label(r));
        let call = self.core.star_recording(id, starred);
        self.keep_call(cx.spawn(async move |this, cx| {
            let done = call.await;
            let _ = this.update(cx, |view, cx| {
                view.failed = done.err().map(|why| {
                    let of = named.map_or(String::new(), |named| format!(" of {named}"));
                    let what = if starred { "starred" } else { "unstarred" };
                    format!("The recording{of} could not be {what}: {why}")
                });
                view.refresh(cx);
            });
        }));
    }

    /// Asks before deleting the selected recording. A running one is stopped first.
    fn ask_delete_selected(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(id) = self.selected().map(|selected| selected.id) {
            self.ask_delete(id, window, cx);
        }
    }

    /// Asks before deleting recording `id`: the answer is about that one, wherever the list has
    /// moved it meanwhile.
    fn ask_delete(&mut self, id: RecordingId, window: &mut Window, cx: &mut Context<Self>) {
        let Some(selected) = self.recording(id) else {
            return;
        };
        if selected.running() {
            self.failed = Some("Stop the recording before deleting it.".into());
            cx.notify();
            return;
        }
        let what = super::recordings_model::target_label(&selected.target);
        let dialog = DialogText {
            title: format!("Delete the recording of {what}?"),
            text: format!(
                "Its logs, events and usage in {} on {} are removed from this computer. This \
                 can't be undone.",
                selected.namespace,
                cluster_label(selected, &self.names, &self.connections)
            ),
            ok: "Delete".into(),
            cancel: "Cancel".into(),
            id: "recording-delete-text",
            default_cancel: true,
        };
        let view = cx.weak_entity();
        confirm::open(window, cx, dialog, move |_, cx| {
            let _ = view.update(cx, |view, cx| view.delete(id, cx));
        });
    }

    /// Deletes recording `id` from the store, and goes back to the list if it was open.
    pub fn delete(&mut self, id: RecordingId, cx: &mut Context<Self>) {
        let call = self.core.delete_recording(id);
        self.keep_call(cx.spawn(async move |this, cx| {
            let done = call.await;
            let _ = this.update(cx, |view, cx| {
                match done {
                    Ok(()) => {
                        view.failed = None;
                        if view.opened_id() == Some(id) {
                            view.opened = None;
                            view.reread = false;
                        }
                    }
                    Err(why) => {
                        view.failed = Some(format!("The recording could not be deleted: {why}"));
                    }
                }
                view.refresh(cx);
            });
        }));
    }

    fn keep_call(&mut self, task: Task<()>) {
        self.calls.retain(|t| !t.is_ready());
        self.calls.push(task);
    }

    /// The recordings as last read.
    #[cfg(test)]
    pub fn recordings(&self) -> &Load<Vec<RecordingSummary>> {
        &self.list
    }

    /// The recordings listed, for the automation state.
    #[cfg(any(test, feature = "automation"))]
    pub fn listed_state(&self) -> Vec<super::view_state::RecordingState> {
        let Load::Ready(recordings) = &self.list else {
            return Vec::new();
        };
        recordings
            .iter()
            .map(|r| super::view_state::RecordingState {
                id: r.id.0,
                context: r.context.clone(),
                namespace: r.namespace.clone(),
                target: target_label(&r.target),
                running: r.running(),
                starred: r.starred,
                state: super::recordings_model::state_text(r),
                incomplete: incomplete_text(r),
            })
            .collect()
    }

    /// The failing workloads the screen says are not recorded, for the automation state.
    #[cfg(any(test, feature = "automation"))]
    pub fn not_recorded_state(&self) -> Vec<String> {
        let running = self.core.running_recordings().borrow().clone();
        uncaptured::not_recorded(&self.auto, &running)
            .map(|left_out| uncaptured::not_recorded_text(left_out, &self.names))
            .collect()
    }

    /// What the open timeline says it has no data for, for the automation state.
    #[cfg(any(test, feature = "automation"))]
    pub fn notes_state(&self) -> Vec<String> {
        let Some(opened) = &self.opened else {
            return Vec::new();
        };
        let Load::Ready(timeline) = &opened.timeline else {
            return Vec::new();
        };
        let mut notes = Vec::new();
        if timeline.events.is_empty() {
            notes.push(no_events_text(&opened.summary, timeline.whole.events));
        }
        if timeline.has_no_samples() {
            notes.push(no_samples_text(&opened.summary, timeline.whole.usage));
        }
        notes.extend(opened.notes(timeline, Timestamp::now(), &TimeZone::system()));
        notes
    }

    /// The recording open as a timeline.
    pub fn opened_id(&self) -> Option<RecordingId> {
        self.opened.as_ref().map(|o| o.summary.id)
    }

    /// The log rows in the last drawn viewport, for the automation state.
    #[cfg(any(test, feature = "automation"))]
    pub fn visible_log_lines(&self) -> Vec<String> {
        let Some(opened) = &self.opened else {
            return Vec::new();
        };
        let Load::Ready(read) = &opened.lines else {
            return Vec::new();
        };
        let scroll = opened.log_scroll.0.borrow();
        let Some(size) = scroll.last_item_size else {
            return Vec::new();
        };
        if read.lines.is_empty() || size.contents.height <= px(0.) {
            return Vec::new();
        }
        let height = size.contents.height / read.lines.len() as f32;
        let top = -scroll.base_handle.offset().y;
        let first = (top / height).floor() as usize;
        let end = ((top + size.item.height) / height).ceil() as usize;
        read.lines
            .iter()
            .take(end)
            .skip(first)
            .map(line_text)
            .collect()
    }

    /// The open timeline, once read.
    #[cfg(test)]
    pub fn timeline(&self) -> Option<&Load<Timeline>> {
        self.opened.as_ref().map(|o| &o.timeline)
    }

    /// The stretch of the open timeline shown when zoomed in.
    #[cfg(test)]
    pub fn view(&self) -> Option<TimeAxis> {
        self.opened.as_ref()?.view
    }

    /// Whether the open recording is read again now and then.
    #[cfg(test)]
    pub fn follows_live(&self) -> bool {
        self.opened.as_ref().is_some_and(|o| o._live.is_some())
    }

    /// The stretch a zoom or a move asked for, until it is read.
    #[cfg(test)]
    pub fn asked(&self) -> Option<TimeAxis> {
        self.opened.as_ref()?.asked
    }

    /// The open timeline's log lines, once read.
    #[cfg(test)]
    pub fn lines(&self) -> Option<&[StoredLine]> {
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

    /// Whether the open recording's logs, as last drawn, are scrolled to their end: `None` when
    /// they are not drawn or all fit.
    #[cfg(test)]
    pub fn logs_drawn_at_end(&self) -> Option<bool> {
        self.opened.as_ref()?.log_scroll.is_scrolled_to_end()
    }

    /// How far down the open recording's logs are scrolled, as last drawn.
    #[cfg(test)]
    pub fn logs_offset(&self) -> Option<f32> {
        let opened = self.opened.as_ref()?;
        let offset = opened.log_scroll.0.borrow().base_handle.offset().y;
        Some(-f32::from(offset))
    }

    /// The first and last line of the open recording's logs in view, as last drawn.
    #[cfg(test)]
    pub fn logs_visible_lines(&self) -> Option<(usize, usize)> {
        let opened = self.opened.as_ref()?;
        let Load::Ready(read) = &opened.lines else {
            return None;
        };
        let state = opened.log_scroll.0.borrow();
        let row = f32::from(state.last_item_size?.contents.height) / read.lines.len() as f32;
        let view = f32::from(state.base_handle.bounds().size.height);
        let top = -f32::from(state.base_handle.offset().y);
        let first = (top / row).floor() as usize;
        let last = ((top + view) / row).ceil() as usize;
        Some((first, last.saturating_sub(1)))
    }

    /// Scrolls the open recording's logs to line `ix`, as a reader would.
    #[cfg(test)]
    pub fn scroll_logs_to(&self, ix: usize) {
        if let Some(opened) = &self.opened {
            opened.log_scroll.scroll_to_item(ix, ScrollStrategy::Top);
        }
    }

    /// The line the logs were moved to.
    #[cfg(test)]
    pub fn moment_line(&self) -> Option<usize> {
        self.opened.as_ref()?.moment_line
    }

    /// The recording row the keys are on.
    #[cfg(test)]
    pub fn cursor_recording(&self) -> Option<RecordingId> {
        self.cursor
    }

    /// The event the keys are on, as its place among the events shown.
    #[cfg(test)]
    pub fn event_cursor(&self) -> Option<usize> {
        self.opened.as_ref()?.event_cursor
    }

    /// Reads the list again, then the open timeline: the list brings its state (still
    /// running, paused, ended), which sets how far its timeline reaches.
    pub fn refresh(&mut self, cx: &mut Context<Self>) {
        self.reread = self.opened.is_some();
        self.read_list(cx);
    }

    /// Reads the list again for a change of what runs: the open recording's timeline is read
    /// again only if that recording changed.
    pub fn refresh_running(&mut self, cx: &mut Context<Self>) {
        self.reread_if_changed = self.opened.is_some();
        self.read_list(cx);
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
        self.list_task = None;
        match result {
            Ok(recordings) => {
                self.read_ms = Timestamp::now().as_millisecond();
                self.unread = None;
                self.reread_if_changed = false;
                if let Some(opened) = &mut self.opened {
                    match recordings.iter().find(|r| r.id == opened.summary.id) {
                        Some(now) => {
                            // Drawn once its timeline is read too.
                            self.reread |= *now != opened.summary || opened.unread.is_some();
                            opened.latest = now.clone();
                        }
                        // Past what a list holds, or deleted by another Flint: nothing says how
                        // it goes on, so it is not followed.
                        None => {
                            self.reread = false;
                            opened._live = None;
                            opened.fail(NOT_LISTED.to_owned());
                        }
                    }
                }
                self.list = Load::Ready(recordings);
            }
            // The last list stays, said to be as it was then, and so does the open timeline: one
            // read now would be newer than the state it is drawn with.
            Err(error) => {
                (self.reread, self.reread_if_changed) = (false, false);
                if let Some(opened) = &mut self.opened {
                    opened.fail(error.clone());
                }
                match self.list {
                    Load::Ready(_) => self.unread = Some(error),
                    _ => self.list = Load::Failed(error),
                }
            }
        }
        self.fill_rows();
        if let Some((id, moment)) = self.pending.take() {
            self.open_at(id, moment, cx);
        }
        if std::mem::take(&mut self.reread) {
            self.read_timeline(cx);
        }
        cx.notify();
    }

    fn row_of(&self, id: RecordingId) -> Option<usize> {
        self.rows
            .iter()
            .position(|row| matches!(row, ListRow::Recording(r) if r.id == id))
    }

    fn recording_ids(&self) -> impl Iterator<Item = RecordingId> + '_ {
        self.rows.iter().filter_map(|row| match row {
            ListRow::Recording(r) => Some(r.id),
            ListRow::Cluster(_) => None,
        })
    }

    /// Opens recording `id` as a timeline. Asked for before the list is read, it opens once the
    /// list arrives; a recording no longer listed opens nothing.
    pub fn open(&mut self, id: RecordingId, cx: &mut Context<Self>) {
        self.open_at(id, None, cx);
    }

    pub fn open_at(&mut self, id: RecordingId, moment: Option<i64>, cx: &mut Context<Self>) {
        let Load::Ready(recordings) = &self.list else {
            // Only a read on its way opens it later: a failed list waits for the next ask.
            if matches!(self.list, Load::Loading) {
                self.pending = Some((id, moment));
            }
            return;
        };
        let Some(summary) = recordings.iter().find(|r| r.id == id).cloned() else {
            return;
        };
        self.cursor = Some(id);
        self.failed = None;
        self.opened = Some(Opened {
            latest: summary.clone(),
            summary,
            span: None,
            view: None,
            asked: None,
            read_ms: self.read_ms,
            unread: None,
            timeline: Load::Loading,
            lines: Load::Loading,
            tail: None,
            marks: None,
            event_cursor: None,
            moment,
            moment_line: None,
            to_newest: false,
            log_scroll: UniformListScrollHandle::new(),
            read_task: None,
            lines_task: None,
            _live: None,
        });
        self.read_opened(cx);
        self.follow_live(cx);
        cx.notify();
    }

    /// Back from a timeline to the list. `false` when no timeline was open.
    pub fn back(&mut self, cx: &mut Context<Self>) -> bool {
        if self.opened.take().is_none() {
            return false;
        }
        self.failed = None;
        self.reread = false;
        if let Some(row) = self.cursor.and_then(|id| self.row_of(id)) {
            self.list_scroll
                .scroll_to_item(row, ScrollStrategy::Nearest);
        }
        self.read_list(cx);
        true
    }

    /// While the open recording still runs, its timeline is read again now and then.
    fn follow_live(&mut self, cx: &mut Context<Self>) {
        let Some(opened) = &mut self.opened else {
            return;
        };
        if !opened.latest.running() {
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
                            .is_some_and(|o| o.summary.id == id && o.latest.running());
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

    /// Reads what the open recording asks for. While the list could not be read, that is read
    /// again first: a timeline is drawn only with the state of the same moment.
    fn read_opened(&mut self, cx: &mut Context<Self>) {
        if self.unread.is_some() {
            self.refresh(cx);
        } else {
            self.read_timeline(cx);
        }
    }

    /// Reads the open recording's run and the stretch shown: its events and gaps, its usage
    /// per slot, and its lines, around the moment the logs were moved to when it is shown.
    fn read_timeline(&mut self, cx: &mut Context<Self>) {
        let Some(opened) = &mut self.opened else {
            return;
        };
        let ask = StretchAsk {
            id: opened.summary.id,
            run: TimeAxis::of(&opened.latest, Timestamp::now().as_millisecond()),
            live: opened.latest.running(),
            span: opened.span,
            // Asked back to the whole recording, it is that however far it has run by then.
            view: match opened.asked {
                Some(asked) => (opened.asked != opened.span).then_some(asked),
                None => opened.view,
            },
            moment: opened.moment.filter(|_| !opened.to_newest),
            // Only reuse a page on refresh of the same view.
            previous: match (&opened.timeline, &opened.lines) {
                (Load::Ready(timeline), Load::Ready(_))
                    if opened.asked.is_none()
                        && Some(timeline.axis) == opened.view.or(opened.span) =>
                {
                    Some(timeline.axis)
                }
                _ => None,
            },
            tail: opened.tail.filter(|_| !opened.to_newest),
        };
        let core = self.core.clone();
        opened.read_task = Some(cx.spawn(async move |this, cx| {
            let result = read_stretch(&core, ask).await;
            let _ = this.update(cx, |view, cx| view.set_stretch(ask.id, result, cx));
        }));
    }

    /// Takes a read of recording `id`. The keys stay on their event while it is still shown,
    /// and the logs on their moment.
    pub fn set_stretch(
        &mut self,
        id: RecordingId,
        result: Result<Stretch, String>,
        cx: &mut Context<Self>,
    ) {
        // Read before the list failed: its state is not of this moment.
        if self.unread.is_some() {
            return;
        }
        let list_ms = self.read_ms;
        let Some(opened) = self.opened.as_mut().filter(|o| o.summary.id == id) else {
            return;
        };
        opened.read_task = None;
        let asked = opened.asked;
        let mut around = None;
        match result {
            Ok(stretch) => {
                opened.asked = None;
                opened.summary = opened.latest.clone();
                opened.read_ms = list_ms.min(Timestamp::now().as_millisecond());
                opened.unread = None;
                let to_newest = std::mem::take(&mut opened.to_newest);
                if asked.is_some() || to_newest {
                    // Lines on their way for a moment are of what was shown before.
                    opened.lines_task = None;
                }
                if to_newest {
                    (opened.moment, opened.moment_line) = (None, None);
                    opened.event_cursor = None;
                    opened.tail = None;
                }
                let first = !matches!(opened.timeline, Load::Ready(_));
                opened.span = Some(stretch.span);
                opened.view = stretch.view;
                let shown = stretch.timeline.axis;
                opened.event_cursor = opened
                    .selected_event()
                    .and_then(|event| stretch.timeline.events.iter().position(|e| e == event));
                if first {
                    opened.moment = opened.moment.map(|at| at.clamp(shown.from_ms, shown.to_ms));
                }
                if opened.moment.is_some_and(|at| !shown.contains(at)) {
                    opened.moment = None;
                    opened.moment_line = None;
                }
                opened.marks = Some(cx.new(|_| EventMarks {
                    axis: shown,
                    events: stretch.timeline.events.clone(),
                }));
                opened.timeline = Load::Ready(stretch.timeline);
                // A moment asked for while this was read keeps its own read of lines.
                if opened.lines_task.is_none() {
                    // A live recording opens on its newest lines, and keeps up with them while
                    // the logs are at their end: not once scrolled up, or moved to a moment.
                    let follows = opened.summary.running()
                        && opened.moment.is_none()
                        && (first || to_newest || opened.logs_at_end());
                    // A refresh of the view keeps the reader's place, on the same line even when
                    // the read dropped or added lines in front. A first read, zoom or pan has
                    // the moment shown again.
                    let place = first || !stretch.refresh;
                    let top = if place { None } else { opened.top_line() };
                    opened.apply_lines(shown, stretch.lines);
                    let last = match &opened.lines {
                        Load::Ready(read) => read.lines.len().checked_sub(1),
                        _ => None,
                    };
                    if place {
                        opened.place_moment(cx);
                    } else {
                        opened.mark_moment();
                        if let Some((was, top)) = top {
                            opened.keep_top_line(was, &top);
                        }
                    }
                    if follows && let Some(last) = last {
                        opened
                            .log_scroll
                            .scroll_to_item(last, ScrollStrategy::Bottom);
                    }
                    // Picked after this read was asked for: its lines are read on their own.
                    if let (Some(at), Load::Ready(read)) = (opened.moment, &opened.lines)
                        && asked.is_some()
                        && !read.holds(at)
                    {
                        around = Some((at, shown));
                    }
                }
            }
            Err(error) => opened.fail(error),
        }
        if let Some((at_ms, shown)) = around {
            self.read_around(at_ms, shown, cx);
        }
        cx.notify();
    }

    /// Moves the logs to the moment of event `index`. When the lines read do not hold it, it
    /// reads the lines leading up to it and those from it on.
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
        let shown = timeline.axis;
        opened.event_cursor = Some(index);
        opened.moment = Some(at_ms);
        opened.tail = None;
        let held = matches!(&opened.lines, Load::Ready(read) if read.holds(at_ms));
        if held {
            opened.lines_task = None;
            opened.place_moment(cx);
            return;
        }
        self.read_around(at_ms, shown, cx);
        cx.notify();
    }

    /// Reads the lines around moment `at_ms` of the stretch `shown`.
    fn read_around(&mut self, at_ms: i64, shown: TimeAxis, cx: &mut Context<Self>) {
        let Some(opened) = &mut self.opened else {
            return;
        };
        let id = opened.summary.id;
        let core = self.core.clone();
        opened.lines = Load::Loading;
        opened.lines_task = Some(cx.spawn(async move |this, cx| {
            let result = read_around(&core, id, at_ms, shown).await;
            let _ = this.update(cx, |view, cx| view.set_lines(id, result, cx));
        }));
    }

    /// Shows the newest lines of a running recording again, and follows them.
    pub fn jump_to_newest(&mut self, cx: &mut Context<Self>) {
        let Some(opened) = self.opened.as_mut().filter(|o| o.latest.running()) else {
            return;
        };
        let Some(span) = opened.span else {
            return;
        };
        // The moment shown stays until the newest lines are here.
        opened.to_newest = true;
        // A stretch zoomed in to keeps its length, and moves to the end.
        if let Some(view) = opened.asked.or(opened.view) {
            opened.asked = Some(TimeAxis {
                from_ms: span.to_ms - view.span_ms(),
                to_ms: span.to_ms,
            });
        }
        self.read_opened(cx);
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
        opened.lines_task = None;
        match result {
            Ok(read) => {
                opened.tail = None;
                opened.lines = Load::Ready(read);
                opened.place_moment(cx);
            }
            Err(error) => opened.lines = Load::Failed(error),
        }
        cx.notify();
    }

    /// Shows a stretch `factor` times as long, around the moment the logs show or the middle.
    pub fn zoom(&mut self, factor: f64, cx: &mut Context<Self>) {
        let Some(opened) = &self.opened else {
            return;
        };
        let Some(span) = opened.span else {
            return;
        };
        let shown = opened.asked.or(opened.view).unwrap_or(span);
        let center = opened
            .moment
            .filter(|at| shown.contains(*at))
            .unwrap_or(shown.from_ms + shown.span_ms() / 2);
        self.show_stretch(shown.zoomed(factor, center, span), cx);
    }

    /// Moves the stretch shown by half its length, earlier for a negative `by`.
    pub fn pan(&mut self, by: i64, cx: &mut Context<Self>) {
        let Some(opened) = &self.opened else {
            return;
        };
        let Some(span) = opened.span else {
            return;
        };
        let shown = opened.asked.or(opened.view).unwrap_or(span);
        self.show_stretch(shown.panned(by, span), cx);
    }

    fn show_stretch(&mut self, next: TimeAxis, cx: &mut Context<Self>) {
        let Some(opened) = &mut self.opened else {
            return;
        };
        let Some(span) = opened.span else {
            return;
        };
        if next == opened.asked.or(opened.view).unwrap_or(span) {
            return;
        }
        opened.asked = Some(next);
        self.read_opened(cx);
        cx.notify();
    }

    /// Moves the keys' place: over the recordings in the list, or the events of a timeline.
    pub fn step(&mut self, by: isize, cx: &mut Context<Self>) {
        if let Some(opened) = &mut self.opened {
            let Load::Ready(timeline) = &opened.timeline else {
                return;
            };
            let count = timeline.events.len();
            if count == 0 {
                return;
            }
            let at = opened
                .event_cursor
                .map_or(if by > 0 { -1 } else { 0 }, |c| c as isize);
            let next = (at + by).rem_euclid(count as isize) as usize;
            opened.event_cursor = Some(next);
            cx.notify();
            return;
        }
        let ids: Vec<RecordingId> = self.recording_ids().collect();
        if ids.is_empty() {
            return;
        }
        let at = self
            .cursor
            .and_then(|c| ids.iter().position(|id| *id == c))
            .map_or(if by > 0 { -1 } else { 0 }, |p| p as isize);
        let next = ids[(at + by).rem_euclid(ids.len() as isize) as usize];
        self.cursor = Some(next);
        if let Some(row) = self.row_of(next) {
            self.list_scroll
                .scroll_to_item(row, ScrollStrategy::Nearest);
        }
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
        if let Some(id) = self.cursor {
            self.open(id, cx);
        }
    }

    /// When what is shown was read, once it could not be read again: of the open recording, or of
    /// the list.
    fn as_of(&self) -> Option<i64> {
        match &self.opened {
            Some(opened) => opened.unread.as_ref().map(|_| opened.read_ms),
            None => self.unread.as_ref().map(|_| self.read_ms),
        }
    }

    /// A recording's state as shown, in its color. The one place that says it.
    fn shown_state(&self, recording: &RecordingSummary, theme: &Theme) -> Option<(String, Hsla)> {
        let as_of = self.as_of();
        let text = shown_state(recording, as_of, Timestamp::now(), &TimeZone::system())?;
        let color = match as_of {
            Some(_) if recording.running() => theme.muted_foreground,
            _ => state_color(&text, theme),
        };
        Some((text, color))
    }

    /// Why what is shown could not be read again, and when it was.
    fn unread_text(&self) -> Option<String> {
        let at = clock(self.as_of()?, Timestamp::now(), &TimeZone::system());
        let why = match &self.opened {
            Some(opened) => opened.unread.clone()?,
            None => format!("Could not refresh: {}", self.unread.as_ref()?),
        };
        Some(format!("{why}. Showing what was read at {at}."))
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
                        .h(crate::ui::text_size::at_base(ROW_HEIGHT))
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
                        let cursor = self.cursor == Some(recording.id);
                        h_flex()
                            .id(("recording-row", ix))
                            .role(gpui_kit::accesskit::Role::Button)
                            .aria_label(row_label(
                                recording,
                                &self.names,
                                self.as_of(),
                                today,
                                &zone,
                            ))
                            .w_full()
                            .h(crate::ui::text_size::at_base(ROW_HEIGHT))
                            .px_3()
                            .gap_2()
                            .text_sm()
                            .cursor_pointer()
                            .border_1()
                            .border_color(super::theme::cursor_ring(&theme, cursor))
                            .when(cursor, |el| el.bg(theme.list_active))
                            .when(!cursor, |el| el.hover(|el| el.bg(theme.list_hover)))
                            .on_click(registry::on_click(OpenRecording {
                                id: recording.id.0,
                                at_ms: None,
                            }))
                            .children(self.shown_state(recording, &theme).map(|(state, color)| {
                                div().flex_none().text_xs().text_color(color).child(state)
                            }))
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .truncate()
                                    .child(target_label(&recording.target)),
                            )
                            .children(incomplete_text(recording).map(|missing| {
                                div()
                                    .flex_none()
                                    .text_xs()
                                    .text_color(theme.warning)
                                    .child(missing)
                            }))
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
                                    .child(shown_range(recording, self.as_of(), today, &zone)),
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
            Load::Ready(recordings) if recordings.is_empty() => Self::render_empty(theme),
            Load::Ready(_) if self.rows.is_empty() => {
                Self::message("recordings-no-match", NO_MATCH.into(), theme)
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

    /// The search and filters over the list, once there is something to narrow.
    fn render_filters(&self, theme: &Theme) -> Option<AnyElement> {
        let Load::Ready(recordings) = &self.list else {
            return None;
        };
        let (input, _) = self.filter_input.as_ref()?;
        if recordings.is_empty() {
            return None;
        }
        let states = [RUNNING, PAUSED, STARRED].map(|s| (s.to_owned(), s.to_owned()));
        let clusters: BTreeSet<(String, String)> = recordings
            .iter()
            .map(|r| (shown_name(&self.names, &r.context), r.context.clone()))
            .collect();
        let sets = self.sets.iter().map(|s| (s.name.clone(), s.id.clone()));
        Some(
            h_flex()
                .id("recordings-filters")
                .flex_none()
                .flex_wrap()
                .px_3()
                .py_1()
                .gap_2()
                .border_b_1()
                .border_color(theme.border)
                .child(
                    div()
                        .w(crate::ui::text_size::at_base(260.))
                        .child(Input::new(input).xsmall().cleanable(true)),
                )
                .child(self.picker(ListField::State, states.into()))
                .child(self.picker(ListField::Cluster, clusters.into_iter().collect()))
                .when(!self.sets.is_empty(), |el| {
                    el.child(self.picker(ListField::Set, sets.collect()))
                })
                .when(!self.filter.is_empty(), |el| {
                    el.child(
                        Button::new("recordings-clear-filters")
                            .ghost()
                            .xsmall()
                            .label("Clear Filters")
                            .on_click(registry::on_click(ClearRecordingFilters)),
                    )
                })
                .into_any_element(),
        )
    }

    /// A filter's menu: `options` as shown and as chosen.
    fn picker(&self, field: ListField, options: Vec<(String, String)>) -> impl IntoElement + use<> {
        let current = self.filter.choices.get(&field).cloned();
        let title = field.label();
        let shown = current.as_ref().map_or("All", |current| {
            options
                .iter()
                .find(|(_, value)| value == current)
                .map_or(current.as_str(), |(shown, _)| shown)
        });
        let label = format!("{title}: {}", middle_truncate(shown, FILTER_CHARS));
        Button::new(SharedString::from(format!("recordings-filter-{title}")))
            .xsmall()
            .tab_stop(true)
            .label(label)
            .dropdown_menu_with_anchor(Anchor::TopLeft, move |menu, window, cx| {
                menu_fit::dismiss_when_shrunk(window, cx);
                let mut menu = menu_fit::fit_menu(menu, window);
                let chars = menu_fit::submenu_chars(window);
                let all = std::iter::once(("All".to_owned(), None));
                let options = options.iter().cloned();
                for (shown, value) in all.chain(options.map(|(shown, value)| (shown, Some(value))))
                {
                    menu = menu.item(
                        PopupMenuItem::new(menu_fit::shorten(&shown, chars))
                            .checked(current == value)
                            .on_click(registry::on_click(SetRecordingFilter { field, value })),
                    );
                }
                menu
            })
    }

    /// Makes the search field at the first draw, and does what was asked of it since the last.
    fn sync_filter_input(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.filter_input.is_none() {
            let input = cx.new(|cx| InputState::new(window, cx).placeholder(FILTER_HINT));
            let changes =
                cx.subscribe_in(
                    &input,
                    window,
                    |view, input, event, window, cx| match event {
                        InputEvent::Change => {
                            let text = input.read(cx).value().to_string();
                            view.change_filter(|filter| filter.text = text, cx);
                        }
                        // To the rows, keeping the search.
                        InputEvent::PressEnter { .. } => window.focus(&view.focus, cx),
                        _ => {}
                    },
                );
            self.filter_input = Some((input, changes));
        }
        let (clear, focus) = (
            std::mem::take(&mut self.clear_input),
            std::mem::take(&mut self.focus_input),
        );
        let Some((input, _)) = &self.filter_input else {
            return;
        };
        if clear {
            input.update(cx, |input, cx| input.replace_all("", window, cx));
        }
        if focus {
            window.focus(&input.focus_handle(cx), cx);
        }
        // A timeline, or an empty list, draws no search field: focus goes back to the screen.
        let drawn = self.opened.is_none()
            && matches!(&self.list, Load::Ready(recordings) if !recordings.is_empty());
        if !drawn && input.focus_handle(cx).is_focused(window) {
            window.focus(&self.focus, cx);
        }
    }

    /// What fails now on a cluster that records trouble and is not recorded, each with Record.
    fn render_not_recorded(&self, theme: &Theme) -> Option<AnyElement> {
        let running = self.core.running_recordings().borrow().clone();
        let left_out: Vec<_> = uncaptured::not_recorded(&self.auto, &running).collect();
        if left_out.is_empty() {
            return None;
        }
        let summary = uncaptured::auto_text(self.auto.in_use, left_out.len());
        let more = left_out.len().saturating_sub(uncaptured::MAX_NAMED);
        let rows = left_out
            .into_iter()
            .take(uncaptured::MAX_NAMED)
            .enumerate()
            .map(|(ix, left_out)| {
                let text = uncaptured::not_recorded_text(left_out, &self.names);
                h_flex()
                    .gap_2()
                    .child(
                        div()
                            .id(("recordings-not-recorded", ix))
                            .flex_1()
                            .min_w_0()
                            .truncate()
                            .aria_label(text.clone())
                            .child(text)
                            .test_support(),
                    )
                    .children(uncaptured::record_of(left_out).map(|record| {
                        Button::new(SharedString::from(format!("recordings-record-{ix}")))
                            .ghost()
                            .xsmall()
                            .label("Record")
                            .accessibility_label(format!(
                                "Record {} in {} on {}",
                                target_label(&left_out.target),
                                left_out.namespace,
                                shown_name(&self.names, &left_out.cluster)
                            ))
                            .tooltip(
                                "Record it by hand, with the logs that led up to its failure. \
                                 Reads only; it runs until you stop it.",
                            )
                            .on_click(registry::on_click(record))
                    }))
            });
        Some(
            v_flex()
                .id("recordings-auto")
                .flex_none()
                .max_h(px(AUTO_MAX_HEIGHT))
                .overflow_y_scroll()
                .px_3()
                .py_2()
                .gap_1()
                .text_xs()
                .border_b_1()
                .border_color(theme.border)
                .child(
                    div()
                        .id("recordings-auto-summary")
                        .text_color(theme.warning)
                        .aria_label(summary.clone())
                        .child(summary)
                        .test_support(),
                )
                .children(rows)
                .when(more > 0, |el| el.child(format!("and {more} more")))
                .into_any_element(),
        )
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
                        .h(crate::ui::text_size::at_base(LINE_HEIGHT))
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
                let selected = opened.selected_event().map(event_text);
                let no_samples = no_samples_text(&opened.summary, timeline.whole.usage);
                v_flex()
                    .id("recording-tracks")
                    .flex_none()
                    .px_3()
                    .py_2()
                    .gap_1()
                    .border_b_1()
                    .border_color(theme.border)
                    .child(self.render_stretch_controls(opened, theme))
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
                        event_marks(opened, timeline.axis, theme),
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
                            &no_samples,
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
                            &no_samples,
                            theme,
                        ),
                    ))
                    .children(named_gaps(&timeline.gaps).enumerate().map(|(ix, gap)| {
                        // A pause still open on an interrupted recording ended with it, not now.
                        let to = match gap.to_ms {
                            Some(to) => format!("to {}", clock(to, today, &zone)),
                            None if opened.summary.abandoned => {
                                "until the recording was interrupted".to_owned()
                            }
                            None => match self.as_of() {
                                Some(at) => {
                                    format!("to {}, when it was read", clock(at, today, &zone))
                                }
                                None => "to now".to_owned(),
                            },
                        };
                        let note = format!(
                            "{} from {} {to}",
                            gap_text(gap),
                            clock(gap.from_ms, today, &zone)
                        );
                        div()
                            .id(("recording-gap", ix))
                            .text_xs()
                            .text_color(theme.warning)
                            .aria_label(note.clone())
                            .child(note)
                            .test_support()
                    }))
                    .when(timeline.gaps.len() > MAX_GAP_NOTES, |el| {
                        let more = timeline.gaps.len() - MAX_GAP_NOTES;
                        el.child(div().text_xs().text_color(theme.warning).child(format!(
                            "and {more} more {}",
                            if more == 1 { "pause" } else { "pauses" }
                        )))
                    })
                    .children(
                        opened
                            .notes(timeline, today, &zone)
                            .into_iter()
                            .enumerate()
                            .map(|(ix, note)| {
                                div()
                                    .id(("recording-missing", ix))
                                    .text_xs()
                                    .text_color(theme.warning)
                                    .aria_label(note.clone())
                                    .child(note)
                                    .test_support()
                            }),
                    )
                    .when(timeline.events_cut, |el| {
                        el.child(div().text_xs().text_color(theme.warning).child(EVENTS_CUT))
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
                                        no_events_text(&opened.summary, timeline.whole.events)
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
                .children(
                    [(read.cut_before, LINES_CUT_BEFORE), (read.full, LINES_CUT)]
                        .into_iter()
                        .filter(|(cut, _)| *cut)
                        .map(|(_, note)| {
                            div()
                                .px_2()
                                .text_xs()
                                .text_color(theme.muted_foreground)
                                .child(note)
                        }),
                )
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
                h_flex()
                    .px_3()
                    .py_1()
                    .gap_2()
                    .text_xs()
                    .font_semibold()
                    .text_color(theme.muted_foreground)
                    .border_b_1()
                    .border_color(theme.border)
                    .child("Logs")
                    .when(opened.behind(), |el| {
                        el.child(
                            Button::new("recording-newest")
                                .xsmall()
                                .label("Jump to Newest")
                                .tooltip(
                                    "These are not the newest lines, and new ones do not show. \
                                     Go to the newest and follow them (End)",
                                )
                                .on_click(registry::on_click(JumpToNewestInRecording)),
                        )
                    }),
            )
            .child(div().id("recording-logs").flex_1().min_h_0().child(logs))
            .into_any_element()
    }

    /// The stretch shown, and the buttons that zoom and move it.
    fn render_stretch_controls(&self, opened: &Opened, theme: &Theme) -> AnyElement {
        let zone = TimeZone::system();
        let today = Timestamp::now();
        let shown = match opened.view {
            Some(view) => format!(
                "Showing {} – {}",
                clock(view.from_ms, today, &zone),
                clock(view.to_ms, today, &zone)
            ),
            None => "Showing the whole recording".to_owned(),
        };
        h_flex()
            .id("recording-stretch")
            .gap_1()
            .child(
                div()
                    .id("recording-stretch-text")
                    .flex_1()
                    .min_w_0()
                    .truncate()
                    .text_xs()
                    .text_color(theme.muted_foreground)
                    .aria_label(shown.clone())
                    .child(shown)
                    .test_support(),
            )
            .child(
                Button::new("recording-earlier")
                    .ghost()
                    .xsmall()
                    .label("Earlier")
                    .tooltip("Move the stretch shown back (←)")
                    .on_click(registry::on_click(ShowEarlierInRecording)),
            )
            .child(
                Button::new("recording-zoom-out")
                    .ghost()
                    .xsmall()
                    .label("Zoom Out")
                    .tooltip("Show twice as long a stretch (-)")
                    .on_click(registry::on_click(ZoomOutRecording)),
            )
            .child(
                Button::new("recording-zoom-in")
                    .ghost()
                    .xsmall()
                    .label("Zoom In")
                    .tooltip("Show half as long a stretch, around the logs' moment (=)")
                    .on_click(registry::on_click(ZoomInRecording)),
            )
            .child(
                Button::new("recording-later")
                    .ghost()
                    .xsmall()
                    .label("Later")
                    .tooltip("Move the stretch shown on (→)")
                    .on_click(registry::on_click(ShowLaterInRecording)),
            )
            .into_any_element()
    }

    /// Stop, Star and Delete for recording `selected`. Each names it, and is of it alone: the list
    /// may put another one's in its place, even between a press and its release.
    fn recording_actions(&self, selected: &RecordingSummary) -> Vec<AnyElement> {
        let (id, running) = (selected.id.0, selected.running());
        let named = self.full_label(selected);
        let mut buttons = Vec::new();
        if running {
            buttons.push(
                Button::new(SharedString::from(format!("recording-stop-{id}")))
                    .ghost()
                    .xsmall()
                    .label("Stop")
                    .accessibility_label(format!("Stop recording {named}"))
                    .tooltip(format!("Stop recording {named}. What was recorded stays."))
                    .on_click(registry::on_click(StopRecordingById { id }))
                    .into_any_element(),
            );
        }
        let star = if selected.starred { "Unstar" } else { "Star" };
        buttons.push(
            Button::new(SharedString::from(format!("recording-star-{id}")))
                .ghost()
                .xsmall()
                .label(star)
                .accessibility_label(format!("{star} the recording of {named}"))
                .tooltip(if selected.starred {
                    format!(
                        "{named}: let retention remove this recording as it does the others. At \
                         its size limit it then drops its oldest data to keep recording."
                    )
                } else {
                    format!(
                        "{named}: keep this recording until it is deleted, whatever retention \
                         says. At its size limit a starred recording stops: nothing after that \
                         is kept."
                    )
                })
                .on_click(registry::on_click(StarRecordingById {
                    id,
                    starred: !selected.starred,
                }))
                .into_any_element(),
        );
        let delete = Button::new(SharedString::from(format!("recording-delete-{id}")))
            .ghost()
            .xsmall()
            .label("Delete…")
            .accessibility_label(format!("Delete the recording of {named}"));
        buttons.push(if running {
            delete
                .disabled(true)
                .tooltip("Stop the recording before deleting it")
                .into_any_element()
        } else {
            delete
                .tooltip(format!(
                    "Delete the recording of {named} from this computer, after asking"
                ))
                .on_click(registry::on_click(DeleteRecordingById { id }))
                .into_any_element()
        });
        buttons
    }

    /// The empty list: what to do to get a recording.
    fn render_empty(theme: &Theme) -> AnyElement {
        v_flex()
            .p_3()
            .gap_2()
            .items_start()
            .child(
                div()
                    .id("recordings-empty")
                    .text_sm()
                    .text_color(theme.muted_foreground)
                    .aria_label(EMPTY)
                    .child(EMPTY)
                    .test_support(),
            )
            .child(
                h_flex()
                    .gap_2()
                    .child(
                        Button::new("recordings-empty-home")
                            .xsmall()
                            .label("Show Problems on Home")
                            .on_click(registry::on_click(OpenHome)),
                    )
                    .child(
                        Button::new("recordings-empty-settings")
                            .xsmall()
                            .ghost()
                            .label("Automatic Recording Settings")
                            .on_click(registry::on_click(ShowSettingsSection {
                                section: Section::ClusterOverrides,
                            })),
                    ),
            )
            .into_any_element()
    }

    /// Two rows: what is shown, its state and what can be done; then where and when it ran, or in
    /// the list the recording the keys are on with its own actions.
    fn render_header(&self, theme: &Theme) -> AnyElement {
        let title = match &self.opened {
            Some(opened) => target_label(&opened.summary.target),
            None => TITLE.to_owned(),
        };
        let first = h_flex()
            .flex_wrap()
            .gap_2()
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
                    .min_w_0()
                    .truncate()
                    .font_semibold()
                    .aria_label(title.clone())
                    .child(title)
                    .test_support(),
            )
            .children(
                self.opened
                    .iter()
                    .flat_map(|o| self.state_labels(&o.summary, theme)),
            )
            .child(div().flex_1())
            .children(
                self.opened
                    .iter()
                    .flat_map(|o| self.recording_actions(&o.latest)),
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
            );
        v_flex()
            .id("recordings-header")
            .flex_none()
            .px_3()
            .py_1()
            .gap_1()
            .border_b_1()
            .border_color(theme.border)
            .child(first)
            .child(self.render_header_detail(theme))
            .into_any_element()
    }

    /// What a header says of the open recording's state, and of what it misses.
    fn state_labels(&self, summary: &RecordingSummary, theme: &Theme) -> Vec<AnyElement> {
        let state = self
            .shown_state(summary, theme)
            .map(|(state, color)| ("recordings-state", state, color));
        let missing = incomplete_text(summary)
            .map(|missing| ("recordings-incomplete", missing, theme.warning));
        state
            .into_iter()
            .chain(missing)
            .map(|(id, text, color)| {
                div()
                    .id(id)
                    .flex_none()
                    .text_xs()
                    .text_color(color)
                    .aria_label(text.clone())
                    .child(text)
                    .test_support()
                    .into_any_element()
            })
            .collect()
    }

    fn render_header_detail(&self, theme: &Theme) -> AnyElement {
        let row = h_flex()
            .flex_wrap()
            .gap_2()
            .text_xs()
            .text_color(theme.muted_foreground);
        if let Some(opened) = &self.opened {
            let s = &opened.summary;
            let cluster = cluster_label(s, &self.names, &self.connections);
            let detail = header_detail(
                s,
                &cluster,
                self.as_of(),
                Timestamp::now(),
                &TimeZone::system(),
            );
            // The name it is called by, and the context itself where that is another.
            let tip = match cluster == s.context {
                true => detail.clone(),
                false => format!("{detail}\nContext: {}", self.names.exact(&s.context)),
            };
            return row
                .child(
                    div()
                        .id("recordings-detail")
                        .min_w_0()
                        .truncate()
                        .aria_label(detail.clone())
                        .child(detail)
                        .tooltip(move |window, cx| Tooltip::new(tip.clone()).build(window, cx))
                        .test_support(),
                )
                .into_any_element();
        }
        let count = match &self.list {
            Load::Ready(all) => {
                let shown = self.recording_ids().count();
                let of = match all.len() {
                    1 => "1 recording".to_owned(),
                    n if n >= MAX_LISTED => format!(
                        "{MAX_LISTED} recordings: the newest, starred \
                                                     and running ones"
                    ),
                    n => format!("{n} recordings"),
                };
                if self.filter.is_empty() {
                    of
                } else {
                    format!("{shown} of {of}")
                }
            }
            _ => String::new(),
        };
        row.child(
            div()
                .id("recordings-detail")
                .flex_none()
                .aria_label(count.clone())
                .child(count)
                .test_support(),
        )
        .child(div().flex_1())
        .children(self.selected().map(|selected| {
            let named = self.full_label(selected);
            div()
                .id("recordings-selected")
                .min_w_0()
                .truncate()
                .text_color(theme.foreground)
                .aria_label(format!("Selected: {named}"))
                .child(named.clone())
                .tooltip(move |window, cx| Tooltip::new(named.clone()).build(window, cx))
                .test_support()
        }))
        .children(
            self.selected()
                .into_iter()
                .flat_map(|selected| self.recording_actions(selected)),
        )
        .into_any_element()
    }
}

impl Opened {
    /// What the notes under the tracks say was not captured.
    fn notes(&self, timeline: &Timeline, today: Timestamp, zone: &TimeZone) -> Vec<String> {
        let (no_events, no_samples) = (timeline.events.is_empty(), timeline.has_no_samples());
        uncaptured::notes(&self.summary, no_events, no_samples, today, zone)
    }

    fn apply_lines(&mut self, shown: TimeAxis, update: LineUpdate) {
        match update {
            LineUpdate::Keep => {}
            LineUpdate::Replace(read) => {
                self.tail = None;
                self.lines = Load::Ready(read);
            }
            LineUpdate::Tail {
                after,
                last,
                mut lines,
            } => {
                if let Some(cursor) = after {
                    // A jump to an event may have replaced the base of this delta.
                    if self.tail != Some(cursor) {
                        return;
                    }
                    if let Load::Ready(read) = &mut self.lines {
                        let out_of_order = read
                            .lines
                            .last()
                            .zip(lines.first())
                            .is_some_and(|(old, new)| old.at_ms > new.at_ms);
                        read.lines.append(&mut lines);
                        lines = std::mem::take(&mut read.lines);
                        // Late arrivals can precede lines already displayed. Preserve
                        // insertion order for ties and trim only after merging.
                        if out_of_order {
                            lines.sort_by_key(|line| line.at_ms);
                        }
                        let expired = lines.partition_point(|line| line.at_ms < shown.from_ms);
                        lines.drain(..expired.max(lines.len().saturating_sub(MAX_READ_ROWS)));
                    }
                }
                self.tail = last.or(after);
                self.lines = Load::Ready(LinesRead::newest(shown.from_ms, shown.to_ms + 1, lines));
            }
        }
    }

    /// Neither the list nor the stretch asked for is here: what is shown stays, whole, with why.
    fn fail(&mut self, error: String) {
        self.read_task = None;
        self.to_newest = false;
        let asked = self.asked.take();
        if matches!(self.timeline, Load::Ready(_)) {
            self.unread = Some(match asked {
                Some(_) => format!("Could not show that stretch: {error}"),
                None => format!("Could not refresh: {error}"),
            });
        } else {
            self.timeline = Load::Failed(error.clone());
            self.lines = Load::Failed(error);
        }
    }

    /// Whether a running recording shows other lines than its newest, so new ones do not show:
    /// moved to a moment, zoomed in elsewhere, or scrolled up.
    fn behind(&self) -> bool {
        let Load::Ready(timeline) = &self.timeline else {
            return false;
        };
        self.summary.running()
            && (self.moment.is_some()
                || self
                    .span
                    .is_some_and(|span| timeline.axis.to_ms < span.to_ms)
                || !self.logs_at_end())
    }

    fn selected_event(&self) -> Option<&StoredEvent> {
        let Load::Ready(timeline) = &self.timeline else {
            return None;
        };
        timeline.events.get(self.event_cursor?)
    }

    /// Whether the logs show their last line: scrolled to the end, or on the way there, or all
    /// in view.
    fn logs_at_end(&self) -> bool {
        let to_bottom = self
            .log_scroll
            .0
            .borrow()
            .deferred_scroll_to_item
            .as_ref()
            .is_some_and(|to| to.strategy == ScrollStrategy::Bottom);
        to_bottom || self.log_scroll.is_scrolled_to_end().unwrap_or(true)
    }

    /// The line at the top of the logs in view, as last drawn.
    fn top_line(&self) -> Option<(usize, StoredLine)> {
        let Load::Ready(read) = &self.lines else {
            return None;
        };
        let state = self.log_scroll.0.borrow();
        let row = f32::from(state.last_item_size?.contents.height) / read.lines.len() as f32;
        let top = -f32::from(state.base_handle.offset().y);
        if top <= 0.0 || !row.is_normal() {
            return None;
        }
        let ix = (top / row).floor() as usize;
        read.lines.get(ix).map(|line| (ix, line.clone()))
    }

    /// Scrolls the logs to put `top`, the line that was at row `was`, at the top of the view
    /// again, when a read moved it to another row.
    fn keep_top_line(&mut self, was: usize, top: &StoredLine) {
        let Load::Ready(read) = &self.lines else {
            return;
        };
        if let Some(ix) = read
            .lines
            .iter()
            .position(|line| line == top)
            .filter(|ix| *ix != was)
        {
            self.log_scroll
                .scroll_to_item_strict(ix, ScrollStrategy::Top);
        }
    }

    /// Finds the line of the moment again in the lines read, without moving the logs.
    fn mark_moment(&mut self) {
        if let (Some(at_ms), Load::Ready(read)) = (self.moment, &self.lines) {
            self.moment_line = line_at(&read.lines, at_ms);
        }
    }

    /// Moves the logs to the moment, its line in the middle of the view so the lines leading up
    /// to it show above it. Near either end of the logs, or when they all fit, the list keeps
    /// the line as close to the middle as the lines allow. Strict: a line already in view still
    /// moves, so the lines before it are not left out of view.
    fn place_moment(&mut self, cx: &mut Context<RecordingsView>) {
        self.mark_moment();
        if let Some(line) = self.moment_line {
            self.log_scroll
                .scroll_to_item_strict(line, ScrollStrategy::Center);
        }
        cx.notify();
    }
}

/// What a read of a stretch needs to know of the open recording.
#[derive(Debug, Clone, Copy)]
struct StretchAsk {
    id: RecordingId,
    /// Its run by its own times, up to now while it still records.
    run: TimeAxis,
    live: bool,
    /// The run and the stretch shown, as last read.
    span: Option<TimeAxis>,
    view: Option<TimeAxis>,
    /// The moment the logs were moved to.
    moment: Option<i64>,
    /// Previous axis for a refresh, absent on navigation or without a page.
    previous: Option<TimeAxis>,
    tail: Option<i64>,
}

#[derive(Debug, PartialEq, Eq)]
pub(super) enum LineRead {
    Keep,
    Around(i64),
    Tail,
    First,
}

pub(super) fn line_read(
    live: bool,
    previous: Option<TimeAxis>,
    shown: TimeAxis,
    span: TimeAxis,
    moment: Option<i64>,
) -> LineRead {
    let live_end = live && shown.to_ms == span.to_ms;
    if live && !live_end && previous == Some(shown) {
        LineRead::Keep
    } else if let Some(at) = moment {
        LineRead::Around(at)
    } else if live_end {
        LineRead::Tail
    } else {
        LineRead::First
    }
}

/// Reads a recording's whole run, then the stretch shown: its events and gaps, its usage per
/// slot (however many samples), and its lines: around the moment when it is shown, the newest
/// at the live end of a running recording, else the first.
async fn read_stretch(core: &CoreHandle, ask: StretchAsk) -> Result<Stretch, String> {
    let id = ask.id;
    let bounds = match core.query_recordings(Query::Bounds { id }).await? {
        Answer::Bounds(bounds) => bounds,
        _ => return Err(OTHER_ANSWER.to_owned()),
    };
    let span = ask.run.spanning(bounds);
    let view = ask
        .view
        .map(|view| match ask.span {
            // A stretch at the end of a running recording keeps up with it.
            Some(old) if view.to_ms >= old.to_ms => TimeAxis {
                from_ms: span.to_ms - view.span_ms(),
                to_ms: span.to_ms,
            }
            .panned(0, span),
            _ => view.panned(0, span),
        })
        .filter(|view| *view != span);
    let shown = view.unwrap_or(span);
    let to_ms = shown.to_ms + 1;
    let moment = ask
        .moment
        .map(|at| {
            if ask.span.is_none() {
                at.clamp(shown.from_ms, shown.to_ms)
            } else {
                at
            }
        })
        .filter(|at| shown.contains(*at));
    let read = line_read(ask.live, ask.previous, shown, span, moment);
    let mut contents = contents_of(
        core.query_recordings(Query::Timeline {
            id,
            from_ms: shown.from_ms,
            to_ms,
            include_lines: read == LineRead::First,
        })
        .await?,
    )?;
    let usage: Vec<UsageSlot> = match core
        .query_recordings(Query::Usage {
            id,
            from_ms: shown.from_ms,
            to_ms,
            slot_ms: shown.slot_ms(),
        })
        .await?
    {
        Answer::Usage(usage) => usage,
        _ => return Err(OTHER_ANSWER.to_owned()),
    };
    let whole = match core
        .query_recordings(Query::ReadWhole {
            id,
            from_ms: shown.from_ms,
            to_ms: shown.to_ms,
        })
        .await?
    {
        Answer::ReadWhole(whole) => whole,
        _ => return Err(OTHER_ANSWER.to_owned()),
    };
    let lines = match read {
        LineRead::Keep => LineUpdate::Keep,
        LineRead::Around(at_ms) => LineUpdate::Replace(read_around(core, id, at_ms, shown).await?),
        LineRead::Tail => {
            let after = ask
                .tail
                .filter(|_| ask.previous.is_some_and(|old| shown.to_ms >= old.to_ms));
            match core
                .query_recordings(Query::Tail {
                    id,
                    from_ms: shown.from_ms,
                    to_ms,
                    after,
                })
                .await?
            {
                Answer::Tail { lines, last } => LineUpdate::Tail { after, last, lines },
                _ => return Err(OTHER_ANSWER.to_owned()),
            }
        }
        LineRead::First => LineUpdate::Replace(LinesRead::first(
            shown.from_ms,
            to_ms,
            std::mem::take(&mut contents.lines),
        )),
    };
    Ok(Stretch {
        span,
        view,
        timeline: Timeline::new(shown, contents, &usage).read(whole),
        refresh: ask.previous.is_some(),
        lines,
    })
}

/// The lines around moment `at_ms` of the stretch `shown`: the newest ones leading up to it,
/// then those from it on, up to half a read each.
async fn read_around(
    core: &CoreHandle,
    id: RecordingId,
    at_ms: i64,
    shown: TimeAxis,
) -> Result<LinesRead, String> {
    let to_ms = shown.to_ms + 1;
    let lead = lines_of(
        core.query_recordings(Query::LinesBefore {
            id,
            from_ms: shown.from_ms,
            before_ms: at_ms,
            limit: HALF_READ,
        })
        .await?,
    )?;
    let after = contents_of(
        core.query_recordings(Query::Contents {
            id,
            from_ms: at_ms,
            to_ms,
            limit: HALF_READ,
        })
        .await?,
    )?
    .lines;
    Ok(LinesRead::around(
        at_ms,
        shown.from_ms,
        lead,
        HALF_READ,
        after,
        HALF_READ,
        to_ms,
    ))
}

fn contents_of(answer: Answer) -> Result<Contents, String> {
    match answer {
        Answer::Contents(contents) => Ok(contents),
        _ => Err(OTHER_ANSWER.to_owned()),
    }
}

fn lines_of(answer: Answer) -> Result<Vec<StoredLine>, String> {
    match answer {
        Answer::Lines(lines) => Ok(lines),
        _ => Err(OTHER_ANSWER.to_owned()),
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

/// The height of the line that names a track's peak, at the default text size.
const PEAK_LINE: f32 = 14.;

/// A track of summed usage over the axis, as bars from the bottom, with its peak named; or a
/// `no_samples` when nothing was sampled.
fn usage_plot(
    label: &'static str,
    axis: TimeAxis,
    values: &[Option<u64>],
    format: fn(u64) -> String,
    color: Hsla,
    no_samples: &str,
    theme: &Theme,
) -> AnyElement {
    let (bars, top) = bars(values);
    let cover = axis.slots_cover();
    if bars.iter().all(Option::is_none) {
        return div()
            .id(label)
            .text_xs()
            .text_color(theme.muted_foreground)
            .aria_label(no_samples.to_owned())
            .child(no_samples.to_owned())
            .test_support()
            .into_any_element();
    }
    let peak = format!("peak {}", format(top));
    // The peak has a line of its own: over the bars it could not be read.
    v_flex()
        .id(label)
        .size_full()
        .aria_label(format!("{label}, {peak}"))
        .overflow_hidden()
        .child(
            div()
                .id(SharedString::from(format!("{label}-peak")))
                .flex_none()
                .w_full()
                .text_xs()
                .line_height(super::text_size::at_base(PEAK_LINE))
                .text_right()
                .text_color(theme.muted_foreground)
                .child(peak)
                .test_support(),
        )
        .child(
            // The last slot reaches past the axis's end: the bars share the events' scale.
            h_flex()
                .id(SharedString::from(format!("{label}-bars")))
                .flex_1()
                .min_h_0()
                .w(relative(cover))
                .items_end()
                .children(bars.into_iter().map(|bar| {
                    div()
                        .flex_1()
                        .h(relative(bar.unwrap_or(0.)))
                        .when(bar.is_some(), |el| el.bg(color))
                }))
                .test_support(),
        )
        .into_any_element()
}

// The cursor is a sibling of the cached buttons. Moving it only moves the ring.
fn event_marks(opened: &Opened, axis: TimeAxis, theme: &Theme) -> AnyElement {
    div()
        .size_full()
        .relative()
        .children(
            opened
                .marks
                .clone()
                .map(|marks| marks.cached(StyleRefinement::default().size_full())),
        )
        .children(opened.selected_event().map(|event| {
            mark_shape(div(), axis.fraction(event.at_ms))
                .border_1()
                .border_color(theme.ring)
        }))
        .into_any_element()
}

struct EventMarks {
    axis: TimeAxis,
    events: Arc<Vec<StoredEvent>>,
}

impl EventMarks {
    // Events arrive in time order. Keep the first warning in each occupied column,
    // or the first normal event when there are no warnings.
    fn columns(&self, width: f32) -> Vec<usize> {
        if width <= 0. {
            return Vec::new();
        }
        let last = width.ceil() as usize - 1;
        let mut selected = Vec::new();
        let mut previous = None;
        for (ix, event) in self.events.iter().enumerate() {
            let column = ((self.axis.fraction(event.at_ms) * width) as usize).min(last);
            if previous != Some(column) {
                selected.push(ix);
                previous = Some(column);
            } else if event.kind == flint_core::recordings::EventKind::Warning
                && let Some(index) = selected.last_mut()
                && self.events[*index].kind != event.kind
            {
                *index = ix;
            }
        }
        selected
    }
}

impl Render for EventMarks {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let marks = cx.entity();
        canvas(
            move |bounds, window, cx| {
                let marks = marks.read(cx);
                let mut buttons =
                    div()
                        .size_full()
                        .relative()
                        .children(marks.columns(f32::from(bounds.size.width)).into_iter().map(
                            |ix| {
                                let event = &marks.events[ix];
                                event_mark(ix, event, marks.axis.fraction(event.at_ms), cx.theme())
                            },
                        ))
                        .into_any_element();
                buttons.prepaint_as_root(bounds.origin, bounds.size.into(), window, cx);
                buttons
            },
            |_, mut buttons, window, cx| buttons.paint(window, cx),
        )
        .size_full()
    }
}

fn mark_shape(element: Div, at: f32) -> Div {
    element
        .absolute()
        .top_0()
        .bottom_0()
        .left(relative(at))
        .w(px(EVENT_MARK_WIDTH))
        .ml(px(-EVENT_MARK_WIDTH / 2.))
        .rounded(px(2.))
}

/// An event on its track: a mark at its moment, warnings in the warning color.
fn event_mark(ix: usize, event: &StoredEvent, at: f32, theme: &Theme) -> impl IntoElement {
    let color = match event.kind {
        flint_core::recordings::EventKind::Warning => theme.warning,
        flint_core::recordings::EventKind::Normal => theme.info,
    };
    mark_shape(div(), at)
        .id(("recording-event", ix))
        .role(gpui_kit::accesskit::Role::Button)
        .aria_label(event_text(event))
        .bg(color)
        .cursor_pointer()
        .on_click(registry::on_click(ShowRecordingEvent { index: ix }))
        .test_support()
}

impl Focusable for RecordingsView {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus.clone()
    }
}

impl Render for RecordingsView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.sync_filter_input(window, cx);
        let theme = cx.theme().clone();
        let body = match &self.opened {
            Some(opened) => self.render_timeline(opened, &theme, cx),
            None => v_flex()
                .flex_1()
                .min_h_0()
                .children(self.render_not_recorded(&theme))
                .children(self.render_filters(&theme))
                .child(div().flex_1().min_h_0().child(self.render_list(&theme, cx)))
                .into_any_element(),
        };
        let element = v_flex()
            .id("recordings-view")
            .relative()
            .key_context(RECORDINGS_KEYS)
            .aria_label(TITLE)
            .track_focus(&self.focus)
            .size_full()
            .child(self.render_header(&theme))
            .children(
                self.failed
                    .clone()
                    .map(|why| Self::message("recordings-failed", why, &theme)),
            )
            .children(
                self.unread_text()
                    .map(|why| Self::message("recordings-unread", why, &theme)),
            )
            .child(body)
            .when(self.focus.is_focused(window), |el| {
                el.child(super::theme::pane_focus_ring(&theme))
            })
            .test_support();
        Self::bind_actions(registry::OnView::new(element, cx)).into_element()
    }
}
