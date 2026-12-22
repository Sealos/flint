//! The context menu of a row: Logs, Previous Logs and Shell on a pod or workload (UP-47), Show Pods
//! on a workload, Logs on a CronJob (of its latest Job), Copy Name, and the resource actions its kind
//! has (UP-53, [`resource_actions`]).
//!
//! On a pod with several containers each entry is a container picker, the default container
//! marked; the keys (⌘L, ⇧⌘L, ⇧⌘E) open the default container at once (see "From rows" in
//! `docs/ARCHITECTURE.md`).
//!
//! Right-clicking a row selects it, as a click does, so the detail pane shows it; the menu's
//! entries are then the detail pane's registered actions ([`OpenLogs`], [`OpenPreviousLogs`],
//! [`OpenShell`], [`OpenContainerShell`]), performed through [`registry::on_click`], so the
//! menu, the keys and the palette take one path. What each entry can do comes from [`row_actions`],
//! which uses the same checks as the actions' guards; an entry that cannot run is disabled,
//! with the reason under it. An entry chosen before the row's object has loaded waits for it
//! (see `detail_actions`).
//!
//! The menu is built a frame after the right-click, usually before the object (or a
//! workload's pods, which opening the menu lists) has arrived. While it is open it is built
//! again whenever what it shows changes, always for the row and connection it was opened on; it
//! closes once another row is shown.
//!
//! The list holds and draws the open menu ([`OpenRowMenu`]) from its root, so the menu outlives
//! a change to the row's size; the workspace hands it the builder ([`row_menu`]) for the kinds
//! that have these actions, so the list stays generic. A single cluster's list and a cluster
//! set's both hold one ([`RowMenuHost`]); a set's row is named by its cluster and uid, and its
//! menu reads the row's member on the connection it was admitted on ([`Workspace::row_pin`]).

// module-tests: row_actions_tests.rs

use std::cell::RefCell;
use std::rc::Rc;

use flint_core::KindId;
use flint_core::handle::ReadPin;
use flint_core::redact::first_line;
use gpui_kit::component::menu::{PopupMenu, PopupMenuItem};
use gpui_kit::component::tooltip::Tooltip;
use gpui_kit::*;

use super::compare;
use super::detail::{
    DetailView, ObjectRef, Opening, PROTECTED_NOTE, SHELL_WITH_COMMAND, ShellPod, Subject,
    log_item, reason, refused, shell_item, shell_label,
};
use super::fleet_plan::FleetChoice;
use super::fleet_view;
use super::list::RowPress;
use super::menu_fit::{
    dismiss_when_shrunk, fit_menu, fit_picker, note_width, picker_item, pod_name_chars,
    wrapped_label,
};
use super::object::PodContainer;
use super::registry::{
    self, CompareObject, CopyRowName, ForwardPort, OpenCompare, OpenContainerLogs,
    OpenContainerShell, OpenJobLogs, OpenLogs, OpenPreviousLogs, OpenShell, OpenShellWithCommand,
    RecordObject, ShowPods, StopRecordingById, UnlockCluster,
};
use super::resource_actions::{self, ResourceAction, has_sessions};
use super::row_menu_cursor::{CursorEntry, MenuCursor};
#[cfg(any(test, feature = "automation"))]
use super::view_state::{MenuEntryState, SubmenuEntryState};
use super::workspace::Workspace;
use super::workspace::recording::{RecordButton, RecordedAt, record_for, recorded_kind};

/// The names of gpui-component's menu actions for the arrow keys (its action types are private).
const SELECT_DOWN: &str = "ui::SelectDown";
const SELECT_UP: &str = "ui::SelectUp";

/// Builds a row's context menu (gpui-component's `context_menu` builder).
pub type RowMenu = Rc<dyn Fn(PopupMenu, &mut Window, &mut Context<PopupMenu>) -> PopupMenu>;

/// A view whose rows have menus. Each names its rows its own way, and shares how menus open,
/// draw and dismiss ([`RowMenus`]).
pub(in crate::ui) trait RowMenuHost: Sized + 'static {
    /// How the list names a row.
    type Row: Clone + 'static;

    fn row_menus(&self) -> &RowMenus<Self::Row>;
    fn row_menus_mut(&mut self) -> &mut RowMenus<Self::Row>;
    /// Whether `row` is the selected row: a menu opens only on it, as its entries act on the
    /// selected row's detail.
    fn is_selected_row(&self, row: &Self::Row) -> bool;
    /// Whether `row` is among the rows shown: a menu whose row left is dismissed.
    fn is_listed_row(&self, row: &Self::Row) -> bool;
    /// Where focus goes when a menu closes, if nothing else had it.
    fn rows_focus(&self) -> &FocusHandle;
    /// The name of the menu's element for `row`: it says whose menu is open (`row-menu-…`), so it
    /// holds the cluster where the list has rows of several.
    fn row_menu_name(row: &Self::Row) -> String;
}

/// A list's row menu: the builder the workspace gives it, and the menu now open. The list holds
/// the open menu, not the row: opening the detail pane narrows the row, which must not close the
/// menu (#496).
pub(in crate::ui) struct RowMenus<R> {
    build: Option<RowMenu>,
    open: Option<OpenRowMenu<R>>,
}

impl<R> Default for RowMenus<R> {
    fn default() -> Self {
        Self {
            build: None,
            open: None,
        }
    }
}

impl<R: Clone + 'static> RowMenus<R> {
    /// Gives each row a context menu built by `build`.
    pub(in crate::ui) fn set_builder(&mut self, build: RowMenu) {
        self.build = Some(build);
    }

    /// Whether rows have a menu.
    pub(in crate::ui) fn has_builder(&self) -> bool {
        self.build.is_some()
    }

    pub(in crate::ui) fn is_open(&self) -> bool {
        self.open.is_some()
    }

    /// The open menu's row.
    pub(in crate::ui) fn open_row(&self) -> Option<&R> {
        self.open.as_ref().map(|open| &open.row)
    }
}

/// Opens the menu of `row` at `position`, replacing one already open. Built after the press has
/// been handled, so the menu sees the row it selected; not at all if the selection did not move
/// there (a question about an unapplied edit is open, or the row was refused), as the menu's
/// actions would be another row's.
pub(in crate::ui) fn show_row_menu<V: RowMenuHost>(
    list: &mut V,
    row: V::Row,
    position: Point<Pixels>,
    window: &mut Window,
    cx: &mut Context<V>,
) {
    let Some(build) = list.row_menus().build.clone() else {
        return;
    };
    show_row_menu_with(list, row, position, build, window, cx);
}

/// Opens a row menu whose builder was chosen for this row.
pub(in crate::ui) fn show_row_menu_with<V: RowMenuHost>(
    list: &mut V,
    row: V::Row,
    position: Point<Pixels>,
    build: RowMenu,
    window: &mut Window,
    cx: &mut Context<V>,
) {
    let replaced = list.row_menus_mut().open.take();
    let back_to = OpenRowMenu::focus_before(replaced, window, cx)
        .unwrap_or_else(|| list.rows_focus().clone());
    cx.defer_in(window, move |list, window, cx| {
        if !list.is_selected_row(&row) {
            return;
        }
        let open = OpenRowMenu::open(&build, row, position, back_to, window, cx);
        list.row_menus_mut().open = Some(open);
        cx.notify();
    });
}

/// Dismisses the open menu, if any, as Escape does; focus goes back unless it moved elsewhere.
pub(in crate::ui) fn dismiss_open_menu<V: RowMenuHost>(list: &V, cx: &mut App) {
    if let Some(open) = &list.row_menus().open {
        open.menu.update(cx, |_, cx| cx.emit(DismissEvent));
    }
}

/// What pressing a row for its menu does: selects the row, then opens the menu on it.
pub(super) fn row_press<V: RowMenuHost>(
    select: impl Fn(&(), &mut Window, &mut App) + 'static,
    row: V::Row,
    list: WeakEntity<V>,
) -> RowPress {
    Rc::new(move |position, window, cx| {
        select(&(), window, cx);
        let _ = list.update(cx, |list, cx| {
            show_row_menu(list, row.clone(), position, window, cx)
        });
    })
}

/// Called by the open menu when it is dismissed.
pub(in crate::ui) fn row_menu_closed<V: RowMenuHost>(list: &mut V, cx: &mut Context<V>) {
    list.row_menus_mut().open = None;
    cx.notify();
}

/// The open menu to draw. One whose row has left the list is dismissed instead: its entries
/// would act on something no longer shown.
pub(in crate::ui) fn drawn_row_menu<V: RowMenuHost>(
    list: &V,
    window: &mut Window,
    cx: &mut Context<V>,
) -> Option<AnyElement> {
    let open = list.row_menus().open.as_ref()?;
    if !list.is_listed_row(&open.row) {
        let menu = open.menu.clone();
        cx.defer_in(window, move |_, _, cx| {
            menu.update(cx, |_, cx| cx.emit(DismissEvent));
        });
        return None;
    }
    open.element(window, cx)
}

/// A row's open context menu, held by the list.
pub(in crate::ui) struct OpenRowMenu<R> {
    row: R,
    /// The menu element's name, from its row.
    name: String,
    position: Point<Pixels>,
    menu: Entity<PopupMenu>,
    back_to: FocusHandle,
    _dismissed: Subscription,
}

