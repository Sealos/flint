//! Tests for the client a recording reads with.

use super::*;
use crate::manager::keep_watching::tests::{
    select_and_land, set_manager, sync, token_plugin, watched_other,
};
use crate::recordings::RecordingTarget;
use crate::recordings::capture::{Unavailable, Watched};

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
