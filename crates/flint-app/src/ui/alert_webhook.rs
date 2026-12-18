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
    cx.spawn(async move |cx| {
        while changes.recv().await.is_ok() {
            cx.update(|cx| cx.refresh_windows());
        }
    })
    .detach();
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
/// sender only queues.
pub fn forward<'a>(events: impl IntoIterator<Item = &'a AlertEvent>, at: Timestamp, cx: &App) {
    let Some(hooks) = cx.try_global::<AlertWebhooks>() else {
        return;
    };
    let Some(sender) = &hooks.sender else {
        return;
    };
    if !hooks.destinations.iter().any(Destination::may_send) {
        return;
    }
    for event in events {
        sender.send(&hooks.destinations, &Payload::of(event, at));
    }
}

/// Adds `destination`, which carries consent for its URL, and saves. Refused for a URL already
/// added, beyond [`alert_webhook::MAX_DESTINATIONS`], or while the file can't be read.
pub fn add(destination: Destination, cx: &mut App) -> Result<(), String> {
    let hooks = cx.global_mut::<AlertWebhooks>();
    if hooks.unreadable {
        return Err("The saved webhooks can't be read: fix or remove the file first.".into());
    }
    if !destination.may_send() {
        return Err("Consent is needed for this URL.".into());
    }
    if hooks.destinations.iter().any(|d| d.url == destination.url) {
        return Err("This URL is already added.".into());
    }
    if hooks.destinations.len() >= alert_webhook::MAX_DESTINATIONS {
        return Err(format!(
            "At most {} webhooks: remove one first.",
            alert_webhook::MAX_DESTINATIONS
        ));
    }
    let mut next = hooks.destinations.clone();
    next.push(destination);
    save(hooks, next)
}

/// Removes the destination at `index`, withdrawing its consent, if it still holds `url`.
pub fn remove(index: usize, url: &str, cx: &mut App) -> Result<(), String> {
    let hooks = cx.global_mut::<AlertWebhooks>();
    if hooks.destinations.get(index).is_none_or(|d| d.url != url) {
        return Err("The webhooks changed: look again.".into());
    }
    let mut next = hooks.destinations.clone();
    next.remove(index);
    save(hooks, next)?;
    if let Some(sender) = &hooks.sender {
        sender.forget(url);
    }
    Ok(())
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

fn save(hooks: &mut AlertWebhooks, next: Vec<Destination>) -> Result<(), String> {
    if let Some(dir) = &hooks.dir
        && let Err(why) = alert_webhook::save(dir, &next)
    {
        hooks.error = Some(why.clone());
        return Err(why);
    }
    hooks.destinations = next;
    hooks.error = None;
    Ok(())
}
