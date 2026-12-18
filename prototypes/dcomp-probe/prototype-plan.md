# GlideWM · DirectComposition prototype plan

**Decision under review** · Should GlideWM use DirectComposition for workspace slides?  
**Baseline** · [GlideWM v0.2.0, commit 648c4b0](https://github.com/JASSIM-ALHUMAID/GlideWM/tree/648c4b0dee1d66570e93db27d25b2f40b1e7a4ab) · 18 December 2026  
**Status** · Design only. No prototype, benchmark run, deployment or repository change accompanies this plan.

## Recommendation

Run a small compatibility experiment first. **Can a transparent window owned by another process stay live, retain its appearance while cloaked, and return to native presentation without flashing?** Spend the first session on that question. A successful animation of twelve rectangles would establish only that parent transforms work.

Keep DWM thumbnails as the default. Compare DirectComposition with both the current behavior and a narrowly adjusted thumbnail handoff. If the smaller fix removes the flash with similar latency, ship that fix first. Reserve DirectComposition for a measured benefit or a feature the existing path cannot deliver.

### What success would buy us

During a pure workspace slide, most windows move the same distance. Give each window a visual positioned once in workspace coordinates. Move the entire group with a parent offset. One offset can move twelve windows together. A switch with two independently moving workspaces typically needs two parent offsets. Both changes can go in one commit.

This reduces the number of property updates GlideWM submits. Windows still composes the visible content. Surface acquisition, waiting for applications, blending pixels and revealing real windows all remain potential costs.

## 1. Start with the evidence

The following measurements came from the earlier laptop investigation. They are useful reference points and should be repeated in the new harness.

| Earlier observation | Implication for the experiment |
|---|---|
| Eight live thumbnails averaged 16.69 ms between worker frames on a 60 Hz panel | There is little room to improve average steady-state FPS on this panel. |
| About 0.48 ms of worker work with eight thumbnails | Even eliminating all of that would save under half a millisecond per tick in that particular probe. GPU work was unmeasured. |
| Startup P99 reached 33.6 ms, with a 43 ms maximum | Separate startup from steady motion. A worker interval alone cannot establish which frames reached the display. |
| A deliberately slow window delayed group start to about 313 ms | Repeat with the actual WM. The probe included a simulated 34 ms main-thread delay. Preparation phases can overlap. |
| A transparent window flashes at reveal | Measure the visible pixels before, during and after the handoff. A faster scene graph alone may leave the flash unchanged. |
| Both power-mode runs reported the same Windows overlay | Treat the power comparison as inconclusive. Keep power conditions fixed for the first comparison. |

Use the same 500 ms duration and cubic Bézier curve `[0.22, 1.0, 0.36, 1.0]` throughout the comparison. It covers about 83% of the distance in 150 ms. Evaluate the first 150 ms separately. Changing easing at the same time could conceal a timing problem.

## 2. Scope and Windows constraints

Start with one monitor, SDR, horizontal slides, equal-size windows and one controlled background. Include a real incoming and outgoing workspace in the group test. Defer window resizing, vertical slides, custom shaders, gestures, shell replacement, capture pipelines and changes to the group barrier.

- **Destination ownership.** Bind the DirectComposition target to an overlay owned by the probe. [CreateTargetForHwnd](https://learn.microsoft.com/en-us/windows/win32/api/dcomp/nf-dcomp-idcompositiondevice-createtargetforhwnd) requires a target in the calling process.
- **Source eligibility.** [CreateSurfaceFromHwnd](https://learn.microsoft.com/en-us/windows/win32/api/dcomp/nf-dcomp-idcompositiondevice-createsurfacefromhwnd) wraps a layered window. The documented behavior includes losing content when the source is moved off-screen or resized to zero. A normal top-level app is an essential negative control. Successful API calls alone do not establish working pixels.
- **Cloaking.** Microsoft describes cloaking a layered child window. GlideWM uses a [shell application-view interface](https://github.com/JASSIM-ALHUMAID/GlideWM/blob/648c4b0dee1d66570e93db27d25b2f40b1e7a4ab/packages/wm-platform/src/platform_impl/windows/native_window.rs#L703-L733). Test both paths separately on disposable windows. A child-window result cannot qualify the production path.
- **Transparency.** Uniform alpha, per-pixel alpha and app-managed backdrops need separate fixtures. [Mica and Acrylic](https://learn.microsoft.com/en-us/windows/apps/develop/ui/system-backdrops) have different semantics. A translucent-looking app may have no usable layered surface.
- **Presentation.** [Commit](https://learn.microsoft.com/en-us/windows/win32/api/dcomp/nf-dcomp-idcompositiondevice-commit) submits pending changes on a device. It cannot promise an atomic swap with an independently uncloaked third-party window. [DwmFlush](https://learn.microsoft.com/en-us/windows/win32/api/dwmapi/nf-dwmapi-dwmflush) is useful for pacing, but does not certify every displayed pixel.

Do not change third-party window styles to force eligibility. Avoid undocumented DWM exports, injected code, permanent capture sessions and global power or priority changes. The first experiment needs none of them.

## 3. Prototype sequence

### A. Establish a controlled reference

Build a standalone Windows x64 Rust probe alongside a small helper process, isolated from the normal WM build. Use the repository's pinned toolchain and compatible `windows` bindings. The helper owns the source windows and monitors the probe process so it can restore or close them if the renderer exits. The probe owns the overlay and visual tree. Use a non-activating overlay with a fixed test area and an emergency cancel key.

1. Draw a checkerboard behind the source. Give the source a solid patch, fine text, transparent edges and a corner marker that changes on a known schedule. Keep the color-measurement patch static.
2. Record the native appearance against both light and dark backgrounds. Record the same scene through a DWM thumbnail. Preserve the same geometry, scale, focus and background.
3. Reproduce the flash with the existing handoff first. If it does not occur, record the failing real application, focus change, opacity source, wallpaper and effect settings before drawing any conclusion.
4. Run a same-process layered child as a positive control. This verifies device initialization, visual placement, clipping and presentation independently of foreign-window support.

### B. Test the hardest dependency first

Run this matrix before building the multi-window benchmark.

| Source | What to test | Interpretation |
|---|---|---|
| Same-process layered child | Visible, then cloaked by its owner | Establish that the test rig works. |
| Separate-process layered top-level window at 70% opacity | Visible, then owner-cloaked, then GlideWM-style cloak in a fresh run | Essential test for foreign surfaces and uniform transparency. |
| Separate-process per-pixel alpha window | Repeat with transparent corners and a changing marker | Detect black fills, stale frames, halos and lost alpha. |
| Separate-process ordinary top-level window | Attempt acquisition without changing its styles | Establish coverage and exercise fallback on failure. |
| Real terminal with transparency, browser and editor | Inspect eligible sources with permission on a test desktop, then try a mixed workspace | Establish whether the feature would help the actual workload. |

For each case, record creation and commit errors, visible content, marker updates, crop, opacity and the first and last correct frame. Verify that new marker values appear **after** cloaking. A retained image can pass a still-image check while being unsuitable for live animation.

**Stop rule.** If controlled foreign layered sources are blank, frozen or visually wrong under the production cloak, stop the migration experiment. If the control itself fails, diagnose the harness first. If only selected source types work, measure how often an entire real workspace qualifies before spending time on optimization.

### C. Isolate the handoff flash

The [current worker](https://github.com/JASSIM-ALHUMAID/GlideWM/blob/648c4b0dee1d66570e93db27d25b2f40b1e7a4ab/packages/wm/src/animation/worker.rs#L883-L899) retains the thumbnail for one extra worker frame after observing uncloak. That protects against a blank frame. If two identical 70% alpha layers overlap, ordinary source-over blending yields 91% effective opacity. That is a diagnostic prediction, not a confirmed description of DWM's output.

| Visible symptom | Hypothesis | Discriminating test |
|---|---|---|
| Window briefly gets more opaque only at reveal | Duplicate layers overlap | Compare zero, one and two extra worker frames after observing uncloak. |
| Entire slide looks too opaque or too faint | The proxy represents alpha differently | Compare the stationary proxy alone with the native reference on both backgrounds. |
| A blank patch appears when overlap is removed | The native window is not visible yet | Restore the conservative handoff and measure the missing frame. |
| Only the background blur or tint changes | Focus or backdrop material changed | Repeat a focus change with animation disabled and Windows effects held constant. |

Compare three arms using the same targets and timing.

- **A — Current DWM.** Preserve the existing reveal and cleanup sequence.
- **B — Adjusted DWM.** Vary only the extra retention interval on controlled fixtures. Keep the uncloak check and recovery timeout.
- **C — DirectComposition.** Start with the same reveal policy as A. Then apply the best safe policy from B to isolate the benefit of the renderer.

Film the display at 120 or 240 fps if available, with exposure locked. For automated measurements, sample only the controlled patch and reference background. Inspect both entry and exit. Do not infer displayed FPS from worker ticks or count repeated camera frames as dropped display frames. Avoid a blind crossfade or a second opacity multiplier until the measured pixels establish the cause.

### D. Build the parent-visual benchmark only after B passes

Use a fixed viewport above the moving workspaces. Otherwise the clip can travel with the content and expose pixels on adjacent monitors.

```mermaid
flowchart TD
    A[Probe overlay] --> B[Fixed monitor clip]
    B --> C[Outgoing workspace]
    B --> D[Incoming workspace]
    C --> E[Window visuals in stacking order]
    D --> F[Window visuals in stacking order]
```

Create one composition device and target for the test monitor. Attach eligible source surfaces to child visuals. Set child offsets and stacking once. Use the same elapsed-time samples as GlideWM's [existing timeline](https://github.com/JASSIM-ALHUMAID/GlideWM/blob/648c4b0dee1d66570e93db27d25b2f40b1e7a4ab/packages/wm/src/animation/timeline.rs#L103-L134). Update only the two parent offsets and submit one commit per tick. Keep pacing equivalent to the baseline. A later experiment may compare compositor-driven animation separately.

Benchmark 1, 8 and 12 total windows. Use one window against an empty workspace, then 4+4 and 6+6. Repeat with overlap and keep total visible area comparable. Record setup and teardown separately from steady motion. Exclude resized windows, mismatched translations and incompatible stacking from the first fast path.

## 4. Measurement protocol

Use release builds on an interactive Windows desktop. Run 5 warm-ups and at least 30 measured switches per arm and condition for screening. Alternate the order of A, B and C. Split cold starts after at least 3 seconds idle from repeat switches within 1 second of completion. GlideWM currently retains its overlay for [1.5 seconds](https://github.com/JASSIM-ALHUMAID/GlideWM/blob/648c4b0dee1d66570e93db27d25b2f40b1e7a4ab/packages/wm/src/animation/worker.rs#L101-L106).

| Metric | Measurement |
|---|---|
| Startup | From command receipt inside the WM to first visible displacement. Separately time overlay creation, acquisition, cover, release, last ready window, first nonzero sample and submission. For a standalone probe label the starting event as probe initiation. |
| Motion | Record interval distributions for startup, first 150 ms and remaining motion. Report median, P95, maximum and counts above 25 ms and 33.3 ms on the 60 Hz panel. Treat these as late-interval indicators. |
| Handoff | Count flashes, blanks, stale content, incorrect stacking and visible jumps. Compare stable patch brightness with native reference and report worst excursion and duration. |
| Work | Measure CPU time, elapsed submission time, composition waits, number of child updates and commits separately. Use a Windows GPU trace for GPU work where available. |
| Resources | Record private bytes, graphics memory, handle count and idle CPU before warm-up, after repeated switches and after cleanup. Compare energy over equal workloads if measurable. |
| Coverage | Count eligible windows, fully eligible switches, fallbacks and causes. A single incompatible window can disqualify a whole group. |

Buffer timings in memory and write them after each run. Keep window titles, application content and raw screenshots out of routine logs. Save the OS build, GPU and driver, display settings, verified power profile, build revision, timing curve and test case. Use at least 100 switches per finalist for a P95 comparison. Reserve per-switch P99 conclusions for a larger sample and always report the sample count.

## 5. Decision and release criteria

These are proposed engineering thresholds for the first 60 Hz laptop, not Windows guarantees. A visible correctness failure outweighs a CPU saving.

| Gate | Proposed requirement |
|---|---|
| Useful coverage | The affected terminal works in the real cloak path and at least one representative mixed workspace can use the fast path. Record the percentage of normal switches that qualify. |
| Visual correctness | No observed flashes, blanks, stuck windows or stacking failures across 100 measured switches per supported transparency case. Review captured outliers. |
| Responsiveness | Compared with the best safe DWM arm, median first motion stays within half a refresh interval and P95 within one interval. Late-interval frequency must not increase consistently. |
| Benefit | Either resolve a reproducible visual defect that DWM still exhibits, or improve P95 first motion by at least one refresh interval, or enable a specifically wanted effect with measured acceptable cost. |
| Resource use | No sustained growth after warm-up and 500 switches. No continuous rendering when idle. Investigate reproducible GPU or energy regressions before accepting. |
| Recovery | Pass reversal, interruption, window exit, failed commit, renderer crash, pause, WM shutdown and monitor removal without leaving an eligible window hidden or an overlay blocking input. |

If both paths fix the flash and feel equally responsive, prefer the DWM adjustment. If DirectComposition only improves a synthetic benchmark, leave it experimental. If compatibility is promising but real-device evidence is missing, mark the outcome **inconclusive**.

## 6. Integration only after a positive result

1. Add an opt-in backend for translation-only workspace switches. Leave the production default and existing configuration untouched until validation is complete.
2. Preserve the current planner, group readiness, focus logic, animation clock, window ownership and recovery watcher. The [worker interface](https://github.com/JASSIM-ALHUMAID/GlideWM/blob/648c4b0dee1d66570e93db27d25b2f40b1e7a4ab/packages/wm/src/animation/worker.rs#L190-L219) updates one thumbnail at a time. Introduce a group-level preparation and submission path only where needed.
3. Choose a renderer for the whole switch before hiding visible windows. If any source is unsupported, retain the DWM path for the entire group. Avoid splitting stacking order across competing overlays.
4. On mid-animation failure, cancel stale work, restore the intended native layout and visibility, then release the overlay. Keep inactive workspaces hidden. Use the current ownership and sequence checks so late callbacks cannot reveal the wrong workspace.
5. Test real apps, rapid reversals, multiple monitors, negative coordinates, mixed DPI, display changes and suspend/resume on physical hardware. Keep a single switch back to the original backend.

### Results to bring back

- A compatibility matrix with separate columns for visible, cloaked, live, alpha-correct and safe reveal.
- A short before-and-after clip of the same controlled transparency case, with the reveal frame identified.
- Timing and resource summaries for each arm, plus raw anonymized measurements and fallback counts.
- A one-paragraph recommendation choosing **keep DWM**, **adjust the DWM handoff**, **offer opt-in DirectComposition**, or **collect more evidence**.

The first milestone ends when the foreign-window test and transparency comparison produce a clear decision. A full compositor or desktop shell is outside this plan.
