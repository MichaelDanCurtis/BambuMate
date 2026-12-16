use leptos::prelude::*;
use wasm_bindgen_futures::spawn_local;

use crate::commands::FilamentSpecs;
use crate::commands::{self, TargetPrinterOptions};
use crate::components::patterns::{StateKind, StateText};

pub const PRINTER_OPTIONS: &[&str] = &[
    "Bambu Lab H2C 0.4 nozzle",
    "Bambu Lab H2D 0.4 nozzle",
    "Bambu Lab X1 Carbon 0.2 nozzle",
    "Bambu Lab X1 Carbon 0.4 nozzle",
    "Bambu Lab X1 Carbon 0.6 nozzle",
    "Bambu Lab X1 Carbon 0.8 nozzle",
    "Bambu Lab X1E 0.4 nozzle",
    "Bambu Lab P1P 0.4 nozzle",
    "Bambu Lab P1S 0.4 nozzle",
    "Bambu Lab A1 0.4 nozzle",
    "Bambu Lab A1 mini 0.4 nozzle",
];

/// What the editor hands back when the user confirms.
#[derive(Debug, Clone)]
pub struct GenerateRequest {
    /// Specs as edited in the form.
    pub specs: FilamentSpecs,
    /// One target printer label per selected nozzle size.
    pub printers: Vec<String>,
    /// When true, ask the AI to review nozzle-dependent settings for each
    /// selected nozzle before generating.
    pub ai_tune_per_nozzle: bool,
}

