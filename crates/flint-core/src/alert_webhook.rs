//! Sends alerts to a webhook (#1303): a generic JSON endpoint, Slack or ntfy. Off by default.
//!
//! # Consent
//!
//! Nothing leaves the machine until a destination is added and consent is given for it. Consent
//! names the exact URL it was given for ([`Consent::url`]): a destination whose URL is not the
//! one consented to, as a hand-edited file can leave it, is never sent to
//! ([`Destination::may_send`]). Removing a destination withdraws its consent.
//!
//! # What is sent
//!
//! Only [`Payload`]: the cluster's name, the alert's level, Flint's own title for it, and the
//! time. The title is [`AlertEvent::text`], which holds no object names and no server-supplied
//! text. No object specs, logs, tokens or kubeconfig details are ever sent. [`WHAT_IS_SENT`]
//! says so in the words Settings shows.
//!
//! # Secrets
//!
//! A Slack webhook URL or an ntfy topic URL is a secret: whoever has it can post. Destinations are
//! saved in their own owner-only file ([`STORE_FILE`]), never in `settings.toml`. Logs, errors and
//! `Debug` show only [`shown_url`]: scheme and host, never the path or query.
//!
//! # Delivery
//!
//! [`WebhookSender::send`] only queues: it never blocks alerting. A thread of its own sends, each
//! attempt under a timeout, with at most one retry after a pause, and only for a timeout, a
//! connection failure, a 429 or a 5xx. A full queue drops the alert and says so. Redirects are not
//! followed. Only `https://` URLs are accepted, and `http://` only to this machine (a local ntfy).

// module-tests: alert_webhook_tests.rs

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use http_body_util::Full;
use hyper::body::Bytes;
use k8s_openapi::jiff::Timestamp;
use serde::{Deserialize, Serialize};

use crate::alerts::AlertEvent;
use crate::problems::ProblemSeverity;

/// The file in Flint's config directory that holds the destinations, owner-only.
pub const STORE_FILE: &str = "alert-webhooks.toml";

/// The most destinations kept.
pub const MAX_DESTINATIONS: usize = 4;

/// The longest URL accepted.
pub const MAX_URL_BYTES: usize = 2048;

/// How long one attempt may take, connecting included.
pub const ATTEMPT_TIMEOUT: Duration = Duration::from_secs(10);

/// The pause before the one retry.
pub const RETRY_AFTER: Duration = Duration::from_secs(2);

/// How many deliveries may wait. Beyond that an alert is dropped for that destination.
pub const QUEUE_LIMIT: usize = 64;

/// How many deliveries run at once.
const CONCURRENT: usize = 4;

/// The most characters of a cluster name sent.
const MAX_CLUSTER_CHARS: usize = 128;

/// The most characters of a title sent.
const MAX_TITLE_CHARS: usize = 256;

/// What Settings says is sent, exactly.
pub const WHAT_IS_SENT: &str = "Each alert sends only the cluster's name, the alert level \
     (critical, warning, resolved), Flint's title for it (such as \"Crash loop (3 affected)\") \
     and the time. No object names, specs, logs, tokens or kubeconfig details. Alerts are sent \
     only for clusters whose notifications are on.";

/// How the body is shaped for the destination.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Preset {
    /// A JSON object with the four fields of [`Payload`].
    #[default]
    Generic,
    /// A Slack incoming webhook: `{"text": …}`.
    Slack,
    /// An ntfy topic URL: the text as the body, with a fixed title and a priority.
    Ntfy,
}

impl Preset {
    pub const ALL: [Preset; 3] = [Preset::Generic, Preset::Slack, Preset::Ntfy];

    pub fn label(self) -> &'static str {
        match self {
            Preset::Generic => "Webhook (JSON)",
            Preset::Slack => "Slack",
            Preset::Ntfy => "ntfy",
        }
    }

    /// An example URL of the kind, for a placeholder.
    pub fn example(self) -> &'static str {
        match self {
            Preset::Generic => "https://alerts.example.com/flint",
            Preset::Slack => "https://hooks.slack.com/services/…",
            Preset::Ntfy => "https://ntfy.sh/your-topic",
        }
    }
}

