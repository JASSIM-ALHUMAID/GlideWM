//! Release-mode benchmarks for the WM's hot paths.
//!
//! These cover the work that a redraw or an input event repeats many
//! times: placing every window of a scrolling strip, laying out a whole
//! workspace tree, and walking the container tree to find a container or
//! the focused one.
//!
//! Run with `cargo bench -p wm`. Results are written to
//! `target/criterion`.
//!
//! Measured summary (`cargo bench`, release, 10 s measurement, 100
//! samples; medians). Runs on this machine vary by up to ~25% between
//! executions, so the unchanged benchmarks are listed as the noise floor:
//!
//! ```text
//! benchmark                            before       after
//! strip_redraw/8                        5.57 µs     6.07 µs  (unchanged)
//! strip_redraw/32                      21.27 µs    22.58 µs  (unchanged)
//! strip_redraw/100                     61.19 µs    66.90 µs  (unchanged)
//! tiling_pass/flat_32                   6.04 µs     6.04 µs  (unchanged)
//! tiling_pass/nested_bsp_32            27.70 µs    20.34 µs  (unchanged)
//! container_lookup/by_id               14.31 µs    14.08 µs  (no index kept)
//! container_lookup/from_native         12.44 µs     2.62 µs
//! container_lookup/all_windows         12.51 µs    12.04 µs  (control)
//! container_lookup/focused_container    2.14 µs     0.20 µs
//! container_lookup/focus_order          6.07 µs     5.95 µs  (no map kept)
//! ```

use std::hint::black_box;

use criterion::{criterion_group, criterion_main, BenchmarkId, Criterion};
use tokio::sync::mpsc;
use wm::{
  animation::Animations,
  commands::container::attach_container,
  layouts::{self, GeometrySnapshot, WorkspaceGeometry},
  models::{
    Monitor, NativeMonitorProperties, NativeWindowProperties,
    SplitContainer, TilingWindow, WindowContainer, Workspace,
  },
  traits::{CommonGetters, TilingSizeGetters},
  wm_state::WmState,
};
use wm_common::{
  BspConfig, GapsConfig, LayoutSwitchBehavior, ScrollConfig,
  TilingDirection, WorkspaceConfig, WorkspaceLayout,
};
use wm_platform::{
  test_utils::{Display, NativeWindow},
  Dispatcher, Rect, RectDelta,
};

const MONITOR_WIDTH: i32 = 1680;
const MONITOR_HEIGHT: i32 = 1050;

const WINDOW_WIDTH: i32 = 300;
const WINDOW_HEIGHT: i32 = 200;

/// Working area of the mock monitor.
fn working_area() -> Rect {
  Rect::from_xy(0, 0, MONITOR_WIDTH, MONITOR_HEIGHT)
}

/// Native window properties of a mock window with the given frame.
fn window_properties(frame: Rect) -> NativeWindowProperties {
  NativeWindowProperties {
    title: String::new(),
    #[cfg(target_os = "windows")]
    class_name: String::new(),
    process_name: String::new(),
    frame,
    is_minimized: false,
    is_maximized: false,
    is_resizable: true,
    #[cfg(target_os = "windows")]
    shadow_borders: RectDelta::zero(),
  }
}

/// Creates a tiling window with a mock native window.
fn tiling_window() -> TilingWindow {
  TilingWindow::new(
    None,
    NativeWindow::mock(),
    window_properties(Rect::from_xy(0, 0, WINDOW_WIDTH, WINDOW_HEIGHT)),
    None,
    RectDelta::zero(),
    Rect::from_xy(0, 0, WINDOW_WIDTH, WINDOW_HEIGHT),
    false,
    GapsConfig::default(),
    vec![],
    None,
  )
}

/// Config of a workspace with the given layout.
fn workspace_config(layout: WorkspaceLayout) -> WorkspaceConfig {
  WorkspaceConfig {
    name: "1".to_string(),
    display_name: None,
    bind_to_monitor: None,
    keep_alive: false,
    layout,
    scroll: ScrollConfig::default(),
    bsp: BspConfig::default(),
    layout_switch: LayoutSwitchBehavior::default(),
  }
}

