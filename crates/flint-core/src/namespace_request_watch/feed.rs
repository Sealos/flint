//! Lists pod requests, then keeps the totals current from an Object Table watch.

// module-tests: pods_tests.rs (the tally it feeds) and ../namespace_request_watch_tests.rs

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use futures::{AsyncBufReadExt as _, StreamExt as _};
use kube::api::{ListParams, Request, WatchParams};
use tokio::sync::{Notify, Semaphore, watch};
use tokio::task::{AbortHandle, JoinSet};
use tokio::time::{Instant, sleep, timeout};

use super::Reports;
use super::pods::{Event, Tally, Wire, invalid};
use crate::cluster::Target;
use crate::metrics::Usage;
use crate::namespace_summary::{NamespaceRequests, RunningNames};
use crate::table::{EventType, FetchError, Include, as_table_request};
use crate::telemetry::RequestGate;

/// One namespace lane's requested total and running pods.
type LaneRead = (Usage, Arc<RunningNames>);

const TIMEOUT: Duration = Duration::from_secs(30);
const WATCH_TIMEOUT: u32 = 290;
const PAGE_SIZE: u32 = 250;

#[derive(Clone)]
pub(super) struct Source {
    pub(super) client: kube::Client,
    pub(super) target: Target,
    pub(super) requests: RequestGate,
    pub(super) lists: Arc<Semaphore>,
}

impl Source {
    pub(super) async fn run(&self, mut scope: watch::Receiver<Arc<[String]>>, totals: &Reports) {
        loop {
            // A denied all-namespaces list sends us to the same scope as the list watches.
            self.lane(None, |tally| {
                totals.send(tally.map_or_else(NamespaceRequests::default, |tally| {
                    NamespaceRequests {
                        all: true,
                        totals: tally.totals(),
                        running: tally.running(),
                    }
                }));
            })
            .await;
            tokio::select! {
                () = self.limited(&mut scope, totals) => return,
                () = self.wait_for_cluster_access() => {}
            }
        }
    }

    async fn limited(&self, scope: &mut watch::Receiver<Arc<[String]>>, totals: &Reports) {
        let mut tasks = JoinSet::new();
        let changed = Arc::new(Notify::new());
        let mut lanes = HashMap::<String, (AbortHandle, watch::Receiver<Option<LaneRead>>)>::new();
        loop {
            let wanted = crate::watch::lane_scope(&scope.borrow_and_update()).0;
            lanes.retain(|namespace, (task, _)| {
                let keep = wanted.contains(namespace);
                if !keep {
                    task.abort();
                }
                keep
            });
            for namespace in wanted {
                lanes.entry(namespace.clone()).or_insert_with(|| {
                    let source = self.clone();
                    let changed = changed.clone();
                    let (tx, rx) = watch::channel(None);
                    let task = tasks.spawn(async move {
                        source
                            .lane(Some(&namespace), |tally| {
                                let next = tally.map(|tally| {
                                    (tally.total(&namespace), tally.running_in(&namespace))
                                });
                                if tx.send_if_modified(|current| {
                                    let changed = *current != next;
                                    *current = next;
                                    changed
                                }) {
                                    changed.notify_one();
                                }
                            })
                            .await;
                    });
                    (task, rx)
                });
            }
            let mut next = NamespaceRequests::default();
            for (namespace, (_, rx)) in &lanes {
                if let Some((total, running)) = rx.borrow().clone() {
                    let namespace: Arc<str> = Arc::from(namespace.as_str());
                    next.totals.insert(namespace.clone(), total);
                    next.running.insert(namespace, running);
                }
            }
            totals.send(next);
            tokio::select! {
                () = changed.notified() => {}
                result = scope.changed() => if result.is_err() { return },
                _ = tasks.join_next(), if !tasks.is_empty() => {}
            }
        }
    }

    async fn wait_for_cluster_access(&self) {
        loop {
            sleep(Duration::from_secs(60)).await;
            if self
                .page("/api/v1/pods", &ListParams::default().limit(1))
                .await
                .is_ok()
            {
                return;
            }
        }
    }

    /// Lists atomically and resumes the watch from the last seen resource version. A lost
    /// history forces a relist. Only an all-namespaces list refusal leaves the lane.
    async fn lane(&self, namespace: Option<&str>, report: impl Fn(Option<&Tally>)) {
        if crate::api_path::validate_names(namespace, None).is_err() {
            return;
        }
        let path = namespace.map_or_else(
            || "/api/v1/pods".to_owned(),
            |ns| format!("/api/v1/namespaces/{ns}/pods"),
        );
        let mut retry = Duration::from_secs(1);
        loop {
            let (mut tally, mut version) = match self.list(&path).await {
                Ok(list) => list,
                Err(FetchError::Denied(_)) if namespace.is_none() => {
                    report(None);
                    return;
                }
                Err(_) => {
                    report(None);
                    backoff(&mut retry).await;
                    continue;
                }
            };
            report(Some(&tally));
            loop {
                let started = Instant::now();
                match self.events(&path, &mut version, &mut tally, &report).await {
                    Ok(()) if started.elapsed() < Duration::from_secs(5) => {
                        // A proxy can close every response immediately, even after a
                        // bookmark. Back off and re-list instead of trusting the old tally.
                        report(None);
                        backoff(&mut retry).await;
                        break;
                    }
                    Ok(()) => retry = Duration::from_secs(1),
                    Err(
                        FetchError::Denied(_)
                        | FetchError::NotFound(_)
                        | FetchError::MethodNotAllowed(_),
                    ) => {
                        // This identity can list but cannot watch. Refresh the list periodically.
                        sleep(Duration::from_secs(15)).await;
                        break;
                    }
                    Err(_) => {
                        report(None);
                        if started.elapsed() >= Duration::from_secs(30) {
                            retry = Duration::from_secs(1);
                        }
                        backoff(&mut retry).await;
                        // Once unavailable, only a fresh list restores the totals.
                        break;
                    }
                }
            }
        }
    }

