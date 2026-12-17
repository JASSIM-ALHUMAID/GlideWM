use anyhow::Context;
use tracing::{info, warn};
use wm_common::{WindowState, WorkspaceLayout};

use crate::{
  commands::container::{move_container_within_tree, replace_container},
  layouts::{self, InsertionPlan},
  models::{Container, InsertionTarget, WindowContainer},
  traits::{CommonGetters, TilingSizeGetters, WindowGetters},
  user_config::UserConfig,
  wm_state::WmState,
};

/// Updates the state of a window.
///
/// Adds the window for redraw if there is a state change.
///
/// Returns the window after the state change.
pub fn update_window_state(
  window: WindowContainer,
  target_state: WindowState,
  state: &mut WmState,
  config: &UserConfig,
) -> anyhow::Result<WindowContainer> {
  if window.state() == target_state {
    return Ok(window);
  }

  info!("Updating window state: {:?}.", target_state);

  match target_state {
    WindowState::Tiling => set_tiling(&window, state, config),
    _ => set_non_tiling(window, target_state, state),
  }
}

/// Updates the state of a window to be `WindowState::Tiling`.
fn set_tiling(
  window: &WindowContainer,
  state: &mut WmState,
  config: &UserConfig,
) -> anyhow::Result<WindowContainer> {
  let window = window
    .as_non_tiling_window()
    .context("Invalid window state.")?
    .clone();

  let workspace =
    window.workspace().context("Window has no workspace.")?;

  // A saved slot must still belong to this workspace and use the same
  // sizing rules. A BSP split may have filled up since fullscreen began.
  let saved = window.insertion_target().filter(|slot| {
    let parent = &slot.target_parent;
    if parent.workspace().map(|ws| ws.id()) != Some(workspace.id())
      || layouts::layout_of_container(parent) != slot.layout
    {
      return false;
    }

    match (slot.layout, parent) {
      (WorkspaceLayout::Bsp, Container::Workspace(_)) => {
        parent.tiling_children().next().is_none()
      }
      (WorkspaceLayout::Bsp, Container::Split(_)) => {
        parent.tiling_children().count() < 2
      }
      _ => true,
    }
  });

  let plan = if let Some(slot) = &saved {
    InsertionPlan::Child {
      parent: slot.target_parent.clone(),
      index: slot.target_index,
    }
  } else {
    // Ask the destination layout before replacing the floating window.
    // Otherwise BSP can pick that very window as its own split sibling.
    layouts::insertion_target_for(
      &WindowState::Tiling,
      &window.clone().into(),
      &workspace,
    )?
  };

  let tiling_window = window.to_tiling(config.value.gaps.clone());
  let tile: Container = tiling_window.clone().into();

  plan.insert_with(|parent, index| {
    let source = window.parent().context("No parent.")?;
    let old_index = window.index();
    // A fresh plan counted the floating placeholder. Saved indices
    // already refer to the old tile's final slot.
    let index =
      if saved.is_none() && source == *parent && old_index < index {
        index - 1
      } else {
        index
      };

    replace_container(&tile, &source, old_index)?;
    move_container_within_tree(&tile, parent, index, state)
  })?;

  let parent = tile.parent().context("No tiling parent.")?;
  if let Some(slot) = saved {
    // Direct strip items use viewport fractions. Only shared splits
    // scale their sizes when the number of siblings changes.
    #[allow(clippy::cast_precision_loss)]
    let scale = if slot.layout == WorkspaceLayout::Scrolling {
      1.0
    } else {
      (slot.prev_sibling_count + 1) as f32
        / (tiling_window.tiling_siblings().count() + 1) as f32
    };
    layouts::resize_tiling_container(
      &tiling_window.clone().into(),
      slot.prev_tiling_size * scale,
    );
  } else if layouts::layout_of_container(&parent)
    == WorkspaceLayout::Scrolling
  {
    layouts::on_child_attached(
      &tiling_window.clone().into(),
      &parent,
      layouts::ChildOrigin::NewWindow,
    );
  }

  // A new group, or a restored strip item, may shift every later item.
  state
    .pending_sync
    .queue_containers_to_redraw(workspace.tiling_children())
    .queue_workspace_to_rescroll(workspace.clone())
    .queue_workspace_to_reorder(workspace);

  Ok(tiling_window.into())
}

