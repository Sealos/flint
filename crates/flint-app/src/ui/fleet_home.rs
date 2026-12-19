//! Fleet actions started from Home's problem list (#1066, UP-103): restart or scale a workload
//! on the watched clusters whose problem rows name it.
//!
//! Home adds no path to a write. A click names the workload and the clusters its rows are on,
//! with each cluster's feed and connection as Home drew them, and is refused unless Home still
//! shows exactly those rows, each on that connection. The core then admits each cluster on the
//! server its row was read from and on exactly the connection Home drew it on, under the checks
//! that admit a cluster set's member, without opening a set; it is held to that again once the
//! core has answered. A cluster only kept watching is connected for the action before that, on
//! that same connection and without being selected ([`super::connect`]). From there it is a
//! cluster set's fleet action: the same preview, target list (unless its clusters were chosen
//! from Home's own list, which asks when there are more than a run takes), plan, confirmation and
//! run, with each cluster's review bound to the workload's uid its row showed and, in the core, to the connection Home drew. A cluster that is not
//! connected, paused or protected is left out with why, by its own checks and not any cluster
//! set's row, and the run stops once any acting cluster's connection is no longer the one it was
//! reviewed on. Continue holds the clusters left to the same connections and uids.

use flint_core::ConnectionIdentity;
use flint_core::ConnectionState;
use flint_core::KindId;
use flint_core::cluster_sets::{MAX_OPEN_TOGETHER_MEMBERS, MIN_CLUSTER_SET_MEMBERS};
use flint_core::display::ClusterNames;
use flint_core::fleet::{FleetAction, FleetObject};
use flint_core::fleet_connect::FleetConnectTarget;
use flint_core::handle::{AdmittedMember, LeftOutMember, LeftOutReason, OpenedSet};
use flint_core::keep_watching::KeepWatching;
use flint_core::problems::WorkloadKind;
use flint_core::settings::ClusterPin;
use futures::FutureExt as _;
use gpui_kit::*;

use super::super::confirm;
use super::super::dashboard::FeedId;
use super::super::dashboard::cross_cluster::{
    ProblemWorkload, WorkloadGroup, WorkloadOn, workload_of_plural,
};
use super::super::fleet_plan::{FleetChoice, TargetRow, nothing_to_run, plan_lines};
use super::super::registry::FleetFromHomeProblem;
use super::super::workspace::Workspace;
use super::connect::{self, Reached};
use super::{Origin, Planned, ask_replicas, plan_from, refusal, start_preview};

/// A cluster of a Home fleet action as Home drew it: its card's feed, its connection then, and
/// the workload's uid its row showed, if any.
#[derive(Clone, Debug, PartialEq)]
pub(in crate::ui) struct DrawnTarget {
    pub cluster: String,
    pub feed: Option<FeedId>,
    pub connection: Option<ConnectionIdentity>,
    pub uid: Option<String>,
}

/// A cluster the core admitted for a Home fleet action, as Home drew it: what its review, and a
/// Continue's, is held to.
#[derive(Clone, Debug)]
pub(in crate::ui) struct HomeMember {
    pub member: AdmittedMember,
    /// The connection Home drew it on, which the core admitted it on.
    pub connection: ConnectionIdentity,
    /// The workload's uid its row showed, if any.
    pub uid: Option<String>,
}

/// A workload Home shows a problem of on several clusters, and the fleet actions it offers on
/// it: each the action a click performs, or why it is not offered.
pub(in crate::ui) struct HomeFleet {
    pub workload: ProblemWorkload,
    /// Its clusters, as shown, in the order a run takes them.
    pub shown: Vec<String>,
    pub restart: Result<FleetFromHomeProblem, String>,
    /// None for a DaemonSet, which has no replica count.
    pub scale: Option<Result<FleetFromHomeProblem, String>>,
}

impl HomeFleet {
    /// A button's label: "Restart on 3 Clusters…", or, past what a run takes, "Restart on Up to 5
    /// of 8 Clusters…", which asks which first.
    pub fn label(verb: &str, count: usize) -> String {
        match chooses_first(count) {
            true => format!("{verb} on Up to {MAX_OPEN_TOGETHER_MEMBERS} of {count} Clusters…"),
            false => format!("{verb} on {count} Clusters…"),
        }
    }

