//! The action registry: every interactive control in the app as a named GPUI action, with a
//! label, a description, a category, typed arguments and default keys.
//!
//! Clicks, key bindings, the menu bar, the command palette and test automation all end in the
//! same handlers, through the same checks, so one list says everything a user can do and how.
//!
//! - **Declaring.** Every action type is defined here and listed once in `REGISTRY` with its
//!   [`ActionSpec`]: label, description, [`Category`], [`Visibility`], [`Arg`]s and keys.
//! - **Handling.** Views own the handlers. Each view lists them once in a `bind_actions` function
//!   generic over [`Bind`]; [`OnView`] registers them on the view's root, and the workspace
//!   registers them again through [`Forward`] (holding the view weakly), so an action works
//!   wherever focus is in the window.
//! - **Checking.** The workspace installs [`Guards`]: per action, whether it is enabled now and
//!   whether given arguments would do anything. [`dispatch`], [`perform`] and [`dispatch_in`]
//!   check them first and return an [`ActionError`] instead of dispatching a no-op. Handlers call
//!   the same check functions, so a key press, which bypasses the guards, behaves the same.
//! - **Clicking.** A control's click handler is [`on_click`] with its action: it goes through
//!   [`perform`], from the workspace's focus target, exactly as the palette or automation would.
//!   `scripts/check-click-actions.sh` fails on a click handler in `ui/` that does not.
//! - **Listing.** [`actions()`], [`find`], [`available`] / [`available_in`] and
//!   [`ActionSpec::shortcut`] (the live binding) are what a command palette needs.
//! - **Keys.** [`init`] binds every action's default keys; call it once at startup.
//!
//! The guards read the workspace entity, so [`dispatch`], [`perform`] and [`dispatch_in`] must
//! not be called while the workspace is being updated (from inside one of its listeners). Click
//! handlers built with [`on_click`] are plain closures, which is why they are safe.

use std::any::TypeId;
use std::collections::HashMap;
use std::fmt;
use std::rc::Rc;
use std::sync::LazyLock;

use gpui_kit::base::actions::{Cancel, Confirm};
use gpui_kit::component::input;
use gpui_kit::*;
use serde::Deserialize;
use serde::de::DeserializeOwned;
use serde_json::Value;

use super::alert_center::inbox::{
    ClearAlertFilters, CloseAlertHistory, SetAlertFilter, ShowAlertHistory, ShowClusterAlerts,
    suppressions::{EndSuppression, ShowSuppressed, ToggleSuppressed},
};
pub use super::alert_center::{
    AcknowledgeAlert, AcknowledgeAlerts, AcknowledgeAllAlerts, InvestigateAlert, OpenAlert,
    SendTestNotification, SetClusterAlerts, ShowAlerts, SnoozeAlert, ToggleDesktopNotifications,
    UndoAcknowledgeAlerts, UnsnoozeAlert,
};
use super::compare::COMPARE_VIEW;
pub use super::compare::{
    CollapseCompareRow, CompareObject, CopyComparePath, CopyCompareValue, CopyComparison,
    OpenCompare, PageDownCompareField, PageUpCompareField, RefreshCompare, ReopenCompareColumn,
    ScrollToCompareFieldEnd, ScrollToCompareFieldStart, SelectCompareRow, SelectNextCompareRow,
    SelectPreviousCompareRow, ToggleCompareRow, ToggleCompareSame, ToggleCompareStatus,
    ToggleCompareVolatile,
};
pub use super::confirm::ConfirmAlternative;
pub use super::dashboard::set::helm::OpenSetHelmRelease;
pub use super::dashboard::set::{OpenSetMember, OpenSetProblem};
use super::list::combined::{
    SelectCombinedRow, ShowAllCombinedRows, SortCombined, ToggleClusterFilter, ToggleClusterGroup,
    ToggleCombinedOldRevisions, ToggleCombinedProblems, ToggleCombinedWide, ToggleGroupByCluster,
    ToggleGroupsWorstFirst,
};
pub use super::pending_threshold::SetPendingThreshold;
pub use super::settings_auto_record::EditClusterAutoRecord;
pub use super::settings_keep_watching::EditClusterKeepWatching;
pub use super::settings_logs_paths::{
    AddKubeconfigPath, ChooseKubeconfigPaths, CopyKubeconfigPath, EditLogBufferLines,
    EditLogBufferMib, EditLogTotalMib, EditPathOverride, EditProtectLocalClusters,
    RemoveKubeconfigPath,
};
pub use super::settings_network::{ApplyProxy, EditNoProxy, EditProxyUrl};
pub use super::settings_thresholds::{
    AddClusterOverride, CancelThresholdEntry, EditClusterAlerts, EditClusterWatchMode,
    EditThreshold, ResetClusterOverrides, TypeThreshold,
};
pub use super::settings_view::{
    ActivateSettingsControl, CloseSettings, CopySettingsPath, EditAppearance,
    EditDesktopNotifications, EditKeymap, EditWatchMode, FixClusterAlerts, NextSettingsControl,
    OpenSettings, PreviousSettingsControl, RevealSettingsFile, RevertSettings, SaveSettings,
    ShowSettingsSection,
};
pub use super::settings_webhook::{
    AddWebhook, EditWebhookPreset, EditWebhookUrl, RemoveWebhook, SendTestWebhook,
};

actions!(
    flint,
    [
        /// Quit Flint.
        Quit,
        /// Close the front window, asking first while a session would end.
        CloseWindow,
        /// Follow the system light and dark mode (the `appearance` setting).
        AppearanceSystem,
        /// Always use Flint Light.
        AppearanceLight,
        /// Always use Flint Dark.
        AppearanceDark,
        /// Draw every window's text one pixel bigger (the `text_size` setting).
        BiggerText,
        /// Draw every window's text one pixel smaller (the `text_size` setting).
        SmallerText,
        /// Draw every window's text at the default size again.
        ActualSize,
        /// Say which Flint this is: its version, in a dialog.
        About,
        /// Hide Flint's windows (macOS).
        Hide,
        /// Hide every other app's windows (macOS).
        HideOthers,
        /// Show every app's windows again (macOS).
        ShowAll,
        /// Minimize the front window.
        MinimizeWindow,
        /// Zoom the front window, or return it to its earlier size.
        ZoomWindow,
        /// Open Flint's project page in the browser.
        OpenHelp
    ]
);
actions!(
    workspace,
    [
        /// Dismiss the notice about kubeconfig files whose clusters are not listed.
        DismissKubeconfigNotice,
        /// Dismiss the notice that the selected cluster was removed from kubeconfig.
        DismissRemovedCluster,
        /// Open the active cluster's overview.
        OpenClusterOverview,
        ShowMetricsInstall,
        /// Open the active cluster's External Secrets screen.
        OpenExternalSecrets,
        /// Show the fleet home screen. The active cluster stays connected.
        OpenHome,
        /// Order the home screen's cluster cards worst first, or in the sidebar's order.
        ToggleHomeOrder,
        /// Switch the home screen between compact table and cards, saving the choice.
        ToggleHomeLayout,
        /// Expand or fold healthy, fully checked clusters on the home screen.
        ToggleHomeHealthy,
        /// Show every row of the home screen's problem list, or only its top rows.
        ToggleHomeProblems,
        /// Stop the sign-ins of several clusters on the home screen, or hide how they went. This
        /// never lets a sign-in command run.
        StopHomeSignIns,
        /// Cycle the home screen's severity filter: all, critical, warning, healthy.
        CycleHomeSeverityFilter,
        /// Cycle the home screen's coverage filter.
        CycleHomeCoverageFilter,
        /// Show only the clusters with something held on the home screen, or all of them.
        ToggleHomeHeldFilter,
        /// Cycle the home screen's cluster set filter.
        CycleHomeSetFilter,
        /// Clear the home screen's severity, coverage, held, version and set filters.
        ClearHomeFilters,
        /// Collapse the cluster sidebar to its status markers or expand it.
        ToggleClusterSidebar,
        /// Hide or show the navigation pane.
        ToggleNavigation,
        /// Fill the main area with the visible dock or restore its height.
        MaximizeDock
    ]
);
actions!(
    home,
    [
        /// Move focus to the next cluster card on Home.
        FocusNextHomeCard,
        /// Move focus to the previous cluster card on Home.
        FocusPreviousHomeCard,
        /// Move focus to the problem list on Home.
        FocusHomeProblems,
        /// Start recording the workload or pod the focused problem row names.
        RecordProblemRow
    ]
);
actions!(
    palette,
    [
        /// Open the command palette, or close it when it is open.
        ToggleCommandPalette,
        /// Open the resource switcher (the palette over the active cluster's kinds and the
        /// objects in memory), or close it when it is open.
        ToggleResourceSwitcher,
        /// Open the cluster picker, or close it when it is open.
        ToggleClusterSwitcher,
        /// Search the problems across watched clusters.
        ToggleProblemSwitcher,
        /// Move the palette's selection up.
        PaletteUp,
        /// Move the palette's selection down.
        PaletteDown,
        /// Run the palette's selected entry (or go on to the argument it needs).
        PaletteConfirm,
        /// Close the palette, giving focus back to where it was; while it asks for an argument, go
        /// back a step instead.
        PaletteDismiss,
        /// Go back a step (Backspace in the empty search field while the palette asks for an
        /// argument); otherwise the field deletes as usual.
        PaletteBack
    ]
);
actions!(
    workspace,
    [
        /// Connect (and discover) the active cluster again after a failure.
        RetryConnection,
        /// Stop the active cluster's connection attempt and its automatic retries.
        CancelConnection,
        /// Copy the active cluster's connection error, with its context and server.
        CopyConnectionError,
        /// Clear the namespace filter.
        ShowAllNamespaces,
        /// Open the namespace filter's picker, with focus inside it.
        OpenNamespaceFilter,
        /// Move focus to the namespace picker's next control, wrapping around.
        NamespacePickerNext,
        /// Move focus to the namespace picker's previous control, wrapping around.
        NamespacePickerPrevious,
        /// Watch every kind on the active cluster.
        WatchAllKinds,
        /// Watch the kinds of open views and the problem kinds, on the active cluster.
        WatchOpenViewsOnly,
        /// Let the active cluster follow the default watch mode.
        UseDefaultWatchMode,
        /// Make "all kinds" the default watch mode.
        DefaultWatchAllKinds,
        /// Make "on view" the default watch mode.
        DefaultWatchOpenViewsOnly,
        /// Step through problems on watched clusters in severity order.
        NextProblem,
        /// Step through the same problems in reverse order.
        PreviousProblem,
        /// Go back to the kind and object shown before.
        GoBack,
        /// Go forward to the kind and object Go Back left.
        GoForward,
        /// In a narrow window, return from the detail to the list, keeping the selection.
        BackToList,
        /// Move focus to the next pane: clusters, navigation, list, detail, dock.
        FocusNextPane,
        /// Move focus to the previous pane.
        FocusPreviousPane
    ]
);
actions!(
    sidebar,
    [
        /// Move the cluster sidebar's selection up.
        SelectPreviousCluster,
        /// Move the cluster sidebar's selection down.
        SelectNextCluster,
        /// Make the cluster selected in the sidebar the active one, and connect to it.
        ActivateSelectedCluster,
        /// While choosing several clusters, add the selected one to the choice or take it out.
        ToggleSelectedClusterInChoice,
        /// Move focus to the sidebar's cluster filter.
        FocusClusterFilter
    ]
);
actions!(
    navigation,
    [
        /// Move the navigation's selection up.
        SelectPreviousKind,
        /// Move the navigation's selection down.
        SelectNextKind,
        /// Open the kind selected in the navigation, or open or close the selected section.
        OpenSelectedKind,
        /// Open the selected section of the navigation.
        ExpandSection,
        /// Close the selected section, or the section of the selected kind (and select the
        /// section).
        CollapseSection
    ]
);
actions!(
    resource_list,
    [
        SelectPrev,
        SelectNext,
        SelectFirst,
        SelectLast,
        /// Clear the selection (Esc in the list).
        CloseDetail,
        /// Show or hide the extra `-o wide` columns.
        ToggleWide,
        /// Show or hide old ReplicaSet revisions on the active cluster.
        ToggleOldRevisions,
        /// Show only the rows with problems.
        ToggleProblemsOnly,
        /// Move focus to the list's text filter.
        FocusFilter,
        /// Clear the list filter, or return to the rows if already empty.
        EscapeFilter,
        /// Move focus from the list's text filter back to its rows.
        FocusRows,
        /// Down in the list's text filter: back to the rows, selecting the first if none is.
        SelectFromFilter,
        /// Enter on the list's rows: open the selected row, as clicking it does.
        OpenSelectedRow,
        /// Shift-F10 or the Menu key on the list's rows: open the selected row's menu, as a
        /// right-click does.
        ShowRowMenu
    ]
);
actions!(
    detail,
    [
        /// Fetch the shown object again.
        Refresh,
        /// Close the detail pane.
        Close,
        ShowOverview,
        ShowYaml,
        ToggleManagedFields,
        ToggleLabels,
        ToggleAnnotations,
        /// Show or hide the object's uid, versions and finalizers.
        ToggleIdentifiers,
        /// Edit the object's YAML.
        EditYaml,
        /// Run a server dry run of the edit and show its diff.
        ReviewYamlEdit,
        /// Apply the reviewed edit, after a confirmation.
        ApplyYamlEdit,
        /// Reload an object that changed, keep the edit, and review it again.
        ReloadYamlEdit,
        /// Go back from the diff to the editor.
        BackToYamlEdit,
        /// Discard the edit, asking first if it has changes.
        CancelYamlEdit,
        /// Put the cursor on the problem the YAML editor's bar names.
        GoToYamlProblem,
        /// Name the next problem in the edited YAML and put the cursor on it.
        NextYamlProblem,
        /// Name the previous problem in the edited YAML and put the cursor on it.
        PreviousYamlProblem
    ]
);

actions!(
    detail,
    [
        /// Open the logs of the selected pod (its default container) or workload (every pod,
        /// merged) in the dock.
        OpenLogs,
        /// Open the logs of the previous instance of the selected pod's default container.
        OpenPreviousLogs
    ]
);
actions!(
    detail,
    [
        /// Open a shell in the default container of the selected pod, or of the selected
        /// workload's first ready pod, in the dock.
        OpenShell,
        /// Forward a local port to the selected pod or service, from the port-forward panel.
        ForwardPort
    ]
);
actions!(
    port_forward,
    [
        /// Show the window's port forwards, on every cluster.
        ShowPortForwards,
        /// Take the rows of ended port forwards out of the panel; running ones stay.
        ClearEndedForwards,
        /// Show the row of the port forward that failed last, while its notice shows.
        ShowForwardFailure,
        /// Take the notices of failed port forwards away; their rows stay in the panel.
        DismissForwardFailures,
        /// Start the forward the panel's form describes.
        StartPortForward,
        /// Stop every port-forward in this window.
        StopAllPortForwards
    ]
);

/// Stop one port-forward, or dismiss its row once it has ended.
#[derive(Debug, Clone, Default, PartialEq, Deserialize, Action)]
#[action(namespace = port_forward, no_json)]
#[serde(deny_unknown_fields)]
pub struct StopPortForward {
    pub id: u64,
}

/// Show one port-forward's row in the panel.
#[derive(Debug, Clone, Default, PartialEq, Deserialize, Action)]
#[action(namespace = port_forward, no_json)]
#[serde(deny_unknown_fields)]
pub struct ShowPortForward {
    pub id: u64,
}

/// Start an ended port-forward again, on the same target and local port.
#[derive(Debug, Clone, Default, PartialEq, Deserialize, Action)]
#[action(namespace = port_forward, no_json)]
#[serde(deny_unknown_fields)]
pub struct RestartPortForward {
    pub id: u64,
}

/// Copy a running port-forward's local address.
#[derive(Debug, Clone, Default, PartialEq, Deserialize, Action)]
#[action(namespace = port_forward, no_json)]
#[serde(deny_unknown_fields)]
pub struct CopyForwardAddress {
    pub id: u64,
}

/// Copy the URL of a running port-forward to an HTTP port.
#[derive(Debug, Clone, Default, PartialEq, Deserialize, Action)]
#[action(namespace = port_forward, no_json)]
#[serde(deny_unknown_fields)]
pub struct CopyForwardUrl {
    pub id: u64,
}

/// Show the dock on what is open on one cluster: a shell, a log tab or its port forwards.
#[derive(Debug, Clone, Default, PartialEq, Deserialize, Action)]
#[action(namespace = dock, no_json)]
#[serde(deny_unknown_fields)]
pub struct ShowClusterSessions {
    pub cluster: String,
}

/// Open a running port-forward's local address in the browser.
#[derive(Debug, Clone, Default, PartialEq, Deserialize, Action)]
#[action(namespace = port_forward, no_json)]
#[serde(deny_unknown_fields)]
pub struct OpenForwardedPort {
    pub id: u64,
}
actions!(
    workspace,
    [
        /// Delete the selected object, after a review and a confirmation.
        DeleteObject,
        /// Ask for a replica count for the selected workload, then review and confirm it.
        ScaleObject,
        /// Restart the selected workload's pods, after a review and a confirmation.
        RestartObject,
        /// Stop new pods landing on the selected node, after a review and a confirmation.
        CordonNode,
        /// Let new pods land on the selected node again, after a review and a confirmation.
        UncordonNode,
        /// Ask what a drain of the selected node may evict, then review and confirm it.
        DrainNode,
        /// Open the report of the latest drain that ended.
        ShowDrainReport,
        /// Stop following every rollout this window follows. Nothing is sent to the cluster.
        StopFollowingRollouts,
        /// Take down every notice of a write that did not end well.
        DismissWriteNotices,
        /// Show every notice of a write that did not end well, or only the newest.
        ToggleWriteNotices,
        /// Stop the selected autoscaler scaling, after a review and a confirmation.
        PauseAutoscaler,
        /// Ask for a replica count to hold the selected autoscaler's workload at, then review
        /// and confirm it.
        HoldReplicas,
        /// Let the selected autoscaler scale again, after a review and a confirmation.
        ResumeAutoscaler,
        /// Protect the selected Karpenter node from disruption, after a review and a
        /// confirmation.
        ProtectNode,
        /// Remove the selected Karpenter node's protection from disruption, after a review and a
        /// confirmation.
        UnprotectNode,
        /// Stop the selected CronJob from starting Jobs on its schedule, after a review and a
        /// confirmation.
        SuspendCronJob,
        /// Let the selected suspended CronJob start Jobs on its schedule again, after a review
        /// and a confirmation.
        ResumeCronJob,
        /// Create a Job from the selected CronJob's template now, after a review of the exact Job
        /// and a confirmation.
        TriggerCronJob,
        /// Put back the selected Deployment's previous revision, after a review of the pod
        /// template's diff and a confirmation.
        UndoRollout
    ]
);
actions!(
    terminal,
    [
        /// Copy the text selected in the shell tab.
        CopyText,
        /// Paste the clipboard's text into the shell tab, bracketed when the program asked.
        PasteText,
        /// Scroll the shell tab up one screen into its history.
        ScrollPageUp,
        /// Scroll the shell tab down one screen.
        ScrollPageDown,
        /// Scroll the shell tab to the oldest line kept.
        ScrollToTop,
        /// Scroll the shell tab back to the bottom, where new output appears.
        ScrollToBottom
    ]
);
actions!(
    dock,
    [
        /// Show or hide the bottom dock.
        ToggleDock,
        /// Close the dock's active tab, ending its session.
        CloseActiveTab,
        /// Close every log and shell tab whose session ended or failed.
        CloseEndedTabs,
        /// List every dock tab, with its cluster and status, to show one.
        ShowTabList,
        /// Scroll the dock's tab strip one tab to the left without changing the active tab.
        ScrollTabsLeft,
        /// Scroll the dock's tab strip one tab to the right without changing the active tab.
        ScrollTabsRight,
        /// Show the dock's next tab.
        NextTab,
        /// Show the dock's previous tab.
        PrevTab,
        /// Open the active log tab's stream again once it ended or failed, in a new tab beside it.
        ReconnectLogs,
        /// Read the active log tab's logs on the connection its context has now, in a tab of their
        /// own, once Reconnect is refused for that change.
        OpenNewLogs,
        /// Start a new shell once the active shell tab's exited or failed, in a new tab beside it.
        RestartShell,
        /// Open the logs of the container the active shell tab found no shell in.
        OpenShellLogs,
        /// Copy the full error text of the active shell or log tab that failed.
        CopyTabError,
        /// Show or hide the full error text of the active shell or log tab that failed.
        ToggleTabErrorDetails
    ]
);
actions!(
    logs,
    [
        /// Pause following (new lines are held back), or resume it.
        TogglePause,
        /// Scroll to the newest line and keep following.
        JumpToEnd,
        /// Scroll to the oldest line shown.
        JumpToStart,
        /// Show or hide each line's timestamp.
        ToggleTimestamps,
        /// Wrap long lines, or cut them at the edge.
        ToggleWrap,
        /// Show or hide a workload line's pod and container.
        ToggleSources,
        /// Show a workload's lines merged into one timeline, or grouped by pod.
        ToggleGrouped,
        /// Show only the lines matching the search (with context), or every line.
        ToggleMatchingOnly,
        /// Hide the lines matching the text to exclude, or show them again.
        ToggleExclude,
        /// Step through all levels, Warn+ (warnings and errors) and errors only.
        CycleLogLevels,
        /// Read the log search as a regular expression, or as plain text.
        ToggleLogRegex,
        /// Move focus to the log search field.
        FocusSearch,
        /// Go to the next line matching the search.
        NextMatch,
        /// Go to the previous line matching the search.
        PrevMatch,
        /// Select the line above (or the newest line).
        SelectPrevLine,
        /// Select the line below (or the newest line).
        SelectNextLine,
        /// Extend the selection one line up.
        ExtendSelectionUp,
        /// Extend the selection one line down.
        ExtendSelectionDown,
        /// Select every line shown.
        SelectAllLines,
        /// Clear the line selection.
        ClearSelection,
        /// Copy the selected lines as shown.
        CopyLines,
        /// Save every line shown to a file.
        SaveLogs,
        /// Save the lines matching the search to a file.
        SaveMatchingLines,
        /// Save the selected lines to a file.
        SaveSelectedLines,
        /// Esc in the log search field: clear the search, or (when empty) go back to the lines.
        LeaveSearch
    ]
);

/// Stop following one rollout, by its line on the following strip. Nothing is sent to the
/// cluster; the other rollouts are still followed.
#[derive(Debug, Clone, Default, PartialEq, Deserialize, Action)]
#[action(namespace = workspace, no_json)]
#[serde(deny_unknown_fields)]
pub struct StopFollowingRollout {
    pub id: u64,
}

/// Open the object of a write that did not end well on its cluster, by its notice.
#[derive(Debug, Clone, Default, PartialEq, Deserialize, Action)]
#[action(namespace = workspace, no_json)]
#[serde(deny_unknown_fields)]
pub struct OpenWriteNotice {
    pub id: u64,
}

/// Take down the notice of a write that did not end well.
#[derive(Debug, Clone, Default, PartialEq, Deserialize, Action)]
#[action(namespace = workspace, no_json)]
#[serde(deny_unknown_fields)]
pub struct DismissWriteNotice {
    pub id: u64,
}

/// Make a cluster (kubeconfig context) the active one.
#[derive(Debug, Clone, Default, PartialEq, Deserialize, Action)]
#[action(namespace = workspace, no_json)]
#[serde(deny_unknown_fields)]
pub struct SelectCluster {
    pub cluster: String,
}

/// Sort the home screen's compact table by a column, flipping the direction when it is already
/// the sorted one.
#[derive(Debug, Clone, Default, PartialEq, Deserialize, Action)]
#[action(namespace = workspace, no_json)]
#[serde(deny_unknown_fields)]
pub struct SortHomeTable {
    /// `health`, `name`, `coverage`, `problems`, `cpu`, `memory` or `updated`.
    pub column: String,
}

/// Show only Home's watched clusters that stand as `coverage`, or every one again when that is
/// already the filter. Connects nothing and starts no sign-in.
#[derive(Debug, Clone, Default, PartialEq, Deserialize, Action)]
#[action(namespace = workspace, no_json)]
#[serde(deny_unknown_fields)]
pub struct FilterHomeCoverage {
    /// `all`, `not-checked`, `checked`, `partial`, `starting`, `sign-in` or `unavailable`.
    pub coverage: String,
}

/// Show only Home's watched clusters on a Kubernetes version, or every one again when that is
/// already the filter.
#[derive(Debug, Clone, Default, PartialEq, Deserialize, Action)]
#[action(namespace = workspace, no_json)]
#[serde(deny_unknown_fields)]
pub struct FilterHomeVersion {
    /// Major and minor (`1.37`), `unread` or `all`.
    pub version: String,
}

/// Move focus to a watched cluster's card or row on Home, without selecting the cluster.
#[derive(Debug, Clone, Default, PartialEq, Deserialize, Action)]
#[action(namespace = workspace, no_json)]
#[serde(deny_unknown_fields)]
pub struct FocusHomeCluster {
    pub cluster: String,
}

/// Move focus to the first problem of a severity in Home's problem list.
#[derive(Debug, Clone, Default, PartialEq, Deserialize, Action)]
#[action(namespace = workspace, no_json)]
#[serde(deny_unknown_fields)]
pub struct ShowHomeProblems {
    /// `critical` or `warning`.
    pub severity: String,
}

/// Show or hide one cluster's incident rows in Home's "Since you last looked" strip; folded, the
/// cluster is one line of counts.
#[derive(Debug, Clone, Default, PartialEq, Deserialize, Action)]
#[action(namespace = workspace, no_json)]
#[serde(deny_unknown_fields)]
pub struct ToggleSinceLastLookedCluster {
    /// The cluster's context name, or `*` for the fleet-wide summaries.
    pub cluster: String,
}

/// Forget the saved watch of a cluster that is no longer in kubeconfig.
#[derive(Debug, Clone, Default, PartialEq, Deserialize, Action)]
#[action(namespace = workspace, no_json)]
#[serde(deny_unknown_fields)]
pub struct StopWatchingMissingCluster {
    pub cluster: String,
}

/// Turn keeping a cluster watched in the background on or off. This never lets a sign-in command
/// run: that is the cluster's own toggle, which is deliberately not a registered action.
#[derive(Debug, Clone, Default, PartialEq, Deserialize, Action)]
#[action(namespace = workspace, no_json)]
#[serde(deny_unknown_fields)]
pub struct ToggleKeepWatching {
    pub cluster: String,
}

/// Save keeping a cluster watched, as [`ToggleKeepWatching`] does, and never turn it off.
#[derive(Debug, Clone, Default, PartialEq, Deserialize, Action)]
#[action(namespace = workspace, no_json)]
#[serde(deny_unknown_fields)]
pub struct KeepWatchingCluster {
    pub cluster: String,
    /// Where the cluster was listed as leading ([`flint_core::kubeconfig::ContextInfo::grant_server`], what
    /// is saved): refused if it leads elsewhere by now, or no load confirmed it.
    #[serde(default)]
    pub server: Option<String>,
}

/// Save no longer keeping a cluster watched, as [`ToggleKeepWatching`] does, and never turn it
/// on.
#[derive(Debug, Clone, Default, PartialEq, Deserialize, Action)]
#[action(namespace = workspace, no_json)]
#[serde(deny_unknown_fields)]
pub struct StopWatchingCluster {
    pub cluster: String,
}

/// Keep watching a cluster until Flint quits, without saving it. Lets no sign-in command run, as
/// [`ToggleKeepWatching`].
#[derive(Debug, Clone, Default, PartialEq, Deserialize, Action)]
#[action(namespace = workspace, no_json)]
#[serde(deny_unknown_fields)]
pub struct KeepWatchingForSession {
    pub cluster: String,
}

/// Stop watching a cluster until Flint quits, without saving it.
#[derive(Debug, Clone, Default, PartialEq, Deserialize, Action)]
#[action(namespace = workspace, no_json)]
#[serde(deny_unknown_fields)]
pub struct StopWatchingForSession {
    pub cluster: String,
}

/// Drop a cluster's keep-watching choice for this session: its saved one applies again.
#[derive(Debug, Clone, Default, PartialEq, Deserialize, Action)]
#[action(namespace = workspace, no_json)]
#[serde(deny_unknown_fields)]
pub struct UseSavedKeepWatching {
    pub cluster: String,
}

/// Withdraw a cluster's Sign in while it waits for another sign-in to finish. Nothing runs, and
/// the cluster asks for a sign-in again. This never lets a sign-in command run.
#[derive(Debug, Clone, Default, PartialEq, Deserialize, Action)]
#[action(namespace = workspace, no_json)]
#[serde(deny_unknown_fields)]
pub struct CancelSignIn {
    pub cluster: String,
}

/// Stop everything Flint runs for a cluster until it is selected again. Asks first while it would
/// end a live shell.
#[derive(Debug, Clone, Default, PartialEq, Deserialize, Action)]
#[action(namespace = workspace, no_json)]
#[serde(deny_unknown_fields)]
pub struct DisconnectCluster {
    pub cluster: String,
}

/// Show a cluster's Helm releases, read-only, in a dock tab: details, history, values with
/// secrets masked, and the manifest. With a release's namespace and name, that release is
/// selected once the list holds it.
#[derive(Debug, Clone, Default, PartialEq, Deserialize, Action)]
#[action(namespace = workspace, no_json)]
#[serde(deny_unknown_fields)]
pub struct ShowHelmReleases {
    pub cluster: String,
    #[serde(default)]
    pub namespace: Option<String>,
    #[serde(default)]
    pub name: Option<String>,
}

impl ShowHelmReleases {
    /// The cluster's Helm releases, selecting nothing new.
    pub fn of(cluster: impl Into<String>) -> Self {
        ShowHelmReleases {
            cluster: cluster.into(),
            ..Default::default()
        }
    }
}

/// Select a release in the Helm releases tab shown, as clicking it does.
#[derive(Debug, Clone, Default, PartialEq, Deserialize, Action)]
#[action(namespace = workspace, no_json)]
#[serde(deny_unknown_fields)]
pub struct SelectHelmRelease {
    pub namespace: String,
    pub name: String,
}

actions!(
    workspace,
    [
        /// Read the releases in the Helm releases tab again.
        RefreshHelmReleases,
        /// Select the cluster of the Helm releases tab and connect to it, to read its releases.
        ConnectHelmCluster,
        /// Show only the failed and stuck releases in the Helm releases tab, or all again.
        ToggleHelmProblemsOnly,
        /// Move focus to the filter over the Helm releases.
        FocusHelmFilter,
        /// Start each failed pod stream of the merged log tab shown again.
        RetrySetLogStreams,
        /// Show the selected Helm release's details.
        ShowHelmDetails,
        /// Show the selected Helm release's history.
        ShowHelmHistory,
        /// Show the selected Helm release's values, with secrets masked.
        ShowHelmValues,
        /// Show the selected Helm release's manifest, with secrets masked.
        ShowHelmManifest,
    ]
);

actions!(
    helm,
    [
        FindHelmText,
        NextMatchInHelm,
        PreviousMatchInHelm,
        CopyHelmText,
        CloseHelmFind
    ]
);

/// Open a recording's timeline on the Recordings screen (ADR-0018), read from the local store.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize, Action)]
#[action(namespace = recordings, no_json)]
#[serde(deny_unknown_fields)]
pub struct OpenRecording {
    pub id: i64,
    pub at_ms: Option<i64>,
}

/// Start recording one workload or pod (ADR-0018): its logs, its and its pods' events and its
/// pods' usage, kept on this computer while Flint runs. Reads only. A row's menu, the detail
/// pane and a Home problem row open it, bound to the row's cluster as it was then (its `server`,
/// confirmed `definition` and whole-definition `fingerprint`) and to the object's `uid`; refused
/// once the cluster is on another connection or the name is another object's.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize, Action)]
#[action(namespace = recordings, no_json)]
#[serde(deny_unknown_fields)]
pub struct RecordObject {
    pub cluster: String,
    pub server: String,
    /// 0 when the row does not know it: refused.
    pub definition: u64,
    /// The hash of the context's whole definition (user, token, exec plugin, TLS) the row was
    /// read on; 0 when the row does not know it: refused.
    pub fingerprint: u64,
    /// The object's uid as read; empty when the row does not know it: refused.
    pub uid: String,
    /// The Kubernetes kind: `Pod`, or a workload kind such as `Deployment`.
    pub kind: String,
    pub namespace: String,
    pub name: String,
}

/// Record a failing workload that automatic recording left out, as the Recordings screen lists
/// it: by hand, with the logs that led up to its failure. Reads only. Bound to the whole
/// connection `definition` it was found failing on, and to the object found under the name when
/// it starts, as an automatic recording is; refused once it is no longer left out.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize, Action)]
#[action(namespace = recordings, no_json)]
#[serde(deny_unknown_fields)]
pub struct RecordUnrecorded {
    pub cluster: String,
    pub definition: u64,
    /// The Kubernetes kind: `Pod`, or a workload kind such as `Deployment`.
    pub kind: String,
    pub namespace: String,
    pub name: String,
}

/// End one running recording; what was recorded stays.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize, Action)]
#[action(namespace = recordings, no_json)]
#[serde(deny_unknown_fields)]
pub struct StopRecordingById {
    pub id: i64,
}

/// Star one recording, so retention keeps it, or unstar it: the button of that recording, which
/// stays its own while the list moves.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize, Action)]
#[action(namespace = recordings, no_json)]
#[serde(deny_unknown_fields)]
pub struct StarRecordingById {
    pub id: i64,
    pub starred: bool,
}

/// Delete one ended recording and everything it holds, after asking.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize, Action)]
#[action(namespace = recordings, no_json)]
#[serde(deny_unknown_fields)]
pub struct DeleteRecordingById {
    pub id: i64,
}

/// Narrow the list of recordings by state (Running, Paused, Starred), by cluster (a kubeconfig
/// context) or by cluster set (its id); no value shows them all again.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize, Action)]
#[action(namespace = recordings, no_json)]
#[serde(deny_unknown_fields)]
pub struct SetRecordingFilter {
    pub field: super::recordings_list::ListField,
    pub value: Option<String>,
}

/// Move the open timeline's logs to the moment of one of its events, as clicking it does.
#[derive(Debug, Clone, Default, PartialEq, Deserialize, Action)]
#[action(namespace = recordings, no_json)]
#[serde(deny_unknown_fields)]
pub struct ShowRecordingEvent {
    pub index: usize,
}

