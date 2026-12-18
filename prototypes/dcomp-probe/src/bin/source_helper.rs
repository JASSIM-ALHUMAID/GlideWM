//! Helper process that owns the source windows of the probe.
//!
//! The helper creates one or more fixture windows (uniform-alpha layered,
//! per-pixel-alpha layered or plain top-level), advances their marker on a
//! timer and reacts to the probe's control messages. It watches the probe
//! process and exits as soon as the probe is gone, so a crashed renderer
//! never leaves fixtures behind.

use std::{
  cell::Cell,
  ffi::c_void,
  mem::size_of,
  process,
  ptr::null,
  thread,
};

use dcomp_probe::{
  apply_alpha_mask, paint_scene, MARKER_INTERVAL_MS, SOURCE_CLASS,
  SOURCE_TIMER_ID, SRC_H, SRC_W, WM_PROBE_HIDE, WM_PROBE_QUIT, WM_PROBE_SHOW,
};
use windows::{
  core::PCWSTR,
  Win32::{
    Foundation::{BOOL, COLORREF, HWND, LPARAM, LRESULT, SIZE, WPARAM},
    Graphics::Gdi::{
      BeginPaint, CreateCompatibleDC, CreateDIBSection, DeleteDC, DeleteObject,
      EndPaint, GetDC, ReleaseDC, SelectObject, UpdateWindow, BITMAPINFO,
      BITMAPINFOHEADER, BI_RGB, BLENDFUNCTION, DIB_RGB_COLORS, HGDIOBJ,
      PAINTSTRUCT,
    },
    System::{
      LibraryLoader::GetModuleHandleW,
      Threading::{
        OpenProcess, WaitForSingleObject, INFINITE, PROCESS_SYNCHRONIZE,
      },
    },
    UI::WindowsAndMessaging::{
      CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW,
      GetMessageW, GetWindowLongPtrW, KillTimer, RegisterClassW,
      SetLayeredWindowAttributes, SetTimer, SetWindowLongPtrW, ShowWindow,
      TranslateMessage, UpdateLayeredWindow, GWLP_USERDATA, LWA_ALPHA, MSG,
      SW_HIDE, SW_SHOWNOACTIVATE, ULW_ALPHA, WM_DESTROY, WM_NCCREATE,
      WM_NCDESTROY, WM_PAINT, WM_TIMER, WNDCLASSW, WS_EX_LAYERED,
      WS_EX_NOACTIVATE, WS_EX_TOPMOST, WS_POPUP, WS_VISIBLE,
    },
  },
};

/// Kind of source fixture.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SourceKind {
  /// Layered top-level window with a uniform 70% alpha.
  Layered70,
  /// Layered top-level window with per-pixel alpha.
  PerPixel,
  /// Ordinary top-level window without any layered style.
  Plain,
}

/// Parsed command line of the helper.
struct Args {
  kind: SourceKind,
  x: i32,
  y: i32,
  width: i32,
  height: i32,
  count: u32,
  probe_pid: u32,
}

impl Args {
  /// Parses the helper command line, falling back to defaults.
  fn parse() -> Self {
    let mut args = Self {
      kind: SourceKind::Layered70,
      x: 160,
      y: 160,
      width: SRC_W,
      height: SRC_H,
      count: 1,
      probe_pid: 0,
    };

    let mut iter = std::env::args().skip(1);
    while let Some(flag) = iter.next() {
      let mut value = || iter.next().unwrap_or_default();
      match flag.as_str() {
        "--kind" => {
          args.kind = match value().as_str() {
            "per-pixel" => SourceKind::PerPixel,
            "plain" => SourceKind::Plain,
            _ => SourceKind::Layered70,
          };
        }
        "--x" => args.x = value().parse().unwrap_or(args.x),
        "--y" => args.y = value().parse().unwrap_or(args.y),
        "--w" => args.width = value().parse().unwrap_or(args.width),
        "--h" => args.height = value().parse().unwrap_or(args.height),
        "--count" => args.count = value().parse().unwrap_or(1),
        "--probe-pid" => args.probe_pid = value().parse().unwrap_or(0),
        _ => {}
      }
    }

    args
  }
}

