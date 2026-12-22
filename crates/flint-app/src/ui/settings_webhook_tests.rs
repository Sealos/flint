//! Tests for Settings' Alert webhook section (#1303): Add asks for consent naming the host and
//! what is sent, Enter and Cancel add nothing, the URL never shows past its host, and Remove
//! withdraws consent.

use flint_core::alert_webhook::{self as store, Preset, WHAT_IS_SENT};
use gpui_kit::test::TestAppContextExt as _;
use gpui_kit::{AppContext as _, TestAppContext};
use serde_json::{Value, json};

use super::alert_webhook;
use super::settings_view::{Section, stops};
use super::settings_webhook::{ADD_TEXT, CONSENT_TITLE, consent_text};
use super::support_tests::{TestWorkspace, WAIT, open_workspace};
use super::view_state::{AppState, DialogState};

const SECRET: &str = "T000/B000/s3cr3t";

#[test]
fn the_consent_names_the_host_and_what_is_sent_never_the_path() {
    let text = consent_text(
        Preset::Slack,
        &format!("https://hooks.slack.com/services/{SECRET}"),
    );
    assert!(text.contains("https://hooks.slack.com/…"), "{text}");
    assert!(text.contains("(Slack)"), "{text}");
    assert!(text.contains(WHAT_IS_SENT), "{text}");
    assert!(text.contains("exact URL"), "{text}");
    assert!(!text.contains("s3cr3t"), "{text}");
}

#[test]
fn the_keyboard_reaches_every_control() {
    let ids: Vec<String> = stops(Section::Webhook, false, Default::default(), 0, 2, 0)
        .into_iter()
        .map(|stop| stop.id().to_string())
        .collect();
    for id in [
        "settings-webhook-preset-generic",
        "settings-webhook-preset-slack",
        "settings-webhook-preset-ntfy",
        "settings-webhook-url",
        "settings-webhook-add",
        "settings-webhook-test-0",
        "settings-webhook-remove-0",
        "settings-webhook-test-1",
        "settings-webhook-remove-1",
    ] {
        assert!(ids.iter().any(|i| i == id), "{id} missing from {ids:?}");
    }
}

fn state(cx: &mut TestAppContext, t: &TestWorkspace) -> AppState {
    let workspace = t.workspace.clone();
    cx.update_window(t.window, |_, window, cx| {
        workspace.update(cx, |ws, cx| ws.view_state(window, cx))
    })
    .unwrap()
}

async fn shown_dialog(cx: &mut TestAppContext, t: &TestWorkspace) -> DialogState {
    cx.wait_for(t.window, WAIT, |window, cx| {
        super::confirm::any_open(window, cx)
    })
    .await;
    state(cx, t).dialog.expect("a dialog is open")
}

async fn no_dialog(cx: &mut TestAppContext, t: &TestWorkspace) {
    cx.wait_for(t.window, WAIT, |window, cx| {
        !super::confirm::any_open(window, cx)
    })
    .await;
    cx.executor()
        .advance_clock(std::time::Duration::from_secs(1));
    cx.run_until_parked();
}

/// Opens Settings on its Alert webhook section, with webhooks saved in `dir`.
async fn show_webhook(cx: &mut TestAppContext, dir: &std::path::Path) -> TestWorkspace {
    let t = open_workspace(cx, dir).await;
    cx.update(|cx| alert_webhook::install_in(Some(dir.to_owned()), cx));
    cx.update_window(t.window, |_, window, _| window.activate_window())
        .unwrap();
    t.focus_workspace(cx);
    t.press_key_of(cx, "flint::OpenSettings");
    t.dispatch(
        cx,
        "settings::ShowSettingsSection",
        json!({ "section": "webhook" }),
    )
    .unwrap();
    t
}

