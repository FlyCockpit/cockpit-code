//! What one response has streamed so far, for every wire: text, reasoning, tool calls and usage.
use super::*;

#[derive(Default)]
pub(super) struct PendingCall {
    pub(super) id: String,
    pub(super) name: String,
    pub(super) args: String,
    pub(super) complete: bool,
}
#[derive(Default)]
pub(super) struct State {
    pub(super) text: String,
    pub(super) reasoning: BTreeMap<usize, ReasoningBlock>,
    pub(super) calls: BTreeMap<usize, PendingCall>,
    pub(super) usage: Value,
    pub(super) quota: Option<Value>,
    pub(super) reported_cost: Option<f64>,
    pub(super) done: bool,
    pub(super) semantic: bool,
    pub(super) stop_reason: String,
    pub(super) splitter: ThinkSplitter,
    pub(super) activity: u64,
    pub(super) response_indices: BTreeMap<String, usize>,
    pub(super) native: BTreeMap<usize, Value>,
    pub(super) refusal: bool,
    pub(super) strip_leaks: bool,
    pub(super) leaks: crate::text_recovery::LeakStripper,
    /// Memory retained by command-provider reasoning `details`.
    pub(super) details_cost: u64,
}
impl State {
    pub(super) fn text(&mut self, s: &str, tx: &EventSender) {
        if s.is_empty() {
            return;
        }
        self.semantic = true;
        self.activity += 1;
        let cleaned = if self.strip_leaks {
            self.leaks.push(s, false)
        } else {
            s.to_owned()
        };
        let (visible, thinking) = self.splitter.push(&cleaned);
        self.text.push_str(&visible);
        self.reason(usize::MAX, &thinking, tx);
        if !visible.is_empty() {
            let _ = tx.send(EngineEvent::Text { delta: visible });
        }
    }
    pub(super) fn reason(&mut self, index: usize, s: &str, tx: &EventSender) {
        if s.is_empty() {
            return;
        }
        self.semantic = true;
        self.activity += 1;
        self.reasoning.entry(index).or_default().text.push_str(s);
        let _ = tx.send(EngineEvent::Reasoning { delta: s.into() });
    }
    pub(super) fn call(
        &mut self,
        index: usize,
        id: Option<&str>,
        name: Option<&str>,
        args: &str,
        tx: &EventSender,
    ) {
        self.semantic = true;
        self.activity += 1;
        let call = self.calls.entry(index).or_default();
        if let Some(id) = id
            && !id.is_empty()
        {
            call.id = id.into();
        }
        if let Some(name) = name {
            call.name.push_str(name);
        }
        call.args.push_str(args);
        let _ = tx.send(EngineEvent::ToolCallDelta {
            index,
            id: id.map(str::to_owned),
            name: name.map(str::to_owned),
            arguments: args.into(),
        });
    }
    pub(super) fn usage(&mut self, v: &Value) {
        if !v.is_object() {
            return;
        }
        if !self.usage.is_object() {
            self.usage = json!({});
        }
        for (key, value) in v.as_object().unwrap() {
            if !value.is_null() {
                self.usage[key] = value.clone();
            }
        }
    }
    pub(super) fn progress(&mut self) {
        self.semantic = true;
        self.activity += 1;
    }
    pub(super) fn observe_cost(&mut self, locator: Option<&ReportedCost>, value: &Value) {
        if let Some(ReportedCost::Body { pointer, unit }) = locator
            && let Some(value) = value
                .pointer(pointer)
                .and_then(Value::as_f64)
                .and_then(|v| unit.dollars(v))
        {
            self.reported_cost = Some(value);
        }
    }
    /// `credentials`: what a provider error in `v` must not repeat.
    pub(super) fn body(
        &mut self,
        kind: ProviderType,
        v: &Value,
        tx: &EventSender,
        credentials: &Credentials,
    ) -> Result<()> {
        match kind {
            ProviderType::Anthropic => {
                self.usage(&v["usage"]);
                if let Some(blocks) = v["content"].as_array() {
                    for (index, b) in blocks.iter().enumerate() {
                        self.event(
                            kind,
                            &json!({"type":"content_block_start","index":index,"content_block":b}),
                            tx,
                            credentials,
                        )?;
                        self.event(
                            kind,
                            &json!({"type":"content_block_stop","index":index}),
                            tx,
                            credentials,
                        )?;
                    }
                }
                self.stop_reason = v["stop_reason"].as_str().unwrap_or("").into();
                self.done = true;
            }
            ProviderType::OpenaiChat => {
                let mut message = v["choices"][0]["message"].clone();
                if let Some(calls) = message.get_mut("tool_calls").and_then(Value::as_array_mut) {
                    for (index, call) in calls.iter_mut().enumerate() {
                        if let Some(call) = call.as_object_mut() {
                            call.entry("index").or_insert_with(|| json!(index));
                        }
                    }
                }
                self.event(kind, &json!({"usage":v["usage"],"choices":[{"delta":message,"finish_reason":v["choices"][0]["finish_reason"]}]}),tx,credentials)?;
                self.done = true;
            }
            _ => {
                if v["status"] == "failed" {
                    return Err(classify(500, &v["error"].to_string(), credentials));
                }
                if !matches!(v["status"].as_str(), Some("completed" | "incomplete")) {
                    return Err(EngineError::bad("Responses body has no terminal status"));
                }
                self.event(kind, &json!({"type": if v["status"] == "incomplete" { "response.incomplete" } else { "response.completed" },"response":v}),tx,credentials)?;
            }
        }
        Ok(())
    }
    pub(super) fn event(
        &mut self,
        kind: ProviderType,
        v: &Value,
        tx: &EventSender,
        credentials: &Credentials,
    ) -> Result<()> {
        match kind {
            ProviderType::OpenaiChat => {
                self.usage(&v["usage"]);
                let choice = &v["choices"][0];
                let d = &choice["delta"];
                if let Some(s) = d["reasoning"]
                    .as_str()
                    .or_else(|| d["reasoning_content"].as_str())
                {
                    self.reason(0, s, tx);
                    self.reasoning.entry(0).or_default().field = Some(
                        if d["reasoning"].is_string() {
                            "reasoning"
                        } else {
                            "reasoning_content"
                        }
                        .into(),
                    );
                }
                if let Some(details) = d["reasoning_details"].as_array() {
                    for detail in details {
                        self.progress();
                        let index = detail["index"]
                            .as_u64()
                            .map(|n| n as usize)
                            .or_else(|| {
                                let id = detail["id"].as_str()?;
                                self.reasoning
                                    .iter()
                                    .find(|(_, r)| r.details.iter().any(|d| d["id"] == id))
                                    .map(|(i, _)| *i)
                            })
                            .unwrap_or_else(|| {
                                self.reasoning.keys().next_back().copied().unwrap_or(0)
                            });
                        if d["reasoning"]
                            .as_str()
                            .or_else(|| d["reasoning_content"].as_str())
                            .is_none()
                            && let Some(s) = detail["text"]
                                .as_str()
                                .or_else(|| detail["summary"].as_str())
                        {
                            self.reason(index, s, tx);
                        }
                        merge_detail(
                            &mut self.reasoning.entry(index).or_default().details,
                            detail,
                        );
                    }
                }
                // After the reasoning: one chunk can carry its last words and the first of the answer.
                if let Some(s) = d["content"].as_str() {
                    self.text(s, tx);
                }
                if let Some(s) = d["refusal"].as_str() {
                    self.refusal = true;
                    self.text(s, tx);
                }
                if let Some(calls) = d["tool_calls"].as_array() {
                    for c in calls {
                        self.call(
                            c["index"].as_u64().unwrap_or(0) as usize,
                            c["id"].as_str(),
                            c["function"]["name"].as_str(),
                            c["function"]["arguments"].as_str().unwrap_or(""),
                            tx,
                        );
                    }
                }
                if let Some(reason) = choice["finish_reason"].as_str() {
                    self.stop_reason = reason.into();
                    if matches!(reason, "tool_calls" | "stop") {
                        for c in self.calls.values_mut() {
                            c.complete = true;
                        }
                    }
                }
            }
            ProviderType::Anthropic => {
                let index = v["index"].as_u64().unwrap_or(0) as usize;
                match v["type"].as_str().unwrap_or("") {
                    "message_start" => self.usage(&v["message"]["usage"]),
                    "content_block_start" => {
                        let b = &v["content_block"];
                        self.native.insert(index, b.clone());
                        self.progress();
                        match b["type"].as_str().unwrap_or("") {
                            "tool_use" => {
                                self.call(index, b["id"].as_str(), b["name"].as_str(), "", tx);
                                if b["input"].as_object().is_some_and(|o| !o.is_empty()) {
                                    self.calls.get_mut(&index).unwrap().args =
                                        b["input"].to_string();
                                }
                            }
                            "thinking" => {
                                self.reason(index, b["thinking"].as_str().unwrap_or(""), tx)
                            }
                            "redacted_thinking" => self
                                .reasoning
                                .entry(index)
                                .or_default()
                                .details
                                .push(b.clone()),
                            "text" => self.text(b["text"].as_str().unwrap_or(""), tx),
                            _ => {}
                        }
                    }
                    "content_block_delta" => {
                        let d = &v["delta"];
                        if let Some(b) = self.native.get_mut(&index) {
                            if d["type"] == "citations_delta" {
                                if !b["citations"].is_array() {
                                    b["citations"] = json!([]);
                                }
                                b["citations"]
                                    .as_array_mut()
                                    .unwrap()
                                    .push(d["citation"].clone());
                            }
                            let pair = match d["type"].as_str().unwrap_or("") {
                                "text_delta" => Some(("text", "text")),
                                "thinking_delta" => Some(("thinking", "thinking")),
                                "signature_delta" => Some(("signature", "signature")),
                                _ => None,
                            };
                            if let Some((to, from)) = pair {
                                let mut text = b[to].as_str().unwrap_or("").to_owned();
                                text.push_str(d[from].as_str().unwrap_or(""));
                                b[to] = json!(text);
                            }
                        }
                        if d["signature"].as_str().is_some_and(|s| !s.is_empty()) {
                            self.progress();
                        }
                        match d["type"].as_str().unwrap_or("") {
                            "text_delta" => self.text(d["text"].as_str().unwrap_or(""), tx),
                            "thinking_delta" => {
                                self.reason(index, d["thinking"].as_str().unwrap_or(""), tx)
                            }
                            "signature_delta" => self
                                .reasoning
                                .entry(index)
                                .or_default()
                                .signature
                                .get_or_insert_default()
                                .push_str(d["signature"].as_str().unwrap_or("")),
                            "input_json_delta" => self.call(
                                index,
                                None,
                                None,
                                d["partial_json"].as_str().unwrap_or(""),
                                tx,
                            ),
                            _ => {}
                        }
                    }
                    "content_block_stop" => {
                        if let Some(c) = self.calls.get_mut(&index) {
                            c.complete = true;
                            if let Some(b) = self.native.get_mut(&index) {
                                b["input"] =
                                    serde_json::from_str(&c.args).unwrap_or_else(|_| json!({}));
                            }
                        }
                    }
                    "message_delta" => {
                        self.usage(&v["usage"]);
                        self.stop_reason = v["delta"]["stop_reason"]
                            .as_str()
                            .unwrap_or("end_turn")
                            .into();
                    }
                    "message_stop" => self.done = true,
                    _ => {}
                }
            }
            _ => {
                let index = v["output_index"].as_u64().unwrap_or(0) as usize;
                match v["type"].as_str().unwrap_or("") {
                    "response.output_text.delta" => {
                        self.text(v["delta"].as_str().unwrap_or(""), tx)
                    }
                    "response.reasoning_summary_text.delta"
                    | "response.reasoning_text.delta"
                    | "response.reasoning.delta" => {
                        if !v["delta"].is_null() && v["delta"] != "" {
                            self.progress();
                        }
                        self.reason(index, v["delta"].as_str().unwrap_or(""), tx)
                    }
                    "response.refusal.delta" => {
                        self.refusal = true;
                        self.text(v["delta"].as_str().unwrap_or(""), tx);
                    }
                    "response.output_item.added" => {
                        let item = &v["item"];
                        self.native.insert(index, item.clone());
                        self.progress();
                        if let Some(id) = item["id"].as_str() {
                            self.response_indices.insert(id.into(), index);
                        }
                        if item["type"] == "function_call" {
                            self.call(
                                index,
                                item["call_id"].as_str().or_else(|| item["id"].as_str()),
                                item["name"].as_str(),
                                item["arguments"].as_str().unwrap_or(""),
                                tx,
                            );
                        }
                    }
                    "response.function_call_arguments.delta" => {
                        let i = v["item_id"]
                            .as_str()
                            .and_then(|id| self.response_indices.get(id))
                            .copied()
                            .unwrap_or(index);
                        self.call(i, None, None, v["delta"].as_str().unwrap_or(""), tx);
                    }
                    "response.output_item.done" => {
                        let item = &v["item"];
                        self.native.insert(index, item.clone());
                        self.progress();
                        if item["type"] == "reasoning" {
                            self.reasoning.entry(index).or_default().details = vec![item.clone()];
                        }
                        if item["type"] == "function_call" {
                            if !self.calls.contains_key(&index) {
                                self.call(
                                    index,
                                    item["call_id"].as_str(),
                                    item["name"].as_str(),
                                    "",
                                    tx,
                                );
                            }
                            if let Some(args) = item["arguments"].as_str() {
                                self.calls.get_mut(&index).unwrap().args = args.into();
                            }
                            self.calls.get_mut(&index).unwrap().complete =
                                item["status"] != "incomplete";
                        }
                    }
                    "response.completed" | "response.incomplete" => {
                        self.usage(&v["response"]["usage"]);
                        self.done = true;
                        if let Some(items) = v["response"]["output"].as_array() {
                            self.native.clear();
                            self.calls.clear();
                            if self.text.is_empty() {
                                let text = items
                                    .iter()
                                    .filter_map(|item| item["content"].as_array())
                                    .flatten()
                                    .filter_map(|block| {
                                        block["text"].as_str().or_else(|| block["refusal"].as_str())
                                    })
                                    .collect::<String>();
                                self.text(&text, tx);
                            }
                            for (index, item) in items.iter().enumerate() {
                                self.native.insert(index, item.clone());
                                if item["type"] == "function_call" {
                                    let c = self.calls.entry(index).or_default();
                                    c.id = item["call_id"]
                                        .as_str()
                                        .or_else(|| item["id"].as_str())
                                        .unwrap_or("")
                                        .into();
                                    c.name = item["name"].as_str().unwrap_or("").into();
                                    c.args = item["arguments"].as_str().unwrap_or("").into();
                                    c.complete = item["status"] != "incomplete";
                                }
                                if item["type"] == "message"
                                    && let Some(content) = item["content"].as_array()
                                {
                                    for block in content {
                                        if block["type"] == "refusal" {
                                            self.refusal = true;
                                            if self.text.is_empty() {
                                                self.text(
                                                    block["refusal"].as_str().unwrap_or(""),
                                                    tx,
                                                );
                                            }
                                        }
                                        if block["type"] == "output_text" && self.text.is_empty() {
                                            self.text(block["text"].as_str().unwrap_or(""), tx);
                                        }
                                    }
                                }
                            }
                        }
                        self.stop_reason = if v["type"] == "response.incomplete" {
                            v["response"]["incomplete_details"]["reason"]
                                .as_str()
                                .unwrap_or("incomplete")
                        } else if self.calls.is_empty() {
                            "end_turn"
                        } else {
                            "tool_use"
                        }
                        .into();
                    }
                    "response.failed" => {
                        return Err(classify(
                            500,
                            &v["response"]["error"].to_string(),
                            credentials,
                        ));
                    }
                    _ => {}
                }
            }
        }
        Ok(())
    }
    pub(super) fn tokens(&self, kind: ProviderType) -> Tokens {
        let v = &self.usage;
        if kind == ProviderType::Command {
            return Tokens {
                input_tokens: v["inputTokens"].as_u64(),
                output_tokens: v["outputTokens"].as_u64(),
                cache_read_tokens: v["cacheReadTokens"].as_u64(),
                cache_write_tokens: v["cacheWriteTokens"].as_u64(),
                reasoning_tokens: v["reasoningTokens"].as_u64(),
            };
        }
        let read = v["cache_read_input_tokens"]
            .as_u64()
            .or_else(|| v["prompt_tokens_details"]["cached_tokens"].as_u64())
            .or_else(|| v["input_tokens_details"]["cached_tokens"].as_u64());
        let write = v["cache_creation_input_tokens"]
            .as_u64()
            .or_else(|| v["prompt_tokens_details"]["cache_write_tokens"].as_u64());
        let input = v["input_tokens"]
            .as_u64()
            .or_else(|| v["prompt_tokens"].as_u64());
        Tokens {
            input_tokens: input.map(|n| {
                if kind == ProviderType::Anthropic {
                    n + read.unwrap_or(0) + write.unwrap_or(0)
                } else {
                    n
                }
            }),
            output_tokens: v["output_tokens"]
                .as_u64()
                .or_else(|| v["completion_tokens"].as_u64()),
            cache_read_tokens: read,
            cache_write_tokens: write,
            reasoning_tokens: v["output_tokens_details"]["reasoning_tokens"]
                .as_u64()
                .or_else(|| v["output_tokens_details"]["thinking_tokens"].as_u64())
                .or_else(|| v["completion_tokens_details"]["reasoning_tokens"].as_u64()),
        }
    }
    pub(super) fn finish(
        mut self,
        tx: &EventSender,
        wire: ProviderType,
        provider: &str,
        model: &str,
    ) -> Result<Completion> {
        let tokens = self.tokens(wire);
        if self.strip_leaks {
            let pending = self.leaks.push("", true);
            let (text, thinking) = self.splitter.push(&pending);
            self.text.push_str(&text);
            self.reason(usize::MAX, &thinking, tx);
            if !text.is_empty() {
                let _ = tx.send(EngineEvent::Text { delta: text });
            }
        }
        let (text, thinking) = self.splitter.finish();
        self.text.push_str(&text);
        self.reason(usize::MAX, &thinking, tx);
        if !text.is_empty() {
            let _ = tx.send(EngineEvent::Text { delta: text });
        }
        let mut tool_calls = vec![];
        for (index, c) in self.calls {
            let arguments = if c.args.is_empty() {
                json!({})
            } else {
                serde_json::from_str(&c.args).unwrap_or(Value::String(c.args))
            };
            let complete = c.complete;
            tool_calls.push(ToolCall {
                complete,
                id: if c.id.is_empty() {
                    format!("call_{}_{index}", Uuid::new_v4().simple())
                } else {
                    c.id
                },
                name: c.name,
                arguments,
            });
        }
        // Associate a signature-only close with plaintext accumulated on the parallel channel.
        for r in self.reasoning.values_mut() {
            if r.details.len() == 1
                && r.details[0]["type"] == "reasoning.text"
                && r.details[0]["text"].as_str().is_none_or(str::is_empty)
                && !r.text.is_empty()
            {
                r.details[0]["text"] = json!(r.text);
            }
        }
        let status = if self.refusal {
            CompletionStatus::Refusal
        } else {
            match self.stop_reason.as_str() {
                "length" | "max_tokens" | "max_output_tokens" => CompletionStatus::OutputLimit,
                "refusal" => CompletionStatus::Refusal,
                "content_filter" | "content_filtered" => CompletionStatus::Filtered,
                "pause_turn" => CompletionStatus::Paused,
                "tool_calls" | "tool_use" => CompletionStatus::ToolUse,
                "stop" | "end_turn" => CompletionStatus::EndTurn,
                "cancelled" => CompletionStatus::Cancelled,
                _ => CompletionStatus::Incomplete,
            }
        };
        let replay = if matches!(
            wire,
            ProviderType::Anthropic | ProviderType::OpenaiResponses
        ) && !self.leaks.stripped
        {
            Some(NativeReplay {
                provider: provider.into(),
                model: model.into(),
                wire,
                items: self.native.into_values().collect(),
            })
        } else {
            None
        };
        Ok(Completion {
            status,
            replay,
            tokens,
            call_id: String::new(),
            text: self.text,
            reasoning: self.reasoning.into_values().collect(),
            tool_calls,
            stop_reason: self.stop_reason,
        })
    }
}
fn merge_detail(details: &mut Vec<Value>, delta: &Value) {
    let same = |d: &Value| {
        if d["type"] != delta["type"] && !delta["type"].is_null() {
            return false;
        }
        if let (Some(a), Some(b)) = (d["id"].as_str(), delta["id"].as_str()) {
            return a == b;
        }
        if let (Some(a), Some(b)) = (d["index"].as_u64(), delta["index"].as_u64()) {
            return a == b;
        }
        true // continuations may omit identity; caller already selected the logical block
    };
    if let Some(existing) = details.iter_mut().find(|d| same(d)) {
        if let Some(map) = delta.as_object() {
            for (key, value) in map {
                if matches!(key.as_str(), "text" | "summary" | "data" | "signature")
                    && value.is_string()
                {
                    let mut text = existing[key].as_str().unwrap_or("").to_owned();
                    text.push_str(value.as_str().unwrap());
                    existing[key] = json!(text);
                } else if !value.is_null() {
                    existing[key] = value.clone();
                }
            }
        }
    } else {
        details.push(delta.clone());
    }
}
