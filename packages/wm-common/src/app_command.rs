use std::{iter, path::PathBuf};

use clap::{error::KindFormatter, Args, Parser, ValueEnum};
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use tracing::Level;
use uuid::Uuid;
use wm_platform::{
  Delta, Direction, LengthUnit, LengthValue, OpacityValue,
};

use crate::{IpcPermission, TilingDirection, WorkspaceLayout};

const VERSION: &str = env!("VERSION_NUMBER");

#[derive(Clone, Debug, Parser)]
#[clap(name = "glidewm", author, version = VERSION, about, long_about = None)]
pub enum AppCommand {
  /// Starts the window manager.
  Start {
    /// Custom path to user config file.
    ///
    /// The default path is `%userprofile%/.glidewm/config.yaml`
    #[clap(short = 'c', long = "config", value_hint = clap::ValueHint::FilePath)]
    config_path: Option<PathBuf>,

    #[clap(flatten)]
    verbosity: Verbosity,
  },

  /// Retrieves and outputs a specific part of the window manager's state.
  ///
  /// Requires an already running instance of the window manager.
  #[clap(alias = "q")]
  Query {
    #[clap(subcommand)]
    command: QueryCommand,
  },

  /// Invokes a window manager command.
  ///
  /// Requires an already running instance of the window manager.
  #[clap(alias = "c")]
  Command {
    #[clap(long = "id")]
    subject_container_id: Option<Uuid>,

    #[clap(subcommand)]
    command: InvokeCommand,
  },

  /// Subscribes to one or more WM events (e.g. `window_close`), and
  /// continuously outputs the incoming events.
  ///
  /// Requires an already running instance of the window manager.
  Sub {
    /// WM event(s) to subscribe to.
    #[clap(short = 'e', long, value_enum, num_args = 1..)]
    events: Vec<SubscribableEvent>,
  },

  /// Unsubscribes from a prior event subscription.
  ///
  /// Requires an already running instance of the window manager.
  Unsub {
    /// Subscription ID to unsubscribe from.
    #[clap(long = "id")]
    subscription_id: Uuid,
  },
}

impl AppCommand {
  /// Parses `AppCommand` from command line arguments.
  ///
  /// Defaults to `AppCommand::Start` if no arguments are provided.
  #[must_use]
  pub fn parse_with_default(args: &Vec<String>) -> Self {
    if args.len() == 1 {
      AppCommand::Start {
        config_path: None,
        verbosity: Verbosity {
          verbose: false,
          quiet: false,
        },
      }
    } else {
      AppCommand::parse_from(args)
    }
  }

  /// Permission that an IPC client needs to run this command.
  #[must_use]
  pub fn required_permission(&self) -> IpcPermission {
    match self {
      Self::Start { .. } => IpcPermission::ShellExec,
      Self::Query { .. } | Self::Sub { .. } | Self::Unsub { .. } => {
        IpcPermission::ReadOnly
      }
      Self::Command { command, .. } => match command {
        InvokeCommand::ShellExec { .. } => IpcPermission::ShellExec,
        _ => IpcPermission::WindowControl,
      },
    }
  }
}

/// Verbosity flags to be used with `#[command(flatten)]`.
#[derive(Args, Clone, Debug)]
#[clap(about = None, long_about = None)]
pub struct Verbosity {
  /// Enables verbose logging.
  #[clap(short = 'v', long, action)]
  verbose: bool,

  /// Disables logging.
  #[clap(short = 'q', long, action, conflicts_with = "verbose")]
  quiet: bool,
}

impl Verbosity {
  /// Gets the log level based on the verbosity flags.
  #[must_use]
  pub fn level(&self) -> Level {
    match (self.verbose, self.quiet) {
      (true, _) => Level::DEBUG,
      (_, true) => Level::ERROR,
      _ => Level::INFO,
    }
  }
}

#[derive(Clone, Debug, Parser)]
pub enum QueryCommand {
  /// Outputs metadata about the application (e.g. version number).
  AppMetadata,
  /// Outputs the active binding modes.
  BindingModes,
  /// Outputs the focused container (either a window or an empty
  /// workspace).
  Focused,
  /// Outputs the tiling direction of the focused container.
  TilingDirection,
  /// Outputs all monitors.
  Monitors,
  /// Outputs all windows.
  Windows,
  /// Outputs all active workspaces.
  Workspaces,
  /// Outputs whether the window manager is paused.
  Paused,
}

