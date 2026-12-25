//! Refreshing External Secrets from their screen (#944, ADR-0023, UP-131).
//!
//! Both refreshes are reviewed on the screen's own pin ([`ExternalSecretsView::refresh_pin`]),
//! the read its rows came from, so a context that changed since refuses them before any request.
//!
//! - One failing `ExternalSecret`: the core reviews it ([`CoreHandle::review_write_on`]) and the
//!   shared write confirmation ([`write_confirm`]) runs it, as any resource action.
//! - Everything failing or stale behind a store: the core reviews each
//!   ([`CoreHandle::review_refresh`]); one confirmation lists every target, each with why it will
//!   not be refreshed where its review did not go through, and names the cluster, server and
//!   store. Confirming runs them one at a time; a dialog then says what became of each.
//!
//! While a store's refresh is reviewed or runs, the screen says how far it is and nothing else
//! behind the store is refreshed. What the cluster stored is then followed on the screen until each
//! `ExternalSecret`'s own status says it synced (`external_secrets_follow`).
//!
//! The confirmations hold only while the connection they were asked on does. Nothing is retried.
//!
//! [`CoreHandle::review_write_on`]: flint_core::CoreHandle::review_write_on
//! [`CoreHandle::review_refresh`]: flint_core::CoreHandle::review_refresh
//! [`ExternalSecretsView::refresh_pin`]: super::super::external_secrets::ExternalSecretsView::refresh_pin

use std::cell::Cell;
use std::rc::{Rc, Weak};

use flint_core::ClusterId;
use flint_core::display::single_line;
use flint_core::external_secrets::refresh::{
    MAX_TARGETS, RefreshResult, RefreshReview, RefreshTarget,
};
use flint_core::external_secrets::{EsKind, StoreKey};
use flint_core::write::{ReadBinding, Stored, WriteError, WriteProposal};
use futures::StreamExt as _;
use futures::channel::mpsc;
use gpui_kit::*;
use jiff::Timestamp;

use super::super::confirm::{self, DialogText};
use super::super::detail::protected_reason;
use super::super::external_secrets::{UnderWay, store_key};
use super::super::external_secrets_batches::{Batch, refreshed};
use super::super::external_secrets_follow::{Asked as AskedFor, Subject};
use super::super::registry::{
    ActionError, RefreshExternalSecret, RefreshExternalSecretsBehindStore,
};
use super::super::resource_actions::{WriteKey, error_text};
use super::super::write_binding::{ConnectionGuard, connection_changed_text};
use super::super::write_confirm;
use super::super::write_notices::{self, Written};
use super::Workspace;

/// What one refresh from the screen is asked on: the screen's cluster, the read its rows came
/// from, and the guard on the connection the screen opened on.
pub(in crate::ui) struct Asked {
    cluster: ClusterId,
    read: ReadBinding,
    guard: ConnectionGuard,
}

/// A store refresh as asked: where, which store, and which `ExternalSecret`s.
pub(in crate::ui) struct StoreRefresh {
    asked: Asked,
    store: StoreKey,
    batch: Batch,
}

/// A store refresh that is running, or ran: where, and behind which store.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct StoreRun {
    cluster: ClusterId,
    server: Option<String>,
    store: StoreKey,
}

impl StoreRun {
    /// Takes down the notice of an earlier write of each target this run refreshed.
    fn written_again(&self, results: &[(RefreshTarget, RefreshResult)], cx: &mut App) {
        for (target, _) in results.iter().filter(|(_, result)| refreshed(result)) {
            let kind = EsKind::ExternalSecret.id();
            let key = WriteKey::new(&self.cluster, &kind, Some(&target.namespace), &target.name);
            let server = self.server.clone();
            write_notices::written_again(&Written { key, server }, cx);
        }
    }
}

/// How far a store refresh is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Phase {
    /// This many are being reviewed. Nothing is written.
    Reviewing(usize),
    Running {
        done: usize,
        of: usize,
    },
}

