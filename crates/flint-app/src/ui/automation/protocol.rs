//! The automation protocol: one JSON request per line, one JSON response per line.
//!
//! A request is `{"id": …, "cmd": "…", "args": {…}}`. `id` is any JSON value and is echoed
//! back; `args` may be left out for commands without arguments. A response is
//! `{"id": …, "ok": true, "result": …}` or `{"id": …, "ok": false, "error": {"code", "message"}}`.

use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::predicate::Predicate;

/// A parsed request.
#[derive(Debug, Clone, PartialEq)]
pub enum Command {
    /// Make a kubeconfig context the active cluster, as clicking it does.
    SelectCluster {
        cluster: String,
    },
    /// Open a kind's list on the active cluster, as clicking it in the navigation does.
    OpenView {
        kind: String,
    },
    /// Select an object in the open list, as clicking its row does.
    SelectRow {
        namespace: Option<String>,
        name: String,
    },
    /// Dispatch a registered action by name, with its arguments.
    DispatchAction {
        name: String,
        args: Value,
    },
    /// Type text into the focused element, one keystroke per character.
    TypeText {
        text: String,
    },
    /// Press a key or chord, in GPUI syntax: `enter`, `escape`, `secondary-w`, `down`.
    PressKey {
        key: String,
    },
    /// Right-click the drawn element named `id` (a row's `row-<uid>`), as the mouse does: for
    /// opening a context menu.
    Click {
        id: String,
    },
    RightClick {
        id: String,
    },
    /// Where the drawn element `id` is, as `{x, y, width, height}` in window points.
    Bounds {
        id: String,
    },
    /// Press the left button down, after moving the pointer there: at the drawn element `id`
    /// (its center, or `dx`, `dy` from its top-left corner, or from the far edge when negative) or at window point `x`, `y`.
    /// Answers with the window point pressed. A later `MouseUp` ends the click, so a test can
    /// change the screen in between.
    MouseDown(Pointer),
    /// Move the pointer to the point `Pointer` names, holding the left button down when `pressed`
    /// (a drag after `MouseDown`) and not otherwise (a hover). Answers with the window point.
    MouseMove {
        pointer: Pointer,
        pressed: bool,
    },
    /// Release the left button at the point `Pointer` names, then let go of the modifiers.
    MouseUp(Pointer),
    /// Turn the mouse wheel at the point `Pointer` names by `by` points: positive scrolls down,
    /// to what is below, negative up. With shift held it scrolls sideways, positive to the right.
    /// Whatever scrolls under that point takes it.
    Scroll {
        pointer: Pointer,
        by: f32,
    },
    /// Resize the window to `width` by `height` points, to check narrow and short layouts.
    ResizeWindow {
        width: f32,
        height: f32,
    },
    /// The visible view tree.
    State,
    /// Wait until `predicate` holds on `state`, or fail after `timeout_ms`.
    WaitFor {
        predicate: Predicate,
        timeout_ms: u64,
    },
    /// Capture the window as a PNG named `name` in the screenshots directory (a timestamp when
    /// left out). Only a plain file name: see [`super::setup::screenshot_file`].
    Screenshot {
        name: Option<String>,
    },
    /// The registered actions, with whether each is available now: for finding out why a
    /// dispatch says `not_available`.
    Actions,
    /// Quit, unless a dialog is open: answers with the open dialog's title (`null` when none),
    /// read in the same step that quits, so no dialog can close unseen between the two.
    QuitUnlessDialog,
}

/// Where a pointer command acts, and which modifier keys are held for it.
#[derive(Debug, Clone, PartialEq)]
pub struct Pointer {
    pub at: PointerAt,
    pub modifiers: Vec<ModifierKey>,
}

#[derive(Debug, Clone, PartialEq)]
pub enum PointerAt {
    /// The drawn element `id`: its center, or this far from its top-left corner.
    Element {
        id: String,
        offset: Option<(f32, f32)>,
    },
    /// A point in window coordinates.
    Window { x: f32, y: f32 },
}

/// A modifier key a pointer command holds.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ModifierKey {
    Shift,
    Control,
    Alt,
    /// Command on macOS, Control elsewhere.
    Secondary,
}

/// How long `wait_for` waits by default, and at most.
pub const DEFAULT_TIMEOUT_MS: u64 = 5_000;
pub const MAX_TIMEOUT_MS: u64 = 120_000;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Request {
    #[serde(default)]
    id: Value,
    cmd: String,
    #[serde(default)]
    args: Value,
}

/// The window sizes `resize_window` takes, in points.
const MIN_WINDOW: f32 = 100.;
const MAX_WINDOW: f32 = 8000.;

