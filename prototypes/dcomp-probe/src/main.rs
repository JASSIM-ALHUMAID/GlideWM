//! DirectComposition probe for GlideWM workspace slides.
//!
//! The probe runs three scenario suites on an interactive Windows desktop
//! and writes their measurements as JSON:
//!
//! - `matrix`: can a DirectComposition surface wrap foreign windows, and
//!   what happens to it while the source is cloaked?
//! - `handoff`: does the DWM thumbnail retention at reveal cause a
//!   visible opacity flash?
//! - `group`: how expensive is submitting one parent offset per tick
//!   compared to updating every thumbnail?
//!
//! Usage:
//!
//! ```text
//! probe --scenario all --out results/report.json
//! ```

mod helper;
mod metrics;
mod probe_windows;
mod scenarios;

use std::{
  env, fs, process,
  path::PathBuf,
  thread,
  time::Duration,
};

use dcomp_probe::shell_view::ShellViews;
use serde_json::{json, Value};use windows::Win32::{
  Foundation::RECT,
  Graphics::{
    Dwm::DwmIsCompositionEnabled,
    Gdi::{GetDC, GetDeviceCaps, ReleaseDC, LOGPIXELSY},
  },
  UI::WindowsAndMessaging::{
    GetSystemMetrics, SetProcessDPIAware, SM_CXVIRTUALSCREEN,
    SM_CYVIRTUALSCREEN, SM_CXSCREEN, SM_CYSCREEN, SM_XVIRTUALSCREEN,
    SM_YVIRTUALSCREEN,
  },
};

/// Which suites to run.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Scenario {
  Matrix,
  Handoff,
  Group,
  Diag,
  All,
}

impl Scenario {
  /// Parses the `--scenario` value.
  fn parse(value: &str) -> Self {
    match value {
      "matrix" => Self::Matrix,
      "handoff" => Self::Handoff,
      "group" => Self::Group,
      "diag" => Self::Diag,
      _ => Self::All,
    }
  }

  /// Whether the matrix suite runs.
  const fn matrix(self) -> bool {
    matches!(self, Self::Matrix | Self::All)
  }

  /// Whether the handoff suite runs.
  const fn handoff(self) -> bool {
    matches!(self, Self::Handoff | Self::All)
  }

  /// Whether the group suite runs.
  const fn group(self) -> bool {
    matches!(self, Self::Group | Self::All)
  }

  /// Whether the diagnostic suite runs.
  const fn diag(self) -> bool {
    matches!(self, Self::Diag | Self::All)
  }
}

/// Parsed command line.
struct Args {
  scenario: Scenario,
  out: PathBuf,
  watchdog: Duration,
  modes: Vec<scenarios::HideMode>,
}

impl Args {
  /// Parses the command line.
  fn parse() -> Self {
    let mut args = Self {
      scenario: Scenario::All,
      out: PathBuf::from("results/report.json"),
      watchdog: Duration::from_secs(300),
      modes: scenarios::HideMode::ALL.to_vec(),
    };

    let mut iter = env::args().skip(1);
    while let Some(flag) = iter.next() {
      match flag.as_str() {
        "--scenario" => {
          if let Some(value) = iter.next() {
            args.scenario = Scenario::parse(&value);
          }
        }
        "--out" => {
          if let Some(value) = iter.next() {
            args.out = PathBuf::from(value);
          }
        }
        "--watchdog-secs" => {
          if let Some(value) = iter.next() {
            if let Ok(seconds) = value.parse::<u64>() {
              args.watchdog = Duration::from_secs(seconds);
            }
          }
        }
        "--only-mode" => {
          if let Some(value) = iter.next() {
            if let Some(mode) = scenarios::HideMode::parse(&value) {
              args.modes.retain(|existing| *existing != mode);
              args.modes.push(mode);
            }
          }
        }
        _ => {}
      }
    }

    args
  }
}

