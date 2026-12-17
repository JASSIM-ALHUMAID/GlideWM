//! Options of the scrolling and BSP layouts, and the types that validate
//! them.
//!
//! The option structs are declared once with [`layout_options!`], which
//! also generates the matching "overrides" struct that workspaces use to
//! override individual options. The generated structs can't drift apart,
//! since both are produced from the same field list.

use anyhow::bail;
use serde::{Deserialize, Serialize};

use crate::TilingDirection;

/// Declares a layout options struct together with its overrides struct.
///
/// Generates:
///
/// - The options struct, with every field `pub`, deserialized with
///   `#[serde(default)]` and rejecting unknown fields.
/// - A [`Default`] impl, built from the default value declared next to
///   each field.
/// - A `<Name>Overrides` struct with the same fields wrapped in
///   [`Option`], where `None` means "inherit".
/// - `apply_to` and `is_empty` on the overrides struct.
///
/// Both structs use camelCase keys in both directions, so that the IPC
/// JSON representation round-trips. The user config file keeps working
/// with its `snake_case` spellings through per-field `alias` attributes.
macro_rules! layout_options {
  (
    $(#[$struct_meta:meta])*
    pub struct $name:ident, overrides $overrides:ident {
      $(
        $(#[$field_meta:meta])*
        $field:ident: $ty:ty = $default:expr
      ),+ $(,)?
    }
  ) => {
    $(#[$struct_meta])*
    #[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
    #[serde(
      default,
      deny_unknown_fields,
      rename_all = "camelCase"
    )]
    pub struct $name {
      $(
        $(#[$field_meta])*
        pub $field: $ty,
      )+
    }

    impl Default for $name {
      fn default() -> Self {
        Self { $($field: $default),+ }
      }
    }

    #[doc = concat!(
      "Partial overrides for the options of [`", stringify!($name), "`].",
      "\n\nFields that aren't set inherit the value of the config that ",
      "the overrides are applied to."
    )]
    #[derive(Clone, Debug, Default, Deserialize, PartialEq, Serialize)]
    #[serde(
      default,
      deny_unknown_fields,
      rename_all = "camelCase"
    )]
    pub struct $overrides {
      $(
        $(#[$field_meta])*
        pub $field: Option<$ty>,
      )+
    }

    impl $overrides {
      /// Applies the overrides that are set on top of the given config.
      #[must_use]
      // LINT: The macro is generic over the field types, which aren't
      // all `Copy`.
      #[allow(clippy::clone_on_copy)]
      pub fn apply_to(&self, base: &$name) -> $name {
        $name {
          $(
            $field: self
              .$field
              .as_ref()
              .unwrap_or(&base.$field)
              .clone(),
          )+
        }
      }

      /// Whether no overrides are set.
      #[must_use]
      pub fn is_empty(&self) -> bool {
        *self == Self::default()
      }
    }
  };
}

/// A size as a fraction of the viewport.
///
/// Always a finite number in `MIN_VALUE..=1.0`. Out-of-range values are
/// clamped into the range on conversion from `f32`, and non-finite values
/// are rejected, so that `NaN` and infinities can't propagate into
/// tiling sizes. Serializes as a plain number.
#[derive(
  Clone, Copy, Debug, Deserialize, PartialEq, PartialOrd, Serialize,
)]
#[serde(try_from = "f32", into = "f32")]
pub struct ViewportFraction(f32);

impl ViewportFraction {
  /// Smallest valid fraction of the viewport.
  pub const MIN_VALUE: f32 = 0.05;

  /// The whole viewport.
  pub const FULL: Self = Self(1.0);

  /// Creates a fraction from a literal that is known to be valid.
  ///
  /// Meant for constants. When used in a `const` context, an invalid
  /// literal fails the build.
  ///
  /// # Panics
  ///
  /// Panics if the value is outside of `MIN_VALUE..=1.0` (this includes
  /// `NaN`).
  #[must_use]
  pub const fn constant(value: f32) -> Self {
    assert!(
      value >= Self::MIN_VALUE && value <= 1.0,
      "Viewport fractions must be in `MIN_VALUE..=1.0`."
    );

    Self(value)
  }

