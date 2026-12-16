use std::collections::{HashMap, HashSet};

use anyhow::Context;
use uuid::Uuid;
#[cfg(target_os = "windows")]
use wm_common::WindowEffectConfig;
use wm_common::{
  CursorJumpTrigger, DisplayState, HideCorner, HideMethod, UniqueExt,
  WindowState, WmEvent,
};
#[cfg(target_os = "windows")]
use wm_platform::NativeWindowWindowsExt;
#[cfg(target_os = "windows")]
use wm_platform::{CornerStyle, OpacityValue};
use wm_platform::{Rect, WindowZOrder};

use crate::{
  animation::{Ownership, RedrawInput, WorkspaceSwitch},
  commands::workspace::update_scroll_position,
  layouts,
  models::{Container, WindowContainer},
  traits::{CommonGetters, PositionGetters, WindowGetters},
  user_config::UserConfig,
  wm_state::WmState,
};

/// Queues the windows whose animation was given up on to be redrawn, so
/// that their final state gets applied (see
/// `Animations::take_abandoned`).
///
/// Returns whether any window was queued.
pub fn queue_abandoned_redraws(state: &mut WmState) -> bool {
  let mut is_queued = false;

  for window_id in state.animations.take_abandoned() {
    let window = state
      .container_by_id(window_id)
      .and_then(|container| container.as_window_container().ok());

    if let Some(window) = window {
      state.pending_sync.queue_container_to_redraw(window);
      is_queued = true;
    }
  }

  is_queued
}

pub fn platform_sync(
  state: &mut WmState,
  config: &UserConfig,
) -> anyhow::Result<()> {
  // The deadline timer, IPC and worker updates also enter here.
  if state.is_paused {
    return Ok(());
  }

  let focused_container =
    state.focused_container().context("No focused container.")?;

  queue_abandoned_redraws(state);

  if state.pending_sync.needs_focus_update() {
    sync_focus(&focused_container, state)?;
  }

  // Update the scroll offset of the focused workspace (if it uses the
  // scrolling layout) prior to redrawing containers.
  update_scroll_position(&focused_container, state)?;

  // Detect switches of the displayed workspace before redrawing, so
  // that windows can be animated accordingly.
  let monitors = state.monitors();
  let switches = state.animations.detect_switches(&monitors, config);

  if !state.pending_sync.containers_to_redraw().is_empty()
    || !state.pending_sync.workspaces_to_reorder().is_empty()
  {
    redraw_containers(&focused_container, state, config, &switches)?;
  }

  if state.pending_sync.needs_cursor_jump()
    && config.value.general.cursor_jump.enabled
  {
    jump_cursor(focused_container.clone(), state, config)?;
  }

  if state.pending_sync.needs_focused_effect_update()
    || state.pending_sync.needs_all_effects_update()
  {
    // Keep reference to the previous window that had focus effects
    // applied.
    let prev_effects_window = state.prev_effects_window.clone();

    if let Ok(window) = focused_container.as_window_container() {
      apply_window_effects(&window, true, config);
      state.prev_effects_window = Some(window.clone());
    } else {
      state.prev_effects_window = None;
    }

    // Get windows that should have the unfocused border applied to them.
    // For the sake of performance, we only update the border of the
    // previously focused window. If the `reset_window_effects` flag is
    // passed, the unfocused border is applied to all unfocused windows.
    let unfocused_windows =
      if state.pending_sync.needs_all_effects_update() {
        state.windows()
      } else {
        prev_effects_window.into_iter().collect()
      }
      .into_iter()
      .filter(|window| window.id() != focused_container.id());

    for window in unfocused_windows {
      apply_window_effects(&window, false, config);
    }
  }

  state.pending_sync.clear();

  // The animation worker may have turned out to be dead during the pass.
  // The windows it was animating are redrawn in a second pass, which
  // can't fail the same way since animations are disabled by then.
  if queue_abandoned_redraws(state) {
    return platform_sync(state, config);
  }

  Ok(())
}