actions!(
    recordings,
    [
        /// Show the recordings, by cluster, workload and time.
        ShowRecordings,
        /// Close the Recordings screen.
        CloseRecordings,
        /// Read the recordings, or the open timeline, from the store again.
        RefreshRecordings,
        /// Go from a recording's timeline back to the list of recordings, or close the list.
        BackToRecordings,
        /// Move to the next recording in the list, or the next event of a timeline.
        SelectNextRecordingItem,
        /// Move to the previous recording in the list, or the previous event of a timeline.
        SelectPreviousRecordingItem,
        /// Open the recording the keys are on, or move the logs to their event.
        ActivateRecordingItem,
        /// Show half as long a stretch of the open timeline, around its moment.
        ZoomInRecording,
        /// Show twice as long a stretch of the open timeline, up to the whole recording.
        ZoomOutRecording,
        /// Move the open timeline's stretch earlier.
        ShowEarlierInRecording,
        /// Move the open timeline's stretch later.
        ShowLaterInRecording,
        /// Show a running recording's newest lines again, and follow them.
        JumpToNewestInRecording,
        /// Move focus to the search over the list of recordings.
        FocusRecordingFilter,
        /// Show every recording again: no search and no filters.
        ClearRecordingFilters,
        /// Start recording the workload or pod the detail pane shows.
        RecordSelected,
        /// End the selected recording, or the recording of the workload or pod the detail pane
        /// shows.
        StopSelectedRecording,
        /// Star the selected recording, so retention keeps it, or unstar it.
        StarSelectedRecording,
        /// Delete the selected recording and everything it holds, after asking.
        DeleteSelectedRecording,
    ]
);

/// Select an entry of the Action Log screen, as clicking it does.
#[derive(Debug, Clone, Default, PartialEq, Deserialize, Action)]
#[action(namespace = action_log, no_json)]
#[serde(deny_unknown_fields)]
pub struct SelectActionLogEntry {
    pub id: String,
}

actions!(
    action_log,
    [
        /// Show what Flint changed from this computer, newest first.
        ShowActionLog,
        /// Close the Action Log screen.
        CloseActionLog,
        /// Read the action log again.
        RefreshActionLog,
        /// Save the whole action log to a file, as JSON lines.
        ExportActionLog,
        /// Move to the next entry of the action log, an older one.
        SelectNextActionLogEntry,
        /// Move to the previous entry of the action log, a newer one.
        SelectPreviousActionLogEntry,
    ]
);

/// Ask to unlock a protected cluster until Flint quits: opens the confirmation naming its
/// server (ADR-0015).
#[derive(Debug, Clone, Default, PartialEq, Deserialize, Action)]
#[action(namespace = workspace, no_json)]
#[serde(deny_unknown_fields)]
pub struct UnlockCluster {
    pub cluster: String,
}

/// What a drain may also evict, beyond what it evicts by default.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DrainOption {
    /// Pods with `emptyDir` volumes, whose data is lost.
    #[default]
    DeleteEmptydirData,
    /// Pods without a controller, which nothing recreates.
    Force,
}

/// In the drain dialog: turn one of its options on or off.
#[derive(Debug, Clone, Default, PartialEq, Deserialize, Action)]
#[action(namespace = resource_actions, no_json)]
#[serde(deny_unknown_fields)]
pub struct ToggleDrainOption {
    pub option: DrainOption,
}

/// In a fleet action's target list: take a cluster out of the run, or put it back.
#[derive(Debug, Clone, Default, PartialEq, Deserialize, Action)]
#[action(namespace = cluster_sets, no_json)]
#[serde(deny_unknown_fields)]
pub struct ToggleFleetTarget {
    pub cluster: String,
}

/// Under a fleet plan that cuts a cluster's dry-run diff: open that cluster's whole diff.
#[derive(Debug, Clone, Default, PartialEq, Deserialize, Action)]
#[action(namespace = cluster_sets, no_json)]
#[serde(deny_unknown_fields)]
pub struct ViewFleetDiff {
    pub cluster: String,
}

/// In a fleet plan: put a cluster first in the run. The others keep their order.
#[derive(Debug, Clone, Default, PartialEq, Deserialize, Action)]
#[action(namespace = cluster_sets, no_json)]
#[serde(deny_unknown_fields)]
pub struct RunFleetFirst {
    pub cluster: String,
}

actions!(
    cluster_sets,
    [
        /// In a fleet plan: end the run after its first cluster, or let it go through.
        ToggleFleetPause,
        /// In a fleet apply's target list: go back to the manifest, as typed, to edit and
        /// review it again.
        EditFleetManifestAgain
    ]
);

/// Choose the name Flint shows for a cluster: opens a dialog naming its context and server.
#[derive(Debug, Clone, Default, PartialEq, Deserialize, Action)]
#[action(namespace = workspace, no_json)]
#[serde(deny_unknown_fields)]
pub struct RenameCluster {
    pub cluster: String,
}

/// Pin or unpin a kubeconfig context in the cluster sidebar.
#[derive(Debug, Clone, Default, PartialEq, Deserialize, Action)]
#[action(namespace = workspace, no_json)]
#[serde(deny_unknown_fields)]
pub struct SetClusterPinned {
    pub cluster: String,
    pub pinned: bool,
}

/// Set a cluster's colour tag, for the server it points at now. `endpoint`, from a menu drawn for
/// that server, refuses the choice if the context has moved since.
#[derive(Debug, Clone, Default, PartialEq, Deserialize, Action)]
#[action(namespace = workspace, no_json)]
#[serde(deny_unknown_fields)]
pub struct SetClusterTag {
    pub cluster: String,
    pub tag: flint_core::settings::ClusterTag,
    #[serde(default)]
    pub endpoint: Option<u64>,
}

/// Remove a cluster's colour tag at the server it points at now. `endpoint` as in
/// [`SetClusterTag`].
#[derive(Debug, Clone, Default, PartialEq, Deserialize, Action)]
#[action(namespace = workspace, no_json)]
#[serde(deny_unknown_fields)]
pub struct ClearClusterTag {
    pub cluster: String,
    #[serde(default)]
    pub endpoint: Option<u64>,
}

/// Lock a cluster unlocked for this session again (Lock Again).
#[derive(Debug, Clone, Default, PartialEq, Deserialize, Action)]
#[action(namespace = workspace, no_json)]
#[serde(deny_unknown_fields)]
pub struct LockCluster {
    pub cluster: String,
}

/// Ask to trust a cluster, keeping it unlocked across restarts: opens the confirmation naming
/// its server (ADR-0015).
#[derive(Debug, Clone, Default, PartialEq, Deserialize, Action)]
#[action(namespace = workspace, no_json)]
#[serde(deny_unknown_fields)]
pub struct TrustCluster {
    pub cluster: String,
}

/// Stop trusting a cluster, or remove a stale trust, and lock it.
#[derive(Debug, Clone, Default, PartialEq, Deserialize, Action)]
#[action(namespace = workspace, no_json)]
#[serde(deny_unknown_fields)]
pub struct UntrustCluster {
    pub cluster: String,
}

/// Open the list of a kind on the active cluster. `kind` is matched like `FLINT_VIEW`: `pods`,
/// `deployments`, `deployments.apps`.
#[derive(Debug, Clone, Default, PartialEq, Deserialize, Action)]
#[action(namespace = workspace, no_json)]
#[serde(deny_unknown_fields)]
pub struct OpenView {
    pub kind: String,
    /// Only if this is still the active cluster (its context name), as the resource switcher
    /// listed it; refused otherwise.
    #[serde(default)]
    pub cluster: Option<String>,
    /// With `cluster`: and its context still points at this API server.
    #[serde(default)]
    pub server: Option<String>,
    /// Only if the cluster set called this is still the open one, as the resource switcher
    /// listed it; refused otherwise.
    #[serde(default)]
    pub set: Option<String>,
}

/// Open the list of a kind on the active cluster with one of its objects selected, and its
/// details shown. `kind` is matched as for [`OpenView`].
#[derive(Debug, Clone, Default, PartialEq, Deserialize, Action)]
#[action(namespace = workspace, no_json)]
#[serde(deny_unknown_fields)]
pub struct OpenObject {
    pub kind: String,
    #[serde(default)]
    pub namespace: Option<String>,
    pub name: String,
    /// Only if this is still the active cluster, as for [`OpenView`].
    #[serde(default)]
    pub cluster: Option<String>,
    #[serde(default)]
    pub server: Option<String>,
}

/// Open another object the detail pane's object names (its owner, a pod's node, a Secret's
/// `ExternalSecret`), on the cluster and connection the pane's object was read on.
#[derive(Debug, Clone, Default, PartialEq, Deserialize, Action)]
#[action(namespace = workspace, no_json)]
#[serde(deny_unknown_fields)]
pub struct OpenRelatedObject {
    /// The API group, empty for the core group, and the kind as the reference names them.
    #[serde(default)]
    pub group: String,
    pub kind: String,
    #[serde(default)]
    pub namespace: Option<String>,
    pub name: String,
    /// Only the object with this uid: another one that has its name now is refused.
    #[serde(default)]
    pub uid: Option<String>,
}

/// Review a refresh of one `ExternalSecret` the External Secrets screen shows, then confirm it
/// (UP-131).
#[derive(Debug, Clone, Default, PartialEq, Deserialize, Action)]
#[action(namespace = workspace, no_json)]
#[serde(deny_unknown_fields)]
pub struct RefreshExternalSecret {
    pub namespace: String,
    pub name: String,
    /// Only if the screen is still on this cluster, as for [`OpenView`].
    #[serde(default)]
    pub cluster: Option<String>,
    #[serde(default)]
    pub server: Option<String>,
}

/// Review a refresh of every failing and stale `ExternalSecret` behind one store the External
/// Secrets screen shows, then confirm it (UP-131).
#[derive(Debug, Clone, Default, PartialEq, Deserialize, Action)]
#[action(namespace = workspace, no_json)]
#[serde(deny_unknown_fields)]
pub struct RefreshExternalSecretsBehindStore {
    /// `SecretStore` or `ClusterSecretStore`.
    pub kind: String,
    /// The `SecretStore`'s namespace; none for a `ClusterSecretStore`.
    #[serde(default)]
    pub namespace: Option<String>,
    pub name: String,
    /// Only if the screen is still on this cluster, as for [`OpenView`].
    #[serde(default)]
    pub cluster: Option<String>,
    #[serde(default)]
    pub server: Option<String>,
}

/// Open the list of one of the operator's kinds from its count on the External Secrets screen: its
/// failing objects when some fail, else all of them.
#[derive(Debug, Clone, Default, PartialEq, Deserialize, Action)]
#[action(namespace = workspace, no_json)]
#[serde(deny_unknown_fields)]
pub struct OpenExternalSecretsKind {
    /// `ExternalSecret`, `ClusterExternalSecret`, `SecretStore` or `ClusterSecretStore`.
    pub kind: String,
}

/// Open the list of the `ExternalSecret`s that read from a store the External Secrets screen shows.
#[derive(Debug, Clone, Default, PartialEq, Deserialize, Action)]
#[action(namespace = workspace, no_json)]
#[serde(deny_unknown_fields)]
pub struct OpenExternalSecretsReadBy {
    /// `SecretStore` or `ClusterSecretStore`.
    pub kind: String,
    #[serde(default)]
    pub namespace: Option<String>,
    pub name: String,
    /// Only while the screen shows this cluster, as for [`OpenView`].
    #[serde(default)]
    pub cluster: Option<String>,
    #[serde(default)]
    pub server: Option<String>,
}

/// Narrow the lists of a set's External Secrets screen to one cluster, or show every cluster's.
#[derive(Debug, Clone, Default, PartialEq, Deserialize, Action)]
#[action(namespace = workspace, no_json)]
#[serde(deny_unknown_fields)]
pub struct ShowExternalSecretsOf {
    /// The cluster; every cluster when left out.
    #[serde(default)]
    pub cluster: Option<String>,
}

/// Show or hide what fails behind a root cause on the External Secrets screen.
#[derive(Debug, Clone, Default, PartialEq, Deserialize, Action)]
#[action(namespace = workspace, no_json)]
#[serde(deny_unknown_fields)]
pub struct ToggleExternalSecretsGroup {
    pub row: String,
}

/// Draw more rows of a list on the External Secrets screen.
#[derive(Debug, Clone, Default, PartialEq, Deserialize, Action)]
#[action(namespace = workspace, no_json)]
#[serde(deny_unknown_fields)]
pub struct ShowMoreExternalSecrets {
    /// `attention`, `stores`, or a root cause's element id.
    pub list: String,
}

/// Open a count on a watched Home card.
#[derive(Debug, Clone, Default, PartialEq, Deserialize, Action)]
#[action(namespace = workspace, no_json)]
#[serde(deny_unknown_fields)]
pub struct OpenHomeProblemList {
    pub cluster: String,
    pub category: String,
    #[serde(default)]
    pub kind: Option<String>,
    #[serde(skip)]
    pub(in crate::ui) feed: Option<super::dashboard::FeedId>,
    #[serde(skip)]
    pub(in crate::ui) server: Option<String>,
}

/// A pick from Go to Problem, identified independently of its current rank.
#[derive(Debug, Clone, Default, PartialEq, Deserialize, Action)]
#[action(namespace = workspace, no_json)]
#[serde(deny_unknown_fields)]
pub struct SelectProblem {
    pub problem: String,
}

/// Open a problem drawn on Home or the set dashboard, selecting its cluster if needed.
#[derive(Debug, Clone, Default, PartialEq, Deserialize, Action)]
#[action(namespace = workspace, no_json)]
#[serde(transparent)]
pub struct OpenCrossClusterProblem {
    pub object: OpenObject,
    #[serde(skip)]
    pub(in crate::ui) feed: Option<super::dashboard::FeedId>,
}

/// Expand or collapse a workload problem across clusters.
#[derive(Debug, Clone, Default, PartialEq, Deserialize, Action)]
#[action(namespace = home, no_json)]
#[serde(deny_unknown_fields)]
pub struct ToggleProblemGroup {
    pub row: String,
}

/// Open the menu of a problem row drawn on Home or the set dashboard, named by its element id,
/// beside the row: its Logs, Previous Logs, Record, Investigate and Snooze. Refused once the
/// row is no longer drawn.
#[derive(Debug, Clone, Default, PartialEq, Deserialize, Action)]
#[action(namespace = home, no_json)]
#[serde(deny_unknown_fields)]
pub struct ShowProblemRowMenu {
    pub row: String,
}

/// Open the logs of the pod or workload a problem row on Home or the set dashboard names, its
/// previous instance with `previous`, without selecting its cluster: through the connection
/// the cluster already has, and only while that is the definition the row was read on. Refused
/// while the cluster is not connected (open the cluster to sign in) and once the row is gone.
#[derive(Debug, Clone, Default, PartialEq, Deserialize, Action)]
#[action(namespace = home, no_json)]
#[serde(deny_unknown_fields)]
pub struct OpenProblemLogs {
    pub row: String,
    #[serde(default)]
    pub previous: bool,
}

/// Open one tab of the logs of the workload a problem row names, merged across clusters, each
/// line labelled with its cluster (#1345): on Home, every cluster whose problem rows show the
/// same workload; on the set dashboard, every member of the set. Each cluster is read through
/// the connection it already has, bound to what it was read on, without selecting it or signing
/// in; one that can't be read is listed with why. Refused once the row is gone.
#[derive(Debug, Clone, Default, PartialEq, Deserialize, Action)]
#[action(namespace = home, no_json)]
#[serde(deny_unknown_fields)]
pub struct OpenProblemLogsAcross {
    pub row: String,
}

/// Open one tab of a workload's logs on every member of the open set, merged and labelled with
/// each line's cluster (#1345), from the set dashboard. Each member is read through the
/// connection it already has, bound to what its dashboard card was read on.
#[derive(Debug, Clone, Default, PartialEq, Deserialize, Action)]
#[action(namespace = cluster_sets, no_json)]
#[serde(deny_unknown_fields)]
pub struct OpenSetWorkloadLogs {
    /// `deployments`, `statefulsets`, `daemonsets`, `replicasets` or `jobs`.
    pub kind: String,
    pub namespace: String,
    pub name: String,
}

/// Copy a read-only prompt for an agent about a problem row on Home or the set dashboard. It
/// writes nothing, starts no agent and selects no cluster. Refused once the row is gone, when
/// its cluster changed since it was read, or when a name in it can't be passed on safely.
#[derive(Debug, Clone, Default, PartialEq, Deserialize, Action)]
#[action(namespace = home, no_json)]
#[serde(deny_unknown_fields)]
pub struct InvestigateProblem {
    pub row: String,
}

/// Suppress a current problem on this machine after entering a reason and expiry.
#[derive(Debug, Clone, Default, PartialEq, Deserialize, Action)]
#[action(namespace = home, no_json)]
#[serde(deny_unknown_fields)]
pub struct SuppressProblem {
    pub row: String,
}

/// Restart or scale a workload on the clusters Home's problem list shows it on (UP-103), through
/// the same review, plan, confirmation and run as a fleet action from a cluster set. Refused
/// unless Home shows the workload's problem on exactly these clusters, each still on the
/// connection Home showed it on.
#[derive(Debug, Clone, Default, PartialEq, Deserialize, Action)]
#[action(namespace = workspace, no_json)]
#[serde(deny_unknown_fields)]
pub struct FleetFromHomeProblem {
    /// `restart` or `scale`.
    pub action: String,
    /// `deployments`, `statefulsets` or `daemonsets`.
    pub kind: String,
    pub namespace: String,
    pub name: String,
    /// The clusters Home shows its problem on, in the order to run.
    pub clusters: Vec<String>,
    /// Each cluster as Home drew it, for a click: its card's feed and its connection then. A
    /// dispatch without it is held to what Home shows when it arrives.
    #[serde(skip)]
    pub(in crate::ui) drawn: Vec<super::fleet_view::home::DrawnTarget>,
}

/// Open or close a navigation section or its more row.
#[derive(Debug, Clone, Default, PartialEq, Deserialize, Action)]
#[action(namespace = workspace, no_json)]
#[serde(deny_unknown_fields)]
pub struct ToggleNavSection {
    pub section: String,
    #[serde(default)]
    pub more: bool,
}

/// Replace the active cluster's namespace filter (empty: all namespaces).
#[derive(Debug, Clone, Default, PartialEq, Deserialize, Action)]
#[action(namespace = workspace, no_json)]
#[serde(deny_unknown_fields)]
pub struct SetNamespaces {
    pub namespaces: Vec<String>,
}

/// Add a namespace to the filter, or remove it if it is in it.
#[derive(Debug, Clone, Default, PartialEq, Deserialize, Action)]
#[action(namespace = workspace, no_json)]
#[serde(deny_unknown_fields)]
pub struct ToggleNamespace {
    pub namespace: String,
}

/// Add a namespace to the filter, by name (also one the user may not list).
#[derive(Debug, Clone, Default, PartialEq, Deserialize, Action)]
#[action(namespace = workspace, no_json)]
#[serde(deny_unknown_fields)]
pub struct AddNamespace {
    pub namespace: String,
}

/// A resizable pane.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PaneName {
    #[default]
    Clusters,
    Navigation,
    Detail,
}

/// Set a pane's width in points, as dragging its edge does (with the same limits).
#[derive(Debug, Clone, Default, PartialEq, Deserialize, Action)]
#[action(namespace = workspace, no_json)]
#[serde(deny_unknown_fields)]
pub struct SetPaneWidth {
    pub pane: PaneName,
    pub width: f32,
}

actions!(
    cluster_sets,
    [
        /// Start or stop choosing several clusters in the sidebar.
        ToggleClusterPicking,
        /// Run the clusters chosen in the sidebar as a set and open their combined list.
        OpenPickedClusters,
        /// Save the clusters chosen in the sidebar as the members of the set being edited.
        UpdateClusterSet,
        /// Stop the running set and close its combined list.
        CloseClusterSet,
        /// Show a card per cluster of the running set or large set selected on Home, worst first.
        OpenClusterSetDashboard,
        /// Go back from the set's dashboard to its combined list.
        ShowClusterSetList,
        /// Reload Helm releases across the running set.
        RefreshSetHelm,
        /// Read the Helm records of the set matrix's visible page and compare their versions.
        CompareSetHelmVersions,
        /// Show the previous page of the set's Helm matrix.
        PreviousSetHelmPage,
        /// Show the next page of the set's Helm matrix.
        NextSetHelmPage,
        /// Show only the releases of the set's Helm matrix known to differ, or all again.
        ToggleSetHelmDifferences,
        /// Scroll the member columns of the set's Helm matrix left.
        ScrollSetHelmLeft,
        /// Scroll the member columns of the set's Helm matrix right.
        ScrollSetHelmRight,
        /// Turn Keep Watching on for every member of the running set that can be, each with its
        /// own sign-in consent.
        WatchClusterSet
    ]
);
actions!(
    cluster_sets,
    [
        /// Restart the selected workload on every member of the running set, one at a time,
        /// after a per-member plan and one confirmation.
        RestartAcrossSet,
        /// Ask for a replica count, then scale the selected workload on every member of the
        /// running set, one at a time, after a per-member plan and one confirmation.
        ScaleAcrossSet,
        /// Edit a manifest of the selected object, then apply it on every member of the running
        /// set, one at a time, after a per-member dry run and one confirmation.
        ApplyAcrossSet,
        /// Delete the selected object on every member of the running set, one at a time, after
        /// a per-member dry run and one confirmation.
        DeleteAcrossSet,
        /// Open the results of this window's fleet run, running or ended.
        ShowFleetRun,
        /// Stop this window's fleet run before its next cluster.
        StopFleetRun,
        /// Review, dry-run and confirm again the clusters an ended fleet run did not try.
        ContinueFleetRun,
        /// Take the report of this window's ended fleet run away.
        DismissFleetRun
    ]
);

/// Add a cluster to the sidebar's choice, or take it out.
#[derive(Debug, Clone, Default, PartialEq, Deserialize, Action)]
#[action(namespace = cluster_sets, no_json)]
#[serde(deny_unknown_fields)]
pub struct TogglePickedCluster {
    pub cluster: String,
}

/// Save the clusters chosen in the sidebar under a name.
#[derive(Debug, Clone, Default, PartialEq, Deserialize, Action)]
#[action(namespace = cluster_sets, no_json)]
#[serde(deny_unknown_fields)]
pub struct SaveClusterSet {
    pub name: String,
}

/// Open a saved set as a combined list or, for large sets, a Home filter.
#[derive(Debug, Clone, Default, PartialEq, Deserialize, Action)]
#[action(namespace = cluster_sets, no_json)]
#[serde(deny_unknown_fields)]
pub struct OpenClusterSet {
    pub name: String,
}

/// Choose a saved set's members again in the sidebar, starting at the saved ones.
#[derive(Debug, Clone, Default, PartialEq, Deserialize, Action)]
#[action(namespace = cluster_sets, no_json)]
#[serde(deny_unknown_fields)]
pub struct EditClusterSet {
    pub name: String,
}

/// Connect a member of the open set again now, after its connection failed. It stays in the set.
#[derive(Debug, Clone, Default, PartialEq, Deserialize, Action)]
#[action(namespace = cluster_sets, no_json)]
#[serde(deny_unknown_fields)]
pub struct RetrySetMember {
    pub cluster: String,
    /// The definition of its context the button was drawn with, which the core holds it to. By
    /// name alone, the one shown now.
    #[serde(skip)]
    pub(in crate::ui) definition: Option<u64>,
}

/// Ask for a new name for a saved set.
#[derive(Debug, Clone, Default, PartialEq, Deserialize, Action)]
#[action(namespace = cluster_sets, no_json)]
#[serde(deny_unknown_fields)]
pub struct RenameClusterSet {
    pub name: String,
}

/// Ask to delete a saved set.
#[derive(Debug, Clone, Default, PartialEq, Deserialize, Action)]
#[action(namespace = cluster_sets, no_json)]
#[serde(deny_unknown_fields)]
pub struct DeleteClusterSet {
    pub name: String,
}

/// Select the row of an object in the open list, as clicking it does.
#[derive(Debug, Clone, Default, PartialEq, Deserialize, Action)]
#[action(namespace = resource_list, no_json)]
#[serde(deny_unknown_fields)]
pub struct SelectRow {
    #[serde(default)]
    pub namespace: Option<String>,
    pub name: String,
}

/// Cycle a column's sort as clicking its header does. The choice is remembered for the
/// cluster and kind.
#[derive(Debug, Clone, Default, PartialEq, Deserialize, Action)]
#[action(namespace = resource_list, no_json)]
#[serde(deny_unknown_fields)]
pub struct SortBy {
    /// A drawn column's header (`Restarts`): the first drawn column with it is sorted.
    pub column: String,
    /// The column's key instead (`server:Restarts`, `flint:age`), as a header click sends it,
    /// so a header shared by two columns sorts the one clicked. Never matched against headers,
    /// nor `column` against keys.
    #[serde(default)]
    pub key: Option<String>,
}

/// Set a column's sort to ascending.
#[derive(Debug, Clone, Default, PartialEq, Deserialize, Action)]
#[action(namespace = resource_list, no_json)]
#[serde(transparent)]
pub struct SortByAscending(pub SortBy);

/// Set a column's sort to descending.
#[derive(Debug, Clone, Default, PartialEq, Deserialize, Action)]
#[action(namespace = resource_list, no_json)]
#[serde(transparent)]
pub struct SortByDescending(pub SortBy);

/// Reveal or hide one value of a Secret, by key.
#[derive(Debug, Clone, Default, PartialEq, Deserialize, Action)]
#[action(namespace = detail, no_json)]
#[serde(deny_unknown_fields)]
pub struct ToggleSecretValue {
    pub key: String,
}

/// Open the logs of one container of the shown pod, or of its previous instance.
#[derive(Debug, Clone, Default, PartialEq, Deserialize, Action)]
#[action(namespace = detail, no_json)]
#[serde(deny_unknown_fields)]
pub struct OpenContainerLogs {
    pub container: String,
    #[serde(default)]
    pub previous: bool,
}

/// Open a shell in one container of the shown pod.
#[derive(Debug, Clone, Default, PartialEq, Deserialize, Action)]
#[action(namespace = detail, no_json)]
#[serde(deny_unknown_fields)]
pub struct OpenContainerShell {
    pub container: String,
    /// The pod of a workload to open in, instead of its first ready one.
    #[serde(default)]
    pub pod: Option<String>,
}

/// Open the dialog that picks what a shell runs (the default shell, bash, sh or a command typed
/// there), and in which container.
#[derive(Debug, Clone, Default, PartialEq, Deserialize, Action)]
#[action(namespace = workspace, no_json)]
#[serde(deny_unknown_fields)]
pub struct OpenShellWithCommand {
    /// The container, when it was picked already; the dialog asks when there are several.
    #[serde(default)]
    pub container: Option<String>,
    /// The pod of a workload to open in, instead of its first ready one.
    #[serde(default)]
    pub pod: Option<String>,
    /// That pod's uid, when a menu picked it: the dialog is refused for a replacement.
    #[serde(skip)]
    pub uid: Option<String>,
}

/// Open a shell that runs what the dialog of [`OpenShellWithCommand`] picked, in the pod it named.
/// Only that dialog gives it a command and a pod: neither is read from a key binding or a file, so
/// no command (which may hold a secret) is ever kept there. Without a pod, or the connection the
/// dialog was confirmed on, it is refused.
#[derive(Debug, Clone, Default, PartialEq, Deserialize, Action)]
#[action(namespace = detail, no_json)]
#[serde(deny_unknown_fields)]
pub struct RunShellCommand {
    /// `None`: the default container.
    #[serde(default)]
    pub container: Option<String>,
    #[serde(skip)]
    pub pod: Option<super::terminal_model::BoundPod>,
    #[serde(skip)]
    pub on: Option<flint_core::SlotBinding>,
    #[serde(skip)]
    pub command: super::shell_command::ShellCommand,
}

/// Open the merged logs of the pods matching a label selector, on the active cluster.
#[derive(Debug, Clone, Default, PartialEq, Deserialize, Action)]
#[action(namespace = logs, no_json)]
#[serde(deny_unknown_fields)]
pub struct OpenSelectorLogs {
    pub namespace: String,
    pub selector: String,
}

/// Put a row's name on the clipboard. A row's menu opens it, so it copies the row's own name
/// whatever gets selected while the menu is open.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize, Action)]
#[action(namespace = row, no_json)]
#[serde(deny_unknown_fields)]
pub struct CopyRowName {
    pub name: String,
}

/// Open the pods of one workload as a list, narrowed to them. Read-only. A row's menu opens it,
/// bound to the row it was opened on: its cluster, as that cluster's `server` and confirmed
/// `definition` were then, and its workload. Refused once the cluster is no longer on both.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize, Action)]
#[action(namespace = row, no_json)]
#[serde(deny_unknown_fields)]
pub struct ShowPods {
    pub cluster: String,
    pub server: String,
    pub definition: u64,
    /// `plural`, or `plural.group`.
    pub kind: String,
    pub namespace: String,
    pub name: String,
}

impl ShowPods {
    /// The connection the action is bound to.
    pub fn pin(&self) -> flint_core::handle::ReadPin {
        read_pin(&self.server, self.definition)
    }
}

/// Open the merged logs of the pods of one Job, selected by the Job's UID: what a CronJob row's
/// Logs opens, the Job being the CronJob's latest. Read-only. Bound, as [`ShowPods`] is, to the
/// connection the row was read on.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize, Action)]
#[action(namespace = row, no_json)]
#[serde(deny_unknown_fields)]
pub struct OpenJobLogs {
    pub cluster: String,
    pub server: String,
    pub definition: u64,
    pub namespace: String,
    pub job: String,
    pub job_uid: String,
    /// One of [`flint_core::JOB_UID_LABELS`]: the label the Job's pods carry its UID under.
    pub uid_label: String,
}

impl OpenJobLogs {
    /// The connection the action is bound to.
    pub fn pin(&self) -> flint_core::handle::ReadPin {
        read_pin(&self.server, self.definition)
    }
}

fn read_pin(server: &str, definition: u64) -> flint_core::handle::ReadPin {
    flint_core::handle::ReadPin {
        definition,
        server: Some(server.to_owned()),
    }
}

/// Select the text of a shell tab's screen from one cell to another (inclusive), as dragging
/// over them does. Rows and columns count from the top-left cell, 0 and up.
#[derive(Debug, Clone, Default, PartialEq, Deserialize, Action)]
#[action(namespace = terminal, no_json)]
#[serde(deny_unknown_fields)]
pub struct SelectText {
    pub start_row: u16,
    pub start_col: u16,
    pub end_row: u16,
    pub end_col: u16,
}

/// Set the bottom dock's height in points, as dragging its top edge does (same limits).
#[derive(Debug, Clone, Default, PartialEq, Deserialize, Action)]
#[action(namespace = workspace, no_json)]
#[serde(deny_unknown_fields)]
pub struct SetDockHeight {
    pub height: f32,
}

/// Show a dock tab, by its id, as clicking it does.
#[derive(Debug, Clone, Default, PartialEq, Deserialize, Action)]
#[action(namespace = dock, no_json)]
#[serde(deny_unknown_fields)]
pub struct ActivateTab {
    pub tab: u64,
}

/// Close a dock tab, by its id, as its close button does.
#[derive(Debug, Clone, Default, PartialEq, Deserialize, Action)]
#[action(namespace = dock, no_json)]
#[serde(deny_unknown_fields)]
pub struct CloseTab {
    pub tab: u64,
}

/// Select a log line by its id, or extend the selection to it (Shift-click).
#[derive(Debug, Clone, Default, PartialEq, Deserialize, Action)]
#[action(namespace = logs, no_json)]
#[serde(deny_unknown_fields)]
pub struct SelectLine {
    pub line: u64,
    #[serde(default)]
    pub extend: bool,
}

/// Extend a selection being dragged with the mouse to a line.
#[derive(Debug, Clone, Default, PartialEq, Deserialize, Action)]
#[action(namespace = logs, no_json)]
#[serde(deny_unknown_fields)]
pub struct DragSelection {
    pub line: u64,
}

/// Which log lines to save.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SaveScope {
    /// Every line shown.
    #[default]
    All,
    /// The lines matching the search.
    Matches,
    /// The selected lines.
    Selection,
}

/// Save log lines to a file, as shown and not redacted, with or without timestamps (by default
/// as the timestamp toggle shows them).
#[derive(Debug, Clone, Default, PartialEq, Deserialize, Action)]
#[action(namespace = logs, no_json)]
#[serde(deny_unknown_fields)]
pub struct SaveLines {
    pub lines: SaveScope,
    #[serde(default)]
    pub timestamps: Option<bool>,
}

/// How many lines to show before and after each line a filtered log tab shows (0 to 100), as
/// `grep -C` does.
#[derive(Debug, Clone, Default, PartialEq, Deserialize, Action)]
#[action(namespace = logs, no_json)]
#[serde(deny_unknown_fields)]
pub struct SetLogContext {
    pub lines: u32,
}

/// Choose how far back the active log tab reads, and reopen its stream: the newest `tail` lines,
/// or the last `last_seconds` seconds, or everything since `since` (an RFC 3339 time). Give at
/// most one; none reads as many lines as the buffer holds. The lines already shown are replaced.
#[derive(Debug, Clone, Default, PartialEq, Deserialize, Action)]
#[action(namespace = logs, no_json)]
#[serde(deny_unknown_fields)]
pub struct SetLogRange {
    #[serde(default)]
    pub tail: Option<u32>,
    #[serde(default)]
    pub last_seconds: Option<u32>,
    #[serde(default)]
    pub since: Option<String>,
}

/// Read the active log tab from a time on (an RFC 3339 time, as `2024-05-01T12:00:00Z`), and
/// reopen its stream. Earlier lines stay until the new range delivers lines.
#[derive(Debug, Clone, Default, PartialEq, Deserialize, Action)]
#[action(namespace = logs, no_json)]
#[serde(deny_unknown_fields)]
pub struct SetLogSince {
    pub since: String,
}

/// Choose which severities the active log tab shows, by the words of its menu
/// ([`flint_core::LevelChoice::label`]).
#[derive(Debug, Clone, Default, PartialEq, Deserialize, Action)]
#[action(namespace = logs, no_json)]
#[serde(deny_unknown_fields)]
pub struct ChooseLogLevels {
    pub levels: String,
}

/// Choose one of the ranges the range menu offers for the active log tab, by its word
/// ([`super::log_model::RANGE_CHOICES`]): what the palette's Set Log Range… asks for.
#[derive(Debug, Clone, Default, PartialEq, Deserialize, Action)]
#[action(namespace = logs, no_json)]
#[serde(deny_unknown_fields)]
pub struct ChooseLogRange {
    pub range: String,
}

/// Open one container's logs of a pod the active workload log tab reads, in a tab of its own.
/// With `uid`, only while the tab still reads that pod: one recreated under the same name is
/// refused.
#[derive(Debug, Clone, Default, PartialEq, Deserialize, Action)]
#[action(namespace = logs, no_json)]
#[serde(deny_unknown_fields)]
pub struct OpenPodLogs {
    pub pod: String,
    pub container: String,
    #[serde(default)]
    pub uid: Option<String>,
}

