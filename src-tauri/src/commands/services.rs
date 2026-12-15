use crate::forward::{ForwardManager, PortForward};
use crate::monitor::{MonitorManager, ServerStats};
use crate::sftp::{FileEntry, SftpManager};
use crate::ssh::SshManager;
use crate::tail::{TailEvent, TailManager};
use crate::serial::{SerialManager, SerialPortInfo};
use crate::sync::{self, SyncEvent, SyncPlan};
use crate::telnet::TelnetManager;
use crate::transfer::{TransferEvent, TransferJob, TransferManager};
use crate::watcher::{FileWatcherManager, WatchEvent};
use tauri::ipc::Channel;
use tauri::State;

// ── Telnet ──

#[tauri::command]
pub async fn create_telnet_session(
    host: String,
    port: u16,
    on_event: Channel<crate::pty::PtyEvent>,
    telnet_manager: State<'_, TelnetManager>,
) -> Result<String, String> {
    let session_id = uuid::Uuid::new_v4().to_string();
    telnet_manager
        .connect(&session_id, &host, port, on_event)
        .await?;
    Ok(session_id)
}

#[tauri::command]
pub async fn write_telnet(
    session_id: String,
    data: String,
    telnet_manager: State<'_, TelnetManager>,
) -> Result<(), String> {
    telnet_manager
        .write_to_session(&session_id, data.as_bytes())
        .await
}

#[tauri::command]
pub async fn resize_telnet(
    session_id: String,
    cols: u16,
    rows: u16,
    telnet_manager: State<'_, TelnetManager>,
) -> Result<(), String> {
    telnet_manager
        .resize_session(&session_id, cols, rows)
        .await
}

#[tauri::command]
pub async fn close_telnet(
    session_id: String,
    telnet_manager: State<'_, TelnetManager>,
) -> Result<(), String> {
    telnet_manager.close_session(&session_id).await
}

// ── Serial ──

#[tauri::command]
pub fn list_serial_ports() -> Result<Vec<SerialPortInfo>, String> {
    SerialManager::list_ports()
}

#[tauri::command]
pub async fn create_serial_session(
    port_name: String,
    baud_rate: u32,
    on_event: Channel<crate::pty::PtyEvent>,
    serial_manager: State<'_, SerialManager>,
) -> Result<String, String> {
    let session_id = uuid::Uuid::new_v4().to_string();
    serial_manager
        .connect(&session_id, &port_name, baud_rate, on_event)
        .await?;
    Ok(session_id)
}

#[tauri::command]
pub async fn write_serial(
    session_id: String,
    data: String,
    serial_manager: State<'_, SerialManager>,
) -> Result<(), String> {
    serial_manager
        .write_to_session(&session_id, data.as_bytes())
        .await
}

#[tauri::command]
pub async fn close_serial(
    session_id: String,
    serial_manager: State<'_, SerialManager>,
) -> Result<(), String> {
    serial_manager.close_session(&session_id).await
}

// ── Local Files ──

#[tauri::command]
pub fn get_local_home_dir() -> Result<String, String> {
    dirs::home_dir()
        .map(|p| p.to_string_lossy().to_string())
        .ok_or_else(|| "Home directory not found".to_string())
}

/// Returns whether a local path is a directory. Used by the SFTP view to
/// decide between a single-file upload and a recursive folder walk when
/// files are dropped from outside the app (Finder / Explorer).
#[tauri::command]
pub fn is_local_dir(path: String) -> Result<bool, String> {
    std::fs::metadata(&path)
        .map(|m| m.is_dir())
        .map_err(|e| e.to_string())
}

/// Return whether a local path (file or directory) exists. Used by the download
/// conflict flow so the frontend can decide between Replace / Keep-Both / Skip.
#[tauri::command]
pub fn local_exists(path: String) -> bool {
    std::path::Path::new(&path).exists()
}

