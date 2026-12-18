//! Window animations.
//!
//! Windows are animated via live compositor thumbnails rather than by
//! moving the real windows frame by frame: an animated window is hidden
//! (cloaked) and moved to its final position in one step, while a worker
//! thread animates the window's thumbnail on a click-through overlay
//! (see `worker` for the protocol). Once the animation ends, the window
//! is shown again underneath its thumbnail and the thumbnail is removed.
//!
//! This keeps animations smooth regardless of how fast applications
//! process position updates, and real windows never visibly jump.
//!
//! The main thread (this module) decides which windows are animated
//! during the redraw pass (see `planner`), and is the only writer of the
//! cloak state of windows that it animates.
//!
//! Animations require the `cloak` hide method: windows hidden by other
//! methods aren't drawn by the compositor, so they have no thumbnail to
//! animate.
//!
//! # Failure handling
//!
//! The worker is a separate thread, and windows are hidden while it
//! animates them, so the main thread never relies on it alone:
//!
//! - If a command can't be delivered (the worker died), the worker is
//!   disabled, and every animation in flight is abandoned: the windows it
//!   hid are shown again and queued for a redraw (see
//!   `Animations::take_abandoned`).
//! - Every animation has a deadline by which the worker must have reported
//!   progress. Animations that miss it are abandoned the same way (see
//!   `Animations::expire_stalled`).
//!
//! # Limitations
//!
//! Thumbnails are drawn on a topmost overlay, so animated windows are
//! drawn above other topmost windows that were raised before the overlay
//! (e.g. the taskbar) while they animate.

mod bezier;
mod diagnostics;
mod geometry;
mod planner;
mod timeline;
mod worker;

use std::{
  collections::{HashMap, HashSet},
  sync::mpsc::Sender,
  time::{Duration, Instant},
};

use tokio::sync::mpsc::{self, UnboundedReceiver};
use uuid::Uuid;
use wm_common::{
  DisplayState, HideMethod, WindowOpenAnimationStyle, WindowState,
};
use wm_platform::{Rect, WindowId, WindowZOrder};

use self::{
  geometry::SwitchDirection,
  planner::{PlanInput, Start, SwitchRole, Target, Visibility},
  timeline::{Frame, Timing},
  worker::{BeginRequest, StartFrame, WorkerCommand},
};
use crate::{
  layouts::WindowPlacement,
  models::{Monitor, WindowContainer, Workspace},
  traits::{CommonGetters, WindowGetters},
  user_config::UserConfig,
};

/// A switch of the displayed workspace on a monitor.
#[derive(Clone, Copy, Debug)]
pub struct WorkspaceSwitch {
  /// ID of the workspace that was displayed before the switch.
  from: Uuid,

  /// ID of the workspace that's now displayed.
  to: Uuid,

  /// Direction of the switch in the monitor's workspace order.
  direction: SwitchDirection,
}

/// The displayed workspace of a monitor as of a sync pass.
///
/// Kept between passes so that a switch can be resolved after the
/// workspace that was displayed is gone (e.g. an empty workspace that
/// `focus_workspace` destroys before the sync pass runs).
#[derive(Clone, Debug)]
struct DisplayedWorkspace {
  /// ID of the displayed workspace.
  id: Uuid,

  /// Config name of the displayed workspace (`WorkspaceConfig::name`,
  /// not its display name).
  config_name: String,

  /// Order of the monitor's workspaces as of the sync pass.
  order: Vec<Uuid>,
}

/// Update emitted by the animation worker for the main thread to apply
/// (see `Animations::apply_update`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AnimationUpdate {
  /// The thumbnail covers the visible window, so the window can be
  /// hidden and moved to its final position.
  Covered { window_id: Uuid, sequence: u64 },

  /// The animation ended with the window visible, so the window can be
  /// shown underneath its thumbnail.
  Finished { window_id: Uuid, sequence: u64 },

  /// The animation is over and its thumbnail was removed.
  Removed { window_id: Uuid, sequence: u64 },

  /// The animation couldn't continue and its thumbnail was removed. The
  /// window's final state must be applied without animating it.
  Aborted { window_id: Uuid, sequence: u64 },
}

impl AnimationUpdate {
  /// ID of the animated window.
  #[must_use]
  pub fn window_id(&self) -> Uuid {
    match self {
      Self::Covered { window_id, .. }
      | Self::Finished { window_id, .. }
      | Self::Removed { window_id, .. }
      | Self::Aborted { window_id, .. } => *window_id,
    }
  }

  /// Sequence number of the animation.
  fn sequence(&self) -> u64 {
    match self {
      Self::Covered { sequence, .. }
      | Self::Finished { sequence, .. }
      | Self::Removed { sequence, .. }
      | Self::Aborted { sequence, .. } => *sequence,
    }
  }
}

/// How the redraw pass handles a window.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Ownership {
  /// The window isn't animated: the redraw pass positions it and applies
  /// its visibility as usual.
  None,

  /// The window is animated and hidden: the redraw pass positions it,
  /// but leaves its visibility to the animation.
  PositionOnly,

  /// The window is animated and still visible: it's positioned once its
  /// thumbnail covers it (see `AnimationUpdate::Covered`). The redraw
  /// pass leaves it alone.
  Deferred,
}

/// Position to apply to a window once its thumbnail covers it.
#[derive(Clone, Debug)]
pub struct DeferredPosition {
  pub rect: Rect,
  pub z_order: WindowZOrder,
}

/// What the caller of `Animations::apply_update` needs to do.
#[derive(Debug, Default)]
pub struct UpdateOutcome {
  /// Position to apply to the window.
  pub position: Option<DeferredPosition>,

  /// Whether the window needs to be redrawn (e.g. to apply its final
  /// state after an aborted animation).
  pub needs_redraw: bool,
}

/// A window's transition during a redraw pass.
pub struct RedrawInput<'a> {
  pub placement: &'a WindowPlacement,
  pub previous_display_state: &'a DisplayState,

  /// Whether the window itself is shown after the redraw. Unlike the
  /// placement, this is `true` for windows that are parked off-screen.
  pub is_visible: bool,

  pub switches: &'a HashMap<Uuid, WorkspaceSwitch>,
  pub z_order: &'a WindowZOrder,

  /// Viewport of the window's workspace, which windows scrolling into or
  /// out of view are clipped to.
  pub viewport: Option<Rect>,
}

/// Phase of an animation, as seen by the main thread.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SlotPhase {
  /// Waiting for the thumbnail to cover the visible window.
  Covering,

  /// The window is hidden and its thumbnail is animating.
  Running,

  /// The window was shown again; waiting for its thumbnail to be
  /// removed.
  Revealing,
}

/// Time that the worker is given on top of the expected duration of an
/// animation phase to report progress, before the main thread gives up on
/// the animation.
///
/// Exceeds the sum of the worker's own timeouts, which it reports as
/// aborted animations first.
const STALL_GRACE: Duration = Duration::from_secs(2);

/// An animation in flight, as seen by the main thread.
#[derive(Debug)]
struct Slot {
  sequence: u64,
  handle: WindowId,
  phase: SlotPhase,
  target: Target,

  /// When the animation is given up on if the worker hasn't reported
  /// progress by then (see `Slot::deadline_for`).
  deadline: Instant,

  /// Position to apply once the thumbnail covers the window.
  deferred_position: Option<DeferredPosition>,

  /// Whether the window is shown once its thumbnail is removed, although
  /// the animation ends out of view (e.g. a window that's parked
  /// off-screen when it's scrolled out of view).
  reveal_on_removal: bool,
}

impl Slot {
  /// When an animation that enters `phase` at `now` is given up on.
  ///
  /// A running animation is expected to take as long as its tween, and
  /// other phases only wait for a single step of the worker.
  fn deadline_for(
    phase: SlotPhase,
    target: &Target,
    now: Instant,
  ) -> Instant {
    match phase {
      SlotPhase::Running => now + target.timing.duration + STALL_GRACE,
      SlotPhase::Covering | SlotPhase::Revealing => now + STALL_GRACE,
    }
  }

  /// Whether the window is hidden by the animation and must be shown
  /// again if the animation is abandoned.
  ///
  /// Windows that are hidden for good are left to the redraw, which hides
  /// them again.
  fn must_uncloak_when_abandoned(&self) -> bool {
    self.phase != SlotPhase::Covering
      && (self.target.end_visible || self.reveal_on_removal)
  }
}

/// Animation state managed on the main thread.
pub struct Animations {
  /// Animations in flight, keyed by window ID.
  slots: HashMap<Uuid, Slot>,

  /// Windows that are animated when they're first shown, populated when
  /// a window is managed.
  pending_open: HashSet<Uuid>,

  /// Windows that were cloaked when they were managed, so that they
  /// can't flash in place before their open animation starts. Keyed by
  /// window ID.
  cloaked_for_open: HashMap<Uuid, WindowId>,