impl<R: Clone + 'static> OpenRowMenu<R> {
    /// Builds the menu of `row` at `position` and focuses it. `back_to` gets focus when it
    /// closes, unless what closed it moved focus elsewhere.
    pub(in crate::ui) fn open<V: RowMenuHost<Row = R>>(
        build: &RowMenu,
        row: R,
        position: Point<Pixels>,
        back_to: FocusHandle,
        window: &mut Window,
        cx: &mut Context<V>,
    ) -> Self {
        let context = back_to.clone();
        let menu = PopupMenu::build(window, cx, |menu, window, cx| {
            // Shortcut hints resolve against this from the menu's first frame.
            build(menu.action_context(context), window, cx)
        });
        let own = menu.focus_handle(cx);
        // Nothing to offer on this row: no menu shows, so it must not hold the focus either.
        let empty = menu.read(cx).is_empty();
        if !empty {
            own.focus(window, cx);
        }
        let back = back_to.clone();
        let dismissed = cx.subscribe_in(
            &menu,
            window,
            move |list, _, _: &DismissEvent, window, cx| {
                row_menu_closed(list, cx);
                // After the click that dismissed it has run, so what it focused is known.
                let (back, own) = (back.clone(), own.clone());
                cx.defer_in(window, move |_, window, cx| {
                    let stranded = match window.focused(cx) {
                        None => true,
                        Some(focused) => focused == own || own.contains_focused(window, cx),
                    };
                    if stranded {
                        window.focus(&back, cx);
                    }
                });
            },
        );
        if empty {
            menu.update(cx, |_, cx| cx.emit(DismissEvent));
        }
        OpenRowMenu {
            name: V::row_menu_name(&row),
            row,
            position,
            menu,
            back_to,
            _dismissed: dismissed,
        }
    }

    /// Where focus was before a new menu opens: if it is still in the menu being replaced,
    /// where that one would have returned it.
    pub(in crate::ui) fn focus_before(
        replaced: Option<Self>,
        window: &Window,
        cx: &App,
    ) -> Option<FocusHandle> {
        let focused = window.focused(cx);
        match replaced {
            Some(old) => {
                let own = old.menu.focus_handle(cx);
                if focused.is_none() || own.is_focused(window) || own.contains_focused(window, cx) {
                    Some(old.back_to)
                } else {
                    focused
                }
            }
            None => focused,
        }
    }

    #[cfg(test)]
    pub(in crate::ui) fn menu(&self) -> &Entity<PopupMenu> {
        &self.menu
    }

    /// The menu over the whole window, keeping its row's name so the window's state can tell
    /// whose it is. Nothing while it has no entries. The layer keeps the wheel from scrolling the
    /// list under an open menu.
    pub(in crate::ui) fn element(&self, window: &Window, cx: &App) -> Option<AnyElement> {
        if self.menu.read(cx).is_empty() {
            return None;
        }
        let size = window.bounds().size;
        Some(
            deferred(
                anchored().position(point(px(0.), px(0.))).child(
                    div()
                        .id(SharedString::from(self.name.clone()))
                        .w(size.width)
                        .h(size.height)
                        .on_scroll(|_, _, cx| cx.stop_propagation())
                        .child(
                            anchored()
                                .position(self.position)
                                .snap_to_window_with_margin(px(8.))
                                .child(self.menu.clone()),
                        ),
                ),
            )
            .with_priority(gpui_kit::base::POPUP_PRIORITY)
            .into_any_element(),
        )
    }
}

/// The longest reason an action gives that the menu shows; the rest is cut. Long enough for a
/// long context name and all that is said about it: reasons wrap ([`say`]).
const MAX_REASON: usize = 200;

/// The most of a pod's name the Shell entry shows, with its key, inside the menu's width.
const SHELL_POD_NAME: usize = 28;

/// Whether rows of `kind` get the menu: pods, workloads, CronJobs (Logs), services (Forward
/// Port), and kinds with a resource action (`deletable`: discovery lists the `delete` verb;
/// `scalable`: the kind has Scale on its cluster).
pub fn has_row_actions(kind: &KindId, scalable: bool, deletable: bool) -> bool {
    Subject::of(kind) != Subject::Other
        || *kind == KindId::new("", "services")
        || *kind == KindId::new("batch", "cronjobs")
        || resource_actions::kind_has_actions(kind, scalable, deletable)
}

/// Whether an entry can run now: `Err` says why not.
pub type Availability = Result<(), String>;

/// What Logs, Previous Logs and Shell can do for the selected row now, and why not: what the
/// menu shows, and what the window's state reports.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RowActions {
    /// Why nothing can open: the cluster is not connected, with core's summary of why
    /// (`ClusterError::summary`, already one short line).
    pub blocked: Option<String>,
    /// Shared by Shell and writes only. Reads keep their own availability.
    writes_paused: Option<String>,
    pub subject: Subject,
    pub logs: Availability,
    /// For pods only.
    pub previous: Option<Availability>,
    pub shell: Availability,
    /// Shell is refused because the cluster is protected: the menu shortens its reason on this.
    pub shell_protected: bool,
    /// The pod a shell opens in, its app containers, and the default one, as far as known.
    pub shell_pod: Option<ShellPod>,
    /// The Shell entry is a container picker: the pod has several containers and one of them
    /// takes a shell now, even if the default one does not.
    pub shell_picker: bool,
    /// A workload's ready pods, by name, once listed: Shell is a pod picker when there are
    /// several (each with its containers, when it has several).
    pub shell_pods: Vec<ShellPod>,
    /// Whether the pod that Shell with Command names is known.
    pub shell_target: Availability,
    /// A pod's containers (init ones too), once fetched: what Logs and Previous Logs pick
    /// from.
    pub log_containers: Vec<PodContainer>,
    /// The row's cluster, when it is protected (ADR-0015): Shell is disabled, saying so, and
    /// an Unlock entry follows it, so the unlock is offered in place.
    pub unlock: Option<UnlockEntry>,
    /// Compare Across Clusters, when there is another cluster to compare with.
    pub compare: Option<CompareEntry>,
    /// The resource actions the row's kind has, in menu order, and whether each can run now.
    pub writes: Vec<WriteEntry>,
    /// The fleet actions a cluster set's row offers: the same action on every member.
    pub fleet: Vec<(FleetChoice, Availability)>,
    /// Forward Port, on a pod or service.
    pub forward: Option<Availability>,
    /// Forward Port is refused because the cluster is protected.
    pub forward_protected: bool,
    /// Show Pods, on a workload.
    pub show_pods: Option<ShowPodsEntry>,
    /// Record, or Stop Recording once it is recorded, on a workload or pod (ADR-0018).
    pub record: Option<RecordEntry>,
    /// Logs of a CronJob's latest Job, on a CronJob.
    pub cron_logs: Option<CronLogsEntry>,
    /// Copy Name: the row's own name.
    pub copy_name: CopyRowName,
}

/// The Show Pods entry of a workload's menu: the exact workload it lists the pods of, on the
/// connection the menu was opened on.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ShowPodsEntry {
    pub action: ShowPods,
    pub can: Availability,
}

/// The Record entry of a workload's or pod's menu: Record the exact object on the connection the
/// menu was opened on, or Stop Recording when it is recorded.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RecordEntry {
    pub record: RecordObject,
    /// The running recording Stop Recording ends, when the object is recorded.
    pub stop: Option<StopRecordingById>,
    pub can: Availability,
}

impl RecordEntry {
    fn label(&self) -> &'static str {
        match self.stop {
            Some(_) => "Stop Recording",
            None => "Record",
        }
    }

    fn action(&self) -> Box<dyn Action> {
        match &self.stop {
            Some(stop) => Box::new(stop.clone()),
            None => Box::new(self.record.clone()),
        }
    }
}

/// The Logs entry of a CronJob's menu: the logs of its latest Job's pods. The Job the menu was
/// drawn with, read on the connection the menu was opened on, is the one the entry opens;
/// without one the entry cannot run, and `can` says why.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CronLogsEntry {
    pub action: OpenJobLogs,
    pub can: Availability,
}

/// A resource action's entry in a row's menu.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WriteEntry {
    pub action: ResourceAction,
    pub can: Availability,
    /// It is refused because the cluster is protected: the menu shortens its reason on this.
    pub protected: bool,
}

/// The Compare entry of a row's menu: the exact object it compares, and whether it can now.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CompareEntry {
    pub object: CompareObject,
    pub can: Availability,
}

/// The Compare entry for `object`: offered when another cluster is connected, whatever the
/// object's kind can otherwise do.
fn compare_entry(ws: &Workspace, object: CompareObject, cx: &App) -> Option<CompareEntry> {
    let candidates = ws.compare_candidates(&object.cluster, cx);
    candidates.has_other(&object.cluster).then(|| CompareEntry {
        can: candidates.can_compare(&object.cluster),
        object,
    })
}

/// The object of a detail view, as the Compare entry names it.
fn compare_object(object: &ObjectRef) -> CompareObject {
    CompareObject {
        problem: None,
        cluster: object.cluster.clone(),
        kind: object.kind.as_str().to_owned(),
        namespace: object.namespace.clone(),
        name: object.name.clone(),
    }
}

/// The row a menu was opened on, which its entries stay on: the detail pane that showed it, the
/// object, and the connection its cluster was on then ([`Workspace::row_pin`]).
#[derive(Clone)]
struct OpenedOn {
    detail: Entity<DetailView>,
    object: ObjectRef,
    pin: Option<ReadPin>,
    /// The server the row was read from, as the detail pane records it: a set's row keeps the
    /// server it was admitted on even while its member can't run a session.
    server: Option<String>,
    /// The fingerprint of the cluster's whole definition the row was read on: Record and Stop
    /// Recording are bound to it, so a changed user or credential on the same server is not
    /// what was read.
    fingerprint: Option<u64>,
}

impl OpenedOn {
    fn now(ws: &Workspace, cx: &App) -> Option<Self> {
        let detail = ws.detail_view()?;
        let object = detail.read(cx).object().clone();
        let pin = ws.row_pin(&object.cluster, cx);
        let fingerprint = detail.read(cx).read_fingerprint();
        let server = ws
            .selected_record(cx)
            .map(|record| record.server)
            .filter(|server| !server.is_empty());
        Some(OpenedOn {
            detail,
            object,
            pin,
            server,
            fingerprint,
        })
    }

    /// Whether the workspace still shows the row: the same pane, on the same object.
    fn still_shown(&self, ws: &Workspace, cx: &App) -> bool {
        ws.detail_view().as_ref() == Some(&self.detail)
            && *self.detail.read(cx).object() == self.object
    }
}

