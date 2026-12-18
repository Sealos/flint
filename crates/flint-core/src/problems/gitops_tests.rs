use super::*;
use crate::problems::ProblemWaits;
use serde_json::json;

fn object(kind: GitOpsKind, spec: Value, status: Value) -> Object {
    let input = json!({
        "apiVersion": format!("{}/{}", kind.group(), kind.versions()[0]), "kind": kind.kind(),
        "metadata": {"namespace": "ops", "name": "shop", "uid": "one", "generation": 2,
                     "creationTimestamp": "2020-01-01T00:00:00Z"},
        "spec": spec, "status": status
    });
    match kind {
        GitOpsKind::ArgoApplication => serde_json::from_value::<ArgoApplication>(input).unwrap().0,
        GitOpsKind::FluxKustomization => {
            serde_json::from_value::<FluxKustomization>(input)
                .unwrap()
                .0
        }
        GitOpsKind::FluxHelmRelease => serde_json::from_value::<FluxHelmRelease>(input).unwrap().0,
    }
}

fn pass(item: &Object, seconds: i64) -> Vec<Problem> {
    let start: Timestamp = "2026-01-01T00:00:00Z".parse().unwrap();
    let now = start + jiff::SignedDuration::from_secs(seconds);
    let classifier = Classifier::new("one", now).with_waits(ProblemWaits {
        gitops_after: 60,
        ..Default::default()
    });
    let mut found = Vec::new();
    classifier.gitops(item, &mut found);
    found
}

#[test]
fn argo_reports_degradation_and_failed_sync_with_the_last_deployment() {
    let item = object(
        GitOpsKind::ArgoApplication,
        json!({}),
        json!({
        "history":[{"revision":"old"},{"revision":"live"}],
        "health":{"status":"Degraded","message":"pods unavailable"},
        "sync":{"status":"OutOfSync","revision":"target"},
        "conditions":[{"type":"ComparisonError","message":"hook failed"}],
        "operationState":{"phase":"Failed","message":"hook failed Bearer confidential"}
        }),
    );
    let found = pass(&item, 0);
    assert_eq!(found.len(), 3);
    for (p, (issue, message)) in found.iter().zip([
        (GitOpsIssue::Degraded, "pods unavailable"),
        (GitOpsIssue::SyncFailed, "hook failed"),
        (GitOpsIssue::OutOfSync, "hook failed"),
    ]) {
        assert_eq!(p.kind(), ProblemKind::GitOps(item.kind, issue));
        assert!(
            matches!(&p.id.subject, ProblemSubject::GitOps { namespace, name, .. } if namespace == "ops" && name == "shop")
        );
        let shown = p.description();
        assert!(
            shown.contains("desired target · applied live") && shown.contains(message),
            "{shown}"
        );
        assert!(!shown.contains("confidential"));
        assert!(!p.summary().contains(message));
    }
}

const FLUX: [GitOpsKind; 2] = [GitOpsKind::FluxKustomization, GitOpsKind::FluxHelmRelease];

#[test]
fn flux_reports_ready_false_and_failed_reconciliation() {
    for kind in FLUX {
        for (condition, issue) in [
            (
                json!({"type":"Ready","status":"False","message":"source missing"}),
                GitOpsIssue::NotReady,
            ),
            (
                json!({"type":"Ready","status":"False","reason":"ReconciliationFailed","message":"source missing"}),
                GitOpsIssue::ReconciliationFailed,
            ),
            (
                json!({"type":"Stalled","status":"True","message":"source missing"}),
                GitOpsIssue::ReconciliationFailed,
            ),
        ] {
            let mut status = json!({"conditions":[condition],"lastAttemptedRevision":"new"});
            if kind == GitOpsKind::FluxHelmRelease {
                status["history"] = json!([{"status":"failed","chartVersion":"new"},{"status":"deployed","chartVersion":"old"}]);
            } else {
                status["lastAppliedRevision"] = json!("old");
            }
            let found = pass(&object(kind, json!({}), status), 0);
            assert_eq!(found.len(), 1);
            assert_eq!(found[0].kind(), ProblemKind::GitOps(kind, issue));
            assert!(
                found[0]
                    .description()
                    .contains("desired new · applied old · source missing")
            );
        }
    }
}