    /// "Deployment demo/web on a, b and c".
    pub fn text(&self) -> String {
        format!("{} on {}", self.workload.label(), listed(&self.shown))
    }
}

/// "a", "a and b", "a, b and c".
fn listed(names: &[String]) -> String {
    match names {
        [] => String::new(),
        [one] => one.clone(),
        [rest @ .., last] => format!("{} and {last}", rest.join(", ")),
    }
}

/// Which fleet action `action` names.
fn choice_of(action: &str) -> Option<FleetChoice> {
    match action {
        "restart" => Some(FleetChoice::RolloutRestart),
        "scale" => Some(FleetChoice::Scale),
        _ => None,
    }
}

fn word_of(choice: FleetChoice) -> &'static str {
    match choice {
        FleetChoice::Scale => "scale",
        _ => "restart",
    }
}

/// Why a run on `count` clusters can't start, if it can't: too few for a fleet action. More than
/// a run takes prompts for a subset first.
fn size_refusal(count: usize) -> Option<String> {
    (count < MIN_CLUSTER_SET_MEMBERS)
        .then(|| format!("a fleet action runs on at least {MIN_CLUSTER_SET_MEMBERS} clusters"))
}

/// Whether `action` is down to the one cluster kept of a connect step that left the others out.
/// It is too few to start an action on, and enough to go on with one.
fn last_one_kept(action: &FleetFromHomeProblem, reached: &Reached) -> bool {
    action.clusters.len() == 1 && !reached.left.is_empty()
}

/// Whether a click on `count` clusters first asks which of them to act on: more than a run
/// takes.
fn chooses_first(count: usize) -> bool {
    count > MAX_OPEN_TOGETHER_MEMBERS
}

/// Why `cluster` can't be changed from Home now, if it can't, by its own cluster's checks: what
/// the plan would leave it out for, or that it is still connecting and has no write connection
/// yet. One only watched in the background is connected first ([`connects_first`]), and says how
/// to connect it where that can't be done from here.
fn cluster_blocked(
    ws: &Workspace,
    names: &ClusterNames,
    cluster: &str,
    cx: &App,
) -> Option<String> {
    let shown = names.exact(cluster);
    let state = ws
        .cluster_summary(cluster, cx)
        .map(|summary| &summary.state);
    ws.cluster_sessions_blocked(cluster, cx)
        .filter(|_| !connects_first(ws, cluster, cx))
        .map(|why| match state {
            // Its watching connection is read-only: a write needs the cluster's own.
            Some(flint_core::ConnectionState::Disconnected) => format!(
                "{shown} is not being read in the background now: select it once to connect it, \
                 then act from Home"
            ),
            _ => why,
        })
        .or_else(|| {
            // A review waits for the write client the connection brings.
            matches!(state, Some(flint_core::ConnectionState::Connecting))
                .then(|| format!("{shown} is still connecting"))
        })
        .or_else(|| ws.writes_paused_why(cluster, cx))
        .or_else(|| {
            ws.is_protected(cluster, cx)
                .then(|| super::protected_reason(&shown))
        })
}

/// Whether `cluster` has no connection of its own but is kept watching by a feed that is up: a
/// fleet action connects it first. The core asks the same, and more, before it does.
pub(super) fn connects_first(ws: &Workspace, cluster: &str, cx: &App) -> bool {
    let model = ws.clusters_model();
    let model = model.read(cx);
    let unconnected = ws.cluster_summary(cluster, cx).is_some_and(|summary| {
        matches!(
            summary.state,
            ConnectionState::Disconnected | ConnectionState::Failed(_)
        ) && summary.connection_identity().is_some()
            && !model.sessions_paused(summary)
    });
    unconnected
        && model.active.as_deref() != Some(cluster)
        && model
            .keep_watching(cluster)
            .is_some_and(|view| view.status == KeepWatching::Watching && view.feed_up)
}

