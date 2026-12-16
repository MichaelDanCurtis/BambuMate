//! Tauri commands for AI print analysis.
//!
//! Provides the analyze_print command that:
//! 1. Loads the current profile for context
//! 2. Calls the vision API for defect detection
//! 3. Runs defects through the rule engine for recommendations
//!
//! Also provides apply_recommendations for applying changes to profiles.

use std::collections::HashMap;
use std::path::Path;

use base64::Engine;
use keyring::Entry;
use serde::{Deserialize, Serialize};
use tauri::Manager;
use tauri_plugin_store::StoreExt;
use tracing::{info, warn};

use crate::analyzer::{analyze_image, DefectReport};
use crate::history::{AppliedChange, RefinementHistory, SessionDetail};
use crate::mapper::{default_rules, Conflict, RuleEngine};
use crate::profile::generator::{decimal, with_first_value};
use crate::profile::inheritance::resolve_with_includes;
use crate::profile::{BambuPaths, FilamentProfile, ProfileRegistry};
use crate::scraper::types::MaterialType;

/// Request payload for print analysis.
#[derive(Debug, Deserialize)]
pub struct AnalyzeRequest {
    /// Base64-encoded image data (from frontend FileReader)
    pub image_base64: String,
    /// Path to the profile to use for context (optional)
    pub profile_path: Option<String>,
    /// Material type override (if not using profile)
    pub material_type: Option<String>,
    /// The journal entry the photo came from (Analyze opened from
    /// Printer → Journal); the new session is linked to it.
    #[serde(default)]
    pub journal_id: Option<i64>,
}

/// Request payload for applying recommendations.
#[derive(Debug, Deserialize)]
pub struct ApplyRequest {
    /// Path to the profile to modify
    pub profile_path: String,
    /// Session ID from analyze_print response
    pub session_id: i64,
    /// Parameters to apply (user can deselect some)
    pub selected_parameters: Vec<String>,
}

/// Result of applying recommendations.
#[derive(Debug, Serialize)]
pub struct ApplyResult {
    /// Path to the backup created before modification
    pub backup_path: String,
    /// Changes that were applied
    pub changes_applied: Vec<AppliedChange>,
    /// Path to the modified profile
    pub profile_path: String,
}

/// Full analysis response including defects, recommendations, and conflicts.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AnalyzeResponse {
    /// AI-detected defects with severity and confidence
    pub defect_report: DefectReport,
    /// Parameter recommendations from rule engine
    pub recommendations: Vec<RecommendationDisplay>,
    /// Detected conflicts between recommendations
    pub conflicts: Vec<Conflict>,
    /// Current profile values used for analysis
    pub current_values: HashMap<String, f32>,
    /// Material type used for safe-range enforcement
    pub material_type: String,
    /// Session ID for apply flow (None if history recording failed)
    #[serde(skip_serializing_if = "Option::is_none")]
    pub session_id: Option<i64>,
}

/// Recommendation with display-friendly formatting.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RecommendationDisplay {
    /// Which defect triggered this
    pub defect: String,
    /// Parameter name (Bambu Studio)
    pub parameter: String,
    /// Display label for the parameter
    pub parameter_label: String,
    /// Current value
    pub current_value: f32,
    /// Recommended new value
    pub recommended_value: f32,
    /// Formatted change string (e.g., "215 -> 210")
    pub change_display: String,
    /// Unit for the parameter
    pub unit: String,
    /// Priority (1 = most important)
    pub priority: u8,
    /// Why this change helps
    pub rationale: String,
    /// Was this clamped to safe range?
    pub was_clamped: bool,
}

