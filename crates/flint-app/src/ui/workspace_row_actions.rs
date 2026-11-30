//! What a row's menu does beyond Logs and Shell (#251): Copy Name, Show Pods of a workload, and
//! the logs of a CronJob's latest Job. Each action names the row it was chosen on, so it stays on
//! that row, and for the reads its cluster, whatever gets selected while the menu is open.

// module-tests: row_actions_tests.rs

use std::sync::Arc;

use flint_core::{
    Freshness, KindId, LogSubject, PodSet, WorkloadKind, WorkloadPod, WorkloadTarget,
};
use gpui_kit::*;

use super::super::detail::{Opening, reason, refused};
use super::super::list::{CountedObjects, FoundBy, ObjectFilter};
use super::super::log_view::LogRequest;
use super::super::registry::{ActionError, Bind, CopyRowName, Guards, OpenJobLogs, ShowPods};
use super::super::row_menu::{row_name_text, show_pods_refused};
use super::Workspace;

/// How long "Copied" stays shown.
pub(in crate::ui) const COPIED_NAME_SHOWN: std::time::Duration = std::time::Duration::from_secs(2);

/// The workload kind named as `plural` or `plural.group`.
fn workload_kind(kind: &str) -> Option<WorkloadKind> {
    let (plural, group) = kind.split_once('.').unwrap_or((kind, ""));
    WorkloadKind::from_kind(&KindId::new(group, plural))
}

impl Workspace {
    pub(super) fn bind_row_actions<B: Bind<Self>>(bind: B) -> B {
        bind.bind::<CopyRowName>(Self::copy_row_name)
            .bind::<ShowPods>(Self::show_pods)
            .bind::<OpenJobLogs>(Self::open_job_logs)
    }

    pub(super) fn guard_row_actions(guards: Guards<Self>) -> Guards<Self> {
        guards
            .add::<CopyRowName>(
                |_, _| true,
                |_, a, _| match a.name.trim().is_empty() {
                    true => Err(ActionError::rejected::<CopyRowName>("give the name")),
                    false => Ok(()),
                },
            )
            .add::<ShowPods>(|_, _| true, |ws, a, cx| ws.check_show_pods(a, cx).map(drop))
            .add::<OpenJobLogs>(|_, _| true, |_, a, _| check_job_logs(a))
    }

    pub(super) fn copy_row_name(
        &mut self,
        a: &CopyRowName,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let text = row_name_text(a.namespace.as_deref(), &a.name);
        cx.write_to_clipboard(ClipboardItem::new_string(text.clone()));
        self.copied_name = Some(text);
        let shown = cx.background_executor().timer(COPIED_NAME_SHOWN);
        self._copied_name = cx.spawn(async move |this, cx| {
            shown.await;
            let _ = this.update(cx, |ws, cx| {
                ws.copied_name = None;
                cx.notify();
            });
        });
        cx.notify();
    }

    /// The workload kind of `a`, if its pods can be shown now: the row's cluster is the one
    /// open (a set's rows are of its members, whose pods are not this list), connected.
    fn check_show_pods(&self, a: &ShowPods, cx: &App) -> Result<WorkloadKind, ActionError> {
        let Some(kind) = workload_kind(&a.kind) else {
            return Err(ActionError::rejected::<ShowPods>(
                "only workloads have pods to show",
            ));
        };
        if a.namespace.trim().is_empty() || a.name.trim().is_empty() {
            return Err(ActionError::rejected::<ShowPods>(
                "give the namespace and the name",
            ));
        }
        if let Some(why) = self.show_pods_blocked(&a.cluster, cx) {
            return Err(ActionError::rejected::<ShowPods>(why));
        }
        Ok(kind)
    }

    /// Why the pods of a workload on `cluster` cannot be shown as a list now.
    pub(in crate::ui) fn show_pods_blocked(&self, cluster: &str, cx: &App) -> Option<String> {
        if let Some(why) = self.sessions_blocked(cluster, cx) {
            return Some(why);
        }
        if self.sets.is_open() || self.cluster.as_deref() != Some(cluster) {
            return Some(format!(
                "its pods are listed with {cluster}'s own views: open {cluster} to see them"
            ));
        }
        None
    }