fn sync_focus(
  focused_container: &Container,
  state: &mut WmState,
) -> anyhow::Result<()> {
  let native_window = focused_container.as_window_container().ok();

  // Sets focus to the appropriate target:
  // - If the container is a window, focuses that window.
  // - If the container is a workspace, "resets" focus by focusing the
  //   desktop window.
  //
  // In either case, a `PlatformEvent::WindowFocused` event is subsequently
  // triggered.
  let result = if let Some(window) = native_window {
    tracing::info!("Setting focus to window: {window}");
    window.native().focus()
  } else {
    tracing::info!("Setting focus to the desktop window.");
    state.dispatcher.reset_focus()
  };

  if let Err(err) = result {
    tracing::warn!("Failed to set focus: {}", err);
  }

  state.emit_event(WmEvent::FocusChanged {
    focused_container: focused_container.to_dto()?,
  });

  Ok(())
}

/// Finds windows that should be brought to the top of their workspace's
/// z-order.
///
/// Windows are brought to front if they match the focused window's state
/// (floating/tiling) and any of these conditions are met:
///  * Focus has changed to a different window.
///  * Focused window's state has changed (e.g. tiling -> floating).
///  * Focused window has moved to a different workspace.
fn windows_to_bring_to_front(
  focused_container: &Container,
  state: &WmState,
) -> anyhow::Result<Vec<WindowContainer>> {
  let focused_workspace =
    focused_container.workspace().context("No workspace.")?;

  // Add focused workspace if there's been a focus change.
  let workspaces_to_reorder = state
    .pending_sync
    .workspaces_to_reorder()
    .iter()
    .chain(
      state
        .pending_sync
        .needs_focus_update()
        .then_some(&focused_workspace),
    )
    .unique_by(|workspace| workspace.id());

  // Bring forward windows that match the focused state. Only do this for
  // tiling/floating windows.
  let windows_to_bring_to_front = workspaces_to_reorder
    .flat_map(|workspace| {
      let focused_descendant = workspace
        .descendant_focus_order()
        .next()
        .and_then(|container| container.as_window_container().ok());

      match focused_descendant {
        Some(focused_descendant) => workspace
          .descendants()
          .filter_map(|descendant| descendant.as_window_container().ok())
          .filter(|window| {
            let is_floating_or_tiling = matches!(
              window.state(),
              WindowState::Floating(_) | WindowState::Tiling
            );

            is_floating_or_tiling
              && window.state().is_same_state(&focused_descendant.state())
          })
          .collect(),
        None => vec![],
      }
    })
    .collect::<Vec<_>>();

  Ok(windows_to_bring_to_front)
}

