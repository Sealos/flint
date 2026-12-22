//! Read-only Helm releases (ADR-0004), read from the release records Helm keeps in the cluster:
//! the list, one release's details, history, values and manifest. No `helm` program is needed.
//!
//! Every read goes through the cluster's own read client, on the connection Flint admitted, so it
//! takes no credential of its own and runs no program: a cluster that signs in with an exec
//! plugin reads Helm releases as it reads anything else. The core checks the view's pin before,
//! during and after each read ([`crate::handle::CoreHandle::helm_read`]).
//!
//! Records are read and decoded in-process with bounded memory (`storage`). List requests ask
//! for metadata only, so they never carry a Secret's data. The list of releases is made from
//! that metadata alone; a record is fetched by name once its labels say it is one, and only when
//! its release is opened, a few at a time for a history. A list that runs out of time shows the
//! releases found by then and says it is incomplete. What is shown is masked as
//! before: values and the manifest's secrets (`mask`), and a failure reason held to the rules
//! for a server's error text. Errors are Flint's own words and never quote the server.
//!
//! Releases are read from Secrets, Helm's default, and from ConfigMaps where that driver is
//! used; a release found in both is read from its Secrets, in the list and in its panes alike.
//! Where credentials may not list one of them across the cluster, that one is read namespace by
//! namespace, and the list says what it could not read ([`LimitedView`]), never that there are no
//! releases. A list cut short says so, and a release's newest revision is never told from one.

use std::sync::Arc;
use std::time::Duration;

use futures::StreamExt as _;
use tokio::sync::OnceCell;
use tokio::time::Instant;

use crate::read::{is_dns1123_label, is_dns1123_subdomain};
use crate::recheck::ContextPin;
use crate::redact;

mod mask;
mod storage;

use mask::HiddenValues;
pub use mask::{MASK, mask_manifest, mask_values};
pub use storage::Driver;
use storage::{Full, Stored, Summary, chart_label};
pub(crate) use storage::{OWNER_SELECTOR, release_labels};

/// How long one query may take, all of its requests together.
pub(crate) const READ_TIMEOUT: Duration = Duration::from_secs(60);
/// How often a running query checks that its connection still holds.
pub(crate) const RECHECK_EVERY: Duration = Duration::from_millis(250);
/// The most releases listed, and revisions of one release.
pub const MAX_ROWS: usize = 1000;
/// Helm's longest release name.
const MAX_RELEASE_NAME: usize = 53;
/// Records fetched at once for a history. Each may hold up to [`storage::RESPONSE_CAP`] while
/// it is read, so this bounds the memory a history takes.
const CONCURRENT_RECORDS: usize = 4;
/// Namespaces listed at once when a list is read namespace by namespace. Their answers are
/// metadata pages, far smaller than records.
const CONCURRENT_LISTS: usize = 8;

/// Why Helm data could not be shown. The text is safe to show: none of it comes from the cluster.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum HelmError {
    #[error("This cluster is not connected.")]
    NotConnected,
    #[error("This cluster's kubeconfig changed. Reopen Helm releases.")]
    Changed,
    /// The view's pin was ended by a disconnect, and nothing else about it changed: a person may
    /// ask for another one ([`crate::handle::CoreHandle::helm_pin_again`]).
    #[error("This cluster was disconnected.")]
    Ended,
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
    #[error(
        "This cluster's credentials may not read ConfigMaps, where Helm may keep this release, \
         so it can't be shown."
    )]
    ConfigMapsForbidden,
    #[error(
        "This release has more stored revisions than Flint reads, so its newest can't be told."
    )]
    TooManyRevisions,
    #[error(
        "The cluster sent whole objects where Flint asked for their metadata only, so Helm \
         releases were not read."
    )]
    NotMetadata,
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