#[derive(Clone, Debug, PartialEq, ValueEnum)]
#[clap(rename_all = "snake_case")]
pub enum SubscribableEvent {
  All,
  ApplicationExiting,
  BindingModesChanged,
  FocusChanged,
  FocusedContainerMoved,
  MonitorAdded,
  MonitorUpdated,
  MonitorRemoved,
  TilingDirectionChanged,
  UserConfigChanged,
  WindowManaged,
  WindowUnmanaged,
  WorkspaceActivated,
  WorkspaceDeactivated,
  WorkspaceUpdated,
  PauseChanged,
}

#[derive(Clone, Debug, Parser, PartialEq)]
pub enum InvokeCommand {
  AdjustBorders(InvokeAdjustBordersCommand),
  /// Centers the strip item containing the focused container in the
  /// viewport of its scrolling workspace. No-op for workspaces that
  /// don't use the scrolling layout.
  CenterFocused,
  Close,
  /// Cycles the size of the strip item containing the focused container
  /// through the scrolling workspace's preset sizes (`preset_widths` or
  /// `preset_heights`, depending on the scroll axis). No-op for
  /// workspaces that don't use the scrolling layout.
  CyclePresetSize {
    /// Cycle towards smaller presets instead of larger ones.
    #[clap(long, default_value_t = false)]
    reverse: bool,
  },
  /// Cycles the layout used by a workspace (defaults to the focused
  /// workspace). See `WorkspaceLayout::ALL` for the cycle order.
  CycleLayout {
    #[clap(long, allow_hyphen_values = true)]
    workspace: Option<String>,
  },
  Focus(InvokeFocusCommand),
  Ignore,
  Move(InvokeMoveCommand),
  MoveWorkspace {
    #[clap(long)]
    direction: Direction,
  },
  Position(InvokePositionCommand),
  Resize(InvokeResizeCommand),
  Scroll {
    #[clap(long, required = true)]
    direction: Direction,

    #[clap(long, allow_hyphen_values = true)]
    amount: Option<LengthValue>,
  },
  UpdateWorkspaceConfig {
    #[clap(long, allow_hyphen_values = true)]
    workspace: Option<String>,
    #[clap(flatten)]
    new_config: InvokeUpdateWorkspaceConfig,
  },
  SetFloating {
    #[clap(long, default_missing_value = "true", require_equals = true, num_args = 0..=1)]
    shown_on_top: Option<bool>,

    #[clap(long, default_missing_value = "true", require_equals = true, num_args = 0..=1)]
    centered: Option<bool>,

    #[clap(long, allow_hyphen_values = true)]
    x_pos: Option<i32>,

    #[clap(long, allow_hyphen_values = true)]
    y_pos: Option<i32>,

    #[clap(long, allow_hyphen_values = true)]
    width: Option<LengthValue>,

    #[clap(long, allow_hyphen_values = true)]
    height: Option<LengthValue>,
  },
  SetFullscreen {
    #[clap(long, default_missing_value = "true", require_equals = true, num_args = 0..=1)]
    shown_on_top: Option<bool>,

    #[clap(long, default_missing_value = "true", require_equals = true, num_args = 0..=1)]
    maximized: Option<bool>,
  },
  SetLayout {
    #[clap(long, allow_hyphen_values = true)]
    workspace: Option<String>,

    #[clap(long, required = true)]
    layout: WorkspaceLayout,
  },
  SetMinimized,
  SetTiling,
  SetTitleBarVisibility {
    #[clap(required = true, value_enum)]
    visibility: TitleBarVisibility,
  },
  SetTransparency(SetTransparencyCommand),
  ShellExec {
    #[clap(long, action)]
    hide_window: bool,

    #[clap(required = true, trailing_var_arg = true)]
    command: Vec<String>,
  },
  // Reuse `InvokeResizeCommand` struct.
  Size(InvokeResizeCommand),
  ToggleFloating {
    #[clap(long, default_missing_value = "true", require_equals = true, num_args = 0..=1)]
    shown_on_top: Option<bool>,

    #[clap(long, default_missing_value = "true", require_equals = true, num_args = 0..=1)]
    centered: Option<bool>,
  },
  ToggleFullscreen {
    #[clap(long, default_missing_value = "true", require_equals = true, num_args = 0..=1)]
    shown_on_top: Option<bool>,

    #[clap(long, default_missing_value = "true", require_equals = true, num_args = 0..=1)]
    maximized: Option<bool>,
  },
  ToggleMinimized,
  ToggleTiling,
  ToggleTilingDirection,
  SetTilingDirection {
    #[clap(required = true)]
    tiling_direction: TilingDirection,
  },
  WmCycleFocus {
    #[clap(long, default_value_t = false)]
    omit_floating: bool,

    #[clap(long, default_value_t = false)]
    omit_fullscreen: bool,

    #[clap(long, default_value_t = true)]
    omit_minimized: bool,

    #[clap(long, default_value_t = false)]
    omit_tiling: bool,
  },
  WmDisableBindingMode {
    #[clap(long)]
    name: String,
  },
  WmEnableBindingMode {
    #[clap(long)]
    name: String,
  },
  WmExit,
  WmRedraw,
  WmReloadConfig,
  WmTogglePause,
}

