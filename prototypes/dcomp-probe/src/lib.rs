//! Shared building blocks for the DirectComposition probe and its source
//! helper process: window classes, the painted fixture scene and the
//! easing curve used by GlideWM's workspace animations.

pub mod capture;
pub mod compose;
pub mod shell_view;

use windows::{
  core::w,
  Win32::{
    Foundation::{COLORREF, RECT},
    Graphics::Gdi::{
      CreateFontW, CreateSolidBrush, DeleteObject, FillRect, SelectObject,
      SetBkMode, SetTextColor, TextOutW, CLIP_DEFAULT_PRECIS, DEFAULT_CHARSET,
      DEFAULT_PITCH, DEFAULT_QUALITY, FF_DONTCARE, HDC, HGDIOBJ,
      OUT_DEFAULT_PRECIS, TRANSPARENT,
    },
    UI::WindowsAndMessaging::WM_APP,
  },
};

/// Window class of the helper-owned source windows.
pub const SOURCE_CLASS: windows::core::PCWSTR = w!("GlideWMProbeSource");

/// Window class of the probe-owned checkerboard backdrop.
pub const BACKDROP_CLASS: windows::core::PCWSTR = w!("GlideWMProbeBackdrop");

/// Window class of the probe-owned DirectComposition overlay.
pub const OVERLAY_CLASS: windows::core::PCWSTR = w!("GlideWMProbeOverlay");

/// Window class of the same-process layered child fixture.
pub const CHILD_CLASS: windows::core::PCWSTR = w!("GlideWMProbeChild");

/// Helper message: hide the source window (`ShowWindow(SW_HIDE)`).
pub const WM_PROBE_HIDE: u32 = WM_APP + 1;

/// Helper message: show the source window (`ShowWindow(SW_SHOWNOACTIVATE)`).
pub const WM_PROBE_SHOW: u32 = WM_APP + 2;

/// Helper message: destroy the source window and quit.
pub const WM_PROBE_QUIT: u32 = WM_APP + 3;

/// Timer used by source windows to advance their marker.
pub const SOURCE_TIMER_ID: usize = 1;

/// Interval of the marker change, in milliseconds.
pub const MARKER_INTERVAL_MS: u32 = 120;

/// Size of every source window's client area.
pub const SRC_W: i32 = 400;
pub const SRC_H: i32 = 300;

/// Static color patch, in client coordinates `(x, y, w, h)`.
pub const PATCH_RECT: (i32, i32, i32, i32) = (12, 12, 64, 64);

/// Marker block whose color follows the phase.
pub const MARKER_RECT: (i32, i32, i32, i32) = (88, 12, 64, 64);

/// Text line with the phase number.
pub const TEXT_RECT: (i32, i32, i32, i32) = (12, 92, 360, 40);

/// Corner marker.
pub const CORNER_RECT: (i32, i32, i32, i32) = (SRC_W - 36, SRC_H - 36, 24, 24);

/// RGB of the static patch.
pub const PATCH_RGB: (u8, u8, u8) = (214, 86, 40);

/// RGB of the window background.
pub const BG_RGB: (u8, u8, u8) = (40, 44, 52);

/// RGB of the window frame.
pub const FRAME_RGB: (u8, u8, u8) = (0, 200, 120);

/// Marker colors, indexed by phase.
pub const PHASE_RGB: [(u8, u8, u8); 4] = [
  (230, 40, 40),
  (40, 200, 80),
  (50, 90, 230),
  (240, 210, 40),
];

/// Light and dark checkerboard colors of the backdrop.
pub const CHECKER_LIGHT: (u8, u8, u8) = (232, 232, 232);
pub const CHECKER_DARK: (u8, u8, u8) = (54, 54, 54);

/// Size of one checkerboard square.
pub const CHECKER_SIZE: i32 = 24;

/// Converts an RGB triple into a `COLORREF` value.
#[must_use]
pub const fn colorref(rgb: (u8, u8, u8)) -> u32 {
  rgb.0 as u32 | (rgb.1 as u32) << 8 | (rgb.2 as u32) << 16
}

/// Marker color for a phase.
#[must_use]
pub const fn phase_rgb(phase: u32) -> (u8, u8, u8) {
  PHASE_RGB[phase as usize % PHASE_RGB.len()]
}

