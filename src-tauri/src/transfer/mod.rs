use serde::Serialize;
use std::collections::HashMap;
use std::io::SeekFrom;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Instant;
use tauri::ipc::Channel;
use tokio::io::{AsyncReadExt, AsyncSeekExt, AsyncWriteExt};
use tokio::sync::Mutex;

use crate::sftp::SftpManager;

/// 각 병렬 stripe 안에서 한 번에 주고받는 크기. russh-sftp 가 내부적으로 32KB 씩
/// 쪼갤 수 있지만, 사용자 공간 버퍼를 크게 두면 await 루프 오버헤드가 줄어든다.
const CHUNK_SIZE: usize = 256 * 1024;
/// 한 전송 job 을 몇 개의 stripe (= 병렬 worker) 로 나눌지.
/// 각 worker 는 독립 SFTP file handle 을 들고 자기 offset range 를 처리한다.
/// SFTP 는 request_id 기반이라 한 세션에서도 N 개 요청이 동시에 in-flight 가능.
const PARALLEL_STRIPES: u64 = 8;
/// 이 크기 이하 파일은 병렬화 오버헤드 (N 번 open round-trip) 가 더 크므로 순차로.
const SERIAL_THRESHOLD: u64 = 1024 * 1024; // 1 MB
const PROGRESS_THROTTLE_MS: u64 = 100;

#[derive(Debug, Clone, Serialize)]
pub struct TransferJob {
    pub id: String,
    pub job_type: String, // "upload" | "download" | "server_to_server"
    pub source_path: String,
    pub dest_path: String,
    pub file_name: String,
    pub total_bytes: u64,
    pub transferred_bytes: u64,
    pub status: String, // "pending" | "running" | "completed" | "failed" | "cancelled"
    pub error: Option<String>,
    pub speed_bps: u64,
}

#[derive(Clone, Serialize)]
#[serde(tag = "type", content = "data")]
pub enum TransferEvent {
    Progress(TransferProgress),
    Completed(String),  // job_id
    Failed(TransferError),
    QueueUpdate(Vec<TransferJob>),
}

#[derive(Clone, Serialize)]
pub struct TransferProgress {
    pub job_id: String,
    pub transferred_bytes: u64,
    pub total_bytes: u64,
    pub speed_bps: u64,
}

#[derive(Clone, Serialize)]
pub struct TransferError {
    pub job_id: String,
    pub error: String,
}

#[derive(Clone)]
enum JobSpec {
    Upload {
        sftp_id: String,
        local_path: String,
        remote_path: String,
    },
    Download {
        sftp_id: String,
        remote_path: String,
        local_path: String,
    },
    ServerToServer {
        src_sftp_id: String,
        src_path: String,
        dst_sftp_id: String,
        dst_path: String,
    },
}

struct InternalJob {
    info: TransferJob,
    spec: JobSpec,
    transferred: Arc<AtomicU64>,
    cancelled: Arc<AtomicBool>,
    handle: Option<tokio::task::JoinHandle<()>>,
    // enqueue 한 호출자의 channel. pump 이 이 job 을 실행할 때 이 channel 로 Progress 를
    // 발행하기 때문에 "다른 enqueue 의 channel 로 남의 이벤트가 섞이는" 문제가 없다.
    channel: Channel<TransferEvent>,
}

#[derive(Clone)]
pub struct TransferManager {
    jobs: Arc<Mutex<HashMap<String, InternalJob>>>,
    queue: Arc<Mutex<Vec<String>>>,
    max_concurrent: usize,
}

impl Default for TransferManager {
    fn default() -> Self {
        Self::new()
    }
}

impl TransferManager {
    pub fn new() -> Self {
        Self {
            jobs: Arc::new(Mutex::new(HashMap::new())),
            queue: Arc::new(Mutex::new(Vec::new())),
            max_concurrent: 3,
        }
    }

    pub async fn enqueue_upload(
        &self,
        sftp_id: &str,
        local_path: &str,
        remote_path: &str,
        sftp_manager: &SftpManager,
        event_channel: Channel<TransferEvent>,
    ) -> Result<String, String> {
        let job_id = format!("ul-{}", uuid::Uuid::new_v4());
        let file_name = Path::new(local_path)
            .file_name()
            .map(|n| n.to_string_lossy().to_string())
            .unwrap_or_else(|| local_path.to_string());
        let total_bytes = std::fs::metadata(local_path).map(|m| m.len()).unwrap_or(0);

        let spec = JobSpec::Upload {
            sftp_id: sftp_id.to_string(),
            local_path: local_path.to_string(),
            remote_path: remote_path.to_string(),
        };
        self.insert_and_pump(
            job_id.clone(),
            "upload",
            local_path,
            remote_path,
            &file_name,
            total_bytes,
            spec,
            sftp_manager,
            event_channel,
        )
        .await;
        Ok(job_id)
    }

    pub async fn enqueue_download(
        &self,
        sftp_id: &str,
        remote_path: &str,
        local_path: &str,
        sftp_manager: &SftpManager,
        event_channel: Channel<TransferEvent>,
    ) -> Result<String, String> {
        // 로컬 경로의 뒷부분은 원격 서버가 정한 파일명으로 조립된다. `..` 이 섞이면 사용자가
        // 고른 폴더 밖에 파일을 쓰게 되므로 (Windows 에서는 `..\` 도) 큐에 넣기 전에 거부한다.
        if crate::sftp::has_parent_component(local_path) {
            return Err(format!(
                "Refusing to download outside the target folder: {local_path}"
            ));
        }

        let job_id = format!("dl-{}", uuid::Uuid::new_v4());
        let file_name = Path::new(remote_path)
            .file_name()
            .map(|n| n.to_string_lossy().to_string())
            .unwrap_or_else(|| remote_path.to_string());
        let total_bytes = sftp_manager
            .file_size(sftp_id, remote_path)
            .await
            .unwrap_or(0);

        let spec = JobSpec::Download {
            sftp_id: sftp_id.to_string(),
            remote_path: remote_path.to_string(),
            local_path: local_path.to_string(),
        };
        self.insert_and_pump(
            job_id.clone(),
            "download",
            remote_path,
            local_path,
            &file_name,
            total_bytes,
            spec,
            sftp_manager,
            event_channel,
        )
        .await;
        Ok(job_id)
    }

