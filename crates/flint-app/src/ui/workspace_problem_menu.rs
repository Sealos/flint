//! The menu of a problem row on Home, the set dashboard and a cluster's Overview (#1332): Open, Logs, Previous Logs,
//! Record, Replay, Compare, Investigate and Snooze, from the row's menu button or the row-menu key
//! (Shift-F10, the Menu key) while the row has focus. It opens beside the row and gives focus
//! back to it when it closes.
//!
//! Every entry acts on the row's cluster without selecting it:
//!
//! - **Logs** read through the connection the cluster already has, the one keeping it watched
//!   (the core's per-cluster client): the menu starts no sign-in. While the cluster is not
//!   connected, Logs are disabled saying why, and Open the cluster stands in for them: opening
//!   it is where a sign-in may run. A log tab is pinned to the server the row was read from, and
//!   opens only while the cluster is still on the whole definition (user, token, exec plugin,
//!   TLS) the row was read on.
//! - **Investigate** copies a read-only prompt about the row's problem, through the same name
//!   checks as an alert's. It writes nothing and starts no agent.
//! - **Snooze** acts on the inbox entry the problem raised, if one is unacknowledged: local
//!   alert state, nothing on the cluster.
//! - **Record** is the row's Record ([`registry::RecordObject`]), bound as the row is.

// module-tests: workspace_problem_menu_tests.rs

use std::rc::Rc;

use crate::ui::alert_center::inbox::suppressions::SAVE_FAILED;
use crate::ui::confirm::{self, DialogText};
use crate::ui::registry::SuppressProblem;
use flint_core::ConnectionState;
use flint_core::handle::ReadOn;
use flint_core::keep_watching::KeepWatching;
use flint_core::problems::{ProblemOwner, ProblemSubject};
use flint_core::suppressions::{Scope, Suppression, namespace};
use gpui_kit::component::checkbox::Checkbox;
use gpui_kit::component::input::{Input, InputState};
use gpui_kit::component::menu::{PopupMenu, PopupMenuItem};
use gpui_kit::component::v_flex;
use gpui_kit::*;

use super::super::alert_center::{self, SNOOZE_HOURS, SnoozeAlert, UnsnoozeAlert};
use super::super::dashboard::cross_cluster::{CrossClusterProblems, ProblemRowTarget, RowRead};
use super::super::detail::{Opening, refused};
use super::super::log_view::LogRequest;
use super::super::registry::{
    self, ActionError, Bind, Guards, InvestigateProblem, OpenProblemLogs, OpenProblemLogsAcross,
    ShowProblemRowMenu,
};
use super::super::row_menu::{self, RowMenu, RowMenuHost, RowMenus};
use super::Workspace;
use crate::notifications::investigate_prompt::{InvestigatePrompt, investigate_prompt};

#[cfg(test)]
#[path = "workspace_problem_menu_tests.rs"]
mod tests;

/// What "Copied …" says after Investigate.
pub(in crate::ui) const PROMPT_COPIED: &str = "a prompt for an agent";

impl RowMenuHost for Workspace {
    type Row = String;

    fn row_menus(&self) -> &RowMenus<String> {
        &self.problem_menus
    }

    fn row_menus_mut(&mut self) -> &mut RowMenus<String> {
        &mut self.problem_menus
    }

    /// A problem row has no selection: any row drawn may have its menu.
    fn is_selected_row(&self, _: &String) -> bool {
        true
    }

    fn is_listed_row(&self, row: &String) -> bool {
        self.problem_rows_drawn
            .as_ref()
            .is_some_and(|rows| rows.contains(row))
    }

    fn rows_focus(&self) -> &FocusHandle {
        &self.focus
    }

    fn row_menu_name(row: &String) -> String {
        format!("row-menu-{row}")
    }
}

impl Workspace {
    pub(super) fn bind_problem_menu_actions<B: Bind<Self>>(bind: B) -> B {
        bind.bind::<ShowProblemRowMenu>(Self::show_problem_row_menu)
            .bind::<SuppressProblem>(Self::ask_suppress)
            .bind::<OpenProblemLogs>(Self::open_problem_logs)
            .bind::<InvestigateProblem>(|ws, a, _, cx| ws.investigate_problem(a, cx))
    }

