//! Vision API calls for defect analysis across all supported providers.
//!
//! Extends the pattern from scraper/extraction.rs to support image content.

use std::collections::HashMap;
use std::time::Duration;

use tracing::{error, info};

use super::image_prep::{image_media_type, prepare_image};
use super::prompts::{build_defect_analysis_prompt, defect_report_schema};
use super::types::DefectReport;
use crate::mapper::DetectedDefect;
use crate::scraper::extraction::{claude_reply_text, parse_json_response, reply_tokens};
use crate::str_utils::truncate_with_ellipsis;

/// Analyze an image for print defects using the specified AI provider.
///
/// # Arguments
/// * `image_bytes` - Raw image bytes (will be resized and encoded)
/// * `current_settings` - Current profile parameter values for context
/// * `material_type` - Material type string (e.g., "PLA", "PETG")
/// * `provider` - AI provider: "claude", "openai", "kimi", or "openrouter"
/// * `model` - Model identifier
/// * `api_key` - API key for the provider
///
/// # Returns
/// DefectReport with detected defects, overall quality, and notes.
pub async fn analyze_image(
    image_bytes: &[u8],
    current_settings: &HashMap<String, f32>,
    material_type: &str,
    provider: &str,
    model: &str,
    api_key: &str,
) -> Result<DefectReport, String> {
    // Prepare image (resize + base64)
    let base64_image = prepare_image(image_bytes)?;

    let prompt = build_defect_analysis_prompt(current_settings, material_type);
    let schema = defect_report_schema();

    info!(
        "Analyzing print photo using provider '{}' model '{}'",
        provider, model
    );

    // Call the appropriate vision API
    let response_text =
        vision_reply(provider, model, api_key, &prompt, &base64_image, &schema).await?;

    // Parse response
    let report = parse_defect_report(&response_text)?;

    info!(
        "Analysis complete: {} defects found, overall quality: {}",
        report.defects.len(),
        report.overall_quality
    );

    Ok(report)
}

/// The provider's raw text reply to `prompt` about `base64_image`. The one
/// vision dispatch: defect analysis and calibration's suggestion share it.
async fn vision_reply(
    provider: &str,
    model: &str,
    api_key: &str,
    prompt: &str,
    base64_image: &str,
    schema: &serde_json::Value,
) -> Result<String, String> {
    match provider {
        "claude" => call_claude_vision(api_key, model, prompt, base64_image, schema).await,
        "openai" => call_openai_vision(api_key, model, prompt, base64_image, schema).await,
        "kimi" => call_kimi_vision(api_key, model, prompt, base64_image).await,
        "openrouter" => call_openrouter_vision(api_key, model, prompt, base64_image, schema).await,
        "local" => call_local_vision(api_key, model, prompt, base64_image).await,
        _ => {
            let msg = format!(
                "Unsupported AI provider: '{}'. Supported: claude, openai, kimi, openrouter, local",
                provider
            );
            error!("{}", msg);
            Err(msg)
        }
    }
}

/// Sends a photo and `prompt` to the configured vision provider and parses
/// its reply as JSON. The photo is resized as for defect analysis.
pub(crate) async fn complete_vision_json(
    image_bytes: &[u8],
    prompt: &str,
    schema: &serde_json::Value,
    provider: &str,
    model: &str,
    api_key: &str,
) -> Result<serde_json::Value, String> {
    let base64_image = prepare_image(image_bytes)?;
    let text = vision_reply(provider, model, api_key, prompt, &base64_image, schema).await?;
    parse_json_response(&text)
}