fn main() {
  // SAFETY: The call only affects this process and has no preconditions.
  unsafe {
    let _ = SetProcessDPIAware();
  }

  let args = Args::parse();

  // Hard safety net: the probe never outlives its watchdog, so a stuck
  // composition or message loop cannot leave windows on the desktop.
  let watchdog = args.watchdog;
  thread::spawn(move || {
    thread::sleep(watchdog);
    eprintln!("watchdog expired");
    process::exit(3);
  });

  let shell = match ShellViews::new() {
    Ok(shell) => shell,
    Err(err) => {
      eprintln!("shell views unavailable: {err}");
      return;
    }
  };

  let raw_dir = args
    .out
    .parent()
    .map_or_else(|| PathBuf::from("results/raw"), |parent| parent.join("raw"));

  let mut report = json!({
    "probe": {
      "name": "dcomp-probe",
      "version": env!("CARGO_PKG_VERSION"),
      "architecture": std::env::consts::ARCH,
      "os": std::env::consts::OS,
      "pid": process::id(),
    },
    "environment": environment(),
    "scenarios": format!("{:?}", args.scenario),
  });

  if args.scenario.matrix() {
    eprintln!("running matrix");
    report["matrix"] = scenarios::run_matrix(&shell, &args.modes);
  }

  if args.scenario.diag() {
    eprintln!("running shell-view diagnostic");
    report["diag"] = scenarios::run_diag(&shell);
  }

  if args.scenario.handoff() {
    eprintln!("running handoff");
    report["handoff"] = scenarios::run_handoff(&raw_dir);
  }

  if args.scenario.group() {
    eprintln!("running group benchmark");
    report["group"] = scenarios::run_group(&raw_dir);
  }

  if let Some(parent) = args.out.parent() {
    if let Err(err) = fs::create_dir_all(parent) {
      eprintln!("create {}: {err}", parent.display());
      return;
    }
  }

  match serde_json::to_string_pretty(&report) {
    Ok(text) => {
      if let Err(err) = fs::write(&args.out, text) {
        eprintln!("write {}: {err}", args.out.display());
      } else {
        println!("report written to {}", args.out.display());
      }
    }
    Err(err) => eprintln!("serialize report: {err}"),
  }
}

/// Collects display and process environment facts.
fn environment() -> Value {
  // SAFETY: All queries have no preconditions.
  let (width, height) = unsafe {
    (
      GetSystemMetrics(SM_CXSCREEN),
      GetSystemMetrics(SM_CYSCREEN),
    )
  };
  let (virtual_x, virtual_y, virtual_width, virtual_height) = unsafe {
    (
      GetSystemMetrics(SM_XVIRTUALSCREEN),
      GetSystemMetrics(SM_YVIRTUALSCREEN),
      GetSystemMetrics(SM_CXVIRTUALSCREEN),
      GetSystemMetrics(SM_CYVIRTUALSCREEN),
    )
  };
  let dpi = unsafe {
    let dc = GetDC(None);
    let dpi = GetDeviceCaps(dc, LOGPIXELSY);
    ReleaseDC(None, dc);
    dpi
  };
  let composition_enabled =
    unsafe { DwmIsCompositionEnabled() }.is_ok_and(|enabled| enabled.as_bool());

  json!({
    "primary_screen": { "width": width, "height": height },
    "virtual_screen": {
      "rect": {
        "left": virtual_x,
        "top": virtual_y,
        "right": virtual_x + virtual_width,
        "bottom": virtual_y + virtual_height,
      },
      "width": virtual_width,
      "height": virtual_height,
    },
    "dpi_y": dpi,
    "dwm_composition_enabled": composition_enabled,
    "area": rect_json(scenarios::AREA),
    "group_area": rect_json(scenarios::GROUP_AREA),
  })
}

/// Serializes a rectangle.
fn rect_json(rect: RECT) -> Value {
  json!({
    "left": rect.left,
    "top": rect.top,
    "right": rect.right,
    "bottom": rect.bottom,
  })
}
