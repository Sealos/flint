//! One workload's logs across clusters (#1345): from a problem row on Home (every cluster whose
//! rows show the same workload) or on the set dashboard (every member), and from Open Set
//! Workload Logs on the set dashboard.
//!
//! Every cluster goes through [`Workspace::bound_log_read`], the same checks as a problem row's
//! own Logs: still on what it was read on, a connection it already has (its own, or its kept
//! read client while it is kept watching), never a sign-in, and, on the set dashboard, the
//! admitted member on that server. Each session opens through the core bound to that member
//! with [`flint_core::CoreHandle::open_logs_read`], which checks the read again when it pins the
//! session and at every client lookup after, so a change of definition ends that member's
//! stream. A cluster that can't be read is listed in the tab with why; at most
//! [`MAX_MEMBERS`] are read.

// module-tests: workspace_set_logs_tests.rs

use flint_core::{ClusterId, LogSubject, PodSet, WorkloadTarget};
use gpui_kit::*;

use super::super::dashboard::cross_cluster::RowRead;
use super::super::detail::{Opening, refused};
use super::super::dock::{DockTab, TabKey};
use super::super::registry::{
    ActionError, Bind, Guards, OpenProblemLogsAcross, OpenSetWorkloadLogs, RetrySetLogStreams,
};
use super::super::set_log_view::{
    self, MAX_MEMBERS, MemberLogs, OVER_CAP, SetLogRequest, SetLogView,
};
use super::Workspace;

#[cfg(test)]
#[path = "workspace_set_logs_tests.rs"]
mod tests;

/// Why a row's logs can't be merged across clusters.
pub(in crate::ui) const NOT_A_WORKLOAD: &str = "only a workload's logs are merged across clusters";
/// Why a Home row's logs have no other cluster to merge.
pub(in crate::ui) const ONE_CLUSTER: &str = "its workload has a problem on this cluster only";

/// The clusters a merged tab reads, each with what it was read on, in order.
type Plan = Vec<(ClusterId, Option<RowRead>)>;

impl Workspace {
    pub(super) fn bind_set_log_actions<B: Bind<Self>>(bind: B) -> B {
        bind.bind::<OpenProblemLogsAcross>(|ws, a, window, cx| {
            let plan = ws.across_plan(a, cx);
            ws.open_logs_across(plan, window, cx)
        })
        .bind::<OpenSetWorkloadLogs>(|ws, a, window, cx| {
            let plan = ws.set_workload_plan(a, cx);
            ws.open_logs_across(plan, window, cx)
        })
        .bind::<RetrySetLogStreams>(|ws, _, _, cx| {
            if let Some(view) = ws.dock.read(cx).active_set_logs().cloned() {
                view.update(cx, SetLogView::retry_failed);
            }
        })
    }

    pub(super) fn set_log_guards(guards: Guards<Self>) -> Guards<Self> {
        guards
            .add::<OpenProblemLogsAcross>(
                |ws, cx| ws.shown_problems(cx).is_some(),
                |ws, a, cx| {
                    let plan = ws
                        .across_plan(a, cx)
                        .map_err(rejected::<OpenProblemLogsAcross>)?;
                    ws.bind_plan(&plan, cx)
                        .map(drop)
                        .map_err(rejected::<OpenProblemLogsAcross>)
                },
            )
            .when::<RetrySetLogStreams>(|ws, cx| ws.dock.read(cx).active_set_logs().is_some())
            .add::<OpenSetWorkloadLogs>(
                |ws, cx| ws.set_dashboard_shown(cx),
                |ws, a, cx| {
                    let plan = ws
                        .set_workload_plan(a, cx)
                        .map_err(rejected::<OpenSetWorkloadLogs>)?;
                    ws.bind_plan(&plan, cx)
                        .map(drop)
                        .map_err(rejected::<OpenSetWorkloadLogs>)
                },
            )
    }

    /// Whether the set dashboard is what the main area shows.
    fn set_dashboard_shown(&self, cx: &App) -> bool {
        self.set_dashboard().is_some() && !self.home_shown(cx)
    }

