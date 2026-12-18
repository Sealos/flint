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

/// Plain keys in the window: not in a text field, not in a shell tab.
const PLAIN: &str = "Workspace && keymap == terminal && !Input && !Terminal && !SettingsView && !Compare && !Recordings && !ActionLog";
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
    alias("resource_list::SelectNext", &["j"], PLAIN),
    alias("resource_list::SelectPrev", &["k"], PLAIN),
    alias("resource_list::SelectFirst", &["g"], PLAIN),
    alias("resource_list::SelectLast", &["shift-g"], PLAIN),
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
    alias("resource_list::FocusFilter", &["/"], PLAIN),
    alias("logs::FocusSearch", &["/"], LOG_VIEW),
    alias("palette::ToggleResourceSwitcher", &[":"], PLAIN),
    alias("palette::ToggleCommandPalette", &["?"], PLAIN),
    alias("workspace::ShowAllNamespaces", &["0"], PLAIN),
    // The selected object.
    alias("detail::ShowOverview", &["d"], PLAIN),
    alias("detail::ShowYaml", &["y"], PLAIN),
    alias("detail::EditYaml", &["e"], PLAIN),
    alias("detail::OpenLogs", &["l"], PLAIN),
    alias("detail::OpenPreviousLogs", &["p"], PLAIN),
    alias("detail::OpenShell", &["s"], PLAIN),
    alias("resource_list::ShowRowMenu", &["m"], PLAIN),
    // Delete asks first, as the row menu's Delete does.
    alias("workspace::DeleteObject", &["ctrl-d"], PLAIN),
];

/// The workspace's key context under `keymap`.
pub fn workspace_context(keymap: Keymap) -> KeyContext {
    let mut context = KeyContext::default();
    context.add(registry::WORKSPACE);
    if keymap == Keymap::Terminal {
        context.set(KEY, TERMINAL_VALUE);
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

    use super::{ALIASES, Keymap, is_on, registry, workspace_context};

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
            let mut stack = vec![workspace_context(Keymap::Terminal)];
            for name in inner {
                let mut c = gpui_kit::KeyContext::default();
                c.add(*name);
                stack.push(c);
            }
            stack
        };
        for alias in ALIASES.iter().filter(|a| a.context == super::PLAIN) {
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

    // covers UP-155: like the registry's plain-key rule, no alias is bound where typing happens.
    #[test]
    fn aliases_are_plain_keys_only_outside_inputs() {
        for alias in ALIASES {
            assert!(alias.context.contains("!Input"), "{}", alias.action);
            if alias.context == super::PLAIN {
                assert!(alias.context.contains("!Terminal"), "{}", alias.action);
            }
        }
    }

    #[test]
    fn the_context_carries_the_keymap_only_when_on() {
        let off = workspace_context(Keymap::Default);
        assert!(off.contains(registry::WORKSPACE));
        assert!(!is_on(&[off]));
        let on = workspace_context(Keymap::Terminal);
        assert!(on.contains(registry::WORKSPACE));
        assert!(is_on(&[on]));
    }
}
