//! Media-generation tools: `image_create`, `video_create`, `animate`.
//!
//! Client-side HTTP tools; registered only when `ToolConfig.media` has a
//! matching `MediaModelEntry`. Outputs saved to `<project>/.rustic/generated/`;
//! result is a JSON envelope the frontend renders as inline media.

use crate::config::{AiConfig, ProviderType, ToolConfig};
use crate::provider::ToolDef;
use crate::tools::{ToolContext, ToolOutput};
use anyhow::Result;
use base64::Engine;
use serde_json::{json, Value};
use std::path::PathBuf;
use std::sync::Arc;

/// Top-level folder for image outputs. Images are namespaced under
/// `<root>/.rustic/generated_images/<task_id>/<timestamp>-<slug>.png`. The
/// `task_id` segment keeps every chat's media together so the user can find
/// or wipe them per-conversation, and so the agent can reference them by a
/// stable, predictable path across turns.
const GENERATED_IMAGES_DIR: &str = ".rustic/generated_images";
/// Same layout for video / animation outputs.
const GENERATED_VIDEOS_DIR: &str = ".rustic/generated_videos";

/// Estimated USD cost per image. Conservative list-price snapshot — update when providers change rates.
fn image_unit_cost_usd(model: &str) -> f64 {
    let m = model.to_lowercase();
    if m.starts_with("gpt-image-1-mini") {
        return 0.011;
    }
    if m.starts_with("gpt-image-1.5") || m.starts_with("gpt-image-2") {
        return 0.05;
    }
    if m.starts_with("gpt-image-1") {
        return 0.042;
    }
    if m.starts_with("dall-e-3") {
        return 0.040;
    }
    if m.starts_with("dall-e-2") {
        return 0.020;
    }
    if m.contains("gemini-2.5-flash-image") || m.contains("nano-banana") {
        return 0.039;
    }
    if m.starts_with("imagen-4") {
        return 0.040;
    }
    if m.starts_with("imagen-3") {
        return 0.020;
    }
    if m.contains("gemini-2.5-flash-image") || m.contains("gemini-3-flash-image") {
        return 0.039;
    }
    if m.contains("seedream") {
        return 0.030;
    }
    if m.contains("gpt-5.4-image-2") {
        return 0.050;
    }
    0.04 // median fallback — keeps running total nonzero for unknown models
}

/// Estimated USD cost per second of video. Same caveat as `image_unit_cost_usd`.
fn video_unit_cost_per_second_usd(model: &str) -> f64 {
    let m = model.to_lowercase();
    if m.starts_with("sora-2-pro") {
        return 0.50;
    }
    if m.starts_with("sora-2") {
        return 0.10;
    }
    if m.starts_with("sora-1") {
        return 0.30;
    }
    if m.contains("veo-3.1") {
        return 0.40;
    }
    if m.contains("veo-3.0-fast") || m.contains("veo-3-fast") {
        return 0.15;
    }
    if m.contains("veo-3.0") || m.contains("veo-3") {
        return 0.40;
    }
    if m.contains("veo-2") {
        return 0.35;
    }
    if m.contains("gemini-omni") {
        return 0.10;
    }
    if m.contains("seedance-2") {
        return 0.20;
    }
    if m.contains("seedance-1") {
        return 0.15;
    }
    if m.contains("wan-2") {
        return 0.10;
    }
    0.20 // mid-tier fallback for unknown models
}

/// Whether `model` accepts a `lastFrame` interpolation target (start→end frame
/// blending). Veo 3.1 is currently the only model family that supports it; Veo
/// 2 / Veo 3 and the Sora line reject it. The check is by model id so it also
/// matches an OpenRouter-hosted `google/veo-3.1-*`. When this is false the
/// `last_frame_image_path` parameter is omitted from the tool schema and any
/// last-frame bytes are dropped before the request is built.
fn supports_last_frame(model: &str) -> bool {
    let m = model.to_lowercase();
    m.contains("veo-3.1") || m.contains("veo-3-1") || is_gemini_omni(&m)
}

/// Gemini Omni Flash (`gemini-omni-1.1-flash`, `gemini-omni-flash-preview`)
/// generates video through the Interactions API, not Veo's
/// `predictLongRunning` (which 404s for it, tracker #23).
fn is_gemini_omni(model: &str) -> bool {
    model.to_lowercase().contains("gemini-omni")
}

/// Default clip length used for cost estimation when the model doesn't
/// surface the exact length and the user didn't pass `duration_seconds`.
/// Most providers default to ~4-8s; pick 6 as a sensible mid-point.
const DEFAULT_VIDEO_SECONDS_FOR_COST: u32 = 6;

fn estimate_image_cost(model: &str, count: u32) -> f64 {
    image_unit_cost_usd(model) * count as f64
}

fn estimate_video_cost(model: &str, count: u32, duration: Option<u32>) -> f64 {
    let secs = duration.unwrap_or(DEFAULT_VIDEO_SECONDS_FOR_COST) as f64;
    video_unit_cost_per_second_usd(model) * count as f64 * secs
}

#[derive(Clone, Copy)]
enum MediaKind {
    Image,
    Video,
}

fn deposit_cost(context: &ToolContext, kind: MediaKind, cost: f64) {
    if cost <= 0.0 {
        return;
    }
    if let Ok(mut sink) = context.tool_cost_sink.lock() {
        match kind {
            MediaKind::Image => sink.image_usd += cost,
            MediaKind::Video => sink.video_usd += cost,
        }
    }
}

pub fn definitions_for(config: &ToolConfig) -> Vec<ToolDef> {
    let mut defs = Vec::new();

    if config.media.image.is_configured() {
        let max = config.media.image.effective_max();
        defs.push(ToolDef {
            name: "image_create".to_string(),
            description: format!(
                "Generate or edit images from a natural-language prompt. \
                Without `image_paths` this is text-to-image. With one or more \
                `image_paths` it becomes image-to-image / inline editing: the \
                provider takes the source image(s) plus the prompt and returns \
                an edited variant (e.g. \"change the sky to sunset\", \"swap \
                the car for a bike\", \"combine these two shots into one scene\"). \
                You can also chain — pass a path from an earlier `image_create` \
                output to iterate on it. Saves the result(s) under \
                `.rustic/generated_images/` inside the project and returns the \
                saved paths. The user has configured a maximum of {} image(s) \
                per call — do not exceed this.",
                max
            ),
            parameters: json!({
                "type": "object",
                "properties": {
                    "prompt": {
                        "type": "string",
                        "description": "Describe the image (text-to-image) OR the edit you want applied (image-to-image). For edits, be specific about what to change and what to keep, e.g. \"replace the background with a forest, keep the subject identical\"."
                    },
                    "count": {
                        "type": "integer",
                        "minimum": 1,
                        "maximum": max,
                        "description": format!("How many images to generate (1..={}). Defaults to 1.", max)
                    },
                    "size": {
                        "type": "string",
                        "description": "Optional size hint. Use one of \"1024x1024\", \"1024x1536\" (portrait), or \"1536x1024\" (landscape). Provider may ignore or remap unsupported sizes."
                    },
                    "image_paths": {
                        "type": "array",
                        "items": { "type": "string" },
                        "description": "Optional. Paths to one or more source images (PNG / JPEG / WEBP). Each path may be either project-relative (`assets/photo.png`, `.rustic/uploaded/<task>/pasted.png`) OR absolute (`C:\\Users\\me\\Pictures\\dog.jpg`, `/home/me/pic.png`) — both are accepted, so you can edit an image the user pasted into chat (saved under `.rustic/uploaded/`), an image already in the project, or one anywhere else on the local disk. When present, the tool runs in image-to-image / editing mode: the model edits or composes from these images using `prompt` as the instruction. Most providers accept a single image; OpenAI gpt-image-* and Gemini also accept multiple. You may also pass a path from a previous `image_create` result to iterate further on it."
                    }
                },
                "required": ["prompt"]
            }),
        });
    }

    if config.media.video.is_configured() {
        let max = config.media.video.effective_max();
        let interpolation = supports_last_frame(&config.media.video.model);
        let mut description = format!(
            "Generate a short video clip from a natural-language prompt. \
            Saves the result(s) under `.rustic/generated_videos/<task_id>/` and \
            returns the saved paths. The user has configured a maximum of {} \
            clip(s) per call. Generation can take 1–5 minutes; the tool blocks \
            until the file is saved or generation fails. You may pass an \
            optional `image_path` (project-relative) — including any image \
            you generated with `image_create` — to use as the first frame.",
            max
        );
        let mut properties = json!({
            "prompt": {
                "type": "string",
                "description": "Describe the video — subject, action, camera movement, style."
            },
            "count": {
                "type": "integer",
                "minimum": 1,
                "maximum": max,
                "description": format!("Number of clips (1..={}). Defaults to 1.", max)
            },
            "duration_seconds": {
                "type": "integer",
                "minimum": 2,
                "maximum": 12,
                "description": "Optional clip length in seconds. Providers may clamp to their supported range."
            },
            "aspect_ratio": {
                "type": "string",
                "description": "Optional aspect ratio, e.g. \"16:9\" or \"9:16\"."
            },
            "image_path": {
                "type": "string",
                "description": "Optional path to an image to use as the first frame. May be project-relative (e.g. `.rustic/uploaded/<task>/pasted.png` for an image the user pasted into chat, or a path returned by `image_create`) or absolute (e.g. `C:\\Users\\me\\Pictures\\dog.jpg`). Use this to turn an existing or freshly-edited image into a video without calling `animate` separately."
            }
        });
        // Frame interpolation is Veo-3.1-only. Only expose `last_frame_image_path`
        // when the configured model accepts it, so the agent never tries it on a
        // model that would reject the request.
        if interpolation {
            properties["last_frame_image_path"] = json!({
                "type": "string",
                "description": "Optional path to an image to use as the LAST frame (end of the clip). When set together with `image_path` (the first frame), the model interpolates the motion in between — it morphs the start image into the end image over the clip's duration (Veo 3.1 frame interpolation). Provide BOTH frames for interpolation; `last_frame_image_path` requires `image_path` to also be set. May be project-relative or absolute, same as `image_path`."
            });
            description.push_str(
                " This model supports frame interpolation: pass `last_frame_image_path` \
                together with `image_path` to generate a smooth transition between a \
                start frame and an end frame.",
            );
        }
        defs.push(ToolDef {
            name: "video_create".to_string(),
            description,
            parameters: json!({
                "type": "object",
                "properties": properties,
                "required": ["prompt"]
            }),
        });
    }

    let animate_entry = config.media.effective_animate();
    if animate_entry.is_configured() {
        let max = animate_entry.effective_max();
        let interpolation = supports_last_frame(&animate_entry.model);
        let mut description = format!(
            "Animate an existing image into a short video clip. Takes a path \
            to an image inside the project and a prompt describing the \
            motion. Saves the result under `.rustic/generated/` and returns \
            the saved path. Max {} clip(s) per call.",
            max
        );
        let mut properties = json!({
            "image_path": {
                "type": "string",
                "description": "Path to an image (PNG / JPEG / WEBP) to use as the first frame. May be project-relative (e.g. `.rustic/uploaded/<task>/pasted.png` for a pasted attachment, or any image already in the project) or absolute (e.g. `C:\\Users\\me\\Pictures\\dog.jpg`)."
            },
            "prompt": {
                "type": "string",
                "description": "Describe how the image should move — camera pan, subject action, mood."
            },
            "count": {
                "type": "integer",
                "minimum": 1,
                "maximum": max,
                "description": format!("Number of clips (1..={}). Defaults to 1.", max)
            },
            "duration_seconds": {
                "type": "integer",
                "minimum": 2,
                "maximum": 12,
                "description": "Optional clip length in seconds."
            }
        });
        // Veo 3.1 can interpolate between `image_path` (first frame) and an end
        // frame. Only surface it when the configured model supports it.
        if interpolation {
            properties["last_frame_image_path"] = json!({
                "type": "string",
                "description": "Optional path to an image to use as the LAST frame (end of the clip). When set, the model interpolates the motion between `image_path` (first frame) and this end frame, instead of free-animating from the single start image (Veo 3.1 frame interpolation). May be project-relative or absolute."
            });
            description.push_str(
                " This model supports frame interpolation: pass `last_frame_image_path` \
                to morph the start image into a specific end image.",
            );
        }
        defs.push(ToolDef {
            name: "animate".to_string(),
            description,
            parameters: json!({
                "type": "object",
                "properties": properties,
                "required": ["image_path", "prompt"]
            }),
        });
    }

    defs
}

