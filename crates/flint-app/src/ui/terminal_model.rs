//! The pure parts of a shell tab (#14; UP-41, UP-42): what it runs, how big its grid is for a
//! pixel size, which cell a pointer is over, how a wheel turns into lines, how a screen row
//! splits into runs of text to shape, and the state's wording. No GPUI types, so all of it is
//! testable without a window; the view (`terminal_view.rs`) draws with them.

use flint_core::compare::SideRead;
use flint_core::exec::InputRefused;
use flint_core::handle::ReadOn;
use flint_core::terminal::{Cell, CellFlags, CursorShape, SelectionKind, Side, TerminalSize};
use flint_core::{ClusterId, ExecFailure, ExecFailureKind, ExecRequest, ExecState, SlotBinding};

use super::log_model::Tone;
use super::shell_command::{self, ShellCommand};

/// A row is this many times the font size tall.
pub const LINE_HEIGHT_RATIO: f32 = 1.3;
/// Space between the grid and the tab's edges, in pixels.
pub const PADDING: f32 = 4.;

/// What a shell tab runs: a shell, or a command chosen for it, in one container of a pod. Opening
/// the same request again shows the open tab while its command runs; another command for the same
/// container is another tab.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct ShellRequest {
    pub cluster: ClusterId,
    pub namespace: String,
    pub pod: String,
    /// The uid of the pod the command dialog named: the core sends the exec to no other, and a
    /// pod that takes the name later has tabs of its own. `None`: whichever pod has the name.
    pub uid: Option<String>,
    /// The connection of the cluster the command dialog was confirmed on: the command runs on no
    /// other, not as another user the context has since. `None`: whatever the context is.
    pub on: Option<SlotBinding>,
    /// `None` lets the API server pick, which works when the pod has one container.
    pub container: Option<String>,
    pub command: ShellCommand,
}

/// A pod by name and uid: the one a dialog named, never another that has its name since. Without
/// a uid the two cannot be told apart, so there is none.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BoundPod {
    name: String,
    uid: String,
}

impl BoundPod {
    /// `None` when the uid is not known.
    pub fn new(name: &str, uid: Option<&str>) -> Option<Self> {
        let uid = uid.filter(|uid| !uid.is_empty())?;
        Some(Self {
            name: name.to_owned(),
            uid: uid.to_owned(),
        })
    }

    pub fn name(&self) -> &str {
        &self.name
    }

    /// Why the pod of this name, which has `uid` now, is not this one; an unknown uid is refused.
    pub fn check(&self, uid: Option<&str>) -> Result<(), String> {
        match uid {
            Some(uid) if uid == self.uid => Ok(()),
            Some(uid) if !uid.is_empty() => Err(format!(
                "pod {} was replaced by another pod with the same name",
                self.name
            )),
            _ => Err(uid_unknown(&self.name)),
        }
    }
}

/// Why a shell that must reach one exact pod cannot: the pod's uid is not known.
pub fn uid_unknown(pod: &str) -> String {
    format!("pod {pod} has no uid to tell it from a replacement")
}

impl ShellRequest {
    /// This request, running `command` in `pod` only, on the connection `on` only.
    pub fn running(self, command: ShellCommand, pod: &BoundPod, on: SlotBinding) -> Self {
        Self {
            command,
            pod: pod.name.clone(),
            uid: Some(pod.uid.clone()),
            on: Some(on),
            ..self
        }
    }

    /// The core request, at `size`: the chosen command and no other, or `bash`, else `/bin/sh`
    /// (the core's default).
    pub fn exec_request(&self, size: TerminalSize) -> ExecRequest {
        let mut request =
            ExecRequest::shell(self.cluster.clone(), &self.namespace, &self.pod).size(size);
        if let Some(uid) = &self.uid {
            request = request.in_pod(uid.clone());
        }
        if let Some(on) = self.on {
            request = request.on_connection(on);
        }
        if let Some(container) = &self.container {
            request = request.container(container.clone());
        }
        if let Some(args) = self.command.args() {
            request = request.command(args.to_vec());
        }
        request
    }

    /// The tab's title, such as `demo/web-1 · app`, names the namespace, pod and container:
    /// two pods of the same name in different namespaces never read alike. A chosen command
    /// follows, cut when it is long: `demo/web-1 · app · python3 -i`.
    pub fn title(&self) -> String {
        let mut title = match &self.container {
            Some(container) => format!("{}/{} · {container}", self.namespace, self.pod),
            None => format!("{}/{}", self.namespace, self.pod),
        };
        if let Some(command) = self.command.in_title() {
            title.push_str(" · ");
            title.push_str(&command);
        }
        title
    }

    /// What runs and where, for a sentence: `python3 -i in pod web-1, …`; `default` stands for
    /// the default shell.
    fn runs(&self, default: &str) -> String {
        match self.command.in_sentence() {
            Some(command) => format!("{command} in {}", self.target()),
            None => format!("{default}{}", self.target()),
        }
    }

    /// Where the shell runs, one line each: what a question about what reaches it keeps on show,
    /// labelled as a write confirmation labels its target.
    fn target_lines(&self) -> Vec<String> {
        let line = |label: &str, value: &str| {
            format!("{label}: {}", flint_core::display::single_line(value))
        };
        let mut lines = vec![
            line("Context", &self.cluster),
            line("Namespace", &self.namespace),
            line("Pod", &self.pod),
        ];
        if let Some(container) = &self.container {
            lines.push(line("Container", container));
        }
        // Escaped already.
        if let Some(command) = self.command.in_sentence() {
            lines.push(format!("Command: {command}"));
        }
        lines
    }

    /// Where the shell runs, in words, for a question about what reaches it: `pod web-1,
    /// container app, in namespace demo on kind-dev`.
    pub fn target(&self) -> String {
        let container = match &self.container {
            Some(container) => format!(", container {container},"),
            None => String::new(),
        };
        format!(
            "pod {}{container} in namespace {} on {}",
            self.pod,
            self.namespace,
            flint_core::display::single_line(&self.cluster)
        )
    }

    /// What the tab's tooltip says.
    pub fn tooltip(&self) -> String {
        let mut text = format!("Shell in {}/{}", self.namespace, self.pod);
        if let Some(container) = &self.container {
            text.push_str(&format!(", container {container}"));
        }
        if let Some(command) = self.command.in_tooltip() {
            text.push_str(&format!("\nrunning {command}"));
        }
        text.push_str(&format!("\non {}", self.cluster));
        text
    }
}

/// What a shell tab was opened on: what starting it again, and its container's logs, are held to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ShellOrigin {
    /// Its context's server and whole definition.
    pub read_on: ReadOn,
    /// The uid of its pod, when Flint knew it.
    pub pod: Option<String>,
}

/// What reading the pod of an ended shell says of starting another in it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PodSeen {
    /// The pod the shell was in, by its uid.
    Same(String),
    /// Another pod that has the name since, and when it was made.
    Other {
        uid: String,
        created: Option<String>,
    },
    /// There is such a pod, but Flint never knew which one the shell was in.
    Unsure { uid: String },
    /// The pod may not be read, with why.
    Unread { why: String },
}

impl PodSeen {
    /// What `read`, of pod `pod` by name, says of a shell that was in the pod with uid `was`.
    /// `Err` says why no shell can start: there is no such pod, or it could not be read for
    /// another reason than a missing permission.
    pub fn of(pod: &str, was: Option<&str>, read: SideRead) -> Result<Self, String> {
        let detail = match read {
            SideRead::Present(detail) => detail,
            SideRead::Missing => return Err(format!("there is no pod {pod} any more")),
            SideRead::Unavailable(why) if why.starts_with("Forbidden: ") => {
                return Ok(Self::Unread { why });
            }
            SideRead::Unavailable(why) => {
                return Err(format!("pod {pod} could not be read: {why}"));
            }
            SideRead::Reading => return Err(format!("pod {pod} was not read")),
        };
        let field = |name: &str| {
            let value = detail.object.pointer(name)?.as_str()?;
            (!value.is_empty()).then(|| value.to_owned())
        };
        let Some(uid) = field("/metadata/uid") else {
            return Err(uid_unknown(pod));
        };
        Ok(match was {
            Some(was) if was == uid => Self::Same(uid),
            Some(_) => Self::Other {
                uid,
                created: field("/metadata/creationTimestamp"),
            },
            None => Self::Unsure { uid },
        })
    }
}

