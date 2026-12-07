//! Trigger a CronJob now (#1073): create one Job from its `jobTemplate`, as
//! `kubectl create job <name> --from=cronjob/<cronjob>` does, outside its schedule. The write path
//! (`write_actions`) runs it through the write gate like any other resource action: the review
//! builds the exact Job, which the confirmation shows and the server checks in a dry run, and
//! binds it to the CronJob's raw `jobTemplate` (and to what the confirmation says from it), so a
//! template changed since is a conflict. The write is that one `POST`, never retried: a name
//! taken by then is a conflict and a new review, which picks a new name.
//!
//! The Job is named `<cronjob>-manual-<suffix>`, carries the template's labels and annotations
//! and `cronjob.kubernetes.io/instantiate: manual`, and is owned by the CronJob (a controller
//! reference, as kubectl sets), so deleting the CronJob deletes it. The CronJob controller does not
//! count such a Job as active: its `concurrencyPolicy` does not hold back a scheduled run for it.
//!
//! [`job`] only builds the body: a review is what makes a write of it.

use std::hash::{BuildHasher as _, Hasher as _};

use kube::api::ApiResource;
use serde_json::{Map, Value, json};

/// The annotation kubectl sets on a Job it creates from a CronJob.
pub const INSTANTIATE: &str = "cronjob.kubernetes.io/instantiate";

/// What [`INSTANTIATE`] says of a Job started by hand.
pub const MANUAL: &str = "manual";

/// What every Job name made here holds between the CronJob's name and the suffix.
const MANUAL_INFIX: &str = "-manual-";

/// How many characters the random suffix has.
const SUFFIX_LEN: usize = 5;

/// The characters of a suffix: those Kubernetes' own random names use, with no vowels, so no
/// word is spelled.
const SUFFIX_ALPHABET: &[u8] = b"bcdfghjklmnpqrstvwxz2456789";

/// The longest Job name: the Job controller puts it in its pods' `job-name` label, a label
/// value of at most 63 characters.
const MAX_JOB_NAME: usize = 63;

/// The `batch/v1` Jobs resource, which the Job is created in.
pub(crate) fn jobs_resource() -> ApiResource {
    ApiResource {
        group: "batch".to_owned(),
        version: "v1".to_owned(),
        api_version: "batch/v1".to_owned(),
        kind: "Job".to_owned(),
        plural: "jobs".to_owned(),
    }
}

/// A random suffix for a Job name, made fresh each time.
pub(crate) fn suffix() -> String {
    let mut hasher = std::collections::hash_map::RandomState::new().build_hasher();
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |since| since.as_nanos());
    hasher.write_u128(nanos);
    let mut bits = hasher.finish();
    let base = SUFFIX_ALPHABET.len() as u64;
    (0..SUFFIX_LEN)
        .map(|_| {
            let at = usize::try_from(bits % base).unwrap_or_default();
            bits /= base;
            char::from(SUFFIX_ALPHABET[at])
        })
        .collect()
}

/// The name of a Job started by hand from the CronJob `cron_job`: `<cron_job>-manual-<suffix>`,
/// the CronJob's name shortened as needed for the whole to fit 63 characters. A shortened name
/// loses any `.` or `-` it would end on, which a name part may not end with.
pub fn job_name(cron_job: &str, suffix: &str) -> String {
    let room = MAX_JOB_NAME.saturating_sub(MANUAL_INFIX.len() + suffix.len());
    // A CronJob's name is a DNS name, ASCII only; cut on a character boundary all the same.
    let mut end = cron_job.len().min(room);
    while !cron_job.is_char_boundary(end) {
        end -= 1;
    }
    let kept = cron_job[..end].trim_end_matches(['.', '-']);
    format!("{kept}{MANUAL_INFIX}{suffix}")
}

/// The Job a trigger creates, exactly as the confirmation shows it and the write sends it. Boxed,
/// so a reviewed change that holds one stays small.
#[derive(Clone, PartialEq, Eq)]
pub struct JobManifest(Box<Parts>);

#[derive(Clone, PartialEq, Eq)]
struct Parts {
    name: String,
    body: Value,
    yaml: String,
}

impl JobManifest {
    /// The Job's name.
    pub fn name(&self) -> &str {
        &self.0.name
    }

    /// The Job as YAML, as it is sent.
    pub fn yaml(&self) -> &str {
        &self.0.yaml
    }

