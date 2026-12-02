//! How long images and other files stay in an agent's context.
use crate::{Config, ConfigError, ModelConfig};
use serde::{Deserialize, Serialize};

const KEEP_TURNS: u64 = 3;

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase", deny_unknown_fields)]
pub struct Assets {
    /// User turns after which an asset that the agent did not release is dropped.
    keep_turns: Option<u64>,
}
impl Assets {
    pub(crate) fn validate(&self) -> Result<(), ConfigError> {
        if self.keep_turns == Some(0) {
            return Err(ConfigError::Invalid(
                "assets.keepTurns must be positive".into(),
            ));
        }
        Ok(())
    }
}
impl Config {
    /// User turns that `model` keeps an asset for.
    pub fn keep_asset_turns(&self, model: &ModelConfig) -> u64 {
        let turns = model.assets.keep_turns.or(self.assets.keep_turns);
        turns.unwrap_or(KEEP_TURNS)
    }
}
