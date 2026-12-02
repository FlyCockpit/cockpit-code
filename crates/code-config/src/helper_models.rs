//! Models that read input types for models that cannot.
use crate::{ConfigError, Modality};
use serde::{Deserialize, Serialize};

/// The model (`provider/model`) that reads each input type for a model that cannot.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase", deny_unknown_fields)]
pub struct HelperModels {
    image: Option<String>,
    audio: Option<String>,
    video: Option<String>,
    pdf: Option<String>,
    file: Option<String>,
}
impl HelperModels {
    /// The key for `kind`; `None` is a generic file.
    pub fn key(kind: Option<&Modality>) -> &'static str {
        match kind {
            Some(Modality::Image) => "image",
            Some(Modality::Audio) => "audio",
            Some(Modality::Video) => "video",
            Some(Modality::Pdf) => "pdf",
            Some(Modality::Text) | None => "file",
        }
    }
    pub(crate) fn get(&self, kind: Option<&Modality>) -> Option<&str> {
        match kind {
            Some(Modality::Image) => &self.image,
            Some(Modality::Audio) => &self.audio,
            Some(Modality::Video) => &self.video,
            Some(Modality::Pdf) => &self.pdf,
            Some(Modality::Text) | None => &self.file,
        }
        .as_deref()
    }
    pub(crate) fn entries(&self) -> Vec<(Option<Modality>, &str)> {
        [
            Some(Modality::Image),
            Some(Modality::Audio),
            Some(Modality::Video),
            Some(Modality::Pdf),
            None,
        ]
        .into_iter()
        .filter_map(|kind| {
            let id = self.get(kind.as_ref())?;
            Some((kind, id))
        })
        .collect()
    }
    pub(crate) fn validate(&self) -> Result<(), ConfigError> {
        for (kind, id) in self.entries() {
            if id
                .split_once('/')
                .is_none_or(|(p, m)| p.is_empty() || m.is_empty())
            {
                return Err(ConfigError::Invalid(format!(
                    "helperModels.{} must be provider/model",
                    Self::key(kind.as_ref())
                )));
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn helpers_are_provider_and_model_per_known_type() {
        let parse = serde_json::from_str::<HelperModels>;
        let helpers = parse(r#"{"image":"p/eyes","file":"p/any"}"#).unwrap();
        helpers.validate().unwrap();
        assert_eq!(helpers.get(Some(&Modality::Image)), Some("p/eyes"));
        assert_eq!(helpers.get(None), Some("p/any"));
        assert_eq!(helpers.entries().len(), 2);
        let error = parse(r#"{"pdf":"eyes"}"#).unwrap().validate().unwrap_err();
        assert!(error.to_string().contains("helperModels.pdf"), "{error}");
        assert!(parse(r#"{"images":"p/eyes"}"#).is_err());
    }
}
