//! Fleet actions from a cluster set's row (#705, #450, UP-100, UP-101): restart, scale, apply
//! YAML to or delete the selected object on every member of the running set.
//!
//! The flow: the action (for Scale, a replica count; for Apply YAML, the manifest, opened from
//! the selected object without what one cluster's copy carries), then the core's preview
//! ([`flint_core::CoreHandle::preview_fleet`]), which reviews and server-dry-runs it on each
//! member through the write gate, bound to that member. One confirmation shows a line per
//! member, acting or left out and why, and names the members it runs on. The run
//! ([`flint_core::CoreHandle::run_fleet`]) goes one member at a time, asks the gate again before
//! each request, never retries, and stops at the first failure; its dialog shows each member's
//! result as it ends. The confirmation ([`plan`]) can put one member first and end the run after
//! it; the rest is then Continue's, reviewed and confirmed anew.
//!
//! Nothing here decides access. A member is left out before the preview when its row could not
//! be acted on (it left its admitted server, is paused, not connected or protected), and after
//! it when its review or dry run was refused: a left-out member gets no request, and the plan and
//! the report say why. The members that passed are then listed, to leave more out, unless they
//! were chosen one by one before the preview (Home's list).
//! Locked members stay locked; there is no unlock here. The confirmation holds only while every
//! acting member keeps the connection it was planned on, and each member's object is claimed
//! while the run goes, as a single-cluster write claims it.
//!
//! A run belongs to its window ([`FleetRun`], #1066). Closing its results only hides them: the
//! run goes on, a strip says where it is, and Show Fleet Run Report opens the results again,
//! also once it has ended. It never outlives what was confirmed: it stops before its next member
//! once it is stopped, once any acting member's connection is no longer the one it was reviewed
//! on (the core checks that itself right before each member's turn; this window's watch only
//! says so sooner), or once its window closes, which asks first while it goes. Continue with the
//! remaining members is a new run, on the same cluster set only: they are reviewed and dry-run
//! again, and confirmed again.
//!
//! Home's problem list starts the same flow on the clusters it shows a workload's problem on
//! ([`home`], UP-103), with no set open; Continue of such a run plans on those clusters as they
//! were admitted from Home. Those only kept watching are connected first ([`connect`]), and let
//! go of once the run ends or the flow is left.

// module-tests: fleet_tests.rs

#[path = "fleet_home.rs"]
pub(in crate::ui) mod home;

#[path = "fleet_connect_view.rs"]
pub(in crate::ui) mod connect;

#[path = "fleet_plan_view.rs"]
pub(in crate::ui) mod plan;

use std::cell::{Cell, RefCell};
use std::rc::{Rc, Weak};
use std::sync::atomic::{AtomicU64, Ordering};

use flint_core::action_kinds;
use flint_core::display::single_line;
use flint_core::fleet::{
    FleetAction, FleetCancel, FleetManifest, FleetObject, FleetPlan, FleetPreview, FleetResult,
    FleetSkip, FleetStatus,
};
use flint_core::fleet_connect::FleetConnection;
use flint_core::handle::{AdmittedMember, ConnectionIdentity};
use gpui_kit::base::TestSupportExt as _;
use gpui_kit::component::button::Button;
use gpui_kit::component::checkbox::Checkbox;
use gpui_kit::component::input::{Editor, EditorState, InputState};
use gpui_kit::component::{
    ActiveTheme as _, Disableable as _, Sizable as _, Theme, h_flex, v_flex,
};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;

use super::cluster_tag::mark_chip;
use super::clusters::ClustersModel;
use super::confirm::{self, ConfirmState, DialogText};
use super::detail::{DetailView, protected_reason};
use super::fleet_plan::{
    FleetChoice, Outcome, Plan, ResultLine, RunAbout, TargetRow, continued, current, ended,
    ended_badly, leave_out_changed, nothing_to_run, pause_after_first, plan_lines, record,
    remaining, result_lines, run_dialog, run_notes, running_write, stop_took_effect, strip_text,
    summary, target_rows, targets_dialog, targets_state,
};
use super::notice::notice_with;
use super::registry::{
    self, Bind, ContinueFleetRun, DismissFleetRun, EditFleetManifestAgain, OnView, ShowFleetRun,
    StopFleetRun, ToggleFleetTarget,
};
use super::resource_actions::{
    ResourceAction, WriteKey, claim, offered_for, parse_replicas, release, review_dropped,
    scale_field,
};
use super::row_menu::Availability;
use super::validated_field::ValidatedField;
use super::workspace::OpenSet;
use super::workspace::Workspace;
use super::write_binding::{ConnectionGuard, connection_changed_text};
use super::write_follow;
use super::write_notices::{self, Written};

/// Whether `choice` can run on the selected row now, and why not: what the row menu shows, the
/// guards check, and the handler checks again.
pub(in crate::ui) fn available(ws: &Workspace, choice: FleetChoice, cx: &App) -> Availability {
    free_members(ws, cx)?;
    let detail = ws.shown_detail(cx)?;
    available_on(ws, detail.read(cx), choice, cx)
}

/// The open set's members, with no fleet run going in the window.
fn free_members(ws: &Workspace, cx: &App) -> Result<Vec<(AdmittedMember, Option<String>)>, String> {
    if ws.fleet_run.as_ref().is_some_and(|run| run.is_running(cx)) {
        return Err("a fleet run is still going in this window".to_owned());
    }
    ws.set_members_to_act_on(cx)
        .ok_or_else(|| "no cluster set is open".to_owned())
}

/// [`available`] for the row whose menu is open, which is on screen
/// ([`super::resource_actions::check_on`]).
pub(in crate::ui) fn available_on(
    ws: &Workspace,
    detail: &DetailView,
    choice: FleetChoice,
    cx: &App,
) -> Availability {
    let members = free_members(ws, cx)?;
    let object = detail.object();
    if !members.iter().any(|(m, _)| m.context() == object.cluster) {
        return Err("the selected row is not from the open cluster set".to_owned());
    }
    match choice.resource_action() {
        Some(action) => {
            let deletable = action == ResourceAction::Delete
                && ws.kind_deletable(&object.cluster, &object.kind, cx);
            // A set's members may define a custom resource differently: built-in kinds only.
            let scalable = action_kinds::scales_built_in(&object.kind);
            if !offered_for(&object.kind, scalable, deletable, None, None, None).contains(&action) {
                return Err(format!("{} has no such action", object.kind_label));
            }
        }
        // Its manifest opens from the selected object, so that object must be readable, and
        // still the one shown.
        None if detail.is_gone() || detail.edit_moved() => {
            return Err("the selected object changed; open it again".to_owned());
        }
        None if detail.is_secret() => {
            return Err(
                "Secret values are hidden, so a Secret cannot be applied across the set".to_owned(),
            );
        }
        None if !detail.has_loaded_object() => {
            return Err("the object is not loaded".to_owned());
        }
        None => {}
    }
    Ok(())
}

/// A refusal of `choice`, as the error line says it.
fn refusal(choice: FleetChoice, why: &str) -> String {
    let why = why.trim_end();
    // A reason cut short ends in "…", which ends the sentence too.
    let end = if why.ends_with(['.', '!', '?', '…']) {
        ""
    } else {
        "."
    };
    format!("{}: {why}{end}", choice.cant())
}

/// The selected row's object, as every member is asked about it.
fn fleet_object(ws: &Workspace, cx: &App) -> Option<FleetObject> {
    let detail = ws.detail_view()?;
    let object = detail.read(cx).object();
    Some(FleetObject {
        kind: object.kind.clone(),
        namespace: object.namespace.clone(),
        name: object.name.clone(),
    })
}