/// [`row_actions`] for a menu opened on `opened`, or `None` once another row is shown: every
/// entry stays on that row and its connection.
fn row_actions_on(ws: &Workspace, opened: &OpenedOn, cx: &App) -> Option<RowActions> {
    if !opened.still_shown(ws, cx) {
        return None;
    }
    row_actions_for(ws, opened, cx)
}

/// The Unlock entry of a protected cluster's row menu.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UnlockEntry {
    pub cluster: String,
    /// As shown: a custom name comes with the real one.
    pub name: String,
    /// The full context and server, for telling apart clusters with the same short name.
    pub tip: String,
}

/// The tooltip of the Unlock entry: exactly which cluster it unlocks.
fn unlock_tip(context: &str, server: Option<&str>) -> String {
    format!("{context}\n{}", super::workspace::server_text(server))
}

/// What the selected row's actions can do now, if its kind has any. The actions' guards
/// (`workspace_actions`) use the same checks.
pub fn row_actions(ws: &Workspace, cx: &App) -> Option<RowActions> {
    row_actions_for(ws, &OpenedOn::now(ws, cx)?, cx)
}

/// The row menu as opened now, read again later as an open menu is: its entries stay on the
/// row and the connection it was opened on.
#[cfg(test)]
pub(in crate::ui) fn row_actions_opened(
    ws: &Workspace,
    cx: &App,
) -> Option<impl Fn(&Workspace, &App) -> Option<RowActions> + use<>> {
    let opened = OpenedOn::now(ws, cx)?;
    Some(move |ws: &Workspace, cx: &App| row_actions_on(ws, &opened, cx))
}

/// Match the structural checks in fleet_view::available even while a running fleet
/// operation takes precedence over them. Keep every applicable action's live refusal.
fn fleet_entries(
    in_set: bool,
    kind: &KindId,
    deletable: bool,
    available: impl Fn(FleetChoice) -> Availability,
) -> Vec<(FleetChoice, Availability)> {
    if !in_set {
        return Vec::new();
    }
    let actions = resource_actions::offered_for(
        kind,
        flint_core::action_kinds::scales_built_in(kind),
        deletable,
        None,
        None,
        None,
    );
    [
        FleetChoice::Scale,
        FleetChoice::RolloutRestart,
        FleetChoice::ApplyYaml,
        FleetChoice::Delete,
    ]
    .into_iter()
    .filter(|choice| {
        choice
            .resource_action()
            .is_none_or(|action| actions.contains(&action))
    })
    .map(|choice| (choice, available(choice)))
    .collect()
}

fn row_actions_for(ws: &Workspace, opened: &OpenedOn, cx: &App) -> Option<RowActions> {
    let detail = opened.detail.read(cx);
    let subject = detail.subject();
    let writes: Vec<WriteEntry> = resource_actions::offered(ws, detail, cx)
        .into_iter()
        .map(|action| {
            let checked = resource_actions::check_on(ws, detail, action, cx);
            WriteEntry {
                action,
                protected: checked.as_ref().is_err_and(|refusal| refusal.protected),
                can: checked.map_err(|refusal| first_line(&refusal.why, MAX_REASON)),
            }
        })
        .collect();
    let object = detail.object();
    let compare = compare_entry(ws, compare_object(object), cx);
    let deletable = ws.kind_deletable(&object.cluster, &object.kind, cx);
    let scalable = ws
        .kind_scale_paths(&object.cluster, &object.kind, cx)
        .is_some();
    let forwards = detail.forward_target().is_some();
    // Copy Name is on every named row, whatever its kind and whatever else it offers.
    let copies_name = !object.name.trim().is_empty();
    if !has_row_actions(&object.kind, scalable, deletable)
        && writes.is_empty()
        && compare.is_none()
        && !forwards
        && !copies_name
    {
        return None;
    }
    let in_set = ws.set_members_to_act_on(cx).is_some_and(|members| {
        members
            .iter()
            .any(|(member, _)| member.context() == object.cluster)
    });
    let fleet = fleet_entries(in_set, &object.kind, deletable, |choice| {
        fleet_view::available_on(ws, detail, choice, cx)
    });
    let blocked = ws.sessions_blocked(&object.cluster, cx);
    // An action's own reason can quote a server's error (a pod list refused): one short line.
    let gate = |checked: Result<(), registry::ActionError>| match &blocked {
        Some(why) => Err(why.clone()),
        None => checked.map_err(|e| first_line(&reason(&e), MAX_REASON)),
    };
    let namespace = object.namespace.clone().unwrap_or_default();
    // Reads of the row's own cluster, on the connection the menu was opened on: each action
    // names both, and is refused once the context has left it.
    let pin = opened.pin.clone();
    let server = pin
        .as_ref()
        .and_then(|p| p.server.clone())
        .unwrap_or_default();
    let definition = pin.as_ref().map_or(0, |p| p.definition);
    let moved = || match &pin {
        Some(pin) => ws.row_pin_changed(&object.cluster, pin, cx),
        None => Some(format!(
            "{} is not on the connection this row was read on",
            ws.cluster_names(cx).exact(&object.cluster)
        )),
    };
    let show_pods = detail.is_workload().then(|| ShowPodsEntry {
        can: match ws.show_pods_blocked(&object.cluster, cx).or_else(moved) {
            Some(why) => Err(first_line(&why, MAX_REASON)),
            None => Ok(()),
        },
        action: ShowPods {
            cluster: object.cluster.clone(),
            server: server.clone(),
            definition,
            kind: object.kind.as_str().to_owned(),
            namespace: namespace.clone(),
            name: object.name.clone(),
        },
    });
    let record = recorded_kind(subject).map(|kind| {
        // Keyed by the server the row was read from, as the detail pane's: a member that
        // can't run a session now still finds its running recording.
        let record = record_for(
            object,
            kind,
            opened.server.clone(),
            pin.as_ref().map(|p| (p, opened.fingerprint)),
        );
        let at = RecordedAt::new(&record);
        let state = at.as_ref().map(|at| ws.record_state(at));
        let stop = at
            .as_ref()
            .and_then(|at| ws.running_recording(at))
            .map(|id| StopRecordingById { id: id.0 });
        let can = match (&stop, state) {
            // A row read before its context moved, or was given another user or credential,
            // stops nothing on the new connection. One whose member only can't run a session
            // now (sign-in, paused, disconnected) still stops, as on the detail pane.
            (Some(_), _) => {
                if ws.same_connection(
                    &object.cluster,
                    opened.server.as_deref(),
                    opened.fingerprint,
                    cx,
                ) {
                    Ok(())
                } else {
                    let shown = ws.cluster_names(cx).exact(&object.cluster);
                    Err(first_line(
                        &format!("{shown} has changed since this row was read"),
                        MAX_REASON,
                    ))
                }
            }
            (None, Some(RecordButton::Starting)) => Err("starting…".to_owned()),
            (None, _) if detail.is_gone() => Err("it was deleted".to_owned()),
            (None, _) => match blocked.clone().or_else(moved) {
                Some(why) => Err(first_line(&why, MAX_REASON)),
                None => ws
                    .check_record(&record, cx)
                    .map(drop)
                    .map_err(|e| first_line(&reason(&e), MAX_REASON)),
            },
        };
        RecordEntry { record, stop, can }
    });
    let cron_logs = pin.as_ref().map_or_else(
        || detail.is_cronjob().then(|| Err(String::new())),
        |pin| detail.cron_logs(pin),
    );
    let cron_logs = cron_logs.map(|latest| {
        let (job, can) = match latest {
            Ok(job) => (Some(job), Ok(())),
            Err(why) => (None, Err(why)),
        };
        CronLogsEntry {
            can: match blocked.clone().or_else(moved) {
                Some(why) => Err(first_line(&why, MAX_REASON)),
                None => can.map_err(|why| first_line(&why, MAX_REASON)),
            },
            action: OpenJobLogs {
                cluster: object.cluster.clone(),
                server: server.clone(),
                definition,
                namespace: namespace.clone(),
                job: job.as_ref().map(|j| j.name.clone()).unwrap_or_default(),
                job_uid: job.as_ref().map(|j| j.uid.clone()).unwrap_or_default(),
                uid_label: job.map(|j| j.uid_label).unwrap_or_default(),
            },
        }
    });
    let copy_name = CopyRowName {
        name: object.name.clone(),
    };
    let mut actions = RowActions {
        writes_paused: None,
        logs: gate(detail.log_plan::<OpenLogs>(None, false).map(drop)),
        previous: (subject == Subject::Pod)
            .then(|| gate(detail.log_plan::<OpenPreviousLogs>(None, true).map(drop))),
        shell: gate(detail.shell_check::<OpenShell>(None, None)),
        shell_protected: blocked.is_none() && detail.shell_protected(),
        show_pods,
        record,
        cron_logs,
        copy_name,
        forward: forwards.then(|| gate(detail.forward_check::<ForwardPort>())),
        forward_protected: blocked.is_none() && detail.forward_protected(),
        shell_pod: detail.shell_pod(),
        shell_picker: detail.shell_picker().is_some(),
        shell_pods: detail.shell_pods(),
        shell_target: detail.shell_target(None).map(drop),
        log_containers: match subject {
            Subject::Pod => detail.log_containers().to_vec(),
            _ => Vec::new(),
        },
        unlock: (blocked.is_none() && ws.is_protected(&detail.object().cluster, cx)).then(|| {
            UnlockEntry {
                cluster: detail.object().cluster.clone(),
                name: ws.cluster_names(cx).with_real(&detail.object().cluster),
                tip: unlock_tip(
                    &detail.object().cluster,
                    ws.cluster_summary(&detail.object().cluster, cx)
                        .and_then(|c| c.info.server.as_deref()),
                ),
            }
        }),
        compare,
        blocked,
        subject,
        writes,
        fleet,
    };
    if actions.blocked.is_none()
        && let Some(why) = ws.writes_paused_why(&object.cluster, cx)
    {
        actions.pause_writes(why);
    }
    Some(actions)
}