/// A store refresh under way.
pub(super) struct Busy {
    run: StoreRun,
    phase: Phase,
    /// Held by the task doing it: a review another one replaced is gone with its task.
    alive: Weak<()>,
}

impl Busy {
    fn is_alive(&self) -> bool {
        self.alive.strong_count() > 0
    }

    /// Why nothing else behind the store may be refreshed.
    fn why(&self) -> String {
        let store = store_name(&self.run.store);
        match self.phase {
            Phase::Reviewing(_) => format!("a refresh behind {store} is being reviewed"),
            Phase::Running { .. } => format!(
                "a refresh behind {store} is still running; its results will say what it covered"
            ),
        }
    }

    /// How far it is, as the screen says it.
    fn text(&self) -> String {
        let store = store_name(&self.run.store);
        match self.phase {
            Phase::Reviewing(n) => format!("Reviewing {} behind {store}…", count_of(n)),
            Phase::Running { done, of } => {
                format!("Asking for a refresh behind {store}: {done} of {of}…")
            }
        }
    }
}

impl Workspace {
    /// Why nothing on `cluster` may be refreshed now: its writes are paused or it is protected, in
    /// the words of any other resource action. For display and to refuse early: the core's gate
    /// decides, whatever this says.
    pub(super) fn refresh_blocked(&self, cluster: &str, cx: &App) -> Option<String> {
        self.writes_paused_why(cluster, cx).or_else(|| {
            self.is_protected(cluster, cx)
                .then(|| protected_reason(&self.cluster_names(cx).exact(cluster)))
        })
    }

    /// The screen's cluster and pin, if the screen is open, still reads, and is on the cluster and
    /// server the action was drawn for.
    fn refresh_asked<A: Action>(
        &self,
        cluster: Option<&str>,
        server: Option<&str>,
        cx: &App,
    ) -> Result<Asked, ActionError> {
        let view = self
            .external_secrets
            .as_ref()
            .ok_or_else(|| ActionError::rejected::<A>("the External Secrets screen is not open"))?
            .read(cx);
        let Some((scope, read, guard)) = view.refresh_pin() else {
            return Err(ActionError::rejected::<A>(
                "the External Secrets screen is not reading its cluster now, so nothing can be \
                 refreshed from it",
            ));
        };
        let drawn_for = (cluster, server);
        if drawn_for != (Some(scope.cluster.as_str()), scope.server.as_deref()) {
            return Err(ActionError::rejected::<A>(
                "drawn for another cluster than the External Secrets screen shows now",
            ));
        }
        if let Some(why) = self.refresh_blocked(&scope.cluster, cx) {
            return Err(ActionError::rejected::<A>(why));
        }
        if !guard.holds(cx) {
            return Err(ActionError::rejected::<A>(
                "this cluster's connection changed since External Secrets opened; open it again \
                 to refresh on the connection as it is now",
            ));
        }
        Ok(Asked {
            cluster: scope.cluster.as_str().into(),
            read,
            guard: guard.clone(),
        })
    }

    /// What [`RefreshExternalSecret`] refreshes: an `ExternalSecret` the screen lists.
    pub(super) fn refresh_one_target(
        &self,
        action: &RefreshExternalSecret,
        cx: &App,
    ) -> Result<(Asked, RefreshTarget), ActionError> {
        let asked = self.refresh_asked::<RefreshExternalSecret>(
            action.cluster.as_deref(),
            action.server.as_deref(),
            cx,
        )?;
        let target = self
            .external_secrets
            .as_ref()
            .and_then(|view| {
                view.read(cx)
                    .failing_external_secret(&action.namespace, &action.name)
            })
            .ok_or_else(|| {
                ActionError::rejected::<RefreshExternalSecret>(format!(
                    "the External Secrets screen does not list {}/{} as needing attention",
                    action.namespace, action.name
                ))
            })?;
        if let Some(run) = self.running_behind(
            &asked.cluster,
            asked.read.pin.server.as_deref(),
            &target,
            cx,
        ) {
            return Err(ActionError::rejected::<RefreshExternalSecret>(run.why()));
        }
        Ok((asked, target))
    }