/// Read one failed stream of the active workload log tab again, and no other: the pod's
/// container as the tab's streams list shows it. Refused when the tab's context changed since it
/// opened, or the pod listed was replaced by one of the same name (`uid` is the listed pod's).
#[derive(Debug, Clone, Default, PartialEq, Deserialize, Action)]
#[action(namespace = logs, no_json)]
#[serde(deny_unknown_fields)]
pub struct RetryPodStream {
    pub pod: String,
    pub container: String,
    pub uid: String,
}

/// Run the palette entry shown in row `row` (a click on it). `rows` is the version of the
/// rows the click was drawn on: when they have changed since (a live refresh reordered them),
/// the click is dropped rather than pick another entry. Without it, the rows shown now.
#[derive(Debug, Clone, Default, PartialEq, Deserialize, Action)]
#[action(namespace = palette, no_json)]
#[serde(deny_unknown_fields)]
pub struct PalettePick {
    pub row: usize,
    #[serde(default)]
    pub rows: Option<u64>,
}

/// Which part of the app handles an action, and so where it is available.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Scope {
    /// Always available (application menu).
    App,
    /// The main window.
    Workspace,
    /// The cluster sidebar.
    Sidebar,
    /// The resource navigation of the active cluster.
    Navigation,
    /// The open resource list.
    List,
    /// Choosing, saving and opening a set of clusters.
    ClusterSets,
    /// The open list over several clusters.
    CombinedList,
    /// The detail pane.
    Detail,
    /// The open cluster overview.
    Dashboard,
    /// The fleet home screen and cross-cluster problem rows.
    Home,
    /// The Settings view and its draft (opening it, too).
    Settings,
    /// An open dialog (a confirmation).
    Dialog,
    /// The bottom dock and its tabs.
    Dock,
    /// The masked manifest or values in a Helm tab.
    Helm,
    /// The log tab shown in the dock.
    Logs,
    /// The shell tab shown in the dock.
    Terminal,
    /// The compare tab shown in the dock.
    Compare,
    /// The Recordings screen and a recording's timeline.
    Recordings,
    /// The Action Log screen.
    ActionLog,
    /// The open command palette.
    Palette,
    /// The focused text field (gpui-component's own actions: Cut, Copy, Paste, Select All).
    TextField,
}

/// What a palette groups an action under.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Category {
    Flint,
    Cluster,
    Namespace,
    View,
    List,
    Detail,
    Logs,
    Terminal,
}

impl Category {
    /// As the palette shows it beside an action's label.
    pub fn name(self) -> &'static str {
        match self {
            Category::Flint => "Flint",
            Category::Cluster => "Cluster",
            Category::Namespace => "Namespace",
            Category::View => "View",
            Category::List => "List",
            Category::Detail => "Detail",
            Category::Logs => "Logs",
            Category::Terminal => "Terminal",
        }
    }
}

/// Whether a palette offers an action. Hidden ones exist for automation, or for controls that
/// make little sense typed (a pane width, a column header).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Visibility {
    Palette,
    Hidden,
}

/// What an argument takes, so a palette can offer a picker.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ArgKind {
    Text,
    Number,
    Bool,
    /// A list of strings.
    List,
    /// One of these words.
    Choice(&'static [&'static str]),
    /// A kubeconfig context name.
    Cluster,
    /// A namespace of the active cluster.
    Namespace,
    /// A kind id of the active cluster (`pods`, `deployments.apps`).
    Kind,
    /// A column of the open list.
    Column,
    /// A container of the pod the detail pane shows.
    Container,
}

/// One argument of an action.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Arg {
    pub name: &'static str,
    pub description: &'static str,
    pub required: bool,
    pub kind: ArgKind,
}

/// Why an action could not be built or dispatched.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ActionError {
    /// No action has this name.
    #[cfg_attr(
        not(any(test, feature = "automation")),
        expect(dead_code, reason = "used by the command palette (#29) and automation")
    )]
    Unknown(String),
    /// The arguments do not fit the action.
    InvalidArgs { action: String, message: String },
    /// Nothing in the window handles the action now, or it is disabled (no list is open, no
    /// cluster is active).
    NotAvailable(String),
    /// The action is available, but these arguments would do nothing (no such cluster, row or
    /// column).
    Rejected { action: String, reason: String },
}

impl ActionError {
    /// A [`ActionError::Rejected`] for action `A`.
    pub fn rejected<A: Action>(reason: impl Into<String>) -> Self {
        ActionError::Rejected {
            action: A::name_for_type().to_owned(),
            reason: reason.into(),
        }
    }

    /// A [`ActionError::NotAvailable`] for action `A`.
    pub fn unavailable<A: Action>() -> Self {
        ActionError::NotAvailable(A::name_for_type().to_owned())
    }
}

impl fmt::Display for ActionError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ActionError::Unknown(name) => write!(f, "unknown action \"{name}\""),
            ActionError::InvalidArgs { action, message } => {
                write!(f, "invalid arguments for {action}: {message}")
            }
            ActionError::NotAvailable(name) => {
                write!(f, "{name} is not available in the current view")
            }
            ActionError::Rejected { action, reason } => write!(f, "{action}: {reason}"),
        }
    }
}

impl std::error::Error for ActionError {}

impl ActionError {
    /// The refusal as one sentence for the person who clicked: never an internal action name.
    pub fn for_person(&self) -> String {
        let sentence = match self {
            ActionError::NotAvailable(_) => "That is not available in the current view".to_owned(),
            ActionError::Rejected { reason, .. } => reason.clone(),
            ActionError::InvalidArgs { message, .. } => message.clone(),
            ActionError::Unknown(_) => "That is not available".to_owned(),
        };
        let mut chars = sentence.chars();
        let first = chars.next().map(|c| c.to_uppercase().collect::<String>());
        let text = first
            .into_iter()
            .chain(chars.map(String::from))
            .collect::<String>();
        if text.ends_with('.') {
            text
        } else {
            format!("{text}.")
        }
    }
}

/// An action the app offers: what it is called, what it does, and how to make one.
pub struct ActionSpec {
    /// The GPUI action name, `namespace::Name`. Stable: automation and key maps refer to it.
    pub name: &'static str,
    /// A Title Case name for menus and the palette; it ends in "…" when it takes arguments.
    pub label: &'static str,
    pub description: &'static str,
    pub category: Category,
    pub scope: Scope,
    pub visibility: Visibility,
    pub args: &'static [Arg],
    /// Default keys, in GPUI keystroke syntax ("secondary-q", "down"), and the key context they
    /// apply in (`None`: everywhere). `secondary` is Cmd on macOS and Ctrl on Linux.
    pub keys: &'static [&'static str],
    pub key_context: Option<&'static str>,
    type_id: TypeId,
    build: fn(Value) -> Result<Box<dyn Action>, String>,
    probe: fn() -> Box<dyn Action>,
}

impl fmt::Debug for ActionSpec {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ActionSpec")
            .field("name", &self.name)
            .field("scope", &self.scope)
            .finish_non_exhaustive()
    }
}

impl ActionSpec {
    /// A new action of this kind with no arguments, to bind a key to.
    pub(super) fn new_action(&self) -> Box<dyn Action> {
        (self.probe)()
    }

    /// Whether the action needs arguments (a palette asks for them first).
    pub fn takes_args(&self) -> bool {
        !self.args.is_empty()
    }

    /// Builds the action from its arguments: a JSON object, or `null` for none.
    pub fn build(&self, args: Value) -> Result<Box<dyn Action>, ActionError> {
        (self.build)(args).map_err(|message| ActionError::InvalidArgs {
            action: self.name.to_owned(),
            message,
        })
    }

    /// Whether `action` is this kind of action.
    pub fn matches(&self, action: &dyn Action) -> bool {
        action.as_any().type_id() == self.type_id
    }

    /// Whether the action is enabled now, whatever its arguments: its guard, if the workspace
    /// installed one (a list action with no list open is not).
    pub fn is_enabled(&self, cx: &App) -> bool {
        guard(self.type_id, cx).is_none_or(|g| (g.enabled)(cx))
    }

    fn is_enabled_in(&self, focus: &FocusHandle, window: &Window, cx: &App) -> bool {
        guard(self.type_id, cx).is_none_or(|g| match &g.enabled_in {
            Some(enabled) => enabled(focus, window, cx),
            None => (g.enabled)(cx),
        })
    }

    /// Whether these arguments would do something now; `Rejected` says why not.
    pub fn validate(&self, action: &dyn Action, cx: &App) -> Result<(), ActionError> {
        match guard(self.type_id, cx) {
            Some(g) if !(g.enabled)(cx) => Err(ActionError::NotAvailable(self.name.to_owned())),
            Some(g) => (g.validate)(action, cx),
            None => Ok(()),
        }
    }

    /// Whether the action would be handled from the focused element up, and is enabled.
    #[cfg_attr(
        not(any(test, feature = "automation")),
        expect(dead_code, reason = "used by the command palette (#29) and automation")
    )]
    pub fn is_available(&self, window: &Window, cx: &App) -> bool {
        let handled = match self.scope {
            Scope::App => true,
            _ => window.is_action_available(&*(self.probe)(), cx),
        };
        handled
            && match window.focused(cx) {
                Some(focus) => self.is_enabled_in(&focus, window, cx),
                None => self.is_enabled(cx),
            }
    }

    /// Like [`ActionSpec::is_available`], from `focus` instead of the focused element. A
    /// palette that holds focus itself asks from the element focused before it opened.
    pub fn is_available_in(&self, focus: &FocusHandle, window: &Window, cx: &App) -> bool {
        let handled = match self.scope {
            Scope::App => true,
            _ => window.is_action_available_in(&*(self.probe)(), focus),
        };
        handled && self.is_enabled_in(focus, window, cx)
    }

    /// The live key binding to show next to the action ("⌘F", [`keystroke_hint`]), if any: of
    /// those for its own keys, the one added last to the keymap (the highest precedence), so
    /// later or user bindings win over the defaults. Fallback and per-context extras (Close
    /// Window's Cmd-W, a shell tab's Ctrl+Shift+W) are not shown.
    #[cfg_attr(
        not(any(test, feature = "automation")),
        expect(dead_code, reason = "automation lists every action's shortcut")
    )]
    pub fn shortcut(&self, cx: &App) -> Option<String> {
        let action = (self.probe)();
        let keymap = cx.key_bindings();
        let keymap = keymap.borrow();
        self.own_hint(keymap.bindings_for_action(&*action), cx)
    }

    /// [`ActionSpec::shortcut`] as it works from `focus`, whose key contexts are `contexts`
    /// (outermost first, as [`Window::context_stack`] gives them while it has focus): the
    /// action's own binding that fires there. A key bound to something else in a deeper context
    /// takes it only while that other action would run: Cmd-R in a log tab is Refresh Object
    /// while the tab has nothing to reconnect. In a log tab, Copy's Cmd-C (a text field's) is not
    /// shown, since its context does not apply.
    pub fn shortcut_in(
        &self,
        contexts: &[KeyContext],
        focus: &FocusHandle,
        window: &Window,
        cx: &App,
    ) -> Option<String> {
        let action = (self.probe)();
        let own_context = self
            .key_context
            .map(|c| KeyBindingContextPredicate::parse(c).expect("static key context parses"));
        let keymap = cx.key_bindings();
        let keymap = keymap.borrow();
        let own: Vec<KeyBinding> = keymap
            .bindings_for_action(&*action)
            .filter(|b| b.predicate().as_deref() == own_context.as_ref())
            .cloned()
            .collect();
        let is_own = |b: &KeyBinding| {
            b.action().partial_eq(&*action) && b.predicate().as_deref() == own_context.as_ref()
        };
        // The latest added first: it wins over the defaults. Of the bindings for its keys
        // there, in precedence order, the first that would take the key decides.
        let fires = own.iter().rev().find(|binding| {
            let (candidates, _) = keymap.bindings_for_input(binding.keystrokes(), contexts);
            candidates
                .iter()
                .find(|c| is_own(c) || would_run(c.action(), focus, window, cx))
                .is_some_and(&is_own)
        })?;
        self.own_hint(std::iter::once(fires), cx)
    }

    /// The keys bound to the action under `context` that are not its own (a keymap's aliases),
    /// as the OS writes them, for those that fire from `focus` with the precedence of
    /// [`ActionSpec::shortcut_in`]: a deeper binding of another action that would run takes the key.
    pub(super) fn aliases_in(
        &self,
        context: &str,
        contexts: &[KeyContext],
        focus: &FocusHandle,
        window: &Window,
        cx: &App,
    ) -> Vec<String> {
        let action = (self.probe)();
        let predicate =
            KeyBindingContextPredicate::parse(context).expect("static key context parses");
        let keymap = cx.key_bindings();
        let keymap = keymap.borrow();
        let is_own = |b: &KeyBinding| {
            b.action().partial_eq(&*action) && b.predicate().as_deref() == Some(&predicate)
        };
        let os = cx.platform_info().os;
        keymap
            .bindings_for_action(&*action)
            .filter(|b| is_own(b))
            .filter(|binding| {
                let (candidates, _) = keymap.bindings_for_input(binding.keystrokes(), contexts);
                candidates
                    .iter()
                    .find(|c| is_own(c) || would_run(c.action(), focus, window, cx))
                    .is_some_and(is_own)
            })
            .map(|binding| {
                binding
                    .keystrokes()
                    .iter()
                    .map(|k| keystroke_hint(k.modifiers(), k.key(), os))
                    .collect::<Vec<_>>()
                    .join(" ")
            })
            .collect()
    }

    /// Whether one of the action's own keys fires it from `focus` ([`ActionSpec::shortcut_in`]).
    pub fn bound_in(
        &self,
        contexts: &[KeyContext],
        focus: &FocusHandle,
        window: &Window,
        cx: &App,
    ) -> bool {
        self.shortcut_in(contexts, focus, window, cx).is_some()
    }

    /// The last of `bindings` that is one of the action's own keys, as the OS writes it.
    fn own_hint<'a>(
        &self,
        bindings: impl DoubleEndedIterator<Item = &'a KeyBinding>,
        cx: &App,
    ) -> Option<String> {
        let os = cx.platform_info().os;
        let own: Vec<String> = self.keys.iter().map(|k| key_hint_for(k, os)).collect();
        bindings
            .map(|binding| {
                binding
                    .keystrokes()
                    .iter()
                    .map(|k| keystroke_hint(k.modifiers(), k.key(), os))
                    .collect::<Vec<_>>()
                    .join(" ")
            })
            .rfind(|hint| own.contains(hint))
    }
}

/// Whether `action`, bound to a key, would take it from `focus`: a key bound to nothing (a shell
/// tab's own keys) always does; a registered action while it is available; another while
/// something there handles it.
fn would_run(action: &dyn Action, focus: &FocusHandle, window: &Window, cx: &App) -> bool {
    if action.as_any().is::<NoAction>() {
        return true;
    }
    match spec_of(action) {
        Some(spec) => spec.is_available_in(focus, window, cx),
        None => window.is_action_available_in(action, focus),
    }
}

/// A chord in GPUI syntax (`secondary-shift-g`) written the way this OS shows it: "⇧⌘G" on
/// macOS, "Ctrl+Shift+G" on Linux ([`keystroke_hint`]). For key hints in tooltips and notes.
pub fn key_hint(keys: &str) -> String {
    let os = if cfg!(target_os = "macos") {
        OperatingSystem::Mac
    } else {
        OperatingSystem::Linux
    };
    key_hint_for(keys, os)
}

/// [`key_hint`] for `os`.
pub(super) fn key_hint_for(keys: &str, os: OperatingSystem) -> String {
    match Keystroke::parse_with_os(keys, os) {
        Ok(keystroke) => keystroke_hint(&keystroke.modifiers, &keystroke.key, os),
        Err(_) => keys.to_owned(),
    }
}

/// A keystroke as the OS's own menus write it. macOS: the modifier glyphs in Apple's order
/// (⌃⌥⇧⌘) and glyphs for named keys (⇞ ⇟ ↖ ↘ ␣ ⏎ ⎋ ⌫ ⌦ ⇥ and the arrows), with nothing between
/// them. Linux: modifier and key names joined by "+" (`Ctrl+Shift+PageUp`).
pub fn keystroke_hint(modifiers: &Modifiers, key: &str, os: OperatingSystem) -> String {
    let mac = os == OperatingSystem::Mac;
    let mut parts: Vec<&str> = Vec::new();
    for (on, glyph, name) in [
        (modifiers.control, "⌃", "Ctrl"),
        (modifiers.alt, "⌥", "Alt"),
        (modifiers.shift, "⇧", "Shift"),
        (modifiers.platform, "⌘", "Super"),
        (modifiers.function, "fn", "Fn"),
    ] {
        if on {
            parts.push(if mac { glyph } else { name });
        }
    }
    let named = match (key, mac) {
        ("pageup", true) => Some("⇞"),
        ("pagedown", true) => Some("⇟"),
        ("home", true) => Some("↖"),
        ("end", true) => Some("↘"),
        ("space", true) => Some("␣"),
        ("enter", true) => Some("⏎"),
        ("escape", true) => Some("⎋"),
        ("backspace", true) => Some("⌫"),
        ("delete", true) => Some("⌦"),
        ("tab", true) => Some("⇥"),
        ("up", true) => Some("↑"),
        ("down", true) => Some("↓"),
        ("left", true) => Some("←"),
        ("right", true) => Some("→"),
        ("pageup", false) => Some("PageUp"),
        ("pagedown", false) => Some("PageDown"),
        ("escape", false) => Some("Esc"),
        _ => None,
    };
    let key = match named {
        Some(name) => name.to_owned(),
        None => {
            // A letter or symbol in capitals (as on the keycap); a named key capitalized
            // (`Home`, `Enter`, `F5`).
            let mut chars = key.chars();
            match chars.next() {
                Some(first) => first.to_uppercase().chain(chars).collect(),
                None => String::new(),
            }
        }
    };
    parts.push(&key);
    parts.join(if mac { "" } else { "+" })
}

/// Every action, in menu order.
#[cfg_attr(
    not(any(test, feature = "automation")),
    expect(dead_code, reason = "used by the command palette (#29) and automation")
)]
pub fn actions() -> &'static [ActionSpec] {
    &REGISTRY
}

/// The action named `name` (`workspace::OpenView`).
pub fn find(name: &str) -> Option<&'static ActionSpec> {
    REGISTRY.iter().find(|spec| spec.name == name)
}

/// The label of action `A`, for a menu item.
pub fn label<A: Action>() -> &'static str {
    find(A::name_for_type()).map_or(A::name_for_type(), |spec| spec.label)
}

/// The spec of `action`'s type.
pub fn spec_of(action: &dyn Action) -> Option<&'static ActionSpec> {
    REGISTRY.iter().find(|spec| spec.matches(action))
}

/// The actions available from the focused element now, for a command palette.
#[cfg_attr(
    not(test),
    expect(dead_code, reason = "used by the command palette (#29) and automation")
)]
pub fn available<'a>(
    window: &'a Window,
    cx: &'a App,
) -> impl Iterator<Item = &'static ActionSpec> + 'a {
    REGISTRY
        .iter()
        .filter(move |spec| spec.is_available(window, cx))
}

/// The actions available from `focus` (the element focused before a palette opened).
pub fn available_in<'a>(
    focus: &'a FocusHandle,
    window: &'a Window,
    cx: &'a App,
) -> impl Iterator<Item = &'static ActionSpec> + 'a {
    REGISTRY
        .iter()
        .filter(move |spec| spec.is_available_in(focus, window, cx))
}

/// Builds the action `name` from JSON `args` and dispatches it from the focused element, as
/// its key binding would (from the workspace's target when nothing is focused), after the
/// availability and guard checks. Names outside the registry
/// are built by GPUI, so library actions work too (without guards).
#[cfg_attr(
    not(any(test, feature = "automation")),
    expect(dead_code, reason = "used by the command palette (#29) and automation")
)]
pub fn dispatch(
    name: &str,
    args: Value,
    window: &mut Window,
    cx: &mut App,
) -> Result<(), ActionError> {
    let action = match find(name) {
        Some(spec) => spec.build(args)?,
        None => {
            if !cx.all_action_names().contains(&name) {
                return Err(ActionError::Unknown(name.to_owned()));
            }
            let data = (!args.is_null()).then_some(args);
            cx.build_action(name, data)
                .map_err(|e| ActionError::InvalidArgs {
                    action: name.to_owned(),
                    message: e.to_string(),
                })?
        }
    };
    // With nothing focused, from the workspace's target, as a click would.
    let focus = window.focused(cx).or_else(|| installed_target(cx));
    match focus {
        Some(focus) => dispatch_in(&focus, &*action, window, cx),
        None => Err(ActionError::NotAvailable(name.to_owned())),
    }
}

/// Checks `action` and dispatches it from `focus`, synchronously: the path every click takes,
/// and the one a palette uses with the element focused before it opened.
pub fn dispatch_in(
    focus: &FocusHandle,
    action: &dyn Action,
    window: &mut Window,
    cx: &mut App,
) -> Result<(), ActionError> {
    check_in(focus, action, window, cx)?;
    focus.dispatch_action(action, window, cx);
    Ok(())
}

/// The checks [`dispatch_in`] makes, without dispatching: whether `action` would be handled
/// from `focus`, and whether its guard lets it through. The palette asks before it closes, so a
/// refusal stays on screen beside what was typed.
pub fn check_in(
    focus: &FocusHandle,
    action: &dyn Action,
    window: &Window,
    cx: &App,
) -> Result<(), ActionError> {
    let spec = spec_of(action);
    let handled = match spec {
        Some(spec) if spec.scope == Scope::App => true,
        _ => window.is_action_available_in(action, focus),
    };
    if !handled {
        return Err(ActionError::NotAvailable(action.name().to_owned()));
    }
    match spec {
        Some(spec) if !spec.is_enabled_in(focus, window, cx) => {
            Err(ActionError::NotAvailable(spec.name.to_owned()))
        }
        Some(spec) => guard(spec.type_id, cx).map_or(Ok(()), |g| (g.validate)(action, cx)),
        None => Ok(()),
    }
}

/// Checks and dispatches `action` from the workspace's focus target (see [`install`]), or from
/// the focused element in a window without one.
pub fn perform(action: &dyn Action, window: &mut Window, cx: &mut App) -> Result<(), ActionError> {
    let target = installed_target(cx).or_else(|| window.focused(cx));
    match target {
        Some(focus) => dispatch_in(&focus, action, window, cx),
        None => Err(ActionError::NotAvailable(action.name().to_owned())),
    }
}

/// A click handler that performs `action`: what every control in `ui/` uses, so a click is
/// exactly its action. A refusal is logged and shown ([`report_refusal`]): the control was
/// drawn from older state.
pub fn on_click<E: ?Sized, A: Action>(action: A) -> impl Fn(&E, &mut Window, &mut App) + 'static {
    move |_, window, cx| {
        if let Err(e) = perform(&action, window, cx) {
            report_refusal(&e, cx);
        }
    }
}

/// Logs `error` and tells the person why their click did nothing, in the installed workspace's
/// notice.
pub fn report_refusal(error: &ActionError, cx: &mut App) {
    tracing::warn!("{error}");
    let workspace = cx
        .try_global::<Installed>()
        .and_then(|installed| installed.owner.as_ref()?.upgrade())
        .and_then(|owner| owner.downcast::<super::workspace::Workspace>().ok());
    if let Some(workspace) = workspace {
        let why = error.for_person();
        workspace.update(cx, |ws, cx| ws.refuse(why, cx));
    }
}

/// [`on_click`] for a control that answers something other than the workspace (a dialog's
/// button): `action` is dispatched from `focus`, a node inside that thing.
pub fn on_click_in<E: ?Sized, A: Action>(
    focus: FocusHandle,
    action: A,
) -> impl Fn(&E, &mut Window, &mut App) + 'static {
    move |_, window, cx| {
        if let Err(e) = dispatch_in(&focus, &action, window, cx) {
            report_refusal(&e, cx);
        }
    }
}

/// [`on_click_in`] for an action chosen at draw time.
pub fn on_click_dyn_in<E: ?Sized>(
    focus: FocusHandle,
    action: Box<dyn Action>,
) -> impl Fn(&E, &mut Window, &mut App) + 'static {
    move |_, window, cx| {
        if let Err(e) = dispatch_in(&focus, action.as_ref(), window, cx) {
            report_refusal(&e, cx);
        }
    }
}

/// [`on_click`] that also hands a refusal to `refused`, for a control drawn from state that may
/// be older than the click (a menu left open), so the user learns why nothing happened.
pub fn on_click_or<E: ?Sized>(
    action: Box<dyn Action>,
    refused: impl Fn(&dyn Action, &ActionError, &mut App) + 'static,
) -> impl Fn(&E, &mut Window, &mut App) + 'static {
    move |_, window, cx| {
        if let Err(e) = perform(&*action, window, cx) {
            tracing::warn!("{e}");
            refused(&*action, &e, cx);
        }
    }
}

/// [`on_click`] for a control inside another clickable element (a button on a row): the click
/// stops there. It stops after the action ran: dispatching an action resets GPUI's
/// propagation flag, which would undo a stop made before it.
pub fn on_click_contained<E: ?Sized, A: Action>(
    action: A,
) -> impl Fn(&E, &mut Window, &mut App) + 'static {
    let perform = on_click(action);
    move |event, window, cx| {
        perform(event, window, cx);
        cx.stop_propagation();
    }
}

/// [`on_click`] for a press that something around the control also handles (a row's right-click,
/// which selects the row and then opens its context menu): the press goes on. Dispatching an
/// action marks the event handled, which would stop it here.
pub fn on_click_passing<E: ?Sized, A: Action>(
    action: A,
) -> impl Fn(&E, &mut Window, &mut App) + 'static {
    let perform = on_click(action);
    move |event, window, cx| {
        perform(event, window, cx);
        cx.propagate();
    }
}

/// Binds every action's default keys. Call once at startup, before opening windows.
pub fn init(cx: &mut App) {
    let parse =
        |c: &str| Rc::new(KeyBindingContextPredicate::parse(c).expect("static key context parses"));
    let mut bindings = Vec::new();
    for spec in REGISTRY.iter() {
        let context = spec.key_context.map(parse);
        for keys in spec.keys {
            match KeyBinding::load(keys, (spec.probe)(), context.clone(), false, None, cx) {
                Ok(binding) => bindings.push(binding),
                Err(e) => tracing::error!(action = spec.name, keys, "invalid key binding: {e}"),
            }
        }
        // Cmd-W closes the window when no dock tab is shown: Close Dock Tab, bound to it later
        // (so first in precedence), is bound only while a tab is shown, and the key falls
        // through to this. Not in the spec's keys, so menus and the palette show Shift-Cmd-W.
        if spec.type_id == TypeId::of::<CloseWindow>() {
            push(
                &mut bindings,
                CLOSE_WINDOW_FALLBACK,
                (spec.probe)(),
                &context,
                cx,
            );
        }
        // The list's arrows also work in a window holding only a list (as in view tests).
        if spec.scope == Scope::List && spec.key_context == Some(PLAIN) {
            for keys in spec.keys {
                if let Ok(binding) = KeyBinding::load(
                    keys,
                    (spec.probe)(),
                    Some(parse(LIST_ALONE)),
                    false,
                    None,
                    cx,
                ) {
                    bindings.push(binding);
                }
            }
        }
    }
    // Keys the shell in a shell tab gets instead of the app.
    let terminal = Some(parse(TERMINAL));
    // Linux terminals close their tab on Ctrl+Shift+W: so does a shell tab, over Close Window.
    for keys in TERMINAL_CLOSE_TAB {
        push(&mut bindings, keys, Box::new(CloseActiveTab), &terminal, cx);
    }
    for keys in TERMINAL_PASSTHROUGH {
        match KeyBinding::load(keys, Box::new(NoAction), terminal.clone(), false, None, cx) {
            Ok(binding) => bindings.push(binding),
            Err(e) => tracing::error!(keys, "invalid terminal key: {e}"),
        }
    }
    // Once the shell ended, Tab goes on to the tab's buttons and the next pane, and the page keys
    // scroll what it printed. Later than the keys above, so first in precedence. Every other key
    // stays the tab's: one meant for the program as it ends must not act on the app.
    let ended = Some(parse(ENDED_SHELL));
    let ended_keys: [(&str, Box<dyn Action>); 4] = [
        ("tab", Box::new(FocusNextPane)),
        ("shift-tab", Box::new(FocusPreviousPane)),
        ("pageup", Box::new(ScrollPageUp)),
        ("pagedown", Box::new(ScrollPageDown)),
    ];
    for (keys, action) in ended_keys {
        push(&mut bindings, keys, action, &ended, cx);
    }
    // The pane toggles are the window's, not a text field's: typing in a field never collapses a
    // pane, whichever keys the field's own editing binds.
    let field = Some(parse(TEXT_FIELD));
    for keys in PANE_TOGGLE_KEYS {
        push(&mut bindings, keys, Box::new(NoAction), &field, cx);
    }
    // In a confirmation whose OK ends sessions, Enter cancels, as Escape does: that dialog's own
    // keys are off, and these answer for it. So it does on any confirmation's focused Cancel.
    for keys in ["enter", "escape"] {
        bindings.push(KeyBinding::new(
            keys,
            Cancel,
            Some(super::confirm::DEFAULT_CANCEL),
        ));
    }
    // A confirmation's third button takes its own Enter, which the dialog would confirm with.
    bindings.push(KeyBinding::new(
        "enter",
        NoAction,
        Some(super::confirm::OWN_ENTER),
    ));
    // On a focused background sign-in switch Enter is the switch's own: the Settings dialog binds
    // it to Confirm, which would take it before the switch sees it. The deeper context wins, and
    // no binding there lets the key through. Consent still comes from the switch's handler alone.
    bindings.push(KeyBinding::new(
        "enter",
        NoAction,
        Some(super::settings_view::SIGN_IN_SWITCH_KEYS),
    ));
    // Let the focused chart's key listener move its readout before Home can switch
    // cards or the workspace can select a row in a list behind the chart.
    for key in ["left", "right", "home", "end"] {
        bindings.push(KeyBinding::new(key, NoAction, Some(SPARKLINE)));
    }
    // The shortcut shown in both list headers works from the rows in either keymap.
    // Keep the workspace-wide Find shortcut and the terminal keymap's wider alias.
    bindings.push(KeyBinding::new("/", FocusFilter, Some(LIST_ALONE)));
    // The optional terminal-style keys come last, so they are the latest bindings of their actions.
    super::keymap::bind(&mut bindings, cx);
    super::confirm::init(cx);
    cx.bind_keys(bindings);
}

/// Loads `keys` for `action` in `context` into `bindings`, logging a key that does not parse.
fn push(
    bindings: &mut Vec<KeyBinding>,
    keys: &str,
    action: Box<dyn Action>,
    context: &Option<Rc<KeyBindingContextPredicate>>,
    cx: &App,
) {
    let name = action.name();
    match KeyBinding::load(keys, action, context.clone(), false, None, cx) {
        Ok(binding) => bindings.push(binding),
        Err(e) => tracing::error!(action = name, keys, "invalid key binding: {e}"),
    }
}

/// A type-erased `enabled` check.
type Enabled = Rc<dyn Fn(&App) -> bool>;
/// An enabled check at a particular dispatch origin, including a palette's previous focus.
type EnabledIn = Rc<dyn Fn(&FocusHandle, &Window, &App) -> bool>;
/// A type-erased `validate` check.
type Validate = Rc<dyn Fn(&dyn Action, &App) -> Result<(), ActionError>>;

/// A guard's availability and argument checks.
struct Guard {
    enabled: Enabled,
    enabled_in: Option<EnabledIn>,
    validate: Validate,
}

/// What the workspace installs: where clicks dispatch from, and the guards.
struct Installed {
    target: Option<FocusHandle>,
    guards: HashMap<TypeId, Guard>,
    /// The view the guards belong to, which shows a refused click's reason.
    owner: Option<AnyWeakEntity>,
}

impl Global for Installed {}

fn installed_target(cx: &App) -> Option<FocusHandle> {
    cx.try_global::<Installed>()?.target.clone()
}

fn guard(type_id: TypeId, cx: &App) -> Option<&Guard> {
    cx.try_global::<Installed>()?.guards.get(&type_id)
}

/// Guards over view `V` (held weakly): per action, `enabled` (whatever the arguments) and
/// `validate` (these arguments). Built by the workspace and handed to [`install`].
pub struct Guards<V: 'static> {
    view: WeakEntity<V>,
    guards: HashMap<TypeId, Guard>,
}

impl<V: 'static> Guards<V> {
    pub fn new(view: WeakEntity<V>) -> Self {
        Self {
            view,
            guards: HashMap::new(),
        }
    }

    /// Guards action `A`. With the view gone, `A` is disabled.
    pub fn add<A: Action>(
        mut self,
        enabled: fn(&V, &App) -> bool,
        validate: fn(&V, &A, &App) -> Result<(), ActionError>,
    ) -> Self {
        let view = self.view.clone();
        let enabled_view = view.clone();
        self.guards.insert(
            TypeId::of::<A>(),
            Guard {
                enabled: Rc::new(move |cx| {
                    enabled_view
                        .upgrade()
                        .is_some_and(|v| enabled(v.read(cx), cx))
                }),
                enabled_in: None,
                validate: Rc::new(move |action, cx| {
                    let Some(action) = action.as_any().downcast_ref::<A>() else {
                        return Ok(());
                    };
                    match view.upgrade() {
                        Some(v) => validate(v.read(cx), action, cx),
                        None => Err(ActionError::unavailable::<A>()),
                    }
                }),
            },
        );
        self
    }

    /// Guards action `A` with an `enabled` check only.
    pub fn when<A: Action>(self, enabled: fn(&V, &App) -> bool) -> Self {
        self.add::<A>(enabled, |_, _, _| Ok(()))
    }

    /// Like [`Self::when`], with an enabled check for dispatch from a specific focus handle.
    pub fn when_in<A: Action>(
        self,
        enabled: fn(&V, &App) -> bool,
        enabled_in: fn(&V, &FocusHandle, &Window, &App) -> bool,
    ) -> Self {
        let view = self.view.clone();
        let mut guards = self.when::<A>(enabled);
        guards
            .guards
            .get_mut(&TypeId::of::<A>())
            .unwrap()
            .enabled_in = Some(Rc::new(move |focus, window, cx| {
            view.upgrade()
                .is_some_and(|v| enabled_in(v.read(cx), focus, window, cx))
        }));
        guards
    }
}

/// Installs `guards` and the focus `target` clicks dispatch from (the workspace's), replacing
/// earlier ones: Flint has one main window.
pub fn install<V: 'static>(target: FocusHandle, guards: Guards<V>, cx: &mut App) {
    cx.set_global(Installed {
        target: Some(target),
        owner: Some(guards.view.into()),
        guards: guards.guards,
    });
}

