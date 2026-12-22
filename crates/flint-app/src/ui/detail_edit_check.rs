//! Inline validation in the YAML editor (UP-50): as the text changes, its syntax errors and what
//! the cluster's OpenAPI v3 schema finds are underlined, with the message on hover and one of
//! them under the bar, which leads to its line. Whenever fields are not checked, the edit bar
//! says that only the syntax is, and why.
//!
//! It is advisory and only reads (the schema, once per edit, through the view's own handle). It
//! never blocks Review: the server's dry run decides, behind the write gate as before.

use std::sync::Arc;
use std::time::Duration;

use flint_core::yaml_check::{self, Checked, Problem, ReadFor, Severity, Unchecked};
use flint_core::yaml_schema::ObjectSchemas;
use gpui_kit::base::TestSupportExt as _;
use gpui_kit::base::input::{Diagnostic, DiagnosticSeverity};
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::input::{EditorState, InputEdit, InputEditsEvent, Position, Rope};
use gpui_kit::component::tooltip::Tooltip;
use gpui_kit::component::{Sizable as _, Theme, h_flex};
use gpui_kit::prelude::FluentBuilder;
use gpui_kit::*;

use super::super::registry::{self, GoToYamlProblem, NextYamlProblem, PreviousYamlProblem};
use super::DetailView;
use super::edit::Phase;

/// How long typing pauses before the text is checked: a burst of keys is checked once.
pub(super) const DEBOUNCE: Duration = Duration::from_millis(250);

/// The edit bar's note while the schema is being read.
const SCHEMA_READING: &str = "Syntax only: reading this cluster's schema";
/// The edit bar's note when the schema read failed.
const SCHEMA_UNREAD: &str = "Syntax only: this cluster's schema could not be read";
/// The edit bar's note when the text does not parse.
const NOT_PARSED: &str = "Syntax only: the text does not parse";
/// The edit bar's note when the checker refuses text that parses.
const TEXT_REFUSED: &str = "Syntax only: fix the warning to check fields";
/// The edit bar's note when the text names another kind than the schema was read for.
const OTHER_KIND: &str = "Syntax only: the apiVersion or kind was changed";
/// The edit bar's note when the document read has no schema for the object's kind.
const KIND_UNKNOWN: &str = "Syntax only: this cluster has no schema for this kind";
/// The edit bar's note when the kind's schema says nothing about its fields.
const KIND_UNTYPED: &str = "Syntax only: this kind's schema names no fields";
/// The edit bar's note when some of the object's fields were left to the cluster.
const SOME_FIELDS: &str = "Syntax only for some fields: their schema is not read";

/// Where the read of the schema stands.
enum SchemaRead {
    Reading,
    Read(Arc<ObjectSchemas>),
    Failed(String),
}

/// The edit's checks: the schema of its kind, once read, and what the last check found.
pub(super) struct EditCheck {
    /// The connection count ([`DetailView::note_connections`]) the schema was read at.
    connections: u64,
    /// The object's `apiVersion` and `kind` as opened, which the schema is read for.
    of: Option<(String, String)>,
    schema: SchemaRead,
    /// Why the last check looked at no fields.
    unchecked: Option<Unchecked>,
    pub problems: Vec<Problem>,
    /// Which of the problems the bar names, counted errors first.
    at: usize,
    _fetch: Task<()>,
    /// The check waiting or running; replacing it drops the one before.
    _run: Task<()>,
    /// A check is waiting or running and its problems are not shown yet.
    pub pending: bool,
    _changes: Subscription,
}