/// What Restart Shell asks before it starts a shell in a pod that is not, or may not be, the one
/// `request`'s shell was in: a title and the text.
pub fn new_pod_question(request: &ShellRequest, seen: &PodSeen) -> (String, String) {
    let pod = &request.pod;
    let (title, why) = match seen {
        PodSeen::Other { created, .. } => {
            let made = match created {
                Some(at) => format!(", created {at}"),
                None => String::new(),
            };
            (
                "Open a shell in the new pod?",
                format!(
                    "Pod {pod} was replaced: this is another pod with the same name{made}. Its \
                     files and processes are not those of the pod this shell was in."
                ),
            )
        }
        PodSeen::Same(_) | PodSeen::Unsure { .. } => (
            "Open a shell in this pod?",
            format!(
                "Flint does not know which pod this shell was in, so pod {pod} may be another one \
                 with the same name."
            ),
        ),
        PodSeen::Unread { why } => (
            "Open a shell without checking the pod?",
            format!(
                "You may not read pod {pod}, so Flint cannot tell whether it was replaced by \
                 another one with the same name. {why}"
            ),
        ),
    };
    (
        title.to_owned(),
        format!("{why}\n\nThe shell opens in {}.", request.target()),
    )
}

/// One cell's size in pixels.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct CellSize {
    pub width: f32,
    pub height: f32,
}

impl CellSize {
    /// A cell of a monospace font `font_size` big whose glyphs advance `advance`.
    pub fn new(advance: f32, font_size: f32) -> Self {
        Self {
            width: advance.max(1.),
            height: (font_size * LINE_HEIGHT_RATIO).round().max(1.),
        }
    }
}

/// The grid that fits an area `width` by `height` pixels (padding included), at least the
/// smallest terminal ([`TerminalSize::new`]).
pub fn grid_size(width: f32, height: f32, cell: CellSize) -> TerminalSize {
    let fit = |space: f32, step: f32| -> u16 {
        let n = ((space - 2. * PADDING) / step).floor();
        if n.is_finite() && n > 0. {
            n.min(f32::from(u16::MAX)) as u16
        } else {
            0
        }
    };
    TerminalSize::new(fit(width, cell.width), fit(height, cell.height))
}

/// The screen cell under a point `x`, `y` pixels from the grid's top-left corner, and which half
/// of it: what a selection starts or ends on. Points off the grid are clamped to its edge.
pub fn cell_at(x: f32, y: f32, cell: CellSize, size: TerminalSize) -> (u16, u16, Side) {
    let clamp = |v: f32, step: f32, count: u16| -> (u16, f32) {
        let pos = v / step;
        if pos < 0. {
            (0, 0.)
        } else if pos >= f32::from(count) {
            (count - 1, 1.)
        } else {
            (pos.floor() as u16, pos.fract())
        }
    };
    let (row, _) = clamp(y, cell.height, size.rows);
    let (col, within) = clamp(x, cell.width, size.cols);
    let side = if within < 0.5 {
        Side::Left
    } else {
        Side::Right
    };
    (row, col, side)
}

/// How a click (and the drag after it) selects: cells, whole words on a double click, whole
/// lines on a triple click, a rectangle with Option (Alt) held.
pub fn selection_kind(click_count: usize, alt: bool) -> SelectionKind {
    match click_count {
        _ if alt => SelectionKind::Block,
        2 => SelectionKind::Word,
        n if n >= 3 => SelectionKind::Lines,
        _ => SelectionKind::Simple,
    }
}

/// Turns wheel and trackpad movement into whole lines, keeping the fraction for next time so
/// slow trackpad scrolling still moves.
#[derive(Debug, Default)]
pub struct WheelLines {
    remainder: f32,
}

impl WheelLines {
    /// The lines to scroll for `dy` pixels (positive: up into the history) at `line_height`.
    pub fn lines(&mut self, dy: f32, line_height: f32) -> i32 {
        let total = self.remainder + dy / line_height;
        let whole = total.trunc();
        self.remainder = total - whole;
        whole as i32
    }

    pub fn reset(&mut self) {
        self.remainder = 0.;
    }
}

/// The most a single paste sends to a shell. The session's input queue is unbounded (#152), and
/// a shell reads a paste as typed input, so a huge clipboard is refused instead of queued.
pub const MAX_PASTE_BYTES: usize = 256 * 1024;

/// What pasting a text into a shell takes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PasteCheck {
    /// Send it: no line break, so nothing runs until Return is pressed.
    Paste,
    /// Send it only if the program takes pastes bracketed (the core checks its live mode,
    /// `ExecSession::paste_if_bracketed`); otherwise ask first, since each line break is a
    /// Return and runs what came before it as it arrives.
    Lines,
    /// Ask first, whatever the program takes: it holds a control character ([`acts_as_key`]).
    Controls,
    /// Refuse it: it holds `bytes` bytes, more than [`MAX_PASTE_BYTES`].
    TooLarge { bytes: usize },
}

/// What pasting `text` takes. Any line break (`\n`, `\r` or both) is a Return, even a single
/// one at the end of one line: without bracketed paste it would run that line unasked. A control
/// character is asked about even without one: Ctrl-C, Ctrl-D or Ctrl-O act at once, and the
/// terminal takes some of them as keys inside a bracketed paste too.
pub fn paste_check(text: &str) -> PasteCheck {
    if text.len() > MAX_PASTE_BYTES {
        return PasteCheck::TooLarge { bytes: text.len() };
    }
    if text.contains(acts_as_key) {
        return PasteCheck::Controls;
    }
    if text.contains(['\r', '\n']) {
        return PasteCheck::Lines;
    }
    PasteCheck::Paste
}

/// Whether the shell can take a pasted `c` as a key press that does more than type: a control
/// character other than a line break (asked about on its own) or a tab, common in indented text.
fn acts_as_key(c: char) -> bool {
    c.is_control() && !matches!(c, '\t' | '\r' | '\n')
}

/// `text`'s lines, split at `\r\n`, `\r` or `\n`. Only the one line break at the very end
/// starts no line; blank lines before it count, since each is a Return of its own.
fn paste_lines(text: &str) -> Vec<&str> {
    let body = text
        .strip_suffix("\r\n")
        .or_else(|| text.strip_suffix(['\r', '\n']))
        .unwrap_or(text);
    body.split("\r\n")
        .flat_map(|line| line.split(['\r', '\n']))
        .collect()
}

/// The most lines a paste question shows: past what anyone reads, and what the dialog lays out.
const PREVIEW_LINES: usize = 1000;
/// The most characters a paste question shows, over all lines.
const PREVIEW_CHARS: usize = 20_000;

/// What a paste question shows of a text.
#[derive(Debug, PartialEq, Eq)]
struct PastePreview {
    text: String,
    /// How many characters at the end, line breaks included, are not in it.
    hidden: usize,
}

/// `text` as a paste question shows it: every line in full, up to [`PREVIEW_LINES`] and
/// [`PREVIEW_CHARS`], with control characters drawn as their symbols (an escape as `␛`) and
/// invisible or reordering ones as `\u{...}` escapes, so what would run reads as it is.
fn paste_preview(text: &str) -> PastePreview {
    let mut shown = Vec::new();
    // Characters of `text` up to the end of what is shown, and of all before the current line.
    let (mut read, mut before) = (0, 0);
    let mut room = PREVIEW_CHARS;
    let mut rest = text;
    for line in paste_lines(text).into_iter().take(PREVIEW_LINES) {
        if room == 0 {
            break;
        }
        let chars = line.chars().count();
        let taken = chars.min(room);
        // An empty line is the bar alone: words for it would read as pasted.
        let mut out = String::from(if line.is_empty() { "│" } else { "│ " });
        for c in line.chars().take(taken) {
            push_visible(&mut out, c);
        }
        if taken < chars {
            out.push('…');
        }
        room -= taken;
        shown.push(out);
        // `\r\n` is one line break and two characters.
        rest = &rest[line.len()..];
        let break_len = match rest.as_bytes() {
            [b'\r', b'\n', ..] => 2,
            [_, ..] => 1,
            [] => 0,
        };
        rest = &rest[break_len..];
        read = before + taken + if taken == chars { break_len } else { 0 };
        before += chars + break_len;
    }
    PastePreview {
        text: shown.join("\n"),
        hidden: text.chars().count() - read,
    }
}

/// Pushes `c` as it reads: a C0 control or DEL as its symbol (Unicode's Control Pictures), any
/// other control, invisible, reordering or line-breaking character as a `\u{...}` escape. So is a
/// printed symbol, which would pass for the control it pictures.
pub(super) fn push_visible(out: &mut String, c: char) {
    match u32::from(c) {
        code @ 0..=0x1f => out.push(char::from_u32(0x2400 + code).unwrap_or('?')),
        0x7f => out.push('\u{2421}'),
        _ if c.is_control()
            || matches!(c, '\u{2400}'..='\u{2426}')
            || flint_core::display::is_invisible(c)
            || (c.is_whitespace() && c != ' ') =>
        {
            out.extend(c.escape_unicode())
        }
        _ => out.push(c),
    }
}

