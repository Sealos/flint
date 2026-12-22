//! A log tab in the bottom dock (#13, #75; UP-40, UP-42 to UP-46): one container's log, or a
//! workload's pods merged into one stream (#62), read by a core [`LogSession`] into a ring buffer
//! and drawn as a virtualized list. Workload lines carry a `[pod/container]` source prefix, a view
//! toggle like timestamps, and the toolbar counts the workload's streams.
//!
//! The session publishes at most about ten snapshots a second (ADR-0002). Each snapshot is diffed
//! against the one shown by line id ([`log_model::list_change`]), so following a chatty pod only
//! splices lines in at the bottom and out at the top. The list follows the newest line until the
//! user scrolls up, and follows again once they scroll back to the bottom.
//!
//! - **Pause** freezes the lines shown while the buffer keeps filling; the toolbar counts the
//!   lines held back. Selecting lines pauses too, until the selection is cleared.
//! - **Search** runs its first scan on the core's threads ([`CoreHandle::search_logs`]) and then
//!   keeps up with new lines when the tab is drawn ([`LogView::catch_up_search`]), so a hidden
//!   tab scans nothing until it is shown; matches are highlighted with
//!   [`flint_core::SearchQuery::match_ranges`].
//! - **Selection** is a [`LineSelection`] of line ids, counted without visiting its lines: copy
//!   and save write its lines as shown (timestamps only when shown, in full), without
//!   redaction, and build the text off the UI thread.
//! - **Toolbar** is one row at any width ([`log_model::toolbar_fit`]): the status has a slot that
//!   truncates, and in a narrow tab the toggles and Save move into a "⋯" menu. Under it, one
//!   strip says the last transient thing (the selection, a copy, a save); a copy or save note
//!   times out. An ended session's error has its own banner, in plain words
//!   ([`log_model::explain`]).
//! - **Lines** show a fixed-width local timestamp and, in a workload, a short pod prefix in the
//!   pod's colour; wrapped text hangs past both. The full values are in tooltips, copies and
//!   saves ([`log_model`]).

use std::cell::Cell;
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::Arc;

use flint_core::handle::ReadOn;
use flint_core::{
    ClusterId, CoreHandle, LevelChoice, LineFormat, LineId, LineSelection, LogFilter, LogOptions,
    LogOrder, LogRange, LogSearch, LogSession, LogSnapshot, LogState, LogSubject, SearchQuery,
    Severity,
};
use gpui_kit::base::{TestSupportExt as _, TestTextExt as _};
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::input::{Input, InputEvent, InputState};
use gpui_kit::component::menu::{DropdownMenu as _, PopupMenu, PopupMenuItem};
use gpui_kit::component::notification::Notification;
use gpui_kit::component::scroll::{Scrollbar, ScrollbarMode};
use gpui_kit::component::spinner::Spinner;
use gpui_kit::component::tooltip::Tooltip;
use gpui_kit::component::{
    ActiveTheme as _, Disableable as _, Icon, IconName, Selectable as _, Sizable as _, Theme,
    WindowExt as _, h_flex, v_flex,
};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;

use jiff::Timestamp;
use jiff::tz::TimeZone;

use super::confirm::{self, DialogText};
use super::detail::{Opening, refused};
use super::dock::{DockItem, TabKey, TabStatus};
use super::error_copy::copied_error;
use super::log_model::{self, ListChange, SourceLabels, Tone};
use super::menu_record;
use super::notice::{details_button, error_detail, notice, notice_with, notice_with_disclosure};
use super::registry::{
    self, ChooseLogLevels, CycleLogLevels, DragSelection, JumpToEnd, NextMatch, OpenNewLogs,
    OpenPodLogs, PrevMatch, ReconnectLogs, RetryPodStream, SaveLines, SaveScope, SelectLine,
    SetLogContext, ToggleExclude, ToggleGrouped, ToggleLogRegex, ToggleMatchingOnly, TogglePause,
    ToggleSources, ToggleTimestamps, ToggleWrap,
};
use super::theme;
use crate::ui::text_size::at_base;
use save::{OffThread, SaveSlot, SaveSlots};

/// The height of one unwrapped log line.
pub const LINE_HEIGHT: f32 = 18.;
/// Lines kept above a line scrolled into view (a match, the selection's head).
const REVEAL_CONTEXT: usize = 3;
/// How long a search query must stay unchanged before the buffer is scanned for it.
const SEARCH_DELAY: std::time::Duration = std::time::Duration::from_millis(150);
/// A search at most this many lines behind catches up on the UI thread when the tab is drawn
/// (well under a millisecond); further behind, a tab hidden while its pod was busy, the scan
/// runs on the core's threads.
pub const CATCH_UP_ON_UI: u64 = 20_000;
/// How long a copy or save note stays under the toolbar.
pub const NOTE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(4);

/// What a log tab shows: a pod's container or a workload's pods on a cluster, and whether it is
/// the previous (terminated) instance. Opening the same request again shows the existing tab.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct LogRequest {
    pub cluster: ClusterId,
    pub subject: LogSubject,
    pub previous: bool,
}

impl LogRequest {
    /// Follow the current instance; read the previous one to its end.
    pub fn options(&self) -> LogOptions {
        LogOptions {
            follow: !self.previous,
            previous: self.previous,
            ..LogOptions::default()
        }
    }
}

/// What a save writes, captured when the user asked for it (as shown then).
#[derive(Clone)]
struct PendingSave {
    scope: SaveScope,
    format: LineFormat,
    held: Arc<OffThread<HeldSave>>,
    selection: Option<LineSelection>,
    /// Where a failure is reported if the tab has closed by then.
    window: AnyWindowHandle,
}

/// What a save keeps alive until it ends, and its place among the saves under way.
struct HeldSave {
    lines: flint_core::LogLines,
    matches: Vec<LineId>,
    _slot: SaveSlot,
}

/// A line under the toolbar after a copy or a save. A muted one times out
/// ([`NOTE_TIMEOUT`]); any one goes when the selection changes or another note comes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Note {
    pub tone: Tone,
    pub text: String,
}

pub struct LogView {
    request: LogRequest,
    /// The text size the lines were last measured at: a change measures them again.
    measured_rem: Pixels,
    /// How far back the session reads. Part of the tab, not of its request: changing it reopens
    /// the stream in place ([`LogView::set_range`]).
    range: LogRange,
    /// The displayed lines still belong to the preceding session.
    retaining_range: bool,
    core: CoreHandle,
    /// Dropping the view drops the session, which stops the stream.
    session: LogSession,
    /// The snapshot drawn. The list has exactly one item per line in it.
    snapshot: Arc<LogSnapshot>,
    /// When the state shown began: when a failed tab failed, for its copied error.
    state_since: Timestamp,
    show_error_details: bool,
    /// Why Reconnect cannot run now (`Workspace::sessions_blocked`): disabled, saying so.
    reconnect_blocked: Option<String>,
    /// Why Reconnect would read another connection than this tab's: refused, with Open New Logs in
    /// its place.
    reconnect_moved: Option<String>,
    /// Another range was refused for [`Self::reconnect_moved`], which the notice then says of a
    /// running tab too.
    reread_refused: bool,
    /// The connection it was opened on, for a session not bound to one ([`Self::opened_on`]).
    opened_on: Option<ReadOn>,
    /// The ended tab it goes on from, if any.
    continues: Option<continued::Since>,
    /// The first row and the line above it, as last measured.
    continued_drawn: Option<(Option<LineId>, String)>,
    list: ListState,
    timestamps: bool,
    /// Show workload lines' `[pod/container]` prefix (on by default; pod sessions have none).
    sources: bool,
    /// Show a workload's lines grouped by pod, not merged in one timeline (the default).
    grouped: bool,
    /// The tab's order changed while a filter is shown: the snapshot stays in the order the
    /// filter's rows are in until the filter found again for the new order lands, so a row
    /// is never looked up with a key of another order ([`LogView::switch_order`]).
    order_pending: bool,
    wrap: bool,
    /// Paused with the Pause button or key.
    user_paused: bool,
    /// Paused because a selection started; cleared with the selection, or by resuming.
    selection_paused: bool,
    selection: Option<LineSelection>,
    /// A mouse selection is being dragged.
    pub(in crate::ui) drag_selecting: bool,
    query: SearchQuery,
    search: LogSearch,
    /// The matches among the rows shown in a filtered tab, kept until the search or the rows
    /// change ([`LogView::shown_matches`]).
    shown_matches: std::cell::RefCell<
        Option<(
            actions::ShownMatchesKey,
            Arc<std::collections::VecDeque<flint_core::LineKey>>,
        )>,
    >,
    /// The search's matches in the lines drawn, kept per line and bounded per frame.
    highlights: std::cell::RefCell<log_model::LineHighlights>,
    /// The background scan of long lines drawn whole, for their regex highlights.
    whole_line_scan: filter::ScanStop,
    whole_line_scanning: bool,
    _whole_lines: Task<()>,
    /// Bumped with every query, so a slow first scan of an old query is dropped.
    search_generation: u64,
    /// A scan of `search` runs on the core's threads: the first of `query`, or a long
    /// catch-up.
    searching: bool,
    /// Stops the scan of `search` on the core's threads once it is superseded or the tab closes.
    search_scan: filter::ScanStop,
    /// Read the search as a regular expression.
    regex: bool,
    /// Why the search's pattern cannot be used, in words for the toolbar.
    pattern_error: Option<String>,
    current_match: Option<LineId>,
    /// Show only the lines matching the search, with `context` lines around each (UP-48).
    matching_only: bool,
    /// The text whose lines are hidden, and its field.
    exclude: exclude::Exclude,
    /// Which severities are shown.
    levels: LevelChoice,
    /// Lines shown before and after each line a filter shows.
    context: usize,
    /// The filtered view's rows, while a filter is on ([`LogView::is_filtered`]); the list has
    /// one item per row then.
    filter: Option<LogFilter>,
    /// The first scan of a new filter runs on the core's threads; `filter` (or every line)
    /// stays on screen until it lands.
    filtering: bool,
    /// A long catch-up of `filter` (a tab far behind, after a pause) runs on the core's
    /// threads; the rows shown stay until it lands.
    catching_up: bool,
    _catch_up: Task<()>,
    /// Stops the filter's scan on the core's threads once it is superseded or the tab closes.
    filter_scan: filter::ScanStop,
    /// Bumped with every new filter, so a slow scan of an old one is dropped.
    filter_generation: u64,
    /// Bumped whenever `filter` is replaced (a scan or catch-up landing, the filter turned
    /// off), so what was found from the old rows is found again ([`LogView::shown_matches`]).
    rows_generation: u64,
    /// Where the list was when a filter left it with no rows: where it goes back to when rows
    /// return, unless the tail is followed meanwhile.
    held_anchor: Option<LineId>,
    _filter: Task<()>,
    search_input: Entity<InputState>,
    note: Option<Note>,
    /// Clears a muted note after [`NOTE_TIMEOUT`]; replaced with every note.
    _note_timer: Task<()>,
    /// Short pod prefixes and their colours (workload sessions).
    labels: SourceLabels,
    /// The time zone timestamps show in: the system's, else UTC.
    tz: TimeZone,
    /// What the timestamps toggle calls that zone: "local time (Europe/Rome)", or UTC said as
    /// such when the system's could not be read.
    tz_name: String,
    /// Tracks the tab's bounds, so the toolbar knows how much fits.
    bounds: ScrollHandle,
    /// The width the toolbar was laid out for; it is known only after layout, so a change
    /// draws again.
    laid_out_width: Option<f32>,
    focus: FocusHandle,
    _pump: Task<()>,
    _search: Task<()>,
    _subscriptions: Vec<Subscription>,
    #[cfg(test)]
    test_trim_cutoff: Option<u64>,
    /// Steps the list took one by one, for tests that bound them.
    #[cfg(test)]
    pub(super) list_steps: usize,
}

