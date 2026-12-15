//! 원격 파일을 잠깐 로컬에 내려받아 두는 임시 폴더 (편집기로 열기, 바탕화면으로 끌어내기).
//!
//! 내용이 서버의 설정 파일일 수 있어 디스크에 오래 남기지 않는다.
//! - 폴더는 프로세스별(`<temp>/<kind>/<pid>/…`)이다. 앱이 두 개 떠 있어도 같은 파일을
//!   나눠 쓰지 않는다.
//! - 정상 종료 때 자기 폴더를 지운다 ([`remove_own`]). 단, 서버에 올리지 못한 편집 사본은
//!   유일한 저장본이므로 남긴다.
//! - 그렇게 남은 것과 비정상 종료로 남은 것은 다음 실행이 오래된 것만 골라 지운다
//!   ([`sweep_stale`]).

use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

/// "편집기로 열기" 용 사본.
pub const EDIT: &str = "cygnus-edit";
/// "바탕화면으로 끌기" 준비용 사본.
pub const DRAG_OUT: &str = "cygnus-drag-out";

const KINDS: [&str; 2] = [EDIT, DRAG_OUT];

/// 이 시간 동안 안의 어떤 파일도 바뀌지 않은 폴더만 "버려진 것"으로 본다. 며칠씩 켜 둔 다른
/// 인스턴스가 아직 쓰는 폴더이거나, 올리지 못해 남긴 편집 사본일 수 있어 넉넉히 둔다.
const STALE_AFTER: Duration = Duration::from_secs(7 * 24 * 60 * 60);

/// 이 프로세스 전용 임시 폴더. 만들지는 않는다 — 쓰는 쪽이 `create_dir_all` 한다.
pub fn process_dir(kind: &str) -> PathBuf {
    std::env::temp_dir()
        .join(kind)
        .join(std::process::id().to_string())
}

/// 이 프로세스가 만든 임시 폴더를 지운다. 편집 사본은 `FileWatcherManager` 가 지워도 되는
/// 것을 이미 골라 지웠으므로, 여기서는 비어 있는 폴더만 치운다.
pub fn remove_own() {
    let _ = std::fs::remove_dir_all(process_dir(DRAG_OUT));
    remove_empty_dirs(&process_dir(EDIT));
}

/// `root` 바로 아래의 빈 폴더와, 그 결과 비게 된 `root` 를 지운다. 파일은 건드리지 않는다.
fn remove_empty_dirs(root: &Path) {
    if let Ok(entries) = std::fs::read_dir(root) {
        for entry in entries.flatten() {
            // remove_dir 은 비어 있지 않으면 실패한다.
            let _ = std::fs::remove_dir(entry.path());
        }
    }
    let _ = std::fs::remove_dir(root);
}

/// 예전 실행이 남긴 임시 사본 중 오래된 것을 지운다. 프로세스별 폴더를 쓰기 전 버전이
/// 바로 아래에 남긴 파일·폴더도 같은 기준으로 정리된다.
pub fn sweep_stale() {
    let own = std::process::id().to_string();
    let now = SystemTime::now();
    for kind in KINDS {
        sweep_stale_in(&std::env::temp_dir().join(kind), &own, now, STALE_AFTER);
    }
}

/// `root` 바로 아래 항목 중, 이름이 `keep` 이 아니고 `max_age` 동안 바뀐 것이 없는 항목을 지운다.
fn sweep_stale_in(root: &Path, keep: &str, now: SystemTime, max_age: Duration) {
    let Ok(entries) = std::fs::read_dir(root) else {
        return;
    };
    for entry in entries.flatten() {
        if entry.file_name().to_string_lossy() == keep {
            continue;
        }
        let path = entry.path();
        // 시각을 알 수 없거나 미래로 찍혀 있으면 지우지 않는다.
        let stale = newest_modified(&path)
            .and_then(|modified| now.duration_since(modified).ok())
            .is_some_and(|age| age >= max_age);
        if !stale {
            continue;
        }
        // file_type 은 symlink 를 따라가지 않는다 — 링크는 링크 자체만 지운다.
        let is_dir = entry.file_type().map(|t| t.is_dir()).unwrap_or(false);
        let _ = if is_dir {
            std::fs::remove_dir_all(&path)
        } else {
            std::fs::remove_file(&path)
        };
    }
}

