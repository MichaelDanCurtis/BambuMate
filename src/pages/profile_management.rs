use leptos::prelude::*;
use wasm_bindgen_futures::spawn_local;

use crate::calibration::view::preset_href;
use crate::commands::{self, FilamentSpecs, ProfileDetail, ProfileInfo};
use crate::components::patterns::{Hero, StatRow, StateKind, StateText};
use crate::components::specs_editor::SpecsEditor;
use crate::pages::profile_numbers::key_numbers;

/// Key profile fields to display in the detail panel.
const KEY_FIELDS: &[&str] = &[
    "name",
    "filament_type",
    "filament_id",
    "inherits",
    "nozzle_temperature",
    "nozzle_temperature_initial_layer",
    "bed_temperature",
    "hot_plate_temp",
    "fan_max_speed",
    "fan_min_speed",
    "overhang_fan_speed",
    "slow_down_layer_time",
    "filament_retraction_length",
    "filament_retraction_speed",
    "filament_max_volumetric_speed",
    "filament_flow_ratio",
    "compatible_printers",
];

/// Extract display rows from raw JSON for the key fields.
fn build_display_rows(raw_json: &str) -> Vec<(String, String)> {
    let raw: serde_json::Value = serde_json::from_str(raw_json).unwrap_or_default();
    let obj = match raw.as_object() {
        Some(o) => o,
        None => return vec![],
    };

    KEY_FIELDS
        .iter()
        .filter_map(|&k| {
            obj.get(k).map(|v| {
                let display = match v {
                    serde_json::Value::String(s) => s.clone(),
                    serde_json::Value::Array(arr) => arr
                        .iter()
                        .map(|item| match item {
                            serde_json::Value::String(s) => s.clone(),
                            other => other.to_string(),
                        })
                        .collect::<Vec<_>>()
                        .join(", "),
                    other => other.to_string(),
                };
                (k.to_string(), display)
            })
        })
        .collect()
}

