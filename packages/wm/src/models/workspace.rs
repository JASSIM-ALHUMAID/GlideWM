use std::{
  cell::{Ref, RefCell, RefMut},
  collections::VecDeque,
  rc::Rc,
};

use anyhow::Context;
use uuid::Uuid;
use wm_common::{
  ContainerDto, GapsConfig, TilingDirection, WorkspaceConfig,
  WorkspaceDto, WorkspaceLayout,
};
use wm_platform::{Rect, RectDelta};

use crate::{
  impl_common_getters, impl_container_debug,
  impl_tiling_direction_getters,
  models::{
    Container, DirectionContainer, TilingContainer, WindowContainer,
  },
  traits::{CommonGetters, PositionGetters, TilingDirectionGetters},
};

#[derive(Clone)]
pub struct Workspace(Rc<RefCell<WorkspaceInner>>);

/// How a workspace arranges its direct tiling children.
///
/// This is separate from the workspace's configured layout
/// ([`Workspace::layout`]), which is the user-facing setting.
///
/// A workspace whose layout was switched away from scrolling with
/// `layout_switch: keep` keeps arranging its existing children as a
/// scrolling strip (see `crate::layouts::groups`), which the layout
/// setting alone can't express. Modeling it as a variant, instead of a
/// flag next to the layout, makes the combination of the scrolling layout
/// and a retained strip unrepresentable: the strip is already the
/// scrolling layout's own arrangement.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum TopLevel {
  /// The direct children are arranged by the workspace's layout.
  #[default]
  Native,

  /// The direct children stay a scrolling strip although the workspace's
  /// layout is another one. Windows opened afterwards are placed in
  /// layout groups that are arranged by the workspace's layout.
  RetainedStrip,
}

#[derive(Debug)]
struct WorkspaceInner {
  id: Uuid,
  parent: Option<Container>,
  children: VecDeque<Container>,
  child_focus_order: VecDeque<Uuid>,
  config: WorkspaceConfig,
  gaps_config: GapsConfig,
  tiling_direction: TilingDirection,
  scroll_offset: i32,

  /// Invariant: never [`TopLevel::RetainedStrip`] while the config's
  /// layout is the scrolling layout.
  top_level: TopLevel,
}

impl Workspace {
  pub fn new(
    config: WorkspaceConfig,
    gaps_config: GapsConfig,
    tiling_direction: TilingDirection,
  ) -> Self {
    let workspace = WorkspaceInner {
      id: Uuid::new_v4(),
      parent: None,
      children: VecDeque::new(),
      child_focus_order: VecDeque::new(),
      config,
      gaps_config,
      tiling_direction,
      scroll_offset: 0,
      top_level: TopLevel::Native,
    };

    Self(Rc::new(RefCell::new(workspace)))
  }

  /// How the workspace arranges its direct tiling children.
  ///
  /// Call sites outside of `crate::layouts` should prefer the behavior
  /// functions in `crate::layouts` over inspecting this directly.
  pub fn top_level(&self) -> TopLevel {
    self.0.borrow().top_level
  }

  /// Keeps arranging the top-level children as a scrolling strip after a
  /// switch away from the scrolling layout (see [`TopLevel`]).
  ///
  /// Has no effect while the workspace uses the scrolling layout, which
  /// arranges its children as a strip by itself.
  pub fn retain_strip(&self) {
    let mut inner = self.0.borrow_mut();

    if inner.config.layout != WorkspaceLayout::Scrolling {
      inner.top_level = TopLevel::RetainedStrip;
    }
  }

  /// Ends the retained strip, so that the workspace's layout arranges the
  /// top-level children again.
  pub fn release_strip(&self) {
    self.0.borrow_mut().top_level = TopLevel::Native;
  }

  /// Restores a top level that [`Workspace::top_level`] returned earlier.
  ///
  /// Used to roll back a failed layout switch. The invariant between the
  /// layout and the top level holds afterwards.
  pub fn restore_top_level(&self, top_level: TopLevel) {
    match top_level {
      TopLevel::Native => self.release_strip(),
      TopLevel::RetainedStrip => self.retain_strip(),
    }
  }

