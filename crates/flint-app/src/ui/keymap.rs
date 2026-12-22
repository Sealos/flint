//! The optional terminal-style keymap (`keymap = "terminal"` in `settings.toml`, chosen in
//! Settings): the keys of terminal Kubernetes navigators (`j` and `k` to move, `/` to filter, `l`
//! for logs, `s` for a shell, `d` for the overview, `ctrl-d` to delete) as a second set of key
//! bindings over the action registry.
//!
//! - **Same actions.** Every alias is bound to an action the registry already lists, and runs
//!   through its handler and its guard, so the write actions keep their confirmation and their
//!   write-gate checks: `ctrl-d` opens the delete confirmation, it does not delete.
//! - **Off by default.** The workspace's key context carries `keymap = terminal` only while the
//!   setting says so, and every alias applies only under that context. Switching the setting
//!   switches the keys at once, with no rebinding.
//! - **Only what is on screen.** The keys that move over the rows or act on the selected object
//!   apply only while the workspace's key context says `rows = shown` and `object = shown`: not
//!   on Home, in the Alerts inbox, or wherever else the object is not drawn
//!   ([`Workspace::shown_detail`](super::workspace::Workspace::shown_detail)). The keys that act
//!   on the object also stay out of the dock tabs with rows of their own.
//! - **Plain keys stay out of text.** An alias never fires in a text field or a shell tab, where
//!   the letters are typed.
//!
//! The keys are in [`ALIASES`]; `docs/KEYMAP.md` lists them for users.

use std::rc::Rc;

use flint_core::Keymap;
use gpui_kit::*;

use super::registry;

/// The key context entry the workspace sets to the keymap in use.
const KEY: &str = "keymap";
/// The value of [`KEY`] while the terminal-style keymap is on.
const TERMINAL_VALUE: &str = "terminal";
/// The key context entry that says whether the selection may move.
const ROWS: &str = "rows";
/// The key context entry that says whether the selected object is on screen.
const OBJECT_KEY: &str = "object";
/// The value of [`ROWS`] and [`OBJECT_KEY`] while they are.
const SHOWN_VALUE: &str = "shown";

/// Plain keys in the window: not in a text field, not in a shell tab.
const PLAIN: &str = "Workspace && keymap == terminal && !Input && !Terminal && !SettingsView && !Compare && !Recordings && !ActionLog";
/// [`PLAIN`] while the list or its detail is on screen: the keys of the list.
const LIST: &str = "Workspace && keymap == terminal && rows == shown && !Input && !Terminal && !SettingsView && !Compare && !Recordings && !ActionLog";
/// [`PLAIN`] while the selected object is on screen, outside the dock tabs with rows of their own: the keys that act on the selected
/// object, which is not the row selected there.
const OBJECT: &str = "Workspace && keymap == terminal && object == shown && !Input && !Terminal && !SettingsView && !Compare && !Recordings && !ActionLog && !HelmReleases && !PortForwards";
/// The rows of the Helm and Port Forwards tabs, also with the dock over the main area.
const DOCK_ROWS: &str =
    "((Workspace && keymap == terminal) > (HelmReleases || PortForwards)) && !Input";
/// A row with its own menu outside the list: a forward, or a problem on Home.
const ROW_MENU: &str =
    "((Workspace && keymap == terminal) > (PortForwards || ProblemRow)) && !Input";
/// Plain keys while focus is in the cluster sidebar, over [`PLAIN`] (deeper, so they win).
const SIDEBAR: &str = "((Workspace && keymap == terminal) > ClusterSidebar) && !Input";
/// The same for the navigation.
const NAVIGATION: &str = "((Workspace && keymap == terminal) > Navigation) && !Input";
/// The same for the cluster overview.
const DASHBOARD: &str = "((Workspace && keymap == terminal) > Dashboard) && !Input";
/// The same for a log tab, outside its search field.
const LOG_VIEW: &str = "((Workspace && keymap == terminal) > LogView) && !Input";

/// One key (or more) of the terminal-style keymap.
#[derive(Debug)]
pub struct Alias {
    /// The registered action it runs (`workspace::OpenLogs`).
    pub action: &'static str,
    /// Keystrokes in GPUI syntax.
    pub keys: &'static [&'static str],
    /// Where it applies, under the terminal-style keymap.
    pub context: &'static str,
}

