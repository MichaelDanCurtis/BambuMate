use anyhow::{anyhow, Result};
use std::path::Path;
use tracing::debug;

use super::inheritance::{
    merges_by_variant, resolve_inheritance, text_array, FILAMENT_VARIANT_NAMES,
};
use super::nozzle::{apply_nozzle_limits, parse_nozzle_diameter};
use super::paths::BambuPaths;
use super::reader::read_profile;
use super::registry::ProfileRegistry;
use super::types::{FilamentProfile, ProfileMetadata};
use crate::process_command;
use crate::scraper::types::{FilamentSpecs, MaterialType};

/// Map a MaterialType to the corresponding Bambu Studio base profile name.
///
/// These are the intermediate `fdm_filament_*` system profiles shipped with
/// Bambu Studio (found under `<config>/system/BBL/filament/`). We prefer
/// these over the "Generic X" profiles because the material-family bases
/// carry only chemistry-appropriate defaults without printer- or feature-
/// specific tuning that a Generic profile layers on top.
pub fn base_profile_name(material: &MaterialType) -> &'static str {
    match material {
        MaterialType::PLA => "fdm_filament_pla",
        MaterialType::PETG => "fdm_filament_pet",
        MaterialType::ABS => "fdm_filament_abs",
        MaterialType::ASA => "fdm_filament_asa",
        MaterialType::TPU => "fdm_filament_tpu",
        MaterialType::Nylon => "fdm_filament_pa",
        MaterialType::PC => "fdm_filament_pc",
        MaterialType::PVA => "fdm_filament_pva",
        MaterialType::HIPS => "fdm_filament_hips",
        MaterialType::Other(_) => "fdm_filament_pla", // Safe fallback
    }
}

/// Generate a random filament_id in the format "P" + 7 hex chars.
///
/// User profiles use "P" prefix (not "GFL" which is for system profiles).
/// The 7 hex chars provide ~268M unique IDs, making collisions negligible.
pub fn generate_filament_id() -> String {
    let bytes: [u8; 4] = rand::random();
    format!("P{:07x}", u32::from_be_bytes(bytes) & 0x0FFF_FFFF)
}

/// A filament preset's name for one printer: `{brand} {material} {serial}
/// @{printer}`, without the serial when there is none.
pub(crate) fn preset_name(brand: &str, material: &str, serial: &str, printer: &str) -> String {
    if serial.is_empty() {
        format!("{brand} {material} @{printer}")
    } else {
        format!("{brand} {material} {serial} @{printer}")
    }
}

/// The file name, without `.json`, of the preset called `name`. Characters a
/// file name can't hold become `_`: "PLA/PHA" would otherwise name a folder.
/// Only the file name changes, not the preset's own name.
pub(crate) fn preset_file_stem(name: &str) -> String {
    let name = name.replace(['/', '\\'], "_");
    if cfg!(windows) {
        name.replace([':', '*', '?', '"', '<', '>', '|'], "_")
    } else {
        name
    }
}

/// Search the user filament directory for an existing profile that belongs to the
/// same filament (same brand + material + serial) and return its `filament_id`.
///
/// Profiles for the same physical filament should share a single `filament_id`
/// regardless of target printer or nozzle size. This lets Bambu Studio group them
/// together correctly in its UI.
///
/// The filename convention is:
///   `{brand} {material} {serial} @{printer}.json`  (serial present)
///   `{brand} {material} @{printer}.json`            (no serial)
///
/// We match by looking for files whose stem starts with the expected prefix
/// `"{brand} {material} {serial} @"` (or `"{brand} {material} @"` when serial
/// is empty), then read the first match to extract its `filament_id`.
pub fn find_existing_filament_id(
    brand: &str,
    material: &str,
    serial: &str,
    user_dir: &Path,
) -> Option<String> {
    if !user_dir.exists() {
        return None;
    }

    // Build the filename prefix that uniquely identifies this filament regardless
    // of printer/nozzle. The "@" separator comes right after the identity portion.
    let prefix = preset_file_stem(&preset_name(brand, material, serial, ""));

    let entries = match std::fs::read_dir(user_dir) {
        Ok(e) => e,
        Err(_) => return None,
    };

    for entry in entries.flatten() {
        let path = entry.path();
        if path.extension().and_then(|e| e.to_str()) != Some("json") {
            continue;
        }
        let stem = path.file_stem().and_then(|s| s.to_str()).unwrap_or("");
        if stem.starts_with(&prefix) {
            // Read the profile and extract its filament_id
            if let Ok(profile) = read_profile(&path) {
                if let Some(id) = profile.filament_id() {
                    debug!("Reusing existing filament_id '{}' from {:?}", id, path);
                    return Some(id.to_string());
                }
            }
        }
    }

    None
}

/// `value` as a preset holds it: up to four decimals, as in Bambu Studio's
/// own flow ratio of 0.9555, and no trailing zeros.
pub(crate) fn decimal(value: f32) -> String {
    let rounded = format!("{value:.4}");
    let rounded = rounded.trim_end_matches('0').trim_end_matches('.');
    // From 1024 up an f32 has no exact fourth decimal: 1234.56 is 1234.5601.
    let shortest = value.to_string();
    if shortest.len() < rounded.len() {
        shortest
    } else {
        rounded.to_string()
    }
}

/// Whether Bambu Studio accepts "nil" for this field of a preset. Where it
/// doesn't, "nil" makes it drop the whole preset.
pub(crate) fn may_be_nil(key: &str) -> bool {
    const NEVER: &[&str] = &[
        "filament_extruder_id",
        "filament_extruder_variant",
        "slow_down_min_speed",
        "volumetric_speed_coefficients",
    ];
    merges_by_variant(key) && !NEVER.contains(&key)
}

