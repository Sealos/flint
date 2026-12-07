//! Helm's release storage, read straight from the cluster: the `sh.helm.release.v1.*` Secrets
//! Helm keeps by default, and the ConfigMaps of its ConfigMap driver.
//!
//! Every read goes through the cluster's read client. List requests ask for metadata only, and
//! an answer that is not a metadata list is refused, so a list request never brings a Secret's
//! data. A record is fetched by name only once its labels say it is a release, and only for
//! that release's own panes, never for the list of releases. Sizes are bounded
//! at each step: an error answer's body is never read, a response is read to [`RESPONSE_CAP`] at
//! most, a record's decompressed JSON to [`DECODED_CAP`], and that JSON is parsed as it streams,
//! keeping only the fields asked for, so a chart's templates and files never sit in memory. A
//! release's user-supplied values stay text until shown, and are parsed only within
//! [`CONFIG_CAP`] and [`CONFIG_VALUES`]. No text the server sends ends up in an error.

// module-tests: ../helm_tests.rs

use std::collections::BTreeMap;
use std::io::{BufReader, Read};

use base64::Engine as _;
use flate2::read::GzDecoder;
use http_body_util::BodyExt as _;
use kube::api::{GetParams, ListParams};
use serde::Deserialize;
use serde::de::DeserializeOwned;
use serde_json::value::RawValue;
use tokio::time::Instant;

use super::{HelmError, MAX_RELEASE_NAME, ReleaseRef};
use crate::api_error::{ApiError, ApiErrorKind, classify_transport};
use crate::paging::null_as_default;
use crate::read::{is_dns1123_label, is_dns1123_subdomain};

/// The label every Helm storage object carries.
const OWNER: (&str, &str) = ("owner", "helm");
/// The type of Helm's release Secrets.
const SECRET_TYPE: &str = "helm.sh/release.v1";
/// The start of a storage object's name, before `<release>.v<version>`.
const OBJECT_PREFIX: &str = "sh.helm.release.v1.";
/// The most one response is read to. A record is held to etcd's object limit, about 1.5 MiB,
/// which base64 in JSON makes about 2 MiB; a list page of metadata is far smaller.
pub(super) const RESPONSE_CAP: usize = 8 * 1024 * 1024;
/// The most a record's JSON is read to once decompressed. Helm compresses it to fit one object,
/// so this leaves room for the largest real charts and stops a compression bomb.
pub(super) const DECODED_CAP: u64 = 32 * 1024 * 1024;
/// Items per page of a metadata list.
const PAGE: u32 = 250;
/// The most storage objects a list reads before it stops and says it is cut short.
pub(super) const MAX_RECORDS: usize = 20_000;
/// The most namespaces tried one by one when Secrets can't be listed across the cluster.
pub(super) const MAX_NAMESPACES: usize = 500;
/// The most text a release's user-supplied values (`config`) are parsed from.
pub(super) const CONFIG_CAP: usize = 4 * 1024 * 1024;
/// The most values (scalars, objects and lists) a release's user-supplied values are parsed
/// into. A parsed value takes many times the memory of its text, so text within [`CONFIG_CAP`]
/// could otherwise expand to hundreds of MiB.
pub(super) const CONFIG_VALUES: usize = 100_000;
/// The `kind` of a metadata-only list's answer.
const METADATA_LIST: &str = "PartialObjectMetadataList";
/// Gzip's magic number with its deflate method, which Helm's records start with.
const GZIP_MAGIC: [u8; 3] = [0x1f, 0x8b, 0x08];

/// Where Helm keeps a release.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Driver {
    Secrets,
    ConfigMaps,
}

impl Driver {
    fn resource(self) -> &'static str {
        match self {
            Self::Secrets => "secrets",
            Self::ConfigMaps => "configmaps",
        }
    }

    /// What a refusal to read this driver's objects is said as.
    pub(super) fn forbidden(self) -> HelmError {
        match self {
            Self::Secrets => HelmError::Forbidden,
            Self::ConfigMaps => HelmError::ConfigMapsForbidden,
        }
    }

    /// `error`, from a request for this driver's objects.
    fn error(self, error: HelmError) -> HelmError {
        match error {
            HelmError::Forbidden => self.forbidden(),
            other => other,
        }
    }
}

/// One stored revision, known from its object's metadata alone.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Stored {
    pub(super) driver: Driver,
    pub(super) namespace: String,
    /// The storage object's name.
    pub(super) object: String,
    pub(super) release: String,
    pub(super) version: u64,
    /// The `status` label, which Helm keeps equal to the record's.
    pub(super) status: String,
}

