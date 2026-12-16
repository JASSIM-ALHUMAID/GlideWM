//! The scrolling layout (Niri-style).
//!
//! Tiling children of a scrolling workspace form a strip along the
//! workspace's scroll axis. Each strip item is sized as a fraction of
//! the viewport along that axis (its `tiling_size`), independent of its
//! siblings, and the viewport scrolls to keep the focused item in view.
//!
//! See `docs/scrolling-layout.md` for the design and semantics of the
//! layout, and `docs/layouts.md` for how layouts fit into the codebase.

use anyhow::Context;
use wm_common::{
  LayoutSwitchBehavior, OffscreenWindows, ScrollAlign, ScrollConfig,
  ScrollInsertPosition, TilingDirection, ViewportFraction, WindowState,
  WorkspaceConfig, WorkspaceLayout,
};
use wm_platform::{Direction, Rect};

use super::{
  bsp, ChildOrigin, DirectChildResize, InsertionPlan, LayoutBehavior,
  WindowPlacement,
};
use crate::{
  commands::{
    container::move_container_within_tree,
    window::{
      move_to_workspace_in_direction, tiling_sibling_in_direction,
    },
  },
  models::{
    Container, DirectionContainer, TilingContainer, TilingWindow,
    WindowContainer, Workspace,
  },
  traits::{
    CommonGetters, PositionGetters, TilingDirectionGetters,
    TilingSizeGetters,
  },
  wm_state::WmState,
};

/// The scrolling layout.
///
/// Direct children are strip items that are sized independently, as
/// fractions of the viewport.
pub(super) struct ScrollingLayout;

impl LayoutBehavior for ScrollingLayout {
  fn child_rect(
    &self,
    workspace: &Workspace,
    child: &TilingContainer,
    parent_rect: &Rect,
  ) -> anyhow::Result<Rect> {
    child_rect(workspace, child, parent_rect)
  }

  fn on_child_attached(
    &self,
    child: &TilingContainer,
    parent: &Container,
    origin: ChildOrigin,
  ) {
    // Strip items are sized independently of their siblings: a new window
    // gets the default size from the workspace's scroll config, and
    // existing containers keep their size.
    if let (ChildOrigin::NewWindow, Container::Workspace(workspace)) =
      (origin, parent)
    {
      child.set_tiling_size(default_item_size(workspace));
    }
  }

  fn on_child_detached(
    &self,
    _child: &TilingContainer,
    _parent: &Container,
  ) {
    // The remaining strip items keep their size.
  }

  fn child_length_reference(
    &self,
    workspace: &Workspace,
  ) -> anyhow::Result<Option<i32>> {
    Ok(Some(viewport_extent(workspace)?))
  }

  fn resize_container(
    &self,
    container: &TilingContainer,
    target_size: f32,
  ) {
    resize_item(container, target_size);
  }

  fn direct_child_resize(
    &self,
    parent: &DirectionContainer,
    is_width_resize: bool,
  ) -> DirectChildResize {
    // A strip item is resized directly along the scroll axis, regardless
    // of whether it has siblings. Cross-axis resizes are ignored, since
    // strip items fill the viewport cross-axis.
    let is_inverse_resize = match parent.tiling_direction() {
      TilingDirection::Horizontal => !is_width_resize,
      TilingDirection::Vertical => is_width_resize,
    };

    if is_inverse_resize {
      DirectChildResize::Skip
    } else {
      DirectChildResize::Resize
    }
  }

  fn split_child_flattening(&self) -> super::SplitChildFlattening {
    super::SplitChildFlattening::PreserveColumns
  }

  fn insertion_target(
    &self,
    window_state: &WindowState,
    focused_container: &Container,
    workspace: &Workspace,
  ) -> anyhow::Result<InsertionPlan> {
    let (parent, index) =
      insertion_target(window_state, focused_container, workspace);

    Ok(InsertionPlan::Child { parent, index })
  }

  fn insert_window_into_workspace(
    &self,
    window: &WindowContainer,
    target_workspace: &Workspace,
    insertion_sibling: Option<WindowContainer>,
    state: &mut WmState,
  ) -> anyhow::Result<()> {
    insert_window_into_workspace(
      window,
      target_workspace,
      insertion_sibling,
      state,
    )
  }

  fn move_child_in_direction(
    &self,
    window: &TilingWindow,
    workspace: &Workspace,
    direction: &Direction,
    state: &mut WmState,
  ) -> Option<anyhow::Result<()>> {
    Some(move_child_in_direction(window, workspace, direction, state))
  }

  fn move_without_target_ancestor(
    &self,
    window: &TilingWindow,
    direction: &Direction,
    state: &mut WmState,
    _config: &crate::user_config::UserConfig,
  ) -> anyhow::Result<()> {
    // Strip-style layouts never flip their axis, and move the window to
    // the workspace in the given direction instead.
    move_to_workspace_in_direction(
      &window.clone().into(),
      direction,
      state,
    )
  }

