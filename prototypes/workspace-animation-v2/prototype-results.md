# GlideWM · workspace animation prototype V2 — results

**Branch** · `experiment/workspace-animation-v2`, based on `46743f2` (`dcomp-prototype`)
**Probe** · [`prototypes/workspace-animation-v2`](.) · standalone Rust workspace
**Date** · 19 December 2026
**Status** · Executed on the baseline machine. All five scenarios have results;
C1 was validated end-to-end after the session was unlocked.

The measurements below come from the standalone probe. They are not first-motion
claims from the installed WM: A emulates the worker's phases and tick order, and
no test build of GlideWM was run. The existing renderer remains the default.

## Environment

| Item | Value |
|---|---|
| OS | Windows 11, build 26200 (x64) |
| CPU | AMD Ryzen 7 5700U |
| GPU | AMD Radeon(TM) Graphics |
| Display | 1920x1200, 96 DPI (100 %), single monitor, SDR, 60 Hz |
| Power | AC, Balanced, battery 80 % |
| UIAccess | false (probe process) |
| Rust | `nightly-2026-10-21` (repository pin) |

## Short verdict

| Arm | Outcome | Evidence |
|---|---|---|
| **A1** (scheduling only) | **Improvement, keep as candidate** | Starts exactly one refresh interval (≈16.7 ms) before A in every slow-window condition, including timeouts. |
| **B** (two live thumbnail hosts) | **Reject** | Window regions do not clip DWM thumbnail content (isolated test), and hosts cost more per tick than eight thumbnail updates. |
| **C0** (synthetic GPU snapshots) | **Feasible, verified** | Curve fit within 0.49 px; compositor timeline needs one start commit; on-screen markers match 12/12. |
| **C1** (real capture) | **Validated** | Clean frame acquired in 15.7 ms, GPU copy 0.77 ms, presented with 18/18 marker matches. |
| **C2** (cache) | **Implemented** | Pure cache with fake clock; 30-switch simulation, hit rate 0.233. |

## A · Existing path and A1

60 measured switches per run (30 per arm), 500 ms slides, 8 windows, one
deliberately slow fixture. `start` is the median from command to group start;
`ticks` is the median tick count to start. Per-tick submission is the same for
both arms (8 `DwmUpdateThumbnailProperties` calls).

| `--slow-ms` | A start / P95 | A ticks | A1 start / P95 | A1 ticks | Timeouts |
|---|---|---|---|---|---|
| 0 | 34.4 / 35.3 ms | 2 | 17.6 / 18.7 ms | 1 | 0 |
| 50 | 83.8 / 101.9 ms | 5 | 67.9 / 84.6 ms | 4 | 0 |
| 150 | 183.3 / 184.8 ms | 11 | 167.7 / 169.0 ms | 10 | 0 |
| 300 | 282.8 / 283.9 ms | 17 | 265.0 / 267.5 ms | 16 | 30 + 30 |
| 60000 | 35.3 (P95 283.7) ms | 2 | 19.5 (P95 267.5) ms | 1 | 15 + 15 |

- Submission: 0.65 ms median / 0.97 ms P95 (A) and 0.65 / 0.98 (A1);
  frame intervals P95 17.9 ms, max ≈ 19 ms in both arms.
- Last dependency is always the slow window when it actually moves; with
  `--slow-ms 60000` the alternating direction makes every other switch target the
  window's current position, hence half timeouts.
- The A/A1 difference matches the confirmed `worker.rs` order: `tick` runs
  `start_ready_groups` **before** the `advance` pass that settles windows, so the
  group waits one tick after its last member settles. A1 runs the settle pass
  first, then starts the whole group with one shared timestamp. A timeout starts
  the group with reason `settle_timeout` and is never reported as readiness.
- A1 does **not** remove the slow-window wait; it removes one tick of it.

## B · Two moving thumbnail hosts

Isolated clipping test (`window_region_clips_thumbnail_content`, ignored by
default): a host's region was verified equal to the requested rect, yet the
thumbnail pixel outside the region stayed `(214, 86, 40)` after `SetWindowRgn`
while the inside sample kept its content. **A window region does not clip DWM
thumbnail content on these hosts.**

Confined run: 6 leaked points just outside the fixed viewport (max delta 356.8),
region mismatches 0, stop rule triggered. Fullscreen paired run (where the
monitor edge clips and the leak probe has no points), 30 switches per arm:

| Arm | Submit median | Submit P95 | Region update | Messages | Position calls |
|---|---|---|---|---|---|
| Thumbnails (8 updates) | **0.81 ms** | 1.11 ms | – | 0 | 0 |
| Hosts (2 batched moves) | **3.11 ms** | 4.62 ms | 1.90 ms | 2514 | 3672 |

