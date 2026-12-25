//! Cluster sets in the workspace: choosing clusters in the sidebar, saving and opening named sets,
//! and the combined list of the running set.
//!
//! A row's actions go through the detail pane, which holds the row's own cluster, so they take
//! the same path and write gate as a single-cluster row. Before a row opens, and whenever a
//! member changes, [`member_refusal`] closes a row whose cluster cannot be acted on.

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::Arc;
use std::time::Duration;

use flint_core::cluster_sets::{
    ClusterSet, MAX_CLUSTER_SET_MEMBERS, MAX_OPEN_TOGETHER_MEMBERS, MIN_CLUSTER_SET_MEMBERS,
    create_cluster_set, delete_cluster_set, load_cluster_sets, rename_cluster_set,
    too_many_members,
};
use flint_core::combined::CombinedMember;
use flint_core::display::{
    CUSTOM_NAME_PUNCTUATION, MAX_CUSTOM_NAME_CHARS, clean_custom_name, cluster_name_key,
};
#[cfg(any(test, feature = "automation"))]
use flint_core::handle::MemberStatus;
use flint_core::handle::{AdmittedMember, LeftOutMember, MemberReport, OpenedSet};
use flint_core::settings::{ClusterPin, Settings, SettingsError};
use flint_core::sign_in_click::SignInClick;
use flint_core::{ClusterId, ClusterSummary, KindId, KindSnapshot, NavEntry, SyncState};
use gpui_kit::base::TestSupportExt as _;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::checkbox::Checkbox;
use gpui_kit::component::input::{Input, InputEvent, InputState};
use gpui_kit::component::menu::{ContextMenuExt as _, PopupMenuItem};
use gpui_kit::component::{
    Disableable as _, Icon, IconName, Selectable as _, Sizable as _, Theme, h_flex, v_flex,
};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;

use super::super::confirm::{self, DialogText};
use super::super::dashboard::set::{OpenSetMember, OpenSetProblem, SetDashboardView};
use super::super::detail::{DetailEvent, DetailTab, DetailView, ObjectRef};
use super::super::external_secrets_set::ExternalSecretsSetView;
use super::super::focus::{link_focus_then, release_unfocused_input};
use super::super::list::combined::{CombinedListEvent, CombinedResourceList};
use super::super::list_model::combined::CombinedSource;
use super::super::port_forward_view;
use super::super::registry::{
    self, ActionError, ActivateSelectedCluster, Bind, CloseClusterSet, CloseDetail,
    DeleteClusterSet, EditClusterSet, FocusFilter, ForwardCurrent, Guards, OpenClusterSet,
    OpenClusterSetDashboard, OpenPickedClusters, OpenSelectedRow, RenameClusterSet,
    RetryConnection, RetrySetMember, SaveClusterSet, SelectCluster, SelectFirst, SelectLast,
    SelectNext, SelectPrev, ShowClusterSetList, ShowRowMenu, ToggleClusterPicking,
    TogglePickedCluster, ToggleSelectedClusterInChoice, WatchClusterSet,
};
use super::super::set_members::{
    self, MemberAction, MemberCause, MemberHelp, MemberLine, MemberSignIn, SignInTarget,
    failed_cause, paused_text, refusal_cause,
};
use super::super::set_watch;
use super::super::validated_field::ValidatedField;
#[cfg(any(test, feature = "automation"))]
use super::super::view_state::{
    ClusterSetsState, Focus, OpenSetState, SetGroupState, SetMemberState,
};
#[cfg(any(test, feature = "automation"))]
use super::WRITES_PAUSED;
use super::forwards::{ANOTHER_QUESTION_OPEN, Confirmed, LEAVE_SET_QUESTION};
use super::keys::Pane;
use super::on_screen::Without;
use super::{Workspace, takes_focus, writes_paused_reason};

/// How often the running set's members are asked for what the connection state leaves out.
const REPORT_EVERY: Duration = Duration::from_secs(1);

/// Where `settings.toml` lives, for saving sets.
pub(in crate::ui) struct SettingsDir(pub PathBuf);

impl Global for SettingsDir {}

/// The sidebar's choice, the saved sets and the running set's view.
pub(super) struct ClusterSets {
    picking: bool,
    /// The chosen clusters, each on the server it showed when it was chosen.
    picked: Vec<ClusterPin>,
    /// The saved set whose members are being chosen, while picking.
    editing: Option<edit::Editing>,
    pub(super) saved: Vec<ClusterSet>,
    name_input: Entity<InputState>,
    /// The set bar's own name field, for saving the set that is open.
    bar_name_input: Entity<InputState>,
    /// Set while a confirmed discard of an unsaved set runs its action.
    leave_confirmed: bool,
    error: Option<String>,
    /// The Retry clicks the core was asked for, with the definition each was bound to.
    #[cfg(test)]
    retried: Vec<(ClusterId, Option<u64>)>,
    pub(super) running: Option<RunningSet>,
    /// The newest admission still waiting for the core's answer.
    opening: Option<PendingOpen>,
    next_opening: u64,
    /// Tabs opened from a set's row, with the member they stay bound to after the set closes.
    tab_pins: HashMap<u64, AdmittedMember>,
    pub(super) restart: Task<()>,
    _enter: Vec<Subscription>,
    _admit: Task<()>,
    /// The core's answer to whom an opening would admit, before its forwards question.
    _preview: Task<()>,
    _io: Task<()>,
    /// The member block that stands in for the list has focus, as of this draw.
    members_focused: bool,
}

/// The members of an open set that left it: their rows are gone and stay gone.
#[derive(Default)]
pub(super) struct Gone {
    pub(super) changed: HashSet<ClusterId>,
    /// Of those, the ones the person disconnected.
    pub(super) disconnected: HashSet<ClusterId>,
}

impl Gone {
    fn contains(&self, cluster: &str) -> bool {
        self.changed.contains(cluster) || self.disconnected.contains(cluster)
    }
}

/// A cluster set as it was open: its saved id, if it has one, and its members. Two are the same
/// set when both are; the label is only what it was called then.
#[derive(Debug, Clone)]
pub(in crate::ui) struct OpenSet {
    set_id: Option<String>,
    /// Sorted.
    members: Vec<ClusterId>,
    label: String,
}

impl OpenSet {
    /// What it is called, if it is a saved set.
    pub(in crate::ui) fn saved_name(&self) -> Option<&str> {
        self.set_id.as_ref().map(|_| self.label.as_str())
    }
}

impl PartialEq for OpenSet {
    fn eq(&self, other: &Self) -> bool {
        self.set_id == other.set_id && self.members == other.members
    }
}

/// The running set and its open combined list.
pub(super) struct RunningSet {
    label: String,
    /// The saved set this view shows, which a rename or delete of it carries over to this view.
    set_id: Option<String>,
    /// Which opening made this view, so a late answer about another view is not applied to it.
    token: u64,
    members: Vec<AdmittedMember>,
    /// Members that left their admitted server: their rows are gone and stay gone.
    changed: HashSet<ClusterId>,
    /// Of those, the ones the person disconnected.
    disconnected: HashSet<ClusterId>,
    /// Members not subscribed to `kind`, because their discovery can't vouch for it yet.
    held: HashSet<ClusterId>,
    /// The window its feeds draw in, for a held member that joins later.
    window: AnyWindowHandle,
    /// Saved members the core did not admit when the set opened, and why.
    left_out: Vec<LeftOutMember>,
    /// The pins the set was asked to open with: what a later edit of the saved set is compared
    /// against. Empty when unknown.
    opened: Vec<ClusterPin>,
    kind: KindId,
    kind_label: String,
    pub(super) list: Entity<CombinedResourceList>,
    /// The set's dashboard, shown in place of the list while open.
    dashboard: Option<Entity<SetDashboardView>>,
    /// What its dashboard last showed: drawn at once when it opens again, before the build off
    /// the UI thread lands, so coming back to it never shows blank tiles (#1261).
    last_dashboard: Option<super::super::dashboard::set::SetDashboardModel>,
    /// The set's External Secrets screen, shown in place of the list while open.
    external_secrets: Option<Entity<ExternalSecretsSetView>>,
    snapshots: Vec<Arc<KindSnapshot>>,
    /// The namespaces of `snapshots`, read when the namespace filter asks.
    namespace_names: std::cell::RefCell<find::NamespaceNames>,
    reports: Vec<MemberReport>,
    /// What "Watch Set" last did for this view, shown in the set bar until it goes stale.
    watch_note: Option<set_watch::WatchNote>,
    /// How many times "Watch Set" was asked for in this view: only the latest ask's answer is
    /// shown.
    watch_ask: u64,
    usage: usage::SetUsage,
    building: bool,
    rebuild: bool,
    /// The last merge failed and was tried again once.
    merge_failed: bool,
    /// How many merges of the members were started, for tests of what a covered list costs.
    #[cfg(test)]
    merges: usize,
    pub(super) _feeds: Vec<Task<()>>,
    _build: Task<()>,
    _reports: Task<()>,
    _list_events: Subscription,
}

impl RunningSet {
    /// Whether a screen of the set (its dashboard or External Secrets) is shown in place of the
    /// combined list, which is kept behind it.
    fn covers_list(&self) -> bool {
        self.dashboard.is_some() || self.external_secrets.is_some()
    }

    /// The members still on the server they were admitted on.
    pub(super) fn current_members(&self) -> impl Iterator<Item = &AdmittedMember> {
        self.members
            .iter()
            .filter(|member| !self.changed.contains(member.context()))
    }
}

pub(super) fn sidebar_set_members(run: Option<&RunningSet>) -> Option<Vec<&str>> {
    run.map(|run| run.current_members().map(AdmittedMember::context).collect())
}

impl ClusterSets {
    pub(super) fn new(window: &mut Window, cx: &mut Context<Workspace>) -> Self {
        let name_input = cx.new(|cx| InputState::new(window, cx).placeholder("Set name"));
        let bar_name_input = cx.new(|cx| InputState::new(window, cx).placeholder("Set name"));
        // Return saves, as the Save Set button beside the field does.
        let _enter = [&name_input, &bar_name_input]
            .into_iter()
            .map(|input| {
                cx.subscribe_in(input, window, |ws, input, event, window, cx| {
                    if let InputEvent::PressEnter { .. } = event {
                        let name = input.read(cx).value().trim().to_owned();
                        // This listener holds the workspace, so it cannot go through the
                        // registry's guards: it asks the same questions.
                        if !name.is_empty() && ws.sets.can_save() {
                            ws.save_set(&SaveClusterSet { name }, window, cx);
                        }
                    }
                })
            })
            .collect();
        Self {
            members_focused: false,
            picking: false,
            picked: Vec::new(),
            editing: None,
            saved: Vec::new(),
            name_input,
            bar_name_input,
            _enter,
            leave_confirmed: false,
            error: None,
            #[cfg(test)]
            retried: Vec::new(),
            running: None,
            opening: None,
            next_opening: 0,
            tab_pins: HashMap::new(),
            restart: Task::ready(()),
            _admit: Task::ready(()),
            _preview: Task::ready(()),
            _io: Task::ready(()),
        }
    }

    pub(super) fn saved(&self) -> &[ClusterSet] {
        &self.saved
    }

    pub(super) fn is_open(&self) -> bool {
        self.running.is_some()
    }

    /// Whether leaving the unsaved open set was confirmed for the action under way.
    pub(super) fn leave_confirmed(&self) -> bool {
        self.leave_confirmed
    }

    pub(super) fn set_leave_confirmed(&mut self, confirmed: bool) {
        self.leave_confirmed = confirmed;
    }

    /// Whether any set is saved.
    #[cfg(test)]
    pub(super) fn has_saved(&self) -> bool {
        !self.saved.is_empty()
    }

    /// Whether a set is waiting for the core to admit it.
    pub(super) fn is_opening(&self) -> bool {
        self.opening.is_some()
    }

    /// The open set's members, in the order the core admitted them.
    pub(super) fn member_contexts(&self) -> Vec<ClusterId> {
        self.running.as_ref().map_or_else(Vec::new, |run| {
            run.members.iter().map(|m| m.context().to_owned()).collect()
        })
    }

    /// The open set's member for `cluster`, as the core admitted it.
    pub(super) fn member(&self, cluster: &str) -> Option<&AdmittedMember> {
        self.running
            .as_ref()?
            .members
            .iter()
            .find(|m| m.context() == cluster)
    }

    /// Whether the person disconnected `cluster`, a member of the open set.
    pub(super) fn member_disconnected(&self, cluster: &str) -> bool {
        self.running
            .as_ref()
            .is_some_and(|run| run.disconnected.contains(cluster))
    }

    /// Records that the person disconnected `cluster`, if the open set has it.
    pub(super) fn mark_disconnected(&mut self, cluster: &str) {
        if let Some(run) = &mut self.running
            && run.members.iter().any(|m| m.context() == cluster)
        {
            run.disconnected.insert(cluster.to_owned());
        }
    }

    /// Whether the open set has `cluster` as a member.
    pub(super) fn has_member(&self, cluster: Option<&str>) -> bool {
        cluster.is_some_and(|cluster| self.member(cluster).is_some())
    }

    /// The kind the open set lists.
    pub(super) fn running_kind(&self) -> Option<&KindId> {
        self.running.as_ref().map(|run| &run.kind)
    }

    /// The member tab `id` was opened from, if it came from a set's row.
    pub(super) fn tab_pin(&self, id: u64) -> Option<&AdmittedMember> {
        self.tab_pins.get(&id)
    }

