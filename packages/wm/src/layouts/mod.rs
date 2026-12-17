//! Layout system for workspaces.
//!
//! Each workspace arranges its top-level tiling children according to its
//! layout ([`WorkspaceLayout`]). The layout is set per workspace in the
//! config and can be switched at runtime with the `set-layout` and
//! `cycle-layout` commands.
//!
//! The rules of each layout live in one implementation of
//! [`LayoutBehavior`] (see [`behavior`]). This module only selects the
//! implementation for a container (see [`behavior_of`]) and offers the
//! layout-agnostic questions that the rest of the codebase asks, such as
//! "what rect does this child get?" or "what happens to sizes when a
//! child is attached?". Call sites outside of this module never match on a
//! workspace's layout.
//!
//! # Layouts
//!
//! - [`WorkspaceLayout::Tiling`]: children share the viewport; each
//!   child's tiling size is its share of the space alongside its siblings.
//!   Implemented in [`tiling`].
//! - [`WorkspaceLayout::Scrolling`]: children form a strip along the
//!   workspace's scroll axis; each child's tiling size is a fraction of
//!   the viewport, and strip items can be scrolled out of view.
//!   Implemented in [`scrolling`].
//! - [`WorkspaceLayout::Bsp`]: children form a binary tree of split
//!   containers; inserting a window splits the focused window's space in
//!   half. Implemented in [`bsp`].
//!
//! # Adding a layout
//!
//! 1. Add a variant to [`WorkspaceLayout`] (in the `wm-common` package).
//! 2. Implement [`LayoutBehavior`] for a new unit struct in a new
//!    submodule of this module, next to [`tiling`] and [`scrolling`]. The
//!    methods without a default (where insertion, moving windows between
//!    workspaces, and activating the layout differ) must be implemented;
//!    override the defaults of the tiling layout wherever the layout has
//!    its own rules.
//! 3. Return the struct from [`behavior_of`]. The `match` there is
//!    exhaustive, so the compiler points out the missing arm.

mod behavior;

pub(crate) mod bsp;

mod geometry;

pub(crate) mod groups;

mod insertion;

pub mod scrolling;

pub(crate) mod tiling;

use anyhow::Context;
use behavior::LayoutBehavior;
pub use behavior::{ChildOrigin, DirectChildResize, SplitChildFlattening};
pub use geometry::{AxisSpan, GeometrySnapshot, WorkspaceGeometry};
pub use insertion::InsertionPlan;
use wm_common::{
  LayoutSwitchBehavior, WindowState, WorkspaceConfig, WorkspaceLayout,
};
use wm_platform::{Direction, Rect};

use crate::{
  models::{
    Container, DirectionContainer, TilingContainer, TilingWindow,
    TopLevel, WindowContainer, Workspace,
  },
  traits::{
    CommonGetters, PositionGetters, TilingDirectionGetters, WindowGetters,
  },
  user_config::UserConfig,
  wm_state::WmState,
};

/// Rect to position a window at, paired with whether the layout has
/// scrolled the window out of its workspace's viewport.
pub struct WindowPlacement {
  /// Rect (including border delta) where the window appears. The rect of
  /// windows that are scrolled out of view is clamped just beyond the
  /// edge of the viewport.
  pub rect: Rect,

  /// Whether the window is a tiling window that the layout has scrolled
  /// out of its workspace's viewport.
  pub is_scrolled_out: bool,

  /// Rect beyond the edges of all monitors that a scrolled-out window is
  /// parked at instead of being hidden (see `OffscreenWindows::Park`).
  pub parked_rect: Option<Rect>,
}

impl WindowPlacement {
  /// Placement of a window that is positioned at `rect` and not scrolled
  /// out of view.
  #[must_use]
  pub fn positioned(rect: Rect) -> Self {
    Self {
      rect,
      is_scrolled_out: false,
      parked_rect: None,
    }
  }

  /// Rect to position the window itself at: the parked rect for parked
  /// windows, and `rect` otherwise.
  #[must_use]
  pub fn window_rect(&self) -> &Rect {
    self.parked_rect.as_ref().unwrap_or(&self.rect)
  }

