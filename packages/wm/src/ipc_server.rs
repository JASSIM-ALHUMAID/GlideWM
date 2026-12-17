use std::{
  collections::HashMap,
  net::SocketAddr,
  sync::{Arc, Mutex},
};

use anyhow::{bail, Context};
use clap::Parser;
use futures_util::{SinkExt, StreamExt};
use tokio::{
  net::{TcpListener, TcpStream},
  sync::{broadcast, mpsc, oneshot, watch, Semaphore},
  task,
};
use tokio_tungstenite::{
  accept_hdr_async,
  tungstenite::{
    handshake::server::{ErrorResponse, Request, Response},
    http::{HeaderValue, StatusCode},
    Message,
  },
};
use tracing::{info, warn};
use uuid::Uuid;
use wm_common::{
  AppCommand, AppMetadataData, BindingModesData, ClientRequest,
  ClientResponseData, ClientResponseMessage, CommandData,
  EventSubscribeData, EventSubscriptionData, EventSubscriptionMessage,
  FocusedData, IpcConfig, IpcPermission, MonitorsData, QueryCommand,
  ServerMessage, SubscribableEvent, TilingDirectionData, WindowsData,
  WmEvent, WmSnapshot, WorkspacesData, DEFAULT_IPC_PORT,
  IPC_PROTOCOL_VERSION,
};

use crate::{
  traits::{CommonGetters, TilingDirectionGetters},
  user_config::UserConfig,
  wm::WindowManager,
};

/// Capacity of the WM event broadcast channel.
///
/// Every subscriber copies events from this buffer. A subscriber that
/// falls further behind than this is told how many events it missed and
/// recovers from a fresh snapshot, so the buffer never needs to grow.
const EVENT_BUFFER_CAPACITY: usize = 64;

/// Capacity of the bounded queue between subscriptions and a
/// connection's websocket writer.
///
/// Event messages can carry a whole config, so the limit is deliberately
/// small: 64 messages bound a slow connection to a few megabytes. A
/// client that can't keep up blocks its subscription task instead of
/// growing memory without bound; the resulting lag is recovered from a
/// snapshot with a visible lag notice.
const OUTBOUND_EVENT_CAPACITY: usize = 64;

/// Capacity of the queue for direct command responses.
///
/// A connection has at most one command in flight (it stops reading
/// requests until the response was written), so one slot is enough.
const OUTBOUND_RESPONSE_CAPACITY: usize = 1;

/// Access settings of the IPC server that apply to its connections.
///
/// Permissions are checked against the live config for every request, but
/// the origin allowlist and the limits belong to the listening socket, so
/// changes to them take effect when the server restarts.
#[derive(Clone, Debug)]
struct IpcAccess {
  /// Browser origins allowed to connect over WebSocket.
  allowed_origins: Vec<String>,

  /// Largest accepted request message, in bytes.
  max_message_bytes: usize,
}

impl IpcAccess {
  /// Settings from the user config.
  fn from_config(config: &IpcConfig) -> Self {
    Self {
      allowed_origins: config.allowed_origins.clone(),
      max_message_bytes: config.max_message_bytes,
    }
  }
}

/// Whether a WebSocket client with the given `Origin` header may connect.
///
/// Clients without an origin (the CLI, status bars) are always allowed;
/// browser pages are only allowed when their origin is listed. An origin
/// that isn't valid UTF-8 never matches.
fn is_origin_allowed(
  origin: Option<&HeaderValue>,
  allowed_origins: &[String],
) -> bool {
  origin.is_none_or(|origin| {
    origin.to_str().is_ok_and(|origin| {
      allowed_origins.iter().any(|allowed| allowed == origin)
    })
  })
}

/// Accepts a WebSocket handshake only from allowed origins.
// The error is tungstenite's handshake response, which isn't mine to
// shrink.
#[allow(clippy::result_large_err)]
fn check_origin(
  request: &Request,
  response: Response,
  allowed_origins: &[String],
) -> Result<Response, ErrorResponse> {
  let origin = request.headers().get("origin");

  if is_origin_allowed(origin, allowed_origins) {
    return Ok(response);
  }

  warn!("Rejected IPC connection from origin: {:?}.", origin);

  let mut error = ErrorResponse::new(Some(
    "This origin isn't allowed to connect to the WM.".to_string(),
  ));
  *error.status_mut() = StatusCode::FORBIDDEN;

  Err(error)
}

/// Accepts the WebSocket handshake, rejecting disallowed origins.
///
/// Rejecting the handshake happens before any request is read, so a
/// rejected browser page can't drive the WM.
// The error is tungstenite's handshake response, which isn't mine to
// shrink.
#[allow(clippy::result_large_err)]
async fn accept_connection(
  stream: TcpStream,
  allowed_origins: Vec<String>,
) -> anyhow::Result<tokio_tungstenite::WebSocketStream<TcpStream>> {
  let ws_stream = accept_hdr_async(
    stream,
    move |request: &Request, response: Response| {
      check_origin(request, response, &allowed_origins)
    },
  )
  .await
  .context("Error during websocket handshake.")?;

  Ok(ws_stream)
}

