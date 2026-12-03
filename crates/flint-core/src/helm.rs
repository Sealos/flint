//! Read-only Helm releases (ADR-0004), read from the release records Helm keeps in the cluster:
//! the list, one release's details, history, values and manifest. No `helm` program is needed.
//!
//! Every read goes through the cluster's own read client, on the connection Flint admitted, so it
//! takes no credential of its own and runs no program: a cluster that signs in with an exec
//! plugin reads Helm releases as it reads anything else. The core checks the view's pin before,
//! during and after each read ([`crate::handle::CoreHandle::helm_read`]).
//!
//! Records are read and decoded in-process with bounded memory (`storage`). Lists ask for
//! metadata only, so they never carry a Secret's data, and a record is fetched by name once its
//! labels say it is one. What is shown is masked as before: values and the manifest's secrets
//! (`mask`), and a failure reason held to the rules for a server's error text. Errors are
//! Flint's own words and never quote the server.
//!
//! Releases are read from Secrets, Helm's default, and from ConfigMaps where that driver is
//! used. A cluster whose credentials may not list Secrets across the cluster is read namespace by
//! namespace, and the list says it is a limited view ([`LimitedView`]), never that there are no
//! releases.

use std::sync::Arc;
use std::time::Duration;

use futures::StreamExt as _;

use crate::read::{is_dns1123_label, is_dns1123_subdomain};
use crate::recheck::ContextPin;
use crate::redact;

mod mask;
mod storage;

use mask::HiddenValues;
pub use mask::{MASK, mask_manifest, mask_values};
use storage::{Driver, Full, Stored, Summary, chart_label};

/// How long one query may take, all of its requests together.
const READ_TIMEOUT: Duration = Duration::from_secs(60);
/// How often a running query checks that its connection still holds.
pub(crate) const RECHECK_EVERY: Duration = Duration::from_millis(250);
/// The most releases listed, and revisions of one release.
pub const MAX_ROWS: usize = 1000;
/// Helm's longest release name.
const MAX_RELEASE_NAME: usize = 53;
/// Records fetched at once for a list or a history.
const CONCURRENT_RECORDS: usize = 8;

/// Why Helm data could not be shown. The text is safe to show: none of it comes from the cluster.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum HelmError {
    #[error("This cluster is not connected.")]
    NotConnected,
    #[error("This cluster's kubeconfig changed. Reopen Helm releases.")]
    Changed,
    #[error(
        "This cluster's kubeconfig can't be confirmed right now, so Helm releases were not read."
    )]
    Unsettled,
    #[error("That is not a valid release name or namespace.")]
    InvalidRelease,
    #[error("The release was not found.")]
    NotFound,
    #[error(
        "This cluster's credentials may not read Secrets, where Helm keeps its releases, so \
         releases can't be shown."
    )]
    Forbidden,
    #[error("The cluster did not accept this cluster's credentials.")]
    Unauthorized,
    #[error("Flint could not reach the cluster.")]
    Unreachable,
    #[error("The cluster did not answer in time.")]
    TimedOut,
    #[error("A release record is larger than Flint will read.")]
    OutputTooLarge,
    #[error("A release record could not be read.")]
    BadOutput,
    #[error("The cluster answered with an error (HTTP {0}).")]
    Failed(u16),
    #[error("Helm releases could not be read.")]
    NotRead,
    #[error("The core is not running.")]
    Stopped,
}

/// The definition a Helm view opened on. Reads are refused once the context no longer has it,
/// even if a later edit puts the same values back.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HelmPin {
    pub(crate) pin: ContextPin,
    /// [`crate::recheck::ContextHistory::definition_revision`] when pinned.
    pub(crate) revision: u64,
}

/// One release, by a name and namespace safe to put in a request path.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct ReleaseRef {
    name: String,
    namespace: String,
}

impl ReleaseRef {
    pub fn new(name: &str, namespace: &str) -> Result<Self, HelmError> {
        if name.len() > MAX_RELEASE_NAME
            || !is_dns1123_subdomain(name)
            || !is_dns1123_label(namespace)
        {
            return Err(HelmError::InvalidRelease);
        }
        Ok(Self {
            name: name.to_owned(),
            namespace: namespace.to_owned(),
        })
    }

    pub fn name(&self) -> &str {
        &self.name
    }

    pub fn namespace(&self) -> &str {
        &self.namespace
    }
}

/// What can be asked. Every variant only reads.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HelmQuery {
    List,
    Details(ReleaseRef),
    History(ReleaseRef),
    Values(ReleaseRef),
    Manifest(ReleaseRef),
}

