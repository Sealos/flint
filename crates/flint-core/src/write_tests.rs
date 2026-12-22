use kube::api::ApiResource;
use serde_json::json;

use super::*;

fn target() -> WriteTarget {
    WriteTarget {
        cluster: "dev".into(),
        server: Some("https://example.invalid:6443".to_owned()),
        kind: KindId::new("apps", "deployments"),
        namespace: Some("demo".to_owned()),
        name: "web".to_owned(),
        uid: Some("uid-1".to_owned()),
        resource_version: Some("10".to_owned()),
    }
}

fn kind() -> KindInfo {
    KindInfo {
        resource: ApiResource {
            group: "apps".into(),
            version: "v1".into(),
            api_version: "apps/v1".into(),
            kind: "Deployment".into(),
            plural: "deployments".into(),
        },
        singular: "deployment".into(),
        short_names: Vec::new(),
        scale: Default::default(),
        namespaced: true,
        verbs: Vec::new(),
    }
}

const EDIT: &str =
    "apiVersion: apps/v1\nkind: Deployment\nmetadata:\n  name: web\nspec:\n  replicas: 2\n";

#[test]
fn an_edit_is_pinned_to_the_reviewed_object_and_version() {
    let body = edit_body(EDIT, &kind(), &target()).unwrap();
    assert_eq!(body["metadata"]["namespace"], "demo");
    assert_eq!(body["metadata"]["uid"], "uid-1");
    assert_eq!(body["metadata"]["resourceVersion"], "10");
    assert_eq!(body["spec"]["replicas"], 2);
}

#[test]
fn an_edit_cannot_change_which_object_it_is() {
    for (from, to, field) in [
        ("name: web", "name: other", "name"),
        ("kind: Deployment", "kind: StatefulSet", "kind"),
        ("apps/v1", "apps/v2", "apiVersion"),
        ("name: web", "name: web\n  namespace: prod", "namespace"),
        ("name: web", "name: web\n  uid: uid-2", "uid"),
    ] {
        let yaml = EDIT.replace(from, to);
        assert_eq!(
            edit_body(&yaml, &kind(), &target()).unwrap_err(),
            WriteError::IdentityChanged(field),
            "{field}"
        );
    }
}

#[test]
fn an_edit_at_another_version_is_a_conflict() {
    let yaml = EDIT.replace("name: web", "name: web\n  resourceVersion: \"9\"");
    assert_eq!(
        edit_body(&yaml, &kind(), &target()).unwrap_err(),
        WriteError::Conflict
    );
}

#[test]
fn text_that_is_not_an_object_is_refused() {
    for yaml in ["- a\n- b\n", "just text", "a: [unclosed"] {
        assert!(
            matches!(
                edit_body(yaml, &kind(), &target()),
                Err(WriteError::InvalidYaml(_) | WriteError::IdentityChanged(_))
            ),
            "{yaml}"
        );
    }
}

#[test]
fn a_review_binds_to_the_live_object() {
    let live = json!({"metadata": {"uid": "uid-1", "resourceVersion": "10"}});
    let unset = WriteTarget {
        uid: None,
        resource_version: None,
        ..target()
    };
    assert_eq!(bound_to_live(unset, &live).unwrap(), target());
    let replaced = json!({"metadata": {"uid": "uid-2", "resourceVersion": "10"}});
    assert_eq!(
        bound_to_live(target(), &replaced).unwrap_err(),
        WriteError::Replaced
    );
    let newer = json!({"metadata": {"uid": "uid-1", "resourceVersion": "11"}});
    assert_eq!(
        bound_to_live(target(), &newer).unwrap_err(),
        WriteError::Conflict
    );
}

fn reviewed() -> ReviewedEdit {
    ReviewedEdit {
        bound: target(),
        pin: crate::recheck::ContextHistory::default().pin("dev", None),
        credential: crate::credential::CredentialBinding::for_tests(),
        body: json!({"data": {"password": "aHVudGVyMg=="}}),
        secret: true,
        creates: false,
        stops: WorkloadStop::No,
        reviewed_spec: None,
        reviewed_metadata: None,
        spec_change: SpecChange::Nothing,
        secret_data: Vec::new(),
        before: String::new(),
        after: String::new(),
    }
}