/// `value` with up to four decimals and no trailing zeros. A preset's 0.954
/// flow or 0.5 mm³/s must come back from the form as it went in.
fn decimal(value: f32) -> String {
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

#[component]
pub fn SpecsEditor(
    specs: FilamentSpecs,
    #[prop(into)] on_generate: Callback<GenerateRequest>,
    #[prop(into)] on_cancel: Callback<()>,
    #[prop(default = "Generate Profile")] action_label: &'static str,
    #[prop(default = "Back")] cancel_label: &'static str,
    #[prop(default = true)] show_printer: bool,
    #[prop(default = true)] fill_defaults: bool,
    /// What Reset goes back to, when that isn't `specs`: the user is returning
    /// to values they already edited. Those are shown exactly as they left them.
    #[prop(optional_no_strip)]
    reset_to: Option<FilamentSpecs>,
    /// The action is running: the form can't be changed, left or started again.
    #[prop(into, default = false.into())]
    busy: Signal<bool>,
) -> impl IntoView {
    // Optionally fill in derived defaults
    let returning = reset_to.is_some();
    // Which plates the source left out, so that the form fills them.
    let source = plates(reset_to.as_ref().unwrap_or(&specs));
    let source_first = first_layers(reset_to.as_ref().unwrap_or(&specs));
    let filled_plates = move |s: &FilamentSpecs| {
        let range = plates_from_bed_range(s.bed_temp_min, s.bed_temp_max);
        let shown = plates(s);
        std::array::from_fn(|i| range[i].filter(|_| source[i].is_none() && shown[i] == range[i]))
    };
    let mut specs = specs;
    let mut original = reset_to.unwrap_or_else(|| specs.clone());
    if fill_defaults {
        original.fill_derived_defaults();
        if !returning {
            specs.fill_derived_defaults();
        }
    }

    // Printer selector
    let fallback_target_printers = commands::default_target_printer_options();
    let (target_printer_options, set_target_printer_options) =
        signal::<TargetPrinterOptions>(fallback_target_printers.clone());
    let (selected_printer_model, set_selected_printer_model) =
        signal(fallback_target_printers.default_printer_model.clone());
    let (selected_nozzle_sizes, set_selected_nozzle_sizes) =
        signal::<Vec<String>>(vec![fallback_target_printers.default_nozzle_size.clone()]);
    // Opt-in AI review of nozzle-dependent settings (one call per nozzle size).
    let (ai_tune_per_nozzle, set_ai_tune_per_nozzle) = signal(false);

    if show_printer {
        Effect::new(move |_| {
            spawn_local(async move {
                if let Ok(options) = commands::list_target_printer_options().await {
                    // The editor can be closed (Back, Generate) before the
                    // options arrive; its signals are gone by then.
                    let (Some(current_printer), Some(current_nozzles)) = (
                        selected_printer_model.try_get_untracked(),
                        selected_nozzle_sizes.try_get_untracked(),
                    ) else {
                        return;
                    };

                    if !options
                        .printer_models
                        .iter()
                        .any(|printer| printer == &current_printer)
                    {
                        set_selected_printer_model.set(options.default_printer_model.clone());
                    }

                    // Keep nozzles that are still valid; fall back to default if none remain.
                    let valid_nozzles: Vec<String> = current_nozzles
                        .into_iter()
                        .filter(|n| options.nozzle_sizes.contains(n))
                        .collect();
                    if valid_nozzles.is_empty() {
                        set_selected_nozzle_sizes.set(vec![options.default_nozzle_size.clone()]);
                    } else {
                        set_selected_nozzle_sizes.set(valid_nozzles);
                    }

                    set_target_printer_options.set(options);
                }
            });
        });
    }

    // Identity signals
    let (serial, set_serial) = signal(specs.serial.clone());
    let (brand, set_brand) = signal(specs.brand.clone());
    let (material, set_material) = signal(specs.material.clone());

    // Temperature signals
    let (nozzle_temp_min, set_nozzle_temp_min) = signal(
        specs
            .nozzle_temp_min
            .map(|v| v.to_string())
            .unwrap_or_default(),
    );
    let (nozzle_temp_max, set_nozzle_temp_max) = signal(
        specs
            .nozzle_temp_max
            .map(|v| v.to_string())
            .unwrap_or_default(),
    );
    let (bed_temp_min, set_bed_temp_min) = signal(
        specs
            .bed_temp_min
            .map(|v| v.to_string())
            .unwrap_or_default(),
    );
    let (bed_temp_max, set_bed_temp_max) = signal(
        specs
            .bed_temp_max
            .map(|v| v.to_string())
            .unwrap_or_default(),
    );
    let (nozzle_temperature, set_nozzle_temperature) = signal(
        specs
            .nozzle_temperature
            .map(|v| v.to_string())
            .unwrap_or_default(),
    );
    let (nozzle_temperature_initial_layer, set_nozzle_temperature_initial_layer) = signal(
        specs
            .nozzle_temperature_initial_layer
            .map(|v| v.to_string())
            .unwrap_or_default(),
    );
    let (hot_plate_temp, set_hot_plate_temp) = signal(
        specs
            .hot_plate_temp
            .map(|v| v.to_string())
            .unwrap_or_default(),
    );
    let (cool_plate_temp, set_cool_plate_temp) = signal(
        specs
            .cool_plate_temp
            .map(|v| v.to_string())
            .unwrap_or_default(),
    );
    let (eng_plate_temp, set_eng_plate_temp) = signal(
        specs
            .eng_plate_temp
            .map(|v| v.to_string())
            .unwrap_or_default(),
    );
    let (textured_plate_temp, set_textured_plate_temp) = signal(
        specs
            .textured_plate_temp
            .map(|v| v.to_string())
            .unwrap_or_default(),
    );

    // Speed/Flow signals
    let (max_volumetric_speed, set_max_volumetric_speed) =
        signal(specs.max_volumetric_speed.map(decimal).unwrap_or_default());
    let (filament_flow_ratio, set_filament_flow_ratio) =
        signal(specs.filament_flow_ratio.map(decimal).unwrap_or_default());
    let (pressure_advance, set_pressure_advance) =
        signal(specs.pressure_advance.map(decimal).unwrap_or_default());
    let (max_speed_mm_s, set_max_speed_mm_s) = signal(
        specs
            .max_speed_mm_s
            .map(|v| v.to_string())
            .unwrap_or_default(),
    );

    // Fan/Cooling signals
    let (fan_min_speed, set_fan_min_speed) = signal(
        specs
            .fan_min_speed
            .map(|v| v.to_string())
            .unwrap_or_default(),
    );
    let (fan_max_speed, set_fan_max_speed) = signal(
        specs
            .fan_max_speed
            .map(|v| v.to_string())
            .unwrap_or_default(),
    );
    let (overhang_fan_speed, set_overhang_fan_speed) = signal(
        specs
            .overhang_fan_speed
            .map(|v| v.to_string())
            .unwrap_or_default(),
    );
    let (close_fan_first_layers, set_close_fan_first_layers) = signal(
        specs
            .close_fan_the_first_x_layers
            .map(|v| v.to_string())
            .unwrap_or_default(),
    );
    let (additional_cooling_fan_speed, set_additional_cooling_fan_speed) = signal(
        specs
            .additional_cooling_fan_speed
            .map(|v| v.to_string())
            .unwrap_or_default(),
    );
    let (slow_down_layer_time, set_slow_down_layer_time) = signal(
        specs
            .slow_down_layer_time
            .map(|v| v.to_string())
            .unwrap_or_default(),
    );
    let (slow_down_min_speed, set_slow_down_min_speed) = signal(
        specs
            .slow_down_min_speed
            .map(|v| v.to_string())
            .unwrap_or_default(),
    );

    // Retraction signals
    let (retraction_distance_mm, set_retraction_distance_mm) = signal(
        specs
            .retraction_distance_mm
            .map(decimal)
            .unwrap_or_default(),
    );
    let (retraction_speed_mm_s, set_retraction_speed_mm_s) = signal(
        specs
            .retraction_speed_mm_s
            .map(|v| v.to_string())
            .unwrap_or_default(),
    );
    let (deretraction_speed_mm_s, set_deretraction_speed_mm_s) = signal(
        specs
            .deretraction_speed_mm_s
            .map(|v| v.to_string())
            .unwrap_or_default(),
    );

    // Physical signals
    let (density_g_cm3, set_density_g_cm3) =
        signal(specs.density_g_cm3.map(decimal).unwrap_or_default());
    let (diameter_mm, set_diameter_mm) = signal(specs.diameter_mm.map(decimal).unwrap_or_default());
    let (filament_cost, set_filament_cost) =
        signal(specs.filament_cost.map(decimal).unwrap_or_default());
    let (temperature_vitrification, set_temperature_vitrification) = signal(
        specs
            .temperature_vitrification
            .map(|v| v.to_string())
            .unwrap_or_default(),
    );

    // A changed bed range carries over to the plates the form had filled from
    // it. A plate with a temperature of its own stays.
    let filled: StoredValue<Plates> = StoredValue::new(filled_plates(&specs));
    let number = |t: ReadSignal<String>| t.get_untracked().trim().parse::<u16>().ok();
    let follow_bed_range = move || {
        let range = plates_from_bed_range(number(bed_temp_min), number(bed_temp_max));
        let fields = [
            (hot_plate_temp, set_hot_plate_temp),
            (eng_plate_temp, set_eng_plate_temp),
            (cool_plate_temp, set_cool_plate_temp),
            (textured_plate_temp, set_textured_plate_temp),
        ];
        let shown = fields.map(|(plate, _)| number(plate));
        let moved = filled.try_update_value(|filled| move_filled(filled, shown, range));
        for ((_, set_plate), to) in fields.into_iter().zip(moved.unwrap_or_default()) {
            if let Some(to) = to {
                set_plate.set(to.to_string());
            }
        }
    };

    // A plate the user types in is theirs, also when they go back to the
    // value it had before leaving the field, which is no change to a browser.
    let note_typed = move || {
        let shown = [
            hot_plate_temp,
            eng_plate_temp,
            cool_plate_temp,
            textured_plate_temp,
        ]
        .map(number);
        filled.try_update_value(|filled| move_filled(filled, shown, *filled));
    };

    // Why the form can't be used as it is.
    let (input_error, set_input_error) = signal::<Option<String>>(None);

    // Reset handler
    let given = original.clone();
    let do_reset = move |_| {
        let o = &original;
        set_serial.set(o.serial.clone());
        set_brand.set(o.brand.clone());
        set_material.set(o.material.clone());
        set_nozzle_temp_min.set(o.nozzle_temp_min.map(|v| v.to_string()).unwrap_or_default());
        set_nozzle_temp_max.set(o.nozzle_temp_max.map(|v| v.to_string()).unwrap_or_default());
        set_bed_temp_min.set(o.bed_temp_min.map(|v| v.to_string()).unwrap_or_default());
        set_bed_temp_max.set(o.bed_temp_max.map(|v| v.to_string()).unwrap_or_default());
        set_nozzle_temperature.set(
            o.nozzle_temperature
                .map(|v| v.to_string())
                .unwrap_or_default(),
        );
        set_nozzle_temperature_initial_layer.set(
            o.nozzle_temperature_initial_layer
                .map(|v| v.to_string())
                .unwrap_or_default(),
        );
        set_hot_plate_temp.set(o.hot_plate_temp.map(|v| v.to_string()).unwrap_or_default());
        set_cool_plate_temp.set(o.cool_plate_temp.map(|v| v.to_string()).unwrap_or_default());
        set_eng_plate_temp.set(o.eng_plate_temp.map(|v| v.to_string()).unwrap_or_default());
        set_textured_plate_temp.set(
            o.textured_plate_temp
                .map(|v| v.to_string())
                .unwrap_or_default(),
        );
        set_max_volumetric_speed.set(o.max_volumetric_speed.map(decimal).unwrap_or_default());
        set_filament_flow_ratio.set(o.filament_flow_ratio.map(decimal).unwrap_or_default());
        set_pressure_advance.set(o.pressure_advance.map(decimal).unwrap_or_default());
        set_max_speed_mm_s.set(o.max_speed_mm_s.map(|v| v.to_string()).unwrap_or_default());
        set_fan_min_speed.set(o.fan_min_speed.map(|v| v.to_string()).unwrap_or_default());
        set_fan_max_speed.set(o.fan_max_speed.map(|v| v.to_string()).unwrap_or_default());
        set_overhang_fan_speed.set(
            o.overhang_fan_speed
                .map(|v| v.to_string())
                .unwrap_or_default(),
        );
        set_close_fan_first_layers.set(
            o.close_fan_the_first_x_layers
                .map(|v| v.to_string())
                .unwrap_or_default(),
        );
        set_additional_cooling_fan_speed.set(
            o.additional_cooling_fan_speed
                .map(|v| v.to_string())
                .unwrap_or_default(),
        );
        set_slow_down_layer_time.set(
            o.slow_down_layer_time
                .map(|v| v.to_string())
                .unwrap_or_default(),
        );
        set_slow_down_min_speed.set(
            o.slow_down_min_speed
                .map(|v| v.to_string())
                .unwrap_or_default(),
        );
        set_retraction_distance_mm.set(o.retraction_distance_mm.map(decimal).unwrap_or_default());
        set_retraction_speed_mm_s.set(
            o.retraction_speed_mm_s
                .map(|v| v.to_string())
                .unwrap_or_default(),
        );
        set_deretraction_speed_mm_s.set(
            o.deretraction_speed_mm_s
                .map(|v| v.to_string())
                .unwrap_or_default(),
        );
        set_density_g_cm3.set(o.density_g_cm3.map(decimal).unwrap_or_default());
        set_diameter_mm.set(o.diameter_mm.map(decimal).unwrap_or_default());
        set_filament_cost.set(o.filament_cost.map(decimal).unwrap_or_default());
        set_temperature_vitrification.set(
            o.temperature_vitrification
                .map(|v| v.to_string())
                .unwrap_or_default(),
        );
        filled.set_value(filled_plates(o));
        set_input_error.set(None);
        let defaults = target_printer_options.get_untracked();
        set_selected_printer_model.set(defaults.default_printer_model);
        set_selected_nozzle_sizes.set(vec![defaults.default_nozzle_size]);
    };

    // Build edited specs
    let specs_for_generate = specs.clone();
    let do_generate = move |_| {
        follow_bed_range();
        let mut edited = specs_for_generate.clone();

        // Identity fields
        edited.serial = serial.get();
        edited.brand = brand.get();
        edited.material = material.get();

        // An empty field means "not given". Text that can't be read must not
        // look the same: it would be dropped without a word.
        let problem = std::cell::RefCell::new(None);
        let parse_u16 = |s: &str| read_spec::<u16>(s, Some(u16::MAX), &problem);
        let parse_u8 = |s: &str| read_spec::<u8>(s, Some(u8::MAX), &problem);
        let parse_percent = |s: &str| read_spec::<u8>(s, Some(100), &problem);
        let parse_f32 = |s: &str| read_spec::<f32>(s, None, &problem);

        edited.nozzle_temp_min = parse_u16(&nozzle_temp_min.get());
        edited.nozzle_temp_max = parse_u16(&nozzle_temp_max.get());
        edited.bed_temp_min = parse_u16(&bed_temp_min.get());
        edited.bed_temp_max = parse_u16(&bed_temp_max.get());
        edited.nozzle_temperature = parse_u16(&nozzle_temperature.get());
        edited.nozzle_temperature_initial_layer =
            parse_u16(&nozzle_temperature_initial_layer.get());
        edited.hot_plate_temp = parse_u16(&hot_plate_temp.get());
        edited.cool_plate_temp = parse_u16(&cool_plate_temp.get());
        edited.eng_plate_temp = parse_u16(&eng_plate_temp.get());
        edited.textured_plate_temp = parse_u16(&textured_plate_temp.get());
        let followed = filled.get_value();
        let (now, was, was_first) = (plates(&edited), plates(&given), first_layers(&given));
        let [hot, eng, cool, textured] = std::array::from_fn(|i| {
            let own = source_first[i].filter(|_| followed[i].is_some());
            first_layer(now[i], was[i], was_first[i], own)
        });
        edited.hot_plate_temp_initial_layer = hot;
        edited.eng_plate_temp_initial_layer = eng;
        edited.cool_plate_temp_initial_layer = cool;
        edited.textured_plate_temp_initial_layer = textured;
        edited.max_volumetric_speed = parse_f32(&max_volumetric_speed.get());
        edited.filament_flow_ratio = parse_f32(&filament_flow_ratio.get());
        edited.pressure_advance = parse_f32(&pressure_advance.get());
        edited.max_speed_mm_s = parse_u16(&max_speed_mm_s.get());
        edited.fan_min_speed = parse_percent(&fan_min_speed.get());
        edited.fan_max_speed = parse_percent(&fan_max_speed.get());
        edited.overhang_fan_speed = parse_percent(&overhang_fan_speed.get());
        edited.close_fan_the_first_x_layers = parse_u8(&close_fan_first_layers.get());
        edited.additional_cooling_fan_speed = parse_percent(&additional_cooling_fan_speed.get());
        edited.slow_down_layer_time = parse_u8(&slow_down_layer_time.get());
        edited.slow_down_min_speed = parse_u16(&slow_down_min_speed.get());
        edited.retraction_distance_mm = parse_f32(&retraction_distance_mm.get());
        edited.retraction_speed_mm_s = parse_u16(&retraction_speed_mm_s.get());
        edited.deretraction_speed_mm_s = parse_u16(&deretraction_speed_mm_s.get());
        edited.density_g_cm3 = parse_f32(&density_g_cm3.get());
        edited.diameter_mm = parse_f32(&diameter_mm.get());
        edited.filament_cost = parse_f32(&filament_cost.get());
        edited.temperature_vitrification = parse_u16(&temperature_vitrification.get());

        let problem = problem.into_inner();
        let stop = problem.is_some();
        set_input_error.set(problem);
        if stop {
            return;
        }

        let nozzles = selected_nozzle_sizes.get();
        if nozzles.is_empty() {
            return;
        }
        let printer_model = selected_printer_model.get();
        let printer_labels: Vec<String> = nozzles
            .iter()
            .map(|n| commands::format_target_printer_label(&printer_model, n))
            .collect();
        on_generate.run(GenerateRequest {
            specs: edited,
            printers: printer_labels,
            ai_tune_per_nozzle: show_printer && ai_tune_per_nozzle.get(),
        });
    };

    view! {
        <fieldset class="specs-editor" disabled=move || busy.get()>
            <h3 class="specs-editor-title">"Edit Specifications"</h3>
            <p class="specs-editor-subtitle">
                "Review and adjust values before generating the profile. Hover "
                <span class="tooltip-icon-inline">"?"</span>
                " for guidance."
            </p>

            // Identity section
            <div class="specs-section">
                <h4 class="specs-section-title">"Profile Identity"</h4>
                <div class="spec-fields-grid">
                    {spec_input("Serial", "", serial, set_serial,
                        "Product serial/model identifier (e.g., High Flow, Basic, Matte). Used with Brand and Material to compose the full profile name.")}
                    {spec_input("Brand", "", brand, set_brand,
                        "Filament manufacturer/brand name (e.g., SUNLU, Bambu Lab, eSUN).")}
                    {spec_input("Material", "", material, set_material,
                        "Material type (e.g., PLA, PETG, ABS, TPU). Determines which base profile is used.")}
                </div>
            </div>

            // Printer selector (optional)
            <Show when=move || show_printer>
                <div class="specs-section">
                    <h4 class="specs-section-title">"Target Printer"</h4>
                    <div class="spec-fields-grid">
                        <div class="spec-field">
                            <label class="spec-field-label">"Bambu printer"</label>
                            <select
                                class="spec-field-select"
                                prop:value=move || selected_printer_model.get()
                                on:change=move |ev| set_selected_printer_model.set(event_target_value(&ev))
                            >
                                {move || target_printer_options
                                    .get()
                                    .printer_models
                                    .into_iter()
                                    .map(|printer| view! { <option value={printer.clone()}>{printer.clone()}</option> })
                                    .collect::<Vec<_>>()}
                            </select>
                        </div>
                        <div class="spec-field full-width">
                            <label class="spec-field-label">"Nozzle sizes"</label>
                            <div class="nozzle-checkboxes">
                                {move || target_printer_options
                                    .get()
                                    .nozzle_sizes
                                    .into_iter()
                                    .map(|nozzle| {
                                        let nozzle_for_check = nozzle.clone();
                                        let nozzle_for_change = nozzle.clone();
                                        let label = format!("{} mm", nozzle);
                                        view! {
                                            <label class="nozzle-checkbox-item">
                                                <input
                                                    type="checkbox"
                                                    prop:checked=move || selected_nozzle_sizes.get().contains(&nozzle_for_check)
                                                    on:change=move |ev| {
                                                        let checked = checkbox_checked(&ev);
                                                        let mut current = selected_nozzle_sizes.get();
                                                        if checked {
                                                            if !current.contains(&nozzle_for_change) {
                                                                current.push(nozzle_for_change.clone());
                                                            }
                                                        } else {
                                                            current.retain(|n| n != &nozzle_for_change);
                                                        }
                                                        set_selected_nozzle_sizes.set(current);
                                                    }
                                                />
                                                {label}
                                            </label>
                                        }
                                    })
                                    .collect::<Vec<_>>()}
                            </div>
                        </div>
                    </div>
                    <div class="spec-field full-width">
                        <label class="spec-field-label">"Profile targets"</label>
                        <input
                            class="spec-field-input"
                            type="text"
                            readonly=true
                            prop:value=move || {
                                let nozzles = selected_nozzle_sizes.get();
                                let printer = selected_printer_model.get();
                                if nozzles.is_empty() {
                                    "No nozzle selected — check at least one above".to_string()
                                } else {
                                    nozzles.iter()
                                        .map(|n| commands::format_target_printer_label(&printer, n))
                                        .collect::<Vec<_>>()
                                        .join(", ")
                                }
                            }
                        />
                    </div>
                    <div class="spec-field full-width">
                        <label class="nozzle-checkbox-item">
                            <input
                                type="checkbox"
                                prop:checked=move || ai_tune_per_nozzle.get()
                                on:change=move |ev| set_ai_tune_per_nozzle.set(checkbox_checked(&ev))
                            />
                            "AI-tune settings for each nozzle size"
                        </label>
                        <p class="spec-field-hint">
                            "These specs describe the filament on a standard 0.4 mm nozzle. \
                             Enable this to have the AI review flow, temperature, pressure advance, \
                             retraction and cooling for every selected nozzle (one AI call per nozzle). \
                             Volumetric flow is capped to what each nozzle can physically push either way — \
                             0.2 mm never exceeds 2 mm³/s."
                        </p>
                    </div>
                </div>
            </Show>

            // Temperature section
            <div class="specs-section">
                <h4 class="specs-section-title">"Temperature"</h4>
                <div class="spec-fields-grid" on:input=move |_| note_typed() on:change=move |_| follow_bed_range()>
                    {spec_input("Nozzle Temp", "C", nozzle_temperature, set_nozzle_temperature,
                        "Main printing temperature. Usually near the top of the manufacturer's range. PLA: 200-220, PETG: 230-250, ABS: 240-260.")}
                    {spec_input("Nozzle Initial Layer", "C", nozzle_temperature_initial_layer, set_nozzle_temperature_initial_layer,
                        "First layer temp, usually 5-10C above nozzle temp for better bed adhesion.")}
                    {spec_input("Nozzle Min", "C", nozzle_temp_min, set_nozzle_temp_min,
                        "Lowest safe nozzle temp. Below this, extrusion becomes unreliable. Sets the low end of the BS temp slider.")}
                    {spec_input("Nozzle Max", "C", nozzle_temp_max, set_nozzle_temp_max,
                        "Highest safe nozzle temp. Above this, the material may degrade or produce fumes. Sets the high end of the BS temp slider.")}
                    // A preset that exists has no such fields: they would only
                    // repeat the cool and the hot plate's.
                    <Show when=move || show_printer>
                        {spec_input("Bed Min", "C", bed_temp_min, set_bed_temp_min,
                            "Lowest useful bed temp. Used for cool/textured plates that need less heat.")}
                        {spec_input("Bed Max", "C", bed_temp_max, set_bed_temp_max,
                            "Highest useful bed temp. Used for hot/engineering plates.")}
                    </Show>
                    {spec_input("Hot Plate", "C", hot_plate_temp, set_hot_plate_temp,
                        "Temp for the smooth PEI hot plate. Usually near bed_temp_max. PLA: 55-60, PETG: 70-80, ABS: 100-110.")}
                    {spec_input("Cool Plate", "C", cool_plate_temp, set_cool_plate_temp,
                        "Temp for the cool/smooth PEI plate. Usually near bed_temp_min. Some materials (PETG, ABS) should not use cool plate.")}
                    {spec_input("Eng Plate", "C", eng_plate_temp, set_eng_plate_temp,
                        "Temp for the engineering/textured PEI plate. Usually close to hot plate temp.")}
                    {spec_input("Textured Plate", "C", textured_plate_temp, set_textured_plate_temp,
                        "Temp for the textured PEI plate. Usually 5C below cool plate to prevent over-adhesion on textured surface.")}
                </div>
            </div>

            // Speed/Flow section
            <div class="specs-section">
                <h4 class="specs-section-title">"Speed & Flow"</h4>
                <div class="spec-fields-grid">
                    {spec_input("Max Vol. Speed", "mm\u{00b3}/s", max_volumetric_speed, set_max_volumetric_speed,
                        "THE key speed limit in Bambu Studio. Caps how fast plastic melts. PLA: 18-24, PETG: 14-20, ABS: 14-18, TPU: 5-10. Higher = faster prints but risk of underextrusion.")}
                    {spec_input("Flow Ratio", "", filament_flow_ratio, set_filament_flow_ratio,
                        "Extrusion multiplier (0.90-1.05). Increase if walls look thin/gaps, decrease if blobby/overextruded. Default 0.98. Fine-tune with a single-wall cube test.")}
                    {spec_input("Pressure Advance", "", pressure_advance, set_pressure_advance,
                        "Compensates for pressure buildup in the nozzle. PLA: 0.02-0.06, PETG: 0.01-0.04. Too high causes gaps at corners, too low causes blobs. Tune with a PA calibration print.")}
                    // Not a preset field either.
                    <Show when=move || show_printer>
                        {spec_input("Max Speed", "mm/s", max_speed_mm_s, set_max_speed_mm_s,
                            "Maximum print head speed. Usually 100-300 for Bambu printers. Actual speed is limited by max volumetric speed, so this is a secondary limit.")}
                    </Show>
                </div>
            </div>

            // Fan/Cooling section
            <div class="specs-section">
                <h4 class="specs-section-title">"Fan & Cooling"</h4>
                <div class="spec-fields-grid">
                    {spec_input("Fan Min", "%", fan_min_speed, set_fan_min_speed,
                        "Minimum part cooling fan speed (0-100). PLA: 80-100, PETG: 15-30, ABS: 0. Low fan = better layer adhesion but worse overhangs.")}
                    {spec_input("Fan Max", "%", fan_max_speed, set_fan_max_speed,
                        "Maximum part cooling fan speed (0-100). Fan ramps from min to max based on layer time. PLA: 100, PETG: 30-50, ABS: 0-30.")}
                    {spec_input("Overhang Fan", "%", overhang_fan_speed, set_overhang_fan_speed,
                        "Fan speed when printing overhangs (0-100). Usually higher than normal to help bridges and overhangs solidify. 80-100 for most materials.")}
                    {spec_input("Fan Off Layers", "", close_fan_first_layers, set_close_fan_first_layers,
                        "Number of initial layers with fan completely off. Helps bed adhesion. PLA: 1, PETG/ABS: 2-3. More layers = better adhesion but potential elephant's foot.")}
                    {spec_input("Aux Fan", "%", additional_cooling_fan_speed, set_additional_cooling_fan_speed,
                        "Auxiliary/chamber fan speed (0-100). Helps cool the print chamber. PLA: 60-100, ABS: 0 (ABS needs a hot chamber). Only relevant for enclosed printers.")}
                    {spec_input("Slowdown Time", "s", slow_down_layer_time, set_slow_down_layer_time,
                        "Minimum time per layer in seconds. If a layer would print faster, speed is reduced. Prevents overheating on small parts. 5-12s typical.")}
                    {spec_input("Slowdown Min", "mm/s", slow_down_min_speed, set_slow_down_min_speed,
                        "Minimum speed when slowing down for cooling. Printer won't go below this even for tiny layers. 10-25 mm/s typical.")}
                </div>
            </div>

            // Retraction section
            <div class="specs-section">
                <h4 class="specs-section-title">"Retraction"</h4>
                <div class="spec-fields-grid">
                    {spec_input("Distance", "mm", retraction_distance_mm, set_retraction_distance_mm,
                        "How far filament is pulled back during travel moves. Direct drive: 0.5-2.0mm, Bowden: 3-6mm. Too much can cause clogs, too little causes stringing.")}
                    {spec_input("Speed", "mm/s", retraction_speed_mm_s, set_retraction_speed_mm_s,
                        "How fast filament is retracted. 25-50 mm/s typical. Faster reduces stringing but may grind filament. TPU needs slower (15-25).")}
                    {spec_input("Deretraction", "mm/s", deretraction_speed_mm_s, set_deretraction_speed_mm_s,
                        "Speed at which filament is pushed back after retraction. Often same as retraction speed. Lower values can help with blobs at restart points.")}
                </div>
            </div>

            // Physical section
            <div class="specs-section">
                <h4 class="specs-section-title">"Physical Properties"</h4>
                <div class="spec-fields-grid">
                    {spec_input("Density", "g/cm\u{00b3}", density_g_cm3, set_density_g_cm3,
                        "Material density for weight/cost estimates. PLA: 1.24, PETG: 1.27, ABS: 1.04, TPU: 1.21, Nylon: 1.14. Check the filament spool or datasheet.")}
                    {spec_input("Diameter", "mm", diameter_mm, set_diameter_mm,
                        "Filament diameter. Almost always 1.75mm for Bambu printers. Some specialty filaments are 2.85mm. Check the spool label.")}
                    {spec_input("Cost", "$/kg", filament_cost, set_filament_cost,
                        "Price per kilogram. Used by Bambu Studio for print cost estimates. Check the purchase price and spool weight.")}
                    {spec_input("Vitrification", "C", temperature_vitrification, set_temperature_vitrification,
                        "Glass transition temperature. Above this, the material softens. Important for AMS drying limits and part heat resistance. PLA: 55-60, PETG: 80, ABS: 105.")}
                </div>
            </div>

            {move || input_error.get().map(|e| view! {
                <StateText kind=StateKind::Error message=e />
            })}

            // Actions
            <div class="specs-editor-actions">
                <button class="btn btn-secondary" on:click=move |_| on_cancel.run(())>
                    {cancel_label}
                </button>
                <button class="btn btn-secondary" on:click=do_reset>
                    "Reset"
                </button>
                <button class="btn btn-primary" on:click=do_generate>
                    {action_label}
                </button>
            </div>
        </fieldset>
    }
}

/// The hot, engineering, cool and textured plate.
type Plates = [Option<u16>; 4];

fn plates(s: &FilamentSpecs) -> Plates {
    [
        s.hot_plate_temp,
        s.eng_plate_temp,
        s.cool_plate_temp,
        s.textured_plate_temp,
    ]
}

/// The first layer on the same plates.
fn first_layers(s: &FilamentSpecs) -> Plates {
    [
        s.hot_plate_temp_initial_layer,
        s.eng_plate_temp_initial_layer,
        s.cool_plate_temp_initial_layer,
        s.textured_plate_temp_initial_layer,
    ]
}

/// What `fill_derived_defaults` puts on the plates. Never 0, which would mean
/// that the filament can't go on the plate.
fn plates_from_bed_range(min: Option<u16>, max: Option<u16>) -> Plates {
    [max, max, min, min.map(|t| t.saturating_sub(5))].map(|t| t.filter(|t| *t > 0))
}

/// The plates to change now that the bed range gives `range`: those that still
/// show what the form filled in. `filled` is brought up to date: a plate the
/// user once set stays theirs.
fn move_filled(filled: &mut Plates, shown: Plates, range: Plates) -> Plates {
    std::array::from_fn(|i| {
        filled[i] = filled[i].filter(|_| shown[i] == filled[i]);
        let to = range[i].filter(|_| filled[i].is_some())?;
        (filled[i].replace(to) != Some(to)).then_some(to)
    })
}

/// The first layer's temperature for a plate. The form has one field per
/// plate: the first layer keeps the temperature it had until that field
/// changes, and then follows it. `own` is the source's own one, for a plate
/// that still shows what the form filled in: that stays too.
fn first_layer(
    now: Option<u16>,
    was: Option<u16>,
    was_first: Option<u16>,
    own: Option<u16>,
) -> Option<u16> {
    if now == was {
        was_first
    } else {
        own.or(now)
    }
}

/// The number in a field, or `None` when it is empty. Text that can't be used
/// leaves a message in `problem`, unless an earlier field did. `most` is the
/// largest whole number the field takes; `None` is a field with decimals.
fn read_spec<T>(
    text: &str,
    most: Option<T>,
    problem: &std::cell::RefCell<Option<String>>,
) -> Option<T>
where
    T: std::str::FromStr + std::fmt::Display + PartialOrd + Default + Into<f64> + Copy,
{
    let text = text.trim();
    if text.is_empty() {
        return None;
    }
    let value = text.parse().ok().filter(|v: &T| {
        let number: f64 = (*v).into();
        number.is_finite() && *v >= T::default() && most.is_none_or(|most| *v <= most)
    });
    if value.is_none() {
        let wanted = match most {
            Some(most) => format!("a whole number from 0 to {most}"),
            None => "a number, with a point for decimals".to_string(),
        };
        problem
            .borrow_mut()
            .get_or_insert_with(|| format!("\"{text}\" can't be used here. Enter {wanted}."));
    }
    value
}

fn checkbox_checked(ev: &leptos::ev::Event) -> bool {
    use wasm_bindgen::JsCast;
    ev.target()
        .and_then(|t| t.dyn_into::<web_sys::HtmlInputElement>().ok())
        .map(|e| e.checked())
        .unwrap_or(false)
}

fn spec_input(
    label: &'static str,
    unit: &'static str,
    value: ReadSignal<String>,
    set_value: WriteSignal<String>,
    tooltip: &'static str,
) -> impl IntoView {
    view! {
        <div class="spec-field">
            <div class="spec-field-label-row">
                <label class="spec-field-label">{label}</label>
                <span class="tooltip-wrapper">
                    <span class="tooltip-icon">"?"</span>
                    <span class="tooltip-content">{tooltip}</span>
                </span>
            </div>
            <div class="spec-field-input-wrapper">
                <input
                    type="text"
                    class="spec-field-input"
                    prop:value=move || value.get()
                    on:input=move |ev| set_value.set(event_target_value(&ev))
                    placeholder="--"
                />
                {if !unit.is_empty() {
                    view! { <span class="spec-field-unit">{unit}</span> }.into_any()
                } else {
                    view! { <span></span> }.into_any()
                }}
            </div>
        </div>
    }
}

#[cfg(test)]
mod tests {
    use super::{decimal, move_filled, plates_from_bed_range, read_spec};

    #[test]
    fn plates_filled_from_the_bed_range_follow_it() {
        let range = |min, max| plates_from_bed_range(Some(min), Some(max));
        let all = |t: [u16; 4]| t.map(Some);
        // The source gave the engineering plate its own 60.
        let mut filled = [Some(60), None, Some(45), Some(40)];
        let moved = move_filled(&mut filled, all([60, 60, 45, 40]), range(50, 80));
        assert_eq!(moved, [Some(80), None, Some(50), Some(45)]);
        // The user puts the hot plate back; no bed on at all; then a new range.
        let shown = all([60, 60, 50, 45]);
        assert_eq!(move_filled(&mut filled, shown, range(0, 80)), [None; 4]);
        let moved = move_filled(&mut filled, shown, range(55, 70));
        assert_eq!(moved, [None, None, Some(55), Some(50)]);
        // Set back to what the form had filled in: still the user's.
        let moved = move_filled(&mut filled, all([80, 60, 55, 50]), range(55, 90));
        assert_eq!(moved, [None; 4]);
    }

    #[test]
    fn text_that_cannot_be_used_is_not_an_empty_field() {
        let problem = std::cell::RefCell::new(None);
        assert_eq!(read_spec::<f32>(" ", None, &problem), None);
        assert_eq!(read_spec::<f32>(" 0.98 ", None, &problem), Some(0.98));
        assert_eq!(read_spec::<u8>("100", Some(100), &problem), Some(100));
        assert_eq!(problem.take(), None);

        for text in ["0,98", "abc", "-1", "nan", "inf", "1e99"] {
            assert_eq!(read_spec::<f32>(text, None, &problem), None, "{text}");
            let message = problem.take().unwrap();
            assert!(
                message.contains(text) && message.contains("a point"),
                "{message}"
            );
        }
        assert_eq!(read_spec::<u8>("101", Some(100), &problem), None);
        assert_eq!(read_spec::<u16>("220.5", Some(u16::MAX), &problem), None);
        let first = problem.take().unwrap();
        assert!(
            first.contains("\"101\"") && first.contains("0 to 100"),
            "{first}"
        );
    }

    #[test]
    fn a_value_survives_the_form() {
        for (value, text) in [
            (0.954, "0.954"),
            (0.5, "0.5"),
            (11.5, "11.5"),
            (20.0, "20"),
            (2499.9, "2499.9"),
        ] {
            assert_eq!(decimal(value), text);
            assert_eq!(text.parse::<f32>().unwrap(), value);
        }
    }
}
