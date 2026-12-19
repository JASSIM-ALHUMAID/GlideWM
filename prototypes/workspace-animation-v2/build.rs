//! Build script of the V2 probe.
//!
//! Embeds the application manifest into both probe executables and records
//! the environment fingerprint values that cannot be queried at runtime
//! (git revision, rustc version, build timestamp) as compile-time
//! variables.
//!
//! The manifest declares `supportedOS` entries for Windows 8, 8.1 and
//! 10/11 (layered child windows require Windows 8 awareness) and
//! per-monitor-v2 DPI awareness, matching the single-monitor, 100% DPI
//! test setup.

use std::{
  env,
  process::Command,
  time::{SystemTime, UNIX_EPOCH},
};

/// Application manifest embedded into the probe binaries.
const MANIFEST: &str = r#"
<assembly
  xmlns="urn:schemas-microsoft-com:asm.v1"
  manifestVersion="1.0"
  xmlns:asmv3="urn:schemas-microsoft-com:asm.v3"
>
  <compatibility xmlns="urn:schemas-microsoft-com:compatibility.v1">
    <application>
      <!-- Windows 8 -->
      <supportedOS Id="{4a2f28e3-53b9-4441-ba9c-d69d4a4a6e38}" />
      <!-- Windows 8.1 -->
      <supportedOS Id="{1f676c76-80e1-4239-95bb-83d0f6d0da78}" />
      <!-- Windows 10 and 11 -->
      <supportedOS Id="{8e0f7a12-bfb3-4fe8-b9a5-48fd50a15a9a}" />
    </application>
  </compatibility>

  <asmv3:application>
    <windowsSettings
      xmlns:ws2005="http://schemas.microsoft.com/SMI/2005/WindowsSettings"
      xmlns:ws2016="http://schemas.microsoft.com/SMI/2016/WindowsSettings"
    >
      <ws2005:dpiAware>true/pm</ws2005:dpiAware>
      <ws2016:dpiAwareness>PerMonitorV2</ws2016:dpiAwareness>
    </windowsSettings>
  </asmv3:application>
</assembly>
"#;

fn main() {
  let mut resource = tauri_winres::WindowsResource::new();
  resource.set_manifest(MANIFEST);
  resource.compile().expect("compile probe resources");

  // The report marks missing values as null instead of inventing them, so
  // a failed query is forwarded as an empty string.
  let git_sha = command_output("git", &["rev-parse", "HEAD"]);
  let git_dirty = command_output("git", &["status", "--porcelain"])
    .map(|status| (!status.is_empty()).to_string());
  let rustc = env::var("RUSTC").unwrap_or_else(|_| "rustc".to_string());
  let rustc_version = command_output(&rustc, &["--version"]);
  let build_unix_seconds = SystemTime::now()
    .duration_since(UNIX_EPOCH)
    .ok()
    .map(|elapsed| elapsed.as_secs().to_string());

  for (name, value) in [
    ("WA2_GIT_SHA", git_sha),
    ("WA2_GIT_DIRTY", git_dirty),
    ("WA2_RUSTC_VERSION", rustc_version),
    ("WA2_BUILD_UNIX_SECONDS", build_unix_seconds),
  ] {
    println!(
      "cargo:rustc-env={name}={}",
      value.unwrap_or_default().trim()
    );
  }
}

/// Runs a command and returns its trimmed standard output.
///
/// Returns `None` when the command cannot be spawned or exits
/// unsuccessfully.
fn command_output(program: &str, args: &[&str]) -> Option<String> {
  let output = Command::new(program).args(args).output().ok()?;
  if !output.status.success() {
    return None;
  }
  Some(String::from_utf8_lossy(&output.stdout).trim().to_string())
}
