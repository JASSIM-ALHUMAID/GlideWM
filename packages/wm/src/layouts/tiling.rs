//! The default tiling layout.
//!
//! Tiling children share the space of their parent; each child's
//! `tiling_size` is its share of that space alongside its siblings, and
//! resizing one child resizes the others. This module implements the
//! default behavior that other layouts override (see `super`).

use anyhow::Context;
use wm_common::{
  LayoutSwitchBehavior, TilingDirection, WindowState, WorkspaceLayout,
};
use wm_platform::{Direction, Rect};

use super::{geometry::AxisSpan, InsertionPlan, LayoutBehavior};
use crate::{
  commands::container::{
    flatten_child_split_containers, move_container_within_tree,
    wrap_in_split_container,
  },
  models::{
    Container, SplitContainer, TilingContainer, TilingWindow,
    WindowContainer, Workspace,
  },
  traits::{
    CommonGetters, TilingDirectionGetters, TilingSizeGetters,
    MIN_TILING_SIZE,
  },
  user_config::UserConfig,
  wm_state::WmState,
};

/// The default tiling layout.
///
/// Uses the share-based defaults of [`LayoutBehavior`].
pub(super) struct TilingLayout;

impl LayoutBehavior for TilingLayout {
  fn insertion_target(
    &self,
    window_state: &WindowState,
    focused_container: &Container,
    workspace: &Workspace,
  ) -> anyhow::Result<InsertionPlan> {
    insertion_target(window_state, focused_container, workspace)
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

  fn on_layout_activated(
    &self,
    workspace: &Workspace,
    _prev_layout: WorkspaceLayout,
    _behavior: LayoutSwitchBehavior,
    _state: &WmState,
  ) -> anyhow::Result<()> {
    // Sizes set while another layout was active can sum to more than the
    // full viewport (e.g. viewport fractions of a strip). A BSP tree is
    // made of even splits, so its sizes already fill the viewport.
    normalize_sizes(workspace);

    Ok(())
  }
}

/// Rect of a tiling child that shares the space of its parent with its
/// siblings.
///
/// This is the generic share-based geometry used for all tiling
/// containers; direct children of a workspace dispatch through
/// [`super::child_rect`] instead, which falls back to this for the
/// tiling layout.
pub(crate) fn shared_child_rect(
  child: &TilingContainer,
  parent_direction: TilingDirection,
  parent_rect: &Rect,
) -> anyhow::Result<Rect> {
  let (horizontal_gap, vertical_gap) = child.inner_gaps()?;
  let inner_gap = match parent_direction {
    TilingDirection::Vertical => vertical_gap,
    TilingDirection::Horizontal => horizontal_gap,
  };

  let siblings = child
    .self_and_siblings()
    .filter_map(|sibling| sibling.as_tiling_container().ok())
    .collect::<Vec<_>>();

  let index = siblings
    .iter()
    .position(|sibling| sibling.id() == child.id())
    .context("Container is not amongst its siblings.")?;

  let sizes = siblings
    .iter()
    .map(TilingSizeGetters::tiling_size)
    .collect::<Vec<_>>();

  let parent_extent = match parent_direction {
    TilingDirection::Vertical => parent_rect.height(),
    TilingDirection::Horizontal => parent_rect.width(),
  };

  let span = tile_spans(&sizes, parent_extent, inner_gap)
    .get(index)
    .copied()
    .context("No span for container.")?;

  Ok(span.to_rect(parent_rect, parent_direction))
}

/// Spans of tiles with the given tiling sizes along an axis of
/// `parent_extent`, with `gap` between adjacent tiles.
///
/// Boundaries are rounded from the cumulative sizes instead of each tile
/// being rounded on its own, so rounding error doesn't accumulate. The
/// last tile takes the remaining pixels, so the tiles and gaps exactly
/// cover the axis.
#[allow(
  clippy::cast_precision_loss,
  clippy::cast_possible_truncation,
  clippy::cast_possible_wrap
)]
pub(crate) fn tile_spans(
  sizes: &[f32],
  parent_extent: i32,
  gap: i32,
) -> Vec<AxisSpan> {
  if sizes.is_empty() {
    return Vec::new();
  }

  let gap_count = sizes.len() as i32 - 1;
  let gap_total = gap * gap_count;
  let available = (parent_extent - gap_total).max(0);

  let mut spans = Vec::with_capacity(sizes.len());
  let mut cumulative = 0.;
  let mut boundary = 0;

  for (index, size) in sizes.iter().enumerate() {
    let is_last = index + 1 == sizes.len();
    let gap_before = gap * index as i32;

    let start = (boundary + gap_before).min(parent_extent);
    cumulative += size.max(0.);

    boundary = if is_last {
      available
    } else {
      ((cumulative * available as f32).round() as i32).clamp(0, available)
    };

    let end = (boundary + gap_before).min(parent_extent).max(start);
    spans.push(AxisSpan {
      start,
      extent: end - start,
    });
  }

  debug_assert!(
    parent_extent < gap_total
      || spans.iter().map(|span| span.extent).sum::<i32>() + gap_total
        == parent_extent,
    "Tiles and gaps must cover the parent's axis."
  );

  spans
}