#[allow(clippy::too_many_lines)]
fn redraw_containers(
  focused_container: &Container,
  state: &mut WmState,
  config: &UserConfig,
  switches: &HashMap<Uuid, WorkspaceSwitch>,
) -> anyhow::Result<()> {
  let windows_to_redraw = state.windows_to_redraw();
  let windows_to_bring_to_front =
    windows_to_bring_to_front(focused_container, state)?;

  let windows_to_update = {
    let mut windows = windows_to_redraw
      .iter()
      .chain(&windows_to_bring_to_front)
      .unique_by(|window| window.id())
      .collect::<Vec<_>>();

    // Position of each container in the tree's focus order, so that the
    // sort below doesn't scan the focus order for every window.
    let focus_positions = state
      .root_container
      .descendant_focus_order()
      .enumerate()
      .map(|(position, container)| (container.id(), position))
      .collect::<HashMap<_, _>>();

    // Sort the windows to update by their focus order. The most recently
    // focused window will be updated first.
    // TODO: To reduce flicker, redraw windows that will be shown first,
    // then redraw the ones to be hidden last.
    windows
      .sort_by_key(|window| focus_positions.get(&window.id()).copied());

    windows
  };

  // Get monitors by their optimal hide corner. Only needed when hidden
  // windows are placed in a corner, since cloak/hide don't use the
  // corner.
  let hide_corners =
    if config.value.general.hide_method == HideMethod::PlaceInCorner {
      state
        .monitors_by_hide_corner()
        .into_iter()
        .map(|(monitor, hide_corner)| (monitor.id(), hide_corner))
        .collect::<HashMap<_, _>>()
    } else {
      HashMap::new()
    };

  // Focused descendant of each workspace that windows are brought to the
  // front in, resolved once instead of once per window.
  let mut focused_descendants = HashMap::new();

  let ids_to_redraw = windows_to_redraw
    .iter()
    .map(CommonGetters::id)
    .collect::<HashSet<_>>();

  let ids_to_bring_to_front = windows_to_bring_to_front
    .iter()
    .map(CommonGetters::id)
    .collect::<HashSet<_>>();

  // Reused by every placement of this pass, so each affected workspace is
  // laid out once instead of once per window. Scroll offsets are already
  // resolved at this point.
  let mut geometry = layouts::GeometrySnapshot::new();

  for window in windows_to_update.iter().rev() {
    let should_bring_to_front =
      ids_to_bring_to_front.contains(&window.id());
    let should_redraw = ids_to_redraw.contains(&window.id());

    let workspace =
      window.workspace().context("Window has no workspace.")?;

    let monitor = window.monitor().context("No monitor.")?;
    let hide_corner = hide_corners.get(&monitor.id()).copied();

    // Whether the window should be shown above all other windows.
    let z_order = match window.state() {
      WindowState::Floating(config) if config.shown_on_top => {
        WindowZOrder::TopMost
      }
      WindowState::Fullscreen(config) if config.shown_on_top => {
        WindowZOrder::TopMost
      }
      _ if should_bring_to_front => {
        let focused_descendant = focused_descendants
          .entry(workspace.id())
          .or_insert_with(|| {
            workspace
              .descendant_focus_order()
              .next()
              .and_then(|container| container.as_window_container().ok())
          })
          .clone();

        if let Some(focused_descendant) = focused_descendant {
          if window.id() == focused_descendant.id() {
            WindowZOrder::Normal
          } else {
            WindowZOrder::AfterWindow(focused_descendant.native().id())
          }
        } else {
          WindowZOrder::Normal
        }
      }
      _ => WindowZOrder::Normal,
    };

    // Set the z-order of the window.
    //
    // NOTE: macOS doesn't have a robust public API for setting the z-order
    // of a window. See `NativeWindow::raise` for more details.
    #[cfg(target_os = "windows")]
    if should_bring_to_front && !should_redraw {
      tracing::info!("Updating window z-order: {window}");

      if let Err(err) = window.native().set_z_order(&z_order) {
        tracing::warn!("Failed to set window z-order: {}", err);
      }
    }

    // Skip updating the window's position if it only required a z-order
    // change.
    if !should_redraw {
      continue;
    }

    // Compute the rect to position the window at. Tiling windows of a
    // scrolling workspace are clamped just beyond the viewport edge
    // when they are scrolled out of view.
    let placement = match layouts::window_placement(window, &mut geometry)
    {
      Ok(placement) => placement,
      Err(err) => {
        tracing::warn!("Failed to compute window placement: {}", err);
        continue;
      }
    };

    // Transition display state depending on whether window will be
    // shown or hidden. Scrolled-out windows are hidden by the scrolling
    // layout itself (unless they're parked), so they transition to
    // `Hiding` here; otherwise `handle_window_hidden` would treat the hide
    // as externally initiated and unmanage the window.
    let previous_display_state = window.display_state();

    window.set_display_state(transition_display_state(
      previous_display_state.clone(),
      workspace.is_displayed(),
      placement.is_hidden_by_layout(),
    ));

    let is_visible = matches!(
      window.display_state(),
      DisplayState::Showing | DisplayState::Shown
    ) && !placement.is_hidden_by_layout();

    // Animated windows are hidden while a thumbnail of them animates in
    // their place (see `crate::animation`). The animation decides when
    // they're shown or hidden, and windows that are still visible are
    // positioned once their thumbnail covers them.
    let ownership = state.animations.plan_redraw(
      window,
      &RedrawInput {
        placement: &placement,
        previous_display_state: &previous_display_state,
        is_visible,
        switches,
        z_order: &z_order,
        viewport: workspace.to_rect().ok(),
      },
      config,
    );

    tracing::debug!(
      "Window sync pass: {window} rect={:?} scrolled_out={} previous={:?} display={:?} ownership={ownership:?}",
      placement.rect,
      placement.is_scrolled_out,
      previous_display_state,
      window.display_state()
    );

    match ownership {
      Ownership::None => {
        if let Err(err) = reposition_window(
          window,
          &placement,
          hide_corner,
          &z_order,
          is_visible,
          config,
        ) {
          tracing::warn!("Failed to set window position: {}", err);
        }
      }
      Ownership::PositionOnly => {
        // Windows that can't be moved (e.g. elevated windows, when the WM
        // isn't allowed to move them) aren't animated, since they'd snap
        // back once the animation ends. Their final state is applied
        // right away instead.
        if let Err(err) =
          apply_window_frame(window, placement.window_rect(), &z_order)
        {
          tracing::warn!(
            "Failed to set animated window position: {}",
            err
          );
          state.animations.interrupt(window.id());

          if let Err(err) = reposition_window(
            window,
            &placement,
            hide_corner,
            &z_order,
            is_visible,
            config,
          ) {
            tracing::warn!("Failed to set window position: {}", err);
          }
        }
      }
      Ownership::Deferred => {}
    }

    // Whether the window is either transitioning to or from fullscreen.
    // TODO: This check can be improved since `prev_state` can be
    // fullscreen without it needing to be marked as not fullscreen.
    #[cfg(target_os = "windows")]
    {
      let is_transitioning_fullscreen =
        match (window.prev_state(), window.state()) {
          (Some(_), WindowState::Fullscreen(s)) if !s.maximized => true,
          (Some(WindowState::Fullscreen(_)), _) => true,
          _ => false,
        };

      if is_transitioning_fullscreen {
        if let Err(err) = window.native().mark_fullscreen(matches!(
          window.state(),
          WindowState::Fullscreen(_)
        )) {
          tracing::warn!("Failed to mark window as fullscreen: {}", err);
        }
      }
    }

    // Skip setting taskbar visibility if the window is hidden (has no
    // effect). Since cloaked windows are normally always visible in the
    // taskbar, we only need to set visibility if `show_all_in_taskbar` is
    // `false`.
    #[cfg(target_os = "windows")]
    if config.value.general.hide_method == HideMethod::Cloak
      && !config.value.general.show_all_in_taskbar
      && matches!(
        window.display_state(),
        DisplayState::Showing | DisplayState::Hiding
      )
    {
      if let Err(err) = window.native().set_taskbar_visibility(is_visible)
      {
        tracing::warn!("Failed to set taskbar visibility: {}", err);
      }
    }
  }

  Ok(())
}

