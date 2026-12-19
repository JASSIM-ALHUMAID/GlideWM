//! Environment fingerprint and structured probe reports.
//!
//! A run writes one [`Report`]: the scenario, its status, the machine
//! fingerprint ([`Environment`]), the parsed [`Options`], one
//! [`SwitchRow`] per measured switch and free-form notes. Unavailable
//! measurements are serialized as `null`, never as `0`, so a missing value
//! cannot be mistaken for a real one.

use std::{
  ffi::c_void,
  fs,
  mem::size_of,
  path::{Path, PathBuf},
  process,
  time::{SystemTime, UNIX_EPOCH},
};

use anyhow::Context;
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};
use windows::{
  core::{GUID, PCWSTR},
  Win32::{
    Foundation::{
      CloseHandle, LocalFree, BOOL, HANDLE, HLOCAL, HWND, LPARAM, RECT,
    },
    Graphics::{
      Dwm::{DwmGetCompositionTimingInfo, DWM_TIMING_INFO},
      Dxgi::{CreateDXGIFactory1, IDXGIFactory1, DXGI_ADAPTER_DESC1},
      Gdi::{
        EnumDisplayMonitors, EnumDisplaySettingsW, GetMonitorInfoW,
        DEVMODEW, ENUM_CURRENT_SETTINGS, HDC, HMONITOR, MONITORINFOEXW,
      },
    },
    Security::{GetTokenInformation, TokenUIAccess, TOKEN_QUERY},
    System::{
      Power::{
        GetSystemPowerStatus, PowerGetActiveScheme, PowerReadFriendlyName,
        SYSTEM_POWER_STATUS,
      },
      Registry::{RegGetValueW, HKEY, HKEY_LOCAL_MACHINE, RRF_RT_REG_SZ},
      SystemInformation::{GetVersionExW, OSVERSIONINFOW},
      Threading::{GetCurrentProcess, OpenProcessToken},
    },
    UI::{
      HiDpi::{GetDpiForMonitor, MDT_EFFECTIVE_DPI},
      WindowsAndMessaging::MONITORINFOF_PRIMARY,
    },
  },
};

use crate::scenario::Scenario;

/// A rectangle in virtual-screen coordinates.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
pub struct RectInfo {
  pub left: i32,
  pub top: i32,
  pub right: i32,
  pub bottom: i32,
}

impl From<RECT> for RectInfo {
  fn from(rect: RECT) -> Self {
    Self {
      left: rect.left,
      top: rect.top,
      right: rect.right,
      bottom: rect.bottom,
    }
  }
}

/// One monitor of the desktop.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct MonitorInfo {
  /// Device name (`\\.\DISPLAY1`), or `null` when it cannot be read.
  pub device: Option<String>,
  /// Whether this is the primary monitor.
  pub primary: bool,
  /// Monitor bounds in virtual-screen coordinates.
  pub bounds: RectInfo,
  /// Working area (bounds minus taskbar and app bars).
  pub work_area: RectInfo,
  /// Effective DPI, or `null` when it cannot be read.
  pub dpi: Option<u32>,
}

/// Machine fingerprint of one run.
///
/// Every field that cannot be queried is `None` and serializes as `null`.
#[derive(Clone, Debug, Default, Serialize)]
pub struct Environment {
  /// Marketing OS name, e.g. `Windows 11`.
  pub os_name: Option<String>,
  /// OS version without the build number, e.g. `10.0`.
  pub os_version: Option<String>,
  /// OS build number, e.g. `26200`.
  pub os_build: Option<String>,
  /// Process architecture, e.g. `x86_64`.
  pub architecture: String,
  /// CPU name from the registry.
  pub cpu: Option<String>,
  /// First DXGI adapter description.
  pub gpu: Option<String>,
  /// Actual composition refresh rate in Hz.
  pub refresh_hz: Option<f64>,
  /// Whether the machine runs on AC power (`null` when unknown).
  pub ac_power: Option<bool>,
  /// Battery charge percentage (`null` when unknown or absent).
  pub battery_percent: Option<u8>,
  /// Active power scheme (friendly name, or its GUID when the name cannot
  /// be read).
  pub power_scheme: Option<String>,
  /// System DPI of the primary monitor.
  pub dpi: Option<u32>,
  /// All monitors of the desktop.
  pub monitors: Vec<MonitorInfo>,
  /// Whether the process has UIAccess (`null` when the token cannot be
  /// queried).
  pub uiaccess: Option<bool>,
  /// Git revision the binaries were built from.
  pub git_sha: Option<String>,
  /// Whether the working tree had uncommitted changes at build time.
  pub git_dirty: Option<bool>,
  /// Rust compiler version used for the build.
  pub rustc_version: Option<String>,
  /// Build timestamp (ISO 8601, UTC).
  pub built_at: Option<String>,
  /// Timestamp the report was collected (ISO 8601, UTC).
  pub collected_at: Option<String>,
}