impl InvokeCommand {
  /// The command line arguments that parse back into this command.
  ///
  /// IPC sends commands as an argument list instead of a single string,
  /// so that argument boundaries survive (e.g. a workspace name with
  /// spaces stays one argument).
  #[must_use]
  // LINT: One arm per command, to keep every command's arguments in one
  // place.
  #[allow(clippy::too_many_lines)]
  pub fn to_args(&self) -> Vec<String> {
    let mut args = Vec::new();

    match self {
      Self::AdjustBorders(command) => {
        args.push("adjust-borders".to_owned());
        push_length(&mut args, "--top", command.top.as_ref());
        push_length(&mut args, "--right", command.right.as_ref());
        push_length(&mut args, "--bottom", command.bottom.as_ref());
        push_length(&mut args, "--left", command.left.as_ref());
      }
      Self::CenterFocused => args.push("center-focused".to_owned()),
      Self::Close => args.push("close".to_owned()),
      Self::CyclePresetSize { reverse } => {
        args.push("cycle-preset-size".to_owned());
        push_flag(&mut args, "--reverse", *reverse);
      }
      Self::CycleLayout { workspace } => {
        args.push("cycle-layout".to_owned());
        push_value(&mut args, "--workspace", workspace.as_ref());
      }
      Self::Focus(command) => {
        args.push("focus".to_owned());
        push_direction(
          &mut args,
          "--direction",
          command.direction.as_ref(),
        );
        push_direction(
          &mut args,
          "--workspace-in-direction",
          command.workspace_in_direction.as_ref(),
        );
        push_value(&mut args, "--workspace", command.workspace.as_ref());
        push_value(
          &mut args,
          "--container-id",
          command.container_id.as_ref(),
        );
        push_value(&mut args, "--monitor", command.monitor.as_ref());
        push_flag(
          &mut args,
          "--next-active-workspace",
          command.next_active_workspace,
        );
        push_flag(
          &mut args,
          "--prev-active-workspace",
          command.prev_active_workspace,
        );
        push_flag(&mut args, "--next-workspace", command.next_workspace);
        push_flag(&mut args, "--prev-workspace", command.prev_workspace);
        push_flag(
          &mut args,
          "--next-active-workspace-on-monitor",
          command.next_active_workspace_on_monitor,
        );
        push_flag(
          &mut args,
          "--prev-active-workspace-on-monitor",
          command.prev_active_workspace_on_monitor,
        );
        push_flag(
          &mut args,
          "--recent-workspace",
          command.recent_workspace,
        );
      }
      Self::Ignore => args.push("ignore".to_owned()),
      Self::Move(command) => {
        args.push("move".to_owned());
        push_direction(
          &mut args,
          "--direction",
          command.direction.as_ref(),
        );
        push_direction(
          &mut args,
          "--workspace-in-direction",
          command.workspace_in_direction.as_ref(),
        );
        push_value(&mut args, "--workspace", command.workspace.as_ref());
        push_flag(
          &mut args,
          "--next-active-workspace",
          command.next_active_workspace,
        );
        push_flag(
          &mut args,
          "--prev-active-workspace",
          command.prev_active_workspace,
        );
        push_flag(&mut args, "--next-workspace", command.next_workspace);
        push_flag(&mut args, "--prev-workspace", command.prev_workspace);
        push_flag(
          &mut args,
          "--next-active-workspace-on-monitor",
          command.next_active_workspace_on_monitor,
        );
        push_flag(
          &mut args,
          "--prev-active-workspace-on-monitor",
          command.prev_active_workspace_on_monitor,
        );
        push_flag(
          &mut args,
          "--recent-workspace",
          command.recent_workspace,
        );
      }
      Self::MoveWorkspace { direction } => {
        args.push("move-workspace".to_owned());
        args.push("--direction".to_owned());
        args.push(direction_arg(direction));
      }
      Self::Position(command) => {
        args.push("position".to_owned());
        push_flag(&mut args, "--centered", command.centered);
        push_value(&mut args, "--x-pos", command.x_pos.as_ref());
        push_value(&mut args, "--y-pos", command.y_pos.as_ref());
      }
      Self::Resize(command) | Self::Size(command) => {
        args.push(
          match self {
            Self::Size(_) => "size",
            _ => "resize",
          }
          .to_owned(),
        );
        push_length(&mut args, "--width", command.width.as_ref());
        push_length(&mut args, "--height", command.height.as_ref());
      }
      Self::Scroll { direction, amount } => {
        args.push("scroll".to_owned());
        args.push("--direction".to_owned());
        args.push(direction_arg(direction));
        push_length(&mut args, "--amount", amount.as_ref());
      }
      Self::UpdateWorkspaceConfig {
        workspace,
        new_config,
      } => {
        args.push("update-workspace-config".to_owned());
        push_value(&mut args, "--workspace", workspace.as_ref());
        push_value(&mut args, "--name", new_config.name.as_ref());
        push_value(
          &mut args,
          "--display-name",
          new_config.display_name.as_ref(),
        );
        push_value(
          &mut args,
          "--bind-to-monitor",
          new_config.bind_to_monitor.as_ref(),
        );
        push_value(
          &mut args,
          "--keep-alive",
          new_config.keep_alive.as_ref(),
        );
      }
      Self::SetFloating {
        shown_on_top,
        centered,
        x_pos,
        y_pos,
        width,
        height,
      } => {
        args.push("set-floating".to_owned());
        push_switch(&mut args, "--shown-on-top", *shown_on_top);
        push_switch(&mut args, "--centered", *centered);
        push_value(&mut args, "--x-pos", x_pos.as_ref());
        push_value(&mut args, "--y-pos", y_pos.as_ref());
        push_length(&mut args, "--width", width.as_ref());
        push_length(&mut args, "--height", height.as_ref());
      }
      Self::SetFullscreen {
        shown_on_top,
        maximized,
      } => {
        args.push("set-fullscreen".to_owned());
        push_switch(&mut args, "--shown-on-top", *shown_on_top);
        push_switch(&mut args, "--maximized", *maximized);
      }
      Self::SetLayout { workspace, layout } => {
        args.push("set-layout".to_owned());
        push_value(&mut args, "--workspace", workspace.as_ref());
        args.push("--layout".to_owned());
        args.push(layout.name().to_owned());
      }
      Self::SetMinimized => args.push("set-minimized".to_owned()),
      Self::SetTiling => args.push("set-tiling".to_owned()),
      Self::SetTitleBarVisibility { visibility } => {
        args.push("set-title-bar-visibility".to_owned());
        args.push(
          match visibility {
            TitleBarVisibility::Shown => "shown",
            TitleBarVisibility::Hidden => "hidden",
          }
          .to_owned(),
        );
      }
      Self::SetTransparency(command) => {
        args.push("set-transparency".to_owned());
        if let Some(opacity) = &command.opacity {
          args.push("--opacity".to_owned());
          args.push(opacity.0.to_string());
        }
        if let Some(delta) = &command.opacity_delta {
          args.push("--opacity-delta".to_owned());
          args.push(delta_arg(delta));
        }
      }
      Self::ShellExec {
        hide_window,
        command,
      } => {
        args.push("shell-exec".to_owned());
        push_flag(&mut args, "--hide-window", *hide_window);
        // Everything after `--` is passed through untouched, even when
        // it looks like an option.
        args.push("--".to_owned());
        args.extend(command.iter().cloned());
      }
      Self::ToggleFloating {
        shown_on_top,
        centered,
      } => {
        args.push("toggle-floating".to_owned());
        push_switch(&mut args, "--shown-on-top", *shown_on_top);
        push_switch(&mut args, "--centered", *centered);
      }
      Self::ToggleFullscreen {
        shown_on_top,
        maximized,
      } => {
        args.push("toggle-fullscreen".to_owned());
        push_switch(&mut args, "--shown-on-top", *shown_on_top);
        push_switch(&mut args, "--maximized", *maximized);
      }
      Self::ToggleMinimized => args.push("toggle-minimized".to_owned()),
      Self::ToggleTiling => args.push("toggle-tiling".to_owned()),
      Self::ToggleTilingDirection => {
        args.push("toggle-tiling-direction".to_owned());
      }
      Self::SetTilingDirection { tiling_direction } => {
        args.push("set-tiling-direction".to_owned());
        args.push(
          match tiling_direction {
            TilingDirection::Horizontal => "horizontal",
            TilingDirection::Vertical => "vertical",
          }
          .to_owned(),
        );
      }
      Self::WmCycleFocus {
        omit_floating,
        omit_fullscreen,
        omit_minimized,
        omit_tiling,
      } => {
        args.push("wm-cycle-focus".to_owned());
        push_flag(&mut args, "--omit-floating", *omit_floating);
        push_flag(&mut args, "--omit-fullscreen", *omit_fullscreen);
        push_flag(&mut args, "--omit-minimized", *omit_minimized);
        push_flag(&mut args, "--omit-tiling", *omit_tiling);
      }
      Self::WmDisableBindingMode { name } => {
        args.push("wm-disable-binding-mode".to_owned());
        args.push("--name".to_owned());
        args.push(name.clone());
      }
      Self::WmEnableBindingMode { name } => {
        args.push("wm-enable-binding-mode".to_owned());
        args.push("--name".to_owned());
        args.push(name.clone());
      }
      Self::WmExit => args.push("wm-exit".to_owned()),
      Self::WmRedraw => args.push("wm-redraw".to_owned()),
      Self::WmReloadConfig => args.push("wm-reload-config".to_owned()),
      Self::WmTogglePause => args.push("wm-toggle-pause".to_owned()),
    }

    args
  }
}

