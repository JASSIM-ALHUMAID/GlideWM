use std::collections::HashSet;

use anyhow::Context;
use tracing::{info, warn};
use wm_common::{
  ConfigDocument, TilingDirection, WindowRuleEvent, WmEvent,
  WorkspaceConfig,
};
#[cfg(target_os = "windows")]
use wm_common::{HideMethod, ParsedConfig};
#[cfg(target_os = "windows")]
use wm_platform::NativeWindowWindowsExt;

use crate::{
  animation::Animations,
  commands::{window::run_window_rules, workspace::sort_workspaces},
  layouts::{self, ScrollAxisPolicy},
  models::{Monitor, TopLevel, Workspace},
  traits::{
    CommonGetters, PositionGetters, TilingDirectionGetters,
    TilingSizeGetters, WindowGetters,
  },
  user_config::UserConfig,
  wm::WindowManager,
  wm_state::WmState,
};

pub fn reload_config(
  state: &mut WmState,
  config: &mut UserConfig,
) -> anyhow::Result<()> {
  // Keep everything that applying a reload changes, so that a failure
  // restores the model as a whole instead of leaving it half-applied.
  let previous_config = config.clone();
  let previous_overrides = state.workspace_config_overrides_snapshot();
  let previous_binding_modes = state.binding_modes.clone();

  if let Err(err) = apply_reloaded_config(state, config) {
    *config = previous_config;
    state.restore_workspace_config_overrides(previous_overrides);
    state.binding_modes = previous_binding_modes;

    return Err(err.context("Failed to reload the config."));
  }

  info!("Config reloaded.");

  // Reload commands are user side effects: they run once the reload is
  // committed, and their failure doesn't undo it.
  WindowManager::run_commands(
    &config.value.general.config_reload_commands.clone(),
    state.focused_container().context("No focused container.")?,
    state,
    config,
  )
  .context("Config reloaded, but its reload commands failed.")?;

  Ok(())
}

/// Applies a reloaded config to the WM model.
///
/// Workspace updates are applied as one transaction: a failure leaves
/// every workspace, the runtime overrides and the binding modes as they
/// were (see [`reload_config`]). Platform side effects run only after the
/// model was updated, and their failures are reported without discarding
/// the new config.
fn apply_reloaded_config(
  state: &mut WmState,
  config: &mut UserConfig,
) -> anyhow::Result<()> {
  // Keep reference to old config for comparison.
  #[cfg(target_os = "windows")]
  let old_config = config.value.clone();

  // Re-evaluate user config file and set its values in state. A file that
  // doesn't parse leaves the previous config in place.
  config.reload()?;

  Animations::warn_if_unsupported(config);

  // Resolve the fallible parts of the event before changing anything.
  let config_path = config
    .path
    .to_str()
    .context("Invalid config path.")?
    .to_string();
  let config_document = ConfigDocument::from_config(&config.value)?;

  // Re-run window rules on all active windows.
  for window in state.windows() {
    window.set_done_window_rules(Vec::new());
    run_window_rules(window, &WindowRuleEvent::Manage, state, config)?;
  }

  // Workspace updates are applied as one transaction, so that a workspace
  // that fails leaves the previous ones unchanged.
  update_workspace_configs(state, config)?;

  update_container_gaps(state, config);

  // Clear active binding modes.
  state.binding_modes = Vec::new();

  // Redraw full container tree.
  state
    .pending_sync
    .queue_container_to_redraw(state.root_container.clone());

  // Emit the updated config.
  state.emit_event(WmEvent::UserConfigChanged {
    config_path,
    config_string: config.value_str.clone(),
    parsed_config: Box::new(config_document),
  });

  #[cfg(target_os = "windows")]
  apply_window_effects(&old_config, state, config);

  // Remove the old hide method before the next full redraw.
  #[cfg(target_os = "windows")]
  if old_config.general.hide_method != config.value.general.hide_method {
    for window in state.windows() {
      wm_platform::recovery::reveal(&window.native(), std::process::id());
    }
  }

  // Reconcile the taskbar entries that the previous hide method or
  // taskbar setting left in the opposite state.
  #[cfg(target_os = "windows")]
  {
    let old_general = &old_config.general;
    let general = &config.value.general;

    if old_general.hide_method != general.hide_method
      || old_general.show_all_in_taskbar != general.show_all_in_taskbar
    {
      // Cloaked windows are normally visible in the taskbar: an entry is
      // only hidden while the WM cloaks windows and isn't asked to show
      // all of them. Leaving that mode restores the entries.
      let is_visible = general.show_all_in_taskbar
        || general.hide_method != HideMethod::Cloak;

      for window in state.windows() {
        if let Err(err) =
          window.native().set_taskbar_visibility(is_visible)
        {
          warn!("Failed to reconcile taskbar visibility: {}", err);
        }
      }
    }
  }

  Ok(())
}