/// Whether a request message exceeds the configured limit.
fn is_message_too_large(text: &str, max_message_bytes: usize) -> bool {
  text.len() > max_message_bytes
}

/// Fails unless the config grants `required` to IPC clients.
fn ensure_ipc_permission(
  required: IpcPermission,
  config: &UserConfig,
) -> anyhow::Result<()> {
  if config.value.ipc.permissions.contains(&required) {
    return Ok(());
  }

  bail!(
    "The IPC client isn't allowed to use '{}'. Add it to `ipc.permissions` \
     in the config to allow it.",
    required.config_name()
  )
}

/// A request forwarded from a connection to the WM loop.
pub struct IpcMessage {
  pub request: ClientRequest,

  /// Direct responses to commands.
  pub response_tx: mpsc::Sender<Message>,

  /// Messages of the connection's event subscriptions.
  pub event_tx: mpsc::Sender<Message>,

  /// Set when the connection closes.
  pub disconnection_tx: watch::Sender<bool>,
}

/// A request for a snapshot of the WM state.
pub struct SnapshotRequest {
  /// Receives the snapshot with the sequence number it was taken at.
  pub snapshot_tx: oneshot::Sender<anyhow::Result<(u64, WmSnapshot)>>,
}

/// An update published to event subscribers.
#[derive(Clone, Debug)]
enum SubscriberUpdate {
  /// A WM event, with its sequence number.
  Event {
    sequence: u64,
    event_type: SubscribableEvent,
    // Boxed because `WmEvent` is large and updates are cloned per
    // subscriber.
    event: Box<WmEvent>,
  },

  /// Full state at the given sequence number.
  Snapshot {
    sequence: u64,
    snapshot: Arc<WmSnapshot>,
  },
}

pub struct IpcServer {
  abort_handle: task::AbortHandle,
  pub message_rx: mpsc::UnboundedReceiver<IpcMessage>,
  pub snapshot_rx: mpsc::UnboundedReceiver<SnapshotRequest>,
  snapshot_tx: mpsc::UnboundedSender<SnapshotRequest>,
  _event_rx: broadcast::Receiver<SubscriberUpdate>,
  event_tx: broadcast::Sender<SubscriberUpdate>,

  /// Active subscriptions by ID. Sending `true` stops the subscription.
  subscriptions: Arc<Mutex<HashMap<Uuid, watch::Sender<bool>>>>,

  /// Sequence number of the last published WM event.
  next_sequence: u64,
}

impl IpcServer {
  /// Starts the IPC server on the local interface.
  ///
  /// The origin allowlist and the connection limits are taken from
  /// `config` for the lifetime of the server; the permission checks read
  /// the live config instead.
  pub async fn start(config: &IpcConfig) -> anyhow::Result<Self> {
    let (message_tx, message_rx) = mpsc::unbounded_channel();
    let (event_tx, _event_rx) = broadcast::channel(EVENT_BUFFER_CAPACITY);
    let (snapshot_tx, snapshot_rx) = mpsc::unbounded_channel();

    let server_addr = format!("127.0.0.1:{DEFAULT_IPC_PORT}");
    let server = TcpListener::bind(server_addr.clone()).await?;
    info!("IPC server started on: '{}'.", server_addr);

    let access = IpcAccess::from_config(config);
    let connection_limit =
      Arc::new(Semaphore::new(config.max_connections));

    let task = task::spawn(async move {
      while let Ok((stream, addr)) = server.accept().await {
        let message_tx = message_tx.clone();
        let access = access.clone();

        // Refuse connections beyond the limit instead of growing.
        let Ok(permit) = connection_limit.clone().try_acquire_owned()
        else {
          warn!(
            "Rejected IPC connection from {}: too many connections.",
            addr
          );
          drop(stream);
          continue;
        };

        task::spawn(async move {
          // Held for the lifetime of the connection.
          let _permit = permit;

          if let Err(err) =
            Self::handle_connection(stream, addr, message_tx, access).await
          {
            warn!("Error handling connection: {}", err);
          }
        });
      }
    });

    Ok(Self {
      abort_handle: task.abort_handle(),
      #[allow(clippy::used_underscore_binding)]
      _event_rx,
      event_tx,
      message_rx,
      next_sequence: 0,
      snapshot_rx,
      snapshot_tx,
      subscriptions: Arc::new(Mutex::new(HashMap::new())),
    })
  }