    pub async fn enqueue_server_to_server(
        &self,
        src_sftp_id: &str,
        src_path: &str,
        dst_sftp_id: &str,
        dst_path: &str,
        sftp_manager: &SftpManager,
        event_channel: Channel<TransferEvent>,
    ) -> Result<String, String> {
        let job_id = format!("s2s-{}", uuid::Uuid::new_v4());
        let file_name = Path::new(src_path)
            .file_name()
            .map(|n| n.to_string_lossy().to_string())
            .unwrap_or_else(|| src_path.to_string());
        let total_bytes = sftp_manager
            .file_size(src_sftp_id, src_path)
            .await
            .unwrap_or(0);

        let spec = JobSpec::ServerToServer {
            src_sftp_id: src_sftp_id.to_string(),
            src_path: src_path.to_string(),
            dst_sftp_id: dst_sftp_id.to_string(),
            dst_path: dst_path.to_string(),
        };
        self.insert_and_pump(
            job_id.clone(),
            "server_to_server",
            src_path,
            dst_path,
            &file_name,
            total_bytes,
            spec,
            sftp_manager,
            event_channel,
        )
        .await;
        Ok(job_id)
    }

    #[allow(clippy::too_many_arguments)]
    async fn insert_and_pump(
        &self,
        job_id: String,
        job_type: &str,
        source_path: &str,
        dest_path: &str,
        file_name: &str,
        total_bytes: u64,
        spec: JobSpec,
        sftp_manager: &SftpManager,
        event_channel: Channel<TransferEvent>,
    ) {
        let info = TransferJob {
            id: job_id.clone(),
            job_type: job_type.to_string(),
            source_path: source_path.to_string(),
            dest_path: dest_path.to_string(),
            file_name: file_name.to_string(),
            total_bytes,
            transferred_bytes: 0,
            status: "pending".to_string(),
            error: None,
            speed_bps: 0,
        };
        let internal = InternalJob {
            info,
            spec,
            transferred: Arc::new(AtomicU64::new(0)),
            cancelled: Arc::new(AtomicBool::new(false)),
            handle: None,
            channel: event_channel.clone(),
        };
        {
            let mut jobs = self.jobs.lock().await;
            jobs.insert(job_id.clone(), internal);
            let mut queue = self.queue.lock().await;
            queue.push(job_id);
        }
        // QueueUpdate 는 enqueue 호출자의 channel 로만 broadcast 해도 충분. 각자 polling
        // (sftp_transfer_list) 이 있어서 다른 viewer 도 2초 내 동기화됨.
        self.send_queue_update(&event_channel).await;
        self.clone().pump(sftp_manager.clone()).await;
    }

    /// Start as many pending jobs as we have slots for. Non-blocking: each job runs in its own task.
    /// Returns a boxed, type-erased future so recursive calls (pump → spawn → pump) don't blow up
    /// the compiler's Send inference with an unbounded generic type.
    fn pump(
        self,
        sftp: SftpManager,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send + 'static>> {
        Box::pin(async move {
            loop {
                // Step 1: snapshot queue order (drop queue guard before taking jobs guard)
                let queue_snapshot: Vec<String> = self.queue.lock().await.clone();

                // Step 2: under jobs guard only, find the next pending and mark it running.
                // 각 job 은 자기 enqueue 시 저장된 channel 을 쓰기 때문에 pump 이 channel 을
                // 파라미터로 들고 다닐 필요가 없다 — 호출자 channel 이 남의 job 에 새는 문제 방지.
                let next = {
                    let mut jobs = self.jobs.lock().await;
                    let running = jobs
                        .values()
                        .filter(|j| j.info.status == "running")
                        .count();
                    if running >= self.max_concurrent {
                        return;
                    }
                    let candidate = queue_snapshot.iter().find(|id| {
                        jobs.get(*id)
                            .map(|j| j.info.status == "pending")
                            .unwrap_or(false)
                    });
                    let Some(id) = candidate.cloned() else { return };
                    let j = jobs.get_mut(&id).expect("just found");
                    j.info.status = "running".to_string();
                    let transferred = Arc::clone(&j.transferred);
                    let cancelled = Arc::clone(&j.cancelled);
                    let spec = j.spec.clone();
                    let total = j.info.total_bytes;
                    let channel = j.channel.clone();
                    (id, spec, transferred, cancelled, total, channel)
                };

                let (job_id, spec, transferred, cancelled, total_bytes, channel_clone) = next;

                let jobs_arc = Arc::clone(&self.jobs);
                let sftp_clone = sftp.clone();
                let mgr_clone = self.clone();
                let job_id_task = job_id.clone();

                let handle = tokio::spawn(async move {
                    let result = execute_job(
                        &job_id_task,
                        spec,
                        total_bytes,
                        Arc::clone(&transferred),
                        Arc::clone(&cancelled),
                        &sftp_clone,
                        &channel_clone,
                    )
                    .await;

                    {
                        let mut jobs = jobs_arc.lock().await;
                        if let Some(j) = jobs.get_mut(&job_id_task) {
                            if cancelled.load(Ordering::Relaxed) {
                                j.info.status = "cancelled".to_string();
                            } else {
                                match &result {
                                    Ok(_) => {
                                        j.info.status = "completed".to_string();
                                        j.info.transferred_bytes =
                                            transferred.load(Ordering::Relaxed);
                                    }
                                    Err(e) => {
                                        j.info.status = "failed".to_string();
                                        j.info.error = Some(e.clone());
                                    }
                                }
                            }
                            j.handle = None;
                        }
                    }

                    match &result {
                        Ok(_) if !cancelled.load(Ordering::Relaxed) => {
                            let _ = channel_clone
                                .send(TransferEvent::Completed(job_id_task.clone()));
                        }
                        Err(e) => {
                            let _ = channel_clone.send(TransferEvent::Failed(TransferError {
                                job_id: job_id_task.clone(),
                                error: e.clone(),
                            }));
                        }
                        _ => {}
                    }
                    mgr_clone.send_queue_update(&channel_clone).await;
                    // Recurse via the boxed dyn Future returned by pump — the trait object
                    // erases the generic, so spawning this does not require the compiler to
                    // expand a self-referential Future type.
                    tokio::spawn(mgr_clone.pump(sftp_clone));
                });

                let mut jobs = self.jobs.lock().await;
                if let Some(j) = jobs.get_mut(&job_id) {
                    j.handle = Some(handle);
                }
            }
        })
    }

