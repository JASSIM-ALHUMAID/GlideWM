use wm_platform::LengthValue;

use super::set_window_size::{apply_size, SizeChange};
use crate::{models::WindowContainer, wm_state::WmState};

pub fn resize_window(
  window: &WindowContainer,
  width_delta: Option<LengthValue>,
  height_delta: Option<LengthValue>,
  state: &mut WmState,
) -> anyhow::Result<()> {
  apply_size(
    window,
    width_delta.map(SizeChange::By),
    height_delta.map(SizeChange::By),
    state,
  )
}

#[cfg(test)]
mod tests {
  use wm_common::{GapsConfig, ScrollConfig, TilingDirection};
  use wm_platform::LengthUnit;

  use super::*;
  use crate::{
    commands::window::set_window_size,
    layouts,
    models::{Monitor, SplitContainer, TilingWindow, Workspace},
    test_utils::mock_scrolling_workspace,
    traits::{PositionGetters, TilingSizeGetters},
  };

  fn two_percent() -> LengthValue {
    LengthValue {
      amount: 0.02,
      unit: LengthUnit::Percentage,
    }
  }

  #[test]
  fn a_long_strip_resizes_like_a_short_one() {
    for axis in [TilingDirection::Horizontal, TilingDirection::Vertical] {
      let gaps = GapsConfig {
        inner_gap: LengthValue::from_px(20),
        ..GapsConfig::default()
      };
      for count in [2, 11, 51] {
        let (workspace, windows) = mock_scrolling_workspace(
          axis,
          count,
          0.7,
          &gaps,
          ScrollConfig::default(),
        );
        let mut state = WmState::mock();
        let tile = windows[0].clone().into();
        let horizontal = axis == TilingDirection::Horizontal;
        let extent =
          layouts::scrolling::viewport_extent(&workspace).unwrap();
        let delta = |value| {
          if horizontal {
            (Some(value), None)
          } else {
            (None, Some(value))
          }
        };
        let (width, height) = delta(two_percent());
        resize_window(&tile, width, height, &mut state).unwrap();
        assert!((windows[0].tiling_size() - 0.72).abs() < 0.00001);
        assert!((windows[1].tiling_size() - 0.70).abs() < 0.00001);
        let (width, height) = delta(LengthValue::from_px(-100));
        resize_window(&tile, width, height, &mut state).unwrap();
        let relative = windows[0].tiling_size();
        let (width, height) = delta(LengthValue::from_px(100));
        set_window_size(&tile, width, height, &mut state).unwrap();
        assert!(
          (relative + windows[0].tiling_size() - 0.72).abs() < 0.00001
        );
        #[allow(clippy::cast_precision_loss)]
        let expected = 0.72 - 100.0 / extent as f32;
        assert!((relative - expected).abs() < 0.00001);
      }
    }
  }

  #[test]
  fn resizing_a_nested_window_uses_the_outer_splits_siblings() {
    let gaps = GapsConfig {
      inner_gap: LengthValue::from_px(20),
      ..GapsConfig::default()
    };
    let leaf = TilingWindow::mock().gaps_config(gaps.clone()).call();
    let group = SplitContainer::mock()
      .tiling_direction(TilingDirection::Vertical)
      .gaps_config(gaps.clone())
      .tiling_containers(vec![
        leaf.clone().into(),
        TilingWindow::mock().call().into(),
        TilingWindow::mock().call().into(),
      ])
      .call();
    let workspace = Workspace::mock()
      .gaps_config(gaps)
      .tiling_containers(vec![
        group.clone().into(),
        TilingWindow::mock().call().into(),
      ])
      .call();
    let _monitor = Monitor::mock().workspaces(vec![workspace]).call();
    let before = group.to_rect().unwrap().width();
    resize_window(
      &leaf.into(),
      Some(LengthValue::from_px(40)),
      None,
      &mut WmState::mock(),
    )
    .unwrap();
    assert_eq!(group.to_rect().unwrap().width(), before + 40);
  }
}