    /// Binds tab `id` to `member`. A tab that already has a pin keeps it.
    pub(super) fn keep_tab_pin(&mut self, id: u64, member: Option<AdmittedMember>) {
        if let Some(member) = member {
            self.tab_pins.entry(id).or_insert(member);
        }
    }

    pub(super) fn picking(&self) -> bool {
        self.picking
    }

    /// Ends the choice of clusters, and any edit of a set's members made by it.
    fn stop_picking(&mut self) {
        self.picking = false;
        self.picked.clear();
        self.editing = None;
    }

    fn running_id(&self) -> Option<&str> {
        self.running.as_ref()?.set_id.as_deref()
    }

    /// Whether the open set is one that was never saved.
    pub(super) fn is_unsaved(&self) -> bool {
        self.running
            .as_ref()
            .is_some_and(|run| run.set_id.is_none())
    }

    /// Whether a set can be saved now: the clusters being chosen, or else the open unsaved set.
    fn can_save(&self) -> bool {
        match self.picking {
            // The choice then changes a saved set ("Update Set").
            true if self.editing.is_some() => false,
            true => {
                (MIN_CLUSTER_SET_MEMBERS..=MAX_CLUSTER_SET_MEMBERS).contains(&self.picked.len())
            }
            false => self.is_unsaved(),
        }
    }

    pub(super) fn is_picked(&self, cluster: &str) -> bool {
        self.picked.iter().any(|pin| pin.context == cluster)
    }
}

/// An admission on its way to the core.
struct PendingOpen {
    token: u64,
    pins: Vec<ClusterPin>,
    /// The saved set it opens, if any.
    set_id: Option<String>,
}

/// A saved set being opened.
#[derive(Clone)]
struct SavedOpening {
    name: String,
    id: String,
}

/// Whether a click on a cluster row chooses it rather than connecting to it.
pub(super) fn click_chooses(picking: bool, modifiers: Modifiers, cx: &App) -> bool {
    picking || modifiers.secondary(cx)
}

/// Why the set `id` cannot be called `typed`. It may change the case of its own name.
fn rename_problem(saved: &[ClusterSet], id: &str, typed: &str) -> Option<String> {
    let Some(cleaned) = clean_custom_name(typed) else {
        return Some(format!(
            "A set name has 1 to {MAX_CUSTOM_NAME_CHARS} letters, digits or any of \
             {CUSTOM_NAME_PUNCTUATION}"
        ));
    };
    let key = cluster_name_key(&cleaned);
    saved
        .iter()
        .any(|set| set.id != id && cluster_name_key(&set.name) == key)
        .then(|| "Another cluster set already goes by this name.".to_owned())
}

/// Why a row of `pin`'s cluster cannot be opened or acted on, if so. Protection is not here: a
/// protected cluster's rows open read-only and the write path refuses their actions.
pub(super) fn member_refusal(
    pin: &ClusterPin,
    summary: Option<&ClusterSummary>,
    report: Option<&MemberReport>,
    shown: &str,
) -> Option<String> {
    refusal_cause(pin, summary, report)?.refusal(shown)
}

/// `snapshot` holding no rows, in `state`: what a member shows before its rows are confirmed as
/// its own, and after it left its server.
fn without_rows(snapshot: &KindSnapshot, state: SyncState) -> Arc<KindSnapshot> {
    Arc::new(KindSnapshot {
        rows: Vec::new(),
        state,
        limited_to: None,
        ..snapshot.clone()
    })
}

/// What a member's status note says, when it has something to say. A paused member starts
/// nothing, so that says it all; otherwise paused writes never hide the connection's state.
#[cfg(any(test, feature = "automation"))]
fn member_note(
    report: Option<&MemberReport>,
    sessions_paused: bool,
    writes_paused: bool,
) -> Option<String> {
    if sessions_paused || report.is_some_and(|r| r.paused) {
        return Some("Paused".to_owned());
    }
    let status = report.and_then(|r| match r.status {
        MemberStatus::SignInNeeded { .. } => Some("Sign-in needed"),
        MemberStatus::Reconnecting { .. } => Some("Reconnecting"),
        MemberStatus::Failed { ref error, .. } if error.waits_for_connect() => {
            Some("Not connected")
        }
        MemberStatus::Failed { .. } => Some("Failed"),
        _ => None,
    });
    match (status, writes_paused) {
        (Some(status), true) => Some(format!("{status}, writes paused")),
        (Some(status), false) => Some(status.to_owned()),
        (None, true) => Some(WRITES_PAUSED.to_owned()),
        (None, false) => None,
    }
}

impl Workspace {
    /// The set actions' checks, and the list actions' while a combined list is open.
    pub(super) fn set_guards(guards: Guards<Self>) -> Guards<Self> {
        // A list that is not on screen, nor its detail, takes no keys.
        fn list_open(ws: &Workspace, cx: &App) -> bool {
            ws.rows_reachable(cx)
        }
        fn dashboard_open(ws: &Workspace, _: &App) -> bool {
            ws.home.dashboard.is_none() && ws.set_dashboard().is_some()
        }
        fn rows_open(ws: &Workspace, cx: &App) -> bool {
            list_open(ws, cx)
                || ws
                    .dock
                    .read(cx)
                    .active_forwards()
                    .is_some_and(|view| view.read(cx).has_rows())
        }
        // From inside the forwards panel its rows answer; elsewhere, the list.
        fn rows_open_in(ws: &Workspace, focus: &FocusHandle, window: &Window, cx: &App) -> bool {
            ws.dock
                .read(cx)
                .active_forwards()
                .and_then(|view| view.read(cx).row_navigation_available_in(focus, window, cx))
                .unwrap_or_else(|| list_open(ws, cx))
        }
        // A list while it is drawn: anywhere else its menu would not show.
        fn list_row_menu(ws: &Workspace, cx: &App) -> bool {
            ws.drawn_list(cx)
                .is_some_and(|list| list.read(cx).can_show_row_menu())
                || ws
                    .drawn_set_list(cx)
                    .is_some_and(|list| list.read(cx).can_show_row_menu())
        }
        fn list_covered(ws: &Workspace, _: &App) -> bool {
            ws.sets
                .running
                .as_ref()
                .is_some_and(RunningSet::covers_list)
        }
        Self::set_edit_guards(guards)
            .when::<OpenClusterSetDashboard>(|ws, cx| ws.sets.is_open() || ws.large_home_set(cx).is_some())
            .when::<ShowClusterSetList>(list_covered)
            .add::<OpenSetMember>(
                |ws, _| ws.set_dashboard().is_some(),
                |ws, action, cx| match ws.home.dashboard {
                    Some(_) => ws.check_dashboard_member(action, cx).map(drop),
                    None => Ok(()),
                },
            )
            .when::<OpenSetProblem>(dashboard_open)
            .add::<RetrySetMember>(
                |ws, _| ws.sets.is_open(),
                |ws, action, cx| {
                    let cause = ws
                        .sets
                        .running
                        .as_ref()
                        .and_then(|run| ws.set_member_cause(run, &action.cluster, cx));
                    let retries = cause.and_then(MemberCause::action) == Some(MemberAction::Retry);
                    retries.then_some(()).ok_or_else(|| {
                        ActionError::rejected::<RetrySetMember>("a retry does not bring it back")
                    })
                },
            )
            .add::<registry::OpenSetHelmRelease>(
                |ws, _| ws.set_dashboard().is_some(),
                |ws, action, cx| ws.check_set_helm_release(action, cx),
            )
            .when::<registry::ToggleSetHelmDifferences>(|ws, cx| {
                ws.set_dashboard()
                    .is_some_and(|view| view.read(cx).helm.can_filter())
            })
            // Over Home too: a large set's dashboard draws the same matrix.
            .when::<registry::ScrollSetHelmLeft>(|ws, _| ws.set_dashboard().is_some())
            .when::<registry::ScrollSetHelmRight>(|ws, _| ws.set_dashboard().is_some())
            .when::<registry::RefreshSetHelm>(|ws, cx| {
                ws.set_dashboard()
                    .is_some_and(|view| view.read(cx).helm.can_refresh())
            })
            .when::<registry::CompareSetHelmVersions>(|ws, cx| {
                ws.set_dashboard()
                    .is_some_and(|view| view.read(cx).helm.can_compare())
            })
            .when::<registry::PreviousSetHelmPage>(|ws, cx| {
                ws.set_dashboard()
                    .is_some_and(|view| view.read(cx).helm.has_previous())
            })
            .when::<registry::NextSetHelmPage>(|ws, cx| {
                ws.set_dashboard()
                    .is_some_and(|view| view.read(cx).helm.has_next())
            })
            .when::<FocusFilter>(list_open)
            .when_in::<SelectPrev>(rows_open, rows_open_in)
            .when_in::<SelectNext>(rows_open, rows_open_in)
            .when_in::<SelectFirst>(rows_open, rows_open_in)
            .when_in::<SelectLast>(rows_open, rows_open_in)
            .when::<CloseDetail>(list_open)
            .when::<OpenSelectedRow>(list_open)
            // Inside the forwards panel its own selection and form determine availability.
            // The palette checks from its previous focus, so the list's fallback stays intact.
            .when_in::<ShowRowMenu>(
                |ws, cx| {
                    list_row_menu(ws, cx)
                        || ws
                            .dock
                            .read(cx)
                            .active_forwards()
                            .is_some_and(|view| view.read(cx).can_show_row_menu())
                },
                |ws, focus, window, cx| {
                    ws.dock
                        .read(cx)
                        .active_forwards()
                        .and_then(|view| view.read(cx).row_menu_available_in(focus, window, cx))
                        // A problem's row opens its own menu, whatever is selected behind it.
                        .unwrap_or_else(|| ws.is_problem_row(focus, cx) || list_row_menu(ws, cx))
                },
            )
            .when::<CloseClusterSet>(|ws, _| ws.sets.is_open())
            .when::<WatchClusterSet>(|ws, _| ws.sets.is_open())
            // The sidebar's keys: Enter connects, Space chooses, and only one of them applies.
            .when::<ActivateSelectedCluster>(|ws, _| !ws.sets.picking())
            .when::<ToggleSelectedClusterInChoice>(|ws, _| ws.sets.picking())
            .add::<OpenPickedClusters>(
                |ws, _| {
                    ws.sets.editing.is_none()
                        && (MIN_CLUSTER_SET_MEMBERS..=MAX_CLUSTER_SET_MEMBERS)
                            .contains(&ws.sets.picked.len())
                },
                |ws, _, _| {
                    if ws.sets.picked.len() > MAX_OPEN_TOGETHER_MEMBERS {
                        return Err(ActionError::rejected::<OpenPickedClusters>(format!(
                            "Open Together accepts at most {MAX_OPEN_TOGETHER_MEMBERS} clusters. Choose fewer clusters or save the full set."
                        )));
                    }
                    Ok(())
                },
            )
            .add::<TogglePickedCluster>(|_, _| true, |ws, a, cx| ws.check_pick(a, cx))
            .add::<SaveClusterSet>(
                |ws, _| ws.sets.can_save(),
                |_, a, _| match a.name.trim().is_empty() {
                    true => Err(ActionError::rejected::<SaveClusterSet>("the name is empty")),
                    false => Ok(()),
                },
            )
            .add::<OpenClusterSet>(
                |_, _| true,
                |ws, a, _| ws.check_saved::<OpenClusterSet>(&a.name),
            )
            .add::<RenameClusterSet>(
                |ws, _| !ws.sets.saved.is_empty(),
                |ws, a, _| ws.check_saved::<RenameClusterSet>(&a.name),
            )
            .add::<DeleteClusterSet>(
                |ws, _| !ws.sets.saved.is_empty(),
                |ws, a, _| ws.check_saved::<DeleteClusterSet>(&a.name),
            )
    }

    fn check_saved<A: Action>(&self, name: &str) -> Result<(), ActionError> {
        match self.sets.saved.iter().any(|s| s.name == name) {
            true => Ok(()),
            false => Err(ActionError::rejected::<A>(format!(
                "no cluster set named {name}"
            ))),
        }
    }

    pub(super) fn bind_set_actions<B: Bind<Self>>(bind: B) -> B {
        Self::bind_set_edit_actions(Self::bind_set_watch_actions(
            Self::bind_set_dashboard_actions(
                bind.bind::<ToggleClusterPicking>(Self::toggle_picking)
                    .bind::<TogglePickedCluster>(Self::toggle_picked)
                    .bind::<OpenPickedClusters>(Self::open_picked)
                    .bind::<SaveClusterSet>(Self::save_set)
                    .bind::<OpenClusterSet>(Self::open_saved)
                    .bind::<RenameClusterSet>(Self::ask_rename_set)
                    .bind::<DeleteClusterSet>(Self::ask_delete_set)
                    .bind::<CloseClusterSet>(Self::close_set)
                    .bind::<RetrySetMember>(Self::retry_set_member),
            ),
        ))
    }

    /// Registers the set actions and forwards the open combined list's.
    pub(super) fn register_set_actions<E: InteractiveElement>(
        &self,
        element: E,
        cx: &Context<Self>,
    ) -> E {
        let element = Self::bind_set_actions(registry::OnView::new(element, cx)).into_element();
        let open = self.sets.is_open();
        let rows = ForwardCurrent::new(element, open, cx, Self::reachable_set_list);
        let rows = CombinedResourceList::bind_actions(rows);
        let element = CombinedResourceList::bind_list_actions(Without::<_, ShowRowMenu>::new(rows))
            .into_inner()
            .into_element();
        ForwardCurrent::new(element, open, cx, Self::drawn_set_list)
            .bind::<ShowRowMenu>(CombinedResourceList::show_selected_row_menu)
            .into_element()
    }

