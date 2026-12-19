# GlideWM · workspace animation prototype V2 — results

**Branch** · `experiment/workspace-animation-v2`, based on `46743f2` (`dcomp-prototype`)
**Probe** · [`prototypes/workspace-animation-v2`](.) · standalone Rust workspace
**Date** · 19 December 2026
**Status** · Executed on the baseline machine. A, B, C0 and the C2 simulation have
results; C1 is implemented and unit-tested but its capture path is blocked by a
locked session and is **not** validated end-to-end.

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
| **C0** (synthetic GPU snapshots) | **Feasible; visual proof inconclusive** | Curve fit is within 0.49 px; the compositor timeline needs one start commit. On-screen marker samples did not match. |
| **C1** (real capture) | **Blocked** | Implemented and unit-tested; the desktop is locked, so Desktop Duplication delivers no frames. |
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
- **Pixel verification is inconclusive.** Marker samples read dark blends
  (roughly 20 % of the expected colors) while the surface readback is correct
  (`[40,40,230,255]`, `[80,200,40,255]`, same device). Content creation and
  curve math are proven; that the pixels reach the screen in the expected place
  is not.

## C1 · Real capture

Implemented with a typed capture session, generation-tagged frames, a scope
guard that releases each acquisition exactly once, GPU copy to a private
texture, a presentation overlay with an interface fallback chain
(`IDCompositionDevice3` → `2` → base, swap-chain path) and marker verification.

Interactive results: `AcquireNextFrame` returned `DXGI_ERROR_WAIT_TIMEOUT`
(0x887A0027) for the whole budget on every attempt; after the display was woken
once, capture advanced but presentation failed on a missing
`IDCompositionDevice2` (fixed afterwards); the latest run reports a locked
session (`LockApp`) and no frames at all. Device init is ≈32 ms, duplication
≈0.7 ms, output lookup ≈0.3 ms. **No clean image was acquired on demand in this
environment, so C1 cannot be qualified.** Rerun on an unlocked desktop.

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
- C0's on-screen verification is inconclusive; C1's interactive path is
  unvalidated. C1 additionally needs an unlocked session.
- Mid-session the display went to sleep and later the session locked. Runs made
  in that state are marked accordingly; the pacer fallback is recorded in each
  report.

## What to do next

1. **A1** is the only measured win: one refresh interval earlier start with no
   change to grouping, cover acknowledgment or reveal policy. It is a small,
   opt-in change to the tick order in `worker.rs`; it should be tested in a real
   WM test build before any claim.
2. **B** should not be pursued further: the clipping primitive does not work and
   the movement is slower.
3. **C0** stays viable for the curve/timeline part; the presentation visibility
   needs one more focused check (marker sampling with the overlay raised above
   the fixtures, or a camera).
4. **C1** must be rerun on an unlocked desktop before any C decision. Do not add
   D until C1 passes.
