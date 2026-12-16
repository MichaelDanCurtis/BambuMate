use std::time::Duration;

use serde_json;
use tracing::{error, info, warn};

use super::prompts::{
    build_extraction_prompt, build_html_extraction_prompt, build_knowledge_prompt,
    build_nozzle_tuning_prompt, filament_specs_json_schema, nozzle_tuning_json_schema,
};
use super::types::{FilamentSpecs, MaterialType, NozzleTuning, NozzleTuningChange};
use super::validation::{constraints_for_material, validate_specs};
use crate::profile::nozzle::max_volumetric_speed_cap;
use crate::str_utils::truncate_with_ellipsis;

/// Extract filament specifications from page text using an LLM provider.
///
/// Sends the page text with a structured extraction prompt to the specified
/// AI provider, parses the structured JSON response into a FilamentSpecs,
/// and validates the result against physical constraints.
///
/// # Arguments
/// * `page_text` - Plain text content of the manufacturer page (already converted from HTML)
/// * `filament_name` - The filament name to extract specs for
/// * `provider` - AI provider: "claude", "openai", "kimi", or "openrouter"
/// * `model` - Model identifier (e.g., "claude-sonnet-5", "gpt-5.5")
/// * `api_key` - API key for the provider (retrieved from keychain at command layer)
///
/// # Errors
/// Returns descriptive error messages for:
/// - Unsupported provider
/// - Network timeouts (60s)
/// - Non-2xx HTTP responses
/// - Invalid JSON from LLM
/// - JSON that doesn't match FilamentSpecs schema
pub async fn extract_specs(
    page_text: &str,
    filament_name: &str,
    provider: &str,
    model: &str,
    api_key: &str,
) -> Result<FilamentSpecs, String> {
    let prompt = build_extraction_prompt(filament_name, page_text);
    let schema = filament_specs_json_schema();

    info!(
        "Extracting specs for '{}' using provider '{}' model '{}'",
        filament_name, provider, model
    );

    let response_json = complete_json(&prompt, &schema, provider, model, api_key).await?;

    // Map the LLM response JSON to our FilamentSpecs struct.
    // The LLM schema uses "confidence" but our struct uses "extraction_confidence",
    // and the LLM schema doesn't include source_url or diameter_mm.
    let specs = map_response_to_specs(&response_json, filament_name).map_err(|e| {
        let msg = format!(
            "LLM response JSON does not match FilamentSpecs schema: {}",
            e
        );
        error!("{}", msg);
        msg
    })?;

    // Validate against physical constraints
    let warnings = validate_specs(&specs);
    for w in &warnings {
        warn!(
            "Validation warning for '{}': {} (field: {}, value: {})",
            filament_name, w.message, w.field, w.value
        );
    }

    info!(
        "Extracted specs for '{}': confidence={}, warnings={}",
        filament_name,
        specs.extraction_confidence,
        warnings.len()
    );

    Ok(specs)
}

/// Extract filament specifications from raw HTML using an LLM provider.
///
/// Unlike `extract_specs` which receives pre-converted plain text, this function
/// sends the raw HTML directly to the LLM. This preserves structural information
/// (tables, meta tags, JSON-LD, spec lists) that gets lost during HTML-to-text
/// conversion, resulting in significantly better extraction accuracy.
///
/// The HTML is truncated to ~50K characters to stay within context limits.
pub async fn extract_specs_from_html(
    html: &str,
    filament_name: &str,
    provider: &str,
    model: &str,
    api_key: &str,
) -> Result<FilamentSpecs, String> {
    let prompt = build_html_extraction_prompt(filament_name, html);
    let schema = filament_specs_json_schema();

    info!(
        "Extracting specs from HTML for '{}' using provider '{}' model '{}'",
        filament_name, provider, model
    );

    let response_json = complete_json(&prompt, &schema, provider, model, api_key).await?;

    let specs = map_response_to_specs(&response_json, filament_name).map_err(|e| {
        let msg = format!(
            "LLM response JSON does not match FilamentSpecs schema: {}",
            e
        );
        error!("{}", msg);
        msg
    })?;

    // Validate against physical constraints
    let warnings = validate_specs(&specs);
    for w in &warnings {
        warn!(
            "Validation warning for '{}': {} (field: {}, value: {})",
            filament_name, w.message, w.field, w.value
        );
    }

    info!(
        "Extracted specs from HTML for '{}': confidence={}, warnings={}",
        filament_name,
        specs.extraction_confidence,
        warnings.len()
    );

    Ok(specs)
}

/// Generate filament specifications from AI knowledge (no web scraping needed).
///
/// This is the ultimate fallback when:
/// - The filament is not in the catalog
/// - Web scraping fails or returns no useful content
/// - The user just wants quick recommendations
///
/// The AI uses its training knowledge about 3D printing filaments to provide
/// reasonable settings based on the material type and any brand-specific
/// knowledge it may have.
///
/// # Arguments
/// * `filament_name` - The filament name (e.g., "Sunlu PLA 2.0", "eSUN PETG")
/// * `provider` - AI provider: "claude", "openai", "kimi", or "openrouter"
/// * `model` - Model identifier
/// * `api_key` - API key for the provider
pub async fn generate_specs_from_knowledge(
    filament_name: &str,
    provider: &str,
    model: &str,
    api_key: &str,
) -> Result<FilamentSpecs, String> {
    let prompt = build_knowledge_prompt(filament_name);
    let schema = filament_specs_json_schema();

    info!(
        "Generating specs from AI knowledge for '{}' using provider '{}' model '{}'",
        filament_name, provider, model
    );

    let response_json = complete_json(&prompt, &schema, provider, model, api_key).await?;

    // Map the LLM response JSON to our FilamentSpecs struct
    let mut specs = map_response_to_specs(&response_json, filament_name).map_err(|e| {
        let msg = format!(
            "LLM response JSON does not match FilamentSpecs schema: {}",
            e
        );
        error!("{}", msg);
        msg
    })?;

    // Mark as AI-generated (no source URL)
    specs.source_url = "ai-knowledge".to_string();

    // Validate against physical constraints
    let warnings = validate_specs(&specs);
    for w in &warnings {
        warn!(
            "Validation warning for '{}': {} (field: {}, value: {})",
            filament_name, w.message, w.field, w.value
        );
    }

    info!(
        "Generated specs from knowledge for '{}': confidence={}, warnings={}",
        filament_name,
        specs.extraction_confidence,
        warnings.len()
    );

    Ok(specs)
}

