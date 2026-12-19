//! UP-26: the whole app with 10,000 pods and a burst of 200 deletes, on the fake API server.
//! `FLINT_E2E_LOAD_PODS` sets the pod count (default 10,000) and `FLINT_E2E_LOAD_SOAK_SECS` adds
//! a soak with a log tab following (default 0, none); `scripts/benchmark.sh` sets both.
//!
//! Nightly only (`macos-load` in `memory.yml`): the PR and master suite skips it by name. It
//! records its numbers and fails only on a gross regression: a round-trip over the live-list
//! latency bound in docs/TESTING.md, or a burst input latency over its own bound (`FLINT_TEST_INPUT_LATENCY_MS`). Memory is recorded, not
//! gated. Input latency is the time `press_key` takes, which dispatches the key and draws the
//! window before it answers: the time from an input to the next rendered frame. Set `FLINT_E2E_LOAD_REPORT`
//! to a path to keep the numbers as JSON, written for a failed burst too.

use std::io::{Read as _, Write as _};
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant};

use anyhow::{Context as _, Result, bail, ensure};
use flint_e2e::app::{App, AppOptions, WAIT};
use flint_e2e::backend::TestCluster;
use flint_e2e::fake_api::{ContainerLog, Options};
use serde_json::{Value, json};

use crate::support::*;

const DEFAULT_PODS: usize = 10_000;
const BURST: usize = 200;
const NAMESPACE: &str = "demo";
/// Keys sent after the burst, so the input latency has samples whatever the burst's length.
const QUIET_KEYS: usize = 100;
/// Fewest keys that must get through during the burst, or the burst's input latency is unmeasured.
const MIN_BURST_KEYS: usize = 3;
/// How long the quiet keys may take in all, so a slow app fails with a report, not a job timeout.
const QUIET_DEADLINE: Duration = Duration::from_secs(60);
/// The keys the input latency is measured with: the list cursor and scrolling. Whether the list
/// handles one does not matter; the window draws a frame after each either way.
const KEYS: [&str; 4] = ["down", "down", "pagedown", "up"];
/// A pod of the fixtures with a log, followed during the soak.
const LOGGED_POD: &str = "web-69c6f74b8b-qv4xv";
const SOAK_LINE_EVERY: Duration = Duration::from_millis(100);
const SOAK_SAMPLE_EVERY: Duration = Duration::from_secs(10);
/// How often the app's memory is read during the burst.
const RSS_SAMPLE_EVERY: Duration = Duration::from_millis(50);

/// How many pods the run generates: `FLINT_E2E_LOAD_PODS`, more than the burst deletes.
pub(crate) fn pods_to_generate() -> Result<usize> {
    let pods = env_number("FLINT_E2E_LOAD_PODS")?.map_or(DEFAULT_PODS, |n| n as usize);
    ensure!(
        pods > BURST,
        "FLINT_E2E_LOAD_PODS is {pods}; it must exceed the {BURST} pods the burst deletes"
    );
    Ok(pods)
}

/// A whole number from the environment variable `name`, if it is set.
pub(crate) fn env_number(name: &str) -> Result<Option<u64>> {
    std::env::var(name)
        .ok()
        .map(|v| {
            v.parse()
                .with_context(|| format!("{name} is not a whole number: {v}"))
        })
        .transpose()
}

fn pod_name(index: usize) -> String {
    format!("load-{index:05}")
}

pub(crate) fn copy_tree(from: &Path, to: &Path) -> Result<()> {
    std::fs::create_dir_all(to)?;
    for entry in std::fs::read_dir(from)? {
        let entry = entry?;
        let target = to.join(entry.file_name());
        if entry.file_type()?.is_dir() {
            copy_tree(&entry.path(), &target)?;
        } else {
            std::fs::copy(entry.path(), target)?;
        }
    }
    Ok(())
}

