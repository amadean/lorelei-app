//! The Lorelei app library: the engine core, the importers, the command layer and the
//! Tauri entry point.
//!
//! The engine modules below are the Rust port of `ref-python/` (store, segment, align,
//! speech, lang, fish, engine, jobs), re-exported through [`core`]. The importers
//! (EPUB, PDF text, DOCX, TXT/MD, HTML, links, Gutenberg) live in [`import`]. The shell —
//! app state, the keychain and the one `api` command that serves the v1 HTTP contract —
//! lives in [`commands`].

pub mod align;
pub mod commands;
pub mod core;
pub mod engine;
pub mod fish;
pub mod import;
pub mod jobs;
pub mod lang;
pub mod media;
pub mod plugins;
pub mod segment;
pub mod speech;
pub mod store;

use tauri::Manager;

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    let builder = tauri::Builder::default()
        .plugin(tauri_plugin_native_audio::init())
        .plugin(tauri_plugin_opener::init());

    // The self-test commands exist only in debug builds; release builds have no way in.
    #[cfg(debug_assertions)]
    let builder = builder.invoke_handler(tauri::generate_handler![
        commands::api,
        commands::set_fish_key,
        commands::has_fish_key,
        commands::clear_fish_key,
        commands::set_ai_key,
        commands::test_ai_key,
        commands::get_ai_config,
        commands::clear_ai_key,
        commands::app_info,
        commands::open_external,
        commands::open_export,
        commands::selftest_config,
        commands::selftest_stage,
        commands::selftest_report,
        commands::selftest_quit,
    ]);
    #[cfg(not(debug_assertions))]
    let builder = builder.invoke_handler(tauri::generate_handler![
        commands::api,
        commands::set_fish_key,
        commands::has_fish_key,
        commands::clear_fish_key,
        commands::set_ai_key,
        commands::test_ai_key,
        commands::get_ai_config,
        commands::clear_ai_key,
        commands::app_info,
        commands::open_external,
        commands::open_export,
    ]);

    builder
        .setup(|app| {
            // The library, audio, covers and exports all live in the app data dir, which is
            // also what `assetProtocol.scope` in tauri.conf.json covers.
            let dir = app.path().app_data_dir()?;
            std::fs::create_dir_all(&dir)?;
            // Arc-shared so plugin jobs can outlive the request that started them.
            app.manage(commands::AppState::new(dir)?.into_shared());
            Ok(())
        })
        .run(tauri::generate_context!())
        .expect("error while running tauri application");
}