/// `path` 와 그 아래 모든 항목 중 가장 최근 수정 시각. symlink 는 따라가지 않는다.
fn newest_modified(path: &Path) -> Option<SystemTime> {
    let metadata = std::fs::symlink_metadata(path).ok()?;
    let mut newest = metadata.modified().ok()?;
    if metadata.is_dir() {
        for entry in std::fs::read_dir(path).ok()?.flatten() {
            if let Some(child) = newest_modified(&entry.path()) {
                newest = newest.max(child);
            }
        }
    }
    Some(newest)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 테스트마다 따로 쓰는 임시 폴더. 끝나면 지운다.
    struct Scratch(PathBuf);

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

    const HOUR: Duration = Duration::from_secs(60 * 60);

    #[test]
    fn process_dir_is_private_to_this_process() {
        let dir = process_dir(EDIT);
        assert!(dir.starts_with(std::env::temp_dir().join(EDIT)));
        assert!(dir.ends_with(std::process::id().to_string()));
    }

    #[test]
    fn stale_leftovers_are_removed_but_own_and_recent_ones_stay() {
        let scratch = Scratch::new();
        let root = &scratch.0;
        // 다른 프로세스가 남긴 폴더, 예전 버전이 남긴 파일, 그리고 이 프로세스의 폴더.
        std::fs::create_dir_all(root.join("111").join("sftp-a")).unwrap();
        std::fs::write(root.join("111").join("sftp-a").join("nginx.conf"), "old").unwrap();
        std::fs::write(root.join("legacy.txt"), "old").unwrap();
        std::fs::create_dir_all(root.join("222")).unwrap();
        std::fs::write(root.join("222").join("mine.txt"), "mine").unwrap();

        // 방금 만든 것들이라 "지금" 기준으로는 아무것도 오래되지 않았다.
        sweep_stale_in(root, "222", SystemTime::now(), 24 * HOUR);
        assert!(root.join("111").join("sftp-a").join("nginx.conf").exists());
        assert!(root.join("legacy.txt").exists());

        // 이틀 뒤의 시각으로 보면 남의 것은 오래됐고, 자기 폴더(`keep`)는 나이와 상관없이 남는다.
        let two_days_later = SystemTime::now() + 48 * HOUR;
        sweep_stale_in(root, "222", two_days_later, 24 * HOUR);
        assert!(!root.join("111").exists());
        assert!(!root.join("legacy.txt").exists());
        assert!(root.join("222").join("mine.txt").exists());
    }

    #[test]
    fn only_empty_dirs_are_removed_on_exit() {
        let scratch = Scratch::new();
        let root = scratch.0.join("333");
        std::fs::create_dir_all(root.join("sftp-done")).unwrap();
        std::fs::create_dir_all(root.join("sftp-unsaved").join("key")).unwrap();
        let kept = root.join("sftp-unsaved").join("key").join("nginx.conf");
        std::fs::write(&kept, "not uploaded").unwrap();

        remove_empty_dirs(&root);
        assert!(!root.join("sftp-done").exists());
        assert!(kept.exists());

        std::fs::remove_dir_all(root.join("sftp-unsaved")).unwrap();
        remove_empty_dirs(&root);
        assert!(!root.exists());
    }

    #[test]
    fn missing_root_is_ignored() {
        let scratch = Scratch::new();
        sweep_stale_in(&scratch.0.join("nope"), "1", SystemTime::now(), HOUR);
    }
}