// covers #1073: an apply's review says whether it changes the pod template, only counts, or
// nothing of the spec, so a rollout is followed only after a change that rolls out.
#[test]
fn the_spec_change_of_an_apply_is_read_from_the_live_object_and_its_dry_run() {
    let live = json!({"metadata": {"labels": {"a": "1"}},
        "spec": {"replicas": 2, "template": {"spec": {"containers": [{"image": "web:1"}]}}}});
    let mut labelled = live.clone();
    labelled["metadata"]["labels"]["a"] = json!("2");
    assert_eq!(spec_change(&live, &labelled), SpecChange::Nothing);
    let mut scaled = live.clone();
    scaled["spec"]["replicas"] = json!(3);
    assert_eq!(spec_change(&live, &scaled), SpecChange::Counts);
    let mut image = live.clone();
    image["spec"]["template"]["spec"]["containers"][0]["image"] = json!("web:2");
    assert_eq!(spec_change(&live, &image), SpecChange::Template);
}

#[test]
fn a_review_is_refused_for_any_other_target() {
    let intent = |target| WriteIntent {
        target,
        action: WriteAction::ApplyYaml(reviewed()),
    };
    assert_eq!(check_bound(&intent(target())), Ok(()));
    let others = [
        WriteTarget {
            cluster: "prod".into(),
            ..target()
        },
        WriteTarget {
            server: Some("https://other.invalid".to_owned()),
            ..target()
        },
        WriteTarget {
            kind: KindId::new("apps", "statefulsets"),
            ..target()
        },
        WriteTarget {
            namespace: Some("prod".to_owned()),
            ..target()
        },
        WriteTarget {
            name: "other".to_owned(),
            ..target()
        },
        WriteTarget {
            uid: Some("uid-2".to_owned()),
            ..target()
        },
        WriteTarget {
            resource_version: Some("11".to_owned()),
            ..target()
        },
    ];
    for other in others {
        assert_eq!(
            check_bound(&intent(other.clone())),
            Err(WriteError::ReviewMismatch),
            "{other:?}"
        );
    }
}

#[test]
fn a_reviewed_edit_does_not_print_its_body() {
    let text = format!("{:?}", reviewed());
    assert!(!text.contains("aHVudGVyMg"), "{text}");
}

#[test]
fn a_review_shows_no_secret_values_status_or_managed_fields() {
    let secret = json!({
        "apiVersion": "v1",
        "kind": "Secret",
        "metadata": {"name": "s", "managedFields": [{"manager": "x"}]},
        "data": {"password": "aHVudGVyMg=="},
        "status": {"phase": "x"},
    });
    let shown = render(&shown_value(&secret, false)).unwrap();
    assert!(!shown.contains("aHVudGVyMg"), "{shown}");
    assert!(shown.contains("password"), "{shown}");
    assert!(
        !shown.contains("managedFields") && !shown.contains("status"),
        "{shown}"
    );
}

#[test]
fn a_rotated_secret_value_shows_as_changed_without_its_value() {
    let secret = |password: &str| {
        json!({
            "apiVersion": "v1",
            "kind": "Secret",
            "metadata": {"name": "s"},
            "data": {"password": password, "user": "YWRtaW4="},
        })
    };
    let shown = shown_after(&secret("b2xk"), &secret("bmV3"), false).unwrap();
    assert!(shown.contains(HIDDEN_CHANGED), "{shown}");
    assert_eq!(shown.matches(HIDDEN_CHANGED).count(), 1, "{shown}");
    assert!(
        !shown.contains("bmV3") && !shown.contains("b2xk"),
        "{shown}"
    );
}

#[test]
fn an_edit_without_status_keeps_the_live_status() {
    let live = json!({"status": {"phase": "Ready"}});
    let mut body = json!({"spec": {}});
    keep_live_status(&mut body, &live);
    assert_eq!(body["status"]["phase"], "Ready");
}

