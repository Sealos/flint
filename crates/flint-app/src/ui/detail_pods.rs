//! A workload's pods, for Shell (UP-47): which pod a shell opens in.
//!
//! The pods are listed lazily, never on every update of the workload:
//! - once for showing, from the API server's cache ([`Freshness::Cached`]), a moment after the
//!   workload is selected (so moving through a list starts no request per row) or when its row
//!   menu opens and the list is missing, failed or older than the workload;
//! - once more when Shell is asked for, as a quorum read ([`Freshness::Current`]), and the
//!   shell opens in a pod of that list, never in one listed before.
//!
//! Automatic relists after workload changes or retries of failed lists back off from
//! [`RELIST_DELAY`] to [`RELIST_MAX_DELAY`]. A new selection, a workload quiet for [`RELIST_MAX_DELAY`], or a list from a menu or
//! Shell that ran without a workload change, starts the schedule over.
//!
//! One list runs at a time: asking while one runs joins it, and a current list asked for while
//! a cached one runs starts when that one ends. Dropping the view drops the request, which
//! aborts it in the core.

// module-tests: row_actions_tests.rs

use std::sync::Arc;
use std::time::Duration;

use flint_core::{Freshness, PodSet, WorkloadPod};
use gpui_kit::*;

use super::{DetailView, Fetch, Subject};

/// How long after a workload is selected its pods are listed for showing: moving through a
/// list with the keys selects many rows in a row, and only the one stopped on is listed.
pub(in crate::ui) const SHOW_DELAY: Duration = Duration::from_millis(300);

/// A workload's pods, as last listed.
#[derive(Debug, Clone, Default)]
pub(in crate::ui) enum Pods {
    #[default]
    NotListed,
    Listed(Arc<[WorkloadPod]>),
    /// The list failed: why.
    Failed(String),
}

/// The initial delay before an automatic pod relist.
pub(in crate::ui) const RELIST_DELAY: Duration = Duration::from_secs(2);

/// The longest delay before an automatic pod relist.
pub(super) const RELIST_MAX_DELAY: Duration = Duration::from_secs(30);

/// Tracks the delay for the next automatic pod relist.
pub(super) struct RelistBackoff {
    delay: Duration,
    /// A relist from the timer is running or just ran: a quiet list of its own does not reset
    /// the schedule, as a workload that keeps changing gives a quiet list between changes.
    from_timer: bool,
}

impl Default for RelistBackoff {
    fn default() -> Self {
        Self {
            delay: RELIST_DELAY,
            from_timer: false,
        }
    }
}

impl RelistBackoff {
    /// Returns the delay for a relist and doubles the delay for the one after it, up to the cap.
    fn next_delay(&mut self) -> Duration {
        let delay = self.delay;
        self.delay = (delay * 2).min(RELIST_MAX_DELAY);
        delay
    }

    fn reset(&mut self) {
        *self = Self::default();
    }
}

/// The pod list running.
pub(super) struct Listing {
    pub freshness: Freshness,
    /// [`DetailView::pods_generation`] when it started.
    pub generation: u64,
    pub _task: Task<()>,
}

/// Lists pods in place of the core, in tests: `(cluster, namespace, pods, freshness)`.
#[cfg(test)]
pub(in crate::ui) type PodLister = std::rc::Rc<
    dyn Fn(
        &str,
        &str,
        PodSet,
        Freshness,
    ) -> std::pin::Pin<
        Box<dyn std::future::Future<Output = Result<Vec<WorkloadPod>, String>>>,
    >,
>;

/// Set in tests to answer pod lists without a cluster.
#[cfg(test)]
pub(in crate::ui) struct TestPodLister(pub PodLister);

#[cfg(test)]
impl Global for TestPodLister {}

impl DetailView {
    /// Lists the workload's pods for showing, once a moment has passed (see [`SHOW_DELAY`]).
    pub(super) fn list_pods_soon(&mut self, cx: &mut Context<Self>) {
        if !matches!(self.subject, Subject::Workload(_)) {
            return;
        }
        let timer = cx.background_executor().timer(SHOW_DELAY);
        self._show_pods = cx.spawn(async move |this, cx| {
            timer.await;
            let _ = this.update(cx, |view, cx| view.ensure_pods_listed(cx));
        });
    }

    /// Records a workload change and schedules a relist if a list is already shown.
    pub(super) fn pods_changed(&mut self, cx: &mut Context<Self>) {
        self.pods_generation += 1;
        // Each change restarts the quiet period; a workload quiet for the cap starts over at
        // the initial delay, while a flapping one keeps backing off.
        let quiet = cx.background_executor().timer(RELIST_MAX_DELAY);
        self._quiet = Some(cx.spawn(async move |this, cx| {
            quiet.await;
            let _ = this.update(cx, |view, _| {
                view._quiet = None;
                view.relist_backoff.reset();
            });
        }));
        if !matches!(self.pods, Pods::NotListed) {
            self.pods_stale = true;
            self.relist_soon(cx);
        }
    }

    /// Lists a failed list again soon. Only for a republish of the kind's rows, which is rare, so
    /// a lasting error (RBAC) does not turn into polling.
    pub(super) fn retry_failed_pods(&mut self, cx: &mut Context<Self>) {
        if matches!(self.pods, Pods::Failed(_)) {
            self.relist_soon(cx);
        }
    }

