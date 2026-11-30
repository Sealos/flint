//! A CronJob's latest Job, for the Logs entry of its row menu (#251): the logs of that Job's pods.
//!
//! The Job is looked up each time the row menu opens, from the API server's cache
//! ([`Freshness::Cached`]), by the CronJob's UID and on the connection the menu was opened on
//! ([`ReadPin`]): an answer is kept only for that connection, so one read before the context was
//! re-pointed is never offered after. The answer before stays shown while a new lookup for the
//! same connection runs, so the entry does not flicker. A lookup that does not answer within
//! [`JOB_LOOKUP_DEADLINE`] fails, and the next menu asks again.

// module-tests: row_actions_tests.rs

use std::time::Duration;

use flint_core::handle::ReadPin;
use flint_core::{Freshness, KindId, LatestJob};
use gpui_kit::*;

use super::{DetailView, Fetch};

/// How long a lookup may take before it counts as failed.
pub(in crate::ui) const JOB_LOOKUP_DEADLINE: Duration = Duration::from_secs(15);

/// What the lookup has found.
#[derive(Default)]
pub(super) struct LatestJobLookup {
    /// The last answer and the connection it was read on: the Job, `None` when the CronJob has
    /// created none, or why the lookup failed.
    found: Option<(ReadPin, Result<Option<LatestJob>, String>)>,
    /// The running lookup.
    running: Option<Running>,
    /// Numbers the lookups, so a deadline ends only its own.
    started: u64,
}

struct Running {
    /// The connection it reads.
    pin: ReadPin,
    number: u64,
    _lookup: Task<()>,
    _deadline: Task<()>,
}

/// Looks up Jobs in place of the core, in tests: `(cluster, namespace, cronjob, uid)`.
#[cfg(test)]
pub(in crate::ui) type JobLister = std::rc::Rc<
    dyn Fn(
        &str,
        &str,
        &str,
        &str,
    ) -> std::pin::Pin<
        Box<dyn std::future::Future<Output = Result<Option<LatestJob>, String>>>,
    >,
>;

/// Set in tests to answer the lookup without a cluster.
#[cfg(test)]
pub(in crate::ui) struct TestJobLister(pub JobLister);

#[cfg(test)]
impl Global for TestJobLister {}

impl DetailView {
    /// Whether the object is a CronJob.
    pub(in crate::ui) fn is_cronjob(&self) -> bool {
        self.object.kind == KindId::new("batch", "cronjobs")
    }

    /// The CronJob's UID: the row's, else the loaded object's.
    fn cronjob_uid(&self) -> Option<String> {
        if !self.object.uid.is_empty() {
            return Some(self.object.uid.to_string());
        }
        match &self.fetch {
            Fetch::Loaded { detail, .. } => detail
                .object
                .pointer("/metadata/uid")
                .and_then(|uid| uid.as_str())
                .filter(|uid| !uid.is_empty())
                .map(str::to_owned),
            _ => None,
        }
    }

    /// Looks up the CronJob's latest Job on the connection `pin`, unless a lookup on it runs
    /// already (the row menu calls this when it opens).
    pub(in crate::ui) fn ensure_latest_job(&mut self, pin: &ReadPin, cx: &mut Context<Self>) {
        if !self.is_cronjob()
            || self
                .latest_job
                .running
                .as_ref()
                .is_some_and(|running| running.pin == *pin)
        {
            return;
        }
        let o = &self.object;
        let namespace = o.namespace.clone().unwrap_or_default();
        let Some(uid) = self.cronjob_uid() else {
            self.latest_job.found = Some((pin.clone(), Err("its UID is not known".to_owned())));
            return;
        };
        #[cfg(test)]
        let found = match cx.try_global::<TestJobLister>() {
            Some(lister) => (lister.0)(&o.cluster, &namespace, &o.name, &uid),
            None => Box::pin(self.core.latest_cronjob_job(
                &o.cluster,
                pin,
                &namespace,
                &o.name,
                &uid,
                Freshness::Cached,
            )),
        };
        #[cfg(not(test))]
        let found = self.core.latest_cronjob_job(
            &o.cluster,
            pin,
            &namespace,
            &o.name,
            &uid,
            Freshness::Cached,
        );
        self.latest_job.started += 1;
        let number = self.latest_job.started;
        let read_on = pin.clone();
        let lookup = cx.spawn(async move |this, cx| {
            let found = found.await;
            let _ = this.update(cx, |view, cx| view.job_found(number, read_on, found, cx));
        });
        let timer = cx.background_executor().timer(JOB_LOOKUP_DEADLINE);
        let read_on = pin.clone();
        let deadline = cx.spawn(async move |this, cx| {
            timer.await;
            let late = Err("the lookup took too long".to_owned());
            let _ = this.update(cx, |view, cx| view.job_found(number, read_on, late, cx));
        });
        self.latest_job.running = Some(Running {
            pin: pin.clone(),
            number,
            _lookup: lookup,
            _deadline: deadline,
        });
    }

    /// Lookup `number` answered, or ran out of time: the first of the two ends it.
    fn job_found(
        &mut self,
        number: u64,
        pin: ReadPin,
        found: Result<Option<LatestJob>, String>,
        cx: &mut Context<Self>,
    ) {
        if self.latest_job.running.as_ref().map(|r| r.number) != Some(number) {
            return;
        }
        self.latest_job.found = Some((pin, found));
        self.latest_job.running = None;
        cx.notify();
    }

    /// The latest Job a CronJob's Logs opens on the connection `pin`, or why it cannot. `None`
    /// for any other kind.
    pub(in crate::ui) fn cron_logs(&self, pin: &ReadPin) -> Option<Result<LatestJob, String>> {
        if !self.is_cronjob() {
            return None;
        }
        let found = self
            .latest_job
            .found
            .as_ref()
            .filter(|(read_on, _)| read_on == pin);
        Some(match found.map(|(_, found)| found) {
            Some(Ok(Some(job))) if job.pods == 0 => {
                Err(format!("its latest job, {}, has no pods left", job.name))
            }
            Some(Ok(Some(job))) => Ok(job.clone()),
            Some(Ok(None)) => Err("it has created no job yet".to_owned()),
            Some(Err(why)) => Err(format!("its jobs could not be listed: {why}")),
            None => Err("looking for its latest job".to_owned()),
        })
    }
}