/// Analyze a print photo for defects and generate recommendations.
///
/// # Arguments
/// * `app` - Tauri app handle for accessing preferences
/// * `request` - Analysis request with image and optional profile
///
/// # Returns
/// Complete analysis with defects, recommendations, and conflicts.
#[tauri::command]
pub async fn analyze_print(
    app: tauri::AppHandle,
    request: AnalyzeRequest,
) -> Result<AnalyzeResponse, String> {
    info!("Starting print analysis");

    // Defense in depth: refuse to run when the currently configured model
    // does not support vision. The UI already hides analysis features, but
    // background jobs (e.g. STL watcher) or direct command invocations must
    // also fail cleanly rather than sending garbage to a text-only endpoint.
    let caps = crate::commands::models::get_ai_capabilities(app.clone()).await;
    if !caps.vision {
        let reason = caps
            .vision_reason
            .unwrap_or_else(|| "Vision is not available on the selected model.".to_string());
        return Err(reason);
    }

    // Decode base64 image
    let image_bytes = base64::engine::general_purpose::STANDARD
        .decode(&request.image_base64)
        .map_err(|e| format!("Invalid base64 image data: {}", e))?;

    // Get AI provider settings
    let (provider, model, api_key) = get_ai_settings(&app)?;

    // Load profile for current values (or use defaults)
    let (current_values, material_type) = if let Some(ref profile_path) = request.profile_path {
        let path = profile_path.clone();
        tokio::task::spawn_blocking(move || load_profile_context(&path))
            .await
            .map_err(|e| format!("preset join error: {}", e))??
    } else {
        let material = request
            .material_type
            .clone()
            .unwrap_or_else(|| "PLA".to_string());
        (default_profile_values(), material)
    };

    // Call vision API
    let defect_report = analyze_image(
        &image_bytes,
        &current_values,
        &material_type,
        &provider,
        &model,
        &api_key,
    )
    .await?;

    // Run through rule engine for recommendations
    let material = MaterialType::from_str(&material_type);
    let engine = RuleEngine::new(default_rules());
    let evaluation = engine.evaluate(&defect_report.defects, &current_values, &material);

    // Format recommendations for display
    let recommendations = format_recommendations(&evaluation, &current_values);

    info!(
        "Analysis complete: {} defects, {} recommendations, {} conflicts",
        defect_report.defects.len(),
        recommendations.len(),
        evaluation.conflicts.len()
    );

    // Record analysis session in history (blocking rusqlite off the async runtime)
    let data_dir = app
        .path()
        .app_data_dir()
        .map_err(|e| format!("Failed to get data dir: {}", e))?;
    let db_path = data_dir.join("refinement_history.db");

    // Build response JSON for storage (without session_id to avoid recursion)
    let analysis_for_storage = serde_json::json!({
        "defect_report": defect_report,
        "recommendations": recommendations,
        "conflicts": evaluation.conflicts,
        "current_values": current_values,
        "material_type": material_type,
    });
    let analysis_json = serde_json::to_string(&analysis_for_storage).unwrap_or_default();

    let profile_for_history = request
        .profile_path
        .clone()
        .unwrap_or_else(|| "no_profile".to_string());

    let session_id: Option<i64> = tokio::task::spawn_blocking(move || -> Option<i64> {
        let history = match RefinementHistory::new(&db_path) {
            Ok(h) => h,
            Err(e) => {
                warn!("Failed to open history: {}", e);
                return None;
            }
        };
        // The photo isn't stored: nothing reads it back, and each one added
        // megabytes to the database.
        match history.record_analysis(&profile_for_history, None, &analysis_json) {
            Ok(id) => {
                info!("Recorded analysis session {}", id);
                Some(id)
            }
            Err(e) => {
                warn!("Failed to record analysis history: {}", e);
                None
            }
        }
    })
    .await
    .unwrap_or(None);

    // The analysis has succeeded; a journal entry that is gone, or any
    // other trouble linking, is logged and never fails it.
    if let (Some(journal_id), Some(session)) = (request.journal_id, session_id) {
        crate::commands::journal::link_analysis(&app, journal_id, session).await;
    }

    Ok(AnalyzeResponse {
        defect_report,
        recommendations,
        conflicts: evaluation.conflicts,
        current_values,
        material_type,
        session_id,
    })
}

