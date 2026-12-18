use std::io::{BufRead as _, BufReader, Read as _, Write as _};
use std::net::TcpListener;
use std::sync::mpsc;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use k8s_openapi::jiff::Timestamp;

use super::*;
use crate::alerts::{Alert, AlertKey, AlertSubject, FleetSummary};
use crate::problems::ProblemKind;

const SECRET_PATH: &str = "/services/T000/B000/s3cr3tT0ken";
const POD_NAME: &str = "payments-api-7d9f-secretname";

fn at() -> Timestamp {
    "2026-12-18T10:00:00Z".parse().unwrap()
}

fn raised(cluster: &str, kind: ProblemKind) -> AlertEvent {
    AlertEvent::Raised(Alert {
        cluster: Arc::from(cluster),
        key: AlertKey {
            kind,
            subject: AlertSubject::Pod {
                namespace: "payments".into(),
                name: POD_NAME.into(),
            },
        },
        affected: 3,
        summary: "Container keeps crashing",
    })
}

/// A receiver on this machine that answers each request with the next of `answers` (the last
/// repeats), or never answers for `None`, and reports each request's head and body.
struct Receiver {
    url: String,
    requests: mpsc::Receiver<(String, Vec<u8>)>,
}

fn receiver(answers: Vec<Option<u16>>) -> Receiver {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let (tx, requests) = mpsc::channel();
    std::thread::spawn(move || {
        let mut answers = answers.into_iter().peekable();
        let mut last = Some(200);
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { return };
            let answer = answers.next().unwrap_or(last);
            last = answer;
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            let mut head = String::new();
            loop {
                let mut line = String::new();
                if reader.read_line(&mut line).unwrap_or(0) == 0 || line == "\r\n" {
                    break;
                }
                head.push_str(&line);
            }
            let length = head
                .lines()
                .find_map(|l| {
                    let (name, value) = l.split_once(':')?;
                    name.eq_ignore_ascii_case("content-length")
                        .then(|| value.trim().parse::<usize>().ok())?
                })
                .unwrap_or(0);
            let mut body = vec![0; length];
            reader.read_exact(&mut body).unwrap();
            let _ = tx.send((head, body));
            match answer {
                Some(code) => {
                    let _ = write!(
                        stream,
                        "HTTP/1.1 {code} X\r\ncontent-length: 0\r\nconnection: close\r\n\r\n"
                    );
                }
                // Hold the connection open without answering, until the client gives up.
                None => std::thread::sleep(Duration::from_secs(3)),
            }
        }
    });
    Receiver {
        url: format!("http://127.0.0.1:{port}{SECRET_PATH}"),
        requests,
    }
}

fn fast() -> DeliveryConfig {
    DeliveryConfig {
        attempt_timeout: Duration::from_millis(300),
        retry_after: Duration::from_millis(50),
    }
}

/// A sender, and a channel that hears each status change.
fn sender() -> (WebhookSender, mpsc::Receiver<()>) {
    let (tx, rx) = mpsc::channel();
    let tx = Mutex::new(tx);
    let sender = WebhookSender::start_with(fast(), None, move || {
        let _ = tx.lock().unwrap().send(());
    })
    .unwrap();
    (sender, rx)
}

/// Waits until `url`'s status is no longer Sending.
fn settled(sender: &WebhookSender, changes: &mpsc::Receiver<()>, url: &str) -> DeliveryStatus {
    for _ in 0..100 {
        match sender.status(url) {
            Some(DeliveryStatus::Sending) | None => {
                let _ = changes.recv_timeout(Duration::from_millis(100));
            }
            Some(status) => return status,
        }
    }
    panic!("no delivery settled");
}

fn consented(preset: Preset, url: &str) -> Destination {
    Destination::consented(preset, url, at()).unwrap()
}