/// The list to write when a field's value becomes `new`. A preset can hold
/// one value per nozzle variant, and BambuMate shows and reasons about the
/// first: the others change with it only where they were the same. A
/// different one, such as a high-flow nozzle's, was chosen for that variant
/// and stays.
///
/// `own` is the preset's file; `read` is the preset as Bambu Studio reads it,
/// where a value the file leaves out or sets to "nil" is the parent's. The
/// two may list the variants in another order, so they are matched by name.
/// `seen` is the one of the two whose first value the change is about.
///
/// `None` when neither holds a list for `key`; an error when the file has no
/// place for the value of that variant.
pub(crate) fn with_first_value(
    own: &FilamentProfile,
    read: &FilamentProfile,
    seen: &FilamentProfile,
    key: &str,
    new: &str,
) -> Result<Option<serde_json::Value>, String> {
    let list = |profile: &FilamentProfile, key: &str| {
        text_array(profile.raw().get(key)).filter(|items| !items.is_empty())
    };
    let own_values = list(own, key);
    let Some(shown) = list(read, key).or_else(|| own_values.clone()) else {
        return Ok(None);
    };

    // For each value in the file, which of `shown` is the same variant's.
    let shown_names = list(read, FILAMENT_VARIANT_NAMES).unwrap_or_default();
    let own_names = list(own, FILAMENT_VARIANT_NAMES).unwrap_or_else(|| shown_names.clone());
    let named = merges_by_variant(key) && shown_names.len() == shown.len();
    if !named
        && own_values
            .as_ref()
            .is_some_and(|own| own.len() > shown.len())
    {
        return Err(format!(
            "{key}: this preset's values don't match its parent's nozzles, so it isn't clear which one to change."
        ));
    }
    let slots: Vec<Option<usize>> = if named {
        own_names
            .iter()
            .map(|name| shown_names.iter().position(|shown| shown == name))
            .collect()
    } else {
        (0..shown.len()).map(Some).collect()
    };
    // Which value of the file changes.
    let target = if named {
        let seen_names = list(seen, FILAMENT_VARIANT_NAMES);
        let name = &seen_names.as_ref().unwrap_or(&shown_names)[0];
        own_names.iter().position(|own| own == name).ok_or_else(|| {
            format!("{key}: this preset has no value of its own for the {name} nozzle. Change it in the preset it is based on.")
        })?
    } else {
        0
    };
    let before = slots[target].map(|slot| &shown[slot]);
    // "nil" leaves a value to a parent that couldn't be read, so it says
    // nothing about being the same. For a list that is never merged, such as
    // the retraction, it is the printer's own value.
    let before = before.filter(|value| *value != "nil" || !merges_by_variant(key));
    // Bambu Studio fills a short list up with its first value.
    let own_values = own_values.filter(|own| named || own.len() == shown.len());
    let own_value = |i: usize| own_values.as_ref().map(|own| own.get(i).unwrap_or(&own[0]));

    let values = slots.iter().enumerate().map(|(i, slot)| {
        let value = slot.map(|slot| &shown[slot]);
        if i == target || (value.is_some() && value == before) {
            new
        } else if let Some(own) = own_value(i) {
            own
        } else if named && may_be_nil(key) {
            // Still the parent's.
            "nil"
        } else {
            value.map_or(new, String::as_str)
        }
    });
    Ok(Some(values.collect()))
}

/// Writes the specs the user changed in an existing preset, and nothing
/// else. `opened` is what the form was filled with: the preset may have been
/// changed since, by the agent or by Bambu Studio, and a field the user left
/// alone must not undo that. The form also shows one rounded value for a
/// field that may hold several, so writing back what it merely displays would
/// lose the rest.
///
/// A field that was emptied is left as it is. A new flow is kept within what
/// a nozzle of `nozzle_diameter` can melt. `read` is the preset as Bambu
/// Studio reads it; see [`with_first_value`]. Returns whether anything changed,
/// or why the edit can't be saved; `profile` is then no longer of use.
pub fn apply_spec_edits(
    profile: &mut FilamentProfile,
    read: &FilamentProfile,
    opened: &FilamentSpecs,
    edited: &FilamentSpecs,
    nozzle_diameter: Option<f32>,
) -> Result<bool, String> {
    let mut changed = false;
    let mut rename = edited.serial != opened.serial;
    // Read while the name still goes with the brand and material.
    let serial = if rename {
        edited.serial.clone()
    } else {
        extract_specs_from_profile(profile).serial
    };
    for (key, new) in edited_fields(opened, edited) {
        rename |= matches!(key, "filament_vendor" | "filament_type");
        let mut field = FilamentProfile::from_map(serde_json::Map::new());
        let count = if matches!(
            key,
            "filament_type" | "filament_vendor" | "filament_diameter"
        ) {
            1
        } else {
            2
        };
        field.set_string_array(key, vec![new; count]);
        if let Some(diameter) = nozzle_diameter {
            for cut in crate::profile::nozzle::apply_nozzle_limits(&mut field, diameter) {
                tracing::info!(
                    "Clamped {} for {}mm nozzle: {} -> {}",
                    cut.field,
                    diameter,
                    cut.from,
                    cut.to
                );
            }
        }
        // The form shows the first value of the preset's own file.
        let value = match field.get_first_array_value(key) {
            Some(new) => with_first_value(profile, read, profile, key, new)?,
            None => None,
        };
        let value = value.unwrap_or_else(|| field.raw()[key].clone());
        if profile.raw().get(key) != Some(&value) {
            profile.raw_mut().insert(key.to_string(), value);
            changed = true;
        }
    }

    // Recompose the full name, preserving the " @printer" suffix, from what
    // the preset holds by now: a part the user left alone may have changed
    // since the form was opened. A preset that leaves its brand or material
    // to its parent has no such name.
    let now = extract_specs_from_profile(profile);
    if now.brand.trim().is_empty() || now.material.trim().is_empty() {
        if edited.serial.trim() != opened.serial.trim() {
            return Err(
                "This preset takes its brand or material from its parent, so a new serial can't \
                 rename it. Fill in Brand and Material as well."
                    .to_string(),
            );
        }
    } else if rename {
        let name = profile.name().unwrap_or("");
        let suffix = name.find(" @").map_or("", |i| &name[i..]);
        let serial = match serial.trim() {
            "" => String::new(),
            serial => format!(" {serial}"),
        };
        let name = format!("{} {}{serial}{suffix}", now.brand, now.material);
        profile.set_string("name", name);
        changed = true;
    }
    Ok(changed)
}

