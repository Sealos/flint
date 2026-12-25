//! Flint's Kubernetes core: kubeconfig, connections, reads, and the runtime bridge to front ends.
//!
//! This crate must never depend on GPUI (ADR-0001). Front ends talk to the long-running core
//! through [`CoreHandle`] (ADR-0002); one-shot callers use the functions in [`cluster`] and
//! [`read`] directly on their own tokio runtime.

pub mod access;
pub mod action_kinds;
pub mod action_log;
pub mod alert_webhook;
pub mod alerts;
pub mod api_error;
mod api_path;
mod auth_plugin;
mod auth_provider;
pub mod autoscaler_hold;
pub mod blast_radius;
pub mod bootstrap;
pub mod cache;
pub mod cluster;
pub mod cluster_sets;
pub mod cluster_status;
pub mod combined;
pub mod compare;
pub mod conditions;
mod connection;
mod core_queue;
mod credential;
pub mod cronjob_suspend;
pub mod cronjob_trigger;
pub mod dashboard;
pub mod diagram;
pub mod discovery;
pub mod display;
pub mod env_path;
pub mod events;
pub mod exec;
pub mod external_secrets;
pub mod fleet;
pub mod fleet_connect;
pub mod gitops;
pub mod handle;
pub mod held;
pub mod helm;
pub mod incident_history;
pub mod karpenter_protect;
pub mod keep_watching;
pub mod keyfile;
mod kind_use;
pub mod kubeconfig;
mod logging;
pub mod logs;
mod manager;
pub mod metrics;
pub mod metrics_trend;
mod namespace_problem_watch;
mod namespace_request_watch;
pub mod namespace_summary;
pub mod paging;
mod pod_requests;
pub mod port_forward;
pub mod problem_list;
pub mod problem_objects;
pub mod problems;
pub mod protection;
pub mod read;
mod read_only;
mod recheck;
pub mod recordings;
pub mod redact;
pub mod replicas;
pub mod rollout;
pub mod rollout_follow;
pub mod rollout_undo;
pub mod secret_edit;
pub mod settings;
pub mod sign_in_click;
mod sleep_clock;
pub mod store;
pub mod suppressions;
pub mod table;
pub mod telemetry;
pub mod terminal;
pub mod thresholds;
pub mod tls;
pub mod view;
mod watch;
pub mod write;
mod write_actions;
pub mod yaml_check;
pub mod yaml_schema;

pub use alerts::{
    Alert, AlertConfig, AlertEngine, AlertEvent, AlertKey, AlertSubject, AlertSummary,
    ClusterLimitReached, ClusterSnapshot, OpenAlert, OpenAlertState,
};
pub use cluster::{ClusterId, SafeErrorText, ServerVersion};
pub use connection::failure::FailureKind;
pub use connection::proxy::ProxySource;
pub use discovery::{
    ClusterDiscovery, NavEntry, NavEntryError, NavSection, Navigation, SectionKind,
};
pub use exec::{
    ExecFailure, ExecFailureKind, ExecRequest, ExecSession, ExecSnapshot, ExecState, ExecUpdates,
};
pub use handle::{
    AutoRecording, ClusterSummary, ClustersSnapshot, Command, ConnectionIdentity,
    ConnectionProgress, ConnectionState, CoreConfig, CoreHandle, Event, ForwardReconnect,
    LogSession, LogUpdates, OverviewInterest, PROXY_REPORT_AFTER, ProxyApplied,
    ProxyReconnectReport, RecordingNews, ReloadError, RunningSignIn, SignInWait, SlotBinding,
    Subscription, WatchTiming,
};
pub use kind_use::{KindUse, ObjectCount, UseTracker};
pub use logs::{
    FilterSpec, Freshness, JOB_UID_LABELS, LatestJob, LevelChoice, LineFormat, LineId, LineKey,
    LineSelection, LineSource, LogFilter, LogLine, LogLines, LogOptions, LogOrder, LogRange,
    LogSearch, LogSince, LogSnapshot, LogState, LogSubject, LogTarget, PodSet, PodSetStatus,
    RowEdit, SearchQuery, Severity, StreamStatus, WorkloadKind, WorkloadPod, WorkloadTarget,
    diff_rows,
};
pub use metrics::{MetricsError, MetricsList, MetricsPoll, NodeMetrics, PodMetrics};
pub use problems::{
    Classifier, Problem, ProblemId, ProblemKind, ProblemOwner, ProblemReason, ProblemSeverity,
    ProblemSubject, ProblemWaits, ReplicaSetIndex, Scaler, ScalingIssue,
};
pub use protection::{Protection, SessionUnlocks, WriteRefusal};
pub use read::{KindId, KindInfo, ObjectDetail, ObjectEvents, group_rank};
pub use recheck::DefinitionHolds;
pub use replicas::{Health, ReplicaFacts, ReplicaKind, Rollout, UpdateMode};
pub use settings::{Appearance, GlobalAlerts, Keymap, Settings, WatchMode};
pub use store::{Feed, KindSnapshot, NamespaceLimit, RefusalCause, SyncState};
pub use table::{Cell, Column, ColumnRole, ColumnType, ListFormat, Row, namespace_columns};
pub use terminal::{TerminalSize, TerminalSnapshot};
pub use thresholds::{
    ThresholdError, ThresholdIssue, ThresholdLevel, ThresholdMetric, ThresholdOverrides,
    ThresholdSettings, Thresholds,
};
pub use view::{SortBy, ViewQuery};
pub use watch::left_out_of_all_mode;