const fn alias(
    action: &'static str,
    keys: &'static [&'static str],
    context: &'static str,
) -> Alias {
    Alias {
        action,
        keys,
        context,
    }
}

/// The terminal-style keymap. Letters are bound as typed on a US layout; GPUI reports `:` and `?`
/// as themselves, with Shift cleared.
///
/// Only actions that move, filter, show or open something, or ask first. Nothing here runs a
/// change on its own: delete, scale and the other writes are reached only through their
/// registered actions, which open the confirmation.
pub static ALIASES: &[Alias] = &[
    // Moving over the rows.
    alias("resource_list::SelectNext", &["j"], LIST),
    alias("resource_list::SelectPrev", &["k"], LIST),
    alias("resource_list::SelectFirst", &["g"], LIST),
    alias("resource_list::SelectLast", &["shift-g"], LIST),
    alias("resource_list::SelectNext", &["j"], DOCK_ROWS),
    alias("resource_list::SelectPrev", &["k"], DOCK_ROWS),
    alias("resource_list::SelectFirst", &["g"], DOCK_ROWS),
    alias("resource_list::SelectLast", &["shift-g"], DOCK_ROWS),
    // The same letters in the panes that have their own arrows.
    alias("sidebar::SelectNextCluster", &["j"], SIDEBAR),
    alias("sidebar::SelectPreviousCluster", &["k"], SIDEBAR),
    // Deeper than the list's `/`, so it wins while the sidebar has focus.
    alias("sidebar::FocusClusterFilter", &["/"], SIDEBAR),
    alias("navigation::SelectNextKind", &["j"], NAVIGATION),
    alias("navigation::SelectPreviousKind", &["k"], NAVIGATION),
    alias("dashboard::FocusNextLink", &["j"], DASHBOARD),
    alias("dashboard::FocusPreviousLink", &["k"], DASHBOARD),
    alias("logs::SelectNextLine", &["j"], LOG_VIEW),
    alias("logs::SelectPrevLine", &["k"], LOG_VIEW),
    alias("logs::JumpToStart", &["g"], LOG_VIEW),
    alias("logs::JumpToEnd", &["shift-g"], LOG_VIEW),
    // Filter, resource switcher, help.
    alias("resource_list::FocusFilter", &["/"], LIST),
    alias("logs::FocusSearch", &["/"], LOG_VIEW),
    alias("palette::ToggleResourceSwitcher", &[":"], PLAIN),
    alias("palette::ToggleCommandPalette", &["?"], PLAIN),
    alias("workspace::ShowAllNamespaces", &["0"], PLAIN),
    // The selected object.
    alias("detail::ShowOverview", &["d"], OBJECT),
    alias("detail::ShowYaml", &["y"], OBJECT),
    alias("detail::EditYaml", &["e"], OBJECT),
    alias("detail::OpenLogs", &["l"], OBJECT),
    alias("detail::OpenPreviousLogs", &["p"], OBJECT),
    alias("detail::OpenShell", &["s"], OBJECT),
    alias("resource_list::ShowRowMenu", &["m"], OBJECT),
    alias("resource_list::ShowRowMenu", &["m"], ROW_MENU),
    // Delete asks first, as the row menu's Delete does.
    alias("workspace::DeleteObject", &["ctrl-d"], OBJECT),
];

/// What of the workspace the keys may reach: what is on screen.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Reach {
    pub rows: bool,
    pub object: bool,
}

/// The workspace's key context under `keymap`, its keys going as far as `reach`.
pub fn workspace_context(keymap: Keymap, reach: Reach) -> KeyContext {
    let mut context = KeyContext::default();
    context.add(registry::WORKSPACE);
    if keymap == Keymap::Terminal {
        context.set(KEY, TERMINAL_VALUE);
    }
    if reach.rows {
        context.set(ROWS, SHOWN_VALUE);
    }
    if reach.object {
        context.set(OBJECT_KEY, SHOWN_VALUE);
    }
    context
}

/// Whether the key contexts (outermost first) are the workspace under the terminal-style keymap.
pub fn is_on(contexts: &[KeyContext]) -> bool {
    contexts
        .iter()
        .any(|c| c.get(KEY).is_some_and(|v| v.as_ref() == TERMINAL_VALUE))
}

