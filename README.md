<div align="center">

<img src="./resources/assets/icon.png" width="88" alt="" />

# GlideWM

**A keyboard-driven window manager for Windows. Scroll through windows, split tiles, and give each workspace its own layout.**

[![Windows checks](https://github.com/JASSIM-ALHUMAID/GlideWM/actions/workflows/windows-checks.yml/badge.svg?branch=my-glide)](https://github.com/JASSIM-ALHUMAID/GlideWM/actions/workflows/windows-checks.yml?query=branch%3Amy-glide)

[Installation](#installation) · [Shortcuts](#default-keybindings) · [Configuration](#config-documentation) · [Migration](#migrating-from-glazewm) · [FAQ](#faq) · [Contributing](CONTRIBUTING.md)

[![Animated walkthrough of a vertical strip switching to horizontal, followed by a BSP workspace split](./resources/assets/glidewm-preview.webp)](https://github.com/JASSIM-ALHUMAID/GlideWM/raw/refs/heads/my-glide/resources/assets/GlideWM.mp4)

[**Download the 24-second walkthrough with sound**](https://github.com/JASSIM-ALHUMAID/GlideWM/raw/refs/heads/my-glide/resources/assets/GlideWM.mp4) · Animated illustration · MP4 · 4 MB

</div>

## Three layouts, one keyboard

Open a browser between your editor and terminal on a scrolling workspace. The browser gets its own space while the other windows keep their size. Press **Alt+J** to move down the strip, **Alt+V** to turn it sideways, then **Alt+L** to move right.

| Layout | Where the next window goes | Try it for |
| --- | --- | --- |
| **Scrolling** | Next to the focused window in a vertical or horizontal strip. Focus brings it into view. | Keeping several documents at a comfortable reading size |
| **BSP** | Into half of the focused tile. By default, the longer side splits. | A large editor beside a browser and terminal stacked together |
| **Tiling** | Into a shared row or column. Change direction to start a nested split. | Comparing a few windows on one screen |

**Alt+Shift+V** cycles layouts. The default `keep` setting preserves the existing arrangement and applies the new layout to incoming windows. Use `layout.switch_behavior: reflow` to rearrange the open windows immediately.

### Try the walkthrough

The [sample config](resources/assets/sample-config.yaml) starts with vertical scrolling and animations off. To reproduce the walkthrough, edit the matching sections of your config as shown below. Keep any other workspaces and keybindings you use.

```yaml
general:
  hide_method: cloak
  animations:
    enabled: true

layout:
  default: scrolling
  switch_behavior: keep
  scrolling:
    axis: vertical
    align: center
    window_height: 0.7
    window_width: 0.7

workspaces:
  - name: '1'
  - name: '2'
    layout: bsp
  - name: '3'
    layout: tiling
```

Reload with **Alt+Shift+R**. On workspace 1, open three windows and try the strip shortcuts above. Switch to workspace 2 with **Alt+2**, open two windows, focus the right one, then press **Alt+Enter** to split it with a command prompt. Press **Alt+F** twice to go fullscreen and return. **Alt+1** brings you back to the strip.

## What's new

- **Scrolling and resizing.** Moving a focused tile keeps it in view. Manual scrolling stays put until focus or layout changes. Percentage steps use the viewport even on long strips.
- **Fullscreen and floating.** Returning to the strip restores the previous size. In BSP, GlideWM checks whether the saved slot still fits before choosing a new split.
- **Session changes.** A renamed workspace keeps its position even if it closes while empty. Reloading restores the names from disk and updates subscribers.
- **Pause and recovery.** Pausing settles animations. Resuming reapplies the layout. A separate watcher can reveal hidden windows and bring parked windows back after a crash.
- **Optional animation.** Desktop Window Manager (DWM) thumbnails animate workspace switches, window opens and moves. Configure each transition in [Animations](#config-animations).

## Installation

The portable build targets **Windows x64**. Exit any running window manager before starting another copy. GlideWM can rearrange windows that are already open.

### Try a portable build

1. Open [Windows checks for my-glide](https://github.com/JASSIM-ALHUMAID/GlideWM/actions/workflows/windows-checks.yml?query=branch%3Amy-glide). Sign in to GitHub and choose a successful run from the last seven days.
2. Download **GlideWM-Windows-x64** under **Artifacts** and extract the ZIP. Keep `glidewm.exe`, `glidewm-watcher.exe` and `glidewm-cli.exe` together.
3. Run `glidewm.exe`. On first launch it creates `%USERPROFILE%\.glidewm\config.yaml` if the file is missing. **Alt+Shift+P** pauses or resumes management. **Alt+Shift+E** exits.

The unsigned portable build manages ordinary desktop apps. For a tagged build, see [Releases](https://github.com/JASSIM-ALHUMAID/GlideWM/releases). Older releases may lack features documented here.

<details>
<summary>Test the layouts without editing your normal config</summary>

The checks artifact includes [layout-test.yaml](resources/assets/layout-test.yaml), a separate four-workspace profile with animations enabled. Exit GlideWM, open PowerShell in the extracted folder and run

```powershell
.\glidewm.exe start --config .\layout-test.yaml
```

Use **Alt+1** for scrolling, **Alt+2** for BSP and **Alt+4** for tiling. This profile has its own shortcuts, listed in the file. Launch apps yourself. Exit with **Alt+Shift+E**, then start normally to use your regular config again.

</details>

### Build from source

Install Git, [Rust via rustup](https://rustup.rs/) and Visual Studio Build Tools with the **Desktop development with C++** workload and Windows SDK. The repository selects nightly Rust. Run these commands in PowerShell.

```powershell
git clone --branch my-glide https://github.com/JASSIM-ALHUMAID/GlideWM.git
cd GlideWM
cargo build --release --locked -p wm -p wm-watcher -p wm-cli
.\target\release\glidewm.exe
```

### Install for daily use

Run one script from the repository root. Both scripts build, register GlideWM to start at login and launch it.

| PowerShell command | Installation |
| --- | --- |
| `.\resources\scripts\install-local-user.ps1` | Installs to `%LOCALAPPDATA%\Programs\GlideWM` and adds the CLI to your user PATH. No administrator prompt. |
| `.\resources\scripts\install-local.ps1` | Builds with UIAccess to manage elevated apps. Requires administrator access, installs under Program Files and trusts a locally generated signing certificate machine-wide. Review the [script](resources/scripts/install-local.ps1) before running it. |

### The CLI

With GlideWM running, open PowerShell in the portable folder or `target\release`. These examples assume workspace 1 is focused with a vertical strip and workspace 2 is active.

```powershell
.\glidewm-cli.exe query workspaces
.\glidewm-cli.exe command set-layout --layout bsp --workspace 2
.\glidewm-cli.exe command scroll --direction down --amount 10%
.\glidewm-cli.exe command center-focused
```

The install scripts name the CLI `cli\glidewm.exe`. With that directory on your PATH, use `glidewm query workspaces` from a new shell.

### IPC compatibility

Use the CLI from the same build as the window manager. Custom clients connecting to `ws://127.0.0.1:6123` now send a versioned JSON request such as `{"protocolVersion":2,"args":["query","workspaces"]}`. Keep each argument separate, including workspace names with spaces. Subscriptions begin with a snapshot and can resynchronize after missed events.

The [sample config](resources/assets/sample-config.yaml) enables queries, subscriptions and window control. IPC callers need explicit permission to use `shell-exec`. Browser origins are blocked by default. Permissions apply to new requests after a config reload. Restart GlideWM after changing allowed origins or connection and message limits.

## Migrating from GlazeWM

GlideWM is an independent Windows fork of [GlazeWM](https://github.com/glzr-io/glazewm). Keep a copy of your original config and check these paths and keys when migrating.

| GlazeWM                          | GlideWM                                     |
| -------------------------------- | ------------------------------------------- |
| `%userprofile%\.glzr\glazewm\`   | `%userprofile%\.glidewm\`                   |
| `GLAZEWM_CONFIG_PATH`            | `GLIDEWM_CONFIG_PATH`                       |
| `glazewm.exe`                    | `glidewm.exe`                               |
| `general.layout_switch`          | `layout.switch_behavior`                    |
| `workspaces[].scroll`            | `layout.scrolling` (+ `layout_overrides`)    |
| `workspaces[].bsp`               | `layout.bsp` (+ `layout_overrides`)         |

The legacy layout keys are deprecated. When both forms are present, the newer keys take precedence.

Workspaces default to the `scrolling` layout. To keep GlazeWM's tiling behavior, set
`layout.default: 'tiling'`.

Unknown keys inside the `layout` block (and the per-workspace `scroll`, `bsp`, and
`layout_overrides` blocks) cause a config error.

## Default keybindings

These shortcuts come from the [sample config](resources/assets/sample-config.yaml). Your existing config takes precedence.

| Shortcut | Action |
| --- | --- |
| **Alt + H / J / K / L** or **Alt + arrows** | Focus left, down, up or right |
| **Alt + Shift + H / J / K / L** or **Alt + Shift + arrows** | Move the focused window |
| **Alt + V** | Flip the scrolling axis on a strip item or change the split direction in tiling |
| **Alt + Shift + V** | Cycle workspace layouts |
| **Alt + R**, then **+** or **−** | Cycle scrolling size presets. Press **Esc** to leave resize mode |
| **Alt + U / P** · **Alt + I / O** | Decrease or increase width · decrease or increase height |
| **Alt + Space** | Cycle focus between window types |
| **Alt + Shift + Space** · **Alt + T** | Toggle floating · toggle tiling |
| **Alt + F** · **Alt + M** | Toggle fullscreen · toggle minimized |
| **Alt + 1–9** · **Alt + Shift + 1–9** | Switch workspace · move the window there and follow it |
| **Alt + A / S** · **Alt + D** | Previous or next active workspace · recent workspace |
| **Alt + Enter** · **Alt + Shift + Q** | Open Command Prompt · close the focused window |
| **Alt + Shift + P** | Pause or resume GlideWM |
| **Alt + Shift + R** · **Alt + Shift + W** | Reload config · redraw windows |
| **Alt + Shift + E** | Exit GlideWM |

## Config documentation

Edit [the generated YAML](resources/assets/sample-config.yaml) at `%USERPROFILE%\.glidewm\config.yaml`. GlideWM checks an explicit `--config` path first, then `GLIDEWM_CONFIG_PATH`, then the default path. To try a separate file, run

```powershell
.\glidewm.exe start --config "$HOME\.glidewm\alternate.yaml"
```

[General](#config-general) · [Keybindings](#config-keybindings) · [Gaps](#config-gaps) · [Layouts](#config-layouts) · [Animations](#config-animations) · [Workspaces](#config-workspaces) · [Window rules](#config-window-rules) · [Window effects](#config-window-effects) · [Window behavior](#config-window-behavior) · [Binding modes](#config-binding-modes)

### Config: General

```yaml
general:
  # Commands to run when the WM has started (e.g. to run a script or launch
  # another application).
  startup_commands: []

  # Commands to run just before the WM is shutdown.
  shutdown_commands: []

  # Commands to run after the WM config has reloaded.
  config_reload_commands: []

  # Whether to automatically focus windows underneath the cursor.
  focus_follows_cursor: false

  # Whether to switch back and forth between the previously focused
  # workspace when focusing the current workspace.
  toggle_workspace_on_refocus: true

  cursor_jump:
    # Whether to automatically move the cursor on the specified trigger.
    enabled: true

    # Trigger for cursor jump:
    # - 'monitor_focus': Jump when focus changes between monitors.
    # - 'window_focus': Jump when focus changes between windows.
    trigger: "monitor_focus"
```

### Config: Keybindings

The available keyboard shortcuts can be customized via the `keybindings` option. A keybinding consists of one or more key combinations and one or more commands to run when pressed.

It's recommended to use the alt key for keybindings. The Windows key is unfortunately a pain to remap, since the OS reserves certain keybindings (e.g. `lwin+l`).

```yaml
keybindings:
  # Command(s) to run.
  - commands: ["focus --workspace 1"]

    # Key combination(s) to trigger the keybinding.
    bindings: ["alt+1"]

  # Multiple commands can be run in a sequence (e.g. to move a window to a
  # workspace + focus workspace).
  - commands: ["move --workspace 1", "focus --workspace 1"]
    bindings: ["alt+shift+1"]
```

**Full list of keys that can be used for keybindings:**

<details>
<summary>Keys list</summary>

| Key                   | Description                                                               |
| --------------------- | ------------------------------------------------------------------------- |
| `a` - `z`             | Alphabetical letter keys                                                  |
| `0` - `9`             | Number keys                                                               |
| `numpad0` - `numpad9` | Numerical keypad keys                                                     |
| `f1` - `f24`          | Function keys                                                             |
| `shift`               | Either left or right SHIFT key                                            |
| `lshift`              | The left SHIFT key                                                        |
| `rshift`              | The right SHIFT key                                                       |
| `control`             | Either left or right CTRL key                                             |
| `lctrl`               | The left CTRL key                                                         |
| `rctrl`               | The right CTRL key                                                        |
| `alt`                 | Either left or right ALT key                                              |
| `lalt`                | The left ALT key                                                          |
| `ralt`                | The right ALT key                                                         |
| `lwin`                | The left ⊞ Windows logo key                                               |
| `rwin`                | The right ⊞ Windows logo key                                              |
| `space`               | The spacebar key                                                          |
| `escape`              | The ESCAPE key                                                            |
| `back`                | The BACKSPACE key                                                         |
| `tab`                 | The TAB key                                                               |
| `enter`               | The ENTER key                                                             |
| `left`                | The ← arrow key                                                           |
| `right`               | The → arrow key                                                           |
| `up`                  | The ↑ arrow key                                                           |
| `down`                | The ↓ arrow key                                                           |
| `num_lock`            | The NUM LOCK key                                                          |
| `scroll_lock`         | The SCROLL LOCK key                                                       |
| `caps_lock`           | The CAPS LOCK key                                                         |
| `page_up`             | The PAGE UP key                                                           |
| `page_down`           | The PAGE DOWN key                                                         |
| `insert`              | The INSERT key                                                            |
| `delete`              | The DELETE key                                                            |
| `end`                 | The END key                                                               |
| `home`                | The HOME key                                                              |
| `print_screen`        | The PRINT SCREEN key                                                      |
| `multiply`            | The `*` key (only on numpad)                                              |
| `add`                 | The `+` key (only on numpad)                                              |
| `subtract`            | The `-` key (only on numpad)                                              |
| `decimal`             | The DEL key (only on numpad)                                              |
| `divide`              | The `/` key (only on numpad)                                              |
| `volume_up`           | The volume up key                                                         |
| `volume_down`         | The volume down key                                                       |
| `volume_mute`         | The volume mute key                                                       |
| `media_next_track`    | The media next track key                                                  |
| `media_prev_track`    | The media prev track key                                                  |
| `media_stop`          | The media stop key                                                        |
| `media_play_pause`    | The media play/pause key                                                  |
| `oem_semicolon`       | The `;`/`:` key on a US standard keyboard (varies by keyboard)            |
| `oem_question`        | The `/`/`?` key on a US standard keyboard (varies by keyboard)            |
| `oem_tilde`           | The `` ` ``/`~` key on a US standard keyboard (varies by keyboard)        |
| `oem_open_brackets`   | The `[`/`{` key on a US standard keyboard (varies by keyboard)            |
| `oem_pipe`            | The `\`/`\|` key on a US standard keyboard (varies by keyboard)           |
| `oem_close_brackets`  | The `]`/`}` key on a US standard keyboard (varies by keyboard)            |
| `oem_quotes`          | The `'`/`"` key on a US standard keyboard (varies by keyboard)            |
| `oem_8`               | The `` ` ``/`¬` key on a UK keyboard (varies by keyboard)                 |
| `oem_102`             | The `\`/`\|` key next to left Shift on ISO keyboards (varies by keyboard) |
| `oem_plus`            | The `=`/`+` key on a US standard keyboard (varies by keyboard)            |
| `oem_comma`           | The `,`/`<` key on a US standard keyboard (varies by keyboard)            |
| `oem_minus`           | The `-`/`_` key on a US standard keyboard (varies by keyboard)            |
| `oem_period`          | The `.`/`>` key on a US standard keyboard (varies by keyboard)            |
| `muhenkan`            | The 無変換 (non-convert) key for Japanese keyboard layouts                |
| `henkan`              | The 変換 (convert) key for Japanese keyboard layouts                      |

</details>

If a key is not in the list above, it is likely still supported if you use its character in a keybinding (e.g. `alt+å` for the Norwegian Å character).

> German and US international keyboards treat the right-side alt key differently. For these keyboard layouts, use `ralt+ctrl` instead of `ralt` to bind the right-side alt key.

### Config: Gaps

The gaps between windows can be changed via the `gaps` property in the config file. Inner and outer gaps are set separately.

```yaml
gaps:
  # Gap between adjacent windows.
  inner_gap: "20px"

  # Gap between windows and the screen edge.
  outer_gap:
    top: "20px"
    right: "20px"
    bottom: "20px"
    left: "20px"
```

### Config: Layouts

Layout options are configured once in the `layout` property in the config file, and shared by all workspaces. These examples show how to configure the layouts.

```yaml
layout:
  # Layout used by workspaces that don't set their own `layout`.
  # - 'tiling': Windows share the viewport.
  # - 'scrolling': Windows form a strip along the scroll axis, and the
  #   viewport scrolls to keep the focused window in view (inspired by
  #   niri/PaperWM).
  # - 'bsp': Windows form a binary tree of splits; inserting a window
  #   splits the focused window's space in half (like bspwm).
  default: "scrolling"

  # What happens to the existing windows of a workspace when its layout
  # is switched (via `set-layout`, `cycle-layout`, or a config reload).
  # - 'reflow': Existing windows are rearranged into the new layout.
  # - 'keep': Existing windows keep their arrangement; only windows that
  #   are added afterwards follow the new layout.
  switch_behavior: "keep"

  # Options for the tiling layout. The tiling layout has no options yet.
  tiling: {}

  # Options for the scrolling layout.
  scrolling:
    # Axis that the strip of windows scrolls along. Also the initial
    # tiling direction of a scrolling workspace: `toggle-tiling-direction`
    # flips it at runtime, and that change is not written back here.
    axis: "vertical"

    # Default width of new windows as a fraction of the viewport width.
    # Used while the scroll axis is horizontal.
    window_width: 0.7

    # Default height of new windows as a fraction of the viewport height.
    # Used while the scroll axis is vertical.
    window_height: 0.7

    # Sizes that `cycle-preset-size` cycles the focused window through
    # (fractions of the viewport), for a horizontal and a vertical scroll
    # axis respectively.
    preset_widths: [0.3, 0.5, 0.7, 1.0]
    preset_heights: [0.5, 1.0]

    # How the focused window is scrolled into view:
    # - 'minimal': Scroll the least amount required (niri-like).
    # - 'center': Center the focused window in the viewport.
    align: "center"

    # Where new windows are inserted in the strip:
    # - 'start': Insert at the start of the strip (top/left).
    # - 'before_focused': Insert directly before the focused window.
    # - 'after_focused': Insert directly after the focused window.
    # - 'end': Append to the end of the strip (bottom/right).
    insert_position: "after_focused"

    # How windows scrolled out of view are kept out of view:
    # - 'hide': Hidden with the hide method (not listed in Alt+Tab).
    # - 'park': Moved beyond the edges of all monitors while staying shown,
    #   so they remain in Alt+Tab and the taskbar.
    offscreen_windows: "park"

  # Options for the BSP layout.
  bsp:
    # How the direction of a new split is chosen:
    # - 'longest_side': Split the longer side of the focused window
    #   (like bspwm).
    # - 'alternate': Alternate the split direction with the depth of the
    #   tree.
    automatic_scheme: "longest_side"
```

A workspace can use a different layout, and can override individual layout options. Overrides are merged field by field, so only the options that are listed are changed.

```yaml
workspaces:
  # Uses the global `layout.default`.
  - name: "1"

  # Uses the scrolling layout, with the global scrolling options.
  - name: "2"
    layout: "scrolling"

  # Uses the scrolling layout, with a smaller default window size.
  - name: "3"
    layout: "scrolling"
    layout_overrides:
      scrolling:
        window_height: 0.5
```

### Config: Animations

The sample config disables animations. To enable them, edit `general.animations` as shown here. They require
`general.hide_method: 'cloak'`, since the real window is cloaked while its thumbnail is
animated.

```yaml
general:
  hide_method: "cloak"

  animations:
    # Whether window animations are enabled.
    enabled: true

    # Animation to play when the displayed workspace on a monitor changes.
    workspace_switch:
      # - 'none': No animation.
      # - 'slide': Windows slide horizontally.
      # - 'slide_vert': Windows slide vertically.
      # - 'fade': The workspaces cross-fade in place.
      style: "slide"

      # Where the incoming workspace slides in from. 'auto' derives the
      # direction from the workspace switch.
      # - 'auto' | 'left' | 'right' | 'up' | 'down'.
      direction: "auto"

      # How long the animation lasts, in milliseconds.
      duration_ms: 250

      # Easing curve as cubic-bezier control points [x1, y1, x2, y2].
      curve: [0.22, 1.0, 0.36, 1.0]

    # Animation to play when a window is first shown.
    window_open:
      # - 'none': No animation.
      # - 'slide': Window slides in from the right edge of the monitor.
      # - 'slide_vert': Window slides in from the bottom edge.
      # - 'popin': Window grows into place while fading in.
      # - 'fade': Window fades in.
      style: "slide"

      # How long the animation lasts, in milliseconds.
      duration_ms: 200

      # Easing curve as cubic-bezier control points [x1, y1, x2, y2].
      curve: [0.22, 1.0, 0.36, 1.0]

    # Animation to play when a visible window changes position or size.
    window_move:
      # Whether the animation is enabled.
      enabled: true

      # How long the animation lasts, in milliseconds.
      duration_ms: 150

      # Easing curve as cubic-bezier control points [x1, y1, x2, y2].
      curve: [0.22, 1.0, 0.36, 1.0]
```

### Config: Workspaces

Workspaces need to be predefined via the `workspaces` property in the config file. A workspace is automatically assigned to each monitor on startup.

```yaml
workspaces:
  # This is the unique ID for the workspace. It's used in keybinding
  # commands, and is also the label shown in 3rd-party apps (e.g. Zebar) if
  # `display_name` is not provided.
  - name: "1"

    # Optional override for the workspace label used in 3rd-party apps.
    # Does not need to be unique.
    display_name: "Work"

    # Optionally force the workspace on a specific monitor if it exists.
    # 0 is your leftmost screen, 1 is the next one to the right, and so on.
    bind_to_monitor: 0

    # Optionally prevent workspace from being deactivated when empty.
    keep_alive: false

    # Optionally use a different layout than `layout.default`.
    # - 'tiling': Windows share the viewport.
    # - 'scrolling': Windows form a strip along the scroll axis.
    # - 'bsp': Windows form a binary tree of splits.
    layout: "scrolling"

    # Optionally override individual layout options. Only the listed
    # options are overridden; the rest are inherited from `layout`.
    layout_overrides:
      scrolling:
        window_height: 0.5

    # Optionally override `layout.switch_behavior` for this workspace.
    # - 'reflow': Existing windows are rearranged into the new layout.
    # - 'keep': Existing windows keep their arrangement.
    layout_switch: "keep"
```

### Config: Window rules

Commands can be run when a window is first launched. This is useful for adding window-specific behaviors like always starting a window as fullscreen or assigning to a specific workspace.

Windows can be targeted by their process, class, and title. Multiple matching criteria can be used together to target a window more precisely.

```yaml
window_rules:
  - commands: ["move --workspace 1"]
    match:
      # Move browsers to workspace 1.
      - window_process: { regex: "msedge|brave|chrome" }

  - commands: ["ignore"]
    match:
      # Ignores any Zebar windows.
      - window_process: { equals: "zebar" }

      # Ignores picture-in-picture windows for browsers.
      # Note that *both* the title and class must match for the rule to run.
      - window_title: { regex: "[Pp]icture.in.[Pp]icture" }
        window_class: { regex: "Chrome_WidgetWin_1|MozillaDialogClass" }
```

### Config: Window effects

The `window_effects` section gives focused and unfocused windows separate settings for borders, title bars, corner styles and transparency. Borders and corner styles require Windows 11. Hiding the title bar can cause rendering problems in some apps.

```yaml
window_effects:
  # Visual effects to apply to the focused window.
  focused_window:
    # Highlight the window with a colored border.
    border:
      enabled: true
      color: "#8dbcff"

  # Visual effects to apply to non-focused windows.
  other_windows:
    border:
      enabled: false
      color: "#d3d3d3"
```

### Config: Window behavior

The `window_behavior` config option exists to customize the states that a window can be in (`tiling`, `floating`, `minimized`, and `fullscreen`).

```yaml
window_behavior:
  # New windows are created in this state whenever possible.
  # Allowed values: 'tiling', 'floating'.
  initial_state: "tiling"

  # Sets the default options for when a new window is created. This also
  # changes the defaults for when the state change commands, like
  # `set-floating`, are used without any flags.
  state_defaults:
    floating:
      # Whether to center floating windows by default.
      centered: true

      # Whether to show floating windows as always on top.
      shown_on_top: false

    fullscreen:
      # Maximize the window if possible. If the window doesn't have a
      # maximize button, then it'll be made fullscreen normally instead.
      maximized: true
```

### Config: Binding modes

Binding modes are used to modify keybindings while GlideWM is running.

A binding mode can be enabled with `wm-enable-binding-mode --name <NAME>` and disabled with `wm-disable-binding-mode --name <NAME>`.

```yaml
binding_modes:
  # When enabled, the focused window can be resized via arrow keys or HJKL.
  - name: "resize"
    keybindings:
      - commands: ["resize --width -2%"]
        bindings: ["h", "left"]
      - commands: ["resize --width +2%"]
        bindings: ["l", "right"]
      - commands: ["resize --height +2%"]
        bindings: ["k", "up"]
      - commands: ["resize --height -2%"]
        bindings: ["j", "down"]
      # Cycle the focused window through the preset sizes of the scrolling
      # layout. Only scrolling workspaces have preset sizes.
      - commands: ["cycle-preset-size"]
        bindings: ["shift+oem_plus"]
      - commands: ["cycle-preset-size --reverse"]
        bindings: ["oem_minus"]
      # Press enter/escape to return to default keybindings.
      - commands: ["wm-disable-binding-mode --name resize"]
        bindings: ["escape", "enter", "alt+r"]
```

> The `+` key needs shift on most keyboard layouts, so it's spelled out as `shift` plus the
> `=` key (`oem_plus`). A literal `+` can't be used in a binding: binding strings are split
> on `+`, and a key that requires shift can't be resolved as a literal character.

## FAQ

### How do I run GlideWM on startup?

Right-click the GlideWM icon in the system tray and select "Run on system startup". The
local install script also registers it for you.

### How do I switch a workspace between layouts?

`set-layout --layout <tiling|scrolling|bsp>` sets the layout of the focused workspace (or
of the workspace given by `--workspace`), and `cycle-layout` cycles through the available
ones. Set the workspace's `layout` in the config to make the change permanent.

By default, existing windows keep their arrangement when the layout changes
(`switch_behavior: 'keep'`). Set it to `'reflow'` to rearrange them into the new layout.

### How can I scroll without moving focus?

`scroll --direction <left|right|up|down> --amount <value>` scrolls the strip along its axis
without moving focus. `center-focused` centers the focused window in the viewport, and
`cycle-preset-size` resizes the focused window through the configured preset sizes. It's
bound to `+` and `-` inside the `resize` binding mode (`alt+r`), so `alt+r` then `+` jumps to
the next preset and `alt+r` then `-` to the previous one.

### Can I rename a workspace during a session?

Run `update-workspace-config --workspace 3 --name dev` while workspace 3 is active. Use `focus --workspace dev` to return, even after closing its last window. Commands that target the old name must use the new one until you reload. For a custom label that keeps the original shortcut working, use `--display-name dev` instead.

### How can I float one application's settings window?

Use `glidewm-cli.exe query windows` to find its process name, title or class. A rule can match several properties together.

```yaml
window_rules:
  - commands: ["set-floating"]
    match:
      - window_process: { equals: "Flow.Launcher" }
        window_title: { equals: "Settings" }
```

### How do I temporarily stop tiling?

Press **Alt+Shift+P** before opening an app that needs control of its own windows. Press it again to resume. The layout reconciles changes made during the pause.

### Why are animations off?

Check that `general.hide_method` is `cloak` and `general.animations.enabled` is `true`. Reload with **Alt+Shift+R**. External window animation tools can also affect playback.

## Credits

GlideWM stands on the shoulders of [GlazeWM](https://github.com/glzr-io/glazewm) by Glzr Software and the wider tiling window manager community, including [niri](https://github.com/YaLTeR/niri), [bspwm](https://github.com/baskerville/bspwm), [PaperWM](https://github.com/paperwm/PaperWM), [i3](https://i3wm.org/), [Polybar](https://github.com/polybar/polybar), and [Hyprland](https://hyprland.org/). Thank you.
