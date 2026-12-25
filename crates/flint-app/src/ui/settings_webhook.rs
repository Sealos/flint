//! The Alert webhook section of the Settings view (#1303): send alerts to a webhook, Slack or
//! ntfy, off by default.
//!
//! Like the proxy, a webhook is not part of the Settings draft. Add… asks for consent first,
//! naming the destination's host and saying exactly what is sent ([`consent_text`]); only its
//! button gives consent, Enter cancels. Each destination shows when consent was given, the last
//! delivery, Send test and Remove, which withdraws the consent.
//!
//! A webhook URL is a secret: the field masks it, and once added only its scheme and host are
//! shown ([`flint_core::alert_webhook::shown_url`]).
//!
//! The section is self-contained: its workspace side is `workspace_settings_webhook.rs`.

// module-tests: settings_webhook_tests.rs

use flint_core::alert_webhook::{DeliveryStatus, Destination, Preset, WHAT_IS_SENT, shown_url};
use gpui_kit::base::TestSupportExt as _;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::input::{Input, InputState};
use gpui_kit::component::{
    Disableable as _, Selectable as _, Sizable as _, StyledExt as _, Theme, h_flex, v_flex,
};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use serde::Deserialize;

use super::alert_webhook;
use super::registry;
use super::settings_field::field_frame;
use super::settings_view::{SettingsPage, Stop, group, ring};

/// Choose the kind of webhook being added in Settings' Alert webhook section.
#[derive(Debug, Clone, Default, PartialEq, Deserialize, Action)]
#[action(namespace = settings, no_json)]
#[serde(deny_unknown_fields)]
pub struct EditWebhookPreset {
    pub preset: Preset,
}

/// Set the URL of the webhook being added. Added only by `AddWebhook`, after consent.
#[derive(Clone, Default, PartialEq, Deserialize, Action)]
#[action(namespace = settings, no_json)]
#[serde(deny_unknown_fields)]
pub struct EditWebhookUrl {
    pub url: String,
}

/// The URL is a secret: never printed.
impl std::fmt::Debug for EditWebhookUrl {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("EditWebhookUrl").finish_non_exhaustive()
    }
}

/// Remove the webhook at `index`, withdrawing consent to send to it.
#[derive(Debug, Clone, Default, PartialEq, Deserialize, Action)]
#[action(namespace = settings, no_json)]
#[serde(deny_unknown_fields)]
pub struct RemoveWebhook {
    pub index: usize,
}

/// Send a test message to the webhook at `index`.
#[derive(Debug, Clone, Default, PartialEq, Deserialize, Action)]
#[action(namespace = settings, no_json)]
#[serde(deny_unknown_fields)]
pub struct SendTestWebhook {
    pub index: usize,
}

actions!(
    settings,
    [
        /// Add the webhook typed in Settings' Alert webhook section: asks for consent first.
        AddWebhook
    ]
);

/// A control of the section.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum WebhookStop {
    Preset(Preset),
    Url,
    Add,
    Test(usize),
    Remove(usize),
}

impl WebhookStop {
    pub fn id(self) -> SharedString {
        match self {
            WebhookStop::Preset(Preset::Generic) => "settings-webhook-preset-generic".into(),
            WebhookStop::Preset(Preset::Slack) => "settings-webhook-preset-slack".into(),
            WebhookStop::Preset(Preset::Ntfy) => "settings-webhook-preset-ntfy".into(),
            WebhookStop::Url => "settings-webhook-url".into(),
            WebhookStop::Add => "settings-webhook-add".into(),
            WebhookStop::Test(index) => format!("settings-webhook-test-{index}").into(),
            WebhookStop::Remove(index) => format!("settings-webhook-remove-{index}").into(),
        }
    }

    /// The row of the section's content that holds it ([`body`]).
    pub fn row(self) -> usize {
        match self {
            WebhookStop::Preset(_) | WebhookStop::Url | WebhookStop::Add => 1,
            WebhookStop::Test(index) | WebhookStop::Remove(index) => 2 + index,
        }
    }
}

/// The stops of the section, in Tab order, with `saved` webhooks listed.
pub fn stops(saved: usize) -> Vec<Stop> {
    let mut stops: Vec<Stop> = Preset::ALL
        .into_iter()
        .map(|preset| Stop::Webhook(WebhookStop::Preset(preset)))
        .collect();
    stops.extend([WebhookStop::Url, WebhookStop::Add].map(Stop::Webhook));
    for index in 0..saved {
        stops.extend([WebhookStop::Test(index), WebhookStop::Remove(index)].map(Stop::Webhook));
    }
    stops
}