/// Shared by the log and Helm text searches.
pub(super) fn match_highlight(current: bool, theme: &Theme) -> HighlightStyle {
    if current {
        HighlightStyle {
            color: Some(theme.foreground),
            background_color: Some(theme::log_current_match(theme)),
            font_weight: Some(FontWeight::BOLD),
            underline: Some(UnderlineStyle {
                thickness: px(1.),
                color: Some(theme.warning),
                wavy: false,
            }),
            ..Default::default()
        }
    } else {
        HighlightStyle {
            color: Some(theme.foreground),
            background_color: Some(theme::log_match(theme)),
            ..Default::default()
        }
    }
}

impl LogView {
    /// Says why Reconnect cannot run, or `None` once it can.
    pub(super) fn set_reconnect_blocked(&mut self, why: Option<String>, cx: &mut Context<Self>) {
        if self.reconnect_blocked != why {
            self.reconnect_blocked = why;
            cx.notify();
        }
    }

    /// Says why Reconnect would read another connection than this tab's, or `None`.
    pub(super) fn set_reconnect_moved(&mut self, why: Option<String>, cx: &mut Context<Self>) {
        if self.reconnect_moved != why {
            self.reread_refused &= why.is_some();
            self.reconnect_moved = why;
            cx.notify();
        }
    }

    /// Notes the connection the tab was opened on.
    pub(super) fn set_opened_on(&mut self, on: Option<ReadOn>) {
        self.opened_on = on;
    }

    /// The whole connection the tab was opened on, the only one Reconnect reads again: what its
    /// session is bound to, else what its context was on then. `None` when that was not known.
    pub(super) fn opened_on(&self) -> Option<&ReadOn> {
        self.session.read_on().or(self.opened_on.as_ref())
    }

    #[cfg(test)]
    pub(super) fn session_options(&self) -> &LogOptions {
        self.session.options()
    }

    /// The note in the notice line, if any.
    #[cfg(test)]
    pub(super) fn note_text(&self) -> Option<String> {
        self.note.as_ref().map(|note| note.text.clone())
    }

    /// What the session is bound to.
    #[cfg(test)]
    pub(super) fn session_read_on(&self) -> Option<&ReadOn> {
        self.session.read_on()
    }

    /// Whether the tab offers Open New Logs: its context is on another connection, and it ended or
    /// could not read again. Also where Reconnect cannot help, as another user may read them.
    pub(super) fn offers_new_logs(&self) -> bool {
        self.reconnect_moved.is_some() && (self.has_ended() || self.reread_refused)
    }

    /// Why this tab may not read its logs again: what every new read of an open tab asks first. Its
    /// context is on another connection, or its session is over and its cluster takes no new one,
    /// which reading again would connect. A session still running reads on as it does.
    fn reread_refusal(&self) -> Option<&String> {
        let over = self.has_ended() || !self.session.can_retry();
        let blocked = self.reconnect_blocked.as_ref().filter(|_| over);
        self.reconnect_moved.as_ref().or(blocked)
    }

    /// What the notice says once the context is on another connection, with the way on beside it.
    fn moved_notice(&self, theme: &Theme) -> Option<AnyElement> {
        let why = self.reconnect_moved.as_ref()?;
        self.offers_new_logs().then(|| {
            notice_with(
                "log-moved",
                refused(Opening::ReconnectLogs, why),
                theme.warning,
                theme::retry_button("log-open-new", OpenNewLogs)
                    .label("Open New Logs")
                    .tab_stop(false)
                    .tooltip(
                        "Read these logs on the connection its context has now, in a tab of its own",
                    ),
            )
            .test_support()
            .into_any_element()
        })
    }

    /// What an ended or failed tab offers beside its headline.
    fn error_controls(&self) -> Option<Div> {
        let copy = self.has_error();
        let reconnect = self.can_restart();
        (copy || reconnect).then(|| {
            h_flex()
                .flex_none()
                .gap_1()
                .when(copy, |el| {
                    el.child(details_button(
                        "log-toggle-details",
                        self.show_error_details,
                    ))
                    .child(theme::copy_error_button("log-copy-error"))
                })
                .when(reconnect, |el| el.child(self.reconnect_button()))
        })
    }

    /// Reconnect Logs, in an ended or failed tab's banner. Disabled, saying why, while the
    /// tab's cluster takes no new sessions.
    fn reconnect_button(&self) -> Button {
        let button = theme::retry_button("log-reconnect", ReconnectLogs)
            .label("Reconnect")
            .tab_stop(false);
        match self
            .reconnect_blocked
            .as_ref()
            .or(self.reconnect_moved.as_ref())
        {
            Some(why) => button.disabled(true).tooltip(why.clone()),
            None => button.tooltip(format!(
                "Open the logs again in a new tab beside this one ({})",
                registry::key_hint("secondary-r")
            )),
        }
    }

    /// The tab for `request`, on the server its context shows when the core takes it.
    #[cfg(test)]
    pub fn new(
        core: CoreHandle,
        request: LogRequest,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let session = core.open_logs(&request.cluster, request.subject.clone(), request.options());
        Self::with_session(core, session, request, window, cx)
    }

    /// The tab for `request` on its context at `server`, as the cluster list shows it now: the
    /// server the tab is labelled with, which the session is pinned to (UP-06).
    pub fn at(
        core: CoreHandle,
        request: LogRequest,
        server: Option<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let session = core.open_logs_at(
            &request.cluster,
            server.as_deref(),
            request.subject.clone(),
            request.options(),
        );
        Self::with_session(core, session, request, window, cx)
    }

    /// The tab for `request` on what its object was read on: the session reads nothing unless
    /// the context is still on that server and whole definition when the core takes it.
    pub fn read_on(
        core: CoreHandle,
        request: LogRequest,
        read_on: flint_core::handle::ReadOn,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let session = core.open_logs_read(
            &request.cluster,
            read_on,
            request.subject.clone(),
            request.options(),
        );
        Self::with_session(core, session, request, window, cx)
    }

    /// As [`Self::read_on`], for a tab on one pod: it reads only the pod with `uid`.
    pub fn read_on_pod(
        core: CoreHandle,
        request: LogRequest,
        target: flint_core::LogTarget,
        (read_on, uid): (flint_core::handle::ReadOn, String),
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let session =
            core.open_pod_logs_read(&request.cluster, read_on, target, uid, request.options());
        Self::with_session(core, session, request, window, cx)
    }

    fn with_session(
        core: CoreHandle,
        session: LogSession,
        request: LogRequest,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let pump = Self::pump(&session, cx);
        let list = ListState::new(0, ListAlignment::Top, px(LINE_HEIGHT * 20.));
        list.set_follow_mode(FollowMode::Tail);
        // Redraw the toolbar's Jump button when scrolling starts or stops following.
        let was_following = Rc::new(Cell::new(true));
        let weak = cx.weak_entity();
        list.set_scroll_handler(move |event, _, cx| {
            if was_following.replace(event.is_following_tail) != event.is_following_tail {
                let _ = weak.update(cx, |_, cx| cx.notify());
            }
        });
        let search_input = cx.new(|cx| InputState::new(window, cx).placeholder("Search…"));
        let on_search =
            cx.subscribe_in(
                &search_input,
                window,
                |this, input, event, window, cx| match event {
                    InputEvent::Change => {
                        let text = input.read(cx).value().to_string();
                        this.set_query(text, cx);
                    }
                    // Enter and Shift-Enter run NextMatch's and PrevMatch's handlers (this listener
                    // holds the view, so it cannot go through the registry's guards).
                    InputEvent::PressEnter { shift, .. } => {
                        if *shift {
                            this.prev_match(&PrevMatch, window, cx);
                        } else {
                            this.next_match(&NextMatch, window, cx);
                        }
                    }
                    _ => {}
                },
            );
        let (exclude, on_exclude) = exclude::Exclude::new(window, cx);
        let snapshot = session.peek();
        let (tz, tz_name) = log_model::system_zone();
        LogView {
            reconnect_blocked: None,
            reconnect_moved: None,
            reread_refused: false,
            opened_on: None,
            continues: None,
            continued_drawn: None,
            request,
            range: LogRange::default(),
            retaining_range: false,
            core,
            session,
            state_since: Timestamp::now(),
            show_error_details: false,
            snapshot: Arc::new(LogSnapshot {
                lines: Default::default(),
                ..(*snapshot).clone()
            }),
            list,
            measured_rem: window.rem_size(),
            timestamps: false,
            sources: true,
            grouped: false,
            order_pending: false,
            wrap: false,
            user_paused: false,
            selection_paused: false,
            selection: None,
            drag_selecting: false,
            query: SearchQuery::default(),
            search: LogSearch::default(),
            shown_matches: Default::default(),
            highlights: Default::default(),
            whole_line_scan: Default::default(),
            whole_line_scanning: false,
            _whole_lines: Task::ready(()),
            search_generation: 0,
            searching: false,
            search_scan: Default::default(),
            regex: false,
            pattern_error: None,
            current_match: None,
            matching_only: false,
            exclude,
            levels: LevelChoice::All,
            context: 0,
            filter: None,
            filtering: false,
            catching_up: false,
            _catch_up: Task::ready(()),
            filter_scan: Default::default(),
            filter_generation: 0,
            rows_generation: 0,
            held_anchor: None,
            _filter: Task::ready(()),
            search_input,
            note: None,
            _note_timer: Task::ready(()),
            labels: SourceLabels::default(),
            tz,
            tz_name,
            bounds: ScrollHandle::new(),
            laid_out_width: None,
            focus: cx.focus_handle(),
            _pump: pump,
            _search: Task::ready(()),
            _subscriptions: vec![on_search, on_exclude],
            #[cfg(test)]
            test_trim_cutoff: None,
            #[cfg(test)]
            list_steps: 0,
        }
    }

    fn pump(session: &LogSession, cx: &mut Context<Self>) -> Task<()> {
        let mut updates = session.updates();
        cx.spawn(async move |this, cx| {
            while updates.changed().await {
                let snapshot = updates.latest();
                if this
                    .update(cx, |view, cx| view.set_snapshot(snapshot, cx))
                    .is_err()
                {
                    break;
                }
            }
        })
    }

    pub(super) fn request(&self) -> &LogRequest {
        &self.request
    }

    #[cfg(test)]
    pub fn snapshot(&self) -> &Arc<LogSnapshot> {
        &self.snapshot
    }

    /// Stops reading the session, so a test can feed snapshots by hand.
    #[cfg(test)]
    pub fn stop_streaming(&mut self) {
        self._pump = Task::ready(());
    }

    /// Reads the new range alongside the earlier snapshot until replacement lines arrive.
    pub(super) fn set_range(&mut self, range: LogRange, cx: &mut Context<Self>) {
        if range == self.range && !(self.retaining_range && self.has_ended()) {
            return;
        }
        if let Some(why) = self.reread_refusal().cloned() {
            self.clear_note();
            self.reread_refused = self.reconnect_moved.is_some();
            if !self.reread_refused {
                let why = refused(Opening::ReconnectLogs, &why);
                self.set_note(Tone::Warning, why, cx);
            }
            cx.notify();
            return;
        }
        self.range = range;
        let shown = self.session.is_shown();
        let opened_on = self.opened_on.clone();
        self.session = self.core.reopen_log_range(&self.session, range, opened_on);
        self.session.set_shown(shown);
        self._pump = Self::pump(&self.session, cx);
        self.retaining_range = true;
        self.sync_pause();
        self.clear_note();
        self.show_error_details = false;
        self.set_snapshot(self.session.peek(), cx);
    }

    /// The new session starts numbering lines from zero. Discard everything keyed by old ids
    /// together, before installing its first lines.
    fn swap_range(&mut self, first: &LogSnapshot, cx: &mut Context<Self>) {
        self.retaining_range = false;
        let old = std::mem::replace(
            &mut self.snapshot,
            Arc::new(LogSnapshot {
                lines: Default::default(),
                ..first.clone()
            }),
        );
        cx.background_spawn(async move { drop(old) }).detach();
        self.list.reset(0);
        self.end_selection();
        self.current_match = None;
        self.held_anchor = None;
        self.sync_pause();
        // Matches and rows found in the old lines are of no use: both start again, the filter
        // before the new session's first lines come, so none it hides is ever shown.
        self.restart_filter_empty();
        self.requery(cx);
    }