impl RowActions {
    fn pause_writes(&mut self, why: String) {
        self.unlock = None;
        self.shell_picker = false;
        if has_sessions(self.subject) || self.forward.is_some() || !self.writes.is_empty() {
            // Keep more specific refusals (a deleted pod or an operation in progress).
            let why = first_line(&why, MAX_REASON);
            if self.shell.is_ok() || self.shell_protected {
                self.shell = Err(why.clone());
                self.shell_protected = false;
            }
            if matches!(self.forward, Some(Ok(()))) || self.forward_protected {
                self.forward = Some(Err(why.clone()));
                self.forward_protected = false;
            }
            self.writes_paused = Some(why);
        }
    }

    fn says_reason(&self, can: &Availability, protected_once: bool) -> bool {
        self.blocked.is_none()
            && !(protected_once && says_protected(can))
            && !self
                .writes_paused
                .as_ref()
                .is_some_and(|why| can.as_ref().err() == Some(why))
    }
}

/// An entry's availability `can` as the menu draws it: refused because the cluster is protected
/// (`protected`), a short note, since the Unlock entry after it names the cluster. Everything else
/// (refusals, the automation state) keeps `can`, which names it.
fn in_menu(a: &RowActions, can: &Availability, protected: bool) -> Availability {
    match can {
        Err(_) if protected && a.unlock.is_some() => Err(PROTECTED_NOTE.to_owned()),
        can => can.clone(),
    }
}

/// Whether an entry drawn as `can` shows the short protected note.
fn says_protected(can: &Availability) -> bool {
    can.as_ref().err().map(String::as_str) == Some(PROTECTED_NOTE)
}

/// Shell's availability as the menu draws it.
fn shell_in_menu(a: &RowActions) -> Availability {
    in_menu(a, &a.shell, a.shell_protected)
}

/// Forward Port's availability as the menu draws it, on a pod or service.
fn forward_in_menu(a: &RowActions) -> Option<Availability> {
    Some(in_menu(a, a.forward.as_ref()?, a.forward_protected))
}

/// A resource action's availability as the menu draws it.
fn write_in_menu(a: &RowActions, write: &WriteEntry) -> Availability {
    in_menu(a, &write.can, write.protected)
}

/// Whether the menu says "protected" once, right above Unlock, rather than under each entry:
/// when it has resource actions, all disabled for the same reason.
fn protected_once(a: &RowActions) -> bool {
    a.unlock.is_some()
        && a.writes
            .iter()
            .any(|w| says_protected(&write_in_menu(a, w)))
}

/// The menu for the rows of the workspace's list, acting on the row selected.
pub fn row_menu(workspace: WeakEntity<Workspace>) -> RowMenu {
    Rc::new(move |menu, window, cx| {
        let Some(ws) = workspace.upgrade() else {
            return menu;
        };
        let Some(detail) = ws.read(cx).detail_view() else {
            return menu;
        };
        // The row and connection this menu stays on, whichever row gets selected while it is
        // open.
        let Some(opened) = OpenedOn::now(ws.read(cx), cx) else {
            return menu;
        };
        // The pod a workload's shell opens in, for the Shell entry; a CronJob's latest Job.
        detail.update(cx, |detail, cx| {
            detail.ensure_pods_listed(cx);
            if let Some(pin) = &opened.pin {
                detail.ensure_latest_job(pin, cx);
            }
        });
        let shown = Rc::new(RefCell::new(row_actions_on(ws.read(cx), &opened, cx)));
        // Where the arrow keys put the highlight, kept through the rebuilds below.
        let cursor = Rc::new(RefCell::new(MenuCursor::new(cursor_entries(
            shown.borrow().as_ref(),
        ))));
        // Where the pointer was when the menu opened: the menu highlights what it passes over.
        let pointer = window.mouse_position();
        // Built again whenever what it shows changes while it is open (the object or the pods
        // arrived, the cluster disconnected); dismissed once another row is shown, as its
        // entries would act on that one. The observers are dropped when the menu is dismissed.
        let rebuild = {
            let workspace = workspace.clone();
            let shown = shown.clone();
            let cursor = cursor.clone();
            move |menu: &mut PopupMenu, window: &mut Window, cx: &mut Context<PopupMenu>| {
                let Some(ws) = workspace.upgrade() else {
                    return;
                };
                if !opened.still_shown(ws.read(cx), cx) {
                    cx.emit(DismissEvent);
                    return;
                }
                let now = row_actions_on(ws.read(cx), &opened, cx);
                if *shown.borrow() == now {
                    return;
                }
                *shown.borrow_mut() = now.clone();
                #[cfg(test)]
                tests::REBUILDS.with(|n| n.set(n.get() + 1));
                if window.mouse_position() != pointer {
                    cursor.borrow_mut().lose();
                }
                let presses = cursor.borrow_mut().rebuilt(cursor_entries(now.as_ref()));
                let workspace = workspace.clone();
                menu.rebuild(window, cx, move |menu, window, cx| {
                    fill(menu, now.clone(), &workspace, window, cx)
                });
                // The rebuilt menu has nothing highlighted: press Down to the entry that was,
                // once the menu is drawn, if the keys are still what is steering it.
                if let Some(presses) = presses.filter(|_| window.last_input_was_keyboard()) {
                    let own = menu.focus_handle(cx);
                    window.defer(cx, move |window, cx| {
                        let Ok(down) = cx.build_action(SELECT_DOWN, None) else {
                            return;
                        };
                        if own.is_focused(window) {
                            for _ in 0..presses {
                                own.dispatch_action(down.as_ref(), window, cx);
                            }
                        }
                    });
                }
            }
        };
        let key_cursor = cursor.clone();
        let on_detail = rebuild.clone();
        let observers = vec![
            // After the menu has moved its highlight for an arrow key, move the cursor with it.
            cx.observe_keystrokes(move |menu, event, window, cx| {
                let down = match event.action.as_deref().map(|action| action.name()) {
                    Some(SELECT_DOWN) => true,
                    Some(SELECT_UP) => false,
                    _ => return,
                };
                // A submenu or something else has the keys when the menu itself does not.
                if menu.focus_handle(cx).is_focused(window) {
                    let mut cursor = key_cursor.borrow_mut();
                    if window.mouse_position() != pointer {
                        cursor.lose();
                    }
                    if down { cursor.down() } else { cursor.up() }
                }
            }),
            cx.observe_in(&detail, window, move |menu, _, window, cx| {
                on_detail(menu, window, cx)
            }),
            cx.observe_in(&ws, window, move |menu, _, window, cx| {
                rebuild(menu, window, cx)
            }),
        ];
        let observers = RefCell::new(observers);
        // Holds the menu weakly and ends with it.
        cx.subscribe_self(move |_, _: &DismissEvent, _| observers.borrow_mut().clear())
            .detach();
        dismiss_when_shrunk(window, cx);
        let now = shown.borrow().clone();
        fill(menu, now, &workspace, window, cx)
    })
}

fn fill(
    menu: PopupMenu,
    actions: Option<RowActions>,
    workspace: &WeakEntity<Workspace>,
    window: &mut Window,
    cx: &mut Context<PopupMenu>,
) -> PopupMenu {
    let Some(a) = actions else {
        return menu;
    };
    record_shown(&a, cx);
    let mut menu = fit_menu(menu, window);
    if let Some(why) = a.blocked.as_ref().or(a.writes_paused.as_ref()) {
        menu = say(menu, why).separator();
    }
    // The cluster's reason is said once, above.
    let says_why = a.blocked.is_none();
    let workspace = workspace.clone();
    let once = protected_once(&a);
    if has_sessions(a.subject) {
        menu = session_entries(menu, &a, once, &workspace, window, cx);
    }
    if let Some(cron) = &a.cron_logs {
        menu = entry(
            menu,
            "Logs".into(),
            Box::new(cron.action.clone()),
            &cron.can,
            says_why,
            &workspace,
        );
    }
    if let Some(pods) = &a.show_pods {
        menu = entry(
            menu,
            "Show Pods".into(),
            Box::new(pods.action.clone()),
            &pods.can,
            says_why,
            &workspace,
        );
    }
    if let Some(record) = &a.record {
        menu = entry(
            menu,
            record.label().into(),
            record.action(),
            &record.can,
            says_why,
            &workspace,
        );
    }
    if let Some(can) = forward_in_menu(&a) {
        let says = a.says_reason(&can, once);
        menu = entry(
            menu,
            registry::label::<ForwardPort>().into(),
            Box::new(ForwardPort),
            &can,
            says,
            &workspace,
        );
    }
    if let Some(compare) = &a.compare {
        if reads_first(&a) || a.forward.is_some() {
            menu = menu.separator();
        }
        menu = entry(
            menu,
            registry::label::<OpenCompare>().into(),
            Box::new(compare.object.clone()),
            &compare.can,
            says_why,
            &workspace,
        );
    }
    if reads_first(&a) || a.forward.is_some() || a.compare.is_some() {
        menu = menu.separator();
    }
    menu = entry(
        menu,
        COPY_NAME.into(),
        Box::new(a.copy_name.clone()),
        &Ok(()),
        says_why,
        &workspace,
    );
    if !a.writes.is_empty() {
        menu = menu.separator();
        for write in &a.writes {
            let can = write_in_menu(&a, write);
            // The protected note is said once, above Unlock.
            let says = a.says_reason(&can, once);
            menu = entry(
                menu,
                write.action.label().into(),
                write.action.boxed(),
                &can,
                says,
                &workspace,
            );
        }
    }
    if !a.fleet.is_empty() {
        menu = menu.separator();
        for (choice, can) in &a.fleet {
            menu = entry(
                menu,
                choice.label().into(),
                choice.boxed(),
                can,
                true,
                &workspace,
            );
        }
    }
    if once {
        menu = say(menu, PROTECTED_NOTE);
    }
    match a.unlock {
        Some(UnlockEntry { cluster, name, tip }) => {
            let label = SharedString::from(unlock_label(&name));
            let tip = SharedString::from(tip);
            menu.item(
                PopupMenuItem::element(move |window, _| {
                    let tip = tip.clone();
                    div()
                        .id("menu-unlock")
                        .max_w(note_width(window))
                        .role(Role::MenuItem)
                        .aria_label(label.clone())
                        .aria_description(tip.clone())
                        .child(label.clone())
                        .tooltip(move |window, cx| Tooltip::new(tip.clone()).build(window, cx))
                        .test_support()
                })
                .on_click(registry::on_click(UnlockCluster { cluster })),
            )
        }
        None => menu,
    }
}

