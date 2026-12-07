//! The memory soak (#126): the whole app on the fake API server with a Pods list under steady
//! churn, a log tab following a chatty stream and a shell tab printing, reading its resident
//! memory every 10 s. After a warm-up the memory must stop climbing: the run fails when the
//! robust slope of the later samples (`flint_e2e::soak`), its slope over the last third, or its
//! growth from the first third to the last is over a bound, not when it is over some absolute
//! size.
//!
//! The bounded buffers are full before the judged window, so their legitimate growth is not
//! mistaken for a leak. The log tab's cap is set to [`LOG_CAP_LINES`] lines (its setting; the
//! default is 100,000 lines or 64 MiB) and the shell's scrollback is [`SCROLLBACK_LINES`] lines
//! (no setting: it is a constant). A burst before the run writes more than twice each, and the
//! run asserts at the end of the warm-up that the log tab has dropped lines and that the shell
//! has printed more than its scrollback and screen hold.
//!
//! The app has a warm-up of its own, which no burst shortens: over about the first eight minutes
//! its resident memory climbs by some 20 MB and then levels off (the UI's layout nodes, as far
//! as profiling showed). A verdict therefore starts after [`SETTLE_SECS`]. A window that opens
//! inside the climb reads it as a leak of 2 MiB a minute.
//!
//! Nightly only (`macos-soak` in `memory.yml`): the PR and master suite skips it by name. Set:
//!
//! - `FLINT_E2E_SOAK_SECS`: the run's length (default 1800 when `CI` is set, else 900; `120` is a
//!   quick local check, whose slope is a smoke test, not a verdict).
//! - `FLINT_E2E_SOAK_SAMPLE_SECS`: the time between samples (default 10).
//! - `FLINT_E2E_SOAK_WARMUP_SECS`: samples before this are left out of the slope (default
//!   [`SETTLE_SECS`], 9 minutes; 20% of a run shorter than the local default).
//! - `FLINT_E2E_SOAK_MAX_SLOPE_KIB_PER_MIN`: the bound (default 1024, 1 MiB a minute: far above
//!   the noise of the allocator and well below a real leak of a line buffer or a watch cache,
//!   which grows with the 1,200 lines a minute the run feeds it).
//! - `FLINT_E2E_SOAK_REPORT`: a path to keep the samples and the verdict as JSON, written for a
//!   failed run too, whatever stopped it.

use std::collections::VecDeque;
use std::time::{Duration, Instant};

use anyhow::{Context as _, Result, ensure};
use flint_core::terminal::SCROLLBACK_LINES;
use flint_e2e::app::{App, AppOptions};
use flint_e2e::backend::TestCluster;
use flint_e2e::fake_api::{ContainerLog, FakeApiServer, FakeExec, FakePod, Options};
use flint_e2e::soak::{Sample, Trend, check_bound, trend_after};
use serde_json::{Value, json};

use crate::load::{env_number, rss_kib};
use crate::support::*;

const NAMESPACE: &str = "demo";
/// The fixtures' web pod, which has a log and bash: both tabs open on it.
const WEB: &str = "web-69c6f74b8b-qv4xv";
/// Under CI, where the job's timeout allows it.
const CI_SECS: u64 = 1800;
/// Locally: six minutes of judged samples after the warm-up.
const LOCAL_SECS: u64 = 900;
/// How long the app's memory climbs before it levels off, with a minute to spare (see above).
const SETTLE_SECS: u64 = 540;
const DEFAULT_SAMPLE_SECS: u64 = 10;
const DEFAULT_MAX_SLOPE_KIB_PER_MIN: u64 = 1024;
/// The log tab's line cap for the run (`log_buffer_lines`, at its smallest), so eviction runs.
const LOG_CAP_LINES: usize = 1_000;
/// Lines the burst writes to each buffer before the run: more than twice what it keeps.
const FILL_LOG_LINES: u64 = 3 * LOG_CAP_LINES as u64;
const FILL_SHELL_LINES: u64 = 2 * SCROLLBACK_LINES as u64;
/// Shell lines per frame of the burst, and the pause after each so the app keeps up.
const FILL_BATCH: u64 = 500;
const FILL_PAUSE: Duration = Duration::from_millis(20);
/// How long the app may take to show the burst's last lines.
const FILL_WAIT: Duration = Duration::from_secs(90);
/// One log line and, every other tick, one shell line.
const TICK: Duration = Duration::from_millis(50);
/// A churn pod appears every [`CHURN_EVERY`], and the oldest goes once this many are listed.
const CHURN_POOL: usize = 20;
const CHURN_EVERY: Duration = Duration::from_secs(2);
/// The churn pod this many places from the newest must be listed at every sample (it has been
/// there for 10 s).
const CHURN_SEEN_BACK: usize = 6;
/// The longest the fake API may go without a log stream open to take a line.
const LOG_STREAM_GAP: Duration = Duration::from_secs(15);