/// Appends `flag value` when a value is set.
fn push_value<T: ToString + ?Sized>(
  args: &mut Vec<String>,
  flag: &str,
  value: Option<&T>,
) {
  if let Some(value) = value {
    args.push(flag.to_owned());
    args.push(value.to_string());
  }
}

/// Appends a flag when enabled.
fn push_flag(args: &mut Vec<String>, flag: &str, enabled: bool) {
  if enabled {
    args.push(flag.to_owned());
  }
}

/// Appends a boolean switch that clap parses without a value.
fn push_switch(args: &mut Vec<String>, flag: &str, value: Option<bool>) {
  match value {
    Some(true) => args.push(flag.to_owned()),
    Some(false) => args.push(format!("{flag}=false")),
    None => {}
  }
}

/// Appends a direction when set.
fn push_direction(
  args: &mut Vec<String>,
  flag: &str,
  value: Option<&Direction>,
) {
  if let Some(value) = value {
    args.push(flag.to_owned());
    args.push(direction_arg(value));
  }
}

/// Appends a length value when set.
fn push_length(
  args: &mut Vec<String>,
  flag: &str,
  value: Option<&LengthValue>,
) {
  if let Some(value) = value {
    args.push(flag.to_owned());
    args.push(length_value_arg(value));
  }
}

