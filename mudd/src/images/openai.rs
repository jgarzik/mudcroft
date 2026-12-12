//! OpenAI Images API for room backgrounds and transparent sprites.

use std::time::Duration;

use base64::{Engine, engine::general_purpose::STANDARD};
use serde::Deserialize;
use serde_json::json;

use super::ImageData;

pub(crate) struct OpenAiImages {
    http: reqwest::Client,
    api_key: String,
    base_url: String,
    model: String,
}

#[derive(Deserialize)]
struct ImagesResponse {
    data: Vec<GeneratedImage>,
}

#[derive(Deserialize)]
struct GeneratedImage {
    b64_json: String,
}

impl OpenAiImages {
    pub(crate) fn from_env() -> Option<Self> {
        let api_key = std::env::var("OPENAI_API_KEY")
            .ok()
            .filter(|key| !key.trim().is_empty())?;
        Some(Self {
            http: reqwest::Client::builder()
                .timeout(Duration::from_secs(180))
                .redirect(reqwest::redirect::Policy::none())
                .build()
                .expect("build images HTTP client"),
            api_key,
            base_url: std::env::var("OPENAI_IMAGE_API_URL")
                .unwrap_or_else(|_| "https://api.openai.com/v1".to_string()),
            model: std::env::var("OPENAI_IMAGE_MODEL")
                .unwrap_or_else(|_| "gpt-image-2.6-flare".to_string()),
        })
    }

    pub(crate) async fn generate(
        &self,
        prompt: &str,
        sprite: bool,
        reference: Option<ImageData>,
    ) -> Result<Vec<u8>, String> {
        const LIMIT: usize = 8 * 1024 * 1024;
        let mut body = json!({
            "model": self.model,
            "prompt": prompt,
            "size": if sprite { "1024x1024" } else { "1536x1024" },
            "background": if sprite { "transparent" } else { "opaque" },
            "quality": "medium",
            "output_format": "png",
            "n": 1,
        });
        let endpoint = if let Some(image) = reference {
            if !matches!(
                image.mime_type.as_str(),
                "image/png" | "image/jpeg" | "image/webp"
            ) || image.data.len() > LIMIT
            {
                return Err("The reference must be a PNG, JPEG or WebP under 8 MiB.".into());
            }
            let data_url = format!(
                "data:{};base64,{}",
                image.mime_type,
                STANDARD.encode(image.data)
            );
            body["images"] = json!([{ "image_url": data_url }]);
            "edits"
        } else {
            "generations"
        };

        let mut response = self
            .http
            .post(format!(
                "{}/images/{endpoint}",
                self.base_url.trim_end_matches('/')
            ))
            .bearer_auth(&self.api_key)
            .json(&body)
            .send()
            .await
            .map_err(|_| "OpenAI Images request failed or timed out.".to_string())?;
        if !response.status().is_success() {
            return Err(format!(
                "OpenAI Images returned HTTP {}.",
                response.status().as_u16()
            ));
        }

        let mut body = Vec::new();
        while let Some(chunk) = response
            .chunk()
            .await
            .map_err(|_| "Could not read OpenAI image response.")?
        {
            if body.len() + chunk.len() > LIMIT.div_ceil(3) * 4 + 4096 {
                return Err("OpenAI image response was too large.".into());
            }
            body.extend_from_slice(&chunk);
        }
        let image = serde_json::from_slice::<ImagesResponse>(&body)
            .map_err(|_| "OpenAI returned an invalid image response.")?
            .data
            .into_iter()
            .next()
            .ok_or("OpenAI returned no image.")?;
        let bytes = STANDARD
            .decode(image.b64_json)
            .map_err(|_| "OpenAI returned invalid image data.")?;
        if !bytes.starts_with(b"\x89PNG\r\n\x1a\n") || bytes.len() > LIMIT {
            return Err("OpenAI returned an unsupported image.".into());
        }
        Ok(bytes)
    }
}