  fn toggle_child_direction(
    &self,
    parent: &DirectionContainer,
  ) -> Option<DirectionContainer> {
    let DirectionContainer::Workspace(workspace) = parent else {
      return None;
    };

    // Toggling the direction of a strip item flips the workspace's scroll
    // axis. Wrapping the item in a split container would create an
    // unwanted column.
    workspace.set_tiling_direction(workspace.tiling_direction().inverse());

    Some(workspace.clone().into())
  }

  fn rescale_factor_for_move(&self, container_to_move: &Container) -> f32 {
    rescale_factor_for_move(container_to_move)
  }

  fn supports_scrolling(&self) -> bool {
    true
  }

  fn clips_children_to_viewport(&self) -> bool {
    true
  }

  fn window_placement(
    &self,
    window: &TilingWindow,
    rect: Rect,
  ) -> anyhow::Result<WindowPlacement> {
    placement(window, rect)
  }

  fn initial_tiling_direction(
    &self,
    config: &WorkspaceConfig,
    _monitor_rect: &Rect,
  ) -> TilingDirection {
    // Scrolling workspaces initialize their scroll axis from config.
    config.scroll.axis
  }

  fn on_layout_activated(
    &self,
    workspace: &Workspace,
    prev_layout: WorkspaceLayout,
    behavior: LayoutSwitchBehavior,
    state: &WmState,
  ) -> anyhow::Result<()> {
    // The BSP tree's root split holds the entire mosaic; dissolve it so
    // that its children become individual strip items.
    if behavior == LayoutSwitchBehavior::Reflow
      && prev_layout == WorkspaceLayout::Bsp
    {
      bsp::collapse_root_split(workspace)?;
    }

    normalize(workspace, state)
  }
}

/// Extent (width or height) of the workspace viewport along the scroll
/// axis.
///
/// The viewport is the workspace rect, i.e. the monitor's working area
/// with outer gaps applied.
pub fn viewport_extent(workspace: &Workspace) -> anyhow::Result<i32> {
  let rect = workspace.to_rect()?;

  Ok(match workspace.tiling_direction() {
    TilingDirection::Horizontal => rect.width(),
    TilingDirection::Vertical => rect.height(),
  })
}

/// Extent of a single strip item along the scroll axis in pixels, based
/// on its stored `tiling_size`.
fn item_extent(item: &TilingContainer, viewport_extent: i32) -> i32 {
  #[allow(clippy::cast_precision_loss, clippy::cast_possible_truncation)]
  let extent =
    (item.tiling_size() * viewport_extent as f32).round() as i32;

  extent.max(1)
}

/// Inner gap between adjacent strip items of a workspace, along its scroll
/// axis.
fn inner_gap(
  workspace: &Workspace,
  item: &TilingContainer,
) -> anyhow::Result<i32> {
  let (horizontal_gap, vertical_gap) = item.inner_gaps()?;

  Ok(match workspace.tiling_direction() {
    TilingDirection::Vertical => vertical_gap,
    TilingDirection::Horizontal => horizontal_gap,
  })
}

/// Where the strip items of a workspace are along the scroll axis, laid
/// out back to back with an inner gap between each pair of adjacent items.
///
/// Computed in a single pass over the items, so that the extent of the
/// strip and the offset of an item don't each re-sum the items before it.
/// Spans start at the beginning of the strip: the scroll offset and the
/// viewport's position are not applied.
struct StripLayout {
  spans: Vec<AxisSpan>,
}

impl StripLayout {
  /// Lays out the given strip items.
  ///
  /// A lone strip item always fills the entire viewport (like a single
  /// column in Niri). Its stored tiling size is kept as-is and applies
  /// again as soon as the workspace has more than one tiling child.
  fn new(
    items: &[TilingContainer],
    viewport_extent: i32,
    inner_gap: i32,
  ) -> Self {
    let is_lone_item = items.len() == 1;
    let mut start = 0;

    let spans = items
      .iter()
      .map(|item| {
        let extent = if is_lone_item {
          viewport_extent
        } else {
          item_extent(item, viewport_extent)
        };

        let span = AxisSpan { start, extent };
        start += extent + inner_gap;

        span
      })
      .collect();

    Self { spans }
  }

  /// Total extent of the strip, including the inner gaps. `0` for an empty
  /// strip.
  fn extent(&self) -> i32 {
    self.spans.last().map_or(0, |span| span.end())
  }
}

/// Total extent of the strip of tiling children in pixels along the
/// scroll axis.
///
/// This includes the inner gap between each pair of adjacent strip
/// items. Returns 0 if the workspace has no tiling children.
pub fn strip_extent(workspace: &Workspace) -> anyhow::Result<i32> {
  let viewport = viewport_extent(workspace)?;
  let children = workspace.tiling_children().collect::<Vec<_>>();

  let Some(first_child) = children.first() else {
    return Ok(0);
  };

  let inner_gap = inner_gap(workspace, first_child)?;

  Ok(StripLayout::new(&children, viewport, inner_gap).extent())
}

