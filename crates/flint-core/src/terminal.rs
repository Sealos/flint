//! The terminal model behind an exec session: an `alacritty_terminal` grid fed with what a pod's
//! TTY prints, and immutable snapshots of it for a front end to draw.
//!
//! The model lives in the core rather than in the app so that parsing a burst of output (`cat` of
//! a large file) never runs on the UI thread, the grid survives a closed or rebuilt view, replies
//! the terminal owes the remote program (cursor position reports, device attributes) go straight
//! back to the pod without a round trip through the UI, and all of it is testable without a
//! window. Front ends get a [`TerminalSnapshot`] of the visible screen (ADR-0002) and send
//! scroll, selection, and input through the session. Nothing here knows about GPUI.
//!
//! The history above the screen is capped twice: at [`SCROLLBACK_LINES`] (10,000) lines, and at
//! [`SCROLLBACK_BYTES`] (32 MiB) of cells. A line's cost grows with the width, so a terminal wider
//! than about 139 columns keeps fewer lines (about 5,600 at 250 columns). Resizing applies the
//! limit of the new width to the rewrapped lines, and lines dropped by it do not come back.
//! Resized row buffers are shrunk to their width, behind the alternate screen too.
//! The budget counts the cells in use, so the memory held can be somewhat more: some cells
//! allocate besides (combining marks, hyperlinks), and the grid may keep up to 1,000 spare rows.
//!
//! Colors are left as the terminal reports them ([`Color`]): named and indexed colors are mapped
//! to the theme by the front end, except where the remote program redefined them (OSC 4), which
//! the snapshot resolves to RGB.

use std::sync::{Arc, Mutex};

use alacritty_terminal::event::{Event as TermEvent, EventListener};
use alacritty_terminal::grid::{Dimensions, Grid, Row, Scroll};
use alacritty_terminal::index::{Column, Line, Point};
use alacritty_terminal::selection::{Selection, SelectionType};
use alacritty_terminal::term::cell::Cell as GridCell;
use alacritty_terminal::term::{Config, Osc52, Term};
use alacritty_terminal::vte::ansi::{self, Handler, Processor};

pub use alacritty_terminal::index::Side;
pub use alacritty_terminal::term::TermMode;
pub use alacritty_terminal::term::cell::Flags as CellFlags;
pub use alacritty_terminal::vte::ansi::{Color, CursorShape, NamedColor, Rgb};

/// The most lines kept above the screen for scrolling back.
pub const SCROLLBACK_LINES: usize = 10_000;

/// The most memory the cells of those lines may take.
pub const SCROLLBACK_BYTES: usize = 32 * 1024 * 1024;

/// How many lines of history a terminal `cols` wide keeps, within both limits.
fn history_limit(cols: u16) -> usize {
    (SCROLLBACK_BYTES / (usize::from(cols) * size_of::<GridCell>())).min(SCROLLBACK_LINES)
}

fn config(cols: u16) -> Config {
    Config {
        scrolling_history: history_limit(cols),
        // A remote program must not read the user's clipboard, nor fill it unasked.
        osc52: Osc52::Disabled,
        ..Config::default()
    }
}

/// Discard whole logical lines that are certain to fall outside the widened grid. Each hard
/// line ending below the cut needs at least one output row, however many soft wraps join.
/// Allow for the new viewport and the one bottom row reflow can remove to position the cursor.
fn trim_before_widening(grid: &mut Grid<GridCell>, new_limit: usize) {
    let keep = new_limit + grid.screen_lines() + 1;
    let history = grid.history_size();
    if history <= keep {
        return;
    }

    let last = grid.last_column();
    let cut = (1..=history)
        .filter(|&depth| {
            !grid[Line(-(depth as i32))][last]
                .flags
                .contains(CellFlags::WRAPLINE)
        })
        .nth(keep);
    if let Some(depth) = cut {
        grid.update_history(depth - 1);
    }
}

/// Reclaim excess row capacity from growth and narrowing without copying exact-fit buffers.
fn compact(grid: &mut Grid<GridCell>) {
    grid.truncate();
    for line in -(grid.history_size() as i32)..grid.screen_lines() as i32 {
        let row = &mut grid[Line(line)];
        let width = row.len();
        // Splitting at the end returns the original Vec and leaves an empty tail in the row.
        let mut cells = row.front_split_off(width);
        cells.shrink_to_fit();
        *row = Row::from_vec(cells, width);
    }
}

/// The longest OSC payload accepted, in bytes. The parser buffers an OSC without limit until its
/// terminator arrives. 64 KiB leaves room for long OSC 8 hyperlinks and titles.
const MAX_OSC_PAYLOAD_BYTES: usize = 64 * 1024;

/// The most zero-width characters kept on one cell. Twice the 30 that Unicode's stream-safe
/// format allows in a combining sequence, and well above the longest emoji ZWJ sequences.
const MAX_ZEROWIDTH_PER_CELL: usize = 60;

/// A terminal's size in character cells: at least 2 columns (a wide character needs two) and
/// 1 row.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct TerminalSize {
    pub cols: u16,
    pub rows: u16,
}

impl TerminalSize {
    /// A size of `cols` by `rows`, raised to the minimum (a window can be laid out that small).
    pub fn new(cols: u16, rows: u16) -> Self {
        Self {
            cols: cols.max(2),
            rows: rows.max(1),
        }
    }

    /// This size raised to the minimum; the fields are public, so a literal can be smaller.
    pub fn normalized(self) -> Self {
        Self::new(self.cols, self.rows)
    }
}

impl Default for TerminalSize {
    /// 80 by 24, the classic terminal size.
    fn default() -> Self {
        Self::new(80, 24)
    }
}

impl Dimensions for TerminalSize {
    fn total_lines(&self) -> usize {
        self.screen_lines()
    }

    fn screen_lines(&self) -> usize {
        usize::from(self.rows)
    }

    fn columns(&self) -> usize {
        usize::from(self.cols)
    }
}

/// One visible cell.
#[derive(Debug, Clone, PartialEq)]
pub struct Cell {
    pub c: char,
    /// Combining characters drawn on top of `c`.
    pub zerowidth: Option<Box<[char]>>,
    pub fg: Color,
    pub bg: Color,
    /// Bold, italic, underline, inverse, wide characters and their spacers, and so on.
    pub flags: CellFlags,
    /// Inside the current selection.
    pub selected: bool,
}

