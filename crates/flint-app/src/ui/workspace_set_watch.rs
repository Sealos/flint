//! Watching the running set as one unit: "Watch Set" asks the core to keep each member it can
//! watched, as the set admitted it, in one request ([`flint_core::CoreHandle::watch_set`]), and
//! the set bar shows what the core did and each member's watch, sign-in and alert state.
//!
//! Nothing here gives background sign-in consent: a member whose sign-in runs a command without
//! it is skipped and named ([`set_watch::plan`]).

// module-tests: workspace_sets_tests.rs

use std::collections::BTreeMap;

use flint_core::ClusterId;
use flint_core::handle::AdmittedMember;
use flint_core::keep_watching::{BackgroundSignIn, SetWatchOutcome};
use gpui_kit::*;

use super::super::super::alert_center::menu::SetMember;
use super::super::super::alert_reach::Alerting;
use super::super::super::clusters::{kept_watching, moved_word};
use super::super::super::registry::{Bind, WatchClusterSet};
use super::super::super::set_watch::{self, Standing, WatchNote, WatchPlan};
use super::{RunningSet, Workspace};

/// Why a member that left the server it was opened on is not watched by its set.
const LEFT_ITS_SERVER: &str = "it changed since the set opened: open the set again";

impl Workspace {
    pub(super) fn bind_set_watch_actions<B: Bind<Self>>(bind: B) -> B {
        bind.bind::<WatchClusterSet>(Self::watch_set)
    }

    /// Whether `member` still shows the server and endpoint it was admitted on, and was not
    /// marked changed since.
    fn set_member_current(&self, run: &RunningSet, member: &AdmittedMember, cx: &App) -> bool {
        let cluster = member.context();
        !run.changed.contains(cluster)
            && self.model.read(cx).clusters.iter().any(|summary| {
                summary.info.name == cluster
                    && summary.info.server.as_deref() == Some(member.server())
                    && member.same_endpoint(summary)
            })
    }

    /// The running set's members, for its header's Alerts menu: one no longer what the set opened
    /// is offered no choice under its name.
    pub(in super::super) fn set_alert_members(&self, cx: &App) -> Vec<SetMember> {
        self.sets.running.as_ref().map_or_else(Vec::new, |run| {
            run.members
                .iter()
                .map(|member| SetMember {
                    cluster: member.context().to_owned(),
                    current: self.set_member_current(run, member, cx),
                })
                .collect()
        })
    }

    /// What "Watch Set" would ask now for the running set: the members still on the server and
    /// endpoint they were opened on are planned by their keep-watching views; the others are
    /// skipped.
    pub(super) fn set_watch_plan(&self, run: &RunningSet, cx: &App) -> WatchPlan {
        let mut left: Vec<(ClusterId, String)> = Vec::new();
        let current: Vec<&str> = run
            .members
            .iter()
            .filter(|member| {
                let still = self.set_member_current(run, member, cx);
                if !still {
                    left.push((member.context().to_owned(), LEFT_ITS_SERVER.to_owned()));
                }
                still
            })
            .map(|member| member.context())
            .collect();
        let mut plan = set_watch::plan(&current, &self.model.read(cx).keep_watching_views());
        left.append(&mut plan.skipped);
        plan.skipped = left;
        plan
    }

    /// Each member's standing, as far as a "Watch Set" note depends on it.
    fn set_watch_standing(&self, run: &RunningSet, cx: &App) -> BTreeMap<ClusterId, Standing> {
        let model = self.model.read(cx);
        run.members
            .iter()
            .map(|member| {
                let id = member.context();
                let changed = !self.set_member_current(run, member, cx);
                (
                    id.to_owned(),
                    Standing::of(model.keep_watching(id), changed),
                )
            })
            .collect()
    }

    /// Asks the core to keep each member of the running set that can be watched, as the set
    /// admitted it. The set bar says it is asking, then what the core did: which members it
    /// saved and which it refused, and why, and each member skipped here.
    fn watch_set(&mut self, _: &WatchClusterSet, _: &mut Window, cx: &mut Context<Self>) {
        let Some(run) = self.sets.running.as_ref() else {
            return;
        };
        let plan = self.set_watch_plan(run, cx);
        let names = self.cluster_names(cx);
        let members: Vec<AdmittedMember> = run
            .members
            .iter()
            .filter(|member| plan.turn_on.iter().any(|id| id == member.context()))
            .cloned()
            .collect();
        let standing = self.set_watch_standing(run, cx);
        let token = run.token;
        let asked = (!members.is_empty()).then(|| self.model.read(cx).core().watch_set(&members));
        let outcome = asked.is_none().then(SetWatchOutcome::default);
        let text = set_watch::note(&plan, outcome.as_ref(), |id| names.exact(id));
        let Some(run) = self.sets.running.as_mut() else {
            return;
        };
        run.watch_ask += 1;
        let ask = run.watch_ask;
        run.watch_note = Some(WatchNote::new(text, standing));
        if let Some(asked) = asked {
            cx.spawn(async move |ws, cx| {
                let outcome = asked.await;
                let _ = ws.update(cx, |ws, cx| {
                    ws.set_watch_answered(token, ask, &plan, &outcome, cx);
                });
            })
            .detach();
        }
        cx.notify();
    }