/// Paints the fixture scene into `hdc`.
///
/// The scene contains a static color patch, a phase marker, a text line
/// and a corner marker, all surrounded by a frame on a dark background.
///
/// # Safety
///
/// `hdc` must be a valid device context usable for drawing.
pub unsafe fn paint_scene(hdc: HDC, width: i32, height: i32, phase: u32) {
  let background = CreateSolidBrush(COLORREF(colorref(BG_RGB)));
  let full = RECT {
    left: 0,
    top: 0,
    right: width,
    bottom: height,
  };
  FillRect(hdc, &full, background);
  let _ = DeleteObject(HGDIOBJ(background.0));

  // Frame.
  let frame = CreateSolidBrush(COLORREF(colorref(FRAME_RGB)));
  let frame_rect = RECT {
    left: 0,
    top: 0,
    right: width,
    bottom: 3,
  };
  FillRect(hdc, &frame_rect, frame);
  let frame_bottom = RECT {
    left: 0,
    top: height - 3,
    right: width,
    bottom: height,
  };
  FillRect(hdc, &frame_bottom, frame);
  let frame_left = RECT {
    left: 0,
    top: 0,
    right: 3,
    bottom: height,
  };
  FillRect(hdc, &frame_left, frame);
  let frame_right = RECT {
    left: width - 3,
    top: 0,
    right: width,
    bottom: height,
  };
  FillRect(hdc, &frame_right, frame);
  let _ = DeleteObject(HGDIOBJ(frame.0));

  fill_rect_rgb(hdc, PATCH_RECT, PATCH_RGB);
  fill_rect_rgb(hdc, MARKER_RECT, phase_rgb(phase));
  fill_rect_rgb(hdc, CORNER_RECT, phase_rgb(phase + 2));

  // Fine text.
  let font = CreateFontW(
    18,
    0,
    0,
    0,
    400,
    0,
    0,
    0,
    DEFAULT_CHARSET.0.into(),
    OUT_DEFAULT_PRECIS.0.into(),
    CLIP_DEFAULT_PRECIS.0.into(),
    DEFAULT_QUALITY.0.into(),
    u32::from(DEFAULT_PITCH.0 | FF_DONTCARE.0),
    w!("Consolas"),
  );
  let old_font = SelectObject(hdc, HGDIOBJ(font.0));
  let _ = SetBkMode(hdc, TRANSPARENT);
  let _ = SetTextColor(hdc, COLORREF(colorref((235, 235, 235))));

  let text = format!("phase {phase:03} marker 0123456789");
  let wide: Vec<u16> = text.encode_utf16().collect();
  let (tx, ty, _, _) = TEXT_RECT;
  let _ = TextOutW(hdc, tx, ty, &wide);

  SelectObject(hdc, old_font);
  let _ = DeleteObject(HGDIOBJ(font.0));
}

/// Fills a rectangle with an RGB color.
///
/// # Safety
///
/// `hdc` must be a valid device context usable for drawing.
pub unsafe fn fill_rect_rgb(
  hdc: HDC,
  rect: (i32, i32, i32, i32),
  rgb: (u8, u8, u8),
) {
  let (x, y, w, h) = rect;
  let brush = CreateSolidBrush(COLORREF(colorref(rgb)));
  let r = RECT {
    left: x,
    top: y,
    right: x + w,
    bottom: y + h,
  };
  FillRect(hdc, &r, brush);
  let _ = DeleteObject(HGDIOBJ(brush.0));
}

/// Applies a rounded-rectangle alpha mask to a BGRA buffer.
///
/// The content keeps full alpha, the outer corners become fully
/// transparent and a narrow edge band is semi-transparent. This gives the
/// per-pixel-alpha fixture a real alpha profile instead of a uniform one.
pub fn apply_alpha_mask(bits: &mut [u32], width: u32, height: u32) {
  let radius = 28.0_f32;
  let edge = 5.0_f32;

  for y in 0..height {
    for x in 0..width {
      let fx = x as f32 + 0.5;
      let fy = y as f32 + 0.5;

      // Distance to the rounded-rectangle boundary.
      let cx = fx.clamp(radius, width as f32 - radius);
      let cy = fy.clamp(radius, height as f32 - radius);
      let dx = fx - cx;
      let dy = fy - cy;
      let distance = (dx * dx + dy * dy).sqrt();

      let alpha = if distance > radius {
        0.0
      } else if distance > radius - edge
        || fx < edge
        || fy < edge
        || fx > width as f32 - edge
        || fy > height as f32 - edge
      {
        128.0
      } else {
        255.0
      };

      let index = (y * width + x) as usize;
      if let Some(pixel) = bits.get_mut(index) {
        *pixel = (*pixel & 0x00FF_FFFF) | ((alpha as u32) << 24);
      }
    }
  }
}