/// The command line representation of a length value.
fn length_value_arg(value: &LengthValue) -> String {
  match value.unit {
    LengthUnit::Pixel => format!("{}px", value.amount),
    LengthUnit::Percentage => {
      format!("{}%", format_percentage(value.amount))
    }
  }
}

/// Formats a fraction as a percentage, moving the decimal point instead
/// of multiplying by 100 (which would introduce float error).
fn format_percentage(amount: f32) -> String {
  shift_decimal(&amount.to_string(), 2)
}

/// Multiplies a plain decimal string by `10^places`.
fn shift_decimal(text: &str, places: usize) -> String {
  let (sign, text) = text
    .strip_prefix('-')
    .map_or(("", text), |rest| ("-", rest));
  let (int_part, frac_part) = text.split_once('.').unwrap_or((text, ""));

  let mut digits: Vec<char> =
    format!("{int_part}{frac_part}").chars().collect();
  let point = int_part.len() + places;

  while digits.len() < point {
    digits.push('0');
  }
  if digits.len() == point {
    digits.push('0');
  }

  let int_str: String = digits[..point].iter().collect();
  let frac_str: String = digits[point..].iter().collect();

  let int_str = int_str.trim_start_matches('0');
  let int_str = if int_str.is_empty() { "0" } else { int_str };
  let frac_str = frac_str.trim_end_matches('0');

  if frac_str.is_empty() {
    format!("{sign}{int_str}")
  } else {
    format!("{sign}{int_str}.{frac_str}")
  }
}

