use super::*;

fn assert_portable_schema(tool: &str, schema: &mut Value) {
    let object = schema.as_object_mut().expect("expected a schema object");
    for key in object.keys() {
        assert!(
            PORTABLE_KEYWORDS.contains(&key.as_str()) || key.starts_with("x-cockpit-"),
            "{tool} uses an unsupported schema keyword: {key}"
        );
    }
    assert!(
        object.get("type").is_none_or(Value::is_string),
        "{tool} must use anyOf for type unions: {object:?}"
    );
    assert!(
        !object.contains_key("items") || object["type"] == "array",
        "{tool} uses items outside an array schema: {object:?}"
    );
    for_each_subschema(object, |child| assert_portable_schema(tool, child));
}

#[test]
fn built_in_tool_schemas_are_portable() {
    for mut tool in crate::tool_defaults::definitions() {
        assert_portable_schema(&tool.name, &mut tool.schema);
    }
}

#[test]
fn gemini_schema_lowers_nested_type_unions_and_preserves_constraints() {
    let input = json!({
        "type": "object",
        "properties": {
            "status": {
                "type": ["string", "array"],
                "items": {"type": ["integer", "string"]},
                "minItems": 1,
                "maxLength": 40
            },
            "check": {
                "type": ["object", "null"],
                "description": "Optional check",
                "properties": {"command": {"type": "string"}},
                "required": ["command"],
                "additionalProperties": false
            }
        },
        "$defs": {
            "value": {
                "type": ["number", "integer"],
                "minimum": 0,
                "anyOf": [{"enum": [0, 2]}, {"maximum": 5}]
            }
        },
        "additionalProperties": {"type": ["array", "null"]}
    });
    assert_eq!(
        for_lenient(&input)["properties"]["status"],
        input["properties"]["status"]
    );
    let lowered = for_gemini(&input);
    assert_eq!(
        lowered,
        json!({
            "type": "object",
            "properties": {
                "status": {"anyOf": [
                    {"type": "string", "maxLength": 40},
                    {"type": "array", "minItems": 1, "items": {"anyOf": [
                        {"type": "integer"}, {"type": "string"}
                    ]}}
                ]},
                "check": {"description": "Optional check", "anyOf": [
                    {"type": "object", "properties": {"command": {"type": "string"}},
                        "required": ["command"], "additionalProperties": false},
                    {"type": "null"}
                ]}
            },
            "$defs": {
                "value": {"anyOf": [
                    {"type": "number", "minimum": 0, "anyOf": [{"enum": [0, 2]}, {"maximum": 5}]},
                    {"type": "integer", "minimum": 0, "anyOf": [{"enum": [0, 2]}, {"maximum": 5}]}
                ]}
            },
            "additionalProperties": {"anyOf": [{"type": "array", "items": {}}, {"type": "null"}]}
        })
    );
}

#[test]
fn strict_criteria_preserves_explicit_null_and_removes_wire_only_nulls() {
    let schema = crate::goal::definition().schema;
    let strict = for_responses(&schema);
    let check = &strict["properties"]["check"];
    assert_eq!(check["anyOf"][1], json!({"type": "null"}));
    assert_eq!(
        check["anyOf"][0]["required"],
        json!(["command", "cwd", "timeoutSecs"])
    );
    assert_eq!(
        check["anyOf"][0]["properties"]["cwd"]["type"],
        json!(["string", "null"])
    );
    assert_eq!(
        strip_wire_nulls(
            &schema,
            json!({"action": "propose", "check": null, "status": null})
        ),
        json!({"action": "propose", "check": null})
    );
    assert_eq!(
        strip_wire_nulls(&schema, json!({"check": {"command": "check", "cwd": null}})),
        json!({"check": {"command": "check"}})
    );
}

#[test]
fn gemini_schema_visits_tuple_schemas_without_rewriting_example_data() {
    let input = json!({
        "type": "array",
        "prefixItems": [{"type": ["string", "integer"]}],
        "examples": [{"type": ["string", "integer"]}]
    });
    let lowered = for_gemini(&input);
    assert_eq!(
        lowered["prefixItems"][0],
        json!({"anyOf": [{"type": "string"}, {"type": "integer"}]})
    );
    assert_eq!(lowered["examples"], input["examples"]);
    assert_eq!(for_lenient(&input)["prefixItems"], input["prefixItems"]);
}

#[test]
fn lenient_non_gemini_schema_keeps_reference_targets_and_evaluation_scope() {
    let input = json!({
        "type": "object",
        "properties": {
            "p": {
                "type": ["object", "null"],
                "properties": {"x": {"type": "integer"}},
                "allOf": [{"properties": {"y": {"type": "string"}}}],
                "unevaluatedProperties": false
            },
            "q": {"$ref": "#/properties/p/properties/x"}
        }
    });
    assert_eq!(for_lenient(&input), input);
}

