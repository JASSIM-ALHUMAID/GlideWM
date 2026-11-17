use anyhow::bail;

use crate::{
  layouts::{self, ChildOrigin},
  models::Container,
  traits::CommonGetters,
};

/// Inserts a child container at the specified index.
///
/// If the child is a tiling container, it is sized according to the
/// target parent's layout (see [`layouts::on_child_attached`]). The child
/// is treated as an existing container (see [`ChildOrigin::Existing`]);
/// use [`attach_new_window`] for a window that was just created.
pub fn attach_container(
  child: &Container,
  target_parent: &Container,
  target_index: Option<usize>,
) -> anyhow::Result<()> {
  attach_with_origin(
    child,
    target_parent,
    target_index,
    ChildOrigin::Existing,
  )
}

/// Inserts a newly created window at the specified index.
///
/// Like [`attach_container`], but the target parent's layout sizes the
/// window as a new window (see [`ChildOrigin::NewWindow`]), e.g. a strip
/// item of a scrolling workspace is sized per the workspace's scroll
/// config.
pub fn attach_new_window(
  window: &Container,
  target_parent: &Container,
  target_index: Option<usize>,
) -> anyhow::Result<()> {
  attach_with_origin(
    window,
    target_parent,
    target_index,
    ChildOrigin::NewWindow,
  )
}

/// Inserts a child container at the specified index, and sizes it per the
/// target parent's layout.
fn attach_with_origin(
  child: &Container,
  target_parent: &Container,
  target_index: Option<usize>,
  origin: ChildOrigin,
) -> anyhow::Result<()> {
  if !child.is_detached() {
    bail!("Cannot attach an already attached container.");
  }

  if let Some(target_index) = target_index {
    // Ensure target index is within the bounds of the parent's children.
    let target_index = target_index.clamp(0, target_parent.child_count());

    // Insert the child at the specified index.
    target_parent
      .borrow_children_mut()
      .insert(target_index, child.clone());
  } else {
    target_parent.borrow_children_mut().push_back(child.clone());
  }

  target_parent
    .borrow_child_focus_order_mut()
    .push_back(child.id());

  *child.borrow_parent_mut() = Some(target_parent.clone());

  // Size the child if it is a tiling container. Layouts that size their
  // direct children independently (e.g. strip items) give new windows a
  // default size, and leave the size of existing containers untouched.
  if let Ok(child) = child.as_tiling_container() {
    layouts::on_child_attached(&child, target_parent, origin);
  }

  Ok(())
}

#[cfg(test)]
mod tests {
  use wm_common::{
    GapsConfig, ScrollConfig, TilingDirection, ViewportFraction,
  };

  use super::*;
  use crate::{
    models::{TilingWindow, Workspace},
    test_utils::mock_scrolling_workspace,
    traits::TilingSizeGetters,
  };

  #[test]
  fn leaves_strip_item_sizes_untouched() {
    let (workspace, windows) = mock_scrolling_workspace(
      TilingDirection::Horizontal,
      2,
      0.5,
      &GapsConfig::default(),
      ScrollConfig::default(),
    );

    let new_window = TilingWindow::mock().call();

    attach_container(
      &new_window.clone().into(),
      &workspace.clone().into(),
      Some(1),
    )
    .unwrap();

    // Existing strip items keep their size, and an existing container
    // keeps its size.
    assert!((windows[0].tiling_size() - 0.5).abs() < f32::EPSILON);
    assert!((windows[1].tiling_size() - 0.5).abs() < f32::EPSILON);
    assert!((new_window.tiling_size() - 1.0).abs() < f32::EPSILON);

    // The window is inserted at the specified index.
    assert_eq!(workspace.children()[1].id(), new_window.id());
  }

  #[test]
  fn sizes_new_window_as_default_strip_item() {
    let scroll_config = ScrollConfig {
      window_width: ViewportFraction::constant(0.8),
      ..ScrollConfig::default()
    };

    let (workspace, windows) = mock_scrolling_workspace(
      TilingDirection::Horizontal,
      2,
      0.5,
      &GapsConfig::default(),
      scroll_config,
    );

    let new_window = TilingWindow::mock().call();

    attach_new_window(
      &new_window.clone().into(),
      &workspace.clone().into(),
      Some(1),
    )
    .unwrap();

    // The new window gets the workspace's default strip item size, and the
    // existing strip items keep their size.
    assert!((new_window.tiling_size() - 0.8).abs() < f32::EPSILON);
    assert!((windows[0].tiling_size() - 0.5).abs() < f32::EPSILON);
    assert!((windows[1].tiling_size() - 0.5).abs() < f32::EPSILON);
  }

  #[test]
  fn sizes_new_window_as_even_share_in_tiling_workspace() {
    let workspace = Workspace::mock().call();

    let first = TilingWindow::mock().call();
    attach_new_window(
      &first.clone().into(),
      &workspace.clone().into(),
      None,
    )
    .unwrap();

    let second = TilingWindow::mock().call();
    attach_new_window(
      &second.clone().into(),
      &workspace.clone().into(),
      None,
    )
    .unwrap();

    assert!((first.tiling_size() - 0.5).abs() < f32::EPSILON);
    assert!((second.tiling_size() - 0.5).abs() < f32::EPSILON);
  }

  #[test]
  fn redistributes_sizes_in_tiling_workspace() {
    let workspace = Workspace::mock().call();

    let first = TilingWindow::mock().call();
    attach_container(
      &first.clone().into(),
      &workspace.clone().into(),
      None,
    )
    .unwrap();

    let second = TilingWindow::mock().call();
    attach_container(
      &second.clone().into(),
      &workspace.clone().into(),
      None,
    )
    .unwrap();

    // The available space is shared between the two windows.
    assert!((first.tiling_size() - 0.5).abs() < f32::EPSILON);
    assert!((second.tiling_size() - 0.5).abs() < f32::EPSILON);
  }
}