/// Parse the raw JSON response into a DefectReport.
fn parse_defect_report(response_text: &str) -> Result<DefectReport, String> {
    // Models without a JSON mode often wrap the report in a code fence.
    let json = parse_json_response(response_text)?;

    // Parse defects array
    let defects: Vec<DetectedDefect> = json["defects"]
        .as_array()
        .ok_or("Missing 'defects' array")?
        .iter()
        .filter_map(|d| {
            Some(DetectedDefect {
                defect_type: d["defect_type"].as_str()?.to_string(),
                severity: d["severity"].as_f64()? as f32,
                confidence: d["confidence"].as_f64()? as f32,
            })
        })
        .collect();

    let overall_quality = json["overall_quality"]
        .as_str()
        .ok_or("Missing 'overall_quality' field")?
        .to_string();

    let notes = json["notes"].as_str().map(|s| s.to_string());

    Ok(DefectReport {
        defects,
        overall_quality,
        notes,
    })
}

/// Build a reqwest client with timeout for vision API calls.
///
/// Vision calls need longer than text calls, so this client uses a 90 s
/// default. A `OnceLock` gives us process-wide reuse of the connection
/// pool and TLS state — every vision request formerly built a fresh
/// client and paid the ~50–200 ms TLS handshake.
fn build_api_client() -> Result<reqwest::Client, String> {
    static SHARED: std::sync::OnceLock<reqwest::Client> = std::sync::OnceLock::new();
    if let Some(c) = SHARED.get() {
        return Ok(c.clone());
    }
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(90))
        .build()
        .map_err(|e| format!("Failed to build HTTP client: {}", e))?;
    let _ = SHARED.set(client.clone());
    Ok(SHARED.get().cloned().unwrap_or(client))
}

/// Handle API response status and extract body.
async fn handle_api_response(
    response: reqwest::Response,
    provider: &str,
) -> Result<String, String> {
    let status = response.status();
    if !status.is_success() {
        let body = response
            .text()
            .await
            .unwrap_or_else(|_| "<failed to read>".to_string());
        let truncated = truncate_with_ellipsis(&body, 1024, "...");
        return Err(format!(
            "Vision API error: {} from {} - {}",
            status, provider, truncated
        ));
    }
    response
        .text()
        .await
        .map_err(|e| format!("Failed to read response: {}", e))
}

/// Call Claude Vision API.
async fn call_claude_vision(
    api_key: &str,
    model: &str,
    prompt: &str,
    base64_image: &str,
    schema: &serde_json::Value,
) -> Result<String, String> {
    let client = build_api_client()?;

    let body = serde_json::json!({
        "model": model,
        "max_tokens": reply_tokens("claude", model),
        "messages": [{
            "role": "user",
            "content": [
                {
                    "type": "image",
                    "source": {
                        "type": "base64",
                        "media_type": image_media_type(),
                        "data": base64_image
                    }
                },
                {
                    "type": "text",
                    "text": prompt
                }
            ]
        }],
        "output_config": {
            "format": {
                "type": "json_schema",
                "schema": schema
            }
        }
    });

    let response = client
        .post("https://api.anthropic.com/v1/messages")
        .header("x-api-key", api_key)
        .header("anthropic-version", "2023-06-01")
        .header("content-type", "application/json")
        .json(&body)
        .send()
        .await
        .map_err(|e| {
            if e.is_timeout() {
                "Vision API timeout after 90s for provider 'claude'".to_string()
            } else {
                format!("Vision API request failed for claude: {}", e)
            }
        })?;

    let body_text = handle_api_response(response, "claude").await?;

    // Parse Claude response wrapper
    let resp_json: serde_json::Value = serde_json::from_str(&body_text)
        .map_err(|e| format!("Failed to parse Claude response: {}", e))?;

    claude_reply_text(&resp_json)
}