    /// The refresh running behind a store that `target` reads from: it may write `target` too.
    fn running_behind(
        &self,
        cluster: &str,
        server: Option<&str>,
        target: &RefreshTarget,
        cx: &App,
    ) -> Option<&Busy> {
        let view = self.external_secrets.as_ref()?.read(cx);
        self.store_refreshes.iter().find(|busy| {
            let run = &busy.run;
            busy.is_alive()
                && run.cluster == cluster
                && run.server.as_deref() == server
                && view.reads_from(&target.namespace, &target.name, &run.store)
        })
    }

    /// The refresh under way behind the store of `run`.
    fn busy_with(&self, run: &StoreRun) -> Option<&Busy> {
        let mut busy = self.store_refreshes.iter();
        busy.find(|busy| busy.run == *run && busy.is_alive())
    }

    /// Marks `run` as under way until the task holding the answer ends or [`Self::end_refresh`].
    fn mark_refresh(&mut self, run: &StoreRun, phase: Phase) -> Rc<()> {
        let alive = Rc::new(());
        self.store_refreshes
            .retain(|busy| busy.is_alive() && busy.run != *run);
        self.store_refreshes.push(Busy {
            run: run.clone(),
            phase,
            alive: Rc::downgrade(&alive),
        });
        alive
    }

    /// Says that a store's refresh still in review was not made: the review asked for now takes its
    /// place.
    fn replace_review(&mut self, cx: &mut Context<Self>) {
        let reviewing = |busy: &Busy| busy.is_alive() && matches!(busy.phase, Phase::Reviewing(_));
        let replaced = self.store_refreshes.iter().find(|busy| reviewing(busy));
        let Some(store) = replaced.map(|busy| store_name(&busy.run.store)) else {
            return;
        };
        self.store_refreshes.retain(|busy| !reviewing(busy));
        self.refuse(
            format!("Nothing behind {store} was refreshed: another review took its place."),
            cx,
        );
    }

    fn end_refresh(&mut self, run: &StoreRun) {
        self.store_refreshes.retain(|busy| busy.run != *run);
    }

    /// The refreshes under way on `cluster` at `server`, as its screen says them.
    pub(super) fn refreshes_under_way(&self, cluster: &str, server: Option<&str>) -> Vec<UnderWay> {
        self.store_refreshes
            .iter()
            .filter(|busy| {
                busy.is_alive()
                    && busy.run.cluster == cluster
                    && busy.run.server.as_deref() == server
            })
            .map(|busy| UnderWay {
                store: busy.run.store.clone(),
                text: busy.text(),
                busy: busy.why(),
            })
            .collect()
    }

    /// What [`RefreshExternalSecretsBehindStore`] refreshes: every failing and stale
    /// `ExternalSecret` behind a store the screen lists, up to [`MAX_TARGETS`]. After a refresh that
    /// left some out, those come next.
    pub(super) fn refresh_store_targets(
        &self,
        action: &RefreshExternalSecretsBehindStore,
        cx: &App,
    ) -> Result<StoreRefresh, ActionError> {
        let asked = self.refresh_asked::<RefreshExternalSecretsBehindStore>(
            action.cluster.as_deref(),
            action.server.as_deref(),
            cx,
        )?;
        let store = store_key(&action.kind, action.namespace.as_deref(), &action.name).ok_or_else(
            || {
                ActionError::rejected::<RefreshExternalSecretsBehindStore>(
                    "a SecretStore needs its namespace, and a ClusterSecretStore has none",
                )
            },
        )?;
        let run = StoreRun {
            cluster: asked.cluster.clone(),
            server: asked.read.pin.server.clone(),
            store: store.clone(),
        };
        if let Some(busy) = self.busy_with(&run) {
            return Err(ActionError::rejected::<RefreshExternalSecretsBehindStore>(
                busy.why(),
            ));
        }
        let batch = self
            .external_secrets
            .as_ref()
            .map(|view| view.read(cx).behind_store(&store))
            .filter(|batch| !batch.targets.is_empty())
            .ok_or_else(|| {
                ActionError::rejected::<RefreshExternalSecretsBehindStore>(
                    "nothing behind this store is failing or stale",
                )
            })?;
        Ok(StoreRefresh {
            asked,
            store,
            batch,
        })
    }