/// What a paste confirmation says.
#[derive(Debug, PartialEq, Eq)]
pub struct PasteQuestion {
    pub title: String,
    /// What pasting does, then the text pasted, then where it goes.
    pub text: String,
    /// How many lines at the end of `text` say where it goes: always on show, above the rest.
    pub pinned: usize,
    /// The button that sends it.
    pub ok: &'static str,
}

/// What pasting `text` into `request`'s shell asks. The shell takes it as one paste
/// (`bracketed`), without its escape characters, or line by line as if typed: then a last line with
/// no line break after it waits, and every other one runs. The text shown is what arrives.
pub fn paste_question(text: &str, bracketed: bool, request: &ShellRequest) -> PasteQuestion {
    // As the core sends it (`TerminalModel::paste_bytes`), which all below is about: without its
    // escape characters a text can have fewer lines, as `\r` and `\n` meet.
    let arrives = match bracketed {
        true => text.replace('\x1b', ""),
        false => text.to_owned(),
    };
    let breaks = arrives.contains(['\r', '\n']);
    let last_runs = arrives.ends_with(['\r', '\n']);
    let runs = breaks && !bracketed;
    let title = match (breaks, paste_lines(&arrives).len()) {
        (false, _) => "Paste control characters?".to_owned(),
        (true, 1) if runs => "Paste and run 1 line?".to_owned(),
        (true, 1) => "Paste 1 line?".to_owned(),
        (true, n) => format!("Paste {n} lines?"),
    };
    let mut parts = Vec::new();
    if breaks {
        parts.push(match (bracketed, paste_lines(&arrives).len(), last_runs) {
            (true, ..) => {
                "The shell takes this as one paste: its line breaks do not run it as it arrives."
            }
            (false, 1, _) => "The line runs as soon as it arrives, as if typed.",
            (false, _, true) => "Each line runs as soon as it arrives, as if typed.",
            (false, _, false) => {
                "Each line but the last runs as soon as it arrives, as if typed. The last line \
                 is typed but not run."
            }
        }
        .to_owned());
    }
    if arrives.len() != text.len() {
        parts.push("Its escape characters are left out.".to_owned());
    }
    if arrives.contains(acts_as_key) {
        parts.push(
            "It holds control characters, shown here as symbols or codes. The shell can take \
             them as keys pressed, such as Ctrl-C."
                .to_owned(),
        );
    }
    let preview = paste_preview(&arrives);
    // Before the text, where it is read without scrolling to the end.
    if preview.hidden > 0 {
        parts.push(format!(
            "It is too long to show in full: its last {} characters are not shown here, but are \
             pasted too.",
            preview.hidden
        ));
    }
    parts.push(preview.text);
    let target = request.target_lines();
    parts.push(target.join("\n"));
    PasteQuestion {
        title,
        text: parts.join("\n\n"),
        pinned: target.len(),
        ok: if runs { "Paste and Run" } else { "Paste" },
    }
}

/// What closing a running shell's tab asks: a title, then the shell it disconnects from and what
/// that leaves. Only Flint's connection ends: the pod is told nothing, so what runs there may go
/// on, and Flint cannot see whether it does.
pub fn close_question(request: &ShellRequest) -> (String, String) {
    (
        "Close the shell?".to_owned(),
        format!(
            "Closing this tab ends Flint's connection to {}. A command still running in it may go \
             on in the pod. What this tab shows is not kept.",
            request.runs("the shell in ")
        ),
    )
}

/// Why a paste was refused.
pub fn paste_too_large(bytes: usize) -> String {
    format!(
        "Not pasted: the clipboard holds {}, more than the {} a shell tab pastes at once.",
        byte_size(bytes),
        byte_size(MAX_PASTE_BYTES)
    )
}

/// `512 bytes`, `256 KB`, `3.2 MB`.
/// What a shell tab says when the core refused keystrokes or a paste (`paste`): the shell is
/// not reading what it was sent before, and the session holds no more.
pub fn input_refused(refused: InputRefused, paste: bool) -> String {
    format!(
        "{}: the shell is not reading its input, and {} already waits for it.",
        if paste { "Not pasted" } else { "Keys not sent" },
        byte_size(refused.queued)
    )
}

/// What a shell tab says when input could not be replayed to the shell that started
/// ([`flint_core::ExecSnapshot::input_not_replayed`]).
pub const INPUT_NOT_REPLAYED: &str =
    "This shell did not receive what was typed while the first shell was tried. Type it again.";

/// The same, for a shell that had already ended when the tab learned of it.
pub const INPUT_NOT_REPLAYED_ENDED: &str =
    "This shell ended without receiving what was typed while the first shell was tried.";

fn byte_size(bytes: usize) -> String {
    const KB: usize = 1024;
    const MB: usize = 1024 * KB;
    if bytes >= MB {
        format!("{:.1} MB", bytes as f64 / MB as f64)
    } else if bytes >= KB {
        format!("{} KB", bytes / KB)
    } else {
        format!("{bytes} bytes")
    }
}

/// How the cursor is drawn.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CursorLook {
    /// A filled block, its character in the cursor's text color.
    Block,
    /// A block's outline.
    Hollow,
    Beam {
        faded: bool,
    },
    Underline {
        faded: bool,
    },
}

/// The cursor for the program's `shape`: solid while the tab has focus, a hollow block or a
/// faded beam or underline without it, and none once the session ended (nothing more can be
/// typed, so a cursor would only suggest otherwise).
pub fn cursor_look(shape: CursorShape, focused: bool, live: bool) -> Option<CursorLook> {
    if !live {
        return None;
    }
    match shape {
        CursorShape::Block if focused => Some(CursorLook::Block),
        CursorShape::Block | CursorShape::HollowBlock => Some(CursorLook::Hollow),
        CursorShape::Beam => Some(CursorLook::Beam { faded: !focused }),
        CursorShape::Underline => Some(CursorLook::Underline { faded: !focused }),
        CursorShape::Hidden => None,
    }
}

/// The state in a few words, and the tone to draw it in.
pub fn state_text(state: &ExecState) -> (Tone, String) {
    match state {
        ExecState::Connecting => (Tone::Muted, "Connecting…".to_owned()),
        ExecState::Running { command } => (
            Tone::Live,
            format!("Running {}", shell_command::running_words(command)),
        ),
        ExecState::Exited { code: Some(0) } => (Tone::Muted, "Exited (code 0)".to_owned()),
        ExecState::Exited { code: Some(code) } => (Tone::Warning, format!("Exited (code {code})")),
        ExecState::Exited { code: None } => (Tone::Warning, "Ended, no exit status".to_owned()),
        // Core ended it as the tab does ([`toolbar_state`]).
        ExecState::Failed(f)
            if matches!(
                f.kind,
                ExecFailureKind::ContextChanged | ExecFailureKind::EndedStale
            ) =>
        {
            context_changed()
        }
        ExecState::Failed(f)
            if matches!(
                f.kind,
                ExecFailureKind::NotStartedMoved
                    | ExecFailureKind::NotStartedRemoved
                    | ExecFailureKind::NotStartedStale
                    | ExecFailureKind::NotStartedReconnected
            ) =>
        {
            (
                Tone::Warning,
                "Did not start: the context changed".to_owned(),
            )
        }
        // Why is said once, in the tab's banner ([`failure_words`]).
        ExecState::Failed(_) => (Tone::Danger, "Failed".to_owned()),
        ExecState::Closed => (Tone::Muted, "Closed".to_owned()),
    }
}

/// What an ended shell's banner says of how it ended. Without a status Flint knows only that the
/// connection closed.
pub fn exited_words(code: Option<i32>) -> String {
    let how = match code {
        Some(code) => format!("The shell exited with code {code}."),
        None => "The shell ended with no exit status. Anything you started may still be running \
                 in the pod."
            .to_owned(),
    };
    format!("{how} Its output stays here until you close the tab.")
}

/// Why the app ended a shell itself, whatever its session says.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ShellEnd {
    /// Its cluster was disconnected, as asked.
    Disconnected,
    /// Its context points at another API server now.
    ContextMoved,
}

/// What the toolbar says: why the app ended the shell itself, if it did, else the session's
/// state ([`state_text`]).
pub fn toolbar_state(state: &ExecState, ended: Option<ShellEnd>) -> (Tone, String) {
    match ended {
        Some(ShellEnd::Disconnected) => (Tone::Muted, "Ended: disconnected".to_owned()),
        Some(ShellEnd::ContextMoved) => context_changed(),
        None => state_text(state),
    }
}