/// Rect of a direct child of a tiling workspace.
pub(super) fn child_rect(
  child: &TilingContainer,
  workspace: &Workspace,
  parent_rect: &Rect,
) -> anyhow::Result<Rect> {
  shared_child_rect(child, workspace.tiling_direction(), parent_rect)
}

/// Sizes `child` to an even share of the space alongside its siblings
/// after it was attached to a tiling container.
pub(super) fn size_attached_child(child: &TilingContainer) {
  let tiling_siblings = child.tiling_siblings().collect::<Vec<_>>();

  if tiling_siblings.is_empty() {
    child.set_tiling_size(1.0);
    return;
  }

  // Set initial tiling size to 0, and then size up the container
  // to the target size.
  #[allow(clippy::cast_precision_loss)]
  let target_size = 1.0 / (tiling_siblings.len() + 1) as f32;

  child.set_tiling_size(0.0);
  resize_container(child, target_size);
}

/// Redistributes the space freed up by detaching `child_to_remove` from
/// `parent` amongst the remaining siblings.
pub(super) fn redistribute_freed_space(
  child_to_remove: &TilingContainer,
  parent: &Container,
) {
  let tiling_siblings = parent.tiling_children().collect::<Vec<_>>();

  // TODO: Share logic with `resize_container`.
  let available_size =
    tiling_siblings.iter().fold(0.0, |sum, container| {
      sum + container.tiling_size() - MIN_TILING_SIZE
    });

  // Adjust size of the siblings based on the freed up space.
  for sibling in &tiling_siblings {
    let resize_factor =
      (sibling.tiling_size() - MIN_TILING_SIZE) / available_size;

    let size_delta = resize_factor * child_to_remove.tiling_size();
    sibling.set_tiling_size(sibling.tiling_size() + size_delta);
  }
}

/// Rescales the tiling sizes of the workspace's direct children so that
/// they sum to the full viewport.
///
/// The tiling layout sizes children as shares of the space alongside
/// their siblings, so the shares must sum to `1` for the children to
/// fill the viewport. Sizes that were set while the scrolling layout
/// was active are fractions of the viewport that can sum to more than
/// `1` (e.g. two windows at a `scroll.window_width` of `0.7`
/// sum to `1.4`). Rescaling keeps the relative sizes of the children.
pub(super) fn normalize_sizes(workspace: &Workspace) {
  let children = workspace.tiling_children().collect::<Vec<_>>();

  let total_size = children
    .iter()
    .fold(0., |sum, child| sum + child.tiling_size());

  if total_size <= 0. {
    return;
  }

  for child in children {
    child.set_tiling_size(child.tiling_size() / total_size);
  }
}