/// Mutable state of one source window.
struct SourceState {
  kind: SourceKind,
  width: i32,
  height: i32,
  phase: Cell<u32>,
}

fn main() {
  let args = Args::parse();

  if args.probe_pid != 0 {
    watch_probe(args.probe_pid);
  }

  unsafe {
    let instance = GetModuleHandleW(None).expect("module handle");
    let class = WNDCLASSW {
      lpszClassName: SOURCE_CLASS,
      lpfnWndProc: Some(window_proc),
      hInstance: instance.into(),
      ..Default::default()
    };
    assert!(RegisterClassW(&raw const class) != 0, "register class");

    for index in 0..args.count.max(1) {
      let offset = index as i32 * (args.width + 16);
      let style_ex = match args.kind {
        SourceKind::Plain => WS_EX_TOPMOST | WS_EX_NOACTIVATE,
        SourceKind::Layered70 | SourceKind::PerPixel => {
          WS_EX_LAYERED | WS_EX_TOPMOST | WS_EX_NOACTIVATE
        }
      };

      let title = format!("probe-source-{index}");
      let wide: Vec<u16> =
        title.encode_utf16().chain(std::iter::once(0)).collect();

      let handle = CreateWindowExW(
        style_ex,
        SOURCE_CLASS,
        PCWSTR(wide.as_ptr()),
        WS_POPUP | WS_VISIBLE,
        args.x + offset,
        args.y,
        args.width,
        args.height,
        None,
        None,
        instance,
        None,
      );

      if handle.0 == 0 {
        eprintln!("failed to create source window {index}");
        continue;
      }

      let state = Box::new(SourceState {
        kind: args.kind,
        width: args.width,
        height: args.height,
        phase: Cell::new(0),
      });
      SetWindowLongPtrW(
        handle,
        GWLP_USERDATA,
        Box::into_raw(state) as isize,
      );

      if args.kind == SourceKind::Layered70 {
        let _ = SetLayeredWindowAttributes(handle, COLORREF(0), 178, LWA_ALPHA);
      }

      SetTimer(handle, SOURCE_TIMER_ID, MARKER_INTERVAL_MS, None);
      redraw(handle);
      let _ = ShowWindow(handle, SW_SHOWNOACTIVATE);
      let _ = UpdateWindow(handle);
    }

    let mut message = MSG::default();
    while GetMessageW(&raw mut message, None, 0, 0).as_bool() {
      let _ = TranslateMessage(&raw const message);
      DispatchMessageW(&raw const message);
    }
  }
}

/// Waits for the probe process and terminates the helper when it exits.
fn watch_probe(probe_pid: u32) {
  thread::spawn(move || unsafe {
    let process = match OpenProcess(PROCESS_SYNCHRONIZE, BOOL::from(false), probe_pid)
    {
      Ok(handle) => handle,
      Err(_) => process::exit(0),
    };
    let _ = WaitForSingleObject(process, INFINITE);
    process::exit(0);
  });
}

/// Paints the fixture content of a source window.
fn redraw(handle: HWND) {
  let state_ptr = unsafe { GetWindowLongPtrW(handle, GWLP_USERDATA) }
    as *const SourceState;
  if state_ptr.is_null() {
    return;
  }
  // SAFETY: The pointer was stored on the window and lives until
  // `WM_NCDESTROY`.
  let state = unsafe { &*state_ptr };
  let phase = state.phase.get();

  match state.kind {
    SourceKind::PerPixel => {
      draw_per_pixel(handle, state.width, state.height, phase);
    }
    SourceKind::Layered70 | SourceKind::Plain => unsafe {
      let hdc = GetDC(handle);
      paint_scene(hdc, state.width, state.height, phase);
      ReleaseDC(handle, hdc);
    },
  }
}