    async fn page(&self, path: &str, params: &ListParams) -> Result<Wire, FetchError> {
        let request = Request::new(path.to_owned())
            .list(params)
            .map_err(|error| FetchError::Other(error.to_string()))?;
        self.request(request).await
    }

    async fn request(&self, request: http::Request<Vec<u8>>) -> Result<Wire, FetchError> {
        let request = as_table_request(request, Include::Object)?;
        let result = timeout(TIMEOUT, self.requests.run(self.client.request(request)))
            .await
            .map_err(|_| FetchError::Other("pod requests list timed out".into()))?;
        let wire: Wire = result.map_err(|error| FetchError::from_kube(error, &self.target))?;
        wire.check()?;
        Ok(wire)
    }

    async fn list(&self, path: &str) -> Result<(Tally, String), FetchError> {
        let _permit = self
            .lists
            .acquire()
            .await
            .expect("requests limiter stays open");
        let mut params = ListParams::default().limit(PAGE_SIZE);
        let mut tally = Tally::default();
        loop {
            let mut page = self.page(path, &params).await?;
            let next = page.continue_token();
            let version = page.version().map(str::to_owned);
            for pod in page.pods()? {
                tally.apply(pod, false)?;
            }
            match next {
                Some(token) => params = params.continue_token(&token),
                None => return Ok((tally, version.ok_or_else(invalid)?)),
            }
        }
    }

    async fn events(
        &self,
        path: &str,
        version: &mut String,
        tally: &mut Tally,
        report: &impl Fn(Option<&Tally>),
    ) -> Result<(), FetchError> {
        let params = WatchParams::default().timeout(WATCH_TIMEOUT);
        let request = Request::new(path.to_owned())
            .watch(&params, version)
            .map_err(|error| FetchError::Other(error.to_string()))?;
        let mut request = as_table_request(request, Include::Object)?;
        request.headers_mut().insert(
            "accept-encoding",
            http::HeaderValue::from_static("identity"),
        );
        let stream = timeout(
            TIMEOUT,
            self.requests.run(self.client.request_stream(request)),
        )
        .await
        .map_err(|_| FetchError::Other("pod requests watch timed out".into()))?
        .map_err(|error| FetchError::from_kube(error, &self.target))?;
        let mut lines = Box::pin(stream).lines();
        let mut dirty = false;
        let mut flush = tokio::time::interval(Duration::from_millis(100));
        flush.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        // The server closes normal streams at its watch timeout. Bound a stuck stream as well.
        let end = sleep(Duration::from_secs(u64::from(WATCH_TIMEOUT) + 30));
        tokio::pin!(end);
        loop {
            let line = tokio::select! {
                _ = &mut end => return Err(FetchError::Other("pod requests stream timed out".into())),
                _ = flush.tick(), if dirty => {
                    report(Some(tally));
                    dirty = false;
                    continue;
                }
                line = lines.next() => line,
            };
            let Some(line) = line else {
                if dirty {
                    report(Some(tally));
                }
                return Ok(());
            };
            let line = line.map_err(|error| FetchError::Other(error.to_string()))?;
            if line.trim().is_empty() {
                continue;
            }
            let event: Event = serde_json::from_str(&line).or_else(|error| {
                let status = serde_json::from_str::<Wire>(&line).map_err(|_| invalid())?;
                status.check()?;
                if status.has_error_code() {
                    return Err(status.status_error());
                }
                Err(FetchError::Invalid(error.to_string()))
            })?;
            let wire = event.object;
            wire.check()?;
            match event.kind {
                EventType::Added | EventType::Modified | EventType::Deleted => {
                    *version = wire.version().ok_or_else(invalid)?.to_owned();
                    for pod in wire.pods()? {
                        dirty |= tally.apply(pod, event.kind == EventType::Deleted)?;
                    }
                }
                EventType::Bookmark => {
                    if let Some(rv) = wire.version() {
                        *version = rv.to_owned();
                    }
                }
                EventType::Unknown => {}
                EventType::Error => return Err(wire.status_error()),
            }
        }
    }
}

async fn backoff(delay: &mut Duration) {
    sleep(*delay).await;
    *delay = (*delay * 2).min(Duration::from_secs(60));
}