  /// Whether the layout hides the window (i.e. it's scrolled out of view
  /// and not parked).
  #[must_use]
  pub fn is_hidden_by_layout(&self) -> bool {
    self.is_scrolled_out && self.parked_rect.is_none()
  }
}

/// Selects the implementation of the rules of `layout`.
///
/// The `match` is exhaustive on purpose: a new layout doesn't compile
/// until it has an implementation of [`LayoutBehavior`].
fn behavior_of(layout: WorkspaceLayout) -> &'static dyn LayoutBehavior {
  match layout {
    WorkspaceLayout::Tiling => &tiling::TilingLayout,
    WorkspaceLayout::Scrolling => &scrolling::ScrollingLayout,
    WorkspaceLayout::Bsp => &bsp::BspLayout,
  }
}

/// The layout that arranges the direct children of `workspace`.
///
/// This is the workspace's layout, except when the workspace retained its
/// scrolling strip after a layout switch with `layout_switch: keep` (see
/// [`groups`]): its top level is then still a strip, while the workspace's
/// layout is the one that new windows are arranged by inside layout
/// groups.
fn top_level_layout(workspace: &Workspace) -> WorkspaceLayout {
  match workspace.top_level() {
    TopLevel::Native => workspace.layout(),
    TopLevel::RetainedStrip => WorkspaceLayout::Scrolling,
  }
}

/// The layout that arranges the children of the direction container.
///
/// Splits follow their layout group, or the binary tree of a BSP
/// workspace (see [`groups::layout_of_split`]); every other split
/// has tiling semantics.
fn layout_of_direction_container(
  container: &DirectionContainer,
) -> WorkspaceLayout {
  match container {
    DirectionContainer::Workspace(workspace) => {
      top_level_layout(workspace)
    }
    DirectionContainer::Split(split) => groups::layout_of_split(split),
  }
}

/// The layout that arranges the children of `container`, or the tiling
/// layout for containers that don't arrange tiling children.
pub(crate) fn layout_of_container(
  container: &Container,
) -> WorkspaceLayout {
  match container {
    Container::Workspace(workspace) => top_level_layout(workspace),
    Container::Split(split) => groups::layout_of_split(split),
    _ => WorkspaceLayout::Tiling,
  }
}

/// The rules for the direct children of `workspace`.
fn behavior_of_workspace(
  workspace: &Workspace,
) -> &'static dyn LayoutBehavior {
  behavior_of(top_level_layout(workspace))
}

/// Rect of a tiling child of the given workspace within the workspace's
/// viewport.
///
/// `child` is expected to be a direct child of `workspace`, and
/// `parent_rect` to be the workspace's rect.
pub fn child_rect(
  workspace: &Workspace,
  child: &TilingContainer,
  parent_rect: &Rect,
) -> anyhow::Result<Rect> {
  behavior_of_workspace(workspace).child_rect(
    workspace,
    child,
    parent_rect,
  )
}

/// Extent (in pixels) that the tiling sizes of the direct children of
/// the given workspace are a fraction of, when the layout sizes them
/// relative to the workspace viewport.
///
/// Returns `None` for layouts that size direct children as shares of
/// the space alongside their siblings.
pub fn child_length_reference(
  workspace: &Workspace,
) -> anyhow::Result<Option<i32>> {
  behavior_of_workspace(workspace).child_length_reference(workspace)
}

/// Sizes `child` after it has been attached to `parent`.
///
/// The default tiling behavior sizes the child to an even share of the
/// space alongside its siblings. Layouts that size their children
/// independently (e.g. as fractions of the viewport) give a new window a
/// default size, and leave the size of an existing container untouched
/// (see [`ChildOrigin`]).
pub fn on_child_attached(
  child: &TilingContainer,
  parent: &Container,
  origin: ChildOrigin,
) {
  behavior_of(layout_of_container(parent))
    .on_child_attached(child, parent, origin);
}

/// Redistributes the space freed up by detaching `child` from `parent`.
///
/// The default tiling behavior resizes the remaining siblings to fill
/// the freed up space. Layouts whose children are sized independently
/// leave the sizes untouched.
pub fn on_child_detached(child: &TilingContainer, parent: &Container) {
  behavior_of(layout_of_container(parent))
    .on_child_detached(child, parent);

  // Once the last tiling child is gone, there is no strip to retain.
  if let Container::Workspace(workspace) = parent {
    if workspace.top_level() == TopLevel::RetainedStrip
      && workspace.tiling_children().next().is_none()
    {
      workspace.release_strip();
    }
  }
}