/// Updates the state of a window to be either `WindowState::Floating`,
/// `WindowState::Fullscreen`, or `WindowState::Minimized`.
fn set_non_tiling(
  window: WindowContainer,
  target_state: WindowState,
  state: &mut WmState,
) -> anyhow::Result<WindowContainer> {
  // A window can only be updated to a minimized state if it is
  // natively minimized.
  // TODO: Consider doing the same for maximized and fullscreen states.
  if target_state == WindowState::Minimized
    && !window.native_properties().is_minimized
  {
    info!("No window state update. Minimizing window.");

    // TODO: Instead of doing the platform call directly here, instead add
    // a `queue_state_change` method to `PendingSync`.
    if let Err(err) = window.native().minimize() {
      warn!("Failed to minimize window: {}", err);
    }

    return Ok(window);
  }

  let workspace = window.workspace().context("No workspace.")?;

  match window {
    WindowContainer::NonTilingWindow(window) => {
      let current_state = window.state();

      // Update the window's previous state if the discriminant changes.
      // TODO: Move out handling of active drag. Can then simplify calls to
      // `set_active_drag` in `handle_window_moved_or_resized_end`.
      if !current_state.is_same_state(&target_state)
        && window.active_drag().is_none()
      {
        window.set_prev_state(current_state);
        state.pending_sync.queue_workspace_to_reorder(workspace);
      }

      window.set_state(target_state);
      state.pending_sync.queue_container_to_redraw(window.clone());

      Ok(window.into())
    }
    WindowContainer::TilingWindow(window) => {
      let parent = window.parent().context("No parent")?;

      let non_tiling_window = window.to_non_tiling(
        target_state.clone(),
        Some(InsertionTarget {
          target_parent: parent.clone(),
          layout: layouts::layout_of_container(&parent),
          target_index: window.index(),
          prev_tiling_size: window.tiling_size(),
          prev_sibling_count: window.tiling_siblings().count(),
        }),
      );

      // Non-tiling windows should always be direct children of the
      // workspace.
      if parent != workspace.clone().into() {
        move_container_within_tree(
          &window.clone().into(),
          &workspace.clone().into(),
          workspace.child_count(),
          state,
        )?;
      }

      replace_container(
        &non_tiling_window.clone().into(),
        &workspace.clone().into(),
        window.index(),
      )?;

      state
        .pending_sync
        .queue_container_to_redraw(non_tiling_window.clone())
        .queue_containers_to_redraw(workspace.tiling_children())
        .queue_workspace_to_rescroll(workspace.clone())
        .queue_workspace_to_reorder(workspace);

      Ok(non_tiling_window.into())
    }
  }
}

#[cfg(test)]
mod tests {
  use wm_common::{
    FullscreenStateConfig, GapsConfig, ScrollConfig, TilingDirection,
  };

  use super::*;
  use crate::{
    commands::{
      container::{
        attach_container, move_container_within_tree,
        set_focused_descendant,
      },
      workspace::update_scroll_position,
    },
    models::{
      Monitor, NonTilingWindow, SplitContainer, TilingWindow, Workspace,
    },
    test_utils::mock_scrolling_workspace,
  };

  /// Creates a displayed scrolling workspace with three strip items, each
  /// half of the viewport, and focuses the window at `focused_index`.
  fn setup(
    axis: TilingDirection,
    focused_index: usize,
  ) -> (WmState, Workspace, Vec<TilingWindow>) {
    let (workspace, windows) = mock_scrolling_workspace(
      axis,
      3,
      0.5,
      &GapsConfig::default(),
      ScrollConfig::default(),
    );

    let state = WmState::mock();
    let monitor = workspace.monitor().unwrap();
    attach_container(
      &monitor.into(),
      &state.root_container.clone().into(),
      None,
    )
    .unwrap();

    set_focused_descendant(&windows[focused_index].clone().into(), None);

    (state, workspace, windows)
  }

  /// Runs the scroll step of a platform sync and clears the pending sync,
  /// like `platform_sync` does.
  fn sync(focused_container: &Container, state: &mut WmState) {
    update_scroll_position(focused_container, state).unwrap();
    state.pending_sync.clear();
  }

  /// Fullscreens the window, syncs, and returns it to tiling. The strip
  /// shrinks while the window is fullscreen, which clamps the offset.
  fn fullscreen_and_exit(
    window: &TilingWindow,
    focused_container: &Container,
    state: &mut WmState,
  ) -> WindowContainer {
    let config = UserConfig::mock();

    let fullscreen = update_window_state(
      window.clone().into(),
      WindowState::Fullscreen(FullscreenStateConfig::default()),
      state,
      &config,
    )
    .unwrap();

    sync(focused_container, state);

    update_window_state(fullscreen, WindowState::Tiling, state, &config)
      .unwrap()
  }