/// A view's action handler: the same signature as a GPUI action listener.
pub type Handler<V, A> = fn(&mut V, &A, &mut Window, &mut Context<V>);

/// Where a view's handlers get registered. A view lists its handlers once, in a function
/// generic over this trait, and that list serves both its own root element ([`OnView`]) and the
/// workspace, which forwards the view's actions to it from anywhere in the window
/// ([`Forward`]).
pub trait Bind<V: 'static>: Sized {
    fn bind<A: Action>(self, handler: Handler<V, A>) -> Self;
}

/// Registers a view's handlers on its own root element.
pub struct OnView<'a, E, V: 'static> {
    element: E,
    cx: &'a Context<'a, V>,
}

impl<'a, E: InteractiveElement, V: 'static> OnView<'a, E, V> {
    pub fn new(element: E, cx: &'a Context<'a, V>) -> Self {
        Self { element, cx }
    }

    pub fn into_element(self) -> E {
        self.element
    }
}

impl<E: InteractiveElement, V: 'static> Bind<V> for OnView<'_, E, V> {
    fn bind<A: Action>(self, handler: Handler<V, A>) -> Self {
        let element = self.element.on_action(self.cx.listener(handler));
        Self {
            element,
            cx: self.cx,
        }
    }
}

/// Registers a child view's handlers on an ancestor's element, running them on that view. It
/// holds the view weakly, so the last drawn frame does not keep a closed view alive. With no
/// view (none is open) it registers nothing, so the actions are not available.
pub struct Forward<E, V: 'static> {
    element: E,
    view: Option<WeakEntity<V>>,
}

impl<E: InteractiveElement, V: 'static> Forward<E, V> {
    pub fn new(element: E, view: Option<&Entity<V>>) -> Self {
        Self {
            element,
            view: view.map(Entity::downgrade),
        }
    }

    pub fn into_element(self) -> E {
        self.element
    }
}

impl<E: InteractiveElement, V: 'static> Bind<V> for Forward<E, V> {
    fn bind<A: Action>(self, handler: Handler<V, A>) -> Self {
        let Some(view) = self.view else {
            return self;
        };
        let target = view.clone();
        let element =
            self.element
                .on_action(move |action: &A, window: &mut Window, cx: &mut App| {
                    // The view closed since this frame was drawn: nothing to do.
                    let _ = target.update(cx, |view, cx| handler(view, action, window, cx));
                });
        Self {
            element,
            view: Some(view),
        }
    }
}

/// [`Forward`] to the view `current` finds on `owner` when an action comes, rather than the
/// one drawn: an action that follows a change of view before the next frame (a key, or an
/// automation step, right after selecting another row) reaches the new view. Without a view
/// open when drawn, the actions are not handled here.
pub struct ForwardCurrent<E, W: 'static, V: 'static> {
    element: E,
    owner: WeakEntity<W>,
    current: CurrentView<W, V>,
    open: bool,
}

/// The view of `W` an action goes to now, if it may act.
type CurrentView<W, V> = for<'a> fn(&'a W, &App) -> Option<&'a Entity<V>>;

impl<E: InteractiveElement, W: 'static, V: 'static> ForwardCurrent<E, W, V> {
    pub fn new(element: E, open: bool, cx: &Context<W>, current: CurrentView<W, V>) -> Self {
        Self {
            element,
            owner: cx.weak_entity(),
            current,
            open,
        }
    }

    pub fn into_element(self) -> E {
        self.element
    }
}

impl<E: InteractiveElement, W: 'static, V: 'static> Bind<V> for ForwardCurrent<E, W, V> {
    fn bind<A: Action>(self, handler: Handler<V, A>) -> Self {
        if !self.open {
            return self;
        }
        let owner = self.owner.clone();
        let current = self.current;
        let element =
            self.element
                .on_action(move |action: &A, window: &mut Window, cx: &mut App| {
                    let Some(owner) = owner.upgrade() else {
                        return;
                    };
                    // The view closed since this frame was drawn, or is covered: nothing to do.
                    let Some(view) = current(owner.read(cx), cx).cloned() else {
                        return;
                    };
                    view.update(cx, |view, cx| handler(view, action, window, cx));
                });
        Self { element, ..self }
    }
}

/// The workspace's key context.
pub const WORKSPACE: &str = "Workspace";
/// Plain keys (arrows, Esc) work in the window, but not while typing in a field.
const PLAIN: &str = "Workspace && !Input";
/// On the cluster overview, outside a text field.
const DASHBOARD_PLAIN: &str = "Dashboard && !Input";
/// The home screen's key context.
pub const HOME: &str = "Home";
/// A focused history chart on a card or in the detail pane.
pub const SPARKLINE: &str = "Sparkline";
/// Plain keys on the home screen, outside a text field.
const HOME_PLAIN: &str = "Home && !Input";
/// A focused cross-cluster problem row: its menu key, and R where it can be recorded.
pub const PROBLEM_ROW: &str = "ProblemRow";
/// Plain keys on a recordable problem row, outside a text field.
const PROBLEM_ROW_PLAIN: &str = "ProblemRow && !Input";
/// The same, for the list: deeper than the workspace, so it wins there.
const LIST_ALONE: &str = "ResourceList && !Input";
/// The port-forward panel's key context.
pub const PORT_FORWARDS: &str = "PortForwards";
/// Show Row Menu applies to both the resource list and the forwards panel.
const ROW_MENU: &str = "(ResourceList || PortForwards || ProblemRow) && !Input";
/// The list's text filter.
const LIST_FILTER: &str = "ResourceList > Input";
/// The bottom dock's key context.
pub const DOCK: &str = "Dock";
pub const HELM_TEXT: &str = "HelmText";
/// The Helm releases tab, and the same while it shows text to find in and copy.
pub const HELM_TAB: &str = "HelmReleases";
pub const HELM_TAB_TEXT: &str = "HelmReleases HelmText";
const HELM_LIST: &str = "HelmReleases && !Input";
/// The set dashboard's Helm matrix.
const SET_HELM: &str = "SetHelm";
const HELM_FIND_INPUT: &str = "HelmText > Input";
/// A log tab's key context.
pub const LOG_VIEW: &str = "LogView";
/// A shell tab's key context.
pub const TERMINAL: &str = "Terminal";
/// The same once the shell ended: Tab and the page keys are the app's again.
pub const TERMINAL_ENDED: &str = "Terminal TerminalEnded";
/// The identifier [`TERMINAL_ENDED`] adds.
const ENDED_SHELL: &str = "TerminalEnded";
/// Plain keys in a log tab, but not while typing in its search field.
const LOG_PLAIN: &str = "LogView && !Input";
/// Keys meant for the log tab's search field itself (Esc), which the field passes on.
const LOG_SEARCH: &str = "LogView > Input";
/// The command palette's key context.
pub const PALETTE: &str = "CommandPalette";
/// Keys the palette takes from its own search field (the arrows, Enter, Esc), over the field's.
const PALETTE_INPUT: &str = "CommandPalette > Input";
/// The namespace picker's key context.
pub const NAMESPACE_PICKER: &str = "NamespacePicker";
/// Keys the picker keeps for moving between its controls, also over its text field's.
const NAMESPACE_PICKER_KEYS: &str = "NamespacePicker || (NamespacePicker > Input)";
/// A focused text field, where gpui-component handles Cut, Copy, Paste and Select All.
const TEXT_FIELD: &str = "Input";
/// The cluster sidebar's key context, while it has focus.
pub const SIDEBAR: &str = "ClusterSidebar";
/// A button or checkbox inside the cluster sidebar: Enter and Space belong to it, not the rows.
pub const SIDEBAR_BUTTON: &str = "SidebarButton";
/// The search field hands its arrows and Enter to the visible cluster rows.
pub const CLUSTER_FILTER: &str = "ClusterFilter";
/// The Recordings screen, outside a text field.
const RECORDINGS_PLAIN: &str = "Recordings && !Input";
/// The Action Log screen's key context, while it has focus.
pub const ACTION_LOG: &str = "ActionLog";
/// The Action Log screen, outside a text field.
const ACTION_LOG_PLAIN: &str = "ActionLog && !Input";
const COMPARE_PLAIN: &str = "Compare && !Input";
/// Tab between panes: outside text fields, and in the cluster filter, which is a stop of its own.
const PANE_KEYS: &str = "(Workspace && !Input) || (ClusterFilter > Input)";
/// The sidebar's rows without its filter or buttons, where Space types a space or clicks a button.
const SIDEBAR_ROW_KEYS: &str = "ClusterSidebar && !Input && !SidebarButton";
const SIDEBAR_KEYS: &str =
    "(ClusterSidebar && !Input && !SidebarButton) || (ClusterFilter > Input)";
/// The navigation's key context, while it has focus.
pub const NAVIGATION: &str = "Navigation";
/// Plain keys in the navigation: deeper than the workspace's, so they win there.
const NAVIGATION_PLAIN: &str = "Navigation && !Input";

fn build_unit<A: Action + Default>(args: Value) -> Result<Box<dyn Action>, String> {
    match args {
        Value::Null => Ok(Box::new(A::default())),
        Value::Object(map) if map.is_empty() => Ok(Box::new(A::default())),
        _ => Err("takes no arguments".to_owned()),
    }
}

fn build_with<A: Action + DeserializeOwned>(args: Value) -> Result<Box<dyn Action>, String> {
    serde_json::from_value::<A>(args)
        .map(|a| Box::new(a) as Box<dyn Action>)
        .map_err(|e| e.to_string())
}

fn probe<A: Action + Default>() -> Box<dyn Action> {
    Box::new(A::default())
}

fn build_confirm(args: Value) -> Result<Box<dyn Action>, String> {
    build_unit::<Cancel>(args).map(|_| Box::new(Confirm { secondary: false }) as Box<dyn Action>)
}

fn probe_confirm() -> Box<dyn Action> {
    Box::new(Confirm { secondary: false })
}

/// A spec under construction; see `REGISTRY`.
struct Spec(ActionSpec);

impl Spec {
    fn unit<A: Action + Default>(label: &'static str, description: &'static str) -> Self {
        Spec(ActionSpec {
            name: A::name_for_type(),
            label,
            description,
            category: Category::Flint,
            scope: Scope::Workspace,
            visibility: Visibility::Palette,
            args: &[],
            keys: &[],
            key_context: None,
            type_id: TypeId::of::<A>(),
            build: build_unit::<A>,
            probe: probe::<A>,
        })
    }

    fn with_args<A: Action + Default + DeserializeOwned>(
        label: &'static str,
        description: &'static str,
        args: &'static [Arg],
    ) -> Self {
        let mut spec = Self::unit::<A>(label, description);
        spec.0.args = args;
        spec.0.build = build_with::<A>;
        spec
    }

    /// The dialog's Confirm, which has no `Default`.
    fn confirm() -> Self {
        Spec(ActionSpec {
            name: Confirm::name_for_type(),
            label: "Confirm",
            description: "Confirm the open dialog.",
            category: Category::Flint,
            scope: Scope::Dialog,
            visibility: Visibility::Palette,
            args: &[],
            keys: &[],
            key_context: None,
            type_id: TypeId::of::<Confirm>(),
            build: build_confirm,
            probe: probe_confirm,
        })
    }

    fn of(mut self, category: Category, scope: Scope) -> Self {
        self.0.category = category;
        self.0.scope = scope;
        self
    }

    fn keys(mut self, keys: &'static [&'static str], context: Option<&'static str>) -> Self {
        self.0.keys = keys;
        self.0.key_context = context;
        self
    }

    fn hidden(mut self) -> Self {
        self.0.visibility = Visibility::Hidden;
        self
    }
}

const fn arg(name: &'static str, description: &'static str, kind: ArgKind) -> Arg {
    Arg {
        name,
        description,
        required: true,
        kind,
    }
}

const HOME_COLUMN: &[Arg] = &[arg(
    "column",
    "health, name, coverage, problems, cpu, memory or updated",
    ArgKind::Choice(&[
        "health", "name", "coverage", "problems", "cpu", "memory", "updated",
    ]),
)];
const HOME_COVERAGE: &[Arg] = &[arg(
    "coverage",
    "all, not-checked, checked, partial, starting, sign-in or unavailable",
    ArgKind::Choice(&[
        "all",
        "not-checked",
        "checked",
        "partial",
        "starting",
        "sign-in",
        "unavailable",
    ]),
)];
const HOME_VERSION: &[Arg] = &[arg("version", "major.minor, unread or all", ArgKind::Text)];
const HOME_SEVERITY: &[Arg] = &[arg(
    "severity",
    "critical or warning",
    ArgKind::Choice(&["critical", "warning"]),
)];
const PROBLEM: &[Arg] = &[arg("problem", "go to a problem…", ArgKind::Text)];
const CLUSTER: &[Arg] = &[arg("cluster", "kubeconfig context name", ArgKind::Cluster)];
const SIDEBAR_PIN: &[Arg] = &[
    arg("cluster", "kubeconfig context name", ArgKind::Cluster),
    arg("pinned", "true or false", ArgKind::Bool),
];
const FOLLOW_ID: &[Arg] = &[arg("id", "the followed rollout's line", ArgKind::Number)];
const WRITE_NOTICE_ID: &[Arg] = &[arg("id", "the write's notice", ArgKind::Number)];
const ALERT_FILTER: &[Arg] = &[
    arg(
        "field",
        "alert filter",
        ArgKind::Choice(&["Cluster", "Set", "Namespace", "Severity", "State"]),
    ),
    Arg {
        name: "value",
        description: "selected value, or omit to show all",
        required: false,
        kind: ArgKind::Text,
    },
];
const ALERT: &[Arg] = &[arg("tag", "the alert's tag", ArgKind::Text)];
const SINCE_CLUSTER: &[Arg] = &[arg(
    "cluster",
    "the cluster's context name, or * for the fleet-wide summaries",
    ArgKind::Text,
)];
const ALERTS: &[Arg] = &[arg("tags", "the alerts' tags", ArgKind::List)];
const SNOOZE_ALERT: &[Arg] = &[
    arg("tag", "the alert's tag", ArgKind::Text),
    Arg {
        name: "hours",
        description: "1, 4 or 24; 1 when left out",
        required: false,
        kind: ArgKind::Number,
    },
];
const CLUSTER_ALERTS: &[Arg] = &[
    arg("cluster", "kubeconfig context name", ArgKind::Cluster),
    arg(
        "choice",
        "default, on or off",
        ArgKind::Choice(&["default", "on", "off"]),
    ),
];
const SETTINGS_SECTION: &[Arg] = &[arg(
    "section",
    "appearance, alerts, watching, thresholds, cluster_overrides, logs, paths, safety, network \
     or webhook",
    ArgKind::Choice(&[
        "appearance",
        "alerts",
        "watching",
        "thresholds",
        "cluster_overrides",
        "logs",
        "paths",
        "safety",
        "network",
        "webhook",
    ]),
)];
const THRESHOLD_METRICS: &[&str] = &[
    "cpu_percent",
    "memory_percent",
    "warning_events_last_hour",
    "pending_pod_seconds",
    "pending_helm_seconds",
    "gitops_seconds",
];
const EDIT_THRESHOLD: &[Arg] = &[
    Arg {
        name: "cluster",
        description: "kubeconfig context name; the global value when left out",
        required: false,
        kind: ArgKind::Cluster,
    },
    arg(
        "metric",
        "cpu_percent, memory_percent, warning_events_last_hour, \
         pending_pod_seconds, pending_helm_seconds or gitops_seconds",
        ArgKind::Choice(THRESHOLD_METRICS),
    ),
    Arg {
        name: "value",
        description: "a whole number; left out or empty to follow the level below",
        required: false,
        kind: ArgKind::Text,
    },
];
const TYPE_THRESHOLD: &[Arg] = &[
    Arg {
        name: "cluster",
        description: "kubeconfig context name; the global value when left out",
        required: false,
        kind: ArgKind::Cluster,
    },
    arg(
        "metric",
        "cpu_percent, memory_percent, warning_events_last_hour, \
         pending_pod_seconds, pending_helm_seconds or gitops_seconds",
        ArgKind::Choice(THRESHOLD_METRICS),
    ),
];
const EDIT_CLUSTER_ALERTS: &[Arg] = &[
    arg("cluster", "kubeconfig context name", ArgKind::Cluster),
    arg(
        "choice",
        "default, on or off",
        ArgKind::Choice(&["default", "on", "off"]),
    ),
];
const EDIT_CLUSTER_WATCH_MODE: &[Arg] = &[
    arg("cluster", "kubeconfig context name", ArgKind::Cluster),
    arg(
        "mode",
        "default, all or on_view",
        ArgKind::Choice(&["default", "all", "on_view"]),
    ),
];
const EDIT_CLUSTER_KEEP_WATCHING: &[Arg] = &[
    arg("cluster", "kubeconfig context name", ArgKind::Cluster),
    arg("enabled", "true or false", ArgKind::Bool),
];
const EDIT_CLUSTER_AUTO_RECORD: &[Arg] = &[
    arg("cluster", "kubeconfig context name", ArgKind::Cluster),
    arg("enabled", "true or false", ArgKind::Bool),
];
const RESET_CLUSTER_OVERRIDES: &[Arg] =
    &[arg("cluster", "kubeconfig context name", ArgKind::Cluster)];
const ADD_CLUSTER_OVERRIDE: &[Arg] = &[Arg {
    name: "cluster",
    description: "kubeconfig context name; shows the list of clusters when left out",
    required: false,
    kind: ArgKind::Cluster,
}];
const EDIT_APPEARANCE: &[Arg] = &[arg(
    "appearance",
    "system, light or dark",
    ArgKind::Choice(&["system", "light", "dark"]),
)];
const EDIT_KEYMAP: &[Arg] = &[arg(
    "keymap",
    "default or terminal",
    ArgKind::Choice(&["default", "terminal"]),
)];
const EDIT_NOTIFICATIONS: &[Arg] = &[arg("enabled", "true or false", ArgKind::Bool)];
const EDIT_LOG_LINES: &[Arg] = &[arg("lines", "from 1000 to 1000000", ArgKind::Number)];
const EDIT_LOG_MIB: &[Arg] = &[arg("mib", "from 8 to 1024", ArgKind::Number)];
const EDIT_LOG_TOTAL: &[Arg] = &[arg("mib", "from 64 to 16384", ArgKind::Number)];
const EDIT_PATH: &[Arg] = &[arg(
    "path",
    "absolute folders separated by colons; empty uses the login shell's",
    ArgKind::Text,
)];
const KUBECONFIG_PATH: &[Arg] = &[arg(
    "path",
    "a kubeconfig file, absolute or under ~",
    ArgKind::Text,
)];
const EDIT_PROXY_URL: &[Arg] = &[arg(
    "url",
    "http://, socks5:// or socks5h://host:port; empty uses HTTPS_PROXY from the environment",
    ArgKind::Text,
)];
const EDIT_WEBHOOK_PRESET: &[Arg] = &[arg(
    "preset",
    "generic, slack or ntfy",
    ArgKind::Choice(&["generic", "slack", "ntfy"]),
)];
const EDIT_WEBHOOK_URL: &[Arg] = &[arg(
    "url",
    "the webhook's https:// URL; http:// only to this machine",
    ArgKind::Text,
)];
const WEBHOOK_INDEX: &[Arg] = &[arg(
    "index",
    "the webhook's place in the list, from 0",
    ArgKind::Number,
)];
const EDIT_NO_PROXY: &[Arg] = &[arg(
    "no_proxy",
    "hosts, domains, addresses or ranges reached without the proxy, separated by commas",
    ArgKind::Text,
)];
const EDIT_PROTECT_LOCAL: &[Arg] = &[arg("enabled", "true or false", ArgKind::Bool)];
const EDIT_WATCH_MODE: &[Arg] = &[arg(
    "mode",
    "all or on_view",
    ArgKind::Choice(&["all", "on_view"]),
)];
const PENDING_THRESHOLD: &[Arg] = &[
    Arg {
        name: "cluster",
        description: "kubeconfig context name; all clusters when left out",
        required: false,
        kind: ArgKind::Cluster,
    },
    Arg {
        name: "seconds",
        description: "seconds from 1 to 86400; clears the value when left out",
        required: false,
        kind: ArgKind::Number,
    },
];
const COMPARE_OBJECT: &[Arg] = &[
    arg("cluster", "kubeconfig context name", ArgKind::Cluster),
    arg("kind", "the kind, as plural or plural.group", ArgKind::Text),
    Arg {
        name: "namespace",
        description: "the object's namespace",
        required: false,
        kind: ArgKind::Namespace,
    },
    arg("name", "the object's name", ArgKind::Text),
];
const SET_NAME: &[Arg] = &[arg("name", "the cluster set's name", ArgKind::Text)];
const HOME_FLEET: &[Arg] = &[
    arg(
        "action",
        "restart or scale",
        ArgKind::Choice(&["restart", "scale"]),
    ),
    arg(
        "kind",
        "the workload's kind",
        ArgKind::Choice(&["deployments", "statefulsets", "daemonsets"]),
    ),
    arg("namespace", "the workload's namespace", ArgKind::Text),
    arg("name", "the workload's name", ArgKind::Text),
    arg(
        "clusters",
        "the clusters Home shows its problem on",
        ArgKind::List,
    ),
];
const SUPPRESSION: &[Arg] = &[arg("suppression", "the suppression's id", ArgKind::Text)];
const EXTERNAL_SECRETS_KIND: &[Arg] = &[arg(
    "kind",
    "which of the operator's kinds",
    ArgKind::Choice(&[
        "ExternalSecret",
        "ClusterExternalSecret",
        "SecretStore",
        "ClusterSecretStore",
    ]),
)];
const EXTERNAL_SECRETS_CLUSTER: &[Arg] = &[Arg {
    name: "cluster",
    description: "kubeconfig context name; every cluster of the set when left out",
    required: false,
    kind: ArgKind::Cluster,
}];
const EXTERNAL_SECRETS_ROW: &[Arg] =
    &[arg("row", "the root cause row's element id", ArgKind::Text)];
const EXTERNAL_SECRETS_LIST: &[Arg] = &[arg(
    "list",
    "`attention`, `stores` or a root cause row's element id",
    ArgKind::Text,
)];
const PROBLEM_ROW_ARG: &[Arg] = &[arg("row", "the problem row's element id", ArgKind::Text)];
const PROBLEM_LOGS: &[Arg] = &[
    arg("row", "the problem row's element id", ArgKind::Text),
    Arg {
        name: "previous",
        description: "true for the previous instance of the row's pod",
        required: false,
        kind: ArgKind::Bool,
    },
];
const SET_WORKLOAD_LOGS: &[Arg] = &[
    arg(
        "kind",
        "the workload's kind",
        ArgKind::Choice(&super::set_log_view::KIND_NAMES),
    ),
    arg("namespace", "the workload's namespace", ArgKind::Text),
    arg("name", "the workload's name", ArgKind::Text),
];
const HOME_PROBLEM: &[Arg] = &[
    arg("cluster", "kubeconfig context name", ArgKind::Cluster),
    arg(
        "category",
        "which count",
        ArgKind::Choice(&super::dashboard::held::COUNT_NAMES),
    ),
    Arg {
        name: "kind",
        description: "which kind of short workload or held object",
        required: false,
        kind: ArgKind::Choice(&super::dashboard::held::COUNT_KINDS),
    },
];
const SET_HELM_RELEASE: &[Arg] = &[
    arg("cluster", "the member", ArgKind::Text),
    arg("namespace", "the release's namespace", ArgKind::Text),
    arg("name", "the release's name", ArgKind::Text),
];
const SET_PROBLEM: &[Arg] = &[
    arg(
        "category",
        "which count",
        ArgKind::Choice(&super::dashboard::held::COUNT_NAMES),
    ),
    Arg {
        name: "cluster",
        description: "the member; every member when left out",
        required: false,
        kind: ArgKind::Cluster,
    },
    Arg {
        name: "kind",
        description: "which kind of short workload or held object",
        required: false,
        kind: ArgKind::Choice(&super::dashboard::held::COUNT_KINDS),
    },
];
const COMBINED_ROW: &[Arg] = &[
    arg("cluster", "kubeconfig context name", ArgKind::Cluster),
    arg("uid", "the object's uid", ArgKind::Text),
];
const COMBINED_COLUMN: &[Arg] = &[
    arg("key", "the column's key", ArgKind::Text),
    arg(
        "occurrence",
        "which column with that key, from 0",
        ArgKind::Number,
    ),
];
const CLUSTER_TAG: &[Arg] = &[
    arg("cluster", "kubeconfig context name", ArgKind::Cluster),
    arg(
        "tag",
        "the colour",
        ArgKind::Choice(&["blue", "purple", "teal", "green", "yellow", "red"]),
    ),
];
const DRAIN_OPTION: &[Arg] = &[arg(
    "option",
    "what the drain may also evict",
    ArgKind::Choice(&["delete_emptydir_data", "force"]),
)];
const NAMESPACE: &[Arg] = &[arg("namespace", "namespace name", ArgKind::Namespace)];
const KIND: &[Arg] = &[arg(
    "kind",
    "plural or plural.group: pods, deployments.apps",
    ArgKind::Kind,
)];
const PROBLEM_CATEGORY: &[Arg] = &[arg(
    "category",
    "which problem tile",
    ArgKind::Choice(&super::dashboard::CATEGORY_NAMES),
)];
const HELD_KIND: &[Arg] = &[arg(
    "kind",
    "which kind of held object",
    ArgKind::Choice(&super::dashboard::held::HELD_KINDS),
)];
const HISTORY_RANGE: &[Arg] = &[arg(
    "range",
    "the time window for CPU and memory history",
    ArgKind::Choice(&super::dashboard::HISTORY_RANGES),
)];
const SHORT_WORKLOAD_KIND: &[Arg] = &[arg(
    "kind",
    "which kind of short workload",
    ArgKind::Choice(&super::dashboard::SHORT_WORKLOAD_KINDS),
)];
const SECTION: &[Arg] = &[
    arg(
        "section",
        "section title as shown, or empty or #empty-groups for the empty groups row",
        ArgKind::Text,
    ),
    Arg {
        name: "more",
        description: "toggle the more row instead of the section header (default false)",
        required: false,
        kind: ArgKind::Bool,
    },
];
const PANE: &[Arg] = &[
    arg(
        "pane",
        "the pane",
        ArgKind::Choice(&["clusters", "navigation", "detail"]),
    ),
    arg("width", "width in points", ArgKind::Number),
];
const NAMESPACES: &[Arg] = &[arg(
    "namespaces",
    "namespace names; empty for all",
    ArgKind::List,
)];
const OBJECT: &[Arg] = &[
    arg(
        "kind",
        "plural or plural.group: pods, deployments.apps",
        ArgKind::Kind,
    ),
    Arg {
        name: "namespace",
        description: "namespace; leave out for cluster-scoped kinds",
        required: false,
        kind: ArgKind::Namespace,
    },
    arg("name", "object name", ArgKind::Text),
];
const RELATED_OBJECT: &[Arg] = &[
    Arg {
        name: "group",
        description: "API group; leave out for the core group",
        required: false,
        kind: ArgKind::Text,
    },
    arg(
        "kind",
        "kind, as the object names it: ReplicaSet",
        ArgKind::Text,
    ),
    Arg {
        name: "namespace",
        description: "namespace; leave out for cluster-scoped kinds",
        required: false,
        kind: ArgKind::Namespace,
    },
    arg("name", "object name", ArgKind::Text),
    Arg {
        name: "uid",
        description: "open it only if it still has this uid",
        required: false,
        kind: ArgKind::Text,
    },
];
const EXTERNAL_SECRET: &[Arg] = &[
    arg(
        "namespace",
        "the ExternalSecret's namespace",
        ArgKind::Namespace,
    ),
    arg("name", "the ExternalSecret's name", ArgKind::Text),
];
const SECRET_STORE: &[Arg] = &[
    arg(
        "kind",
        "which kind of store",
        ArgKind::Choice(&["SecretStore", "ClusterSecretStore"]),
    ),
    Arg {
        name: "namespace",
        description: "the SecretStore's namespace; leave out for a ClusterSecretStore",
        required: false,
        kind: ArgKind::Namespace,
    },
    arg("name", "the store's name", ArgKind::Text),
];
const ROW: &[Arg] = &[
    Arg {
        name: "namespace",
        description: "namespace; leave out for cluster-scoped kinds",
        required: false,
        kind: ArgKind::Namespace,
    },
    arg("name", "object name", ArgKind::Text),
];
const RECORDING: &[Arg] = &[arg("id", "the recording's number", ArgKind::Number)];
const STAR_RECORDING: &[Arg] = &[
    arg("id", "the recording's number", ArgKind::Number),
    arg("starred", "whether to keep it", ArgKind::Bool),
];
const RECORDING_FILTER: &[Arg] = &[
    arg(
        "field",
        "what to narrow by",
        ArgKind::Choice(&["State", "Cluster", "Set"]),
    ),
    arg(
        "value",
        "a state's word, a kubeconfig context or a cluster set's id; none shows all",
        ArgKind::Text,
    ),
];
const REOPEN_COMPARE: &[Arg] = &[
    arg("cluster", "kubeconfig context name", ArgKind::Cluster),
    arg(
        "definition",
        "the connection definition its column shows",
        ArgKind::Number,
    ),
];
const COMPARE_ROW: &[Arg] = &[arg("path", "the field's path", ArgKind::Text)];
const ACTION_LOG_ENTRY: &[Arg] = &[arg("id", "the entry's id", ArgKind::Text)];
const RECORD_OBJECT: &[Arg] = &[
    arg("cluster", "kubeconfig context name", ArgKind::Cluster),
    arg(
        "server",
        "the API server the row was read from",
        ArgKind::Text,
    ),
    arg(
        "definition",
        "the cluster's confirmed definition when the row was read, or 0",
        ArgKind::Number,
    ),
    arg(
        "kind",
        "Pod, or a workload kind such as Deployment",
        ArgKind::Text,
    ),
    arg("namespace", "namespace name", ArgKind::Namespace),
    arg("name", "the workload's or pod's name", ArgKind::Text),
];
const RECORD_UNRECORDED: &[Arg] = &[
    arg("cluster", "kubeconfig context name", ArgKind::Cluster),
    arg(
        "definition",
        "the connection definition it was found failing on",
        ArgKind::Number,
    ),
    arg(
        "kind",
        "Pod, or a workload kind such as Deployment",
        ArgKind::Text,
    ),
    arg("namespace", "namespace name", ArgKind::Namespace),
    arg("name", "the workload's or pod's name", ArgKind::Text),
];
const RECORDING_EVENT: &[Arg] = &[arg(
    "index",
    "the event's place on the timeline, from 0",
    ArgKind::Number,
)];
const HELM_RELEASES: &[Arg] = &[
    arg("cluster", "kubeconfig context name", ArgKind::Cluster),
    Arg {
        name: "namespace",
        description: "a release's namespace, to select it with name",
        required: false,
        kind: ArgKind::Namespace,
    },
    Arg {
        name: "name",
        description: "a release's name, to select it with namespace",
        required: false,
        kind: ArgKind::Text,
    },
];
const HELM_RELEASE: &[Arg] = &[
    arg("namespace", "the release's namespace", ArgKind::Namespace),
    arg("name", "release name", ArgKind::Text),
];
const COLUMN: &[Arg] = &[
    arg("column", "column name, as drawn: Restarts", ArgKind::Column),
    Arg {
        name: "key",
        description: "the column's key instead of its name (server:Restarts, flint:age), as a \
                      header click sends it",
        required: false,
        kind: ArgKind::Text,
    },
];
const KEY: &[Arg] = &[arg("key", "the data key", ArgKind::Text)];
const LOG_CONTEXT: &[Arg] = &[arg(
    "lines",
    "lines before and after, 0 to 100",
    ArgKind::Number,
)];
const LOG_RANGE: &[Arg] = &[
    Arg {
        name: "tail",
        description: "the newest this many lines",
        required: false,
        kind: ArgKind::Number,
    },
    Arg {
        name: "last_seconds",
        description: "the last this many seconds",
        required: false,
        kind: ArgKind::Number,
    },
    Arg {
        name: "since",
        description: "everything since this time, as 2024-05-01T12:00:00Z",
        required: false,
        kind: ArgKind::Text,
    },
];
const LOG_LEVELS: &[Arg] = &[arg(
    "levels",
    "which levels to show",
    ArgKind::Choice(&["All Levels", "Warn+", "Errors Only"]),
)];
const LOG_RANGE_CHOICE: &[Arg] = &[arg(
    "range",
    "how far back to read",
    ArgKind::Choice(&super::log_model::RANGE_CHOICES),
)];
const LOG_SINCE: &[Arg] = &[arg(
    "since",
    "a past time to read from (RFC 3339), as 2024-05-01T12:00:00Z",
    ArgKind::Text,
)];
const POD_STREAM: &[Arg] = &[
    arg("pod", "pod name", ArgKind::Text),
    arg("container", "container name", ArgKind::Text),
    arg(
        "uid",
        "the pod's uid, as the streams list shows it",
        ArgKind::Text,
    ),
];
const POD_LOGS: &[Arg] = &[
    arg("pod", "pod name", ArgKind::Text),
    arg("container", "container name", ArgKind::Text),
    Arg {
        name: "uid",
        description: "the pod's uid, to refuse a pod recreated under its name",
        required: false,
        kind: ArgKind::Text,
    },
];
const PALETTE_ROW: &[Arg] = &[
    arg("row", "row, from the top, 0 and up", ArgKind::Number),
    Arg {
        name: "rows",
        description: "the version of the rows clicked; a stale one is dropped",
        required: false,
        kind: ArgKind::Number,
    },
];
const CONTAINER: &[Arg] = &[
    arg("container", "container name", ArgKind::Container),
    Arg {
        name: "previous",
        description: "the previous (terminated) instance",
        required: false,
        kind: ArgKind::Bool,
    },
];
const SELECTOR: &[Arg] = &[
    arg("namespace", "namespace name", ArgKind::Namespace),
    arg(
        "selector",
        "label selector, as kubectl -l takes it: app=web,tier!=db",
        ArgKind::Text,
    ),
];
const COPY_ROW_NAME: &[Arg] = &[arg("name", "the object's name", ArgKind::Text)];
const SHOW_PODS: &[Arg] = &[
    arg("cluster", "kubeconfig context name", ArgKind::Cluster),
    arg(
        "server",
        "the API server the row was read from",
        ArgKind::Text,
    ),
    arg(
        "definition",
        "the cluster's confirmed definition when the row was read",
        ArgKind::Number,
    ),
    arg(
        "kind",
        "the workload's kind, as plural or plural.group",
        ArgKind::Text,
    ),
    arg("namespace", "namespace name", ArgKind::Namespace),
    arg("name", "the workload's name", ArgKind::Text),
];
const JOB_LOGS: &[Arg] = &[
    arg("cluster", "kubeconfig context name", ArgKind::Cluster),
    arg(
        "server",
        "the API server the row was read from",
        ArgKind::Text,
    ),
    arg(
        "definition",
        "the cluster's confirmed definition when the row was read",
        ArgKind::Number,
    ),
    arg("namespace", "namespace name", ArgKind::Namespace),
    arg("job", "the Job's name", ArgKind::Text),
    arg("job_uid", "the Job's UID", ArgKind::Text),
    arg(
        "uid_label",
        "the label the Job's pods carry its UID under",
        ArgKind::Choice(&flint_core::JOB_UID_LABELS),
    ),
];
const SHELL_CONTAINER: &[Arg] = &[
    arg("container", "container name", ArgKind::Container),
    Arg {
        name: "pod",
        description: "a workload's pod to open in, instead of its first ready one",
        required: false,
        kind: ArgKind::Text,
    },
];
const OTHER_CONTAINER: Arg = Arg {
    name: "container",
    description: "container name, instead of the default one",
    required: false,
    kind: ArgKind::Container,
};
const SHELL_TARGET: &[Arg] = &[
    OTHER_CONTAINER,
    Arg {
        name: "pod",
        description: "a workload's pod to open in, instead of its first ready one",
        required: false,
        kind: ArgKind::Text,
    },
];
const FORWARD_ID: &[Arg] = &[arg("id", "the port-forward's id", ArgKind::Number)];
const CELLS: &[Arg] = &[
    arg(
        "start_row",
        "first cell's row, from the top",
        ArgKind::Number,
    ),
    arg("start_col", "first cell's column", ArgKind::Number),
    arg("end_row", "last cell's row", ArgKind::Number),
    arg("end_col", "last cell's column", ArgKind::Number),
];
const HEIGHT: &[Arg] = &[arg("height", "height in points", ArgKind::Number)];
const TAB: &[Arg] = &[arg("tab", "tab id", ArgKind::Number)];
const LINE: &[Arg] = &[
    arg("line", "line id", ArgKind::Number),
    Arg {
        name: "extend",
        description: "extend the selection instead of starting one",
        required: false,
        kind: ArgKind::Bool,
    },
];
const DRAG_LINE: &[Arg] = &[arg("line", "line id", ArgKind::Number)];
const SAVE: &[Arg] = &[
    arg(
        "lines",
        "which lines",
        ArgKind::Choice(&["all", "matches", "selection"]),
    ),
    Arg {
        name: "timestamps",
        description: "include timestamps (default: as shown)",
        required: false,
        kind: ArgKind::Bool,
    },
];