/// Maximum scroll offset for the current strip contents.
///
/// Returns 0 when the strip is narrower than the viewport.
pub fn max_scroll_offset(workspace: &Workspace) -> anyhow::Result<i32> {
  Ok((strip_extent(workspace)? - viewport_extent(workspace)?).max(0))
}

/// Clamps the scroll offset into bounds that are valid for the current
/// strip contents. Returns whether the offset changed.
pub fn clamp_scroll_offset(workspace: &Workspace) -> anyhow::Result<bool> {
  let clamped = workspace
    .scroll_offset()
    .clamp(0, max_scroll_offset(workspace)?);

  Ok(workspace.set_scroll_offset(clamped))
}

/// Start and extent of a range along the scroll axis, in pixels.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct AxisSpan {
  start: i32,
  extent: i32,
}

impl AxisSpan {
  /// Span of `rect` along the given scroll axis.
  fn of_rect(rect: &Rect, axis: TilingDirection) -> Self {
    match axis {
      TilingDirection::Horizontal => Self {
        start: rect.x(),
        extent: rect.width(),
      },
      TilingDirection::Vertical => Self {
        start: rect.y(),
        extent: rect.height(),
      },
    }
  }

  /// Position just beyond the end of the span.
  fn end(self) -> i32 {
    self.start + self.extent
  }

  /// Position of the middle of the span.
  fn center(self) -> i32 {
    self.start + self.extent / 2
  }
}

/// Distance that the scroll offset must change by to bring `item` into
/// the viewport per the given alignment.
///
/// - `Minimal`: the least distance that makes the item fully visible (`0`
///   if it already is).
/// - `Center`: the distance that centers the item in the viewport.
fn scroll_delta(
  align: ScrollAlign,
  viewport: AxisSpan,
  item: AxisSpan,
) -> i32 {
  match align {
    ScrollAlign::Minimal => {
      if item.start < viewport.start {
        item.start - viewport.start
      } else if item.end() > viewport.end() {
        item.end() - viewport.end()
      } else {
        0
      }
    }
    ScrollAlign::Center => item.center() - viewport.center(),
  }
}

/// Gets the top-level strip item of the workspace that contains the
/// given descendant. This can be the descendant itself.
///
/// Returns `None` if the container is not a tiling descendant of the
/// workspace.
pub fn strip_item_of(
  workspace: &Workspace,
  descendant: &Container,
) -> Option<TilingContainer> {
  descendant
    .self_and_ancestors()
    .find(|ancestor| {
      ancestor
        .parent()
        .is_some_and(|parent| parent.id() == workspace.id())
    })
    .and_then(|strip_item| strip_item.as_tiling_container().ok())
}

/// Scrolls the viewport so that the given descendant is in view, per the
/// workspace's `scroll.align` config.
///
/// The descendant is resolved to the top-level strip item that contains
/// it. Returns whether the offset changed. Has no effect for windows
/// that are not tiling children of this workspace.
pub fn ensure_descendant_visible(
  workspace: &Workspace,
  container: &Container,
) -> anyhow::Result<bool> {
  let align = workspace.config().scroll.align;
  scroll_descendant_into_view(workspace, container, align)
}

/// Scrolls the viewport so that the given descendant is in view, per the
/// given alignment.
///
/// The descendant is resolved to the top-level strip item that contains
/// it. The resulting offset is clamped to the valid range, so items at
/// either end of the strip can't be centered past the strip's edge.
/// Returns whether the offset changed. Has no effect for workspaces that
/// don't use the scrolling layout, or for containers that aren't tiling
/// descendants of the workspace.
pub fn scroll_descendant_into_view(
  workspace: &Workspace,
  container: &Container,
  align: ScrollAlign,
) -> anyhow::Result<bool> {
  if !super::supports_scrolling(workspace) {
    return Ok(false);
  }

  let Some(strip_item) = strip_item_of(workspace, container) else {
    return Ok(false);
  };

  let axis = workspace.tiling_direction();
  let viewport = AxisSpan::of_rect(&workspace.to_rect()?, axis);
  let item = AxisSpan::of_rect(&strip_item.to_rect()?, axis);

  let new_offset = (workspace.scroll_offset()
    + scroll_delta(align, viewport, item))
  .clamp(0, max_scroll_offset(workspace)?);

  Ok(workspace.set_scroll_offset(new_offset))
}

/// Next preset size to cycle a strip item of size `current` to.
///
/// Cycling forward picks the smallest preset that is larger than
/// `current`, and wraps around to the smallest preset. Cycling in reverse
/// picks the largest preset that is smaller than `current`, and wraps
/// around to the largest preset. Sizes within a small tolerance of a
/// preset count as that preset, so that rounding doesn't get a strip
/// item stuck.
///
/// Returns `None` if `presets` is empty. `presets` is expected to be
/// sorted in ascending order.
pub fn next_preset(
  current: f32,
  presets: &[ViewportFraction],
  reverse: bool,
) -> Option<f32> {
  /// Tolerance for treating a size as equal to a preset.
  const TOLERANCE: f32 = 0.001;

  if reverse {
    presets
      .iter()
      .rev()
      .find(|preset| preset.get() < current - TOLERANCE)
      .or_else(|| presets.last())
      .map(|preset| preset.get())
  } else {
    presets
      .iter()
      .find(|preset| preset.get() > current + TOLERANCE)
      .or_else(|| presets.first())
      .map(|preset| preset.get())
  }
}

