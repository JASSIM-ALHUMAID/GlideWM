//! Short-lived geometry snapshots.
//!
//! Positioning a window asks each of its ancestors for a rectangle, and
//! arranging a strip or a row of tiles asks for every child's rectangle
//! separately. Without a snapshot, that re-computes the same strip spans
//! or tile boundaries once per child, which makes a full redraw
//! quadratic in the number of windows.
//!
//! A [`GeometrySnapshot`] computes the geometry of a workspace once and
//! answers every subsequent query from it. It is deliberately
//! short-lived: it is created at the start of a sync pass or hit test and
//! dropped at the end, so there is no invalidation logic to keep in sync
//! with the container tree.

use std::collections::HashMap;

use uuid::Uuid;
use wm_common::{TilingDirection, WorkspaceLayout};
use wm_platform::Rect;

use super::{scrolling, tiling, top_level_layout};
use crate::{
  models::{Container, DirectionContainer, TilingContainer, Workspace},
  traits::{
    CommonGetters, PositionGetters, TilingDirectionGetters,
    TilingSizeGetters,
  },
};

/// A range along a layout axis, in pixels.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AxisSpan {
  /// Start of the range, relative to the parent's start along the axis.
  pub start: i32,

  /// Extent of the range along the axis.
  pub extent: i32,
}

impl AxisSpan {
  /// Span of `rect` along the given axis.
  pub fn of_rect(rect: &Rect, axis: TilingDirection) -> Self {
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
  pub fn end(self) -> i32 {
    self.start + self.extent
  }

  /// Position of the middle of the span.
  pub fn center(self) -> i32 {
    self.start + self.extent / 2
  }

  /// Rect covered by the span across `parent_rect` along the given axis.
  pub fn to_rect(self, parent_rect: &Rect, axis: TilingDirection) -> Rect {
    match axis {
      TilingDirection::Horizontal => Rect::from_xy(
        parent_rect.x() + self.start,
        parent_rect.y(),
        self.extent,
        parent_rect.height(),
      ),
      TilingDirection::Vertical => Rect::from_xy(
        parent_rect.x(),
        parent_rect.y() + self.start,
        parent_rect.width(),
        self.extent,
      ),
    }
  }
}

/// Geometry of the strip of a scrolling workspace's top-level children.
#[derive(Clone, Debug)]
pub struct StripGeometry {
  /// Strip items in layout order.
  item_ids: Vec<Uuid>,

  /// Span of each item along the scroll axis, starting at the strip's
  /// start (i.e. without the scroll offset applied).
  spans: Vec<AxisSpan>,

  /// Inner gap between adjacent items along the scroll axis.
  gap: i32,

  /// Viewport of the workspace, i.e. the rect that the strip is laid out
  /// in.
  viewport: Rect,

  /// Scroll axis of the strip.
  axis: TilingDirection,

  /// Scroll offset that the spans were resolved for.
  scroll_offset: i32,

  /// Index of each strip item by ID.
  index_by_id: HashMap<Uuid, usize>,
}

impl StripGeometry {
  /// Lays out `items` for `viewport` at the given scroll offset.
  fn new(
    items: &[TilingContainer],
    viewport: Rect,
    axis: TilingDirection,
    scroll_offset: i32,
    gap: i32,
  ) -> Self {
    let viewport_extent = match axis {
      TilingDirection::Horizontal => viewport.width(),
      TilingDirection::Vertical => viewport.height(),
    };

    let layout = scrolling::StripLayout::new(items, viewport_extent, gap);

    Self {
      item_ids: items.iter().map(CommonGetters::id).collect(),
      spans: layout.spans().to_vec(),
      gap,
      viewport,
      axis,
      scroll_offset,
      index_by_id: items
        .iter()
        .enumerate()
        .map(|(index, item)| (item.id(), index))
        .collect(),
    }
  }

  /// Span of each item along the scroll axis, starting at the strip's
  /// start.
  pub fn spans(&self) -> &[AxisSpan] {
    &self.spans
  }

  /// Index of the item with the given ID within the strip.
  pub fn index_of(&self, item_id: &Uuid) -> Option<usize> {
    self.index_by_id.get(item_id).copied()
  }