/// A workspace config change planned by a reload.
struct WorkspaceConfigUpdate {
  workspace: Workspace,
  monitor: Monitor,
  config: WorkspaceConfig,
}

/// State of a workspace that a config update changes.
///
/// Used to restore a workspace when a later one fails, so that a reload
/// applies to all workspaces or to none.
struct WorkspaceStateSnapshot {
  workspace: Workspace,
  config: WorkspaceConfig,
  top_level: TopLevel,
  tiling_direction: TilingDirection,
  scroll_offset: i32,
}

impl WorkspaceStateSnapshot {
  /// Captures the state of `workspace` before its config is replaced.
  fn of(workspace: &Workspace) -> Self {
    Self {
      workspace: workspace.clone(),
      config: workspace.config(),
      top_level: workspace.top_level(),
      tiling_direction: workspace.tiling_direction(),
      scroll_offset: workspace.scroll_offset(),
    }
  }

  /// Restores the captured state.
  fn restore(self) {
    self.workspace.set_config(self.config);
    self.workspace.restore_top_level(self.top_level);
    self.workspace.set_tiling_direction(self.tiling_direction);
    self.workspace.set_scroll_offset(self.scroll_offset);
  }
}

/// Updates configs of active workspaces.
///
/// Layout-specific state updates after a config change (e.g. applying
/// the scroll axis as the workspace's tiling direction, and normalizing
/// a workspace's state when the config switches it to the scrolling
/// layout) are applied via [`layouts::apply_workspace_config`], which
/// leaves a workspace with its previous config when the update fails.
///
/// The updates are one transaction: every workspace is planned and
/// validated first, and if applying one fails, the already updated
/// workspaces are restored.
pub(crate) fn update_workspace_configs(
  state: &mut WmState,
  config: &UserConfig,
) -> anyhow::Result<()> {
  let updates = plan_workspace_config_updates(state, config)?;

  apply_workspace_config_updates(&updates, state, config)
}

/// Plans the workspace config updates of a reload.
///
/// Resolves the target config of every workspace and validates the changes
/// that need the workspace's bounds, so that a bad workspace fails before
/// any workspace is changed.
fn plan_workspace_config_updates(
  state: &WmState,
  config: &UserConfig,
) -> anyhow::Result<Vec<WorkspaceConfigUpdate>> {
  let workspaces = state.workspaces();
  let mut updates = Vec::new();

  // Reserve all original slots first. Several removed workspaces must
  // never claim the same fallback or another workspace's original slot.
  let reserved: HashSet<_> = workspaces
    .iter()
    .map(|ws| state.workspace_file_name(&ws.config().name).to_owned())
    .collect();
  let mut free: Vec<_> = config
    .value
    .workspaces
    .iter()
    .filter(|slot| !reserved.contains(&slot.name))
    .collect();

  for workspace in &workspaces {
    let monitor = workspace.monitor().context("No monitor.")?;
    let current = workspace.config();
    let original = state.workspace_file_name(&current.name);
    let target = config
      .value
      .workspaces
      .iter()
      .find(|slot| slot.name == original)
      .or_else(|| {
        let index = free
          .iter()
          .position(|slot| {
            slot
              .bind_to_monitor
              .is_some_and(|id| id as usize == monitor.index())
          })
          .or_else(|| {
            free.iter().position(|s| s.bind_to_monitor.is_none())
          })
          .unwrap_or(0);
        (!free.is_empty()).then(|| free.remove(index))
      });

    // Keep an unmatched workspace alive if the file has fewer slots,
    // but restore its original name just like any other session rename.
    let workspace_config = target.cloned().unwrap_or_else(|| {
      WorkspaceConfig {
        name: original.to_owned(),
        ..current.clone()
      }
    });
    if workspace_config == current {
      continue;
    }

    // A layout switch rearranges the workspace's children, which needs
    // the workspace's bounds. Resolving them here turns that failure into
    // a planning error, before any workspace is changed.
    if workspace_config.layout != current.layout
      && workspace.tiling_children().next().is_some()
    {
      workspace.to_rect().with_context(|| {
        format!(
          "Failed to get the bounds of workspace '{}'.",
          workspace_config.name
        )
      })?;
    }

    updates.push(WorkspaceConfigUpdate {
      workspace: workspace.clone(),
      monitor,
      config: workspace_config,
    });
  }

  Ok(updates)
}