/// Return a temp path under this process's cygnus-drag-out/ folder where SFTP files can
/// be staged before being picked up by a system drag. The directory is created on demand
/// and removed when the app exits (see `temp_files`).
///
/// SECURITY: file_name 은 악의적 SFTP 서버가 정할 수 있는 값이다 (디렉토리 엔트리명).
/// `..` 이나 구분자 포함 시 temp dir 밖으로 나가는 path traversal 이 가능하므로 차단.
#[tauri::command]
pub fn drag_temp_path(file_name: String) -> Result<String, String> {
    let trimmed = file_name.trim();
    if trimmed.is_empty()
        || trimmed.contains('/')
        || trimmed.contains('\\')
        || trimmed.contains('\0')
        || trimmed == "."
        || trimmed == ".."
    {
        return Err("Invalid file name".into());
    }
    let dir = crate::temp_files::process_dir(crate::temp_files::DRAG_OUT);
    std::fs::create_dir_all(&dir).map_err(|e| format!("Failed to create temp dir: {e}"))?;
    let target = dir.join(trimmed);
    // 결과 경로가 실제로 dir 아래에 있는지 최종 검증 (symlink/상대경로 혼합 방지).
    let parent = target.parent().ok_or("Invalid target path")?;
    let parent_canon = parent
        .canonicalize()
        .map_err(|e| format!("Failed to resolve parent: {e}"))?;
    let dir_canon = dir
        .canonicalize()
        .map_err(|e| format!("Failed to resolve temp dir: {e}"))?;
    if !parent_canon.starts_with(&dir_canon) {
        return Err("Path traversal rejected".into());
    }
    Ok(target.to_string_lossy().to_string())
}

/// 드라이브 비트마스크(bit 0 = `A:`)를 드라이브 루트 엔트리 목록으로 바꾼다.
/// `path` 는 `C:` 가 아니라 `C:\` — `C:` 는 그 드라이브의 "현재 폴더"를 뜻한다.
#[cfg(any(windows, test))]
fn drive_roots_from_mask(mask: u32) -> Vec<FileEntry> {
    (0..26u8)
        .filter(|&bit| mask & (1u32 << bit) != 0)
        .map(|bit| {
            let letter = (b'A' + bit) as char;
            FileEntry {
                name: format!("{letter}:"),
                path: format!("{letter}:\\"),
                is_dir: true,
                size: 0,
                modified: None,
                permissions: None,
            }
        })
        .collect()
}

/// 현재 연결된 드라이브 루트 목록. 드라이브마다 접근해 보지 않으므로 빈 CD 드라이브나
/// 끊긴 네트워크 드라이브가 있어도 멈추지 않는다.
#[cfg(windows)]
fn local_drive_roots() -> Vec<FileEntry> {
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetLogicalDrives() -> u32;
    }
    // SAFETY: 인자도 포인터도 없는 Win32 호출. 실패하면 0 을 돌려주고, 그때는 빈 목록이 된다.
    let mask = unsafe { GetLogicalDrives() };
    drive_roots_from_mask(mask)
}

/// `include_hidden` 을 주지 않으면 `.` 으로 시작하는 항목을 뺀다 (Local 패널 표시용 기본값).
/// 폴더 업로드처럼 "그 폴더의 전부"가 필요한 호출자는 `true` 로 받아야 한다 — 그러지 않으면
/// `.env`, `.htaccess` 같은 파일이 알림 없이 전송에서 빠진다.
#[tauri::command]
pub fn list_local_dir(path: String, include_hidden: Option<bool>) -> Result<Vec<FileEntry>, String> {
    let include_hidden = include_hidden.unwrap_or(false);

    // Windows 에는 모든 드라이브를 아우르는 실제 루트가 없다. Local 패널의 최상위(`/`)는
    // 드라이브 목록으로 대신해, 거기서 다른 드라이브로 옮겨 갈 수 있게 한다.
    #[cfg(windows)]
    {
        if path == "/" || path == "\\" {
            return Ok(local_drive_roots());
        }
    }

    let entries = std::fs::read_dir(&path)
        .map_err(|e| format!("Failed to read directory: {e}"))?;

    let mut result = Vec::new();
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().to_string();
        if !include_hidden && name.starts_with('.') {
            continue;
        }
        let metadata = entry.metadata().map_err(|e| format!("{e}"))?;
        let file_path = entry.path().to_string_lossy().to_string();
        let is_dir = metadata.is_dir();
        let size = if is_dir { 0 } else { metadata.len() };
        let modified = metadata
            .modified()
            .ok()
            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
            .map(|d| d.as_secs());

        result.push(FileEntry {
            name,
            path: file_path,
            is_dir,
            size,
            modified,
            permissions: None,
        });
    }

    crate::sftp::sort_file_entries(&mut result);

    Ok(result)
}