    /// Reviews a refresh of one `ExternalSecret` on the screen's pin, then asks to confirm it.
    pub(super) fn refresh_external_secret(
        &mut self,
        action: &RefreshExternalSecret,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let (asked, target) = match self.refresh_one_target(action, cx) {
            Ok(found) => found,
            Err(e) => return self.refuse(e.for_person(), cx),
        };
        let guard = asked.guard;
        let core = self.core(cx).clone();
        let review = core.review_write_on(
            target.write_target(&asked.cluster, &asked.read),
            WriteProposal::RefreshExternalSecret { store: None },
            &asked.read,
        );
        let handle = window.window_handle();
        let task = cx.spawn(async move |this, cx| {
            let result = review.await;
            let _ = cx.update_window(handle, |_, window, cx| {
                let _ = this.update(cx, |ws, cx| {
                    // A review that comes back from another connection is not offered.
                    if !guard.holds(cx) {
                        return ws.refuse_held(connection_changed_text(), cx);
                    }
                    let review = match result {
                        Ok(review) => review,
                        Err(error) => return ws.refuse(not_reviewed(&target, &error), cx),
                    };
                    let names = ws.cluster_names(cx);
                    let on = (
                        review.target().cluster.clone(),
                        review.target().server.clone(),
                    );
                    let this = cx.weak_entity();
                    write_confirm::open_noted(
                        window,
                        cx,
                        core,
                        review,
                        &names,
                        None,
                        guard,
                        None,
                        |_| true,
                        |_, _| {},
                        move |result, cx| {
                            let _ = this.update(cx, |ws, cx| {
                                match &result {
                                    Ok(outcome) => {
                                        let result =
                                            RefreshResult::Refreshed(Box::new(outcome.clone()));
                                        let asked = [(target.clone(), result)];
                                        let on = (on.0.as_str(), on.1.as_deref());
                                        ws.follow_refresh(
                                            on,
                                            Subject::One,
                                            &asked,
                                            &[Timestamp::now()],
                                            cx,
                                        );
                                    }
                                    Err(error) => ws.refuse(not_refreshed(&target, error), cx),
                                }
                                ws.read_external_secrets_again(cx);
                            });
                        },
                    );
                });
            });
        });
        self.replace_review(cx);
        self.set_write_review(task);
    }

    /// Reviews a refresh of everything failing and stale behind a store, on the screen's pin, then
    /// asks to confirm it in one dialog listing every target.
    pub(super) fn refresh_behind_store(
        &mut self,
        action: &RefreshExternalSecretsBehindStore,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let asked = match self.refresh_store_targets(action, cx) {
            Ok(asked) => asked,
            Err(e) => return self.refuse(e.for_person(), cx),
        };
        let guard = asked.asked.guard.clone();
        let core = self.core(cx).clone();
        let review = core.review_refresh(
            &asked.asked.cluster,
            &asked.asked.read,
            &asked.store,
            asked.batch.targets.clone(),
        );
        let run = StoreRun {
            cluster: asked.asked.cluster.clone(),
            server: asked.asked.read.pin.server.clone(),
            store: asked.store.clone(),
        };
        self.replace_review(cx);
        let alive = self.mark_refresh(&run, Phase::Reviewing(asked.batch.targets.len()));
        let handle = window.window_handle();
        let task = cx.spawn(async move |this, cx| {
            let result = review.await;
            // A dialog or a refusal says what came of it.
            drop(alive);
            let _ = cx.update_window(handle, |_, window, cx| {
                let _ = this.update(cx, |ws, cx| {
                    ws.end_refresh(&run);
                    cx.notify();
                    if !guard.holds(cx) {
                        return ws.refuse_held(connection_changed_text(), cx);
                    }
                    match result {
                        Ok(review) => ws.confirm_store_refresh(asked, review, guard, window, cx),
                        Err(error) => ws.refuse(
                            format!(
                                "Nothing behind {} was refreshed: {}.",
                                store_name(&asked.store),
                                error_text(&error).trim_end_matches('.')
                            ),
                            cx,
                        ),
                    }
                });
            });
        });
        self.set_write_review(task);
        cx.notify();
    }

