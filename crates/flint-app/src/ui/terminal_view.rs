//! A shell tab in the bottom dock (#14; UP-41, UP-42): an interactive terminal in a pod's
//! container, read from a core [`ExecSession`] and drawn as a grid of monospace cells.
//!
//! The core owns the terminal (ARCHITECTURE.md, "Exec terminal"): it parses the pod's output and
//! publishes at most one [`ExecSnapshot`] per frame, which this view draws as is. Keystrokes,
//! pastes, resizes, scrolling and selections go back through the session.
//!
//! - **Drawing** ([`paint_grid`]): one background quad per run of cells sharing a color, then the
//!   text of each row shaped in [`Segment`]s with every glyph forced to the cell width, so the
//!   grid stays aligned; wide characters and combining marks are shaped on their own. Colors come
//!   from the theme ([`TerminalPalette`]); the cursor is a block, beam or underline in the accent
//!   color; without focus a block is hollow and a beam or underline fades.
//! - **Keys** ([`terminal_keys`]): the key handler encodes what does not type text, using the
//!   modes the program set; text, including what an input method composes, arrives through the
//!   platform text input ([`TerminalInput`]). The terminal's key context passes Tab, Esc, the
//!   arrows and Ctrl combinations on to the shell instead of the app
//!   (`registry::TERMINAL_PASSTHROUGH`). Once the shell ended, Tab moves on through the banner's
//!   buttons and Page Up and Down scroll what it printed (`registry::TERMINAL_ENDED`).
//! - **Size:** the grid is measured from the element's size and the mono font every frame; a
//!   change is sent to the pod after [`RESIZE_DELAY`] without further change (the first at once).
//! - **Mouse:** dragging selects (double click: words, triple click: lines, Option: a block);
//!   the wheel scrolls the history, or sends arrow keys to full-screen programs that ask for it.
//! - **After the command ends** the screen stays scrollable and copyable until the tab closes;
//!   closing the tab drops the session, which ends the connection. What runs in the pod may
//!   go on.
//!
//! Callbacks scheduled from here (the snapshot pump, timers, deferred resizes, the text input)
//! hold the view weakly, so a closed tab is freed at once.

use std::cell::Cell as StdCell;
use std::ops::Range;
use std::rc::Rc;
use std::sync::Arc;
use std::time::Duration;

use flint_core::exec::InputRefused;
use flint_core::terminal::{Cell, CursorShape, SelectionKind, Side, TermMode, TerminalSize};
use flint_core::{ExecFailure, ExecSession, ExecSnapshot};
use gpui_kit::base::TestSupportExt as _;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::tooltip::Tooltip;
use gpui_kit::component::{ActiveTheme as _, Disableable as _, IconName, Sizable as _, Theme};
use gpui_kit::component::{h_flex, v_flex};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use jiff::Timestamp;

use super::cluster_chip::{ClusterChip, cluster_chip};
use super::cluster_tag::tag_strip;
use super::detail::{Opening, refused};
use super::dock::{DockItem, TabKey, TabStatus};
use super::dock_model;
use super::error_copy::copied_error;
use super::icons::FlintIcon;
use super::log_model::Tone;
use super::log_view::Note;
use super::notice::{details_button, error_detail, notice, notice_with, notice_with_disclosure};
use super::registry::{
    self, CopyText, OpenShellLogs, PasteText, RestartShell, ScrollToBottom, UnlockCluster,
};
use super::terminal_keys::{self, ALT_IS_META};
use super::terminal_model::{
    self, CellSize, CursorLook, PADDING, PasteCheck, Segment, ShellEnd, ShellOrigin, ShellRequest,
    WheelLines, cell_at, cursor_look, row_segments, spans,
};
use super::terminal_palette::{CellStyle, TerminalPalette, cell_style};

/// How long the grid's size must stay the same before the pod is told (dragging the dock's edge
/// resizes on every frame).
pub const RESIZE_DELAY: Duration = Duration::from_millis(80);
/// How long the bell flashes the screen.
const BELL_FLASH: Duration = Duration::from_millis(150);

/// Where the grid was laid out in the last frame: what turns a pointer into a cell.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct GridLayout {
    /// The top-left cell's corner, in window coordinates.
    pub origin: Point<Pixels>,
    pub cell: CellSize,
    /// The grid that fits.
    pub size: TerminalSize,
}

impl GridLayout {
    /// The screen cell under `position` (window coordinates), and which half of it.
    pub fn cell_at(&self, position: Point<Pixels>, size: TerminalSize) -> (u16, u16, Side) {
        let x = f32::from(position.x - self.origin.x);
        let y = f32::from(position.y - self.origin.y);
        cell_at(x, y, self.cell, size)
    }

    /// Cell (`row`, `col`)'s bounds in window coordinates.
    pub fn cell_bounds(&self, row: u16, col: u16, width: u16) -> Bounds<Pixels> {
        Bounds::new(
            point(
                self.origin.x + px(f32::from(col) * self.cell.width),
                self.origin.y + px(f32::from(row) * self.cell.height),
            ),
            size(px(f32::from(width) * self.cell.width), px(self.cell.height)),
        )
    }
}

/// A left-button press in the grid, until it is released.
#[derive(Debug, Clone, Copy)]
struct Press {
    row: u16,
    col: u16,
    side: Side,
    kind: SelectionKind,
    /// A selection started (at once for words, lines and Shift-click; on the first move for a
    /// plain drag, so a click alone selects nothing).
    started: bool,
}

/// Why a shell tab's Restart shell cannot run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct RestartBlocked {
    pub why: String,
    /// The cluster is protected and has a server to pin an unlock to: Unlock… is offered.
    pub unlock: bool,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum NoteKind {
    General,
    InputRefusal,
    InputNotReplayed,
    PasteDiscarded,
}

