//! View tests for a shell tab, in a headless GPUI window (`#[gpui_kit::test]`), over a session
//! the test drives ([`FakeExec`]): it prints output, sets the state, and reads back what the tab
//! sent. Keys go through the registry's key bindings, as in the app.

use std::cell::Cell;
use std::rc::Rc;

use flint_core::exec::{INPUT_BUDGET, fake::FakeExec};
use flint_core::terminal::TerminalSize;
use flint_core::{ExecFailure, ExecFailureKind, ExecState, TerminalSnapshot};
use gpui_kit::component::WindowExt as _;
use gpui_kit::test::{ClickOptions, TestAppContextExt as _, TestWindowExt as _};
use gpui_kit::{
    AnyWindowHandle, AppContext as _, Bounds, ClipboardItem, Entity, InputHandler as _, Modifiers,
    MouseButton, MouseDownEvent, MouseMoveEvent, MouseUpEvent, PlatformInput, Point, ScrollDelta,
    Task, TestAppContext, WindowBounds, WindowOptions, point, px, size,
};
use serde_json::json;

use super::{NoteKind, RESIZE_DELAY, TerminalInput, TerminalView};
use crate::ui::dock::{DockItem as _, TabKey, TabStatus};
use crate::ui::registry::{self, SelectText, TERMINAL_COPY, TERMINAL_PASTE};
use crate::ui::support_tests::WAIT;
use crate::ui::terminal_model::{MAX_PASTE_BYTES, PADDING, ShellEnd, ShellRequest};

fn request() -> ShellRequest {
    ShellRequest {
        cluster: "test".into(),
        namespace: "demo".into(),
        pod: "web-1".into(),
        container: Some("app".into()),
        command: Default::default(),
        uid: None,
        on: None,
    }
}

struct Shell {
    window: AnyWindowHandle,
    view: Entity<TerminalView>,
    fake: FakeExec,
}

/// A shell tab alone in a window 800 by 400, focused and drawn once, its shell running.
fn open(cx: &mut TestAppContext) -> Shell {
    cx.update(|cx| {
        gpui_kit::init(cx);
        registry::init(cx);
    });
    open_window(cx, TerminalSize::default())
}

/// Another shell tab in a window of its own, its session started at `start`.
fn open_window(cx: &mut TestAppContext, start: TerminalSize) -> Shell {
    let (session, mut fake) = FakeExec::open(request().exec_request(start));
    let (window, view) = cx.update(|cx| {
        gpui_kit::open_window(
            WindowOptions {
                window_bounds: Some(WindowBounds::Windowed(Bounds {
                    origin: Point::default(),
                    size: size(px(800.), px(400.)),
                })),
                ..Default::default()
            },
            cx,
            |window, cx| cx.new(|cx| TerminalView::new(session, request(), window, cx)),
        )
        .unwrap()
    });
    cx.update_window(window, |_, window, cx| {
        let focus = view.read(cx).focus.clone();
        window.focus(&focus, cx);
        window.render_frame(cx);
    })
    .unwrap();
    fake.set_state(ExecState::Running {
        command: vec!["bash".into()],
    });
    cx.run_until_parked();
    fake.pump();
    fake.clear_written();
    cx.run_until_parked();
    Shell { window, view, fake }
}

impl Shell {
    fn press(&self, cx: &mut TestAppContext, key: &str) {
        cx.update_window(self.window, |_, window, cx| window.press(key, cx))
            .unwrap();
        cx.run_until_parked();
    }

    fn input(&self, cx: &mut TestAppContext, text: &str) {
        cx.update_window(self.window, |_, window, cx| window.input(text, cx))
            .unwrap();
        cx.run_until_parked();
    }

    /// Prints `bytes` from the shell and lets the tab draw them.
    fn print(&mut self, cx: &mut TestAppContext, bytes: &[u8]) {
        self.fake.print(bytes);
        self.settle(cx);
    }

    /// Lets the tab take in the session's newest snapshot and draw it.
    fn settle(&mut self, cx: &mut TestAppContext) {
        cx.run_until_parked();
        cx.update_window(self.window, |_, window, cx| window.render_frame(cx))
            .unwrap();
        cx.run_until_parked();
    }

    /// What the tab sent since the last call.
    fn sent(&mut self, cx: &mut TestAppContext) -> Vec<u8> {
        cx.run_until_parked();
        self.fake.pump();
        let sent = self.fake.written().to_vec();
        self.fake.clear_written();
        self.settle(cx);
        sent
    }

    fn screen(&self, cx: &mut TestAppContext) -> TerminalSnapshot {
        self.view
            .read_with(cx, |v, _| v.snapshot().terminal.clone())
    }

    fn has_dialog(&self, cx: &mut TestAppContext) -> bool {
        cx.update_window(self.window, |_, window, cx| window.has_active_dialog(cx))
            .unwrap()
    }

    fn show_input_refusal(&self, cx: &mut TestAppContext) {
        self.view.update(cx, |view, cx| {
            view.send(vec![b'x'; INPUT_BUDGET - 64], cx);
            view.send(vec![b'y'; 65], cx);
        });
        assert!(self.is_refusing_input(cx));
    }

    fn is_refusing_input(&self, cx: &mut TestAppContext) -> bool {
        self.view
            .read_with(cx, |view, _| view.note_kind == NoteKind::InputRefusal)
    }

    fn dispatch(
        &self,
        cx: &mut TestAppContext,
        name: &str,
        args: serde_json::Value,
    ) -> Result<(), registry::ActionError> {
        let result = cx
            .update_window(self.window, |_, window, cx| {
                registry::dispatch(name, args, window, cx)
            })
            .unwrap();
        cx.run_until_parked();
        result
    }

    /// The center of screen cell (`row`, `col`), in window coordinates.
    fn cell_center(&self, cx: &mut TestAppContext, row: u16, col: u16) -> Point<gpui_kit::Pixels> {
        let layout = self.view.read_with(cx, |v, _| v.layout()).expect("drawn");
        layout.cell_bounds(row, col, 1).center()
    }
}

// covers UP-41: typed text, Return, Ctrl-C, Tab, Esc and the arrows reach the shell, not the
// app's bindings for those keys (focus traversal, lists, dialogs).
#[gpui_kit::test]
async fn keys_and_text_reach_the_shell(cx: &mut TestAppContext) {
    let mut shell = open(cx);
    shell.input(cx, "ls -la");
    shell.press(cx, "enter");
    assert_eq!(shell.sent(cx), b"ls -la\r");
    shell.input(cx, "é界");
    assert_eq!(shell.sent(cx), "é界".as_bytes());

    for key in [
        "tab",
        "escape",
        "ctrl-c",
        "ctrl-d",
        "ctrl-w",
        "up",
        "backspace",
    ] {
        shell.press(cx, key);
    }
    assert_eq!(shell.sent(cx), b"\t\x1b\x03\x04\x17\x1b[A\x7f");

    // A full-screen program turns application cursor keys on (as vi, less and top do).
    shell.print(cx, b"\x1b[?1h");
    shell.press(cx, "up");
    shell.press(cx, "f1");
    assert_eq!(shell.sent(cx), b"\x1bOA\x1bOP");
    // The tab's own shortcuts stay the app's: Shift-Page Up scrolls instead of reaching the shell.
    shell.print(cx, &b"line\r\n".repeat(80));
    shell.press(cx, "shift-pageup");
    assert_eq!(shell.sent(cx), b"");
    assert!(shell.fake.scrolls().iter().any(|&lines| lines > 0));
}