impl Environment {
  /// Collects the fingerprint of the current machine.
  ///
  /// Queries are best-effort: a failing API leaves its field `None` rather
  /// than aborting the run, because the fingerprint is diagnostic data.
  #[must_use]
  pub fn collect() -> Self {
    let (os_name, os_version, os_build) = os_version();
    let monitors = monitor_info();
    let (ac_power, battery_percent) = power_status();

    Self {
      os_name,
      os_version,
      os_build,
      architecture: std::env::consts::ARCH.to_string(),
      cpu: cpu_name(),
      gpu: gpu_name(),
      refresh_hz: refresh_hz(),
      ac_power,
      battery_percent,
      power_scheme: power_scheme(),
      dpi: monitors.first().and_then(|monitor| monitor.dpi),
      monitors,
      uiaccess: uiaccess(),
      git_sha: build_value(option_env!("WA2_GIT_SHA")),
      git_dirty: build_value(option_env!("WA2_GIT_DIRTY"))
        .and_then(|value| value.parse().ok()),
      rustc_version: build_value(option_env!("WA2_RUSTC_VERSION")),
      built_at: build_value(option_env!("WA2_BUILD_UNIX_SECONDS"))
        .and_then(|value| value.parse::<u64>().ok())
        .and_then(iso8601_from_unix),
      collected_at: iso8601_utc(SystemTime::now()),
    }
  }
}

/// Returns a non-empty compile-time value.
fn build_value(value: Option<&'static str>) -> Option<String> {
  value
    .map(str::trim)
    .filter(|value| !value.is_empty())
    .map(str::to_string)
}

/// Formats a timestamp as ISO 8601 UTC.
///
/// Returns `None` for timestamps before the Unix epoch.
#[must_use]
pub fn iso8601_utc(time: SystemTime) -> Option<String> {
  let seconds = time.duration_since(UNIX_EPOCH).ok()?.as_secs();
  iso8601_from_unix(seconds)
}

/// Formats a Unix timestamp (seconds) as ISO 8601 UTC.
#[must_use]
pub fn iso8601_from_unix(seconds: u64) -> Option<String> {
  let days = i64::try_from(seconds / 86_400).ok()?;
  let remainder = seconds % 86_400;
  let (year, month, day) = civil_from_days(days);

  Some(format!(
    "{year:04}-{month:02}-{day:02}T{:02}:{:02}:{:02}Z",
    remainder / 3600,
    remainder % 3600 / 60,
    remainder % 60
  ))
}

/// Converts days since 1970-01-01 into a civil (year, month, day) date.
///
/// This is Howard Hinnant's `civil_from_days` algorithm, valid for the
/// whole proleptic Gregorian calendar.
fn civil_from_days(days_since_epoch: i64) -> (i64, u32, u32) {
  let z = days_since_epoch + 719_468;
  let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
  let day_of_era = z - era * 146_097;
  let year_of_era = (day_of_era - day_of_era / 1460 + day_of_era / 36_524
    - day_of_era / 146_096)
    / 365;
  let year = year_of_era + era * 400;
  let day_of_year =
    day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
  let month_prime = (5 * day_of_year + 2) / 153;
  let day = day_of_year - (153 * month_prime + 2) / 5 + 1;
  let month = if month_prime < 10 {
    month_prime + 3
  } else {
    month_prime - 9
  };

  (year + i64::from(month <= 2), month as u32, day as u32)
}