/// The set's members split before any request: the ones to preview, each with a guard on the
/// connection it has now, and the ones left out, with why.
#[derive(Clone)]
struct Planned {
    /// Every member, in the set's order.
    order: Vec<String>,
    acting: Vec<AdmittedMember>,
    guards: Vec<ConnectionGuard>,
    refused: Vec<(String, String)>,
    /// Each member and the uid shown of the object there (the selected row's, or each Home row's
    /// that says one): that member's review is bound to it.
    shown: Vec<(String, String)>,
    /// Each member and the connection it was drawn on (Home's), which the core holds its review
    /// to: a member the core has on another connection is refused before its review.
    drawn: Vec<(String, ConnectionIdentity)>,
    /// Where it was started from.
    origin: Origin,
    /// Whether its members were chosen one by one before the preview, so they are not asked
    /// about again after it.
    chosen: bool,
    /// What keeps its clusters connected, for those connected for this action alone: they are let
    /// go of with the last dialog or request that holds it.
    connection: Option<Rc<FleetConnection>>,
    /// The ended run it continues, if it is a Continue.
    continues: Option<Continues>,
}

/// Where a fleet action was started, which says where Continue may plan the members left.
#[derive(Clone)]
enum Origin {
    /// From a row of this cluster set.
    Set(Option<OpenSet>),
    /// From Home's problem list, on these clusters as they were admitted then, each with the
    /// connection Home drew it on and the uid its row showed: Continue plans on them as they
    /// were, refused for any whose connection is no longer that one, even at the same server.
    Home(Vec<home::HomeMember>),
}

impl Origin {
    /// How a dialog before the preview says where it runs.
    fn across(&self) -> &'static str {
        match self {
            Origin::Set(_) => "across the set",
            Origin::Home(_) => "on these clusters",
        }
    }
}

/// A Continue's hold on the ended run it continues, from its review to its run: while one is
/// held, Continue is not offered again, and its run starts only while that run is still the
/// window's.
#[derive(Clone)]
struct Continues {
    run: u64,
    _held: Rc<()>,
}

impl Planned {
    /// Takes `cluster` out of those that act, because of `why`. One left out already keeps why.
    fn leave_out(&mut self, cluster: &str, why: String) {
        if let Some(at) = self.acting.iter().position(|m| m.context() == cluster) {
            self.acting.remove(at);
            self.guards.remove(at);
            self.refused.push((cluster.to_owned(), why));
        }
    }

    /// A guard that holds while every acting member keeps its connection.
    fn guard(&self) -> ConnectionGuard {
        ConnectionGuard::all(self.guards.clone())
    }

    /// A guard that holds while each of `clusters`, the members a step will still write, keeps
    /// its connection: one left out after its dry run, or unchecked, no longer holds a dialog
    /// (#1160). With none of them acting, nothing is written from that step, and it holds as
    /// [`Self::guard`] does.
    fn guard_of(&self, clusters: &[String]) -> ConnectionGuard {
        let guards: Vec<ConnectionGuard> = self
            .member_guards()
            .into_iter()
            .filter(|(cluster, _)| clusters.contains(cluster))
            .map(|(_, guard)| guard)
            .collect();
        if guards.is_empty() {
            return self.guard();
        }
        ConnectionGuard::all(guards)
    }

    /// Each acting member with the guard on the connection it is planned on.
    fn member_guards(&self) -> Vec<(String, ConnectionGuard)> {
        self.acting
            .iter()
            .map(|m| m.context().to_owned())
            .zip(self.guards.iter().cloned())
            .collect()
    }
}

/// The open set's members split for `object`. With `only`, just those clusters, in that order:
/// one no longer in the open set is left out, and says so.
fn plan_members(
    ws: &Workspace,
    object: &FleetObject,
    only: Option<&[String]>,
    cx: &App,
) -> Planned {
    let names = ws.cluster_names(cx);
    // The shown object binds its member's review only while it is the object acted on.
    let shown = ws.detail_view().and_then(|detail| {
        let shown = detail.read(cx).object();
        let same = shown.kind == object.kind
            && shown.namespace == object.namespace
            && shown.name == object.name;
        (same && !shown.uid.is_empty()).then(|| (shown.cluster.to_string(), shown.uid.to_string()))
    });
    let shown: Vec<_> = shown.into_iter().collect();
    let members = ws.set_members_to_act_on(cx).unwrap_or_default();
    let origin = Origin::Set(ws.open_set_identity());
    let Some(only) = only else {
        return plan_from(ws, &names, members, shown, origin, cx);
    };
    let chosen = only
        .iter()
        .filter_map(|cluster| members.iter().find(|(m, _)| m.context() == cluster))
        .cloned()
        .collect();
    let mut planned = plan_from(ws, &names, chosen, shown, origin, cx);
    for cluster in only {
        if !planned.order.contains(cluster) {
            let why = "it is no longer in the open cluster set".to_owned();
            planned.refused.push((cluster.clone(), why));
        }
    }
    // In the order asked for, those gone too.
    planned.order = only.to_vec();
    planned
}

/// `members` split into those that act and those left out, with why. A set's member is held to
/// its set row too; one from Home only to its own cluster's checks, with no set row in between.
fn plan_from(
    ws: &Workspace,
    names: &flint_core::display::ClusterNames,
    members: Vec<(AdmittedMember, Option<String>)>,
    shown: Vec<(String, String)>,
    origin: Origin,
    cx: &App,
) -> Planned {
    let mut planned = Planned {
        order: Vec::new(),
        acting: Vec::new(),
        guards: Vec::new(),
        refused: Vec::new(),
        shown,
        drawn: Vec::new(),
        origin,
        chosen: false,
        connection: None,
        continues: None,
    };
    for (member, why) in members {
        let cluster = member.context().to_owned();
        planned.order.push(cluster.clone());
        let why = why
            .or_else(|| match &planned.origin {
                Origin::Set(_) => ws.sessions_blocked(&cluster, cx),
                Origin::Home(_) => ws.home_member_blocked(&member, cx),
            })
            .or_else(|| ws.writes_paused_why(&cluster, cx))
            .or_else(|| {
                ws.is_protected(&cluster, cx)
                    .then(|| protected_reason(&names.exact(&cluster)))
            });
        match (why, ws.connection_guard(&cluster, cx)) {
            (Some(why), _) => planned.refused.push((cluster, why)),
            (None, None) => {
                let why = format!("{} has no settled connection", names.exact(&cluster));
                planned.refused.push((cluster, why));
            }
            (None, Some(guard)) => {
                planned.acting.push(member);
                planned.guards.push(guard);
            }
        }
    }
    planned
}

/// Runs `choice` on the selected row across the open set: the replica count first for Scale,
/// then the preview and its confirmation.
pub(in crate::ui) fn request(
    ws: &mut Workspace,
    choice: FleetChoice,
    window: &mut Window,
    cx: &mut Context<Workspace>,
) {
    let refuse = |ws: &mut Workspace, why: &str, cx: &mut Context<Workspace>| {
        ws.refuse(refusal(choice, why), cx)
    };
    if let Err(why) = available(ws, choice, cx) {
        refuse(ws, &why, cx);
        return;
    }
    let Some(object) = fleet_object(ws, cx) else {
        return;
    };
    let planned = plan_members(ws, &object, None, cx);
    if planned.acting.is_empty() {
        let names = ws.cluster_names(cx);
        let lines = plan_lines(&planned.order, &planned.refused, None, |c| names.exact(c));
        // Says only why: there is nothing to confirm.
        let text = nothing_to_run(choice, &object, &lines);
        confirm::open(window, cx, text, |_, _| {});
        return;
    }
    match choice {
        FleetChoice::RolloutRestart => {
            start_preview(ws, planned, FleetAction::RolloutRestart, object, window, cx)
        }
        FleetChoice::Delete => start_preview(ws, planned, FleetAction::Delete, object, window, cx),
        FleetChoice::Scale => ask_replicas(planned, object, window, cx),
        FleetChoice::ApplyYaml => {
            let manifest = ws.detail_view().and_then(|d| d.read(cx).manifest_yaml());
            match manifest {
                Some(Ok(yaml)) => ask_manifest(planned, object, yaml, window, cx),
                Some(Err(why)) => refuse(ws, &why, cx),
                None => refuse(ws, "the object is not loaded", cx),
            }
        }
    }
}

/// Which object a dialog before the preview is about.
fn object_lines(object: &FleetObject) -> Vec<String> {
    let mut lines = Vec::new();
    if let Some(namespace) = &object.namespace {
        lines.push(format!(
            "Namespace: {}",
            flint_core::display::single_line(namespace)
        ));
    }
    lines.push(format!(
        "Object: {}",
        flint_core::display::single_line(&format!("{} {}", object.kind, object.name))
    ));
    lines
}

