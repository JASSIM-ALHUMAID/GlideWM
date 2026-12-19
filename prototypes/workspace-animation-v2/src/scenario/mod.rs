//! Scenario selection, command-line options and dispatch.
//!
//! [`Options`] is the complete CLI contract of `wa2-probe`; later agents
//! must not add flags (the probe's Cargo manifest and this interface are
//! final). [`run`] dispatches to the scenario modules, each of which
//! returns a JSON payload interpreted by
//! [`crate::report::Report::from_payload`].

use std::{path::PathBuf, time::Duration};

use anyhow::{anyhow, bail, Result};
use serde::Serialize;
use serde_json::Value;

use crate::report::{Backend, Environment};

pub mod a;
pub mod b;
pub mod c0;
pub mod c1;
pub mod cache;

/// Scenario to run.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Scenario {
  /// Measure the existing live-thumbnail path.
  A,
  /// Move two live-thumbnail host windows.
  B,
  /// Animate two generated GPU snapshots (no capture).
  C0,
  /// Capture a real outgoing workspace with Desktop Duplication.
  C1,
  /// Snapshot cache behavior.
  Cache,
}

impl Scenario {
  /// Parses a scenario name (`a`, `b`, `c0`, `c1` or `cache`).
  #[must_use]
  pub fn parse(name: &str) -> Option<Self> {
    match name {
      "a" => Some(Self::A),
      "b" => Some(Self::B),
      "c0" => Some(Self::C0),
      "c1" => Some(Self::C1),
      "cache" => Some(Self::Cache),
      _ => None,
    }
  }

  /// Short name used on the command line and in reports.
  #[must_use]
  pub const fn as_str(self) -> &'static str {
    match self {
      Self::A => "a",
      Self::B => "b",
      Self::C0 => "c0",
      Self::C1 => "c1",
      Self::Cache => "cache",
    }
  }
}

impl From<Scenario> for Backend {
  fn from(scenario: Scenario) -> Self {
    match scenario {
      Scenario::A => Self::A,
      Scenario::B => Self::B,
      Scenario::C0 => Self::C0,
      Scenario::C1 => Self::C1,
      Scenario::Cache => Self::Cache,
    }
  }
}

/// Parsed command line of `wa2-probe`.
#[derive(Clone, Debug, Serialize)]
pub struct Options {
  /// Scenario to run.
  pub scenario: Scenario,
  /// Path of the JSON report.
  pub out: PathBuf,
  /// Hard limit after which the watchdog terminates the process.
  #[serde(serialize_with = "duration_ms::serialize")]
  pub watchdog: Duration,
  /// Slide duration.
  #[serde(serialize_with = "duration_ms::serialize")]
  pub duration: Duration,
  /// Total number of fixture windows.
  pub windows: u32,
  /// Delay of the deliberately slow fixture window.
  #[serde(serialize_with = "duration_ms::serialize")]
  pub slow: Duration,
  /// Whether overlays may span the full monitor (opt-in only).
  pub fullscreen: bool,
  /// Warm-up switches before measuring.
  pub warmups: u32,
  /// Measured switches.
  pub switches: u32,
  /// Maximum time to wait for a captured frame.
  #[serde(serialize_with = "duration_ms::serialize")]
  pub capture_timeout: Duration,
  /// Seed of any randomized fixture layout.
  pub seed: u64,
}

impl Default for Options {
  fn default() -> Self {
    Self {
      scenario: Scenario::A,
      out: PathBuf::from("results/report.json"),
      watchdog: Duration::from_secs(120),
      duration: Duration::from_millis(500),
      windows: 8,
      slow: Duration::from_millis(150),
      fullscreen: false,
      warmups: 5,
      switches: 30,
      capture_timeout: Duration::from_millis(250),
      seed: 0,
    }
  }
}

impl Options {
  /// Parses the command line (without the program name).
  ///
  /// The scenario can be given as `--scenario <name>` or as the first
  /// positional argument.
  ///
  /// # Errors
  ///
  /// Returns an error for unknown arguments, missing values and values
  /// that cannot be parsed.
  pub fn parse_from<I, S>(args: I) -> Result<Self>
  where
    I: IntoIterator<Item = S>,
    S: Into<String>,
  {
    let mut options = Self::default();
    let mut args = args.into_iter().map(Into::into);

    while let Some(flag) = args.next() {
      match flag.as_str() {
        "--scenario" => {
          options.scenario =
            parse_scenario(&next_value(&mut args, "--scenario")?)?;
        }
        "--out" => {
          options.out = PathBuf::from(next_value(&mut args, "--out")?)
        }
        "--watchdog-secs" => {
          options.watchdog = Duration::from_secs(parse_number(
            &mut args,
            "--watchdog-secs",
          )?);
        }
        "--duration-ms" => {
          options.duration = Duration::from_millis(parse_number(
            &mut args,
            "--duration-ms",
          )?);
        }
        "--windows" => {
          options.windows = parse_number(&mut args, "--windows")?
        }
        "--slow-ms" => {
          options.slow =
            Duration::from_millis(parse_number(&mut args, "--slow-ms")?);
        }
        "--fullscreen" => options.fullscreen = true,
        "--warmups" => {
          options.warmups = parse_number(&mut args, "--warmups")?
        }
        "--switches" => {
          options.switches = parse_number(&mut args, "--switches")?
        }
        "--capture-timeout-ms" => {
          options.capture_timeout = Duration::from_millis(parse_number(
            &mut args,
            "--capture-timeout-ms",
          )?);
        }
        "--seed" => options.seed = parse_number(&mut args, "--seed")?,
        other if !other.starts_with('-') && !other.is_empty() => {
          options.scenario = parse_scenario(other)?;
        }
        other => bail!("unknown argument: {other}"),
      }
    }

    Ok(options)
  }
}