/// Review a spec sheet for one specific nozzle diameter using the AI provider.
///
/// Manufacturer datasheets (and the AI's own knowledge) describe a filament for
/// a standard 0.4 mm nozzle. Several profile settings are really properties of
/// the *hot end*: volumetric flow above all, but also pressure advance,
/// retraction, cooling and temperature. This asks the model for a sparse patch
/// of only the settings that should differ for `nozzle_diameter`.
///
/// The response is treated as advisory:
/// - values are clamped into physically safe ranges for the material,
/// - `max_volumetric_speed` is clamped to the app's hard per-nozzle ceiling
///   (see [`crate::profile::nozzle`]) whether the AI respected it or not, and
/// - that ceiling is applied even when the AI proposes no change at all.
///
/// # Arguments
/// * `specs` - Specs as sourced (assumed to target a 0.4 mm nozzle)
/// * `filament_name` - Display name used in the prompt
/// * `nozzle_diameter` - Target nozzle diameter in mm (e.g. 0.2)
/// * `provider` / `model` / `api_key` - AI provider configuration
pub async fn tune_specs_for_nozzle(
    specs: &FilamentSpecs,
    filament_name: &str,
    nozzle_diameter: f32,
    provider: &str,
    model: &str,
    api_key: &str,
) -> Result<NozzleTuning, String> {
    let flow_cap = max_volumetric_speed_cap(nozzle_diameter);
    let current = current_nozzle_settings(specs);
    let prompt = build_nozzle_tuning_prompt(
        filament_name,
        &specs.material,
        nozzle_diameter,
        flow_cap,
        &current,
    );
    let schema = nozzle_tuning_json_schema();

    info!(
        "Tuning specs for '{}' at {}mm nozzle (cap {} mm3/s) using provider '{}' model '{}'",
        filament_name, nozzle_diameter, flow_cap, provider, model
    );

    let response_json = complete_json(&prompt, &schema, provider, model, api_key).await?;

    let mut tuning = apply_nozzle_tuning(specs, nozzle_diameter, &response_json);

    // The AI's answer is advisory; the ceiling is not. Apply it last so a model
    // that ignored (or never touched) the flow limit can't ship an impossible
    // profile.
    enforce_flow_cap(&mut tuning);

    for w in validate_specs(&tuning.specs) {
        // Only surface warnings caused by this review — the input specs may
        // already carry unrelated out-of-range values.
        if !tuning.changes.iter().any(|c| c.field == w.field) {
            continue;
        }
        warn!(
            "Nozzle tuning produced an out-of-range value for '{}': {} (field: {}, value: {})",
            filament_name, w.message, w.field, w.value
        );
        tuning.notes.push(format!("Warning: {}", w.message));
    }

    info!(
        "Nozzle tuning for '{}' at {}mm: {} change(s), confidence={}",
        filament_name,
        nozzle_diameter,
        tuning.changes.len(),
        tuning.confidence
    );

    Ok(tuning)
}

/// Apply the deterministic per-nozzle flow ceiling to already-tuned specs,
/// recording it as a change when it actually bites.
fn enforce_flow_cap(tuning: &mut NozzleTuning) {
    let Some(value) = tuning.specs.max_volumetric_speed else {
        return;
    };
    if value <= tuning.flow_cap {
        return;
    }

    tuning.specs.max_volumetric_speed = Some(tuning.flow_cap);

    // Fold into the AI's own change entry when it already touched this field,
    // so the audit trail shows one final value rather than two.
    if let Some(existing) = tuning
        .changes
        .iter_mut()
        .find(|c| c.field == "max_volumetric_speed")
    {
        existing.to = format_number(tuning.flow_cap);
        existing.source = "limit".to_string();
    } else {
        tuning.changes.push(NozzleTuningChange {
            field: "max_volumetric_speed".to_string(),
            from: format_number(value),
            to: format_number(tuning.flow_cap),
            source: "limit".to_string(),
        });
    }

    tuning.notes.push(format!(
        "Max volumetric flow capped at {} mm³/s — a {:.1} mm nozzle cannot sustain {} mm³/s.",
        format_number(tuning.flow_cap),
        tuning.nozzle_diameter,
        format_number(value)
    ));
}

/// Collect the current values of the nozzle-dependent settings for the prompt.
fn current_nozzle_settings(specs: &FilamentSpecs) -> serde_json::Value {
    serde_json::json!({
        "max_volumetric_speed": specs.max_volumetric_speed,
        "nozzle_temperature": specs.nozzle_temperature,
        "nozzle_temperature_initial_layer": specs.nozzle_temperature_initial_layer,
        "filament_flow_ratio": specs.filament_flow_ratio,
        "pressure_advance": specs.pressure_advance,
        "fan_min_speed": specs.fan_min_speed,
        "fan_max_speed": specs.fan_max_speed,
        "overhang_fan_speed": specs.overhang_fan_speed,
        "slow_down_layer_time": specs.slow_down_layer_time,
        "slow_down_min_speed": specs.slow_down_min_speed,
        "retraction_distance_mm": specs.retraction_distance_mm,
        "retraction_speed_mm_s": specs.retraction_speed_mm_s,
        "deretraction_speed_mm_s": specs.deretraction_speed_mm_s,
        "bridge_speed": specs.bridge_speed,
    })
}