/// Consent to send to one exact URL.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Consent {
    /// The URL consent was given for, exactly as it was then.
    pub url: String,
    /// When, as RFC 3339.
    pub at: String,
}

/// One place alerts go.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Destination {
    pub preset: Preset,
    /// A secret: never shown, logged or put in an error. See [`shown_url`].
    pub url: String,
    pub consent: Option<Consent>,
}

impl std::fmt::Debug for Destination {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Destination")
            .field("preset", &self.preset)
            .field("url", &shown_url(&self.url))
            .field("consented", &self.may_send())
            .finish()
    }
}

impl Destination {
    /// A destination for `url`, with consent given for it `at` that time. Refused, saying why,
    /// for a URL [`check_url`] refuses.
    pub fn consented(preset: Preset, url: &str, at: Timestamp) -> Result<Self, String> {
        let url = url.trim();
        check_url(url)?;
        Ok(Destination {
            preset,
            url: url.to_owned(),
            consent: Some(Consent {
                url: url.to_owned(),
                at: at.to_string(),
            }),
        })
    }

    /// Whether alerts may go here: consent names this exact URL, and the URL is still accepted.
    pub fn may_send(&self) -> bool {
        self.consent.as_ref().is_some_and(|c| c.url == self.url) && check_url(&self.url).is_ok()
    }

    /// What may be shown of it: see [`shown_url`].
    pub fn shown(&self) -> String {
        shown_url(&self.url)
    }
}

/// Why `url` cannot be a destination, if it cannot. Never quotes the URL.
pub fn check_url(url: &str) -> Result<http::Uri, String> {
    if url.is_empty() {
        return Err("Enter the webhook URL.".into());
    }
    if url.len() > MAX_URL_BYTES {
        return Err(format!("The URL is longer than {MAX_URL_BYTES} bytes."));
    }
    if url.chars().any(|c| c.is_whitespace() || c.is_control()) {
        return Err("The URL holds a space or a control character.".into());
    }
    let uri: http::Uri = url
        .parse()
        .map_err(|_| "Flint can't read this as a URL.".to_owned())?;
    let Some(authority) = uri.authority() else {
        return Err("The URL has no host.".into());
    };
    if authority.as_str().contains('@') {
        return Err("Put no user name or password in the URL.".into());
    }
    // A port that is not a number from 1 to 65535 reads as none, and the default port would be
    // used instead of the one named.
    let after_host = authority
        .as_str()
        .rsplit_once(']')
        .map_or(authority.as_str(), |(_, rest)| rest);
    if after_host.contains(':') && authority.port_u16().is_none_or(|port| port == 0) {
        return Err("The URL's port is not a number from 1 to 65535.".into());
    }
    let host = authority.host();
    match uri.scheme_str() {
        Some("https") => {}
        Some("http") if is_loopback(host) => {}
        Some("http") => {
            return Err("Use an https:// URL: http:// is accepted only to this machine.".into());
        }
        _ => return Err("Use an https:// URL.".into()),
    }
    if host.is_empty() {
        return Err("The URL has no host.".into());
    }
    Ok(uri)
}

fn is_loopback(host: &str) -> bool {
    let host = host.trim_start_matches('[').trim_end_matches(']');
    host.eq_ignore_ascii_case("localhost")
        || host
            .parse::<std::net::IpAddr>()
            .is_ok_and(|ip| ip.is_loopback())
}

/// What may be shown or logged of a destination URL: its scheme, host and port, and `/…` in place
/// of any path or query, which can be the secret part. Never more.
pub fn shown_url(url: &str) -> String {
    let Ok(uri) = url.parse::<http::Uri>() else {
        return "(a URL Flint can't read)".into();
    };
    let (Some(scheme), Some(authority)) = (uri.scheme_str(), uri.authority()) else {
        return "(a URL Flint can't read)".into();
    };
    // Credentials never show, though `check_url` refuses them anyway.
    let host = authority
        .as_str()
        .rsplit_once('@')
        .map_or(authority.as_str(), |(_, host)| host);
    let rest = match uri.path_and_query().map(|p| p.as_str()) {
        None | Some("") | Some("/") => "",
        Some(_) => "/…",
    };
    format!("{scheme}://{host}{rest}")
}