/// Transition of a window's display state based on whether it will be
/// shown or hidden during the current sync.
///
/// Windows are hidden either because their workspace is not displayed or
/// because they are scrolled out of the viewport of a scrolling
/// workspace. In both cases the hide is initiated by the window manager,
/// so the state transitions through `Hiding`. This matters for
/// `handle_window_hidden`, which otherwise treats a hidden window as
/// externally hidden (e.g. hidden to the tray) and unmanages it.
fn transition_display_state(
  display_state: DisplayState,
  workspace_is_displayed: bool,
  is_scrolled_out: bool,
) -> DisplayState {
  match (display_state, workspace_is_displayed, is_scrolled_out) {
    // Window will be shown: start the showing transition.
    (DisplayState::Hidden | DisplayState::Hiding, true, false) => {
      DisplayState::Showing
    }
    // Window will be hidden: start the hiding transition.
    (DisplayState::Shown | DisplayState::Showing, _, true)
    | (DisplayState::Shown | DisplayState::Showing, false, _) => {
      DisplayState::Hiding
    }
    (display_state, _, _) => display_state,
  }
}

fn reposition_window(
  window: &WindowContainer,
  placement: &layouts::WindowPlacement,
  hide_corner: Option<HideCorner>,
  // LINT: `z_order` is only used on Windows.
  #[cfg_attr(not(target_os = "windows"), allow(unused_variables))]
  z_order: &WindowZOrder,
  is_visible: bool,
  config: &UserConfig,
) -> anyhow::Result<()> {
  const VISIBLE_SLIVER: i32 = 1;

  let rect = placement.window_rect().clone();

  // For `HideMethod::PlaceInCorner`, we need to reposition hidden windows
  // to the corner of the monitor.
  if config.value.general.hide_method == HideMethod::PlaceInCorner
    && !is_visible
  {
    let hide_corner =
      hide_corner.context("No hide corner for monitor.")?;

    let monitor_rect = window
      .monitor()
      .context("No monitor.")?
      .native_properties()
      .working_area;

    let frame = window.native_properties().frame;

    let position_y = monitor_rect.bottom - VISIBLE_SLIVER;
    let position_x = match hide_corner {
      HideCorner::BottomLeft => {
        monitor_rect.left + VISIBLE_SLIVER - frame.width()
      }
      HideCorner::BottomRight => monitor_rect.right - VISIBLE_SLIVER,
    };

    // Even though the window size is unchanged, `NativeWindow::set_frame`
    // is used instead of `NativeWindow::reposition` because the latter
    // resulted in occasional incorrect positionings on macOS.
    window.native().set_frame(&Rect::from_xy(
      position_x,
      position_y,
      frame.width(),
      frame.height(),
    ))?;

    return Ok(());
  }

  // Windows that are being dragged only follow the cursor's resize.
  if window.active_drag().is_some() {
    return apply_window_frame(window, &rect, z_order);
  }

  // Hide windows before moving them, and show windows after moving them.
  // Moves are applied asynchronously by the window's thread, so this
  // order keeps windows from flashing at their new position before
  // they're hidden (or at their old position before they're moved).
  #[cfg(target_os = "windows")]
  if !is_visible {
    set_window_visibility(window, false, config)?;
  }

  apply_window_frame(window, &rect, z_order)?;

  #[cfg(target_os = "windows")]
  if is_visible {
    set_window_visibility(window, true, config)?;
  }

  Ok(())
}

