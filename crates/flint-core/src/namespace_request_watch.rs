//! A second Pods watch that requests Pod specs and publishes only namespace request totals.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use tokio::sync::{Notify, Semaphore, watch};
use tokio::task::JoinHandle;
use tokio::time::Instant;

use crate::cluster::Target;
use crate::namespace_summary::NamespaceRequests;
use crate::telemetry::RequestGate;

mod feed;
mod pods;

use feed::Source;

pub(crate) const IDLE: Duration = Duration::from_secs(120);

/// The viewers and task of one cluster slot. The task can sleep with no viewers or data.
pub(crate) struct RequestWatch {
    totals: watch::Sender<Arc<NamespaceRequests>>,
    opened: Arc<Notify>,
    running: Option<(JoinHandle<()>, Arc<AtomicBool>)>,
}

impl Default for RequestWatch {
    fn default() -> Self {
        Self {
            totals: watch::Sender::new(Arc::default()),
            opened: Arc::default(),
            running: None,
        }
    }
}

impl RequestWatch {
    pub(crate) fn subscribe(&self) -> watch::Receiver<Arc<NamespaceRequests>> {
        let rx = self.totals.subscribe();
        self.opened.notify_one();
        rx
    }

    pub(crate) fn needs_task(&self) -> bool {
        self.running.is_none() && self.totals.receiver_count() > 0
    }

    pub(crate) fn start(
        &mut self,
        client: kube::Client,
        target: Target,
        requests: RequestGate,
        scope: watch::Receiver<Arc<[String]>>,
    ) {
        if !self.needs_task() {
            return;
        }
        let source = Source {
            client,
            target,
            requests,
            lists: Arc::new(Semaphore::new(3)),
        };
        let totals = self.totals.clone();
        let opened = self.opened.clone();
        let current = Arc::new(AtomicBool::new(true));
        let report = Reports {
            totals: totals.clone(),
            current: current.clone(),
        };
        let task = tokio::spawn(async move {
            loop {
                while totals.receiver_count() == 0 {
                    opened.notified().await;
                }
                tokio::select! {
                    () = idle(&totals, &opened) => {}
                    () = source.run(scope.clone(), &report) => break,
                }
                report.send(NamespaceRequests::default());
            }
        });
        self.running = Some((task, current));
    }

    pub(crate) fn stop(&mut self) {
        if let Some((task, current)) = self.running.take() {
            // Gate late reports from the cancelled connection before clearing its totals.
            current.store(false, Ordering::Release);
            task.abort();
            self.totals.send_replace(Arc::default());
        }
    }
}

impl Drop for RequestWatch {
    fn drop(&mut self) {
        self.stop();
    }
}

pub(crate) async fn idle<T>(totals: &watch::Sender<T>, opened: &Notify) {
    loop {
        totals.closed().await;
        let deadline = Instant::now() + IDLE;
        loop {
            tokio::select! {
                () = tokio::time::sleep_until(deadline) => {
                    if totals.receiver_count() == 0 {
                        return;
                    }
                    break;
                }
                () = opened.notified() => {
                    if totals.receiver_count() != 0 {
                        break;
                    }
                }
            }
        }
    }
}

struct Reports {
    totals: watch::Sender<Arc<NamespaceRequests>>,
    current: Arc<AtomicBool>,
}

impl Reports {
    fn send(&self, next: NamespaceRequests) {
        self.totals.send_if_modified(|old| {
            if !self.current.load(Ordering::Acquire) || **old == next {
                return false;
            }
            *old = Arc::new(next);
            true
        });
    }
}

#[cfg(test)]
#[path = "namespace_request_watch_tests.rs"]
mod tests;