// covers UP-41: text composed with an input method shows at the cursor until it is committed,
// then goes to the shell.
#[gpui_kit::test]
async fn composed_text_is_sent_once_committed(cx: &mut TestAppContext) {
    let mut shell = open(cx);
    let weak = shell.view.downgrade();
    cx.update_window(shell.window, |_, window, cx| {
        let mut input = TerminalInput {
            view: weak,
            bounds: Bounds::default(),
        };
        assert!(input.accepts_text_input(window, cx));
        input.replace_and_mark_text_in_range(None, "に", None, window, cx);
        assert_eq!(input.marked_text_range(window, cx), Some(0..1));
        assert!(input.bounds_for_range(0..1, window, cx).is_some());
        input.replace_text_in_range(None, "日本", window, cx);
        assert_eq!(input.marked_text_range(window, cx), None);
    })
    .unwrap();
    assert_eq!(shell.sent(cx), "日本".as_bytes());
}

// covers UP-41: the grid fills the tab and follows its size, telling the pod once the size
// settles.
#[gpui_kit::test]
async fn the_grid_resizes_with_the_window(cx: &mut TestAppContext) {
    let mut shell = open(cx);
    let first = shell.fake.resizes().to_vec();
    assert_eq!(first.len(), 1, "the first layout resizes at once");
    let layout = shell.view.read_with(cx, |v, _| v.layout()).unwrap();
    assert_eq!(first[0], layout.size);
    assert!(
        layout.size.cols > 80 && layout.size.rows > 10,
        "{:?}",
        layout.size
    );
    assert_eq!(shell.screen(cx).size, layout.size);

    cx.simulate_window_resize(shell.window, size(px(500.), px(300.)));
    shell.settle(cx);
    shell.fake.pump();
    assert_eq!(
        shell.fake.resizes().len(),
        1,
        "waits for the size to settle"
    );
    cx.executor().advance_clock(RESIZE_DELAY);
    cx.run_until_parked();
    shell.fake.pump();
    let smaller = shell.view.read_with(cx, |v, _| v.layout()).unwrap().size;
    assert_eq!(shell.fake.resizes(), &[first[0], smaller]);
    assert!(smaller.cols < first[0].cols && smaller.rows < first[0].rows);

    // Redrawing at the same size sends nothing more.
    shell.settle(cx);
    cx.executor().advance_clock(RESIZE_DELAY * 2);
    cx.run_until_parked();
    shell.fake.pump();
    assert_eq!(shell.fake.resizes().len(), 2);
}

// covers UP-41: dragging selects, Copy puts the text on the clipboard, Paste sends the
// clipboard (bracketed when the program asked).
#[gpui_kit::test]
async fn copy_and_paste(cx: &mut TestAppContext) {
    let mut shell = open(cx);
    shell.print(cx, b"hello world\r\nsecond line");
    assert!(
        !shell.view.read_with(cx, |v, _| v.has_selection()),
        "nothing selected"
    );
    // Copy with nothing selected does nothing, and never reaches the shell (as ^C on Linux).
    shell.press(cx, TERMINAL_COPY[0]);
    assert_eq!(shell.sent(cx), b"");

    // A drag over "hello".
    let from = shell.cell_center(cx, 0, 0);
    let to = shell.cell_center(cx, 0, 4);
    let from = point(from.x - px(2.), from.y);
    let to = point(to.x + px(2.), to.y);
    cx.update_window(shell.window, |_, window, cx| window.drag(from, to, cx))
        .unwrap();
    shell.fake.pump();
    shell.settle(cx);
    assert!(shell.view.read_with(cx, |v, _| v.has_selection()));
    let selected: String = shell.screen(cx).row(0)[..6]
        .iter()
        .map(|c| if c.selected { 'x' } else { '.' })
        .collect();
    assert_eq!(selected, "xxxxx.");
    shell.press(cx, TERMINAL_COPY[0]);
    shell.fake.pump();
    cx.run_until_parked();
    assert_eq!(
        cx.read_from_clipboard().and_then(|i| i.text()).as_deref(),
        Some("hello")
    );
    assert!(shell.fake.written().is_empty(), "copying sends nothing");

    // The same through the registry, as automation selects.
    shell
        .dispatch(
            cx,
            "terminal::SelectText",
            json!({"start_row": 0, "start_col": 6, "end_row": 1, "end_col": 5}),
        )
        .unwrap();
    shell.press(cx, TERMINAL_COPY[0]);
    shell.fake.pump();
    cx.run_until_parked();
    assert_eq!(
        cx.read_from_clipboard().and_then(|i| i.text()).as_deref(),
        Some("world\nsecond")
    );

    // The program clearing the screen drops the selection: Copy has nothing then.
    shell.print(cx, b"\x1b[H\x1b[2J");
    assert!(!shell.view.read_with(cx, |v, _| v.has_selection()));

    // Text with no line break goes at once: nothing runs until Return.
    cx.write_to_clipboard(ClipboardItem::new_string("echo one".into()));
    shell.press(cx, TERMINAL_PASTE[0]);
    assert_eq!(shell.sent(cx), b"echo one");
    // One line ending in a line break would run at once: it waits for a confirmation that
    // names the pod and shows the line, and Enter cancels it.
    cx.write_to_clipboard(ClipboardItem::new_string("rm -rf /data\n".into()));
    shell.press(cx, TERMINAL_PASTE[0]);
    assert_eq!(shell.sent(cx), b"", "nothing before the confirmation");
    cx.wait_for(shell.window, WAIT, |window, cx| {
        window.has_active_dialog(cx)
    })
    .await;
    let dialog = cx
        .update_window(shell.window, |_, window, cx| {
            crate::ui::confirm::shown(window, cx)
        })
        .unwrap()
        .expect("the paste question");
    assert_eq!(dialog.title, "Paste and run 1 line?");
    assert!(dialog.default_cancel, "Enter cancels");
    assert!(
        dialog.text.ends_with(
            "\n│ rm -rf /data\n\nContext: test\nNamespace: demo\nPod: web-1\nContainer: app"
        ),
        "{}",
        dialog.text
    );
    cx.update_window(shell.window, |_, window, cx| window.press("enter", cx))
        .unwrap();
    cx.run_until_parked();
    assert!(!shell.has_dialog(cx), "Enter closed the question");
    assert_eq!(shell.sent(cx), b"", "Enter sent nothing");
    let view = shell.view.clone();
    cx.wait_for(shell.window, WAIT, move |window, cx| {
        !window.has_active_dialog(cx) && view.read(cx).focus.is_focused(window)
    })
    .await;
    // Several lines would each run as they arrive: they wait for a confirmation.
    cx.write_to_clipboard(ClipboardItem::new_string("echo a\necho b".into()));
    shell.press(cx, TERMINAL_PASTE[0]);
    assert_eq!(shell.sent(cx), b"", "nothing before the confirmation");
    cx.wait_for(shell.window, WAIT, |window, cx| {
        window.has_active_dialog(cx)
    })
    .await;
    shell.dispatch(cx, "ui::Cancel", json!(null)).unwrap();
    assert_eq!(shell.sent(cx), b"", "cancelled");
    let view = shell.view.clone();
    cx.wait_for(shell.window, WAIT, move |window, cx| {
        !window.has_active_dialog(cx) && view.read(cx).focus.is_focused(window)
    })
    .await;
    shell.press(cx, TERMINAL_PASTE[0]);
    assert_eq!(shell.sent(cx), b"");
    cx.wait_for(shell.window, WAIT, |window, cx| {
        window.has_active_dialog(cx)
    })
    .await;
    shell.dispatch(cx, "ui::Confirm", json!(null)).unwrap();
    assert_eq!(shell.sent(cx), b"echo a\recho b");
    // Focus goes back to the shell once the question closes.
    let view = shell.view.clone();
    cx.wait_for(shell.window, WAIT, move |window, cx| {
        !window.has_active_dialog(cx) && view.read(cx).focus.is_focused(window)
    })
    .await;
    // A clipboard too large to paste is refused, saying why.
    cx.write_to_clipboard(ClipboardItem::new_string("x".repeat(MAX_PASTE_BYTES + 1)));
    shell.press(cx, TERMINAL_PASTE[0]);
    assert_eq!(shell.sent(cx), b"");
    let note = shell
        .view
        .read_with(cx, |v, _| v.note.as_ref().map(|n| n.text.clone()));
    assert!(
        note.as_deref()
            .is_some_and(|n| n.starts_with("Not pasted: the clipboard holds")),
        "{note:?}"
    );
    // A program that asked for bracketed paste gets every line at once, marked as a paste.
    shell.print(cx, b"\x1b[?2004h");
    cx.write_to_clipboard(ClipboardItem::new_string("echo a\necho b".into()));
    shell.press(cx, TERMINAL_PASTE[0]);
    assert_eq!(shell.sent(cx), b"\x1b[200~echo a\necho b\x1b[201~");
    assert!(!shell.has_dialog(cx));
    // The program turns bracketed paste off (as bash does while it runs a command) before the
    // tab has drawn that: the shell's live mode decides, so the paste still waits for a yes.
    shell.fake.print(b"\x1b[?2004l");
    shell.press(cx, TERMINAL_PASTE[0]);
    assert_eq!(shell.sent(cx), b"", "not pasted as typed lines");
    cx.wait_for(shell.window, WAIT, |window, cx| {
        window.has_active_dialog(cx)
    })
    .await;
}