/// The shell's status in a few words, for the tab list and the tab's accessible label: how it
/// exited or, in short, why it failed. A missing program is named when `command` chose it.
pub fn tab_status_text(
    state: &ExecState,
    ended: Option<ShellEnd>,
    command: &ShellCommand,
) -> String {
    let failure = match (ended, state) {
        (Some(ShellEnd::Disconnected), _) => return "disconnected".to_owned(),
        (Some(ShellEnd::ContextMoved), _) => return "context changed".to_owned(),
        (None, ExecState::Exited { code: Some(code) }) => return format!("exited, code {code}"),
        (None, ExecState::Failed(failure)) => failure,
        (None, ExecState::Connecting) => return "starting".to_owned(),
        (None, ExecState::Running { .. }) => return "live".to_owned(),
        (None, ExecState::Exited { code: None }) => return "ended, no exit status".to_owned(),
        (None, ExecState::Closed) => return "closed".to_owned(),
    };
    if is_missing(failure)
        && let Some(program) = command.program_name()
    {
        return format!("{program} not in image");
    }
    use ExecFailureKind as K;
    match failure.kind {
        K::Server => match Refusal::of(&failure.message) {
            Refusal::Forbidden => "no permission",
            Refusal::NotRunning => "container not running",
            Refusal::Missing => "command not in image",
            Refusal::NotFound => "pod not found",
            Refusal::Unknown => "failed",
        },
        K::SignIn => "sign-in failed",
        K::Unreachable => "cluster unreachable",
        K::Connection => "connection broke",
        K::Upgrade => "connection can't carry a shell",
        K::MissingShell => "no shell in image",
        K::Protected => "cluster protected",
        K::ContextChanged | K::EndedStale => "context changed",
        K::NotStartedMoved | K::NotStartedRemoved | K::NotStartedStale => {
            "not started, context changed"
        }
        K::NotStartedReconnected => "not started, connection changed",
        K::NotStartedReplaced => "not started, pod replaced or gone",
        K::NotStartedUnconfirmed => "not started, pod not checked",
        K::Other => "failed",
    }
    .to_owned()
}

fn context_changed() -> (Tone, String) {
    (Tone::Warning, "Ended: the context changed".to_owned())
}

/// Why a shell could not run, in plain words, and what was said (by the server, the
/// connection or Flint's client), as the detail behind the banner's disclosure. Where the
/// failure came from is typed ([`ExecFailureKind`]), so a local error (a missing auth plugin,
/// an unreadable client certificate) is never worded as the pod's; only the server's own
/// refusals are told apart by their words. A missing program is named when `command` chose it: no
/// other was tried.
pub fn failure_words(failure: &ExecFailure, command: &ShellCommand) -> (String, String) {
    (headline(failure, command), failure_detail(failure))
}

fn headline(failure: &ExecFailure, command: &ShellCommand) -> String {
    let words = match failure.kind {
        ExecFailureKind::Server => Refusal::of(&failure.message).words(),
        kind => kind_words(kind),
    };
    match command.program_name() {
        Some(program) if is_missing(failure) => format!("{program} is not in this container."),
        _ => words.to_owned(),
    }
}

/// Whether the container has no such program: neither shell, or not the command chosen.
pub fn is_missing(failure: &ExecFailure) -> bool {
    failure.kind == ExecFailureKind::MissingShell
        || (failure.kind == ExecFailureKind::Server
            && Refusal::of(&failure.message) == Refusal::Missing)
}

fn kind_words(kind: ExecFailureKind) -> &'static str {
    match kind {
        ExecFailureKind::SignIn => "Flint couldn't sign in to the cluster.",
        ExecFailureKind::Unreachable => "Flint couldn't reach the cluster.",
        // The command had started (`ExecFailureKind::Connection`), and nothing told it to stop.
        ExecFailureKind::Connection => {
            "The connection to the shell broke. Anything you started may still be running in the \
             pod."
        }
        ExecFailureKind::MissingShell => "Neither bash nor sh is in this container.",
        ExecFailureKind::Protected => {
            "This cluster is protected (read-only in Flint): unlock it to open a shell."
        }
        ExecFailureKind::Upgrade => {
            "The connection to the cluster can't carry a shell (a proxy may be blocking \
             WebSocket upgrades)."
        }
        ExecFailureKind::ContextChanged => {
            "Flint ended its connection to the shell: its context now points to another cluster, \
             or is gone."
        }
        ExecFailureKind::NotStartedMoved => {
            "The shell did not start: its context now points to another cluster."
        }
        ExecFailureKind::NotStartedRemoved => {
            "The shell did not start: its context is no longer in your kubeconfig files."
        }
        ExecFailureKind::NotStartedStale => {
            "The shell did not start: its context changed since this tab was opened."
        }
        ExecFailureKind::NotStartedReconnected => {
            "The shell did not start: the connection to its cluster changed since the command was \
             chosen. Open it again from the pod."
        }
        ExecFailureKind::NotStartedReplaced => {
            "The shell did not start: the pod it was opened for was replaced or is gone. Open it \
             again from the new pod."
        }
        ExecFailureKind::NotStartedUnconfirmed => {
            "The shell did not start: Flint couldn't check that this is still the same pod."
        }
        ExecFailureKind::EndedStale => {
            "Flint ended its connection to the shell: its context changed since this tab was opened."
        }
        ExecFailureKind::Other | ExecFailureKind::Server => "The shell could not start.",
    }
}

/// Whether starting the shell again would fail the same way: the server refused it for want of
/// permission, which only a change on the cluster fixes, the container has no such program, or the
/// pod or the connection its command was chosen for is no longer there.
pub fn restart_is_pointless(failure: &ExecFailure) -> bool {
    matches!(
        failure.kind,
        ExecFailureKind::NotStartedReplaced | ExecFailureKind::NotStartedReconnected
    ) || is_missing(failure)
        || (failure.kind == ExecFailureKind::Server
            && Refusal::of(&failure.message) == Refusal::Forbidden)
}

/// What a failure said, in full, with credentials hidden: exec errors carry the server's own
/// text and the connection's. What the tab shows and what Copy error copies both come from here.
pub fn failure_said(failure: &ExecFailure) -> String {
    flint_core::redact::hide_server_credentials(failure.message.trim())
}

/// What was said, without the core's own lead-in where the headline already says it: "The
/// connection to the shell broke." over "the exec connection broke: reset" says "broke" once.
fn failure_detail(failure: &ExecFailure) -> String {
    let said = failure_said(failure);
    let said = said.as_str();
    match failure.kind {
        ExecFailureKind::Connection => said
            .strip_prefix("the exec connection broke:")
            .map_or(said, str::trim)
            .to_owned(),
        _ => said.to_owned(),
    }
}

/// Why the API server refused or failed an exec, told from what it said.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Refusal {
    Forbidden,
    NotRunning,
    /// The container has no such program: the container runtime says so, naming it (`exec: "nu":
    /// executable file not found in $PATH`). A missing file on the way to the pod is not this.
    Missing,
    NotFound,
    Unknown,
}

impl Refusal {
    fn of(said: &str) -> Self {
        let lower = said.to_lowercase();
        let has = |needle: &str| lower.contains(needle);
        if lower.starts_with("forbidden") || has("is forbidden") {
            Self::Forbidden
        } else if has("container not found")
            || has("not running")
            || has("completed pod")
            || has("is waiting to start")
            || has("containercreating")
        {
            Self::NotRunning
        } else if has("exec: \"")
            && (has("executable file not found") || has("no such file or directory"))
        {
            Self::Missing
        } else if lower.starts_with("notfound") || has("not found") {
            Self::NotFound
        } else {
            Self::Unknown
        }
    }

    fn words(self) -> &'static str {
        match self {
            Self::Forbidden => "You don't have permission to open a shell in this pod.",
            Self::NotRunning => "The container is not running, so a shell can't start in it.",
            Self::Missing => "The command is not in this container.",
            Self::NotFound => "The pod was not found, or the server can't open a shell in it.",
            Self::Unknown => "The shell could not start.",
        }
    }
}

/// A piece of a screen row shaped and drawn as one line of text from column `col`. Every
/// character in it takes one cell, so a monospace grid stays aligned; a wide character (two
/// cells) or one with combining marks gets a segment of its own.
#[derive(Debug, Clone, PartialEq)]
pub struct Segment<S> {
    pub col: u16,
    pub text: String,
    /// Consecutive runs of the text, in bytes, with their style.
    pub runs: Vec<(usize, S)>,
    /// A wide character or one with combining marks: drawn at its natural width.
    pub isolated: bool,
}