/// What the run is set to do.
struct Plan {
    soak: Duration,
    sample_every: Duration,
    warmup: Duration,
    max_slope_kib_per_min: f64,
}

impl Plan {
    fn from_env() -> Result<Self> {
        let under_ci = std::env::var_os("CI").is_some_and(|v| !v.is_empty());
        let default_secs = if under_ci { CI_SECS } else { LOCAL_SECS };
        let soak = env_number("FLINT_E2E_SOAK_SECS")?.unwrap_or(default_secs);
        let sample = env_number("FLINT_E2E_SOAK_SAMPLE_SECS")?.unwrap_or(DEFAULT_SAMPLE_SECS);
        // A shorter run cannot outlast the climb, so it is only a smoke check.
        let settled = if soak >= LOCAL_SECS {
            SETTLE_SECS
        } else {
            soak / 5
        };
        let warmup = env_number("FLINT_E2E_SOAK_WARMUP_SECS")?.unwrap_or(settled);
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

/// What the run leaves for the report, however it ends.
#[derive(Default)]
struct Outcome {
    samples: Vec<Sample>,
    log_lines_written: Option<u64>,
    shell_lines_written: Option<u64>,
    trend: Option<Trend>,
}

/// The index of the dock's first tab of `kind`.
fn tab_of_kind(state: &Value, kind: &str) -> Option<usize> {
    state["dock"]["tabs"]
        .as_array()?
        .iter()
        .position(|t| t["kind"] == kind)
}

/// The number after `prefix` in `text`.
fn number_after(text: &str, prefix: &str) -> Option<u64> {
    text.trim()
        .strip_prefix(prefix)?
        .split_whitespace()
        .next()?
        .parse()
        .ok()
}

/// The number and id of the newest soak line the log tab shows.
fn newest_log_line(state: &Value) -> Result<(u64, u64)> {
    let tab = tab_of_kind(state, "pod_logs").context("the pod_logs tab is gone")?;
    state["dock"]["tabs"][tab]["logs"]["last_lines"]
        .as_array()
        .and_then(|lines| lines.last())
        .and_then(|line| {
            let n = number_after(line["text"].as_str()?, "INFO soak line ")?;
            Some((n, line["id"].as_u64()?))
        })
        .context("a soak line among the log tab's newest lines")
}

/// The log tab's lines held.
fn log_lines_held(state: &Value) -> Result<u64> {
    let tab = tab_of_kind(state, "pod_logs").context("the pod_logs tab is gone")?;
    state["dock"]["tabs"][tab]["logs"]["lines"]
        .as_u64()
        .context("the log tab's line count")
}

/// How many rows the shell's screen shows, and the number of its newest soak line.
fn shell_screen(state: &Value) -> Result<(usize, u64)> {
    let tab = tab_of_kind(state, "shell").context("the shell tab is gone")?;
    let rows = state["dock"]["tabs"][tab]["shell"]["screen"]
        .as_array()
        .context("the shell's screen")?;
    let newest = rows
        .iter()
        .filter_map(|r| number_after(r.as_str()?, "soak shell line "))
        .max()
        .context("a soak line on the shell's screen")?;
    Ok((rows.len(), newest))
}

/// The lines written so far, and what was shown at the last sample.
#[derive(Default)]
struct Seen {
    log_written: u64,
    log_shown: Option<u64>,
    shell_written: u64,
    shell_shown: Option<u64>,
}

/// Writes the churn, the log and the shell, and counts what it wrote.
struct Feeder<'a> {
    fake: &'a FakeApiServer,
    log: ContainerLog,
    exec: FakeExec,
    log_lines: u64,
    shell_lines: u64,
    churned: u64,
    pool: VecDeque<String>,
    last_delivery: Instant,
}

impl Feeder<'_> {
    /// One log line, noting whether a stream took it.
    fn log_line(&mut self) {
        let n = self.log_lines;
        let text = format!("INFO soak line {n} {}", "x".repeat(60));
        if self.fake.append_log(&self.log, &text) > 0 {
            self.last_delivery = Instant::now();
        }
        self.log_lines += 1;
    }

