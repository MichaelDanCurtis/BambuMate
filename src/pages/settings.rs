use leptos::prelude::*;
use wasm_bindgen_futures::spawn_local;

use crate::app::FeatureFlagsContext;
use crate::commands::{self, ModelInfo};
use crate::components::api_key_form::ApiKeyForm;
use crate::components::health_hero::HealthHero;
use crate::components::preferred_brands::PreferredBrands;
use crate::components::printer_settings::PrinterSettings;
use crate::components::slicer_settings::SlicerSettingsSection;
use crate::theme::ThemeContext;

/// Detect whether the app is running on macOS.
///
/// The frontend is compiled to `wasm32-unknown-unknown`, so `cfg!(target_os)`
/// always reports `unknown` here — the host OS can only be determined at
/// runtime from the webview's user agent.
fn is_macos_host() -> bool {
    web_sys::window()
        .map(|w| w.navigator().user_agent().unwrap_or_default())
        .map(|ua| ua.contains("Mac OS X") || ua.contains("Macintosh"))
        .unwrap_or(false)
}

/// One of the camera's switches, saved as the preference `pref`. Both are on
/// unless the stored value is `"false"`.
#[component]
fn CameraSwitch(
    pref: &'static str,
    id: &'static str,
    label: &'static str,
    note: &'static str,
) -> impl IntoView {
    let checked = RwSignal::new(true);
    let failed = RwSignal::new(false);
    // Set once the user has flipped it, so a slow first read can't undo that.
    let touched = RwSignal::new(false);
    spawn_local(async move {
        if let Ok(stored) = commands::get_preference(pref).await {
            if touched.try_get_untracked() == Some(false) {
                checked.try_set(stored.as_deref() != Some("false"));
            }
        }
    });
    let on_change = move |ev: leptos::ev::Event| {
        use wasm_bindgen::JsCast;
        let on = ev
            .target()
            .and_then(|t| t.dyn_into::<web_sys::HtmlInputElement>().ok())
            .map(|el| el.checked())
            .unwrap_or(false);
        touched.set(true);
        checked.set(on);
        failed.set(false);
        spawn_local(async move {
            if commands::set_preference(pref, if on { "true" } else { "false" })
                .await
                .is_err()
            {
                checked.try_set(!on);
                failed.try_set(true);
            }
        });
    };
    view! {
        <div class="form-group feature-toggle">
            <label class="toggle-label" for=id>
                <input
                    type="checkbox"
                    class="toggle-input"
                    id=id
                    prop:checked=move || checked.get()
                    on:change=on_change
                />
                <span class="toggle-text">{label}</span>
            </label>
            <p class="toggle-description">{note}</p>
            <Show when=move || failed.get()>
                <span class="status-text status-warning">"Couldn't save the setting."</span>
            </Show>
        </div>
    }
}

