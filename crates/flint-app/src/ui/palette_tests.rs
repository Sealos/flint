//! View tests for the command palette (UP-30): opening it with its key, filtering, running an
//! action from where focus was, the argument steps, listing only what is available, shortcut
//! hints, recent actions first, Esc, clicks, and its automation state.

use gpui_kit::component::WindowExt as _;
use gpui_kit::test::{TestAppContextExt as _, TestWindowExt as _};
use gpui_kit::{AppContext as _, Entity, TestAppContext};
use serde_json::{Value, json};

use super::{ArgInput, Choice, CommandPalette, arg_value, refusal};
use crate::ui::registry::{self, ActionError, ArgKind};
use crate::ui::support_tests::{TestWorkspace, WAIT, open_workspace, weaken};
use crate::ui::view_state::{Focus, PaletteState};

/// Opens the palette with its key, where focus is, and waits until it lists actions.
async fn open_palette(cx: &mut TestAppContext, t: &TestWorkspace) -> Entity<CommandPalette> {
    t.press_key_of(cx, "palette::ToggleCommandPalette");
    let workspace = t.workspace.clone();
    cx.wait_for(t.window, WAIT, move |_, cx| {
        workspace
            .read(cx)
            .palette_view()
            .is_some_and(|p| !p.read(cx).rows.is_empty())
    })
    .await;
    palette(cx, t).expect("the palette is open")
}

fn palette(cx: &mut TestAppContext, t: &TestWorkspace) -> Option<Entity<CommandPalette>> {
    t.workspace.read_with(cx, |ws, _| ws.palette_view())
}

/// The palette's state, as the automation channel reports it, with the focus.
fn state(cx: &mut TestAppContext, t: &TestWorkspace) -> (Option<PaletteState>, Focus) {
    let workspace = t.workspace.clone();
    cx.update_window(t.window, |_, window, cx| {
        window.render_frame(cx);
        workspace.update(cx, |ws, cx| {
            let state = ws.view_state(window, cx);
            (state.palette, state.focus)
        })
    })
    .unwrap()
}

fn shown(cx: &mut TestAppContext, t: &TestWorkspace) -> PaletteState {
    state(cx, t).0.expect("the palette is open")
}

fn labels(state: &PaletteState) -> Vec<&str> {
    state.rows.iter().map(|r| r.label.as_str()).collect()
}

/// The label of the selected row.
fn selected(state: &PaletteState) -> &str {
    &state.rows[state.selected.expect("a row is selected")].label
}

// covers UP-30: Cmd-Shift-P opens the palette with focus in its field; typing filters; Esc
// closes it and gives focus back to where it was.
#[gpui_kit::test]
async fn opens_filters_and_closes_with_esc(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace(cx, dir.path()).await;
    t.open_pods(cx, &[("demo", "api", 0)]).await;
    let list = t.list(cx).unwrap();
    let list_focus = list.read_with(cx, |l, _| l.focus_handle().clone());
    cx.update_window(t.window, |_, window, cx| window.focus(&list_focus, cx))
        .unwrap();

    open_palette(cx, &t).await;
    let (palette, focus) = state(cx, &t);
    let palette = palette.unwrap();
    assert_eq!(focus, Focus::Palette);
    assert_eq!(palette.query, "");
    assert_eq!(palette.step, None);
    assert_eq!(palette.selected, Some(0));
    assert!(palette.total > 20, "{palette:?}");
    // The selected action says what it does.
    assert!(palette.footer.is_some());

    t.type_text(cx, "focus fil");
    let palette = shown(cx, &t);
    assert_eq!(palette.query, "focus fil");
    assert_eq!(selected(&palette), "Focus Filter");
    assert!(
        labels(&palette).iter().all(|l| !l.contains("Quit")),
        "{palette:?}"
    );
    t.type_text(cx, "zzz");
    let palette = shown(cx, &t);
    assert!(palette.rows.is_empty());
    assert_eq!(palette.selected, None);
    assert_eq!(
        palette.footer.as_deref(),
        Some("No matching action available here")
    );

    t.press(cx, "escape");
    assert!(palette_closed(cx, &t));
    let focused = cx
        .update_window(t.window, |_, window, cx| {
            list_focus.is_focused(window) && window.focused(cx).is_some()
        })
        .unwrap();
    assert!(focused, "focus went back to the list");
    // The same key toggles it closed too.
    open_palette(cx, &t).await;
    t.press_key_of(cx, "palette::ToggleCommandPalette");
    assert!(palette_closed(cx, &t));
    assert!(list_focus_is_focused(cx, &t, &list_focus));
}

fn palette_closed(cx: &mut TestAppContext, t: &TestWorkspace) -> bool {
    palette(cx, t).is_none() && state(cx, t).0.is_none()
}

fn list_focus_is_focused(
    cx: &mut TestAppContext,
    t: &TestWorkspace,
    focus: &gpui_kit::FocusHandle,
) -> bool {
    cx.update_window(t.window, |_, window, _| focus.is_focused(window))
        .unwrap()
}

// covers UP-30: Enter runs the selected action from where focus was, as its key would: Focus
// Filter moves focus into the list's filter.
#[gpui_kit::test]
async fn enter_runs_the_selected_action(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace(cx, dir.path()).await;
    t.open_pods(cx, &[("demo", "api", 0)]).await;
    open_palette(cx, &t).await;
    t.type_text(cx, "focus filter");
    t.press(cx, "enter");
    assert!(palette_closed(cx, &t));
    assert_eq!(state(cx, &t).1, Focus::ListFilter);
}

// covers UP-30: the arrows and Ctrl-N / Ctrl-P move the selection, wrapping around; a click on
// a row runs it.
#[gpui_kit::test]
async fn keys_move_the_selection_and_a_click_runs_a_row(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace(cx, dir.path()).await;
    t.open_pods(cx, &[("demo", "api", 0)]).await;
    open_palette(cx, &t).await;
    let total = shown(cx, &t).total;
    t.press(cx, "down");
    assert_eq!(shown(cx, &t).selected, Some(1));
    t.press(cx, "ctrl-n");
    assert_eq!(shown(cx, &t).selected, Some(2));
    t.press(cx, "ctrl-p");
    t.press(cx, "up");
    assert_eq!(shown(cx, &t).selected, Some(0));
    t.press(cx, "up");
    assert_eq!(shown(cx, &t).selected, Some(total - 1));
    // Typing starts again from the best match.
    t.type_text(cx, "focus filter");
    assert_eq!(shown(cx, &t).selected, Some(0));
    assert_eq!(selected(&shown(cx, &t)), "Focus Filter");
    t.click(cx, ("palette-row", 0usize));
    assert!(palette_closed(cx, &t));
    assert_eq!(state(cx, &t).1, Focus::ListFilter);
}

// covers UP-30: only actions available now are listed (no Open Kind without a cluster, no
// list actions without a list, none of the palette's own), each with its category and its
// live shortcut as the OS writes it.
#[gpui_kit::test]
async fn lists_available_actions_with_categories_and_shortcuts(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace(cx, dir.path()).await;
    open_palette(cx, &t).await;
    let palette = shown(cx, &t);
    let all = labels(&palette);
    assert!(all.contains(&"Select Cluster…"), "{all:?}");
    assert!(all.contains(&"Quit Flint"), "{all:?}");
    assert!(all.contains(&"About Flint"), "{all:?}");
    assert!(
        !all.contains(&"Open Kind…"),
        "no cluster is active: {all:?}"
    );
    assert!(!all.contains(&"Focus Filter"), "no list is open: {all:?}");
    assert!(
        !all.iter().any(|l| l.starts_with("Sort by Column")),
        "{all:?}"
    );
    assert!(!all.contains(&"Show Command Palette"), "{all:?}");
    assert!(!all.contains(&"Close Command Palette"), "{all:?}");
    // The Edit actions are listed only where they act: a text field, or a shell tab. (Copy is
    // handled everywhere, by gpui-component's root, for text selected in the window.)
    for edit in ["Cut", "Copy", "Paste", "Select All"] {
        assert!(!all.contains(&edit), "{edit}: {all:?}");
    }
    assert_eq!(all.contains(&"Hide Flint"), cfg!(target_os = "macos"));
    let quit = palette
        .rows
        .iter()
        .find(|r| r.label == "Quit Flint")
        .unwrap();
    assert_eq!(quit.detail.as_deref(), Some("Flint"));
    assert_eq!(
        quit.shortcut.as_deref(),
        Some(registry::key_hint("secondary-q").as_str())
    );
    t.press(cx, "escape");

    // With a list open and focus in its filter, the list's actions and the Edit menu's appear.
    t.open_pods(cx, &[("demo", "api", 0)]).await;
    t.press_key_of(cx, "resource_list::FocusFilter");
    assert_eq!(state(cx, &t).1, Focus::ListFilter);
    open_palette(cx, &t).await;
    let palette = shown(cx, &t);
    let all = labels(&palette);
    assert!(all.contains(&"Open Kind…"), "{all:?}");
    assert!(all.contains(&"Sort by Column…"), "{all:?}");
    assert!(all.contains(&"Sort by Column, Ascending…"), "{all:?}");
    assert!(all.contains(&"Sort by Column, Descending…"), "{all:?}");
    assert!(all.contains(&"Copy"), "{all:?}");
    assert!(all.contains(&"Select All"), "{all:?}");
    assert!(!all.contains(&"Close Detail"), "no detail is open: {all:?}");
    let copy = palette.rows.iter().find(|r| r.label == "Copy").unwrap();
    assert_eq!(
        copy.shortcut.as_deref(),
        Some(registry::key_hint("secondary-c").as_str())
    );
    t.press(cx, "escape");

    // From the list's rows, Focus Filter shows its key; the Edit actions are gone.
    let list = t.list(cx).unwrap();
    let rows = list.read_with(cx, |l, _| l.focus_handle().clone());
    cx.update_window(t.window, |_, window, cx| window.focus(&rows, cx))
        .unwrap();
    open_palette(cx, &t).await;
    let palette = shown(cx, &t);
    assert!(!labels(&palette).contains(&"Copy"));
    let focus = palette
        .rows
        .iter()
        .find(|r| r.label == "Focus Filter")
        .unwrap();
    assert_eq!(focus.detail.as_deref(), Some("List"));
    assert_eq!(
        focus.shortcut.as_deref(),
        Some(registry::key_hint("secondary-f").as_str())
    );
}