/// Applies planned workspace config updates as one transaction.
///
/// If a workspace can't be updated, every workspace updated before it is
/// restored and the error is returned. Sorting and events run only once
/// all workspaces succeeded, and are best-effort: they can't undo a
/// committed update.
fn apply_workspace_config_updates(
  updates: &[WorkspaceConfigUpdate],
  state: &mut WmState,
  config: &UserConfig,
) -> anyhow::Result<()> {
  let mut applied: Vec<WorkspaceStateSnapshot> = Vec::new();

  for update in updates {
    let previous = WorkspaceStateSnapshot::of(&update.workspace);

    if let Err(err) = layouts::apply_workspace_config(
      &update.workspace,
      &update.config,
      update.config.layout_switch,
      ScrollAxisPolicy::FromConfig,
      state,
    ) {
      for snapshot in applied.into_iter().rev() {
        snapshot.restore();
      }

      return Err(err.context(format!(
        "Failed to apply the config of workspace '{}'.",
        update.config.name
      )));
    }

    applied.push(previous);
  }

  state.clear_workspace_config_overrides();
  let mut sorted_monitors = HashSet::new();

  for (update, previous) in updates.iter().zip(applied) {
    if layouts::supports_scrolling(&update.workspace)
      && previous.tiling_direction != update.workspace.tiling_direction()
    {
      state
        .pending_sync
        .queue_workspace_to_rescroll(update.workspace.clone());
    }

    if sorted_monitors.insert(update.monitor.id()) {
      if let Err(err) = sort_workspaces(&update.monitor, config) {
        warn!("Failed to sort workspaces: {}", err);
      }
    }

    match update.workspace.to_dto() {
      Ok(updated_workspace) => {
        state.emit_event(WmEvent::WorkspaceUpdated { updated_workspace });
      }
      Err(err) => warn!("Failed to emit workspace update: {}", err),
    }
  }

  Ok(())
}

/// Updates outer gap of workspaces and inner gaps of tiling containers.
fn update_container_gaps(state: &mut WmState, config: &UserConfig) {
  let tiling_containers = state
    .root_container
    .self_and_descendants()
    .filter_map(|container| container.as_tiling_container().ok());

  for container in tiling_containers {
    container.set_gaps_config(config.value.gaps.clone());
  }

  for workspace in state.workspaces() {
    workspace.set_gaps_config(config.value.gaps.clone());
  }
}