#[component]
pub fn ProfileManagementPage() -> impl IntoView {
    // Profile list state
    let (profiles, set_profiles) = signal::<Vec<ProfileInfo>>(vec![]);
    let (is_loading, set_is_loading) = signal(true);
    let (list_error, set_list_error) = signal::<Option<String>>(None);
    let (filter_query, set_filter_query) = signal(String::new());
    // Paths `list_unsynced_presets` reports as not syncing; they get a
    // warning dot. Nothing marks a preset as synced, since BambuMate can't
    // confirm one reached the cloud.
    let (not_syncing, set_not_syncing) =
        signal::<std::collections::HashSet<String>>(Default::default());

    // Selection state
    let (selected_path, set_selected_path) = signal::<Option<String>>(None);
    let (selected_detail, set_selected_detail) = signal::<Option<ProfileDetail>>(None);
    let (detail_loading, set_detail_loading) = signal(false);
    let (detail_error, set_detail_error) = signal::<Option<String>>(None);

    // Action state
    let (action_error, set_action_error) = signal::<Option<String>>(None);
    let (action_success, set_action_success) = signal::<Option<String>>(None);
    let (show_delete_confirm, set_show_delete_confirm) = signal(false);
    let (show_duplicate_input, set_show_duplicate_input) = signal(false);
    let (duplicate_name, set_duplicate_name) = signal(String::new());

    // Inline edit state
    let (editing_field, set_editing_field) = signal::<Option<String>>(None);
    let (edit_value, set_edit_value) = signal(String::new());
    // The text the edit started from: leaving the field unchanged saves
    // nothing.
    let edit_start = StoredValue::new(String::new());

    // Specs editor state
    let (show_specs_editor, set_show_specs_editor) = signal(false);
    let (editor_specs, set_editor_specs) = signal::<Option<FilamentSpecs>>(None);
    let (specs_loading, set_specs_loading) = signal(false);
    let (specs_saving, set_specs_saving) = signal(false);

    // Whether `path` is still the open profile. An answer for another one is
    // dropped, so a slow read can't show one profile under another's name.
    let still_open = move |path: &str| {
        selected_path
            .try_with_untracked(|p| p.as_deref() == Some(path))
            .unwrap_or(false)
    };

    // Counts the times a profile was opened: one can be left and opened again.
    let opening = StoredValue::new(0u32);
    let same_opening = move |n: u32| opening.try_get_value() == Some(n);

    // Whether the user is in the middle of something a redraw would undo.
    let editing = Memo::new(move |_| {
        editing_field.with(Option::is_some) || show_specs_editor.get() || show_duplicate_input.get()
    });
    // New values arrived meanwhile: they are read again after the edit.
    let missed_refresh = RwSignal::new(false);

    // Shows the open profile's current values.
    let reread_open = move || {
        let Some(path) = selected_path.get_untracked() else {
            return;
        };
        let before = selected_detail.get_untracked();
        let opened = opening.get_value();
        spawn_local(async move {
            let answer = commands::read_profile(&path).await;
            if !same_opening(opened) {
                return;
            }
            // The panel changed meanwhile (a save answered): this read may be
            // older than what it shows, so read again.
            let changed = selected_detail.with_untracked(|shown| *shown != before);
            if changed || editing.try_get_untracked().unwrap_or(true) {
                missed_refresh.try_set(true);
                return;
            }
            let (detail, error) = match answer {
                Ok(detail) => (Some(detail), None),
                Err(e) => (selected_detail.get_untracked(), Some(e)),
            };
            // Setting a signal redraws the panel, also to the same value.
            if selected_detail.with_untracked(|shown| *shown != detail) {
                set_selected_detail.set(detail);
            }
            if detail_error.with_untracked(|shown| *shown != error) {
                set_detail_error.set(error);
            }
        });
    };
    // Shows what a save wrote. A redraw would undo an edit started since, and
    // a profile opened again since may hold something newer: then the values
    // are read again, after the edit.
    let show_saved = move |path: &str, opened: u32, detail| {
        if !still_open(path) {
            return;
        }
        if editing.try_get_untracked().unwrap_or(true) || !same_opening(opened) {
            missed_refresh.try_set(true);
        } else {
            set_selected_detail.set(Some(detail));
            set_detail_error.set(None);
        }
    };
    Effect::new(move |_| {
        if missed_refresh.get() && !editing.get() {
            missed_refresh.set(false);
            reread_open();
        }
    });

    // Load profiles on mount. A later reload keeps the page as it is (open
    // edits, scroll) until the new list is in: `is_loading` starts true.
    let load_profiles = move || {
        spawn_local(async move {
            match commands::list_profiles().await {
                Ok(list) => {
                    set_profiles.set(list);
                    set_list_error.set(None);
                }
                Err(e) => set_list_error.set(Some(e)),
            }
            set_is_loading.set(false);
            // The dots are an enhancement: the list shows without them.
            match commands::list_unsynced_presets().await {
                Ok(list) => set_not_syncing.set(list.presets.into_iter().map(|p| p.path).collect()),
                Err(_) => set_not_syncing.set(Default::default()),
            }
        });
    };

    let agent_refresh = use_context::<crate::agent::drawer::AgentRefresh>();
    Effect::new(move |earlier: Option<()>| {
        // Re-run when the agent writes a profile.
        if let Some(r) = agent_refresh {
            r.0.track();
        }
        load_profiles();
        if earlier.is_none() {
            return;
        }
        // It may have written the open one.
        reread_open();
    });

    // Select a profile
    let select_profile = move |path: String| {
        set_selected_path.set(Some(path.clone()));
        set_selected_detail.set(None);
        set_detail_loading.set(true);
        set_detail_error.set(None);
        set_action_error.set(None);
        set_action_success.set(None);
        set_editing_field.set(None);
        set_show_delete_confirm.set(false);
        set_show_duplicate_input.set(false);
        set_show_specs_editor.set(false);
        set_editor_specs.set(None);
        missed_refresh.set(false);
        opening.update_value(|n| *n += 1);
        let opened = opening.get_value();

        spawn_local(async move {
            let answer = commands::read_profile(&path).await;
            if !same_opening(opened) {
                return;
            }
            match answer {
                Ok(detail) => {
                    set_selected_detail.set(Some(detail));
                    set_detail_error.set(None);
                }
                Err(e) => set_detail_error.set(Some(e)),
            }
            set_detail_loading.set(false);
        });
    };

    // Delete handler
    let do_delete = move || {
        let path = match selected_path.get() {
            Some(p) => p,
            None => return,
        };
        set_show_delete_confirm.set(false);

        spawn_local(async move {
            match commands::delete_profile(&path).await {
                Ok(()) => {
                    set_action_success.set(Some("Profile deleted".to_string()));
                    if still_open(&path) {
                        set_selected_path.set(None);
                        set_selected_detail.set(None);
                    }
                    if let Ok(list) = commands::list_profiles().await {
                        set_profiles.set(list);
                    }
                }
                Err(e) => set_action_error.set(Some(e)),
            }
        });
    };

    // Duplicate handler
    let do_duplicate = move || {
        let path = match selected_path.get() {
            Some(p) => p,
            None => return,
        };
        let name = duplicate_name.get();
        if name.is_empty() {
            set_action_error.set(Some("Please enter a name for the copy".to_string()));
            return;
        }
        set_show_duplicate_input.set(false);

        spawn_local(async move {
            match commands::duplicate_profile(&path, &name).await {
                Ok(detail) => {
                    set_action_success.set(Some(format!(
                        "Duplicated as '{}'",
                        detail.name.as_deref().unwrap_or("(unnamed)")
                    )));
                    if let Ok(list) = commands::list_profiles().await {
                        set_profiles.set(list);
                    }
                }
                Err(e) => set_action_error.set(Some(e)),
            }
        });
    };

    // Save edited field
    let save_field = move || {
        let field = match editing_field.get() {
            Some(f) => f,
            None => return,
        };
        let path = match selected_path.get() {
            Some(p) => p,
            None => return,
        };
        let val = edit_value.get();

        set_editing_field.set(None);
        if edit_start.with_value(|start| *start == val) {
            return;
        }

        // Bug fix: previously the auto-JSON heuristic parsed *any* input that
        // happened to look like JSON — booleans, `null`, or a number written
        // as plain text — and stored it as raw JSON. That silently converted
        // string fields like a filament name of "true" or "123" into the
        // wrong type. Only auto-treat obvious container/quoted-string tokens
        // as raw JSON. Everything else is escaped as a JSON string.
        let json_val = if val.starts_with('[') || val.starts_with('{') || val.starts_with('"') {
            val
        } else {
            format!("\"{}\"", val.replace('\\', "\\\\").replace('"', "\\\""))
        };

        let opening = opening.get_value();
        spawn_local(async move {
            match commands::update_profile_field(&path, &field, &json_val).await {
                Ok(detail) => {
                    show_saved(&path, opening, detail);
                    if field == "name" || field == "filament_type" {
                        load_profiles();
                    }
                    set_action_success.set(Some(format!("Updated '{}'", field)));
                }
                Err(e) => set_action_error.set(Some(e)),
            }
        });
    };

    // Open specs editor for current profile
    let open_specs_editor = move || {
        let path = match selected_path.get() {
            Some(p) => p,
            None => return,
        };
        set_specs_loading.set(true);
        set_action_error.set(None);
        set_action_success.set(None);
        let opening = opening.get_value();

        spawn_local(async move {
            let answer = commands::extract_specs_from_profile(&path).await;
            set_specs_loading.set(false);
            // Not in place of a form that is being saved.
            let saving = specs_saving.try_get_untracked().unwrap_or(true)
                && show_specs_editor.try_get_untracked().unwrap_or(true);
            if saving || !same_opening(opening) {
                return;
            }
            match answer {
                Ok(specs) => {
                    set_editor_specs.set(Some(specs));
                    set_show_specs_editor.set(true);
                }
                Err(e) => set_action_error.set(Some(format!("Failed to load specs: {}", e))),
            }
        });
    };

    // Save edited specs back to profile
    let save_specs = move |request: crate::components::specs_editor::GenerateRequest| {
        let specs = request.specs;
        let path = match selected_path.get() {
            Some(p) => p,
            None => return,
        };
        // What the form was filled with: only what differs is written.
        let Some(opened) = editor_specs.get_untracked() else {
            return;
        };
        set_action_error.set(None);
        set_specs_saving.set(true);
        let opening = opening.get_value();

        spawn_local(async move {
            let answer = commands::save_profile_specs(&path, &opened, &specs).await;
            set_specs_saving.try_set(false);
            match answer {
                Ok(detail) => {
                    // Not a form opened since.
                    if same_opening(opening) {
                        set_show_specs_editor.set(false);
                        set_editor_specs.set(None);
                    }
                    show_saved(&path, opening, detail);
                    set_action_success.set(Some("Profile specs saved".to_string()));
                    // Refresh list in case name changed
                    if let Ok(list) = commands::list_profiles().await {
                        set_profiles.set(list);
                    }
                }
                Err(e) => set_action_error.set(Some(format!("Failed to save: {}", e))),
            }
        });
    };

    let cancel_specs_editor = move || {
        set_show_specs_editor.set(false);
        set_editor_specs.set(None);
    };

    // Filtered profiles
    let filtered_profiles = move || {
        let q = filter_query.get().to_lowercase();
        let list = profiles.get();
        if q.is_empty() {
            list
        } else {
            list.into_iter()
                .filter(|p| {
                    p.name.to_lowercase().contains(&q)
                        || p.filament_type
                            .as_deref()
                            .unwrap_or("")
                            .to_lowercase()
                            .contains(&q)
                })
                .collect()
        }
    };

    view! {
        <div class="page profile-management-page">
            <style>{include_str!("profile_management.css")}</style>

            // Action feedback
            {move || action_error.get().map(|e| view! {
                <StateText kind=StateKind::Error message=e />
            })}
            {move || action_success.get().map(|s| view! {
                <p class="nd-state pm-done" role="status">{s}</p>
            })}

            // Toolbar
            <div class="profile-toolbar">
                <input
                    type="text"
                    class="profile-filter-input"
                    placeholder="Filter profiles..."
                    prop:value=move || filter_query.get()
                    on:input=move |ev| set_filter_query.set(event_target_value(&ev))
                />
                <span class="profile-count">
                    {move || {
                        let filtered = filtered_profiles().len();
                        let total = profiles.get().len();
                        if filtered == total {
                            format!("{} profiles", total)
                        } else {
                            format!("{} / {}", filtered, total)
                        }
                    }}
                </span>
            </div>

            // Loading
            <Show when=move || is_loading.get()>
                <StateText kind=StateKind::Loading />
            </Show>

            // List error
            {move || list_error.get().map(|e| view! { <StateText kind=StateKind::Error message=e /> })}

            // Main layout
            <Show when=move || !is_loading.get()>
                {move || {
                    view! {
                        <div class="profile-layout">
                            // Profile list
                            <div class="profile-list-panel">
                                <For
                                    each=move || filtered_profiles()
                                    // A row is drawn once per key: the shown fields are part of it.
                                    key=|p| (p.path.clone(), p.name.clone(), p.filament_type.clone())
                                    children=move |p| {
                                        let path = p.path.clone();
                                        let path_click = path.clone();
                                        let path_dot = path.clone();
                                        let path_aria = path.clone();
                                        let is_current = move || selected_path.get().as_deref() == Some(&path_aria);
                                        let is_selected = move || selected_path.get().as_deref() == Some(&path);
                                        let syncing_problem = move || not_syncing.with(|s| s.contains(&path_dot));
                                        view! {
                                            <button
                                                type="button"
                                                class="profile-list-item"
                                                class:selected=is_selected
                                                aria-current=move || is_current().then_some("true")
                                                on:click=move |_| select_profile(path_click.clone())
                                            >
                                                <span class="profile-item-name">{p.name.clone()}</span>
                                                <span class="profile-item-type nd-label">
                                                    {p.filament_type.clone().unwrap_or_default()}
                                                </span>
                                                <Show when=syncing_problem>
                                                    <span class="pm-sync-dot" role="img" aria-label="Not syncing"
                                                        title="Not syncing to your Bambu account — see Settings → Health"></span>
                                                </Show>
                                            </button>
                                        }
                                    }
                                />
                                <Show when=move || filtered_profiles().is_empty() && !is_loading.get()>
                                    <StateText kind=StateKind::Empty message="No profiles match" />
                                </Show>
                            </div>

                            // Detail panel
                            <div class="profile-detail-panel">
                                {move || {
                                    if selected_path.get().is_none() {
                                        return view! {
                                            <StateText kind=StateKind::Empty message="Select a profile" />
                                        }.into_any();
                                    }

                                    if detail_loading.get() {
                                        return view! {
                                            <StateText kind=StateKind::Loading />
                                        }.into_any();
                                    }

                                    if let Some(e) = detail_error.get() {
                                        return view! {
                                            <StateText kind=StateKind::Error message=e />
                                        }.into_any();
                                    }

                                    match selected_detail.get() {
                                        None => view! {
                                            <StateText kind=StateKind::Empty message="Select a profile" />
                                        }.into_any(),
                                        Some(detail) => {
                                            view! {
                                                <div>
                                                    {
                                                        let numbers = key_numbers(&detail.raw_json);
                                                        let title = detail.name.clone().unwrap_or_else(|| "(unnamed)".to_string());
                                                        let subtitle = format!(
                                                            "{} · {} fields",
                                                            detail.filament_type.clone().unwrap_or_default(),
                                                            detail.field_count
                                                        );
                                                        view! {
                                                            <div class="pm-detail-head">
                                                                <Hero
                                                                    label=title
                                                                    value=numbers.nozzle.clone()
                                                                    detail=subtitle
                                                                />
                                                                <div class="pm-stats">
                                                                    <StatRow label="Bed" value=numbers.bed.clone() />
                                                                    <StatRow label="Flow ratio" value=numbers.flow.clone() />
                                                                    <StatRow label="Pressure advance" value=numbers.pressure_advance.clone() />
                                                                    <StatRow label="Max volumetric speed" value=numbers.max_volumetric.clone() />
                                                                </div>
                                                            </div>
                                                        }
                                                    }
                                                    <div class="pm-actions">
                                                        <button
                                                            class="btn btn-secondary"
                                                            on:click=move |_| {
                                                                let path = selected_path.get();
                                                                spawn_local(async move {
                                                                    match commands::launch_bambu_studio(None, path).await {
                                                                        Ok(_) => set_action_success.set(Some("Bambu Studio launched".to_string())),
                                                                        Err(e) => set_action_error.set(Some(e)),
                                                                    }
                                                                });
                                                            }
                                                        >
                                                            "Open in Bambu Studio"
                                                        </button>
                                                        {move || selected_path.get().map(|p| view! {
                                                            <a class="pm-calibrate" href=preset_href(&p)>"Calibrate"</a>
                                                        })}
                                                        <button
                                                            class="btn btn-secondary btn-edit-specs"
                                                            disabled=move || specs_loading.get()
                                                                || (specs_saving.get() && show_specs_editor.get())
                                                            on:click=move |_| open_specs_editor()
                                                        >
                                                            {move || if specs_loading.get() { "Loading…" } else { "Edit specs" }}
                                                        </button>
                                                        <button
                                                            class="btn btn-secondary"
                                                            on:click=move |_| {
                                                                let name = selected_detail.get()
                                                                    .and_then(|d| d.name.clone())
                                                                    .unwrap_or_default();
                                                                set_duplicate_name.set(format!("{} (copy)", name));
                                                                set_show_duplicate_input.set(true);
                                                                set_action_error.set(None);
                                                                set_action_success.set(None);
                                                            }
                                                        >
                                                            "Duplicate"
                                                        </button>
                                                        <button
                                                            class="btn btn-danger"
                                                            on:click=move |_| {
                                                                set_show_delete_confirm.set(true);
                                                                set_action_error.set(None);
                                                                set_action_success.set(None);
                                                            }
                                                        >
                                                            "Delete"
                                                        </button>
                                                    </div>

                                                    // Duplicate input
                                                    <Show when=move || show_duplicate_input.get()>
                                                        <div class="duplicate-input-row">
                                                            <input
                                                                type="text"
                                                                placeholder="New profile name..."
                                                                prop:value=move || duplicate_name.get()
                                                                on:input=move |ev| set_duplicate_name.set(event_target_value(&ev))
                                                                on:keydown=move |ev| {
                                                                    if ev.key() == "Enter" { do_duplicate(); }
                                                                    if ev.key() == "Escape" { set_show_duplicate_input.set(false); }
                                                                }
                                                            />
                                                            <button class="btn btn-primary" on:click=move |_| do_duplicate()>
                                                                "Duplicate"
                                                            </button>
                                                            <button class="btn btn-secondary" on:click=move |_| set_show_duplicate_input.set(false)>
                                                                "Cancel"
                                                            </button>
                                                        </div>
                                                    </Show>

                                                    // Specs editor or fields table
                                                    {move || {
                                                        if show_specs_editor.get() {
                                                            if let Some(specs) = editor_specs.get() {
                                                                return view! {
                                                                    <SpecsEditor
                                                                        specs=specs
                                                                        on_generate=save_specs
                                                                        on_cancel=move |_| cancel_specs_editor()
                                                                        action_label="Save Changes"
                                                                        cancel_label="Cancel"
                                                                        show_printer=false
                                                                        fill_defaults=false
                                                                        busy=specs_saving
                                                                    />
                                                                }.into_any();
                                                            }
                                                        }

                                                        let detail = selected_detail.get();
                                                        let rows = detail
                                                            .map(|d| build_display_rows(&d.raw_json))
                                                            .unwrap_or_default();

                                                        view! {
                                                            <table class="nd-table profile-fields">
                                                                <tbody>
                                                                    {rows.into_iter().map(|(key, value)| {
                                                                        let key_edit = key.clone();
                                                                        let key_display = key.clone();
                                                                        let value_display = value.clone();
                                                                        let value_for_edit = value.clone();
                                                                        view! {
                                                                            <tr>
                                                                                <td class="field-key nd-label">{key_display}</td>
                                                                                <td class="field-value">
                                                                                    {move || {
                                                                                        let is_editing = editing_field.get().as_deref() == Some(&key_edit);
                                                                                        if is_editing {
                                                                                            view! {
                                                                                                <input
                                                                                                    class="field-edit-input"
                                                                                                    prop:value=move || edit_value.get()
                                                                                                    on:input=move |ev| set_edit_value.set(event_target_value(&ev))
                                                                                                    on:blur=move |_| save_field()
                                                                                                    on:keydown=move |ev| {
                                                                                                        if ev.key() == "Enter" { save_field(); }
                                                                                                        if ev.key() == "Escape" { set_editing_field.set(None); }
                                                                                                    }
                                                                                                />
                                                                                            }.into_any()
                                                                                        } else {
                                                                                            let key_click = key_edit.clone();
                                                                                            let val_click = value_for_edit.clone();
                                                                                            view! {
                                                                                                <span
                                                                                                    on:click=move |_| {
                                                                                                        set_editing_field.set(Some(key_click.clone()));
                                                                                                        edit_start.set_value(val_click.clone());
                                                                                                        set_edit_value.set(val_click.clone());
                                                                                                        set_action_error.set(None);
                                                                                                        set_action_success.set(None);
                                                                                                    }
                                                                                                    title="Click to edit"
                                                                                                >
                                                                                                    {value_display.clone()}
                                                                                                </span>
                                                                                            }.into_any()
                                                                                        }
                                                                                    }}
                                                                                </td>
                                                                            </tr>
                                                                        }
                                                                    }).collect::<Vec<_>>()}
                                                                </tbody>
                                                            </table>
                                                        }.into_any()
                                                    }}
                                                </div>
                                            }.into_any()
                                        }
                                    }
                                }}
                            </div>
                        </div>
                    }
                }}
            </Show>

            // Delete confirmation modal
            <Show when=move || show_delete_confirm.get()>
                <div class="modal-overlay" on:click=move |_| set_show_delete_confirm.set(false)>
                    <div class="modal-content" on:click=move |ev| ev.stop_propagation()>
                        <h3>"Delete Profile?"</h3>
                        <p>
                            "This will permanently delete \""
                            {move || selected_detail.get().and_then(|d| d.name).unwrap_or_default()}
                            "\" and its metadata. This cannot be undone."
                        </p>
                        <div class="modal-actions">
                            <button class="btn btn-secondary" on:click=move |_| set_show_delete_confirm.set(false)>
                                "Cancel"
                            </button>
                            <button class="btn btn-primary" on:click=move |_| do_delete()>
                                "Delete"
                            </button>
                        </div>
                    </div>
                </div>
            </Show>
        </div>
    }
}