/// The preset fields whose spec differs between `opened` and `edited`, with
/// their new values. Unlike [`apply_specs_to_profile`] it derives nothing:
/// a new nozzle temperature says nothing about the first layer's.
fn edited_fields(opened: &FilamentSpecs, edited: &FilamentSpecs) -> Vec<(&'static str, String)> {
    fn text<T: ToString>(value: Option<T>) -> Option<String> {
        value.map(|v| v.to_string())
    }
    fn filled(value: &str) -> Option<String> {
        Some(value.to_string()).filter(|v| !v.trim().is_empty())
    }
    macro_rules! fields {
        ($($key:literal: $read:expr;)*) => {
            [$(($key, {
                let read: fn(&FilamentSpecs) -> Option<String> = $read;
                read
            })),*]
        };
    }
    fields! {
        "filament_vendor": |s| filled(&s.brand);
        "filament_type": |s| filled(&s.material);
        "nozzle_temperature": |s| text(s.nozzle_temperature);
        "nozzle_temperature_initial_layer": |s| text(s.nozzle_temperature_initial_layer);
        "nozzle_temperature_range_high": |s| text(s.nozzle_temp_max.map(|t| t + 20));
        "nozzle_temperature_range_low": |s| text(s.nozzle_temp_min);
        "hot_plate_temp": |s| text(s.hot_plate_temp);
        "hot_plate_temp_initial_layer": |s| text(s.hot_plate_temp_initial_layer);
        "cool_plate_temp": |s| text(s.cool_plate_temp);
        "cool_plate_temp_initial_layer": |s| text(s.cool_plate_temp_initial_layer);
        "eng_plate_temp": |s| text(s.eng_plate_temp);
        "eng_plate_temp_initial_layer": |s| text(s.eng_plate_temp_initial_layer);
        "textured_plate_temp": |s| text(s.textured_plate_temp);
        "textured_plate_temp_initial_layer": |s| text(s.textured_plate_temp_initial_layer);
        "filament_max_volumetric_speed": |s| s.max_volumetric_speed.map(decimal);
        "filament_flow_ratio": |s| s.filament_flow_ratio.map(decimal);
        "pressure_advance": |s| s.pressure_advance.map(decimal);
        "fan_max_speed": |s| text(s.fan_max_speed);
        "fan_min_speed": |s| text(s.fan_min_speed);
        "overhang_fan_speed": |s| text(s.overhang_fan_speed);
        "close_fan_the_first_x_layers": |s| text(s.close_fan_the_first_x_layers);
        "additional_cooling_fan_speed": |s| text(s.additional_cooling_fan_speed);
        "slow_down_layer_time": |s| text(s.slow_down_layer_time);
        "slow_down_min_speed": |s| text(s.slow_down_min_speed);
        "filament_retraction_length": |s| s.retraction_distance_mm.map(decimal);
        "filament_retraction_speed": |s| text(s.retraction_speed_mm_s);
        "filament_deretraction_speed": |s| text(s.deretraction_speed_mm_s);
        "filament_bridge_speed": |s| text(s.bridge_speed);
        "filament_density": |s| s.density_g_cm3.map(decimal);
        "filament_diameter": |s| s.diameter_mm.map(decimal);
        "temperature_vitrification": |s| text(s.temperature_vitrification);
        "filament_cost": |s| s.filament_cost.map(decimal);
    }
    .into_iter()
    .filter_map(|(key, read)| {
        let new = read(edited)?;
        (read(opened).as_ref() != Some(&new)).then_some((key, new))
    })
    .collect()
}

/// Apply scraped filament specs to a profile, overriding the base profile values.
///
/// All array fields are set with exactly 2 elements for dual-extruder compatibility.
/// This matches Bambu Studio's convention where every array field has one element
/// per extruder (H2C/H2D printers have dual extruders).
pub fn apply_specs_to_profile(profile: &mut FilamentProfile, specs: &FilamentSpecs) {
    // Helper: set a 2-element string array from a single value
    let set_dual = |p: &mut FilamentProfile, key: &str, val: String| {
        p.set_string_array(key, vec![val.clone(), val]);
    };

    // === Nozzle temperatures ===
    // Prefer explicit nozzle_temperature if available, fall back to range max
    if let Some(temp) = specs.nozzle_temperature.or(specs.nozzle_temp_max) {
        set_dual(profile, "nozzle_temperature", temp.to_string());
    }
    if let Some(temp) = specs.nozzle_temperature_initial_layer.or(specs
        .nozzle_temperature
        .map(|t| t + 5)
        .or(specs.nozzle_temp_max.map(|t| t + 5)))
    {
        set_dual(
            profile,
            "nozzle_temperature_initial_layer",
            temp.to_string(),
        );
    }
    // Range bounds for BS temperature slider
    if let Some(temp_max) = specs.nozzle_temp_max {
        set_dual(
            profile,
            "nozzle_temperature_range_high",
            (temp_max + 20).to_string(),
        );
    }
    if let Some(temp_min) = specs.nozzle_temp_min {
        set_dual(
            profile,
            "nozzle_temperature_range_low",
            temp_min.to_string(),
        );
    }

    // === Per-plate bed temperatures ===
    // Prefer explicit plate temps, fall back to bed_temp range
    if let Some(temp) = specs.hot_plate_temp.or(specs.bed_temp_max) {
        set_dual(profile, "hot_plate_temp", temp.to_string());
    }
    if let Some(temp) = specs
        .hot_plate_temp_initial_layer
        .or(specs.hot_plate_temp)
        .or(specs.bed_temp_max)
    {
        set_dual(profile, "hot_plate_temp_initial_layer", temp.to_string());
    }
    if let Some(temp) = specs.cool_plate_temp.or(specs.bed_temp_min) {
        set_dual(profile, "cool_plate_temp", temp.to_string());
    }
    if let Some(temp) = specs
        .cool_plate_temp_initial_layer
        .or(specs.cool_plate_temp)
        .or(specs.bed_temp_min)
    {
        set_dual(profile, "cool_plate_temp_initial_layer", temp.to_string());
    }
    if let Some(temp) = specs.eng_plate_temp.or(specs.bed_temp_max) {
        set_dual(profile, "eng_plate_temp", temp.to_string());
    }
    if let Some(temp) = specs
        .eng_plate_temp_initial_layer
        .or(specs.eng_plate_temp)
        .or(specs.bed_temp_max)
    {
        set_dual(profile, "eng_plate_temp_initial_layer", temp.to_string());
    }
    if let Some(temp) = specs
        .textured_plate_temp
        .or(specs.bed_temp_min.map(|t| t.saturating_sub(5)))
    {
        set_dual(profile, "textured_plate_temp", temp.to_string());
    }
    if let Some(temp) = specs
        .textured_plate_temp_initial_layer
        .or(specs.textured_plate_temp)
        .or(specs.bed_temp_min.map(|t| t.saturating_sub(5)))
    {
        set_dual(
            profile,
            "textured_plate_temp_initial_layer",
            temp.to_string(),
        );
    }

    // === Flow & volumetric speed ===
    if let Some(mvs) = specs.max_volumetric_speed {
        set_dual(profile, "filament_max_volumetric_speed", decimal(mvs));
    }
    if let Some(ratio) = specs.filament_flow_ratio {
        set_dual(profile, "filament_flow_ratio", decimal(ratio));
    }
    if let Some(pa) = specs.pressure_advance {
        set_dual(profile, "pressure_advance", decimal(pa));
    }

    // === Fan/cooling ===
    // Prefer explicit fan_min/max, fall back to legacy fan_speed_percent
    if let Some(fan_max) = specs.fan_max_speed.or(specs.fan_speed_percent) {
        set_dual(profile, "fan_max_speed", fan_max.to_string());
    }
    if let Some(fan_min) = specs
        .fan_min_speed
        .or(specs.fan_speed_percent.map(|f| (f as f32 * 0.6) as u8))
    {
        set_dual(profile, "fan_min_speed", fan_min.to_string());
    }
    if let Some(overhang) = specs.overhang_fan_speed {
        set_dual(profile, "overhang_fan_speed", overhang.to_string());
    }
    if let Some(layers) = specs.close_fan_the_first_x_layers {
        set_dual(profile, "close_fan_the_first_x_layers", layers.to_string());
    }
    if let Some(aux) = specs.additional_cooling_fan_speed {
        set_dual(profile, "additional_cooling_fan_speed", aux.to_string());
    }

    // === Cooling slowdown ===
    if let Some(time) = specs.slow_down_layer_time {
        set_dual(profile, "slow_down_layer_time", time.to_string());
    }
    if let Some(speed) = specs.slow_down_min_speed {
        set_dual(profile, "slow_down_min_speed", speed.to_string());
    }

    // === Retraction ===
    if let Some(dist) = specs.retraction_distance_mm {
        set_dual(profile, "filament_retraction_length", decimal(dist));
    }
    if let Some(speed) = specs.retraction_speed_mm_s {
        set_dual(profile, "filament_retraction_speed", speed.to_string());
    }
    if let Some(speed) = specs.deretraction_speed_mm_s {
        set_dual(profile, "filament_deretraction_speed", speed.to_string());
    }

    // === Bridge ===
    if let Some(speed) = specs.bridge_speed {
        set_dual(profile, "filament_bridge_speed", speed.to_string());
    }

    // === Physical properties ===
    if let Some(density) = specs.density_g_cm3 {
        set_dual(profile, "filament_density", decimal(density));
    }
    if let Some(diameter) = specs.diameter_mm {
        profile.set_string_array("filament_diameter", vec![decimal(diameter)]);
    }
    if let Some(vitrification) = specs.temperature_vitrification {
        set_dual(
            profile,
            "temperature_vitrification",
            vitrification.to_string(),
        );
    }
    if let Some(cost) = specs.filament_cost {
        set_dual(profile, "filament_cost", decimal(cost));
    }

    // Material identity fields. Bambu Studio profiles store these as
    // single-element string arrays — NOT per-extruder duplicates — so use
    // `set_string_array` rather than `set_dual` to avoid `["X", "X"]` output.
    profile.set_string_array("filament_type", vec![specs.material.clone()]);
    profile.set_string_array("filament_vendor", vec![specs.brand.clone()]);
}