  /// Rect of the strip item with the given ID, with the scroll offset
  /// applied.
  pub fn item_rect(&self, item_id: &Uuid) -> Option<Rect> {
    let index = self.index_of(item_id)?;
    let span = self.spans.get(index)?;

    // The ID map and the item order must agree.
    debug_assert_eq!(self.item_ids.get(index), Some(item_id));

    // Items are laid out back to back with the inner gap in between.
    debug_assert_eq!(
      span.start,
      self.spans[..index]
        .iter()
        .map(|span| span.extent)
        .sum::<i32>()
        + self.gap * i32::try_from(index).ok()?,
      "Strip items must be laid out back to back."
    );

    let along_start = match self.axis {
      TilingDirection::Horizontal => self.viewport.x(),
      TilingDirection::Vertical => self.viewport.y(),
    } - self.scroll_offset
      + span.start;

    Some(match self.axis {
      TilingDirection::Horizontal => Rect::from_xy(
        along_start,
        self.viewport.y(),
        span.extent,
        self.viewport.height(),
      ),
      TilingDirection::Vertical => Rect::from_xy(
        self.viewport.x(),
        along_start,
        self.viewport.width(),
        span.extent,
      ),
    })
  }
}

/// Layout geometry of one workspace, computed once and reused by every
/// placement and hit test that is part of the same operation.
#[derive(Clone, Debug)]
pub struct WorkspaceGeometry {
  /// Viewport of the workspace, i.e. its rect with outer gaps applied.
  viewport: Rect,

  /// Geometry of the top-level strip, for workspaces that arrange their
  /// direct children as a scrolling strip.
  strip: Option<StripGeometry>,

  /// Rect of every tiling container in the workspace's tree, by ID.
  rects: HashMap<Uuid, Rect>,

  /// Bounds of all monitors, used to park scrolled-out windows.
  virtual_screen: Option<Rect>,
}

impl WorkspaceGeometry {
  /// Computes the layout geometry of `workspace`'s container tree.
  ///
  /// Fails if the workspace isn't attached to a monitor, in which case
  /// the caller should fall back to the direct positioning path.
  pub fn new(workspace: &Workspace) -> anyhow::Result<Self> {
    let viewport = workspace.to_rect()?;
    let axis = workspace.tiling_direction();
    let children = workspace.tiling_children().collect::<Vec<_>>();

    let viewport_extent = match axis {
      TilingDirection::Horizontal => viewport.width(),
      TilingDirection::Vertical => viewport.height(),
    };

    let inner_gap = match children.first() {
      Some(first_child) => inner_gap(first_child, axis)?,
      None => 0,
    };

    // The top level of a retained strip is a strip too, even though the
    // workspace's configured layout is another one.
    let strip = (top_level_layout(workspace)
      == WorkspaceLayout::Scrolling
      && !children.is_empty())
    .then(|| {
      StripGeometry::new(
        &children,
        viewport.clone(),
        axis,
        workspace.scroll_offset(),
        inner_gap,
      )
    });

    let spans = match &strip {
      Some(strip) => strip.spans().to_vec(),
      None => tiling::tile_spans(
        &children
          .iter()
          .map(TilingSizeGetters::tiling_size)
          .collect::<Vec<_>>(),
        viewport_extent,
        inner_gap,
      ),
    };

    let mut rects = HashMap::with_capacity(children.len() + 1);
    rects.insert(workspace.id(), viewport.clone());

    for (child, span) in children.iter().zip(spans) {
      let child_rect = span.to_rect(&viewport, axis);

      // Strip items are resolved from the strip geometry, which also
      // keeps their order for hit testing.
      if strip.is_none() {
        rects.insert(child.id(), child_rect.clone());
      }

      fill_descendant_rects(child, &child_rect, &mut rects)?;
    }

    Ok(Self {
      viewport,
      strip,
      rects,
      virtual_screen: virtual_screen(workspace),
    })
  }

  /// Viewport of the workspace.
  pub fn viewport(&self) -> &Rect {
    &self.viewport
  }

  /// Rect of the container with the given ID, if it's a tiling container
  /// of the workspace.
  pub fn rect_of(&self, container_id: &Uuid) -> Option<Rect> {
    self
      .rects
      .get(container_id)
      .cloned()
      .or_else(|| self.strip.as_ref()?.item_rect(container_id))
  }

