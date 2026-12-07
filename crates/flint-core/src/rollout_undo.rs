//! Undo a Deployment's rollout (#1073): put back the pod template of its previous revision, as
//! `kubectl rollout undo` does. The write path (`write_actions`) runs it through the write gate
//! like any other resource action.
//!
//! - The previous revision is read from the Deployment's own ReplicaSets (those naming it as
//!   their controller), ordered by their `deployment.kubernetes.io/revision` annotation: the
//!   highest revision below the Deployment's own. With none kept, the review refuses with why.
//! - The review shows the pod template, current against that revision's ([`UndoPlan::before`],
//!   [`UndoPlan::after`]), and the server checks the change in a dry run before it is offered.
//! - The review binds the Deployment's pod template, revision and `paused`, exactly as read
//!   (`binding`): another value of any by the run is a conflict and a new review. The write is
//!   one JSON Patch that tests the Deployment's uid and the `resourceVersion` of the run's own
//!   read and replaces `spec.template` whole (`patch`), so a change after that read fails the
//!   test (the API server answers 422) and is a conflict and a new review, never overwritten. It is never retried.
//! - Only the pod template changes. Unlike kubectl, the Deployment's annotations are not copied
//!   from the ReplicaSet: what the confirmation shows is all that is written.
//!
//! [`plan`] only reads: a review is what makes a write of it.

use k8s_openapi::apimachinery::pkg::apis::meta::v1::LabelSelector;
use kube::core::Selector;
use serde_json::{Value, json};

use crate::read::KindId;

/// The annotation the Deployment controller numbers a Deployment's revisions by, on the
/// Deployment and on each of its ReplicaSets.
pub const REVISION: &str = "deployment.kubernetes.io/revision";

/// The label the Deployment controller adds to each ReplicaSet's pod template, which the
/// Deployment's own template never carries.
const POD_TEMPLATE_HASH: &str = "pod-template-hash";

/// Whether `kind` is Deployments, the one kind with Undo Rollout.
pub fn is_deployments(kind: &KindId) -> bool {
    kind.as_str() == "deployments.apps"
}

/// What an undo puts back, as its review read it. Boxed, so a reviewed change that holds one
/// stays small.
#[derive(Clone, PartialEq, Eq)]
pub struct UndoPlan(Box<Parts>);

#[derive(Clone, PartialEq, Eq)]
struct Parts {
    from: u64,
    to: u64,
    replica_set: String,
    template: Value,
    before: String,
    after: String,
    /// The pod template the server's dry run of this undo stored, admission and defaults
    /// applied, once the review has run it.
    stored: Option<Value>,
}

impl UndoPlan {
    /// The Deployment's revision when reviewed.
    pub fn from_revision(&self) -> u64 {
        self.0.from
    }

    /// The revision it goes back to.
    pub fn to_revision(&self) -> u64 {
        self.0.to
    }

    /// The ReplicaSet that revision's pod template is read from.
    pub fn replica_set(&self) -> &str {
        &self.0.replica_set
    }

    /// The Deployment's pod template as reviewed, as YAML.
    pub fn before(&self) -> &str {
        &self.0.before
    }

    /// The pod template the undo writes, as YAML.
    pub fn after(&self) -> &str {
        &self.0.after
    }

    /// The pod template the undo writes.
    pub(crate) fn template(&self) -> &Value {
        &self.0.template
    }

    /// Keeps the pod template of `answer`, the Deployment the server's dry run of this undo
    /// answered with, which [`kept`] holds the write to.
    pub(crate) fn dry_run_stored(&mut self, answer: Option<&Value>) {
        self.0.stored = answer.and_then(|answer| answer.pointer("/spec/template").cloned());
    }
}

// By hand: a pod template can hold environment values, which a log must not show.
impl std::fmt::Debug for UndoPlan {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("UndoPlan")
            .field("from", &self.0.from)
            .field("to", &self.0.to)
            .field("replica_set", &self.0.replica_set)
            .finish_non_exhaustive()
    }
}

/// The revision an object's [`REVISION`] annotation says, if it says one.
fn revision(object: &Value) -> Option<u64> {
    object
        .pointer("/metadata/annotations")
        .and_then(|annotations| annotations.get(REVISION))
        .and_then(Value::as_str)
        .and_then(|text| text.parse().ok())
}