fn scale_dialog(object: &FleetObject, members: usize, origin: &Origin) -> DialogText {
    let name = confirm::title_name(&flint_core::display::single_line(&object.name));
    DialogText {
        title: format!("Scale {name} {}", origin.across()),
        text: format!(
            "The replica count for each of the {members} clusters it can run on. The next step \
             shows each cluster's change to confirm.\n\n{}",
            object_lines(object).join("\n")
        ),
        ok: "Continue".into(),
        cancel: "Cancel".into(),
        id: "fleet-scale-description",
        default_cancel: false,
    }
}

fn ask_replicas(
    planned: Planned,
    object: FleetObject,
    window: &mut Window,
    cx: &mut Context<Workspace>,
) {
    let input = cx.new(|cx| InputState::new(window, cx).placeholder("Replicas"));
    let field = scale_field(input, cx);
    let text = scale_dialog(&object, planned.acting.len(), &planned.origin);
    let pinned = object_lines(&object).len();
    let guard = planned.guard();
    let this = cx.weak_entity();
    let focused = field.clone();
    let content = field.clone().into();
    let planned = Rc::new(RefCell::new(Some(planned)));
    let on_ok = move |window: &mut Window, cx: &mut App| {
        let Some(to) = ValidatedField::checked(&field, cx, |typed, _| parse_replicas(typed)) else {
            return false;
        };
        let Some(planned) = planned.borrow_mut().take() else {
            return true;
        };
        let object = object.clone();
        let action = FleetAction::Scale { to };
        let _ = this.update(cx, |ws, cx| {
            start_preview(ws, planned, action, object, window, cx)
        });
        true
    };
    confirm::open_pinned_guarded(window, cx, text, pinned, Some(content), guard, on_ok);
    ValidatedField::focus(&focused, window, cx);
}

/// The manifest Apply YAML sends to every member, as typed, and why the last Review could not
/// start.
pub(in crate::ui) struct ManifestField {
    pub(in crate::ui) editor: Entity<EditorState>,
    pub(in crate::ui) error: Option<String>,
}

impl Render for ManifestField {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        v_flex()
            .gap_1()
            .child(
                div()
                    .id("fleet-manifest")
                    .h(px(320.))
                    .border_1()
                    .border_color(theme.border)
                    .rounded(theme.radius)
                    .child(Editor::new(&self.editor).bordered(false).h_full())
                    .test_support(),
            )
            .when_some(self.error.clone(), |el, error| {
                el.child(
                    div()
                        .id("fleet-manifest-error")
                        .aria_label(error.clone())
                        .text_xs()
                        .text_color(theme.danger)
                        .child(error)
                        .test_support(),
                )
            })
    }
}

fn manifest_dialog(object: &FleetObject, members: usize) -> DialogText {
    let name = confirm::title_name(&flint_core::display::single_line(&object.name));
    DialogText {
        title: format!("Apply YAML to {name} across the set"),
        text: format!(
            "One manifest for each of the {members} members it can run on: it replaces the \
             object where it exists and creates it where it does not. Review dry-runs it on \
             each member; the next step shows each member's change to confirm.\n\n{}",
            object_lines(object).join("\n")
        ),
        ok: "Review".into(),
        cancel: "Cancel".into(),
        id: "fleet-manifest-description",
        default_cancel: false,
    }
}

fn ask_manifest(
    planned: Planned,
    object: FleetObject,
    yaml: String,
    window: &mut Window,
    cx: &mut Context<Workspace>,
) {
    let editor = cx.new(|cx| {
        let mut state = EditorState::new(window, cx)
            .language("yaml")
            .line_number(true)
            .soft_wrap(false);
        state.set_value(yaml, window, cx);
        state
    });
    let field = cx.new(|_| ManifestField {
        editor: editor.clone(),
        error: None,
    });
    let text = manifest_dialog(&object, planned.acting.len());
    let pinned = object_lines(&object).len();
    let guard = planned.guard();
    let this = cx.weak_entity();
    let content = field.clone().into();
    let planned = Rc::new(RefCell::new(Some(planned)));
    let on_ok = move |window: &mut Window, cx: &mut App| {
        let typed = field.read(cx).editor.read(cx).value().to_string();
        if typed.trim().is_empty() {
            field.update(cx, |f, cx| {
                f.error = Some("Type the manifest to apply.".to_owned());
                cx.notify();
            });
            return false;
        }
        let Some(planned) = planned.borrow_mut().take() else {
            return true;
        };
        let object = object.clone();
        let action = FleetAction::ApplyYaml {
            manifest: FleetManifest::new(typed),
        };
        let _ = this.update(cx, |ws, cx| {
            start_preview(ws, planned, action, object, window, cx)
        });
        true
    };
    confirm::open_pinned_guarded(window, cx, text, pinned, Some(content), guard, on_ok);
    editor.update(cx, |editor, cx| editor.focus(window, cx));
}

/// Has the core review and dry-run `action` on every acting member; the confirmation opens with
/// the result.
fn start_preview(
    ws: &mut Workspace,
    planned: Planned,
    action: FleetAction,
    object: FleetObject,
    window: &mut Window,
    cx: &mut Context<Workspace>,
) {
    let choice = FleetChoice::from(&action);
    let plan = FleetPlan::new(action, object.clone(), planned.acting.clone()).and_then(|plan| {
        // A member is held to the object shown there, by uid, and to the connection it was
        // drawn on. A member left out before the preview is not reviewed at all.
        let acts = |cluster: &str| planned.acting.iter().any(|m| m.context() == cluster);
        let plan = planned
            .shown
            .iter()
            .filter(|(cluster, _)| acts(cluster))
            .try_fold(plan, |plan, (cluster, uid)| {
                plan.with_shown_uid(cluster, uid)
            })?;
        planned
            .drawn
            .iter()
            .filter(|(cluster, _)| acts(cluster))
            .try_fold(plan, |plan, (cluster, connection)| {
                plan.with_drawn_connection(cluster, connection.clone())
            })
    });
    let plan = match plan {
        Ok(plan) => plan,
        Err(error) => {
            ws.refuse(refusal(choice, &error.to_string()), cx);
            return;
        }
    };
    let preview = ws.core(cx).preview_fleet(plan);
    let handle = window.window_handle();
    let task = cx.spawn(async move |this, cx| {
        let preview = preview.await;
        let _ = cx.update_window(handle, |_, window, cx| {
            let _ = this.update(cx, |ws, cx| {
                previewed(ws, planned, object, preview, window, cx)
            });
        });
    });
    ws.set_write_review(task);
}

fn previewed(
    ws: &mut Workspace,
    planned: Planned,
    object: FleetObject,
    mut preview: FleetPreview,
    window: &mut Window,
    cx: &mut Context<Workspace>,
) {
    // A member whose review or dry run failed is left out at once: it gets no request, and the
    // plan and the report say why.
    preview.drop_refused();
    // A preview that comes back from another connection of a member it would write is not
    // offered, whatever it says. A member left out is not held to its connection.
    if !planned.guard_of(&will_run(&preview)).holds(cx) {
        ws.refuse_held(connection_changed_text(), cx);
        return;
    }
    if dropped_out_of_sight(ws, &planned, &object, cx) {
        return;
    }
    if lists_targets(&planned, &preview) {
        choose_targets(ws, planned, object, preview, window, cx);
        return;
    }
    confirm_plan(ws, planned, object, preview, window, cx);
}

/// Whether what `planned` was asked for on left the screen, so no question opens about it: says
/// so then. From a set's row, that row must still be the one shown, as for one cluster's review;
/// from Home, Home must be in front. A Continue is about no row: its strip offers it over any
/// view, but not from behind Settings.
fn dropped_out_of_sight(
    ws: &mut Workspace,
    planned: &Planned,
    object: &FleetObject,
    cx: &mut Context<Workspace>,
) -> bool {
    let in_sight = match &planned.origin {
        _ if planned.continues.is_some() => !ws.settings_open(),
        Origin::Set(_) => row_in_sight(ws, planned, object, cx),
        Origin::Home(_) => ws.home_in_front(cx),
    };
    if !in_sight {
        ws.refuse(review_dropped(&object.name), cx);
    }
    !in_sight
}

