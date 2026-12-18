//! Worker that draws animation frames.
//!
//! The worker owns the thumbnails of all animated windows and updates
//! them on every composition frame. Real windows are never moved by the
//! worker: the main thread hides (cloaks) an animated window and moves
//! it to its final position in one step, while the worker animates the
//! window's thumbnail. Only raw window handles are touched from the
//! worker thread; all WM state remains on the main thread.
//!
//! # Protocol
//!
//! Animations of windows that are visible when the animation starts
//! (`StartFrame::Cover`):
//!
//! 1. `Begin`: the thumbnail is drawn over the window at its current
//!    frame. Once that frame is composed, `Covered` is reported.
//! 2. The main thread hides the window, moves it to its final position,
//!    and sends `Release`. The tween starts.
//!
//! Animations of windows that are hidden when the animation starts
//! (`StartFrame::Hidden`): the main thread moves the hidden window to
//! its final position and sends `Begin`. The worker waits for the move
//! to land (so that the thumbnail shows the window at its final size),
//! then starts the tween.
//!
//! When the tween ends with the window visible, `Finished` is reported;
//! the main thread shows the window and sends `Revealed`. The worker
//! waits for the window to be shown on screen, then removes the
//! thumbnail and reports `Removed`. When the tween ends with the window
//! hidden, the thumbnail is removed right away.
//!
//! Animations that are begun in the same sync pass form a group (e.g. the
//! windows of a workspace switch, or the windows reflowing around a new
//! window). The tweens of a group start together once every animation of
//! the group is ready, so that the windows move in unison. If a window is
//! delayed (e.g. an incoming window whose application is slow to process
//! its move), the ready windows start after a short synchronization
//! budget instead of waiting for it, and the delayed window joins the
//! remaining timeline of the group when it's ready (see
//! [`Worker::start_group`]).
//!
//! Every wait has a timeout. When an animation can't continue (e.g. a
//! thumbnail can't be registered), `Aborted` is reported and the main
//! thread applies the window's final state without animating it. If the
//! worker itself fails (it panics), it reports `Aborted` for every
//! animation it knows of, removes all thumbnails and closes its command
//! channel, which the main thread detects when it sends the next command.
//!
//! # Overlay lifetime
//!
//! The overlay window is created when the first thumbnail is registered,
//! and released once the worker has been idle for `RESOURCE_IDLE_GRACE`,
//! so that bursts of animations reuse it. The worker doesn't poll while
//! idle: it sleeps until the next command, or until the grace period ends.
//!
//! # Stacking
//!
//! All thumbnails are drawn on one topmost overlay, where DWM stacks them
//! in registration order. The worker keeps that order in line with the
//! z-order of the animated windows (see `Worker::restack`), by registering
//! thumbnails again when they're out of order. The overlay as a whole is
//! above every non-topmost window, and above topmost windows that were
//! raised before it (e.g. the taskbar), so animated windows are drawn
//! over those while they animate.

use std::{
  any::Any,
  cmp::Reverse,
  collections::{HashMap, HashSet, VecDeque},
  panic::{self, AssertUnwindSafe},
  sync::mpsc,
  time::{Duration, Instant},
};

use uuid::Uuid;
use wm_platform::{Rect, ThumbnailFrame, WindowId};

use super::{
  diagnostics::{BackendDiagnostics, Diagnostics, EndReason},
  geometry::clip_thumbnail,
  planner::Target,
  timeline::{Frame, Timing, Tween},
  AnimationUpdate,
};

/// How long the worker waits for the main thread to hide a covered
/// window before giving up on the animation.
const RELEASE_TIMEOUT: Duration = Duration::from_millis(500);

/// How long the worker waits for a hidden window to reach its final
/// position before starting its animation regardless.
///
/// Windows of busy applications can take a while to process position
/// updates. The thumbnail shows the window wherever it currently is, so
/// starting the animation early only means that the window's content
/// visibly resizes mid-animation.
const SETTLE_TIMEOUT: Duration = Duration::from_millis(250);

/// How long the worker waits for the main thread to show a window whose
/// animation finished, before giving up on the animation.
const REVEAL_TIMEOUT: Duration = Duration::from_millis(500);

/// How long the worker waits for a shown window to be uncloaked by the
/// compositor before removing its thumbnail regardless.
const UNCLOAK_TIMEOUT: Duration = Duration::from_millis(250);

/// How long the worker stays idle before it releases the resources that
/// are only needed while animating (i.e. the overlay window).
///
/// Releasing right away would destroy and recreate the topmost overlay
/// for every burst of animations (and when an animation is replaced).
const RESOURCE_IDLE_GRACE: Duration = Duration::from_millis(1500);

/// Maximum distance that an edge of a window may be from its expected
/// position for the window to count as positioned. Applications can
/// nudge the geometry they're given (e.g. rounding sizes to DPI).
const SETTLE_TOLERANCE_PX: i32 = 2;

/// Number of consecutive frames that a hidden window's frame must stay
/// unchanged to count as positioned, when it doesn't match the expected
/// position (e.g. an application that enforces a minimum size or snaps
/// its size to a grid).
const SETTLE_STABLE_FRAMES: u32 = 3;

/// Refresh intervals that a group waits for delayed windows before its
/// ready windows start anyway.
const DEFAULT_SYNC_BUDGET_REFRESHES: u32 = 3;

/// Environment variable that overrides the synchronization budget, in
/// refresh intervals. `0` keeps the previous behavior of waiting for
/// every window.
#[cfg_attr(test, allow(dead_code))]
const SYNC_BUDGET_VAR: &str = "GLIDEWM_ANIMATION_SYNC_BUDGET";

/// Number of recent frame intervals that the refresh period is estimated
/// from.
const REFRESH_SAMPLES: usize = 8;

/// How an animation starts.
#[derive(Clone, Debug)]
pub enum StartFrame {
  /// The window is visible: its thumbnail first covers it at its current
  /// frame.
  Cover,

  /// The window is hidden and being moved to `settle`: its thumbnail
  /// starts at `from` once the move landed.
  Hidden { from: Frame, settle: Rect },
}

/// Request to start animating a window.
#[derive(Clone, Debug)]
pub struct BeginRequest {
  /// ID of the window container that's animated.
  pub window_id: Uuid,

  /// Sequence number of the animation. Commands and updates for a
  /// different sequence number belong to a replaced animation.
  pub sequence: u64,

  /// Handle of the native window to animate.
  pub handle: WindowId,

  /// Group of the animation. The tweens of a group start together.
  pub group: u64,

  /// When the main thread created the request, for diagnostics.
  pub requested_at: Instant,

  pub start: StartFrame,
  pub target: Target,
}

/// Command sent from the main thread to the animation worker.
#[derive(Clone, Debug)]
pub enum WorkerCommand {
  /// Starts animating a window. Replaces any animation that's in flight
  /// for the same window.
  Begin(BeginRequest),

  /// The covered window was hidden and moved to its final position, so
  /// its tween can start.
  Release { window_id: Uuid, sequence: u64 },

  /// Redirects the animation of a window to a new target, continuing
  /// from the window's current frame.
  Retarget {
    window_id: Uuid,
    sequence: u64,
    target: Target,

    /// Where the (hidden) window itself is being moved to.
    window_rect: Rect,
  },

  /// The window whose animation finished was shown.
  Revealed { window_id: Uuid, sequence: u64 },

  /// Stops the animation of a window and removes its thumbnail right
  /// away.
  Cancel { window_id: Uuid },

  /// The monitor setup changed.
  DisplaysChanged,
}

/// Compositor operations that the worker draws animations with.
///
/// Implemented with DWM thumbnails on Windows, and with a fake in
/// tests.
pub trait ThumbnailBackend {
  /// ID of a registered thumbnail.
  type Id: Copy + std::fmt::Debug;

  /// Registers a thumbnail of the window with the given handle.
  fn register(&mut self, handle: WindowId) -> anyhow::Result<Self::Id>;

  /// Positions a registered thumbnail.
  fn update(
    &mut self,
    id: Self::Id,
    frame: &ThumbnailFrame,
  ) -> anyhow::Result<()>;

  /// Removes a registered thumbnail.
  fn unregister(&mut self, id: Self::Id);

  /// Current frame of the window with the given handle.
  fn window_frame(&self, handle: WindowId) -> Option<Rect>;

  /// Whether the window with the given handle is cloaked.
  fn is_cloaked(&self, handle: WindowId) -> bool;

  /// Handles of the top-level windows, from the topmost to the
  /// bottommost in the z-order.
  fn z_order(&self) -> Vec<WindowId>;

  /// Blocks until the next composition frame.
  ///
  /// Implementations that can't wait for the compositor must pace the
  /// worker themselves, so that frames don't race ahead.
  fn end_frame(&mut self);

  /// Releases resources that are only needed while animating. Called
  /// once the worker has been idle for a while.
  fn release_resources(&mut self);

  /// Adapts to a change of the monitor setup.
  fn sync_displays(&mut self);

  /// Counters for timing diagnostics.
  ///
  /// Backends that don't report anything use the default, which leaves
  /// the diagnostics to the worker's own measurements.
  fn diagnostics(&self) -> BackendDiagnostics {
    BackendDiagnostics::default()
  }
}

/// Phase of an animation that the worker is drawing.
#[derive(Clone, Debug)]
enum Phase {
  /// The thumbnail covers the visible window at `start`, waiting for the
  /// main thread to hide the window.
  Covering {
    start: Frame,

    /// Composition frame that the thumbnail was first drawn in.
    drawn_in_frame: u64,

    /// Whether `Covered` was reported.
    is_reported: bool,

    since: Instant,
  },

  /// Waiting for the hidden window to reach its final position.
  Settling {
    from: Frame,
    settle: Rect,
    since: Instant,

    /// Frame of the window when the animation began, i.e. before the
    /// window was moved. Moves are applied asynchronously, so the window
    /// of a busy application stays here for a while. That's not a settled
    /// position, no matter how many frames it stays unchanged.
    initial_frame: Option<Rect>,

    /// Frame of the window as of the previous composition frame.
    last_frame: Option<Rect>,

    /// Number of consecutive frames that the window's frame didn't
    /// change, since it left `initial_frame`.
    stable_frames: u32,
  },

  /// The thumbnail is drawn at `start`, waiting for the other animations
  /// of its group to be ready.
  Ready { start: Frame },

  /// The tween is in flight.
  Running { tween: Tween },

  /// The tween ended with the window visible; waiting for the main
  /// thread to show the window.
  AwaitingReveal { since: Instant },

  /// The window was shown; waiting for the compositor to uncloak it.
  AwaitingUncloak { since: Instant },

  /// The window is on screen; the thumbnail is removed once a
  /// composition frame after `frame` completed.
  Draining { frame: u64 },
}

/// Timeline shared by the tweens of a started group.
#[derive(Clone, Copy, Debug)]
struct GroupTimeline {
  /// When the last tween of the group ends.
  ends_at: Instant,
}

