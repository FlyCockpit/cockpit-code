//! Which helper models an agent may use.
use crate::{State, attachments, exclusive, model, schema::EngineError};
use code_config::Modality;

impl State {
    /// The helper model `id` for inputs of `kind`, if this agent may use it.
    pub(crate) fn helper(
        &self,
        id: &str,
        kind: Option<&Modality>,
    ) -> Result<model::Model, EngineError> {
        if !self.control.model_allowed(&self.agent_id, id) {
            return Err(EngineError::bad(
                "the agent's model policy does not allow it",
            ));
        }
        let mut settings = self.model_settings();
        exclusive::check_id(&settings, id)?;
        settings.model = Some(id.into());
        settings.effort = None;
        let model = crate::build_model_with(&self.store, &settings, &self.control)?;
        if !attachments::accepts(model.capabilities(), kind) {
            return Err(EngineError::bad(
                "its capabilities.input does not include this type",
            ));
        }
        Ok(model)
    }
}