/// Those of `clusters`, each with the connection it was drawn on, that a fleet action can change:
/// what it connects first, those connected already included. Also the others, each with why: the
/// core is asked nothing about those, so they stay out of the plan whatever becomes of them.
pub(super) fn to_connect(
    ws: &Workspace,
    clusters: impl Iterator<Item = (String, Option<ConnectionIdentity>)>,
    cx: &App,
) -> (Vec<FleetConnectTarget>, Vec<(String, String)>) {
    let names = ws.cluster_names(cx);
    let (mut targets, mut barred) = (Vec::new(), Vec::new());
    for (cluster, connection) in clusters {
        let why = cluster_blocked(ws, &names, &cluster, cx);
        match (why, connection) {
            (None, Some(connection)) => targets.push(FleetConnectTarget {
                cluster,
                connection,
            }),
            (why, _) => {
                let shown = names.exact(&cluster);
                let why = why.unwrap_or_else(|| format!("{shown} has no settled connection"));
                barred.push((cluster, why));
            }
        }
    }
    (targets, barred)
}

/// How many clusters' reasons a disabled button names before it only counts the rest.
const REASONS_NAMED: usize = 3;

/// Why a Home fleet action on `clusters` would have nothing to run on, if it would: none of them
/// can be changed now. `blocked` gives each cluster's reason. Names the first few reasons.
fn none_can_act(clusters: &[String], blocked: impl Fn(&str) -> Option<String>) -> Option<String> {
    let reasons: Vec<String> = clusters
        .iter()
        .filter_map(|cluster| blocked(cluster))
        .collect();
    (reasons.len() == clusters.len()).then(|| {
        let mut named = reasons[..reasons.len().min(REASONS_NAMED)].join("; ");
        if let Some(more) = reasons.len().checked_sub(REASONS_NAMED).filter(|n| *n > 0) {
            named.push_str(&format!("; and {more} more"));
        }
        format!("none of these clusters can be changed now: {named}")
    })
}

/// The fleet actions Home offers on each of `groups`, with each cluster as drawn now.
pub(in crate::ui) fn offers(ws: &Workspace, groups: &[WorkloadGroup], cx: &App) -> Vec<HomeFleet> {
    let names = ws.cluster_names(cx);
    let running = (super::running(ws, cx) > 0)
        .then(|| "a fleet run is still going in this window".to_owned());
    // Each cluster's own checks, once for this render, whatever number of groups it is in.
    let mut blocked: std::collections::HashMap<&str, Option<String>> = Default::default();
    for on in groups.iter().flat_map(|group| &group.on) {
        blocked
            .entry(on.cluster.as_str())
            .or_insert_with(|| cluster_blocked(ws, &names, &on.cluster, cx));
    }
    groups
        .iter()
        .map(|group| {
            let clusters: Vec<String> = group.on.iter().map(|on| on.cluster.clone()).collect();
            let why = running
                .clone()
                .or_else(|| size_refusal(clusters.len()))
                .or_else(|| {
                    none_can_act(&clusters, |cluster| blocked.get(cluster).cloned().flatten())
                });
            let drawn: Vec<DrawnTarget> = group
                .on
                .iter()
                .map(|on| DrawnTarget {
                    cluster: on.cluster.clone(),
                    feed: on.feed.clone(),
                    connection: ws
                        .cluster_summary(&on.cluster, cx)
                        .and_then(|summary| summary.connection_identity()),
                    uid: on.uid.clone(),
                })
                .collect();
            let action = |choice: FleetChoice| {
                let action = FleetFromHomeProblem {
                    action: word_of(choice).to_owned(),
                    kind: group.workload.plural().to_owned(),
                    namespace: group.workload.namespace.clone(),
                    name: group.workload.name.clone(),
                    clusters: clusters.clone(),
                    drawn: drawn.clone(),
                };
                match &why {
                    Some(why) => Err(why.clone()),
                    None => Ok(action),
                }
            };
            HomeFleet {
                shown: group.on.iter().map(|on| names.exact(&on.cluster)).collect(),
                restart: action(FleetChoice::RolloutRestart),
                scale: (group.workload.kind != WorkloadKind::DaemonSet)
                    .then(|| action(FleetChoice::Scale)),
                workload: group.workload.clone(),
            }
        })
        .collect()
}

/// A Home fleet action, checked against what Home shows now.
struct Checked {
    choice: FleetChoice,
    object: FleetObject,
    /// Each cluster on the server its row was read from, in the order asked.
    pins: Vec<ClusterPin>,
    /// Each cluster as Home shows it now.
    drawn: Vec<DrawnTarget>,
}

