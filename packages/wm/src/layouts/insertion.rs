//! Plans for where to insert a new window.
//!
//! Asking a layout where a window goes is a query, so it must not change
//! the container tree: managing a window can still fail after the target
//! is known, and would leave behind whatever the query created (e.g. an
//! empty layout group that fills a whole viewport). A layout therefore
//! answers with an [`InsertionPlan`], which only describes the target.
//! The structure that the plan needs is created when the plan is carried
//! out by [`InsertionPlan::insert_with`], together with the insertion, and
//! is removed again when the insertion fails.

use anyhow::Context;
use wm_common::{TilingDirection, WorkspaceLayout};

use crate::{
  commands::container::{
    attach_container, detach_container, flatten_split_container,
    wrap_in_split_container,
  },
  models::{Container, SplitContainer, Workspace},
  traits::{CommonGetters, TilingDirectionGetters, TilingSizeGetters},
};

/// Where a new window is inserted in the container tree.
///
/// Created by [`super::insertion_target`], and carried out by
/// [`InsertionPlan::insert_with`].
#[derive(Debug, Clone)]
pub enum InsertionPlan {
  /// Insert at `index` of an existing parent.
  Child {
    /// Parent to insert into.
    parent: Container,

    /// Index among the parent's children.
    index: usize,
  },

  /// Wrap `sibling` in a new split container with the given direction,
  /// and insert after it in the split (halving the sibling's space).
  WrapSibling {
    /// Tiling container to wrap.
    sibling: Container,

    /// Workspace that the sibling is in.
    workspace: Workspace,

    /// Tiling direction of the new split container.
    direction: TilingDirection,
  },

  /// Give an existing split container a new tiling direction, and insert
  /// at `index` of it.
  ///
  /// Used when a split holds a single window, so that its direction can
  /// still be chosen for the window that is inserted next to it.
  ReorientSplit {
    /// Split container to insert into.
    split: SplitContainer,

    /// Tiling direction to set on the split.
    direction: TilingDirection,

    /// Index among the split's children.
    index: usize,
  },

  /// Append a new layout group (see `super::groups`) to the end of the
  /// workspace's retained strip, and insert as its first child.
  NewGroup {
    /// Workspace with the retained strip.
    workspace: Workspace,

    /// Layout that arranges the group's windows.
    layout: WorkspaceLayout,

    /// Tiling direction of the new group.
    direction: TilingDirection,
  },
}

/// A change that carrying out a plan made to the container tree, and how
/// to revert it.
enum Created {
  /// Nothing was created.
  Nothing,

  /// A split container wrapping `sibling`'s position.
  Wrap(SplitContainer),

  /// A new layout group.
  Group(SplitContainer),

  /// A split container that has a new direction; holds the previous one.
  Direction(SplitContainer, TilingDirection),
}

impl InsertionPlan {
  /// Workspace that the window is inserted into.
  pub fn workspace(&self) -> anyhow::Result<Workspace> {
    match self {
      Self::Child { parent, .. } => parent.workspace(),
      Self::WrapSibling { workspace, .. }
      | Self::NewGroup { workspace, .. } => Some(workspace.clone()),
      Self::ReorientSplit { split, .. } => split.workspace(),
    }
    .context("No target workspace.")
  }

  /// Creates the structure that the plan needs, and calls `insert` with
  /// the parent and index to insert the window at.
  ///
  /// If `insert` fails, the structure that was created is removed again,
  /// so that a failed insertion leaves the container tree as it was.
  /// `insert` is responsible for leaving nothing attached when it fails.
  pub fn insert_with(
    self,
    insert: impl FnOnce(&Container, usize) -> anyhow::Result<()>,
  ) -> anyhow::Result<()> {
    let (parent, index, created) = self.materialize()?;

    match insert(&parent, index) {
      Ok(()) => Ok(()),
      Err(err) => {
        if let Err(revert_err) = created.revert() {
          tracing::warn!(
            "Failed to revert insertion target: {revert_err:#}"
          );
        }

        Err(err)
      }
    }
  }

  /// Creates the structure that the plan needs.
  ///
  /// Returns the parent and index to insert at, and the change that was
  /// made.
  fn materialize(self) -> anyhow::Result<(Container, usize, Created)> {
    match self {
      Self::Child { parent, index } => {
        Ok((parent, index, Created::Nothing))
      }
      Self::WrapSibling {
        sibling,
        workspace,
        direction,
      } => {
        let parent = sibling.parent().context("No parent.")?;
        let tiling_sibling = sibling.as_tiling_container()?;
        let split =
          SplitContainer::new(direction, workspace.gaps_config());

        wrap_in_split_container(
          &split,
          &parent,
          std::slice::from_ref(&tiling_sibling),
        )?;

        let index = split.child_count();

        Ok((split.clone().into(), index, Created::Wrap(split)))
      }
      Self::ReorientSplit {
        split,
        direction,
        index,
      } => {
        let prev_direction = split.tiling_direction();
        split.set_tiling_direction(direction);

        Ok((
          split.clone().into(),
          index,
          Created::Direction(split, prev_direction),
        ))
      }
      Self::NewGroup {
        workspace,
        layout,
        direction,
      } => {
        let group =
          SplitContainer::new(direction, workspace.gaps_config());
        group.set_layout_group(Some(layout));

        // A group fills a whole viewport of the strip.
        attach_container(
          &group.clone().into(),
          &workspace.clone().into(),
          None,
        )?;
        group.set_tiling_size(1.0);

        Ok((group.clone().into(), 0, Created::Group(group)))
      }
    }
  }
}

#[cfg(test)]
impl InsertionPlan {
  /// Carries out the plan without inserting anything, and returns the
  /// parent and index that a window would be inserted at.
  pub(crate) fn materialized(self) -> (Container, usize) {
    let mut target = None;

    self
      .insert_with(|parent, index| {
        target = Some((parent.clone(), index));
        Ok(())
      })
      .expect("Failed to carry out the plan.");

    target.expect("The plan has a target.")
  }
}

impl Created {
  /// Reverts the change, after the window wasn't inserted.
  fn revert(self) -> anyhow::Result<()> {
    match self {
      Self::Nothing => Ok(()),
      // The sibling is the only child, so flattening puts it back at the
      // size that it had.
      Self::Wrap(split) => flatten_split_container(split),
      Self::Group(group) => {
        if group.child_count() == 0 {
          detach_container(group.into())?;
        }

        Ok(())
      }
      Self::Direction(split, direction) => {
        split.set_tiling_direction(direction);
        Ok(())
      }
    }
  }
}