  /// Bounds of all monitors, used to park scrolled-out windows.
  pub fn virtual_screen(&self) -> Option<Rect> {
    self.virtual_screen.clone()
  }
}

/// Fills in the rects of the tiling descendants of `root`, whose own rect
/// is `root_rect`.
///
/// Every direction container splits its rect amongst its tiling children
/// with [`tiling::tile_spans`], so each level is computed once instead of
/// once per child.
fn fill_descendant_rects(
  root: &TilingContainer,
  root_rect: &Rect,
  rects: &mut HashMap<Uuid, Rect>,
) -> anyhow::Result<()> {
  let mut stack = vec![(root.clone(), root_rect.clone())];

  while let Some((container, rect)) = stack.pop() {
    let Ok(direction_container) = container.as_direction_container()
    else {
      continue;
    };

    // A workspace can't be nested below itself; only splits arrange
    // tiling children here.
    let DirectionContainer::Split(split) = direction_container else {
      continue;
    };

    let children = split.tiling_children().collect::<Vec<_>>();
    let Some(first_child) = children.first() else {
      continue;
    };

    let axis = split.tiling_direction();
    let gap = inner_gap(first_child, axis)?;

    let parent_extent = match axis {
      TilingDirection::Horizontal => rect.width(),
      TilingDirection::Vertical => rect.height(),
    };

    let sizes = children
      .iter()
      .map(TilingSizeGetters::tiling_size)
      .collect::<Vec<_>>();

    for (child, span) in
      children
        .iter()
        .zip(tiling::tile_spans(&sizes, parent_extent, gap))
    {
      let child_rect = span.to_rect(&rect, axis);
      rects.insert(child.id(), child_rect.clone());
      stack.push((child.clone(), child_rect));
    }
  }

  Ok(())
}

/// Inner gap between tiling siblings along the given axis, in pixels.
///
/// Tiling siblings share the gaps config of the parent they were attached
/// to, so the gap of the first child applies to all of them.
fn inner_gap(
  child: &TilingContainer,
  axis: TilingDirection,
) -> anyhow::Result<i32> {
  let (horizontal_gap, vertical_gap) = child.inner_gaps()?;

  Ok(match axis {
    TilingDirection::Horizontal => horizontal_gap,
    TilingDirection::Vertical => vertical_gap,
  })
}

/// Bounds of all monitors of the workspace's container tree.
pub fn virtual_screen(workspace: &Workspace) -> Option<Rect> {
  let root = workspace.monitor()?.parent()?;

  let Container::Root(root) = root else {
    return None;
  };

  root
    .monitors()
    .iter()
    .map(|monitor| monitor.native_properties().bounds)
    .reduce(|bounds, monitor_bounds| bounds.union(&monitor_bounds))
}

/// Short-lived cache of workspace geometries.
///
/// Geometries are computed lazily on first use and shared by every query
/// of the same operation.
#[derive(Debug, Default)]
pub struct GeometrySnapshot {
  workspaces: HashMap<Uuid, WorkspaceGeometry>,
}

impl GeometrySnapshot {
  /// Creates an empty snapshot.
  pub fn new() -> Self {
    Self::default()
  }

  /// Adds the geometry of `workspace` to the snapshot if it isn't there
  /// yet.
  pub fn prepare(&mut self, workspace: &Workspace) -> anyhow::Result<()> {
    if self.workspaces.contains_key(&workspace.id()) {
      return Ok(());
    }

    let geometry = WorkspaceGeometry::new(workspace)?;
    self.workspaces.insert(workspace.id(), geometry);

    Ok(())
  }

  /// Geometry of `workspace`, if it was prepared.
  pub fn workspace_geometry(
    &self,
    workspace: &Workspace,
  ) -> Option<&WorkspaceGeometry> {
    self.workspaces.get(&workspace.id())
  }

  /// Rect of `container`, if the geometry of its workspace was prepared
  /// and covers it.
  pub fn rect_of(&self, container: &Container) -> Option<Rect> {
    let workspace = container.workspace()?;
    self
      .workspaces
      .get(&workspace.id())?
      .rect_of(&container.id())
  }
}

#[cfg(test)]
mod tests {
  use wm_common::{GapsConfig, ScrollConfig};

