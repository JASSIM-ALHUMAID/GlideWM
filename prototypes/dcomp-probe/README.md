# dcomp-probe

Standalone prototype for the DirectComposition investigation described in
[`prototype-plan.md`](prototype-plan.md). It is deliberately isolated from the
GlideWM workspace (`packages/*`), so it never affects the normal WM build.
The measured outcome is in [`prototype-results.md`](prototype-results.md).

## Layout

| Path | Purpose |
|---|---|
| `build.rs` | Embeds the application manifest (Windows 8+ awareness for layered child windows). |
| `src/lib.rs` | Shared fixture scene, window classes and the GlideWM easing curve. |
| `src/capture.rs` | Screen capture (`BitBlt`) and pixel sampling. |
| `src/compose.rs` | DirectComposition device, target and visual wrapper. |
| `src/shell_view.rs` | The shell `IApplicationView` cloak and the DWM cloak used by GlideWM. |
| `src/bin/source_helper.rs` | Helper process owning the foreign source windows. |
| `src/main.rs` | Probe entry point and report writer. |
| `src/scenarios.rs` | Matrix, handoff, group and diagnostic runners. |
| `src/metrics.rs` | QPC clock, CPU time and statistics. |
| `results/` | Raw JSON measurements of the reported runs. |

## Build and run

```powershell
cd prototypes\dcomp-probe
cargo build --release --offline
cargo test --release --offline
.\target\release\probe.exe --scenario all --out results\report.json
```

`probe.exe` expects `source-helper.exe` next to itself. The helper exits as
soon as the probe process is gone, so a crashed probe cannot leave source
windows behind. The probe also has a watchdog (300 s by default,
`--watchdog-secs` to override).

The scenarios briefly place small, non-activating test windows in a fixed
area of the primary monitor. Do not use the desktop while a run is in
progress: the pixel measurements assume the test area is unobstructed.

## Scenarios

- `matrix` - acquisition and cloak behavior for a same-process layered child,
  a same-process layered top-level, foreign layered (uniform 70 % and
  per-pixel alpha) and plain top-level windows. Each case runs the hide modes
  `dwm_cloak`, `owner_hide` and `shell_cloak`; `--only-mode <name>` restricts
  the run (used to measure the shell cloak on a fresh surface).
- `handoff` - static overlap opacity and reveal time series for DWM thumbnail
  retention of 0, 1 and 2 frames.
- `group` - per-tick submission cost of animating two parent visuals versus
  eight DWM thumbnails over 30 measured switches each.
- `diag` - shell application-view availability and `CreateSurfaceFromHwnd`
  results for same-process, foreground and helper windows.

Results are written as JSON; raw screenshots go to `results/raw/`.