  /// Windows that were scrolled out of the viewport of their workspace
  /// as of their last redraw, along with where they appeared (clamped
  /// just beyond the viewport's edge).
  scrolled_out: HashMap<Uuid, Rect>,

  /// Windows whose next redraw must not be animated (e.g. after an
  /// aborted animation).
  suppressed: HashSet<Uuid>,

  /// The displayed workspace of each monitor as of the last sync pass.
  /// Used to detect workspace switches.
  displayed_workspaces: HashMap<Uuid, DisplayedWorkspace>,

  /// Whether the current sync pass is the first one. Windows that exist
  /// when the WM starts are tiled without animating them.
  is_initial_pass: bool,

  /// Number of the current sync pass. Animations begun in the same pass
  /// form a group whose tweens start together.
  sync_pass: u64,

  /// Sequence number for the next animation.
  next_sequence: u64,

  /// Command sender for the animation worker. `None` if animations aren't
  /// supported on this platform, the worker failed to start, or it died.
  worker_tx: Option<Sender<WorkerCommand>>,

  /// Windows whose animation was given up on by the engine itself (the
  /// worker died or stalled), and that must be redrawn to apply their
  /// final state.
  abandoned: Vec<Uuid>,

  /// Cloaks or uncloaks a window. Replaced in tests.
  cloak: CloakFn,

  /// Current time. Replaced in tests.
  now: fn() -> Instant,
}

/// Function that cloaks (`true`) or uncloaks (`false`) a window.
type CloakFn = fn(WindowId, bool) -> anyhow::Result<()>;

impl Animations {
  /// Creates the animation engine, along with the receiver for updates
  /// from the animation worker.
  ///
  /// Updates must be applied via
  /// `WindowManager::process_animation_update`.
  #[must_use]
  pub fn new() -> (Self, UnboundedReceiver<AnimationUpdate>) {
    let (update_tx, update_rx) = mpsc::unbounded_channel();

    #[cfg(target_os = "windows")]
    let worker_tx = worker::spawn(update_tx);

    #[cfg(not(target_os = "windows"))]
    let worker_tx = {
      let _ = update_tx;
      None
    };

    let mut animations = Self::disabled();
    animations.worker_tx = worker_tx;

    (animations, update_rx)
  }

  /// Creates a disabled engine, for tests and unsupported platforms.
  #[must_use]
  pub fn disabled() -> Self {
    Self {
      slots: HashMap::new(),
      pending_open: HashSet::new(),
      cloaked_for_open: HashMap::new(),
      scrolled_out: HashMap::new(),
      suppressed: HashSet::new(),
      displayed_workspaces: HashMap::new(),
      is_initial_pass: true,
      sync_pass: 0,
      next_sequence: 0,
      worker_tx: None,
      abandoned: Vec::new(),
      cloak: set_cloaked,
      now: Instant::now,
    }
  }

  /// Whether animations are enabled in the config and supported with the
  /// current config and platform.
  fn is_available(&self, config: &UserConfig) -> bool {
    self.worker_tx.is_some()
      && config.value.general.animations.enabled
      && config.value.general.hide_method == HideMethod::Cloak
  }

  /// Logs a warning if animations are enabled in the config, but can't
  /// be used with it.
  pub fn warn_if_unsupported(config: &UserConfig) {
    let general = &config.value.general;

    if general.animations.enabled
      && general.hide_method != HideMethod::Cloak
    {
      tracing::warn!(
        "Window animations require `general.hide_method: 'cloak'` and \
         are disabled."
      );
    }
  }

  /// Marks a window to be animated when it's first shown. Used for the
  /// window open animation.
  ///
  /// Windows that exist when the WM starts aren't animated, so this is a
  /// no-op until the first sync pass has completed.
  pub fn mark_pending_open(
    &mut self,
    window: &WindowContainer,
    config: &UserConfig,
  ) {
    if self.displayed_workspaces.is_empty() {
      return;
    }

    let open_config = &config.value.general.animations.window_open;

    // Apps are allowed to ignore position updates while fullscreen (e.g.
    // games), so fullscreen windows aren't animated on open. Windows that
    // an external tool animates open are left to that tool.
    let will_animate = self.is_available(config)
      && !is_cloaked_by_external_animation(&window.native())
      && !matches!(
        window.state(),
        WindowState::Minimized | WindowState::Fullscreen(_)
      )
      && open_config.style != WindowOpenAnimationStyle::None
      && open_config.duration_ms > 0;

    if !will_animate {
      return;
    }

    // Cloak the window until its open animation starts, so that it can't
    // flash in place in the meantime.
    if let Err(err) = (self.cloak)(window.native().id(), true) {
      tracing::warn!(
        "Failed to cloak window for its open animation: {err}"
      );
      return;
    }

    self.pending_open.insert(window.id());
    self
      .cloaked_for_open
      .insert(window.id(), window.native().id());
  }

  /// Detects workspace switches on each monitor and records the
  /// workspaces that are now displayed.
  ///
  /// Must be called on every sync pass before windows are redrawn. The
  /// first pass for a monitor (e.g. at startup) reports no switch.
  ///
  /// `config` provides the workspace order that switch directions are
  /// resolved against when the workspace that was displayed no longer
  /// exists (e.g. an empty workspace that was destroyed before the pass).
  pub fn detect_switches(
    &mut self,
    monitors: &[Monitor],
    config: &UserConfig,
  ) -> HashMap<Uuid, WorkspaceSwitch> {
    self.is_initial_pass = self.displayed_workspaces.is_empty();
    self.sync_pass += 1;

    let mut switches = HashMap::new();

    for monitor in monitors {
      let Some(workspace) = monitor.displayed_workspace() else {
        continue;
      };

      let config_name = workspace.config().name;

      let order = monitor
        .children()
        .iter()
        .map(CommonGetters::id)
        .collect::<Vec<_>>();

      let previous = self.displayed_workspaces.insert(
        monitor.id(),
        DisplayedWorkspace {
          id: workspace.id(),
          config_name: config_name.clone(),
          order: order.clone(),
        },
      );

      let Some(previous) =
        previous.filter(|previous| previous.id != workspace.id())
      else {
        continue;
      };

      let direction =
        switch_direction(config, &workspace, &order, &previous);

      if direction == SwitchDirection::Unknown {
        tracing::debug!(
          "Unknown direction for workspace switch on monitor {} \
           ({} -> {}); skipping automatic slide.",
          monitor.id(),
          previous.config_name,
          config_name
        );
      }

      switches.insert(
        monitor.id(),
        WorkspaceSwitch {
          from: previous.id,
          to: workspace.id(),
          direction,
        },
      );
    }

    // Drop snapshots of monitors that are no longer attached.
    self.displayed_workspaces.retain(|monitor_id, _| {
      monitors.iter().any(|monitor| monitor.id() == *monitor_id)
    });

    switches
  }

  /// Decides how a window is animated during the redraw pass, and starts
  /// or redirects its animation accordingly.
  ///
  /// Must be called for every redrawn window, after its display state
  /// transitioned. Returns how the redraw pass must handle the window.
  pub fn plan_redraw(
    &mut self,
    window: &WindowContainer,
    input: &RedrawInput,
    config: &UserConfig,
  ) -> Ownership {
    let window_id = window.id();

    let scrolled_out_rect = if input.placement.is_scrolled_out {
      self
        .scrolled_out
        .insert(window_id, input.placement.rect.clone())
    } else {
      self.scrolled_out.remove(&window_id)
    };

    let is_opening = self.pending_open.remove(&window_id);
    let is_suppressed = self.suppressed.remove(&window_id);

    let can_animate = !is_suppressed
      && !self.is_initial_pass
      && self.is_available(config)
      && window.state() != WindowState::Minimized
      && window.active_drag().is_none()
      && !is_cloaked_by_external_animation(&window.native());

    let plan_input = can_animate
      .then(|| {
        self.plan_input(window, input, is_opening, scrolled_out_rect)
      })
      .flatten();

    let Some(plan_input) = plan_input else {
      self.stop(window_id);
      return Ownership::None;
    };

    // A window that's being revealed is already shown at its previous
    // target. It's left alone unless it's going somewhere else.
    if let Some(slot) = self.slots.get(&window_id) {
      if slot.phase == SlotPhase::Revealing {
        if slot.target.to.rect == plan_input.target_rect
          && slot.target.end_visible == plan_input.after.is_visible
        {
          return Ownership::Deferred;
        }

        self.stop(window_id);
        return self.plan_redraw_with(window, input, config, is_opening);
      }
    }

    let plan =
      planner::plan(&plan_input, &config.value.general.animations);

    if self.slots.contains_key(&window_id) {
      return self.retarget(window_id, &plan_input, plan, input, config);
    }

    let Some(plan) = plan else {
      // A window that was cloaked for an open animation that doesn't
      // play gets its visibility applied by the redraw pass.
      self.cloaked_for_open.remove(&window_id);
      return Ownership::None;
    };

    self.start(window, plan, input, is_opening)
  }