pub async fn execute(
    name: &str,
    tool_use_id: &str,
    params: Value,
    context: &ToolContext,
) -> Result<ToolOutput> {
    match name {
        "image_create" => run_image_create(params, tool_use_id, context).await,
        "video_create" => run_video_create(params, tool_use_id, context).await,
        "animate" => run_animate(params, tool_use_id, context).await,
        _ => Ok(error(format!("Unknown media tool: {}", name))),
    }
}

async fn run_image_create(
    params: Value,
    tool_use_id: &str,
    context: &ToolContext,
) -> Result<ToolOutput> {
    let entry = &context.tool_config.media.image;
    if !entry.is_configured() {
        return Ok(error(
            "image_create is not configured. Open Settings → Tools → Media to pick a provider and model.".to_string(),
        ));
    }
    let prompt = match params.get("prompt").and_then(|v| v.as_str()) {
        Some(s) if !s.trim().is_empty() => s.trim().to_string(),
        _ => {
            return Ok(error(
                "image_create requires a non-empty `prompt`.".to_string(),
            ))
        }
    };
    let count = clamp_count(
        params.get("count").and_then(|v| v.as_u64()),
        entry.effective_max(),
    );
    let size = params
        .get("size")
        .and_then(|v| v.as_str())
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());

    // Normalize image_paths: models (and OpenAI-compat proxies) may emit a bare string,
    // a stringified array, or nested stringified arrays instead of a proper JSON array.
    fn flatten_path_entry(raw: &str, out: &mut Vec<String>) {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return;
        }
        if trimmed.starts_with('[') && trimmed.ends_with(']') {
            if let Ok(Value::Array(arr)) = serde_json::from_str::<Value>(trimmed) {
                for v in arr {
                    if let Some(s) = v.as_str() {
                        flatten_path_entry(s, out);
                    }
                }
                return;
            }
        }
        out.push(trimmed.to_string());
    }
    let mut image_paths_raw: Vec<String> = Vec::new();
    match params.get("image_paths") {
        Some(Value::Array(arr)) => {
            for v in arr {
                if let Some(s) = v.as_str() {
                    flatten_path_entry(s, &mut image_paths_raw);
                }
            }
        }
        Some(Value::String(s)) => flatten_path_entry(s, &mut image_paths_raw),
        _ => {}
    }
    let mut input_images_owned: Vec<(String, &'static str)> = Vec::new();
    for rel in &image_paths_raw {
        let abs_path = context.project_root.join(rel);
        if !abs_path.exists() || !abs_path.is_file() {
            return Ok(error(format!(
                "image_create: source image `{}` not found (looked for {}). Provide either a project-relative path or an absolute path to an existing file.",
                rel,
                abs_path.display()
            )));
        }
        let bytes = tokio::fs::read(&abs_path)
            .await
            .map_err(|e| anyhow::anyhow!(e))?;
        let mime = guess_image_mime(&abs_path);
        input_images_owned.push((
            base64::engine::general_purpose::STANDARD.encode(&bytes),
            mime,
        ));
    }
    let input_images: Vec<(&str, &str)> = input_images_owned
        .iter()
        .map(|(b, m)| (b.as_str(), *m))
        .collect();

    let provider = match find_provider(&context.ai_config, &entry.provider_key) {
        Some(p) => p,
        None => return Ok(error(format!(
            "image_create: provider `{}` is not configured. Add the API key under Settings → AI Providers.",
            entry.provider_key
        ))),
    };

    let mode_label = if input_images.is_empty() {
        "Generating"
    } else {
        "Editing"
    };
    context.emit_progress(tool_use_id, &format!("{} {} image(s)…", mode_label, count));

    let outputs = match provider.kind {
        ProviderType::OpenAi => {
            openai_generate_images(
                &provider,
                &entry.model,
                &prompt,
                count,
                size.as_deref(),
                &input_images,
            )
            .await
        }
        ProviderType::Gemini => {
            gemini_generate_images(&provider, &entry.model, &prompt, count, &input_images).await
        }
        ProviderType::OpenRouter => {
            openrouter_generate_images(
                &provider,
                &entry.model,
                &prompt,
                count,
                size.as_deref(),
                &input_images,
            )
            .await
        }
        _ => Err(anyhow::anyhow!(
            "image_create does not support provider `{}` — supported: OpenAI, Gemini, OpenRouter.",
            provider.kind.as_str()
        )),
    };

    let bytes_list = match outputs {
        Ok(v) if !v.is_empty() => v,
        Ok(_) => return Ok(error("Provider returned no image data.".to_string())),
        Err(e) => {
            return Ok(error(scrub_key_params(&format!(
                "image_create failed: {}",
                e
            ))))
        }
    };

    let saved = save_outputs(context, "image", "png", &prompt, &bytes_list).await?;
    let cost = estimate_image_cost(&entry.model, bytes_list.len() as u32);
    deposit_cost(context, MediaKind::Image, cost);
    Ok(envelope_image(
        &prompt,
        &entry.provider_key,
        &entry.model,
        &saved,
        cost,
        &image_paths_raw,
    ))
}