// A kind without a status subresource takes `status` in a `PUT`: the review shows it then.
#[test]
fn a_review_shows_status_only_when_the_write_changes_it() {
    let live = json!({"spec": {"a": 1}, "status": {"phase": "Ready"}});
    let untouched = json!({"spec": {"a": 2}, "status": {"phase": "Ready"}});
    assert_eq!(status_shown(&untouched, &live, &untouched), Ok(false));
    let typed = json!({"spec": {"a": 1}, "status": {"phase": "Done"}});
    assert_eq!(status_shown(&typed, &live, &typed), Ok(true));
    let before = render(&shown_value(&live, true)).unwrap();
    let after = shown_after(&live, &typed, true).unwrap();
    assert!(
        before.contains("Ready") && after.contains("Done"),
        "{after}"
    );
    // No status before, one typed: shown as added.
    let bare = json!({"spec": {}});
    let added = json!({"spec": {}, "status": {"phase": "Done"}});
    assert_eq!(status_shown(&added, &bare, &added), Ok(true));
}

// A kind with a status subresource ignores `status` in a `PUT`: the dry run keeps the live one,
// and an edit that set another is refused rather than reviewed without it.
#[test]
fn a_status_the_server_does_not_take_is_refused() {
    let live = json!({"spec": {"a": 1}, "status": {"phase": "Ready"}});
    let typed = json!({"spec": {"a": 2}, "status": {"phase": "Done"}});
    let result = json!({"spec": {"a": 2}, "status": {"phase": "Ready"}});
    let refused = status_shown(&typed, &live, &result)
        .unwrap_err()
        .to_string();
    assert!(refused.contains("Remove status"), "{refused}");
    let removed = json!({"spec": {"a": 2}});
    assert!(status_shown(&removed, &live, &result).is_err());
}

#[test]
fn invalid_yaml_does_not_repeat_the_text() {
    let yaml = "apiVersion: v1\nkind: Secret\nstringData:\n  password: \"hunter2\n";
    let error = edit_body(yaml, &kind(), &target()).unwrap_err().to_string();
    assert!(!error.contains("hunter2"), "{error}");
}

fn secret_kind() -> KindInfo {
    KindInfo {
        resource: ApiResource {
            group: String::new(),
            version: "v1".into(),
            api_version: "v1".into(),
            kind: "Secret".into(),
            plural: "secrets".into(),
        },
        singular: "secret".into(),
        short_names: Vec::new(),
        namespaced: true,
        verbs: Vec::new(),
        scale: Default::default(),
    }
}

#[test]
fn a_secrets_invalid_yaml_names_only_where() {
    // A pasted credential as an unquoted key, twice: the parser's message would name it.
    let yaml = "apiVersion: v1\nkind: Secret\nmetadata:\n  name: web\nstringData:\n  \
                sk-live-4f9a2c: a\n  sk-live-4f9a2c: b\n";
    let error = edit_body(yaml, &secret_kind(), &target())
        .unwrap_err()
        .to_string();
    assert!(!error.contains("sk-live"), "{error}");
    assert!(error.contains("line 7"), "{error}");
}

#[test]
fn the_gitops_warning_comes_from_the_live_object() {
    let managed = json!({
        "apiVersion": "apps/v1",
        "kind": "Deployment",
        "metadata": {
            "name": "web",
            "namespace": "demo",
            "labels": {"kustomize.toolkit.fluxcd.io/name": "apps",
                       "kustomize.toolkit.fluxcd.io/namespace": "flux-system"},
        },
    });
    let warnings = warnings_for(&managed);
    assert!(
        matches!(&warnings[..], [WriteWarning::LikelyReverted(m)] if m.name == "apps"),
        "{warnings:?}"
    );
    assert!(warnings_for(&json!({"metadata": {"name": "web"}})).is_empty());
}

// covers UP-132: a Secret an ExternalSecret syncs warns from the live object's owner reference,
// so an edit that drops the reference cannot remove the warning; one it does not sync does not.
#[test]
fn the_external_secret_warning_comes_from_the_live_object() {
    let live = json!({"apiVersion": "v1", "kind": "Secret", "metadata": {
        "name": "db", "namespace": "demo",
        "ownerReferences": [{"apiVersion": "external-secrets.io/v1", "kind": "ExternalSecret",
                             "name": "db-creds", "uid": "u", "controller": true}],
    }, "data": {"password": "aHVudGVyMg=="}});
    let warnings = warnings_for(&live);
    assert!(
        matches!(&warnings[..], [WriteWarning::LikelyReverted(m)]
            if m.to_string() == "External Secrets: demo/db-creds"),
        "{warnings:?}"
    );
    assert!(!format!("{warnings:?}").contains("aHVudGVyMg"));
    let plain = json!({"kind": "Secret", "metadata": {"name": "db", "namespace": "demo"}});
    assert!(warnings_for(&plain).is_empty());
}