/// What follows the brand and material in a name that is built from them, as
/// BambuMate builds it; `None` for any other name.
fn serial_after(name: &str, brand: &str, material: &str) -> Option<String> {
    if brand.is_empty() || material.is_empty() {
        return None;
    }
    let name = name.split(" @").next()?;
    let rest = name.strip_prefix(&format!("{brand} {material}"))?;
    (rest.is_empty() || rest.starts_with(' ')).then(|| rest.trim().to_string())
}

/// Extract FilamentSpecs from an existing Bambu Studio profile.
///
/// This is the reverse of `apply_specs_to_profile`: it reads BS profile fields
/// and maps them back into a `FilamentSpecs` struct so the user can view/edit
/// them through the SpecsEditor UI.
pub fn extract_specs_from_profile(profile: &FilamentProfile) -> FilamentSpecs {
    // Helper: get first element of a dual-extruder string array and parse it
    let get_u16 = |key: &str| -> Option<u16> {
        profile
            .get_string_array(key)
            .and_then(|arr| arr.first().and_then(|s| s.parse().ok()))
    };
    let get_u8 = |key: &str| -> Option<u8> {
        profile
            .get_string_array(key)
            .and_then(|arr| arr.first().and_then(|s| s.parse().ok()))
    };
    let get_f32 = |key: &str| -> Option<f32> {
        profile
            .get_string_array(key)
            .and_then(|arr| arr.first().and_then(|s| s.parse().ok()))
    };
    let get_str = |key: &str| -> String {
        profile
            .get_string_array(key)
            .and_then(|arr| arr.first().map(|s| s.to_string()))
            .or_else(|| {
                profile
                    .raw()
                    .get(key)
                    .and_then(|v| v.as_str())
                    .map(|s| s.to_string())
            })
            .unwrap_or_default()
    };

    let (brand, material) = (get_str("filament_vendor"), get_str("filament_type"));
    let name = profile.name().unwrap_or("");
    FilamentSpecs {
        serial: serial_after(name, &brand, &material)
            .unwrap_or_else(|| crate::scraper::html_extractor::infer_serial(name)),
        brand,
        material,

        nozzle_temp_min: get_u16("nozzle_temperature_range_low"),
        nozzle_temp_max: get_u16("nozzle_temperature_range_high").map(|v| v.saturating_sub(20)),
        bed_temp_min: get_u16("cool_plate_temp"),
        bed_temp_max: get_u16("hot_plate_temp"),

        nozzle_temperature: get_u16("nozzle_temperature"),
        nozzle_temperature_initial_layer: get_u16("nozzle_temperature_initial_layer"),

        hot_plate_temp: get_u16("hot_plate_temp"),
        hot_plate_temp_initial_layer: get_u16("hot_plate_temp_initial_layer"),
        cool_plate_temp: get_u16("cool_plate_temp"),
        cool_plate_temp_initial_layer: get_u16("cool_plate_temp_initial_layer"),
        eng_plate_temp: get_u16("eng_plate_temp"),
        eng_plate_temp_initial_layer: get_u16("eng_plate_temp_initial_layer"),
        textured_plate_temp: get_u16("textured_plate_temp"),
        textured_plate_temp_initial_layer: get_u16("textured_plate_temp_initial_layer"),

        max_volumetric_speed: get_f32("filament_max_volumetric_speed"),
        filament_flow_ratio: get_f32("filament_flow_ratio"),
        pressure_advance: get_f32("pressure_advance"),

        fan_min_speed: get_u8("fan_min_speed"),
        fan_max_speed: get_u8("fan_max_speed"),
        overhang_fan_speed: get_u8("overhang_fan_speed"),
        close_fan_the_first_x_layers: get_u8("close_fan_the_first_x_layers"),
        additional_cooling_fan_speed: get_u8("additional_cooling_fan_speed"),
        fan_speed_percent: None,

        slow_down_layer_time: get_u8("slow_down_layer_time"),
        slow_down_min_speed: get_u16("slow_down_min_speed"),

        retraction_distance_mm: get_f32("filament_retraction_length"),
        retraction_speed_mm_s: get_u16("filament_retraction_speed"),
        deretraction_speed_mm_s: get_u16("filament_deretraction_speed"),

        bridge_speed: get_u16("filament_bridge_speed"),

        density_g_cm3: get_f32("filament_density"),
        diameter_mm: get_f32("filament_diameter"),
        temperature_vitrification: get_u16("temperature_vitrification"),
        filament_cost: get_f32("filament_cost"),

        max_speed_mm_s: None,

        source_url: "profile".to_string(),
        extraction_confidence: 1.0,
    }
}

