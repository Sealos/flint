//! The memory soak (#126): the whole app on the fake API server for 30 minutes with a Pods list
//! under steady churn, a log tab following a chatty stream and a shell tab printing, reading its
//! resident memory every 10 s. After a warm-up the memory must stop climbing: the run fails when
//! the robust slope of the later samples (`flint_e2e::soak`) is over a bound, not when it is over
//! some absolute size.
//!
//! Nightly only (`macos-soak` in `memory.yml`): the PR and master suite skips it by name. Set:
//!
//! - `FLINT_E2E_SOAK_SECS`: the run's length (default 1800; `120` is a quick local check, whose
//!   slope is a smoke test, not a verdict).
//! - `FLINT_E2E_SOAK_SAMPLE_SECS`: the time between samples (default 10).
//! - `FLINT_E2E_SOAK_WARMUP_SECS`: samples before this are left out of the slope (default 20% of
//!   the run: 6 minutes of 30, while the log and terminal scrollback fill to their caps).
//! - `FLINT_E2E_SOAK_MAX_SLOPE_KIB_PER_MIN`: the bound (default 1024, 1 MiB a minute: 24 MiB over
//!   the 24 minutes judged, far above the noise of the allocator and well below a real leak of a
//!   line buffer or a watch cache, which grows with the 1,200 lines a minute the run feeds it).
//! - `FLINT_E2E_SOAK_REPORT`: a path to keep the samples and the verdict as JSON, written for a
//!   failed run too.

use std::collections::VecDeque;
use std::time::{Duration, Instant};

use anyhow::{Context as _, Result, ensure};
use flint_e2e::app::{App, AppOptions};
use flint_e2e::backend::TestCluster;
use flint_e2e::fake_api::{ContainerLog, FakeApiServer, FakePod, Options};
use flint_e2e::soak::{Sample, Trend, check_bound, trend_after};
use serde_json::{Value, json};

use crate::load::{env_number, rss_kib};
use crate::support::*;

const NAMESPACE: &str = "demo";
/// The fixtures' web pod, which has a log and bash: both tabs open on it.
const WEB: &str = "web-69c6f74b8b-qv4xv";
const DEFAULT_SECS: u64 = 1800;
const DEFAULT_SAMPLE_SECS: u64 = 10;
const DEFAULT_MAX_SLOPE_KIB_PER_MIN: u64 = 1024;
/// One log line and, every other tick, one shell line.
const TICK: Duration = Duration::from_millis(50);
/// A churn pod appears every [`CHURN_EVERY`], and the oldest goes once this many are listed.
const CHURN_POOL: usize = 20;
const CHURN_EVERY: Duration = Duration::from_secs(2);

/// What the run is set to do.
struct Plan {
    soak: Duration,
    sample_every: Duration,
    warmup: Duration,
    max_slope_kib_per_min: f64,
}

impl Plan {
    fn from_env() -> Result<Self> {
        let soak = env_number("FLINT_E2E_SOAK_SECS")?.unwrap_or(DEFAULT_SECS);
        let sample = env_number("FLINT_E2E_SOAK_SAMPLE_SECS")?.unwrap_or(DEFAULT_SAMPLE_SECS);
        let warmup = env_number("FLINT_E2E_SOAK_WARMUP_SECS")?.unwrap_or(soak / 5);
        let bound = env_number("FLINT_E2E_SOAK_MAX_SLOPE_KIB_PER_MIN")?
            .unwrap_or(DEFAULT_MAX_SLOPE_KIB_PER_MIN);
        ensure!(sample > 0, "FLINT_E2E_SOAK_SAMPLE_SECS must be above 0");
        ensure!(
            warmup < soak,
            "the warm-up ({warmup} s) must be shorter than the run ({soak} s)"
        );
        Ok(Plan {
            soak: Duration::from_secs(soak),
            sample_every: Duration::from_secs(sample),
            warmup: Duration::from_secs(warmup),
            max_slope_kib_per_min: bound as f64,
        })
    }
}

/// The index of the dock's first tab of `kind`.
fn tab_of_kind(state: &Value, kind: &str) -> Option<usize> {
    state["dock"]["tabs"]
        .as_array()?
        .iter()
        .position(|t| t["kind"] == kind)
}

/// Fails unless the list, the log tab and the shell tab are all still alive in `state`: a tab
/// that ended would leave the soak measuring an idle app.
fn check_alive(state: &Value) -> Result<()> {
    ensure!(
        state["list"]["sync"] == "live",
        "the list is {}",
        state["list"]["sync"]
    );
    for (kind, status) in [("pod_logs", "streaming"), ("shell", "running")] {
        let tab = tab_of_kind(state, kind).with_context(|| format!("the {kind} tab is gone"))?;
        let now = &state["dock"]["tabs"][tab]["status"]["state"];
        ensure!(*now == status, "the {kind} tab is {now}, not {status}");
    }
    Ok(())
}