/// A release in the list: its newest revision.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HelmRelease {
    pub name: String,
    pub namespace: String,
    pub revision: u64,
    pub updated: String,
    pub status: String,
    pub chart: String,
}

/// One revision of a release.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HelmRevision {
    pub revision: u64,
    pub updated: String,
    pub status: String,
    pub chart: String,
    pub description: String,
}

/// A release's details. Deliberately not its notes or stored values: charts often print
/// passwords in their notes.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct HelmDetails {
    pub name: String,
    pub namespace: String,
    pub revision: u64,
    pub status: String,
    pub description: String,
    pub first_deployed: String,
    pub last_deployed: String,
    pub chart: String,
    pub chart_version: String,
    pub app_version: String,
}

/// A list read namespace by namespace because Secrets can't be listed across the cluster.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LimitedView {
    /// The namespaces whose releases were read, sorted.
    pub read: Vec<String>,
    /// Namespaces that could not be read, or were not tried.
    pub unread: usize,
}

impl LimitedView {
    /// One line saying what the list leaves out.
    pub fn note(&self) -> String {
        const SHOWN: usize = 3;
        let mut names = self
            .read
            .iter()
            .take(SHOWN)
            .cloned()
            .collect::<Vec<_>>()
            .join(", ");
        if self.read.len() > SHOWN {
            names.push_str(&format!(" and {} more", self.read.len() - SHOWN));
        }
        let only = if self.read.len() == 1 {
            "namespace"
        } else {
            "namespaces"
        };
        format!(
            "Limited view: this cluster's credentials may read Secrets only in the {only} \
             {names}, so releases elsewhere are not shown."
        )
    }
}

/// What a query returned, with secrets already masked.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HelmOutput {
    Releases {
        releases: Arc<[HelmRelease]>,
        /// There may be more than [`MAX_ROWS`].
        truncated: bool,
        /// Only some namespaces could be read.
        limited: Option<LimitedView>,
    },
    Details(Arc<HelmDetails>),
    History(Arc<[HelmRevision]>),
    /// Values or a manifest, as YAML.
    Text(Arc<str>),
}

/// Runs `query` with `client`, the cluster's read client, within [`READ_TIMEOUT`].
pub(crate) async fn run(client: &kube::Client, query: &HelmQuery) -> Result<HelmOutput, HelmError> {
    tokio::time::timeout(READ_TIMEOUT, read(client, query))
        .await
        .map_err(|_| HelmError::TimedOut)?
}

async fn read(client: &kube::Client, query: &HelmQuery) -> Result<HelmOutput, HelmError> {
    match query {
        HelmQuery::List => list(client).await,
        HelmQuery::History(release) => history(client, release).await,
        HelmQuery::Details(release) | HelmQuery::Values(release) | HelmQuery::Manifest(release) => {
            let latest = storage::latest(client, release).await?;
            let mut full: Full = storage::record(client, &latest).await?;
            if full.version == 0 {
                full.version = latest.version;
            }
            let query = query.clone();
            tokio::task::spawn_blocking(move || shown(&query, full))
                .await
                .map_err(|_| HelmError::BadOutput)?
        }
    }
}

/// What details, values or a manifest show of one record, masked against its own values.
fn shown(query: &HelmQuery, mut full: Full) -> Result<HelmOutput, HelmError> {
    let config = full.config.take().unwrap_or(serde_json::Value::Null);
    match query {
        HelmQuery::Values(_) => Ok(HelmOutput::Text(mask_values(config)?.into())),
        HelmQuery::Manifest(_) => {
            let hidden = HiddenValues::from_values(&config);
            Ok(HelmOutput::Text(
                hidden.mask_manifest(&full.manifest).into(),
            ))
        }
        HelmQuery::Details(release) => {
            let hidden = HiddenValues::from_values(&config);
            Ok(HelmOutput::Details(Arc::new(details(
                release, full, &hidden,
            ))))
        }
        HelmQuery::List | HelmQuery::History(_) => Err(HelmError::BadOutput),
    }
}

/// A record's details, scrubbed against its revision's values (`hidden`).
fn details(release: &ReleaseRef, full: Full, hidden: &HiddenValues) -> HelmDetails {
    let chart = full.chart.map(|c| c.metadata).unwrap_or_default();
    let or = |text: String, fallback: &str| {
        if text.is_empty() {
            fallback.to_owned()
        } else {
            text
        }
    };
    HelmDetails {
        name: or(full.name, release.name()),
        namespace: or(full.namespace, release.namespace()),
        revision: full.version,
        description: status_text(&full.info.status, &full.info.description, Some(hidden)),
        status: full.info.status,
        first_deployed: full.info.first_deployed,
        last_deployed: full.info.last_deployed,
        chart: hidden.scrub_text(&chart.name),
        chart_version: hidden.scrub_text(&chart.version),
        app_version: hidden.scrub_text(&chart.app_version),
    }
}

