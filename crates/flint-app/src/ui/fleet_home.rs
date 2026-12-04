//! Fleet actions started from Home's problem list (#1066, UP-103): restart or scale a workload
//! on the watched clusters whose problem rows name it.
//!
//! Home adds no path to a write. A click names the workload and the clusters its rows are on,
//! with each cluster's feed and connection as Home drew them, and is refused unless Home still
//! shows exactly those rows, each on that connection. The core then admits each cluster on the
//! server its row was read from and on exactly the connection Home drew it on, under the checks
//! that admit a cluster set's member, without opening a set or connecting anything; it is held
//! to that again once the core has answered. From there it is a cluster set's fleet action: the
//! same preview, plan, confirmation and run, with each cluster's review bound to the workload's
//! uid its row showed and, in the core, to the connection Home drew. A cluster that is not
//! connected, paused or protected is left out with why, by its own checks and not any cluster
//! set's row, and the run stops once any acting cluster's connection is no longer the one it was
//! reviewed on. Continue holds the clusters left to the same connections and uids.

use flint_core::ConnectionIdentity;
use flint_core::KindId;
use flint_core::cluster_sets::{MAX_CLUSTER_SET_MEMBERS, MIN_CLUSTER_SET_MEMBERS};
use flint_core::display::ClusterNames;
use flint_core::fleet::{FleetAction, FleetObject};
use flint_core::handle::{AdmittedMember, LeftOutMember, LeftOutReason, OpenedSet};
use flint_core::problems::WorkloadKind;
use flint_core::settings::ClusterPin;
use gpui_kit::*;

use super::super::confirm;
use super::super::dashboard::FeedId;
use super::super::dashboard::cross_cluster::{
    ProblemWorkload, WorkloadGroup, WorkloadOn, workload_of_plural,
};
use super::super::fleet_plan::{FleetChoice, plan_dialog, plan_lines};
use super::super::registry::FleetFromHomeProblem;
use super::super::workspace::Workspace;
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

/// Why a run on `count` clusters can't start, if it can't: as many as a cluster set holds.
fn size_refusal(count: usize) -> Option<String> {
    (!(MIN_CLUSTER_SET_MEMBERS..=MAX_CLUSTER_SET_MEMBERS).contains(&count)).then(|| {
        format!(
            "a fleet action runs on {MIN_CLUSTER_SET_MEMBERS} to {MAX_CLUSTER_SET_MEMBERS} \
             clusters, and Home shows this problem on {count}"
        )
    })
}

