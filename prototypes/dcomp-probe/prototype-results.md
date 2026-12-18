# GlideWM · DirectComposition prototype — results and analysis

**Decision under review** · Should GlideWM use DirectComposition for workspace slides?  
**Baseline** · GlideWM v0.2.0, commit `648c4b0` (`my-glide`)  
**Branch** · `dcomp-prototype`  
**Date** · 19 December 2026  
**Status** · Executed on the baseline machine. Probe code and raw measurements accompany this report.

---

## 1. Short verdict

**Keep DWM thumbnails.** On this baseline (Windows 11 build 26200, x64), `IDCompositionDevice::CreateSurfaceFromHwnd` only succeeds for windows owned by the calling process. Every foreign source tested — uniform-alpha layered, per-pixel-alpha layered and plain top-level, plus a real foreground application window — returned `E_INVALIDARG` (`0x80070057`). GlideWM animates *other* processes' windows, so the DirectComposition path cannot represent a real workspace on this build.

Even for same-process sources, the surface was not a faithful proxy:

| Property | Native window | DirectComposition surface |
|---|---|---|
| Uniform 70 % alpha | `(219, 130, 98)` over light backdrop | `(214, 86, 40)` — presented **opaque** |
| Marker updates while visible | live | live (4 distinct phases) |
| Under owner `SW_HIDE` | hidden | **blank** (backdrop visible) |
| Under shell cloak (`DWMWA_CLOAKED = 2`) | hidden | **blank** |
| After uncloak, source hidden again | n/a | still **blank** |

The parent-visual idea itself is cheap: with 8 windows, submitting two parent offsets and one commit took **0.079 ms median / 0.142 ms P95** per tick, versus **0.612 ms / 0.931 ms** for eight `DwmUpdateThumbnailProperties` calls. That saves ~0.53 ms of submission work per tick but did not change the frame cadence at all (both arms are `DwmFlush`-bound at ~16.6 ms on this 60 Hz panel).

The DWM handoff finding is separate and actionable: a 70 %-alpha layered window is rendered **fully opaque** by its DWM thumbnail, so any frame where the thumbnail overlaps the just-revealed window shows the window at full opacity. A thumbnail of a `SW_HIDE`n window is not content at all but a gray placeholder with an icon.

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

The probe ran on the interactive desktop. Its windows are non-activating and were confined to a 640×420 area (matrix/handoff) and a 960×560 area (group benchmark). A watchdog terminated the probe after the configured timeout in every run.

---

## 3. What was built

A standalone Rust workspace at [`prototypes/dcomp-probe/`](README.md), outside the GlideWM
workspace (`packages/*`), with:

- **`probe.exe`** — owns the checkerboard backdrop, the transparent topmost
  DirectComposition overlay, the same-process layered fixtures, the DWM thumbnail
  overlay and all measurement.
- **`source-helper.exe`** — a separate process owning the "foreign" source windows
  (uniform 70 % layered, per-pixel-alpha layered, plain top-level). It watches the
  probe process and exits when the probe dies, so fixtures can never be left behind.

Each source paints a fixture scene: a static orange patch, a phase marker that
changes every 120 ms, fine monospace text, a second phase marker in the corner and a
green frame. The probe measures the composed desktop by `BitBlt` from the screen DC
into a 32-bit DIB, samples small regions and saves BMP snapshots of the interesting
states. No third-party window style was changed; no code was injected; no capture
session was left running.

Raw outputs:

| File | Contents |
|---|---|
| [`results/matrix.json`](results/matrix.json) | Compatibility matrix, final run |
| [`results/handoff.json`](results/handoff.json) | Handoff flash arms, final run |
| [`results/group.json`](results/group.json) | Parent-visual vs thumbnail benchmark |
| [`results/diag.json`](results/diag.json) | Shell-view and surface diagnostic |
| `results/raw/*.png` | Snapshots (native / thumbnail-only / overlap, group mid-switch) |

Reproduce:

```powershell
cd prototypes\dcomp-probe
cargo build --release --offline
.\target\release\probe.exe --scenario all --out results\report.json
```

---

## 4. Experiment A/B — compatibility matrix

Cases were run in this order on one overlay: same-process layered child,
same-process layered top-level, foreign layered 70 %, foreign per-pixel alpha,
foreign plain top-level. For each case the probe recorded the native appearance,
the proxy appearance, marker liveness, then owner-hide, owner-show and shell
cloak (`IApplicationView::SetCloak(1, 2)`) phases.

| Source | Acquire | Visible | Live while visible | Alpha correct | Under cloak/hide |
|---|---|---|---|---|---|
| Same-process layered child | window creation failed | — | — | — | — |
| Same-process layered top-level (70 %) | `S_OK` | yes | yes (4 phases) | **no** — opaque | **blank** |
| Foreign layered top-level (70 %) | `E_INVALIDARG` | — | — | — | — |
| Foreign per-pixel alpha | `E_INVALIDARG` | — | — | — | — |
| Foreign plain top-level | `E_INVALIDARG` | — | — | — | — |