    pub async fn cancel_job(&self, job_id: &str) -> Result<(), String> {
        let mut jobs = self.jobs.lock().await;
        if let Some(job) = jobs.get_mut(job_id) {
            job.cancelled.store(true, Ordering::Relaxed);
            if let Some(handle) = job.handle.take() {
                handle.abort();
            }
            job.info.status = "cancelled".to_string();
        }
        let mut queue = self.queue.lock().await;
        queue.retain(|id| id != job_id);
        Ok(())
    }

    pub async fn list_jobs(&self) -> Vec<TransferJob> {
        let jobs = self.jobs.lock().await;
        let mut result: Vec<TransferJob> = jobs
            .values()
            .map(|j| {
                let mut info = j.info.clone();
                info.transferred_bytes = j.transferred.load(Ordering::Relaxed);
                info
            })
            .collect();
        result.sort_by_key(|j| match j.status.as_str() {
            "running" => 0,
            "pending" => 1,
            "completed" => 2,
            "failed" => 3,
            _ => 4,
        });
        result
    }

    pub async fn clear_completed(&self) {
        let mut jobs = self.jobs.lock().await;
        jobs.retain(|_, j| {
            j.info.status != "completed"
                && j.info.status != "failed"
                && j.info.status != "cancelled"
        });
        let mut queue = self.queue.lock().await;
        let active_ids: std::collections::HashSet<_> = jobs.keys().cloned().collect();
        queue.retain(|id| active_ids.contains(id));
    }

    async fn send_queue_update(&self, event_channel: &Channel<TransferEvent>) {
        let jobs = self.list_jobs().await;
        let _ = event_channel.send(TransferEvent::QueueUpdate(jobs));
    }
}

/// Executes one transfer job. Runs chunked I/O and emits throttled Progress events.
/// Returns Ok(()) on success (or cancellation), Err(msg) on failure.
///
/// Upload / Download 큰 파일은 N 개 stripe 로 나눠 병렬 worker 가 각자 open+seek 하고
/// 자기 range 에 대해 read/write. SFTP 는 request_id 기반이라 한 세션에서 여러 요청이
/// 동시에 in-flight 가능 — RTT 에 의한 순차 대기를 제거해 실효 throughput 이 크게 증가.
async fn execute_job(
    job_id: &str,
    spec: JobSpec,
    total_bytes: u64,
    transferred: Arc<AtomicU64>,
    cancelled: Arc<AtomicBool>,
    sftp: &SftpManager,
    channel: &Channel<TransferEvent>,
) -> Result<(), String> {
    let started = Instant::now();
    // 병렬 worker 들이 공유하는 "마지막 emit 시각" (AtomicU64 ms since start).
    // 각 worker 가 여기 try-swap 해서 한 worker 만 emit, 나머지는 skip.
    let last_emit_ms = Arc::new(AtomicU64::new(0));

    // 공통 emit 함수.
    let emit = {
        let transferred = Arc::clone(&transferred);
        let channel = channel.clone();
        let job_id = job_id.to_string();
        let last_emit_ms = Arc::clone(&last_emit_ms);
        move |force: bool| {
            let now_ms = started.elapsed().as_millis() as u64;
            if !force {
                let last = last_emit_ms.load(Ordering::Relaxed);
                if now_ms.saturating_sub(last) < PROGRESS_THROTTLE_MS {
                    return;
                }
                // 한 worker 만 이번 tick 에 emit 하도록 CAS.
                if last_emit_ms
                    .compare_exchange(last, now_ms, Ordering::Relaxed, Ordering::Relaxed)
                    .is_err()
                {
                    return;
                }
            } else {
                last_emit_ms.store(now_ms, Ordering::Relaxed);
            }
            let done = transferred.load(Ordering::Relaxed);
            let elapsed_s = (now_ms as f64 / 1000.0).max(0.001);
            let speed_bps = (done as f64 / elapsed_s) as u64;
            let _ = channel.send(TransferEvent::Progress(TransferProgress {
                job_id: job_id.clone(),
                transferred_bytes: done,
                total_bytes,
                speed_bps,
            }));
        }
    };

    match spec {
        JobSpec::Upload {
            sftp_id,
            local_path,
            remote_path,
        } => {
            upload_job(
                &sftp_id,
                &local_path,
                &remote_path,
                total_bytes,
                Arc::clone(&transferred),
                Arc::clone(&cancelled),
                sftp,
                &emit,
            )
            .await?;
        }
        JobSpec::Download {
            sftp_id,
            remote_path,
            local_path,
        } => {
            download_job(
                &sftp_id,
                &remote_path,
                &local_path,
                total_bytes,
                Arc::clone(&transferred),
                Arc::clone(&cancelled),
                sftp,
                &emit,
            )
            .await?;
        }
        JobSpec::ServerToServer {
            src_sftp_id,
            src_path,
            dst_sftp_id,
            dst_path,
        } => {
            server_to_server_job(
                &src_sftp_id,
                &src_path,
                &dst_sftp_id,
                &dst_path,
                Arc::clone(&transferred),
                Arc::clone(&cancelled),
                sftp,
                &emit,
            )
            .await?;
        }
    }

    emit(true);
    Ok(())
}