#[gpui_kit::test]
async fn problem_navigation_is_available_from_the_palette_without_known_problems(
    cx: &mut TestAppContext,
) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace(cx, dir.path()).await;
    open_palette(cx, &t).await;
    t.type_text(cx, "problem");
    let actions = shown(cx, &t);
    for command in ["Go to Problem", "Next Problem", "Previous Problem"] {
        assert!(labels(&actions).contains(&command));
    }
    t.press(cx, "escape");
    t.press_key_of(cx, "palette::ToggleProblemSwitcher");
    let picker = shown(cx, &t);
    assert_eq!(picker.mode, "problems");
    assert!(picker.rows.is_empty());
    t.press(cx, "backspace");
    assert!(palette_closed(cx, &t));
}

// covers #1069: the direct picker runs Select Cluster, and every accepted pick counts.
#[gpui_kit::test]
async fn cluster_picker_selects_and_remembers_clusters(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(
        dir.path().join("settings.toml"),
        "pinned_clusters = ['kind-beta']\n[cluster_names]\nkind-beta = 'Production'\n",
    )
    .unwrap();
    let t = open_workspace(cx, dir.path()).await;
    t.press_key_of(cx, "palette::ToggleClusterSwitcher");
    assert_eq!(labels(&shown(cx, &t)), ["Production", "kind-alpha"]);
    t.type_text(cx, "pdt");
    assert_eq!(labels(&shown(cx, &t)), ["Production"]);
    t.press(cx, "escape");

    t.activate(cx, "kind-alpha").await;
    t.press_key_of(cx, "palette::ToggleClusterSwitcher");
    let picker = shown(cx, &t);
    assert_eq!(picker.mode, "clusters");
    assert_eq!(picker.action.as_deref(), Some("workspace::SelectCluster"));
    assert_eq!(labels(&picker), ["kind-alpha", "Production"]);

    t.type_text(cx, "bta");
    assert_eq!(selected(&shown(cx, &t)), "Production");
    assert_eq!(
        shown(cx, &t).rows[0].detail.as_deref(),
        Some("Not watched · kind-beta")
    );
    t.press(cx, "enter");
    let workspace = t.workspace.clone();
    cx.wait_for(t.window, WAIT, move |_, cx| {
        workspace.read(cx).shown_cluster() == Some("kind-beta")
    })
    .await;
    assert!(palette_closed(cx, &t));
    t.press_key_of(cx, "palette::ToggleClusterSwitcher");
    assert_eq!(labels(&shown(cx, &t)), ["Production", "kind-alpha"]);
    t.press(cx, "backspace");
    assert!(palette_closed(cx, &t));

    t.activate(cx, "kind-alpha").await;
    let picker = ask(cx, &t, "select cluster").await;
    assert_eq!(labels(&picker), ["kind-alpha", "Production"]);
}

#[gpui_kit::test]
async fn swapping_cluster_picker_modes_keeps_focus_origin(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace(cx, dir.path()).await;
    t.open_pods(cx, &[("demo", "api", 0)]).await;
    t.press_key_of(cx, "resource_list::FocusFilter");
    open_palette(cx, &t).await;
    t.press_key_of(cx, "palette::ToggleClusterSwitcher");
    assert_eq!(shown(cx, &t).mode, "clusters");
    if cfg!(target_os = "macos") {
        t.press_key_of(cx, "palette::ToggleResourceSwitcher");
    } else {
        // Ctrl-P in the palette moves up. Use the same action as the menu.
        t.dispatch(cx, "palette::ToggleResourceSwitcher", Value::Null)
            .unwrap();
    }
    assert_eq!(shown(cx, &t).mode, "resources");
    t.press_key_of(cx, "palette::ToggleClusterSwitcher");
    assert_eq!(shown(cx, &t).mode, "clusters");
    t.press_key_of(cx, "palette::ToggleCommandPalette");
    assert_eq!(shown(cx, &t).mode, "actions");
    t.press_key_of(cx, "palette::ToggleClusterSwitcher");
    t.press_key_of(cx, "palette::ToggleClusterSwitcher");
    assert!(palette_closed(cx, &t));
    assert_eq!(state(cx, &t).1, Focus::ListFilter);

    t.press_key_of(cx, "palette::ToggleClusterSwitcher");
    t.type_text(cx, "alp");
    t.press(cx, "escape");
    assert!(palette_closed(cx, &t));
    assert_eq!(state(cx, &t).1, Focus::ListFilter);
}

#[gpui_kit::test]
async fn open_kind_selects_an_exact_alias_before_a_label_prefix(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace(cx, dir.path()).await;
    let mut sections = crate::ui::support_tests::standard_sections();
    let widget = sections
        .iter_mut()
        .flat_map(|s| &mut s.entries)
        .find(|e| e.kind == "Widget")
        .unwrap();
    widget.short_names.push("sec".into());
    widget.label = "Custom resources".into();
    t.connect_alpha(cx, sections).await;
    for query in ["SEC", "widgets"] {
        ask(cx, &t, "open kind").await;
        t.type_text(cx, query);
        assert_eq!(selected(&shown(cx, &t)), "Custom resources");
        t.press(cx, "enter");
        assert!(palette_closed(cx, &t));
        assert_eq!(
            t.list(cx)
                .unwrap()
                .read_with(cx, |l, _| l.kind().to_string()),
            "widgets.example.com"
        );
    }
}

// covers UP-30: an action that takes an argument asks for it in a second step, from a list:
// Select Cluster…, Open Kind… and Sort by Column… (reachable only from the palette, #29).
#[gpui_kit::test]
async fn actions_with_arguments_ask_for_them(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace(cx, dir.path()).await;
    open_palette(cx, &t).await;
    t.type_text(cx, "select cluster");
    assert_eq!(selected(&shown(cx, &t)), "Select Cluster…");
    t.press(cx, "enter");
    let palette = shown(cx, &t);
    assert_eq!(palette.step.as_deref(), Some("Select Cluster…"));
    assert_eq!(palette.argument.as_deref(), Some("cluster"));
    assert_eq!(palette.query, "", "the field is cleared for the argument");
    assert_eq!(labels(&palette), ["kind-alpha", "kind-beta"]);
    t.type_text(cx, "bet");
    assert_eq!(labels(&shown(cx, &t)), ["kind-beta"]);
    t.press(cx, "enter");
    assert!(palette_closed(cx, &t));
    let workspace = t.workspace.clone();
    cx.wait_for(t.window, WAIT, move |_, cx| {
        workspace.read(cx).shown_cluster() == Some("kind-beta")
    })
    .await;

    // Open Kind… lists the kinds the cluster serves.
    t.connect_alpha(cx, crate::ui::support_tests::standard_sections())
        .await;
    open_palette(cx, &t).await;
    t.type_text(cx, "open kind");
    t.press(cx, "enter");
    let palette = shown(cx, &t);
    assert_eq!(palette.step.as_deref(), Some("Open Kind…"));
    assert!(labels(&palette).contains(&"Pods"), "{palette:?}");
    t.type_text(cx, "pods");
    assert_eq!(selected(&shown(cx, &t)), "Pods");
    t.press(cx, "enter");
    assert!(palette_closed(cx, &t));
    t.feed_list(
        cx,
        crate::ui::support_tests::pods(&[("demo", "a", 3), ("demo", "b", 1)]),
    )
    .await;
    let workspace = t.workspace.clone();
    let kind = cx
        .update_window(t.window, |_, window, cx| {
            workspace.update(cx, |ws, cx| ws.view_state(window, cx).list.unwrap().kind)
        })
        .unwrap();
    assert_eq!(kind, "pods");

    // Sort by Column… lists the columns drawn.
    open_palette(cx, &t).await;
    t.type_text(cx, "sort by");
    t.press(cx, "enter");
    let palette = shown(cx, &t);
    assert_eq!(palette.argument.as_deref(), Some("column"));
    assert_eq!(labels(&palette), ["Name", "Namespace", "Restarts"]);
    t.type_text(cx, "rest");
    t.press(cx, "enter");
    assert!(palette_closed(cx, &t));
    let workspace = t.workspace.clone();
    let sort = cx
        .update_window(t.window, |_, window, cx| {
            workspace.update(cx, |ws, cx| ws.view_state(window, cx).list.unwrap().sort)
        })
        .unwrap()
        .expect("sorted");
    assert_eq!(sort.column, "Restarts");
    assert!(sort.descending);
}

#[gpui_kit::test]
async fn palette_sets_the_requested_sort_direction(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace(cx, dir.path()).await;
    t.open_pods(cx, &[("demo", "api", 0), ("demo", "web", 3)])
        .await;
    let list = t.list(cx).unwrap();

    for (query, label, descending, names) in [
        (
            "sort asc",
            "Sort by Column, Ascending…",
            false,
            ["api", "web"],
        ),
        (
            "sort desc",
            "Sort by Column, Descending…",
            true,
            ["web", "api"],
        ),
        (
            "sort desc",
            "Sort by Column, Descending…",
            true,
            ["web", "api"],
        ),
    ] {
        open_palette(cx, &t).await;
        t.type_text(cx, query);
        assert_eq!(selected(&shown(cx, &t)), label);
        t.press(cx, "enter");
        let palette = shown(cx, &t);
        assert_eq!(palette.argument.as_deref(), Some("column"));
        assert_eq!(labels(&palette), ["Name", "Namespace", "Restarts"]);
        t.type_text(cx, "rest");
        t.press(cx, "enter");
        assert!(palette_closed(cx, &t));
        let list = list.clone();
        cx.wait_for(t.window, WAIT, move |_, cx| {
            let shown = list.read(cx).view_state();
            shown
                .sort
                .is_some_and(|sort| sort.column == "Restarts" && sort.descending == descending)
                && shown.rows.iter().map(|r| r.name.as_str()).eq(names)
        })
        .await;
    }
}

