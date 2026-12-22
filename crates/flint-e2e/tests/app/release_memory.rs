//! The memory of a release build with a large pod list (docs/BENCHMARK.md, "Release build").
//!
//! The automation channel refuses `--release`, so this binary is never driven. It is started the
//! way a person would start it, with a scratch config and home, on the fake API server, and with
//! `FLINT_CLUSTER` and `FLINT_VIEW` (in every build) naming the Pods view. Its memory is read from
//! outside with the system's process counters, and what it did is read from what it leaves
//! outside: its saved UI state and the fake server's request log.
//!
//! It builds the app with `--release`, which no routine run should pay for, so it does nothing
//! unless named: `-- --ignored release_memory --nocapture`, or `scripts/benchmark.sh --profile
//! release`. `FLINT_E2E_LOAD_PODS` sets the pod count (default 10,000), `FLINT_E2E_RELEASE_SECS`
//! how long the list stays open (default 600) and `FLINT_E2E_LOAD_REPORT` a file for the numbers.

use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use anyhow::{Context as _, Result, bail, ensure};
use flint_e2e::app::WAIT;
use flint_e2e::backend::TestCluster;
use flint_e2e::binaries;
use flint_e2e::fake_api::{FakeApiServer, Gvr, Options, RequestRecord, Verb, WatchStep};
use flint_e2e::scratch::Scratch;
use serde_json::{Value, json};

use crate::load::{add_generated_pods, copy_tree, env_number, pods_to_generate, rss_kib};

const SAMPLE_EVERY: Duration = Duration::from_secs(1);
/// The first figure is read this long after the pods watch opened.
const FIRST_READING: Duration = Duration::from_secs(60);
const DEFAULT_HOLD: Duration = Duration::from_secs(600);

/// The release app, killed when dropped: nothing else can ask it to quit.
struct ReleaseApp(Child);

impl Drop for ReleaseApp {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

impl ReleaseApp {
    /// Starts `binary` on `cluster`'s Pods view, seeing nothing but the fake server: its own
    /// kubeconfig, config directory and home, and no `FLINT_*` variable of this process.
    fn launch(binary: &Path, cluster: &TestCluster, scratch: &Scratch) -> Result<ReleaseApp> {
        let mut command = Command::new(binary);
        for (key, _) in std::env::vars_os() {
            if key.to_string_lossy().starts_with("FLINT_") {
                command.env_remove(key);
            }
        }
        let child = command
            .env("KUBECONFIG", &cluster.kubeconfig)
            .env("FLINT_CONFIG_DIR", scratch.config_dir())
            .env("HOME", scratch.home())
            .env("FLINT_CLUSTER", &cluster.context)
            .env("FLINT_VIEW", "pods")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(std::fs::File::create(scratch.path().join("flint.log"))?)
            .spawn()
            .with_context(|| format!("starting {}", binary.display()))?;
        Ok(ReleaseApp(child))
    }