/// Reads the OS version through `GetVersionExW`.
///
/// The manifest declares `supportedOS` for Windows 8, 8.1 and 10/11, which
/// makes the API report the real version instead of a compatibility shim.
fn os_version() -> (Option<String>, Option<String>, Option<String>) {
  let mut info = OSVERSIONINFOW {
    dwOSVersionInfoSize: size_of::<OSVERSIONINFOW>() as u32,
    ..Default::default()
  };

  // SAFETY: `info` is a valid writable `OSVERSIONINFOW` with its size
  // field set, as the API requires.
  if unsafe { GetVersionExW(&raw mut info) }.is_err() {
    return (None, None, None);
  }

  let name = if info.dwBuildNumber >= 22_000 {
    Some("Windows 11".to_string())
  } else if info.dwBuildNumber >= 10_240 {
    Some("Windows 10".to_string())
  } else {
    match (info.dwMajorVersion, info.dwMinorVersion) {
      (6, 3) => Some("Windows 8.1".to_string()),
      (6, 2) => Some("Windows 8".to_string()),
      _ => None,
    }
  };

  (
    name,
    Some(format!("{}.{}", info.dwMajorVersion, info.dwMinorVersion)),
    Some(info.dwBuildNumber.to_string()),
  )
}

/// Reads a string value from `HKLM` through `RegGetValueW`.
fn registry_string(subkey: &str, value_name: &str) -> Option<String> {
  let subkey: Vec<u16> =
    subkey.encode_utf16().chain(std::iter::once(0)).collect();
  let value_name: Vec<u16> = value_name
    .encode_utf16()
    .chain(std::iter::once(0))
    .collect();

  let mut buffer = [0_u16; 512];
  let mut size = u32::try_from(buffer.len() * size_of::<u16>()).ok()?;

  // SAFETY: Both wide strings are null-terminated, the buffer is writable
  // for `size` bytes and `size` is a valid in/out length.
  let result = unsafe {
    RegGetValueW(
      HKEY_LOCAL_MACHINE,
      PCWSTR(subkey.as_ptr()),
      PCWSTR(value_name.as_ptr()),
      RRF_RT_REG_SZ,
      None,
      Some(buffer.as_mut_ptr().cast::<c_void>()),
      Some(&raw mut size),
    )
  };

  result.ok()?;
  utf16_string(&buffer)
}

/// CPU name from the registry.
fn cpu_name() -> Option<String> {
  registry_string(
    r"HARDWARE\DESCRIPTION\System\CentralProcessor\0",
    "ProcessorNameString",
  )
}

/// Description of the first DXGI adapter.
fn gpu_name() -> Option<String> {
  // SAFETY: The factory and adapter are COM objects kept alive by local
  // bindings, and the descriptor is a valid out-pointer.
  unsafe {
    let factory: IDXGIFactory1 = CreateDXGIFactory1().ok()?;
    let adapter = factory.EnumAdapters1(0).ok()?;
    let mut description = DXGI_ADAPTER_DESC1::default();
    adapter.GetDesc1(&raw mut description).ok()?;
    utf16_string(&description.Description)
  }
}

/// Actual composition refresh rate in Hz.
fn refresh_hz() -> Option<f64> {
  // SAFETY: The timing info struct is initialized with its size field and
  // the display mode struct with its own size, as both APIs require.
  unsafe {
    let mut timing = DWM_TIMING_INFO {
      cbSize: size_of::<DWM_TIMING_INFO>() as u32,
      ..Default::default()
    };
    if DwmGetCompositionTimingInfo(HWND::default(), &raw mut timing)
      .is_ok()
    {
      let ratio = timing.rateCompose;
      if ratio.uiDenominator != 0 && ratio.uiNumerator != 0 {
        return Some(
          f64::from(ratio.uiNumerator) / f64::from(ratio.uiDenominator),
        );
      }
    }

    let mut mode = DEVMODEW {
      dmSize: size_of::<DEVMODEW>() as u16,
      ..Default::default()
    };
    if EnumDisplaySettingsW(
      PCWSTR::null(),
      ENUM_CURRENT_SETTINGS,
      &raw mut mode,
    )
    .as_bool()
      && mode.dmDisplayFrequency > 1
    {
      return Some(f64::from(mode.dmDisplayFrequency));
    }

    None
  }
}