async fn run_video_create(
    params: Value,
    tool_use_id: &str,
    context: &ToolContext,
) -> Result<ToolOutput> {
    let entry = &context.tool_config.media.video;
    if !entry.is_configured() {
        return Ok(error(
            "video_create is not configured. Open Settings → Tools → Media to pick a provider and model.".to_string(),
        ));
    }
    let prompt = match params.get("prompt").and_then(|v| v.as_str()) {
        Some(s) if !s.trim().is_empty() => s.trim().to_string(),
        _ => {
            return Ok(error(
                "video_create requires a non-empty `prompt`.".to_string(),
            ))
        }
    };
    let count = clamp_count(
        params.get("count").and_then(|v| v.as_u64()),
        entry.effective_max(),
    );
    let duration = params
        .get("duration_seconds")
        .and_then(|v| v.as_u64())
        .map(|d| d.clamp(2, 12) as u32);
    let aspect = params
        .get("aspect_ratio")
        .and_then(|v| v.as_str())
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());

    let image_rel = coerce_single_path(params.get("image_path"));
    let input_image_owned: Option<(String, &'static str)> = if let Some(rel) = image_rel.as_ref() {
        let abs_path = context.project_root.join(rel);
        if !abs_path.exists() || !abs_path.is_file() {
            return Ok(error(format!(
                "video_create: image_path `{}` not found (looked for {}). Provide either a project-relative or absolute path.",
                rel,
                abs_path.display()
            )));
        }
        let bytes = tokio::fs::read(&abs_path)
            .await
            .map_err(|e| anyhow::anyhow!(e))?;
        let mime = guess_image_mime(&abs_path);
        Some((
            base64::engine::general_purpose::STANDARD.encode(&bytes),
            mime,
        ))
    } else {
        None
    };
    let input_image = input_image_owned.as_ref().map(|(b, m)| (b.as_str(), *m));

    // Optional end frame for Veo 3.1 interpolation. Only honoured when the model
    // supports it (the schema hides the param otherwise, but guard anyway).
    let last_frame_rel = coerce_single_path(params.get("last_frame_image_path"));
    let last_frame_owned: Option<(String, &'static str)> = if let Some(rel) =
        last_frame_rel.as_ref()
    {
        let abs_path = context.project_root.join(rel);
        if !abs_path.exists() || !abs_path.is_file() {
            return Ok(error(format!(
                "video_create: last_frame_image_path `{}` not found (looked for {}). Provide either a project-relative or absolute path.",
                rel,
                abs_path.display()
            )));
        }
        if input_image.is_none() {
            return Ok(error(
                "video_create: `last_frame_image_path` requires `image_path` (the first frame) to also be set — frame interpolation needs both a start and an end frame.".to_string(),
            ));
        }
        let bytes = tokio::fs::read(&abs_path)
            .await
            .map_err(|e| anyhow::anyhow!(e))?;
        let mime = guess_image_mime(&abs_path);
        Some((
            base64::engine::general_purpose::STANDARD.encode(&bytes),
            mime,
        ))
    } else {
        None
    };
    let last_frame = last_frame_owned.as_ref().map(|(b, m)| (b.as_str(), *m));

    let provider = match find_provider(&context.ai_config, &entry.provider_key) {
        Some(p) => p,
        None => {
            return Ok(error(format!(
                "video_create: provider `{}` is not configured.",
                entry.provider_key
            )))
        }
    };

    context.emit_progress(tool_use_id, "Submitting video generation job…");

    let outputs = match provider.kind {
        ProviderType::OpenAi => {
            openai_generate_videos(
                &provider,
                &entry.model,
                &prompt,
                count,
                duration,
                aspect.as_deref(),
                input_image,
                last_frame,
                tool_use_id,
                context,
            )
            .await
        }
        ProviderType::Gemini => {
            gemini_generate_videos(
                &provider,
                &entry.model,
                &prompt,
                count,
                duration,
                aspect.as_deref(),
                input_image,
                last_frame,
                tool_use_id,
                context,
            )
            .await
        }
        ProviderType::OpenRouter => {
            openrouter_generate_videos(
                &provider,
                &entry.model,
                &prompt,
                count,
                duration,
                aspect.as_deref(),
                input_image,
                last_frame,
                tool_use_id,
                context,
            )
            .await
        }
        _ => Err(anyhow::anyhow!(
            "video_create does not support provider `{}`.",
            provider.kind.as_str()
        )),
    };

    let bytes_list = match outputs {
        Ok(v) if !v.is_empty() => v,
        Ok(_) => return Ok(error("Provider returned no video data.".to_string())),
        Err(e) => {
            return Ok(error(scrub_key_params(&format!(
                "video_create failed: {}",
                e
            ))))
        }
    };

    let saved = save_outputs(context, "video", "mp4", &prompt, &bytes_list).await?;
    let cost = estimate_video_cost(&entry.model, bytes_list.len() as u32, duration);
    deposit_cost(context, MediaKind::Video, cost);
    Ok(envelope(
        "video_create",
        &prompt,
        &entry.provider_key,
        &entry.model,
        &saved,
        cost,
    ))
}

async fn run_animate(
    params: Value,
    tool_use_id: &str,
    context: &ToolContext,
) -> Result<ToolOutput> {
    let entry = context.tool_config.media.effective_animate();
    if !entry.is_configured() {
        return Ok(error(
            "animate is not configured. Open Settings → Tools → Media to pick a provider and model.".to_string(),
        ));
    }
    let image_rel = match coerce_single_path(params.get("image_path")) {
        Some(s) => s,
        None => {
            return Ok(error(
                "animate requires `image_path` (project-relative).".to_string(),
            ))
        }
    };
    let prompt = match params.get("prompt").and_then(|v| v.as_str()) {
        Some(s) if !s.trim().is_empty() => s.trim().to_string(),
        _ => return Ok(error("animate requires a non-empty `prompt`.".to_string())),
    };
    let count = clamp_count(
        params.get("count").and_then(|v| v.as_u64()),
        entry.effective_max(),
    );
    let duration = params
        .get("duration_seconds")
        .and_then(|v| v.as_u64())
        .map(|d| d.clamp(2, 12) as u32);

    let abs_path = context.project_root.join(&image_rel);
    if !abs_path.exists() || !abs_path.is_file() {
        return Ok(error(format!(
            "animate: image not found at `{}` (looked for {}). Provide either a project-relative or absolute path.",
            image_rel,
            abs_path.display()
        )));
    }
    let bytes = tokio::fs::read(&abs_path)
        .await
        .map_err(|e| anyhow::anyhow!(e))?;
    let mime = guess_image_mime(&abs_path);
    let b64 = base64::engine::general_purpose::STANDARD.encode(&bytes);

    // Optional end frame for Veo 3.1 interpolation (start = `image_path`).
    let last_frame_rel = coerce_single_path(params.get("last_frame_image_path"));
    let last_frame_owned: Option<(String, &'static str)> = if let Some(rel) =
        last_frame_rel.as_ref()
    {
        let lf_abs = context.project_root.join(rel);
        if !lf_abs.exists() || !lf_abs.is_file() {
            return Ok(error(format!(
                "animate: last_frame_image_path `{}` not found (looked for {}). Provide either a project-relative or absolute path.",
                rel,
                lf_abs.display()
            )));
        }
        let lf_bytes = tokio::fs::read(&lf_abs)
            .await
            .map_err(|e| anyhow::anyhow!(e))?;
        let lf_mime = guess_image_mime(&lf_abs);
        Some((
            base64::engine::general_purpose::STANDARD.encode(&lf_bytes),
            lf_mime,
        ))
    } else {
        None
    };
    let last_frame = last_frame_owned.as_ref().map(|(b, m)| (b.as_str(), *m));

    let provider = match find_provider(&context.ai_config, &entry.provider_key) {
        Some(p) => p,
        None => {
            return Ok(error(format!(
                "animate: provider `{}` is not configured.",
                entry.provider_key
            )))
        }
    };

    context.emit_progress(tool_use_id, "Submitting animation job…");

    let outputs = match provider.kind {
        ProviderType::OpenAi => {
            openai_generate_videos(
                &provider,
                &entry.model,
                &prompt,
                count,
                duration,
                None,
                Some((&b64, mime)),
                last_frame,
                tool_use_id,
                context,
            )
            .await
        }
        ProviderType::Gemini => {
            gemini_generate_videos(
                &provider,
                &entry.model,
                &prompt,
                count,
                duration,
                None,
                Some((&b64, mime)),
                last_frame,
                tool_use_id,
                context,
            )
            .await
        }
        ProviderType::OpenRouter => {
            openrouter_generate_videos(
                &provider,
                &entry.model,
                &prompt,
                count,
                duration,
                None,
                Some((&b64, mime)),
                last_frame,
                tool_use_id,
                context,
            )
            .await
        }
        _ => Err(anyhow::anyhow!(
            "animate does not support provider `{}`.",
            provider.kind.as_str()
        )),
    };

    let bytes_list = match outputs {
        Ok(v) if !v.is_empty() => v,
        Ok(_) => return Ok(error("Provider returned no video data.".to_string())),
        Err(e) => return Ok(error(scrub_key_params(&format!("animate failed: {}", e)))),
    };

    let saved = save_outputs(context, "animation", "mp4", &prompt, &bytes_list).await?;
    let cost = estimate_video_cost(&entry.model, bytes_list.len() as u32, duration);
    deposit_cost(context, MediaKind::Video, cost);
    Ok(envelope_animate(
        &prompt,
        &image_rel,
        &entry.provider_key,
        &entry.model,
        &saved,
        cost,
    ))
}

struct ResolvedProvider {
    kind: ProviderType,
    api_key: String,
    base_url: Option<String>,
}

fn find_provider(ai_config: &Arc<AiConfig>, key: &str) -> Option<ResolvedProvider> {
    let entry = ai_config.find_by_key(key)?;
    if entry.api_key.trim().is_empty() {
        return None;
    }
    Some(ResolvedProvider {
        kind: entry.provider_type.clone(),
        api_key: entry.api_key.clone(),
        base_url: entry.base_url.clone().filter(|s| !s.trim().is_empty()),
    })
}

fn clamp_count(raw: Option<u64>, max: u32) -> u32 {
    let n = raw.unwrap_or(1) as u32;
    n.max(1).min(max)
}

/// Unwrap a single path from various model-emitted shapes (bare string, array, stringified array).
fn coerce_single_path(v: Option<&Value>) -> Option<String> {
    fn unwrap_string(raw: &str) -> Option<String> {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return None;
        }
        if trimmed.starts_with('[') && trimmed.ends_with(']') {
            if let Ok(Value::Array(arr)) = serde_json::from_str::<Value>(trimmed) {
                for entry in arr {
                    if let Some(s) = entry.as_str() {
                        if let Some(unwrapped) = unwrap_string(s) {
                            return Some(unwrapped);
                        }
                    }
                }
                return None;
            }
        }
        Some(trimmed.to_string())
    }
    match v? {
        Value::String(s) => unwrap_string(s),
        Value::Array(arr) => arr.iter().find_map(|e| e.as_str().and_then(unwrap_string)),
        _ => None,
    }
}

fn guess_image_mime(path: &std::path::Path) -> &'static str {
    let ext = path
        .extension()
        .and_then(|s| s.to_str())
        .map(|s| s.to_ascii_lowercase())
        .unwrap_or_default();
    match ext.as_str() {
        "jpg" | "jpeg" => "image/jpeg",
        "webp" => "image/webp",
        "gif" => "image/gif",
        _ => "image/png",
    }
}

fn error(msg: String) -> ToolOutput {
    ToolOutput {
        content: msg,
        is_error: true,
        attachments: Vec::new(),
    }
}

fn envelope(
    tool: &str,
    prompt: &str,
    provider_key: &str,
    model: &str,
    saved: &[String],
    cost_usd: f64,
) -> ToolOutput {
    let count = saved.len();
    let kind = if tool == "image_create" {
        "image"
    } else {
        "video"
    };
    let mut human = format!(
        "Generated {} {}{} with {} ({}). Estimated cost: ${:.4}.\nPrompt: {}\nSaved:\n",
        count,
        kind,
        if count == 1 { "" } else { "s" },
        model,
        provider_key,
        cost_usd,
        prompt
    );
    for p in saved {
        human.push_str(&format!("- {}\n", p));
    }
    let payload = json!({
        "tool": tool,
        "prompt": prompt,
        "provider": provider_key,
        "model": model,
        "paths": saved,
        "cost_usd": cost_usd,
    });
    ToolOutput {
        content: format!("{}\n```media-output\n{}\n```", human, payload),
        is_error: false,
        attachments: Vec::new(),
    }
}