    /// The problem row menu's entry for `row`'s merged logs: its label, and whether it can run
    /// now or why not. `None` for a row that has no other cluster to merge.
    pub(super) fn across_entry(&self, row: &str, cx: &App) -> Option<(String, Result<(), String>)> {
        let plan = self
            .across_plan(
                &OpenProblemLogsAcross {
                    row: row.to_owned(),
                },
                cx,
            )
            .ok()?;
        let bound = self.bind_plan(&plan, cx);
        let readable = bound
            .as_ref()
            .map_or(0, |bound| bound.iter().filter(|(_, b)| b.is_ok()).count());
        let total = plan.1.len();
        let label = match (self.home_shown(cx), readable == total) {
            (true, true) => format!("Logs on all {total} clusters"),
            (true, false) => format!("Logs on {readable} of {total} clusters"),
            (false, true) => "Logs on every member".to_owned(),
            (false, false) => format!("Logs on {readable} of {total} members"),
        };
        Some((label, bound.map(drop)))
    }

    /// What `a`'s row's merged logs read: its workload, and the clusters to read it on.
    pub(super) fn across_plan(
        &self,
        a: &OpenProblemLogsAcross,
        cx: &App,
    ) -> Result<(LogSubject, Plan), String> {
        let row = self
            .problem_row::<OpenProblemLogsAcross>(&a.row, cx)
            .map_err(|e| super::super::detail::reason(&e))?;
        let subject = match &row.logs {
            Ok(subject @ LogSubject::Workload(_)) => subject.clone(),
            Ok(LogSubject::Pod(_)) => return Err(NOT_A_WORKLOAD.to_owned()),
            Err(why) => return Err((*why).to_owned()),
        };
        let problems = self.shown_problems(cx).expect("the row is drawn");
        // Every drawn row of the same workload, by cluster, the row's own first.
        let mut plan: Plan = vec![(row.cluster.clone(), row.read.clone())];
        for id in problems.row_ids() {
            let Some(other) = problems.row_target(&id) else {
                continue;
            };
            if other.logs.as_ref().ok() == Some(&subject)
                && !plan.iter().any(|(cluster, _)| *cluster == other.cluster)
            {
                plan.push((other.cluster, other.read));
            }
        }
        if !self.home_shown(cx) {
            // The set dashboard: every member, each on what its card was read on.
            for member in self.sets.member_contexts() {
                if !plan.iter().any(|(cluster, _)| *cluster == member) {
                    let read = self.card_read(&member, cx);
                    plan.push((member, read));
                }
            }
        }
        if plan.len() < 2 {
            return Err(ONE_CLUSTER.to_owned());
        }
        Ok((subject, plan))
    }

    /// What Open Set Workload Logs reads: the workload `a` names on every member of the open
    /// set, each on what its dashboard card was read on.
    fn set_workload_plan(
        &self,
        a: &OpenSetWorkloadLogs,
        cx: &App,
    ) -> Result<(LogSubject, Plan), String> {
        if !self.set_dashboard_shown(cx) {
            return Err("open the set dashboard first".to_owned());
        }
        let kind = set_log_view::kind_of(&a.kind)
            .ok_or_else(|| format!("{} is not a workload kind", a.kind))?;
        let (namespace, name) = (a.namespace.trim(), a.name.trim());
        if namespace.is_empty() || name.is_empty() {
            return Err("give the workload's namespace and name".to_owned());
        }
        let subject = LogSubject::Workload(WorkloadTarget {
            namespace: namespace.to_owned(),
            pods: PodSet::Workload {
                kind,
                name: name.to_owned(),
            },
            container: None,
        });
        let plan: Plan = self
            .sets
            .member_contexts()
            .into_iter()
            .map(|member| {
                let read = self.card_read(&member, cx);
                (member, read)
            })
            .collect();
        if plan.is_empty() {
            return Err("the set has no members".to_owned());
        }
        Ok((subject, plan))
    }

    /// What the set dashboard's card of `cluster` was read on, once known in full.
    fn card_read(&self, cluster: &str, cx: &App) -> Option<RowRead> {
        let view = self.set_dashboard()?;
        let model = &view.read(cx).model;
        let card = model.card(cluster)?;
        (!card.server.is_empty() && card.definition != 0 && card.fingerprint != 0).then(|| {
            RowRead {
                server: card.server.clone(),
                definition: card.definition,
                fingerprint: card.fingerprint,
            }
        })
    }