    fn check_running(&mut self, scratch: &Scratch) -> Result<()> {
        if let Some(status) = self.0.try_wait()? {
            let log = std::fs::read_to_string(scratch.path().join("flint.log"))?;
            bail!("the app ended early ({status}). Its log:\n{log}");
        }
        Ok(())
    }
}

/// The physical footprint of process `pid` in KiB: what Activity Monitor calls Memory.
fn footprint_kib(pid: u32) -> Result<u64> {
    // SAFETY: an all-zero rusage_info_v0 is valid: it holds only integers.
    let mut info: libc::rusage_info_v0 = unsafe { std::mem::zeroed() };
    // SAFETY: the flavor names the struct `info` is, and `info` outlives the call.
    let result = unsafe {
        libc::proc_pid_rusage(
            libc::pid_t::try_from(pid)?,
            libc::RUSAGE_INFO_V0,
            (&raw mut info).cast(),
        )
    };
    if result != 0 {
        return Err(std::io::Error::last_os_error()).context("proc_pid_rusage on the app");
    }
    Ok(info.ri_phys_footprint / 1024)
}

/// Whether the command line names this test: a plain `--ignored` run does not build a release.
fn asked_for() -> bool {
    std::env::args()
        .skip(1)
        .any(|arg| arg.contains("release_memory"))
}

/// What `program` prints, for the report's description of the machine.
fn output(program: &str, args: &[&str]) -> Result<String> {
    let out = Command::new(program)
        .args(args)
        .output()
        .with_context(|| format!("running {program}"))?;
    ensure!(out.status.success(), "{program} {args:?}: {}", out.status);
    Ok(String::from_utf8_lossy(&out.stdout).trim().to_owned())
}

/// The kind last open on `context`, from the UI state the app saved.
fn saved_view(scratch: &Scratch, context: &str) -> Result<Option<String>> {
    let text = std::fs::read_to_string(scratch.config_dir().join("state.toml"))
        .context("the app saved no UI state")?;
    let state: toml::Table = text.parse()?;
    Ok(state
        .get("last_views")
        .and_then(|views| views.get(context))
        .and_then(|kind| kind.as_str())
        .map(str::to_owned))
}

/// Proves from outside that the app holds the whole pod list: ends its watches, and checks that
/// each goes on from a resource version. The app has one only once a list is complete; until
/// then it would list again.
fn check_synced(fake: &FakeApiServer, pods: &Gvr) -> Result<()> {
    let seen = fake.arrivals().len();
    let ended = fake.send_watch(pods, WatchStep::End);
    ensure!(ended > 0, "the app has no watch on pods open");
    let deadline = Instant::now() + WAIT;
    loop {
        let requests: Vec<RequestRecord> = fake
            .arrivals()
            .into_iter()
            .skip(seen)
            .filter(|r| r.is_about(pods) && matches!(r.verb, Verb::List | Verb::Watch))
            .collect();
        for request in &requests {
            let query = request.parsed_query();
            ensure!(
                request.verb == Verb::Watch
                    && !query.send_initial_events
                    && query.resource_version.is_some(),
                "the app had not finished listing pods: {request}"
            );
        }
        if requests.len() >= ended {
            return Ok(());
        }
        ensure!(
            Instant::now() < deadline,
            "{} of {ended} pods watches resumed within {WAIT:?}",
            requests.len()
        );
        std::thread::sleep(Duration::from_millis(50));
    }
}

#[test]
#[ignore = "benchmark: builds the app with --release, needs macOS with a GUI session"]
fn release_build_with_a_large_list() -> Result<()> {
    if !asked_for() {
        eprintln!("skipped: the release benchmark runs only when named (release_memory)");
        return Ok(());
    }
    let hold = env_number("FLINT_E2E_RELEASE_SECS")?.map_or(DEFAULT_HOLD, Duration::from_secs);
    ensure!(
        hold >= FIRST_READING,
        "FLINT_E2E_RELEASE_SECS must be at least {}",
        FIRST_READING.as_secs()
    );
    let binary = binaries::release_app()?;
    let fixtures = tempfile::tempdir()?;
    let options = Options::default();
    copy_tree(&options.fixtures, fixtures.path())?;
    let generated = pods_to_generate()?;
    add_generated_pods(fixtures.path(), generated)?;
    let cluster = TestCluster::fake(Options {
        fixtures: fixtures.path().to_owned(),
        ..options
    })?;
    let fake = cluster.fake_server().context("a fake cluster")?;
    let pods = fake.gvr("pods");
    let served = fake.rows(&pods).len();
    ensure!(served >= generated, "only {served} pods were served");

    let scratch = Scratch::new()?;
    scratch.write_settings("")?;
    let mut app = ReleaseApp::launch(&binary, &cluster, &scratch)?;
    let pid = app.0.id();
    let launched = Instant::now();
    while fake.open_watches(&pods) == 0 {
        app.check_running(&scratch)?;
        ensure!(launched.elapsed() < WAIT, "no pods watch within {WAIT:?}");
        std::thread::sleep(Duration::from_millis(50));
    }

    let opened = Instant::now();
    let mut first = None;
    let mut peak = 0;
    let mut samples = Vec::new();
    while opened.elapsed() < hold {
        app.check_running(&scratch)?;
        let (secs, rss) = (opened.elapsed().as_secs(), rss_kib(pid)?);
        peak = peak.max(rss);
        if first.is_none() && opened.elapsed() >= FIRST_READING {
            first = Some((rss, footprint_kib(pid)?));
        }
        if samples.len() as u64 * 30 <= secs {
            samples.push(json!({"secs": secs, "rss_kib": rss}));
        }
        std::thread::sleep(SAMPLE_EVERY);
    }
    let (rss_end, footprint_end) = (rss_kib(pid)?, footprint_kib(pid)?);
    // A hold of exactly the first reading's length ends on it.
    let (rss_first, footprint_first) = first.unwrap_or((rss_end, footprint_end));

    // Only now: ending the watches is a change the app reacts to.
    check_synced(fake, &pods)?;
    let view = saved_view(&scratch, &cluster.context)?;
    ensure!(
        view.as_deref() == Some("pods"),
        "the app's last open view is {view:?}, not pods"
    );
    app.check_running(&scratch)?;

    let report: Value = json!({
        "pods": served,
        "app_version": output(&binary.to_string_lossy(), &["--version"])?,
        "cargo_profile": "release",
        "automation": false,
        "cpu": output("sysctl", &["-n", "machdep.cpu.brand_string"])?,
        "ram_bytes": output("sysctl", &["-n", "hw.memsize"])?.parse::<u64>()?,
        "os": output("sw_vers", &["-productVersion"])?,
        "rustc": output("rustc", &["--version"])?,
        "first_reading_secs": FIRST_READING.as_secs(),
        "rss_first_kib": rss_first,
        "footprint_first_kib": footprint_first,
        "hold_secs": hold.as_secs(),
        "rss_end_kib": rss_end,
        "footprint_end_kib": footprint_end,
        "rss_peak_kib": peak.max(rss_end),
        "samples": samples,
    });
    eprintln!("release memory: {report}");
    if let Some(path) = std::env::var_os("FLINT_E2E_LOAD_REPORT") {
        std::fs::write(path, format!("{report:#}\n"))?;
    }
    Ok(())
}