/// Gets the index of the top-level strip item that contains the given
/// descendant.
///
/// Returns `None` if the container is not a descendant of this
/// workspace.
fn strip_item_index(
  workspace: &Workspace,
  descendant: &Container,
) -> Option<usize> {
  strip_item_of(workspace, descendant).map(|strip_item| strip_item.index())
}

/// Default tiling size for a new strip item, from the workspace's
/// `scroll.window_width` (horizontal scroll axis) or
/// `scroll.window_height` (vertical scroll axis) config.
///
/// The current scroll axis is used rather than the configured
/// `scroll.axis`, since the axis can be flipped at runtime (see
/// `super::toggle_child_direction`).
pub(super) fn default_item_size(workspace: &Workspace) -> f32 {
  workspace
    .config()
    .scroll
    .default_item_size(&workspace.tiling_direction())
}

/// Rect of a top-level child of a scrolling workspace.
///
/// The child's extent along the workspace's scroll axis is its
/// `tiling_size` interpreted as a fraction of the viewport extent (see
/// [`item_extent`]). Strip items are laid out in order with an inner gap
/// between each pair of adjacent items, and the strip is shifted along
/// the scroll axis by the workspace's current scroll offset.
pub(super) fn child_rect(
  workspace: &Workspace,
  child: &TilingContainer,
  parent_rect: &Rect,
) -> anyhow::Result<Rect> {
  let scroll_axis = workspace.tiling_direction();

  let viewport = match scroll_axis {
    TilingDirection::Horizontal => parent_rect.width(),
    TilingDirection::Vertical => parent_rect.height(),
  };

  let items = workspace.tiling_children().collect::<Vec<_>>();

  let index = items
    .iter()
    .position(|item| item.id() == child.id())
    .context("Container is not a strip item of the workspace.")?;

  let layout =
    StripLayout::new(&items, viewport, inner_gap(workspace, child)?);
  let span = layout.spans[index];

  let along_start = match scroll_axis {
    TilingDirection::Horizontal => parent_rect.x(),
    TilingDirection::Vertical => parent_rect.y(),
  } - workspace.scroll_offset()
    + span.start;
  let along_extent = span.extent;

  Ok(match scroll_axis {
    TilingDirection::Horizontal => Rect::from_xy(
      along_start,
      parent_rect.y(),
      along_extent,
      parent_rect.height(),
    ),
    TilingDirection::Vertical => Rect::from_xy(
      parent_rect.x(),
      along_start,
      parent_rect.width(),
      along_extent,
    ),
  })
}

/// Distance beyond the edge of the virtual screen that parked windows
/// are moved to, so that their shadows stay off-screen too.
const PARK_MARGIN_PX: i32 = 64;

/// Applies positioning rules for a tiling window of a displayed
/// scrolling workspace.
///
/// Tiling windows that are scrolled fully outside the viewport are
/// clamped so that their edge sits flush just beyond the viewport's
/// edge, and are reported as scrolled out. Clamping pairs with hiding
/// the window in `redraw_containers`: cloaking guards against
/// peek-through while the cloak is applied (see
/// `docs/scrolling-layout.md` §5). With `OffscreenWindows::Park`, the
/// window is parked beyond the edges of all monitors instead of being
/// hidden.
pub(super) fn placement(
  window: &TilingWindow,
  rect: Rect,
) -> anyhow::Result<WindowPlacement> {
  let is_positioned = || WindowPlacement {
    rect: rect.clone(),
    is_scrolled_out: false,
    parked_rect: None,
  };

  let Some(workspace) = window.workspace() else {
    return Ok(is_positioned());
  };

  if !workspace.is_displayed() {
    return Ok(is_positioned());
  }

  let viewport_rect = workspace.to_rect()?;

  let (rect, is_scrolled_out) = match workspace.tiling_direction() {
    TilingDirection::Horizontal => {
      if rect.right <= viewport_rect.left {
        // Scrolled out of view to the left: clamp so that the right
        // edge of the window is flush with the viewport's left edge.
        (
          rect.translate_to_coordinates(
            viewport_rect.left - rect.width(),
            rect.top,
          ),
          true,
        )
      } else if rect.left >= viewport_rect.right {
        (
          rect.translate_to_coordinates(viewport_rect.right, rect.top),
          true,
        )
      } else {
        (rect, false)
      }
    }
    TilingDirection::Vertical => {
      if rect.bottom <= viewport_rect.top {
        (
          rect.translate_to_coordinates(
            rect.left,
            viewport_rect.top - rect.height(),
          ),
          true,
        )
      } else if rect.top >= viewport_rect.bottom {
        (
          rect.translate_to_coordinates(rect.left, viewport_rect.bottom),
          true,
        )
      } else {
        (rect, false)
      }
    }
  };

  let is_parked = is_scrolled_out
    && workspace.config().scroll.offscreen_windows
      == OffscreenWindows::Park;

  let parked_rect = is_parked
    .then(|| parked_rect(&workspace, &rect, &viewport_rect))
    .flatten();

  Ok(WindowPlacement {
    rect,
    is_scrolled_out,
    parked_rect,
  })
}