    /// Takes in a newer snapshot of the session: splices the list and keeps the selection on the
    /// lines still present. The search catches up when the tab is drawn
    /// ([`LogView::catch_up_search`]).
    pub fn set_snapshot(&mut self, snapshot: Arc<LogSnapshot>, cx: &mut Context<Self>) {
        self.take_snapshot(snapshot, cx);
        // An ended session has nothing to hold back: show every line, and drop the pause.
        if self.snapshot.state.has_ended() && self.is_paused() {
            self.user_paused = false;
            self.selection_paused = false;
            self.sync_pause();
        }
        cx.notify();
    }

    /// The first line the session still holds after a trim.
    fn trim_cutoff(&self) -> u64 {
        #[cfg(test)]
        if let Some(cutoff) = self.test_trim_cutoff {
            return cutoff;
        }
        self.session.trim_cutoff()
    }

    #[cfg(test)]
    pub fn set_trim_cutoff(&mut self, cutoff: u64) {
        self.test_trim_cutoff = Some(cutoff);
    }

    /// Before a frame: removes rows a trim dropped whose snapshot has not arrived yet.
    fn drop_trimmed_rows(&mut self, cx: &mut Context<Self>) {
        if !self.retaining_range && starts_before(&self.snapshot.lines, self.trim_cutoff()) {
            self.take_snapshot(self.snapshot.clone(), cx);
        }
    }

    fn take_snapshot(&mut self, snapshot: Arc<LogSnapshot>, cx: &mut Context<Self>) {
        if snapshot.state != self.snapshot.state {
            self.state_since = Timestamp::now();
        }
        // A snapshot queued before a trim must not bring its lines back. Its blocks are let go
        // off the UI thread.
        let cutoff = self.trim_cutoff();
        let snapshot = if starts_before(&snapshot.lines, cutoff) {
            let kept = Arc::new(LogSnapshot {
                lines: snapshot.lines.trimmed(cutoff),
                trimmed: true,
                ..(*snapshot).clone()
            });
            cx.background_spawn(async move { drop(snapshot) }).detach();
            kept
        } else {
            snapshot
        };
        if self.retaining_range {
            if snapshot.lines.is_empty() && !self.snapshot.lines.is_empty() {
                // Both sessions start at id zero. Only the new stream's status applies to the
                // old rows. In particular its trim cutoff and search results do not.
                self.snapshot = Arc::new(LogSnapshot {
                    lines: self.snapshot.lines.clone(),
                    trimmed: self.snapshot.trimmed,
                    ..(*snapshot).clone()
                });
                return;
            }
            self.swap_range(&snapshot, cx);
        }
        // Lines are shown in the order the tab is set to: ordering them is a flag, not a copy.
        // With a filter's rows still in the old order, in that one until the new rows land.
        let order = if self.order_pending {
            self.snapshot.lines.order()
        } else {
            self.log_order()
        };
        let snapshot = if snapshot.lines.is_ordered_as(order) {
            snapshot
        } else {
            Arc::new(LogSnapshot {
                lines: snapshot.lines.ordered(order),
                ..(*snapshot).clone()
            })
        };
        // Where the reader is, found before the rows change: a list that starts over keeps a
        // reader who is not following the tail there.
        let reader = |view: &Self| {
            (
                view.scroll_anchor(),
                view.list.logical_scroll_top().offset_in_item,
            )
        };
        let filtered_place = self.filter.is_some().then(|| {
            let (anchor, offset) = reader(self);
            // A top row the trim drops gives way to the first row after it that stays, or the
            // last one before it when none after it does.
            let first = snapshot.lines.first_id();
            match anchor {
                Some(id) if id < first => {
                    let top = self.list.logical_scroll_top().item_ix;
                    let kept = self.filter_rows().and_then(|rows| {
                        let top = top.min(rows.len());
                        let stays = |key: &&flint_core::LineKey| key.id() >= first;
                        rows.range(top..)
                            .find(stays)
                            .or_else(|| rows.range(..top).rev().find(stays))
                            .map(|key| key.id())
                    });
                    (kept, px(0.))
                }
                _ => (anchor, offset),
            }
        });
        let old = &self.snapshot.lines;
        let new = &snapshot.lines;
        // A filtered list follows its rows instead ([`LogView::catch_up_filter`]); rows of
        // lines that left the buffer go at once, so the list never starts with a missing row.
        // Too many steps for one frame (a trim of one of two interleaved pods), and it starts
        // over instead.
        let change = if let Some(filter) = &mut self.filter {
            filter.evict(new.first_id());
            let edits = filter.take_edits();
            log_model::edits_change(edits, filter.rows().len())
        } else {
            log_model::lines_change(old, new)
        };
        let place = (matches!(change, ListChange::Reset(_)) && !self.snapshot.lines.is_empty())
            .then(|| filtered_place.unwrap_or_else(|| reader(self)));
        match change {
            ListChange::Unchanged => {}
            ListChange::Splice { evicted, appended } => {
                if evicted > 0 {
                    self.list.splice(0..evicted, 0);
                    // The new first line may gain a day separator.
                    if self.timestamps && self.list.item_count() > 0 {
                        self.list.remeasure_items(0..1);
                    }
                }
                if appended > 0 {
                    let end = self.list.item_count();
                    self.list.splice(end..end, appended);
                }
            }
            ListChange::Edits(edits) => self.apply_edits(&edits),
            ListChange::Reset(count) => self.list.reset(count),
        }
        if self.show_error_details && self.snapshot.state != snapshot.state {
            self.show_error_details = false;
        }
        let previous = std::mem::replace(&mut self.snapshot, snapshot);
        let previous_lines = previous.lines.clone();
        if let Some((Some(id), offset)) = place {
            self.scroll_back_to(Some(id));
            if let Some(ix) = self.row_index(id) {
                self.list.scroll_to(ListOffset {
                    item_ix: ix,
                    offset_in_item: offset,
                });
            }
        }
        if previous.lines.first_id() < self.snapshot.lines.first_id() {
            cx.background_spawn(async move { drop(previous) }).detach();
        }
        if let Some(pods) = &self.snapshot.pods
            && self.labels.learn(pods)
            && self.wrap
        {
            self.list.remeasure();
        }
        let lines = self.snapshot.lines.clone();
        if let Some(selection) = self.selection {
            // In a display order a line that arrives after a pause can land between the ends
            // of the selection: it was never selected, so the selection ends. Arrival order
            // only appends.
            self.selection = (lines.order() == LogOrder::Arrival
                || lines.end_id() == previous_lines.end_id())
            .then(|| selection.clamp_since(&lines, &previous_lines))
            .flatten();
            if self.selection.is_none() {
                self.end_selection();
            }
        }
        if self.current_match.is_some_and(|id| !lines.contains(id)) {
            self.current_match = None;
        }
    }

    /// Whether this tab is the one shown, for the shared log memory budget (see the dock).
    pub fn set_shown(&self, shown: bool) {
        self.session.set_shown(shown);
    }

    #[cfg(test)]
    pub fn is_shown(&self) -> bool {
        self.session.is_shown()
    }

    /// Whether the session reads a workload's pods, whose lines carry a source.
    pub fn is_workload(&self) -> bool {
        matches!(self.request.subject, LogSubject::Workload(_))
    }

    /// The order the lines are shown in: a workload's merged into one timeline or grouped by
    /// pod, a pod's as they were read.
    pub fn log_order(&self) -> LogOrder {
        match (self.is_workload(), self.grouped) {
            (false, _) => LogOrder::Arrival,
            (true, false) => LogOrder::Merged,
            (true, true) => LogOrder::Grouped,
        }
    }

    /// Shows the lines in `order` at once, on the lines already read: the list starts over with
    /// the line at its top still at its top, and the search and the filter find their lines
    /// again in the new order.
    pub(super) fn set_grouped(&mut self, grouped: bool, cx: &mut Context<Self>) {
        if !self.is_workload() || self.grouped == grouped {
            return;
        }
        self.grouped = grouped;
        // A range of lines in one order is other lines in the other: it would copy and save
        // lines that were never selected.
        self.end_selection();
        if self.is_filtered() {
            // The rows shown are in the old order until the filter found again lands, and so
            // are the lines they are looked up in: both change then, together.
            self.order_pending = true;
            self.refilter(None, cx);
            cx.notify();
            return;
        }
        let anchor = self.scroll_anchor();
        self.switch_order();
        let rows = self.row_count();
        self.list.reset(rows);
        self.scroll_back_to(anchor);
        self.requery(cx);
        self.refilter(None, cx);
        cx.notify();
    }

    /// Takes the snapshot to the order the tab is set to, and drops what was found from the
    /// lines in the old order. The caller takes the list to the new rows and searches again.
    pub(super) fn switch_order(&mut self) {
        self.order_pending = false;
        // A selection made in the old order (a filtered tab stays selectable until its new rows
        // land) is a range of other lines in the new one.
        self.end_selection();
        let lines = self.snapshot.lines.ordered(self.log_order());
        self.snapshot = Arc::new(LogSnapshot {
            lines,
            ..(*self.snapshot).clone()
        });
        // What was found from the lines in the old order: the rows shown now are of no use.
        self.rows_generation += 1;
        *self.shown_matches.borrow_mut() = None;
    }

    /// How lines are shown, copied and saved now.
    pub fn format(&self) -> LineFormat {
        LineFormat {
            timestamps: self.timestamps,
            source: self.sources && self.is_workload(),
        }
    }

    /// Searches for `text` from now on: the first scan runs on the core's threads. The search
    /// covers workload sources while their prefix is shown.
    fn set_query(&mut self, text: String, cx: &mut Context<Self>) {
        let query = SearchQuery {
            sources: self.format().source,
            regex: self.regex,
            ..SearchQuery::new(text)
        };
        if query == self.query {
            return;
        }
        self.pattern_error = query.pattern_error().map(|e| e.to_string());
        self.query = query.clone();
        self.current_match = None;
        self.search_generation += 1;
        self.search_scan.stop();
        self.stop_whole_line_scan();
        self.search = LogSearch::new(query.clone());
        // The matching lines shown follow the search, once it has stayed for a moment; a filter
        // of the old query on its way is dropped, and what is shown stays until the new one
        // lands.
        if self.matching_only {
            self.refilter(Some(SEARCH_DELAY), cx);
        }
        if query.text.is_empty() {
            self.searching = false;
            self._search = Task::ready(());
            cx.notify();
            return;
        }
        // Typing replaces the scan: only a query that stays for a moment scans the buffer.
        self.scan(LogSearch::new(query), Some(SEARCH_DELAY), cx);
        cx.notify();
    }

    /// Searches again for the same text, after something about how it is read changed.
    fn requery(&mut self, cx: &mut Context<Self>) {
        let text = std::mem::take(&mut self.query.text);
        self.query = SearchQuery::default();
        self.set_query(text, cx);
        cx.notify();
    }

    /// Brings `search` up to the lines shown on the core's threads, after `delay`. Its result
    /// is dropped if the query changed meanwhile; lines that arrived meanwhile are caught up
    /// with when the tab is drawn next.
    fn scan(
        &mut self,
        search: LogSearch,
        delay: Option<std::time::Duration>,
        cx: &mut Context<Self>,
    ) {
        self.searching = true;
        self.search_scan.watch(search.cancel_handle());
        let generation = self.search_generation;
        let core = self.core.clone();
        self._search = cx.spawn(async move |this, cx| {
            if let Some(delay) = delay {
                cx.background_executor().timer(delay).await;
            }
            let Ok(lines) = this.read_with(cx, |view, _| view.snapshot.lines.clone()) else {
                return;
            };
            let search = core.search_logs(search, lines).await;
            let _ = this.update(cx, |view, cx| {
                if view.search_generation == generation {
                    view.search = search;
                    view.searching = false;
                    view.search_scan.finished();
                    cx.notify();
                }
            });
        });
    }

