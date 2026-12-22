//! The app's alert webhooks (#1303): the destinations saved in the config directory, the sender,
//! and [`forward`], which the alert center calls with each pass's alerts.
//!
//! Off by default: with no destination saved, nothing is sent. A destination is only ever added
//! with consent for its exact URL ([`add`], after Settings asked), and [`remove`] withdraws it.
//! Alerts follow the notification settings: the alert center forwards only the alerts it would
//! post as desktop notifications, so a cluster with notifications off sends nothing here either,
//! though its incidents are still recorded.
//!
//! Settings shows this through [`super::settings_webhook`].

// module-tests: alert_webhook_tests.rs

use std::collections::HashSet;
use std::path::PathBuf;

use flint_core::alert_webhook::{self, DeliveryStatus, Destination, Payload, WebhookSender};
use flint_core::alerts::AlertEvent;
use gpui_kit::*;
use jiff::Timestamp;

/// What the app holds of its webhooks.
pub struct AlertWebhooks {
    /// Where they are saved; `None` keeps them for this run only.
    dir: Option<PathBuf>,
    destinations: Vec<Destination>,
    /// Why the saved file could not be read or written. While it could not be read, nothing is
    /// added over it, so a file Flint can't parse is never overwritten.
    pub error: Option<String>,
    unreadable: bool,
    sender: Option<WebhookSender>,
    /// URLs whose consent was withdrawn here this run. They are never taken from the file again,
    /// even when the file still names them because the removal could not be saved, until they
    /// are added again.
    withdrawn: HashSet<String>,
    /// Withdrawn URLs the file still names, as last read: a restart or another Flint would send
    /// there, so Settings warns until the file no longer does.
    lingering: Vec<String>,
    /// Counts the changes made here, so a read that started before one is not taken over it.
    changes: u64,
}

impl Global for AlertWebhooks {}

/// Loads the saved destinations and starts the sender. Repaints windows when a delivery settles.
pub fn install(cx: &mut App) {
    let dir = cx
        .try_global::<super::workspace::SettingsDir>()
        .map(|dir| dir.0.clone());
    install_in(dir, cx);
}

/// [`install`], saving in `dir`.
pub(in crate::ui) fn install_in(dir: Option<PathBuf>, cx: &mut App) {
    let (destinations, error) = match dir.as_deref().map(alert_webhook::load) {
        Some(Ok(destinations)) => (destinations, None),
        Some(Err(why)) => (Vec::new(), Some(why)),
        None => (Vec::new(), None),
    };
    let (changed, changes) = async_channel::bounded::<()>(1);
    let sender = match WebhookSender::start(dir.clone(), move || {
        let _ = changed.try_send(());
    }) {
        Ok(sender) => Some(sender),
        Err(e) => {
            tracing::warn!(error = %e, "alert webhooks cannot start");
            None
        }
    };
    // The test scheduler refuses a wake from another thread: view tests read the status
    // themselves.
    #[cfg(not(test))]
    cx.spawn(async move |cx| {
        while changes.recv().await.is_ok() {
            cx.update(|cx| cx.refresh_windows());
        }
    })
    .detach();
    #[cfg(test)]
    drop(changes);
    cx.set_global(AlertWebhooks {
        dir,
        destinations,
        unreadable: error.is_some(),
        error,
        sender,
        withdrawn: HashSet::new(),
        lingering: Vec::new(),
        changes: 0,
    });
}

/// The saved destinations.
pub fn destinations(cx: &App) -> &[Destination] {
    cx.try_global::<AlertWebhooks>()
        .map_or(&[], |hooks| &hooks.destinations)
}

/// Why the saved destinations could not be read or written, if so.
pub fn error(cx: &App) -> Option<&str> {
    cx.try_global::<AlertWebhooks>()?.error.as_deref()
}

/// Whether the saved file could not be read, so nothing may be added over it. See [`paused`].
pub fn unreadable(cx: &App) -> bool {
    cx.try_global::<AlertWebhooks>()
        .is_some_and(|hooks| hooks.unreadable)
}

/// Why nothing is sent to any webhook now, if the saved file cannot be read. What was loaded
/// before stays listed, so this goes before any other state.
pub fn paused(cx: &App) -> Option<String> {
    let hooks = cx.try_global::<AlertWebhooks>()?;
    hooks.unreadable.then(|| {
        let why = hooks.error.as_deref().unwrap_or("could not read it");
        format!(
            "{} cannot be read, so nothing is sent. Flint {}.",
            alert_webhook::STORE_FILE,
            why.trim_end_matches('.')
        )
    })
}

/// The last delivery to `destination` this run.
pub fn status(destination: &Destination, cx: &App) -> Option<DeliveryStatus> {
    cx.try_global::<AlertWebhooks>()?
        .sender
        .as_ref()?
        .status(&destination.url)
}

