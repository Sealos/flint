//! What a row's menu does beyond Logs and Shell (#251): Copy Name, Show Pods of a workload, and
//! the logs of a CronJob's latest Job. Each action names the row it was chosen on, so it stays on
//! that row whatever gets selected while the menu is open; the reads also name the connection
//! the row was read on ([`ReadPin`]), and are refused once its context is no longer on it.

// module-tests: row_actions_tests.rs

use std::sync::Arc;

use flint_core::handle::ReadPin;
use flint_core::{
    Freshness, JOB_UID_LABELS, KindId, LogSubject, PodSet, WorkloadKind, WorkloadPod,
    WorkloadTarget,
};
use gpui_kit::*;

use super::super::detail::{ObjectRef, Opening, reason, refused};
use super::super::list::{CountedObjects, FoundBy, ObjectFilter};
use super::super::log_view::LogRequest;
use super::super::registry::{ActionError, Bind, CopyRowName, Guards, OpenJobLogs, ShowPods};
use super::super::row_menu::show_pods_refused;
use super::Workspace;

/// How long "Copied" stays shown.
pub(in crate::ui) const COPIED_NAME_SHOWN: std::time::Duration = std::time::Duration::from_secs(2);

/// The workload kind named as `plural` or `plural.group`.
fn workload_kind(kind: &str) -> Option<WorkloadKind> {
    let (plural, group) = kind.split_once('.').unwrap_or((kind, ""));
    WorkloadKind::from_kind(&KindId::new(group, plural))
}

/// Where the person was when Show Pods asked for the pods: an answer that arrives after they
/// went elsewhere is dropped.
#[derive(PartialEq)]
struct ShownAt {
    navigation: u64,
    list: Option<EntityId>,
    set_kind: Option<KindId>,
    row: Option<ObjectRef>,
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

    /// The connection a row of `cluster` was read on, as it stands now: the open cluster on the
    /// slot its views are of, or a set's member still at the server it was admitted on. `None`
    /// when neither holds. A row menu binds its reads to this when it opens.
    pub(in crate::ui) fn row_pin(&self, cluster: &str, cx: &App) -> Option<ReadPin> {
        let summary = self.cluster_summary(cluster, cx)?;
        match self.sets.member(cluster) {
            Some(member) => {
                let on_admitted = summary.info.server.as_deref() == Some(member.server())
                    && member.same_endpoint(summary)
                    && self.set_row_refusal(cluster, cx).is_none();
                on_admitted.then(|| summary.read_pin())
            }
            None => (self.cluster.as_deref() == Some(cluster)
                && self.generation == Some(summary.generation))
            .then(|| summary.read_pin()),
        }
    }

    /// Why a read bound to `pin` on `cluster` cannot run now: the context is no longer on it.
    pub(in crate::ui) fn row_pin_changed(
        &self,
        cluster: &str,
        pin: &ReadPin,
        cx: &App,
    ) -> Option<String> {
        (self.row_pin(cluster, cx).as_ref() != Some(pin)).then(|| {
            let shown = self.cluster_names(cx).exact(cluster);
            format!("{shown} has changed since this row was read")
        })
    }

    /// Why something read on `cluster` with `pin` and the whole definition `fingerprint` is no
    /// longer on the connection it was read on: the context moved (`pin`), or was given another
    /// user, token, exec plugin or TLS setting on the same server (`fingerprint`). `None` while
    /// it still is. Unknown is changed.
    pub(in crate::ui) fn read_changed(
        &self,
        cluster: &str,
        pin: Option<&ReadPin>,
        fingerprint: Option<u64>,
        cx: &App,
    ) -> Option<String> {
        let shown = || self.cluster_names(cx).exact(cluster);
        let Some(pin) = pin else {
            return Some(format!(
                "{} is not on the connection this row was read on",
                shown()
            ));
        };
        if let Some(why) = self.row_pin_changed(cluster, pin, cx) {
            return Some(why);
        }
        let now = self
            .cluster_summary(cluster, cx)
            .and_then(|summary| summary.fingerprint);
        (fingerprint.is_none() || now != fingerprint)
            .then(|| format!("{} has changed since this row was read", shown()))
    }