/// 받는 중인 로컬 파일.
///
/// 다운로드는 대상 이름이 아니라 옆의 임시 이름(`<대상>.<8자>.part`)에 쓴다. 대상 이름에 바로
/// 쓰면 — 특히 병렬 전송은 시작할 때 전체 크기로 늘려 두기 때문에 — 중간에 실패·취소돼도
/// 크기가 맞는 "다 받은 것처럼 보이는" 파일이 남고, 덮어쓰던 기존 파일도 이미 망가져 있다.
/// 끝까지 받아 [`commit`](Self::commit) 한 경우에만 대상 이름이 되고, 그 전에 drop 되면
/// (오류, 취소로 작업 task 가 abort 된 경우 포함) 임시 파일을 지운다.
struct PartialDownload {
    path: String,
    /// 다 받은 뒤 갖게 될 이름. 대상이 symlink 면 링크가 아니라 링크가 가리키는 파일이다.
    target: PathBuf,
    committed: bool,
}

impl PartialDownload {
    fn new(final_path: &str) -> Self {
        // 같은 대상으로 가는 작업이 둘이어도 임시 파일은 겹치지 않게 한다.
        let tag = uuid::Uuid::new_v4().simple().to_string();
        // 링크 자리에 그대로 옮기면 링크가 일반 파일로 바뀐다.
        let target = std::fs::symlink_metadata(final_path)
            .ok()
            .filter(|metadata| metadata.file_type().is_symlink())
            .and_then(|_| std::fs::canonicalize(final_path).ok())
            .unwrap_or_else(|| PathBuf::from(final_path));
        Self {
            path: format!("{}.{}.part", target.display(), &tag[..8]),
            target,
            committed: false,
        }
    }

    /// 임시 파일을 대상 이름으로 옮긴다 (이미 있으면 교체).
    async fn commit(mut self) -> Result<(), String> {
        // 교체되는 파일의 실행 권한 등을 이어받는다.
        #[cfg(unix)]
        if let Ok(existing) = tokio::fs::metadata(&self.target).await {
            let _ = tokio::fs::set_permissions(&self.path, existing.permissions()).await;
        }
        tokio::fs::rename(&self.path, &self.target)
            .await
            .map_err(|e| format!("Failed to move the downloaded file into place: {e}"))?;
        self.committed = true;
        Ok(())
    }
}

impl Drop for PartialDownload {
    fn drop(&mut self) {
        if !self.committed {
            let _ = std::fs::remove_file(&self.path);
        }
    }
}

/// 이번 업로드가 새로 만든 원격 파일.
///
/// 올리다 만 조각을 그대로 두면 — 병렬 업로드는 마지막 stripe 가 먼저 쓰여 처음부터 전체
/// 크기라 — 정상 파일과 구분되지 않는다. 그래서 실패·취소 시 지운다.
/// 원래 있던 파일을 덮어쓰는 경우에는 만들지 않는다. 제자리 덮어쓰기는 권한·소유자·symlink 를
/// 그대로 두려는 방식이라, 그 파일을 지우면 그것까지 잃는다.
struct IncompleteUpload {
    sftp: SftpManager,
    sftp_id: String,
    path: String,
    armed: bool,
}

impl IncompleteUpload {
    /// 대상 경로가 아직 없다고 서버가 분명히 답한 경우에만 `Some`.
    async fn for_new_file(sftp: &SftpManager, sftp_id: &str, path: &str) -> Option<Self> {
        match sftp.path_exists(sftp_id, path).await {
            Ok(false) => Some(Self {
                sftp: sftp.clone(),
                sftp_id: sftp_id.to_string(),
                path: path.to_string(),
                armed: true,
            }),
            _ => None,
        }
    }

    /// 끝까지 올렸다 — 파일을 그대로 둔다.
    fn keep(mut self) {
        self.armed = false;
    }

    /// 올리다 만 조각을 지금 지운다.
    async fn remove(mut self) {
        let _ = self.sftp.delete(&self.sftp_id, &self.path, false).await;
        self.armed = false;
    }
}

impl Drop for IncompleteUpload {
    /// `keep`/`remove` 없이 drop 되는 건 취소로 작업 task 가 abort 된 경우다. drop 안에서는
    /// await 할 수 없어 삭제를 런타임에 맡긴다.
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        let Ok(runtime) = tokio::runtime::Handle::try_current() else {
            return;
        };
        let sftp = self.sftp.clone();
        let sftp_id = std::mem::take(&mut self.sftp_id);
        let path = std::mem::take(&mut self.path);
        runtime.spawn(async move {
            let _ = sftp.delete(&sftp_id, &path, false).await;
        });
    }
}