  /// Plans a redraw for a window whose revealing animation was just
  /// stopped, from where the window now is.
  fn plan_redraw_with(
    &mut self,
    window: &WindowContainer,
    input: &RedrawInput,
    config: &UserConfig,
    is_opening: bool,
  ) -> Ownership {
    let Some(plan_input) =
      self.plan_input(window, input, is_opening, None)
    else {
      return Ownership::None;
    };

    match planner::plan(&plan_input, &config.value.general.animations) {
      Some(plan) => self.start(window, plan, input, is_opening),
      None => Ownership::None,
    }
  }

  /// Describes a window's transition for the planner.
  ///
  /// `scrolled_out_rect` is where the window appeared if it was scrolled
  /// out of view before the redraw. Returns `None` if the window has no
  /// workspace or monitor.
  fn plan_input(
    &self,
    window: &WindowContainer,
    input: &RedrawInput,
    is_opening: bool,
    scrolled_out_rect: Option<Rect>,
  ) -> Option<PlanInput> {
    let was_scrolled_out = scrolled_out_rect.is_some();

    let workspace = window.workspace()?;
    let monitor = window.monitor()?;

    let switch_role =
      input.switches.get(&monitor.id()).and_then(|switch| {
        if workspace.id() == switch.to {
          Some(SwitchRole::Entering {
            direction: switch.direction,
          })
        } else if workspace.id() == switch.from {
          Some(SwitchRole::Leaving {
            direction: switch.direction,
          })
        } else {
          None
        }
      });

    let slot = self.slots.get(&window.id());

    // An animated window is where its animation is heading. A window
    // that's opening was cloaked when it was managed, so it was never
    // visible.
    let (was_visible, current_rect) = match slot {
      Some(slot) => (slot.target.end_visible, slot.target.to.rect.clone()),
      None => (
        !is_opening
          && !was_scrolled_out
          && matches!(
            input.previous_display_state,
            DisplayState::Shown | DisplayState::Showing
          ),
        scrolled_out_rect.unwrap_or_else(|| positioned_frame(window)),
      ),
    };

    let will_be_visible = !input.placement.is_scrolled_out
      && matches!(
        window.display_state(),
        DisplayState::Shown | DisplayState::Showing
      );

    Some(PlanInput {
      is_opening,
      switch_role,
      before: Visibility {
        is_visible: was_visible,
        is_scrolled_out: was_scrolled_out,
      },
      after: Visibility {
        is_visible: will_be_visible,
        is_scrolled_out: input.placement.is_scrolled_out,
      },
      current_rect,
      target_rect: input.placement.rect.clone(),
      viewport: input.viewport.clone(),
      monitor_bounds: monitor.native_properties().bounds,
      monitor_work_area: monitor.native_properties().working_area,
    })
  }

  /// Starts a new animation for a window.
  fn start(
    &mut self,
    window: &WindowContainer,
    plan: planner::Plan,
    input: &RedrawInput,
    is_opening: bool,
  ) -> Ownership {
    let window_id = window.id();
    let handle = window.native().id();

    let (start, phase, ownership) = match plan.start {
      Start::Cover => {
        (StartFrame::Cover, SlotPhase::Covering, Ownership::Deferred)
      }
      Start::Hidden { from } => {
        // The window must already be hidden: windows that are opening
        // were cloaked when they were managed, and windows of hidden
        // workspaces or scrolled out of view are cloaked by the hide
        // method.
        if is_opening && !self.cloaked_for_open.contains_key(&window_id) {
          return Ownership::None;
        }

        // Windows that are parked off-screen are shown, so they're hidden
        // before being moved into place.
        let is_shown = !is_opening
          && matches!(
            input.previous_display_state,
            DisplayState::Shown | DisplayState::Showing
          );

        if is_shown {
          if let Err(err) = (self.cloak)(handle, true) {
            tracing::warn!("Failed to cloak window for animation: {err}");
            return Ownership::None;
          }
        }

        let start = StartFrame::Hidden {
          from,
          settle: input.placement.window_rect().clone(),
        };

        (start, SlotPhase::Running, Ownership::PositionOnly)
      }
    };

    // The animation takes over the cloak of an opening window.
    self.cloaked_for_open.remove(&window_id);

    let sequence = self.next_sequence;
    self.next_sequence += 1;

    tracing::debug!("Animating window: {window}");

    let is_delivered = self.send(WorkerCommand::Begin(BeginRequest {
      window_id,
      sequence,
      handle,
      group: self.sync_pass,
      requested_at: (self.now)(),
      start,
      target: plan.target.clone(),
    }));

    // Without a worker, the redraw pass that this is part of applies the
    // window's final state (including its visibility) without animating.
    if !is_delivered {
      return Ownership::None;
    }

    let deferred_position =
      (phase == SlotPhase::Covering).then(|| DeferredPosition {
        rect: input.placement.window_rect().clone(),
        z_order: input.z_order.clone(),
      });

    let reveal_on_removal = !plan.target.end_visible && input.is_visible;

    let deadline = Slot::deadline_for(phase, &plan.target, (self.now)());

    self.slots.insert(
      window_id,
      Slot {
        sequence,
        handle,
        phase,
        target: plan.target,
        deadline,
        deferred_position,
        reveal_on_removal,
      },
    );

    ownership
  }

  /// Redirects the animation in flight for a window to its new
  /// placement.
  fn retarget(
    &mut self,
    window_id: Uuid,
    plan_input: &PlanInput,
    plan: Option<planner::Plan>,
    input: &RedrawInput,
    config: &UserConfig,
  ) -> Ownership {
    // Transitions that wouldn't be animated on their own (e.g. the
    // window being moved to a hidden workspace) still continue the
    // animation in flight, so that the window doesn't snap.
    let target = plan.map_or_else(
      || {
        let move_config = &config.value.general.animations.window_move;
        let rect = plan_input.target_rect.clone();

        Target {
          to: if plan_input.after.is_visible {
            Frame::opaque(rect)
          } else {
            Frame::transparent(rect)
          },
          clip: None,
          timing: Timing::from_config(
            move_config.duration_ms,
            &move_config.curve,
          ),
          end_visible: plan_input.after.is_visible,
        }
      },
      |plan| plan.target,
    );

    let Some(slot) = self.slots.get_mut(&window_id) else {
      return Ownership::None;
    };

    if slot.target.to != target.to
      || slot.target.end_visible != target.end_visible
    {
      tracing::debug!("Retargeting window animation (id={window_id}).");

      let sequence = slot.sequence;
      slot.target = target.clone();
      slot.deadline =
        Slot::deadline_for(slot.phase, &slot.target, (self.now)());

      self.send(WorkerCommand::Retarget {
        window_id,
        sequence,
        target,
        window_rect: input.placement.window_rect().clone(),
      });
    }

    // The slot is gone if the worker turned out to be dead. The redraw
    // pass applies the window's final state then.
    let Some(slot) = self.slots.get_mut(&window_id) else {
      return Ownership::None;
    };

    slot.reveal_on_removal = !slot.target.end_visible && input.is_visible;

    match slot.phase {
      SlotPhase::Covering => {
        slot.deferred_position = Some(DeferredPosition {
          rect: input.placement.window_rect().clone(),
          z_order: input.z_order.clone(),
        });

        Ownership::Deferred
      }
      SlotPhase::Running | SlotPhase::Revealing => Ownership::PositionOnly,
    }
  }

  /// Applies an update from the animation worker.
  ///
  /// `window` is the animated window, or `None` if it's no longer
  /// managed.
  pub fn apply_update(
    &mut self,
    update: AnimationUpdate,
    window: Option<&WindowContainer>,
  ) -> UpdateOutcome {
    let window_id = update.window_id();

    let Some(slot) = self.slots.get_mut(&window_id) else {
      return UpdateOutcome::default();
    };

    // Updates for replaced animations are ignored.
    if slot.sequence != update.sequence() {
      return UpdateOutcome::default();
    }

    if window.is_none() {
      self.stop(window_id);
      return UpdateOutcome::default();
    }

    match update {
      AnimationUpdate::Covered { sequence, .. } => {
        if slot.phase != SlotPhase::Covering {
          return UpdateOutcome::default();
        }

        // The thumbnail covers the window, so the window can be hidden
        // underneath it without anything changing on screen.
        if let Err(err) = (self.cloak)(slot.handle, true) {
          tracing::warn!("Failed to cloak animated window: {err}");
          return self.abort(window_id);
        }

        slot.phase = SlotPhase::Running;
        slot.deadline =
          Slot::deadline_for(slot.phase, &slot.target, (self.now)());
        let position = slot.deferred_position.take();
        let needs_redraw = position.is_none();

        self.send(WorkerCommand::Release {
          window_id,
          sequence,
        });

        UpdateOutcome {
          position,
          needs_redraw,
        }
      }
      AnimationUpdate::Finished { sequence, .. } => {
        slot.phase = SlotPhase::Revealing;
        slot.deadline =
          Slot::deadline_for(slot.phase, &slot.target, (self.now)());

        let cloak_result = (self.cloak)(slot.handle, false);

        self.send(WorkerCommand::Revealed {
          window_id,
          sequence,
        });

        if let Err(err) = cloak_result {
          tracing::warn!("Failed to reveal animated window: {err}");
          self.suppressed.insert(window_id);

          return UpdateOutcome {
            position: None,
            needs_redraw: true,
          };
        }

        UpdateOutcome::default()
      }
      AnimationUpdate::Removed { .. } => {
        let (handle, reveal_on_removal, end_visible) =
          (slot.handle, slot.reveal_on_removal, slot.target.end_visible);
        self.slots.remove(&window_id);

        // A window that was already hidden by its animation doesn't emit
        // a hidden event when its hide completes, so the hide is
        // finalized here.
        if let Some(window) = window {
          if !end_visible && window.display_state() == DisplayState::Hiding
          {
            window.set_display_state(DisplayState::Hidden);
          }
        }

        if reveal_on_removal {
          if let Err(err) = (self.cloak)(handle, false) {
            tracing::warn!("Failed to reveal parked window: {err}");
            self.suppressed.insert(window_id);

            return UpdateOutcome {
              position: None,
              needs_redraw: true,
            };
          }
        }

        UpdateOutcome::default()
      }
      AnimationUpdate::Aborted { .. } => self.abort(window_id),
    }
  }