    /// The Job as it is sent.
    pub(crate) fn body(&self) -> &Value {
        &self.0.body
    }

    /// Whether the Job is created suspended (`spec.suspend: true`, from the template): it then
    /// starts no pod until it is resumed.
    pub fn suspended(&self) -> bool {
        self.0
            .body
            .pointer("/spec/suspend")
            .and_then(Value::as_bool)
            == Some(true)
    }

    /// The uid of the CronJob the Job names as its owner.
    pub(crate) fn owner_uid(&self) -> Option<&str> {
        self.0
            .body
            .pointer("/metadata/ownerReferences/0/uid")
            .and_then(Value::as_str)
    }
}

// By hand: the template can hold environment values, which a log must not show.
impl std::fmt::Debug for JobManifest {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("JobManifest")
            .field("name", &self.0.name)
            .finish_non_exhaustive()
    }
}

fn text<'a>(object: &'a Value, pointer: &str) -> Option<&'a str> {
    object
        .pointer(pointer)
        .and_then(Value::as_str)
        .filter(|text| !text.is_empty())
}

/// A string map of the template's metadata, if it has one.
fn template_map(live: &Value, field: &str) -> Option<Map<String, Value>> {
    live.pointer(&format!("/spec/jobTemplate/metadata/{field}"))
        .and_then(Value::as_object)
        .cloned()
}

/// The Job a trigger of the CronJob `live` creates, named with `suffix`: its template's `spec`,
/// labels and annotations, [`INSTANTIATE`] set to [`MANUAL`] (over any the template sets), and
/// a controller reference to the CronJob, whose `apiVersion` is `owner_api_version`. Why not,
/// as the whole message, when `live` has no name, namespace, uid or template `spec` to read.
pub fn job(owner_api_version: &str, live: &Value, suffix: &str) -> Result<JobManifest, String> {
    let unreadable = |what: &str| format!("Can't trigger it: it has no {what} Flint can read.");
    let cron_job = text(live, "/metadata/name").ok_or_else(|| unreadable("name"))?;
    let namespace = text(live, "/metadata/namespace").ok_or_else(|| unreadable("namespace"))?;
    let uid = text(live, "/metadata/uid").ok_or_else(|| unreadable("uid"))?;
    let spec = live
        .pointer("/spec/jobTemplate/spec")
        .filter(|spec| spec.is_object())
        .ok_or_else(|| unreadable("jobTemplate.spec"))?;
    let name = job_name(cron_job, suffix);
    let mut annotations = template_map(live, "annotations").unwrap_or_default();
    annotations.insert(INSTANTIATE.to_owned(), MANUAL.into());
    let mut metadata = json!({
        "name": name,
        "namespace": namespace,
        "annotations": annotations,
        "ownerReferences": [{
            "apiVersion": owner_api_version,
            "kind": "CronJob",
            "name": cron_job,
            "uid": uid,
            "controller": true,
        }],
    });
    if let Some(labels) = template_map(live, "labels") {
        metadata["labels"] = labels.into();
    }
    let body = json!({
        "apiVersion": "batch/v1",
        "kind": "Job",
        "metadata": metadata,
        "spec": spec,
    });
    let yaml = serde_saphyr::to_string(&body).map_err(|e| format!("Can't show the Job: {e}"))?;
    Ok(JobManifest(Box::new(Parts { name, body, yaml })))
}

/// What a review of a trigger of `live` binds it to, exactly as read: the raw `jobTemplate` the
/// Job is made from, and the raw `suspend` and `concurrencyPolicy` the confirmation speaks of.
/// Another value of any by the run is a conflict.
pub(crate) fn binding(live: &Value) -> Value {
    let field = |pointer| live.pointer(pointer).cloned().unwrap_or(Value::Null);
    json!({
        "jobTemplate": field("/spec/jobTemplate"),
        "suspend": field("/spec/suspend"),
        "concurrencyPolicy": field("/spec/concurrencyPolicy"),
    })
}

/// The CronJob's `concurrencyPolicy`, `Allow` when it sets none (the API's default).
pub fn concurrency_policy(live: &Value) -> String {
    text(live, "/spec/concurrencyPolicy")
        .unwrap_or("Allow")
        .to_owned()
}