/// Resizes a tiling container so that its tiling size becomes the given
/// target size.
///
/// The sizes that are freed up by the resize are distributed amongst the
/// container's tiling siblings. Layouts whose direct children are sized
/// independently (e.g. strip items) resize the child directly instead.
pub fn resize_tiling_container(
  container: &TilingContainer,
  target_size: f32,
) {
  let layout = container
    .parent()
    .map_or(WorkspaceLayout::Tiling, |parent| {
      layout_of_container(&parent)
    });

  behavior_of(layout).resize_container(container, target_size);
}

/// Gets the resize rule for a direct child of `parent`.
pub fn direct_child_resize(
  parent: &DirectionContainer,
  is_width_resize: bool,
) -> DirectChildResize {
  behavior_of(layout_of_direction_container(parent))
    .direct_child_resize(parent, is_width_resize)
}

/// Gets how redundant split children of `parent` are cleaned up.
///
/// For the BSP layout, splits nested inside a BSP workspace are kept as
/// binary splits too, since they are part of the workspace's tree.
/// Splits nested in other layouts have the default tiling behavior
/// (e.g. the interiors of a scrolling workspace's columns). Splits inside
/// a layout group follow the group's layout, and splits in the retained
/// strip of a workspace follow the scrolling layout (see [`groups`]).
pub fn split_child_flattening(
  parent: &DirectionContainer,
) -> SplitChildFlattening {
  behavior_of(layout_of_direction_container(parent))
    .split_child_flattening()
}

/// Plans where to insert a new window in the container tree.
///
/// The container tree isn't changed until the plan is carried out with
/// [`InsertionPlan::insert_with`], so that a window that fails to be
/// managed leaves nothing behind.
pub fn insertion_target(
  window_state: &WindowState,
  state: &WmState,
) -> anyhow::Result<InsertionPlan> {
  let focused_container =
    state.focused_container().context("No focused container.")?;

  let focused_workspace =
    focused_container.workspace().context("No workspace.")?;

  insertion_target_for(
    window_state,
    &focused_container,
    &focused_workspace,
  )
}

/// Plans where to insert a new window next to `focused_container`, which
/// is in `focused_workspace`.
pub(crate) fn insertion_target_for(
  window_state: &WindowState,
  focused_container: &Container,
  focused_workspace: &Workspace,
) -> anyhow::Result<InsertionPlan> {
  // A retained strip places windows of a non-scrolling layout in layout
  // groups.
  if focused_workspace.top_level() == TopLevel::RetainedStrip {
    return groups::insertion_target(
      window_state,
      focused_container,
      focused_workspace,
    );
  }

  behavior_of_workspace(focused_workspace).insertion_target(
    window_state,
    focused_container,
    focused_workspace,
  )
}

/// Inserts a window into the target workspace as part of moving it there.
///
/// Layouts with a strip (or similar) insert tiling windows at the level
/// of their direct children, directly after the item that contains
/// `insertion_sibling`. The default tiling behavior inserts the window
/// into the sibling's parent, at the sibling's index + 1.
pub fn insert_window_into_workspace(
  window: &WindowContainer,
  target_workspace: &Workspace,
  insertion_sibling: Option<WindowContainer>,
  state: &mut WmState,
) -> anyhow::Result<()> {
  if target_workspace.top_level() == TopLevel::RetainedStrip {
    return groups::insert_window_into_workspace(
      window,
      target_workspace,
      insertion_sibling,
      state,
    );
  }

  behavior_of_workspace(target_workspace).insert_window_into_workspace(
    window,
    target_workspace,
    insertion_sibling,
    state,
  )
}

/// Handles moving a window in the given direction when the window is a
/// direct child of a workspace.
///
/// Returns `None` when the workspace's layout uses the generic move
/// behavior, or `Some` with the result of the layout-specific move.
pub fn move_child_in_direction(
  window: &TilingWindow,
  direction: &Direction,
  state: &mut WmState,
) -> Option<anyhow::Result<()>> {
  let parent = window.direction_container()?;

  let DirectionContainer::Workspace(workspace) = &parent else {
    return None;
  };

  behavior_of_workspace(workspace)
    .move_child_in_direction(window, workspace, direction, state)
}