pub struct TerminalView {
    request: ShellRequest,
    /// Dropping the view drops the session, which ends the connection: the command may go on.
    session: ExecSession,
    /// The snapshot drawn.
    snapshot: Arc<ExecSnapshot>,
    show_error_details: bool,
    /// Written by the grid while it paints, read by the mouse and text input handlers.
    layout: Rc<StdCell<Option<GridLayout>>>,
    /// The grid size the session has (asked for last).
    size: TerminalSize,
    /// A size waiting out [`RESIZE_DELAY`].
    pending_size: Option<TerminalSize>,
    resized: bool,
    wheel: WheelLines,
    press: Option<Press>,
    /// A selection is active (the core holds it; this says whether Copy has something).
    selection: bool,
    /// Text an input method is composing, drawn at the cursor until it is committed.
    marked: Option<String>,
    /// The bell rang a moment ago.
    bell: bool,
    note: Option<Note>,
    note_kind: NoteKind,
    /// Asynchronous paste replies can only clear refusals already shown when they were sent.
    refusal_sequence: u64,
    /// Counts focus leaving the tab: a paste still being checked is dropped once it has.
    focus_stint: u64,
    /// Whether the dock shows this tab now, which a frame on screen can be older than. A tab
    /// outside a dock counts as shown.
    dock_shown: Rc<StdCell<bool>>,
    /// Why the tab ended the session itself, and how its banner says it ([`TerminalView::end`]).
    ended: Option<(ShellEnd, String)>,
    /// What it was opened on ([`Self::set_opened_on`]); `None` when its connection is not known.
    opened_on: Option<ShellOrigin>,
    /// Restart Shell reads the pod before it starts another: the tab says so meanwhile.
    checking_pod: bool,
    /// When the state shown began: when a failed shell failed, for its copied error.
    state_since: Timestamp,
    /// Why Restart Shell cannot run, as the workspace says it: the tab's cluster is protected
    /// (ADR-0015), or its context is gone or has no server. Restart shell is disabled, saying
    /// so, with Unlock… beside it when there is a server to unlock.
    protected: Option<RestartBlocked>,
    /// The toolbar's cluster chip, as the dock names the tab's cluster.
    pub(super) chip: ClusterChip,
    focus: FocusHandle,
    _pump: Task<()>,
    _resize: Task<()>,
    _bell: Task<()>,
    _subscriptions: Vec<Subscription>,
}

impl TerminalView {
    pub fn new(
        session: ExecSession,
        request: ShellRequest,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let mut updates = session.updates();
        let pump = cx.spawn(async move |this, cx| {
            while updates.changed().await {
                let snapshot = updates.latest();
                if this
                    .update(cx, |view, cx| view.set_snapshot(snapshot, cx))
                    .is_err()
                {
                    break;
                }
            }
        });
        let focus = cx.focus_handle();
        // The cursor is solid only while the tab has focus.
        let subscriptions = vec![
            cx.on_focus(&focus, window, |_, _, cx| cx.notify()),
            cx.on_blur(&focus, window, |_, _, cx| cx.notify()),
            cx.on_focus_out(&focus, window, |view, _, _, _| view.focus_stint += 1),
        ];
        let chip = ClusterChip {
            label: dock_model::chip_labels(std::slice::from_ref(&request.cluster))
                .remove(&request.cluster)
                .unwrap_or_default()
                .into(),
            tooltip: format!("Context {}", request.cluster).into(),
            ..ClusterChip::default()
        };
        TerminalView {
            size: session.request().size,
            snapshot: session.peek(),
            show_error_details: false,
            session,
            request,
            layout: Rc::default(),
            pending_size: None,
            resized: false,
            wheel: WheelLines::default(),
            press: None,
            selection: false,
            marked: None,
            bell: false,
            note: None,
            note_kind: NoteKind::General,
            refusal_sequence: 0,
            focus_stint: 0,
            dock_shown: Rc::new(StdCell::new(true)),
            ended: None,
            opened_on: None,
            checking_pod: false,
            state_since: Timestamp::now(),
            protected: None,
            chip,
            focus,
            _pump: pump,
            _resize: Task::ready(()),
            _bell: Task::ready(()),
            _subscriptions: subscriptions,
        }
    }

    /// What the tab runs: the cluster, namespace, pod and container.
    pub fn request(&self) -> &ShellRequest {
        &self.request
    }

    /// What the tab asked the core to run.
    #[cfg(test)]
    pub fn exec_request(&self) -> &flint_core::ExecRequest {
        self.session.request()
    }

    #[cfg(test)]
    pub fn snapshot(&self) -> &Arc<ExecSnapshot> {
        &self.snapshot
    }

    /// The grid as laid out in the last frame.
    #[cfg(test)]
    pub fn layout(&self) -> Option<GridLayout> {
        self.layout.get()
    }

    /// Takes in a newer snapshot: flashes for a bell, and forgets input state once the command
    /// has ended.
    fn set_snapshot(&mut self, snapshot: Arc<ExecSnapshot>, cx: &mut Context<Self>) {
        if snapshot.terminal.bells > self.snapshot.terminal.bells {
            self.ring(cx);
        }
        if snapshot.state.is_finished() || self.ended.is_some() {
            self.marked = None;
            self.clear_shell_input_note();
            // The shell ended before a running snapshot could say so. This note stays: it is
            // about the ended shell, and nothing can be typed again.
            if self.ended.is_none()
                && snapshot.input_not_replayed
                && !self.snapshot.input_not_replayed
            {
                self.set_note(
                    Tone::Warning,
                    terminal_model::INPUT_NOT_REPLAYED_ENDED.to_owned(),
                );
            }
        } else if snapshot.input_not_replayed
            && !self.snapshot.input_not_replayed
            && self.note_kind != NoteKind::PasteDiscarded
        {
            self.set_shell_input_note(
                NoteKind::InputNotReplayed,
                terminal_model::INPUT_NOT_REPLAYED.to_owned(),
            );
        }
        // The terminal drops a selection on its own (the program cleared the screen, switched
        // screens or wrote over it); one scrolled out of view is still there to copy.
        if self.press.is_none() {
            self.selection = snapshot.terminal.has_selection;
        }
        if self.snapshot.state != snapshot.state {
            self.show_error_details = false;
            self.state_since = Timestamp::now();
        }
        self.snapshot = snapshot;
        cx.notify();
    }

    fn ring(&mut self, cx: &mut Context<Self>) {
        self.bell = true;
        self._bell = cx.spawn(async move |this, cx| {
            cx.background_executor().timer(BELL_FLASH).await;
            let _ = this.update(cx, |view, cx| {
                view.bell = false;
                cx.notify();
            });
        });
    }