/// Call OpenAI Vision API.
async fn call_openai_vision(
    api_key: &str,
    model: &str,
    prompt: &str,
    base64_image: &str,
    schema: &serde_json::Value,
) -> Result<String, String> {
    let client = build_api_client()?;

    let body = serde_json::json!({
        "model": model,
        "max_completion_tokens": reply_tokens("openai", model),
        "messages": [{
            "role": "user",
            "content": [
                {
                    "type": "image_url",
                    "image_url": {
                        "url": format!("data:{};base64,{}", image_media_type(), base64_image),
                        "detail": "low"  // Cost-efficient for defect detection
                    }
                },
                {
                    "type": "text",
                    "text": prompt
                }
            ]
        }],
        "response_format": {
            "type": "json_schema",
            "json_schema": {
                "name": "defect_report",
                "strict": true,
                "schema": schema
            }
        }
    });

    let response = client
        .post("https://api.openai.com/v1/chat/completions")
        .header("Authorization", format!("Bearer {}", api_key))
        .header("content-type", "application/json")
        .json(&body)
        .send()
        .await
        .map_err(|e| {
            if e.is_timeout() {
                "Vision API timeout after 90s for provider 'openai'".to_string()
            } else {
                format!("Vision API request failed for openai: {}", e)
            }
        })?;

    let body_text = handle_api_response(response, "openai").await?;

    let resp_json: serde_json::Value = serde_json::from_str(&body_text)
        .map_err(|e| format!("Failed to parse OpenAI response: {}", e))?;

    resp_json["choices"][0]["message"]["content"]
        .as_str()
        .map(|s| s.to_string())
        .ok_or_else(|| "No content in OpenAI vision response".to_string())
}

/// Call Kimi Vision API (uses json_object mode).
async fn call_kimi_vision(
    api_key: &str,
    model: &str,
    prompt: &str,
    base64_image: &str,
) -> Result<String, String> {
    let client = build_api_client()?;

    // Kimi may not support vision - include image URL in content
    // If Kimi doesn't support vision, this will return an error
    let body = serde_json::json!({
        "model": model,
        "max_tokens": reply_tokens("kimi", model),
        "messages": [{
            "role": "user",
            "content": [
                {
                    "type": "image_url",
                    "image_url": {
                        "url": format!("data:{};base64,{}", image_media_type(), base64_image)
                    }
                },
                {
                    "type": "text",
                    "text": prompt
                }
            ]
        }],
        "response_format": {
            "type": "json_object"
        }
    });

    let response = client
        .post("https://api.moonshot.cn/v1/chat/completions")
        .header("Authorization", format!("Bearer {}", api_key))
        .header("content-type", "application/json")
        .json(&body)
        .send()
        .await
        .map_err(|e| {
            if e.is_timeout() {
                "Vision API timeout after 90s for provider 'kimi'".to_string()
            } else {
                format!("Vision API request failed for kimi: {}", e)
            }
        })?;

    let body_text = handle_api_response(response, "kimi").await?;

    let resp_json: serde_json::Value = serde_json::from_str(&body_text)
        .map_err(|e| format!("Failed to parse Kimi response: {}", e))?;

    resp_json["choices"][0]["message"]["content"]
        .as_str()
        .map(|s| s.to_string())
        .ok_or_else(|| "No content in Kimi vision response".to_string())
}

/// Call OpenRouter Vision API.
async fn call_openrouter_vision(
    api_key: &str,
    model: &str,
    prompt: &str,
    base64_image: &str,
    schema: &serde_json::Value,
) -> Result<String, String> {
    let client = build_api_client()?;

    let body = serde_json::json!({
        "model": model,
        "max_tokens": reply_tokens("openrouter", model),
        "messages": [{
            "role": "user",
            "content": [
                {
                    "type": "image_url",
                    "image_url": {
                        "url": format!("data:{};base64,{}", image_media_type(), base64_image),
                        "detail": "low"
                    }
                },
                {
                    "type": "text",
                    "text": prompt
                }
            ]
        }],
        "response_format": {
            "type": "json_schema",
            "json_schema": {
                "name": "defect_report",
                "strict": true,
                "schema": schema
            }
        }
    });

    let response = client
        .post("https://openrouter.ai/api/v1/chat/completions")
        .header("Authorization", format!("Bearer {}", api_key))
        .header("content-type", "application/json")
        .json(&body)
        .send()
        .await
        .map_err(|e| {
            if e.is_timeout() {
                "Vision API timeout after 90s for provider 'openrouter'".to_string()
            } else {
                format!("Vision API request failed for openrouter: {}", e)
            }
        })?;

    let body_text = handle_api_response(response, "openrouter").await?;

    let resp_json: serde_json::Value = serde_json::from_str(&body_text)
        .map_err(|e| format!("Failed to parse OpenRouter response: {}", e))?;

    resp_json["choices"][0]["message"]["content"]
        .as_str()
        .map(|s| s.to_string())
        .ok_or_else(|| "No content in OpenRouter vision response".to_string())
}