  /// The fraction as a plain number.
  #[must_use]
  pub const fn get(self) -> f32 {
    self.0
  }
}

impl TryFrom<f32> for ViewportFraction {
  type Error = anyhow::Error;

  /// Clamps the value into `MIN_VALUE..=1.0`.
  ///
  /// Returns an error for non-finite values (`NaN` and infinities),
  /// which have no sensible clamped value.
  fn try_from(value: f32) -> anyhow::Result<Self> {
    if !value.is_finite() {
      bail!("Viewport fractions must be finite numbers, got '{value}'.");
    }

    Ok(Self(value.clamp(Self::MIN_VALUE, 1.0)))
  }
}

impl From<ViewportFraction> for f32 {
  fn from(fraction: ViewportFraction) -> Self {
    fraction.0
  }
}

/// Sizes that the `cycle-preset-size` command cycles through.
///
/// Guaranteed to be non-empty, sorted in ascending order, and free of
/// duplicates. Every size is a valid [`ViewportFraction`]. Serializes as
/// a plain list of numbers.
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(try_from = "Vec<f32>", into = "Vec<f32>")]
pub struct PresetSizes(Vec<ViewportFraction>);

impl PresetSizes {
  /// Creates preset sizes from a fixed, non-empty list of fractions.
  ///
  /// The sizes are sorted and deduplicated.
  #[must_use]
  pub fn new<const N: usize>(sizes: [ViewportFraction; N]) -> Self {
    const { assert!(N > 0, "Preset sizes must contain at least one size.") };

    Self::normalized(sizes.to_vec())
  }

  /// The sizes in ascending order.
  #[must_use]
  pub fn as_slice(&self) -> &[ViewportFraction] {
    &self.0
  }

  /// Sorts and deduplicates the given sizes.
  fn normalized(mut sizes: Vec<ViewportFraction>) -> Self {
    sizes.sort_by(|a, b| a.get().total_cmp(&b.get()));
    sizes.dedup_by(|a, b| (a.get() - b.get()).abs() < f32::EPSILON);

    Self(sizes)
  }
}

impl TryFrom<Vec<f32>> for PresetSizes {
  type Error = anyhow::Error;

  /// Clamps each size into the range of valid viewport fractions, then
  /// sorts and deduplicates them.
  ///
  /// Returns an error for an empty list or for non-finite values.
  fn try_from(sizes: Vec<f32>) -> anyhow::Result<Self> {
    if sizes.is_empty() {
      bail!("Preset sizes must contain at least one size.");
    }

    let sizes = sizes
      .into_iter()
      .map(ViewportFraction::try_from)
      .collect::<anyhow::Result<Vec<_>>>()?;

    Ok(Self::normalized(sizes))
  }
}

impl From<PresetSizes> for Vec<f32> {
  fn from(sizes: PresetSizes) -> Self {
    sizes.0.into_iter().map(f32::from).collect()
  }
}

layout_options! {
  /// Options for the scrolling layout.
  pub struct ScrollConfig, overrides ScrollConfigOverrides {
    /// Axis that the strip of windows scrolls along.
    axis: TilingDirection = TilingDirection::Vertical,

    /// Default width of new strip items as a fraction of the viewport
    /// width. Used while the scroll axis is horizontal. Clamped to
    /// `ViewportFraction::MIN_VALUE..=1.0`.
    #[serde(alias = "window_width")]
    window_width: ViewportFraction = ViewportFraction::constant(0.7),

    /// Default height of new strip items as a fraction of the viewport
    /// height. Used while the scroll axis is vertical. Clamped to
    /// `ViewportFraction::MIN_VALUE..=1.0`.
    #[serde(alias = "window_height")]
    window_height: ViewportFraction = ViewportFraction::constant(0.7),

    /// Widths (as fractions of the viewport width) that the
    /// `cycle-preset-size` command cycles the focused strip item through
    /// while the scroll axis is horizontal.
    ///
    /// Sorted, deduplicated, and clamped on deserialization. Must not be
    /// empty.
    #[serde(alias = "preset_widths")]
    preset_widths: PresetSizes = PresetSizes::new([
      ViewportFraction::constant(0.3),
      ViewportFraction::constant(0.5),
      ViewportFraction::constant(0.7),
      ViewportFraction::FULL,
    ]),

    /// Heights (as fractions of the viewport height) that the
    /// `cycle-preset-size` command cycles the focused strip item through
    /// while the scroll axis is vertical.
    ///
    /// Sorted, deduplicated, and clamped on deserialization. Must not be
    /// empty.
    #[serde(alias = "preset_heights")]
    preset_heights: PresetSizes = PresetSizes::new([
      ViewportFraction::constant(0.5),
      ViewportFraction::FULL,
    ]),

    /// How the focused strip item is scrolled into view.
    align: ScrollAlign = ScrollAlign::Center,

    /// Where new strip items are inserted.
    #[serde(alias = "insert_position")]
    insert_position: ScrollInsertPosition =
      ScrollInsertPosition::AfterFocused,

    /// How windows that are scrolled out of the viewport are kept out of
    /// view.
    #[serde(alias = "offscreen_windows")]
    offscreen_windows: OffscreenWindows = OffscreenWindows::Park,
  }
}