/// Where the cursor is drawn, in screen coordinates.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Cursor {
    pub row: u16,
    pub col: u16,
    pub shape: CursorShape,
}

/// The visible screen at one moment. Immutable; shared with front ends.
#[derive(Debug, Clone, PartialEq)]
pub struct TerminalSnapshot {
    pub size: TerminalSize,
    /// `size.rows * size.cols` cells, row by row from the top of the screen.
    pub cells: Vec<Cell>,
    /// `None` while the program hides the cursor or the view is scrolled away from it.
    pub cursor: Option<Cursor>,
    /// How many lines the view is scrolled up into the history (0: at the bottom, following
    /// output).
    pub display_offset: usize,
    /// Lines of history above the screen.
    pub history_lines: usize,
    /// Terminal modes the front end needs to encode input: application cursor keys, bracketed
    /// paste, mouse reporting, the alternate screen.
    pub mode: TermMode,
    /// The title the remote program set (OSC 0/2), if any.
    pub title: Option<String>,
    /// How many times the bell rang; a front end can flash when it changes.
    pub bells: u64,
    /// A selection exists, on screen or not (scrolled into the history or below the view).
    /// The terminal drops it on its own when the program clears or overwrites what it covers.
    pub has_selection: bool,
}

impl TerminalSnapshot {
    /// The cells of screen row `row` (0 is the top). Panics when `row` is off the screen.
    pub fn row(&self, row: u16) -> &[Cell] {
        let cols = usize::from(self.size.cols);
        let start = usize::from(row) * cols;
        &self.cells[start..start + cols]
    }

    /// The text of screen row `row`, without trailing blanks or wide-character spacers.
    pub fn row_text(&self, row: u16) -> String {
        let mut text = String::new();
        for cell in self.row(row) {
            if cell.flags.contains(CellFlags::WIDE_CHAR_SPACER) {
                continue;
            }
            text.push(cell.c);
            if let Some(extra) = &cell.zerowidth {
                text.extend(extra.iter());
            }
        }
        text.truncate(text.trim_end().len());
        text
    }

    /// The whole screen as text, one line per row, for search, accessibility, and tests.
    pub fn text(&self) -> String {
        (0..self.size.rows)
            .map(|r| self.row_text(r))
            .collect::<Vec<_>>()
            .join("\n")
    }
}

/// How a selection grows from where it starts.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SelectionKind {
    /// Cell by cell (a drag).
    Simple,
    /// Whole words (a double click).
    Word,
    /// Whole lines (a triple click).
    Lines,
    /// A rectangle (an Option-drag).
    Block,
}

impl SelectionKind {
    fn to_alacritty(self) -> SelectionType {
        match self {
            SelectionKind::Simple => SelectionType::Simple,
            SelectionKind::Word => SelectionType::Semantic,
            SelectionKind::Lines => SelectionType::Lines,
            SelectionKind::Block => SelectionType::Block,
        }
    }
}

/// Collects what the terminal asks of its host while it parses.
#[derive(Clone, Default)]
struct Listener(Arc<Mutex<Vec<TermEvent>>>);

impl EventListener for Listener {
    fn send_event(&self, event: TermEvent) {
        if let Ok(mut events) = self.0.lock() {
            events.push(event);
        }
    }
}

const BEL: u8 = 0x07;
const CAN: u8 = 0x18;
const SUB: u8 = 0x1a;
const ESC: u8 = 0x1b;

/// Where [`OscLimiter`] is in the byte stream. Mirrors the parser's transitions into and out of
/// its OSC state; every other parser state is `Outside`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum OscScan {
    Outside,
    /// After ESC, where the parser stays through C0 controls, DEL and high bytes.
    Escape,
    /// Inside an OSC that still fits, held back until its terminator.
    Payload,
    /// Inside an OSC that went over the limit, dropped up to its terminator.
    Discarding,
}

/// Keeps OSC sequences over [`MAX_OSC_PAYLOAD_BYTES`] away from the parser. A sequence reaches
/// the parser only once it is complete, because the parser has no way to abandon one: any
/// terminator makes it dispatch what it has buffered.
#[derive(Debug)]
struct OscLimiter {
    scan: OscScan,
    /// The `]` and payload of the OSC being held back.
    held: Vec<u8>,
}

impl OscLimiter {
    fn new() -> Self {
        Self {
            scan: OscScan::Outside,
            held: Vec::new(),
        }
    }

    /// Passes `bytes` to `emit`, in order, without the oversized OSC sequences.
    fn filter(&mut self, bytes: &[u8], mut emit: impl FnMut(&[u8])) {
        // Start of the bytes not yet emitted.
        let mut run = 0;
        let mut i = 0;
        while i < bytes.len() {
            let byte = bytes[i];
            match self.scan {
                OscScan::Outside => match bytes[i..].iter().position(|&b| b == ESC) {
                    Some(offset) => {
                        i += offset;
                        self.scan = OscScan::Escape;
                    }
                    None => break,
                },
                OscScan::Escape => match byte {
                    b']' => {
                        emit(&bytes[run..i]);
                        run = i + 1;
                        self.held.clear();
                        self.held.push(byte);
                        self.scan = OscScan::Payload;
                    }
                    0x00..=0x17 | 0x19 | 0x1b..=0x1f | 0x7f..=0xff => {}
                    _ => self.scan = OscScan::Outside,
                },
                OscScan::Payload => {
                    run = i + 1;
                    match byte {
                        BEL | CAN | SUB | ESC => {
                            self.held.push(byte);
                            emit(&self.held);
                            self.held.clear();
                            self.scan = if byte == ESC {
                                OscScan::Escape
                            } else {
                                OscScan::Outside
                            };
                        }
                        // The parser ignores other C0 controls inside an OSC.
                        0x00..=0x1f => {}
                        // `held` starts with the `]`, so this payload is already at the limit.
                        _ if self.held.len() > MAX_OSC_PAYLOAD_BYTES => {
                            self.held = Vec::new();
                            // The parser is in its escape state, after the ESC; CAN takes it
                            // back to normal parsing without doing anything else.
                            emit(&[CAN]);
                            self.scan = OscScan::Discarding;
                        }
                        _ => self.held.push(byte),
                    }
                }
                OscScan::Discarding => match byte {
                    BEL => {
                        run = i + 1;
                        self.scan = OscScan::Outside;
                    }
                    CAN | SUB => {
                        run = i;
                        self.scan = OscScan::Outside;
                    }
                    ESC => {
                        run = i;
                        self.scan = OscScan::Escape;
                    }
                    _ => run = i + 1,
                },
            }
            i += 1;
        }
        if run < bytes.len() {
            emit(&bytes[run..]);
        }
    }
}