impl HelmPin {
    /// The API server the view reads, as suppressions are matched against it.
    pub fn server(&self) -> Option<&str> {
        self.pin.server()
    }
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

/// A release in the list: its newest revision, as its record's labels say it. Its chart and
/// times are in the record, which only the release's own panes read.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HelmRelease {
    pub name: String,
    pub namespace: String,
    pub revision: u64,
    pub status: String,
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
    /// Helm stored more of a failure reason than [`Self::description`] shows.
    pub more_stored: bool,
    /// Helm keeps this release in a ConfigMap, not in a Secret, its default.
    pub in_config_map: bool,
}

/// One storage driver's objects, read namespace by namespace because they can't be listed
/// across the cluster.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LimitedView {
    /// Where Helm keeps the releases this is about.
    pub driver: Driver,
    /// The namespaces whose objects were read, sorted.
    pub read: Vec<String>,
    /// Failed or untried reads, counting unknown namespaces as one when discovery fails.
    pub unread: usize,
    /// Namespaces whose reads timed out without returning any objects, excluded from `unread`.
    pub unanswered: usize,
}

impl LimitedView {
    /// One line saying what the list leaves out.
    pub fn note(&self) -> String {
        const SHOWN: usize = 3;
        let (objects, elsewhere) = match self.driver {
            Driver::Secrets => ("Secrets", "releases elsewhere are not shown"),
            Driver::ConfigMaps => (
                "ConfigMaps",
                "releases Helm keeps in ConfigMaps elsewhere are not shown",
            ),
        };
        if self.unanswered > 0 {
            let mut note = format!(
                "Limited view: some namespaces did not answer in time when listing {objects}."
            );
            if self.unread > 0 || self.read.is_empty() {
                note.push_str(&format!(
                    " {objects} may be unreadable in other namespaces."
                ));
            }
            return note;
        }
        if self.read.is_empty() {
            return match self.driver {
                Driver::Secrets => "Limited view: this cluster's credentials may not read \
                                    Secrets, where Helm keeps releases by default, so only \
                                    releases kept in ConfigMaps are shown."
                    .to_owned(),
                Driver::ConfigMaps => "Limited view: this cluster's credentials may not read \
                                       ConfigMaps, so releases Helm keeps in ConfigMaps are not \
                                       shown."
                    .to_owned(),
            };
        }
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
            "Limited view: this cluster's credentials may read {objects} only in the {only} \
             {names}, so {elsewhere}."
        )
    }
}

/// What a query returned, with secrets already masked.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HelmOutput {
    Releases {
        releases: Arc<[HelmRelease]>,
        /// The list is incomplete: there may be more than [`MAX_ROWS`] releases, more
        /// storage objects than Flint reads, or the read ran out of time, so a row may not be
        /// its release's newest.
        truncated: bool,
        /// The list is incomplete because the cluster did not answer all of it in time.
        timed_out: bool,
        /// Not every stored object was read: Flint stops at a bound on those it reads.
        stopped: bool,
        /// What could be read only in some namespaces, or in none, one entry per driver.
        limited: Vec<LimitedView>,
    },
    Details(Arc<HelmDetails>),
    History {
        revisions: Arc<[HelmRevision]>,
        /// The history is incomplete: more revisions were stored than [`MAX_ROWS`], or than
        /// Flint reads.
        truncated: bool,
    },
    /// Values or a manifest, as YAML, and the revision they were read from.
    Text {
        revision: u64,
        text: Arc<str>,
    },
}

/// Runs `query` with `client`, the cluster's read client, within `limit`. A list that runs out
/// of time gives the releases it found by then; any other query fails.
pub(crate) async fn run(
    client: &kube::Client,
    query: &HelmQuery,
    limit: Duration,
) -> Result<HelmOutput, HelmError> {
    if matches!(query, HelmQuery::List) {
        return list(client, Instant::now() + limit).await;
    }
    tokio::time::timeout(limit, read(client, query))
        .await
        .map_err(|_| HelmError::TimedOut)?
}

