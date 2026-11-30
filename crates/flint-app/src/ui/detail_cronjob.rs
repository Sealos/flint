//! A CronJob's latest Job, for the Logs entry of its row menu (#251): the logs of that Job's pods.
//!
//! The Job is looked up when the row menu opens, one lookup at a time, from the API server's cache
//! ([`Freshness::Cached`]). The answer before it stays shown while a new lookup runs, so the entry
//! does not flicker; the entry follows the Job it was drawn with, which the action names.

// module-tests: row_actions_tests.rs

use flint_core::{Freshness, KindId};
use gpui_kit::*;

use super::{DetailView, Fetch};

/// What the lookup has found.
#[derive(Default)]
pub(super) struct LatestJob {
    /// The last answer: the Job's name, `None` when the CronJob has created none, or why the
    /// lookup failed.
    found: Option<Result<Option<String>, String>>,
    _task: Option<Task<()>>,
}

/// Looks up Jobs in place of the core, in tests: `(cluster, namespace, cronjob)`.
#[cfg(test)]
pub(in crate::ui) type JobLister = std::rc::Rc<
    dyn Fn(
        &str,
        &str,
        &str,
    )
        -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<Option<String>, String>>>>,
>;

/// Set in tests to answer the lookup without a cluster.
#[cfg(test)]
pub(in crate::ui) struct TestJobLister(pub JobLister);

#[cfg(test)]
impl Global for TestJobLister {}

impl DetailView {
    /// Whether the object is a CronJob.
    fn is_cronjob(&self) -> bool {
        self.object.kind == KindId::new("batch", "cronjobs")
    }

    /// Looks up the CronJob's latest Job, unless a lookup runs already (the row menu calls this
    /// when it opens).
    pub(in crate::ui) fn ensure_latest_job(&mut self, cx: &mut Context<Self>) {
        if !self.is_cronjob() || self.latest_job._task.is_some() {
            return;
        }
        let o = &self.object;
        let namespace = o.namespace.clone().unwrap_or_default();
        let uid = match &self.fetch {
            Fetch::Loaded { detail, .. } => detail
                .object
                .pointer("/metadata/uid")
                .and_then(|uid| uid.as_str())
                .map(str::to_owned),
            _ => None,
        };
        #[cfg(test)]
        let found = match cx.try_global::<TestJobLister>() {
            Some(lister) => (lister.0)(&o.cluster, &namespace, &o.name),
            None => Box::pin(self.core.latest_cronjob_job(
                &o.cluster,
                &namespace,
                &o.name,
                uid.as_deref(),
                Freshness::Cached,
            )),
        };
        #[cfg(not(test))]
        let found = self.core.latest_cronjob_job(
            &o.cluster,
            &namespace,
            &o.name,
            uid.as_deref(),
            Freshness::Cached,
        );
        self.latest_job._task = Some(cx.spawn(async move |this, cx| {
            let found = found.await;
            let _ = this.update(cx, |view, cx| {
                view.latest_job.found = Some(found);
                view.latest_job._task = None;
                cx.notify();
            });
        }));
    }

    /// Where a CronJob's Logs opens: its latest Job's name, or why it cannot. `None` for any
    /// other kind.
    pub(in crate::ui) fn cron_logs(&self) -> Option<Result<String, String>> {
        if !self.is_cronjob() {
            return None;
        }
        Some(match &self.latest_job.found {
            Some(Ok(Some(job))) => Ok(job.clone()),
            Some(Ok(None)) => Err("it has created no job yet".to_owned()),
            Some(Err(why)) => Err(format!("its jobs could not be listed: {why}")),
            None => Err("looking for its latest job".to_owned()),
        })
    }
}