/// Apply a nozzle tuning response onto `specs` as a sparse patch.
///
/// Only non-null fields are applied, each clamped into a physically safe range.
/// Values identical to the current one are not recorded as changes.
fn apply_nozzle_tuning(
    specs: &FilamentSpecs,
    nozzle_diameter: f32,
    json: &serde_json::Value,
) -> NozzleTuning {
    let mut tuned = specs.clone();
    let mut changes: Vec<NozzleTuningChange> = Vec::new();

    let constraints = constraints_for_material(&MaterialType::from_str(&specs.material));
    // Allow the same headroom the generator uses for the BS temperature slider.
    let temp_lo = constraints.nozzle_temp_min;
    let temp_hi = constraints.nozzle_temp_max;

    macro_rules! patch_f32 {
        ($key:literal, $field:ident, $lo:expr, $hi:expr) => {
            if let Some(raw) = json[$key].as_f64() {
                let value = (raw as f32).clamp($lo, $hi);
                let changed = match tuned.$field {
                    Some(current) => (current - value).abs() > f32::EPSILON,
                    None => true,
                };
                if changed {
                    changes.push(NozzleTuningChange {
                        field: $key.to_string(),
                        from: opt_number(tuned.$field),
                        to: format_number(value),
                        source: "ai".to_string(),
                    });
                    tuned.$field = Some(value);
                }
            }
        };
    }

    macro_rules! patch_int {
        ($key:literal, $field:ident, $ty:ty, $lo:expr, $hi:expr) => {
            if let Some(raw) = json[$key].as_f64() {
                let value = (raw.round() as i64).clamp($lo as i64, $hi as i64) as $ty;
                if tuned.$field != Some(value) {
                    changes.push(NozzleTuningChange {
                        field: $key.to_string(),
                        from: opt_display(tuned.$field),
                        to: value.to_string(),
                        source: "ai".to_string(),
                    });
                    tuned.$field = Some(value);
                }
            }
        };
    }

    // Flow: an upper bound of the per-nozzle cap is enforced separately, but
    // clamp here too so the recorded change never shows an impossible value.
    patch_f32!(
        "max_volumetric_speed",
        max_volumetric_speed,
        0.1,
        max_volumetric_speed_cap(nozzle_diameter)
    );
    patch_f32!("filament_flow_ratio", filament_flow_ratio, 0.5, 1.5);
    patch_f32!("pressure_advance", pressure_advance, 0.0, 2.0);
    patch_f32!("retraction_distance_mm", retraction_distance_mm, 0.0, 10.0);

    patch_int!(
        "nozzle_temperature",
        nozzle_temperature,
        u16,
        temp_lo,
        temp_hi
    );
    patch_int!(
        "nozzle_temperature_initial_layer",
        nozzle_temperature_initial_layer,
        u16,
        temp_lo,
        temp_hi
    );
    patch_int!("fan_min_speed", fan_min_speed, u8, 0, 100);
    patch_int!("fan_max_speed", fan_max_speed, u8, 0, 100);
    patch_int!("overhang_fan_speed", overhang_fan_speed, u8, 0, 100);
    patch_int!("slow_down_layer_time", slow_down_layer_time, u8, 0, 255);
    patch_int!("slow_down_min_speed", slow_down_min_speed, u16, 0, 1000);
    patch_int!("retraction_speed_mm_s", retraction_speed_mm_s, u16, 0, 200);
    patch_int!(
        "deretraction_speed_mm_s",
        deretraction_speed_mm_s,
        u16,
        0,
        200
    );
    patch_int!("bridge_speed", bridge_speed, u16, 0, 500);

    let notes = json["notes"]
        .as_array()
        .map(|arr| {
            arr.iter()
                .filter_map(|v| v.as_str())
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
                .collect()
        })
        .unwrap_or_default();

    NozzleTuning {
        specs: tuned,
        nozzle_diameter,
        flow_cap: max_volumetric_speed_cap(nozzle_diameter),
        changes,
        notes,
        confidence: json["confidence"].as_f64().unwrap_or(0.0) as f32,
    }
}

/// Format a float the way the UI expects: integers without a trailing `.0`.
fn format_number(value: f32) -> String {
    if (value - value.round()).abs() < f32::EPSILON {
        format!("{:.0}", value)
    } else {
        format!("{:.2}", value)
    }
}

/// Render an optional float, using `"unset"` for `None`.
fn opt_number(value: Option<f32>) -> String {
    value
        .map(format_number)
        .unwrap_or_else(|| "unset".to_string())
}

/// Render an optional value, using `"unset"` for `None`.
fn opt_display<T: std::fmt::Display>(value: Option<T>) -> String {
    value
        .map(|v| v.to_string())
        .unwrap_or_else(|| "unset".to_string())
}

/// Map the raw LLM response JSON to our FilamentSpecs struct.
/// Handles field name differences (confidence -> extraction_confidence)
/// and adds default values for fields not in the LLM schema (source_url, diameter_mm).
fn map_response_to_specs(
    json: &serde_json::Value,
    filament_name: &str,
) -> Result<FilamentSpecs, String> {
    // Read "serial" from the LLM response; fall back to stripping brand+material from filament_name.
    // infer_serial() always returns a non-empty value (defaults to "Basic").
    let serial = {
        let s = json["serial"]
            .as_str()
            .map(|s| s.trim().to_string())
            .unwrap_or_default();
        if s.is_empty() {
            crate::scraper::html_extractor::infer_serial(filament_name)
        } else {
            s
        }
    };
    let brand = json["brand"]
        .as_str()
        .ok_or("Missing 'brand' field")?
        .to_string();
    let material = json["material"]
        .as_str()
        .ok_or("Missing 'material' field")?
        .to_string();

    Ok(FilamentSpecs {
        serial,
        brand,
        material,
        nozzle_temp_min: json["nozzle_temp_min"].as_u64().map(|v| v as u16),
        nozzle_temp_max: json["nozzle_temp_max"].as_u64().map(|v| v as u16),
        bed_temp_min: json["bed_temp_min"].as_u64().map(|v| v as u16),
        bed_temp_max: json["bed_temp_max"].as_u64().map(|v| v as u16),

        // Actual printing temperatures
        nozzle_temperature: json["nozzle_temperature"].as_u64().map(|v| v as u16),
        nozzle_temperature_initial_layer: json["nozzle_temperature_initial_layer"]
            .as_u64()
            .map(|v| v as u16),

        // Per-plate bed temperatures
        hot_plate_temp: json["hot_plate_temp"].as_u64().map(|v| v as u16),
        hot_plate_temp_initial_layer: json["hot_plate_temp_initial_layer"]
            .as_u64()
            .map(|v| v as u16),
        cool_plate_temp: json["cool_plate_temp"].as_u64().map(|v| v as u16),
        cool_plate_temp_initial_layer: json["cool_plate_temp_initial_layer"]
            .as_u64()
            .map(|v| v as u16),
        eng_plate_temp: json["eng_plate_temp"].as_u64().map(|v| v as u16),
        eng_plate_temp_initial_layer: json["eng_plate_temp_initial_layer"]
            .as_u64()
            .map(|v| v as u16),
        textured_plate_temp: json["textured_plate_temp"].as_u64().map(|v| v as u16),
        textured_plate_temp_initial_layer: json["textured_plate_temp_initial_layer"]
            .as_u64()
            .map(|v| v as u16),

        // Flow & volumetric speed
        max_volumetric_speed: json["max_volumetric_speed"].as_f64().map(|v| v as f32),
        filament_flow_ratio: json["filament_flow_ratio"].as_f64().map(|v| v as f32),
        pressure_advance: json["pressure_advance"].as_f64().map(|v| v as f32),

        // Fan/cooling curve
        fan_min_speed: json["fan_min_speed"].as_u64().map(|v| v as u8),
        fan_max_speed: json["fan_max_speed"].as_u64().map(|v| v as u8),
        overhang_fan_speed: json["overhang_fan_speed"].as_u64().map(|v| v as u8),
        close_fan_the_first_x_layers: json["close_fan_the_first_x_layers"]
            .as_u64()
            .map(|v| v as u8),
        additional_cooling_fan_speed: json["additional_cooling_fan_speed"]
            .as_u64()
            .map(|v| v as u8),

        // Legacy fan field
        fan_speed_percent: json["fan_speed_percent"].as_u64().map(|v| v as u8),

        // Cooling slowdown
        slow_down_layer_time: json["slow_down_layer_time"].as_u64().map(|v| v as u8),
        slow_down_min_speed: json["slow_down_min_speed"].as_u64().map(|v| v as u16),

        // Retraction
        retraction_distance_mm: json["retraction_distance_mm"].as_f64().map(|v| v as f32),
        retraction_speed_mm_s: json["retraction_speed_mm_s"].as_u64().map(|v| v as u16),
        deretraction_speed_mm_s: json["deretraction_speed_mm_s"].as_u64().map(|v| v as u16),

        // Overhang/bridge
        bridge_speed: json["bridge_speed"].as_u64().map(|v| v as u16),

        // Physical properties
        density_g_cm3: json["density_g_cm3"].as_f64().map(|v| v as f32),
        diameter_mm: json["diameter_mm"].as_f64().map(|v| v as f32),
        temperature_vitrification: json["temperature_vitrification"].as_u64().map(|v| v as u16),
        filament_cost: json["filament_cost"].as_f64().map(|v| v as f32),

        // Legacy speed
        max_speed_mm_s: json["max_speed_mm_s"].as_u64().map(|v| v as u16),

        // Metadata
        source_url: json["source_url"].as_str().unwrap_or("").to_string(),
        extraction_confidence: json["confidence"].as_f64().unwrap_or(0.0) as f32,
    })
}