/// Splits a screen row into [`Segment`]s. `styles[i]` is cell `i`'s style; `blank` says whether
/// a cell draws nothing (a space without underline), so text is broken there instead of shaped.
pub fn row_segments<S: Clone + PartialEq>(
    row: &[Cell],
    styles: &[S],
    blank: impl Fn(&Cell, &S) -> bool,
) -> Vec<Segment<S>> {
    let mut segments = Vec::new();
    let mut current: Option<Segment<S>> = None;
    let flush = |current: &mut Option<Segment<S>>, segments: &mut Vec<Segment<S>>| {
        if let Some(segment) = current.take() {
            segments.push(segment);
        }
    };
    for (ix, (cell, style)) in row.iter().zip(styles).enumerate() {
        if cell
            .flags
            .intersects(CellFlags::WIDE_CHAR_SPACER | CellFlags::LEADING_WIDE_CHAR_SPACER)
        {
            continue;
        }
        if blank(cell, style) {
            flush(&mut current, &mut segments);
            continue;
        }
        let col = ix as u16;
        let isolated = cell.flags.contains(CellFlags::WIDE_CHAR) || cell.zerowidth.is_some();
        let mut text = String::from(cell.c);
        if let Some(extra) = &cell.zerowidth {
            text.extend(extra.iter());
        }
        if isolated {
            flush(&mut current, &mut segments);
            segments.push(Segment {
                col,
                runs: vec![(text.len(), style.clone())],
                text,
                isolated: true,
            });
            continue;
        }
        let segment = current.get_or_insert_with(|| Segment {
            col,
            text: String::new(),
            runs: Vec::new(),
            isolated: false,
        });
        segment.text.push_str(&text);
        match segment.runs.last_mut() {
            Some((len, last)) if last == style => *len += text.len(),
            _ => segment.runs.push((text.len(), style.clone())),
        }
    }
    flush(&mut current, &mut segments);
    segments
}

/// Consecutive cells of a row that share a value (a background color), as (first column,
/// cell count, value); cells without one are skipped.
pub fn spans<T: PartialEq + Copy>(values: &[Option<T>]) -> Vec<(u16, u16, T)> {
    let mut spans: Vec<(u16, u16, T)> = Vec::new();
    for (ix, value) in values.iter().enumerate() {
        let Some(value) = *value else { continue };
        match spans.last_mut() {
            Some((start, len, last)) if *last == value && usize::from(*start + *len) == ix => {
                *len += 1;
            }
            _ => spans.push((ix as u16, 1, value)),
        }
    }
    spans
}

#[cfg(test)]
mod tests {
    use flint_core::terminal::{Color, NamedColor};

    use super::*;

    const CELL: CellSize = CellSize {
        width: 8.,
        height: 16.,
    };

    fn cell(c: char) -> Cell {
        Cell {
            c,
            zerowidth: None,
            fg: Color::Named(NamedColor::Foreground),
            bg: Color::Named(NamedColor::Background),
            flags: CellFlags::empty(),
            selected: false,
        }
    }

    fn row(text: &str) -> Vec<Cell> {
        text.chars().map(cell).collect()
    }

    #[test]
    fn requests_name_the_container_and_build_the_core_request() {
        let request = ShellRequest {
            cluster: "kind".into(),
            namespace: "demo".into(),
            pod: "web-1".into(),
            container: Some("app".into()),
            command: ShellCommand::default(),
            uid: None,
            on: None,
        };
        // The namespace is in the title: two `web-1` pods never read alike.
        assert_eq!(request.title(), "demo/web-1 · app");
        assert_eq!(
            request.target(),
            "pod web-1, container app, in namespace demo on kind"
        );
        assert_eq!(
            request.tooltip(),
            "Shell in demo/web-1, container app\non kind"
        );
        let exec = request.exec_request(TerminalSize::new(100, 30));
        assert_eq!(exec.container.as_deref(), Some("app"));
        assert_eq!(exec.size, TerminalSize::new(100, 30));
        assert_eq!(exec.command, None, "bash, then /bin/sh");
        let any = ShellRequest {
            container: None,
            ..request
        };
        assert_eq!(any.title(), "demo/web-1");
        assert_eq!(any.target(), "pod web-1 in namespace demo on kind");
        assert_eq!(any.exec_request(TerminalSize::default()).container, None);
    }

    // covers UP-41: the terminal resizes with the window.
    #[test]
    fn the_grid_fills_the_area_less_its_padding() {
        assert_eq!(
            CellSize::new(7.2, 12.),
            CellSize {
                width: 7.2,
                height: 16.
            }
        );
        // 808 - 8 = 800 wide: 100 columns; 400 - 8 = 392 high: 24 rows.
        assert_eq!(grid_size(808., 400., CELL), TerminalSize::new(100, 24));
        assert_eq!(grid_size(815.9, 407.9, CELL), TerminalSize::new(100, 24));
        // Too small (or not laid out yet): the smallest terminal.
        assert_eq!(grid_size(0., 0., CELL), TerminalSize::new(2, 1));
        assert_eq!(grid_size(f32::NAN, 10., CELL), TerminalSize::new(2, 1));
    }

    // covers UP-41: dragging selects the cells under the pointer.
    #[test]
    fn points_map_to_cells_and_their_halves() {
        let size = TerminalSize::new(10, 5);
        assert_eq!(cell_at(0., 0., CELL, size), (0, 0, Side::Left));
        assert_eq!(cell_at(11., 17., CELL, size), (1, 1, Side::Left));
        assert_eq!(cell_at(13., 17., CELL, size), (1, 1, Side::Right));
        // Off the grid: clamped to the nearest edge cell.
        assert_eq!(cell_at(-5., -5., CELL, size), (0, 0, Side::Left));
        assert_eq!(cell_at(500., 500., CELL, size), (4, 9, Side::Right));
    }

    #[test]
    fn the_cursor_follows_focus_and_goes_once_the_session_ends() {
        use CursorShape::*;
        assert_eq!(cursor_look(Block, true, true), Some(CursorLook::Block));
        assert_eq!(cursor_look(Block, false, true), Some(CursorLook::Hollow));
        assert_eq!(
            cursor_look(Beam, false, true),
            Some(CursorLook::Beam { faded: true })
        );
        assert_eq!(cursor_look(Hidden, true, true), None);
        for shape in [Block, HollowBlock, Beam, Underline] {
            assert_eq!(cursor_look(shape, true, false), None, "{shape:?}");
        }
    }

    // covers UP-41: a paste holding a line break (even one line ending in one) would run in a
    // shell without bracketed paste, so it is confirmed first, naming where it goes; a huge
    // clipboard is refused.
    #[test]
    fn pastes_are_checked_before_they_run() {
        assert_eq!(paste_check("ls -la"), PasteCheck::Paste);
        assert_eq!(paste_check("ls -la\tx"), PasteCheck::Paste);
        // One line ending in a line break runs at once: it is asked about like several.
        for one in ["rm -rf /tmp/x\n", "rm -rf /tmp/x\r", "rm -rf /tmp/x\r\n"] {
            assert_eq!(paste_check(one), PasteCheck::Lines, "{one:?}");
        }
        assert_eq!(paste_check("\n"), PasteCheck::Lines);
        assert_eq!(paste_check("\nls"), PasteCheck::Lines);
        assert_eq!(paste_check("echo a\necho b\r\necho c\n"), PasteCheck::Lines);
        assert_eq!(paste_check("a\rb"), PasteCheck::Lines);
        let huge = "x".repeat(MAX_PASTE_BYTES + 1);
        assert_eq!(
            paste_check(&huge),
            PasteCheck::TooLarge {
                bytes: MAX_PASTE_BYTES + 1
            }
        );
        let request = ShellRequest {
            cluster: "prod-eu".into(),
            namespace: "payments".into(),
            pod: "api-1".into(),
            container: Some("app".into()),
            command: ShellCommand::default(),
            uid: None,
            on: None,
        };
        assert_eq!(
            close_question(&request),
            (
                "Close the shell?".to_owned(),
                "Closing this tab ends Flint's connection to the shell in pod api-1, container \
                 app, in namespace payments on prod-eu. A command still running in it may go on \
                 in the pod. What this tab shows is not kept."
                    .to_owned()
            )
        );
        let refused = InputRefused {
            bytes: 300 * 1024,
            queued: 1024 * 1024,
        };
        assert_eq!(
            input_refused(refused, true),
            "Not pasted: the shell is not reading its input, and 1.0 MB already waits for it."
        );
        assert_eq!(
            input_refused(
                InputRefused {
                    bytes: 1,
                    ..refused
                },
                false
            ),
            "Keys not sent: the shell is not reading its input, and 1.0 MB already waits for it."
        );
        assert_eq!(
            paste_too_large(3 * 1024 * 1024 + 200 * 1024),
            "Not pasted: the clipboard holds 3.2 MB, more than the 256 KB a shell tab pastes at \
             once."
        );
        assert_eq!(byte_size(512), "512 bytes");
    }

    #[test]
    fn clicks_choose_how_a_selection_grows() {
        assert_eq!(selection_kind(1, false), SelectionKind::Simple);
        assert_eq!(selection_kind(2, false), SelectionKind::Word);
        assert_eq!(selection_kind(3, false), SelectionKind::Lines);
        assert_eq!(selection_kind(4, false), SelectionKind::Lines);
        assert_eq!(selection_kind(1, true), SelectionKind::Block);
    }