impl DetailView {
    /// Starts checking `editor`'s text, and reads the schema of the object's `apiVersion` to
    /// check its `kind` with.
    pub(super) fn start_edit_check(
        &mut self,
        editor: &Entity<EditorState>,
        of: Option<(String, String)>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> EditCheck {
        let changes = cx.subscribe_in(editor, window, |view, _, event: &InputEditsEvent, _, cx| {
            view.edit_changed(event.edits(), cx);
        });
        let (schema, fetch) = match &of {
            Some((api_version, _)) => (SchemaRead::Reading, self.read_schema(api_version, cx)),
            None => {
                let why = "The object names no apiVersion and kind".to_owned();
                (SchemaRead::Failed(why), Task::ready(()))
            }
        };
        EditCheck {
            connections: self.connections,
            of,
            schema,
            unchecked: Some(Unchecked::NoSchema),
            problems: Vec::new(),
            at: 0,
            _fetch: fetch,
            _run: Task::ready(()),
            pending: false,
            _changes: changes,
        }
    }

    fn read_schema(&self, api_version: &str, cx: &mut Context<Self>) -> Task<()> {
        let read = self
            .write_core()
            .fetch_schemas(&self.object.cluster, api_version);
        cx.spawn(async move |view, cx| {
            let read = read.await;
            let _ = view.update(cx, |view, cx| {
                if let Some(edit) = &mut view.edit {
                    edit.check.schema_read(read);
                    view.recheck_edit(cx);
                    cx.notify();
                }
            });
        })
    }

    /// Takes in how many times the object's cluster has connected. An edit kept open across a
    /// reconnect reads the schema again: the cluster may serve another one now. Not for an edit
    /// whose context moved, which is another server's by now.
    pub(in crate::ui) fn note_connections(&mut self, connections: u64, cx: &mut Context<Self>) {
        self.connections = connections;
        if self.edit_moved() {
            return;
        }
        let Some(edit) = &mut self.edit else {
            return;
        };
        if edit.check.connections == connections {
            return;
        }
        edit.check.connections = connections;
        let Some((api_version, _)) = edit.check.of.clone() else {
            return;
        };
        edit.check.schema = SchemaRead::Reading;
        let fetch = self.read_schema(&api_version, cx);
        if let Some(edit) = &mut self.edit {
            edit.check._fetch = fetch;
        }
        // Without the old schema's findings meanwhile.
        self.recheck_edit(cx);
        cx.notify();
    }

    /// The text changed by `edits`: the problems still known move with their lines, those on an
    /// edited line are dropped, and the text is checked again once typing pauses.
    pub(super) fn edit_changed(&mut self, edits: &[(InputEdit, Rope)], cx: &mut Context<Self>) {
        let Some(edit) = &mut self.edit else {
            return;
        };
        let mut problems = std::mem::take(&mut edit.check.problems);
        // The bar goes back to the first: the one it named may be the one being fixed.
        edit.check.at = 0;
        for (change, _) in edits {
            shift(&mut problems, change);
        }
        // The editor cleared its underlines on the edit: the ones still in place are put back.
        self.show_edit_problems(problems, cx);
        self.schedule_edit_check(DEBOUNCE, cx);
    }

    /// Checks the edit's text off the UI thread now. A check still waiting or running is dropped.
    pub(super) fn recheck_edit(&mut self, cx: &mut Context<Self>) {
        self.schedule_edit_check(Duration::ZERO, cx);
    }

    /// Checks the edit's text off the UI thread after `delay`, replacing (and so dropping) the
    /// check before: only the text as it stands when the delay ends is read and parsed.
    fn schedule_edit_check(&mut self, delay: Duration, cx: &mut Context<Self>) {
        let Some(edit) = &mut self.edit else {
            return;
        };
        edit.check.pending = true;
        edit.check._run = cx.spawn(async move |view, cx| {
            if !delay.is_zero() {
                cx.background_executor().timer(delay).await;
            }
            // The rope is shared, not copied: the string is made off the UI thread.
            let Ok(Some((text, read))) = view.update(cx, |view, cx| {
                view.edit
                    .as_ref()
                    .map(|edit| (edit.editor.read(cx).text().clone(), edit.check.read_for()))
            }) else {
                return;
            };
            // On a thread and stack of its own: deep nesting recurses past a pool thread's stack.
            let checked = text.clone();
            let found = yaml_check::check_on_own_thread(move || checked.to_string(), read).await;
            let _ = view.update(cx, |view, cx| view.edit_checked(&text, found, cx));
        });
    }

    fn edit_checked(&mut self, text: &Rope, found: Checked, cx: &mut Context<Self>) {
        let Some(edit) = &mut self.edit else {
            return;
        };
        // Changed since: a newer check is on its way.
        if edit.editor.read(cx).text() != text {
            return;
        }
        edit.check.pending = false;
        edit.check.unchecked = found.unchecked;
        self.show_edit_problems(found.problems, cx);
    }

    /// Underlines `problems` in the editor and keeps them for the bar.
    fn show_edit_problems(&mut self, problems: Vec<Problem>, cx: &mut Context<Self>) {
        let Some(edit) = &mut self.edit else {
            return;
        };
        edit.editor.update(cx, |state, cx| {
            if let Some(set) = state.diagnostics_mut() {
                set.clear();
                set.extend(problems.iter().map(diagnostic));
            }
            cx.notify();
        });
        // Fewer than the place the bar was at: it goes back to the first.
        if edit.check.at >= problems.len() {
            edit.check.at = 0;
        }
        edit.check.problems = problems;
        cx.notify();
    }

    /// The editor is on show, where the problems and the note about the check belong.
    fn checked_edit(&self) -> Option<&EditCheck> {
        let edit = self.edit.as_ref()?;
        matches!(edit.phase, Phase::Editing | Phase::Conflict).then_some(&edit.check)
    }

    /// The bar's text: the severity, then the problem it names and where that is among them.
    pub(super) fn edit_problems_text(&self) -> Option<(String, Severity)> {
        let check = self.checked_edit()?;
        let (text, severity) = summary(&check.problems, check.at)?;
        Some((format!("{} · {text}", word(severity)), severity))
    }

    pub(in crate::ui) fn has_edit_problem(&self) -> bool {
        self.checked_edit()
            .is_some_and(|check| !check.problems.is_empty())
    }

    pub(in crate::ui) fn has_several_edit_problems(&self) -> bool {
        self.checked_edit()
            .is_some_and(|check| check.problems.len() > 1)
    }

    /// Puts the cursor on the problem the bar names.
    pub(super) fn go_to_edit_problem(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let at = match self.checked_edit() {
            Some(check) => nth(&check.problems, check.at)
                .map(|problem| Position::new(problem.line, problem.start)),
            None => None,
        };
        let (Some(position), Some(edit)) = (at, &self.edit) else {
            return;
        };
        let editor = edit.editor.clone();
        self.show_tab(super::DetailTab::Yaml, cx);
        editor.update(cx, |state, cx| {
            // The cursor stops at a fold: the ones hiding the line open first.
            state.unfold_at(position, cx);
            state.set_cursor_position(position, window, cx)
        });
    }

    /// Names the next problem, or the one before, and puts the cursor on it.
    pub(super) fn step_edit_problem(
        &mut self,
        forward: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.has_several_edit_problems() {
            return;
        }
        if let Some(edit) = &mut self.edit {
            let count = edit.check.problems.len();
            let step = if forward { 1 } else { count - 1 };
            edit.check.at = (edit.check.at + step) % count;
            cx.notify();
        }
        self.go_to_edit_problem(window, cx);
    }

    /// The edit bar's note that fields are not checked, with why in its tooltip.
    pub(super) fn render_syntax_only(&self) -> Option<AnyElement> {
        let (note, why) = self.checked_edit()?.syntax_only()?;
        let why = SharedString::from(why);
        Some(
            div()
                .id("yaml-edit-syntax-only")
                .test_support()
                .min_w_0()
                .truncate()
                .child(note)
                .tooltip(move |window, cx| Tooltip::new(format!("{note}. {why}")).build(window, cx))
                .into_any_element(),
        )
    }

    pub(super) fn render_edit_problems(&self, theme: &Theme) -> Option<AnyElement> {
        let (text, severity) = self.edit_problems_text()?;
        let color = match severity {
            Severity::Error => theme.danger,
            Severity::Warning => theme.warning,
        };
        let shown = SharedString::from(text.clone());
        let rest = text
            .strip_prefix(word(severity))
            .unwrap_or(&text)
            .to_owned();
        let line = h_flex()
            .w_full()
            .min_w_0()
            .items_start()
            .child(div().flex_none().text_color(color).child(word(severity)))
            // The button does not wrap its own text: a long message must still be read whole.
            .child(div().flex_1().min_w_0().whitespace_normal().child(rest));
        let step = |id: &'static str, label: &'static str| Button::new(id).xsmall().label(label);
        Some(
            h_flex()
                .flex_none()
                .gap_1()
                .px_1()
                .border_b_1()
                .border_color(color)
                .text_xs()
                .text_color(theme.foreground)
                .child(
                    div().flex_1().min_w_0().child(
                        Button::new("yaml-edit-problem")
                            .xsmall()
                            .ghost()
                            .w_full()
                            .h_auto()
                            .py_1()
                            .accessibility_label(shown)
                            .tooltip("Go to this line")
                            .child(line)
                            .on_click(registry::on_click(GoToYamlProblem)),
                    ),
                )
                .when(self.has_several_edit_problems(), |el| {
                    el.child(
                        step("yaml-edit-problem-previous", "Previous")
                            .ghost()
                            .tooltip("Previous Problem")
                            .on_click(registry::on_click(PreviousYamlProblem)),
                    )
                    .child(
                        step("yaml-edit-problem-next", "Next")
                            .ghost()
                            .tooltip("Next Problem")
                            .on_click(registry::on_click(NextYamlProblem)),
                    )
                })
                .id("yaml-edit-problems")
                .test_support()
                .into_any_element(),
        )
    }
}

impl EditCheck {
    /// Takes what the schema read said.
    fn schema_read(&mut self, read: Result<Arc<ObjectSchemas>, String>) {
        self.schema = match read {
            Ok(schemas) => SchemaRead::Read(schemas),
            // Only the syntax is checked; Review still asks the server.
            Err(why) => SchemaRead::Failed(why),
        };
    }

