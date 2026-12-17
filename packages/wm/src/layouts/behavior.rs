//! The contract that every workspace layout implements.

use wm_common::{
  LayoutSwitchBehavior, TilingDirection, WindowState, WorkspaceConfig,
  WorkspaceLayout,
};
use wm_platform::{Direction, Rect};

use super::{tiling, InsertionPlan, WindowPlacement, WorkspaceGeometry};
use crate::{
  models::{
    Container, DirectionContainer, TilingContainer, TilingWindow,
    WindowContainer, Workspace,
  },
  user_config::UserConfig,
  wm_state::WmState,
};

/// Where a tiling container that gets attached to a parent comes from.
///
/// Layouts that size their direct children independently (e.g. as a
/// fraction of the viewport) give a new window a default size, but keep
/// the size of a container that already was part of the tree.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ChildOrigin {
  /// A window that was just created, and has no meaningful size yet.
  NewWindow,

  /// A container that already existed (e.g. one that is moved within the
  /// tree, or a freshly created split container).
  Existing,
}

/// Rule for resizing a container that is a direct child of a direction
/// container.
///
/// Some layouts resize their direct children directly (e.g. strip items
/// are resized along the scroll axis), instead of going through the
/// generic sibling-based resize logic.
pub enum DirectChildResize {
  /// Resize the container directly.
  Resize,

  /// Skip the resize entirely.
  Skip,

  /// No layout-specific rule; use the generic sibling-based logic.
  FallThrough,
}

/// How `flatten_child_split_containers` treats redundant split children
/// of a direction container.
pub enum SplitChildFlattening {
  /// Fold redundant split children into the parent (the default tiling
  /// behavior).
  Fold,

  /// Keep split children as first-class "columns": a column is only
  /// redundant when it contains a single window, and the parent's
  /// tiling direction is never inverted (which would flip the strip).
  PreserveColumns,

  /// Keep multi-child splits as they are (the binary tree is the
  /// structure of the BSP layout); only splits that have a single child
  /// are collapsed.
  PreserveBinarySplits,
}

/// The rules of a workspace layout.
///
/// Each layout implements this trait once, so all of its rules live in a
/// single place; `super::behavior_of` selects the implementation for a
/// [`WorkspaceLayout`] with an exhaustive `match`, so adding a layout does
/// not compile until it has an implementation.
///
/// The methods with a default implementation describe the share-based
/// behavior of the tiling layout, where children share the space of their
/// parent. A layout only overrides the rules in which it differs. The
/// methods without a default are the ones in which every layout has its
/// own rules.
pub(super) trait LayoutBehavior {
  /// Rect of a direct tiling child of `workspace` within the workspace's
  /// viewport (`parent_rect`).
  fn child_rect(
    &self,
    workspace: &Workspace,
    child: &TilingContainer,
    parent_rect: &Rect,
  ) -> anyhow::Result<Rect> {
    tiling::child_rect(child, workspace, parent_rect)
  }

  /// Sizes `child` after it was attached to `parent`.
  ///
  /// The default sizes the child to an even share of the space alongside
  /// its siblings.
  fn on_child_attached(
    &self,
    child: &TilingContainer,
    _parent: &Container,
    _origin: ChildOrigin,
  ) {
    tiling::size_attached_child(child);
  }

  /// Redistributes the space freed up by detaching `child` from `parent`.
  fn on_child_detached(
    &self,
    child: &TilingContainer,
    parent: &Container,
  ) {
    tiling::redistribute_freed_space(child, parent);
  }

  /// Extent (in pixels) that the tiling sizes of the direct children of
  /// `workspace` are a fraction of, when the layout sizes them relative to
  /// the workspace viewport. `None` for layouts that size children as
  /// shares of the space alongside their siblings.
  fn child_length_reference(
    &self,
    _workspace: &Workspace,
  ) -> anyhow::Result<Option<i32>> {
    Ok(None)
  }

  /// Resizes a tiling container so that its tiling size becomes
  /// `target_size`, distributing the freed up size amongst its siblings.
  fn resize_container(
    &self,
    container: &TilingContainer,
    target_size: f32,
  ) {
    tiling::resize_container(container, target_size);
  }

