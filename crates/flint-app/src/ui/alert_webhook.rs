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
    let sender = match WebhookSender::start(move || {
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

/// Whether the saved file could not be read, so nothing may be added over it.
pub fn unreadable(cx: &App) -> bool {
    cx.try_global::<AlertWebhooks>()
        .is_some_and(|hooks| hooks.unreadable)
}

/// The last delivery to `destination` this run.
pub fn status(destination: &Destination, cx: &App) -> Option<DeliveryStatus> {
    cx.try_global::<AlertWebhooks>()?
        .sender
        .as_ref()?
        .status(&destination.url)
}

/// Sends each of `events`, raised `at`, to every destination with consent. Never blocks: the
/// sender only queues. The saved file is read again first, so a webhook another Flint removed is
/// not sent to; a file that can't be read sends nothing.
pub fn forward(events: &[AlertEvent], at: Timestamp, cx: &mut App) {
    if events.is_empty() || !cx.has_global::<AlertWebhooks>() {
        return;
    }
    let hooks = cx.global_mut::<AlertWebhooks>();
    if let Some(dir) = hooks.dir.clone() {
        let read = alert_webhook::load(&dir);
        adopt(hooks, read);
    }
    let Some(sender) = &hooks.sender else {
        return;
    };
    if hooks.unreadable || !hooks.destinations.iter().any(Destination::may_send) {
        return;
    }
    for event in events {
        sender.send(&hooks.destinations, &Payload::of(event, at));
    }
}

/// Takes what the file holds: a webhook no longer in it has its consent withdrawn here too.
fn adopt(hooks: &mut AlertWebhooks, read: Result<Vec<Destination>, String>) {
    match read {
        Ok(destinations) => {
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

/// Adds `destination`, which carries consent for its URL, and saves. Refused for a URL already
/// added, beyond [`alert_webhook::MAX_DESTINATIONS`], or while the file can't be read.
pub fn add(destination: Destination, cx: &mut App) -> Result<(), String> {
    if !destination.may_send() {
        return Err("Consent is needed for this URL.".into());
    }
    change(cx, move |list| {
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
    })
}

/// Removes the destination at `index`, withdrawing its consent, if it still holds `url`. It is
/// removed from the file wherever it stands there now.
pub fn remove(index: usize, url: &str, cx: &mut App) -> Result<(), String> {
    let hooks = cx.global_mut::<AlertWebhooks>();
    if hooks.destinations.get(index).is_none_or(|d| d.url != url) {
        return Err("The webhooks changed: look again.".into());
    }
    // Withdrawn at once, even if the file can't be written: nothing more is sent this run.
    if let Some(sender) = &hooks.sender {
        sender.revoke(url);
    }
    let removed = change(cx, |list| {
        list.retain(|d| d.url != url);
        Ok(())
    });
    if removed.is_err() {
        // Not sent to again by this process, though the file still names it.
        cx.global_mut::<AlertWebhooks>()
            .destinations
            .retain(|d| d.url != url);
    }
    removed
}

/// Applies `change` to the saved list under the save lock, and takes the result.
fn change(
    cx: &mut App,
    change: impl FnOnce(&mut Vec<Destination>) -> Result<(), String>,
) -> Result<(), String> {
    let hooks = cx.global_mut::<AlertWebhooks>();
    let Some(dir) = hooks.dir.clone() else {
        let mut next = hooks.destinations.clone();
        change(&mut next)?;
        hooks.destinations = next;
        return Ok(());
    };
    if hooks.unreadable {
        // Read again: it may have been fixed.
        adopt(hooks, alert_webhook::load(&dir));
        if hooks.unreadable {
            return Err("The saved webhooks can't be read: fix or remove the file first.".into());
        }
    }
    let mut refused = None;
    let saved = alert_webhook::update(&dir, |list| {
        change(list).inspect_err(|why| refused = Some(why.clone()))
    });
    match saved {
        Ok(destinations) => {
            adopt(hooks, Ok(destinations));
            Ok(())
        }
        Err(_) if let Some(why) = refused => Err(why),
        Err(why) => {
            hooks.error = Some(why.clone());
            Err(why)
        }
    }
}

/// Sends the test message to the destination at `index`, if it has consent.
pub fn send_test(index: usize, cx: &App) -> bool {
    let Some(hooks) = cx.try_global::<AlertWebhooks>() else {
        return false;
    };
    let (Some(sender), Some(destination)) = (&hooks.sender, hooks.destinations.get(index)) else {
        return false;
    };
    sender.send(
        std::slice::from_ref(destination),
        &Payload::test(Timestamp::now()),
    ) == 1
}