/// An animation that the worker is drawing.
#[derive(Debug)]
struct Animation<Id> {
  window_id: Uuid,
  sequence: u64,
  handle: WindowId,
  group: u64,
  target: Target,
  thumbnail: Option<Id>,

  /// Position in the order that thumbnails were registered in (the
  /// highest one is drawn on top).
  registered_at: u64,

  /// How the thumbnail was drawn last, to draw it again after it's
  /// registered again.
  last_drawn: Option<ThumbnailFrame>,

  phase: Phase,
}

/// State of the animation worker.
pub struct Worker<B: ThumbnailBackend> {
  backend: B,
  animations: Vec<Animation<B::Id>>,

  /// Timing diagnostics, disabled unless enabled in the environment.
  diagnostics: Diagnostics,

  /// Number of composition frames that were completed.
  frame: u64,

  /// Number of thumbnails that were registered, which orders them.
  registrations: u64,

  /// Whether the thumbnails' stacking order must be checked against the
  /// windows' z-order.
  needs_restack: bool,

  /// Whether the backend may hold resources that are released while
  /// idle.
  has_resources: bool,

  /// When the worker became idle, while it's idle.
  idle_since: Option<Instant>,

  /// Recent frame intervals, of which the shortest estimates the refresh
  /// period of the display.
  refresh_samples: VecDeque<Duration>,

  /// Shortest recent frame interval, i.e. the estimated refresh period.
  refresh_estimate: Option<Duration>,

  /// Refresh intervals that a group may stay blocked before its ready
  /// windows start anyway. `0` waits for every window.
  sync_budget_refreshes: u32,

  /// When each blocked group first had a ready window.
  sync_wait_since: HashMap<u64, Instant>,

  /// Timeline of each group whose tween has started.
  started_groups: HashMap<u64, GroupTimeline>,

  /// When the previous frame completed, to measure frame intervals.
  last_frame_end: Option<Instant>,
}

impl<B: ThumbnailBackend> Worker<B> {
  /// Creates a worker that draws with the given backend.
  pub fn new(backend: B) -> Self {
    Self {
      backend,
      animations: Vec::new(),
      diagnostics: Diagnostics::from_env(),
      frame: 0,
      registrations: 0,
      needs_restack: false,
      has_resources: false,
      idle_since: None,
      refresh_samples: VecDeque::with_capacity(REFRESH_SAMPLES),
      refresh_estimate: None,
      sync_budget_refreshes: sync_budget_refreshes_from_env(),
      sync_wait_since: HashMap::new(),
      started_groups: HashMap::new(),
      last_frame_end: None,
    }
  }

  /// Whether no animations are in flight.
  pub fn is_idle(&self) -> bool {
    self.animations.is_empty()
  }

  /// When the worker releases its resources, if it's idle and holds any.
  ///
  /// An idle worker has nothing to do before then, so it can sleep until
  /// the next command or this deadline, whichever comes first. The
  /// resources are released by the next `Worker::tick` after the
  /// deadline.
  pub fn release_deadline(&self, now: Instant) -> Option<Instant> {
    if !self.is_idle() || !self.has_resources {
      return None;
    }

    Some(self.idle_since.unwrap_or(now) + RESOURCE_IDLE_GRACE)
  }

  /// Applies a command from the main thread.
  pub fn handle(
    &mut self,
    command: WorkerCommand,
    now: Instant,
    emit: &mut impl FnMut(AnimationUpdate),
  ) {
    match command {
      WorkerCommand::Begin(request) => {
        // A new animation for a window replaces the one in flight.
        if let Some(group) = self.group_of(request.window_id) {
          self.remove(request.window_id);
          self.diagnostics.ended(group, now, EndReason::Replaced);
          self.prune_groups();
        }

        self.diagnostics.begin(
          request.group,
          Some(request.requested_at),
          now,
        );

        self.begin(request, now, emit);
      }
      WorkerCommand::Release {
        window_id,
        sequence,
      } => {
        let mut group = None;

        if let Some(animation) = self.find(window_id, sequence) {
          if let Phase::Covering { start, .. } = &animation.phase {
            animation.phase = Phase::Ready {
              start: start.clone(),
            };
          }

          group = Some(animation.group);
        }

        if let Some(group) = group {
          self.diagnostics.released(group, now);
        }
      }
      WorkerCommand::Retarget {
        window_id,
        sequence,
        target,
        window_rect,
      } => {
        let mut group = None;

        if let Some(animation) = self.find(window_id, sequence) {
          match &mut animation.phase {
            Phase::Running { tween } => {
              tween.retarget(now, target.to.clone(), target.timing);
            }
            // A settling window waits for its new position instead.
            Phase::Settling { settle, .. } => *settle = window_rect,
            _ => {}
          }

          // Animations whose tween hasn't started pick up the new target
          // once it starts.
          animation.target = target;
          group = Some(animation.group);
        }

        if let Some(group) = group {
          self.diagnostics.retargeted(group);
        }
      }
      WorkerCommand::Revealed {
        window_id,
        sequence,
      } => {
        if let Some(animation) = self.find(window_id, sequence) {
          if matches!(animation.phase, Phase::AwaitingReveal { .. }) {
            animation.phase = Phase::AwaitingUncloak { since: now };
          }
        }
      }
      WorkerCommand::Cancel { window_id } => {
        if let Some(group) = self.group_of(window_id) {
          self.remove(window_id);
          self.diagnostics.ended(group, now, EndReason::Cancelled);
          self.prune_groups();
        }
      }
      WorkerCommand::DisplaysChanged => {
        // The refresh period can change with the monitor setup.
        self.refresh_samples.clear();
        self.refresh_estimate = None;

        self.backend.sync_displays();
      }
    }
  }

  /// Group of the animation in flight for a window, if any.
  fn group_of(&self, window_id: Uuid) -> Option<u64> {
    self
      .animations
      .iter()
      .find(|animation| animation.window_id == window_id)
      .map(|animation| animation.group)
  }

  /// Draws the current frame of every animation, and reports animations
  /// that changed phase.
  pub fn tick(
    &mut self,
    now: Instant,
    emit: &mut impl FnMut(AnimationUpdate),
  ) {
    let started = Instant::now();

    let mut index = 0;
    let mut removed = false;

    while index < self.animations.len() {
      if let Some((update, reason)) = self.advance(index, now, emit) {
        let animation = self.animations.remove(index);

        if let Some(thumbnail) = animation.thumbnail {
          self.backend.unregister(thumbnail);
        }

        self.diagnostics.ended(animation.group, now, reason);
        emit(update);
        removed = true;
      } else {
        index += 1;
      }
    }

    if removed {
      self.prune_groups();
    }

    // Started after advancing, so an animation that became ready during
    // this tick starts its tween in the same tick instead of waiting for
    // the next one.
    self.start_ready_groups(now);

    if self.needs_restack {
      let restack_started = Instant::now();
      let reregistered = self.restack(now, emit);
      self
        .diagnostics
        .restacked(restack_started.elapsed(), reregistered);
    }

    if self.is_idle() {
      let idle_since = *self.idle_since.get_or_insert(now);

      if self.has_resources
        && now.saturating_duration_since(idle_since) >= RESOURCE_IDLE_GRACE
      {
        self.backend.release_resources();
        self.has_resources = false;
      }
    } else {
      self.idle_since = None;
    }

    self.diagnostics.tick_finished(started.elapsed());
  }

  /// Registers the thumbnails again where they're stacked differently
  /// than the windows they show.
  ///
  /// DWM draws the thumbnail that was registered last on top, so a
  /// thumbnail is moved up by registering it again. Everything that's
  /// above the lowest misplaced thumbnail is registered again to keep the
  /// order of the rest. Animations whose thumbnail can't be registered
  /// again are aborted.
  ///
  /// Returns how many thumbnails were registered again.
  fn restack(
    &mut self,
    now: Instant,
    emit: &mut impl FnMut(AnimationUpdate),
  ) -> u32 {
    self.needs_restack = false;

    let thumbnail_count = self
      .animations
      .iter()
      .filter(|animation| animation.thumbnail.is_some())
      .count();

    if thumbnail_count < 2 {
      return 0;
    }

    let z_order = self.backend.z_order();

    // Rank every handle once. The first occurrence wins for duplicated
    // handles, which matches `position` on the z-order vector.
    let mut rank_by_handle = HashMap::with_capacity(z_order.len());

    for (rank, handle) in z_order.iter().enumerate() {
      rank_by_handle.entry(*handle).or_insert(rank);
    }

    let mut current = (0..self.animations.len())
      .filter(|&index| self.animations[index].thumbnail.is_some())
      .collect::<Vec<_>>();

    current.sort_by_key(|&index| self.animations[index].registered_at);

    // Bottom-most windows are registered first. Windows that are gone
    // from the z-order go to the bottom; the stable sort keeps them in
    // registration order.
    let mut desired = current.clone();

    desired.sort_by_key(|&index| {
      let animation = &self.animations[index];
      (
        Reverse(
          rank_by_handle
            .get(&animation.handle)
            .copied()
            .unwrap_or(usize::MAX),
        ),
        animation.registered_at,
      )
    });

    let Some(first_misplaced) = current
      .iter()
      .zip(&desired)
      .position(|(current, desired)| current != desired)
    else {
      return 0;
    };

    let mut failed = Vec::new();
    let mut reregistered = 0;

    for &index in &desired[first_misplaced..] {
      if self.reregister(index) {
        reregistered += 1;
      } else {
        failed.push(index);
      }
    }

    // Remove from the back, so that indices stay valid.
    failed.sort_unstable_by(|a, b| b.cmp(a));

    for index in failed {
      let animation = self.animations.remove(index);

      self.diagnostics.ended(
        animation.group,
        now,
        EndReason::Aborted("restack"),
      );

      emit(AnimationUpdate::Aborted {
        window_id: animation.window_id,
        sequence: animation.sequence,
      });
    }

    reregistered
  }

  /// Registers the thumbnail of the animation at `index` again, on top of
  /// the others, and draws it as it was drawn before.
  ///
  /// Returns `false` if that failed, in which case the animation has no
  /// thumbnail and must be removed.
  fn reregister(&mut self, index: usize) -> bool {
    let animation = &mut self.animations[index];

    if let Some(thumbnail) = animation.thumbnail.take() {
      self.backend.unregister(thumbnail);
    }

    let thumbnail = match self.backend.register(animation.handle) {
      Ok(thumbnail) => thumbnail,
      Err(err) => {
        tracing::warn!("Failed to register window thumbnail again: {err}");
        return false;
      }
    };

    self.registrations += 1;
    animation.registered_at = self.registrations;
    animation.thumbnail = Some(thumbnail);

    if let Some(frame) = &animation.last_drawn {
      if let Err(err) = self.backend.update(thumbnail, frame) {
        tracing::warn!("Failed to draw window thumbnail again: {err}");
        self.backend.unregister(thumbnail);
        animation.thumbnail = None;
        return false;
      }
    }

    true
  }