fn envelope_image(
    prompt: &str,
    provider_key: &str,
    model: &str,
    saved: &[String],
    cost_usd: f64,
    source_images: &[String],
) -> ToolOutput {
    let count = saved.len();
    let edited = !source_images.is_empty();
    let mut human = if edited {
        format!(
            "Edited {} source image{} into {} variant{} with {} ({}). Estimated cost: ${:.4}.\nPrompt: {}\nSources:\n",
            source_images.len(),
            if source_images.len() == 1 { "" } else { "s" },
            count,
            if count == 1 { "" } else { "s" },
            model,
            provider_key,
            cost_usd,
            prompt
        )
    } else {
        format!(
            "Generated {} image{} with {} ({}). Estimated cost: ${:.4}.\nPrompt: {}\n",
            count,
            if count == 1 { "" } else { "s" },
            model,
            provider_key,
            cost_usd,
            prompt
        )
    };
    if edited {
        for s in source_images {
            human.push_str(&format!("- {}\n", s));
        }
        human.push_str("Saved:\n");
    } else {
        human.push_str("Saved:\n");
    }
    for p in saved {
        human.push_str(&format!("- {}\n", p));
    }
    let mut payload = json!({
        "tool": "image_create",
        "prompt": prompt,
        "provider": provider_key,
        "model": model,
        "paths": saved,
        "cost_usd": cost_usd,
    });
    if edited {
        payload["source_images"] = json!(source_images);
        payload["mode"] = json!("edit");
    } else {
        payload["mode"] = json!("generate");
    }
    ToolOutput {
        content: format!("{}\n```media-output\n{}\n```", human, payload),
        is_error: false,
        attachments: Vec::new(),
    }
}

fn envelope_animate(
    prompt: &str,
    source_image: &str,
    provider_key: &str,
    model: &str,
    saved: &[String],
    cost_usd: f64,
) -> ToolOutput {
    let mut human = format!(
        "Animated {} into {} clip(s) with {} ({}). Estimated cost: ${:.4}.\nPrompt: {}\nSource: {}\nSaved:\n",
        source_image,
        saved.len(),
        model,
        provider_key,
        cost_usd,
        prompt,
        source_image
    );
    for p in saved {
        human.push_str(&format!("- {}\n", p));
    }
    let payload = json!({
        "tool": "animate",
        "prompt": prompt,
        "source_image": source_image,
        "provider": provider_key,
        "model": model,
        "paths": saved,
        "cost_usd": cost_usd,
    });
    ToolOutput {
        content: format!("{}\n```media-output\n{}\n```", human, payload),
        is_error: false,
        attachments: Vec::new(),
    }
}

/// Slug the prompt into a short filename-safe stem, then prefix with a timestamp.
fn build_filename(kind: &str, prompt: &str, idx: usize, total: usize, ext: &str) -> String {
    let ts = chrono::Utc::now().format("%Y%m%d-%H%M%S").to_string();
    let mut slug = String::new();
    let mut last_dash = false;
    for ch in prompt.chars().take(60) {
        if ch.is_ascii_alphanumeric() {
            slug.push(ch.to_ascii_lowercase());
            last_dash = false;
        } else if !last_dash {
            slug.push('-');
            last_dash = true;
        }
    }
    let slug = slug.trim_matches('-');
    let slug = if slug.is_empty() { "untitled" } else { slug };
    if total > 1 {
        format!("{}-{}-{}-{}.{}", ts, kind, slug, idx + 1, ext)
    } else {
        format!("{}-{}-{}.{}", ts, kind, slug, ext)
    }
}

async fn save_outputs(
    context: &ToolContext,
    kind: &str,
    ext: &str,
    prompt: &str,
    bytes_list: &[Vec<u8>],
) -> Result<Vec<String>> {
    let top = if ext == "mp4" || ext == "webm" || ext == "mov" {
        GENERATED_VIDEOS_DIR
    } else {
        GENERATED_IMAGES_DIR
    };
    // Sanitise the task id — future task-id schemes might include path separators.
    let task_slug: String = context
        .task_id
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '_'
            }
        })
        .collect();
    let dir = context.project_root.join(top).join(&task_slug);
    tokio::fs::create_dir_all(&dir)
        .await
        .map_err(|e| anyhow::anyhow!(e))?;
    let total = bytes_list.len();
    let mut saved = Vec::with_capacity(total);
    for (idx, bytes) in bytes_list.iter().enumerate() {
        let name = build_filename(kind, prompt, idx, total, ext);
        let path: PathBuf = dir.join(&name);
        tokio::fs::write(&path, bytes)
            .await
            .map_err(|e| anyhow::anyhow!(e))?;
        saved.push(format!("{}/{}/{}", top, task_slug, name));
    }
    Ok(saved)
}

async fn openai_generate_images(
    provider: &ResolvedProvider,
    model: &str,
    prompt: &str,
    count: u32,
    size: Option<&str>,
    input_images: &[(&str, &str)],
) -> Result<Vec<Vec<u8>>> {
    let base = provider
        .base_url
        .clone()
        .unwrap_or_else(|| "https://api.openai.com".to_string());

    let client = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(180))
        .build()?;

    if !input_images.is_empty() {
        let url = format!("{}/v1/images/edits", base.trim_end_matches('/'));
        let size_value = size.unwrap_or("1024x1024");
        let mut form = reqwest::multipart::Form::new()
            .text("model", model.to_string())
            .text("prompt", prompt.to_string())
            .text("n", count.to_string())
            .text("size", size_value.to_string());
        // gpt-image-* always returns b64 and rejects response_format; only set it for dall-e.
        if model.starts_with("dall-e") {
            form = form.text("response_format", "b64_json".to_string());
        }
        // gpt-image-* accepts `image[]` repeated; single-image models use the first attachment.
        let field_name = if input_images.len() > 1 {
            "image[]"
        } else {
            "image"
        };
        for (idx, (b64, mime)) in input_images.iter().enumerate() {
            let bytes = base64::engine::general_purpose::STANDARD
                .decode(b64)
                .map_err(|e| anyhow::anyhow!("OpenAI input image decode: {}", e))?;
            let ext = match *mime {
                "image/jpeg" => "jpg",
                "image/webp" => "webp",
                "image/gif" => "gif",
                _ => "png",
            };
            let part = reqwest::multipart::Part::bytes(bytes)
                .file_name(format!("source-{}.{}", idx, ext))
                .mime_str(mime)
                .map_err(|e| anyhow::anyhow!("OpenAI image mime: {}", e))?;
            form = form.part(field_name, part);
        }

        let resp = client
            .post(&url)
            .bearer_auth(&provider.api_key)
            .multipart(form)
            .send()
            .await?;
        let status = resp.status();
        let text = resp.text().await.unwrap_or_default();
        if !status.is_success() {
            return Err(anyhow::anyhow!(
                "OpenAI edits {} → {}",
                status,
                truncate(&text, 600)
            ));
        }
        let v: Value = serde_json::from_str(&text)?;
        let mut out = Vec::new();
        if let Some(arr) = v.get("data").and_then(|d| d.as_array()) {
            for item in arr {
                if let Some(b64) = item.get("b64_json").and_then(|s| s.as_str()) {
                    let bytes = base64::engine::general_purpose::STANDARD
                        .decode(b64)
                        .map_err(|e| anyhow::anyhow!("OpenAI edits b64 decode: {}", e))?;
                    out.push(bytes);
                } else if let Some(url) = item.get("url").and_then(|s| s.as_str()) {
                    let bytes = client.get(url).send().await?.bytes().await?.to_vec();
                    out.push(bytes);
                }
            }
        }
        return Ok(out);
    }

    let url = format!("{}/v1/images/generations", base.trim_end_matches('/'));
    let size_value = size.unwrap_or("1024x1024");
    let mut body = json!({
        "model": model,
        "prompt": prompt,
        "n": count,
        "size": size_value,
    });
    if model.starts_with("dall-e") {
        body["response_format"] = json!("b64_json");
    }

    let resp = client
        .post(&url)
        .bearer_auth(&provider.api_key)
        .json(&body)
        .send()
        .await?;
    let status = resp.status();
    let text = resp.text().await.unwrap_or_default();
    if !status.is_success() {
        return Err(anyhow::anyhow!(
            "OpenAI {} → {}",
            status,
            truncate(&text, 600)
        ));
    }
    let v: Value = serde_json::from_str(&text)?;
    let mut out = Vec::new();
    if let Some(arr) = v.get("data").and_then(|d| d.as_array()) {
        for item in arr {
            if let Some(b64) = item.get("b64_json").and_then(|s| s.as_str()) {
                let bytes = base64::engine::general_purpose::STANDARD
                    .decode(b64)
                    .map_err(|e| anyhow::anyhow!("OpenAI b64 decode: {}", e))?;
                out.push(bytes);
            } else if let Some(url) = item.get("url").and_then(|s| s.as_str()) {
                let bytes = client.get(url).send().await?.bytes().await?.to_vec();
                out.push(bytes);
            }
        }
    }
    Ok(out)
}