/// AC power state and battery percentage of the machine.
fn power_status() -> (Option<bool>, Option<u8>) {
  let mut status = SYSTEM_POWER_STATUS::default();

  // SAFETY: `status` is a valid writable `SYSTEM_POWER_STATUS`.
  if unsafe { GetSystemPowerStatus(&raw mut status) }.is_err() {
    return (None, None);
  }

  let ac_power = match status.ACLineStatus {
    0 => Some(false),
    1 => Some(true),
    _ => None,
  };
  let battery_percent = (status.BatteryLifePercent <= 100)
    .then_some(status.BatteryLifePercent);

  (ac_power, battery_percent)
}

/// Active power scheme: friendly name when readable, its GUID otherwise.
fn power_scheme() -> Option<String> {
  // SAFETY: The GUID pointer is checked before use and freed with
  // `LocalFree`; the friendly-name buffer is sized by the first call.
  unsafe {
    let mut scheme: *mut GUID = std::ptr::null_mut();
    if PowerGetActiveScheme(HKEY(0), &raw mut scheme).is_err()
      || scheme.is_null()
    {
      return None;
    }

    let guid = *scheme;
    let _ = LocalFree(HLOCAL(scheme.cast()));
    let guid_text = guid_string(&guid);

    let mut size = 0_u32;
    // The first call sizes the buffer; it normally reports
    // `ERROR_MORE_DATA`, so only `size` is used.
    let _ = PowerReadFriendlyName(
      HKEY(0),
      Some(&raw const guid),
      None,
      None,
      None,
      &raw mut size,
    );

    let name = if size > 0 {
      let mut buffer = vec![0_u8; size as usize];
      if PowerReadFriendlyName(
        HKEY(0),
        Some(&raw const guid),
        None,
        None,
        Some(buffer.as_mut_ptr()),
        &raw mut size,
      )
      .is_ok()
      {
        let units: Vec<u16> = buffer
          .as_chunks::<2>()
          .0
          .iter()
          .map(|pair| u16::from_le_bytes(*pair))
          .collect();
        utf16_string(&units)
      } else {
        None
      }
    } else {
      None
    };

    Some(name.unwrap_or(guid_text))
  }
}

/// Formats a GUID in the canonical `8-4-4-4-12` form.
fn guid_string(guid: &GUID) -> String {
  let [a, b, c, d, e, f, g, h] = guid.data4;
  format!(
    "{:08X}-{:04X}-{:04X}-{a:02X}{b:02X}-{c:02X}{d:02X}{e:02X}{f:02X}{g:02X}{h:02X}",
    guid.data1, guid.data2, guid.data3
  )
}

/// Whether the current process has UIAccess.
///
/// Returns `None` when the token or the token information cannot be read.
fn uiaccess() -> Option<bool> {
  // SAFETY: The token handle is closed before returning and the out-buffer
  // is a `u32` matching the `TokenUIAccess` information class.
  unsafe {
    let mut token = HANDLE::default();
    if OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &raw mut token)
      .is_err()
    {
      return None;
    }

    let mut value = 0_u32;
    let mut returned = 0_u32;
    let result = GetTokenInformation(
      token,
      TokenUIAccess,
      Some((&raw mut value).cast::<c_void>()),
      size_of::<u32>() as u32,
      &raw mut returned,
    );
    let _ = CloseHandle(token);

    result.ok().map(|()| value != 0)
  }
}