  /// Underlying config for the workspace.
  pub fn config(&self) -> WorkspaceConfig {
    self.0.borrow().config.clone()
  }

  /// Update the underlying config for the workspace.
  ///
  /// Switching to the scrolling layout ends a retained strip, since the
  /// scrolling layout's strip is the arrangement itself.
  pub fn set_config(&self, config: WorkspaceConfig) {
    let mut inner = self.0.borrow_mut();

    if config.layout == WorkspaceLayout::Scrolling {
      inner.top_level = TopLevel::Native;
    }

    inner.config = config;
  }

  /// Whether the workspace is currently displayed by the parent monitor.
  pub fn is_displayed(&self) -> bool {
    self
      .monitor()
      .and_then(|monitor| monitor.displayed_workspace())
      .is_some_and(|workspace| workspace.id() == self.id())
  }

  pub fn set_gaps_config(&self, gaps_config: GapsConfig) {
    self.0.borrow_mut().gaps_config = gaps_config;
  }

  /// Gaps config used for the workspace's containers.
  pub fn gaps_config(&self) -> GapsConfig {
    self.0.borrow().gaps_config.clone()
  }

  /// The layout that the workspace uses to arrange its tiling children.
  ///
  /// Call sites outside of `crate::layouts` should prefer the behavior
  /// functions in `crate::layouts` over matching on this directly.
  pub fn layout(&self) -> WorkspaceLayout {
    self.0.borrow().config.layout.clone()
  }

  /// Current scroll offset in physical pixels along the scroll axis.
  ///
  /// A value of `0` corresponds to the start of the strip being aligned
  /// with the start of the viewport. Only meaningful for workspaces that
  /// use the scrolling layout (see `crate::layouts::scrolling`).
  pub fn scroll_offset(&self) -> i32 {
    self.0.borrow().scroll_offset
  }

  /// Sets the scroll offset. Returns whether the offset changed.
  pub fn set_scroll_offset(&self, offset: i32) -> bool {
    let mut inner = self.0.borrow_mut();

    if inner.scroll_offset == offset {
      return false;
    }

    inner.scroll_offset = offset;
    true
  }

  /// Effective outer gaps for this workspace.
  ///
  /// Uses `single_window_outer_gap` when the workspace has a single tiling
  /// window, otherwise falls back to `outer_gap`.
  pub fn outer_gaps(&self) -> RectDelta {
    let is_single_window = self.tiling_children().nth(1).is_none();

    let gaps_config = &self.0.borrow().gaps_config;
    let gaps = if is_single_window {
      gaps_config
        .single_window_outer_gap
        .as_ref()
        .unwrap_or(&gaps_config.outer_gap)
    } else {
      &gaps_config.outer_gap
    };

    // TODO: Should this be scaled by the monitor's DPI?
    gaps.clone()
  }

  /// Gets the bounds of a workspace with the given outer gap config.
  fn workspace_rect_with_gap_config(
    &self,
    outer_gaps: &RectDelta,
  ) -> anyhow::Result<Rect> {
    let monitor =
      self.monitor().context("Workspace has no parent monitor.")?;

    let gaps_config = &self.0.borrow().gaps_config;
    let scale_factor = if gaps_config.scale_with_dpi {
      monitor.native_properties().scale_factor
    } else {
      1.
    };

    // Get the delta between the monitor's bounds and its working area.
    let monitor_bounds = monitor.native_properties().bounds;
    let working_area_delta = monitor
      .native_properties()
      .working_area
      .delta(&monitor_bounds);

    Ok(
      monitor_bounds
        // Scale the gaps if `scale_with_dpi` is enabled. Outer gap config
        // values can be a percentage (relative to the monitor bounds), so
        // the outer gap delta needs to be applied prior to the working
        // area delta.
        .apply_delta(&outer_gaps.inverse(), Some(scale_factor))
        .apply_delta(&working_area_delta, None),
    )
  }

