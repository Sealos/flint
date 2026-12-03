use std::collections::BTreeMap;
use std::io::Write as _;

use base64::Engine as _;
use serde_json::json;

use super::storage::{self, ItemMeta};
use super::*;

/// A record as Helm stores it: gzipped JSON, in base64.
fn stored_text(record: &serde_json::Value) -> Vec<u8> {
    gzipped(record.to_string().as_bytes())
}

fn gzipped(bytes: &[u8]) -> Vec<u8> {
    let mut encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
    encoder.write_all(bytes).unwrap();
    base64::engine::general_purpose::STANDARD
        .encode(encoder.finish().unwrap())
        .into_bytes()
}

fn release() -> ReleaseRef {
    ReleaseRef::new("web", "apps").unwrap()
}

fn full(record: &serde_json::Value) -> Full {
    storage::decode(&stored_text(record)).unwrap()
}

fn shown_for(query: &HelmQuery, record: &serde_json::Value) -> HelmOutput {
    shown(query, full(record)).unwrap()
}

fn meta(name: &str, namespace: &str, labels: &[(&str, &str)]) -> ItemMeta {
    let labels: BTreeMap<String, String> = labels
        .iter()
        .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
        .collect();
    serde_json::from_value(json!({"name": name, "namespace": namespace, "labels": labels})).unwrap()
}

fn stored(release: &str, namespace: &str, version: u64, status: &str) -> Stored {
    let version_text = version.to_string();
    Stored::of(
        Driver::Secrets,
        meta(
            &format!("sh.helm.release.v1.{release}.v{version}"),
            namespace,
            &[
                ("owner", "helm"),
                ("name", release),
                ("version", &version_text),
                ("status", status),
            ],
        ),
    )
    .unwrap()
}

#[test]
fn release_names_cannot_leave_their_path() {
    for (name, namespace) in [
        ("../secrets", "apps"),
        ("web", "a/b"),
        ("web/x", "apps"),
        ("", "apps"),
        ("web?x=1", "apps"),
        (&*"a".repeat(54), "apps"),
    ] {
        assert_eq!(
            ReleaseRef::new(name, namespace),
            Err(HelmError::InvalidRelease),
            "{name} {namespace}"
        );
    }
}

// Only an object whose labels and name agree on a valid release is read as one.
#[test]
fn a_storage_object_is_a_release_only_by_its_labels_and_name() {
    let labels = [
        ("owner", "helm"),
        ("name", "web"),
        ("version", "3"),
        ("status", "deployed"),
    ];
    let found = Stored::of(
        Driver::Secrets,
        meta("sh.helm.release.v1.web.v3", "apps", &labels),
    )
    .unwrap();
    assert_eq!(
        (found.release.as_str(), found.version, found.status.as_str()),
        ("web", 3, "deployed")
    );
    for (name, labels) in [
        // Another object's name.
        ("db-password", labels.to_vec()),
        // A name for another version.
        ("sh.helm.release.v1.web.v4", labels.to_vec()),
        // Not Helm's.
        (
            "sh.helm.release.v1.web.v3",
            vec![("owner", "me"), ("name", "web"), ("version", "3")],
        ),
        (
            "sh.helm.release.v1.web.v0",
            vec![("owner", "helm"), ("name", "web"), ("version", "0")],
        ),
        (
            "sh.helm.release.v1.Web.v3",
            vec![("owner", "helm"), ("name", "Web"), ("version", "3")],
        ),
    ] {
        assert_eq!(
            Stored::of(Driver::Secrets, meta(name, "apps", &labels)),
            None,
            "{name} {labels:?}"
        );
    }
}