    /// Brings the search up to the lines shown before the tab is drawn (actions that use its
    /// matches catch up at once: [`LogView::catch_up_now`]). Snapshots do not scan, so a hidden tab scans nothing until it is shown again; then
    /// it catches up at once, or on the core's threads when it is more than
    /// [`CATCH_UP_ON_UI`] lines behind. Nothing to do while a scan runs: it catches up when it
    /// lands.
    fn catch_up_search(&mut self, budget: &mut filter::UiScanBudget, cx: &mut Context<Self>) {
        if self.searching {
            return;
        }
        if self.search_fits_ui(budget) {
            self.search.update(&self.snapshot.lines);
        } else {
            self.scan(self.search.clone(), None, cx);
        }
    }

    /// Whether the search can catch up on the UI thread, within `budget`.
    fn search_fits_ui(&self, budget: &mut filter::UiScanBudget) -> bool {
        let lines = &self.snapshot.lines;
        self.query.text.is_empty()
            || filter::catch_up_fits_ui(&self.query, self.search.pending(lines), lines, budget)
    }

    /// Brings the search up to the lines shown before an action uses its matches, and says
    /// whether it did. A catch-up too long for the UI thread goes to the core's threads, and
    /// the action is refused until it lands ([`LogView::has_matches`]).
    fn catch_up_now(&mut self, cx: &mut Context<Self>) -> bool {
        if self.searching {
            return false;
        }
        if self.search_fits_ui(&mut filter::UiScanBudget::default()) {
            self.search.update(&self.snapshot.lines);
            return true;
        }
        self.scan(self.search.clone(), None, cx);
        cx.notify();
        false
    }

    /// Pauses delivery while the user paused or is selecting.
    fn sync_pause(&self) {
        self.session
            .set_paused(self.user_paused || (self.selection_paused && !self.retaining_range));
    }

    pub fn is_paused(&self) -> bool {
        self.user_paused || self.selection_paused
    }

    /// Whether the session follows new lines (not the previous instance's logs).
    pub fn follows(&self) -> bool {
        self.request.options().follow
    }

    /// Whether Pause applies: the session follows and has not ended.
    pub fn can_pause(&self) -> bool {
        self.follows() && !self.has_ended()
    }

    /// Nothing more will come.
    pub fn has_ended(&self) -> bool {
        self.snapshot.state.has_ended()
    }

    /// What the toolbar's menus offer now.
    fn menu_facts(&self) -> log_model::MenuFacts {
        log_model::MenuFacts {
            timestamps: self.timestamps,
            workload: self.is_workload(),
            sources: self.sources,
            grouped: self.grouped,
            wrap: self.wrap,
            can_save: self.has_lines() && !self.filter_pending(),
            has_matches: self.has_matches(),
            has_selection: self.has_selection(),
            levels: self.levels,
            regex: self.regex,
            matching_only: self.matching_only,
            excluding: self.exclude.on,
            excluded: self.exclude_query().is_some(),
            context: self.filter_spec().picks_lines().then_some(self.context),
            range: self.range,
            range_pending: self.retaining_range,
        }
    }

    /// How far back the tab reads, in words: a workload tab's newest lines are per container.
    pub(super) fn range_text(&self) -> String {
        log_model::range_text(self.range, self.is_workload())
    }

    /// The server the session is pinned to, as it was opened: `None` for a test's tab that
    /// takes the server its context points at.
    #[cfg(test)]
    pub(in crate::ui) fn pinned_server(&self) -> Option<Option<&str>> {
        self.session.pinned_server()
    }

    /// Whether pod `pod` with uid `uid` is still among the pods this workload tab reads, as
    /// its newest snapshot says: a pod recreated under the same name has another uid.
    pub(in crate::ui) fn reads_pod(&self, pod: &str, uid: &str) -> bool {
        self.snapshot.pods.as_ref().is_some_and(|pods| {
            pods.streams
                .iter()
                .any(|s| s.source.pod() == pod && s.uid == uid)
        })
    }

    /// Reads the stream of `pod`'s `container` again if it failed, and no other: the workload
    /// session's own streams, so on the connection this tab opened on.
    pub(in crate::ui) fn retry_stream(&self, pod: &str, uid: &str, container: &str) {
        self.session.retry_stream(pod, uid, container);
    }

    /// Whether the tab's session can still take a retry: not once it was stopped (its cluster
    /// disconnected), when the tab is reopened instead.
    pub(in crate::ui) fn can_retry(&self) -> bool {
        self.session.can_retry()
    }

