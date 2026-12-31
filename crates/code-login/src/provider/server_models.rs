//! The record of what a wsmp server last said about its models, and the
//! merge that keeps hand-set provider values while adopting server changes.
//! One small JSON file per provider in the data directory, next to the
//! credentials.
use super::{LoginError, lock, path, persistence, read_path, validate_id};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
};

/// The models a provider file holds, as a map; anything else reads as none.
pub(crate) fn models_map(value: Option<&Value>) -> BTreeMap<String, Value> {
    value
        .and_then(|v| v.get("models"))
        .and_then(|m| m.as_object())
        .map(|o| o.iter().map(|(k, v)| (k.clone(), v.clone())).collect())
        .unwrap_or_default()
}

/// The capabilities every model written by an older login carries when the
/// server sent no modalities at all. With no record of what the server last
/// said, this exact value is login-written, not hand-set.
fn legacy_capabilities(value: &Value) -> bool {
    *value == serde_json::json!({"input": ["text"], "output": ["text"], "tools": true})
}

/// Merge the server's current model configs into the ones in the provider
/// file. A field the user set wins and survives; a field that still equals
/// what the server last said (the `previous` record) is replaced by the
/// server's current value; a missing field is filled from the server.
/// Server models absent from the file are added; a model the server no longer
/// offers goes when it is still as the server last described it; file-only
/// models (added or changed by hand) are kept untouched. With no `previous` record yet, the legacy
/// default capabilities count as login-written and are replaced.
pub(crate) fn merge_models(
    existing: &BTreeMap<String, Value>,
    previous: &BTreeMap<String, Value>,
    server: &BTreeMap<String, Value>,
) -> BTreeMap<String, Value> {
    let mut merged = existing.clone();
    merged.retain(|id, config| server.contains_key(id) || previous.get(id) != Some(config));
    for (id, server_config) in server {
        let Some(server_object) = server_config.as_object() else {
            continue;
        };
        let previous_config = previous.get(id);
        let entry = merged
            .entry(id.clone())
            .or_insert_with(|| Value::Object(Default::default()));
        if !entry.is_object() {
            *entry = Value::Object(Default::default());
        }
        let entry_object = entry.as_object_mut().unwrap();
        for (field, server_value) in server_object {
            let user_owned = match (
                entry_object.get(field),
                previous_config.and_then(|p| p.get(field)),
            ) {
                (Some(current), Some(last)) => current != last,
                (Some(current), None) => field != "capabilities" || !legacy_capabilities(current),
                (None, _) => false,
            };
            if !user_owned {
                entry_object.insert(field.clone(), server_value.clone());
            }
        }
    }
    merged
}

/// What to remember of a model list: the server's words, and its earlier words
/// about a kept model it leaves out for now (its computer is off, say), so
/// that a value the user set there is still known as theirs when it returns.
pub(crate) fn record(
    previous: &BTreeMap<String, Value>,
    server: &BTreeMap<String, Value>,
    merged: &BTreeMap<String, Value>,
) -> BTreeMap<String, Value> {
    let mut record = previous.clone();
    record.retain(|id, _| merged.contains_key(id));
    record.extend(server.clone());
    record
}

/// Where the record of what the server last said lives: one small file per
/// provider in the data directory.
fn server_models_path(data: &Path, id: &str) -> Result<PathBuf, LoginError> {
    validate_id(id).map_err(|error| LoginError::Config(error.to_string()))?;
    Ok(data.join("wsmp-models").join(format!("{id}.json")))
}

/// Read the last server record for a provider. A missing or unreadable
/// record reads as empty (nobody's values are known to be the server's).
pub(crate) async fn read_server_models(
    data: &Path,
    id: &str,
) -> (BTreeMap<String, Value>, Option<Vec<u8>>) {
    let Ok(path) = server_models_path(data, id) else {
        return (Default::default(), None);
    };
    match read_path(&path).await {
        Ok(bytes) => {
            let models = serde_json::from_slice(&bytes).unwrap_or_default();
            (models, Some(bytes))
        }
        Err(_) => (Default::default(), None),
    }
}