    pub(super) fn problem_menu_guards(guards: Guards<Self>) -> Guards<Self> {
        guards
            .add::<ShowProblemRowMenu>(
                |ws, cx| ws.shown_problems(cx).is_some(),
                |ws, a, cx| ws.problem_row::<ShowProblemRowMenu>(&a.row, cx).map(drop),
            )
            .add::<SuppressProblem>(
                |ws, cx| ws.shown_problems(cx).is_some(),
                |ws, a, cx| ws.problem_row::<SuppressProblem>(&a.row, cx).map(drop),
            )
            .add::<OpenProblemLogs>(
                |ws, cx| ws.shown_problems(cx).is_some(),
                |ws, a, cx| ws.check_problem_logs(a, cx).map(drop),
            )
            .add::<InvestigateProblem>(
                |ws, cx| ws.shown_problems(cx).is_some(),
                |ws, a, cx| ws.problem_prompt(a, cx).map(drop),
            )
    }

    /// Notes the problem rows drawn while a row's menu is open, so the menu closes once its row
    /// is no longer drawn.
    /// The open menu's row counts as drawn only while it is still on what it was read on when
    /// the menu opened: a row read again on another connection closes it.
    pub(super) fn follow_problem_rows(&mut self, cx: &App) {
        let open = self.problem_menus.open_row().cloned();
        self.problem_rows_drawn = open.and_then(|open| {
            let problems = self.shown_problems(cx)?;
            let same = problems
                .row_target(&open)
                .is_some_and(|row| row.read == self.problem_menu_read);
            let mut ids = problems.row_ids();
            if !same {
                ids.retain(|id| *id != open);
            }
            Some(ids)
        });
    }

    /// The problem list drawn now: Home's, else the open set dashboard's, else the cluster
    /// Overview's.
    pub(super) fn shown_problems(&self, cx: &App) -> Option<CrossClusterProblems> {
        if self.home_shown(cx) {
            Some(self.home_problems(cx))
        } else if let Some(set) = self.set_dashboard() {
            Some(set.read(cx).model.problems.clone())
        } else {
            self.dashboard
                .as_ref()
                .map(|(view, _)| view.read(cx).actions().clone())
        }
    }

    /// The row drawn as `id`, as its menu needs it; refused once it is no longer drawn.
    pub(super) fn problem_row<A: Action>(
        &self,
        id: &str,
        cx: &App,
    ) -> Result<ProblemRowTarget, ActionError> {
        if !self.home_shown(cx)
            && self.set_dashboard().is_none()
            && let Some((view, _)) = &self.dashboard
            && let Some(why) = view.read(cx).rows_off(cx)
        {
            return Err(ActionError::rejected::<A>(why));
        }
        self.shown_problems(cx)
            .and_then(|problems| problems.row_target(id))
            .ok_or_else(|| ActionError::rejected::<A>("this problem is no longer on the dashboard"))
    }

    /// Why the row's cluster is not on the connection the row was read on, if it is not: its
    /// server, confirmed definition and whole-definition fingerprint must all be the same.
    fn problem_row_moved(&self, row: &ProblemRowTarget, cx: &App) -> Option<String> {
        self.read_moved(&row.cluster, row.read.as_ref(), cx)
    }

    /// Why `cluster` is not on `read` now, if it is not: its server, confirmed definition and
    /// whole-definition fingerprint must all be the same.
    fn read_moved(&self, cluster: &str, read: Option<&RowRead>, cx: &App) -> Option<String> {
        let shown = self.cluster_names(cx).exact(cluster);
        let Some(read) = read else {
            return Some(format!("{shown} is not on the connection this was read on"));
        };
        let Some(summary) = self.cluster_summary(cluster, cx) else {
            return Some(format!("no kubeconfig context named {shown}"));
        };
        let moved = summary.info.server.as_deref() != Some(read.server.as_str())
            || summary.definition != read.definition
            || summary.fingerprint != Some(read.fingerprint);
        moved.then(|| format!("{shown} has changed since this row was read"))
    }