    /// `count` shell lines in one frame.
    fn shell_lines(&mut self, count: u64) -> Result<()> {
        let frame: String = (self.shell_lines..self.shell_lines + count)
            .map(|n| format!("soak shell line {n} {}\r\n", "y".repeat(60)))
            .collect();
        ensure!(self.exec.print(frame), "the shell's exec session ended");
        self.shell_lines += count;
        Ok(())
    }

    /// A new churn pod, and the deletion of the oldest once the pool is full.
    fn churn(&mut self) {
        let name = format!("churn-{:06}", self.churned);
        self.fake.add_pod(FakePod::new(NAMESPACE, &name, &["app"]));
        self.pool.push_back(name);
        self.churned += 1;
        if self.pool.len() > CHURN_POOL
            && let Some(old) = self.pool.pop_front()
        {
            self.fake.force_delete_pod(NAMESPACE, &old);
        }
    }

    /// Fills the log and the shell scrollback well past their caps, then waits for the app to
    /// show the last lines written.
    fn fill(&mut self, app: &App) -> Result<()> {
        for _ in 0..FILL_LOG_LINES {
            self.log_line();
        }
        while self.shell_lines < FILL_SHELL_LINES {
            self.shell_lines(FILL_BATCH.min(FILL_SHELL_LINES - self.shell_lines))?;
            std::thread::sleep(FILL_PAUSE);
        }
        let until = Instant::now() + FILL_WAIT;
        loop {
            let state = app.state()?;
            let log = newest_log_line(&state).is_ok_and(|(n, _)| n + 1 >= self.log_lines);
            let shell = shell_screen(&state).is_ok_and(|(_, n)| n + 1 >= self.shell_lines);
            if log && shell {
                return Ok(());
            }
            ensure!(
                Instant::now() < until,
                "the app did not show the burst's last lines within {FILL_WAIT:?}: log {log:?}, \
                 shell {shell:?}"
            );
            std::thread::sleep(Duration::from_millis(250));
        }
    }