/// The command line representation of an opacity delta.
fn delta_arg(delta: &Delta<OpacityValue>) -> String {
  let sign = if delta.is_negative { '-' } else { '+' };
  format!("{sign}{}", delta.inner.0)
}

/// The command line representation of a direction.
fn direction_arg(direction: &Direction) -> String {
  match direction {
    Direction::Left => "left",
    Direction::Right => "right",
    Direction::Up => "up",
    Direction::Down => "down",
  }
  .to_owned()
}

impl Serialize for InvokeCommand {
  /// Serializes as the argument list accepted by [`InvokeCommand`]'s
  /// parser, so that serialization and deserialization are symmetric.
  fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
  where
    S: Serializer,
  {
    self.to_args().serialize(serializer)
  }
}

impl<'de> Deserialize<'de> for InvokeCommand {
  fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
  where
    D: Deserializer<'de>,
  {
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum InvokeCommandRepr {
      /// Argument list, as sent over IPC.
      Args(Vec<String>),
      /// Single command line, as written in the user config.
      Command(String),
    }

    let args = match InvokeCommandRepr::deserialize(deserializer)? {
      InvokeCommandRepr::Args(args) => args,
      InvokeCommandRepr::Command(unparsed) => {
        unparsed.split_whitespace().map(str::to_owned).collect()
      }
    };

    // Clap expects an array of string slices where the first argument is
    // the binary name/path.
    InvokeCommand::try_parse_from(iter::once(String::new()).chain(args))
      .map_err(|err| {
        // Format the error message and remove the "error: " prefix.
        let err_msg = err.apply::<KindFormatter>().to_string();
        serde::de::Error::custom(err_msg.trim_start_matches("error: "))
      })
  }
}

#[derive(Clone, Debug, PartialEq, Serialize, ValueEnum)]
#[clap(rename_all = "snake_case")]
#[serde(rename_all = "snake_case")]
pub enum TitleBarVisibility {
  Shown,
  Hidden,
}

#[derive(Args, Clone, Debug, PartialEq, Serialize)]
#[group(required = true, multiple = true)]
pub struct InvokeAdjustBordersCommand {
  #[clap(long, allow_hyphen_values = true)]
  pub top: Option<LengthValue>,

  #[clap(long, allow_hyphen_values = true)]
  pub right: Option<LengthValue>,

  #[clap(long, allow_hyphen_values = true)]
  pub bottom: Option<LengthValue>,

  #[clap(long, allow_hyphen_values = true)]
  pub left: Option<LengthValue>,
}

#[derive(Args, Clone, Debug, PartialEq, Serialize)]
#[group(required = true, multiple = false)]
#[allow(clippy::struct_excessive_bools)]
pub struct InvokeFocusCommand {
  #[clap(long)]
  pub direction: Option<Direction>,

  #[clap(long)]
  pub container_id: Option<Uuid>,

  #[clap(long)]
  pub workspace_in_direction: Option<Direction>,

  #[clap(long)]
  pub workspace: Option<String>,

  #[clap(long)]
  pub monitor: Option<usize>,

  #[clap(long)]
  pub next_active_workspace: bool,

  #[clap(long)]
  pub prev_active_workspace: bool,