  /// Locks the subscription registry, recovering from a poisoned lock
  /// (the registry holds no invariants that a panic could break).
  fn subscriptions(
    subscriptions: &Mutex<HashMap<Uuid, watch::Sender<bool>>>,
  ) -> std::sync::MutexGuard<'_, HashMap<Uuid, watch::Sender<bool>>> {
    subscriptions
      .lock()
      .unwrap_or_else(std::sync::PoisonError::into_inner)
  }

  async fn handle_connection(
    stream: TcpStream,
    addr: SocketAddr,
    message_tx: mpsc::UnboundedSender<IpcMessage>,
    access: IpcAccess,
  ) -> anyhow::Result<()> {
    info!("Incoming IPC connection from: {}.", addr);

    let ws_stream =
      accept_connection(stream, access.allowed_origins.clone()).await?;

    let (mut outgoing, mut incoming) = ws_stream.split();

    let (response_tx, mut response_rx) =
      mpsc::channel::<Message>(OUTBOUND_RESPONSE_CAPACITY);
    let (event_tx, mut event_rx) =
      mpsc::channel::<Message>(OUTBOUND_EVENT_CAPACITY);
    let (disconnection_tx, mut disconnection_rx) = watch::channel(false);

    // Only one request is in flight at a time, so responses can't pile
    // up in their bounded queue.
    let mut awaiting_response = false;

    let res = async {
      loop {
        tokio::select! {
          changed = disconnection_rx.changed() => {
            // The WM gave up on this connection (e.g. its responses
            // couldn't be delivered).
            if changed.is_err() || *disconnection_rx.borrow() {
              break Ok(());
            }
          }
          Some(response) = response_rx.recv() => {
            outgoing.send(response).await?;
            awaiting_response = false;
          }
          Some(event) = event_rx.recv() => {
            outgoing.send(event).await?;
          }
          message = incoming.next(), if !awaiting_response => {
            match message {
              Some(Ok(message)) => {
                if !message.is_text() && !message.is_binary() {
                  continue;
                }

                let text = message.to_text()?;

                // Bound the request size before parsing it.
                if is_message_too_large(text, access.max_message_bytes) {
                  let response = Self::to_client_response_msg(
                    None,
                    String::new(),
                    Err(anyhow::anyhow!(
                      "Request message is too large ({} bytes, limit {}).",
                      text.len(),
                      access.max_message_bytes
                    )),
                  )?;

                  outgoing.send(response).await?;
                  continue;
                }

                match serde_json::from_str::<ClientRequest>(text) {
                  Ok(request) => {
                    awaiting_response = true;
                    message_tx.send(IpcMessage {
                      request,
                      response_tx: response_tx.clone(),
                      event_tx: event_tx.clone(),
                      disconnection_tx: disconnection_tx.clone(),
                    })?;
                  }
                  Err(err) => {
                    // Clients that predate the versioned protocol send a
                    // bare command line. Answer in a shape they can still
                    // read, so they learn why nothing happens.
                    let response = Self::to_client_response_msg(
                      None,
                      text.to_string(),
                      Err(anyhow::anyhow!(
                        "Invalid IPC request ({err}). The IPC protocol \
                         changed; update the client."
                      )),
                    )?;

                    outgoing.send(response).await?;
                  }
                }
              }
              Some(Err(err)) => bail!("WebSocket error: {}", err),
              None => break Ok(()),
            }
          }
        }
      }
    }
    .await;

    info!("IPC disconnection from: {}.", addr);

    // Late subscribers (e.g. a subscription started while the connection
    // was closing) still observe the disconnection.
    let _ = disconnection_tx.send(true);

    res
  }

  /// Handles a request from a connection.
  pub fn process_message(
    &self,
    ipc_message: IpcMessage,
    wm: &mut WindowManager,
    config: &mut UserConfig,
  ) -> anyhow::Result<()> {
    let IpcMessage {
      request,
      response_tx,
      event_tx,
      disconnection_tx,
    } = ipc_message;

    let client_message = request.display();

    let response_data = if request.protocol_version == IPC_PROTOCOL_VERSION
    {
      parse_app_command(&request.args)
        .map_err(anyhow::Error::msg)
        .and_then(|app_command| {
          self.handle_app_command(
            app_command,
            &event_tx,
            &disconnection_tx,
            wm,
            config,
          )
        })
    } else {
      Err(anyhow::anyhow!(
        "Unsupported IPC protocol version {} (this WM speaks {}). \
         Update the client.",
        request.protocol_version,
        IPC_PROTOCOL_VERSION
      ))
    };

    // Respond to the client with the result of the command.
    let response = Self::to_client_response_msg(
      Some(request),
      client_message,
      response_data,
    )?;

    response_tx.try_send(response).map_err(|err| {
      // The client isn't reading its responses. Close the connection so
      // the WM doesn't wait for it forever.
      let _ = disconnection_tx.send(true);
      anyhow::anyhow!("Failed to send response to client: {}", err)
    })?;

    Ok(())
  }

  // LINT: One arm per app command; splitting the command handling would
  // scatter the response types.
  #[allow(clippy::too_many_lines)]
  fn handle_app_command(
    &self,
    app_command: AppCommand,
    event_tx: &mpsc::Sender<Message>,
    disconnection_tx: &watch::Sender<bool>,
    wm: &mut WindowManager,
    config: &mut UserConfig,
  ) -> anyhow::Result<ClientResponseData> {
    // Bound what a client can do before acting on its command.
    ensure_ipc_permission(app_command.required_permission(), config)?;

    let response_data = match app_command {
      AppCommand::Query { command } => match command {
        QueryCommand::Windows => {
          ClientResponseData::Windows(WindowsData {
            windows: wm
              .state
              .windows()
              .into_iter()
              .map(|window| window.to_dto())
              .try_collect()?,
          })
        }
        QueryCommand::Workspaces => {
          ClientResponseData::Workspaces(WorkspacesData {
            workspaces: wm
              .state
              .workspaces()
              .into_iter()
              .map(|workspace| workspace.to_dto())
              .try_collect()?,
          })
        }
        QueryCommand::Monitors => {
          ClientResponseData::Monitors(MonitorsData {
            monitors: wm
              .state
              .monitors()
              .into_iter()
              .map(|monitor| monitor.to_dto())
              .try_collect()?,
          })
        }
        QueryCommand::BindingModes => {
          ClientResponseData::BindingModes(BindingModesData {
            binding_modes: wm.state.binding_modes.clone(),
          })
        }
        QueryCommand::Focused => {
          let focused_container = wm
            .state
            .focused_container()
            .context("No focused container.")?;

          ClientResponseData::Focused(FocusedData {
            focused: focused_container.to_dto()?,
          })
        }
        QueryCommand::AppMetadata => {
          ClientResponseData::AppMetadata(AppMetadataData {
            version: env!("VERSION_NUMBER").to_string(),
          })
        }
        QueryCommand::TilingDirection => {
          let direction_container = wm
            .state
            .focused_container()
            .and_then(|focused| focused.direction_container())
            .context("No direction container.")?;

          ClientResponseData::TilingDirection(TilingDirectionData {
            direction_container: direction_container.to_dto()?,
            tiling_direction: direction_container.tiling_direction(),
          })
        }
        QueryCommand::Paused => {
          ClientResponseData::Paused(wm.state.is_paused)
        }
      },
      AppCommand::Command {
        subject_container_id,
        command,
      } => {
        let subject_container_id = wm.process_commands(
          &vec![command],
          subject_container_id,
          config,
        )?;

        ClientResponseData::Command(CommandData {
          subject_container_id,
        })
      }
      AppCommand::Sub { events } => {
        let subscription_id = Uuid::new_v4();
        info!("New event subscription {}: {:?}", subscription_id, events);

        // Take the snapshot and subscribe without yielding, so that no
        // event can be published in between: the snapshot's sequence
        // number is exactly the point where the subscription starts.
        let snapshot = snapshot(wm)?;
        let sequence = self.next_sequence;
        let event_rx = self.event_tx.subscribe();

        let (cancel_tx, cancel_rx) = watch::channel(false);
        Self::subscriptions(&self.subscriptions)
          .insert(subscription_id, cancel_tx);

        let subscriptions = Arc::clone(&self.subscriptions);
        let snapshot_tx = self.snapshot_tx.clone();
        let outbound_tx = event_tx.clone();
        let disconnection_rx = disconnection_tx.subscribe();

        task::spawn(async move {
          let stream = EventStream {
            subscription_id,
            events,
            event_rx,
            cancel_rx,
            disconnection_rx,
            outbound_tx,
            snapshot_tx,
            sequence,
          };

          if let Err(err) = stream.run(snapshot).await {
            info!("Event subscription {} ended: {}", subscription_id, err);
          }

          Self::subscriptions(&subscriptions).remove(&subscription_id);
        });

        ClientResponseData::EventSubscribe(EventSubscribeData {
          subscription_id,
        })
      }
      AppCommand::Unsub { subscription_id } => {
        let cancel_tx = Self::subscriptions(&self.subscriptions)
          .remove(&subscription_id)
          .with_context(|| {
            format!("No active subscription with ID '{subscription_id}'.")
          })?;

        // Fails only if the subscription already ended.
        let _ = cancel_tx.send(true);

        ClientResponseData::EventUnsubscribe
      }
      AppCommand::Start { .. } => bail!("Unsupported IPC command."),
    };

    Ok(response_data)
  }

  fn to_client_response_msg(
    request: Option<ClientRequest>,
    client_message: String,
    response_data: anyhow::Result<ClientResponseData>,
  ) -> anyhow::Result<Message> {
    let error = response_data.as_ref().err().map(ToString::to_string);
    let success = response_data.as_ref().is_ok();

    let message = ServerMessage::ClientResponse(ClientResponseMessage {
      protocol_version: IPC_PROTOCOL_VERSION,
      request,
      client_message,
      data: response_data.ok(),
      error,
      success,
    });

    let message_json = serde_json::to_string(&message)?;
    Ok(Message::Text(message_json.into()))
  }

  /// Publishes a WM event to all subscribers.
  pub fn process_event(&mut self, event: WmEvent) -> anyhow::Result<()> {
    self.next_sequence = self.next_sequence.wrapping_add(1);

    let update = SubscriberUpdate::Event {
      sequence: self.next_sequence,
      event_type: event.subscribable(),
      event: Box::new(event),
    };

    self.publish(update)
  }

  /// Publishes the current WM state to all subscribers.
  ///
  /// Called after the WM resumes from pause: ordinary WM events are
  /// suppressed while paused, so subscriber state may have drifted.
  pub fn reconcile(&mut self, wm: &WindowManager) -> anyhow::Result<()> {
    let update = SubscriberUpdate::Snapshot {
      sequence: self.next_sequence,
      snapshot: Arc::new(snapshot(wm)?),
    };

    self.publish(update)
  }

  /// Takes the snapshot requested by a subscription that missed events.
  pub fn serve_snapshot_request(
    &self,
    request: SnapshotRequest,
    wm: &WindowManager,
  ) {
    let result =
      snapshot(wm).map(|snapshot| (self.next_sequence, snapshot));

    // The subscription may have ended in the meantime.
    let _ = request.snapshot_tx.send(result);
  }

  fn publish(&self, update: SubscriberUpdate) -> anyhow::Result<()> {
    self.event_tx.send(update).map(|_| ()).map_err(|err| {
      anyhow::anyhow!("Failed to publish WM update: {}", err)
    })
  }

  pub fn stop(&self) {
    info!("Shutting down IPC server.");
    self.abort_handle.abort();
  }
}