Submit reduction for hosts: **−2.84 ms** (worse). Intervals are ≈16.64 ms in both
arms. Input interception: 0 violations in 1000 samples; live content changed and
matched the phase. Verdict: `reject_no_useful_gain`.

## C0 · Synthetic GPU snapshots

- **Curve fit** (500 ms, 1984 px): 7 segments, max error **0.4852 px** overall,
  0.4432 px in the first 150 ms, boundary jump 4.9e-8 progress, target (≤1 px)
  met. Segments at 0, 56.4, 113.4, 191.2, 256.1, 309.8, 353.18, 500 ms.
- **Worker arm** (display awake): 31 ticks, interval median 16.7 ms / max
  17.5 ms, submit median 0.026 ms / P95 0.034 ms.
- **Timeline arm**: one start commit for both offsets, 28 compositor waits,
  no per-frame commits.
- `DwmFlush` baseline 16.5 ms median; `DCompositionWaitForCompositorClock`
  16.6 ms median once the display was awake. During an earlier stretch the
  desktop stopped presenting (`DwmFlush` ≈253 ms, all `BitBlt` black); the
  scenario now falls back to a QPC pacer at the refresh period and says so.
- **Pixel verification passes.** After normalizing the screen readback from
  BGRA to RGB, all 12 sampled markers match their expected fixture colors
  (the earlier 7/12 and 0/12 results were channel-order and lock-screen
  artifacts). The surface readback (`[40,40,230,255]`,
  `[80,200,40,255]`, same device) agrees: the content is correct both in the
  surface and on screen.

## C1 · Real capture

Validated on the unlocked desktop with the two-workspace fixture scene:

| Phase | Measured |
|---|---|
| Output lookup | 0.26 ms |
| D3D11 device | 47.11 ms |
| Duplication setup | 0.65 ms |
| First frame (`AcquireNextFrame`) | 15.7 ms waited, no timeout |
| GPU copy to private texture | 0.77 ms (9,216,000 bytes) |
| Presentation submit | 4.58 ms |

- The private copy was usable and presented through a composition swap chain
  on the base `IDCompositionDevice` (this machine has no
  `IDCompositionDevice2`); 18/18 marker samples matched within tolerance 8 and
  presentation covered the first frame.
- Marker readback (16.4 ms) is verification-only and stays out of the switch
  path.
- The capture is flattened: taskbar inside the capture, wallpaper present,
  cursor delivered separately (not baked in), notifications and other apps not
  identifiable from pixels. The probe's own overlay appears in later captures
  (`probe_overlay_duplicated=true`), which is exactly why the departure image
  must be requested before any overlay or cloak change.
- The frame arrived well inside the 250 ms budget: **C can acquire a clean
  image on demand** in this scene. Device initialization dominates the setup
  cost.

## C2 · Snapshot cache

30-switch deterministic simulation: 7 warm hits, 2 cold inits, 21 misses
(hit rate 0.233), 8 returns after absence; 7 evictions, 9 invalidated entries,
3 stale-frame rejections, 1 budget rejection, 6 cancellations, 1 duplicate
release. First grab median 30 ms; hit age median 1000 ms, max 1830 ms; peak
allocation 31.64 MiB (a single 4K image); final retained/transient 0.
4K pairs fall back as expected (working pair exceeds the 32 MiB budget).

## Limitations

- Standalone emulation: no real WM, no shell cloak, no UIAccess, one monitor,
  one GPU, one power state. A's first-motion values describe the probe's worker
  emulation, not the installed application.
- B's tearing check is unverified without a high-speed camera; the clipping and
  cost rejections do not depend on it.
- C0 and C1 measure the probe's own composition and capture paths. Binding them
  to the WM's cloak, reveal and recovery sequence is still untested.
- The display went to sleep and the session locked partway through the work.
  Earlier runs made in that state are marked in their reports; the final C0 and
  C1 results above come from the unlocked, presenting desktop.

## What to do next

1. **A1** is the only measured win: one refresh interval earlier start with no
   change to grouping, cover acknowledgment or reveal policy. It is a small,
   opt-in change to the tick order in `worker.rs`; it should be tested in a real
   WM test build before any claim.
2. **B** should not be pursued further: the clipping primitive does not work and
   the movement is slower.
3. **C** now has both halves proven in isolation: the curve/timeline path
   (C0) and real capture with presentation (C1). The next step is C2
   population from a real departure capture and the unchanged-readiness
   barrier, then the overlap scheduling; D only after that.
4. **A1** and C are independent: A1 should be trialled first because it is the
   smallest change and needs no capture pipeline.
