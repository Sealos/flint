//! The order of the External Secrets screens' rows and how many of them are drawn: root causes
//! first, what is behind each under it, and what the person has opened up since.

// module-tests: external_secrets_tests.rs

use std::collections::BTreeMap;

use flint_core::external_secrets::{EsKind, Finding};

/// The most rows a list, or what is behind one root cause, draws before it is opened further.
pub const MAX_ROWS: usize = 100;
/// A root cause with no more than this behind it shows them without being opened.
pub const OPEN_GROUP_UP_TO: usize = 5;
/// The list name of the needs-attention list's [`Opened::more`].
pub const ATTENTION_LIST: &str = "attention";
/// The list name of the stores table's [`Opened::more`].
pub const STORES_LIST: &str = "stores";

/// Where a kind comes in a list: what others depend on first.
pub fn kind_rank(kind: EsKind) -> u8 {
    match kind {
        EsKind::SecretStore | EsKind::ClusterSecretStore => 0,
        EsKind::ClusterExternalSecret => 1,
        EsKind::ExternalSecret => 2,
    }
}

/// Every finding not behind another, stores first, each with the findings behind it.
pub fn grouped(findings: &[Finding]) -> Vec<(&Finding, Vec<&Finding>)> {
    let mut behind: BTreeMap<_, Vec<&Finding>> = BTreeMap::new();
    for finding in findings {
        if let Some(root) = &finding.behind {
            behind.entry(root).or_default().push(finding);
        }
    }
    let mut roots: Vec<&Finding> = findings.iter().filter(|f| f.behind.is_none()).collect();
    roots.sort_by_key(|f| (kind_rank(f.subject.kind), &f.subject));
    roots
        .into_iter()
        .map(|root| (root, behind.remove(&root.subject).unwrap_or_default()))
        .collect()
}

/// How far the person has opened a screen's lists.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Opened {
    /// The root causes drawn.
    pub attention: usize,
    /// The stores drawn.
    pub stores: usize,
    /// Root causes, by row id, whose own rows were shown or hidden by hand.
    pub groups: BTreeMap<String, bool>,
    /// The rows drawn behind a root cause, by its row id, where more than [`MAX_ROWS`].
    pub behind: BTreeMap<String, usize>,
}

impl Default for Opened {
    fn default() -> Self {
        Opened {
            attention: MAX_ROWS,
            stores: MAX_ROWS,
            groups: BTreeMap::new(),
            behind: BTreeMap::new(),
        }
    }
}

impl Opened {
    /// Whether the root cause `row`, with `total` behind it, shows them.
    pub fn is_open(&self, row: &str, total: usize) -> bool {
        self.groups
            .get(row)
            .copied()
            .unwrap_or(total <= OPEN_GROUP_UP_TO)
    }

    /// The most rows drawn behind the root cause `row`.
    pub fn behind_limit(&self, row: &str) -> usize {
        self.behind.get(row).copied().unwrap_or(MAX_ROWS)
    }

    /// Draws [`MAX_ROWS`] more of `list`: [`ATTENTION_LIST`], [`STORES_LIST`] or a root
    /// cause's row id.
    pub fn more(&mut self, list: &str) {
        let limit = match list {
            ATTENTION_LIST => &mut self.attention,
            STORES_LIST => &mut self.stores,
            row => self.behind.entry(row.to_owned()).or_insert(MAX_ROWS),
        };
        *limit = limit.saturating_add(MAX_ROWS);
    }
}
