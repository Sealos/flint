//! Read-only GitOps health. Project objects on decode so the feed never stores manifests,
//! Helm values, credentials or unreduced controller messages.

// module-tests: gitops_tests.rs

use std::{borrow::Cow, collections::HashMap};

use jiff::Timestamp;
use k8s_openapi::{NamespaceResourceScope, apimachinery::pkg::apis::meta::v1::ObjectMeta};
use serde::Deserialize;
use serde_json::Value;

use super::{Classifier, Problem, ProblemDetail, ProblemKind, ProblemSubject};

/// A namespaced resource reconciled by Argo CD or Flux.
#[derive(
    Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, serde::Serialize, Deserialize,
)]
pub enum GitOpsKind {
    ArgoApplication,
    FluxKustomization,
    FluxHelmRelease,
}

impl GitOpsKind {
    pub const fn group(self) -> &'static str {
        self.groups()[0]
    }
    pub(super) const fn groups(self) -> &'static [&'static str] {
        match self {
            Self::ArgoApplication => &["argoproj.io"],
            Self::FluxKustomization => &["kustomize.toolkit.fluxcd.io"],
            Self::FluxHelmRelease => &["helm.toolkit.fluxcd.io"],
        }
    }

    pub const fn version(self) -> &'static str {
        match self {
            Self::ArgoApplication => "v1alpha1",
            Self::FluxKustomization => "v1",
            Self::FluxHelmRelease => "v2",
        }
    }

    pub const fn kind(self) -> &'static str {
        match self {
            Self::ArgoApplication => "Application",
            Self::FluxKustomization => "Kustomization",
            Self::FluxHelmRelease => "HelmRelease",
        }
    }

    pub const fn resource(self) -> &'static str {
        match self {
            Self::ArgoApplication => "applications",
            Self::FluxKustomization => "kustomizations",
            Self::FluxHelmRelease => "helmreleases",
        }
    }

    pub const fn qualified_plural(self) -> &'static str {
        match self {
            Self::ArgoApplication => "applications.argoproj.io",
            Self::FluxKustomization => "kustomizations.kustomize.toolkit.fluxcd.io",
            Self::FluxHelmRelease => "helmreleases.helm.toolkit.fluxcd.io",
        }
    }
}

/// The failing state, independent of changing revisions and controller messages.
#[derive(
    Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, serde::Serialize, Deserialize,
)]
pub enum GitOpsIssue {
    Degraded,
    OutOfSync,
    SyncFailed,
    NotReady,
    ReconciliationFailed,
    Suspended,
}

impl GitOpsIssue {
    pub(super) const fn summary(self) -> &'static str {
        match self {
            Self::Degraded => "Argo CD Application is degraded",
            Self::OutOfSync => "Argo CD Application is out of sync",
            Self::SyncFailed => "Argo CD sync failed",
            Self::NotReady => "Flux resource is not ready",
            Self::ReconciliationFailed => "Flux reconciliation failed",
            Self::Suspended => "Flux reconciliation is suspended",
        }
    }
}

#[derive(Deserialize)]
struct Raw {
    metadata: ObjectMeta,
    #[serde(default)]
    spec: Value,
    #[serde(default)]
    status: Value,
}

#[derive(Clone, Debug)]
pub(crate) struct Object {
    metadata: ObjectMeta,
    kind: GitOpsKind,
    findings: Vec<Finding>,
}

#[derive(Clone, Debug)]
struct Finding {
    issue: GitOpsIssue,
    since: Option<Timestamp>,
    detail: Option<ProblemDetail>,
}

macro_rules! resource {
    ($kind:ident) => {
        #[derive(Clone, Debug, Deserialize)]
        #[serde(from = "Raw")]
        pub(crate) struct $kind(pub(crate) Object);
        impl From<Raw> for $kind {
            fn from(raw: Raw) -> Self {
                Self(raw.project(GitOpsKind::$kind))
            }
        }
        impl kube::Resource for $kind {
            type DynamicType = ();
            type Scope = NamespaceResourceScope;
            fn kind(_: &()) -> Cow<'_, str> {
                GitOpsKind::$kind.kind().into()
            }
            fn group(_: &()) -> Cow<'_, str> {
                GitOpsKind::$kind.group().into()
            }
            fn version(_: &()) -> Cow<'_, str> {
                GitOpsKind::$kind.version().into()
            }
            fn plural(_: &()) -> Cow<'_, str> {
                GitOpsKind::$kind.resource().into()
            }
            fn meta(&self) -> &ObjectMeta {
                &self.0.metadata
            }
            fn meta_mut(&mut self) -> &mut ObjectMeta {
                &mut self.0.metadata
            }
        }
    };
}
resource!(ArgoApplication);
resource!(FluxKustomization);
resource!(FluxHelmRelease);