/// Send `prompt` to the configured provider and parse its reply as JSON.
/// The one provider dispatch every AI feature shares: spec extraction,
/// nozzle tuning and the filament advisor. `schema` is used by providers
/// that support structured output.
pub(crate) async fn complete_json(
    prompt: &str,
    schema: &serde_json::Value,
    provider: &str,
    model: &str,
    api_key: &str,
) -> Result<serde_json::Value, String> {
    let response_text = match provider {
        "claude" => call_claude(api_key, model, prompt, schema).await?,
        "openai" => call_openai(api_key, model, prompt, schema).await?,
        "kimi" => call_kimi(api_key, model, prompt).await?,
        "openrouter" => call_openrouter(api_key, model, prompt, schema).await?,
        "local" => call_local(api_key, model, prompt).await?,
        _ => {
            let msg = format!(
                "Unsupported AI provider: '{}'. Supported: claude, openai, kimi, openrouter, local",
                provider
            );
            error!("{}", msg);
            return Err(msg);
        }
    };
    parse_json_response(&response_text)
}

/// A model's reply as JSON, with any markdown code fence removed.
pub(crate) fn parse_json_response(raw: &str) -> Result<serde_json::Value, String> {
    let text = strip_markdown_json(raw);
    serde_json::from_str(&text).map_err(|e| {
        let truncated = truncate_with_ellipsis(&text, 500, "...");
        let msg = format!(
            "Failed to parse LLM response as JSON: {}. Raw response (first 500 chars): {}",
            e, truncated
        );
        error!("{}", msg);
        msg
    })
}

/// Strip markdown code fences from LLM response if present.
/// Some providers (especially without strict JSON mode) wrap JSON in ```json ... ```.
fn strip_markdown_json(text: &str) -> String {
    let trimmed = text.trim();
    if trimmed.starts_with("```") {
        // Remove opening fence (with optional language tag)
        let after_open = if let Some(pos) = trimmed.find('\n') {
            &trimmed[pos + 1..]
        } else {
            trimmed
        };
        // Remove closing fence
        let cleaned = after_open.trim_end();
        if cleaned.ends_with("```") {
            cleaned[..cleaned.len() - 3].trim().to_string()
        } else {
            cleaned.to_string()
        }
    } else {
        trimmed.to_string()
    }
}

/// Return a process-wide shared reqwest client tuned for LLM API calls.
///
/// A single client shares the connection pool + TLS state across every LLM
/// request. Individual callers may still tighten the per-request timeout
/// via `RequestBuilder::timeout` if needed.
fn build_api_client() -> Result<reqwest::Client, String> {
    static SHARED: std::sync::OnceLock<reqwest::Client> = std::sync::OnceLock::new();
    if let Some(c) = SHARED.get() {
        return Ok(c.clone());
    }
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(60))
        .connect_timeout(CONNECT_TIMEOUT)
        .build()
        .map_err(|e| format!("Failed to build HTTP client: {}", e))?;
    // If two threads race here, only one wins — cheap.
    let _ = SHARED.set(client.clone());
    Ok(SHARED.get().cloned().unwrap_or(client))
}

/// Most tokens a cloud model may spend on one reply. The answers are short,
/// but a reasoning model's thinking counts too, and running out mid-thought
/// returns nothing while still costing the tokens.
const CLOUD_REPLY_TOKENS: u32 = 8192;

pub(crate) fn reply_tokens(provider: &str, model: &str) -> u32 {
    crate::model_catalog::reply_tokens(provider, model, CLOUD_REPLY_TOKENS)
}

/// Longest a cloud model may take to answer. Replies aren't streamed, and a
/// reasoning model that uses the whole [`CLOUD_REPLY_TOKENS`] needs minutes.
pub(crate) const CLOUD_TIMEOUT: Duration = Duration::from_secs(180);

/// Being offline shows long before that.
pub(crate) const CONNECT_TIMEOUT: Duration = Duration::from_secs(15);

/// Why a request to a cloud provider failed. Not getting a connection in time
/// counts as a timeout too, so that is asked first.
pub(crate) fn cloud_send_error(api: &str, provider: &str, e: &reqwest::Error) -> String {
    if e.is_connect() {
        format!("{api} can't reach {provider}. Check your internet connection.")
    } else if e.is_timeout() {
        let seconds = CLOUD_TIMEOUT.as_secs();
        format!("{api} timeout after {seconds}s for provider '{provider}'")
    } else {
        format!("{api} request failed for {provider}: {e}")
    }
}

/// Handle API response: check status and extract body text.
async fn handle_api_response(
    response: reqwest::Response,
    provider: &str,
) -> Result<String, String> {
    let status = response.status();
    if !status.is_success() {
        let body = response
            .text()
            .await
            .unwrap_or_else(|_| "<failed to read body>".to_string());
        let truncated = truncate_with_ellipsis(&body, 1024, "...");
        let msg = format!(
            "LLM API error: {} from {} - {}",
            status, provider, truncated
        );
        error!("{}", msg);
        return Err(msg);
    }
    response
        .text()
        .await
        .map_err(|e| format!("Failed to read API response body from {}: {}", provider, e))
}

