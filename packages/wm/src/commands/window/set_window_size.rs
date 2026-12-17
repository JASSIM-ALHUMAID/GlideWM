use anyhow::Context;
use wm_common::WindowState;
use wm_platform::{LengthValue, Rect};

use crate::{
  layouts,
  models::{Container, NonTilingWindow, TilingWindow, WindowContainer},
  traits::{
    CommonGetters, PositionGetters, TilingSizeGetters, WindowGetters,
  },
  wm_state::WmState,
};

/// Arbitrary defaults for minimum floating window dimensions.
const MIN_FLOATING_WIDTH: i32 = 250;
const MIN_FLOATING_HEIGHT: i32 = 140;

pub(super) enum SizeChange {
  To(LengthValue),
  By(LengthValue),
}

impl SizeChange {
  fn pixels(self, reference: i32, current: i32) -> i32 {
    match self {
      Self::To(length) => length.to_px(reference, None),
      Self::By(delta) => {
        current.saturating_add(delta.to_px(reference, None))
      }
    }
  }
}

pub fn set_window_size(
  window: &WindowContainer,
  target_width: Option<LengthValue>,
  target_height: Option<LengthValue>,
  state: &mut WmState,
) -> anyhow::Result<()> {
  apply_size(
    window,
    target_width.map(SizeChange::To),
    target_height.map(SizeChange::To),
    state,
  )
}

pub(super) fn apply_size(
  window: &WindowContainer,
  width: Option<SizeChange>,
  height: Option<SizeChange>,
  state: &mut WmState,
) -> anyhow::Result<()> {
  match window {
    WindowContainer::TilingWindow(tile) => {
      if let Some(change) = width {
        set_tiling_window_length(tile, change, true, state)?;
      }
      if let Some(change) = height {
        set_tiling_window_length(tile, change, false, state)?;
      }
    }
    WindowContainer::NonTilingWindow(window) => {
      if matches!(window.state(), WindowState::Floating(_)) {
        set_floating_window_size(window, width, height, state)?;
      }
    }
  }
  Ok(())
}

fn set_tiling_window_length(
  window: &TilingWindow,
  change: SizeChange,
  is_width_resize: bool,
  state: &mut WmState,
) -> anyhow::Result<()> {
  // When resizing a tiling window, the container to resize can actually be
  // an ancestor split container.
  let container_to_resize = window.container_to_resize(is_width_resize)?;

  if let Some(container_to_resize) = container_to_resize {
    let parent = container_to_resize.parent().context("No parent.")?;

    // The length that the target size is a fraction of. Layouts that size
    // their direct children relative to the workspace viewport (e.g. strip
    // items of a scrolling workspace) report a reference length; otherwise
    // the size is a share of the space available alongside siblings.
    let viewport_reference = match &parent {
      Container::Workspace(workspace) => {
        layouts::child_length_reference(workspace)?
      }
      _ => None,
    };

    let parent_length = if let Some(reference) = viewport_reference {
      reference
    } else {
      let (horizontal_gap, vertical_gap) =
        container_to_resize.inner_gaps()?;
      let siblings =
        i32::try_from(container_to_resize.tiling_siblings().count())?;
      let rect = parent.to_rect()?;
      let (extent, gap) = if is_width_resize {
        (rect.width(), horizontal_gap)
      } else {
        (rect.height(), vertical_gap)
      };
      extent.saturating_sub(gap.saturating_mul(siblings))
    };

    if parent_length <= 0 {
      return Ok(());
    }

    // Keep percentages in fractional space, including repeated small
    // steps. Pixel deltas use the same reference as absolute lengths.
    let tiling_size = match change {
      SizeChange::To(length) => length.to_percentage(parent_length),
      SizeChange::By(delta) => {
        container_to_resize.tiling_size()
          + delta.to_percentage(parent_length)
      }
    };

    // Skip the resize if the window is already at the target size.
    if (container_to_resize.tiling_size() - tiling_size).abs()
      > f32::EPSILON
    {
      layouts::resize_tiling_container(&container_to_resize, tiling_size);

      state
        .pending_sync
        .queue_containers_to_redraw(parent.tiling_children());

      if let Container::Workspace(workspace) = parent {
        if viewport_reference.is_some() {
          state.pending_sync.queue_workspace_to_rescroll(workspace);
        }
      }
    }
  }

  Ok(())
}

fn set_floating_window_size(
  window: &NonTilingWindow,
  target_width: Option<SizeChange>,
  target_height: Option<SizeChange>,
  state: &mut WmState,
) -> anyhow::Result<()> {
  let monitor = window.monitor().context("No monitor")?;
  let monitor_rect = monitor.to_rect()?;
  let window_rect = window.to_rect()?;

  // Prevent resize from making the window smaller than minimum dimensions.
  // Always allow the size to be increased, even if the window would still
  // be within minimum dimension values.
  let length_with_clamp =
    |target_length: Option<i32>, current_length, min_length| {
      target_length.map_or(current_length, |target_length| {
        if target_length >= current_length {
          target_length
        } else {
          target_length.max(min_length)
        }
      })
    };

  let target_width_px = target_width.map(|change| {
    change.pixels(monitor_rect.width(), window_rect.width())
  });

  let new_width = length_with_clamp(
    target_width_px,
    window_rect.width(),
    MIN_FLOATING_WIDTH,
  );

  let target_height_px = target_height.map(|change| {
    change.pixels(monitor_rect.height(), window_rect.height())
  });

  let new_height = length_with_clamp(
    target_height_px,
    window_rect.height(),
    MIN_FLOATING_HEIGHT,
  );

  window.set_floating_placement(Rect::from_xy(
    window.floating_placement().x(),
    window.floating_placement().y(),
    new_width,
    new_height,
  ));

  state.pending_sync.queue_container_to_redraw(window.clone());

  Ok(())
}

#[cfg(test)]
mod tests {
  use wm_common::{GapsConfig, ScrollConfig, TilingDirection};

  use super::*;
  use crate::{test_utils::mock_scrolling_workspace, wm_state::WmState};

  #[test]
  fn converts_px_to_viewport_fraction() {
    let (workspace, windows) = mock_scrolling_workspace(
      TilingDirection::Horizontal,
      2,
      0.5,
      &GapsConfig::default(),
      ScrollConfig::default(),
    );

    let mut state = WmState::mock();
    let viewport_extent =
      layouts::scrolling::viewport_extent(&workspace).unwrap();

    // Strip items are sized as a fraction of the viewport, so a pixel
    // length is converted using the viewport extent rather than the space
    // available alongside siblings.
    set_window_size(
      &windows[0].clone().into(),
      Some(LengthValue::from_px(viewport_extent / 4)),
      None,
      &mut state,
    )
    .unwrap();

    assert!((windows[0].tiling_size() - 0.25).abs() < 0.001);
    // The sibling is not resized.
    assert!((windows[1].tiling_size() - 0.5).abs() < f32::EPSILON);
  }

  #[test]
  fn ignores_cross_axis_resize_of_strip_item() {
    let (_workspace, windows) = mock_scrolling_workspace(
      TilingDirection::Horizontal,
      2,
      0.5,
      &GapsConfig::default(),
      ScrollConfig::default(),
    );

    let mut state = WmState::mock();

    set_window_size(
      &windows[0].clone().into(),
      None,
      Some(LengthValue::from_px(300)),
      &mut state,
    )
    .unwrap();

    // The window's size is unchanged, since strip items fill the viewport
    // cross-axis.
    assert!((windows[0].tiling_size() - 0.5).abs() < f32::EPSILON);
  }
}