/// Paints the fixture and pushes it to a layered window as per-pixel alpha.
fn draw_per_pixel(handle: HWND, width: i32, height: i32, phase: u32) {
  unsafe {
    let screen_dc = match GetDC(None) {
      dc if dc.0 != 0 => dc,
      _ => return,
    };
    let memory_dc = CreateCompatibleDC(screen_dc);
    if memory_dc.0 == 0 {
      ReleaseDC(None, screen_dc);
      return;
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

    let mut bits: *mut c_void = null::<c_void>().cast_mut();
    let bitmap = match CreateDIBSection(
      memory_dc,
      &raw const info,
      DIB_RGB_COLORS,
      &raw mut bits,
      None,
      0,
    ) {
      Ok(bitmap) if !bits.is_null() => bitmap,
      _ => {
        let _ = DeleteDC(memory_dc);
        ReleaseDC(None, screen_dc);
        return;
      }
    };

    let old = SelectObject(memory_dc, HGDIOBJ(bitmap.0));
    paint_scene(memory_dc, width, height, phase);

    let len = (width * height) as usize;
    let pixels =
      std::slice::from_raw_parts_mut(bits.cast::<u32>(), len);
    apply_alpha_mask(pixels, width as u32, height as u32);

    let size = SIZE {
      cx: width,
      cy: height,
    };
    let origin = windows::Win32::Foundation::POINT { x: 0, y: 0 };
    let blend = BLENDFUNCTION {
      BlendOp: 0, // AC_SRC_OVER
      BlendFlags: 0,
      SourceConstantAlpha: 255,
      AlphaFormat: 1, // AC_SRC_ALPHA
    };
    let _ = UpdateLayeredWindow(
      handle,
      screen_dc,
      None,
      Some(&raw const size),
      memory_dc,
      Some(&raw const origin),
      COLORREF(0),
      Some(&raw const blend),
      ULW_ALPHA,
    );

    SelectObject(memory_dc, old);
    let _ = DeleteObject(HGDIOBJ(bitmap.0));
    let _ = DeleteDC(memory_dc);
    ReleaseDC(None, screen_dc);
  }
}

/// Window procedure of the source fixtures.
unsafe extern "system" fn window_proc(
  handle: HWND,
  message: u32,
  wparam: WPARAM,
  lparam: LPARAM,
) -> LRESULT {
  match message {
    WM_NCCREATE => LRESULT(1),
    WM_PAINT => {
      let mut paint = PAINTSTRUCT::default();
      let _ = BeginPaint(handle, &raw mut paint);
      redraw(handle);
      let _ = EndPaint(handle, &raw const paint);
      LRESULT(0)
    }
    WM_TIMER => {
      let state_ptr = GetWindowLongPtrW(handle, GWLP_USERDATA)
        as *const SourceState;
      if !state_ptr.is_null() {
        let state = &*state_ptr;
        state.phase.set(state.phase.get().wrapping_add(1));
      }
      redraw(handle);
      LRESULT(0)
    }
    WM_PROBE_HIDE => {
      let _ = ShowWindow(handle, SW_HIDE);
      LRESULT(0)
    }
    WM_PROBE_SHOW => {
      let _ = ShowWindow(handle, SW_SHOWNOACTIVATE);
      let _ = UpdateWindow(handle);
      redraw(handle);
      LRESULT(0)
    }
    WM_PROBE_QUIT => {
      let _ = DestroyWindow(handle);
      LRESULT(0)
    }
    WM_NCDESTROY => {
      let _ = KillTimer(handle, SOURCE_TIMER_ID);
      let state_ptr = GetWindowLongPtrW(handle, GWLP_USERDATA)
        as *mut SourceState;
      if !state_ptr.is_null() {
        SetWindowLongPtrW(handle, GWLP_USERDATA, 0);
        drop(Box::from_raw(state_ptr));
      }
      DefWindowProcW(handle, message, wparam, lparam)
    }
    WM_DESTROY => {
      windows::Win32::UI::WindowsAndMessaging::PostQuitMessage(0);
      LRESULT(0)
    }
    _ => DefWindowProcW(handle, message, wparam, lparam),
  }
}