    pub(super) fn copy_row_name(
        &mut self,
        a: &CopyRowName,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        cx.write_to_clipboard(ClipboardItem::new_string(a.name.clone()));
        self.copied_name = Some(a.name.clone());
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
    /// open or an admitted member of the open set, connected, and
    /// still on the connection the row was read on.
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
        if let Some(why) = self
            .show_pods_blocked(&a.cluster, cx)
            .or_else(|| self.row_pin_changed(&a.cluster, &a.pin(), cx))
        {
            return Err(ActionError::rejected::<ShowPods>(why));
        }
        Ok(kind)
    }

    /// Why the pods of a workload on `cluster` cannot be shown as a list now.
    pub(in crate::ui) fn show_pods_blocked(&self, cluster: &str, cx: &App) -> Option<String> {
        if let Some(why) = self.sessions_blocked(cluster, cx) {
            return Some(why);
        }
        if self.sets.is_open() {
            return self.set_row_refusal(cluster, cx).or_else(|| {
                self.member_pods_entry(cluster, cx).is_none().then(|| {
                    let shown = self.cluster_names(cx).exact(cluster);
                    format!("{shown} does not list pods")
                })
            });
        }
        if self.cluster.as_deref() != Some(cluster) {
            return Some(format!(
                "its pods are listed with {cluster}'s own views: open {cluster} to see them"
            ));
        }
        None
    }

    fn shown_at(&self, cx: &App) -> ShownAt {
        let run = self.set_list_shown(cx);
        ShownAt {
            navigation: self.model.read(cx).navigation_epoch,
            list: run
                .map(|r| r.list.entity_id())
                .or_else(|| self.list.as_ref().map(|l| l.entity_id())),
            set_kind: self.sets.running_kind().cloned(),
            row: self.detail.as_ref().map(|d| d.read(cx).object().clone()),
        }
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
        // A quorum read, on the connection the row was read on: the list shown is what the
        // workload has now.
        let core = self.session_core(self.sets.member(&a.cluster), cx);
        let pin = a.pin();
        #[cfg(test)]
        let listed = match cx.try_global::<super::super::detail::TestPodLister>() {
            Some(lister) => (lister.0)(&a.cluster, &a.namespace, pods, Freshness::Current),
            None => Box::pin(core.workload_pods_at(
                &a.cluster,
                &pin,
                &a.namespace,
                pods,
                Freshness::Current,
            )),
        };
        #[cfg(not(test))]
        let listed =
            core.workload_pods_at(&a.cluster, &pin, &a.namespace, pods, Freshness::Current);
        let action = a.clone();
        let asked_at = self.shown_at(cx);
        self._show_pods = cx.spawn_in(window, async move |this, cx| {
            let listed = listed.await;
            let _ = this.update_in(cx, |ws, window, cx| {
                // The person went elsewhere meanwhile: the answer is no longer wanted.
                if ws.shown_at(cx) == asked_at {
                    ws.pods_to_show(&action, listed, window, cx)
                }
            });
        });
    }