/// What the Add a webhook group says, where the URL is kept included.
pub const ADD_TEXT: &str = "Slack: an incoming webhook URL. ntfy: a topic URL. Webhook: any https:// URL that takes \
    a JSON POST. http:// only to this machine. Each one asks for consent first. The URL is \
    kept in alert-webhooks.toml beside settings.toml, readable only by you, and never \
    shown or logged past its host. Webhooks connect directly, not through the Network proxy.";

/// The consent dialog's title.
pub const CONSENT_TITLE: &str = "Send alerts to this webhook?";

/// What the consent dialog says for `preset` at `url`: where alerts go and exactly what is sent.
pub fn consent_text(preset: Preset, url: &str) -> String {
    format!(
        "Flint will send alerts from this machine to {} ({}). {WHAT_IS_SENT} Consent is for this \
         exact URL; Remove withdraws it.",
        shown_url(url),
        preset.label(),
    )
}

/// The consent button's text.
pub const CONSENT_OK: &str = "Send Alerts There";

/// What the section holds beside the saved webhooks: the kind and URL being added and the note
/// of the last Add or Remove.
#[derive(Default)]
pub struct WebhookFields {
    pub preset: Preset,
    pub input: Option<(Entity<InputState>, Subscription)>,
    /// Why the last Add or Remove did not go through, or what it did.
    pub note: Option<String>,
}

impl WebhookFields {
    pub fn input(&self) -> Option<&Entity<InputState>> {
        self.input.as_ref().map(|(input, _)| input)
    }

    pub fn focused(&self, window: &Window, cx: &App) -> bool {
        self.input()
            .is_some_and(|input| input.read(cx).focus_handle(cx).is_focused(window))
    }
}

/// Makes the URL input, masked.
pub fn new_input(preset: Preset, window: &mut Window, cx: &mut App) -> Entity<InputState> {
    cx.new(|cx| {
        InputState::new(window, cx)
            .placeholder(preset.example())
            .masked(true)
    })
}

/// When consent was given, as saved.
fn consent_line(destination: &Destination) -> String {
    match &destination.consent {
        Some(consent) if destination.may_send() => format!("Consent given {}", consent.at),
        _ => "Not sent to: no consent for this exact URL. Remove it and add it again.".into(),
    }
}

/// One saved webhook as the section shows it: never its URL beyond scheme and host.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SavedRow {
    pub preset: Preset,
    pub shown: String,
    pub consent: String,
    pub consented: bool,
    pub status: Option<DeliveryStatus>,
}

/// What the section shows of the saved webhooks, read from the app.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct WebhookView {
    pub saved: Vec<SavedRow>,
    pub error: Option<String>,
    /// The file could not be read: nothing can be added over it.
    pub unreadable: bool,
    /// Why nothing is sent now ([`alert_webhook::paused`]).
    pub paused: Option<String>,
    /// Withdrawn here but still named in the file, shown to their host: a restart or another
    /// Flint would send there.
    pub lingering: Vec<String>,
}

impl WebhookView {
    pub fn from_app(cx: &App) -> Self {
        WebhookView {
            saved: alert_webhook::destinations(cx)
                .iter()
                .map(|d| SavedRow {
                    preset: d.preset,
                    shown: d.shown(),
                    consent: consent_line(d),
                    consented: d.may_send(),
                    status: alert_webhook::status(d, cx),
                })
                .collect(),
            error: alert_webhook::error(cx).map(str::to_owned),
            unreadable: alert_webhook::unreadable(cx),
            paused: alert_webhook::paused(cx),
            lingering: alert_webhook::lingering(cx),
        }
    }
}

/// The state line while the file cannot be read, naming what was removed here and may still be in
/// it: another Flint would send there once it can read the file.
fn state_paused(view: &WebhookView) -> String {
    let mut text = format!("Paused: {}", view.paused.as_deref().unwrap_or_default());
    if !view.lingering.is_empty() {
        text.push_str(&format!(
            " Removed here but maybe still in the file: {}.",
            view.lingering.join(", ")
        ));
    }
    text
}