async fn read(client: &kube::Client, query: &HelmQuery) -> Result<HelmOutput, HelmError> {
    match query {
        // [`run`] lists, with a deadline.
        HelmQuery::List => Err(HelmError::BadOutput),
        HelmQuery::History(release) => history(client, release).await,
        HelmQuery::Details(release) | HelmQuery::Values(release) | HelmQuery::Manifest(release) => {
            let latest = storage::latest(client, release).await?;
            let mut full: Full = storage::record(client, &latest).await?;
            if full.version == 0 {
                full.version = latest.version;
            }
            let query = query.clone();
            let in_config_map = latest.driver == Driver::ConfigMaps;
            let mut output = tokio::task::spawn_blocking(move || shown(&query, full))
                .await
                .map_err(|_| HelmError::BadOutput)??;
            if let HelmOutput::Details(details) = &mut output {
                Arc::make_mut(details).in_config_map = in_config_map;
            }
            Ok(output)
        }
    }
}

/// What details, values or a manifest show of one record, masked against its own values.
fn shown(query: &HelmQuery, mut full: Full) -> Result<HelmOutput, HelmError> {
    let config = storage::config_values(full.config.take())?;
    let revision = full.version;
    match query {
        HelmQuery::Values(_) => Ok(HelmOutput::Text {
            revision,
            text: mask_values(config)?.into(),
        }),
        HelmQuery::Manifest(_) => {
            let hidden = HiddenValues::from_values(config);
            Ok(HelmOutput::Text {
                revision,
                text: hidden.mask_manifest(&full.manifest).into(),
            })
        }
        HelmQuery::Details(release) => {
            let hidden = HiddenValues::from_values(config);
            Ok(HelmOutput::Details(Arc::new(details(
                release, full, &hidden,
            ))))
        }
        HelmQuery::List | HelmQuery::History(_) => Err(HelmError::BadOutput),
    }
}

/// A record's details, scrubbed against its revision's values (`hidden`).
fn details(release: &ReleaseRef, full: Full, hidden: &HiddenValues) -> HelmDetails {
    let more_stored = full.info.status == "failed" && holds_more(&full.info.description, hidden);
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
        more_stored,
        in_config_map: false,
        status: full.info.status,
        first_deployed: full.info.first_deployed,
        last_deployed: full.info.last_deployed,
        chart: hidden.scrub_text(&chart.name),
        chart_version: hidden.scrub_text(&chart.version),
        app_version: hidden.scrub_text(&chart.app_version),
    }
}

/// Each of `stored`, in order, with its summary when its record can be read. A record that
/// can't be read still shows what its labels say.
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
    let (mut stored, more) = storage::revisions(client, release).await?;
    if stored.is_empty() {
        return Err(HelmError::NotFound);
    }
    stored.sort_by_key(|s| std::cmp::Reverse(s.version));
    let truncated = more || stored.len() > MAX_ROWS;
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
                // A row has no values to scrub a failure reason against, so it never shows one.
                description: status_text(&status, "", None),
                status,
            }
        })
        .collect::<Vec<_>>();
    Ok(HelmOutput::History {
        revisions: revisions.into(),
        truncated,
    })
}

/// The storage objects of every release `client` may list, and whether the list is cut short or
/// limited to some namespaces.
#[derive(Default)]
struct Listing {
    stored: Vec<Stored>,
    truncated: bool,
    timed_out: bool,
    limited: Vec<LimitedView>,
}

/// Every release's storage objects, Secrets and ConfigMaps alike. Each driver is listed across
/// the cluster, or namespace by namespace where that is refused, apart from the other and at the
/// same time, so one that does not answer takes none of the other's time. What is
/// not answered by `deadline` is left out and said ([`Listing::timed_out`]). Fails only when no
/// Secrets can be read anywhere and no release was found in ConfigMaps, or on a failure other
/// than a refusal or the deadline.
async fn listing(client: &kube::Client, deadline: Instant) -> Result<Listing, HelmError> {
    let namespaces = OnceCell::new();
    let (secrets, config_maps) = futures::future::try_join(
        scan(client, Driver::Secrets, &namespaces, deadline),
        scan(client, Driver::ConfigMaps, &namespaces, deadline),
    )
    .await?;
    // A ConfigMap list that did not answer may hold releases: that is a timeout, not a refusal.
    if let Err(error) = secrets.readable
        && config_maps.listing.stored.is_empty()
        && !config_maps.listing.timed_out
    {
        return Err(error);
    }
    let mut listing = secrets.listing;
    listing.stored.extend(config_maps.listing.stored);
    listing.truncated |= config_maps.listing.truncated;
    listing.timed_out |= config_maps.listing.timed_out;
    listing.limited.extend(config_maps.listing.limited);
    Ok(listing)
}