  /// Gets the maximum bounds of a workspace considering both `outer_gap`
  /// and `single_window_outer_gap` config values.
  pub fn max_workspace_rect(&self) -> anyhow::Result<Rect> {
    let gaps_config = &self.0.borrow().gaps_config;

    // Get the workspace rect using `outer_gap`.
    let multi_window_rect =
      self.workspace_rect_with_gap_config(&gaps_config.outer_gap)?;

    let Some(single_gap) = &gaps_config.single_window_outer_gap else {
      return Ok(multi_window_rect);
    };

    // Get the workspace rect using `single_window_outer_gap`.
    let single_window_rect =
      self.workspace_rect_with_gap_config(single_gap)?;

    Ok(multi_window_rect.union(&single_window_rect))
  }

  pub fn to_dto(&self) -> anyhow::Result<ContainerDto> {
    let rect = self.to_rect()?;
    let config = self.config();

    let children = self
      .children()
      .iter()
      .map(CommonGetters::to_dto)
      .try_collect()?;

    Ok(ContainerDto::Workspace(WorkspaceDto {
      id: self.id(),
      name: config.name,
      display_name: config.display_name,
      parent_id: self.parent().map(|parent| parent.id()),
      children,
      child_focus_order: self.0.borrow().child_focus_order.clone().into(),
      has_focus: self.has_focus(None),
      is_displayed: self.is_displayed(),
      width: rect.width(),
      height: rect.height(),
      x: rect.x(),
      y: rect.y(),
      tiling_direction: self.tiling_direction(),
      layout: config.layout,
      scroll_offset: self.scroll_offset(),
    }))
  }
}

impl_container_debug!(Workspace);
impl_common_getters!(Workspace);
impl_tiling_direction_getters!(Workspace);

impl PositionGetters for Workspace {
  fn to_rect(&self) -> anyhow::Result<Rect> {
    self.workspace_rect_with_gap_config(&self.outer_gaps())
  }
}

impl std::fmt::Display for Workspace {
  fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
    write!(
      f,
      "Workspace(name={}, tiling_direction={:?})",
      self.config().name,
      self.tiling_direction(),
    )
  }
}

#[cfg(test)]
mod tests {
  use wm_common::WorkspaceLayout;

  use super::*;

  #[test]
  fn retains_strip_only_outside_the_scrolling_layout() {
    let workspace = Workspace::mock().layout(WorkspaceLayout::Bsp).call();
    assert_eq!(workspace.top_level(), TopLevel::Native);

    workspace.retain_strip();
    assert_eq!(workspace.top_level(), TopLevel::RetainedStrip);

    workspace.release_strip();
    assert_eq!(workspace.top_level(), TopLevel::Native);

    // The scrolling layout is a strip by itself, so there is nothing to
    // retain.
    let workspace =
      Workspace::mock().layout(WorkspaceLayout::Scrolling).call();

    workspace.retain_strip();
    assert_eq!(workspace.top_level(), TopLevel::Native);
  }

  #[test]
  fn switching_to_scrolling_ends_the_retained_strip() {
    let workspace = Workspace::mock().layout(WorkspaceLayout::Bsp).call();
    workspace.retain_strip();

    // Other config changes keep the strip.
    let mut config = workspace.config();
    config.display_name = Some("renamed".to_string());
    workspace.set_config(config.clone());
    assert_eq!(workspace.top_level(), TopLevel::RetainedStrip);

    config.layout = WorkspaceLayout::Scrolling;
    workspace.set_config(config);
    assert_eq!(workspace.top_level(), TopLevel::Native);
  }

  #[test]
  fn restores_the_previous_top_level() {
    let workspace = Workspace::mock().layout(WorkspaceLayout::Bsp).call();
    workspace.retain_strip();

    let prev_top_level = workspace.top_level();
    workspace.release_strip();
    workspace.restore_top_level(prev_top_level);

    assert_eq!(workspace.top_level(), TopLevel::RetainedStrip);
  }
}