  /// Starts the tweens of the groups whose animations are ready.
  ///
  /// A group normally waits until every animation in it is ready, so that
  /// its windows move in unison. If a window is delayed (e.g. an incoming
  /// window that hasn't settled yet), the ready windows start once the
  /// synchronization budget ran out, and the delayed windows join the
  /// group's timeline when they're ready (see [`Worker::start_group`]).
  fn start_ready_groups(&mut self, now: Instant) {
    let pending_groups = self
      .animations
      .iter()
      .filter(|animation| {
        matches!(
          animation.phase,
          Phase::Covering { .. } | Phase::Settling { .. }
        )
      })
      .map(|animation| animation.group)
      .collect::<HashSet<_>>();

    // Groups to start in this tick, with whether they start while a window
    // of the group is still delayed.
    let mut groups_to_start = Vec::new();

    for animation in &self.animations {
      if !matches!(animation.phase, Phase::Ready { .. }) {
        continue;
      }

      let group = animation.group;

      if groups_to_start.iter().any(|(started, _)| *started == group) {
        continue;
      }

      let is_blocked = pending_groups.contains(&group)
        && !self.started_groups.contains_key(&group);

      if !is_blocked {
        groups_to_start.push((group, false));
        continue;
      }

      // The budget is measured from the first tick where the group had a
      // ready window but was still blocked.
      let since = *self.sync_wait_since.entry(group).or_insert(now);

      let is_budget_exceeded = self.sync_budget().is_some_and(|budget| {
        now.saturating_duration_since(since) >= budget
      });

      if is_budget_exceeded {
        groups_to_start.push((group, true));
      }
    }

    for (group, is_budget_exceeded) in groups_to_start {
      self.start_group(group, now, is_budget_exceeded);
    }
  }

  /// Starts the ready animations of a group under its shared timeline.
  ///
  /// The first window to start sets the timeline: every tween of the
  /// group ends together at its end. Windows that become ready later get
  /// what's left of the timeline, so they never pop in or animate
  /// independently of the group. A window that's ready after the timeline
  /// ended keeps its own timing, since it can't join a timeline that's
  /// over.
  fn start_group(
    &mut self,
    group: u64,
    now: Instant,
    is_budget_exceeded: bool,
  ) {
    if is_budget_exceeded {
      self.diagnostics.timeout(group, "sync_budget");
    }

    let ends_at = if let Some(timeline) = self.started_groups.get(&group) {
      timeline.ends_at
    } else {
      let longest = self
        .animations
        .iter()
        .filter(|animation| {
          animation.group == group
            && matches!(animation.phase, Phase::Ready { .. })
        })
        .map(|animation| animation.target.timing.duration)
        .max()
        .unwrap_or_default();

      let ends_at = now + longest;

      self.started_groups.insert(group, GroupTimeline { ends_at });

      ends_at
    };

    for animation in &mut self.animations {
      if animation.group != group {
        continue;
      }

      let Phase::Ready { start } = &animation.phase else {
        continue;
      };

      let start = start.clone();
      let timing = joined_timing(ends_at, animation.target.timing, now);
      let to = animation.target.to.clone();

      tracing::debug!(
        "Starting window animation (id={}, group={}).",
        animation.window_id,
        group
      );

      animation.phase = Phase::Running {
        tween: Tween::new(start, to, now, timing),
      };

      self.diagnostics.tween_started(group, now);

      // The main thread positioned the window (and set its z-order)
      // before the animation was released, so this is when the windows'
      // stacking is settled.
      self.needs_restack = true;
    }
  }

  /// Time that a group may wait for delayed windows before its ready
  /// windows start anyway.
  ///
  /// `None` if bounded synchronization is disabled or the refresh period
  /// isn't known yet (it's measured from the frames of the animation).
  fn sync_budget(&self) -> Option<Duration> {
    if self.sync_budget_refreshes == 0 {
      return None;
    }

    let refresh = self.refresh_estimate?;

    Some(refresh.saturating_mul(self.sync_budget_refreshes))
  }

  /// Drops the bookkeeping of groups that have no animations left.
  fn prune_groups(&mut self) {
    self.started_groups.retain(|group, _| {
      self.animations.iter().any(|a| a.group == *group)
    });

    self.sync_wait_since.retain(|group, _| {
      self.animations.iter().any(|a| a.group == *group)
    });
  }

  /// Blocks until the next composition frame.
  pub fn end_frame(&mut self) {
    let started = Instant::now();

    self.backend.end_frame();

    let now = Instant::now();

    // The shortest recent interval is the refresh period: the compositor
    // paces the worker, and no frame can complete faster than one refresh.
    if let Some(last) = self.last_frame_end {
      if self.refresh_samples.len() == REFRESH_SAMPLES {
        self.refresh_samples.pop_front();
      }

      self
        .refresh_samples
        .push_back(now.saturating_duration_since(last));

      self.refresh_estimate = self.refresh_samples.iter().min().copied();
    }

    self.last_frame_end = Some(now);

    let backend = self.backend.diagnostics();

    self.diagnostics.frame(
      now,
      now.saturating_duration_since(started),
      &backend,
    );

    self.frame += 1;
  }

  /// Removes all animations and their thumbnails, and releases the
  /// backend's resources.
  ///
  /// The removed animations end with `reason` in the diagnostics.
  pub fn clear(&mut self, now: Instant, reason: EndReason) {
    for animation in self.animations.drain(..) {
      if let Some(thumbnail) = animation.thumbnail {
        self.backend.unregister(thumbnail);
      }

      self.diagnostics.ended(animation.group, now, reason);
    }

    self.started_groups.clear();
    self.sync_wait_since.clear();

    self.backend.release_resources();
    self.has_resources = false;
  }

  /// Reports every animation as aborted, and removes them with their
  /// thumbnails.
  ///
  /// Used when the worker can't continue, so that the main thread applies
  /// the final state of the windows. The reports are emitted before the
  /// backend is touched, since that's what may have failed.
  pub fn abort_all(&mut self, emit: &mut impl FnMut(AnimationUpdate)) {
    let now = Instant::now();

    for animation in &self.animations {
      emit(AnimationUpdate::Aborted {
        window_id: animation.window_id,
        sequence: animation.sequence,
      });
    }

    self.clear(now, EndReason::Aborted("worker_failed"));
  }

  fn find(
    &mut self,
    window_id: Uuid,
    sequence: u64,
  ) -> Option<&mut Animation<B::Id>> {
    self.animations.iter_mut().find(|animation| {
      animation.window_id == window_id && animation.sequence == sequence
    })
  }

  /// Removes the animation of a window and its thumbnail, if any.
  fn remove(&mut self, window_id: Uuid) {
    let backend = &mut self.backend;

    self.animations.retain(|animation| {
      if animation.window_id != window_id {
        return true;
      }

      if let Some(thumbnail) = animation.thumbnail {
        backend.unregister(thumbnail);
      }

      false
    });
  }

  /// Starts drawing an animation, replacing the animation of the same
  /// window, if any.
  fn begin(
    &mut self,
    request: BeginRequest,
    now: Instant,
    emit: &mut impl FnMut(AnimationUpdate),
  ) {
    let group = request.group;

    self.has_resources = true;

    // The grace period starts when the last animation ends, not before it
    // began.
    self.idle_since = None;

    let aborted = AnimationUpdate::Aborted {
      window_id: request.window_id,
      sequence: request.sequence,
    };

    let mut last_drawn = None;

    let (phase, thumbnail) = match request.start {
      StartFrame::Cover => {
        // Cover the window exactly where it currently is, so that hiding
        // the window underneath doesn't change what's on screen.
        let Some(current) = self.backend.window_frame(request.handle)
        else {
          emit(aborted);
          self.diagnostics.ended(
            group,
            now,
            EndReason::Aborted("window_gone"),
          );
          return;
        };

        let resources_before = self.backend.diagnostics();
        let registering = Instant::now();

        let thumbnail = match self.backend.register(request.handle) {
          Ok(thumbnail) => thumbnail,
          Err(err) => {
            tracing::warn!("Failed to register window thumbnail: {err}");
            emit(aborted);
            self.diagnostics.ended(
              group,
              now,
              EndReason::Aborted("register_failed"),
            );
            return;
          }
        };

        let resources_after = self.backend.diagnostics();
        self.diagnostics.thumbnail_registered(
          group,
          registering.elapsed(),
          resources_after.resource_creations
            > resources_before.resource_creations,
        );

        let start = Frame::opaque(current);

        match self.draw(request.handle, thumbnail, &start, None) {
          Ok(drawn) => {
            last_drawn = Some(drawn);
            self.diagnostics.cover_drawn(group, Instant::now());
          }
          Err(err) => {
            tracing::warn!("Failed to draw window thumbnail: {err}");
            self.backend.unregister(thumbnail);
            emit(aborted);
            self.diagnostics.ended(
              group,
              now,
              EndReason::Aborted("draw_failed"),
            );
            return;
          }
        }

        let phase = Phase::Covering {
          start,
          drawn_in_frame: self.frame,
          is_reported: false,
          since: now,
        };

        self.needs_restack = true;

        (phase, Some(thumbnail))
      }
      StartFrame::Hidden { from, settle } => (
        Phase::Settling {
          from,
          settle,
          since: now,
          initial_frame: self.backend.window_frame(request.handle),
          last_frame: None,
          stable_frames: 0,
        },
        None,
      ),
    };

    self.registrations += 1;

    tracing::debug!(
      "Animating window (id={}, group={}) to {:?}.",
      request.window_id,
      request.group,
      request.target.to
    );

    self.animations.push(Animation {
      window_id: request.window_id,
      sequence: request.sequence,
      handle: request.handle,
      group: request.group,
      target: request.target,
      thumbnail,
      registered_at: self.registrations,
      last_drawn,
      phase,
    });
  }