/// Apply selected recommendations to a profile.
///
/// Creates a backup before modification, applies the selected parameter changes,
/// and records the application in the refinement history.
#[tauri::command]
pub async fn apply_recommendations(
    app: tauri::AppHandle,
    request: ApplyRequest,
) -> Result<ApplyResult, String> {
    info!(
        "Applying recommendations from session {} to {}",
        request.session_id, request.profile_path
    );

    // 1. Get history store to retrieve analysis results (off the async runtime)
    let data_dir = app
        .path()
        .app_data_dir()
        .map_err(|e| format!("Failed to get data dir: {}", e))?;
    let db_path = data_dir.join("refinement_history.db");
    let session_id_val = request.session_id;
    let db_path_read = db_path.clone();
    let session = tokio::task::spawn_blocking(move || -> Result<SessionDetail, String> {
        let history = RefinementHistory::new(&db_path_read)
            .map_err(|e| format!("Failed to open history: {}", e))?;
        history.get_session(session_id_val)
    })
    .await
    .map_err(|e| format!("history join error: {}", e))??;
    let analysis: AnalyzeResponse = serde_json::from_str(&session.analysis_json)
        .map_err(|e| format!("Failed to parse analysis: {}", e))?;

    // 3. Create backup BEFORE any modification
    let profile_path = Path::new(&request.profile_path);
    let backup_path = crate::profile::writer::backup_profile(profile_path)
        .map_err(|e| format!("Failed to create backup: {}", e))?;

    // 4. Load current profile
    let path = profile_path.to_path_buf();
    let (mut modified, read) = tokio::task::spawn_blocking(move || {
        load_as_read(&path).map_err(|e| format!("Failed to read profile: {}", e))
    })
    .await
    .map_err(|e| format!("preset join error: {}", e))??;

    // 5. Apply selected recommendations
    let changes = apply_selected(
        &mut modified,
        &read,
        &analysis.recommendations,
        &request.selected_parameters,
    )?;

    // 6. Write modified profile atomically and mark it for upload
    let outcome = crate::profile::sync::write_profile_edit(&modified, profile_path)
        .map_err(|e| format!("Failed to write profile: {}", e))?;
    // Best effort: records the preset if the edit left it new to Bambu Studio.
    crate::history::ledger::note_new_preset_write_at(&db_path, &outcome, profile_path);

    // 7. Record apply in history (blocking rusqlite off the async runtime)
    let backup_path_string = backup_path.to_string_lossy().to_string();
    let changes_clone = changes.clone();
    let backup_path_history = backup_path_string.clone();
    tokio::task::spawn_blocking(move || -> Result<(), String> {
        let history = RefinementHistory::new(&db_path)
            .map_err(|e| format!("Failed to open history: {}", e))?;
        history.record_apply(session_id_val, &changes_clone, &backup_path_history)
    })
    .await
    .map_err(|e| format!("history join error: {}", e))??;

    info!(
        "Applied {} changes to profile, backup at {:?}",
        changes.len(),
        backup_path
    );

    Ok(ApplyResult {
        backup_path: backup_path.to_string_lossy().to_string(),
        changes_applied: changes,
        profile_path: request.profile_path,
    })
}

/// Format a value for Bambu Studio profile format.
/// Different parameters need different precision.
fn format_value_for_profile(value: f32, parameter: &str) -> String {
    match parameter {
        // Temperatures: integers
        "nozzle_temperature"
        | "cool_plate_temp"
        | "hot_plate_temp"
        | "textured_plate_temp"
        | "nozzle_temperature_initial_layer" => {
            format!("{:.0}", value)
        }
        // Percentages: integers
        "fan_min_speed" | "fan_max_speed" | "overhang_fan_speed" => {
            format!("{:.0}", value)
        }
        // Retraction length: 1 decimal
        "filament_retraction_length" => format!("{:.1}", value),
        // Speed: integers
        "filament_retraction_speed" => format!("{:.0}", value),
        // Flow/pressure: up to 3 decimals, as a calibrated value has. Two
        // turned 0.954 into 0.95.
        "filament_flow_ratio" | "pressure_advance" => decimal(value),
        _ => format!("{}", value),
    }
}

