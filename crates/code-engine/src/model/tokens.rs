//! Token estimates of requests that a provider has not counted yet.
use code_config::ProviderType;
use serde_json::{Value, json};

/// A command provider gets the paths of attachments and sends what is in them.
fn count_attachment_tokens(bytes: &[u8]) -> u64 {
    let Some(body) = bytes
        .windows(16)
        .any(|w| w == b"\"attachments\":[{")
        .then(|| serde_json::from_slice::<Value>(bytes).ok())
        .flatten()
    else {
        return 0;
    };
    let messages = body["messages"].as_array().into_iter().flatten();
    messages
        .flat_map(|message| message["attachments"].as_array().into_iter().flatten())
        .filter_map(|attachment| attachment["mimeType"].as_str())
        .map(|mime| match mime.split('/').next() {
            Some("image" | "audio") => 4096,
            Some("video") => 16384,
            // Sent as text.
            Some("text") => 0,
            _ if mime == "application/json" => 0,
            _ => 8192,
        })
        .sum()
}

/// Binary payload size is not a text token count. Reserve media context until
/// actual provider usage calibrates the session meter; keep request bytes intact.
pub(super) fn count_request_tokens(wire: ProviderType, bytes: &[u8]) -> u64 {
    if wire == ProviderType::Command {
        return count_tokens(bytes) + count_attachment_tokens(bytes);
    }
    let encoded = bytes
        .windows(8)
        .any(|w| w == b";base64," || w == b"\"base64\"")
        || bytes
            .windows(13)
            .any(|w| w == b"\"input_audio\"" || w == b"\"input_video\"")
        || bytes.windows(11).any(|w| w == b"\"video_url\"");
    if !encoded {
        return count_tokens(bytes);
    }
    let Ok(mut body) = serde_json::from_slice::<Value>(bytes) else {
        return count_tokens(bytes);
    };
    fn strip(value: &mut Value, reservation: &mut u64) {
        let kind = value["type"].as_str().unwrap_or("");
        let binary = match kind {
            "image" | "document" => value["source"]["type"] == "base64",
            "input_image" | "image_url" | "input_file" | "file" | "input_audio" | "video_url"
            | "input_video" => true,
            _ => false,
        };
        if binary {
            *reservation += if matches!(kind, "document" | "input_file" | "file") {
                8192
            } else if matches!(kind, "video_url" | "input_video") {
                16384
            } else {
                4096
            };
            *value = json!({"type":kind,"data":"[binary attachment]"});
            return;
        }
        match value {
            Value::Array(items) => {
                for item in items {
                    strip(item, reservation);
                }
            }
            Value::Object(fields) => {
                for field in fields.values_mut() {
                    strip(field, reservation);
                }
            }
            _ => {}
        }
    }
    let mut reservation = 0;
    strip(&mut body, &mut reservation);
    count_tokens(&serde_json::to_vec(&body).unwrap_or_default()) + reservation
}

/// Tokenizer fallback for local context additions; reported input calibrates the next meter.
pub fn count_tokens(bytes: &[u8]) -> u64 {
    static ENCODER: std::sync::OnceLock<tiktoken_rs::CoreBPE> = std::sync::OnceLock::new();
    ENCODER
        .get_or_init(|| tiktoken_rs::cl100k_base().expect("bundled cl100k vocabulary"))
        .encode_with_special_tokens(&String::from_utf8_lossy(bytes))
        .len() as u64
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cl100k_token_counts_keep_bundled_encoding_and_special_tokens() {
        assert_eq!(count_tokens(b""), 0);
        assert_eq!(count_tokens(b"hello world"), 2);
        assert_eq!(count_tokens(b"<|endoftext|>"), 1);
        assert_eq!(count_tokens(&[0xff]), count_tokens("�".as_bytes()));
    }
}