/// Whether the row a set's action was asked for on is on screen, and still the one selected.
fn row_in_sight(ws: &Workspace, planned: &Planned, object: &FleetObject, cx: &App) -> bool {
    let Ok(detail) = ws.shown_detail(cx) else {
        return false;
    };
    let shown = detail.read(cx).object();
    shown.kind == object.kind
        && shown.namespace == object.namespace
        && shown.name == object.name
        && planned
            .shown
            .iter()
            .all(|(cluster, uid)| *shown.cluster == **cluster && *shown.uid == **uid)
}

/// Whether the members are listed before the plan, to leave more out: not when they were chosen
/// one by one already, nor when none is left to choose, where the plan only says why. An apply's
/// list is shown even then: its manifest can be edited from there.
fn lists_targets(planned: &Planned, preview: &FleetPreview) -> bool {
    !planned.chosen
        && (matches!(preview.action(), FleetAction::ApplyYaml { .. })
            || !will_run(preview).is_empty())
}

/// The members `preview` would still write: neither refused nor left out.
fn will_run(preview: &FleetPreview) -> Vec<String> {
    preview
        .entries()
        .iter()
        .filter(|entry| entry.will_run())
        .map(|entry| entry.cluster().to_owned())
        .collect()
}

/// The target list of a fleet action: each member with its dry run, to keep in the run or
/// leave out, the failed ones left out already. Its confirmation goes on to the plan for the
/// members chosen; nothing runs from here.
fn choose_targets(
    ws: &mut Workspace,
    planned: Planned,
    object: FleetObject,
    preview: FleetPreview,
    window: &mut Window,
    cx: &mut Context<Workspace>,
) {
    let names = ws.cluster_names(cx);
    let lines = plan_lines(&planned.order, &planned.refused, Some(&preview), |c| {
        names.exact(c)
    });
    let this = cx.weak_entity();
    // An apply can go back to its manifest, as typed, to fix what a dry run refused.
    let on_edit: Option<EditAgain> = match preview.action() {
        FleetAction::ApplyYaml { manifest } => {
            let draft = manifest.as_str().to_owned();
            let (planned, object, this) = (planned.clone(), object.clone(), this.clone());
            Some(Rc::new(move |window: &mut Window, cx: &mut App| {
                confirm::close_newest(window, cx);
                // The manifest is for every member planned: not once one of them changed.
                if !planned.guard().holds(cx) {
                    let this = this.clone();
                    window.defer(cx, move |_, cx| {
                        let _ =
                            this.update(cx, |ws, cx| ws.refuse_held(connection_changed_text(), cx));
                    });
                    return;
                }
                let (planned, object, draft) = (planned.clone(), object.clone(), draft.clone());
                let this = this.clone();
                window.defer(cx, move |window, cx| {
                    let _ =
                        this.update(cx, |_, cx| ask_manifest(planned, object, draft, window, cx));
                });
            }))
        }
        _ => None,
    };
    // Each member's mark is beside its own row, so a row's choice and a failed dry run cannot be
    // read against another's; the dialog itself marks none.
    let marks = planned.guard();
    let model = ws.clusters_model();
    let targets = cx.new(|cx| {
        FleetTargets::new(target_rows(&lines), on_edit, marks, cx).held_to(
            planned.member_guards(),
            &model,
            cx,
        )
    });
    // Held to the members chosen now: one unchecked may reconnect, and is then left out for good.
    // With none that could be chosen, nothing can be written from here, and it holds as the
    // plan does.
    let guard = if will_run(&preview).is_empty() {
        planned.guard().marking_only(Vec::new())
    } else {
        let read = targets.clone();
        ConnectionGuard::held_while(move |cx| read.read(cx).chosen_hold(cx))
    };
    let text = targets_dialog(preview.action(), &object);
    let read = targets.clone();
    let state = move |cx: &App| {
        let (note, blocked) = targets_state(&read.read(cx).rows);
        ConfirmState { note, blocked }
    };
    let content = targets.clone().into();
    let held = Rc::new(RefCell::new(Some((planned, object, preview))));
    let on_ok = move |window: &mut Window, cx: &mut App| {
        let Some((planned, object, mut preview)) = held.borrow_mut().take() else {
            return true;
        };
        // Every failed member stays out; every member not chosen is left out too.
        preview.drop_refused();
        for row in &targets.read(cx).rows {
            preview.set_dropped(&row.cluster, !row.chosen);
        }
        let this = this.clone();
        // Once this list has closed: the plan is a dialog of its own.
        window.defer(cx, move |window, cx| {
            let _ = this.update(cx, |ws, cx| {
                confirm_plan(ws, planned, object, preview, window, cx)
            });
        });
        true
    };
    confirm::open_gated_guarded(window, cx, text, content, guard, state, on_ok);
}

/// The tallest a target list is drawn: past it, it scrolls.
const TARGETS_HEIGHT: f32 = 280.;

/// Goes back from a target list to the manifest editor.
type EditAgain = Rc<dyn Fn(&mut Window, &mut App)>;

/// The target list of a fleet action: a checkbox per member. Each checkbox performs a
/// registered action from this view's focus, as the drain options do.
pub(in crate::ui) struct FleetTargets {
    focus: FocusHandle,
    pub(in crate::ui) rows: Vec<TargetRow>,
    on_edit: Option<EditAgain>,
    /// Reads each member's colour tag and protection, for the mark beside its row. Display only.
    marks: ConnectionGuard,
    /// Each member with the connection its dry run was made on ([`Self::held_to`]). Empty for a
    /// list made before any dry run, whose dialog is held to all it lists.
    held: Vec<(String, ConnectionGuard)>,
    _changes: Option<Subscription>,
}

impl FleetTargets {
    pub(in crate::ui) fn new(
        rows: Vec<TargetRow>,
        on_edit: Option<EditAgain>,
        marks: ConnectionGuard,
        cx: &mut Context<Self>,
    ) -> Self {
        FleetTargets {
            focus: cx.focus_handle(),
            rows,
            on_edit,
            marks,
            held: Vec::new(),
            _changes: None,
        }
    }

    /// Holds each member to its guard in `held`: one not chosen whose connection changes in
    /// `model`, even for a while, can't be chosen again. Chosen ones are the dialog's to hold
    /// ([`Self::chosen_hold`]): it closes.
    fn held_to(
        mut self,
        held: Vec<(String, ConnectionGuard)>,
        model: &Entity<ClustersModel>,
        cx: &mut Context<Self>,
    ) -> Self {
        self.held = held;
        self._changes = Some(cx.observe(model, |this, _, cx| {
            let held = &this.held;
            for row in this.rows.iter_mut().filter(|r| r.choosable && !r.chosen) {
                if !holds_member(held, &row.cluster, cx) {
                    leave_out_changed(row);
                    cx.notify();
                }
            }
        }));
        self
    }

    /// Whether every member chosen now is still on the connection its dry run was made on. With
    /// none chosen nothing can be confirmed, so nothing breaks it.
    fn chosen_hold(&self, cx: &App) -> bool {
        self.rows
            .iter()
            .filter(|row| row.chosen)
            .all(|row| holds_member(&self.held, &row.cluster, cx))
    }

    /// Every action of the list and its handler, for [`Bind`].
    pub(in crate::ui) fn bind_actions<B: Bind<Self>>(bind: B) -> B {
        bind.bind::<ToggleFleetTarget>(|this, action, _, cx| {
            // A member that cannot run stays out, however it is asked.
            if let Some(row) = this
                .rows
                .iter_mut()
                .find(|r| r.cluster == action.cluster && r.choosable)
            {
                // Its dry run counts only on the connection it was made on.
                let held = &this.held;
                if !held.is_empty() && !holds_member(held, &row.cluster, cx) {
                    // A chosen one is the dialog's to close over.
                    if !row.chosen {
                        leave_out_changed(row);
                    }
                } else {
                    row.chosen = !row.chosen;
                }
                cx.notify();
            }
        })
        .bind::<EditFleetManifestAgain>(|this, _, window, cx| {
            if let Some(on_edit) = this.on_edit.clone() {
                on_edit(window, cx);
            }
        })
    }
}

