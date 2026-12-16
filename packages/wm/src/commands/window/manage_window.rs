use anyhow::Context;
use tracing::{info, warn};
use wm_common::{try_warn, WindowRuleEvent, WindowState, WmEvent};
use wm_platform::{NativeWindow, RectDelta};

use crate::{
  animation::is_cloaked_by_external_animation,
  commands::{
    container::{
      attach_new_window, detach_container, set_focused_descendant,
    },
    window::run_window_rules,
  },
  layouts::{self, InsertionPlan},
  models::{
    Container, Monitor, NativeWindowProperties, NonTilingWindow,
    TilingWindow, WindowContainer,
  },
  traits::{CommonGetters, PositionGetters, WindowGetters},
  user_config::UserConfig,
  wm_state::WmState,
};

pub fn manage_window(
  native_window: NativeWindow,
  target_parent: Option<Container>,
  state: &mut WmState,
  config: &mut UserConfig,
) -> anyhow::Result<()> {
  let Some(native_properties) =
    check_is_manageable(&native_window).unwrap_or(None)
  else {
    return Ok(());
  };

  // Create the window instance. This may fail if the window handle has
  // already been destroyed.
  let window = try_warn!(create_window(
    native_window,
    native_properties,
    target_parent,
    state,
    config
  ));

  // Set the newly added window as focus descendant. This means the window
  // rules will be run as if the window is focused.
  set_focused_descendant(&window.clone().into(), None);

  // Window might be detached if `ignore` command has been invoked.
  let updated_window = run_window_rules(
    window.clone(),
    &WindowRuleEvent::Manage,
    state,
    config,
  )?;

  if let Some(window) = updated_window {
    // Leave windows alone if we cannot register them for recovery.
    #[cfg(target_os = "windows")]
    {
      let registration = wm_platform::recovery::track(&window.native());
      if let Err(err) = registration {
        warn!("Skipping window without recovery support: {err}");
        return super::ignore_window(window, state);
      }
    }

    info!("New window managed: {window}");

    // Mark the window so that it's animated when it's first shown. The
    // window is also cloaked here (if window open animations are
    // enabled), so that it can't flash in place before the slide parks
    // it off-screen.
    if !state.is_paused {
      state.animations.mark_pending_open(&window, config);
    }

    state.emit_event(WmEvent::WindowManaged {
      managed_window: window.to_dto()?,
    });

    // OS focus should be set to the newly added window in case it's not
    // already focused.
    state.pending_sync.queue_focus_change();

    // Normally, a `PlatformEvent::WindowFocused` event is what triggers
    // focus effects and workspace reordering to be applied. However, when
    // a window is first launched, this event can come before the
    // window is managed, and so we need to force an update here.
    state.pending_sync.queue_focused_effect_update();
    state.pending_sync.queue_workspace_to_reorder(
      window.workspace().context("No workspace.")?,
    );

    // Sibling containers need to be redrawn if the window is tiling.
    state.pending_sync.queue_container_to_redraw(
      if window.state() == WindowState::Tiling {
        window.parent().context("No parent.")?
      } else {
        window.into()
      },
    );
  }

  Ok(())
}

/// Checks if a window is manageable and retrieves its native properties.
///
/// Returns `Ok(Some(properties))` if the window is manageable and its
/// properties were retrieved successfully.
fn check_is_manageable(
  native_window: &NativeWindow,
) -> anyhow::Result<Option<NativeWindowProperties>> {
  // Windows that an external tool cloaked for its open animation are
  // managed right away, so that they're placed before they're revealed.
  if !native_window.is_visible()?
    && !is_cloaked_by_external_animation(native_window)
  {
    return Ok(None);
  }

  #[cfg(target_os = "macos")]
  {
    use wm_platform::NativeWindowExtMacOs;

    let is_standard_window = native_window.role()? == "AXWindow"
      && native_window.subrole()? == "AXStandardWindow";

    if !is_standard_window {
      return Ok(None);
    }
  }

  // Ensure window has a valid process name, title, etc.
  let native_properties = NativeWindowProperties::try_from(native_window)?;

  #[cfg(target_os = "windows")]
  {
    use wm_platform::{
      NativeWindowWindowsExt, WS_CAPTION, WS_CHILD, WS_EX_NOACTIVATE,
      WS_EX_TOOLWINDOW,
    };

    // TODO: Temporary fix for managing Flow Launcher until a force manage
    // command is added.
    let is_flow_launcher = native_properties.process_name
      == "Flow.Launcher"
      && native_properties.title == "Flow.Launcher";

    if !is_flow_launcher {
      // Ensure window is top-level (i.e. not a child window). Ignore
      // windows that cannot be focused or if they're unavailable in
      // task switcher (alt+tab menu).
      if native_window.has_window_style(WS_CHILD)
        || native_window
          .has_window_style_ex(WS_EX_NOACTIVATE | WS_EX_TOOLWINDOW)
      {
        return Ok(None);
      }

      // Some applications spawn top-level windows for menus that
      // should be ignored. This includes the autocomplete popup in
      // Notepad++ and title bar menu in Keepass. Although not
      // foolproof, these can typically be identified by having an
      // owner window and no title bar.
      if native_window.has_owner_window()
        && !native_window.has_window_style(WS_CAPTION)
      {
        return Ok(None);
      }
    }
  }

  Ok(Some(native_properties))
}

