//! Utilities for testing.
//!
//! Available via the `test_utils` Cargo feature.
use std::sync::{atomic::AtomicBool, Arc};

use crate::platform_impl;
#[cfg(target_os = "macos")]
pub use crate::WindowId;
pub use crate::{Dispatcher, Display, NativeWindow};

#[cfg(target_os = "windows")]
mod recording {
  use std::cell::{Cell, RefCell};

  use crate::{Rect, WindowZOrder, SET_WINDOW_POS_FLAGS};

  /// A `set_window_pos` call recorded by the test backend.
  #[derive(Clone, Debug, PartialEq, Eq)]
  pub struct SetWindowPosCall {
    pub z_order: WindowZOrder,
    pub rect: Rect,
    pub flags: u32,
  }

  thread_local! {
    /// Calls recorded on this thread, when recording is active.
    static RECORDED_CALLS: RefCell<Option<Vec<SetWindowPosCall>>> =
      const { RefCell::new(None) };

    /// 1-based index of the recorded call that should fail, if any.
    static FAIL_ON_CALL: Cell<Option<usize>> = const { Cell::new(None) };

    /// Number of calls recorded since recording started.
    static CALL_COUNT: Cell<usize> = const { Cell::new(0) };
  }

  /// Starts recording `set_window_pos` calls on this thread.
  ///
  /// While recording is active, the calls are recorded instead of being
  /// applied, so tests can inspect the call sequence without a real
  /// window.
  pub fn start_recording_set_window_pos() {
    RECORDED_CALLS.with(|calls| *calls.borrow_mut() = Some(Vec::new()));
    FAIL_ON_CALL.with(|fail| fail.set(None));
    CALL_COUNT.with(|count| count.set(0));
  }

  /// Stops recording and returns the calls recorded on this thread.
  #[must_use]
  pub fn take_recorded_set_window_pos() -> Vec<SetWindowPosCall> {
    RECORDED_CALLS
      .with(|calls| calls.borrow_mut().take().unwrap_or_default())
  }

  /// Makes the given 1-based recorded call fail, as if the native call had
  /// been rejected.
  ///
  /// The failure is consumed by the call it applies to.
  pub fn fail_recorded_set_window_pos_call(call_number: usize) {
    FAIL_ON_CALL.with(|fail| fail.set(Some(call_number)));
  }

  /// Records a `set_window_pos` call if recording is active on this
  /// thread.
  ///
  /// Returns `None` if the call should be applied natively, and the
  /// recorded outcome otherwise.
  // The caller is compiled out under `cfg(test)`, so this is unused when
  // the crate's own test targets are built with the feature enabled.
  #[cfg_attr(test, allow(dead_code))]
  pub(crate) fn record_set_window_pos(
    z_order: &WindowZOrder,
    rect: &Rect,
    flags: SET_WINDOW_POS_FLAGS,
  ) -> Option<crate::Result<()>> {
    RECORDED_CALLS.with(|calls| {
      let mut calls = calls.borrow_mut();
      let calls = calls.as_mut()?;

      calls.push(SetWindowPosCall {
        z_order: z_order.clone(),
        rect: rect.clone(),
        flags: flags.0,
      });

      let call_number = CALL_COUNT.with(|count| {
        count.set(count.get() + 1);
        count.get()
      });

      let should_fail =
        FAIL_ON_CALL.with(|fail| fail.get() == Some(call_number));

      if should_fail {
        FAIL_ON_CALL.with(|fail| fail.set(None));
      }

      Some(if should_fail {
        Err(crate::Error::Platform(
          "Injected set_window_pos failure.".to_string(),
        ))
      } else {
        Ok(())
      })
    })
  }
}

// Only the library's hook uses this; see `record_set_window_pos`.
#[cfg(target_os = "windows")]
#[cfg_attr(test, allow(unused_imports))]
pub(crate) use recording::record_set_window_pos;
#[cfg(target_os = "windows")]
pub use recording::{
  fail_recorded_set_window_pos_call, start_recording_set_window_pos,
  take_recorded_set_window_pos, SetWindowPosCall,
};

impl Dispatcher {
  /// Creates a mock `Dispatcher` for use in tests.
  ///
  /// Calling any methods on the mock is undefined behavior and may panic.
  #[must_use]
  pub fn mock() -> Self {
    Self::new(None, Arc::new(AtomicBool::new(false)))
  }
}

impl NativeWindow {
  /// Creates a mock `NativeWindow` for use in tests.
  ///
  /// Calling any methods on the mock is undefined behavior and may panic.
  #[must_use]
  pub fn mock() -> Self {
    #[cfg(target_os = "windows")]
    {
      platform_impl::NativeWindow::new(0).into()
    }
    #[cfg(target_os = "macos")]
    {
      #[allow(invalid_value)]
      platform_impl::NativeWindow::new(
        WindowId(0),
        unsafe { std::mem::zeroed() },
        unsafe { std::mem::zeroed() },
      )
      .into()
    }
  }
}

impl Display {
  /// Creates a mock `Display` for use in tests.
  ///
  /// Calling any methods on the mock is undefined behavior and may panic.
  #[must_use]
  pub fn mock() -> Self {
    Self {
      #[cfg(target_os = "windows")]
      inner: platform_impl::Display::new(0),
      #[cfg(target_os = "macos")]
      #[allow(invalid_value)]
      inner: unsafe { std::mem::zeroed() },
    }
  }
}