pub(crate) async fn store_server_models(
    data: &Path,
    id: &str,
    models: &BTreeMap<String, Value>,
) -> Result<(), LoginError> {
    let path = server_models_path(data, id)?;
    let bytes = serde_json::to_vec_pretty(models)
        .map_err(|_| LoginError::Config("could not encode the server model record".into()))?;
    let fail = || {
        LoginError::Config(
            "cannot write the server model record; check data directory permissions".into(),
        )
    };
    tokio::task::spawn_blocking(move || {
        let parent = path
            .parent()
            .ok_or_else(|| LoginError::Config("invalid data directory".into()))?;
        std::fs::create_dir_all(parent).map_err(|_| fail())?;
        persistence::atomic_publish(&path, &bytes, |temp, target| {
            std::fs::rename(temp, target).map_err(|_| fail())
        })
    })
    .await
    .map_err(|_| fail())?
}

/// Best-effort undo of `store_server_models` after a failed provider
/// publish, so the record never claims values the file does not hold.
pub(crate) async fn restore_server_models(data: &Path, id: &str, previous: Option<&[u8]>) {
    let Ok(path) = server_models_path(data, id) else {
        return;
    };
    let previous = previous.map(|bytes| bytes.to_vec());
    let _ = tokio::task::spawn_blocking(move || match previous {
        Some(bytes) => {
            let fail = || LoginError::Config("restore failed".into());
            let _ = persistence::atomic_publish(&path, &bytes, |temp, target| {
                std::fs::rename(temp, target).map_err(|_| fail())
            });
        }
        None => {
            let _ = std::fs::remove_file(&path);
        }
    })
    .await;
}

/// Merge freshly fetched server models into the provider file under its
/// lock: server-owned fields take the server's current values, hand-set
/// fields survive. The file is rewritten only when the result differs; the
/// record of what the server last said is written on every successful
/// merge, also when the file already matches, so a user whose record went
/// missing (config kept, data directory reset) leaves the lossy no-record
/// fallback behind after one refresh instead of for ever.
pub(crate) async fn refresh_models(
    config: &Path,
    data: &Path,
    id: &str,
    server: &BTreeMap<String, Value>,
) -> Result<(), LoginError> {
    // An empty model list says nothing about any model: merge nothing and
    // keep the record as it is, so a degraded answer cannot erase what the
    // server last said.
    if server.is_empty() {
        return Ok(());
    }
    let _guard = lock(config, id).await?;
    let path = path(config, id)?;
    let current_bytes = read_path(&path).await.map_err(|_| {
        LoginError::Config("cannot read the provider file; check config permissions".into())
    })?;
    let current: Value = serde_json::from_slice(&current_bytes).map_err(|_| {
        LoginError::Config("the provider file is not valid JSON; fix or remove it".into())
    })?;
    if !current.is_object() {
        return Err(LoginError::Config(
            "the provider file is not a provider object; fix or remove it".into(),
        ));
    }
    let (previous_server, previous_bytes) = read_server_models(data, id).await;
    let merged = merge_models(&models_map(Some(&current)), &previous_server, server);
    let record = record(&previous_server, server, &merged);
    let mut next = current;
    next["models"] = serde_json::to_value(&merged)
        .map_err(|_| LoginError::Config("could not encode the provider".into()))?;
    let next_bytes = serde_json::to_vec_pretty(&next)
        .map_err(|_| LoginError::Config("could not encode the provider".into()))?;
    if next_bytes == current_bytes {
        // The file already holds the merged models. Still record what the
        // server last said, so a user without a record yet leaves the
        // legacy fallback (which would otherwise overwrite a later hand
        // edit) and a refresh that changes nothing skips the record write.
        if previous_server == record {
            return Ok(());
        }
        store_server_models(data, id, &record).await?;
        return Ok(());
    }
    store_server_models(data, id, &record).await?;
    let expected: [u8; 32] = Sha256::digest(&current_bytes).into();
    let published = tokio::task::spawn_blocking(move || {
        let fail = || {
            LoginError::Config("cannot write the provider file; check config permissions".into())
        };
        persistence::atomic_publish(&path, &next_bytes, |temp, target| {
            #[cfg(not(windows))]
            let current = std::fs::read(target).map_err(|_| fail())?;
            #[cfg(windows)]
            let current = persistence::windows::read_plain_file(target).map_err(|_| fail())?;
            if <[u8; 32]>::from(Sha256::digest(current)) != expected {
                return Err(fail());
            }
            std::fs::rename(temp, target).map_err(|_| fail())
        })
    })
    .await
    .map_err(|_| LoginError::Config("provider refresh interrupted".into()))?;
    match published {
        Ok(()) => Ok(()),
        Err(error) => {
            restore_server_models(data, id, previous_bytes.as_deref()).await;
            Err(error)
        }
    }
}