/// Rect beyond the edges of all monitors to park a scrolled-out window
/// at, on the side of the viewport that it's scrolled out of.
///
/// `clamped_rect` is the window's rect clamped just beyond the viewport's
/// edge. Returns `None` if the workspace isn't attached to a monitor.
fn parked_rect(
  workspace: &Workspace,
  clamped_rect: &Rect,
  viewport_rect: &Rect,
) -> Option<Rect> {
  let Container::Root(root) = workspace.monitor()?.parent()? else {
    return None;
  };

  let screen = root
    .monitors()
    .iter()
    .map(|monitor| monitor.native_properties().bounds)
    .reduce(|bounds, monitor_bounds| bounds.union(&monitor_bounds))?;

  Some(match workspace.tiling_direction() {
    TilingDirection::Horizontal => {
      let x = if clamped_rect.left >= viewport_rect.right {
        screen.right + PARK_MARGIN_PX
      } else {
        screen.left - clamped_rect.width() - PARK_MARGIN_PX
      };

      clamped_rect.translate_to_coordinates(x, clamped_rect.top)
    }
    TilingDirection::Vertical => {
      let y = if clamped_rect.top >= viewport_rect.bottom {
        screen.bottom + PARK_MARGIN_PX
      } else {
        screen.top - clamped_rect.height() - PARK_MARGIN_PX
      };

      clamped_rect.translate_to_coordinates(clamped_rect.left, y)
    }
  })
}

/// Normalizes a workspace's state for the scrolling layout.
///
/// Clamps the sizes of the workspace's top-level tiling children into
/// the range of valid viewport fractions, resets the scroll offset, and
/// scrolls the focused descendant into view (a no-op if the focused
/// container is not in the workspace).
///
/// All-or-nothing: if scrolling the focused descendant into view fails,
/// the sizes and the scroll offset are restored.
pub(super) fn normalize(
  workspace: &Workspace,
  state: &WmState,
) -> anyhow::Result<()> {
  let children = workspace.tiling_children().collect::<Vec<_>>();

  let prev_sizes = children
    .iter()
    .map(TilingSizeGetters::tiling_size)
    .collect::<Vec<_>>();

  let prev_offset = workspace.scroll_offset();

  // Sizes of strip items are fractions of the viewport. Clamp sizes
  // that were set as shares of the workspace (e.g. `1/3` with three
  // windows) into the valid range.
  for child in &children {
    child
      .set_tiling_size(ScrollConfig::clamp_item_size(child.tiling_size()));
  }

  workspace.set_scroll_offset(0);

  let result = match state.focused_container() {
    Some(focused_container) => {
      ensure_descendant_visible(workspace, &focused_container).map(|_| ())
    }
    None => Ok(()),
  };

  if result.is_err() {
    for (child, size) in children.iter().zip(prev_sizes) {
      child.set_tiling_size(size);
    }

    workspace.set_scroll_offset(prev_offset);
  }

  result
}

/// Where to insert a new window in a scrolling workspace.
///
/// Tiling windows always become top-level strip items (columns are only
/// created explicitly, e.g. by dropping a window onto another). The
/// position within the strip is given by the workspace's
/// `insert_position` scroll config.
///
/// Returns tuple of (parent container, insertion index).
fn insertion_target(
  window_state: &WindowState,
  focused_container: &Container,
  focused_workspace: &Workspace,
) -> (Container, usize) {
  if *window_state != WindowState::Tiling {
    return (
      focused_workspace.clone().into(),
      focused_workspace.child_count(),
    );
  }

  let focused_strip_index =
    focused_strip_item_index(focused_container, focused_workspace);

  let insert_index =
    match focused_workspace.config().scroll.insert_position {
      ScrollInsertPosition::Start => 0,
      ScrollInsertPosition::BeforeFocused => {
        focused_strip_index.unwrap_or(0)
      }
      ScrollInsertPosition::AfterFocused => focused_strip_index
        .map_or(focused_workspace.child_count(), |index| index + 1),
      ScrollInsertPosition::End => focused_workspace.child_count(),
    };

  (focused_workspace.clone().into(), insert_index)
}

/// Gets the index of the strip item that contains the focused container.
///
/// Falls back to the first tiling window when the focused container is
/// not tiling (e.g. a floating window). Returns `None` if the workspace
/// has no tiling windows.
fn focused_strip_item_index(
  focused_container: &Container,
  workspace: &Workspace,
) -> Option<usize> {
  let tiling_container = match focused_container {
    // Use the focused tiling window.
    Container::TilingWindow(_) => Some(focused_container.clone()),
    // If a non-tiling window is focused, use the first tiling window
    // found.
    _ => workspace
      .descendant_focus_order()
      .find(Container::is_tiling_window),
  };

  tiling_container
    .and_then(|container| strip_item_index(workspace, &container))
}