/// What the row menu last built shows, while it lives: its entries stay on the row and
/// connection it was opened on, which the selected row's actions may no longer be.
#[cfg(any(test, feature = "automation"))]
struct ShownRowMenu(WeakEntity<PopupMenu>, RowActions);

#[cfg(any(test, feature = "automation"))]
impl Global for ShownRowMenu {}

/// Records what the menu `cx` builds shows, for the automation state. Release builds record
/// nothing.
#[cfg_attr(not(any(test, feature = "automation")), allow(unused_variables))]
fn record_shown(a: &RowActions, cx: &mut Context<PopupMenu>) {
    #[cfg(any(test, feature = "automation"))]
    cx.set_global(ShownRowMenu(cx.weak_entity(), a.clone()));
}

/// What the open row menu shows, if one was built and lives: what the automation state reports
/// for it.
#[cfg(any(test, feature = "automation"))]
pub(in crate::ui) fn shown_row_actions(cx: &App) -> Option<RowActions> {
    let ShownRowMenu(menu, actions) = cx.try_global::<ShownRowMenu>()?;
    menu.upgrade().map(|_| actions.clone())
}

/// Why Show Pods did not open, as one sentence.
pub(in crate::ui) fn show_pods_refused(why: &str) -> String {
    format!("Can't show the pods: {why}.")
}

/// The label of the Copy Name entry.
const COPY_NAME: &str = "Copy Name";

/// Whether the menu opens with entries that read the row's logs or pods, which the entries after
/// them are set apart from.
fn reads_first(a: &RowActions) -> bool {
    has_sessions(a.subject) || a.cron_logs.is_some() || a.show_pods.is_some()
}

/// Logs, Previous Logs and Shell. With `once`, Shell's protected note waits for the one above
/// Unlock.
fn session_entries(
    menu: PopupMenu,
    a: &RowActions,
    once: bool,
    workspace: &WeakEntity<Workspace>,
    window: &mut Window,
    cx: &mut Context<PopupMenu>,
) -> PopupMenu {
    let mut menu = menu;
    // The cluster's reason is said once, above.
    let says_why = a.blocked.is_none();
    let plain =
        |menu, label, action, can, says_why| entry(menu, label, action, can, says_why, workspace);
    // A pod with several containers: Logs and Previous Logs pick one, as Shell does.
    let several = a.log_containers.len() > 1;
    menu = if several && a.logs.is_ok() {
        let containers = a.log_containers.clone();
        log_picker(menu, "Logs", containers, false, workspace, window, cx)
    } else {
        plain(menu, "Logs".into(), Box::new(OpenLogs), &a.logs, says_why)
    };
    if let Some(previous) = &a.previous {
        menu = match previous_picker(a) {
            Some(restarted) => log_picker(
                menu,
                "Previous Logs",
                restarted.into_iter().cloned().collect(),
                true,
                workspace,
                window,
                cx,
            ),
            None => plain(
                menu,
                "Previous Logs".into(),
                Box::new(OpenPreviousLogs),
                previous,
                says_why,
            ),
        };
    }
    let label = shell_entry_label_within(a, pod_name_chars(SHELL_POD_NAME, window));
    let shell_shown = shell_in_menu(a);
    let says_shell = a.says_reason(&shell_shown, once);
    let menu = match a.shell_pod.clone() {
        // The pod picker, then the containers of a pod that has several.
        Some(_) if pod_picker(a).is_some() => {
            let pods = a.shell_pods.clone();
            let workspace = workspace.clone();
            menu.submenu(label, window, cx, move |sub, window, cx| {
                let sub = fit_picker(sub, window, cx).label("Pod");
                pod_choices(&pods).into_iter().fold(sub, |sub, choice| {
                    let key: Option<Box<dyn Action>> =
                        choice.key.then(|| Box::new(OpenShell) as Box<dyn Action>);
                    sub.item(
                        picker_item(choice.label, key).on_click(registry::on_click_or(
                            Box::new(choice.action),
                            refuse_in(&workspace),
                        )),
                    )
                })
            })
        }
        // The container picker.
        Some(shell) if a.shell_picker && a.blocked.is_none() => {
            let workspace = workspace.clone();
            menu.submenu(label, window, cx, move |sub, window, cx| {
                let sub = fit_picker(sub, window, cx).label("Container");
                shell.containers.iter().fold(sub, |sub, name| {
                    let running = !shell.not_running.contains(name);
                    let (item, action) = shell_item(name, *name == shell.default, running);
                    sub.item(item.on_click(registry::on_click_or(
                        Box::new(action),
                        refuse_in(&workspace),
                    )))
                })
            })
        }
        _ => plain(
            menu,
            label.into(),
            Box::new(OpenShell),
            &shell_shown,
            says_shell,
        ),
    };
    shell_command_entry(menu, a, workspace, window, cx)
}

/// Whether the menu offers the Open Shell with Command dialog: while a shell can open. When it
/// cannot, the Shell entry above says why.
fn offers_shell_command(a: &RowActions) -> bool {
    has_sessions(a.subject) && a.blocked.is_none() && (shell_in_menu(a).is_ok() || a.shell_picker)
}

/// Shell with Command…, after Shell: a workload with several ready pods picks one first, as for
/// Shell; the dialog asks for anything else. Disabled until the pod it would name is known. No
/// note under it says so: the note would move the entries below when the pods arrive.
fn shell_command_entry(
    menu: PopupMenu,
    a: &RowActions,
    workspace: &WeakEntity<Workspace>,
    window: &mut Window,
    cx: &mut Context<PopupMenu>,
) -> PopupMenu {
    if !offers_shell_command(a) {
        return menu;
    }
    if pod_picker(a).is_none() {
        return entry(
            menu,
            SHELL_WITH_COMMAND.into(),
            Box::new(OpenShellWithCommand::default()),
            &a.shell_target,
            false,
            workspace,
        );
    }
    let pods = a.shell_pods.clone();
    let workspace = workspace.clone();
    menu.submenu(SHELL_WITH_COMMAND, window, cx, move |sub, window, cx| {
        let sub = fit_picker(sub, window, cx).label("Pod");
        pod_choices(&pods).into_iter().fold(sub, |sub, choice| {
            let OpenContainerShell { container, pod } = choice.action;
            let action = OpenShellWithCommand {
                container: Some(container),
                pod,
                uid: choice.uid,
            };
            sub.item(
                picker_item(choice.label, None).on_click(registry::on_click_or(
                    Box::new(action),
                    refuse_in(&workspace),
                )),
            )
        })
    })
}

/// The pods Shell picks from, when it is a pod picker: a workload with several ready pods, and
/// Shell can run.
fn pod_picker(a: &RowActions) -> Option<&[ShellPod]> {
    (a.shell_pods.len() > 1 && a.blocked.is_none() && shell_in_menu(a).is_ok())
        .then_some(a.shell_pods.as_slice())
}

/// One row of the Shell pod picker: a container of a pod, which opens a shell in it.
pub(in crate::ui) struct PodChoice {
    pub label: String,
    pub action: OpenContainerShell,
    /// The pod's uid, if known.
    uid: Option<String>,
    /// The row the Shell key opens: the first pod's default container.
    pub key: bool,
}

/// The rows of the Shell pod picker: a pod with one container is one row, a pod with several is
/// a row per container, so the picker has no nested menu (whose keys depend on the side it
/// opens at, and which costs a menu and a window observer per pod).
pub(in crate::ui) fn pod_choices(pods: &[ShellPod]) -> Vec<PodChoice> {
    let mut choices = Vec::new();
    for (ix, pod) in pods.iter().enumerate() {
        let several = pod.containers.len() > 1;
        let names = match several {
            true => pod.containers.as_slice(),
            false => std::slice::from_ref(&pod.default),
        };
        for name in names {
            let key = ix == 0 && *name == pod.default;
            let label = match several {
                true => format!("{} \u{b7} {}", pod.pod, shell_label(name, key, true)),
                false => pod_label(&pod.pod, key),
            };
            choices.push(PodChoice {
                label,
                action: OpenContainerShell {
                    container: name.clone(),
                    pod: Some(pod.pod.clone()),
                },
                uid: pod.uid.clone(),
                key,
            });
        }
    }
    choices
}

/// A pod's row in the Shell pod picker; the one the key opens says so.
fn pod_label(pod: &str, first: bool) -> String {
    match first {
        true => format!("{pod} (default)"),
        false => pod.to_owned(),
    }
}

/// The containers Previous Logs picks from, when it is a picker: a pod with several containers
/// whose logs can be read, and only those that ran before. The default container need not be one
/// of them, so Previous Logs' own refusal (about the default) does not count here.
fn previous_picker(a: &RowActions) -> Option<Vec<&PodContainer>> {
    if a.log_containers.len() < 2 || a.logs.is_err() {
        return None;
    }
    let restarted: Vec<&PodContainer> =
        a.log_containers.iter().filter(|c| c.has_previous).collect();
    (!restarted.is_empty()).then_some(restarted)
}

/// Adds `text` to the menu as a note that wraps: a menu's labels neither wrap nor shrink, and a
/// reason must stay whole to say why.
fn say(menu: PopupMenu, text: &str) -> PopupMenu {
    let text = SharedString::from(text.to_owned());
    menu.item(
        PopupMenuItem::element(move |window, _| {
            wrapped_label(text.clone()).max_w(note_width(window))
        })
        .disabled(true),
    )
}

/// The Shell entry: a workload's names the pod it opens in, with at most `pod_chars` of its name
/// to fit a narrow window.
fn shell_entry_label_within(a: &RowActions, pod_chars: usize) -> String {
    match (&a.shell_pod, a.subject) {
        // A pod picker names no pod: the submenu does.
        (Some(_), Subject::Workload(_)) if pod_picker(a).is_some() => "Shell".to_owned(),
        (Some(shell), Subject::Workload(_)) => {
            let pod = flint_core::display::middle_truncate(&shell.pod, pod_chars);
            format!("Shell in {pod}")
        }
        _ => "Shell".to_owned(),
    }
}