/// The destinations saved in `dir`, none if the file is missing. A file Flint can't read is an
/// error that names no part of it.
pub fn load(dir: &Path) -> Result<Vec<Destination>, String> {
    let path = dir.join(STORE_FILE);
    let text = match std::fs::read_to_string(&path) {
        Ok(text) => text,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(format!("could not read {}: {e}", path.display())),
    };
    // toml's error quotes the line, which can be a URL: say only where.
    let file: StoreFile = toml::from_str(&text)
        .map_err(|_| format!("could not parse {}; fix or remove it", path.display()))?;
    let mut destinations = file.destination;
    destinations.truncate(MAX_DESTINATIONS);
    Ok(destinations)
}

/// Saves `destinations` in `dir`, owner-only, through a temporary file and a rename.
pub fn save(dir: &Path, destinations: &[Destination]) -> Result<(), String> {
    let path = dir.join(STORE_FILE);
    let _lock = crate::settings::lock_file(&path)
        .map_err(|e| format!("could not write {}: {e}", path.display()))?;
    write(&path, destinations)
}

/// Reads the destinations saved in `dir`, applies `change` and saves the result, all under the
/// save lock, so a change another Flint saved meanwhile is kept, and a webhook it removed is
/// never written back. Returns what was saved. Nothing is written if the file can't be read or
/// `change` refuses.
pub fn update(
    dir: &Path,
    change: impl FnOnce(&mut Vec<Destination>) -> Result<(), String>,
) -> Result<Vec<Destination>, String> {
    let path = dir.join(STORE_FILE);
    let _lock = crate::settings::lock_file(&path)
        .map_err(|e| format!("could not write {}: {e}", path.display()))?;
    let mut destinations = load(dir)?;
    change(&mut destinations)?;
    write(&path, &destinations)?;
    Ok(destinations)
}

fn write(path: &Path, destinations: &[Destination]) -> Result<(), String> {
    let file = StoreFile {
        destination: destinations
            .iter()
            .take(MAX_DESTINATIONS)
            .cloned()
            .collect(),
    };
    let text = toml::to_string(&file).map_err(|_| "could not write the webhooks".to_owned())?;
    crate::settings::write_private_atomic(path, &text).map_err(|e| e.to_string())
}

#[derive(Default, Serialize, Deserialize)]
struct StoreFile {
    #[serde(default)]
    destination: Vec<Destination>,
}

/// How urgent a [`Payload`] is.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Level {
    Critical,
    Warning,
    Resolved,
    /// Only for the test message.
    Info,
}

impl Level {
    fn label(self) -> &'static str {
        match self {
            Level::Critical => "Critical",
            Level::Warning => "Warning",
            Level::Resolved => "Resolved",
            Level::Info => "Info",
        }
    }
}

/// Everything a webhook receives about an alert, and nothing else.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Payload {
    /// The kubeconfig context name, or "N clusters" for a summary of several.
    pub cluster: String,
    pub level: Level,
    /// [`AlertEvent::text`]: Flint's wording, never object names or server text.
    pub title: String,
    /// When it was raised, as RFC 3339.
    pub time: String,
}