    /// Asks to confirm `review`, then runs it and says what became of each target.
    fn confirm_store_refresh(
        &mut self,
        asked: StoreRefresh,
        review: RefreshReview,
        guard: ConnectionGuard,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let shown = self.cluster_names(cx).with_real(review.cluster());
        let place = Place {
            cluster: &shown,
            context: review.cluster(),
            server: review.server(),
            store: &asked.store,
        };
        let entries: Vec<Entry> = review
            .entries()
            .iter()
            .map(|entry| match entry.review() {
                Ok(reviewed) => Entry {
                    target: entry.target().clone(),
                    why: None,
                    warnings: reviewed
                        .warnings()
                        .iter()
                        .map(|w| write_confirm::warning_text(reviewed.target(), w))
                        .collect(),
                },
                Err(error) => Entry {
                    target: entry.target().clone(),
                    why: Some(error_text(error)),
                    warnings: Vec::new(),
                },
            })
            .collect();
        let run = StoreRun {
            cluster: review.cluster().clone(),
            server: review.server().map(str::to_owned),
            store: asked.store.clone(),
        };
        let batch = asked.batch.clone();
        if review.runnable() == 0 {
            // They had their turn, so the next refresh reaches those left out.
            let results: Vec<_> = review
                .entries()
                .iter()
                .filter_map(|entry| {
                    let error = entry.review().err()?.clone();
                    Some((entry.target().clone(), RefreshResult::NotReviewed(error)))
                })
                .collect();
            self.remember_refresh(&run, &batch, &results, cx);
            let text = nothing_to_refresh_text(&place, &entries, &batch);
            return confirm::open(window, cx, text, |_, _| {});
        }
        let (text, pinned) = review_text(&place, &entries, &asked.batch);
        let core = self.core(cx).clone();
        let this = cx.weak_entity();
        let handle = window.window_handle();
        let used = Cell::new(false);
        let on_ok = move |_: &mut Window, cx: &mut App| {
            // A dialog's handler can outlive the click that closed it: one run only.
            if used.replace(true) {
                return true;
            }
            // One asked for before another was confirmed waits for it too.
            let of = review.entries().len();
            let begun = this.update(cx, |ws, cx| ws.begin_store_refresh(&run, of, cx));
            let Ok(Some(alive)) = begun else {
                return true;
            };
            let (tell, mut told) = mpsc::unbounded();
            let running = core.run_refresh_reporting(review.clone(), move |done| {
                // A target is followed from its own write, as the batch may run for long.
                let _ = tell.unbounded_send((done, Timestamp::now()));
            });
            let (this, run, batch) = (this.clone(), run.clone(), batch.clone());
            cx.spawn(async move |cx| {
                let mut ended_at = Vec::new();
                let progress = async {
                    while let Some((done, at)) = told.next().await {
                        ended_at.push(at);
                        let _ = this.update(cx, |ws, cx| ws.refresh_got_to(&run, done, cx));
                    }
                };
                let (results, ()) = futures::join!(running, progress);
                drop(alive);
                cx.update(|cx| run.written_again(&results, cx));
                let _ = cx.update_window(handle, |_, window, cx| {
                    let _ = this.update(cx, |ws, cx| {
                        let shown = ws.cluster_names(cx).with_real(&run.cluster);
                        let place = Place {
                            cluster: &shown,
                            context: &run.cluster,
                            server: run.server.as_deref(),
                            store: &run.store,
                        };
                        let said: Vec<(RefreshTarget, String)> = results
                            .iter()
                            .map(|(target, result)| (target.clone(), result_text(result)))
                            .collect();
                        let refreshed = results
                            .iter()
                            .filter(|(_, result)| refreshed(result))
                            .count();
                        confirm::open(
                            window,
                            cx,
                            results_text(&place, &said, refreshed),
                            |_, _| {},
                        );
                        ws.end_refresh(&run);
                        ws.remember_refresh(&run, &batch, &results, cx);
                        let on = (run.cluster.as_str(), run.server.as_deref());
                        let what = Subject::Behind(run.store.clone());
                        ws.follow_refresh(on, what, &results, &ended_at, cx);
                        ws.read_external_secrets_again(cx);
                    });
                });
            })
            .detach();
            true
        };
        confirm::open_pinned_guarded(window, cx, text, pinned, None, guard, on_ok);
    }