    /// Sets the toolbar's cluster chip (the dock calls it as the tab's cluster changes).
    pub fn set_cluster(&mut self, chip: ClusterChip, cx: &mut Context<Self>) {
        if chip != self.chip {
            self.chip = chip;
            cx.notify();
        }
    }

    /// The toolbar's cluster chip.
    #[cfg(test)]
    pub fn chip(&self) -> &ClusterChip {
        &self.chip
    }

    /// Ends the session because of `reason`, saying `why` in the tab's banner.
    pub fn end(&mut self, reason: ShellEnd, why: String, cx: &mut Context<Self>) {
        self.session.close();
        self.ended = Some((reason, why));
        self.marked = None;
        self.clear_shell_input_note();
        cx.notify();
    }

    /// Whether the command still runs (or starts), so keystrokes reach it.
    pub fn is_live(&self) -> bool {
        self.ended.is_none() && !self.snapshot.state.is_finished()
    }

    /// Why the tab ended the session itself, if it did.
    fn ended_by(&self) -> Option<ShellEnd> {
        self.ended.as_ref().map(|(reason, _)| *reason)
    }

    /// The failure shown: none once the tab ended the session itself.
    fn failure(&self) -> Option<&ExecFailure> {
        match &self.snapshot.state {
            flint_core::ExecState::Failed(failure) if self.ended.is_none() => Some(failure),
            _ => None,
        }
    }

    /// Notes what the shell was opened on: what starting it again and its logs are held to.
    pub(super) fn set_opened_on(&mut self, opened_on: Option<ShellOrigin>) {
        self.opened_on = opened_on;
    }

    /// What [`Self::set_opened_on`] was told.
    pub(super) fn opened_on(&self) -> Option<&ShellOrigin> {
        self.opened_on.as_ref()
    }

    /// Says that Restart Shell is reading the pod, or that it no longer is.
    pub(super) fn set_checking_pod(&mut self, checking: bool, cx: &mut Context<Self>) {
        if self.checking_pod != checking {
            self.checking_pod = checking;
            cx.notify();
        }
    }

    /// Whether the tab offers its container's logs in place of another try: no shell, or not the
    /// chosen command, is in it. Not when Flint cannot tell that pod from a replacement.
    pub(super) fn offers_logs(&self) -> bool {
        let pod_known = self.opened_on.as_ref().is_some_and(|on| on.pod.is_some());
        pod_known && self.failure().is_some_and(terminal_model::is_missing)
    }

    pub fn has_selection(&self) -> bool {
        self.selection
    }

    /// The view is scrolled up into the history.
    pub fn is_scrolled_back(&self) -> bool {
        self.snapshot.terminal.display_offset > 0
    }

    /// There is history above what is shown.
    pub fn can_scroll_back(&self) -> bool {
        let t = &self.snapshot.terminal;
        t.display_offset < t.history_lines
    }

    /// The size the grid should have now: the one waiting, else the session's.
    fn wanted_size(&self) -> TerminalSize {
        self.pending_size.unwrap_or(self.size)
    }

    /// The grid measured `size` this frame: tell the pod once it stays put.
    fn grid_resized(&mut self, size: TerminalSize, cx: &mut Context<Self>) {
        if size == self.wanted_size() {
            // The first layout matched the size the session started with.
            self.resized = true;
            return;
        }
        if size == self.size {
            // Back where it was before the delay ran out.
            self.pending_size = None;
            self._resize = Task::ready(());
            return;
        }
        if !self.resized {
            // The first layout: the shell should start at the right size.
            self.send_resize(size);
            return;
        }
        self.pending_size = Some(size);
        self._resize = cx.spawn(async move |this, cx| {
            cx.background_executor().timer(RESIZE_DELAY).await;
            let _ = this.update(cx, |view, _| view.send_resize(size));
        });
    }

    fn send_resize(&mut self, size: TerminalSize) {
        self.resized = true;
        self.pending_size = None;
        self._resize = Task::ready(());
        if size != self.size {
            self.size = size;
            self.session.resize(size);
        }
    }

    /// Sends keystrokes to the command.
    pub(super) fn send(&mut self, bytes: Vec<u8>, cx: &mut Context<Self>) {
        if !self.is_live() || bytes.is_empty() {
            return;
        }
        self.wheel.reset();
        let sent = self.session.write(bytes);
        self.input_sent(sent, false);
        cx.notify();
    }

    /// Takes in the core's answer to keystrokes or a paste (`paste`): a refusal says the shell
    /// is not reading its input, so they were not sent; input taken again clears that note,
    /// which no longer holds.
    pub(super) fn input_sent(&mut self, sent: Result<(), InputRefused>, paste: bool) {
        match sent {
            Ok(()) => self.clear_input_refusal(),
            Err(refused) => {
                self.refusal_sequence += 1;
                self.set_shell_input_note(
                    NoteKind::InputRefusal,
                    terminal_model::input_refused(refused, paste),
                );
            }
        }
    }

    fn clear_input_refusal(&mut self) {
        if self.note_kind == NoteKind::InputRefusal {
            self.clear_shell_input_note();
        }
    }

    fn clear_shell_input_note(&mut self) {
        if self.note_kind != NoteKind::General {
            self.note = None;
            self.note_kind = NoteKind::General;
        }
    }

    /// Tells the tab whether the dock shows it.
    pub(in crate::ui) fn set_dock_shown(&self, shown: bool) {
        self.dock_shown.set(shown);
    }

    /// Whether focus is on this tab now. The frame on screen can be older than a focus change,
    /// so input handlers registered with it ask before they send anything.
    pub(super) fn holds_focus(&self, window: &Window, cx: &App) -> bool {
        self.focus.contains_focused(window, cx)
    }

    fn key_down(&mut self, event: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        if !self.is_live() || !self.holds_focus(window, cx) {
            return;
        }
        let mode = self.snapshot.terminal.mode;
        if let Some(bytes) = terminal_keys::to_bytes(&event.keystroke, mode, ALT_IS_META) {
            cx.stop_propagation();
            self.send(bytes, cx);
        }
    }