/// The Unlock entry of a protected cluster's row menu.
fn unlock_label(name: &str) -> String {
    format!("Unlock {name}…")
}

/// `label` as a submenu that picks one of `containers` for Logs (or Previous Logs, with
/// `previous`).
fn log_picker(
    menu: PopupMenu,
    label: &'static str,
    containers: Vec<PodContainer>,
    previous: bool,
    workspace: &WeakEntity<Workspace>,
    window: &mut Window,
    cx: &mut Context<PopupMenu>,
) -> PopupMenu {
    let workspace = workspace.clone();
    menu.submenu(label, window, cx, move |sub, window, cx| {
        let sub = fit_picker(sub, window, cx).label("Container");
        containers.iter().fold(sub, |sub, c| {
            let (item, action) = log_item(c, previous);
            sub.item(item.on_click(registry::on_click_or(
                Box::new(action),
                refuse_in(&workspace),
            )))
        })
    })
}

/// An entry for `action`, disabled with the reason under it when it cannot run.
fn entry(
    menu: PopupMenu,
    label: SharedString,
    action: Box<dyn Action>,
    can: &Availability,
    says_why: bool,
    workspace: &WeakEntity<Workspace>,
) -> PopupMenu {
    let menu = menu.item(
        PopupMenuItem::new(label)
            .action(action.boxed_clone())
            .disabled(can.is_err())
            .on_click(registry::on_click_or(action, refuse_in(workspace))),
    );
    match can {
        Err(why) if says_why => say(menu, why),
        _ => menu,
    }
}

/// What a menu entry does with a refusal: a menu drawn from older state may offer an action
/// that no longer runs, and it says why, as the keys do.
fn refuse_in(
    workspace: &WeakEntity<Workspace>,
) -> impl Fn(&dyn Action, &registry::ActionError, &mut App) + 'static {
    let workspace = workspace.clone();
    move |action, e, cx| {
        let _ = workspace.update(cx, |ws, cx| {
            let why = refusal(ws, action, e, cx);
            ws.refuse(why, cx)
        });
    }
}

/// Why `action`, chosen in a row's menu, was refused, as one sentence ("Can't open a shell:
/// …."): an action that is not available says why from what the row's actions are now, never
/// by its internal name.
pub(in crate::ui) fn refusal(
    ws: &Workspace,
    action: &dyn Action,
    error: &registry::ActionError,
    cx: &App,
) -> String {
    if let Some(write) = ResourceAction::of(action) {
        let why = match error {
            registry::ActionError::NotAvailable(_) => row_actions(ws, cx)
                .and_then(|a| a.writes.into_iter().find(|w| w.action == write))
                .and_then(|w| w.can.err()),
            other => Some(reason(other)),
        };
        return refused(
            Opening::Write(write),
            why.as_deref().unwrap_or("it cannot run now"),
        );
    }
    if action.as_any().is::<ForwardPort>() {
        let why = match error {
            registry::ActionError::NotAvailable(_) => {
                row_actions(ws, cx).and_then(|a| a.forward?.err())
            }
            other => Some(reason(other)),
        };
        return super::port_forward_view::refused(why.as_deref().unwrap_or("it cannot run now"));
    }
    if action.as_any().is::<CompareObject>() {
        return compare::refused(&reason(error));
    }
    if action.as_any().is::<ShowPods>() {
        let why = match error {
            registry::ActionError::NotAvailable(_) => {
                row_actions(ws, cx).and_then(|a| a.show_pods?.can.err())
            }
            other => Some(reason(other)),
        };
        return show_pods_refused(why.as_deref().unwrap_or("it cannot run now"));
    }
    if action.as_any().is::<RecordObject>() {
        let why = match error {
            registry::ActionError::NotAvailable(_) => {
                row_actions(ws, cx).and_then(|a| a.record?.can.err())
            }
            other => Some(reason(other)),
        };
        return format!(
            "Can't record: {}.",
            why.as_deref().unwrap_or("it cannot run now")
        );
    }
    if action.as_any().is::<OpenJobLogs>() {
        let why = match error {
            registry::ActionError::NotAvailable(_) => {
                row_actions(ws, cx).and_then(|a| a.cron_logs?.can.err())
            }
            other => Some(reason(other)),
        };
        return refused(Opening::Logs, why.as_deref().unwrap_or("it cannot run now"));
    }
    if action.as_any().is::<OpenCompare>() {
        let why = match error {
            registry::ActionError::NotAvailable(_) => ws.compare_check(cx).err(),
            other => Some(reason(other)),
        };
        return compare::refused(why.as_deref().unwrap_or("it cannot run now"));
    }
    let any = action.as_any();
    if any.is::<OpenShellWithCommand>()
        && let registry::ActionError::NotAvailable(_) = error
        && let Some(why) =
            row_actions(ws, cx).and_then(|a| a.blocked.or(a.shell.err()).or(a.shell_target.err()))
    {
        return refused(Opening::Shell, &why);
    }
    let opening = if any.is::<OpenLogs>() {
        Opening::Logs
    } else if any.is::<OpenPreviousLogs>() {
        Opening::PreviousLogs
    } else if let Some(a) = any.downcast_ref::<OpenContainerLogs>() {
        if a.previous {
            Opening::PreviousLogs
        } else {
            Opening::Logs
        }
    } else {
        Opening::Shell
    };
    let registry::ActionError::NotAvailable(_) = error else {
        return refused(opening, &reason(error));
    };
    let why = row_actions(ws, cx).and_then(|a| {
        let can = match opening {
            Opening::Logs => a.logs,
            Opening::PreviousLogs => a.previous?,
            Opening::Shell | Opening::LogsAndShell | Opening::RestartShell => a.shell,
            Opening::ReconnectLogs => a.logs,
            Opening::Write(_) => return None,
        };
        can.err()
    });
    refused(opening, why.as_deref().unwrap_or("it cannot run now"))
}

/// What the menu `fill` builds from `a` shows, as data: the note above its entries (why nothing
/// can open) and every entry, a picker with its containers. Whether an entry is enabled and why
/// not come from the same checks as the menu's (a disabled entry's reason is given even where
/// the menu says it once, in the note).
/// What a row's menu lists, in order, as the tests and the state report it and as the keyboard
/// cursor follows it.
#[cfg_attr(
    not(any(test, feature = "automation")),
    allow(dead_code, reason = "read by the state report")
)]
struct Listed {
    label: String,
    /// What the keyboard cursor knows the entry by when its label changes (Shell names the pod
    /// once a workload's pods are listed).
    key: Option<&'static str>,
    enabled: bool,
    reason: Option<String>,
    /// A picker's entries (containers): label and whether it can run.
    submenu: Vec<(String, bool)>,
}

/// The entries of the menu for `a`, without the notes between them.
fn listed(a: &RowActions) -> Vec<Listed> {
    use super::detail::container_label;

    let entry = |label: String, can: &Availability| Listed {
        label,
        key: None,
        enabled: can.is_ok(),
        reason: can.as_ref().err().cloned(),
        submenu: Vec::new(),
    };
    let picker = |label: String, submenu: Vec<(String, bool)>| Listed {
        label,
        key: None,
        enabled: true,
        reason: None,
        submenu,
    };
    let logs_of = |containers: &mut dyn Iterator<Item = &PodContainer>| {
        containers
            .map(|c| (container_label(&c.name, c.init, c.default), true))
            .collect()
    };
    let several = a.log_containers.len() > 1;
    let mut entries = Vec::new();
    if has_sessions(a.subject) {
        entries.push(if several && a.logs.is_ok() {
            picker("Logs".into(), logs_of(&mut a.log_containers.iter()))
        } else {
            entry("Logs".into(), &a.logs)
        });
        if let Some(previous) = &a.previous {
            entries.push(match previous_picker(a) {
                Some(restarted) => {
                    picker("Previous Logs".into(), logs_of(&mut restarted.into_iter()))
                }
                None => entry("Previous Logs".into(), previous),
            });
        }
        let label = shell_entry_label_within(a, SHELL_POD_NAME);
        let mut shell = match &a.shell_pod {
            Some(_) if pod_picker(a).is_some() => picker(
                label,
                pod_choices(&a.shell_pods)
                    .into_iter()
                    .map(|c| (c.label, true))
                    .collect(),
            ),
            Some(shell) if a.shell_picker && a.blocked.is_none() => picker(
                label,
                shell
                    .containers
                    .iter()
                    .map(|name| {
                        let running = !shell.not_running.contains(name);
                        (shell_label(name, *name == shell.default, running), running)
                    })
                    .collect(),
            ),
            _ => entry(label, &shell_in_menu(a)),
        };
        shell.key = Some("Shell");
        let pods = shell.submenu.clone();
        entries.push(shell);
        if offers_shell_command(a) {
            let label = SHELL_WITH_COMMAND.to_owned();
            entries.push(match pod_picker(a) {
                Some(_) => picker(label, pods),
                None => entry(label, &a.shell_target),
            });
        }
    }
    if let Some(cron) = &a.cron_logs {
        entries.push(entry("Logs".to_owned(), &cron.can));
    }
    if let Some(pods) = &a.show_pods {
        entries.push(entry("Show Pods".to_owned(), &pods.can));
    }
    if let Some(record) = &a.record {
        entries.push(entry(record.label().to_owned(), &record.can));
    }
    if let Some(can) = forward_in_menu(a) {
        entries.push(entry(registry::label::<ForwardPort>().to_owned(), &can));
    }
    if let Some(compare) = &a.compare {
        entries.push(entry(
            registry::label::<OpenCompare>().to_owned(),
            &compare.can,
        ));
    }
    entries.push(entry(COPY_NAME.to_owned(), &Ok(())));
    for write in &a.writes {
        entries.push(entry(
            write.action.label().to_owned(),
            &write_in_menu(a, write),
        ));
    }
    for (choice, can) in &a.fleet {
        entries.push(entry(choice.label().to_owned(), can));
    }
    if let Some(unlock) = &a.unlock {
        entries.push(entry(unlock_label(&unlock.name), &Ok(())));
    }
    entries
}