impl Payload {
    /// The payload for `event` at `at`.
    pub fn of(event: &AlertEvent, at: Timestamp) -> Self {
        let severity = |severity: ProblemSeverity| match severity {
            ProblemSeverity::Critical => Level::Critical,
            _ => Level::Warning,
        };
        let (cluster, level) = match event {
            AlertEvent::Raised(alert) => (alert.cluster.to_string(), severity(alert.severity())),
            AlertEvent::Resolved(alert) => (alert.cluster.to_string(), Level::Resolved),
            AlertEvent::Summary(summary) => (
                summary.cluster.to_string(),
                summary_level(summary.new + summary.untracked, summary.highest),
            ),
            AlertEvent::FleetSummary(summary) => (
                format!("{} clusters", summary.clusters),
                summary_level(summary.new + summary.untracked, summary.highest),
            ),
            AlertEvent::ClusterUnavailable { cluster, .. } => (cluster.to_string(), Level::Warning),
            AlertEvent::ClusterAvailable { cluster } => (cluster.to_string(), Level::Resolved),
        };
        Payload {
            cluster: bounded(&cluster, MAX_CLUSTER_CHARS),
            level,
            title: bounded(&event.text(), MAX_TITLE_CHARS),
            time: at.to_string(),
        }
    }

    /// The message Send test sends, about no cluster.
    pub fn test(at: Timestamp) -> Self {
        Payload {
            cluster: "test".into(),
            level: Level::Info,
            title: "Flint test alert: this is only a test".into(),
            time: at.to_string(),
        }
    }

    /// One line for a chat message: `[Critical] prod: Crash loop`.
    fn line(&self) -> String {
        format!("[{}] {}: {}", self.level.label(), self.cluster, self.title)
    }
}

/// The level of a summary with `problems` new or untracked groups, the most urgent `highest`:
/// one of only recoveries is resolved.
fn summary_level(problems: u32, highest: Option<ProblemSeverity>) -> Level {
    match highest {
        Some(ProblemSeverity::Critical) => Level::Critical,
        _ if problems == 0 => Level::Resolved,
        _ => Level::Warning,
    }
}

/// `text` on one line, without misleading characters, at most `max` characters.
fn bounded(text: &str, max: usize) -> String {
    let line = crate::display::single_line(text);
    match line.char_indices().nth(max) {
        Some((cut, _)) => format!("{}…", &line[..cut]),
        None => line,
    }
}

/// Escapes what Slack reads as markup, so a cluster name cannot mention `@channel` or link.
fn slack_escaped(text: &str) -> String {
    text.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

/// The content type, extra headers and body `preset` sends for `payload`.
pub fn body(
    preset: Preset,
    payload: &Payload,
) -> (&'static str, Vec<(&'static str, String)>, Vec<u8>) {
    match preset {
        Preset::Generic => (
            "application/json",
            Vec::new(),
            serde_json::to_vec(payload).unwrap_or_default(),
        ),
        Preset::Slack => (
            "application/json",
            Vec::new(),
            serde_json::to_vec(&serde_json::json!({
                "text": format!("{} ({})", slack_escaped(&payload.line()), payload.time),
            }))
            .unwrap_or_default(),
        ),
        Preset::Ntfy => {
            // Headers carry only fixed ASCII: the cluster's name stays in the body.
            let (title, priority, tags) = match payload.level {
                Level::Critical => ("Flint: critical alert", "5", "rotating_light"),
                Level::Warning => ("Flint: alert", "4", "warning"),
                Level::Resolved => ("Flint: resolved", "3", "white_check_mark"),
                Level::Info => ("Flint: test", "2", "information_source"),
            };
            (
                "text/plain; charset=utf-8",
                vec![
                    ("Title", title.to_owned()),
                    ("Priority", priority.to_owned()),
                    ("Tags", tags.to_owned()),
                ],
                format!("{}: {} ({})", payload.cluster, payload.title, payload.time).into_bytes(),
            )
        }
    }
}

/// Where the last delivery to a destination stands.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DeliveryStatus {
    Sending,
    /// The destination answered 2xx.
    Delivered {
        at: String,
    },
    /// Not delivered, after the retry if one was allowed. `why` names no part of the URL.
    Failed {
        at: String,
        why: String,
    },
    /// The queue was full: not sent.
    Dropped {
        at: String,
    },
}