  /// Advances the animation at `index` to the given time.
  ///
  /// Returns the final update of the animation if it's over, along with
  /// why it ended, in which case the caller removes it.
  fn advance(
    &mut self,
    index: usize,
    now: Instant,
    emit: &mut impl FnMut(AnimationUpdate),
  ) -> Option<(AnimationUpdate, EndReason)> {
    let frame = self.frame;
    let animation = &mut self.animations[index];

    let window_id = animation.window_id;
    let sequence = animation.sequence;
    let group = animation.group;
    let aborted = AnimationUpdate::Aborted {
      window_id,
      sequence,
    };

    match &mut animation.phase {
      Phase::Covering {
        drawn_in_frame,
        is_reported,
        since,
        ..
      } => {
        if !*is_reported && frame > *drawn_in_frame {
          *is_reported = true;
          emit(AnimationUpdate::Covered {
            window_id,
            sequence,
          });
          self.diagnostics.covered(group, now);
        }

        if now.saturating_duration_since(*since) > RELEASE_TIMEOUT {
          tracing::warn!("Covered window was not released in time.");
          self.diagnostics.timeout(group, "release");
          return Some((aborted, EndReason::Aborted("release_timeout")));
        }

        None
      }
      Phase::Settling {
        from,
        settle,
        since,
        initial_frame,
        last_frame,
        stable_frames,
      } => {
        let current_frame = self.backend.window_frame(animation.handle);

        let is_at_target = current_frame
          .as_ref()
          .is_some_and(|frame| is_near(frame, settle));

        // A window that hasn't left its initial frame hasn't processed the
        // move yet, so it can't be settled however long it stays there.
        let has_moved =
          current_frame.is_some() && current_frame != *initial_frame;

        if has_moved && current_frame == *last_frame {
          *stable_frames += 1;
        } else {
          *stable_frames = 0;
        }

        *last_frame = current_frame;

        let elapsed = now.saturating_duration_since(*since);

        let is_timed_out = elapsed >= SETTLE_TIMEOUT;
        let timed_out =
          !is_at_target && *stable_frames < SETTLE_STABLE_FRAMES;

        if timed_out {
          if !is_timed_out {
            return None;
          }

          tracing::debug!(
            "Window didn't reach its position in time: {window_id}"
          );
        }

        let from = from.clone();

        self.diagnostics.settled(group, elapsed, timed_out);
        self.show_settled(index, from)
      }
      Phase::Ready { .. } => None,
      Phase::Running { .. } => self
        .draw_running(index, now, emit)
        .map(|update| (update, EndReason::Finished)),
      Phase::AwaitingReveal { since } => {
        if now.saturating_duration_since(*since) > REVEAL_TIMEOUT {
          tracing::warn!("Window was not revealed in time.");
          self.diagnostics.timeout(group, "reveal");
          return Some((aborted, EndReason::Aborted("reveal_timeout")));
        }

        None
      }
      Phase::AwaitingUncloak { since } => {
        // The window may be uncloaked without being composed yet. The
        // thumbnail is kept until the next frame completes, so that the
        // swap from the thumbnail to the window is seamless.
        if !self.backend.is_cloaked(animation.handle) {
          animation.phase = Phase::Draining { frame };
        } else if now.saturating_duration_since(*since) > UNCLOAK_TIMEOUT {
          self.diagnostics.timeout(group, "uncloak");
          animation.phase = Phase::Draining { frame };
        }

        None
      }
      Phase::Draining { frame: drain_frame } => (frame > *drain_frame)
        .then_some((
          AnimationUpdate::Removed {
            window_id,
            sequence,
          },
          EndReason::Finished,
        )),
    }
  }

  /// Registers the thumbnail of the animation at `index`, whose hidden
  /// window settled, and draws it at `from`. The animation is ready to
  /// start afterwards.
  ///
  /// Returns the final update of the animation if that failed.
  fn show_settled(
    &mut self,
    index: usize,
    from: Frame,
  ) -> Option<(AnimationUpdate, EndReason)> {
    let animation = &self.animations[index];
    let handle = animation.handle;
    let clip = animation.target.clip.clone();
    let group = animation.group;

    let aborted = AnimationUpdate::Aborted {
      window_id: animation.window_id,
      sequence: animation.sequence,
    };

    let resources_before = self.backend.diagnostics();
    let registering = Instant::now();

    let thumbnail = match self.backend.register(handle) {
      Ok(thumbnail) => thumbnail,
      Err(err) => {
        tracing::warn!("Failed to register window thumbnail: {err}");
        return Some((aborted, EndReason::Aborted("register_failed")));
      }
    };

    let resources_after = self.backend.diagnostics();
    self.diagnostics.thumbnail_registered(
      group,
      registering.elapsed(),
      resources_after.resource_creations
        > resources_before.resource_creations,
    );

    self.registrations += 1;
    self.needs_restack = true;

    let animation = &mut self.animations[index];
    animation.thumbnail = Some(thumbnail);
    animation.registered_at = self.registrations;

    match self.draw(handle, thumbnail, &from, clip.as_ref()) {
      Ok(drawn) => {
        let animation = &mut self.animations[index];
        animation.last_drawn = Some(drawn);
        animation.phase = Phase::Ready { start: from };

        None
      }
      Err(err) => {
        tracing::warn!("Failed to draw window thumbnail: {err}");
        Some((aborted, EndReason::Aborted("draw_failed")))
      }
    }
  }

  /// Draws the tween of the running animation at `index`, and moves the
  /// animation on once the tween is done.
  ///
  /// Returns the final update of the animation if it's over.
  fn draw_running(
    &mut self,
    index: usize,
    now: Instant,
    emit: &mut impl FnMut(AnimationUpdate),
  ) -> Option<AnimationUpdate> {
    let animation = &self.animations[index];

    let (Phase::Running { tween }, Some(thumbnail)) =
      (&animation.phase, animation.thumbnail)
    else {
      return None;
    };

    let frame = tween.sample(now);
    let is_finished = tween.is_finished(now);
    let window_id = animation.window_id;
    let sequence = animation.sequence;
    let group = animation.group;
    let end_visible = animation.target.end_visible;
    let clip = animation.target.clip.clone();
    let handle = animation.handle;

    match self.draw(handle, thumbnail, &frame, clip.as_ref()) {
      Ok(drawn) => {
        let moved = self.animations[index]
          .last_drawn
          .as_ref()
          .is_some_and(|last| *last != drawn);

        self.animations[index].last_drawn = Some(drawn);

        if moved {
          self.diagnostics.moved(group, now);
        }
      }
      Err(err) => {
        tracing::warn!("Failed to draw window thumbnail: {err}");

        return Some(AnimationUpdate::Aborted {
          window_id,
          sequence,
        });
      }
    }

    if !is_finished {
      return None;
    }

    self.diagnostics.tween_finished(group, now);

    if !end_visible {
      return Some(AnimationUpdate::Removed {
        window_id,
        sequence,
      });
    }

    self.animations[index].phase = Phase::AwaitingReveal { since: now };

    emit(AnimationUpdate::Finished {
      window_id,
      sequence,
    });

    None
  }

  /// Draws the thumbnail of the window with the given handle at the given
  /// frame, clipped to `clip`.
  ///
  /// Returns how the thumbnail was drawn.
  fn draw(
    &mut self,
    handle: WindowId,
    thumbnail: B::Id,
    frame: &Frame,
    clip: Option<&Rect>,
  ) -> anyhow::Result<ThumbnailFrame> {
    // The source is sized from the window rect, since DWM reads `rcSource`
    // in window rect coordinates (which include the invisible resize
    // borders), while the visible frame size is what DWM reports as the
    // source size. The window rect is queried on every draw, because the
    // thumbnail is live and the window may be resized mid-animation.
    let source_size =
      self.backend.window_frame(handle).map_or(
        (frame.rect.width(), frame.rect.height()),
        |window_rect| (window_rect.width(), window_rect.height()),
      );

    // Opacity is within `0.0..=1.0`, so the cast can't truncate.
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    let opacity = (frame.opacity * 255.0).round() as u8;

    let thumbnail_frame =
      match clip_thumbnail(&frame.rect, source_size, clip) {
        Some(clipped) => ThumbnailFrame {
          destination: clipped.destination,
          source: clipped.source,
          opacity,
          is_visible: opacity > 0,
        },
        None => ThumbnailFrame {
          destination: frame.rect.clone(),
          source: Rect::from_xy(0, 0, source_size.0, source_size.1),
          opacity,
          is_visible: false,
        },
      };

    self.backend.update(thumbnail, &thumbnail_frame)?;

    Ok(thumbnail_frame)
  }
}

/// Whether every edge of `rect` is within the settle tolerance of
/// `expected`.
fn is_near(rect: &Rect, expected: &Rect) -> bool {
  (rect.left - expected.left).abs() <= SETTLE_TOLERANCE_PX
    && (rect.top - expected.top).abs() <= SETTLE_TOLERANCE_PX
    && (rect.right - expected.right).abs() <= SETTLE_TOLERANCE_PX
    && (rect.bottom - expected.bottom).abs() <= SETTLE_TOLERANCE_PX
}

/// Timing for a tween of a group that ends at `ends_at` and starts at
/// `now`: the group's remaining time if it's shorter than the requested
/// duration.
fn joined_timing(
  ends_at: Instant,
  timing: Timing,
  now: Instant,
) -> Timing {
  let remaining = ends_at.saturating_duration_since(now);

  if remaining == Duration::ZERO || remaining >= timing.duration {
    timing
  } else {
    Timing {
      duration: remaining,
      ..timing
    }
  }
}

/// Synchronization budget from its value, in refresh intervals.
///
/// Missing or invalid values use the default; `0` disables bounded
/// synchronization.
fn parse_sync_budget(value: Option<&str>) -> u32 {
  value
    .and_then(|value| value.trim().parse().ok())
    .unwrap_or(DEFAULT_SYNC_BUDGET_REFRESHES)
}

/// Synchronization budget configured in the environment.
#[cfg(not(test))]
fn sync_budget_refreshes_from_env() -> u32 {
  parse_sync_budget(std::env::var(SYNC_BUDGET_VAR).ok().as_deref())
}

/// Synchronization budget in tests, where it's set on the worker directly
/// to keep tests independent of the environment.
#[cfg(test)]
fn sync_budget_refreshes_from_env() -> u32 {
  DEFAULT_SYNC_BUDGET_REFRESHES
}

/// Spawns the animation worker thread, drawing with DWM thumbnails.
///
/// Returns `None` if the thread could not be spawned, in which case
/// window animations are unavailable.
///
/// The worker closes the returned channel when it stops, so sending a
/// command fails once the worker is gone.
#[cfg(target_os = "windows")]
pub fn spawn(
  update_tx: tokio::sync::mpsc::UnboundedSender<AnimationUpdate>,
) -> Option<mpsc::Sender<WorkerCommand>> {
  let (command_tx, command_rx) = mpsc::channel();

  std::thread::Builder::new()
    .name("animation-worker".to_owned())
    .spawn(move || {
      run(
        Worker::new(dwm::DwmBackend::default()),
        &command_rx,
        &mut |update| {
          // The receiver is only gone while the WM exits.
          let _ = update_tx.send(update);
        },
      );
    })
    .map_err(|err| {
      tracing::error!("Failed to spawn animation worker: {err}");
    })
    .ok()?;

  Some(command_tx)
}

/// Runs the worker until every command sender is dropped, or until it
/// panics.
///
/// A panic doesn't leave windows stranded: every animation is reported as
/// aborted and all thumbnails are removed. The command channel is closed
/// when the caller drops `command_rx` after this returns.
#[cfg_attr(not(target_os = "windows"), allow(dead_code))]
fn run<B: ThumbnailBackend>(
  mut worker: Worker<B>,
  command_rx: &mpsc::Receiver<WorkerCommand>,
  emit: &mut impl FnMut(AnimationUpdate),
) {
  let result = panic::catch_unwind(AssertUnwindSafe(|| {
    run_loop(&mut worker, command_rx, emit);
  }));

  match result {
    Ok(()) => worker.clear(Instant::now(), EndReason::Cancelled),
    Err(payload) => {
      tracing::error!(
        "Animation worker panicked; animations are disabled: {}",
        panic_message(payload.as_ref())
      );

      // Cleaning up uses the state that the panic may have left
      // inconsistent, so a second panic is contained as well.
      let cleanup = panic::catch_unwind(AssertUnwindSafe(|| {
        worker.abort_all(emit);
      }));

      if cleanup.is_err() {
        tracing::error!("Animation worker failed to clean up.");
      }
    }
  }
}

