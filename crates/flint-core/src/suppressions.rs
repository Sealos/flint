//! Local problem suppressions, pinned to a context and API server like thresholds.
//! Feeds evaluate expiry on their normal grace-period timer, even on quiet clusters.

use jiff::Timestamp;
use serde::{Deserialize, Serialize};
use std::path::Path;
use tokio::sync::watch;

use crate::problem_list::known_owner;
use crate::problems::{Problem, ProblemKind, ProblemOwner, ProblemSubject};
use crate::settings::{SettingsError, lock_file, write_private_atomic};

const FILE: &str = "suppressions.toml";

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Scope {
    Object(ProblemSubject),
    Owner {
        namespace: String,
        owner: ProblemOwner,
    },
    Namespace(String),
}

pub fn namespace(subject: &ProblemSubject) -> Option<&str> {
    match subject {
        ProblemSubject::Node { .. } => None,
        ProblemSubject::ExternalSecrets(s) => s.namespace.as_deref(),
        ProblemSubject::Container { namespace, .. }
        | ProblemSubject::Pod { namespace, .. }
        | ProblemSubject::Job { namespace, .. }
        | ProblemSubject::Workload { namespace, .. }
        | ProblemSubject::Scaler { namespace, .. }
        | ProblemSubject::GitOps { namespace, .. }
        | ProblemSubject::HelmRelease { namespace, .. } => Some(namespace.as_str()),
    }
    .filter(|ns| !ns.is_empty())
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Suppression {
    pub cluster: String,
    /// For matching only. May contain credentials.
    pub server: String,
    pub kind: ProblemKind,
    pub scope: Scope,
    pub reason: String,
    pub who: String,
    pub expires_at: Timestamp,
}

impl Suppression {
    pub fn summary(&self) -> &'static str {
        crate::problems::summary_of(self.kind, None)
    }

    fn active(&self, now: Timestamp) -> bool {
        self.expires_at > now
            && !self.reason.trim().is_empty()
            && !self.who.trim().is_empty()
            && !self.cluster.is_empty()
            && !self.server.is_empty()
            && match &self.scope {
                Scope::Object(_) => true,
                Scope::Owner { owner, .. } => !owner.name.trim().is_empty(),
                Scope::Namespace(ns) => !ns.trim().is_empty(),
            }
    }

    pub fn matches(&self, server: &str, problem: &Problem, now: Timestamp) -> bool {
        let id = &problem.id;
        self.kind == id.kind
            && self.cluster == id.cluster.as_ref()
            && self.server == server
            && self.active(now)
            && match &self.scope {
                Scope::Object(subject) => *subject == id.subject,
                Scope::Owner {
                    namespace: ns,
                    owner,
                } => {
                    known_owner(problem) == Some(owner)
                        && namespace(&id.subject).unwrap_or_default() == ns
                }
                Scope::Namespace(ns) => namespace(&id.subject) == Some(ns.as_str()),
            }
    }
}

#[derive(Default, Serialize, Deserialize)]
struct Rules {
    rules: Vec<Suppression>,
}

fn read(path: &Path) -> Result<Rules, SettingsError> {
    match std::fs::read_to_string(path) {
        Ok(text) => toml::from_str(&text).map_err(|source| SettingsError::Parse {
            path: path.into(),
            source,
        }),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Rules::default()),
        Err(source) => Err(SettingsError::Read {
            path: path.into(),
            source,
        }),
    }
}

#[derive(Clone, Debug, Default)]
pub(crate) struct Store(watch::Sender<Vec<Suppression>>);

impl Store {
    pub(crate) fn load(dir: &Path) -> Self {
        Self(watch::channel(read(&dir.join(FILE)).unwrap_or_default().rules).0)
    }

    pub(crate) fn active(&self, now: Timestamp) -> Vec<Suppression> {
        self.0
            .borrow()
            .iter()
            .filter(|r| r.active(now))
            .cloned()
            .collect()
    }

    pub(crate) fn add(
        &self,
        dir: &Path,
        rule: Suppression,
        now: Timestamp,
    ) -> Result<(), SettingsError> {
        let path = dir.join(FILE);
        if !rule.active(now) {
            return Err(SettingsError::Invalid {
                path,
                reason: "A suppression needs a target, reason, author and future expiry".into(),
            });
        }
        let _lock = lock_file(&path).map_err(|source| SettingsError::Write {
            path: path.clone(),
            source,
        })?;
        let mut file = read(&path)?;
        file.rules.retain(|r| {
            r.active(now)
                && !(r.cluster == rule.cluster
                    && r.server == rule.server
                    && r.kind == rule.kind
                    && r.scope == rule.scope)
        });
        file.rules.push(rule);
        write_private_atomic(&path, &toml::to_string(&file)?)?;
        self.0.send_replace(file.rules);
        Ok(())
    }

    pub(crate) fn feed(&self, server: Option<&str>) -> Feed {
        Feed {
            store: self.clone(),
            server: server.unwrap_or_default().into(),
        }
    }
}

#[derive(Default)]
pub(crate) struct Feed {
    store: Store,
    server: String,
}