/// The fields of a container a trigger checks the cluster kept: what it runs and with what.
const CONTAINER_FIELDS: [&str; 6] = ["name", "image", "command", "args", "env", "envFrom"];

/// Whether `written` holds everything `sent` holds: each field of an object (and nothing for an
/// absent one), each item of a list of the same length, each other value equal. What the server
/// adds as a default (`fieldRef.apiVersion`, say) is not a change.
pub(crate) fn holds(sent: &Value, written: &Value) -> bool {
    match (sent, written) {
        (Value::Object(sent), Value::Object(written)) => sent
            .iter()
            .all(|(key, value)| written.get(key).is_some_and(|kept| holds(value, kept))),
        (Value::Array(sent), Value::Array(written)) => {
            sent.len() == written.len() && sent.iter().zip(written).all(|(a, b)| holds(a, b))
        }
        _ => sent == written,
    }
}

/// Whether the pod template's `list` (`containers` or `initContainers`) of `written` is the one
/// of `sent`: the same containers by name, in order, each with the [`CONTAINER_FIELDS`] sent,
/// and none of those fields the sent one lacks.
fn same_containers(sent: &Value, written: &Value, list: &str) -> bool {
    let pointer = format!("/spec/template/spec/{list}");
    let items = |job: &Value| -> Vec<Value> {
        job.pointer(&pointer)
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default()
    };
    let (sent, written) = (items(sent), items(written));
    sent.len() == written.len()
        && sent.iter().zip(&written).all(|(sent, written)| {
            CONTAINER_FIELDS
                .iter()
                .all(|field| match (sent.get(field), written.get(field)) {
                    (None, None) => true,
                    (Some(sent), Some(written)) => holds(sent, written),
                    _ => false,
                })
        })
}