async fn gemini_generate_images(
    provider: &ResolvedProvider,
    model: &str,
    prompt: &str,
    count: u32,
    input_images: &[(&str, &str)],
) -> Result<Vec<Vec<u8>>> {
    let base = provider
        .base_url
        .clone()
        .unwrap_or_else(|| "https://generativelanguage.googleapis.com".to_string());
    // API key goes in the x-goog-api-key header, never the URL — reqwest error
    // Display echoes the URL, which would leak the key into the transcript.
    let url = format!(
        "{}/v1beta/models/{}:generateContent",
        base.trim_end_matches('/'),
        model,
    );

    let mut parts: Vec<Value> = Vec::new();
    for (b64, mime) in input_images {
        parts.push(json!({
            "inlineData": {
                "mimeType": *mime,
                "data": *b64,
            }
        }));
    }
    parts.push(json!({ "text": prompt }));

    let body = json!({
        "contents": [{ "parts": parts }],
        "generationConfig": {
            "responseModalities": ["IMAGE"]
        }
    });

    let client = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(180))
        .build()?;
    let mut out = Vec::with_capacity(count as usize);
    for _ in 0..count {
        let resp = client
            .post(&url)
            .header("x-goog-api-key", &provider.api_key)
            .json(&body)
            .send()
            .await?;
        let status = resp.status();
        let text = resp.text().await.unwrap_or_default();
        if !status.is_success() {
            return Err(anyhow::anyhow!(
                "Gemini {} → {}",
                status,
                truncate(&text, 600)
            ));
        }
        let v: Value = serde_json::from_str(&text)?;
        if let Some(cands) = v.get("candidates").and_then(|c| c.as_array()) {
            for cand in cands {
                if let Some(parts) = cand
                    .get("content")
                    .and_then(|c| c.get("parts"))
                    .and_then(|p| p.as_array())
                {
                    for part in parts {
                        if let Some(b64) = part
                            .get("inlineData")
                            .and_then(|d| d.get("data"))
                            .and_then(|s| s.as_str())
                        {
                            let bytes = base64::engine::general_purpose::STANDARD
                                .decode(b64)
                                .map_err(|e| anyhow::anyhow!("Gemini b64 decode: {}", e))?;
                            out.push(bytes);
                            break;
                        }
                    }
                }
            }
        }
    }
    Ok(out)
}

/// OpenRouter image generation: the dedicated Images API (`/v1/images`) serves
/// image-only models (FLUX, Seedream, GPT Image, …); a few models only generate
/// through chat completions, so a rejected Images call falls back to that.
async fn openrouter_generate_images(
    provider: &ResolvedProvider,
    model: &str,
    prompt: &str,
    count: u32,
    size: Option<&str>,
    input_images: &[(&str, &str)],
) -> Result<Vec<Vec<u8>>> {
    let base = provider
        .base_url
        .clone()
        .unwrap_or_else(|| "https://openrouter.ai/api".to_string());
    let base = base.trim_end_matches('/');
    let client = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(300))
        .build()?;

    match openrouter_images_api(
        &client,
        base,
        provider,
        model,
        prompt,
        count,
        size,
        input_images,
    )
    .await
    {
        Ok(out) if !out.is_empty() => Ok(out),
        Ok(_) => {
            openrouter_chat_images(&client, base, provider, model, prompt, count, input_images)
                .await
        }
        Err(ImagesApiError::Fatal(e)) => Err(e),
        Err(ImagesApiError::Unsupported(images_err)) => {
            let chat =
                openrouter_chat_images(&client, base, provider, model, prompt, count, input_images)
                    .await;
            chat.map_err(|chat_err| {
                anyhow::anyhow!("OpenRouter Images API: {images_err} | chat fallback: {chat_err}")
            })
        }
    }
}

enum ImagesApiError {
    /// Auth / billing / rate-limit — the chat fallback would fail the same way.
    Fatal(anyhow::Error),
    /// The Images API rejected the request (often: model not served there).
    Unsupported(String),
}

/// Map a `WxH` size hint to the aspect ratio the OpenRouter Images API expects.
fn size_to_aspect_ratio(size: &str) -> Option<&'static str> {
    let (w, h) = size.split_once(['x', 'X'])?;
    let (w, h): (f64, f64) = (w.trim().parse().ok()?, h.trim().parse().ok()?);
    if w <= 0.0 || h <= 0.0 {
        return None;
    }
    let r = w / h;
    let options = [
        ("1:1", 1.0),
        ("3:2", 1.5),
        ("2:3", 2.0 / 3.0),
        ("16:9", 16.0 / 9.0),
        ("9:16", 9.0 / 16.0),
        ("4:3", 4.0 / 3.0),
        ("3:4", 0.75),
    ];
    options
        .iter()
        .min_by(|a, b| (a.1 - r).abs().total_cmp(&(b.1 - r).abs()))
        .map(|o| o.0)
}

/// One `POST /v1/images` call per requested image (single-image providers reject `n > 1`).
#[allow(clippy::too_many_arguments)]
async fn openrouter_images_api(
    client: &reqwest::Client,
    base: &str,
    provider: &ResolvedProvider,
    model: &str,
    prompt: &str,
    count: u32,
    size: Option<&str>,
    input_images: &[(&str, &str)],
) -> std::result::Result<Vec<Vec<u8>>, ImagesApiError> {
    let url = format!("{base}/v1/images");
    let mut body = json!({ "model": model, "prompt": prompt });
    if let Some(ar) = size.and_then(size_to_aspect_ratio) {
        body["aspect_ratio"] = json!(ar);
    }
    if !input_images.is_empty() {
        let refs: Vec<Value> = input_images
            .iter()
            .map(|(b64, mime)| {
                json!({
                    "type": "image_url",
                    "image_url": { "url": format!("data:{};base64,{}", mime, b64) }
                })
            })
            .collect();
        body["input_references"] = json!(refs);
    }

    let mut out = Vec::new();
    for _ in 0..count.max(1) {
        let resp = client
            .post(&url)
            .bearer_auth(&provider.api_key)
            .header("HTTP-Referer", "https://github.com/avijitbhuin21/Rustic")
            .header("X-Title", "Rustic")
            .json(&body)
            .send()
            .await
            .map_err(|e| ImagesApiError::Fatal(e.into()))?;
        let status = resp.status();
        let text = resp.text().await.unwrap_or_default();
        if !status.is_success() {
            let msg = format!("{} → {}", status, truncate(&text, 600));
            return Err(match status.as_u16() {
                401 | 402 | 403 | 429 => ImagesApiError::Fatal(anyhow::anyhow!("OpenRouter {msg}")),
                // A partial batch already succeeded: report rather than re-run via chat.
                _ if !out.is_empty() => ImagesApiError::Fatal(anyhow::anyhow!("OpenRouter {msg}")),
                _ => ImagesApiError::Unsupported(msg),
            });
        }
        let v: Value = serde_json::from_str(&text)
            .map_err(|e| ImagesApiError::Unsupported(format!("unparseable response: {e}")))?;
        for item in v
            .get("data")
            .and_then(|d| d.as_array())
            .into_iter()
            .flatten()
        {
            if let Some(b64) = item.get("b64_json").and_then(|s| s.as_str()) {
                if let Ok(bytes) = base64::engine::general_purpose::STANDARD.decode(b64) {
                    out.push(bytes);
                }
            } else if let Some(u) = item.get("url").and_then(|s| s.as_str()) {
                if let Some(bytes) = decode_data_url(u) {
                    out.push(bytes);
                } else if let Ok(r) = client.get(u).send().await {
                    if let Ok(b) = r.bytes().await {
                        out.push(b.to_vec());
                    }
                }
            }
        }
    }
    Ok(out)
}

/// Chat-completions image generation (`modalities: ["image","text"]`) for chat-only image models.
async fn openrouter_chat_images(
    client: &reqwest::Client,
    base: &str,
    provider: &ResolvedProvider,
    model: &str,
    prompt: &str,
    count: u32,
    input_images: &[(&str, &str)],
) -> Result<Vec<Vec<u8>>> {
    let url = format!("{}/v1/chat/completions", base);

    let content_value: Value = if input_images.is_empty() {
        json!(prompt)
    } else {
        let mut items: Vec<Value> = Vec::with_capacity(input_images.len() + 1);
        for (b64, mime) in input_images {
            items.push(json!({
                "type": "image_url",
                "image_url": { "url": format!("data:{};base64,{}", mime, b64) }
            }));
        }
        items.push(json!({ "type": "text", "text": prompt }));
        Value::Array(items)
    };

    let body = json!({
        "model": model,
        "modalities": ["image", "text"],
        "messages": [{ "role": "user", "content": content_value }],
        "n": count,
    });

    let resp = client
        .post(&url)
        .bearer_auth(&provider.api_key)
        .header("HTTP-Referer", "https://github.com/avijitbhuin21/Rustic")
        .header("X-Title", "Rustic")
        .json(&body)
        .send()
        .await?;
    let status = resp.status();
    let text = resp.text().await.unwrap_or_default();
    if !status.is_success() {
        return Err(anyhow::anyhow!(
            "OpenRouter {} → {}",
            status,
            truncate(&text, 600)
        ));
    }
    let v: Value = serde_json::from_str(&text)?;
    let mut out = Vec::new();
    if let Some(choices) = v.get("choices").and_then(|c| c.as_array()) {
        for choice in choices {
            let imgs = choice
                .get("message")
                .and_then(|m| m.get("images"))
                .and_then(|i| i.as_array());
            if let Some(imgs) = imgs {
                for img in imgs {
                    if let Some(url) = img
                        .get("image_url")
                        .and_then(|u| u.get("url"))
                        .and_then(|s| s.as_str())
                    {
                        if let Some(bytes) = decode_data_url(url) {
                            out.push(bytes);
                        } else {
                            let bytes = client.get(url).send().await?.bytes().await?.to_vec();
                            out.push(bytes);
                        }
                    }
                }
            }
        }
    }
    Ok(out)
}

fn decode_data_url(url: &str) -> Option<Vec<u8>> {
    if !url.starts_with("data:") {
        return None;
    }
    let comma = url.find(',')?;
    let meta = &url[..comma];
    let body = &url[comma + 1..];
    if meta.contains("base64") {
        base64::engine::general_purpose::STANDARD.decode(body).ok()
    } else {
        Some(body.as_bytes().to_vec())
    }
}