/// Describes all monitors of the desktop.
fn monitor_info() -> Vec<MonitorInfo> {
  let mut monitors: Vec<MonitorInfo> = Vec::new();

  // SAFETY: The vector outlives the synchronous enumeration and the
  // callback only pushes into it. A null HDC and clip rect are allowed.
  unsafe {
    let _ = EnumDisplayMonitors(
      HDC::default(),
      None,
      Some(monitor_callback),
      LPARAM((&raw mut monitors).cast::<c_void>() as isize),
    );
  }

  monitors
}

/// Callback collecting one monitor into the vector behind `lparam`.
unsafe extern "system" fn monitor_callback(
  monitor: HMONITOR,
  _hdc: HDC,
  _clip: *mut RECT,
  lparam: LPARAM,
) -> BOOL {
  // SAFETY: `lparam` points to the `Vec<MonitorInfo>` of the ongoing call.
  let monitors = &mut *(lparam.0 as *mut Vec<MonitorInfo>);

  let mut info = MONITORINFOEXW::default();
  info.monitorInfo.cbSize = size_of::<MONITORINFOEXW>() as u32;

  if GetMonitorInfoW(monitor, &raw mut info.monitorInfo).as_bool() {
    let mut dpi_x = 0_u32;
    let mut dpi_y = 0_u32;
    let dpi = GetDpiForMonitor(
      monitor,
      MDT_EFFECTIVE_DPI,
      &raw mut dpi_x,
      &raw mut dpi_y,
    )
    .ok()
    .map(|()| dpi_x);

    monitors.push(MonitorInfo {
      device: utf16_string(&info.szDevice),
      primary: info.monitorInfo.dwFlags & MONITORINFOF_PRIMARY != 0,
      bounds: info.monitorInfo.rcMonitor.into(),
      work_area: info.monitorInfo.rcWork.into(),
      dpi,
    });
  }

  BOOL::from(true)
}

/// Decodes a null-terminated UTF-16 buffer, trimming whitespace.
fn utf16_string(units: &[u16]) -> Option<String> {
  let end = units
    .iter()
    .position(|unit| *unit == 0)
    .unwrap_or(units.len());
  let text = String::from_utf16_lossy(&units[..end]);
  let text = text.trim().to_string();

  (!text.is_empty()).then_some(text)
}

/// Backend a switch was requested with or actually animated by.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Backend {
  A,
  B,
  C0,
  C1,
  Cache,
}

/// Final state of one switch.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Outcome {
  Completed,
  Fallback,
  Cancelled,
  Failed,
  Timeout,
}

/// One summary row per workspace switch.
///
/// All timings are milliseconds relative to command acceptance. Unrecorded
/// values are `None` and serialize as `null`.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct SwitchRow {
  /// Monotonically increasing switch identifier.
  pub switch_id: u64,
  /// Backend the scenario asked for.
  pub requested_backend: Backend,
  /// Backend that actually animated the switch.
  pub actual_backend: Backend,
  /// Windows involved in the switch.
  pub window_count: u32,
  /// Age of the cached snapshot used for the switch.
  pub cache_age_ms: Option<f64>,
  /// Time spent capturing a fresh snapshot.
  pub capture_ms: Option<f64>,
  /// Time until the outgoing cover was acknowledged.
  pub cover_ack_ms: Option<f64>,
  /// Time until the cover was released for motion.
  pub release_ms: Option<f64>,
  /// Time until the last window of the group settled.
  pub last_settle_ms: Option<f64>,
  /// Time until the first frame was submitted.
  pub first_submit_ms: Option<f64>,
  /// Time until the first visibly displaced frame.
  pub first_visible_motion_ms: Option<f64>,
  /// Time the motion ended.
  pub motion_end_ms: Option<f64>,
  /// Time the native scene became visible.
  pub native_visible_ms: Option<f64>,
  /// Time the overlay was removed.
  pub overlay_removed_ms: Option<f64>,
  /// Largest inter-frame gap during the switch.
  pub max_gap_ms: Option<f64>,
  /// Number of frames that repeated the previous position.
  pub duplicate_frames: Option<u32>,
  /// GPU time spent copying captured content.
  pub gpu_copy_ms: Option<f64>,
  /// Peak GPU bytes held by the switch.
  pub peak_bytes: Option<u64>,
  /// Why a requested backend was not used.
  pub fallback_reason: Option<String>,
  /// Final state of the switch.
  pub outcome: Option<Outcome>,
}