// ── SFTP ──

#[tauri::command]
pub async fn sftp_open(
    session_id: String,
    ssh_manager: State<'_, SshManager>,
    sftp_manager: State<'_, SftpManager>,
) -> Result<String, String> {
    let sftp_id = crate::sftp::sftp_id_for_session(&session_id);

    // 이미 열려있으면 재사용
    if sftp_manager.exists(&sftp_id).await {
        return Ok(sftp_id);
    }

    let sftp_session = ssh_manager.open_sftp_channel(&session_id).await?;
    sftp_manager.open(&sftp_id, sftp_session).await?;
    Ok(sftp_id)
}

#[tauri::command]
pub async fn sftp_list_dir(
    sftp_id: String,
    path: String,
    sftp_manager: State<'_, SftpManager>,
) -> Result<Vec<FileEntry>, String> {
    sftp_manager.list_dir(&sftp_id, &path).await
}

#[tauri::command]
pub async fn sftp_get_home_dir(
    sftp_id: String,
    sftp_manager: State<'_, SftpManager>,
) -> Result<String, String> {
    sftp_manager.get_home_dir(&sftp_id).await
}

#[tauri::command]
pub async fn sftp_download(
    sftp_id: String,
    remote_path: String,
    local_path: String,
    sftp_manager: State<'_, SftpManager>,
) -> Result<(), String> {
    let data = sftp_manager.read_file(&sftp_id, &remote_path).await?;
    std::fs::write(&local_path, &data).map_err(|e| format!("Failed to write local file: {e}"))
}

#[tauri::command]
pub async fn sftp_upload(
    sftp_id: String,
    remote_path: String,
    local_path: String,
    sftp_manager: State<'_, SftpManager>,
) -> Result<(), String> {
    let data =
        std::fs::read(&local_path).map_err(|e| format!("Failed to read local file: {e}"))?;
    sftp_manager
        .write_file(&sftp_id, &remote_path, &data)
        .await
}

#[tauri::command]
pub async fn sftp_delete(
    sftp_id: String,
    path: String,
    is_dir: bool,
    sftp_manager: State<'_, SftpManager>,
) -> Result<(), String> {
    sftp_manager.delete(&sftp_id, &path, is_dir).await
}

#[tauri::command]
pub async fn sftp_rename(
    sftp_id: String,
    old_path: String,
    new_path: String,
    sftp_manager: State<'_, SftpManager>,
) -> Result<(), String> {
    sftp_manager.rename(&sftp_id, &old_path, &new_path).await
}

#[tauri::command]
pub async fn sftp_mkdir(
    sftp_id: String,
    path: String,
    sftp_manager: State<'_, SftpManager>,
) -> Result<(), String> {
    sftp_manager.create_dir(&sftp_id, &path).await
}

/// Check whether a remote path exists. Used by the upload conflict flow
/// so the frontend can decide between Replace / Keep-Both / Skip.
#[tauri::command]
pub async fn sftp_exists(
    sftp_id: String,
    path: String,
    sftp_manager: State<'_, SftpManager>,
) -> Result<bool, String> {
    // file_size 호출은 metadata 조회. 있으면 Ok, 없으면 Err.
    match sftp_manager.file_size(&sftp_id, &path).await {
        Ok(_) => Ok(true),
        Err(_) => Ok(false),
    }
}