fn text(value: &Value) -> Option<&str> {
    value.as_str().map(str::trim).filter(|s| !s.is_empty())
}

fn time(value: &Value) -> Option<Timestamp> {
    text(value)?.parse().ok()
}

/// Multi-source Applications report one revision per source.
fn revisions(status: &Value) -> Option<Cow<'_, str>> {
    if let Some(revision) = text(&status["revision"]) {
        return Some(Cow::Borrowed(revision));
    }
    let revisions = status["revisions"]
        .as_array()?
        .iter()
        .filter_map(text)
        .collect::<Vec<_>>();
    (!revisions.is_empty()).then(|| Cow::Owned(revisions.join(", ")))
}

impl Raw {
    fn project(self, kind: GitOpsKind) -> Object {
        let mut findings = Vec::new();
        if self.metadata.deletion_timestamp.is_none() {
            if kind == GitOpsKind::ArgoApplication {
                self.argo(&mut findings)
            } else {
                self.flux(&mut findings)
            }
        }
        Object {
            metadata: self.metadata,
            kind,
            findings,
        }
    }

    fn conditions(&self) -> impl Iterator<Item = &Value> {
        self.status["conditions"].as_array().into_iter().flatten()
    }

    fn argo(&self, out: &mut Vec<Finding>) {
        let sync = &self.status["sync"];
        let health = &self.status["health"];
        let op = &self.status["operationState"];
        // sync.revision names the compared target even when it has never been deployed.
        let desired = revisions(sync)
            .or_else(|| text(&self.spec["source"]["targetRevision"]).map(Cow::Borrowed));
        let applied = self.status["history"]
            .as_array()
            .and_then(|history| history.last())
            .and_then(revisions)
            .or_else(|| {
                (op["phase"] == "Succeeded")
                    .then(|| revisions(&op["syncResult"]))
                    .flatten()
            });
        let applied = applied.as_deref().or_else(|| {
            if sync["status"] == "Synced" {
                desired.as_deref()
            } else {
                None
            }
        });
        let sync_error = self.conditions().find(|c| c["type"] == "SyncError");
        let error_message = sync_error
            .or_else(|| self.conditions().find(|c| c["type"] == "ComparisonError"))
            .and_then(|c| text(&c["message"]));
        let mut add = |issue, since, message: Option<&str>| {
            out.push(Finding::new(
                issue,
                since,
                desired.as_deref(),
                applied,
                message.or(error_message),
            ));
        };
        if health["status"] == "Degraded" {
            add(
                GitOpsIssue::Degraded,
                time(&health["lastTransitionTime"]),
                text(&health["message"]),
            );
        }
        if matches!(text(&op["phase"]), Some("Failed" | "Error")) {
            add(
                GitOpsIssue::SyncFailed,
                time(&op["finishedAt"]),
                text(&op["message"]),
            );
        } else if let Some(error) = sync_error {
            add(
                GitOpsIssue::SyncFailed,
                time(&error["lastTransitionTime"]),
                error_message,
            );
        }
        if sync["status"] == "OutOfSync" {
            add(
                GitOpsIssue::OutOfSync,
                time(&sync["lastTransitionTime"]),
                text(&sync["message"])
                    .or(error_message)
                    .or_else(|| text(&op["message"])),
            );
        }
    }

