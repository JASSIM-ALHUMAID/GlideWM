# workspace-animation-v2

Standalone probe for the V2 workspace-animation investigation described in
[`GlideWM-Workspace-Animation-Prototype-V2.md`](../../GlideWM-Workspace-Animation-Prototype-V2.md).
It lives outside the GlideWM workspace (`packages/*`) so it never affects the
normal WM build, and follows the repository toolchain pin
([`rust-toolchain.toml`](../../rust-toolchain.toml), `nightly-2026-10-21`).

The probe is a Rust workspace with its own manifest and lockfile. It runs
interactive experiments on one Windows desktop and writes structured JSON
reports; automated checks only build and unit-test it.

## Status

All five scenarios are implemented and have results. The measured outcome is
in [`prototype-results.md`](prototype-results.md): A1 starts one refresh
interval earlier than A, B is rejected on clipping and cost, C0's curve fit is
within 0.49 px with on-screen markers verified, C1 acquires and presents a real
capture, and C2 is simulated. The existing renderer remains the default;
nothing here is enabled in the WM.

## Attribution

Parts are reused and cleaned up from the V1 DirectComposition probe in
[`prototypes/dcomp-probe`](../dcomp-probe) (commit `46743f2`):

- QPC timing and statistics (`src/metrics.rs`),
- the DirectComposition device/target/visual wrapper (`src/compose.rs`),
- the painted fixture scene (`src/fixtures.rs`),
- the helper parent-death pattern (`src/bin/wa2-helper.rs`).

The V2 additions are the slide/clipping geometry, the environment
fingerprint, the structured report format, the scenario dispatch contract and
the slow-move fixture behavior.

## Layout

| Path | Purpose |
|---|---|
| `build.rs` | Embeds the manifest (Windows 8/8.1/10-11 awareness, per-monitor-v2 DPI) and records git/rustc/build fingerprint values. |
| `src/lib.rs` | Module declarations. |
| `src/metrics.rs` | QPC clock, process CPU time and nearest-rank `Stats`. |
| `src/geometry.rs` | `slide_offsets` and `clip_host_region` for horizontal slides. |
| `src/curve.rs` | GlideWM easing at 1 ms and the piecewise-cubic DirectComposition fit. |
| `src/fixtures.rs` | Fixture scene painting, fixture windows and messages, test area. |
| `src/report.rs` | `Environment` fingerprint, `SwitchRow`, `Report` and the JSON writer. |
| `src/compose.rs` | Overlay host, DirectComposition wrapper, message pump and ESC cancel key. |
| `src/hosts.rs` | Top-level thumbnail hosts for B. |
| `src/capture_duplication.rs` | Desktop Duplication capture session for C1. |
| `src/cache.rs` | Snapshot cache for C2. |
| `src/scenario/mod.rs` | `Options`, `Scenario`, dispatch and the payload contract. |
| `src/scenario/{a,b,c0,c1,cache}.rs` | Scenario implementations. |
| `src/bin/wa2-helper.rs` | Foreign fixture window owner with parent-death check. |
| `src/bin/wa2-probe.rs` | CLI, watchdog, cancel key, overlay host, dispatch and report write. |
| `results/` | JSON reports of interactive runs. |
| `prototype-results.md` | Measured outcome and decision report. |

## Build and check

```powershell
cd prototypes\workspace-animation-v2
cargo build --offline
cargo test --offline
cargo clippy --offline --all-targets -- -D warnings
cargo fmt --all -- --check
```

The crate cache already contains every dependency, so `--offline` works.
The GUI binaries are **not** run by the checks; the orchestrator runs each
interactive scenario one at a time.

## Running a scenario

```powershell
cargo build --offline
.\target\debug\wa2-probe.exe --scenario a --out results\a.json
```

`wa2-probe.exe` expects `wa2-helper.exe` next to itself. The probe owns the
DirectComposition overlay and the report; the helper owns the foreign fixture
windows. The helper watches the probe with `OpenProcess(SYNCHRONIZE)` +
`WaitForSingleObject` on a dedicated thread and exits when the probe dies, so
a crashed probe cannot leave fixtures behind.

Exit codes: `0` success, `1` failure or unimplemented scenario, `2`
cancelled with ESC, `3` terminated by the watchdog.

### Options

| Flag | Default | Meaning |
|---|---|---|
| `--scenario <a\|b\|c0\|c1\|cache>` | `a` | Scenario to run (also accepted as the first positional argument). |
| `--out <path>` | `results/report.json` | JSON report path. |
| `--watchdog-secs <n>` | `120` | Hard limit after which the process is terminated. |
| `--duration-ms <n>` | `500` | Slide duration. |
| `--windows <n>` | `8` | Total fixture windows (split across two workspaces). |
| `--slow-ms <n>` | `150` | Delay of the deliberately slow fixture window. |
| `--fullscreen` | off | Allow overlays to span the whole monitor (opt-in only). |
| `--warmups <n>` | `5` | Warm-up switches before measuring. |
| `--switches <n>` | `30` | Measured switches. |
| `--capture-timeout-ms <n>` | `250` | Maximum wait for a captured frame. |
| `--seed <n>` | `0` | Seed for randomized fixture layouts. |

## Safety properties

- Every overlay/host window is `WS_EX_LAYERED | WS_EX_TRANSPARENT |
  WS_EX_NOACTIVATE | WS_EX_TOOLWINDOW`: click-through, never activated, never
  in Alt+Tab. Overlays stay inside a fixed 1280x720 test area unless
  `--fullscreen` is passed explicitly.
- The emergency cancel key is ESC, polled through
  [`compose::pump_messages`](src/compose.rs); scenario pump loops must stop
  cleanly when it returns `true`.
- An independent watchdog thread terminates the process when a run hangs.
- Hosts are created and destroyed on their owner thread (`Overlay` in
  `src/compose.rs`; `ThumbnailHost` for B).
- No injection, no foreign style changes, no global power or priority
  changes, no permanent capture. The helper only ever moves its own windows.

## Scenario payload contract

`scenario::<x>::run(&Options, &Environment)` returns a JSON object
interpreted by `Report::from_payload`:

- `status`: `ok`, `failed`, `cancelled` or `not_implemented` (default `ok`),
- `switches`: array of `SwitchRow` objects (the V2 §8 log fields; unset
  timings are `null`, never `0`),
- `notes`: array of free-form JSON values,
- any other key is preserved as an object entry in `notes`.

The stubs return `{"status": "not_implemented"}`.

## Limitations

- One SDR monitor at 100% DPI, horizontal slides; mixed DPI, HDR, rotation and
  multiple displays are not exercised by default and must fall back when
  unverified.
- `BitBlt`-style readback samples at about one refresh per sample, so short
  flashes can be missed; presentation traces and marker changes are the
  primary evidence.
- Power and energy numbers from a sub-millisecond timer or a coarse CPU
  counter cannot establish battery savings; report them as unavailable
  (`null`) instead.