static REGISTRY: LazyLock<Vec<ActionSpec>> = LazyLock::new(|| {
    use self::Scope as S;
    use Category as C;
    let specs = vec![
        // Flint.
        Spec::unit::<Quit>(
            "Quit Flint",
            "Quit the app, asking first while a shell runs or a log tab follows.",
        )
            .of(C::Flint, S::App)
            .keys(&["secondary-q"], None),
        // Shift-Cmd-W: Cmd-W closes the dock's tab first (Close Dock Tab), and the window only
        // when the dock shows none (#177).
        Spec::unit::<CloseWindow>(
            "Close Window",
            "Close the front window, asking first while a shell runs or a log tab follows.",
        )
        .of(C::Flint, S::App)
        .keys(&["secondary-shift-w"], Some(WORKSPACE)),
        Spec::unit::<AppearanceSystem>(
            "Use System Appearance",
            "Follow the system light and dark mode.",
        )
        .of(C::Flint, S::App),
        Spec::unit::<AppearanceLight>("Use Light Appearance", "Always use Flint Light.")
            .of(C::Flint, S::App),
        Spec::unit::<AppearanceDark>("Use Dark Appearance", "Always use Flint Dark.")
            .of(C::Flint, S::App),
        // Not bound in any context: they work in every window, shell and log tabs included,
        // whose own keys leave Cmd (Ctrl-Shift and Ctrl with a digit or symbol elsewhere) alone.
        Spec::unit::<BiggerText>("Bigger Text", "Draw the text in every window bigger.")
            .of(C::View, S::App)
            .keys(&["secondary-=", "secondary-+"], None),
        Spec::unit::<SmallerText>("Smaller Text", "Draw the text in every window smaller.")
            .of(C::View, S::App)
            .keys(&["secondary--"], None),
        Spec::unit::<ActualSize>(
            "Actual Size",
            "Draw the text in every window at the default size.",
        )
        .of(C::View, S::App)
        .keys(&["secondary-0"], None),
        Spec::unit::<ToggleDesktopNotifications>(
            "Toggle Desktop Notifications",
            "Notify about new problems on clusters watching all kinds.",
        )
        .of(C::Flint, S::App),
        Spec::unit::<SendTestNotification>(
            "Send Test Notification",
            "Post a notification that says it is a test, to check that notifications arrive.",
        )
        .of(C::Flint, S::App),
        Spec::unit::<ShowAlerts>(
            "Show Alerts",
            "Show alerts across watched clusters and filter incident history.",
        )
        .of(C::Flint, S::App)
        .keys(&["secondary-shift-a"], Some(WORKSPACE)),
        Spec::with_args::<SetAlertFilter>(
            "Set Alert Filter…",
            "Set or remove one filter in Alerts.",
            ALERT_FILTER,
        )
        .of(C::Flint, S::Workspace)
        .hidden(),
        Spec::unit::<ClearAlertFilters>(
            "Clear Alert Filters",
            "Remove all filters in Alerts.",
        )
        .of(C::Flint, S::Workspace)
        .hidden(),
        Spec::with_args::<ShowAlertHistory>(
            "Show Alert History…",
            "Show incident history for an alert's cluster.",
            ALERT,
        )
        .of(C::Flint, S::Workspace)
        .hidden(),
        Spec::with_args::<ShowClusterAlerts>(
            "Show Cluster Alerts…",
            "Show the alerts of one cluster.",
            SINCE_CLUSTER,
        )
        .of(C::Flint, S::Workspace)
        .hidden(),
        Spec::unit::<CloseAlertHistory>(
            "Close Alert History",
            "Return to the filtered alerts list.",
        )
        .of(C::Flint, S::Workspace)
        .hidden(),
        Spec::unit::<ShowSuppressed>(
            "Show Suppressed Problems",
            "Open Alerts at the list of what is suppressed, until when, and by whom.",
        )
        .of(C::View, S::Workspace),
        Spec::unit::<ToggleSuppressed>(
            "Toggle All Suppressed",
            "Show every suppression in Alerts, or only the first ones.",
        )
        .of(C::Flint, S::Workspace)
        .hidden(),
        Spec::with_args::<EndSuppression>(
            "End Suppression…",
            "End a suppression before it expires, so its problems count and alert again.",
            SUPPRESSION,
        )
        .of(C::Flint, S::Workspace)
        .hidden(),
        Spec::with_args::<AcknowledgeAlert>(
            "Acknowledge Alert…",
            "Mark one alert as acknowledged.",
            ALERT,
        )
        .of(C::Flint, S::App)
        .hidden(),
        Spec::with_args::<AcknowledgeAlerts>(
            "Acknowledge Alerts…",
            "Mark specific alerts as acknowledged.",
            ALERTS,
        )
        .of(C::Flint, S::App)
        .hidden(),
        Spec::with_args::<SnoozeAlert>(
            "Snooze Alert…",
            "Snooze one alert for 1, 4 or 24 hours (1 when `hours` is left out).",
            SNOOZE_ALERT,
        )
        .of(C::Flint, S::App)
        .hidden(),
        Spec::with_args::<UnsnoozeAlert>(
            "Unsnooze Alert…",
            "End the snooze of one alert.",
            ALERT,
        )
        .of(C::Flint, S::App)
        .hidden(),
        Spec::unit::<AcknowledgeAllAlerts>(
            "Acknowledge All Alerts",
            "Mark every alert in the inbox as acknowledged.",
        )
        .of(C::Flint, S::App)
        .hidden(),
        Spec::unit::<UndoAcknowledgeAlerts>(
            "Undo Acknowledge",
            "Make the alerts acknowledged together a moment ago new again.",
        )
        .of(C::Flint, S::App)
        .hidden(),
        Spec::with_args::<OpenAlert>("Open Alert…", "Open the cluster that raised an alert.", ALERT)
            .of(C::Flint, S::App)
            .hidden(),
        Spec::with_args::<InvestigateAlert>(
            "Investigate Alert…",
            "Open an alert's cluster and copy a read-only prompt for an agent.",
            ALERT,
        )
        .of(C::Flint, S::App)
        .hidden(),
        Spec::with_args::<SetClusterAlerts>(
            "Set Cluster Alerts…",
            "Choose whether one cluster posts desktop notifications.",
            CLUSTER_ALERTS,
        )
        .of(C::Flint, S::App)
        .hidden(),
        Spec::with_args::<SetPendingThreshold>(
            "Set Pending Pod Threshold…",
            "Choose how long a pod may stay Pending before it counts as a problem.",
            PENDING_THRESHOLD,
        )
        .of(C::Flint, S::App)
        .hidden(),
        Spec::unit::<About>("About Flint", "Show Flint's version.").of(C::Flint, S::Workspace),
        // Settings (#739): Cmd-, on macOS and Ctrl-, on Linux, as in most apps.
        Spec::unit::<OpenSettings>(
            "Settings",
            "Open Flint's settings: appearance, alerts, watching, thresholds, logs, paths, safety and proxy.",
        )
        .of(C::Flint, S::Settings)
        .keys(&[super::settings_view::OPEN_SETTINGS_KEY], Some(WORKSPACE)),
        Spec::unit::<CloseSettings>(
            "Close Settings",
            "Close Settings. With unsaved edits, it asks whether to discard them first.",
        )
        .of(C::Flint, S::Settings)
        .keys(&["escape"], Some(super::settings_view::SETTINGS_KEYS)),
        Spec::unit::<SaveSettings>(
            "Save Settings",
            "Write the settings edited in Settings to settings.toml, and only those.",
        )
        .of(C::Flint, S::Settings),
        Spec::unit::<RevertSettings>(
            "Revert Settings",
            "Drop the unsaved edits in Settings and show settings.toml as it is.",
        )
        .of(C::Flint, S::Settings),
        Spec::unit::<RevealSettingsFile>(
            "Reveal Settings File",
            "Show settings.toml in the file manager.",
        )
        .of(C::Flint, S::Settings),
        Spec::unit::<CopySettingsPath>(
            "Copy Settings File Path",
            "Copy the path of settings.toml to the clipboard.",
        )
        .of(C::Flint, S::Settings),
        Spec::with_args::<ShowSettingsSection>(
            "Show Settings Section…",
            "Show one section of Settings.",
            SETTINGS_SECTION,
        )
        .of(C::Flint, S::Settings),
        Spec::with_args::<EditAppearance>(
            "Edit Appearance…",
            "Set the appearance in the Settings draft.",
            EDIT_APPEARANCE,
        )
        .of(C::Flint, S::Settings),
        Spec::with_args::<EditKeymap>(
            "Edit Keymap…",
            "Set the keymap in the Settings draft: Flint's own keys, or with the terminal-style keys added.",
            EDIT_KEYMAP,
        )
        .of(C::Flint, S::Settings),
        Spec::with_args::<FixClusterAlerts>(
            "Fix Cluster Alerts…",
            "Show where a watched cluster that will not alert can be made to.",
            CLUSTER,
        )
        .of(C::Flint, S::Settings)
        .hidden(),
        Spec::with_args::<EditDesktopNotifications>(
            "Edit Desktop Notifications…",
            "Turn desktop notifications on or off in the Settings draft.",
            EDIT_NOTIFICATIONS,
        )
        .of(C::Flint, S::Settings),
        Spec::with_args::<EditWatchMode>(
            "Edit Default Watch Mode…",
            "Set the default watch mode in the Settings draft.",
            EDIT_WATCH_MODE,
        )
        .of(C::Flint, S::Settings),
        Spec::with_args::<EditLogBufferLines>(
            "Edit Log Lines Per Tab…",
            "Set the lines each log tab keeps in the Settings draft.",
            EDIT_LOG_LINES,
        )
        .of(C::Flint, S::Settings),
        Spec::with_args::<EditLogBufferMib>(
            "Edit Log Memory Per Tab…",
            "Set the MiB each log tab keeps in the Settings draft.",
            EDIT_LOG_MIB,
        )
        .of(C::Flint, S::Settings),
        Spec::with_args::<EditLogTotalMib>(
            "Edit Total Log Memory…",
            "Set the MiB all log tabs keep together in the Settings draft.",
            EDIT_LOG_TOTAL,
        )
        .of(C::Flint, S::Settings),
        Spec::unit::<ChooseKubeconfigPaths>(
            "Choose Kubeconfig Files",
            "Choose kubeconfig files to add to the list in the Settings draft.",
        )
        .of(C::Flint, S::Settings),
        Spec::with_args::<AddKubeconfigPath>(
            "Add Kubeconfig Path…",
            "Add a kubeconfig file to the list in the Settings draft.",
            KUBECONFIG_PATH,
        )
        .of(C::Flint, S::Settings),
        Spec::with_args::<CopyKubeconfigPath>(
            "Copy Kubeconfig Path…",
            "Copy a kubeconfig file's path to the clipboard.",
            KUBECONFIG_PATH,
        )
        .of(C::Flint, S::Settings),
        Spec::with_args::<RemoveKubeconfigPath>(
            "Remove Kubeconfig Path…",
            "Drop a kubeconfig file from the list in the Settings draft.",
            KUBECONFIG_PATH,
        )
        .of(C::Flint, S::Settings),
        Spec::with_args::<EditPathOverride>(
            "Edit PATH…",
            "Set the PATH override in the Settings draft.",
            EDIT_PATH,
        )
        .of(C::Flint, S::Settings),
        Spec::with_args::<EditProtectLocalClusters>(
            "Edit Local Cluster Protection…",
            "Turn protection of local clusters on or off in the Settings draft. Turning it off \
             is confirmed at Save.",
            EDIT_PROTECT_LOCAL,
        )
        .of(C::Flint, S::Settings),
        Spec::with_args::<EditProxyUrl>(
            "Edit Proxy URL…",
            "Set the proxy URL in Settings' Network section; Apply Proxy puts it in use.",
            EDIT_PROXY_URL,
        )
        .of(C::Flint, S::Settings)
        // The URL can hold a password, which the palette's argument field would show.
        .hidden(),
        Spec::with_args::<EditNoProxy>(
            "Edit No Proxy…",
            "Set the servers reached without the proxy in Settings' Network section.",
            EDIT_NO_PROXY,
        )
        .of(C::Flint, S::Settings),
        Spec::unit::<ApplyProxy>(
            "Apply Proxy",
            "Save the proxy typed in Settings and reconnect every cluster on it, after asking.",
        )
        .of(C::Flint, S::Settings),
        Spec::with_args::<EditWebhookPreset>(
            "Edit Webhook Kind…",
            "Choose Webhook, Slack or ntfy for the next alert webhook added in Settings.",
            EDIT_WEBHOOK_PRESET,
        )
        .of(C::Flint, S::Settings),
        Spec::with_args::<EditWebhookUrl>(
            "Edit Webhook URL…",
            "Set the URL of the alert webhook to add in Settings; Add Webhook asks for consent.",
            EDIT_WEBHOOK_URL,
        )
        .of(C::Flint, S::Settings)
        // The URL is a secret, which the palette's argument field would show.
        .hidden(),
        Spec::unit::<AddWebhook>(
            "Add Webhook",
            "Send alerts to the webhook typed in Settings, after asking for consent.",
        )
        .of(C::Flint, S::Settings),
        Spec::with_args::<RemoveWebhook>(
            "Remove Webhook…",
            "Stop sending alerts to a webhook and forget its URL.",
            WEBHOOK_INDEX,
        )
        .of(C::Flint, S::Settings),
        Spec::with_args::<SendTestWebhook>(
            "Send Test to Webhook…",
            "Send a test message to an alert webhook.",
            WEBHOOK_INDEX,
        )
        .of(C::Flint, S::Settings),
        Spec::with_args::<EditThreshold>(
            "Edit Threshold…",
            "Set a warning threshold, global or for one cluster, in the Settings draft.",
            EDIT_THRESHOLD,
        )
        .of(C::Flint, S::Settings)
        // The palette skips the optional value, so from there it could only clear one.
        .hidden(),
        Spec::with_args::<TypeThreshold>(
            "Type Threshold…",
            "Open the text field of a warning threshold in Settings.",
            TYPE_THRESHOLD,
        )
        .of(C::Flint, S::Settings)
        .hidden(),
        Spec::unit::<CancelThresholdEntry>(
            "Cancel Threshold Entry",
            "Drop what is typed in a threshold field in Settings.",
        )
        .of(C::Flint, S::Settings)
        .keys(&["escape"], Some(super::settings_view::SETTINGS_INPUT_KEYS))
        .hidden(),
        Spec::with_args::<EditClusterAlerts>(
            "Edit Cluster Alerts Override…",
            "Set whether one cluster posts desktop notifications, in the Settings draft.",
            EDIT_CLUSTER_ALERTS,
        )
        .of(C::Flint, S::Settings),
        Spec::with_args::<EditClusterWatchMode>(
            "Edit Cluster Watch Mode Override…",
            "Set one cluster's watch mode in the Settings draft.",
            EDIT_CLUSTER_WATCH_MODE,
        )
        .of(C::Flint, S::Settings),
        Spec::with_args::<EditClusterKeepWatching>(
            "Edit Cluster Keep Watching…",
            "Keep one cluster watched in the background, or stop, in the Settings draft. A \
             cluster whose sign-in runs a command also needs its background sign-in switch.",
            EDIT_CLUSTER_KEEP_WATCHING,
        )
        .of(C::Flint, S::Settings),
        Spec::with_args::<EditClusterAutoRecord>(
            "Edit Cluster Record Trouble…",
            "Record one cluster's crash loops, out-of-memory kills and failed Jobs by itself, or \
             stop, in the Settings draft. It records while the cluster is kept watching.",
            EDIT_CLUSTER_AUTO_RECORD,
        )
        .of(C::Flint, S::Settings),
        Spec::with_args::<ResetClusterOverrides>(
            "Reset Cluster Overrides…",
            "Clear one cluster's thresholds, alerts and watch mode overrides in the Settings draft.",
            RESET_CLUSTER_OVERRIDES,
        )
        .of(C::Flint, S::Settings),
        Spec::with_args::<AddClusterOverride>(
            "Add Cluster Override…",
            "Give a cluster a row in Settings' Cluster overrides.",
            ADD_CLUSTER_OVERRIDE,
        )
        .of(C::Flint, S::Settings),
        // The view's own Tab cycle, so its controls work without a mouse and Tab never reaches
        // the panes hidden under it.
        Spec::unit::<NextSettingsControl>(
            "Next Settings Control",
            "Move the cursor to the next control in Settings.",
        )
        .of(C::Flint, S::Settings)
        .keys(&["tab", "down"], Some(super::settings_view::SETTINGS_KEYS))
        .hidden(),
        Spec::unit::<PreviousSettingsControl>(
            "Previous Settings Control",
            "Move the cursor to the previous control in Settings.",
        )
        .of(C::Flint, S::Settings)
        .keys(&["shift-tab", "up"], Some(super::settings_view::SETTINGS_KEYS))
        .hidden(),
        Spec::unit::<ActivateSettingsControl>(
            "Use Settings Control",
            "Work the control under the cursor in Settings, as a click does.",
        )
        .of(C::Flint, S::Settings)
        .keys(
            &["enter", "space"],
            Some(super::settings_view::SETTINGS_ACTIVATE_KEYS),
        )
        .hidden(),
        Spec::unit::<ToggleCommandPalette>(
            "Show Command Palette",
            "Search every action available now, and run one.",
        )
        .of(C::Flint, S::Workspace)
        .keys(&["secondary-shift-p"], Some(WORKSPACE)),
        // Cmd-P, as in VS Code and Zed. On Linux, Ctrl-P: a shell tab passes it to the shell,
        // and in the palette's field it moves the selection up.
        Spec::unit::<ToggleResourceSwitcher>(
            "Go to Resource",
            "Search the active cluster's kinds and the objects in memory, and open one.",
        )
        .of(C::View, S::Workspace)
        .keys(&["secondary-p"], Some(WORKSPACE)),
        Spec::unit::<ToggleClusterSwitcher>(
            "Go to Cluster",
            "Search the clusters and switch to one.",
        )
        .of(C::Cluster, S::Workspace)
        .keys(&["secondary-k"], Some(WORKSPACE)),
        Spec::unit::<ToggleProblemSwitcher>(
            "Go to Problem",
            "Search problems across watched clusters, most severe first.",
        )
        .of(C::View, S::Workspace)
        .keys(&["secondary-shift-m"], Some(WORKSPACE)),
        Spec::with_args::<SelectProblem>(
            "Select Problem…",
            "Open a problem on a watched cluster.",
            PROBLEM,
        )
        .of(C::View, S::Workspace)
        .hidden(),
        Spec::unit::<NextProblem>(
            "Next Problem",
            "Open the next problem across watched clusters, wrapping to the first.",
        )
        .of(C::View, S::Workspace)
        .keys(&["secondary-alt-]"], Some(WORKSPACE)),
        Spec::unit::<PreviousProblem>(
            "Previous Problem",
            "Open the previous problem across watched clusters, wrapping to the last.",
        )
        .of(C::View, S::Workspace)
        .keys(&["secondary-alt-["], Some(WORKSPACE)),
        Spec::unit::<Hide>("Hide Flint", "Hide Flint's windows.")
            .of(C::Flint, S::App)
            .keys(HIDE, None),
        Spec::unit::<HideOthers>("Hide Others", "Hide the windows of every other app.")
            .of(C::Flint, S::App)
            .keys(HIDE_OTHERS, None),
        Spec::unit::<ShowAll>("Show All", "Show the windows of every app again.")
            .of(C::Flint, S::App),
        Spec::unit::<MinimizeWindow>("Minimize", "Minimize the front window.")
            .of(C::Flint, S::Workspace)
            .keys(MINIMIZE, None),
        Spec::unit::<ZoomWindow>("Zoom", "Zoom the front window, or return it to its earlier size.")
            .of(C::Flint, S::Workspace),
        Spec::unit::<OpenHelp>("Flint Help", "Open Flint's project page in the browser.")
            .of(C::Flint, S::App),
        // The Edit menu, for the text fields (the list filter, the namespace field, dialogs):
        // gpui-component's own actions, which a focused field handles.
        Spec::unit::<input::Undo>("Undo", "Undo the last change in the focused field.")
            .of(C::Flint, S::TextField)
            .keys(&["secondary-z"], Some(TEXT_FIELD)),
        Spec::unit::<input::Redo>("Redo", "Redo the last undone change in the focused field.")
            .of(C::Flint, S::TextField)
            .keys(REDO, Some(TEXT_FIELD)),
        Spec::unit::<input::Cut>("Cut", "Cut the selected text of the focused field.")
            .of(C::Flint, S::TextField)
            .keys(&["secondary-x"], Some(TEXT_FIELD)),
        Spec::unit::<input::Copy>("Copy", "Copy the selected text of the focused field.")
            .of(C::Flint, S::TextField)
            .keys(&["secondary-c"], Some(TEXT_FIELD)),
        Spec::unit::<input::Paste>("Paste", "Paste into the focused field.")
            .of(C::Flint, S::TextField)
            .keys(&["secondary-v"], Some(TEXT_FIELD)),
        Spec::unit::<input::SelectAll>("Select All", "Select all the text of the focused field.")
            .of(C::Flint, S::TextField)
            .keys(&["secondary-a"], Some(TEXT_FIELD)),
        // The palette's own keys, while it is open; it does not list them.
        Spec::unit::<PaletteUp>("Select Previous Command", "Move the palette's selection up.")
            .of(C::Flint, S::Palette)
            .keys(&["up", "ctrl-p"], Some(PALETTE_INPUT))
            .hidden(),
        Spec::unit::<PaletteDown>("Select Next Command", "Move the palette's selection down.")
            .of(C::Flint, S::Palette)
            .keys(&["down", "ctrl-n"], Some(PALETTE_INPUT))
            .hidden(),
        Spec::unit::<PaletteConfirm>(
            "Run Selected Command",
            "Run the palette's selected entry, or ask for the argument it needs.",
        )
        .of(C::Flint, S::Palette)
        .keys(&["enter"], Some(PALETTE_INPUT))
        .hidden(),
        Spec::unit::<PaletteDismiss>(
            "Close Command Palette",
            "Close the palette and give focus back to where it was, or go back a step while it \
             asks for an argument.",
        )
        .of(C::Flint, S::Palette)
        .keys(&["escape"], Some(PALETTE_INPUT))
        .hidden(),
        Spec::unit::<PaletteBack>(
            "Go Back a Step",
            "In the palette's empty field, go back to the previous argument or the actions.",
        )
        .of(C::Flint, S::Palette)
        .keys(&["backspace"], Some(PALETTE_INPUT))
        .hidden(),
        Spec::with_args::<PalettePick>("Run Command in Row…", "Run the palette entry in a row.", PALETTE_ROW)
            .of(C::Flint, S::Palette)
            .hidden(),
        Spec::confirm(),
        Spec::unit::<Cancel>("Cancel", "Dismiss the open dialog.").of(C::Flint, S::Dialog),
        Spec::unit::<ConfirmAlternative>(
            "Choose Alternative",
            "Answer the open dialog with its third choice (Discard).",
        )
        .of(C::Flint, S::Dialog)
        .hidden(),
        // Clusters.
        Spec::unit::<OpenHome>(
            "Go Home",
            "Show every cluster at a glance: the health of those kept watching, and the rest. The active cluster stays connected.",
        )
        .of(C::Cluster, S::Workspace),
        Spec::unit::<ToggleHomeOrder>(
            "Toggle Home Order",
            "Order the home screen's cluster cards worst problem first, or in the sidebar's order.",
        )
        .of(C::Cluster, S::Workspace),
        Spec::unit::<ToggleHomeLayout>(
            "Toggle Home Layout",
            "Switch the home screen between compact table and cards, saving the choice.",
        )
        .of(C::Cluster, S::Workspace),
        Spec::unit::<ToggleHomeHealthy>(
            "Toggle Healthy Home Clusters",
            "Expand or fold healthy, fully checked clusters on the home screen.",
        )
        .of(C::Cluster, S::Workspace),
        Spec::unit::<ToggleHomeProblems>(
            "Toggle All Home Problems",
            "Show every row of the home screen's problem list, or only its top rows.",
        )
        .of(C::Cluster, S::Workspace),
        Spec::unit::<CycleHomeSeverityFilter>(
            "Cycle Home Severity Filter",
            "Cycle the home screen's severity filter.",
        )
        .of(C::Cluster, S::Workspace),
        Spec::unit::<CycleHomeCoverageFilter>(
            "Cycle Home Coverage Filter",
            "Cycle the home screen's coverage filter.",
        )
        .of(C::Cluster, S::Workspace),
        Spec::unit::<ToggleHomeHeldFilter>(
            "Toggle Home Held Filter",
            "Show only the clusters with something paused, held or protected on the home screen, \
             or all of them.",
        )
        .of(C::Cluster, S::Workspace),
        Spec::unit::<CycleHomeSetFilter>(
            "Cycle Home Set Filter",
            "Cycle the home screen's cluster set filter.",
        )
        .of(C::Cluster, S::Workspace),
        Spec::unit::<StopHomeSignIns>(
            "Stop Home Sign-ins",
            "Stop signing in to several clusters from the home screen, or hide how it went.",
        )
        .of(C::Cluster, S::Workspace),
        Spec::unit::<ClearHomeFilters>(
            "Clear Home Filters",
            "Clear the home screen's severity, coverage, version and set filters.",
        )
        .of(C::Cluster, S::Workspace),
        Spec::with_args::<SortHomeTable>(
            "Sort Home Table…",
            "Sort the home screen's compact table by a column.",
            HOME_COLUMN,
        )
        .of(C::Cluster, S::Workspace),
        // The links in Home's summary lines.
        Spec::with_args::<FilterHomeCoverage>(
            "Filter Home by Coverage…",
            "Show only the home screen's clusters with a coverage, or all again.",
            HOME_COVERAGE,
        )
        .of(C::Cluster, S::Workspace)
        .hidden(),
        Spec::with_args::<FilterHomeVersion>(
            "Filter Home by Kubernetes Version…",
            "Show only the home screen's clusters on a Kubernetes version, or all again.",
            HOME_VERSION,
        )
        .of(C::Cluster, S::Workspace)
        .hidden(),
        Spec::with_args::<FocusHomeCluster>(
            "Go to Home Cluster…",
            "Move focus to a watched cluster's card on the home screen.",
            CLUSTER,
        )
        .of(C::Cluster, S::Workspace)
        .hidden(),
        Spec::with_args::<ShowHomeProblems>(
            "Go to Home Problems…",
            "Move focus to the home screen's first critical problem or warning.",
            HOME_SEVERITY,
        )
        .of(C::Cluster, S::Workspace)
        .hidden(),
        Spec::with_args::<ToggleSinceLastLookedCluster>(
            "Toggle Since You Last Looked Cluster…",
            "Show or hide one cluster's incidents in the home screen's Since you last looked strip.",
            SINCE_CLUSTER,
        )
        .of(C::Cluster, S::Workspace)
        .hidden(),
        Spec::with_args::<SelectCluster>(
            "Select Cluster…",
            "Make a cluster the active one and connect to it.",
            CLUSTER,
        )
        .of(C::Cluster, S::Workspace),
        // The sidebar's keys, while it has focus (UP-33).
        Spec::unit::<SelectPreviousCluster>(
            "Select Previous Cluster",
            "Move the cluster sidebar's selection up.",
        )
        .of(C::Cluster, S::Sidebar)
        .keys(&["up"], Some(SIDEBAR_KEYS)),
        Spec::unit::<SelectNextCluster>(
            "Select Next Cluster",
            "Move the cluster sidebar's selection down.",
        )
        .of(C::Cluster, S::Sidebar)
        .keys(&["down"], Some(SIDEBAR_KEYS)),
        Spec::unit::<FocusClusterFilter>(
            "Focus Cluster Filter",
            "Move focus to the sidebar's cluster filter.",
        )
        .of(C::Cluster, S::Workspace)
        .keys(&["secondary-shift-f"], Some(WORKSPACE)),
        Spec::unit::<ActivateSelectedCluster>(
            "Connect to Selected Cluster",
            "Make the cluster selected in the sidebar the active one, and connect to it. While choosing several clusters, it does nothing.",
        )
        .of(C::Cluster, S::Sidebar)
        .keys(&["enter"], Some(SIDEBAR_KEYS)),
        Spec::unit::<ToggleSelectedClusterInChoice>(
            "Toggle Selected Cluster in Choice",
            "While choosing several clusters, add the cluster selected in the sidebar to the choice or take it out.",
        )
        .of(C::Cluster, S::Sidebar)
        .keys(&["space"], Some(SIDEBAR_ROW_KEYS)),
        Spec::with_args::<StopWatchingMissingCluster>(
            "Stop Watching Missing Cluster…",
            "Forget the saved watch of a cluster that is no longer in kubeconfig.",
            CLUSTER,
        )
        .of(C::Cluster, S::Workspace)
        .hidden(),
        Spec::unit::<DismissKubeconfigNotice>(
            "Dismiss Kubeconfig Notice",
            "Hide the notice about kubeconfig files whose clusters are not listed, until they change.",
        )
        .of(C::Cluster, S::Workspace),
        Spec::unit::<DismissRemovedCluster>(
            "Dismiss Removed Cluster Notice",
            "Hide the notice that the selected cluster was removed from kubeconfig.",
        )
        .of(C::Cluster, S::Workspace),
        // The buttons' and row menu's toggle. The palette and the menu name the direction.
        Spec::with_args::<ToggleKeepWatching>(
            "Toggle Keep Watching Cluster…",
            "Turn keeping a cluster watched in the background on or off.",
            CLUSTER,
        )
        .of(C::Cluster, S::Workspace)
        .hidden(),
        Spec::with_args::<KeepWatchingCluster>(
            "Keep Watching Cluster…",
            "Save a cluster as kept watching: overview data and alerts while it is not selected. A \
             choice for this session still applies until Flint quits.",
            CLUSTER,
        )
        .of(C::Cluster, S::Workspace),
        Spec::with_args::<StopWatchingCluster>(
            "Stop Watching Cluster…",
            "Turn off a cluster's saved Keep Watching, after restarts too. A choice for this session \
             still applies until Flint quits.",
            CLUSTER,
        )
        .of(C::Cluster, S::Workspace),
        Spec::with_args::<KeepWatchingForSession>(
            "Keep Watching Cluster For This Session…",
            "Keep watching a cluster until Flint quits, without changing its saved setting.",
            CLUSTER,
        )
        .of(C::Cluster, S::Workspace),
        Spec::with_args::<StopWatchingForSession>(
            "Stop Watching Cluster For This Session…",
            "Stop watching a cluster until Flint quits, without changing its saved setting.",
            CLUSTER,
        )
        .of(C::Cluster, S::Workspace),
        Spec::with_args::<UseSavedKeepWatching>(
            "Use Saved Keep Watching Setting…",
            "Drop a cluster's keep-watching choice for this session and use its saved setting.",
            CLUSTER,
        )
        .of(C::Cluster, S::Workspace),
        Spec::with_args::<CancelSignIn>(
            "Cancel Waiting Sign-in…",
            "Withdraw a cluster's sign-in while it waits for another sign-in to finish.",
            CLUSTER,
        )
        .of(C::Cluster, S::Workspace),
        Spec::with_args::<DisconnectCluster>(
            "Disconnect Cluster…",
            "End what is open on a cluster: views, shells, log follows, port forwards and edits. \
             A saved Keep Watching stays on.",
            CLUSTER,
        )
        .of(C::Cluster, S::Workspace),
        Spec::with_args::<ShowHelmReleases>(
            "Show Helm Releases…",
            "See a cluster's Helm releases: details, history, masked values and manifest.",
            HELM_RELEASES,
        )
        .of(C::Cluster, S::Workspace),
        Spec::with_args::<SelectHelmRelease>(
            "Select Helm Release…",
            "Select a release in the Helm releases tab.",
            HELM_RELEASE,
        )
        .of(C::Cluster, S::Workspace)
        .hidden(),
        Spec::unit::<RetrySetLogStreams>(
            "Retry Failed Streams Across Clusters",
            "Start each failed pod stream of the merged log tab shown again.",
        )
        .of(C::Detail, S::Workspace),
        Spec::unit::<RefreshHelmReleases>(
            "Refresh Helm Releases",
            "Read the releases in the Helm releases tab again.",
        )
        .of(C::Cluster, S::Workspace),
        Spec::unit::<ConnectHelmCluster>(
            "Connect to Helm Releases' Cluster",
            "Select the cluster of the Helm releases tab, connect to it and read its releases.",
        )
        .of(C::Cluster, S::Workspace),
        Spec::unit::<FocusHelmFilter>(
            "Filter Helm Releases",
            "Move focus to the filter over the Helm releases.",
        )
        .of(C::Cluster, S::Workspace)
        .keys(&["/"], Some(HELM_LIST)),
        Spec::unit::<ToggleHelmProblemsOnly>(
            "Show Only Helm Problems",
            "Show only the failed and stuck releases in the Helm releases tab, or all again.",
        )
        .of(C::Cluster, S::Workspace),
        Spec::unit::<ShowHelmDetails>("Show Helm Details", "Show the selected release's details.")
            .of(C::Cluster, S::Workspace),
        Spec::unit::<ShowHelmHistory>("Show Helm History", "Show the selected release's history.")
            .of(C::Cluster, S::Workspace),
        Spec::unit::<ShowHelmValues>(
            "Show Helm Values",
            "Show the selected release's values, with secrets masked.",
        )
        .of(C::Cluster, S::Workspace),
        Spec::unit::<ShowHelmManifest>(
            "Show Helm Manifest",
            "Show the selected release's manifest, with secrets masked.",
        )
        .of(C::Cluster, S::Workspace),
        Spec::unit::<FindHelmText>("Find in Helm", "Find text in the displayed Helm manifest or values.")
            .of(C::Cluster, S::Helm)
            .keys(&["secondary-f"], Some(HELM_TEXT)),
        Spec::unit::<NextMatchInHelm>("Next Helm Match", "Go to the next occurrence.")
            .of(C::Cluster, S::Helm)
            .keys(&["secondary-g"], Some(HELM_TEXT)),
        Spec::unit::<PreviousMatchInHelm>("Previous Helm Match", "Go to the previous occurrence.")
            .of(C::Cluster, S::Helm)
            .keys(&["secondary-shift-g"], Some(HELM_TEXT)),
        Spec::unit::<CopyHelmText>("Copy Helm Text", "Copy the displayed manifest or values with secrets masked, or the command for more of a failure reason.")
            .of(C::Cluster, S::Helm)
            .keys(&["secondary-c"], Some("HelmText && !Input")),
        Spec::unit::<CloseHelmFind>("Close Helm Find", "Close the find field and return to the Helm tab.")
            .of(C::Cluster, S::Helm)
            .keys(&["escape"], Some(HELM_FIND_INPUT)),
        Spec::unit::<ShowRecordings>(
            "Show Recordings",
            "See the recordings by cluster, workload and time, and open one as a timeline.",
        )
        .of(C::View, S::Recordings),
        Spec::with_args::<OpenRecording>(
            "Open Recording…",
            "Open a recording's timeline: its events, CPU and memory above its logs.",
            RECORDING,
        )
        .of(C::View, S::Recordings)
        .hidden(),
        Spec::with_args::<ShowRecordingEvent>(
            "Show Recording Event…",
            "Move the open timeline's logs to the moment of one of its events.",
            RECORDING_EVENT,
        )
        .of(C::View, S::Recordings)
        .hidden(),
        Spec::unit::<RecordSelected>(
            "Record Selected Object",
            "Start recording the workload or pod the detail pane shows: its logs, events and \
             usage, kept on this computer while Flint runs. Reads only.",
        )
        .of(C::Detail, S::Workspace),
        Spec::with_args::<RecordObject>(
            "Record…",
            "Start recording one workload or pod: its logs, events and usage, kept on this \
             computer while Flint runs. Reads only.",
            RECORD_OBJECT,
        )
        .of(C::Detail, S::Workspace)
        .hidden(),
        Spec::with_args::<RecordUnrecorded>(
            "Record Failing Workload…",
            "Record a failing workload that automatic recording left out, with the logs that \
             led up to its failure. Reads only.",
            RECORD_UNRECORDED,
        )
        .of(C::View, S::Workspace)
        .hidden(),
        Spec::unit::<StopSelectedRecording>(
            "Stop Recording",
            "End the selected recording, or the recording of the workload or pod the detail \
             pane shows. What was recorded stays.",
        )
        .of(C::View, S::Workspace),
        Spec::with_args::<StopRecordingById>(
            "Stop Recording…",
            "End one running recording. What was recorded stays.",
            RECORDING,
        )
        .of(C::View, S::Workspace)
        .hidden(),
        Spec::unit::<StarSelectedRecording>(
            "Toggle Recording Star",
            "Star the selected recording, so retention keeps it until it is deleted, or unstar \
             it.",
        )
        .of(C::View, S::Recordings),
        Spec::unit::<DeleteSelectedRecording>(
            "Delete Recording",
            "Delete the selected recording and everything it holds from this computer, after \
             asking.",
        )
        .of(C::View, S::Recordings),
        Spec::unit::<RefreshRecordings>(
            "Refresh Recordings",
            "Read the recordings, or the open timeline, from the store again.",
        )
        .of(C::View, S::Recordings),
        Spec::unit::<BackToRecordings>(
            "Back to Recordings",
            "Go from a recording's timeline back to the list of recordings, or close the list.",
        )
        .of(C::View, S::Recordings)
        .keys(&["escape"], Some(RECORDINGS_PLAIN)),
        Spec::unit::<SelectNextRecordingItem>(
            "Select Next Recording Item",
            "Move to the next recording in the list, or the next event of a timeline.",
        )
        .of(C::View, S::Recordings)
        .keys(&["tab", "down"], Some(RECORDINGS_PLAIN)),
        Spec::unit::<SelectPreviousRecordingItem>(
            "Select Previous Recording Item",
            "Move to the previous recording in the list, or the previous event of a timeline.",
        )
        .of(C::View, S::Recordings)
        .keys(&["shift-tab", "up"], Some(RECORDINGS_PLAIN)),
        Spec::unit::<ActivateRecordingItem>(
            "Activate Recording Item",
            "Open the recording the keys are on, or move the logs to their event.",
        )
        .of(C::View, S::Recordings)
        .keys(&["enter"], Some(RECORDINGS_PLAIN)),
        Spec::unit::<CloseRecordings>("Close Recordings", "Close the Recordings screen.")
            .of(C::View, S::Recordings),
        Spec::unit::<ZoomInRecording>(
            "Zoom In on Recording",
            "Show half as long a stretch of the open timeline, around the moment the logs show.",
        )
        .of(C::View, S::Recordings)
        .keys(&["="], Some(RECORDINGS_PLAIN)),
        Spec::unit::<ZoomOutRecording>(
            "Zoom Out of Recording",
            "Show twice as long a stretch of the open timeline, up to the whole recording.",
        )
        .of(C::View, S::Recordings)
        .keys(&["-"], Some(RECORDINGS_PLAIN)),
        Spec::unit::<ShowEarlierInRecording>(
            "Show Earlier in Recording",
            "Move the open timeline's stretch back by half its length.",
        )
        .of(C::View, S::Recordings)
        .keys(&["left"], Some(RECORDINGS_PLAIN)),
        Spec::unit::<ShowLaterInRecording>(
            "Show Later in Recording",
            "Move the open timeline's stretch on by half its length.",
        )
        .of(C::View, S::Recordings)
        .keys(&["right"], Some(RECORDINGS_PLAIN)),
        Spec::unit::<JumpToNewestInRecording>(
            "Jump to Newest in Recording",
            "Show a running recording's newest lines again, and follow them.",
        )
        .of(C::View, S::Recordings)
        .keys(&["end"], Some(RECORDINGS_PLAIN)),
        Spec::unit::<FocusRecordingFilter>(
            "Filter Recordings",
            "Move focus to the search over the list of recordings.",
        )
        .of(C::View, S::Recordings)
        .keys(&["/"], Some(RECORDINGS_PLAIN)),
        Spec::unit::<ClearRecordingFilters>(
            "Clear Recording Filters",
            "Show every recording again: no search and no filters.",
        )
        .of(C::View, S::Recordings),
        Spec::with_args::<SetRecordingFilter>(
            "Set Recording Filter…",
            "Narrow the list of recordings by state, cluster or cluster set.",
            RECORDING_FILTER,
        )
        .of(C::View, S::Recordings)
        .hidden(),
        Spec::with_args::<StarRecordingById>(
            "Star Recording…",
            "Star one recording, so retention keeps it until it is deleted, or unstar it.",
            STAR_RECORDING,
        )
        .of(C::View, S::Recordings)
        .hidden(),
        Spec::with_args::<DeleteRecordingById>(
            "Delete Recording…",
            "Delete one ended recording and everything it holds from this computer, after asking.",
            RECORDING,
        )
        .of(C::View, S::Recordings)
        .hidden(),
        Spec::unit::<ShowActionLog>(
            "Show Action Log",
            "See what Flint changed on clusters from this computer, and how each change ended.",
        )
        .of(C::View, S::ActionLog),
        Spec::with_args::<SelectActionLogEntry>(
            "Select Action Log Entry…",
            "Show everything the action log says about one change.",
            ACTION_LOG_ENTRY,
        )
        .of(C::View, S::ActionLog)
        .hidden(),
        Spec::unit::<SelectNextActionLogEntry>(
            "Select Next Action Log Entry",
            "Move to the next entry of the action log, an older one.",
        )
        .of(C::View, S::ActionLog)
        .keys(&["down"], Some(ACTION_LOG_PLAIN)),
        Spec::unit::<SelectPreviousActionLogEntry>(
            "Select Previous Action Log Entry",
            "Move to the previous entry of the action log, a newer one.",
        )
        .of(C::View, S::ActionLog)
        .keys(&["up"], Some(ACTION_LOG_PLAIN)),
        Spec::unit::<RefreshActionLog>("Refresh Action Log", "Read the action log again.")
            .of(C::View, S::ActionLog),
        Spec::unit::<ExportActionLog>(
            "Export Action Log",
            "Save the whole action log to a file, one JSON entry a line.",
        )
        .of(C::View, S::ActionLog),
        Spec::unit::<CloseActionLog>("Close Action Log", "Close the Action Log screen.")
            .of(C::View, S::ActionLog)
            .keys(&["escape"], Some(ACTION_LOG_PLAIN)),
        Spec::with_args::<UnlockCluster>(
            "Unlock Cluster…",
            "Let Flint change a protected cluster and open shells in it until Flint quits, after \
             a confirmation naming its server.",
            CLUSTER,
        )
        .of(C::Cluster, S::Workspace),
        Spec::with_args::<RenameCluster>(
            "Rename Cluster…",
            "Choose the name Flint shows for a cluster. kubeconfig is not changed, and shells \
             keep the context name.",
            CLUSTER,
        )
        .of(C::Cluster, S::Workspace),
        Spec::with_args::<SetClusterPinned>(
            "Set Sidebar Pin…", "Pin or unpin a cluster at the top of the sidebar.",
            SIDEBAR_PIN,
        ).of(C::Cluster, S::Workspace).hidden(),
        Spec::with_args::<SetClusterTag>(
            "Set Cluster Colour Tag…",
            "Mark a cluster with a colour, for the server it points at now. Cosmetic: it changes \
             nothing about protection or trust.",
            CLUSTER_TAG,
        )
        .of(C::Cluster, S::Workspace),
        Spec::with_args::<ClearClusterTag>(
            "Clear Cluster Colour Tag…",
            "Remove a cluster's colour tag at the server it points at now.",
            CLUSTER,
        )
        .of(C::Cluster, S::Workspace),
        Spec::with_args::<LockCluster>(
            "Lock Cluster Again…",
            "Protect a cluster unlocked for this session again: read-only in Flint. Shells \
             already open keep running.",
            CLUSTER,
        )
        .of(C::Cluster, S::Workspace),
        Spec::with_args::<TrustCluster>(
            "Trust Cluster…",
            "Keep a cluster unlocked across restarts, pinned to its server, after a \
             confirmation naming it.",
            CLUSTER,
        )
        .of(C::Cluster, S::Workspace),
        Spec::with_args::<UntrustCluster>(
            "Stop Trusting Cluster…",
            "Protect a trusted cluster again, or remove a stale trust. Shells already open keep \
             running.",
            CLUSTER,
        )
        .of(C::Cluster, S::Workspace),
        Spec::unit::<RetryConnection>(
            "Retry Connection",
            "Connect to the active cluster again after a failure.",
        )
        .of(C::Cluster, S::Workspace)
        .keys(&["secondary-r"], Some(WORKSPACE)),
        Spec::unit::<CancelConnection>(
            "Cancel Connection",
            "Stop connecting to the active cluster and stop retrying it.",
        )
        .of(C::Cluster, S::Workspace),
        Spec::unit::<CopyConnectionError>(
            "Copy Connection Error",
            "Copy why the active cluster's connection failed, with its context, server and proxy \
             (credentials stay hidden).",
        )
        .of(C::Cluster, S::Workspace),
        Spec::unit::<WatchAllKinds>("Watch All Kinds", "Watch every kind on the active cluster.")
            .of(C::Cluster, S::Workspace),
        Spec::unit::<WatchOpenViewsOnly>(
            "Watch On View",
            "Watch the kinds of open views and the problem kinds, on the active cluster.",
        )
        .of(C::Cluster, S::Workspace),
        Spec::unit::<UseDefaultWatchMode>(
            "Use Default Watch Mode",
            "Let the active cluster follow the default watch mode.",
        )
        .of(C::Cluster, S::Workspace),
        Spec::unit::<DefaultWatchAllKinds>(
            "Watch All Kinds by Default",
            "Make watching every kind the default for all clusters.",
        )
        .of(C::Cluster, S::Workspace),
        Spec::unit::<DefaultWatchOpenViewsOnly>(
            "Watch On View by Default",
            "Make watching the kinds of open views and the problem kinds the default for all clusters.",
        )
        .of(C::Cluster, S::Workspace),
        // Navigation and panes.
        Spec::with_args::<OpenView>(
            "Open Kind…",
            "Open the list of a kind on the active cluster.",
            KIND,
        )
        .of(C::View, S::Workspace),
        Spec::unit::<ShowMetricsInstall>(
            "Show Metrics Server Install Command",
            "Open the Overview at the command that installs metrics-server.",
        )
        .of(C::View, S::Workspace)
        .hidden(),
        Spec::unit::<OpenClusterOverview>(
            "Open Cluster Overview",
            "Show what needs attention on the active cluster.",
        )
        .of(C::View, S::Navigation),
        Spec::unit::<OpenExternalSecrets>(
            "Open External Secrets",
            "Show the External Secrets operator's failing resources and stores on the active cluster, when it serves them.",
        )
        .of(C::View, S::Navigation),
        Spec::with_args::<RefreshExternalSecret>(
            "Refresh External Secret…",
            "Have the operator sync an ExternalSecret the External Secrets screen shows now, \
             after a review and a confirmation.",
            EXTERNAL_SECRET,
        )
        .of(C::Detail, S::Workspace)
        .hidden(),
        Spec::with_args::<RefreshExternalSecretsBehindStore>(
            "Refresh External Secrets Behind Store…",
            "Have the operator sync every failing and stale ExternalSecret behind a store the \
             External Secrets screen shows, after one review listing them and a confirmation.",
            SECRET_STORE,
        )
        .of(C::Detail, S::Workspace)
        .hidden(),
        Spec::with_args::<OpenExternalSecretsKind>(
            "Open External Secrets Count…",
            "Open the list behind a count of the External Secrets screen: the failing objects when \
             some fail, else all.",
            EXTERNAL_SECRETS_KIND,
        )
        .of(C::View, S::Workspace)
        .hidden(),
        Spec::with_args::<OpenExternalSecretsReadBy>(
            "Open External Secrets Reading From Store…",
            "Open the list of the ExternalSecrets that read from a store the External Secrets \
             screen shows.",
            SECRET_STORE,
        )
        .of(C::View, S::Workspace)
        .hidden(),
        Spec::with_args::<ShowExternalSecretsOf>(
            "Show External Secrets of Cluster…",
            "Narrow the lists of a set's External Secrets screen to one cluster, or show every \
             cluster's.",
            EXTERNAL_SECRETS_CLUSTER,
        )
        .of(C::View, S::Workspace)
        .hidden(),
        Spec::with_args::<ToggleExternalSecretsGroup>(
            "Toggle External Secrets Group…",
            "Show or hide what fails behind a root cause on the External Secrets screen.",
            EXTERNAL_SECRETS_ROW,
        )
        .of(C::View, S::Workspace)
        .hidden(),
        Spec::with_args::<ShowMoreExternalSecrets>(
            "Show More External Secrets Rows…",
            "Draw more rows of a list on the External Secrets screen.",
            EXTERNAL_SECRETS_LIST,
        )
        .of(C::View, S::Workspace)
        .hidden(),
        Spec::with_args::<super::dashboard::OpenProblemList>(
            "Open Problem List…",
            "Open the objects behind a problem tile of the cluster overview.",
            PROBLEM_CATEGORY,
        )
        .of(C::View, S::Dashboard)
        .hidden(),
        Spec::with_args::<super::dashboard::OpenShortWorkloads>(
            "Open Short Workloads…",
            "Open one kind of the workloads the cluster overview counts as short.",
            SHORT_WORKLOAD_KIND,
        )
        .of(C::View, S::Dashboard)
        .hidden(),
        Spec::with_args::<super::dashboard::held::OpenHeldObjects>(
            "Open Held Objects…",
            "Open the paused, held or protected objects of one kind the cluster overview counts.",
            HELD_KIND,
        )
        .of(C::View, S::Dashboard)
        .hidden(),
        Spec::with_args::<super::dashboard::SetHistoryRange>(
            "Set History Range…",
            "Choose the time window for CPU and memory on the cluster overview.",
            HISTORY_RANGE,
        )
        .of(C::View, S::Dashboard)
        .hidden(),
        Spec::unit::<super::dashboard::ToggleOverviewNodes>(
            "Toggle All Overview Nodes",
            "Show every node row of the cluster overview, or only the most allocated.",
        )
        .of(C::View, S::Dashboard),
        Spec::unit::<super::dashboard::CopyInstallCommand>(
            "Copy Install Command",
            "Copy the command that installs metrics-server on this cluster.",
        )
        .of(C::View, S::Dashboard),
        Spec::unit::<super::dashboard::ToggleOverviewProblems>(
            "Toggle All Overview Problems",
            "Show every problem row of the cluster overview, or only its top rows.",
        )
        .of(C::View, S::Dashboard),
        // Tab moves between panes, so the arrows move between the overview's links.
        Spec::unit::<super::dashboard::FocusNextLink>(
            "Focus Next Overview Link",
            "Move focus to the next link on the cluster overview.",
        )
        .of(C::View, S::Dashboard)
        .keys(&["down"], Some(DASHBOARD_PLAIN))
        .hidden(),
        Spec::unit::<super::dashboard::FocusPreviousLink>(
            "Focus Previous Overview Link",
            "Move focus to the previous link on the cluster overview.",
        )
        .of(C::View, S::Dashboard)
        .keys(&["up"], Some(DASHBOARD_PLAIN))
        .hidden(),
        Spec::unit::<FocusNextHomeCard>(
            "Focus Next Home Card",
            "Move focus to the next cluster card on Home.",
        )
        .of(C::View, S::Home)
        .keys(&["right"], Some(HOME_PLAIN))
        .hidden(),
        Spec::unit::<FocusPreviousHomeCard>(
            "Focus Previous Home Card",
            "Move focus to the previous cluster card on Home.",
        )
        .of(C::View, S::Home)
        .keys(&["left"], Some(HOME_PLAIN))
        .hidden(),
        Spec::unit::<FocusHomeProblems>(
            "Jump to Problems",
            "Move focus to the problem list on Home.",
        )
        .of(C::View, S::Home)
        .keys(&["p"], Some(HOME_PLAIN)),
        Spec::unit::<RecordProblemRow>(
            "Record Focused Problem",
            "Start recording the workload or pod the focused problem row names: its logs, events \
             and usage, kept on this computer while Flint runs. Reads only.",
        )
        .of(C::Detail, S::Home)
        .keys(&["r"], Some(PROBLEM_ROW_PLAIN)),
        Spec::with_args::<ToggleNavSection>(
            "Toggle Navigation Section…",
            "Open or close a section of the resource navigation or toggle its more row.",
            SECTION,
        )
        .of(C::View, S::Navigation)
        .hidden(),
        // The navigation's keys, while it has focus (UP-33).
        Spec::unit::<SelectPreviousKind>(
            "Select Previous Kind",
            "Move the navigation's selection up.",
        )
        .of(C::View, S::Navigation)
        .keys(&["up"], Some(NAVIGATION_PLAIN)),
        Spec::unit::<SelectNextKind>("Select Next Kind", "Move the navigation's selection down.")
            .of(C::View, S::Navigation)
            .keys(&["down"], Some(NAVIGATION_PLAIN)),
        Spec::unit::<OpenSelectedKind>(
            "Open Selected Kind",
            "Open the kind selected in the navigation, or open or close the selected section.",
        )
        .of(C::View, S::Navigation)
        .keys(&["enter"], Some(NAVIGATION_PLAIN)),
        Spec::unit::<ExpandSection>("Expand Section", "Open the selected navigation section.")
            .of(C::View, S::Navigation)
            .keys(&["right"], Some(NAVIGATION_PLAIN)),
        Spec::unit::<CollapseSection>(
            "Collapse Section",
            "Close the selected navigation section, or the section of the selected kind.",
        )
        .of(C::View, S::Navigation)
        .keys(&["left"], Some(NAVIGATION_PLAIN)),
        Spec::with_args::<OpenObject>(
            "Open Object…",
            "Open a kind's list with one of its objects selected and its details shown.",
            OBJECT,
        )
        .of(C::View, S::Workspace)
        .hidden(),
        Spec::with_args::<OpenRelatedObject>(
            "Open Related Object…",
            "Open an object the shown one names, such as its owner, on the same cluster.",
            RELATED_OBJECT,
        )
        .of(C::Detail, S::Workspace)
        .hidden(),
        Spec::with_args::<OpenHomeProblemList>(
            "Open Home Problem List…",
            "Open the problems counted on a watched cluster's card.",
            HOME_PROBLEM,
        )
        .of(C::View, S::Workspace)
        .hidden(),
        Spec::with_args::<OpenCrossClusterProblem>(
            "Open Dashboard Problem…",
            "Open the object of a problem on Home or the set dashboard.",
            OBJECT,
        )
        .of(C::View, S::Workspace)
        .hidden(),
        Spec::with_args::<ToggleProblemGroup>(
            "Toggle Problem Group…",
            "Show or hide the clusters affected by a workload problem.",
            PROBLEM_ROW_ARG,
        )
        .of(C::View, S::Workspace)
        .hidden(),
        Spec::with_args::<ShowProblemRowMenu>(
            "Show Problem Row Menu…",
            "Open the menu of a problem row on Home, the set dashboard or the Overview.",
            PROBLEM_ROW_ARG,
        )
        .of(C::View, S::Workspace)
        .hidden(),
        Spec::with_args::<OpenProblemLogs>(
            "Open Problem Logs…",
            "Open the logs of the pod or workload a problem row names, on its cluster's own \
             connection, without selecting the cluster.",
            PROBLEM_LOGS,
        )
        .of(C::Detail, S::Workspace)
        .hidden(),
        Spec::with_args::<SuppressProblem>(
            "Suppress Problem…",
            "Hide a problem locally until its suppression expires.",
            PROBLEM_ROW_ARG,
        )
        .of(C::Detail, S::Workspace)
        .hidden(),
        Spec::with_args::<OpenProblemLogsAcross>(
            "Open Problem Logs Across Clusters…",
            "Open one tab of the logs of a problem row's workload on every cluster it shows on, \
             or every set member, each line labelled with its cluster.",
            PROBLEM_ROW_ARG,
        )
        .of(C::Detail, S::Workspace)
        .hidden(),
        Spec::with_args::<OpenSetWorkloadLogs>(
            "Open Set Workload Logs…",
            "Open one tab of a workload's logs on every member of the open set, each line \
             labelled with its cluster.",
            SET_WORKLOAD_LOGS,
        )
        .of(C::Cluster, S::Workspace),
        Spec::with_args::<InvestigateProblem>(
            "Investigate Problem…",
            "Copy a read-only prompt for an agent about a problem row. Writes nothing.",
            PROBLEM_ROW_ARG,
        )
        .of(C::Detail, S::Workspace)
        .hidden(),
        Spec::with_args::<FleetFromHomeProblem>(
            "Start Fleet Action From Home Problem…",
            "Restart or scale a workload on the clusters Home's problem list shows it on, after \
             a per-cluster plan and one confirmation.",
            HOME_FLEET,
        )
        .of(C::Cluster, S::Workspace)
        .hidden(),
        Spec::unit::<GoBack>("Go Back", "Go back to the kind and object shown before.")
            .of(C::View, S::Workspace)
            .keys(&["secondary-["], Some(WORKSPACE)),
        Spec::unit::<GoForward>("Go Forward", "Go forward to the kind and object Go Back left.")
            .of(C::View, S::Workspace)
            .keys(&["secondary-]"], Some(WORKSPACE)),
        Spec::unit::<ToggleClusterSidebar>(
            "Toggle Cluster Sidebar",
            "Collapse the cluster sidebar to status markers or expand it.",
        )
        .of(C::View, S::Workspace)
        .keys(&["secondary-b"], Some(WORKSPACE)),
        Spec::unit::<ToggleNavigation>("Toggle Navigation Pane", "Hide or show the navigation pane.")
            .of(C::View, S::Workspace)
            .keys(&["secondary-alt-b"], Some(WORKSPACE)),
        Spec::unit::<BackToList>(
            "Back to List",
            "In a narrow window, return from the detail to the list, keeping the selection.",
        )
        .of(C::View, S::Workspace)
        .keys(&["secondary-shift-b"], Some(WORKSPACE)),
        // Tab and Shift-Tab, outside text fields: a field keeps them for moving between
        // controls, and a shell tab sends them to the shell.
        Spec::unit::<FocusNextPane>(
            "Focus Next Pane",
            "Move focus to the next stop: clusters, the sidebar's filter and buttons, navigation, \
             the main view (Home, a cluster set, the sign-in switch, overview or list), detail, \
             dock.",
        )
        .of(C::View, S::Workspace)
        .keys(&["tab"], Some(PANE_KEYS)),
        Spec::unit::<FocusPreviousPane>(
            "Focus Previous Pane",
            "Move focus to the previous stop: dock, detail, the main view, navigation, the \
             sidebar's buttons and filter, clusters.",
        )
        .of(C::View, S::Workspace)
        .keys(&["shift-tab"], Some(PANE_KEYS)),
        Spec::with_args::<SetPaneWidth>(
            "Set Pane Width…",
            "Resize the clusters, navigation or detail pane.",
            PANE,
        )
        .of(C::View, S::Workspace)
        .hidden(),
        // Namespaces.
        Spec::with_args::<ToggleNamespace>(
            "Toggle Namespace in Filter…",
            "Add a namespace to the filter, or remove it.",
            NAMESPACE,
        )
        .of(C::Namespace, S::Workspace),
        Spec::with_args::<AddNamespace>(
            "Add Namespace to Filter…",
            "Add a namespace to the filter by name, also one you may not list.",
            NAMESPACE,
        )
        .of(C::Namespace, S::Workspace),
        Spec::unit::<ShowAllNamespaces>("Show All Namespaces", "Clear the namespace filter.")
            .of(C::Namespace, S::Workspace),
        Spec::unit::<OpenNamespaceFilter>(
            "Open Namespace Filter",
            "Open the namespace filter's picker.",
        )
        .of(C::Namespace, S::Workspace),
        Spec::unit::<NamespacePickerNext>(
            "Next Namespace Control",
            "Move focus to the namespace picker's next control.",
        )
        .of(C::Namespace, S::Workspace)
        .keys(&["tab", "down"], Some(NAMESPACE_PICKER_KEYS))
        .hidden(),
        Spec::unit::<NamespacePickerPrevious>(
            "Previous Namespace Control",
            "Move focus to the namespace picker's previous control.",
        )
        .of(C::Namespace, S::Workspace)
        .keys(&["shift-tab", "up"], Some(NAMESPACE_PICKER_KEYS))
        .hidden(),
        Spec::with_args::<SetNamespaces>(
            "Set Namespace Filter…",
            "Show only these namespaces (remembered per cluster).",
            NAMESPACES,
        )
        .of(C::Namespace, S::Workspace)
        .hidden(),
        // Resource list.
        Spec::unit::<FocusFilter>("Focus Filter", "Move focus to the list's text filter.")
            .of(C::List, S::List)
            .keys(&["secondary-f"], Some(WORKSPACE)),
        Spec::unit::<EscapeFilter>(
            "Clear List Filter",
            "Clear the list's text filter, or return to the rows if it is empty.",
        )
        .of(C::List, S::List)
        .keys(&["escape"], Some(LIST_FILTER))
        .hidden(),
        Spec::unit::<FocusRows>(
            "Focus Rows",
            "Move focus from the filter back to the rows, keeping the filter text.",
        )
        .of(C::List, S::List)
        .keys(&["enter"], Some(LIST_FILTER))
        .hidden(),
        Spec::unit::<SelectFromFilter>(
            "Select From Filter",
            "Move focus from the filter to the rows, selecting the first if none is selected.",
        )
        .of(C::List, S::List)
        .keys(&["down"], Some(LIST_FILTER))
        .hidden(),
        Spec::unit::<SelectPrev>("Select Previous Row", "Move the selection up.")
            .of(C::List, S::List)
            .keys(&["up"], Some(PLAIN)),
        Spec::unit::<SelectNext>("Select Next Row", "Move the selection down.")
            .of(C::List, S::List)
            .keys(&["down"], Some(PLAIN)),
        Spec::unit::<SelectFirst>("Select First Row", "Select the first row.")
            .of(C::List, S::List)
            .keys(&["home"], Some(PLAIN)),
        Spec::unit::<SelectLast>("Select Last Row", "Select the last row.")
            .of(C::List, S::List)
            .keys(&["end"], Some(PLAIN)),
        Spec::unit::<ToggleWide>(
            "Toggle Wide Columns",
            "Show or hide the extra columns of kubectl get -o wide.",
        )
        .of(C::List, S::List),
        Spec::unit::<ToggleOldRevisions>(
            "Toggle Old ReplicaSet Revisions",
            "Show or hide old ReplicaSet revisions on the active cluster.",
        )
        .of(C::List, S::List)
        .keys(&["secondary-shift-y"], Some(LIST_ALONE)),
        Spec::unit::<ToggleProblemsOnly>(
            "Toggle Problems Only",
            "Show only the rows with problems, in a list of pods, workloads or nodes.",
        )
        .of(C::List, S::List),
        Spec::unit::<CloseDetail>(
            "Clear Selection",
            "Clear the selection, which closes the detail pane.",
        )
        .of(C::List, S::List)
        .keys(&["escape"], Some(LIST_ALONE))
        .hidden(),
        Spec::unit::<OpenSelectedRow>(
            "Open Selected Row",
            "Show the selected row's details, as clicking it does.",
        )
        .of(C::List, S::List)
        .keys(&["enter"], Some(LIST_ALONE))
        .hidden(),
        Spec::unit::<ShowRowMenu>(
            "Show Row Menu",
            "Open the menu for the selected resource or port forward, as a right-click does.",
        )
        .of(C::List, S::List)
        .keys(&["shift-f10", "menu"], Some(ROW_MENU)),
        Spec::with_args::<SelectRow>(
            "Select Object…",
            "Select an object in the open list and show its details.",
            ROW,
        )
        .of(C::List, S::List)
        .hidden(),
        Spec::with_args::<SortBy>(
            "Sort by Column…",
            "Cycle a column's sort. Numeric columns start descending and other columns start ascending.",
            COLUMN,
        )
        .of(C::List, S::List),
        Spec::with_args::<SortByAscending>(
            "Sort by Column, Ascending…",
            "Sort the chosen column in ascending order.",
            COLUMN,
        )
        .of(C::List, S::List),
        Spec::with_args::<SortByDescending>(
            "Sort by Column, Descending…",
            "Sort the chosen column in descending order.",
            COLUMN,
        )
        .of(C::List, S::List),
        // Cluster sets.
        Spec::unit::<ToggleClusterPicking>(
            "Choose Several Clusters",
            "Start or stop choosing several clusters in the sidebar.",
        )
        .of(C::Cluster, S::ClusterSets),
        Spec::with_args::<TogglePickedCluster>(
            "Toggle Cluster in Choice…",
            "Add a cluster to the sidebar's choice, or take it out.",
            CLUSTER,
        )
        .of(C::Cluster, S::ClusterSets)
        .hidden(),
        Spec::unit::<OpenPickedClusters>(
            "Open Chosen Clusters",
            "Run the chosen clusters as a set and open their combined list.",
        )
        .of(C::Cluster, S::ClusterSets),
        Spec::with_args::<SaveClusterSet>(
            "Save Cluster Set…",
            "Save the chosen clusters under a name.",
            SET_NAME,
        )
        .of(C::Cluster, S::ClusterSets),
        Spec::with_args::<OpenClusterSet>(
            "Open Cluster Set…",
            "Open a saved set as a combined list or, for large sets, a Home filter.",
            SET_NAME,
        )
        .of(C::Cluster, S::ClusterSets),
        Spec::with_args::<EditClusterSet>(
            "Edit Cluster Set Members…",
            "Add clusters to a saved set or take them out, choosing in the sidebar.",
            SET_NAME,
        )
        .of(C::Cluster, S::ClusterSets),
        Spec::unit::<UpdateClusterSet>(
            "Update Cluster Set",
            "Save the chosen clusters as the members of the set being edited.",
        )
        .of(C::Cluster, S::ClusterSets),
        Spec::with_args::<RenameClusterSet>(
            "Rename Cluster Set…",
            "Give a saved set a new name.",
            SET_NAME,
        )
        .of(C::Cluster, S::ClusterSets),
        Spec::with_args::<DeleteClusterSet>(
            "Delete Cluster Set…",
            "Delete a saved set, after confirming. Its clusters are not changed.",
            SET_NAME,
        )
        .of(C::Cluster, S::ClusterSets),
        Spec::unit::<CloseClusterSet>(
            "Close Cluster Set",
            "Stop the running set and close its combined list.",
        )
        .of(C::Cluster, S::ClusterSets),
        Spec::unit::<OpenClusterSetDashboard>(
            "Open Cluster Set Dashboard",
            "Show a card per cluster of the running set or large set selected on Home, worst first.",
        )
        .of(C::Cluster, S::ClusterSets),
        Spec::unit::<ShowClusterSetList>(
            "Show Cluster Set List",
            "Go back from the set's dashboard to its combined list.",
        )
        .of(C::Cluster, S::ClusterSets),
        Spec::unit::<WatchClusterSet>(
            "Watch Cluster Set",
            "Keep watching every member of the running set in the background. A member whose \
             sign-in runs a command without its own consent is skipped.",
        )
        .of(C::Cluster, S::ClusterSets),
        Spec::unit::<RestartAcrossSet>(
            "Restart Selected Workload Across Set",
            "Restart the selected workload on every member of the running set, one at a time, \
             after a per-member plan and one confirmation.",
        )
        .of(C::Detail, S::Workspace),
        Spec::unit::<ScaleAcrossSet>(
            "Scale Selected Workload Across Set",
            "Ask for a replica count, then scale the selected workload on every member of the \
             running set, one at a time, after a per-member plan and one confirmation.",
        )
        .of(C::Detail, S::Workspace),
        Spec::unit::<ApplyAcrossSet>(
            "Apply YAML to Selected Object Across Set",
            "Edit a manifest of the selected object, then apply it on every member of the \
             running set, one at a time, after a per-member dry run and one confirmation.",
        )
        .of(C::Detail, S::Workspace),
        Spec::unit::<DeleteAcrossSet>(
            "Delete Selected Object Across Set",
            "Delete the selected object on every member of the running set, one at a time, \
             after a per-member dry run and one confirmation.",
        )
        .of(C::Detail, S::Workspace),
        Spec::unit::<ShowFleetRun>(
            "Show Fleet Run Report",
            "Open the results of this window's fleet run, while it runs or once it has ended.",
        )
        .of(C::Cluster, S::Workspace),
        Spec::unit::<StopFleetRun>(
            "Stop Fleet Run",
            "Stop this window's fleet run before its next cluster. The cluster whose turn it is \
             runs to its end.",
        )
        .of(C::Cluster, S::Workspace),
        Spec::unit::<ContinueFleetRun>(
            "Continue Fleet Run on the Remaining Clusters",
            "Review, dry-run and confirm again the clusters an ended fleet run did not try, then \
             run on them.",
        )
        .of(C::Cluster, S::Workspace),
        Spec::unit::<DismissFleetRun>(
            "Dismiss Fleet Run Report",
            "Take the report of this window's ended fleet run away.",
        )
        .of(C::Cluster, S::Workspace),
        Spec::with_args::<OpenSetMember>(
            "Open Set Member…",
            "Open one member from the set dashboard: in the combined list, or by itself.",
            CLUSTER,
        )
        .of(C::Cluster, S::ClusterSets)
        .hidden(),
        Spec::with_args::<RetrySetMember>(
            "Retry Set Member…",
            "Connect a member of the open set again now, after its connection failed.",
            CLUSTER,
        )
        .of(C::Cluster, S::ClusterSets),
        Spec::with_args::<OpenSetProblem>(
            "Open Set Problem…",
            "Open the combined list filtered to what a dashboard count counted.",
            SET_PROBLEM,
        )
        .of(C::Cluster, S::ClusterSets)
        .hidden(),
        Spec::with_args::<OpenSetHelmRelease>(
            "Open Set Helm Release…",
            "Open one member's Helm releases tab on a release of the set's matrix.",
            SET_HELM_RELEASE,
        )
        .of(C::Cluster, S::ClusterSets)
        .hidden(),
        Spec::unit::<ToggleSetHelmDifferences>(
            "Show Only Set Helm Differences",
            "Show only the releases of the set's Helm matrix known to differ, or all again.",
        )
        .of(C::Cluster, S::ClusterSets),
        Spec::unit::<ScrollSetHelmLeft>(
            "Scroll Set Helm Columns Left",
            "Scroll the member columns of the set's Helm matrix left.",
        )
        .of(C::Cluster, S::ClusterSets)
        .keys(&["shift-left"], Some(SET_HELM))
        .hidden(),
        Spec::unit::<ScrollSetHelmRight>(
            "Scroll Set Helm Columns Right",
            "Scroll the member columns of the set's Helm matrix right.",
        )
        .of(C::Cluster, S::ClusterSets)
        .keys(&["shift-right"], Some(SET_HELM))
        .hidden(),
        Spec::unit::<RefreshSetHelm>(
            "Refresh Set Helm Matrix",
            "Reload Helm releases across the running set.",
        )
        .of(C::Cluster, S::ClusterSets)
        .hidden(),
        Spec::unit::<CompareSetHelmVersions>(
            "Compare Set Helm Versions",
            "Read the Helm records of the visible page from every member of the running set and \
             compare chart and app versions. Paging on reads the newly shown page.",
        )
        .of(C::Cluster, S::ClusterSets),
        Spec::unit::<PreviousSetHelmPage>(
            "Previous Set Helm Page",
            "Show the previous page of the set's Helm matrix.",
        )
        .of(C::Cluster, S::ClusterSets)
        .hidden(),
        Spec::unit::<NextSetHelmPage>(
            "Next Set Helm Page",
            "Show the next page of the set's Helm matrix.",
        )
        .of(C::Cluster, S::ClusterSets)
        .hidden(),
        // The combined list.
        Spec::with_args::<SelectCombinedRow>(
            "Select Combined Row…",
            "Select a row of the combined list by its cluster and uid.",
            COMBINED_ROW,
        )
        .of(C::List, S::CombinedList)
        .hidden(),
        Spec::with_args::<SortCombined>(
            "Sort Combined List…",
            "Sort the combined list by a column.",
            COMBINED_COLUMN,
        )
        .of(C::List, S::CombinedList)
        .hidden(),
        Spec::with_args::<ToggleClusterFilter>(
            "Filter Combined List by Cluster…",
            "Add a cluster to the combined list's filter, or take it out.",
            CLUSTER,
        )
        .of(C::List, S::CombinedList)
        .hidden(),
        Spec::with_args::<ToggleClusterGroup>(
            "Collapse Cluster Group…",
            "Collapse or expand a cluster's group in the combined list.",
            CLUSTER,
        )
        .of(C::List, S::CombinedList)
        .hidden(),
        Spec::unit::<ToggleGroupByCluster>(
            "Group Combined List by Cluster",
            "Turn grouping the combined list by cluster on or off.",
        )
        .of(C::List, S::CombinedList),
        Spec::unit::<ToggleGroupsWorstFirst>(
            "Order Cluster Groups Worst First",
            "Group the combined list by cluster with the worst problems first, or by name again.",
        )
        .of(C::List, S::CombinedList),
        Spec::unit::<ToggleCombinedWide>(
            "Toggle Wide Combined Columns",
            "Show or hide the combined list's extra columns.",
        )
        .of(C::List, S::CombinedList),
        Spec::unit::<ToggleCombinedOldRevisions>(
            "Toggle Combined Old ReplicaSet Revisions",
            "Show or hide old ReplicaSet revisions in the combined list.",
        )
        .of(C::List, S::CombinedList),
        Spec::unit::<ToggleCombinedProblems>(
            "Toggle Combined Problems Only",
            "Show only the combined list's rows with problems.",
        )
        .of(C::List, S::CombinedList),
        Spec::unit::<ShowAllCombinedRows>(
            "Show All Combined Rows",
            "Show every row again after a dashboard narrowed the combined list.",
        )
        .of(C::List, S::CombinedList),
        // Detail pane.
        Spec::unit::<Close>("Close Detail", "Close the detail pane.")
            .of(C::Detail, S::Detail)
            .keys(&["escape"], Some(PLAIN)),
        Spec::unit::<ShowOverview>("Show Overview", "Show the object's overview.")
            .of(C::Detail, S::Detail)
            .keys(&["secondary-1"], Some(WORKSPACE)),
        Spec::unit::<ShowYaml>("Show YAML", "Show the object as YAML.")
            .of(C::Detail, S::Detail)
            .keys(&["secondary-2"], Some(WORKSPACE)),
        Spec::unit::<Refresh>("Refresh Object", "Fetch the shown object again.")
            .of(C::Detail, S::Detail)
            .keys(&["secondary-r"], Some(WORKSPACE)),
        Spec::unit::<ToggleManagedFields>(
            "Toggle Managed Fields",
            "Show or hide metadata.managedFields in the YAML.",
        )
        .of(C::Detail, S::Detail),
        Spec::unit::<EditYaml>("Edit YAML", "Edit the object's YAML.").of(C::Detail, S::Detail),
        Spec::unit::<ReviewYamlEdit>(
            "Review YAML Edit",
            "Run a server dry run of the edit and show its diff.",
        )
        .of(C::Detail, S::Detail),
        Spec::unit::<ApplyYamlEdit>(
            "Apply YAML Edit",
            "Apply the reviewed edit, after a confirmation.",
        )
        .of(C::Detail, S::Detail),
        Spec::unit::<ReloadYamlEdit>(
            "Reload YAML Edit",
            "Reload an object that changed, keep the edit, and review it again.",
        )
        .of(C::Detail, S::Detail),
        Spec::unit::<BackToYamlEdit>("Back to YAML Edit", "Go back from the diff to the editor.")
            .of(C::Detail, S::Detail),
        Spec::unit::<CancelYamlEdit>(
            "Cancel YAML Edit",
            "Discard the edit, asking first if it has changes.",
        )
        .of(C::Detail, S::Detail),
        Spec::unit::<GoToYamlProblem>(
            "Go to YAML Problem",
            "Put the cursor on the line of the problem named above the editor.",
        )
        .of(C::Detail, S::Detail),
        Spec::unit::<NextYamlProblem>(
            "Next YAML Problem",
            "Go to the next problem in the edited YAML.",
        )
        .of(C::Detail, S::Detail),
        Spec::unit::<PreviousYamlProblem>(
            "Previous YAML Problem",
            "Go to the previous problem in the edited YAML.",
        )
        .of(C::Detail, S::Detail),
        Spec::unit::<ToggleLabels>("Toggle Labels", "Expand or collapse the labels.")
            .of(C::Detail, S::Detail),
        Spec::unit::<ToggleAnnotations>(
            "Toggle Annotations",
            "Expand or collapse the annotations.",
        )
        .of(C::Detail, S::Detail),
        Spec::unit::<ToggleIdentifiers>(
            "Toggle Details",
            "Show or hide the object's UID, versions and finalizers.",
        )
        .of(C::Detail, S::Detail),
        Spec::with_args::<ToggleSecretValue>(
            "Toggle Secret Value…",
            "Reveal or hide one value of a Secret.",
            KEY,
        )
        .of(C::Detail, S::Detail)
        .hidden(),
        Spec::unit::<OpenLogs>(
            "Open Logs",
            "Open the selected pod's logs, or every pod of the selected workload merged, in the dock.",
        )
            .of(C::Logs, S::Detail)
            .keys(&["secondary-l"], Some(WORKSPACE)),
        Spec::unit::<OpenPreviousLogs>(
            "Open Previous Logs",
            "Open the logs of the previous instance of the selected pod's container.",
        )
        .of(C::Logs, S::Detail)
        .keys(&["secondary-shift-l"], Some(WORKSPACE)),
        Spec::with_args::<OpenContainerLogs>(
            "Open Container Logs…",
            "Open the logs of one container of the shown pod, or of its previous instance.",
            CONTAINER,
        )
        .of(C::Logs, S::Detail),
        Spec::unit::<OpenShell>(
            "Open Shell",
            "Open a shell (bash, else sh) in the selected pod, or the selected workload's first ready pod, in the dock.",
        )
        .of(C::Terminal, S::Detail)
        .keys(&["secondary-shift-e"], Some(WORKSPACE)),
        Spec::with_args::<OpenContainerShell>(
            "Open Container Shell…",
            "Open a shell (bash, else sh) in one container of the shown pod, in the dock.",
            SHELL_CONTAINER,
        )
        .of(C::Terminal, S::Detail),
        Spec::with_args::<OpenShellWithCommand>(
            "Open Shell with Command…",
            "Choose what a shell runs (bash, sh or your own command) in the selected pod, or the selected workload's first ready pod.",
            SHELL_TARGET,
        )
        .of(C::Terminal, S::Workspace),
        Spec::with_args::<RunShellCommand>(
            "Run Shell Command…",
            "Open a shell that runs the command the Open Shell with Command dialog picked.",
            &[OTHER_CONTAINER],
        )
        .of(C::Terminal, S::Detail)
        .hidden(),
        Spec::unit::<ForwardPort>(
            "Forward Port",
            "Forward a local port to the selected pod or service. It listens on 127.0.0.1 only.",
        )
        .of(C::Detail, S::Workspace),
        Spec::unit::<ShowPortForwards>(
            "Show Port Forwards",
            "Show this window's port forwards, on every cluster, in the dock.",
        )
        .of(C::View, S::Workspace),
        Spec::with_args::<ShowPortForward>(
            "Show Port Forward…",
            "Show one port forward's row in the port forward panel.",
            FORWARD_ID,
        )
        .of(C::View, S::Workspace)
        .hidden(),
        Spec::with_args::<CopyForwardAddress>(
            "Copy Forward Address…",
            "Copy a running port forward's local address.",
            FORWARD_ID,
        )
        .of(C::View, S::Workspace)
        .hidden(),
        Spec::with_args::<CopyForwardUrl>(
            "Copy Forward URL…",
            "Copy the URL of a running port forward to an HTTP port.",
            FORWARD_ID,
        )
        .of(C::View, S::Workspace)
        .hidden(),
        Spec::with_args::<ShowClusterSessions>(
            "Show Cluster Sessions…",
            "Show the dock on what is open on one cluster. The selected cluster stays.",
            CLUSTER,
        )
        .of(C::View, S::Workspace)
        .hidden(),
        Spec::unit::<ClearEndedForwards>(
            "Clear Ended Port Forwards",
            "Take the rows of ended port forwards out of the panel. Running ones stay.",
        )
        .of(C::View, S::Workspace),
        Spec::unit::<ShowForwardFailure>(
            "Show Failed Port Forward",
            "Show the row of the port forward that failed last, while its notice shows.",
        )
        .of(C::View, S::Workspace),
        Spec::unit::<DismissForwardFailures>(
            "Dismiss Port Forward Failures",
            "Take the notices of failed port forwards away. Their rows stay in the panel.",
        )
        .of(C::View, S::Workspace),
        Spec::unit::<StopAllPortForwards>(
            "Stop All Port Forwards",
            "Stop every port forward in this window.",
        )
        .of(C::View, S::Workspace),
        Spec::unit::<StartPortForward>(
            "Start Port Forward",
            "Start the forward the port forward panel's form describes.",
        )
        .of(C::View, S::Workspace)
        .hidden(),
        Spec::with_args::<StopPortForward>(
            "Stop Port Forward…",
            "Stop one port forward, or dismiss its row once it has ended.",
            FORWARD_ID,
        )
        .of(C::View, S::Workspace)
        .hidden(),
        Spec::with_args::<RestartPortForward>(
            "Restart Port Forward…",
            "Start an ended port forward again, on the same target and local port.",
            FORWARD_ID,
        )
        .of(C::View, S::Workspace)
        .hidden(),
        Spec::with_args::<OpenForwardedPort>(
            "Open Forwarded Port…",
            "Open a running port forward's local address in the browser.",
            FORWARD_ID,
        )
        .of(C::View, S::Workspace)
        .hidden(),
        Spec::unit::<DeleteObject>(
            "Delete Selected Object",
            "Delete the selected object, after a review and a confirmation naming it.",
        )
        .of(C::Detail, S::Workspace),
        Spec::unit::<ScaleObject>(
            "Scale Selected Workload",
            "Ask for a replica count for the selected workload, then review and confirm it.",
        )
        .of(C::Detail, S::Workspace),
        Spec::unit::<RestartObject>(
            "Restart Selected Workload",
            "Restart the pods of the selected Deployment, DaemonSet or StatefulSet, after a \
             confirmation.",
        )
        .of(C::Detail, S::Workspace),
        Spec::unit::<UndoRollout>(
            "Undo Selected Deployment's Rollout",
            "Put back the pod template of the selected Deployment's previous revision, after a \
             confirmation that shows the template's diff.",
        )
        .of(C::Detail, S::Workspace),
        Spec::unit::<CordonNode>(
            "Cordon Selected Node",
            "Stop new pods landing on the selected node, after a confirmation.",
        )
        .of(C::Detail, S::Workspace),
        Spec::unit::<UncordonNode>(
            "Uncordon Selected Node",
            "Let new pods land on the selected node again, after a confirmation.",
        )
        .of(C::Detail, S::Workspace),
        Spec::unit::<DrainNode>(
            "Drain Selected Node",
            "Choose what a drain of the selected node may evict, then review and confirm it.",
        )
        .of(C::Detail, S::Workspace),
        Spec::unit::<ShowDrainReport>(
            "Show Drain Report",
            "Open what the latest drain did, also when it stopped early.",
        )
        .of(C::Detail, S::Workspace),
        Spec::unit::<StopFollowingRollouts>(
            "Stop Following Rollouts",
            "Stop following every rollout this window follows. Nothing is sent to the cluster.",
        )
        .of(C::Detail, S::Workspace),
        Spec::with_args::<StopFollowingRollout>(
            "Stop Following Rollout…",
            "Stop following one rollout, by its line. Nothing is sent to the cluster.",
            FOLLOW_ID,
        )
        .of(C::Detail, S::Workspace)
        .hidden(),
        Spec::unit::<DismissWriteNotices>(
            "Dismiss All Write Notices",
            "Take down every notice of a write that did not end well. Nothing is sent to the \
             cluster.",
        )
        .of(C::Detail, S::Workspace),
        Spec::unit::<ToggleWriteNotices>(
            "Show All Write Notices",
            "Show every notice of a write that did not end well, or only the newest five.",
        )
        .of(C::Detail, S::Workspace),
        Spec::with_args::<OpenWriteNotice>(
            "Open Written Object…",
            "Open the object of a write that did not end well on its cluster, by its notice.",
            WRITE_NOTICE_ID,
        )
        .of(C::Detail, S::Workspace)
        .hidden(),
        Spec::with_args::<DismissWriteNotice>(
            "Dismiss Write Notice…",
            "Take down the notice of a write that did not end well. Nothing is sent to the \
             cluster.",
            WRITE_NOTICE_ID,
        )
        .of(C::Detail, S::Workspace)
        .hidden(),
        Spec::unit::<PauseAutoscaler>(
            "Pause Selected Autoscaler",
            "Stop the selected KEDA ScaledObject scaling, at its current replicas, after a \
             confirmation.",
        )
        .of(C::Detail, S::Workspace),
        Spec::unit::<HoldReplicas>(
            "Hold Selected Autoscaler's Replicas",
            "Ask for a replica count to hold the selected KEDA ScaledObject's workload or \
             HorizontalPodAutoscaler at, then review and confirm it.",
        )
        .of(C::Detail, S::Workspace),
        Spec::unit::<ResumeAutoscaler>(
            "Resume Selected Autoscaler",
            "Let the selected KEDA ScaledObject or held HorizontalPodAutoscaler scale again, \
             after a confirmation.",
        )
        .of(C::Detail, S::Workspace),
        Spec::unit::<ProtectNode>(
            "Protect Selected Node from Disruption",
            "Keep Karpenter from consolidating the selected node it manages or replacing it for \
             drift, after a confirmation.",
        )
        .of(C::Detail, S::Workspace),
        Spec::unit::<UnprotectNode>(
            "Allow Disruption of Selected Node",
            "Let Karpenter disrupt the selected node it manages again, after a confirmation.",
        )
        .of(C::Detail, S::Workspace),
        Spec::unit::<SuspendCronJob>(
            "Suspend Selected CronJob",
            "Stop the selected CronJob from starting Jobs on its schedule, after a confirmation. \
             Jobs already running keep running.",
        )
        .of(C::Detail, S::Workspace),
        Spec::unit::<ResumeCronJob>(
            "Resume Selected CronJob",
            "Let the selected suspended CronJob start Jobs on its schedule again, after a \
             confirmation.",
        )
        .of(C::Detail, S::Workspace),
        Spec::unit::<TriggerCronJob>(
            "Trigger Selected CronJob Now",
            "Create a Job from the selected CronJob's template now, outside its schedule, after a \
             confirmation that shows the exact Job.",
        )
        .of(C::Detail, S::Workspace),
        Spec::unit::<OpenCompare>(
            "Compare Across Clusters",
            "Compare the selected object across the connected clusters. Read-only.",
        )
        .of(C::Detail, S::Workspace),
        Spec::with_args::<CompareObject>(
            "Compare Object Across Clusters…",
            "Compare one exact object across the connected clusters. Read-only.",
            COMPARE_OBJECT,
        )
        .of(C::Detail, S::Workspace)
        .hidden(),
        Spec::unit::<RefreshCompare>("Refresh Comparison", "Read the compared object again.")
            .of(C::Detail, S::Compare)
            .keys(&["secondary-r"], Some(COMPARE_VIEW)),
        Spec::with_args::<ReopenCompareColumn>(
            "Reopen Compared Cluster…",
            "Read a compared cluster whose connection changed, as it is now.",
            REOPEN_COMPARE,
        )
        .of(C::Detail, S::Compare)
        .hidden(),
        Spec::unit::<ToggleCompareSame>("Toggle Matching Fields", "Show the fields that match.")
            .of(C::Detail, S::Compare),
        Spec::unit::<ToggleCompareVolatile>(
            "Toggle Cluster-Assigned Fields",
            "Include the metadata each cluster assigns for itself.",
        )
        .of(C::Detail, S::Compare),
        Spec::unit::<ToggleCompareStatus>(
            "Toggle Compared Status",
            "Compare the object's status on each cluster too.",
        )
        .of(C::Detail, S::Compare),
        Spec::unit::<CopyComparison>(
            "Copy Comparison",
            "Copy the differing fields with their clusters and values as Markdown. A Secret's \
             values stay hidden.",
        )
        .of(C::Detail, S::Compare),
        Spec::with_args::<SelectCompareRow>(
            "Show Compared Field…",
            "Read one compared field's path and values in full, or close it.",
            COMPARE_ROW,
        )
        .of(C::Detail, S::Compare)
        .hidden(),
        Spec::unit::<SelectNextCompareRow>(
            "Select Next Compared Field",
            "Move to the next field of the comparison.",
        )
        .of(C::Detail, S::Compare)
        .keys(&["down"], Some(COMPARE_PLAIN)),
        Spec::unit::<SelectPreviousCompareRow>(
            "Select Previous Compared Field",
            "Move to the previous field of the comparison.",
        )
        .of(C::Detail, S::Compare)
        .keys(&["up"], Some(COMPARE_PLAIN)),
        Spec::unit::<ToggleCompareRow>(
            "Toggle Full Field Values",
            "Read the selected field's path and values in full, or close them.",
        )
        .of(C::Detail, S::Compare)
        .keys(&["enter"], Some(COMPARE_PLAIN)),
        Spec::unit::<CollapseCompareRow>(
            "Close Full Field Values",
            "Close the field read in full.",
        )
        .of(C::Detail, S::Compare)
        .keys(&["escape"], Some(COMPARE_PLAIN)),
        Spec::unit::<PageUpCompareField>(
            "Page Up in Comparison",
            "Scroll the field read in full, or the list of fields, up by a page.",
        )
        .of(C::Detail, S::Compare)
        .keys(&["pageup"], Some(COMPARE_PLAIN)),
        Spec::unit::<PageDownCompareField>(
            "Page Down in Comparison",
            "Scroll the field read in full, or the list of fields, down by a page.",
        )
        .of(C::Detail, S::Compare)
        .keys(&["pagedown"], Some(COMPARE_PLAIN)),
        Spec::unit::<ScrollToCompareFieldStart>(
            "Go to Start of Comparison",
            "Go to the start of the field read in full, or to the first field.",
        )
        .of(C::Detail, S::Compare)
        .keys(&["home"], Some(COMPARE_PLAIN)),
        Spec::unit::<ScrollToCompareFieldEnd>(
            "Go to End of Comparison",
            "Go to the end of the field read in full, or to the last field.",
        )
        .of(C::Detail, S::Compare)
        .keys(&["end"], Some(COMPARE_PLAIN)),
        Spec::unit::<CopyComparePath>("Copy Field Path", "Copy the selected field's full path.")
            .of(C::Detail, S::Compare),
        Spec::with_args::<CopyCompareValue>(
            "Copy Field Value…",
            "Copy the opened field's full value on one cluster. A hidden value is not copied.",
            CLUSTER,
        )
        .of(C::Detail, S::Compare),
        Spec::with_args::<ToggleFleetTarget>(
            "Toggle Fleet Target…",
            "In a fleet action's target list, take a cluster out of the run or put it back.",
            CLUSTER,
        )
        .of(C::Cluster, S::Dialog)
        .hidden(),
        Spec::with_args::<ViewFleetDiff>(
            "View Fleet Diff…",
            "Under a fleet plan, open one cluster's whole dry-run diff.",
            CLUSTER,
        )
        .of(C::Cluster, S::Dialog)
        .hidden(),
        Spec::with_args::<RunFleetFirst>(
            "Run Fleet Action First…",
            "In a fleet plan, put one cluster first in the run. The others keep their order.",
            CLUSTER,
        )
        .of(C::Cluster, S::Dialog)
        .hidden(),
        Spec::unit::<ToggleFleetPause>(
            "Pause Fleet Run After First Cluster",
            "In a fleet plan, end the run after its first cluster, or let it go through.",
        )
        .of(C::Cluster, S::Dialog)
        .hidden(),
        Spec::unit::<EditFleetManifestAgain>(
            "Edit Fleet Manifest Again",
            "In a fleet apply's target list, go back to the manifest to edit and review it again.",
        )
        .of(C::Cluster, S::Dialog)
        .hidden(),
        Spec::with_args::<ToggleDrainOption>(
            "Toggle Drain Option…",
            "In the drain dialog, turn an option on or off.",
            DRAIN_OPTION,
        )
        .of(C::Detail, S::Dialog)
        .hidden(),
        Spec::with_args::<OpenSelectorLogs>(
            "Open Logs by Label Selector…",
            "Open the merged logs of every pod matching a label selector on the active cluster, in the dock.",
            SELECTOR,
        )
        .of(C::Logs, S::Workspace),
        Spec::with_args::<CopyRowName>(
            "Copy Name…",
            "Copy a row's name to the clipboard.",
            COPY_ROW_NAME,
        )
        .of(C::Detail, S::Workspace)
        .hidden(),
        Spec::with_args::<ShowPods>(
            "Show Pods…",
            "Open the pods list narrowed to the pods of one workload. Read-only.",
            SHOW_PODS,
        )
        .of(C::Detail, S::Workspace)
        .hidden(),
        Spec::with_args::<OpenJobLogs>(
            "Open Job Logs…",
            "Open the merged logs of the pods of one Job, in the dock. Read-only.",
            JOB_LOGS,
        )
        .of(C::Logs, S::Workspace)
        .hidden(),
        // The dock.
        Spec::unit::<ToggleDock>("Toggle Dock", "Show or hide the bottom dock.")
            .of(C::View, S::Dock)
            .keys(&["secondary-j"], Some(WORKSPACE)),
        Spec::unit::<MaximizeDock>("Maximize Dock", "Fill the main area with the dock or restore its height.")
            .of(C::View, S::Workspace)
            .keys(&["secondary-alt-j"], Some(WORKSPACE)),
        Spec::unit::<CloseActiveTab>(
            "Close Dock Tab",
            "Close the dock's active tab, ending its session. Its key, Cmd-W, closes the window \
             when the dock shows no tab.",
        )
        .of(C::View, S::Dock)
        // Wherever focus is in the window, not only in the dock (#177).
        .keys(&["secondary-w"], Some(WORKSPACE)),
        Spec::unit::<CloseEndedTabs>(
            "Close Ended Dock Tabs",
            "Close every log and shell tab whose session ended or failed. Running ones stay.",
        )
        .of(C::View, S::Dock),
        Spec::unit::<NextTab>("Next Dock Tab", "Show the dock's next tab.")
            .of(C::View, S::Dock)
            .keys(&["ctrl-tab"], Some(DOCK)),
        Spec::unit::<PrevTab>("Previous Dock Tab", "Show the dock's previous tab.")
            .of(C::View, S::Dock)
            .keys(&["ctrl-shift-tab"], Some(DOCK)),
        Spec::unit::<ShowTabList>(
            "Show Dock Tabs",
            "List every dock tab, with its cluster and status, and show the one picked.",
        )
        .of(C::View, S::Dock)
        .keys(&["secondary-shift-j"], Some(WORKSPACE)),
        Spec::unit::<ScrollTabsLeft>(
            "Scroll Dock Tabs Left",
            "Scroll the dock's tab strip one tab to the left without changing the active tab.",
        )
        .of(C::View, S::Dock),
        Spec::unit::<ScrollTabsRight>(
            "Scroll Dock Tabs Right",
            "Scroll the dock's tab strip one tab to the right without changing the active tab.",
        )
        .of(C::View, S::Dock),
        Spec::unit::<ReconnectLogs>(
            "Reconnect Logs",
            "Open the active log tab's stream again once it ended or failed, in a new tab beside \
             it (the ended tab keeps its lines) with the same search, filters, range and view. Only \
             on the connection the tab was opened on.",
        )
        .of(C::Logs, S::Dock)
        .keys(&["secondary-r"], Some(DOCK)),
        Spec::unit::<OpenNewLogs>(
            "Open New Logs",
            "Read the ended log tab's logs on the connection its context has now, in a tab of their \
             own. For a context whose definition in kubeconfig changed in any part, which Reconnect \
             and another range refuse.",
        )
        .of(C::Logs, S::Workspace),
        Spec::unit::<RestartShell>(
            "Restart Shell",
            "Start a new shell once the active shell tab's exited or failed, in a new tab beside \
             it (the ended tab keeps its output), on the API server the tab was opened on. Not \
             after a failure that would only repeat.",
        )
        .of(C::Terminal, S::Dock)
        .keys(RESTART_SHELL, Some(DOCK)),
        Spec::unit::<OpenShellLogs>(
            "Open Logs of Shell's Container",
            "Open the logs of the container the active shell tab found no shell in.",
        )
        .of(C::Logs, S::Workspace),
        Spec::unit::<CopyTabError>(
            "Copy Tab Error",
            "Copy the full error text of the active shell or log tab that failed, as the tab has \
             it (anything hidden from the tab stays hidden), under a line saying where and when \
             it failed.",
        )
        .of(C::View, S::Dock),
        Spec::unit::<ToggleTabErrorDetails>(
            "Toggle Tab Error Details",
            "Show or hide the full error text the active shell or log tab that failed was given \
             (the headline stays).",
        )
        .of(C::View, S::Dock),
        Spec::with_args::<ActivateTab>("Show Dock Tab…", "Show a dock tab by its id.", TAB)
            .of(C::View, S::Dock)
            .hidden(),
        Spec::with_args::<CloseTab>(
            "Close Dock Tab by Id…",
            "Close a dock tab by its id, ending its session.",
            TAB,
        )
        .of(C::View, S::Dock)
        .hidden(),
        Spec::with_args::<SetDockHeight>("Set Dock Height…", "Resize the bottom dock.", HEIGHT)
            .of(C::View, S::Workspace)
            .hidden(),
        // A log tab.
        Spec::unit::<TogglePause>(
            "Toggle Pause",
            "Pause following (new lines are held back), or resume it.",
        )
        .of(C::Logs, S::Logs)
        .keys(&["space"], Some(LOG_PLAIN)),
        Spec::unit::<JumpToEnd>(
            "Jump to Newest Line",
            "Scroll to the newest line and follow again, resuming a pause.",
        )
        .of(C::Logs, S::Logs)
        .keys(&["end", "secondary-down"], Some(LOG_PLAIN)),
        Spec::unit::<JumpToStart>("Jump to Oldest Line", "Scroll to the oldest line shown.")
            .of(C::Logs, S::Logs)
            .keys(&["home", "secondary-up"], Some(LOG_PLAIN)),
        Spec::unit::<ToggleTimestamps>(
            "Toggle Timestamps",
            "Show or hide each line's timestamp, without reloading.",
        )
        .of(C::Logs, S::Logs)
        .keys(&["t"], Some(LOG_PLAIN)),
        Spec::unit::<ToggleSources>(
            "Toggle Pod Prefix",
            "Show or hide each workload line's pod and container, without reloading.",
        )
        .of(C::Logs, S::Logs)
        .keys(&["p"], Some(LOG_PLAIN)),
        Spec::unit::<ToggleGrouped>(
            "Toggle Group by Pod",
            "Show a workload's lines grouped by pod, or merged into one timeline by timestamp, \
             without reloading.",
        )
        .of(C::Logs, S::Logs)
        .keys(&["g"], Some(LOG_PLAIN)),
        Spec::unit::<ToggleWrap>("Toggle Line Wrap", "Wrap long lines, or cut them at the edge.")
            .of(C::Logs, S::Logs)
            .keys(&["w"], Some(LOG_PLAIN)),
        Spec::unit::<ToggleMatchingOnly>(
            "Toggle Matching Lines Only",
            "Show only the lines matching the search, with their context, or every line.",
        )
        .of(C::Logs, S::Logs)
        .keys(&["m"], Some(LOG_PLAIN)),
        Spec::unit::<ToggleExclude>(
            "Toggle Exclude Lines",
            "Open the field for a text to exclude and hide the lines containing it, or show them \
             again.",
        )
        .of(C::Logs, S::Logs)
        .keys(&["x"], Some(LOG_PLAIN)),
        Spec::unit::<CycleLogLevels>(
            "Cycle Log Levels",
            "Step through All Levels, Warn+ (warnings and errors) and Errors Only.",
        )
        .of(C::Logs, S::Logs)
        .keys(&["e"], Some(LOG_PLAIN)),
        Spec::with_args::<ChooseLogLevels>(
            "Set Log Levels…",
            "Which lines the log tab shows: All Levels, Warn+ (warnings and errors) or Errors Only.",
            LOG_LEVELS,
        )
        .of(C::Logs, S::Logs),
        Spec::unit::<ToggleLogRegex>(
            "Toggle Regex Search",
            "Read the log search and the text to exclude as regular expressions, or as plain text.",
        )
        .of(C::Logs, S::Logs)
        .keys(&["secondary-alt-r"], Some(LOG_VIEW)),
        Spec::with_args::<SetLogContext>(
            "Set Context Lines…",
            "How many lines to show around each line a filtered log tab shows.",
            LOG_CONTEXT,
        )
        .of(C::Logs, S::Logs),
        Spec::with_args::<ChooseLogRange>(
            "Set Log Range…",
            "How far back the log tab reads: all lines, the newest lines, or the last few minutes or hours. Earlier lines stay until the new range delivers lines.",
            LOG_RANGE_CHOICE,
        )
        .of(C::Logs, S::Logs),
        Spec::with_args::<SetLogSince>(
            "Read Logs Since a Time…",
            "Read the log tab from a time on, as 2024-05-01T12:00:00Z. Earlier lines stay until the new range delivers lines.",
            LOG_SINCE,
        )
        .of(C::Logs, S::Logs),
        // The exact form, for automation: any line count, number of seconds or time.
        Spec::with_args::<SetLogRange>(
            "Set Exact Log Range…",
            "How far back the log tab reads: the newest lines, the last few seconds, or since a time. Earlier lines stay until the new range delivers lines.",
            LOG_RANGE,
        )
        .of(C::Logs, S::Logs)
        .hidden(),
        Spec::with_args::<OpenPodLogs>(
            "Open Pod Logs…",
            "Open one container's logs of a pod the workload log tab reads, in a tab of its own.",
            POD_LOGS,
        )
        .of(C::Logs, S::Workspace),
        Spec::with_args::<RetryPodStream>(
            "Retry Pod Stream…",
            "Read one failed stream of the workload log tab again, and no other.",
            POD_STREAM,
        )
        .of(C::Logs, S::Workspace),
        Spec::unit::<FocusSearch>("Search Logs", "Move focus to the log search field.")
            .of(C::Logs, S::Logs)
            .keys(&["secondary-f"], Some(LOG_VIEW)),
        Spec::unit::<NextMatch>("Next Match", "Go to the next line matching the search.")
            .of(C::Logs, S::Logs)
            .keys(&["secondary-g"], Some(LOG_VIEW)),
        Spec::unit::<PrevMatch>(
            "Previous Match",
            "Go to the previous line matching the search.",
        )
        .of(C::Logs, S::Logs)
        .keys(&["secondary-shift-g"], Some(LOG_VIEW)),
        Spec::unit::<SelectPrevLine>(
            "Select Previous Line",
            "Select the line above, or the newest line.",
        )
        .of(C::Logs, S::Logs)
        .keys(&["up"], Some(LOG_PLAIN)),
        Spec::unit::<SelectNextLine>(
            "Select Next Line",
            "Select the line below, or the newest line.",
        )
        .of(C::Logs, S::Logs)
        .keys(&["down"], Some(LOG_PLAIN)),
        Spec::unit::<ExtendSelectionUp>(
            "Extend Selection Up",
            "Extend the line selection one line up.",
        )
        .of(C::Logs, S::Logs)
        .keys(&["shift-up"], Some(LOG_PLAIN)),
        Spec::unit::<ExtendSelectionDown>(
            "Extend Selection Down",
            "Extend the line selection one line down.",
        )
        .of(C::Logs, S::Logs)
        .keys(&["shift-down"], Some(LOG_PLAIN)),
        Spec::unit::<SelectAllLines>("Select All Lines", "Select every line shown.")
            .of(C::Logs, S::Logs)
            .keys(&["secondary-a"], Some(LOG_PLAIN)),
        Spec::unit::<ClearSelection>(
            "Clear Line Selection",
            "Clear the line selection and resume following.",
        )
        .of(C::Logs, S::Logs)
        .keys(&["escape"], Some(LOG_PLAIN)),
        Spec::unit::<LeaveSearch>(
            "Leave Log Search",
            "Clear the log search, or the text to exclude; when it is empty, move focus back to \
             the lines.",
        )
        .of(C::Logs, S::Logs)
        .keys(&["escape"], Some(LOG_SEARCH))
        .hidden(),
        Spec::unit::<CopyLines>(
            "Copy Selected Lines",
            "Copy the selected lines as shown, without redaction.",
        )
        .of(C::Logs, S::Logs)
        .keys(&["secondary-c"], Some(LOG_PLAIN)),
        Spec::unit::<SaveLogs>(
            "Save Logs",
            "Save every line shown to a file, as shown and without redaction.",
        )
        .of(C::Logs, S::Logs)
        .keys(&["secondary-s"], Some(LOG_VIEW)),
        Spec::unit::<SaveMatchingLines>(
            "Save Matching Lines",
            "Save the lines matching the search to a file, as shown and without redaction.",
        )
        .of(C::Logs, S::Logs)
        .keys(&["secondary-shift-s"], Some(LOG_VIEW)),
        Spec::unit::<SaveSelectedLines>(
            "Save Selected Lines",
            "Save the selected lines to a file, as shown and without redaction.",
        )
        .of(C::Logs, S::Logs)
        .keys(&["secondary-alt-s"], Some(LOG_VIEW)),
        Spec::with_args::<SaveLines>(
            "Save Log Lines…",
            "Save all lines, the search matches or the selection to a file, as shown and without redaction.",
            SAVE,
        )
        .of(C::Logs, S::Logs),
        Spec::with_args::<SelectLine>(
            "Select Log Line…",
            "Select a log line by id, or extend the selection to it.",
            LINE,
        )
        .of(C::Logs, S::Logs)
        .hidden(),
        Spec::with_args::<DragSelection>(
            "Drag Log Selection…",
            "Extend a selection being dragged to a line.",
            DRAG_LINE,
        )
        .of(C::Logs, S::Logs)
        .hidden(),
        // A shell tab.
        Spec::unit::<CopyText>(
            "Copy Terminal Selection",
            "Copy the text selected in the shell tab.",
        )
        .of(C::Terminal, S::Terminal)
        .keys(TERMINAL_COPY, Some(TERMINAL)),
        Spec::unit::<PasteText>(
            "Paste in Terminal",
            "Paste the clipboard's text into the shell, bracketed when the program asked for it.",
        )
        .of(C::Terminal, S::Terminal)
        .keys(TERMINAL_PASTE, Some(TERMINAL)),
        Spec::unit::<ScrollPageUp>(
            "Scroll Terminal Up a Page",
            "Scroll the shell tab up one screen into its history.",
        )
        .of(C::Terminal, S::Terminal)
        .keys(&["shift-pageup"], Some(TERMINAL)),
        Spec::unit::<ScrollPageDown>(
            "Scroll Terminal Down a Page",
            "Scroll the shell tab down one screen.",
        )
        .of(C::Terminal, S::Terminal)
        .keys(&["shift-pagedown"], Some(TERMINAL)),
        Spec::unit::<ScrollToTop>(
            "Scroll Terminal to Top",
            "Scroll the shell tab to the oldest line it keeps.",
        )
        .of(C::Terminal, S::Terminal)
        .keys(&["shift-home"], Some(TERMINAL)),
        Spec::unit::<ScrollToBottom>(
            "Scroll Terminal to Bottom",
            "Scroll the shell tab back to the bottom, where new output appears.",
        )
        .of(C::Terminal, S::Terminal)
        .keys(&["shift-end"], Some(TERMINAL)),
        Spec::with_args::<SelectText>(
            "Select Terminal Text…",
            "Select the shell tab's text from one screen cell to another.",
            CELLS,
        )
        .of(C::Terminal, S::Terminal)
        .hidden(),
    ];
    specs.into_iter().map(|s| s.0).collect()
});

