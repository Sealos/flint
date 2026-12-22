//! The File, Cluster and Resource menus (#781), and keeping the whole menu bar in step with the
//! window.
//!
//! Every item is a registered action, the one the command palette and the row menus run, and it
//! goes through the same guards: an item is disabled when the palette would not list the action
//! (no cluster active, nothing selected, the kind has no such action). Show Alerts is also
//! disabled while a dialog is open or no alerts button is drawn. The menus are built again
//! when what they show changes: the active cluster, the clusters listed, the appearance, or an
//! action's enabled state. They add no write behaviour; Scale, Restart, Delete and the node
//! actions still open their own review and confirmation.

// module-tests: app_menus_tests.rs

use std::cell::Cell;

use flint_core::Appearance;
use flint_core::settings::ClusterTag;
use gpui_kit::*;

use super::alert_center::{self, ShowAlerts};
use super::registry::{
    self, ActivateSelectedCluster, ApplyAcrossSet, CancelConnection, ClearClusterTag,
    CloseActiveTab, CloseClusterSet, CloseWindow, CordonNode, DeleteAcrossSet, DeleteObject,
    DisconnectCluster, DrainNode, EditYaml, FocusClusterFilter, ForwardPort, HoldReplicas,
    KeepWatchingCluster, LockCluster, MaximizeDock, OpenClusterOverview, OpenClusterSetDashboard,
    OpenLogs, OpenNamespaceFilter, OpenPickedClusters, OpenPreviousLogs, OpenShell,
    PauseAutoscaler, ProtectNode, Refresh, RenameCluster, RestartAcrossSet, RestartObject,
    ResumeAutoscaler, ResumeCronJob, RetryConnection, SaveLogs, SaveMatchingLines,
    SaveSelectedLines, ScaleAcrossSet, ScaleObject, SelectCluster, SelectNextCluster,
    SelectPreviousCluster, SetClusterTag, ShowAllNamespaces, ShowDrainReport, ShowFleetRun,
    ShowHelmReleases, ShowOverview, ShowPortForwards, ShowYaml, StopFleetRun, StopWatchingCluster,
    SuspendCronJob, ToggleClusterPicking, ToggleClusterSidebar, ToggleDock, ToggleNavigation,
    ToggleSelectedClusterInChoice, TriggerCronJob, UncordonNode, UndoRollout, UnlockCluster,
    UnprotectNode, UseDefaultWatchMode, WatchAllKinds, WatchClusterSet, WatchOpenViewsOnly,
};

/// What the menus are built from, besides the actions' enabled state.
#[derive(Debug, Clone, PartialEq)]
pub(super) struct MenuInputs {
    pub appearance: Appearance,
    /// The active cluster's context name, which the Cluster menu's items act on.
    pub cluster: Option<String>,
    /// The active cluster's Keep Watching toggle turns watching off, so the menu says Stop.
    pub stops_watching: bool,
    /// Every cluster listed, as its context name and the name shown for it, for the Switch To
    /// submenu.
    pub clusters: Vec<(String, String)>,
    /// Which panes are shown, for the View menu's Show and Hide items.
    pub panes: PaneMenu,
}

/// What the View menu's pane items say: each reads Show or Hide by the pane's state.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(super) struct PaneMenu {
    pub clusters_collapsed: bool,
    pub navigation_collapsed: bool,
    pub dock_visible: bool,
    pub dock_maximized: bool,
}

/// What the window that last wrote the menu bar's inputs showed ([`update_for`]). The inputs are
/// one value for the whole app, so a window compares what it shows with this, not with what it
/// wrote itself: another window or caller may have written since. A window that finds the same
/// has nothing to collect or write, and only asks whether an item's enabled state changed
/// ([`refresh`]). Same names are the same clusters and saved names, as
/// [`flint_core::display::ClusterNames::is_same_build`] says.
#[derive(Clone)]
pub(super) struct Given {
    cluster: Option<String>,
    stops_watching: bool,
    panes: PaneMenu,
    names: flint_core::display::ClusterNames,
}

impl Given {
    pub(super) fn new(
        cluster: Option<String>,
        stops_watching: bool,
        panes: PaneMenu,
        names: flint_core::display::ClusterNames,
    ) -> Self {
        Self {
            cluster,
            stops_watching,
            panes,
            names,
        }
    }
}

/// Whether the menu bar's inputs stand for this cluster, its watch label, these panes and these
/// names now, read without copying anything.
pub(super) fn inputs_match(
    cx: &App,
    cluster: Option<&str>,
    stops_watching: bool,
    panes: PaneMenu,
    names: &flint_core::display::ClusterNames,
) -> bool {
    cx.try_global::<Shown>()
        .and_then(|shown| shown.given.as_ref())
        .is_some_and(|given| {
            given.cluster.as_deref() == cluster
                && given.stops_watching == stops_watching
                && given.panes == panes
                && given.names.is_same_build(names)
        })
}