/// Resets the border effects that the previous config had enabled.
///
/// These are native side effects of a committed reload: a failure is
/// reported, but doesn't undo the new config.
#[cfg(target_os = "windows")]
fn apply_window_effects(
  old_config: &ParsedConfig,
  state: &mut WmState,
  config: &UserConfig,
) {
  let focused_container = state.focused_container();

  let window_effects = &config.value.window_effects;
  let old_window_effects = &old_config.window_effects;

  // Window border effects are left at system defaults if disabled in the
  // config. However, when transitioning from colored borders to having
  // them disabled, it's best to reset to the system defaults.
  if !window_effects.focused_window.border.enabled
    && old_window_effects.focused_window.border.enabled
  {
    if let Some(window) = focused_container
      .as_ref()
      .and_then(|container| container.as_window_container().ok())
    {
      if let Err(err) = window.native().set_border_color(None) {
        warn!("Failed to reset the focused window border: {}", err);
      }
    }
  }

  if !window_effects.other_windows.border.enabled
    && old_window_effects.other_windows.border.enabled
  {
    let unfocused_windows = state.windows().into_iter().filter(|window| {
      focused_container
        .as_ref()
        .is_none_or(|focused| window.id() != focused.id())
    });

    for window in unfocused_windows {
      if let Err(err) = window.native().set_border_color(None) {
        warn!("Failed to reset a window border: {}", err);
      }
    }
  }

  state.pending_sync.queue_all_effects_update();
}

#[cfg(test)]
mod tests {
  use indoc::indoc;
  use wm_common::{
    BspConfig, LayoutSwitchBehavior, ScrollConfig, TilingDirection,
    WorkspaceConfig, WorkspaceLayout,
  };

  use super::*;
  use crate::{
    commands::container::{attach_container, set_focused_descendant},
    models::{Monitor, TilingWindow, TopLevel, Workspace},
    test_utils::mock_user_config,
    traits::{PositionGetters, TilingDirectionGetters, TilingSizeGetters},
  };

  /// Creates a `UserConfig` that switches the given workspace to the
  /// given layout (with the given scroll axis).
  fn config_for_workspace_layout(
    workspace: &Workspace,
    layout: WorkspaceLayout,
    axis: TilingDirection,
  ) -> UserConfig {
    let mut config = UserConfig::mock();

    config.value.workspaces = vec![WorkspaceConfig {
      name: workspace.config().name.clone(),
      display_name: None,
      bind_to_monitor: None,
      keep_alive: false,
      layout,
      scroll: ScrollConfig {
        axis,
        ..ScrollConfig::default()
      },
      bsp: BspConfig::default(),
      layout_switch: LayoutSwitchBehavior::default(),
    }];

    config
  }

  /// A workspace config change for `workspace` that switches it to the
  /// scrolling layout.
  fn scrolling_update(
    workspace: &Workspace,
    monitor: &Monitor,
  ) -> WorkspaceConfigUpdate {
    WorkspaceConfigUpdate {
      workspace: workspace.clone(),
      monitor: monitor.clone(),
      config: WorkspaceConfig {
        layout: WorkspaceLayout::Scrolling,
        ..workspace.config()
      },
    }
  }

  #[test]
  fn failed_workspace_update_restores_previous_workspaces() {
    let workspace = Workspace::mock().call();
    let monitor =
      Monitor::mock().workspaces(vec![workspace.clone()]).call();

    let mut state = WmState::mock();
    attach_container(
      &monitor.clone().into(),
      &state.root_container.clone().into(),
      None,
    )
    .unwrap();

    // A workspace without a monitor: switching its layout needs bounds,
    // which can't be resolved, so applying its config fails.
    let detached = Workspace::mock().call();
    attach_container(
      &TilingWindow::mock().call().into(),
      &detached.clone().into(),
      None,
    )
    .unwrap();

    let before = workspace.config();
    let before_direction = workspace.tiling_direction();

    let updates = vec![
      scrolling_update(&workspace, &monitor),
      scrolling_update(&detached, &monitor),
    ];

    let result = apply_workspace_config_updates(
      &updates,
      &mut state,
      &UserConfig::mock(),
    );

    assert!(result.is_err(), "The detached workspace must fail.");

    // The workspace updated before the failure is restored.
    assert_eq!(workspace.config(), before);
    assert_eq!(workspace.tiling_direction(), before_direction);
  }