/// The section's rows, in [`WebhookStop::row`] order.
pub fn body(page: &SettingsPage, view: &WebhookView, theme: &Theme) -> Vec<AnyElement> {
    let fields = &page.webhook;
    let saved = &view.saved;
    let mut rows = vec![
        group("What is sent", WHAT_IS_SENT, false, theme)
            .child({
                let on = saved.iter().any(|row| row.consented);
                let danger = view.paused.is_some() || !view.lingering.is_empty();
                let state = match (on, view.lingering.is_empty()) {
                    // First: whatever is listed below, nothing is sent.
                    _ if view.paused.is_some() => state_paused(view),
                    (true, true) => {
                        "On for the webhooks below, for clusters whose notifications are on."
                            .to_owned()
                    }
                    (false, true) => {
                        "Off: no webhook added. Nothing leaves this machine.".to_owned()
                    }
                    (on, false) => format!(
                        "{} Removed here but still in alert-webhooks.toml: {}. This Flint sends \
                         nothing there, but a restart or another Flint window would, until the \
                         file no longer names it. Flint retries the removal; you can also edit the \
                         file.",
                        if on {
                            "On for the webhooks below."
                        } else {
                            "Off here."
                        },
                        view.lingering.join(", ")
                    ),
                };
                div()
                    .id("settings-webhook-state")
                    .text_xs()
                    .when(danger, |el| el.text_color(theme.danger))
                    .aria_label(state.clone())
                    .child(state)
                    .test_support()
            })
            .into_any_element(),
    ];
    let mut add = group("Add a webhook", ADD_TEXT, false, theme).child(h_flex().gap_1().children(
        Preset::ALL.map(|preset| {
            let stop = Stop::Webhook(WebhookStop::Preset(preset));
            ring(
                page,
                stop,
                theme,
                Button::new(stop.id())
                    .small()
                    .label(preset.label())
                    .selected(fields.preset == preset)
                    .on_click(registry::on_click(EditWebhookPreset { preset })),
            )
        }),
    ));
    if let Some(input) = fields.input() {
        add = add.child(field_frame(
            &page.focus,
            px(420.),
            page.cursor == Some(Stop::Webhook(WebhookStop::Url)),
            None,
            "settings-webhook-url-error",
            Input::new(input)
                .id(WebhookStop::Url.id())
                .small()
                .mask_toggle(),
            theme,
        ));
    }
    let full = saved.len() >= flint_core::alert_webhook::MAX_DESTINATIONS;
    add = add
        .child(
            h_flex().child(ring(
                page,
                Stop::Webhook(WebhookStop::Add),
                theme,
                Button::new(WebhookStop::Add.id())
                    .small()
                    .primary()
                    .label("Add…")
                    .tooltip("Asks for consent before anything is sent")
                    .disabled(full || view.unreadable)
                    .on_click(registry::on_click(AddWebhook)),
            )),
        )
        .children(fields.note.clone().map(|note| {
            div()
                .id("settings-webhook-note")
                .text_xs()
                .aria_label(note.clone())
                .child(note)
                .test_support()
        }))
        .children(view.error.clone().filter(|_| !view.unreadable).map(|why| {
            div()
                .id("settings-webhook-error")
                .text_xs()
                .text_color(theme.danger)
                .child(why)
        }));
    rows.push(add.into_any_element());
    for (index, row) in saved.iter().enumerate() {
        let failed = row.status.as_ref().is_some_and(DeliveryStatus::failed);
        let test = Stop::Webhook(WebhookStop::Test(index));
        let remove = Stop::Webhook(WebhookStop::Remove(index));
        rows.push(
            v_flex()
                .id(SharedString::from(format!("settings-webhook-{index}")))
                .gap_1()
                .max_w(px(560.))
                .child(div().text_sm().font_semibold().child(format!(
                    "{}: {}",
                    row.preset.label(),
                    row.shown
                )))
                .child(
                    div()
                        .text_xs()
                        .text_color(theme.muted_foreground)
                        .child(row.consent.clone()),
                )
                .children(row.status.as_ref().map(|status| {
                    div()
                        .id(SharedString::from(format!(
                            "settings-webhook-status-{index}"
                        )))
                        .text_xs()
                        .when(failed, |el| el.text_color(theme.danger))
                        .child(status.text())
                }))
                .child(
                    h_flex()
                        .gap_1()
                        .child(ring(
                            page,
                            test,
                            theme,
                            Button::new(test.id())
                                .xsmall()
                                .label("Send Test")
                                .disabled(!row.consented)
                                .on_click(registry::on_click(SendTestWebhook { index })),
                        ))
                        .child(ring(
                            page,
                            remove,
                            theme,
                            Button::new(remove.id())
                                .xsmall()
                                .label("Remove")
                                .tooltip("Stop sending here and forget the URL")
                                .on_click(registry::on_click(RemoveWebhook { index })),
                        )),
                )
                .into_any_element(),
        );
    }
    rows
}

/// The section as automation reads it. Never a URL beyond its scheme and host.
#[cfg(any(test, feature = "automation"))]
pub fn view_state(fields: &WebhookFields, view: &WebhookView) -> super::view_state::WebhookState {
    super::view_state::WebhookState {
        preset: fields.preset,
        saved: view
            .saved
            .iter()
            .map(|row| super::view_state::SavedWebhook {
                preset: row.preset,
                shown: row.shown.clone(),
                consented: row.consented,
                status: row.status.as_ref().map(DeliveryStatus::text),
            })
            .collect(),
        note: fields.note.clone(),
        error: view.error.clone(),
    }
}
