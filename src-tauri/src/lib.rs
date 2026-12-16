#![recursion_limit = "256"]

pub mod advisor;
pub mod agent;
pub mod analyzer;
pub mod calibration;
pub mod camera;
mod commands;
pub mod diagnostics;
pub mod history;
pub mod journal;
pub mod mapper;
pub mod model;
pub mod model_catalog;
pub mod printer;
mod process_command;
pub mod profile;
pub mod scraper;
pub mod slicer;
pub mod stl_watcher;
pub mod str_utils;

/// How long a read or write of one of the SQLite files waits while another
/// connection writes. Normally that is milliseconds, but on a slow disk, or
/// with a virus scanner reading along, 2 seconds ran out and a save failed.
pub(crate) const DB_BUSY_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);

pub use history::{AppliedChange, RefinementHistory, SessionDetail, SessionSummary};

pub fn run() {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
        )
        .init();

    tauri::Builder::default()
        .plugin(tauri_plugin_store::Builder::new().build())
        .plugin(tauri_plugin_dialog::init())
        .plugin(tauri_plugin_opener::init())
        .manage(stl_watcher::StlWatcherState::new())
        .invoke_handler(tauri::generate_handler![
            commands::keychain::set_api_key,
            commands::keychain::get_api_key,
            commands::keychain::delete_api_key,
            commands::config::get_preference,
            commands::config::set_preference,
            commands::config::get_feature_flags,
            commands::config::check_setup_complete,
            commands::config::reset_to_clean_install,
            commands::health::run_health_check,
            commands::health::search_bambu_studio_config,
            commands::health::validate_bambu_studio_path,
            commands::health::pick_config_folder,
            commands::diagnostics::run_diagnostics,
            commands::models::list_models,
            commands::models::validate_model,
            commands::models::get_ai_capabilities,
            commands::models::refresh_model_catalog,
            commands::profile::list_profiles,
            commands::profile::list_system_profiles,
            commands::profile::read_profile_command,
            commands::profile::get_system_profile_count,
            commands::profile::generate_profile_from_specs,
            commands::profile::install_generated_profile,
            commands::profile::delete_profile,
            commands::profile::update_profile_field,
            commands::profile::duplicate_profile,
            commands::profile::extract_specs_from_profile,
            commands::profile::save_profile_specs,
            commands::profile::compare_profiles,
            commands::profile::search_base_profiles,
            commands::profile::refresh_base_profile_index,
            commands::profile::list_target_printer_options,
            commands::preset_sync::list_unsynced_presets,
            commands::preset_sync::repair_preset_sync,
            commands::preset_sync::latest_generated_preset,
            commands::scraper::search_filament,
            commands::scraper::get_cached_filament,
            commands::scraper::clear_filament_cache,
            commands::scraper::extract_specs_from_url,
            commands::scraper::get_catalog_status,
            commands::scraper::refresh_catalog,
            commands::scraper::search_catalog,
            commands::scraper::fetch_filament_from_catalog,
            commands::scraper::generate_specs_from_ai,
            commands::scraper::tune_specs_for_nozzle,
            commands::analyzer::analyze_print,
            commands::analyzer::apply_recommendations,
            commands::history::list_history_sessions,
            commands::history::get_history_session,
            commands::history::revert_to_backup,
            commands::launcher::detect_bambu_studio_path,
            commands::launcher::launch_bambu_studio,
            commands::launcher::open_external_url,
            commands::batch::list_catalog_brands,
            commands::batch::batch_generate_brand,
            commands::slicer::slicer_status,
            commands::slicer::slicer_presets,
            commands::slicer::slicer_get_settings,
            commands::slicer::slicer_set_settings,
            commands::slicer::slicer_slice,
            commands::slicer::slicer_cancel,
            commands::slicer::slicer_jobs,
            commands::slicer::slicer_thumbnail,
            commands::slicer::slicer_open_in_bambu_studio,
            commands::slicer::slicer_clear_cache,
            commands::slicer::slicer_pick_model,
            commands::model_view::model_view,
            commands::advisor::advise,
            commands::advisor::advise_interpret,
            commands::advisor::get_preferred_brands,
            commands::advisor::set_preferred_brands,
            commands::slicer::slicer_stage_model,
            commands::slicer::slicer_model_exists,
            commands::stl_bridge::set_stl_watch_dir,
            commands::stl_bridge::get_stl_watch_dir,
            commands::stl_bridge::list_received_stls,
            commands::stl_bridge::clear_received_stls,
            commands::stl_bridge::dismiss_stl,
            commands::updater::get_app_version,
            commands::updater::check_for_updates,
            commands::agent::agent_readiness,
            commands::agent::agent_models,
            commands::agent::agent_login,
            commands::agent::agent_start,
            commands::agent::agent_open,
            commands::agent::agent_send,
            commands::agent::agent_interrupt,
            commands::agent::agent_answer,
            commands::agent::agent_rewind,
            commands::agent::agent_rewind_preview,
            commands::agent::agent_list_sessions,
            commands::agent::agent_delete_session,
            commands::agent::agent_set_app_state,
            commands::agent::agent_stage_image,
            commands::agent::agent_get_settings,
            commands::agent::agent_set_settings,
            commands::printer::printer_get_config,
            commands::printer::printer_discover,
            commands::printer::printer_test_connection,
            commands::printer::printer_save,
            commands::printer::printer_remove,
            commands::printer::printer_view,
            commands::printer::printer_assign_slot,
            commands::printer::printer_clear_slot,
            commands::journal::journal_list,
            commands::journal::journal_get,
            commands::journal::journal_update,
            commands::journal::journal_add_photo,
            commands::journal::journal_remove_photo,
            commands::journal::journal_delete,
            commands::journal::journal_month_summary,
            commands::journal::journal_last,
            commands::journal::journal_image,
            commands::camera::camera_state,
            commands::camera::camera_watch,
            commands::camera::camera_unwatch,
            commands::camera::camera_still,
            commands::camera::camera_retry,
            commands::calibration::calibration_runs,
            commands::calibration::calibration_start,
            commands::calibration::calibration_set_variant,
            commands::calibration::calibration_defaults,
            commands::calibration::calibration_preview,
            commands::calibration::calibration_save,
            commands::calibration::calibration_record,
            commands::calibration::calibration_undo,
            commands::calibration::calibration_skip,
            commands::calibration::calibration_suggest,
            commands::calibration::calibration_image,
            commands::calibration::calibration_link_candidates,
            commands::calibration::calibration_link_print,
        ])
        .setup(|app| {
            // Apply the user-configured Bambu Studio config folder before any
            // command can run, so path resolution honors it from the start.
            commands::config::sync_bambu_studio_path_override(app.handle());

            // Restore STL watch directory from preferences
            use tauri::Manager;
            use tauri_plugin_store::StoreExt;
            if let Ok(store) = app.store("preferences.json") {
                if let Some(dir) = store
                    .get("stl_watch_dir")
                    .and_then(|v| v.as_str().map(|s| s.to_string()))
                    .filter(|s| !s.is_empty())
                {
                    let state = app.state::<stl_watcher::StlWatcherState>();
                    if let Err(e) = state.start_watching(&dir) {
                        tracing::warn!("Failed to restore STL watcher for {}: {}", dir, e);
                    }
                }
            }

            // -- Slicing with Bambu Studio -----------------------------------
            commands::slicer::start(app.handle());
            commands::slicer::install_auto_slice(app.handle());

            // -- Agent backends --------------------------------------------
            {
                use std::sync::Arc;
                use tauri::Emitter;

                let (tx, _) = tokio::sync::broadcast::channel::<agent::types::AgentEvent>(1024);
                // Subscribe the webview forwarder before anything can publish.
                let mut forward_rx = tx.subscribe();
                let asks = Arc::new(agent::asks::AskBroker::new(tx.clone()));
                let host = Arc::new(agent::host::TauriToolHost::new(app.handle().clone()));
                let codex: Arc<dyn agent::backend::AgentBackend> =
                    Arc::new(agent::codex::CodexBackend::new(
                        Arc::new(agent::codex::ProcessSpawner),
                        tx.clone(),
                        asks.clone(),
                    ));
                let claude = Arc::new(agent::claude::ClaudeBackend::new(
                    Arc::new(agent::claude::ProcessSpawner),
                    Arc::new(agent::claude::KeychainKeys),
                    tx.clone(),
                    asks.clone(),
                ));
                // A broken agent setup (unreadable app-data dir, corrupt
                // session DB) must not stop the rest of the app launching:
                // agent commands report it instead.
                let service = app
                    .path()
                    .app_data_dir()
                    .map_err(|e| e.to_string())
                    .and_then(|app_data| {
                        agent::service::AgentService::new(
                            vec![
                                codex,
                                claude.clone() as Arc<dyn agent::backend::AgentBackend>,
                            ],
                            host.clone(),
                            asks,
                            tx,
                            app_data,
                        )
                    });
                match &service {
                    Ok(svc) => {
                        commands::agent::apply_stored_settings(app.handle(), svc, &claude);
                        tauri::async_runtime::spawn(svc.validator_loop());
                    }
                    Err(e) => tracing::error!("agent service failed to start: {e}"),
                }

                let handle = app.handle().clone();
                tauri::async_runtime::spawn(async move {
                    use tokio::sync::broadcast::error::RecvError;
                    loop {
                        match forward_rx.recv().await {
                            Ok(ev) => {
                                let _ = handle.emit("agent://event", &ev);
                            }
                            Err(RecvError::Lagged(n)) => {
                                tracing::warn!("agent event forwarder lagged by {n}")
                            }
                            Err(RecvError::Closed) => break,
                        }
                    }
                });
                app.manage(commands::agent::AgentSlot::new(service));
                app.manage(host);
                app.manage(claude);
            }

            // -- Printer live connection -------------------------------------
            {
                use std::sync::Arc;

                let data_dir = app.path().app_data_dir().ok();
                let journal_paths = data_dir.as_deref().map(journal::JournalPaths::in_dir);
                let service = printer::service::PrinterService::new(
                    Arc::new(printer::service::TauriEvents(app.handle().clone())),
                    data_dir.as_ref().map(|d| d.join("refinement_history.db")),
                    data_dir.unwrap_or_else(std::env::temp_dir),
                    printer::hms::HMS_URL,
                    printer::client::Timing::default(),
                );
                // The printer's camera: one shared session, opened on demand.
                let camera = camera::CameraHub::new(
                    Arc::new(camera::target::ServiceTargets::new(service.clone())),
                    Arc::new(camera::session::LanConnector),
                    Arc::new(camera::session::TauriCameraEvents(app.handle().clone())),
                    camera::session::Timing::default(),
                );
                app.manage(camera.clone());
                // The filament ID index reads the slicer's cached presets,
                // so they are loaded once and reloaded only when they change.
                if let Some(slicer) = app.try_state::<slicer::jobs::SlicerService>() {
                    let slicer = slicer.inner().clone();
                    service.use_presets(move || slicer.presets().ok());
                }
                // The print journal records what the printer runs. Its
                // writes go to their own thread; a broken journal only logs.
                // The slicer is managed above (`commands::slicer::start`).
                if let Some(paths) = journal_paths {
                    let slices: Arc<dyn journal::recorder::SliceJobs> =
                        match app.try_state::<slicer::jobs::SlicerService>() {
                            Some(svc) => Arc::new(svc.inner().clone()),
                            None => Arc::new(journal::recorder::NoSlices),
                        };
                    let (recorder, watch) = journal::recorder::Recorder::start(
                        paths,
                        slices,
                        Arc::new(journal::recorder::TauriNotify(app.handle().clone())),
                    );
                    recorder.use_snapshots(Arc::new(camera::target::HubSnapshots::new(
                        camera.clone(),
                        app.handle().clone(),
                    )));
                    service.attach_journal(recorder, watch);
                }
                if let Some(config) = printer::settings::load_config(app.handle()) {
                    // Also when it can't connect yet (no access code).
                    service.follow_journal_printer(&config.serial);
                    match printer::settings::get_access_code(&config.serial) {
                        Ok(Some(code)) => {
                            if let Err(e) = service.start(config, code) {
                                tracing::warn!("printer connection not started: {e}");
                            }
                        }
                        Ok(None) => tracing::info!("printer configured without an access code"),
                        Err(e) => tracing::warn!("printer access code unavailable: {e}"),
                    }
                } else {
                    // No printer to report on a print left open: unknown.
                    service.close_journal_job();
                }
                app.manage(service);
            }
            Ok(())
        })
        .build(tauri::generate_context!())
        .expect("error while building tauri application")
        .run(|app, event| {
            if let tauri::RunEvent::Exit = event {
                use tauri::Manager;
                // No Bambu Studio CLI may outlive BambuMate.
                commands::slicer::stop(app);
                // Nor an agent CLI: it would finish its turn unattended.
                if let Some(slot) = app.try_state::<commands::agent::AgentSlot>() {
                    slot.shutdown();
                }
                // Send the printer an MQTT DISCONNECT so it frees the
                // connection slot now rather than at keep-alive timeout.
                if let Some(service) = app.try_state::<printer::service::PrinterService>() {
                    service.shutdown();
                }
            }
        });
}