  /// Stops the animation of a window and makes sure that its final
  /// state gets applied by a redraw without animating it.
  fn abort(&mut self, window_id: Uuid) -> UpdateOutcome {
    self.stop(window_id);
    self.suppressed.insert(window_id);

    UpdateOutcome {
      position: None,
      needs_redraw: true,
    }
  }

  /// Stops the animation of a window, if any, and removes its
  /// thumbnail. The window's visibility is left to the caller.
  fn stop(&mut self, window_id: Uuid) {
    self.cloaked_for_open.remove(&window_id);

    if self.slots.remove(&window_id).is_some() {
      self.send(WorkerCommand::Cancel { window_id });
    }
  }

  /// Stops the animation of a window, e.g. because the user started
  /// dragging it.
  ///
  /// Returns whether the window was animated, in which case it must be
  /// redrawn to apply its final state.
  pub fn interrupt(&mut self, window_id: Uuid) -> bool {
    if !self.slots.contains_key(&window_id) {
      return false;
    }

    self.abort(window_id);
    true
  }

  /// Stops animating a window that's no longer managed, and shows it if
  /// it was hidden by an animation (the window stays alive, e.g. when
  /// it's hidden to the tray).
  pub fn release_window(&mut self, window: &WindowContainer) {
    let window_id = window.id();
    let owned_cloak = self.owns_cloak(window_id);

    self.stop(window_id);
    self.pending_open.remove(&window_id);
    self.scrolled_out.remove(&window_id);
    self.suppressed.remove(&window_id);

    if owned_cloak {
      if let Err(err) = (self.cloak)(window.native().id(), false) {
        tracing::warn!("Failed to uncloak released window: {err}");
      }
    }
  }

  /// Hides a window again that was shown by someone else while an
  /// animation hides it.
  ///
  /// The WM hides animated windows with the same cloak that the shell
  /// uses for its own windows. The shell lifts that cloak on its own in
  /// some cases (e.g. File Explorer windows, which the shell uncloaks
  /// once they finish launching), which would leave the window visible
  /// underneath its animating thumbnail.
  ///
  /// Returns whether the window is hidden by an animation, in which case
  /// the shown event that triggered this must otherwise be ignored. If
  /// the window can't be hidden again, its animation is stopped and
  /// `false` is returned, so that the event is handled as usual.
  pub fn reassert_cloak(&mut self, window: &WindowContainer) -> bool {
    let window_id = window.id();

    let handle = match self.slots.get(&window_id) {
      Some(slot) if slot.phase == SlotPhase::Running => slot.handle,
      Some(_) => return false,
      None => match self.cloaked_for_open.get(&window_id) {
        Some(handle) => *handle,
        None => return false,
      },
    };

    tracing::debug!(
      "Window was shown while animated; hiding it again: {window}"
    );

    if let Err(err) = (self.cloak)(handle, true) {
      tracing::warn!("Failed to hide animated window again: {err}");
      self.abort(window_id);
      return false;
    }

    true
  }

  /// Whether the window is cloaked by an animation (or waiting for its
  /// open animation).
  ///
  /// Cloaking a window produces window events, which shouldn't be
  /// mistaken for the window being hidden externally (e.g. to the tray).
  pub fn owns_cloak(&self, window_id: Uuid) -> bool {
    self.slots.contains_key(&window_id)
      || self.cloaked_for_open.contains_key(&window_id)
  }

  /// Cancels the current batch and hands its final positions to the
  /// last synchronous redraw before pausing. Late replies have no slot.
  pub fn cancel_for_pause(&mut self) {
    self.displayed_workspaces.clear();
    self.pending_open.clear();

    for (window_id, slot) in std::mem::take(&mut self.slots) {
      self.send(WorkerCommand::Cancel { window_id });
      self.abandon(window_id, &slot);
    }

    for (id, handle) in std::mem::take(&mut self.cloaked_for_open) {
      if let Err(err) = (self.cloak)(handle, false) {
        tracing::warn!("Failed to reveal opening window: {err}");
      }
      self.abandoned.push(id);
    }
  }

  /// Notifies the animation worker that the monitor setup changed.
  pub fn displays_changed(&mut self) {
    self.send(WorkerCommand::DisplaysChanged);
  }

  /// Whether any animation slot is in flight, i.e. whether a deadline can
  /// be reached.
  ///
  /// The event loop only polls its deadline timer while this is true, so
  /// an idle WM isn't woken every interval.
  pub fn has_pending_deadlines(&self) -> bool {
    !self.slots.is_empty()
  }

  /// Gives up on animations that the worker hasn't reported progress on
  /// in time (e.g. because it's stuck), so that their windows aren't
  /// left hidden or unpositioned.
  ///
  /// Must be called regularly. The windows to redraw are returned by
  /// `Animations::take_abandoned`.
  pub fn expire_stalled(&mut self) {
    let now = (self.now)();

    let stalled = self
      .slots
      .iter()
      .filter(|(_, slot)| now >= slot.deadline)
      .map(|(window_id, _)| *window_id)
      .collect::<Vec<_>>();

    for window_id in stalled {
      // The slot is gone already if telling the worker to cancel found it
      // dead and abandoned all slots.
      let Some(slot) = self.slots.remove(&window_id) else {
        continue;
      };

      tracing::warn!(
        "Animation stalled; applying the window's final state \
         (id={window_id})."
      );

      self.send(WorkerCommand::Cancel { window_id });
      self.abandon(window_id, &slot);
    }
  }

  /// Takes the windows whose animation the engine gave up on (see
  /// `Animations::expire_stalled`), which must be redrawn to apply their
  /// final state. The redraw isn't animated.
  pub fn take_abandoned(&mut self) -> Vec<Uuid> {
    std::mem::take(&mut self.abandoned)
  }

  /// Sends a command to the animation worker.
  ///
  /// Returns whether the command was delivered. If the worker is gone,
  /// animations are disabled and the ones in flight are abandoned, since
  /// nothing would ever finish them.
  fn send(&mut self, command: WorkerCommand) -> bool {
    let Some(worker_tx) = &self.worker_tx else {
      return false;
    };

    if worker_tx.send(command).is_ok() {
      return true;
    }

    tracing::error!(
      "Animation worker stopped; animations are disabled until restart."
    );

    self.worker_tx = None;

    for (window_id, slot) in std::mem::take(&mut self.slots) {
      self.abandon(window_id, &slot);
    }

    // Windows that wait for their open animation are cloaked, and would
    // stay that way.
    for (window_id, handle) in std::mem::take(&mut self.cloaked_for_open) {
      if let Err(err) = (self.cloak)(handle, false) {
        tracing::warn!("Failed to uncloak window: {err}");
      }

      self.abandoned.push(window_id);
    }

    false
  }

  /// Gives up on the animation of a window whose slot was removed: the
  /// window is shown again if the animation hid it, and queued to be
  /// redrawn without animating.
  fn abandon(&mut self, window_id: Uuid, slot: &Slot) {
    if slot.must_uncloak_when_abandoned() {
      if let Err(err) = (self.cloak)(slot.handle, false) {
        tracing::warn!("Failed to uncloak abandoned animation: {err}");
      }
    }

    self.suppressed.insert(window_id);
    self.abandoned.push(window_id);
  }
}

impl Drop for Animations {
  /// Shows windows that are hidden by an animation, so that they aren't
  /// left invisible when the WM exits.
  fn drop(&mut self) {
    let handles = self
      .slots
      .values()
      .map(|slot| slot.handle)
      .chain(self.cloaked_for_open.values().copied());

    for handle in handles {
      if let Err(err) = (self.cloak)(handle, false) {
        tracing::warn!("Failed to uncloak animated window: {err}");
      }
    }
  }
}