  /// Rule for resizing a direct child of `parent`.
  fn direct_child_resize(
    &self,
    _parent: &DirectionContainer,
    _is_width_resize: bool,
  ) -> DirectChildResize {
    DirectChildResize::FallThrough
  }

  /// How redundant split children of a direction container that is
  /// arranged by this layout are cleaned up.
  fn split_child_flattening(&self) -> SplitChildFlattening {
    SplitChildFlattening::Fold
  }

  /// Plans where to insert a new window next to `focused_container`,
  /// which is in `workspace`.
  ///
  /// Must not change the container tree; the plan is carried out when the
  /// window is attached (see [`InsertionPlan`]).
  fn insertion_target(
    &self,
    window_state: &WindowState,
    focused_container: &Container,
    workspace: &Workspace,
  ) -> anyhow::Result<InsertionPlan>;

  /// Inserts a window into `target_workspace` as part of moving it there.
  fn insert_window_into_workspace(
    &self,
    window: &WindowContainer,
    target_workspace: &Workspace,
    insertion_sibling: Option<WindowContainer>,
    state: &mut WmState,
  ) -> anyhow::Result<()>;

  /// Handles moving `window`, a direct child of `workspace`, in the given
  /// direction.
  ///
  /// `None` means that the layout uses the generic move behavior.
  fn move_child_in_direction(
    &self,
    _window: &TilingWindow,
    _workspace: &Workspace,
    _direction: &Direction,
    _state: &mut WmState,
  ) -> Option<anyhow::Result<()>> {
    None
  }

  /// Handles moving a window in the given direction when it has no
  /// ancestor that can contain the move.
  ///
  /// The default inverts the workspace's tiling direction to make room
  /// for the window.
  fn move_without_target_ancestor(
    &self,
    window: &TilingWindow,
    direction: &Direction,
    state: &mut WmState,
    config: &UserConfig,
  ) -> anyhow::Result<()> {
    tiling::invert_workspace_direction(window, direction, state, config)
  }

  /// Handles toggling the tiling direction of a direct child of `parent`.
  ///
  /// Returns the direction container whose direction changed, or `None`
  /// when the layout uses the generic direction toggle behavior.
  fn toggle_child_direction(
    &self,
    _parent: &DirectionContainer,
  ) -> Option<DirectionContainer> {
    None
  }

  /// Factor by which the tiling size of `container_to_move` is rescaled
  /// when it is moved into a workspace arranged by this layout.
  fn rescale_factor_for_move(
    &self,
    _container_to_move: &Container,
  ) -> f32 {
    1.
  }

  /// Whether the layout supports scrolling its children into and out of
  /// the viewport (e.g. via the `scroll` command).
  fn supports_scrolling(&self) -> bool {
    false
  }

  /// Whether hit tests must be limited to the workspace viewport, because
  /// the layout can place tiling windows outside of it.
  fn clips_children_to_viewport(&self) -> bool {
    false
  }

  /// Applies the layout's placement rules to the rect of a tiling window.
  ///
  /// `geometry` is the window's workspace geometry when the caller has a
  /// snapshot of it, so that layout-specific placement can reuse values
  /// like the virtual screen bounds.
  fn window_placement(
    &self,
    _window: &TilingWindow,
    rect: Rect,
    _geometry: Option<&WorkspaceGeometry>,
  ) -> anyhow::Result<WindowPlacement> {
    Ok(WindowPlacement::positioned(rect))
  }

  /// Tiling direction to initialize a newly activated workspace with.
  ///
  /// The default follows the orientation of the monitor.
  fn initial_tiling_direction(
    &self,
    _config: &WorkspaceConfig,
    monitor_rect: &Rect,
  ) -> TilingDirection {
    if monitor_rect.height() > monitor_rect.width() {
      TilingDirection::Vertical
    } else {
      TilingDirection::Horizontal
    }
  }

  /// Adjusts the state of `workspace` after its layout was switched to
  /// this layout (from `prev_layout`).
  ///
  /// The workspace's config already has the new layout. With
  /// [`LayoutSwitchBehavior::Reflow`], the existing children are
  /// rearranged into this layout.
  fn on_layout_activated(
    &self,
    workspace: &Workspace,
    prev_layout: WorkspaceLayout,
    behavior: LayoutSwitchBehavior,
    state: &WmState,
  ) -> anyhow::Result<()>;
}