/// Moves and resizes a window to the given rect, and applies the
/// window's minimized/maximized state.
///
/// The window's visibility is left as-is.
pub fn apply_window_frame(
  window: &WindowContainer,
  rect: &Rect,
  // LINT: `z_order` is only used on Windows.
  #[cfg_attr(not(target_os = "windows"), allow(unused_variables))]
  z_order: &WindowZOrder,
) -> anyhow::Result<()> {
  if window.active_drag().is_some() {
    window.native().resize(rect.width(), rect.height())?;
    return Ok(());
  }

  #[cfg(target_os = "macos")]
  window.native().set_frame(rect)?;

  #[cfg(target_os = "windows")]
  {
    use wm_platform::{
      SWP_ASYNCWINDOWPOS, SWP_FRAMECHANGED, SWP_NOACTIVATE,
      SWP_NOCOPYBITS, SWP_NOSENDCHANGING, WS_MAXIMIZEBOX,
    };

    // Restore window if it's minimized/maximized and shouldn't be. This
    // is needed to be able to move and resize it.
    let should_restore = match &window.state() {
      // Need to restore window if transitioning from maximized
      // fullscreen to non-maximized fullscreen.
      WindowState::Fullscreen(fullscreen) => {
        !fullscreen.maximized && window.native().is_maximized()?
      }
      // No need to restore window if it'll be minimized. Transitioning
      // from maximized to minimized works without having to
      // restore.
      WindowState::Minimized => false,
      _ => {
        window.native().is_minimized()?
          || window.native().is_maximized()?
      }
    };

    if should_restore {
      // Restoring to position has the same effect as `ShowWindow` with
      // `SW_RESTORE`, but doesn't cause a flicker.
      window.native().restore(Some(rect))?;
    }

    let mut swp_flags = SWP_NOACTIVATE
      | SWP_NOCOPYBITS
      | SWP_NOSENDCHANGING
      | SWP_ASYNCWINDOWPOS;

    match &window.state() {
      WindowState::Minimized => {
        if !window.native().is_minimized()? {
          window.native().minimize()?;
        }
      }
      WindowState::Fullscreen(fullscreen)
        if fullscreen.maximized
          && window.native().has_window_style(WS_MAXIMIZEBOX) =>
      {
        if !window.native().is_maximized()? {
          window.native().maximize()?;
        }

        window.native().set_window_pos(z_order, rect, swp_flags)?;
      }
      _ => {
        swp_flags |= SWP_FRAMECHANGED;

        write_window_frame(window, || {
          Ok(window.native().set_window_pos(z_order, rect, swp_flags)?)
        })?;
      }
    }
  }

  Ok(())
}