// covers UP-45 (#29): Open Logs by Label Selector… asks for a namespace (one may be typed that
// is not listed), then for the selector as text, and opens the tab in the dock.
#[gpui_kit::test]
async fn selector_logs_take_typed_arguments(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace(cx, dir.path()).await;
    t.connect_alpha(cx, crate::ui::support_tests::standard_sections())
        .await;
    open_palette(cx, &t).await;
    t.type_text(cx, "label selector");
    assert_eq!(selected(&shown(cx, &t)), "Open Logs by Label Selector…");
    t.press(cx, "enter");
    let palette = shown(cx, &t);
    assert_eq!(palette.argument.as_deref(), Some("namespace"));
    t.type_text(cx, "demo");
    let palette = shown(cx, &t);
    let typed = &palette.rows[0];
    assert_eq!(typed.label, "“demo”");
    assert_eq!(typed.detail.as_deref(), Some("typed"));
    t.press(cx, "enter");
    let palette = shown(cx, &t);
    assert_eq!(palette.argument.as_deref(), Some("selector"));
    assert_eq!(palette.action.as_deref(), Some("logs::OpenSelectorLogs"));
    // The heading keeps what was picked.
    assert_eq!(
        palette.step.as_deref(),
        Some("Open Logs by Label Selector… · demo")
    );
    // Enter with nothing typed says what to type, and keeps the step.
    t.press(cx, "enter");
    let palette = shown(cx, &t);
    assert!(
        palette
            .error
            .as_deref()
            .is_some_and(|e| e.contains("label selector")),
        "{palette:?}"
    );
    assert_eq!(palette.argument.as_deref(), Some("selector"));
    t.type_text(cx, "app=web,tier!=db");
    t.press(cx, "enter");
    assert!(palette_closed(cx, &t));
    let dock = t.workspace.read_with(cx, |ws, _| ws.dock_view());
    assert_eq!(dock.read_with(cx, |d, _| d.tab_count()), 1);
}

// covers UP-30: a refused action keeps the palette open, saying why (the guard's reason).
#[gpui_kit::test]
async fn a_refusal_stays_in_the_palette(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace(cx, dir.path()).await;
    open_palette(cx, &t).await;
    t.type_text(cx, "stop trusting cluster");
    t.press(cx, "enter");
    t.type_text(cx, "kind-alpha");
    t.press(cx, "enter");
    let palette = shown(cx, &t);
    assert_eq!(palette.error.as_deref(), Some("The cluster is not trusted"));
    assert_eq!(palette.footer.as_deref(), palette.error.as_deref());
    assert_eq!(palette.step.as_deref(), Some("Stop Trusting Cluster…"));
    // Typing again clears it.
    t.type_text(cx, "x");
    assert_eq!(shown(cx, &t).error, None);
}

// covers UP-30: recently run actions come first, latest first.
#[gpui_kit::test]
async fn recent_actions_come_first(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace(cx, dir.path()).await;
    t.open_pods(cx, &[("demo", "api", 0)]).await;
    for query in ["show all namespaces", "focus filter"] {
        // Back to the list, so both are available.
        let list = t.list(cx).unwrap();
        let focus = list.read_with(cx, |l, _| l.focus_handle().clone());
        cx.update_window(t.window, |_, window, cx| window.focus(&focus, cx))
            .unwrap();
        open_palette(cx, &t).await;
        t.type_text(cx, query);
        t.press(cx, "enter");
        assert!(palette_closed(cx, &t), "{query}");
    }
    open_palette(cx, &t).await;
    let palette = shown(cx, &t);
    assert_eq!(
        labels(&palette)[..2],
        ["Focus Filter", "Show All Namespaces"]
    );
    // With a query, a recent action that matches comes before the others that match.
    t.type_text(cx, "s");
    assert_eq!(selected(&shown(cx, &t)), "Show All Namespaces");
}

// About Flint (the app menu's first item, and in the palette) says the version, with only OK.
#[gpui_kit::test]
async fn about_flint_says_the_version(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace(cx, dir.path()).await;
    t.dispatch(cx, "flint::About", Value::Null).unwrap();
    cx.wait_for(t.window, WAIT, |window, cx| window.has_active_dialog(cx))
        .await;
    let workspace = t.workspace.clone();
    let dialog = cx
        .update_window(t.window, |_, window, cx| {
            window.render_frame(cx);
            workspace.update(cx, |ws, cx| ws.view_state(window, cx).dialog)
        })
        .unwrap()
        .expect("the dialog is open");
    assert_eq!(dialog.title, "Flint");
    assert!(
        dialog.text.contains(env!("CARGO_PKG_VERSION")),
        "{}",
        dialog.text
    );
    assert_eq!(dialog.buttons, ["OK"]);
    t.dispatch(cx, "ui::Confirm", Value::Null).unwrap();
    cx.wait_for(t.window, WAIT, |window, cx| !window.has_active_dialog(cx))
        .await;
}

// The Edit menu's actions act on the focused text field, from the palette too: Select All then
// Cut empties the list's filter.
#[gpui_kit::test]
async fn edit_actions_reach_the_focused_field(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace(cx, dir.path()).await;
    t.open_pods(cx, &[("demo", "api", 0), ("demo", "web", 0)])
        .await;
    t.press_key_of(cx, "resource_list::FocusFilter");
    t.type_text(cx, "web");
    let list = t.list(cx).unwrap();
    let filtered = list.clone();
    cx.wait_for(t.window, WAIT, move |_, cx| {
        filtered.read(cx).shown().1 == 1
    })
    .await;
    assert!(
        t.available(cx).contains(&"input::SelectAll"),
        "a focused field handles it"
    );
    open_palette(cx, &t).await;
    t.type_text(cx, "select all");
    assert_eq!(selected(&shown(cx, &t)), "Select All");
    t.press(cx, "enter");
    assert_eq!(state(cx, &t).1, Focus::ListFilter);
    t.dispatch(cx, "input::Cut", Value::Null).unwrap();
    cx.wait_for(t.window, WAIT, move |_, cx| list.read(cx).shown().1 == 2)
        .await;
    // Without a focused field, nothing handles them.
    t.focus_workspace(cx);
    assert_eq!(
        t.dispatch(cx, "input::Paste", Value::Null),
        Err(ActionError::NotAvailable("input::Paste".into()))
    );
}

// The palette is released once closed, its field included.
#[gpui_kit::test]
async fn a_closed_palette_is_released(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace(cx, dir.path()).await;
    let palette = open_palette(cx, &t).await;
    let query = palette.read_with(cx, |p, _| p.query.clone());
    let (palette, query) = (weaken(palette), weaken(query));
    t.press(cx, "escape");
    assert!(palette_closed(cx, &t));
    cx.run_until_parked();
    palette.assert_released();
    query.assert_released();
}

#[test]
fn arguments_are_parsed_by_kind() {
    assert_eq!(
        arg_value(ArgKind::Text, " app=web ", true),
        Ok(json!("app=web"))
    );
    assert_eq!(arg_value(ArgKind::Number, "240", true), Ok(json!(240)));
    assert_eq!(arg_value(ArgKind::Number, "1.5", true), Ok(json!(1.5)));
    assert!(arg_value(ArgKind::Number, "wide", true).is_err());
    assert_eq!(arg_value(ArgKind::Bool, "Yes", true), Ok(json!(true)));
    assert_eq!(arg_value(ArgKind::Bool, "false", true), Ok(json!(false)));
    assert!(arg_value(ArgKind::Bool, "maybe", true).is_err());
    assert_eq!(
        arg_value(ArgKind::List, "a, b,,c", true),
        Ok(json!(["a", "b", "c"]))
    );
    assert!(arg_value(ArgKind::Namespace, "  ", true).is_err());
    // A value picked from a list is taken as it is: a context may be named "prod ".
    assert_eq!(
        arg_value(ArgKind::Cluster, "prod ", false),
        Ok(json!("prod "))
    );
    assert_eq!(arg_value(ArgKind::Text, " a ", false), Ok(json!(" a ")));
}

#[test]
fn refusals_read_as_sentences() {
    assert_eq!(
        refusal(&ActionError::Rejected {
            action: "workspace::OpenView".into(),
            reason: "no such kind".into()
        }),
        "No such kind"
    );
    assert_eq!(
        refusal(&ActionError::NotAvailable("detail::Close".into())),
        "Not available here any more"
    );
}

#[test]
fn choices_name_their_values() {
    let plain = Choice::plain("demo");
    assert_eq!(
        (plain.value.as_str(), plain.label.as_str()),
        ("demo", "demo")
    );
    assert_ne!(
        ArgInput::Text,
        ArgInput::Choices {
            items: vec![plain],
            free: true,
            covers: None,
        }
    );
}

#[test]
fn every_palette_action_is_bound() {
    crate::ui::registry::tests::assert_binds_scope(
        crate::ui::registry::Scope::Palette,
        CommandPalette::bind_actions,
    );
}

// The standard macOS menus (#29): every item a registered action, the palette in View.
#[gpui_kit::test]
async fn the_menus_hold_the_standard_items(cx: &mut TestAppContext) {
    use gpui_kit::OwnedMenuItem;
    let dir = tempfile::tempdir().unwrap();
    let _t = open_workspace(cx, dir.path()).await;
    let menus = cx.update(|cx| cx.get_menus()).unwrap();
    let items = |name: &str| -> Vec<String> {
        let menu = menus.iter().find(|m| m.name == name).unwrap();
        menu.items
            .iter()
            .filter_map(|item| match item {
                OwnedMenuItem::Action {
                    name,
                    action,
                    disabled,
                    ..
                } => {
                    assert!(
                        registry::spec_of(&**action).is_some()
                            || (*disabled
                                && action.as_any().is::<crate::ui::app_menus::Unavailable>()),
                        "{name}"
                    );
                    Some(name.to_string())
                }
                OwnedMenuItem::Submenu(menu) => Some(menu.name.to_string()),
                _ => None,
            })
            .collect()
    };
    let names: Vec<String> = menus.iter().map(|m| m.name.to_string()).collect();
    assert_eq!(
        names,
        [
            "Flint", "File", "Edit", "View", "Cluster", "Resource", "Window", "Help"
        ]
    );
    assert_eq!(
        items("Flint"),
        [
            "About Flint",
            "Settings…",
            "Hide Flint",
            "Hide Others",
            "Show All",
            "Quit Flint"
        ]
    );
    assert_eq!(
        items("Edit"),
        ["Undo", "Redo", "Cut", "Copy", "Paste", "Select All"]
    );
    assert_eq!(
        items("View"),
        [
            "Show Command Palette",
            "Go to Resource",
            "Go to Cluster",
            "Go Back",
            "Go Forward",
            "Show Alerts",
            "Appearance",
            "Bigger Text",
            "Smaller Text",
            "Actual Size",
            "Hide Cluster Sidebar",
            "Hide Navigation Pane",
            "Show Dock",
            "Maximize Dock"
        ]
    );
}