#[derive(Deserialize, Default)]
#[serde(default)]
pub(super) struct ListMeta {
    #[serde(rename = "continue")]
    pub(super) next: Option<String>,
}

#[derive(Deserialize, Default)]
#[serde(default)]
pub(super) struct ItemMeta {
    #[serde(deserialize_with = "null_as_default")]
    pub(super) name: String,
    #[serde(deserialize_with = "null_as_default")]
    namespace: String,
    #[serde(deserialize_with = "null_as_default")]
    labels: BTreeMap<String, String>,
}

#[derive(Deserialize)]
pub(super) struct Item {
    #[serde(default, deserialize_with = "null_as_default")]
    pub(super) metadata: ItemMeta,
}

/// A metadata-only list. The API server sends an empty one's `items` as `null`.
#[derive(Deserialize, Default)]
#[serde(default)]
pub(super) struct MetaList {
    #[serde(deserialize_with = "null_as_default")]
    pub(super) kind: String,
    #[serde(deserialize_with = "null_as_default")]
    pub(super) metadata: ListMeta,
    #[serde(deserialize_with = "null_as_default")]
    pub(super) items: Vec<Item>,
}

impl Stored {
    /// The revision `meta` holds, if its labels and name are those of a Helm record that can be
    /// named safely.
    pub(super) fn of(driver: Driver, meta: ItemMeta) -> Option<Self> {
        let labels = release_labels(&meta.labels, &meta.name, &meta.namespace)?;
        Some(Self {
            driver,
            release: labels.release.to_owned(),
            version: labels.version,
            status: labels.status.to_owned(),
            namespace: meta.namespace,
            object: meta.name,
        })
    }
}

/// What the labels of one storage object say of the revision it holds.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct ReleaseLabels<'a> {
    pub(crate) release: &'a str,
    pub(crate) version: u64,
    /// The `status` label, which Helm keeps equal to the record's. Empty if it is missing.
    pub(crate) status: &'a str,
}

/// The revision an object named `name` in `namespace` holds, read from its `labels` alone, if
/// they are those of a Helm record that can be named safely.
pub(crate) fn release_labels<'a>(
    labels: &'a BTreeMap<String, String>,
    name: &str,
    namespace: &str,
) -> Option<ReleaseLabels<'a>> {
    let label = |key: &str| labels.get(key).map(String::as_str);
    if label(OWNER.0) != Some(OWNER.1) {
        return None;
    }
    let release = label("name")?;
    let version: u64 = label("version")?.parse().ok().filter(|v| *v > 0)?;
    let valid = release.len() <= MAX_RELEASE_NAME
        && is_dns1123_subdomain(release)
        && is_dns1123_label(namespace)
        && name == format!("{OBJECT_PREFIX}{release}.v{version}");
    valid.then(|| ReleaseLabels {
        release,
        version,
        status: label("status").unwrap_or_default(),
    })
}

/// The label selector of Helm's storage objects, which a metadata watch asks for.
pub(crate) const OWNER_SELECTOR: &str = "owner=helm";

/// What a request ran into, without the server's words.
pub(super) fn read_error(err: &kube::Error) -> HelmError {
    match ApiError::from_kube(err) {
        Some(api) => status_error(api.code),
        None if classify_transport(err).is_some() => HelmError::Unreachable,
        None => HelmError::NotRead,
    }
}

/// What an answer with the HTTP status `code` means.
pub(super) fn status_error(code: u16) -> HelmError {
    match ApiErrorKind::from_code(code) {
        ApiErrorKind::Forbidden => HelmError::Forbidden,
        ApiErrorKind::Unauthorized => HelmError::Unauthorized,
        ApiErrorKind::NotFound => HelmError::NotFound,
        _ => HelmError::Failed(code),
    }
}

/// The body `request` answers with, to [`RESPONSE_CAP`]. An answer that is not a success is
/// said by its status alone: its body, the server's words, is dropped unread, however long.
async fn fetch(
    client: &kube::Client,
    request: http::Request<Vec<u8>>,
) -> Result<Vec<u8>, HelmError> {
    let response = client
        .send(request.map(kube::client::Body::from))
        .await
        .map_err(|e| read_error(&e))?;
    let status = response.status();
    if !status.is_success() {
        return Err(status_error(status.as_u16()));
    }
    let mut body = response.into_body();
    let mut bytes = Vec::new();
    while let Some(frame) = body.frame().await {
        let frame = frame.map_err(|_| HelmError::Unreachable)?;
        if let Some(data) = frame.data_ref() {
            if bytes.len() + data.len() > RESPONSE_CAP {
                return Err(HelmError::OutputTooLarge);
            }
            bytes.extend_from_slice(data);
        }
    }
    Ok(bytes)
}