impl Drop for IpcServer {
  fn drop(&mut self) {
    self.stop();
  }
}

/// Captures the current WM state for subscribers.
fn snapshot(wm: &WindowManager) -> anyhow::Result<WmSnapshot> {
  let state = &wm.state;

  Ok(WmSnapshot {
    monitors: state
      .monitors()
      .into_iter()
      .map(|monitor| monitor.to_dto())
      .try_collect()?,
    workspaces: state
      .workspaces()
      .into_iter()
      .map(|workspace| workspace.to_dto())
      .try_collect()?,
    windows: state
      .windows()
      .into_iter()
      .map(|window| window.to_dto())
      .try_collect()?,
    focused: state
      .focused_container()
      .map(|container| container.to_dto())
      .transpose()?,
    binding_modes: state.binding_modes.clone(),
    is_paused: state.is_paused,
  })
}

/// Parses an IPC argument list into an app command.
///
/// The arguments stay separate, so values that contain spaces (e.g.
/// workspace names) are preserved.
fn parse_app_command(args: &[String]) -> Result<AppCommand, clap::Error> {
  AppCommand::try_parse_from(
    std::iter::once("glidewm".to_string()).chain(args.iter().cloned()),
  )
}

/// What a subscription received from the WM.
enum StreamItem {
  Update(SubscriberUpdate),
  Lagged(u64),
  Closed,
  Stop,
}