    /// How lines are drawn now.
    fn line_view(&self) -> log_model::LineView<'_> {
        log_model::LineView {
            format: self.format(),
            labels: &self.labels,
            tz: &self.tz,
        }
    }

    /// Selects `selection`, pausing when a selection starts, and focuses the tab.
    fn select(
        &mut self,
        selection: LineSelection,
        reveal: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        // Selecting pauses following, also after a resume while lines stayed selected.
        if self.follows() && !self.is_paused() {
            self.selection_paused = true;
            self.sync_pause();
        }
        if self.selection != Some(selection) {
            self.clear_note();
        }
        self.selection = Some(selection);
        if reveal {
            self.reveal(selection.head);
        }
        window.focus(&self.focus, cx);
        cx.notify();
    }

    /// Drops the selection, and resumes if only the selection paused.
    fn end_selection(&mut self) {
        if self.selection.is_some() {
            self.clear_note();
        }
        self.selection = None;
        self.drag_selecting = false;
        if self.selection_paused {
            self.selection_paused = false;
            self.sync_pause();
        }
    }

    /// Scrolls `id` into view and stops following, so the next frame does not snap back.
    ///
    /// By index, not by `scroll_to_reveal_item`: that measures the way by the heights of the rows
    /// in between, and rows never drawn have none yet, so a far jump could stop short.
    fn reveal(&mut self, id: LineId) {
        let Some(ix) = self.row_index(id) else {
            return;
        };
        self.list.pause_following_tail();
        let shown = self.list.item_is_above_viewport(ix) == Some(false)
            && self.list.item_is_below_viewport(ix) == Some(false);
        if !shown {
            // A few lines of context above the target.
            self.list.scroll_to(ListOffset {
                item_ix: ix.saturating_sub(REVEAL_CONTEXT),
                offset_in_item: px(0.),
            });
        }
    }

    /// Where the save dialog opens: Downloads, else the home folder.
    pub(super) fn save_dir() -> PathBuf {
        match std::env::home_dir() {
            Some(home) if home.join("Downloads").is_dir() => home.join("Downloads"),
            Some(home) => home,
            None => std::env::temp_dir(),
        }
    }

    /// Says the file is written as shown and not redacted, then asks where to save and writes
    /// the lines `scope` names, as they were shown when the action ran.
    fn save(
        &mut self,
        scope: SaveScope,
        timestamps: Option<bool>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        // Only the matches depend on the search: Save All and Save Selection do not wait for it.
        if scope == SaveScope::Matches && !self.catch_up_now(cx) {
            self.set_note(Tone::Muted, "Still searching…".to_owned(), cx);
            return;
        }
        let Some(slot) = cx.default_global::<SaveSlots>().take() else {
            self.set_note(
                Tone::Danger,
                "Other log saves are still running. Try again when one finishes.".to_owned(),
                cx,
            );
            cx.notify();
            return;
        };
        let asked = scope;
        // A filtered tab writes the rows it shows: all of them, the selected ones, or the
        // matches among them, as a list of lines.
        let (scope, matches) = match (self.filter_rows(), scope) {
            (None, SaveScope::Matches) => (
                scope,
                self.search.matches().iter().map(|key| key.id()).collect(),
            ),
            (None, _) => (scope, Vec::new()),
            (Some(rows), SaveScope::All) => (
                SaveScope::Matches,
                rows.iter().map(|key| key.id()).collect(),
            ),
            (Some(rows), SaveScope::Matches) => (
                SaveScope::Matches,
                rows.iter()
                    .filter(|key| self.search.is_match(**key))
                    .map(|key| key.id())
                    .collect(),
            ),
            (Some(_), SaveScope::Selection) => (
                SaveScope::Matches,
                self.selection
                    .and_then(|s| s.first_last(&self.snapshot.lines))
                    .map(|(from, to)| self.rows_between(from, to))
                    .unwrap_or_default(),
            ),
        };
        let save = PendingSave {
            scope,
            format: LineFormat {
                timestamps: timestamps.unwrap_or(self.timestamps),
                ..self.format()
            },
            held: Arc::new(OffThread::new(
                HeldSave {
                    lines: self.snapshot.lines.clone(),
                    matches,
                    _slot: slot,
                },
                cx.background_executor().clone(),
            )),
            selection: self.selection,
            window: window.window_handle(),
        };
        // Counted, not built: the file's text is built off the UI thread once a path is chosen.
        let count = log_model::save_count(
            &save.held.lines,
            save.scope,
            &save.held.matches,
            save.selection,
        );
        let mut description = format!(
            "{} will be written as on screen{}. The file is not redacted: it holds whatever the \
             pod logged, secrets included.",
            log_model::save_scope_text(asked, count),
            if save.format.timestamps {
                ", with full timestamps (UTC)"
            } else {
                ", without timestamps"
            },
        );
        if let Some(retention) = log_model::retention_text(&save.held.lines, &self.tz) {
            description.push_str(&format!("\n{retention}."));
        }
        if let Some(result) = self.range_result() {
            description.push_str(&format!(
                "\nThese lines are from an earlier read, not from the range now chosen ({}). \
                 {result}.",
                self.range_text()
            ));
        }
        let view = cx.weak_entity();
        let dialog = DialogText {
            title: "Save logs to a file?".into(),
            text: description,
            ok: "Choose File…".into(),
            cancel: "Cancel".into(),
            id: "save-logs-description",
            default_cancel: false,
        };
        confirm::open(window, cx, dialog, move |_, cx| {
            let save = save.clone();
            let _ = view.update(cx, |view, cx| view.write_lines(save, cx));
        });
    }

    /// Asks where to save, then writes `save`. The write finishes even if the tab closes.
    fn write_lines(&mut self, save: PendingSave, cx: &mut Context<Self>) {
        let PendingSave {
            scope,
            format,
            held,
            selection,
            window,
        } = save;
        let name = log_model::suggested_file_name(
            &self.request.cluster,
            &self.request.subject,
            self.request.previous,
        );
        let path = cx.prompt_for_new_path(&Self::save_dir(), Some(&name));
        cx.spawn(async move |this, cx| {
            let path = match path.await {
                Ok(Ok(Some(path))) => path,
                Ok(Err(e)) => {
                    let _ = this.update(cx, |view, cx| {
                        view.set_note(
                            Tone::Danger,
                            format!("Could not open the save dialog: {e}"),
                            cx,
                        );
                        cx.notify();
                    });
                    return;
                }
                // Cancelled: an earlier save's note no longer describes this one.
                _ => {
                    let _ = this.update(cx, |view, cx| {
                        view.set_note(Tone::Muted, "Save cancelled.".to_owned(), cx);
                        cx.notify();
                    });
                    return;
                }
            };
            let written = cx
                .background_spawn(async move {
                    // Checked first, so a save of nothing leaves an existing file alone.
                    if log_model::save_count(&held.lines, scope, &held.matches, selection) == 0 {
                        return Err("there are no such lines".to_owned());
                    }
                    save::replace_file(&path, |file| {
                        log_model::write_saved(
                            file,
                            &held.lines,
                            scope,
                            &held.matches,
                            selection,
                            format,
                        )
                    })
                    .map(|count| (path, count))
                    .map_err(|e| e.to_string())
                })
                .await;
            Self::finish_save(&this, window, written, cx);
        })
        .detach();
    }

    /// Says how a save ended: in the tab, or in its window if the tab has closed and the save
    /// failed.
    fn finish_save(
        this: &WeakEntity<Self>,
        window: AnyWindowHandle,
        written: Result<(PathBuf, usize), String>,
        cx: &mut AsyncApp,
    ) {
        let failure = written
            .as_ref()
            .err()
            .map(|e| format!("Could not save the logs: {e}"));
        let shown = this.update(cx, |view, cx| {
            match written {
                Ok((path, count)) => view.set_note(
                    Tone::Muted,
                    format!(
                        "Saved {} to {}, as shown and not redacted.",
                        log_model::line_count(count as u64),
                        path.display()
                    ),
                    cx,
                ),
                Err(e) => view.set_note(Tone::Danger, format!("Could not save the logs: {e}"), cx),
            }
            cx.notify();
        });
        if let (Err(_), Some(failure)) = (shown, failure) {
            // A window closed meanwhile has nowhere left to say it.
            let _ = window.update(cx, |_, window, cx| {
                window.push_notification(Notification::error(failure), cx);
            });
        }
    }

    fn has_error(&self) -> bool {
        matches!(self.snapshot.state, LogState::Ended { error: Some(_), .. })
    }

    /// The full error a failed session ended with, with credentials hidden.
    pub(super) fn error_text(&self) -> Option<String> {
        match &self.snapshot.state {
            LogState::Ended { error, .. } => error
                .as_deref()
                .map(flint_core::redact::hide_server_credentials),
            _ => None,
        }
    }

    fn expanded_error_detail(&self, theme: &Theme) -> Option<impl IntoElement> {
        if !self.show_error_details {
            return None;
        }
        self.error_text()
            .map(|text| error_detail("log-ended-detail", text, theme.muted_foreground))
    }

    /// Toggle Tab Error Details: shows or hides the full error under the headline.
    pub(super) fn toggle_error_details(&mut self, cx: &mut Context<Self>) {
        if self.has_error() {
            self.show_error_details = !self.show_error_details;
            cx.notify();
        }
    }

    /// Copy Tab Error: puts [`Self::error_text`] on the clipboard, led by where and when it was.
    pub(super) fn copy_error(&mut self, cx: &mut Context<Self>) {
        let Some(text) = self.error_text() else {
            return;
        };
        let r = &self.request;
        let what = log_model::copied_subject(&r.cluster, &r.subject, r.previous);
        let text = copied_error(&what, self.state_since, &text);
        cx.write_to_clipboard(ClipboardItem::new_string(text));
        self.set_note(Tone::Muted, "Copied the error.".to_owned(), cx);
        cx.notify();
    }

    /// Shows `text` in the strip under the toolbar, in place of what was there. A muted note
    /// goes after [`NOTE_TIMEOUT`]; an error stays until the next change.
    fn set_note(&mut self, tone: Tone, text: String, cx: &mut Context<Self>) {
        let note = Note { tone, text };
        self.note = Some(note.clone());
        self._note_timer = if tone == Tone::Muted {
            cx.spawn(async move |this, cx| {
                cx.background_executor().timer(NOTE_TIMEOUT).await;
                let _ = this.update(cx, |view, cx| {
                    if view.note.as_ref() == Some(&note) {
                        view.clear_note();
                        cx.notify();
                    }
                });
            })
        } else {
            Task::ready(())
        };
    }

    fn clear_note(&mut self) {
        self.note = None;
        self._note_timer = Task::ready(());
    }

    fn tone_color(tone: Tone, theme: &Theme) -> Hsla {
        match tone {
            Tone::Muted => theme.muted_foreground,
            Tone::Live => theme.success,
            Tone::Warning => theme.warning,
            Tone::Danger => theme.danger,
        }
    }

    /// How a run of a line is drawn: the prefix in its pod's colour, the timestamp muted, and
    /// matches over the match tint; the current match over a stronger tint, bold and underlined
    /// in the warning colour, so it stands out from the other matches.
    fn highlight(
        part: log_model::Part,
        current: bool,
        source_color: Hsla,
        theme: &Theme,
    ) -> HighlightStyle {
        match part {
            log_model::Part::Source => HighlightStyle {
                color: Some(source_color),
                ..Default::default()
            },
            log_model::Part::Timestamp => HighlightStyle {
                color: Some(theme.muted_foreground),
                ..Default::default()
            },
            log_model::Part::Match => match_highlight(current, theme),
        }
    }

    fn render_line(
        &mut self,
        ix: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let theme = cx.theme();
        // The item's row: a line still in the buffer.
        let Some((id, line)) = self
            .row_id(ix)
            .and_then(|id| Some((id, self.snapshot.lines.get(id)?)))
        else {
            return div().into_any_element();
        };
        let max = (!self.wrap).then_some(log_model::UNWRAPPED_MAX_BYTES);
        let shown = log_model::shown_line_with(line, self.line_view(), max, |short| {
            self.highlights
                .borrow_mut()
                .matches(id, line, &self.query, short, max)
        });
        // Rows past this frame's highlighting budget get theirs on the next one.
        if self.highlights.borrow_mut().take_redraw() {
            let this = cx.weak_entity();
            window.on_next_frame(move |_, cx| {
                let _ = this.update(cx, |_, cx| cx.notify());
            });
        }
        let selected = self
            .selection
            .is_some_and(|s| s.contains(id, &self.snapshot.lines));
        let color = match line.severity {
            Severity::Error => theme.danger,
            Severity::Warning => theme.warning,
            Severity::Normal => theme.foreground,
        };
        let current = self.current_match == Some(id);
        let palette = theme::log_source_colors(theme);
        let source_color = shown
            .color
            .map_or(theme.info, |c| palette[c % palette.len()]);
        let style = |part| Self::highlight(part, current, source_color, theme);
        // The runs once, then the text split into its three parts without copying it again.
        let parts = log_model::line_parts(&shown);
        let runs = |range: std::ops::Range<usize>| {
            log_model::parts_in(&parts, range)
                .into_iter()
                .map(|(r, part)| (r, style(part)))
                .collect::<Vec<_>>()
        };
        let (source_runs, time_runs, body_runs) = (
            runs(0..shown.source),
            runs(shown.source..shown.prefix),
            runs(shown.prefix..shown.text.len()),
        );
        let mut text = shown.text;
        let body = text.split_off(shown.prefix);
        let time = text.split_off(shown.source);
        let (source_text, has_source, has_time) =
            (text, shown.source > 0, shown.prefix > shown.source);
        let source = line.source.clone().filter(|_| has_source);
        let timestamp = has_time.then_some(line.timestamp).flatten();
        let day = has_time
            .then(|| {
                let lines = &self.snapshot.lines;
                let before = (0..ix)
                    .rev()
                    .filter_map(|p| self.row_id(p).and_then(|id| lines.get(id)));
                // Grouped by pod, each block is a timeline of its own.
                if lines.order() == LogOrder::Grouped {
                    log_model::day_separator_in_stream(before, line, &self.tz)
                } else {
                    log_model::day_separator(before, line, &self.tz)
                }
            })
            .flatten();
        let tz = self.tz.clone();
        let row = h_flex()
            .id(("log-line", id as usize))
            .w_full()
            .px_2()
            .items_start()
            .text_color(color)
            .line_height(at_base(LINE_HEIGHT))
            .map(|el| {
                if self.wrap {
                    el.min_h(at_base(LINE_HEIGHT))
                } else {
                    el.h(at_base(LINE_HEIGHT)).overflow_hidden()
                }
            })
            .when(selected, |el| el.bg(theme.table_active))
            .when(current, |el| el.bg(theme::log_current_line(theme)))
            .on_mouse_down(MouseButton::Left, move |event, window, cx| {
                let extend = event.modifiers.shift;
                if let Err(e) = registry::perform(&SelectLine { line: id, extend }, window, cx) {
                    tracing::warn!("{e}");
                }
            })
            .on_mouse_move(move |event, window, cx| {
                if event.pressed_button == Some(MouseButton::Left) {
                    let _ = registry::perform(&DragSelection { line: id }, window, cx);
                }
            })
            // The prefix and the timestamp keep their width; wrapped text hangs past them.
            .when(has_source, |el| {
                el.child(
                    div()
                        .id(("log-source", id as usize))
                        .flex_none()
                        .whitespace_nowrap()
                        .child(StyledText::new(source_text).with_highlights(source_runs))
                        .when_some(source, |el, source| {
                            el.tooltip(move |window, cx| {
                                Tooltip::new(format!(
                                    "Pod {}, container {}",
                                    source.pod(),
                                    source.container()
                                ))
                                .build(window, cx)
                            })
                        }),
                )
            })
            .when(has_time, |el| {
                el.child(
                    div()
                        .id(("log-time", id as usize))
                        .flex_none()
                        .whitespace_nowrap()
                        .child(StyledText::new(time).with_highlights(time_runs))
                        .when_some(timestamp, |el, ts| {
                            el.tooltip(move |window, cx| {
                                Tooltip::new(log_model::full_time(ts, &tz)).build(window, cx)
                            })
                        })
                        .test_support(),
                )
            })
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .when(!self.wrap, |el| el.truncate())
                    .child(StyledText::new(body).with_highlights(body_runs)),
            )
            .when(shown.limited, |el| {
                el.child(
                    div()
                        .id(("log-limited", id as usize))
                        .flex_none()
                        .pl_1()
                        .text_color(theme.muted_foreground)
                        .child("partial")
                        .tooltip(|window, cx| {
                            Tooltip::new("Only some of this line's matches are highlighted.")
                                .build(window, cx)
                        }),
                )
            })
            .when(shown.cut, |el| {
                el.child(
                    div()
                        .id(("log-cut", id as usize))
                        .flex_none()
                        .pl_1()
                        .text_color(theme.muted_foreground)
                        .child("…")
                        .tooltip(|window, cx| {
                            Tooltip::new(
                                "This line is longer than shown; save or copy it, or turn on wrap.",
                            )
                            .build(window, cx)
                        }),
                )
            })
            .test_support();
        let continued = (ix == 0)
            .then(|| self.render_continued(cx.theme()))
            .flatten();
        if day.is_none() && continued.is_none() {
            return row.into_any_element();
        }
        let theme = cx.theme();
        v_flex()
            .w_full()
            .children(continued)
            .children(day.map(|day| {
                div()
                    .id(("log-day", id as usize))
                    .h(at_base(LINE_HEIGHT))
                    .px_2()
                    .flex_none()
                    .border_t_1()
                    .border_color(theme.border)
                    .text_color(theme.muted_foreground)
                    .whitespace_nowrap()
                    .overflow_hidden()
                    .child(day)
                    .test_support()
            }))
            .child(row)
            .into_any_element()
    }

    /// The toolbar: one row at any width ([`log_model::toolbar_fit`]). The status has its own
    /// slot that truncates (the full text is in its tooltip); the toggles and icons are one
    /// group that never wraps, and in a narrow tab the toggles and Save fold into a "⋯" menu.
    fn render_toolbar(&self, theme: &Theme) -> impl IntoElement {
        let fit = log_model::toolbar_fit(self.laid_out_width);
        let status = self.status_text();
        let state_color = Self::tone_color(status.tone, theme);
        let lines = &self.snapshot.lines;
        let ended = self.has_ended();
        let paused = !ended && (self.snapshot.paused || self.is_paused());
        let pause_text = paused.then(|| {
            log_model::pause_text(
                self.snapshot.held_back,
                self.selection_paused && !self.user_paused,
            )
        });
        let following = self.list.is_following_tail();
        let has_query = !self.query.text.is_empty();
        let has_matches = self.has_matches();
        let timestamps = self.timestamps;
        let workload = self.is_workload();
        let sources = self.sources;
        let grouped = self.grouped;
        let wrap = self.wrap;
        let filtering = self.filter_pending();
        let count = if filtering {
            "Filtering…".to_owned()
        } else {
            let shown =
                log_model::shown_count(self.is_filtered().then(|| self.row_count()), lines.len());
            match log_model::unleveled_text(self.hidden_without_level()) {
                Some(unleveled) => format!("{shown} · {unleveled}"),
                None => shown,
            }
        };
        let streams = self
            .snapshot
            .pods
            .as_ref()
            .map(|p| log_model::streams_text(p));
        // The status's tooltip says everything the slot may cut, and what the toolbar left out.
        let retention = log_model::retention_text(lines, &self.tz);
        let tooltip = {
            let mut parts = vec![status.tooltip.clone().unwrap_or(status.text.clone())];
            parts.extend(pause_text.clone());
            parts.extend(retention.clone());
            if self.snapshot.trimmed {
                parts.push(log_model::TRIMMED_TOOLTIP.to_owned());
            }
            parts.push(count.clone());
            parts.extend(streams.clone());
            if let Some(selector) = self.snapshot.pods.as_ref().and_then(|p| p.selector.clone()) {
                parts.push(format!("Pods matching {selector}"));
            }
            parts.join("\n")
        };
        let facts = self.menu_facts();
        let filter_chip = (!fit.toggles)
            .then(|| log_model::active_filter_chip(&facts))
            .flatten();
        let show_match_count = log_model::match_count_fits(fit, filter_chip.is_some());
        let has_lines = !lines.is_empty();
        // Save writes the rows shown: none when a filter hides every line.
        let can_save = facts.can_save;
        h_flex()
            .id("log-toolbar")
            .h(px(super::workspace::HEADER_HEIGHT))
            .px_2()
            .gap_x_1p5()
            .flex_none()
            .min_w_0()
            .overflow_hidden()
            .border_b_1()
            .border_color(theme.border)
            .text_xs()
            .whitespace_nowrap()
            // Everything but the controls: it gives way (and is cut) first, so the controls,
            // "⋯" included, stay on screen.
            .child(
                h_flex()
                    .id("log-main")
                    .flex_1()
                    .min_w_0()
                    .overflow_hidden()
                    .gap_x_1p5()
                    // The status slot: the state, and the pause, cut to fit.
                    .child(
                        h_flex()
                            .id("log-state")
                            .gap_1()
                            .flex_shrink(1.)
                            .min_w(px(56.))
                            .max_w(px(if retention.is_some() { 480. } else { 300. }))
                            .overflow_hidden()
                            .text_color(state_color)
                            .child(super::theme::status_dot(state_color, true).flex_none())
                            .child(
                                div()
                                    .id("log-state-text")
                                    .flex_shrink(1.)
                                    .min_w_0()
                                    .truncate()
                                    .child(status.text)
                                    .test_support(),
                            )
                            .when_some(pause_text, |el, text| {
                                el.child(
                                    div()
                                        .id("log-paused")
                                        .flex_shrink(0.5)
                                        .min_w_0()
                                        .truncate()
                                        .text_color(theme.warning)
                                        .child(format!("· {text}"))
                                        .test_support(),
                                )
                            })
                            .when_some(retention, |el, text| {
                                el.child(
                                    div()
                                        .id("log-trimmed")
                                        .aria_label(text.clone())
                                        .flex_shrink(0.5)
                                        .min_w_0()
                                        .truncate()
                                        .text_color(theme.muted_foreground)
                                        .child(format!("· {text}"))
                                        .test_support(),
                                )
                            })
                            .tooltip(move |window, cx| {
                                Tooltip::new(tooltip.clone()).build(window, cx)
                            })
                            .test_support(),
                    )
                    // Too narrow for the count: a filter on its way still says so, since the
                    // rows shown until it lands are not yet the filter's.
                    .when(!fit.counts && filtering, |el| {
                        el.child(
                            div()
                                .id("log-filtering")
                                .flex_none()
                                .text_color(theme.muted_foreground)
                                .child("Filtering…")
                                .test_support(),
                        )
                    })
                    .when(fit.counts, |el| {
                        el.child(
                            div()
                                .id("log-count")
                                .flex_none()
                                .font_features(super::list::tabular_figures())
                                .text_color(theme.muted_foreground)
                                .child(count)
                                .test_support(),
                        )
                        .when_some(
                            self.snapshot.pods.clone(),
                            |el, pods| {
                                el.child(Self::streams_button(
                                    &pods,
                                    self.session.can_retry(),
                                    false,
                                    theme,
                                ))
                            },
                        )
                    })
                    .child(div().flex_1())
                    .child(
                        div()
                            .w(px(220.))
                            .min_w(px(72.))
                            .flex_shrink(1000.)
                            .overflow_hidden()
                            .child(
                                Input::new(&self.search_input)
                                    .id("log-search")
                                    .xsmall()
                                    .cleanable(true)
                                    .prefix(Icon::new(IconName::Search).xsmall()),
                            ),
                    )
                    .when(has_query, |el| {
                        el.when(show_match_count, |el| {
                            el.child(
                                div()
                                    .id("log-matches")
                                    .flex_none()
                                    .font_features(super::list::tabular_figures())
                                    .text_color(if self.pattern_error.is_some() {
                                        theme.danger
                                    } else {
                                        theme.muted_foreground
                                    })
                                    .child(if self.pattern_error.is_some() {
                                        "Invalid pattern".to_owned()
                                    } else if self.searching {
                                        "Searching…".to_owned()
                                    } else {
                                        let (count, at) = self.shown_match_count();
                                        log_model::match_count_text(count, at)
                                    })
                                    .test_support(),
                            )
                        })
                        // Beside the count while it shows; else among the controls, which
                        // are never cut.
                        .when(show_match_count, |el| {
                            el.children(Self::match_buttons(has_matches))
                        })
                    })
                    .test_support(),
            )
            // The controls: one group that never wraps.
            .child(
                h_flex()
                    .id("log-controls")
                    .flex_none()
                    .gap_x_1()
                    .when_some(filter_chip, |el, chip| {
                        let tooltip = format!("Active filter: {chip}");
                        el.child(
                            div()
                                .id("log-filter-chip")
                                .aria_label(chip.clone())
                                .flex_none()
                                .max_w(px(96.))
                                .px_1p5()
                                .rounded_sm()
                                .border_1()
                                .border_color(theme.primary.opacity(0.4))
                                .bg(theme.primary.opacity(0.1))
                                .text_color(theme.foreground)
                                .whitespace_nowrap()
                                .overflow_hidden()
                                .truncate()
                                .child(chip)
                                .tooltip(move |window, cx| {
                                    Tooltip::new(tooltip.clone()).build(window, cx)
                                })
                                .test_support(),
                        )
                    })
                    // Too narrow for the streams' counts: how many are not read still shows.
                    .when_some(
                        self.snapshot.pods.as_ref().filter(|_| !fit.counts),
                        |el, pods| {
                            el.when(log_model::Unread::of(pods).streams() > 0, |el| {
                                el.child(Self::streams_button(
                                    pods,
                                    self.session.can_retry(),
                                    true,
                                    theme,
                                ))
                            })
                        },
                    )
                    // How the search reads, and whether it filters: never cut, and in the "⋯"
                    // menu when the tab is too narrow.
                    .when(fit.toggles, |el| {
                        el.child(
                            Button::new("log-regex")
                                .xsmall()
                                .ghost()
                                .label("Regex")
                                .selected(self.regex)
                                .tooltip(format!(
                                    "Read the search and the text to exclude as regular \
                                     expressions ({})",
                                    registry::key_hint("secondary-alt-r")
                                ))
                                .on_click(registry::on_click(ToggleLogRegex)),
                        )
                        .child(
                            Button::new("log-matching-only")
                                .xsmall()
                                .ghost()
                                .label("Matching")
                                .selected(self.matching_only)
                                .tooltip("Show only the lines matching the search (M)")
                                .on_click(registry::on_click(ToggleMatchingOnly)),
                        )
                        .child(self.exclude_button())
                        .when(self.filter_spec().picks_lines(), |el| {
                            let context = self.context;
                            el.child(
                                Button::new("log-context")
                                    .xsmall()
                                    .ghost()
                                    .label(format!("±{context}"))
                                    .tooltip("Lines shown around each line that passes the filter")
                                    .dropdown_menu(move |menu, _, _| {
                                        log_model::CONTEXT_CHOICES.iter().fold(
                                            menu,
                                            |menu, &lines| {
                                                menu.item(
                                                    PopupMenuItem::new(match lines {
                                                        0 => "No context".to_owned(),
                                                        1 => "1 line around".to_owned(),
                                                        n => format!("{n} lines around"),
                                                    })
                                                    .checked(lines == context)
                                                    .on_click(registry::on_click(SetLogContext {
                                                        lines: lines as u32,
                                                    })),
                                                )
                                            },
                                        )
                                    }),
                            )
                        })
                    })
                    .when(has_query && !show_match_count, |el| {
                        el.children(Self::match_buttons(has_matches))
                    })
                    .when(fit.toggles, |el| el.child(self.range_button(theme)))
                    .when(fit.toggles, |el| {
                        el.child(
                            Button::new("log-timestamps")
                                .xsmall()
                                .ghost()
                                .label("Timestamps")
                                .selected(timestamps)
                                .tooltip(format!(
                                    "Show or hide timestamps (T), shown in {}",
                                    self.tz_name
                                ))
                                .on_click(registry::on_click(ToggleTimestamps)),
                        )
                        .when(workload, |el| {
                            el.child(
                                Button::new("log-sources")
                                    .xsmall()
                                    .ghost()
                                    .label("Pods")
                                    .selected(sources)
                                    .tooltip("Show or hide each line's pod (P)")
                                    .on_click(registry::on_click(ToggleSources)),
                            )
                            .child(
                                Button::new("log-grouped")
                                    .xsmall()
                                    .ghost()
                                    .label("Grouped")
                                    .selected(grouped)
                                    .tooltip(
                                        "Group lines by pod, or merge them into one timeline (G)",
                                    )
                                    .on_click(registry::on_click(ToggleGrouped)),
                            )
                        })
                    })
                    .when(fit.pinned, |el| {
                        el.child(
                            Button::new("log-wrap")
                                .xsmall()
                                .ghost()
                                .label("Wrap")
                                .selected(wrap)
                                .tooltip("Wrap long lines (W)")
                                .on_click(registry::on_click(ToggleWrap)),
                        )
                        .child(
                            Button::new("log-errors-only")
                                .xsmall()
                                .ghost()
                                .label(self.levels.label())
                                .selected(self.levels != LevelChoice::All)
                                .tooltip(
                                    "Show all levels, Warn+ (warnings and errors) or errors \
                                     only (E)",
                                )
                                .on_click(registry::on_click(CycleLogLevels)),
                        )
                    })
                    .when(self.can_pause(), |el| {
                        el.child(
                            Button::new("log-pause")
                                .accessibility_label(if paused {
                                    "Resume following"
                                } else {
                                    "Pause following"
                                })
                                .icon(if paused {
                                    IconName::Play
                                } else {
                                    IconName::Pause
                                })
                                .xsmall()
                                .ghost()
                                .tooltip(if paused {
                                    "Resume following (Space)"
                                } else {
                                    "Pause following (Space)"
                                })
                                .on_click(registry::on_click(TogglePause)),
                        )
                    })
                    .when(!following && has_lines, |el| {
                        // Only a live, followed read has anything to follow.
                        el.when(self.follows() && !ended, |el| {
                            el.child(
                                div()
                                    .id("log-not-following")
                                    .text_color(theme.muted_foreground)
                                    .child("Not following")
                                    .test_support(),
                            )
                        })
                        .child(
                            Button::new("log-jump")
                                .icon(IconName::ArrowDown)
                                .xsmall()
                                .ghost()
                                .when(fit.jump_label, |b| b.label("Jump to Newest"))
                                .tooltip("Jump to the newest line and follow (End)")
                                .on_click(registry::on_click(JumpToEnd)),
                        )
                    })
                    .when(fit.pinned, |el| {
                        el.child(
                            Button::new("log-save")
                                .accessibility_label("Save to a file")
                                .icon(IconName::FileText)
                                .xsmall()
                                .ghost()
                                .tooltip("Save to a file")
                                .disabled(!can_save)
                                .dropdown_menu_with_anchor(Anchor::TopRight, move |menu, _, cx| {
                                    fill_menu(
                                        menu,
                                        log_model::save_menu(&facts),
                                        facts.timestamps,
                                        "log-save",
                                        cx,
                                    )
                                }),
                        )
                    })
                    .when(!fit.toggles, |el| {
                        // The streams, in a tab too narrow for their button.
                        let streams = self.snapshot.pods.clone().filter(|_| !fit.counts);
                        let can_retry = self.session.can_retry();
                        el.child(
                            Button::new("log-more")
                                .icon(IconName::Ellipsis)
                                .xsmall()
                                .ghost()
                                .accessibility_label("More log options")
                                .tooltip(if fit.pinned {
                                    "More view and filter options"
                                } else {
                                    "View options and Save"
                                })
                                .dropdown_menu_with_anchor(
                                    Anchor::TopRight,
                                    move |menu, window, cx| {
                                        let mut rows = log_model::more_menu(&facts, fit);
                                        if let Some(pods) = &streams {
                                            rows.extend(log_model::stream_section(pods, can_retry));
                                        }
                                        fill_menu(menu, rows, facts.timestamps, "log-more", cx)
                                            // Every entry stays reachable in a short window.
                                            .scrollable(true)
                                            .max_h(log_model::menu_max_height(
                                                window.viewport_size().height,
                                            ))
                                    },
                                ),
                        )
                    })
                    .test_support(),
            )
            .test_support()
    }

    /// The streams of a workload tab in a few words, opening the list of them: each pod's
    /// container with its state (and the error of one that failed), the ones that need a look
    /// first. Choosing one opens that pod's logs in a tab of its own. A failed one can be read
    /// again while the session can take it (`session_open`). `compact`: only a warning sign and
    /// how many are not read, for a narrow toolbar.
    fn streams_button(
        pods: &Arc<flint_core::PodSetStatus>,
        session_open: bool,
        compact: bool,
        theme: &Theme,
    ) -> impl IntoElement {
        let unread = log_model::Unread::of(pods);
        let color = if unread.streams() > 0 {
            theme.warning
        } else {
            theme.muted_foreground
        };
        let button = Button::new("log-streams")
            .xsmall()
            .ghost()
            .text_color(color);
        let button = if compact {
            let count = unread.streams();
            let unread = unread.text().unwrap_or_default();
            button
                .flex_none()
                .icon(IconName::TriangleAlert)
                .label(log_model::thousands(count as u64))
                .accessibility_label(format!("Streams: {unread}"))
                .tooltip(format!("Streams: {unread}. Click for each pod's stream."))
        } else {
            button
                .min_w_0()
                .flex_shrink(1.)
                .label(log_model::streams_text(pods))
                .tooltip("Each pod's stream, and why one failed")
        };
        let pods = pods.clone();
        let anchor = if compact {
            Anchor::TopRight
        } else {
            Anchor::TopLeft
        };
        button.dropdown_menu_with_anchor(anchor, move |menu, window, cx| {
            fill_menu(
                menu,
                log_model::stream_menu(&pods, session_open),
                false,
                "log-streams",
                cx,
            )
            // Every pod stays reachable in a short window.
            .scrollable(true)
            .max_h(log_model::menu_max_height(window.viewport_size().height))
        })
    }

    /// How far back the tab reads, opening the menu to choose it. Marked while the lines shown
    /// are from an earlier read, which a copy or save note can hide the notice of.
    fn range_button(&self, theme: &Theme) -> impl IntoElement {
        let current = self.range;
        let workload = self.is_workload();
        Button::new("log-range")
            .xsmall()
            .ghost()
            .label(self.range_text())
            .selected(current != LogRange::default())
            .map(|button| {
                if let Some(result) = self.range_result() {
                    button
                        .icon(IconName::TriangleAlert)
                        .text_color(theme.warning)
                        .accessibility_label(format!("{}, not applied yet", self.range_text()))
                        .tooltip(format!(
                            "Not applied yet. {result}. Earlier lines are kept."
                        ))
                } else {
                    button.tooltip(
                        "How far back to read. Earlier lines stay until the new range delivers \
                         lines.",
                    )
                }
            })
            .dropdown_menu(move |menu, _, cx| {
                fill_menu(
                    menu,
                    log_model::range_menu(current, workload),
                    false,
                    "log-range",
                    cx,
                )
            })
    }

    /// The search's previous and next buttons.
    fn match_buttons(has_matches: bool) -> [Button; 2] {
        [
            Button::new("log-prev-match")
                .icon(IconName::ChevronUp)
                .xsmall()
                .ghost()
                .disabled(!has_matches)
                .accessibility_label("Previous match")
                .tooltip(format!(
                    "Previous match ({})",
                    registry::key_hint("secondary-shift-g")
                ))
                .on_click(registry::on_click(PrevMatch)),
            Button::new("log-next-match")
                .icon(IconName::ChevronDown)
                .xsmall()
                .ghost()
                .disabled(!has_matches)
                .accessibility_label("Next match")
                .tooltip(format!(
                    "Next match ({})",
                    registry::key_hint("secondary-g")
                ))
                .on_click(registry::on_click(NextMatch)),
        ]
    }

    /// Why the search's pattern cannot be used, in full: at any width, since a narrow toolbar
    /// has no match count.
    fn render_pattern_error(&self, theme: &Theme) -> Option<AnyElement> {
        let text = self.pattern_error.clone()?;
        Some(
            notice("log-pattern-error", text, theme.danger)
                .test_support()
                .into_any_element(),
        )
    }

    fn workload_failure(&self) -> Option<String> {
        let error = self.snapshot.workload_stream_error()?;
        let reason = flint_core::redact::hide_server_credentials(error);
        Some(format!(
            "Stream failed: {} · See {} for details.",
            flint_core::redact::first_line(&reason, 200),
            if log_model::toolbar_fit(self.laid_out_width).counts {
                "Streams"
            } else {
                "Streams in the More menu"
            }
        ))
    }

    fn status_text(&self) -> log_model::StatusText {
        match self.workload_failure() {
            Some(text) => log_model::StatusText {
                tone: Tone::Danger,
                text,
                tooltip: None,
            },
            None => log_model::state_text(&self.snapshot.state, !self.is_workload()),
        }
    }

    /// While the lines shown are from an earlier read than the range chosen: what became of that
    /// range so far. The notice, the range button and a save's confirmation all say this.
    fn range_result(&self) -> Option<String> {
        if !self.retaining_range {
            return None;
        }
        if let Some(reason) = self.workload_failure() {
            return Some(format!(
                "Range change failed. {}",
                reason.trim_end_matches('.')
            ));
        }
        let result = match &self.snapshot.state {
            LogState::PodReplaced { .. }
            | LogState::Ended { error: Some(_), .. }
            | LogState::Reconnecting { error: Some(_), .. } => "Range change failed",
            LogState::Ended { .. } if self.snapshot.held_back == 0 => {
                "No lines found in this range"
            }
            _ if self.user_paused => "Tab paused. New lines are held until resumed",
            LogState::Streaming if self.snapshot.held_back == 0 => "No lines in this range yet",
            _ => "Waiting for lines in this range",
        };
        Some(result.to_owned())
    }

    fn range_notice(&self) -> Option<String> {
        self.range_result()
            .map(|result| format!("{result}. Earlier lines are kept."))
    }

    /// What the notice says while `selection` is selected: the keys act on it alone, which Save
    /// (Cmd-S) does not.
    fn selection_text(&self, selection: LineSelection) -> String {
        let lines = &self.snapshot.lines;
        let count = self.selected_rows();
        let mut text = format!(
            "{} selected. {} copies and {} saves them as shown, not redacted. Esc clears.",
            log_model::line_count(count),
            registry::key_hint("secondary-c"),
            registry::key_hint("secondary-alt-s")
        );
        if selection.is_cut(lines) {
            text.push_str(" Some selected lines left the buffer.");
        }
        text
    }

    /// The strip under the toolbar: the last transient thing said (a copy or save note, else
    /// the selection), one at a time.
    fn render_notice(&self, theme: &Theme) -> Option<AnyElement> {
        if let Some(note) = &self.note {
            return Some(
                notice(
                    "log-note",
                    note.text.clone(),
                    Self::tone_color(note.tone, theme),
                )
                .test_support()
                .into_any_element(),
            );
        }
        // What is selected can be copied unredacted: said before anything that stays.
        if self.selection.is_none()
            && let Some(moved) = self.moved_notice(theme)
        {
            return Some(moved);
        }
        if let Some(text) = self.range_notice() {
            return Some(
                notice("log-note", text, theme.warning)
                    .test_support()
                    .into_any_element(),
            );
        }
        let Some(selection) = self.selection else {
            let follow = self.snapshot.follow_notice.map(str::to_owned);
            return follow.or_else(|| self.continued_notice()).map(|text| {
                notice("log-note", text, theme.warning)
                    .test_support()
                    .into_any_element()
            });
        };
        let text = self.selection_text(selection);
        Some(
            notice("log-selection", text, theme.muted_foreground)
                .test_support()
                .into_any_element(),
        )
    }

    /// An ended session's headline over the lines it read, with its error in a disclosure.
    /// The empty state uses the same controls when there are no lines.
    fn render_banner(&self, theme: &Theme) -> Option<AnyElement> {
        if self.snapshot.lines.is_empty() {
            return None;
        }
        let state = &self.snapshot.state;
        let (color, headline) = match state {
            LogState::PodReplaced { pod } => (theme.warning, log_model::replaced_text(pod)),
            LogState::Ended { .. } if state.previous_not_available().is_some() => {
                (theme.warning, log_model::PREVIOUS_NOT_AVAILABLE.to_owned())
            }
            LogState::Ended {
                error: Some(error),
                hop,
                ..
            } => {
                let explained = log_model::explain(error, *hop, !self.is_workload());
                (
                    theme.danger,
                    format!("The stream ended. {}", explained.headline),
                )
            }
            LogState::Ended {
                pod_deleted: false, ..
            } if !self.request.previous => (theme.muted_foreground, "The stream ended.".to_owned()),
            _ => return None,
        };
        Some(
            notice_with_disclosure(
                "log-ended",
                headline,
                self.expanded_error_detail(theme),
                color,
                div().children(self.error_controls()),
            )
            .test_support()
            .into_any_element(),
        )
    }

    /// What to show instead of lines, while there are none.
    fn render_empty(&self, theme: &Theme) -> AnyElement {
        let pod = !self.is_workload();
        let (spinner, color, text, detail): (bool, Hsla, String, Option<String>) = match &self
            .snapshot
            .state
        {
            _ if let Some(failure) = self.workload_failure() => {
                (false, theme.danger, failure, None)
            }
            LogState::Connecting => (true, theme.muted_foreground, "Connecting…".into(), None),
            LogState::Streaming if self.follows() => (
                false,
                theme.muted_foreground,
                "Waiting for log lines…".into(),
                None,
            ),
            LogState::Streaming => (false, theme.muted_foreground, "Reading…".into(), None),
            LogState::Reconnecting { back_off: true, .. } => (
                true,
                theme.warning,
                format!("{}…", log_model::BACK_OFF),
                Some(
                    "The container keeps crashing; the kubelet restarts it after a delay \
                         that grows with each crash."
                        .to_owned(),
                ),
            ),
            LogState::Waiting { wait } => (
                true,
                theme.warning,
                log_model::wait_text(wait),
                Some(log_model::WAITING_DETAIL.to_owned()),
            ),
            LogState::Reconnecting {
                error,
                hop,
                attempt,
                ..
            } => (
                true,
                theme.warning,
                "Reconnecting…".into(),
                Some(match error {
                    Some(e) => {
                        let explained = log_model::explain(e, *hop, pod);
                        format!(
                            "Attempt {attempt}. {} {}",
                            explained.headline,
                            explained.detail.unwrap_or_default()
                        )
                    }
                    None => format!("Attempt {attempt}"),
                }),
            ),
            state @ LogState::Ended {
                error: Some(e),
                hop,
                ..
            } => match state.previous_not_available() {
                Some(_) => (
                    false,
                    theme.warning,
                    log_model::PREVIOUS_NOT_AVAILABLE.to_owned(),
                    None,
                ),
                None => {
                    let explained = log_model::explain(e, *hop, pod);
                    (false, theme.danger, explained.headline, None)
                }
            },
            LogState::PodReplaced { pod } => {
                (false, theme.warning, log_model::replaced_text(pod), None)
            }
            // The log was read; the pod just logged nothing before it was deleted.
            LogState::Ended {
                pod_deleted: true, ..
            } => (
                false,
                theme.muted_foreground,
                "No log lines.".into(),
                Some("The pod was deleted.".to_owned()),
            ),
            LogState::Ended { .. } => (false, theme.muted_foreground, "No log lines.".into(), None),
        };
        // The tab is empty because its lines were given back, not because the pod logged none.
        let (text, detail) = if log_model::all_lines_dropped(&self.snapshot) {
            log_model::with_lines_dropped(
                text,
                detail,
                self.has_error() || self.snapshot.workload_stream_error().is_some(),
            )
        } else {
            (text, detail)
        };
        // The whole empty state scrolls when it is taller than the dock, so an expanded error
        // is never cut off at the dock's least height.
        let content = v_flex()
            .min_h_full()
            .items_center()
            .justify_center()
            .gap_1()
            .p_4()
            .child(
                h_flex()
                    .gap_2()
                    .text_sm()
                    .text_color(color)
                    .when(spinner, |el| el.child(Spinner::new().small()))
                    .child(div().child(text.clone()).test_text(text)),
            )
            .when_some(detail, |el, detail| {
                el.child(
                    div()
                        .id("log-empty-detail")
                        .max_w(px(640.))
                        .text_xs()
                        .text_center()
                        .text_color(theme.muted_foreground)
                        .child(detail)
                        .test_support(),
                )
            })
            .children(self.error_controls())
            .children(
                self.expanded_error_detail(theme)
                    .map(|detail| div().max_w(px(640.)).text_xs().child(detail)),
            );
        div()
            .id("log-empty")
            .flex_1()
            .min_h_0()
            .overflow_y_scroll()
            .child(content)
            .test_support()
            .into_any_element()
    }

    /// A filtered tab with no rows: still filtering, or nothing passes (yet: new lines that
    /// pass show as they come).
    fn render_filtered_empty(&self, theme: &Theme) -> AnyElement {
        let (spinner, text) = if self.filtering || self.catching_up {
            (true, "Filtering…".to_owned())
        } else {
            let spec = self.filter_spec();
            let text = match &self.pattern_error {
                Some(error) if spec.query.is_some() => error.clone(),
                _ => log_model::filter_empty_text(&spec, self.hidden_without_level()),
            };
            (false, text)
        };
        v_flex()
            .id("log-filter-empty")
            .flex_1()
            .items_center()
            .justify_center()
            .gap_1()
            .p_4()
            .child(
                h_flex()
                    .gap_2()
                    .text_sm()
                    .text_color(theme.muted_foreground)
                    .when(spinner, |el| el.child(Spinner::new().small()))
                    .child(text),
            )
            .child(
                div()
                    .text_xs()
                    .text_color(theme.muted_foreground)
                    .child(format!(
                        "{} in the buffer; new lines that pass show as they come.",
                        log_model::line_count(self.snapshot.lines.len() as u64)
                    )),
            )
            .test_support()
            .into_any_element()
    }
}