    /// Fails unless the list, the log tab and the shell tab are alive and data still reaches
    /// them: a churn pod is listed, the log tab and the shell's screen show lines newer than at
    /// the last sample, and a stream took the log lines. A tab that ended or stalled would leave
    /// the soak measuring an idle app.
    fn check_flowing(&self, state: &Value, seen: &mut Seen) -> Result<()> {
        ensure!(
            state["list"]["sync"] == "live",
            "the list is {}",
            state["list"]["sync"]
        );
        for (kind, status) in [("pod_logs", "streaming"), ("shell", "running")] {
            let tab =
                tab_of_kind(state, kind).with_context(|| format!("the {kind} tab is gone"))?;
            let now = &state["dock"]["tabs"][tab]["status"]["state"];
            ensure!(*now == status, "the {kind} tab is {now}, not {status}");
        }
        if let Some(name) = self
            .pool
            .len()
            .checked_sub(CHURN_SEEN_BACK)
            .and_then(|at| self.pool.get(at))
        {
            ensure!(
                row_names(state).contains(name),
                "the churn pod {name} is not in the list"
            );
        }
        ensure!(
            self.last_delivery.elapsed() < LOG_STREAM_GAP,
            "no log stream took a line for {LOG_STREAM_GAP:?}"
        );
        // Everything written a sample ago must have arrived by now, and the newest line must be
        // a new one.
        let (log_shown, _) = newest_log_line(state)?;
        ensure!(
            log_shown + 1 >= seen.log_written && seen.log_shown.is_none_or(|was| log_shown > was),
            "the log tab stopped receiving lines: it shows line {log_shown}, it showed {:?} a \
             sample ago, and {} were written by then",
            seen.log_shown,
            seen.log_written
        );
        let (_, shell_shown) = shell_screen(state)?;
        ensure!(
            shell_shown + 1 >= seen.shell_written
                && seen.shell_shown.is_none_or(|was| shell_shown > was),
            "the shell stopped printing: its screen shows line {shell_shown}, it showed {:?} a \
             sample ago, and {} were written by then",
            seen.shell_shown,
            seen.shell_written
        );
        *seen = Seen {
            log_written: self.log_lines,
            log_shown: Some(log_shown),
            shell_written: self.shell_lines,
            shell_shown: Some(shell_shown),
        };
        Ok(())
    }

    /// At the end of the warm-up, fails unless the log tab has dropped lines and the shell has
    /// printed more than its scrollback and screen hold: the buffers are at their caps.
    fn check_caps_reached(&self, state: &Value) -> Result<()> {
        let held = log_lines_held(state)?;
        let (_, newest_id) = newest_log_line(state)?;
        ensure!(
            held <= LOG_CAP_LINES as u64 && newest_id + 1 > held,
            "the log tab holds {held} lines of the {} it received: it has not reached its \
             {LOG_CAP_LINES}-line cap",
            newest_id + 1
        );
        let (rows, _) = shell_screen(state)?;
        ensure!(
            self.shell_lines > (SCROLLBACK_LINES + rows) as u64,
            "{} shell lines do not fill the {SCROLLBACK_LINES}-line scrollback and {rows} rows",
            self.shell_lines
        );
        Ok(())
    }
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

/// Fills the buffers, then feeds the app for `plan.soak` and reads its memory every
/// `plan.sample_every`.
fn soak(app: &App, fake: &FakeApiServer, plan: &Plan, out: &mut Outcome) -> Result<()> {
    let pid = app.pid();
    let mut feed = Feeder {
        fake,
        log: ContainerLog::new(NAMESPACE, WEB),
        exec: fake.last_exec().context("the shell's exec session")?,
        log_lines: 0,
        shell_lines: 0,
        churned: 0,
        pool: VecDeque::new(),
        last_delivery: Instant::now(),
    };
    let ran = feed.run(app, pid, plan, out);
    out.log_lines_written = Some(feed.log_lines);
    out.shell_lines_written = Some(feed.shell_lines);
    ran
}

impl Feeder<'_> {
    fn run(&mut self, app: &App, pid: u32, plan: &Plan, out: &mut Outcome) -> Result<()> {
        self.fill(app)?;
        let began = Instant::now();
        let mut next_sample = began;
        let mut next_churn = began;
        let (mut seen, mut caps_checked) = (Seen::default(), false);
        let mut ticks = 0u64;
        while began.elapsed() < plan.soak {
            let now = Instant::now();
            if now >= next_sample {
                out.samples.push(Sample {
                    secs: began.elapsed().as_secs_f64(),
                    rss_kib: rss_kib(pid)?,
                });
                let state = app.state()?;
                self.check_flowing(&state, &mut seen)?;
                if !caps_checked && began.elapsed() >= plan.warmup {
                    self.check_caps_reached(&state)?;
                    caps_checked = true;
                }
                next_sample += plan.sample_every;
            }
            if now >= next_churn {
                self.churn();
                next_churn += CHURN_EVERY;
            }
            self.log_line();
            if ticks.is_multiple_of(2) {
                self.shell_lines(1)?;
            }
            ticks += 1;
            std::thread::sleep(TICK);
        }
        out.samples.push(Sample {
            secs: began.elapsed().as_secs_f64(),
            rss_kib: rss_kib(pid)?,
        });
        // A short run may end before a sample fell after the warm-up.
        let state = app.state()?;
        self.check_flowing(&state, &mut seen)?;
        if !caps_checked {
            self.check_caps_reached(&state)?;
        }
        Ok(())
    }
}