/// Resolves the direction of a workspace switch from the first ordering
/// that contains both the leaving and the entering workspace.
///
/// Each source compares positions inside a single ordering. Mixing a
/// position from an old ordering with one from a new ordering would be
/// invalid, so the sources are tried in order of authority:
///
/// 1. The monitor's current workspace order. This is what the user sees
///    and is authoritative while both workspaces are still active.
/// 2. The order of the user's config, which survives an empty leaving
///    workspace being destroyed. Both endpoints are resolved against the
///    same config, so config reloads cannot mix orderings.
/// 3. The order snapshot from before the switch, which still contains
///    workspaces that were renamed or removed from the config at runtime.
///
/// Returns [`SwitchDirection::Unknown`] if no ordering contains both
/// workspaces.
fn switch_direction(
  config: &UserConfig,
  current: &Workspace,
  current_order: &[Uuid],
  previous: &DisplayedWorkspace,
) -> SwitchDirection {
  let current_id = current.id();

  if let (Some(from), Some(to)) = (
    order_position(current_order, previous.id),
    order_position(current_order, current_id),
  ) {
    return SwitchDirection::from_positions(from, to);
  }

  if let (Some(from), Some(to)) = (
    config.workspace_config_index(&previous.config_name),
    config.workspace_config_index(&current.config().name),
  ) {
    return SwitchDirection::from_positions(from, to);
  }

  if let (Some(from), Some(to)) = (
    order_position(&previous.order, previous.id),
    order_position(&previous.order, current_id),
  ) {
    return SwitchDirection::from_positions(from, to);
  }

  SwitchDirection::Unknown
}

/// Position of a workspace in an ordered list of workspace IDs.
fn order_position(order: &[Uuid], workspace_id: Uuid) -> Option<usize> {
  order.iter().position(|id| *id == workspace_id)
}

/// Current frame of a window, in the coordinates that windows are
/// positioned in (i.e. including the window's invisible borders).
///
/// `NativeWindowProperties::frame` is the window's visible frame, which
/// doesn't match the placement rects that windows are positioned at.
#[cfg(target_os = "windows")]
fn positioned_frame(window: &WindowContainer) -> Rect {
  wm_platform::window_frame(window.native().id().0)
    .unwrap_or_else(|| window.native_properties().frame)
}

/// Current frame of a window. Windows are positioned at their visible
/// frame on platforms other than Windows.
#[cfg(not(target_os = "windows"))]
fn positioned_frame(window: &WindowContainer) -> Rect {
  window.native_properties().frame
}

/// Whether an external tool (e.g. the Windhawk "Hyprland Animations" mod)
/// has cloaked the window for its own animation. Such windows stay
/// managed, and aren't animated by the WM until the tool is done.
#[cfg(target_os = "windows")]
pub fn is_cloaked_by_external_animation(
  native_window: &wm_platform::NativeWindow,
) -> bool {
  use wm_platform::NativeWindowWindowsExt;

  native_window.is_cloaked_by_external_animation()
}

/// Windows can't be cloaked on other platforms.
#[cfg(not(target_os = "windows"))]
pub fn is_cloaked_by_external_animation(
  _native_window: &wm_platform::NativeWindow,
) -> bool {
  false
}

/// Cloaks or uncloaks the window with the given handle.
#[cfg(target_os = "windows")]
fn set_cloaked(handle: WindowId, cloaked: bool) -> anyhow::Result<()> {
  use wm_platform::{recovery, NativeWindow, NativeWindowWindowsExt};

  let window = NativeWindow::from_handle(handle.0);
  Ok(recovery::set_cloaked(&window, cloaked)?)
}

/// No-op on platforms without animations.
#[cfg(not(target_os = "windows"))]
#[allow(clippy::unnecessary_wraps)]
fn set_cloaked(_handle: WindowId, _cloaked: bool) -> anyhow::Result<()> {
  Ok(())
}

#[cfg(test)]
mod tests {
  use std::sync::mpsc::Receiver;

  use wm_common::{
    BspConfig, LayoutSwitchBehavior, ScrollConfig, WorkspaceConfig,
    WorkspaceLayout,
  };

  use super::*;
  use crate::{
    commands::{
      container::{
        attach_container, detach_container, set_focused_descendant,
      },
      workspace::sort_workspaces,
    },
    models::{TilingWindow, Workspace},
    test_utils::mock_window_rect,
  };

  /// Animations with a worker channel that's read by the test, and a
  /// no-op cloak.
  fn animations() -> (Animations, Receiver<WorkerCommand>) {
    let (worker_tx, worker_rx) = std::sync::mpsc::channel();

    let mut animations = Animations::disabled();
    animations.worker_tx = Some(worker_tx);
    animations.cloak = |_, _| Ok(());

    (animations, worker_rx)
  }

  fn config() -> UserConfig {
    let mut config = UserConfig::mock();
    config.value.general.animations.enabled = true;
    config.value.general.hide_method = HideMethod::Cloak;
    config
  }

  /// Creates a workspace config with the given name.
  fn workspace_config(name: &str) -> WorkspaceConfig {
    WorkspaceConfig {
      name: name.to_string(),
      display_name: None,
      bind_to_monitor: None,
      keep_alive: false,
      layout: WorkspaceLayout::Tiling,
      scroll: ScrollConfig::default(),
      bsp: BspConfig::default(),
      layout_switch: LayoutSwitchBehavior::default(),
    }
  }

  /// Creates a user config whose workspace order matches `names`.
  fn switch_config(names: &[&str]) -> UserConfig {
    let mut config = config();
    config.value.workspaces =
      names.iter().map(|name| workspace_config(name)).collect();
    config
  }

  /// Creates workspaces with the given config names.
  fn workspaces(names: &[&str]) -> Vec<Workspace> {
    names
      .iter()
      .map(|name| Workspace::mock().name((*name).to_string()).call())
      .collect()
  }

  /// Detects switches and returns the switch for the given monitor.
  fn detect_switch(
    animations: &mut Animations,
    monitor: &Monitor,
    config: &UserConfig,
  ) -> Option<WorkspaceSwitch> {
    animations
      .detect_switches(std::slice::from_ref(monitor), config)
      .remove(&monitor.id())
  }

  /// A shown tiling window on the displayed workspace of a monitor, with
  /// the initial sync pass already done.
  fn window(animations: &mut Animations) -> WindowContainer {
    let workspace = Workspace::mock().call();
    let window = TilingWindow::mock().call();

    attach_container(
      &window.clone().into(),
      &workspace.clone().into(),
      None,
    )
    .unwrap();

    let monitor = Monitor::mock().workspaces(vec![workspace]).call();

    animations.detect_switches(std::slice::from_ref(&monitor), &config());
    animations.detect_switches(&[monitor], &config());

    window.into()
  }

  /// Redraws a shown window at the given rect.
  fn redraw(
    animations: &mut Animations,
    window: &WindowContainer,
    rect: Rect,
    config: &UserConfig,
  ) -> Ownership {
    animations.plan_redraw(
      window,
      &RedrawInput {
        placement: &WindowPlacement {
          rect,
          is_scrolled_out: false,
          parked_rect: None,
        },
        previous_display_state: &DisplayState::Shown,
        is_visible: true,
        switches: &HashMap::new(),
        z_order: &WindowZOrder::Normal,
        viewport: None,
      },
      config,
    )
  }

  fn moved_rect() -> Rect {
    mock_window_rect().translate_to_coordinates(500, 0)
  }

  fn commands(
    worker_rx: &mut Receiver<WorkerCommand>,
  ) -> Vec<WorkerCommand> {
    std::iter::from_fn(|| worker_rx.try_recv().ok()).collect()
  }

  /// Starts a move animation and returns its sequence number.
  fn start_move(
    animations: &mut Animations,
    worker_rx: &mut Receiver<WorkerCommand>,
    window: &WindowContainer,
  ) -> u64 {
    assert_eq!(
      redraw(animations, window, moved_rect(), &config()),
      Ownership::Deferred
    );

    let commands_sent = commands(worker_rx);
    let [WorkerCommand::Begin(begin)] = commands_sent.as_slice() else {
      panic!("expected a single begin command, got {commands_sent:?}");
    };

    assert!(matches!(begin.start, StartFrame::Cover));
    begin.sequence
  }

  #[test]
  fn skips_initial_sync_pass() {
    let (mut animations, mut worker_rx) = animations();

    let workspace = Workspace::mock().call();
    let window = TilingWindow::mock().call();
    attach_container(
      &window.clone().into(),
      &workspace.clone().into(),
      None,
    )
    .unwrap();
    let monitor = Monitor::mock().workspaces(vec![workspace]).call();

    animations.detect_switches(&[monitor], &config());

    assert_eq!(
      redraw(&mut animations, &window.into(), moved_rect(), &config()),
      Ownership::None
    );
    assert!(commands(&mut worker_rx).is_empty());
  }

