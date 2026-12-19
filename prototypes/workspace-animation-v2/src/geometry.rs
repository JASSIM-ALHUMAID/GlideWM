//! Geometry of a workspace slide and of host clipping.
//!
//! The slide math mirrors `packages/wm/src/animation/geometry.rs`: the
//! slide distance is the monitor width plus a margin, so a workspace is
//! fully off the monitor (including its shadow) at either end of the
//! animation. All coordinates are in virtual-screen space and may be
//! negative on a multi-monitor desktop.

use windows::Win32::Foundation::RECT;

/// Direction of a horizontal workspace slide in workspace order.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SlideDirection {
  /// The switch moved towards the end of the workspace order: the
  /// incoming workspace enters from the right and the outgoing one
  /// leaves to the left.
  Forward,

  /// The switch moved towards the start of the workspace order: the
  /// incoming workspace enters from the left and the outgoing one leaves
  /// to the right.
  Backward,
}

impl SlideDirection {
  /// The opposite direction.
  #[must_use]
  pub const fn opposite(self) -> Self {
    match self {
      Self::Forward => Self::Backward,
      Self::Backward => Self::Forward,
    }
  }
}

/// X offsets of the outgoing and incoming workspace hosts during a slide.
///
/// `progress` is the eased progress in `0.0..=1.0` (values outside the
/// range are clamped). At `0.0` the outgoing host sits at the monitor
/// origin and the incoming host is one slide distance away; at `1.0` the
/// roles are reversed. The distance is `monitor_width + margin` on each
/// side.
///
/// Returns `(out_x, in_x)` in virtual-screen coordinates.
#[must_use]
pub fn slide_offsets(
  monitor_origin_x: i32,
  monitor_width: i32,
  margin: i32,
  progress: f64,
  direction: SlideDirection,
) -> (i32, i32) {
  let distance = monitor_width.max(0).saturating_add(margin.max(0));

  #[allow(clippy::cast_possible_truncation)]
  let travelled =
    (f64::from(distance) * progress.clamp(0.0, 1.0)).round() as i32;

  match direction {
    SlideDirection::Forward => {
      let out_x = monitor_origin_x.saturating_sub(travelled);
      (out_x, out_x.saturating_add(distance))
    }
    SlideDirection::Backward => {
      let out_x = monitor_origin_x.saturating_add(travelled);
      (out_x, out_x.saturating_sub(distance))
    }
  }
}

/// Region of a host window that is visible inside `monitor`, in host-local
/// coordinates.
///
/// `host_world` is the host's rectangle in virtual-screen coordinates; the
/// returned rectangle is relative to the host's top-left corner, which is
/// what `DwmSetThumbnailProperties`/`SetWindowRgn` expect.
///
/// Returns `None` when the host and the monitor do not overlap.
#[must_use]
pub fn clip_host_region(host_world: RECT, monitor: RECT) -> Option<RECT> {
  let visible = RECT {
    left: host_world.left.max(monitor.left),
    top: host_world.top.max(monitor.top),
    right: host_world.right.min(monitor.right),
    bottom: host_world.bottom.min(monitor.bottom),
  };

  if visible.right <= visible.left || visible.bottom <= visible.top {
    return None;
  }

  // The visible rect is inside the host, so the differences cannot
  // overflow in practice; `saturating_sub` keeps pathological rectangles
  // well-defined instead of panicking.
  Some(RECT {
    left: visible.left.saturating_sub(host_world.left),
    top: visible.top.saturating_sub(host_world.top),
    right: visible.right.saturating_sub(host_world.left),
    bottom: visible.bottom.saturating_sub(host_world.top),
  })
}

#[cfg(test)]
mod tests {
  use super::*;

  fn rect(left: i32, top: i32, right: i32, bottom: i32) -> RECT {
    RECT {
      left,
      top,
      right,
      bottom,
    }
  }