/// What a paged list brought.
pub(super) struct Listed<T> {
    pub(super) items: Vec<T>,
    /// There were more than were asked for.
    pub(super) more: bool,
    /// The deadline passed before the last page: `items` holds the pages answered by then.
    pub(super) timed_out: bool,
}

/// The metadata of every object a list at `path` names, page by page, to `max` objects, until
/// `deadline` if there is one. An answer that is not a metadata list, as from a server that
/// ignores the ask and sends whole objects, is refused ([`HelmError::NotMetadata`]).
pub(super) async fn list_metadata(
    client: &kube::Client,
    path: &str,
    selector: Option<&str>,
    max: usize,
    deadline: Option<Instant>,
) -> Result<Listed<ItemMeta>, HelmError> {
    let mut items = Vec::new();
    let listed = |items, more, timed_out| {
        Ok(Listed {
            items,
            more,
            timed_out,
        })
    };
    let mut next: Option<String> = None;
    loop {
        let mut params = ListParams::default().limit(PAGE);
        if let Some(selector) = selector {
            params = params.labels(selector);
        }
        if let Some(token) = next.take() {
            params = params.continue_token(&token);
        }
        let request = kube::core::Request::new(path)
            .list_metadata(&params)
            .map_err(|_| HelmError::NotRead)?;
        let body = match deadline {
            // Past it, nothing more is asked.
            Some(deadline) if Instant::now() >= deadline => return listed(items, false, true),
            Some(deadline) => {
                match tokio::time::timeout_at(deadline, fetch(client, request)).await {
                    Ok(body) => body?,
                    Err(_) => return listed(items, false, true),
                }
            }
            None => fetch(client, request).await?,
        };
        let page: MetaList = serde_json::from_slice(&body).map_err(|_| HelmError::BadOutput)?;
        drop(body);
        if page.kind != METADATA_LIST {
            return Err(HelmError::NotMetadata);
        }
        items.extend(page.items.into_iter().map(|item| item.metadata));
        if items.len() >= max {
            let more = items.len() > max || page.metadata.next.is_some();
            items.truncate(max);
            return listed(items, more, false);
        }
        match page.metadata.next.filter(|token| !token.is_empty()) {
            Some(token) => next = Some(token),
            None => return listed(items, false, false),
        }
    }
}

/// The revisions `driver` stores in `namespace`, or the whole cluster, of `release` or of all,
/// to [`MAX_RECORDS`] objects and until `deadline` if there is one.
pub(super) async fn list_stored(
    client: &kube::Client,
    driver: Driver,
    namespace: Option<&str>,
    release: Option<&str>,
    deadline: Option<Instant>,
) -> Result<Listed<Stored>, HelmError> {
    let path = match namespace {
        Some(namespace) => format!("/api/v1/namespaces/{namespace}/{}", driver.resource()),
        None => format!("/api/v1/{}", driver.resource()),
    };
    let selector = match release {
        Some(release) => format!("{}={},name={release}", OWNER.0, OWNER.1),
        None => format!("{}={}", OWNER.0, OWNER.1),
    };
    let listed = list_metadata(client, &path, Some(&selector), MAX_RECORDS, deadline)
        .await
        .map_err(|e| driver.error(e))?;
    let stored = listed
        .items
        .into_iter()
        .filter_map(|meta| Stored::of(driver, meta))
        .filter(|s| release.is_none_or(|r| s.release == r))
        .filter(|s| namespace.is_none_or(|n| s.namespace == n))
        .collect();
    Ok(Listed {
        items: stored,
        more: listed.more,
        timed_out: listed.timed_out,
    })
}

/// The newest revision of `release`, from Secrets, or from ConfigMaps when no Secret holds it.
/// Never from a list cut short, which may have left the newest out.
pub(super) async fn latest(
    client: &kube::Client,
    release: &ReleaseRef,
) -> Result<Stored, HelmError> {
    let (stored, more) = revisions(client, release).await?;
    if more {
        return Err(HelmError::TooManyRevisions);
    }
    stored
        .into_iter()
        .max_by_key(|s| s.version)
        .ok_or(HelmError::NotFound)
}