/// Why Home can't start `action` now, or what it is for: Home must still show the workload's
/// problem on each of its clusters, each on the server its row was read from and, for a click,
/// from the feed and on the connection Home drew it with. They may be some of the clusters Home
/// shows it on (those chosen), never one it does not. `last_one`: it goes on with the one cluster
/// kept ([`last_one_kept`]), whose row may by now be the only one of the workload.
fn check(
    ws: &Workspace,
    action: &FleetFromHomeProblem,
    last_one: bool,
    cx: &App,
) -> Result<Checked, String> {
    let choice = choice_of(&action.action).ok_or("Home offers only restart and scale")?;
    if !ws.home_shown(cx) {
        return Err("Home is not shown".to_owned());
    }
    if super::running(ws, cx) > 0 {
        return Err("a fleet run is still going in this window".to_owned());
    }
    let kind = workload_of_plural(&action.kind)
        .ok_or("only a Deployment, StatefulSet or DaemonSet can be acted on from Home")?;
    if choice == FleetChoice::Scale && kind == WorkloadKind::DaemonSet {
        return Err("a DaemonSet has no replica count".to_owned());
    }
    if let Some(why) = size_refusal(action.clusters.len()).filter(|_| !last_one) {
        return Err(why);
    }
    let workload = ProblemWorkload {
        kind,
        namespace: action.namespace.clone(),
        name: action.name.clone(),
    };
    let problems = ws.home_problems(cx);
    let on: Vec<WorkloadOn> = if last_one {
        problems.workload_on(&workload)
    } else {
        problems
            .workload_groups()
            .iter()
            .find(|group| group.workload == workload)
            .map(|group| group.on.clone())
            .unwrap_or_default()
    };
    let changed = || {
        "Home no longer shows this problem on the same clusters and connections. Look at Home \
         again and start it from there"
            .to_owned()
    };
    let mut unique = action.clusters.clone();
    unique.sort_unstable();
    unique.dedup();
    if unique.len() != action.clusters.len()
        || !action
            .clusters
            .iter()
            .all(|cluster| on.iter().any(|on| on.cluster == *cluster))
    {
        return Err(changed());
    }
    let mut pins = Vec::new();
    let mut drawn = Vec::new();
    for cluster in &action.clusters {
        let row = on
            .iter()
            .find(|on| on.cluster == *cluster)
            .ok_or_else(changed)?;
        let summary = ws.cluster_summary(cluster, cx).ok_or_else(changed)?;
        let server = summary.info.server.clone().ok_or_else(changed)?;
        if row.server.as_deref() != Some(server.as_str()) {
            return Err(changed());
        }
        let connection = summary.connection_identity();
        if !action.drawn.is_empty() {
            let shown = action
                .drawn
                .iter()
                .find(|d| d.cluster == *cluster)
                .ok_or_else(changed)?;
            let feed_moved = shown.feed.is_some() && shown.feed != row.feed;
            if feed_moved || shown.connection != connection || shown.uid != row.uid {
                return Err(changed());
            }
        }
        pins.push(ClusterPin::new(cluster.clone(), server));
        drawn.push(DrawnTarget {
            cluster: cluster.clone(),
            feed: row.feed.clone(),
            connection,
            uid: row.uid.clone(),
        });
    }
    Ok(Checked {
        choice,
        object: FleetObject {
            kind: KindId::new("apps", workload.plural()),
            namespace: Some(workload.namespace),
            name: workload.name,
        },
        pins,
        drawn,
    })
}

/// Whether `action` could start now, for the registry's check.
pub(in crate::ui) fn can_start(
    ws: &Workspace,
    action: &FleetFromHomeProblem,
    cx: &App,
) -> Result<(), String> {
    check(ws, action, false, cx).map(drop)
}

/// A refusal of `action`, as the error line says it.
fn refused(action: &FleetFromHomeProblem, why: &str) -> String {
    match choice_of(&action.action) {
        Some(choice) => refusal(choice, why),
        None => format!("Can't start a fleet action from Home: {why}."),
    }
}