impl SwitchRow {
  /// A row with every optional field unset.
  #[must_use]
  pub fn new(
    switch_id: u64,
    requested_backend: Backend,
    window_count: u32,
  ) -> Self {
    Self {
      switch_id,
      requested_backend,
      actual_backend: requested_backend,
      window_count,
      cache_age_ms: None,
      capture_ms: None,
      cover_ack_ms: None,
      release_ms: None,
      last_settle_ms: None,
      first_submit_ms: None,
      first_visible_motion_ms: None,
      motion_end_ms: None,
      native_visible_ms: None,
      overlay_removed_ms: None,
      max_gap_ms: None,
      duplicate_frames: None,
      gpu_copy_ms: None,
      peak_bytes: None,
      fallback_reason: None,
      outcome: None,
    }
  }
}

/// Overall state of one probe run.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Status {
  Ok,
  Failed,
  Cancelled,
  NotImplemented,
}

/// Top-level result document of one run.
#[derive(Clone, Debug, Serialize)]
pub struct Report {
  /// Scenario that produced the report.
  pub scenario: Scenario,
  /// Overall state of the run.
  pub status: Status,
  /// Machine fingerprint.
  pub environment: Environment,
  /// Parsed command-line options.
  pub options: Value,
  /// One row per measured switch.
  pub switches: Vec<SwitchRow>,
  /// Free-form JSON notes and scenario-specific measurements.
  pub notes: Vec<Value>,
}

impl Report {
  /// An empty report for a run that produced no switches yet.
  #[must_use]
  pub fn new(
    scenario: Scenario,
    status: Status,
    environment: Environment,
    options: Value,
  ) -> Self {
    Self {
      scenario,
      status,
      environment,
      options,
      switches: Vec::new(),
      notes: Vec::new(),
    }
  }

  /// A failed report with one reason note.
  #[must_use]
  pub fn failed(
    scenario: Scenario,
    environment: Environment,
    options: Value,
    reason: impl Into<String>,
  ) -> Self {
    let mut report =
      Self::new(scenario, Status::Failed, environment, options);
    report.push_note(json!(reason.into()));
    report
  }

  /// Appends one note.
  pub fn push_note(&mut self, note: Value) {
    self.notes.push(note);
  }

  /// Builds the report from a scenario's JSON payload.
  ///
  /// The payload must be an object. Recognized keys:
  ///
  /// - `status`: `ok`, `failed`, `cancelled` or `not_implemented`
  ///   (defaults to `ok`).
  /// - `switches`: array of [`SwitchRow`] objects.
  /// - `notes`: array of free-form JSON values.
  ///
  /// Any other key is preserved as an object entry in `notes`, so no
  /// measurement is lost.
  #[must_use]
  pub fn from_payload(
    scenario: Scenario,
    environment: Environment,
    options: Value,
    payload: Value,
  ) -> Self {
    let mut report = Self::new(scenario, Status::Ok, environment, options);

    let Value::Object(mut object) = payload else {
      report.status = Status::Failed;
      report.push_note(json!("scenario result is not a JSON object"));
      return report;
    };

    if let Some(value) = object.remove("status") {
      match value.as_str().and_then(Status::from_name) {
        Some(status) => report.status = status,
        None => {
          report.status = Status::Failed;
          report
            .push_note(json!(format!("unknown scenario status: {value}")));
        }
      }
    }

    if let Some(value) = object.remove("switches") {
      match serde_json::from_value::<Vec<SwitchRow>>(value) {
        Ok(rows) => report.switches = rows,
        Err(err) => {
          report.status = Status::Failed;
          report.push_note(json!(format!("invalid switches: {err}")));
        }
      }
    }

    if let Some(value) = object.remove("notes") {
      match value {
        Value::Array(values) => report.notes.extend(values),
        other => report.notes.push(other),
      }
    }

    for (key, value) in object {
      let mut entry = Map::new();
      entry.insert(key, value);
      report.notes.push(Value::Object(entry));
    }

    report
  }

