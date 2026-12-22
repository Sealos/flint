//! Feeds the open list's "Problems" toggle and the navigation's counts from the telemetry the
//! core already holds (#273). Reads only: it opens no overview, so it starts no feed.

// module-tests: list_problems_tests.rs

use std::collections::HashMap;
use std::sync::Arc;

use flint_core::ClusterId;
use flint_core::telemetry::TelemetrySnapshot;
use gpui_kit::*;

use super::super::alert_center::{AlertObject, AlertOverview, Alerts, Followed, Following};
use super::super::dashboard::HELM_RELEASES_KIND;
use super::super::list::ResourceList;
use super::super::list::problems::{ClusterProblems, nav_badges};
use super::super::registry::OpenObject;
use super::Workspace;

type Feeds = Vec<(ClusterId, Option<Arc<TelemetrySnapshot>>)>;

/// Which connection a cluster on screen is: a context moved to another server is another one.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(in crate::ui) struct FeedIdentity {
    pub(in crate::ui) cluster: ClusterId,
    pub(in crate::ui) generation: u64,
    pub(in crate::ui) endpoint: u64,
}

/// Which connections a read was started for.
pub(in crate::ui) struct ProblemRead {
    identities: Vec<FeedIdentity>,
    changes: u64,
}

/// The last values read, and the read under way.
#[derive(Default)]
pub(in crate::ui) struct ProblemFeed {
    identities: Vec<FeedIdentity>,
    /// Counts every change of `identities`, so a read that outlived one is refused even when
    /// the connections have come back to what they were.
    changes: u64,
    seen: Feeds,
    values: HashMap<ClusterId, ClusterProblems>,
    building: bool,
    _build: Option<Task<()>>,
}

impl ProblemFeed {
    /// Notes the connections on screen. Values read from any other are dropped. Returns whether
    /// they changed.
    pub(in crate::ui) fn follow(&mut self, identities: Vec<FeedIdentity>) -> bool {
        if self.identities == identities {
            return false;
        }
        self.identities = identities;
        self.changes += 1;
        self.values.clear();
        self.seen.clear();
        true
    }

    /// Marks a read of the connections followed now as under way.
    pub(in crate::ui) fn begin_read(&mut self) -> ProblemRead {
        self.building = true;
        ProblemRead {
            identities: self.identities.clone(),
            changes: self.changes,
        }
    }

    /// Takes a finished read, unless the connections changed while it ran.
    pub(in crate::ui) fn finish(
        &mut self,
        live: Vec<FeedIdentity>,
        read: &ProblemRead,
        values: HashMap<ClusterId, ClusterProblems>,
    ) {
        self.building = false;
        self.follow(live);
        if self.changes == read.changes && self.identities == read.identities {
            self.values = values;
        } else {
            self.seen.clear();
        }
    }

    #[cfg(test)]
    pub(in crate::ui) fn value(&self, cluster: &str) -> Option<&ClusterProblems> {
        self.values.get(cluster)
    }
}

fn same_feeds(a: &Feeds, b: &Feeds) -> bool {
    a.len() == b.len()
        && a.iter().zip(b).all(|((a_id, a), (b_id, b))| {
            a_id == b_id
                && match (a, b) {
                    (Some(a), Some(b)) => Arc::ptr_eq(a, b),
                    (None, None) => true,
                    _ => false,
                }
        })
}

impl Workspace {
    /// The connection of each cluster on screen.
    fn problem_identities(&self, cx: &App) -> Vec<FeedIdentity> {
        let model = self.model.read(cx);
        let identity = |id: &str| {
            let summary = model.clusters.iter().find(|s| s.info.name == id);
            FeedIdentity {
                cluster: id.to_owned(),
                generation: summary.map_or(0, |s| s.generation),
                endpoint: summary.map_or(0, |s| s.endpoint),
            }
        };
        match &self.sets.running {
            Some(run) => run
                .current_members()
                .map(|member| identity(member.context()))
                .collect(),
            None => self.cluster.iter().map(|id| identity(id)).collect(),
        }
    }

    /// The feed of each cluster on screen. A member that left its admitted server, or a slot
    /// that is not the one the views show, has none, so it reads as not checked.
    fn problem_feeds(&self, cx: &App) -> Feeds {
        let model = self.model.read(cx);
        let core = model.core();
        let snapshot = |id: &str| core.telemetry(id).map(|feed| feed.snapshot);
        if let Some(run) = &self.sets.running {
            return run
                .current_members()
                .map(|member| {
                    let id = member.context().to_owned();
                    let holds = model
                        .clusters
                        .iter()
                        .find(|summary| summary.info.name == id)
                        .is_some_and(|s| s.confirmed && member.same_endpoint(s));
                    // The feed bound to the admitted server, the one the set's dashboard counts,
                    // so both judge the member by its own thresholds.
                    let feed = self
                        .admitted_feed(member, holds, cx)
                        .map(|feed| feed.snapshot);
                    (id, feed)
                })
                .collect();
        }
        let (Some(cluster), Some(generation)) = (&self.cluster, self.generation) else {
            return Vec::new();
        };
        let feed = model
            .active_cluster()
            .filter(|active| {
                active.info.name == *cluster && active.generation == generation && active.confirmed
            })
            .and_then(|_| snapshot(cluster));
        vec![(cluster.clone(), feed)]
    }

