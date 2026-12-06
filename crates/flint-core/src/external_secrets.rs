//! The External Secrets operator's resources and their health (ADR-0023): `ExternalSecret`,
//! `ClusterExternalSecret`, `SecretStore` and `ClusterSecretStore`.
//!
//! - [`detect`] finds the kinds a cluster serves, at the preferred version discovery chose. A
//!   cluster that serves none of them has no External Secrets screen.
//! - [`model`] reads the fields health needs from each object, whatever version it was served at
//!   (`v1` and `v1beta1` name them alike).
//! - [`read_inventory`] lists the served kinds and checks which target Secrets exist, each
//!   request within its own deadline.
//! - [`Inventory::assess`] judges them against a caller-supplied clock: pure and synchronous, like
//!   [`problems`](crate::problems).
//! - [`refresh`] has the operator sync an `ExternalSecret` now, through the write gate.
//!
//! # No Secret values
//!
//! Nothing here reads a Secret's values. Whether a target Secret exists comes from a metadata
//! list narrowed to its name (`as=PartialObjectMetadataList`, `fieldSelector=metadata.name=`),
//! parsed into names only: whatever the server sends besides `metadata.name` is skipped by the
//! parser, never kept. Answers are fetched as text and parsed by Flint, so one that does not
//! parse is neither logged nor quoted in an error. Messages of the operator's conditions are
//! not kept either; only reasons that are plain identifiers are.

mod duration;
pub mod health;
pub mod model;
mod read;
pub mod refresh;

pub(crate) use read::target_presence;

use std::collections::BTreeMap;

use crate::discovery::ClusterDiscovery;
use crate::read::{KindId, KindInfo};

pub use health::{
    Assessment, EsProblem, Failure, Finding, KindCount, STALE_MIN_LATE, Stale, Subject,
    TARGET_MISSING_GRACE, UncheckedTarget, stale,
};
pub use model::{
    ClusterExternalSecret, CreationPolicy, ExternalSecret, Readiness, RefreshInterval,
    RefreshPolicy, SecretStore, StoreKey, StoreScope,
};
pub use read::{
    Inventory, KindRead, READ_DEADLINE, ReadGap, SecretPresence, TARGET_CHECKS_DEADLINE,
    TargetPresence, check_targets_within, read_inventory, read_inventory_within, read_kinds_within,
    targets_to_check,
};

/// The operator's API group.
pub const GROUP: &str = "external-secrets.io";

/// One of the four kinds this feature covers.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, serde::Serialize, serde::Deserialize,
)]
pub enum EsKind {
    ExternalSecret,
    ClusterExternalSecret,
    SecretStore,
    ClusterSecretStore,
}

impl EsKind {
    pub const ALL: [EsKind; 4] = [
        EsKind::ExternalSecret,
        EsKind::ClusterExternalSecret,
        EsKind::SecretStore,
        EsKind::ClusterSecretStore,
    ];

    /// The resource name in URLs (`externalsecrets`).
    pub const fn plural(self) -> &'static str {
        match self {
            EsKind::ExternalSecret => "externalsecrets",
            EsKind::ClusterExternalSecret => "clusterexternalsecrets",
            EsKind::SecretStore => "secretstores",
            EsKind::ClusterSecretStore => "clustersecretstores",
        }
    }

    /// The `kind` (`ExternalSecret`).
    pub const fn kind(self) -> &'static str {
        match self {
            EsKind::ExternalSecret => "ExternalSecret",
            EsKind::ClusterExternalSecret => "ClusterExternalSecret",
            EsKind::SecretStore => "SecretStore",
            EsKind::ClusterSecretStore => "ClusterSecretStore",
        }
    }

    /// Its group-qualified resource name for links.
    pub const fn qualified_plural(self) -> &'static str {
        match self {
            Self::ExternalSecret => "externalsecrets.external-secrets.io",
            Self::ClusterExternalSecret => "clusterexternalsecrets.external-secrets.io",
            Self::SecretStore => "secretstores.external-secrets.io",
            Self::ClusterSecretStore => "clustersecretstores.external-secrets.io",
        }
    }

    pub fn namespaced(self) -> bool {
        matches!(self, EsKind::ExternalSecret | EsKind::SecretStore)
    }

    /// Its identity in discovery and the navigation (`externalsecrets.external-secrets.io`).
    pub fn id(self) -> KindId {
        KindId::new(GROUP, self.plural())
    }
}

/// The kinds a cluster serves and can list, each at its preferred version.
#[derive(Debug, Clone, Default)]
pub struct EsoKinds {
    kinds: BTreeMap<EsKind, KindInfo>,
}

impl EsoKinds {
    pub fn get(&self, kind: EsKind) -> Option<&KindInfo> {
        self.kinds.get(&kind)
    }