/// Adds [`PODS`] rows to the pods table of the fixtures at `root`. In the fixtures rather than
/// through `FakeApiServer::add_pod`, whose scan of the rows makes 10,000 calls take minutes.
pub(crate) fn add_generated_pods(root: &Path, pods: usize) -> Result<()> {
    let path = root.join("tables/core/v1/pods.json");
    let mut table: Value = serde_json::from_str(&std::fs::read_to_string(&path)?)?;
    let rows = table["rows"].as_array_mut().context("the pods table")?;
    let mut template = rows
        .iter()
        .find(|r| r["object"]["metadata"]["namespace"] == NAMESPACE && r["cells"][2] == "Running")
        .context("a running pod to copy")?
        .clone();
    if let Some(metadata) = template["object"]["metadata"].as_object_mut() {
        metadata.remove("annotations");
    }
    rows.extend((0..pods).map(|index| {
        let mut row = template.clone();
        row["cells"][0] = pod_name(index).into();
        row["object"]["metadata"]["name"] = pod_name(index).into();
        row["object"]["metadata"]["uid"] = format!("00000000-0000-4000-8000-{index:012}").into();
        row
    }));
    std::fs::write(path, table.to_string())?;
    Ok(())
}

/// The live-list latency bound of docs/TESTING.md: 2 s, 5 s under `CI`, or
/// `FLINT_TEST_LATENCY_MS`.
fn latency_bound() -> Duration {
    let ms = std::env::var("FLINT_TEST_LATENCY_MS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(if std::env::var_os("CI").is_some() {
            5000
        } else {
            2000
        });
    Duration::from_millis(ms)
}

/// The bound on the p95 of one key's latency: 500 ms, 1.5 s under `CI`, or
/// `FLINT_TEST_INPUT_LATENCY_MS`. Tighter than [`latency_bound`], which is for a whole live-list
/// round-trip: a key press only draws one frame.
fn input_latency_bound() -> Duration {
    let ms = std::env::var("FLINT_TEST_INPUT_LATENCY_MS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(if std::env::var_os("CI").is_some() {
            1500
        } else {
            500
        });
    Duration::from_millis(ms)
}

/// The resident memory of process `pid`, in KiB.
pub(crate) fn rss_kib(pid: u32) -> Result<u64> {
    let out = std::process::Command::new("ps")
        .args(["-o", "rss=", "-p", &pid.to_string()])
        .output()?;
    String::from_utf8_lossy(&out.stdout)
        .trim()
        .parse()
        .with_context(|| format!("the resident memory of process {pid}"))
}

/// The sample at `percent` of `sorted` in microseconds, if there is one.
fn percentile_us(sorted: &[Duration], percent: usize) -> Option<u64> {
    let last = sorted.len().checked_sub(1)?;
    Some(sorted[last * percent / 100].as_micros() as u64)
}

/// Presses a key and returns how long the app took to answer, that is, to draw the frame after it.
fn key_latency(app: &App, index: usize) -> Result<Duration> {
    let sent = Instant::now();
    app.press_key(KEYS[index % KEYS.len()])?;
    Ok(sent.elapsed())
}

/// The app's state, or an error once `limit` has passed. On its own connection because
/// [`App::state`] may wait a minute, longer than the time this test has left.
fn state_within(app: &App, limit: Duration) -> Result<Value> {
    let deadline = Instant::now() + limit;
    let mut stream = UnixStream::connect(app.config_dir().join("automation.sock"))?;
    stream.set_write_timeout(Some(limit))?;
    stream.write_all(b"{\"id\":0,\"cmd\":\"state\",\"args\":null}\n")?;
    let mut answer = Vec::new();
    let mut chunk = [0; 64 * 1024];
    loop {
        let left = deadline
            .checked_duration_since(Instant::now())
            .filter(|left| !left.is_zero())
            .with_context(|| format!("no answer to state within {limit:?}"))?;
        stream.set_read_timeout(Some(left))?;
        let read = stream
            .read(&mut chunk)
            .with_context(|| format!("no answer to state within {limit:?}"))?;
        ensure!(read > 0, "the app closed the connection during state");
        answer.extend_from_slice(&chunk[..read]);
        if chunk[..read].contains(&b'\n') {
            break;
        }
    }
    let mut response: Value = serde_json::from_slice(&answer)?;
    ensure!(response["ok"] == true, "state: {}", response["error"]);
    Ok(response["result"].take())
}