fn create_window(
  native_window: NativeWindow,
  native_properties: NativeWindowProperties,
  target_parent: Option<Container>,
  state: &mut WmState,
  config: &UserConfig,
) -> anyhow::Result<WindowContainer> {
  let nearest_monitor = state
    .nearest_monitor(&native_window)
    .context("No nearest monitor.")?;

  let nearest_workspace = nearest_monitor
    .displayed_workspace()
    .context("No nearest workspace.")?;

  let gaps_config = config.value.gaps.clone();
  let window_state =
    window_state_to_create(&native_properties, &nearest_monitor, config)?;

  // Attach the new window as the first child of the target parent (if
  // provided), otherwise, add as a sibling of the focused container. This
  // only plans the insertion: the container tree isn't changed until the
  // window is attached below, so that a failure in between leaves nothing
  // behind (e.g. an empty layout group).
  let insertion_plan = match target_parent {
    Some(parent) => InsertionPlan::Child { parent, index: 0 },
    None => layouts::insertion_target(&window_state, state)?,
  };

  let target_workspace = insertion_plan.workspace()?;

  let prefers_centered = config
    .value
    .window_behavior
    .state_defaults
    .floating
    .centered;

  // Calculate where window should be placed when floating is enabled. Use
  // the original width/height of the window and optionally position it in
  // the center of the workspace.
  let is_same_workspace = nearest_workspace.id() == target_workspace.id();
  let floating_placement = {
    let placement = if !is_same_workspace || prefers_centered {
      native_properties
        .frame
        .translate_to_center(&target_workspace.to_rect()?)
    } else {
      native_properties.frame.clone()
    };

    // Clamp the window size to be within the workspace's outer gaps. 10px
    // is arbitrary - helps differentiate from tiling windows.
    let max_workspace_rect = target_workspace.max_workspace_rect()?;
    placement.clamp_size(
      max_workspace_rect.width() - 10,
      max_workspace_rect.height() - 10,
    )
  };

  // Window has no border delta unless it's later changed via the
  // `adjust_borders` command.
  let border_delta = RectDelta::zero();

  let window_container: WindowContainer = match window_state {
    WindowState::Tiling => TilingWindow::new(
      None,
      native_window,
      native_properties,
      None,
      border_delta,
      floating_placement,
      false,
      gaps_config,
      Vec::new(),
      None,
    )
    .into(),
    _ => NonTilingWindow::new(
      None,
      native_window,
      native_properties,
      window_state,
      None,
      border_delta,
      None,
      floating_placement,
      !prefers_centered,
      Vec::new(),
      None,
    )
    .into(),
  };

  // Carrying out the plan creates the structure it needs (e.g. a layout
  // group), which is removed again if attaching the window fails. The
  // target parent's layout sizes the window (e.g. strip items of a
  // scrolling workspace get a fraction of the viewport per the
  // workspace's scroll config).
  insertion_plan.insert_with(|target_parent, target_index| {
    let container: Container = window_container.clone().into();

    attach_new_window(&container, target_parent, Some(target_index))?;

    // The OS might spawn the window on a different monitor to the target
    // parent, so adjustments might need to be made because of DPI.
    match nearest_monitor.has_dpi_difference(&container) {
      Ok(has_dpi_difference) => {
        if has_dpi_difference {
          window_container.set_has_pending_dpi_adjustment(true);
        }

        Ok(())
      }
      Err(err) => {
        // Don't leave a window behind that failed to be managed.
        if let Err(detach_err) = detach_container(container) {
          warn!("Failed to detach window: {detach_err:#}");
        }

        Err(err)
      }
    }
  })?;

  Ok(window_container)
}