/// Forwards the events of one subscription to its connection.
struct EventStream {
  subscription_id: Uuid,
  events: Vec<SubscribableEvent>,
  event_rx: broadcast::Receiver<SubscriberUpdate>,
  cancel_rx: watch::Receiver<bool>,
  disconnection_rx: watch::Receiver<bool>,
  outbound_tx: mpsc::Sender<Message>,
  snapshot_tx: mpsc::UnboundedSender<SnapshotRequest>,

  /// Sequence number of the last message sent to the client.
  sequence: u64,
}

impl EventStream {
  /// Sends the initial snapshot, then forwards events until the
  /// subscription ends.
  async fn run(mut self, snapshot: WmSnapshot) -> anyhow::Result<()> {
    // The connection or the subscription may have ended before this task
    // was scheduled.
    if *self.cancel_rx.borrow() || *self.disconnection_rx.borrow() {
      return Ok(());
    }

    self
      .send(EventSubscriptionData::Snapshot { snapshot })
      .await?;

    loop {
      let item = tokio::select! {
        biased;
        changed = self.cancel_rx.changed() => {
          if changed.is_ok() && !*self.cancel_rx.borrow() {
            continue;
          }
          StreamItem::Stop
        }
        changed = self.disconnection_rx.changed() => {
          if changed.is_ok() && !*self.disconnection_rx.borrow() {
            continue;
          }
          StreamItem::Stop
        }
        received = self.event_rx.recv() => match received {
          Ok(update) => StreamItem::Update(update),
          Err(broadcast::error::RecvError::Lagged(skipped)) => {
            StreamItem::Lagged(skipped)
          }
          Err(broadcast::error::RecvError::Closed) => StreamItem::Closed,
        },
      };

      match item {
        StreamItem::Update(update) => self.handle_update(update).await?,
        StreamItem::Lagged(skipped) => self.recover(skipped).await?,
        StreamItem::Closed => {
          self.send_closed("The WM event stream was closed.").await;
          break;
        }
        StreamItem::Stop => break,
      }
    }

    Ok(())
  }