/// Whether `cluster` is still on the connection `held` has for it; one `held` lacks is not.
fn holds_member(held: &[(String, ConnectionGuard)], cluster: &str, cx: &App) -> bool {
    held.iter()
        .find(|(member, _)| member == cluster)
        .is_some_and(|(_, guard)| guard.holds(cx))
}

impl Render for FleetTargets {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let muted = cx.theme().muted_foreground;
        let marks = self.marks.marks(cx);
        let theme = cx.theme().clone();
        // Every cluster stays reachable however many there are: the list scrolls.
        let element = v_flex()
            .id("fleet-targets")
            .track_focus(&self.focus)
            .mt_2()
            .gap_1()
            .max_h(px(TARGETS_HEIGHT))
            .overflow_y_scroll()
            .children(self.rows.iter().enumerate().map(|(i, row)| {
                v_flex()
                    .child(
                        Checkbox::new(("fleet-target", i))
                            .label(row.shown.clone())
                            .checked(row.chosen)
                            .disabled(!row.choosable)
                            .on_click(registry::on_click_in(
                                self.focus.clone(),
                                ToggleFleetTarget {
                                    cluster: row.cluster.clone(),
                                },
                            )),
                    )
                    .child(
                        // The member's mark leads the line under its checkbox, which names it.
                        h_flex()
                            .pl_6()
                            .flex_wrap()
                            .gap_x_2()
                            .text_xs()
                            .children(marks.iter().find(|m| m.cluster == row.cluster).map(|mark| {
                                mark_chip(("fleet-target-mark", i).into(), mark, false, &theme)
                            }))
                            .child(
                                div()
                                    .id(("fleet-target-says", i))
                                    .aria_label(row.says.clone())
                                    .text_color(muted)
                                    .child(row.says.clone())
                                    .test_support(),
                            ),
                    )
            }))
            .when(self.on_edit.is_some(), |el| {
                el.child(
                    h_flex().pt_1().child(
                        Button::new("fleet-edit-again")
                            .small()
                            .label("Edit Manifest Again")
                            .on_click(registry::on_click_in(
                                self.focus.clone(),
                                EditFleetManifestAgain,
                            )),
                    ),
                )
            });
        Self::bind_actions(OnView::new(element, cx)).into_element()
    }
}

/// The one confirmation of a preview whose refused members are all left out.
fn confirm_plan(
    ws: &mut Workspace,
    planned: Planned,
    object: FleetObject,
    preview: FleetPreview,
    window: &mut Window,
    cx: &mut Context<Workspace>,
) {
    // The target list before it was open a while.
    if dropped_out_of_sight(ws, &planned, &object, cx) {
        return;
    }
    let names = ws.cluster_names(cx);
    let lines = plan_lines(&planned.order, &planned.refused, Some(&preview), |c| {
        names.exact(c)
    });
    let plan = Plan::new(
        preview.action().clone(),
        object.clone(),
        preview.rollout_wait(),
        lines,
    );
    // Holds only while the members the plan writes keep their connections: one left out or
    // unchecked may reconnect (#1160).
    let acting = plan.runs_on();
    let guard = planned.guard_of(&acting);
    // The question before this one could have been answered after the connection changed.
    if !guard.holds(cx) {
        ws.refuse_held(connection_changed_text(), cx);
        return;
    }
    let (text, pinned) = plan.dialog();
    if acting.is_empty() {
        confirm::open(window, cx, text, |_, _| {});
        return;
    }
    let choice = FleetChoice::from(preview.action());
    // Each member's mark is in its own row, so the dialog itself marks none.
    let marks = guard.clone();
    let guard = guard.marking_only(Vec::new());
    let content = cx.new(|cx| plan::FleetPlanView::new(plan, marks, cx));
    let read = content.downgrade();
    let words: confirm::Words = Rc::new(move |cx| Some(read.upgrade()?.read(cx).plan.dialog().0));
    let core = ws.core(cx).clone();
    let this = cx.weak_entity();
    let preview = Rc::new(RefCell::new(Some(preview)));
    let started = Started {
        guards: planned.member_guards(),
        origin: planned.origin.clone(),
        connection: planned.connection.clone(),
        continues: planned.continues.clone(),
    };
    let shown = content.clone();
    let on_ok = move |window: &mut Window, cx: &mut App| {
        // Runs once, whatever asks twice.
        if let Some(mut preview) = preview.borrow_mut().take() {
            let plan = shown.read(cx).plan.clone();
            let (this, core, started) = (this.clone(), core.clone(), started.clone());
            // What was confirmed is the plan as shown: a run that cannot follow it does not start.
            if !follow_plan(&mut preview, &plan) {
                window.defer(cx, move |_, cx| {
                    let _ = this.update(cx, |ws, cx| {
                        ws.refuse(refusal(choice, "the plan shown can't be followed"), cx)
                    });
                });
                return true;
            }
            // Once the plan has closed: the results are a dialog of their own.
            window.defer(cx, move |window, cx| {
                let _ = this.update(cx, |ws, cx| {
                    start_run(ws, &core, preview, &plan, started, window, cx)
                });
            });
        }
        true
    };
    confirm::open_plan_guarded(
        window,
        cx,
        text,
        words,
        pinned,
        content.into(),
        guard,
        on_ok,
    );
}

/// Makes `preview`'s run follow `plan`: its first cluster first, and no other after it if the plan
/// pauses there. Whether the run then writes exactly the plan's clusters, in the plan's order.
pub(in crate::ui) fn follow_plan(preview: &mut FleetPreview, plan: &Plan) -> bool {
    let runs_on = plan.runs_on();
    let led = runs_on.first().is_some_and(|c| preview.run_first(c));
    preview.pause_after_first(plan.pauses());
    led && will_run(preview) == runs_on
}

/// What a confirmed plan hands its run.
#[derive(Clone)]
struct Started {
    /// Each acting member's connection as reviewed: once one changes, the run stops.
    guards: Vec<(String, ConnectionGuard)>,
    origin: Origin,
    /// Held until the run ends ([`Planned::connection`]).
    connection: Option<Rc<FleetConnection>>,
    continues: Option<Continues>,
}

/// Opens one member's whole dry-run diff over the plan, in a read-only editor that lays out
/// only the lines in view, however long it is.
fn open_full_diff(shown: &str, diff: &[String], window: &mut Window, cx: &mut App) {
    let text = diff.join("\n");
    let editor = cx.new(|cx| {
        let mut state = EditorState::new(window, cx)
            .line_number(true)
            .soft_wrap(false);
        state.set_value(text, window, cx);
        state
    });
    let view = cx.new(|_| FullDiff { editor });
    let dialog = DialogText {
        title: format!(
            "Dry-Run Diff on {}",
            confirm::title_name(&single_line(shown))
        ),
        text: format!(
            "All {} lines of what the server dry run answered for this cluster.",
            diff.len()
        ),
        ok: "Close".into(),
        cancel: String::new(),
        id: "fleet-full-diff-description",
        default_cancel: false,
    };
    confirm::open_with(window, cx, dialog, Some(view.into()), |_, _| true);
}

/// One member's whole diff, read-only.
pub(in crate::ui) struct FullDiff {
    pub(in crate::ui) editor: Entity<EditorState>,
}

impl Render for FullDiff {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        div()
            .id("fleet-full-diff")
            .h(px(360.))
            .border_1()
            .border_color(theme.border)
            .rounded(theme.radius)
            .child(
                Editor::new(&self.editor)
                    .readonly(true)
                    .bordered(false)
                    .h_full(),
            )
            .test_support()
    }
}

