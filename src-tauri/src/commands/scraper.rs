use keyring::Entry;
use serde::Serialize;
use tauri::Manager;
use tauri_plugin_store::StoreExt;
use tracing::{info, warn};

use crate::scraper::catalog::{CatalogEntry, CatalogMatch, FilamentCatalog};
use crate::scraper::http_client::ScraperHttpClient;
use crate::scraper::types::{FilamentSpecs, NozzleTuning};

/// Get the configured AI provider from preferences, defaulting to "claude".
pub(crate) fn get_ai_provider(app: &tauri::AppHandle) -> Result<String, String> {
    let store = app.store("preferences.json").map_err(|e| {
        warn!("Failed to open preferences store: {}", e);
        e.to_string()
    })?;
    let provider = store
        .get("ai_provider")
        .and_then(|v| v.as_str().map(|s| s.to_string()))
        .unwrap_or_else(|| "claude".to_string());
    Ok(provider)
}

/// Returns `true` when AI is enabled for filament search (default), `false` for web-only mode.
pub(crate) fn use_ai_for_filament(app: &tauri::AppHandle) -> bool {
    let store = match app.store("preferences.json").ok() {
        Some(s) => s,
        None => return true,
    };
    store
        .get("filament_search_use_ai")
        .and_then(|v| v.as_str().map(|s| s != "false"))
        .unwrap_or(true)
}

/// The configured AI model, or the provider's recommended one when none was
/// chosen (the setup wizard can save a provider alone).
pub(crate) fn get_ai_model(app: &tauri::AppHandle) -> Result<String, String> {
    let store = app.store("preferences.json").map_err(|e| {
        warn!("Failed to open preferences store: {}", e);
        e.to_string()
    })?;
    let model = store
        .get("ai_model")
        .and_then(|v| v.as_str().map(|s| s.to_string()))
        .filter(|s| !s.trim().is_empty());
    match model {
        Some(model) => Ok(model),
        None => Ok(crate::model_catalog::default_model(&get_ai_provider(app)?)),
    }
}

/// Get the API key from the system keychain for the given provider.
/// For the "local" provider, returns the configured local server URL
/// (used by the extraction layer to connect to the server).
pub(crate) fn get_api_key_for_provider(
    app: &tauri::AppHandle,
    provider: &str,
) -> Result<String, String> {
    if provider == "local" {
        // Return the local server URL so the extraction layer knows where to connect
        let store = app.store("preferences.json").ok();
        return Ok(store
            .and_then(|s| {
                s.get("local_mcp_url")
                    .and_then(|v| v.as_str().map(|s| s.to_string()))
                    .filter(|s| !s.is_empty())
            })
            .unwrap_or_else(|| "http://localhost:1234".to_string()));
    }
    let service = match provider {
        "claude" => "bambumate-claude-api",
        "openai" => "bambumate-openai-api",
        "kimi" => "bambumate-kimi-api",
        "openrouter" => "bambumate-openrouter-api",
        _ => {
            return Err(format!(
                "Unknown AI provider: '{}'. Supported: claude, openai, kimi, openrouter, local",
                provider
            ))
        }
    };
    let entry = Entry::new(service, "bambumate").map_err(|e| e.to_string())?;
    match entry.get_password() {
        Ok(key) => Ok(key),
        Err(keyring::Error::NoEntry) => Err(format!(
            "No API key configured for '{}'. Please set it in Settings.",
            provider
        )),
        Err(e) => Err(format!("Failed to read API key for '{}': {}", provider, e)),
    }
}

/// Get the cache directory for the app, creating it if needed.
fn get_cache_dir(app: &tauri::AppHandle) -> Result<std::path::PathBuf, String> {
    let cache_dir = app
        .path()
        .app_data_dir()
        .map_err(|e| format!("Failed to resolve app data directory: {}", e))?;
    std::fs::create_dir_all(&cache_dir)
        .map_err(|e| format!("Failed to create app data directory: {}", e))?;
    Ok(cache_dir)
}

/// Search for filament specifications by name.
/// Checks the cache first; if not cached, fetches from the web using
/// the configured AI provider for spec extraction.
/// When AI is disabled (`filament_search_use_ai = false`), uses pure HTML extraction.
#[tauri::command]
pub async fn search_filament(
    app: tauri::AppHandle,
    filament_name: String,
) -> Result<FilamentSpecs, String> {
    info!("search_filament called for: {}", filament_name);

    let cache_dir = get_cache_dir(&app)?;

    if !use_ai_for_filament(&app) {
        info!(
            "web-only mode: using html_extractor for '{}'",
            filament_name
        );
        return crate::scraper::search_filament_web_only(&filament_name, &cache_dir).await;
    }

    let provider = get_ai_provider(&app)?;
    let model = get_ai_model(&app)?;
    let api_key = get_api_key_for_provider(&app, &provider)?;

    info!(
        "Using AI provider '{}' model '{}' for extraction",
        provider, model
    );

    crate::scraper::search_filament(&filament_name, &provider, &model, &api_key, &cache_dir).await
}