// File, Cluster and Resource (#781): the Resource items follow the selection, as the palette does.
#[gpui_kit::test]
async fn the_resource_menu_is_disabled_without_a_selection(cx: &mut TestAppContext) {
    use gpui_kit::OwnedMenuItem;
    let dir = tempfile::tempdir().unwrap();
    let _t = open_workspace(cx, dir.path()).await;
    cx.run_until_parked();
    let menus = cx.update(|cx| cx.get_menus()).unwrap();
    let resource = menus.iter().find(|m| m.name == "Resource").unwrap();
    let delete = resource
        .items
        .iter()
        .find_map(|item| match item {
            OwnedMenuItem::Action { name, disabled, .. }
                if *name == registry::label::<registry::DeleteObject>() =>
            {
                Some(*disabled)
            }
            _ => None,
        })
        .unwrap();
    assert!(delete, "Delete is disabled with nothing selected");
}

/// The palette as it shows `query`, opened for it and closed again.
async fn showing(cx: &mut TestAppContext, t: &TestWorkspace, query: &str) -> PaletteState {
    open_palette(cx, t).await;
    t.type_text(cx, query);
    let palette = shown(cx, t);
    t.press(cx, "escape");
    palette
}

/// The selected row's label, if a row is selected.
fn preselected(state: &PaletteState) -> Option<&str> {
    state.selected.map(|at| state.rows[at].label.as_str())
}

// covers UP-42: Quit chosen in the palette quits at once; only the shortcut asks for a second press.
#[gpui_kit::test]
async fn quit_from_the_palette_needs_no_second_press(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace(cx, dir.path()).await;
    open_palette(cx, &t).await;
    t.type_text(cx, "quit flint");
    t.press(cx, "enter");
    let quits = cx.update(|cx| {
        cx.try_global::<crate::ui::closing::Quits>()
            .map_or(0, |q| q.0)
    });
    assert_eq!(quits, 1);
    assert!(t.find(cx, "quit-again").is_none());
}

// covers UP-30 (#407): opening the palette and pressing Enter never quits or closes the window.
// They rank last until the query clearly names them; a short or scattered match that lists only
// them selects nothing until an arrow key picks one.
#[gpui_kit::test]
async fn never_preselects_quit_or_close_window(cx: &mut TestAppContext) {
    const ENDING: [&str; 2] = ["Quit Flint", "Close Window"];
    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace(cx, dir.path()).await;
    open_palette(cx, &t).await;
    let palette = shown(cx, &t);
    assert!(!ENDING.contains(&selected(&palette)), "{palette:?}");
    let all = labels(&palette);
    assert_eq!(all.len(), palette.total, "every row is reported");
    let mut last_two = all[all.len() - 2..].to_vec();
    last_two.sort_unstable();
    assert_eq!(last_two, ["Close Window", "Quit Flint"], "{all:?}");
    t.press(cx, "escape");

    // Short or scattered: not selected. "flint" is only a later word of Quit Flint, so About
    // Flint comes first.
    for query in ["q", "qt", "qtf", "qu", "flint"] {
        let palette = showing(cx, &t, query).await;
        let first = preselected(&palette);
        assert!(
            !first.is_some_and(|l| ENDING.contains(&l)),
            "{query}: {palette:?}"
        );
    }
    // Clearly named: selected, so Enter runs it.
    for (query, label) in [
        ("qui", "Quit Flint"),
        ("quit", "Quit Flint"),
        ("quit flint", "Quit Flint"),
        ("close w", "Close Window"),
    ] {
        let palette = showing(cx, &t, query).await;
        assert_eq!(preselected(&palette), Some(label), "{query}: {palette:?}");
    }

    // A scattered match listing only Quit: Enter runs nothing until an arrow key selects it.
    open_palette(cx, &t).await;
    t.type_text(cx, "qf");
    let palette = shown(cx, &t);
    assert_eq!(labels(&palette), ["Quit Flint"]);
    assert_eq!(palette.selected, None, "{palette:?}");
    t.press(cx, "enter");
    assert_eq!(shown(cx, &t).query, "qf", "Enter ran nothing");
    t.press(cx, "down");
    assert_eq!(selected(&shown(cx, &t)), "Quit Flint");
    t.press(cx, "escape");
}

#[test]
fn empty_query_puts_selected_object_actions_before_global_actions() {
    use super::{Candidate, Entry, Row, action_rows};

    let (entries, candidates): (Vec<_>, Vec<_>) = [
        ("flint::AppearanceSystem", Some(0)),
        ("detail::Close", None),
        ("detail::OpenLogs", None),
        ("detail::OpenShell", Some(1)),
        ("workspace::DeleteObject", None),
        ("workspace::ScaleObject", None),
    ]
    .into_iter()
    .map(|(name, recent)| {
        let spec = registry::find(name).unwrap();
        (
            Entry {
                spec,
                shortcut: None,
            },
            Candidate {
                label: spec.label.into(),
                alt: None,
                recent,
                last: false,
            },
        )
    })
    .unzip();
    let listed = |query| {
        action_rows(query, &entries, &candidates)
            .into_iter()
            .map(|row| match row {
                Row::Action { entry, .. } => entries[entry].spec.label,
                _ => unreachable!(),
            })
            .collect::<Vec<_>>()
    };
    assert_eq!(
        listed(""),
        [
            "Open Shell",
            "Open Logs",
            "Delete Selected Object",
            "Scale Selected Workload",
            "Close Detail",
            "Use System Appearance"
        ]
    );
    assert_eq!(listed("  "), listed(""));
    assert_eq!(listed("appearance"), ["Use System Appearance"]);
}

/// A pod `name` in `demo` with containers `app` and `sidecar`, selected and shown in the detail
/// pane.
async fn show_pod(cx: &mut TestAppContext, t: &TestWorkspace, name: &str) {
    t.dispatch(
        cx,
        "resource_list::SelectRow",
        json!({"namespace": "demo", "name": name}),
    )
    .unwrap();
    let detail = t.detail(cx).expect("the detail pane is open");
    let pod = flint_core::ObjectDetail {
        object: json!({
            "apiVersion": "v1",
            "kind": "Pod",
            "metadata": {"name": name, "namespace": "demo", "uid": format!("uid-{name}")},
            "spec": {"containers": [{"name": "app"}, {"name": "sidecar"}]},
            "status": {"containerStatuses": [
                {"name": "app", "restartCount": 0},
                {"name": "sidecar", "restartCount": 0}
            ]}
        }),
        yaml: String::new(),
        managed_fields: None,
        events: Vec::new(),
        events_truncated: false,
        events_error: None,
    };
    cx.update_window(t.window, |_, window, cx| {
        detail.update(cx, |d, cx| d.show_fetched(pod, window, cx))
    })
    .unwrap();
    cx.run_until_parked();
}

// covers UP-30: a container argument lists the shown pod's containers.
#[gpui_kit::test]
async fn the_container_step_lists_the_pods_containers(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace(cx, dir.path()).await;
    t.open_pods(cx, &[("demo", "web", 0)]).await;
    show_pod(cx, &t, "web").await;
    open_palette(cx, &t).await;
    t.type_text(cx, "open container logs");
    assert_eq!(selected(&shown(cx, &t)), "Open Container Logs…");
    t.press(cx, "enter");
    let palette = shown(cx, &t);
    assert_eq!(palette.argument.as_deref(), Some("container"));
    assert_eq!(labels(&palette), ["app", "sidecar"]);
    t.type_text(cx, "side");
    t.press(cx, "enter");
    assert!(palette_closed(cx, &t));
    let dock = t.workspace.read_with(cx, |ws, _| ws.dock_view());
    let titles: Vec<String> = dock.read_with(cx, |dock, cx| {
        dock.tab_ids()
            .into_iter()
            .map(|id| dock.tab(id).unwrap().item(cx).tab_title().to_string())
            .collect()
    });
    assert_eq!(titles, ["web · sidecar"]);
}

// covers UP-30: Esc, or Backspace in the empty field, goes back a step and keeps the earlier
// picks; back at the actions, the query that found the action is there again.
#[gpui_kit::test]
async fn esc_and_backspace_go_back_a_step(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace(cx, dir.path()).await;
    t.connect_alpha(cx, crate::ui::support_tests::standard_sections())
        .await;
    open_palette(cx, &t).await;
    t.type_text(cx, "label selector");
    t.press(cx, "enter");
    t.type_text(cx, "demo");
    t.press(cx, "enter");
    assert_eq!(shown(cx, &t).argument.as_deref(), Some("selector"));
    // Esc: back to the namespace, the pick undone.
    t.press(cx, "escape");
    let palette = shown(cx, &t);
    assert_eq!(palette.argument.as_deref(), Some("namespace"));
    assert_eq!(
        palette.step.as_deref(),
        Some("Open Logs by Label Selector…")
    );
    assert_eq!(palette.query, "");
    // Forward again, then Backspace in the empty selector field goes back too.
    t.type_text(cx, "prod");
    t.press(cx, "enter");
    t.type_text(cx, "a");
    t.press(cx, "backspace");
    let palette = shown(cx, &t);
    assert_eq!(palette.query, "", "the first Backspace deletes, as usual");
    assert_eq!(palette.argument.as_deref(), Some("selector"));
    t.press(cx, "backspace");
    assert_eq!(shown(cx, &t).argument.as_deref(), Some("namespace"));
    t.press(cx, "backspace");
    let palette = shown(cx, &t);
    assert_eq!(palette.step, None, "back at the actions");
    assert_eq!(palette.query, "label selector");
    assert_eq!(selected(&palette), "Open Logs by Label Selector…");
    // At the actions, Esc closes.
    t.press(cx, "escape");
    assert!(palette_closed(cx, &t));
}

