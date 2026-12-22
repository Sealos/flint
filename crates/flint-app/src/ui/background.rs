//! Running with no window while clusters are kept watching (ADR-0012).
//!
//! Closing the last window quits only while no cluster is meant to be kept watching. While one is,
//! even one that waits for a sign-in or left kubeconfig, Flint
//! keeps running with no window: the kept watches and the alert engine go on, and notifications
//! keep coming. The first time in a run, one notification says so and how to stop. A window comes
//! back from the Dock icon or a reopen (macOS), a click on a Flint notification, or launching
//! Flint again ([`super::single_instance`]). Quit still quits, asking first while watching would
//! stop ([`super::closing`]).

// module-tests: background_tests.rs

use std::collections::BTreeMap;
use std::rc::Rc;
use std::sync::Arc;

use flint_core::ClusterId;
use flint_core::keep_watching::{KeepWatchView, KeepWatching};
use gpui_kit::*;
#[cfg(any(test, feature = "automation"))]
use serde::Serialize;

use super::clusters::ClustersModel;
use crate::notifications::{DeliveryError, Notification, NotificationSender};

/// The tag of the notice, so a click on it only shows a window.
pub const NOTICE_TAG: &str = "flint-background";

/// How many clusters are kept watching: watching now, or paused until a kubeconfig file can be
/// read again, which resumes by itself. One waiting for a sign-in runs nothing until someone acts
/// in a window, so it does not count here ([`Kept::blocked`]).
pub fn kept_watching(views: &BTreeMap<ClusterId, KeepWatchView>) -> usize {
    views.values().filter(|view| keeps(Some(view))).count()
}

/// The clusters meant to be kept watching.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Kept {
    /// [`kept_watching`].
    pub watching: usize,
    /// Not watched until someone acts ([`ClustersModel::blocked_watches`]).
    pub blocked: usize,
}

impl Kept {
    fn of(model: &ClustersModel) -> Self {
        Self {
            watching: kept_watching(&model.keep_watching_views()),
            blocked: model.blocked_watches(),
        }
    }
}

/// What closing the last window does.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LastWindow {
    /// Nothing is meant to be kept watching: Flint quits, as before.
    Quit,
    /// Some clusters are: Flint runs on with no window, so what blocks them stays in sight in the
    /// menu bar.
    KeepRunning(Kept),
}

/// What closing the last window does with `kept` clusters meant to be kept watching. `reachable`
/// says whether a window can be brought back: with no way back (no Dock, and no socket for a
/// second launch to reach), Flint quits rather than run on where nobody can stop it.
pub fn after_last_window(kept: Kept, reachable: bool) -> LastWindow {
    if kept == Kept::default() || !reachable {
        LastWindow::Quit
    } else {
        LastWindow::KeepRunning(kept)
    }
}

/// The notice posted the first time Flint runs on with no window.
pub fn notice(kept: Kept) -> Notification {
    let clusters = |count| match count {
        1 => "1 cluster".to_owned(),
        n => format!("{n} clusters"),
    };
    let body = match kept.watching {
        0 => format!(
            "Monitoring is blocked for {}. Open Flint to see why, or quit from the menu to stop.",
            clusters(kept.blocked)
        ),
        watching => format!(
            "Flint is still watching {} in the background. Quit from the menu to stop.",
            clusters(watching)
        ),
    };
    Notification {
        title: "Flint is still running".to_owned(),
        body,
        cluster: Arc::from(""),
        tag: NOTICE_TAG.to_owned(),
    }
}

/// Opens a main window: [`install`]'s caller knows how.
type Opener = Rc<dyn Fn(&mut App)>;

/// The app's running-without-a-window state.
pub struct Background {
    model: Entity<ClustersModel>,
    sender: Arc<dyn NotificationSender>,
    open: Opener,
    /// The notice's text, once posted in this run: it is not posted again.
    posted: Option<String>,
    /// The app is quitting: windows closing on the way out post nothing.
    quitting: bool,
    /// A window can be brought back with none open ([`after_last_window`]).
    reachable: bool,
    /// What the OS answered for the notice, once it did.
    #[cfg_attr(not(any(test, feature = "automation")), allow(dead_code))]
    delivery: Option<Result<(), DeliveryError>>,
}

impl Global for Background {}

/// Makes closing the last window quit only while nothing is meant to be kept watching. `open` opens a main
/// window, for [`show_window`]. `relaunch_reaches` says whether launching Flint again reaches
/// this app ([`super::single_instance`]); on macOS the Dock icon always does.
pub fn install(
    model: Entity<ClustersModel>,
    sender: Arc<dyn NotificationSender>,
    open: impl Fn(&mut App) + 'static,
    relaunch_reaches: bool,
    cx: &mut App,
) {
    cx.set_global(Background {
        model,
        sender,
        open: Rc::new(open),
        posted: None,
        quitting: false,
        reachable: relaunch_reaches || cfg!(target_os = "macos"),
        delivery: None,
    });
    cx.on_window_closed(|cx, _| {
        let quitting = cx.try_global::<Background>().is_some_and(|bg| bg.quitting);
        if cx.windows().is_empty() && !quitting {
            last_window_closed(cx);
        }
    })
    .detach();
    cx.on_app_quit(|cx| {
        if cx.has_global::<Background>() {
            cx.global_mut::<Background>().quitting = true;
        }
        async {}
    })
    .detach();
}