/// Writes a window's frame, repeating the write once if the window has a
/// pending DPI correction.
///
/// When there's a mismatch between the DPI of the monitor and the window,
/// the window might be sized incorrectly after the first move. Setting the
/// position a second time resolves inconsistencies after the first move.
/// The correction is a one-time operation: the flag is cleared only after
/// the corrective write succeeded, so a failed correction is retained and
/// retried on the next redraw.
fn write_window_frame(
  window: &WindowContainer,
  mut write: impl FnMut() -> anyhow::Result<()>,
) -> anyhow::Result<()> {
  write()?;

  if window.has_pending_dpi_adjustment() {
    write()?;
    window.set_has_pending_dpi_adjustment(false);
  }

  Ok(())
}

/// Shows or hides a window based on the hide method.
#[cfg(target_os = "windows")]
fn set_window_visibility(
  window: &WindowContainer,
  is_visible: bool,
  config: &UserConfig,
) -> anyhow::Result<()> {
  if config.value.general.hide_method == HideMethod::Cloak {
    wm_platform::recovery::set_cloaked(&window.native(), !is_visible)?;
  } else {
    wm_platform::recovery::set_hidden(&window.native(), !is_visible)?;
  }

  Ok(())
}

fn jump_cursor(
  focused_container: Container,
  state: &WmState,
  config: &UserConfig,
) -> anyhow::Result<()> {
  let cursor_jump = &config.value.general.cursor_jump;

  let jump_target = match cursor_jump.trigger {
    CursorJumpTrigger::WindowFocus => Some(focused_container),
    CursorJumpTrigger::MonitorFocus => {
      let target_monitor =
        focused_container.monitor().context("No monitor.")?;

      let cursor_monitor = state
        .dispatcher
        .cursor_position()
        .ok()
        .and_then(|pos| state.monitor_at_point(&pos));

      // Jump to the target monitor if the cursor is not already on it.
      cursor_monitor
        .filter(|monitor| monitor.id() != target_monitor.id())
        .map(|_| target_monitor.into())
    }
  };

  if let Some(jump_target) = jump_target {
    let center = jump_target.to_rect()?.center_point();

    if let Err(err) = state.dispatcher.set_cursor_position(&center) {
      tracing::warn!("Failed to set cursor position: {}", err);
    }
  }

  Ok(())
}