    /// Reads the saved sets once, when the window opens.
    pub(super) fn load_saved_sets(&mut self, cx: &mut Context<Self>) {
        let Some(dir) = cx.try_global::<SettingsDir>().map(|d| d.0.clone()) else {
            return;
        };
        let read = cx.background_spawn(async move { load_cluster_sets(&dir) });
        self.sets._io = cx.spawn(async move |this, cx| {
            let result = read.await;
            let _ = this.update(cx, |ws, cx| {
                match result {
                    Ok(saved) => ws.set_saved(saved),
                    Err(e) => ws.sets.error = Some(e.safe_reason()),
                }
                cx.notify();
            });
        });
    }

    /// Takes `saved` as the saved sets, just read from or written to the settings file.
    fn set_saved(&mut self, saved: Vec<ClusterSet>) {
        let before = std::mem::replace(&mut self.sets.saved, saved);
        self.follow_renamed_home_set(&before);
    }

    fn check_pick(&self, action: &TogglePickedCluster, cx: &App) -> Result<(), ActionError> {
        let reject = |why: &str| Err(ActionError::rejected::<TogglePickedCluster>(why));
        if self.sets.editing.as_ref().is_some_and(|e| e.saving) {
            return reject("the set is being saved");
        }
        // Taking a cluster out is always allowed, also one that left kubeconfig.
        if self.sets.is_picked(&action.cluster) {
            return Ok(());
        }
        let Some(summary) = self.cluster_summary(&action.cluster, cx) else {
            return reject("no kubeconfig context by that name");
        };
        if summary.info.server.is_none() {
            return reject("the context has no API server");
        }
        if self.sets.picked.len() >= MAX_CLUSTER_SET_MEMBERS {
            return reject(&too_many_members());
        }
        Ok(())
    }

    fn toggle_picking(&mut self, _: &ToggleClusterPicking, _: &mut Window, cx: &mut Context<Self>) {
        // The set being saved stays as chosen until its write is answered.
        if self.sets.editing.as_ref().is_some_and(|e| e.saving) {
            return;
        }
        let start = !self.sets.picking;
        self.sets.stop_picking();
        self.sets.picking = start;
        self.sets.error = None;
        cx.notify();
    }

    pub(super) fn toggle_picked(
        &mut self,
        action: &TogglePickedCluster,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        // A refusal reads the same from a click and from Space: a notice, which shows with the
        // sidebar collapsed too.
        if let Err(e) = self.check_pick(action, cx) {
            self.refuse(e.for_person(), cx);
            return;
        }
        self.sets.error = None;
        // A Cmd-click from an empty selection combines the active and clicked clusters.
        if !self.sets.picking
            && self.sets.picked.is_empty()
            && let Some(active) = self.model.read(cx).active_cluster()
            && active.info.name != action.cluster
            && let Some(server) = &active.info.server
        {
            self.sets
                .picked
                .push(ClusterPin::new(active.info.name.clone(), server.clone()));
        }
        self.sets.picking = true;
        let at = self
            .sets
            .picked
            .iter()
            .position(|pin| pin.context == action.cluster);
        match at {
            Some(at) => {
                self.sets.picked.remove(at);
            }
            // `check_pick` passed, so it has a server: the one this choice stands for.
            None => {
                let server = self
                    .cluster_summary(&action.cluster, cx)
                    .and_then(|c| c.info.server.clone());
                if let Some(server) = server {
                    self.sets
                        .picked
                        .push(ClusterPin::new(action.cluster.clone(), server));
                }
            }
        }
        cx.notify();
    }

    /// The chosen clusters on the servers they were chosen on, in kubeconfig order. One no
    /// longer in kubeconfig comes last, for the checks that follow to refuse.
    fn picked_pins(&self, cx: &App) -> Vec<ClusterPin> {
        let clusters = &self.model.read(cx).clusters;
        let mut pins = self.sets.picked.clone();
        pins.sort_by_key(|pin| {
            clusters
                .iter()
                .position(|c| c.info.name == pin.context)
                .unwrap_or(usize::MAX)
        });
        pins
    }

    fn open_picked(&mut self, _: &OpenPickedClusters, window: &mut Window, cx: &mut Context<Self>) {
        let pins = self.picked_pins(cx);
        self.open_set(pins, None, window, cx);
    }

    /// Runs `write` on the settings file after any earlier one, then `done` with what it wrote.
    /// Chained so that a later change neither cancels an earlier one nor lands before it.
    fn write_sets(
        &mut self,
        write: impl FnOnce(&std::path::Path) -> Result<Settings, SettingsError> + Send + 'static,
        done: impl FnOnce(&mut Self, &mut Window, &mut Context<Self>) + 'static,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.write_sets_or(write, done, |_, _| {}, window, cx);
    }

