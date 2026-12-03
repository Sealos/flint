//! Watching the running set as one unit: "Watch Set" turns Keep Watching on for each member it
//! can, through the same per-cluster request as the cluster's own button, and the set bar shows
//! each member's watch, sign-in and alert state.
//!
//! Nothing here gives background sign-in consent: a member whose sign-in runs a command without
//! it is skipped and named ([`set_watch::plan`]).

// module-tests: workspace_sets_tests.rs

use flint_core::ClusterId;
use gpui_kit::*;

use super::super::super::registry::{Bind, WatchClusterSet};
use super::super::super::set_watch::{self, WatchPlan};
use super::{RunningSet, Workspace};

/// Why a member that left the server it was opened on is not watched by its set.
const LEFT_ITS_SERVER: &str = "it changed since the set opened: open the set again";

impl Workspace {
    pub(super) fn bind_set_watch_actions<B: Bind<Self>>(bind: B) -> B {
        bind.bind::<WatchClusterSet>(Self::watch_set)
    }

    /// What "Watch Set" would do now for the running set: the members still on the server and
    /// endpoint they were opened on are planned by their keep-watching views; the others are
    /// skipped.
    pub(super) fn set_watch_plan(&self, run: &RunningSet, cx: &App) -> Result<WatchPlan, String> {
        let model = self.model.read(cx);
        let mut left: Vec<(ClusterId, String)> = Vec::new();
        let current: Vec<&str> = run
            .members
            .iter()
            .filter(|member| {
                let cluster = member.context();
                let still = !run.changed.contains(cluster)
                    && model.clusters.iter().any(|summary| {
                        summary.info.name == cluster
                            && summary.info.server.as_deref() == Some(member.server())
                            && member.same_endpoint(summary)
                    });
                if !still {
                    left.push((cluster.to_owned(), LEFT_ITS_SERVER.to_owned()));
                }
                still
            })
            .map(|member| member.context())
            .collect();
        let mut plan = set_watch::plan(&current, &model.keep_watching_views())?;
        left.append(&mut plan.skipped);
        plan.skipped = left;
        Ok(plan)
    }

    /// Turns Keep Watching on for each member of the running set that can be, at the definition
    /// its view shows, and says what it did and skipped in the set bar. The core checks each
    /// request again, as for the cluster's own button.
    fn watch_set(&mut self, _: &WatchClusterSet, _: &mut Window, cx: &mut Context<Self>) {
        let Some(run) = self.sets.running.as_ref() else {
            return;
        };
        let note = match self.set_watch_plan(run, cx) {
            Ok(plan) => {
                let names = self.cluster_names(cx);
                for (cluster, definition) in plan.turn_on.clone() {
                    self.model
                        .update(cx, |m, _| m.set_keep_watching(cluster, Some(definition)));
                }
                set_watch::summary(&plan, |id| names.exact(id))
            }
            Err(why) => why,
        };
        if let Some(run) = self.sets.running.as_mut() {
            run.watch_note = Some(note);
        }
        cx.notify();
    }

    /// The set bar's words for `cluster`, a member of the running set: its watch, background
    /// sign-in and alert state.
    pub(super) fn set_member_watch(&self, cluster: &str, cx: &App) -> String {
        let model = self.model.read(cx);
        let server = model
            .clusters
            .iter()
            .find(|summary| summary.info.name == cluster)
            .and_then(|summary| summary.info.server.as_deref());
        let readable = model.settings_error.is_none();
        let alerts = readable
            && model
                .settings
                .alerts_on_while(cluster, server, model.any_kept_watching());
        set_watch::member_state(model.keep_watching(cluster), alerts)
    }
}