Diagnostic [`results/diag.json`](results/diag.json), which additionally attempts
acquisition on a same-process plain popup and the real foreground app window:

| Window | Shell view | `CreateSurfaceFromHwnd` |
|---|---|---|
| Probe backdrop (same process, plain popup) | none | **`S_OK`** |
| Foreground application window (foreign, real app) | present | `E_INVALIDARG` |
| Helper layered top-level (foreign) | none | `E_INVALIDARG` |

### 4.1 Acquisition is bounded by process ownership

The documented contract says the source must be a layered window. The measurements
show a different practical boundary on this build:

- A plain, non-layered popup **of the probe itself** was accepted (`S_OK`).
- A layered top-level window **of the helper process** was rejected, as was a real
  foreground application window.

So ownership, not layeredness, was the deciding factor in every observed case. The
probe did not separate process ownership from thread ownership (a window created on
another thread of the same process was not tested), but GlideWM's sources are
foreign on both counts, so the distinction does not change the conclusion.

### 4.2 The proxy loses uniform alpha

Native 70 % orange over the light backdrop is `(219, 130, 98)`. The surface
presented `(214, 86, 40)` — exactly the opaque patch color. Recovering the opaque
source from the native blend gives the same value, and the double-alpha prediction
`0.7·source + 0.3·native` would be `(215.6, 92.9, 52.4)`, which is not what was
shown. The overlay's `SetLayeredWindowAttributes` alpha is applied when DWM composes
the real window, not baked into the surface that DirectComposition wraps.

### 4.3 The proxy goes blank when the source is cloaked

While the source was visible the surface was live (marker changed through all four
phases). As soon as the source was hidden by its owner, or shell-cloaked, the patch
area showed only the backdrop (`232, 232, 232`) with a single marker value for the
whole 900 ms series. After uncloaking and hiding the source again the surface was
still blank. This is the plan's stop condition: a retained image would at least
have been usable for static content; the surface retains nothing.

### 4.4 Layered child creation fails here

`CreateWindowExW` with `WS_CHILD | WS_EX_LAYERED` returned `NULL` with no Win32
error, for both `WS_EX_NOACTIVATE` and plain layered styles, while an otherwise
identical non-layered child succeeded. This may be specific to the session or OS
build; it could not be resolved within this run and is recorded rather than
explained.

### 4.5 Production cloak could not be exercised on controlled fixtures

The shell application-view cloak is the production hide path (`hide_method: cloak`).
From the unsigned probe, `GetViewForHwnd` returned `E_ELEMENTNOTFOUND`
(`0x8002802B`) for the probe backdrop, the helper's layered window and (after a 2 s
retry) all other test windows, while the real foreground application window had a
view immediately. One early run did cloak a probe-owned popup
(`DWMWA_CLOAKED = 2`), but this could not be reproduced. Whether GlideWM's
UIAccess installation changes this is unknown; the probe does not have UIAccess.

---

## 5. Experiment C — handoff flash

The source was a foreign 70 %-alpha layered window, proxied by a DWM thumbnail at
1:1 scale and opacity 255 over a checkerboard backdrop. Because the production
cloak was unavailable (§4.5), the source was hidden and revealed with
`ShowWindow` by its owner. Retention was time-based after the reveal
(0 ms, 16.7 ms, 33.4 ms instead of worker frames).

### 5.1 Static arms

| Arm | Patch color |
|---|---|
| Native window | `(193.6, 104.1, 72.1)` (checkerboard mix) |
| Thumbnail only, source hidden | `(220.0, 220.0, 220.0)` — gray placeholder |
| Thumbnail over native window | `(214, 86, 40)` — fully opaque source content |

The thumbnail-only snapshot (`handoff-thumb-only.png`) shows a gray gradient card
with a small window icon: a hidden source has no thumbnail content. The overlap
snapshot shows the window with **no checkerboard visible through it**; if the
thumbnail had carried the 70 % alpha, the overlap patch would be
`0.7·(214,86,40) + 0.3·(193.6,104.1,72.1) = (207.9, 91.4, 49.6)`. The measured
`(214, 86, 40)` is the opaque value.

This is stronger than the plan's 91 % prediction: the thumbnail of this uniformly
transparent window is not 70 % opaque, it is 100 % opaque.

### 5.2 Reveal arms

Distance is Euclidean RGB distance from the native steady state; `ms_off_native`
counts samples farther than 10 units.

| Retention after reveal | Max distance from native | Time off native |
|---|---|---|
| 0 ms (no extra frame) | 0.0 | 0.0 ms |
| 16.7 ms (one frame) | 42.1 | 13.5 ms |
| 33.4 ms (two frames) | 42.1 | 30.4 ms |