/// The fleet actions Home offers on each of `groups`, with each cluster as drawn now.
pub(in crate::ui) fn offers(ws: &Workspace, groups: &[WorkloadGroup], cx: &App) -> Vec<HomeFleet> {
    let names = ws.cluster_names(cx);
    let running = (super::running(ws, cx) > 0)
        .then(|| "a fleet run is still going in this window".to_owned());
    groups
        .iter()
        .map(|group| {
            let why = running.clone().or_else(|| size_refusal(group.on.len()));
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
                    clusters: group.on.iter().map(|on| on.cluster.clone()).collect(),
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

/// Why Home can't start `action` now, or what it is for: Home must show the workload's problem
/// on exactly its clusters, each on the server its row was read from and, for a click, from the
/// feed and on the connection Home drew it with.
fn check(ws: &Workspace, action: &FleetFromHomeProblem, cx: &App) -> Result<Checked, String> {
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
    if let Some(why) = size_refusal(action.clusters.len()) {
        return Err(why);
    }
    let workload = ProblemWorkload {
        kind,
        namespace: action.namespace.clone(),
        name: action.name.clone(),
    };
    let on: Vec<WorkloadOn> = ws
        .home_problems(cx)
        .workload_groups()
        .iter()
        .find(|group| group.workload == workload)
        .map(|group| group.on.clone())
        .unwrap_or_default();
    let changed = || {
        "Home no longer shows this problem on the same clusters and connections. Look at Home \
         again and start it from there"
            .to_owned()
    };
    let mut unique = action.clusters.clone();
    unique.sort_unstable();
    unique.dedup();
    if unique.len() != action.clusters.len()
        || on.len() != action.clusters.len()
        || !on.iter().all(|on| action.clusters.contains(&on.cluster))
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
    check(ws, action, cx).map(drop)
}

/// A refusal of `action`, as the error line says it.
fn refused(action: &FleetFromHomeProblem, why: &str) -> String {
    match choice_of(&action.action) {
        Some(choice) => refusal(choice, why),
        None => format!("Can't start a fleet action from Home: {why}."),
    }
}

/// Starts `action` from Home: the core admits each of its clusters on the server Home showed,
/// and, if Home still shows the same, the cluster set's fleet path takes over.
pub(in crate::ui) fn request(
    ws: &mut Workspace,
    action: &FleetFromHomeProblem,
    window: &mut Window,
    cx: &mut Context<Workspace>,
) {
    let checked = match check(ws, action, cx) {
        Ok(checked) => checked,
        Err(why) => {
            ws.refuse(refused(action, &why), cx);
            return;
        }
    };
    // Held to what Home shows now, whether or not the click carried what it drew.
    let held = FleetFromHomeProblem {
        drawn: checked.drawn,
        ..action.clone()
    };
    // The core admits each cluster only on the connection Home drew, even before this window
    // has caught up with a change.
    let pins = checked.pins.into_iter().zip(held.drawn.iter());
    let admit = ws.core(cx).preview_running_set_drawn(
        pins.map(|(pin, drawn)| (pin, drawn.connection.clone()))
            .collect(),
    );
    let handle = window.window_handle();
    let task = cx.spawn(async move |this, cx| {
        let admitted = admit.await;
        let _ = cx.update_window(handle, |_, window, cx| {
            let _ = this.update(cx, |ws, cx| admitted_then(ws, &held, admitted, window, cx));
        });
    });
    ws.set_write_review(task);
}

/// Plans `action` on the clusters the core admitted, once Home still shows what it showed.
fn admitted_then(
    ws: &mut Workspace,
    action: &FleetFromHomeProblem,
    admitted: Result<OpenedSet, String>,
    window: &mut Window,
    cx: &mut Context<Workspace>,
) {
    let checked = match check(ws, action, cx) {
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
            let why = too_few(&opened.left_out, &names);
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
    let mut planned = plan_admitted(ws, members, &action.clusters, cx);
    planned.refused.extend(refused);
    for left in &opened.left_out {
        let why = left_out_why(left, &names);
        planned.refused.push((left.context.clone(), why));
    }
    if planned.acting.is_empty() {
        let lines = plan_lines(&planned.order, &planned.refused, None, |c| names.exact(c));
        // Says only why: there is nothing to confirm.
        let (text, _) = plan_dialog(&FleetAction::RolloutRestart, &checked.object, &lines);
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
/// the same server no longer matches.
pub(super) fn plan_admitted(
    ws: &Workspace,
    admitted: Vec<HomeMember>,
    only: &[String],
    cx: &App,
) -> Planned {
    let names = ws.cluster_names(cx);
    let chosen: Vec<&HomeMember> = only
        .iter()
        .filter_map(|cluster| admitted.iter().find(|m| m.member.context() == cluster))
        .collect();
    let members = chosen
        .iter()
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

/// Why nothing runs when the core admitted too few of the clusters.
fn too_few(left_out: &[LeftOutMember], names: &ClusterNames) -> String {
    let why: Vec<String> = left_out.iter().map(|l| left_out_why(l, names)).collect();
    format!(
        "{}, which leaves fewer than {MIN_CLUSTER_SET_MEMBERS} clusters to act on",
        why.join("; ")
    )
}

#[cfg(test)]
mod tests {
    use super::{choice_of, listed, size_refusal};
    use crate::ui::fleet_plan::FleetChoice;

    #[test]
    fn the_clusters_read_as_a_list() {
        let names = |n: &[&str]| n.iter().map(|s| (*s).to_owned()).collect::<Vec<_>>();
        assert_eq!(listed(&names(&["a"])), "a");
        assert_eq!(listed(&names(&["a", "b"])), "a and b");
        assert_eq!(listed(&names(&["a", "b", "c"])), "a, b and c");
    }

    #[test]
    fn home_offers_restart_and_scale_on_as_many_clusters_as_a_set_holds() {
        assert_eq!(choice_of("restart"), Some(FleetChoice::RolloutRestart));
        assert_eq!(choice_of("scale"), Some(FleetChoice::Scale));
        assert_eq!(choice_of("delete"), None);
        assert!(size_refusal(1).is_some());
        assert!(size_refusal(2).is_none());
        assert!(size_refusal(5).is_none());
        let six = size_refusal(6).unwrap();
        assert!(six.contains("2 to 5") && six.contains("on 6"), "{six}");
    }
}