impl DeliveryStatus {
    /// One line for Settings.
    pub fn text(&self) -> String {
        match self {
            DeliveryStatus::Sending => "Sending…".into(),
            DeliveryStatus::Delivered { at } => format!("Last delivered {at}"),
            DeliveryStatus::Failed { at, why } => format!("Last delivery failed {at}: {why}"),
            DeliveryStatus::Dropped { at } => {
                format!("An alert was dropped {at}: too many were waiting")
            }
        }
    }

    pub fn failed(&self) -> bool {
        matches!(
            self,
            DeliveryStatus::Failed { .. } | DeliveryStatus::Dropped { .. }
        )
    }
}

/// Timing of deliveries. Tests shorten it.
#[derive(Clone, Copy, Debug)]
pub struct DeliveryConfig {
    pub attempt_timeout: Duration,
    pub retry_after: Duration,
}

impl Default for DeliveryConfig {
    fn default() -> Self {
        DeliveryConfig {
            attempt_timeout: ATTEMPT_TIMEOUT,
            retry_after: RETRY_AFTER,
        }
    }
}

struct Job {
    destination: Destination,
    payload: Payload,
    /// The URL's revocation count when queued: a job revoked since is never sent.
    generation: u64,
}

/// How many times each URL's consent was withdrawn this run ([`WebhookSender::revoke`]).
type Revocations = Arc<Mutex<HashMap<String, u64>>>;

fn generation(revocations: &Revocations, url: &str) -> u64 {
    let revocations = revocations.lock().unwrap_or_else(PoisonError::into_inner);
    revocations.get(url).copied().unwrap_or(0)
}

type Statuses = Arc<Mutex<HashMap<String, DeliveryStatus>>>;
type OnChange = Arc<dyn Fn() + Send + Sync>;

/// Sends payloads to destinations from a thread of its own. Cheap to clone.
#[derive(Clone)]
pub struct WebhookSender {
    jobs: async_channel::Sender<Job>,
    statuses: Statuses,
    revocations: Revocations,
    on_change: OnChange,
}

impl WebhookSender {
    /// Starts the sending thread. `on_change` is called, from that thread, after each status
    /// change.
    ///
    /// With `store`, the directory the destinations are saved in, each attempt first checks that
    /// the file still holds consent for its URL: one another Flint removed is not sent to, even
    /// if it was queued here before.
    pub fn start(
        store: Option<PathBuf>,
        on_change: impl Fn() + Send + Sync + 'static,
    ) -> std::io::Result<Self> {
        Self::start_with(DeliveryConfig::default(), store, on_change)
    }

    /// [`Self::start`] with `config`'s timing.
    pub fn start_with(
        config: DeliveryConfig,
        store: Option<PathBuf>,
        on_change: impl Fn() + Send + Sync + 'static,
    ) -> std::io::Result<Self> {
        let (jobs, queue) = async_channel::bounded(QUEUE_LIMIT);
        let statuses = Statuses::default();
        let revocations = Revocations::default();
        let on_change: OnChange = Arc::new(on_change);
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?;
        let thread_statuses = Arc::clone(&statuses);
        let thread_change = Arc::clone(&on_change);
        let thread_revocations = Arc::clone(&revocations);
        std::thread::Builder::new()
            .name("flint-webhook".into())
            .spawn(move || {
                runtime.block_on(run(
                    queue,
                    config,
                    store,
                    thread_statuses,
                    thread_revocations,
                    thread_change,
                ));
            })?;
        Ok(WebhookSender {
            jobs,
            statuses,
            revocations,
            on_change,
        })
    }

    /// Queues `payload` for each destination that [`Destination::may_send`]; the others are
    /// skipped. Never blocks. Returns how many were queued.
    pub fn send(&self, destinations: &[Destination], payload: &Payload) -> usize {
        let mut queued = 0;
        for destination in destinations.iter().filter(|d| d.may_send()) {
            let job = Job {
                destination: destination.clone(),
                payload: payload.clone(),
                generation: generation(&self.revocations, &destination.url),
            };
            // Set first: a fast answer must not be overwritten by it.
            set_status(&self.statuses, &destination.url, DeliveryStatus::Sending);
            match self.jobs.try_send(job) {
                Ok(()) => queued += 1,
                Err(_) => {
                    tracing::warn!(
                        destination = %destination.shown(),
                        "alert webhook queue full; alert dropped"
                    );
                    let dropped = DeliveryStatus::Dropped { at: now_text() };
                    set_status(&self.statuses, &destination.url, dropped);
                }
            }
        }
        if !destinations.is_empty() {
            (self.on_change)();
        }
        queued
    }

