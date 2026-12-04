use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct SkillsConfig {
    pub suggest: bool,
    pub suggest_timeout_secs: u64,
    pub selector: SkillSelectorConfig,
}
impl Default for SkillsConfig {
    fn default() -> Self {
        Self {
            suggest: true,
            suggest_timeout_secs: 15,
            selector: SkillSelectorConfig::default(),
        }
    }
}
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct SkillSelectorConfig {
    pub model: Option<String>,
}

#[cfg(test)]
mod tests {
    use crate::Config;
    #[test]
    fn skill_selector_config_defaults_parse_and_range() {
        let defaults = Config::default().skills;
        assert!(defaults.suggest);
        assert_eq!(defaults.suggest_timeout_secs, 15);
        assert!(defaults.selector.model.is_none());
        let parsed: Config = serde_json::from_value(serde_json::json!({"skills":{"suggest":false,"suggestTimeoutSecs":2,"selector":{"model":"p/m"}}})).unwrap();
        assert!(!parsed.skills.suggest);
        assert_eq!(parsed.skills.selector.model.as_deref(), Some("p/m"));
        for (secs, valid) in [(0, false), (1, true), (120, true), (121, false)] {
            let mut config = parsed.clone();
            config.skills.suggest_timeout_secs = secs;
            assert_eq!(config.validate().is_ok(), valid);
            if !valid {
                assert!(
                    config
                        .validate()
                        .unwrap_err()
                        .to_string()
                        .contains("skills.suggestTimeoutSecs must be 1–120")
                );
            }
        }
    }
}
