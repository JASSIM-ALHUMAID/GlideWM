use std::collections::VecDeque;

use anyhow::Context;
use futures_util::{SinkExt, StreamExt};
use tokio::net::TcpStream;
use tokio_tungstenite::{
  connect_async, tungstenite::Message, MaybeTlsStream, WebSocketStream,
};
use uuid::Uuid;
use wm_common::{
  ClientRequest, ClientResponseMessage, EventSubscriptionMessage,
  ServerMessage, DEFAULT_IPC_PORT, IPC_PROTOCOL_VERSION,
};

pub struct IpcClient {
  stream: WebSocketStream<MaybeTlsStream<TcpStream>>,

  /// Messages that were read while waiting for another message.
  ///
  /// Event messages can overtake the response of the command that created
  /// their subscription, so they are kept until the caller asks for them
  /// instead of being dropped.
  pending: VecDeque<ServerMessage>,
}

impl IpcClient {
  pub async fn connect() -> anyhow::Result<Self> {
    let server_addr = format!("ws://127.0.0.1:{DEFAULT_IPC_PORT}");

    let (stream, _) = connect_async(server_addr)
      .await
      .context("Failed to connect to IPC server.")?;

    Ok(Self {
      stream,
      pending: VecDeque::new(),
    })
  }

  /// Sends a request to the IPC server.
  pub async fn send(
    &mut self,
    request: &ClientRequest,
  ) -> anyhow::Result<()> {
    let json = serde_json::to_string(request)
      .context("Failed to encode IPC request.")?;

    self
      .stream
      .send(Message::Text(json.into()))
      .await
      .context("Failed to send request.")?;

    Ok(())
  }

  /// Waits and returns the next reply from the IPC server.
  ///
  /// Decoding errors are reported instead of being treated as the end of
  /// the stream, so that an incompatible server fails loudly.
  pub async fn next_message(&mut self) -> anyhow::Result<ServerMessage> {
    if let Some(message) = self.pending.pop_front() {
      return Ok(message);
    }

    self.next_stream_message().await
  }

  /// Reads the next message from the websocket, without looking at
  /// pending messages.
  async fn next_stream_message(
    &mut self,
  ) -> anyhow::Result<ServerMessage> {
    let response = self
      .stream
      .next()
      .await
      .context(
        "Failed to receive response: the IPC connection was closed.",
      )?
      .context("Invalid response message.")?;

    decode_message(response.to_text()?)
  }

  /// Waits for the response to the given request.
  pub async fn client_response(
    &mut self,
    request: &ClientRequest,
  ) -> anyhow::Result<ClientResponseMessage> {
    loop {
      let pending_index = self.pending.iter().position(|message| {
        matches!(
          message,
          ServerMessage::ClientResponse(response)
            if response.request.as_ref() == Some(request)
        )
      });

      if let Some(index) = pending_index {
        if let Some(ServerMessage::ClientResponse(response)) =
          self.pending.remove(index)
        {
          return Ok(response);
        }
      }

      match self.next_stream_message().await? {
        ServerMessage::ClientResponse(response)
          if response.request.as_ref() == Some(request) =>
        {
          return Ok(response);
        }
        message => self.pending.push_back(message),
      }
    }
  }

  /// Waits for the next message of the given event subscription.
  pub async fn event_subscription(
    &mut self,
    subscription_id: &Uuid,
  ) -> anyhow::Result<EventSubscriptionMessage> {
    loop {
      let pending_index = self.pending.iter().position(|message| {
        matches!(
          message,
          ServerMessage::EventSubscription(event)
            if &event.subscription_id == subscription_id
        )
      });

      if let Some(index) = pending_index {
        if let Some(ServerMessage::EventSubscription(event)) =
          self.pending.remove(index)
        {
          return Ok(event);
        }
      }

      match self.next_stream_message().await? {
        ServerMessage::EventSubscription(event)
          if &event.subscription_id == subscription_id =>
        {
          return Ok(event);
        }
        message => self.pending.push_back(message),
      }
    }
  }
}

/// Decodes a server message from its JSON text.
///
/// The error names the field that failed to decode (serde reports the
/// missing or unknown field) and includes the raw message, so a protocol
/// mismatch is diagnosable instead of looking like a closed connection.
fn decode_message(text: &str) -> anyhow::Result<ServerMessage> {
  let message =
    serde_json::from_str::<ServerMessage>(text).map_err(|err| {
      anyhow::anyhow!(
        "Failed to decode IPC response ({err}). Protocol mismatch? \
       Raw message: {text}"
      )
    })?;

  // The shape may still decode when versions differ, so check the
  // version explicitly instead of trusting the fields.
  let version = match &message {
    ServerMessage::ClientResponse(response) => response.protocol_version,
    ServerMessage::EventSubscription(event) => event.protocol_version,
  };

  if version != IPC_PROTOCOL_VERSION {
    anyhow::bail!(
      "Unsupported IPC protocol version {version} (this client speaks \
       {IPC_PROTOCOL_VERSION}). Update the client."
    );
  }

  // Rejections before parsing (for example a size limit) cannot be
  // matched by request. Waiting for a second response would hang.
  if let ServerMessage::ClientResponse(response) = &message {
    if response.request.is_none() && !response.success {
      anyhow::bail!(
        "IPC request rejected: {}",
        response.error.as_deref().unwrap_or("unknown error")
      );
    }
  }

  Ok(message)
}

#[cfg(test)]
mod tests {
  use super::*;

  /// A response that is missing a required field fails with an error
  /// that names the field.
  #[test]
  fn decoding_error_names_the_field() {
    let text = r#"{
      "messageType": "client_response",
      "protocolVersion": 2,
      "request": null,
      "data": null,
      "error": null,
      "success": true
    }"#;

    let err = decode_message(text).unwrap_err().to_string();

    assert!(err.contains("clientMessage"), "{err}");
  }

  #[test]
  fn reports_rejections_without_a_request() {
    let text = r#"{
      "messageType": "client_response",
      "protocolVersion": 2,
      "request": null,
      "clientMessage": "",
      "data": null,
      "error": "Request too large",
      "success": false
    }"#;
    let err = decode_message(text).unwrap_err().to_string();
    assert!(err.contains("Request too large"), "{err}");
  }

  #[test]
  fn rejects_a_different_protocol_version() {
    let text = r#"{
      "messageType": "client_response",
      "protocolVersion": 1,
      "request": null,
      "clientMessage": "query monitors",
      "data": null,
      "error": null,
      "success": true
    }"#;

    let err = decode_message(text).unwrap_err().to_string();

    assert!(err.contains("version 1"), "{err}");
  }
}
