//! Local problem suppressions, pinned to a context and API server like thresholds.
//! Feeds evaluate expiry on their normal grace-period timer, even on quiet clusters.

use jiff::Timestamp;
use serde::{Deserialize, Serialize};
use std::path::Path;
use tokio::sync::watch;

use crate::problems::{ProblemId, ProblemKind, ProblemSubject};
use crate::settings::{SettingsError, lock_file, write_private_atomic};

const FILE: &str = "suppressions.toml";

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Scope {
    Object(ProblemSubject),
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
            && !matches!(&self.scope, Scope::Namespace(ns) if ns.trim().is_empty())
    }

    pub fn matches(&self, server: &str, id: &ProblemId, now: Timestamp) -> bool {
        self.kind == id.kind
            && self.cluster == id.cluster.as_ref()
            && self.server == server
            && self.active(now)
            && match &self.scope {
                Scope::Object(subject) => *subject == id.subject,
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
        problems: &mut Vec<crate::problems::Problem>,
        now: Timestamp,
        mut hidden: impl FnMut(&crate::problems::Problem),
    ) {
        let rules = self.store.0.borrow();
        if rules.is_empty() {
            return;
        }
        problems.retain(|p| {
            let suppressed = rules.iter().any(|r| r.matches(&self.server, &p.id, now));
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
    use crate::problems::HelmIssue;

    #[test]
    fn stored_rules_follow_only_the_selected_problem_and_server_until_expiry() {
        let dir = tempfile::tempdir().unwrap();
        let now = Timestamp::UNIX_EPOCH;
        let mut id = ProblemId {
            cluster: "dev".into(),
            kind: ProblemKind::HelmRelease(HelmIssue::StuckPending),
            subject: ProblemSubject::HelmRelease {
                namespace: "apps".into(),
                name: "web".into(),
            },
        };
        let rule = Suppression {
            cluster: "dev".into(),
            server: "https://one".into(),
            kind: id.kind,
            scope: Scope::Object(id.subject.clone()),
            who: "operator".into(),
            reason: "planned upgrade".into(),
            expires_at: Timestamp::from_second(60).unwrap(),
        };
        let store = Store::load(dir.path());
        store.add(dir.path(), rule.clone(), now).unwrap();
        let restored = Store::load(dir.path());
        assert_eq!(restored.active(now), vec![rule.clone()]);
        assert!(restored.active(rule.expires_at).is_empty());
        assert!(rule.matches("https://one", &id, now));
        assert!(!rule.matches("https://two", &id, now));
        assert!(!rule.matches("https://one", &id, rule.expires_at));
        id.subject = ProblemSubject::HelmRelease {
            namespace: "apps".into(),
            name: "api".into(),
        };
        assert!(!rule.matches("https://one", &id, now));
        let broad = Suppression {
            scope: Scope::Namespace("apps".into()),
            ..rule
        };
        assert!(broad.matches("https://one", &id, now));
        id.cluster = "prod".into();
        assert!(!broad.matches("https://one", &id, now));
        id.cluster = "dev".into();
        id.kind = ProblemKind::HelmRelease(HelmIssue::Failed);
        assert!(!broad.matches("https://one", &id, now));
        id.kind = broad.kind;
        id.subject = ProblemSubject::HelmRelease {
            namespace: "other".into(),
            name: "api".into(),
        };
        assert!(!broad.matches("https://one", &id, now));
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
