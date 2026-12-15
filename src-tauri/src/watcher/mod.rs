use notify_debouncer_mini::{new_debouncer, DebouncedEventKind};
use serde::Serialize;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, SystemTime};
use tauri::ipc::Channel;
use tauri::AppHandle;
use tauri_plugin_opener::OpenerExt;
use tokio::sync::Mutex;

use crate::sftp::SftpManager;

#[derive(Clone, Serialize)]
#[serde(tag = "type", content = "data")]
pub enum WatchEvent {
    Uploading(String),  // file name
    Uploaded(String),   // file name
    Error(String),
}

/// 로컬 파일이 마지막으로 본 뒤 바뀌었는지 가르는 표식 (수정 시각, 크기).
type Stamp = (SystemTime, u64);

fn file_stamp(path: &Path) -> std::io::Result<Stamp> {
    let metadata = std::fs::metadata(path)?;
    Ok((metadata.modified()?, metadata.len()))
}

struct EditState {
    seen: Stamp,
    /// 로컬에 저장됐지만 원격에 반영됐다고 확인되지 않은 내용이 있는지.
    unsaved: bool,
    /// 결과를 알릴 화면. 파일을 다시 열면 그 화면의 채널로 바뀐다.
    channel: Channel<WatchEvent>,
}

impl EditState {
    fn new(seen: Stamp, channel: Channel<WatchEvent>) -> Self {
        Self {
            seen,
            unsaved: false,
            channel,
        }
    }

    /// 새로 저장된 내용이면 true. 업로드에 성공할 때까지 `unsaved` 로 남는다.
    fn start_upload(&mut self, current: Stamp) -> bool {
        if self.seen == current {
            return false;
        }
        self.seen = current;
        self.unsaved = true;
        true
    }
}

/// 편집기로 열어 둔 원격 파일 하나.
struct EditedFile {
    sftp: SftpManager,
    sftp_id: String,
    remote_path: String,
    local_path: PathBuf,
    file_name: String,
    /// 업로드가 끝날 때까지 잡고 있는다. 같은 파일을 잇달아 저장해도 업로드가 겹치지 않는다 —
    /// 겹치면 뒤 업로드가 비운 원격 파일에 앞 업로드가 계속 써서 두 내용이 섞인다.
    state: Mutex<EditState>,
}

impl EditedFile {
    /// 저장된 변경이 있으면 올린다. 올리지 못한 내용이 남아 있지 않으면 true.
    ///
    /// 감시 이벤트는 저장 말고도 온다 (플랫폼에 따라 파일을 열거나 읽기만 해도). 그래서 이벤트가
    /// 아니라 파일 표식으로 판단하고, 바뀌지 않았으면 파일을 열지도 않는다.
    ///
    /// `retry` 면 지난번에 실패한 내용도 다시 올린다. 이벤트에서는 쓰지 않는다 — 실패한 업로드가
    /// 파일을 읽으면서 만든 이벤트로 끝없이 재시도하게 된다.
    async fn sync(&self, retry: bool) -> bool {
        let mut state = self.state.lock().await;
        let current = match file_stamp(&self.local_path) {
            Ok(stamp) => stamp,
            // 사본이 이미 지워졌다 — 올릴 것도 지킬 것도 없다.
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return true,
            Err(e) => {
                let _ = state
                    .channel
                    .send(WatchEvent::Error(format!("Read failed: {e}")));
                return false;
            }
        };
        if !state.start_upload(current) && !(retry && state.unsaved) {
            return !state.unsaved;
        }

        let _ = state
            .channel
            .send(WatchEvent::Uploading(self.file_name.clone()));
        let result = match tokio::fs::read(&self.local_path).await {
            Ok(data) => {
                self.sftp
                    .write_file(&self.sftp_id, &self.remote_path, &data)
                    .await
            }
            Err(e) => Err(format!("Read failed: {e}")),
        };
        match result {
            Ok(()) => {
                state.unsaved = false;
                let _ = state
                    .channel
                    .send(WatchEvent::Uploaded(self.file_name.clone()));
            }
            Err(e) => {
                let _ = state.channel.send(WatchEvent::Error(format!(
                    "Upload failed: {e} (your copy: {})",
                    self.local_path.display()
                )));
            }
        }
        !state.unsaved
    }