// covers UP-30: when the text typed is not one of the values listed, it follows the listed
// matches, so Enter on "kube" takes "kube-system"; with no match it is the only row.
#[gpui_kit::test]
async fn typed_text_comes_before_listed_values(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace(cx, dir.path()).await;
    t.connect_alpha(cx, crate::ui::support_tests::standard_sections())
        .await;
    t.workspace.update(cx, |ws, _| {
        ws.set_namespaces_for_tests(vec!["demo".into(), "kube-system".into()])
    });
    open_palette(cx, &t).await;
    t.type_text(cx, "add namespace");
    t.press(cx, "enter");
    assert_eq!(labels(&shown(cx, &t)), ["demo", "kube-system"]);
    t.type_text(cx, "kube");
    let palette = shown(cx, &t);
    assert_eq!(labels(&palette), ["kube-system", "“kube”"]);
    assert_eq!(palette.selected, Some(0));
    t.type_text(cx, "zz");
    assert_eq!(labels(&shown(cx, &t)), ["“kubezz”"]);
    t.press(cx, "backspace");
    t.press(cx, "backspace");
    t.press(cx, "enter");
    assert!(palette_closed(cx, &t));
    let filter = t
        .workspace
        .read_with(cx, |ws, _| ws.namespace_filter_of(&"kind-alpha".into()));
    assert_eq!(filter, ["kube-system"]);
}

// covers UP-30: a pick list with nothing in it says so, and Enter does nothing.
#[gpui_kit::test]
async fn an_empty_pick_list_says_so(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace(cx, dir.path()).await;
    // Alpha never answers, so discovery never finishes: no kinds yet.
    t.activate(cx, "kind-alpha").await;
    open_palette(cx, &t).await;
    t.type_text(cx, "open kind");
    t.press(cx, "enter");
    let palette = shown(cx, &t);
    assert!(palette.rows.is_empty());
    assert_eq!(
        palette.footer.as_deref(),
        Some("No kinds (discovery has not finished)")
    );
    t.press(cx, "enter");
    let palette = shown(cx, &t);
    assert_eq!(palette.error, None);
    assert_eq!(palette.argument.as_deref(), Some("kind"));
    // With some listed, a query that matches none says so.
    t.press(cx, "escape");
    t.press(cx, "escape");
    assert!(palette_closed(cx, &t));
    open_palette(cx, &t).await;
    t.type_text(cx, "select cluster");
    t.press(cx, "enter");
    t.type_text(cx, "zzz");
    assert_eq!(shown(cx, &t).footer.as_deref(), Some("Nothing matches"));
}

/// Makes the focus the open palette came from one that is no longer drawn, as when the view
/// that had it closes behind the palette.
fn strand_palette(cx: &mut TestAppContext, t: &TestWorkspace) {
    let palette = palette(cx, t).expect("the palette is open");
    palette.update(cx, |p, cx| p.previous = cx.focus_handle());
}

// covers UP-30: when the focus it came from is no longer drawn, the palette runs actions from
// the workspace instead: a workspace action and an App one both work.
#[gpui_kit::test]
async fn a_stale_focus_behind_the_palette_does_not_strand_it(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace(cx, dir.path()).await;
    let (_, _shell) = crate::ui::support_tests::open_fake_shell(cx, &t);
    open_palette(cx, &t).await;
    strand_palette(cx, &t);

    // A workspace action.
    t.type_text(cx, "toggle dock");
    t.press(cx, "enter");
    assert!(palette_closed(cx, &t));
    let dock = t.workspace.read_with(cx, |ws, _| ws.dock_view());
    assert!(!dock.read_with(cx, |d, _| d.is_visible()), "the dock hid");
    assert_eq!(state(cx, &t).1, Focus::Workspace);

    // An App one: Quit asks first, since a shell runs.
    open_palette(cx, &t).await;
    strand_palette(cx, &t);
    t.type_text(cx, "quit flint");
    t.press(cx, "enter");
    assert!(palette_closed(cx, &t));
    cx.wait_for(t.window, WAIT, |window, cx| window.has_active_dialog(cx))
        .await;
    t.dispatch(cx, "ui::Cancel", Value::Null).unwrap();
}

// An open context menu or drop-down is dismissed as the palette opens, so it neither stays
// drawn over the palette nor takes a click meant for it; focus goes back to where the menu
// came from, which is where the palette's actions run.
#[gpui_kit::test]
async fn opening_the_palette_dismisses_an_open_menu(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace(cx, dir.path()).await;
    let (_, _shell) = crate::ui::support_tests::open_fake_shell(cx, &t);
    t.dispatch(cx, "dock::ShowTabList", Value::Null).unwrap();
    assert_eq!(state(cx, &t).1, Focus::Menu);
    open_palette(cx, &t).await;
    let workspace = t.workspace.clone();
    let menu = cx
        .update_window(t.window, |_, window, cx| {
            window.render_frame(cx);
            workspace.update(cx, |ws, cx| ws.view_state(window, cx).menu)
        })
        .unwrap();
    assert!(menu.is_none(), "{menu:?}");
    let dock = t.workspace.read_with(cx, |ws, _| ws.dock_view());
    assert!(dock.read_with(cx, |d, _| d.tab_menu_for_tests()).is_none());
    assert_eq!(state(cx, &t).1, Focus::Palette);
    // This menu keeps focus as it closes, so the palette runs from the workspace: nothing of
    // the closed menu's (its Confirm and Cancel) is listed.
    let all = labels(&shown(cx, &t))
        .iter()
        .map(|l| l.to_string())
        .collect::<Vec<_>>();
    assert!(
        !all.iter().any(|l| l == "Confirm" || l == "Cancel"),
        "{all:?}"
    );
    assert!(all.iter().any(|l| l == "Toggle Dock"), "{all:?}");
    t.press(cx, "escape");
    assert!(palette_closed(cx, &t));
    assert_eq!(state(cx, &t).1, Focus::Workspace);
}

// covers UP-30: the window going to the background (Cmd-Tab) keeps the palette open, as a
// dialog stays; Esc then closes it and gives focus back.
#[gpui_kit::test]
async fn the_palette_stays_open_while_the_window_is_inactive(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace(cx, dir.path()).await;
    t.open_pods(cx, &[("demo", "api", 0)]).await;
    let list = t.list(cx).unwrap();
    let list_focus = list.read_with(cx, |l, _| l.focus_handle().clone());
    cx.update_window(t.window, |_, window, cx| window.focus(&list_focus, cx))
        .unwrap();
    let active = |cx: &mut TestAppContext| {
        cx.update_window(t.window, |_, window, cx| {
            window.render_frame(cx);
            window.is_window_active()
        })
        .unwrap()
    };
    cx.update_window(t.window, |_, window, _| window.activate_window())
        .unwrap();
    cx.run_until_parked();
    assert!(active(cx));
    open_palette(cx, &t).await;
    t.type_text(cx, "focus");
    gpui_kit::VisualTestContext::from_window(t.window, cx).deactivate_window();
    assert!(!active(cx), "the window went to the background");
    cx.run_until_parked();
    assert!(palette(cx, &t).is_some(), "still open in the background");
    cx.update_window(t.window, |_, window, _| window.activate_window())
        .unwrap();
    cx.update_window(t.window, |_, window, cx| window.render_frame(cx))
        .unwrap();
    cx.run_until_parked();
    let (palette, focus) = state(cx, &t);
    assert_eq!(palette.expect("still open").query, "focus");
    assert_eq!(focus, Focus::Palette);
    t.press(cx, "escape");
    assert!(palette_closed(cx, &t));
    assert!(list_focus_is_focused(cx, &t, &list_focus));
}

// Edit > Copy and Paste act in a shell tab (its own copy and paste), and the palette lists
// them there; Cut and Select All are not.
#[gpui_kit::test]
async fn edit_copy_and_paste_work_in_a_shell_tab(cx: &mut TestAppContext) {
    use gpui_kit::ClipboardItem;
    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace(cx, dir.path()).await;
    let (_, mut shell) = crate::ui::support_tests::open_fake_shell(cx, &t);
    assert_eq!(state(cx, &t).1, Focus::Shell);
    open_palette(cx, &t).await;
    let all = labels(&shown(cx, &t))
        .iter()
        .map(|l| l.to_string())
        .collect::<Vec<_>>();
    assert!(all.iter().any(|l| l == "Copy"), "{all:?}");
    assert!(all.iter().any(|l| l == "Paste"), "{all:?}");
    assert!(
        !all.iter().any(|l| l == "Cut" || l == "Select All"),
        "{all:?}"
    );
    // Not a second Cmd-C next to Copy Terminal Selection: Copy's key is a text field's.
    let copy = shown(cx, &t)
        .rows
        .into_iter()
        .find(|r| r.label == "Copy")
        .unwrap();
    assert_eq!(copy.shortcut, None);
    t.press(cx, "escape");

    cx.write_to_clipboard(ClipboardItem::new_string("echo one".into()));
    shell.clear_written();
    t.dispatch(cx, "input::Paste", Value::Null).unwrap();
    shell.pump();
    assert_eq!(shell.written(), b"echo one");
}

/// Opens the palette's argument step of the action found by `query`.
async fn ask(cx: &mut TestAppContext, t: &TestWorkspace, query: &str) -> PaletteState {
    open_palette(cx, t).await;
    t.type_text(cx, query);
    t.press(cx, "enter");
    let palette = shown(cx, t);
    assert!(palette.argument.is_some(), "{query}: {palette:?}");
    palette
}

// A listed value equal to the text typed, ignoring case, comes first and is selected.
#[gpui_kit::test]
async fn an_exact_match_comes_first(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace(cx, dir.path()).await;
    t.connect_alpha(cx, crate::ui::support_tests::standard_sections())
        .await;
    t.workspace.update(cx, |ws, _| {
        ws.set_namespaces_for_tests(vec!["a-bc".into(), "abc".into()])
    });
    ask(cx, &t, "add namespace").await;
    t.type_text(cx, "ABC");
    let palette = shown(cx, &t);
    assert_eq!(
        labels(&palette),
        ["abc", "a-bc"],
        "no typed row: it is listed"
    );
    assert_eq!(palette.selected, Some(0));
    t.press(cx, "enter");
    assert!(palette_closed(cx, &t));
    let filter = t
        .workspace
        .read_with(cx, |ws, _| ws.namespace_filter_of(&"kind-alpha".into()));
    assert_eq!(filter, ["abc"]);
}