/// View: the pane items, named for what they do now (Show or Hide, Maximize or Restore). The
/// navigation item also works with no cluster open: it sets whether the pane shows once one is.
pub(super) fn pane_items(panes: PaneMenu, enabled: Enabled) -> Vec<MenuItem> {
    let verb = |hidden: bool| if hidden { "Show" } else { "Hide" };
    vec![
        named(
            format!("{} Cluster Sidebar", verb(panes.clusters_collapsed)),
            ToggleClusterSidebar,
            enabled,
            false,
        ),
        named(
            format!("{} Navigation Pane", verb(panes.navigation_collapsed)),
            ToggleNavigation,
            enabled,
            false,
        ),
        named(
            format!("{} Dock", verb(!panes.dock_visible)),
            ToggleDock,
            enabled,
            false,
        ),
        named(
            if panes.dock_maximized {
                "Restore Dock"
            } else {
                "Maximize Dock"
            },
            MaximizeDock,
            enabled,
            false,
        ),
    ]
}

/// What the menu bar shows now: its inputs and the enabled state of each item, in menu order.
struct Shown {
    inputs: MenuInputs,
    enabled: Vec<bool>,
    /// What the window that wrote the inputs showed, if one did.
    given: Option<Given>,
}

impl Global for Shown {}

/// What the menu bar was last built from, and its items' enabled state.
#[cfg(test)]
pub(super) fn installed(cx: &App) -> Option<(MenuInputs, Vec<bool>)> {
    cx.try_global::<Shown>()
        .map(|shown| (shown.inputs.clone(), shown.enabled.clone()))
}

actions!(
    menu,
    [
        /// What a menu item that cannot do anything now holds in place of its action. Nothing
        /// handles it, so the native menu, which asks only whether an action has a handler,
        /// shows the item disabled.
        Unavailable
    ]
);

thread_local! {
    /// Set while only the items' enabled states are read: [`named`] then asks the question and
    /// makes no item (the menu functions around it still run).
    static PROBING: Cell<bool> = const { Cell::new(false) };
    /// How many times the menu bar was handed to the app, for tests of what a redraw costs.
    #[cfg(test)]
    static SETS: Cell<usize> = const { Cell::new(0) };
}

/// Sets whether a probe is running on this thread, and returns whether one was.
#[cfg(test)]
pub(super) fn set_probing(on: bool) -> bool {
    PROBING.replace(on)
}

/// How many times the menu bar was set (built, kept and given to the platform) on this thread.
/// Asking the items' enabled states is not counted: it still runs the menu functions.
#[cfg(test)]
pub(super) fn sets() -> usize {
    SETS.get()
}

/// Whether an action would do something now.
pub(super) type Enabled<'a> = &'a mut dyn FnMut(&dyn Action) -> bool;

/// A menu item for `action`, named by the registry and disabled unless `enabled` says so.
pub(super) fn item<A: Action>(action: A, enabled: Enabled) -> MenuItem {
    named(registry::label::<A>(), action, enabled, false)
}

/// Like [`item`], with the name the menu shows and a check mark if `checked`.
fn named(
    name: impl Into<SharedString>,
    action: impl Action,
    enabled: Enabled,
    checked: bool,
) -> MenuItem {
    let ok = enabled(&action);
    if PROBING.get() {
        return MenuItem::separator();
    }
    // The native menu asks only whether the action has a handler, not the registry's guards, and
    // enables the item then whatever `disabled` says.
    let action: Box<dyn Action> = if ok {
        Box::new(action)
    } else {
        Box::new(Unavailable)
    };
    MenuItem::Action {
        name: name.into(),
        action,
        os_action: None,
        checked,
        disabled: !ok,
    }
}

/// File: saving what a log tab shows, and closing the dock tab or the window.
pub(super) fn file_menu(enabled: Enabled) -> Menu {
    Menu::new("File").items([
        item(SaveLogs, enabled),
        item(SaveMatchingLines, enabled),
        item(SaveSelectedLines, enabled),
        MenuItem::separator(),
        item(CloseActiveTab, enabled),
        item(CloseWindow, enabled),
    ])
}