  use super::*;
  use crate::{
    commands::container::attach_container,
    models::{Monitor, SplitContainer, TilingWindow},
    test_utils::mock_scrolling_workspace,
    traits::TilingSizeGetters,
  };

  /// A tiling workspace with a split of three windows with uneven sizes,
  /// attached to a mock monitor.
  fn mock_nested_workspace() -> (Workspace, Vec<TilingWindow>) {
    let workspace = Workspace::mock().call();

    let windows = (0..4)
      .map(|_| TilingWindow::mock().call())
      .collect::<Vec<_>>();

    let split = SplitContainer::mock()
      .tiling_direction(TilingDirection::Vertical)
      .tiling_containers(vec![
        windows[0].clone().into(),
        windows[1].clone().into(),
        windows[2].clone().into(),
      ])
      .call();

    attach_container(
      &windows[3].clone().into(),
      &workspace.clone().into(),
      None,
    )
    .unwrap();
    attach_container(
      &split.clone().into(),
      &workspace.clone().into(),
      None,
    )
    .unwrap();

    // Uneven sizes, so that rounding matters.
    windows[0].set_tiling_size(0.3);
    windows[1].set_tiling_size(0.45);
    windows[2].set_tiling_size(0.25);
    windows[3].set_tiling_size(0.4);
    split.set_tiling_size(0.6);

    let _monitor =
      Monitor::mock().workspaces(vec![workspace.clone()]).call();

    (workspace, windows)
  }

  #[test]
  fn matches_direct_evaluation_of_tiling_rects() {
    let (workspace, windows) = mock_nested_workspace();

    let geometry = WorkspaceGeometry::new(&workspace).unwrap();

    for window in &windows {
      assert_eq!(
        geometry.rect_of(&window.id()).unwrap(),
        window.to_rect().unwrap()
      );
    }
  }

  #[test]
  fn matches_direct_evaluation_of_strip_rects() {
    let (workspace, windows) = mock_scrolling_workspace(
      TilingDirection::Horizontal,
      8,
      0.3,
      &GapsConfig::default(),
      ScrollConfig::default(),
    );

    workspace.set_scroll_offset(210);

    let geometry = WorkspaceGeometry::new(&workspace).unwrap();
    let strip = geometry.strip.as_ref().unwrap();

    assert_eq!(
      strip.item_ids,
      windows.iter().map(CommonGetters::id).collect::<Vec<_>>()
    );

    for (index, window) in windows.iter().enumerate() {
      assert_eq!(strip.index_of(&window.id()), Some(index));
      assert_eq!(
        strip.item_rect(&window.id()).unwrap(),
        window.to_rect().unwrap()
      );
      assert_eq!(
        geometry.rect_of(&window.id()).unwrap(),
        window.to_rect().unwrap()
      );
    }
  }

  #[test]
  fn snapshot_covers_containers_of_prepared_workspaces_only() {
    let (workspace, windows) = mock_scrolling_workspace(
      TilingDirection::Horizontal,
      2,
      0.5,
      &GapsConfig::default(),
      ScrollConfig::default(),
    );

    let mut geometry = GeometrySnapshot::new();
    geometry.prepare(&workspace).unwrap();

    assert!(geometry.rect_of(&windows[0].clone().into()).is_some());

    let other = TilingWindow::mock().call();
    assert!(geometry.rect_of(&other.into()).is_none());
  }

  #[test]
  fn preparing_a_workspace_twice_reuses_its_geometry() {
    let (workspace, _) = mock_nested_workspace();
    let mut snapshot = GeometrySnapshot::new();

    snapshot.prepare(&workspace).unwrap();
    let first =
      std::ptr::from_ref(snapshot.workspace_geometry(&workspace).unwrap());

    snapshot.prepare(&workspace).unwrap();
    let second =
      std::ptr::from_ref(snapshot.workspace_geometry(&workspace).unwrap());

    // A full redraw prepares every window's workspace: the second
    // preparation must not lay the workspace out again.
    assert_eq!(first, second);
  }
}