  #[clap(long)]
  pub next_workspace: bool,

  #[clap(long)]
  pub prev_workspace: bool,

  #[clap(long)]
  pub next_active_workspace_on_monitor: bool,

  #[clap(long)]
  pub prev_active_workspace_on_monitor: bool,

  #[clap(long)]
  pub recent_workspace: bool,
}

#[derive(Args, Clone, Debug, PartialEq, Serialize)]
#[group(required = true, multiple = false)]
#[allow(clippy::struct_excessive_bools)]
pub struct InvokeMoveCommand {
  /// Direction to move the window.
  #[clap(long)]
  pub direction: Option<Direction>,

  /// Move window to workspace in specified direction.
  #[clap(long)]
  pub workspace_in_direction: Option<Direction>,

  /// Name of workspace to move the window.
  #[clap(long)]
  pub workspace: Option<String>,

  #[clap(long)]
  pub next_active_workspace: bool,

  #[clap(long)]
  pub prev_active_workspace: bool,

  #[clap(long)]
  pub next_workspace: bool,

  #[clap(long)]
  pub prev_workspace: bool,

  #[clap(long)]
  pub next_active_workspace_on_monitor: bool,

  #[clap(long)]
  pub prev_active_workspace_on_monitor: bool,

  #[clap(long)]
  pub recent_workspace: bool,
}

#[derive(Args, Clone, Debug, PartialEq, Serialize)]
#[group(required = true, multiple = true)]
pub struct InvokeResizeCommand {
  #[clap(long, allow_hyphen_values = true)]
  pub width: Option<LengthValue>,

  #[clap(long, allow_hyphen_values = true)]
  pub height: Option<LengthValue>,
}

#[derive(Args, Clone, Debug, PartialEq, Serialize)]
#[group(required = true, multiple = true)]
pub struct SetTransparencyCommand {
  #[clap(long)]
  pub opacity: Option<OpacityValue>,

  #[clap(long, allow_hyphen_values = true)]
  pub opacity_delta: Option<Delta<OpacityValue>>,
}

#[derive(Args, Clone, Debug, PartialEq, Serialize)]
#[group(required = true, multiple = true)]
pub struct InvokePositionCommand {
  #[clap(long, action)]
  pub centered: bool,

  #[clap(long, allow_hyphen_values = true)]
  pub x_pos: Option<i32>,

  #[clap(long, allow_hyphen_values = true)]
  pub y_pos: Option<i32>,
}

#[derive(Args, Clone, Debug, PartialEq, Serialize)]
#[group(required = true, multiple = true)]
pub struct InvokeUpdateWorkspaceConfig {
  #[clap(long, allow_hyphen_values = true)]
  pub name: Option<String>,

  #[clap(long, allow_hyphen_values = true)]
  pub display_name: Option<String>,

  #[clap(long)]
  pub bind_to_monitor: Option<u32>,

  #[clap(long)]
  pub keep_alive: Option<bool>,
}

#[cfg(test)]
mod tests {
  use super::*;

  /// Parses a command string the same way keybinding and IPC commands are
  /// parsed (i.e. clap args split on whitespace, with a leading dummy
  /// binary name).
  fn parse_command(unparsed: &str) -> InvokeCommand {
    InvokeCommand::try_parse_from(
      iter::once("").chain(unparsed.split_whitespace()),
    )
    .unwrap()
  }

  /// Read commands need the least permission, window commands more, and
  /// launching a process the most.
  #[test]
  fn classifies_commands_by_required_permission() {
    let read =
      AppCommand::try_parse_from(["glidewm", "query", "focused"]).unwrap();
    assert_eq!(read.required_permission(), IpcPermission::ReadOnly);

    let sub = AppCommand::try_parse_from([
      "glidewm",
      "sub",
      "--events",
      "focus_changed",
    ])
    .unwrap();
    assert_eq!(sub.required_permission(), IpcPermission::ReadOnly);

    let window = AppCommand::try_parse_from([
      "glidewm",
      "command",
      "set-tiling-direction",
      "horizontal",
    ])
    .unwrap();
    assert_eq!(window.required_permission(), IpcPermission::WindowControl);

    let exec = AppCommand::try_parse_from([
      "glidewm",
      "command",
      "shell-exec",
      "--",
      "notepad.exe",
    ])
    .unwrap();
    assert_eq!(exec.required_permission(), IpcPermission::ShellExec);
  }

