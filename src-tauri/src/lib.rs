mod audio;
mod audio_probe;
mod command_error;
mod commands;
mod db;
mod file_issue_events;
pub mod file_issues;
pub mod fingerprint;
mod importer;
mod lastfm;
mod library;
mod logging;
mod memory_diagnostics;
mod models;
pub mod query;
mod sleep_inhibitor;
pub mod storage;
#[cfg(test)]
mod ts_bindings;
mod waveform;

use audio::AudioEngineHandle;
use db::DbPool;
use file_issue_events::{FileIssuesChanged, LibraryWatcher};
use file_issues::FileIssueLog;
use importer::ImportManager;
use models::LastFmLovedStatusEvent;
use std::sync::atomic::AtomicI64;
use std::sync::Arc;
use std::sync::Mutex;
use tauri::{Emitter, Manager};
use tokio::sync::Semaphore;

pub struct AppState {
    pub db: DbPool,
    /// In-memory catalog rebuilt from `source.raw_tags_json` on startup and after every write.
    pub catalog: storage::CatalogStore,
    /// AcoustID client API key, read from the `ACOUSTID_API_KEY` environment variable.
    /// AcoustID lookups are skipped when this is `None`.
    pub acoustid_api_key: Option<String>,
    pub importer: ImportManager,
    pub player: AudioEngineHandle,
    pub log_file_path: String,
    pub file_issues: FileIssueLog,
    /// Watches the music root so files deleted outside the app surface as missing-file issues.
    pub library_watcher: LibraryWatcher,
    /// Total number of background jobs (rescans + deletes) queued or in-progress.
    /// Used for UI progress display and to decide when to invalidate cache.
    pub pending_jobs: AtomicI64,
    /// Serializes write operations (rescan, delete) so only one DB writer is active at a time,
    /// preventing SQLITE_BUSY / "database is locked" errors under concurrent access.
    pub write_serializer: Arc<Semaphore>,
    /// Temporary auth token stored between `lastfm_get_auth_url` and `lastfm_complete_auth`.
    pub lastfm_auth_token: Mutex<Option<String>>,
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    tauri::Builder::default()
        .plugin(tauri_plugin_opener::init())
        .plugin(tauri_plugin_dialog::init())
        .setup(|app| {
            let app_data_dir = app.path().app_data_dir()?;
            std::fs::create_dir_all(&app_data_dir)?;
            let db_path = app_data_dir.join("library.db");
            let log_path = app_data_dir.join("thmp5.log");

            logging::init(&log_path).map_err(|e| format!("Failed to initialize logging: {e}"))?;

            tracing::info!("Database path: {}", db_path.display());
            tracing::info!("Log path: {}", log_path.display());
            memory_diagnostics::log_environment(&db_path);

            let pool = tauri::async_runtime::block_on(db::init_pool(&db_path)).map_err(|e| {
                tracing::error!(db_path = %db_path.display(), "Failed to initialize database: {e:#}");
                format!("Failed to initialize database: {e}")
            })?;

            let acoustid_api_key = std::env::var("ACOUSTID_API_KEY").ok();
            if acoustid_api_key.is_some() {
                tracing::info!("AcoustID API key loaded from environment");
            } else {
                tracing::info!("ACOUSTID_API_KEY not set — fingerprint lookups disabled");
            }
            let file_issues_changed = FileIssuesChanged::default();
            file_issue_events::spawn_emitter(app.handle().clone(), file_issues_changed.clone());
            let file_issues = FileIssueLog::new(file_issues_changed.clone());
            let write_serializer = Arc::new(Semaphore::new(1));

            // Channel for the audio engine to send Last.fm events to a background listener.
            let (lastfm_tx, mut lastfm_rx) = tokio::sync::mpsc::channel::<audio::LastFmAction>(256);
            let db_for_lastfm = pool.clone();
            let lastfm_app_handle = app.handle().clone();
            tauri::async_runtime::spawn(async move {
                while let Some(action) = lastfm_rx.recv().await {
                    match action {
                        audio::LastFmAction::NowPlaying {
                            source_id,
                            artist,
                            track,
                        } => {
                            let (config, session_key) = match crate::commands::load_lastfm_credentials(
                                &db_for_lastfm,
                            )
                            .await
                            {
                                Ok(Some(credentials)) => credentials,
                                Ok(None) => {
                                    tracing::debug!("Last.fm not set up; skipping now-playing");
                                    continue;
                                }
                                Err(e) => {
                                    tracing::warn!(artist, track, "Last.fm: failed to load credentials for now-playing: {e:#}");
                                    continue;
                                }
                            };
                            if let Err(e) =
                                lastfm::now_playing(&config, &session_key, &artist, &track, None)
                                    .await
                            {
                                tracing::warn!(artist, track, "Last.fm: now-playing update failed: {e}");
                            }
                            // Query loved status and push to frontend so the heart button updates.
                            let loved =
                                lastfm::get_track_loved(&config, &session_key, &artist, &track)
                                    .await
                                    .inspect_err(|e| {
                                        tracing::warn!(
                                            artist,
                                            track,
                                            "Last.fm: loved status query failed: {e}"
                                        );
                                    })
                                    .ok();
                            if let Err(e) = lastfm_app_handle.emit(
                                "lastfm-loved-status",
                                LastFmLovedStatusEvent {
                                    loved,
                                    source_id: source_id.clone(),
                                    artist: artist.clone(),
                                    track: track.clone(),
                                },
                            ) {
                                tracing::warn!(
                                    artist,
                                    track,
                                    "Last.fm: failed to emit loved status: {e}"
                                );
                            }
                        }
                        audio::LastFmAction::Scrobble {
                            artist,
                            track,
                            started_at_secs,
                            played_ms,
                            duration_ms,
                        } => {
                            tracing::info!(
                                artist,
                                track,
                                started_at_secs,
                                played_ms,
                                duration_ms,
                                "Last.fm scrobble received by listener"
                            );
                            // Only scrobble if track > 30s and played >= min(50%, 4 min).
                            // If duration is unknown (0), use played_ms alone — scrobble
                            // if at least 30s were played.
                            if duration_ms > 0 && duration_ms < 30_000 {
                                tracing::info!(
                                    "Skipping scrobble: duration {}ms < 30s",
                                    duration_ms
                                );
                                continue;
                            }
                            let min_play_ms = if duration_ms > 0 {
                                std::cmp::min(duration_ms / 2, 240_000)
                            } else {
                                30_000
                            };
                            if played_ms < min_play_ms {
                                tracing::info!(
                                    "Skipping scrobble: played {}ms < min {}ms",
                                    played_ms,
                                    min_play_ms
                                );
                                continue;
                            }
                            let (config, session_key) = match crate::commands::load_lastfm_credentials(
                                &db_for_lastfm,
                            )
                            .await
                            {
                                Ok(Some(credentials)) => credentials,
                                Ok(None) => {
                                    tracing::debug!("Last.fm not set up; skipping scrobble");
                                    continue;
                                }
                                Err(e) => {
                                    tracing::warn!(artist, track, "Last.fm: failed to load credentials for scrobble: {e:#}");
                                    continue;
                                }
                            };
                            if let Err(e) = lastfm::scrobble(
                                &config,
                                &session_key,
                                &artist,
                                &track,
                                None,
                                started_at_secs,
                            )
                            .await
                            {
                                tracing::warn!(artist, track, started_at_secs, "Last.fm: scrobble failed: {e}");
                            }
                        }
                    }
                }
            });

            let player =
                AudioEngineHandle::new(app.handle().clone(), file_issues.clone(), Some(lastfm_tx))
                    .map_err(|e| format!("Failed to initialize audio engine: {e}"))?;
            memory_diagnostics::log_snapshot("before_catalog_load");
            let catalog = tauri::async_runtime::block_on(storage::load(&pool))
                .map_err(|e| format!("Failed to build in-memory catalog: {e}"))?;
            let catalog = storage::CatalogStore::new(
                catalog,
                Arc::new(storage::TauriReloadNotifier::new(
                    app.handle().clone(),
                    file_issues_changed.clone(),
                )),
            );
            memory_diagnostics::log_snapshot("after_catalog_load");
            memory_diagnostics::spawn_periodic_logging(catalog.clone(), file_issues.clone());
            let importer = ImportManager::new(
                file_issues.clone(),
                write_serializer.clone(),
                catalog.clone(),
            );
            let state = AppState {
                db: pool.clone(),
                catalog,
                acoustid_api_key: acoustid_api_key.clone(),
                importer,
                player,
                log_file_path: log_path.display().to_string(),
                file_issues,
                library_watcher: LibraryWatcher::new(file_issues_changed.clone()),
                pending_jobs: AtomicI64::new(0),
                write_serializer,
                lastfm_auth_token: Mutex::new(None),
            };

            match tauri::async_runtime::block_on(commands::load_music_root(&pool)) {
                Ok(Some(root_path)) => {
                    // Registering a recursive watch walks the whole tree, so don't block startup.
                    tauri::async_runtime::spawn(commands::watch_music_root(
                        &state.library_watcher,
                        std::path::Path::new(&root_path),
                    ));
                    state
                        .importer
                        .spawn_scan(pool.clone(), root_path, acoustid_api_key.clone());
                }
                Ok(None) => tracing::info!("No music root configured; skipping startup scan"),
                Err(e) => tracing::error!("Failed to load music root for startup scan: {e:#}"),
            }

            app.manage(state);
            spawn_integrity_backfill(app.handle().clone());
            Ok(())
        })
        .invoke_handler(tauri::generate_handler![
            commands::log_frontend,
            commands::import_paths,
            commands::fix_merged_recordings,
            commands::get_app_bootstrap,
            commands::complete_initial_setup,
            commands::get_import_progress,
            commands::trigger_library_scan,
            commands::rescan_source,
            commands::rescan_sources,
            commands::rescan_sources_for_artist,
            commands::rescan_sources_for_recording,
            commands::rescan_sources_for_release_group,
            commands::rescan_all_sources,
            commands::rescan_folder,
            commands::set_music_root,
            commands::update_queue_settings,
            commands::save_external_commands,
            commands::spawn_external_command,
            commands::get_library_summary,
            commands::list_recordings,
            commands::list_artists,
            commands::list_release_groups,
            commands::record_play_history,
            commands::set_source_rating,
            commands::get_player_state,
            commands::get_log_file_path,
            commands::get_db_pool_debug_snapshot,
            commands::debug_id3_text_frame,
            commands::play,
            commands::pause,
            commands::resume,
            commands::seek,
            commands::set_volume,
            commands::set_normalization_enabled,
            commands::stop,
            commands::get_cover_art,
            commands::get_waveform,
            commands::list_all_tags,
            commands::evaluate_smart_playlist,
            commands::list_playlists,
            commands::save_smart_playlist,
            commands::delete_playlist,
            commands::get_file_issues,
            commands::set_source_file_issue,
            commands::clear_source_file_issue,
            commands::delete_backup_file,
            commands::write_tag_frame,
            commands::delete_tag_frame,
            commands::remove_missing_source,
            commands::relink_missing_source,
            commands::search_relink_candidates,
            commands::replace_corrupt_source,
            commands::preview_duplicate_merge,
            commands::apply_duplicate_merge,
            commands::split_recording,
            commands::get_artist_detail,
            commands::get_release_group_detail,
            commands::get_recording_detail,
            commands::check_artist_compound,
            commands::get_lastfm_status,
            commands::save_lastfm_credentials,
            commands::lastfm_get_auth_url,
            commands::lastfm_complete_auth,
            commands::lastfm_disconnect,
            commands::lastfm_love_track,
            commands::lastfm_unlove_track,
            commands::lastfm_get_track_loved,
            commands::lastfm_get_loved_tracks,
            commands::lastfm_now_playing,
            commands::lastfm_scrobble,
        ])
        .run(tauri::generate_context!())
        .expect("error while running thmp5");
}