fn apply_window_effects(
  // LINT: `window` is only used on Windows.
  #[cfg_attr(not(target_os = "windows"), allow(unused_variables))]
  window: &WindowContainer,
  is_focused: bool,
  config: &UserConfig,
) {
  let window_effects = &config.value.window_effects;

  // LINT: `effect_config` is only used on Windows.
  #[cfg_attr(not(target_os = "windows"), allow(unused_variables))]
  let effect_config = if is_focused {
    &window_effects.focused_window
  } else {
    &window_effects.other_windows
  };

  // Skip if both focused + non-focused window effects are disabled.
  #[cfg(target_os = "windows")]
  if window_effects.focused_window.border.enabled
    || window_effects.other_windows.border.enabled
  {
    apply_border_effect(window, effect_config);
  }

  #[cfg(target_os = "windows")]
  if window_effects.focused_window.hide_title_bar.enabled
    || window_effects.other_windows.hide_title_bar.enabled
  {
    apply_hide_title_bar_effect(window, effect_config);
  }

  #[cfg(target_os = "windows")]
  if window_effects.focused_window.corner_style.enabled
    || window_effects.other_windows.corner_style.enabled
  {
    apply_corner_effect(window, effect_config);
  }

  #[cfg(target_os = "windows")]
  if window_effects.focused_window.transparency.enabled
    || window_effects.other_windows.transparency.enabled
  {
    apply_transparency_effect(window, effect_config);
  }
}

#[cfg(target_os = "windows")]
fn apply_border_effect(
  window: &WindowContainer,
  effect_config: &WindowEffectConfig,
) {
  let border_color = if effect_config.border.enabled {
    Some(&effect_config.border.color)
  } else {
    None
  };

  _ = window.native().set_border_color(border_color);

  let native = window.native().clone();
  let border_color = border_color.cloned();

  // Re-apply border color after a short delay to better handle
  // windows that change it themselves.
  tokio::task::spawn(async move {
    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    _ = native.set_border_color(border_color.as_ref());
  });
}

#[cfg(target_os = "windows")]
fn apply_hide_title_bar_effect(
  window: &WindowContainer,
  effect_config: &WindowEffectConfig,
) {
  _ = window
    .native()
    .set_title_bar_visibility(!effect_config.hide_title_bar.enabled);
}

#[cfg(target_os = "windows")]
fn apply_corner_effect(
  window: &WindowContainer,
  effect_config: &WindowEffectConfig,
) {
  let corner_style = if effect_config.corner_style.enabled {
    &effect_config.corner_style.style
  } else {
    &CornerStyle::Default
  };

  _ = window.native().set_corner_style(corner_style);
}