/// Claims each acting member's object, opens the results and starts the run, which this window
/// then holds. Nothing runs if any of those objects has a write running already, or if a
/// Continue's run is no longer the window's.
fn start_run(
    ws: &mut Workspace,
    core: &flint_core::CoreHandle,
    preview: FleetPreview,
    plan: &Plan,
    started: Started,
    window: &mut Window,
    cx: &mut Context<Workspace>,
) {
    let (object, lines) = (&plan.object, &plan.lines);
    let action = preview.action().clone();
    let choice = FleetChoice::from(&action);
    // The question could have been answered after another run started here.
    if ws.fleet_run.as_ref().is_some_and(|run| run.is_running(cx)) {
        ws.refuse(
            refusal(choice, "a fleet run is still going in this window"),
            cx,
        );
        return;
    }
    // A Continue runs only on the ended run it was planned from: a second confirmation of the
    // same members, answered after the first one's run replaced it, runs nothing.
    if let Some(continues) = &started.continues
        && ws.fleet_run.as_ref().map(|run| run.id) != Some(continues.run)
    {
        ws.refuse(
            refusal(choice, "that fleet run was continued or dismissed already"),
            cx,
        );
        return;
    }
    let Started {
        guards,
        origin,
        connection,
        continues: started_from,
    } = started;
    let origin_home = matches!(origin, Origin::Home(_));
    let keys: Vec<WriteKey> = lines
        .iter()
        .filter(|l| l.acts())
        .map(|l| {
            WriteKey::new(
                &l.cluster,
                &object.kind,
                object.namespace.as_deref(),
                &object.name,
            )
        })
        .collect();
    let mut claimed: Vec<WriteKey> = Vec::new();
    for key in &keys {
        if let Err(why) = claim(key, running_write(&action), cx) {
            for key in &claimed {
                release(key, cx);
            }
            ws.refuse(refusal(choice, &why), cx);
            return;
        }
        claimed.push(key.clone());
    }
    let acting: Vec<&str> = lines
        .iter()
        .filter(|l| l.acts())
        .map(|l| l.cluster.as_str())
        .collect();
    let guards: Vec<(String, ConnectionGuard)> = guards
        .into_iter()
        .filter(|(cluster, _)| acting.contains(&cluster.as_str()))
        .collect();
    let cancel = FleetCancel::new();
    let mut results = result_lines(lines);
    // A Continue's report goes on from the ended run's, checked above to be the window's: what became
    // of its other clusters is not lost with it.
    if started_from.is_some()
        && let Some(run) = &ws.fleet_run
    {
        results = continued(&run.view.read(cx).lines, results);
    }
    let view = cx
        .new(|cx| FleetRunView::new(plan.into(), results, cancel.clone(), cx).with_guards(guards));
    // A connection that changed between the confirmation and now stops it before any write.
    view.update(cx, |view, cx| view.check_connections(cx));
    // For prompt feedback only: the core checks every acting member's connection itself right
    // before each member's turn, whatever this window has heard so far.
    let connections = ws.observe_connections(cx, |ws, cx| {
        if let Some(run) = &ws.fleet_run {
            run.view.update(cx, |view, cx| view.check_connections(cx));
        }
    });
    let run = FleetRun {
        id: NEXT_RUN.fetch_add(1, Ordering::Relaxed),
        view: view.clone(),
        origin,
        open: RefCell::new(Weak::new()),
        _connections: connections,
    };
    run.show(window, cx);
    // Replaces the report of an earlier run, which has ended.
    ws.fleet_run = Some(run);
    cx.notify();
    // One from Home runs on the connections held for it, or on none another action holds: the
    // core asks before the first write, and before each one after.
    let preview = match (origin_home, &connection) {
        (false, _) => preview,
        (true, Some(connection)) => preview.on(connection.hold()),
        (true, None) => preview.on(core.connected_apart()),
    };
    // What each member's write is to, by its cluster and the server it was reviewed on.
    let written: Vec<Written> = preview
        .entries()
        .iter()
        .filter_map(|entry| {
            let key = claimed
                .iter()
                .find(|key| key.cluster() == entry.cluster())?;
            Some(Written {
                key: key.clone(),
                server: Some(entry.server().to_owned()),
            })
        })
        .collect();
    let (sender, receiver) = async_channel::unbounded::<FleetResult>();
    let run = core.run_fleet(preview, cancel, move |result| {
        let _ = sender.try_send(result.clone());
    });
    let view = view.downgrade();
    let this = cx.weak_entity();
    cx.spawn(async move |_, cx| {
        let run = cx.background_spawn(run);
        while let Ok(result) = receiver.recv().await {
            let on = written.iter().find(|w| w.key.cluster() == result.cluster);
            if let Some(on) = on.filter(|_| wrote(&result.status)) {
                // An older follow of it would only see this change, and may have by now: its
                // notice goes too. One whose turn never came keeps both.
                cx.update(|cx| {
                    write_follow::stop_object(on, cx);
                    write_notices::written_again(on, cx);
                });
            }
            let _ = view.update(cx, |view, cx| view.heard(&result, cx));
            let _ = this.update(cx, |_, cx| cx.notify());
        }
        run.await;
        // Nothing is written after this: Continue connects what it needs again.
        drop(connection);
        cx.update(|cx| {
            // Whatever became of the window: a closed one must not keep the objects claimed.
            for key in &claimed {
                release(key, cx);
            }
            let _ = view.update(cx, |view, cx| view.finish(cx));
            let _ = this.update(cx, |_, cx| cx.notify());
        });
    })
    .detach();
}

/// Whether a member that stands so was written: a refused or skipped one was not.
fn wrote(status: &FleetStatus) -> bool {
    matches!(
        status,
        FleetStatus::Done
            | FleetStatus::DeletionRequested
            | FleetStatus::WaitingForRollout
            | FleetStatus::RolledOut
            | FleetStatus::Altered(_)
            | FleetStatus::RolloutFailed(_)
            | FleetStatus::RolloutNotAwaited
    )
}

/// Tells fleet runs apart, so a Continue planned from one never runs once another has replaced
/// it.
static NEXT_RUN: AtomicU64 = AtomicU64::new(1);

/// A fleet run of this window and its results, from its start until it is dismissed or another
/// run replaces it. Dropped with its window, which stops it before its next member.
pub(in crate::ui) struct FleetRun {
    id: u64,
    view: Entity<FleetRunView>,
    /// Where it was started from: Continue plans only there.
    origin: Origin,
    /// Held by its results' dialog while that is open: gone once the dialog is, by whatever
    /// path, and `false` from the moment it is answered or dismissed.
    open: RefCell<Weak<Cell<bool>>>,
    _connections: Subscription,
}

impl FleetRun {
    pub(in crate::ui) fn is_running(&self, cx: &App) -> bool {
        !self.view.read(cx).finished
    }

    fn can_stop(&self, cx: &App) -> bool {
        let view = self.view.read(cx);
        !view.finished && view.stopped.is_none()
    }

    /// The members Continue would review again, once the run has ended and while no Continue
    /// of it is under review.
    fn remaining(&self, cx: &App) -> Vec<String> {
        let view = self.view.read(cx);
        match view.finished && !view.is_continuing() {
            true => remaining(&view.lines),
            false => Vec::new(),
        }
    }

    /// Whether its results' dialog is open.
    fn is_open(&self) -> bool {
        self.open.borrow().upgrade().is_some_and(|open| open.get())
    }

    /// Opens its results, unless they are open already. Closing them only hides them.
    fn show(&self, window: &mut Window, cx: &mut App) {
        if self.is_open() {
            return;
        }
        let open = Rc::new(Cell::new(true));
        *self.open.borrow_mut() = Rc::downgrade(&open);
        let read = self.view.downgrade();
        // Read as it is drawn: a report left open, or opened after the end, says how it ended.
        let words: confirm::Words = Rc::new(move |cx| Some(read.upgrade()?.read(cx).words().0));
        let content = self.view.clone().into();
        let text = self.view.read(cx).words();
        confirm::open_report(window, cx, text, words, content, move || open.set(false));
    }
}

/// Whether each fleet-run action can run now, for the registry's guards.
pub(in crate::ui) fn can_show(ws: &Workspace) -> bool {
    ws.fleet_run.is_some()
}

pub(in crate::ui) fn can_stop(ws: &Workspace, cx: &App) -> bool {
    ws.fleet_run.as_ref().is_some_and(|run| run.can_stop(cx))
}