// A click on an action that takes arguments leaves focus in the field for the next step.
#[gpui_kit::test]
async fn a_click_keeps_typing_in_the_field(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace(cx, dir.path()).await;
    open_palette(cx, &t).await;
    t.type_text(cx, "select cluster");
    assert_eq!(selected(&shown(cx, &t)), "Select Cluster…");
    t.click(cx, ("palette-row", 0usize));
    let (palette, focus) = state(cx, &t);
    assert_eq!(palette.unwrap().argument.as_deref(), Some("cluster"));
    assert_eq!(focus, Focus::Palette);
    t.type_text(cx, "bet");
    assert_eq!(labels(&shown(cx, &t)), ["kind-beta"]);
}

// A refusal at the last step keeps the earlier picks, so Enter again retries with them.
#[gpui_kit::test]
async fn a_refusal_keeps_the_earlier_picks(cx: &mut TestAppContext) {
    use flint_core::{ConnectionState, Event, ServerVersion};
    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace(cx, dir.path()).await;
    t.connect_alpha(cx, crate::ui::support_tests::standard_sections())
        .await;
    ask(cx, &t, "label selector").await;
    t.type_text(cx, "demo");
    t.press(cx, "enter");
    t.type_text(cx, "app=web");
    // Alpha disconnects before Enter: logs cannot open there now.
    t.feed(
        cx,
        Event::ConnectionChanged {
            cluster: "kind-alpha".into(),
            state: ConnectionState::Disconnected,
        },
    );
    t.press(cx, "enter");
    let palette = shown(cx, &t);
    assert_eq!(
        palette.error.as_deref(),
        Some("Not available here any more")
    );
    assert_eq!(
        palette.step.as_deref(),
        Some("Open Logs by Label Selector… · demo")
    );
    t.feed(
        cx,
        Event::ConnectionChanged {
            cluster: "kind-alpha".into(),
            state: ConnectionState::Connected(ServerVersion {
                git_version: "v1.33.1".into(),
                platform: "linux/arm64".into(),
            }),
        },
    );
    t.type_text(cx, "");
    t.press(cx, "enter");
    assert!(palette_closed(cx, &t));
    let dock = t.workspace.read_with(cx, |ws, _| ws.dock_view());
    assert_eq!(dock.read_with(cx, |d, _| d.tab_count()), 1);
}

/// Shows pod `web` with an init container, `app` running and `sidecar` waiting.
async fn show_pod_with_init(cx: &mut TestAppContext, t: &TestWorkspace) {
    t.dispatch(
        cx,
        "resource_list::SelectRow",
        json!({"namespace": "demo", "name": "web"}),
    )
    .unwrap();
    let detail = t.detail(cx).expect("the detail pane is open");
    let pod = flint_core::ObjectDetail {
        object: json!({
            "apiVersion": "v1",
            "kind": "Pod",
            "metadata": {"name": "web", "namespace": "demo", "uid": "uid-web"},
            "spec": {
                "initContainers": [{"name": "setup"}],
                "containers": [{"name": "app"}, {"name": "sidecar"}]
            },
            "status": {
                "initContainerStatuses": [
                    {"name": "setup", "restartCount": 0, "state": {"terminated": {"exitCode": 0}}}
                ],
                "containerStatuses": [
                    {"name": "app", "restartCount": 0, "state": {"running": {}}},
                    {"name": "sidecar", "restartCount": 2,
                     "state": {"waiting": {"reason": "CrashLoopBackOff"}}}
                ]
            }
        }),
        yaml: String::new(),
        managed_fields: None,
        events: Vec::new(),
        events_truncated: false,
        events_error: None,
    };
    cx.update_window(t.window, |_, window, cx| {
        detail.update(cx, |d, cx| d.show_fetched(pod, window, cx))
    })
    .unwrap();
    cx.run_until_parked();
}

// Open Container Shell… offers only the running app containers a shell can open in; Open
// Container Logs… every container, init ones included.
#[gpui_kit::test]
async fn shells_offer_only_running_app_containers(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace(cx, dir.path()).await;
    t.open_pods(cx, &[("demo", "web", 0)]).await;
    show_pod_with_init(cx, &t).await;
    let palette = ask(cx, &t, "open container shell").await;
    assert_eq!(labels(&palette), ["app"]);
    assert_eq!(palette.rows[0].detail.as_deref(), Some("default"));
    t.press(cx, "escape");
    t.press(cx, "escape");
    let palette = ask(cx, &t, "open container logs").await;
    let all = labels(&palette);
    assert!(
        all.contains(&"setup") && all.contains(&"sidecar"),
        "{all:?}"
    );
}

// A value picked from the list is used as it is, spaces included.
#[gpui_kit::test]
async fn a_picked_value_is_not_trimmed(cx: &mut TestAppContext) {
    use crate::ui::support_tests::{kubeconfig_yaml, open_workspace_with};
    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace_with(cx, dir.path(), |dir, servers| {
        let kubeconfig = dir.join("kubeconfig");
        std::fs::write(
            &kubeconfig,
            kubeconfig_yaml(&[("prod ", &servers.silent), ("prod", &servers.refused)]),
        )
        .unwrap();
        vec![kubeconfig]
    })
    .await;
    ask(cx, &t, "select cluster").await;
    let palette = shown(cx, &t);
    let ix = palette
        .rows
        .iter()
        .position(|r| r.label == "prod " || r.detail.as_deref() == Some("prod "))
        .expect("prod  is listed");
    t.click(cx, ("palette-row", ix));
    let workspace = t.workspace.clone();
    cx.wait_for(t.window, WAIT, move |_, cx| {
        workspace.read(cx).shown_cluster() == Some("prod ")
    })
    .await;
}

/// Opens pods `pod-00` to `pod-29`, so list rows lie under the palette and below it.
async fn open_many_pods(cx: &mut TestAppContext, t: &TestWorkspace) {
    let names: Vec<String> = (0..30).map(|i| format!("pod-{i:02}")).collect();
    let rows: Vec<(&str, &str, i64)> = names.iter().map(|n| ("demo", n.as_str(), 0)).collect();
    t.open_pods(cx, &rows).await;
}

// The panel is as tall as its content, and pointer events stop at it: a click on it reaches
// no row behind it and keeps focus in the field; a click on a row below it is outside, and
// closes it, also while it asks for an argument.
#[gpui_kit::test]
async fn the_panel_takes_its_own_clicks_only(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace(cx, dir.path()).await;
    open_many_pods(cx, &t).await;
    open_palette(cx, &t).await;
    let panel = t.find(cx, "command-palette").expect("drawn").bounds();
    let height = cx
        .update_window(t.window, |_, window, _| window.viewport_size().height)
        .unwrap();
    assert!(
        panel.bottom() < height - gpui_kit::px(100.),
        "{panel:?} in a window {height:?} tall"
    );
    // The footer lies over the list's rows.
    t.click(cx, "palette-footer");
    assert_eq!(t.selected(cx), None, "the click stayed in the panel");
    assert!(palette(cx, &t).is_some());

    // During an argument step, a click on a row below the panel closes it, rather than going
    // back a step.
    assert_eq!(state(cx, &t).1, Focus::Palette);
    t.type_text(cx, "select cluster");
    t.press(cx, "enter");
    assert!(shown(cx, &t).argument.is_some());
    // The row before the last one drawn (which the window may clip), whatever the row height.
    let row = |i: usize| gpui_kit::SharedString::from(format!("row-uid-pod-{i:02}"));
    let last = (1..30)
        .rev()
        .find(|&i| t.find(cx, row(i)).is_some())
        .expect("a row is drawn");
    let below = t.find(cx, row(last - 1)).expect("drawn").bounds();
    assert!(below.top() > panel.bottom(), "{below:?} under {panel:?}");
    t.click(cx, row(last - 1));
    assert!(palette_closed(cx, &t));
}

// The shortcut shown is the one that fires from where the palette came from: in a log tab,
// Cmd-R is Refresh Object while the tab has nothing to reconnect.
#[gpui_kit::test]
async fn shortcuts_are_the_ones_that_fire_there(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace(cx, dir.path()).await;
    t.open_pods(cx, &[("demo", "web", 0)]).await;
    show_pod(cx, &t, "web").await;
    t.dispatch(cx, "detail::OpenLogs", Value::Null).unwrap();
    assert_eq!(state(cx, &t).1, Focus::Log);
    open_palette(cx, &t).await;
    let palette = shown(cx, &t);
    let refresh = palette
        .rows
        .iter()
        .find(|r| r.label == "Refresh Object")
        .expect("listed");
    assert_eq!(
        refresh.shortcut.as_deref(),
        Some(registry::key_hint("secondary-r").as_str())
    );
    assert!(!labels(&palette).contains(&"Reconnect Logs"));
}

// covers UP-30: an exact stored value wins over what is shown for it, case first. With
// contexts `prod` and an EKS ARN shown as `prod`, typing the name picks that context; contexts `ABC` and `abc` each get their own.
#[gpui_kit::test]
async fn exact_stored_values_win(cx: &mut TestAppContext) {
    use crate::ui::support_tests::{kubeconfig_yaml, open_workspace_with};
    const ARN: &str = "arn:aws:eks:eu-west-1:123456789012:cluster/prod";
    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace_with(cx, dir.path(), |dir, servers| {
        let kubeconfig = dir.join("kubeconfig");
        std::fs::write(
            &kubeconfig,
            kubeconfig_yaml(&[
                (ARN, &servers.refused),
                ("prod", &servers.refused),
                ("ABC", &servers.refused),
                ("abc", &servers.refused),
            ]),
        )
        .unwrap();
        vec![kubeconfig]
    })
    .await;
    for (typed, wanted) in [("prod", "prod"), ("abc", "abc"), ("ABC", "ABC")] {
        ask(cx, &t, "select cluster").await;
        t.type_text(cx, typed);
        t.press(cx, "enter");
        assert!(palette_closed(cx, &t), "{typed}");
        let workspace = t.workspace.clone();
        cx.wait_for(t.window, WAIT, move |_, cx| {
            workspace.read(cx).shown_cluster() == Some(wanted)
        })
        .await;
    }
}

// covers UP-30: a context removed and added back at the same URL is a new slot, so the switcher
// does not restore the old selection onto it.
#[test]
fn a_selection_stays_only_on_the_same_slot() {
    use super::same_slot;
    let id = Some(("a".to_owned(), Some("https://example.invalid".to_owned())));
    let other = Some(("b".to_owned(), Some("https://example.invalid".to_owned())));
    assert!(same_slot((&id, Some(1)), (&id, Some(1))));
    assert!(!same_slot((&id, Some(1)), (&id, Some(2))), "started over");
    assert!(!same_slot((&id, Some(1)), (&other, Some(1))));
}

