//! Screen capture and pixel sampling.
//!
//! Captures are taken with `BitBlt` from the screen device context. This
//! reads the DWM-composed desktop on an interactive SDR session, which is
//! exactly the layer the probe wants to verify.

use std::{
  fs::File,
  io::{self, Write},
  mem::size_of,
  path::Path,
  ptr::null_mut,
};

use windows::{
  Win32::{
    Foundation::RECT,
    Graphics::Gdi::{
      BitBlt, CreateCompatibleDC, CreateDIBSection, DeleteDC, DeleteObject,
      GetDC, ReleaseDC, SelectObject, BITMAPFILEHEADER, BITMAPINFO,
      BITMAPINFOHEADER, BI_RGB, DIB_RGB_COLORS, HGDIOBJ, SRCCOPY,
    },
  },
};

/// A captured rectangle of the screen, stored as top-down BGRA rows.
#[derive(Clone, Debug)]
pub struct Frame {
  /// Width in pixels.
  pub width: i32,
  /// Height in pixels.
  pub height: i32,
  /// Top-down BGRA pixels.
  pub bgra: Vec<u8>,
}

impl Frame {
  /// Returns the RGB value of one pixel.
  #[must_use]
  pub fn pixel(&self, x: i32, y: i32) -> Option<(u8, u8, u8)> {
    if x < 0 || y < 0 || x >= self.width || y >= self.height {
      return None;
    }
    let index = ((y * self.width + x) * 4) as usize;
    let pixel = self.bgra.get(index..index + 3)?;
    Some((pixel[2], pixel[1], pixel[0]))
  }

  /// Averages the RGB values of the pixels inside `rect`.
  ///
  /// The rectangle is clamped to the frame. Returns `None` if the
  /// intersection is empty.
  #[must_use]
  pub fn average(&self, rect: RECT) -> Option<(f64, f64, f64)> {
    let left = rect.left.max(0);
    let top = rect.top.max(0);
    let right = rect.right.min(self.width);
    let bottom = rect.bottom.min(self.height);
    if right <= left || bottom <= top {
      return None;
    }

    let mut sum = (0.0_f64, 0.0_f64, 0.0_f64);
    let mut count = 0.0_f64;
    for y in top..bottom {
      for x in left..right {
        if let Some((r, g, b)) = self.pixel(x, y) {
          sum.0 += f64::from(r);
          sum.1 += f64::from(g);
          sum.2 += f64::from(b);
          count += 1.0;
        }
      }
    }

    (count > 0.0).then(|| (sum.0 / count, sum.1 / count, sum.2 / count))
  }

  /// Averages a centered square of `size` pixels around `(x, y)`.
  #[must_use]
  pub fn average_around(
    &self,
    x: i32,
    y: i32,
    size: i32,
  ) -> Option<(f64, f64, f64)> {
    let half = size / 2;
    self.average(RECT {
      left: x - half,
      top: y - half,
      right: x + half,
      bottom: y + half,
    })
  }

  /// Writes the frame as a 32-bit BMP file.
  pub fn save_bmp(&self, path: &Path) -> io::Result<()> {
    let pixel_bytes = (self.width * self.height * 4) as usize;
    let header_size = size_of::<BITMAPFILEHEADER>() + size_of::<BITMAPINFOHEADER>();

    let mut file_header = [0_u8; size_of::<BITMAPFILEHEADER>()];
    // "BM", file size, reserved, offset of the pixel data.
    file_header[0] = b'B';
    file_header[1] = b'M';
    file_header[2..6].copy_from_slice(
      &(header_size + pixel_bytes).to_le_bytes()[..4],
    );
    file_header[10..14]
      .copy_from_slice(&(size_of::<BITMAPFILEHEADER>() as u32 + 40).to_le_bytes()[..4]);

    let mut info_header = [0_u8; size_of::<BITMAPINFOHEADER>()];
    info_header[0..4].copy_from_slice(&(40_u32).to_le_bytes());
    info_header[4..8].copy_from_slice(&self.width.to_le_bytes());
    info_header[8..12].copy_from_slice(&self.height.to_le_bytes());
    info_header[12..14].copy_from_slice(&1_u16.to_le_bytes());
    info_header[14..16].copy_from_slice(&32_u16.to_le_bytes());
    info_header[20..24].copy_from_slice(&(pixel_bytes as u32).to_le_bytes());

    let mut file = File::create(path)?;
    file.write_all(&file_header)?;
    file.write_all(&info_header)?;

    // BMP rows are bottom-up.
    let row_bytes = (self.width * 4) as usize;
    for row in (0..self.height).rev() {
      let start = row as usize * row_bytes;
      file.write_all(&self.bgra[start..start + row_bytes])?;
    }

    Ok(())
  }
}

/// Captures the given screen rectangle.
pub fn capture(rect: RECT) -> Result<Frame, String> {
  let width = rect.right - rect.left;
  let height = rect.bottom - rect.top;
  if width <= 0 || height <= 0 {
    return Err(format!("invalid capture rect: {width}x{height}"));
  }

  // SAFETY: All handles are created and released in this scope. The DIB
  // section outlives every read of its pixel pointer.
  unsafe {
    let screen = GetDC(None);
    if screen.0 == 0 {
      return Err("GetDC(screen) failed".to_string());
    }

    let memory = CreateCompatibleDC(screen);
    if memory.0 == 0 {
      ReleaseDC(None, screen);
      return Err("CreateCompatibleDC failed".to_string());
    }

    let info = BITMAPINFO {
      bmiHeader: BITMAPINFOHEADER {
        biSize: size_of::<BITMAPINFOHEADER>() as u32,
        biWidth: width,
        biHeight: -height,
        biPlanes: 1,
        biBitCount: 32,
        biCompression: BI_RGB.0,
        ..Default::default()
      },
      ..Default::default()
    };

    let mut bits: *mut core::ffi::c_void = null_mut();
    let dib = match CreateDIBSection(
      memory,
      &raw const info,
      DIB_RGB_COLORS,
      &raw mut bits,
      None,
      0,
    ) {
      Ok(bitmap) if !bits.is_null() => bitmap,
      _ => {
        let _ = DeleteDC(memory);
        ReleaseDC(None, screen);
        return Err("CreateDIBSection failed".to_string());
      }
    };

    let old = SelectObject(memory, HGDIOBJ(dib.0));
    let copied =
      BitBlt(memory, 0, 0, width, height, screen, rect.left, rect.top, SRCCOPY);

    let result = if copied.is_err() {
      Err("BitBlt failed".to_string())
    } else {
      let len = (width * height * 4) as usize;
      let slice = std::slice::from_raw_parts(bits.cast::<u8>(), len);
      Ok(Frame {
        width,
        height,
        bgra: slice.to_vec(),
      })
    };

    SelectObject(memory, old);
    let _ = DeleteObject(HGDIOBJ(dib.0));
    let _ = DeleteDC(memory);
    ReleaseDC(None, screen);

    result
  }
}