/// Inserts a window into the target workspace as part of moving it
/// there.
///
/// Tiling windows are inserted at the strip level directly after the
/// strip item that contains `insertion_sibling` (or appended to the end
/// of the strip if the target workspace has no tiling windows). Columns
/// are never entered, so the window always becomes a strip item of its
/// own.
fn insert_window_into_workspace(
  window: &WindowContainer,
  target_workspace: &Workspace,
  insertion_sibling: Option<WindowContainer>,
  state: &mut WmState,
) -> anyhow::Result<()> {
  if window.is_tiling_window() {
    let insert_index = insertion_sibling
      .and_then(|sibling| {
        strip_item_index(target_workspace, &sibling.into())
      })
      .map_or(target_workspace.child_count(), |index| index + 1);

    return move_container_within_tree(
      &window.clone().into(),
      &target_workspace.clone().into(),
      insert_index,
      state,
    );
  }

  move_container_within_tree(
    &window.clone().into(),
    &target_workspace.clone().into(),
    target_workspace.child_count(),
    state,
  )
}

/// Moves a strip item in the given direction.
///
/// Moving along the scroll axis reorders the item within the strip;
/// moving cross-axis moves it to the workspace (or monitor) in that
/// direction. The workspace's tiling direction (i.e. its scroll axis)
/// is never inverted.
fn move_child_in_direction(
  window: &TilingWindow,
  workspace: &Workspace,
  direction: &Direction,
  state: &mut WmState,
) -> anyhow::Result<()> {
  let parent: Container = workspace.clone().into();

  let has_matching_tiling_direction = workspace.tiling_direction()
    == TilingDirection::from_direction(direction);

  if has_matching_tiling_direction {
    if let Some(sibling) = tiling_sibling_in_direction(window, direction) {
      // Swap positions with the sibling strip item, which can be a
      // window or a column (split container). Sizes are preserved.
      move_container_within_tree(
        &window.clone().into(),
        &parent,
        sibling.index(),
        state,
      )?;

      state
        .pending_sync
        .queue_container_to_redraw(sibling)
        .queue_container_to_redraw(window.clone());

      if window.focus_index() == 0 {
        state
          .pending_sync
          .queue_workspace_to_rescroll(workspace.clone());
      }

      return Ok(());
    }
  }

  move_to_workspace_in_direction(&window.clone().into(), direction, state)
}

/// Resizes a strip item directly along the scroll axis.
///
/// Strip items are sized as a fraction of the viewport, independent of
/// their siblings.
fn resize_item(container_to_resize: &TilingContainer, target_size: f32) {
  container_to_resize
    .set_tiling_size(ScrollConfig::clamp_item_size(target_size));
}

/// Gets the factor by which a container's tiling size should be rescaled
/// when it moves out of a column (or other nested split) to become a
/// strip item of a scrolling workspace.
///
/// Strip items are sized as fractions of the viewport (along the scroll
/// axis), whereas nested containers are sized as fractions of their
/// parent's extent. For example, a window that fills half of a column
/// that is in turn half of the viewport ends up as a quarter of the
/// viewport.
///
/// Returns `1.0` when no rescale should be applied: when the container
/// already is a strip item, or when it is not a descendant of a
/// scrolling workspace.
fn rescale_factor_for_move(container_to_move: &Container) -> f32 {
  // Get the top-level strip item containing the container (i.e. its
  // ancestor that is a direct child of a scrolling workspace). This can
  // be the container itself.
  let strip_item =
    container_to_move.self_and_ancestors().find(|ancestor| {
      ancestor.parent().is_some_and(|parent| {
        matches!(
          &parent,
          Container::Workspace(workspace)
            if super::supports_scrolling(workspace)
        )
      })
    });

  let Some(strip_item) = strip_item else {
    return 1.;
  };

  // The container is already a strip item, so its size already is a
  // fraction of the viewport.
  if strip_item.id() == container_to_move.id() {
    return 1.;
  }

  // Multiply the sizes of the ancestors from the container's parent up to
  // and including the strip item. All of these are tiling containers.
  let mut rescale_factor = 1.;

  for ancestor in container_to_move.self_and_ancestors().skip(1) {
    if let Ok(tiling_ancestor) = ancestor.as_tiling_container() {
      rescale_factor *= tiling_ancestor.tiling_size();
    }

    if ancestor.id() == strip_item.id() {
      break;
    }
  }

  rescale_factor
}

#[cfg(test)]
mod tests {
  use wm_common::{GapsConfig, ScrollConfig, TilingDirection};

  use super::*;
  use crate::test_utils::mock_scrolling_workspace;