fn text<'a>(object: &'a Value, pointer: &str) -> Option<&'a str> {
    object
        .pointer(pointer)
        .and_then(Value::as_str)
        .filter(|text| !text.is_empty())
}

/// Whether `replica_set` names the object of uid `uid` as its controller.
fn controlled_by(replica_set: &Value, uid: &str) -> bool {
    replica_set
        .pointer("/metadata/ownerReferences")
        .and_then(Value::as_array)
        .is_some_and(|owners| {
            owners.iter().any(|owner| {
                owner.get("uid").and_then(Value::as_str) == Some(uid)
                    && owner.get("controller").and_then(Value::as_bool) == Some(true)
            })
        })
}

/// The label selector a list of the Deployment's ReplicaSets is narrowed by: its whole
/// `spec.selector`, `matchLabels` and `matchExpressions`, as the API takes it. `None` when it has
/// none Flint can read, or an empty one: then all of them are listed. [`plan`] keeps only those it
/// controls either way.
pub(crate) fn selector(live: &Value) -> Option<String> {
    let selector: LabelSelector =
        serde_json::from_value(live.pointer("/spec/selector")?.clone()).ok()?;
    let text = Selector::try_from(selector).ok()?.to_string();
    (!text.is_empty()).then_some(text)
}

/// `template` without the [`POD_TEMPLATE_HASH`] label the controller put on its ReplicaSet, and
/// without the labels map once that was its only label.
fn without_hash(mut template: Value) -> Value {
    if let Some(metadata) = template.get_mut("metadata").and_then(Value::as_object_mut)
        && let Some(labels) = metadata.get_mut("labels").and_then(Value::as_object_mut)
    {
        labels.remove(POD_TEMPLATE_HASH);
        if labels.is_empty() {
            metadata.remove("labels");
        }
    }
    template
}

/// A ReplicaSet's pod template, without the hash label its controller added.
fn template_of(replica_set: &Value) -> Option<Value> {
    replica_set
        .pointer("/spec/template")
        .filter(|template| template.is_object())
        .cloned()
        .map(without_hash)
}

fn yaml(template: &Value) -> Result<String, String> {
    serde_saphyr::to_string(template).map_err(|e| format!("Can't show the pod template: {e}"))
}

/// What undoing the rollout of the Deployment `live` puts back, from `replica_sets`, the
/// ReplicaSets of its namespace a review listed: the pod template of the one it controls with the
/// highest revision below its own. Why not, as the whole message, when it is paused (the
/// controller would not roll it out), its revision or uid can't be read, no earlier revision is
/// kept, or that revision's template is the current one.
pub fn plan(live: &Value, replica_sets: &[Value]) -> Result<UndoPlan, String> {
    if live.pointer("/spec/paused").and_then(Value::as_bool) == Some(true) {
        return Err("This Deployment is paused: resume it before undoing its rollout.".to_owned());
    }
    let uid = text(live, "/metadata/uid")
        .ok_or_else(|| "Can't undo its rollout: it has no uid Flint can read.".to_owned())?;
    let from = revision(live).ok_or_else(|| {
        format!("Nothing to undo: it has no {REVISION} annotation, so it has not rolled out yet.")
    })?;
    let owned: Vec<(u64, &Value)> = replica_sets
        .iter()
        .filter(|replica_set| controlled_by(replica_set, uid))
        .filter_map(|replica_set| Some((revision(replica_set)?, replica_set)))
        .collect();
    let current = live
        .pointer("/spec/template")
        .cloned()
        .unwrap_or(Value::Null);
    // The controller numbers a new template only once it has taken it up: until then the
    // revision the Deployment says is not the template it holds, and the one below it is not the
    // previous one.
    let caught_up = owned.iter().any(|(revision, replica_set)| {
        *revision == from && template_of(replica_set).as_ref() == Some(&current)
    });
    if !caught_up {
        return Err(format!(
            "Can't undo its rollout yet: its pod template is not the one of revision {from}, so \
             its controller has not taken up its latest change. Try again in a moment."
        ));
    }
    // Two of them numbered alike (an annotation edited by hand, an adopted ReplicaSet): which one
    // is that revision is not known, so neither is undone to.
    let mut seen = std::collections::BTreeSet::new();
    if let Some(twice) = owned
        .iter()
        .map(|(revision, _)| *revision)
        .find(|revision| !seen.insert(*revision))
    {
        return Err(format!(
            "Can't undo its rollout: two of its ReplicaSets claim revision {twice}, so which one \
             to go back to is ambiguous."
        ));
    }
    let previous = owned
        .into_iter()
        .filter(|(revision, _)| *revision < from)
        .max_by_key(|(revision, _)| *revision);
    let Some((to, replica_set)) = previous else {
        return Err(format!(
            "Nothing to undo: no revision before {from} is kept. Its ReplicaSets keep only the \
             revisions its revisionHistoryLimit allows."
        ));
    };
    let name = text(replica_set, "/metadata/name")
        .unwrap_or_default()
        .to_owned();
    let template = template_of(replica_set).ok_or_else(|| {
        format!("Can't undo its rollout: ReplicaSet {name} has no pod template Flint can read.")
    })?;
    if template == current {
        return Err(format!(
            "Nothing to undo: revision {to} has the same pod template as revision {from}."
        ));
    }
    Ok(UndoPlan(Box::new(Parts {
        from,
        to,
        replica_set: name,
        before: yaml(&current)?,
        after: yaml(&template)?,
        template,
        stored: None,
    })))
}