pub(in crate::ui) fn can_continue(ws: &Workspace, cx: &App) -> bool {
    ws.fleet_run
        .as_ref()
        .is_some_and(|run| !run.remaining(cx).is_empty())
}

pub(in crate::ui) fn can_dismiss(ws: &Workspace, cx: &App) -> bool {
    ws.fleet_run.as_ref().is_some_and(|run| !run.is_running(cx))
}

/// How many fleet runs closing this window would stop: one while its run is going.
pub(in crate::ui) fn running(ws: &Workspace, cx: &App) -> usize {
    usize::from(ws.fleet_run.as_ref().is_some_and(|run| run.is_running(cx)))
}

/// Takes this window's watch on its run's connections away, so only the core's own check can
/// stop the run, for tests.
#[cfg(test)]
pub(in crate::ui) fn forget_run_guards(ws: &Workspace, cx: &mut App) {
    if let Some(run) = &ws.fleet_run {
        run.view.update(cx, |view, _| view.forget_guards());
    }
}

/// Show Fleet Run Report.
pub(in crate::ui) fn show(ws: &mut Workspace, window: &mut Window, cx: &mut Context<Workspace>) {
    if let Some(run) = &ws.fleet_run {
        run.show(window, cx);
    }
}

/// Stop Fleet Run: the member whose turn it is runs to its end; no later one starts.
pub(in crate::ui) fn stop(ws: &mut Workspace, cx: &mut Context<Workspace>) {
    if let Some(run) = &ws.fleet_run {
        run.view
            .update(cx, |view, cx| view.stop("you stopped it".to_owned(), cx));
        cx.notify();
    }
}

/// Dismiss Fleet Run Report, once the run has ended.
pub(in crate::ui) fn dismiss(ws: &mut Workspace, cx: &mut Context<Workspace>) {
    if can_dismiss(ws, cx) {
        ws.fleet_run = None;
        cx.notify();
    }
}

/// Continue with the remaining members of an ended run: they are reviewed, dry-run and confirmed
/// again, as a new run, on the connections they have now. The run's report closes first.
pub(in crate::ui) fn continue_run(
    ws: &mut Workspace,
    window: &mut Window,
    cx: &mut Context<Workspace>,
) {
    let Some(run) = &ws.fleet_run else {
        return;
    };
    let about = &run.view.read(cx).about;
    let (action, object) = (about.action.clone(), about.object.clone());
    // Empty while a Continue of it is under review already.
    let only = run.remaining(cx);
    let choice = FleetChoice::from(&action);
    if only.is_empty() {
        return;
    }
    // Only on the set it ran on: another set opened since says nothing about these members.
    // One started from Home plans on its clusters as they were admitted then.
    let admitted = match &run.origin {
        Origin::Set(set) => {
            let open = ws.open_set_identity();
            if open.is_none() || open != *set {
                let why = match set.as_ref().and_then(OpenSet::saved_name) {
                    Some(name) => format!(
                        "open the cluster set {} again to continue",
                        single_line(name)
                    ),
                    None => "open the same clusters together again to continue".to_owned(),
                };
                ws.refuse(refusal(choice, &why), cx);
                return;
            }
            None
        }
        Origin::Home(admitted) => Some(admitted.clone()),
    };
    if run.is_open() {
        confirm::close_newest(window, cx);
    }
    let held = Rc::new(());
    run.view.update(cx, |view, cx| {
        view.continuing = Rc::downgrade(&held);
        cx.notify();
    });
    let continues = Continues {
        run: run.id,
        _held: held,
    };
    cx.notify();
    let Some(admitted) = admitted else {
        let mut planned = plan_members(ws, &object, Some(&only), cx);
        planned.continues = Some(continues);
        continue_planned(ws, planned, action, object, window, cx);
        return;
    };
    // Let go of when the run ended: those only kept watching connect again first.
    let (targets, barred) = home::to_connect(
        ws,
        admitted
            .iter()
            .filter(|home| only.iter().any(|c| c == home.member.context()))
            .map(|home| {
                (
                    home.member.context().to_owned(),
                    Some(home.connection.clone()),
                )
            }),
        cx,
    );
    let words = object.clone();
    let then = move |ws: &mut Workspace,
                     mut reached: connect::Reached,
                     window: &mut Window,
                     cx: &mut Context<Workspace>| {
        reached.barred.extend(barred);
        let mut planned = home::plan_admitted(ws, admitted, &only, reached, cx);
        planned.continues = Some(continues);
        continue_planned(ws, planned, action, object, window, cx);
    };
    connect::first(ws, choice, &words, targets, window, cx, then);
}

/// Reviews a Continue's `planned` members, or says why there are none.
fn continue_planned(
    ws: &mut Workspace,
    planned: Planned,
    action: FleetAction,
    object: FleetObject,
    window: &mut Window,
    cx: &mut Context<Workspace>,
) {
    if planned.acting.is_empty() {
        let names = ws.cluster_names(cx);
        let lines = plan_lines(&planned.order, &planned.refused, None, |c| names.exact(c));
        let text = nothing_to_run(FleetChoice::from(&action), &object, &lines);
        window.defer(cx, move |window, cx| {
            confirm::open(window, cx, text, |_, _| {})
        });
        return;
    }
    let this = cx.weak_entity();
    // Once the report has closed: the review opens dialogs of its own.
    window.defer(cx, move |window, cx| {
        let _ = this.update(cx, |ws, cx| {
            start_preview(ws, planned, action, object, window, cx)
        });
    });
}

/// The window's strip for its fleet run: where it is, or how it ended, with its report.
pub(in crate::ui) fn run_strip(ws: &Workspace, theme: &Theme, cx: &App) -> Option<AnyElement> {
    let run = ws.fleet_run.as_ref()?;
    let view = run.view.read(cx);
    let text = strip_text(
        &view.about,
        &view.lines,
        view.finished,
        view.stopped.as_deref(),
    );
    let color = match view.tone() {
        RunTone::Going | RunTone::Asked => theme.info,
        RunTone::Well => theme.success,
        RunTone::Look => theme.warning,
    };
    let finished = view.finished;
    let controls = h_flex()
        .gap_1()
        .child(
            Button::new("fleet-run-show")
                .label(if finished { "View Report" } else { "Show" })
                .xsmall()
                .on_click(registry::on_click(ShowFleetRun)),
        )
        .when(finished, |el| {
            el.child(
                Button::new("fleet-run-dismiss")
                    .label("Dismiss")
                    .xsmall()
                    .on_click(registry::on_click(DismissFleetRun)),
            )
        });
    Some(
        notice_with("fleet-run-status", text.clone(), color, controls)
            .aria_label(text)
            .test_support()
            .into_any_element(),
    )
}

/// How a fleet run's strip reads at a glance.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(in crate::ui) enum RunTone {
    Going,
    /// Every deletion was asked for. Whether the objects are gone is not known.
    Asked,
    /// Every cluster got what was asked for, but for those the person left out.
    Well,
    /// Something failed, was stopped, or did not reach every cluster.
    Look,
}

/// The most the results' dialog takes besides its lines: its title, pinned object, summary, buttons
/// and the room around them.
const RESULTS_TAKEN: f32 = 385.;

/// The tallest a summary, or a plan's run order, is drawn before it scrolls: long cluster names must
/// not push the buttons out.
const HEADLINE_HEIGHT: f32 = 62.;

/// The results of a fleet run, a line per member, under its dialog's text.
pub(in crate::ui) struct FleetRunView {
    about: RunAbout,
    scroll: ScrollHandle,
    scroll_focus: FocusHandle,
    summary_scroll: ScrollHandle,
    summary_focus: FocusHandle,
    lines: Vec<ResultLine>,
    finished: bool,
    cancel: FleetCancel,
    /// Each acting member and its connection as reviewed.
    guards: Vec<(String, ConnectionGuard)>,
    /// Why the run was stopped before its end, if it was.
    stopped: Option<String>,
    /// Held by a Continue of this run from its review to its run: while it is, Continue is not
    /// offered again.
    continuing: Weak<()>,
}