/// Call the Anthropic Claude API with JSON output.
/// Uses prompt-based schema guidance instead of strict json_schema mode,
/// because Anthropic limits union-typed parameters to 16 (we have 33 nullable fields).
async fn call_claude(
    api_key: &str,
    model: &str,
    prompt: &str,
    _schema: &serde_json::Value,
) -> Result<String, String> {
    let client = build_api_client()?;

    let body = serde_json::json!({
        "model": model,
        "max_tokens": reply_tokens("claude", model),
        "system": "You are a filament specification extraction assistant. Always respond with valid JSON only, no markdown formatting or code blocks.",
        "messages": [
            {"role": "user", "content": prompt}
        ]
    });

    let response = client
        .post("https://api.anthropic.com/v1/messages")
        .header("x-api-key", api_key)
        .header("anthropic-version", "2023-06-01")
        .header("content-type", "application/json")
        .timeout(CLOUD_TIMEOUT)
        .json(&body)
        .send()
        .await
        .map_err(|e| {
            let msg = cloud_send_error("LLM API", "claude", &e);
            error!("{}", msg);
            msg
        })?;

    let body_text = handle_api_response(response, "claude").await?;

    // Parse Anthropic response format: { "content": [{"type": "text", "text": "..."}] }
    let resp_json: serde_json::Value = serde_json::from_str(&body_text).map_err(|e| {
        let msg = format!("Failed to parse Claude API response wrapper: {}", e);
        error!("{}", msg);
        msg
    })?;

    claude_reply_text(&resp_json).inspect_err(|msg| error!("{}", msg))
}

/// The answer in a Claude Messages API reply: its first text block. Current
/// models think before they answer unless told otherwise, so `content` often
/// starts with a `thinking` block.
pub(crate) fn claude_reply_text(reply: &serde_json::Value) -> Result<String, String> {
    let text = reply["content"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|block| block["type"] == "text")
        .filter_map(|block| block["text"].as_str())
        .find(|text| !text.trim().is_empty());
    let stop = reply["stop_reason"].as_str();
    finished_answer(
        text,
        stop == Some("max_tokens"),
        stop == Some("refusal"),
        "Claude",
    )
}

/// The answer in an OpenAI-style chat reply, which Kimi, OpenRouter and local
/// servers send too.
pub(crate) fn chat_reply_text(reply: &serde_json::Value, who: &str) -> Result<String, String> {
    let choice = &reply["choices"][0];
    let message = &choice["message"];
    let stop = choice["finish_reason"].as_str();
    finished_answer(
        message["content"].as_str(),
        stop == Some("length"),
        stop == Some("content_filter") || message["refusal"].is_string(),
        who,
    )
}

/// `text`, or why there is none. An answer that was cut off counts only if
/// its JSON is complete: otherwise the reason says more than a parse error.
fn finished_answer(
    text: Option<&str>,
    cut_off: bool,
    declined: bool,
    who: &str,
) -> Result<String, String> {
    if declined {
        return Err(format!("{who} declined to answer this request."));
    }
    let whole = |text: &str| {
        serde_json::from_str::<serde::de::IgnoredAny>(&strip_markdown_json(text)).is_ok()
    };
    match text.filter(|text| !text.trim().is_empty()) {
        Some(text) if !cut_off || whole(text) => Ok(text.to_string()),
        _ if cut_off => Err(format!(
            "{who} used up its reply limit before finishing. Try again."
        )),
        _ => Err(format!("{who} sent a reply without an answer. Try again.")),
    }
}

/// Call the OpenAI API with structured output (json_schema response_format).
async fn call_openai(
    api_key: &str,
    model: &str,
    prompt: &str,
    schema: &serde_json::Value,
) -> Result<String, String> {
    let client = build_api_client()?;

    let body = serde_json::json!({
        "model": model,
        "max_completion_tokens": reply_tokens("openai", model),
        "messages": [
            {"role": "user", "content": prompt}
        ],
        "response_format": {
            "type": "json_schema",
            "json_schema": {
                "name": "filament_specs",
                "strict": true,
                "schema": schema
            }
        }
    });

    let response = client
        .post("https://api.openai.com/v1/chat/completions")
        .header("Authorization", format!("Bearer {}", api_key))
        .header("content-type", "application/json")
        .timeout(CLOUD_TIMEOUT)
        .json(&body)
        .send()
        .await
        .map_err(|e| {
            let msg = cloud_send_error("LLM API", "openai", &e);
            error!("{}", msg);
            msg
        })?;

    let body_text = handle_api_response(response, "openai").await?;

    // Parse OpenAI response format: { "choices": [{"message": {"content": "..."}}] }
    let resp_json: serde_json::Value = serde_json::from_str(&body_text).map_err(|e| {
        let msg = format!("Failed to parse OpenAI API response wrapper: {}", e);
        error!("{}", msg);
        msg
    })?;

    chat_reply_text(&resp_json, "OpenAI").inspect_err(|msg| error!("{}", msg))
}

/// Call the Kimi (Moonshot) API.
/// Uses standard JSON mode with prompt-based enforcement since
/// Kimi structured output support is unverified.
async fn call_kimi(api_key: &str, model: &str, prompt: &str) -> Result<String, String> {
    let client = build_api_client()?;

    let body = serde_json::json!({
        "model": model,
        "max_tokens": reply_tokens("kimi", model),
        "messages": [
            {"role": "user", "content": prompt}
        ],
        "response_format": {
            "type": "json_object"
        }
    });

    let response = client
        .post("https://api.moonshot.cn/v1/chat/completions")
        .header("Authorization", format!("Bearer {}", api_key))
        .header("content-type", "application/json")
        .timeout(CLOUD_TIMEOUT)
        .json(&body)
        .send()
        .await
        .map_err(|e| {
            let msg = cloud_send_error("LLM API", "kimi", &e);
            error!("{}", msg);
            msg
        })?;

    let body_text = handle_api_response(response, "kimi").await?;

    // Parse Kimi response format (same as OpenAI): { "choices": [{"message": {"content": "..."}}] }
    let resp_json: serde_json::Value = serde_json::from_str(&body_text).map_err(|e| {
        let msg = format!("Failed to parse Kimi API response wrapper: {}", e);
        error!("{}", msg);
        msg
    })?;

    chat_reply_text(&resp_json, "Kimi").inspect_err(|msg| error!("{}", msg))
}

/// Call the OpenRouter API with JSON output.
/// Uses json_object mode instead of strict json_schema, because when routing
/// to Anthropic models, the strict schema fails with 33+ nullable parameters.
async fn call_openrouter(
    api_key: &str,
    model: &str,
    prompt: &str,
    _schema: &serde_json::Value,
) -> Result<String, String> {
    let client = build_api_client()?;

    let body = serde_json::json!({
        "model": model,
        "max_tokens": reply_tokens("openrouter", model),
        "messages": [
            {"role": "system", "content": "You are a filament specification extraction assistant. Always respond with valid JSON only, no markdown formatting or code blocks."},
            {"role": "user", "content": prompt}
        ],
        "response_format": {
            "type": "json_object"
        }
    });

    let response = client
        .post("https://openrouter.ai/api/v1/chat/completions")
        .header("Authorization", format!("Bearer {}", api_key))
        .header("content-type", "application/json")
        .timeout(CLOUD_TIMEOUT)
        .json(&body)
        .send()
        .await
        .map_err(|e| {
            let msg = cloud_send_error("LLM API", "openrouter", &e);
            error!("{}", msg);
            msg
        })?;

    let body_text = handle_api_response(response, "openrouter").await?;

    // Parse OpenRouter response (same as OpenAI format)
    let resp_json: serde_json::Value = serde_json::from_str(&body_text).map_err(|e| {
        let msg = format!("Failed to parse OpenRouter API response wrapper: {}", e);
        error!("{}", msg);
        msg
    })?;

    chat_reply_text(&resp_json, "OpenRouter").inspect_err(|msg| error!("{}", msg))
}