    /// Reads what changed, off the UI thread, and shows the newest values. Called on the
    /// workspace's one-second tick; with nothing new it compares pointers and stops.
    pub(super) fn refresh_problems(&mut self, cx: &mut Context<Self>) {
        self.follow_alert_object(cx);
        let identities = self.problem_identities(cx);
        self.problem_feed.follow(identities.clone());
        self.show_problems(cx);
        if self.problem_feed.building {
            return;
        }
        let feeds = self.problem_feeds(cx);
        if same_feeds(&feeds, &self.problem_feed.seen) {
            return;
        }
        self.problem_feed.seen = feeds.clone();
        let read = self.problem_feed.begin_read();
        let job = cx.background_spawn(async move {
            feeds
                .into_iter()
                .map(|(id, feed)| (id, ClusterProblems::read(feed.as_deref())))
                .collect::<HashMap<_, _>>()
        });
        self.problem_feed._build = Some(cx.spawn(async move |this, cx| {
            let values = job.await;
            let _ = this.update(cx, |ws, cx| {
                let live = ws.problem_identities(cx);
                ws.problem_feed.finish(live, &read, values);
                ws.show_problems(cx);
            });
        }));
    }

    /// Drops what was read from a connection the moment the model says it changed, so no badge
    /// of the old server stays up until the next tick.
    pub(super) fn follow_problem_connections(&mut self, cx: &mut Context<Self>) {
        let identities = self.problem_identities(cx);
        if self.problem_feed.follow(identities) {
            self.show_problems(cx);
        }
    }

    /// Gives the open list and the navigation the values of the clusters on screen. A cluster
    /// not read yet is not checked, so values of the last cluster never show for this one. The
    /// counts cover what the list shows: its namespaces and, in a set, its chosen clusters.
    pub(super) fn show_problems(&mut self, cx: &mut Context<Self>) {
        let clusters: Vec<ClusterId> = match &self.sets.running {
            Some(run) => run
                .current_members()
                .map(|member| member.context().to_owned())
                .collect(),
            None => self.cluster.iter().cloned().collect(),
        };
        let values: HashMap<ClusterId, ClusterProblems> = clusters
            .iter()
            .map(|id| {
                let known = self.problem_feed.values.get(id).cloned();
                (id.clone(), known.unwrap_or_default())
            })
            .collect();
        let (namespaces, chosen) = match (&self.sets.running, &self.cluster) {
            (Some(run), _) => run.list.read(cx).problem_scope(),
            // The Overview counts every namespace, and so do the badges beside it.
            (None, Some(_)) if self.dashboard.is_some() => (Vec::new(), Vec::new()),
            (None, Some(cluster)) => (self.ui_state.namespace_filter(cluster).to_vec(), Vec::new()),
            (None, None) => (Vec::new(), Vec::new()),
        };
        let ordered: Vec<ClusterProblems> = clusters
            .iter()
            .filter(|id| chosen.is_empty() || chosen.contains(id))
            .filter_map(|id| values.get(id).cloned())
            .collect();
        self.nav.update(cx, |nav, cx| {
            nav.set_problem_badges(nav_badges(&ordered, &namespaces), cx)
        });
        if let Some(run) = &self.sets.running {
            run.list
                .update(cx, |list, cx| list.set_problems(values, cx));
        } else if let Some(list) = &self.list {
            list.update(cx, |list, cx| list.set_problems(values, cx));
        }
    }

    /// Tells a list just opened on the selected cluster what is known of its problems, so its rows
    /// do not wait for the next tick to say it and then grow a line.
    pub(super) fn show_problems_in(&self, list: &Entity<ResourceList>, cx: &mut App) {
        let Some(cluster) = &self.cluster else {
            return;
        };
        if let Some(known) = self.problem_feed.values.get(cluster).cloned() {
            let values = HashMap::from([(cluster.clone(), known)]);
            list.update(cx, |list, cx| list.set_problems(values, cx));
        }
    }

