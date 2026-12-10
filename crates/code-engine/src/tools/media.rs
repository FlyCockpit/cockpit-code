//! Capability-gated model inputs. Bytes are immutable assets, never text/base64 tool output.
use crate::{
    State, attachments,
    schema::*,
    tools::{CommitBarrier, ToolDefinition, ToolOutput},
};
use anyhow::{Context, Result, bail};
use code_config::{Capabilities, Config, HelperModels, Modality, ProviderType};
use futures_util::StreamExt;
use serde_json::{Value, json};
use std::{io::Cursor, sync::Arc, time::Duration};
use tokio_util::sync::CancellationToken;

/// Size of an image read without `crop`, `max_width` or `max_height`.
const DEFAULT_BYTES: usize = 768 * 1024;

pub(crate) fn definitions() -> Vec<ToolDefinition> {
    vec![ToolDefinition {
        name: "read_image".into(),
        description: "Inspect an available image when the answer depends on its pixels; crop/downscale to the relevant region. Not source-code/text reading or proof of UI behavior that is not visible. Supply exactly one path, http(s) URL or attachment name/ID. crop uses pixel x/y/width/height; max_width/max_height default 1568; without them or crop, a large image is also compressed to 768 KiB. Returns image input.".into(),
        schema: json!({"type":"object","properties":{
            "path":{"type":"string","x-cockpit-kind":"path","x-cockpit-aliases":["file","file_path"]},"url":{"type":"string"},"attachment":{"type":"string"},
            "crop":{"type":"object","properties":{"x":{"type":"integer","minimum":0},"y":{"type":"integer","minimum":0},"width":{"type":"integer","minimum":1},"height":{"type":"integer","minimum":1}},"required":["x","y","width","height"],"additionalProperties":false},
            "max_width":{"type":"integer","minimum":1,"maximum":4096},"max_height":{"type":"integer","minimum":1,"maximum":4096}
        },"additionalProperties":false}),
    }, ToolDefinition {
        name: "read_video".into(),
        description: "View a video from exactly one path or http(s) URL using the provider's native video input. Unsupported providers return an error; no frame extraction or silent conversion.".into(),
        schema: json!({"type":"object","properties":{"path":{"type":"string","x-cockpit-kind":"path","x-cockpit-aliases":["file","file_path"]},"url":{"type":"string"}},"additionalProperties":false}),
    }, ToolDefinition {
        name: "open_asset".into(),
        description: "Put a saved image, audio, video, PDF or other file of this session back into your context, as it is. asset is the asset ID it was shown under. Foreground scripts only.".into(),
        schema: json!({"type":"object","properties":{"asset":{"type":"string"}},"required":["asset"],"additionalProperties":false}),
    }, ToolDefinition {
        name: "release_asset".into(),
        description: "Drop an attached image, audio, video, PDF or other file from your context: from the next request on, your note stands for it. asset is its asset ID, or its file name if only one has it; note keeps every detail the task still needs (at most 4000 characters). The file stays saved.".into(),
        schema: json!({"type":"object","properties":{"asset":{"type":"string"},"note":{"type":"string"}},"required":["asset","note"],"additionalProperties":false}),
    }]
}
pub(crate) fn handles(name: &str) -> bool {
    matches!(name, "read_image" | "read_video" | "open_asset")
}
pub(crate) fn filter(
    definitions: &mut Vec<ToolDefinition>,
    capabilities: &Capabilities,
    config: &Config,
) {
    let reads = |kind| {
        attachments::accepts(capabilities, Some(&kind))
            || config.helper_model(Some(&kind)).is_some()
    };
    definitions.retain(|d| match d.name.as_str() {
        "read_image" => reads(Modality::Image),
        "read_video" => reads(Modality::Video),
        _ => true,
    });
}
pub(crate) async fn execute(
    state: &State,
    mut call: ToolCall,
    cancel: CancellationToken,
    barrier: Arc<CommitBarrier>,
) -> ToolOutput {
    let result = run(state, &mut call, &cancel, barrier).await;
    match result {
        Ok((output, media)) => ToolOutput {
            output,
            details: ToolResultDetails {
                media: vec![media],
                ..Default::default()
            },
            is_error: false,
            canonical_call: call,
        },
        Err(e) => ToolOutput {
            output: format!("Error: {e:#}"),
            details: Default::default(),
            is_error: true,
            canonical_call: call,
        },
    }
}
fn refuse_background(state: &State) -> Result<()> {
    if state
        .job_id
        .as_ref()
        .and_then(|id| state.control.job_record(id).ok())
        .is_some_and(|job| job.kind == "script")
        || (state.script_depth > 0 && state.tools.in_background())
    {
        bail!(
            "media inputs require a foreground tool or foreground script so their payload can reach the model"
        );
    }
    Ok(())
}
async fn run(
    state: &State,
    call: &mut ToolCall,
    cancel: &CancellationToken,
    barrier: Arc<CommitBarrier>,
) -> Result<(String, MediaInput)> {
    state.control.check_owner()?;
    let model = state.model()?;
    let assets = state.control.journal.lock().unwrap().dir.join("assets");
    if call.name == "open_asset" {
        refuse_background(state)?;
        let id = call.arguments["asset"].as_str().context("asset required")?;
        let mut attachment = attachments::find(&assets, &mut state.history(), id)?;
        let released = state
            .control
            .journal
            .lock()
            .unwrap()
            .released(&state.agent_id);
        if released.contains_key(&attachment.path) {
            bail!("you released it since your last request; open it again after your next one");
        }
        let op = state.metadata_operation(call.clone(), Some(assets.join(&attachment.path)));
        state.gate.authorize(&op, cancel).await?;
        let bytes = attachments::read(Some(&assets), &attachment)?;
        let kind = attachments::content_modality(&attachment, &bytes);
        if !attachments::accepts(model.capabilities(), kind.as_ref())
            && state.store.config().helper_model(kind.as_ref()).is_none()
        {
            bail!(
                "the active model does not accept {} input; set helperModels.{} in config.json to a model that does",
                attachments::type_name(&attachment),
                HelperModels::key(kind.as_ref())
            );
        }
        attachment.placeholder = None;
        return Ok((
            format!("Attached; attachment: {}", attachment.path),
            MediaInput::Attachment { attachment },
        ));
    }
    let video = call.name == "read_video";
    let kind = if video {
        Modality::Video
    } else {
        Modality::Image
    };
    let accepted = attachments::accepts(model.capabilities(), Some(&kind));
    if !accepted && state.store.config().helper_model(Some(&kind)).is_none() {
        bail!(
            "the active model does not accept {kind:?} input; set helperModels.{} in config.json to a model that does",
            HelperModels::key(Some(&kind))
        );
    }
    if video
        && accepted
        && !matches!(
            model.wire(),
            ProviderType::OpenaiChat | ProviderType::OpenaiResponses
        )
    {
        bail!("this provider has no native video input format; no frames were substituted");
    }
    refuse_background(state)?;
    let args = call.arguments.clone();
    let sources = ["path", "url", "attachment"]
        .into_iter()
        .filter(|k| args[*k].is_string())
        .collect::<Vec<_>>();
    if sources.len() != 1 || (video && sources[0] == "attachment") {
        bail!(
            "provide exactly one path or URL{}",
            if video { "" } else { " or attachment" }
        );
    }
    let mut source_attachment = None;
    let mut name = args["path"]
        .as_str()
        .and_then(|p| std::path::Path::new(p).file_stem()?.to_str())
        .unwrap_or("image")
        .to_owned();
    let target = if let Some(raw) = args["path"].as_str() {
        Some(state.tools.resolve_path(raw)?)
    } else if let Some(id) = args["attachment"].as_str() {
        let attachment = attachments::find(&assets, &mut state.history(), id)?;
        let target = assets.join(&attachment.path);
        if let Some((stem, _)) = attachment.name.rsplit_once('.') {
            name = stem.into();
        }
        source_attachment = Some(attachment);
        Some(target)
    } else {
        None
    };
    if let Some(path) = &target
        && args["path"].is_string()
    {
        call.arguments["path"] = json!(path);
    }
    let mut op = state.metadata_operation(call.clone(), target.clone());
    op.requested.arguments = args.clone();
    if let Some(url) = args["url"].as_str() {
        let parsed = reqwest::Url::parse(url)?;
        if !matches!(parsed.scheme(), "http" | "https") {
            bail!("URL must use http or https");
        }
        if state
            .model_settings()
            .exclusive
            .as_ref()
            .is_some_and(|ex| ex.block_network)
        {
            bail!("media URLs are blocked by exclusive mode");
        }
        op.command = Some(url.into());
    }
    state.gate.authorize(&op, cancel).await?;
    if video && let Some(url) = args["url"].as_str() {
        if !accepted {
            bail!("the helper model reads video files only; download the video first");
        }
        return Ok((
            "Video URL attached as native video input.".into(),
            MediaInput::Url {
                url: url.into(),
                mime_type: "video/mp4".into(),
            },
        ));
    }
    let bytes = if let Some(path) = target {
        state.tools.validate_path(&path)?;
        let a = source_attachment;
        tokio::task::spawn_blocking(move || {
            if let Some(a) = a {
                attachments::read(Some(&assets), &a).map_err(anyhow::Error::from)
            } else {
                let bytes = super::read_bytes(&path)?;
                if bytes.len() as u64 > attachments::MAX_BYTES {
                    bail!("media exceeds the 20 MiB input limit");
                }
                Ok(bytes)
            }
        })
        .await??
    } else {
        let url = args["url"].as_str().context("missing URL")?;
        tokio::select! {
            _ = cancel.cancelled() => bail!("cancelled"),
            result = tokio::time::timeout(Duration::from_secs(45), download(url)) => result.context("image download timed out")??,
        }
    };
    if cancel.is_cancelled() {
        bail!("cancelled");
    }
    let (bytes, name, mime, dimensions) = if video {
        let mime = attachments::sniff_media(&bytes)
            .filter(|m| m.starts_with("video/"))
            .context("file is not a supported MP4/WebM video")?;
        let extension = if mime == "video/webm" { "webm" } else { "mp4" };
        (
            bytes,
            format!("video.{extension}"),
            mime.to_owned(),
            String::new(),
        )
    } else {
        let (bytes, width, height) =
            tokio::task::spawn_blocking(move || transform(&bytes, &args)).await??;
        let mime = attachments::sniff_media(&bytes).unwrap_or("image/png");
        let extension = mime.trim_start_matches("image/");
        (
            bytes,
            format!("{}.{extension}", name.replace(char::is_control, "")),
            mime.into(),
            format!(" ({width}×{height} pixels)"),
        )
    };
    let attachment =
        barrier.commit(|| Ok(attachments::store(&state.control, &name, &mime, &bytes)?))?;
    let output = format!(
        "{} attached{dimensions}; attachment: {}",
        if video { "Video" } else { "Image" },
        attachment.path
    );
    Ok((output, MediaInput::Attachment { attachment }))
}
async fn download(url: &str) -> Result<Vec<u8>> {
    let response = crate::http_client(|| {
        reqwest::Client::builder().redirect(reqwest::redirect::Policy::none())
    })?
    .get(url)
    .send()
    .await
    // Without its URL, which can carry credentials.
    .map_err(|e| anyhow::anyhow!("image download failed: {}", e.without_url()))?;
    if !response.status().is_success() {
        bail!(
            "image URL returned HTTP {}; use its direct URL",
            response.status()
        );
    }
    if response
        .content_length()
        .is_some_and(|n| n > attachments::MAX_BYTES)
    {
        bail!("image exceeds 20 MiB");
    }
    let mut stream = response.bytes_stream();
    let mut bytes = Vec::new();
    while let Some(chunk) = stream.next().await {
        let chunk =
            chunk.map_err(|e| anyhow::anyhow!("image download failed: {}", e.without_url()))?;
        if bytes.len() + chunk.len() > attachments::MAX_BYTES as usize {
            bail!("image exceeds 20 MiB");
        }
        bytes.extend(chunk);
    }
    Ok(bytes)
}
fn transform(bytes: &[u8], args: &Value) -> Result<(Vec<u8>, u32, u32)> {
    let mut reader = image::ImageReader::new(Cursor::new(bytes)).with_guessed_format()?;
    let mut limits = image::Limits::default();
    limits.max_image_width = Some(16384);
    limits.max_image_height = Some(16384);
    limits.max_alloc = Some(128 * 1024 * 1024);
    reader.limits(limits);
    let mut image = reader
        .decode()
        .context("decode image (PNG/JPEG/GIF/WebP/BMP/TIFF)")?;
    if args["crop"].is_object() {
        let c = &args["crop"];
        let coordinate = |key: &str| -> Result<u32> {
            u32::try_from(
                c[key]
                    .as_u64()
                    .context("crop coordinates must be integers")?,
            )
            .context("crop coordinate is too large")
        };
        let (x, y, width, height) = (
            coordinate("x")?,
            coordinate("y")?,
            coordinate("width")?,
            coordinate("height")?,
        );
        if width == 0
            || height == 0
            || x.checked_add(width).is_none_or(|n| n > image.width())
            || y.checked_add(height).is_none_or(|n| n > image.height())
        {
            bail!(
                "crop lies outside the {}×{} image",
                image.width(),
                image.height()
            );
        }
        image = image.crop_imm(x, y, width, height);
    }
    let width = args["max_width"].as_u64().unwrap_or(1568).clamp(1, 4096) as u32;
    let height = args["max_height"].as_u64().unwrap_or(1568).clamp(1, 4096) as u32;
    if image.width() > width || image.height() > height {
        image = image.thumbnail(width, height);
    }
    let mut out = Cursor::new(Vec::new());
    image.write_to(&mut out, image::ImageFormat::Png)?;
    let sized = ["crop", "max_width", "max_height"]
        .iter()
        .any(|key| !args[*key].is_null());
    if !sized && out.get_ref().len() > DEFAULT_BYTES {
        let mut flat =
            image::RgbaImage::from_pixel(image.width(), image.height(), image::Rgba([255; 4]));
        image::imageops::overlay(&mut flat, &image.to_rgba8(), 0, 0);
        image = image::DynamicImage::ImageRgba8(flat).to_rgb8().into();
        loop {
            out = Cursor::new(Vec::new());
            image.write_with_encoder(image::codecs::jpeg::JpegEncoder::new_with_quality(
                &mut out, 85,
            ))?;
            if out.get_ref().len() <= DEFAULT_BYTES {
                break;
            }
            image = image.thumbnail(image.width() * 3 / 4, image.height() * 3 / 4);
        }
    }
    Ok((out.into_inner(), image.width(), image.height()))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Pixels that do not compress.
    fn noise(size: u32) -> Vec<u8> {
        let mut seed = 1u32;
        let image = image::RgbaImage::from_fn(size, size, |_, _| {
            image::Rgba(std::array::from_fn(|_| {
                seed = seed.wrapping_mul(1664525).wrapping_add(1013904223);
                (seed >> 24) as u8
            }))
        });
        let mut out = Cursor::new(Vec::new());
        image.write_to(&mut out, image::ImageFormat::Png).unwrap();
        out.into_inner()
    }

    #[test]
    fn images_are_small_unless_a_size_is_asked_for() {
        let large = noise(1700);
        let (bytes, width, height) = transform(&large, &json!({})).unwrap();
        assert!(bytes.len() <= DEFAULT_BYTES, "{}", bytes.len());
        assert!(width <= 1568 && height <= 1568);
        assert_eq!(attachments::sniff_media(&bytes), Some("image/jpeg"));
        for args in [
            json!({"max_width":4096,"max_height":4096}),
            json!({"crop":{"x":0,"y":0,"width":1000,"height":1000}}),
        ] {
            let (bytes, ..) = transform(&large, &args).unwrap();
            assert!(bytes.len() > DEFAULT_BYTES);
            assert_eq!(attachments::sniff_media(&bytes), Some("image/png"));
        }
        let (bytes, width, _) = transform(&noise(64), &json!({})).unwrap();
        assert_eq!(
            (attachments::sniff_media(&bytes), width),
            (Some("image/png"), 64)
        );
    }
}