/// Restart Shell: Cmd-R on macOS; Ctrl-Shift-R elsewhere, since a shell tab hands Ctrl-R to
/// the shell (reverse search).
pub(in crate::ui) const RESTART_SHELL: &[&str] = restart_shell_keys(cfg!(target_os = "macos"));

/// [`RESTART_SHELL`] on macOS (`mac`) or elsewhere.
const fn restart_shell_keys(mac: bool) -> &'static [&'static str] {
    if mac {
        &["secondary-r"]
    } else {
        &["secondary-shift-r"]
    }
}

/// Hide Flint: Cmd-H on macOS. Linux desktops have no such command, and Ctrl-H is a shell's.
const HIDE: &[&str] = if cfg!(target_os = "macos") {
    &["secondary-h"]
} else {
    &[]
};
/// Hide Others: Option-Cmd-H on macOS; nothing elsewhere.
const HIDE_OTHERS: &[&str] = if cfg!(target_os = "macos") {
    &["secondary-alt-h"]
} else {
    &[]
};
/// Minimize: Cmd-M on macOS. Nothing elsewhere: Ctrl-M is Enter in a shell.
const MINIMIZE: &[&str] = if cfg!(target_os = "macos") {
    &["secondary-m"]
} else {
    &[]
};
/// Redo in a text field: Shift-Cmd-Z on macOS, Ctrl-Y elsewhere.
const REDO: &[&str] = if cfg!(target_os = "macos") {
    &["secondary-shift-z"]
} else {
    &["secondary-y"]
};