  #[test]
  fn covers_moves_and_reveals_window() {
    let (mut animations, mut worker_rx) = animations();
    let window = window(&mut animations);

    let sequence = start_move(&mut animations, &mut worker_rx, &window);
    assert!(animations.owns_cloak(window.id()));

    // The window is positioned once its thumbnail covers it.
    let outcome = animations.apply_update(
      AnimationUpdate::Covered {
        window_id: window.id(),
        sequence,
      },
      Some(&window),
    );
    assert_eq!(
      outcome.position.map(|position| position.rect),
      Some(moved_rect())
    );
    assert!(matches!(
      commands(&mut worker_rx).as_slice(),
      [WorkerCommand::Release { .. }]
    ));

    // Redraws while the window is hidden only position it.
    assert_eq!(
      redraw(&mut animations, &window, moved_rect(), &config()),
      Ownership::PositionOnly
    );
    assert!(commands(&mut worker_rx).is_empty());

    animations.apply_update(
      AnimationUpdate::Finished {
        window_id: window.id(),
        sequence,
      },
      Some(&window),
    );
    assert!(matches!(
      commands(&mut worker_rx).as_slice(),
      [WorkerCommand::Revealed { .. }]
    ));

    // The redraw that the reveal triggers leaves the window alone.
    assert_eq!(
      redraw(&mut animations, &window, moved_rect(), &config()),
      Ownership::Deferred
    );
    assert!(commands(&mut worker_rx).is_empty());

    animations.apply_update(
      AnimationUpdate::Removed {
        window_id: window.id(),
        sequence,
      },
      Some(&window),
    );
    assert!(!animations.owns_cloak(window.id()));
  }

  #[test]
  fn retargets_animation_in_flight() {
    let (mut animations, mut worker_rx) = animations();
    let window = window(&mut animations);

    start_move(&mut animations, &mut worker_rx, &window);

    let retargeted_rect =
      mock_window_rect().translate_to_coordinates(800, 0);

    assert_eq!(
      redraw(&mut animations, &window, retargeted_rect.clone(), &config()),
      Ownership::Deferred
    );

    let commands_sent = commands(&mut worker_rx);
    let [WorkerCommand::Retarget { target, .. }] =
      commands_sent.as_slice()
    else {
      panic!("expected a single retarget command, got {commands_sent:?}");
    };
    assert_eq!(target.to.rect, retargeted_rect);
  }

  #[test]
  fn applies_final_state_after_abort() {
    let (mut animations, mut worker_rx) = animations();
    let window = window(&mut animations);

    let sequence = start_move(&mut animations, &mut worker_rx, &window);

    let outcome = animations.apply_update(
      AnimationUpdate::Aborted {
        window_id: window.id(),
        sequence,
      },
      Some(&window),
    );

    assert!(outcome.needs_redraw);
    assert!(!animations.owns_cloak(window.id()));

    // The redraw that applies the final state isn't animated.
    assert_eq!(
      redraw(&mut animations, &window, moved_rect(), &config()),
      Ownership::None
    );
  }

  #[test]
  fn ignores_updates_for_replaced_animations() {
    let (mut animations, mut worker_rx) = animations();
    let window = window(&mut animations);

    let sequence = start_move(&mut animations, &mut worker_rx, &window);

    let outcome = animations.apply_update(
      AnimationUpdate::Covered {
        window_id: window.id(),
        sequence: sequence + 1,
      },
      Some(&window),
    );

    assert!(outcome.position.is_none());
    assert!(commands(&mut worker_rx).is_empty());
  }

  #[test]
  fn requires_cloak_hide_method() {
    let (mut animations, mut worker_rx) = animations();
    let window = window(&mut animations);

    let mut config = config();
    config.value.general.hide_method = HideMethod::Hide;

    assert_eq!(
      redraw(&mut animations, &window, moved_rect(), &config),
      Ownership::None
    );
    assert!(commands(&mut worker_rx).is_empty());
  }

  thread_local! {
    /// Cloak calls made by `recording_cloak`, as `cloaked` values.
    static CLOAK_CALLS: std::cell::RefCell<Vec<bool>> =
      const { std::cell::RefCell::new(Vec::new()) };
  }

  #[allow(clippy::unnecessary_wraps)]
  fn recording_cloak(
    _handle: WindowId,
    cloaked: bool,
  ) -> anyhow::Result<()> {
    CLOAK_CALLS.with(|calls| calls.borrow_mut().push(cloaked));
    Ok(())
  }

  #[test]
  fn reveals_parked_window_after_scrolling_it_out() {
    let (mut animations, mut worker_rx) = animations();
    animations.cloak = recording_cloak;
    let window = window(&mut animations);

    let clamped_rect =
      mock_window_rect().translate_to_coordinates(2000, 0);
    let parked_rect = mock_window_rect().translate_to_coordinates(9000, 0);

    let ownership = animations.plan_redraw(
      &window,
      &RedrawInput {
        placement: &WindowPlacement {
          rect: clamped_rect,
          is_scrolled_out: true,
          parked_rect: Some(parked_rect.clone()),
        },
        previous_display_state: &DisplayState::Shown,
        is_visible: true,
        switches: &HashMap::new(),
        z_order: &WindowZOrder::Normal,
        viewport: None,
      },
      &config(),
    );
    assert_eq!(ownership, Ownership::Deferred);

    let commands_sent = commands(&mut worker_rx);
    let [WorkerCommand::Begin(begin)] = commands_sent.as_slice() else {
      panic!("expected a single begin command, got {commands_sent:?}");
    };
    assert!(!begin.target.end_visible);
    let sequence = begin.sequence;

    // The window is hidden underneath its thumbnail and moved to where
    // it's parked.
    let outcome = animations.apply_update(
      AnimationUpdate::Covered {
        window_id: window.id(),
        sequence,
      },
      Some(&window),
    );
    assert_eq!(
      outcome.position.map(|position| position.rect),
      Some(parked_rect)
    );

    // Once the thumbnail has slid out of view, the parked window is shown
    // again, so that it stays listed in Alt+Tab.
    animations.apply_update(
      AnimationUpdate::Removed {
        window_id: window.id(),
        sequence,
      },
      Some(&window),
    );

    assert_eq!(
      CLOAK_CALLS.with(std::cell::RefCell::take),
      vec![true, false]
    );
  }

  #[test]
  fn hides_window_shown_by_someone_else_mid_animation() {
    let (mut animations, mut worker_rx) = animations();
    animations.cloak = recording_cloak;
    let window = window(&mut animations);

    let sequence = start_move(&mut animations, &mut worker_rx, &window);

    // Shown events before the window is hidden are handled as usual.
    assert!(!animations.reassert_cloak(&window));

    animations.apply_update(
      AnimationUpdate::Covered {
        window_id: window.id(),
        sequence,
      },
      Some(&window),
    );

    // The window is hidden again while its thumbnail animates.
    assert!(animations.reassert_cloak(&window));

    // The WM's own reveal at the end of the animation isn't undone.
    animations.apply_update(
      AnimationUpdate::Finished {
        window_id: window.id(),
        sequence,
      },
      Some(&window),
    );
    assert!(!animations.reassert_cloak(&window));

    assert_eq!(
      CLOAK_CALLS.with(std::cell::RefCell::take),
      vec![true, true, false]
    );
  }

  #[test]
  fn releases_window_unmanaged_mid_animation() {
    let (mut animations, mut worker_rx) = animations();
    let window = window(&mut animations);

    start_move(&mut animations, &mut worker_rx, &window);

    animations.release_window(&window);

    assert!(!animations.owns_cloak(window.id()));
    assert!(matches!(
      commands(&mut worker_rx).as_slice(),
      [WorkerCommand::Cancel { .. }]
    ));
  }

  thread_local! {
    /// Start of the fake clock of `fake_now`.
    static CLOCK_START: Instant = Instant::now();

    /// Time that has passed on the fake clock.
    static CLOCK_ELAPSED: std::cell::Cell<Duration> =
      const { std::cell::Cell::new(Duration::ZERO) };
  }

  fn fake_now() -> Instant {
    CLOCK_START.with(|start| *start)
      + CLOCK_ELAPSED.with(std::cell::Cell::get)
  }

  fn advance_clock(duration: Duration) {
    CLOCK_ELAPSED.with(|elapsed| elapsed.set(elapsed.get() + duration));
  }

  /// Duration of a move animation.
  fn move_duration() -> Duration {
    Duration::from_millis(u64::from(
      config().value.general.animations.window_move.duration_ms,
    ))
  }

  /// Takes the cloak calls that were recorded so far.
  fn take_cloak_calls() -> Vec<bool> {
    CLOAK_CALLS.with(std::cell::RefCell::take)
  }

