#![cfg(target_os = "windows")]

use wm_platform::{recovery::reachable_frame, Rect};

#[test]
fn recovers_parked_windows_on_every_edge() {
  let area = Rect::from_xy(-1600, 20, 1600, 900);
  for (x, y) in [(-2200, 50), (64, 50), (-800, -500), (-800, 919)] {
    let frame = Rect::from_xy(x, y, 500, 400);
    let target = reachable_frame(&frame, &area).unwrap();
    assert_eq!(target.intersection_area(&area), 500 * 400);
    assert_eq!(reachable_frame(&target, &area), None);
  }
}

#[test]
fn preserves_usable_frames_and_handles_small_displays() {
  let area = Rect::from_xy(0, 0, 800, 600);
  let visible = Rect::from_xy(-50, -8, 500, 400);
  assert_eq!(reachable_frame(&visible, &area), None);
  let large = Rect::from_xy(3000, 0, 1920, 1080);
  assert_eq!(reachable_frame(&large, &area), Some(area));
  assert_eq!(reachable_frame(&large, &Rect::from_xy(0, 0, 0, 0)), None);
}