    fn mouse_down(&mut self, event: &MouseDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        window.focus(&self.focus, cx);
        let Some(layout) = self.layout.get() else {
            return;
        };
        let size = self.snapshot.terminal.size;
        let (row, col, side) = layout.cell_at(event.position, size);
        if event.modifiers.shift && self.selection {
            self.session.update_selection(row, col, side);
            self.press = Some(Press {
                row,
                col,
                side,
                kind: SelectionKind::Simple,
                started: true,
            });
            return;
        }
        let kind = terminal_model::selection_kind(event.click_count, event.modifiers.alt);
        let started = kind != SelectionKind::Simple;
        if started {
            self.session.start_selection(kind, row, col, side);
            self.selection = true;
        } else if self.selection {
            self.clear_selection();
        }
        self.press = Some(Press {
            row,
            col,
            side,
            kind,
            started,
        });
        cx.notify();
    }

    fn mouse_move(&mut self, event: &MouseMoveEvent, _: &mut Window, cx: &mut Context<Self>) {
        if event.pressed_button != Some(MouseButton::Left) {
            return;
        }
        let (Some(press), Some(layout)) = (self.press.as_mut(), self.layout.get()) else {
            return;
        };
        let (row, col, side) = layout.cell_at(event.position, self.snapshot.terminal.size);
        if !press.started {
            if (row, col, side) == (press.row, press.col, press.side) {
                return;
            }
            press.started = true;
            self.session
                .start_selection(press.kind, press.row, press.col, press.side);
            self.selection = true;
        }
        self.session.update_selection(row, col, side);
        cx.notify();
    }

    /// Ends a press: a drag's selection ends where the button was released, even off the grid
    /// or past the last move seen.
    fn mouse_up(&mut self, event: &MouseUpEvent, _: &mut Window, cx: &mut Context<Self>) {
        let Some(press) = self.press.take() else {
            return;
        };
        let Some(layout) = self.layout.get() else {
            return;
        };
        let (row, col, side) = layout.cell_at(event.position, self.snapshot.terminal.size);
        if press.started {
            self.session.update_selection(row, col, side);
        } else if (row, col, side) != (press.row, press.col, press.side) {
            self.session
                .start_selection(press.kind, press.row, press.col, press.side);
            self.session.update_selection(row, col, side);
            self.selection = true;
        } else {
            return;
        }
        cx.notify();
    }

    fn clear_selection(&mut self) {
        self.selection = false;
        self.session.clear_selection();
    }

    /// Selects from one cell to another, inclusive.
    pub(super) fn select(&mut self, start: (u16, u16), end: (u16, u16), cx: &mut Context<Self>) {
        self.session
            .start_selection(SelectionKind::Simple, start.0, start.1, Side::Left);
        self.session.update_selection(end.0, end.1, Side::Right);
        self.selection = true;
        cx.notify();
    }

    fn scroll_wheel(&mut self, event: &ScrollEvent, _: &mut Window, cx: &mut Context<Self>) {
        let Some(layout) = self.layout.get() else {
            return;
        };
        let line_height = px(layout.cell.height);
        let dy = f32::from(event.delta.pixel_delta(line_height).y);
        let lines = self.wheel.lines(dy, layout.cell.height);
        if lines == 0 {
            return;
        }
        cx.stop_propagation();
        let mode = self.snapshot.terminal.mode;
        if mode.contains(TermMode::ALT_SCREEN | TermMode::ALTERNATE_SCROLL) && self.is_live() {
            // A full-screen program (less, vi) with no history: scroll it with the arrow keys,
            // as other terminals do.
            let key = match (lines > 0, mode.contains(TermMode::APP_CURSOR)) {
                (true, true) => b"\x1bOA",
                (true, false) => b"\x1b[A",
                (false, true) => b"\x1bOB",
                (false, false) => b"\x1b[B",
            };
            let bytes = key.repeat(lines.unsigned_abs() as usize);
            let sent = self.session.write(bytes);
            self.input_sent(sent, false);
            cx.notify();
        } else {
            self.session.scroll(lines);
        }
    }

    fn render_toolbar(&self, theme: &Theme) -> impl IntoElement {
        let (tone, state) = terminal_model::toolbar_state(&self.snapshot.state, self.ended_by());
        let color = tone_color(tone, theme);
        let full_state = state.clone();
        let title = self.snapshot.terminal.title.clone();
        h_flex()
            .id("terminal-toolbar")
            .flex_wrap()
            .min_h(px(super::workspace::HEADER_HEIGHT))
            .py_0p5()
            .px_2()
            .gap_x_1p5()
            .flex_none()
            .min_w_0()
            .border_b_1()
            .border_color(theme.border)
            .text_xs()
            .child(
                h_flex()
                    .id("terminal-state")
                    .gap_1()
                    .flex_shrink(1.)
                    .min_w(px(60.))
                    .max_w(px(360.))
                    .text_color(color)
                    .child(super::theme::status_dot(color, true).flex_none())
                    .child(div().min_w_0().truncate().child(state))
                    .tooltip(move |window, cx| Tooltip::new(full_state.clone()).build(window, cx))
                    .test_support(),
            )
            // Which cluster the shell runs on, beside its state (the tab says it too).
            .child(cluster_chip("terminal-cluster", &self.chip, true, theme))
            // Navigation leaves the shell behind: what is typed here runs on another cluster than
            // the one on screen above it.
            .when_some(self.chip.mark.elsewhere, |el, elsewhere| {
                el.child(
                    div()
                        .id("terminal-elsewhere")
                        .flex_none()
                        .whitespace_nowrap()
                        .text_color(theme.warning)
                        .role(Role::Label)
                        .aria_label(elsewhere.text())
                        .child(elsewhere.text())
                        .test_support(),
                )
            })
            // And where in it: the namespace, pod and container, whatever the program titles
            // itself.
            .child({
                let tooltip = SharedString::from(self.request.tooltip());
                div()
                    .id("terminal-target")
                    .min_w_0()
                    .flex_shrink(1.)
                    .truncate()
                    .aria_label(tooltip.clone())
                    .child(self.request.title())
                    .tooltip(move |window, cx| Tooltip::new(tooltip.clone()).build(window, cx))
                    .test_support()
            })
            .when_some(title, |el, title| {
                el.child(
                    div()
                        .id("terminal-title")
                        .min_w_0()
                        .flex_shrink(1.)
                        .truncate()
                        .text_color(theme.muted_foreground)
                        .child(title)
                        .test_support(),
                )
            })
            .child(div().flex_1())
            .when(self.is_scrolled_back(), |el| {
                el.child(
                    Button::new("terminal-bottom")
                        .accessibility_label("Scroll to the bottom")
                        .icon(IconName::ArrowDown)
                        .xsmall()
                        .ghost()
                        .tooltip(format!(
                            "Scroll to the bottom ({})",
                            registry::key_hint("shift-end")
                        ))
                        .on_click(registry::on_click(ScrollToBottom)),
                )
            })
            .child(
                Button::new("terminal-copy")
                    .accessibility_label("Copy the selection")
                    .icon(IconName::Copy)
                    .xsmall()
                    .ghost()
                    .disabled(!self.selection)
                    .tooltip(format!(
                        "Copy the selection ({})",
                        registry::key_hint(registry::TERMINAL_COPY[0])
                    ))
                    .on_click(registry::on_click(CopyText)),
            )
            .child(
                // Pressing Paste puts focus on this tab, which paste requires. A button still on
                // screen after the dock moved to another tab does neither.
                div()
                    .capture_any_mouse_down({
                        let focus = self.focus.clone();
                        let shown = self.dock_shown.clone();
                        move |_, window, cx| {
                            if shown.get() {
                                window.focus(&focus, cx);
                            }
                        }
                    })
                    .child(
                        Button::new("terminal-paste")
                            .xsmall()
                            .ghost()
                            .label("Paste")
                            .disabled(!self.is_live())
                            .tooltip(format!(
                                "Paste into the shell ({})",
                                registry::key_hint(registry::TERMINAL_PASTE[0])
                            ))
                            .on_click({
                                let shown = self.dock_shown.clone();
                                let paste = registry::on_click(PasteText);
                                move |event, window, cx| {
                                    if shown.get() {
                                        paste(event, window, cx);
                                    }
                                }
                            }),
                    ),
            )
    }