impl ScrollConfig {
  /// Minimum size of a strip item as a fraction of the viewport.
  pub const MIN_ITEM_SIZE: f32 = ViewportFraction::MIN_VALUE;

  /// Clamps a strip item size into the range of valid viewport fractions
  /// (`MIN_ITEM_SIZE..=1.0`).
  #[must_use]
  pub fn clamp_item_size(size: f32) -> f32 {
    size.clamp(Self::MIN_ITEM_SIZE, 1.0)
  }

  /// Default size of new strip items for the given scroll axis
  /// (`window_width` for a horizontal axis, `window_height` for a
  /// vertical axis).
  #[must_use]
  pub fn default_item_size(&self, axis: &TilingDirection) -> f32 {
    match axis {
      TilingDirection::Horizontal => self.window_width.get(),
      TilingDirection::Vertical => self.window_height.get(),
    }
  }

  /// Preset sizes for the given scroll axis (`preset_widths` for a
  /// horizontal axis, `preset_heights` for a vertical axis).
  #[must_use]
  pub fn preset_sizes(
    &self,
    axis: &TilingDirection,
  ) -> &[ViewportFraction] {
    match axis {
      TilingDirection::Horizontal => self.preset_widths.as_slice(),
      TilingDirection::Vertical => self.preset_heights.as_slice(),
    }
  }
}

/// How windows of a scrolling workspace that are scrolled out of the
/// viewport are kept out of view.
#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum OffscreenWindows {
  /// Hidden with the configured hide method. Hidden windows aren't listed
  /// in Alt+Tab.
  Hide,

  /// Moved beyond the edges of all monitors while staying shown, so that
  /// they remain listed in Alt+Tab and the taskbar. Focusing one (e.g.
  /// via Alt+Tab) scrolls it into view.
  Park,
}

/// How the viewport scrolls to keep the focused strip item in view.
#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ScrollAlign {
  /// Scroll the least amount required to make the item fully visible.
  Minimal,

  /// Center the focused item in the viewport.
  Center,
}

/// Where new strip items are inserted in a scrolling workspace.
#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ScrollInsertPosition {
  /// Insert at the start of the strip (the top for a vertical scroll
  /// axis, the left for a horizontal one).
  Start,

  /// Insert directly before the focused strip item.
  BeforeFocused,

  /// Insert directly after the focused strip item.
  AfterFocused,

  /// Append to the end of the strip (the bottom for a vertical scroll
  /// axis, the right for a horizontal one).
  End,
}

layout_options! {
  /// Options for the BSP layout.
  pub struct BspConfig, overrides BspConfigOverrides {
    /// How the direction of a new split is chosen when a window splits
    /// the focused window's space.
    #[serde(alias = "automatic_scheme")]
    automatic_scheme: BspAutomaticScheme = BspAutomaticScheme::LongestSide,
  }
}

/// How new split directions are chosen in the BSP layout.
///
/// Mirrors the `automatic_scheme` setting of bspwm.
#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum BspAutomaticScheme {
  /// Split the longer side of the focused container's rect: a wide rect
  /// is cut into side-by-side children, a tall rect into stacked
  /// children.
  LongestSide,

  /// Alternate the split direction with the depth of the tree: children
  /// of a horizontal split are split vertically and vice versa. Splits
  /// at the workspace's root level use the workspace's tiling direction.
  Alternate,
}

