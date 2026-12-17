use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::{BindingModeConfig, ContainerDto, TilingDirection, WmEvent};

/// Current version of the IPC protocol.
///
/// Requests and responses carry the version they were written with. A
/// client that speaks a different version is rejected with an error
/// response instead of having its messages silently misread.
pub const IPC_PROTOCOL_VERSION: u32 = 2;

pub const DEFAULT_IPC_PORT: u32 = 6123;

/// A request from an IPC client to the WM.
///
/// The arguments are kept as separate strings (instead of being joined
/// into one command line) so that argument boundaries survive the
/// transport: a workspace named `My Workspace` stays a single argument.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ClientRequest {
  /// Version of the IPC protocol that the client speaks.
  pub protocol_version: u32,

  /// Command line arguments, without the binary name.
  pub args: Vec<String>,
}

impl ClientRequest {
  /// Creates a request for the current protocol version.
  #[must_use]
  pub fn new(args: Vec<String>) -> Self {
    Self {
      protocol_version: IPC_PROTOCOL_VERSION,
      args,
    }
  }

  /// The request in its single-line form, for display and logging.
  #[must_use]
  pub fn display(&self) -> String {
    self.args.join(" ")
  }
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(tag = "messageType", rename_all = "snake_case")]
pub enum ServerMessage {
  ClientResponse(ClientResponseMessage),
  EventSubscription(EventSubscriptionMessage),
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ClientResponseMessage {
  /// Version of the IPC protocol that the server speaks.
  pub protocol_version: u32,

  /// The request that this response belongs to.
  ///
  /// `None` when the request couldn't be parsed (e.g. a client that
  /// predates the versioned protocol).
  pub request: Option<ClientRequest>,

  /// The request as received, for display and for clients that only
  /// correlate by string.
  pub client_message: String,

  pub data: Option<ClientResponseData>,
  pub error: Option<String>,
  pub success: bool,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(untagged)]
pub enum ClientResponseData {
  AppMetadata(AppMetadataData),
  BindingModes(BindingModesData),
  Command(CommandData),
  EventSubscribe(EventSubscribeData),
  EventUnsubscribe,
  Focused(FocusedData),
  Monitors(MonitorsData),
  TilingDirection(TilingDirectionData),
  Windows(WindowsData),
  Workspaces(WorkspacesData),
  Paused(bool),
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AppMetadataData {
  pub version: String,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct BindingModesData {
  pub binding_modes: Vec<BindingModeConfig>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CommandData {
  pub subject_container_id: Uuid,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct EventSubscribeData {
  pub subscription_id: Uuid,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct FocusedData {
  pub focused: ContainerDto,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct MonitorsData {
  pub monitors: Vec<ContainerDto>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TilingDirectionData {
  pub tiling_direction: TilingDirection,
  pub direction_container: ContainerDto,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct WindowsData {
  pub windows: Vec<ContainerDto>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct WorkspacesData {
  pub workspaces: Vec<ContainerDto>,
}

/// One message of an event subscription.
///
/// Every subscription starts with a snapshot of the WM state and then
/// receives events in sequence order. `sequence` is the sequence number
/// of the last WM event reflected by the message: a snapshot covers all
/// events up to and including it, and an event is exactly that event.
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct EventSubscriptionMessage {
  /// Version of the IPC protocol that the server speaks.
  pub protocol_version: u32,

  pub subscription_id: Uuid,

  /// Sequence number of the last WM event reflected by `data`.
  pub sequence: u64,

  pub data: EventSubscriptionData,
}

/// Payload of an [`EventSubscriptionMessage`].
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum EventSubscriptionData {
  /// Full WM state at the message's sequence number.
  ///
  /// Replaces any state that the client has: it is sent on subscription,
  /// and again after events were missed.
  Snapshot { snapshot: WmSnapshot },

  /// A single WM event.
  Event { event: WmEvent },

  /// Events were dropped because the client couldn't keep up.
  ///
  /// A snapshot follows, after which events continue.
  Lagged { skipped: u64 },

  /// The subscription ended, e.g. because the WM is shutting down.
  Closed { reason: String },
}

/// Point-in-time state of the WM, used to (re)initialize subscribers.
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct WmSnapshot {
  /// All monitors, including their descendant containers.
  pub monitors: Vec<ContainerDto>,

  /// All workspaces.
  pub workspaces: Vec<ContainerDto>,

  /// All windows.
  pub windows: Vec<ContainerDto>,

  /// The focused container, if any.
  pub focused: Option<ContainerDto>,

  /// Currently enabled binding modes.
  pub binding_modes: Vec<BindingModeConfig>,

  /// Whether the WM is paused.
  pub is_paused: bool,
}

#[cfg(test)]
mod tests {
  use wm_platform::{Key, Keybinding};

  use super::*;
  use crate::{
    ConfigDocument, InvokeCommand, KeybindingConfig, LayoutSwitchBehavior,
    ParsedConfig, ScrollAlign, WorkspaceLayout,
  };

  /// A binding mode that exercises display names, keybindings and command
  /// argument boundaries.
  fn nontrivial_binding_mode() -> BindingModeConfig {
    BindingModeConfig {
      name: "resize".to_string(),
      display_name: Some("Resize windows".to_string()),
      keybindings: vec![KeybindingConfig {
        bindings: vec![Keybinding::new(vec![Key::Alt, Key::R]).unwrap()],
        commands: vec![
          InvokeCommand::SetLayout {
            workspace: Some("My Workspace".to_string()),
            layout: WorkspaceLayout::Bsp,
          },
          InvokeCommand::CyclePresetSize { reverse: true },
        ],
      }],
    }
  }

  /// The shipped configuration, with non-default layout options set.
  fn shipped_config() -> ParsedConfig {
    let mut config: ParsedConfig = serde_yaml::from_str(include_str!(
      "../../../resources/assets/sample-config.yaml"
    ))
    .unwrap();

    config.layout.switch_behavior = Some(LayoutSwitchBehavior::Reflow);
    config.layout.scrolling.align = ScrollAlign::Minimal;
    config.binding_modes = vec![nontrivial_binding_mode()];

    config
  }

  /// A complete event subscription message, carrying the shipped config
  /// and a nontrivial binding mode, round-trips through JSON.
  #[test]
  fn event_subscription_round_trips() {
    let config = shipped_config();
    let document = ConfigDocument::from_config(&config).unwrap();
    let subscription_id = Uuid::nil();

    let messages = [
      (
        7,
        EventSubscriptionData::Event {
          event: WmEvent::UserConfigChanged {
            config_path: "config.yaml".to_string(),
            config_string: "layout:\n  switch_behavior: reflow"
              .to_string(),
            parsed_config: Box::new(document),
          },
        },
      ),
      (
        8,
        EventSubscriptionData::Snapshot {
          snapshot: WmSnapshot {
            monitors: Vec::new(),
            workspaces: Vec::new(),
            windows: Vec::new(),
            focused: None,
            binding_modes: vec![nontrivial_binding_mode()],
            is_paused: false,
          },
        },
      ),
    ];

    for (sequence, data) in messages {
      let message =
        ServerMessage::EventSubscription(EventSubscriptionMessage {
          protocol_version: IPC_PROTOCOL_VERSION,
          subscription_id,
          sequence,
          data,
        });

      let json = serde_json::to_string(&message).unwrap();
      let decoded: ServerMessage = serde_json::from_str(&json).unwrap();

      let ServerMessage::EventSubscription(decoded) = decoded else {
        panic!("Expected an event subscription message.");
      };

      assert_eq!(decoded.protocol_version, IPC_PROTOCOL_VERSION);
      assert_eq!(decoded.subscription_id, subscription_id);
      assert_eq!(decoded.sequence, sequence);

      match decoded.data {
        EventSubscriptionData::Event {
          event: WmEvent::UserConfigChanged { parsed_config, .. },
        } => {
          let ConfigDocument::V1(value) = *parsed_config;

          // Both an option with a serde rename and the layout options
          // survive the wire.
          assert_eq!(value["layout"]["switchBehavior"], "reflow");
          assert_eq!(value["layout"]["scrolling"]["align"], "minimal");

          let window_width = value["layout"]["scrolling"]["windowWidth"]
            .as_f64()
            .unwrap();
          assert!((window_width - 0.7).abs() < 1e-6);

          assert_eq!(
            value["bindingModes"][0]["displayName"],
            "Resize windows"
          );
        }
        EventSubscriptionData::Snapshot { snapshot } => {
          let mode = &snapshot.binding_modes[0];
          assert_eq!(mode.name, "resize");
          assert_eq!(mode.display_name.as_deref(), Some("Resize windows"));

          let keybinding = &mode.keybindings[0];
          assert_eq!(
            keybinding.bindings,
            vec![Keybinding::new(vec![Key::Alt, Key::R]).unwrap()]
          );
          assert_eq!(
            keybinding.commands,
            vec![
              InvokeCommand::SetLayout {
                workspace: Some("My Workspace".to_string()),
                layout: WorkspaceLayout::Bsp,
              },
              InvokeCommand::CyclePresetSize { reverse: true },
            ]
          );
        }
        other => panic!("Unexpected event subscription data: {other:?}"),
      }
    }
  }

  /// A request keeps its argument list intact through JSON, so a
  /// workspace name with spaces stays one argument.
  #[test]
  fn client_request_round_trips_argument_boundaries() {
    let request = ClientRequest::new(vec![
      "focus".to_string(),
      "--workspace".to_string(),
      "My Workspace".to_string(),
    ]);

    let json = serde_json::to_string(&request).unwrap();
    let decoded: ClientRequest = serde_json::from_str(&json).unwrap();

    assert_eq!(decoded, request);
    assert_eq!(decoded.display(), "focus --workspace My Workspace");
  }
}