#[test]
fn exactness_ranks_stored_values_then_labels_case_first() {
    use super::exactness;
    let arn = Choice {
        bound: None,
        value: "arn:aws:eks:eu-west-1:1:cluster/prod".into(),
        label: "cluster/prod".into(),
        detail: None,
        aliases: Vec::new(),
    };
    let plain = Choice::plain("cluster/prod");
    let rank = |typed: &str, choice: &Choice| exactness(typed, &typed.to_lowercase(), choice);
    assert!(rank("cluster/prod", &plain) < rank("cluster/prod", &arn));
    assert!(rank("abc", &Choice::plain("abc")) < rank("abc", &Choice::plain("ABC")));
    assert!(rank("abc", &Choice::plain("ABC")) < rank("abc", &Choice::plain("abcd")));
}

// covers UP-30: an open step's choices follow the data: Open Kind… opened before discovery
// finishes lists the kinds once it does, for the query typed meanwhile.
#[gpui_kit::test]
async fn an_open_step_follows_its_data(cx: &mut TestAppContext) {
    use flint_core::Event;
    use std::sync::Arc;
    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace(cx, dir.path()).await;
    t.activate(cx, "kind-alpha").await;
    let palette = ask(cx, &t, "open kind").await;
    assert_eq!(
        palette.footer.as_deref(),
        Some("No kinds (discovery has not finished)")
    );
    t.type_text(cx, "pod");
    t.feed(
        cx,
        Event::DiscoveryChanged {
            cluster: "kind-alpha".into(),
            generation: crate::ui::support_tests::CURRENT_GENERATION,
            discovery: Some(Arc::new(crate::ui::support_tests::discovery(
                crate::ui::support_tests::standard_sections(),
            ))),
            error: None,
        },
    );
    let palette = shown(cx, &t);
    assert_eq!(palette.query, "pod");
    assert_eq!(palette.argument.as_deref(), Some("kind"));
    assert_eq!(selected(&palette), "Pods");
    t.press(cx, "enter");
    assert!(palette_closed(cx, &t));
}

// covers UP-30: a refreshed list keeps the selected value selected.
#[gpui_kit::test]
async fn a_refreshed_step_keeps_the_selection(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace(cx, dir.path()).await;
    t.connect_alpha(cx, crate::ui::support_tests::standard_sections())
        .await;
    t.workspace.update(cx, |ws, _| {
        ws.set_namespaces_for_tests(vec!["demo".into(), "kube-system".into()])
    });
    ask(cx, &t, "add namespace").await;
    t.press(cx, "down");
    assert_eq!(selected(&shown(cx, &t)), "kube-system");
    // The namespace watch reports a new one, sorted before the selected.
    t.workspace.update(cx, |ws, cx| {
        ws.set_namespaces_for_tests(vec!["demo".into(), "default".into(), "kube-system".into()]);
        cx.notify();
    });
    cx.run_until_parked();
    let palette = shown(cx, &t);
    assert_eq!(labels(&palette), ["demo", "default", "kube-system"]);
    assert_eq!(selected(&palette), "kube-system");
}

// Opening the palette closes an open popover (the namespace filter), which is drawn above
// everything else; the palette then has focus.
#[gpui_kit::test]
async fn opening_the_palette_dismisses_a_popover(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace(cx, dir.path()).await;
    t.open_pods(cx, &[("demo", "web", 0)]).await;
    t.click(cx, "namespace-filter-button");
    t.wait_for_element(cx, "ns-all").await;
    t.click(cx, "ns-add");
    assert_eq!(state(cx, &t).1, Focus::NamespaceInput);
    open_palette(cx, &t).await;
    assert!(t.find(cx, "ns-all").is_none(), "the popover closed");
    assert_eq!(state(cx, &t).1, Focus::Palette);
}

// A menu that gives focus back as it closes (a row's context menu gives it to the list): the
// palette runs from there, and Esc returns focus to the list.
#[gpui_kit::test]
async fn a_menu_that_gives_focus_back_is_where_the_palette_runs(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace(cx, dir.path()).await;
    t.open_pods(cx, &[("demo", "web", 0)]).await;
    let row = gpui_kit::SharedString::from("row-uid-web");
    cx.update_window(t.window, |_, window, cx| window.right_click(row, cx))
        .unwrap();
    cx.wait_for(t.window, WAIT, |window, _| {
        window.try_find("popup-menu").is_some()
    })
    .await;
    assert_eq!(state(cx, &t).1, Focus::Menu);
    open_palette(cx, &t).await;
    assert!(t.find(cx, "popup-menu").is_none(), "the row's menu closed");
    // From the list: its actions are listed.
    assert!(labels(&shown(cx, &t)).contains(&"Focus Filter"));
    t.press(cx, "escape");
    assert!(palette_closed(cx, &t));
    assert_eq!(state(cx, &t).1, Focus::List);
}

// A refresh does not keep a selection nobody chose: an exact match that arrives becomes the
// selected row, so Enter on "prods" with `prods-eu` listed first picks `prods` once it appears.
#[gpui_kit::test]
async fn a_refresh_selects_an_exact_match_that_arrives(cx: &mut TestAppContext) {
    use crate::ui::support_tests::{discovery, entry, section};
    use flint_core::{Event, SectionKind};
    use std::sync::Arc;
    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace(cx, dir.path()).await;
    let eu = entry("example.com", "prods-eu", "ProdEu", "Prods Eu", true);
    t.connect_alpha(
        cx,
        vec![section("Custom", SectionKind::BuiltIn, vec![eu.clone()])],
    )
    .await;
    ask(cx, &t, "open kind").await;
    t.type_text(cx, "prods");
    assert_eq!(selected(&shown(cx, &t)), "Prods Eu");
    let prods = entry("", "prods", "Prod", "Prods", true);
    t.feed(
        cx,
        Event::DiscoveryChanged {
            cluster: "kind-alpha".into(),
            generation: crate::ui::support_tests::CURRENT_GENERATION,
            discovery: Some(Arc::new(discovery(vec![section(
                "Custom",
                SectionKind::BuiltIn,
                vec![eu, prods],
            )]))),
            error: None,
        },
    );
    let palette = shown(cx, &t);
    assert_eq!(labels(&palette), ["Prods", "Prods Eu"]);
    assert_eq!(selected(&palette), "Prods");
    t.press(cx, "enter");
    assert!(palette_closed(cx, &t));
    let workspace = t.workspace.clone();
    let kind = cx
        .update_window(t.window, |_, window, cx| {
            workspace.update(cx, |ws, cx| ws.view_state(window, cx).list.map(|l| l.kind))
        })
        .unwrap();
    assert_eq!(kind.as_deref(), Some("prods"));
}

// A click drawn on rows that a live refresh has since reordered is dropped rather than pick
// the entry now in that row; a click on the rows shown runs.
#[gpui_kit::test]
async fn a_click_on_replaced_rows_is_dropped(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace(cx, dir.path()).await;
    t.connect_alpha(cx, crate::ui::support_tests::standard_sections())
        .await;
    t.workspace.update(cx, |ws, _| {
        ws.set_namespaces_for_tests(vec!["demo".into(), "kube-system".into()])
    });
    ask(cx, &t, "add namespace").await;
    assert_eq!(labels(&shown(cx, &t)), ["demo", "kube-system"]);
    let drawn = palette(cx, &t)
        .unwrap()
        .read_with(cx, |p, _| p.rows_version);
    // A namespace appears above the one about to be clicked.
    t.workspace.update(cx, |ws, cx| {
        ws.set_namespaces_for_tests(vec![
            "kind-alpha".into(),
            "demo".into(),
            "kube-system".into(),
        ]);
        cx.notify();
    });
    cx.run_until_parked();
    assert_eq!(
        labels(&shown(cx, &t)),
        ["kind-alpha", "demo", "kube-system"]
    );
    // The click on `kube-system` (row 1 when drawn) arrives now: dropped.
    t.dispatch(cx, "palette::PalettePick", json!({"row": 1, "rows": drawn}))
        .unwrap();
    assert!(palette(cx, &t).is_some(), "nothing ran");
    let filter = |cx: &mut TestAppContext| {
        t.workspace
            .read_with(cx, |ws, _| ws.namespace_filter_of(&"kind-alpha".into()))
    };
    assert!(filter(cx).is_empty());
    // On the rows shown, row 2 is `kube-system`.
    t.click(cx, ("palette-row", 2usize));
    assert!(palette_closed(cx, &t));
    assert_eq!(filter(cx), ["kube-system"]);
}

// The namespace filter's popover closes when the palette opens also when focus has moved off
// it (Focus Filter), since it is closed by its open state, not through focus.
#[gpui_kit::test]
async fn a_popover_without_focus_closes_when_the_palette_opens(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace(cx, dir.path()).await;
    t.open_pods(cx, &[("demo", "web", 0)]).await;
    t.click(cx, "namespace-filter-button");
    t.wait_for_element(cx, "ns-all").await;
    t.press_key_of(cx, "resource_list::FocusFilter");
    assert_eq!(state(cx, &t).1, Focus::ListFilter);
    assert!(t.find(cx, "ns-all").is_some(), "the popover stays open");
    open_palette(cx, &t).await;
    assert!(t.find(cx, "ns-all").is_none(), "the popover closed");
    assert_eq!(state(cx, &t).1, Focus::Palette);
    // It opens again from its button once the palette is gone.
    t.press(cx, "escape");
    t.click(cx, "namespace-filter-button");
    t.wait_for_element(cx, "ns-all").await;
}