#[allow(clippy::too_many_arguments)]
async fn openai_generate_videos(
    provider: &ResolvedProvider,
    model: &str,
    prompt: &str,
    count: u32,
    duration: Option<u32>,
    aspect: Option<&str>,
    input_image: Option<(&str, &str)>, // (b64, mime)
    // Sora has no last-frame / interpolation parameter; accepted for a uniform
    // provider signature and intentionally ignored.
    _last_frame: Option<(&str, &str)>,
    tool_use_id: &str,
    context: &ToolContext,
) -> Result<Vec<Vec<u8>>> {
    let base = provider
        .base_url
        .clone()
        .unwrap_or_else(|| "https://api.openai.com".to_string());
    let create_url = format!("{}/v1/videos", base.trim_end_matches('/'));

    let mut out = Vec::with_capacity(count as usize);
    let client = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(120))
        .build()?;

    for idx in 0..count {
        let mut body = json!({
            "model": model,
            "prompt": prompt,
        });
        if let Some(d) = duration {
            body["seconds"] = json!(d.to_string());
        }
        if let Some(a) = aspect {
            // OpenAI uses `size` like "1280x720"; aspect remap is best-effort.
            body["size"] = match a {
                "16:9" => json!("1280x720"),
                "9:16" => json!("720x1280"),
                "1:1" => json!("720x720"),
                _ => json!(a),
            };
        }
        if let Some((b64, mime)) = input_image {
            body["input_reference"] = json!(format!("data:{};base64,{}", mime, b64));
        }

        let resp = client
            .post(&create_url)
            .bearer_auth(&provider.api_key)
            .json(&body)
            .send()
            .await?;
        let status = resp.status();
        let text = resp.text().await.unwrap_or_default();
        if !status.is_success() {
            return Err(anyhow::anyhow!(
                "OpenAI videos {} → {}",
                status,
                truncate(&text, 600)
            ));
        }
        let job: Value = serde_json::from_str(&text)?;
        let job_id = job
            .get("id")
            .and_then(|v| v.as_str())
            .ok_or_else(|| anyhow::anyhow!("OpenAI videos: missing job id"))?
            .to_string();

        let status_url = format!("{}/v1/videos/{}", base.trim_end_matches('/'), job_id);
        let mut waited = 0u64;
        let deadline_secs = 600u64; // 10 minutes cap
        let poll_secs = 8u64;
        loop {
            if check_cancel(context) {
                return Err(anyhow::anyhow!("cancelled"));
            }
            tokio::time::sleep(std::time::Duration::from_secs(poll_secs)).await;
            waited += poll_secs;
            context.emit_progress(
                tool_use_id,
                &format!(
                    "Generating video {}/{} ({}s elapsed)…",
                    idx + 1,
                    count,
                    waited
                ),
            );
            let r = client
                .get(&status_url)
                .bearer_auth(&provider.api_key)
                .send()
                .await?;
            let s = r.status();
            let t = r.text().await.unwrap_or_default();
            if !s.is_success() {
                return Err(anyhow::anyhow!(
                    "OpenAI videos poll {} → {}",
                    s,
                    truncate(&t, 400)
                ));
            }
            let j: Value = serde_json::from_str(&t)?;
            let status_str = j.get("status").and_then(|v| v.as_str()).unwrap_or("");
            if status_str == "completed" {
                let dl_url = format!(
                    "{}/v1/videos/{}/content",
                    base.trim_end_matches('/'),
                    job_id
                );
                let dl = client
                    .get(&dl_url)
                    .bearer_auth(&provider.api_key)
                    .send()
                    .await?;
                if !dl.status().is_success() {
                    return Err(anyhow::anyhow!("OpenAI videos download {}", dl.status()));
                }
                out.push(dl.bytes().await?.to_vec());
                break;
            } else if status_str == "failed" || status_str == "cancelled" {
                let msg = j
                    .get("error")
                    .and_then(|e| e.get("message"))
                    .and_then(|s| s.as_str())
                    .unwrap_or("(no message)");
                return Err(anyhow::anyhow!("OpenAI video job {}: {}", status_str, msg));
            }
            if waited >= deadline_secs {
                return Err(anyhow::anyhow!("OpenAI video timed out after {}s", waited));
            }
        }
    }
    Ok(out)
}

/// Builds the Interactions API request body for a Gemini Omni video.
fn omni_request_body(
    model: &str,
    prompt: &str,
    aspect: Option<&str>,
    input_image: Option<(&str, &str)>,
    last_frame: Option<(&str, &str)>,
) -> Value {
    let mut parts = Vec::new();
    let mut text = prompt.to_string();
    if let Some((b64, mime)) = input_image {
        parts.push(json!({"type": "image", "data": b64, "mime_type": mime}));
        // Without a tag Omni may treat the image as a loose reference; the
        // tool's contract is "this image is the first frame".
        text = match last_frame {
            Some((b64_last, mime_last)) => {
                parts.push(json!({"type": "image", "data": b64_last, "mime_type": mime_last}));
                format!("<FIRST_FRAME> <LAST_FRAME> {text}")
            }
            None => format!("<FIRST_FRAME> {text}"),
        };
    }
    parts.push(json!({"type": "text", "text": text}));
    let mut format = json!({"type": "video", "delivery": "uri"});
    if let Some(a) = aspect.filter(|a| matches!(*a, "16:9" | "9:16")) {
        format["aspect_ratio"] = json!(a);
    }
    json!({"model": model, "input": parts, "response_format": format, "store": false})
}

/// The generated video (inline base64 or file URI) in an Interactions response.
fn omni_video_output(resp: &Value) -> Option<(Option<String>, Option<String>)> {
    let pick = |c: &Value| {
        (c.get("type").and_then(Value::as_str) == Some("video")).then(|| {
            (
                c.get("data").and_then(Value::as_str).map(str::to_string),
                c.get("uri").and_then(Value::as_str).map(str::to_string),
            )
        })
    };
    if let Some(v) = resp.get("output_video").and_then(pick_any_video) {
        return Some(v);
    }
    resp.get("steps")?
        .as_array()?
        .iter()
        .rev()
        .filter(|s| s.get("type").and_then(Value::as_str) == Some("model_output"))
        .flat_map(|s| {
            s.get("content")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
        })
        .find_map(pick)
}

/// Data/URI of an `output_video` object (SDK-style responses carry no `type`).
fn pick_any_video(v: &Value) -> Option<(Option<String>, Option<String>)> {
    let data = v.get("data").and_then(Value::as_str).map(str::to_string);
    let uri = v.get("uri").and_then(Value::as_str).map(str::to_string);
    (data.is_some() || uri.is_some()).then_some((data, uri))
}

#[allow(clippy::too_many_arguments)]
async fn gemini_omni_generate_videos(
    provider: &ResolvedProvider,
    model: &str,
    prompt: &str,
    count: u32,
    aspect: Option<&str>,
    input_image: Option<(&str, &str)>,
    last_frame: Option<(&str, &str)>,
    tool_use_id: &str,
    context: &ToolContext,
) -> Result<Vec<Vec<u8>>> {
    use base64::Engine as _;
    let base = provider
        .base_url
        .clone()
        .unwrap_or_else(|| "https://generativelanguage.googleapis.com".to_string());
    let base = base.trim_end_matches('/');
    let url = format!("{base}/v1beta/interactions");
    let body = omni_request_body(model, prompt, aspect, input_image, last_frame);
    // One interaction is one synchronous generation (minutes at most).
    let client = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(900))
        .build()?;
    let mut out = Vec::new();
    for idx in 0..count {
        if check_cancel(context) {
            return Err(anyhow::anyhow!("cancelled"));
        }
        context.emit_progress(
            tool_use_id,
            &format!("Gemini Omni generating video {}/{}…", idx + 1, count),
        );
        let resp = client
            .post(&url)
            .header("x-goog-api-key", &provider.api_key)
            .json(&body)
            .send()
            .await?;
        let status = resp.status();
        let text = resp.text().await.unwrap_or_default();
        if !status.is_success() {
            return Err(anyhow::anyhow!(
                "Gemini Omni {} → {}",
                status,
                truncate(&text, 600)
            ));
        }
        let j: Value = serde_json::from_str(&text)?;
        if j.get("status").and_then(Value::as_str) == Some("failed") {
            return Err(anyhow::anyhow!(
                "Gemini Omni generation failed: {}",
                truncate(&text, 400)
            ));
        }
        let (data, uri) = omni_video_output(&j).ok_or_else(|| {
            anyhow::anyhow!(
                "Gemini Omni: no video in response: {}",
                truncate(&text, 400)
            )
        })?;
        if let Some(d) = data {
            out.push(base64::engine::general_purpose::STANDARD.decode(d.trim())?);
            continue;
        }
        let uri = uri.unwrap_or_default();
        let uri = if uri.starts_with('/') {
            format!("{base}{uri}")
        } else {
            uri
        };
        // URI delivery: the file may still be processing; poll until ACTIVE.
        if let Some(file_id) = uri
            .split("files/")
            .nth(1)
            .map(|s| s.split([':', '?', '/']).next().unwrap_or(s).to_string())
        {
            let file_url = format!("{base}/v1beta/files/{file_id}");
            let mut waited = 0u64;
            loop {
                let r = client
                    .get(&file_url)
                    .header("x-goog-api-key", &provider.api_key)
                    .send()
                    .await?;
                let info: Value = serde_json::from_str(&r.text().await.unwrap_or_default())
                    .unwrap_or(Value::Null);
                match info.get("state").and_then(Value::as_str) {
                    Some("ACTIVE") | None => break,
                    Some("FAILED") => {
                        return Err(anyhow::anyhow!("Gemini Omni: video file processing failed"))
                    }
                    _ => {}
                }
                if check_cancel(context) {
                    return Err(anyhow::anyhow!("cancelled"));
                }
                if waited >= 300 {
                    return Err(anyhow::anyhow!(
                        "Gemini Omni: video file not ready after {waited}s"
                    ));
                }
                tokio::time::sleep(std::time::Duration::from_secs(5)).await;
                waited += 5;
            }
        }
        let dl = client
            .get(&uri)
            .header("x-goog-api-key", &provider.api_key)
            .send()
            .await?;
        if !dl.status().is_success() {
            return Err(anyhow::anyhow!("Gemini Omni download {}", dl.status()));
        }
        out.push(dl.bytes().await?.to_vec());
    }
    Ok(out)
}

