//! Suspend a CronJob, or resume it (#1073). Kubernetes starts no new Job for a CronJob whose
//! `spec.suspend` is `true`; Jobs it started already keep running. The write path
//! (`write_actions`) runs both changes through the write gate like any other resource action, as
//! a merge patch of `spec.suspend` alone, bound to the uid and to the version read just before.
//!
//! A run whose time passes while the CronJob is suspended counts as missed. Once resumed,
//! Kubernetes may start a Job at once for the latest missed run, unless the CronJob's
//! `startingDeadlineSeconds` says that run is too late by then, and as its `concurrencyPolicy`
//! allows: the review reads that deadline so the confirmation can say so, and binds the write to
//! it, so a deadline changed since is a conflict.

use serde_json::{Value, json};

use crate::read::KindId;

/// CronJobs' API group.
pub const GROUP: &str = "batch";

/// CronJobs' resource name.
pub const CRON_JOBS: &str = "cronjobs";

/// The CronJob kind.
pub fn kind() -> KindId {
    KindId::new(GROUP, CRON_JOBS)
}

/// Whether `kind` is the CronJob kind.
pub fn is_cron_jobs(kind: &KindId) -> bool {
    *kind == self::kind()
}

/// A change to whether a CronJob starts Jobs on its schedule.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum SuspendChange {
    /// Set `spec.suspend: true`.
    Suspend,
    /// Set `spec.suspend: false`.
    Resume,
}

impl SuspendChange {
    /// The `spec.suspend` value this change sets.
    fn value(self) -> bool {
        self == SuspendChange::Suspend
    }

    fn verb(self) -> &'static str {
        match self {
            SuspendChange::Suspend => "suspend",
            SuspendChange::Resume => "resume",
        }
    }
}

fn raw(object: &Value) -> Option<&Value> {
    object.pointer("/spec/suspend")
}

/// Whether the CronJob `object` is suspended. `None` when its `spec.suspend` is neither absent
/// nor a boolean, which the API server would not store: neither change is offered then.
pub fn suspended(object: &Value) -> Option<bool> {
    match raw(object) {
        None | Some(Value::Null) => Some(false),
        Some(value) => value.as_bool(),
    }
}

/// Why `change` is not offered on a CronJob whose suspension reads `suspended`, after its name:
/// the change would do nothing.
pub fn refused(change: SuspendChange, suspended: Option<bool>) -> Option<&'static str> {
    match (change, suspended) {
        (_, None) => Some("has a suspend field Flint can't read"),
        (SuspendChange::Suspend, Some(true)) => Some("is suspended already"),
        (SuspendChange::Resume, Some(false)) => Some("is not suspended"),
        _ => None,
    }
}

/// Why a review refuses `change` to `live`, as the whole message: none when it is allowed.
pub(crate) fn invalid(change: SuspendChange, live: &Value) -> Option<String> {
    let state = suspended(live);
    let why = refused(change, state)?;
    Some(match state {
        None => format!("Can't {} it: it {why}.", change.verb()),
        Some(_) => format!("Nothing to change: it {why}."),
    })
}

/// The CronJob's `startingDeadlineSeconds`, if it has one: how late a missed run may still start.
pub fn starting_deadline(object: &Value) -> Option<i64> {
    object
        .pointer("/spec/startingDeadlineSeconds")
        .and_then(Value::as_i64)
}

/// How many Jobs the CronJob reports running (`status.active`).
pub fn active_jobs(object: &Value) -> usize {
    object
        .pointer("/status/active")
        .and_then(Value::as_array)
        .map_or(0, Vec::len)
}

/// What a review of a change to `live` binds it to, exactly as read: the raw `spec.suspend` (an
/// absent field and `false` are told apart), so a change made elsewhere since is a conflict, and
/// the raw `spec.startingDeadlineSeconds`, which the confirmation's promise about a missed run is
/// read from: another deadline by the run, or none, is a conflict too.
pub(crate) fn binding(live: &Value) -> Value {
    let field = |pointer| live.pointer(pointer).cloned().unwrap_or(Value::Null);
    json!({
        "suspend": field("/spec/suspend"),
        "startingDeadlineSeconds": field("/spec/startingDeadlineSeconds"),
    })
}

/// The JSON Merge Patch of `change`, bound to the CronJob's `uid`: `spec.suspend` alone.
pub(crate) fn patch(uid: &str, change: SuspendChange) -> Value {
    json!({"metadata": {"uid": uid}, "spec": {"suspend": change.value()}})
}