/// The menu's entries for the keyboard cursor.
fn cursor_entries(a: Option<&RowActions>) -> Vec<CursorEntry> {
    a.map(listed)
        .unwrap_or_default()
        .into_iter()
        .map(|e| CursorEntry {
            label: e.key.map_or(e.label, str::to_owned),
            enabled: e.enabled,
        })
        .collect()
}

#[cfg(any(test, feature = "automation"))]
pub fn menu_state(a: &RowActions) -> (Option<String>, Vec<MenuEntryState>) {
    let entries = listed(a)
        .into_iter()
        .map(|e| MenuEntryState {
            label: e.label,
            enabled: e.enabled,
            checked: None,
            reason: e.reason,
            submenu: e
                .submenu
                .into_iter()
                .map(|(label, enabled)| SubmenuEntryState { label, enabled })
                .collect(),
        })
        .collect();
    (
        a.blocked.clone().or_else(|| a.writes_paused.clone()),
        entries,
    )
}

#[cfg(test)]
pub(in crate::ui) mod tests {
    use std::cell::Cell;

    thread_local! {
        /// How many times an open menu was built again, on this test's thread.
        pub static REBUILDS: Cell<usize> = const { Cell::new(0) };
    }

    use flint_core::WorkloadKind;
    use serde_json::json;

    use flint_core::redact::first_line;

    use super::{
        MAX_REASON, PROTECTED_NOTE, RowActions, SHELL_POD_NAME, UnlockEntry, WriteEntry,
        forward_in_menu, menu_state, protected_once, shell_entry_label_within, unlock_tip,
    };
    use crate::ui::detail::{ShellPod, Subject, protected_reason};
    use crate::ui::object::PodContainer;

    fn container(name: &str, default: bool, has_previous: bool) -> PodContainer {
        PodContainer {
            name: name.into(),
            init: false,
            not_running: false,
            has_previous,
            default,
        }
    }

    fn pod_actions() -> RowActions {
        RowActions {
            blocked: None,
            writes_paused: None,
            subject: Subject::Pod,
            logs: Ok(()),
            previous: Some(Err("No container has restarted.".into())),
            shell: Ok(()),
            shell_protected: false,
            shell_pod: None,
            shell_picker: false,
            shell_pods: Vec::new(),
            shell_target: Ok(()),
            log_containers: vec![container("app", true, false)],
            unlock: None,
            compare: None,
            writes: Vec::new(),
            fleet: Vec::new(),
            forward: None,
            forward_protected: false,
            show_pods: None,
            record: None,
            cron_logs: None,
            copy_name: super::CopyRowName { name: "app".into() },
        }
    }

    #[test]
    fn paused_writes_share_one_reason_and_offer_no_unlock() {
        let why = "writes and new shells are paused";
        let mut a = RowActions {
            subject: Subject::Workload(WorkloadKind::Deployment),
            previous: None,
            shell_picker: true,
            writes: [super::ResourceAction::Scale, super::ResourceAction::Delete]
                .into_iter()
                .map(|action| WriteEntry {
                    action,
                    can: Err(why.into()),
                    protected: false,
                })
                .collect(),
            unlock: Some(UnlockEntry {
                cluster: "alpha".into(),
                name: "alpha".into(),
                tip: "alpha".into(),
            }),
            ..pod_actions()
        };
        a.pause_writes(why.into());
        let (header, entries) = menu_state(&a);
        assert_eq!(header.as_deref(), Some(why));
        assert!(a.unlock.is_none());
        assert!(!a.shell_picker);
        assert!(a.logs.is_ok());
        assert_eq!(a.shell, Err(why.into()));
        assert!(!a.says_reason(&a.shell, false));
        assert!(a.writes.iter().all(|w| !a.says_reason(&w.can, false)));
        assert!(a.says_reason(&Err("another operation is running".into()), false));
        assert_eq!(entries.iter().filter(|e| !e.enabled).count(), 3);
    }

    #[test]
    fn paused_forward_replaces_protection_on_pods_and_non_deletable_services() {
        let why = "kubeconfig is unreadable";
        for subject in [Subject::Pod, Subject::Other] {
            let mut a = RowActions {
                subject,
                forward: Some(Err("alpha is protected (read-only in Flint)".into())),
                forward_protected: true,
                unlock: Some(UnlockEntry {
                    cluster: "alpha".into(),
                    name: "alpha".into(),
                    tip: "alpha".into(),
                }),
                ..pod_actions()
            };
            a.pause_writes(why.into());
            let (header, entries) = menu_state(&a);
            assert_eq!(header.as_deref(), Some(why));
            assert!(a.unlock.is_none());
            assert!(!a.forward_protected);
            let forward = entries.iter().find(|e| e.label == "Forward Port").unwrap();
            assert!(!forward.enabled);
            assert_eq!(forward.reason.as_deref(), Some(why));
            assert!(!a.says_reason(&forward_in_menu(&a).unwrap(), protected_once(&a)));
        }
    }

    #[test]
    fn paused_forward_disables_open_ports_and_keeps_specific_refusals() {
        let why = "kubeconfig is unreadable";
        let busy = "another operation is running";
        for (can, reason) in [(Ok(()), why), (Err(busy.into()), busy)] {
            let mut a = RowActions {
                forward: Some(can),
                ..pod_actions()
            };
            a.pause_writes(why.into());
            let shown = forward_in_menu(&a).unwrap();
            assert_eq!(shown, Err(reason.into()));
            assert_eq!(a.says_reason(&shown, protected_once(&a)), reason != why);
        }
    }

    #[test]
    fn fleet_refusals_keep_only_the_sets_applicable_actions_visible() {
        use super::{FleetChoice, KindId, fleet_entries};

        let deployment = KindId::new("apps", "deployments");
        let busy = "a fleet run is still going in this window";
        let refused = |_| Err(busy.to_owned());
        assert!(fleet_entries(false, &deployment, true, refused).is_empty());
        let a = RowActions {
            fleet: fleet_entries(true, &deployment, true, refused),
            ..pod_actions()
        };
        assert_eq!(a.fleet.len(), 4);
        let (_, entries) = menu_state(&a);
        for (choice, _) in &a.fleet {
            let item = entries.iter().find(|e| e.label == choice.label()).unwrap();
            assert!(!item.enabled);
            assert_eq!(item.reason.as_deref(), Some(busy));
        }
        let secret = KindId::new("", "secrets");
        assert_eq!(
            fleet_entries(true, &secret, true, |choice| match choice {
                FleetChoice::ApplyYaml => Err("Secret values are hidden".into()),
                _ => Ok(()),
            }),
            vec![
                (
                    FleetChoice::ApplyYaml,
                    Err("Secret values are hidden".into())
                ),
                (FleetChoice::Delete, Ok(())),
            ]
        );
    }

    // covers UP-54: on a protected cluster Forward Port shows the short note beside Unlock.
    #[test]
    fn forward_port_says_protected_in_the_menu() {
        let unlock = UnlockEntry {
            cluster: "alpha".into(),
            name: "alpha".into(),
            tip: "alpha".into(),
        };
        let protected = RowActions {
            forward: Some(Err("alpha is protected (read-only in Flint)".into())),
            forward_protected: true,
            unlock: Some(unlock),
            ..pod_actions()
        };
        assert_eq!(
            forward_in_menu(&protected),
            Some(Err(PROTECTED_NOTE.to_owned()))
        );
        let open = RowActions {
            forward: Some(Ok(())),
            ..pod_actions()
        };
        assert_eq!(forward_in_menu(&open), Some(Ok(())));
        assert_eq!(
            forward_in_menu(&pod_actions()),
            None,
            "not a pod or service"
        );
    }

    fn state(a: &RowActions) -> serde_json::Value {
        let (note, entries) = menu_state(a);
        json!({"note": note, "entries": entries})
    }

    // The state names a row menu's entries as `fill` draws them: plain entries with why they are
    // disabled, pickers with their containers, and the cluster's reason once above.
    #[test]
    fn the_unlock_tip_shows_the_cleaned_server_address() {
        let tip = unlock_tip(
            "alpha",
            Some("https://admin:hunter2@prod.example:6443/?token=abc"),
        );
        assert_eq!(tip, "alpha\nhttps://prod.example:6443");
        assert_eq!(unlock_tip("alpha", None), "alpha\nno server");
    }