// covers UP-164: plain Helm does not put a change back, so its annotations give no warning, on
// an object or a Secret; a Flux HelmRelease's objects, which carry them too, still warn.
#[test]
fn a_plain_helm_release_gives_no_likely_reverted_warning() {
    let helm = json!({"meta.helm.sh/release-name": "web",
                      "meta.helm.sh/release-namespace": "shop"});
    let installed = json!({"apiVersion": "apps/v1", "kind": "Deployment", "metadata": {
        "name": "web", "namespace": "shop", "annotations": helm,
        "labels": {"app.kubernetes.io/managed-by": "Helm"},
    }});
    assert!(
        warnings_for(&installed).is_empty(),
        "{:?}",
        warnings_for(&installed)
    );
    let secret = json!({"apiVersion": "v1", "kind": "Secret", "metadata": {
        "name": "web", "namespace": "shop", "annotations": helm,
    }});
    assert!(warnings_for(&secret).is_empty());
    let flux = json!({"apiVersion": "apps/v1", "kind": "Deployment", "metadata": {
        "name": "web", "namespace": "shop", "annotations": helm,
        "labels": {"helm.toolkit.fluxcd.io/name": "web",
                   "helm.toolkit.fluxcd.io/namespace": "flux-system"},
    }});
    assert!(
        matches!(&warnings_for(&flux)[..], [WriteWarning::LikelyReverted(m)]
            if m.to_string() == "Flux HelmRelease: flux-system/web"),
        "{:?}",
        warnings_for(&flux)
    );
}

#[path = "write_timeout_tests.rs"]
mod timeout;

#[test]
fn a_write_error_shows_reduced_server_text() {
    let message = "denied: password \"hunter2-secret\" Authorization: Bearer abcdefghijklmnop";
    let status = serde_json::from_value(json!({
        "apiVersion": "v1", "kind": "Status", "status": "Failure",
        "code": 403, "reason": "Forbidden", "message": message,
    }))
    .unwrap();
    let text = write_error(kube::Error::Api(status)).to_string();
    assert!(!text.contains("hunter2-secret"), "{text}");
    assert!(!text.contains("abcdefghijklmnop"), "{text}");
}

#[test]
fn a_masked_looking_tracking_id_on_a_live_object_warns() {
    let live = json!({"apiVersion": "apps/v1", "kind": "Deployment", "metadata": {
        "name": "web", "namespace": "demo",
        "annotations": {"argocd.argoproj.io/tracking-id": "shop\u{2022}:apps/Deployment:demo/web"},
    }});
    assert_eq!(warnings_for(&live).len(), 1);
}

// A disconnect asked for while a write runs stops its next request at once, before the core
// has taken the command.
#[tokio::test]
async fn a_disconnect_asked_for_stops_the_next_request_before_the_core_runs_it() {
    let dir = tempfile::tempdir().unwrap();
    let core = CoreHandle::start(crate::CoreConfig {
        config_dir: dir.path().to_owned(),
        settings: crate::settings::Settings::default(),
        settings_error: None,
        kubeconfig_base: Vec::new(),
        home: None,
        watch_files: false,
        watch_timing: Default::default(),
    })
    .unwrap();
    let mut gate = RequestGate::new(core.clone(), &target());
    assert_eq!(gate.check_disconnects(), Ok(()));

    core.ask_disconnect_for_test("dev");

    let refused = WriteError::from(WriteRefusal::NotConnected {
        cluster: "dev".to_owned(),
    });
    assert_eq!(gate.check_disconnects(), Err(refused.clone()));
    assert_eq!(gate.client().await.err(), Some(refused.clone()));
    // A write started now waits for the core to run the disconnect, too.
    let later = RequestGate::new(core.clone(), &target());
    assert_eq!(later.check_disconnects(), Err(refused));
}

