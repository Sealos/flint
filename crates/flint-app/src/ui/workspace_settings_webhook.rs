//! The workspace's side of the Alert webhook section of Settings
//! ([`super::super::settings_webhook`]): its actions, the URL field, and Add, which asks for
//! consent first and saves the webhook only once its button is pressed.
//!
//! Consent holds for the kind and URL it was asked over: if the field changed before it was
//! answered, nothing is added and the section says so.

// module-tests: settings_webhook_tests.rs

use flint_core::alert_webhook::{Destination, Preset, check_url, shown_url};
use gpui_kit::component::input::InputEvent;
use gpui_kit::*;
use jiff::Timestamp;

use super::super::alert_webhook;
use super::super::confirm::{self, DialogText};
use super::super::registry::{Bind, Guards};
use super::super::settings_view::Stop;
use super::super::settings_webhook::{
    AddWebhook, CONSENT_OK, CONSENT_TITLE, EditWebhookPreset, EditWebhookUrl, RemoveWebhook,
    SendTestWebhook, WebhookStop, consent_text, new_input,
};
use super::Workspace;

/// What the section says when the field changed during the consent question.
pub const CONSENT_STALE: &str = "The URL changed while you were answering: nothing was added.";

impl Workspace {
    pub(super) fn webhook_guards(guards: Guards<Self>) -> Guards<Self> {
        fn open(ws: &Workspace, _: &App) -> bool {
            ws.settings_page.open
        }
        guards
            .when::<EditWebhookPreset>(open)
            .when::<EditWebhookUrl>(open)
            .when::<AddWebhook>(open)
            .when::<RemoveWebhook>(open)
            .when::<SendTestWebhook>(open)
    }

    pub(super) fn bind_webhook_actions<B: Bind<Self>>(bind: B) -> B {
        bind.bind::<EditWebhookPreset>(|ws, action, _, cx| {
            ws.settings_page.webhook.preset = action.preset;
            cx.notify();
        })
        .bind::<EditWebhookUrl>(|ws, action, window, cx| {
            ws.set_webhook_url(action.url.clone(), window, cx)
        })
        .bind::<AddWebhook>(|ws, _, window, cx| ws.ask_add_webhook(window, cx))
        .bind::<RemoveWebhook>(|ws, action, _, cx| ws.remove_webhook(action.index, cx))
        .bind::<SendTestWebhook>(|ws, action, _, cx| ws.send_test_webhook(action.index, cx))
    }

    /// Makes the URL field, the first time Settings opens in this window.
    pub(super) fn ensure_webhook_input(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        // Read the file again: it may have been fixed, or changed by another Flint.
        let reading = alert_webhook::reload(cx);
        cx.spawn(async move |this, cx| {
            reading.await;
            let _ = this.update(cx, |_, cx| cx.notify());
        })
        .detach();
        if self.settings_page.webhook.input.is_some() {
            return;
        }
        let input = new_input(self.settings_page.webhook.preset, window, cx);
        let subscription = cx.subscribe_in(
            &input,
            window,
            |ws: &mut Workspace, _, event, window, cx| match event {
                InputEvent::Focus => {
                    if ws.settings_page.open {
                        ws.settings_page.cursor = Some(Stop::Webhook(WebhookStop::Url));
                        cx.notify();
                    }
                }
                InputEvent::PressEnter { .. } => window.focus(&ws.settings_page.focus, cx),
                _ => {}
            },
        );
        self.settings_page.webhook.input = Some((input, subscription));
    }

    /// Drops the URL field and the last note as Settings closes: a secret URL typed and not
    /// added, or unmasked, is gone, and the field starts empty and masked when Settings opens.
    pub(super) fn discard_webhook_field(&mut self) {
        let webhook = &mut self.settings_page.webhook;
        webhook.input = None;
        webhook.note = None;
    }

    /// The text in the URL field, for tests.
    #[cfg(test)]
    pub(in crate::ui) fn webhook_field_text(&self, cx: &App) -> String {
        self.webhook_url(cx)
    }

    /// The text in the URL field, trimmed.
    fn webhook_url(&self, cx: &App) -> String {
        self.settings_page
            .webhook
            .input()
            .map(|input| input.read(cx).value().trim().to_owned())
            .unwrap_or_default()
    }

    /// Sets the URL field, as typing would: the palette's and automation's way in.
    fn set_webhook_url(&mut self, url: String, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(input) = self.settings_page.webhook.input().cloned() {
            input.update(cx, |state, cx| state.set_value(url, window, cx));
        }
        cx.notify();
    }