    /// Says why Restart Shell cannot run, or `None` once it can.
    pub(super) fn set_restart_blocked(
        &mut self,
        blocked: Option<RestartBlocked>,
        cx: &mut Context<Self>,
    ) {
        if self.protected != blocked {
            self.protected = blocked;
            cx.notify();
        }
    }

    /// What a failed shell said, in full: the core's own text, which the tab shows in pieces.
    pub(super) fn error_text(&self) -> Option<String> {
        match &self.snapshot.state {
            flint_core::ExecState::Failed(failure) => Some(terminal_model::failure_said(failure)),
            _ => None,
        }
    }

    /// Toggle Tab Error Details: shows or hides what a failed shell said under its headline.
    pub(super) fn toggle_error_details(&mut self, cx: &mut Context<Self>) {
        if self.ended.is_none() && matches!(self.snapshot.state, flint_core::ExecState::Failed(_)) {
            self.show_error_details = !self.show_error_details;
            cx.notify();
        }
    }

    /// Copy Tab Error: puts [`Self::error_text`] on the clipboard, led by where and when it was.
    /// The command is left out, as a chosen one can hold a secret.
    pub(super) fn copy_error(&mut self, cx: &mut Context<Self>) {
        let Some(text) = self.error_text() else {
            return;
        };
        let what = format!("Shell in {}", self.request.target());
        let text = copied_error(&what, self.state_since, &text);
        cx.write_to_clipboard(ClipboardItem::new_string(text));
        self.set_note(Tone::Muted, "Copied the error.".to_owned());
        cx.notify();
    }

    /// Why Restart Shell cannot run now.
    pub(super) fn restart_blocked(&self) -> Option<&RestartBlocked> {
        self.protected.as_ref()
    }

    /// The strips under the toolbar: why the command ended, and the last copy.
    fn render_notes(&self, theme: &Theme) -> Vec<AnyElement> {
        let mut notes = Vec::new();
        let restart = || -> AnyElement {
            let button =
                super::theme::retry_button("terminal-restart", RestartShell).label("Restart Shell");
            let Some(blocked) = &self.protected else {
                return button
                    .tooltip(format!(
                        "Start a new shell in a tab beside this one ({})",
                        registry::key_hint(registry::RESTART_SHELL[0])
                    ))
                    .into_any_element();
            };
            // Disabled, saying why, with the unlock in place (UP-54) when there is a server
            // to unlock.
            if !blocked.unlock {
                return button
                    .disabled(true)
                    .tooltip(blocked.why.clone())
                    .into_any_element();
            }
            h_flex()
                .gap_1()
                .child(button.disabled(true).tooltip(blocked.why.clone()))
                .child(
                    Button::new("terminal-unlock")
                        .xsmall()
                        .ghost()
                        .icon(FlintIcon::Lock)
                        .label("Unlock…")
                        .tooltip(format!(
                            "Unlock {} until Flint quits, after a confirmation naming its server",
                            self.request.cluster
                        ))
                        .on_click(registry::on_click(UnlockCluster {
                            cluster: self.request.cluster.clone(),
                        })),
                )
                .into_any_element()
        };
        let ended = match &self.snapshot.state {
            _ if self.ended.is_some() => self.ended.clone().map(|(reason, why)| {
                let (tone, _) = terminal_model::toolbar_state(&self.snapshot.state, Some(reason));
                (tone_color(tone, theme), why)
            }),
            flint_core::ExecState::Exited { code } => Some((
                match code {
                    Some(_) => theme.muted_foreground,
                    None => theme.warning,
                },
                terminal_model::exited_words(*code),
            )),
            flint_core::ExecState::Failed(failure) => {
                let (headline, detail) =
                    terminal_model::failure_words(failure, &self.request.command);
                let detail = self.show_error_details.then(|| {
                    error_detail(
                        "terminal-ended-detail",
                        format!("Details: {detail}"),
                        theme.muted_foreground,
                    )
                });
                notes.push(
                    notice_with_disclosure(
                        "terminal-ended",
                        headline,
                        detail,
                        theme.danger,
                        h_flex()
                            .gap_1()
                            .child(details_button(
                                "terminal-toggle-details",
                                self.show_error_details,
                            ))
                            // Tab stops, unlike a log tab's: Tab walks an ended shell's buttons.
                            .child(
                                super::theme::copy_error_button("terminal-copy-error")
                                    .tab_stop(true),
                            )
                            .when(self.offers_logs(), |el| {
                                el.child(
                                    super::theme::retry_button("terminal-logs", OpenShellLogs)
                                        .label("Logs")
                                        .tooltip("Open the logs of this container"),
                                )
                            })
                            // One that must fail the same way again offers no restart.
                            .when(!terminal_model::restart_is_pointless(failure), |el| {
                                el.child(restart())
                            }),
                    )
                    .test_support()
                    .into_any_element(),
                );
                None
            }
            _ => None,
        };
        if let Some((color, text)) = ended {
            notes.push(
                notice_with("terminal-ended", text, color, restart())
                    .test_support()
                    .into_any_element(),
            );
        }
        if let (Some(blocked), true) = (&self.protected, self.can_restart()) {
            notes.push(
                notice(
                    "terminal-protected",
                    refused(Opening::RestartShell, &blocked.why),
                    theme.muted_foreground,
                )
                .test_support()
                .into_any_element(),
            );
        }
        if self.checking_pod {
            notes.push(
                notice(
                    "terminal-checking-pod",
                    "Checking that it is still the same pod…",
                    theme.muted_foreground,
                )
                .test_support()
                .into_any_element(),
            );
        }
        if let Some(note) = &self.note {
            notes.push(
                notice(
                    "terminal-note",
                    note.text.clone(),
                    tone_color(note.tone, theme),
                )
                .test_support()
                .into_any_element(),
            );
        }
        notes
    }