#[test]
fn a_manifest_leaves_out_what_one_cluster_owns() {
    let yaml = "apiVersion: v1\nkind: ConfigMap\nmetadata:\n  name: web\n  namespace: demo\n  uid: uid-a\n  resourceVersion: '7'\n  generation: 2\n  ownerReferences:\n  - uid: owner-a\n  labels:\n    app: web\ndata:\n  key: value\nstatus:\n  x: 1\n";
    let portable: Value = serde_saphyr::from_str(&portable_manifest(yaml).unwrap()).unwrap();
    assert_eq!(
        portable,
        json!({
            "apiVersion": "v1",
            "kind": "ConfigMap",
            "metadata": {"name": "web", "namespace": "demo", "labels": {"app": "web"}},
            "data": {"key": "value"},
        })
    );
    // Not YAML: left for the review to refuse in its own words.
    assert_eq!(portable_manifest("a: [").unwrap(), "a: [");
}

#[test]
fn a_service_manifest_leaves_out_its_addresses_unless_headless() {
    let service = |ip: &str| {
        format!(
            "apiVersion: v1\nkind: Service\nmetadata:\n  name: web\nspec:\n  clusterIP: {ip}\n  \
             clusterIPs:\n  - {ip}\n  ports:\n  - port: 80\n"
        )
    };
    let portable: Value =
        serde_saphyr::from_str(&portable_manifest(&service("10.0.0.7")).unwrap()).unwrap();
    assert_eq!(portable["spec"], json!({"ports": [{"port": 80}]}));
    let headless: Value =
        serde_saphyr::from_str(&portable_manifest(&service("None")).unwrap()).unwrap();
    assert_eq!(headless["spec"]["clusterIP"], "None");
    assert_eq!(headless["spec"]["clusterIPs"], json!(["None"]));
}

#[test]
fn a_replace_keeps_what_the_destination_gave_the_object() {
    let live = json!({
        "apiVersion": "v1",
        "kind": "Service",
        "metadata": {"name": "web", "ownerReferences": [{"uid": "owner-here"}]},
        "spec": {"clusterIP": "10.1.0.9", "clusterIPs": ["10.1.0.9"]},
    });
    let mut body = json!({
        "apiVersion": "v1",
        "kind": "Service",
        "metadata": {"name": "web"},
        "spec": {"ports": [{"port": 80}]},
    });
    keep_destination_owned(&mut body, &live);
    assert_eq!(
        body["metadata"]["ownerReferences"],
        json!([{"uid": "owner-here"}])
    );
    assert_eq!(body["spec"]["clusterIP"], "10.1.0.9");
    assert_eq!(body["spec"]["clusterIPs"], json!(["10.1.0.9"]));
    // What the manifest says itself stays: the server answers for a change it cannot make.
    let mut headless = json!({
        "apiVersion": "v1",
        "kind": "Service",
        "metadata": {"name": "web"},
        "spec": {"clusterIP": "None"},
    });
    keep_destination_owned(&mut headless, &live);
    assert_eq!(headless["spec"]["clusterIP"], "None");
    // Not a Service: only the owners.
    let mut config = json!({"apiVersion": "v1", "kind": "ConfigMap", "metadata": {"name": "web"}});
    keep_destination_owned(&mut config, &live);
    assert_eq!(
        config["metadata"]["ownerReferences"],
        json!([{"uid": "owner-here"}])
    );
    assert!(config.get("spec").is_none());
}

#[test]
fn only_a_manifest_for_an_unshown_object_creates() {
    let manifest = WriteProposal::ApplyManifest {
        yaml: String::new(),
    };
    let unshown = WriteTarget {
        uid: None,
        resource_version: None,
        ..target()
    };
    assert!(creates_when_absent(&unshown, &manifest));
    // An object that was shown and went away is gone, not created again.
    assert!(!creates_when_absent(&target(), &manifest));
    let edit = WriteProposal::ApplyYaml {
        yaml: String::new(),
    };
    assert!(!creates_when_absent(&unshown, &edit));
    assert!(!creates_when_absent(&unshown, &WriteProposal::Delete));
}

