//! An agent lets go of a file it no longer needs; its note stands for the file from its next
//! request on.
use crate::{State, attachments, schema::*};
use serde_json::Value;

const NOTE: usize = 4000;

impl State {
    pub(crate) fn release_asset(&self, args: &Value) -> Result<String, EngineError> {
        let asset = args["asset"].as_str().unwrap_or_default().to_owned();
        let note: Vec<_> = args["note"]
            .as_str()
            .unwrap_or_default()
            .split_whitespace()
            .collect();
        let note = note.join(" ");
        if asset.is_empty() || note.is_empty() || note.chars().count() > NOTE {
            return Err(EngineError::bad(
                "asset and a note of 1 to 4000 characters are required; nothing was released",
            ));
        }
        let _releasing = self.control.releasing.lock().unwrap();
        let assets = self.control.journal.lock().unwrap().dir.join("assets");
        let mut history = self.history();
        let released = self
            .control
            .journal
            .lock()
            .unwrap()
            .released(&self.agent_id);
        let mut live: Vec<_> = history
            .iter_mut()
            .flat_map(HistoryEvent::attachments_mut)
            .filter(|a| a.placeholder.is_none() && !released.contains_key(&a.path))
            .filter(|a| a.path == asset || a.name == asset)
            .map(|a| a.clone())
            .collect();
        live.sort_by(|a, b| a.path.cmp(&b.path));
        live.dedup_by(|a, b| a.path == b.path);
        let attachment = match live.as_slice() {
            [attachment] => attachment,
            [] => {
                let found = attachments::find(&assets, &mut history, &asset);
                let why = match found {
                    Ok(_) => "is no longer in your context".into(),
                    Err(error) => format!("was not released: {}", error.message),
                };
                return Err(EngineError::bad(format!(
                    "'{asset}' {why}; nothing was released"
                )));
            }
            _ => {
                let ids: Vec<_> = live.iter().map(|a| a.path.as_str()).collect();
                return Err(EngineError::bad(format!(
                    "several assets are named '{asset}'; release one of {}",
                    ids.join(", ")
                )));
            }
        };
        let kind = attachments::type_name(attachment);
        let mut placeholder = format!("[{kind} {} released: {note}]", attachment.path);
        if let Some(description) = self.control.description(attachment) {
            placeholder.push_str(&format!(" [description: {description}]"));
        }
        self.control.commit(
            &self.agent_id,
            HistoryEvent::AssetReleased {
                path: attachment.path.clone(),
                placeholder: placeholder.clone(),
            },
        )?;
        Ok(format!("From the next request on: {placeholder}"))
    }
    /// Drops what the agent released, between its requests.
    pub(crate) fn apply_releases(&mut self) -> Result<(), EngineError> {
        let released = self
            .control
            .journal
            .lock()
            .unwrap()
            .released(&self.agent_id);
        if released.is_empty() {
            return Ok(());
        }
        let mut history = self.history();
        let live: std::collections::BTreeSet<_> = history
            .iter_mut()
            .flat_map(HistoryEvent::attachments_mut)
            .filter(|a| a.placeholder.is_none())
            .map(|a| a.path.clone())
            .collect();
        // Its file left first: the note still holds what the task needs.
        for (_, text) in released.iter().filter(|(path, _)| !live.contains(*path)) {
            let text = text.clone();
            self.control
                .commit(&self.agent_id, HistoryEvent::SystemReminder { text })?;
        }
        self.drop_media(released)
    }
}