    /// 사본이 원격에 반영된 상태 그대로면 그 표식. 새로 저장됐거나, 올리지 못했거나, 업로드가
    /// 진행 중이면 `None` — 사본을 지우거나 덮어쓰면 안 된다.
    fn synced_stamp(&self) -> Option<Stamp> {
        let state = self.state.try_lock().ok()?;
        let current = file_stamp(&self.local_path).ok()?;
        (!state.unsaved && current == state.seen).then_some(current)
    }

    /// 이 파일 전용 임시 폴더를 지운다.
    fn remove_copy(&self) {
        if let Some(dir) = self.local_path.parent() {
            let _ = std::fs::remove_dir_all(dir);
        }
    }
}

struct WatchEntry {
    file: Arc<EditedFile>,
    _debouncer: notify_debouncer_mini::Debouncer<notify::RecommendedWatcher>,
}

pub struct FileWatcherManager {
    watches: Arc<Mutex<HashMap<String, WatchEntry>>>,
    /// 같은 파일을 여는 작업을 한 번에 하나씩만 하기 위한 watch id 별 락.
    opening: Mutex<HashMap<String, Arc<Mutex<()>>>>,
}

impl Default for FileWatcherManager {
    fn default() -> Self {
        Self::new()
    }
}

impl FileWatcherManager {
    pub fn new() -> Self {
        Self {
            watches: Arc::new(Mutex::new(HashMap::new())),
            opening: Mutex::new(HashMap::new()),
        }
    }

