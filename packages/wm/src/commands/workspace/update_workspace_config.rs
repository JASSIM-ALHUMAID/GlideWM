use anyhow::Context;
use wm_common::{InvokeUpdateWorkspaceConfig, WmEvent, WorkspaceConfig};

use super::sort_workspaces;
use crate::{
  models::Workspace, traits::CommonGetters, user_config::UserConfig,
  wm_state::WmState,
};

/// Updates the config of a workspace at runtime (name, display name,
/// monitor binding, or keep-alive).
///
/// The updated config is recorded as a session override (see
/// [`WmState::set_workspace_config_override`]), so that the update
/// survives the workspace being destroyed while empty. A renamed
/// workspace drops the override under its previous name.
pub fn update_workspace_config(
  workspace: &Workspace,
  state: &mut WmState,
  config: &mut UserConfig,
  new_config: &InvokeUpdateWorkspaceConfig,
) -> anyhow::Result<()> {
  let current_config = workspace.config();

  // Check active and inactive slots before changing any session state.
  if let Some(name) = &new_config.name {
    if name.trim().is_empty() {
      anyhow::bail!("A workspace name cannot be empty.");
    }
    if name != &current_config.name
      && (state.workspace_by_name(name).is_some()
        || config.workspace_config_index(name).is_some()
        || state.workspace_config_override(name).is_some())
    {
      anyhow::bail!("The workspace '{name}' already exists.");
    }
  }

  // Update the config with the incoming values.
  let updated_config = WorkspaceConfig {
    name: new_config
      .name
      .clone()
      .unwrap_or(current_config.name.clone()),
    display_name: new_config
      .display_name
      .clone()
      .or(current_config.display_name.clone()),
    bind_to_monitor: new_config
      .bind_to_monitor
      .or(current_config.bind_to_monitor),
    keep_alive: new_config.keep_alive.unwrap_or(current_config.keep_alive),
    layout: current_config.layout,
    scroll: current_config.scroll.clone(),
    bsp: current_config.bsp.clone(),
    layout_switch: current_config.layout_switch,
  };

  workspace.set_config(updated_config.clone());

  // Activation, ordering and next/previous navigation all read this
  // ordered list. Keep the slot in place and leave the YAML untouched.
  if updated_config.name != current_config.name {
    if let Some(index) =
      config.workspace_config_index(&current_config.name)
    {
      config.value.workspaces[index]
        .name
        .clone_from(&updated_config.name);
    }
    state
      .record_workspace_rename(&current_config.name, &updated_config.name);
  }
  state.set_workspace_config_override(updated_config);

  sort_workspaces(
    &workspace.monitor().context("No displayed workspace.")?,
    config,
  )?;

  // TODO: Re-assign bound workspaces to their respective monitors.

  state.emit_event(WmEvent::WorkspaceUpdated {
    updated_workspace: workspace.to_dto()?,
  });

  Ok(())
}

#[cfg(test)]
mod tests {
  use super::*;
  use crate::models::{Monitor, Workspace};

  /// Runs `update_workspace_config` with the given new config on a mock
  /// workspace attached to a mock monitor.
  fn run_update(
    workspace: &Workspace,
    state: &mut WmState,
    new_config: &InvokeUpdateWorkspaceConfig,
  ) {
    update_workspace_config(
      workspace,
      state,
      &mut UserConfig::mock(),
      new_config,
    )
    .unwrap();
  }

  #[test]
  fn records_config_as_session_override() {
    let workspace = Workspace::mock().call();
    let _monitor =
      Monitor::mock().workspaces(vec![workspace.clone()]).call();

    let mut state = WmState::mock();

    run_update(
      &workspace,
      &mut state,
      &InvokeUpdateWorkspaceConfig {
        name: None,
        display_name: Some("renamed".to_string()),
        bind_to_monitor: None,
        keep_alive: None,
      },
    );

    // The updated config is kept as a session override, so that the
    // update survives the workspace being destroyed while empty.
    let override_config = state.workspace_config_override("1").unwrap();

    assert_eq!(override_config.display_name, Some("renamed".to_string()));
  }

  #[test]
  fn reactivates_a_renamed_slot_and_restores_its_name_on_reload() {
    use crate::{
      commands::{
        container::attach_container,
        general::update_workspace_configs,
        workspace::{activate_workspace, deactivate_workspace},
      },
      test_utils::mock_user_config,
    };

    let mut config = mock_user_config(
      "workspaces: [{name: '1'}, {name: '2'}, {name: '3'}]",
    );
    let mut state = WmState::mock();
    let workspace = Workspace::mock().name("2".to_owned()).call();
    let monitor = Monitor::mock()
      .workspaces(vec![Workspace::mock().call(), workspace.clone()])
      .call();
    attach_container(
      &monitor.clone().into(),
      &state.root_container.clone().into(),
      None,
    )
    .unwrap();

    let rename = |name: &str| InvokeUpdateWorkspaceConfig {
      name: Some(name.to_owned()),
      display_name: None,
      bind_to_monitor: None,
      keep_alive: None,
    };
    assert!(update_workspace_config(
      &workspace,
      &mut state,
      &mut config,
      &rename("3"),
    )
    .is_err());
    state.recent_workspace_name = Some("2".to_owned());
    for name in ["work", "dev"] {
      update_workspace_config(
        &workspace,
        &mut state,
        &mut config,
        &rename(name),
      )
      .unwrap();
    }
    assert_eq!(config.workspace_config_index("dev"), Some(1));
    assert_eq!(config.workspace_config_index("2"), None);
    assert_eq!(state.recent_workspace_name.as_deref(), Some("dev"));
    deactivate_workspace(workspace, &state).unwrap();
    activate_workspace(Some("dev"), Some(monitor), &mut state, &config)
      .unwrap();
    let active = state.workspace_by_name("dev").unwrap();
    let fresh = mock_user_config(
      "workspaces: [{name: '1'}, {name: '2'}, {name: '3'}]",
    );
    update_workspace_configs(&mut state, &fresh).unwrap();
    assert_eq!(active.config().name, "2");
    assert!(state.workspace_config_override("dev").is_none());
    assert!(state.workspace_by_name("2").is_some());
    assert!(state.workspace_by_name("dev").is_none());
    assert_eq!(state.recent_workspace_name.as_deref(), Some("2"));
  }

  #[test]
  fn moves_session_override_on_rename() {
    let workspace = Workspace::mock().call();
    let _monitor =
      Monitor::mock().workspaces(vec![workspace.clone()]).call();

    let mut state = WmState::mock();
    state.set_workspace_config_override(workspace.config());

    run_update(
      &workspace,
      &mut state,
      &InvokeUpdateWorkspaceConfig {
        name: Some("2".to_string()),
        display_name: None,
        bind_to_monitor: None,
        keep_alive: None,
      },
    );

    // The override follows the workspace to its new name, and the
    // freed-up name no longer has one.
    assert!(state.workspace_config_override("1").is_none());
    assert!(state.workspace_config_override("2").is_some());
  }
}