/// Gets the initial state for a window based on its native state.
///
/// Note that maximized windows are initialized as tiling.
fn window_state_to_create(
  native_properties: &NativeWindowProperties,
  nearest_monitor: &Monitor,
  config: &UserConfig,
) -> anyhow::Result<WindowState> {
  if native_properties.is_minimized {
    return Ok(WindowState::Minimized);
  }

  let nearest_workspace = nearest_monitor
    .displayed_workspace()
    .context("No workspace.")?;

  // Only initialize as fullscreen if the window *exceeds* the workspace
  // bounds (due to the 1px inset).
  //
  // For example, with 0px outer gaps and a window that covers the entire
  // workspace, it would still not be initialized as fullscreen. The window
  // needs to be within the workspace's outer gaps by at least 1px on each
  // side.
  if !native_properties.is_maximized
    && native_properties
      .frame
      .inset(1)
      .contains_rect(&nearest_workspace.max_workspace_rect()?)
  {
    return Ok(WindowState::Fullscreen(
      config
        .value
        .window_behavior
        .state_defaults
        .fullscreen
        .clone(),
    ));
  }

  // Initialize windows that can't be resized as floating.
  if !native_properties.is_resizable {
    return Ok(WindowState::Floating(
      config.value.window_behavior.state_defaults.floating.clone(),
    ));
  }

  Ok(WindowState::default_from_config(&config.value))
}

#[cfg(test)]
mod tests {
  use wm_common::{
    ScrollConfig, ScrollInsertPosition, TilingDirection, WorkspaceLayout,
  };

  use super::*;
  use crate::{
    commands::container::attach_container,
    models::{TilingWindow, Workspace},
    traits::TilingSizeGetters,
    wm_state::WmState,
  };

  /// Creates a `WmState` with a displayed scrolling workspace containing
  /// two strip items. The window at `focused_index` is focused.
  fn mock_scrolling_state(
    insert_position: ScrollInsertPosition,
    focused_index: usize,
  ) -> (WmState, Workspace, Vec<TilingWindow>) {
    let workspace = Workspace::mock()
      .tiling_direction(TilingDirection::Horizontal)
      .layout(WorkspaceLayout::Scrolling)
      .scroll(ScrollConfig {
        insert_position,
        ..ScrollConfig::default()
      })
      .call();

    let windows = (0..2)
      .map(|_| TilingWindow::mock().call())
      .collect::<Vec<_>>();

    for window in &windows {
      attach_container(
        &window.clone().into(),
        &workspace.clone().into(),
        None,
      )
      .unwrap();
      window.set_tiling_size(0.5);
    }

    let monitor =
      Monitor::mock().workspaces(vec![workspace.clone()]).call();

    let state = WmState::mock();
    attach_container(
      &monitor.clone().into(),
      &state.root_container.clone().into(),
      None,
    )
    .unwrap();

    set_focused_descendant(&windows[focused_index].clone().into(), None);

    (state, workspace, windows)
  }

  #[test]
  fn inserts_after_focused_strip_item() {
    let (state, workspace, _windows) =
      mock_scrolling_state(ScrollInsertPosition::AfterFocused, 0);

    let (parent, index) =
      layouts::insertion_target(&WindowState::Tiling, &state)
        .unwrap()
        .materialized();

    // The window is inserted directly after the strip item containing the
    // focused window.
    assert_eq!(parent.id(), workspace.id());
    assert_eq!(index, 1);
  }

  #[test]
  fn inserts_before_focused_strip_item() {
    let (state, workspace, _windows) =
      mock_scrolling_state(ScrollInsertPosition::BeforeFocused, 1);

    let (parent, index) =
      layouts::insertion_target(&WindowState::Tiling, &state)
        .unwrap()
        .materialized();

    // The window is inserted directly before the strip item containing
    // the focused window.
    assert_eq!(parent.id(), workspace.id());
    assert_eq!(index, 1);
  }

  #[test]
  fn inserts_at_start_of_strip() {
    let (state, workspace, _windows) =
      mock_scrolling_state(ScrollInsertPosition::Start, 1);

    let (parent, index) =
      layouts::insertion_target(&WindowState::Tiling, &state)
        .unwrap()
        .materialized();

    // The window becomes the first strip item, regardless of focus.
    assert_eq!(parent.id(), workspace.id());
    assert_eq!(index, 0);
  }

  #[test]
  fn appends_to_end_of_strip() {
    let (state, workspace, _windows) =
      mock_scrolling_state(ScrollInsertPosition::End, 1);

    let (parent, index) =
      layouts::insertion_target(&WindowState::Tiling, &state)
        .unwrap()
        .materialized();

    assert_eq!(parent.id(), workspace.id());
    assert_eq!(index, workspace.child_count());
  }
}