    /// 파일 다운로드 → 로컬 에디터 열기 → 변경 감지 시 자동 업로드
    ///
    /// 파일 열기는 `tauri-plugin-opener` 를 통한다. 내부적으로 플랫폼별 native API
    /// (macOS `open`, Linux `xdg-open`, Windows `ShellExecuteW`) 를 호출해 **shell 을 통하지 않는다**.
    /// 예전에 Windows 에서 `cmd /C start "" <path>` 로 열었을 때 원격 서버가 임의로 정한
    /// 파일명에 `&` / `"` / `^` 같은 cmd 메타문자가 섞이면 command injection 가능성이 있었음 — 이 경로로 차단.
    pub async fn open_in_editor(
        &self,
        app: &AppHandle,
        sftp_id: &str,
        remote_path: &str,
        sftp_manager: &SftpManager,
        event_channel: Channel<WatchEvent>,
    ) -> Result<String, String> {
        let file_name = Path::new(remote_path)
            .file_name()
            .map(|n| n.to_string_lossy().to_string())
            .unwrap_or_else(|| "file".to_string());

        // 임시 경로와 watch id 는 원격 "전체 경로"로 구분한다. 파일명만 쓰면 같은 서버의
        // /a/nginx.conf 와 /b/nginx.conf 가 임시 파일 하나를 같이 써서, 한쪽 내용이 다른 쪽
        // 원격 경로로 올라간다.
        let key = remote_path_key(remote_path);
        let watch_id = format!("watch-{sftp_id}-{key}");

        // 빠르게 두 번 열면 둘 다 "처음 여는 파일"로 보고 같은 사본을 번갈아 덮어쓴다.
        let opening = Arc::clone(self.opening.lock().await.entry(watch_id.clone()).or_default());
        let _opening = opening.lock().await;

        // 파일 열기 (shell 경유하지 않는 native API)
        let open_copy = |path: &Path| {
            app.opener()
                .open_path(path.to_string_lossy().to_string(), None::<&str>)
                .map_err(|e| format!("Failed to open editor: {e}"))
        };

        // 같은 파일을 다시 여는 경우: 올리지 못한 저장본이 있으면 원격 내용으로 덮어쓰지 않고
        // 그 사본을 다시 연다.
        let opened = {
            let watches = self.watches.lock().await;
            watches.get(&watch_id).map(|entry| Arc::clone(&entry.file))
        };
        let mut before = None;
        if let Some(file) = &opened {
            file.state.lock().await.channel = event_channel.clone();
            if !file.sync(true).await {
                open_copy(&file.local_path)?;
                return Ok(watch_id);
            }
            before = file.synced_stamp();
        }

        // 1. temp 디렉토리에 다운로드
        let data = sftp_manager.read_file(sftp_id, remote_path).await?;

        if let Some(file) = &opened {
            // 받는 동안 편집기에서 또 저장했으면 방금 받은 것이 옛 내용이다. 사본을 그대로 연다.
            let unchanged = before.is_some() && before == file.synced_stamp();
            if !unchanged && file.local_path.exists() {
                open_copy(&file.local_path)?;
                return Ok(watch_id);
            }
            // 예전 감시를 살려 두면 아래에서 사본을 새로 쓰는 것을 사용자의 저장으로 본다.
            self.watches.lock().await.remove(&watch_id);
        }

        let temp_dir = edit_dir(sftp_id).join(&key);
        // 여기서부터 실패하면 방금 만든 사본을 남기지 않는다.
        let discard = |message: String| {
            let _ = std::fs::remove_dir_all(&temp_dir);
            message
        };
        std::fs::create_dir_all(&temp_dir)
            .map_err(|e| discard(format!("Failed to create temp dir: {e}")))?;
        let local_path = temp_dir.join(&file_name);
        std::fs::write(&local_path, &data)
            .map_err(|e| discard(format!("Failed to write temp file: {e}")))?;
        let stamp = file_stamp(&local_path)
            .map_err(|e| discard(format!("Failed to read temp file: {e}")))?;

        let file = Arc::new(EditedFile {
            sftp: sftp_manager.clone(),
            sftp_id: sftp_id.to_string(),
            remote_path: remote_path.to_string(),
            local_path,
            file_name,
            state: Mutex::new(EditState::new(stamp, event_channel)),
        });

        // 2. file watcher 시작 (500ms debounce)
        let watched = Arc::clone(&file);
        let mut debouncer = new_debouncer(
            Duration::from_millis(500),
            move |events: Result<Vec<notify_debouncer_mini::DebouncedEvent>, notify::Error>| {
                let Ok(events) = events else { return };
                // 이 파일만 감시하므로 경로는 비교하지 않는다. macOS 는 `/var` 를 `/private/var` 로
                // 바꿔 알려 줘서, 비교하면 저장을 하나도 알아채지 못한다.
                if !events
                    .iter()
                    .any(|e| matches!(e.kind, DebouncedEventKind::Any))
                {
                    return;
                }

                // 이 콜백은 notify-debouncer 가 띄운 일반 스레드에서 불린다. 거기에는 tokio
                // 런타임 컨텍스트가 없어 `tokio::spawn` 은 panic 한다 — 앱 런타임에 직접 맡긴다.
                let file = Arc::clone(&watched);
                tauri::async_runtime::spawn(async move {
                    file.sync(false).await;
                });
            },
        )
        .map_err(|e| discard(format!("Failed to create file watcher: {e}")))?;

        debouncer
            .watcher()
            .watch(&file.local_path, notify::RecursiveMode::NonRecursive)
            .map_err(|e| discard(format!("Failed to watch file: {e}")))?;

        // 3. 기본 에디터로 열기
        open_copy(&file.local_path).map_err(&discard)?;

        self.watches.lock().await.insert(
            watch_id.clone(),
            WatchEntry {
                file,
                _debouncer: debouncer,
            },
        );

        Ok(watch_id)
    }