/// How many clusters are kept watching now. None before [`install`].
pub fn watching(cx: &App) -> usize {
    cx.try_global::<Background>().map_or(0, |bg| {
        kept_watching(&bg.model.read(cx).keep_watching_views())
    })
}

fn last_window_closed(cx: &mut App) {
    let reachable = cx.try_global::<Background>().is_some_and(|bg| bg.reachable);
    let kept = cx
        .try_global::<Background>()
        .map_or_else(Kept::default, |bg| Kept::of(bg.model.read(cx)));
    match after_last_window(kept, reachable) {
        LastWindow::Quit => super::closing::quit_now(cx),
        LastWindow::KeepRunning(kept) => {
            tracing::info!(
                watching = kept.watching,
                blocked = kept.blocked,
                "the last window closed: running on for kept watches"
            );
            release_foreground(cx);
            post_notice(kept, cx);
        }
    }
}

/// Whether `view` keeps its cluster watching ([`kept_watching`]).
fn keeps(view: Option<&KeepWatchView>) -> bool {
    view.is_some_and(|view| matches!(view.status, KeepWatching::Watching | KeepWatching::Paused))
}

/// Ends what only the window was holding: the running set, and the selected cluster when it has
/// no watch or an explicit Off. With no window nobody is looking at them, and only the
/// clusters chosen to be kept watching should still be read (UP-91).
fn release_foreground(cx: &mut App) {
    let Some(model) = cx.try_global::<Background>().map(|bg| bg.model.clone()) else {
        return;
    };
    model.update(cx, |model, _| {
        // Members kept watching go on as kept watches; the others stop.
        drop(model.core().admit_running_set(Vec::new()));
        let active = model.active_cluster().map(|c| c.info.name.clone());
        if let Some(active) = active
            && released_on_close(model.keep_watching(&active))
        {
            model.disconnect(active);
        }
    });
}

/// Whether closing the last window disconnects the selected cluster with keep-watching `view`.
/// Disconnect preserves an explicit Off for this session. Keep pending sign-ins and paused
/// watches intact because disconnecting those can revoke an active choice.
pub fn released_on_close(view: Option<&KeepWatchView>) -> bool {
    view.is_none_or(|view| view.status == KeepWatching::Off)
}

/// Posts the notice, once per run.
fn post_notice(kept: Kept, cx: &mut App) {
    let Some(bg) = cx.try_global::<Background>() else {
        return;
    };
    if bg.posted.is_some() {
        return;
    }
    let sender = bg.sender.clone();
    let notice = notice(kept);
    cx.global_mut::<Background>().posted = Some(notice.body.clone());
    // Sending may block briefly: off the UI thread.
    let sent = cx.background_spawn(async move { sender.send(&notice) });
    cx.spawn(async move |cx| {
        let answer = sent.await;
        if let Err(e) = &answer {
            tracing::warn!("the running-in-the-background notice: {}", e.message());
        }
        cx.update(|cx| {
            if cx.has_global::<Background>() {
                cx.global_mut::<Background>().delivery = Some(answer);
            }
        });
    })
    .detach();
}

/// Brings a window forward: the first one, or a new main window while none is open.
pub fn show_window(cx: &mut App) {
    shows_window(cx);
}

/// [`show_window`], and whether a window is open after it.
pub fn shows_window(cx: &mut App) -> bool {
    if let Some(window) = cx.windows().first().copied() {
        let _ = window.update(cx, |_, window, _| window.activate_window());
    } else if let Some(open) = cx.try_global::<Background>().map(|bg| bg.open.clone()) {
        open(cx);
    }
    cx.activate(true);
    !cx.windows().is_empty()
}

/// What the automation channel reports, with or without a window.
#[cfg(any(test, feature = "automation"))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct BackgroundState {
    /// How many windows are open.
    pub windows: usize,
    /// How many clusters are kept watching ([`kept_watching`]).
    pub watching: usize,
    /// The notice's text, once posted.
    pub notice: Option<String>,
    /// What the OS answered for it: `none` (not yet), `accepted`, `not_permitted`,
    /// `needs_app_bundle`, `unknown` or `failed`.
    pub delivery: &'static str,
}

#[cfg(any(test, feature = "automation"))]
pub fn view_state(cx: &App) -> BackgroundState {
    let bg = cx.try_global::<Background>();
    BackgroundState {
        windows: cx.windows().len(),
        watching: watching(cx),
        notice: bg.and_then(|bg| bg.posted.clone()),
        delivery: match bg.and_then(|bg| bg.delivery.as_ref()) {
            None => "none",
            Some(Ok(())) => "accepted",
            Some(Err(DeliveryError::NotPermitted)) => "not_permitted",
            Some(Err(DeliveryError::NeedsAppBundle)) => "needs_app_bundle",
            Some(Err(DeliveryError::Unanswered)) => "unknown",
            Some(Err(DeliveryError::Failed(_))) => "failed",
        },
    }
}