/// Handles moving a window in the given direction when the window has no
/// ancestor that can contain the move.
///
/// The default tiling behavior inverts the workspace's tiling direction
/// to make room for the window. Strip-style layouts never flip their
/// axis and move the window to the workspace in the given direction
/// instead.
pub fn move_without_target_ancestor(
  window: &TilingWindow,
  direction: &Direction,
  state: &mut WmState,
  config: &UserConfig,
) -> anyhow::Result<()> {
  let workspace = window.workspace().context("No workspace.")?;

  behavior_of_workspace(&workspace)
    .move_without_target_ancestor(window, direction, state, config)
}

/// Handles toggling the tiling direction of a direct child of `parent`.
///
/// Returns the direction container whose direction changed, or `None`
/// when the layout uses the generic direction toggle behavior.
pub fn toggle_child_direction(
  parent: &DirectionContainer,
) -> Option<DirectionContainer> {
  behavior_of(layout_of_direction_container(parent))
    .toggle_child_direction(parent)
}

/// Factor by which a container's tiling size is rescaled when it is
/// moved into the given target parent.
///
/// The default behavior is `1.0` (the size is kept). Layouts whose
/// direct children are sized relative to the workspace viewport rescale
/// containers that leave a nested parent, so that the fraction of the
/// viewport that the container fills is preserved.
pub fn rescale_factor_for_move(
  container_to_move: &Container,
  target_parent: &Container,
) -> f32 {
  let Container::Workspace(target_workspace) = target_parent else {
    return 1.;
  };

  behavior_of_workspace(target_workspace)
    .rescale_factor_for_move(container_to_move)
}

/// Tiling direction to initialize a newly activated workspace with.
pub fn initial_tiling_direction(
  config: &WorkspaceConfig,
  monitor_rect: &Rect,
) -> wm_common::TilingDirection {
  behavior_of(config.layout).initial_tiling_direction(config, monitor_rect)
}

/// Whether the workspace's layout supports scrolling its children into
/// and out of the viewport (e.g. via the `scroll` command).
pub fn supports_scrolling(workspace: &Workspace) -> bool {
  behavior_of_workspace(workspace).supports_scrolling()
}

/// Whether hit tests must be limited to the workspace viewport, because
/// the layout can place tiling windows outside of it.
pub fn clips_children_to_viewport(workspace: &Workspace) -> bool {
  behavior_of_workspace(workspace).clips_children_to_viewport()
}

/// Computes the rect to position the given window at, applying the
/// layout's placement rules.
///
/// Tiling windows that are fully outside the viewport of a displayed
/// workspace are clamped so that their edge sits flush just beyond the
/// viewport's edge. This pairs with hiding the window in
/// `redraw_containers`: cloaking guards against peek-through while the
/// cloak is applied (see `docs/scrolling-layout.md` §5).
///
/// `geometry` is reused across calls, so a full redraw lays out each
/// affected workspace once instead of once per window.
pub fn window_placement(
  window: &WindowContainer,
  geometry: &mut GeometrySnapshot,
) -> anyhow::Result<WindowPlacement> {
  let workspace = window.workspace();

  // Best-effort: the snapshot is an optimization, and the direct path
  // still works without it (e.g. when the workspace has no monitor).
  if let Some(workspace) = &workspace {
    _ = geometry.prepare(workspace);
  }

  let rect = window
    .to_rect_in(geometry)?
    .apply_delta(&window.total_border_delta()?, None);

  let WindowContainer::TilingWindow(window) = window else {
    return Ok(WindowPlacement::positioned(rect));
  };

  let Some(workspace) = workspace else {
    return Ok(WindowPlacement::positioned(rect));
  };

  behavior_of_workspace(&workspace).window_placement(
    window,
    rect,
    geometry.workspace_geometry(&workspace),
  )
}