    /// Opens the object an alert is about, on its cluster, as a click on its problem row does:
    /// the list of its kind with the object selected and its detail shown, where Logs and Shell
    /// are one click away. It waits for the cluster's discovery, and an object that is gone is
    /// told by [`Self::follow_alert_object`]. Nothing here connects or signs in: the cluster
    /// was activated by the alert, which refuses one that needs either.
    pub(super) fn open_alert_object(
        &mut self,
        wanted: &AlertOverview,
        object: AlertObject,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        // A prompt may have been open meanwhile: the cluster must still be the one that raised it.
        if self.cluster.as_deref() != Some(wanted.context.as_str())
            || self.generation != Some(wanted.generation)
        {
            return;
        }
        let Some(center) = cx.try_global::<Alerts>().map(|alerts| alerts.0.clone()) else {
            return;
        };
        let target = self
            .cluster_summary(&wanted.context, cx)
            .and_then(|summary| {
                let server = summary.info.server.clone()?;
                Some((summary.read_pin(), summary.slot_binding(), server))
            });
        let Some((pin, slot, server)) = target else {
            // No server to pin the object to: the overview lists the problem as well.
            self.navigated(cx);
            self.leave_home();
            self.open_dashboard(window, cx);
            return;
        };
        let (again, object_again) = (wanted.clone(), object.clone());
        if self.asks_before_leaving(window, cx, move |ws, window, cx| {
            ws.open_alert_object(&again, object_again.clone(), window, cx);
        }) {
            return;
        }
        let (again, object_again) = (wanted.clone(), object.clone());
        if self.asks_before_leaving_set(window, cx, move |ws, window, cx| {
            ws.open_alert_object(&again, object_again.clone(), window, cx);
        }) {
            return;
        }
        let open = OpenObject {
            kind: object.kind.clone(),
            namespace: object.namespace.clone(),
            name: object.name.clone(),
            cluster: Some(wanted.context.clone()),
            server: Some(server),
        };
        self.begin_problem(open, slot, pin, window, cx);
        center.update(cx, |center, _| center.follow(wanted, object));
    }

    /// What became of the object an alert opened. Called each second.
    fn follow_alert_object(&mut self, cx: &mut Context<Self>) {
        let Some(center) = cx.try_global::<Alerts>().map(|alerts| alerts.0.clone()) else {
            return;
        };
        let Some(following) = center.read(cx).following().cloned() else {
            return;
        };
        let seen = self.alert_object_seen(&following, cx);
        let gave_up = center.update(cx, |center, cx| center.followed(seen, cx));
        if gave_up {
            // Nothing may open the object later on its own.
            self.home.opening_problem = None;
        }
    }

    fn alert_object_seen(&self, following: &Following, cx: &App) -> Followed {
        let model = self.model.read(cx);
        if self.cluster.as_deref() != Some(following.context.as_str())
            || self.home_shown(cx)
            || self.generation != Some(following.generation)
            || following
                .opened_at
                .is_some_and(|epoch| epoch != model.navigation_epoch)
        {
            return Followed::Over;
        }
        if following.object.kind == HELM_RELEASES_KIND {
            // Opening it shows the cluster's Helm releases tab, which needs no discovery.
            return if self.home.opening_problem.is_some() {
                Followed::Waiting(None)
            } else {
                Followed::Over
            };
        }
        let Some(entry) = self.nav_entry(&following.object.kind, cx) else {
            // The discovery is not in yet, or does not serve the kind: a click that could not
            // open it said so.
            return if self.home.opening_problem.is_some() {
                Followed::Waiting(None)
            } else {
                Followed::Over
            };
        };
        let namespace = following
            .object
            .namespace
            .clone()
            .filter(|_| entry.namespaced);
        let name = &following.object.name;
        let shown = self.detail.as_ref().is_some_and(|detail| {
            let object = detail.read(cx).object();
            object.kind == entry.id
                && object.namespace == namespace
                && &object.name == name
                && !detail.read(cx).is_gone()
        });
        if shown {
            return Followed::Over;
        }
        let Some(list) = self.list.as_ref().map(|list| list.read(cx)) else {
            return if self.home.opening_problem.is_some() {
                Followed::Waiting(None)
            } else {
                Followed::Over
            };
        };
        if *list.kind() != entry.id {
            return Followed::Waiting(None);
        }
        let asked = (namespace, name.clone());
        if list.pending_object() == Some(&asked) {
            return Followed::Waiting(Some(model.navigation_epoch));
        }
        let expected = match &asked.0 {
            Some(ns) => format!("{name} no longer exists in {ns}."),
            None => format!("{name} no longer exists."),
        };
        match list.missing_text() {
            Some(text) if text == expected => Followed::Gone(text),
            _ => Followed::Waiting(Some(model.navigation_epoch)),
        }
    }
}