// covers UP-41: the wheel scrolls back through the output; typing returns to the bottom. In a
// full-screen program the wheel sends arrow keys instead.
#[gpui_kit::test]
async fn the_wheel_scrolls_the_history(cx: &mut TestAppContext) {
    let mut shell = open(cx);
    let mut output = Vec::new();
    for n in 0..200 {
        output.extend(format!("line {n}\r\n").bytes());
    }
    shell.print(cx, &output);
    let wheel = |cx: &mut TestAppContext, shell: &Shell, lines: f32| {
        cx.update_window(shell.window, |_, window, cx| {
            window.scroll(
                "terminal-grid",
                ScrollDelta::Lines(point(px(0.).into(), lines)),
                cx,
            )
        })
        .unwrap();
        cx.run_until_parked();
    };
    wheel(cx, &shell, 5.);
    shell.fake.pump();
    shell.settle(cx);
    assert_eq!(shell.fake.scrolls(), &[5]);
    assert_eq!(shell.screen(cx).display_offset, 5);
    assert!(shell.view.read_with(cx, |v, _| v.is_scrolled_back()));
    shell
        .dispatch(cx, "terminal::ScrollToBottom", json!(null))
        .unwrap();
    shell.fake.pump();
    shell.settle(cx);
    assert_eq!(shell.screen(cx).display_offset, 0);

    // The alternate screen (less, vi): arrows.
    shell.print(cx, b"\x1b[?1049h\x1b[?1h");
    wheel(cx, &shell, -2.);
    assert_eq!(shell.sent(cx), b"\x1bOB\x1bOB");
}

// covers UP-41: when the command exits, its code is shown, keystrokes stop, and the screen stays
// readable and copyable until the tab closes.
#[gpui_kit::test]
async fn an_exited_shell_shows_its_code_and_keeps_its_screen(cx: &mut TestAppContext) {
    let mut shell = open(cx);
    assert_eq!(
        shell.view.read_with(cx, |v, _| v.tab_status()),
        TabStatus::Live
    );
    // Its tab answers for its container (the dock shows it instead of a new one while it
    // runs; see `dock_model::reopens`).
    let running = shell.view.read_with(cx, |v, _| v.tab_key());
    assert!(matches!(running, TabKey::Shell(ref key) if *key == request()));
    shell.print(cx, b"$ exit 3\r\n");
    shell.fake.set_state(ExecState::Exited { code: Some(3) });
    shell.settle(cx);
    assert_eq!(
        shell.view.read_with(cx, |v, _| v.tab_status()),
        TabStatus::Ended
    );
    cx.update_window(shell.window, |_, window, _| {
        assert!(window.try_find("terminal-ended").is_some());
        assert!(window.try_find("terminal-paste").is_some());
    })
    .unwrap();
    assert_eq!(
        shell.view.read_with(cx, |v, _| v.tab_status_text()),
        "exited, code 3"
    );
    assert_eq!(shell.screen(cx).row_text(0), "$ exit 3");
    shell.input(cx, "ls");
    shell.press(cx, "enter");
    assert_eq!(shell.sent(cx), b"", "the command is gone");

    shell
        .dispatch(
            cx,
            "terminal::SelectText",
            json!({"start_row": 0, "start_col": 2, "end_row": 0, "end_col": 7}),
        )
        .unwrap();
    shell.press(cx, TERMINAL_COPY[0]);
    shell.fake.pump();
    cx.run_until_parked();
    assert_eq!(
        cx.read_from_clipboard().and_then(|i| i.text()).as_deref(),
        Some("exit 3")
    );

    // An ended shell offers to start again, in a new tab beside it.
    cx.update_window(shell.window, |_, window, _| {
        assert!(window.try_find("terminal-restart").is_some());
    })
    .unwrap();

    shell
        .fake
        .set_state(ExecState::Failed(flint_core::ExecFailure::new(
            flint_core::ExecFailureKind::Server,
            "pods \"web-1\" not found",
        )));
    shell.settle(cx);
    assert_eq!(
        shell.view.read_with(cx, |v, _| v.tab_status()),
        TabStatus::Failed
    );
}

// covers UP-41 and #271: failure headlines stay visible and the full details start collapsed.
#[gpui_kit::test]
async fn a_failed_shell_says_why_once_in_plain_words(cx: &mut TestAppContext) {
    let mut shell = open(cx);
    // Its connection and pod are known, so a missing shell can offer the logs.
    let read_on = flint_core::handle::ReadOn {
        server: "https://10.0.0.1:6443".into(),
        definition: 1,
        fingerprint: 1,
    };
    shell.view.update(cx, |view, _| {
        view.set_opened_on(Some(crate::ui::terminal_model::ShellOrigin {
            read_on,
            pod: Some("uid-1".into()),
        }))
    });
    let forbidden = format!(
        "Forbidden: pods \"web-1\" is forbidden: User \"system:serviceaccount:{}:viewer\" \
         cannot create resource \"pods/exec\" in API group \"\" in the namespace \"demo\"",
        "a-rather-long-namespace-name-".repeat(6)
    );
    let cases = [
        (
            ExecFailureKind::Server,
            forbidden.as_str(),
            "You don't have permission to open a shell in this pod.",
        ),
        (
            ExecFailureKind::Connection,
            "the exec connection broke: reset",
            "The connection to the shell broke. Anything you started may still be running in the pod.",
        ),
        (
            ExecFailureKind::Upgrade,
            "failed to switch protocol: 200 OK",
            "The connection to the cluster can't carry a shell (a proxy may be blocking WebSocket upgrades).",
        ),
        (
            ExecFailureKind::MissingShell,
            "exec: \"/bin/sh\": executable file not found",
            "Neither bash nor sh is in this container.",
        ),
        (
            ExecFailureKind::SignIn,
            "exec credential plugin exited with code 1",
            "Flint couldn't sign in to the cluster.",
        ),
        (
            ExecFailureKind::Unreachable,
            "dial tcp 127.0.0.1:6443: connection refused",
            "Flint couldn't reach the cluster.",
        ),
    ];
    let window = shell.window;
    let texts = |cx: &mut TestAppContext| {
        cx.update_window(window, |_, window, _| {
            gpui_kit::base::test_support::texts(window)
                .into_iter()
                .map(|t| t.text().to_owned())
                .collect::<Vec<_>>()
        })
        .unwrap()
    };
    for (kind, said, headline) in cases {
        shell
            .fake
            .set_state(ExecState::Failed(ExecFailure::new(kind, said)));
        shell.settle(cx);
        let collapsed = texts(cx);
        assert_eq!(
            collapsed.iter().filter(|t| t.as_str() == headline).count(),
            1,
            "{collapsed:?}"
        );
        let headline = headline.to_lowercase();
        for word in ["failed", "broke"] {
            assert!(headline.matches(word).count() <= 1, "{headline}");
        }
        assert!(!collapsed.iter().any(|t| t.contains(said)), "{collapsed:?}");
        cx.update_window(window, |_, window, cx| {
            assert!(window.try_find("terminal-ended-detail").is_none());
            assert!(window.try_find("terminal-copy-error").is_some());
            let missing = kind == ExecFailureKind::MissingShell;
            assert_eq!(
                window.try_find("terminal-restart").is_some(),
                kind != ExecFailureKind::Server && !missing
            );
            assert_eq!(window.try_find("terminal-logs").is_some(), missing);
            assert_eq!(
                window.find("terminal-toggle-details").label(),
                Some("Show details")
            );
            shell.view.update(cx, |v, cx| v.toggle_error_details(cx));
        })
        .unwrap();
        shell.settle(cx);
        // The core's own lead-in is dropped where the headline already says it.
        let shown = if kind == ExecFailureKind::Connection {
            "reset"
        } else {
            said
        };
        let details = format!("Details: {shown}");
        assert_eq!(
            texts(cx)
                .iter()
                .filter(|t| t.contains(shown))
                .collect::<Vec<_>>(),
            [&details],
        );
        assert!(
            !texts(cx)
                .iter()
                .any(|t| t.contains("exec connection broke")),
            "the lead-in is not repeated"
        );
        cx.update_window(window, |_, window, cx| {
            assert_eq!(
                window.find("terminal-toggle-details").label(),
                Some("Hide details")
            );
            let detail = window.find("terminal-ended-detail").bounds();
            if kind == ExecFailureKind::Server {
                assert!(
                    f32::from(detail.size.height) > 36.,
                    "the full message wraps: {detail:?}"
                );
            }
            shell.view.update(cx, |v, cx| v.toggle_error_details(cx));
        })
        .unwrap();
        shell.settle(cx);
        assert!(!texts(cx).iter().any(|t| t.contains(said)));
    }
}

