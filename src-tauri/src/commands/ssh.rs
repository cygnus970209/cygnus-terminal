use crate::pty::PtyEvent;
use crate::ssh::{JumpHostConfig, SshManager};
use tauri::ipc::Channel;
use tauri::{AppHandle, State};
use uuid::Uuid;

// 인자 목록이 곧 IPC 페이로드 스키마 — 구조체로 묶으면 프론트 호출부 호환이 깨진다.
#[allow(clippy::too_many_arguments)]
#[tauri::command]
pub async fn create_ssh_session(
    app: AppHandle,
    host: String,
    port: u16,
    username: String,
    auth_type: String,
    password: Option<String>,
    key_path: Option<String>,
    jump_host: Option<JumpHostConfig>,
    agent_forward: Option<bool>,
    target_os: Option<String>,
    remote_shell: Option<String>,
    on_event: Channel<PtyEvent>,
    ssh_manager: State<'_, SshManager>,
) -> Result<String, String> {
    let hints = crate::ssh::environment::EnvironmentHints::new(target_os, remote_shell)?;
    let session_id = Uuid::new_v4().to_string();
    ssh_manager
        .connect(
            app,
            &session_id,
            &host,
            port,
            &username,
            &auth_type,
            password.as_deref(),
            key_path.as_deref(),
            jump_host,
            agent_forward.unwrap_or(false),
            on_event,
            hints,
        )
        .await?;
    Ok(session_id)
}

#[tauri::command]
pub async fn ssh_server_environment(
    session_id: String,
    ssh_manager: State<'_, SshManager>,
) -> Result<crate::ssh::environment::ServerEnvironment, String> {
    ssh_manager.server_environment(&session_id).await
}

/// 프론트엔드가 host key 확인 다이얼로그에서 수락/거절한 결과를 반영.
/// 수락하면 연결이 진행되고, 거절하면 fail-closed 로 연결이 끊긴다.
#[tauri::command]
pub async fn ssh_host_key_respond(
    prompt_id: String,
    accept: bool,
    ssh_manager: State<'_, SshManager>,
) -> Result<(), String> {
    ssh_manager
        .resolve_host_key_prompt(&prompt_id, accept)
        .await
}

#[tauri::command]
pub async fn write_ssh(
    session_id: String,
    data: String,
    ssh_manager: State<'_, SshManager>,
) -> Result<(), String> {
    ssh_manager
        .write_to_session(&session_id, data.as_bytes())
        .await
}

#[tauri::command]
pub async fn resize_ssh(
    session_id: String,
    cols: u32,
    rows: u32,
    ssh_manager: State<'_, SshManager>,
) -> Result<(), String> {
    ssh_manager.resize_session(&session_id, cols, rows).await
}

#[tauri::command]
pub async fn close_ssh(
    session_id: String,
    ssh_manager: State<'_, SshManager>,
    watcher_manager: State<'_, crate::watcher::FileWatcherManager>,
) -> Result<(), String> {
    // 편집기에서 저장한 내용이 아직 올라가는 중일 수 있다. 업로드는 원격 파일을 비우고
    // 시작하므로, 여기서 연결을 끊으면 서버에 빈 파일이나 잘린 파일이 남는다. 마저 올린 뒤
    // 끊는다 (열어 둔 파일이 없으면 바로 지나간다). 멈춘 서버를 끝없이 기다리지는 않는다.
    let sftp_id = crate::sftp::sftp_id_for_session(&session_id);
    let _ = tokio::time::timeout(
        std::time::Duration::from_secs(30),
        watcher_manager.stop_all_for_sftp(&sftp_id),
    )
    .await;
    ssh_manager.close_session(&session_id).await
}