    #[test]
    fn the_wheel_scrolls_whole_lines_and_keeps_the_rest() {
        let mut wheel = WheelLines::default();
        assert_eq!(wheel.lines(40., 16.), 2);
        // 8 px left over plus 10 more: one more line.
        assert_eq!(wheel.lines(10., 16.), 1);
        assert_eq!(wheel.lines(-32., 16.), -1);
        wheel.reset();
        assert_eq!(wheel.lines(15., 16.), 0);
    }

    // covers UP-41: a pod is told from its replacement by uid, and an unknown one is refused.
    #[test]
    fn a_bound_pod_is_only_itself() {
        for unknown in [None, Some("")] {
            assert_eq!(BoundPod::new("web-0", unknown), None);
        }
        let pod = BoundPod::new("web-0", Some("uid-1")).unwrap();
        assert_eq!(pod.check(Some("uid-1")), Ok(()));
        assert!(pod.check(Some("uid-2")).unwrap_err().contains("replaced"));
        for unknown in [None, Some("")] {
            assert!(pod.check(unknown).unwrap_err().contains("no uid"));
        }
    }

    fn shell(command: &str) -> ShellRequest {
        ShellRequest {
            cluster: "main".into(),
            namespace: "demo".into(),
            pod: "web-1".into(),
            container: Some("app".into()),
            command: ShellCommand::parse(command).unwrap(),
            uid: None,
            on: None,
        }
    }

    // covers UP-41: a chosen command is the request's, as separate arguments, and is named
    // wherever the tab is; the default shell sends none and names none.
    #[test]
    fn a_chosen_command_is_sent_and_named() {
        let request = shell("sh -c 'a b'");
        let sent = request.exec_request(Default::default()).command;
        assert_eq!(sent.unwrap(), ["sh", "-c", "a b"]);
        assert_eq!(request.title(), "demo/web-1 · app · sh -c 'a b'");
        assert!(request.tooltip().contains("\nrunning sh -c 'a b'\n"));
        assert!(
            close_question(&request).1.starts_with(
                "Closing this tab ends Flint's connection to sh -c 'a b' in pod web-1"
            )
        );
        assert_ne!(request, shell("sh -c a b"));

        let pod = BoundPod::new("web-1", Some("uid-1")).unwrap();
        let on = SlotBinding {
            generation: 1,
            definition: 2,
        };
        let default = request.running(ShellCommand::default(), &pod, on);
        let sent = default.exec_request(Default::default());
        assert_eq!(sent.uid.as_deref(), Some("uid-1"), "for that pod only");
        assert_eq!(sent.on, Some(on), "on that connection only");
        assert_eq!(shell("sh").exec_request(Default::default()).uid, None);
        assert_eq!(default.exec_request(Default::default()).command, None);
        assert_eq!(default.title(), "demo/web-1 · app");
        assert!(
            close_question(&default)
                .1
                .starts_with("Closing this tab ends Flint's connection to the shell in pod web-1")
        );
    }

    // covers UP-41: a program the container lacks is named, however the runtime reports it.
    #[test]
    fn a_missing_chosen_program_is_named() {
        let nu = ShellCommand::parse("nu --login").unwrap();
        for (kind, said) in [
            (ExecFailureKind::MissingShell, "missing"),
            (
                ExecFailureKind::Server,
                "exec: \"nu\": executable file not found in $PATH",
            ),
        ] {
            let failure = ExecFailure::new(kind, said);
            assert_eq!(
                failure_words(&failure, &nu).0,
                "nu is not in this container."
            );
            let failed = ExecState::Failed(failure);
            assert_eq!(tab_status_text(&failed, None, &nu), "nu not in image");
        }
        let denied = ExecFailure::new(ExecFailureKind::Server, "InternalError: boom");
        assert_eq!(failure_words(&denied, &nu).0, "The shell could not start.");
    }

    // covers UP-41: the tab says whether the shell connects, runs, exited (with its code) or
    // failed (and why).
    #[test]
    fn states_read_well() {
        assert_eq!(
            state_text(&ExecState::Connecting),
            (Tone::Muted, "Connecting…".into())
        );
        assert_eq!(
            state_text(&ExecState::Running {
                command: vec!["/bin/sh".into()]
            }),
            (Tone::Live, "Running /bin/sh".into())
        );
        assert_eq!(
            state_text(&ExecState::Exited { code: Some(0) }),
            (Tone::Muted, "Exited (code 0)".into())
        );
        assert_eq!(
            state_text(&ExecState::Exited { code: Some(130) }),
            (Tone::Warning, "Exited (code 130)".into())
        );
        // Why it failed is said once, in the banner, not again beside the state.
        assert_eq!(
            state_text(&ExecState::Failed(ExecFailure::new(
                ExecFailureKind::Server,
                "pods \"x\" not found"
            ))),
            (Tone::Danger, "Failed".into())
        );
        assert_eq!(state_text(&ExecState::Closed).1, "Closed");
        // covers UP-06: core ended it because its context changed, as the tab would.
        assert_eq!(
            state_text(&ExecState::Failed(ExecFailure::new(
                ExecFailureKind::ContextChanged,
                "\"main\" now points to a different API server"
            ))),
            (Tone::Warning, "Ended: the context changed".into())
        );
    }

    // covers UP-41: common exec failures read in plain words, the server's text kept as the
    // detail.
    #[test]
    fn exec_failures_read_in_plain_words() {
        let words = |kind, said: &str| {
            failure_words(&ExecFailure::new(kind, said), &ShellCommand::default()).0
        };
        let server = |said: &str| words(ExecFailureKind::Server, said);
        assert_eq!(
            server("Forbidden: pods \"web\" is forbidden: User \"jane\" cannot create pods/exec"),
            "You don't have permission to open a shell in this pod."
        );
        assert_eq!(
            server("NotFound: subresource exec is not recorded"),
            "The pod was not found, or the server can't open a shell in it."
        );
        assert_eq!(
            server("unable to upgrade connection: container not found (\"app\")"),
            "The container is not running, so a shell can't start in it."
        );
        assert_eq!(
            server(
                "BadRequest: cannot exec into a container in a completed pod; current phase is Succeeded"
            ),
            "The container is not running, so a shell can't start in it."
        );
        assert_eq!(server("InternalError: boom"), "The shell could not start.");
        // covers UP-41: one whose pod was replaced says where to open it, and offers no restart.
        let replaced = ExecFailure::new(ExecFailureKind::NotStartedReplaced, "replaced");
        assert!(
            failure_words(&replaced, &ShellCommand::default())
                .0
                .ends_with("Open it again from the new pod.")
        );
        assert!(restart_is_pointless(&replaced));
        let reconnected = ExecFailure::new(ExecFailureKind::NotStartedReconnected, "changed");
        assert!(
            failure_words(&reconnected, &ShellCommand::default())
                .0
                .ends_with("chosen. Open it again from the pod.")
        );
        assert!(restart_is_pointless(&reconnected));
        // covers UP-06: a shell refused before it started does not read as one that ran.
        assert_eq!(
            words(ExecFailureKind::NotStartedMoved, "moved"),
            "The shell did not start: its context now points to another cluster."
        );
        assert_eq!(
            words(ExecFailureKind::NotStartedRemoved, "gone"),
            "The shell did not start: its context is no longer in your kubeconfig files."
        );
        assert_eq!(
            words(ExecFailureKind::NotStartedStale, "stale"),
            "The shell did not start: its context changed since this tab was opened."
        );
        assert_eq!(
            words(ExecFailureKind::EndedStale, "stale"),
            "Flint ended its connection to the shell: its context changed since this tab was opened."
        );
        assert_eq!(
            state_text(&ExecState::Failed(ExecFailure::new(
                ExecFailureKind::NotStartedMoved,
                "moved"
            )))
            .1,
            "Did not start: the context changed"
        );
        // Local errors read as Flint's, whatever their words say: a missing auth plugin is
        // "not found on PATH", a missing client certificate "No such file or directory".
        assert_eq!(
            words(
                ExecFailureKind::SignIn,
                "the exec plugin gke-gcloud-auth-plugin was not found on PATH"
            ),
            "Flint couldn't sign in to the cluster."
        );
        assert_eq!(
            words(
                ExecFailureKind::SignIn,
                "No such file or directory (os error 2)"
            ),
            "Flint couldn't sign in to the cluster."
        );
        assert_eq!(
            words(ExecFailureKind::Unreachable, "not connected"),
            "Flint couldn't reach the cluster."
        );
        // covers UP-54
        assert_eq!(
            words(ExecFailureKind::Protected, "prod is protected"),
            "This cluster is protected (read-only in Flint): unlock it to open a shell."
        );
        assert_eq!(
            words(
                ExecFailureKind::MissingShell,
                "exec: \"/bin/sh\": stat /bin/sh: no such file or directory"
            ),
            "Neither bash nor sh is in this container."
        );
        assert_eq!(
            words(
                ExecFailureKind::Upgrade,
                "failed to switch protocol: 200 OK"
            ),
            "The connection to the cluster can't carry a shell (a proxy may be blocking \
             WebSocket upgrades)."
        );
        // A bare 404 (a proxy's page) names no cause: it is never worded as the pod's.
        assert_eq!(
            words(
                ExecFailureKind::Other,
                "the server answered 404 Not Found: is the server URL (and its path) right?"
            ),
            "The shell could not start."
        );
        assert_eq!(
            words(
                ExecFailureKind::Connection,
                "the exec connection broke: reset"
            ),
            "The connection to the shell broke. Anything you started may still be running in the pod."
        );
        assert_eq!(
            failure_words(
                &ExecFailure::new(
                    ExecFailureKind::Connection,
                    "the exec connection broke: reset"
                ),
                &ShellCommand::default()
            )
            .1,
            "reset"
        );
        assert_eq!(
            failure_words(
                &ExecFailure::new(
                    ExecFailureKind::Upgrade,
                    "failed to switch protocol: 200 OK"
                ),
                &ShellCommand::default()
            )
            .1,
            "failed to switch protocol: 200 OK",
            "other kinds keep what was said"
        );
        // covers UP-06
        assert_eq!(
            words(
                ExecFailureKind::ContextChanged,
                "\"main\" is no longer in your kubeconfig files"
            ),
            "Flint ended its connection to the shell: its context now points to another cluster, \
             or is gone."
        );
        assert_eq!(
            failure_words(
                &ExecFailure::new(ExecFailureKind::Server, " boom "),
                &ShellCommand::default()
            )
            .1,
            "boom"
        );
    }