/// Parses a scenario name, with a helpful message for unknown names.
fn parse_scenario(name: &str) -> Result<Scenario> {
  Scenario::parse(name).ok_or_else(|| {
    anyhow!("unknown scenario {name:?} (expected a, b, c0, c1 or cache)")
  })
}

/// Reads the value following a flag.
fn next_value(
  args: &mut impl Iterator<Item = String>,
  flag: &str,
) -> Result<String> {
  args
    .next()
    .ok_or_else(|| anyhow!("{flag} requires a value"))
}

/// Reads and parses the value following a flag.
fn parse_number<T>(
  args: &mut impl Iterator<Item = String>,
  flag: &str,
) -> Result<T>
where
  T: std::str::FromStr,
  T::Err: std::fmt::Display,
{
  let value = next_value(args, flag)?;
  value
    .parse::<T>()
    .map_err(|err| anyhow!("parse {flag} value {value:?}: {err}"))
}

/// Runs the selected scenario.
///
/// # Errors
///
/// Propagates the scenario's error; the probe turns it into a failed
/// report.
pub fn run(options: &Options, environment: &Environment) -> Result<Value> {
  match options.scenario {
    Scenario::A => a::run(options, environment),
    Scenario::B => b::run(options, environment),
    Scenario::C0 => c0::run(options, environment),
    Scenario::C1 => c1::run(options, environment),
    Scenario::Cache => cache::run(options, environment),
  }
}

/// Serializes `Duration` as fractional milliseconds.
mod duration_ms {
  use std::time::Duration;

  use serde::Serializer;

  /// Writes the duration in milliseconds.
  pub fn serialize<S: Serializer>(
    duration: &Duration,
    serializer: S,
  ) -> Result<S::Ok, S::Error> {
    serializer.serialize_f64(duration.as_secs_f64() * 1000.0)
  }
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn defaults_match_the_v2_plan() {
    let options = Options::default();

    assert_eq!(options.scenario, Scenario::A);
    assert_eq!(options.watchdog, Duration::from_secs(120));
    assert_eq!(options.duration, Duration::from_millis(500));
    assert_eq!(options.windows, 8);
    assert_eq!(options.slow, Duration::from_millis(150));
    assert!(!options.fullscreen);
    assert_eq!(options.warmups, 5);
    assert_eq!(options.switches, 30);
    assert_eq!(options.capture_timeout, Duration::from_millis(250));
    assert_eq!(options.seed, 0);
  }

  #[test]
  fn parses_every_flag() {
    let options = Options::parse_from([
      "--scenario",
      "c1",
      "--out",
      "results/c1.json",
      "--watchdog-secs",
      "60",
      "--duration-ms",
      "250",
      "--windows",
      "12",
      "--slow-ms",
      "50",
      "--fullscreen",
      "--warmups",
      "2",
      "--switches",
      "10",
      "--capture-timeout-ms",
      "100",
      "--seed",
      "42",
    ])
    .unwrap();

    assert_eq!(options.scenario, Scenario::C1);
    assert_eq!(options.out, PathBuf::from("results/c1.json"));
    assert_eq!(options.watchdog, Duration::from_secs(60));
    assert_eq!(options.duration, Duration::from_millis(250));
    assert_eq!(options.windows, 12);
    assert_eq!(options.slow, Duration::from_millis(50));
    assert!(options.fullscreen);
    assert_eq!(options.warmups, 2);
    assert_eq!(options.switches, 10);
    assert_eq!(options.capture_timeout, Duration::from_millis(100));
    assert_eq!(options.seed, 42);
  }

  #[test]
  fn accepts_a_positional_scenario() {
    let options = Options::parse_from(["cache"]).unwrap();
    assert_eq!(options.scenario, Scenario::Cache);
  }

  #[test]
  fn rejects_unknown_arguments() {
    assert!(Options::parse_from(["--bogus"]).is_err());
    assert!(Options::parse_from(["--bogus", "1"]).is_err());
  }

  #[test]
  fn rejects_missing_values() {
    assert!(Options::parse_from(["--scenario"]).is_err());
    assert!(Options::parse_from(["--windows"]).is_err());
  }

  #[test]
  fn rejects_invalid_values() {
    assert!(Options::parse_from(["--scenario", "d"]).is_err());
    assert!(Options::parse_from(["--windows", "many"]).is_err());
    assert!(Options::parse_from(["--windows", "-1"]).is_err());
  }

  #[test]
  fn scenario_names_round_trip() {
    for scenario in [
      Scenario::A,
      Scenario::B,
      Scenario::C0,
      Scenario::C1,
      Scenario::Cache,
    ] {
      assert_eq!(Scenario::parse(scenario.as_str()), Some(scenario));
    }
    assert_eq!(Scenario::parse("d"), None);
  }

  #[test]
  fn serializes_durations_as_milliseconds() {
    let value = serde_json::to_value(Options::default()).unwrap();

    assert_eq!(value["duration"], 500.0);
    assert_eq!(value["watchdog"], 120_000.0);
    assert_eq!(value["capture_timeout"], 250.0);
    assert_eq!(value["scenario"], "a");
  }
}
