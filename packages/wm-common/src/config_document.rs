use serde::{Deserialize, Serialize};

use crate::ParsedConfig;

/// Versioned JSON document of a parsed user config.
///
/// The user config file is YAML, and stays a YAML concern: parsing it is
/// done at the file boundary by [`ParsedConfig`]'s deserializer, which
/// accepts the legacy YAML spellings.
///
/// IPC carries the same information as a versioned JSON document
/// instead, so that clients decode one stable, symmetric encoding
/// instead of reusing config types whose serde rules are written for
/// YAML input. Bump the version when the document's shape changes
/// incompatibly.
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(tag = "version", content = "config", rename_all = "snake_case")]
pub enum ConfigDocument {
  /// The WM's parsed config, as camelCase JSON.
  V1(serde_json::Value),
}

impl ConfigDocument {
  /// Creates a versioned document from a parsed config.
  ///
  /// # Errors
  ///
  /// Returns an error if the config can't be represented as JSON.
  pub fn from_config(config: &ParsedConfig) -> serde_json::Result<Self> {
    serde_json::to_value(config).map(Self::V1)
  }
}