#[test]
fn accepts_https_and_http_only_to_this_machine() {
    assert!(check_url("https://hooks.slack.com/services/a/b/c").is_ok());
    assert!(check_url("https://ntfy.sh/topic").is_ok());
    assert!(check_url("http://127.0.0.1:8080/topic").is_ok());
    assert!(check_url("http://localhost/topic").is_ok());
    assert!(check_url("http://[::1]:9/x").is_ok());
    for refused in [
        "",
        "http://ntfy.example.com/topic",
        "ftp://example.com/x",
        "https://user:pass@example.com/x",
        "https://exa mple.com/x",
        "hooks.slack.com/services/a",
        "https:///nohost",
    ] {
        let why = check_url(refused).expect_err(refused);
        assert!(!why.contains("example.com"), "{why} quotes the URL");
    }
    for port in ["99999", "0", "", "x"] {
        assert!(
            check_url(&format!("https://example.com:{port}/x")).is_err(),
            "port {port:?}"
        );
    }
    assert!(check_url("https://example.com:8443/x").is_ok());
    assert!(check_url("https://[2001:db8::1]/x").is_ok());
    assert!(check_url("https://[2001:db8::1]:99999/x").is_err());
    let long = format!("https://example.com/{}", "a".repeat(MAX_URL_BYTES));
    assert!(check_url(&long).is_err());
}

#[test]
fn shows_only_scheme_and_host() {
    assert_eq!(
        shown_url(&format!("https://hooks.slack.com{SECRET_PATH}")),
        "https://hooks.slack.com/…"
    );
    assert_eq!(
        shown_url("https://ntfy.sh/topic?auth=abc"),
        "https://ntfy.sh/…"
    );
    assert_eq!(
        shown_url("https://example.com:8443"),
        "https://example.com:8443"
    );
    assert_eq!(
        shown_url("https://u:p@example.com/x"),
        "https://example.com/…"
    );
    let destination = consented(
        Preset::Slack,
        &format!("https://hooks.slack.com{SECRET_PATH}"),
    );
    let debug = format!("{destination:?}");
    assert!(!debug.contains("s3cr3t"), "{debug}");
}

#[test]
fn sends_only_to_the_exact_url_consented_to() {
    let url = "https://hooks.slack.com/services/a/b/c";
    let destination = consented(Preset::Slack, url);
    assert!(destination.may_send());
    let none = Destination {
        consent: None,
        ..destination.clone()
    };
    assert!(!none.may_send());
    let other = Destination {
        url: "https://hooks.slack.com/services/a/b/d".into(),
        ..destination.clone()
    };
    assert!(!other.may_send(), "consent for another URL does not count");
    let refused = Destination {
        url: "http://example.com/x".into(),
        consent: Some(Consent {
            url: "http://example.com/x".into(),
            at: at().to_string(),
        }),
        preset: Preset::Generic,
    };
    assert!(!refused.may_send(), "a URL Flint refuses is never sent to");
    assert!(Destination::consented(Preset::Generic, "http://example.com/x", at()).is_err());
}

#[test]
fn generic_payload_holds_exactly_four_fields() {
    let payload = Payload::of(&raised("prod", ProblemKind::CrashLoop), at());
    let (content_type, headers, body) = super::body(Preset::Generic, &payload);
    assert_eq!(content_type, "application/json");
    assert!(headers.is_empty());
    let json: serde_json::Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(
        json,
        serde_json::json!({
            "cluster": "prod",
            "level": "critical",
            "title": "Container keeps crashing (3 affected)",
            "time": "2026-12-18T10:00:00Z",
        })
    );
}

#[test]
fn no_preset_sends_object_names() {
    let events = [
        raised("prod", ProblemKind::CrashLoop),
        raised("prod", ProblemKind::OomKilled),
        match raised("prod", ProblemKind::CrashLoop) {
            AlertEvent::Raised(alert) => AlertEvent::Resolved(alert),
            _ => unreachable!(),
        },
    ];
    for event in &events {
        let payload = Payload::of(event, at());
        for preset in Preset::ALL {
            let (_, headers, body) = super::body(preset, &payload);
            let body = String::from_utf8(body).unwrap();
            assert!(!body.contains(POD_NAME), "{preset:?}: {body}");
            assert!(!body.contains("payments"), "{preset:?}: {body}");
            for (_, value) in headers {
                assert!(!value.contains("prod"), "{preset:?} header {value}");
            }
        }
    }
}