/// The terminal as the parser drives it, with at most [`MAX_ZEROWIDTH_PER_CELL`] zero-width
/// characters per cell. The check sits here, not on the bytes, because which cell a mark lands
/// on depends on the cursor, and the parser replays a synchronized update in one go.
struct MarkLimitedTerm<'a>(&'a mut Term<Listener>);

impl MarkLimitedTerm<'_> {
    /// The cell a zero-width character would land on, as `Term::input` picks it.
    fn mark_target(&self) -> Point {
        let grid = self.0.grid();
        let mut point = grid.cursor.point;
        if !grid.cursor.input_needs_wrap {
            point.column.0 = point.column.0.saturating_sub(1);
        }
        if grid[point].flags.contains(CellFlags::WIDE_CHAR_SPACER) {
            point.column.0 = point.column.0.saturating_sub(1);
        }
        point
    }

    fn marks_on(&self, point: Point) -> usize {
        self.0.grid()[point].zerowidth().map_or(0, <[char]>::len)
    }
}

/// Forwards `Handler` methods to the terminal. The trait gives every method an empty default, so
/// one left out here would silently stop working.
macro_rules! forward_to_term {
    ($($name:ident($($arg:ident: $ty:ty),*);)*) => {
        $(fn $name(&mut self, $($arg: $ty),*) {
            <Term<Listener> as Handler>::$name(self.0, $($arg),*)
        })*
    };
}

impl Handler for MarkLimitedTerm<'_> {
    fn input(&mut self, c: char) {
        let target = self.mark_target();
        if self.marks_on(target) < MAX_ZEROWIDTH_PER_CELL {
            self.0.input(c);
            return;
        }
        // Full. Only the terminal knows whether `c` is zero-width, so let it write and put the
        // cell back if it gained a mark; anything else replaces the cell or lands elsewhere.
        let kept = self.0.grid()[target].clone();
        self.0.input(c);
        if self.marks_on(target) > MAX_ZEROWIDTH_PER_CELL {
            self.0.grid_mut()[target] = kept;
        }
    }

    forward_to_term! {
        set_title(title: Option<String>);
        set_cursor_style(style: Option<ansi::CursorStyle>);
        set_cursor_shape(shape: CursorShape);
        goto(line: i32, col: usize);
        goto_line(line: i32);
        goto_col(col: usize);
        insert_blank(count: usize);
        move_up(lines: usize);
        move_down(lines: usize);
        identify_terminal(intermediate: Option<char>);
        device_status(kind: usize);
        move_forward(cols: usize);
        move_backward(cols: usize);
        move_down_and_cr(rows: usize);
        move_up_and_cr(rows: usize);
        put_tab(count: u16);
        backspace();
        carriage_return();
        linefeed();
        bell();
        substitute();
        newline();
        set_horizontal_tabstop();
        scroll_up(lines: usize);
        scroll_down(lines: usize);
        insert_blank_lines(lines: usize);
        delete_lines(lines: usize);
        erase_chars(count: usize);
        delete_chars(count: usize);
        move_backward_tabs(count: u16);
        move_forward_tabs(count: u16);
        save_cursor_position();
        restore_cursor_position();
        clear_line(mode: ansi::LineClearMode);
        clear_screen(mode: ansi::ClearMode);
        clear_tabs(mode: ansi::TabulationClearMode);
        set_tabs(interval: u16);
        reset_state();
        reverse_index();
        terminal_attribute(attr: ansi::Attr);
        set_mode(mode: ansi::Mode);
        unset_mode(mode: ansi::Mode);
        report_mode(mode: ansi::Mode);
        set_private_mode(mode: ansi::PrivateMode);
        unset_private_mode(mode: ansi::PrivateMode);
        report_private_mode(mode: ansi::PrivateMode);
        set_scrolling_region(top: usize, bottom: Option<usize>);
        set_keypad_application_mode();
        unset_keypad_application_mode();
        set_active_charset(index: ansi::CharsetIndex);
        configure_charset(index: ansi::CharsetIndex, charset: ansi::StandardCharset);
        set_color(index: usize, color: Rgb);
        dynamic_color_sequence(prefix: String, index: usize, terminator: &str);
        reset_color(index: usize);
        clipboard_store(clipboard: u8, data: &[u8]);
        clipboard_load(clipboard: u8, terminator: &str);
        decaln();
        push_title();
        pop_title();
        text_area_size_pixels();
        text_area_size_chars();
        set_hyperlink(link: Option<ansi::Hyperlink>);
        set_mouse_cursor_icon(icon: ansi::cursor_icon::CursorIcon);
        report_keyboard_mode();
        push_keyboard_mode(mode: ansi::KeyboardModes);
        pop_keyboard_modes(to_pop: u16);
        set_keyboard_mode(mode: ansi::KeyboardModes, behavior: ansi::KeyboardModesApplyBehavior);
        set_modify_other_keys(mode: ansi::ModifyOtherKeys);
        report_modify_other_keys();
        set_scp(char_path: ansi::ScpCharPath, update_mode: ansi::ScpUpdateMode);
    }
}

/// A terminal emulator without a display: bytes in, screen snapshots and replies out.
pub struct TerminalModel {
    term: Term<Listener>,
    parser: Processor,
    osc_limiter: OscLimiter,
    events: Listener,
    size: TerminalSize,
    title: Option<String>,
    bells: u64,
}

impl TerminalModel {
    pub fn new(size: TerminalSize) -> Self {
        let size = size.normalized();
        let events = Listener::default();
        Self {
            term: Term::new(config(size.cols), &size, events.clone()),
            parser: Processor::new(),
            osc_limiter: OscLimiter::new(),
            events,
            size,
            title: None,
            bells: 0,
        }
    }

    pub fn size(&self) -> TerminalSize {
        self.size
    }

    /// The modes the remote program has set.
    pub fn mode(&self) -> TermMode {
        *self.term.mode()
    }

    /// Feeds output from the remote program. Returns the bytes the terminal must send back, such
    /// as answers to cursor position and device attribute queries (empty almost always).
    pub fn advance(&mut self, bytes: &[u8]) -> Vec<u8> {
        let mut term = MarkLimitedTerm(&mut self.term);
        let parser = &mut self.parser;
        self.osc_limiter
            .filter(bytes, |run| parser.advance(&mut term, run));
        self.take_events()
    }