/// Copy in a shell tab: Cmd-C on macOS; Ctrl-Shift-C elsewhere, where Ctrl-C interrupts the
/// program.
pub(in crate::ui) const TERMINAL_COPY: &[&str] = if cfg!(target_os = "macos") {
    &["secondary-c"]
} else {
    &["secondary-shift-c"]
};
/// Paste in a shell tab: Cmd-V on macOS; Ctrl-Shift-V elsewhere, where Ctrl-V quotes the next
/// key in the shell.
pub(in crate::ui) const TERMINAL_PASTE: &[&str] = if cfg!(target_os = "macos") {
    &["secondary-v"]
} else {
    &["secondary-shift-v"]
};

/// Close Window's Cmd-W, under Close Dock Tab's: see [`init`].
const CLOSE_WINDOW_FALLBACK: &str = "secondary-w";

/// Close Dock Tab in a shell tab: Ctrl+Shift+W on Linux, as its terminals close a tab (over
/// Close Window's binding there); nothing extra on macOS, where Cmd-W already does.
const fn terminal_close_tab_keys(mac: bool) -> &'static [&'static str] {
    if mac { &[] } else { &["secondary-shift-w"] }
}
pub(in crate::ui) const TERMINAL_CLOSE_TAB: &[&str] =
    terminal_close_tab_keys(cfg!(target_os = "macos"));