/// Text of a panic payload.
fn panic_message(payload: &(dyn Any + Send)) -> &str {
  payload
    .downcast_ref::<&str>()
    .copied()
    .or_else(|| payload.downcast_ref::<String>().map(String::as_str))
    .unwrap_or("unknown panic")
}

/// Applies commands and draws frames until every command sender is
/// dropped.
fn run_loop<B: ThumbnailBackend>(
  worker: &mut Worker<B>,
  command_rx: &mpsc::Receiver<WorkerCommand>,
  emit: &mut impl FnMut(AnimationUpdate),
) {
  loop {
    // Sleep until there's something to do while idle: the next command,
    // or the moment that the overlay is released.
    if worker.is_idle() {
      let now = Instant::now();

      let command = match worker.release_deadline(now) {
        Some(deadline) => {
          match command_rx
            .recv_timeout(deadline.saturating_duration_since(now))
          {
            Ok(command) => Some(command),
            Err(mpsc::RecvTimeoutError::Timeout) => None,
            Err(mpsc::RecvTimeoutError::Disconnected) => return,
          }
        }
        None => match command_rx.recv() {
          Ok(command) => Some(command),
          Err(mpsc::RecvError) => return,
        },
      };

      if let Some(command) = command {
        worker.handle(command, Instant::now(), emit);
      }
    }

    // Apply pending commands to this frame, so that retargets and
    // cancellations take effect immediately.
    loop {
      match command_rx.try_recv() {
        Ok(command) => worker.handle(command, Instant::now(), emit),
        Err(mpsc::TryRecvError::Empty) => break,
        Err(mpsc::TryRecvError::Disconnected) => return,
      }
    }

    worker.tick(Instant::now(), emit);

    // Pace the animation at the display refresh rate.
    if !worker.is_idle() {
      worker.end_frame();
    }
  }
}

/// Thumbnail backend using DWM thumbnails.
#[cfg(target_os = "windows")]
mod dwm {
  use std::time::Duration;

  use wm_platform::{
    dwm_flush, is_window_cloaked, top_level_z_order, window_frame, Rect,
    ThumbnailFrame, ThumbnailId, ThumbnailOverlay, WindowId,
  };

  use super::{BackendDiagnostics, ThumbnailBackend};

  /// How long a frame is waited for when the compositor can't be waited
  /// on (about one frame at 60 Hz).
  const FALLBACK_FRAME: Duration = Duration::from_millis(16);

  /// Draws thumbnails on a [`ThumbnailOverlay`], which is created on
  /// demand and released while no animations are in flight.
  #[derive(Default)]
  pub struct DwmBackend {
    overlay: Option<ThumbnailOverlay>,

    /// Number of frames where the compositor couldn't be waited on.
    /// Only the first one of a streak is logged.
    flush_failures: u32,

    /// Number of times the overlay was created, for diagnostics.
    resource_creations: u64,
  }

  impl ThumbnailBackend for DwmBackend {
    type Id = ThumbnailId;

    fn register(
      &mut self,
      handle: WindowId,
    ) -> anyhow::Result<ThumbnailId> {
      let overlay = if let Some(overlay) = self.overlay.as_mut() {
        overlay
      } else {
        self.resource_creations += 1;
        self.overlay.insert(ThumbnailOverlay::new()?)
      };

      Ok(overlay.register(handle.0)?)
    }

    fn update(
      &mut self,
      id: ThumbnailId,
      frame: &ThumbnailFrame,
    ) -> anyhow::Result<()> {
      let overlay = self
        .overlay
        .as_ref()
        .ok_or_else(|| anyhow::anyhow!("No thumbnail overlay."))?;

      Ok(overlay.update(id, frame)?)
    }

    fn unregister(&mut self, id: ThumbnailId) {
      if let Some(overlay) = &mut self.overlay {
        if let Err(err) = overlay.unregister(id) {
          tracing::warn!("Failed to unregister window thumbnail: {err}");
        }
      }
    }

    fn window_frame(&self, handle: WindowId) -> Option<Rect> {
      window_frame(handle.0)
    }

    fn is_cloaked(&self, handle: WindowId) -> bool {
      is_window_cloaked(handle.0)
    }

    fn z_order(&self) -> Vec<WindowId> {
      top_level_z_order().into_iter().map(WindowId).collect()
    }

    fn end_frame(&mut self) {
      if let Some(overlay) = &self.overlay {
        overlay.pump_messages();
      }

      match dwm_flush() {
        Ok(()) => self.flush_failures = 0,
        Err(err) => {
          // The flush returns immediately when it fails (e.g. in a locked
          // or disconnected session), so frames are paced by sleeping.
          if self.flush_failures == 0 {
            tracing::debug!(
              "Failed to wait for the compositor; pacing frames by \
               sleeping: {err}"
            );
          }

          self.flush_failures = self.flush_failures.saturating_add(1);
          std::thread::sleep(FALLBACK_FRAME);
        }
      }
    }

    fn release_resources(&mut self) {
      self.overlay = None;
    }

    fn sync_displays(&mut self) {
      if let Some(overlay) = &mut self.overlay {
        if let Err(err) = overlay.sync_bounds() {
          tracing::warn!("Failed to resize thumbnail overlay: {err}");
        }
      }
    }

    fn diagnostics(&self) -> BackendDiagnostics {
      BackendDiagnostics {
        resource_creations: self.resource_creations,
        flush_failures: u64::from(self.flush_failures),
        refresh_period: self
          .overlay
          .as_ref()
          .and_then(ThumbnailOverlay::refresh_period),
      }
    }
  }
}

#[cfg(test)]
mod tests {
  use std::collections::HashMap;

  use super::*;
  use crate::animation::{bezier::CubicBezier, timeline::Timing};

  /// Records thumbnail operations instead of drawing.
  #[derive(Default)]
  struct FakeBackend {
    next_id: u32,
    registered: HashMap<u32, WindowId>,
    updates: Vec<(u32, ThumbnailFrame)>,
    frames: HashMap<WindowId, Rect>,
    cloaked: HashMap<WindowId, bool>,
    released: u32,

    /// Number of times a thumbnail registration created the backend's
    /// resources, which the real backend reports for diagnostics.
    resource_creations: u64,

    /// Number of failed compositor waits reported for diagnostics.
    flush_failures: u64,

    /// Z-order of the windows, from the topmost to the bottommost.
    z_order: Vec<WindowId>,

    /// Makes the end of every frame panic, to simulate a worker bug.
    panic_on_end_frame: bool,
  }

  impl FakeBackend {
    /// Windows of the registered thumbnails, from the bottommost to the
    /// topmost (i.e. in the order that they were registered).
    fn stack(&self) -> Vec<WindowId> {
      let mut ids = self.registered.keys().copied().collect::<Vec<_>>();
      ids.sort_unstable();

      ids.iter().map(|id| self.registered[id]).collect()
    }
  }

  impl ThumbnailBackend for FakeBackend {
    type Id = u32;

    fn register(&mut self, handle: WindowId) -> anyhow::Result<u32> {
      // Like the real backend, the first registration of a burst creates
      // the resources and later ones reuse them.
      if self.registered.is_empty() {
        self.resource_creations += 1;
      }

      self.next_id += 1;
      self.registered.insert(self.next_id, handle);
      Ok(self.next_id)
    }

    fn update(
      &mut self,
      id: u32,
      frame: &ThumbnailFrame,
    ) -> anyhow::Result<()> {
      self.updates.push((id, frame.clone()));
      Ok(())
    }

    fn unregister(&mut self, id: u32) {
      self.registered.remove(&id);
    }

    fn window_frame(&self, handle: WindowId) -> Option<Rect> {
      self.frames.get(&handle).cloned()
    }

    fn is_cloaked(&self, handle: WindowId) -> bool {
      self.cloaked.get(&handle).copied().unwrap_or(false)
    }

    fn z_order(&self) -> Vec<WindowId> {
      self.z_order.clone()
    }

    fn end_frame(&mut self) {
      assert!(!self.panic_on_end_frame, "simulated worker bug");
    }

    fn release_resources(&mut self) {
      self.released += 1;
    }

    fn sync_displays(&mut self) {}

    fn diagnostics(&self) -> BackendDiagnostics {
      BackendDiagnostics {
        resource_creations: self.resource_creations,
        flush_failures: self.flush_failures,
        ..Default::default()
      }
    }
  }

  const HANDLE: WindowId = WindowId(42);

  fn rect(x: i32) -> Rect {
    Rect::from_xy(x, 0, 100, 100)
  }

  fn target(x: i32, end_visible: bool) -> Target {
    Target {
      to: Frame::opaque(rect(x)),
      clip: None,
      timing: Timing {
        duration: Duration::from_millis(100),
        curve: CubicBezier::new(0.0, 0.0, 1.0, 1.0),
      },
      end_visible,
    }
  }

  fn begin(
    window_id: Uuid,
    start: StartFrame,
    target: Target,
  ) -> WorkerCommand {
    WorkerCommand::Begin(BeginRequest {
      window_id,
      sequence: 1,
      handle: HANDLE,
      group: 1,
      requested_at: Instant::now(),
      start,
      target,
    })
  }

  /// Runs the worker like the worker thread does: commands, then a tick,
  /// then the end of the composition frame.
  struct Harness {
    worker: Worker<FakeBackend>,
    updates: Vec<AnimationUpdate>,
    now: Instant,
  }

  impl Harness {
    fn new() -> Self {
      let mut backend = FakeBackend::default();
      backend.frames.insert(HANDLE, rect(0));

      Self {
        worker: Worker::new(backend),
        updates: Vec::new(),
        now: Instant::now(),
      }
    }

    fn send(&mut self, command: WorkerCommand) {
      let updates = &mut self.updates;
      self
        .worker
        .handle(command, self.now, &mut |update| updates.push(update));
    }

    fn frame(&mut self, elapsed_ms: u64) {
      self.now += Duration::from_millis(elapsed_ms);
      let updates = &mut self.updates;
      self
        .worker
        .tick(self.now, &mut |update| updates.push(update));
      self.worker.end_frame();
    }

    fn take_updates(&mut self) -> Vec<AnimationUpdate> {
      std::mem::take(&mut self.updates)
    }

    fn last_destination(&self) -> Rect {
      self
        .worker
        .backend
        .updates
        .last()
        .map(|(_, frame)| frame.destination.clone())
        .unwrap()
    }

    fn last_source(&self) -> Rect {
      self
        .worker
        .backend
        .updates
        .last()
        .map(|(_, frame)| frame.source.clone())
        .unwrap()
    }
  }