// covers #271: a bearer token in what a failed shell said never reaches the headline, the
// details or Copy error, and the rest of the text stays.
#[gpui_kit::test]
async fn a_failed_shell_never_shows_a_bearer_token(cx: &mut TestAppContext) {
    let mut shell = open(cx);
    let said = "Forbidden: pods is forbidden; Authorization: Bearer abcdefghijklmnop0123 was sent";
    shell
        .fake
        .set_state(ExecState::Failed(flint_core::ExecFailure::new(
            flint_core::ExecFailureKind::Server,
            said,
        )));
    shell.settle(cx);
    let window = shell.window;
    let texts = |cx: &mut TestAppContext| {
        cx.update_window(window, |_, window, _| {
            gpui_kit::base::test_support::texts(window)
                .into_iter()
                .map(|t| t.text().to_owned())
                .collect::<Vec<_>>()
        })
        .unwrap()
    };
    assert!(!texts(cx).iter().any(|t| t.contains("abcdefghijklmnop0123")));
    cx.update_window(window, |_, _, cx| {
        shell.view.update(cx, |v, cx| v.toggle_error_details(cx))
    })
    .unwrap();
    shell.settle(cx);
    let shown = texts(cx);
    assert!(
        shown.iter().any(|t| t.contains("pods is forbidden")),
        "{shown:?}"
    );
    assert!(
        !shown.iter().any(|t| t.contains("abcdefghijklmnop0123")),
        "{shown:?}"
    );
    cx.write_to_clipboard(gpui_kit::ClipboardItem::new_string("other".into()));
    // The button's action is the dock's; a lone shell window answers it directly.
    shell.view.update(cx, |v, cx| v.copy_error(cx));
    let copied = cx.read_from_clipboard().and_then(|i| i.text()).unwrap();
    assert!(copied.contains("pods is forbidden"), "{copied}");
    assert!(!copied.contains("abcdefghijklmnop0123"), "{copied}");
    assert!(
        copied.starts_with("Shell in pod web-1, container app, in namespace demo on test, 20"),
        "{copied}"
    );
}

/// Puts `text` on the clipboard and pastes it with the tab's key; what the tab sent by then.
async fn paste(cx: &mut TestAppContext, shell: &mut Shell, text: &str) -> Vec<u8> {
    cx.write_to_clipboard(ClipboardItem::new_string(text.into()));
    shell.press(cx, TERMINAL_PASTE[0]);
    let sent = shell.sent(cx);
    cx.wait_for(shell.window, WAIT, |window, cx| {
        window.has_active_dialog(cx)
    })
    .await;
    sent
}

// covers UP-41: a control character acts as a key even in a program that takes pastes bracketed,
// so the question comes first there too, with the character drawn. Enter sends nothing.
#[gpui_kit::test]
async fn a_paste_with_a_control_character_asks_first(cx: &mut TestAppContext) {
    let mut shell = open(cx);
    shell.print(cx, b"\x1b[?2004h");
    assert_eq!(paste(cx, &mut shell, "make\x03").await, b"");
    let dialog = cx
        .update_window(shell.window, |_, window, cx| {
            crate::ui::confirm::shown(window, cx)
        })
        .unwrap()
        .expect("the paste question");
    assert_eq!(dialog.title, "Paste control characters?");
    assert!(dialog.default_cancel, "Enter cancels");
    assert!(dialog.text.contains("│ make␃\n"), "{}", dialog.text);
    shell.press(cx, "enter");
    assert!(!shell.has_dialog(cx));
    assert_eq!(shell.sent(cx), b"", "Enter sent nothing");

    let view = shell.view.clone();
    cx.wait_for(shell.window, WAIT, move |window, cx| {
        view.read(cx).focus.is_focused(window)
    })
    .await;
    assert_eq!(paste(cx, &mut shell, "make\x03").await, b"");
    shell.dispatch(cx, "ui::Confirm", json!(null)).unwrap();
    assert_eq!(shell.sent(cx), b"\x1b[200~make\x03\x1b[201~");
    // Committed text takes the same path.
    let view = shell.view.clone();
    cx.wait_for(shell.window, WAIT, move |window, cx| {
        view.read(cx).focus.is_focused(window)
    })
    .await;
    commit(cx, &shell, "make\x03");
    assert_eq!(shell.sent(cx), b"", "nothing before the answer");
    cx.wait_for(shell.window, WAIT, |window, cx| {
        window.has_active_dialog(cx)
    })
    .await;
}

// covers UP-41: the question opens by itself once the shell answered, so a key pressed before it
// could be read does not send the paste, even on its button; a later press does.
#[gpui_kit::test]
async fn an_early_key_does_not_send_a_paste(cx: &mut TestAppContext) {
    let mut shell = open(cx);
    assert_eq!(paste(cx, &mut shell, "make\x03\n").await, b"");
    shell.settle(cx);
    let on_ok = |cx: &mut TestAppContext| {
        cx.update_window(shell.window, |_, window, _| {
            window.find("ok").focused() == Some(true)
        })
        .unwrap()
    };
    for _ in 0..4 {
        if on_ok(cx) {
            break;
        }
        shell.press(cx, "tab");
        cx.update_window(shell.window, |_, window, cx| window.render_frame(cx))
            .unwrap();
    }
    assert!(on_ok(cx), "Tab reaches the button");
    shell.press(cx, "space");
    assert!(shell.has_dialog(cx), "too early");
    assert_eq!(shell.sent(cx), b"");
    crate::ui::confirm_keys::settle(cx, shell.window);
    shell.press(cx, "space");
    assert_eq!(shell.sent(cx), b"make\x03\r");
    assert!(!shell.has_dialog(cx));
}

