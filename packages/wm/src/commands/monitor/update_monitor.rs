use tracing::info;
use wm_common::WmEvent;
use wm_platform::Display;

use crate::{
  models::{Monitor, NativeMonitorProperties},
  wm_state::WmState,
};

pub fn update_monitor(
  monitor: &Monitor,
  native_display: &Display,
  native_properties: NativeMonitorProperties,
  state: &mut WmState,
) -> anyhow::Result<()> {
  // A display-change event is also sent for unrelated device changes.
  // Preserve a manually scrolled offset if the viewport is unchanged.
  let old = monitor.native_properties();
  if old.working_area.width() != native_properties.working_area.width()
    || old.working_area.height() != native_properties.working_area.height()
    || old.dpi != native_properties.dpi
  {
    if let Some(workspace) = monitor.displayed_workspace() {
      state.pending_sync.queue_workspace_to_rescroll(workspace);
    }
  }

  monitor.set_native(native_display.clone());
  monitor.set_native_properties(native_properties);

  info!("Monitor updated: {monitor}");

  // TODO: Check that a property on the monitor actually changed.
  state.emit_event(WmEvent::MonitorUpdated {
    updated_monitor: monitor.to_dto()?,
  });

  Ok(())
}

#[cfg(test)]
mod tests {
  use super::*;
  use crate::models::Workspace;

  #[test]
  fn only_a_viewport_change_requests_a_rescroll() {
    let workspace = Workspace::mock().call();
    let monitor =
      Monitor::mock().workspaces(vec![workspace.clone()]).call();
    let mut state = WmState::mock();
    let mut properties = monitor.native_properties();
    update_monitor(
      &monitor,
      &monitor.native(),
      properties.clone(),
      &mut state,
    )
    .unwrap();
    assert!(!state.pending_sync.needs_rescroll(&workspace));
    properties.working_area.bottom -= 100;
    update_monitor(&monitor, &monitor.native(), properties, &mut state)
      .unwrap();
    assert!(state.pending_sync.needs_rescroll(&workspace));
  }
}