#[cfg(test)]
mod tests {
  use super::*;

  /// Shorthand for building a fraction from a valid literal.
  fn fraction(value: f32) -> ViewportFraction {
    ViewportFraction::constant(value)
  }

  #[test]
  fn accepts_valid_fractions() {
    for value in [ViewportFraction::MIN_VALUE, 0.3, 0.5, 1.0] {
      let fraction = ViewportFraction::try_from(value).unwrap();
      assert!((fraction.get() - value).abs() < f32::EPSILON);
    }
  }

  #[test]
  fn clamps_out_of_range_fractions() {
    let clamped = |value| ViewportFraction::try_from(value).unwrap().get();

    assert!((clamped(2.0) - 1.0).abs() < f32::EPSILON);
    assert!((clamped(f32::MAX) - 1.0).abs() < f32::EPSILON);
    assert!(
      (clamped(0.0) - ViewportFraction::MIN_VALUE).abs() < f32::EPSILON
    );
    assert!(
      (clamped(-3.0) - ViewportFraction::MIN_VALUE).abs() < f32::EPSILON
    );
  }

  #[test]
  fn rejects_non_finite_fractions() {
    for value in [f32::NAN, f32::INFINITY, f32::NEG_INFINITY] {
      assert!(ViewportFraction::try_from(value).is_err());
    }
  }

  #[test]
  fn rejects_non_finite_sizes_when_deserializing() {
    for yaml in [
      "window_width: .nan",
      "window_height: .inf",
      "window_width: -.inf",
      "preset_widths: [0.5, .nan]",
    ] {
      assert!(
        serde_yaml::from_str::<ScrollConfig>(yaml).is_err(),
        "Expected '{yaml}' to be rejected."
      );
    }

    assert!(serde_yaml::from_str::<ScrollConfigOverrides>(
      "window_width: .nan"
    )
    .is_err());
  }

  #[test]
  fn clamps_sizes_when_deserializing() {
    let config: ScrollConfig =
      serde_yaml::from_str("window_width: 2.0\nwindow_height: 0.0")
        .unwrap();

    assert_eq!(config.window_width, ViewportFraction::FULL);
    assert!(
      (config.window_height.get() - ViewportFraction::MIN_VALUE).abs()
        < f32::EPSILON
    );

    let overrides: ScrollConfigOverrides =
      serde_yaml::from_str("window_width: 5.0").unwrap();

    assert_eq!(overrides.window_width, Some(ViewportFraction::FULL));
  }

  #[test]
  fn normalizes_preset_sizes() {
    let sizes = PresetSizes::try_from(vec![1.5, 0.5, 0.01, 0.5]).unwrap();

    assert_eq!(
      sizes.as_slice(),
      [
        fraction(ViewportFraction::MIN_VALUE),
        fraction(0.5),
        fraction(1.0)
      ]
    );
  }

  #[test]
  fn rejects_invalid_preset_sizes() {
    assert!(PresetSizes::try_from(vec![]).is_err());
    assert!(PresetSizes::try_from(vec![0.5, f32::NAN]).is_err());
    assert!(PresetSizes::try_from(vec![f32::INFINITY]).is_err());
  }

  #[test]
  fn sorts_const_preset_sizes() {
    let sizes = PresetSizes::new([fraction(1.0), fraction(0.5)]);

    assert_eq!(sizes.as_slice(), [fraction(0.5), fraction(1.0)]);
  }

  /// The serialized output is read by IPC clients, so the keys and plain
  /// number values must stay stable.
  #[test]
  fn serializes_scroll_config_with_plain_values() {
    let yaml = serde_yaml::to_string(&ScrollConfig::default()).unwrap();

    assert_eq!(
      yaml,
      "axis: vertical\n\
       windowWidth: 0.7\n\
       windowHeight: 0.7\n\
       presetWidths:\n\
       - 0.3\n\
       - 0.5\n\
       - 0.7\n\
       - 1.0\n\
       presetHeights:\n\
       - 0.5\n\
       - 1.0\n\
       align: center\n\
       insertPosition: after_focused\n\
       offscreenWindows: park\n"
    );
  }