/// 업로드 뒷정리. 성공했으면 새 파일을 그대로 두고, 실패·취소면 올리다 만 조각을 지운다.
async fn finish_upload(
    incomplete: Option<IncompleteUpload>,
    result: Result<(), String>,
    cancelled: &AtomicBool,
) -> Result<(), String> {
    if let Some(incomplete) = incomplete {
        if result.is_ok() && !cancelled.load(Ordering::Relaxed) {
            incomplete.keep();
        } else {
            incomplete.remove().await;
        }
    }
    result
}

/// worker 가 실패하면 그 자리에서 `stop` 을 올려 나머지 stripe 를 멈춘다 (버려질 파일에 계속
/// 쓰지 않게). [`join_stripes`] 는 앞 stripe 부터 차례로 기다리므로 거기서만 올리면, 뒤쪽
/// stripe 의 실패를 앞쪽이 다 끝난 뒤에야 알게 된다.
async fn stop_on_error(
    stop: Arc<AtomicBool>,
    worker: impl std::future::Future<Output = Result<(), String>>,
) -> Result<(), String> {
    let result = worker.await;
    if result.is_err() {
        stop.store(true, Ordering::Relaxed);
    }
    result
}

/// stripe worker 가 모두 끝나기를 기다린 뒤 첫 오류를 돌려준다. 다 끝난 뒤에 반환하므로
/// 호출자는 남은 worker 걱정 없이 파일을 옮기거나 지울 수 있다.
async fn join_stripes(
    handles: Vec<tokio::task::JoinHandle<Result<(), String>>>,
    stop: &AtomicBool,
    what: &str,
) -> Result<(), String> {
    let mut first_error: Option<String> = None;
    for handle in handles {
        let result = handle
            .await
            .map_err(|e| format!("{what} worker panicked: {e}"))
            .and_then(|inner| inner);
        if let Err(error) = result {
            // worker 가 panic 한 경우는 스스로 올리지 못한다.
            stop.store(true, Ordering::Relaxed);
            if first_error.is_none() {
                first_error = Some(error);
            }
        }
    }
    match first_error {
        Some(error) => Err(error),
        None => Ok(()),
    }
}

