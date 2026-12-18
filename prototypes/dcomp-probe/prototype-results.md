# GlideWM · DirectComposition prototype — results and analysis

**Decision under review** · Should GlideWM use DirectComposition for workspace slides?  
**Baseline** · GlideWM v0.2.0, commit `648c4b0` (`my-glide`)  
**Branch** · `dcomp-prototype`  
**Date** · 19 December 2026  
**Status** · Executed on the baseline machine. Probe code and raw measurements accompany this report.

---

## 1. Short verdict

**Keep DWM thumbnails.** On this baseline (Windows 11 build 26200, x64), `IDCompositionDevice::CreateSurfaceFromHwnd` only succeeds for windows owned by the calling process. Every foreign source tested returned `E_INVALIDARG` (`0x80070057`): uniform-alpha layered, per-pixel-alpha layered and plain top-level windows, plus a real foreground application window. GlideWM animates *other* processes' windows, so the DirectComposition path cannot represent a real workspace on this build.

For same-process sources the surface works and survives cloaking, but it is not a faithful proxy:

| Property | Native window | DirectComposition surface |
|---|---|---|
| Uniform 70 % alpha | `(219, 130, 98)` over the light backdrop | `(214, 86, 40)` — presented **opaque** |
| Marker updates while visible | live | live (4 distinct phases) |
| Under DWM cloak (`DWMWA_CLOAK`, flags = 1) | hidden | **live** (documented behavior) |
| Under shell cloak (`DWMWA_CLOAKED = 2`) | hidden | **live** |
| Under owner `ShowWindow(SW_HIDE)` | hidden | **blank** (backdrop visible) |

The parent-visual idea itself is cheap: with 8 windows, submitting two parent offsets and one commit took **0.077 ms median / 0.137 ms P95** per tick, versus **0.539 ms / 0.879 ms** for eight `DwmUpdateThumbnailProperties` calls. That is ~7× less submission work, but it did not change the frame cadence at all (both arms are `DwmFlush`-bound at ~16.6 ms on this 60 Hz panel).

The DWM handoff finding is separate and reproducible: a 70 %-alpha layered window is rendered **fully opaque** by its DWM thumbnail, so any frame where the thumbnail overlaps the just-revealed window shows the window at full opacity. A thumbnail of a `SW_HIDE`n window is not content at all but a gray placeholder with an icon.

---

## 2. Environment

| Item | Value |
|---|---|
| OS | Windows 11, NT `10.0.26200` |
| CPU | AMD Ryzen 7 5700U (8 C / 16 T) |
| GPU | AMD Radeon(TM) Graphics, driver `31.0.21927.6001` |
| Machine | Lenovo 82R9 |
| Display | 1920×1200, 96 DPI (100 %), single monitor, SDR |
| Composition | DWM enabled; observed cadence ~16.6 ms (60 Hz) |
| Rust | `nightly-2026-10-21` (repository pin), `windows` 0.52.0 |
| Baseline revision | `648c4b0d` |

The probe ran on the interactive desktop. Its windows are non-activating and were confined to a 640×420 area (matrix/handoff) and a 960×560 area (group benchmark). Every run was bounded by a watchdog; all reported runs finished on their own and wrote their report.

---

## 3. What was built

A standalone Rust workspace at [`prototypes/dcomp-probe/`](README.md), outside the GlideWM
workspace (`packages/*`), with:

- **`probe.exe`** — owns the checkerboard backdrop, the transparent topmost
  DirectComposition overlay, the same-process layered fixtures, the DWM thumbnail
  overlay and all measurement.
- **`source-helper.exe`** — a separate process owning the "foreign" source windows
  (uniform 70 % layered, per-pixel-alpha layered, plain top-level). It watches the
  probe process and exits when the probe dies, so fixtures are never left behind.

Each source paints a fixture scene: a static orange patch, a phase marker that
changes every 120 ms, fine monospace text, a second phase marker in the corner and a
green frame. The probe measures the composed desktop by `BitBlt` from the screen DC
into a 32-bit DIB, samples small regions and saves BMP snapshots of the interesting
states. No third-party window style was changed; no code was injected; no capture
session was left running.

The probe binaries carry an application manifest with `supportedOS` entries for
Windows 8, 8.1 and 10/11. This is required for layered **child** windows (see §4.1).

Raw outputs:

| File | Contents |
|---|---|
| [`results/matrix.json`](results/matrix.json) | Compatibility matrix, all hide modes |
| [`results/matrix-shell.json`](results/matrix-shell.json) | Matrix restricted to shell cloak, measured on a fresh surface |
| [`results/handoff.json`](results/handoff.json) | Handoff flash arms |
| [`results/group.json`](results/group.json) | Parent-visual vs thumbnail benchmark |
| [`results/diag.json`](results/diag.json) | Shell-view and surface diagnostic |
| `results/raw/*.png` | Snapshots (native / thumbnail-only / overlap, group mid-switch) |

Reproduce:

```powershell
cd prototypes\dcomp-probe
cargo build --release --offline
cargo test --release --offline
.\target\release\probe.exe --scenario all --out results\report.json
```

---

## 4. Experiment A/B — compatibility matrix

Five source fixtures on one overlay: same-process layered child, same-process
layered top-level, foreign layered 70 %, foreign per-pixel alpha and foreign plain
top-level. Each case measured its native appearance first, then for every hide mode
(`DWMWA_CLOAK`, owner `ShowWindow`, shell cloak) acquired a fresh surface, verified
it, applied the hide, and measured the series while hidden and after the undo.

### 4.1 Layered child windows need a Windows 8 manifest