/// Resizes a tiling container so that its tiling size becomes the given
/// target size.
///
/// The sizes that are freed up by the resize are distributed amongst the
/// container's tiling siblings.
pub(super) fn resize_container(
  container_to_resize: &TilingContainer,
  target_size: f32,
) {
  let tiling_siblings =
    container_to_resize.tiling_siblings().collect::<Vec<_>>();

  // Ignore cases where the container is the only child.
  if tiling_siblings.is_empty() {
    container_to_resize.set_tiling_size(1.);
    return;
  }

  // Prevent the container from being smaller than the minimum size, and
  // larger than the space available from sibling containers.
  #[allow(clippy::cast_precision_loss)]
  let clamped_target_size = target_size.clamp(
    MIN_TILING_SIZE,
    1. - (tiling_siblings.len() as f32 * MIN_TILING_SIZE),
  );

  let size_delta = clamped_target_size - container_to_resize.tiling_size();
  container_to_resize.set_tiling_size(clamped_target_size);

  // Get available tiling size amongst siblings.
  let available_size =
    tiling_siblings.iter().fold(0.0, |sum, container| {
      sum + container.tiling_size() - MIN_TILING_SIZE
    });

  // Distribute the available tiling size amongst its siblings.
  for sibling in &tiling_siblings {
    // Get percentage of resize that affects this container. Siblings are
    // resized in proportion to their current size (i.e. larger containers
    // are shrunk more).
    let resize_factor =
      (sibling.tiling_size() - MIN_TILING_SIZE) / available_size;

    let size_delta = resize_factor * size_delta;

    sibling.set_tiling_size(sibling.tiling_size() - size_delta);
  }
}

/// Gets where to insert a new window in the container tree.
///
/// Rules:
/// - For tiling windows:
///   1. Try to insert after the focused tiling window if one exists.
///   2. If a non-tiling window is focused, try to insert after the first
///      tiling window found.
///   3. If no tiling windows exist, append to the workspace.
/// - For non-tiling windows: Always append to the workspace.
fn insertion_target(
  window_state: &WindowState,
  focused_container: &Container,
  focused_workspace: &Workspace,
) -> anyhow::Result<InsertionPlan> {
  if *window_state == WindowState::Tiling {
    let sibling = match focused_container {
      Container::TilingWindow(_) => Some(focused_container.clone()),
      _ => focused_workspace
        .descendant_focus_order()
        .find(Container::is_tiling_window),
    };

    if let Some(sibling) = sibling {
      return Ok(InsertionPlan::Child {
        parent: sibling.parent().context("No parent.")?,
        index: sibling.index() + 1,
      });
    }
  }

  Ok(InsertionPlan::Child {
    parent: focused_workspace.clone().into(),
    index: focused_workspace.child_count(),
  })
}

/// Inserts a window into the target workspace.
///
/// The window is inserted into the sibling's parent at the sibling's
/// index + 1, or appended to the workspace if there is no sibling to
/// insert after.
fn insert_window_into_workspace(
  window: &WindowContainer,
  target_workspace: &Workspace,
  insertion_sibling: Option<WindowContainer>,
  state: &mut WmState,
) -> anyhow::Result<()> {
  match (window.is_tiling_window(), insertion_sibling) {
    (true, Some(insertion_sibling)) => move_container_within_tree(
      &window.clone().into(),
      &insertion_sibling.clone().parent().context("No parent.")?,
      insertion_sibling.index() + 1,
      state,
    ),
    _ => move_container_within_tree(
      &window.clone().into(),
      &target_workspace.clone().into(),
      target_workspace.child_count(),
      state,
    ),
  }
}