    // covers #271: what a failed shell shows and copies hides credentials, and keeps the rest.
    #[test]
    fn a_failed_shells_text_hides_credentials() {
        let said = "Forbidden: pods \"web-1\" is forbidden: User \"viewer\" cannot create \
                    resource \"pods/exec\"; Authorization: Bearer abcdefghijklmnop0123 via \
                    https://10.0.0.1:6443/api?token=s3cr3tvalue99&watch=true";
        for kind in [
            ExecFailureKind::Server,
            ExecFailureKind::Connection,
            ExecFailureKind::Upgrade,
        ] {
            let failure = ExecFailure::new(kind, said);
            for shown in [
                failure_said(&failure),
                failure_words(&failure, &ShellCommand::default()).1,
            ] {
                assert!(!shown.contains("abcdefghijklmnop0123"), "{shown}");
                assert!(!shown.contains("s3cr3tvalue99"), "{shown}");
                assert!(shown.contains("User \"viewer\" cannot create"), "{shown}");
                assert!(
                    shown.contains("https://10.0.0.1:6443/api?token="),
                    "{shown}"
                );
            }
        }
        // A permission refusal, or no such program, makes starting again pointless.
        let refused = ExecFailure::new(ExecFailureKind::Server, "Forbidden: pods is forbidden");
        assert!(restart_is_pointless(&refused) && !is_missing(&refused));
        for (kind, said) in [
            (ExecFailureKind::MissingShell, "missing"),
            (
                ExecFailureKind::Server,
                "exec: \"nu\": executable file not found in $PATH",
            ),
        ] {
            let missing = ExecFailure::new(kind, said);
            assert!(restart_is_pointless(&missing) && is_missing(&missing));
        }
        let broke = ExecFailure::new(ExecFailureKind::Connection, "pods is forbidden");
        assert!(!restart_is_pointless(&broke));
        let other = ExecFailure::new(ExecFailureKind::Server, "container not found");
        assert!(!restart_is_pointless(&other));
    }

    // covers UP-41: a control character acts as a key whatever the program takes, so it is asked
    // about with or without a line break; a tab in indented text is not.
    #[test]
    fn control_characters_in_a_paste_are_asked_about() {
        for text in [
            "ls\u{3}",
            "ls\u{f}",
            "\u{1b}[A",
            "a\u{7f}b",
            "a\u{9b}b",
            "a\nb\u{4}\n",
        ] {
            assert_eq!(paste_check(text), PasteCheck::Controls, "{text:?}");
        }
        assert_eq!(paste_check("\tif x:\n\t\ty\n"), PasteCheck::Lines);
        let question = paste_question("ls\u{3}\u{9b}", false, &shell("bash"));
        assert_eq!(question.title, "Paste control characters?");
        assert_eq!(question.ok, "Paste", "nothing in it runs by itself");
        assert_eq!(
            question.text,
            "It holds control characters, shown here as symbols or codes. The shell can take them \
             as keys pressed, such as Ctrl-C.\n\n│ ls␃\\u{9b}\n\nContext: main\nNamespace: \
             demo\nPod: web-1\nContainer: app\nCommand: bash"
        );
        let both = paste_question("ls\u{3}\n", false, &shell("bash"));
        assert_eq!(both.title, "Paste and run 1 line?");
        assert!(both.text.starts_with("The line runs as soon as it arrives"));
        assert!(both.text.contains("control characters"));
    }

    // covers UP-41: the question says what runs, and that a last line without a line break waits.
    #[test]
    fn a_paste_question_says_whether_the_last_line_runs() {
        let request = ShellRequest {
            command: ShellCommand::default(),
            ..shell("sh")
        };
        let one = paste_question("rm -rf /data\n", false, &request);
        assert_eq!(
            one,
            PasteQuestion {
                title: "Paste and run 1 line?".into(),
                text: "The line runs as soon as it arrives, as if typed.\n\n│ rm -rf /data\n\n\
                       Context: main\nNamespace: demo\nPod: web-1\nContainer: app"
                    .into(),
                pinned: 4,
                ok: "Paste and Run",
            }
        );
        let all = paste_question("a\nb\n", false, &request);
        let waits = paste_question("a\nb", false, &request);
        assert_eq!(
            (&*all.title, &*waits.title),
            ("Paste 2 lines?", "Paste 2 lines?")
        );
        assert!(
            all.text
                .starts_with("Each line runs as soon as it arrives, as if typed.\n")
        );
        assert!(
            waits.text.starts_with(
                "Each line but the last runs as soon as it arrives, as if typed. The last line is \
                 typed but not run.\n"
            ),
            "{}",
            waits.text
        );
        assert!(!all.text.contains("bracketed"));
    }

    // covers UP-41: every line of a paste is in its question, in full, with what draws misleadingly
    // spelled out; past the cap the question says how much it leaves out, before the text.
    #[test]
    fn a_paste_question_shows_the_whole_text() {
        let shown = |text: &str| {
            let preview = paste_preview(text);
            assert_eq!(preview.hidden, 0, "{text:?}");
            preview.text
        };
        assert_eq!(shown("a\x1b[2Jb\n"), "│ a␛[2Jb");
        assert_eq!(shown("\r\n"), "│");
        assert_eq!(shown("(empty line)\n\n"), "│ (empty line)\n│");
        // Blank lines before the last line break are Returns too.
        assert_eq!(shown("echo ok\r\n\r\n"), "│ echo ok\n│");
        assert_eq!(shown("rm\u{202e}x\u{200b}\n"), "│ rm\\u{202e}x\\u{200b}");
        let mut many: Vec<String> = (1..=50).map(|n| format!("echo {n}")).collect();
        many.push(format!("{}; rm -rf /data", "x".repeat(500)));
        let all = shown(&many.join("\n"));
        assert_eq!(all.lines().count(), 51);
        assert!(all.ends_with("x; rm -rf /data"), "a long line is whole");

        let over = paste_preview(&format!("{}\nrm\n", "x".repeat(PREVIEW_CHARS + 5)));
        assert_eq!(over.text, format!("│ {}…", "x".repeat(PREVIEW_CHARS)));
        assert_eq!(over.hidden, 5 + "\nrm\n".len());
        // The last characters of the text, each half of a Windows line break among them.
        let windows = paste_preview(&"a\r\n".repeat(PREVIEW_LINES + 2));
        assert_eq!(windows.hidden, 2 * "a\r\n".len());
        assert_eq!(shown("a\r\nb\r\n"), "│ a\n│ b");
        // A printed symbol does not pass for the control it pictures.
        assert_eq!(shown("␃\u{3}"), "│ \\u{2403}␃");
        let lines = paste_preview(&"a\n".repeat(PREVIEW_LINES + 2));
        assert_eq!(lines.text.lines().count(), PREVIEW_LINES);
        assert_eq!(lines.hidden, 2 * "a\n".len());
        let question = paste_question(&"a\n".repeat(PREVIEW_LINES + 2), false, &shell("sh")).text;
        let said = question
            .find("its last 4 characters are not shown")
            .unwrap();
        assert!(said < question.find('│').unwrap(), "before the text");
    }