    /// The core's answer to "Watch Set" ask `ask` of the view opened as `token`: shown unless
    /// the view or a later ask replaced it.
    fn set_watch_answered(
        &mut self,
        token: u64,
        ask: u64,
        plan: &WatchPlan,
        outcome: &SetWatchOutcome,
        cx: &mut Context<Self>,
    ) {
        let Some(run) = self.sets.running.as_ref() else {
            return;
        };
        if run.token != token || run.watch_ask != ask {
            return;
        }
        let names = self.cluster_names(cx);
        let text = set_watch::note(plan, Some(outcome), |id| names.exact(id));
        let standing = self.set_watch_standing(run, cx);
        if let Some(run) = self.sets.running.as_mut() {
            run.watch_note = Some(WatchNote::new(text, standing));
        }
        cx.notify();
    }

    /// Drops the "Watch Set" note once a member it names was turned off, paused or changed since:
    /// it no longer says what is so.
    pub(in super::super) fn check_set_watch_note(&mut self, cx: &mut Context<Self>) {
        let Some(run) = self.sets.running.as_ref() else {
            return;
        };
        if run.watch_note.is_none() {
            return;
        }
        let standing = self.set_watch_standing(run, cx);
        let Some(run) = self.sets.running.as_mut() else {
            return;
        };
        if run
            .watch_note
            .as_mut()
            .is_some_and(|note| !note.holds(&standing))
        {
            run.watch_note = None;
            cx.notify();
        }
    }

    /// Whether `cluster` is kept watched in the background now.
    fn set_member_kept(&self, cluster: &str, cx: &App) -> bool {
        kept_watching(self.model.read(cx).keep_watching(cluster))
    }

    /// The set bar's [`set_watch::close_note`]: the members closing the set stops checking.
    pub(super) fn set_close_note(&self, run: &RunningSet, cx: &App) -> Option<String> {
        let names = self.cluster_names(cx);
        let only: Vec<String> = run
            .members
            .iter()
            .map(|member| member.context())
            .filter(|cluster| {
                set_watch::stops_with_set(
                    &self.model.read(cx).coverage_of(cluster),
                    self.set_member_kept(cluster, cx),
                    self.cluster.as_deref() == Some(*cluster),
                    self.set_member_cause(run, cluster, cx),
                )
            })
            .map(|cluster| names.exact(cluster))
            .collect();
        set_watch::close_note(&only)
    }

    /// The set bar's words for `member` of the running set: its watch, background sign-in and
    /// alert state, or that it changed since the set opened, rather than another server's state
    /// under its name.
    pub(super) fn set_member_watch(
        &self,
        run: &RunningSet,
        member: &AdmittedMember,
        cx: &App,
    ) -> String {
        let cluster = member.context();
        if run.disconnected.contains(cluster) {
            return "disconnected".to_owned();
        }
        if !self.set_member_current(run, member, cx) {
            return set_watch::MEMBER_CHANGED.to_owned();
        }
        let model = self.model.read(cx);
        let view = model.keep_watching(cluster);
        let unread = model
            .clusters
            .iter()
            .find(|summary| summary.info.name == cluster)
            .and_then(|summary| model.sidebar_status(summary).phase.word());
        let kept = self.set_member_kept(cluster, cx);
        // The set's list and the bar must not disagree: no rows is not "connected".
        let cause = (!kept)
            .then(|| self.set_member_cause(run, cluster, cx))
            .flatten();
        let unread = set_watch::unread_word(cause)
            .or(unread)
            .or_else(|| moved_word(&model.coverage_of(cluster), view));
        set_watch::member_state(
            &model.coverage_of(cluster),
            view.and_then(|view| view.session),
            kept,
            unread,
            view.is_some_and(|view| view.sign_in == BackgroundSignIn::On),
            Alerting::named(model, cluster),
        )
    }
}