/// Look up cached filament specs without any network requests.
/// Returns null if the filament is not cached or the cache has expired.
#[tauri::command]
pub async fn get_cached_filament(
    app: tauri::AppHandle,
    filament_name: String,
) -> Result<Option<FilamentSpecs>, String> {
    info!("get_cached_filament called for: {}", filament_name);

    let cache_dir = get_cache_dir(&app)?;
    crate::scraper::search_filament_cached_only(&filament_name, &cache_dir).await
}

/// Clear expired entries from the filament specification cache.
/// Returns the number of entries removed.
#[tauri::command]
pub async fn clear_filament_cache(app: tauri::AppHandle) -> Result<usize, String> {
    info!("clear_filament_cache called");

    let cache_dir = get_cache_dir(&app)?;
    crate::scraper::clear_expired_cache(&cache_dir).await
}

/// Extract filament specs from a user-provided URL.
/// In AI mode: sends raw HTML to the LLM for extraction.
/// In web-only mode: uses pure HTML parsing (json-ld, tables, regex) — no API key needed.
#[tauri::command]
pub async fn extract_specs_from_url(
    app: tauri::AppHandle,
    url: String,
    filament_name: String,
) -> Result<FilamentSpecs, String> {
    info!(
        "extract_specs_from_url called for '{}' from '{}'",
        filament_name, url
    );

    let cache_dir = get_cache_dir(&app)?;
    let http_client = crate::scraper::http_client::ScraperHttpClient::shared();

    let html = http_client.fetch_page(&url).await?;
    if html.trim().is_empty() || html.len() < 100 {
        return Err(format!(
            "The page at '{}' returned no content. The site may require JavaScript \
             or authentication. Try a different URL.",
            url
        ));
    }

    // Web-only path: pure HTML parsing, no API key
    if !use_ai_for_filament(&app) {
        info!("web-only mode: extracting specs from URL via html_extractor");
        let mut specs = crate::scraper::html_extractor::extract(&html, &filament_name);
        specs.source_url = url.clone();

        // Cache the result
        let db_path = cache_dir.join("filament_cache.db");
        let store_name = filament_name.clone();
        let store_specs = specs.clone();
        let _ = tokio::task::spawn_blocking(move || {
            if let Ok(cache) = crate::scraper::cache::FilamentCache::new(&db_path) {
                let _ = cache.put(&store_name, &store_specs, 30);
            }
        })
        .await;

        return Ok(specs);
    }

    // AI path
    let provider = get_ai_provider(&app)?;
    let model = get_ai_model(&app)?;
    let api_key = get_api_key_for_provider(&app, &provider)?;

    // Send raw HTML directly to LLM — much better at extracting structured data
    let mut specs = crate::scraper::extraction::extract_specs_from_html(
        &html,
        &filament_name,
        &provider,
        &model,
        &api_key,
    )
    .await?;
    specs.source_url = url.clone();

    // If HTML extraction got low confidence, fall back to text extraction,
    // unless all of the text was just sent.
    if specs.extraction_confidence < 0.3 && !crate::scraper::prompts::all_text_was_sent(&html) {
        info!(
            "HTML extraction got low confidence ({:.2}), trying text extraction fallback",
            specs.extraction_confidence
        );
        let text = crate::scraper::http_client::ScraperHttpClient::html_to_text(&html);
        if !text.trim().is_empty() && text.len() >= 100 {
            if let Ok(text_specs) = crate::scraper::extraction::extract_specs(
                &text,
                &filament_name,
                &provider,
                &model,
                &api_key,
            )
            .await
            {
                if text_specs.extraction_confidence > specs.extraction_confidence {
                    specs = text_specs;
                    specs.source_url = url.clone();
                }
            }
        }
    }

    // Cache the result
    let db_path = cache_dir.join("filament_cache.db");
    let store_name = filament_name.clone();
    let store_specs = specs.clone();
    let _ = tokio::task::spawn_blocking(move || {
        if let Ok(cache) = crate::scraper::cache::FilamentCache::new(&db_path) {
            let _ = cache.put(&store_name, &store_specs, 30);
        }
    })
    .await;

    Ok(specs)
}

// ============================================================================
// Catalog commands - for autocomplete-style filament search
// ============================================================================

/// Status of the local filament catalog.
#[derive(Debug, Clone, Serialize)]
pub struct CatalogStatus {
    pub entry_count: usize,
    pub needs_refresh: bool,
}