#[test]
fn levels_follow_the_event() {
    let level = |event: &AlertEvent| Payload::of(event, at()).level;
    assert_eq!(level(&raised("p", ProblemKind::CrashLoop)), Level::Critical);
    assert_eq!(level(&raised("p", ProblemKind::OomKilled)), Level::Warning);
    let AlertEvent::Raised(alert) = raised("p", ProblemKind::CrashLoop) else {
        unreachable!()
    };
    assert_eq!(level(&AlertEvent::Resolved(alert)), Level::Resolved);
    assert_eq!(
        level(&AlertEvent::ClusterAvailable {
            cluster: Arc::from("p")
        }),
        Level::Resolved
    );
    let fleet = AlertEvent::FleetSummary(FleetSummary {
        first: Arc::from("a"),
        clusters: 3,
        new: 4,
        resolved: 0,
        untracked: 0,
        highest: Some(ProblemSeverity::Critical),
    });
    let payload = Payload::of(&fleet, at());
    assert_eq!(payload.cluster, "3 clusters");
    assert_eq!(payload.level, Level::Critical);
}

#[test]
fn slack_and_ntfy_shapes() {
    let payload = Payload::of(&raised("<!channel> prod", ProblemKind::CrashLoop), at());
    let (_, _, body) = super::body(Preset::Slack, &payload);
    let json: serde_json::Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(
        json,
        serde_json::json!({
            "text": "[Critical] &lt;!channel&gt; prod: Container keeps crashing (3 affected) \
                     (2026-12-18T10:00:00Z)"
        })
    );
    let (content_type, headers, body) = super::body(Preset::Ntfy, &payload);
    assert!(content_type.starts_with("text/plain"));
    assert_eq!(
        headers,
        vec![
            ("Title", "Flint: critical alert".to_owned()),
            ("Priority", "5".to_owned()),
            ("Tags", "rotating_light".to_owned()),
        ]
    );
    assert_eq!(
        String::from_utf8(body).unwrap(),
        "<!channel> prod: Container keeps crashing (3 affected) (2026-12-18T10:00:00Z)"
    );
}

#[test]
fn cluster_names_are_one_bounded_line() {
    let name = format!("a\nb{}", "x".repeat(500));
    let payload = Payload::of(&raised(&name, ProblemKind::CrashLoop), at());
    assert!(!payload.cluster.contains('\n'));
    assert!(payload.cluster.chars().count() <= MAX_CLUSTER_CHARS + 1);
}

#[test]
fn store_round_trips_owner_only_and_never_quotes_the_file() {
    use std::os::unix::fs::PermissionsExt as _;
    let dir = tempfile::tempdir().unwrap();
    assert_eq!(load(dir.path()).unwrap(), Vec::new());
    let saved = vec![
        consented(
            Preset::Slack,
            &format!("https://hooks.slack.com{SECRET_PATH}"),
        ),
        consented(Preset::Ntfy, "https://ntfy.sh/topic"),
    ];
    save(dir.path(), &saved).unwrap();
    assert_eq!(load(dir.path()).unwrap(), saved);
    let path = dir.path().join(STORE_FILE);
    let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode, 0o600);
    std::fs::write(
        &path,
        format!("[[destination]]\nurl = \"https://x{SECRET_PATH}\"\n"),
    )
    .unwrap();
    let why = load(dir.path()).unwrap_err();
    assert!(!why.contains("s3cr3t"), "{why}");
}