#[test]
fn records_decode_gzipped_or_plain() {
    let record = json!({"name": "web", "version": 2, "info": {"status": "deployed"}});
    let gz: Full = storage::decode(&stored_text(&record)).unwrap();
    assert_eq!((gz.name.as_str(), gz.version), ("web", 2));
    // Helm before 3 compressed nothing.
    let plain = base64::engine::general_purpose::STANDARD.encode(record.to_string());
    let plain: Full = storage::decode(plain.as_bytes()).unwrap();
    assert_eq!(plain.info.status, "deployed");
    for bad in [&b"%%%"[..], b"", &gzipped(b"not json")] {
        assert_eq!(
            storage::decode::<Full>(bad).err(),
            Some(HelmError::BadOutput)
        );
    }
}

// A record that expands past the cap is refused, however well it compresses.
#[test]
fn a_record_past_the_cap_is_refused_as_it_decompresses() {
    let huge = format!(r#"{{"manifest":"{}"}}"#, "a".repeat(4096));
    let text = gzipped(huge.as_bytes());
    assert!(text.len() < 200, "it compresses: {}", text.len());
    assert_eq!(
        storage::decode_within::<Full>(&text, 1024).err(),
        Some(HelmError::OutputTooLarge)
    );
    assert!(storage::decode_within::<Full>(&text, 8192).is_ok());
    // Exactly at the cap is read.
    let exact = huge.len() as u64;
    assert!(storage::decode_within::<Full>(&text, exact).is_ok());
}

// A list row skips what it does not show: a chart's files and values are never kept.
#[test]
fn a_summary_keeps_only_what_a_row_shows() {
    let record = json!({
        "name": "web", "version": 1,
        "info": {"status": "deployed", "last_deployed": "2026-11-23T10:00:00Z",
                 "notes": "password is hunter2"},
        "chart": {"metadata": {"name": "web", "version": "1.0.0", "appVersion": "hunter-meta"},
                  "templates": [{"name": "x", "data": "aHVudGVy"}], "values": {"p": "hunter2"}},
        "config": {"password": "hunter2"},
        "manifest": "hunter2"
    });
    let summary: Summary = storage::decode(&stored_text(&record)).unwrap();
    let kept = format!("{summary:?}");
    for gone in ["hunter2", "aHVudGVy", "hunter-meta"] {
        assert!(!kept.contains(gone), "{gone} in {kept}");
    }
    assert_eq!(chart_label(summary.chart.as_ref()), "web-1.0.0");
    assert_eq!(chart_label(None), "");
}

// The newest revision of each release, as `helm list` shows them.
#[test]
fn the_list_takes_each_releases_newest_revision() {
    let newest = newest(vec![
        stored("web", "apps", 1, "superseded"),
        stored("web", "apps", 3, "failed"),
        stored("web", "apps", 2, "superseded"),
        stored("web", "other", 1, "pending-install"),
        stored("db", "apps", 4, "deployed"),
        stored("gone", "apps", 2, "uninstalled"),
    ]);
    let rows: Vec<_> = newest
        .iter()
        .map(|s| (s.release.as_str(), s.namespace.as_str(), s.version))
        .collect();
    assert_eq!(
        rows,
        [("db", "apps", 4), ("web", "apps", 3), ("web", "other", 1)]
    );
}

// Details keep what they show and read neither the notes nor the stored values.
#[test]
fn details_leave_out_notes_and_values() {
    let record = json!({
        "name": "web", "namespace": "apps", "version": 4,
        "info": {"status": "deployed", "description": "Upgrade complete",
                 "first_deployed": "a", "last_deployed": "b",
                 "notes": "password is hunter2"},
        "chart": {"metadata": {"name": "web", "version": "1.2.3", "appVersion": "9"}},
        "config": {"password": "hunter2"},
        "manifest": "secret"
    });
    let HelmOutput::Details(details) = shown_for(&HelmQuery::Details(release()), &record) else {
        panic!("details");
    };
    assert_eq!(details.revision, 4);
    assert_eq!(details.chart_version, "1.2.3");
    assert_eq!(details.description, "Deployed.");
    assert!(!format!("{details:?}").contains("hunter2"));
}

#[test]
fn values_hide_sensitive_keys_and_credential_shapes() {
    let masked = mask_values(json!({
        "image": {"tag": "1.2"},
        "auth": {"password": "hunter2", "enabled": true, "rootPassword": null},
        "api-key": 12345,
        "db": {"secret": {"nested": "deep-value"}},
        "url": "postgres://me:hunter3@db:5432/app",
        "tolerations": [{"key": "dedicated", "value": "web"}],
        "env": [{"name": "DB_PASSWORD", "value": "hunter4"}, {"name": "MODE", "value": "fast"}],
    }))
    .unwrap();
    for leaked in ["hunter2", "hunter3", "hunter4", "12345", "deep-value"] {
        assert!(!masked.contains(leaked), "{leaked} in {masked}");
    }
    for kept in ["1.2", "dedicated", "fast", "enabled: true"] {
        assert!(masked.contains(kept), "{kept} in {masked}");
    }
    assert_eq!(mask_values(serde_json::Value::Null).unwrap(), "");
}

// A release with no user-supplied values shows none, as `helm get values` does.
#[test]
fn a_release_without_values_shows_none() {
    let record = json!({"name": "web", "version": 1, "config": null});
    assert_eq!(
        shown_for(&HelmQuery::Values(release()), &record),
        HelmOutput::Text("".into())
    );
    let record = json!({"name": "web", "version": 1});
    assert_eq!(
        shown_for(&HelmQuery::Values(release()), &record),
        HelmOutput::Text("".into())
    );
}

#[test]
fn a_manifest_hides_secrets_and_withholds_what_it_cannot_parse() {
    let manifest = "---\n# Source: web/templates/secret.yaml\napiVersion: v1\nkind: Secret\n\
                    metadata:\n  name: web\n  annotations:\n    note: inner-copy\ndata:\n  \
                    password: aHVudGVyMg==\nstringData:\n  plain: hunter5\n---\n# Source: \
                    web/templates/deploy.yaml\napiVersion: apps/v1\nkind: Deployment\nmetadata:\n  \
                    name: web\nspec:\n  template:\n    spec:\n      volumes:\n      - secret:\n          \
                    secretName: web-tls\n      containers:\n      - name: app\n        env:\n        \
                    - name: API_TOKEN\n          value: hunter6\n        - name: MODE\n          \
                    value: fast\n---\n# Source: web/templates/config.yaml\napiVersion: v1\nkind: \
                    ConfigMap\nmetadata:\n  name: c\ndata:\n  db-password: hunter7\n  mode: slow\n\
                    ---\n# Source: web/templates/broken.yaml\nkey: [unclosed hunter8\n";
    let masked = mask_manifest(manifest);
    for leaked in [
        "aHVudGVyMg",
        "hunter5",
        "inner-copy",
        "hunter6",
        "hunter7",
        "hunter8",
    ] {
        assert!(!masked.contains(leaked), "{leaked} in {masked}");
    }
    for kept in [
        "# Source: web/templates/secret.yaml",
        "secretName: web-tls",
        "MODE",
        "fast",
        "mode: slow",
        "# Withheld",
        "# Source: web/templates/broken.yaml",
    ] {
        assert!(masked.contains(kept), "{kept} in {masked}");
    }
}

// A custom resource can hold a credential in any field; a reference to a Secret stays readable.
#[test]
fn a_custom_resource_hides_credential_fields_and_keeps_references() {
    let masked = mask_manifest(
        "apiVersion: example.com/v1\nkind: Database\nmetadata:\n  name: d\nspec:\n  \
         adminPassword: hunter10\n  apiToken: 998877\n  passwordSecretRef:\n    name: db-auth\n  \
         tokenSecretName: db-token\n  automountServiceAccountToken: true\n",
    );
    for leaked in ["hunter10", "998877"] {
        assert!(!masked.contains(leaked), "{leaked} in {masked}");
    }
    for kept in ["db-auth", "db-token", "automountServiceAccountToken: true"] {
        assert!(masked.contains(kept), "{kept} in {masked}");
    }
}

// Whatever sits under a credential field is hidden, and a reference to a Secret stays readable.
#[test]
fn a_sensitive_subtree_is_hidden_whole() {
    let masked = mask_manifest(
        "apiVersion: example.com/v1\nkind: Database\nmetadata:\n  name: d\nspec:\n  credentials:\n    \
         primary: hunter11\n    nested:\n    - deep: hunter12\n  imagePullSecrets:\n  - name: \
         pull-secret\n  volumes:\n  - secret:\n      secretName: web-tls\n",
    );
    for leaked in ["hunter11", "hunter12"] {
        assert!(!masked.contains(leaked), "{leaked} in {masked}");
    }
    for kept in ["pull-secret", "web-tls"] {
        assert!(masked.contains(kept), "{kept} in {masked}");
    }
}

#[test]
fn a_secret_inside_a_list_is_masked() {
    let masked = mask_manifest(
        "apiVersion: v1\nkind: List\nitems:\n- apiVersion: v1\n  kind: Secret\n  metadata:\n    \
         name: s\n  data:\n    anything: aHVudGVyOQ==\n",
    );
    assert!(!masked.contains("aHVudGVyOQ"), "{masked}");
}

// A value hidden in Values stays hidden where a template copied it into the manifest, in the
// same record.
#[test]
fn a_masked_value_does_not_reappear_in_the_manifest() {
    let encoded = base64::engine::general_purpose::STANDARD.encode("hunter-cross");
    let record = json!({
        "name": "web", "version": 1,
        "config": {"auth": {"password": "hunter-cross"}},
        "manifest": format!("apiVersion: v1\nkind: Pod\nmetadata:\n  name: p\n  labels:\n    \
                             hunter-cross: x\nspec:\n  args: [\"--login=hunter-cross\", \
                             \"{encoded}\"]\n"),
    });
    let HelmOutput::Text(text) = shown_for(&HelmQuery::Manifest(release()), &record) else {
        panic!("text");
    };
    assert!(!text.contains("hunter-cross"), "{text}");
    assert!(!text.contains(&encoded), "{text}");
}

// Everything Values hides is hidden elsewhere, a field that looks like a reference included.
#[test]
fn what_values_mask_is_what_a_manifest_hides() {
    let values =
        json!({"apiTokenName": "neutral-name", "url": "postgres://me:hunter3@db:5432/app"});
    let shown = mask_values(values.clone()).unwrap();
    assert!(!shown.contains("neutral-name"), "{shown}");

    let hidden = HiddenValues::from_values(&values);
    let masked = hidden.mask_manifest(
        "apiVersion: v1\nkind: ConfigMap\nmetadata:\n  name: c\ndata:\n  plain: neutral-name\n  \
         copy: postgres://me:hunter3@db:5432/app\n",
    );
    assert!(!masked.contains("neutral-name"), "{masked}");
    assert!(!masked.contains("hunter3"), "{masked}");
}

// Details scrub the chart's metadata against the values of their own revision.
#[test]
fn details_scrub_metadata_against_their_revisions_values() {
    let record = json!({
        "name": "web", "version": 7, "info": {"status": "deployed"},
        "chart": {"metadata": {"name": "web", "version": "1.0.0", "appVersion": "hunter-meta"}},
        "config": {"token": "hunter-meta"},
    });
    let HelmOutput::Details(details) = shown_for(&HelmQuery::Details(release()), &record) else {
        panic!("details");
    };
    assert_eq!(details.revision, 7);
    assert_eq!(details.app_version, MASK);
    assert_eq!(details.chart_version, "1.0.0");
    assert_eq!(
        (details.name.as_str(), details.namespace.as_str()),
        ("web", "apps")
    );
}

/// What details and history say of a release that failed with `reason`.
fn failure_shown(reason: &str) -> (String, String) {
    let record = json!({"name": "web", "info": {"status": "failed", "description": reason}});
    let HelmOutput::Details(details) = shown_for(&HelmQuery::Details(release()), &record) else {
        panic!("details");
    };
    (
        details.description.clone(),
        status_text("failed", reason, None),
    )
}

// A failed release shows Helm's reason, held to the rules for a server's error text.
#[test]
fn a_failure_reason_is_shown_after_redaction() {
    let plain = "Upgrade failed: timed out waiting for the condition";
    assert_eq!(
        failure_shown(plain),
        (format!("Failed: {plain}"), REASON_IN_DETAILS.to_owned())
    );

    let secret = "Upgrade failed: Secret \"db-creds\" is invalid: data.password: Bearer \
                  q9bearervalue, password=hunter2\nsecond line q9-second";
    let (shown, history) = failure_shown(secret);
    assert_eq!(history, REASON_IN_DETAILS);
    assert!(
        shown.starts_with("Failed: Upgrade failed: Secret"),
        "{shown}"
    );
    assert!(shown.ends_with(REASON_MASKED), "{shown}");
    for hidden in ["db-creds", "q9bearervalue", "hunter2", "q9-second"] {
        assert!(!shown.contains(hidden), "{hidden} in {shown}");
    }

    // A value in no recognised form still reads as it was: only shapes are hidden.
    let (details, _) = failure_shown("admission denied value q9-opaque");
    assert_eq!(details, "Failed: admission denied value q9-opaque");

    let (details, history) = failure_shown("  ");
    assert_eq!(details, "Failed. Helm stored no reason.");
    assert_eq!(history, REASON_IN_DETAILS);
    let (details, _) = failure_shown(&"x".repeat(1000));
    assert!(details.chars().count() < 320, "{details}");
}

// A failure reason quoting one of the release's own values: Details hides it with that
// revision's values.
#[test]
fn a_release_value_in_a_failure_reason_never_shows() {
    let reason = "admission webhook denied the request: s3cr3tV4lue is on the breach list";
    let record = json!({
        "name": "web", "version": 2,
        "info": {"status": "failed", "description": reason},
        "config": {"auth": {"password": "s3cr3tV4lue"}},
    });
    let HelmOutput::Details(details) = shown_for(&HelmQuery::Details(release()), &record) else {
        panic!("details");
    };
    assert!(
        !details.description.contains("s3cr3tV4lue"),
        "{}",
        details.description
    );
    assert!(
        details.description.ends_with(REASON_MASKED),
        "{}",
        details.description
    );
}

// Other statuses keep fixed words: their description is not a reason.
#[test]
fn other_statuses_show_fixed_words() {
    for (status, words) in [
        ("deployed", "Deployed."),
        ("superseded", "Replaced by a later revision."),
        ("pending-upgrade", "Upgrade in progress."),
        ("something-new", "No description."),
    ] {
        assert_eq!(status_text(status, "q9-said", None), words);
    }
}

#[test]
fn a_limited_view_says_what_it_read() {
    let one = LimitedView {
        read: vec!["apps".to_owned()],
        unread: 4,
    };
    assert_eq!(
        one.note(),
        "Limited view: this cluster's credentials may read Secrets only in the namespace apps, \
         so releases elsewhere are not shown."
    );
    let many = LimitedView {
        read: ["a", "b", "c", "d", "e"].map(str::to_owned).to_vec(),
        unread: 1,
    };
    assert!(
        many.note().contains("namespaces a, b, c and 2 more,"),
        "{}",
        many.note()
    );
}

// No error repeats what the server said.
#[test]
fn request_errors_are_classified_without_the_servers_words() {
    let api = |code: u16| {
        kube::Error::Api(Box::new(kube::core::Status {
            code,
            reason: "Reason".into(),
            message: "secrets \"q9-quoted\" is forbidden".into(),
            ..Default::default()
        }))
    };
    for (code, error) in [
        (403, HelmError::Forbidden),
        (401, HelmError::Unauthorized),
        (404, HelmError::NotFound),
        (500, HelmError::Failed(500)),
    ] {
        let classified = storage::read_error(&api(code));
        assert_eq!(classified, error);
        assert!(!classified.to_string().contains("q9-quoted"));
    }
}