/// What a review of an undo of `live` binds it to, exactly as read: the pod template it replaces,
/// the revision it was reviewed at and whether it is paused. Another value of any by the run is
/// a conflict.
pub(crate) fn binding(live: &Value) -> Value {
    let field = |pointer| live.pointer(pointer).cloned().unwrap_or(Value::Null);
    json!({
        "template": field("/spec/template"),
        "revision": live
            .pointer("/metadata/annotations")
            .and_then(|annotations| annotations.get(REVISION))
            .cloned()
            .unwrap_or(Value::Null),
        "paused": field("/spec/paused"),
    })
}

/// The JSON Patch of an undo of the Deployment of uid `uid`, last read at `resource_version`: it
/// tests both, then replaces its pod template with `plan`'s whole.
pub(crate) fn patch(uid: &str, resource_version: &str, plan: &UndoPlan) -> Value {
    json!([
        {"op": "test", "path": "/metadata/uid", "value": uid},
        {"op": "test", "path": "/metadata/resourceVersion", "value": resource_version},
        {"op": "replace", "path": "/spec/template", "value": plan.template()},
    ])
}

/// Whether `answer`, the Deployment the PATCH answered with, stored the pod template `plan` was
/// reviewed to: exactly the one its dry run stored, so a field the undo removes that admission
/// puts back is caught. Without that dry run, every field sent must be there, defaults the server
/// adds aside.
pub(crate) fn kept(plan: &UndoPlan, answer: &Value) -> bool {
    let Some(written) = answer.pointer("/spec/template") else {
        return false;
    };
    match &plan.0.stored {
        Some(stored) => written == stored,
        None => crate::cronjob_trigger::holds(plan.template(), written),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn deployment(revision: &str, image: &str) -> Value {
        json!({
            "apiVersion": "apps/v1", "kind": "Deployment",
            "metadata": {"name": "web", "namespace": "demo", "uid": "dep-uid",
                         "resourceVersion": "100",
                         "annotations": {REVISION: revision}},
            "spec": {"replicas": 2,
                     "selector": {"matchLabels": {"app": "web"}},
                     "template": template(image, None)},
        })
    }

    fn template(image: &str, hash: Option<&str>) -> Value {
        let mut labels = json!({"app": "web"});
        if let Some(hash) = hash {
            labels[POD_TEMPLATE_HASH] = json!(hash);
        }
        json!({"metadata": {"labels": labels},
               "spec": {"containers": [{"name": "web", "image": image}]}})
    }

    fn replica_set(name: &str, revision: &str, image: &str, owner: &str) -> Value {
        json!({
            "apiVersion": "apps/v1", "kind": "ReplicaSet",
            "metadata": {"name": name, "namespace": "demo", "uid": format!("{name}-uid"),
                         "annotations": {REVISION: revision},
                         "ownerReferences": [{"apiVersion": "apps/v1", "kind": "Deployment",
                                              "name": "web", "uid": owner, "controller": true}]},
            "spec": {"template": template(image, Some(name))},
        })
    }

    // covers UP-163: the previous revision is the highest one below the Deployment's own, read
    // from the ReplicaSets it controls (by number, not text), without the hash label the
    // controller added; another Deployment's ReplicaSet is not one of its revisions.
    #[test]
    fn the_previous_revision_is_the_highest_below_the_current_one() {
        let live = deployment("10", "web:10");
        let sets = [
            replica_set("web-1", "1", "web:1", "dep-uid"),
            replica_set("web-9", "9", "web:9", "dep-uid"),
            replica_set("web-10", "10", "web:10", "dep-uid"),
            replica_set("other-11", "11", "other", "other-uid"),
            replica_set("other-9b", "9", "other", "other-uid"),
        ];
        let plan = plan(&live, &sets).unwrap();
        assert_eq!((plan.from_revision(), plan.to_revision()), (10, 9));
        assert_eq!(plan.replica_set(), "web-9");
        assert_eq!(plan.template(), &template("web:9", None));
        assert!(plan.before().contains("image: web:10"), "{}", plan.before());
        assert!(plan.after().contains("image: web:9"), "{}", plan.after());
        assert!(
            !plan.after().contains(POD_TEMPLATE_HASH),
            "{}",
            plan.after()
        );
        assert!(!format!("{plan:?}").contains("web:9"), "{plan:?}");
    }

    // covers UP-163: an undo is refused, saying why, when nothing earlier is kept, the Deployment
    // never rolled out, is paused, or the earlier revision has the current template.
    #[test]
    fn an_undo_without_an_earlier_revision_is_refused_with_why() {
        let live = deployment("3", "web:3");
        let only = [replica_set("web-3", "3", "web:3", "dep-uid")];
        let none = plan(&live, &only).unwrap_err();
        assert!(
            none.starts_with("Nothing to undo: no revision before 3"),
            "{none}"
        );
        let mut fresh = deployment("1", "web:1");
        fresh["metadata"]
            .as_object_mut()
            .unwrap()
            .remove("annotations");
        assert!(
            plan(&fresh, &only)
                .unwrap_err()
                .contains("has not rolled out")
        );
        let mut paused = deployment("3", "web:3");
        paused["spec"]["paused"] = json!(true);
        let sets = [replica_set("web-2", "2", "web:2", "dep-uid")];
        assert!(plan(&paused, &sets).unwrap_err().contains("is paused"));
        let same = [
            replica_set("web-2", "2", "web:3", "dep-uid"),
            replica_set("web-3", "3", "web:3", "dep-uid"),
        ];
        assert_eq!(
            plan(&live, &same).unwrap_err(),
            "Nothing to undo: revision 2 has the same pod template as revision 3."
        );
        let mut not_controller = replica_set("web-2", "2", "web:2", "dep-uid");
        not_controller["metadata"]["ownerReferences"][0]["controller"] = json!(false);
        let current = replica_set("web-3", "3", "web:3", "dep-uid");
        assert!(plan(&live, &[not_controller, current]).is_err());
        // A template its controller has not numbered yet: revision 3 still holds the old one.
        let behind = [
            replica_set("web-2", "2", "web:2", "dep-uid"),
            replica_set("web-3", "3", "web:2b", "dep-uid"),
        ];
        assert!(
            plan(&live, &behind)
                .unwrap_err()
                .starts_with("Can't undo its rollout yet"),
        );
        assert!(
            plan(&live, &behind[..1])
                .unwrap_err()
                .starts_with("Can't undo its rollout yet"),
        );
    }

    // covers UP-163: two ReplicaSets claiming one revision make the undo ambiguous, whichever
    // revision it is: refused, never one picked.
    #[test]
    fn two_replica_sets_of_one_revision_are_refused() {
        let live = deployment("3", "web:3");
        let current = replica_set("web-3", "3", "web:3", "dep-uid");
        for twins in [
            [
                replica_set("web-2a", "2", "web:2", "dep-uid"),
                replica_set("web-2b", "2", "web:2b", "dep-uid"),
            ],
            [
                replica_set("web-2", "2", "web:2", "dep-uid"),
                replica_set("web-3b", "3", "web:3b", "dep-uid"),
            ],
        ] {
            let sets = [current.clone(), twins[0].clone(), twins[1].clone()];
            let why = plan(&live, &sets).unwrap_err();
            assert!(why.contains("claim revision"), "{why}");
            assert!(why.ends_with("ambiguous."), "{why}");
        }
        // Another Deployment's ReplicaSet of the same number is not one of its revisions.
        let other = replica_set("other-2", "2", "other", "other-uid");
        let sets = [
            current,
            replica_set("web-2", "2", "web:2", "dep-uid"),
            other,
        ];
        assert_eq!(plan(&live, &sets).unwrap().replica_set(), "web-2");
    }

    // covers UP-163: the binding is the template, revision and pause as read; a status update or
    // a scale does not move it.
    #[test]
    fn the_binding_holds_the_template_revision_and_pause() {
        let live = deployment("3", "web:3");
        let mut scaled = live.clone();
        scaled["spec"]["replicas"] = json!(5);
        scaled["status"] = json!({"replicas": 5});
        assert_eq!(binding(&live), binding(&scaled));
        for change in [
            |d: &mut Value| d["spec"]["template"]["spec"]["containers"][0]["image"] = json!("x"),
            |d: &mut Value| d["metadata"]["annotations"][REVISION] = json!("4"),
            |d: &mut Value| d["spec"]["paused"] = json!(true),
        ] {
            let mut moved = live.clone();
            change(&mut moved);
            assert_ne!(binding(&live), binding(&moved));
        }
    }

    // covers UP-163: the patch tests uid and version, then replaces the whole template; what the
    // cluster answered is kept unless it lost what was sent.
    #[test]
    fn the_patch_replaces_the_template_and_kept_checks_it() {
        let live = deployment("3", "web:3");
        let sets = [
            replica_set("web-2", "2", "web:2", "dep-uid"),
            replica_set("web-3", "3", "web:3", "dep-uid"),
        ];
        let mut plan = plan(&live, &sets).unwrap();
        let sent = patch("dep-uid", "100", &plan);
        assert_eq!(
            sent[0],
            json!({"op": "test", "path": "/metadata/uid", "value": "dep-uid"})
        );
        assert_eq!(
            sent[1],
            json!({"op": "test", "path": "/metadata/resourceVersion", "value": "100"})
        );
        assert_eq!(sent[2]["op"], "replace");
        assert_eq!(sent[2]["path"], "/spec/template");
        let mut answer = live.clone();
        answer["spec"]["template"] = plan.template().clone();
        answer["spec"]["template"]["spec"]["containers"][0]["imagePullPolicy"] = json!("Always");
        assert!(kept(&plan, &answer));
        answer["spec"]["template"]["spec"]["containers"][0]["image"] = json!("web:3");
        assert!(!kept(&plan, &answer));
        // Once the dry run stored a template, the write must store exactly that one: a field the
        // undo removes that admission puts back is not kept.
        let mut dry = live.clone();
        dry["spec"]["template"] = plan.template().clone();
        dry["spec"]["template"]["spec"]["containers"][0]["imagePullPolicy"] = json!("Always");
        plan.dry_run_stored(Some(&dry));
        assert!(kept(&plan, &dry));
        let mut restored = dry.clone();
        restored["spec"]["template"]["spec"]["containers"][0]["command"] = json!(["/old"]);
        assert!(!kept(&plan, &restored));
    }

    // covers UP-163: the ReplicaSets are listed by the Deployment's whole selector, labels and
    // expressions, or all of them when it has an empty one.
    #[test]
    fn replica_sets_are_listed_by_match_labels() {
        let live = deployment("3", "web:3");
        assert_eq!(selector(&live).as_deref(), Some("app=web"));
        let mut expressions = live.clone();
        expressions["spec"]["selector"]["matchExpressions"] =
            json!([{"key": "tier", "operator": "Exists"}]);
        let both = selector(&expressions).unwrap();
        assert!(both.contains("app=web") && both.contains("tier"), "{both}");
        let mut empty = live.clone();
        empty["spec"]["selector"] = json!({});
        assert_eq!(selector(&empty), None);
    }
}
