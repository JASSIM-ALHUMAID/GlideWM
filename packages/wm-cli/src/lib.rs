use anyhow::Context;
use wm_common::{
  ClientRequest, ClientResponseData, EventSubscriptionData,
};
use wm_ipc_client::IpcClient;

/// Builds the IPC request from the process arguments.
///
/// Arguments after the binary name stay separate, so a value containing
/// spaces (e.g. a workspace name) remains a single argument.
#[must_use]
pub fn request_from_args(args: &[String]) -> ClientRequest {
  ClientRequest::new(args.get(1..).unwrap_or_default().to_vec())
}

pub async fn start(args: Vec<String>) -> anyhow::Result<()> {
  let mut client = IpcClient::connect().await?;

  let request = request_from_args(&args);
  client
    .send(&request)
    .await
    .context("Failed to send command to IPC server.")?;

  let client_response = client
    .client_response(&request)
    .await
    .context("Failed to receive response from IPC server.")?;

  match client_response.data {
    // For event subscriptions, omit the initial response message and
    // continuously output subsequent event messages.
    Some(ClientResponseData::EventSubscribe(data)) => loop {
      let event_subscription = client
        .event_subscription(&data.subscription_id)
        .await
        .context("Failed to receive response from IPC server.")?;

      let closed = matches!(
        event_subscription.data,
        EventSubscriptionData::Closed { .. }
      );

      println!("{}", serde_json::to_string(&event_subscription)?);

      if closed {
        break;
      }
    },
    // For all other messages, output and exit when the first response
    // message is received.
    _ => {
      println!("{}", serde_json::to_string(&client_response)?);
    }
  }

  Ok(())
}

#[cfg(test)]
mod tests {
  use std::iter;

  use clap::Parser;
  use wm_common::{AppCommand, InvokeCommand};

  use super::*;

  /// A workspace name containing spaces reaches the parser as one
  /// argument.
  #[test]
  fn preserves_argument_boundaries() {
    let args =
      ["glidewm", "command", "focus", "--workspace", "My Workspace"]
        .map(str::to_string);

    let request = request_from_args(&args);
    assert_eq!(
      request.args,
      ["command", "focus", "--workspace", "My Workspace"]
    );

    // The server parses the request's arguments one by one.
    let app_command = AppCommand::try_parse_from(
      iter::once("glidewm".to_string())
        .chain(request.args.iter().cloned()),
    )
    .unwrap();

    match app_command {
      AppCommand::Command {
        command: InvokeCommand::Focus(focus),
        ..
      } => assert_eq!(focus.workspace.as_deref(), Some("My Workspace")),
      other => panic!("Unexpected command: {other:?}"),
    }
  }

  #[test]
  fn request_round_trips_through_json() {
    let request = ClientRequest::new(vec![
      "focus".to_string(),
      "My Workspace".to_string(),
    ]);

    let json = serde_json::to_string(&request).unwrap();
    let decoded: ClientRequest = serde_json::from_str(&json).unwrap();

    assert_eq!(decoded, request);
  }
}
