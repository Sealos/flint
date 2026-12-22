//! Local problem suppressions, pinned to a context and API server like thresholds.
//! Feeds evaluate expiry on their normal grace-period timer, even on quiet clusters.

use jiff::Timestamp;
use serde::{Deserialize, Serialize};
use std::path::Path;
use tokio::sync::watch;

use crate::alerts::{AlertKey, AlertSubject, alert_kind};
use crate::problem_list::known_owner;
use crate::problems::{Problem, ProblemKind, ProblemOwner, ProblemSubject, Scaler};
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

    /// Names this exact rule, expiry included, so a control drawn for it never acts on the rule
    /// that has since replaced it. It says nothing of the server, whose URL may hold credentials.
    pub fn id(&self) -> String {
        use std::hash::{DefaultHasher, Hash as _, Hasher as _};
        let mut hasher = DefaultHasher::new();
        format!("{self:?}").hash(&mut hasher);
        format!("{:016x}", hasher.finish())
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

    /// Whether this rule hides the problems of the alert `key`, for when they cannot be looked at.
    /// `None` when only they can say: an alert names the controller, and a rule can name one pod.
    pub fn covers(&self, key: &AlertKey) -> Option<bool> {
        let alike = alert_kind(self.kind);
        let subject = &key.subject;
        let covered = match &self.scope {
            _ if alike != key.kind => Some(false),
            Scope::Namespace(ns) => Some(subject.namespace() == Some(ns.as_str())),
            Scope::Owner {
                namespace: ns,
                owner,
            } => Some(match subject {
                AlertSubject::Workload {
                    namespace,
                    owner: of,
                } => namespace == ns && of == owner,
                // NodeClaims raise the alert of their NodePool.
                AlertSubject::Scaler { name, .. } => *name == owner.name,
                _ => false,
            }),
            Scope::Object(object) => {
                let own = AlertKey::of(self.kind, object, None);
                let through_owner = match object {
                    ProblemSubject::Scaler {
                        scaler: Scaler::NodeClaim,
                        ..
                    } => matches!(subject, AlertSubject::Scaler { .. }),
                    _ => {
                        matches!(subject, AlertSubject::Workload { .. })
                            && subject.namespace() == namespace(object)
                    }
                };
                if own.subject == *subject {
                    Some(true)
                } else if through_owner {
                    None
                } else {
                    Some(false)
                }
            }
        };
        // Several kinds of problem share this alert, and the rule hides one of them.
        let shared = alike != self.kind || matches!(self.kind, ProblemKind::HelmRelease(_));
        covered.filter(|covered| !(*covered && shared))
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

/// Whether any of the `rules` hides `problem` of `server`.
pub fn hides(rules: &[Suppression], server: &str, problem: &Problem, now: Timestamp) -> bool {
    rules.iter().any(|rule| rule.matches(server, problem, now))
}

#[derive(Default, Serialize, Deserialize)]
struct Rules {
    rules: Vec<Suppression>,
}

fn read<T: Default + serde::de::DeserializeOwned>(path: &Path) -> Result<T, SettingsError> {
    match std::fs::read_to_string(path) {
        Ok(text) => toml::from_str(&text).map_err(|source| SettingsError::Parse {
            path: path.into(),
            source,
        }),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(T::default()),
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
        Self(watch::channel(read::<Rules>(&dir.join(FILE)).unwrap_or_default().rules).0)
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
        let mut file: Rules = read(&path)?;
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

    /// Ends the rule [`Suppression::id`] names, and tells the running feeds. Everything else in
    /// the file stays, also what this version cannot read. `false` when the file no longer holds
    /// it: what it does hold is then taken over, so a list shows that.
    pub(crate) fn remove(&self, dir: &Path, id: &str) -> Result<bool, SettingsError> {
        let path = dir.join(FILE);
        let _lock = lock_file(&path).map_err(|source| SettingsError::Write {
            path: path.clone(),
            source,
        })?;
        let mut file: toml::Table = read(&path)?;
        let is_it = |rule: &toml::Value| {
            (rule.clone().try_into::<Suppression>()).is_ok_and(|rule| rule.id() == id)
        };
        let rules = file.get_mut("rules").and_then(toml::Value::as_array_mut);
        let at = (rules.as_ref()).and_then(|rules| rules.iter().position(is_it));
        if let (Some(rules), Some(at)) = (rules, at) {
            rules.remove(at);
            write_private_atomic(&path, &toml::to_string(&file)?)?;
            self.0
                .send_modify(|held| held.retain(|rule| rule.id() != id));
        } else {
            self.0.send_replace(read::<Rules>(&path)?.rules);
        }
        Ok(at.is_some())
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

    /// Takes the hidden problems out of `problems` and returns them, by one consistent set of
    /// rules for the entire classification pass.
    pub(crate) fn filter(&self, problems: &mut Vec<Problem>, now: Timestamp) -> Vec<Problem> {
        let rules = self.store.0.borrow();
        if rules.is_empty() {
            return Vec::new();
        }
        let (hidden, shown) = std::mem::take(problems)
            .into_iter()
            .partition(|problem| hides(&rules, &self.server, problem, now));
        *problems = shown;
        hidden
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
    fn ending_a_rule_removes_only_it_from_the_file_and_tells_the_feeds() {
        let dir = tempfile::tempdir().unwrap();
        let now = Timestamp::UNIX_EPOCH;
        let node = |name: &str| ProblemSubject::Node {
            name: name.into(),
            uid: None,
        };
        let rule = |name: &str, seconds| Suppression {
            cluster: "dev".into(),
            server: "https://one".into(),
            kind: ProblemKind::NodeNotReady,
            scope: Scope::Object(node(name)),
            who: "operator".into(),
            reason: "maintenance".into(),
            expires_at: Timestamp::from_second(seconds).unwrap(),
        };
        let store = Store::load(dir.path());
        let feed = store.feed(Some("https://one"));
        let mut changes = feed.changes();
        let (n1, n2) = (rule("n1", 60), rule("n2", 60));
        store.add(dir.path(), n1.clone(), now).unwrap();
        store.add(dir.path(), n2.clone(), now).unwrap();
        let found = || {
            ["n1", "n2"]
                .map(|n| problem(ProblemKind::NodeNotReady, node(n)))
                .to_vec()
        };
        let mut problems = found();
        let hidden = feed.filter(&mut problems, now);
        assert_eq!((problems.len(), hidden.len()), (0, 2));

        changes.mark_unchanged();
        assert!(store.remove(dir.path(), &n1.id()).unwrap());
        assert!(changes.has_changed().unwrap());
        assert_eq!(store.active(now), vec![n2.clone()]);
        assert_eq!(Store::load(dir.path()).active(now), vec![n2.clone()]);
        let mut problems = found();
        assert_eq!(feed.filter(&mut problems, now).len(), 1);
        assert_eq!(problems[0].id.subject, node("n1"));

        // A control drawn for a rule replaced since ends nothing.
        let longer = rule("n2", 120);
        store.add(dir.path(), longer.clone(), now).unwrap();
        assert!(!store.remove(dir.path(), &n2.id()).unwrap());
        assert_eq!(store.active(now), vec![longer]);

        // A file that cannot be read keeps every rule in force.
        std::fs::write(dir.path().join(FILE), "not toml =").unwrap();
        let id = store.active(now)[0].id();
        assert!(store.remove(dir.path(), &id).is_err());
        assert_eq!(store.active(now).len(), 1);
    }

    #[test]
    fn a_rule_says_which_alerts_it_hides_as_far_as_it_can_know() {
        let web = ProblemOwner::workload(WorkloadKind::Deployment, "web");
        let pod = ProblemSubject::Pod {
            namespace: "apps".into(),
            name: "web-1".into(),
            uid: None,
        };
        let covers = |kind, scope, key: &AlertKey| {
            let rule = Suppression {
                cluster: "dev".into(),
                server: "https://one".into(),
                kind,
                scope,
                who: "operator".into(),
                reason: "maintenance".into(),
                expires_at: Timestamp::UNIX_EPOCH,
            };
            rule.covers(key)
        };
        let kind = ProblemKind::PodPending;
        let alert = AlertKey::of(kind, &pod, Some(&web));
        let owner = |name: &str| Scope::Owner {
            namespace: "apps".into(),
            owner: ProblemOwner::workload(WorkloadKind::Deployment, name),
        };
        let ns = |ns: &str| Scope::Namespace(ns.into());
        assert_eq!(covers(kind, ns("apps"), &alert), Some(true));
        assert_eq!(covers(kind, ns("other"), &alert), Some(false));
        assert_eq!(
            covers(ProblemKind::CrashLoop, ns("apps"), &alert),
            Some(false)
        );
        assert_eq!(covers(kind, owner("web"), &alert), Some(true));
        assert_eq!(covers(kind, owner("api"), &alert), Some(false));
        // The rule names the pod, the alert its controller.
        assert_eq!(covers(kind, Scope::Object(pod.clone()), &alert), None);
        let own = AlertKey::of(kind, &pod, None);
        assert_eq!(covers(kind, Scope::Object(pod), &own), Some(true));
        // One of the two issues that share a release's alert.
        let release = ProblemSubject::HelmRelease {
            namespace: "apps".into(),
            name: "web".into(),
        };
        let stuck = ProblemKind::HelmRelease(HelmIssue::StuckPending);
        let alert = AlertKey::of(stuck, &release, None);
        assert_eq!(covers(stuck, Scope::Object(release), &alert), None);
    }

    #[test]
    fn ending_a_rule_leaves_every_other_entry_of_the_file_as_it_is() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(FILE);
        let now = Timestamp::from_second(1000).unwrap();
        let rule = |name: &str, seconds| Suppression {
            cluster: "dev".into(),
            server: "https://one".into(),
            kind: ProblemKind::NodeNotReady,
            scope: Scope::Object(ProblemSubject::Node {
                name: name.into(),
                uid: None,
            }),
            who: "operator".into(),
            reason: "maintenance".into(),
            expires_at: Timestamp::from_second(seconds).unwrap(),
        };
        let (expired, chosen) = (rule("old", 10), rule("n1", 5000));
        let rules = vec![expired.clone(), chosen.clone()];
        let mut text = toml::to_string(&Rules { rules }).unwrap();
        let store = Store::default();
        store.0.send_replace(vec![expired.clone(), chosen.clone()]);
        // A rule of a kind this version does not know.
        text.push_str("\n[[rules]]\nkind = \"FromTheFuture\"\nnote = \"by hand\"\n");
        std::fs::write(&path, text).unwrap();
        assert!(store.remove(dir.path(), &chosen.id()).unwrap());
        assert!(store.active(now).is_empty());
        let left: toml::Table = std::fs::read_to_string(&path).unwrap().parse().unwrap();
        let left = left["rules"].as_array().unwrap();
        assert_eq!(left.len(), 2);
        assert_eq!(left[0].clone().try_into::<Suppression>().unwrap(), expired);
        assert_eq!(left[1]["note"].as_str(), Some("by hand"));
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