/// Properties of the mock monitor.
fn monitor_properties() -> NativeMonitorProperties {
  NativeMonitorProperties {
    #[cfg(target_os = "macos")]
    device_uuid: String::new(),
    #[cfg(target_os = "windows")]
    handle: 0,
    #[cfg(target_os = "windows")]
    hardware_id: None,
    #[cfg(target_os = "windows")]
    device_path: None,
    device_name: String::new(),
    working_area: working_area(),
    bounds: working_area(),
    dpi: 96,
    scale_factor: 1.0,
  }
}

/// Creates a monitor with the given workspaces attached to it.
fn monitor(workspaces: Vec<Workspace>) -> Monitor {
  let monitor = Monitor::new(Display::mock(), monitor_properties());

  for workspace in workspaces {
    attach_container(&workspace.into(), &monitor.clone().into(), None)
      .unwrap();
  }

  monitor
}

/// Creates a `WmState` with a mock dispatcher and no native windows.
fn wm_state() -> WmState {
  let (event_tx, _event_rx) = mpsc::unbounded_channel();
  let (exit_tx, _exit_rx) = mpsc::unbounded_channel();

  WmState::new(
    Dispatcher::mock(),
    event_tx,
    exit_tx,
    Animations::disabled(),
  )
}

/// Attaches a monitor to the state's root container.
fn attach_monitor(state: &WmState, monitor: &Monitor) {
  attach_container(
    &monitor.clone().into(),
    &state.root_container.clone().into(),
    None,
  )
  .unwrap();
}

/// A scrolling workspace with `count` direct tiling windows, each taking
/// up a fraction of the viewport.
fn scrolling_workspace(count: usize) -> (Workspace, Vec<WindowContainer>) {
  let workspace = Workspace::new(
    workspace_config(WorkspaceLayout::Scrolling),
    GapsConfig::default(),
    TilingDirection::Horizontal,
  );

  let windows = (0..count).map(|_| tiling_window()).collect::<Vec<_>>();

  for window in &windows {
    attach_container(
      &window.clone().into(),
      &workspace.clone().into(),
      None,
    )
    .unwrap();
  }

  for window in &windows {
    window.set_tiling_size(0.5);
  }

  // Scroll past the start, so that placement also clamps windows that are
  // scrolled out of view.
  workspace.set_scroll_offset(MONITOR_WIDTH / 2);

  let _monitor = monitor(vec![workspace.clone()]);

  (
    workspace,
    windows.into_iter().map(WindowContainer::from).collect(),
  )
}

/// A workspace whose only direct child is a split with `count` windows.
fn flat_split_workspace(count: usize) -> Workspace {
  let workspace = Workspace::new(
    workspace_config(WorkspaceLayout::Tiling),
    GapsConfig::default(),
    TilingDirection::Horizontal,
  );

  let split = SplitContainer::new(
    TilingDirection::Horizontal,
    GapsConfig::default(),
  );

  for _ in 0..count {
    attach_container(&tiling_window().into(), &split.clone().into(), None)
      .unwrap();
  }

  attach_container(&split.into(), &workspace.clone().into(), None)
    .unwrap();
  let _monitor = monitor(vec![workspace.clone()]);

  workspace
}

/// Builds a balanced split tree of the given depth.
///
/// Depth 1 is a split with two windows, so the tree has `2^depth` leaves.
fn balanced_split(
  depth: u32,
  direction: TilingDirection,
) -> SplitContainer {
  let split = SplitContainer::new(direction, GapsConfig::default());
  let child_direction = match direction {
    TilingDirection::Horizontal => TilingDirection::Vertical,
    TilingDirection::Vertical => TilingDirection::Horizontal,
  };

  for _ in 0..2 {
    let child = if depth <= 1 {
      tiling_window().into()
    } else {
      balanced_split(depth - 1, child_direction).into()
    };

    attach_container(&child, &split.clone().into(), None).unwrap();
  }

  split
}

