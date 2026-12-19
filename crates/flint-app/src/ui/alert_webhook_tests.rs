//! Tests for the app's alert webhooks (#1303): a watched cluster's alert reaches a webhook with
//! consent once, a cluster with notifications off sends nothing though its incident is recorded,
//! and nothing goes to a URL without consent. A local receiver stands in for the destination.

use std::io::{BufRead as _, BufReader, Read as _, Write as _};
use std::net::TcpListener;
use std::sync::Arc;
use std::sync::mpsc;
use std::time::Duration;

use flint_core::alert_webhook::{self as store, Consent, Destination, Preset};
use flint_core::alerts::AlertEvent;
use flint_core::settings::SETTINGS_FILE;
use flint_e2e::fake_api::{FakeApiServer, Gvr, Options, WatchStep, write_kubeconfigs};
use gpui_kit::{AppContext as _, Entity, TestAppContext};
use jiff::Timestamp;

use super::alert_center::AlertCenter;
use super::alert_webhook;
use super::support_tests::{WAIT, open_workspace_with};
use crate::notifications::{DeliveryError, Notification, NotificationSender};

/// A receiver on this machine that answers 200 and reports each request's body.
fn receiver() -> (String, mpsc::Receiver<Vec<u8>>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!(
        "http://127.0.0.1:{}/topic-secret",
        listener.local_addr().unwrap().port()
    );
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { return };
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            let mut length = 0;
            loop {
                let mut line = String::new();
                if reader.read_line(&mut line).unwrap_or(0) == 0 || line == "\r\n" {
                    break;
                }
                if let Some((name, value)) = line.split_once(':')
                    && name.eq_ignore_ascii_case("content-length")
                {
                    length = value.trim().parse().unwrap_or(0);
                }
            }
            let mut body = vec![0; length];
            reader.read_exact(&mut body).unwrap();
            let _ = tx.send(body);
            let _ = write!(
                stream,
                "HTTP/1.1 200 OK\r\ncontent-length: 0\r\nconnection: close\r\n\r\n"
            );
        }
    });
    (url, rx)
}

fn consented(url: &str) -> Destination {
    Destination::consented(Preset::Generic, url, Timestamp::now()).unwrap()
}

struct Silent;

impl NotificationSender for Silent {
    fn prepare(&self) -> Result<(), DeliveryError> {
        Ok(())
    }

    fn send(&self, _: &Notification) -> Result<(), DeliveryError> {
        Ok(())
    }
}