/// Starts `action` from Home: its clusters only kept watching are connected, the core admits
/// each of its clusters on the server Home showed, and, if Home still shows the same, the
/// cluster set's fleet path takes over.
pub(in crate::ui) fn request(
    ws: &mut Workspace,
    action: &FleetFromHomeProblem,
    window: &mut Window,
    cx: &mut Context<Workspace>,
) {
    start(ws, action, false, window, cx);
}

/// [`request`], with whether its clusters were `chosen` from Home's list already: they are then
/// not asked about again after their dry runs.
fn start(
    ws: &mut Workspace,
    action: &FleetFromHomeProblem,
    chosen: bool,
    window: &mut Window,
    cx: &mut Context<Workspace>,
) {
    let checked = match check(ws, action, false, cx) {
        Ok(checked) => checked,
        Err(why) => {
            ws.refuse(refused(action, &why), cx);
            return;
        }
    };
    if chooses_first(action.clusters.len()) {
        choose_clusters(ws, action, checked, window, cx);
        return;
    }
    // Held to what Home shows now, whether or not the click carried what it drew.
    let held = FleetFromHomeProblem {
        drawn: checked.drawn,
        ..action.clone()
    };
    let drawn = held
        .drawn
        .iter()
        .map(|d| (d.cluster.clone(), d.connection.clone()));
    let (targets, barred) = to_connect(ws, drawn, cx);
    let then = move |ws: &mut Workspace,
                     mut reached: Reached,
                     window: &mut Window,
                     cx: &mut Context<Workspace>| {
        reached.barred.extend(barred);
        admit(ws, held, chosen, reached, window, cx)
    };
    let (choice, object) = (checked.choice, checked.object);
    connect::first(ws, choice, &object, targets, window, cx, then);
}

/// Has the core admit `held`'s clusters, once those only kept watching are connected, or left
/// out, as `reached` says.
fn admit(
    ws: &mut Workspace,
    held: FleetFromHomeProblem,
    chosen: bool,
    reached: Reached,
    window: &mut Window,
    cx: &mut Context<Workspace>,
) {
    let order = held.clusters.clone();
    let held = without_left_out(held, &reached);
    let last_one = last_one_kept(&held, &reached);
    let checked = match check(ws, &held, last_one, cx) {
        Ok(checked) => checked,
        Err(why) => {
            ws.refuse_held(refused(&held, &why), cx);
            return;
        }
    };
    // The core admits each cluster only on the connection Home drew, even before this window
    // has caught up with a change.
    let mut pins: Vec<(ClusterPin, Option<ConnectionIdentity>)> = checked
        .pins
        .into_iter()
        .zip(held.drawn.iter().map(|drawn| drawn.connection.clone()))
        .collect();
    let core = ws.core(cx);
    let admit = match pins.pop_if(|(_, drawn)| last_one && drawn.is_some()) {
        Some((pin, Some(drawn))) => core.preview_drawn_member(pin, drawn).boxed(),
        _ => core.preview_running_set_drawn(pins).boxed(),
    };
    let handle = window.window_handle();
    let task = cx.spawn(async move |this, cx| {
        let admitted = admit.await;
        let _ = cx.update_window(handle, |_, window, cx| {
            let _ = this.update(cx, |ws, cx| {
                admitted_then(ws, &held, &order, chosen, reached, admitted, window, cx)
            });
        });
    });
    ws.set_write_review(task);
}

/// `action` without the clusters `reached` leaves out, which may have changed since: they hold
/// back none of the others, also when only one is left.
fn without_left_out(action: FleetFromHomeProblem, reached: &Reached) -> FleetFromHomeProblem {
    let goes = |cluster: &String| !reached.left.iter().any(|(left, _)| left == cluster);
    let clusters: Vec<String> = action
        .clusters
        .iter()
        .filter(|c| goes(c))
        .cloned()
        .collect();
    FleetFromHomeProblem {
        drawn: action
            .drawn
            .iter()
            .filter(|d| goes(&d.cluster))
            .cloned()
            .collect(),
        clusters,
        ..action
    }
}