/// Polls the app until the burst is over and the list shows `after` rows, within [`WAIT`] of
/// `started`, adding every round-trip to `round_trips`.
fn await_convergence(
    app: &App,
    after: usize,
    burst_done: &AtomicBool,
    started: Instant,
    round_trips: &mut Vec<Duration>,
) -> Result<Value> {
    let mut last_seen = (Value::Null, Value::Null);
    loop {
        let Some(left) = WAIT
            .checked_sub(started.elapsed())
            .filter(|left| !left.is_zero())
        else {
            bail!(
                "the list did not converge to {after} rows within {WAIT:?}; last saw total {}, \
                 shown {}",
                last_seen.0,
                last_seen.1
            );
        };
        let sent = Instant::now();
        let state = state_within(app, left);
        round_trips.push(sent.elapsed());
        let state = state?;
        let list = &state["list"];
        last_seen = (list["total"].clone(), list["shown"].clone());
        // A state that arrives after the deadline is too late, whatever it says.
        if started.elapsed() < WAIT
            && burst_done.load(Ordering::Acquire)
            && list["total"] == after
            && list["shown"] == after
        {
            return Ok(state);
        }
    }
}

/// What the converged list must show once the deleted pods are gone.
fn check_converged(state: &Value) -> Result<()> {
    ensure!(
        state["list"]["sync"] == "live",
        "the list is {} after the burst",
        state["list"]["sync"]
    );
    let deleted_listed = row_names(state).iter().any(|name| {
        name.strip_prefix("load-")
            .and_then(|n| n.parse::<usize>().ok())
            .is_some_and(|n| n < BURST)
    });
    ensure!(!deleted_listed, "a deleted pod is still listed");
    Ok(())
}

/// The number of the newest soak line the first dock tab shows.
fn newest_soak_line(state: &Value) -> Result<u64> {
    state["dock"]["tabs"][0]["logs"]["last_lines"]
        .as_array()
        .and_then(|lines| lines.iter().rev().find_map(|l| l["text"].as_str()))
        .and_then(|text| text.strip_prefix("INFO soak line "))
        .and_then(|n| n.parse().ok())
        .context("a soak line among the log tab's newest lines")
}

/// Opens a log tab on a pod and follows it for `soak` while a line arrives every
/// [`SOAK_LINE_EVERY`], reading the app's memory every [`SOAK_SAMPLE_EVERY`].
fn soak_with_log_tab(
    app: &App,
    fake: &flint_e2e::fake_api::FakeApiServer,
    pid: u32,
    soak: Duration,
) -> Result<Value> {
    app.select_row(Some(NAMESPACE), LOGGED_POD)?;
    app.wait_for("/detail/name", Equals(LOGGED_POD.into()))?;
    app.wait_for("/detail/fetch", Equals("loaded".into()))?;
    app.dispatch("detail::OpenLogs", Value::Null)?;
    app.wait_for("/dock/tabs/0/status/state", Equals("streaming".into()))?;
    let log = ContainerLog::new(NAMESPACE, LOGGED_POD);
    let rss_start = rss_kib(pid)?;
    let (mut peak, mut written) = (rss_start, 0u64);
    // The newest line number the tab showed at the last sample, and how many lines had been
    // written then: the tab must have caught up with those by the next sample.
    let mut written_at_sample = 0u64;
    let end = Instant::now() + soak;
    let mut next_sample = Instant::now() + SOAK_SAMPLE_EVERY;
    while Instant::now() < end {
        fake.append_log(&log, &format!("INFO soak line {written}"));
        written += 1;
        if Instant::now() >= next_sample {
            peak = peak.max(rss_kib(pid)?);
            let shown = newest_soak_line(&app.state()?)?;
            // A log that stopped (a reconnect that ended in an error, say) fails the soak
            // instead of recording the memory of an idle tab.
            ensure!(
                shown + 1 >= written_at_sample,
                "the log tab stopped receiving lines: it shows line {shown}, and {written_at_sample} \
                 were written a sample ago"
            );
            written_at_sample = written;
            next_sample += SOAK_SAMPLE_EVERY;
        }
        std::thread::sleep(SOAK_LINE_EVERY);
    }
    let shown = newest_soak_line(&app.state()?)?;
    ensure!(
        shown + 1 >= written_at_sample,
        "the log tab stopped receiving lines: it shows line {shown}, and {written_at_sample} \
         were written a sample ago"
    );
    let rss_end = rss_kib(pid)?;
    Ok(json!({
        "rss_start_kib": rss_start,
        "rss_end_kib": rss_end,
        "rss_peak_kib": peak.max(rss_end),
        "log_lines_written": written,
    }))
}