  /// Writes the report as pretty JSON.
  ///
  /// The document is written to a temporary file next to `path` and then
  /// renamed, so an interrupted run never leaves a truncated report.
  ///
  /// # Errors
  ///
  /// Returns an error when the parent directory cannot be created, the
  /// report cannot be serialized, or the temporary file cannot be written
  /// or renamed.
  pub fn write_json(&self, path: &Path) -> anyhow::Result<()> {
    if let Some(parent) = path.parent() {
      if !parent.as_os_str().is_empty() {
        fs::create_dir_all(parent).with_context(|| {
          format!("create report directory {}", parent.display())
        })?;
      }
    }

    let json =
      serde_json::to_vec_pretty(self).context("serialize report")?;

    let mut temporary = path.as_os_str().to_owned();
    temporary.push(format!(".tmp-{}", process::id()));
    let temporary = PathBuf::from(temporary);

    fs::write(&temporary, &json)
      .with_context(|| format!("write {}", temporary.display()))?;

    if let Err(err) = fs::rename(&temporary, path) {
      let _ = fs::remove_file(&temporary);
      return Err(err)
        .with_context(|| format!("move report into {}", path.display()));
    }

    Ok(())
  }
}

impl Status {
  /// Parses the status name used in scenario payloads.
  #[must_use]
  pub fn from_name(name: &str) -> Option<Self> {
    match name {
      "ok" => Some(Self::Ok),
      "failed" => Some(Self::Failed),
      "cancelled" => Some(Self::Cancelled),
      "not_implemented" => Some(Self::NotImplemented),
      _ => None,
    }
  }
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn iso8601_matches_known_timestamps() {
    assert_eq!(iso8601_from_unix(0).unwrap(), "1970-01-01T00:00:00Z");
    assert_eq!(
      iso8601_from_unix(1_700_000_000).unwrap(),
      "2023-11-14T22:13:20Z"
    );
    assert_eq!(
      iso8601_from_unix(1_767_225_600).unwrap(),
      "2026-01-01T00:00:00Z"
    );
  }

  #[test]
  fn iso8601_rejects_pre_epoch_times() {
    let before_epoch = UNIX_EPOCH - std::time::Duration::from_secs(1);
    assert!(iso8601_utc(before_epoch).is_none());
  }

  #[test]
  fn guid_is_formatted_canonically() {
    let guid = GUID {
      data1: 0x1234_5678,
      data2: 0x9abc,
      data3: 0xdef0,
      data4: [0x11, 0x22, 0x33, 0x44, 0x55, 0x66, 0x77, 0x88],
    };

    assert_eq!(guid_string(&guid), "12345678-9ABC-DEF0-1122-334455667788");
  }

  #[test]
  fn switch_row_serializes_unset_values_as_null() {
    let row = SwitchRow::new(7, Backend::C1, 8);
    let value = serde_json::to_value(&row).unwrap();

    for field in [
      "cache_age_ms",
      "capture_ms",
      "cover_ack_ms",
      "release_ms",
      "last_settle_ms",
      "first_submit_ms",
      "first_visible_motion_ms",
      "motion_end_ms",
      "native_visible_ms",
      "overlay_removed_ms",
      "max_gap_ms",
      "duplicate_frames",
      "gpu_copy_ms",
      "peak_bytes",
      "fallback_reason",
      "outcome",
    ] {
      assert!(
        value[field].is_null(),
        "{field} must be null, got {}",
        value[field]
      );
    }

    assert_eq!(value["switch_id"], 7);
    assert_eq!(value["requested_backend"], "c1");
    assert_eq!(value["actual_backend"], "c1");
    assert_eq!(value["window_count"], 8);
  }

