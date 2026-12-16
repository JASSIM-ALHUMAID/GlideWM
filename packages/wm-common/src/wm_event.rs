use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::{
  dtos::ContainerDto, parsed_config::BindingModeConfig, ConfigDocument,
  SubscribableEvent, TilingDirection,
};

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(
  tag = "eventType",
  rename_all = "snake_case",
  rename_all_fields = "camelCase"
)]
pub enum WmEvent {
  ApplicationExiting,
  BindingModesChanged {
    new_binding_modes: Vec<BindingModeConfig>,
  },
  FocusChanged {
    focused_container: ContainerDto,
  },
  FocusedContainerMoved {
    focused_container: ContainerDto,
  },
  MonitorAdded {
    added_monitor: ContainerDto,
  },
  MonitorRemoved {
    removed_id: Uuid,
    removed_device_name: String,
  },
  MonitorUpdated {
    updated_monitor: ContainerDto,
  },
  TilingDirectionChanged {
    direction_container: ContainerDto,
    new_tiling_direction: TilingDirection,
  },
  UserConfigChanged {
    config_path: String,
    config_string: String,
    // Boxed because the document is large and `WmEvent` is passed
    // around by value.
    parsed_config: Box<ConfigDocument>,
  },
  WindowManaged {
    managed_window: ContainerDto,
  },
  WindowUnmanaged {
    unmanaged_id: Uuid,
    unmanaged_handle: isize,
  },
  WorkspaceActivated {
    activated_workspace: ContainerDto,
  },
  WorkspaceDeactivated {
    deactivated_id: Uuid,
    deactivated_name: String,
  },
  WorkspaceUpdated {
    updated_workspace: ContainerDto,
  },
  PauseChanged {
    is_paused: bool,
  },
}

impl WmEvent {
  /// The subscribable event type of this event.
  #[must_use]
  pub fn subscribable(&self) -> SubscribableEvent {
    match self {
      Self::ApplicationExiting => SubscribableEvent::ApplicationExiting,
      Self::BindingModesChanged { .. } => {
        SubscribableEvent::BindingModesChanged
      }
      Self::FocusChanged { .. } => SubscribableEvent::FocusChanged,
      Self::FocusedContainerMoved { .. } => {
        SubscribableEvent::FocusedContainerMoved
      }
      Self::MonitorAdded { .. } => SubscribableEvent::MonitorAdded,
      Self::MonitorUpdated { .. } => SubscribableEvent::MonitorUpdated,
      Self::MonitorRemoved { .. } => SubscribableEvent::MonitorRemoved,
      Self::TilingDirectionChanged { .. } => {
        SubscribableEvent::TilingDirectionChanged
      }
      Self::UserConfigChanged { .. } => {
        SubscribableEvent::UserConfigChanged
      }
      Self::WindowManaged { .. } => SubscribableEvent::WindowManaged,
      Self::WindowUnmanaged { .. } => SubscribableEvent::WindowUnmanaged,
      Self::WorkspaceActivated { .. } => {
        SubscribableEvent::WorkspaceActivated
      }
      Self::WorkspaceDeactivated { .. } => {
        SubscribableEvent::WorkspaceDeactivated
      }
      Self::WorkspaceUpdated { .. } => SubscribableEvent::WorkspaceUpdated,
      Self::PauseChanged { .. } => SubscribableEvent::PauseChanged,
    }
  }
}