/// One driver's part of a [`Listing`], and whether its objects could be read anywhere: the
/// error that kept them from every namespace when not.
struct Scan {
    listing: Listing,
    readable: Result<(), HelmError>,
}

/// `driver`'s objects across the cluster, or namespace by namespace when that is refused.
/// `namespaces` keeps the namespaces to try once listed, for both drivers.
async fn scan(
    client: &kube::Client,
    driver: Driver,
    namespaces: &OnceCell<(Vec<String>, usize)>,
    deadline: Instant,
) -> Result<Scan, HelmError> {
    match storage::list_stored(client, driver, None, None, Some(deadline)).await {
        Ok(listed) => Ok(Scan {
            listing: Listing {
                stored: listed.items,
                truncated: listed.more,
                timed_out: listed.timed_out,
                limited: Vec::new(),
            },
            readable: Ok(()),
        }),
        Err(error) if error == driver.forbidden() => {
            let (names, untried) = namespaces
                .get_or_init(|| namespaces_to_try(client, deadline))
                .await;
            Ok(namespace_by_namespace(client, driver, names, *untried, deadline).await)
        }
        Err(error) => Err(error),
    }
}

/// Up to [`storage::MAX_NAMESPACES`] namespaces and the number left untried. If the list
/// fails or is empty, try the context's namespace and count the unknown remainder as one.
async fn namespaces_to_try(client: &kube::Client, deadline: Instant) -> (Vec<String>, usize) {
    let mut namespaces = match storage::list_metadata(
        client,
        "/api/v1/namespaces",
        None,
        storage::MAX_NAMESPACES + 1,
        Some(deadline),
    )
    .await
    {
        Ok(listed) if !listed.items.is_empty() => listed
            .items
            .into_iter()
            .map(|meta| meta.name)
            .filter(|name| is_dns1123_label(name))
            .collect::<Vec<_>>(),
        _ => return (vec![client.default_namespace().to_owned()], 1),
    };
    namespaces.sort();
    let untried = namespaces.len().saturating_sub(storage::MAX_NAMESPACES);
    namespaces.truncate(storage::MAX_NAMESPACES);
    (namespaces, untried)
}

/// `driver`'s objects in each of `namespaces`, with a [`LimitedView`] saying which could be
/// read. Unanswered requests set [`Listing::timed_out`] and are counted apart from `unread`;
/// a scan whose only gaps ran out of time gives no [`LimitedView`].
async fn namespace_by_namespace(
    client: &kube::Client,
    driver: Driver,
    namespaces: &[String],
    untried: usize,
    deadline: Instant,
) -> Scan {
    // Unordered, so one that does not answer holds back no other; sorted again below.
    let mut results = futures::stream::iter(namespaces.to_vec())
        .map(|namespace| async move {
            let read =
                storage::list_stored(client, driver, Some(&namespace), None, Some(deadline)).await;
            (namespace, read)
        })
        .buffer_unordered(CONCURRENT_LISTS)
        .collect::<Vec<_>>()
        .await;
    results.sort_by(|a, b| a.0.cmp(&b.0));
    let mut listing = Listing::default();
    let mut read = Vec::new();
    let mut unread = untried;
    let mut unanswered = 0;
    let mut failure = None;
    for (namespace, result) in results {
        match result {
            Ok(listed) => {
                listing.timed_out |= listed.timed_out;
                if listed.timed_out && listed.items.is_empty() {
                    unanswered += 1;
                    failure.get_or_insert(HelmError::TimedOut);
                    continue;
                }
                listing.stored.extend(listed.items);
                listing.truncated |= listed.more;
                read.push(namespace);
            }
            Err(error) => {
                unread += 1;
                if error != driver.forbidden() {
                    failure.get_or_insert(error);
                }
            }
        }
    }
    let readable = if read.is_empty() {
        Err(failure.unwrap_or(driver.forbidden()))
    } else {
        Ok(())
    };
    // Reading namespace by namespace already means the cluster-wide list was refused, so a
    // full read still says so. A scan whose only gaps are namespaces that ran out of time says
    // nothing of what the credentials may read, so it gives none.
    if unread > 0 || !listing.timed_out {
        listing.limited.push(LimitedView {
            driver,
            read,
            unread,
            unanswered,
        });
    }
    Scan { listing, readable }
}