/// Recursively create all intermediate directories (like `mkdir -p`).
/// Ignores errors on directories that already exist.
#[tauri::command]
pub async fn sftp_mkdir_p(
    sftp_id: String,
    path: String,
    sftp_manager: State<'_, SftpManager>,
) -> Result<(), String> {
    let parts: Vec<&str> = path.split('/').filter(|s| !s.is_empty()).collect();
    let mut current = String::new();
    for part in parts {
        current.push('/');
        current.push_str(part);
        let _ = sftp_manager.create_dir(&sftp_id, &current).await;
    }
    Ok(())
}

#[tauri::command]
pub async fn sftp_copy_between(
    src_sftp_id: String,
    src_path: String,
    dst_sftp_id: String,
    dst_path: String,
    sftp_manager: State<'_, SftpManager>,
) -> Result<u64, String> {
    sftp_manager
        .copy_between(&src_sftp_id, &src_path, &dst_sftp_id, &dst_path)
        .await
}

#[tauri::command]
pub async fn sftp_upload_bytes(
    sftp_id: String,
    remote_path: String,
    data: Vec<u8>,
    sftp_manager: State<'_, SftpManager>,
) -> Result<(), String> {
    sftp_manager
        .write_file(&sftp_id, &remote_path, &data)
        .await
}

#[tauri::command]
pub async fn sftp_close(
    sftp_id: String,
    sftp_manager: State<'_, SftpManager>,
    watcher_manager: State<'_, FileWatcherManager>,
) -> Result<(), String> {
    // 세션이 닫히면 편집기 자동 업로드는 갈 곳이 없다. 닫기 전에 남은 저장을 마저 올리고
    // 내려받아 둔 원격 파일 사본을 지운다 (올리지 못한 사본은 남는다).
    watcher_manager.stop_all_for_sftp(&sftp_id).await;
    sftp_manager.close(&sftp_id).await;
    Ok(())
}

// ── Monitor ──

#[tauri::command]
pub async fn monitor_start(
    session_id: String,
    ssh_manager: State<'_, SshManager>,
    monitor_manager: State<'_, MonitorManager>,
) -> Result<String, String> {
    // A late stop from an old UI subscription must never stop a newer monitor.
    let monitor_id = format!("mon-{}", uuid::Uuid::new_v4());
    monitor_manager
        .start(&monitor_id, &session_id, &ssh_manager)
        .await?;
    Ok(monitor_id)
}

#[tauri::command]
pub async fn monitor_stop(
    monitor_id: String,
    monitor_manager: State<'_, MonitorManager>,
) -> Result<(), String> {
    monitor_manager.stop(&monitor_id).await;
    Ok(())
}

#[tauri::command]
pub async fn monitor_get_stats(
    monitor_id: String,
    monitor_manager: State<'_, MonitorManager>,
) -> Result<Option<ServerStats>, String> {
    monitor_manager.get_stats(&monitor_id).await
}

// ── Port Forward ──

#[tauri::command]
pub async fn forward_add(
    session_id: String,
    local_port: u16,
    remote_host: String,
    remote_port: u16,
    ssh_manager: State<'_, SshManager>,
    forward_manager: State<'_, ForwardManager>,
) -> Result<PortForward, String> {
    forward_manager
        .add(
            local_port,
            &remote_host,
            remote_port,
            &session_id,
            &ssh_manager,
        )
        .await
}

#[tauri::command]
pub async fn forward_remove(
    id: String,
    forward_manager: State<'_, ForwardManager>,
) -> Result<(), String> {
    forward_manager.remove(&id).await
}