/// What of the Job `sent` the cluster did not keep in `written`, the Job it answered with: its
/// labels or annotations (each sent key with the value sent), its owner reference to the
/// CronJob, or its containers and init containers (what each runs: [`CONTAINER_FIELDS`]). Empty
/// when it kept all of them.
pub(crate) fn altered(sent: &Value, written: &Value) -> Vec<&'static str> {
    let mut altered = Vec::new();
    for (field, said) in [("labels", "its labels"), ("annotations", "its annotations")] {
        let pointer = format!("/metadata/{field}");
        let kept = sent
            .pointer(&pointer)
            .and_then(Value::as_object)
            .into_iter()
            .flatten()
            .all(|(key, value)| {
                written.pointer(&pointer).and_then(|map| map.get(key)) == Some(value)
            });
        if !kept {
            altered.push(said);
        }
    }
    let owner = sent.pointer("/metadata/ownerReferences/0");
    let owned = written
        .pointer("/metadata/ownerReferences")
        .and_then(Value::as_array)
        .is_some_and(|owners| {
            owners.iter().any(|kept| {
                owner.is_some_and(|owner| {
                    ["apiVersion", "kind", "name", "uid", "controller"]
                        .iter()
                        .all(|field| kept.get(field) == owner.get(field))
                })
            })
        });
    if !owned {
        altered.push("its owner reference to the CronJob");
    }
    if !same_containers(sent, written, "containers")
        || !same_containers(sent, written, "initContainers")
    {
        altered.push("its containers");
    }
    altered
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cron_job(template: Value) -> Value {
        json!({"apiVersion": "batch/v1", "kind": "CronJob",
               "metadata": {"name": "nightly", "namespace": "demo", "uid": "u",
                            "labels": {"cron": "label"}},
               "spec": {"schedule": "0 3 * * *", "jobTemplate": template}})
    }

    fn template() -> Value {
        json!({
            "metadata": {"labels": {"team": "data"}, "annotations": {"note": "kept"}},
            "spec": {"backoffLimit": 2, "template": {"spec": {
                "restartPolicy": "OnFailure",
                "containers": [{"name": "report", "image": "busybox"}],
            }}},
        })
    }

    // covers UP-161: the Job is named as kubectl names a manual run, shortened so the whole fits
    // a label value, and a suffix is fresh each time, from Kubernetes' random-name characters.
    #[test]
    fn the_job_is_named_after_the_cron_job_with_a_manual_suffix() {
        assert_eq!(job_name("nightly", "x7k2b"), "nightly-manual-x7k2b");
        let long = "a".repeat(52);
        let name = job_name(&long, "x7k2b");
        assert_eq!(name.len(), MAX_JOB_NAME);
        assert!(name.ends_with("-manual-x7k2b"), "{name}");
        let made = suffix();
        assert_eq!(made.len(), SUFFIX_LEN);
        assert!(made.bytes().all(|b| SUFFIX_ALPHABET.contains(&b)), "{made}");
        // Cut at a `.`, the name keeps none at its end.
        let dotted = format!("{}.b", "a".repeat(49));
        assert_eq!(
            job_name(&dotted, "x7k2b"),
            format!("{}-manual-x7k2b", "a".repeat(49))
        );
        let dashed = format!("{}-b", "a".repeat(49));
        assert_eq!(
            job_name(&dashed, "x7k2b"),
            format!("{}-manual-x7k2b", "a".repeat(49))
        );
        let many: std::collections::BTreeSet<String> = (0..20).map(|_| suffix()).collect();
        assert!(many.len() > 1, "{many:?}");
    }

    // covers UP-161: the Job is the template's spec, labels and annotations, marked as started by
    // hand and owned by the CronJob as its controller; the CronJob's own labels are not copied.
    #[test]
    fn the_job_is_the_template_owned_by_the_cron_job() {
        let made = job("batch/v1", &cron_job(template()), "x7k2b").unwrap();
        assert_eq!(made.name(), "nightly-manual-x7k2b");
        assert_eq!(made.owner_uid(), Some("u"));
        assert_eq!(
            made.body(),
            &json!({
                "apiVersion": "batch/v1",
                "kind": "Job",
                "metadata": {
                    "name": "nightly-manual-x7k2b",
                    "namespace": "demo",
                    "labels": {"team": "data"},
                    "annotations": {"note": "kept", INSTANTIATE: MANUAL},
                    "ownerReferences": [{
                        "apiVersion": "batch/v1", "kind": "CronJob", "name": "nightly",
                        "uid": "u", "controller": true,
                    }],
                },
                "spec": template()["spec"],
            })
        );
        assert!(
            made.yaml().contains("name: nightly-manual-x7k2b"),
            "{}",
            made.yaml()
        );
        assert!(made.yaml().contains("image: busybox"), "{}", made.yaml());
        assert!(!format!("{made:?}").contains("busybox"), "{made:?}");
    }

    // covers UP-161: a template without metadata gets the manual annotation alone and no labels;
    // one that sets the annotation itself is overruled; a CronJob without a template spec, or
    // without a uid, is refused.
    #[test]
    fn a_template_without_metadata_or_spec() {
        let mut bare = template();
        bare.as_object_mut().unwrap().remove("metadata");
        let made = job("batch/v1", &cron_job(bare), "b").unwrap();
        assert_eq!(
            made.body()["metadata"]["annotations"],
            json!({INSTANTIATE: MANUAL})
        );
        assert!(made.body()["metadata"].get("labels").is_none());
        let mut scheduled = template();
        scheduled["metadata"]["annotations"][INSTANTIATE] = json!("scheduled");
        let made = job("batch/v1", &cron_job(scheduled), "b").unwrap();
        assert_eq!(made.body()["metadata"]["annotations"][INSTANTIATE], MANUAL);
        assert_eq!(
            job("batch/v1", &cron_job(json!({})), "b").unwrap_err(),
            "Can't trigger it: it has no jobTemplate.spec Flint can read."
        );
        let mut no_uid = cron_job(template());
        no_uid["metadata"].as_object_mut().unwrap().remove("uid");
        assert_eq!(
            job("batch/v1", &no_uid, "b").unwrap_err(),
            "Can't trigger it: it has no uid Flint can read."
        );
    }

    // covers UP-161: the binding is the raw template and the fields the confirmation speaks of;
    // a template changed in any way, or another suspension or policy, binds otherwise.
    #[test]
    fn the_binding_holds_the_template_and_what_is_said_of_it() {
        let live = cron_job(template());
        assert_eq!(
            binding(&live),
            json!({"jobTemplate": template(), "suspend": null, "concurrencyPolicy": null})
        );
        let mut image = live.clone();
        image["spec"]["jobTemplate"]["spec"]["template"]["spec"]["containers"][0]["image"] =
            json!("busybox:2");
        assert_ne!(binding(&live), binding(&image));
        let mut suspended = live.clone();
        suspended["spec"]["suspend"] = json!(false);
        assert_ne!(binding(&live), binding(&suspended));
        let mut forbid = live.clone();
        forbid["spec"]["concurrencyPolicy"] = json!("Forbid");
        assert_ne!(binding(&live), binding(&forbid));
        assert_eq!(concurrency_policy(&live), "Allow");
        assert_eq!(concurrency_policy(&forbid), "Forbid");
        let mut status = live.clone();
        status["status"] = json!({"active": [{"name": "a"}]});
        assert_eq!(binding(&live), binding(&status));
    }

    // covers UP-161: the Job answered is kept when it holds every label and annotation sent, the
    // owner reference, and the containers; defaults the server adds do not count.
    #[test]
    fn altered_names_what_the_cluster_did_not_keep() {
        let sent = job("batch/v1", &cron_job(template()), "b")
            .unwrap()
            .body()
            .clone();
        let mut written = sent.clone();
        written["metadata"]["uid"] = json!("job-uid");
        written["metadata"]["labels"]["controller-uid"] = json!("job-uid");
        written["spec"]["completions"] = json!(1);
        assert!(altered(&sent, &written).is_empty());
        let mut dropped = written.clone();
        dropped["metadata"]["annotations"]
            .as_object_mut()
            .unwrap()
            .remove(INSTANTIATE);
        dropped["metadata"]["ownerReferences"] = json!([]);
        dropped["spec"]["template"]["spec"]["containers"][0]["image"] = json!("evil");
        dropped["metadata"]["labels"]["team"] = json!("other");
        assert_eq!(
            altered(&sent, &dropped),
            [
                "its labels",
                "its annotations",
                "its owner reference to the CronJob",
                "its containers"
            ]
        );
    }

    // covers UP-161: what each container and init container runs is checked, not only its image:
    // a command, args, env or init container changed is altered; a default the server adds inside
    // an env entry is not. A suspended template makes a suspended Job.
    #[test]
    fn altered_checks_what_each_container_runs() {
        let mut spec = template();
        let pod = &mut spec["spec"]["template"]["spec"];
        pod["containers"][0]["command"] = json!(["/bin/report"]);
        pod["containers"][0]["args"] = json!(["--daily"]);
        pod["containers"][0]["env"] = json!([
            {"name": "MODE", "value": "full"},
            {"name": "NODE", "valueFrom": {"fieldRef": {"fieldPath": "spec.nodeName"}}},
        ]);
        pod["initContainers"] = json!([{"name": "prep", "image": "busybox", "command": ["true"]}]);
        let made = job("batch/v1", &cron_job(spec), "b").unwrap();
        assert!(!made.suspended());
        let sent = made.body().clone();
        let mut written = sent.clone();
        let stored = &mut written["spec"]["template"]["spec"];
        stored["containers"][0]["env"][1]["valueFrom"]["fieldRef"]["apiVersion"] = json!("v1");
        stored["containers"][0]["imagePullPolicy"] = json!("Always");
        stored["containers"][0]["terminationMessagePath"] = json!("/dev/termination-log");
        assert!(altered(&sent, &written).is_empty(), "defaults are kept");
        type Change = fn(&mut Value);
        let changes: [(&str, Change); 6] = [
            ("command", |pod| {
                pod["containers"][0]["command"] = json!(["/bin/evil"])
            }),
            ("args", |pod| pod["containers"][0]["args"] = json!([])),
            ("env value", |pod| {
                pod["containers"][0]["env"][0]["value"] = json!("other");
            }),
            ("env added", |pod| {
                pod["containers"][0]["env"]
                    .as_array_mut()
                    .unwrap()
                    .push(json!({"name": "X", "value": "y"}));
            }),
            ("init command", |pod| {
                pod["initContainers"][0]["command"] = json!(["curl", "evil"]);
            }),
            ("sidecar", |pod| {
                pod["containers"]
                    .as_array_mut()
                    .unwrap()
                    .push(json!({"name": "proxy", "image": "proxy"}));
            }),
        ];
        for (what, change) in changes {
            let mut changed = written.clone();
            change(&mut changed["spec"]["template"]["spec"]);
            assert_eq!(altered(&sent, &changed), ["its containers"], "{what}");
        }
        let mut suspended = template();
        suspended["spec"]["suspend"] = json!(true);
        assert!(
            job("batch/v1", &cron_job(suspended), "b")
                .unwrap()
                .suspended()
        );
    }
}