#[component]
pub fn SettingsPage() -> impl IntoView {
    let (bambu_path, set_bambu_path) = signal(String::new());
    let (path_status, set_path_status) = signal::<Option<String>>(None);
    let (path_valid, set_path_valid) = signal(false);
    let (stl_watch_dir, set_stl_watch_dir) = signal(String::new());
    let (stl_status, set_stl_status) = signal::<Option<String>>(None);
    let (ai_model, set_ai_model) = signal(String::new());
    let (ai_provider, set_ai_provider) = signal(String::from("claude"));
    let (model_status, set_model_status) = signal::<Option<String>>(None);
    let (models, set_models) = signal::<Vec<ModelInfo>>(vec![]);
    let (models_loading, set_models_loading) = signal(false);
    let (models_error, set_models_error) = signal::<Option<String>>(None);
    let (vision_available, set_vision_available) = signal::<bool>(true);
    let (show_all_models, set_show_all_models) = signal::<bool>(false);
    let (catalog_recommended, set_catalog_recommended) = signal::<Option<String>>(None);
    let (model_checking, set_model_checking) = signal(false);
    let (prefs_loaded, set_prefs_loaded) = signal(false);
    let (local_url, set_local_url) = signal("http://localhost:1234".to_string());
    let (local_url_status, set_local_url_status) = signal::<Option<String>>(None);
    let (is_searching_path, set_is_searching_path) = signal(false);
    let (reset_confirm, set_reset_confirm) = signal(false);
    let use_printer = use_context::<crate::printer::PrinterShared>();
    let (resetting, set_resetting) = signal(false);
    let (reset_status, set_reset_status) = signal::<Option<String>>(None);
    let (filament_ai_enabled, set_filament_ai_enabled) = signal(true);
    let (filament_ai_status, set_filament_ai_status) = signal::<Option<String>>(None);

    let theme_ctx = use_context::<ThemeContext>().expect("ThemeContext not provided");
    let ff_ctx = use_context::<FeatureFlagsContext>().expect("FeatureFlagsContext not provided");
    let on_bambu_theme = {
        let theme_ctx = theme_ctx.clone();
        move |_| {
            theme_ctx.set_theme.set("bambu".to_string());
            spawn_local(async move {
                let _ = commands::set_preference("theme", "bambu").await;
            });
        }
    };
    let on_dark_theme = {
        let theme_ctx = theme_ctx.clone();
        move |_| {
            theme_ctx.set_theme.set("dark".to_string());
            spawn_local(async move {
                let _ = commands::set_preference("theme", "dark").await;
            });
        }
    };

    // Load existing preferences on mount
    Effect::new(move |_| {
        spawn_local(async move {
            match commands::get_preference("bambu_studio_path").await {
                Ok(Some(path)) => {
                    set_bambu_path.set(path);
                }
                Ok(None) => {}
                Err(e) => {
                    set_path_status.set(Some(format!("Failed to load preference: {}", e)));
                }
            }
            match commands::get_preference("ai_provider").await {
                Ok(Some(provider)) => {
                    set_ai_provider.set(provider);
                }
                Ok(None) => {}
                Err(_) => {}
            }
            if let Ok(Some(dir)) = commands::get_stl_watch_dir().await {
                set_stl_watch_dir.set(dir);
            }
            match commands::get_preference("ai_model").await {
                Ok(Some(model)) => {
                    set_ai_model.set(model);
                }
                Ok(None) => {}
                Err(_) => {}
            }
            match commands::get_preference("local_mcp_url").await {
                Ok(Some(url)) => {
                    set_local_url.set(url);
                }
                Ok(None) => {}
                Err(_) => {}
            }
            match commands::get_preference("filament_search_use_ai").await {
                Ok(Some(val)) => set_filament_ai_enabled.set(val != "false"),
                _ => set_filament_ai_enabled.set(true),
            }
            set_prefs_loaded.set(true);
        });
    });

    // Fetch models whenever provider changes (after prefs are loaded)
    Effect::new(move |_| {
        let provider = ai_provider.get();
        if !prefs_loaded.get() {
            return;
        }
        set_models_loading.set(true);
        set_models_error.set(None);
        set_models.set(vec![]);
        spawn_local(async move {
            let answer = commands::list_models(&provider).await;
            // Another provider was chosen since: its own answer is coming.
            if ai_provider.try_get_untracked().as_ref() != Some(&provider) {
                return;
            }
            match answer {
                Ok(response) => {
                    set_vision_available.set(response.vision_available);
                    set_catalog_recommended.set(response.recommended_id);
                    set_models.set(response.models);
                    set_models_loading.set(false);
                }
                Err(e) => {
                    set_models_error.set(Some(e));
                    set_models_loading.set(false);
                }
            }
        });
    });

    let save_stl_watch_dir = move |_: leptos::ev::MouseEvent| {
        let dir = stl_watch_dir.get();
        spawn_local(async move {
            match commands::set_stl_watch_dir(&dir).await {
                Ok(()) => set_stl_status.set(Some("STL watch directory saved".to_string())),
                Err(e) => set_stl_status.set(Some(format!("Failed: {}", e))),
            }
        });
    };

    let save_bambu_path = move |_| {
        let path = bambu_path.get();
        spawn_local(async move {
            // Validate first
            if let Ok(validation) = commands::validate_bambu_studio_path(&path).await {
                set_path_valid.set(validation.valid);
                if !validation.valid {
                    set_path_status.set(Some(format!("Warning: {}", validation.message)));
                }
            }
            match commands::set_preference("bambu_studio_path", &path).await {
                Ok(()) => {
                    // The page may have unmounted during the awaits above;
                    // reading a disposed signal panics, so bail out instead.
                    let Some(valid) = path_valid.try_get_untracked() else {
                        return;
                    };
                    if valid {
                        set_path_status.set(Some("Path saved and validated".to_string()));
                    } else {
                        // Keep the warning from validation
                        let Some(existing) = path_status.try_get_untracked() else {
                            return;
                        };
                        let existing = existing.unwrap_or_default();
                        if existing.is_empty() {
                            set_path_status.set(Some("Path saved".to_string()));
                        }
                    }
                }
                Err(e) => {
                    set_path_status.set(Some(format!("Failed to save: {}", e)));
                }
            }
        });
    };

    let on_search_path = move |_| {
        set_is_searching_path.set(true);
        set_path_status.set(None);
        spawn_local(async move {
            match commands::search_bambu_studio_config().await {
                Ok(path) => {
                    set_bambu_path.set(path.clone());
                    if let Ok(validation) = commands::validate_bambu_studio_path(&path).await {
                        set_path_valid.set(validation.valid);
                        set_path_status.set(Some(validation.message));
                    }
                }
                Err(e) => {
                    set_path_status.set(Some(e));
                    set_path_valid.set(false);
                }
            }
            set_is_searching_path.set(false);
        });
    };

    let on_browse_path = move |_| {
        spawn_local(async move {
            match commands::pick_config_folder().await {
                Ok(Some(path_str)) => {
                    set_bambu_path.set(path_str.clone());
                    if let Ok(validation) = commands::validate_bambu_studio_path(&path_str).await {
                        set_path_valid.set(validation.valid);
                        set_path_status.set(Some(validation.message));
                    }
                }
                Ok(None) => {} // user cancelled
                Err(_) => {}
            }
        });
    };

    let save_model_config = move |_| {
        let model = ai_model.get();
        let provider = ai_provider.get();
        if model.is_empty() {
            set_model_status.set(Some("Select a model first".to_string()));
            return;
        }
        spawn_local(async move {
            set_model_checking.set(true);
            set_model_status.set(Some("Checking model compatibility...".to_string()));
            let check = commands::validate_model(&provider, &model).await;
            let saved = match check {
                Ok(result) if result.text_ok && result.vision_ok => {
                    "Model configuration saved and validated.".to_string()
                }
                // Bug fix: previously a text-only-capable model could never be
                // saved because both flags were required. Text-capable models
                // are now saved with a warning explaining vision is unavailable.
                Ok(result) if result.text_ok => format!(
                    "Saved. Note: vision is unavailable for this model ({}). Analysis-based features stay disabled.",
                    result.vision_message
                ),
                Ok(result) => {
                    set_model_status.set(Some(format!(
                        "{} {}",
                        result.text_message, result.vision_message
                    )));
                    set_model_checking.set(false);
                    return;
                }
                Err(e) => {
                    set_model_status.set(Some(format!("Model check failed: {}", e)));
                    set_model_checking.set(false);
                    return;
                }
            };

            let model_result = commands::set_preference("ai_model", &model).await;
            let provider_result = commands::set_preference("ai_provider", &provider).await;
            match (model_result, provider_result) {
                (Ok(()), Ok(())) => {
                    set_model_status.set(Some(saved));
                    // Refresh feature flags so analysis-gated UI updates immediately.
                    if let Ok(flags) = commands::get_feature_flags().await {
                        ff_ctx.set_flags.set(flags);
                    }
                }
                (Err(e), _) | (_, Err(e)) => {
                    set_model_status.set(Some(format!("Failed to save: {}", e)));
                }
            }
            set_model_checking.set(false);
        });
    };

    let refresh_models = move |_| {
        let provider = ai_provider.get();
        set_models_loading.set(true);
        set_models_error.set(None);
        set_model_status.set(None);
        spawn_local(async move {
            let _ = commands::refresh_model_catalog(&provider).await;
            let answer = commands::list_models(&provider).await;
            if ai_provider.try_get_untracked().as_ref() != Some(&provider) {
                return;
            }
            match answer {
                Ok(response) => {
                    set_vision_available.set(response.vision_available);
                    set_catalog_recommended.set(response.recommended_id);
                    set_models.set(response.models);
                    set_models_loading.set(false);
                    // Unmounted during the awaits above: reading would panic.
                    let Some(selected_model) = ai_model.try_get_untracked() else {
                        return;
                    };
                    if !selected_model.is_empty() {
                        set_model_checking.set(true);
                        set_model_status.set(Some("Checking model compatibility...".to_string()));
                        match commands::validate_model(&provider, &selected_model).await {
                            Ok(result) if result.text_ok && result.vision_ok => {
                                set_model_status.set(Some(
                                    "Model works for filament search and print analysis."
                                        .to_string(),
                                ));
                            }
                            Ok(result) => {
                                set_model_status.set(Some(format!(
                                    "{} {}",
                                    result.text_message, result.vision_message
                                )));
                            }
                            Err(e) => {
                                set_model_status.set(Some(format!("Model check failed: {}", e)));
                            }
                        }
                        set_model_checking.set(false);
                    }
                }
                Err(e) => {
                    set_models_error.set(Some(e));
                    set_models_loading.set(false);
                }
            }
        });
    };

    let on_theme_change = move |ev: leptos::ev::Event| {
        let new_theme = event_target_value(&ev);
        theme_ctx.set_theme.set(new_theme.clone());
        spawn_local(async move {
            let _ = commands::set_preference("theme", &new_theme).await;
        });
    };

    let save_local_url = move |_| {
        let url = local_url.get();
        spawn_local(async move {
            match commands::set_preference("local_mcp_url", &url).await {
                Ok(()) => set_local_url_status.set(Some("Local server URL saved".to_string())),
                Err(e) => set_local_url_status.set(Some(format!("Failed: {}", e))),
            }
        });
    };

    let set_filament_ai_mode = move |enabled: bool| {
        let value = if enabled { "true" } else { "false" };
        set_filament_ai_enabled.set(enabled);
        spawn_local(async move {
            match commands::set_preference("filament_search_use_ai", value).await {
                Ok(()) => {
                    // Bug fix: previously we mutated the local flags copy
                    // synchronously, so the UI could unlock analysis even
                    // when the backend rejected the change or vision was
                    // missing. Re-fetch canonical flags from the backend.
                    if let Ok(flags) = commands::get_feature_flags().await {
                        ff_ctx.set_flags.set(flags);
                    }
                    set_filament_ai_status.set(Some(if enabled {
                        "AI enabled — Print Analysis is available.".to_string()
                    } else {
                        "Web-only mode — specs pulled from manufacturer sites. Print Analysis disabled."
                            .to_string()
                    }));
                }
                Err(e) => {
                    // Roll the checkbox back if the backend rejected the change.
                    set_filament_ai_enabled.set(!enabled);
                    set_filament_ai_status.set(Some(format!("Failed to save: {}", e)));
                }
            }
        });
    };

    // Open external URL helper
    let open_url_handler = |url: &'static str| {
        move |ev: leptos::ev::MouseEvent| {
            ev.prevent_default();
            let url = url.to_string();
            spawn_local(async move {
                let _ = commands::open_external_url(&url).await;
            });
        }
    };

    view! {
        <div class="page settings-page">
            <HealthHero />

            <section class="settings-section">
                <h2 class="nd-label settings-section-title">"Filament Search Mode"</h2>
                <p class="section-description">
                    "Choose whether BambuMate should use AI features (search + print analysis) or web-only filament lookup."
                </p>

                <div class="form-group">
                    <div class="wizard-mode-cards">
                        <div
                            class={move || if filament_ai_enabled.get() { "wizard-mode-card selected" } else { "wizard-mode-card" }}
                            on:click=move |_| set_filament_ai_mode(true)
                        >
                            <h4>"Use AI Provider (Recommended)"</h4>
                            <p>
                                "Use your configured AI provider for filament spec extraction and Print Analysis."
                            </p>
                            <ul class="wizard-mode-features">
                                <li>"✓ AI-powered filament spec extraction"</li>
                                <li>"✓ Print Analysis (defect detection)"</li>
                                <li>"✓ Better handling for niche materials"</li>
                            </ul>
                            <p class="wizard-mode-note">"Requires a configured API key/provider."</p>
                        </div>

                        <div
                            class={move || if !filament_ai_enabled.get() { "wizard-mode-card selected" } else { "wizard-mode-card" }}
                            on:click=move |_| set_filament_ai_mode(false)
                        >
                            <h4>"Use Manufacturer Specs Only"</h4>
                            <p>
                                "Use manufacturer sites and SpoolScout without any AI provider."
                            </p>
                            <ul class="wizard-mode-features">
                                <li>"✓ Web/manufacturer spec lookup"</li>
                                <li>"✓ No AI API key required"</li>
                                <li>"✗ Print Analysis disabled"</li>
                            </ul>
                            <p class="wizard-mode-note">"Free mode for search without AI."</p>
                        </div>
                    </div>
                    {move || filament_ai_status.get().map(|msg| {
                        let is_disabled = msg.contains("Web-only");
                        view! {
                            <span class={if is_disabled { "status-text status-warning" } else { "status-text status-success" }}>
                                {msg}
                            </span>
                        }
                    })}
                </div>
            </section>

            <PreferredBrands />

            <section class="settings-section">
                <h2 class="nd-label settings-section-title">"Appearance"</h2>
                <p class="section-description">"Choose how BambuMate looks."</p>

                <div class="form-group">
                    <label for="theme-select">"Theme"</label>
                    <div class="theme-picker">
                        <select
                            id="theme-select"
                            class="input"
                            on:change=on_theme_change
                            prop:value=move || theme_ctx.theme.get()
                        >
                            <option value="bambu" selected=move || theme_ctx.theme.get() == "bambu">"Light"</option>
                            <option value="dark" selected=move || theme_ctx.theme.get() == "dark">"Dark"</option>
                        </select>
                    </div>
                    <div class="theme-preview-grid">
                        <button
                            type="button"
                            class="theme-preview-card"
                            class:active=move || theme_ctx.theme.get() == "bambu"
                            on:click=on_bambu_theme
                        >
                            <span class="theme-preview-header">
                            <span>"Light"</span>
                                <span class="theme-preview-badge">"Theme"</span>
                            </span>
                            <span class="theme-preview-frame theme-preview-frame-light" data-theme="bambu">
                                <span class="theme-preview-sidebar"></span>
                                <span class="theme-preview-canvas">
                                    <span class="theme-preview-line short"></span>
                                    <span class="theme-preview-line"></span>
                                    <span class="theme-preview-pill"></span>
                                </span>
                            </span>
                        </button>
                        <button
                            type="button"
                            class="theme-preview-card"
                            class:active=move || theme_ctx.theme.get() == "dark"
                            on:click=on_dark_theme
                        >
                            <span class="theme-preview-header">
                                <span>"Dark"</span>
                                <span class="theme-preview-badge">"Focus"</span>
                            </span>
                            <span class="theme-preview-frame theme-preview-frame-dark" data-theme="dark">
                                <span class="theme-preview-sidebar"></span>
                                <span class="theme-preview-canvas">
                                    <span class="theme-preview-line short"></span>
                                    <span class="theme-preview-line"></span>
                                    <span class="theme-preview-pill"></span>
                                </span>
                            </span>
                        </button>
                    </div>
                </div>
            </section>

            {move || filament_ai_enabled.get().then(|| view! {
                <section class="settings-section">
                    <h2 class="nd-label settings-section-title">"API Keys"</h2>
                    <p class="section-description">"API keys are stored securely in your system keychain."</p>

                    <ApiKeyForm
                        service_name="Claude API Key"
                        service_id="bambumate-claude-api"
                        placeholder="sk-ant-..."
                    />
                    <span class="status-text">
                        <button class="link-btn" on:click=open_url_handler("https://console.anthropic.com/account/keys")>"Get Claude API key"</button>
                    </span>
                    <ApiKeyForm
                        service_name="OpenAI API Key"
                        service_id="bambumate-openai-api"
                        placeholder="sk-..."
                    />
                    <span class="status-text">
                        <button class="link-btn" on:click=open_url_handler("https://platform.openai.com/api-keys")>"Get OpenAI API key"</button>
                    </span>
                    <ApiKeyForm
                        service_name="Kimi K2 API Key"
                        service_id="bambumate-kimi-api"
                        placeholder="sk-..."
                    />
                    <span class="status-text">
                        <button class="link-btn" on:click=open_url_handler("https://platform.moonshot.cn/console/api-keys")>"Get Kimi API key"</button>
                    </span>
                    <ApiKeyForm
                        service_name="OpenRouter API Key"
                        service_id="bambumate-openrouter-api"
                        placeholder="sk-or-..."
                    />
                    <span class="status-text">
                        <button class="link-btn" on:click=open_url_handler("https://openrouter.ai/keys")>"Get OpenRouter API key"</button>
                    </span>
                </section>
            })}

            <section class="settings-section">
                <h2 class="nd-label settings-section-title">"Model Configuration"</h2>
                <p class="section-description">"Select which AI provider and model to use for analysis."</p>

                <div class="form-group">
                    <label for="ai-provider">"AI Provider"</label>
                    <select
                        id="ai-provider"
                        class="input"
                        on:change=move |ev| {
                            set_ai_provider.set(event_target_value(&ev));
                        }
                        prop:value=move || ai_provider.get()
                    >
                        <option value="claude" selected=move || ai_provider.get() == "claude">"Claude (Anthropic)"</option>
                        <option value="openai" selected=move || ai_provider.get() == "openai">"OpenAI"</option>
                        <option value="kimi" selected=move || ai_provider.get() == "kimi">"Kimi K2 (Moonshot)"</option>
                        <option value="openrouter" selected=move || ai_provider.get() == "openrouter">"OpenRouter"</option>
                        <option value="local" selected=move || ai_provider.get() == "local">"Local Server"</option>
                    </select>
                </div>

                <Show when=move || ai_provider.get() == "local">
                    <div class="form-group">
                        <label for="local-url">"Local Server URL"</label>
                        <p class="section-description">"URL of your OpenAI-compatible local server (LM Studio, Ollama, llama.cpp, etc.)."</p>
                        <div class="input-row">
                            <input
                                id="local-url"
                                type="text"
                                placeholder="http://localhost:1234"
                                class="input"
                                prop:value=move || local_url.get()
                                on:input=move |ev| {
                                    set_local_url.set(event_target_value(&ev));
                                }
                            />
                            <button class="btn btn-save" on:click=save_local_url>"Save"</button>
                        </div>
                        <Show when=move || local_url_status.get().is_some()>
                            <span class="status-text">{move || local_url_status.get().unwrap_or_default()}</span>
                        </Show>
                    </div>
                </Show>

                <div class="form-group">
                    <label for="ai-model">"Model"</label>
                    <Show when=move || !vision_available.get() && !models_loading.get() && models_error.get().is_none()>
                        <div class="status-text status-error" style="margin-bottom: 0.5rem;">
                            <strong>"No vision-capable model on this account. "</strong>
                            "Print analysis and defect detection are disabled. "
                            "Enable \"Show all models\" to pick a text-only model for filament search, or switch providers."
                        </div>
                    </Show>
                    <Show when=move || catalog_recommended.get().is_some() && vision_available.get()>
                        <div class="status-text" style="margin-bottom: 0.5rem;">
                            "Recommended: latest non-preview vision model, cheapest in its release cohort."
                        </div>
                    </Show>
                    <label class="checkbox-label" style="margin-bottom: 0.5rem; display: inline-flex; gap: 0.4rem;">
                        <input
                            type="checkbox"
                            prop:checked=move || show_all_models.get()
                            on:change=move |ev| {
                                use wasm_bindgen::JsCast;
                                let target = ev.target().unwrap().unchecked_into::<web_sys::HtmlInputElement>();
                                set_show_all_models.set(target.checked());
                            }
                        />
                        "Show all models (include text-only)"
                    </label>
                    <div class="input-row">
                        <Show
                            when=move || !models_loading.get() && models_error.get().is_none() && !models.get().is_empty()
                            fallback=move || {
                                if models_loading.get() {
                                    view! {
                                        <select class="input" disabled=true>
                                            <option>"Loading models..."</option>
                                        </select>
                                    }.into_any()
                                } else if let Some(err) = models_error.get() {
                                    view! {
                                        <select class="input" disabled=true>
                                            <option>{err}</option>
                                        </select>
                                    }.into_any()
                                } else {
                                    view! {
                                        <select class="input" disabled=true>
                                            <option>"No models available"</option>
                                        </select>
                                    }.into_any()
                                }
                            }
                        >
                            <select
                                id="ai-model"
                                class="input"
                                on:change=move |ev| {
                                    let model = event_target_value(&ev);
                                    let provider = ai_provider.get_untracked();
                                    set_ai_model.set(model.clone());
                                    set_model_status.set(Some("Checking model compatibility...".to_string()));
                                    set_model_checking.set(true);
                                    spawn_local(async move {
                                        match commands::validate_model(&provider, &model).await {
                                            Ok(result) if result.text_ok && result.vision_ok => {
                                                set_model_status.set(Some(
                                                    "Model works for filament search and print analysis.".to_string()
                                                ));
                                            }
                                            Ok(result) => {
                                                set_model_status.set(Some(format!(
                                                    "{} {}",
                                                    result.text_message, result.vision_message
                                                )));
                                            }
                                            Err(e) => {
                                                set_model_status.set(Some(format!("Model check failed: {}", e)));
                                            }
                                        }
                                        set_model_checking.set(false);
                                    });
                                }
                                prop:value=move || ai_model.get()
                            >
                                <option value="">"-- Select a model --"</option>
                                {move || {
                                    let show_all = show_all_models.get();
                                    models.get().into_iter().filter(|m| show_all || m.vision).map(|m| {
                                        let id = m.id.clone();
                                        let display_base = if m.name != m.id {
                                            format!("{} ({})", m.name, m.id)
                                        } else {
                                            m.id.clone()
                                        };
                                        let mut display = if m.recommended {
                                            format!("Recommended — {}", display_base)
                                        } else {
                                            display_base
                                        };
                                        if !m.vision {
                                            display.push_str(" · text-only");
                                        }
                                        if m.is_preview {
                                            display.push_str(" · preview");
                                        }
                                        if let (Some(inp), Some(out)) = (m.input_cost, m.output_cost) {
                                            display.push_str(&format!(" · ${:.2}/${:.2} per Mtok", inp, out));
                                        }
                                        if m.unverified {
                                            display.push_str(" · unverified");
                                        }
                                        let is_selected = ai_model.get() == id;
                                        view! {
                                            <option value={id} selected=is_selected>{display}</option>
                                        }
                                    }).collect::<Vec<_>>()
                                }}
                            </select>
                        </Show>
                        <button class="btn btn-secondary" on:click=refresh_models title="Refresh model list">
                            "Refresh"
                        </button>
                        <button class="btn btn-save" on:click=save_model_config>"Save"</button>
                    </div>
                    <Show when=move || model_status.get().is_some()>
                        <span class={move || {
                            let msg = model_status.get().unwrap_or_default().to_lowercase();
                            // A saved text-only model says why vision "failed".
                            if msg.contains("failed") && !msg.starts_with("saved") {
                                "status-text status-error"
                            } else if model_checking.get() {
                                "status-text"
                            } else {
                                "status-text status-success"
                            }
                        }}>{move || model_status.get().unwrap_or_default()}</span>
                    </Show>
                </div>
            </section>

            <PrinterSettings />

            <section class="settings-section settings-camera">
                <h2 class="nd-label settings-section-title">"Camera"</h2>
                <p class="section-description">"The printer's camera, over your local network only."</p>
                <CameraSwitch pref="camera_live_view" id="camera-live-view" label="Live view"
                    note="Shows the camera on Printer → Live and Home." />
                <CameraSwitch pref="camera_snapshots" id="camera-snapshots" label="Journal snapshots"
                    note="Photographs each print after the first layer, half way and at the end." />
            </section>

            <section class="settings-section">
                <h2 class="nd-label settings-section-title">"Application"</h2>
                <p class="section-description">"Configure application paths and preferences."</p>

                <div class="form-group">
                    <label for="bambu-path">"Bambu Studio Configuration Path"</label>
                    <p class="section-description">
                        "The folder where Bambu Studio stores profiles. On Windows: %APPDATA%\\BambuStudio. On macOS: ~/Library/Application Support/BambuStudio"
                    </p>
                    <div class="input-with-buttons">
                        <input
                            id="bambu-path"
                            type="text"
                            placeholder=move || {
                                if is_macos_host() {
                                    "e.g. /Users/you/Library/Application Support/BambuStudio"
                                } else {
                                    "e.g. C:\\Users\\You\\AppData\\Roaming\\BambuStudio"
                                }
                            }
                            class="input"
                            prop:value=move || bambu_path.get()
                            on:input=move |ev| {
                                set_bambu_path.set(event_target_value(&ev));
                            }
                        />
                        <button
                            class="btn btn-secondary btn-sm"
                            on:click=on_search_path
                            disabled=move || is_searching_path.get()
                        >
                            {move || if is_searching_path.get() { "..." } else { "Search" }}
                        </button>
                        <button class="btn btn-secondary btn-sm" on:click=on_browse_path>"Browse"</button>
                        <button class="btn btn-save" on:click=save_bambu_path>"Save"</button>
                    </div>
                    <Show when=move || path_status.get().is_some()>
                        <span class={move || if path_valid.get() { "status-text status-success" } else { "status-text status-warning" }}>
                            {move || path_status.get().unwrap_or_default()}
                        </span>
                    </Show>
                </div>

                <div class="form-group">
                    <label for="stl-watch-dir">"STL Watch Directory"</label>
                    <p class="section-description">"Watch a folder for incoming .stl files from OpenSCAD Studio."</p>
                    <div class="input-row">
                        <input
                            id="stl-watch-dir"
                            type="text"
                            placeholder="/path/to/stl/output"
                            class="input"
                            prop:value=move || stl_watch_dir.get()
                            on:input=move |ev| {
                                set_stl_watch_dir.set(event_target_value(&ev));
                            }
                        />
                        <button class="btn btn-save" on:click=save_stl_watch_dir>"Save"</button>
                    </div>
                    <Show when=move || stl_status.get().is_some()>
                        <span class="status-text">{move || stl_status.get().unwrap_or_default()}</span>
                    </Show>
                </div>

                <SlicerSettingsSection />
            </section>

            <section class="settings-section settings-section-danger">
                <h2 class="nd-label settings-section-title">"Reset / Clean Installation"</h2>
                <p class="section-description">
                    "Delete all BambuMate preferences and stored API keys to return to a fresh installation state. "
                    "This will not affect your Bambu Studio profiles or configuration."
                </p>

                <Show when=move || !reset_confirm.get()>
                    <button
                        class="btn btn-danger"
                        on:click=move |_| set_reset_confirm.set(true)
                        disabled=move || resetting.get()
                    >"Reset for Clean Installation"</button>
                </Show>

                <Show when=move || reset_confirm.get() && !resetting.get()>
                    <div class="reset-confirm">
                        <p class="reset-confirm-warning">
                            "Are you sure? This will clear all settings, API keys, and preferences. "
                            "You will need to complete the setup wizard again."
                        </p>
                        <div class="input-row">
                            <button
                                class="btn btn-danger"
                                on:click=move |_| {
                                    set_resetting.set(true);
                                    set_reset_confirm.set(false);
                                    spawn_local(async move {
                                        let result = commands::reset_to_clean_install().await;
                                        // The printer was removed too (or may
                                        // have been, if the reset failed part way).
                                        if let Some(printer) = use_printer {
                                            printer.config_changed();
                                        }
                                        match result {
                                            Ok(()) => {
                                                set_reset_status.set(Some("Reset complete. Reload the application to start fresh.".to_string()));
                                            }
                                            Err(e) => {
                                                set_reset_status.set(Some(format!("Reset failed: {}", e)));
                                            }
                                        }
                                        set_resetting.set(false);
                                    });
                                }
                            >"Yes, Reset Everything"</button>
                            <button
                                class="btn btn-secondary"
                                on:click=move |_| set_reset_confirm.set(false)
                            >"Cancel"</button>
                        </div>
                    </div>
                </Show>

                <Show when=move || resetting.get()>
                    <span class="status-text">"Resetting..."</span>
                </Show>

                <Show when=move || reset_status.get().is_some()>
                    <span class="status-text status-warning">{move || reset_status.get().unwrap_or_default()}</span>
                </Show>
            </section>
        </div>
    }
}