/// Whether the cluster kept `change`: `written` reads as suspended exactly when the change
/// suspends it.
pub(crate) fn kept(change: SuspendChange, written: &Value) -> bool {
    suspended(written) == Some(change.value())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cron_job(spec: Value) -> Value {
        json!({"apiVersion": "batch/v1", "kind": "CronJob",
               "metadata": {"name": "nightly", "uid": "u"}, "spec": spec})
    }

    // covers UP-160: an absent or false `spec.suspend` reads as running on its schedule, `true`
    // as suspended, and anything else as unreadable, which offers neither change.
    #[test]
    fn suspension_is_read_from_spec_suspend() {
        assert_eq!(suspended(&cron_job(json!({}))), Some(false));
        assert_eq!(suspended(&cron_job(json!({"suspend": false}))), Some(false));
        assert_eq!(suspended(&cron_job(json!({"suspend": true}))), Some(true));
        assert_eq!(suspended(&cron_job(json!({"suspend": "true"}))), None);
        assert_eq!(suspended(&cron_job(json!({"suspend": null}))), Some(false));
    }

    // covers UP-160: a change that would do nothing is refused, worded for the menu and for the
    // review; an unreadable field refuses both changes.
    #[test]
    fn a_change_that_does_nothing_is_refused() {
        use SuspendChange::{Resume, Suspend};
        assert_eq!(refused(Suspend, Some(false)), None);
        assert_eq!(refused(Resume, Some(true)), None);
        assert_eq!(refused(Suspend, Some(true)), Some("is suspended already"));
        assert_eq!(refused(Resume, Some(false)), Some("is not suspended"));
        assert!(refused(Suspend, None).is_some() && refused(Resume, None).is_some());
        assert_eq!(
            invalid(Resume, &cron_job(json!({}))).as_deref(),
            Some("Nothing to change: it is not suspended.")
        );
        assert_eq!(
            invalid(Suspend, &cron_job(json!({"suspend": 1}))).as_deref(),
            Some("Can't suspend it: it has a suspend field Flint can't read.")
        );
        assert_eq!(invalid(Suspend, &cron_job(json!({}))), None);
    }

    // covers UP-160: the patch is `spec.suspend` alone, bound to the uid; the binding keeps the
    // raw field, so an absent one and `false` are told apart.
    #[test]
    fn the_patch_and_binding_are_the_suspend_field_alone() {
        assert_eq!(
            patch("u", SuspendChange::Suspend),
            json!({"metadata": {"uid": "u"}, "spec": {"suspend": true}})
        );
        assert_eq!(
            patch("u", SuspendChange::Resume),
            json!({"metadata": {"uid": "u"}, "spec": {"suspend": false}})
        );
        assert_eq!(
            binding(&cron_job(json!({}))),
            json!({"suspend": null, "startingDeadlineSeconds": null})
        );
        assert_ne!(
            binding(&cron_job(json!({}))),
            binding(&cron_job(json!({"suspend": false})))
        );
    }

    // covers UP-160: the binding keeps the raw starting deadline the review read, so a deadline
    // changed, added or removed since is a conflict, whatever `spec.suspend` says.
    #[test]
    fn the_binding_holds_the_starting_deadline() {
        let with = |deadline: Value| {
            let mut spec = json!({"suspend": true});
            if !deadline.is_null() {
                spec["startingDeadlineSeconds"] = deadline;
            }
            binding(&cron_job(spec))
        };
        assert_eq!(
            with(json!(120)),
            json!({"suspend": true, "startingDeadlineSeconds": 120})
        );
        assert_ne!(with(json!(120)), with(json!(300)));
        assert_ne!(with(json!(120)), with(Value::Null));
        assert_ne!(with(Value::Null), with(json!(120)));
        assert_eq!(with(json!(120)), with(json!(120)));
    }

    // covers UP-160: the cluster kept a change only when the stored CronJob reads as it asked.
    #[test]
    fn kept_reads_the_stored_suspend_field() {
        let stored = |suspend: Value| cron_job(json!({"suspend": suspend}));
        assert!(kept(SuspendChange::Suspend, &stored(json!(true))));
        assert!(!kept(SuspendChange::Suspend, &stored(json!(false))));
        assert!(kept(SuspendChange::Resume, &stored(json!(false))));
        assert!(kept(SuspendChange::Resume, &cron_job(json!({}))));
        assert!(!kept(SuspendChange::Resume, &stored(json!(true))));
    }

    // covers UP-160: what the confirmation says is read from the live object: the deadline of
    // a missed run, and the Jobs running now.
    #[test]
    fn the_deadline_and_running_jobs_are_read_live() {
        let live = json!({"spec": {"startingDeadlineSeconds": 200},
                          "status": {"active": [{"name": "a"}, {"name": "b"}]}});
        assert_eq!(starting_deadline(&live), Some(200));
        assert_eq!(active_jobs(&live), 2);
        assert_eq!(starting_deadline(&json!({"spec": {}})), None);
        assert_eq!(active_jobs(&json!({})), 0);
        assert!(is_cron_jobs(&KindId::new("batch", "cronjobs")));
        assert!(!is_cron_jobs(&KindId::new("batch", "jobs")));
    }
}