/// Binds every alias. Called once, by [`registry::init`], after the actions' own default keys.
pub fn bind(bindings: &mut Vec<KeyBinding>, cx: &App) {
    for alias in ALIASES {
        let Some(spec) = registry::find(alias.action) else {
            tracing::error!(action = alias.action, "keymap names an unknown action");
            continue;
        };
        let context = match KeyBindingContextPredicate::parse(alias.context) {
            Ok(context) => Some(Rc::new(context)),
            Err(e) => {
                tracing::error!(action = alias.action, "invalid keymap context: {e}");
                continue;
            }
        };
        for keys in alias.keys {
            match KeyBinding::load(keys, spec.new_action(), context.clone(), false, None, cx) {
                Ok(binding) => bindings.push(binding),
                Err(e) => tracing::error!(action = alias.action, keys, "invalid keymap key: {e}"),
            }
        }
    }
}

/// `shortcut`, the action's default shortcut shown beside it, with the terminal-style keys that
/// fire it from `focus` added while that keymap is on (`contexts`, outermost first, are focus's
/// key contexts). A key a deeper binding of another action takes there is not shown.
pub fn with_aliases(
    spec: &registry::ActionSpec,
    shortcut: Option<String>,
    contexts: &[KeyContext],
    focus: &FocusHandle,
    window: &Window,
    cx: &App,
) -> Option<String> {
    if !is_on(contexts) {
        return shortcut;
    }
    let mut hints: Vec<String> = shortcut.into_iter().collect();
    let mut seen = Vec::new();
    for alias in ALIASES.iter().filter(|a| a.action == spec.name) {
        if seen.contains(&alias.context) {
            continue;
        }
        seen.push(alias.context);
        hints.extend(spec.aliases_in(alias.context, contexts, focus, window, cx));
    }
    hints.dedup();
    (!hints.is_empty()).then(|| hints.join("  "))
}

#[cfg(test)]
mod tests {
    use gpui_kit::{KeyBindingContextPredicate, Keystroke};

    use super::{ALIASES, Keymap, Reach, is_on, registry, workspace_context};

    const ALL: Reach = Reach {
        rows: true,
        object: true,
    };
    const NONE: Reach = Reach {
        rows: false,
        object: false,
    };

    // covers UP-155
    #[test]
    fn every_alias_names_a_registered_action_and_parses() {
        for alias in ALIASES {
            let spec = registry::find(alias.action)
                .unwrap_or_else(|| panic!("{} is not a registered action", alias.action));
            assert!(
                !spec.takes_args(),
                "{} takes arguments: an alias runs a bare action",
                alias.action
            );
            KeyBindingContextPredicate::parse(alias.context)
                .unwrap_or_else(|e| panic!("{}: {e}", alias.context));
            assert!(!alias.keys.is_empty());
            for keys in alias.keys {
                Keystroke::parse(keys).unwrap_or_else(|e| panic!("{keys}: {e}"));
            }
        }
    }

    // covers UP-155
    #[test]
    fn aliases_never_bind_a_key_twice_in_one_context() {
        let mut seen = std::collections::HashSet::new();
        for alias in ALIASES {
            for keys in alias.keys {
                assert!(
                    seen.insert((alias.context, *keys)),
                    "{keys} is bound twice in {}",
                    alias.context
                );
            }
        }
    }

    // covers UP-155
    #[test]
    fn the_keymap_binds_no_modifier_free_key_to_a_write_action() {
        // The registry has no write marker, so the writes are listed here. The only one with a
        // key is Delete, behind a chord, and it asks first.
        let writes = [
            "workspace::DeleteObject",
            "workspace::ScaleObject",
            "workspace::RestartObject",
            "workspace::CordonNode",
            "workspace::UncordonNode",
            "workspace::DrainNode",
            "workspace::PauseAutoscaler",
            "workspace::HoldReplicas",
            "workspace::ResumeAutoscaler",
            "workspace::ApplyYamlEdit",
            "workspace::RestartAcrossSet",
            "workspace::ScaleAcrossSet",
            "workspace::ApplyAcrossSet",
            "workspace::DeleteAcrossSet",
            "detail::ApplyYamlEdit",
        ];
        for alias in ALIASES.iter().filter(|a| writes.contains(&a.action)) {
            assert_eq!(alias.action, "workspace::DeleteObject");
            assert!(alias.keys.iter().all(|k| k.contains("ctrl-")), "{alias:?}");
        }
    }