  #[test]
  fn failed_reload_keeps_config_bindings_and_overrides() {
    use std::fs;

    use wm_common::BindingModeConfig;

    let (workspace, mut state) = mock_state_with_workspace();

    let override_config = workspace.config();
    state.set_workspace_config_override(override_config.clone());
    state.binding_modes = vec![BindingModeConfig {
      name: "resize".to_string(),
      display_name: None,
      keybindings: Vec::new(),
    }];

    // The config file doesn't parse, so the reload has to leave
    // everything as it was.
    let path = std::env::temp_dir().join(format!(
      "glidewm-invalid-reload-{}.yaml",
      std::process::id()
    ));
    fs::write(&path, "general: [not a config").unwrap();

    let mut config = UserConfig::mock();
    config.path = path.clone();
    config.value_str = "previous config".to_string();

    let result = reload_config(&mut state, &mut config);

    let _ = fs::remove_file(&path);

    assert!(result.is_err());
    assert_eq!(config.value_str, "previous config");
    assert_eq!(workspace.config(), override_config);
    assert!(state.workspace_config_override("1").is_some());
    assert_eq!(state.binding_modes.len(), 1);
  }

  #[test]
  fn clamps_sizes_and_applies_axis_on_layout_change() {
    let workspace = Workspace::mock().call();
    let first = TilingWindow::mock().call();
    let second = TilingWindow::mock().call();

    attach_container(
      &first.clone().into(),
      &workspace.clone().into(),
      None,
    )
    .unwrap();
    attach_container(
      &second.clone().into(),
      &workspace.clone().into(),
      None,
    )
    .unwrap();

    // A size that is out of range when interpreted as a viewport
    // fraction.
    first.set_tiling_size(0.005);
    second.set_tiling_size(0.75);

    let monitor =
      Monitor::mock().workspaces(vec![workspace.clone()]).call();

    let mut state = WmState::mock();
    attach_container(
      &monitor.clone().into(),
      &state.root_container.clone().into(),
      None,
    )
    .unwrap();

    let config = config_for_workspace_layout(
      &workspace,
      WorkspaceLayout::Scrolling,
      TilingDirection::Vertical,
    );

    update_workspace_configs(&mut state, &config).unwrap();

    assert_eq!(workspace.layout(), WorkspaceLayout::Scrolling);

    // The config's scroll axis is applied as the tiling direction.
    assert_eq!(workspace.tiling_direction(), TilingDirection::Vertical);

    // Out-of-range sizes are clamped to valid viewport fractions.
    assert!(
      (first.tiling_size() - ScrollConfig::MIN_ITEM_SIZE).abs()
        < f32::EPSILON
    );
    assert!((second.tiling_size() - 0.75).abs() < f32::EPSILON);

    // The stale scroll offset is reset.
    assert_eq!(workspace.scroll_offset(), 0);
  }

  #[test]
  fn scrolls_focused_item_into_view_on_layout_change() {
    let workspace = Workspace::mock().call();
    let first = TilingWindow::mock().call();
    let second = TilingWindow::mock().call();

    attach_container(
      &first.clone().into(),
      &workspace.clone().into(),
      None,
    )
    .unwrap();
    attach_container(
      &second.clone().into(),
      &workspace.clone().into(),
      None,
    )
    .unwrap();

    // The strip is wider than the viewport, so the second window needs
    // scrolling into view.
    first.set_tiling_size(0.75);
    second.set_tiling_size(0.75);

    let monitor =
      Monitor::mock().workspaces(vec![workspace.clone()]).call();

    let mut state = WmState::mock();
    attach_container(
      &monitor.clone().into(),
      &state.root_container.clone().into(),
      None,
    )
    .unwrap();

    set_focused_descendant(&second.clone().into(), None);

    let config = config_for_workspace_layout(
      &workspace,
      WorkspaceLayout::Scrolling,
      TilingDirection::Horizontal,
    );

    update_workspace_configs(&mut state, &config).unwrap();

    assert_eq!(
      workspace.scroll_offset(),
      layouts::scrolling::max_scroll_offset(&workspace).unwrap()
    );

    let viewport_rect = workspace.to_rect().unwrap();
    let item_rect = second.to_rect().unwrap();

    assert!(item_rect.x() >= viewport_rect.x());
    assert!(item_rect.right <= viewport_rect.right);
  }