  /// Forwards an update, unless it is older than what the client already
  /// has.
  async fn handle_update(
    &mut self,
    update: SubscriberUpdate,
  ) -> anyhow::Result<()> {
    match update {
      SubscriberUpdate::Event {
        sequence,
        event_type,
        event,
      } => {
        if sequence <= self.sequence {
          return Ok(());
        }

        // Advance over filtered events too, so the cursor stays in step
        // with the WM stream.
        self.sequence = sequence;

        if self.events.contains(&event_type)
          || self.events.contains(&SubscribableEvent::All)
        {
          self
            .send(EventSubscriptionData::Event { event: *event })
            .await?;
        }

        Ok(())
      }
      SubscriberUpdate::Snapshot { sequence, snapshot } => {
        // An equal sequence is accepted: a reconciliation snapshot at
        // the same sequence can carry newer state after events were
        // suppressed (e.g. while paused).
        if sequence < self.sequence {
          return Ok(());
        }

        self.sequence = sequence;
        self
          .send(EventSubscriptionData::Snapshot {
            snapshot: (*snapshot).clone(),
          })
          .await
      }
    }
  }

  /// Replaces the events that were lost with a fresh snapshot.
  async fn recover(&mut self, skipped: u64) -> anyhow::Result<()> {
    self.send(EventSubscriptionData::Lagged { skipped }).await?;

    let (snapshot_tx, snapshot_rx) = oneshot::channel();

    if self
      .snapshot_tx
      .send(SnapshotRequest { snapshot_tx })
      .is_err()
    {
      self
        .send_closed("The WM is shutting down; no snapshot is available.")
        .await;
      bail!("Snapshot request failed: the WM loop is gone.");
    }

    match snapshot_rx.await {
      Ok(Ok((sequence, snapshot))) => {
        self.sequence = sequence;
        self
          .send(EventSubscriptionData::Snapshot { snapshot })
          .await
      }
      Ok(Err(err)) => {
        self
          .send_closed(&format!("Failed to take a snapshot: {err}"))
          .await;
        Err(err)
      }
      Err(_) => {
        self
          .send_closed("The WM did not answer the snapshot request.")
          .await;
        bail!("Snapshot request was dropped.");
      }
    }
  }

  async fn send(
    &mut self,
    data: EventSubscriptionData,
  ) -> anyhow::Result<()> {
    let message = EventSubscriptionMessage {
      protocol_version: IPC_PROTOCOL_VERSION,
      subscription_id: self.subscription_id,
      sequence: self.sequence,
      data,
    };

    let json =
      serde_json::to_string(&ServerMessage::EventSubscription(message))?;

    self
      .outbound_tx
      .send(Message::Text(json.into()))
      .await
      .map_err(|_| anyhow::anyhow!("The IPC connection closed."))
  }

  async fn send_closed(&mut self, reason: &str) {
    let _ = self
      .send(EventSubscriptionData::Closed {
        reason: reason.to_string(),
      })
      .await;
  }
}

#[cfg(test)]
mod tests {
  use std::time::Duration;

  use tokio::time::timeout;

  use super::*;

  fn test_snapshot() -> WmSnapshot {
    WmSnapshot {
      monitors: Vec::new(),
      workspaces: Vec::new(),
      windows: Vec::new(),
      focused: None,
      binding_modes: Vec::new(),
      is_paused: false,
    }
  }

  #[test]
  fn allows_only_listed_browser_origins() {
    let allowed = vec!["https://example.com".to_string()];

    // Non-browser clients don't send an origin.
    assert!(is_origin_allowed(None, &allowed));

    assert!(is_origin_allowed(
      Some(&HeaderValue::from_static("https://example.com")),
      &allowed
    ));

    // A website that isn't listed can't drive the WM.
    assert!(!is_origin_allowed(
      Some(&HeaderValue::from_static("https://evil.example")),
      &allowed
    ));

    // With no allowlist, every browser page is rejected.
    assert!(!is_origin_allowed(
      Some(&HeaderValue::from_static("https://example.com")),
      &[]
    ));
    assert!(is_origin_allowed(None, &[]));
  }

  #[test]
  fn rejects_messages_over_the_limit() {
    assert!(!is_message_too_large("{}", 2));
    assert!(is_message_too_large("{} ", 2));
    assert!(!is_message_too_large("", 0));
  }