/// Call a local OpenAI-compatible vision API (LM Studio, Ollama, etc.).
/// Tries json_object mode first, falls back to no response_format if unsupported.
/// The `api_key` argument contains the local server base URL (e.g. "http://localhost:1234").
async fn call_local_vision(
    api_key: &str,
    model: &str,
    prompt: &str,
    base64_image: &str,
) -> Result<String, String> {
    let base_url = if api_key.is_empty() {
        "http://localhost:1234"
    } else {
        api_key
    };
    let url = format!("{}/v1/chat/completions", base_url.trim_end_matches('/'));

    let client = build_api_client()?;

    let body_with_format = serde_json::json!({
        "model": model,
        "max_tokens": 1024,
        "messages": [{
            "role": "user",
            "content": [
                {
                    "type": "image_url",
                    "image_url": {
                        "url": format!("data:{};base64,{}", image_media_type(), base64_image),
                        "detail": "low"
                    }
                },
                {
                    "type": "text",
                    "text": prompt
                }
            ]
        }],
        "response_format": {
            "type": "json_object"
        }
    });

    let response = client
        .post(&url)
        .header("content-type", "application/json")
        .json(&body_with_format)
        .send()
        .await
        .map_err(|e| {
            if e.is_timeout() {
                "Vision API timeout after 90s for local server".to_string()
            } else if e.is_connect() {
                format!(
                    "Cannot connect to local server at {}. Is your local model server running?",
                    base_url
                )
            } else {
                format!("Vision API request failed for local server: {}", e)
            }
        })?;

    // If we get a 400 error about response_format, retry without it
    let body_text = if response.status() == reqwest::StatusCode::BAD_REQUEST {
        let error_body = response.text().await.unwrap_or_default();
        if error_body.contains("response_format")
            || error_body.contains("json_schema")
            || error_body.contains("json_object")
        {
            info!("Local vision server does not support response_format, retrying without it");
            let body_without_format = serde_json::json!({
                "model": model,
                "max_tokens": 1024,
                "messages": [
                    {"role": "system", "content": "You MUST respond with valid JSON only. No markdown, no code blocks, no explanation."},
                    {"role": "user", "content": [
                        {
                            "type": "image_url",
                            "image_url": {
                                "url": format!("data:{};base64,{}", image_media_type(), base64_image),
                                "detail": "low"
                            }
                        },
                        {
                            "type": "text",
                            "text": prompt
                        }
                    ]}
                ]
            });

            let retry_response = client
                .post(&url)
                .header("content-type", "application/json")
                .json(&body_without_format)
                .send()
                .await
                .map_err(|e| format!("Vision API retry request failed for local server: {}", e))?;

            handle_api_response(retry_response, "local").await?
        } else {
            error!(
                "Vision API error: 400 Bad Request from local - {}",
                error_body
            );
            return Err(format!(
                "Vision API error: 400 Bad Request from local - {}",
                error_body
            ));
        }
    } else {
        handle_api_response(response, "local").await?
    };

    let resp_json: serde_json::Value = serde_json::from_str(&body_text)
        .map_err(|e| format!("Failed to parse local server response: {}", e))?;

    resp_json["choices"][0]["message"]["content"]
        .as_str()
        .map(|s| s.to_string())
        .ok_or_else(|| "No content in local server vision response".to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_parse_defect_report_valid() {
        let json = r#"{
            "defects": [
                {"defect_type": "stringing", "severity": 0.6, "confidence": 0.85}
            ],
            "overall_quality": "acceptable",
            "notes": "Minor stringing visible"
        }"#;

        let report = parse_defect_report(json).unwrap();
        assert_eq!(report.defects.len(), 1);
        assert_eq!(report.defects[0].defect_type, "stringing");
        assert_eq!(report.overall_quality, "acceptable");
        assert_eq!(report.notes, Some("Minor stringing visible".to_string()));
    }

    #[test]
    fn a_fenced_defect_report_is_read() {
        let reply = "```json\n{\"defects\": [], \"overall_quality\": \"good\"}\n```";
        assert_eq!(parse_defect_report(reply).unwrap().overall_quality, "good");
    }

    #[test]
    fn test_parse_defect_report_multiple_defects() {
        let json = r#"{
            "defects": [
                {"defect_type": "stringing", "severity": 0.6, "confidence": 0.85},
                {"defect_type": "warping", "severity": 0.3, "confidence": 0.7}
            ],
            "overall_quality": "poor",
            "notes": null
        }"#;

        let report = parse_defect_report(json).unwrap();
        assert_eq!(report.defects.len(), 2);
        assert_eq!(report.defects[0].defect_type, "stringing");
        assert_eq!(report.defects[1].defect_type, "warping");
        assert_eq!(report.overall_quality, "poor");
        assert!(report.notes.is_none());
    }

    #[test]
    fn test_parse_defect_report_no_defects() {
        let json = r#"{
            "defects": [],
            "overall_quality": "excellent",
            "notes": null
        }"#;

        let report = parse_defect_report(json).unwrap();
        assert!(report.defects.is_empty());
        assert_eq!(report.overall_quality, "excellent");
        assert!(report.notes.is_none());
    }

    #[test]
    fn test_parse_defect_report_missing_quality() {
        let json = r#"{"defects": []}"#;
        let result = parse_defect_report(json);
        assert!(result.is_err());
        assert!(result.unwrap_err().contains("overall_quality"));
    }

    #[test]
    fn test_parse_defect_report_missing_defects() {
        let json = r#"{"overall_quality": "good"}"#;
        let result = parse_defect_report(json);
        assert!(result.is_err());
        assert!(result.unwrap_err().contains("defects"));
    }

    #[test]
    fn test_parse_defect_report_invalid_json() {
        let result = parse_defect_report("not valid json");
        assert!(result.is_err());
        assert!(result.unwrap_err().contains("Failed to parse"));
    }

    #[test]
    fn test_parse_defect_report_skips_malformed_defects() {
        let json = r#"{
            "defects": [
                {"defect_type": "stringing", "severity": 0.6, "confidence": 0.85},
                {"defect_type": "warping"}
            ],
            "overall_quality": "poor",
            "notes": null
        }"#;

        let report = parse_defect_report(json).unwrap();
        // Second defect is skipped because it's missing severity/confidence
        assert_eq!(report.defects.len(), 1);
        assert_eq!(report.defects[0].defect_type, "stringing");
    }

    #[tokio::test]
    async fn test_analyze_image_unsupported_provider() {
        // This will fail on image prep (too small) but tests provider validation path
        let result = analyze_image(
            &[0; 100],
            &HashMap::new(),
            "PLA",
            "invalid_provider",
            "model",
            "key",
        )
        .await;
        assert!(result.is_err());
    }

    #[tokio::test]
    async fn complete_vision_json_names_an_unsupported_provider() {
        let mut png = std::io::Cursor::new(Vec::new());
        image::DynamicImage::new_rgb8(300, 300)
            .write_to(&mut png, image::ImageFormat::Png)
            .unwrap();
        let err = complete_vision_json(
            png.get_ref(),
            "pick one",
            &serde_json::json!({}),
            "nope",
            "model",
            "key",
        )
        .await
        .unwrap_err();
        assert!(err.contains("Unsupported AI provider"), "{err}");
    }

    #[test]
    fn test_build_api_client_succeeds() {
        let client = build_api_client();
        assert!(client.is_ok());
    }
}