/// Call a local OpenAI-compatible server (LM Studio, Ollama, etc.).
/// Tries json_object mode first, falls back to no response_format if unsupported.
/// The `api_key` argument contains the local server base URL (e.g. "http://localhost:1234").
async fn call_local(api_key: &str, model: &str, prompt: &str) -> Result<String, String> {
    let base_url = if api_key.is_empty() {
        "http://localhost:1234"
    } else {
        api_key
    };
    let url = format!("{}/v1/chat/completions", base_url.trim_end_matches('/'));

    let client = build_api_client()?;

    // Try with json_object response_format first
    let body_with_format = serde_json::json!({
        "model": model,
        "max_tokens": 2048,
        "messages": [
            {"role": "system", "content": "You are a filament specification extraction assistant. Always respond with valid JSON only, no markdown formatting or code blocks."},
            {"role": "user", "content": prompt}
        ],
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
            let msg = if e.is_connect() {
                format!(
                    "Cannot connect to local server at {}. Is your local model server running?",
                    base_url
                )
            } else if e.is_timeout() {
                "LLM API timeout after 60s for local server".to_string()
            } else {
                format!("LLM API request failed for local server: {}", e)
            };
            error!("{}", msg);
            msg
        })?;

    // If we get a 400 error about response_format, retry without it
    let body_text = if response.status() == reqwest::StatusCode::BAD_REQUEST {
        let error_body = response.text().await.unwrap_or_default();
        if error_body.contains("response_format")
            || error_body.contains("json_schema")
            || error_body.contains("json_object")
        {
            info!("Local server does not support response_format, retrying without it");
            let body_without_format = serde_json::json!({
                "model": model,
                "max_tokens": 2048,
                "messages": [
                    {"role": "system", "content": "You are a filament specification extraction assistant. You MUST respond with valid JSON only. No markdown, no code blocks, no explanation - just the raw JSON object."},
                    {"role": "user", "content": prompt}
                ]
            });

            let retry_response = client
                .post(&url)
                .header("content-type", "application/json")
                .json(&body_without_format)
                .send()
                .await
                .map_err(|e| {
                    let msg = format!("LLM API retry request failed for local server: {}", e);
                    error!("{}", msg);
                    msg
                })?;

            handle_api_response(retry_response, "local").await?
        } else {
            // Not a response_format error, return the original error
            let msg = format!("LLM API error: 400 Bad Request from local - {}", error_body);
            error!("{}", msg);
            return Err(msg);
        }
    } else {
        handle_api_response(response, "local").await?
    };

    // Parse response (OpenAI-compatible format)
    let resp_json: serde_json::Value = serde_json::from_str(&body_text).map_err(|e| {
        let msg = format!("Failed to parse local server response: {}", e);
        error!("{}", msg);
        msg
    })?;

    chat_reply_text(&resp_json, "The local server").inspect_err(|msg| error!("{}", msg))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_map_response_to_specs_full() {
        let json = serde_json::json!({
            "serial": "Pro",
            "brand": "Polymaker",
            "material": "PLA",
            "nozzle_temp_min": 190,
            "nozzle_temp_max": 220,
            "bed_temp_min": 25,
            "bed_temp_max": 60,
            "nozzle_temperature": 210,
            "nozzle_temperature_initial_layer": 215,
            "hot_plate_temp": 55,
            "hot_plate_temp_initial_layer": 55,
            "cool_plate_temp": 50,
            "cool_plate_temp_initial_layer": 50,
            "eng_plate_temp": 55,
            "eng_plate_temp_initial_layer": 55,
            "textured_plate_temp": 55,
            "textured_plate_temp_initial_layer": 55,
            "max_volumetric_speed": 21.0,
            "filament_flow_ratio": 0.98,
            "pressure_advance": 0.04,
            "fan_min_speed": 100,
            "fan_max_speed": 100,
            "overhang_fan_speed": 100,
            "close_fan_the_first_x_layers": 1,
            "additional_cooling_fan_speed": 80,
            "fan_speed_percent": 100,
            "slow_down_layer_time": 8,
            "slow_down_min_speed": 20,
            "max_speed_mm_s": 200,
            "retraction_distance_mm": 0.8,
            "retraction_speed_mm_s": 30,
            "deretraction_speed_mm_s": 30,
            "bridge_speed": 25,
            "density_g_cm3": 1.24,
            "temperature_vitrification": 55,
            "filament_cost": 24.99,
            "confidence": 0.85
        });

        let specs = map_response_to_specs(&json, "Polymaker PLA Pro").unwrap();
        assert_eq!(specs.serial, "Pro");
        assert_eq!(specs.brand, "Polymaker");
        assert_eq!(specs.material, "PLA");
        assert_eq!(specs.nozzle_temp_min, Some(190));
        assert_eq!(specs.nozzle_temp_max, Some(220));
        assert_eq!(specs.bed_temp_min, Some(25));
        assert_eq!(specs.bed_temp_max, Some(60));
        assert_eq!(specs.nozzle_temperature, Some(210));
        assert_eq!(specs.nozzle_temperature_initial_layer, Some(215));
        assert_eq!(specs.hot_plate_temp, Some(55));
        assert_eq!(specs.hot_plate_temp_initial_layer, Some(55));
        assert_eq!(specs.cool_plate_temp, Some(50));
        assert_eq!(specs.cool_plate_temp_initial_layer, Some(50));
        assert_eq!(specs.eng_plate_temp, Some(55));
        assert_eq!(specs.eng_plate_temp_initial_layer, Some(55));
        assert_eq!(specs.textured_plate_temp, Some(55));
        assert_eq!(specs.textured_plate_temp_initial_layer, Some(55));
        assert_eq!(specs.max_volumetric_speed, Some(21.0));
        assert_eq!(specs.filament_flow_ratio, Some(0.98));
        assert_eq!(specs.pressure_advance, Some(0.04));
        assert_eq!(specs.fan_min_speed, Some(100));
        assert_eq!(specs.fan_max_speed, Some(100));
        assert_eq!(specs.overhang_fan_speed, Some(100));
        assert_eq!(specs.close_fan_the_first_x_layers, Some(1));
        assert_eq!(specs.additional_cooling_fan_speed, Some(80));
        assert_eq!(specs.fan_speed_percent, Some(100));
        assert_eq!(specs.slow_down_layer_time, Some(8));
        assert_eq!(specs.slow_down_min_speed, Some(20));
        assert_eq!(specs.max_speed_mm_s, Some(200));
        assert_eq!(specs.retraction_distance_mm, Some(0.8));
        assert_eq!(specs.retraction_speed_mm_s, Some(30));
        assert_eq!(specs.deretraction_speed_mm_s, Some(30));
        assert_eq!(specs.bridge_speed, Some(25));
        assert_eq!(specs.density_g_cm3, Some(1.24));
        assert_eq!(specs.temperature_vitrification, Some(55));
        assert_eq!(specs.filament_cost, Some(24.99));
        assert_eq!(specs.extraction_confidence, 0.85);
        assert_eq!(specs.source_url, "");
        assert_eq!(specs.diameter_mm, None);
    }

    #[test]
    fn test_map_response_to_specs_with_nulls() {
        let json = serde_json::json!({
            "serial": "",
            "brand": "TestBrand",
            "material": "PLA",
            "nozzle_temp_min": null,
            "nozzle_temp_max": 210,
            "bed_temp_min": null,
            "bed_temp_max": null,
            "nozzle_temperature": null,
            "nozzle_temperature_initial_layer": null,
            "hot_plate_temp": null,
            "hot_plate_temp_initial_layer": null,
            "cool_plate_temp": null,
            "cool_plate_temp_initial_layer": null,
            "eng_plate_temp": null,
            "eng_plate_temp_initial_layer": null,
            "textured_plate_temp": null,
            "textured_plate_temp_initial_layer": null,
            "max_volumetric_speed": null,
            "filament_flow_ratio": null,
            "pressure_advance": null,
            "fan_min_speed": null,
            "fan_max_speed": null,
            "overhang_fan_speed": null,
            "close_fan_the_first_x_layers": null,
            "additional_cooling_fan_speed": null,
            "fan_speed_percent": null,
            "slow_down_layer_time": null,
            "slow_down_min_speed": null,
            "max_speed_mm_s": null,
            "retraction_distance_mm": null,
            "retraction_speed_mm_s": null,
            "deretraction_speed_mm_s": null,
            "bridge_speed": null,
            "density_g_cm3": null,
            "temperature_vitrification": null,
            "filament_cost": null,
            "confidence": 0.3
        });

        let specs = map_response_to_specs(&json, "Test PLA").unwrap();
        assert_eq!(specs.nozzle_temp_min, None);
        assert_eq!(specs.nozzle_temp_max, Some(210));
        assert_eq!(specs.bed_temp_min, None);
        assert_eq!(specs.nozzle_temperature, None);
        assert_eq!(specs.hot_plate_temp, None);
        assert_eq!(specs.max_volumetric_speed, None);
        assert_eq!(specs.fan_min_speed, None);
        assert_eq!(specs.bridge_speed, None);
        assert_eq!(specs.temperature_vitrification, None);
        assert_eq!(specs.filament_cost, None);
        assert_eq!(specs.extraction_confidence, 0.3);
    }

    #[test]
    fn test_map_response_to_specs_missing_brand() {
        let json = serde_json::json!({
            "serial": "",
            "material": "PLA",
            "confidence": 0.5
        });

        let result = map_response_to_specs(&json, "Test PLA");
        assert!(result.is_err());
        assert!(result.unwrap_err().contains("brand"));
    }

    #[test]
    fn test_map_response_to_specs_missing_material() {
        let json = serde_json::json!({
            "serial": "",
            "brand": "TestBrand",
            "confidence": 0.5
        });

        let result = map_response_to_specs(&json, "Test PLA");
        assert!(result.is_err());
        assert!(result.unwrap_err().contains("material"));
    }

    #[tokio::test]
    async fn test_extract_specs_unsupported_provider() {
        let result = extract_specs("some text", "PLA", "invalid_provider", "model", "key").await;
        assert!(result.is_err());
        let err = result.unwrap_err();
        assert!(
            err.contains("Unsupported AI provider"),
            "Expected unsupported provider error, got: {}",
            err
        );
        assert!(err.contains("invalid_provider"));
    }

    #[tokio::test]
    async fn complete_json_names_an_unsupported_provider() {
        let err = complete_json("p", &serde_json::json!({}), "nope", "m", "k")
            .await
            .unwrap_err();
        assert!(err.contains("Unsupported AI provider"), "{err}");
        assert!(err.contains("nope"), "{err}");
    }

    #[test]
    fn the_claude_answer_is_found_behind_a_thinking_block() {
        let reply = serde_json::json!({
            "stop_reason": "end_turn",
            "content": [
                {"type": "thinking", "thinking": "", "signature": "x"},
                {"type": "text", "text": "{\"a\":1}"}
            ]
        });
        assert_eq!(claude_reply_text(&reply).unwrap(), "{\"a\":1}");
        let plain = serde_json::json!({"content": [{"type": "text", "text": "hi"}]});
        assert_eq!(claude_reply_text(&plain).unwrap(), "hi");
    }

    #[test]
    fn a_claude_reply_without_an_answer_says_why() {
        let reply = |stop: &str| {
            serde_json::json!({
                "stop_reason": stop,
                "content": [{"type": "thinking", "thinking": ""}]
            })
        };
        let why = |stop: &str| claude_reply_text(&reply(stop)).unwrap_err();
        assert!(why("max_tokens").contains("reply limit"));
        assert!(why("refusal").contains("declined"));
        assert!(why("end_turn").contains("without an answer"));
        assert!(claude_reply_text(&serde_json::json!({})).is_err());
        let cut_off = serde_json::json!({
            "stop_reason": "max_tokens",
            "content": [{"type": "text", "text": "{\"nozzle_temp"}]
        });
        assert!(claude_reply_text(&cut_off)
            .unwrap_err()
            .contains("reply limit"));
    }

    /// A connection that can't be made in time is also a timeout, but not one
    /// of the length the timeout message names.
    #[tokio::test]
    async fn no_connection_is_not_called_a_slow_answer() {
        // Takes connections and never says anything: over HTTPS the
        // connection isn't complete, over HTTP only the answer is missing.
        let silent = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = silent.local_addr().unwrap();
        let build = || reqwest::Client::builder().no_proxy();

        let hasty = build().connect_timeout(Duration::from_millis(50));
        let late = hasty.build().unwrap().get(format!("https://{addr}/"));
        let late = late.send().await.unwrap_err();
        assert!(late.is_connect() && late.is_timeout(), "{late:?}");
        let late = cloud_send_error("LLM API", "kimi", &late);
        assert!(late.contains("can't reach kimi"), "{late}");

        let slow = build().build().unwrap().get(format!("http://{addr}/"));
        let slow = slow.timeout(Duration::from_millis(50)).send();
        let slow = cloud_send_error("LLM API", "kimi", &slow.await.unwrap_err());
        assert!(slow.contains("timeout after 180s"), "{slow}");
    }

    #[test]
    fn a_chat_reply_without_an_answer_says_why() {
        let read = |stop: &str, content: serde_json::Value| {
            let reply = serde_json::json!({
                "choices": [{"finish_reason": stop, "message": {"content": content}}]
            });
            chat_reply_text(&reply, "Kimi")
        };
        assert_eq!(read("stop", "{}".into()).unwrap(), "{}");
        assert!(read("length", "".into())
            .unwrap_err()
            .contains("reply limit"));
        assert!(read("length", "{\"a\":".into())
            .unwrap_err()
            .contains("reply limit"));
        // Padding after a complete answer is no reason to lose it.
        assert!(read("length", "{\"a\":1}  \n \n".into()).is_ok());
        assert!(read("content_filter", "".into())
            .unwrap_err()
            .contains("declined"));
        assert!(read("stop", serde_json::Value::Null)
            .unwrap_err()
            .contains("without an answer"));
        assert!(chat_reply_text(&serde_json::json!({}), "Kimi").is_err());
    }

    #[test]
    fn json_replies_may_be_fenced() {
        assert_eq!(
            parse_json_response("```json\n{\"a\": 1}\n```").unwrap(),
            serde_json::json!({"a": 1})
        );
        assert_eq!(
            parse_json_response(" {\"a\": 2} ").unwrap(),
            serde_json::json!({"a": 2})
        );
    }

    #[test]
    fn a_malformed_reply_is_an_error() {
        let err = parse_json_response("{\"needs\": [").unwrap_err();
        assert!(
            err.starts_with("Failed to parse LLM response as JSON"),
            "{err}"
        );
    }

    #[test]
    fn test_build_api_client_succeeds() {
        let client = build_api_client();
        assert!(client.is_ok());
    }

    #[test]
    fn test_map_response_uses_filament_name_as_fallback() {
        let json = serde_json::json!({
            "brand": "TestBrand",
            "material": "PLA",
            "confidence": 0.5
        });

        // No "serial" key — fallback derives serial from filament_name by stripping brand+material
        let specs = map_response_to_specs(&json, "TestBrand PLA High Flow").unwrap();
        assert_eq!(specs.serial, "High Flow");
    }

    #[test]
    fn test_map_response_uses_basic_fallback_when_no_serial() {
        let json = serde_json::json!({
            "brand": "TestBrand",
            "material": "PLA",
            "confidence": 0.5
        });

        // No serial key and filament_name has no serial portion → defaults to "Basic"
        let specs = map_response_to_specs(&json, "TestBrand PLA").unwrap();
        assert_eq!(specs.serial, "Basic");
    }

    // === Per-nozzle tuning ===

    /// Specs as they arrive from the scraper: quoted for a 0.4 mm nozzle.
    fn pla_specs() -> FilamentSpecs {
        FilamentSpecs {
            brand: "TestBrand".to_string(),
            material: "PLA".to_string(),
            serial: "Basic".to_string(),
            max_volumetric_speed: Some(21.0),
            nozzle_temperature: Some(210),
            pressure_advance: Some(0.02),
            fan_max_speed: Some(100),
            retraction_distance_mm: Some(0.8),
            ..Default::default()
        }
    }

    #[test]
    fn tuning_applies_only_non_null_fields() {
        let specs = pla_specs();
        let json = serde_json::json!({
            "max_volumetric_speed": 2.0,
            "pressure_advance": 0.045,
            "nozzle_temperature": null,
            "fan_max_speed": null,
            "notes": ["Flow limited by melt pressure on a 0.2mm nozzle."],
            "confidence": 0.8
        });

        let tuning = apply_nozzle_tuning(&specs, 0.2, &json);

        assert_eq!(tuning.specs.max_volumetric_speed, Some(2.0));
        assert_eq!(tuning.specs.pressure_advance, Some(0.045));
        // Null fields keep their original values.
        assert_eq!(tuning.specs.nozzle_temperature, Some(210));
        assert_eq!(tuning.specs.fan_max_speed, Some(100));
        assert_eq!(tuning.changes.len(), 2);
        assert_eq!(tuning.notes.len(), 1);
    }

    #[test]
    fn tuning_ignores_values_identical_to_current() {
        let specs = pla_specs();
        let json = serde_json::json!({
            "max_volumetric_speed": 21.0,
            "nozzle_temperature": 210,
            "notes": [],
            "confidence": 0.5
        });

        let tuning = apply_nozzle_tuning(&specs, 0.4, &json);
        assert!(tuning.changes.is_empty());
    }

    #[test]
    fn tuning_clamps_ai_values_into_safe_ranges() {
        let specs = pla_specs();
        let json = serde_json::json!({
            // Wildly unsafe for PLA and far above what a 0.2mm nozzle can do.
            "max_volumetric_speed": 40.0,
            "nozzle_temperature": 400,
            "fan_max_speed": 250,
            "notes": [],
            "confidence": 0.4
        });

        let tuning = apply_nozzle_tuning(&specs, 0.2, &json);
        assert_eq!(tuning.specs.max_volumetric_speed, Some(2.0));
        assert_eq!(tuning.specs.nozzle_temperature, Some(235)); // PLA constraint max
        assert_eq!(tuning.specs.fan_max_speed, Some(100));
    }

    #[test]
    fn flow_cap_is_enforced_when_ai_proposes_nothing() {
        let specs = pla_specs();
        let json = serde_json::json!({ "notes": [], "confidence": 0.0 });

        let mut tuning = apply_nozzle_tuning(&specs, 0.2, &json);
        assert!(tuning.changes.is_empty());

        enforce_flow_cap(&mut tuning);

        assert_eq!(tuning.specs.max_volumetric_speed, Some(2.0));
        assert_eq!(tuning.changes.len(), 1);
        assert_eq!(tuning.changes[0].field, "max_volumetric_speed");
        assert_eq!(tuning.changes[0].from, "21");
        assert_eq!(tuning.changes[0].to, "2");
        assert_eq!(tuning.changes[0].source, "limit");
        assert_eq!(tuning.notes.len(), 1);
    }

    #[test]
    fn flow_cap_leaves_reasonable_values_alone() {
        let specs = pla_specs();
        let json = serde_json::json!({ "notes": [], "confidence": 0.0 });

        let mut tuning = apply_nozzle_tuning(&specs, 0.4, &json);
        enforce_flow_cap(&mut tuning);

        assert_eq!(tuning.specs.max_volumetric_speed, Some(21.0));
        assert!(tuning.changes.is_empty());
        assert!(tuning.notes.is_empty());
    }

    #[test]
    fn tuning_reports_the_cap_for_the_target_nozzle() {
        let specs = pla_specs();
        let json = serde_json::json!({ "notes": [], "confidence": 0.0 });
        assert_eq!(apply_nozzle_tuning(&specs, 0.2, &json).flow_cap, 2.0);
        assert_eq!(apply_nozzle_tuning(&specs, 0.2, &json).nozzle_diameter, 0.2);
    }
}