/// Cluster: the active cluster's connection, watching, protection, name and tag; moving between
/// clusters, sets of them, and its namespaces.
pub(super) fn cluster_menu(inputs: &MenuInputs, enabled: Enabled) -> Menu {
    let cluster = inputs.cluster.clone().unwrap_or_default();
    let mut tags: Vec<MenuItem> = Vec::new();
    for tag in ClusterTag::ALL {
        let action = SetClusterTag {
            cluster: cluster.clone(),
            tag,
            endpoint: None,
        };
        tags.push(named(tag.label(), action, enabled, false));
    }
    tags.push(MenuItem::separator());
    tags.push(item(
        ClearClusterTag {
            cluster: cluster.clone(),
            endpoint: None,
        },
        enabled,
    ));
    let mut switch: Vec<MenuItem> = Vec::new();
    for (context, shown) in &inputs.clusters {
        let action = SelectCluster {
            cluster: context.clone(),
        };
        let active = inputs.cluster.as_deref() == Some(context.as_str());
        switch.push(named(shown.clone(), action, enabled, active));
    }
    Menu::new("Cluster").items([
        item(OpenClusterOverview, enabled),
        item(ShowHelmReleases::of(cluster.clone()), enabled),
        item(ShowPortForwards, enabled),
        MenuItem::separator(),
        item(RetryConnection, enabled),
        item(CancelConnection, enabled),
        item(
            DisconnectCluster {
                cluster: cluster.clone(),
            },
            enabled,
        ),
        MenuItem::separator(),
        if inputs.stops_watching {
            item(
                StopWatchingCluster {
                    cluster: cluster.clone(),
                    endpoint: None,
                },
                enabled,
            )
        } else {
            item(
                KeepWatchingCluster {
                    cluster: cluster.clone(),
                    endpoint: None,
                },
                enabled,
            )
        },
        MenuItem::submenu(Menu::new("Watch Mode").items([
            item(WatchAllKinds, enabled),
            item(WatchOpenViewsOnly, enabled),
            item(UseDefaultWatchMode, enabled),
        ])),
        MenuItem::separator(),
        item(
            UnlockCluster {
                cluster: cluster.clone(),
            },
            enabled,
        ),
        item(
            LockCluster {
                cluster: cluster.clone(),
            },
            enabled,
        ),
        item(
            RenameCluster {
                cluster: cluster.clone(),
            },
            enabled,
        ),
        MenuItem::submenu(Menu::new("Colour Tag").items(tags)),
        MenuItem::separator(),
        MenuItem::submenu(Menu::new("Switch To").items(switch)),
        item(SelectPreviousCluster, enabled),
        item(SelectNextCluster, enabled),
        item(ActivateSelectedCluster, enabled),
        item(ToggleSelectedClusterInChoice, enabled),
        item(FocusClusterFilter, enabled),
        MenuItem::separator(),
        item(ToggleClusterPicking, enabled),
        item(OpenPickedClusters, enabled),
        item(OpenClusterSetDashboard, enabled),
        item(WatchClusterSet, enabled),
        item(CloseClusterSet, enabled),
        MenuItem::separator(),
        item(OpenNamespaceFilter, enabled),
        item(ShowAllNamespaces, enabled),
    ])
}

/// Resource: what the selected object offers, as its row menu does: logs, shell, port forward,
/// the views of it, and the actions that change it (each opens its own review and
/// confirmation), then the same across the running set.
pub(super) fn resource_menu(enabled: Enabled) -> Menu {
    Menu::new("Resource").items([
        item(OpenLogs, enabled),
        item(OpenPreviousLogs, enabled),
        item(OpenShell, enabled),
        item(ForwardPort, enabled),
        MenuItem::separator(),
        item(Refresh, enabled),
        item(ShowOverview, enabled),
        item(ShowYaml, enabled),
        item(EditYaml, enabled),
        MenuItem::separator(),
        item(ScaleObject, enabled),
        item(RestartObject, enabled),
        item(UndoRollout, enabled),
        item(DeleteObject, enabled),
        MenuItem::separator(),
        item(CordonNode, enabled),
        item(UncordonNode, enabled),
        item(DrainNode, enabled),
        item(ShowDrainReport, enabled),
        MenuItem::separator(),
        item(PauseAutoscaler, enabled),
        item(HoldReplicas, enabled),
        item(ResumeAutoscaler, enabled),
        MenuItem::separator(),
        item(ProtectNode, enabled),
        item(UnprotectNode, enabled),
        MenuItem::separator(),
        item(TriggerCronJob, enabled),
        item(SuspendCronJob, enabled),
        item(ResumeCronJob, enabled),
        MenuItem::separator(),
        MenuItem::submenu(Menu::new("Across Cluster Set").items([
            item(ScaleAcrossSet, enabled),
            item(RestartAcrossSet, enabled),
            item(ApplyAcrossSet, enabled),
            item(DeleteAcrossSet, enabled),
            MenuItem::separator(),
            item(ShowFleetRun, enabled),
            item(StopFleetRun, enabled),
        ])),
    ])
}

