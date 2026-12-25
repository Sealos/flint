//! The events about the object a detail pane shows. They are read with the object, and again on
//! their own while the pane shows its Overview: an event (another `FailedScheduling` of a pending
//! pod) does not change its object, so nothing else would bring it in. A read that fails keeps
//! the events read before, and the pane says why and when those were read.

use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

use flint_core::ObjectEvents;
use gpui_kit::{Context, Task};
use jiff::Timestamp;
use k8s_openapi::api::core::v1::Event;

use super::{DetailTab, DetailView, Fetch, sync};

/// How long after a read of a namespaced object's events the next one starts.
pub(in crate::ui) const INTERVAL: Duration = Duration::from_secs(15);
/// The same for a cluster-scoped object, whose events are searched in every namespace.
const CLUSTER_SCOPED_INTERVAL: Duration = Duration::from_secs(60);
/// The longest wait between reads that keep failing.
const MAX_INTERVAL: Duration = Duration::from_secs(300);

/// A read of the events under way.
type EventsRead = Pin<Box<dyn Future<Output = Result<ObjectEvents, String>> + Send>>;

/// The events as last read.
#[derive(Default)]
pub(super) struct Events {
    /// Newest first.
    pub list: Arc<[Event]>,
    /// More existed than were read.
    pub truncated: bool,
    /// When `list` was read: `None` when no read has worked.
    pub read_at: Option<Timestamp>,
    /// Why the newest read failed. `list` is then from before it.
    pub error: Option<String>,
    /// The uid of the object `list` is about.
    of: String,
    /// The pane came back to events whose next read was already due: they are old until it lands.
    late: bool,
    /// When the newest read began.
    asked_at: Option<Timestamp>,
    failures: u32,
    /// The pane is drawn, as the workspace says it.
    on_screen: bool,
    /// Waits for the next read, or runs it. Dropping it stops both.
    next: Option<Task<()>>,
    #[cfg(test)]
    pub reads: usize,
}

impl Events {
    /// The events are about the object `uid` from here on: those of another one, and a read of
    /// them under way, are dropped. A wait for the next read starts over.
    pub(super) fn follow(&mut self, uid: &str) {
        self.next = None;
        if self.of != uid {
            *self = Events {
                of: uid.to_owned(),
                on_screen: self.on_screen,
                #[cfg(test)]
                reads: self.reads,
                ..Default::default()
            };
        }
    }

    /// [`Self::take`] for the answer to a read about the object `uid`: one about another object
    /// than the pane shows now is dropped.
    fn land(&mut self, uid: &str, at: Timestamp, read: Result<ObjectEvents, String>) {
        if self.of == uid {
            self.take(at, read);
        }
    }

    /// Takes the answer of a read that began `at`. One that began before the newest answer is
    /// dropped: it can only be older.
    pub(super) fn take(&mut self, at: Timestamp, read: Result<ObjectEvents, String>) {
        if self.asked_at.is_some_and(|newest| newest > at) {
            return;
        }
        self.asked_at = Some(at);
        self.late = false;
        match read {
            Ok(read) => {
                self.list = read.events.into();
                self.truncated = read.truncated;
                self.read_at = Some(at);
                self.error = None;
                self.failures = 0;
            }
            Err(error) => {
                self.error = Some(error);
                self.failures = self.failures.saturating_add(1);
            }
        }
    }

    /// How many the newest read found: nothing unless it worked, as an unknown number is not
    /// zero.
    fn count(&self) -> Option<usize> {
        (self.error.is_none() && self.read_at.is_some()).then_some(self.list.len())
    }

    /// Why the events shown may not be the newest, in one sentence: the last read failed.
    pub(super) fn problem(&self) -> Option<String> {
        let error = self.error.as_deref()?;
        Some(match self.read_at {
            Some(at) => format!(
                "These events are from {}. Reading them again failed: {error}",
                sync::time_of(at)
            ),
            None => format!("Events could not be read: {error}"),
        })
    }

    /// How long after the newest read the next one starts.
    fn interval(&self, namespaced: bool) -> Duration {
        let first = if namespaced {
            INTERVAL
        } else {
            CLUSTER_SCOPED_INTERVAL
        };
        first
            .saturating_mul(1 << self.failures.min(8))
            .min(MAX_INTERVAL)
    }

    /// How long from `now` until the next read is due.
    fn due_in(&self, now: Timestamp, namespaced: bool) -> Duration {
        let interval = self.interval(namespaced);
        let since = self
            .asked_at
            .and_then(|at| Duration::try_from(now.duration_since(at)).ok())
            .unwrap_or_default();
        interval.saturating_sub(since)
    }
}

impl DetailView {
    pub(in crate::ui) fn is_on_screen(&self) -> bool {
        self.events.on_screen
    }

    /// Says whether the pane is drawn. Its events are read again only while it is.
    pub(in crate::ui) fn set_on_screen(&mut self, on_screen: bool, cx: &mut Context<Self>) {
        self.events.on_screen = on_screen;
        self.follow_events(cx);
    }

    /// Which object's events are to be read again, by uid: none while the pane is not drawn or
    /// shows the YAML, its cluster is not current, or its object is gone.
    fn followed_events(&self) -> Option<&str> {
        let Fetch::Loaded { overview, .. } = &self.fetch else {
            return None;
        };
        let wanted = self.events.on_screen
            && self.tab == DetailTab::Overview
            && !self.gone
            && self.freshness.state().is_current()
            && !self.freshness.is_stale();
        (wanted && !overview.uid.is_empty()).then_some(overview.uid.as_str())
    }