/// A toolbar menu with `rows`, each entry performing its registered action, opened from the
/// button `owner`. Saves write timestamps as `timestamps` says (as shown when the menu opened,
/// as its note says). The menu stays as built until it is dismissed.
fn fill_menu(
    menu: PopupMenu,
    rows: Vec<log_model::MenuRow>,
    timestamps: bool,
    owner: &'static str,
    cx: &mut Context<PopupMenu>,
) -> PopupMenu {
    use log_model::{MenuRow, Toggle};
    menu_record::record(cx, owner, || log_model::menu_entries(&rows));
    rows.into_iter().fold(menu, |menu, row| match row {
        MenuRow::Label(text) => menu.label(text),
        MenuRow::Separator => menu.separator(),
        MenuRow::StreamNote(note) => menu.label(note),
        MenuRow::Stream {
            label,
            pod,
            container,
            uid,
            retry,
        } => {
            let item = PopupMenuItem::new(label);
            menu.item(if retry {
                item.on_click(registry::on_click(RetryPodStream {
                    pod,
                    container,
                    uid,
                }))
            } else {
                item.on_click(registry::on_click(OpenPodLogs {
                    pod,
                    container,
                    uid: Some(uid),
                }))
            })
        }
        MenuRow::Toggle { label, on, toggle } => {
            let item = PopupMenuItem::new(label).checked(on);
            menu.item(match toggle {
                Toggle::Timestamps => item.on_click(registry::on_click(ToggleTimestamps)),
                Toggle::Sources => item.on_click(registry::on_click(ToggleSources)),
                Toggle::Grouped => item.on_click(registry::on_click(ToggleGrouped)),
                Toggle::Wrap => item.on_click(registry::on_click(ToggleWrap)),
                Toggle::Levels(levels) => item.on_click(registry::on_click(ChooseLogLevels {
                    levels: levels.label().to_owned(),
                })),
                Toggle::Regex => item.on_click(registry::on_click(ToggleLogRegex)),
                Toggle::MatchingOnly => item.on_click(registry::on_click(ToggleMatchingOnly)),
                Toggle::Exclude => item.on_click(registry::on_click(ToggleExclude)),
                Toggle::Context(lines) => item.on_click(registry::on_click(SetLogContext {
                    lines: lines as u32,
                })),
            })
        }
        MenuRow::Range { label, on, range } => menu.item(
            PopupMenuItem::new(label)
                .checked(on)
                .on_click(registry::on_click(log_model::range_action(range))),
        ),
        MenuRow::Save {
            label,
            scope,
            enabled,
        } => menu.item(
            PopupMenuItem::new(label)
                .disabled(!enabled)
                .on_click(registry::on_click(SaveLines {
                    lines: scope,
                    timestamps: Some(timestamps),
                })),
        ),
    })
}