// covers UP-41: the question draws the text as it arrives: a shell that takes pastes as one text
// gets it without its escape characters, and the question says that they are left out.
#[gpui_kit::test]
async fn a_paste_question_shows_what_arrives(cx: &mut TestAppContext) {
    let mut shell = open(cx);
    shell.print(cx, b"\x1b[?2004h");
    assert_eq!(paste(cx, &mut shell, "a\x1b[Ab").await, b"");
    let text = cx
        .update_window(shell.window, |_, window, cx| {
            crate::ui::confirm::shown(window, cx)
        })
        .unwrap()
        .expect("the paste question")
        .text;
    assert!(text.contains("│ a[Ab\n"), "{text}");
    assert!(text.contains("escape characters are left out"), "{text}");
    shell.dispatch(cx, "ui::Confirm", json!(null)).unwrap();
    assert_eq!(shell.sent(cx), b"\x1b[200~a[Ab\x1b[201~");
}

// covers UP-41: the question describes how the shell takes pastes; once that changes, confirming
// sends nothing and says so, whichever way it changed.
#[gpui_kit::test]
async fn a_paste_question_holds_only_in_its_mode(cx: &mut TestAppContext) {
    let (on, off) = (b"\x1b[?2004h", b"\x1b[?2004l");
    for (asked_in, then, ok) in [(on, off, "Paste"), (off, on, "Paste and Run")] {
        let mut shell = open(cx);
        shell.print(cx, asked_in);
        assert_eq!(paste(cx, &mut shell, "a\x1b[A\nb\x03\n").await, b"");
        let dialog = cx
            .update_window(shell.window, |_, window, cx| {
                crate::ui::confirm::shown(window, cx)
            })
            .unwrap()
            .expect("the paste question");
        assert_eq!(dialog.ok, ok, "{}", dialog.text);
        assert_eq!(dialog.text.contains("runs as soon"), asked_in == off);
        assert_eq!(
            dialog.text.contains('␛'),
            asked_in == off,
            "{}",
            dialog.text
        );
        // The answer may come before the tab has drawn the change.
        shell.fake.print(then);
        shell.dispatch(cx, "ui::Confirm", json!(null)).unwrap();
        assert_eq!(shell.sent(cx), b"");
        let kind = shell.view.read_with(cx, |v, _| v.note_kind);
        assert!(kind == NoteKind::PasteDiscarded, "it says so");
    }
}

// covers UP-41: a paste asked about for its control characters goes to no shell started since.
#[gpui_kit::test]
async fn a_control_character_paste_never_reaches_another_shell(cx: &mut TestAppContext) {
    let mut shell = open(cx);
    assert_eq!(paste(cx, &mut shell, "make\x03").await, b"");
    shell.fake.fallback();
    shell.fake.set_state(ExecState::Running {
        command: vec!["/bin/sh".into()],
    });
    shell.settle(cx);
    shell.dispatch(cx, "ui::Confirm", json!(null)).unwrap();
    assert_eq!(shell.sent(cx), b"");
    let kind = shell.view.read_with(cx, |v, _| v.note_kind);
    assert!(kind == NoteKind::PasteDiscarded, "it says so");
}

// covers UP-41: a long paste scrolls in its question, wrapping its long lines, while the pod,
// namespace and context stay on show above it and the buttons below.
#[gpui_kit::test]
async fn a_long_paste_scrolls_under_its_target(cx: &mut TestAppContext) {
    let mut shell = open(cx);
    let mut text: String = (1..=40).map(|n| format!("echo {n}\n")).collect();
    text.push_str(&"wide ".repeat(200));
    text.push('\n');
    assert_eq!(paste(cx, &mut shell, &text).await, b"");
    shell.settle(cx);
    shell.settle(cx);
    cx.update_window(shell.window, |_, window, _| {
        let view = window.find("confirm-text").bounds();
        let body = window.find("confirm-text-body").bounds();
        assert!(
            body.size.height > view.size.height * 2.,
            "{body:?} {view:?}"
        );
        assert!(
            body.size.width <= view.size.width,
            "it wraps: {body:?} {view:?}"
        );
        for (ix, line) in [
            "Context: test",
            "Namespace: demo",
            "Pod: web-1",
            "Container: app",
        ]
        .into_iter()
        .enumerate()
        {
            let shown = window.find(("confirm-target-text", ix));
            assert_eq!(shown.label(), Some(line));
            assert!(shown.bounds().bottom() <= view.top(), "above the text");
        }
        let ok = window.find("ok").bounds();
        assert!(
            ok.top() >= view.bottom() && ok.bottom() <= px(400.),
            "{ok:?}"
        );
        assert_eq!(window.find("ok").label(), Some("Paste and Run"));
    })
    .unwrap();
}

// covers UP-41: Page Up and Page Down scroll what an ended shell printed; a live one gets them.
#[gpui_kit::test]
async fn page_keys_scroll_an_ended_shell(cx: &mut TestAppContext) {
    let mut shell = open(cx);
    shell.print(cx, &b"line\r\n".repeat(200));
    for key in ["pageup", "tab", "shift-tab"] {
        shell.press(cx, key);
    }
    assert_eq!(
        shell.sent(cx),
        b"\x1b[5~\t\x1b[Z",
        "the program's while it runs"
    );
    assert!(shell.fake.scrolls().is_empty());

    shell.fake.set_state(ExecState::Exited { code: Some(0) });
    shell.settle(cx);
    shell.press(cx, "pageup");
    shell.press(cx, "pageup");
    shell.fake.pump();
    shell.settle(cx);
    let up = shell.screen(cx).display_offset;
    assert!(up > 0);
    shell.press(cx, "pagedown");
    shell.fake.pump();
    shell.settle(cx);
    assert!(shell.screen(cx).display_offset < up);
}

// covers UP-41: the bell flashes the screen for a moment.
#[gpui_kit::test]
async fn the_bell_flashes(cx: &mut TestAppContext) {
    let mut shell = open(cx);
    shell.print(cx, b"\x07");
    assert!(shell.view.read_with(cx, |v, _| v.bell));
    cx.executor()
        .advance_clock(std::time::Duration::from_millis(200));
    cx.run_until_parked();
    assert!(!shell.view.read_with(cx, |v, _| v.bell));
}

// covers UP-41: a click alone selects nothing; a double click selects a word, a triple click
// the line.
#[gpui_kit::test]
async fn clicks_select_words_and_lines(cx: &mut TestAppContext) {
    let mut shell = open(cx);
    shell.print(cx, b"one two three");
    let layout = shell.view.read_with(cx, |v, _| v.layout()).unwrap();
    // Offsets inside the grid element: the cells start after its padding.
    let at = |col: u16| {
        point(
            px(PADDING + (f32::from(col) + 0.5) * layout.cell.width),
            px(PADDING + layout.cell.height / 2.),
        )
    };
    let click = |cx: &mut TestAppContext, shell: &mut Shell, col: u16, count: usize| {
        cx.update_window(shell.window, |_, window, cx| {
            window.click_with_options(
                "terminal-grid",
                ClickOptions::new().with_offset(at(col)).with_count(count),
                cx,
            )
        })
        .unwrap();
        shell.fake.pump();
        shell.settle(cx);
    };
    let copied = |cx: &mut TestAppContext, shell: &mut Shell| {
        shell.press(cx, TERMINAL_COPY[0]);
        shell.fake.pump();
        cx.run_until_parked();
        cx.read_from_clipboard().and_then(|i| i.text())
    };
    click(cx, &mut shell, 1, 1);
    assert!(!shell.view.read_with(cx, |v, _| v.has_selection()));
    click(cx, &mut shell, 5, 2);
    assert_eq!(copied(cx, &mut shell).as_deref(), Some("two"));
    click(cx, &mut shell, 5, 3);
    assert_eq!(copied(cx, &mut shell).as_deref(), Some("one two three\n"));
    // A single click clears the selection again.
    click(cx, &mut shell, 1, 1);
    assert!(!shell.view.read_with(cx, |v, _| v.has_selection()));

    // SelectText takes cells on the screen, in order.
    let check = |cx: &mut TestAppContext, start: (u16, u16), end: (u16, u16)| {
        shell.view.read_with(cx, |v, _| {
            v.check_cells(&SelectText {
                start_row: start.0,
                start_col: start.1,
                end_row: end.0,
                end_col: end.1,
            })
        })
    };
    assert!(check(cx, (0, 0), (0, 3)).is_ok());
    assert!(check(cx, (0, 0), (500, 0)).is_err());
    assert!(check(cx, (1, 0), (0, 3)).is_err());
}

