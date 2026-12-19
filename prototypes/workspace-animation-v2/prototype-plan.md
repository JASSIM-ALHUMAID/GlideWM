# GlideWM workspace animation prototype V2

**Implementation and test plan · 19 December 2026**  
**Reference build** · [GlideWM v0.2.0 at 648c4b0](https://github.com/JASSIM-ALHUMAID/GlideWM/tree/648c4b0dee1d66570e93db27d25b2f40b1e7a4ab) · Windows 11 build 26200 · Ryzen 7 5700U / Radeon · 1920 × 1200 · SDR · 60 Hz

**Decision to make** — Can GlideWM start a workspace slide sooner, keep the first 150 ms smooth and reveal the correct windows without raising idle power use or introducing stale images?

This is a design for an isolated experiment. The commands and filenames proposed for V2 describe work to implement. No V2 results exist yet. Keep the existing renderer as the default throughout testing.

## 1. What to build first

1. Record a reference run of **A**, the current live window thumbnails. Include the delay from accepting the switch until something visibly moves.
2. Test **B**, two moving overlay windows holding live thumbnails. This is the cheapest way to learn whether grouping helps without recording the desktop.
3. Test **C**, two GPU snapshots animated by DirectComposition. First use generated textures. Then test actual capture, cache misses and the cost of making a fresh outgoing image.
4. Test **parallel preparation** separately. Keep outgoing coverage safe while allowing incoming windows to settle underneath an already moving, complete image.
5. Try **D**, a snapshot that hands off to live thumbnails mid-slide, only if C starts substantially sooner and frozen content is the remaining problem.

**First deliverable** — A short A/B comparison on one monitor with eight windows and one deliberately slow incoming window. Separately prove C can acquire a clean image on demand. Stop an unsuccessful approach early. A smaller improvement to the existing worker is a valid outcome.

### What V1 established

| Observation from the supplied runs | Consequence for V2 |
|---|---|
| The corrected probe acquired the layered child. Same-process surfaces remained live under the tested DWM and shell cloaks. All four tested foreign sources returned `E_INVALIDARG` from `CreateSurfaceFromHwnd`. | Use ordinary DWM thumbnails for live foreign sources. For DirectComposition, provide pixels owned by GlideWM. Do not assume foreign HWND wrapping will work. |
| Eight sources, 30 switches per arm. Median submission took 0.539 ms with thumbnails and 0.077 ms with parent visuals. Median intervals were 16.663 and 16.661 ms. | The 7× ratio saved **0.462 ms per tick**, about 2.8% of a 60 Hz frame budget. There was no demonstrated cadence gain. Capture and copying could easily consume those savings. |
| The earlier worker probe started one group around 313 ms with a deliberately stalled window and a simulated main-thread delay. | Measure the actual startup dependency in production. Individual waits can overlap. Never add all timeout values together to estimate normal latency. |
| A uniformly translucent fixture became opaque in the overlap test. That test used owner hide and sampled at roughly 16 ms intervals. | Retain the current reveal policy for comparison. Check for regressions with the real shell cloak. Investigate transparency separately after the architecture decision. |
| Neither power run reproduced sustained 30 FPS. Both reported the same Windows power overlay. | Record the actual power conditions. A software loop at 60 Hz can still repeat visible frames. |

## 2. Set up an isolated Windows test

Use a separate branch or worktree, for example `experiment/workspace-animation-v2`. Record the exact base SHA and any local changes. If starting on newer code, rerun A there and note differences from v0.2.0. Keep the V1 report and raw measurements intact.

- Put a standalone Rust workspace in `prototypes/workspace-animation-v2/` with its own Cargo manifest, lockfile and README. Follow the repository toolchain pin. Reuse the V1 helper and measurement code where available. Keep the manifest that fixed layered child creation.
- Use a helper process for foreign fixture windows and a renderer process for overlays. Give the helper a parent-death check. Start with disposable windows on an isolated test desktop or clean test monitor. Register an emergency cancel key, verify it works and add an independent watchdog before trying full-screen overlays.
- Begin with one SDR monitor at 100% DPI, horizontal slides, no changing window sizes, a fixed checkerboard and four windows on each side. Paint unique workspace IDs, static color patches, crisp edges, fine text and a counter that visibly changes. Include a known obstruction near the monitor edge.
- Use the same release build, 500 ms duration and cubic Bézier `[0.22, 1.0, 0.36, 1.0]` throughout. Keep the 64 px slide margin, clipping, focus behavior and reveal timing constant. Hold easing experiments for later.
- Use the standalone probe for feasibility. For actual first-motion claims, run the winning path through an opt-in test build of GlideWM with the normal shell cloak, matching watcher and real command path. Record UIAccess status. Never run two WMs on the same desktop. Keep the installed binary and config unchanged.

### Code to inspect before making changes

Paths refer to the [reference tree](https://github.com/JASSIM-ALHUMAID/GlideWM/tree/648c4b0dee1d66570e93db27d25b2f40b1e7a4ab). Recheck symbols on the working branch.

| Location | Responsibility to preserve |
|---|---|
| `packages/wm/src/animation/mod.rs` | `detect_switches`, `plan_redraw` and `apply_update`. The WM owns workspace selection, deferred positioning, cloaks, focus and per-window sequence checks. |
| `packages/wm/src/animation/planner.rs` and `geometry.rs` | `plan_switch`, `monitor_clip` and `beyond_edge`. Restrict grouping to windows with the same translation, timing and compatible clipping. |
| `packages/wm/src/animation/timeline.rs` and `bezier.rs` | Existing position, rounding, easing and retarget behavior are the visual reference. |
| `packages/wm/src/animation/worker.rs` | `tick`, `start_ready_groups`, `advance`, `show_settled`, `restack` and `draw`. Preserve cancellation, timeouts and the extra reveal frame in A. |
| `packages/wm-platform/src/thumbnail_overlay.rs` and `packages/wm-platform/src/platform_impl/windows/thumbnail_overlay.rs` | The existing overlay spans the virtual screen. Its origin and thread affinity matter when creating separate hosts. |
| `packages/wm-watcher/src/main.rs` and platform recovery code | Keep property-based recovery for real managed windows. Verify it after deliberately terminating the test WM with disposable apps. |

## 3. A · Measure the existing path

Assign a switch ID when the WM accepts a command. Carry it through the main thread, worker and capture events. Use a common monotonic clock, preferably QueryPerformanceCounter on Windows. Keep per-window sequence numbers too.

1. Trace cover submission, first completed cover frame, main-thread receipt of `Covered`, cloak request, `Release`, move request, each window's settle reason, group readiness, first changed position, reveal, uncloak observation and overlay removal.
2. Time registration, restacking, geometry reads, thumbnail updates and `DwmFlush` separately. Count calls and failures. Separate time blocked in the compositor from time doing CPU work.
3. Test immediate, 50 ms, 150 ms, 300 ms and never-settling helper windows. Delay the helper's processing of a move while keeping the controller responsive. Record the last dependency holding each group.
4. Inspect tick ordering. The worker checks group readiness before advancing settling windows. Measure whether a group waits another tick once its final member becomes ready. If observed, test a separate **A1** variant with a readiness pass followed by one shared start time and draw pass. Preserve cover acknowledgment and prevent duplicate updates. Never change A silently.

The existing group barrier is there to keep movement synchronized. Removing a slow participant without a complete visual replacement can create a visible hole. A1 must keep the group intact.

## 4. B · Move two live thumbnail hosts

**Question** — Can Windows move two ordinary top-level overlay windows more cheaply than GlideWM updates every thumbnail, while keeping their contents live and correctly clipped?

1. Create one outgoing and one incoming top-level popup per switching monitor on the overlay thread. Mirror the existing non-activating, click-through, tool-window behavior. Pump messages and destroy each host on its owner thread. Exclude both from WM management.
2. Register each foreign fixture with its workspace host using `DwmRegisterThumbnail`. Set source and host-relative destination rectangles once. Subtract the monitor origin, account for invisible resize borders and preserve z-order. Check the counter continues changing under the actual cloak.
3. Sample one shared progress value per tick. For a forward horizontal slide, let `D = monitor_width + 64`, `out_x = origin_x − round(D × p)` and `in_x = out_x + D`. Reverse the sign for the opposite direction. Compare edge coordinates with the current planner including negative desktop coordinates.
4. Move both hosts together using `BeginDeferWindowPos`, `DeferWindowPos` and `EndDeferWindowPos` if eligible. Retain each returned batch handle, check all errors and preserve size, activation and z-order. Keep the original pacing for this comparison. Measure actual position calls and UI message traffic.
5. Verify monitor clipping independently. Moving a full host partly off a monitor can put it on the neighboring display. Test a host-local region derived from the intersection with the fixed monitor viewport, including a fully empty intersection. Charge region updates to B. Reject the multi-monitor path if pixels escape even briefly.
6. Resize or close a source, change stacking and try a rapid reversal. Rebuild only when safe. Otherwise reconcile the switch using the recovery rules below. Keep ordinary moves, resizes, fades, mixed transitions and incompatible windows on A.

**Stop B** if the host shows a black fill, stale thumbnails, input interception, neighbor leakage, visible tearing between hosts or no useful performance gain. A DirectComposition transform on a separate visual tree cannot be assumed to carry DWM thumbnails attached to an HWND. Verify the actual pixels before pursuing such a variation.

## 5. C · Animate two GPU snapshots

### C0 — Prove animation independently of capture

Draw two distinct synthetic workspaces into GlideWM-owned GPU resources. Use a D3D11 device with BGRA support, a DirectComposition target on a probe-owned overlay, a fixed monitor clip and two child visuals. Bind a supported composition surface or composition swap chain using `SetContent`. An arbitrary D3D11 texture is not directly accepted there.

Compare a worker updating offsets each frame with a compositor-driven timeline submitted once at startup. Count setup, cancellation and teardown commits separately. Start both offsets in the same commit. Keep the message loop responsive without continuous idle rendering.

**Curve trap** — DirectComposition cubic segments take polynomial coefficients over time. GlideWM's four values describe Bézier control points. Sample the existing easing implementation, fit piecewise time segments, end exactly at 500 ms and compare against the reference at 1 ms steps. Aim for ≤1 px mathematical error at the tested resolution. If the fit fails, keep explicit per-frame updates and report that limitation.

### C1 — Capture a real outgoing workspace

1. Use DXGI Desktop Duplication on the adapter that owns the target output. Keep capture demand-driven. Measure device initialization, duplication setup, first usable frame, GPU copy and first presentation separately.
2. On departure, request a fresh image **before any overlay, cloak, move or focus decoration change can contaminate it**. Use a short finite acquire timeout within the startup budget. A static desktop can time out. A pointer-only update with zero `LastPresentTime` is insufficient. Reject masked protected content, invalid output metadata and frames from an obsolete switch.
3. Copy the validated area on the GPU to a private resource while the acquired frame is valid. Use a scope guard to release every successful acquisition exactly once, including on error. Order GPU work before reuse. Track when the copy is usable and never retain the borrowed desktop resource after `ReleaseFrame`.
4. Present the private image through the composition surface or swap chain. Verify first coverage with a marker before hiding anything in the fixture trial. Close the capture session when done. Keep CPU readback, bitmap encoding and disk writes out of normal switches.
5. Run capture on a dedicated owner thread or serialize it with the render thread. Give one owner to each D3D immediate context. Use bounded messages with switch IDs and explicit GPU synchronization for cross-device resources. The WM thread must never wait indefinitely for capture.

**A desktop capture is flattened.** It includes whatever was visible, potentially wallpaper, taskbar, notifications, pinned windows, cursor pixels and other applications. Cropping the work area only excludes content outside that rectangle. Transparency and blur are already blended into the background. Test with a patterned wallpaper and a stationary bar. A moving wallpaper, duplicated overlay, baked cursor or exposed unrelated content disqualifies this method for that scene.

### C2 — Build the smallest useful cache

When leaving workspace A, save a clean image of A. On the first A → B switch, B may have no entry. Use the live path immediately. On B → A, use cached A only if still eligible. To populate on a miss, try a bounded departure capture concurrently with baseline preparation and discard it if the clean capture opportunity passes. Never delay a miss solely to fill the cache.

| Rule | Implementation |
|---|---|
| Identity | Key by session, monitor/output identity, workspace UUID and layout generation. Validate dimensions, DPI, rotation, format, monitor bounds and work area on every use. |
| Freshness | Store capture timestamp and generation. Start with a tunable 2-second age limit. Test 0.5, 2 and 10 seconds. A timer cannot prove that a hidden app's contents stayed unchanged. |
| Invalidate | Drop entries on window add/remove/move/resize, stacking changes, workspace recreation, monitor changes, background changes, lock, session switch, suspend, device loss and shutdown. Reject a late capture after invalidation. |
| Budget | Initially cap snapshot payload at three entries and 32 MiB total, whichever binds first. Evict least recently used, unpinned entries. Count in-flight images and report transient buffers and total GPU allocation separately. Fall back if the working pair will not fit. |
| Privacy | Keep snapshots in volatile GPU resources only. No persistent capture, image logs, titles or personal desktop recordings. Use synthetic fixtures for saved evidence. Disable caching for sensitive, protected or uncertain scenes. Never attempt to bypass capture exclusions. |

At 1920 × 1200, a four-byte pixel image is about 8.79 MiB. Three use 26.37 MiB before alignment and other allocations. A single 4K image uses about 31.64 MiB. A 4K pair exceeds the starting budget. Treat that as an expected fallback.

**Stop C** if safe capture and validation consume the startup benefit, or if avoiding stale or unrelated pixels requires continuous capture. Generated-image results alone cannot qualify C.

## 6. Parallel preparation and safe handoff

Run C first with the original readiness barrier, then with incoming preparation overlapped. This isolates the benefit of scheduling from the benefit of drawing fewer objects. B can overlap preparation only where the incoming live group already has valid coverage.

```mermaid
flowchart TD
    S[Accept switch and assign generation] --> V{Both images valid?}
    V -->|No| A[Use current live path]
    V -->|Yes| C[Present stationary outgoing cover]
    C --> K{Safe to move cover?}
    K -->|No| R[Reconcile real workspace]
    K -->|Yes| M[Animate two images]
    K -->|Yes| P[Prepare incoming windows under cover]
    M --> J[Wait for both completions]
    P --> J
    J -->|Ready| H[Reveal and remove overlay]
    J -->|Deadline or error| R
```

### Required ordering

1. **Plan once.** The main thread chooses the logical destination. Send immutable geometry, clip, timing, workspace identities and a monotonically increasing monitor generation to the worker. Any reply must match both the current generation and applicable window sequence.
2. **Protect the departure.** Present the stationary outgoing cover through the existing acknowledgment protocol. Only then may the main thread cloak outgoing windows. Wait for the corresponding release and verify no original window can peek through a moving edge. Protect the 64 px gap between slides. Never start motion just because a texture copy or `Commit` returned.
3. **Overlap safe work.** Begin geometry calculation and preparation of already hidden windows as early as possible after the clean-capture boundary. Once outgoing coverage is safe and the destination visual is complete, let the slide move while slow incoming windows finish settling. Do not wait for an off-screen window that cannot affect the visible result.
4. **Join at reveal.** Record motion completion and native readiness independently. A timeout is a failure reason, never evidence of readiness. If the destination is late, hold the valid final image for at most two refresh intervals in the experiment, then request immediate WM reconciliation. Count every hold and resulting jump. Preserve existing WM timeouts as backstops.
5. **Reveal once.** The WM chooses final visibility and focus. Preserve the current `Finished → Revealed → AwaitingUncloak → Draining` behavior for incoming windows and the outgoing removal bookkeeping. Remove the overlay once the correct native scene is ready under the tested policy. Uncloaked state alone does not prove pixels were displayed. Check the handoff externally.

The cover acknowledgment can still cost a frame or more. A cache hit only removes the need to wait for incoming content that it faithfully represents. Report any remaining cover delay explicitly.

### D — Optional live handoff during motion

Try D only after C works. Prepare live thumbnails in the background at the current interpolated geometry. Match clip, order and opacity. Use the same start timestamp and current progress for both paths. Switch once when the complete group is ready. Never restart the tween or combine two full-opacity layers over a transparent window by assumption.

Use a changing counter or video to measure frozen time and the jump when live content returns. Compare an endpoint-only swap against one mid-slide swap. If the latter adds a visible flash, stale frame or synchronization cost without clear benefit, discard D. Keep the simpler path.

## 7. Failure handling and recovery

**The WM remains authoritative.** The renderer never decides which workspace should be visible and never independently uncloaks every hidden window. Keep existing recovery markers. No injection, foreign style changes, undocumented capture bypasses, global power edits or forced priority changes.

| Failure | Required behavior |
|---|---|
| Missing, invalid or expired image before coverage | Select A as a whole for that monitor. Do not show a partially filled workspace or retry in a tight loop. |
| Cancellation, A → B → A or A → B → C | Increment the generation, cancel pending work and ignore stale replies. Retarget from a known displayed pose only when both surfaces are still valid. Otherwise finish the newest logical destination directly. Never cache an intermediate composite. |
| Window closes, reuses an HWND, resizes, becomes pinned or moves monitors | Revalidate identity, sequence and layout. Invalidate affected images. Reconcile if the visual group has become incomplete. |
| Failure after cloaking | Stop animation, ask the WM to apply the latest layout without animation, restore intended visibility and focus, release owned resources and request redraw. Do not invoke a second ordinary switch on partially transitioned state. |
| GPU device removal, duplication access loss, display topology or session change | Cancel the generation, discard cached surfaces and release duplication. Rebuild lazily once the desktop is valid. On lock or secure desktop, stop capture and drop visuals immediately. |
| Renderer hang, crash or emergency cancel | Independent timeout triggers cleanup on the WM side. Destroy hosts on their owner thread when possible. Test process death separately and verify watcher recovery with disposable windows. |
| Repeated failures | Disable that experimental backend for the session and record one reason. A restart with the feature disabled must restore the original path without migration. |

Every exit path must release thumbnail registrations, capture frames, GPU references, timers, temporary regions and overlay windows. Never swallow input or steal activation. Click-through overlays can expose the wrong underlying window during motion. Test clicks, typing, Alt+Tab and mouse focus while switching. Treat misdirected input as a blocker.

## 8. Measurements and acceptance criteria

### Collect evidence that distinguishes speed from appearance

- **First motion** starts at WM command acceptance and ends at the first visibly displaced marker. Record input-to-accept separately if available. A submitted frame, a static cover and a completed flush are distinct events. If the camera and WM clocks cannot be synchronized, report camera input-to-motion and WM acceptance-to-submit separately.
- **Smoothness** includes inter-frame gaps, repeated positions, jumps relative to the expected curve, first 150 ms versus remaining motion, switch duration and end-to-native delay. Account for identical rounded positions near the end of easing. Report medians, P95, P99, max, counts above 25 and 33.3 ms at 60 Hz, denominators and worst traces.
- **Visible evidence** should use a 120/240 fps camera with locked exposure on controlled fixtures when available. Otherwise use presentation traces plus an independent marker observation. Repeat performance measurements without screen readback. The V1 sampler took about a refresh per sample and could miss short flashes. Mark unavailable visual proof as inconclusive.
- **Resource cost** includes CPU work, GPU copy and composition time, peak and retained memory, handles, threads, capture sessions, idle wakeups and energy over equal workloads. Use ETW/WPR with WPA or GPUView where available. Measure the WM, helper and DWM. Sub-millisecond timer readings alone cannot establish battery savings.
- **Cache behavior** includes eligible switches, hits, misses, age, evictions, first grab latency, fallbacks by reason, cancellation and stale-frame rejection. Report warm hits, cold initialization, cache misses and the unfiltered sequence separately. Include visits to new workspaces and returns after minutes away.

Buffer measurements in memory, then write structured data after each run. Record software revision, driver, actual refresh rate, AC/battery state, power setting and independently reported effective mode where available. Mark unverifiable profiles as unknown. Keep window titles, private pixels and sensitive application identifiers out of logs.

### Suggested log fields

Use one summary row per switch and optional timing rows keyed by the same ID. Use milliseconds relative to command acceptance. Write unavailable values as `null`, never zero. A cache miss counts under the requested backend even when A performs the animation.

```text
switch_id, requested_backend, actual_backend, window_count, cache_age_ms,
capture_ms, cover_ack_ms, release_ms, last_settle_ms, first_submit_ms,
first_visible_motion_ms, motion_end_ms, native_visible_ms, overlay_removed_ms,
max_gap_ms, duplicate_frames, gpu_copy_ms, peak_bytes, fallback_reason, outcome
```

### Run matrix

| Stage | Required cases |
|---|---|
| Unit tests | Geometry at both endpoints, negative origins, curve fit, byte budget, expiry, invalidation, late replies, duplicate release, cancellation at each phase, timeout and cleanup. Use a fake clock and fake renderer. |
| Smoke test | 5 warm-ups and 30 switches per arm, interleaved in small balanced blocks. Include static and slow sources. Keep raw sample counts. |
| Scaling | 1, 4, 8, 12 and 20 total windows. Record outgoing/incoming split. Include empty workspaces, overlapping floating windows and a full-screen source. |
| Real applications | Terminal with and without Acrylic, editor, browser with changing content, video, opaque windows and a controlled 70% alpha fixture. Exercise the production shell cloak. |
| Stress | Reverse at 50, 150 and 400 ms. Switch three times rapidly, close a window mid-slide, change layout, reload config, cancel, lock, suspend/resume, disconnect a monitor and inject device failure. |
| Display and power | Test both directions and vertical slides before claiming support. Use mixed DPI, negative origins, rotated screens, HDR and multiple displays when available. Explicitly fall back for unverified configurations. Repeat Dynamic and Best Performance on the same power source. |
| Final comparison | At least 100 measured switches per finalist and primary scenario, with paired baseline blocks. Run 500 more switches for resource stability, followed by at least 60 seconds idle. Report switch-level P99 only with a sufficiently large sample. |

### Proposed decision thresholds for the 60 Hz laptop

These are experimental targets. Report every miss, including misses caused by fallback.

| Measure | Target or decision rule |
|---|---|
| First visible motion | Aim for P95 ≤33 ms on valid warm hits and ≤50 ms cold. Compare misses with A and require no added blocking for cache fill. |
| User-visible gain | Prefer a repeatable P95 first-motion reduction of at least one refresh interval, or a reproducible reduction in startup hitches. Confirm across repeated blocks and realistic cache hit rates. |
| Cadence | Aim for P99 ≤21 ms at steady state, with no regression in startup misses or worst-case reveal delays. Separate submitted timing from displayed timing. |
| Submission | Aim for <0.1 ms median per tick or a one-time timeline submission. Include setup, copy and cleanup in total cost per switch. This metric alone cannot qualify a backend. |
| Visual and input correctness | Zero observed new flashes, holes, wrong workspaces, leaked pixels, stale sensitive content, focus errors or stuck windows. Record the existing transparency issue separately. |
| Resources | No sustained growth over 500 switches, zero idle capture or continuous animation loop, bounded cache and no reproducible GPU or energy regression. Unknown energy cost remains an open item. |

## 9. Finish and decide

Use the repository's Windows checks for any integration change. Run the standalone checks from the new probe directory once its lockfile exists. These are proposed verification commands, not a record of executed tests.

```powershell
# From prototypes/workspace-animation-v2
cargo fmt --all -- --check
cargo clippy --all-targets --all-features --locked -- -D warnings
cargo test --locked
cargo build --release --locked

# From the GlideWM repository root after integration
cargo fmt --all -- --check
cargo clippy --workspace --all-targets --all-features --locked -- -D warnings
cargo test --locked -p wm -p wm-cli -p wm-ipc-client -p wm-common -p wm-watcher
cargo test --locked -p wm-platform --test recovery
cargo build --release --locked -p wm -p wm-watcher -p wm-cli
```

If an experimental Cargo feature is introduced, explicitly run the affected tests and release build with that feature enabled as well as disabled. Record the exact command. Verify the disabled build creates no capture device, cache or extra hosts.

Deliver a reproduction README, sanitized per-switch and per-frame logs, environment details, paired results, worst-case traces, recovery checklist and a short decision report. Include every skipped test and fallback reason. A one-page comparison should show startup P95, visible hitches, native handoff latency, total CPU/GPU cost, memory, cache hit rate and visual failures for each arm.

**Choose the simplest approach that passes.** Prefer A1 if scheduling alone achieves the gain. Prefer B over C for comparable gains because B retains live content without a pixel cache. Consider C only where real capture and stale-image handling pass. Add D only if it improves C in observed use. Keep A if the sole win is cheaper submission. Any candidate that passes should first be an opt-in trial with a single setting that restores A. Default rollout is a separate decision.

## Windows implementation references

- [DWM thumbnail overview](https://learn.microsoft.com/en-us/windows/win32/dwm/thumbnail-ovw) and [DeferWindowPos](https://learn.microsoft.com/en-us/windows/win32/api/winuser/nf-winuser-deferwindowpos) cover destination rendering and batched host movement.
- [Desktop Duplication API](https://learn.microsoft.com/en-us/windows/win32/direct3ddxgi/desktop-dup-api), [DuplicateOutput](https://learn.microsoft.com/en-us/windows/win32/api/dxgi1_2/nf-dxgi1_2-idxgioutput1-duplicateoutput) and [frame metadata](https://learn.microsoft.com/en-us/windows/win32/api/dxgi1_2/ns-dxgi1_2-dxgi_outdupl_frame_info) cover output selection, rotation, cursor updates and masked content.
- [AcquireNextFrame](https://learn.microsoft.com/en-us/windows/win32/api/dxgi1_2/nf-dxgi1_2-idxgioutputduplication-acquirenextframe) and [ReleaseFrame](https://learn.microsoft.com/en-us/windows/win32/api/dxgi1_2/nf-dxgi1_2-idxgioutputduplication-releaseframe) define ownership, timeout and access-loss behavior.
- [DirectComposition visual content](https://learn.microsoft.com/en-us/windows/win32/api/dcomp/nf-dcomp-idcompositionvisual-setcontent) and [animation segments](https://learn.microsoft.com/en-us/windows/win32/directcomp/animation) cover supported bitmap objects and timeline math.