/// Every stored revision of `release`, from Secrets, or from ConfigMaps when no Secret holds
/// one: the rule the list picks a release's row by ([`prefer`]). Also whether the list was cut
/// short at [`MAX_RECORDS`]. A list that fails is an error, never none.
pub(super) async fn revisions(
    client: &kube::Client,
    release: &ReleaseRef,
) -> Result<(Vec<Stored>, bool), HelmError> {
    let (namespace, name) = (Some(release.namespace()), Some(release.name()));
    // No deadline of its own: part of a release's revisions can't tell which is newest.
    let secrets = list_stored(client, Driver::Secrets, namespace, name, None).await?;
    if !secrets.items.is_empty() || secrets.more {
        return Ok((secrets.items, secrets.more));
    }
    let config_maps = list_stored(client, Driver::ConfigMaps, namespace, name, None).await?;
    Ok((config_maps.items, config_maps.more))
}

/// Whether `a` is kept over `b` as the record a release is shown from: a Secret over a
/// ConfigMap, as Helm's default driver, then the higher version.
pub(super) fn prefer(a: &Stored, b: &Stored) -> bool {
    let rank = |s: &Stored| (s.driver == Driver::Secrets, s.version);
    rank(a) >= rank(b)
}

/// A storage object as far as its record goes.
#[derive(Deserialize, Default)]
#[serde(default)]
struct StorageObject {
    #[serde(rename = "type")]
    kind: String,
    data: BTreeMap<String, String>,
}

/// The record `stored` names, as Helm wrote it: base64 text of gzipped JSON.
async fn record_text(client: &kube::Client, stored: &Stored) -> Result<Vec<u8>, HelmError> {
    let path = format!(
        "/api/v1/namespaces/{}/{}",
        stored.namespace,
        stored.driver.resource()
    );
    let request = kube::core::Request::new(path)
        .get(&stored.object, &GetParams::default())
        .map_err(|_| HelmError::NotRead)?;
    let mut object: StorageObject = {
        // The answer goes as soon as it is parsed: records are read several at a time.
        let body = fetch(client, request)
            .await
            .map_err(|e| stored.driver.error(e))?;
        serde_json::from_slice(&body).map_err(|_| HelmError::BadOutput)?
    };
    let release = object.data.remove("release").ok_or(HelmError::BadOutput)?;
    match stored.driver {
        Driver::Secrets if object.kind != SECRET_TYPE => Err(HelmError::BadOutput),
        // A Secret's data is base64 once more on the wire.
        Driver::Secrets => base64::engine::general_purpose::STANDARD
            .decode(release.trim())
            .map_err(|_| HelmError::BadOutput),
        Driver::ConfigMaps => Ok(release.into_bytes()),
    }
}

/// The record `stored` names, read as `T`, which takes only the fields it names.
pub(super) async fn record<T: DeserializeOwned + Send + 'static>(
    client: &kube::Client,
    stored: &Stored,
) -> Result<T, HelmError> {
    let text = record_text(client, stored).await?;
    tokio::task::spawn_blocking(move || decode(&text))
        .await
        .map_err(|_| HelmError::BadOutput)?
}

/// Reads to `left` bytes and then refuses, noting that it did.
struct Capped<R> {
    inner: R,
    left: u64,
    over: bool,
}

impl<R: Read> Read for Capped<R> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        if self.left == 0 {
            // Only past the cap if there is more.
            if self.inner.read(&mut [0u8; 1])? == 0 {
                return Ok(0);
            }
            self.over = true;
            return Err(std::io::Error::other("record too large"));
        }
        let most = buf
            .len()
            .min(usize::try_from(self.left).unwrap_or(usize::MAX));
        let read = self.inner.read(&mut buf[..most])?;
        self.left -= read as u64;
        Ok(read)
    }
}

/// A record as Helm stores it (base64 of gzipped JSON, or of plain JSON as older Helm wrote it),
/// read as `T` while it decompresses, to [`DECODED_CAP`].
pub(super) fn decode<T: DeserializeOwned>(text: &[u8]) -> Result<T, HelmError> {
    decode_within(text, DECODED_CAP)
}