/// Asks which of `action`'s clusters to act on, when there are more than a run takes: each with
/// why it can't be changed, if it can't, the first ones that can chosen. Nothing is reviewed
/// here: Continue starts `action` again on those chosen, with every check of a click.
fn choose_clusters(
    ws: &mut Workspace,
    action: &FleetFromHomeProblem,
    checked: Checked,
    window: &mut Window,
    cx: &mut Context<Workspace>,
) {
    let names = ws.cluster_names(cx);
    let mut left = MAX_OPEN_TOGETHER_MEMBERS;
    let rows: Vec<TargetRow> = action
        .clusters
        .iter()
        .map(|cluster| {
            let blocked = cluster_blocked(ws, &names, cluster, cx);
            let chosen = blocked.is_none() && left > 0;
            if chosen {
                left -= 1;
            }
            let says = match &blocked {
                Some(why) => format!("can't: {why}"),
                None if connects_first(ws, cluster, cx) => {
                    "only watched in the background: connected first".to_owned()
                }
                None => String::new(),
            };
            TargetRow {
                cluster: cluster.clone(),
                shown: names.exact(cluster),
                choosable: blocked.is_none(),
                says,
                chosen,
            }
        })
        .collect();
    // Closes once any that can be chosen is no longer on the connection Home drew it on.
    let guards: Vec<_> = rows
        .iter()
        .filter(|row| row.choosable)
        .filter_map(|row| ws.connection_guard(&row.cluster, cx))
        .collect();
    let guard = super::ConnectionGuard::all(guards);
    let marks = guard.clone();
    let guard = guard.marking_only(Vec::new());
    let targets = cx.new(|cx| super::FleetTargets::new(rows, None, marks, cx));
    let text = choose_dialog(checked.choice, &checked.object, action.clusters.len());
    let read = targets.clone();
    let state = move |cx: &App| {
        let (note, blocked) = chosen_state(&read.read(cx).rows);
        super::ConfirmState { note, blocked }
    };
    let content = targets.clone().into();
    let this = cx.weak_entity();
    let action = action.clone();
    let drawn = checked.drawn;
    let on_ok = move |window: &mut Window, cx: &mut App| {
        let rows = &targets.read(cx).rows;
        if chosen_state(rows).1 {
            return false;
        }
        let chosen: Vec<String> = rows
            .iter()
            .filter(|row| row.chosen)
            .map(|row| row.cluster.clone())
            .collect();
        // Held to what was checked as the list opened, a dispatch's uids included.
        let only = FleetFromHomeProblem {
            drawn: drawn
                .iter()
                .filter(|d| chosen.contains(&d.cluster))
                .cloned()
                .collect(),
            clusters: chosen,
            ..action.clone()
        };
        let this = this.clone();
        // Once this list has closed: the next step is a dialog of its own.
        window.defer(cx, move |window, cx| {
            let _ = this.update(cx, |ws, cx| start(ws, &only, true, window, cx));
        });
        true
    };
    confirm::open_gated_guarded(window, cx, text, content, guard, state, on_ok);
}

/// The list that asks which clusters a Home fleet action acts on, in the words of the action.
fn choose_dialog(choice: FleetChoice, object: &FleetObject, count: usize) -> confirm::DialogText {
    let name = confirm::title_name(&flint_core::display::single_line(&object.name));
    let verb = match choice {
        FleetChoice::Scale => "Scale",
        _ => "Restart",
    };
    confirm::DialogText {
        title: format!("{verb} {name}: choose up to {MAX_OPEN_TOGETHER_MEMBERS} clusters"),
        text: format!(
            "Home shows this problem on {count} clusters, and a fleet action runs on \
             {MIN_CLUSTER_SET_MEMBERS} to {MAX_OPEN_TOGETHER_MEMBERS} at a time. Choose the ones \
             to {}. Nothing changes yet: the next step reviews and dry-runs it on each one \
             chosen, and shows the plan to confirm.\n\n{}",
            choice.verb(),
            super::object_lines(object).join("\n")
        ),
        ok: "Continue".to_owned(),
        cancel: "Cancel".to_owned(),
        id: "fleet-choose-description",
        default_cancel: false,
    }
}

/// What the cluster list says beside its buttons, and whether it can't go on yet: a run takes
/// [`MIN_CLUSTER_SET_MEMBERS`] to [`MAX_OPEN_TOGETHER_MEMBERS`] clusters.
fn chosen_state(rows: &[TargetRow]) -> (String, bool) {
    let chosen = rows.iter().filter(|r| r.chosen).count();
    if chosen < MIN_CLUSTER_SET_MEMBERS {
        return (
            format!("Choose at least {MIN_CLUSTER_SET_MEMBERS} clusters."),
            true,
        );
    }
    if chosen > MAX_OPEN_TOGETHER_MEMBERS {
        return (
            format!("Choose at most {MAX_OPEN_TOGETHER_MEMBERS} clusters."),
            true,
        );
    }
    (format!("{chosen} of {} chosen.", rows.len()), false)
}