/// Opens a log tab and a shell tab on [`WEB`].
fn open_tabs(app: &App) -> Result<()> {
    app.select_row(Some(NAMESPACE), WEB)?;
    app.wait_for("/detail/name", Equals(WEB.into()))?;
    app.wait_for("/detail/fetch", Equals("loaded".into()))?;
    app.dispatch("detail::OpenLogs", Value::Null)?;
    app.wait_for(
        "/dock/tabs",
        Any(json!({"kind": "pod_logs", "status": {"state": "streaming"}})),
    )?;
    app.dispatch("detail::OpenShell", Value::Null)?;
    app.wait_for(
        "/dock/tabs",
        Any(json!({"kind": "shell", "status": {"state": "running"}})),
    )?;
    Ok(())
}

/// Feeds the app for `plan.soak` and reads its memory every `plan.sample_every`. Returns how many
/// log lines it wrote.
fn soak(app: &App, fake: &FakeApiServer, plan: &Plan, samples: &mut Vec<Sample>) -> Result<u64> {
    let pid = app.pid();
    let log = ContainerLog::new(NAMESPACE, WEB);
    let exec = fake.last_exec().context("the shell's exec session")?;
    let began = Instant::now();
    let mut next_sample = began;
    let mut next_churn = began;
    let (mut lines, mut churned) = (0u64, 0u64);
    let mut pool: VecDeque<String> = VecDeque::new();
    while began.elapsed() < plan.soak {
        let now = Instant::now();
        if now >= next_sample {
            samples.push(Sample {
                secs: began.elapsed().as_secs_f64(),
                rss_kib: rss_kib(pid)?,
            });
            check_alive(&app.state()?)?;
            next_sample += plan.sample_every;
        }
        if now >= next_churn {
            let name = format!("churn-{churned:06}");
            fake.add_pod(FakePod::new(NAMESPACE, &name, &["app"]));
            pool.push_back(name);
            churned += 1;
            if pool.len() > CHURN_POOL
                && let Some(old) = pool.pop_front()
            {
                fake.force_delete_pod(NAMESPACE, &old);
            }
            next_churn += CHURN_EVERY;
        }
        fake.append_log(&log, &format!("INFO soak line {lines} {}", "x".repeat(60)));
        if lines % 2 == 0 {
            ensure!(
                exec.print(format!("soak shell line {lines} {}\r\n", "y".repeat(60))),
                "the shell's exec session ended"
            );
        }
        lines += 1;
        std::thread::sleep(TICK);
    }
    samples.push(Sample {
        secs: began.elapsed().as_secs_f64(),
        rss_kib: rss_kib(pid)?,
    });
    check_alive(&app.state()?)?;
    Ok(lines)
}

/// The slope of `samples` after the warm-up, if the run got that far and it is within the bound.
fn judge(ran: &Result<u64>, samples: &[Sample], plan: &Plan) -> Result<Trend> {
    if let Err(error) = ran {
        return Err(anyhow::anyhow!("{error:#}"));
    }
    let trend = trend_after(samples, plan.warmup.as_secs_f64())?;
    check_bound(&trend, plan.max_slope_kib_per_min)?;
    Ok(trend)
}

// covers the memory soak of docs/TESTING.md
#[test]
#[ignore = "app e2e soak: nightly, needs macOS with a GUI session (see docs/TESTING.md)"]
fn memory_stays_flat_under_churn_logs_and_a_shell() -> Result<()> {
    let plan = Plan::from_env()?;
    let cluster = TestCluster::fake(Options::default())?;
    let fake = cluster.fake_server().context("a fake cluster")?;
    let app = App::launch(AppOptions::new(&cluster.kubeconfig))?;
    connect(&app, &cluster.context)?;
    open_live(&app, "pods", 1)?;
    open_tabs(&app)?;

    let mut samples = Vec::new();
    let ran = soak(&app, fake, &plan, &mut samples);
    let verdict = judge(&ran, &samples, &plan);
    // The first line only: an app error goes on with the whole state and log.
    let failure = verdict
        .as_ref()
        .err()
        .and_then(|e| format!("{e:#}").lines().next().map(str::to_owned));
    let report = json!({
        "failure": failure,
        "soak_secs": plan.soak.as_secs(),
        "warmup_secs": plan.warmup.as_secs(),
        "sample_every_secs": plan.sample_every.as_secs(),
        "max_slope_kib_per_min": plan.max_slope_kib_per_min,
        "slope_kib_per_min": verdict.as_ref().ok().map(|t| t.slope_kib_per_min),
        "slope_samples": verdict.as_ref().ok().map(|t| t.samples),
        "log_lines_written": ran.as_ref().ok(),
        "samples": samples
            .iter()
            .map(|s| json!({"secs": s.secs, "rss_kib": s.rss_kib}))
            .collect::<Vec<_>>(),
    });
    eprintln!("memory soak: {report}");
    let written = std::env::var_os("FLINT_E2E_SOAK_REPORT")
        .map_or(Ok(()), |path| std::fs::write(path, format!("{report:#}\n")));
    if let Err(error) = verdict {
        if let Err(write_error) = written {
            eprintln!("memory soak: the report was not written: {write_error}");
        }
        app.mark_failing();
        return Err(error);
    }
    written?;
    app.quit()?;
    Ok(())
}
