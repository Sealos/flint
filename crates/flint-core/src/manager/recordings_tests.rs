//! Tests for the client a recording reads with.

use super::recordings::RecordingsShared;
use super::*;
use crate::manager::keep_watching::tests::{
    select_and_land, set_manager, sync, token_plugin, watched_other,
};
use crate::recordings::capture::{Capture, Unavailable, Watched};
use crate::recordings::{
    ConnectionIdentity, IdentityMaterial, Recorder, RecordingTarget, Retention,
};

// Asking for a recording's client never connects: a cluster whose credential runs a plugin
// stays disconnected, and the plugin never starts.
#[tokio::test]
async fn a_recording_of_a_disconnected_cluster_starts_nothing() {
    let plugin = token_plugin();
    let config = tempfile::tempdir().unwrap();
    let mut manager = set_manager(&plugin, config.path().to_owned(), "other");
    sync(&mut manager);
    let pin = manager.session_pin("dev");

    let answer = manager.recording_client("dev", &pin);

    assert!(matches!(answer, Err(Unavailable::Disconnected)));
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert!(plugin.starts().is_empty(), "no plugin ran");
    let slot = manager.cluster("dev").unwrap();
    assert!(slot.connect_task.is_none(), "no connection was started");
    assert!(matches!(slot.state, ConnectionState::Disconnected));
}

// The selected cluster is read through its own connection.
#[tokio::test]
async fn a_recording_of_the_selected_cluster_reads_through_its_slot() {
    let plugin = token_plugin();
    let config = tempfile::tempdir().unwrap();
    let mut manager = set_manager(&plugin, config.path().to_owned(), "other");
    select_and_land(&mut manager, "dev").await;
    let pin = manager.session_pin("dev");

    assert!(manager.recording_client("dev", &pin).is_ok());
}

// A cluster kept watching is read through its keep-watching connection while another is
// selected, under that connection's own credential rules.
#[tokio::test]
async fn a_recording_of_a_watched_cluster_reads_through_its_kept_connection() {
    let plugin = token_plugin();
    let config = tempfile::tempdir().unwrap();
    let mut manager = set_manager(&plugin, config.path().to_owned(), "dev");
    watched_other(&mut manager).await;
    let pin = manager.session_pin("other");
    assert!(manager.cluster("other").unwrap().client.is_none());

    assert!(manager.recording_client("other", &pin).is_ok());
}

// A pin taken before the context was re-pointed can never read again.
#[tokio::test]
async fn a_recording_pinned_to_an_old_definition_ends() {
    let plugin = token_plugin();
    let config = tempfile::tempdir().unwrap();
    let mut manager = set_manager(&plugin, config.path().to_owned(), "other");
    select_and_land(&mut manager, "dev").await;
    let pin = crate::recheck::ContextPin::stale();

    assert!(matches!(
        manager.recording_client("dev", &pin),
        Err(Unavailable::Ended)
    ));
}

#[test]
fn each_target_records_its_own_logs_and_events() {
    let deployment = RecordingTarget::Workload {
        kind: "Deployment".into(),
        name: "web".into(),
    };
    let (subject, watched) = recordings::subject_of("demo", &deployment).unwrap();
    assert!(matches!(subject, logs::LogSubject::Workload(_)));
    assert_eq!(
        watched,
        Watched::Workload {
            kind: "Deployment".into(),
            name: "web".into()
        }
    );
    let pod = RecordingTarget::Pod { name: "p".into() };
    let (subject, watched) = recordings::subject_of("demo", &pod).unwrap();
    assert!(matches!(subject, logs::LogSubject::Pod(_)));
    assert_eq!(watched, Watched::Pod("p".into()));
    let selector = RecordingTarget::Selector {
        selector: "app=web".into(),
    };
    let (_, watched) = recordings::subject_of("demo", &selector).unwrap();
    assert_eq!(watched, Watched::Selector("app=web".into()));
    let unknown = RecordingTarget::Workload {
        kind: "CronJob".into(),
        name: "nightly".into(),
    };
    assert!(recordings::subject_of("demo", &unknown).is_none());
}

// A changed user or TLS setting on the same server is another definition: a recording pinned
// to the old one ends, though the endpoints still match.
#[tokio::test]
async fn a_recording_ends_on_a_changed_definition_on_the_same_server() {
    let plugin = token_plugin();
    let config = tempfile::tempdir().unwrap();
    let mut manager = set_manager(&plugin, config.path().to_owned(), "other");
    select_and_land(&mut manager, "dev").await;
    let pin = manager.session_pin("dev");
    assert!(manager.recording_client("dev", &pin).is_ok());

    let slot = manager.cluster_mut("dev").unwrap();
    slot.fingerprint = slot.fingerprint.map(|f| f.wrapping_add(1));

    assert!(matches!(
        manager.recording_client("dev", &pin),
        Err(Unavailable::Ended)
    ));
}

// Every client is checked against the identity the recording started on: a connection made
// with anything else ends it.
#[tokio::test]
async fn a_client_of_another_identity_ends_the_recording() {
    let plugin = token_plugin();
    let config = tempfile::tempdir().unwrap();
    let mut manager = set_manager(&plugin, config.path().to_owned(), "other");
    select_and_land(&mut manager, "dev").await;
    let pin = manager.session_pin("dev");
    let keys = crate::keyfile::DigestKey::with_secret(&[3; 32]);
    let (client, material) = manager.recording_client("dev", &pin).unwrap();
    let identity = ConnectionIdentity::from_material(&keys, &material).unwrap();

    let same = recordings::same_identity(Ok((client.clone(), material)), &keys, &identity);
    let other = IdentityMaterial::for_tests(9);
    let changed = recordings::same_identity(Ok((client, other)), &keys, &identity);

    assert!(same.is_ok());
    assert!(matches!(changed, Err(Unavailable::Ended)));
}