    /// Why a problem row's logs can't run on its cluster now. Its own connection decides, or,
    /// for a cluster kept watching in the background, its live kept feed, which the core reads
    /// through. On Home, never what an open set says of its member
    /// ([`Self::home_member_blocked`]); on the set dashboard, that too.
    fn problem_logs_blocked(&self, cluster: &str, cx: &App) -> Option<String> {
        let kept = self
            .model
            .read(cx)
            .keep_watching(cluster)
            .is_some_and(|view| view.status == KeepWatching::Watching && view.feed_up);
        let disconnected = matches!(
            self.cluster_summary(cluster, cx).map(|c| &c.state),
            Some(ConnectionState::Disconnected)
        );
        // Paused or waiting for a confirmation blocks before a disconnected slot is looked at.
        let own = self
            .cluster_sessions_blocked(cluster, cx)
            .filter(|_| !(kept && disconnected));
        if self.home_shown(cx) {
            return own;
        }
        own.or_else(|| {
            self.sets
                .member(cluster)
                .and_then(|_| self.set_row_refusal(cluster, cx))
        })
    }

    /// The set member a problem row's logs are bound to: none on Home, whose rows are read on
    /// each cluster's own connection, else as [`Self::session_member`] says.
    fn problem_member(
        &self,
        cluster: &str,
        cx: &App,
    ) -> Result<Option<flint_core::handle::AdmittedMember>, String> {
        if self.home_shown(cx) {
            return Ok(None);
        }
        self.session_member(cluster, cx)
    }

    /// The log tab `a` opens, the set member it is bound to if its cluster is one, and the
    /// server it is pinned to; or why it can't open now.
    fn check_problem_logs(
        &self,
        a: &OpenProblemLogs,
        cx: &App,
    ) -> Result<
        (
            LogRequest,
            Option<flint_core::handle::AdmittedMember>,
            ReadOn,
        ),
        ActionError,
    > {
        let row = self.problem_row::<OpenProblemLogs>(&a.row, cx)?;
        let rejected = |why: &str| ActionError::rejected::<OpenProblemLogs>(why);
        let subject = row.logs.clone().map_err(rejected)?;
        if a.previous && !row.has_previous() {
            return Err(rejected(
                "a workload's logs merge its pods; open one pod for its previous instance",
            ));
        }
        let (member, read_on) = self
            .bound_log_read(&row.cluster, row.read.as_ref(), cx)
            .map_err(|why| rejected(&why))?;
        let request = LogRequest {
            cluster: row.cluster,
            subject,
            previous: a.previous,
        };
        Ok((request, member, read_on))
    }

    /// The set member and read a log session on `cluster` is bound to, when it may read there
    /// now: the cluster is still on `read` (what its row or card was read on), it has a
    /// connection to read on that needs no sign-in, and, on the set dashboard, the open set's
    /// member is admitted on that server. The core checks the read again in the step that pins
    /// the session, and at every client lookup after.
    pub(super) fn bound_log_read(
        &self,
        cluster: &str,
        read: Option<&RowRead>,
        cx: &App,
    ) -> Result<(Option<flint_core::handle::AdmittedMember>, ReadOn), String> {
        if let Some(why) = self.read_moved(cluster, read, cx) {
            return Err(why);
        }
        let read = read.expect("checked above");
        // The cluster's own connection, as it is: nothing here signs in.
        if let Some(why) = self.problem_logs_blocked(cluster, cx) {
            return Err(format!("{why}. Open the cluster to sign in"));
        }
        let member = self.problem_member(cluster, cx)?;
        if member
            .as_ref()
            .is_some_and(|member| member.server() != read.server)
        {
            return Err("the set was admitted on another server".to_owned());
        }
        Ok((
            member,
            ReadOn {
                server: read.server.clone(),
                definition: read.definition,
                fingerprint: read.fingerprint,
            },
        ))
    }

    fn open_problem_logs(
        &mut self,
        a: &OpenProblemLogs,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match self.check_problem_logs(a, cx) {
            Ok((request, member, read_on)) => {
                self.open_logs_read(request, member, read_on, window, cx)
            }
            Err(e) => {
                let opening = match a.previous {
                    true => Opening::PreviousLogs,
                    false => Opening::Logs,
                };
                self.refuse(refused(opening, &super::super::detail::reason(&e)), cx);
            }
        }
    }