/// A workspace with a balanced binary tree of the given depth, i.e.
/// `2^depth` windows nested in BSP splits.
fn nested_bsp_workspace(depth: u32) -> Workspace {
  let workspace = Workspace::new(
    workspace_config(WorkspaceLayout::Bsp),
    GapsConfig::default(),
    TilingDirection::Horizontal,
  );

  attach_container(
    &balanced_split(depth, TilingDirection::Horizontal).into(),
    &workspace.clone().into(),
    None,
  )
  .unwrap();
  let _monitor = monitor(vec![workspace.clone()]);

  workspace
}

/// State with a wide tree of `workspaces` workspaces, each holding
/// `windows_per_workspace` windows.
///
/// Returns the state and the ID of the last window, which is the worst
/// case for a linear lookup.
fn wide_state(
  workspaces: usize,
  windows_per_workspace: usize,
) -> (WmState, uuid::Uuid) {
  let state = wm_state();
  let monitor = monitor(vec![]);
  attach_monitor(&state, &monitor);

  let mut last_id = None;

  for index in 0..workspaces {
    let mut config = workspace_config(WorkspaceLayout::Tiling);
    config.name = index.to_string();

    let workspace = Workspace::new(
      config,
      GapsConfig::default(),
      TilingDirection::Horizontal,
    );

    attach_container(
      &workspace.clone().into(),
      &monitor.clone().into(),
      None,
    )
    .unwrap();

    for _ in 0..windows_per_workspace {
      let window = tiling_window();
      last_id = Some(window.id());

      attach_container(&window.into(), &workspace.clone().into(), None)
        .unwrap();
    }
  }

  (state, last_id.unwrap_or_default())
}

/// Benchmarks placing every window of a scrolling strip.
fn strip_redraw(c: &mut Criterion) {
  let mut group = c.benchmark_group("strip_redraw");

  for count in [8, 32, 100] {
    let (_workspace, windows) = scrolling_workspace(count);

    group.bench_with_input(
      BenchmarkId::from_parameter(count),
      &windows,
      |b, windows| {
        b.iter(|| {
          let mut geometry = GeometrySnapshot::new();

          for window in windows {
            let placement =
              layouts::window_placement(window, &mut geometry).unwrap();
            black_box(placement.rect);
          }
        });
      },
    );
  }

  group.finish();
}

/// Benchmarks one full layout pass over a workspace tree.
fn tiling_pass(c: &mut Criterion) {
  let mut group = c.benchmark_group("tiling_pass");

  let flat = flat_split_workspace(32);
  group.bench_function("flat_32", |b| {
    b.iter(|| black_box(WorkspaceGeometry::new(&flat).unwrap()));
  });

  let nested = nested_bsp_workspace(5);
  group.bench_function("nested_bsp_32", |b| {
    b.iter(|| black_box(WorkspaceGeometry::new(&nested).unwrap()));
  });

  group.finish();
}

/// Benchmarks tree walks that input and animation events repeat.
fn container_lookup(c: &mut Criterion) {
  let (state, target_id) = wide_state(8, 32);
  let native = NativeWindow::mock();

  c.bench_function("container_lookup/by_id", |b| {
    b.iter(|| black_box(state.container_by_id(target_id)));
  });

  c.bench_function("container_lookup/from_native", |b| {
    b.iter(|| black_box(state.window_from_native(&native)));
  });

  c.bench_function("container_lookup/all_windows", |b| {
    b.iter(|| black_box(state.windows().len()));
  });

  c.bench_function("container_lookup/focused_container", |b| {
    b.iter(|| black_box(state.focused_container()));
  });

  let workspace = wide_workspace(64);

  c.bench_function("container_lookup/focus_order", |b| {
    b.iter(|| black_box(workspace.descendant_focus_order().count()));
  });
}

/// A workspace with `count` windows, attached to a monitor.
fn wide_workspace(count: usize) -> Workspace {
  let workspace = Workspace::new(
    workspace_config(WorkspaceLayout::Tiling),
    GapsConfig::default(),
    TilingDirection::Horizontal,
  );

  for _ in 0..count {
    attach_container(
      &tiling_window().into(),
      &workspace.clone().into(),
      None,
    )
    .unwrap();
  }

  let _monitor = monitor(vec![workspace.clone()]);

  workspace
}

criterion_group!(benches, strip_redraw, tiling_pass, container_lookup);
criterion_main!(benches);