#[allow(clippy::too_many_arguments)]
async fn gemini_generate_videos(
    provider: &ResolvedProvider,
    model: &str,
    prompt: &str,
    count: u32,
    duration: Option<u32>,
    aspect: Option<&str>,
    input_image: Option<(&str, &str)>, // (b64, mime) — first frame
    last_frame: Option<(&str, &str)>,  // (b64, mime) — end frame, Veo 3.1 only
    tool_use_id: &str,
    context: &ToolContext,
) -> Result<Vec<Vec<u8>>> {
    if is_gemini_omni(model) {
        return gemini_omni_generate_videos(
            provider,
            model,
            prompt,
            count,
            aspect,
            input_image,
            last_frame,
            tool_use_id,
            context,
        )
        .await;
    }
    let base = provider
        .base_url
        .clone()
        .unwrap_or_else(|| "https://generativelanguage.googleapis.com".to_string());
    // API key goes in the x-goog-api-key header, never the URL (see
    // gemini_generate_images — reqwest errors echo the URL).
    let predict_url = format!(
        "{}/v1beta/models/{}:predictLongRunning",
        base.trim_end_matches('/'),
        model,
    );

    let mut instance = json!({ "prompt": prompt });
    if let Some((b64, mime)) = input_image {
        instance["image"] = json!({
            "bytesBase64Encoded": b64,
            "mimeType": mime,
        });
    }
    // Frame interpolation: end frame. Veo 3.1 only — drop it for any other
    // model so we never send a field the API would reject. Requires a first
    // frame, which the caller validates before reaching here.
    if let Some((b64, mime)) = last_frame {
        if supports_last_frame(model) {
            instance["lastFrame"] = json!({
                "bytesBase64Encoded": b64,
                "mimeType": mime,
            });
        }
    }

    let mut parameters = json!({ "sampleCount": count });
    if let Some(d) = duration {
        parameters["durationSeconds"] = json!(d);
    }
    if let Some(a) = aspect {
        parameters["aspectRatio"] = json!(a);
    }

    let body = json!({
        "instances": [instance],
        "parameters": parameters,
    });

    let client = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(120))
        .build()?;
    let resp = client
        .post(&predict_url)
        .header("x-goog-api-key", &provider.api_key)
        .json(&body)
        .send()
        .await?;
    let status = resp.status();
    let text = resp.text().await.unwrap_or_default();
    if !status.is_success() {
        return Err(anyhow::anyhow!("Veo {} → {}", status, truncate(&text, 600)));
    }
    let op: Value = serde_json::from_str(&text)?;
    let op_name = op
        .get("name")
        .and_then(|v| v.as_str())
        .ok_or_else(|| anyhow::anyhow!("Veo: missing operation name"))?
        .to_string();

    let op_url = format!("{}/v1beta/{}", base.trim_end_matches('/'), op_name);

    let mut waited = 0u64;
    let deadline = 600u64;
    let poll = 10u64;
    let final_op = loop {
        if check_cancel(context) {
            return Err(anyhow::anyhow!("cancelled"));
        }
        tokio::time::sleep(std::time::Duration::from_secs(poll)).await;
        waited += poll;
        context.emit_progress(
            tool_use_id,
            &format!("Veo generating ({}s elapsed)…", waited),
        );
        let r = client
            .get(&op_url)
            .header("x-goog-api-key", &provider.api_key)
            .send()
            .await?;
        let s = r.status();
        let t = r.text().await.unwrap_or_default();
        if !s.is_success() {
            return Err(anyhow::anyhow!("Veo poll {} → {}", s, truncate(&t, 400)));
        }
        let j: Value = serde_json::from_str(&t)?;
        if j.get("done").and_then(|v| v.as_bool()).unwrap_or(false) {
            break j;
        }
        if waited >= deadline {
            return Err(anyhow::anyhow!("Veo timed out after {}s", waited));
        }
    };

    let mut out = Vec::new();
    let videos = final_op
        .get("response")
        .and_then(|r| r.get("generateVideoResponse"))
        .and_then(|g| g.get("generatedSamples"))
        .and_then(|s| s.as_array())
        .cloned()
        .or_else(|| {
            final_op
                .get("response")
                .and_then(|r| r.get("generatedSamples"))
                .and_then(|s| s.as_array())
                .cloned()
        })
        .unwrap_or_default();

    for v in videos {
        if let Some(uri) = v
            .get("video")
            .and_then(|vv| vv.get("uri"))
            .and_then(|s| s.as_str())
        {
            // Veo download URIs are authenticated with the same API key —
            // sent as a header so the key never appears in a URL (reqwest
            // errors echo the URL). Some response URIs already embed key=;
            // the header is accepted either way.
            let dl = client
                .get(uri)
                .header("x-goog-api-key", &provider.api_key)
                .send()
                .await?;
            if !dl.status().is_success() {
                return Err(anyhow::anyhow!("Veo download {}", dl.status()));
            }
            out.push(dl.bytes().await?.to_vec());
        } else if let Some(b64) = v
            .get("video")
            .and_then(|vv| vv.get("videoBytes"))
            .and_then(|s| s.as_str())
        {
            let bytes = base64::engine::general_purpose::STANDARD
                .decode(b64)
                .map_err(|e| anyhow::anyhow!("Veo b64 decode: {}", e))?;
            out.push(bytes);
        }
    }
    Ok(out)
}

#[allow(clippy::too_many_arguments)]
async fn openrouter_generate_videos(
    provider: &ResolvedProvider,
    model: &str,
    prompt: &str,
    count: u32,
    duration: Option<u32>,
    aspect: Option<&str>,
    input_image: Option<(&str, &str)>, // (b64, mime) — first frame
    last_frame: Option<(&str, &str)>,  // (b64, mime) — end frame, interpolation-capable models only
    tool_use_id: &str,
    context: &ToolContext,
) -> Result<Vec<Vec<u8>>> {
    let base = provider
        .base_url
        .clone()
        .unwrap_or_else(|| "https://openrouter.ai/api".to_string());
    let create_url = format!("{}/v1/videos", base.trim_end_matches('/'));

    let client = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(120))
        .build()?;

    let mut out = Vec::with_capacity(count as usize);
    for idx in 0..count {
        let mut body = json!({
            "model": model,
            "prompt": prompt,
        });
        if let Some(d) = duration {
            body["duration"] = json!(d);
        }
        if let Some(a) = aspect {
            body["aspect_ratio"] = json!(a);
        }
        if input_image.is_some() || last_frame.is_some() {
            let mut frames: Vec<Value> = Vec::new();
            if let Some((b64, mime)) = input_image {
                frames.push(json!({
                    "type": "image_url",
                    "image_url": { "url": format!("data:{};base64,{}", mime, b64) },
                    "frame_type": "first_frame",
                }));
            }
            // Only models that interpolate accept an end frame; gate by id so we
            // don't send a last_frame to a model that would error on it.
            if let Some((b64, mime)) = last_frame {
                if supports_last_frame(model) {
                    frames.push(json!({
                        "type": "image_url",
                        "image_url": { "url": format!("data:{};base64,{}", mime, b64) },
                        "frame_type": "last_frame",
                    }));
                }
            }
            body["frame_images"] = json!(frames);
        }

        let resp = client
            .post(&create_url)
            .bearer_auth(&provider.api_key)
            .header("HTTP-Referer", "https://github.com/avijitbhuin21/Rustic")
            .header("X-Title", "Rustic")
            .json(&body)
            .send()
            .await?;
        let status = resp.status();
        let text = resp.text().await.unwrap_or_default();
        if !status.is_success() {
            return Err(anyhow::anyhow!(
                "OpenRouter videos {} → {}",
                status,
                truncate(&text, 600)
            ));
        }
        let job: Value = serde_json::from_str(&text)?;
        let job_id = job
            .get("id")
            .and_then(|v| v.as_str())
            .ok_or_else(|| anyhow::anyhow!("OpenRouter videos: missing job id"))?
            .to_string();

        let status_url = format!("{}/v1/videos/{}", base.trim_end_matches('/'), job_id);
        let mut waited = 0u64;
        let deadline_secs = 900u64; // 15 min cap (OpenRouter video can be slow)
        let poll_secs = 12u64;
        let final_job = loop {
            if check_cancel(context) {
                return Err(anyhow::anyhow!("cancelled"));
            }
            tokio::time::sleep(std::time::Duration::from_secs(poll_secs)).await;
            waited += poll_secs;
            context.emit_progress(
                tool_use_id,
                &format!(
                    "OpenRouter video {}/{} ({}s elapsed)…",
                    idx + 1,
                    count,
                    waited
                ),
            );
            let r = client
                .get(&status_url)
                .bearer_auth(&provider.api_key)
                .send()
                .await?;
            let s = r.status();
            let t = r.text().await.unwrap_or_default();
            if !s.is_success() {
                return Err(anyhow::anyhow!(
                    "OpenRouter videos poll {} → {}",
                    s,
                    truncate(&t, 400)
                ));
            }
            let j: Value = serde_json::from_str(&t)?;
            let st = j.get("status").and_then(|v| v.as_str()).unwrap_or("");
            if st == "completed" || st == "succeeded" {
                break j;
            }
            if st == "failed" || st == "cancelled" || st == "error" || st == "expired" {
                let msg = j
                    .get("error")
                    .and_then(|e| e.get("message"))
                    .or_else(|| j.get("error"))
                    .and_then(|s| s.as_str())
                    .unwrap_or("(no message)");
                return Err(anyhow::anyhow!("OpenRouter video {}: {}", st, msg));
            }
            if waited >= deadline_secs {
                return Err(anyhow::anyhow!(
                    "OpenRouter video timed out after {}s",
                    waited
                ));
            }
        };

        let dl_url = format!(
            "{}/v1/videos/{}/content?index=0",
            base.trim_end_matches('/'),
            job_id
        );
        let dl = client
            .get(&dl_url)
            .bearer_auth(&provider.api_key)
            .send()
            .await?;
        if dl.status().is_success() {
            out.push(dl.bytes().await?.to_vec());
            continue;
        }
        if let Some(url) = final_job
            .get("unsigned_urls")
            .and_then(|u| u.as_array())
            .and_then(|a| a.first())
            .and_then(|v| v.as_str())
        {
            let r = client.get(url).send().await?;
            if !r.status().is_success() {
                return Err(anyhow::anyhow!("OpenRouter video download {}", r.status()));
            }
            out.push(r.bytes().await?.to_vec());
        } else {
            return Err(anyhow::anyhow!(
                "OpenRouter videos: completed job has no downloadable url"
            ));
        }
    }
    Ok(out)
}