/// Every revision `client` can list, newest first, with each one's summary when its record can
/// be read. A record that can't be read still shows what its labels say.
async fn summaries(client: &kube::Client, stored: Vec<Stored>) -> Vec<(Stored, Option<Summary>)> {
    futures::stream::iter(stored)
        .map(|stored| async move {
            let summary = storage::record::<Summary>(client, &stored).await.ok();
            (stored, summary)
        })
        .buffered(CONCURRENT_RECORDS)
        .collect()
        .await
}

/// The status a row shows: the record's, or its label's when the record says none.
fn row_status(stored: &Stored, summary: Option<&Summary>) -> String {
    summary
        .map(|s| s.info.status.clone())
        .filter(|status| !status.is_empty())
        .unwrap_or_else(|| stored.status.clone())
}

async fn history(client: &kube::Client, release: &ReleaseRef) -> Result<HelmOutput, HelmError> {
    let mut stored = storage::revisions(client, release).await?;
    if stored.is_empty() {
        return Err(HelmError::NotFound);
    }
    stored.sort_by_key(|s| std::cmp::Reverse(s.version));
    stored.truncate(MAX_ROWS);
    let revisions = summaries(client, stored)
        .await
        .into_iter()
        .map(|(stored, summary)| {
            let status = row_status(&stored, summary.as_ref());
            HelmRevision {
                revision: stored.version,
                updated: summary
                    .as_ref()
                    .map(|s| s.info.last_deployed.clone())
                    .unwrap_or_default(),
                chart: chart_label(summary.as_ref().and_then(|s| s.chart.as_ref())),
                description: status_text(
                    &status,
                    summary.as_ref().map_or("", |s| &s.info.description),
                    None,
                ),
                status,
            }
        })
        .collect::<Vec<_>>();
    Ok(HelmOutput::History(revisions.into()))
}

/// The storage objects of every release `client` may list, and whether the list is cut short or
/// limited to some namespaces.
struct Listing {
    stored: Vec<Stored>,
    truncated: bool,
    limited: Option<LimitedView>,
}

/// Secrets across the cluster, then ConfigMaps where they can be read; namespace by namespace
/// when Secrets can't be listed across the cluster.
async fn listing(client: &kube::Client) -> Result<Listing, HelmError> {
    match storage::list_stored(client, Driver::Secrets, None, None).await {
        Ok((mut stored, truncated)) => {
            // The ConfigMap driver is chosen explicitly and rarely: where its list is refused,
            // releases in Secrets still show.
            if let Ok((more, _)) =
                storage::list_stored(client, Driver::ConfigMaps, None, None).await
            {
                stored.extend(more);
            }
            Ok(Listing {
                stored,
                truncated,
                limited: None,
            })
        }
        Err(HelmError::Forbidden) => namespace_by_namespace(client).await,
        Err(error) => Err(error),
    }
}

/// [`listing`] one namespace at a time: the namespaces the cluster lists, or only the context's
/// own when it lists none.
async fn namespace_by_namespace(client: &kube::Client) -> Result<Listing, HelmError> {
    let mut namespaces = match storage::list_metadata(
        client,
        "/api/v1/namespaces",
        None,
        storage::MAX_NAMESPACES + 1,
    )
    .await
    {
        Ok((items, _)) if !items.is_empty() => items
            .into_iter()
            .map(|meta| meta.name)
            .filter(|name| is_dns1123_label(name))
            .collect::<Vec<_>>(),
        _ => vec![client.default_namespace().to_owned()],
    };
    namespaces.sort();
    let mut unread = namespaces.len().saturating_sub(storage::MAX_NAMESPACES);
    namespaces.truncate(storage::MAX_NAMESPACES);
    let results = futures::stream::iter(namespaces)
        .map(|namespace| async move {
            let read = storage::list_stored(client, Driver::Secrets, Some(&namespace), None).await;
            let more = match &read {
                Ok(_) => storage::list_stored(client, Driver::ConfigMaps, Some(&namespace), None)
                    .await
                    .ok(),
                Err(_) => None,
            };
            (namespace, read, more)
        })
        .buffered(CONCURRENT_RECORDS)
        .collect::<Vec<_>>()
        .await;
    let mut listing = Listing {
        stored: Vec::new(),
        truncated: false,
        limited: None,
    };
    let mut read = Vec::new();
    let mut failure = None;
    for (namespace, secrets, config_maps) in results {
        match secrets {
            Ok((stored, truncated)) => {
                listing.stored.extend(stored);
                listing.truncated |= truncated;
                if let Some((more, _)) = config_maps {
                    listing.stored.extend(more);
                }
                read.push(namespace);
            }
            Err(error) => {
                unread += 1;
                if error != HelmError::Forbidden {
                    failure.get_or_insert(error);
                }
            }
        }
    }
    if read.is_empty() {
        return Err(failure.unwrap_or(HelmError::Forbidden));
    }
    listing.limited = Some(LimitedView { read, unread });
    Ok(listing)
}