/// The largest wheel turn `scroll` takes, either way, in points: far more than one turn of a
/// real wheel, and small enough that whatever scrolls takes it in a few steps.
const MAX_SCROLL: f64 = 10_000.;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SizeArgs {
    width: f32,
    height: f32,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ClusterArgs {
    cluster: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct KindArgs {
    kind: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RowArgs {
    #[serde(default)]
    namespace: Option<String>,
    name: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ActionArgs {
    name: String,
    #[serde(default)]
    args: Value,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct TextArgs {
    text: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct KeyArgs {
    key: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct PointerArgs {
    id: Option<String>,
    dx: Option<f32>,
    dy: Option<f32>,
    x: Option<f32>,
    y: Option<f32>,
    #[serde(default)]
    modifiers: Vec<String>,
}

/// Reads a `mouse_down`, `mouse_move`, `mouse_up` or `scroll` request.
fn pointer_of(cmd: &str, args: Value) -> Result<Pointer, Error> {
    let a: PointerArgs = args_of(cmd, args)?;
    let invalid = |why: &str| Error::new(ErrorCode::InvalidArgs, format!("{cmd}: {why}"));
    let at = match (a.id, a.x, a.y) {
        (Some(id), None, None) => PointerAt::Element {
            id,
            offset: match (a.dx, a.dy) {
                (None, None) => None,
                (dx, dy) => Some((dx.unwrap_or(0.), dy.unwrap_or(0.))),
            },
        },
        (None, Some(x), Some(y)) if a.dx.is_none() && a.dy.is_none() => PointerAt::Window { x, y },
        _ => {
            return Err(invalid(
                "takes an `id` (with `dx` and `dy` maybe), or `x` and `y`",
            ));
        }
    };
    let modifiers = a
        .modifiers
        .iter()
        .map(|name| match name.as_str() {
            "shift" => Ok(ModifierKey::Shift),
            "control" => Ok(ModifierKey::Control),
            "alt" => Ok(ModifierKey::Alt),
            "secondary" => Ok(ModifierKey::Secondary),
            other => Err(invalid(&format!(
                "unknown modifier {other:?} (shift, control, alt, secondary)"
            ))),
        })
        .collect::<Result<_, _>>()?;
    Ok(Pointer { at, modifiers })
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ElementArgs {
    id: String,
}

/// `wait_for`'s arguments: a pointer, one test (see [`super::predicate::TESTS`]) and maybe a
/// timeout. Checked by hand: serde cannot flatten with `deny_unknown_fields`.
fn wait_args(args: Value) -> Result<(Predicate, u64), Error> {
    let invalid =
        |message: String| Error::new(ErrorCode::InvalidArgs, format!("wait_for: {message}"));
    let Value::Object(mut map) = args else {
        return Err(invalid(
            "takes {\"pointer\", <test>, \"timeout_ms\"?}".to_owned(),
        ));
    };
    let pointer = match map.remove("pointer") {
        Some(Value::String(pointer)) => pointer,
        _ => return Err(invalid("needs a \"pointer\" string".to_owned())),
    };
    let timeout_ms = match map.remove("timeout_ms") {
        None => DEFAULT_TIMEOUT_MS,
        Some(value) => value
            .as_u64()
            .ok_or_else(|| invalid("timeout_ms takes milliseconds".to_owned()))?,
    };
    let mut tests = map.into_iter();
    let (Some((test, value)), None) = (tests.next(), tests.next()) else {
        return Err(invalid(format!(
            "needs exactly one test: {}",
            super::predicate::TESTS.join(", ")
        )));
    };
    let predicate = Predicate::from_args(pointer, &test, value).map_err(invalid)?;
    Ok((predicate, timeout_ms.min(MAX_TIMEOUT_MS)))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ScreenshotArgs {
    #[serde(default)]
    name: Option<String>,
}

/// What went wrong, for the response's `error.code`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ErrorCode {
    /// The line is not a request.
    BadRequest,
    UnknownCommand,
    InvalidArgs,
    /// No such action.
    NotFound,
    /// The action exists but nothing in the window handles it now.
    NotAvailable,
    /// The action is available, but these arguments would do nothing (no such cluster, kind,
    /// row or column).
    Rejected,
    /// `wait_for` gave up.
    Timeout,
    /// The window is gone, or a screenshot could not be taken.
    Failed,
}

/// A failed request.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Error {
    pub code: ErrorCode,
    pub message: String,
    /// More about the failure, as data: `wait_for` puts the last state here.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub data: Option<Box<Value>>,
}

impl Error {
    pub fn new(code: ErrorCode, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
            data: None,
        }
    }

    pub fn with_data(mut self, data: Value) -> Self {
        self.data = Some(Box::new(data));
        self
    }
}

/// The request's id, if the line is JSON with one (for answering a request not run).
pub fn request_id(line: &str) -> Value {
    serde_json::from_str::<Value>(line)
        .ok()
        .and_then(|v| v.get("id").cloned())
        .unwrap_or(Value::Null)
}

/// Parses one request line into its id and command. On failure the id is still returned when
/// it could be read, so the error response can carry it.
pub fn parse(line: &str) -> Result<(Value, Command), (Value, Error)> {
    let request: Request = serde_json::from_str(line).map_err(|e| {
        (
            request_id(line),
            Error::new(ErrorCode::BadRequest, e.to_string()),
        )
    })?;
    let id = request.id;
    match command(&request.cmd, request.args) {
        Ok(command) => Ok((id, command)),
        Err(error) => Err((id, error)),
    }
}

fn command(cmd: &str, args: Value) -> Result<Command, Error> {
    Ok(match cmd {
        "select_cluster" => {
            let a: ClusterArgs = args_of(cmd, args)?;
            Command::SelectCluster { cluster: a.cluster }
        }
        "open_view" => {
            let a: KindArgs = args_of(cmd, args)?;
            Command::OpenView { kind: a.kind }
        }
        "select_row" => {
            let a: RowArgs = args_of(cmd, args)?;
            Command::SelectRow {
                namespace: a.namespace,
                name: a.name,
            }
        }
        "dispatch_action" => {
            let a: ActionArgs = args_of(cmd, args)?;
            Command::DispatchAction {
                name: a.name,
                args: a.args,
            }
        }
        "type_text" => {
            let a: TextArgs = args_of(cmd, args)?;
            Command::TypeText { text: a.text }
        }
        "press_key" => {
            let a: KeyArgs = args_of(cmd, args)?;
            Command::PressKey { key: a.key }
        }
        "click" => {
            let a: ElementArgs = args_of(cmd, args)?;
            Command::Click { id: a.id }
        }
        "right_click" => {
            let a: ElementArgs = args_of(cmd, args)?;
            Command::RightClick { id: a.id }
        }
        "bounds" => {
            let a: ElementArgs = args_of(cmd, args)?;
            Command::Bounds { id: a.id }
        }
        "mouse_down" => Command::MouseDown(pointer_of(cmd, args)?),
        "mouse_up" => Command::MouseUp(pointer_of(cmd, args)?),
        "mouse_move" => {
            let mut args = args;
            let pressed = match args.as_object_mut().and_then(|map| map.remove("pressed")) {
                None => false,
                Some(Value::Bool(pressed)) => pressed,
                Some(_) => {
                    return Err(Error::new(
                        ErrorCode::InvalidArgs,
                        "mouse_move: `pressed` is true or false",
                    ));
                }
            };
            Command::MouseMove {
                pointer: pointer_of(cmd, args)?,
                pressed,
            }
        }
        "scroll" => {
            let mut args = args;
            let by = args
                .as_object_mut()
                .and_then(|args| args.remove("by"))
                .and_then(|by| by.as_f64())
                .filter(|by| by.abs() <= MAX_SCROLL)
                .ok_or_else(|| {
                    Error::new(
                        ErrorCode::InvalidArgs,
                        format!("scroll: takes `by`, in points, -{MAX_SCROLL} to {MAX_SCROLL}"),
                    )
                })?;
            Command::Scroll {
                pointer: pointer_of(cmd, args)?,
                by: by as f32,
            }
        }
        "resize_window" => {
            let a: SizeArgs = args_of(cmd, args)?;
            let sizes = MIN_WINDOW..=MAX_WINDOW;
            if !sizes.contains(&a.width) || !sizes.contains(&a.height) {
                return Err(Error::new(
                    ErrorCode::InvalidArgs,
                    format!("resize_window: width and height are {MIN_WINDOW} to {MAX_WINDOW}"),
                ));
            }
            Command::ResizeWindow {
                width: a.width,
                height: a.height,
            }
        }
        "state" => {
            no_args(cmd, &args)?;
            Command::State
        }
        "actions" => {
            no_args(cmd, &args)?;
            Command::Actions
        }
        "quit_unless_dialog" => {
            no_args(cmd, &args)?;
            Command::QuitUnlessDialog
        }
        "wait_for" => {
            let (predicate, timeout_ms) = wait_args(args)?;
            Command::WaitFor {
                predicate,
                timeout_ms,
            }
        }
        "screenshot" => {
            let a: ScreenshotArgs = if args.is_null() {
                ScreenshotArgs { name: None }
            } else {
                args_of(cmd, args)?
            };
            Command::Screenshot { name: a.name }
        }
        other => {
            return Err(Error::new(
                ErrorCode::UnknownCommand,
                format!("unknown command \"{other}\""),
            ));
        }
    })
}

fn args_of<T: DeserializeOwned>(cmd: &str, args: Value) -> Result<T, Error> {
    serde_json::from_value(args)
        .map_err(|e| Error::new(ErrorCode::InvalidArgs, format!("{cmd}: {e}")))
}

fn no_args(cmd: &str, args: &Value) -> Result<(), Error> {
    match args {
        Value::Null => Ok(()),
        Value::Object(map) if map.is_empty() => Ok(()),
        _ => Err(Error::new(
            ErrorCode::InvalidArgs,
            format!("{cmd} takes no arguments"),
        )),
    }
}

/// A response line (without the newline).
pub fn response(id: Value, outcome: Result<Value, Error>) -> String {
    #[derive(Serialize)]
    struct Response {
        id: Value,
        ok: bool,
        #[serde(skip_serializing_if = "Option::is_none")]
        result: Option<Value>,
        #[serde(skip_serializing_if = "Option::is_none")]
        error: Option<Error>,
    }
    let response = match outcome {
        Ok(result) => Response {
            id,
            ok: true,
            result: Some(result),
            error: None,
        },
        Err(error) => Response {
            id,
            ok: false,
            result: None,
            error: Some(error),
        },
    };
    serde_json::to_string(&response).expect("a response serializes")
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn ok(line: &str) -> Command {
        parse(line).unwrap().1
    }

    fn err(line: &str) -> (Value, ErrorCode) {
        let (id, error) = parse(line).unwrap_err();
        (id, error.code)
    }

    #[test]
    fn parses_every_command() {
        assert_eq!(
            ok(r#"{"id":1,"cmd":"select_cluster","args":{"cluster":"kind-flint-dev"}}"#),
            Command::SelectCluster {
                cluster: "kind-flint-dev".into()
            }
        );
        assert_eq!(
            ok(r#"{"id":2,"cmd":"open_view","args":{"kind":"pods"}}"#),
            Command::OpenView {
                kind: "pods".into()
            }
        );
        assert_eq!(
            ok(r#"{"cmd":"select_row","args":{"namespace":"demo","name":"web"}}"#),
            Command::SelectRow {
                namespace: Some("demo".into()),
                name: "web".into()
            }
        );
        assert_eq!(
            ok(r#"{"cmd":"dispatch_action","args":{"name":"detail::Refresh"}}"#),
            Command::DispatchAction {
                name: "detail::Refresh".into(),
                args: Value::Null
            }
        );
        assert_eq!(
            ok(r#"{"cmd":"type_text","args":{"text":"web"}}"#),
            Command::TypeText { text: "web".into() }
        );
        assert_eq!(
            ok(r#"{"cmd":"press_key","args":{"key":"escape"}}"#),
            Command::PressKey {
                key: "escape".into()
            }
        );
        assert_eq!(
            ok(r#"{"cmd":"click","args":{"id":"ok"}}"#),
            Command::Click { id: "ok".into() }
        );
        assert_eq!(
            ok(r#"{"cmd":"right_click","args":{"id":"row-uid-web"}}"#),
            Command::RightClick {
                id: "row-uid-web".into()
            }
        );
        assert_eq!(
            ok(r#"{"cmd":"mouse_down","args":{"id":"tab","dy":2,"modifiers":["secondary"]}}"#),
            Command::MouseDown(Pointer {
                at: PointerAt::Element {
                    id: "tab".into(),
                    offset: Some((0., 2.))
                },
                modifiers: vec![ModifierKey::Secondary]
            })
        );
        assert_eq!(
            ok(r#"{"cmd":"mouse_up","args":{"x":10,"y":20.5}}"#),
            Command::MouseUp(Pointer {
                at: PointerAt::Window { x: 10., y: 20.5 },
                modifiers: vec![]
            })
        );
        assert_eq!(
            ok(r#"{"cmd":"mouse_move","args":{"x":10,"y":20.5,"pressed":true}}"#),
            Command::MouseMove {
                pointer: Pointer {
                    at: PointerAt::Window { x: 10., y: 20.5 },
                    modifiers: vec![]
                },
                pressed: true
            }
        );
        assert_eq!(
            ok(r#"{"cmd":"mouse_move","args":{"x":1,"y":2}}"#),
            Command::MouseMove {
                pointer: Pointer {
                    at: PointerAt::Window { x: 1., y: 2. },
                    modifiers: vec![]
                },
                pressed: false
            }
        );
        assert_eq!(
            ok(r#"{"cmd":"scroll","args":{"id":"set-dashboard","by":120}}"#),
            Command::Scroll {
                pointer: Pointer {
                    at: PointerAt::Element {
                        id: "set-dashboard".into(),
                        offset: None
                    },
                    modifiers: vec![]
                },
                by: 120.
            }
        );
        assert_eq!(
            ok(r#"{"cmd":"resize_window","args":{"width":420,"height":320}}"#),
            Command::ResizeWindow {
                width: 420.,
                height: 320.
            }
        );
        assert_eq!(ok(r#"{"id":"s","cmd":"state"}"#), Command::State);
        assert_eq!(ok(r#"{"cmd":"actions"}"#), Command::Actions);
        assert_eq!(
            ok(r#"{"cmd":"wait_for","args":{"pointer":"/list/shown","at_least":2}}"#),
            Command::WaitFor {
                predicate: Predicate::new("/list/shown").at_least(2.0),
                timeout_ms: DEFAULT_TIMEOUT_MS
            }
        );
        assert_eq!(
            ok(r#"{"cmd":"screenshot","args":{"name":"pods-dark"}}"#),
            Command::Screenshot {
                name: Some("pods-dark".into())
            }
        );
        assert_eq!(
            ok(r#"{"cmd":"screenshot"}"#),
            Command::Screenshot { name: None }
        );
    }

    #[test]
    fn caps_the_wait() {
        let Command::WaitFor { timeout_ms, .. } = ok(
            r#"{"cmd":"wait_for","args":{"pointer":"/x","exists":true,"timeout_ms":999999999}}"#,
        ) else {
            panic!("not a wait");
        };
        assert_eq!(timeout_ms, MAX_TIMEOUT_MS);
    }

    #[test]
    fn reports_errors_with_the_id() {
        assert_eq!(err("not json"), (Value::Null, ErrorCode::BadRequest));
        assert_eq!(
            err(r#"{"id":7,"cmd":"state","extra":1}"#),
            (json!(7), ErrorCode::BadRequest)
        );
        assert_eq!(
            err(r#"{"id":7,"cmd":"fly"}"#),
            (json!(7), ErrorCode::UnknownCommand)
        );
        assert_eq!(
            err(r#"{"id":"a","cmd":"open_view","args":{}}"#),
            (json!("a"), ErrorCode::InvalidArgs)
        );
        assert_eq!(
            err(r#"{"id":2,"cmd":"screenshot","args":{"path":"/tmp/x.png"}}"#),
            (json!(2), ErrorCode::InvalidArgs)
        );
        assert_eq!(
            err(r#"{"id":1,"cmd":"state","args":{"x":1}}"#),
            (json!(1), ErrorCode::InvalidArgs)
        );
        assert_eq!(
            err(r#"{"id":3,"cmd":"right_click","args":{}}"#),
            (json!(3), ErrorCode::InvalidArgs)
        );
        assert_eq!(
            err(r#"{"id":4,"cmd":"resize_window","args":{"width":1,"height":320}}"#),
            (json!(4), ErrorCode::InvalidArgs)
        );
    }

    #[test]
    fn scroll_takes_only_a_practical_wheel_turn() {
        let scroll =
            |by: &str| format!(r#"{{"id":5,"cmd":"scroll","args":{{"id":"x","by":{by}}}}}"#);
        for by in ["10000", "-10000", "0", "-120.5"] {
            assert!(matches!(ok(&scroll(by)), Command::Scroll { .. }), "{by}");
        }
        // Finite as an f64 but not as an f32, or a turn no wheel gives.
        for by in ["1e300", "-1e39", "10000.5", "-20000", "\"120\"", "null"] {
            assert_eq!(err(&scroll(by)), (json!(5), ErrorCode::InvalidArgs), "{by}");
        }
        assert_eq!(
            err(r#"{"id":5,"cmd":"scroll","args":{"id":"x"}}"#),
            (json!(5), ErrorCode::InvalidArgs)
        );
    }

    #[test]
    fn responses_are_one_json_line() {
        let line = response(json!(3), Ok(json!({"rows": 2})));
        assert_eq!(line, r#"{"id":3,"ok":true,"result":{"rows":2}}"#);
        let line = response(
            json!("x"),
            Err(Error::new(ErrorCode::NotFound, "no such kind")),
        );
        assert_eq!(
            line,
            r#"{"id":"x","ok":false,"error":{"code":"not_found","message":"no such kind"}}"#
        );
        assert!(!line.contains('\n'));
    }
}