    /// 아직 올라가지 않은 저장이 있으면 마저 올린 뒤, 감시를 내리고 임시 사본을 지운다.
    /// 올리지 못하면 사본이 유일한 저장본이므로 남겨 둔다.
    ///
    /// 업로드가 끝날 때까지 감시 목록에 그대로 둔다. SFTP 와 SSH 를 닫는 명령이 동시에 들어와도
    /// 양쪽 다 같은 업로드를 기다리게 하기 위함.
    async fn finish(&self, watch_id: &str, file: &EditedFile) {
        let mut synced = false;
        // 올리는 동안 또 저장했으면 한 번 더 올린다.
        for _ in 0..3 {
            if !file.sync(true).await {
                break;
            }
            synced = file.synced_stamp().is_some();
            if synced {
                break;
            }
        }
        self.watches.lock().await.remove(watch_id);
        if synced {
            file.remove_copy();
        }
    }

    /// 감시를 내리고 그 파일의 임시 사본도 지운다.
    pub async fn stop_watch(&self, watch_id: &str) {
        let file = {
            let watches = self.watches.lock().await;
            watches.get(watch_id).map(|entry| Arc::clone(&entry.file))
        };
        if let Some(file) = file {
            self.finish(watch_id, &file).await;
        }
    }

    /// SFTP 세션을 닫기 직전에 부른다: 그 세션의 감시를 모두 내리고 임시 사본을 지운다.
    /// 원격 파일 내용(설정 파일일 수 있다)이 로컬 디스크에 남지 않게 하기 위함.
    pub async fn stop_all_for_sftp(&self, sftp_id: &str) {
        let files: Vec<(String, Arc<EditedFile>)> = {
            let watches = self.watches.lock().await;
            watches
                .iter()
                .filter(|(_, entry)| entry.file.sftp_id == sftp_id)
                .map(|(id, entry)| (id.clone(), Arc::clone(&entry.file)))
                .collect()
        };
        for (watch_id, file) in &files {
            self.finish(watch_id, file).await;
        }
        // 비었을 때만 지워진다 — 올리지 못한 사본이 있으면 남는다.
        let _ = std::fs::remove_dir(edit_dir(sftp_id));
    }

    /// 앱이 끝날 때: 원격과 같은 사본만 지운다. 업로드를 기다릴 수 없는 시점이라, 올리지
    /// 못했거나 올리는 중인 사본은 남긴다 (나중에 `temp_files::sweep_stale` 이 정리).
    pub fn discard_synced_copies(&self) {
        let Ok(watches) = self.watches.try_lock() else {
            return;
        };
        for entry in watches.values() {
            if entry.file.synced_stamp().is_some() {
                entry.file.remove_copy();
            }
        }
    }

    pub async fn list_watches(&self) -> Vec<(String, String, String)> {
        self.watches
            .lock()
            .await
            .iter()
            .map(|(id, e)| {
                (
                    id.clone(),
                    e.file.local_path.to_string_lossy().to_string(),
                    e.file.remote_path.clone(),
                )
            })
            .collect()
    }
}

/// 한 SFTP 세션의 편집용 임시 사본이 모이는 폴더.
fn edit_dir(sftp_id: &str) -> PathBuf {
    crate::temp_files::process_dir(crate::temp_files::EDIT).join(sftp_id)
}