#[cfg(test)]
mod merge_tests {
    use super::merge_models;
    use serde_json::Value;
    use std::collections::BTreeMap;

    fn caps(input: &[&str]) -> Value {
        serde_json::json!({"input": input, "output": ["text"], "tools": true})
    }

    #[test]
    fn legacy_login_capabilities_are_replaced_without_a_record() {
        let existing = BTreeMap::from([(
            "m".to_owned(),
            serde_json::json!({"capabilities": caps(&["text"])}),
        )]);
        let server = BTreeMap::from([(
            "m".to_owned(),
            serde_json::json!({"capabilities": caps(&["text", "image"])}),
        )]);
        let merged = merge_models(&existing, &BTreeMap::new(), &server);
        assert_eq!(merged["m"]["capabilities"], caps(&["text", "image"]));
    }

    #[test]
    fn hand_set_fields_win_over_the_server() {
        let previous = BTreeMap::from([(
            "m".to_owned(),
            serde_json::json!({"capabilities": caps(&["text"]), "contextWindow": 32000}),
        )]);
        let existing = BTreeMap::from([(
            "m".to_owned(),
            serde_json::json!({"capabilities": caps(&["text", "audio"]), "contextWindow": 777, "label": "mine"}),
        )]);
        let server = BTreeMap::from([(
            "m".to_owned(),
            serde_json::json!({"capabilities": caps(&["text", "image"]), "contextWindow": 64000}),
        )]);
        let merged = merge_models(&existing, &previous, &server);
        assert_eq!(merged["m"]["capabilities"], caps(&["text", "audio"]));
        assert_eq!(merged["m"]["contextWindow"], 777);
        assert_eq!(merged["m"]["label"], "mine");
    }

    #[test]
    fn server_changed_values_replace_server_written_ones() {
        let previous = BTreeMap::from([(
            "m".to_owned(),
            serde_json::json!({"contextWindow": 32000, "contextLength": 32000}),
        )]);
        let existing = previous.clone();
        let server =
            BTreeMap::from([("m".to_owned(), serde_json::json!({"contextWindow": 64000}))]);
        let merged = merge_models(&existing, &previous, &server);
        assert_eq!(merged["m"]["contextWindow"], 64000);
        // Fields the server no longer sends stay as they are.
        assert_eq!(merged["m"]["contextLength"], 32000);
    }

    #[test]
    fn missing_fields_are_filled_and_hand_models_are_kept() {
        let existing = BTreeMap::from([
            ("m".to_owned(), serde_json::json!({"label": "mine"})),
            (
                "hand".to_owned(),
                serde_json::json!({"capabilities": caps(&["text"]), "contextWindow": 4096}),
            ),
        ]);
        let server =
            BTreeMap::from([("m".to_owned(), serde_json::json!({"contextWindow": 32000}))]);
        let merged = merge_models(&existing, &BTreeMap::new(), &server);
        assert_eq!(merged["m"]["contextWindow"], 32000);
        assert_eq!(merged["m"]["label"], "mine");
        assert_eq!(merged["hand"]["contextWindow"], 4096);
    }
}