/// Changes what the menus are built from, and builds them again if that changed the bar.
pub(super) fn update(cx: &mut App, change: impl FnOnce(&mut MenuInputs)) {
    let given = cx
        .try_global::<Shown>()
        .and_then(|shown| shown.given.clone());
    update_given(cx, given, change);
}

/// [`update`] for a window showing `given`: what it changes is what `given` stands for.
pub(super) fn update_for(cx: &mut App, given: Given, change: impl FnOnce(&mut MenuInputs)) {
    update_given(cx, Some(given), change);
}

fn update_given(cx: &mut App, given: Option<Given>, change: impl FnOnce(&mut MenuInputs)) {
    let mut inputs = cx
        .try_global::<Shown>()
        .map(|shown| shown.inputs.clone())
        .unwrap_or(MenuInputs {
            appearance: Appearance::default(),
            cluster: None,
            stops_watching: false,
            clusters: Vec::new(),
            panes: PaneMenu::default(),
        });
    change(&mut inputs);
    install(inputs, given, cx);
}

/// The enabled state of every item built by `build`, in menu order, with the menus.
pub(super) fn build_with(inputs: &MenuInputs, cx: &mut App) -> (Vec<Menu>, Vec<bool>) {
    // Asked of the window, which the registry's guards cannot see.
    let alerts = alert_center::can_show(cx);
    let mut states = Vec::new();
    let menus = {
        let mut enabled = |action: &dyn Action| {
            let ok = (alerts || !action.as_any().is::<ShowAlerts>())
                && registry::spec_of(action).is_none_or(|spec| spec.validate(action, cx).is_ok());
            states.push(ok);
            ok
        };
        super::all_menus(inputs, &mut enabled)
    };
    (menus, states)
}

/// The enabled state of every item, in menu order: what [`build_with`] reports. It walks the
/// same menu functions, so the menu order cannot drift, and builds and drops their vectors,
/// submenus and strings; while it runs, [`named`] makes no item. What an unchanged redraw
/// saves is the native menu being set and its copy of every action being kept (#831), and the
/// retained model being replaced.
pub(super) fn probe_states(inputs: &MenuInputs, cx: &mut App) -> Vec<bool> {
    /// Puts the flag back as it was, even if a guard panics: a probe inside a probe leaves the
    /// outer one running.
    struct Probing(bool);
    impl Drop for Probing {
        fn drop(&mut self) {
            PROBING.set(self.0);
        }
    }
    let _probing = Probing(PROBING.replace(true));
    build_with(inputs, cx).1
}

/// Whether the menu bar must be built again: nothing was shown yet, or its inputs or an item's
/// enabled state differ from what the bar shows. The inputs and the states determine the whole
/// model, so comparing them is comparing the menus.
pub(super) fn needs_rebuild(
    shown: Option<(&MenuInputs, &[bool])>,
    inputs: &MenuInputs,
    enabled: &[bool],
) -> bool {
    shown.is_none_or(|(old_inputs, old_enabled)| old_inputs != inputs || old_enabled != enabled)
}

/// Sets the menu bar when it differs from the last one set. The enabled states are read first
/// (the menu functions run, but no item is made): an unchanged bar is not set again, as the
/// macOS backend keeps a copy of every action it is given (#831).
fn install(inputs: MenuInputs, given: Option<Given>, cx: &mut App) {
    let states = probe_states(&inputs, cx);
    let shown = cx
        .try_global::<Shown>()
        .map(|shown| (&shown.inputs, shown.enabled.as_slice()));
    if !needs_rebuild(shown, &inputs, &states) {
        if cx.has_global::<Shown>() {
            cx.global_mut::<Shown>().given = given;
        }
        return;
    }
    let (menus, enabled) = build_with(&inputs, cx);
    #[cfg(test)]
    SETS.set(SETS.get() + 1);
    cx.set_menus(menus);
    cx.set_global(Shown {
        inputs,
        enabled,
        given,
    });
}

/// Builds the menu bar again if an item's enabled state changed since it was set, its inputs
/// being the same. While no state changed, only the states are asked: nothing is set or kept.
pub(super) fn refresh(cx: &mut App) {
    if !cx.has_global::<Shown>() {
        return;
    }
    // Taken out while the guards are asked, which need the app.
    let shown = cx.remove_global::<Shown>();
    let unchanged = probe_states(&shown.inputs, cx) == shown.enabled;
    let again = (!unchanged).then(|| (shown.inputs.clone(), shown.given.clone()));
    cx.set_global(shown);
    if let Some((inputs, given)) = again {
        install(inputs, given, cx);
    }
}