#[tauri::command]
pub async fn forward_list(
    forward_manager: State<'_, ForwardManager>,
) -> Result<Vec<PortForward>, String> {
    Ok(forward_manager.list().await)
}

// ── Tail ──

#[tauri::command]
pub async fn tail_start(
    session_id: String,
    path: String,
    lines: Option<u32>,
    on_event: Channel<TailEvent>,
    ssh_manager: State<'_, SshManager>,
    tail_manager: State<'_, TailManager>,
) -> Result<String, String> {
    let tail_id = format!(
        "tail-{}-{}",
        session_id.chars().take(8).collect::<String>(),
        path.replace('/', "_")
    );
    tail_manager
        .start(
            &tail_id,
            &path,
            &session_id,
            &ssh_manager,
            lines.unwrap_or(50),
            on_event,
        )
        .await?;
    Ok(tail_id)
}

#[tauri::command]
pub async fn tail_stop(
    tail_id: String,
    tail_manager: State<'_, TailManager>,
) -> Result<(), String> {
    tail_manager.stop(&tail_id).await
}

#[tauri::command]
pub async fn journal_start(
    session_id: String,
    args: String,
    on_event: Channel<TailEvent>,
    ssh_manager: State<'_, SshManager>,
    tail_manager: State<'_, TailManager>,
) -> Result<String, String> {
    // 같은 세션의 같은 args 를 두 번 시작해도 별 stream 으로 나뉘게 timestamp 추가.
    let tail_id = format!(
        "journal-{}-{}",
        session_id.chars().take(8).collect::<String>(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_millis())
            .unwrap_or(0)
    );
    tail_manager
        .start_journal(&tail_id, &args, &session_id, &ssh_manager, on_event)
        .await?;
    Ok(tail_id)
}

// ── File Watcher (Edit & Auto-Upload) ──

#[tauri::command]
pub async fn open_in_editor(
    app: tauri::AppHandle,
    sftp_id: String,
    remote_path: String,
    on_event: Channel<WatchEvent>,
    sftp_manager: State<'_, SftpManager>,
    watcher_manager: State<'_, FileWatcherManager>,
) -> Result<String, String> {
    watcher_manager
        .open_in_editor(&app, &sftp_id, &remote_path, &sftp_manager, on_event)
        .await
}

#[tauri::command]
pub async fn stop_file_watch(
    watch_id: String,
    watcher_manager: State<'_, FileWatcherManager>,
) -> Result<(), String> {
    watcher_manager.stop_watch(&watch_id).await;
    Ok(())
}

// ── Folder Sync ──

#[tauri::command]
pub async fn sync_preview(
    sftp_id: String,
    local_path: String,
    remote_path: String,
    direction: String,
    sftp_manager: State<'_, SftpManager>,
) -> Result<SyncPlan, String> {
    sync::compute_sync_plan(&sftp_manager, &sftp_id, &local_path, &remote_path, &direction).await
}

#[tauri::command]
pub async fn sync_execute(
    sftp_id: String,
    local_path: String,
    remote_path: String,
    plan: SyncPlan,
    on_event: Channel<SyncEvent>,
    sftp_manager: State<'_, SftpManager>,
) -> Result<(), String> {
    sync::execute_sync(&sftp_manager, &sftp_id, &local_path, &remote_path, plan, on_event).await
}

// ── Transfer Queue ──

#[tauri::command]
pub async fn sftp_transfer_upload(
    sftp_id: String,
    local_path: String,
    remote_path: String,
    on_event: Channel<TransferEvent>,
    sftp_manager: State<'_, SftpManager>,
    transfer_manager: State<'_, TransferManager>,
) -> Result<String, String> {
    transfer_manager
        .enqueue_upload(&sftp_id, &local_path, &remote_path, &sftp_manager, on_event)
        .await
}