// covers #879: an apply keeps the spec its dry run stored to compare the write's with; a kind
// without a spec has none, and a dry run that showed none fails closed.
#[test]
fn an_apply_keeps_the_spec_its_dry_run_stored() {
    let spec = json!({"replicas": 2});
    assert_eq!(
        reviewed_spec(&json!({"spec": {"replicas": "2"}}), &json!({"spec": spec})),
        Some(spec)
    );
    assert_eq!(
        reviewed_spec(&json!({"data": {}}), &json!({"data": {}})),
        None
    );
    assert_eq!(
        reviewed_spec(&json!({"spec": {}}), &json!({})),
        Some(Value::Null)
    );
}

// covers #904: an apply's write is checked only on the labels and annotations it sets or
// removes: a webhook's stamp on a key it never names does not count as an alteration, a key it
// sets that the write lost does, and so does one it removes that the write put back.
#[test]
fn an_apply_checks_only_the_metadata_keys_it_sets_or_removes() {
    let object = |labels: Value, annotations: Value| json!({"metadata": {"name": "web", "labels": labels, "annotations": annotations}});
    let body = object(json!({"app": "web"}), json!({"note": "next"}));
    // Live has a label the apply leaves out, and a stamp the cluster puts back on each write.
    let live = object(
        json!({"app": "web", "old": "x"}),
        json!({"note": "kept", "stamp": "1"}),
    );
    let dry_run = object(json!({"app": "web"}), json!({"note": "next", "stamp": "2"}));
    let reviewed = reviewed_metadata(&body, Some(&live), &dry_run);

    // A new stamp, and a key never named, are not the apply's.
    let healthy = object(
        json!({"app": "web", "team": "a"}),
        json!({"note": "next", "stamp": "3", "other": "y"}),
    );
    assert!(altered_metadata(&reviewed, &healthy).is_empty());

    let stripped = object(json!({"app": "web", "old": "x"}), json!({"stamp": "3"}));
    assert_eq!(
        altered_metadata(&reviewed, &stripped),
        ["label old", "annotation note"]
    );
    assert_eq!(
        altered_text(&altered_metadata(&reviewed, &stripped)),
        "the cluster stored the change but altered label old, annotation note (an admission \
         webhook?)"
    );
    // A create has no live object: only what it sets.
    let created = reviewed_metadata(&body, None, &dry_run);
    assert_eq!(altered_metadata(&created, &stripped), ["annotation note"]);
    assert!(altered_metadata(&created, &json!({})).len() == 2);
}