    pub(super) fn set_note(&mut self, tone: Tone, text: String) {
        self.note = Some(Note { tone, text });
        self.note_kind = NoteKind::General;
    }

    fn set_shell_input_note(&mut self, kind: NoteKind, text: String) {
        self.set_note(Tone::Warning, text);
        self.note_kind = kind;
    }

    /// What the grid paints this frame.
    fn frame(&self, theme: &Theme, window: &Window) -> GridFrame {
        GridFrame {
            snapshot: self.snapshot.clone(),
            palette: TerminalPalette::new(theme),
            font: font(theme.mono_font_family.clone()),
            font_size: theme.mono_font_size,
            focused: self.focus.is_focused(window),
            live: self.is_live(),
            marked: self.marked.clone(),
            bell: self.bell.then(|| theme.foreground.opacity(0.06)),
        }
    }
}

fn tone_color(tone: Tone, theme: &Theme) -> Hsla {
    match tone {
        Tone::Muted => theme.muted_foreground,
        Tone::Live => theme.success,
        Tone::Warning => theme.warning,
        Tone::Danger => theme.danger,
    }
}

impl DockItem for TerminalView {
    fn tab_key(&self) -> TabKey {
        TabKey::Shell(self.request.clone())
    }

    fn tab_kind(&self) -> Option<(IconName, &'static str)> {
        Some((IconName::SquareTerminal, "Shell"))
    }

    fn tab_title(&self) -> SharedString {
        self.request.title().into()
    }

    fn tab_tooltip(&self) -> SharedString {
        self.request.tooltip().into()
    }

    fn tab_status(&self) -> TabStatus {
        use flint_core::ExecState as S;
        if self.ended.is_some() {
            return TabStatus::Ended;
        }
        match &self.snapshot.state {
            S::Connecting => TabStatus::Starting,
            S::Running { .. } => TabStatus::Live,
            S::Exited { .. } | S::Closed => TabStatus::Ended,
            S::Failed(_) => TabStatus::Failed,
        }
    }

    fn tab_status_text(&self) -> String {
        terminal_model::tab_status_text(
            &self.snapshot.state,
            self.ended_by(),
            &self.request.command,
        )
    }

    fn can_restart(&self) -> bool {
        matches!(self.tab_status(), TabStatus::Ended | TabStatus::Failed)
            && !self
                .failure()
                .is_some_and(terminal_model::restart_is_pointless)
    }

    fn tab_focus(&self) -> FocusHandle {
        self.focus.clone()
    }
}

impl Render for TerminalView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme().clone();
        let frame = self.frame(&theme, window);
        let layout = self.layout.clone();
        let wanted = self.wanted_size();
        // The first layout is reported even when it matches the starting size, so later
        // changes are debounced.
        let first = !self.resized;
        let view = cx.weak_entity();
        let focus = self.focus.clone();
        let grid = canvas(
            {
                let view = view.clone();
                move |bounds, window, cx| {
                    let grid = measure(&frame, bounds, window);
                    layout.set(Some(grid));
                    if grid.size != wanted || first {
                        // Not while drawing: the view is told after this frame.
                        cx.defer(move |cx| {
                            let _ = view.update(cx, |view, cx| view.grid_resized(grid.size, cx));
                        });
                    }
                    (frame, grid)
                }
            },
            move |bounds, (frame, grid), window, cx| {
                window.handle_input(
                    &focus,
                    TerminalInput {
                        view: view.clone(),
                        bounds,
                    },
                    cx,
                );
                // A drag goes on past the grid's edge (the cell is clamped), so it follows the
                // pointer over the whole window, not only over the grid.
                let moved = view.clone();
                window.on_mouse_event(move |event: &MouseMoveEvent, phase, window, cx| {
                    if phase == DispatchPhase::Bubble {
                        let _ = moved.update(cx, |view, cx| view.mouse_move(event, window, cx));
                    }
                });
                window.on_mouse_event(move |event: &MouseUpEvent, phase, window, cx| {
                    if phase == DispatchPhase::Bubble && event.button == MouseButton::Left {
                        let _ = view.update(cx, |view, cx| view.mouse_up(event, window, cx));
                    }
                });
                paint_grid(&frame, &grid, bounds, window, cx);
            },
        )
        .size_full();
        v_flex()
            .id("terminal-view")
            .key_context(if self.is_live() {
                registry::TERMINAL
            } else {
                registry::TERMINAL_ENDED
            })
            .track_focus(&self.focus)
            .map(|el| Self::register_actions(el, cx))
            .on_key_down(cx.listener(Self::key_down))
            .size_full()
            .min_h_0()
            .relative()
            .bg(theme.background)
            .child(self.render_toolbar(&theme))
            .children(
                self.chip
                    .mark
                    .tag()
                    .map(|tag| tag_strip("terminal-cluster-tag", tag, &theme)),
            )
            .children(self.render_notes(&theme))
            .child(
                div()
                    .id("terminal-grid")
                    .relative()
                    .flex_1()
                    .min_h_0()
                    .w_full()
                    .overflow_hidden()
                    .cursor(CursorStyle::IBeam)
                    // not-an-action: presses and drags select screen cells (SelectText is the action).
                    .on_mouse_down(MouseButton::Left, cx.listener(Self::mouse_down))
                    .on_scroll(cx.listener(Self::scroll_wheel))
                    .child(grid)
                    .test_support(),
            )
            .test_support()
    }
}