#[test]
fn store_keeps_at_most_the_limit() {
    let dir = tempfile::tempdir().unwrap();
    let many: Vec<_> = (0..MAX_DESTINATIONS + 2)
        .map(|i| consented(Preset::Ntfy, &format!("https://ntfy.sh/t{i}")))
        .collect();
    save(dir.path(), &many).unwrap();
    assert_eq!(load(dir.path()).unwrap().len(), MAX_DESTINATIONS);
}

#[test]
fn delivers_once_to_a_consented_destination() {
    let receiver = receiver(vec![Some(200)]);
    let (sender, changes) = sender();
    let destination = consented(Preset::Generic, &receiver.url);
    let payload = Payload::of(&raised("prod", ProblemKind::CrashLoop), at());
    assert_eq!(sender.send(std::slice::from_ref(&destination), &payload), 1);
    let (head, body) = receiver
        .requests
        .recv_timeout(Duration::from_secs(5))
        .unwrap();
    assert!(
        head.starts_with(&format!("POST {SECRET_PATH} HTTP/1.1")),
        "{head}"
    );
    assert!(
        head.to_ascii_lowercase()
            .contains("content-type: application/json")
    );
    let json: serde_json::Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(json["cluster"], "prod");
    assert!(matches!(
        settled(&sender, &changes, &receiver.url),
        DeliveryStatus::Delivered { .. }
    ));
    assert!(
        receiver
            .requests
            .recv_timeout(Duration::from_millis(300))
            .is_err(),
        "sent once"
    );
}

#[test]
fn sends_nothing_without_consent_for_that_url() {
    let receiver = receiver(vec![Some(200)]);
    let (sender, _) = sender();
    let unconsented = Destination {
        preset: Preset::Generic,
        url: receiver.url.clone(),
        consent: None,
    };
    let elsewhere = Destination {
        url: receiver.url.clone(),
        ..consented(Preset::Generic, "http://127.0.0.1:1/other")
    };
    let payload = Payload::of(&raised("prod", ProblemKind::CrashLoop), at());
    assert_eq!(sender.send(&[unconsented, elsewhere], &payload), 0);
    assert!(
        receiver
            .requests
            .recv_timeout(Duration::from_millis(500))
            .is_err()
    );
    assert_eq!(sender.status(&receiver.url), None);
}

#[test]
fn retries_a_server_error_once() {
    let receiver = receiver(vec![Some(503), Some(200)]);
    let (sender, changes) = sender();
    let destination = consented(Preset::Ntfy, &receiver.url);
    sender.send(&[destination], &Payload::test(at()));
    assert!(matches!(
        settled(&sender, &changes, &receiver.url),
        DeliveryStatus::Delivered { .. }
    ));
    assert_eq!(receiver.requests.try_iter().count(), 2);
}

#[test]
fn gives_up_after_one_retry() {
    let receiver = receiver(vec![Some(500), Some(500), Some(200)]);
    let (sender, changes) = sender();
    sender.send(
        &[consented(Preset::Slack, &receiver.url)],
        &Payload::test(at()),
    );
    let DeliveryStatus::Failed { why, .. } = settled(&sender, &changes, &receiver.url) else {
        panic!("not failed");
    };
    assert_eq!(why, "the destination answered HTTP 500 (tried twice)");
    assert!(!why.contains("s3cr3t"));
    std::thread::sleep(Duration::from_millis(200));
    assert_eq!(receiver.requests.try_iter().count(), 2);
}

#[test]
fn does_not_retry_a_refusal() {
    let receiver = receiver(vec![Some(404)]);
    let (sender, changes) = sender();
    sender.send(
        &[consented(Preset::Generic, &receiver.url)],
        &Payload::test(at()),
    );
    let DeliveryStatus::Failed { why, .. } = settled(&sender, &changes, &receiver.url) else {
        panic!("not failed");
    };
    assert_eq!(why, "the destination answered HTTP 404");
    std::thread::sleep(Duration::from_millis(200));
    assert_eq!(receiver.requests.try_iter().count(), 1);
}