// covers UP-53: an apply stops a workload when the object its dry run stored asks for 0
// replicas and the live one for another count, whatever the YAML typed said: a count the
// server defaulted or an admission webhook set counts, and a workload already at 0 is not
// stopped again. A KEDA hold at 0 set by YAML stops it too, also on a new target or when it is
// created. A count that can't be located leaves a change to `spec` unverified.
#[test]
fn an_apply_to_zero_replicas_is_read_from_the_reviewed_object() {
    use WorkloadStop::{No, Unverified, Yes};
    let deployments = KindId::new("apps", "deployments");
    let built_in = crate::action_kinds::ScalePaths::built_in();
    let at = |replicas: Value| json!({"spec": {"replicas": replicas}});
    let stops = |live: Value, reviewed: Value| {
        stops_workload(&deployments, Some(&built_in), Some(&live), &reviewed)
    };
    assert_eq!(stops(at(json!(3)), at(json!(0))), Yes);
    assert_eq!(
        stops(json!({"spec": {}}), at(json!(0))),
        Yes,
        "no count read is not 0"
    );
    assert_eq!(stops(at(json!(3)), at(json!(2))), No);
    assert_eq!(stops(at(json!(0)), at(json!(0))), No, "already stopped");
    assert_eq!(
        stops(at(json!(3)), json!({"spec": {}})),
        No,
        "no count reviewed"
    );
    assert_eq!(
        stops_workload(&deployments, Some(&built_in), None, &at(json!(0))),
        No,
        "a workload created at 0 stops nothing that ran"
    );
    // A Job stops at parallelism 0.
    let jobs = KindId::new("batch", "jobs");
    let job = |n: u32| json!({"spec": {"parallelism": n}});
    let job_stops = |live: Value, reviewed: Value| {
        stops_workload(&jobs, Some(&built_in), Some(&live), &reviewed)
    };
    assert_eq!(job_stops(job(3), job(0)), Yes);
    assert_eq!(job_stops(job(3), job(1)), No);
    assert_eq!(job_stops(job(0), job(0)), No);
    // A custom resource is read at the paths its definition names.
    let widgets = KindId::new("example.dev", "widgets");
    let size_paths =
        crate::action_kinds::ScalePaths::from_crd(".spec.size", ".status.size").unwrap();
    let size = |n: u32| json!({"spec": {"size": n, "replicas": 5}});
    let widget = |paths, live: Value, reviewed: Value| {
        stops_workload(&widgets, paths, Some(&live), &reviewed)
    };
    assert_eq!(widget(Some(&size_paths), size(2), size(0)), Yes);
    assert_eq!(widget(Some(&size_paths), size(2), size(1)), No);
    // Paths not located: a change to its spec is unverified, a metadata-only change is not.
    assert_eq!(widget(None, size(2), size(1)), Unverified);
    let mut labelled = size(2);
    labelled["metadata"] = json!({"labels": {"team": "a"}});
    assert_eq!(widget(None, size(2), labelled), No);
    // A ScaledObject held at 0 by its annotation.
    let keda = KindId::new("keda.sh", "scaledobjects");
    let paused = |count: Option<&str>, target: &str| {
        let annotations = match count {
            Some(n) => json!({"autoscaling.keda.sh/paused-replicas": n}),
            None => json!({}),
        };
        json!({"metadata": {"annotations": annotations},
               "spec": {"scaleTargetRef": {"name": target}}})
    };
    let keda_stops = |live: Option<Value>, reviewed: Value| {
        stops_workload(&keda, Some(&built_in), live.as_ref(), &reviewed)
    };
    assert_eq!(
        keda_stops(Some(paused(None, "a")), paused(Some("0"), "a")),
        Yes
    );
    assert_eq!(
        keda_stops(Some(paused(Some("2"), "a")), paused(Some("0"), "a")),
        Yes
    );
    assert_eq!(
        keda_stops(Some(paused(Some("0"), "a")), paused(Some("0"), "a")),
        No,
        "already held at 0"
    );
    assert_eq!(
        keda_stops(Some(paused(Some("0"), "a")), paused(Some("0"), "b")),
        Yes,
        "a hold at 0 moved to another target stops it"
    );
    assert_eq!(
        keda_stops(Some(paused(None, "a")), paused(Some("2"), "a")),
        No
    );
    assert_eq!(
        keda_stops(None, paused(Some("0"), "a")),
        Yes,
        "created held at 0"
    );
    assert_eq!(keda_stops(None, paused(None, "a")), No);
}

// covers #1405: that a cluster serves no KEDA is said only when its discovery vouches for KEDA's
// group; one that failed to answer, or no discovery at all, leaves it not known.
#[test]
fn no_keda_is_claimed_only_when_discovery_vouches_for_it() {
    use crate::discovery::ClusterDiscovery;
    let missing = |incomplete: &[&str]| {
        let incomplete = incomplete.iter().map(|group| (*group).to_owned()).collect();
        ClusterDiscovery::with_incomplete_groups(vec![kind()], incomplete)
    };
    assert!(scaled_objects_in(Some(&missing(&[]))).is_none());
    assert!(scaled_objects_in(Some(&missing(&["metrics.k8s.io"]))).is_none());
    for unknown in [
        scaled_objects_in(Some(&missing(&["keda.sh"]))),
        scaled_objects_in(None),
    ] {
        let Some(Err(gap)) = unknown else {
            panic!("a gap");
        };
        assert_eq!(
            gap.to_string(),
            "whether the cluster serves KEDA is not known"
        );
    }
    let mut scaler = kind();
    scaler.resource.group = "keda.sh".into();
    scaler.resource.plural = "scaledobjects".into();
    let served = ClusterDiscovery::with_incomplete_groups(vec![scaler], vec!["keda.sh".to_owned()]);
    assert!(matches!(scaled_objects_in(Some(&served)), Some(Ok(_))));
}