  #[test]
  fn covers_moves_and_reveals_visible_window() {
    let id = Uuid::new_v4();
    let mut harness = Harness::new();

    harness.send(begin(id, StartFrame::Cover, target(500, true)));

    // The thumbnail covers the window where it currently is.
    assert_eq!(harness.last_destination(), rect(0));
    assert_eq!(harness.take_updates(), vec![]);

    // `Covered` is reported once the covering frame was composed.
    harness.frame(0);
    harness.frame(16);
    assert_eq!(
      harness.take_updates(),
      vec![AnimationUpdate::Covered {
        window_id: id,
        sequence: 1
      }]
    );

    // The main thread hides the window and releases the animation.
    harness.worker.backend.cloaked.insert(HANDLE, true);
    harness.send(WorkerCommand::Release {
      window_id: id,
      sequence: 1,
    });
    harness.frame(0);

    harness.frame(50);
    assert_eq!(harness.last_destination(), rect(250));

    harness.frame(50);
    assert_eq!(harness.last_destination(), rect(500));
    assert_eq!(
      harness.take_updates(),
      vec![AnimationUpdate::Finished {
        window_id: id,
        sequence: 1
      }]
    );

    // The thumbnail stays until the shown window is on screen.
    harness.send(WorkerCommand::Revealed {
      window_id: id,
      sequence: 1,
    });
    harness.frame(16);
    assert_eq!(harness.worker.backend.registered.len(), 1);

    // Once uncloaked, the thumbnail is kept for one more composed frame.
    harness.worker.backend.cloaked.insert(HANDLE, false);
    harness.frame(16);
    assert_eq!(harness.worker.backend.registered.len(), 1);
    harness.frame(16);

    assert!(harness.worker.backend.registered.is_empty());
    assert!(harness.worker.is_idle());
    assert_eq!(
      harness.take_updates(),
      vec![AnimationUpdate::Removed {
        window_id: id,
        sequence: 1
      }]
    );
  }

  #[test]
  fn removes_thumbnail_when_window_ends_hidden() {
    let id = Uuid::new_v4();
    let mut harness = Harness::new();

    harness.send(begin(id, StartFrame::Cover, target(-500, false)));
    harness.frame(0);
    harness.frame(16);
    harness.send(WorkerCommand::Release {
      window_id: id,
      sequence: 1,
    });
    harness.frame(0);
    harness.take_updates();

    harness.frame(100);

    assert!(harness.worker.backend.registered.is_empty());
    assert_eq!(
      harness.take_updates(),
      vec![AnimationUpdate::Removed {
        window_id: id,
        sequence: 1
      }]
    );
  }

  #[test]
  fn waits_for_hidden_window_to_settle() {
    let id = Uuid::new_v4();
    let mut harness = Harness::new();

    harness.send(begin(
      id,
      StartFrame::Hidden {
        from: Frame::opaque(rect(2000)),
        settle: rect(300),
      },
      target(300, true),
    ));

    // The window hasn't reached its final position yet.
    harness.frame(16);
    assert!(harness.worker.backend.registered.is_empty());

    harness.worker.backend.frames.insert(HANDLE, rect(300));
    harness.frame(16);

    assert_eq!(harness.worker.backend.registered.len(), 1);
    assert_eq!(harness.last_destination(), rect(2000));
  }

  #[test]
  fn retargeted_settling_window_waits_for_new_position() {
    let id = Uuid::new_v4();
    let mut harness = Harness::new();

    harness.send(begin(
      id,
      StartFrame::Hidden {
        from: Frame::opaque(rect(2000)),
        settle: rect(300),
      },
      target(300, true),
    ));

    harness.send(WorkerCommand::Retarget {
      window_id: id,
      sequence: 1,
      target: target(600, true),
      window_rect: rect(600),
    });

    // The old position no longer counts as settled.
    harness.worker.backend.frames.insert(HANDLE, rect(300));
    harness.frame(16);
    assert!(harness.worker.backend.registered.is_empty());

    harness.worker.backend.frames.insert(HANDLE, rect(600));
    harness.frame(16);
    assert_eq!(harness.worker.backend.registered.len(), 1);
  }

  #[test]
  fn retargets_running_animation() {
    let id = Uuid::new_v4();
    let mut harness = Harness::new();

    harness.send(begin(id, StartFrame::Cover, target(500, true)));
    harness.frame(0);
    harness.frame(16);
    harness.send(WorkerCommand::Release {
      window_id: id,
      sequence: 1,
    });
    harness.frame(0);
    harness.frame(50);
    assert_eq!(harness.last_destination(), rect(250));

    harness.send(WorkerCommand::Retarget {
      window_id: id,
      sequence: 1,
      target: target(1250, true),
      window_rect: rect(1250),
    });

    // Continues from the current frame towards the new target.
    harness.frame(50);
    assert_eq!(harness.last_destination(), rect(750));
  }

  #[test]
  fn starts_tweens_of_group_together() {
    let covered_id = Uuid::new_v4();
    let entering_id = Uuid::new_v4();
    let entering_handle = WindowId(7);
    let mut harness = Harness::new();
    harness
      .worker
      .backend
      .frames
      .insert(entering_handle, rect(300));

    harness.send(begin(
      covered_id,
      StartFrame::Cover,
      target(-500, false),
    ));
    harness.send(WorkerCommand::Begin(BeginRequest {
      window_id: entering_id,
      sequence: 1,
      handle: entering_handle,
      group: 1,
      requested_at: Instant::now(),
      start: StartFrame::Hidden {
        from: Frame::opaque(rect(1000)),
        settle: rect(300),
      },
      target: target(300, true),
    }));

    // The entering window is ready right away, but waits for the covered
    // window of its group to be released.
    harness.frame(16);
    harness.frame(50);
    assert_eq!(harness.last_destination(), rect(1000));

    harness.send(WorkerCommand::Release {
      window_id: covered_id,
      sequence: 1,
    });
    harness.frame(0);
    harness.frame(50);

    // Both tweens are halfway done.
    let destinations = harness
      .worker
      .backend
      .updates
      .iter()
      .rev()
      .take(2)
      .map(|(_, frame)| frame.destination.clone())
      .collect::<Vec<_>>();

    assert!(destinations.contains(&rect(-250)));
    assert!(destinations.contains(&rect(650)));
  }

  #[test]
  fn starts_settled_window_with_adjusted_size() {
    let id = Uuid::new_v4();
    let mut harness = Harness::new();

    harness.send(begin(
      id,
      StartFrame::Hidden {
        from: Frame::opaque(rect(2000)),
        settle: rect(300),
      },
      target(300, true),
    ));

    // The window is moved, but the application keeps it slightly larger
    // than requested.
    harness
      .worker
      .backend
      .frames
      .insert(HANDLE, Rect::from_xy(300, 0, 120, 100));

    for _ in 0..SETTLE_STABLE_FRAMES {
      harness.frame(16);
      assert!(harness.worker.backend.registered.is_empty());
    }

    // Once the frame is stable, the window counts as positioned well
    // before the settle timeout.
    harness.frame(16);
    assert_eq!(harness.worker.backend.registered.len(), 1);
  }

  #[test]
  fn busy_window_that_has_not_moved_does_not_settle_by_stability() {
    let id = Uuid::new_v4();
    let mut harness = Harness::new();

    harness.send(begin(
      id,
      StartFrame::Hidden {
        from: Frame::opaque(rect(2000)),
        settle: rect(300),
      },
      target(300, true),
    ));

    // The application hasn't processed the move yet, so the window stays
    // at its old frame for far more than `SETTLE_STABLE_FRAMES` frames.
    for _ in 0..(SETTLE_STABLE_FRAMES * 3) {
      harness.frame(10);
      assert!(harness.worker.backend.registered.is_empty());
    }

    // The timeout still applies (`SETTLE_TIMEOUT` is 250 ms).
    harness.frame(250);
    assert_eq!(harness.worker.backend.registered.len(), 1);
  }

  #[test]
  fn stacks_thumbnails_in_window_z_order() {
    let (lower_id, upper_id) = (Uuid::new_v4(), Uuid::new_v4());
    let (lower_handle, upper_handle) = (WindowId(1), WindowId(2));
    let mut harness = Harness::new();

    // The window that's animated first is on top of the other one.
    harness.worker.backend.z_order = vec![lower_handle, upper_handle];
    harness.worker.backend.frames.insert(lower_handle, rect(0));
    harness.worker.backend.frames.insert(upper_handle, rect(0));

    for (window_id, handle) in
      [(lower_id, lower_handle), (upper_id, upper_handle)]
    {
      harness.send(WorkerCommand::Begin(BeginRequest {
        window_id,
        sequence: 1,
        handle,
        group: 1,
        requested_at: Instant::now(),
        start: StartFrame::Cover,
        target: target(500, true),
      }));
    }

    // Registration order is the reverse of the z-order, so DWM would draw
    // the thumbnails inverted.
    assert_eq!(
      harness.worker.backend.stack(),
      vec![lower_handle, upper_handle]
    );

    harness.frame(16);

    // The topmost window's thumbnail was registered last.
    assert_eq!(
      harness.worker.backend.stack(),
      vec![upper_handle, lower_handle]
    );

    // Registering again must not leave a thumbnail undrawn.
    for id in harness.worker.backend.registered.keys() {
      assert!(
        harness
          .worker
          .backend
          .updates
          .iter()
          .any(|(updated, _)| { updated == id }),
        "thumbnail {id} was never drawn"
      );
    }

    // Once ordered, nothing is registered again.
    let registrations = harness.worker.backend.next_id;
    harness.frame(16);
    harness.frame(16);
    assert_eq!(harness.worker.backend.next_id, registrations);
  }

  #[test]
  fn keeps_registration_order_of_unknown_windows() {
    let mut harness = Harness::new();
    let other_handle = WindowId(7);
    harness.worker.backend.frames.insert(other_handle, rect(0));

    harness.send(begin(
      Uuid::new_v4(),
      StartFrame::Cover,
      target(500, true),
    ));
    harness.send(WorkerCommand::Begin(BeginRequest {
      window_id: Uuid::new_v4(),
      sequence: 1,
      handle: other_handle,
      group: 1,
      requested_at: Instant::now(),
      start: StartFrame::Cover,
      target: target(500, true),
    }));

    harness.frame(16);

    assert_eq!(harness.worker.backend.next_id, 2);
    assert_eq!(harness.worker.backend.stack(), vec![HANDLE, other_handle]);
  }

  #[test]
  fn releases_resources_after_idle_grace() {
    let id = Uuid::new_v4();
    let mut harness = Harness::new();

    harness.send(begin(id, StartFrame::Cover, target(500, true)));
    assert!(harness.worker.release_deadline(harness.now).is_none());

    harness.send(WorkerCommand::Cancel { window_id: id });
    harness.frame(0);

    // The overlay is kept for the next animation.
    assert_eq!(
      harness.worker.release_deadline(harness.now),
      Some(harness.now + RESOURCE_IDLE_GRACE)
    );

    harness.frame(1000);
    assert_eq!(harness.worker.backend.released, 0);

    harness.frame(500);
    assert_eq!(harness.worker.backend.released, 1);
    assert!(harness.worker.release_deadline(harness.now).is_none());

    // Idle frames don't release again.
    harness.frame(5000);
    assert_eq!(harness.worker.backend.released, 1);
  }