// covers UP-26
#[test]
#[ignore = "app e2e load test: nightly, needs macOS with a GUI session (see docs/TESTING.md)"]
fn up_26_large_list_stays_responsive() -> Result<()> {
    let fixtures = tempfile::tempdir()?;
    let options = Options::default();
    copy_tree(&options.fixtures, fixtures.path())?;
    let generated = pods_to_generate()?;
    let soak = Duration::from_secs(env_number("FLINT_E2E_LOAD_SOAK_SECS")?.unwrap_or(0));
    add_generated_pods(fixtures.path(), generated)?;
    let cluster = TestCluster::fake(Options {
        fixtures: fixtures.path().to_owned(),
        ..options
    })?;
    let fake = cluster.fake_server().context("a fake cluster")?;
    let before = fake.rows(&fake.gvr("pods")).len();
    ensure!(before >= generated, "only {before} pods were served");
    let after = before - BURST;

    let app = App::launch(AppOptions::new(&cluster.kubeconfig))?;
    // From process spawn, not from the harness's own set-up. The launch ends when the app
    // answers a request, not when its socket first accepts a connection.
    let launching = app.spawned_at();
    app.state()?;
    let launched_in = launching.elapsed();
    connect(&app, &cluster.context)?;
    let opening = Instant::now();
    app.open_view("pods")?;
    app.wait_for("/list/total", Equals(before.into()))?;
    app.wait_for("/list/sync", Equals("live".into()))?;
    let opened_in = opening.elapsed();
    // Process start to a live list of every pod: launch, connect, discovery and the first list.
    let cold_start_in = launching.elapsed();
    let pid = app.pid();
    let rss_before = rss_kib(pid)?;

    // Every round-trip from the first delete until the list shows the new count.
    let burst_done = AtomicBool::new(false);
    let sampling_done = AtomicBool::new(false);
    let rss_peak = AtomicU64::new(rss_before);
    let rss_samples = AtomicU64::new(0);
    let burst_started = Instant::now();
    let mut round_trips = Vec::new();
    let mut burst_keys = Vec::new();
    let mut burst_key_error = None;
    let outcome = std::thread::scope(|scope| -> Result<Value> {
        scope.spawn(|| {
            for index in 0..BURST {
                fake.force_delete_pod(NAMESPACE, &pod_name(index));
            }
            burst_done.store(true, Ordering::Release);
        });
        scope.spawn(|| {
            while !sampling_done.load(Ordering::Acquire) {
                if let Ok(rss) = rss_kib(pid) {
                    rss_peak.fetch_max(rss, Ordering::Relaxed);
                    rss_samples.fetch_add(1, Ordering::Relaxed);
                }
                std::thread::sleep(RSS_SAMPLE_EVERY);
            }
        });
        let keys = scope.spawn(|| {
            let mut latencies = Vec::new();
            let mut error = None;
            while !sampling_done.load(Ordering::Acquire) {
                match key_latency(&app, latencies.len()) {
                    Ok(latency) => latencies.push(latency),
                    Err(e) => {
                        error = Some(format!("{e:#}"));
                        break;
                    }
                }
            }
            (latencies, error)
        });
        let outcome = await_convergence(&app, after, &burst_done, burst_started, &mut round_trips);
        sampling_done.store(true, Ordering::Release);
        match keys.join() {
            Ok((latencies, error)) => {
                burst_keys = latencies;
                burst_key_error = error;
            }
            Err(_) => burst_key_error = Some("the key thread panicked".to_owned()),
        }
        outcome
    });
    // Convergence and memory are read before the quiet keys, which would add to both.
    let converged_in = burst_started.elapsed();
    let rss_after = rss_kib(pid).ok();
    let rss_peak = rss_after.map_or(rss_peak.load(Ordering::Relaxed), |rss| {
        rss.max(rss_peak.load(Ordering::Relaxed))
    });
    // Keys on the converged list, reported on their own: fast replies here must not hide slow
    // ones during the burst. Under a deadline, so the report is written before a job timeout.
    let mut quiet_keys = Vec::new();
    let mut quiet_error = None;
    let quiet_started = Instant::now();
    for index in 0..QUIET_KEYS {
        if quiet_started.elapsed() > QUIET_DEADLINE {
            quiet_error = Some(format!(
                "only {} of {QUIET_KEYS} quiet keys were answered in {QUIET_DEADLINE:?}",
                quiet_keys.len()
            ));
            break;
        }
        match key_latency(&app, index) {
            Ok(latency) => quiet_keys.push(latency),
            Err(e) => {
                quiet_error = Some(format!("a quiet key failed: {e:#}"));
                break;
            }
        }
    }
    burst_keys.sort();
    quiet_keys.sort();

    round_trips.sort();
    let slowest = round_trips.last().copied();
    let bound = latency_bound();
    let input_bound = input_latency_bound();
    let burst_verdict = outcome
        .and_then(|state| check_converged(&state))
        .and_then(|()| match &burst_key_error {
            Some(error) => bail!("a key sent during the burst failed: {error}"),
            None => Ok(()),
        })
        .and_then(|()| {
            ensure!(
                burst_keys.len() >= MIN_BURST_KEYS,
                "only {} keys were answered during the burst, fewer than {MIN_BURST_KEYS}",
                burst_keys.len()
            );
            let p95 = percentile_us(&burst_keys, 95).context("a burst input latency")?;
            ensure!(
                p95 <= input_bound.as_micros() as u64,
                "the p95 input latency during the burst was {p95} us, over the {input_bound:?} bound"
            );
            let max = *burst_keys.last().context("a burst input latency")?;
            ensure!(
                max <= bound,
                "the slowest key during the burst took {max:?}, over the {bound:?} bound"
            );
            Ok(())
        })
        .and_then(|()| match &quiet_error {
            Some(error) => bail!("{error}"),
            None => Ok(()),
        })
        .and_then(|()| {
            let slowest = slowest.context("a round-trip")?;
            ensure!(
                slowest <= bound,
                "the slowest round-trip took {slowest:?}, over the {bound:?} bound"
            );
            Ok(())
        });
    // The soak only runs after a good burst: its memory means nothing on a broken run.
    let soaked = if burst_verdict.is_ok() && !soak.is_zero() {
        Some(soak_with_log_tab(&app, fake, pid, soak))
    } else {
        None
    };
    let verdict = burst_verdict.and_then(|()| match &soaked {
        Some(Err(e)) => Err(anyhow::anyhow!("{e:#}")),
        _ => Ok(()),
    });
    // The first line only: an app error goes on with the whole state and log.
    let failure = verdict
        .as_ref()
        .err()
        .and_then(|e| format!("{e:#}").lines().next().map(str::to_owned));
    let report = json!({
        "pods": before,
        "deleted": BURST,
        "failure": failure,
        "app_launch_ms": launched_in.as_millis() as u64,
        "cold_start_ms": cold_start_in.as_millis() as u64,
        "list_opened_ms": opened_in.as_millis() as u64,
        "converged_ms": converged_in.as_millis() as u64,
        "round_trips": round_trips.len(),
        "round_trip_p50_us": percentile_us(&round_trips, 50),
        "round_trip_p99_us": percentile_us(&round_trips, 99),
        "round_trip_max_us": slowest.map(|d| d.as_micros() as u64),
        "round_trip_bound_ms": bound.as_millis() as u64,
        "burst_keys": burst_keys.len(),
        "burst_key_error": burst_key_error,
        "burst_input_p50_us": percentile_us(&burst_keys, 50),
        "burst_input_p95_us": percentile_us(&burst_keys, 95),
        "burst_input_max_us": burst_keys.last().map(|d| d.as_micros() as u64),
        "input_p95_bound_ms": input_bound.as_millis() as u64,
        "quiet_keys": quiet_keys.len(),
        "quiet_key_error": quiet_error,
        "quiet_input_p50_us": percentile_us(&quiet_keys, 50),
        "quiet_input_p95_us": percentile_us(&quiet_keys, 95),
        "quiet_input_max_us": quiet_keys.last().map(|d| d.as_micros() as u64),
        "rss_before_burst_kib": rss_before,
        "rss_peak_during_burst_kib": rss_peak,
        "rss_samples_during_burst": rss_samples.load(Ordering::Relaxed),
        "rss_after_burst_kib": rss_after,
        "soak_secs": soak.as_secs(),
        "soak": soaked.as_ref().and_then(|s| s.as_ref().ok()),
        // The automation channel has no frame-time probe yet, so list scroll is not measured.
        "scroll_frame_ms": null,
    });
    eprintln!("UP-26 load: {report}");
    let written = std::env::var_os("FLINT_E2E_LOAD_REPORT")
        .map_or(Ok(()), |path| std::fs::write(path, format!("{report:#}\n")));
    if let Err(error) = verdict {
        if let Err(write_error) = written {
            eprintln!("UP-26 load: the report was not written: {write_error}");
        }
        app.mark_failing();
        return Err(error);
    }
    written?;
    app.quit()?;
    Ok(())
}