/// Generate a fully-flattened filament profile from scraped specifications.
///
/// This is the core value function: it takes a `FilamentSpecs` (from the scraper)
/// and produces a complete `FilamentProfile` ready for installation into Bambu Studio.
///
/// Steps:
/// 1. Determine material type and look up the corresponding base profile
/// 2. Resolve the base profile's inheritance chain to get all ~139 fields
/// 3. Set identity fields (name, filament_id, inherits="")
/// 4. Apply scraped spec overrides (temperatures, speeds, etc.)
/// 5. Generate metadata (.info file content)
///
/// `existing_filament_id` — when `Some`, the supplied value is used for the
/// `filament_id` field instead of generating a fresh random one. Pass this when
/// generating multiple nozzle-size variants of the same physical filament so they
/// all share the same identifier, which is required for Bambu Studio to group them
/// correctly in the slicer UI.
///
/// Returns (profile, metadata, filename) tuple.
pub fn generate_profile(
    specs: &FilamentSpecs,
    registry: &ProfileRegistry,
    target_printer: Option<&str>,
    base_profile_override: Option<&str>,
    existing_filament_id: Option<String>,
) -> Result<(FilamentProfile, ProfileMetadata, String)> {
    let material = MaterialType::from_str(&specs.material);
    let default_base = base_profile_name(&material);
    let base_name = base_profile_override.unwrap_or(default_base);

    debug!(
        "Generating profile for {} {} (material={:?}, base={})",
        specs.brand, specs.serial, material, base_name
    );

    // 1. Find and resolve the base profile
    let base = registry.get_by_name(base_name).ok_or_else(|| {
        anyhow!(
            "Base profile '{}' not found in registry. Is Bambu Studio installed with system profiles?",
            base_name
        )
    })?;
    let mut profile = resolve_inheritance(base, registry)?;

    // 2. Set identity fields
    let printer = target_printer.unwrap_or("Bambu Lab H2C 0.4 nozzle");
    let profile_name = preset_name(&specs.brand, &specs.material, &specs.serial, printer);

    profile.set_string("name", profile_name.clone());
    profile.set_string("inherits", String::new()); // Fully flattened
    profile.set_string("from", "User".to_string());
    let filament_id = existing_filament_id.unwrap_or_else(generate_filament_id);
    profile.set_string("filament_id", filament_id.clone());
    profile.set_string("instantiation", "true".to_string());

    // 3. Set display identifier (single element matching profile name)
    profile.set_string_array("filament_settings_id", vec![profile_name.clone()]);

    // 4. Apply scraped spec overrides
    apply_specs_to_profile(&mut profile, specs);

    // 5. Clamp nozzle-dependent settings to what the target hot end can
    //    physically do. Scraped/AI specs describe the filament and are almost
    //    always quoted for a 0.4 mm nozzle, so a 0.2 mm profile would otherwise
    //    inherit a volumetric flow it can never reach.
    if let Some(diameter) = parse_nozzle_diameter(printer) {
        for adjustment in apply_nozzle_limits(&mut profile, diameter) {
            debug!(
                "Nozzle limit ({}mm): {} {} -> {}",
                diameter, adjustment.field, adjustment.from, adjustment.to
            );
        }
    }

    // 6. Apply compatibility defaults for fields required by newer Bambu Studio
    //    versions that may be absent from older system profile installations.
    apply_compat_defaults(&mut profile);

    // 7. Set compatible_printers to the target printer (e.g.
    //    "Bambu Lab H2C 0.4 nozzle"). This matches what Bambu Studio itself
    //    writes for user profiles and ensures the filament shows up under the
    //    correct printer in the UI instead of being marked as compatible with
    //    no printer at all.
    profile.set_string_array("compatible_printers", vec![printer.to_string()]);

    // 8. Detect BS paths once and reuse for both the version stamp and the
    //    metadata below. `.ok()` here means the version stamp is best-effort:
    //    if BS isn't installed we still generate a valid profile, just without
    //    the schema version field (BS re-stamps it on save anyway).
    let paths = BambuPaths::detect().ok();

    // Ensure the profile carries a `version` field. Bambu Studio stamps this
    // onto every user profile it saves (schema/format marker like "2.7.0.7"),
    // and imports without it can occasionally fail on newer BS builds. If the
    // base already provided one via inheritance we keep it; otherwise fall
    // back to the installed Bambu Studio's own version from `system/BBL.json`.
    if !profile.raw().contains_key("version") {
        if let Some(v) = paths.as_ref().and_then(|p| p.bambu_studio_version()) {
            profile.set_string("version", v);
        }
    }

    // 9. Generate metadata
    // user_id comes from BambuPaths.preset_folder in the calling context
    let user_id = paths
        .as_ref()
        .and_then(|p| p.preset_folder.clone())
        .unwrap_or_default();

    // An empty setting_id is what makes Bambu Studio upload the preset; the
    // cloud assigns the real id. See profile::sync.
    let metadata = super::sync::metadata_for_new(user_id);

    // 10. Generate filename
    let filename = format!("{}.json", preset_file_stem(&profile_name));

    debug!(
        "Generated profile '{}' with {} fields (base: {})",
        profile_name,
        profile.field_count(),
        base_name
    );

    Ok((profile, metadata, filename))
}