#[test]
fn times_out_without_blocking_the_caller() {
    let receiver = receiver(vec![None]);
    let (sender, changes) = sender();
    let started = std::time::Instant::now();
    sender.send(
        &[consented(Preset::Generic, &receiver.url)],
        &Payload::test(at()),
    );
    assert!(
        started.elapsed() < Duration::from_millis(100),
        "send only queues"
    );
    let DeliveryStatus::Failed { why, .. } = settled(&sender, &changes, &receiver.url) else {
        panic!("not failed");
    };
    assert_eq!(why, "no answer in time (tried twice)");
}

#[test]
fn a_closed_port_fails_as_could_not_connect() {
    let port = TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    let url = format!("http://127.0.0.1:{port}{SECRET_PATH}");
    let (sender, changes) = sender();
    sender.send(&[consented(Preset::Generic, &url)], &Payload::test(at()));
    let DeliveryStatus::Failed { why, .. } = settled(&sender, &changes, &url) else {
        panic!("not failed");
    };
    assert_eq!(why, "could not connect (tried twice)");
}

#[test]
fn a_summary_of_only_recoveries_is_resolved() {
    let summary = |new, resolved, highest| {
        AlertEvent::Summary(crate::alerts::AlertSummary {
            cluster: Arc::from("prod"),
            new,
            resolved,
            untracked: 0,
            highest,
        })
    };
    let level = |event: &AlertEvent| Payload::of(event, at()).level;
    assert_eq!(level(&summary(0, 6, None)), Level::Resolved);
    assert_eq!(
        level(&summary(2, 6, Some(ProblemSeverity::Warning))),
        Level::Warning
    );
    assert_eq!(
        level(&summary(1, 0, Some(ProblemSeverity::Critical))),
        Level::Critical
    );
}

#[test]
fn a_revoked_destination_is_not_retried() {
    let receiver = receiver(vec![Some(503), Some(200)]);
    let (tx, changes) = mpsc::channel();
    let tx = Mutex::new(tx);
    let sender = WebhookSender::start_with(
        DeliveryConfig {
            attempt_timeout: Duration::from_millis(300),
            retry_after: Duration::from_millis(500),
        },
        None,
        move || {
            let _ = tx.lock().unwrap().send(());
        },
    )
    .unwrap();
    sender.send(
        &[consented(Preset::Generic, &receiver.url)],
        &Payload::test(at()),
    );
    receiver
        .requests
        .recv_timeout(Duration::from_secs(5))
        .unwrap();
    // Removed while the retry waits.
    sender.revoke(&receiver.url);
    std::thread::sleep(Duration::from_millis(900));
    assert!(receiver.requests.try_recv().is_err(), "never retried");
    assert_eq!(sender.status(&receiver.url), None);
    drop(changes);
}

#[test]
fn a_revoked_destination_gets_nothing_queued_before() {
    let receiver = receiver(vec![Some(200)]);
    let (sender, _changes) = sender();
    let destination = consented(Preset::Generic, &receiver.url);
    sender.revoke(&receiver.url);
    // Queued after the revocation: sent, since consent is given again by adding it again.
    sender.send(std::slice::from_ref(&destination), &Payload::test(at()));
    receiver
        .requests
        .recv_timeout(Duration::from_secs(5))
        .unwrap();
}

#[test]
fn update_keeps_what_another_process_saved_and_never_restores_a_removed_one() {
    let dir = tempfile::tempdir().unwrap();
    let a = consented(Preset::Slack, "https://hooks.slack.com/a");
    let b = consented(Preset::Ntfy, "https://ntfy.sh/b");
    let c = consented(Preset::Generic, "https://example.com/c");
    save(dir.path(), std::slice::from_ref(&a)).unwrap();
    let saved = update(dir.path(), |list| {
        list.push(b.clone());
        Ok(())
    })
    .unwrap();
    assert_eq!(saved, vec![a.clone(), b.clone()]);
    // Another process removed both.
    save(dir.path(), &[]).unwrap();
    let saved = update(dir.path(), |list| {
        list.push(c.clone());
        Ok(())
    })
    .unwrap();
    assert_eq!(saved, vec![c.clone()]);
    // A refused change writes nothing.
    assert!(update(dir.path(), |_| Err("no".into())).is_err());
    assert_eq!(load(dir.path()).unwrap(), vec![c]);
    // An unreadable file is never overwritten.
    std::fs::write(dir.path().join(STORE_FILE), "not = [toml").unwrap();
    assert!(
        update(dir.path(), |list| {
            list.clear();
            Ok(())
        })
        .is_err()
    );
    assert_eq!(
        std::fs::read_to_string(dir.path().join(STORE_FILE)).unwrap(),
        "not = [toml"
    );
}