impl FleetRunView {
    pub(in crate::ui) fn new(
        about: RunAbout,
        mut lines: Vec<ResultLine>,
        cancel: FleetCancel,
        cx: &mut Context<Self>,
    ) -> Self {
        if about.pause {
            pause_after_first(&mut lines);
        }
        Self {
            about,
            scroll: ScrollHandle::new(),
            scroll_focus: cx.focus_handle(),
            summary_scroll: ScrollHandle::new(),
            summary_focus: cx.focus_handle(),
            lines,
            finished: false,
            cancel,
            guards: Vec::new(),
            stopped: None,
            continuing: Weak::new(),
        }
    }

    /// What its dialog says now, and how many of its last lines are the object.
    pub(in crate::ui) fn words(&self) -> (DialogText, usize) {
        let stopped = self.stopped.as_deref();
        run_dialog(&self.about, &self.lines, self.finished, stopped)
    }

    pub(in crate::ui) fn tone(&self) -> RunTone {
        let stopped = self.stopped.is_some();
        let mut own = self.lines.iter().filter(|line| !line.earlier);
        let failed = own.any(|line| line.outcome.failed());
        match self.finished {
            false if stopped || failed => RunTone::Look,
            false => RunTone::Going,
            true if ended_badly(&self.lines, stopped) => RunTone::Look,
            true if self.about.action == FleetAction::Delete => RunTone::Asked,
            true => RunTone::Well,
        }
    }

    /// Whether a Continue of this run is being reviewed or confirmed.
    fn is_continuing(&self) -> bool {
        self.continuing.upgrade().is_some()
    }

    /// Stops the run once any of `guards` stops holding.
    pub(in crate::ui) fn with_guards(mut self, guards: Vec<(String, ConnectionGuard)>) -> Self {
        self.guards = guards;
        self
    }

    pub(in crate::ui) fn heard(&mut self, result: &FleetResult, cx: &mut Context<Self>) {
        record(&mut self.lines, result);
        // The core's own check before a member's turn, which this window may not have heard of.
        let why = match &result.status {
            FleetStatus::Skipped(FleetSkip::ConnectionChanged(cluster)) => {
                Some(format!("the connection of {} changed", self.shown(cluster)))
            }
            FleetStatus::Skipped(FleetSkip::ConnectionEnded(cluster)) => {
                Some(format!("the connection of {} ended", self.shown(cluster)))
            }
            _ => None,
        };
        if let Some(why) = why {
            self.stop(why, cx);
        }
        cx.notify();
    }

    pub(in crate::ui) fn finish(&mut self, cx: &mut Context<Self>) {
        self.finished = true;
        ended(&mut self.lines);
        // A stop that kept no member from its turn and cut no rollout wait changed nothing: the
        // run finished.
        if !stop_took_effect(&self.lines) {
            self.stopped = None;
        }
        cx.notify();
    }

    /// `cluster` as its line names it.
    fn shown(&self, cluster: &str) -> String {
        self.lines
            .iter()
            .find(|l| l.cluster == cluster)
            .map_or_else(|| cluster.to_owned(), |l| l.shown.clone())
    }

    /// Forgets the connections it watches, so only the core's own check can stop the run, for
    /// tests.
    #[cfg(test)]
    pub(in crate::ui) fn forget_guards(&mut self) {
        self.guards.clear();
    }

    /// Stops the run before its next member, saying why. Only the first reason is kept.
    pub(in crate::ui) fn stop(&mut self, why: String, cx: &mut Context<Self>) {
        self.cancel.cancel();
        if self.finished || self.stopped.is_some() {
            return;
        }
        self.stopped = Some(why);
        cx.notify();
    }

    /// Stops the run once an acting member's connection is no longer the one it was reviewed
    /// on: the run never goes on over a connection nobody reviewed.
    pub(in crate::ui) fn check_connections(&mut self, cx: &mut Context<Self>) {
        if self.finished || self.stopped.is_some() {
            return;
        }
        let changed = self
            .guards
            .iter()
            .find(|(_, guard)| !guard.holds(cx))
            .map(|(cluster, _)| cluster.clone());
        if let Some(cluster) = changed {
            let why = format!("the connection of {} changed", self.shown(&cluster));
            self.stop(why, cx);
        }
    }

    /// The summary as drawn once the run has ended, for tests.
    #[cfg(test)]
    pub(in crate::ui) fn summary_text(&self) -> String {
        summary(&self.about, &self.lines, self.stopped.as_deref())
    }

    /// Each line as drawn, for tests.
    #[cfg(test)]
    pub(in crate::ui) fn texts(&self) -> Vec<String> {
        let current = current(&self.lines, self.finished);
        self.lines
            .iter()
            .enumerate()
            .map(|(i, line)| line.text(current == Some(i)))
            .collect()
    }
}

/// Dropped with its window: the run stops before its next member. The member whose turn it is
/// runs to its end: a write is never cut off halfway.
impl Drop for FleetRunView {
    fn drop(&mut self) {
        self.cancel.cancel();
    }
}

impl Render for FleetRunView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let current = current(&self.lines, self.finished);
        let left = remaining(&self.lines).len();
        let height = confirm::height_left(window, RESULTS_TAKEN);
        let area = confirm::scroll_area(
            "fleet-result-rows",
            &self.scroll,
            &self.scroll_focus,
            height,
            window,
            cx,
        );
        let rows = self.lines.iter().enumerate().map(|(i, line)| {
            let text = line.says(current == Some(i));
            let color = match line.outcome {
                Outcome::Done | Outcome::RolledOut => theme.success,
                Outcome::DeletionRequested => theme.info,
                Outcome::Refused(_) | Outcome::Unknown { .. } => theme.warning,
                _ if line.outcome.failed() => theme.danger,
                _ => theme.muted_foreground,
            };
            let label = format!("{}: {text}", line.shown);
            h_flex()
                .id(("fleet-result", i))
                .gap_2()
                .items_start()
                .aria_label(label)
                .child(
                    div()
                        .max_w(relative(0.5))
                        .font_weight(FontWeight::SEMIBOLD)
                        .child(line.shown.clone()),
                )
                .child(div().flex_1().min_w_0().text_color(color).child(text))
                .test_support()
        });
        let notes = run_notes(
            &self.about,
            &self.lines,
            self.finished,
            self.stopped.is_some(),
        );
        let muted = theme.muted_foreground;
        let notes = notes
            .into_iter()
            .map(|note| div().text_xs().text_color(muted).child(note));
        let area = area.child(v_flex().gap_1().children(rows).children(notes));
        // How it ended, or that it is stopping and why.
        let headline = match (self.finished, &self.stopped) {
            (true, stopped) => Some((
                "fleet-summary",
                summary(&self.about, &self.lines, stopped.as_deref()),
            )),
            (false, Some(why)) => Some((
                "fleet-stopping",
                format!("Stopping after the current cluster: {why}."),
            )),
            (false, None) => None,
        };
        let headline = headline.map(|(id, said)| {
            confirm::scroll_area(
                "fleet-headline",
                &self.summary_scroll,
                &self.summary_focus,
                px(HEADLINE_HEIGHT),
                window,
                cx,
            )
            .child(
                div()
                    .id(id)
                    .font_weight(FontWeight::SEMIBOLD)
                    .aria_label(said.clone())
                    .child(said)
                    .test_support(),
            )
        });
        v_flex()
            .id("fleet-results")
            .gap_1()
            .text_sm()
            // It leads, and stays in sight with the buttons: the lines scroll under it.
            .children(headline)
            .child(area)
            .when(!self.finished && self.stopped.is_none(), |el| {
                el.child(
                    h_flex().pt_1().child(
                        Button::new("fleet-run-stop")
                            .small()
                            .label("Stop Run")
                            .on_click(registry::on_click(StopFleetRun)),
                    ),
                )
            })
            .when(self.finished && left > 0, |el| {
                el.child(
                    h_flex().pt_1().child(
                        Button::new("fleet-run-continue")
                            .small()
                            .label(format!("Continue with the Remaining {left}"))
                            .disabled(self.is_continuing())
                            .on_click(registry::on_click(ContinueFleetRun)),
                    ),
                )
            })
    }
}