/// Plans `action` on the clusters the core admitted, once Home still shows what it showed.
/// `order` is every cluster asked for, also those `reached` leaves out; `chosen` as [`start`]
/// takes it.
#[allow(clippy::too_many_arguments)]
fn admitted_then(
    ws: &mut Workspace,
    action: &FleetFromHomeProblem,
    order: &[String],
    chosen: bool,
    reached: Reached,
    admitted: Result<OpenedSet, String>,
    window: &mut Window,
    cx: &mut Context<Workspace>,
) {
    let last_one = last_one_kept(action, &reached);
    let checked = match check(ws, action, last_one, cx) {
        Ok(checked) => checked,
        Err(why) => {
            ws.refuse_held(refused(action, &why), cx);
            return;
        }
    };
    let names = ws.cluster_names(cx);
    let opened = match admitted {
        Ok(opened) if !opened.members.is_empty() => opened,
        Ok(opened) => {
            let why = too_few(&opened.left_out, last_one, &names);
            ws.refuse(refusal(checked.choice, &why), cx);
            return;
        }
        Err(why) => {
            ws.refuse(refusal(checked.choice, &why), cx);
            return;
        }
    };
    // Each admitted cluster with what Home drew of it. The core admitted only clusters on the
    // connection drawn, so one without it is not acted on.
    let mut members = Vec::new();
    let mut refused = Vec::new();
    for member in opened.members {
        let drawn = checked.drawn.iter().find(|d| d.cluster == member.context());
        match drawn.and_then(|d| Some((d.connection.clone()?, d.uid.clone()))) {
            Some((connection, uid)) => members.push(HomeMember {
                member,
                connection,
                uid,
            }),
            None => refused.push((
                member.context().to_owned(),
                format!(
                    "{} changed since Home showed it",
                    names.exact(member.context())
                ),
            )),
        }
    }
    let mut planned = plan_admitted(ws, members, order, reached, cx);
    planned.chosen = chosen;
    planned.refused.extend(refused);
    for left in &opened.left_out {
        if planned.refused.iter().any(|(c, _)| *c == left.context) {
            continue;
        }
        let why = left_out_why(left, &names);
        planned.refused.push((left.context.clone(), why));
    }
    if planned.acting.is_empty() {
        let lines = plan_lines(&planned.order, &planned.refused, None, |c| names.exact(c));
        // Says only why, in the words of the action clicked: there is nothing to confirm.
        let text = nothing_to_run(checked.choice, &checked.object, &lines);
        confirm::open(window, cx, text, |_, _| {});
        return;
    }
    match checked.choice {
        FleetChoice::Scale => ask_replicas(planned, checked.object, window, cx),
        _ => start_preview(
            ws,
            planned,
            FleetAction::RolloutRestart,
            checked.object,
            window,
            cx,
        ),
    }
}

/// The plan of a Home fleet action on `only` of the clusters `admitted` for it, in that order,
/// each left out where its own cluster's checks say, or once its connection is not the one Home
/// drew. Each review is bound to that connection and to the uid its row showed. Also what
/// Continue plans on: the clusters as admitted then, which a credentials change and restore at
/// the same server no longer matches. Those `reached` leaves out are left out, saying why.
pub(super) fn plan_admitted(
    ws: &Workspace,
    admitted: Vec<HomeMember>,
    only: &[String],
    reached: Reached,
    cx: &App,
) -> Planned {
    let names = ws.cluster_names(cx);
    let chosen: Vec<&HomeMember> = only
        .iter()
        .filter_map(|cluster| admitted.iter().find(|m| m.member.context() == cluster))
        .collect();
    let left = |cluster: &str| reached.left.iter().find(|(c, _)| c == cluster);
    let members = chosen
        .iter()
        .filter(|home| left(home.member.context()).is_none())
        .map(|home| {
            let cluster = home.member.context();
            let now = ws
                .cluster_summary(cluster, cx)
                .and_then(|summary| summary.connection_identity());
            let why = (now.as_ref() != Some(&home.connection))
                .then(|| format!("{} changed since Home showed it", names.exact(cluster)));
            (home.member.clone(), why)
        })
        .collect();
    let shown = chosen
        .iter()
        .filter_map(|home| Some((home.member.context().to_owned(), home.uid.clone()?)))
        .collect();
    let drawn = chosen
        .iter()
        .map(|home| (home.member.context().to_owned(), home.connection.clone()))
        .collect();
    let mut planned = plan_from(ws, &names, members, shown, Origin::Home(admitted), cx);
    planned.drawn = drawn;
    planned.refused.extend(reached.left);
    for (cluster, why) in reached.barred {
        planned.leave_out(&cluster, why);
    }
    planned.connection = reached.connection;
    planned.order = only.to_vec();
    planned
}