// covers UP-41: a first layout that matches the size the session started with sends nothing,
// and the next change still waits for the size to settle.
#[gpui_kit::test]
async fn a_first_layout_at_the_starting_size_is_remembered(cx: &mut TestAppContext) {
    let first = open(cx);
    let fits = first.view.read_with(cx, |v, _| v.layout()).unwrap().size;
    let mut shell = open_window(cx, fits);
    assert!(shell.fake.resizes().is_empty(), "already the right size");
    cx.simulate_window_resize(shell.window, size(px(500.), px(300.)));
    shell.settle(cx);
    shell.fake.pump();
    assert!(
        shell.fake.resizes().is_empty(),
        "waits for the size to settle"
    );
    cx.executor().advance_clock(RESIZE_DELAY);
    cx.run_until_parked();
    shell.fake.pump();
    assert_eq!(shell.fake.resizes().len(), 1);
}

// covers UP-41: a selection scrolled out of view can still be copied.
#[gpui_kit::test]
async fn a_selection_scrolled_out_of_view_is_still_copyable(cx: &mut TestAppContext) {
    let mut shell = open(cx);
    let mut output = Vec::new();
    for n in 0..100 {
        output.extend(format!("line {n}\r\n").bytes());
    }
    shell.print(cx, &output);
    shell
        .dispatch(
            cx,
            "terminal::SelectText",
            json!({"start_row": 0, "start_col": 0, "end_row": 0, "end_col": 6}),
        )
        .unwrap();
    shell.fake.pump();
    shell.settle(cx);
    let selected = shell.screen(cx).row_text(0);
    shell
        .dispatch(cx, "terminal::ScrollToTop", json!(null))
        .unwrap();
    shell.fake.pump();
    shell.settle(cx);
    assert!(!shell.screen(cx).cells.iter().any(|c| c.selected));
    assert!(shell.view.read_with(cx, |v, _| v.has_selection()));
    shell.press(cx, TERMINAL_COPY[0]);
    shell.fake.pump();
    cx.run_until_parked();
    assert_eq!(
        cx.read_from_clipboard().and_then(|i| i.text()),
        Some(selected)
    );
}

// covers UP-41: a drag that leaves the grid keeps selecting, up to where the button is released.
#[gpui_kit::test]
async fn a_drag_past_the_grid_selects_to_its_edge(cx: &mut TestAppContext) {
    let mut shell = open(cx);
    shell.print(cx, b"aaaa\r\nbbbb\r\ncccc");
    let layout = shell.view.read_with(cx, |v, _| v.layout()).unwrap();
    let start = layout.cell_bounds(2, 3, 1).origin + point(px(1.), px(2.));
    // Over the toolbar, above the grid, in line with column 1.
    let end = point(
        layout.cell_bounds(0, 1, 1).origin.x + px(1.),
        layout.origin.y - px(20.),
    );
    let modifiers = Modifiers::default();
    cx.update_window(shell.window, |_, window, cx| {
        window.dispatch_event(
            PlatformInput::MouseDown(MouseDownEvent {
                button: MouseButton::Left,
                position: start,
                modifiers,
                click_count: 1,
                first_mouse: false,
            }),
            cx,
        );
        window.dispatch_event(
            PlatformInput::MouseMove(MouseMoveEvent {
                position: end,
                pressed_button: Some(MouseButton::Left),
                modifiers,
            }),
            cx,
        );
        window.dispatch_event(
            PlatformInput::MouseUp(MouseUpEvent {
                button: MouseButton::Left,
                position: end,
                modifiers,
                click_count: 1,
            }),
            cx,
        );
    })
    .unwrap();
    shell.fake.pump();
    shell.settle(cx);
    shell.press(cx, TERMINAL_COPY[0]);
    shell.fake.pump();
    cx.run_until_parked();
    assert_eq!(
        cx.read_from_clipboard().and_then(|i| i.text()).as_deref(),
        Some("aaa\nbbbb\nccc")
    );
}

/// Moves focus off the tab with no frame drawn, so the tab's input handler is still registered.
fn focus_elsewhere(shell: &Shell, cx: &mut TestAppContext) -> gpui_kit::FocusHandle {
    let other = cx.update(|cx| cx.focus_handle());
    cx.update_window(shell.window, |_, window, cx| window.focus(&other, cx))
        .unwrap();
    other
}

// Committed text that arrives after focus left the tab is not the tab's.
#[gpui_kit::test]
async fn text_committed_after_focus_left_is_not_sent(cx: &mut TestAppContext) {
    let mut shell = open(cx);
    let _other = focus_elsewhere(&shell, cx);
    let weak = shell.view.downgrade();
    cx.update_window(shell.window, |_, window, cx| {
        let mut input = TerminalInput {
            view: weak,
            bounds: Bounds::default(),
        };
        input.replace_and_mark_text_in_range(None, "に", None, window, cx);
        assert_eq!(input.marked_text_range(window, cx), None);
        input.replace_text_in_range(None, "日本", window, cx);
    })
    .unwrap();
    assert_eq!(shell.sent(cx), b"");
}

// A multi-line paste whose mode check answers after focus left asks nothing and sends nothing.
#[gpui_kit::test]
async fn a_late_paste_question_is_dropped_once_focus_left(cx: &mut TestAppContext) {
    let mut shell = open(cx);
    cx.write_to_clipboard(ClipboardItem::new_string("echo a\necho b".into()));
    let other = cx.update(|cx| cx.focus_handle());
    cx.update_window(shell.window, |_, window, cx| {
        window.press(TERMINAL_PASTE[0], cx);
        window.focus(&other, cx);
    })
    .unwrap();
    cx.run_until_parked();
    shell.fake.pump();
    let view = shell.view.clone();
    cx.wait_for(shell.window, WAIT, move |_, cx| {
        view.read(cx).note_kind == NoteKind::PasteDiscarded
    })
    .await;
    assert!(!shell.has_dialog(cx));
    assert_eq!(shell.sent(cx), b"");
}

/// Commits `text` through the platform text input, as an input method or dictation does (the
/// test window's `input` turns line breaks into Return key presses instead).
fn commit(cx: &mut TestAppContext, shell: &Shell, text: &str) {
    let weak = shell.view.downgrade();
    cx.update_window(shell.window, |_, window, cx| {
        let mut input = TerminalInput {
            view: weak,
            bounds: Bounds::default(),
        };
        input.replace_text_in_range(None, text, window, cx);
    })
    .unwrap();
    cx.run_until_parked();
}