#[cfg(target_os = "windows")]
fn apply_transparency_effect(
  window: &WindowContainer,
  effect_config: &WindowEffectConfig,
) {
  let transparency = if effect_config.transparency.enabled {
    &effect_config.transparency.opacity
  } else {
    // Reset the transparency to default.
    &OpacityValue::from_alpha(u8::MAX)
  };

  _ = window.native().set_transparency(transparency);
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn transitions_to_hiding_when_scrolled_out() {
    // Scrolled-out windows of a displayed workspace are hidden by the
    // scrolling layout; they must start a hiding transition so that
    // `handle_window_hidden` doesn't unmanage them.
    assert_eq!(
      transition_display_state(DisplayState::Shown, true, true),
      DisplayState::Hiding
    );
    assert_eq!(
      transition_display_state(DisplayState::Showing, true, true),
      DisplayState::Hiding
    );
  }

  #[test]
  fn keeps_hidden_windows_hidden_while_scrolled_out() {
    assert_eq!(
      transition_display_state(DisplayState::Hidden, true, true),
      DisplayState::Hidden
    );
    assert_eq!(
      transition_display_state(DisplayState::Hiding, true, true),
      DisplayState::Hiding
    );
  }

  #[test]
  fn transitions_to_showing_when_scrolled_back_in() {
    assert_eq!(
      transition_display_state(DisplayState::Hidden, true, false),
      DisplayState::Showing
    );
    assert_eq!(
      transition_display_state(DisplayState::Hiding, true, false),
      DisplayState::Showing
    );
  }

  #[test]
  fn keeps_shown_window_state_when_scrolled_in() {
    assert_eq!(
      transition_display_state(DisplayState::Shown, true, false),
      DisplayState::Shown
    );
  }

  #[test]
  fn hides_windows_of_non_displayed_workspaces() {
    assert_eq!(
      transition_display_state(DisplayState::Shown, false, false),
      DisplayState::Hiding
    );
    assert_eq!(
      transition_display_state(DisplayState::Showing, false, true),
      DisplayState::Hiding
    );
    assert_eq!(
      transition_display_state(DisplayState::Hidden, false, false),
      DisplayState::Hidden
    );
  }

  /// Creates a tiling window attached to a workspace of a monitor with
  /// the given DPI.
  #[cfg(target_os = "windows")]
  fn window_on_monitor(dpi: u32) -> WindowContainer {
    use crate::{
      commands::container::attach_container,
      models::{Monitor, TilingWindow, Workspace},
    };

    let workspace = Workspace::mock().call();
    let window = TilingWindow::mock().call();

    attach_container(
      &window.clone().into(),
      &workspace.clone().into(),
      None,
    )
    .unwrap();

    let _monitor =
      Monitor::mock().dpi(dpi).workspaces(vec![workspace]).call();

    window.into()
  }

  #[cfg(target_os = "windows")]
  #[test]
  fn dpi_correction_is_written_once_per_transition() {
    use wm_platform::test_utils::{
      start_recording_set_window_pos, take_recorded_set_window_pos,
    };

    // Repeat on a 100% and a 150% monitor.
    for dpi in [96, 144] {
      let window = window_on_monitor(dpi);
      let rect = Rect::from_xy(10, 20, 300, 200);

      // A DPI transition marks the window for a one-time correction.
      window.set_has_pending_dpi_adjustment(true);

      let mut writes_per_redraw = Vec::new();

      for _ in 0..3 {
        start_recording_set_window_pos();

        apply_window_frame(&window, &rect, &WindowZOrder::Normal).unwrap();

        let calls = take_recorded_set_window_pos();

        // Every write targets the requested final frame.
        assert!(calls.iter().all(|call| call.rect == rect));

        writes_per_redraw.push(calls.len());
      }

      // Only the first redraw needs the corrective second write.
      assert_eq!(writes_per_redraw, vec![2, 1, 1]);
      assert!(!window.has_pending_dpi_adjustment());
    }
  }

  #[cfg(target_os = "windows")]
  #[test]
  fn failed_dpi_correction_is_retried() {
    use wm_platform::test_utils::{
      fail_recorded_set_window_pos_call, start_recording_set_window_pos,
      take_recorded_set_window_pos,
    };

    let window = window_on_monitor(144);
    let rect = Rect::from_xy(10, 20, 300, 200);
    window.set_has_pending_dpi_adjustment(true);

    // The corrective (second) write fails: the flag is retained.
    start_recording_set_window_pos();
    fail_recorded_set_window_pos_call(2);

    assert!(
      apply_window_frame(&window, &rect, &WindowZOrder::Normal).is_err()
    );
    assert!(window.has_pending_dpi_adjustment());
    assert_eq!(take_recorded_set_window_pos().len(), 2);

    // The next redraw retries the correction and clears the flag.
    start_recording_set_window_pos();
    apply_window_frame(&window, &rect, &WindowZOrder::Normal).unwrap();
    assert!(!window.has_pending_dpi_adjustment());
    assert_eq!(take_recorded_set_window_pos().len(), 2);

    // Afterwards, a redraw writes once.
    start_recording_set_window_pos();
    apply_window_frame(&window, &rect, &WindowZOrder::Normal).unwrap();
    assert_eq!(take_recorded_set_window_pos().len(), 1);

    // A new DPI transition re-arms the correction.
    window.set_has_pending_dpi_adjustment(true);
    start_recording_set_window_pos();
    apply_window_frame(&window, &rect, &WindowZOrder::Normal).unwrap();
    assert_eq!(take_recorded_set_window_pos().len(), 2);
  }
}