#[tokio::test]
async fn lenient_chat_criteria_accepts_string_and_array_status() {
    // Prepare a real native Chat Completions request without connecting.
    let (temp, store) =
        crate::test_support::store(json!({"defaultModel": "copilot/gemini-4-neon"}));
    let providers = store.directories().config.join("providers");
    std::fs::create_dir_all(&providers).unwrap();
    std::fs::write(
        providers.join("copilot.json"),
        json!({
            "type": "openai-chat",
            "baseUrl": "http://127.0.0.1:9",
            "models": {"gemini-4-neon": {"capabilities": {"output": ["text"], "tools": true}}}
        })
        .to_string(),
    )
    .unwrap();
    let store = code_config::ConfigStore::load(store.directories().clone()).unwrap();
    let session = crate::Session::create(store, temp.path().into(), Default::default()).unwrap();
    let mut state = session.state.lock().await;
    let definitions = state.definitions();
    let model = state.model().unwrap();
    let request = model.prepare("system", &definitions, &[], "test").unwrap();
    let body: Value = serde_json::from_slice(&request.body).unwrap();
    let criteria = body["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|tool| &tool["function"])
        .find(|tool| tool["name"] == "criteria")
        .unwrap();
    assert_eq!(criteria["strict"], false);
    assert_portable_schema("criteria on the wire", &mut criteria["parameters"].clone());
    assert_eq!(
        criteria["parameters"]["properties"]["status"]["anyOf"],
        json!([{"type": "string"}, {"type": "array", "items": {"type": "string"}}])
    );

    let repair = |name: &str, arguments: Value| {
        let mut call = crate::schema::ToolCall {
            id: name.into(),
            name: name.into(),
            arguments,
            complete: true,
        };
        crate::repair::repair(&mut call, &definitions).map(|()| call)
    };
    for status in [json!(["active", 1]), json!(true)] {
        assert!(repair("criteria", json!({"action": "query", "status": status})).is_err());
    }
    assert!(
        repair(
            "criteria",
            json!({"action": "propose", "check": {"cwd": "."}})
        )
        .is_err()
    );
    assert_eq!(
        repair("criteria", json!({"action": "propose", "check": null}))
            .unwrap()
            .arguments
            .get("check"),
        Some(&Value::Null)
    );
    for context in [json!("current"), json!(1)] {
        assert!(repair("history", json!({"action": "read", "context": context})).is_ok());
    }

    // Send arguments through the canonical repair and native dispatch path.
    let agent_status = state.control.journal.lock().unwrap().agents["root"]
        .status
        .clone();
    let (events, _receiver) = tokio::sync::mpsc::unbounded_channel();
    for (status, matches) in [
        (json!(agent_status), true),
        (json!(["no-such-status", agent_status]), true),
        (json!("no-such-status"), false),
        (json!(["no-such-status"]), false),
    ] {
        let call = repair("criteria", json!({"action": "query", "status": status})).unwrap();
        let output = crate::execute(
            &state,
            call,
            Default::default(),
            Default::default(),
            &events,
        )
        .await;
        assert!(!output.is_error, "{}", output.output);
        let rows: Vec<Value> = serde_json::from_str(&output.output).unwrap();
        assert_eq!(rows.len(), usize::from(matches), "{status}");
        if matches {
            assert_eq!(rows[0]["agentId"], "root");
        }
    }

    // A saved pre-upgrade child has both the old tool schema and a serialized
    // prefix that would normally be reused on continuation.
    let old_status = json!({"type": ["string", "array"], "items": {"type": "string"}});
    let mut old_criteria = crate::goal::definition();
    old_criteria.schema["properties"]["status"] = old_status.clone();
    let history = state.history();
    let request = model
        .prepare("system", &[old_criteria.clone()], &history, "test")
        .unwrap();
    let current_status = criteria["parameters"]["properties"]["status"].to_string();
    let mut saved = serde_json::to_value(&request).unwrap();
    saved
        .as_object_mut()
        .unwrap()
        .remove("gemini_schemas_lowered");
    for key in ["prefix", "body"] {
        let current = saved[key].as_str().unwrap();
        assert!(current.contains(&current_status));
        saved[key] = json!(current.replace(&current_status, &old_status.to_string()));
    }
    let context = state.control.journal.lock().unwrap().contexts["root"];
    state.continuing = true;
    state.child_profile = Some(crate::model::ChildRequest {
        provider_id: "copilot".into(),
        primary_config: model.config.clone(),
        primary_effort: None,
        primary_caching: Default::default(),
        request: serde_json::from_value(saved).unwrap(),
        system: "system".into(),
        compacted_estimate: None,
        warned_context: false,
        config: model.config.clone(),
        effort: None,
        caching: Default::default(),
        history_len: history.len(),
        history_hash: crate::model::history_hash(&history),
        context,
    });
    let resumed = state.prepare(&model, &[old_criteria], &history).unwrap();
    let author = state.child_profile.as_ref().unwrap().request.clone();
    let fork = crate::hidden_fork::HiddenFork {
        learned: None,
        model: model.clone(),
        author,
        tail: "Side chat".into(),
        copies: 1,
        max_steps: None,
        functions: vec![],
        agent_id: "root".into(),
        purpose: "side_chat".into(),
    };
    let fork_request = fork.prepare().unwrap();
    for request in [&resumed, &fork_request] {
        let mut saved_body: Value = serde_json::from_slice(&request.body).unwrap();
        let status = &mut saved_body["tools"][0]["function"]["parameters"]["properties"]["status"];
        assert_eq!(*status, old_status);
        *status = criteria["parameters"]["properties"]["status"].clone();
        let sent_body: Value = serde_json::from_slice(&model.http_body(request).unwrap()).unwrap();
        assert_eq!(sent_body, saved_body);
    }
    fork.author.verify_fork_prefix(&fork_request).unwrap();
    drop(state);
    session.shutdown().await.unwrap();
}