  #[test]
  fn enforces_configured_permissions() {
    let mut config = UserConfig::mock();
    config.value.ipc.permissions = vec![IpcPermission::ReadOnly];

    assert!(
      ensure_ipc_permission(IpcPermission::ReadOnly, &config).is_ok()
    );

    let err = ensure_ipc_permission(IpcPermission::WindowControl, &config)
      .unwrap_err()
      .to_string();
    assert!(err.contains("window_control"), "{err}");

    assert!(
      ensure_ipc_permission(IpcPermission::ShellExec, &config).is_err()
    );

    // Granting a permission makes it usable, and doesn't grant others.
    config.value.ipc.permissions =
      vec![IpcPermission::ReadOnly, IpcPermission::WindowControl];
    assert!(
      ensure_ipc_permission(IpcPermission::WindowControl, &config).is_ok()
    );
    assert!(
      ensure_ipc_permission(IpcPermission::ShellExec, &config).is_err()
    );
  }

  fn pause_event(sequence: u64) -> SubscriberUpdate {
    SubscriberUpdate::Event {
      sequence,
      event_type: SubscribableEvent::PauseChanged,
      event: Box::new(WmEvent::PauseChanged { is_paused: true }),
    }
  }

  /// Reads the next event subscription message, waiting at most a
  /// second so that a stalled stream fails the test instead of hanging.
  async fn next_message(
    rx: &mut mpsc::Receiver<Message>,
  ) -> EventSubscriptionMessage {
    let message = timeout(Duration::from_secs(1), rx.recv())
      .await
      .expect("Timed out waiting for an IPC message.")
      .expect("The IPC message channel closed.");

    let Message::Text(text) = message else {
      panic!("Expected a text message.");
    };

    let ServerMessage::EventSubscription(message) =
      serde_json::from_str(&text).unwrap()
    else {
      panic!("Expected an event subscription message.");
    };

    message
  }

  /// A running [`EventStream`] with its channels exposed to the test.
  struct Harness {
    event_tx: Option<broadcast::Sender<SubscriberUpdate>>,
    outbound_rx: mpsc::Receiver<Message>,
    snapshot_rx: mpsc::UnboundedReceiver<SnapshotRequest>,
    cancel_tx: watch::Sender<bool>,
    _disconnection_tx: watch::Sender<bool>,
    task: task::JoinHandle<()>,
  }

  impl Harness {
    fn new(buffer_capacity: usize, outbound_capacity: usize) -> Self {
      let (event_tx, _) = broadcast::channel(buffer_capacity);
      let event_rx = event_tx.subscribe();
      let (outbound_tx, outbound_rx) = mpsc::channel(outbound_capacity);
      let (cancel_tx, cancel_rx) = watch::channel(false);
      let (disconnection_tx, disconnection_rx) = watch::channel(false);
      let (snapshot_tx, snapshot_rx) = mpsc::unbounded_channel();

      let stream = EventStream {
        subscription_id: Uuid::nil(),
        events: vec![SubscribableEvent::All],
        event_rx,
        cancel_rx,
        disconnection_rx,
        outbound_tx,
        snapshot_tx,
        sequence: 0,
      };

      let task = task::spawn(async move {
        let _ = stream.run(test_snapshot()).await;
      });

      Self {
        event_tx: Some(event_tx),
        outbound_rx,
        snapshot_rx,
        cancel_tx,
        _disconnection_tx: disconnection_tx,
        task,
      }
    }

    fn send(&self, update: SubscriberUpdate) {
      self.event_tx.as_ref().unwrap().send(update).unwrap();
    }

    fn close(&mut self) {
      self.event_tx = None;
    }

    async fn next(&mut self) -> EventSubscriptionMessage {
      next_message(&mut self.outbound_rx).await
    }

    /// Answers the next snapshot request with the given sequence.
    async fn answer_snapshot(&mut self, sequence: u64) {
      let request = self.snapshot_rx.recv().await.unwrap();
      request
        .snapshot_tx
        .send(Ok((sequence, test_snapshot())))
        .unwrap();
    }

    async fn wait(self) {
      timeout(Duration::from_secs(1), self.task)
        .await
        .expect("The event stream didn't stop.")
        .unwrap();
    }
  }

  /// A subscription starts with a snapshot at the sequence where it
  /// subscribed, so events published right after (startup churn) are
  /// never missed.
  #[tokio::test]
  async fn subscription_starts_from_an_atomic_snapshot() {
    let mut harness = Harness::new(8, 8);

    // The subscription exists before these events are published.
    for sequence in 1..=5 {
      harness.send(pause_event(sequence));
    }

    let snapshot = harness.next().await;
    assert_eq!(snapshot.sequence, 0);
    assert!(matches!(
      snapshot.data,
      EventSubscriptionData::Snapshot { .. }
    ));

    for sequence in 1..=5 {
      let event = harness.next().await;
      assert_eq!(event.sequence, sequence);
      assert!(matches!(event.data, EventSubscriptionData::Event { .. }));
    }
  }

