mod app_menu;
mod app_identity;
mod cancellable_io;
mod commands;
mod migration;
pub mod crypto;
pub mod db;
pub mod execution;
pub mod mcp;
pub mod forward;
pub mod monitor;
mod iis;
mod rdp;
mod pty;
pub mod registry;
pub mod serial;
pub mod sftp;
pub mod ssh;
pub mod sync;
pub mod tail;
pub mod telnet;
mod temp_files;
pub mod winrm;
pub mod transfer;
pub mod vault;
pub mod watcher;

use std::sync::Arc;

use crypto::CryptoManager;
use db::Database;
use forward::ForwardManager;
use monitor::MonitorManager;
use pty::PtyManager;
use sftp::SftpManager;
use ssh::SshManager;
use tail::TailManager;
use serial::SerialManager;
use telnet::TelnetManager;
use transfer::TransferManager;
use watcher::FileWatcherManager;
use tauri::{Emitter, Manager};

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    let mut builder = tauri::Builder::default();
    // updater + process 는 desktop 전용. 모바일 빌드에 포함 안 되게 cfg 가드.
    #[cfg(desktop)]
    {
        builder = builder
            .plugin(tauri_plugin_updater::Builder::new().build())
            .plugin(tauri_plugin_process::init());
    }
    builder
        .plugin(tauri_plugin_dialog::init())
        .plugin(tauri_plugin_opener::init())
        .plugin(tauri_plugin_drag::init())
        .plugin(tauri_plugin_clipboard_manager::init())
        .plugin(tauri_plugin_notification::init())
        .on_window_event(|window, event| {
            if window.label() == "main" && matches!(event, tauri::WindowEvent::Destroyed) {
                if let Some(manager) = window.try_state::<rdp::RdpManager>() {
                    manager.close_all();
                }
            }
        })
        .on_menu_event(|app, event| app_menu::handle_event(app, event.id().as_ref()))
        .setup(|app| {
            // 예전 실행이 비정상 종료로 남긴 원격 파일 사본 정리. 시작을 늦추지 않게 따로 돌린다.
            std::thread::spawn(temp_files::sweep_stale);
            app_menu::install(app.handle(), "en")?;
            let app_data_dir = app
                .path()
                .app_data_dir()
                .expect("Failed to resolve app data directory");
            app_identity::migrate_database(&app_data_dir).map_err(std::io::Error::other)?;
            let database =
                Arc::new(Database::new(app_data_dir).expect("Failed to initialize database"));
            // No OS keychain access at launch. Secret operations initialize the key lazily.
            let crypto = CryptoManager::with_existing_credentials(
                database
                    .has_encrypted_credentials()
                    .map_err(std::io::Error::other)?,
            );
            let ssh_manager = SshManager::new(Arc::clone(&database));
            let terminal_app = app.handle().clone();
            let execution = execution::ExecutionManager::new(Arc::clone(&database))
                .map_err(std::io::Error::other)?
                .with_terminal_notifier(move |job| {
                    terminal_app
                        .emit_to("main", "mcp-execution-created", job)
                        .map_err(|_| "Unable to open the local terminal monitor".into())
                });
            let oauth_app = app.handle().clone();
            app.manage(
                mcp::McpManager::new(
                    Arc::clone(&database),
                    crypto.clone(),
                    execution.clone(),
                    ssh_manager.clone(),
                )
                .with_oauth_notifier(move || {
                    oauth_app
                        .emit_to("main", "mcp-oauth-pending", ())
                        .map_err(|_| "Cannot display the MCP authorization request".to_string())?;
                    if let Some(window) = oauth_app.get_webview_window("main") {
                        let _ = window.show();
                        // Untrusted requests must not steal focus from a password prompt.
                        let _ = window.request_user_attention(Some(tauri::UserAttentionType::Informational));
                    }
                    Ok(())
                }),
            );
            let history_maintenance = execution.clone();
            tauri::async_runtime::spawn(async move {
                let mut interval = tokio::time::interval(std::time::Duration::from_secs(60));
                loop {
                    interval.tick().await;
                    if let Err(error) = history_maintenance.maintain_history().await {
                        eprintln!("Execution history cleanup failed: {error}");
                    }
                }
            });
            app.manage(execution);
            app.manage(rdp::RdpManager::new(Arc::clone(&database)));
            app.manage(database);
            app.manage(crypto);
            app.manage(ssh_manager);
            app.manage(SftpManager::new());
            app.manage(MonitorManager::new());
            app.manage(ForwardManager::new());
            app.manage(TailManager::new());
            app.manage(SerialManager::new());
            app.manage(TelnetManager::new());
            app.manage(winrm::WinrmManager::default());
            app.manage(TransferManager::new());
            app.manage(FileWatcherManager::new());
            Ok(())
        })
        .manage(PtyManager::new())
        .invoke_handler(tauri::generate_handler![
            app_menu::set_app_language,
            commands::mcp_start,
            commands::mcp_status,
            commands::mcp_stop,
            commands::mcp_require_credentials,
            commands::mcp_oauth_approvals,
            commands::mcp_oauth_respond,
            commands::mcp_oauth_clients,
            commands::mcp_oauth_revoke,
            commands::execution_start,
            commands::execution_get,
            commands::execution_list,
            commands::execution_cancel,
            commands::execution_terminal_list,
            commands::execution_terminal_attach,
            commands::execution_terminal_input,
            commands::execution_terminal_resize,
            commands::execution_history_settings,
            commands::execution_history_update,
            commands::execution_history_clear,
            commands::create_pty_session,
            commands::winrm_list_profiles,
            commands::winrm_save_profile,
            commands::winrm_delete_profile,
            commands::winrm_connect,
            commands::winrm_execute,
            commands::winrm_cancel,
            commands::winrm_close,
            commands::write_pty,
            commands::resize_pty,
            commands::close_pty,
            commands::create_ssh_session,
            commands::write_ssh,
            commands::resize_ssh,
            commands::close_ssh,
            commands::ssh_host_key_respond,
            commands::ssh_server_environment,
            commands::authorize_keychain_access,
            commands::create_profile,
            commands::list_profiles,
            commands::get_profile,
            commands::update_profile,
            commands::delete_profile,
            commands::search_command_history,
            commands::save_command_history,
            commands::delete_command_history,
            commands::clear_command_history,
            commands::create_command_bookmark,
            commands::list_command_bookmarks,
            commands::delete_command_bookmark,
            commands::create_path_bookmark,
            commands::list_path_bookmarks,
            commands::delete_path_bookmark,
            commands::get_local_home_dir,
            commands::list_local_dir,
            commands::is_local_dir,
            commands::local_exists,
            commands::drag_temp_path,
            commands::sftp_open,
            commands::sftp_list_dir,
            commands::sftp_get_home_dir,
            commands::sftp_download,
            commands::sftp_upload,
            commands::sftp_delete,
            commands::sftp_rename,
            commands::sftp_mkdir,
            commands::sftp_mkdir_p,
            commands::sftp_exists,
            commands::sftp_copy_between,
            commands::sftp_upload_bytes,
            commands::sftp_close,
            commands::iis_overview,
            commands::iis_site_log,
            commands::windows_events,
            commands::rdp_connect,
            commands::rdp_authenticate,
            commands::rdp_input,
            commands::rdp_frame,
            commands::rdp_resize,
            commands::rdp_clipboard,
            commands::rdp_close,
            commands::rdp_forget_certificate,
            commands::rdp_list_profiles,
            commands::rdp_save_profile,
            commands::rdp_delete_profile,
            commands::monitor_start,
            commands::monitor_stop,
            commands::monitor_get_stats,
            commands::forward_add,
            commands::forward_remove,
            commands::forward_list,
            commands::export_data,
            commands::import_data,
            commands::export_to_file,
            commands::import_from_file,
            commands::detect_migration_sources,
            commands::preview_migration,
            commands::import_migration,
            commands::create_snippet,
            commands::list_snippets,
            commands::update_snippet,
            commands::delete_snippet,
            commands::tail_start,
            commands::tail_stop,
            commands::journal_start,
            commands::open_in_editor,
            commands::stop_file_watch,
            commands::sync_preview,
            commands::sync_execute,
            commands::list_serial_ports,
            commands::create_serial_session,
            commands::write_serial,
            commands::close_serial,
            commands::create_telnet_session,
            commands::write_telnet,
            commands::resize_telnet,
            commands::close_telnet,
            commands::sftp_transfer_upload,
            commands::sftp_transfer_download,
            commands::sftp_transfer_server_to_server,
            commands::sftp_transfer_cancel,
            commands::sftp_transfer_list,
            commands::sftp_transfer_clear_completed,
            commands::vault_create,
            commands::vault_list,
            commands::vault_get,
            commands::vault_update,
            commands::vault_delete,
            commands::vault_link_server,
            commands::vault_inject,
        ])
        .build(tauri::generate_context!())
        .expect("error while running tauri application")
        .run(|app, event| {
            // 편집·드래그용으로 내려받아 둔 원격 파일 사본을 종료할 때 지운다.
            if matches!(event, tauri::RunEvent::Exit) {
                if let Some(watcher) = app.try_state::<FileWatcherManager>() {
                    watcher.discard_synced_copies();
                }
                temp_files::remove_own();
            }
        });
}