#[test]
fn undated_drift_and_suspension_have_the_configured_hold_down() {
    for kind in [GitOpsKind::ArgoApplication, FLUX[0], FLUX[1]] {
        let (item, issue) = if kind == GitOpsKind::ArgoApplication {
            (
                object(kind, json!({}), json!({"sync":{"status":"OutOfSync"}})),
                GitOpsIssue::OutOfSync,
            )
        } else {
            (
                object(
                    kind,
                    json!({"suspend":true}),
                    json!({"conditions":[{"type":"Ready","status":"False"}]}),
                ),
                GitOpsIssue::Suspended,
            )
        };
        let found = pass(&item, 0);
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].kind(), ProblemKind::GitOps(kind, issue));
        assert_eq!(found[0].since, None);
        assert_eq!(
            found[0].hold_down(),
            Some(jiff::SignedDuration::from_secs(60))
        );
        let healthy = object(
            kind,
            json!({}),
            json!({"sync":{"status":"Synced"},"conditions":[{"type":"Ready","status":"True"}]}),
        );
        assert!(pass(&healthy, 0).is_empty());
    }
}

#[test]
fn a_reported_transition_can_establish_age_on_the_first_pass() {
    let item = object(
        GitOpsKind::ArgoApplication,
        json!({}),
        json!({"sync":{"status":"OutOfSync","lastTransitionTime":"2026-01-01T00:00:00Z"}}),
    );
    assert!(pass(&item, 30).is_empty());
    let found = pass(&item, 61);
    assert_eq!(found.len(), 1);
    assert_eq!(found[0].hold_down(), None);
    for kind in FLUX {
        let item = object(
            kind,
            json!({"suspend":true}),
            json!({"conditions":[{"type":"Suspended","status":"True","message":"paused","lastTransitionTime":"2026-01-01T00:00:00Z"}]}),
        );
        assert!(pass(&item, 30).is_empty());
        let found = pass(&item, 61);
        assert_eq!(found[0].hold_down(), None);
        assert!(found[0].description().contains("paused"));
    }
}

#[test]
fn argo_unknown_sync_requires_an_active_comparison_error() {
    let classify = |conditions: Value| {
        let item = object(
            GitOpsKind::ArgoApplication,
            json!({}),
            json!({
                "sync": {"status": "Unknown"},
                "health": {"status": "Healthy"},
                "operationState": {"phase": "Succeeded"},
                "conditions": conditions
            }),
        );
        pass(&item, 0)
    };
    assert!(classify(json!([])).is_empty());
    let mut error = json!({
        "type": "ComparisonError", "message": "manifest generation failed",
        "lastTransitionTime": "2026-01-01T00:00:00Z"
    });
    for status in [None, Some("True")] {
        if let Some(status) = status {
            error["status"] = json!(status);
        }
        let found = classify(json!([error]));
        assert_eq!(found.len(), 1);
        assert_eq!(
            found[0].kind(),
            ProblemKind::GitOps(GitOpsKind::ArgoApplication, GitOpsIssue::SyncFailed)
        );
        assert_eq!(
            found[0].since,
            Some("2026-01-01T00:00:00Z".parse().unwrap())
        );
        assert!(
            found[0]
                .description()
                .contains("manifest generation failed")
        );
    }
    error["status"] = json!("False");
    assert!(classify(json!([error])).is_empty());
}

#[test]
fn argo_sync_error_uses_the_current_condition_and_multi_source_revisions() {
    let item = object(
        GitOpsKind::ArgoApplication,
        json!({}),
        json!({
            "sync": {"revisions": ["new-a", "new-b"]},
            "history": [{"revisions": ["old-a", "old-b"]}],
            "operationState": {"phase": "Succeeded", "message": "old result"},
            "conditions": [{"type": "ComparisonError"}, {"type": "SyncError", "message": "denied"}]
        }),
    );
    let found = pass(&item, 0);
    assert_eq!(found.len(), 1);
    assert_eq!(
        found[0].kind(),
        ProblemKind::GitOps(item.kind, GitOpsIssue::SyncFailed)
    );
    assert!(
        found[0]
            .description()
            .contains("desired new-a, new-b · applied old-a, old-b · denied")
    );
}

#[test]
fn flux_ignores_failures_from_a_previous_generation() {
    for kind in FLUX {
        let item = object(
            kind,
            json!({}),
            json!({"conditions": [
                {"type": "Ready", "status": "False", "observedGeneration": 1},
                {"type": "Stalled", "status": "True", "observedGeneration": 1}
            ]}),
        );
        assert!(pass(&item, 0).is_empty());
    }
}

fn argo_at(status: Value) -> Vec<Problem> {
    pass(&object(GitOpsKind::ArgoApplication, json!({}), status), 0)
}