    /// Each cluster of `plan` with the member and read its session is bound to, or why it can't
    /// be read now; past [`MAX_MEMBERS`] read, why it is not read. Refused when none can be.
    #[allow(clippy::type_complexity)]
    fn bind_plan(
        &self,
        plan: &(LogSubject, Plan),
        cx: &App,
    ) -> Result<
        Vec<(
            ClusterId,
            Result<
                (
                    Option<flint_core::handle::AdmittedMember>,
                    flint_core::handle::ReadOn,
                ),
                String,
            >,
        )>,
        String,
    > {
        let bound: Vec<_> = plan
            .1
            .iter()
            .scan(0, |reading, (cluster, read)| {
                // The cap counts clusters that are read: one that can't be leaves its place to
                // the next, in the plan's order (worst first on Home, the row's own first).
                let binding = match *reading < MAX_MEMBERS {
                    true => self.bound_log_read(cluster, read.as_ref(), cx),
                    false => Err(OVER_CAP.to_owned()),
                };
                *reading += usize::from(binding.is_ok());
                Some((cluster.clone(), binding))
            })
            .collect();
        if bound.iter().any(|(_, b)| b.is_ok()) {
            return Ok(bound);
        }
        let (cluster, why) = bound
            .iter()
            .find_map(|(cluster, b)| b.as_ref().err().map(|why| (cluster, why)))
            .expect("a plan has a cluster");
        Err(format!("{}: {why}", self.cluster_names(cx).exact(cluster)))
    }

    /// Opens (or shows) the merged log tab `plan` reads, or says why it can't.
    fn open_logs_across(
        &mut self,
        plan: Result<(LogSubject, Plan), String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let bound = plan.and_then(|plan| {
            let bound = self.bind_plan(&plan, cx)?;
            Ok((plan.0, bound))
        });
        let (subject, bound) = match bound {
            Ok(bound) => bound,
            Err(why) => {
                self.refuse(refused(Opening::Logs, &why), cx);
                return;
            }
        };
        // The tab is bound to every member's read too: once one is read on another
        // connection, opening it again makes a new tab rather than showing this one.
        let binding = {
            use std::hash::{Hash, Hasher};
            let mut hasher = std::collections::hash_map::DefaultHasher::new();
            for (cluster, bound) in &bound {
                cluster.hash(&mut hasher);
                match bound {
                    Ok((_, read_on)) => super::read_binding(read_on).hash(&mut hasher),
                    Err(why) => why.hash(&mut hasher),
                }
            }
            hasher.finish().max(1)
        };
        let names = self.cluster_names(cx);
        // By name, so the same workload on the same clusters is one tab whichever row opened it.
        let mut clusters: Vec<_> = bound.iter().map(|(cluster, _)| cluster.clone()).collect();
        clusters.sort();
        let request = SetLogRequest {
            origin: clusters[0].clone(),
            subject: subject.clone(),
            clusters,
        };
        // Each member's core, bound to it: the sessions open only if a new tab is made.
        let members: Vec<_> = bound
            .into_iter()
            .map(|(cluster, binding)| {
                let binding = binding
                    .map(|(member, read_on)| (self.session_core(member.as_ref(), cx), read_on));
                (names.of(&cluster), cluster, binding)
            })
            .collect();
        let key = TabKey::SetLogs(request.clone());
        let cluster = self.tab_cluster(&key, cx).bound_to(binding);
        self.open_tab(
            key,
            cluster,
            move |_, cx| {
                let members = members
                    .into_iter()
                    .map(|(shown, cluster, binding)| MemberLogs {
                        source: binding.map(|(core, read_on)| {
                            core.open_logs_read(
                                &cluster,
                                read_on,
                                subject.clone(),
                                SetLogRequest::options(),
                            )
                        }),
                        shown,
                        cluster,
                    })
                    .collect();
                DockTab::SetLogs(cx.new(|cx| SetLogView::new(request, members, cx)))
            },
            true,
            window,
            cx,
        );
    }
}

fn rejected<A: Action>(why: String) -> ActionError {
    ActionError::rejected::<A>(why)
}