/// The withdrawn URLs the saved file still names, shown only to their host.
pub fn lingering(cx: &App) -> Vec<String> {
    cx.try_global::<AlertWebhooks>()
        .map_or_else(Vec::new, |hooks| {
            hooks
                .lingering
                .iter()
                .map(|url| alert_webhook::shown_url(url))
                .collect()
        })
}

/// Sends each of `events`, raised `at`, to every destination with consent. Never blocks: the
/// saved file is read again off the UI thread first, so a webhook another Flint removed is not
/// sent to and a file that can't be read sends nothing; the sender only queues.
pub fn forward(events: &[AlertEvent], at: Timestamp, cx: &mut App) {
    if events.is_empty() || !cx.has_global::<AlertWebhooks>() {
        return;
    }
    let payloads: Vec<Payload> = events.iter().map(|event| Payload::of(event, at)).collect();
    let reading = reload(cx);
    cx.spawn(async move |cx| {
        reading.await;
        cx.update(|cx| {
            let hooks = cx.global::<AlertWebhooks>();
            let Some(sender) = &hooks.sender else {
                return;
            };
            if hooks.unreadable || !hooks.destinations.iter().any(Destination::may_send) {
                return;
            }
            for payload in &payloads {
                sender.send(&hooks.destinations, payload);
            }
        });
    })
    .detach();
}

/// Reads the saved file again off the UI thread and takes it, unless a change was made here
/// meanwhile. Withdrawn URLs it still names are removed from it again. Settings calls this on
/// opening, so a file fixed since it could not be read is picked up.
pub fn reload(cx: &mut App) -> Task<()> {
    let Some(hooks) = cx.try_global::<AlertWebhooks>() else {
        return Task::ready(());
    };
    let Some(dir) = hooks.dir.clone() else {
        return Task::ready(());
    };
    let since = hooks.changes;
    let reading = cx.background_spawn(async move { alert_webhook::load(&dir) });
    cx.spawn(async move |cx| {
        let read = reading.await;
        let retry = cx.update(|cx| {
            let hooks = cx.global_mut::<AlertWebhooks>();
            let was_unreadable = hooks.unreadable;
            if hooks.changes == since {
                adopt(hooks, read);
            }
            let changed = hooks.unreadable != was_unreadable;
            let lingering = hooks.lingering.clone();
            // Said on screens that follow no webhook change: Alerts and its menu.
            if changed {
                cx.refresh_windows();
            }
            lingering
        });
        if !retry.is_empty() {
            let cleaning = cx.update(|cx| {
                change(
                    cx,
                    move |list| {
                        list.retain(|d| !retry.contains(&d.url));
                        Ok(())
                    },
                    |_| {},
                )
            });
            // Not cleaned: the warning stays, and the next read tries again.
            let _ = cleaning.await;
        }
    })
}

/// Reads the saved file again, if there is one, on this thread.
fn refresh(hooks: &mut AlertWebhooks) {
    if let Some(dir) = hooks.dir.clone() {
        adopt(hooks, alert_webhook::load(&dir));
    }
}

/// Takes what the file holds, less what was withdrawn here: a webhook no longer in it has its
/// consent withdrawn here too.
fn adopt(hooks: &mut AlertWebhooks, read: Result<Vec<Destination>, String>) {
    match read {
        Ok(mut destinations) => {
            hooks.lingering = (destinations.iter())
                .filter(|d| hooks.withdrawn.contains(&d.url))
                .map(|d| d.url.clone())
                .collect();
            destinations.retain(|d| !hooks.withdrawn.contains(&d.url));
            if let Some(sender) = &hooks.sender {
                for gone in (hooks.destinations.iter())
                    .filter(|old| !destinations.iter().any(|new| new.url == old.url))
                {
                    sender.revoke(&gone.url);
                }
            }
            hooks.destinations = destinations;
            hooks.unreadable = false;
            hooks.error = None;
        }
        Err(why) => {
            hooks.unreadable = true;
            hooks.error = Some(why);
        }
    }
}

/// Adds `destination`, which carries consent for its URL, and saves, off the UI thread. Refused
/// for a URL already added, beyond [`alert_webhook::MAX_DESTINATIONS`], or while the file can't
/// be read.
pub fn add(destination: Destination, cx: &mut App) -> Task<Result<(), String>> {
    if !destination.may_send() {
        return Task::ready(Err("Consent is needed for this URL.".into()));
    }
    let url = destination.url.clone();
    // Withdrawn here but still in a file that could not be written then: consent is given again,
    // so the entry there is replaced.
    let replaces = cx
        .try_global::<AlertWebhooks>()
        .is_some_and(|hooks| hooks.withdrawn.contains(&url));
    change(
        cx,
        move |list| {
            if replaces {
                list.retain(|d| d.url != destination.url);
            }
            if list.iter().any(|d| d.url == destination.url) {
                return Err("This URL is already added.".into());
            }
            if list.len() >= alert_webhook::MAX_DESTINATIONS {
                return Err(format!(
                    "At most {} webhooks: remove one first.",
                    alert_webhook::MAX_DESTINATIONS
                ));
            }
            list.push(destination);
            Ok(())
        },
        // Consent is given again: it may be sent to once more.
        move |hooks| {
            hooks.withdrawn.remove(&url);
        },
    )
}