/// A cubic bezier easing curve, mirroring GlideWM's `CubicBezier`.
#[derive(Clone, Copy, Debug)]
pub struct CubicBezier {
  x1: f64,
  y1: f64,
  x2: f64,
  y2: f64,
}

impl CubicBezier {
  /// Creates a curve from its two control points.
  #[must_use]
  pub const fn new(x1: f64, y1: f64, x2: f64, y2: f64) -> Self {
    Self { x1, y1, x2, y2 }
  }

  /// The curve GlideWM uses for workspace switch slides.
  #[must_use]
  pub const fn glide_default() -> Self {
    Self::new(0.22, 1.0, 0.36, 1.0)
  }

  /// Evaluates the curve at the given linear progress.
  #[must_use]
  pub fn ease(&self, progress: f64) -> f64 {
    if progress <= 0.0 {
      return 0.0;
    }
    if progress >= 1.0 {
      return 1.0;
    }
    self.sample_y(self.solve_t(progress))
  }

  /// Finds the parameter `t` at which `x(t)` equals `progress`.
  fn solve_t(&self, progress: f64) -> f64 {
    let mut t = progress;

    for _ in 0..8 {
      let error = self.sample_x(t) - progress;
      if error.abs() < 1e-7 {
        return t;
      }
      let derivative = self.sample_dx(t);
      if derivative.abs() < 1e-7 {
        break;
      }
      t -= error / derivative;
    }

    let mut low = 0.0;
    let mut high = 1.0;
    let mut t = progress.clamp(0.0, 1.0);

    for _ in 0..32 {
      let sampled = self.sample_x(t);
      if (sampled - progress).abs() < 1e-7 {
        return t;
      }
      if sampled < progress {
        low = t;
      } else {
        high = t;
      }
      t = f64::midpoint(low, high);
    }

    t
  }

  fn sample_x(&self, t: f64) -> f64 {
    cubic_bezier(0.0, self.x1, self.x2, 1.0, t)
  }

  fn sample_y(&self, t: f64) -> f64 {
    cubic_bezier(0.0, self.y1, self.y2, 1.0, t)
  }

  fn sample_dx(&self, t: f64) -> f64 {
    cubic_bezier_derivative(0.0, self.x1, self.x2, 1.0, t)
  }
}

/// Samples a one-dimensional cubic bezier.
fn cubic_bezier(p0: f64, p1: f64, p2: f64, p3: f64, t: f64) -> f64 {
  let u = 1.0 - t;
  u * u * u * p0 + 3.0 * u * u * t * p1 + 3.0 * u * t * t * p2 + t * t * t * p3
}

/// Samples the derivative of a one-dimensional cubic bezier.
fn cubic_bezier_derivative(
  p0: f64,
  p1: f64,
  p2: f64,
  p3: f64,
  t: f64,
) -> f64 {
  let u = 1.0 - t;
  3.0 * u * u * (p1 - p0) + 6.0 * u * t * (p2 - p1) + 3.0 * t * t * (p3 - p2)
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn bezier_endpoints_are_clamped() {
    let curve = CubicBezier::glide_default();
    assert_eq!(curve.ease(0.0), 0.0);
    assert_eq!(curve.ease(1.0), 1.0);
  }

  #[test]
  fn bezier_covers_most_distance_early() {
    let curve = CubicBezier::glide_default();
    let at_150ms = curve.ease(150.0 / 500.0);
    assert!(at_150ms > 0.8, "expected > 0.8, got {at_150ms}");
  }

  #[test]
  fn bezier_is_monotonic() {
    let curve = CubicBezier::glide_default();
    let mut previous = 0.0;
    for step in 0..=100 {
      let value = curve.ease(f64::from(step) / 100.0);
      assert!(value >= previous - 1e-9);
      previous = value;
    }
  }

  #[test]
  fn alpha_mask_makes_corners_transparent() {
    let width = 64_u32;
    let height = 64_u32;
    let mut bits = vec![0x00FF_FFFF_u32; (width * height) as usize];
    apply_alpha_mask(&mut bits, width, height);

    let alpha = |x: u32, y: u32| bits[(y * width + x) as usize] >> 24;

    assert_eq!(alpha(0, 0), 0, "corner must be transparent");
    assert_eq!(alpha(width / 2, height / 2), 255, "center must be opaque");
    assert_eq!(alpha(2, height / 2), 128, "edge band must be translucent");
  }
}