    /// The last delivery to `url`, if any this run.
    pub fn status(&self, url: &str) -> Option<DeliveryStatus> {
        lock(&self.statuses).get(url).cloned()
    }

    /// Withdraws consent for `url` in this sender: what is queued or waiting to retry for it is
    /// never sent, and what is known of its deliveries is forgotten.
    pub fn revoke(&self, url: &str) {
        {
            let mut revocations = self
                .revocations
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            *revocations.entry(url.to_owned()).or_default() += 1;
        }
        lock(&self.statuses).remove(url);
        (self.on_change)();
    }
}

fn lock(statuses: &Statuses) -> std::sync::MutexGuard<'_, HashMap<String, DeliveryStatus>> {
    statuses.lock().unwrap_or_else(PoisonError::into_inner)
}

fn set_status(statuses: &Statuses, url: &str, status: DeliveryStatus) {
    lock(statuses).insert(url.to_owned(), status);
}

fn now_text() -> String {
    Timestamp::now()
        .round(k8s_openapi::jiff::Unit::Second)
        .map_or_else(|_| Timestamp::now().to_string(), |t| t.to_string())
}

type Client = hyper_util::client::legacy::Client<
    hyper_rustls::HttpsConnector<hyper_util::client::legacy::connect::HttpConnector>,
    Full<Bytes>,
>;

/// The client: TLS checked against the platform's trust store, as kube's own is.
fn client() -> Result<Client, String> {
    use rustls_platform_verifier::BuilderVerifierExt as _;
    let provider =
        crate::tls::crypto_provider().map_err(|e| format!("TLS could not be set up: {e}"))?;
    let tls = rustls::ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .and_then(|builder| builder.with_platform_verifier())
        .map_err(|e| format!("TLS could not be set up: {e}"))?
        .with_no_client_auth();
    let mut http = hyper_util::client::legacy::connect::HttpConnector::new();
    http.enforce_http(false);
    http.set_connect_timeout(Some(ATTEMPT_TIMEOUT));
    let connector = hyper_rustls::HttpsConnectorBuilder::new()
        .with_tls_config(tls)
        .https_or_http()
        .enable_http1()
        .wrap_connector(http);
    Ok(
        hyper_util::client::legacy::Client::builder(hyper_util::rt::TokioExecutor::new())
            .build(connector),
    )
}

async fn run(
    queue: async_channel::Receiver<Job>,
    config: DeliveryConfig,
    store: Option<PathBuf>,
    statuses: Statuses,
    revocations: Revocations,
    on_change: OnChange,
) {
    let client = match client() {
        Ok(client) => client,
        Err(why) => {
            tracing::warn!(%why, "alert webhooks cannot send");
            while let Ok(job) = queue.recv().await {
                let status = DeliveryStatus::Failed {
                    at: now_text(),
                    why: why.clone(),
                };
                set_status(&statuses, &job.destination.url, status);
                on_change();
            }
            return;
        }
    };
    let slots = Arc::new(tokio::sync::Semaphore::new(CONCURRENT));
    while let Ok(job) = queue.recv().await {
        let Ok(slot) = Arc::clone(&slots).acquire_owned().await else {
            return;
        };
        let store = store.clone();
        let (client, statuses, revocations, on_change) = (
            client.clone(),
            Arc::clone(&statuses),
            Arc::clone(&revocations),
            Arc::clone(&on_change),
        );
        tokio::spawn(async move {
            let live = || {
                generation(&revocations, &job.destination.url) == job.generation
                    && store
                        .as_deref()
                        .is_none_or(|dir| still_consented(dir, &job.destination))
            };
            let result = deliver(&client, &job, config, &live).await;
            let at = now_text();
            let status = match result {
                // Its consent was withdrawn: nothing to say, and no "Sending" left behind.
                None => {
                    let mut statuses = lock(&statuses);
                    if statuses.get(&job.destination.url) == Some(&DeliveryStatus::Sending) {
                        statuses.remove(&job.destination.url);
                    }
                    drop(statuses);
                    on_change();
                    drop(slot);
                    return;
                }
                Some(Ok(())) => DeliveryStatus::Delivered { at },
                Some(Err(why)) => {
                    tracing::warn!(
                        destination = %job.destination.shown(),
                        %why,
                        "alert webhook delivery failed"
                    );
                    DeliveryStatus::Failed { at, why }
                }
            };
            // Removed while it was being sent: no status to bring back.
            if live() {
                set_status(&statuses, &job.destination.url, status);
                on_change();
            }
            drop(slot);
        });
    }
}

