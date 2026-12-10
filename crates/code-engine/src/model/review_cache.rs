//! Where a safety review's request puts its prompt-cache breakpoints.
use super::*;

impl PreparedRequest {
    /// Reserve two Anthropic checkpoints for stable reviewer reference blocks.
    /// The system and automatic tail use the other two available checkpoints.
    pub(crate) fn cache_references(mut self) -> Result<Self> {
        if self.wire != ProviderType::Anthropic || self.cache.is_none() {
            return Ok(self);
        }
        let body: Value = serde_json::from_slice(&self.body)
            .map_err(|_| EngineError::bad("invalid reviewer request"))?;
        let mut messages = body["messages"].clone();
        // The guidance and the files read, ahead of the action: the last two
        // of them end the longest prefixes later reviews share.
        let mut stable: Vec<&mut Value> = messages
            .as_array_mut()
            .into_iter()
            .flatten()
            .filter(|message| message["role"] == "user")
            .flat_map(|message| message["content"].as_array_mut().into_iter().flatten())
            .filter(|block| {
                block["text"]
                    .as_str()
                    .and_then(|s| serde_json::from_str::<Value>(s).ok())
                    .is_some_and(|v| {
                        ["reference", "userGuidance", "untrustedRepositoryContext"]
                            .iter()
                            .any(|key| v.get(key).is_some())
                    })
            })
            .collect();
        let first = stable.len().saturating_sub(2);
        for block in &mut stable[first..] {
            block["cache_control"] = self.cache.clone().unwrap();
        }
        self.body = self.prefix.clone();
        self.body.extend(
            serde_json::to_vec(&messages)
                .map_err(|_| EngineError::bad("reviewer serialization failed"))?,
        );
        self.body.push(b'}');
        self.input_estimate = tokens::count_request_tokens(self.wire, &self.body);
        Ok(self)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A review's guidance and the files it read stay ahead of the action:
    /// the last two of them get the cache breakpoints.
    #[test]
    fn reviews_cache_up_to_their_last_two_stable_blocks() {
        let model = super::super::tool_offer_tests::model("anthropic", "http://127.0.0.1:9");
        let user = |text: Value| HistoryEvent::User {
            attachments: vec![],
            text: text.to_string(),
        };
        let history = [
            user(json!({"userGuidance":{"content":"U"}})),
            user(json!({"untrustedRepositoryContext":[["AGENTS.md","R"]]})),
            user(json!({"reference":"a"})),
            user(json!({"action":{"call":{"name":"shell"}}})),
        ];
        let marked = |history: &[HistoryEvent]| {
            let request = model
                .prepare("prompt", &[], history, "s:safety")
                .unwrap()
                .cache_references()
                .unwrap();
            let body: Value = serde_json::from_slice(&request.body).unwrap();
            let mut marked = vec![];
            for message in body["messages"].as_array().unwrap() {
                for block in message["content"].as_array().into_iter().flatten() {
                    if block.get("cache_control").is_some() {
                        let text: Value =
                            serde_json::from_str(block["text"].as_str().unwrap()).unwrap();
                        marked.push(text.as_object().unwrap().keys().next().unwrap().clone());
                    }
                }
            }
            marked
        };
        assert_eq!(
            marked(&history),
            ["untrustedRepositoryContext", "reference"]
        );
        assert_eq!(
            marked(&[history[0].clone(), history[1].clone(), history[3].clone()]),
            ["userGuidance", "untrustedRepositoryContext"]
        );
    }
}