  /// Hides the window of a started move animation, like the worker
  /// reporting it covered does.
  fn cover(
    animations: &mut Animations,
    window: &WindowContainer,
    sequence: u64,
  ) {
    animations.apply_update(
      AnimationUpdate::Covered {
        window_id: window.id(),
        sequence,
      },
      Some(window),
    );
  }

  #[test]
  fn ignoring_an_animated_window_releases_its_cloak() {
    let (mut animations, mut rx) = animations();
    let moving = window(&mut animations);
    animations.cloak = recording_cloak;
    let sequence = start_move(&mut animations, &mut rx, &moving);
    cover(&mut animations, &moving, sequence);

    let mut state = crate::wm_state::WmState::mock();
    state.animations = animations;
    crate::commands::window::ignore_window(moving.clone(), &mut state)
      .unwrap();
    assert!(moving.is_detached());
    assert!(!state.animations.owns_cloak(moving.id()));
    assert_eq!(take_cloak_calls(), vec![true, false]);
  }

  #[test]
  fn pause_releases_cloaks_and_ignores_late_worker_updates() {
    let (mut animations, mut rx) = animations();
    let moving = window(&mut animations);
    let opening = window(&mut animations);
    animations.cloak = recording_cloak;
    let sequence = start_move(&mut animations, &mut rx, &moving);
    cover(&mut animations, &moving, sequence);
    animations.pending_open.insert(opening.id());
    animations
      .cloaked_for_open
      .insert(opening.id(), opening.native().id());

    animations.cancel_for_pause();
    assert_eq!(take_cloak_calls(), vec![true, false, false]);
    assert!(!animations.owns_cloak(moving.id()));
    assert!(!animations.owns_cloak(opening.id()));
    assert!(animations.pending_open.is_empty());
    assert_eq!(animations.take_abandoned().len(), 2);

    let late = animations.apply_update(
      AnimationUpdate::Finished {
        window_id: moving.id(),
        sequence,
      },
      Some(&moving),
    );
    assert!(late.position.is_none() && !late.needs_redraw);
    assert_eq!(take_cloak_calls(), Vec::<bool>::new());
  }

  #[test]
  fn does_not_animate_window_when_worker_is_dead() {
    let (mut animations, worker_rx) = animations();
    let window = window(&mut animations);

    drop(worker_rx);

    // The redraw pass applies the final state itself.
    assert_eq!(
      redraw(&mut animations, &window, moved_rect(), &config()),
      Ownership::None
    );
    assert!(!animations.owns_cloak(window.id()));
    assert!(!animations.is_available(&config()));
  }

  #[test]
  fn abandons_covering_animation_when_worker_dies() {
    let (mut animations, mut worker_rx) = animations();
    animations.cloak = recording_cloak;
    take_cloak_calls();
    let window = window(&mut animations);

    start_move(&mut animations, &mut worker_rx, &window);
    drop(worker_rx);

    // The next command that can't be delivered reveals the dead worker.
    animations.displays_changed();

    assert!(!animations.owns_cloak(window.id()));
    assert_eq!(animations.take_abandoned(), vec![window.id()]);
    assert_eq!(animations.take_abandoned(), Vec::<Uuid>::new());

    // The window was never hidden, so there's nothing to show again.
    assert_eq!(take_cloak_calls(), Vec::<bool>::new());

    // The redraw that applies the final state isn't animated.
    assert_eq!(
      redraw(&mut animations, &window, moved_rect(), &config()),
      Ownership::None
    );
  }

  #[test]
  fn shows_hidden_window_again_when_worker_dies() {
    let (mut animations, mut worker_rx) = animations();
    animations.cloak = recording_cloak;
    take_cloak_calls();
    let window = window(&mut animations);

    let sequence = start_move(&mut animations, &mut worker_rx, &window);
    cover(&mut animations, &window, sequence);
    drop(worker_rx);

    animations.displays_changed();

    assert_eq!(animations.take_abandoned(), vec![window.id()]);
    assert_eq!(take_cloak_calls(), vec![true, false]);
  }

  #[test]
  fn leaves_windows_that_end_hidden_to_the_redraw_when_abandoned() {
    // Still visible underneath the thumbnail.
    assert!(!abandoned_slot(SlotPhase::Covering, true, false)
      .must_uncloak_when_abandoned());

    // Hidden, and shown at the end of the animation.
    assert!(abandoned_slot(SlotPhase::Running, true, false)
      .must_uncloak_when_abandoned());
    assert!(abandoned_slot(SlotPhase::Running, false, true)
      .must_uncloak_when_abandoned());

    // Hidden for good: the redraw hides it again, so it isn't shown in
    // between.
    assert!(!abandoned_slot(SlotPhase::Running, false, false)
      .must_uncloak_when_abandoned());
  }

  /// A slot of a window that's hidden by its animation.
  fn abandoned_slot(
    phase: SlotPhase,
    end_visible: bool,
    reveal_on_removal: bool,
  ) -> Slot {
    Slot {
      sequence: 0,
      handle: WindowId(1),
      phase,
      target: Target {
        to: Frame::opaque(moved_rect()),
        clip: None,
        timing: Timing {
          duration: Duration::from_millis(100),
          curve: bezier::CubicBezier::new(0.0, 0.0, 1.0, 1.0),
        },
        end_visible,
      },
      deadline: Instant::now(),
      deferred_position: None,
      reveal_on_removal,
    }
  }

  #[test]
  fn applies_final_state_when_retargeting_with_dead_worker() {
    let (mut animations, mut worker_rx) = animations();
    let window = window(&mut animations);

    start_move(&mut animations, &mut worker_rx, &window);
    drop(worker_rx);

    let retargeted_rect =
      mock_window_rect().translate_to_coordinates(800, 0);

    assert_eq!(
      redraw(&mut animations, &window, retargeted_rect, &config()),
      Ownership::None
    );
    assert!(!animations.owns_cloak(window.id()));
  }

  #[test]
  fn does_not_expire_animations_before_their_deadline() {
    let (mut animations, mut worker_rx) = animations();
    animations.now = fake_now;
    let window = window(&mut animations);

    start_move(&mut animations, &mut worker_rx, &window);

    advance_clock(Duration::from_millis(1999));
    animations.expire_stalled();

    assert!(animations.owns_cloak(window.id()));
    assert_eq!(animations.take_abandoned(), Vec::<Uuid>::new());
  }

  #[test]
  fn expires_stalled_covering_animation() {
    let (mut animations, mut worker_rx) = animations();
    animations.now = fake_now;
    let window = window(&mut animations);

    start_move(&mut animations, &mut worker_rx, &window);

    advance_clock(STALL_GRACE);
    animations.expire_stalled();

    assert!(!animations.owns_cloak(window.id()));
    assert_eq!(animations.take_abandoned(), vec![window.id()]);
    assert!(matches!(
      commands(&mut worker_rx).as_slice(),
      [WorkerCommand::Cancel { .. }]
    ));

    // The redraw that applies the final state isn't animated.
    assert_eq!(
      redraw(&mut animations, &window, moved_rect(), &config()),
      Ownership::None
    );
  }

  #[test]
  fn expires_running_animation_after_its_duration() {
    let (mut animations, mut worker_rx) = animations();
    animations.now = fake_now;
    animations.cloak = recording_cloak;
    take_cloak_calls();
    let window = window(&mut animations);

    let sequence = start_move(&mut animations, &mut worker_rx, &window);

    // Progress resets the deadline: the animation isn't expired by the
    // time that was spent covering.
    advance_clock(Duration::from_millis(1900));
    cover(&mut animations, &window, sequence);

    advance_clock(move_duration() + Duration::from_millis(1999));
    animations.expire_stalled();
    assert!(animations.owns_cloak(window.id()));

    advance_clock(Duration::from_millis(1));
    animations.expire_stalled();

    // The window that the animation hid is shown again.
    assert!(!animations.owns_cloak(window.id()));
    assert_eq!(animations.take_abandoned(), vec![window.id()]);
    assert_eq!(take_cloak_calls(), vec![true, false]);
  }

  #[test]
  fn resolves_backward_switch_after_empty_workspace_was_destroyed() {
    let config = switch_config(&["1", "2", "3", "4"]);
    let workspaces = workspaces(&["1", "2", "3", "4"]);
    let monitor = Monitor::mock().workspaces(workspaces.clone()).call();

    let (mut animations, _) = animations();

    // Display the empty workspace 3.
    set_focused_descendant(&workspaces[2].clone().into(), None);
    assert!(detect_switch(&mut animations, &monitor, &config).is_none());

    // Focus workspace 2 and destroy the empty workspace 3, as
    // `focus_workspace` does before the sync pass.
    set_focused_descendant(&workspaces[1].clone().into(), None);
    detach_container(workspaces[2].clone().into()).unwrap();
    sort_workspaces(&monitor, &config).unwrap();

    let switch =
      detect_switch(&mut animations, &monitor, &config).unwrap();

    assert_eq!(switch.from, workspaces[2].id());
    assert_eq!(switch.to, workspaces[1].id());
    assert_eq!(switch.direction, SwitchDirection::Backward);
  }