/// 원격 경로를 폴더 이름으로 쓸 수 있는 고정 길이 키로 바꾼다. 같은 경로는 같은 키,
/// 다른 경로는 (파일명이 같아도) 다른 키가 된다.
fn remote_path_key(remote_path: &str) -> String {
    use std::hash::{Hash, Hasher};

    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    remote_path.hash(&mut hasher);
    format!("{:016x}", hasher.finish())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn same_file_name_in_different_folders_gets_different_keys() {
        let a = remote_path_key("/etc/nginx/nginx.conf");
        let b = remote_path_key("/backup/nginx.conf");
        assert_ne!(a, b);
        // 같은 경로는 다시 열어도 같은 자리를 쓴다.
        assert_eq!(a, remote_path_key("/etc/nginx/nginx.conf"));
        // 폴더 이름으로 안전한 고정 길이 16진수.
        assert_eq!(a.len(), 16);
        assert!(a.chars().all(|c| c.is_ascii_hexdigit()));
    }

    #[test]
    fn edit_copies_live_under_this_process_and_session() {
        let dir = edit_dir("sftp-abc");
        assert!(dir.starts_with(crate::temp_files::process_dir(crate::temp_files::EDIT)));
        assert!(dir.ends_with("sftp-abc"));
    }

    /// 수정 시각이 `seconds` 인 표식.
    fn stamp(seconds: u64) -> Stamp {
        (SystemTime::UNIX_EPOCH + Duration::from_secs(seconds), 10)
    }

    #[test]
    fn events_without_a_new_save_do_not_upload() {
        let mut state = EditState::new(stamp(1), Channel::new(|_| Ok(())));
        assert!(!state.start_upload(stamp(1)));
        assert!(!state.unsaved);

        assert!(state.start_upload(stamp(2)));
        assert!(state.unsaved);
        // 업로드하면서 파일을 읽어 생긴 이벤트가 다시 업로드를 부르지 않는다.
        assert!(!state.start_upload(stamp(2)));
        // 같은 시각이라도 크기가 다르면 새 저장이다.
        assert!(state.start_upload((stamp(2).0, 11)));
    }

    /// SFTP 세션이 없어 업로드가 항상 실패하는 편집 파일.
    fn edited_file_without_session() -> EditedFile {
        let dir = std::env::temp_dir().join(format!("cygnus-test-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).expect("create scratch dir");
        let local_path = dir.join("nginx.conf");
        std::fs::write(&local_path, "original").expect("write copy");
        let seen = file_stamp(&local_path).expect("stamp");
        EditedFile {
            sftp: SftpManager::new(),
            sftp_id: "closed".into(),
            remote_path: "/etc/nginx/nginx.conf".into(),
            local_path,
            file_name: "nginx.conf".into(),
            state: Mutex::new(EditState::new(seen, Channel::new(|_| Ok(())))),
        }
    }

    #[tokio::test]
    async fn untouched_copy_is_safe_to_remove() {
        let file = edited_file_without_session();
        assert!(file.synced_stamp().is_some());
        assert!(file.sync(true).await);
        file.remove_copy();
        assert!(!file.local_path.exists());
        // 이미 지워진 뒤 늦게 온 이벤트는 오류가 아니다.
        assert!(file.sync(false).await);
    }

    #[tokio::test]
    async fn copy_with_a_failed_upload_is_not_safe_to_remove() {
        let file = edited_file_without_session();
        std::fs::write(&file.local_path, "edited by the user").unwrap();

        assert!(file.synced_stamp().is_none());
        assert!(!file.sync(false).await);
        // 새로 저장하지 않았어도, 다시 시도해 실패해도 여전히 올리지 못한 상태다.
        assert!(!file.sync(false).await);
        assert!(!file.sync(true).await);
        assert!(file.synced_stamp().is_none());

        file.remove_copy();
    }

    #[tokio::test]
    async fn closing_keeps_only_copies_that_could_not_be_uploaded() {
        let manager = FileWatcherManager::new();

        let untouched = edited_file_without_session();
        manager.finish("untouched", &untouched).await;
        assert!(!untouched.local_path.exists());

        let unsaved = edited_file_without_session();
        std::fs::write(&unsaved.local_path, "edited by the user").unwrap();
        manager.finish("unsaved", &unsaved).await;
        assert_eq!(
            std::fs::read_to_string(&unsaved.local_path).unwrap(),
            "edited by the user"
        );

        unsaved.remove_copy();
    }
}