/// Everything the grid needs to paint one frame, taken from the view while it renders.
struct GridFrame {
    snapshot: Arc<ExecSnapshot>,
    palette: TerminalPalette,
    font: Font,
    font_size: Pixels,
    focused: bool,
    /// The command still runs: an ended session draws no cursor.
    live: bool,
    marked: Option<String>,
    /// The bell's flash over the screen, while it shows.
    bell: Option<Hsla>,
}

/// The grid's cell size from the mono font, and how many cells fit `bounds`.
fn measure(frame: &GridFrame, bounds: Bounds<Pixels>, window: &Window) -> GridLayout {
    let text = window.text_system();
    let font_id = text.resolve_font(&frame.font);
    let size = f32::from(frame.font_size);
    let advance = text
        .advance(font_id, frame.font_size, 'm')
        .map_or(size * 0.6, |a| f32::from(a.width));
    let cell = CellSize::new(advance, size);
    GridLayout {
        origin: point(bounds.origin.x + px(PADDING), bounds.origin.y + px(PADDING)),
        cell,
        size: terminal_model::grid_size(
            f32::from(bounds.size.width),
            f32::from(bounds.size.height),
            cell,
        ),
    }
}

/// Paints the snapshot's screen: backgrounds, selection, text, the cursor and composed text.
fn paint_grid(
    frame: &GridFrame,
    grid: &GridLayout,
    bounds: Bounds<Pixels>,
    window: &mut Window,
    cx: &mut App,
) {
    let terminal = &frame.snapshot.terminal;
    let palette = &frame.palette;
    window.with_content_mask(Some(ContentMask { bounds }), |window| {
        for row in 0..terminal.size.rows {
            let cells = terminal.row(row);
            let styles: Vec<CellStyle> = cells.iter().map(|c| cell_style(c, palette)).collect();
            // Backgrounds, then the selection tint over them.
            let backgrounds: Vec<Option<Hsla>> = styles.iter().map(|s| s.bg).collect();
            for (col, width, color) in spans(&backgrounds) {
                window.paint_quad(fill(grid.cell_bounds(row, col, width), color));
            }
            let selected: Vec<Option<bool>> =
                cells.iter().map(|c| c.selected.then_some(true)).collect();
            for (col, width, _) in spans(&selected) {
                window.paint_quad(fill(grid.cell_bounds(row, col, width), palette.selection));
            }
            for segment in row_segments(cells, &styles, |cell: &Cell, style: &CellStyle| {
                style.is_blank(cell)
            }) {
                paint_segment(frame, grid, row, &segment, window, cx);
            }
        }
        if let Some(cursor) = terminal.cursor {
            paint_cursor(
                frame,
                grid,
                cursor.row,
                cursor.col,
                cursor.shape,
                window,
                cx,
            );
        }
        if let Some(flash) = frame.bell {
            window.paint_quad(fill(bounds, flash));
        }
    });
}

/// The text run for `len` bytes drawn in `style`.
fn text_run(frame: &GridFrame, style: &CellStyle, len: usize) -> TextRun {
    let mut font = frame.font.clone();
    if style.bold {
        font.weight = FontWeight::BOLD;
    }
    if style.italic {
        font.style = FontStyle::Italic;
    }
    TextRun {
        len,
        font,
        color: style.fg,
        background_color: None,
        underline: style.underline.then_some(UnderlineStyle {
            thickness: px(1.),
            color: Some(style.fg),
            wavy: false,
        }),
        strikethrough: style.strikethrough.then_some(StrikethroughStyle {
            thickness: px(1.),
            color: Some(style.fg),
        }),
    }
}

fn paint_segment(
    frame: &GridFrame,
    grid: &GridLayout,
    row: u16,
    segment: &Segment<CellStyle>,
    window: &mut Window,
    cx: &mut App,
) {
    let runs: Vec<TextRun> = segment
        .runs
        .iter()
        .map(|(len, style)| text_run(frame, style, *len))
        .collect();
    // Every glyph one cell wide keeps the columns aligned whatever the font's fallbacks do.
    let force_width = (!segment.isolated).then(|| px(grid.cell.width));
    let line = window.text_system().shape_line(
        segment.text.clone().into(),
        frame.font_size,
        &runs,
        force_width,
    );
    let origin = grid.cell_bounds(row, segment.col, 1).origin;
    let _ = line.paint(
        origin,
        px(grid.cell.height),
        TextAlign::Left,
        None,
        window,
        cx,
    );
}