/// Why the core left `left` out, as a plan line says it.
fn left_out_why(left: &LeftOutMember, names: &ClusterNames) -> String {
    let shown = names.exact(&left.context);
    match left.reason {
        LeftOutReason::Removed => format!("{shown} is no longer in the kubeconfig"),
        LeftOutReason::Paused => format!("{shown} is paused: a kubeconfig file can't be read"),
        LeftOutReason::Provisional => {
            format!("{shown} is waiting for its kubeconfig to be confirmed")
        }
        LeftOutReason::Changed => format!("{shown} changed since Home showed it"),
    }
}

/// Why nothing runs when the core admitted too few of the clusters, or not the `last_one` kept.
fn too_few(left_out: &[LeftOutMember], last_one: bool, names: &ClusterNames) -> String {
    let why: Vec<String> = left_out.iter().map(|l| left_out_why(l, names)).collect();
    let why = why.join("; ");
    if last_one {
        return why;
    }
    format!("{why}, which leaves fewer than {MIN_CLUSTER_SET_MEMBERS} clusters to act on")
}

#[cfg(test)]
mod tests {
    use super::{choice_of, chooses_first, chosen_state, listed, size_refusal};
    use crate::ui::fleet_plan::FleetChoice;
    use crate::ui::fleet_plan::TargetRow;

    #[test]
    fn the_clusters_read_as_a_list() {
        let names = |n: &[&str]| n.iter().map(|s| (*s).to_owned()).collect::<Vec<_>>();
        assert_eq!(listed(&names(&["a"])), "a");
        assert_eq!(listed(&names(&["a", "b"])), "a and b");
        assert_eq!(listed(&names(&["a", "b", "c"])), "a, b and c");
    }

    #[test]
    fn home_asks_for_a_subset_past_the_fleet_limit() {
        assert_eq!(choice_of("restart"), Some(FleetChoice::RolloutRestart));
        assert_eq!(choice_of("scale"), Some(FleetChoice::Scale));
        assert_eq!(choice_of("delete"), None);
        assert!(size_refusal(1).is_some());
        assert!(size_refusal(2).is_none());
        assert!(size_refusal(5).is_none());
        // More than a run takes is not refused: the click asks which of them first.
        assert!(size_refusal(6).is_none());
        assert!(!chooses_first(5));
        assert!(chooses_first(6));
        assert!(chooses_first(32));
    }

    // covers #1152: the list of clusters asks for 2 to 5 of them before anything is reviewed.
    #[test]
    fn the_cluster_list_takes_two_to_five() {
        let rows = |chosen: usize| -> Vec<TargetRow> {
            (0..8)
                .map(|i| TargetRow {
                    cluster: format!("c{i}"),
                    shown: format!("c{i}"),
                    says: String::new(),
                    choosable: true,
                    chosen: i < chosen,
                })
                .collect()
        };
        assert_eq!(
            chosen_state(&rows(1)),
            ("Choose at least 2 clusters.".to_owned(), true)
        );
        assert_eq!(chosen_state(&rows(2)), ("2 of 8 chosen.".to_owned(), false));
        assert_eq!(chosen_state(&rows(5)), ("5 of 8 chosen.".to_owned(), false));
        assert_eq!(
            chosen_state(&rows(6)),
            ("Choose at most 5 clusters.".to_owned(), true)
        );
    }
}