pub(super) fn decode_within<T: DeserializeOwned>(text: &[u8], cap: u64) -> Result<T, HelmError> {
    let raw = base64::engine::general_purpose::STANDARD
        .decode(text.trim_ascii())
        .map_err(|_| HelmError::BadOutput)?;
    let inner: Box<dyn Read + '_> = if raw.starts_with(&GZIP_MAGIC) {
        Box::new(GzDecoder::new(raw.as_slice()))
    } else {
        Box::new(raw.as_slice())
    };
    let mut capped = Capped {
        inner,
        left: cap,
        over: false,
    };
    let parsed = serde_json::from_reader(BufReader::new(&mut capped));
    match parsed {
        Ok(value) => Ok(value),
        Err(_) if capped.over => Err(HelmError::OutputTooLarge),
        Err(_) => Err(HelmError::BadOutput),
    }
}

/// A release's state in its record.
#[derive(Debug, Deserialize, Default)]
#[serde(default)]
pub(super) struct Info {
    pub(super) status: String,
    pub(super) description: String,
    pub(super) first_deployed: String,
    pub(super) last_deployed: String,
}

/// A chart's metadata in a record.
#[derive(Debug, Deserialize, Default, Clone)]
#[serde(default)]
pub(super) struct ChartMetadata {
    pub(super) name: String,
    pub(super) version: String,
    #[serde(rename = "appVersion")]
    pub(super) app_version: String,
}

#[derive(Debug, Deserialize, Default)]
#[serde(default)]
pub(super) struct Chart {
    pub(super) metadata: ChartMetadata,
}

/// A release's state as a list or history row shows it. No description: a row shows fixed
/// words for a status, never Helm's reason.
#[derive(Debug, Deserialize, Default)]
#[serde(default)]
pub(super) struct RowInfo {
    pub(super) status: String,
    pub(super) last_deployed: String,
}

/// A chart as a row names it, `name-version`.
#[derive(Debug, Deserialize, Default)]
#[serde(default)]
pub(super) struct RowChartMetadata {
    pub(super) name: String,
    pub(super) version: String,
}

#[derive(Debug, Deserialize, Default)]
#[serde(default)]
pub(super) struct RowChart {
    pub(super) metadata: RowChartMetadata,
}

/// What a list or history row shows of a record, and nothing more: notes, descriptions, the app
/// version, values, the manifest and the chart's files are skipped as they stream past.
#[derive(Debug, Deserialize, Default)]
#[serde(default)]
pub(super) struct Summary {
    pub(super) info: RowInfo,
    pub(super) chart: Option<RowChart>,
}

/// What details, values and a manifest show of a record: its user-supplied values (`config`)
/// come with it, so whatever Values hides is hidden in the others too, from the same revision.
/// The values stay text until [`config_values`] parses them.
#[derive(Debug, Deserialize, Default)]
#[serde(default)]
pub(super) struct Full {
    pub(super) name: String,
    pub(super) namespace: String,
    pub(super) version: u64,
    pub(super) info: Info,
    pub(super) chart: Option<Chart>,
    pub(super) config: Option<Box<RawValue>>,
    pub(super) manifest: String,
}

/// A release's user-supplied values, parsed from their text: `null` when there are none.
/// Refused before anything is parsed when the text is over [`CONFIG_CAP`] or holds over
/// [`CONFIG_VALUES`] values.
pub(super) fn config_values(config: Option<Box<RawValue>>) -> Result<serde_json::Value, HelmError> {
    let Some(config) = config else {
        return Ok(serde_json::Value::Null);
    };
    let text = config.get();
    if text.len() > CONFIG_CAP || value_count(text.as_bytes()) > CONFIG_VALUES {
        return Err(HelmError::OutputTooLarge);
    }
    serde_json::from_str(text).map_err(|_| HelmError::BadOutput)
}

/// How many values the JSON `text` holds, at most: one, and one more for each object or list
/// that opens and each comma between items, outside strings.
pub(super) fn value_count(text: &[u8]) -> usize {
    let (mut count, mut in_string, mut escaped) = (1usize, false, false);
    for &byte in text {
        if in_string {
            match byte {
                _ if escaped => escaped = false,
                b'\\' => escaped = true,
                b'"' => in_string = false,
                _ => {}
            }
        } else {
            match byte {
                b'"' => in_string = true,
                b'{' | b'[' | b',' => count += 1,
                _ => {}
            }
        }
    }
    count
}

/// `name-version`, as Helm names a chart in lists.
pub(super) fn chart_label(chart: Option<&RowChart>) -> String {
    match chart.map(|c| &c.metadata) {
        Some(meta) if !meta.name.is_empty() && !meta.version.is_empty() => {
            format!("{}-{}", meta.name, meta.version)
        }
        Some(meta) => meta.name.clone(),
        None => String::new(),
    }
}