/// Why one attempt failed, and whether a retry may help.
#[derive(Debug, PartialEq, Eq)]
enum Failure {
    TimedOut,
    Connect,
    Request,
    Status(u16),
}

impl Failure {
    fn retryable(&self) -> bool {
        match self {
            Failure::TimedOut | Failure::Connect => true,
            Failure::Status(code) => *code == 429 || *code >= 500,
            Failure::Request => false,
        }
    }

    /// Names no part of the URL: the client's own errors can quote the host or path.
    fn text(&self) -> String {
        match self {
            Failure::TimedOut => "no answer in time".into(),
            Failure::Connect => "could not connect".into(),
            Failure::Request => "the request failed".into(),
            Failure::Status(code) => format!("the destination answered HTTP {code}"),
        }
    }
}

/// Whether the destinations saved in `dir` still hold the very consent `destination` was queued
/// under: same URL, kind and consent time. Removed and added again is a new consent, which a job
/// queued before it does not get. A file that can't be read holds none.
fn still_consented(dir: &Path, destination: &Destination) -> bool {
    load(dir).is_ok_and(|saved| saved.iter().any(|d| d == destination && d.may_send()))
}

/// Sends `job`, with one retry if allowed. `None` if `live` says its consent was withdrawn
/// before an attempt, which is then never made.
async fn deliver(
    client: &Client,
    job: &Job,
    config: DeliveryConfig,
    live: impl Fn() -> bool,
) -> Option<Result<(), String>> {
    if !live() {
        return None;
    }
    Some(match attempt(client, job, config).await {
        Ok(()) => Ok(()),
        Err(first) if first.retryable() => {
            tokio::time::sleep(config.retry_after).await;
            if !live() {
                return None;
            }
            attempt(client, job, config)
                .await
                .map_err(|again| format!("{} (tried twice)", again.text()))
        }
        Err(first) => Err(first.text()),
    })
}

async fn attempt(client: &Client, job: &Job, config: DeliveryConfig) -> Result<(), Failure> {
    let uri = check_url(&job.destination.url).map_err(|_| Failure::Request)?;
    let (content_type, headers, body) = body(job.destination.preset, &job.payload);
    let mut request = http::Request::post(uri)
        .header(http::header::CONTENT_TYPE, content_type)
        .header(http::header::USER_AGENT, "Flint");
    for (name, value) in headers {
        request = request.header(name, value);
    }
    let request = request
        .body(Full::new(Bytes::from(body)))
        .map_err(|_| Failure::Request)?;
    let response = tokio::time::timeout(config.attempt_timeout, client.request(request))
        .await
        .map_err(|_| Failure::TimedOut)?
        .map_err(|e| {
            if e.is_connect() {
                Failure::Connect
            } else {
                Failure::Request
            }
        })?;
    let status = response.status();
    if status.is_success() {
        Ok(())
    } else {
        Err(Failure::Status(status.as_u16()))
    }
}

#[cfg(test)]
#[path = "alert_webhook_tests.rs"]
mod tests;
