//! Command-line entry point of the V2 workspace-animation probe.
//!
//! The probe owns the DirectComposition overlay, spawns the fixture
//! helper, dispatches one scenario and writes a JSON report. It is bounded
//! by an independent watchdog thread and polls the emergency cancel key
//! (ESC) through the shared message pump.
//!
//! Exit codes: `0` success, `1` failure or unimplemented scenario, `2`
//! cancelled, `3` watchdog.

use std::{
  env,
  path::PathBuf,
  process::{self, Child, Command},
  thread,
  time::{Duration, Instant},
};

use anyhow::{Context, Result};
use serde_json::{json, Value};
use windows::Win32::{
  Foundation::RECT, System::Threading::GetCurrentProcessId,
};
use workspace_animation_v2::{
  compose::{self, ComApartment, Overlay},
  fixtures::{self, WM_FIXTURE_QUIT},
  metrics::Qpc,
  report::{Environment, Report, Status},
  scenario::{self, Options},
};

/// Successful run.
const EXIT_OK: i32 = 0;

/// Failed run (including scenarios that are not implemented yet).
const EXIT_ERROR: i32 = 1;

/// Run cancelled with the emergency cancel key.
const EXIT_CANCELLED: i32 = 2;

/// Run terminated by the watchdog.
const EXIT_WATCHDOG: i32 = 3;

/// Time the helper gets to create its fixture windows.
const HELPER_START_TIMEOUT: Duration = Duration::from_secs(10);

/// Time the helper gets to shut down before it is killed.
const HELPER_SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(2);

fn main() {
  let code = match run() {
    Ok(code) => code,
    Err(err) => {
      eprintln!("wa2-probe: {err:#}");
      EXIT_ERROR
    }
  };

  process::exit(code);
}

fn run() -> Result<i32> {
  let options = Options::parse_from(env::args().skip(1))
    .context("parse command line")?;
  let _com = ComApartment::new().context("initialize COM")?;
  let qpc = Qpc::new().context("initialize QPC")?;
  let environment = Environment::collect();
  let options_json =
    serde_json::to_value(&options).context("serialize options")?;

  // Hard safety net: the probe never outlives its watchdog, so a stuck
  // composition or message loop cannot leave windows on the desktop.
  let watchdog = options.watchdog;
  thread::spawn(move || {
    thread::sleep(watchdog);
    eprintln!("wa2-probe: watchdog expired after {watchdog:?}");
    process::exit(EXIT_WATCHDOG);
  });

  let area = fixtures::test_area(options.fullscreen)
    .context("compute test area")?;

  // Overlay first: if it cannot be created, no helper is ever started.
  let overlay = match Overlay::create(area) {
    Ok(overlay) => overlay,
    Err(err) => {
      let report = Report::failed(
        options.scenario,
        environment,
        options_json,
        format!("overlay host: {err:#}"),
      );
      return finish(report, &options, EXIT_ERROR);
    }
  };

  let mut helper = match HelperProcess::spawn(&options, area) {
    Ok(helper) => helper,
    Err(err) => {
      drop(overlay);
      let report = Report::failed(
        options.scenario,
        environment,
        options_json,
        format!("fixture helper: {err:#}"),
      );
      return finish(report, &options, EXIT_ERROR);
    }
  };

  // The scenario pumps the overlay and polls ESC itself; check it once
  // before and once after the run so a press around the scenario is not
  // lost.
  let cancelled_before = compose::pump_messages();

  let payload: Result<Value> = if cancelled_before {
    Ok(json!({
      "status": "cancelled",
      "notes": ["emergency cancel key pressed before the scenario started"],
    }))
  } else {
    let started = qpc.now();
    let payload = scenario::run(&options, &environment);
    eprintln!(
      "wa2-probe: scenario {} finished in {:.1} ms",
      options.scenario.as_str(),
      qpc.elapsed_ms(started)
    );
    payload
  };
  let cancelled_after = compose::pump_messages();

  let mut report = match payload {
    Ok(value) => Report::from_payload(
      options.scenario,
      environment.clone(),
      options_json.clone(),
      value,
    ),
    Err(err) => Report::failed(
      options.scenario,
      environment.clone(),
      options_json.clone(),
      format!("scenario failed: {err:#}"),
    ),
  };

  if cancelled_after && report.status != Status::Cancelled {
    report.push_note(json!(
      "emergency cancel key pressed while the scenario ran"
    ));
  }

  if !helper.is_alive() {
    report
      .push_note(json!("fixture helper exited before the run finished"));
    if matches!(report.status, Status::Ok | Status::NotImplemented) {
      report.status = Status::Failed;
    }
  }

  // Tear down on the owner thread before the report is written.
  drop(overlay);
  drop(helper);

  let code = match report.status {
    Status::Ok => EXIT_OK,
    Status::Cancelled => EXIT_CANCELLED,
    Status::Failed | Status::NotImplemented => EXIT_ERROR,
  };

  finish(report, &options, code)
}

