use wm_common::WmEvent;

use super::{platform_sync, queue_abandoned_redraws};
use crate::{user_config::UserConfig, wm_state::WmState};

/// Settles active animations before pausing. While paused the model can
/// change, but only the current tree should be applied on resume.
pub fn toggle_pause(
  state: &mut WmState,
  config: &UserConfig,
) -> anyhow::Result<()> {
  let is_paused = !state.is_paused;

  if is_paused {
    state.animations.cancel_for_pause();
    if queue_abandoned_redraws(state) {
      platform_sync(state, config)?;
    }
  } else {
    // Discard stale focus, cursor and detached container requests.
    state
      .pending_sync
      .clear()
      .queue_container_to_redraw(state.root_container.clone())
      .queue_all_effects_update();

    for monitor in state.monitors() {
      if let Some(workspace) = monitor.displayed_workspace() {
        state
          .pending_sync
          .queue_workspace_to_rescroll(workspace.clone())
          .queue_workspace_to_reorder(workspace);
      }
    }
  }

  state.is_paused = is_paused;
  state.emit_event(WmEvent::PauseChanged { is_paused });
  Ok(())
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn paused_sync_defers_work_and_resume_drops_stale_focus() {
    let mut state = WmState::mock();
    let config = UserConfig::mock();
    toggle_pause(&mut state, &config).unwrap();
    state.pending_sync.queue_focus_change().queue_cursor_jump();

    // The mock has no focused container. Reaching the normal sync path
    // would fail, including when the timer calls it a second time.
    for _ in 0..2 {
      platform_sync(&mut state, &config).unwrap();
      assert!(state.pending_sync.needs_focus_update());
    }

    toggle_pause(&mut state, &config).unwrap();
    assert!(!state.is_paused);
    assert!(!state.pending_sync.needs_focus_update());
    assert!(!state.pending_sync.needs_cursor_jump());
    assert!(state.pending_sync.needs_all_effects_update());
    assert_eq!(state.pending_sync.containers_to_redraw().len(), 1);
  }
}