  #[test]
  fn switch_row_keeps_measured_zero() {
    let mut row = SwitchRow::new(1, Backend::A, 1);
    row.duplicate_frames = Some(0);
    row.peak_bytes = Some(0);

    let value = serde_json::to_value(&row).unwrap();

    assert_eq!(value["duplicate_frames"], 0);
    assert_eq!(value["peak_bytes"], 0);
    assert!(value["capture_ms"].is_null());
  }

  #[test]
  fn environment_serializes_unavailable_values_as_null() {
    let value = serde_json::to_value(Environment::default()).unwrap();

    for field in [
      "os_name",
      "os_version",
      "os_build",
      "cpu",
      "gpu",
      "refresh_hz",
      "ac_power",
      "battery_percent",
      "power_scheme",
      "dpi",
      "uiaccess",
      "git_sha",
      "git_dirty",
      "rustc_version",
      "built_at",
      "collected_at",
    ] {
      assert!(
        value[field].is_null(),
        "{field} must be null, got {}",
        value[field]
      );
    }
  }

  #[test]
  fn status_names_round_trip() {
    for status in [
      Status::Ok,
      Status::Failed,
      Status::Cancelled,
      Status::NotImplemented,
    ] {
      let value = serde_json::to_value(status).unwrap();
      assert_eq!(Status::from_name(value.as_str().unwrap()), Some(status));
    }
    assert_eq!(Status::from_name("bogus"), None);
  }

  #[test]
  fn payload_is_split_into_report_fields() {
    let payload = json!({
      "status": "cancelled",
      "switches": [{
        "switch_id": 1,
        "requested_backend": "a",
        "actual_backend": "a",
        "window_count": 4
      }],
      "notes": ["first"],
      "extra_measurement": { "value": 3 }
    });

    let report = Report::from_payload(
      Scenario::A,
      Environment::default(),
      json!({}),
      payload,
    );

    assert_eq!(report.status, Status::Cancelled);
    assert_eq!(report.switches.len(), 1);
    assert_eq!(report.switches[0].switch_id, 1);
    assert_eq!(report.notes.len(), 2);
    assert_eq!(report.notes[0], json!("first"));
    assert_eq!(
      report.notes[1],
      json!({ "extra_measurement": { "value": 3 } })
    );
  }

  #[test]
  fn malformed_payloads_fail_the_report() {
    let report = Report::from_payload(
      Scenario::B,
      Environment::default(),
      json!({}),
      json!([1, 2, 3]),
    );
    assert_eq!(report.status, Status::Failed);

    let report = Report::from_payload(
      Scenario::B,
      Environment::default(),
      json!({}),
      json!({ "switches": "not an array" }),
    );
    assert_eq!(report.status, Status::Failed);
  }

  #[test]
  fn not_implemented_payload_is_recognized() {
    let report = Report::from_payload(
      Scenario::C0,
      Environment::default(),
      json!({}),
      json!({ "status": "not_implemented" }),
    );

    assert_eq!(report.status, Status::NotImplemented);
    assert!(report.switches.is_empty());
  }

  #[test]
  fn report_is_written_as_valid_json() {
    let directory = std::env::temp_dir()
      .join(format!("wa2-report-test-{}", process::id()));
    let path = directory.join("nested").join("report.json");

    let report = Report::new(
      Scenario::Cache,
      Status::Ok,
      Environment::default(),
      json!({ "seed": 0 }),
    );

    report.write_json(&path).unwrap();

    let text = std::fs::read_to_string(&path).unwrap();
    let value: Value = serde_json::from_str(&text).unwrap();

    assert_eq!(value["scenario"], "cache");
    assert_eq!(value["status"], "ok");
    assert_eq!(value["options"], json!({ "seed": 0 }));
    assert!(value["environment"]["uiaccess"].is_null());
    assert_eq!(value["switches"], json!([]));
    assert_eq!(value["notes"], json!([]));

    let _ = std::fs::remove_dir_all(&directory);
  }
}