    /// Marks `run` of `of` targets as running while the answer is held; `None`, saying why, when one
    /// behind its store is under way. Kept by the window and not the screen, which can be closed and
    /// opened again meanwhile.
    fn begin_store_refresh(
        &mut self,
        run: &StoreRun,
        of: usize,
        cx: &mut Context<Self>,
    ) -> Option<Rc<()>> {
        if let Some(busy) = self.busy_with(run) {
            self.refuse(format!("Nothing was refreshed: {}.", busy.why()), cx);
            return None;
        }
        cx.notify();
        Some(self.mark_refresh(run, Phase::Running { done: 0, of }))
    }

    /// The running refresh `run` went through `count` of its targets.
    fn refresh_got_to(&mut self, run: &StoreRun, count: usize, cx: &mut Context<Self>) {
        for busy in &mut self.store_refreshes {
            if busy.run == *run
                && let Phase::Running { done, .. } = &mut busy.phase
            {
                *done = count;
                cx.notify();
            }
        }
    }

    /// Has the open screen follow those of `results` the cluster stored, each from when its turn
    /// ended (`ended_at`, in the same order).
    fn follow_refresh(
        &mut self,
        (cluster, server): (&str, Option<&str>),
        what: Subject,
        results: &[(RefreshTarget, RefreshResult)],
        ended_at: &[Timestamp],
        cx: &mut Context<Self>,
    ) {
        let asked = results
            .iter()
            .zip(ended_at)
            .filter(|((_, result), _)| refreshed(result))
            .filter_map(|((target, result), at)| match result {
                RefreshResult::Refreshed(outcome) => Some(AskedFor {
                    target: target.clone(),
                    at: *at,
                    before: outcome.synced_before,
                }),
                _ => None,
            })
            .collect();
        if let Some(view) = &self.external_secrets
            && view.read(cx).is_on(cluster, server)
        {
            view.update(cx, |view, _| view.follow(what, asked, Timestamp::now()));
        }
    }

    /// Tells the open screen what became of the refresh `run` of `batch`.
    fn remember_refresh(
        &mut self,
        run: &StoreRun,
        batch: &Batch,
        results: &[(RefreshTarget, RefreshResult)],
        cx: &mut Context<Self>,
    ) {
        // The screen may be another cluster's by the time a run ends.
        if let Some(view) = &self.external_secrets
            && view.read(cx).is_on(&run.cluster, run.server.as_deref())
        {
            view.update(cx, |view, _| {
                view.refreshed_behind(&run.store, batch, results)
            });
        }
    }

    /// Has the open screen read again, after a refresh ran.
    fn read_external_secrets_again(&mut self, cx: &mut Context<Self>) {
        if let Some(view) = self.external_secrets.clone() {
            view.update(cx, |view, cx| view.read_again(cx));
        }
    }
}

/// One target as a store refresh's confirmation lists it.
struct Entry {
    target: RefreshTarget,
    /// Why its review did not go through: it will not be refreshed.
    why: Option<String>,
    /// What its review warns about, worded ([`write_confirm::warning_text`]).
    warnings: Vec<String>,
}