  /// The effective defaults are the ones declared with the fields.
  #[test]
  fn default_scroll_config_values() {
    let config = ScrollConfig::default();

    assert_eq!(config.axis, TilingDirection::Vertical);
    assert_eq!(config.align, ScrollAlign::Center);
    assert_eq!(config.offscreen_windows, OffscreenWindows::Park);
    assert_eq!(config.insert_position, ScrollInsertPosition::AfterFocused);

    // An empty config deserializes to the same defaults.
    assert_eq!(
      serde_yaml::from_str::<ScrollConfig>("{}").unwrap(),
      config
    );
  }

  /// Overrides must mirror every option of the config they override.
  #[test]
  fn overrides_mirror_config_fields() {
    let keys = |value: serde_yaml::Value| {
      value.as_mapping().map_or_else(Vec::new, |mapping| {
        mapping.keys().cloned().collect::<Vec<serde_yaml::Value>>()
      })
    };

    let config_keys =
      keys(serde_yaml::to_value(ScrollConfig::default()).unwrap());
    let override_keys = keys(
      serde_yaml::to_value(ScrollConfigOverrides::default()).unwrap(),
    );

    assert_eq!(config_keys.len(), 8);
    assert_eq!(config_keys, override_keys);

    let config_keys =
      keys(serde_yaml::to_value(BspConfig::default()).unwrap());
    let override_keys =
      keys(serde_yaml::to_value(BspConfigOverrides::default()).unwrap());

    assert_eq!(config_keys.len(), 1);
    assert_eq!(config_keys, override_keys);
  }

  #[test]
  fn applies_scroll_overrides() {
    let base = ScrollConfig::default();

    let overrides: ScrollConfigOverrides = serde_yaml::from_str(
      "window_width: 0.4\npreset_heights: [1.0, 0.25]\nalign: minimal",
    )
    .unwrap();

    assert!(!overrides.is_empty());

    let resolved = overrides.apply_to(&base);

    assert_eq!(resolved.window_width, fraction(0.4));
    assert_eq!(
      resolved.preset_heights.as_slice(),
      [fraction(0.25), fraction(1.0)]
    );
    assert_eq!(resolved.align, ScrollAlign::Minimal);

    // Options that aren't overridden are inherited.
    assert_eq!(resolved.window_height, base.window_height);
    assert_eq!(resolved.preset_widths, base.preset_widths);
    assert_eq!(resolved.axis, base.axis);
    assert_eq!(resolved.insert_position, base.insert_position);
    assert_eq!(resolved.offscreen_windows, base.offscreen_windows);
  }

  #[test]
  fn empty_overrides_keep_the_base_config() {
    let overrides = ScrollConfigOverrides::default();
    assert!(overrides.is_empty());

    let base = ScrollConfig {
      window_width: fraction(0.4),
      ..ScrollConfig::default()
    };

    assert_eq!(overrides.apply_to(&base), base);
  }

  #[test]
  fn applies_bsp_overrides() {
    let overrides: BspConfigOverrides =
      serde_yaml::from_str("automatic_scheme: alternate").unwrap();
    assert!(!overrides.is_empty());

    let resolved = overrides.apply_to(&BspConfig::default());
    assert_eq!(resolved.automatic_scheme, BspAutomaticScheme::Alternate);

    assert!(BspConfigOverrides::default().is_empty());
  }

  #[test]
  fn rejects_unknown_option_fields() {
    assert!(serde_yaml::from_str::<ScrollConfig>("unknown: 1").is_err());
    assert!(
      serde_yaml::from_str::<ScrollConfigOverrides>("unknown: 1").is_err()
    );
    assert!(serde_yaml::from_str::<BspConfig>("unknown: 1").is_err());
  }

  /// Sizes that only differ by float noise count as the same preset.
  #[test]
  fn deduplicates_nearly_equal_sizes() {
    let sizes =
      PresetSizes::try_from(vec![0.5, 0.5 + f32::EPSILON / 2.0]).unwrap();

    assert_eq!(sizes.as_slice().len(), 1);
  }
}