  #[test]
  fn clamps_horizontally_scrolled_out_windows() {
    let (_workspace, windows) = mock_scrolling_workspace(
      TilingDirection::Horizontal,
      1,
      0.5,
      &GapsConfig::default(),
      ScrollConfig::default(),
    );

    // Viewport is the monitor's working area: (0, 0, 1680, 1000).
    let window = &windows[0];

    // Fully out of view to the right: clamp so that the left edge of
    // the window is flush with the viewport's right edge.
    let rect = Rect::from_xy(3000, 0, 840, 1000);
    let result = placement(window, rect).unwrap();
    assert!(result.is_scrolled_out);
    assert_eq!(result.rect.x(), 1680);
    assert_eq!(result.rect.width(), 840);

    // Fully out of view to the left: clamp so that the right edge of
    // the window is flush with the viewport's left edge.
    let rect = Rect::from_xy(-2000, 0, 840, 1000);
    let result = placement(window, rect).unwrap();
    assert!(result.is_scrolled_out);
    assert_eq!(result.rect.right, 0);

    // Partially visible windows keep their natural rect.
    let rect = Rect::from_xy(1500, 0, 840, 1000);
    let result = placement(window, rect).unwrap();
    assert!(!result.is_scrolled_out);
    assert_eq!(result.rect.x(), 1500);
  }

  #[test]
  fn parks_scrolled_out_windows_beyond_all_monitors() {
    let (workspace, windows) = mock_scrolling_workspace(
      TilingDirection::Horizontal,
      1,
      0.5,
      &GapsConfig::default(),
      ScrollConfig {
        offscreen_windows: OffscreenWindows::Park,
        ..ScrollConfig::default()
      },
    );

    // Parking needs the monitor setup, so the workspace's monitor is
    // attached to the container tree.
    let state = crate::wm_state::WmState::mock();
    crate::commands::container::attach_container(
      &workspace.parent().unwrap(),
      &state.root_container.clone().into(),
      None,
    )
    .unwrap();

    let screen = workspace.monitor().unwrap().native_properties().bounds;
    let window = &windows[0];

    let result =
      placement(window, Rect::from_xy(3000, 0, 840, 1000)).unwrap();
    let parked = result.parked_rect.clone().unwrap();

    // The window appears just beyond the viewport, but is parked beyond
    // the edge of all monitors.
    assert!(result.is_scrolled_out);
    assert!(!result.is_hidden_by_layout());
    assert_eq!(result.rect.x(), 1680);
    assert!(parked.left > screen.right);
    assert_eq!(result.window_rect(), &parked);

    let result =
      placement(window, Rect::from_xy(-2000, 0, 840, 1000)).unwrap();
    assert!(result.parked_rect.unwrap().right < screen.left);

    // Windows in view aren't parked.
    let result =
      placement(window, Rect::from_xy(0, 0, 840, 1000)).unwrap();
    assert!(result.parked_rect.is_none());
  }

  #[test]
  fn hides_scrolled_out_windows_by_default() {
    let (_workspace, windows) = mock_scrolling_workspace(
      TilingDirection::Horizontal,
      1,
      0.5,
      &GapsConfig::default(),
      ScrollConfig::default(),
    );

    let result =
      placement(&windows[0], Rect::from_xy(3000, 0, 840, 1000)).unwrap();

    assert!(result.parked_rect.is_none());
    assert!(result.is_hidden_by_layout());
  }

  #[test]
  fn clamps_vertically_scrolled_out_windows() {
    let (_workspace, windows) = mock_scrolling_workspace(
      TilingDirection::Vertical,
      1,
      0.5,
      &GapsConfig::default(),
      ScrollConfig::default(),
    );

    let window = &windows[0];

    // Fully out of view at the bottom: clamp so that the top edge of
    // the window is flush with the viewport's bottom edge.
    let rect = Rect::from_xy(0, 3000, 1680, 500);
    let result = placement(window, rect).unwrap();
    assert!(result.is_scrolled_out);
    assert_eq!(result.rect.y(), 1000);
    assert_eq!(result.rect.height(), 500);

    // Fully out of view at the top: clamp so that the bottom edge of
    // the window is flush with the viewport's top edge.
    let rect = Rect::from_xy(0, -2000, 1680, 500);
    let result = placement(window, rect).unwrap();
    assert!(result.is_scrolled_out);
    assert_eq!(result.rect.bottom, 0);
  }

  #[test]
  fn default_item_size_follows_scroll_axis() {
    let scroll_config = ScrollConfig {
      window_width: ViewportFraction::constant(0.4),
      window_height: ViewportFraction::constant(0.8),
      ..ScrollConfig::default()
    };

    let (workspace, _windows) = mock_scrolling_workspace(
      TilingDirection::Horizontal,
      1,
      0.5,
      &GapsConfig::default(),
      scroll_config,
    );

    assert!((default_item_size(&workspace) - 0.4).abs() < f32::EPSILON);

    // Flipping the scroll axis at runtime (e.g. `toggle-tiling-direction`)
    // switches to the size configured for the new axis.
    workspace.set_tiling_direction(TilingDirection::Vertical);
    assert!((default_item_size(&workspace) - 0.8).abs() < f32::EPSILON);
  }