/// The slope of the samples after the warm-up, checked against the bound.
fn judge(plan: &Plan, out: &mut Outcome) -> Result<()> {
    let trend = trend_after(&out.samples, plan.warmup.as_secs_f64())?;
    out.trend = Some(trend);
    check_bound(&trend, plan.max_slope_kib_per_min)
}

/// The whole run: launch, soak, judge, quit. Whatever it leaves is in `out`.
fn run(plan: &Plan, out: &mut Outcome) -> Result<()> {
    let cluster = TestCluster::fake(Options::default())?;
    let fake = cluster.fake_server().context("a fake cluster")?;
    let app = App::launch(
        AppOptions::new(&cluster.kubeconfig)
            .settings(&format!("log_buffer_lines = {LOG_CAP_LINES}\n")),
    )?;
    let setup = connect(&app, &cluster.context)
        .and_then(|_| open_live(&app, "pods", 1))
        .and_then(|_| open_tabs(&app));
    if let Err(error) = setup {
        app.mark_failing();
        return Err(error);
    }
    let verdict = soak(&app, fake, plan, out).and_then(|()| judge(plan, out));
    if let Err(error) = verdict {
        app.mark_failing();
        return Err(error);
    }
    app.quit()?;
    Ok(())
}

// covers the memory soak of docs/TESTING.md
#[test]
#[ignore = "app e2e soak: nightly, needs macOS with a GUI session (see docs/TESTING.md)"]
fn memory_stays_flat_under_churn_logs_and_a_shell() -> Result<()> {
    let plan = Plan::from_env()?;
    let mut out = Outcome::default();
    let ran = run(&plan, &mut out);
    // The first line only: an app error goes on with the whole state and log.
    let failure = ran
        .as_ref()
        .err()
        .and_then(|e| format!("{e:#}").lines().next().map(str::to_owned));
    let trend = out.trend.as_ref();
    let report = json!({
        "failure": failure,
        "soak_secs": plan.soak.as_secs(),
        "warmup_secs": plan.warmup.as_secs(),
        "sample_every_secs": plan.sample_every.as_secs(),
        "max_slope_kib_per_min": plan.max_slope_kib_per_min,
        "slope_kib_per_min": trend.map(|t| t.slope_kib_per_min),
        "tail_slope_kib_per_min": trend.map(|t| t.tail_slope_kib_per_min),
        "growth_kib": trend.map(|t| t.growth_kib),
        "slope_samples": trend.map(|t| t.samples),
        "log_lines_written": out.log_lines_written,
        "shell_lines_written": out.shell_lines_written,
        "samples": out
            .samples
            .iter()
            .map(|s| json!({"secs": s.secs, "rss_kib": s.rss_kib}))
            .collect::<Vec<_>>(),
    });
    eprintln!("memory soak: {report}");
    let written = std::env::var_os("FLINT_E2E_SOAK_REPORT")
        .map_or(Ok(()), |path| std::fs::write(path, format!("{report:#}\n")));
    if let Err(error) = ran {
        if let Err(write_error) = written {
            eprintln!("memory soak: the report was not written: {write_error}");
        }
        return Err(error);
    }
    written.context("writing the report")
}