    /// The pods of the workload arrived: opens the pods list narrowed to them, by UID, so a
    /// pod replaced under the same name since is not one of them.
    fn pods_to_show(
        &mut self,
        a: &ShowPods,
        listed: Result<Vec<WorkloadPod>, String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        // The row's cluster may have gone, moved, or another been opened, while the list was
        // read.
        if let Err(e) = self.check_show_pods(a, cx) {
            self.refuse(show_pods_refused(&reason(&e)), cx);
            return;
        }
        let pods = match listed {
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
            if let Some(uid) = pod.uid.as_deref().filter(|uid| !uid.is_empty()) {
                objects.insert(Some(&a.namespace), &pod.name, Some(uid));
            }
        }
        if objects.len() == 0 {
            self.refuse(show_pods_refused(&format!("{} has no pods", a.name)), cx);
            return;
        }
        // An unapplied edit asks first. What Discard goes on with is the action itself, from
        // where it was asked: the pods are shown only if the person is still there, and
        // `pods_to_show` checks the row's connection again (and asks about any other edit), so
        // a context re-pointed while the question was open shows nothing.
        let action = a.clone();
        let asked_at = self.shown_at(cx);
        if self.asks_before_leaving(window, cx, move |ws, window, cx| {
            if ws.shown_at(cx) == asked_at {
                ws.pods_to_show(&action, Ok(pods.clone()), window, cx);
            }
        }) {
            return;
        }
        if self.sets.is_open() {
            // `check_show_pods` above found it.
            let Some(entry) = self.member_pods_entry(&a.cluster, cx) else {
                return;
            };
            let mut combined = flint_core::combined::CombinedObjects::default();
            objects.add_to(&a.cluster, &mut combined);
            let label = format!(
                "pods of {}/{} on {}",
                a.namespace,
                a.name,
                self.cluster_names(cx).exact(&a.cluster)
            );
            self.navigated(cx);
            self.show_kind_in_set(&entry, window, cx);
            if let Some(run) = &self.sets.running {
                run.list.update(cx, |list, cx| {
                    list.show_objects(label, Arc::new(combined), cx)
                });
            }
            return;
        }
        let filter = ObjectFilter {
            label: "pods".to_owned(),
            found_by: FoundBy::Workload(a.name.clone()),
            objects: Arc::new(objects),
        };
        self.open_narrowed_pods(filter, window, cx);
    }

    /// The native Pods list of this member, even if an extension also uses the plural 'pods'.
    fn member_pods_entry(&self, cluster: &str, cx: &App) -> Option<flint_core::NavEntry> {
        self.model
            .read(cx)
            .discovered(cluster)?
            .discovery
            .as_ref()?
            .navigation
            .entry(&KindId::pods())
            .cloned()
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

    /// Opens the merged logs of a Job's pods, selected by the Job's UID, on the connection the
    /// CronJob's row was read on: pinned to its server, and through the set's admitted member
    /// for a set's row. Refused once the context is no longer on it.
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
        if let Some(why) = self
            .sessions_blocked(&a.cluster, cx)
            .or_else(|| self.row_pin_changed(&a.cluster, &a.pin(), cx))
        {
            self.refuse(refused(Opening::Logs, &why), cx);
            return;
        }
        let member = match self.session_member(&a.cluster, cx) {
            Ok(member) => member,
            Err(why) => {
                self.refuse(refused(Opening::Logs, &why), cx);
                return;
            }
        };
        let request = LogRequest {
            cluster: a.cluster.clone(),
            subject: LogSubject::Workload(WorkloadTarget {
                namespace: a.namespace.clone(),
                pods: PodSet::Selector(format!("{}={}", a.uid_label, a.job_uid)),
                container: None,
            }),
            previous: false,
        };
        self.open_logs_bound(request, member, Some(a.server.clone()), true, window, cx);
    }
}

/// [`OpenJobLogs`] takes names and a UID as Kubernetes makes them, and one of the Job
/// controller's UID labels: they go into a label selector, so nothing else may reach it.
fn check_job_logs(a: &OpenJobLogs) -> Result<(), ActionError> {
    let name = |s: &str| {
        !s.is_empty()
            && s.len() <= 253
            && s.bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-' || b == b'.')
    };
    let uid = |s: &str| {
        !s.is_empty() && s.len() <= 64 && s.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
    };
    if !name(&a.namespace)
        || !name(&a.job)
        || !uid(&a.job_uid)
        || !JOB_UID_LABELS.contains(&a.uid_label.as_str())
        || a.cluster.is_empty()
        || a.server.is_empty()
    {
        return Err(ActionError::rejected::<OpenJobLogs>(
            "give the cluster and its server, the namespace, and the Job's name, UID and UID label",
        ));
    }
    Ok(())
}