    fn flux(&self, out: &mut Vec<Finding>) {
        let desired = text(&self.status["lastAttemptedRevision"])
            .or_else(|| text(&self.spec["chart"]["spec"]["version"]));
        let applied = text(&self.status["lastAppliedRevision"]).or_else(|| {
            self.status["history"]
                .as_array()?
                .iter()
                .find(|h| h["status"] == "deployed")
                .and_then(|h| text(&h["chartVersion"]))
        });
        let current = |c: &&Value| {
            c["observedGeneration"]
                .as_i64()
                .zip(self.metadata.generation)
                .is_none_or(|(seen, current)| seen >= current)
        };
        let suspended = self
            .conditions()
            .filter(current)
            .find(|c| c["type"] == "Suspended" && c["status"] == "True");
        // Suspension freezes status, including a previous Ready=False.
        let (issue, condition) = if self.spec["suspend"]
            .as_bool()
            .unwrap_or(suspended.is_some())
        {
            (GitOpsIssue::Suspended, suspended)
        } else {
            let ready = self
                .conditions()
                .filter(current)
                .find(|c| c["type"] == "Ready");
            if ready.is_some_and(|c| c["status"] == "True") {
                return;
            }
            let failed = self.conditions().filter(current).find(|c| {
                (c["type"] == "Stalled" && c["status"] == "True")
                    || (c["type"] == "ReconciliationFailed" && c["status"] == "True")
                    || (c["type"] == "Reconciling"
                        && c["status"] == "True"
                        && c["reason"] == "ProgressingWithRetry")
                    || (c["status"] == "False"
                        && (c["type"] == "Released"
                            || c["type"] == "Reconciled"
                            || text(&c["reason"]).is_some_and(|r| r.ends_with("Failed"))))
            });
            if failed.is_some() {
                (GitOpsIssue::ReconciliationFailed, failed)
            } else if ready.is_some_and(|c| c["status"] == "False") {
                (GitOpsIssue::NotReady, ready)
            } else {
                return;
            }
        };
        out.push(Finding::new(
            issue,
            condition.and_then(|c| time(&c["lastTransitionTime"])),
            desired,
            applied,
            condition.and_then(|c| text(&c["message"]).or_else(|| text(&c["reason"]))),
        ));
    }
}

impl Finding {
    fn new(
        issue: GitOpsIssue,
        since: Option<Timestamp>,
        desired: Option<&str>,
        applied: Option<&str>,
        message: Option<&str>,
    ) -> Self {
        // Leave space for both revisions and the message in the 200-character server summary.
        let revision = |value: Option<&str>| {
            let value = crate::cluster::SafeErrorText::server(value.unwrap_or("unknown"));
            let mut chars = value.as_str().chars();
            let mut shown: String = chars.by_ref().take(64).collect();
            if chars.next().is_some() {
                shown.push('…');
            }
            shown
        };
        let mut detail = format!(
            "desired {} · applied {}",
            revision(desired),
            revision(applied)
        );
        if let Some(message) = message {
            detail.push_str(" · ");
            detail.push_str(message);
        }
        Self {
            issue,
            since,
            detail: ProblemDetail::message(Some(&detail)),
        }
    }
}

/// Only continuous observations count. Rebuild on every pass to forget missing, unreadable,
/// recovered or recreated objects. Neither creation nor the latest refresh dates a transition.
pub(crate) type History = HashMap<ProblemSubject, Timestamp>;

impl Classifier {
    pub(crate) fn gitops(
        &self,
        object: &Object,
        previous: &History,
        next: &mut History,
        out: &mut Vec<Problem>,
    ) {
        let meta = &object.metadata;
        let (Some(namespace), Some(name)) = (&meta.namespace, &meta.name) else {
            return;
        };
        for finding in &object.findings {
            let subject = ProblemSubject::GitOps {
                kind: object.kind,
                namespace: namespace.clone(),
                name: name.clone(),
                uid: meta.uid.clone(),
            };
            let mut since = finding.since;
            if matches!(
                finding.issue,
                GitOpsIssue::OutOfSync | GitOpsIssue::Suspended
            ) {
                let start = since
                    .or_else(|| previous.get(&subject).copied())
                    .unwrap_or(self.now);
                next.insert(subject.clone(), start);
                if self.now.duration_since(start) <= self.gitops_after {
                    continue;
                }
                since = Some(start);
            }
            let mut problem = self.problem(
                ProblemKind::GitOps(object.kind, finding.issue),
                subject,
                None,
                None,
                since,
            );
            problem.detail = finding.detail.clone();
            out.push(problem);
        }
    }
}

#[cfg(test)]
#[path = "gitops_tests.rs"]
mod tests;