    /// The prompt Investigate copies for `a`'s row, or why there is none.
    fn problem_prompt(&self, a: &InvestigateProblem, cx: &App) -> Result<String, ActionError> {
        let row = self.problem_row::<InvestigateProblem>(&a.row, cx)?;
        if let Some(why) = self.problem_row_moved(&row, cx) {
            return Err(ActionError::rejected::<InvestigateProblem>(why));
        }
        match investigate_prompt(&row.alert) {
            InvestigatePrompt::Ready(prompt) => Ok(prompt),
            InvestigatePrompt::Disabled(reason) => Err(
                ActionError::rejected::<InvestigateProblem>(reason.message()),
            ),
        }
    }

    fn investigate_problem(&mut self, a: &InvestigateProblem, cx: &mut Context<Self>) {
        match self.problem_prompt(a, cx) {
            Ok(prompt) => {
                cx.write_to_clipboard(ClipboardItem::new_string(prompt));
                self.show_copied(PROMPT_COPIED.to_owned(), cx);
            }
            Err(e) => self.refuse(
                format!("Can't investigate: {}", super::super::detail::reason(&e)),
                cx,
            ),
        }
    }

    /// Opens the menu of the row `a` names beside it, with what each entry can do now.
    fn show_problem_row_menu(
        &mut self,
        a: &ShowProblemRowMenu,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let row = match self.problem_row::<ShowProblemRowMenu>(&a.row, cx) {
            Ok(row) => row,
            Err(e) => {
                self.refuse(e.for_person(), cx);
                return;
            }
        };
        let entries = self.problem_menu_entries(&row, cx);
        // Below the row, a little in from its left; where the pointer is if it was not drawn.
        let position = row.bounds.map_or_else(
            || window.mouse_position(),
            |bounds| point(bounds.left() + px(32.), bounds.bottom()),
        );
        self.problem_rows_drawn = self.shown_problems(cx).map(|problems| problems.row_ids());
        self.problem_menu_read = row.read.clone();
        // Opened with the pointer from elsewhere, the menu still gives focus back to its row.
        if let Some(handle) = row
            .handle
            .as_ref()
            .filter(|h| !h.contains_focused(window, cx))
        {
            window.focus(handle, cx);
        }
        let build = problem_menu(entries);
        row_menu::show_row_menu_with(self, row.id.clone(), position, build, window, cx);
    }

    /// An older raise with the same key is a different incident. Match the exact tag
    /// that the live problem row would snooze before offering its logs or recording.
    pub(in crate::ui) fn alert_live_actions(
        &self,
        menu: PopupMenu,
        tag: &str,
        cx: &App,
    ) -> PopupMenu {
        let problems = self.home_problems(cx);
        for id in problems.row_ids() {
            let Some(row) = problems.row_target(&id) else {
                continue;
            };
            let Some(read) = &row.read else { continue };
            if alert_center::problem_alert(cx, &row.cluster, &read.server, &row.alert.key)
                .is_some_and(|(current, _)| current == tag)
                && self.problem_row_moved(&row, cx).is_none()
            {
                return live_actions(menu, &self.problem_menu_entries(&row, cx));
            }
        }
        menu
    }

    pub(super) fn check_compare_object(
        &self,
        action: &registry::CompareObject,
        cx: &App,
    ) -> Result<(), String> {
        let Some((id, _)) = &action.problem else {
            return self
                .compare_candidates(&action.cluster, cx)
                .can_compare(&action.cluster);
        };
        let row = self.shown_problems(cx).and_then(|list| list.row_target(id));
        if row
            .and_then(|row| self.problem_compare(&row, cx))
            .is_some_and(|(_, current)| current == *action)
        {
            Ok(())
        } else {
            Err("the problem or its healthy comparison changed".into())
        }
    }