    /// When the synchronized update the program started (DECSET 2026) must be ended even if
    /// the program never ends it. Output is held back until then; call [`Self::end_sync`] at
    /// that time. `None` without a synchronized update.
    pub fn sync_deadline(&self) -> Option<std::time::Instant> {
        self.parser.sync_timeout().sync_timeout()
    }

    /// Ends a synchronized update now, applying the output held back for it: when its
    /// deadline passed, or when the output ended. Returns bytes to send back, as `advance`.
    pub fn end_sync(&mut self) -> Vec<u8> {
        if self.sync_deadline().is_none() {
            return Vec::new();
        }
        self.parser.stop_sync(&mut MarkLimitedTerm(&mut self.term));
        self.take_events()
    }

    /// Applies what the terminal asked of its host while parsing; returns the replies.
    fn take_events(&mut self) -> Vec<u8> {
        let events = std::mem::take(&mut *self.events.0.lock().unwrap_or_else(|e| e.into_inner()));
        let mut reply = Vec::new();
        for event in events {
            match event {
                TermEvent::PtyWrite(text) => reply.extend_from_slice(text.as_bytes()),
                TermEvent::Title(title) => self.title = Some(title),
                TermEvent::ResetTitle => self.title = None,
                TermEvent::Bell => self.bells += 1,
                // Clipboard access is disabled (see `new`); color and pixel-size queries go
                // unanswered, as on terminals that do not support them.
                _ => {}
            }
        }
        reply
    }

    pub fn resize(&mut self, size: TerminalSize) {
        let size = size.normalized();
        if size != self.size {
            let (old, new) = (history_limit(self.size.cols), history_limit(size.cols));
            let previous = self.size;
            self.size = size;
            // Narrowing may add lines, so give the rewrap its new allowance up front.
            if new > old {
                self.apply_history_limit();
            } else if new < old {
                // The grid resizes height first. Let rows move between screen and history at the
                // old width before deciding which logical lines the wider grid can retain.
                if size.rows != previous.rows {
                    self.term
                        .resize(TerminalSize::new(previous.cols, size.rows));
                }
                self.with_primary_grid(|grid| trim_before_widening(grid, new));
            }
            self.term.resize(size);
            if new < old {
                self.apply_history_limit();
            }
            if size.cols != previous.cols {
                self.with_primary_grid(compact);
            }
        }
    }

    fn apply_history_limit(&mut self) {
        self.term.set_options(config(self.size.cols));
        // That queues the terminal's title again, which is dropped, not applied: a reset clears
        // that title without saying so, while the one shown stays. Nothing else is queued, since
        // parsing takes its own events as it goes.
        self.events
            .0
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clear();
    }

    /// Access the primary grid, which holds the history even while a program uses the alternate.
    fn with_primary_grid(&mut self, f: impl FnOnce(&mut Grid<GridCell>)) {
        if !self.term.mode().contains(TermMode::ALT_SCREEN) {
            f(self.term.grid_mut());
            return;
        }
        // The terminal hands out the primary screen only by switching to it, and switching back
        // clears the alternate one, which is therefore put back whole. It also saves the primary
        // cursor, as entering the alternate screen did, now at its rewrapped position.
        let alternate = std::mem::replace(self.term.grid_mut(), Grid::new(1, 1, 0));
        self.term.swap_alt();
        f(self.term.grid_mut());
        self.term.swap_alt();
        *self.term.grid_mut() = alternate;
    }

    /// How many lines the view is scrolled up into the history.
    pub fn display_offset(&self) -> usize {
        self.term.grid().display_offset()
    }

    /// Scrolls the view by `lines`: positive goes up into the history, negative back down.
    pub fn scroll(&mut self, lines: i32) {
        self.term.scroll_display(Scroll::Delta(lines));
    }

    /// Scrolls back to the bottom, where new output appears.
    pub fn scroll_to_bottom(&mut self) {
        self.term.scroll_display(Scroll::Bottom);
    }

    /// The grid point under screen cell (`row`, `col`), clamped to the screen.
    fn point(&self, row: u16, col: u16) -> Point {
        let row = row.min(self.size.rows - 1);
        let col = col.min(self.size.cols - 1);
        let offset = self.term.grid().display_offset() as i32;
        Point::new(Line(i32::from(row) - offset), Column(usize::from(col)))
    }

    /// Starts a selection at screen cell (`row`, `col`), on its `side` half.
    pub fn start_selection(&mut self, kind: SelectionKind, row: u16, col: u16, side: Side) {
        let point = self.point(row, col);
        self.term.selection = Some(Selection::new(kind.to_alacritty(), point, side));
    }

    /// Extends the current selection to screen cell (`row`, `col`). Does nothing without one.
    pub fn update_selection(&mut self, row: u16, col: u16, side: Side) {
        let point = self.point(row, col);
        if let Some(selection) = self.term.selection.as_mut() {
            selection.update(point, side);
        }
    }

    pub fn clear_selection(&mut self) {
        self.term.selection = None;
    }

    /// The selected text, history included, or `None` without a selection.
    pub fn selection_text(&self) -> Option<String> {
        self.term.selection_to_string().filter(|s| !s.is_empty())
    }

    /// The bytes to send for pasting `text`. In bracketed paste mode the text is wrapped so the
    /// program knows it was pasted, with any escape character removed so the paste cannot end
    /// itself early; otherwise line breaks become carriage returns, as typed Return keys would.
    pub fn paste_bytes(&self, text: &str) -> Vec<u8> {
        self.paste_bytes_in(text, self.bracketed_paste())
    }

    /// Whether the program asked for bracketed paste, so a paste reaches it marked as one
    /// instead of as typed lines that each run.
    pub fn bracketed_paste(&self) -> bool {
        self.term.mode().contains(TermMode::BRACKETED_PASTE)
    }

    fn paste_bytes_in(&self, text: &str, bracketed: bool) -> Vec<u8> {
        if bracketed {
            let mut out = b"\x1b[200~".to_vec();
            out.extend(text.replace('\x1b', "").bytes());
            out.extend_from_slice(b"\x1b[201~");
            out
        } else {
            text.replace("\r\n", "\r").replace('\n', "\r").into_bytes()
        }
    }

