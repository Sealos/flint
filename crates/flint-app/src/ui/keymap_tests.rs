//! View tests for the optional terminal-style keymap (UP-155): off until chosen, its keys move
//! over the rows and open logs and a shell, text fields and shell tabs keep their letters, the
//! setting switches the keys at once, and the palette lists them. That Ctrl-D asks before it
//! deletes is tested with the other resource actions (`resource_actions_tests.rs`).

use flint_core::Keymap;
use gpui_kit::TestAppContext;
use gpui_kit::test::TestAppContextExt as _;
use serde_json::{Value, json};

use super::row_actions_tests::{
    activate, app_state, dispatch, dock_tabs, draw, focus_list, open_list, pod_detail, pods_entry,
    select_row, show_fetched,
};
use crate::ui::registry;
use crate::ui::support_tests::{TestWorkspace, WAIT, open_fake_shell, open_workspace, pods};
use crate::ui::view_state::Focus;

/// The workspace with `settings` in its config dir, over a pods list of `api` and `web` with
/// `web` selected and loaded, and the rows focused.
async fn pods_listed(
    cx: &mut TestAppContext,
    dir: &std::path::Path,
    settings: &str,
) -> TestWorkspace {
    std::fs::write(dir.join("settings.toml"), settings).unwrap();
    let t = open_workspace(cx, dir).await;
    activate(cx, &t, "kind-alpha").await;
    open_list(
        cx,
        &t,
        pods_entry(),
        pods(&[("demo", "api", 0), ("demo", "web", 1)]),
        "api",
    )
    .await;
    select_row(cx, &t, "web");
    show_fetched(cx, &t, pod_detail("web"));
    focus_list(cx, &t);
    draw(cx, &t);
    t
}

fn selected(cx: &mut TestAppContext, t: &TestWorkspace) -> Option<String> {
    t.workspace.read_with(cx, |ws, cx| {
        ws.list.as_ref().unwrap().read(cx).selected_name()
    })
}

/// Selects `name` and shows it loaded, with the rows focused.
fn show_pod(cx: &mut TestAppContext, t: &TestWorkspace, name: &str) {
    select_row(cx, t, name);
    show_fetched(cx, t, pod_detail(name));
    focus_list(cx, t);
}

// covers UP-155: without the setting the letters do nothing.
#[gpui_kit::test]
async fn the_keys_are_off_by_default(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = pods_listed(cx, dir.path(), "").await;
    assert_eq!(app_state(cx, &t).keymap, "default");
    for key in ["j", "k", "g", "shift-g", "l", "s", "d", "ctrl-d"] {
        t.press(cx, key);
        focus_list(cx, &t);
    }
    assert_eq!(selected(cx, &t).as_deref(), Some("web"));
    assert!(dock_tabs(cx, &t).0.is_empty());
    assert!(!t.has_dialog(cx));
    // The app's own keys still work.
    t.press(cx, "up");
    assert_eq!(selected(cx, &t).as_deref(), Some("api"));
}

/// The spoken kind of each dock tab, in order.
fn dock_tab_kinds(cx: &mut TestAppContext, t: &TestWorkspace) -> Vec<Option<&'static str>> {
    t.workspace.read_with(cx, |ws, cx| {
        let dock = ws.dock.read(cx);
        dock.tab_ids()
            .iter()
            .map(|id| dock.tab(*id).unwrap().item(cx).tab_kind().map(|(_, k)| k))
            .collect()
    })
}

// covers UP-155: j and k, g and G move over the rows, l and s open logs and a shell of the
// selected pod.
#[gpui_kit::test]
async fn the_keys_move_over_the_rows_and_open_logs_and_a_shell(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = pods_listed(cx, dir.path(), "keymap = \"terminal\"\n").await;
    assert_eq!(app_state(cx, &t).keymap, "terminal");
    t.press(cx, "k");
    assert_eq!(selected(cx, &t).as_deref(), Some("api"));
    t.press(cx, "j");
    assert_eq!(selected(cx, &t).as_deref(), Some("web"));
    t.press(cx, "g");
    assert_eq!(selected(cx, &t).as_deref(), Some("api"));
    t.press(cx, "shift-g");
    assert_eq!(selected(cx, &t).as_deref(), Some("web"));

    show_pod(cx, &t, "web");
    t.press(cx, "l");
    assert_eq!(dock_tabs(cx, &t).0, ["web · app"]);
    focus_list(cx, &t);
    t.press(cx, "s");
    // The shell names the namespace too; the kind tells a shell from logs.
    assert_eq!(dock_tabs(cx, &t).0, ["web · app", "demo/web · app"]);
    assert_eq!(dock_tab_kinds(cx, &t), [Some("Logs"), Some("Shell")]);
    assert!(!t.has_dialog(cx), "opening logs and a shell asks nothing");

    // `:` and `?` are bound as the keys GPUI reports, and open the switcher and the palette.
    focus_list(cx, &t);
    t.press(cx, ":");
    assert!(
        t.workspace
            .read_with(cx, |ws, _| ws.palette_view().is_some())
    );
    t.press(cx, "escape");
    focus_list(cx, &t);
    t.press(cx, "?");
    assert!(
        t.workspace
            .read_with(cx, |ws, _| ws.palette_view().is_some())
    );
    t.press(cx, "escape");
}