/// 업로드. 큰 파일만 stripe 병렬 (작은 파일은 open 왕복 N 번이 더 비쌈).
/// 끝까지 올리지 못하면 이번에 새로 만든 원격 파일은 지운다 ([`IncompleteUpload`]).
#[allow(clippy::too_many_arguments)]
async fn upload_job(
    sftp_id: &str,
    local_path: &str,
    remote_path: &str,
    total_bytes: u64,
    transferred: Arc<AtomicU64>,
    cancelled: Arc<AtomicBool>,
    sftp: &SftpManager,
    emit: &(impl Fn(bool) + Clone + Send + Sync + 'static),
) -> Result<(), String> {
    let incomplete = IncompleteUpload::for_new_file(sftp, sftp_id, remote_path).await;
    let result = if total_bytes < SERIAL_THRESHOLD {
        upload_serial(
            sftp_id,
            local_path,
            remote_path,
            transferred,
            Arc::clone(&cancelled),
            sftp,
            emit,
        )
        .await
    } else {
        upload_parallel(
            sftp_id,
            local_path,
            remote_path,
            total_bytes,
            transferred,
            Arc::clone(&cancelled),
            sftp,
            emit,
        )
        .await
    };
    finish_upload(incomplete, result, &cancelled).await
}

/// 업로드 — stripe 병렬.
#[allow(clippy::too_many_arguments)]
async fn upload_parallel(
    sftp_id: &str,
    local_path: &str,
    remote_path: &str,
    total_bytes: u64,
    transferred: Arc<AtomicU64>,
    cancelled: Arc<AtomicBool>,
    sftp: &SftpManager,
    emit: &(impl Fn(bool) + Clone + Send + Sync + 'static),
) -> Result<(), String> {
    // 1. 빈 파일 생성 (기존 내용 truncate). drop 으로 즉시 close.
    {
        let _f = sftp.open_write(sftp_id, remote_path).await?;
    }

    // 2. N 개 stripe 를 독립 worker 로.
    let stop = Arc::new(AtomicBool::new(false));
    let stripe = total_bytes.div_ceil(PARALLEL_STRIPES);
    let mut handles = Vec::with_capacity(PARALLEL_STRIPES as usize);
    for i in 0..PARALLEL_STRIPES {
        let start = i * stripe;
        let end = ((i + 1) * stripe).min(total_bytes);
        if start >= end {
            break;
        }

        let sftp = sftp.clone();
        let sftp_id = sftp_id.to_string();
        let local_path = local_path.to_string();
        let remote_path = remote_path.to_string();
        let transferred = Arc::clone(&transferred);
        let cancelled = Arc::clone(&cancelled);
        let emit = emit.clone();
        let stop = Arc::clone(&stop);

        handles.push(tokio::spawn(stop_on_error(Arc::clone(&stop), async move {
            let mut local = tokio::fs::File::open(&local_path)
                .await
                .map_err(|e| format!("Failed to open local file: {e}"))?;
            local
                .seek(SeekFrom::Start(start))
                .await
                .map_err(|e| format!("Local seek failed: {e}"))?;

            let mut remote = sftp
                .open_write_existing(&sftp_id, &remote_path)
                .await?;
            remote
                .seek(SeekFrom::Start(start))
                .await
                .map_err(|e| format!("Remote seek failed: {e}"))?;

            let mut buf = vec![0u8; CHUNK_SIZE];
            let mut pos = start;
            while pos < end {
                if cancelled.load(Ordering::Relaxed) || stop.load(Ordering::Relaxed) {
                    return Ok::<(), String>(());
                }
                let want = ((end - pos) as usize).min(buf.len());
                let n = local
                    .read(&mut buf[..want])
                    .await
                    .map_err(|e| format!("Local read failed: {e}"))?;
                if n == 0 {
                    break;
                }
                remote
                    .write_all(&buf[..n])
                    .await
                    .map_err(|e| format!("Remote write failed: {e}"))?;
                transferred.fetch_add(n as u64, Ordering::Relaxed);
                pos += n as u64;
                emit(false);
            }
            // 큐에 넣은 뒤 로컬 파일이 줄어들면 자기 구간을 다 채우지 못한다. 그대로 성공 처리하면
            // 원격에는 크기만 맞고 중간이 빈 파일이 남는다.
            if pos < end {
                return Err("Local file changed during upload (ended early)".to_string());
            }
            remote
                .shutdown()
                .await
                .map_err(|e| format!("Remote close failed: {e}"))?;
            Ok(())
        })));
    }

    join_stripes(handles, &stop, "Upload").await
}

async fn upload_serial(
    sftp_id: &str,
    local_path: &str,
    remote_path: &str,
    transferred: Arc<AtomicU64>,
    cancelled: Arc<AtomicBool>,
    sftp: &SftpManager,
    emit: &impl Fn(bool),
) -> Result<(), String> {
    let mut src = tokio::fs::File::open(local_path)
        .await
        .map_err(|e| format!("Failed to open local file: {e}"))?;
    let mut dst = sftp.open_write(sftp_id, remote_path).await?;
    let mut buf = vec![0u8; CHUNK_SIZE];
    loop {
        if cancelled.load(Ordering::Relaxed) {
            return Ok(());
        }
        let n = src
            .read(&mut buf)
            .await
            .map_err(|e| format!("Local read failed: {e}"))?;
        if n == 0 {
            break;
        }
        dst.write_all(&buf[..n])
            .await
            .map_err(|e| format!("Remote write failed: {e}"))?;
        transferred.fetch_add(n as u64, Ordering::Relaxed);
        emit(false);
    }
    dst.shutdown()
        .await
        .map_err(|e| format!("Remote close failed: {e}"))?;
    Ok(())
}

/// 다운로드. 임시 파일에 받고, 전부 받은 뒤에만 대상 이름으로 옮긴다 ([`PartialDownload`]).
#[allow(clippy::too_many_arguments)]
async fn download_job(
    sftp_id: &str,
    remote_path: &str,
    local_path: &str,
    total_bytes: u64,
    transferred: Arc<AtomicU64>,
    cancelled: Arc<AtomicBool>,
    sftp: &SftpManager,
    emit: &(impl Fn(bool) + Clone + Send + Sync + 'static),
) -> Result<(), String> {
    if let Some(parent) = Path::new(local_path).parent() {
        let _ = tokio::fs::create_dir_all(parent).await;
    }

    // 여기서부터 오류로 빠져나가면 `partial` 이 drop 되며 임시 파일을 지운다.
    let partial = PartialDownload::new(local_path);
    if total_bytes < SERIAL_THRESHOLD {
        download_serial(
            sftp_id,
            remote_path,
            &partial.path,
            transferred,
            Arc::clone(&cancelled),
            sftp,
            emit,
        )
        .await?;
    } else {
        download_parallel(
            sftp_id,
            remote_path,
            &partial.path,
            total_bytes,
            transferred,
            Arc::clone(&cancelled),
            sftp,
            emit,
        )
        .await?;
    }

    // 취소되면 worker 들은 오류 없이 조용히 빠져나온다. 받다 만 파일을 대상 이름으로
    // 옮기지 않도록 여기서 다시 확인한다 (그냥 반환하면 임시 파일은 지워진다).
    if cancelled.load(Ordering::Relaxed) {
        return Ok(());
    }
    partial.commit().await
}

/// 다운로드 — stripe 병렬. `local_path` 는 받는 동안 쓰는 임시 파일 경로.
#[allow(clippy::too_many_arguments)]
async fn download_parallel(
    sftp_id: &str,
    remote_path: &str,
    local_path: &str,
    total_bytes: u64,
    transferred: Arc<AtomicU64>,
    cancelled: Arc<AtomicBool>,
    sftp: &SftpManager,
    emit: &(impl Fn(bool) + Clone + Send + Sync + 'static),
) -> Result<(), String> {
    // 로컬 파일을 만들고 set_len 으로 pre-allocate — 각 worker 가 자기 range 를 덮어씀.
    {
        let f = tokio::fs::File::create(local_path)
            .await
            .map_err(|e| format!("Failed to create local file: {e}"))?;
        f.set_len(total_bytes)
            .await
            .map_err(|e| format!("Failed to pre-allocate local file: {e}"))?;
    }

    let stop = Arc::new(AtomicBool::new(false));
    let stripe = total_bytes.div_ceil(PARALLEL_STRIPES);
    let mut handles = Vec::with_capacity(PARALLEL_STRIPES as usize);
    for i in 0..PARALLEL_STRIPES {
        let start = i * stripe;
        let end = ((i + 1) * stripe).min(total_bytes);
        if start >= end {
            break;
        }

        let sftp = sftp.clone();
        let sftp_id = sftp_id.to_string();
        let remote_path = remote_path.to_string();
        let local_path = local_path.to_string();
        let transferred = Arc::clone(&transferred);
        let cancelled = Arc::clone(&cancelled);
        let emit = emit.clone();
        let stop = Arc::clone(&stop);

        handles.push(tokio::spawn(stop_on_error(Arc::clone(&stop), async move {
            let mut remote = sftp.open_read(&sftp_id, &remote_path).await?;
            remote
                .seek(SeekFrom::Start(start))
                .await
                .map_err(|e| format!("Remote seek failed: {e}"))?;

            let mut local = tokio::fs::OpenOptions::new()
                .write(true)
                .open(&local_path)
                .await
                .map_err(|e| format!("Failed to open local file: {e}"))?;
            local
                .seek(SeekFrom::Start(start))
                .await
                .map_err(|e| format!("Local seek failed: {e}"))?;

            let mut buf = vec![0u8; CHUNK_SIZE];
            let mut pos = start;
            while pos < end {
                if cancelled.load(Ordering::Relaxed) || stop.load(Ordering::Relaxed) {
                    return Ok::<(), String>(());
                }
                let want = ((end - pos) as usize).min(buf.len());
                let n = remote
                    .read(&mut buf[..want])
                    .await
                    .map_err(|e| format!("Remote read failed: {e}"))?;
                if n == 0 {
                    break;
                }
                local
                    .write_all(&buf[..n])
                    .await
                    .map_err(|e| format!("Local write failed: {e}"))?;
                transferred.fetch_add(n as u64, Ordering::Relaxed);
                pos += n as u64;
                emit(false);
            }
            // 큐에 넣은 뒤 원격 파일이 줄어들면 자기 구간을 다 받지 못한다. 그대로 성공 처리하면
            // 크기만 맞고 중간이 0 으로 찬 파일이 남는다.
            if pos < end {
                return Err("Remote file changed during download (ended early)".to_string());
            }
            // tokio 의 파일 쓰기는 뒤에서 이뤄진다. flush 로 끝까지 기다려야 마지막 쓰기의
            // 오류(디스크 가득 참 등)가 여기서 드러난다 — 안 그러면 성공으로 보고된다.
            local
                .flush()
                .await
                .map_err(|e| format!("Local flush failed: {e}"))?;
            Ok(())
        })));
    }

    join_stripes(handles, &stop, "Download").await
}

async fn download_serial(
    sftp_id: &str,
    remote_path: &str,
    local_path: &str,
    transferred: Arc<AtomicU64>,
    cancelled: Arc<AtomicBool>,
    sftp: &SftpManager,
    emit: &impl Fn(bool),
) -> Result<(), String> {
    let mut src = sftp.open_read(sftp_id, remote_path).await?;
    let mut dst = tokio::fs::File::create(local_path)
        .await
        .map_err(|e| format!("Failed to create local file: {e}"))?;
    let mut buf = vec![0u8; CHUNK_SIZE];
    loop {
        if cancelled.load(Ordering::Relaxed) {
            return Ok(());
        }
        let n = src
            .read(&mut buf)
            .await
            .map_err(|e| format!("Remote read failed: {e}"))?;
        if n == 0 {
            break;
        }
        dst.write_all(&buf[..n])
            .await
            .map_err(|e| format!("Local write failed: {e}"))?;
        transferred.fetch_add(n as u64, Ordering::Relaxed);
        emit(false);
    }
    dst.flush()
        .await
        .map_err(|e| format!("Local flush failed: {e}"))?;
    Ok(())
}

/// 서버 간 복사. 업로드와 마찬가지로, 끝까지 복사하지 못하면 이번에 새로 만든 대상 파일은 지운다.
#[allow(clippy::too_many_arguments)]
async fn server_to_server_job(
    src_sftp_id: &str,
    src_path: &str,
    dst_sftp_id: &str,
    dst_path: &str,
    transferred: Arc<AtomicU64>,
    cancelled: Arc<AtomicBool>,
    sftp: &SftpManager,
    emit: &impl Fn(bool),
) -> Result<(), String> {
    let incomplete = IncompleteUpload::for_new_file(sftp, dst_sftp_id, dst_path).await;
    let result = server_to_server_copy(
        src_sftp_id,
        src_path,
        dst_sftp_id,
        dst_path,
        transferred,
        Arc::clone(&cancelled),
        sftp,
        emit,
    )
    .await;
    finish_upload(incomplete, result, &cancelled).await
}

/// server-to-server 는 양쪽 SFTP 세션을 동시에 태워야 하는 다른 문제라 순차 유지.
/// 청크만 크게 잡아 오버헤드 축소.
#[allow(clippy::too_many_arguments)]
async fn server_to_server_copy(
    src_sftp_id: &str,
    src_path: &str,
    dst_sftp_id: &str,
    dst_path: &str,
    transferred: Arc<AtomicU64>,
    cancelled: Arc<AtomicBool>,
    sftp: &SftpManager,
    emit: &impl Fn(bool),
) -> Result<(), String> {
    let mut src = sftp.open_read(src_sftp_id, src_path).await?;
    let mut dst = sftp.open_write(dst_sftp_id, dst_path).await?;
    let mut buf = vec![0u8; CHUNK_SIZE];
    loop {
        if cancelled.load(Ordering::Relaxed) {
            return Ok(());
        }
        let n = src
            .read(&mut buf)
            .await
            .map_err(|e| format!("Source read failed: {e}"))?;
        if n == 0 {
            break;
        }
        dst.write_all(&buf[..n])
            .await
            .map_err(|e| format!("Dest write failed: {e}"))?;
        transferred.fetch_add(n as u64, Ordering::Relaxed);
        emit(false);
    }
    dst.shutdown()
        .await
        .map_err(|e| format!("Dest close failed: {e}"))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 테스트마다 따로 쓰는 임시 폴더. 끝나면 지운다.
    struct Scratch(std::path::PathBuf);

    impl Scratch {
        fn new() -> Self {
            let dir = std::env::temp_dir().join(format!("cygnus-test-{}", uuid::Uuid::new_v4()));
            std::fs::create_dir_all(&dir).expect("create scratch dir");
            Self(dir)
        }

        fn file(&self, name: &str) -> String {
            self.0.join(name).to_string_lossy().to_string()
        }

        fn names(&self) -> Vec<String> {
            let mut names: Vec<String> = std::fs::read_dir(&self.0)
                .expect("read scratch dir")
                .flatten()
                .map(|entry| entry.file_name().to_string_lossy().to_string())
                .collect();
            names.sort();
            names
        }
    }

    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn partial_download_is_written_next_to_the_destination_under_another_name() {
        let scratch = Scratch::new();
        let dest = scratch.file("backup.tar");
        let first = PartialDownload::new(&dest);
        let second = PartialDownload::new(&dest);

        assert!(first.path.starts_with(&format!("{dest}.")));
        assert!(first.path.ends_with(".part"));
        // 같은 대상으로 가는 작업이 둘이어도 서로의 임시 파일을 건드리지 않는다.
        assert_ne!(first.path, second.path);
    }

    #[test]
    fn abandoned_download_removes_its_partial_and_keeps_the_existing_file() {
        let scratch = Scratch::new();
        let dest = scratch.file("config.yml");
        std::fs::write(&dest, "original").unwrap();

        {
            let partial = PartialDownload::new(&dest);
            std::fs::write(&partial.path, "half of the new conte").unwrap();
            // 오류·취소로 commit 없이 빠져나가는 경우.
        }

        assert_eq!(scratch.names(), ["config.yml"]);
        assert_eq!(std::fs::read_to_string(&dest).unwrap(), "original");
    }

    #[tokio::test]
    async fn committed_download_replaces_the_destination() {
        let scratch = Scratch::new();
        let dest = scratch.file("config.yml");
        std::fs::write(&dest, "original").unwrap();

        let partial = PartialDownload::new(&dest);
        std::fs::write(&partial.path, "new content").unwrap();
        partial.commit().await.expect("commit");

        assert_eq!(scratch.names(), ["config.yml"]);
        assert_eq!(std::fs::read_to_string(&dest).unwrap(), "new content");
    }

    #[tokio::test]
    async fn failed_commit_cleans_up_the_partial() {
        let scratch = Scratch::new();
        // 같은 이름의 (비어 있지 않은) 폴더가 있어 옮길 수 없는 경우.
        let dest = scratch.file("report");
        std::fs::create_dir(&dest).unwrap();
        std::fs::write(scratch.0.join("report").join("keep.txt"), "keep").unwrap();

        let partial = PartialDownload::new(&dest);
        std::fs::write(&partial.path, "data").unwrap();
        let result = partial.commit().await;

        assert!(result.is_err());
        assert_eq!(scratch.names(), ["report"]);
        assert!(scratch.0.join("report").join("keep.txt").exists());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn replacing_through_a_symlink_keeps_the_link_and_the_mode() {
        use std::os::unix::fs::PermissionsExt;

        let scratch = Scratch::new();
        let real = scratch.file("real.sh");
        let link = scratch.file("link.sh");
        std::fs::write(&real, "old").unwrap();
        std::fs::set_permissions(&real, std::fs::Permissions::from_mode(0o755)).unwrap();
        std::os::unix::fs::symlink(&real, &link).unwrap();

        let partial = PartialDownload::new(&link);
        std::fs::write(&partial.path, "new").unwrap();
        partial.commit().await.expect("commit");

        assert!(std::fs::symlink_metadata(&link).unwrap().file_type().is_symlink());
        assert_eq!(std::fs::read_to_string(&real).unwrap(), "new");
        let mode = std::fs::metadata(&real).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o755);
    }

    #[tokio::test]
    async fn stripes_report_the_first_error_and_stop_the_rest() {
        let stop = Arc::new(AtomicBool::new(false));
        let waiting = Arc::clone(&stop);
        let handles = vec![
            // 실제 worker 처럼 stop 이 올라가야 빠져나온다. 실패하는 stripe 보다 앞에 있어서,
            // 실패한 쪽이 직접 stop 을 올리지 않으면 이 테스트는 끝나지 않는다.
            tokio::spawn(stop_on_error(Arc::clone(&stop), async move {
                while !waiting.load(Ordering::Relaxed) {
                    tokio::task::yield_now().await;
                }
                Ok(())
            })),
            tokio::spawn(stop_on_error(Arc::clone(&stop), async {
                Err("disk full".to_string())
            })),
        ];

        let result = join_stripes(handles, &stop, "Download").await;

        assert_eq!(result, Err("disk full".to_string()));
        assert!(stop.load(Ordering::Relaxed));
    }

    #[tokio::test]
    async fn stripes_succeed_when_every_worker_does() {
        let stop = AtomicBool::new(false);
        let handles = vec![
            tokio::spawn(async { Ok::<(), String>(()) }),
            tokio::spawn(async { Ok::<(), String>(()) }),
        ];

        assert_eq!(join_stripes(handles, &stop, "Upload").await, Ok(()));
        assert!(!stop.load(Ordering::Relaxed));
    }
}