  #[test]
  fn resolves_forward_switch_after_empty_workspace_was_destroyed() {
    let config = switch_config(&["1", "2", "3", "4"]);
    let workspaces = workspaces(&["1", "2", "3", "4"]);
    let monitor = Monitor::mock().workspaces(workspaces.clone()).call();

    let (mut animations, _) = animations();

    // Display the empty workspace 1.
    set_focused_descendant(&workspaces[0].clone().into(), None);
    assert!(detect_switch(&mut animations, &monitor, &config).is_none());

    // Focus workspace 2 and destroy the empty workspace 1.
    set_focused_descendant(&workspaces[1].clone().into(), None);
    detach_container(workspaces[0].clone().into()).unwrap();
    sort_workspaces(&monitor, &config).unwrap();

    let switch =
      detect_switch(&mut animations, &monitor, &config).unwrap();

    assert_eq!(switch.direction, SwitchDirection::Forward);
  }

  #[test]
  fn resolves_direction_against_one_config_after_reorder() {
    // Old config: [1, 2, 3, 4]. Displayed workspace 3 had index 2.
    let old_config = switch_config(&["1", "2", "3", "4"]);
    let workspaces = workspaces(&["3", "4"]);
    let monitor = Monitor::mock().workspaces(workspaces.clone()).call();

    let (mut animations, _) = animations();

    set_focused_descendant(&workspaces[0].clone().into(), None);
    assert!(
      detect_switch(&mut animations, &monitor, &old_config).is_none()
    );

    // New config: [3, 4]. Workspace 4 now has index 1; workspace 3 has
    // index 0. An old cached index (2) must not be compared with the new
    // index (1).
    let new_config = switch_config(&["3", "4"]);

    set_focused_descendant(&workspaces[1].clone().into(), None);
    detach_container(workspaces[0].clone().into()).unwrap();
    sort_workspaces(&monitor, &new_config).unwrap();

    let switch = detect_switch(&mut animations, &monitor, &new_config)
      .expect("switch to workspace 4");

    assert_eq!(switch.direction, SwitchDirection::Forward);
  }

  #[test]
  fn resolves_direction_from_previous_order_after_runtime_rename() {
    // Workspace "3" was renamed to "3-work", which isn't in the config
    // file. The order snapshot from before the switch is the last
    // consistent source.
    let config = switch_config(&["1", "2", "3"]);
    let workspaces = workspaces(&["2", "3-work"]);
    let monitor = Monitor::mock().workspaces(workspaces.clone()).call();

    let (mut animations, _) = animations();

    set_focused_descendant(&workspaces[1].clone().into(), None);
    assert!(detect_switch(&mut animations, &monitor, &config).is_none());

    set_focused_descendant(&workspaces[0].clone().into(), None);
    detach_container(workspaces[1].clone().into()).unwrap();
    sort_workspaces(&monitor, &config).unwrap();

    let switch = detect_switch(&mut animations, &monitor, &config)
      .expect("switch to workspace 2");

    assert_eq!(switch.direction, SwitchDirection::Backward);
  }

  #[test]
  fn reports_unknown_direction_when_no_ordering_has_both_workspaces() {
    // Neither workspace's name exists in the config, and the entering
    // workspace wasn't attached when the leaving one was displayed.
    let config = switch_config(&["1"]);
    let previous =
      Workspace::mock().name("old-renamed".to_string()).call();
    let monitor =
      Monitor::mock().workspaces(vec![previous.clone()]).call();

    let (mut animations, _) = animations();

    set_focused_descendant(&previous.clone().into(), None);
    assert!(detect_switch(&mut animations, &monitor, &config).is_none());

    let current = Workspace::mock().name("new-renamed".to_string()).call();

    attach_container(
      &current.clone().into(),
      &monitor.clone().into(),
      None,
    )
    .unwrap();

    set_focused_descendant(&current.clone().into(), None);
    detach_container(previous.clone().into()).unwrap();
    sort_workspaces(&monitor, &config).unwrap();

    let switch = detect_switch(&mut animations, &monitor, &config)
      .expect("switch to the new workspace");

    assert_eq!(switch.direction, SwitchDirection::Unknown);
  }

  #[test]
  fn resolves_direction_while_both_workspaces_remain_active() {
    // A `keep_alive` workspace isn't destroyed. The live order contains
    // both workspaces, so it's used directly.
    let mut config = switch_config(&["1", "2", "3"]);
    config.value.workspaces[2].keep_alive = true;

    let workspaces = workspaces(&["1", "2", "3"]);
    let monitor = Monitor::mock().workspaces(workspaces.clone()).call();

    let (mut animations, _) = animations();

    set_focused_descendant(&workspaces[2].clone().into(), None);
    assert!(detect_switch(&mut animations, &monitor, &config).is_none());

    set_focused_descendant(&workspaces[1].clone().into(), None);
    sort_workspaces(&monitor, &config).unwrap();

    let switch = detect_switch(&mut animations, &monitor, &config)
      .expect("switch to workspace 2");

    assert_eq!(switch.direction, SwitchDirection::Backward);
  }

  #[test]
  fn ignores_switches_to_the_same_workspace() {
    let config = switch_config(&["1", "2"]);
    let workspaces = workspaces(&["1", "2"]);
    let monitor = Monitor::mock().workspaces(workspaces.clone()).call();

    let (mut animations, _) = animations();

    set_focused_descendant(&workspaces[1].clone().into(), None);
    assert!(detect_switch(&mut animations, &monitor, &config).is_none());
    assert!(detect_switch(&mut animations, &monitor, &config).is_none());
  }

  #[test]
  fn detects_switches_per_monitor() {
    let config = switch_config(&["1", "2", "3", "4"]);

    let first_workspaces = workspaces(&["1", "2"]);
    let second_workspaces = workspaces(&["3", "4"]);

    let first_monitor =
      Monitor::mock().workspaces(first_workspaces.clone()).call();
    let second_monitor =
      Monitor::mock().workspaces(second_workspaces.clone()).call();

    let (mut animations, _) = animations();

    set_focused_descendant(&first_workspaces[1].clone().into(), None);
    set_focused_descendant(&second_workspaces[1].clone().into(), None);

    let monitors = [first_monitor.clone(), second_monitor.clone()];

    assert!(animations.detect_switches(&monitors, &config).is_empty());

    // Switch only the first monitor backward.
    set_focused_descendant(&first_workspaces[0].clone().into(), None);
    sort_workspaces(&first_monitor, &config).unwrap();

    let switches = animations.detect_switches(&monitors, &config);

    assert_eq!(switches.len(), 1);

    let switch = switches.get(&first_monitor.id()).unwrap();
    assert_eq!(switch.direction, SwitchDirection::Backward);
  }

  #[test]
  fn detects_independent_switches_on_each_monitor() {
    let config = switch_config(&["1", "2", "3", "4"]);

    let first_workspaces = workspaces(&["1", "2"]);
    let second_workspaces = workspaces(&["3", "4"]);

    // Monitors with different DPIs switch independently.
    let first_monitor = Monitor::mock()
      .dpi(96)
      .workspaces(first_workspaces.clone())
      .call();
    let second_monitor = Monitor::mock()
      .dpi(144)
      .workspaces(second_workspaces.clone())
      .call();

    let (mut animations, _) = animations();

    set_focused_descendant(&first_workspaces[1].clone().into(), None);
    set_focused_descendant(&second_workspaces[0].clone().into(), None);

    let monitors = [first_monitor.clone(), second_monitor.clone()];

    assert!(animations.detect_switches(&monitors, &config).is_empty());

    // The first monitor switches backward and the second one forward in
    // the same pass.
    set_focused_descendant(&first_workspaces[0].clone().into(), None);
    set_focused_descendant(&second_workspaces[1].clone().into(), None);
    sort_workspaces(&first_monitor, &config).unwrap();
    sort_workspaces(&second_monitor, &config).unwrap();

    let switches = animations.detect_switches(&monitors, &config);

    assert_eq!(switches.len(), 2);
    assert_eq!(
      switches[&first_monitor.id()].direction,
      SwitchDirection::Backward
    );
    assert_eq!(
      switches[&second_monitor.id()].direction,
      SwitchDirection::Forward
    );
  }

  #[test]
  fn forgets_snapshots_of_detached_monitors() {
    let config = switch_config(&["1", "2"]);
    let workspaces = workspaces(&["1", "2"]);
    let monitor = Monitor::mock().workspaces(workspaces.clone()).call();

    let (mut animations, _) = animations();

    set_focused_descendant(&workspaces[1].clone().into(), None);
    detect_switch(&mut animations, &monitor, &config);

    assert_eq!(animations.displayed_workspaces.len(), 1);

    animations.detect_switches(&[], &config);

    assert!(animations.displayed_workspaces.is_empty());
  }
}