    fn read_for(&self) -> Option<ReadFor> {
        let (SchemaRead::Read(schemas), Some((api_version, kind))) = (&self.schema, &self.of)
        else {
            return None;
        };
        Some(ReadFor {
            schemas: schemas.clone(),
            api_version: api_version.clone(),
            kind: kind.clone(),
        })
    }

    /// The bar's note that fields are not checked, and why, when they are not.
    fn syntax_only(&self) -> Option<(&'static str, String)> {
        let decides = "Review still asks the cluster, which decides";
        let note = match (&self.schema, self.unchecked) {
            (SchemaRead::Failed(why), _) => return Some((SCHEMA_UNREAD, why.clone())),
            // Read, but not checked with yet: nothing has looked at the fields.
            (SchemaRead::Reading, _) | (_, Some(Unchecked::NoSchema)) => SCHEMA_READING,
            (_, None) => return None,
            (_, Some(Unchecked::Unparsed)) => NOT_PARSED,
            (_, Some(Unchecked::Refused)) => TEXT_REFUSED,
            (_, Some(Unchecked::OtherKind)) => OTHER_KIND,
            (_, Some(Unchecked::UnknownKind)) => KIND_UNKNOWN,
            (_, Some(Unchecked::Untyped)) => KIND_UNTYPED,
            (_, Some(Unchecked::SomeFields)) => SOME_FIELDS,
        };
        Some((note, decides.to_owned()))
    }
}

/// `problems` after `edit`: those below it move by the lines it added or took away, those on a
/// line it touched are dropped until the next check.
fn shift(problems: &mut Vec<Problem>, edit: &InputEdit) {
    let first = edit.start_position.row;
    let last = edit.old_end_position.row;
    problems.retain_mut(|problem| {
        let line = problem.line as usize;
        if line < first {
            return true;
        }
        if line <= last {
            return false;
        }
        match u32::try_from(line - last + edit.new_end_position.row) {
            Ok(line) => {
                problem.line = line;
                true
            }
            Err(_) => false,
        }
    });
}

fn word(severity: Severity) -> &'static str {
    match severity {
        Severity::Error => "Error",
        Severity::Warning => "Warning",
    }
}