    /// The visible screen.
    pub fn snapshot(&self) -> TerminalSnapshot {
        let content = self.term.renderable_content();
        let colors = content.colors;
        let resolve = |color: Color| -> Color {
            let index = match color {
                Color::Named(named) => named as usize,
                Color::Indexed(index) => usize::from(index),
                Color::Spec(_) => return color,
            };
            colors[index].map_or(color, Color::Spec)
        };
        let offset = content.display_offset;
        let cols = usize::from(self.size.cols);
        let rows = usize::from(self.size.rows);
        let blank = Cell {
            c: ' ',
            zerowidth: None,
            fg: Color::Named(NamedColor::Foreground),
            bg: Color::Named(NamedColor::Background),
            flags: CellFlags::empty(),
            selected: false,
        };
        let mut cells = vec![blank; cols * rows];
        let selection = content.selection;
        for indexed in content.display_iter {
            let row = indexed.point.line.0 + offset as i32;
            let col = indexed.point.column.0;
            if row < 0 || row as usize >= rows || col >= cols {
                continue;
            }
            let cell = indexed.cell;
            cells[row as usize * cols + col] = Cell {
                c: cell.c,
                zerowidth: cell.zerowidth().map(Box::from),
                fg: resolve(cell.fg),
                bg: resolve(cell.bg),
                flags: cell.flags,
                selected: selection.is_some_and(|s| s.contains(indexed.point)),
            };
        }
        let cursor_row = content.cursor.point.line.0 + offset as i32;
        let cursor = (content.cursor.shape != CursorShape::Hidden
            && (0..rows as i32).contains(&cursor_row))
        .then_some(Cursor {
            row: cursor_row as u16,
            col: content.cursor.point.column.0 as u16,
            shape: content.cursor.shape,
        });
        TerminalSnapshot {
            size: self.size,
            cells,
            cursor,
            display_offset: offset,
            history_lines: self.term.grid().history_size(),
            mode: content.mode,
            title: self.title.clone(),
            bells: self.bells,
            has_selection: self.term.selection.as_ref().is_some_and(|s| !s.is_empty()),
        }
    }
}

impl std::fmt::Debug for TerminalModel {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TerminalModel")
            .field("size", &self.size)
            .finish_non_exhaustive()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn model(cols: u16, rows: u16) -> TerminalModel {
        TerminalModel::new(TerminalSize::new(cols, rows))
    }

    /// Prints more lines than any terminal keeps.
    fn fill(term: &mut TerminalModel) {
        for i in 0..SCROLLBACK_LINES + 100 {
            term.advance(format!("line {i}\r\n").as_bytes());
        }
    }

    fn history_bytes(term: &TerminalModel) -> usize {
        term.snapshot().history_lines * usize::from(term.size().cols) * size_of::<GridCell>()
    }

    #[test]
    fn an_ordinary_width_keeps_every_scrollback_line() {
        let mut term = model(80, 24);
        fill(&mut term);
        assert_eq!(term.snapshot().history_lines, SCROLLBACK_LINES);
        assert!(history_bytes(&term) <= SCROLLBACK_BYTES);
    }

    #[test]
    fn a_wide_terminal_keeps_what_fits_the_byte_budget() {
        let mut term = model(500, 24);
        fill(&mut term);
        let lines = term.snapshot().history_lines;
        assert!(lines < SCROLLBACK_LINES);
        assert!(history_bytes(&term) <= SCROLLBACK_BYTES);
        let one_more = (lines + 1) * 500 * size_of::<GridCell>();
        assert!(one_more > SCROLLBACK_BYTES, "the budget is used");
    }

    #[test]
    fn resizing_applies_the_budget_of_the_new_width() {
        let mut term = model(80, 24);
        fill(&mut term);
        term.scroll(i32::MAX / 2);
        term.resize(TerminalSize::new(500, 24));
        let wide = term.snapshot().history_lines;
        assert_eq!(wide, history_limit(500));
        assert!(term.display_offset() <= wide);

        term.resize(TerminalSize::new(80, 24));
        fill(&mut term);
        assert_eq!(term.snapshot().history_lines, SCROLLBACK_LINES);
    }

    #[test]
    fn a_full_history_of_short_lines_is_trimmed_before_rows_grow() {
        let mut term = model(80, 24);
        fill(&mut term);
        let grid = term.term.grid_mut();
        let limit = history_limit(500);
        trim_before_widening(grid, limit);
        assert!((limit..=limit + grid.screen_lines() + 1).contains(&grid.history_size()));
        assert_eq!(grid.columns(), 80);
    }

    #[test]
    fn widening_mixed_history_matches_rewrapping_before_trimming() {
        let mut term = model(80, 24);
        let wrapped = format!("{}界{}", "x".repeat(79), "y".repeat(500));
        for i in 0..3_500 {
            if i % 4 == 0 {
                term.advance(wrapped.as_bytes());
            }
            term.advance(format!("{i}\r\n").as_bytes());
        }
        term.scroll(i32::MAX / 2);

        let size = TerminalSize::new(500, 35);
        let mut expected = term.term.grid().clone();
        expected.resize(true, size.screen_lines(), size.columns());
        expected.update_history(history_limit(size.cols));

        term.resize(size);
        let grid = term.term.grid();
        assert_eq!(grid.history_size(), expected.history_size());
        assert_eq!(grid.display_offset(), expected.display_offset());
        assert_eq!(grid.cursor.point, expected.cursor.point);
        for line in grid.topmost_line().0..=grid.bottommost_line().0 {
            assert_eq!(grid[Line(line)], expected[Line(line)], "line {line}");
        }
    }

    // Lines that wrapped at the narrow width join at the wide one, and then fit its budget.
    #[test]
    fn widening_keeps_wrapped_output_that_still_fits() {
        let mut term = model(80, 24);
        for i in 0..2_000 {
            term.advance(format!("{i:0>400}\r\n").as_bytes());
        }
        assert!(term.snapshot().history_lines > history_limit(500));
        term.resize(TerminalSize::new(500, 24));
        let lines = term.snapshot().history_lines;
        assert!((1_900..=2_000).contains(&lines), "{lines}");
        term.scroll(i32::MAX / 2);
        assert_eq!(term.snapshot().row_text(0), format!("{:0>400}", 0));
    }