/// The keys of Toggle Cluster Sidebar, Toggle Navigation Pane and Maximize Dock: refused in a
/// text field, and passed to the shell in a shell tab on Linux (see [`TERMINAL_PASSTHROUGH`]).
const PANE_TOGGLE_KEYS: &[&str] = &["secondary-b", "secondary-alt-b", "secondary-alt-j"];

/// Keys a shell tab sends to its program even where the app or gpui-component bind them: Tab
/// (focus traversal), Esc, Return and the arrows (lists, dialogs), and Ctrl with a letter or
/// symbol (the app's shortcuts on Linux, where they use Ctrl, and gpui-component's Ctrl-C
/// there). They are bound to nothing in the terminal's key context, which outranks every
/// context above it, so they reach its key handler (`terminal_keys`). Cmd shortcuts on macOS
/// and Ctrl-Shift ones elsewhere stay the app's.
pub const TERMINAL_PASSTHROUGH: &[&str] = &[
    "tab",
    "shift-tab",
    "escape",
    "enter",
    "shift-enter",
    "backspace",
    "delete",
    "space",
    "up",
    "down",
    "left",
    "right",
    "home",
    "end",
    "pageup",
    "pagedown",
    "ctrl-a",
    "ctrl-b",
    "ctrl-c",
    "ctrl-d",
    "ctrl-e",
    "ctrl-f",
    "ctrl-g",
    "ctrl-h",
    "ctrl-i",
    "ctrl-j",
    "ctrl-k",
    "ctrl-l",
    "ctrl-m",
    "ctrl-n",
    "ctrl-o",
    "ctrl-p",
    "ctrl-q",
    "ctrl-r",
    "ctrl-s",
    "ctrl-t",
    "ctrl-u",
    "ctrl-v",
    "ctrl-w",
    "ctrl-x",
    "ctrl-y",
    "ctrl-z",
    "ctrl-space",
    "ctrl-[",
    "ctrl-]",
    "ctrl-\\",
    "ctrl-/",
    "ctrl-up",
    "ctrl-down",
    "ctrl-left",
    "ctrl-right",
    "alt-up",
    "alt-down",
    "alt-left",
    "alt-right",
    // Maximize Dock and Toggle Navigation Pane on Linux (Ctrl-Alt with a letter).
    "ctrl-alt-b",
    "ctrl-alt-j",
];

#[cfg(test)]
pub mod tests {
    use std::collections::HashSet;

    use gpui_kit::Action;
    use serde_json::{Value, json};

    use super::ArgKind;
    use super::{
        ActionError, Bind, Category, Handler, OpenView, Scope, SelectRow, Visibility, actions,
        find, key_hint, key_hint_for,
    };

    #[test]
    fn a_refusal_reads_as_a_sentence_without_the_action_name() {
        let gone = ActionError::rejected::<SelectRow>("no row web in the list as shown");
        assert_eq!(gone.for_person(), "No row web in the list as shown.");
        let unavailable = ActionError::unavailable::<SelectRow>();
        let text = unavailable.for_person();
        assert!(!text.contains("resource_list"), "{text}");
        assert!(text.ends_with('.'), "{text}");
    }

    /// Collects the names of the actions a view binds.
    pub struct Names(Vec<&'static str>);

    impl<V: 'static> Bind<V> for Names {
        fn bind<A: Action>(mut self, _: Handler<V, A>) -> Self {
            self.0.push(A::name_for_type());
            self
        }
    }

    /// Window-level actions the root handles, not the view that owns their scope: they are
    /// `Scope::Workspace` so the native menu disables them without a window.
    const HANDLED_BY_ROOT: [&str; 2] = ["flint::MinimizeWindow", "flint::ZoomWindow"];

    /// Asserts that `bind_actions` binds exactly the registry's actions of `scope`, apart from
    /// those the root handles.
    pub fn assert_binds_scope(scope: Scope, bind_actions: fn(Names) -> Names) {
        let mut bound = bind_actions(Names(Vec::new())).0;
        let mut wanted: Vec<&str> = actions()
            .iter()
            .filter(|s| s.scope == scope && !HANDLED_BY_ROOT.contains(&s.name))
            .map(|s| s.name)
            .collect();
        bound.sort_unstable();
        wanted.sort_unstable();
        assert_eq!(
            bound, wanted,
            "the {scope:?} actions bound differ from the registry's"
        );
    }

    #[test]
    fn names_are_unique_and_labels_consistent() {
        let small = ["to", "by", "in", "from", "of", "on", "the", "a", "with"];
        let mut seen = HashSet::new();
        for spec in actions() {
            assert!(seen.insert(spec.name), "duplicate action {}", spec.name);
            assert!(spec.name.contains("::"), "{} has no namespace", spec.name);
            assert!(!spec.description.is_empty(), "{}", spec.name);
            // Title Case, with "…" exactly on the actions that take arguments.
            assert_eq!(
                spec.label.ends_with('…'),
                spec.takes_args(),
                "{}",
                spec.label
            );
            for word in spec.label.split(' ') {
                let first = word.chars().next().unwrap();
                assert!(
                    first.is_uppercase() || small.contains(&word),
                    "{} is not Title Case",
                    spec.label
                );
            }
        }
        assert_eq!(find("workspace::OpenView").unwrap().label, "Open Kind…");
        assert_eq!(
            find("workspace::OpenView").unwrap().category,
            Category::View
        );
        assert!(find("workspace::Nope").is_none());
    }

    #[test]
    fn arguments_say_what_they_take() {
        let pane = find("workspace::SetPaneWidth").unwrap();
        assert_eq!(
            pane.args[0].kind,
            ArgKind::Choice(&["clusters", "navigation", "detail"])
        );
        assert_eq!(pane.args[1].kind, ArgKind::Number);
        assert_eq!(
            find("workspace::OpenView").unwrap().args[0].kind,
            ArgKind::Kind
        );
        // Bool is for future toggles that take a value.
        assert_ne!(ArgKind::Bool, ArgKind::Text);
    }

    // The shell tab's Copy and Paste tooltips show their bindings' hints (`terminal_view`):
    // Cmd-C and Cmd-V on macOS, Ctrl-Shift-C and Ctrl-Shift-V elsewhere.
    #[test]
    fn terminal_copy_and_paste_hints_follow_their_bindings() {
        let (copy, paste) = if cfg!(target_os = "macos") {
            ("⌘C", "⌘V")
        } else {
            ("Ctrl+Shift+C", "Ctrl+Shift+V")
        };
        assert_eq!(key_hint(super::TERMINAL_COPY[0]), copy);
        assert_eq!(key_hint(super::TERMINAL_PASTE[0]), paste);
    }

    #[test]
    fn key_hints_use_the_platform_modifier() {
        let hint = key_hint("secondary-shift-g");
        if cfg!(target_os = "macos") {
            assert_eq!(hint, "⇧⌘G");
        } else {
            assert_eq!(hint, "Ctrl+Shift+G");
        }
    }

    // Key hints follow each OS's own menus: Apple's modifier order and key glyphs on macOS,
    // spelled-out names joined by "+" on Linux.
    #[test]
    fn key_hints_read_like_the_os_menus() {
        use gpui_kit::OperatingSystem::{Linux, Mac};
        let cases = [
            ("secondary-shift-e", "⇧⌘E", "Ctrl+Shift+E"),
            ("ctrl-alt-shift-cmd-k", "⌃⌥⇧⌘K", "Ctrl+Alt+Shift+Super+K"),
            ("shift-pageup", "⇧⇞", "Shift+PageUp"),
            ("shift-pagedown", "⇧⇟", "Shift+PageDown"),
            ("shift-home", "⇧↖", "Shift+Home"),
            ("shift-end", "⇧↘", "Shift+End"),
            ("space", "␣", "Space"),
            ("enter", "⏎", "Enter"),
            ("escape", "⎋", "Esc"),
            ("secondary-down", "⌘↓", "Ctrl+Down"),
            ("ctrl-shift-tab", "⌃⇧⇥", "Ctrl+Shift+Tab"),
            ("t", "T", "T"),
            ("f5", "F5", "F5"),
        ];
        for (keys, mac, linux) in cases {
            assert_eq!(key_hint_for(keys, Mac), mac, "{keys} on macOS");
            assert_eq!(key_hint_for(keys, Linux), linux, "{keys} on Linux");
        }
    }

    #[test]
    fn the_palette_hides_automation_only_actions() {
        let hidden: Vec<&str> = actions()
            .iter()
            .filter(|s| s.visibility == Visibility::Hidden)
            .map(|s| s.name)
            .collect();
        for name in [
            "workspace::SetAlertFilter",
            "workspace::ClearAlertFilters",
            "workspace::ShowAlertHistory",
            "workspace::CloseAlertHistory",
            "workspace::ToggleSuppressed",
            "workspace::EndSuppression",
            "workspace::SetPaneWidth",
            "workspace::SetClusterPinned",
            "resource_list::SelectRow",
            "workspace::ToggleNavSection",
            "workspace::SetNamespaces",
            "detail::ToggleSecretValue",
            "resource_list::CloseDetail",
            "settings::EditThreshold",
        ] {
            assert!(hidden.contains(&name), "{name} is in the palette");
        }
        assert!(!hidden.contains(&"detail::Close"));
        // Reachable only from the palette (#29): no key, no menu item, no control.
        for name in [
            "resource_list::SortBy",
            "resource_list::SortByAscending",
            "resource_list::SortByDescending",
            "workspace::SelectCluster",
            "workspace::OpenView",
            "logs::OpenSelectorLogs",
        ] {
            assert!(!hidden.contains(&name), "{name} is hidden from the palette");
        }
        // The palette's own keys are not entries in it.
        for spec in actions().iter().filter(|s| s.scope == Scope::Palette) {
            assert_eq!(spec.visibility, Visibility::Hidden, "{}", spec.name);
        }
    }

    // The standard macOS menu items are actions in category Flint (#29), the Edit menu's for
    // text fields only, so they never take a key from a shell tab.
    #[test]
    fn standard_menu_items_are_registered() {
        for (name, label) in [
            ("flint::About", "About Flint"),
            ("flint::Hide", "Hide Flint"),
            ("flint::HideOthers", "Hide Others"),
            ("flint::ShowAll", "Show All"),
            ("flint::MinimizeWindow", "Minimize"),
            ("flint::ZoomWindow", "Zoom"),
            ("flint::OpenHelp", "Flint Help"),
            ("input::Undo", "Undo"),
            ("input::Redo", "Redo"),
            ("input::Cut", "Cut"),
            ("input::Copy", "Copy"),
            ("input::Paste", "Paste"),
            ("input::SelectAll", "Select All"),
        ] {
            let spec = find(name).unwrap_or_else(|| panic!("{name} is not registered"));
            assert_eq!(spec.label, label);
            assert_eq!(spec.category, Category::Flint, "{name}");
            assert_eq!(spec.visibility, Visibility::Palette, "{name}");
        }
        let mac = cfg!(target_os = "macos");
        let hide: &[&str] = if mac { &["secondary-h"] } else { &[] };
        let hide_others: &[&str] = if mac { &["secondary-alt-h"] } else { &[] };
        assert_eq!(find("flint::Hide").unwrap().keys, hide);
        assert_eq!(find("flint::HideOthers").unwrap().keys, hide_others);
        // Ctrl-M is Enter in a shell, so only macOS has a key for Minimize.
        let minimize: &[&str] = if mac { &["secondary-m"] } else { &[] };
        assert_eq!(find("flint::MinimizeWindow").unwrap().keys, minimize);
        assert!(find("flint::ZoomWindow").unwrap().keys.is_empty());
        assert!(find("flint::OpenHelp").unwrap().keys.is_empty());
        // These two need a window, so that the native menu disables them without one.
        for name in ["flint::MinimizeWindow", "flint::ZoomWindow"] {
            assert_eq!(find(name).unwrap().scope, Scope::Workspace, "{name}");
        }
        assert_eq!(find("flint::OpenHelp").unwrap().scope, Scope::App);
        let redo = if mac {
            "secondary-shift-z"
        } else {
            "secondary-y"
        };
        for (name, key) in [
            ("input::Undo", "secondary-z"),
            ("input::Redo", redo),
            ("input::Cut", "secondary-x"),
            ("input::Copy", "secondary-c"),
            ("input::Paste", "secondary-v"),
            ("input::SelectAll", "secondary-a"),
        ] {
            let spec = find(name).unwrap();
            assert_eq!(spec.keys, [key]);
            assert_eq!(spec.scope, Scope::TextField);
            assert_eq!(spec.key_context, Some(super::TEXT_FIELD));
            assert_ne!(spec.key_context, Some(super::TERMINAL));
        }
    }

    #[test]
    fn alert_filter_accepts_each_registered_field_with_or_without_a_value() {
        let filter = find("workspace::SetAlertFilter").unwrap();
        let ArgKind::Choice(fields) = filter.args[0].kind else {
            panic!("expected alert filter fields");
        };
        for field in fields {
            filter
                .build(json!({"field": field, "value": "demo"}))
                .unwrap();
            filter.build(json!({"field": field})).unwrap();
        }
        assert!(filter.build(json!({"field": "unknown"})).is_err());
    }

    #[test]
    fn builds_actions_from_json_arguments() {
        let open = find("workspace::OpenView").unwrap();
        let action = open.build(json!({"kind": "pods"})).unwrap();
        assert!(open.matches(&*action));
        assert_eq!(
            action.as_any().downcast_ref::<OpenView>(),
            Some(&OpenView {
                kind: "pods".into(),
                ..Default::default()
            })
        );
        let select = find("resource_list::SelectRow").unwrap();
        let row = select.build(json!({"name": "web"})).unwrap();
        assert_eq!(
            row.as_any().downcast_ref::<SelectRow>(),
            Some(&SelectRow {
                namespace: None,
                name: "web".into()
            })
        );
        let confirm = find("ui::Confirm").unwrap();
        assert!(confirm.matches(&*confirm.build(Value::Null).unwrap()));
    }

    #[test]
    fn rejects_bad_arguments() {
        let open = find("workspace::OpenView").unwrap();
        assert!(matches!(
            open.build(json!({})),
            Err(ActionError::InvalidArgs { .. })
        ));
        assert!(matches!(
            open.build(json!({"kind": "pods", "extra": 1})),
            Err(ActionError::InvalidArgs { .. })
        ));
        let quit = find("flint::Quit").unwrap();
        assert!(quit.build(Value::Null).is_ok());
        assert!(quit.build(json!({})).is_ok());
        assert!(quit.build(json!({"now": true})).is_err());
    }

    #[test]
    fn keys_belong_to_actions_without_arguments() {
        for spec in actions() {
            if spec.takes_args() {
                assert!(
                    spec.keys.is_empty(),
                    "{} has keys but needs args",
                    spec.name
                );
            } else {
                assert!(spec.build(Value::Null).is_ok(), "{}", spec.name);
            }
            // Cmd exists only on macOS; on Linux it is the Super key, which the desktop owns.
            for key in spec.keys {
                assert!(
                    !key.to_lowercase().split('-').any(|m| m == "cmd"),
                    "{} binds {key}: use secondary- (Cmd on macOS, Ctrl on Linux)",
                    spec.name
                );
            }
            for key in spec.keys {
                assert!(
                    plain_key_allowed(key, spec.key_context),
                    "{} binds the plain key {key} outside the text-field guard",
                    spec.name
                );
            }
        }
    }

    /// Plain keys never fire while typing in a field, except Esc meant for the log search field
    /// or a Settings threshold field itself (which the field passes on), and the keys the palette's field and the list's
    /// filter hand on (no field there takes Enter, Esc or Down for itself). Keys with a modifier
    /// are not plain.
    fn plain_key_allowed(key: &str, context: Option<&str>) -> bool {
        key.contains('-')
            || context.is_some_and(|c| c.contains("!Input"))
            || (key == "escape"
                && matches!(context, Some(super::LOG_SEARCH | super::HELM_FIND_INPUT)))
            || (key == "escape"
                && context == Some(super::super::settings_view::SETTINGS_INPUT_KEYS))
            || context == Some(super::PALETTE_INPUT)
            || (matches!(key, "escape" | "enter" | "down") && context == Some(super::LIST_FILTER))
            || (matches!(key, "tab" | "up" | "down")
                && context == Some(super::NAMESPACE_PICKER_KEYS))
    }

    #[test]
    fn only_esc_may_reach_the_log_search_field() {
        let search = Some(super::LOG_SEARCH);
        assert!(plain_key_allowed("escape", search));
        assert!(!plain_key_allowed("t", search));
        assert!(!plain_key_allowed("enter", search));
        assert!(plain_key_allowed("secondary-f", search));
        assert!(plain_key_allowed("t", Some("LogView && !Input")));
        assert!(!plain_key_allowed("escape", Some("Workspace")));
        // The palette's search field gives its arrows, Enter and Esc to the palette.
        assert!(plain_key_allowed("enter", Some(super::PALETTE_INPUT)));
        assert!(!plain_key_allowed("enter", Some(super::PALETTE)));
        // The list's filter handles Esc, Enter and Down, and keeps the rest.
        assert!(plain_key_allowed("down", Some(super::LIST_FILTER)));
        assert!(!plain_key_allowed("t", Some(super::LIST_FILTER)));
    }

    // covers UP-41: on Linux, `secondary-` app shortcuts become Ctrl ones. Every one that is
    // Ctrl with a plain letter (what a shell uses: Ctrl-W, Ctrl-R, Ctrl-L, ...) must be in the
    // terminal's passthrough, so it reaches the shell inside a shell tab. Checked for Linux on
    // every host, since the keys are written once for both.
    #[test]
    fn linux_ctrl_letter_shortcuts_reach_the_shell() {
        use gpui_kit::{Keystroke, OperatingSystem};
        let linux = |k: &str| Keystroke::parse_with_os(k, OperatingSystem::Linux).unwrap();
        let passthrough: Vec<Keystroke> = super::TERMINAL_PASSTHROUGH
            .iter()
            .map(|k| linux(k))
            .collect();
        for spec in actions() {
            if spec.key_context == Some(super::TERMINAL) {
                continue;
            }
            for key in spec.keys {
                let k = linux(key);
                let m = k.modifiers;
                let ctrl_letter = m.control
                    && !m.shift
                    && !m.alt
                    && !m.platform
                    && k.key.len() == 1
                    && k.key.chars().all(|c| c.is_ascii_alphabetic());
                if ctrl_letter {
                    assert!(
                        passthrough.contains(&k),
                        "{} binds {key} (Ctrl-{} on Linux), which a shell tab must pass through",
                        spec.name,
                        k.key
                    );
                }
            }
        }
    }

    // covers UP-41: the keys a shell needs are not the app's inside a shell tab, and the tab's
    // own shortcuts are not among them.
    #[test]
    fn shell_keys_and_terminal_shortcuts_do_not_overlap() {
        for spec in actions() {
            if spec.key_context != Some(super::TERMINAL) {
                continue;
            }
            for key in spec.keys {
                assert!(
                    !super::TERMINAL_PASSTHROUGH.contains(key),
                    "{} binds {key}, which the shell gets",
                    spec.name
                );
            }
        }
        for key in [
            "tab", "escape", "enter", "up", "ctrl-c", "ctrl-d", "ctrl-w", "ctrl-l",
        ] {
            assert!(super::TERMINAL_PASSTHROUGH.contains(&key), "{key}");
        }
        // Restart Shell's key reaches the dock from a shell tab on both systems: on Linux,
        // where Cmd is Ctrl, Ctrl-R would go to the shell.
        for (mac, os) in [
            (true, gpui_kit::OperatingSystem::Mac),
            (false, gpui_kit::OperatingSystem::Linux),
        ] {
            for key in super::restart_shell_keys(mac) {
                let keystroke = gpui_kit::Keystroke::parse_with_os(key, os).unwrap();
                let passed = super::TERMINAL_PASSTHROUGH
                    .iter()
                    .any(|p| gpui_kit::Keystroke::parse_with_os(p, os).unwrap() == keystroke);
                assert!(!passed, "{key} on {os:?} goes to the shell");
            }
        }
        // Copy and paste use Cmd on macOS; elsewhere Ctrl-C and Ctrl-V are the shell's.
        let mac = cfg!(target_os = "macos");
        assert_eq!(
            super::TERMINAL_COPY,
            if mac {
                &["secondary-c"]
            } else {
                &["secondary-shift-c"]
            }
        );
        assert_eq!(
            super::TERMINAL_PASTE,
            if mac {
                &["secondary-v"]
            } else {
                &["secondary-shift-v"]
            }
        );
    }

    // covers UP-42 (#177): Cmd-W closes the dock's tab before the window. Close Window's
    // fallback Cmd-W is loaded before Close Dock Tab's, so it is lower in precedence, and it is
    // not one of Close Window's own keys, which the menus and the palette show.
    #[test]
    fn cmd_w_reaches_the_dock_tab_before_the_window() {
        let position = |name: &str| actions().iter().position(|s| s.name == name).unwrap();
        assert!(position("flint::CloseWindow") < position("dock::CloseActiveTab"));
        let close_window = find("flint::CloseWindow").unwrap();
        assert_eq!(close_window.keys, ["secondary-shift-w"]);
        assert!(!close_window.keys.contains(&super::CLOSE_WINDOW_FALLBACK));
        assert_eq!(find("dock::CloseActiveTab").unwrap().keys, ["secondary-w"]);
    }

    // covers UP-42 (#177): on Linux, Ctrl+Shift+W in a shell tab closes the tab, as Linux
    // terminals do, instead of the window (Close Window's key elsewhere); the shell never gets
    // it. On macOS nothing extra is bound: Cmd-W already closes the tab. Checked for both systems
    // on every host, like the other per-OS keys.
    #[test]
    fn linux_ctrl_shift_w_in_a_shell_closes_the_tab() {
        use gpui_kit::{Keystroke, OperatingSystem};
        assert!(super::terminal_close_tab_keys(true).is_empty());
        let linux = super::terminal_close_tab_keys(false);
        assert_eq!(linux, ["secondary-shift-w"]);
        assert_eq!(linux, find("flint::CloseWindow").unwrap().keys);
        let parse = |k: &str| Keystroke::parse_with_os(k, OperatingSystem::Linux).unwrap();
        let ctrl_shift_w = parse(linux[0]);
        assert!(ctrl_shift_w.modifiers.control && ctrl_shift_w.modifiers.shift);
        assert!(
            !super::TERMINAL_PASSTHROUGH
                .iter()
                .any(|p| parse(p) == ctrl_shift_w),
            "the shell would get it"
        );
        assert_eq!(
            super::TERMINAL_CLOSE_TAB,
            super::terminal_close_tab_keys(cfg!(target_os = "macos"))
        );
    }

    #[test]
    fn errors_read_well() {
        assert_eq!(
            ActionError::Unknown("x::Y".into()).to_string(),
            "unknown action \"x::Y\""
        );
        assert_eq!(
            ActionError::NotAvailable("detail::Close".into()).to_string(),
            "detail::Close is not available in the current view"
        );
        assert_eq!(
            ActionError::rejected::<OpenView>("no such kind").to_string(),
            "workspace::OpenView: no such kind"
        );
    }
    mod contained {
        use std::cell::Cell;
        use std::rc::Rc;

        use gpui_kit::test::{TestSupportExt as _, TestWindowExt as _};
        use gpui_kit::{
            AppContext as _, Context, FocusHandle, InteractiveElement as _, IntoElement,
            ParentElement as _, Render, StatefulInteractiveElement as _, Styled as _,
            TestAppContext, Window, actions, div, px,
        };

        use crate::ui::registry::on_click_contained;

        actions!(probe, [Press]);

        /// A parent that counts clicks, around a control whose action hands the event on, as
        /// GPUI's dispatch of an action can leave it.
        struct Probe {
            focus: FocusHandle,
            parent_clicks: Rc<Cell<usize>>,
        }

        impl Render for Probe {
            fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
                let clicks = self.parent_clicks.clone();
                div()
                    .id("parent")
                    .size_full()
                    .track_focus(&self.focus)
                    .on_action(cx.listener(|_, _: &Press, _, cx| cx.propagate()))
                    .on_click(move |_, _, _| clicks.set(clicks.get() + 1))
                    .child(
                        div()
                            .id("child")
                            .size(px(40.))
                            .on_click(on_click_contained(Press))
                            .test_support(),
                    )
            }
        }

        #[gpui_kit::test]
        async fn a_contained_click_does_not_reach_the_parent_after_its_action_ran(
            cx: &mut TestAppContext,
        ) {
            let clicks = Rc::new(Cell::new(0));
            let seen = clicks.clone();
            let window = cx.add_window(move |window, cx| {
                let focus = cx.focus_handle();
                window.focus(&focus, cx);
                Probe {
                    focus,
                    parent_clicks: seen,
                }
            });
            cx.update_window(window.into(), |_, window, cx| {
                window.render_frame(cx);
                window.click("child", cx);
            })
            .unwrap();
            assert_eq!(clicks.get(), 0, "the click went on to the parent");
        }
    }
}

#[cfg(test)]
mod pane_key_tests {
    use super::{PANE_TOGGLE_KEYS, TERMINAL_PASSTHROUGH, find};

    // covers UP-158: the pane toggles' Ctrl-Alt keys on Linux reach the shell in a shell tab,
    // and the three actions bind exactly the keys the text-field guard covers.
    #[test]
    fn pane_toggle_keys_stay_out_of_shells_and_fields() {
        for name in [
            "workspace::ToggleClusterSidebar",
            "workspace::ToggleNavigation",
            "workspace::MaximizeDock",
        ] {
            for key in find(name).unwrap().keys {
                assert!(PANE_TOGGLE_KEYS.contains(key), "{name} {key}");
            }
        }
        for key in ["ctrl-alt-b", "ctrl-alt-j"] {
            assert!(TERMINAL_PASSTHROUGH.contains(&key), "{key}");
        }
    }
}