    pub(super) fn show_pods(&mut self, a: &ShowPods, window: &mut Window, cx: &mut Context<Self>) {
        let kind = match self.check_show_pods(a, cx) {
            Ok(kind) => kind,
            Err(e) => {
                self.refuse(show_pods_refused(&reason(&e)), cx);
                return;
            }
        };
        let pods = PodSet::Workload {
            kind,
            name: a.name.clone(),
        };
        // A quorum read: the list shown is what the workload has now.
        let core = self.model.read(cx).core().clone();
        #[cfg(test)]
        let listed = match cx.try_global::<super::super::detail::TestPodLister>() {
            Some(lister) => (lister.0)(&a.cluster, &a.namespace, pods, Freshness::Current),
            None => {
                Box::pin(core.workload_pods(&a.cluster, &a.namespace, pods, Freshness::Current))
            }
        };
        #[cfg(not(test))]
        let listed = core.workload_pods(&a.cluster, &a.namespace, pods, Freshness::Current);
        let action = a.clone();
        self._show_pods = cx.spawn_in(window, async move |this, cx| {
            let listed = listed.await;
            let _ = this.update_in(cx, |ws, window, cx| {
                ws.pods_to_show(&action, listed, window, cx)
            });
        });
    }

    /// The pods of the workload arrived: opens the pods list narrowed to them.
    fn pods_to_show(
        &mut self,
        a: &ShowPods,
        listed: Result<Vec<WorkloadPod>, String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        // The row's cluster may have gone, or another been opened, while the list was read.
        if let Err(e) = self.check_show_pods(a, cx) {
            self.refuse(show_pods_refused(&reason(&e)), cx);
            return;
        }
        let pods = match listed {
            Ok(pods) if pods.is_empty() => {
                self.refuse(show_pods_refused(&format!("{} has no pods", a.name)), cx);
                return;
            }
            Ok(pods) => pods,
            Err(e) => {
                self.refuse(
                    show_pods_refused(&format!("they could not be listed: {e}")),
                    cx,
                );
                return;
            }
        };
        let mut objects = CountedObjects::default();
        for pod in &pods {
            objects.insert(Some(&a.namespace), &pod.name, None);
        }
        let filter = ObjectFilter {
            label: "pods".to_owned(),
            found_by: FoundBy::Workload(a.name.clone()),
            objects: Arc::new(objects),
        };
        let again = filter.clone();
        if self.asks_before_leaving(window, cx, move |ws, window, cx| {
            ws.open_narrowed_pods(again.clone(), window, cx)
        }) {
            return;
        }
        self.open_narrowed_pods(filter, window, cx);
    }

    fn open_narrowed_pods(
        &mut self,
        filter: ObjectFilter,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(entry) = self.nav_entry("pods", cx) else {
            self.refuse(show_pods_refused("this cluster does not list pods"), cx);
            return;
        };
        self.leave_home();
        self.navigated(cx);
        self.open_kind(&entry, window, cx);
        if let Some(list) = &self.list {
            list.update(cx, |list, cx| list.show_only(Some(filter), cx));
        }
    }

    /// Opens the merged logs of a Job's pods, on the cluster of the CronJob row it was chosen on.
    pub(super) fn open_job_logs(
        &mut self,
        a: &OpenJobLogs,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Err(e) = check_job_logs(a) {
            self.refuse(refused(Opening::Logs, &reason(&e)), cx);
            return;
        }
        // The Job controller labels the pods of a Job with its name.
        let request = LogRequest {
            cluster: a.cluster.clone(),
            subject: LogSubject::Workload(WorkloadTarget {
                namespace: a.namespace.clone(),
                pods: PodSet::Selector(format!("job-name={}", a.job)),
                container: None,
            }),
            previous: false,
        };
        self.open_logs(request, true, window, cx);
    }
}

/// [`OpenJobLogs`] takes a namespace and a Job name, as Kubernetes names them: the name goes
/// into a label selector, so nothing else may reach it.
fn check_job_logs(a: &OpenJobLogs) -> Result<(), ActionError> {
    let name = |s: &str| {
        !s.is_empty()
            && s.len() <= 253
            && s.bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-' || b == b'.')
    };
    if !name(&a.namespace) || !name(&a.job) || a.cluster.is_empty() {
        return Err(ActionError::rejected::<OpenJobLogs>(
            "give the cluster, the namespace and the Job's name",
        ));
    }
    Ok(())
}