    #[test]
    fn compact_keeps_exact_fit_buffers_and_releases_excess_capacity() {
        let mut grid = Grid::<GridCell>::new(2, 80, 0);
        let mut roomy = Vec::with_capacity(1_000);
        roomy.resize_with(80, GridCell::default);
        grid[Line(1)] = Row::from_vec(roomy, 0);
        grid.resize(true, 2, 500);
        let exact_fit = grid[Line(0)][..].as_ptr();

        compact(&mut grid);

        assert_eq!(grid[Line(0)][..].as_ptr(), exact_fit);
        assert_eq!(grid[Line(1)].front_split_off(500).capacity(), 500);
    }

    #[test]
    fn rows_rebuilt_after_a_resize_keep_their_text_and_take_more() {
        let mut term = model(80, 3);
        term.advance(b"one\r\ntwo\r\nthree\r\nfour");
        term.resize(TerminalSize::new(100, 3));
        term.advance(b"\x1b[?1049h");
        term.advance(b"\x1b[Hpager\r\nrow");
        term.resize(TerminalSize::new(60, 3));
        // The alternate screen is as the program left it, cursor and all.
        term.advance(b"!");
        assert_eq!(term.snapshot().text(), "pager\nrow!\n");
        assert!(term.mode().contains(TermMode::ALT_SCREEN));
        term.advance(b"\x1b[?1049l");
        term.advance(b"\r\nfive");
        assert_eq!(term.snapshot().text(), "three\nfour\nfive");
        term.scroll(2);
        assert_eq!(term.snapshot().text(), "one\ntwo\nthree");
    }

    // The program on the alternate screen (an editor, a pager) is resized; the primary screen's
    // history behind it follows the budget too.
    #[test]
    fn resizing_on_the_alternate_screen_trims_the_history_behind_it() {
        let mut term = model(80, 24);
        fill(&mut term);
        term.advance(b"\x1b[?1049h");
        term.resize(TerminalSize::new(500, 24));
        term.advance(b"\x1b[?1049l");
        assert_eq!(term.snapshot().history_lines, history_limit(500));
    }

    // Restoring the cursor after leaving finds it where the rewrapped text put it.
    #[test]
    fn the_saved_cursor_follows_a_resize_behind_the_alternate_screen() {
        let mut term = model(8, 4);
        term.advance(b"abcdefghijkl");
        term.advance(b"\x1b[?1049h");
        term.resize(TerminalSize::new(16, 4));
        term.advance(b"\x1b[?1049l");
        let left_at = term.snapshot().cursor;
        term.advance(b"\x1b[4;1H\x1b8");
        assert_eq!(term.snapshot().cursor, left_at);
    }

    #[test]
    fn a_resize_after_a_reset_keeps_the_title_shown() {
        let mut term = model(80, 24);
        term.advance(b"\x1b]0;shell\x07\x1bc");
        term.resize(TerminalSize::new(500, 24));
        assert_eq!(term.snapshot().title.as_deref(), Some("shell"));
    }

    // Changing the limit makes the terminal repeat its title; it stays as it was, and the
    // repeats do not pile up on a terminal that gets no more output.
    #[test]
    fn a_resize_keeps_the_title() {
        let mut term = model(80, 24);
        term.advance(b"\x1b]0;shell\x07");
        term.resize(TerminalSize::new(500, 24));
        term.resize(TerminalSize::new(400, 24));
        assert!(term.events.0.lock().unwrap().is_empty());
        assert_eq!(term.snapshot().title.as_deref(), Some("shell"));
    }

    #[test]
    fn sizes_have_a_minimum() {
        assert_eq!(TerminalSize::new(0, 0), TerminalSize { cols: 2, rows: 1 });
        assert_eq!(
            TerminalSize { cols: 1, rows: 0 }.normalized(),
            TerminalSize::new(2, 1)
        );
        assert_eq!(TerminalSize::default(), TerminalSize { cols: 80, rows: 24 });
        // Zeros in a struct literal (a collapsed dock) are raised too.
        let mut term = TerminalModel::new(TerminalSize { cols: 0, rows: 0 });
        assert_eq!(term.size(), TerminalSize::new(2, 1));
        term.resize(TerminalSize { cols: 1, rows: 5 });
        term.start_selection(SelectionKind::Simple, 9, 9, Side::Left);
        assert_eq!(term.snapshot().size, TerminalSize::new(2, 5));
        // A wide character fits, even in the narrowest terminal.
        term.advance("日本語".as_bytes());
        assert!(
            term.snapshot().row(0)[0]
                .flags
                .contains(CellFlags::WIDE_CHAR)
        );
    }

    #[test]
    fn synchronized_updates_are_held_until_ended() {
        let mut term = model(10, 2);
        term.advance(b"\x1b[?2026hprompt$ ");
        assert_eq!(term.snapshot().row_text(0), "", "held back");
        let deadline = term.sync_deadline().expect("a synchronized update");
        assert!(deadline > std::time::Instant::now());
        // The program never ends it (interrupted): ending it applies the output.
        term.end_sync();
        assert_eq!(term.snapshot().row_text(0), "prompt$");
        assert!(term.sync_deadline().is_none());
        assert!(term.end_sync().is_empty(), "nothing to end");
        // An update the program ends itself needs nothing more.
        term.advance(b"\x1b[?2026hx\x1b[?2026l");
        assert!(term.sync_deadline().is_none());
        assert_eq!(term.snapshot().row_text(0), "prompt$ x");
    }

    #[test]
    fn text_lands_on_the_grid_with_the_cursor_after_it() {
        let mut term = model(20, 4);
        assert!(term.advance(b"hello\r\nworld").is_empty());
        let snap = term.snapshot();
        assert_eq!(snap.row_text(0), "hello");
        assert_eq!(snap.row_text(1), "world");
        assert_eq!(snap.cells.len(), 80);
        let cursor = snap.cursor.expect("visible");
        assert_eq!((cursor.row, cursor.col), (1, 5));
        assert_eq!(snap.text(), "hello\nworld\n\n");
    }

    #[test]
    fn sgr_colors_and_attributes_are_kept() {
        let mut term = model(10, 2);
        term.advance(b"\x1b[1;31mR\x1b[0m\x1b[38;2;1;2;3mT\x1b[48;5;200mI");
        let row = term.snapshot().row(0).to_vec();
        assert_eq!(row[0].fg, Color::Named(NamedColor::Red));
        assert!(row[0].flags.contains(CellFlags::BOLD));
        assert_eq!(row[1].fg, Color::Spec(Rgb { r: 1, g: 2, b: 3 }));
        assert!(!row[1].flags.contains(CellFlags::BOLD));
        assert_eq!(row[2].bg, Color::Indexed(200));
    }

