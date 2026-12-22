//! Tests for the client a recording reads with.

use super::recordings::RecordingsShared;
use super::*;
use crate::connection::member::MemberState;
use crate::keep_watching::KeepWatching;
use crate::manager::keep_watching::tests::{
    open_set, select_and_land, set_manager, sync, token_plugin, watched_other,
};
use crate::recordings::capture::{Capture, Unavailable, Watched};
use crate::recordings::{
    ConnectionIdentity, IdentityMaterial, Recorder, RecordingId, RecordingTarget, Retention,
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

// Only a person's sign-in brings these back, as their card and the set view say: a cluster kept
// watching without a background sign-in, and a member of the open set whose sign-in ran out. A
// recording of one says so, and nothing signs in.
#[tokio::test]
async fn a_recording_that_waits_for_a_person_says_so() {
    let plugin = token_plugin();
    let config = tempfile::tempdir().unwrap();
    let mut manager = set_manager(&plugin, config.path().to_owned(), "other");
    let definition = manager.keep_watching_views()["dev"].definition;
    manager
        .set_keep_watching("dev".to_owned(), definition)
        .await;
    sync(&mut manager);
    assert_eq!(manager.keep_status("dev"), KeepWatching::NeedsConfirming);
    let pin = manager.session_pin("dev");
    assert!(matches!(
        manager.recording_client("dev", &pin),
        Err(Unavailable::SignInNeeded)
    ));

    let config = tempfile::tempdir().unwrap();
    let mut manager = set_manager(&plugin, config.path().to_owned(), "other");
    open_set(&mut manager);
    assert!(matches!(
        manager.members["dev"].state(),
        MemberState::SignInNeeded { .. }
    ));
    let pin = manager.session_pin("dev");
    assert!(matches!(
        manager.recording_client("dev", &pin),
        Err(Unavailable::SignInNeeded)
    ));
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert!(plugin.starts().is_empty(), "no plugin ran");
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
            name: "web".into(),
            uid: None,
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

// A connection whose identity can't be told serves no recording: it waits, reading nothing.
#[tokio::test]
async fn a_connection_without_an_identity_pauses_the_recording() {
    let plugin = token_plugin();
    let config = tempfile::tempdir().unwrap();
    let mut manager = set_manager(&plugin, config.path().to_owned(), "other");
    select_and_land(&mut manager, "dev").await;
    let pin = manager.session_pin("dev");

    let slot = manager.cluster_mut("dev").unwrap();
    slot.client.as_mut().unwrap().identity = None;

    assert!(matches!(
        manager.recording_client("dev", &pin),
        Err(Unavailable::Disconnected)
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
    let read = read_now(&manager, None);
    manager.start_recording("dev".into(), read, "demo".into(), target, reply);

    assert!(answer.await.unwrap().is_err());
    assert!(!config.path().join("recordings.sqlite").exists());
}

/// What a start read on `dev` now is bound to, for the object with `uid`.
fn read_now(manager: &ClusterManager, uid: Option<&str>) -> crate::handle::RecordingRead {
    let slot = manager.cluster("dev").unwrap();
    let server = slot.info.server.clone().unwrap();
    crate::handle::RecordingRead {
        definition: manager.contexts.shown("dev", Some(&server)).definition,
        server,
        fingerprint: slot.fingerprint.expect("a whole definition"),
        uid: uid.map(str::to_owned),
    }
}

// A start for a server, a definition or a whole definition the context no longer has is refused
// and records nothing: the caller read its target from another cluster, or under another user,
// token, exec plugin or TLS setting on the same server.
#[tokio::test]
async fn a_start_for_another_server_or_definition_is_refused() {
    let plugin = token_plugin();
    let config = tempfile::tempdir().unwrap();
    let mut manager = set_manager(&plugin, config.path().to_owned(), "other");
    select_and_land(&mut manager, "dev").await;
    let now = read_now(&manager, Some("uid-p"));
    let pod = || RecordingTarget::Pod { name: "p".into() };

    let reads = [
        crate::handle::RecordingRead {
            server: "https://elsewhere.invalid".into(),
            ..now.clone()
        },
        crate::handle::RecordingRead {
            definition: now.definition.wrapping_add(1),
            ..now.clone()
        },
        crate::handle::RecordingRead {
            fingerprint: now.fingerprint.wrapping_add(1),
            ..now.clone()
        },
    ];
    for read in reads {
        let (reply, answer) = tokio::sync::oneshot::channel();
        manager.start_recording("dev".into(), read, "demo".into(), pod(), reply);
        let refused = answer.await.unwrap().unwrap_err();
        assert!(refused.contains("changed"), "{refused}");
    }
    assert!(!config.path().join("recordings.sqlite").exists());
}

// A manual start of a workload or pod without the uid it was read with is refused, as is one of
// a selector with one: a recording by name alone would follow whatever takes the name next.
#[tokio::test]
async fn a_start_without_the_objects_uid_is_refused() {
    let plugin = token_plugin();
    let config = tempfile::tempdir().unwrap();
    let mut manager = set_manager(&plugin, config.path().to_owned(), "other");
    select_and_land(&mut manager, "dev").await;
    let starts = [
        (RecordingTarget::Pod { name: "p".into() }, None),
        (RecordingTarget::Pod { name: "p".into() }, Some(" ")),
        (
            RecordingTarget::Workload {
                kind: "Deployment".into(),
                name: "web".into(),
            },
            None,
        ),
        (
            RecordingTarget::Selector {
                selector: "app=web".into(),
            },
            Some("uid-web"),
        ),
    ];
    for (target, uid) in starts {
        let (reply, answer) = tokio::sync::oneshot::channel();
        let read = read_now(&manager, uid);
        manager.start_recording("dev".into(), read, "demo".into(), target, reply);
        assert!(answer.await.unwrap().is_err());
    }
    assert!(!config.path().join("recordings.sqlite").exists());
}

// A pod read with one uid and found with another was replaced under its name: not recorded. The
// uid it was read with binds the recording's feeds, events and usage from the start.
#[test]
fn a_pod_is_bound_to_the_uid_it_was_read_with() {
    let mut expected = recordings::Expected {
        uid: Some("uid-a".into()),
        must_bind: true,
    };
    let pin = crate::logs::PodPin::default();
    assert!(expected.pod("p", Some("uid-b".into()), &pin).is_err());
    assert!(expected.pod("p", None, &pin).is_err());
    assert_eq!(pin.get(), None, "nothing is bound to a replacement");
    assert!(expected.pod("p", Some("uid-a".into()), &pin).is_ok());
    assert_eq!(pin.get(), Some(&Some("uid-a".to_owned())));
    // An automatic start is bound to the pod found when it starts.
    let mut automatic = recordings::Expected {
        uid: None,
        must_bind: false,
    };
    let found = crate::logs::PodPin::default();
    assert!(automatic.pod("p", Some("uid-b".into()), &found).is_ok());
    assert_eq!(found.get(), Some(&Some("uid-b".to_owned())));
    assert_eq!(automatic.uid.as_deref(), Some("uid-b"));
    // One that must be bound is refused when the pod says no uid.
    let mut by_hand = recordings::Expected {
        uid: None,
        must_bind: true,
    };
    assert!(by_hand.pod("p", None, &Default::default()).is_err());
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

async fn list(manager: &ClusterManager) -> Vec<crate::recordings::RecordingSummary> {
    let (reply, answer) = tokio::sync::oneshot::channel();
    manager.query_recordings(crate::recordings::Query::List, reply);
    match answer.await.unwrap().unwrap() {
        crate::recordings::Answer::List(listed) => listed,
        other => panic!("not a list: {other:?}"),
    }
}

// Review of #1309: a recording that ended names its server again, after a restart too, but only
// while its context is connected with exactly what it was recorded with. One made under the same
// context name on another connection names none.
#[tokio::test]
async fn an_ended_recording_names_its_server_only_on_the_connection_it_was_made_on() {
    let plugin = token_plugin();
    let config = tempfile::tempdir().unwrap();
    let mut manager = set_manager(&plugin, config.path().to_owned(), "other");
    let secret = crate::keyfile::load_or_make_key(config.path(), "recording-identity.key").unwrap();
    let keys = crate::keyfile::DigestKey::with_secret(&secret);
    select_and_land(&mut manager, "dev").await;
    let pin = manager.session_pin("dev");
    let (_, material) = manager.recording_client("dev", &pin).unwrap();
    let here = ConnectionIdentity::from_material(&keys, &material).unwrap();
    let recorder = Recorder::open(config.path().to_owned(), Retention::default())
        .await
        .unwrap();
    let ids = recorder
        .call(move |s| {
            [here, ConnectionIdentity::for_tests(9)].map(|identity| {
                s.set_enabled(&identity, "dev", true, 0).unwrap();
                let target = RecordingTarget::Pod { name: "p".into() };
                let id = s.start(&identity, "demo", &target, 0).unwrap();
                s.stop(id, 1).unwrap();
                id
            })
        })
        .await
        .unwrap();
    recorder.shutdown().await.unwrap();
    async fn servers(manager: &ClusterManager, ids: [RecordingId; 2]) -> [Option<String>; 2] {
        let listed = list(manager).await;
        ids.map(|id| {
            let summary = listed.iter().find(|s| s.id == id).expect("listed");
            assert!(summary.ended_ms.is_some());
            summary.server.clone()
        })
    }
    let server = manager.cluster("dev").unwrap().info.server.clone();
    assert!(server.is_some());

    assert_eq!(servers(&manager, ids).await, [server.clone(), None]);
    // The same through this run's own store, once it opened one.
    let (reply, answer) = tokio::sync::oneshot::channel();
    manager.star_recording(ids[0], true, reply);
    answer.await.unwrap().unwrap();
    assert_eq!(servers(&manager, ids).await, [server, None]);

    // Another user, token or TLS setting since: another connection.
    let slot = manager.cluster_mut("dev").unwrap();
    slot.fingerprint = slot.fingerprint.map(|f| f.wrapping_add(1));
    assert_eq!(servers(&manager, ids).await, [None, None]);

    let disconnected = set_manager(&plugin, config.path().to_owned(), "other");
    assert_eq!(servers(&disconnected, ids).await, [None, None]);
}

// The list reads an earlier run's store; with no store it is empty and makes none.
#[tokio::test]
async fn the_list_reads_the_store_and_makes_none() {
    let plugin = token_plugin();
    let empty = tempfile::tempdir().unwrap();
    let manager = set_manager(&plugin, empty.path().to_owned(), "other");
    assert_eq!(list(&manager).await, Vec::new());
    assert!(!empty.path().join("recordings.sqlite").exists());

    let config = tempfile::tempdir().unwrap();
    let id = recorded_earlier(config.path()).await;
    let manager = set_manager(&plugin, config.path().to_owned(), "other");
    let listed = list(&manager).await;
    assert_eq!(listed.len(), 1);
    assert_eq!((listed[0].id, listed[0].context.as_str()), (id, "dev"));
}

// Star and delete act on the store, opened for them when this run has not: starring shows in
// the list, and a deleted recording is gone from it.
#[tokio::test]
async fn a_recording_is_starred_then_deleted() {
    let plugin = token_plugin();
    let config = tempfile::tempdir().unwrap();
    let id = recorded_earlier(config.path()).await;
    let manager = set_manager(&plugin, config.path().to_owned(), "other");

    let (reply, answer) = tokio::sync::oneshot::channel();
    manager.star_recording(id, true, reply);
    answer.await.unwrap().unwrap();
    assert!(list(&manager).await[0].starred);

    let (reply, answer) = tokio::sync::oneshot::channel();
    manager.star_recording(RecordingId(id.0 + 100), true, reply);
    assert!(answer.await.unwrap().is_err(), "an unknown recording");

    let (reply, answer) = tokio::sync::oneshot::channel();
    manager.delete_recording(id, reply);
    answer.await.unwrap().unwrap();
    assert_eq!(list(&manager).await, Vec::new());
}

// A recording still running, or ending, is not deleted: its capture still writes to it.
#[tokio::test]
async fn a_running_recording_is_not_deleted() {
    let plugin = token_plugin();
    let config = tempfile::tempdir().unwrap();
    let id = recorded_earlier(config.path()).await;
    let manager = set_manager(&plugin, config.path().to_owned(), "other");
    let (stop, _stopped) = tokio::sync::oneshot::channel();
    let (_ended, ended_rx) = tokio::sync::watch::channel(None);
    manager.recordings_shared().running().insert(
        id,
        recordings::Entry {
            stop: Some(stop),
            ended: ended_rx,
            recording: running_of(id),
            object: Default::default(),
        },
    );

    let (reply, answer) = tokio::sync::oneshot::channel();
    manager.delete_recording(id, reply);

    let refused = answer.await.unwrap().unwrap_err();
    assert!(refused.contains("stop it"), "{refused}");
    assert_eq!(list(&manager).await.len(), 1);
}

// Another Flint process sharing the config directory keeps recording while this one lists and
// reads: browsing never opens the store for writing, so it never ends that recording.
#[tokio::test]
async fn browsing_leaves_another_process_recording_running() {
    let plugin = token_plugin();
    let config = tempfile::tempdir().unwrap();
    let mut other = crate::recordings::Store::open(config.path(), Retention::default()).unwrap();
    let identity = ConnectionIdentity::for_tests(1);
    other.set_enabled(&identity, "dev", true, 0).unwrap();
    let target = RecordingTarget::Pod { name: "p".into() };
    let id = other.start(&identity, "demo", &target, 0).unwrap();

    let manager = set_manager(&plugin, config.path().to_owned(), "other");
    assert_eq!(list(&manager).await[0].ended_ms, None);
    let (reply, answer) = tokio::sync::oneshot::channel();
    manager.read_recording(id, (i64::MIN, i64::MAX, 10), reply);
    assert!(answer.await.unwrap().is_ok());

    assert_eq!(other.info(id).unwrap().ended_ms, None);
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
            recording: running_of(id),
            object: Default::default(),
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
        max_pods: usize::MAX,
        pod_pin: Default::default(),
        earlier_left_out: 0,
        on_pause: Arc::new(|_| {}),
        told: Default::default(),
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

// A recording whose core went away ends as interrupted and its capture exits: whether its
// Stop sender was dropped without a Stop, or its manager no longer answers for a client. It is
// never left recording with nothing able to stop it, nor ended as if it had been stopped.
#[tokio::test]
async fn a_recording_whose_core_is_gone_ends_as_interrupted() {
    for manager_gone in [false, true] {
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
        let (stop, stopped) = tokio::sync::oneshot::channel::<()>();
        let (ended, mut told) = tokio::sync::watch::channel(None);
        shared.running().insert(
            id,
            recordings::Entry {
                stop: Some(stop),
                ended: told.clone(),
                recording: running_of(id),
                object: Default::default(),
            },
        );
        let clients: crate::recordings::capture::Clients = if manager_gone {
            Arc::new(|| Box::pin(async { Err(Unavailable::Gone) }))
        } else {
            Arc::new(|| Box::pin(async { Err(Unavailable::Disconnected) }))
        };
        let capture = Capture {
            id,
            identity,
            namespace: "demo".into(),
            watched: Watched::Pod("p".into()),
            recorder: recorder.clone(),
            clients,
            every: Duration::from_millis(20),
            max_pods: usize::MAX,
            pod_pin: Default::default(),
            earlier_left_out: 0,
            on_pause: Arc::new(|_| {}),
            told: Default::default(),
        };
        let running = shared.clone();
        let task =
            tokio::spawn(async move { running.run(id, capture, Vec::new(), stopped, ended).await });
        if !manager_gone {
            // As the core's own map goes: the entry and its sender, with no Stop sent.
            let entry = shared.running().remove(&id);
            drop(entry);
        }

        tokio::time::timeout(Duration::from_secs(5), task)
            .await
            .expect("the capture exits")
            .unwrap();
        assert_eq!(
            *told.wait_for(Option::is_some).await.unwrap(),
            Some(false),
            "not ended as stopped ({manager_gone})"
        );
        assert!(shared.running().is_empty());
        let info = recorder.call(move |s| s.info(id)).await.unwrap().unwrap();
        assert_eq!(
            info.ended_ms,
            Some(0),
            "ended at its last row ({manager_gone})"
        );
        let listed = recorder.call(|s| s.recordings()).await.unwrap().unwrap();
        assert!(
            listed.iter().any(|r| r.id == id && r.abandoned),
            "listed as interrupted ({manager_gone})"
        );
    }
}

// No more than the cap of recordings run at once; one that runs already still answers.
#[test]
fn recordings_past_the_cap_are_refused() {
    let shared = RecordingsShared::default();
    let mut kept = Vec::new();
    for n in 0..recordings::MAX_RECORDINGS {
        match shared.claim(running_of(RecordingId(n as i64 + 1)), &Default::default()) {
            recordings::Claim::New(stopped, ended) => kept.push((stopped, ended)),
            _ => panic!("room for recording {n}"),
        }
    }

    let past = shared.claim(running_of(RecordingId(100)), &Default::default());
    let again = shared.claim(running_of(RecordingId(1)), &Default::default());

    assert!(matches!(past, recordings::Claim::Full));
    assert!(matches!(again, recordings::Claim::Running));
}

// A start is answered with a running recording only when both are bound to the same object: not
// with one bound to an earlier object of the same name, nor with one bound to none, which
// follows whatever has the name.
#[test]
fn a_running_recording_answers_only_a_start_of_its_own_object() {
    let shared = RecordingsShared::default();
    let bound = crate::logs::PodPin::default();
    let _ = bound.set(Some("uid-a".into()));
    let unbound = crate::logs::PodPin::default();
    let _kept = [
        shared.claim(running_of(RecordingId(1)), &bound),
        shared.claim(running_of(RecordingId(2)), &unbound),
    ];
    let read_on = |uid: Option<&str>| recordings::Expected {
        uid: uid.map(Into::into),
        must_bind: false,
    };

    assert!(
        read_on(Some("uid-b"))
            .same_object(&shared, RecordingId(1))
            .is_err()
    );
    assert!(
        read_on(Some("uid-a"))
            .same_object(&shared, RecordingId(1))
            .is_ok()
    );
    assert!(
        read_on(Some("uid-b"))
            .same_object(&shared, RecordingId(2))
            .is_err(),
        "an unbound recording may record a replacement"
    );
    assert!(read_on(None).same_object(&shared, RecordingId(1)).is_err());
    assert!(read_on(None).same_object(&shared, RecordingId(2)).is_ok());
}

// A server or proxy that echoes a credential in its error never has it shown.
#[test]
fn a_pod_read_error_is_redacted() {
    let status = kube::core::Status::failure(
        "denied: Authorization: Bearer s3cr3t-t0ken-value-0123",
        "Forbidden",
    )
    .with_code(403);
    let error = kube::Error::Api(status.boxed());

    let shown = recordings::read_error("p", error);

    assert!(!shown.contains("s3cr3t"), "{shown}");
    assert!(shown.contains("\"p\""), "{shown}");
}

// A read asks for at most the cap of rows, however many it asks for.
#[tokio::test]
async fn a_read_returns_at_most_the_cap() {
    let dir = tempfile::tempdir().unwrap();
    let recorder = Recorder::open(dir.path().to_owned(), Retention::default())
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
    let source = crate::recordings::LogSource::new("p", "app");
    let now = k8s_openapi::jiff::Timestamp::now().as_millisecond();
    let lines = (0..crate::recordings::MAX_READ_ROWS + 1)
        .map(|i| source.row(now + i as i64, "line".into(), false))
        .collect();
    let batch = crate::recordings::Batch {
        lines,
        ..Default::default()
    };
    let read = recorder
        .call(move |s| {
            s.append(id, &identity, batch)?;
            s.contents(id, i64::MIN, i64::MAX, usize::MAX)
        })
        .await
        .unwrap()
        .unwrap();

    assert_eq!(read.lines.len(), crate::recordings::MAX_READ_ROWS);
}

// covers UP-111: an automatic recording reads the workload from the backfill on, following, and
// each culprit's failed instance once, pinned to the pod it crashed in: a pod replaced under the
// same name is refused, not read.
#[test]
fn feeds_read_the_backfill_and_each_failed_instance_once() {
    use crate::logs::{LogSince, LogSubject};
    use crate::recordings::trigger::Culprit;
    let target = RecordingTarget::Workload {
        kind: "Deployment".into(),
        name: "api".into(),
    };
    let (subject, _) = super::recordings::subject_of("shop", &target).unwrap();
    let since = jiff::Timestamp::from_second(1_000).unwrap();
    let reading = super::recordings::Reading {
        since,
        max_pods: 10,
        previous: vec![
            Culprit {
                pod: "api-7d-x".into(),
                pod_uid: Some("uid-x".into()),
                container: "app".into(),
            },
            Culprit {
                pod: "api-7d-y".into(),
                pod_uid: None,
                container: "app".into(),
            },
        ],
    };
    let plans =
        super::recordings::feed_plans(&subject, &[], &reading, &crate::logs::PodPin::default());
    assert_eq!(plans.len(), 3);

    let workload = &plans[0];
    assert_eq!(workload.subject, subject);
    let options = &workload.read.options;
    assert!(options.follow && !options.previous);
    assert_eq!(options.since, Some(LogSince::Time(since)));
    assert!(workload.earlier.is_none());

    let failed = &plans[1];
    let LogSubject::Pod(pod) = &failed.subject else {
        panic!("one pod's container");
    };
    assert_eq!(
        (
            pod.namespace.as_str(),
            pod.pod.as_str(),
            pod.container.as_deref()
        ),
        ("shop", "api-7d-x", Some("app"))
    );
    let options = &failed.read.options;
    assert!(options.previous && !options.follow, "read once");
    assert_eq!(options.since, Some(LogSince::Time(since)));
    assert_eq!(failed.read.pod_pin.get(), Some(&Some("uid-x".to_owned())));
    assert_eq!(failed.earlier, Some(("api-7d-x".into(), "app".into())));

    // Without a uid, nothing is pinned ahead: the read pins the pod it finds first.
    assert_eq!(plans[2].read.pod_pin.get(), None);
}

// A single pod's container feeds share one pin with its events and usage: they all follow the
// uid whichever of them found the pod first, so a pod replaced under the same name between two
// lookups is never mixed in.
#[test]
fn a_pods_feeds_share_the_recordings_uid_pin() {
    use crate::logs::{LogSubject, LogTarget};
    let subject = LogSubject::Pod(LogTarget {
        namespace: "shop".into(),
        pod: "db-0".into(),
        container: None,
    });
    let reading = super::recordings::Reading {
        since: jiff::Timestamp::from_second(1_700_000_000).unwrap(),
        max_pods: 10,
        previous: Vec::new(),
    };
    let pin = crate::logs::PodPin::default();
    let containers = ["app".to_owned(), "sidecar".to_owned()];
    let plans = super::recordings::feed_plans(&subject, &containers, &reading, &pin);
    assert_eq!(plans.len(), 2);
    for plan in &plans {
        assert!(
            Arc::ptr_eq(&plan.read.pod_pin, &pin),
            "one pin for every container"
        );
    }
    // The telemetry finds the pod first: the feeds read that pod and no other.
    let pods = crate::recordings::capture::single_pod("db-0", &pin, Some(Some("uid-a".into())));
    assert_eq!(pods.uids.len(), 1);
    assert_eq!(plans[1].read.pod_pin.get(), Some(&Some("uid-a".to_owned())));
}

/// What the running map publishes for recording `id`.
fn running_of(id: RecordingId) -> crate::recordings::RunningRecording {
    crate::recordings::RunningRecording {
        id,
        context: "dev".into(),
        server: "s".into(),
        namespace: "demo".into(),
        target: RecordingTarget::Pod { name: "p".into() },
        object: None,
        paused: None,
    }
}

// #1264: the running recordings are published as soon as one is claimed and as soon as its
// capture ends, whatever ended it, so every screen shows it without asking.
#[tokio::test]
async fn running_recordings_are_published_as_they_start_and_end() {
    let config = tempfile::tempdir().unwrap();
    let shared = RecordingsShared::default();
    let mut published = shared.watch();
    assert!(published.borrow_and_update().is_empty());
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

    let recordings::Claim::New(stopped, ended) = shared.claim(running_of(id), &Default::default())
    else {
        panic!("claimed");
    };
    assert!(published.has_changed().unwrap(), "a start is sent at once");
    assert_eq!(&**published.borrow_and_update(), &[running_of(id)][..]);

    // The capture ends by itself: it cannot reach the cluster, and its context is gone.
    let capture = Capture {
        id,
        identity,
        namespace: "demo".into(),
        watched: Watched::Pod("p".into()),
        recorder: recorder.clone(),
        clients: Arc::new(|| Box::pin(async { Err(Unavailable::Ended) })),
        every: Duration::from_millis(20),
        max_pods: usize::MAX,
        pod_pin: Default::default(),
        earlier_left_out: 0,
        on_pause: Arc::new(|_| {}),
        told: Default::default(),
    };
    let _kept = stopped;
    let (_stop, never) = tokio::sync::oneshot::channel();
    shared.run(id, capture, Vec::new(), never, ended).await;

    assert!(published.has_changed().unwrap(), "an end is sent at once");
    assert!(published.borrow_and_update().is_empty());
}

// #1264: a recording whose capture ended here while the store could not take its end lists as
// interrupted, not running, though the file still has it open.
#[test]
fn a_recording_whose_end_was_not_stored_lists_as_interrupted() {
    let shared = RecordingsShared::default();
    let open = crate::recordings::RecordingSummary {
        id: RecordingId(7),
        cluster: 1,
        context: "dev".into(),
        namespace: "demo".into(),
        target: RecordingTarget::Pod { name: "p".into() },
        started_ms: 0,
        ended_ms: None,
        starred: false,
        paused: false,
        bytes: 0,
        server: None,
        object: None,
        abandoned: false,
        uncaptured: Default::default(),
    };
    let listed = |shared: &RecordingsShared| match shared
        .with_servers(crate::recordings::Answer::List(vec![open.clone()]))
    {
        crate::recordings::Answer::List(listed) => listed,
        other => panic!("not a list: {other:?}"),
    };
    assert!(
        listed(&shared)[0].running(),
        "another Flint's, as far as this one knows"
    );
    shared.unstored().insert(RecordingId(7));
    let summary = &listed(&shared)[0];
    assert!(summary.abandoned && !summary.running());
}

// #1264: an end not stored is stored before the next start, Stop or delete, so no start is given
// the open row back and Delete finds it ended; a recording claimed since is never ended.
#[test]
fn an_unstored_end_is_stored_before_the_next_write_but_never_a_running_ones() {
    let dir = tempfile::tempdir().unwrap();
    let mut store = crate::recordings::Store::open(dir.path(), Retention::default()).unwrap();
    let identity = ConnectionIdentity::for_tests(1);
    store.set_enabled(&identity, "dev", true, 0).unwrap();
    let left = store
        .start(
            &identity,
            "demo",
            &RecordingTarget::Pod { name: "a".into() },
            5,
        )
        .unwrap();
    let live = store
        .start(
            &identity,
            "demo",
            &RecordingTarget::Pod { name: "b".into() },
            5,
        )
        .unwrap();
    let shared = RecordingsShared::default();
    shared.unstored().extend([left, live]);
    let recordings::Claim::New(..) = shared.claim(running_of(live), &Default::default()) else {
        panic!("claimed");
    };

    shared.end_unstored(&mut store).unwrap();
    assert_eq!(
        store.info(left).unwrap().ended_ms,
        Some(5),
        "at the last it stored"
    );
    assert_eq!(
        store.info(live).unwrap().ended_ms,
        None,
        "a running one goes on"
    );
    assert_eq!(*shared.unstored(), [live].into());
    let again = store
        .start(
            &identity,
            "demo",
            &RecordingTarget::Pod { name: "a".into() },
            9,
        )
        .unwrap();
    assert_ne!(again, left, "a new recording, not the open row");
    store.delete(left).unwrap();
}

// #1264: a start does not go on when the end left unstored can't be stored first: it could be
// given that open row back. Once the end is stored, the start is a new recording.
#[test]
fn a_start_fails_while_an_unstored_end_cannot_be_stored() {
    let dir = tempfile::tempdir().unwrap();
    let mut store = crate::recordings::Store::open(dir.path(), Retention::default()).unwrap();
    let identity = ConnectionIdentity::for_tests(1);
    let target = RecordingTarget::Pod { name: "a".into() };
    store.set_enabled(&identity, "dev", true, 0).unwrap();
    let left = store.start(&identity, "demo", &target, 5).unwrap();
    let shared = RecordingsShared::default();
    shared.unstored().insert(left);
    // Ending a recording fails, as when the store can't take the write.
    let other =
        rusqlite::Connection::open(dir.path().join(crate::recordings::DATABASE_FILE)).unwrap();
    other
        .execute_batch(
            "CREATE TRIGGER no_end BEFORE UPDATE OF ended_ms ON recordings
             WHEN NEW.ended_ms IS NOT NULL BEGIN SELECT RAISE(ABORT, 'refused'); END;",
        )
        .unwrap();

    let refused = shared.start_row(&mut store, &identity, "dev", "demo", &target, 9);
    assert!(refused.is_err(), "no start: {refused:?}");
    assert_eq!(store.info(left).unwrap().ended_ms, None);
    assert_eq!(*shared.unstored(), [left].into(), "tried again later");

    other.execute_batch("DROP TRIGGER no_end;").unwrap();
    let started = shared
        .start_row(&mut store, &identity, "dev", "demo", &target, 9)
        .unwrap();
    assert_ne!(started, left, "a new recording, not the open row");
    assert!(store.info(left).unwrap().ended_ms.is_some());
    assert!(shared.unstored().is_empty());
}

// #1271: a start refused because as many recordings as may run are running leaves no row, so
// Recordings lists what it listed before. One that runs already still answers.
#[test]
fn a_start_refused_for_capacity_leaves_no_row() {
    let dir = tempfile::tempdir().unwrap();
    let mut store = crate::recordings::Store::open(dir.path(), Retention::default()).unwrap();
    let shared = RecordingsShared::default();
    let starting = |name: String| recordings::Starting {
        identity: ConnectionIdentity::for_tests(1),
        recording: crate::recordings::RunningRecording {
            target: RecordingTarget::Pod { name },
            ..running_of(RecordingId(0))
        },
        object: Default::default(),
    };
    let mut kept = Vec::new();
    for n in 0..recordings::MAX_RECORDINGS {
        match shared.start_claim(&mut store, &starting(format!("p{n}")), 1) {
            Ok((id, recordings::Claim::New(stopped, ended))) => kept.push((id, stopped, ended)),
            _ => panic!("room for recording {n}"),
        }
    }
    let ids = |store: &crate::recordings::Store| {
        let listed = store.recordings().unwrap();
        assert!(listed.iter().all(|r| r.ended_ms.is_none()), "all running");
        listed.iter().map(|r| r.id).collect::<Vec<_>>()
    };
    let before = ids(&store);
    assert_eq!(before.len(), recordings::MAX_RECORDINGS);

    let ninth = shared.start_claim(&mut store, &starting("ninth".into()), 2);
    let again = shared.start_claim(&mut store, &starting("p0".into()), 2);

    assert!(matches!(ninth, Ok((_, recordings::Claim::Full))));
    assert_eq!(ids(&store), before, "no row left by the refused start");
    assert!(matches!(again, Ok((id, recordings::Claim::Running)) if id == kept[0].0));
    assert_eq!(shared.running().len(), recordings::MAX_RECORDINGS);
}

// #1271: a refused start whose row the store can't end leaves it as one whose end is not
// stored: listed as interrupted, never as recording, and ended before the next start, which is
// never given it back.
#[test]
fn a_refused_start_whose_row_cannot_be_ended_is_left_unstored() {
    let dir = tempfile::tempdir().unwrap();
    let mut store = crate::recordings::Store::open(dir.path(), Retention::default()).unwrap();
    let shared = RecordingsShared::default();
    let starting = |name: &str| recordings::Starting {
        identity: ConnectionIdentity::for_tests(1),
        recording: crate::recordings::RunningRecording {
            target: RecordingTarget::Pod { name: name.into() },
            ..running_of(RecordingId(0))
        },
        object: Default::default(),
    };
    let _kept: Vec<_> = (0..recordings::MAX_RECORDINGS)
        .map(|n| {
            shared.claim(
                running_of(RecordingId(1000 + n as i64)),
                &Default::default(),
            )
        })
        .collect();
    // Ending a recording fails, as when the store can't take the write.
    let other =
        rusqlite::Connection::open(dir.path().join(crate::recordings::DATABASE_FILE)).unwrap();
    other
        .execute_batch(
            "CREATE TRIGGER no_end BEFORE UPDATE OF ended_ms ON recordings
             WHEN NEW.ended_ms IS NOT NULL BEGIN SELECT RAISE(ABORT, 'refused'); END;",
        )
        .unwrap();

    let Ok((left, recordings::Claim::Full)) = shared.start_claim(&mut store, &starting("a"), 1)
    else {
        panic!("refused for capacity");
    };
    assert_eq!(*shared.unstored(), [left].into());
    let listed = shared.with_servers(crate::recordings::Answer::List(store.recordings().unwrap()));
    let crate::recordings::Answer::List(listed) = listed else {
        panic!("a list");
    };
    assert!(
        listed.iter().all(|r| r.id != left || r.abandoned),
        "interrupted"
    );

    other.execute_batch("DROP TRIGGER no_end;").unwrap();
    let again = shared.start_claim(&mut store, &starting("a"), 2);
    assert!(matches!(again, Ok((id, recordings::Claim::Full)) if id != left));
    assert!(
        store.info(left).unwrap().ended_ms.is_some(),
        "ended before the start"
    );
    assert!(shared.unstored().is_empty());
    let ids: Vec<_> = store.recordings().unwrap().iter().map(|r| r.id).collect();
    assert_eq!(ids, [left], "the new start left no row");
}