#[test]
fn a_destination_another_flint_removed_is_not_retried() {
    let receiver = receiver(vec![Some(503), Some(200)]);
    let dir = tempfile::tempdir().unwrap();
    let destination = consented(Preset::Generic, &receiver.url);
    save(dir.path(), std::slice::from_ref(&destination)).unwrap();
    let sender = WebhookSender::start_with(
        DeliveryConfig {
            attempt_timeout: Duration::from_millis(300),
            retry_after: Duration::from_millis(500),
        },
        Some(dir.path().to_owned()),
        || {},
    )
    .unwrap();
    sender.send(std::slice::from_ref(&destination), &Payload::test(at()));
    receiver
        .requests
        .recv_timeout(Duration::from_secs(5))
        .unwrap();
    // Another process removes it while the retry waits.
    save(dir.path(), &[]).unwrap();
    std::thread::sleep(Duration::from_millis(900));
    assert!(receiver.requests.try_recv().is_err(), "never retried");
    // Queued after the file lost it: never sent.
    sender.send(std::slice::from_ref(&destination), &Payload::test(at()));
    assert!(
        receiver
            .requests
            .recv_timeout(Duration::from_millis(500))
            .is_err()
    );
}

// Removed and added again elsewhere is a new consent: a retry queued under the old one is dropped,
// and leaves no "Sending" behind.
#[test]
fn a_retry_is_not_sent_under_a_consent_given_again() {
    let receiver = receiver(vec![Some(503), Some(200)]);
    let dir = tempfile::tempdir().unwrap();
    let destination = consented(Preset::Generic, &receiver.url);
    save(dir.path(), std::slice::from_ref(&destination)).unwrap();
    let sender = WebhookSender::start_with(
        DeliveryConfig {
            attempt_timeout: Duration::from_millis(300),
            retry_after: Duration::from_millis(500),
        },
        Some(dir.path().to_owned()),
        || {},
    )
    .unwrap();
    sender.send(std::slice::from_ref(&destination), &Payload::test(at()));
    receiver
        .requests
        .recv_timeout(Duration::from_secs(5))
        .unwrap();
    // Another process removes it and adds the same URL again, with a new consent.
    let again = Destination::consented(
        Preset::Generic,
        &receiver.url,
        "2026-12-18T11:00:00Z".parse().unwrap(),
    )
    .unwrap();
    save(dir.path(), &[again]).unwrap();
    std::thread::sleep(Duration::from_millis(900));
    assert!(receiver.requests.try_recv().is_err(), "never retried");
    assert_eq!(sender.status(&receiver.url), None, "no Sending left behind");
}

// The status is set before the job can run, so a fast answer is what stays.
#[test]
fn a_fast_answer_is_not_overwritten_by_sending() {
    let receiver = receiver(vec![Some(200); 20]);
    let (sender, changes) = sender();
    let destination = consented(Preset::Generic, &receiver.url);
    for _ in 0..20 {
        sender.send(std::slice::from_ref(&destination), &Payload::test(at()));
        assert!(matches!(
            settled(&sender, &changes, &receiver.url),
            DeliveryStatus::Delivered { .. }
        ));
        receiver
            .requests
            .recv_timeout(Duration::from_secs(5))
            .unwrap();
    }
}