/// Removes the destination at `index`, withdrawing its consent, if it still holds `url`. Withdrawn
/// here at once, and for the rest of this run even if the file can't be written; removed from the
/// file off the UI thread, wherever it stands there now.
pub fn remove(index: usize, url: &str, cx: &mut App) -> Task<Result<(), String>> {
    let hooks = cx.global_mut::<AlertWebhooks>();
    if hooks.destinations.get(index).is_none_or(|d| d.url != url) {
        return Task::ready(Err("The webhooks changed: look again.".into()));
    }
    hooks.withdrawn.insert(url.to_owned());
    hooks.changes += 1;
    // Still in the file until the removal is saved.
    hooks.lingering.push(url.to_owned());
    hooks.destinations.retain(|d| d.url != url);
    if let Some(sender) = &hooks.sender {
        sender.revoke(url);
    }
    let url = url.to_owned();
    change(
        cx,
        move |list| {
            list.retain(|d| d.url != url);
            Ok(())
        },
        |_| {},
    )
}

/// Sends a test message to the destination at `index`, if it still holds `url`, once the saved
/// file was read again; why not, if it can't be queued.
pub fn send_test(index: usize, url: &str, cx: &mut App) -> Task<Result<(), String>> {
    if !cx.has_global::<AlertWebhooks>() {
        return Task::ready(Err("Webhooks are not set up.".into()));
    }
    let reading = reload(cx);
    let url = url.to_owned();
    cx.spawn(async move |cx| {
        reading.await;
        cx.update(|cx| {
            let hooks = cx.global::<AlertWebhooks>();
            if hooks.unreadable {
                return Err("the saved webhooks can't be read.".into());
            }
            let Some(destination) = hooks.destinations.get(index).filter(|d| d.url == url) else {
                return Err("the webhooks changed: look again.".into());
            };
            if !destination.may_send() {
                return Err("this webhook has no consent for its exact URL.".into());
            }
            let Some(sender) = &hooks.sender else {
                return Err("Flint could not start sending to webhooks.".into());
            };
            match sender.send(
                std::slice::from_ref(destination),
                &Payload::test(Timestamp::now()),
            ) {
                1 => Ok(()),
                _ => Err("too many alerts are waiting to be sent; try again shortly.".into()),
            }
        })
    })
}

/// Applies `change` to the saved list under the save lock, off the UI thread, then runs `then`
/// and takes the result. Without a directory the list is changed in memory.
fn change(
    cx: &mut App,
    change: impl FnOnce(&mut Vec<Destination>) -> Result<(), String> + Send + 'static,
    then: impl FnOnce(&mut AlertWebhooks) + 'static,
) -> Task<Result<(), String>> {
    let hooks = cx.global_mut::<AlertWebhooks>();
    let Some(dir) = hooks.dir.clone() else {
        let mut next = hooks.destinations.clone();
        if let Err(why) = change(&mut next) {
            return Task::ready(Err(why));
        }
        then(hooks);
        hooks.destinations = next;
        return Task::ready(Ok(()));
    };
    if hooks.unreadable {
        // Read again: it may have been fixed.
        refresh(hooks);
        if hooks.unreadable {
            return Task::ready(Err(
                "The saved webhooks can't be read: fix or remove the file first.".into(),
            ));
        }
    }
    let saving = cx.background_spawn(async move {
        let mut refused = None;
        let saved = alert_webhook::update(&dir, |list| {
            change(list).inspect_err(|why| refused = Some(why.clone()))
        });
        saved.map_err(|why| match refused {
            Some(refused) => (true, refused),
            None => (false, why),
        })
    });
    cx.spawn(async move |cx| {
        let saved = saving.await;
        cx.update(|cx| {
            let hooks = cx.global_mut::<AlertWebhooks>();
            match saved {
                Ok(destinations) => {
                    hooks.changes += 1;
                    then(hooks);
                    adopt(hooks, Ok(destinations));
                    Ok(())
                }
                Err((true, why)) => Err(why),
                Err((false, why)) => {
                    // It may be the file that can't be read any more.
                    refresh(hooks);
                    if !hooks.unreadable {
                        hooks.error = Some(why.clone());
                    }
                    Err(why)
                }
            }
        })
    })
}