/// The newest revision of each release, as `helm list` shows them: one that is uninstalled (its
/// history kept) or replaced is left out. Sorted by name, then namespace.
fn newest(stored: Vec<Stored>) -> Vec<Stored> {
    let mut by_release: std::collections::HashMap<(String, String), Stored> =
        std::collections::HashMap::new();
    for stored in stored {
        let key = (stored.namespace.clone(), stored.release.clone());
        match by_release.get(&key) {
            // Secrets come first, so they win a tie with a ConfigMap.
            Some(kept) if kept.version >= stored.version => {}
            _ => {
                by_release.insert(key, stored);
            }
        }
    }
    let mut newest: Vec<Stored> = by_release
        .into_values()
        .filter(|s| !matches!(s.status.as_str(), "uninstalled" | "superseded"))
        .collect();
    newest.sort_by(|a, b| {
        (a.release.as_str(), a.namespace.as_str()).cmp(&(b.release.as_str(), b.namespace.as_str()))
    });
    newest
}

async fn list(client: &kube::Client) -> Result<HelmOutput, HelmError> {
    let listing = listing(client).await?;
    let mut newest = newest(listing.stored);
    let truncated = listing.truncated || newest.len() > MAX_ROWS;
    newest.truncate(MAX_ROWS);
    let releases = summaries(client, newest)
        .await
        .into_iter()
        .map(|(stored, summary)| HelmRelease {
            status: row_status(&stored, summary.as_ref()),
            updated: summary
                .as_ref()
                .map(|s| s.info.last_deployed.clone())
                .unwrap_or_default(),
            chart: chart_label(summary.as_ref().and_then(|s| s.chart.as_ref())),
            revision: stored.version,
            name: stored.release,
            namespace: stored.namespace,
        })
        .collect::<Vec<_>>();
    Ok(HelmOutput::Releases {
        releases: releases.into(),
        truncated,
        limited: listing.limited,
    })
}

/// The most of a failure reason shown, after redaction.
const REASON_CHARS: usize = 300;
/// Follows a failure reason that redaction changed.
pub const REASON_MASKED: &str = "(some values masked)";

/// Stands for a failed revision's reason where that revision's values are not loaded.
pub const REASON_IN_DETAILS: &str = "Failed. Details show the reason for the current revision.";

/// A release status in words. A failed one gives Helm's stored reason ([`failure_reason`]) only
/// with its revision's values (`hidden`) to scrub against, and [`REASON_IN_DETAILS`] without
/// them; any other status gets fixed words.
fn status_text(status: &str, description: &str, hidden: Option<&HiddenValues>) -> String {
    let fixed = match status {
        "deployed" => "Deployed.",
        "superseded" => "Replaced by a later revision.",
        "failed" => {
            return hidden.map_or_else(
                || REASON_IN_DETAILS.to_owned(),
                |hidden| failure_reason(description, hidden),
            );
        }
        "uninstalled" => "Uninstalled.",
        "uninstalling" => "Uninstalling.",
        "pending-install" => "Install in progress.",
        "pending-upgrade" => "Upgrade in progress.",
        "pending-rollback" => "Rollback in progress.",
        _ => "No description.",
    };
    fixed.to_owned()
}

/// Helm's stored reason for a failed release, on one line and held to the rules for a server's
/// error text ([`redact::hide_server_values`]): credentials, bearer values and every quoted value
/// are hidden, then the revision's own values (`hidden`), and only then is the line
/// cut. A reason redaction changed ends with [`REASON_MASKED`].
fn failure_reason(description: &str, hidden: &HiddenValues) -> String {
    let shown = hidden.scrub_text(&redact::hide_server_values(description));
    let line = redact::first_line(&shown, REASON_CHARS);
    if line.is_empty() {
        "Failed. Helm stored no reason.".to_owned()
    } else if shown == description {
        format!("Failed: {line}")
    } else {
        format!("Failed: {line} {REASON_MASKED}")
    }
}

#[cfg(test)]
#[path = "helm_tests.rs"]
mod tests;