// covers #313: the palette's and the switcher's keys and menu items do nothing while a dialog
// is open: neither opens behind it, and the dialog stays.
#[gpui_kit::test]
async fn palette_and_switcher_keys_and_menu_items_leave_a_dialog_alone(cx: &mut TestAppContext) {
    use crate::ui::registry::{ToggleCommandPalette, ToggleResourceSwitcher};

    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace(cx, dir.path()).await;
    t.open_pods(cx, &[("demo", "api", 0)]).await;
    t.dispatch(cx, "flint::About", Value::Null).unwrap();
    cx.wait_for(t.window, WAIT, |window, cx| window.has_active_dialog(cx))
        .await;
    // The keys.
    t.press_key_of(cx, "palette::ToggleCommandPalette");
    assert!(
        palette_closed(cx, &t),
        "the palette opened behind the dialog"
    );
    t.press_key_of(cx, "palette::ToggleResourceSwitcher");
    assert!(
        palette_closed(cx, &t),
        "the switcher opened behind the dialog"
    );
    // The menu items: dispatched as a click on them does.
    cx.update_window(t.window, |_, window, cx| {
        window.dispatch_action(Box::new(ToggleCommandPalette), cx);
        window.dispatch_action(Box::new(ToggleResourceSwitcher), cx);
    })
    .unwrap();
    cx.run_until_parked();
    assert!(
        palette_closed(cx, &t),
        "a menu item opened behind the dialog"
    );
    let still_open = cx
        .update_window(t.window, |_, window, cx| window.has_active_dialog(cx))
        .unwrap();
    assert!(still_open, "the dialog stayed open");
    t.dispatch(cx, "ui::Confirm", Value::Null).unwrap();
    cx.wait_for(t.window, WAIT, |window, cx| !window.has_active_dialog(cx))
        .await;
    // Without the dialog the same key opens the switcher again.
    t.press_key_of(cx, "palette::ToggleResourceSwitcher");
    assert!(palette(cx, &t).is_some());
}

// At the largest text size in the smallest window the palette shows fewer rows, so the last one
// shown, which the keyboard can select, is never below the window.
#[test]
fn the_palette_shows_only_rows_that_fit_the_window() {
    let row = super::ROW_HEIGHT;
    assert!(super::rows_that_fit(900.) >= super::ROWS_SHOWN);
    // 480 px at 22 px text is about 327 px at the default size.
    let fit = super::rows_that_fit(480. / (22. / 15.));
    assert!(fit < super::ROWS_SHOWN);
    assert!(super::PALETTE_CHROME + fit as f32 * row <= 480. / (22. / 15.));
    assert_eq!(super::rows_that_fit(50.), 3, "a few rows at the least");
}

/// A keep-watching view with watching saved `on` or not.
fn watch_view(on: bool) -> flint_core::keep_watching::KeepWatchView {
    use flint_core::keep_watching::{BackgroundSignIn, KeepWatchView, KeepWatching};
    KeepWatchView {
        status: if on {
            KeepWatching::Watching
        } else {
            KeepWatching::Off
        },
        may_need_browser: false,
        waiting_turn: false,
        feed_up: false,
        connect_failure: None,
        retry_at: None,
        sign_in: BackgroundSignIn::NotNeeded,
        command: None,
        shown_sign_in: None,
        definition: Some(1),
        refusal: None,
        session: None,
        saved: on,
        route: None,
        grant_route: None,
        credential: None,
    }
}

fn watch_views(cx: &mut TestAppContext, t: &TestWorkspace, views: &[(&str, bool)]) {
    t.model.update(cx, |m, cx| {
        m.set_keep_watching_for_test(
            views
                .iter()
                .map(|(cluster, on)| ((*cluster).to_owned(), watch_view(*on)))
                .collect(),
        );
        cx.notify();
    });
    cx.run_until_parked();
}

fn saved_watch_commands(cx: &mut TestAppContext, t: &TestWorkspace) -> Vec<String> {
    t.model.read_with(cx, |m, _| {
        m.sent
            .iter()
            .filter(|command| matches!(command, flint_core::Command::SetKeepWatching { .. }))
            .map(|command| format!("{command:?}"))
            .collect()
    })
}

// The watch is saved for the server that was listed, or not at all.
#[gpui_kit::test]
async fn keep_watching_refuses_a_server_that_changed_while_it_was_listed(cx: &mut TestAppContext) {
    use flint_core::keep_watching::{BackgroundSignIn, KeepWatchView, KeepWatching};

    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace(cx, dir.path()).await;
    let view = KeepWatchView {
        status: KeepWatching::Off,
        may_need_browser: false,
        waiting_turn: false,
        feed_up: false,
        connect_failure: None,
        retry_at: None,
        sign_in: BackgroundSignIn::NotNeeded,
        command: None,
        shown_sign_in: None,
        definition: Some(1),
        refusal: None,
        session: None,
        saved: false,
        route: None,
        grant_route: None,
        credential: None,
    };
    t.model.update(cx, |m, cx| {
        m.set_keep_watching_for_test(std::collections::BTreeMap::from([(
            "kind-beta".to_owned(),
            view,
        )]));
        cx.notify();
    });
    open_palette(cx, &t).await;
    t.type_text(cx, "keep watching cluster");
    assert_eq!(selected(&shown(cx, &t)), "Keep Watching Cluster…");
    t.press(cx, "enter");
    t.type_text(cx, "beta");
    t.model.update(cx, |m, cx| {
        let beta = m
            .clusters
            .iter_mut()
            .find(|c| c.info.name == "kind-beta")
            .unwrap();
        beta.info.server = Some("https://moved.example:6443".into());
        beta.endpoint = beta.endpoint.wrapping_add(1);
        cx.notify();
    });
    cx.run_until_parked();
    t.press(cx, "enter");
    cx.run_until_parked();
    t.model.read_with(cx, |m, _| {
        assert!(
            !m.sent
                .iter()
                .any(|command| matches!(command, flint_core::Command::SetKeepWatching { .. })),
            "{:?}",
            m.sent
        );
    });
}

// While an earlier kubeconfig file can't be read, the row shows a fallback server and keeps the
// confirmed one's endpoint: the watch is not saved for a server that was not listed.
#[gpui_kit::test]
async fn keep_watching_refuses_a_fallback_shown_after_it_was_listed(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace(cx, dir.path()).await;
    watch_views(cx, &t, &[("kind-beta", false)]);
    open_palette(cx, &t).await;
    t.type_text(cx, "keep watching cluster");
    t.press(cx, "enter");
    t.type_text(cx, "beta");
    t.model.update(cx, |m, cx| {
        let beta = m
            .clusters
            .iter_mut()
            .find(|c| c.info.name == "kind-beta")
            .unwrap();
        beta.info.server = Some("https://fallback.example:6443".into());
        beta.confirmed = false;
        cx.notify();
    });
    cx.run_until_parked();
    t.press(cx, "enter");
    cx.run_until_parked();
    assert_eq!(saved_watch_commands(cx, &t), Vec::<String>::new());
}

// The highlighted cluster leaving the list highlights no other: Enter then does nothing.
#[gpui_kit::test]
async fn a_highlighted_cluster_that_leaves_the_list_passes_enter_to_no_other(
    cx: &mut TestAppContext,
) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace(cx, dir.path()).await;
    watch_views(cx, &t, &[("kind-alpha", true), ("kind-beta", true)]);
    open_palette(cx, &t).await;
    t.type_text(cx, "stop watching cluster");
    assert_eq!(selected(&shown(cx, &t)), "Stop Watching Cluster…");
    t.press(cx, "enter");
    t.press(cx, "down");
    let highlighted = selected(&shown(cx, &t)).to_owned();
    assert!(highlighted.contains("beta"), "{highlighted}");
    // Another choice stops watching it while the palette is open.
    watch_views(cx, &t, &[("kind-alpha", true), ("kind-beta", false)]);
    let state = shown(cx, &t);
    assert_eq!(state.selected, None, "{state:?}");
    t.press(cx, "enter");
    cx.run_until_parked();
    assert_eq!(saved_watch_commands(cx, &t), Vec::<String>::new());
}

// The same address through another proxy is not the server that was listed.
#[gpui_kit::test]
async fn keep_watching_refuses_a_proxy_that_changed_while_it_was_listed(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace(cx, dir.path()).await;
    watch_views(cx, &t, &[("kind-beta", false)]);
    open_palette(cx, &t).await;
    t.type_text(cx, "keep watching cluster");
    t.press(cx, "enter");
    t.type_text(cx, "beta");
    t.model.update(cx, |m, cx| {
        let beta = m
            .clusters
            .iter_mut()
            .find(|c| c.info.name == "kind-beta")
            .unwrap();
        beta.info.proxy_url = Some("http://proxy.example:3128".into());
        cx.notify();
    });
    cx.run_until_parked();
    t.press(cx, "enter");
    cx.run_until_parked();
    assert_eq!(saved_watch_commands(cx, &t), Vec::<String>::new());
}

// Stopping only removes the saved entry, so an unconfirmed cluster can still be stopped.
#[gpui_kit::test]
async fn stop_watching_is_offered_for_an_unconfirmed_cluster(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace(cx, dir.path()).await;
    watch_views(cx, &t, &[("kind-beta", true)]);
    t.model.update(cx, |m, cx| {
        let beta = m
            .clusters
            .iter_mut()
            .find(|c| c.info.name == "kind-beta")
            .unwrap();
        beta.confirmed = false;
        cx.notify();
    });
    open_palette(cx, &t).await;
    t.type_text(cx, "stop watching cluster");
    t.press(cx, "enter");
    t.type_text(cx, "beta");
    t.press(cx, "enter");
    cx.run_until_parked();
    let sent = saved_watch_commands(cx, &t);
    assert_eq!(sent.len(), 1, "{sent:?}");
    assert!(sent[0].contains("definition: None"), "{sent:?}");
}

// A row that leaves the list and returns is still bound to what it was first listed with.
#[gpui_kit::test]
async fn a_cluster_that_returns_to_the_list_keeps_what_it_was_first_listed_with(
    cx: &mut TestAppContext,
) {
    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace(cx, dir.path()).await;
    watch_views(cx, &t, &[("kind-beta", false)]);
    open_palette(cx, &t).await;
    t.type_text(cx, "keep watching cluster");
    t.press(cx, "enter");
    let show = |cx: &mut TestAppContext, confirmed, server: &str| {
        t.model.update(cx, |m, cx| {
            let beta = m
                .clusters
                .iter_mut()
                .find(|c| c.info.name == "kind-beta")
                .unwrap();
            beta.confirmed = confirmed;
            beta.info.server = Some(server.to_owned());
            cx.notify();
        });
        cx.run_until_parked();
    };
    show(cx, false, "https://fallback.example:6443");
    show(cx, true, "https://moved.example:6443");
    t.type_text(cx, "beta");
    t.press(cx, "enter");
    cx.run_until_parked();
    assert_eq!(saved_watch_commands(cx, &t), Vec::<String>::new());
}