    fn problem_compare(
        &self,
        row: &ProblemRowTarget,
        cx: &App,
    ) -> Option<(String, registry::CompareObject)> {
        let workload = row.workload.as_ref()?;
        let candidates = self.compare_candidates(&row.cluster, cx);
        if self.problem_row_moved(row, cx).is_some()
            || self.problem_logs_blocked(&row.cluster, cx).is_some()
            || !candidates
                .clusters
                .iter()
                .any(|c| c.info.name == row.cluster)
        {
            return None;
        }
        let model = self.model.read(cx);
        let peer = candidates.clusters.iter().find(|cluster| {
            let name = &cluster.info.name;
            if name == &row.cluster || self.problem_logs_blocked(name, cx).is_some() {
                return false;
            }
            // Compare reads the peer through its kept feed alone, so it needs one up.
            let kept = model.keep_watching(name).is_some_and(|view| view.feed_up);
            if cluster.paused || !kept || !model.coverage(cluster).watching() {
                return false;
            }
            let Some(feed) = model.core().telemetry(name) else {
                return false;
            };
            let snapshot = &feed.snapshot;
            !feed.stopped
                && !feed.carried
                && feed.generation == cluster.generation
                && snapshot.healthy_workload(workload.kind, &workload.namespace, &workload.name)
        })?;
        Some((
            self.cluster_names(cx).exact(&peer.info.name),
            registry::CompareObject {
                problem: Some((row.id.clone(), peer.info.name.clone())),
                cluster: row.cluster.clone(),
                kind: format!("{}.apps", workload.plural()),
                namespace: Some(workload.namespace.clone()),
                name: workload.name.clone(),
            },
        ))
    }

    fn problem_replay(&self, row: &ProblemRowTarget) -> Option<registry::OpenRecording> {
        let find = |subject: &flint_core::alerts::AlertSubject| {
            crate::ui::since_last_looked::problem_recording(
                subject,
                &row.cluster,
                row.read.as_ref().map(|r| r.server.as_str()),
                row.at_ms,
                self.incident_recordings(),
            )
        };
        // Auto-record follows the owner. A manual recording can follow the pod itself.
        find(&row.alert.key.subject).or_else(|| {
            let direct = flint_core::alerts::AlertKey::of(row.kind, &row.subject, None);
            if row.count != 1 || direct == row.alert.key {
                return None;
            }
            find(&direct.subject)
        })
    }

    /// What the menu of `row` offers now, each entry with its action or why it can't run.
    fn problem_menu_entries(&self, row: &ProblemRowTarget, cx: &App) -> MenuEntries {
        let logs = |previous| {
            self.check_problem_logs(
                &OpenProblemLogs {
                    row: row.id.clone(),
                    previous,
                },
                cx,
            )
            .map(drop)
            .map_err(|e| super::super::detail::reason(&e))
        };
        // Logs can't run because the cluster has no connection to run them on: opening it is
        // the way on, and where a sign-in may run.
        let needs_open = row.logs.is_ok()
            && self.problem_row_moved(row, cx).is_none()
            && self.problem_logs_blocked(&row.cluster, cx).is_some();
        let snooze = row.read.as_ref().and_then(|read| {
            alert_center::problem_alert(cx, &row.cluster, &read.server, &row.alert.key)
        });
        MenuEntries {
            object: format!("{} on {}", row.object, row.shown),
            here: !self.home_shown(cx) && self.set_dashboard().is_none(),
            open: row.open.clone(),
            needs_open,
            logs: row
                .logs
                .as_ref()
                .map(drop)
                .map_err(|why| (*why).to_owned())
                .and(logs(false)),
            previous: row.has_previous().then(|| logs(true)),
            across: self.across_entry(&row.id, cx),
            row: row.id.clone(),
            replay: self.problem_replay(row),
            compare: self.problem_compare(row, cx),
            record: row.record.clone(),
            investigate: self
                .problem_prompt(
                    &InvestigateProblem {
                        row: row.id.clone(),
                    },
                    cx,
                )
                .map(drop)
                .map_err(|e| super::super::detail::reason(&e)),
            snooze,
        }
    }
}

/// What a problem row's menu shows, worked out when it opens.
#[derive(Clone, Debug)]
struct MenuEntries {
    /// "Deployment demo/web on west".
    object: String,
    row: String,
    open: registry::OpenCrossClusterProblem,
    /// The row is on its cluster's own Overview, which opens the object as a click there does.
    here: bool,
    /// The cluster must be opened for its logs: Open says so.
    needs_open: bool,
    logs: Result<(), String>,
    /// `None` for a row with no previous instance to read (a workload's).
    previous: Option<Result<(), String>>,
    /// Its workload's logs merged across clusters (#1345): the label and whether it can run.
    /// `None` for a row with no other cluster to merge.
    across: Option<(String, Result<(), String>)>,
    replay: Option<registry::OpenRecording>,
    compare: Option<(String, registry::CompareObject)>,
    record: Option<registry::RecordObject>,
    investigate: Result<(), String>,
    /// The inbox entry the problem raised, and whether it is snoozed.
    snooze: Option<(String, bool)>,
}