/// Get AI provider settings from preferences and keychain.
pub(crate) fn get_ai_settings(app: &tauri::AppHandle) -> Result<(String, String, String), String> {
    // Get provider preference (default to claude)
    let store = app.store("preferences.json").map_err(|e| {
        warn!("Failed to open preferences store: {}", e);
        e.to_string()
    })?;

    let provider = store
        .get("ai_provider")
        .and_then(|v| v.as_str().map(|s| s.to_string()))
        .unwrap_or_else(|| "claude".to_string());

    let model = crate::commands::scraper::get_ai_model(app)?;

    // Local provider passes the server URL as the "api_key"
    if provider == "local" {
        let local_url = store
            .get("local_mcp_url")
            .and_then(|v| v.as_str().map(|s| s.to_string()))
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "http://localhost:1234".to_string());
        return Ok((provider, model, local_url));
    }

    // Get API key from keychain
    let service = match provider.as_str() {
        "claude" => "bambumate-claude-api",
        "openai" => "bambumate-openai-api",
        "kimi" => "bambumate-kimi-api",
        "openrouter" => "bambumate-openrouter-api",
        _ => return Err(format!("Unknown AI provider: {}", provider)),
    };

    let entry = Entry::new(service, "bambumate").map_err(|e| e.to_string())?;
    let api_key = match entry.get_password() {
        Ok(key) => key,
        Err(keyring::Error::NoEntry) => {
            return Err(format!(
                "No API key configured for '{}'. Please set it in Settings.",
                provider
            ))
        }
        Err(e) => return Err(format!("Failed to read API key for '{}': {}", provider, e)),
    };

    Ok((provider, model, api_key))
}

/// Load current values and material type from a profile.
fn load_profile_context(profile_path: &str) -> Result<(HashMap<String, f32>, String), String> {
    let path = Path::new(profile_path);

    // Read the profile
    let profile = crate::profile::reader::read_profile(path)
        .map_err(|e| format!("Failed to load profile: {}", e))?;
    let profile = as_read(&profile);

    // Extract current values for key parameters
    let current_values = extract_profile_values(&profile);

    // Detect material type from profile name or inherits field
    let material_type = detect_material_type(&profile);

    Ok((current_values, material_type))
}

fn own_fields(profile: &FilamentProfile) -> FilamentProfile {
    FilamentProfile::from_map(profile.raw().clone())
}

/// The preset as Bambu Studio reads it: what its file leaves out, or sets to
/// "nil", comes from its parent. When the parents can't be read, the file
/// alone, so a value it lacks is unknown.
fn as_read(profile: &FilamentProfile) -> FilamentProfile {
    if profile
        .inherits()
        .is_none_or(|parent| parent.trim().is_empty())
    {
        return own_fields(profile);
    }
    let registry = BambuPaths::detect().and_then(|paths| {
        let mut registry = ProfileRegistry::discover_system_profiles(&paths.system_filament_dir())?;
        if let Some(dir) = paths.user_filament_dir() {
            registry.discover_user_profiles(&dir)?;
        }
        Ok(registry)
    });
    match registry {
        Ok(registry) => as_read_with(profile, &registry),
        Err(e) => {
            tracing::warn!("reading the preset without its parents: {e}");
            own_fields(profile)
        }
    }
}

/// The preset at `path`, and the same preset as Bambu Studio reads it.
/// Reading the parents takes a while: if the preset changes meanwhile, it
/// starts again, so that both are the same version.
pub(crate) fn load_as_read(path: &Path) -> anyhow::Result<(FilamentProfile, FilamentProfile)> {
    let mut profile = crate::profile::reader::read_profile(path)?;
    let mut tries = 0;
    loop {
        let read = as_read(&profile);
        let now = crate::profile::reader::read_profile(path)?;
        if now.raw() == profile.raw() {
            return Ok((profile, read));
        }
        tries += 1;
        anyhow::ensure!(tries < 5, "the preset keeps changing; try again");
        profile = now;
    }
}

fn as_read_with(profile: &FilamentProfile, registry: &ProfileRegistry) -> FilamentProfile {
    match resolve_with_includes(profile, registry) {
        Ok(resolved) => FilamentProfile::from_map(resolved.config),
        Err(e) => {
            tracing::warn!("reading the preset without its parents: {e:?}");
            own_fields(profile)
        }
    }
}