impl DockItem for LogView {
    fn tab_key(&self) -> TabKey {
        TabKey::Logs(self.request.clone())
    }

    fn tab_kind(&self) -> Option<(IconName, &'static str)> {
        Some((IconName::FileText, "Logs"))
    }

    fn tab_title(&self) -> SharedString {
        log_model::tab_title(&self.request.subject, self.request.previous).into()
    }

    fn tab_tooltip(&self) -> SharedString {
        let r = &self.request;
        let mut text = match &r.subject {
            LogSubject::Pod(target) => {
                let mut text = format!("Logs of {}/{}", target.namespace, target.pod);
                if let Some(container) = &target.container {
                    text.push_str(&format!(", container {container}"));
                }
                text
            }
            LogSubject::Workload(target) => format!(
                "Logs of {} in {}, every pod merged",
                log_model::tab_title(&r.subject, false),
                target.namespace
            ),
        };
        if r.previous {
            text.push_str(" (previous instance)");
        }
        text.push_str(&format!("\non {}", r.cluster));
        text.into()
    }

    fn tab_status(&self) -> TabStatus {
        match &self.snapshot.state {
            _ if self.snapshot.workload_stream_error().is_some() => TabStatus::Failed,
            LogState::Connecting => TabStatus::Starting,
            LogState::Streaming => {
                let pods = self.snapshot.pods.as_ref();
                pods.map_or(TabStatus::Live, |pods| log_model::Unread::of(pods).status())
            }
            LogState::Reconnecting { .. } | LogState::Waiting { .. } => TabStatus::Retrying,
            LogState::Ended { error: Some(_), .. } => TabStatus::Failed,
            LogState::Ended { .. } | LogState::PodReplaced { .. } => TabStatus::Ended,
        }
    }