/// The newest revision of each release, as `helm list` shows them: one that is uninstalled (its
/// history kept) or replaced is left out. A release found in both drivers is taken from its
/// Secrets, as its panes read it ([`storage::revisions`]). Sorted by name, then namespace.
fn newest(stored: Vec<Stored>) -> Vec<Stored> {
    let mut by_release: std::collections::HashMap<(String, String), Stored> =
        std::collections::HashMap::new();
    for stored in stored {
        let key = (stored.namespace.clone(), stored.release.clone());
        match by_release.get(&key) {
            Some(kept) if storage::prefer(kept, &stored) => {}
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

/// `items` cut to `max`, keeping their order. Failed releases are kept before pending ones, and
/// pending ones before the rest, so the cut does not lose a problem to its name.
fn keeping_problems<T>(items: Vec<T>, max: usize, status: impl Fn(&T) -> &str) -> Vec<T> {
    if items.len() <= max {
        return items;
    }
    let mut ranked: Vec<(usize, T)> = items.into_iter().enumerate().collect();
    // Stable, so releases of one rank are cut from the end of the list's order.
    ranked.sort_by_key(|(_, item)| match status(item) {
        "failed" => 0,
        "pending-install" | "pending-upgrade" | "pending-rollback" => 1,
        _ => 2,
    });
    ranked.truncate(max);
    ranked.sort_by_key(|(at, _)| *at);
    ranked.into_iter().map(|(_, item)| item).collect()
}

/// The releases, from their records' metadata alone: no record is fetched, so the list's work
/// does not grow with their size. Cut short by `deadline`, it gives what it found and says so,
/// and fails rather than show none.
async fn list(client: &kube::Client, deadline: Instant) -> Result<HelmOutput, HelmError> {
    let listing = listing(client, deadline).await?;
    let newest = newest(listing.stored);
    if listing.timed_out && newest.is_empty() {
        return Err(HelmError::TimedOut);
    }
    let truncated = listing.truncated || listing.timed_out || newest.len() > MAX_ROWS;
    let newest = keeping_problems(newest, MAX_ROWS, |s| &s.status);
    let releases = newest
        .into_iter()
        .map(|stored| HelmRelease {
            status: stored.status,
            revision: stored.version,
            name: stored.release,
            namespace: stored.namespace,
        })
        .collect::<Vec<_>>();
    Ok(HelmOutput::Releases {
        releases: releases.into(),
        truncated,
        timed_out: listing.timed_out,
        stopped: listing.truncated,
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

/// Whether a failed release's stored reason holds more than [`failure_reason`] shows: another
/// line with something on it, or a first line cut short. None of its text is given.
fn holds_more(description: &str, hidden: &HiddenValues) -> bool {
    let shown = hidden.scrub_text(&redact::hide_server_values(description));
    let cut = shown
        .lines()
        .map(str::trim)
        .find(|l| !l.is_empty())
        .is_some_and(|l| l.chars().count() > REASON_CHARS);
    cut || description.lines().filter(|l| !l.trim().is_empty()).count() > 1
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