/// An entry that runs `action`, or says why it can't.
fn entry(label: &str, ready: &Result<(), String>, action: impl Action + Clone) -> PopupMenuItem {
    match ready {
        Ok(()) => PopupMenuItem::new(label.to_owned()).on_click(registry::on_click(action)),
        Err(why) => PopupMenuItem::new(format!("{label} unavailable: {why}")).disabled(true),
    }
}

/// Logs and recording require a live problem row with its original connection and object pins.
fn live_actions(menu: PopupMenu, e: &MenuEntries) -> PopupMenu {
    let mut menu = menu.item(entry(
        "Logs",
        &e.logs,
        OpenProblemLogs {
            row: e.row.clone(),
            previous: false,
        },
    ));
    if let Some(previous) = &e.previous {
        menu = menu.item(entry(
            "Previous Logs",
            previous,
            OpenProblemLogs {
                row: e.row.clone(),
                previous: true,
            },
        ));
    }
    if let Some((label, ready)) = &e.across {
        menu = menu.item(entry(
            label,
            ready,
            OpenProblemLogsAcross { row: e.row.clone() },
        ));
    }
    if let Some(record) = &e.record {
        menu = menu.item(PopupMenuItem::new("Record").on_click(registry::on_click(record.clone())));
    }
    menu
}

/// The builder of a problem row's menu.
fn problem_menu(entries: MenuEntries) -> RowMenu {
    Rc::new(move |menu: PopupMenu, _, _| {
        let e = &entries;
        let open = if e.needs_open {
            "Open the cluster"
        } else {
            "Open"
        };
        let open = PopupMenuItem::new(open);
        let open = if e.here {
            open.on_click(registry::on_click(e.open.object.clone()))
        } else {
            open.on_click(registry::on_click(e.open.clone()))
        };
        let menu = menu.label(e.object.clone()).item(open);
        let mut menu = live_actions(menu, e);
        if let Some(action) = &e.replay {
            menu = menu
                .item(PopupMenuItem::new("Replay").on_click(registry::on_click(action.clone())));
        }
        if let Some((peer, action)) = &e.compare {
            menu = menu.item(
                PopupMenuItem::new(format!("Compare with {peer}"))
                    .on_click(registry::on_click(action.clone())),
            );
        }
        menu = menu.item(entry(
            "Investigate with agent (copies a prompt)",
            &e.investigate,
            InvestigateProblem { row: e.row.clone() },
        ));
        menu = menu.item(
            PopupMenuItem::new("Suppress problem…")
                .on_click(registry::on_click(SuppressProblem { row: e.row.clone() })),
        );
        match &e.snooze {
            None => menu.item(
                PopupMenuItem::new("Snooze unavailable: no alert is open for this problem")
                    .disabled(true),
            ),
            Some((tag, true)) => menu.item(
                PopupMenuItem::new("Unsnooze")
                    .on_click(registry::on_click(UnsnoozeAlert { tag: tag.clone() })),
            ),
            Some((tag, false)) => SNOOZE_HOURS.into_iter().fold(menu, |menu, hours| {
                menu.item(PopupMenuItem::new(format!("Snooze {hours} h")).on_click(
                    registry::on_click(SnoozeAlert {
                        tag: tag.clone(),
                        hours,
                    }),
                ))
            }),
        }
    })
}

struct SuppressionForm {
    reason: Entity<InputState>,
    hours: Entity<InputState>,
    who: Entity<InputState>,
    namespace: Option<String>,
    all: bool,
    error: Option<String>,
}

impl Render for SuppressionForm {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let mut fields = v_flex()
            .gap_2()
            .child("Reason")
            .child(Input::new(&self.reason))
            .child("Suppressed by")
            .child(Input::new(&self.who))
            .child("Duration in hours")
            .child(Input::new(&self.hours));
        if let Some(ns) = &self.namespace {
            fields = fields.child(
                Checkbox::new("suppress-namespace")
                    .label(format!("All problems of this kind in {ns}"))
                    .checked(self.all)
                    // not-an-action: a form field; the Suppress button performs the action
                    .on_click(cx.listener(|form, _, _, cx| {
                        form.all = !form.all;
                        cx.notify();
                    })),
            );
        }
        fields.children(self.error.clone())
    }
}