/// Get the catalog database path.
pub(crate) fn get_catalog_path(app: &tauri::AppHandle) -> Result<std::path::PathBuf, String> {
    let cache_dir = get_cache_dir(app)?;
    Ok(cache_dir.join("filament_catalog.db"))
}

/// Get catalog status: entry count and whether it needs refresh.
#[tauri::command]
pub async fn get_catalog_status(app: tauri::AppHandle) -> Result<CatalogStatus, String> {
    let db_path = get_catalog_path(&app)?;

    tokio::task::spawn_blocking(move || {
        let catalog = FilamentCatalog::new(&db_path)?;
        Ok(CatalogStatus {
            entry_count: catalog.count()?,
            needs_refresh: catalog.needs_refresh()?,
        })
    })
    .await
    .map_err(|e| format!("Catalog status task panicked: {}", e))?
}

/// Refresh the catalog by fetching all filaments from SpoolScout.
/// This fetches ~200 filaments across all brands.
#[tauri::command]
pub async fn refresh_catalog(app: tauri::AppHandle) -> Result<CatalogStatus, String> {
    info!("refresh_catalog called - fetching from SpoolScout");

    // One crawl at a time: it takes half a minute, and reopening the page
    // would start another. A call that had to wait takes the first one's result.
    static REFRESHING: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
    let _refreshing = match REFRESHING.try_lock() {
        Ok(guard) => guard,
        Err(_) => {
            let guard = REFRESHING.lock().await;
            let status = get_catalog_status(app.clone()).await?;
            if status.entry_count > 0 && !status.needs_refresh {
                return Ok(status);
            }
            guard
        }
    };

    let db_path = get_catalog_path(&app)?;
    let http_client = ScraperHttpClient::shared();

    // Fetch catalog entries from SpoolScout
    let fetched = crate::scraper::catalog::fetch_catalog(http_client).await?;

    // Store in database
    let entry_count = tokio::task::spawn_blocking(move || {
        let catalog = FilamentCatalog::new(&db_path)?;
        catalog.refresh(&fetched.entries, &fetched.failed_brands)?;
        catalog.count()
    })
    .await
    .map_err(|e| format!("Catalog refresh task panicked: {}", e))??;

    info!("Catalog refresh complete: {} entries", entry_count);
    Ok(CatalogStatus {
        entry_count,
        needs_refresh: false,
    })
}

/// Search the local catalog for filaments matching the query.
/// Returns up to `limit` matches sorted by relevance.
/// If catalog is empty or stale, returns empty list (frontend should call refresh_catalog).
#[tauri::command]
pub async fn search_catalog(
    app: tauri::AppHandle,
    query: String,
    limit: Option<usize>,
) -> Result<Vec<CatalogMatch>, String> {
    let db_path = get_catalog_path(&app)?;
    let limit = limit.unwrap_or(10);

    tokio::task::spawn_blocking(move || {
        let catalog = FilamentCatalog::new(&db_path)?;
        catalog.search(&query, limit)
    })
    .await
    .map_err(|e| format!("Catalog search task panicked: {}", e))?
}

/// Fetch full specifications for a specific catalog entry.
/// Uses the entry's URL to fetch and extract specs via LLM.
/// Generate specs from AI knowledge (no web scraping).
/// This is the ultimate fallback when the user just wants to ask the AI
/// for recommended settings based on its training knowledge.
#[tauri::command]
pub async fn generate_specs_from_ai(
    app: tauri::AppHandle,
    filament_name: String,
) -> Result<FilamentSpecs, String> {
    info!("generate_specs_from_ai called for: {}", filament_name);

    let provider = get_ai_provider(&app)?;
    let model = get_ai_model(&app)?;
    let api_key = get_api_key_for_provider(&app, &provider)?;
    let cache_dir = get_cache_dir(&app)?;

    // Check cache first
    let cache_key = filament_name.clone();
    let db_path = cache_dir.join("filament_cache.db");
    let db_path_clone = db_path.clone();
    let cache_key_clone = cache_key.clone();

    let cached = tokio::task::spawn_blocking(move || {
        let cache = crate::scraper::cache::FilamentCache::new(&db_path_clone)?;
        cache.get(&cache_key_clone)
    })
    .await
    .map_err(|e| format!("Cache task panicked: {}", e))?;

    // A weak answer from the web shares the name's cache entry; asking the AI
    // is how the user gets past it.
    if let Ok(Some(specs)) = cached {
        if specs.source_url == "ai-knowledge" || specs.extraction_confidence >= 0.7 {
            info!("Cache hit for AI knowledge query '{}'", cache_key);
            return Ok(specs);
        }
    }

    // Generate from AI knowledge
    let specs = crate::scraper::extraction::generate_specs_from_knowledge(
        &filament_name,
        &provider,
        &model,
        &api_key,
    )
    .await?;

    // Cache the result
    let store_key = cache_key.clone();
    let store_specs = specs.clone();
    let _ = tokio::task::spawn_blocking(move || {
        if let Ok(cache) = crate::scraper::cache::FilamentCache::new(&db_path) {
            // A guess must not replace a better page result under the same name.
            let _ = cache.put_if_better(&store_key, &store_specs, 30);
        }
    })
    .await;

    Ok(specs)
}