/// Apply compatibility fallback defaults for fields required by Bambu Studio 2.x.
///
/// Bambu Studio 2.x added several fields to `fdm_filament_common` that are absent
/// from older installations. If a user generates a profile against an older install
/// (or against system profiles that pre-date 2.x) these fields will be missing and
/// BS will reject the profile on import.
///
/// **Priority order** (highest → lowest):
/// 1. Values resolved from the installed system profile chain (set in step 1 of
///    `generate_profile` via `resolve_inheritance`).
/// 2. Values written by `apply_specs_to_profile` (scraped spec overrides).
/// 3. The defaults in this function — only applied when the key is absent.
///
/// ### Forward-compatibility
/// Most new fields added in future Bambu Studio versions are handled **automatically**
/// through two other mechanisms:
/// - Non-nil new fields in `fdm_filament_common` come through the ancestor merge in
///   `resolve_inheritance`.
/// - Nil-placeholder new fields in `fdm_filament_common` are preserved by the
///   nil-preservation pass in `resolve_inheritance`.
///
/// Add an entry here **only** when a required field is completely absent from all
/// levels of a system profile chain (i.e. it was back-ported as a new top-level
/// requirement without a corresponding entry in older `fdm_filament_common` files).
fn apply_compat_defaults(profile: &mut FilamentProfile) {
    use serde_json::{json, Value};

    // Fields added in Bambu Studio 2.x that may not appear in older system
    // profiles. Values match the defaults shipped with BS 2.7.
    let defaults = [
        ("default_filament_colour", json!([""])),
        ("enable_overhang_bridge_fan", json!(["1"])),
        ("enable_pressure_advance", json!(["0"])),
        ("filament_change_length_nc", json!(["4"])),
        ("filament_notes", Value::String(String::new())),
        ("filament_wipe", json!(["1", "1"])),
        ("first_x_layer_fan_speed", json!(["0"])),
        ("first_x_layer_part_fan_speed", json!(["0"])),
    ];

    for (key, value) in defaults {
        if !profile.raw().contains_key(key) {
            profile.raw_mut().insert(key.to_string(), value);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn preset(value: serde_json::Value) -> FilamentProfile {
        FilamentProfile::from_map(value.as_object().unwrap().clone())
    }

    /// `apply_spec_edits` for a preset without a parent.
    fn edit(
        profile: &mut FilamentProfile,
        opened: &FilamentSpecs,
        edited: &FilamentSpecs,
        nozzle: Option<f32>,
    ) -> Result<bool, String> {
        let read = FilamentProfile::from_map(profile.raw().clone());
        apply_spec_edits(profile, &read, opened, edited, nozzle)
    }

    #[test]
    fn a_slash_in_a_name_stays_out_of_the_file_name() {
        let name = super::preset_name("Acme", "PLA/PHA", "Red", "Bambu Lab H2D 0.4 nozzle");
        assert_eq!(name, "Acme PLA/PHA Red @Bambu Lab H2D 0.4 nozzle");
        assert_eq!(
            super::preset_file_stem(&name),
            "Acme PLA_PHA Red @Bambu Lab H2D 0.4 nozzle"
        );
        // A second printer's variant still finds the first one's file.
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("Acme PLA_PHA Red @X.json"),
            r#"{"name":"Acme PLA/PHA Red @X","filament_id":"P1234567"}"#,
        )
        .unwrap();
        let id = super::find_existing_filament_id("Acme", "PLA/PHA", "Red", dir.path());
        assert_eq!(id.as_deref(), Some("P1234567"));
    }

    #[test]
    fn saving_specs_writes_only_what_changed() {
        let before = json!({
            "name": "My own name @Bambu Lab H2D 0.4 nozzle",
            "filament_vendor": ["Acme"],
            "filament_type": ["PETG"],
            "nozzle_temperature": ["245", "255"],
            "nozzle_temperature_range_high": ["270", "270"],
            "hot_plate_temp": ["60", "60"],
            "hot_plate_temp_initial_layer": ["65", "65"],
            "filament_max_volumetric_speed": ["0.5", "90", "1"],
            "filament_flow_ratio": ["0.954", "1.05", "1"],
            "filament_cost": ["20"],
        });
        let preset = || FilamentProfile::from_map(before.as_object().unwrap().clone());
        let shown = extract_specs_from_profile(&preset());

        let mut same = preset();
        assert!(!edit(&mut same, &shown, &shown, Some(0.4)).unwrap());
        assert_eq!(same.raw(), preset().raw());

        let mut edited = preset();
        let mut specs = shown.clone();
        specs.filament_cost = Some(24.5);
        specs.nozzle_temperature = Some(250);
        assert!(edit(&mut edited, &shown, &specs, Some(0.4)).unwrap());
        let mut expected = before.clone();
        expected["filament_cost"] = json!(["24.5"]);
        expected["nozzle_temperature"] = json!(["250", "255"]);
        // Nothing is added either, such as a first-layer temperature.
        assert_eq!(edited.raw(), expected.as_object().unwrap());

        // Emptied fields are left as they are.
        let mut cleared = preset();
        specs = shown.clone();
        specs.hot_plate_temp = None;
        specs.hot_plate_temp_initial_layer = None;
        specs.material = String::new();
        assert!(!edit(&mut cleared, &shown, &specs, Some(0.4)).unwrap());
        assert_eq!(cleared.raw(), preset().raw());

        // What was changed while the form was open stays.
        let mut meanwhile = preset();
        meanwhile
            .raw_mut()
            .insert("nozzle_temperature".into(), json!(["231", "231"]));
        specs = shown.clone();
        specs.filament_cost = Some(24.5);
        assert!(edit(&mut meanwhile, &shown, &specs, Some(0.4)).unwrap());
        assert_eq!(meanwhile.raw()["nozzle_temperature"], json!(["231", "231"]));
        assert_eq!(meanwhile.raw()["filament_cost"], json!(["24.5"]));

        // A new flow is still kept within what the nozzle can melt, and a
        // new brand renames the preset.
        let mut fast = preset();
        specs = shown.clone();
        specs.max_volumetric_speed = Some(500.0);
        specs.brand = "Other".into();
        assert!(edit(&mut fast, &shown, &specs, Some(0.4)).unwrap());
        let cap = crate::profile::nozzle::max_volumetric_speed_cap(0.4);
        assert_eq!(
            fast.raw()["filament_max_volumetric_speed"],
            json!([decimal(cap), "90", "1"])
        );
        assert!(fast.name().unwrap().starts_with("Other PETG"));
        assert!(fast.name().unwrap().ends_with(" @Bambu Lab H2D 0.4 nozzle"));
    }

    /// The preset lists its variants in another order than its parent, and
    /// leaves one value to it.
    #[test]
    fn an_edit_goes_to_the_variant_it_was_shown_for() {
        let read = preset(json!({
            "filament_extruder_variant": ["Standard", "High Flow"],
            "nozzle_temperature": ["220", "230"],
            "filament_flow_ratio": ["0.98", "0.95"],
            "filament_cost": ["20"],
        }));
        let own = preset(json!({
            "filament_extruder_variant": ["High Flow", "Standard"],
            "nozzle_temperature": ["230", "220"],
            "filament_flow_ratio": ["nil", "nil"],
        }));
        let edited = |key: &str, new: &str| with_first_value(&own, &read, &read, key, new).unwrap();
        assert_eq!(
            edited("nozzle_temperature", "225"),
            Some(json!(["230", "225"]))
        );
        // The specs form shows the file's own first value.
        let typed = |own: &FilamentProfile, key: &str, new: &str| {
            with_first_value(own, &read, own, key, new).unwrap()
        };
        assert_eq!(
            typed(&own, "nozzle_temperature", "235"),
            Some(json!(["235", "220"]))
        );
        // The other variant keeps taking its parent's value.
        assert_eq!(
            edited("filament_flow_ratio", "0.97"),
            Some(json!(["nil", "0.97"]))
        );
        assert_eq!(edited("filament_cost", "25"), Some(json!(["25"])));
        assert_eq!(edited("filament_density", "1.2"), None);

        // The same value for both is still changed for both.
        let same = preset(json!({
            "filament_extruder_variant": ["Standard", "High Flow"],
            "nozzle_temperature": ["220", "220"],
        }));
        assert_eq!(
            with_first_value(&same, &same, &same, "nozzle_temperature", "225").unwrap(),
            Some(json!(["225", "225"]))
        );
        // Its parent can't be read: two "nil" say nothing about being equal.
        assert_eq!(
            with_first_value(&own, &own, &own, "filament_flow_ratio", "0.97").unwrap(),
            Some(json!(["0.97", "nil"]))
        );
        let retraction = preset(json!({"filament_retraction_length": ["nil", "nil"]}));
        assert_eq!(
            typed(&retraction, "filament_retraction_length", "0.8"),
            Some(json!(["0.8", "0.8"]))
        );

        // The parent has one value for two nozzles: nothing is cut off.
        let short = preset(json!({
            "filament_extruder_variant": ["Standard", "High Flow"],
            "filament_flow_ratio": ["0.98"],
        }));
        let two = preset(json!({"filament_flow_ratio": ["1.01", "1.02"]}));
        assert!(with_first_value(&two, &short, &two, "filament_flow_ratio", "1.03").is_err());

        // The file lists only the other variant: the form changes that one,
        // and advice about the first has no place to go.
        let only = preset(json!({
            "filament_extruder_variant": ["High Flow"],
            "nozzle_temperature": ["260"],
        }));
        assert_eq!(
            typed(&only, "nozzle_temperature", "225"),
            Some(json!(["225"]))
        );
        let refused = with_first_value(&only, &read, &read, "nozzle_temperature", "225");
        assert!(refused.unwrap_err().contains("Standard nozzle"));
    }

    /// Each nozzle's value comes from the parent; the form shows a blank.
    #[test]
    fn a_typed_value_leaves_the_other_nozzles_inherited_one() {
        let read = preset(json!({
            "filament_extruder_variant": ["Standard", "High Flow"],
            "filament_max_volumetric_speed": ["8", "20"],
            "slow_down_min_speed": ["10", "15"],
        }));
        for (own, saved) in [
            (
                json!({"filament_max_volumetric_speed": ["nil", "nil"]}),
                json!(["10", "nil"]),
            ),
            (json!({}), json!(["10", "nil"])),
        ] {
            let mut profile = preset(own);
            let opened = extract_specs_from_profile(&profile);
            let mut specs = opened.clone();
            specs.max_volumetric_speed = Some(10.0);
            assert!(apply_spec_edits(&mut profile, &read, &opened, &specs, None).unwrap());
            assert_eq!(profile.raw()["filament_max_volumetric_speed"], saved);
        }
        // Bambu Studio drops a preset with "nil" here.
        let none = preset(json!({}));
        assert_eq!(
            with_first_value(&none, &read, &none, "slow_down_min_speed", "12"),
            Ok(Some(json!(["12", "15"])))
        );
    }

    #[test]
    fn a_fourth_decimal_is_kept() {
        assert_eq!(decimal(0.9555), "0.9555");
        assert_eq!(decimal(0.98 - 0.02), "0.96");
        assert_eq!(decimal(129.99), "129.99");
        assert_eq!(decimal(1234.56), "1234.56");
        assert_eq!(decimal(1200.0), "1200");
        let opened = extract_specs_from_profile(&preset(json!({"pressure_advance": ["0.0204"]})));
        let mut specs = opened.clone();
        specs.pressure_advance = Some(0.0201);
        assert_eq!(
            edited_fields(&opened, &specs),
            [("pressure_advance", "0.0201".to_string())]
        );
    }

    #[test]
    fn a_new_preset_takes_the_diameter_when_it_is_known() {
        let base = json!({"filament_diameter": ["2.85"]});
        let specs = |diameter: Option<f32>| {
            let empty = preset(json!({}));
            let mut specs = extract_specs_from_profile(&empty);
            specs.diameter_mm = diameter;
            specs
        };
        let mut profile = preset(base.clone());
        apply_specs_to_profile(&mut profile, &specs(None));
        assert_eq!(profile.raw()["filament_diameter"], json!(["2.85"]));
        apply_specs_to_profile(&mut profile, &specs(Some(1.75)));
        assert_eq!(profile.raw()["filament_diameter"], json!(["1.75"]));
    }

    /// Every field of the specs form reaches the preset and is read back.
    #[test]
    fn every_edited_spec_is_written_and_read_back() {
        let specs: FilamentSpecs = serde_json::from_value(json!({
            "serial": "", "brand": "Acme", "material": "PETG",
            "nozzle_temp_min": 201, "nozzle_temp_max": 202,
            "bed_temp_min": 57, "bed_temp_max": 55,
            "nozzle_temperature": 203, "nozzle_temperature_initial_layer": 204,
            "hot_plate_temp": 55, "hot_plate_temp_initial_layer": 56,
            "cool_plate_temp": 57, "cool_plate_temp_initial_layer": 58,
            "eng_plate_temp": 59, "eng_plate_temp_initial_layer": 60,
            "textured_plate_temp": 61, "textured_plate_temp_initial_layer": 62,
            "max_volumetric_speed": 11.5, "filament_flow_ratio": 0.954,
            "pressure_advance": 0.021,
            "fan_min_speed": 21, "fan_max_speed": 22, "overhang_fan_speed": 23,
            "close_fan_the_first_x_layers": 4, "additional_cooling_fan_speed": 25,
            "slow_down_layer_time": 6, "slow_down_min_speed": 17,
            "retraction_distance_mm": 0.8, "retraction_speed_mm_s": 31,
            "deretraction_speed_mm_s": 32, "bridge_speed": 33,
            "density_g_cm3": 1.27, "diameter_mm": 1.7,
            "temperature_vitrification": 64, "filament_cost": 24.5,
            "source_url": "profile", "extraction_confidence": 1.0,
        }))
        .unwrap();
        let empty = FilamentProfile::from_map(serde_json::Map::new());
        let opened = extract_specs_from_profile(&empty);
        let mut profile = empty;
        assert!(edit(&mut profile, &opened, &specs, None).unwrap());
        let read = |specs: &FilamentSpecs| serde_json::to_value(specs).unwrap();
        let (mut back, mut sent) = (read(&extract_specs_from_profile(&profile)), read(&specs));
        for specs in [&mut back, &mut sent] {
            // Read from the name, which this preset starts without.
            specs.as_object_mut().unwrap().remove("serial");
        }
        assert_eq!(back, sent);
        assert_eq!(profile.raw()["filament_diameter"], json!(["1.7"]));
    }

    #[test]
    fn a_rename_keeps_the_parts_changed_meanwhile() {
        let preset = |name: &str, material: &str| {
            let map =
                json!({"name": name, "filament_vendor": ["Acme"], "filament_type": [material]});
            FilamentProfile::from_map(map.as_object().unwrap().clone())
        };
        let opened = extract_specs_from_profile(&preset("Acme PLA Basic @X", "PLA"));
        let mut specs = opened.clone();
        specs.brand = "Other".into();
        let mut profile = preset("Acme PLA Matte @X", "PETG");
        assert!(edit(&mut profile, &opened, &specs, None).unwrap());
        assert_eq!(profile.name(), Some("Other PETG Matte @X"));

        // A new serial counts, also with the material emptied.
        let mut specs = opened.clone();
        specs.serial = "Silk".into();
        specs.material = String::new();
        let mut profile = preset("Acme PLA Basic @X", "PLA");
        assert!(edit(&mut profile, &opened, &specs, None).unwrap());
        assert_eq!(profile.name(), Some("Acme PLA Silk @X"));
    }

    #[test]
    fn a_rename_never_repeats_the_material() {
        for (vendor, material, name, renamed) in [
            (
                "Acme",
                "PPS-CF",
                "Acme PPS-CF Pro @X",
                "Other PPS-CF Pro @X",
            ),
            (
                "Bambu Lab",
                "PET-CF",
                "Bambu Lab PET-CF Basic @X",
                "Other PET-CF Basic @X",
            ),
            ("Acme", "PETG-GF", "Acme PETG-GF @X", "Other PETG-GF @X"),
            ("Acme", "PLA", "Acme PLA @X", "Other PLA @X"),
            // Not built from its material, "PLA".
            ("Acme", "PLA", "Acme PLA+ Matte @X", "Other PLA Matte @X"),
        ] {
            let mut profile = preset(json!({
                "name": name, "filament_vendor": [vendor], "filament_type": [material],
            }));
            let opened = extract_specs_from_profile(&profile);
            let mut specs = opened.clone();
            specs.brand = "Other".into();
            assert!(edit(&mut profile, &opened, &specs, None).unwrap());
            assert_eq!(profile.name(), Some(renamed));
        }
    }

    #[test]
    fn a_serial_that_cant_be_saved_is_refused() {
        let own = json!({"name": "Bambu PLA Basic @X - mine", "inherits": "Bambu PLA Basic @X"});
        let opened = extract_specs_from_profile(&preset(own.clone()));
        let mut specs = opened.clone();
        specs.serial = "Matte".into();
        assert!(edit(&mut preset(own.clone()), &opened, &specs, None).is_err());
        specs.brand = "Bambu".into();
        assert!(edit(&mut preset(own.clone()), &opened, &specs, None).is_err());

        specs.material = "PLA".into();
        let mut profile = preset(own.clone());
        assert!(edit(&mut profile, &opened, &specs, None).unwrap());
        assert_eq!(profile.name(), Some("Bambu PLA Matte @X - mine"));

        // Other edits of such a preset are saved.
        let mut specs = opened.clone();
        specs.filament_cost = Some(24.5);
        assert!(edit(&mut preset(own), &opened, &specs, None).unwrap());
    }

    #[test]
    fn compat_defaults_added_when_fields_absent() {
        let mut profile = FilamentProfile::from_map(serde_json::Map::new());
        apply_compat_defaults(&mut profile);

        for key in &[
            "default_filament_colour",
            "enable_overhang_bridge_fan",
            "enable_pressure_advance",
            "filament_change_length_nc",
            "filament_notes",
            "filament_wipe",
            "first_x_layer_fan_speed",
            "first_x_layer_part_fan_speed",
        ] {
            assert!(
                profile.raw().contains_key(*key),
                "compat default for '{}' should be present",
                key
            );
        }

        assert_eq!(profile.raw()["enable_pressure_advance"], json!(["0"]));
        assert_eq!(profile.raw()["filament_wipe"], json!(["1", "1"]));
        assert_eq!(profile.raw()["first_x_layer_fan_speed"], json!(["0"]));
    }

    #[test]
    fn compat_defaults_do_not_overwrite_system_or_spec_values() {
        let mut profile = FilamentProfile::from_json(
            r#"{"enable_pressure_advance": ["1"], "filament_wipe": ["0", "0"]}"#,
        )
        .unwrap();

        apply_compat_defaults(&mut profile);

        // Pre-existing values must not be touched
        assert_eq!(
            profile.raw()["enable_pressure_advance"],
            json!(["1"]),
            "system profile value must not be overwritten by compat default"
        );
        assert_eq!(
            profile.raw()["filament_wipe"],
            json!(["0", "0"]),
            "spec-derived value must not be overwritten by compat default"
        );
    }

    #[test]
    fn generated_metadata_is_new_to_bambu_studio() {
        let mut registry = ProfileRegistry::new();
        registry.insert(
            FilamentProfile::from_json(r#"{"name":"fdm_filament_pla","filament_type":["PLA"]}"#)
                .unwrap(),
        );
        let specs = FilamentSpecs {
            brand: "Acme".into(),
            material: "PLA".into(),
            ..Default::default()
        };

        let (_profile, meta, _filename) = generate_profile(
            &specs,
            &registry,
            Some("Bambu Lab X1 Carbon 0.4 nozzle"),
            None,
            None,
        )
        .unwrap();

        assert_eq!(
            meta.setting_id, "",
            "Bambu Studio only uploads a preset whose setting_id is empty"
        );
        assert_eq!(meta.sync_info, "");
        assert_eq!(meta.base_id, "");
    }
}

/// Check if Bambu Studio is currently running.
///
/// Uses platform-specific process detection:
/// - macOS/Linux: `pgrep -x`, the process name only. With `-f` any process
///   with "BambuStudio" in its arguments counted, such as an editor or a
///   `tail` with a file from Bambu Studio's folder open.
/// - Windows: `tasklist /FI` filtering for BambuStudio.exe
///
/// This is a lightweight check using std::process::Command to avoid
/// adding the heavyweight sysinfo dependency.
#[cfg(target_os = "macos")]
pub fn is_bambu_studio_running() -> bool {
    std::process::Command::new("pgrep")
        .arg("-x")
        .arg("BambuStudio")
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .map(|s| s.success())
        .unwrap_or(false)
}

/// Check if Bambu Studio is currently running on Windows.
///
/// Uses `tasklist` to search for both possible process names.
#[cfg(target_os = "windows")]
pub fn is_bambu_studio_running() -> bool {
    for exe_name in &["BambuStudio.exe", "bambu-studio.exe"] {
        if let Ok(output) = process_command::new_command("tasklist")
            .args(["/FI", &format!("IMAGENAME eq {}", exe_name), "/NH"])
            .output()
        {
            let stdout = String::from_utf8_lossy(&output.stdout);
            if stdout.contains(exe_name) {
                return true;
            }
        }
    }
    false
}

#[cfg(target_os = "linux")]
pub fn is_bambu_studio_running() -> bool {
    std::process::Command::new("pgrep")
        .arg("-x")
        // Bambu Studio names its main thread, and so its process, bambustu_main.
        .arg("bambu-studio|BambuStudio|bambustu_main")
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .map(|s| s.success())
        .unwrap_or(false)
}

#[cfg(not(any(target_os = "macos", target_os = "windows", target_os = "linux")))]
pub fn is_bambu_studio_running() -> bool {
    false
}