#[gpui_kit::test]
async fn off_by_default_and_add_asks_for_consent_first(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = show_webhook(cx, dir.path()).await;
    assert_eq!(
        t.label(cx, "settings-webhook-state").as_deref(),
        Some("Off: no webhook added. Nothing leaves this machine.")
    );
    assert!(state(cx, &t).settings.webhook.saved.is_empty());

    // A URL Flint refuses asks nothing and says why.
    t.dispatch(
        cx,
        "settings::EditWebhookUrl",
        json!({ "url": "http://ntfy.example.com/topic" }),
    )
    .unwrap();
    t.dispatch(cx, "settings::AddWebhook", Value::Null).unwrap();
    assert!(!t.has_confirmation(cx));
    let note = state(cx, &t).settings.webhook.note.expect("a note");
    assert!(note.contains("https://"), "{note}");

    t.dispatch(
        cx,
        "settings::EditWebhookPreset",
        json!({ "preset": "slack" }),
    )
    .unwrap();
    let url = format!("https://hooks.slack.com/services/{SECRET}");
    t.dispatch(cx, "settings::EditWebhookUrl", json!({ "url": url }))
        .unwrap();
    t.click(cx, "settings-webhook-add");
    let dialog = shown_dialog(cx, &t).await;
    assert_eq!(dialog.title, CONSENT_TITLE);
    assert!(dialog.text.contains("hooks.slack.com/…"), "{}", dialog.text);
    let everything = serde_json::to_string(&state(cx, &t)).unwrap();
    assert!(!everything.contains("s3cr3t"), "{everything}");
    // Enter cancels: consent is given only by its button.
    t.press(cx, "enter");
    no_dialog(cx, &t).await;
    assert!(state(cx, &t).settings.webhook.saved.is_empty());
    assert!(store::load(dir.path()).unwrap().is_empty());

    t.click(cx, "settings-webhook-add");
    shown_dialog(cx, &t).await;
    t.click(cx, "cancel");
    no_dialog(cx, &t).await;
    assert!(
        store::load(dir.path()).unwrap().is_empty(),
        "Cancel adds nothing"
    );

    t.click(cx, "settings-webhook-add");
    shown_dialog(cx, &t).await;
    t.click(cx, "ok");
    no_dialog(cx, &t).await;
    let saved = store::load(dir.path()).unwrap();
    assert_eq!(saved.len(), 1);
    assert_eq!(saved[0].url, url);
    assert_eq!(saved[0].preset, Preset::Slack);
    assert!(saved[0].may_send());
    let s = state(cx, &t).settings.webhook;
    assert_eq!(s.saved.len(), 1);
    assert_eq!(s.saved[0].shown, "https://hooks.slack.com/…");
    assert!(s.saved[0].consented);
    let everything = serde_json::to_string(&state(cx, &t)).unwrap();
    assert!(!everything.contains("s3cr3t"), "{everything}");
    assert!(
        t.label(cx, "settings-webhook-note")
            .is_some_and(|note| note.starts_with("Added https://hooks.slack.com/…"))
    );

    // A URL typed and not added is gone once Settings closes.
    t.dispatch(
        cx,
        "settings::EditWebhookUrl",
        json!({ "url": "https://ntfy.sh/typed-secret" }),
    )
    .unwrap();
    t.click(cx, "settings-close");
    cx.run_until_parked();
    assert!(!state(cx, &t).settings.open);
    t.focus_workspace(cx);
    t.press_key_of(cx, "flint::OpenSettings");
    t.dispatch(
        cx,
        "settings::ShowSettingsSection",
        json!({ "section": "webhook" }),
    )
    .unwrap();
    let text = t
        .workspace
        .read_with(cx, |ws, cx| ws.webhook_field_text(cx));
    assert_eq!(text, "");

    // Remove withdraws the consent and forgets the URL.
    t.click(cx, "settings-webhook-remove-0");
    cx.run_until_parked();
    assert!(store::load(dir.path()).unwrap().is_empty());
    assert!(state(cx, &t).settings.webhook.saved.is_empty());
}