    // covers UP-155: no alias applies in a text field, a shell, Settings or the compare view,
    // wherever it sits under the workspace.
    #[test]
    fn aliases_do_not_apply_where_something_else_has_the_keyboard() {
        let stack = |inner: &[&str]| {
            let mut stack = vec![workspace_context(Keymap::Terminal, ALL)];
            for name in inner {
                let mut c = gpui_kit::KeyContext::default();
                c.add(*name);
                stack.push(c);
            }
            stack
        };
        let windowed = [super::PLAIN, super::LIST, super::OBJECT];
        for alias in ALIASES.iter().filter(|a| windowed.contains(&a.context)) {
            let predicate = KeyBindingContextPredicate::parse(alias.context).unwrap();
            assert!(
                predicate.depth_of(&stack(&["ResourceList"])).is_some(),
                "{}",
                alias.action
            );
            for blocked in [
                &["ResourceList", "Input"][..],
                &["Dock", "Terminal"],
                &["SettingsView"],
                &["SettingsView", "Input"],
                &["Compare"],
            ] {
                assert!(
                    predicate.depth_of(&stack(blocked)).is_none(),
                    "{} applies in {blocked:?}",
                    alias.action
                );
            }
        }
    }

    // covers UP-155: with the list and the detail covered, no key moves over the hidden rows or
    // acts on the hidden object, wherever focus is; the dock's own rows keep theirs.
    #[test]
    fn covered_rows_and_objects_have_no_keys() {
        let applies = |alias: &super::Alias, shown: Reach, inner: &[&str]| {
            let mut stack = vec![workspace_context(Keymap::Terminal, shown)];
            for name in inner {
                let mut c = gpui_kit::KeyContext::default();
                c.add(*name);
                stack.push(c);
            }
            KeyBindingContextPredicate::parse(alias.context)
                .unwrap()
                .depth_of(&stack)
                .is_some()
        };
        let keys = |shown: Reach, inner: &[&str]| {
            let mut keys: Vec<_> = ALIASES
                .iter()
                .filter(|a| applies(a, shown, inner))
                .flat_map(|a| a.keys.iter().copied())
                .collect();
            keys.sort_unstable();
            keys.dedup();
            keys
        };
        // A narrow window on a list whose filter hides the selected row.
        let rows_only = Reach {
            rows: true,
            object: false,
        };
        assert_eq!(
            keys(rows_only, &["ResourceList"]),
            ["/", "0", ":", "?", "g", "j", "k", "shift-g"]
        );
        let window = ["0", ":", "?"];
        for inner in [&["Home"][..], &["Dock"], &[]] {
            assert_eq!(keys(NONE, inner), window, "{inner:?}");
        }
        assert_eq!(keys(NONE, &["Home", "ProblemRow"]), ["0", ":", "?", "m"]);
        let rows = ["0", ":", "?", "g", "j", "k", "shift-g"];
        assert_eq!(keys(NONE, &["Dock", "HelmReleases"]), rows);
        // Beside a list on screen, the dock's rows still do not lend their focus to its object.
        let rows = ["/", "0", ":", "?", "g", "j", "k", "shift-g"];
        assert_eq!(keys(ALL, &["Dock", "HelmReleases"]), rows);
        let rows = ["/", "0", ":", "?", "g", "j", "k", "m", "shift-g"];
        assert_eq!(keys(ALL, &["Dock", "PortForwards"]), rows);
        assert_eq!(
            keys(ALL, &["ResourceList"]),
            [
                "/", "0", ":", "?", "ctrl-d", "d", "e", "g", "j", "k", "l", "m", "p", "s",
                "shift-g", "y"
            ]
        );
    }

    // covers UP-155: like the registry's plain-key rule, no alias is bound where typing happens.
    #[test]
    fn aliases_are_plain_keys_only_outside_inputs() {
        for alias in ALIASES {
            assert!(alias.context.contains("!Input"), "{}", alias.action);
            if [super::PLAIN, super::LIST, super::OBJECT].contains(&alias.context) {
                assert!(alias.context.contains("!Terminal"), "{}", alias.action);
            }
        }
    }

    #[test]
    fn the_context_carries_the_keymap_only_when_on() {
        let off = workspace_context(Keymap::Default, ALL);
        assert!(off.contains(registry::WORKSPACE));
        assert!(!is_on(&[off]));
        let on = workspace_context(Keymap::Terminal, NONE);
        assert!(on.contains(registry::WORKSPACE));
        assert!(is_on(&[on]));
    }
}