    /// Schedules a relist after the next backoff delay. Changes share any pending relist.
    fn relist_soon(&mut self, cx: &mut Context<Self>) {
        if self._relist.is_some() {
            return;
        }
        let timer = cx
            .background_executor()
            .timer(self.relist_backoff.next_delay());
        self._relist = Some(cx.spawn(async move |this, cx| {
            timer.await;
            let _ = this.update(cx, |view, cx| {
                view._relist = None;
                view.relist_backoff.from_timer = true;
                view.ensure_pods_listed(cx);
            });
        }));
    }

    /// Lists the workload's pods for showing if they are not at hand, failed, or were listed
    /// before the workload last changed (the row menu calls this when it opens).
    pub(in crate::ui) fn ensure_pods_listed(&mut self, cx: &mut Context<Self>) {
        let listed = matches!(self.pods, Pods::Listed(_)) && !self.pods_stale;
        if !listed {
            self.list_pods(Freshness::Cached, cx);
        }
    }

    /// Whether the object is a workload, whose row menu has Show Pods. Show Pods reads the pods
    /// when it runs, so what was last listed here neither enables nor disables it.
    pub(in crate::ui) fn is_workload(&self) -> bool {
        matches!(self.subject, Subject::Workload(_))
    }

    /// Lists the workload's pods, unless a list that will do runs already.
    pub(super) fn list_pods(&mut self, freshness: Freshness, cx: &mut Context<Self>) {
        let Subject::Workload(kind) = self.subject else {
            return;
        };
        if let Some(running) = &self.listing {
            if running.freshness == Freshness::Cached && freshness == Freshness::Current {
                self.current_wanted = true;
            }
            return;
        }
        let o = &self.object;
        let pods = match &self.fetch {
            Fetch::Loaded { detail, .. } => PodSet::of_workload(kind, &o.name, &detail.object),
            _ => PodSet::Workload {
                kind,
                name: o.name.clone(),
            },
        };
        let namespace = o.namespace.clone().unwrap_or_default();
        #[cfg(test)]
        let listed = match cx.try_global::<TestPodLister>() {
            Some(lister) => (lister.0)(&o.cluster, &namespace, pods, freshness),
            None => Box::pin(
                self.core
                    .workload_pods(&o.cluster, &namespace, pods, freshness),
            ),
        };
        #[cfg(not(test))]
        let listed = self
            .core
            .workload_pods(&o.cluster, &namespace, pods, freshness);
        let task = cx.spawn(async move |this, cx| {
            let listed = listed.await;
            let _ = this.update(cx, |view, cx| view.pods_listed(freshness, listed, cx));
        });
        self.listing = Some(Listing {
            freshness,
            generation: self.pods_generation,
            _task: task,
        });
        cx.notify();
    }

    /// Takes a pod list in. A current one settles a Shell waiting for it: it opens in a pod of
    /// this list, or is refused with the list's error.
    fn pods_listed(
        &mut self,
        freshness: Freshness,
        listed: Result<Vec<WorkloadPod>, String>,
        cx: &mut Context<Self>,
    ) {
        let started = self.listing.take().map(|l| l.generation);
        self.pods = match listed {
            Ok(pods) => Pods::Listed(pods.into()),
            Err(error) => Pods::Failed(error),
        };
        // A list that ran across a workload change needs another relist. On failure alone,
        // wait for a change, republish, menu or Shell to retry, so lasting errors do not poll.
        // Shell can still run when the list is stale, since it fetches its own list.
        let changed = started != Some(self.pods_generation);
        self.pods_stale = changed || matches!(self.pods, Pods::Failed(_));
        if changed {
            self.relist_soon(cx);
        } else if !self.pods_stale && !self.relist_backoff.from_timer {
            // A menu or Shell refreshed the list, with no change since: nothing is waiting.
            self.relist_backoff.reset();
            self._relist = None;
        }
        if started.is_some() {
            self.relist_backoff.from_timer = false;
        }
        if freshness == Freshness::Current {
            self.run_pending_listed(cx);
        }
        if std::mem::take(&mut self.current_wanted) {
            self.list_pods(Freshness::Current, cx);
        }
        cx.notify();
    }
}

#[cfg(test)]
mod tests {
    use super::{RELIST_DELAY, RELIST_MAX_DELAY, RelistBackoff};

    #[test]
    fn relist_delay_doubles_up_to_the_cap() {
        let mut backoff = RelistBackoff::default();
        for delay in [
            RELIST_DELAY,
            RELIST_DELAY * 2,
            RELIST_DELAY * 4,
            RELIST_DELAY * 8,
            RELIST_MAX_DELAY,
            RELIST_MAX_DELAY,
        ] {
            assert_eq!(backoff.next_delay(), delay);
        }
    }

    #[test]
    fn reset_restarts_the_relist_schedule() {
        let mut backoff = RelistBackoff::default();
        assert_eq!(backoff.next_delay(), RELIST_DELAY);
        assert_eq!(backoff.next_delay(), RELIST_DELAY * 2);

        backoff.reset();

        assert_eq!(backoff.next_delay(), RELIST_DELAY);
        assert_eq!(backoff.next_delay(), RELIST_DELAY * 2);
    }
}