    // covers UP-41: only a connection that broke under a started shell warns that its work may go on.
    #[test]
    fn only_a_broken_connection_warns_that_work_goes_on() {
        use ExecFailureKind as K;
        let warns = |kind| {
            let failure = ExecFailure::new(kind, "x");
            failure_words(&failure, &ShellCommand::default())
                .0
                .contains("may still be running in the pod")
        };
        assert!(warns(K::Connection));
        for kind in [K::Unreachable, K::SignIn, K::Upgrade, K::Server, K::Other] {
            assert!(!warns(kind), "{kind:?}");
        }
    }

    // covers UP-41: a missing file on the way to the pod says nothing of the container: Restart
    // stays, and no logs take its place.
    #[test]
    fn a_missing_file_elsewhere_is_no_missing_shell() {
        for said in [
            "error dialing backend: dial unix /run/tunnel.sock: connect: no such file or directory",
            "Internal error: open /etc/kubernetes/pki/ca.crt: no such file or directory",
        ] {
            let failure = ExecFailure::new(ExecFailureKind::Server, said);
            assert!(!is_missing(&failure), "{said}");
            assert!(!restart_is_pointless(&failure), "{said}");
            let words = failure_words(&failure, &ShellCommand::default()).0;
            assert_eq!(words, "The shell could not start.");
        }
    }

    // covers UP-41: without a status Flint does not know that the shell exited, or that what ran in
    // it stopped.
    #[test]
    fn an_end_without_a_status_is_no_exit() {
        let ended = ExecState::Exited { code: None };
        assert_eq!(
            state_text(&ended),
            (Tone::Warning, "Ended, no exit status".into())
        );
        let banner = exited_words(None);
        assert!(banner.starts_with("The shell ended with no exit status. Anything you started"));
        assert!(banner.contains("may still be running in the pod"));
        assert!(!exited_words(Some(3)).contains("still be running"));
    }

    // covers UP-41: in a shell that takes pastes as one text nothing runs as it arrives, and the
    // question shows the text without the escape characters that are left out.
    #[test]
    fn a_paste_question_says_what_a_bracketed_paste_does() {
        let question = paste_question("a\u{1b}[A\nb\u{3}\n", true, &shell("sh"));
        assert_eq!(question.title, "Paste 2 lines?");
        assert_eq!(question.ok, "Paste");
        assert!(!question.text.contains("runs as soon"), "{}", question.text);
        assert!(
            question
                .text
                .starts_with("The shell takes this as one paste")
        );
        assert!(
            question
                .text
                .contains("Its escape characters are left out.")
        );
        assert!(question.text.contains("│ a[A\n│ b␃\n"), "{}", question.text);
        // The lines are those that arrive: these two line breaks become one.
        let joined = paste_question("a\r\u{1b}\nb\n", true, &shell("sh"));
        assert_eq!(joined.title, "Paste 2 lines?");
        assert!(joined.text.contains("│ a\n│ b\n\n"), "{}", joined.text);
        let one = paste_question("a\u{3}\n", true, &shell("sh"));
        assert_eq!(one.title, "Paste 1 line?");
        let typed = paste_question("a\u{1b}[A\nb\u{3}\n", false, &shell("sh"));
        assert_eq!(typed.ok, "Paste and Run");
        assert!(typed.text.contains("│ a␛[A\n│ b␃\n"), "{}", typed.text);
        assert!(!typed.text.contains("left out"));
    }

    // covers UP-41: a shell the app ended says which of the two reasons it was.
    #[test]
    fn a_shell_the_app_ended_says_why() {
        let running = ExecState::Running {
            command: vec!["bash".into()],
        };
        let said = |why| {
            (
                toolbar_state(&running, why),
                tab_status_text(&running, why, &ShellCommand::default()),
            )
        };
        assert_eq!(
            said(Some(ShellEnd::Disconnected)),
            (
                (Tone::Muted, "Ended: disconnected".into()),
                "disconnected".into()
            )
        );
        assert_eq!(
            said(Some(ShellEnd::ContextMoved)),
            (
                (Tone::Warning, "Ended: the context changed".into()),
                "context changed".into()
            )
        );
        assert_eq!(said(None).1, "live");
    }

    // covers UP-42: the tab list says how a shell exited or, in short, why it failed.
    #[test]
    fn the_tab_list_says_how_a_shell_ended() {
        let said = |state| tab_status_text(&state, None, &ShellCommand::default());
        assert_eq!(said(ExecState::Connecting), "starting");
        assert_eq!(said(ExecState::Exited { code: Some(3) }), "exited, code 3");
        assert_eq!(
            said(ExecState::Exited { code: None }),
            "ended, no exit status"
        );
        let failed = |kind, message: &str| said(ExecState::Failed(ExecFailure::new(kind, message)));
        let server = |message: &str| failed(ExecFailureKind::Server, message);
        assert_eq!(server("pods \"web\" is forbidden: no"), "no permission");
        assert_eq!(
            server("container not found (\"app\")"),
            "container not running"
        );
        assert_eq!(server("InternalError: boom"), "failed");
        assert_eq!(failed(ExecFailureKind::Connection, "x"), "connection broke");
        assert_eq!(
            failed(ExecFailureKind::MissingShell, "x"),
            "no shell in image"
        );
    }

    // covers UP-41: only the pod with the same uid is the same; an unknown uid on either side is
    // never taken for it.
    #[test]
    fn a_pod_read_tells_the_same_pod_from_another() {
        let read = |uid: &str| {
            SideRead::Present(std::sync::Arc::new(flint_core::ObjectDetail {
                object: serde_json::json!({"metadata": {"uid": uid}}),
                yaml: String::new(),
                managed_fields: None,
                events: Vec::new(),
                events_truncated: false,
                events_error: None,
            }))
        };
        let of = |was, read| PodSeen::of("web", was, read);
        assert_eq!(of(Some("a"), read("a")), Ok(PodSeen::Same("a".into())));
        let other = PodSeen::Other {
            uid: "b".into(),
            created: None,
        };
        assert_eq!(of(Some("a"), read("b")), Ok(other.clone()));
        let unsure = PodSeen::Unsure { uid: "b".into() };
        assert_eq!(of(None, read("b")), Ok(unsure.clone()));
        assert!(of(Some("a"), read("")).is_err());
        assert!(of(Some("a"), SideRead::Missing).is_err());
        let request = shell("sh");
        assert!(
            new_pod_question(&request, &other)
                .1
                .contains("was replaced")
        );
        assert!(
            !new_pod_question(&request, &unsure)
                .1
                .contains("was replaced")
        );
    }

    fn blank(cell: &Cell, _: &u8) -> bool {
        cell.c == ' '
    }

    // covers UP-41: colored output keeps its columns.
    #[test]
    fn rows_split_into_styled_runs_broken_at_blanks() {
        let cells = row("ls  -la");
        let styles = [1u8, 1, 0, 0, 2, 2, 3];
        let segments = row_segments(&cells, &styles, blank);
        assert_eq!(
            segments,
            vec![
                Segment {
                    col: 0,
                    text: "ls".into(),
                    runs: vec![(2, 1)],
                    isolated: false
                },
                Segment {
                    col: 4,
                    text: "-la".into(),
                    runs: vec![(2, 2), (1, 3)],
                    isolated: false
                },
            ]
        );
    }

    // covers UP-41: wide characters take two cells and the text after them stays aligned.
    #[test]
    fn wide_and_combining_characters_get_segments_of_their_own() {
        let mut cells = row("a界 b");
        cells[1].flags = CellFlags::WIDE_CHAR;
        cells[2] = Cell {
            flags: CellFlags::WIDE_CHAR_SPACER,
            ..cell(' ')
        };
        cells[3] = cell('e');
        cells[3].zerowidth = Some(Box::new(['\u{301}']));
        cells.push(cell('c'));
        let styles = vec![0u8; cells.len()];
        let segments = row_segments(&cells, &styles, blank);
        let shown: Vec<(u16, &str, bool)> = segments
            .iter()
            .map(|s| (s.col, s.text.as_str(), s.isolated))
            .collect();
        assert_eq!(
            shown,
            vec![
                (0, "a", false),
                (1, "界", true),
                (3, "e\u{301}", true),
                (4, "c", false)
            ]
        );
        assert_eq!(segments[1].runs, vec![("界".len(), 0)]);
    }

    #[test]
    fn spans_merge_adjacent_equal_values() {
        let values = [None, Some(1), Some(1), Some(2), None, Some(2), Some(2)];
        assert_eq!(spans(&values), vec![(1, 2, 1), (3, 1, 2), (5, 2, 2)]);
        assert!(spans::<u8>(&[None, None]).is_empty());
    }
}