  #[test]
  fn cycles_to_next_preset() {
    let presets = [0.25, 0.5, 1.0].map(ViewportFraction::constant);

    assert_eq!(next_preset(0.25, &presets, false), Some(0.5));
    assert_eq!(next_preset(1.0, &presets, false), Some(0.25));
    assert_eq!(next_preset(0.5, &presets, true), Some(0.25));
    assert_eq!(next_preset(0.25, &presets, true), Some(1.0));

    // Sizes between presets go to the adjacent preset in the cycle
    // direction.
    assert_eq!(next_preset(0.3, &presets, false), Some(0.5));
    assert_eq!(next_preset(0.3, &presets, true), Some(0.25));

    // Sizes within the tolerance of a preset count as that preset.
    assert_eq!(next_preset(0.5004, &presets, false), Some(1.0));
    assert_eq!(next_preset(0.4996, &presets, true), Some(0.25));

    assert_eq!(next_preset(0.5, &[], false), None);
  }

  #[test]
  fn computes_minimal_scroll_delta() {
    let viewport = AxisSpan {
      start: 0,
      extent: 1000,
    };

    let delta = |start, extent| {
      scroll_delta(
        ScrollAlign::Minimal,
        viewport,
        AxisSpan { start, extent },
      )
    };

    // Fully visible items don't scroll.
    assert_eq!(delta(100, 500), 0);
    // Items cut off at the start scroll back by the cut-off distance.
    assert_eq!(delta(-200, 500), -200);
    // Items cut off at the end scroll forward by the cut-off distance.
    assert_eq!(delta(800, 500), 300);
  }

  #[test]
  fn computes_center_scroll_delta() {
    let viewport = AxisSpan {
      start: 100,
      extent: 1000,
    };

    let delta = |start, extent| {
      scroll_delta(
        ScrollAlign::Center,
        viewport,
        AxisSpan { start, extent },
      )
    };

    assert_eq!(delta(400, 400), 0);
    assert_eq!(delta(900, 400), 500);
    assert_eq!(delta(-300, 400), -700);
  }

  #[test]
  fn lays_out_strip_items_back_to_back() {
    let gaps_config = GapsConfig {
      inner_gap: wm_platform::LengthValue::from_px(10),
      ..GapsConfig::default()
    };

    let (workspace, windows) = mock_scrolling_workspace(
      TilingDirection::Horizontal,
      4,
      0.3,
      &gaps_config,
      ScrollConfig::default(),
    );

    // Uneven sizes, so that rounding differs per item.
    for (window, size) in windows.iter().zip([0.3, 0.55, 0.7, 0.123]) {
      window.set_tiling_size(size);
    }

    let viewport = viewport_extent(&workspace).unwrap();
    let gap = inner_gap(&workspace, &windows[0].clone().into()).unwrap();
    assert!(gap > 0);

    // The strip is the sum of the items' rounded extents and the gaps.
    let extents = windows
      .iter()
      .map(|window| item_extent(&window.clone().into(), viewport))
      .collect::<Vec<_>>();

    let gap_count = i32::try_from(extents.len() - 1).unwrap();
    let expected_extent = extents.iter().sum::<i32>() + gap * gap_count;

    assert_eq!(strip_extent(&workspace).unwrap(), expected_extent);

    // Each item starts where the previous one ends, shifted by the scroll
    // offset.
    workspace.set_scroll_offset(100);
    let viewport_rect = workspace.to_rect().unwrap();
    let mut expected_start = viewport_rect.x() - 100;

    for (window, extent) in windows.iter().zip(&extents) {
      let rect = window.to_rect().unwrap();

      assert_eq!(rect.x(), expected_start);
      assert_eq!(rect.width(), *extent);
      assert_eq!(rect.height(), viewport_rect.height());

      expected_start += extent + gap;
    }
  }

  #[test]
  fn lone_strip_item_fills_the_viewport() {
    let (workspace, windows) = mock_scrolling_workspace(
      TilingDirection::Vertical,
      1,
      0.4,
      &GapsConfig::default(),
      ScrollConfig::default(),
    );

    let viewport = viewport_extent(&workspace).unwrap();

    assert_eq!(strip_extent(&workspace).unwrap(), viewport);
    assert_eq!(max_scroll_offset(&workspace).unwrap(), 0);
    assert_eq!(windows[0].to_rect().unwrap().height(), viewport);
    // The stored size applies again once there are more items.
    assert!((windows[0].tiling_size() - 0.4).abs() < f32::EPSILON);
  }

  #[test]
  fn empty_strip_has_no_extent() {
    let (workspace, windows) = mock_scrolling_workspace(
      TilingDirection::Horizontal,
      1,
      0.4,
      &GapsConfig::default(),
      ScrollConfig::default(),
    );

    crate::commands::container::detach_container(
      windows[0].clone().into(),
    )
    .unwrap();

    assert_eq!(strip_extent(&workspace).unwrap(), 0);
    assert_eq!(max_scroll_offset(&workspace).unwrap(), 0);
  }
}
