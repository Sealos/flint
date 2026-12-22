use std::collections::BTreeMap;
use std::io::Write as _;

use base64::Engine as _;
use serde_json::json;

use super::storage::{self, ItemMeta, MetaList};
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
    stored_in(Driver::Secrets, release, namespace, version, status)
}

fn stored_in(driver: Driver, release: &str, namespace: &str, version: u64, status: &str) -> Stored {
    let version_text = version.to_string();
    Stored::of(
        driver,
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
fn an_empty_metadata_list_with_null_items_parses_as_empty() {
    // The API server writes an empty metadata-only list's items as `null`.
    let page: MetaList = serde_json::from_value(json!({
        "kind": "PartialObjectMetadataList",
        "apiVersion": "meta.k8s.io/v1",
        "metadata": {"resourceVersion": "1"},
        "items": null,
    }))
    .unwrap();
    assert_eq!(page.kind, "PartialObjectMetadataList");
    assert!(page.items.is_empty());
    assert!(page.metadata.next.is_none());
    let page: MetaList = serde_json::from_value(json!({
        "kind": "PartialObjectMetadataList",
        "items": [{"metadata": {"name": "x", "namespace": null, "labels": null}}],
    }))
    .unwrap();
    assert_eq!(page.items.len(), 1);
    assert!(
        Stored::of(
            Driver::Secrets,
            page.items.into_iter().next().unwrap().metadata
        )
        .is_none()
    );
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
        HelmOutput::Text {
            revision: 1,
            text: "".into()
        }
    );
    let record = json!({"name": "web", "version": 1});
    assert_eq!(
        shown_for(&HelmQuery::Values(release()), &record),
        HelmOutput::Text {
            revision: 1,
            text: "".into()
        }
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
    let HelmOutput::Text { text, .. } = shown_for(&HelmQuery::Manifest(release()), &record) else {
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

    let hidden = HiddenValues::from_values(values);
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
                  q9bearervalue, password=hunter2\npassword: q9-second";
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
    let (details, _) = failure_shown(&"x".repeat(5000));
    assert!(details.chars().count() < REASON_CHARS + 20, "{details}");
    assert!(details.ends_with('…'), "{details}");
}

// Helm often puts the cause below the first line: the lines are kept, up to a bound that says
// it cut.
#[test]
fn a_failure_reason_keeps_the_lines_that_hold_the_cause() {
    let (details, _) = failure_shown("UPGRADE FAILED:\n\ncannot patch web: field is immutable");
    assert_eq!(
        details,
        "Failed: UPGRADE FAILED:\ncannot patch web: field is immutable"
    );
    let many: Vec<String> = (0..50).map(|n| format!("line {n}")).collect();
    let (details, _) = failure_shown(&many.join("\n"));
    assert_eq!(details.lines().count(), REASON_LINES, "{details}");
    assert!(details.ends_with("line 19…"), "{details}");
}

// The reason ends at a credential key whose value is on the next line, however the key is
// written and whether or not the value is indented.
#[test]
fn a_failure_reason_ends_at_a_key_whose_value_is_below() {
    let keys = [
        "password:",
        "password: |",
        "password: >",
        "password: |-",
        "password: >+2",
        "password: !!str |",
        "\"token\":",
        "\"token\": [",
        "secret =",
        "client_secret: # set below",
        "api_key: \\",
        "password: fake-first \\",
        "--password \\",
        "--token",
        "Authorization:",
        "password: \"",
        "password: \"fake-first",
        "password: 'fake-first",
    ];
    for key in keys {
        for (indent, newline) in [("  ", "\n"), ("", "\n"), ("  ", "\r\n")] {
            let reason = [
                "apply failed",
                key,
                &format!("{indent}fake-value-123\""),
                "fake-after-line",
            ]
            .join(newline);
            let (details, _) = failure_shown(&reason);
            let case = format!("{key:?} {indent:?} {newline:?}: {details:?}");
            assert!(details.starts_with("Failed: apply failed\n"), "{case}");
            assert!(details.ends_with(REASON_MASKED), "{case}");
            for hidden in ["fake-value-123", "fake-after-line", "fake-first"] {
                assert!(!details.contains(hidden), "{case}");
            }
        }
    }
}

// A PEM block cut off before its end ends the reason at its opening line.
#[test]
fn a_failure_reason_ends_at_a_block_that_does_not_end() {
    for label in ["CERTIFICATE", "RSA PRIVATE KEY"] {
        let reason =
            format!("bad block\n-----BEGIN {label}-----\nZmFrZS1mYWtlLWZha2U=\nfake-after");
        let (details, _) = failure_shown(&reason);
        assert!(details.starts_with("Failed: bad block\n"), "{details}");
        assert!(details.ends_with(REASON_MASKED), "{details}");
        assert!(!details.contains("ZmFrZS1mYWtl"), "{details}");
        assert!(!details.contains("fake-after"), "{details}");
    }
}

// A release value of several lines is not split by the cut, which would leave part of it shown.
#[test]
fn a_cut_reason_does_not_split_a_release_value() {
    let value = "fake-head-line\npassword:\nfake-tail-line";
    let record = json!({
        "name": "web", "version": 2,
        "info": {"status": "failed", "description": format!("rejected: {value}")},
        "config": {"auth": {"password": value}},
    });
    let HelmOutput::Details(details) = shown_for(&HelmQuery::Details(release()), &record) else {
        panic!("details");
    };
    assert!(
        !details.description.contains("fake-head"),
        "{}",
        details.description
    );
}

// Several lines with no value left below a key stay readable.
#[test]
fn a_harmless_reason_of_several_lines_stays_whole() {
    let reason = "UPGRADE FAILED:\n  cannot patch web with kind Deployment:\n    \
                  spec.selector: Invalid value: field is immutable\n\
                  -----BEGIN CERTIFICATE-----\nZmFrZQ==\n-----END CERTIFICATE-----\n\
                  see the events for more";
    let (details, _) = failure_shown(reason);
    assert_eq!(details, format!("Failed: {reason}"));
}

// A list too long to show keeps the failed and pending releases, in the list's order.
#[test]
fn a_cut_list_keeps_its_problem_releases() {
    let listed = vec![
        ("a", "deployed"),
        ("b", "deployed"),
        ("c", "pending-upgrade"),
        ("d", "deployed"),
        ("e", "failed"),
    ];
    let names = |max| {
        keeping_problems(listed.clone(), max, |r| r.1)
            .into_iter()
            .map(|r| r.0)
            .collect::<Vec<_>>()
    };
    assert_eq!(names(3), ["a", "c", "e"]);
    assert_eq!(names(1), ["e"]);
    assert_eq!(names(5), ["a", "b", "c", "d", "e"]);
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
        driver: Driver::Secrets,
        read: vec!["apps".to_owned()],
        unread: 4,
        unanswered: 0,
    };
    assert_eq!(
        one.note(),
        "Limited view: this cluster's credentials may read Secrets only in the namespace apps, \
         so releases elsewhere are not shown."
    );
    let many = LimitedView {
        driver: Driver::Secrets,
        read: ["a", "b", "c", "d", "e"].map(str::to_owned).to_vec(),
        unread: 1,
        unanswered: 0,
    };
    assert!(
        many.note().contains("namespaces a, b, c and 2 more,"),
        "{}",
        many.note()
    );
}

// Each driver says what of it could not be read, none of it included.
#[test]
fn a_limited_view_names_its_driver() {
    let some = LimitedView {
        driver: Driver::ConfigMaps,
        read: vec!["apps".to_owned()],
        unread: 2,
        unanswered: 0,
    };
    assert_eq!(
        some.note(),
        "Limited view: this cluster's credentials may read ConfigMaps only in the namespace \
         apps, so releases Helm keeps in ConfigMaps elsewhere are not shown."
    );
    let none = LimitedView {
        driver: Driver::ConfigMaps,
        read: Vec::new(),
        unread: 3,
        unanswered: 0,
    };
    assert!(
        none.note().contains("may not read ConfigMaps"),
        "{}",
        none.note()
    );
    let no_secrets = LimitedView {
        driver: Driver::Secrets,
        read: Vec::new(),
        unread: 3,
        unanswered: 0,
    };
    assert!(
        no_secrets
            .note()
            .contains("only releases kept in ConfigMaps are shown"),
        "{}",
        no_secrets.note()
    );
}

#[test]
fn unanswered_namespaces_leave_permissions_uncertain() {
    for read in [Vec::new(), vec!["apps".to_owned()]] {
        let note = LimitedView {
            driver: Driver::Secrets,
            read,
            unread: 1,
            unanswered: 1,
        }
        .note();
        assert!(note.contains("did not answer in time"), "{note}");
        assert!(note.contains("Secrets may be unreadable"), "{note}");
        assert!(!note.contains("may not read"), "{note}");
        assert!(!note.contains("only in"), "{note}");
    }
}

// A release found in both drivers is shown from its Secrets, as its panes read it, even where a
// ConfigMap holds a higher revision.
#[test]
fn the_list_takes_a_release_from_its_secrets_first() {
    let newest = newest(vec![
        stored_in(Driver::ConfigMaps, "web", "apps", 9, "deployed"),
        stored("web", "apps", 2, "deployed"),
        stored_in(Driver::ConfigMaps, "web", "apps", 8, "superseded"),
        stored_in(Driver::ConfigMaps, "cm", "apps", 3, "deployed"),
    ]);
    let rows: Vec<_> = newest
        .iter()
        .map(|s| (s.release.as_str(), s.driver, s.version))
        .collect();
    assert_eq!(
        rows,
        [("cm", Driver::ConfigMaps, 3), ("web", Driver::Secrets, 2)]
    );
}

// User-supplied values are parsed only within their caps: past them, nothing is parsed.
#[test]
fn values_past_their_caps_are_refused_unparsed() {
    let raw = |text: String| Some(serde_json::value::RawValue::from_string(text).unwrap());
    assert_eq!(storage::value_count(br#"{"a": [1, 2], "b": "x,y{["}"#), 5);
    assert_eq!(
        storage::config_values(None).unwrap(),
        serde_json::Value::Null
    );
    let many = format!("[{}0]", "0,".repeat(storage::CONFIG_VALUES));
    assert_eq!(
        storage::config_values(raw(many)).err(),
        Some(HelmError::OutputTooLarge)
    );
    let long = format!("{{\"a\": \"{}\"}}", "x".repeat(storage::CONFIG_CAP));
    assert_eq!(
        storage::config_values(raw(long)).err(),
        Some(HelmError::OutputTooLarge)
    );
    let within = format!("[{}0]", "0,".repeat(1000));
    assert!(storage::config_values(raw(within)).is_ok());

    // As a record's values, past the cap: Values, the manifest and details all refuse.
    let record = json!({
        "name": "web", "version": 1,
        "config": {"items": vec![0; storage::CONFIG_VALUES + 1]},
        "manifest": "kind: ConfigMap",
    });
    for query in [
        HelmQuery::Values(release()),
        HelmQuery::Manifest(release()),
        HelmQuery::Details(release()),
    ] {
        assert_eq!(
            shown(&query, full(&record)).err(),
            Some(HelmError::OutputTooLarge)
        );
    }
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

/// A metadata list naming one deployed release in `namespace`, with a next page or none.
fn page(release: &str, namespace: &str, next: Option<&str>) -> serde_json::Value {
    json!({
        "kind": "PartialObjectMetadataList",
        "metadata": {"continue": next},
        "items": [{"metadata": {
            "name": format!("sh.helm.release.v1.{release}.v1"),
            "namespace": namespace,
            "labels": {"owner": "helm", "name": release, "version": "1", "status": "deployed"},
        }}],
    })
}

/// A client answering each request with what `answer` says of its path and query: a status and
/// body, or never.
fn client(
    answer: impl Fn(&str, &str) -> Option<(u16, serde_json::Value)> + Clone + Send + 'static,
) -> kube::Client {
    let service = tower::service_fn(move |request: http::Request<kube::client::Body>| {
        let uri = request.uri();
        let answered = answer(uri.path(), uri.query().unwrap_or_default());
        async move {
            let Some((status, body)) = answered else {
                return std::future::pending().await;
            };
            let body = kube::client::Body::from(body.to_string().into_bytes());
            Ok::<_, std::convert::Infallible>(
                http::Response::builder().status(status).body(body).unwrap(),
            )
        }
    });
    #[allow(clippy::disallowed_methods)] // a stub transport, no cluster
    kube::Client::new(service, "default")
}

/// The rows, whether the list ran out of time, and its limited views, of a list read from
/// `client`.
async fn listed(client: &kube::Client) -> (Vec<String>, bool, Vec<LimitedView>) {
    let HelmOutput::Releases {
        releases,
        timed_out,
        limited,
        ..
    } = run(client, &HelmQuery::List, READ_TIMEOUT).await.unwrap()
    else {
        panic!("a list");
    };
    let rows = releases.iter().map(|r| r.name.clone()).collect();
    (rows, timed_out, limited)
}

// The pages a list had answered when its time ran out are shown.
#[tokio::test(start_paused = true)]
async fn the_pages_read_before_the_time_ran_out_are_listed() {
    let client = client(|path, query| {
        (path == "/api/v1/secrets" && !query.contains("continue="))
            .then(|| (200, page("web", "apps", Some("more"))))
    });
    assert_eq!(
        listed(&client).await,
        (vec!["web".to_owned()], true, Vec::new())
    );
}

#[tokio::test(start_paused = true)]
async fn a_refused_namespace_list_limits_the_view_even_when_default_is_readable() {
    let client = client(|path, _| match path {
        "/api/v1/secrets" | "/api/v1/namespaces" => Some((403, json!({}))),
        "/api/v1/configmaps" => Some((
            200,
            json!({"kind": "PartialObjectMetadataList", "items": []}),
        )),
        "/api/v1/namespaces/default/secrets" => Some((200, page("web", "default", None))),
        _ => None,
    });
    let (rows, _, limited) = listed(&client).await;
    assert_eq!(rows, ["web"]);
    assert_eq!(
        limited,
        [LimitedView {
            driver: Driver::Secrets,
            read: vec!["default".to_owned()],
            unread: 1,
            unanswered: 0,
        }]
    );
}

// Namespace by namespace, those answered in time are shown, and no note says the others may not
// be read: they were never refused.
#[tokio::test(start_paused = true)]
async fn a_slow_namespace_is_not_called_unreadable() {
    let client = client(|path, _| match path {
        "/api/v1/secrets" => Some((403, json!({}))),
        "/api/v1/namespaces" => Some((
            200,
            json!({"kind": "PartialObjectMetadataList",
                   "items": [{"metadata": {"name": "apps"}}, {"metadata": {"name": "slow"}}]}),
        )),
        "/api/v1/namespaces/apps/secrets" => Some((200, page("web", "apps", None))),
        _ => None,
    });
    assert_eq!(
        listed(&client).await,
        (vec!["web".to_owned()], true, Vec::new())
    );
}

// Secrets that never answer take none of the ConfigMaps' time.
#[tokio::test(start_paused = true)]
async fn a_silent_driver_does_not_hide_the_other() {
    let client =
        client(|path, _| (path == "/api/v1/configmaps").then(|| (200, page("web", "apps", None))));
    assert_eq!(
        listed(&client).await,
        (vec!["web".to_owned()], true, Vec::new())
    );
}

// A namespace that never answers holds back none of those after it, however many.
#[tokio::test(start_paused = true)]
async fn a_silent_namespace_does_not_hold_back_the_rest() {
    let client = client(|path, _| {
        if path == "/api/v1/secrets" {
            return Some((403, json!({})));
        }
        if path == "/api/v1/configmaps" {
            return Some((
                200,
                json!({"kind": "PartialObjectMetadataList", "items": []}),
            ));
        }
        if path == "/api/v1/namespaces" {
            let items: Vec<_> = (0..20)
                .map(|n| json!({"metadata": {"name": format!("n{n:02}")}}))
                .collect();
            return Some((
                200,
                json!({"kind": "PartialObjectMetadataList", "items": items}),
            ));
        }
        let namespace = path.split('/').nth(4)?;
        (namespace != "n00").then(|| {
            let release = format!("r-{namespace}");
            (200, page(&release, namespace, None))
        })
    });
    let (rows, timed_out, _) = listed(&client).await;
    assert!(timed_out);
    assert_eq!(rows.len(), 19, "{rows:?}");
}

// Secrets refused everywhere and ConfigMaps that never answer: the cluster did not answer in
// time, which a retry may mend; it is not that credentials may not read.
#[tokio::test(start_paused = true)]
async fn a_silent_driver_beside_refused_secrets_is_a_timeout() {
    let client = client(|path, _| match path {
        "/api/v1/secrets" | "/api/v1/namespaces/apps/secrets" => Some((403, json!({}))),
        "/api/v1/namespaces" => Some((
            200,
            json!({"kind": "PartialObjectMetadataList",
                   "items": [{"metadata": {"name": "apps"}}]}),
        )),
        _ => None,
    });
    assert_eq!(
        run(&client, &HelmQuery::List, READ_TIMEOUT).await,
        Err(HelmError::TimedOut)
    );
}

#[tokio::test(start_paused = true)]
async fn a_silent_namespace_does_not_hide_a_refusal() {
    let client = client(|path, _| match path {
        "/api/v1/secrets" | "/api/v1/namespaces/locked/secrets" => Some((403, json!({}))),
        "/api/v1/configmaps" => Some((
            200,
            json!({"kind": "PartialObjectMetadataList", "items": []}),
        )),
        "/api/v1/namespaces" => Some((
            200,
            json!({"kind": "PartialObjectMetadataList", "items": [
                {"metadata": {"name": "apps"}},
                {"metadata": {"name": "locked"}},
                {"metadata": {"name": "slow"}}
            ]}),
        )),
        "/api/v1/namespaces/apps/secrets" => Some((200, page("web", "apps", None))),
        _ => None,
    });
    let (rows, timed_out, limited) = listed(&client).await;
    assert_eq!(rows, ["web"]);
    assert!(timed_out);
    assert_eq!(
        limited,
        [LimitedView {
            driver: Driver::Secrets,
            read: vec!["apps".to_owned()],
            unread: 1,
            unanswered: 1,
        }]
    );
}