/// Writes the report and maps its status to an exit code.
fn finish(report: Report, options: &Options, code: i32) -> Result<i32> {
  let status = report.status;

  if let Err(err) = report.write_json(&options.out) {
    eprintln!("wa2-probe: write report: {err:#}");
    return Ok(EXIT_ERROR);
  }

  println!(
    "wa2-probe: report written to {} (status {status:?})",
    options.out.display()
  );

  Ok(code)
}

/// Fixture helper process and the windows it owns.
struct HelperProcess {
  child: Child,
  windows: Vec<windows::Win32::Foundation::HWND>,
}

impl HelperProcess {
  /// Spawns `wa2-helper.exe` and waits until it created all fixture
  /// windows.
  fn spawn(options: &Options, area: RECT) -> Result<Self> {
    let executable = helper_path()?;
    let expected =
      usize::try_from(options.windows.max(1)).unwrap_or(usize::MAX);

    // SAFETY: `GetCurrentProcessId` has no preconditions.
    let probe_pid = unsafe { GetCurrentProcessId() };

    let mut child = Command::new(&executable)
      .arg("--probe-pid")
      .arg(probe_pid.to_string())
      .arg("--count")
      .arg(options.windows.max(1).to_string())
      .arg("--slow-ms")
      .arg(millis_u32(options.slow).to_string())
      .arg("--x")
      .arg(area.left.to_string())
      .arg("--y")
      .arg(area.top.to_string())
      .arg("--w")
      .arg((area.right - area.left).to_string())
      .arg("--h")
      .arg((area.bottom - area.top).to_string())
      .spawn()
      .with_context(|| format!("spawn {}", executable.display()))?;

    let deadline = Instant::now() + HELPER_START_TIMEOUT;
    loop {
      let windows = fixtures::fixture_windows_of_process(child.id());

      if windows.len() >= expected {
        return Ok(Self { child, windows });
      }

      if Instant::now() >= deadline {
        let _ = child.kill();
        let _ = child.wait();
        anyhow::bail!(
          "helper {} created {}/{} fixture windows",
          child.id(),
          windows.len(),
          expected
        );
      }

      // Keep the overlay responsive while waiting.
      let _ = compose::pump_for(Duration::from_millis(20));
    }
  }

  /// Whether the helper process is still running.
  fn is_alive(&mut self) -> bool {
    matches!(self.child.try_wait(), Ok(None))
  }
}

impl Drop for HelperProcess {
  /// Asks the helper to quit, then kills it if it does not exit in time.
  fn drop(&mut self) {
    for window in &self.windows {
      // SAFETY: The handles belong to the helper; posting to a dead window
      // fails harmlessly.
      let _ = unsafe {
        windows::Win32::UI::WindowsAndMessaging::PostMessageW(
          *window,
          WM_FIXTURE_QUIT,
          windows::Win32::Foundation::WPARAM(0),
          windows::Win32::Foundation::LPARAM(0),
        )
      };
    }

    let deadline = Instant::now() + HELPER_SHUTDOWN_TIMEOUT;
    while Instant::now() < deadline {
      match self.child.try_wait() {
        Ok(Some(_)) => return,
        Ok(None) => {
          let _ = compose::pump_for(Duration::from_millis(20));
        }
        Err(_) => break,
      }
    }

    let _ = self.child.kill();
    let _ = self.child.wait();
  }
}

/// Absolute path of the helper executable next to the probe.
fn helper_path() -> Result<PathBuf> {
  let probe = env::current_exe().context("current executable path")?;
  let helper = probe.with_file_name("wa2-helper.exe");
  anyhow::ensure!(
    helper.exists(),
    "helper executable not found: {}",
    helper.display()
  );
  Ok(helper)
}

/// Clamps a duration to the `u32` milliseconds the helper accepts.
fn millis_u32(duration: Duration) -> u32 {
  u32::try_from(duration.as_millis()).unwrap_or(u32::MAX)
}