/// The problem `at` this place, errors counted before warnings.
fn nth(problems: &[Problem], at: usize) -> Option<&Problem> {
    let of = |severity| problems.iter().filter(move |p| p.severity == severity);
    of(Severity::Error).chain(of(Severity::Warning)).nth(at)
}

/// "Line 7: … (1 of 3)" for the problem `at` this place.
fn summary(problems: &[Problem], at: usize) -> Option<(String, Severity)> {
    let problem = nth(problems, at)?;
    let mut text = format!("Line {}: {}", problem.line + 1, problem.message);
    if problems.len() > 1 {
        text.push_str(&format!(" ({} of {})", at + 1, problems.len()));
    }
    if problem.severity == Severity::Warning {
        text.push_str(". Review still asks the cluster, which decides.");
    }
    Some((text, problem.severity))
}

fn diagnostic(problem: &Problem) -> Diagnostic {
    let severity = match problem.severity {
        Severity::Error => DiagnosticSeverity::Error,
        Severity::Warning => DiagnosticSeverity::Warning,
    };
    Diagnostic::new(
        Position::new(problem.line, problem.start)..Position::new(problem.line, problem.end),
        problem.message.clone(),
    )
    .with_severity(severity)
}

#[cfg(test)]
#[path = "detail_edit_check_tests.rs"]
mod tests;