fn check_cancel(context: &ToolContext) -> bool {
    context
        .cancel_token
        .as_ref()
        .map(|t| t.load(std::sync::atomic::Ordering::Relaxed))
        .unwrap_or(false)
}

/// Redact the value of any `key=<value>` query parameter in `s`. Defense in
/// depth for error text surfaced to the model/transcript: provider errors and
/// response URIs (e.g. Veo download links) can embed an API key.
fn scrub_key_params(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut rest = s;
    while let Some(idx) = rest.find("key=") {
        let after = idx + "key=".len();
        out.push_str(&rest[..after]);
        let tail = &rest[after..];
        let end = tail
            .find(|c: char| {
                matches!(c, '&' | '"' | '\'' | ')' | ']' | '}' | ',') || c.is_whitespace()
            })
            .unwrap_or(tail.len());
        if end > 0 {
            out.push_str("[REDACTED]");
        }
        rest = &tail[end..];
    }
    out.push_str(rest);
    out
}

fn truncate(s: &str, max: usize) -> String {
    if s.len() <= max {
        return s.to_string();
    }
    let end = s.char_indices().nth(max).map(|(i, _)| i).unwrap_or(s.len());
    format!("{}…", &s[..end])
}

#[cfg(test)]
mod openrouter_image_tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    /// Tiny HTTP mock: answers by path prefix with (status, body); records request paths.
    async fn mock(
        routes: Vec<(&'static str, u16, String)>,
    ) -> (String, Arc<std::sync::Mutex<Vec<String>>>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
        let seen2 = seen.clone();
        tokio::spawn(async move {
            loop {
                let Ok((mut sock, _)) = listener.accept().await else {
                    return;
                };
                let mut buf = vec![0u8; 1 << 20];
                let mut n = 0;
                loop {
                    let r = sock.read(&mut buf[n..]).await.unwrap_or(0);
                    if r == 0 {
                        break;
                    }
                    n += r;
                    let s = String::from_utf8_lossy(&buf[..n]);
                    if let Some(h) = s.find("\r\n\r\n") {
                        let len = s[..h]
                            .lines()
                            .find_map(|l| {
                                l.to_lowercase()
                                    .strip_prefix("content-length:")
                                    .map(|v| v.trim().parse::<usize>().unwrap_or(0))
                            })
                            .unwrap_or(0);
                        if n >= h + 4 + len {
                            break;
                        }
                    }
                }
                let req = String::from_utf8_lossy(&buf[..n]).to_string();
                let path = req.split_whitespace().nth(1).unwrap_or("").to_string();
                seen2.lock().unwrap().push(path.clone());
                let (status, body) = routes
                    .iter()
                    .find(|(p, _, _)| path.starts_with(p))
                    .map(|(_, s, b)| (*s, b.clone()))
                    .unwrap_or((404, "{}".into()));
                let resp = format!(
                    "HTTP/1.1 {status} X\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = sock.write_all(resp.as_bytes()).await;
            }
        });
        (format!("http://{addr}"), seen)
    }

    fn provider(base: String) -> ResolvedProvider {
        ResolvedProvider {
            kind: ProviderType::OpenRouter,
            api_key: "k".into(),
            base_url: Some(base),
        }
    }

    #[test]
    fn omni_body_tags_frames_and_requests_uri_delivery() {
        let b = omni_request_body(
            "gemini-omni-1.1-flash",
            "a cat",
            Some("9:16"),
            Some(("AA", "image/png")),
            Some(("BB", "image/png")),
        );
        assert_eq!(b["model"], "gemini-omni-1.1-flash");
        assert_eq!(b["response_format"]["delivery"], "uri");
        assert_eq!(b["response_format"]["aspect_ratio"], "9:16");
        let input = b["input"].as_array().unwrap();
        assert_eq!(input.len(), 3);
        assert_eq!(input[2]["text"], "<FIRST_FRAME> <LAST_FRAME> a cat");
        let plain = omni_request_body("gemini-omni-1.1-flash", "a cat", Some("1:1"), None, None);
        assert_eq!(plain["input"][0]["text"], "a cat");
        assert!(
            plain["response_format"].get("aspect_ratio").is_none(),
            "unsupported ratio dropped"
        );
        assert!(
            is_gemini_omni("gemini-omni-1.1-flash") && !is_gemini_omni("veo-3.1-generate-preview")
        );
        assert!(supports_last_frame("gemini-omni-1.1-flash"));
    }

    #[tokio::test]
    async fn omni_uses_interactions_api_and_downloads_inline_or_uri_video() {
        let b64 = base64::engine::general_purpose::STANDARD.encode(b"MP4DATA");
        let inline = format!(
            r#"{{"status":"completed","steps":[{{"type":"user_input","content":[]}},{{"type":"model_output","content":[{{"type":"video","mime_type":"video/mp4","data":"{b64}"}}]}}]}}"#
        );
        let (base, seen) = mock(vec![("/v1beta/interactions", 200, inline)]).await;
        let ctx = ToolContext::new_test(std::env::temp_dir()).0;
        let p = ResolvedProvider {
            kind: ProviderType::Gemini,
            api_key: "k".into(),
            base_url: Some(base),
        };
        let out = gemini_generate_videos(
            &p,
            "gemini-omni-1.1-flash",
            "a cat",
            1,
            None,
            None,
            None,
            None,
            "t",
            &ctx,
        )
        .await
        .unwrap();
        assert_eq!(out, vec![b"MP4DATA".to_vec()]);
        assert_eq!(
            *seen.lock().unwrap(),
            vec!["/v1beta/interactions"],
            "never predictLongRunning"
        );
    }

    #[tokio::test]
    async fn omni_waits_for_the_file_then_downloads_a_uri_video() {
        let interaction = r#"{"steps":[{"type":"model_output","content":[{"type":"video","uri":"/v1beta/files/abc:download?alt=media"}]}]}"#;
        let (base, seen) = mock(vec![
            ("/v1beta/interactions", 200, interaction.into()),
            ("/v1beta/files/abc:download", 200, "MP4BYTES".into()),
            ("/v1beta/files/abc", 200, r#"{"state":"ACTIVE"}"#.into()),
        ])
        .await;
        let p = ResolvedProvider {
            kind: ProviderType::Gemini,
            api_key: "k".into(),
            base_url: Some(base),
        };
        let ctx = ToolContext::new_test(std::env::temp_dir()).0;
        let out = gemini_generate_videos(
            &p,
            "gemini-omni-1.1-flash",
            "a cat",
            1,
            None,
            None,
            None,
            None,
            "t",
            &ctx,
        )
        .await
        .unwrap();
        assert_eq!(out, vec![b"MP4BYTES".to_vec()]);
        assert_eq!(
            *seen.lock().unwrap(),
            vec![
                "/v1beta/interactions",
                "/v1beta/files/abc",
                "/v1beta/files/abc:download?alt=media"
            ]
        );
    }

    #[tokio::test]
    async fn uses_images_api_for_image_only_models() {
        let b64 = base64::engine::general_purpose::STANDARD.encode(b"PNGDATA");
        let body = format!(r#"{{"data":[{{"b64_json":"{b64}","media_type":"image/png"}}]}}"#);
        let (base, seen) = mock(vec![("/v1/images", 200, body)]).await;
        let out = openrouter_generate_images(
            &provider(base),
            "openai/gpt-image-2.6-sunburst",
            "a cat",
            2,
            Some("1536x1024"),
            &[],
        )
        .await
        .unwrap();
        assert_eq!(out, vec![b"PNGDATA".to_vec(), b"PNGDATA".to_vec()]);
        assert_eq!(*seen.lock().unwrap(), vec!["/v1/images", "/v1/images"]);
    }

    #[tokio::test]
    async fn falls_back_to_chat_when_images_api_rejects_model() {
        let b64 = base64::engine::general_purpose::STANDARD.encode(b"CHATIMG");
        let chat = format!(
            r#"{{"choices":[{{"message":{{"images":[{{"image_url":{{"url":"data:image/png;base64,{b64}"}}}}]}}}}]}}"#
        );
        let (base, seen) = mock(vec![
            (
                "/v1/images",
                400,
                r#"{"error":{"message":"model not supported"}}"#.into(),
            ),
            ("/v1/chat/completions", 200, chat),
        ])
        .await;
        let out =
            openrouter_generate_images(&provider(base), "x/chat-image", "a cat", 1, None, &[])
                .await
                .unwrap();
        assert_eq!(out, vec![b"CHATIMG".to_vec()]);
        assert_eq!(
            *seen.lock().unwrap(),
            vec!["/v1/images", "/v1/chat/completions"]
        );
    }

    #[tokio::test]
    async fn auth_errors_do_not_fall_back() {
        let (base, seen) = mock(vec![("/v1/images", 401, r#"{"error":"bad key"}"#.into())]).await;
        let err = openrouter_generate_images(&provider(base), "m", "p", 1, None, &[])
            .await
            .unwrap_err();
        assert!(err.to_string().contains("401"));
        assert_eq!(seen.lock().unwrap().len(), 1);
    }

    #[test]
    fn maps_sizes_to_aspect_ratios() {
        assert_eq!(size_to_aspect_ratio("1024x1024"), Some("1:1"));
        assert_eq!(size_to_aspect_ratio("1536x1024"), Some("3:2"));
        assert_eq!(size_to_aspect_ratio("1024x1536"), Some("2:3"));
        assert_eq!(size_to_aspect_ratio("1920x1080"), Some("16:9"));
        assert_eq!(size_to_aspect_ratio("bogus"), None);
    }
}