    /// Starts waiting for the next read of the events, or stops, as the pane now needs. Cheap
    /// when nothing changed: every draw asks.
    pub(super) fn follow_events(&mut self, cx: &mut Context<Self>) {
        if self.followed_events().is_none() {
            self.events.next = None;
            return;
        }
        if self.events.next.is_some() {
            return;
        }
        let namespaced = self.object.namespace.is_some();
        let wait = self.events.due_in(Timestamp::now(), namespaced);
        self.events.late = wait.is_zero();
        self.events.next = Some(cx.spawn(async move |this, cx| {
            cx.background_executor().timer(wait).await;
            // Before the request goes out: the events are at least this recent.
            let at = Timestamp::now();
            let started = this.update(cx, |view, _| {
                let read = view.read_events();
                if read.is_none() {
                    // Not wanted just now: the next draw that wants one waits again.
                    view.events.next = None;
                }
                read
            });
            let Ok(Some((uid, read))) = started else {
                return;
            };
            let read = read.await;
            let _ = this.update(cx, |view, cx| {
                view.events.next = None;
                view.events.land(&uid, at, read);
                view.follow_events(cx);
                cx.notify();
            });
        }));
    }

    fn read_events(&mut self) -> Option<(String, EventsRead)> {
        let uid = self.followed_events()?.to_owned();
        let o = &self.object;
        let read = self
            .core
            .fetch_object_events(&o.cluster, o.namespace.as_deref(), &uid);
        #[cfg(test)]
        {
            self.events.reads += 1;
        }
        Some((uid, Box::pin(read)))
    }

    /// What event ages are counted to: now, or when the events were read if they may be old.
    pub(super) fn events_reference(&self) -> i64 {
        match self.events.read_at {
            Some(at) if self.events_are_old() => at.as_second(),
            _ => self.age_reference(),
        }
    }

    fn events_are_old(&self) -> bool {
        self.gone || self.freshness.is_stale() || self.events.error.is_some() || self.events.late
    }

    /// What the heading counts: nothing while the events shown may be old, as their number is
    /// then not the number now.
    pub(super) fn events_count(&self) -> Option<usize> {
        self.events.count().filter(|_| !self.events_are_old())
    }

    /// Makes the events shown, and the newest read of them, `by` older.
    #[cfg(test)]
    pub(super) fn age_events(&mut self, by: Duration) {
        let earlier = |at: Timestamp| at.checked_sub(by).unwrap();
        self.events.read_at = self.events.read_at.map(earlier);
        self.events.asked_at = self.events.asked_at.map(earlier);
    }

    /// What the Events section says of how current its events are, if they may not be.
    pub(super) fn events_note(&self) -> Option<String> {
        self.events.problem().or_else(|| {
            let at = self.events.read_at.filter(|_| self.events_are_old())?;
            Some(format!("Events as of {}.", sync::time_of(at)))
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(second: i64) -> Timestamp {
        Timestamp::from_second(second).unwrap()
    }

    fn read(count: usize) -> Result<ObjectEvents, String> {
        Ok(ObjectEvents {
            events: vec![Event::default(); count],
            truncated: false,
        })
    }

    // covers #1455: an unknown number of events is never shown as a number.
    #[test]
    fn a_failed_read_keeps_the_events_without_a_count() {
        let mut events = Events::default();
        assert_eq!(events.count(), None);
        events.take(at(1), Err("forbidden".into()));
        assert_eq!(events.count(), None);
        assert_eq!(
            events.problem().as_deref(),
            Some("Events could not be read: forbidden")
        );
        events.take(at(2), read(3));
        assert_eq!((events.count(), events.problem()), (Some(3), None));
        events.take(at(3), Err("timed out".into()));
        assert_eq!((events.count(), events.list.len()), (None, 3));
        assert_eq!(events.read_at, Some(at(2)));
        let problem = events.problem().unwrap();
        assert!(problem.contains(&sync::time_of(at(2))), "{problem}");
        assert!(problem.ends_with(": timed out"), "{problem}");
        events.take(at(4), read(0));
        assert_eq!((events.count(), events.problem()), (Some(0), None));
    }

    // covers #1455: a read made for the object before never replaces the events of the one that
    // has its name now.
    #[test]
    fn a_read_about_another_object_is_dropped() {
        let mut events = Events::default();
        events.follow("a");
        events.take(at(1), read(2));
        events.follow("b");
        assert_eq!(
            (events.list.len(), events.count()),
            (0, None),
            "a's are gone"
        );
        events.take(at(2), read(1));
        events.land("a", at(3), read(5));
        assert_eq!(events.count(), Some(1));
        events.land("b", at(3), read(4));
        assert_eq!(events.count(), Some(4));
        events.follow("b");
        assert_eq!(events.count(), Some(4), "the same object keeps them");
    }

    #[test]
    fn an_answer_older_than_the_newest_is_dropped() {
        let mut events = Events::default();
        events.take(at(5), read(2));
        events.take(at(4), read(1));
        events.take(at(4), Err("late".into()));
        assert_eq!(events.count(), Some(2));
    }

    #[test]
    fn reads_are_spaced_and_space_out_while_they_fail() {
        let mut events = Events::default();
        events.take(at(100), read(0));
        assert_eq!(events.due_in(at(100), true), INTERVAL);
        assert_eq!(events.due_in(at(105), true), Duration::from_secs(10));
        assert_eq!(events.due_in(at(500), true), Duration::ZERO);
        assert_eq!(events.due_in(at(100), false), CLUSTER_SCOPED_INTERVAL);
        events.take(at(200), Err("x".into()));
        assert_eq!(events.due_in(at(200), true), INTERVAL * 2);
        for second in 201..220 {
            events.take(at(second), Err("x".into()));
        }
        assert_eq!(events.interval(true), MAX_INTERVAL);
        events.take(at(300), read(0));
        assert_eq!(events.interval(true), INTERVAL);
    }
}