With one or two retained frames the window stayed at the opaque overlap state for
roughly the retention interval. With no retention no off-native sample was
captured. The one-frame retention in
[`worker.rs:883-899`](../../packages/wm/src/animation/worker.rs) exists to prevent
a blank frame; this measurement confirms it trades that risk for an opaque frame.

**Caveats.** `ShowWindow` hiding is not the production cloak, so the thumbnail
shows a placeholder instead of the live window content and the overlap is the
placeholder/content switch rather than two live layers. The flash *duration*
measurement is solid; the exact overlap color in production may differ.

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
| Submit median | **0.079 ms** | **0.612 ms** |
| Submit P95 / max | 0.142 / 0.428 ms | 0.931 / 1.861 ms |
| Interval median | 16.712 ms | 16.592 ms |
| Interval P95 / max | 19.135 / 47.607 ms | 18.960 / 49.032 ms |
| Intervals > 25 ms | 8 / 877 | 1 / 890 |
| Intervals > 33.3 ms | 2 / 877 | 1 / 890 |
| `DwmFlush` median / P95 | 16.630 / 19.022 ms | 15.979 / 18.319 ms |
| Ticks per switch (median) | 29 | 30 |
| CPU per switch, median / P95 | 0.0 / 31.25 ms | 0.0 / 31.25 ms |

The parent-visual path cuts submission work by ~7.7× (0.53 ms per tick at eight
windows) and does it with one commit instead of eight separate DWM calls. This
matches the earlier laptop observation of ~0.48 ms worker work with eight
thumbnails. It does **not** improve cadence: both arms wait on `DwmFlush` for
essentially the whole interval, and the late-interval counts are too small to
distinguish (8 vs 1 out of ~880, single run, no interleaved repetitions).

CPU time per switch is unusable: `GetProcessTimes` ticks at 15.625 ms, so the
median is 0 and the P95 is one or two quanta. No GPU trace or energy measurement
was available.

---

## 7. Analysis against the plan's gates

| Gate | Result | Evidence |
|---|---|---|
| Useful coverage | **Fail** | 0 % of foreign sources could be wrapped; every real app window is foreign. |
| Visual correctness | **Fail** | Uniform alpha is presented opaque; content disappears under cloak. |
| Responsiveness | **Not demonstrated** | Submission cost drops 0.53 ms/tick, cadence is unchanged; the P95 first-motion improvement required by the plan was not shown. |
| Benefit | **Not met** | No visual defect resolved, no one-refresh-interval P95 improvement, no new effect enabled. |
| Resource use | **Inconclusive** | CPU timer too coarse; no GPU or energy measurement; no growth observed in the DWM handle counts but not audited over 500 switches. |
| Recovery | **Fail** | After a cloak cycle the surface stayed blank with the source hidden; a proxy that never recovers cannot be used for a slide. |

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
  The probe sampled the composed desktop by `BitBlt` at ~2 ms intervals on a small
  patch instead. This detects the overlap duration but not display-level tearing
  or scanout artifacts.
- **No production cloak on fixtures.** See §4.5; the handoff arms used
  `ShowWindow`.
- **No real applications.** With foreign surfaces rejected, a terminal/browser/
  editor workspace could not be wrapped. The foreground window was only probed
  for acquisition; its content was never displayed or recorded.
- **Single machine.** One GPU, one display, one OS build, SDR, 100 % DPI, 60 Hz.
  Mixed DPI, multiple monitors, suspend/resume and negative coordinates were not
  exercised.
- **Group benchmark scope.** 8 windows only (not 1 or 12), no overlapping
  workspaces, no compositor-driven animation comparison, one run per arm with no
  interleaving.
- **Layered child creation** failed in this session and could not be diagnosed.
- **UIAccess** was not available to the probe; GlideWM's installed build may have
  shell access the probe lacks.

---

## 9. Recommendation

**Keep DWM. Do not pursue DirectComposition for workspace slides on this baseline.**
The proxy API cannot wrap foreign windows, drops uniform alpha, and retains nothing
while a source is cloaked, so it fails the coverage, correctness and recovery gates
before performance matters. The only measured advantage is 0.53 ms of submission
work per tick, which did not move the frame cadence. The one promising thread is the
DWM handoff: since the thumbnail is opaque, the one-frame drain produces a fully
opaque frame at reveal. If the flash is still reproducible with a real transparent
terminal, investigate draining on the first composed native frame instead of a
fixed extra worker frame; otherwise leave the handoff as it is. Full-screen motion
evidence from a real app on the target device is the missing piece before any
change, so the overall outcome for the visual question is **inconclusive**, while
the DirectComposition migration itself is a clear **no**.