    /// The served kinds, in [`EsKind::ALL`] order.
    pub fn served(&self) -> impl Iterator<Item = (EsKind, &KindInfo)> {
        self.kinds.iter().map(|(k, info)| (*k, info))
    }
}

/// Whether a cluster has the External Secrets feature.
#[derive(Debug, Clone)]
pub enum Detection {
    /// At least one of the four kinds is served and listable.
    Served(EsoKinds),
    /// None is: no screen, and nothing is read.
    NotServed,
    /// Discovery could not vouch for the group (its API service is down or stale), so none was
    /// found but that proves nothing. Ask again after the next discovery.
    Unknown,
}

impl Detection {
    pub fn kinds(&self) -> Option<&EsoKinds> {
        match self {
            Detection::Served(kinds) => Some(kinds),
            Detection::NotServed | Detection::Unknown => None,
        }
    }
}

/// The External Secrets kinds in a cluster's discovery.
pub fn detect(discovery: &ClusterDiscovery) -> Detection {
    detect_kinds(&discovery.kinds, &discovery.incomplete_groups)
}

/// [`detect`] over discovery's parts: every kind at its group's preferred version, and the
/// groups it could not vouch for.
pub fn detect_kinds(kinds: &[KindInfo], incomplete_groups: &[String]) -> Detection {
    let found: BTreeMap<EsKind, KindInfo> = EsKind::ALL
        .into_iter()
        .filter_map(|es| {
            kinds
                .iter()
                .find(|k| k.group() == GROUP && k.plural() == es.plural() && k.is_listable())
                .map(|k| (es, k.clone()))
        })
        .collect();
    if !found.is_empty() {
        Detection::Served(EsoKinds { kinds: found })
    } else if incomplete_groups.iter().any(|g| g == GROUP) {
        Detection::Unknown
    } else {
        Detection::NotServed
    }
}

#[cfg(test)]
mod tests {
    use kube::api::ApiResource;

    use super::*;

    fn kind(group: &str, version: &str, plural: &str, verbs: &[&str]) -> KindInfo {
        KindInfo {
            resource: ApiResource {
                group: group.into(),
                version: version.into(),
                api_version: format!("{group}/{version}"),
                kind: plural.into(),
                plural: plural.into(),
            },
            singular: String::new(),
            short_names: Vec::new(),
            scale: Default::default(),
            namespaced: true,
            verbs: verbs.iter().map(|v| (*v).to_owned()).collect(),
        }
    }

    // covers UP-129
    #[test]
    fn detects_the_served_kinds_at_their_preferred_version() {
        let kinds = vec![
            kind("apps", "v1", "deployments", &["list"]),
            kind(GROUP, "v1", "externalsecrets", &["list", "watch"]),
            kind(GROUP, "v1", "clustersecretstores", &["list", "watch"]),
            // Served but not listable: no list to judge.
            kind(GROUP, "v1", "secretstores", &["get"]),
        ];
        let Detection::Served(found) = detect_kinds(&kinds, &[]) else {
            panic!("not detected");
        };
        let served: Vec<EsKind> = found.served().map(|(k, _)| k).collect();
        assert_eq!(served, [EsKind::ExternalSecret, EsKind::ClusterSecretStore]);
        assert_eq!(
            found.get(EsKind::ExternalSecret).unwrap().api_version(),
            "external-secrets.io/v1"
        );
        assert!(found.get(EsKind::SecretStore).is_none());
    }

    // covers UP-129
    #[test]
    fn a_cluster_without_the_kinds_has_no_feature() {
        let kinds = vec![kind("apps", "v1", "deployments", &["list"])];
        assert!(matches!(detect_kinds(&kinds, &[]), Detection::NotServed));
        assert!(matches!(
            detect_kinds(&kinds, &["metrics.k8s.io".into()]),
            Detection::NotServed
        ));
        // Discovery could not vouch for the group: unknown, not absent.
        assert!(matches!(
            detect_kinds(&kinds, &[GROUP.into()]),
            Detection::Unknown
        ));
        // A look-alike group is not the operator's.
        let other = vec![kind(
            "external-secrets.example",
            "v1",
            "externalsecrets",
            &["list"],
        )];
        assert!(detect_kinds(&other, &[]).kinds().is_none());
    }

    #[test]
    fn kinds_name_themselves() {
        assert_eq!(
            EsKind::ClusterSecretStore.id().as_str(),
            "clustersecretstores.external-secrets.io"
        );
        assert!(EsKind::SecretStore.namespaced());
        assert!(!EsKind::ClusterExternalSecret.namespaced());
        assert_eq!(EsKind::ExternalSecret.kind(), "ExternalSecret");
    }
}