/// Where a store refresh is, as its dialogs name it.
struct Place<'a> {
    /// What the cluster is called ([`flint_core::display::ClusterNames::with_real`]).
    cluster: &'a str,
    context: &'a str,
    server: Option<&'a str>,
    store: &'a StoreKey,
}

impl Place<'_> {
    /// The lines a dialog keeps on show: which cluster, server and store.
    fn lines(&self) -> Vec<String> {
        let server = self
            .server
            .map_or("no server".to_owned(), flint_core::redact::server_origin);
        vec![
            format!("Context: {}", single_line(self.context)),
            format!("Server: {}", single_line(&server)),
            format!("Store: {}", store_name(self.store)),
        ]
    }
}

/// A store as the dialogs name it: `SecretStore shop/vault`, `ClusterSecretStore vault`.
pub(super) fn store_name(store: &StoreKey) -> String {
    match store.namespace() {
        Some(namespace) => format!(
            "{} {}/{}",
            store.kind().kind(),
            single_line(namespace),
            single_line(&store.name)
        ),
        None => format!("{} {}", store.kind().kind(), single_line(&store.name)),
    }
}

/// An `ExternalSecret` as the dialogs name it: `shop/api`.
fn target_name(target: &RefreshTarget) -> String {
    format!(
        "{}/{}",
        single_line(&target.namespace),
        single_line(&target.name)
    )
}

/// What the refresh does, as both confirmations say it.
const REFRESH_DOES: &str = "The External Secrets operator syncs each from its store again now: \
     Flint sets its force-sync annotation to the current time. Nothing else changes.";

/// The confirmation of a store refresh: what it does, every target (with why one is left out),
/// then the cluster, server and store, kept on show. Returns how many lines are kept on show.
fn review_text(place: &Place, entries: &[Entry], batch: &Batch) -> (DialogText, usize) {
    let runnable = entries.iter().filter(|entry| entry.why.is_none()).count();
    let mut lines = vec![
        REFRESH_DOES.to_owned(),
        String::new(),
        format!(
            "{runnable} of {} will be refreshed:",
            count_of(entries.len())
        ),
    ];
    lines.extend(entries.iter().map(|entry| match &entry.why {
        None if entry.warnings.is_empty() => target_name(&entry.target),
        None => format!(
            "{}: {}",
            target_name(&entry.target),
            entry
                .warnings
                .iter()
                .map(|w| single_line(w))
                .collect::<Vec<_>>()
                .join(" ")
        ),
        Some(why) => format!(
            "{}: not refreshed: {}.",
            target_name(&entry.target),
            single_line(why).trim_end_matches('.')
        ),
    }));
    lines.extend(not_included(batch));
    lines.push(String::new());
    let pinned = place.lines();
    let kept = pinned.len();
    lines.extend(pinned);
    let text = DialogText {
        title: format!(
            "Refresh {} behind {} on {}?",
            count_of(runnable),
            confirm::title_name(&single_line(&place.store.name)),
            confirm::title_name(place.cluster)
        ),
        text: lines.join("\n"),
        ok: "Refresh".to_owned(),
        cancel: "Cancel".to_owned(),
        id: "external-secrets-refresh-description",
        default_cancel: false,
    };
    (text, kept)
}

/// What is behind the store and not in `batch`, and why: one line each.
fn not_included(batch: &Batch) -> Vec<String> {
    let mut lines = Vec::new();
    let words = |n: usize| {
        if n == 1 {
            ("is", "it")
        } else {
            ("are", "them")
        }
    };
    if batch.left_out > 0 {
        let (is, them) = words(batch.left_out);
        lines.push(format!(
            "{} more behind this store {is} not included: one refresh covers at most \
             {MAX_TARGETS}. Refresh again for {them}.",
            batch.left_out
        ));
    }
    if batch.refreshed > 0 {
        let (is, them) = words(batch.refreshed);
        lines.push(format!(
            "{} still failing or stale {is} not included: an earlier refresh from this screen \
             covered {them}.",
            batch.refreshed
        ));
    }
    if batch.not_refreshed > 0 {
        let (is, them) = words(batch.not_refreshed);
        lines.push(format!(
            "{} {is} not included: an earlier try from this screen could not refresh {them}.",
            batch.not_refreshed
        ));
    }
    lines
}