/// Runs passes until `done` holds, on real time: the feeds answer from a real local server.
fn pass_until(
    cx: &mut TestAppContext,
    center: &Entity<AlertCenter>,
    what: &str,
    done: impl Fn(&AlertCenter) -> bool,
) {
    let deadline = std::time::Instant::now() + WAIT;
    loop {
        center.update(cx, |center, cx| center.pass(cx));
        // Past the rest after the pass before.
        cx.executor().advance_clock(Duration::from_secs(1));
        cx.run_until_parked();
        if center.read_with(cx, |center, _| done(center)) {
            return;
        }
        assert!(std::time::Instant::now() < deadline, "never: {what}");
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// Cluster `b`, kept watching with `alerts` as the global setting, raises a failed Job; a webhook
/// with consent points at a local receiver. Returns what it received within a while after.
async fn failed_job_with(cx: &mut TestAppContext, alerts: bool) -> (Vec<Vec<u8>>, bool) {
    let a = FakeApiServer::start_blocking(Options::default()).unwrap();
    let b = FakeApiServer::start_blocking(Options::default()).unwrap();
    let dir = tempfile::tempdir().unwrap();
    let t = open_workspace_with(cx, dir.path(), |dir, _| {
        let path = dir.join("kubeconfig");
        let servers = [(&a, "a", Some("demo")), (&b, "b", Some("demo"))];
        write_kubeconfigs(&path, &servers).unwrap();
        let settings = format!(
            "desktop_notifications = {alerts}\n\n[[watched_clusters]]\ncontext = \"b\"\n\
             server = \"{}\"\n",
            b.url()
        );
        std::fs::write(dir.join(SETTINGS_FILE), settings).unwrap();
        vec![path]
    })
    .await;
    let (url, received) = receiver();
    let hooks = tempfile::tempdir().unwrap();
    store::save(hooks.path(), &[consented(&url)]).unwrap();
    cx.update(|cx| alert_webhook::install_in(Some(hooks.path().to_owned()), cx));
    let model = t.model.clone();
    let center = cx.update(|cx| cx.new(|cx| AlertCenter::new(model, Arc::new(Silent), cx)));
    pass_until(cx, &center, "b is checked", |center| {
        center.view_state().checked.iter().any(|c| c == "b")
    });
    let jobs = Gvr::new("batch", "v1", "jobs");
    b.set_object(
        &jobs,
        serde_json::json!({
            "apiVersion": "batch/v1",
            "kind": "Job",
            "metadata": {"name": "nightly-secret-job", "namespace": "demo", "uid": "job-1",
                         "resourceVersion": "1"},
            "status": {"conditions": [{"type": "Failed", "status": "True",
                                       "reason": "BackoffLimitExceeded"}]},
        }),
    );
    b.send_watch(&jobs, WatchStep::Expired);
    pass_until(cx, &center, "b records an incident", |center| {
        center.view_state().recent.iter().any(|r| r.cluster == "b")
    });
    // More passes: an open alert is never sent again.
    for _ in 0..5 {
        center.update(cx, |center, cx| center.pass(cx));
        // Past the rest after the pass before.
        cx.executor().advance_clock(Duration::from_secs(1));
        cx.run_until_parked();
    }
    let mut bodies = Vec::new();
    while let Ok(body) =
        received.recv_timeout(Duration::from_millis(if alerts { 3000 } else { 1000 }))
    {
        bodies.push(body);
        if bodies.len() > 1 {
            break;
        }
    }
    let recorded = center.read_with(cx, |center, _| {
        center.view_state().recent.iter().any(|r| r.cluster == "b")
    });
    assert!(b.writes().is_empty(), "{:?}", b.writes());
    (bodies, recorded)
}

#[gpui_kit::test]
async fn a_watched_clusters_alert_reaches_the_webhook_once(cx: &mut TestAppContext) {
    let (bodies, _) = failed_job_with(cx, true).await;
    assert_eq!(bodies.len(), 1, "sent once");
    let json: serde_json::Value = serde_json::from_slice(&bodies[0]).unwrap();
    let object = json.as_object().unwrap();
    let mut keys: Vec<_> = object.keys().map(String::as_str).collect();
    keys.sort();
    assert_eq!(keys, ["cluster", "level", "time", "title"]);
    assert_eq!(json["cluster"], "b");
    assert_eq!(json["level"], "warning");
    let text = String::from_utf8(bodies[0].clone()).unwrap();
    assert!(!text.contains("nightly-secret-job"), "{text}");
    assert!(!text.contains("demo"), "{text}");
}

#[gpui_kit::test]
async fn notifications_off_records_the_incident_and_sends_nothing(cx: &mut TestAppContext) {
    let (bodies, recorded) = failed_job_with(cx, false).await;
    assert!(recorded, "the incident is still recorded");
    assert!(bodies.is_empty(), "{bodies:?}");
}

/// Forwards one alert, letting the file be read first.
fn forward(cx: &mut TestAppContext) {
    cx.update(|cx| alert_webhook::forward(&[event()], Timestamp::now(), cx));
    cx.run_until_parked();
}

fn event() -> AlertEvent {
    AlertEvent::ClusterAvailable {
        cluster: Arc::from("prod"),
    }
}

#[gpui_kit::test]
async fn nothing_is_sent_without_consent_for_that_url(cx: &mut TestAppContext) {
    let (url, received) = receiver();
    let dir = tempfile::tempdir().unwrap();
    let other = consented("http://127.0.0.1:9/elsewhere");
    let unconsented = [
        Destination {
            preset: Preset::Generic,
            url: url.clone(),
            consent: None,
        },
        Destination {
            url: url.clone(),
            ..other
        },
    ];
    store::save(dir.path(), &unconsented).unwrap();
    cx.update(|cx| alert_webhook::install_in(Some(dir.path().to_owned()), cx));
    forward(cx);
    for index in 0..2 {
        let test = cx.update(|cx| alert_webhook::send_test(index, &url, cx));
        assert!(test.await.is_err());
    }
    assert!(received.recv_timeout(Duration::from_millis(500)).is_err());
}

#[gpui_kit::test]
async fn adding_needs_consent_and_removing_withdraws_it(cx: &mut TestAppContext) {
    let (url, received) = receiver();
    let dir = tempfile::tempdir().unwrap();
    cx.update(|cx| {
        alert_webhook::install_in(Some(dir.path().to_owned()), cx);
        // Off by default: nothing saved, nothing sent.
        assert!(alert_webhook::destinations(cx).is_empty());
    });
    forward(cx);
    let without = Destination {
        preset: Preset::Ntfy,
        url: url.clone(),
        consent: None,
    };
    assert!(
        cx.update(|cx| alert_webhook::add(without, cx))
            .await
            .is_err()
    );
    cx.update(|cx| alert_webhook::add(consented(&url), cx))
        .await
        .unwrap();
    assert!(
        cx.update(|cx| alert_webhook::add(consented(&url), cx))
            .await
            .is_err(),
        "added once"
    );
    assert_eq!(
        store::load(dir.path()).unwrap(),
        vec![consented_like(&url, dir.path())]
    );
    forward(cx);
    let body = received.recv_timeout(Duration::from_secs(5)).unwrap();
    let json: serde_json::Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(json["level"], "resolved");
    assert!(
        cx.update(|cx| alert_webhook::remove(0, "http://other", cx))
            .await
            .is_err()
    );
    cx.update(|cx| alert_webhook::remove(0, &url, cx))
        .await
        .unwrap();
    forward(cx);
    assert!(store::load(dir.path()).unwrap().is_empty());
    assert!(received.recv_timeout(Duration::from_millis(500)).is_err());
}

/// The destination saved for `url`, with the consent time the file holds.
fn consented_like(url: &str, dir: &std::path::Path) -> Destination {
    let saved = store::load(dir).unwrap();
    let at = saved[0].consent.as_ref().unwrap().at.clone();
    Destination {
        preset: Preset::Generic,
        url: url.to_owned(),
        consent: Some(Consent {
            url: url.to_owned(),
            at,
        }),
    }
}

#[gpui_kit::test]
async fn an_unreadable_file_is_never_overwritten(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join(store::STORE_FILE);
    std::fs::write(&path, "not = [toml").unwrap();
    cx.update(|cx| {
        alert_webhook::install_in(Some(dir.path().to_owned()), cx);
        assert!(alert_webhook::error(cx).is_some());
    });
    assert!(
        cx.update(|cx| alert_webhook::add(consented("https://ntfy.sh/t"), cx))
            .await
            .is_err()
    );
    assert_eq!(std::fs::read_to_string(&path).unwrap(), "not = [toml");
}

#[gpui_kit::test]
async fn a_webhook_removed_by_another_flint_is_not_sent_to(cx: &mut TestAppContext) {
    let (url, received) = receiver();
    let dir = tempfile::tempdir().unwrap();
    store::save(dir.path(), &[consented(&url)]).unwrap();
    cx.update(|cx| alert_webhook::install_in(Some(dir.path().to_owned()), cx));
    // Another Flint removes it.
    store::save(dir.path(), &[]).unwrap();
    forward(cx);
    cx.update(|cx| assert!(alert_webhook::destinations(cx).is_empty()));
    assert!(received.recv_timeout(Duration::from_millis(500)).is_err());
    // One added by another Flint is not lost by a later add here.
    let other = consented("https://ntfy.sh/other");
    store::save(dir.path(), std::slice::from_ref(&other)).unwrap();
    cx.update(|cx| alert_webhook::add(consented("https://ntfy.sh/mine"), cx))
        .await
        .unwrap();
    let saved: Vec<_> = store::load(dir.path())
        .unwrap()
        .into_iter()
        .map(|d| d.url)
        .collect();
    assert_eq!(saved, ["https://ntfy.sh/other", "https://ntfy.sh/mine"]);
}

// A removal the file can't take still withdraws consent here: the next pass reads the file,
// which still names the URL, and sends nothing to it. Settings warns while the file names it.
#[gpui_kit::test]
async fn a_removal_that_cannot_be_saved_still_withdraws_consent(cx: &mut TestAppContext) {
    let (url, received) = receiver();
    let dir = tempfile::tempdir().unwrap();
    store::save(dir.path(), &[consented(&url)]).unwrap();
    cx.update(|cx| alert_webhook::install_in(Some(dir.path().to_owned()), cx));
    lock(dir.path(), 0o500);
    let removed = cx.update(|cx| alert_webhook::remove(0, &url, cx)).await;
    assert!(removed.is_err(), "the file could not be written");
    forward(cx);
    assert_eq!(
        store::load(dir.path()).unwrap().len(),
        1,
        "still named there"
    );
    cx.update(|cx| {
        assert!(alert_webhook::destinations(cx).is_empty());
        assert_eq!(alert_webhook::lingering(cx), [store::shown_url(&url)]);
    });
    let test = cx.update(|cx| alert_webhook::send_test(0, &url, cx));
    assert!(test.await.is_err());
    assert!(received.recv_timeout(Duration::from_millis(500)).is_err());
    // Added again, with consent given again, before anything retried the removal: replaced.
    lock(dir.path(), 0o700);
    cx.update(|cx| alert_webhook::add(consented(&url), cx))
        .await
        .unwrap();
    assert_eq!(
        store::load(dir.path()).unwrap().len(),
        1,
        "replaced, not doubled"
    );
    cx.update(|cx| assert!(alert_webhook::lingering(cx).is_empty()));
    forward(cx);
    received.recv_timeout(Duration::from_secs(5)).unwrap();
}

// Once the file can be written again, the next read removes what was withdrawn, and the warning
// goes.
#[gpui_kit::test]
async fn a_withdrawn_webhook_is_removed_from_the_file_once_it_can_be(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let url = "https://ntfy.sh/withdrawn";
    store::save(dir.path(), &[consented(url)]).unwrap();
    cx.update(|cx| alert_webhook::install_in(Some(dir.path().to_owned()), cx));
    lock(dir.path(), 0o500);
    let removed = cx.update(|cx| alert_webhook::remove(0, url, cx)).await;
    assert!(removed.is_err());
    cx.update(|cx| assert_eq!(alert_webhook::lingering(cx).len(), 1));
    lock(dir.path(), 0o700);
    cx.update(alert_webhook::reload).await;
    cx.run_until_parked();
    assert!(store::load(dir.path()).unwrap().is_empty());
    cx.update(|cx| assert!(alert_webhook::lingering(cx).is_empty()));
}

// A file fixed after it could not be read is picked up by the next read, as on opening Settings.
#[gpui_kit::test]
async fn a_file_fixed_later_is_read_again(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join(store::STORE_FILE);
    std::fs::write(&path, "not = [toml").unwrap();
    cx.update(|cx| alert_webhook::install_in(Some(dir.path().to_owned()), cx));
    cx.update(|cx| assert!(alert_webhook::unreadable(cx)));
    std::fs::remove_file(&path).unwrap();
    cx.update(alert_webhook::reload).await;
    cx.update(|cx| assert!(!alert_webhook::unreadable(cx)));
}

// A test goes only to the webhook chosen: if the rows moved, it is refused.
#[gpui_kit::test]
async fn a_test_never_goes_to_another_webhook(cx: &mut TestAppContext) {
    let (url, received) = receiver();
    let dir = tempfile::tempdir().unwrap();
    let first = "https://ntfy.sh/first";
    store::save(dir.path(), &[consented(first), consented(&url)]).unwrap();
    cx.update(|cx| alert_webhook::install_in(Some(dir.path().to_owned()), cx));
    // Another Flint removes the first: the row chosen as 1 is now 0.
    store::save(dir.path(), &[consented(&url)]).unwrap();
    let test = cx.update(|cx| alert_webhook::send_test(1, &url, cx));
    assert!(test.await.is_err());
    let test = cx.update(|cx| alert_webhook::send_test(0, first, cx));
    assert!(test.await.is_err());
    assert!(received.recv_timeout(Duration::from_millis(500)).is_err());
    let test = cx.update(|cx| alert_webhook::send_test(0, &url, cx));
    test.await.unwrap();
    received.recv_timeout(Duration::from_secs(5)).unwrap();
}

fn lock(dir: &std::path::Path, mode: u32) {
    use std::os::unix::fs::PermissionsExt as _;
    std::fs::set_permissions(dir, std::fs::Permissions::from_mode(mode)).unwrap();
}