  #[test]
  fn reuses_resources_when_animation_is_replaced() {
    let id = Uuid::new_v4();
    let mut harness = Harness::new();

    harness.send(begin(id, StartFrame::Cover, target(500, true)));
    harness.frame(16);

    // Replacing the only animation leaves the worker idle for a moment.
    harness.send(begin(id, StartFrame::Cover, target(800, true)));
    harness.frame(16);

    assert_eq!(harness.worker.backend.released, 0);

    // The grace period restarts after the last animation.
    harness.send(WorkerCommand::Cancel { window_id: id });
    harness.frame(0);
    harness.frame(1000);
    harness.send(begin(id, StartFrame::Cover, target(500, true)));
    harness.frame(1000);
    harness.frame(16);

    assert_eq!(harness.worker.backend.released, 0);
  }

  #[test]
  fn aborts_every_animation_and_clears_thumbnails() {
    let (first, second) = (Uuid::new_v4(), Uuid::new_v4());
    let mut harness = Harness::new();

    harness.send(begin(first, StartFrame::Cover, target(500, true)));
    harness.send(WorkerCommand::Begin(BeginRequest {
      window_id: second,
      sequence: 1,
      handle: HANDLE,
      group: 1,
      requested_at: Instant::now(),
      start: StartFrame::Hidden {
        from: Frame::opaque(rect(2000)),
        settle: rect(300),
      },
      target: target(300, true),
    }));

    let updates = &mut harness.updates;
    harness.worker.abort_all(&mut |update| updates.push(update));

    assert_eq!(
      harness.take_updates(),
      vec![
        AnimationUpdate::Aborted {
          window_id: first,
          sequence: 1
        },
        AnimationUpdate::Aborted {
          window_id: second,
          sequence: 1
        }
      ]
    );
    assert!(harness.worker.backend.registered.is_empty());
    assert!(harness.worker.is_idle());
  }

  /// Runs a worker on a thread, like the real one, and returns the sender
  /// of its commands, the receiver of its updates, and the thread.
  fn spawn_worker(
    backend: FakeBackend,
  ) -> (
    mpsc::Sender<WorkerCommand>,
    mpsc::Receiver<AnimationUpdate>,
    std::thread::JoinHandle<()>,
  ) {
    let (command_tx, command_rx) = mpsc::channel();
    let (update_tx, update_rx) = mpsc::channel();

    let thread = std::thread::spawn(move || {
      run(Worker::new(backend), &command_rx, &mut |update| {
        let _ = update_tx.send(update);
      });
    });

    (command_tx, update_rx, thread)
  }

  const THREAD_TIMEOUT: Duration = Duration::from_secs(10);

  #[test]
  fn panicking_worker_aborts_animations_and_closes_channel() {
    let id = Uuid::new_v4();

    let mut backend = FakeBackend::default();
    backend.frames.insert(HANDLE, rect(0));
    backend.panic_on_end_frame = true;

    let (command_tx, update_rx, thread) = spawn_worker(backend);

    command_tx
      .send(begin(id, StartFrame::Cover, target(500, true)))
      .unwrap();

    // The animation that the panic interrupted is reported.
    assert_eq!(
      update_rx.recv_timeout(THREAD_TIMEOUT),
      Ok(AnimationUpdate::Aborted {
        window_id: id,
        sequence: 1
      })
    );

    thread.join().unwrap();

    // The main thread finds out that the worker is gone by failing to
    // send to it.
    assert!(command_tx.send(WorkerCommand::DisplaysChanged).is_err());
  }

  #[test]
  fn worker_stops_when_command_channel_closes() {
    let (command_tx, _update_rx, thread) =
      spawn_worker(FakeBackend::default());

    drop(command_tx);

    // Joins instead of hanging, since an idle worker is woken up by the
    // channel closing.
    thread.join().unwrap();
  }

  #[test]
  fn thumbnail_source_uses_window_rect_size() {
    let id = Uuid::new_v4();
    let mut harness = Harness::new();

    // The window's rect is larger than the animation's destination, so
    // sizing the source from the destination would give a different
    // result.
    let window_rect = Rect::from_xy(300, 0, 120, 110);
    harness
      .worker
      .backend
      .frames
      .insert(HANDLE, window_rect.clone());

    harness.send(begin(
      id,
      StartFrame::Hidden {
        from: Frame::opaque(rect(2000)),
        settle: window_rect,
      },
      target(300, true),
    ));
    // The window is settled, so the thumbnail is drawn at `from`.
    harness.frame(16);

    assert_eq!(harness.last_destination(), rect(2000));
    assert_eq!(harness.last_source(), Rect::from_xy(0, 0, 120, 110));
  }

  #[test]
  fn thumbnail_source_follows_window_resize() {
    let id = Uuid::new_v4();
    let mut harness = Harness::new();
    harness
      .worker
      .backend
      .frames
      .insert(HANDLE, Rect::from_xy(0, 0, 120, 110));

    harness.send(begin(id, StartFrame::Cover, target(500, true)));
    harness.frame(0);
    harness.frame(16);
    harness.send(WorkerCommand::Release {
      window_id: id,
      sequence: 1,
    });
    harness.frame(0);
    harness.frame(50);
    assert_eq!(harness.last_source(), Rect::from_xy(0, 0, 120, 110));

    // The window is resized while its thumbnail is animating.
    harness
      .worker
      .backend
      .frames
      .insert(HANDLE, Rect::from_xy(0, 0, 130, 115));
    harness.frame(50);
    assert_eq!(harness.last_source(), Rect::from_xy(0, 0, 130, 115));
  }

  #[test]
  fn cancel_removes_thumbnail() {
    let id = Uuid::new_v4();
    let mut harness = Harness::new();

    harness.send(begin(id, StartFrame::Cover, target(500, true)));
    assert_eq!(harness.worker.backend.registered.len(), 1);

    harness.send(WorkerCommand::Cancel { window_id: id });

    assert!(harness.worker.backend.registered.is_empty());
    assert!(harness.worker.is_idle());
  }

  #[test]
  fn aborts_when_not_released_in_time() {
    let id = Uuid::new_v4();
    let mut harness = Harness::new();

    harness.send(begin(id, StartFrame::Cover, target(500, true)));
    harness.frame(0);
    harness.frame(16);
    harness.take_updates();

    harness.frame(600);

    assert!(harness.worker.backend.registered.is_empty());
    assert_eq!(
      harness.take_updates(),
      vec![AnimationUpdate::Aborted {
        window_id: id,
        sequence: 1
      }]
    );
  }

  #[test]
  fn ignores_commands_for_replaced_animations() {
    let id = Uuid::new_v4();
    let mut harness = Harness::new();

    harness.send(begin(id, StartFrame::Cover, target(500, true)));
    harness.frame(0);
    harness.frame(16);

    // A release for another sequence doesn't start the tween.
    harness.send(WorkerCommand::Release {
      window_id: id,
      sequence: 7,
    });
    harness.frame(50);

    assert_eq!(harness.last_destination(), rect(0));
  }

  #[test]
  fn aborts_when_window_is_gone() {
    let id = Uuid::new_v4();
    let mut harness = Harness::new();
    harness.worker.backend.frames.clear();

    harness.send(begin(id, StartFrame::Cover, target(500, true)));

    assert!(harness.worker.is_idle());
    assert_eq!(
      harness.take_updates(),
      vec![AnimationUpdate::Aborted {
        window_id: id,
        sequence: 1
      }]
    );
  }

  /// Whether the animation of a window is running.
  fn is_running(harness: &Harness, window_id: Uuid) -> bool {
    harness.worker.animations.iter().any(|animation| {
      animation.window_id == window_id
        && matches!(animation.phase, Phase::Running { .. })
    })
  }

  /// A target that takes long enough that a late window can join.
  fn long_target(x: i32, end_visible: bool) -> Target {
    Target {
      to: Frame::opaque(rect(x)),
      clip: None,
      timing: Timing {
        duration: Duration::from_millis(500),
        curve: CubicBezier::new(0.0, 0.0, 1.0, 1.0),
      },
      end_visible,
    }
  }

  /// Starts two animations in one group: one that's ready right away, and
  /// one that never settles.
  fn begin_ready_and_delayed(harness: &mut Harness) -> (Uuid, Uuid) {
    let ready_id = Uuid::new_v4();
    let delayed_id = Uuid::new_v4();
    let delayed_handle = WindowId(7);

    harness
      .worker
      .backend
      .frames
      .insert(delayed_handle, rect(300));

    harness.send(begin(
      ready_id,
      StartFrame::Hidden {
        from: Frame::opaque(rect(2000)),
        settle: rect(0),
      },
      long_target(500, true),
    ));

    harness.send(WorkerCommand::Begin(BeginRequest {
      window_id: delayed_id,
      sequence: 1,
      handle: delayed_handle,
      group: 1,
      requested_at: Instant::now(),
      start: StartFrame::Hidden {
        from: Frame::opaque(rect(3000)),
        settle: rect(9999),
      },
      target: long_target(600, true),
    }));

    (ready_id, delayed_id)
  }

  #[test]
  fn parses_the_sync_budget() {
    assert_eq!(parse_sync_budget(Some("2")), 2);
    assert_eq!(parse_sync_budget(Some(" 3 ")), 3);
    assert_eq!(parse_sync_budget(Some("0")), 0);
    assert_eq!(
      parse_sync_budget(Some("nope")),
      DEFAULT_SYNC_BUDGET_REFRESHES
    );
    assert_eq!(parse_sync_budget(None), DEFAULT_SYNC_BUDGET_REFRESHES);
  }

  #[test]
  fn starts_ready_windows_when_the_sync_budget_runs_out() {
    let mut harness = Harness::new();
    harness.worker.sync_budget_refreshes = 2;

    let (ready_id, delayed_id) = begin_ready_and_delayed(&mut harness);

    // The first frame measures the refresh period.
    harness.frame(16);
    assert!(!is_running(&harness, ready_id));

    // Within the two-refresh budget the group still waits.
    harness.frame(16);
    assert!(!is_running(&harness, ready_id));

    // The budget ran out: the ready window starts without the delayed one.
    harness.frame(16);
    assert!(is_running(&harness, ready_id));
    assert!(!is_running(&harness, delayed_id));
  }