    #[test]
    fn redefined_palette_colors_resolve_to_rgb() {
        let mut term = model(10, 2);
        term.advance(b"\x1b]4;1;rgb:ff/80/00\x07\x1b[31mX");
        let snap = term.snapshot();
        assert_eq!(
            snap.row(0)[0].fg,
            Color::Spec(Rgb {
                r: 0xff,
                g: 0x80,
                b: 0
            })
        );
    }

    #[test]
    fn wide_characters_take_two_cells() {
        let mut term = model(10, 2);
        term.advance("日本".as_bytes());
        let snap = term.snapshot();
        assert!(snap.row(0)[0].flags.contains(CellFlags::WIDE_CHAR));
        assert!(snap.row(0)[1].flags.contains(CellFlags::WIDE_CHAR_SPACER));
        assert_eq!(snap.row_text(0), "日本");
    }

    #[test]
    fn queries_are_answered_with_bytes_for_the_remote_program() {
        let mut term = model(20, 5);
        // Cursor position report: row 2, column 4 (1-based).
        let reply = term.advance(b"\r\nabc\x1b[6n");
        assert_eq!(reply, b"\x1b[2;4R");
    }

    #[test]
    fn title_and_bell_are_tracked() {
        let mut term = model(10, 2);
        term.advance(b"\x1b]2;my pod\x07\x07");
        let snap = term.snapshot();
        assert_eq!(snap.title.as_deref(), Some("my pod"));
        assert_eq!(snap.bells, 1);
    }

    #[test]
    fn clipboard_requests_are_ignored() {
        let mut term = model(10, 2);
        // OSC 52 read request: must not be answered with the clipboard.
        let reply = term.advance(b"\x1b]52;c;?\x07");
        assert!(reply.is_empty());
    }

    #[test]
    fn hidden_cursor_is_none() {
        let mut term = model(10, 2);
        term.advance(b"\x1b[?25l");
        assert!(term.snapshot().cursor.is_none());
        term.advance(b"\x1b[?25h");
        assert!(term.snapshot().cursor.is_some());
    }

    #[test]
    fn output_scrolls_into_history_and_the_view_can_follow() {
        let mut term = model(10, 3);
        for i in 0..10 {
            term.advance(format!("line{i}\r\n").as_bytes());
        }
        let snap = term.snapshot();
        assert_eq!(snap.row_text(0), "line8");
        assert_eq!(snap.history_lines, 8);
        term.scroll(2);
        let snap = term.snapshot();
        assert_eq!(snap.display_offset, 2);
        assert_eq!(snap.row_text(0), "line6");
        assert!(snap.cursor.is_none(), "the cursor row is below the view");
        term.scroll_to_bottom();
        assert_eq!(term.snapshot().row_text(0), "line8");
    }

    #[test]
    fn resize_rewraps_the_screen() {
        let mut term = model(10, 3);
        term.advance(b"abc");
        term.resize(TerminalSize::new(4, 2));
        let snap = term.snapshot();
        assert_eq!(snap.size, TerminalSize::new(4, 2));
        assert_eq!(snap.cells.len(), 8);
        assert_eq!(snap.row_text(0), "abc");
    }

    #[test]
    fn selection_marks_cells_and_copies_text() {
        let mut term = model(20, 3);
        term.advance(b"hello world\r\nsecond");
        term.start_selection(SelectionKind::Simple, 0, 6, Side::Left);
        term.update_selection(1, 2, Side::Right);
        assert_eq!(term.selection_text().as_deref(), Some("world\nsec"));
        let snap = term.snapshot();
        assert!(!snap.row(0)[5].selected);
        assert!(snap.row(0)[6].selected);
        assert!(snap.row(1)[2].selected);
        assert!(!snap.row(1)[3].selected);

        term.start_selection(SelectionKind::Word, 0, 1, Side::Left);
        assert_eq!(term.selection_text().as_deref(), Some("hello"));
        term.start_selection(SelectionKind::Lines, 1, 0, Side::Left);
        // Line selections end with the line break.
        assert_eq!(term.selection_text().as_deref(), Some("second\n"));
        term.clear_selection();
        assert_eq!(term.selection_text(), None);
    }

    #[test]
    fn selection_in_scrolled_view_uses_history() {
        let mut term = model(10, 2);
        for i in 0..5 {
            term.advance(format!("l{i}\r\n").as_bytes());
        }
        // Screen: "l4" and an empty line; history: l0 to l3.
        term.scroll(4);
        let snap = term.snapshot();
        assert_eq!(snap.row_text(0), "l0");
        term.start_selection(SelectionKind::Simple, 0, 0, Side::Left);
        term.update_selection(0, 1, Side::Right);
        assert_eq!(term.selection_text().as_deref(), Some("l0"));
        assert!(term.snapshot().has_selection);
        // Scrolled out of view, it is still there to copy.
        term.scroll_to_bottom();
        let snap = term.snapshot();
        assert!(snap.has_selection && !snap.cells.iter().any(|c| c.selected));
        assert_eq!(term.selection_text().as_deref(), Some("l0"));
        // A click without a drag selects nothing; clearing the screen drops a selection.
        term.start_selection(SelectionKind::Simple, 0, 0, Side::Left);
        assert!(!term.snapshot().has_selection);
        term.start_selection(SelectionKind::Lines, 0, 0, Side::Left);
        assert!(term.snapshot().has_selection);
        term.advance(b"\x1b[?1049h");
        assert!(!term.snapshot().has_selection);
    }

    #[test]
    fn paste_follows_bracketed_paste_mode() {
        let mut term = model(10, 2);
        assert_eq!(term.paste_bytes("a\nb\r\nc"), b"a\rb\rc");
        assert!(!term.bracketed_paste());
        term.advance(b"\x1b[?2004h");
        assert!(term.bracketed_paste());
        assert_eq!(
            term.paste_bytes("x\x1b[201~y"),
            b"\x1b[200~x[201~y\x1b[201~".to_vec()
        );
    }

    /// An OSC 2 title sequence with a payload of exactly `payload` bytes, without a terminator.
    fn title_osc(payload: usize) -> Vec<u8> {
        let mut bytes = b"\x1b]2;".to_vec();
        bytes.resize(bytes.len() + payload - 2, b't');
        bytes
    }