fn suppression_scope(
    subject: &ProblemSubject,
    owner: Option<&ProblemOwner>,
    count: usize,
    all_in_namespace: bool,
) -> Scope {
    let ns = namespace(subject);
    if let Some(ns) = ns.filter(|_| all_in_namespace) {
        return Scope::Namespace(ns.to_owned());
    }
    match owner {
        Some(owner) if count > 1 => Scope::Owner {
            namespace: ns.unwrap_or_default().to_owned(),
            owner: owner.clone(),
        },
        _ => Scope::Object(subject.clone()),
    }
}

impl Workspace {
    fn ask_suppress(
        &mut self,
        action: &SuppressProblem,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Ok(row) = self.problem_row::<SuppressProblem>(&action.row, cx) else {
            return;
        };
        if let Some(why) = self.problem_row_moved(&row, cx) {
            self.refuse(why, cx);
            return;
        }
        let Some(read) = &row.read else { return };
        let server = read.server.clone();
        let reason = cx.new(|cx| InputState::new(window, cx));
        let hours = cx.new(|cx| InputState::new(window, cx).default_value("24"));
        let user = std::env::var("USER")
            .or_else(|_| std::env::var("USERNAME"))
            .unwrap_or_default();
        let who = cx.new(|cx| InputState::new(window, cx).default_value(user));
        let form = cx.new(|_| SuppressionForm {
            reason: reason.clone(),
            hours,
            who,
            namespace: namespace(&row.subject).map(str::to_owned),
            all: false,
            error: None,
        });
        let target = if row.owner.is_some() && row.count > 1 {
            format!("All {} problems for {}", row.count, row.object)
        } else {
            row.object.clone()
        };
        let dialog = DialogText {
            title: "Suppress problem".into(),
            text: format!(
                "{target} on {} · {}. Hidden locally from counts and alerts until expiry.",
                row.shown, row.alert.summary
            ),
            ok: "Suppress".into(),
            cancel: "Cancel".into(),
            id: "suppress-problem",
            default_cancel: false,
        };
        let workspace = cx.weak_entity();
        confirm::open_with(
            window,
            cx,
            dialog,
            Some(form.clone().into()),
            move |_, cx| {
                let draft = form.read(cx);
                let reason = draft.reason.read(cx).value().trim().to_owned();
                let who = draft.who.read(cx).value().trim().to_owned();
                let hours = draft.hours.read(cx).value().trim().parse::<u32>();
                let Some(expires_at) = hours
                    .ok()
                    .filter(|h| *h > 0 && !reason.is_empty() && !who.is_empty())
                    .and_then(|h| {
                        jiff::Timestamp::now()
                            .checked_add(jiff::SignedDuration::from_secs(i64::from(h) * 3600))
                            .ok()
                    })
                else {
                    form.update(cx, |draft, cx| {
                        draft.error = Some(
                            "Enter a reason, a name and a valid duration in whole hours.".into(),
                        );
                        cx.notify();
                    });
                    return false;
                };
                let scope =
                    suppression_scope(&row.subject, row.owner.as_ref(), row.count, draft.all);
                let rule = Suppression {
                    cluster: row.cluster.clone(),
                    server: server.clone(),
                    scope,
                    kind: row.kind,
                    reason,
                    who,
                    expires_at,
                };
                let _ = workspace.update(cx, |ws, cx| ws.save_suppression(&row, rule, cx));
                true
            },
        );
        reason.update(cx, |input, cx| input.focus(window, cx));
    }

    fn save_suppression(
        &mut self,
        row: &ProblemRowTarget,
        rule: Suppression,
        cx: &mut Context<Self>,
    ) {
        if let Some(why) = self.problem_row_moved(row, cx) {
            self.refuse(why, cx);
            return;
        }
        let core = self.model.read(cx).core().clone();
        let save = cx.background_spawn(async move { core.suppress_problem(rule) });
        cx.spawn(async move |ws, cx| {
            let result = save.await;
            let _ = ws.update(cx, |ws, cx| {
                if result.is_err() {
                    ws.refuse(SAVE_FAILED.into(), cx);
                }
                cx.notify();
            });
        })
        .detach();
    }
}
