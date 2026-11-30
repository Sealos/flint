use std::sync::Arc;

use flint_core::yaml_check::{Problem, Severity};
use flint_core::yaml_schema::ObjectSchemas;
use flint_core::{KindId, ObjectDetail, SyncState};
use gpui_kit::test::TestAppContextExt as _;
use gpui_kit::{AppContext as _, Entity, TestAppContext};
use serde_json::json;

use super::summary;
use crate::ui::detail::{DetailView, Fetch};
use crate::ui::support_tests::{TestWorkspace, WAIT, objects, open_workspace, standard_sections};

fn problem(line: u32, severity: Severity, message: &str) -> Problem {
    Problem {
        line,
        start: 0,
        end: 1,
        severity,
        message: message.to_owned(),
    }
}

// covers UP-50: the bar names the first problem, errors first, and how many more there are.
#[test]
fn the_summary_puts_errors_first_and_counts_the_rest() {
    assert_eq!(summary(&[]), None);
    let warning = problem(2, Severity::Warning, "\"spec.replicas\" must be an integer");
    let error = problem(5, Severity::Error, "did not find expected key");
    assert_eq!(
        summary(&[warning.clone(), error]),
        Some((
            "Line 6: did not find expected key (1 more)".to_owned(),
            Severity::Error
        ))
    );
    let (text, severity) = summary(&[warning]).unwrap();
    assert_eq!(severity, Severity::Warning);
    assert!(
        text.starts_with("Line 3: \"spec.replicas\" must be an integer."),
        "{text}"
    );
    assert!(text.contains("Review still asks the cluster"), "{text}");
}

/// A schema for the Secret the tests edit: `immutable` is a boolean, `data` holds strings.
fn secret_schemas() -> Arc<ObjectSchemas> {
    Arc::new(ObjectSchemas::new(json!({"components": {"schemas": {
        "io.k8s.api.core.v1.Secret": {
            "type": "object",
            "x-kubernetes-group-version-kind": [{"group": "", "version": "v1", "kind": "Secret"}],
            "properties": {
                "apiVersion": {"type": "string"},
                "kind": {"type": "string"},
                "metadata": {"type": "object"},
                "immutable": {"type": "boolean"},
                "data": {"type": "object", "additionalProperties": {"type": "string"}},
            },
        },
    }}})))
}

/// Opens Secret `demo/conf` in the detail pane, its fetch answered by hand, and starts an
/// edit of it.
async fn edit_secret(cx: &mut TestAppContext, t: &TestWorkspace) -> Entity<DetailView> {
    let kind = KindId::new("", "secrets");
    t.connect_alpha(cx, standard_sections()).await;
    t.open_kind(
        cx,
        kind.plural(),
        objects(kind.clone(), &[("demo", "conf", 0)], SyncState::Synced, 1),
    )
    .await;
    t.dispatch(
        cx,
        "resource_list::SelectRow",
        json!({"namespace": "demo", "name": "conf"}),
    )
    .unwrap();
    let view = t.detail(cx).expect("the detail pane is open");
    let failed = view.clone();
    cx.wait_for(t.window, WAIT, move |_, cx| {
        matches!(&failed.read(cx).fetch, Fetch::Failed(_))
    })
    .await;
    let object = json!({
        "apiVersion": "v1",
        "kind": "Secret",
        "metadata": {"name": "conf", "namespace": "demo", "uid": "uid-conf", "resourceVersion": "1"},
        "data": {"key": "dmFsdWU="},
    });
    let detail = ObjectDetail {
        yaml: serde_saphyr::to_string(&object).unwrap(),
        object,
        managed_fields: None,
        events: Vec::new(),
        events_truncated: false,
        events_error: None,
    };
    cx.update_window(t.window, |_, window, cx| {
        view.update(cx, |v, cx| {
            v.show_fetched(detail, window, cx);
            v.start_edit(window, cx);
        })
    })
    .unwrap();
    cx.run_until_parked();
    view
}

fn replace(
    cx: &mut TestAppContext,
    t: &TestWorkspace,
    view: &Entity<DetailView>,
    from: &str,
    to: &str,
) {
    cx.update_window(t.window, |_, window, cx| {
        view.update(cx, |v, cx| v.replace_in_edit(from, to, window, cx))
    })
    .unwrap();
    cx.run_until_parked();
}

/// The edit's problems, and how many the editor underlines.
fn checked(cx: &mut TestAppContext, view: &Entity<DetailView>) -> (Vec<Problem>, usize) {
    view.read_with(cx, |v, cx| {
        let edit = v.edit.as_ref().expect("an edit is open");
        let underlined = edit
            .editor
            .read(cx)
            .diagnostics()
            .map_or(0, |set| set.len());
        (edit.check.problems.clone(), underlined)
    })
}

// covers UP-50: a syntax error is underlined at its line, and clears once fixed.
#[gpui_kit::test]
async fn a_syntax_error_is_underlined_and_clears(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace(cx, dir.path()).await;
    let view = edit_secret(cx, &t).await;
    assert_eq!(checked(cx, &view), (Vec::new(), 0));

    replace(cx, &t, &view, "kind: Secret", "kind: [Secret");
    let (problems, underlined) = checked(cx, &view);
    assert_eq!(problems.len(), 1, "{problems:?}");
    assert_eq!(problems[0].severity, Severity::Error);
    assert_eq!(underlined, 1);
    let state = view.read_with(cx, |v, _| v.view_state());
    assert_eq!(state.edit_problems.len(), 1);
    assert_eq!(state.edit_problems[0].severity, "error");
    // Advisory: Review is not held back by it.
    view.read_with(cx, |v, _| assert!(v.can_review_edit()));

    replace(cx, &t, &view, "kind: [Secret", "kind: Secret");
    assert_eq!(checked(cx, &view), (Vec::new(), 0));
}

// covers UP-50: with the cluster's schema, a wrong type is underlined on its value and named
// without the value.
#[gpui_kit::test]
async fn a_wrong_type_is_underlined_with_the_schema(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace(cx, dir.path()).await;
    let view = edit_secret(cx, &t).await;
    view.update(cx, |v, cx| {
        v.edit.as_mut().unwrap().check.schemas = Some(secret_schemas());
        v.recheck_edit(cx);
    });
    cx.run_until_parked();
    assert_eq!(checked(cx, &view), (Vec::new(), 0));

    replace(
        cx,
        &t,
        &view,
        "kind: Secret",
        "immutable: maybe\nkind: Secret",
    );
    let (problems, underlined) = checked(cx, &view);
    assert_eq!(problems.len(), 1, "{problems:?}");
    assert_eq!(problems[0].severity, Severity::Warning);
    assert_eq!(
        problems[0].message,
        "\"immutable\" must be true or false, not a string"
    );
    assert_eq!(underlined, 1);
    let text = view.read_with(cx, |v, _| v.edit_problems_text());
    assert!(text.is_some_and(|(t, _)| t.contains("\"immutable\"")));
    view.read_with(cx, |v, _| assert!(v.can_review_edit()));
}