// A connection whose identity can't be told serves no recording.
#[tokio::test]
async fn a_connection_without_an_identity_ends_the_recording() {
    let plugin = token_plugin();
    let config = tempfile::tempdir().unwrap();
    let mut manager = set_manager(&plugin, config.path().to_owned(), "other");
    select_and_land(&mut manager, "dev").await;
    let pin = manager.session_pin("dev");

    let slot = manager.cluster_mut("dev").unwrap();
    slot.client.as_mut().unwrap().identity = None;

    assert!(matches!(
        manager.recording_client("dev", &pin),
        Err(Unavailable::Ended)
    ));
}

// A blank selector would match the whole namespace, and a name that is not one could change
// the request's path: both are refused before anything is read.
#[test]
fn blank_selectors_and_bad_names_are_refused() {
    let blank = RecordingTarget::Selector {
        selector: "  ".into(),
    };
    assert!(recordings::check_target("demo", &blank).is_err());
    let pod = RecordingTarget::Pod { name: "p".into() };
    assert!(recordings::check_target("demo/../kube-system", &pod).is_err());
    let odd = RecordingTarget::Pod {
        name: "p/../../x".into(),
    };
    assert!(recordings::check_target("demo", &odd).is_err());
    let fine = RecordingTarget::Selector {
        selector: "app=web".into(),
    };
    assert!(recordings::check_target("demo", &fine).is_ok());
    assert!(recordings::check_target("demo", &pod).is_ok());
}

// A start with a blank selector answers with an error and records nothing.
#[tokio::test]
async fn starting_a_blank_selector_is_refused() {
    let plugin = token_plugin();
    let config = tempfile::tempdir().unwrap();
    let mut manager = set_manager(&plugin, config.path().to_owned(), "other");
    select_and_land(&mut manager, "dev").await;
    let (reply, answer) = tokio::sync::oneshot::channel();

    let target = RecordingTarget::Selector {
        selector: "".into(),
    };
    manager.start_recording("dev".into(), "demo".into(), target, reply);

    assert!(answer.await.unwrap().is_err());
    assert!(!config.path().join("recordings.sqlite").exists());
}

async fn recorded_earlier(dir: &std::path::Path) -> crate::recordings::RecordingId {
    let recorder = Recorder::open(dir.to_owned(), Retention::default())
        .await
        .unwrap();
    let identity = ConnectionIdentity::for_tests(1);
    let id = recorder
        .call(move |s| {
            s.set_enabled(&identity, "dev", true, 0)?;
            let target = RecordingTarget::Pod { name: "p".into() };
            s.start(&identity, "demo", &target, 0)
        })
        .await
        .unwrap()
        .unwrap();
    recorder.shutdown().await.unwrap();
    id
}

// A recording of an earlier run can be read before any recording starts in this one.
#[tokio::test]
async fn a_recording_of_an_earlier_run_can_be_read() {
    let plugin = token_plugin();
    let config = tempfile::tempdir().unwrap();
    let id = recorded_earlier(config.path()).await;
    let manager = set_manager(&plugin, config.path().to_owned(), "other");
    let (reply, answer) = tokio::sync::oneshot::channel();

    manager.read_recording(id, (i64::MIN, i64::MAX, 10), reply);

    assert!(
        answer.await.unwrap().is_ok(),
        "the store is opened to read it"
    );
}

// Quitting ends every running recording, and waits for its end to be stored, before the store
// closes.
#[tokio::test]
async fn closing_ends_running_recordings_first() {
    let config = tempfile::tempdir().unwrap();
    let shared = RecordingsShared::default();
    let recorder = shared
        .recorder(config.path().to_owned(), Retention::default())
        .await
        .unwrap();
    let identity = ConnectionIdentity::for_tests(1);
    let at = identity.clone();
    let id = recorder
        .call(move |s| {
            s.set_enabled(&at, "dev", true, 0)?;
            s.start(&at, "demo", &RecordingTarget::Pod { name: "p".into() }, 0)
        })
        .await
        .unwrap()
        .unwrap();
    let (stop, stopped) = tokio::sync::oneshot::channel();
    let (ended, ended_rx) = tokio::sync::watch::channel(None);
    let told = ended_rx.clone();
    shared.running().insert(
        id,
        recordings::Entry {
            stop: Some(stop),
            ended: ended_rx,
        },
    );
    let capture = Capture {
        id,
        identity,
        namespace: "demo".into(),
        watched: Watched::Pod("p".into()),
        recorder: recorder.clone(),
        clients: Arc::new(|| Box::pin(async { Err(Unavailable::Disconnected) })),
        every: Duration::from_millis(20),
    };
    let running = shared.clone();
    tokio::spawn(async move { running.run(id, capture, Vec::new(), stopped, ended).await });

    shared.close().await;

    assert!(shared.running().is_empty());
    assert_eq!(
        *told.borrow(),
        Some(true),
        "the end was stored before the store closed"
    );
    assert!(recorder.call(|_| ()).await.is_err(), "the store is closed");
}