/// Moves a window that has no ancestor that can contain the move, by
/// inverting the workspace's tiling direction to make room for it.
pub(super) fn invert_workspace_direction(
  window_to_move: &TilingWindow,
  direction: &Direction,
  state: &mut WmState,
  config: &UserConfig,
) -> anyhow::Result<()> {
  let workspace = window_to_move.workspace().context("No workspace.")?;

  // Get top-level tiling children of the workspace.
  let workspace_children = workspace
    .tiling_children()
    .filter(|container| container.id() != window_to_move.id())
    .collect::<Vec<_>>();

  // Create a new split container to wrap the window's siblings. For
  // example, in the layout H[1 V[2 3]] where container 3 is moved down,
  // we create a split container around 1 and 2. This results in
  // H[H[1 V[2 3]]], and V[H[1 V[2]] 3] after the tiling direction change.
  if workspace_children.len() > 1 {
    let split_container = SplitContainer::new(
      workspace.tiling_direction(),
      config.value.gaps.clone(),
    );

    wrap_in_split_container(
      &split_container,
      &workspace.clone().into(),
      &workspace_children,
    )?;
  }

  // Invert the tiling direction of the workspace.
  workspace.set_tiling_direction(workspace.tiling_direction().inverse());

  let target_index = match direction {
    Direction::Left | Direction::Up => 0,
    _ => workspace.child_count(),
  };

  // Depending on the direction, place the window either before or after
  // the split container.
  move_container_within_tree(
    &window_to_move.clone().into(),
    &workspace.clone().into(),
    target_index,
    state,
  )?;

  // Workspace might have redundant split containers after the tiling
  // direction change. For example, V[H[1 2] 3] where container 3 is moved
  // up results in H[3 H[1 2]], and needs to be flattened to H[3 1 2].
  flatten_child_split_containers(&workspace.clone().into())?;

  // Resize the window such that the split container and window are each
  // 0.5.
  super::resize_tiling_container(&window_to_move.clone().into(), 0.5);

  state
    .pending_sync
    .queue_containers_to_redraw(workspace.tiling_children());

  Ok(())
}

#[cfg(test)]
mod tests {
  use super::*;

  /// `(sizes, parent extent, gap)` cases that exercise rounding: uneven
  /// shares, odd extents, many tiles and sizes that don't sum to one.
  fn covering_cases() -> Vec<(Vec<f32>, i32, i32)> {
    vec![
      (vec![1.0], 1000, 20),
      (vec![0.5, 0.5], 1000, 20),
      (vec![0.5, 0.2], 1000, 20),
      (vec![0.7, 0.2, 0.1], 999, 20),
      (vec![0.3, 0.45, 0.25], 997, 12),
      (vec![0.333, 0.333, 0.334], 1366, 20),
      (vec![1.0 / 3.0; 3], 1080, 0),
      (vec![0.1; 51], 1000, 20),
    ]
  }

  #[test]
  fn spans_exactly_cover_the_axis() {
    for (sizes, extent, gap) in covering_cases() {
      let spans = tile_spans(&sizes, extent, gap);
      assert_eq!(spans.len(), sizes.len());

      // The first tile starts at the parent's start, and adjacent tiles
      // are separated by exactly one gap.
      assert_eq!(spans[0].start, 0);
      for pair in spans.windows(2) {
        assert_eq!(pair[0].end() + gap, pair[1].start);
      }

      // The last tile ends at the parent's end, and no tile is negative.
      assert_eq!(spans.last().unwrap().end(), extent);
      assert!(spans.iter().all(|span| span.extent >= 0));
    }
  }

  #[test]
  fn even_shares_split_exactly() {
    let spans = tile_spans(&[0.25; 4], 1000, 0);
    assert_eq!(
      spans.iter().map(|span| span.extent).collect::<Vec<_>>(),
      vec![250; 4]
    );
  }

  #[test]
  fn last_tile_takes_the_remaining_pixels() {
    // Sizes that don't sum to one still cover the axis: the last tile
    // takes whatever is left.
    let spans = tile_spans(&[0.5, 0.25], 1000, 20);
    assert_eq!(spans[1].extent, 1000 - 20 - spans[0].extent);
  }
}