// covers UP-41: text the input method commits with a line break in it (dictation, a text
// replacement) would run like a pasted line, so it asks first the same way: the same preview,
// Enter cancels, and only Paste sends it. Text without one is typed at once.
#[gpui_kit::test]
async fn committed_text_with_a_line_break_asks_like_a_paste(cx: &mut TestAppContext) {
    let mut shell = open(cx);
    shell.input(cx, "ls");
    assert_eq!(shell.sent(cx), b"ls");

    commit(cx, &shell, "rm -rf /data\n");
    assert_eq!(shell.sent(cx), b"", "nothing before the answer");
    cx.wait_for(shell.window, WAIT, |window, cx| {
        window.has_active_dialog(cx)
    })
    .await;
    let dialog = cx
        .update_window(shell.window, |_, window, cx| {
            crate::ui::confirm::shown(window, cx)
        })
        .unwrap()
        .expect("the paste question");
    assert_eq!(dialog.title, "Paste and run 1 line?");
    assert!(dialog.default_cancel, "Enter cancels");
    assert!(
        dialog.text.ends_with(
            "\n│ rm -rf /data\n\nContext: test\nNamespace: demo\nPod: web-1\nContainer: app"
        ),
        "{}",
        dialog.text
    );
    cx.update_window(shell.window, |_, window, cx| window.press("enter", cx))
        .unwrap();
    cx.run_until_parked();
    assert!(!shell.has_dialog(cx), "Enter closed the question");
    assert_eq!(shell.sent(cx), b"", "Enter sent nothing");

    let view = shell.view.clone();
    cx.wait_for(shell.window, WAIT, move |window, cx| {
        view.read(cx).focus.is_focused(window)
    })
    .await;
    commit(cx, &shell, "rm -rf /data\n");
    // The session answers the bracketed-paste check once pumped.
    assert_eq!(shell.sent(cx), b"");
    cx.wait_for(shell.window, WAIT, |window, cx| {
        window.has_active_dialog(cx)
    })
    .await;
    shell.dispatch(cx, "ui::Confirm", json!(null)).unwrap();
    assert_eq!(shell.sent(cx), b"rm -rf /data\r");
}

// covers UP-41, UP-42: the paste question leads with the mark of the shell's cluster, as the dock
// last said it.
#[gpui_kit::test]
async fn the_paste_question_shows_the_clusters_mark(cx: &mut TestAppContext) {
    use crate::ui::cluster_chip::{ClusterChip, TabMark};
    use crate::ui::cluster_tag::ClusterMark;
    let mut shell = open(cx);
    shell.view.update(cx, |view, cx| {
        let mark = ClusterMark {
            tag: Some(flint_core::settings::ClusterTag::Red),
            ..ClusterMark::unknown("test")
        };
        let mark = TabMark {
            mark: Some(mark),
            elsewhere: None,
        };
        view.set_cluster(
            ClusterChip {
                mark,
                ..view.chip().clone()
            },
            cx,
        );
    });
    commit(cx, &shell, "rm -rf /data\n");
    // The session answers the bracketed-paste check once pumped.
    assert_eq!(shell.sent(cx), b"");
    cx.wait_for(shell.window, WAIT, |window, cx| {
        window.render_frame(cx);
        window
            .try_find(("confirm-cluster-mark", 0usize))
            .is_some_and(|mark| {
                mark.label()
                    .is_some_and(|label| label.starts_with("test: colour tag Red, "))
            })
    })
    .await;
}

// Paste goes to the tab only while it has focus; its own button gives it focus first.
#[gpui_kit::test]
async fn paste_needs_the_tab_focused(cx: &mut TestAppContext) {
    let mut shell = open(cx);
    cx.write_to_clipboard(gpui_kit::ClipboardItem::new_string("pasted".to_owned()));
    let focus = shell.view.read_with(cx, |v, _| v.focus.clone());
    let _other = focus_elsewhere(&shell, cx);
    cx.update_window(shell.window, |_, window, cx| {
        registry::dispatch_in(&focus, &registry::PasteText, window, cx).unwrap()
    })
    .unwrap();
    assert_eq!(shell.sent(cx), b"");
    assert!(shell.view.read_with(cx, |v, _| v.note.is_some()));

    cx.update_window(shell.window, |_, window, cx| {
        window.render_frame(cx);
        window.click("terminal-paste", cx);
    })
    .unwrap();
    assert_eq!(shell.sent(cx), b"pasted");
}

// covers UP-41: the automation state reports the shell's status, size, cursor and the visible
// screen as text, whether keys reach it, and its exit code once it ends.
#[gpui_kit::test]
async fn the_state_reports_the_screen_and_the_exit(cx: &mut TestAppContext) {
    use crate::ui::view_state::Focus;

    let mut shell = open(cx);
    shell.print(cx, b"$ echo hi\r\nhi\r\n$ ");
    let state = |cx: &mut TestAppContext, shell: &Shell| {
        shell.view.read_with(cx, |v, _| {
            let (status, text) = v.status_state();
            json!({"status": status, "status_text": text, "shell": v.view_state()})
        })
    };
    let s = state(cx, &shell);
    let size = shell.screen(cx).size;
    assert_eq!(s["status"], json!({"state": "running", "command": "bash"}));
    assert_eq!(s["status_text"], "Running bash");
    assert_eq!(
        (&s["shell"]["cols"], &s["shell"]["rows"]),
        (&json!(size.cols), &json!(size.rows))
    );
    assert_eq!(s["shell"]["screen"], json!(["$ echo hi", "hi", "$"]));
    assert_eq!(s["shell"]["cursor"], json!({"row": 2, "col": 2}));
    assert_eq!(s["shell"]["live"], true);
    assert_eq!(s["shell"]["exit_code"], json!(null));
    assert_eq!(s["shell"]["scrolled_back"], false);
    let focus = cx
        .update_window(shell.window, |_, window, cx| {
            shell.view.read(cx).focus_in(window, cx)
        })
        .unwrap();
    assert_eq!(focus, Some(Focus::Shell));

    shell.fake.set_state(ExecState::Exited { code: Some(3) });
    shell.settle(cx);
    let s = state(cx, &shell);
    assert_eq!(s["status"], json!({"state": "exited", "code": 3}));
    assert_eq!(s["status_text"], "Exited (code 3)");
    assert_eq!(s["shell"]["exit_code"], 3);
    assert_eq!(s["shell"]["live"], false);
    // The screen stays.
    assert_eq!(s["shell"]["screen"], json!(["$ echo hi", "hi", "$"]));

    // A shell the tab ended itself says why.
    let mut other = open_window(cx, TerminalSize::default());
    other.view.update(cx, |v, cx| {
        v.end(ShellEnd::ContextMoved, "Repointed.".into(), cx)
    });
    other.settle(cx);
    let s = state(cx, &other);
    assert_eq!(
        s["status"],
        json!({"state": "ended", "reason": "Repointed.", "pod_deleted": false})
    );
    // As the toolbar says it.
    assert_eq!(s["status_text"], "Ended: the context changed");
}

// covers UP-41 (#256): while the shell is not reading its input, a paste or a key the session
// has no room for is not sent, and the tab says so; once the shell reads again, both go.
#[gpui_kit::test]
async fn input_the_shell_is_not_reading_is_refused_saying_so(cx: &mut TestAppContext) {
    let mut shell = open(cx);
    let note = |shell: &Shell, cx: &mut TestAppContext| {
        shell
            .view
            .read_with(cx, |v, _| v.note.as_ref().map(|n| n.text.clone()))
    };
    // The fake takes nothing in until pumped: as a shell that stopped reading.
    cx.write_to_clipboard(ClipboardItem::new_string("x".repeat(MAX_PASTE_BYTES)));
    for _ in 0..3 {
        shell.press(cx, TERMINAL_PASTE[0]);
        assert_eq!(note(&shell, cx), None);
    }
    shell.press(cx, TERMINAL_PASTE[0]);
    let refused = note(&shell, cx).expect("a note");
    assert!(
        refused.starts_with("Not pasted: the shell is not reading its input"),
        "{refused}"
    );
    // A key that does not fit either.
    let room =
        flint_core::exec::INPUT_BUDGET - shell.view.read_with(cx, |v, _| v.session.queued_input());
    shell.view.update(cx, |v, cx| v.send(vec![b'y'; room], cx));
    shell.input(cx, "z");
    let refused = note(&shell, cx).expect("a note");
    assert!(refused.starts_with("Keys not sent:"), "{refused}");
    let sent = shell.sent(cx);
    assert_eq!(
        sent.len(),
        3 * MAX_PASTE_BYTES + room,
        "nothing refused was sent"
    );
    assert!(!sent.ends_with(b"z"));
    // The shell read it all: typing goes again, and the note, no longer true, is gone.
    shell.input(cx, "z");
    assert_eq!(shell.sent(cx), b"z");
    assert_eq!(note(&shell, cx), None);
}