/// Puts the selected recommendations into `profile`'s own fields, and returns
/// what changed. `read` is the same preset as Bambu Studio reads it.
///
/// Several rules can ask to change one setting. The most important one is
/// applied; of two equally important ones, the larger change, as a severe
/// defect matches both its mild and its severe rule.
fn apply_selected(
    profile: &mut FilamentProfile,
    read: &FilamentProfile,
    recommendations: &[RecommendationDisplay],
    selected: &[String],
) -> Result<Vec<AppliedChange>, String> {
    let step = |rec: &RecommendationDisplay| (rec.recommended_value - rec.current_value).abs();
    let mut chosen: Vec<&RecommendationDisplay> = Vec::new();
    for rec in recommendations {
        if !selected.contains(&rec.parameter) {
            continue;
        }
        match chosen.iter_mut().find(|c| c.parameter == rec.parameter) {
            None => chosen.push(rec),
            Some(best) => {
                if rec.priority < best.priority
                    || (rec.priority == best.priority && step(rec) > step(best))
                {
                    *best = rec;
                }
            }
        }
    }
    let mut changes: Vec<AppliedChange> = Vec::new();
    for rec in chosen {
        let new = format_value_for_profile(rec.recommended_value, &rec.parameter);
        let value = with_first_value(profile, read, read, &rec.parameter, &new)?
            .unwrap_or_else(|| serde_json::json!([new]));
        profile.raw_mut().insert(rec.parameter.clone(), value);
        changes.push(AppliedChange {
            parameter: rec.parameter.clone(),
            old_value: rec.current_value,
            new_value: rec.recommended_value,
        });
    }
    Ok(changes)
}

/// Extract relevant parameter values from a profile.
fn extract_profile_values(profile: &FilamentProfile) -> HashMap<String, f32> {
    let mut values = HashMap::new();

    // Helper to extract float from string array or single value
    let extract_float = |key: &str| -> Option<f32> {
        profile.raw().get(key).and_then(|v| {
            if let Some(arr) = v.as_array() {
                arr.first()
                    .and_then(|s| s.as_str())
                    .and_then(|s| s.parse().ok())
            } else if let Some(s) = v.as_str() {
                s.parse().ok()
            } else if let Some(n) = v.as_f64() {
                Some(n as f32)
            } else {
                None
            }
        })
    };

    // Temperature parameters
    if let Some(v) = extract_float("nozzle_temperature") {
        values.insert("nozzle_temperature".to_string(), v);
    }
    if let Some(v) = extract_float("nozzle_temperature_initial_layer") {
        values.insert("nozzle_temperature_initial_layer".to_string(), v);
    }
    if let Some(v) = extract_float("cool_plate_temp") {
        values.insert("cool_plate_temp".to_string(), v);
    }
    if let Some(v) = extract_float("hot_plate_temp") {
        values.insert("hot_plate_temp".to_string(), v);
    }
    if let Some(v) = extract_float("textured_plate_temp") {
        values.insert("textured_plate_temp".to_string(), v);
    }

    // Retraction parameters
    if let Some(v) = extract_float("filament_retraction_length") {
        values.insert("filament_retraction_length".to_string(), v);
    }
    if let Some(v) = extract_float("filament_retraction_speed") {
        values.insert("filament_retraction_speed".to_string(), v);
    }

    // Flow and pressure
    if let Some(v) = extract_float("filament_flow_ratio") {
        values.insert("filament_flow_ratio".to_string(), v);
    }
    if let Some(v) = extract_float("pressure_advance") {
        values.insert("pressure_advance".to_string(), v);
    }

    // Cooling
    if let Some(v) = extract_float("fan_min_speed") {
        values.insert("fan_min_speed".to_string(), v);
    }
    if let Some(v) = extract_float("fan_max_speed") {
        values.insert("fan_max_speed".to_string(), v);
    }
    if let Some(v) = extract_float("overhang_fan_speed") {
        values.insert("overhang_fan_speed".to_string(), v);
    }

    values
}

/// Detect material type from profile data.
fn detect_material_type(profile: &FilamentProfile) -> String {
    // Check filament_type field first
    if let Some(ft) = profile.raw().get("filament_type") {
        if let Some(arr) = ft.as_array() {
            if let Some(s) = arr.first().and_then(|v| v.as_str()) {
                return s.to_string();
            }
        } else if let Some(s) = ft.as_str() {
            return s.to_string();
        }
    }

    // Check inherits field for material hint
    if let Some(inherits) = profile.raw().get("inherits") {
        if let Some(s) = inherits.as_str() {
            // Parse "Generic PLA" -> "PLA"
            for material in [
                "PLA", "PETG", "ABS", "ASA", "TPU", "PA", "PC", "PVA", "HIPS",
            ] {
                if s.to_uppercase().contains(material) {
                    return material.to_string();
                }
            }
        }
    }

    // Default to PLA
    "PLA".to_string()
}