    fn marks_at(term: &TerminalModel, col: u16) -> usize {
        term.snapshot().row(0)[usize::from(col)]
            .zerowidth
            .as_ref()
            .map_or(0, |marks| marks.len())
    }

    #[test]
    fn oversized_osc_is_discarded_and_output_resumes() {
        for terminator in [&b"\x07"[..], b"\x1b\\", b"\x18", b"\x1b[0m"] {
            let mut term = model(20, 2);
            let mut input = title_osc(MAX_OSC_PAYLOAD_BYTES + 1);
            input.extend_from_slice(terminator);
            input.extend_from_slice(b"after\x1b[31mX");
            term.advance(&input);
            let snap = term.snapshot();
            assert_eq!(snap.title, None, "after {terminator:?}");
            assert_eq!(snap.row_text(0), "afterX", "after {terminator:?}");
            assert_eq!(
                snap.row(0)[5].fg,
                Color::Named(NamedColor::Red),
                "after {terminator:?}"
            );
        }
    }

    #[test]
    fn unterminated_osc_holds_a_bounded_buffer() {
        let mut term = model(20, 2);
        term.advance(b"\x1b]2;");
        for _ in 0..8 {
            term.advance(&vec![b'x'; MAX_OSC_PAYLOAD_BYTES]);
            assert!(term.osc_limiter.held.len() <= MAX_OSC_PAYLOAD_BYTES + 1);
        }
        assert_eq!(term.osc_limiter.scan, OscScan::Discarding);
        assert_eq!(term.osc_limiter.held.capacity(), 0);
        term.advance(b"\x07ok");
        assert_eq!(term.snapshot().row_text(0), "ok");
    }

    #[test]
    fn osc_at_the_limit_is_still_handled() {
        let mut term = model(20, 2);
        let mut input = title_osc(MAX_OSC_PAYLOAD_BYTES);
        input.push(BEL);
        term.advance(&input);
        let title = term.snapshot().title.expect("title set");
        assert_eq!(title.len(), MAX_OSC_PAYLOAD_BYTES - 2);
    }

    #[test]
    fn long_hyperlink_is_kept() {
        let mut term = model(20, 2);
        let uri = format!("https://example.com/{}", "a".repeat(8000));
        term.advance(format!("\x1b]8;;{uri}\x1b\\link\x1b]8;;\x1b\\ plain").as_bytes());
        let origin = Point::new(Line(0), Column(0));
        let link = term.term.grid()[origin].hyperlink().expect("a link");
        assert_eq!(link.uri(), uri);
        assert_eq!(term.snapshot().row_text(0), "link plain");
    }

    #[test]
    fn marks_past_the_limit_are_dropped_for_that_cell() {
        let mut term = model(10, 2);
        let mut input = String::from("e");
        input.extend(std::iter::repeat_n('\u{301}', MAX_ZEROWIDTH_PER_CELL + 500));
        input.push('f');
        input.push('\u{302}');
        term.advance(input.as_bytes());
        assert_eq!(marks_at(&term, 0), MAX_ZEROWIDTH_PER_CELL);
        let snap = term.snapshot();
        assert_eq!((snap.row(0)[0].c, snap.row(0)[1].c), ('e', 'f'));
        assert_eq!(marks_at(&term, 1), 1, "the next cell has its own count");
        // Writing over a full cell starts it afresh.
        term.advance(b"\r");
        term.advance("g\u{301}".as_bytes());
        assert_eq!(term.snapshot().row(0)[0].c, 'g');
        assert_eq!(marks_at(&term, 0), 1);
    }

    #[test]
    fn marks_are_bounded_when_the_cursor_returns_or_output_is_synchronized() {
        let mut term = model(10, 2);
        term.advance(b"ab");
        for _ in 0..MAX_ZEROWIDTH_PER_CELL + 10 {
            // Back onto `a` and forward again, so no two marks arrive in a row.
            term.advance("\x1b[D\u{301}\x1b[C".as_bytes());
        }
        assert_eq!(marks_at(&term, 0), MAX_ZEROWIDTH_PER_CELL);

        let mut term = model(10, 2);
        let mut input = String::from("\x1b[?2026he");
        input.extend(std::iter::repeat_n('\u{301}', MAX_ZEROWIDTH_PER_CELL + 10));
        input.push_str("\x1b[?2026l");
        term.advance(input.as_bytes());
        assert_eq!(marks_at(&term, 0), MAX_ZEROWIDTH_PER_CELL);
    }

    #[test]
    fn real_combining_and_emoji_sequences_are_intact() {
        let family = "\u{1f468}\u{200d}\u{1f469}\u{200d}\u{1f467}\u{200d}\u{1f466}";
        let mut term = model(20, 2);
        term.advance(format!("e\u{301}\u{323} {family}").as_bytes());
        assert_eq!(marks_at(&term, 0), 2);
        assert!(term.snapshot().row_text(0).starts_with("e\u{301}\u{323} "));
    }

    #[test]
    fn input_split_across_chunks_parses_the_same() {
        let mut input = b"a\x1b]2;my title\x1b\\b".to_vec();
        input.extend_from_slice(&title_osc(MAX_OSC_PAYLOAD_BYTES + 1));
        input.extend_from_slice(b"\x07c\x1b[32md");
        input.extend_from_slice("e".as_bytes());
        for _ in 0..MAX_ZEROWIDTH_PER_CELL + 5 {
            input.extend_from_slice("\u{301}".as_bytes());
        }
        let mut whole = model(20, 2);
        whole.advance(&input);
        let expected = whole.snapshot();
        assert_eq!(expected.title.as_deref(), Some("my title"));
        assert_eq!(
            expected.row_text(0).chars().take(4).collect::<String>(),
            "abcd"
        );

        for chunk in [1, 2, 3, 7, 4096] {
            let mut split = model(20, 2);
            for piece in input.chunks(chunk) {
                split.advance(piece);
            }
            assert_eq!(split.snapshot(), expected, "chunks of {chunk}");
        }
    }

    #[test]
    fn escape_sequences_that_only_look_like_osc_pass_through() {
        // `]` after an intermediate ends that sequence; it does not start an OSC.
        let mut limiter = OscLimiter::new();
        let mut out = Vec::new();
        limiter.filter(b"\x1b(]text", |run| out.extend_from_slice(run));
        assert_eq!(out, b"\x1b(]text");
        assert_eq!(limiter.scan, OscScan::Outside);
    }
}