#[gpui_kit::test]
async fn consent_holds_only_for_the_url_it_was_asked_over(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let t = show_webhook(cx, dir.path()).await;
    t.dispatch(
        cx,
        "settings::EditWebhookUrl",
        json!({ "url": "https://ntfy.sh/first" }),
    )
    .unwrap();
    t.click(cx, "settings-webhook-add");
    shown_dialog(cx, &t).await;
    t.click(cx, "cancel");
    no_dialog(cx, &t).await;
    // The field changed under the question: its answer, for the first URL, adds nothing.
    t.dispatch(
        cx,
        "settings::EditWebhookUrl",
        json!({ "url": "https://ntfy.sh/second" }),
    )
    .unwrap();
    let workspace = t.workspace.clone();
    cx.update_window(t.window, |_, window, cx| {
        workspace.update(cx, |ws, cx| {
            ws.add_webhook_consented(Preset::Generic, "https://ntfy.sh/first".into(), window, cx)
        })
    })
    .unwrap();
    assert!(store::load(dir.path()).unwrap().is_empty());
    assert!(
        state(cx, &t)
            .settings
            .webhook
            .note
            .is_some_and(|note| note.contains("changed"))
    );
}

#[test]
fn the_section_says_where_the_url_is_kept() {
    assert!(ADD_TEXT.contains("alert-webhooks.toml"), "{ADD_TEXT}");
    assert!(ADD_TEXT.contains(store::STORE_FILE));
}

const PAUSED: &str = "Paused: alert-webhooks.toml cannot be read, so nothing is sent.";

/// The state line, while a file that cannot be read keeps every webhook from being sent to.
fn assert_paused(cx: &mut TestAppContext, t: &TestWorkspace) {
    let line = t.label(cx, "settings-webhook-state").unwrap();
    assert!(line.starts_with(PAUSED), "{line}");
    assert!(line.contains("could not parse"), "{line}");
    assert!(t.find(cx, "settings-webhook-error").is_none(), "said once");
}

#[gpui_kit::test]
async fn a_file_unreadable_at_launch_reads_paused_in_settings_and_alerts(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join(store::STORE_FILE), "not = [toml").unwrap();
    let t = show_webhook(cx, dir.path()).await;
    assert_paused(cx, &t);
    assert!(!t.has_confirmation(cx));

    cx.update(|cx| {
        super::alert_center::install_with(
            &t.model,
            std::sync::Arc::new(crate::notifications::FreedesktopSender),
            cx,
        );
    });
    t.click(cx, "settings-close");
    cx.executor()
        .advance_clock(std::time::Duration::from_secs(1));
    cx.run_until_parked();
    t.dispatch(cx, "workspace::ShowAlerts", Value::Null)
        .unwrap();
    assert!(t.find(cx, "alerts-webhook-paused").is_some());

    // Fixed, and looked at again as Alerts opens.
    std::fs::remove_file(dir.path().join(store::STORE_FILE)).unwrap();
    t.dispatch(cx, "workspace::ShowAlerts", Value::Null)
        .unwrap();
    cx.run_until_parked();
    assert!(t.find(cx, "alerts-webhook-paused").is_none());
}

#[gpui_kit::test]
async fn a_file_that_breaks_later_reads_paused_over_the_webhooks_listed(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let url = "https://ntfy.sh/topic".to_owned();
    let saved = store::Destination {
        preset: Preset::Ntfy,
        url: url.clone(),
        consent: Some(store::Consent {
            url,
            at: "2026-12-22T10:00:00Z".into(),
        }),
    };
    store::save(dir.path(), &[saved]).unwrap();
    let t = show_webhook(cx, dir.path()).await;
    let line = t.label(cx, "settings-webhook-state").unwrap();
    assert!(line.starts_with("On for the webhooks below"), "{line}");

    std::fs::write(dir.path().join(store::STORE_FILE), "not = [toml").unwrap();
    cx.update(alert_webhook::reload).await;
    cx.run_until_parked();
    assert_eq!(state(cx, &t).settings.webhook.saved.len(), 1);
    assert_paused(cx, &t);
}