impl Feed {
    pub(crate) fn changes(&self) -> watch::Receiver<Vec<Suppression>> {
        self.store.0.subscribe()
    }

    /// Read one consistent set of rules for the entire classification pass.
    pub(crate) fn filter(
        &self,
        problems: &mut Vec<Problem>,
        now: Timestamp,
        mut hidden: impl FnMut(&Problem),
    ) {
        let rules = self.store.0.borrow();
        if rules.is_empty() {
            return;
        }
        problems.retain(|p| {
            let suppressed = rules.iter().any(|r| r.matches(&self.server, p, now));
            if suppressed {
                hidden(p);
            }
            !suppressed
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::problems::{HelmIssue, ProblemId, WorkloadKind};

    fn problem(kind: ProblemKind, subject: ProblemSubject) -> Problem {
        Problem {
            id: ProblemId {
                cluster: "dev".into(),
                kind,
                subject,
            },
            owner: None,
            owner_known: true,
            configured_hold_down: None,
            affected: 1,
            reason: None,
            since: None,
            detail: None,
        }
    }

    #[test]
    fn owner_scope_matches_only_known_siblings_in_the_same_namespace_kind_and_cluster() {
        let now = Timestamp::UNIX_EPOCH;
        let owner = ProblemOwner::workload(WorkloadKind::Deployment, "web");
        let rule = Suppression {
            cluster: "dev".into(),
            server: "https://one".into(),
            kind: ProblemKind::PodPending,
            scope: Scope::Owner {
                namespace: "apps".into(),
                owner: owner.clone(),
            },
            who: "operator".into(),
            reason: "maintenance".into(),
            expires_at: Timestamp::from_second(60).unwrap(),
        };
        let pod = |ns: &str, name: &str| {
            let mut p = problem(
                rule.kind,
                ProblemSubject::Pod {
                    namespace: ns.into(),
                    name: name.into(),
                    uid: None,
                },
            );
            p.owner = Some(owner.clone());
            p
        };
        let matches = |p: &Problem| rule.matches("https://one", p, now);
        let mut p = pod("apps", "web-1");
        assert!(matches(&p));
        assert!(matches(&pod("apps", "web-2")));
        assert!(!matches(&pod("other", "web-1")));
        assert!(!rule.matches("https://two", &p, now));
        p.owner_known = false;
        assert!(!matches(&p));
        p.owner_known = true;
        p.owner = None;
        assert!(!matches(&p));
        p.owner = Some(ProblemOwner::workload(WorkloadKind::Deployment, "api"));
        assert!(!matches(&p));
        let mut sibling = pod("apps", "web-2");
        sibling.id.cluster = "prod".into();
        assert!(!matches(&sibling));
        sibling.id.cluster = "dev".into();
        sibling.id.kind = ProblemKind::CrashLoop;
        assert!(!matches(&sibling));
    }

    #[test]
    fn stored_rules_follow_only_the_selected_problem_and_server_until_expiry() {
        let dir = tempfile::tempdir().unwrap();
        let now = Timestamp::UNIX_EPOCH;
        let mut p = problem(
            ProblemKind::HelmRelease(HelmIssue::StuckPending),
            ProblemSubject::HelmRelease {
                namespace: "apps".into(),
                name: "web".into(),
            },
        );
        let rule = Suppression {
            cluster: "dev".into(),
            server: "https://one".into(),
            kind: p.id.kind,
            scope: Scope::Object(p.id.subject.clone()),
            who: "operator".into(),
            reason: "planned upgrade".into(),
            expires_at: Timestamp::from_second(60).unwrap(),
        };
        let store = Store::load(dir.path());
        store.add(dir.path(), rule.clone(), now).unwrap();
        let restored = Store::load(dir.path());
        assert_eq!(restored.active(now), vec![rule.clone()]);
        assert!(restored.active(rule.expires_at).is_empty());
        assert!(rule.matches("https://one", &p, now));
        assert!(!rule.matches("https://two", &p, now));
        assert!(!rule.matches("https://one", &p, rule.expires_at));
        p.id.subject = ProblemSubject::HelmRelease {
            namespace: "apps".into(),
            name: "api".into(),
        };
        assert!(!rule.matches("https://one", &p, now));
        let broad = Suppression {
            scope: Scope::Namespace("apps".into()),
            ..rule
        };
        assert!(broad.matches("https://one", &p, now));
        p.id.cluster = "prod".into();
        assert!(!broad.matches("https://one", &p, now));
        p.id.cluster = "dev".into();
        p.id.kind = ProblemKind::HelmRelease(HelmIssue::Failed);
        assert!(!broad.matches("https://one", &p, now));
        p.id.kind = broad.kind;
        p.id.subject = ProblemSubject::HelmRelease {
            namespace: "other".into(),
            name: "api".into(),
        };
        assert!(!broad.matches("https://one", &p, now));
        assert!(
            store
                .add(
                    dir.path(),
                    Suppression {
                        reason: " ".into(),
                        ..broad
                    },
                    now
                )
                .is_err()
        );
    }
}