  #[test]
  fn late_window_joins_the_group_timeline() {
    let mut harness = Harness::new();
    harness.worker.sync_budget_refreshes = 2;

    let (ready_id, delayed_id) = begin_ready_and_delayed(&mut harness);

    harness.frame(16);
    harness.frame(16);
    harness.frame(16);
    assert!(is_running(&harness, ready_id));

    let ends_at = harness.worker.started_groups[&1].ends_at;

    // The delayed window settles by its timeout and joins the timeline
    // instead of starting its own.
    harness.frame(250);
    assert!(is_running(&harness, delayed_id));
    assert_eq!(harness.worker.started_groups[&1].ends_at, ends_at);

    let delayed = harness
      .worker
      .animations
      .iter()
      .find(|animation| animation.window_id == delayed_id)
      .expect("delayed animation is in flight");

    let Phase::Running { tween } = &delayed.phase else {
      panic!("delayed animation is running");
    };

    // It ends with the group, not after it.
    assert!(tween.is_finished(ends_at));
    assert!(!tween.is_finished(
      ends_at.checked_sub(Duration::from_millis(1)).unwrap()
    ));
  }

  #[test]
  fn waits_for_every_window_without_a_sync_budget() {
    let mut harness = Harness::new();
    harness.worker.sync_budget_refreshes = 0;

    let (ready_id, delayed_id) = begin_ready_and_delayed(&mut harness);

    // The legacy behavior: the ready window waits for the never-settling
    // one, however long that takes.
    for _ in 0..10 {
      harness.frame(16);
    }

    assert!(!is_running(&harness, ready_id));

    // Only the settle timeout releases the group.
    harness.frame(250);
    assert!(is_running(&harness, ready_id));
    assert!(is_running(&harness, delayed_id));
  }

  #[test]
  fn starts_all_windows_of_a_group_in_one_tick() {
    let mut harness = Harness::new();
    let ids = (0..4).map(|_| Uuid::new_v4()).collect::<Vec<_>>();

    for id in &ids {
      harness.send(begin(
        *id,
        StartFrame::Hidden {
          from: Frame::opaque(rect(2000)),
          settle: rect(0),
        },
        target(500, true),
      ));
    }

    harness.frame(16);

    assert!(ids.iter().all(|id| is_running(&harness, *id)));
    assert_eq!(harness.worker.started_groups.len(), 1);
  }

  #[test]
  fn multiple_delayed_windows_join_the_timeline() {
    let mut harness = Harness::new();
    harness.worker.sync_budget_refreshes = 2;

    let ready_id = Uuid::new_v4();
    let delayed = [WindowId(7), WindowId(8)];

    for handle in delayed {
      harness.worker.backend.frames.insert(handle, rect(300));
    }

    harness.send(begin(
      ready_id,
      StartFrame::Hidden {
        from: Frame::opaque(rect(2000)),
        settle: rect(0),
      },
      long_target(500, true),
    ));

    let delayed_ids = [Uuid::new_v4(), Uuid::new_v4()];

    for (index, (id, handle)) in
      delayed_ids.iter().zip(delayed).enumerate()
    {
      harness.send(WorkerCommand::Begin(BeginRequest {
        window_id: *id,
        sequence: index as u64,
        handle,
        group: 1,
        requested_at: Instant::now(),
        start: StartFrame::Hidden {
          from: Frame::opaque(rect(3000)),
          settle: rect(9999),
        },
        target: long_target(600, true),
      }));
    }

    harness.frame(16);
    harness.frame(16);
    harness.frame(16);
    assert!(is_running(&harness, ready_id));

    let ends_at = harness.worker.started_groups[&1].ends_at;

    harness.frame(250);

    for id in delayed_ids {
      assert!(is_running(&harness, id));
    }

    assert_eq!(harness.worker.started_groups[&1].ends_at, ends_at);
  }

  #[test]
  fn permanently_unresponsive_window_settles_at_its_timeout() {
    let id = Uuid::new_v4();
    let mut harness = Harness::new();
    harness.worker.sync_budget_refreshes = 0;

    harness.send(begin(
      id,
      StartFrame::Hidden {
        from: Frame::opaque(rect(2000)),
        settle: rect(9999),
      },
      target(500, true),
    ));

    for _ in 0..10 {
      harness.frame(16);
    }

    assert!(!is_running(&harness, id));

    // The settle timeout is the safety fallback.
    harness.frame(100);
    assert!(is_running(&harness, id));
  }

  #[test]
  fn replacing_a_running_animation_prunes_the_old_group() {
    let id = Uuid::new_v4();
    let mut harness = Harness::new();

    harness.send(begin(
      id,
      StartFrame::Hidden {
        from: Frame::opaque(rect(2000)),
        settle: rect(0),
      },
      long_target(500, true),
    ));
    harness.frame(16);
    assert!(harness.worker.started_groups.contains_key(&1));

    // A new switch replaces the animation of the window before the old
    // group ended.
    harness.send(WorkerCommand::Begin(BeginRequest {
      window_id: id,
      sequence: 1,
      handle: HANDLE,
      group: 2,
      requested_at: Instant::now(),
      start: StartFrame::Hidden {
        from: Frame::opaque(rect(3000)),
        settle: rect(0),
      },
      target: long_target(600, true),
    }));

    assert!(!harness.worker.started_groups.contains_key(&1));

    harness.frame(16);
    assert!(harness.worker.started_groups.contains_key(&2));
  }

  #[test]
  fn retargeting_midway_keeps_the_group_timeline() {
    let id = Uuid::new_v4();
    let mut harness = Harness::new();

    harness.send(begin(
      id,
      StartFrame::Hidden {
        from: Frame::opaque(rect(2000)),
        settle: rect(0),
      },
      long_target(500, true),
    ));
    harness.frame(16);

    let ends_at = harness.worker.started_groups[&1].ends_at;

    harness.send(WorkerCommand::Retarget {
      window_id: id,
      sequence: 1,
      target: long_target(-500, false),
      window_rect: rect(0),
    });
    harness.frame(16);

    assert_eq!(harness.worker.started_groups[&1].ends_at, ends_at);
    assert!(is_running(&harness, id));
  }

  #[test]
  fn summarizes_groups_interrupted_by_shutdown() {
    let (tx, rx) = mpsc::sync_channel(8);
    let mut harness = Harness::new();
    harness.worker.diagnostics = Diagnostics::collecting(tx);

    harness.send(begin(
      Uuid::new_v4(),
      StartFrame::Cover,
      target(500, true),
    ));
    harness.send(begin(
      Uuid::new_v4(),
      StartFrame::Hidden {
        from: Frame::opaque(rect(2000)),
        settle: rect(0),
      },
      target(600, true),
    ));
    harness.frame(0);

    harness.worker.abort_all(&mut |_| {});

    let summary = rx.try_recv().expect("summary of the aborted group");
    let text = summary.format();

    assert!(text.contains("windows=2"));
    assert!(text.contains("aborted=2"));
    assert!(text.contains("worker_failed=2"));
  }

  #[test]
  fn counts_failed_compositor_waits_in_the_summary() {
    let (tx, rx) = mpsc::sync_channel(8);
    let mut harness = Harness::new();
    harness.worker.diagnostics = Diagnostics::collecting(tx);
    harness.worker.backend.flush_failures = 2;

    let id = Uuid::new_v4();
    harness.send(begin(id, StartFrame::Cover, target(500, true)));
    harness.frame(0);
    harness.frame(16);
    harness.send(WorkerCommand::Release {
      window_id: id,
      sequence: 1,
    });
    harness.frame(0);
    harness.frame(50);
    harness.frame(50);
    harness.send(WorkerCommand::Revealed {
      window_id: id,
      sequence: 1,
    });
    harness.frame(16);
    harness.frame(16);
    harness.frame(16);

    let summary = rx.try_recv().expect("summary of the finished group");

    assert!(summary.format().contains("flush_failures=2"));
  }

  #[test]
  fn reports_overlay_reuse() {
    let mut harness = Harness::new();

    // A thumbnail from a previous burst keeps the overlay alive.
    let _stale = harness.worker.backend.register(WindowId(999)).unwrap();

    let (tx, rx) = mpsc::sync_channel(8);
    harness.worker.diagnostics = Diagnostics::collecting(tx);

    let id = Uuid::new_v4();
    harness.send(begin(id, StartFrame::Cover, target(500, true)));
    harness.frame(0);
    harness.frame(16);
    harness.send(WorkerCommand::Release {
      window_id: id,
      sequence: 1,
    });
    harness.frame(0);
    harness.frame(50);
    harness.frame(50);
    harness.send(WorkerCommand::Revealed {
      window_id: id,
      sequence: 1,
    });
    harness.frame(16);
    harness.frame(16);
    harness.frame(16);

    let summary = rx.try_recv().expect("summary of the finished group");

    assert!(summary.format().contains("overlay=reused"));
  }

  #[test]
  fn drops_the_group_timeline_when_its_animations_end() {
    let id = Uuid::new_v4();
    let mut harness = Harness::new();

    harness.send(begin(
      id,
      StartFrame::Hidden {
        from: Frame::opaque(rect(2000)),
        settle: rect(0),
      },
      target(500, true),
    ));

    harness.frame(16);
    assert!(harness.worker.started_groups.contains_key(&1));

    harness.frame(150);
    harness.send(WorkerCommand::Revealed {
      window_id: id,
      sequence: 1,
    });
    harness.frame(16);
    harness.frame(16);

    assert!(harness.worker.started_groups.is_empty());
  }

  #[test]
  fn starts_a_settled_group_in_the_same_tick() {
    let id = Uuid::new_v4();
    let mut harness = Harness::new();

    harness.send(begin(
      id,
      StartFrame::Hidden {
        from: Frame::opaque(rect(2000)),
        settle: rect(0),
      },
      target(500, true),
    ));

    // The window is already at its target, so the first tick settles it
    // and must start its tween right away.
    harness.frame(16);

    let animation = harness
      .worker
      .animations
      .iter()
      .find(|animation| animation.window_id == id)
      .expect("animation is still in flight");

    assert!(matches!(animation.phase, Phase::Running { .. }));
  }

  #[test]
  fn reports_diagnostics_for_a_finished_animation() {
    let (tx, rx) = mpsc::sync_channel(8);
    let mut harness = Harness::new();
    harness.worker.diagnostics = Diagnostics::collecting(tx);

    let id = Uuid::new_v4();
    harness.send(begin(id, StartFrame::Cover, target(500, true)));
    harness.frame(0);
    harness.frame(16);
    harness.send(WorkerCommand::Release {
      window_id: id,
      sequence: 1,
    });
    harness.frame(0);
    harness.frame(50);
    harness.frame(50);
    harness.send(WorkerCommand::Revealed {
      window_id: id,
      sequence: 1,
    });
    harness.frame(16);
    harness.frame(16);
    harness.frame(16);

    let summary = rx.try_recv().expect("summary of the finished group");
    let text = summary.format();

    assert!(text.contains("group=1 windows=1 overlay=created"));
    assert!(text.contains("cover_ack="));
    assert!(text.contains("release_latency="));
    assert!(!text.contains("tween_start=-"));
    assert!(!text.contains("finish=-"));
    assert!(!text.contains("removed=-"));
    assert!(!text.contains("ticks=0 "));

    // The group is only summarized once.
    assert!(rx.try_recv().is_err());
  }
}