/// Whether the scroll axis of a workspace config is applied as the
/// workspace's tiling direction when the config is applied.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ScrollAxisPolicy {
  /// Keep the workspace's current tiling direction.
  KeepCurrent,

  /// Apply the config's scroll axis while the scrolling layout is active,
  /// unless the strip is a retained one whose items keep their axis.
  FromConfig,
}

/// Replaces the config of a workspace, and adjusts the workspace's state
/// to the changes in the new config.
///
/// - A layout switch rearranges the workspace's children (see
///   [`on_layout_changed`]).
/// - The tiling direction follows the config's scroll axis as `axis` says.
///
/// All-or-nothing: the workspace's bounds are resolved before anything is
/// changed, and if the adjustments fail anyway, the previous config, top
/// level, tiling direction and scroll offset are restored. The rearranging
/// steps of a layout switch only fail on broken tree invariants once the
/// bounds are known, so they are not rolled back.
pub fn apply_workspace_config(
  workspace: &Workspace,
  new_config: &WorkspaceConfig,
  behavior: LayoutSwitchBehavior,
  axis: ScrollAxisPolicy,
  state: &WmState,
) -> anyhow::Result<()> {
  let prev_config = workspace.config();
  let prev_top_level = workspace.top_level();
  let prev_direction = workspace.tiling_direction();
  let prev_offset = workspace.scroll_offset();

  let is_layout_change = prev_config.layout != new_config.layout;

  // Rearranging the children needs the bounds of the workspace.
  if is_layout_change && workspace.tiling_children().next().is_some() {
    workspace
      .to_rect()
      .context("Failed to get the bounds of the workspace.")?;
  }

  workspace.set_config(new_config.clone());

  let result = adjust_to_config_change(
    workspace,
    &prev_config,
    prev_top_level,
    new_config,
    behavior,
    axis,
    state,
  );

  if result.is_err() {
    workspace.set_config(prev_config);
    workspace.restore_top_level(prev_top_level);
    workspace.set_tiling_direction(prev_direction);
    workspace.set_scroll_offset(prev_offset);
  }

  result
}

/// Adjusts a workspace's state after its config was replaced.
///
/// `prev_top_level` is the top level before the config was replaced:
/// replacing the config with one that uses the scrolling layout ends a
/// retained strip.
fn adjust_to_config_change(
  workspace: &Workspace,
  prev_config: &WorkspaceConfig,
  prev_top_level: TopLevel,
  new_config: &WorkspaceConfig,
  behavior: LayoutSwitchBehavior,
  axis: ScrollAxisPolicy,
  state: &WmState,
) -> anyhow::Result<()> {
  // The strip items of a retained strip keep their axis.
  let applies_scroll_axis = axis == ScrollAxisPolicy::FromConfig
    && behavior_of(new_config.layout).supports_scrolling()
    && prev_top_level == TopLevel::Native;

  if prev_config.layout != new_config.layout {
    if applies_scroll_axis {
      workspace.set_tiling_direction(new_config.scroll.axis);
    }

    return on_layout_changed(
      workspace,
      prev_config.layout,
      new_config.layout,
      behavior,
      state,
    );
  }

  if applies_scroll_axis
    && prev_config.scroll.axis != new_config.scroll.axis
  {
    workspace.set_tiling_direction(new_config.scroll.axis);
  }

  Ok(())
}