/// Default profile values when no profile is loaded.
fn default_profile_values() -> HashMap<String, f32> {
    let mut values = HashMap::new();
    values.insert("nozzle_temperature".to_string(), 200.0);
    values.insert("cool_plate_temp".to_string(), 60.0);
    values.insert("filament_retraction_length".to_string(), 0.8);
    values.insert("filament_flow_ratio".to_string(), 1.0);
    values.insert("fan_min_speed".to_string(), 35.0);
    values.insert("fan_max_speed".to_string(), 70.0);
    values
}

/// Format recommendations with display-friendly labels.
fn format_recommendations(
    evaluation: &crate::mapper::EvaluationResult,
    _current_values: &HashMap<String, f32>,
) -> Vec<RecommendationDisplay> {
    evaluation
        .recommendations
        .iter()
        .map(|rec| {
            let (label, unit) = parameter_display_info(&rec.parameter);
            let current = rec.current_value;
            let recommended = rec.recommended_value;

            RecommendationDisplay {
                defect: rec.defect.clone(),
                parameter: rec.parameter.clone(),
                parameter_label: label,
                current_value: current,
                recommended_value: recommended,
                change_display: format_change(current, recommended, &unit),
                unit,
                priority: rec.priority,
                rationale: rec.rationale.clone(),
                was_clamped: rec.was_clamped,
            }
        })
        .collect()
}

/// Get display label and unit for a parameter.
fn parameter_display_info(param: &str) -> (String, String) {
    match param {
        "nozzle_temperature" => ("Nozzle Temperature".to_string(), "C".to_string()),
        "nozzle_temperature_initial_layer" => {
            ("Initial Layer Nozzle Temp".to_string(), "C".to_string())
        }
        "cool_plate_temp" => ("Bed Temperature (Cool Plate)".to_string(), "C".to_string()),
        "hot_plate_temp" => ("Bed Temperature (Hot Plate)".to_string(), "C".to_string()),
        "textured_plate_temp" => ("Bed Temperature (Textured)".to_string(), "C".to_string()),
        "filament_retraction_length" => ("Retraction Length".to_string(), "mm".to_string()),
        "filament_retraction_speed" => ("Retraction Speed".to_string(), "mm/s".to_string()),
        "filament_flow_ratio" => ("Flow Ratio".to_string(), "".to_string()),
        "pressure_advance" => ("Pressure Advance".to_string(), "".to_string()),
        "fan_min_speed" => ("Min Fan Speed".to_string(), "%".to_string()),
        "fan_max_speed" => ("Max Fan Speed".to_string(), "%".to_string()),
        "overhang_fan_speed" => ("Overhang Fan Speed".to_string(), "%".to_string()),
        _ => (param.replace('_', " "), "".to_string()),
    }
}