    #[test]
    fn a_row_menus_entries_are_named_as_drawn() {
        assert_eq!(
            state(&pod_actions()),
            json!({"note": null, "entries": [
                {"label": "Logs", "enabled": true, "reason": null, "checked": null, "submenu": []},
                {"label": "Previous Logs", "enabled": false,
                 "reason": "No container has restarted.", "checked": null, "submenu": []},
                {"label": "Shell", "enabled": true, "reason": null, "checked": null, "submenu": []},
                {"label": "Shell with Command…", "enabled": true, "reason": null, "checked": null, "submenu": []},
                {"label": "Copy Name", "enabled": true, "reason": null, "checked": null,
                 "submenu": []},
            ]})
        );

        let several = RowActions {
            previous: Some(Ok(())),
            log_containers: vec![
                container("app", true, true),
                container("sidecar", false, false),
            ],
            shell_pod: Some(ShellPod {
                pod: "web-1".into(),
                uid: None,
                containers: vec!["app".into(), "sidecar".into()],
                default: "app".into(),
                not_running: vec!["sidecar".into()],
            }),
            shell_picker: true,
            ..pod_actions()
        };
        assert_eq!(
            state(&several)["entries"],
            json!([
                {"label": "Logs", "enabled": true, "reason": null, "checked": null, "submenu": [
                    {"label": "app (default)", "enabled": true},
                    {"label": "sidecar", "enabled": true},
                ]},
                {"label": "Previous Logs", "enabled": true, "reason": null, "checked": null, "submenu": [
                    {"label": "app (default)", "enabled": true},
                ]},
                {"label": "Shell", "enabled": true, "reason": null, "checked": null, "submenu": [
                    {"label": "app (default)", "enabled": true},
                    {"label": "sidecar (not running)", "enabled": false},
                ]},
                {"label": "Shell with Command…", "enabled": true, "reason": null, "checked": null,
                 "submenu": []},
                {"label": "Copy Name", "enabled": true, "reason": null, "checked": null,
                 "submenu": []},
            ])
        );

        // A sidecar that restarted while the app container never did: Previous Logs picks the
        // sidecar, and the default container's own history is not required.
        let sidecar_restarted = RowActions {
            previous: Some(Err("No container has restarted.".into())),
            log_containers: vec![
                container("app", true, false),
                container("sidecar", false, true),
            ],
            ..pod_actions()
        };
        let entries = state(&sidecar_restarted)["entries"].clone();
        assert_eq!(
            entries[1],
            json!({"label": "Previous Logs", "enabled": true, "reason": null, "checked": null,
                   "submenu": [{"label": "sidecar", "enabled": true}]})
        );

        let why = "alpha is not connected.".to_owned();
        let blocked = RowActions {
            blocked: Some(why.clone()),
            logs: Err(why.clone()),
            previous: None,
            shell: Err(why.clone()),
            subject: Subject::Workload(WorkloadKind::Deployment),
            shell_pod: Some(ShellPod {
                pod: "web-1".into(),
                uid: None,
                containers: vec!["app".into()],
                default: "app".into(),
                not_running: Vec::new(),
            }),
            ..several
        };
        assert_eq!(
            state(&blocked),
            json!({"note": why, "entries": [
                {"label": "Logs", "enabled": false, "reason": why, "checked": null, "submenu": []},
                {"label": "Shell in web-1", "enabled": false, "reason": why, "checked": null, "submenu": []},
                {"label": "Copy Name", "enabled": true, "reason": null, "checked": null, "submenu": []},
            ]})
        );

        // covers UP-54: on a protected cluster Shell says why, and Unlock follows it.
        // The menu's note is short; the reason refusals use still names the cluster.
        let why = PROTECTED_NOTE.to_owned();
        let protected = RowActions {
            shell: Err(protected_reason("alpha")),
            shell_protected: true,
            unlock: Some(UnlockEntry {
                cluster: "alpha".into(),
                name: "alpha".into(),
                tip: "alpha\nhttps://example.invalid".into(),
            }),
            ..pod_actions()
        };
        assert_eq!(
            state(&protected)["entries"].as_array().unwrap()[2..],
            [
                json!({"label": "Shell", "enabled": false, "reason": why, "checked": null, "submenu": []}),
                json!({"label": "Copy Name", "enabled": true, "reason": null, "checked": null, "submenu": []}),
                json!({"label": "Unlock alpha…", "enabled": true, "reason": null, "checked": null, "submenu": []}),
            ]
        );
    }

    fn compare_on(can: super::Availability) -> super::CompareEntry {
        super::CompareEntry {
            object: super::CompareObject::default(),
            can,
        }
    }

    // covers #449: Compare follows the session entries, and says why when it can't run.
    #[test]
    fn compare_is_listed_only_when_there_is_a_cluster_to_compare_with() {
        let label = "Compare Across Clusters";
        let labels = |a: &RowActions| -> Vec<String> {
            menu_state(a).1.into_iter().map(|e| e.label).collect()
        };
        assert!(!labels(&pod_actions()).iter().any(|l| l == label));

        let offered = RowActions {
            compare: Some(compare_on(Ok(()))),
            ..pod_actions()
        };
        assert_eq!(
            labels(&offered).iter().rev().nth(1).map(String::as_str),
            Some(label),
            "Copy Name follows it"
        );

        let why = "alpha is not connected.".to_owned();
        let blocked = RowActions {
            compare: Some(compare_on(Err(why.clone()))),
            ..pod_actions()
        };
        assert_eq!(
            state(&blocked)["entries"][4],
            json!({"label": label, "enabled": false, "reason": why, "checked": null, "submenu": []})
        );
    }

    // covers #251: a sidecar that restarted is offered while the default container never did,
    // but not when the pod's logs cannot be read at all.
    #[test]
    fn previous_logs_picks_a_restarted_sidecar_only_when_logs_can_be_read() {
        let why = "you may not read this pod's logs".to_owned();
        let sidecar = RowActions {
            previous: Some(Err("container app has not restarted".into())),
            log_containers: vec![
                container("app", true, false),
                container("sidecar", false, true),
            ],
            ..pod_actions()
        };
        assert_eq!(
            state(&sidecar)["entries"][1],
            json!({"label": "Previous Logs", "enabled": true, "reason": null, "checked": null,
                   "submenu": [{"label": "sidecar", "enabled": true}]})
        );

        let forbidden = RowActions {
            logs: Err(why.clone()),
            previous: Some(Err(why.clone())),
            ..sidecar
        };
        assert_eq!(
            state(&forbidden)["entries"][1],
            json!({"label": "Previous Logs", "enabled": false, "reason": why, "checked": null,
                   "submenu": []})
        );
    }

    // covers UP-54: on a protected cluster every resource action is disabled, the state says why
    // for each, and Unlock follows them.
    #[test]
    fn a_protected_rows_resource_actions_say_why() {
        use crate::ui::resource_actions::ResourceAction;

        let why = protected_reason("alpha");
        let protected = RowActions {
            subject: Subject::Workload(WorkloadKind::Deployment),
            previous: None,
            shell: Err(why.clone()),
            shell_protected: true,
            writes: [ResourceAction::Scale, ResourceAction::Delete]
                .into_iter()
                .map(|action| WriteEntry {
                    action,
                    can: Err(why.clone()),
                    protected: true,
                })
                .collect(),
            unlock: Some(UnlockEntry {
                cluster: "alpha".into(),
                name: "alpha".into(),
                tip: "alpha\nhttps://example.invalid".into(),
            }),
            ..pod_actions()
        };
        assert!(protected_once(&protected));

        // The decision, not the words: a label the reason was not built from still shortens,
        // and a refusal that only reads like protection stays as it is.
        let relabelled = RowActions {
            shell: Err(protected_reason("eu-west-1 · alpha")),
            writes: vec![WriteEntry {
                action: ResourceAction::Scale,
                can: Err(protected_reason("eu-west-1 · alpha")),
                protected: true,
            }],
            ..protected.clone()
        };
        assert_eq!(
            state(&relabelled)["entries"][1]["reason"],
            json!(PROTECTED_NOTE)
        );
        assert!(protected_once(&relabelled));
        let other = RowActions {
            shell: Err(why.clone()),
            shell_protected: false,
            writes: vec![WriteEntry {
                action: ResourceAction::Scale,
                can: Err(why.clone()),
                protected: false,
            }],
            ..protected.clone()
        };
        assert_eq!(state(&other)["entries"][1]["reason"], json!(why));
        assert!(!protected_once(&other));

        let note = PROTECTED_NOTE;
        assert_eq!(
            state(&protected)["entries"].as_array().unwrap()[1..],
            [
                json!({"label": "Shell", "enabled": false, "reason": note, "checked": null, "submenu": []}),
                json!({"label": "Copy Name", "enabled": true, "reason": null, "checked": null, "submenu": []}),
                json!({"label": "Scale…", "enabled": false, "reason": note, "checked": null, "submenu": []}),
                json!({"label": "Delete…", "enabled": false, "reason": note, "checked": null, "submenu": []}),
                json!({"label": "Unlock alpha…", "enabled": true, "reason": null, "checked": null, "submenu": []}),
            ]
        );
    }

    // covers UP-55: two clusters can share a short name, so the Unlock entry's tooltip says
    // which context and server it unlocks.
    #[test]
    fn the_unlock_tooltip_names_the_full_context_and_server() {
        let arn = "arn:aws:eks:eu-west-1:123456789012:cluster/example-prod";
        assert_eq!(
            unlock_tip(arn, Some("https://example.invalid")),
            format!("{arn}\nhttps://example.invalid")
        );
        assert_eq!(unlock_tip("a", None), "a\nno server");
    }

    // Menu labels neither wrap nor shrink, so a long one is drawn past the menu's edge (#338).
    // Pickers show names in full, so containers that differ in the middle stay apart; a reason
    // stays whole, so it still says why; only the one pod in "Shell in" is cut.
    #[test]
    fn long_names_stay_readable_in_a_row_menu() {
        let http = "mesh-production-app-http-instrumentation-proxy";
        let grpc = "mesh-production-app-grpc-instrumentation-proxy";
        let picker = RowActions {
            log_containers: vec![container(http, true, false), container(grpc, false, false)],
            ..pod_actions()
        };
        let (_, entries) = menu_state(&picker);
        let labels: Vec<&str> = entries[0]
            .submenu
            .iter()
            .map(|s| s.label.as_str())
            .collect();
        assert_eq!(labels, [format!("{http} (default)").as_str(), grpc]);

        let cluster =
            "arn:aws:eks:eu-north-1:123456789012:cluster/production-platform-services-primary";
        let why = format!("{cluster} is protected (read-only in Flint) until you unlock it");
        assert_eq!(first_line(&why, MAX_REASON), why, "it still says why");

        let workload = RowActions {
            subject: Subject::Workload(WorkloadKind::Deployment),
            shell_pod: Some(ShellPod {
                pod: "web-platform-services-canary-release-".repeat(6),
                uid: None,
                containers: vec!["app".into()],
                default: "app".into(),
                not_running: Vec::new(),
            }),
            ..pod_actions()
        };
        let label = shell_entry_label_within(&workload, SHELL_POD_NAME);
        assert!(label.starts_with("Shell in web-platform"), "{label}");
        assert_eq!(label.chars().count(), "Shell in ".len() + SHELL_POD_NAME);
        let narrow = shell_entry_label_within(&workload, 10);
        assert_eq!(narrow.chars().count(), "Shell in ".len() + 10, "{narrow}");
    }
}