  /// A snapshot published mid-stream (e.g. after resuming from pause)
  /// moves the cursor forward, so events it already covers aren't
  /// applied on top of it.
  #[tokio::test]
  async fn snapshot_update_moves_the_sequence_cursor() {
    let mut harness = Harness::new(8, 8);

    // The initial snapshot is at sequence 0.
    harness.next().await;

    harness.send(pause_event(1));
    harness.send(pause_event(2));
    assert_eq!(harness.next().await.sequence, 1);
    assert_eq!(harness.next().await.sequence, 2);

    // Reconcile snapshot at sequence 2, then a buffered event that the
    // snapshot already covers (as happens after lag recovery).
    harness.send(SubscriberUpdate::Snapshot {
      sequence: 2,
      snapshot: Arc::new(test_snapshot()),
    });
    harness.send(pause_event(2));
    harness.send(pause_event(3));

    let snapshot = harness.next().await;
    assert_eq!(snapshot.sequence, 2);
    assert!(matches!(
      snapshot.data,
      EventSubscriptionData::Snapshot { .. }
    ));

    // The event at sequence 2 is skipped; the next one is delivered.
    let event = harness.next().await;
    assert_eq!(event.sequence, 3);
  }

  /// A subscriber that fell behind the broadcast buffer is told what it
  /// missed and recovers from a snapshot, without applying stale events
  /// on top of it.
  #[tokio::test]
  async fn lagging_subscription_recovers_from_a_snapshot() {
    // A tiny buffer forces a lag after a short burst.
    let mut harness = Harness::new(2, 8);

    for sequence in 1..=6 {
      harness.send(pause_event(sequence));
    }

    // The initial snapshot.
    let initial = harness.next().await;
    assert_eq!(initial.sequence, 0);

    // The lag notice comes before the replacement snapshot.
    let lagged = harness.next().await;
    assert!(matches!(
      lagged.data,
      EventSubscriptionData::Lagged { skipped } if skipped > 0
    ));

    // The WM answers the snapshot request at the current sequence.
    harness.answer_snapshot(6).await;

    let snapshot = harness.next().await;
    assert_eq!(snapshot.sequence, 6);
    assert!(matches!(
      snapshot.data,
      EventSubscriptionData::Snapshot { .. }
    ));

    // New events continue from the snapshot's sequence.
    harness.send(pause_event(7));

    let event = harness.next().await;
    assert_eq!(event.sequence, 7);
    assert!(matches!(event.data, EventSubscriptionData::Event { .. }));
  }

  /// A subscriber that doesn't read fast enough stays bounded (it blocks
  /// on the outbound queue), and catches up through snapshots instead of
  /// receiving events out of order.
  #[tokio::test]
  async fn slow_subscription_stays_bounded_and_resynchronizes() {
    // One outbound slot: the stream blocks as soon as the test stops
    // reading, and the broadcast buffer overflows behind it.
    let mut harness = Harness::new(2, 1);

    for sequence in 1..=10 {
      harness.send(pause_event(sequence));
    }

    // Read one message at a time, answering snapshot requests, until the
    // stream has caught up with the last event.
    let mut last_snapshot = 0;

    loop {
      let message = harness.next().await;

      match message.data {
        EventSubscriptionData::Snapshot { .. } => {
          last_snapshot = message.sequence;
          if last_snapshot >= 10 {
            break;
          }
        }
        EventSubscriptionData::Lagged { .. } => {
          harness.answer_snapshot(10).await;
        }
        EventSubscriptionData::Event { .. } => {
          assert!(
            message.sequence > last_snapshot,
            "Event {} was applied on top of snapshot {}.",
            message.sequence,
            last_snapshot
          );
        }
        EventSubscriptionData::Closed { .. } => {
          panic!("The subscription closed unexpectedly.");
        }
      }
    }
  }

  /// A closed WM event stream ends the subscription with an explicit
  /// message instead of leaving the client waiting.
  #[tokio::test]
  async fn closed_event_stream_is_reported() {
    let mut harness = Harness::new(8, 8);
    harness.close();

    // The initial snapshot is still delivered.
    harness.next().await;

    let closed = harness.next().await;
    assert!(matches!(closed.data, EventSubscriptionData::Closed { .. }));

    harness.wait().await;
  }

  /// Unsubscribing stops the stream.
  #[tokio::test]
  async fn unsubscribing_stops_the_stream() {
    let mut harness = Harness::new(8, 8);
    harness.next().await;

    harness.cancel_tx.send(true).unwrap();
    harness.wait().await;
  }
}