// covers UP-155: a text field and a shell tab keep their letters.
#[gpui_kit::test]
async fn text_fields_and_shells_keep_their_letters(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = pods_listed(cx, dir.path(), "keymap = \"terminal\"\n").await;
    // `/` moves to the list's filter, where none of the letters is a command.
    t.press(cx, "/");
    assert_eq!(app_state(cx, &t).focus, Focus::ListFilter);
    for key in ["j", "k", "g", "l", "s", "d", "ctrl-d"] {
        t.press(cx, key);
    }
    assert_eq!(selected(cx, &t).as_deref(), Some("web"));
    assert!(dock_tabs(cx, &t).0.is_empty());
    assert!(!t.has_confirmation(cx));
    t.press(cx, "escape");

    // In a shell tab they go to the shell: no tab opens, nothing asks to delete.
    let (_, _fake) = open_fake_shell(cx, &t);
    assert_eq!(app_state(cx, &t).focus, Focus::Shell);
    let tabs = dock_tabs(cx, &t).0;
    for key in ["j", "l", "s", "d", "ctrl-d", ":", "?"] {
        t.press(cx, key);
    }
    assert_eq!(app_state(cx, &t).focus, Focus::Shell);
    assert_eq!(dock_tabs(cx, &t).0, tabs);
    assert!(!t.has_confirmation(cx));
}

// covers UP-155: saving the setting switches the keys at once, both ways, with no restart.
#[gpui_kit::test]
async fn saving_the_setting_switches_the_keys_at_runtime(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = pods_listed(cx, dir.path(), "").await;
    t.press(cx, "k");
    assert_eq!(selected(cx, &t).as_deref(), Some("web"), "off at first");

    for (keymap, name) in [(Keymap::Terminal, "terminal"), (Keymap::Default, "default")] {
        dispatch(cx, &t, "flint::OpenSettings", Value::Null).unwrap();
        dispatch(cx, &t, "settings::EditKeymap", json!({ "keymap": name })).unwrap();
        // A draft changes nothing until it is saved.
        assert_eq!(
            app_state(cx, &t).keymap,
            if name == "terminal" {
                "default"
            } else {
                "terminal"
            }
        );
        dispatch(cx, &t, "settings::SaveSettings", Value::Null).unwrap();
        let model = t.model.clone();
        cx.wait_for(t.window, WAIT, move |_, cx| {
            model.read(cx).settings.keymap == keymap
        })
        .await;
        assert!(t.settings_toml().contains(&format!("keymap = \"{name}\"")));
        dispatch(cx, &t, "settings::CloseSettings", Value::Null).unwrap();
        // The new setting can arrive before the Save's own answer, and Settings then closes
        // only once that does.
        t.wait_for_closed_dialog(cx, 0).await;
        show_pod(cx, &t, "web");
        t.press(cx, "k");
        let moved = selected(cx, &t).as_deref() == Some("api");
        assert_eq!(moved, keymap == Keymap::Terminal, "{name}");
    }
}

// covers UP-155: the palette lists the extra key beside the action's own shortcut while the
// keymap is on, and only then.
#[gpui_kit::test]
async fn the_palette_lists_the_keys_while_the_keymap_is_on(cx: &mut TestAppContext) {
    let os = if cfg!(target_os = "macos") {
        gpui_kit::OperatingSystem::Mac
    } else {
        gpui_kit::OperatingSystem::Linux
    };
    for (settings, on) in [("", false), ("keymap = \"terminal\"\n", true)] {
        let dir = tempfile::tempdir().unwrap();
        let t = pods_listed(cx, dir.path(), settings).await;
        t.press_key_of(cx, "palette::ToggleCommandPalette");
        let workspace = t.workspace.clone();
        cx.wait_for(t.window, WAIT, move |_, cx| {
            workspace.read(cx).palette_view().is_some()
        })
        .await;
        let palette = app_state(cx, &t).palette.expect("the palette is open");
        let shortcut = |label: &str| {
            palette
                .rows
                .iter()
                .find(|r| r.label == label)
                .unwrap_or_else(|| panic!("no {label}"))
                .shortcut
                .clone()
        };
        let own = registry::key_hint_for("secondary-l", os);
        let alias = registry::key_hint_for("l", os);
        let logs = shortcut("Open Logs");
        if on {
            assert_eq!(logs, Some(format!("{own}  {alias}")));
            assert_eq!(
                shortcut("Open Shell")
                    .as_deref()
                    .map(|s| s.ends_with(&registry::key_hint_for("s", os))),
                Some(true)
            );
        } else {
            assert_eq!(logs, Some(own));
        }
        t.press(cx, "escape");
        if !on {
            continue;
        }
        // From a log tab, `/` is Search Logs's key, not Focus Filter's.
        focus_list(cx, &t);
        t.press(cx, "l");
        t.press_key_of(cx, "palette::ToggleCommandPalette");
        let workspace = t.workspace.clone();
        cx.wait_for(t.window, WAIT, move |_, cx| {
            workspace.read(cx).palette_view().is_some()
        })
        .await;
        let palette = app_state(cx, &t).palette.expect("the palette is open");
        let slash = registry::key_hint_for("/", os);
        let hint = |label: &str| {
            palette
                .rows
                .iter()
                .find(|r| r.label == label)
                .and_then(|r| r.shortcut.clone())
                .unwrap_or_default()
        };
        assert!(
            hint("Search Logs").contains(&slash),
            "{}",
            hint("Search Logs")
        );
        assert!(
            !hint("Focus Filter").contains(&slash),
            "{}",
            hint("Focus Filter")
        );
    }
}