/// Review a spec sheet for a specific nozzle size using the configured AI.
///
/// `target_printer` is a Bambu printer label such as
/// `"Bambu Lab X1 Carbon 0.2 nozzle"`; the nozzle diameter is parsed from it.
///
/// Scraped specs describe the filament as measured on a standard 0.4 mm nozzle,
/// so this asks the AI which nozzle-dependent settings should differ, then
/// clamps the answer to the app's hard per-nozzle limits. The caller passes the
/// returned specs to `generate_profile_from_specs` for that printer.
#[tauri::command]
pub async fn tune_specs_for_nozzle(
    app: tauri::AppHandle,
    specs: FilamentSpecs,
    target_printer: String,
) -> Result<NozzleTuning, String> {
    let nozzle_diameter = crate::profile::nozzle::parse_nozzle_diameter(&target_printer)
        .ok_or_else(|| {
            format!(
                "Could not determine a nozzle diameter from target printer '{}'",
                target_printer
            )
        })?;

    info!(
        "tune_specs_for_nozzle called for {} {} at {}mm",
        specs.brand, specs.serial, nozzle_diameter
    );

    let filament_name = format!("{} {} {}", specs.brand, specs.material, specs.serial)
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");

    let provider = get_ai_provider(&app)?;
    let model = get_ai_model(&app)?;
    let api_key = get_api_key_for_provider(&app, &provider)?;

    crate::scraper::extraction::tune_specs_for_nozzle(
        &specs,
        &filament_name,
        nozzle_diameter,
        &provider,
        &model,
        &api_key,
    )
    .await
}

#[tauri::command]
pub async fn fetch_filament_from_catalog(
    app: tauri::AppHandle,
    entry: CatalogEntry,
) -> Result<FilamentSpecs, String> {
    info!(
        "fetch_filament_from_catalog called for: {} {}",
        entry.brand, entry.name
    );

    let cache_dir = get_cache_dir(&app)?;
    let cache_key = format!("{} {}", entry.brand, entry.name);
    let db_path = cache_dir.join("filament_cache.db");

    // Check cache first
    let cache_key_clone = cache_key.clone();
    let db_path_clone = db_path.clone();
    let cached = tokio::task::spawn_blocking(move || {
        let cache = crate::scraper::cache::FilamentCache::new(&db_path_clone)?;
        cache.get(&cache_key_clone)
    })
    .await
    .map_err(|e| format!("Cache task panicked: {}", e))?;

    if let Ok(Some(specs)) = cached {
        info!("Cache hit for catalog entry '{}'", cache_key);
        return Ok(specs);
    }

    let http_client = ScraperHttpClient::shared();
    let html = http_client.fetch_page(&entry.full_url).await?;
    if html.trim().is_empty() {
        return Err(format!("Empty page content from {}", entry.full_url));
    }

    let filament_name = format!("{} {}", entry.brand, entry.name);

    let mut specs = if !use_ai_for_filament(&app) {
        // Web-only: pure HTML extraction
        info!(
            "web-only mode: using html_extractor for catalog entry '{}'",
            filament_name
        );
        crate::scraper::html_extractor::extract(&html, &filament_name)
    } else {
        // AI path
        let provider = get_ai_provider(&app)?;
        let model = get_ai_model(&app)?;
        let api_key = get_api_key_for_provider(&app, &provider)?;
        let text = ScraperHttpClient::html_to_text(&html);
        if text.trim().is_empty() {
            return Err(format!("Empty page content from {}", entry.full_url));
        }
        crate::scraper::extraction::extract_specs(
            &text,
            &filament_name,
            &provider,
            &model,
            &api_key,
        )
        .await?
    };

    specs.source_url = entry.full_url;

    // Validate
    let warnings = crate::scraper::validation::validate_specs(&specs);
    for w in &warnings {
        warn!(
            "Validation warning for '{}': {} (field: {}, value: {})",
            cache_key, w.message, w.field, w.value
        );
    }

    // Cache
    let store_key = cache_key.clone();
    let store_specs = specs.clone();
    let _ = tokio::task::spawn_blocking(move || {
        if let Ok(cache) = crate::scraper::cache::FilamentCache::new(&db_path) {
            let _ = cache.put(&store_key, &store_specs, 30);
        }
    })
    .await;

    Ok(specs)
}