#[tauri::command]
pub async fn sftp_transfer_download(
    sftp_id: String,
    remote_path: String,
    local_path: String,
    on_event: Channel<TransferEvent>,
    sftp_manager: State<'_, SftpManager>,
    transfer_manager: State<'_, TransferManager>,
) -> Result<String, String> {
    transfer_manager
        .enqueue_download(&sftp_id, &remote_path, &local_path, &sftp_manager, on_event)
        .await
}

#[tauri::command]
pub async fn sftp_transfer_server_to_server(
    src_sftp_id: String,
    src_path: String,
    dst_sftp_id: String,
    dst_path: String,
    on_event: Channel<TransferEvent>,
    sftp_manager: State<'_, SftpManager>,
    transfer_manager: State<'_, TransferManager>,
) -> Result<String, String> {
    transfer_manager
        .enqueue_server_to_server(
            &src_sftp_id,
            &src_path,
            &dst_sftp_id,
            &dst_path,
            &sftp_manager,
            on_event,
        )
        .await
}

#[tauri::command]
pub async fn sftp_transfer_cancel(
    job_id: String,
    transfer_manager: State<'_, TransferManager>,
) -> Result<(), String> {
    transfer_manager.cancel_job(&job_id).await
}

#[tauri::command]
pub async fn sftp_transfer_list(
    transfer_manager: State<'_, TransferManager>,
) -> Result<Vec<TransferJob>, String> {
    Ok(transfer_manager.list_jobs().await)
}

#[tauri::command]
pub async fn sftp_transfer_clear_completed(
    transfer_manager: State<'_, TransferManager>,
) -> Result<(), String> {
    transfer_manager.clear_completed().await;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn drive_mask_becomes_drive_root_entries() {
        // bit 2 = C:, bit 3 = D:, bit 25 = Z:
        let roots = drive_roots_from_mask(0b1100 | (1 << 25));
        let listed: Vec<(&str, &str)> = roots
            .iter()
            .map(|e| (e.name.as_str(), e.path.as_str()))
            .collect();
        assert_eq!(listed, [("C:", "C:\\"), ("D:", "D:\\"), ("Z:", "Z:\\")]);
        assert!(roots.iter().all(|e| e.is_dir));
        assert!(drive_roots_from_mask(0).is_empty());
    }

    #[cfg(windows)]
    #[test]
    fn top_level_lists_drives_that_can_be_opened() {
        let drives = list_local_dir("/".into(), None).expect("drive list");
        let system = std::env::var("SystemDrive").unwrap_or_else(|_| "C:".into());
        let entry = drives
            .iter()
            .find(|e| e.name.eq_ignore_ascii_case(&system))
            .expect("system drive is listed");
        list_local_dir(entry.path.clone(), None).expect("drive root opens");
    }

    /// 테스트마다 따로 쓰는 임시 폴더. 끝나면 지운다.
    struct Scratch(std::path::PathBuf);

    impl Scratch {
        fn new() -> Self {
            let dir = std::env::temp_dir().join(format!("cygnus-test-{}", uuid::Uuid::new_v4()));
            std::fs::create_dir_all(&dir).expect("create scratch dir");
            Self(dir)
        }
    }

    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn hidden_entries_are_listed_only_on_request() {
        let scratch = Scratch::new();
        std::fs::write(scratch.0.join(".env"), "SECRET=1").unwrap();
        std::fs::write(scratch.0.join("app.js"), "").unwrap();
        std::fs::create_dir(scratch.0.join(".github")).unwrap();
        let path = scratch.0.to_string_lossy().to_string();

        let names = |include_hidden| -> Vec<String> {
            list_local_dir(path.clone(), include_hidden)
                .expect("list scratch dir")
                .into_iter()
                .map(|entry| entry.name)
                .collect()
        };

        // 패널 표시용 기본값: dotfile 은 숨긴다.
        assert_eq!(names(None), ["app.js"]);
        // 폴더 업로드용: 전부 나온다 (폴더 먼저, 그다음 이름순).
        assert_eq!(names(Some(true)), [".github", ".env", "app.js"]);
    }
}