    /// [`Self::write_sets`], running `failed` when the write is refused. The saved sets are then
    /// read again, so what shows is what is on disk.
    fn write_sets_or(
        &mut self,
        write: impl FnOnce(&std::path::Path) -> Result<Settings, SettingsError> + Send + 'static,
        done: impl FnOnce(&mut Self, &mut Window, &mut Context<Self>) + 'static,
        failed: impl FnOnce(&mut Self, &mut Context<Self>) + 'static,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(dir) = cx.try_global::<SettingsDir>().map(|d| d.0.clone()) else {
            self.sets.error = Some("Can't save: no settings folder".to_owned());
            cx.notify();
            return;
        };
        let earlier = std::mem::replace(&mut self.sets._io, Task::ready(()));
        self.sets._io = cx.spawn_in(window, async move |this, cx| {
            earlier.await;
            let result = cx
                .background_spawn(async move {
                    match write(&dir) {
                        Ok(settings) => Ok(settings.cluster_sets),
                        Err(e) => Err((e, load_cluster_sets(&dir).ok())),
                    }
                })
                .await;
            let _ = this.update_in(cx, |ws, window, cx| {
                match result {
                    Ok(saved) => {
                        ws.set_saved(saved);
                        ws.sets.error = None;
                        done(ws, window, cx);
                    }
                    Err((e, on_disk)) => {
                        ws.sets.error = Some(e.safe_reason());
                        if let Some(saved) = on_disk {
                            ws.set_saved(saved);
                        }
                        failed(ws, cx);
                    }
                }
                cx.notify();
            });
        });
    }

    fn ask_rename_set(
        &mut self,
        action: &RenameClusterSet,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Err(e) = self.check_saved::<RenameClusterSet>(&action.name) {
            tracing::warn!("{e}");
            return;
        }
        let Some(id) = self.saved_id(&action.name) else {
            return;
        };
        let name = action.name.clone();
        let input = cx.new(|cx| InputState::new(window, cx).default_value(name.clone()));
        let field = ValidatedField::new(input, "rename-set-input", "rename-set-error", cx);
        let focused = field.clone();
        let dialog = DialogText {
            title: format!("Rename {name}"),
            text: "A new name for this saved set. Its clusters stay the same.".to_owned(),
            ok: "Rename".into(),
            cancel: "Cancel".into(),
            id: "rename-set-description",
            default_cancel: false,
        };
        let view = cx.weak_entity();
        let content = field.clone().into();
        confirm::open_with(window, cx, dialog, Some(content), move |window, cx| {
            // `Some(None)`: the workspace is gone, and the dialog just closes.
            let checked = ValidatedField::checked(&field, cx, |typed, cx| {
                let typed = typed.trim().to_owned();
                match view.read_with(cx, |ws, _| rename_problem(&ws.sets.saved, &id, &typed)) {
                    Ok(Some(error)) => Err(error),
                    Ok(None) => Ok(Some(typed)),
                    Err(_) => Ok(None),
                }
            });
            let typed = match checked {
                Some(Some(typed)) => typed,
                Some(None) => return true,
                None => return false,
            };
            let id = id.clone();
            let _ = view.update(cx, |ws, cx| ws.rename_set(id, typed, window, cx));
            true
        });
        ValidatedField::focus(&focused, window, cx);
    }

    /// The id of the saved set shown as `name`.
    fn saved_id(&self, name: &str) -> Option<String> {
        let set = self.sets.saved.iter().find(|s| s.name == name)?;
        Some(set.id.clone())
    }

    fn rename_set(
        &mut self,
        id: String,
        new_name: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let target = id.clone();
        self.write_sets(
            move |dir| rename_cluster_set(dir, &target, &new_name),
            move |ws, _, cx| ws.relabel_running(&id, cx),
            window,
            cx,
        );
    }

    /// Carries a saved set's name, as just written, to its open view.
    fn relabel_running(&mut self, id: &str, cx: &mut Context<Self>) {
        let Some(new) = self
            .sets
            .saved
            .iter()
            .find(|s| s.id == id)
            .map(|s| s.name.clone())
        else {
            return;
        };
        let Some(run) = self
            .sets
            .running
            .as_mut()
            .filter(|r| r.set_id.as_deref() == Some(id))
        else {
            return;
        };
        run.label = new.clone();
        let title = format!("{} · {new}", run.kind_label);
        run.list.update(cx, |list, cx| {
            list.label = title;
            cx.notify();
        });
    }

    fn ask_delete_set(
        &mut self,
        action: &DeleteClusterSet,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.ask_delete_set_confirmed(&action.name, None, window, cx);
    }

    /// Asks before deleting the saved set `name`, naming the port forwards closing it would
    /// end, before anything is written. Going through here again with what was `confirmed`
    /// deletes it, unless more would end by then: that asks again.
    fn ask_delete_set_confirmed(
        &mut self,
        name: &str,
        confirmed: Option<&Confirmed>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let none = Confirmed::none();
        if let Err(e) = self.check_saved::<DeleteClusterSet>(name) {
            tracing::warn!("{e}");
            return;
        }
        let Some(id) = self.saved_id(name) else {
            return;
        };
        let mut text = "This removes the saved set and closes it if it is open. Its clusters and \
                        kubeconfig are not changed."
            .to_owned();
        // What closing it would end, asked here: nothing is deleted before the answer.
        let (forwards, named) = match self.deleting_closes(&id).then(|| {
            let mv = self.leave_set_move();
            self.unconfirmed_ends(&mv, confirmed.unwrap_or(&none), cx)
        }) {
            Some(Some((groups, named))) => (Some(groups), named),
            _ => (None, confirmed.unwrap_or(&none).clone()),
        };
        if let Some(groups) = &forwards {
            let n = port_forward_view::count_forwards(groups);
            let stops = match n {
                1 => "1 running port forward".to_owned(),
                n => format!("{n} running port forwards"),
            };
            text = format!(
                "{text} Closing it stops {stops}, {}. They do not come back by themselves.",
                port_forward_view::describe_forwards(groups)
            );
        } else if let Some(confirmed) = confirmed {
            // Confirmed, and nothing more would end since.
            self.delete_set(id, confirmed.clone(), window, cx);
            return;
        }
        if confirm::any_open(window, cx) {
            self.refuse(ANOTHER_QUESTION_OPEN.to_owned(), cx);
            return;
        }
        let dialog = DialogText {
            title: format!("Delete {name}?"),
            text,
            ok: "Delete".into(),
            cancel: "Cancel".into(),
            id: "delete-set-description",
            default_cancel: true,
        };
        let view = cx.weak_entity();
        let name = name.to_owned();
        let ends = forwards.as_ref().map(|_| named.forwards().clone());
        let marks = self.forward_marks(&ends.unwrap_or_default(), cx);
        confirm::open_marked(window, cx, dialog, marks, move |window, cx| {
            let (name, named) = (name.clone(), named.clone());
            let _ = view.update(cx, |_, cx| {
                cx.defer_in(window, move |ws, window, cx| {
                    // Every check again: what would end may have grown meanwhile.
                    ws.ask_delete_set_confirmed(&name, Some(&named), window, cx);
                });
            });
        });
    }

    /// Whether deleting the saved set `id` closes what is open: the set itself, or one an open
    /// of it on its way replaces ([`Self::close_deleted_set`]).
    fn deleting_closes(&self, id: &str) -> bool {
        let is_it = |set_id: &Option<String>| set_id.as_deref() == Some(id);
        let open = self.sets.running.as_ref().is_some_and(|r| is_it(&r.set_id));
        let pending = self.sets.opening.as_ref().is_some_and(|o| is_it(&o.set_id));
        open || (pending && self.sets.is_open())
    }

    fn delete_set(
        &mut self,
        id: String,
        confirmed: Confirmed,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let target = id.clone();
        self.write_sets(
            move |dir| delete_cluster_set(dir, &target),
            move |ws, window, cx| ws.close_deleted_set(&id, &confirmed, window, cx),
            window,
            cx,
        );
    }

    /// Closes the view of a set just deleted, under what its question confirmed. An open of it
    /// still on its way is called off. The core may already run its members in place of another
    /// open set, so that set closes too; with none open, the answer to the admission stops them
    /// and any other list stays. The set open is no longer the saved one: should it stay open
    /// (a forward started since asks again, or an edit), it stays as an unsaved set.
    fn close_deleted_set(
        &mut self,
        id: &str,
        confirmed: &Confirmed,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let is_it = |set_id: &Option<String>| set_id.as_deref() == Some(id);
        let closes = self.deleting_closes(id);
        let pending = self.sets.opening.as_ref().is_some_and(|o| is_it(&o.set_id));
        if pending {
            // Called off whatever is answered about the view that is open.
            self.sets.opening = None;
        }
        // Deleting it was the answer about leaving it: it is not asked about as unsaved.
        // Nothing is left to edit.
        if self.sets.editing.as_ref().is_some_and(|e| e.id == id) {
            self.sets.stop_picking();
        }
        let mut confirmed = confirmed.clone();
        if let Some(run) = self.sets.running.as_mut().filter(|r| is_it(&r.set_id)) {
            run.set_id = None;
            confirmed.leave_set = true;
        }
        if closes {
            self.close_set_confirmed(&confirmed, None, window, cx);
        }
    }

    fn open_saved(&mut self, action: &OpenClusterSet, window: &mut Window, cx: &mut Context<Self>) {
        let Some(set) = self.sets.saved.iter().find(|s| s.name == action.name) else {
            return;
        };
        if set.members.len() > MAX_OPEN_TOGETHER_MEMBERS {
            if self.sets.running_id() == Some(&set.id) {
                self.close_set_confirmed(&Confirmed::none(), Some(set.id.clone()), window, cx);
            } else {
                self.open_home_set(action.name.clone(), window, cx);
            }
            return;
        }
        let pins = set.members.clone();
        let saved = SavedOpening {
            name: set.name.clone(),
            id: set.id.clone(),
        };
        self.open_set(pins, Some(saved), window, cx);
    }

    fn save_set(&mut self, action: &SaveClusterSet, window: &mut Window, cx: &mut Context<Self>) {
        // Choosing clusters saves what was chosen; otherwise the open set is saved as it runs.
        let from_picking = self.sets.picking;
        let pins = match from_picking {
            true => self.picked_pins(cx),
            false => self.running_pins(),
        };
        // A set saved now must name the clusters that were chosen, on the servers they were.
        let names = self.cluster_names(cx);
        let refused = pins.iter().find_map(|pin| {
            let summary = self.cluster_summary(&pin.context, cx);
            member_refusal(pin, summary, None, &names.exact(&pin.context))
        });
        if let Some(why) = refused {
            self.sets.error = Some(why);
            cx.notify();
            return;
        }
        let name = action.name.trim().to_owned();
        let saved_as = name.clone();
        let saved_view = self.sets.running.as_ref().map(|run| run.token);
        let saved_pins = pins.clone();
        let inputs = [
            self.sets.name_input.clone(),
            self.sets.bar_name_input.clone(),
        ];
        self.write_sets(
            move |dir| create_cluster_set(dir, &name, &pins),
            move |ws, window, cx| {
                // Only what this save owns changes: a newer choice or name stays as typed.
                for input in &inputs {
                    if input.read(cx).value().trim() == saved_as {
                        input.update(cx, |input, cx| input.set_value("", window, cx));
                    }
                }
                if from_picking {
                    let same = ws.sets.picked.len() == saved_pins.len()
                        && saved_pins.iter().all(|p| ws.sets.is_picked(&p.context));
                    if same {
                        ws.sets.stop_picking();
                    }
                } else {
                    ws.adopt_saved(&saved_as, saved_view, cx);
                }
            },
            window,
            cx,
        );
    }

    /// The open set's members, as the pins it runs on.
    fn running_pins(&self) -> Vec<ClusterPin> {
        self.sets.running.as_ref().map_or_else(Vec::new, |run| {
            run.members.iter().map(|m| m.pin().clone()).collect()
        })
    }

    /// Makes the unsaved open set the saved set `name`, just written.
    fn adopt_saved(&mut self, name: &str, view: Option<u64>, cx: &mut Context<Self>) {
        let Some(id) = self.saved_id(name) else {
            return;
        };
        let still_it = |r: &&mut RunningSet| r.set_id.is_none() && Some(r.token) == view;
        if let Some(run) = self.sets.running.as_mut().filter(still_it) {
            run.set_id = Some(id.clone());
            self.relabel_running(&id, cx);
        }
    }

    /// Asks before an unsaved open set is lost: `true` if the caller must stop. Discard runs
    /// `then` (which closes the set as it goes); Save... puts the cursor in the set bar's name
    /// field; Keep open changes nothing. Discard is only its button or its own key: Enter saves,
    /// which keeps the set.
    pub(in crate::ui) fn asks_before_leaving_set(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
        then: impl Fn(&mut Self, &mut Window, &mut Context<Self>) + 'static,
    ) -> bool {
        if self.sets.leave_confirmed || !self.sets.is_unsaved() {
            return false;
        }
        if confirm::any_open(window, cx) {
            return true;
        }
        let dialog = DialogText {
            title: "Leave this unsaved set?".into(),
            text: "This set was opened together and has not been saved. Leaving it closes it, \
                   and it can only be opened again by choosing its clusters again."
                .into(),
            ok: "Save\u{2026}".into(),
            cancel: "Keep open".into(),
            id: "unsaved-set-description",
            default_cancel: false,
        };
        let workspace = cx.weak_entity();
        let again = workspace.clone();
        confirm::open_with_alternative(
            window,
            cx,
            dialog,
            "Discard".into(),
            move |window, cx| {
                let _ = again.update(cx, |ws, cx| {
                    // The bar's field is shown only when not choosing: stop choosing first.
                    ws.sets.stop_picking();
                    // Home would cover the name field.
                    ws.leave_home();
                    let input = ws.sets.bar_name_input.clone();
                    cx.notify();
                    cx.defer_in(window, move |_, window, cx| {
                        input.update(cx, |input, cx| input.focus(window, cx));
                    });
                });
            },
            // Discarding loses the set: only its button or its own key does it, Enter saves.
            move |window, cx| {
                let _ = workspace.update(cx, |ws, cx| {
                    ws.sets.leave_confirmed = true;
                    then(ws, window, cx);
                    ws.sets.leave_confirmed = false;
                });
            },
        );
        cx.notify();
        true
    }

    /// Asks the core to run `pins` as the set, and opens their combined list with the members it
    /// admitted. The core decides who joins and why others can't, in one step. Too few starts
    /// nothing: whatever is open stays, and the sidebar says why.
    fn open_set(
        &mut self,
        pins: Vec<ClusterPin>,
        saved: Option<SavedOpening>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.open_set_confirmed(pins, saved, &Confirmed::none(), window, cx);
    }

    /// [`Self::open_set`], again after `confirmed` was: every question asks again, but only a
    /// forward the forwards question did not name asks that one again.
    fn open_set_confirmed(
        &mut self,
        pins: Vec<ClusterPin>,
        saved: Option<SavedOpening>,
        confirmed: &Confirmed,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        // As asked for: opening again after a question must open the same set.
        let again = (pins.clone(), saved.clone());
        if self.asks_before_leaving(window, cx, move |ws, window, cx| {
            let (pins, saved) = again.clone();
            ws.open_set(pins, saved, window, cx);
        }) {
            return;
        }
        let again = (pins.clone(), saved.clone());
        let asked = self.with_confirmed(confirmed, |ws| {
            ws.asks_before_leaving_set(window, cx, move |ws, window, cx| {
                let (pins, saved) = again.clone();
                ws.open_set(pins, saved, window, cx);
            })
        });
        if asked {
            return;
        }
        // Answered for this opening: carried past the core's preview below.
        let confirmed = confirmed.leaving_set(self.sets.leave_confirmed());
        if self.dock.read(cx).forward_groups(cx).is_empty() {
            self.start_open_set(pins, saved, window, cx);
            return;
        }
        // Which members the core would admit decides which forwards end: one pinned to a
        // server its context no longer shows is dropped, and its forwards with it.
        let preview = self.model.read(cx).core().preview_running_set(pins.clone());
        self.sets._preview = cx.spawn_in(window, async move |this, cx| {
            let previewed = preview.await;
            let _ = this.update_in(cx, |ws, window, cx| {
                ws.open_set_previewed(pins, saved, previewed, &confirmed, window, cx)
            });
        });
    }

    /// The forwards question for opening `pins`, once the core said whom it would admit. Too
    /// few, or a refusal, changes nothing that runs: the opening goes on to say why.
    fn open_set_previewed(
        &mut self,
        pins: Vec<ClusterPin>,
        saved: Option<SavedOpening>,
        previewed: Result<OpenedSet, String>,
        confirmed: &Confirmed,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let admitted = match &previewed {
            Ok(set) if !set.members.is_empty() => Some(
                set.members
                    .iter()
                    .map(|m| m.context().to_owned())
                    .collect::<Vec<_>>(),
            ),
            _ => None,
        };
        if let Some(admitted) = admitted {
            let mv = self.open_set_move(admitted);
            let again = (pins.clone(), saved.clone());
            if self.asks_before_ending_forwards(
                &mv,
                &LEAVE_SET_QUESTION,
                confirmed,
                window,
                cx,
                move |ws, confirmed, window, cx| {
                    let (pins, saved) = again.clone();
                    ws.open_set_confirmed(pins, saved, confirmed, window, cx);
                },
            ) {
                return;
            }
            self.expect_forward_ends(&mv, cx);
        }
        self.start_open_set(pins, saved, window, cx);
    }

    /// Opening a set, once its questions are answered.
    fn start_open_set(
        &mut self,
        pins: Vec<ClusterPin>,
        saved: Option<SavedOpening>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.navigated(cx);
        self.sets.error = None;
        let token = self.sets.next_opening;
        self.sets.next_opening += 1;
        self.sets.opening = Some(PendingOpen {
            token,
            pins: pins.clone(),
            set_id: saved.as_ref().map(|s| s.id.clone()),
        });
        let open = self.model.read(cx).core().open_running_set(pins);
        self.sets._admit = cx.spawn_in(window, async move |this, cx| {
            let opened = open.await;
            let _ = this.update_in(cx, |ws, window, cx| {
                ws.finish_open(token, saved, opened, window, cx)
            });
        });
    }

    /// Puts the core back on what the view shows, after a refused open that replaced one the
    /// core may already have admitted. Admission checks every member again.
    fn restore_core_set(&self, cx: &App) {
        let pins = self.sets.running.as_ref().map_or_else(Vec::new, |run| {
            run.members.iter().map(|m| m.pin().clone()).collect()
        });
        drop(self.model.read(cx).core().admit_running_set(pins));
    }

    fn too_few_text(&self, left_out: &[LeftOutMember], cx: &App) -> String {
        let names = self.cluster_names(cx);
        let shown: Vec<String> = left_out
            .iter()
            .map(|m| {
                format!(
                    "{} ({})",
                    names.exact(&m.context),
                    m.reason.label().to_lowercase()
                )
            })
            .collect();
        format!(
            "{} can't join, which leaves too few clusters to open: a set runs at least \
             {MIN_CLUSTER_SET_MEMBERS}",
            shown.join(", ")
        )
    }

    fn finish_open(
        &mut self,
        token: u64,
        saved: Option<SavedOpening>,
        opened: Result<OpenedSet, String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.sets.opening.as_ref().map(|o| o.token) != Some(token) {
            // Closed while the core was admitting it, and nothing newer is on its way.
            let admitted = opened.is_ok_and(|set| !set.members.is_empty());
            if self.sets.opening.is_none() && admitted {
                match self.sets.is_open() {
                    false => drop(self.model.read(cx).core().admit_running_set(Vec::new())),
                    // Called off while another view stays open: the core runs that one.
                    true => self.restore_core_set(cx),
                }
            }
            return;
        }
        let pending = self.sets.opening.take();
        let refusal = match &opened {
            Ok(set) if set.members.is_empty() => Some(self.too_few_text(&set.left_out, cx)),
            Ok(_) => None,
            Err(why) => Some(why.clone()),
        };
        if let Some(why) = refusal {
            // The sidebar's panel shows it; the notice shows with the sidebar collapsed too, and
            // where the open was asked for (Home, the set bar).
            self.refuse(why.clone(), cx);
            self.sets.error = Some(why);
            // It ends no forward after all.
            let doing = self.open_set_move(Vec::new()).doing;
            self.withdraw_forward_ends(&doing, cx);
            self.restore_core_set(cx);
            cx.notify();
            return;
        }
        let Ok(OpenedSet { members, left_out }) = opened else {
            return;
        };
        let pins = pending.map(|p| p.pins).unwrap_or_default();
        let (label, set_id) = match saved {
            Some(saved) => (saved.name, Some(saved.id)),
            None => (format!("{} clusters", members.len()), None),
        };
        if set_id.is_none() {
            // A set's members being edited stay chosen.
            if self.sets.editing.is_none() {
                self.sets.stop_picking();
            }
        }
        // The core already runs the new set: closing what was open must not clear it.
        self.sets.running = None;
        self.close_list(cx);
        self.show_set(
            (label, members),
            (KindId::pods(), "Pods".to_owned()),
            Gone::default(),
            None,
            window,
            cx,
        );
        if let Some(run) = &mut self.sets.running {
            run.set_id = set_id;
            run.token = token;
            run.left_out = left_out;
            run.opened = pins;
        }
        self.refresh_set_kinds(cx);
    }

    /// Opens the combined list of `kind` (with its label) over `members`, feeding it from the core. Rows appear
    /// only once the core confirms, after they were read, that their member is still admitted.
    /// Members in `gone` (changed or disconnected) are not subscribed again: their rows stay
    /// empty and they keep their state.
    pub(super) fn show_set(
        &mut self,
        (label, members): (String, Vec<AdmittedMember>),
        (kind, kind_label): (KindId, String),
        gone: Gone,
        reuse: Option<Entity<CombinedResourceList>>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let core = self.model.read(cx).core().clone();
        let evidence = self.member_kinds(&members, cx);
        let mut held = HashSet::new();
        let mut subscriptions = Vec::new();
        let mut snapshots: Vec<Arc<KindSnapshot>> = Vec::with_capacity(members.len());
        for (member, found) in members.iter().zip(&evidence) {
            if gone.contains(member.context()) {
                snapshots.push(Arc::new(KindSnapshot {
                    cluster: member.context().to_owned(),
                    kind: kind.clone(),
                    state: SyncState::Idle,
                    ..KindSnapshot::default()
                }));
            } else if found.may_subscribe(&kind) {
                // Bound: the core starts no LIST or watch for a member that has changed.
                let subscription = core
                    .bound_to(member.clone())
                    .subscribe(member.context(), &kind);
                snapshots.push(without_rows(&subscription.peek(), SyncState::Loading));
                subscriptions.push((subscription, member.clone()));
            } else {
                held.insert(member.context().to_owned());
                snapshots.push(Arc::new(KindSnapshot {
                    cluster: member.context().to_owned(),
                    kind: kind.clone(),
                    ..KindSnapshot::default()
                }));
            }
        }
        let window_handle = window.window_handle();
        let source = self.combined_source(&snapshots, cx);
        let title = format!("{kind_label} · {label}");
        let shown_kind = kind_label;
        // A kind change keeps the list, and with it the sort, filter, chips and grouping.
        let saved_widths = self.ui_state.set_widths(
            &super::super::ui_state::set_key(members.iter().map(|m| m.context())),
            kind.as_str(),
        );
        let list = match reuse {
            Some(list) => {
                list.update(cx, |list, cx| {
                    list.switch_kind(title, source, saved_widths, cx)
                });
                list
            }
            None => {
                let list = cx.new(|cx| {
                    CombinedResourceList::new(title, source, Vec::new(), saved_widths, window, cx)
                });
                // The same menu as a single cluster's rows: it acts on the selected row's detail,
                // which reads through the row's member, and binds its reads to the member's
                // admitted server (`Workspace::row_pin`).
                let menu = super::super::row_menu::row_menu(cx.weak_entity());
                list.update(cx, |list, _| list.set_row_menu(menu));
                list
            }
        };
        let events = cx.subscribe_in(&list, window, Self::on_combined_event);
        let feeds = subscriptions
            .into_iter()
            .map(|(subscription, member)| {
                Self::member_feed(core.clone(), subscription, member, window_handle, cx)
            })
            .collect();
        let reports = cx.spawn(async move |this, cx| {
            loop {
                let reports = core.running_set().await;
                if this
                    .update(cx, |ws, cx| ws.set_member_reports(reports, cx))
                    .is_err()
                {
                    break;
                }
                cx.background_executor().timer(REPORT_EVERY).await;
            }
        });
        let focus = list.read(cx).focus_handle().clone();
        window.focus(&focus, cx);
        release_unfocused_input(window, cx);
        // A kind switch keeps its members and their admission state between report polls.
        let member_reports = self
            .sets
            .running
            .as_mut()
            .filter(|run| run.list == list)
            .map(|run| std::mem::take(&mut run.reports))
            .unwrap_or_default();
        self.sets.running = Some(RunningSet {
            label,
            set_id: None,
            token: 0,
            members,
            changed: gone.changed,
            disconnected: gone.disconnected,
            held,
            window: window_handle,
            left_out: Vec::new(),
            opened: Vec::new(),
            kind: kind.clone(),
            kind_label: shown_kind,
            list,
            dashboard: None,
            last_dashboard: None,
            external_secrets: None,
            snapshots,
            namespace_names: Default::default(),
            reports: member_reports,
            watch_note: None,
            watch_ask: 0,
            usage: Default::default(),
            building: false,
            rebuild: false,
            merge_failed: false,
            #[cfg(test)]
            merges: 0,
            _feeds: feeds,
            _build: Task::ready(()),
            _reports: reports,
            _list_events: events,
        });
        self.refresh_set_usage(cx);
        self.nav
            .update(cx, |nav, cx| nav.set_selected(Some(kind), cx));
        cx.notify();
    }

    /// With a set open, a kind chosen in the navigation shows across the set. Returns whether
    /// it did.
    pub(super) fn show_kind_in_set(
        &mut self,
        entry: &NavEntry,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        if !self.sets.is_open() {
            return false;
        }
        self.show_set_kind(entry.id.clone(), entry.label.clone(), window, cx);
        true
    }

    fn combined_members(&self, snapshots: &[Arc<KindSnapshot>], cx: &App) -> Vec<CombinedMember> {
        let model = self.model.read(cx);
        let names = model.names();
        snapshots
            .iter()
            .map(|snapshot| CombinedMember {
                snapshot: snapshot.clone(),
                // The whole name: rows of near-identical clusters must not read alike.
                display_name: names.exact(&snapshot.cluster),
                tag: self
                    .cluster_summary(&snapshot.cluster, cx)
                    .and_then(|c| model.cluster_tag(c)),
            })
            .collect()
    }

    fn combined_source(&self, snapshots: &[Arc<KindSnapshot>], cx: &App) -> CombinedSource {
        CombinedSource::new(self.combined_members(snapshots, cx))
            .expect("one snapshot of one kind per cluster")
    }

    /// Takes a member's new list, and refreshes the detail if it shows a row that changed.
    pub(super) fn feed_member(
        &mut self,
        snapshot: Arc<KindSnapshot>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(run) = &mut self.sets.running else {
            return;
        };
        if snapshot.kind != run.kind || run.changed.contains(&snapshot.cluster) {
            return;
        }
        let Some(at) = run
            .snapshots
            .iter()
            .position(|s| s.cluster == snapshot.cluster)
        else {
            return;
        };
        let before = std::mem::replace(&mut run.snapshots[at], snapshot.clone());
        if let Some(detail) = self.detail.clone() {
            let object = detail.read(cx).object();
            let version = |s: &KindSnapshot| {
                s.rows
                    .iter()
                    .find(|r| r.uid == object.uid)
                    .map(|r| r.resource_version.clone())
            };
            let changed = object.cluster == snapshot.cluster
                && matches!(
                    (version(&before), version(&snapshot)),
                    (Some(old), Some(new)) if old != new
                );
            if changed {
                detail.update(cx, |detail, cx| detail.refresh(window, cx));
            }
        }
        self.rebuild_combined(cx);
    }

    /// Drops `cluster`'s rows for good: it left the server it was admitted on. Says why once.
    pub(super) fn discard_member(&mut self, cluster: &str, why: String, cx: &mut Context<Self>) {
        let Some(run) = &mut self.sets.running else {
            return;
        };
        if !run.changed.insert(cluster.to_owned()) {
            return;
        }
        // A "Watch Set" note about it no longer holds.
        self.check_set_watch_note(cx);
        self.refresh_set_usage(cx);
        let Some(run) = &mut self.sets.running else {
            return;
        };
        if let Some(at) = run.snapshots.iter().position(|s| s.cluster == cluster) {
            run.snapshots[at] = without_rows(&run.snapshots[at], SyncState::Idle);
        }
        self.rebuild_combined(cx);
        self.refresh_set_kinds(cx);
        self.refuse(why, cx);
    }

    /// Tells the running set's list whether it is covered, as the workspace draws. A list shown
    /// again merges and computes once, over the newest rows.
    pub(super) fn follow_set_list(&mut self, cx: &mut Context<Self>) {
        let shown = self.lists_shown(cx);
        let Some(run) = &mut self.sets.running else {
            return;
        };
        if run.list.read(cx).is_shown() == shown {
            return;
        }
        // The list alone knows whether a merge is owed: it is cleared only by one that counted.
        let merge = shown && run.list.read(cx).is_source_owed();
        run.list
            .update(cx, |list, cx| list.set_shown(shown, merge, cx));
        if merge {
            self.rebuild_combined(cx);
        }
    }

    /// Merges the members off the UI thread; changes during a merge are merged once after it.
    fn rebuild_combined(&mut self, cx: &mut Context<Self>) {
        let Some(run) = &mut self.sets.running else {
            return;
        };
        // Another view covers the list: nothing is merged for it until it is shown again, when
        // [`Self::follow_set_list`] asks once for the newest rows.
        if !run.list.read(cx).is_shown() {
            run.list.update(cx, |list, _| list.mark_stale());
            return;
        }
        let Some(run) = &self.sets.running else {
            return;
        };
        if run.building {
            if let Some(run) = &mut self.sets.running {
                run.rebuild = true;
            }
            return;
        }
        #[cfg(test)]
        if let Some(run) = &mut self.sets.running {
            run.merges += 1;
        }
        let Some(run) = &self.sets.running else {
            return;
        };
        let members = self.combined_members(&run.snapshots, cx);
        let sources = run.usage.sources.clone();
        let revoked = run.usage.revoked;
        let previous = run.list.read(cx).latest_usage();
        // When its members were collected, in the list's terms: a list shown again since does
        // not count it.
        let span = run.list.read(cx).shown_epoch();
        let job = cx.background_spawn(async move {
            CombinedSource::with_usage_after(members, &sources, Some(&previous))
        });
        let task = cx.spawn(async move |this, cx| {
            let built = job.await;
            let _ = this.update(cx, |ws, cx| {
                let Some(run) = &mut ws.sets.running else {
                    return;
                };
                run.building = false;
                let again = std::mem::take(&mut run.rebuild);
                // Readings taken away while it was built: build again without them.
                let stale = revoked != run.usage.revoked;
                match built {
                    Ok(source) if !stale => {
                        let counted = run
                            .list
                            .update(cx, |list, cx| list.set_source_collected(source, span, cx));
                        if counted {
                            run.merge_failed = false;
                        } else if run.list.read(cx).is_shown() && run.list.read(cx).is_source_owed()
                        {
                            // Collected before the list was last shown or covered: a merge that
                            // counts is still owed, and nothing else would start it.
                            ws.rebuild_combined(cx);
                            return;
                        }
                    }
                    Ok(_) => {}
                    // The list keeps saying it is loading, not showing rows from before. One
                    // more try now; after that a change or showing it again tries.
                    Err(_) => {
                        run.list.update(cx, |list, _| list.owe_source());
                        let retry = !std::mem::replace(&mut run.merge_failed, true);
                        if retry {
                            ws.rebuild_combined(cx);
                        }
                        return;
                    }
                }
                if again || stale {
                    ws.rebuild_combined(cx);
                }
            });
        });
        if let Some(run) = &mut self.sets.running {
            run.building = true;
            run._build = task;
        }
    }

    pub(super) fn set_member_reports(
        &mut self,
        reports: Vec<MemberReport>,
        cx: &mut Context<Self>,
    ) {
        let Some(run) = &mut self.sets.running else {
            return;
        };
        if run.reports != reports {
            run.reports = reports;
            // Which members may be read for usage follows from their reports.
            self.refresh_set_usage(cx);
            self.check_set_row(cx);
            self.tell_detail_sessions_blocked(cx);
            self.refresh_set_kinds(cx);
            self.refresh_set_dashboard(cx);
            cx.notify();
        }
    }

    /// The feed of `member`, bound to the server it was admitted on, or none while it `may_read`
    /// no feed. The one lookup behind the problems toggle and the set's dashboard, so both read a
    /// member from the same feed.
    pub(super) fn admitted_feed(
        &self,
        member: &AdmittedMember,
        may_read: bool,
        cx: &App,
    ) -> Option<flint_core::telemetry::ClusterTelemetry> {
        may_read
            .then(|| self.model.read(cx).core().member_telemetry(member))
            .flatten()
    }

    /// Why a row of `cluster` cannot be opened or acted on now, if so.
    /// What each member's Sign in is drawn for now ([`MemberSignIn`]).
    pub(super) fn member_sign_in(&self, run: &RunningSet, cx: &Context<Self>) -> MemberSignIn {
        let model = self.model.read(cx);
        let active = model.active_cluster().map(|c| c.info.name.clone());
        let targets = run
            .members
            .iter()
            .map(|member| {
                let view = model.keep_watching(member.context());
                // The selected member signs in as the selected cluster, through selecting it.
                let selected = active.as_deref() == Some(member.context());
                let target = SignInTarget {
                    member: member.clone(),
                    definition: view.and_then(|view| view.definition),
                    shown: view.and_then(|view| view.shown_sign_in),
                    in_place: !selected
                        && view.is_none_or(|view| {
                            view.sign_in != flint_core::keep_watching::BackgroundSignIn::Unavailable
                        }),
                };
                (member.context().to_owned(), target)
            })
            .collect();
        MemberSignIn::new(cx.entity().downgrade(), targets)
    }

    /// The members of `run` that need the person, with what the set view offers each.
    pub(super) fn member_help(&self, run: &RunningSet, cx: &Context<Self>) -> MemberHelp {
        let model = self.model.read(cx);
        let causes: Vec<(ClusterId, MemberCause)> = run
            .members
            .iter()
            .filter_map(|m| {
                let cause = self.set_member_cause(run, m.context(), cx)?;
                Some((m.context().to_owned(), cause))
            })
            .collect();
        MemberHelp {
            signed_out: self.members_with(run, MemberCause::SignIn, cx),
            failed: causes
                .iter()
                .filter(|(_, cause)| cause.is_unconnected())
                .filter_map(|(cluster, _)| {
                    let report = run.reports.iter().find(|r| r.cluster == *cluster)?;
                    Some((cluster.clone(), set_members::failure_text(report)?))
                })
                .collect(),
            actions: causes
                .iter()
                .filter_map(|(cluster, cause)| Some((cluster.clone(), cause.action()?)))
                .collect(),
            causes: causes.into_iter().collect(),
            // Known with the members' kinds, by the caller.
            unconfirmed: HashSet::new(),
            waits: run
                .members
                .iter()
                .filter_map(|m| {
                    let wait = model.sign_in_waits_for(m.context())?;
                    Some((m.context().to_owned(), wait))
                })
                .collect(),
            sign_in: Some(self.member_sign_in(run, cx)),
        }
    }

    /// Connects a failed member of the open set again now, as the set admitted it. The core
    /// refuses one that changed since; why shows in the set's error.
    fn retry_set_member(
        &mut self,
        action: &RetrySetMember,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(member) = self.sets.member(&action.cluster) else {
            return;
        };
        let model = self.model.read(cx);
        let shown = || model.keep_watching(&action.cluster)?.definition;
        let definition = action.definition.or_else(shown);
        let asked = model.core().retry_member(member, definition);
        #[cfg(test)]
        self.sets.retried.push((action.cluster.clone(), definition));
        self.sets.error = None;
        self.show_member_error(asked, cx);
        cx.notify();
    }

    /// Shows why the core refused what a click `asked` of a member, if it does.
    fn show_member_error(
        &self,
        asked: impl Future<Output = Result<(), String>> + 'static,
        cx: &mut Context<Self>,
    ) {
        cx.spawn(async move |ws, cx| {
            if let Err(why) = asked.await {
                let _ = ws.update(cx, |ws, cx| {
                    ws.sets.error = Some(why);
                    cx.notify();
                });
            }
        })
        .detach();
    }

    /// For a click on a signed-out member's Sign in alone ([`MemberSignIn`]): runs its sign-in
    /// once, now, for the member as the set admitted it and the definitions its control was
    /// drawn with. The core refuses it if any of them changed since; why shows in the set's
    /// error. Its rows come back with the member's next status.
    pub(in super::super) fn sign_in_set_member(
        &mut self,
        target: SignInTarget,
        cx: &mut Context<Self>,
    ) {
        let in_set = self.sets.running.as_ref().is_some_and(|run| {
            run.members
                .iter()
                .any(|m| m.context() == target.member.context())
        });
        if !in_set {
            return;
        }
        let asked = self.model.read(cx).core().sign_in_member(
            &target.member,
            target.definition,
            target.shown,
            SignInClick::now(),
        );
        self.sets.error = None;
        self.show_member_error(asked, cx);
        cx.notify();
    }

    pub(super) fn set_row_refusal(&self, cluster: &str, cx: &App) -> Option<String> {
        let names = self.cluster_names(cx);
        let shown = names.exact(cluster);
        let run = self.sets.running.as_ref()?;
        let Some(member) = run.members.iter().find(|m| m.context() == cluster) else {
            return Some(format!("{shown} is not in this set"));
        };
        if run.disconnected.contains(cluster) {
            return Some(format!("{shown} was disconnected. Open the set again."));
        }
        if run.changed.contains(cluster) {
            return Some(format!(
                "{shown} changed since this set opened. Open the set again."
            ));
        }
        let report = run.reports.iter().find(|r| r.cluster == cluster);
        let summary = self.cluster_summary(cluster, cx);
        member_refusal(member.pin(), summary, report, &shown).or_else(|| {
            // The core's published state: never behind what the gate decides.
            summary
                .is_some_and(|c| self.model.read(cx).sessions_paused(c))
                .then(|| paused_text(&shown))
        })
    }

    /// Why `member`, admitted from Home rather than from a cluster set, can't be acted on now:
    /// its own cluster's checks ([`Self::sessions_blocked`] without a set's row), then the
    /// cluster's own causes a set row also refuses for (removed, provisional, moved off its pin,
    /// paused, signed out), never what an open set says of its member.
    pub(in crate::ui) fn home_member_blocked(
        &self,
        member: &AdmittedMember,
        cx: &App,
    ) -> Option<String> {
        let cluster = member.context();
        self.cluster_sessions_blocked(cluster, cx).or_else(|| {
            let shown = self.cluster_names(cx).exact(cluster);
            let summary = self.cluster_summary(cluster, cx);
            // What the core reports of the cluster's own connection, if it runs in a set.
            let report = self
                .sets
                .running
                .as_ref()
                .and_then(|run| run.reports.iter().find(|r| r.cluster == cluster));
            member_refusal(member.pin(), summary, report, &shown).or_else(|| {
                // A review waits for its connection, and whose that is was not asked.
                summary
                    .is_some_and(|c| matches!(c.state, flint_core::ConnectionState::Connecting))
                    .then(|| format!("{shown} is still connecting"))
            })
        })
    }

    /// Every member of the open set, as admitted, with why a row of it cannot be acted on now, if
    /// so; `None` when no set is open. What a fleet action plans from.
    /// Which cluster set is open: what a fleet run started from it holds, to tell later whether
    /// the same set is still the open one.
    pub(in crate::ui) fn open_set_identity(&self) -> Option<OpenSet> {
        let run = self.sets.running.as_ref()?;
        let mut members: Vec<ClusterId> =
            run.members.iter().map(|m| m.context().to_owned()).collect();
        members.sort_unstable();
        Some(OpenSet {
            set_id: run.set_id.clone(),
            members,
            label: run.label.clone(),
        })
    }

    pub(in crate::ui) fn set_members_to_act_on(
        &self,
        cx: &App,
    ) -> Option<Vec<(AdmittedMember, Option<String>)>> {
        let run = self.sets.running.as_ref()?;
        Some(
            run.members
                .iter()
                .map(|member| {
                    let why = self.set_row_refusal(member.context(), cx);
                    (member.clone(), why)
                })
                .collect(),
        )
    }

    /// Why `cluster` may be read but not written now: the core refuses writes on its definition
    /// while a kubeconfig file can't be read. Only says what the core decides.
    pub(in crate::ui) fn writes_paused_why(&self, cluster: &str, cx: &App) -> Option<String> {
        let summary = self.cluster_summary(cluster, cx)?;
        self.model
            .read(cx)
            .writes_paused(summary)
            .then(|| writes_paused_reason(&self.cluster_names(cx).exact(cluster)))
    }

    /// The member a new session on `cluster` is bound to while a set has it, or why none may
    /// open. Outside a set, or for another cluster, sessions follow the context as usual.
    pub(super) fn session_member(
        &self,
        cluster: &str,
        cx: &App,
    ) -> Result<Option<AdmittedMember>, String> {
        let Some(member) = self.sets.member(cluster) else {
            return Ok(None);
        };
        match self.set_row_refusal(cluster, cx) {
            Some(why) => Err(why),
            None => Ok(Some(member.clone())),
        }
    }

    /// The core a session for `member` launches through: bound to it, so the launch itself
    /// refuses a context that is no longer the definition admitted.
    pub(super) fn session_core(
        &self,
        member: Option<&AdmittedMember>,
        cx: &App,
    ) -> flint_core::CoreHandle {
        let core = self.model.read(cx).core();
        member.map_or_else(|| core.clone(), |member| core.bound_to(member.clone()))
    }

    /// Discards the rows of members that no longer show their admitted server.
    fn sweep_set_members(&mut self, cx: &mut Context<Self>) {
        let Some(run) = &self.sets.running else {
            return;
        };
        let names = self.cluster_names(cx);
        let left: Vec<(ClusterId, String)> = run
            .members
            .iter()
            .filter(|m| !run.changed.contains(m.context()))
            .filter_map(|m| {
                let summary = self.cluster_summary(m.context(), cx);
                let on_pin = summary.is_some_and(|c| {
                    m.same_endpoint(c)
                        && c.info
                            .server
                            .as_deref()
                            .is_some_and(|server| m.pin().matches(m.context(), server))
                });
                if on_pin {
                    return None;
                }
                let shown = names.exact(m.context());
                let why = member_refusal(m.pin(), summary, None, &shown).unwrap_or_else(|| {
                    format!("{shown} changed since this set opened. Open the set again.")
                });
                Some((m.context().to_owned(), why))
            })
            .collect();
        for (cluster, why) in left {
            self.discard_member(&cluster, why, cx);
        }
    }

    /// Closes the open row if its cluster can no longer be acted on, saying why. The write gate
    /// refuses such a change anyway; this keeps the actions from being offered.
    pub(super) fn check_set_row(&mut self, cx: &mut Context<Self>) {
        if !self.sets.is_open() {
            // A large set's dashboard stands over Home with no set running.
            self.refresh_set_dashboard(cx);
            return;
        }
        self.sweep_set_members(cx);
        self.refresh_set_usage(cx);
        self.refresh_set_dashboard(cx);
        self.refresh_set_external_secrets(cx);
        let Some(detail) = &self.detail else {
            return;
        };
        // An unapplied edit stays on show: the write gate refuses it while the member is changed.
        if detail.read(cx).has_unapplied_edit(cx) {
            return;
        }
        let cluster = detail.read(cx).object().cluster.clone();
        if let Some(why) = self.set_row_refusal(&cluster, cx) {
            self.close_set_detail(cx);
            self.refuse(why, cx);
        }
    }

    fn close_set_detail(&mut self, cx: &mut Context<Self>) {
        // The write gate refuses what can no longer be sent; the text stays.
        if self.unapplied_edit(cx).is_some() {
            return;
        }
        self.detail = None;
        self._detail_subscriptions.clear();
        if let Some(run) = &self.sets.running {
            run.list.update(cx, |list, cx| list.clear_selection(cx));
        }
    }

    fn on_combined_event(
        &mut self,
        list: &Entity<CombinedResourceList>,
        event: &CombinedListEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let CombinedListEvent::MenuPressed = event {
            // The selection that follows keeps the list, which hosts the row's menu, in front.
            self.menu_row_pending = true;
            return;
        }
        if let CombinedListEvent::SelectedGone(id) = event {
            // Only the pane open on that very object: the selection may have moved since.
            if let Some(detail) = &self.detail {
                detail.update(cx, |detail, cx| {
                    let shown = detail.object();
                    if shown.cluster.as_str() == &*id.cluster && *shown.uid == *id.uid {
                        detail.mark_gone(cx);
                    }
                });
            }
            return;
        }
        if let CombinedListEvent::WidthsChanged { set, kind, widths } = event {
            let save = self
                .ui_state
                .remember_set_widths(set, kind.as_str(), widths.clone());
            self.persist(save, cx);
            return;
        }
        let revision_hidden = matches!(event, CombinedListEvent::OldRevisionHidden);
        let cleared = revision_hidden || matches!(event, CombinedListEvent::Selected(None));
        if cleared && self.unapplied_edit(cx).is_some() {
            // A row that left the list has nothing to undo: its edit simply stays on show.
            if list.update(cx, |list, cx| list.undo_selection(cx)) {
                let list = list.clone();
                self.asks_before_leaving(window, cx, move |_, _, cx| {
                    list.update(cx, |list, cx| list.clear_selection(cx));
                });
            }
            return;
        }
        if cleared {
            let detail_focused = self
                .detail
                .as_ref()
                .is_some_and(|detail| detail.read(cx).focus_handle().contains_focused(window, cx));
            self.clear_action_error(cx);
            self.detail = None;
            self._detail_subscriptions.clear();
            // The pane that watched a confirmation's object is gone with its row.
            self.close_changed_confirmations(window, cx);
            let focus = list.read(cx).focus_handle().clone();
            if !revision_hidden || detail_focused || focus.is_focused(window) {
                window.focus(&focus, cx);
            }
            release_unfocused_input(window, cx);
            cx.notify();
            return;
        }
        // Only the very row asked for, by cluster and uid: the selection may have moved since.
        if let CombinedListEvent::Reopened(id) = event
            && list.read(cx).selected() != Some(id)
        {
            return;
        }
        let Some(row) = list.read(cx).selected_object() else {
            return;
        };
        if let Some(detail) = self.unapplied_edit(cx) {
            let shown = detail.read(cx).object();
            let same = shown.cluster == row.cluster
                && shown.namespace == row.namespace
                && shown.name == row.name
                && shown.uid == row.uid;
            if !same {
                let wanted = list.read(cx).selected().cloned();
                list.update(cx, |list, cx| list.undo_selection(cx));
                let list = list.clone();
                self.asks_before_leaving(window, cx, move |_, window, cx| {
                    if let Some(wanted) = &wanted {
                        list.update(cx, |list, cx| list.reselect(wanted, window, cx));
                    }
                });
                return;
            }
            // The edited object itself, whatever its label says now or however its member
            // stands: it comes back in front, and the write gate still judges the edit. A
            // right-click keeps the list in front, as it hosts the row's menu.
            self.list_in_front = std::mem::take(&mut self.menu_row_pending);
            release_unfocused_input(window, cx);
            cx.notify();
            return;
        }
        if let Some(why) = self.set_row_refusal(&row.cluster, cx) {
            self.close_set_detail(cx);
            self.refuse(why, cx);
            return;
        }
        let Some(run) = &self.sets.running else {
            return;
        };
        let Some(member) = run
            .members
            .iter()
            .find(|m| m.context() == row.cluster)
            .cloned()
        else {
            return;
        };
        let object = ObjectRef {
            cluster: row.cluster,
            kind: run.kind.clone(),
            kind_label: run.kind_label.clone(),
            namespace: row.namespace,
            name: row.name,
            uid: row.uid,
        };
        if let Some(why) = self.replacement(&object, cx) {
            list.update(cx, |list, cx| list.clear_selection(cx));
            self.refuse_after_clearing(why, window, cx);
            return;
        }
        if self
            .detail
            .as_ref()
            .is_some_and(|d| *d.read(cx).object() == object)
        {
            // Asked for again: a narrow window brings it back in front of the list, unless a
            // right-click asked, whose menu the list hosts.
            self.list_in_front = std::mem::take(&mut self.menu_row_pending);
            release_unfocused_input(window, cx);
            cx.notify();
            return;
        }
        let tab = self
            .detail
            .as_ref()
            .map_or(DetailTab::Overview, |d| d.read(cx).tab());
        self.clear_action_error(cx);
        let shown = self.cluster_names(cx).exact(member.context());
        let server = member.server().to_owned();
        let fingerprint = member.fingerprint();
        // Every read this view makes is bound to the member, in the core.
        let core = self.model.read(cx).core().bound_to(member);
        let guards = crate::ui::write_binding::ConnectionGuards::new(&self.model);
        let detail = cx.new(|cx| {
            let mut view = DetailView::new(core, object, tab, window, cx);
            view.set_row_cluster(shown, server, cx);
            view.set_read_fingerprint(fingerprint);
            view.set_connection_guards(guards);
            view
        });
        let on_change = Self::close_confirmations_on_change(&detail, window, cx);
        self._detail_subscriptions = vec![
            on_change,
            cx.subscribe_in(
                &detail,
                window,
                move |this, _, event, window, cx| match event {
                    DetailEvent::Close => this.close_detail(window, cx),
                    DetailEvent::OpenLogs(request, focus) => {
                        let focus = takes_focus(focus, window, cx);
                        this.open_logs(request.clone(), focus, window, cx)
                    }
                    DetailEvent::OpenShell(request, focus) => {
                        let focus = takes_focus(focus, window, cx);
                        this.open_shell(request.clone(), focus, window, cx)
                    }
                    DetailEvent::WaitEnded(opened, focus) => {
                        this.open_after_wait(opened, focus, window, cx)
                    }
                    DetailEvent::Refused(why) => this.refuse(why.clone(), cx),
                    DetailEvent::ConfirmWrite(review, reviewed_on) => {
                        this.confirm_detail_write(review, reviewed_on.clone(), window, cx)
                    }
                },
            ),
        ];
        list.update(cx, |list, _| list.track_revision_detail(&detail));
        self.detail = Some(detail);
        // A right-click keeps the list in front: it hosts the row's menu.
        self.list_in_front = std::mem::take(&mut self.menu_row_pending);
        release_unfocused_input(window, cx);
        self.tell_detail_sessions_blocked(cx);
        cx.notify();
    }

    fn close_set(&mut self, _: &CloseClusterSet, window: &mut Window, cx: &mut Context<Self>) {
        self.close_set_confirmed(&Confirmed::none(), None, window, cx);
    }

    /// Close Set, again after `confirmed` was: every question asks again, but only a forward
    /// the forwards question did not name asks that one again.
    fn close_set_confirmed(
        &mut self,
        confirmed: &Confirmed,
        reopen_on_home: Option<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        // A saved set that grew past the combined list limit now opens on Home.
        // Recheck its identity and size after each question.
        let mut name = None;
        if let Some(id) = &reopen_on_home {
            if self.sets.running_id() != Some(id) {
                return;
            }
            let Some(set) = self
                .sets
                .saved
                .iter()
                .find(|set| &set.id == id && set.members.len() > MAX_OPEN_TOGETHER_MEMBERS)
            else {
                return;
            };
            name = Some(set.name.clone());
        }
        let again = reopen_on_home.clone();
        if self.asks_before_leaving(window, cx, move |ws, window, cx| {
            ws.close_set_confirmed(&Confirmed::none(), again.clone(), window, cx)
        }) {
            return;
        }
        let again = reopen_on_home.clone();
        let asked = self.with_confirmed(confirmed, |ws| {
            ws.asks_before_leaving_set(window, cx, move |ws, window, cx| {
                ws.close_set_confirmed(&Confirmed::none(), again.clone(), window, cx)
            })
        });
        if asked {
            return;
        }
        let mv = self.leave_set_move();
        if self.asks_before_ending_forwards(
            &mv,
            &LEAVE_SET_QUESTION,
            confirmed,
            window,
            cx,
            move |ws, confirmed, window, cx| {
                ws.close_set_confirmed(confirmed, reopen_on_home.clone(), window, cx)
            },
        ) {
            return;
        }
        self.expect_forward_ends(&mv, cx);
        self.close_set_now(window, cx);
        if let Some(name) = name {
            self.open_home_set(name, window, cx);
        }
    }

    /// Close Set, once its questions are answered.
    fn close_set_now(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.navigated(cx);
        self.close_list(cx);
        let focus = self.focus.clone();
        window.focus(&focus, cx);
        release_unfocused_input(window, cx);
        // Back to what the active cluster shows: its last kind, or its overview.
        self.sync(window, cx);
        cx.notify();
    }

    /// Stops the running set, if one is open. Called wherever the list closes.
    pub(super) fn leave_set(&mut self, cx: &mut Context<Self>) {
        self.sets.opening = None;
        if let Some(run) = self.sets.running.take() {
            if run.dashboard.is_some() {
                self.nav.update(cx, |nav, cx| nav.set_overview(false, cx));
            }
            if run.external_secrets.is_some() {
                self.nav
                    .update(cx, |nav, cx| nav.set_external_secrets_open(false, cx));
            }
            // Through the same queue as admissions, so it can't overtake a later one.
            drop(self.model.read(cx).core().admit_running_set(Vec::new()));
        }
        self.refresh_set_kinds(cx);
    }

    /// Whether the set's row detail is shown alone, in front of the combined list (a narrow
    /// window), as `render_set_view` draws it.
    pub(super) fn set_detail_alone(&self) -> bool {
        self.detail.is_some() && self.narrow && !self.list_in_front
    }

    /// The pane the running set's view shows in its body, in Tab order: its dashboard, its
    /// External Secrets screen, its list, or the member block that stands in for them.
    pub(super) fn set_body_pane(&self, cx: &App) -> Option<(Pane, FocusHandle)> {
        let run = self.sets.running.as_ref()?;
        Some(if self.set_empty_state(run, cx).is_some() {
            (Pane::List, self.set_members_focus.clone())
        } else if let Some(dashboard) = &run.dashboard {
            (Pane::Overview, dashboard.read(cx).focus_handle(cx))
        } else if let Some(screen) = &run.external_secrets {
            (Pane::List, screen.read(cx).focus_handle(cx))
        } else {
            (Pane::List, run.list.read(cx).focus_handle().clone())
        })
    }

    /// [`Focus::List`] while the running set's combined list itself has focus.
    #[cfg(any(test, feature = "automation"))]
    pub(super) fn set_list_focus(&self, window: &Window, cx: &App) -> Option<Focus> {
        let run = self.sets.running.as_ref()?;
        run.list
            .read(cx)
            .focus_handle()
            .is_focused(window)
            .then_some(Focus::List)
    }

    /// The running set's main area: the combined list beside the selected row's detail (unless a
    /// right-click's open menu hides the detail it opened), or the detail alone in a narrow
    /// window.
    pub(super) fn render_set_view(
        &self,
        window_width: f32,
        window: &Window,
        theme: &Theme,
        cx: &Context<Self>,
    ) -> Option<AnyElement> {
        let run = self.sets.running.as_ref()?;
        let shown = self
            .detail
            .clone()
            .filter(|_| !self.narrow || !self.list_in_front);
        let body = match shown {
            _ if run.dashboard.is_some() => div()
                .flex_1()
                .min_h_0()
                .children(run.dashboard.clone())
                .into_any_element(),
            _ if run.external_secrets.is_some() => div()
                .flex_1()
                .min_h_0()
                .children(run.external_secrets.clone())
                .into_any_element(),
            Some(detail) if self.narrow => div()
                .flex_1()
                .min_h_0()
                .relative()
                .child(detail)
                .children(self.detail_tag_strip(theme, cx))
                .into_any_element(),
            detail => h_flex()
                .flex_1()
                .min_h_0()
                .child(div().flex_1().min_w_0().h_full().child(run.list.clone()))
                .when_some(
                    detail.filter(|_| !self.detail_hidden_by_menu(cx)),
                    |el, detail| {
                        el.child(
                            div()
                                .w(px(self.detail_width(window_width, cx)))
                                .h_full()
                                .flex_none()
                                .relative()
                                .border_l_1()
                                .border_color(theme.border)
                                .child(detail)
                                .children(self.detail_tag_strip(theme, cx)),
                        )
                    },
                )
                .into_any_element(),
        };
        // No member can show rows: the member block replaces the chips, the empty list and notes.
        let body = self.set_empty_state(run, cx).map_or(body, |lines| {
            let sign_in = self.member_sign_in(run, cx);
            self.render_empty_members(lines, &sign_in, theme)
        });
        Some(
            v_flex()
                .id("cluster-set-view")
                .flex_1()
                .min_w_0()
                .h_full()
                .child(self.render_set_header(
                    &run.label,
                    if run.dashboard.is_some() {
                        "Overview"
                    } else if run.external_secrets.is_some() {
                        super::EXTERNAL_SECRETS
                    } else {
                        &run.kind_label
                    },
                    window_width,
                    theme,
                    cx,
                ))
                .child(self.render_set_bar(run, theme, cx))
                .children(self.question_strip(window, cx))
                .child(body)
                .test_support()
                .into_any_element(),
        )
    }

    /// What the set's bar says about `context`, when something is wrong with it.
    #[cfg(any(test, feature = "automation"))]
    fn set_member_note(&self, run: &RunningSet, context: &str, cx: &App) -> Option<String> {
        if run.disconnected.contains(context) {
            return Some("Disconnected".to_owned());
        }
        if run.changed.contains(context) {
            return Some("Changed".to_owned());
        }
        let summary = self.cluster_summary(context, cx);
        member_note(
            run.reports.iter().find(|r| r.cluster == context),
            summary.is_some_and(|c| self.model.read(cx).sessions_paused(c)),
            self.writes_paused_why(context, cx).is_some(),
        )
    }

    /// What keeps `context` from showing rows, if anything: the cause of a refused row, or a
    /// connection that failed.
    pub(super) fn set_member_cause(
        &self,
        run: &RunningSet,
        context: &str,
        cx: &App,
    ) -> Option<MemberCause> {
        let member = run.members.iter().find(|m| m.context() == context)?;
        if run.disconnected.contains(context) {
            return Some(MemberCause::Disconnected);
        }
        if run.changed.contains(context) {
            return Some(MemberCause::Changed);
        }
        let report = run.reports.iter().find(|r| r.cluster == context);
        let summary = self.cluster_summary(context, cx);
        refusal_cause(member.pin(), summary, report)
            .or_else(|| {
                summary
                    .is_some_and(|c| self.model.read(cx).sessions_paused(c))
                    .then_some(MemberCause::Paused)
            })
            .or_else(|| failed_cause(report, self.cluster.as_deref() == Some(context)))
    }

    /// The members whose sign-in is what keeps them from showing rows.
    #[cfg(test)]
    pub(super) fn signed_out_members(&self, run: &RunningSet, cx: &App) -> HashSet<ClusterId> {
        self.members_with(run, MemberCause::SignIn, cx)
    }

    /// The members `cause` keeps from showing rows.
    fn members_with(&self, run: &RunningSet, cause: MemberCause, cx: &App) -> HashSet<ClusterId> {
        run.members
            .iter()
            .map(|m| m.context())
            .filter(|c| self.set_member_cause(run, c, cx) == Some(cause))
            .map(str::to_owned)
            .collect()
    }

    /// One row per member with its cause, while no member can show rows. `None` otherwise, and
    /// while the set shows its dashboard, a row or any rows.
    pub(super) fn set_empty_state(&self, run: &RunningSet, cx: &App) -> Option<Vec<MemberLine>> {
        // An open row (an unapplied edit stays on show) or rows a surviving watch still supplies
        // keep the list: the block only stands in for a list with nothing to show.
        if run.covers_list() || self.detail.is_some() {
            return None;
        }
        let names = self.cluster_names(cx);
        let members: set_members::MemberCauses = run
            .members
            .iter()
            .map(|m| {
                let context = m.context();
                let cause = self.set_member_cause(run, context, cx);
                (context.to_owned(), names.exact(context), cause)
            })
            .collect();
        // A pause stops nothing already running: a paused member's watch may still fill rows.
        let paused_rows = run.snapshots.iter().any(|snapshot| {
            !snapshot.rows.is_empty()
                && members.iter().any(|(context, _, cause)| {
                    *context == snapshot.cluster && *cause == Some(MemberCause::Paused)
                })
        });
        if paused_rows {
            return None;
        }
        set_members::empty_state(members)
    }

    /// The empty-state block: each member by its full name, why it shows nothing, and what to do.
    fn render_empty_members(
        &self,
        lines: Vec<MemberLine>,
        sign_in: &MemberSignIn,
        theme: &Theme,
    ) -> AnyElement {
        let block = link_focus_then(v_flex(), &self.set_members_focus, Rc::new(|_, _| {}))
            .id("set-members-empty")
            .track_focus(&self.set_members_focus)
            .flex_1()
            .min_h_0()
            .items_center()
            .justify_center()
            .gap_2()
            .p_4()
            .text_sm()
            .children(lines.into_iter().map(
                |MemberLine {
                     cluster,
                     shown,
                     cause,
                 }| {
                    let line = cause.line();
                    h_flex()
                        .id(SharedString::from(format!("set-member-empty-{cluster}")))
                        .gap_3()
                        .items_center()
                        .aria_label(format!("{shown}: {line}"))
                        .child(div().font_weight(FontWeight::SEMIBOLD).child(shown))
                        .child(div().text_color(theme.muted_foreground).child(line))
                        .children(cause.action().map(|action| {
                            let id = SharedString::from(format!("set-member-action-{cluster}"));
                            match action {
                                MemberAction::SignIn => Button::new(id)
                                    .xsmall()
                                    .outline()
                                    .label(sign_in.label(&cluster))
                                    // not-an-action: the click is the consent for one sign-in run.
                                    .on_click(sign_in.on_click(&cluster)),
                                MemberAction::Retry => {
                                    super::theme::retry_button(id, sign_in.retry(&cluster))
                                }
                                MemberAction::Connect => Button::new(id)
                                    .xsmall()
                                    .outline()
                                    .label(action.label())
                                    .on_click(registry::on_click(RetryConnection)),
                                MemberAction::Select => Button::new(id)
                                    .xsmall()
                                    .outline()
                                    .label(action.label())
                                    .on_click(registry::on_click(SelectCluster {
                                        cluster: cluster.clone(),
                                    })),
                            }
                        }))
                        .test_support()
                },
            ))
            .test_support();
        v_flex()
            .flex_1()
            .min_h_0()
            .relative()
            .child(block)
            // The pane's focus ring, for Tab.
            .when(self.sets.members_focused, |el| {
                el.child(
                    super::theme::pane_focus_ring(theme)
                        .id("set-members-focus-ring")
                        .test_support(),
                )
            })
            .into_any_element()
    }

    /// Notes whether the member block has focus, for its ring: the set view is drawn without the
    /// window.
    pub(super) fn follow_set_focus(&mut self, window: &Window) {
        self.sets.members_focused = self.set_members_focus.is_focused(window);
    }

    /// The sidebar's choice, the saved sets and the running set, as data.
    #[cfg(any(test, feature = "automation"))]
    pub(super) fn sets_view_state(&self, cx: &App) -> ClusterSetsState {
        let sets = &self.sets;
        let open = sets.running.as_ref().map(|run| {
            let list = run.list.read(cx);
            let shown = list.shown.list.members();
            OpenSetState {
                label: run.label.clone(),
                members: run
                    .members
                    .iter()
                    .map(|member| {
                        let cluster = member.context();
                        SetMemberState {
                            cluster: cluster.to_owned(),
                            note: self.set_member_note(run, cluster, cx),
                            watch: self.set_member_watch(run, member, cx),
                            tag: shown
                                .iter()
                                .find(|m| m.cluster() == cluster)
                                .and_then(|m| m.tag()),
                        }
                    })
                    .collect(),
                groups: list
                    .view
                    .groups()
                    .iter()
                    .map(|group| SetGroupState {
                        cluster: shown[group.member].cluster().to_owned(),
                        count: group.count,
                        collapsed: group.collapsed,
                    })
                    .collect(),
                left_out: run.left_out.iter().map(|m| m.context.clone()).collect(),
                namespaces: list.namespaces().to_vec(),
                namespace_button: self
                    .set_namespace_filter_shown(cx)
                    .then(|| super::namespace_summary(list.namespaces())),
                watch_note: run.watch_note.as_ref().map(|note| note.text.clone()),
                list: list.view_state(),
                dashboard: run
                    .dashboard
                    .as_ref()
                    .map(|view| view.read(cx).view_state()),
                external_secrets: self
                    .set_external_secrets()
                    .map(|view| view.read(cx).view_state(cx)),
            }
        });
        ClusterSetsState {
            picking: sets.picking,
            picked: sets.picked.iter().map(|p| p.context.clone()).collect(),
            saved: sets.saved.iter().map(|s| s.name.clone()).collect(),
            editing: sets.editing.as_ref().and_then(|editing| {
                let set = sets.saved.iter().find(|s| s.id == editing.id)?;
                Some(set.name.clone())
            }),
            error: sets.error.clone(),
            open,
        }
    }

    /// The set's name, the members left out of it, and its buttons.
    fn render_set_bar(&self, run: &RunningSet, theme: &Theme, cx: &App) -> impl IntoElement {
        let names = self.cluster_names(cx);
        // The bar is the set view's top edge, so it drags the window like a title bar.
        super::theme::moves_window(h_flex())
            .flex_none()
            .flex_wrap()
            .gap_2()
            .px_3()
            .py_1()
            .text_xs()
            .border_b_1()
            .border_color(theme.border)
            .child(
                div()
                    .font_weight(FontWeight::SEMIBOLD)
                    .child(run.label.clone()),
            )
            .children(
                run.left_out
                    .iter()
                    .map(|LeftOutMember { context, reason }| {
                        let text =
                            format!("{}: {}, left out", names.exact(context), reason.label());
                        div()
                            .id(SharedString::from(format!("set-member-{context}")))
                            .aria_label(text.clone())
                            .text_color(theme.warning)
                            .child(text)
                            .test_support()
                    }),
            )
            // One chip per member, so one member's words don't run into the next's.
            .children(run.members.iter().map(|member| {
                let context = member.context();
                let name = names.exact(context);
                let state = self.set_member_watch(run, member, cx);
                h_flex()
                    .id(SharedString::from(format!("set-member-watch-{context}")))
                    .aria_label(format!("{name}: {state}"))
                    .gap_1()
                    .px_1p5()
                    .border_1()
                    .border_color(theme.border)
                    .rounded(theme.radius)
                    .child(
                        div()
                            .text_color(theme.muted_foreground)
                            .child(format!("{name}:")),
                    )
                    .child(div().text_color(theme.foreground).child(state))
                    .test_support()
            }))
            .child(div().flex_1())
            .children(self.render_set_edit(run, theme))
            .children(self.set_close_note(run, cx).map(|note| {
                div()
                    .id("set-close-note")
                    .aria_label(note.clone())
                    .text_color(theme.muted_foreground)
                    .child(note)
                    .test_support()
            }))
            .when(set_watch::offered(&self.set_watch_plan(run, cx)), |el| {
                el.child(
                    Button::new("watch-cluster-set")
                        .xsmall()
                        .outline()
                        .label("Watch Set")
                        .tooltip(
                            "Keep watching every member in the background. Each keeps its own \
                             sign-in consent: a member whose sign-in runs a command without it \
                             is skipped.",
                        )
                        .on_click(registry::on_click(WatchClusterSet)),
                )
            })
            .when(run.set_id.is_none() && !self.sets.picking, |el| {
                let typed = self.sets.bar_name_input.read(cx).value().trim().to_string();
                el.child(
                    div()
                        .w(px(140.))
                        .child(Input::new(&self.sets.bar_name_input).xsmall()),
                )
                .child(
                    Button::new("save-open-set")
                        .xsmall()
                        .outline()
                        .disabled(typed.is_empty())
                        .label("Save Set")
                        .on_click(registry::on_click(SaveClusterSet { name: typed })),
                )
            })
            .child(if run.covers_list() {
                Button::new("show-set-list")
                    .xsmall()
                    .ghost()
                    .label("Show List")
                    .on_click(registry::on_click(ShowClusterSetList))
            } else {
                Button::new("open-set-dashboard")
                    .xsmall()
                    .ghost()
                    .label("Dashboard")
                    .on_click(registry::on_click(OpenClusterSetDashboard))
            })
            .child(
                Button::new("close-cluster-set")
                    .xsmall()
                    .ghost()
                    .label("Close Set")
                    .on_click(registry::on_click(CloseClusterSet)),
            )
            .when_some(
                run.watch_note.as_ref().map(|note| note.text.clone()),
                |el, note| {
                    el.child(
                        div()
                            .id("set-watch-note")
                            .w_full()
                            .aria_label(note.clone())
                            .child(note)
                            .test_support(),
                    )
                },
            )
    }

    /// A cluster row's checkbox, while choosing clusters.
    pub(super) fn render_pick_box(&self, cluster: &str) -> Option<impl IntoElement> {
        self.sets.picking.then(|| {
            div()
                .key_context(registry::SIDEBAR_BUTTON)
                .flex_none()
                .child(
                    Checkbox::new(SharedString::from(format!("pick-{cluster}")))
                        .checked(self.sets.is_picked(cluster))
                        .on_click(registry::on_click_contained(TogglePickedCluster {
                            cluster: cluster.to_owned(),
                        })),
                )
        })
    }

    /// The sidebar's foot: cluster sets and the controls for choosing clusters.
    pub(super) fn render_sets_panel(
        &self,
        open_count: Option<usize>,
        theme: &Theme,
        cx: &App,
    ) -> impl IntoElement {
        let sets = &self.sets;
        let open_id = sets.running.as_ref().and_then(|run| run.set_id.as_deref());
        let count = sets.picked.len();
        let can_save = sets.can_save();
        let typed = sets.name_input.read(cx).value().trim().to_string();
        v_flex()
            .id("cluster-sets")
            .key_context(registry::SIDEBAR_BUTTON)
            .flex_none()
            .gap_1()
            .px_2()
            .py_1p5()
            .border_t_1()
            .border_color(theme.sidebar_border)
            .text_xs()
            .when(!sets.saved.is_empty(), |el| {
                el.child(
                    div()
                        .id("saved-sets-heading")
                        .px_1()
                        .text_xs()
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(theme.muted_foreground)
                        .aria_label("Saved Sets")
                        .child("SAVED SETS")
                        .test_support(),
                )
            })
            .children(sets.saved.iter().map(|set| {
                let name = set.name.clone();
                let count = open_count
                    .filter(|_| open_id == Some(set.id.as_str()))
                    .unwrap_or(set.members.len());
                let open = self
                    .sets
                    .running
                    .as_ref()
                    .is_some_and(|run| run.set_id.as_deref() == Some(set.id.as_str()));
                div()
                    .id(SharedString::from(format!("set-menu-{name}")))
                    .w_full()
                    .child(
                        Button::new(SharedString::from(format!("open-set-{name}")))
                            .xsmall()
                            .outline()
                            .w_full()
                            .justify_start()
                            .icon(Icon::new(if open {
                                IconName::Check
                            } else {
                                IconName::Folder
                            }))
                            .label(name.clone())
                            .accessibility_label(format!("{name} ({count})"))
                            .child(div().flex_none().child(format!("({count})")))
                            .selected(open)
                            .on_click(registry::on_click(OpenClusterSet { name: name.clone() })),
                    )
                    .context_menu(move |menu, _, _| {
                        menu.item(PopupMenuItem::new("Edit Members").on_click(registry::on_click(
                            EditClusterSet { name: name.clone() },
                        )))
                        .item(PopupMenuItem::new("Rename\u{2026}").on_click(
                            registry::on_click(RenameClusterSet { name: name.clone() }),
                        ))
                        .item(PopupMenuItem::new("Delete\u{2026}").on_click(
                            registry::on_click(DeleteClusterSet { name: name.clone() }),
                        ))
                    })
            }))
            .when_some(open_count.filter(|_| open_id.is_none()), |el, count| {
                let label = format!("Open set ({count})");
                el.child(
                    div()
                        .id("open-unsaved-set")
                        .aria_label(label.clone())
                        .text_center()
                        .child(label)
                        .test_support(),
                )
            })
            .children(self.render_set_editor(theme, cx))
            .when(sets.editing.is_none(), |el| {
                el.child(
                    Button::new("toggle-cluster-picking")
                        .xsmall()
                        .outline()
                        .w_full()
                        .icon(Icon::new(if sets.picking {
                            IconName::Close
                        } else {
                            IconName::Plus
                        }))
                        .label(if sets.picking {
                            "Cancel"
                        } else {
                            "New Cluster Set"
                        })
                        .tooltip(if sets.picking {
                            "Stop choosing clusters for a set"
                        } else {
                            "Choose clusters to open together or save as a set"
                        })
                        .on_click(registry::on_click(ToggleClusterPicking)),
                )
            })
            .when(sets.picking && sets.editing.is_none(), |el| {
                el.child(
                    div()
                        .id("picked-count")
                        .text_color(theme.muted_foreground)
                        .child(format!(
                            "{count} of {MIN_CLUSTER_SET_MEMBERS} to {MAX_CLUSTER_SET_MEMBERS} chosen"
                        ))
                        .test_support(),
                )
                .when(count > MAX_OPEN_TOGETHER_MEMBERS, |el| {
                    el.child(format!("Open Together accepts at most {MAX_OPEN_TOGETHER_MEMBERS} clusters."))
                })
                .child(
                    Button::new("open-picked-clusters")
                        .xsmall()
                        .primary()
                        .w_full()
                        .disabled(!can_save || count > MAX_OPEN_TOGETHER_MEMBERS)
                        .label("Open Together")
                        .on_click(registry::on_click(OpenPickedClusters)),
                )
                .child(Input::new(&sets.name_input).xsmall())
                .child(
                    Button::new("save-cluster-set")
                        .xsmall()
                        .outline()
                        .w_full()
                        .disabled(!can_save || typed.is_empty())
                        .label("Save Set")
                        .on_click(registry::on_click(SaveClusterSet { name: typed })),
                )
            })
            .when_some(sets.error.clone(), |el, error| {
                el.child(
                    div()
                        .id("cluster-sets-error")
                        .text_color(theme.danger)
                        .aria_label(error.clone())
                        .child(error)
                        .test_support(),
                )
            })
    }
}

#[path = "workspace_set_dashboard.rs"]
mod dashboard;
#[path = "workspace_set_edit.rs"]
mod edit;
#[path = "workspace_set_external_secrets.rs"]
mod external_secrets;
#[path = "workspace_set_find.rs"]
mod find;
#[path = "workspace_set_kinds.rs"]
mod kinds;
#[path = "workspace_set_usage.rs"]
mod usage;
#[path = "workspace_set_watch.rs"]
mod watch;

#[cfg(test)]
#[path = "workspace_hidden_list_tests.rs"]
mod hidden_list_tests;

#[cfg(test)]
#[path = "workspace_sets_tests.rs"]
mod tests;