  #[test]
  fn forward_slide_starts_and_ends_at_the_edges() {
    let (out_x, in_x) =
      slide_offsets(0, 1920, 64, 0.0, SlideDirection::Forward);
    assert_eq!((out_x, in_x), (0, 1984));

    let (out_x, in_x) =
      slide_offsets(0, 1920, 64, 1.0, SlideDirection::Forward);
    assert_eq!((out_x, in_x), (-1984, 0));
  }

  #[test]
  fn backward_slide_mirrors_the_forward_slide() {
    let (out_x, in_x) =
      slide_offsets(0, 1920, 64, 0.5, SlideDirection::Backward);
    assert_eq!((out_x, in_x), (992, -992));

    let (out_x, in_x) =
      slide_offsets(0, 1920, 64, 1.0, SlideDirection::Backward);
    assert_eq!((out_x, in_x), (1984, 0));
  }

  #[test]
  fn offsets_keep_the_distance_between_hosts() {
    for step in 0..=100 {
      let progress = f64::from(step) / 100.0;
      let (out_x, in_x) =
        slide_offsets(-1920, 1920, 64, progress, SlideDirection::Forward);
      assert_eq!(in_x - out_x, 1984);
    }
  }

  #[test]
  fn negative_monitor_origins_are_supported() {
    let (out_x, in_x) =
      slide_offsets(-1920, 1920, 64, 0.25, SlideDirection::Forward);
    let travelled = ((1920 + 64) as f64 * 0.25).round() as i32;
    assert_eq!(out_x, -1920 - travelled);
    assert_eq!(in_x, out_x + 1984);
  }

  #[test]
  fn progress_is_clamped() {
    assert_eq!(
      slide_offsets(100, 800, 64, -0.5, SlideDirection::Forward),
      slide_offsets(100, 800, 64, 0.0, SlideDirection::Forward)
    );
    assert_eq!(
      slide_offsets(100, 800, 64, 1.5, SlideDirection::Forward),
      slide_offsets(100, 800, 64, 1.0, SlideDirection::Forward)
    );
  }

  #[test]
  fn zero_margin_and_zero_width_still_move_by_width() {
    assert_eq!(
      slide_offsets(0, 0, 0, 0.5, SlideDirection::Forward),
      (0, 0)
    );
    assert_eq!(
      slide_offsets(0, 100, 0, 1.0, SlideDirection::Forward),
      (-100, 0)
    );
  }

  #[test]
  fn fully_visible_host_maps_to_its_whole_local_rect() {
    let host = rect(100, 50, 500, 350);
    let monitor = rect(0, 0, 1920, 1200);

    assert_eq!(
      clip_host_region(host, monitor),
      Some(rect(0, 0, 400, 300))
    );
  }

  #[test]
  fn partially_visible_host_is_clipped_in_local_coordinates() {
    let host = rect(-200, 100, 400, 500);
    let monitor = rect(0, 0, 1920, 1200);

    // 200 px of the host's left side are off the monitor.
    assert_eq!(
      clip_host_region(host, monitor),
      Some(rect(200, 0, 600, 400))
    );
  }

  #[test]
  fn negative_monitor_origin_clips_correctly() {
    let host = rect(-2100, 50, -1500, 450);
    let monitor = rect(-1920, 0, 0, 1200);

    assert_eq!(
      clip_host_region(host, monitor),
      Some(rect(180, 0, 600, 400))
    );
  }

  #[test]
  fn non_overlapping_host_has_no_region() {
    let host = rect(2000, 0, 2400, 400);
    let monitor = rect(0, 0, 1920, 1200);

    assert_eq!(clip_host_region(host, monitor), None);

    // Touching edges do not overlap.
    let host = rect(1920, 0, 2200, 400);
    assert_eq!(clip_host_region(host, monitor), None);
  }

  #[test]
  fn fully_clipped_host_has_no_region() {
    let host = rect(-500, -500, -100, -100);
    let monitor = rect(0, 0, 1920, 1200);

    assert_eq!(clip_host_region(host, monitor), None);
  }
}