/// The cursor: a block (with its character in the cursor's text color), a beam or an
/// underline; hollow while the tab does not have focus, and gone once the session ended
/// ([`cursor_look`]).
fn paint_cursor(
    frame: &GridFrame,
    grid: &GridLayout,
    row: u16,
    col: u16,
    shape: CursorShape,
    window: &mut Window,
    cx: &mut App,
) {
    let terminal = &frame.snapshot.terminal;
    if row >= terminal.size.rows || col >= terminal.size.cols {
        return;
    }
    let cell = &terminal.row(row)[usize::from(col)];
    let wide = cell
        .flags
        .contains(flint_core::terminal::CellFlags::WIDE_CHAR);
    let mut bounds = grid.cell_bounds(row, col, if wide { 2 } else { 1 });
    let color = frame.palette.cursor;
    if let Some(marked) = &frame.marked {
        // Text being composed sits on the cursor, underlined, until it is committed.
        let len = marked.len();
        let style = CellStyle {
            fg: frame.palette.foreground,
            bg: None,
            bold: false,
            italic: false,
            underline: true,
            strikethrough: false,
            hidden: false,
        };
        let line = window.text_system().shape_line(
            marked.clone().into(),
            frame.font_size,
            &[TextRun {
                background_color: Some(frame.palette.background),
                ..text_run(frame, &style, len)
            }],
            None,
        );
        let _ = line.paint(
            bounds.origin,
            px(grid.cell.height),
            TextAlign::Left,
            None,
            window,
            cx,
        );
        return;
    }
    let Some(look) = cursor_look(shape, frame.focused, frame.live) else {
        return;
    };
    match look {
        CursorLook::Block => {
            window.paint_quad(fill(bounds, color));
            if cell.c != ' ' && !cell_style(cell, &frame.palette).hidden {
                let mut text = String::from(cell.c);
                if let Some(extra) = &cell.zerowidth {
                    text.extend(extra.iter());
                }
                let style = CellStyle {
                    fg: frame.palette.cursor_text,
                    ..cell_style(cell, &frame.palette)
                };
                let line = window.text_system().shape_line(
                    text.clone().into(),
                    frame.font_size,
                    &[text_run(frame, &style, text.len())],
                    None,
                );
                let _ = line.paint(
                    bounds.origin,
                    px(grid.cell.height),
                    TextAlign::Left,
                    None,
                    window,
                    cx,
                );
            }
        }
        CursorLook::Hollow => {
            window.paint_quad(outline(bounds, color, BorderStyle::Solid));
        }
        CursorLook::Beam { faded } => {
            bounds.size.width = px(2.);
            window.paint_quad(fill(bounds, color.opacity(if faded { 0.5 } else { 1. })));
        }
        CursorLook::Underline { faded } => {
            bounds.origin.y += bounds.size.height - px(2.);
            bounds.size.height = px(2.);
            window.paint_quad(fill(bounds, color.opacity(if faded { 0.5 } else { 1. })));
        }
    }
}

/// The platform's text input for a shell tab: typed and composed text goes to the shell. It
/// holds the view weakly; the window keeps the last frame's handler until the next one.
struct TerminalInput {
    view: WeakEntity<TerminalView>,
    bounds: Bounds<Pixels>,
}

impl TerminalInput {
    fn with<R>(
        &self,
        cx: &mut App,
        f: impl FnOnce(&mut TerminalView, &mut Context<TerminalView>) -> R,
    ) -> Option<R> {
        self.view.update(cx, f).ok()
    }
}

/// The length of `text` in UTF-16 code units, which platform text input counts in.
fn utf16_len(text: &str) -> usize {
    text.encode_utf16().count()
}

impl InputHandler for TerminalInput {
    fn selected_text_range(
        &mut self,
        _: bool,
        _: &mut Window,
        cx: &mut App,
    ) -> Option<UTF16Selection> {
        self.with(cx, |view, _| {
            let end = view.marked.as_deref().map_or(0, utf16_len);
            UTF16Selection {
                range: end..end,
                reversed: false,
            }
        })
    }

    fn marked_text_range(&mut self, _: &mut Window, cx: &mut App) -> Option<Range<usize>> {
        self.with(cx, |view, _| {
            view.marked.as_deref().map(|m| 0..utf16_len(m))
        })
        .flatten()
    }

    fn text_for_range(
        &mut self,
        _: Range<usize>,
        _: &mut Option<Range<usize>>,
        _: &mut Window,
        _: &mut App,
    ) -> Option<String> {
        None
    }

    fn replace_text_in_range(
        &mut self,
        _: Option<Range<usize>>,
        text: &str,
        window: &mut Window,
        cx: &mut App,
    ) {
        self.with(cx, |view, cx| {
            view.marked = None;
            if view.holds_focus(window, cx) {
                // Return is a key (`terminal_keys`), never committed text: committed text with a
                // line break (dictation, text services, a text replacement) would run what comes
                // before it, so it takes the paste's path and asks first.
                // So does any other text a paste would ask about.
                if terminal_model::paste_check(text) != PasteCheck::Paste {
                    if view.is_live() {
                        view.paste(text.to_owned(), window, cx);
                    }
                } else {
                    view.send(text.as_bytes().to_vec(), cx);
                }
            }
            cx.notify();
        });
    }

    fn replace_and_mark_text_in_range(
        &mut self,
        _: Option<Range<usize>>,
        text: &str,
        _: Option<Range<usize>>,
        window: &mut Window,
        cx: &mut App,
    ) {
        self.with(cx, |view, cx| {
            view.marked =
                (!text.is_empty() && view.holds_focus(window, cx)).then(|| text.to_owned());
            cx.notify();
        });
    }

    fn unmark_text(&mut self, _: &mut Window, cx: &mut App) {
        self.with(cx, |view, cx| {
            view.marked = None;
            cx.notify();
        });
    }

    fn bounds_for_range(
        &mut self,
        _: Range<usize>,
        _: &mut Window,
        cx: &mut App,
    ) -> Option<Bounds<Pixels>> {
        // The input method's window goes by the cursor.
        self.with(cx, |view, _| {
            let layout = view.layout.get()?;
            let cursor = view.snapshot.terminal.cursor?;
            Some(layout.cell_bounds(cursor.row, cursor.col, 1))
        })
        .flatten()
    }

    fn character_index_for_point(
        &mut self,
        _: Point<Pixels>,
        _: &mut Window,
        _: &mut App,
    ) -> Option<usize> {
        None
    }

    fn element_bounds(&mut self, _: &mut Window, _: &mut App) -> Option<Bounds<Pixels>> {
        Some(self.bounds)
    }

    fn accepts_text_input(&mut self, _: &mut Window, cx: &mut App) -> bool {
        self.with(cx, |view, _| view.is_live()).unwrap_or(false)
    }

    /// A held key repeats, as in other terminals, instead of offering accented letters.
    fn apple_press_and_hold_enabled(&mut self) -> bool {
        false
    }
}

#[path = "terminal_actions.rs"]
mod actions;

#[cfg(any(test, feature = "automation"))]
#[path = "terminal_state.rs"]
mod state;

#[cfg(test)]
#[path = "terminal_tests.rs"]
mod tests;
