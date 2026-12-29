#[cfg(test)]
mod capability_tests;
mod commands;
mod db;
mod models;
mod parsers;
mod services;

#[cfg(debug_assertions)]
use tauri::Manager;

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    let builder = tauri::Builder::default()
        .manage(services::translation_control::TranslationGate::default())
        .plugin(tauri_plugin_http::init())
        .plugin(tauri_plugin_dialog::init())
        .plugin(tauri_plugin_log::Builder::default().build());

    #[cfg(desktop)]
    let builder = builder
        .manage(services::web::WebServer::default())
        .plugin(tauri_plugin_updater::Builder::new().build());

    builder
        .invoke_handler(tauri::generate_handler![
            commands::translation::translate_chapter,
            commands::translation::translate_text,
            commands::translation::translate_paragraphs,
            commands::translation::translate_paragraphs_streaming,
            commands::translation::prefetch_chapter_translation,
            commands::character_dictionary::get_novel_character_dictionary,
            commands::character_dictionary::save_novel_character_dictionary,
            commands::character_dictionary::extract_character_dictionary_candidates,
            commands::chapter_persistence::get_persisted_chapter,
            commands::parser::parse_url,
            commands::parser::parse_chapter,
            commands::parser::get_chapter_content,
            commands::parser::get_chapter_list,
            commands::parser::get_series_info,
            commands::series::start_batch_translation,
            commands::series::pause_translation,
            commands::series::resume_translation,
            commands::series::stop_translation,
            commands::series::get_translation_progress,
            commands::series::get_completed_chapters,
            commands::export::export_novel,
            commands::export::save_chapter,
            commands::export::save_chapter_with_dialog,
            commands::settings::get_settings,
            commands::settings::set_setting,
            commands::settings::save_llm_settings,
            commands::settings::get_api_keys,
            commands::settings::add_api_key,
            commands::settings::remove_api_key,
            commands::settings::open_url,
            commands::updater::check_for_update,
            commands::updater::install_update,
            commands::settings::fetch_gemini_models,
            commands::settings::fetch_openrouter_models,
            commands::settings::fetch_openai_compatible_models,
            commands::settings::prepare_openai_oauth_login,
            commands::settings::start_openai_oauth,
            commands::settings::start_openai_oauth_draft,
            commands::settings::finish_openai_oauth_draft,
            commands::settings::check_openai_oauth_status,
            commands::settings::sign_out_openai_oauth,
            commands::settings::refresh_openai_token,
            commands::settings::fetch_openai_oauth_models,
            commands::settings::get_cache_stats,
            commands::settings::get_cache_stats_detailed,
            commands::settings::clear_cache,
            commands::settings::clear_cache_by_novel,
            commands::settings::reset_all,
            commands::watchlist::add_watchlist_item,
            commands::watchlist::remove_watchlist_item,
            commands::watchlist::move_watchlist_item,
            commands::watchlist::list_watchlist_items,
            commands::watchlist::refresh_watchlist,
            commands::watchlist::get_watchlist_episodes,
            commands::watchlist::mark_episode_viewed,
            commands::api_logs::get_api_logs,
            commands::api_logs::get_api_log_detail,
            commands::api_logs::get_api_logs_count,
            commands::api_logs::clear_api_logs,
            #[cfg(desktop)]
            commands::web::web_server_status,
            #[cfg(desktop)]
            commands::web::start_web_server,
            #[cfg(desktop)]
            commands::web::stop_web_server,
        ])
        .setup(|app| {
            let handle = app.handle().clone();
            tauri::async_runtime::block_on(async move {
                if let Err(e) = db::init_db(&handle).await {
                    log::error!("Failed to initialize database: {}", e);
                    return;
                }
                #[cfg(desktop)]
                if let Err(error) = services::web::start_from_args(&handle).await {
                    use tauri_plugin_dialog::DialogExt;
                    log::error!("Web server startup failed: {error}");
                    handle
                        .dialog()
                        .message(error)
                        .title("TransNovel")
                        .show(|_| {});
                }
            });

            #[cfg(debug_assertions)]
            {
                let window = app.get_webview_window("main").unwrap();
                window.open_devtools();
            }
            Ok(())
        })
        .run(tauri::generate_context!())
        .expect("error while running tauri application");
}