/// Adjusts a workspace's state after its layout was switched.
///
/// The workspace's config must already have the new layout.
///
/// The scrolling layout normalizes sizes and scroll position so that the
/// focused container stays visible. The tiling layout rescales the sizes
/// of the workspace's children so that they fill the viewport; sizes set
/// while the scrolling layout was active are viewport fractions that can
/// sum to more than the full viewport (see the size semantics in
/// `docs/scrolling-layout.md`).
///
/// With [`LayoutSwitchBehavior::Reflow`], the existing children are also
/// rearranged into the new layout: the BSP layout rebuilds them as a
/// balanced binary tree (the tree is the structure of the layout
/// itself), and switching from BSP to scrolling turns the windows of the
/// tree into separate strip items. With [`LayoutSwitchBehavior::Keep`],
/// the arrangement is left as-is. Leaving the scrolling layout retains
/// the strip untouched, and windows opened afterwards are placed in a
/// layout group arranged by the new layout (see [`groups`]); otherwise
/// sizes are adjusted where the new layout requires it.
fn on_layout_changed(
  workspace: &Workspace,
  prev_layout: WorkspaceLayout,
  new_layout: WorkspaceLayout,
  behavior: LayoutSwitchBehavior,
  state: &WmState,
) -> anyhow::Result<()> {
  if prev_layout == new_layout {
    return Ok(());
  }

  let is_reflow = behavior == LayoutSwitchBehavior::Reflow;

  // Reflow rearranges the existing windows into the new layout, so any
  // layout groups and the retained strip are dissolved first.
  if is_reflow {
    groups::dissolve_all(workspace)?;
  }

  // `keep` leaves the existing windows where they are: the strip stays a
  // strip, and windows opened afterwards are placed in layout groups
  // that are arranged by the new layout.
  if !is_reflow && !behavior_of(new_layout).supports_scrolling() {
    let has_strip = workspace.top_level() == TopLevel::RetainedStrip
      || behavior_of(prev_layout).supports_scrolling();

    if has_strip && workspace.tiling_children().next().is_some() {
      workspace.retain_strip();
      return Ok(());
    }
  }

  behavior_of(new_layout).on_layout_activated(
    workspace,
    prev_layout,
    behavior,
    state,
  )
}

#[cfg(test)]
mod tests {
  use wm_common::{GapsConfig, ScrollConfig, TilingDirection};

  use super::*;
  use crate::{
    commands::container::attach_container,
    models::{Monitor, SplitContainer, TilingWindow, Workspace},
    test_utils::mock_scrolling_workspace,
    traits::TilingSizeGetters,
  };

  #[test]
  fn resizes_strip_item_without_affecting_siblings() {
    let (_workspace, windows) = mock_scrolling_workspace(
      TilingDirection::Horizontal,
      2,
      0.5,
      &GapsConfig::default(),
      ScrollConfig::default(),
    );

    resize_tiling_container(&windows[0].clone().into(), 0.25);

    assert!((windows[0].tiling_size() - 0.25).abs() < f32::EPSILON);
    assert!((windows[1].tiling_size() - 0.5).abs() < f32::EPSILON);
  }

  #[test]
  fn clamps_strip_item_size() {
    let (_workspace, windows) = mock_scrolling_workspace(
      TilingDirection::Horizontal,
      1,
      0.5,
      &GapsConfig::default(),
      ScrollConfig::default(),
    );

    let strip_item = windows[0].clone();

    // A strip item can be at most the full viewport.
    resize_tiling_container(&strip_item.clone().into(), 2.0);
    assert!((strip_item.tiling_size() - 1.0).abs() < f32::EPSILON);

    // A strip item cannot be resized below the minimum strip item size.
    resize_tiling_container(&strip_item.clone().into(), 0.0);
    assert!(
      (strip_item.tiling_size() - ScrollConfig::MIN_ITEM_SIZE).abs()
        < f32::EPSILON
    );
  }

  #[test]
  fn redistributes_among_siblings_in_tiling_split() {
    let first = TilingWindow::mock().call();
    let second = TilingWindow::mock().call();

    let _split = SplitContainer::mock()
      .tiling_direction(TilingDirection::Horizontal)
      .tiling_containers(vec![first.clone().into(), second.clone().into()])
      .call();

    resize_tiling_container(&first.clone().into(), 0.25);

    assert!((first.tiling_size() - 0.25).abs() < f32::EPSILON);
    assert!((second.tiling_size() - 0.75).abs() < f32::EPSILON);
  }

  #[test]
  fn keeps_rect_of_windows_of_other_layouts() {
    // A tiling window of a workspace that doesn't use the scrolling
    // layout is positioned at its natural rect and is never reported as
    // scrolled out, even when it lies outside of the workspace.
    let workspace = Workspace::mock().call();
    let window = TilingWindow::mock().call();

    attach_container(
      &window.clone().into(),
      &workspace.clone().into(),
      None,
    )
    .unwrap();

    let _monitor =
      Monitor::mock().workspaces(vec![workspace.clone()]).call();

    let expected_rect = window
      .to_rect()
      .unwrap()
      .apply_delta(&window.total_border_delta().unwrap(), None);

    let placement = window_placement(
      &window.clone().into(),
      &mut GeometrySnapshot::new(),
    )
    .unwrap();

    assert!(!placement.is_scrolled_out);
    assert_eq!(placement.rect, expected_rect);
  }