/// What a store refresh none of whose targets could be reviewed says, instead of a
/// confirmation.
fn nothing_to_refresh_text(place: &Place, entries: &[Entry], batch: &Batch) -> DialogText {
    let mut lines: Vec<String> = entries
        .iter()
        .map(|entry| {
            format!(
                "{}: {}.",
                target_name(&entry.target),
                single_line(entry.why.as_deref().unwrap_or("not reviewed")).trim_end_matches('.')
            )
        })
        .collect();
    lines.extend(not_included(batch));
    lines.push(String::new());
    lines.extend(place.lines());
    let on = format!(
        "behind {} on {}",
        confirm::title_name(&single_line(&place.store.name)),
        confirm::title_name(place.cluster)
    );
    DialogText {
        title: match entries.len() {
            _ if !batch.is_part() => format!("Nothing {on} can be refreshed"),
            1 => format!("This ExternalSecret {on} cannot be refreshed"),
            n => format!("None of these {} {on} can be refreshed", count_of(n)),
        },
        text: lines.join("\n"),
        ok: "OK".to_owned(),
        cancel: String::new(),
        id: "external-secrets-refresh-description",
        default_cancel: false,
    }
}

/// What became of one target of a run, as the results say it.
fn result_text(result: &RefreshResult) -> String {
    let said = |prefix: &str, error: &WriteError| {
        format!(
            "{prefix}: {}.",
            single_line(&error_text(error)).trim_end_matches('.')
        )
    };
    match result {
        RefreshResult::Refreshed(outcome) => match &outcome.stored {
            Stored::Altered(why) => format!("sent, but {}.", single_line(why)),
            _ => "refresh requested.".to_owned(),
        },
        RefreshResult::Failed(error) => said("failed", error),
        RefreshResult::NotReviewed(error) => said("not refreshed", error),
        RefreshResult::NotTried => {
            "not tried: the run stopped when the cluster refused an earlier one.".to_owned()
        }
        // A result this version does not word: nothing says it was refreshed.
        _ => "not known to be refreshed.".to_owned(),
    }
}

/// The results of a store refresh: one line per target, in the order run, then where.
fn results_text(place: &Place, said: &[(RefreshTarget, String)], refreshed: usize) -> DialogText {
    let mut lines: Vec<String> = said
        .iter()
        .map(|(target, said)| format!("{}: {said}", target_name(target)))
        .collect();
    lines.push(String::new());
    lines.extend(place.lines());
    DialogText {
        title: format!(
            "Refresh requested for {refreshed} of {} behind {} on {}",
            count_of(said.len()),
            confirm::title_name(&single_line(&place.store.name)),
            confirm::title_name(place.cluster)
        ),
        text: lines.join("\n"),
        ok: "OK".to_owned(),
        cancel: String::new(),
        id: "external-secrets-refresh-results",
        default_cancel: false,
    }
}

/// `1 ExternalSecret`, `3 ExternalSecrets`.
fn count_of(n: usize) -> String {
    match n {
        1 => "1 ExternalSecret".to_owned(),
        n => format!("{n} ExternalSecrets"),
    }
}

/// Why one refresh was not offered.
fn not_reviewed(target: &RefreshTarget, error: &WriteError) -> String {
    format!(
        "{} was not refreshed: {}.",
        target_name(target),
        single_line(&error_text(error)).trim_end_matches('.')
    )
}

/// Why one confirmed refresh did not go through.
fn not_refreshed(target: &RefreshTarget, error: &WriteError) -> String {
    format!(
        "The refresh of {} failed: {}.",
        target_name(target),
        single_line(&error_text(error)).trim_end_matches('.')
    )
}

#[cfg(test)]
#[path = "workspace_es_refresh_tests.rs"]
mod tests;