The first probe builds had no manifest, and `CreateWindowExW(WS_CHILD |
WS_EX_LAYERED)` failed with no Win32 error. Microsoft documents that layered child
windows require the application to declare Windows 8 awareness in its manifest
([win32 docs, using-windows.md](https://github.com/MicrosoftDocs/win32/blob/docs/desktop-src/winmsg/using-windows.md)).
After embedding the manifest the layered child is created and its surface acquires
with `S_OK`. This was a real defect of the harness, not a platform limit.

### 4.2 Acquisition

| Source | Acquire result |
|---|---|
| Same-process layered child | `S_OK` |
| Same-process layered top-level (70 %) | `S_OK` |
| Foreign layered top-level (70 %) | `E_INVALIDARG` |
| Foreign per-pixel alpha | `E_INVALIDARG` |
| Foreign plain top-level | `E_INVALIDARG` |

Diagnostic [`results/diag.json`](results/diag.json) also attempts a same-process
plain popup and the real foreground app window:

| Window | Shell view | `CreateSurfaceFromHwnd` |
|---|---|---|
| Probe backdrop (same process, plain popup) | none | **`S_OK`** |
| Foreground application window (foreign, real app) | present | `E_INVALIDARG` |
| Helper layered top-level (foreign) | none | `E_INVALIDARG` |

The documented contract says the source must be a layered window, but the observed
boundary is process ownership: a non-layered window of the probe was accepted, and
layered windows of other processes were rejected. The probe did not separate process
ownership from thread ownership (a window created on another thread of the same
process was not tested), but GlideWM's sources are foreign on both counts.

### 4.3 The proxy loses uniform alpha

Native 70 % orange over the light backdrop is `(219, 130, 98)`. The surface
presented `(214, 86, 40)` — exactly the opaque patch color — for both the child and
the top-level fixture, in every mode. Recovering the opaque source from the native
blend gives `(213.4, 86.3, 40.6)`, and the double-alpha prediction
`0.7·source + 0.3·native` would be `(216.0, 99.4, 57.8)`; neither matches as well as
the opaque value. The overlay's `SetLayeredWindowAttributes` alpha is applied when
DWM composes the real window, not baked into the surface that DirectComposition
wraps.

### 4.4 Cloaks preserve the proxy; `ShowWindow` hides do not

| Hide mode | Child | Top-level |
|---|---|---|
| `DWMWA_CLOAK` (flags = 1) | live | live |
| Shell cloak (flags = 2) | not applicable — no view | live |
| Owner `ShowWindow(SW_HIDE)` | blank | blank |

"Live" means the marker kept changing through four phases during the whole series
while the window was hidden; "blank" means the patch area showed only the backdrop
with one marker value. This matches Microsoft's advice to use `DWMWA_CLOAK` when
layered content must stay composed. Owner `ShowWindow` hides stop composition, so a
proxy cannot stand in for a window hidden that way. GlideWM's production path is the
shell cloak, which the proxy survives.

### 4.5 Shell application-view reachability

From the unsigned probe, `GetViewForHwnd` returned `E_ELEMENTNOTFOUND`
(`0x8002802B`) for the probe backdrop, its layered fixtures and the helper's layered
window (after a 2 s retry loop), while the real foreground application window had a
view immediately. A same-process layered top-level could still be shell-cloaked in
the matrix runs (`DWMWA_CLOAKED = 2`, no error), so the collection is not simply
"same process only". GlideWM runs with UIAccess; the probe does not, which may
explain the difference. The foreign-window cloak therefore could not be exercised
directly, but §4.2 already stops the migration before cloaking matters.

---

## 5. Experiment C — handoff flash

The source was a foreign 70 %-alpha layered window, proxied by a DWM thumbnail at
1:1 scale and opacity 255 over a checkerboard backdrop, hidden and revealed with
`ShowWindow` by its owner (the production cloak is not reachable, §4.5).

### 5.1 Static arms

| Arm | Patch color |
|---|---|
| Native window | `(193.6, 104.1, 72.1)` (mixed checkerboard average) |
| Thumbnail only, source hidden | `(220.0, 220.0, 220.0)` — gray placeholder |
| Thumbnail over native window | `(214, 86, 40)` — fully opaque source content |

The thumbnail-only snapshot (`handoff-thumb-only.png`) shows a gray gradient card
with a small window icon: a hidden source has no thumbnail content. The overlap
snapshot shows the window with no checkerboard visible through it. If the thumbnail
had carried the 70 % alpha, the overlap patch would be
`0.7·(214,86,40) + 0.3·(193.6,104.1,72.1) = (207.9, 91.4, 49.6)`. The measured
`(214, 86, 40)` is the opaque value: the thumbnail of this uniformly transparent
window is fully opaque, stronger than the plan's 91 % prediction.

### 5.2 Reveal arms

Distance is Euclidean RGB distance from the native steady state; `ms_off_native`
counts time in samples farther than 10 units. Retention is time-based after the
reveal; capture costs ~16 ms per sample, so the realized retention is quantized
(one sample interval longer than nominal).

| Retention | Max distance from native | Realized off-native time |
|---|---|---|
| 0 ms | 0.0 | 0.0 ms |
| 16.7 ms (one frame) | 42.1 | 30.1 ms |
| 33.4 ms (two frames) | 42.1 | 47.1 ms |

With one or two retained frames the window stayed at the opaque overlap state for
the measured interval; with no retention no off-native sample was captured. The
one-frame retention in
[`worker.rs:883-899`](../../packages/wm/src/animation/worker.rs) exists to prevent a
blank frame; these samples confirm the opaque frame it trades for, but do not
measure the blank-frame risk itself.

**Caveats.** `ShowWindow` hiding is not the production cloak, so the thumbnail shows
a placeholder instead of live content and the overlap is placeholder-over-window.
The durations are sample-quantized. A camera at 120/240 fps was not available.

---

## 6. Experiment D — parent-visual group benchmark

Eight fixture windows in two workspaces (4 + 4), 500 ms slide with the GlideWM
curve `[0.22, 1.0, 0.36, 1.0]`, 5 warm-ups and 30 measured switches per arm,
paced by `DwmFlush`. Sources are in-process windows (foreign surfaces are
rejected); the thumbnail arm uses the same eight windows.

| Metric (per tick unless noted) | DirectComposition parent visuals | DWM thumbnails |
|---|---|---|
| Property calls | 4 (2 offsets × X/Y) | 8 thumbnail updates |
| Commits | 1 | 0 |
| Submit median | **0.077 ms** | **0.539 ms** |
| Submit P95 / max | 0.137 / 0.789 ms | 0.879 / 1.465 ms |
| Interval median | 16.661 ms | 16.663 ms |
| Interval P95 / max | 18.259 / 48.983 ms | 18.519 / 83.322 ms |
| Intervals > 25 ms | 1 / 879 | 1 / 888 |
| Intervals > 33.3 ms | 1 / 879 | 1 / 888 |
| `DwmFlush` median / P95 | 16.583 / 18.144 ms | 16.075 / 17.933 ms |
| Ticks per switch (mean) | 29.3 | 29.6 |
| CPU per switch, median / P95 | 0.0 / 0.0 ms | 0.0 / 15.625 ms |

The parent-visual path cuts submission work by ~7× (0.46 ms per tick at eight
windows) with one commit instead of eight DWM calls. This matches the earlier
laptop observation of ~0.48 ms worker work with eight thumbnails. It does **not**
improve cadence: both arms wait on `DwmFlush` for essentially the whole interval,
and the late-interval counts are too small to distinguish (1 vs 1 out of ~880,
single run, no interleaved repetitions).

CPU time per switch is unusable: `GetProcessTimes` ticks at 15.625 ms, so the median
is 0 and the P95 is one quantum. No GPU trace or energy measurement was available.

---

## 7. Analysis against the plan's gates

| Gate | Result | Evidence |
|---|---|---|
| Useful coverage | **Fail** | 0 % of foreign sources could be wrapped; every real app window is foreign. |
| Visual correctness | **Fail** | Uniform alpha is presented opaque; owner-hide blanks the proxy. |
| Responsiveness | **Not demonstrated** | Submission cost drops ~0.46 ms/tick, cadence unchanged; no P95 first-motion improvement. |
| Benefit | **Not met** | No visual defect resolved, no one-refresh-interval improvement, no new effect enabled. |
| Resource use | **Inconclusive** | CPU timer too coarse; no GPU or energy measurement; handle counts not instrumented. |
| Recovery | **Pass for cloaks, fail for owner hide** | Proxy survives `DWMWA_CLOAK` and shell cloak; it goes blank under `ShowWindow` hide. |

Plan stop rule (§3B): *"If controlled foreign layered sources are blank, frozen or
visually wrong under the production cloak, stop the migration experiment."* The
sources could not even be acquired, which is strictly earlier than that condition.
The migration experiment is stopped.

The remaining open question is not about DirectComposition but about the DWM
handoff: the overlap frame really is fully opaque for a uniformly transparent
window, and the one-frame drain is what produces it. That is worth a focused
follow-up (conditional drain on the first composed native frame, with a real
terminal as the fixture) before any code change.

---

## 8. Limitations

- **No camera film.** The plan asks for 120/240 fps filming with locked exposure.
  The probe sampled the composed desktop by `BitBlt`; each capture costs ~16 ms, so
  the flash durations are one-sample-interval quantized. Display-level tearing or
  scanout artifacts cannot be seen this way.
- **Production cloak on foreign fixtures** could not be exercised (§4.5). The
  handoff arms used `ShowWindow`.
- **No real applications as sources.** Foreign surfaces are rejected, so a
  terminal/browser/editor workspace could not be wrapped. The foreground window was
  only probed for acquisition; its content was never displayed or recorded.
- **Per-pixel alpha and app-managed backdrops** could only be tested for acquisition
  (both foreign). No same-process per-pixel fixture was built.
- **Single machine.** One GPU, one display, one OS build, SDR, 100 % DPI, 60 Hz.
  Mixed DPI, multiple monitors, negative coordinates and suspend/resume were not
  exercised.
- **Group benchmark scope.** 8 windows only (not 1 or 12), no overlapping
  workspaces, no compositor-driven animation comparison, one run per arm.
- **UIAccess** was not available to the probe; GlideWM's installed build may have
  shell access the probe lacks.

---

## 9. Recommendation

**Keep DWM. Do not pursue DirectComposition for workspace slides on this baseline.**
The proxy API cannot wrap foreign windows, so it fails the coverage gate before
performance matters; it also presents uniform alpha opaque, which would make every
transparent window pop at reveal. The only measured advantage is ~0.46 ms of
submission work per tick, which did not move the frame cadence. Two pieces of the
plan did come out positive and should be kept for any future attempt: the proxy
survives both DWM and shell cloaks (only `ShowWindow` hides blank it), and the
parent-visual submission cost is genuinely low. The one actionable thread is the
DWM handoff: since the thumbnail is opaque, the one-frame drain produces a fully
opaque frame at reveal. If the flash is still reproducible with a real transparent
terminal, investigate draining on the first composed native frame instead of a
fixed extra worker frame; otherwise leave the handoff as it is. Full-screen motion
evidence from a real app on the target device is the missing piece before any
change, so the overall outcome for the visual question is **inconclusive**, while
the DirectComposition migration itself is a clear **no**.

---

## Appendix A — Verification pass

An independent agent re-read the probe, ran the unit tests and re-ran all four
scenarios into separate files before the corrections above. It reproduced:

- the foreign acquisition failures and the in-process `S_OK` (three runs),
- the opaque proxy `(214, 86, 40)` versus native `(219, 130, 98)`,
- live markers while visible, blank under owner hide,
- the handoff static colors exactly, and the reveal-arm distances/ durations within
  one sample interval,
- the group submission ratio (0.075 vs 0.533 ms in its run), cadence ~16.6 ms and
  30 switches per arm.

It also flagged real defects that were fixed in this revision: a mislabelled
`patch_over_background` field, an off-by-one-interval duration estimate, the
handoff snapshots ignoring `--out`, dead code, a missing `diag` in
`--scenario all`, leaked diagnostic windows, unchecked window indexing, missing
unit tests, and several overstated report claims (watchdog termination, handle
counts, sampling rate, shell-cloak wording, a stale double-alpha prediction). The
missing-manifest hypothesis came from the user, and the `DWMWA_CLOAK` test the
docs recommend was added in this revision; both changed the conclusions above.