  #[test]
  fn selects_the_rules_of_each_layout() {
    assert!(behavior_of(WorkspaceLayout::Scrolling).supports_scrolling());
    assert!(!behavior_of(WorkspaceLayout::Tiling).supports_scrolling());
    assert!(!behavior_of(WorkspaceLayout::Bsp).supports_scrolling());

    assert!(matches!(
      behavior_of(WorkspaceLayout::Bsp).split_child_flattening(),
      SplitChildFlattening::PreserveBinarySplits
    ));
  }

  #[test]
  fn retained_strip_is_arranged_as_a_strip() {
    let workspace = Workspace::mock().layout(WorkspaceLayout::Bsp).call();
    assert_eq!(top_level_layout(&workspace), WorkspaceLayout::Bsp);
    assert!(!supports_scrolling(&workspace));

    workspace.retain_strip();
    assert_eq!(top_level_layout(&workspace), WorkspaceLayout::Scrolling);
    assert!(supports_scrolling(&workspace));
  }

  #[test]
  fn failed_config_update_restores_the_workspace() {
    // Without a monitor, the workspace has no bounds to rearrange its
    // children in.
    let workspace = Workspace::mock().call();
    let window = TilingWindow::mock().call();

    attach_container(
      &window.clone().into(),
      &workspace.clone().into(),
      None,
    )
    .unwrap();

    let mut new_config = workspace.config();
    new_config.layout = WorkspaceLayout::Scrolling;

    let result = apply_workspace_config(
      &workspace,
      &new_config,
      LayoutSwitchBehavior::Reflow,
      ScrollAxisPolicy::FromConfig,
      &WmState::mock(),
    );

    assert!(result.is_err());
    assert_eq!(workspace.layout(), WorkspaceLayout::Tiling);
    assert_eq!(workspace.top_level(), TopLevel::Native);
    assert_eq!(workspace.tiling_direction(), TilingDirection::Horizontal);
    assert!((window.tiling_size() - 1.0).abs() < f32::EPSILON);
  }

  #[test]
  fn applies_the_scroll_axis_only_when_asked_to() {
    let workspace = Workspace::mock()
      .tiling_direction(TilingDirection::Horizontal)
      .call();

    let _monitor =
      Monitor::mock().workspaces(vec![workspace.clone()]).call();

    let mut new_config = workspace.config();
    new_config.layout = WorkspaceLayout::Scrolling;
    new_config.scroll.axis = TilingDirection::Vertical;

    let state = WmState::mock();

    apply_workspace_config(
      &workspace,
      &new_config,
      LayoutSwitchBehavior::Reflow,
      ScrollAxisPolicy::KeepCurrent,
      &state,
    )
    .unwrap();

    assert_eq!(workspace.tiling_direction(), TilingDirection::Horizontal);

    // A change of the axis in the config of a scrolling workspace is
    // applied when asked to, and ignored otherwise.
    let mut flipped_config = new_config.clone();
    flipped_config.scroll.axis = TilingDirection::Horizontal;

    apply_workspace_config(
      &workspace,
      &flipped_config,
      LayoutSwitchBehavior::Reflow,
      ScrollAxisPolicy::KeepCurrent,
      &state,
    )
    .unwrap();

    assert_eq!(workspace.tiling_direction(), TilingDirection::Horizontal);

    workspace.set_tiling_direction(TilingDirection::Vertical);

    apply_workspace_config(
      &workspace,
      &new_config,
      LayoutSwitchBehavior::Reflow,
      ScrollAxisPolicy::FromConfig,
      &state,
    )
    .unwrap();

    assert_eq!(workspace.tiling_direction(), TilingDirection::Vertical);

    apply_workspace_config(
      &workspace,
      &flipped_config,
      LayoutSwitchBehavior::Reflow,
      ScrollAxisPolicy::FromConfig,
      &state,
    )
    .unwrap();

    assert_eq!(workspace.tiling_direction(), TilingDirection::Horizontal);
  }
}