    fn tab_status_text(&self) -> String {
        let text = self.status_text().text;
        match self.tab_gap() {
            Some(gap) => format!("{text}, {gap}"),
            None => text,
        }
    }

    fn tab_gap(&self) -> Option<String> {
        // Once it ended or failed as a whole, its status says so.
        if self.has_ended() || self.snapshot.workload_stream_error().is_some() {
            return None;
        }
        log_model::Unread::of(self.snapshot.pods.as_ref()?).text()
    }

    fn tab_focus(&self) -> FocusHandle {
        self.focus.clone()
    }

    fn can_restart(&self) -> bool {
        log_model::can_reconnect(&self.snapshot.state, !self.is_workload())
    }
}

/// Whether `lines` still hold a line below `cutoff`. Lines entirely below it end up empty, at
/// their end.
fn starts_before(lines: &flint_core::logs::LogLines, cutoff: u64) -> bool {
    lines.first_id() < cutoff.min(lines.end_id())
}

impl Render for LogView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.drop_trimmed_rows(cx);
        if self.measured_rem != window.rem_size() {
            self.measured_rem = window.rem_size();
            self.list.remeasure();
        }
        let mut scan_budget = filter::UiScanBudget::default();
        self.catch_up_search(&mut scan_budget, cx);
        self.catch_up_filter(&mut scan_budget, cx);
        self.scan_whole_lines(cx);
        self.measure_continued();
        self.highlights.borrow_mut().begin_frame();
        let theme = cx.theme().clone();
        // The toolbar needs the tab's width, known only after layout: when it changed, draw
        // again with the new one.
        let width = f32::from(self.bounds.bounds().size.width);
        let measured = (width > 0.).then_some(width);
        if measured != self.laid_out_width {
            self.laid_out_width = measured;
            // Weak: a closed tab must not live on until the next frame.
            let this = cx.weak_entity();
            window.on_next_frame(move |_, cx| {
                let _ = this.update(cx, |_, cx| cx.notify());
            });
        }
        let body = if self.snapshot.lines.is_empty() {
            self.render_empty(&theme)
        } else if self.is_filtered() && self.row_count() == 0 {
            self.render_filtered_empty(&theme)
        } else {
            div()
                .relative()
                .flex_1()
                .min_h_0()
                .w_full()
                .font_family(theme.mono_font_family.clone())
                .text_xs()
                .child(
                    list(self.list.clone(), cx.processor(Self::render_line))
                        .size_full()
                        .py_1(),
                )
                .child(
                    div().absolute().inset_0().child(
                        Scrollbar::vertical(&self.list)
                            .id("log-scrollbar")
                            .mode(ScrollbarMode::Hover),
                    ),
                )
                .into_any_element()
        };
        v_flex()
            .id("log-view")
            .key_context(registry::LOG_VIEW)
            .track_focus(&self.focus)
            .map(|el| Self::register_actions(el, cx))
            // not-an-action: ends a mouse selection; the selection itself is SelectLine.
            .on_mouse_up(
                MouseButton::Left,
                cx.listener(|this, _, _, _| this.drag_selecting = false),
            )
            // not-an-action: ends a mouse selection released outside the tab.
            .on_mouse_up_out(
                MouseButton::Left,
                cx.listener(|this, _, _, _| this.drag_selecting = false),
            )
            .size_full()
            .min_h_0()
            .bg(theme.background)
            .track_scroll(&self.bounds)
            .child(self.render_toolbar(&theme))
            .children(self.render_exclude(&theme))
            .children(self.render_pattern_error(&theme))
            .children(self.render_banner(&theme))
            .children(self.render_notice(&theme))
            .children(
                (self.row_count() == 0)
                    .then(|| self.render_continued(&theme))
                    .flatten(),
            )
            .child(body)
            .test_support()
    }
}

#[path = "log_actions.rs"]
mod actions;

#[path = "log_continue.rs"]
mod continued;

#[path = "log_exclude.rs"]
mod exclude;

#[path = "log_filter.rs"]
mod filter;

#[cfg(any(test, feature = "automation"))]
#[path = "log_state.rs"]
mod state;

#[path = "log_save.rs"]
pub(super) mod save;

#[cfg(test)]
#[path = "log_tests.rs"]
mod tests;