  #[test]
  fn fullscreen_preserves_fraction_after_another_item_opens() {
    for axis in [TilingDirection::Horizontal, TilingDirection::Vertical] {
      let (mut state, workspace, windows) = setup(axis, 1);
      windows[1].set_tiling_size(0.7);
      let config = UserConfig::mock();
      let fullscreen = update_window_state(
        windows[1].clone().into(),
        WindowState::Fullscreen(FullscreenStateConfig::default()),
        &mut state,
        &config,
      )
      .unwrap();
      attach_container(
        &TilingWindow::mock().call().into(),
        &workspace.clone().into(),
        None,
      )
      .unwrap();
      let restored = update_window_state(
        fullscreen,
        WindowState::Tiling,
        &mut state,
        &config,
      )
      .unwrap();
      let tile = restored.as_tiling_container().unwrap();
      assert_eq!(tile.index(), 1);
      assert!((tile.tiling_size() - 0.7).abs() < f32::EPSILON);
      assert_eq!(workspace.tiling_children().count(), 4);
    }
  }

  #[test]
  fn floating_window_splits_a_leaf_in_native_and_retained_bsp() {
    for retained in [false, true] {
      let first = TilingWindow::mock().call();
      let second = TilingWindow::mock().call();
      let pair = SplitContainer::mock()
        .tiling_containers(vec![first.into(), second.into()])
        .call();
      let floating = NonTilingWindow::mock().call();
      let workspace = Workspace::mock()
        .layout(WorkspaceLayout::Bsp)
        .tiling_containers(vec![pair.clone().into()])
        .non_tiling_windows(vec![floating.clone()])
        .call();
      if retained {
        workspace.retain_strip();
        pair.set_layout_group(Some(WorkspaceLayout::Bsp));
      }
      let monitor =
        Monitor::mock().workspaces(vec![workspace.clone()]).call();
      let mut state = WmState::mock();
      attach_container(
        &monitor.into(),
        &state.root_container.clone().into(),
        None,
      )
      .unwrap();
      set_focused_descendant(&floating.clone().into(), None);
      let tile = update_window_state(
        floating.into(),
        WindowState::Tiling,
        &mut state,
        &UserConfig::mock(),
      )
      .unwrap();
      assert_eq!(workspace.tiling_children().count(), 1);
      assert_eq!(pair.child_count(), 2);
      let parent = tile.parent().unwrap();
      assert_ne!(parent.id(), pair.id());
      assert_eq!(parent.child_count(), 2);
      assert_eq!(state.windows().len(), 3);
      assert_eq!(state.focused_container().unwrap().id(), tile.id());
      assert_eq!(pair.is_layout_group(), retained);
    }
  }

  #[test]
  fn restores_scroll_position_after_fullscreen_exit() {
    for axis in [TilingDirection::Horizontal, TilingDirection::Vertical] {
      let (mut state, workspace, windows) = setup(axis, 2);

      workspace.set_scroll_offset(
        layouts::scrolling::max_scroll_offset(&workspace).unwrap(),
      );
      assert!(workspace.scroll_offset() > 0);

      let focused = windows[2].clone().into();
      let window = fullscreen_and_exit(&windows[2], &focused, &mut state);
      assert_eq!(workspace.scroll_offset(), 0);

      sync(&window.clone().into(), &mut state);

      assert!(window.is_tiling_window());
      assert!(workspace.scroll_offset() > 0);
      assert_eq!(
        workspace.scroll_offset(),
        layouts::scrolling::max_scroll_offset(&workspace).unwrap()
      );
    }
  }

  #[test]
  fn keeps_focused_window_in_view_when_other_window_exits_fullscreen() {
    for axis in [TilingDirection::Horizontal, TilingDirection::Vertical] {
      let (mut state, workspace, windows) = setup(axis, 0);
      let focused = windows[0].clone().into();

      // An unfocused window exits fullscreen on its own (e.g. a video
      // ending), which must not scroll the focused window out of view.
      fullscreen_and_exit(&windows[2], &focused, &mut state);
      sync(&focused, &mut state);

      assert_eq!(workspace.scroll_offset(), 0);
    }
  }

  #[test]
  fn rescrolls_to_final_position_of_retiled_window() {
    for axis in [TilingDirection::Horizontal, TilingDirection::Vertical] {
      let (mut state, workspace, windows) = setup(axis, 2);

      workspace.set_scroll_offset(
        layouts::scrolling::max_scroll_offset(&workspace).unwrap(),
      );

      let focused = windows[2].clone().into();
      let window = fullscreen_and_exit(&windows[2], &focused, &mut state);

      // Moved again before the sync, like a drag-drop onto the start of
      // the strip.
      move_container_within_tree(
        &window.clone().into(),
        &workspace.clone().into(),
        0,
        &state,
      )
      .unwrap();

      sync(&window.clone().into(), &mut state);

      assert_eq!(window.index(), 0);
      assert_eq!(workspace.scroll_offset(), 0);
    }
  }
}