    /// Enter or Space on a control of the section.
    pub(super) fn activate_webhook_stop(
        &mut self,
        stop: WebhookStop,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match stop {
            WebhookStop::Preset(preset) => {
                self.settings_page.webhook.preset = preset;
                cx.notify();
            }
            WebhookStop::Url => self.focus_settings_stop(window, cx),
            WebhookStop::Add => self.ask_add_webhook(window, cx),
            WebhookStop::Test(index) => self.send_test_webhook(index, cx),
            WebhookStop::Remove(index) => self.remove_webhook(index, cx),
        }
    }

    /// Asks for consent to send to the URL typed, naming its host and what is sent. Only the
    /// dialog's button adds it; Enter cancels.
    fn ask_add_webhook(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let preset = self.settings_page.webhook.preset;
        let url = self.webhook_url(cx);
        if let Err(why) = check_url(&url) {
            self.settings_page.webhook.note = Some(why);
            cx.notify();
            return;
        }
        if confirm::any_open(window, cx) {
            return;
        }
        let text = DialogText {
            title: CONSENT_TITLE.into(),
            text: consent_text(preset, &url),
            ok: CONSENT_OK.into(),
            cancel: "Cancel".into(),
            id: "settings-webhook-consent",
            // Consent is given only by its button.
            default_cancel: true,
        };
        let workspace = cx.weak_entity();
        confirm::open(window, cx, text, move |window, cx| {
            let url = url.clone();
            let _ = workspace.update(cx, |ws, cx| {
                ws.add_webhook_consented(preset, url, window, cx)
            });
        });
    }

    /// Adds `url` as `preset`, consent given now, unless the field changed meanwhile.
    pub(in crate::ui) fn add_webhook_consented(
        &mut self,
        preset: Preset,
        url: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.settings_page.webhook.preset != preset || self.webhook_url(cx) != url {
            self.settings_page.webhook.note = Some(CONSENT_STALE.into());
            cx.notify();
            return;
        }
        let destination = match Destination::consented(preset, &url, Timestamp::now()) {
            Ok(destination) => destination,
            Err(why) => {
                self.settings_page.webhook.note = Some(format!("Not added: {why}"));
                cx.notify();
                return;
            }
        };
        // The field is cleared at once: the URL is on its way to the file.
        self.set_webhook_url(String::new(), window, cx);
        self.settings_page.webhook.note = Some("Adding…".into());
        let saving = alert_webhook::add(destination, cx);
        cx.spawn(async move |this, cx| {
            let added = saving.await;
            let _ = this.update(cx, |ws, cx| {
                ws.settings_page.webhook.note = Some(match added {
                    Ok(()) => format!("Added {}: alerts go there from now on.", shown_url(&url)),
                    Err(why) => format!("Not added: {why} Type the URL again to retry."),
                });
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    fn remove_webhook(&mut self, index: usize, cx: &mut Context<Self>) {
        let Some(url) = alert_webhook::destinations(cx)
            .get(index)
            .map(|d| d.url.clone())
        else {
            return;
        };
        let saving = alert_webhook::remove(index, &url, cx);
        cx.spawn(async move |this, cx| {
            let removed = saving.await;
            let _ = this.update(cx, |ws, cx| {
                ws.settings_page.webhook.note = Some(match removed {
                    Ok(()) => format!(
                        "Removed {}: nothing is sent there any more.",
                        shown_url(&url)
                    ),
                    Err(why) => format!(
                        "Withdrawn here, but not removed from the file: {why} This Flint sends \
                         nothing more to {}; another Flint window or a restart would, until it is \
                         removed from alert-webhooks.toml.",
                        shown_url(&url)
                    ),
                });
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    fn send_test_webhook(&mut self, index: usize, cx: &mut Context<Self>) {
        // The row shown when it was chosen: a test never goes to another webhook.
        let Some(url) = alert_webhook::destinations(cx)
            .get(index)
            .map(|d| d.url.clone())
        else {
            return;
        };
        let sending = alert_webhook::send_test(index, &url, cx);
        cx.spawn(async move |this, cx| {
            let sent = sending.await;
            let _ = this.update(cx, |ws, cx| {
                ws.settings_page.webhook.note =
                    sent.err().map(|why| format!("No test sent: {why}"));
                cx.notify();
            });
        })
        .detach();
    }
}