  #[test]
  fn keeps_strip_when_config_switches_to_tiling() {
    let workspace =
      Workspace::mock().layout(WorkspaceLayout::Scrolling).call();
    let first = TilingWindow::mock().call();
    let second = TilingWindow::mock().call();

    attach_container(
      &first.clone().into(),
      &workspace.clone().into(),
      None,
    )
    .unwrap();
    attach_container(
      &second.clone().into(),
      &workspace.clone().into(),
      None,
    )
    .unwrap();

    // Viewport fractions that sum to more than the full viewport.
    first.set_tiling_size(0.7);
    second.set_tiling_size(0.7);

    let monitor =
      Monitor::mock().workspaces(vec![workspace.clone()]).call();

    let mut state = WmState::mock();
    attach_container(
      &monitor.clone().into(),
      &state.root_container.clone().into(),
      None,
    )
    .unwrap();

    let config = config_for_workspace_layout(
      &workspace,
      WorkspaceLayout::Tiling,
      TilingDirection::Horizontal,
    );

    update_workspace_configs(&mut state, &config).unwrap();

    assert_eq!(workspace.config().layout, WorkspaceLayout::Tiling);

    // `keep` is the default behavior: the existing windows keep their
    // viewport fractions, and the workspace retains its strip.
    assert_eq!(workspace.top_level(), TopLevel::RetainedStrip);

    for window in [&first, &second] {
      assert!((window.tiling_size() - 0.7).abs() < f32::EPSILON);
    }
  }

  /// Creates a mock workspace attached to a mock monitor, and a mock
  /// state that contains the monitor.
  fn mock_state_with_workspace() -> (Workspace, WmState) {
    let workspace = Workspace::mock().call();

    let monitor =
      Monitor::mock().workspaces(vec![workspace.clone()]).call();

    let state = WmState::mock();
    attach_container(
      &monitor.clone().into(),
      &state.root_container.clone().into(),
      None,
    )
    .unwrap();

    (workspace, state)
  }

  #[test]
  fn reload_global_default_switches_inherited_workspaces() {
    let (workspace, mut state) = mock_state_with_workspace();

    // The workspace doesn't set a layout, so it inherits the global
    // default.
    let config = mock_user_config(indoc! {r"
      layout:
        default: 'scrolling'
      workspaces:
        - name: '1'
      "});

    update_workspace_configs(&mut state, &config).unwrap();

    assert_eq!(workspace.layout(), WorkspaceLayout::Scrolling);
  }

  #[test]
  fn reload_keeps_explicit_workspace_layout() {
    let (workspace, mut state) = mock_state_with_workspace();

    // The workspace sets its own layout, so the global default doesn't
    // apply to it.
    let config = mock_user_config(indoc! {r"
      layout:
        default: 'scrolling'
      workspaces:
        - name: '1'
          layout: 'tiling'
      "});

    update_workspace_configs(&mut state, &config).unwrap();

    assert_eq!(workspace.layout(), WorkspaceLayout::Tiling);
  }

  #[test]
  fn reload_global_scrolling_options_apply() {
    let (workspace, mut state) = mock_state_with_workspace();

    let config = mock_user_config(indoc! {r"
      layout:
        default: 'scrolling'
        scrolling:
          axis: 'vertical'
      workspaces:
        - name: '1'
      "});

    update_workspace_configs(&mut state, &config).unwrap();

    assert!(state.pending_sync.needs_rescroll(&workspace));

    // The scroll axis of the global config is applied as the tiling
    // direction of the scrolling workspace.
    assert_eq!(workspace.tiling_direction(), TilingDirection::Vertical);
  }

  #[test]
  fn reload_workspace_override_beats_global_scrolling_options() {
    let (workspace, mut state) = mock_state_with_workspace();

    let config = mock_user_config(indoc! {r"
      layout:
        default: 'scrolling'
        scrolling:
          axis: 'vertical'
      workspaces:
        - name: '1'
          layout_overrides:
            scrolling:
              axis: 'horizontal'
      "});

    update_workspace_configs(&mut state, &config).unwrap();

    assert_eq!(workspace.tiling_direction(), TilingDirection::Horizontal);
  }
}