  #[test]
  fn parses_set_layout_command() {
    assert_eq!(
      parse_command("set-layout --layout scrolling"),
      InvokeCommand::SetLayout {
        workspace: None,
        layout: WorkspaceLayout::Scrolling,
      }
    );

    assert_eq!(
      parse_command("set-layout --layout tiling --workspace 2"),
      InvokeCommand::SetLayout {
        workspace: Some("2".to_string()),
        layout: WorkspaceLayout::Tiling,
      }
    );
  }

  #[test]
  fn parses_cycle_layout_command() {
    assert_eq!(
      parse_command("cycle-layout"),
      InvokeCommand::CycleLayout { workspace: None }
    );

    assert_eq!(
      parse_command("cycle-layout --workspace 2"),
      InvokeCommand::CycleLayout {
        workspace: Some("2".to_string()),
      }
    );
  }

  #[test]
  fn parses_scrolling_layout_commands() {
    assert_eq!(
      parse_command("center-focused"),
      InvokeCommand::CenterFocused
    );

    assert_eq!(
      parse_command("cycle-preset-size"),
      InvokeCommand::CyclePresetSize { reverse: false }
    );

    assert_eq!(
      parse_command("cycle-preset-size --reverse"),
      InvokeCommand::CyclePresetSize { reverse: true }
    );
  }

  #[test]
  fn parses_scroll_command() {
    assert_eq!(
      parse_command("scroll --direction left"),
      InvokeCommand::Scroll {
        direction: Direction::Left,
        amount: None,
      }
    );

    assert_eq!(
      parse_command("scroll --direction right --amount 15%"),
      InvokeCommand::Scroll {
        direction: Direction::Right,
        amount: Some(LengthValue {
          amount: 0.15,
          unit: wm_platform::LengthUnit::Percentage,
        }),
      }
    );
  }

  /// Commands survive a JSON round-trip, including arguments that
  /// contain spaces or that look like flags.
  #[test]
  fn commands_round_trip_through_json() {
    for args in [
      vec!["focus", "--workspace", "My Workspace"],
      vec!["focus", "--monitor", "1"],
      vec!["scroll", "--direction", "right", "--amount", "15%"],
      vec!["scroll", "--direction", "left", "--amount", "20px"],
      vec!["set-layout", "--layout", "bsp", "--workspace", "2"],
      vec![
        "set-floating",
        "--shown-on-top=false",
        "--centered",
        "--width",
        "40%",
        "--x-pos",
        "-100",
      ],
      vec!["move-workspace", "--direction", "left"],
      vec!["shell-exec", "--hide-window", "--", "cmd", "/c", "echo hi"],
      vec![
        "set-transparency",
        "--opacity",
        "0.75",
        "--opacity-delta",
        "-0.25",
      ],
      vec!["wm-enable-binding-mode", "--name", "resize"],
      vec!["set-title-bar-visibility", "hidden"],
      vec!["set-tiling-direction", "horizontal"],
      vec!["wm-cycle-focus", "--omit-floating"],
      vec!["adjust-borders", "--top", "10px", "--left", "-5px"],
      vec!["cycle-preset-size", "--reverse"],
    ] {
      let command = InvokeCommand::try_parse_from(
        iter::once("").chain(args.iter().copied()),
      )
      .unwrap();

      let json = serde_json::to_string(&command).unwrap();
      let decoded: InvokeCommand = serde_json::from_str(&json).unwrap();

      assert_eq!(
        decoded, command,
        "Failed to round-trip {args:?}: {json}"
      );
    }
  }

  /// The user config keeps accepting commands as plain strings.
  #[test]
  fn parses_command_strings_from_yaml() {
    let commands: Vec<InvokeCommand> = serde_yaml::from_str(
      "- 'wm-toggle-pause'\n- 'focus --workspace 2'\n",
    )
    .unwrap();

    assert_eq!(commands[0], InvokeCommand::WmTogglePause);
    assert!(matches!(
      &commands[1],
      InvokeCommand::Focus(command) if command.workspace.as_deref() == Some("2")
    ));
  }
}