#[test]
fn argo_reports_the_newer_of_a_failed_operation_and_an_active_error() {
    let failed_at = "2025-12-01T00:00:00Z";
    let later = "2025-12-31T00:00:00Z";
    let earlier = "2025-11-01T00:00:00Z";
    for kind in ["ComparisonError", "SyncError"] {
        for (finished, condition, shown, since) in [
            (Some(failed_at), Some(later), "cannot render", Some(later)),
            (
                Some(failed_at),
                Some(earlier),
                "hook failed",
                Some(failed_at),
            ),
            (
                Some(failed_at),
                Some(failed_at),
                "hook failed",
                Some(failed_at),
            ),
            // An undated condition does not show that it is the newer failure.
            (Some(failed_at), None, "hook failed", Some(failed_at)),
            (None, Some(later), "cannot render", Some(later)),
            (None, None, "hook failed", None),
        ] {
            let found = argo_at(json!({
                "sync": {"status": "Unknown"},
                "operationState": {"phase": "Failed", "message": "hook failed",
                                   "finishedAt": finished},
                "conditions": [{"type": kind, "message": "cannot render",
                                "lastTransitionTime": condition}]
            }));
            let case = format!("{kind} {finished:?} {condition:?}");
            assert_eq!(found.len(), 1, "{case}");
            assert!(found[0].description().contains(shown), "{case}");
            assert_eq!(
                found[0].since,
                since.map(|at| at.parse().unwrap()),
                "{case}"
            );
        }
    }
}

// Automated sync reports a failed operation again as a later SyncError: still the same failure.
#[test]
fn argo_keeps_the_age_of_a_failed_operation_that_a_sync_error_repeats() {
    let repeated = json!({"type": "SyncError", "lastTransitionTime": "2025-12-02T00:00:00Z",
                          "message": "Failed last sync attempt to abc: hook failed"});
    let status = |conditions: Value| {
        json!({
            "operationState": {"phase": "Failed", "message": "hook failed",
                               "finishedAt": "2025-12-01T00:00:00Z"},
            "conditions": conditions
        })
    };
    let found = argo_at(status(json!([repeated])));
    assert_eq!(found.len(), 1);
    assert_eq!(
        found[0].since,
        Some("2025-12-01T00:00:00Z".parse().unwrap())
    );

    // A comparison that fails after it is a new failure.
    let found = argo_at(status(json!([
        {"type": "ComparisonError", "lastTransitionTime": "2025-12-03T00:00:00Z",
         "message": "cannot render"},
        repeated
    ])));
    assert_eq!(found.len(), 1);
    assert_eq!(
        found[0].since,
        Some("2025-12-03T00:00:00Z".parse().unwrap())
    );
    assert!(found[0].description().contains("cannot render"));
}

#[test]
fn argo_drift_shows_an_operation_message_only_when_the_operation_failed() {
    let drift = |phase: &str, message: &str| {
        let found = argo_at(json!({
            "sync": {"status": "OutOfSync", "revision": "target"},
            "history": [{"revision": "live"}],
            "operationState": {"phase": phase, "message": message}
        }));
        let drift = found
            .iter()
            .find(|p| {
                p.kind() == ProblemKind::GitOps(GitOpsKind::ArgoApplication, GitOpsIssue::OutOfSync)
            })
            .unwrap();
        drift.description()
    };
    let synced = drift("Succeeded", "successfully synced (all tasks run)");
    assert!(synced.contains("desired target · applied live"), "{synced}");
    assert!(!synced.contains("successfully synced"), "{synced}");
    assert!(!drift("Running", "waiting for hooks").contains("waiting"));
    for phase in ["Failed", "Error"] {
        assert!(drift(phase, "hook failed").contains("hook failed"));
    }
}

// v2beta1 and the Kustomization betas have no history: the applied revision is in the status.
#[test]
fn flux_reads_the_fields_of_its_older_versions() {
    for (kind, version) in [
        (GitOpsKind::FluxHelmRelease, "v2beta1"),
        (GitOpsKind::FluxHelmRelease, "v2beta2"),
        (GitOpsKind::FluxKustomization, "v1beta1"),
        (GitOpsKind::FluxKustomization, "v1beta2"),
    ] {
        let input = json!({
            "apiVersion": format!("{}/{version}", kind.group()), "kind": kind.kind(),
            "metadata": {"namespace": "ops", "name": "shop"},
            "spec": {"suspend": false},
            "status": {"lastAttemptedRevision": "new", "lastAppliedRevision": "old",
                       "conditions": [{"type": "Ready", "status": "False",
                                       "reason": "ReconciliationFailed",
                                       "message": "upgrade failed"}]}
        });
        let item = match kind {
            GitOpsKind::FluxHelmRelease => {
                serde_json::from_value::<FluxHelmRelease>(input).unwrap().0
            }
            _ => {
                serde_json::from_value::<FluxKustomization>(input)
                    .unwrap()
                    .0
            }
        };
        let found = pass(&item, 0);
        assert_eq!(found.len(), 1);
        assert!(
            found[0]
                .description()
                .contains("desired new · applied old · upgrade failed")
        );
    }
}