/// Format a value change for display.
fn format_change(current: f32, recommended: f32, unit: &str) -> String {
    if unit == "C" || unit == "%" || unit == "mm/s" {
        // Integer display for these
        format!("{:.0} -> {:.0}{}", current, recommended, unit)
    } else if unit == "mm" {
        format!("{:.1} -> {:.1}{}", current, recommended, unit)
    } else {
        // As it will be written
        format!("{} -> {}", decimal(current), decimal(recommended))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn flow_values_keep_three_decimals() {
        for (value, text) in [(0.954, "0.954"), (0.95, "0.95"), (1.0, "1")] {
            assert_eq!(format_value_for_profile(value, "filament_flow_ratio"), text);
        }
        assert_eq!(format_value_for_profile(0.04, "pressure_advance"), "0.04");
    }

    fn advice(parameter: &str, from: f32, to: f32) -> RecommendationDisplay {
        RecommendationDisplay {
            defect: "stringing".into(),
            parameter: parameter.into(),
            parameter_label: parameter.into(),
            current_value: from,
            recommended_value: to,
            change_display: String::new(),
            unit: String::new(),
            priority: 1,
            rationale: String::new(),
            was_clamped: false,
        }
    }

    #[test]
    fn advice_starts_from_the_value_bambu_studio_reads() {
        use serde_json::json;
        let preset =
            |v: serde_json::Value| FilamentProfile::from_map(v.as_object().unwrap().clone());
        let mut registry = ProfileRegistry::new();
        registry.insert(preset(json!({
            "name": "Parent", "from": "system",
            "filament_extruder_variant": ["Direct Drive Standard", "Direct Drive High Flow"],
            "nozzle_temperature": ["245", "255"],
            "fan_max_speed": ["80"],
        })));
        let mut mine = preset(json!({
            "name": "Mine", "from": "User", "inherits": "Parent",
            "filament_retraction_length": ["nil", "nil"],
        }));
        let read = as_read_with(&mine, &registry);
        let values = extract_profile_values(&read);
        assert_eq!(values.get("nozzle_temperature"), Some(&245.0));
        assert_eq!(
            values.get("filament_retraction_length"),
            None,
            "the printer's own value isn't known"
        );

        // The high-flow value stays the parent's, and nothing else is written.
        let recs = [
            advice("nozzle_temperature", 245.0, 243.0),
            advice("nozzle_temperature", 245.0, 242.0),
            RecommendationDisplay {
                priority: 2,
                ..advice("nozzle_temperature", 245.0, 260.0)
            },
            advice("fan_max_speed", 80.0, 90.0),
        ];
        let changes =
            apply_selected(&mut mine, &read, &recs, &["nozzle_temperature".into()]).unwrap();
        assert_eq!(changes.len(), 1, "one change per setting");
        assert_eq!(mine.raw()["nozzle_temperature"], json!(["242", "nil"]));
        assert!(mine.raw().get("fan_max_speed").is_none());

        let orphan = preset(json!({"name": "Orphan", "inherits": "Gone"}));
        assert!(extract_profile_values(&as_read_with(&orphan, &registry)).is_empty());
    }

    #[test]
    fn test_parameter_display_info() {
        let (label, unit) = parameter_display_info("nozzle_temperature");
        assert_eq!(label, "Nozzle Temperature");
        assert_eq!(unit, "C");

        let (label, unit) = parameter_display_info("filament_retraction_length");
        assert_eq!(label, "Retraction Length");
        assert_eq!(unit, "mm");
    }

    #[test]
    fn test_format_change() {
        assert_eq!(format_change(215.0, 210.0, "C"), "215 -> 210C");
        assert_eq!(format_change(0.8, 1.2, "mm"), "0.8 -> 1.2mm");
        assert_eq!(format_change(1.0, 0.95, ""), "1 -> 0.95");
        assert_eq!(format_change(0.954, 0.969, ""), "0.954 -> 0.969");
    }

    #[test]
    fn test_default_profile_values() {
        let values = default_profile_values();
        assert!(values.contains_key("nozzle_temperature"));
        assert!(values.contains_key("filament_retraction_length"));
        assert_eq!(values.get("nozzle_temperature"), Some(&200.0));
    }

    #[test]
    fn test_detect_material_type_default() {
        use serde_json::json;

        let json_str = serde_json::to_string(&json!({})).unwrap();
        let profile = FilamentProfile::from_json(&json_str).unwrap();
        assert_eq!(detect_material_type(&profile), "PLA");
    }
}

#[cfg(test)]
mod integration_tests {
    use super::*;
    use crate::mapper::DetectedDefect;

    #[test]
    fn test_format_recommendations_from_evaluation() {
        let defects = vec![DetectedDefect {
            defect_type: "stringing".to_string(),
            severity: 0.6,
            confidence: 0.85,
        }];

        let mut current_values = HashMap::new();
        current_values.insert("filament_retraction_length".to_string(), 0.8);
        current_values.insert("nozzle_temperature".to_string(), 210.0);

        let engine = RuleEngine::new(default_rules());
        let evaluation = engine.evaluate(&defects, &current_values, &MaterialType::PLA);

        let recommendations = format_recommendations(&evaluation, &current_values);

        // Should have retraction recommendation for stringing
        assert!(
            !recommendations.is_empty(),
            "Should produce recommendations"
        );

        let retraction_rec = recommendations
            .iter()
            .find(|r| r.parameter == "filament_retraction_length");
        assert!(
            retraction_rec.is_some(),
            "Should have retraction recommendation"
        );

        let rec = retraction_rec.unwrap();
        assert!(rec.change_display.contains("->"), "Should show change");
        assert_eq!(rec.unit, "mm");
    }

    #[test]
    fn test_extract_profile_values_with_arrays() {
        use serde_json::json;

        // Bambu Studio stores many values as string arrays
        let json_str = serde_json::to_string(&json!({
            "nozzle_temperature": ["215"],
            "cool_plate_temp": ["55"],
            "filament_retraction_length": ["0.8"],
            "filament_type": ["PLA"]
        }))
        .unwrap();

        let profile = FilamentProfile::from_json(&json_str).unwrap();

        let values = extract_profile_values(&profile);
        assert_eq!(values.get("nozzle_temperature"), Some(&215.0));
        assert_eq!(values.get("cool_plate_temp"), Some(&55.0));
        assert_eq!(values.get("filament_retraction_length"), Some(&0.8));
    }

    #[test]
    fn test_detect_material_type_from_inherits() {
        use serde_json::json;

        let json_str = serde_json::to_string(&json!({
            "inherits": "Generic PETG @BBL"
        }))
        .unwrap();

        let profile = FilamentProfile::from_json(&json_str).unwrap();

        assert_eq!(detect_material_type(&profile), "PETG");
    }

    #[test]
    fn test_detect_material_type_from_filament_type() {
        use serde_json::json;

        let json_str = serde_json::to_string(&json!({
            "filament_type": ["ABS"]
        }))
        .unwrap();

        let profile = FilamentProfile::from_json(&json_str).unwrap();

        assert_eq!(detect_material_type(&profile), "ABS");
    }

    #[test]
    fn test_full_pipeline_with_mock_defects() {
        // Test the full format_recommendations pipeline
        let mut current_values = HashMap::new();
        current_values.insert("nozzle_temperature".to_string(), 220.0);
        current_values.insert("filament_retraction_length".to_string(), 0.5);
        current_values.insert("cool_plate_temp".to_string(), 65.0);

        let defects = vec![
            DetectedDefect {
                defect_type: "stringing".to_string(),
                severity: 0.7,
                confidence: 0.9,
            },
            DetectedDefect {
                defect_type: "warping".to_string(),
                severity: 0.4,
                confidence: 0.75,
            },
        ];

        let engine = RuleEngine::new(default_rules());
        let evaluation = engine.evaluate(&defects, &current_values, &MaterialType::PLA);
        let recommendations = format_recommendations(&evaluation, &current_values);

        // Should have recommendations for both defects
        let stringing_recs: Vec<_> = recommendations
            .iter()
            .filter(|r| r.defect == "stringing")
            .collect();
        let warping_recs: Vec<_> = recommendations
            .iter()
            .filter(|r| r.defect == "warping")
            .collect();

        assert!(
            !stringing_recs.is_empty(),
            "Should have stringing recommendations"
        );
        assert!(
            !warping_recs.is_empty(),
            "Should have warping recommendations"
        );
    }

    #[test]
    fn test_recommendation_display_fields() {
        let mut current_values = HashMap::new();
        current_values.insert("nozzle_temperature".to_string(), 215.0);

        let defects = vec![DetectedDefect {
            defect_type: "stringing".to_string(),
            severity: 0.5,
            confidence: 0.8,
        }];

        let engine = RuleEngine::new(default_rules());
        let evaluation = engine.evaluate(&defects, &current_values, &MaterialType::PLA);
        let recommendations = format_recommendations(&evaluation, &current_values);

        // Check that all display fields are populated
        for rec in &recommendations {
            assert!(!rec.defect.is_empty(), "Defect should be set");
            assert!(!rec.parameter.is_empty(), "Parameter should be set");
            assert!(!rec.parameter_label.is_empty(), "Label should be set");
            assert!(
                rec.change_display.contains("->"),
                "Change display should show arrow"
            );
            assert!(!rec.rationale.is_empty(), "Rationale should be set");
        }
    }
}