#[gpui_kit::test]
async fn cancelling_an_unbracketed_paste_keeps_the_input_warning(cx: &mut TestAppContext) {
    let mut shell = open(cx);
    shell.show_input_refusal(cx);
    cx.write_to_clipboard(ClipboardItem::new_string("a\nb".into()));
    shell.press(cx, TERMINAL_PASTE[0]);
    assert!(shell.is_refusing_input(cx));

    assert_eq!(shell.sent(cx), vec![b'x'; INPUT_BUDGET - 64]);
    cx.wait_for(shell.window, WAIT, |window, cx| {
        window.has_active_dialog(cx)
    })
    .await;
    shell.dispatch(cx, "ui::Cancel", json!(null)).unwrap();
    assert!(shell.sent(cx).is_empty());
    assert!(shell.is_refusing_input(cx));
}

#[gpui_kit::test]
async fn a_bracketed_paste_clears_the_input_warning_and_notifies_without_output(
    cx: &mut TestAppContext,
) {
    let mut shell = open(cx);
    shell.print(cx, b"\x1b[?2004h");
    shell.show_input_refusal(cx);
    shell.settle(cx);
    // Unlike a live shell receiving input with no echo, FakeExec publishes on every pump.
    shell
        .view
        .update(cx, |view, _| view._pump = Task::ready(()));
    let notified = Rc::new(Cell::new(false));
    let _observer = cx.update(|cx| {
        let notified = notified.clone();
        cx.observe(&shell.view, move |_, _| notified.set(true))
    });
    cx.write_to_clipboard(ClipboardItem::new_string("a\nb".into()));
    shell.press(cx, TERMINAL_PASTE[0]);
    assert!(shell.is_refusing_input(cx));
    notified.set(false);

    shell.fake.pump();
    cx.run_until_parked();

    assert!(shell.fake.written().ends_with(b"\x1b[200~a\nb\x1b[201~"));
    assert!(shell.view.read_with(cx, |view, _| view.note.is_none()));
    assert!(
        notified.get(),
        "the view must redraw when the warning clears"
    );
}

#[gpui_kit::test]
async fn a_bracketed_paste_does_not_clear_a_newer_input_warning(cx: &mut TestAppContext) {
    let mut shell = open(cx);
    shell.print(cx, b"\x1b[?2004h");
    cx.write_to_clipboard(ClipboardItem::new_string("a\nb".into()));
    shell.press(cx, TERMINAL_PASTE[0]);
    // The paste has been accepted, but its result has yet to reach the view.
    shell.fake.pump();
    assert_eq!(shell.fake.written(), b"\x1b[200~a\nb\x1b[201~");
    shell.show_input_refusal(cx);

    cx.run_until_parked();

    assert!(shell.is_refusing_input(cx));
}

#[gpui_kit::test]
async fn confirming_a_paste_after_fallback_warns_and_sends_nothing(cx: &mut TestAppContext) {
    let mut shell = open(cx);
    cx.write_to_clipboard(ClipboardItem::new_string("a\nb".into()));
    shell.press(cx, TERMINAL_PASTE[0]);
    assert!(shell.sent(cx).is_empty());
    cx.wait_for(shell.window, WAIT, |window, cx| {
        window.has_active_dialog(cx)
    })
    .await;

    shell.fake.fallback();
    shell.fake.set_state(ExecState::Running {
        command: vec!["/bin/sh".into()],
    });
    shell.settle(cx);
    shell.dispatch(cx, "ui::Confirm", json!(null)).unwrap();

    assert!(shell.sent(cx).is_empty());
    let note = shell.view.read_with(cx, |view, _| {
        view.note.as_ref().map(|note| note.text.clone())
    });
    assert_eq!(
        note.as_deref(),
        Some("The shell changed and your paste was not sent. Paste it again.")
    );
}

#[gpui_kit::test]
async fn a_discarded_multiline_paste_does_not_ask_for_confirmation(cx: &mut TestAppContext) {
    let mut shell = open(cx);
    // A paste result can reach the view before the next snapshot does.
    shell
        .view
        .update(cx, |view, _| view._pump = Task::ready(()));
    cx.write_to_clipboard(ClipboardItem::new_string("a\nb".into()));
    shell.press(cx, TERMINAL_PASTE[0]);
    shell.view.update(cx, |view, _| view.session.close());
    assert!(shell.sent(cx).is_empty());
    assert!(shell.view.read_with(cx, |view, _| view.is_live()));
    assert!(!shell.has_dialog(cx));
}

#[gpui_kit::test]
async fn the_input_warning_clears_when_the_shell_finishes(cx: &mut TestAppContext) {
    let mut shell = open(cx);
    for state in [
        ExecState::Exited { code: Some(0) },
        ExecState::Failed(ExecFailure::new(
            ExecFailureKind::Connection,
            "Disconnected",
        )),
    ] {
        shell.fake.set_state(ExecState::Running {
            command: vec!["bash".into()],
        });
        shell.settle(cx);
        shell.show_input_refusal(cx);

        shell.fake.set_state(state);
        shell.settle(cx);
        assert!(shell.view.read_with(cx, |view, _| view.note.is_none()));
        shell.fake.pump();
    }
}

// covers UP-41 (#256): when what was typed while bash was tried was not kept for /bin/sh, the
// tab says so.
#[gpui_kit::test]
async fn input_not_replayed_to_the_next_shell_is_said(cx: &mut TestAppContext) {
    let mut shell = open(cx);
    shell.fake.input_not_replayed();
    shell.settle(cx);
    let note = shell
        .view
        .read_with(cx, |v, _| v.note.as_ref().map(|n| n.text.clone()));
    assert_eq!(
        note.as_deref(),
        Some(crate::ui::terminal_model::INPUT_NOT_REPLAYED)
    );
}

#[gpui_kit::test]
async fn input_lost_to_a_shell_that_already_ended_is_said_in_the_past(cx: &mut TestAppContext) {
    let mut shell = open(cx);
    shell.fake.fallback();
    shell.fake.set_state(ExecState::Exited { code: Some(0) });
    shell.fake.input_not_replayed();
    shell.settle(cx);
    let note = shell
        .view
        .read_with(cx, |v, _| v.note.as_ref().map(|n| n.text.clone()));
    let expected = Some(crate::ui::terminal_model::INPUT_NOT_REPLAYED_ENDED.to_owned());
    assert_eq!(note, expected);
    // Later snapshots of the ended tab keep it.
    shell.fake.print(b"x");
    shell.settle(cx);
    let note = shell
        .view
        .read_with(cx, |v, _| v.note.as_ref().map(|n| n.text.clone()));
    assert_eq!(note, expected);
}

#[gpui_kit::test]
async fn the_input_not_replayed_note_clears_when_the_shell_ends(cx: &mut TestAppContext) {
    for state in [
        Some(ExecState::Exited { code: Some(0) }),
        Some(ExecState::Failed(ExecFailure::new(
            ExecFailureKind::Connection,
            "Disconnected",
        ))),
        None,
    ] {
        let mut shell = open(cx);
        shell.fake.fallback();
        shell.fake.set_state(ExecState::Running {
            command: vec!["/bin/sh".into()],
        });
        shell.fake.input_not_replayed();
        shell.settle(cx);
        assert!(shell.view.read_with(cx, |view, _| view.note.is_some()));

        if let Some(state) = state {
            shell.fake.set_state(state);
            shell.settle(cx);
        } else {
            shell.view.update(cx, |view, cx| {
                view.end(ShellEnd::ContextMoved, "The context changed.".into(), cx);
            });
        }

        assert!(shell.view.read_with(cx, |view, _| view.note.is_none()));
    }
}