/// Delay before the integrity backfill starts, so startup and the initial library scan are
/// not slowed down by it.
const INTEGRITY_BACKFILL_DELAY: std::time::Duration = std::time::Duration::from_secs(20);

/// Check the audio of library files that predate the integrity check, one at a time at idle
/// priority, reporting progress with `integrity-progress` events (each damaged file found
/// marks `file-issues-changed`). Deliberately separate from the
/// `pending_jobs` queue: this run can take hours, and the frontend reloads library data only
/// when that queue drains.
fn spawn_integrity_backfill(app: tauri::AppHandle) {
    use library::integrity_backfill::{run_backfill, BackfillProgress};
    use std::sync::Mutex;
    use tauri::Emitter;
    tauri::async_runtime::spawn(async move {
        tokio::time::sleep(INTEGRITY_BACKFILL_DELAY).await;
        let state = app.state::<AppState>();
        let last = Mutex::new(None::<BackfillProgress>);
        let emit = |progress: BackfillProgress| {
            if let Err(e) = app.emit("integrity-progress", progress) {
                tracing::warn!(?progress, "Failed to emit integrity-progress: {e}");
            }
        };
        let result = run_backfill(
            &state.db,
            &state.write_serializer,
            state.file_issues.changed(),
            |progress| {
                if let Ok(mut l) = last.lock() {
                    *l = Some(progress);
                }
                emit(progress);
            },
        )
        .await;
        if let Err(e) = result {
            tracing::error!("Integrity backfill aborted: {e:#}");
            // Tell the frontend the run is over so it stops showing progress.
            let finished = last
                .lock()
                .ok()
                .and_then(|l| *l)
                .map(|p| BackfillProgress { done: p.total, ..p });
            if let Some(p) = finished {
                emit(p);
            }
        }
    });
}
