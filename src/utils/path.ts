/**
 * 같은 이름 충돌 회피용으로 파일명에 ` (N)` suffix 를 추가/증가시킨다.
 *
 * 규칙:
 * - 마지막 `.` 이후를 단일 확장자로 보고 보존한다 (`archive.tar.gz` → `archive.tar (1).gz`).
 *   대다수 UI 패턴과 일치하고 구현이 단순하다. 다중 확장자 완전 분해는 하지 않는다.
 * - 선두 `.` 으로 시작하는 dotfile (`.bashrc`) 은 확장자 없는 걸로 본다.
 * - 이미 ` (N)` 으로 끝나면 N+1 로 증가 (`foo (1).txt` → `foo (2).txt`).
 * - 경로가 없는 베어 파일명도 처리한다 (`foo.txt` → `foo (1).txt`).
 */
export function bumpName(remotePath: string): string {
  const lastSlash = remotePath.lastIndexOf("/");
  const dir = lastSlash >= 0 ? remotePath.substring(0, lastSlash) : "";
  const base = lastSlash >= 0 ? remotePath.substring(lastSlash + 1) : remotePath;
  const dot = base.lastIndexOf(".");
  // dot > 0 — 선두 dotfile 의 dot(=0) 은 확장자로 취급하지 않는다.
  const name = dot > 0 ? base.substring(0, dot) : base;
  const ext = dot > 0 ? base.substring(dot) : "";
  const match = name.match(/^(.*) \((\d+)\)$/);
  const nextName = match
    ? `${match[1]} (${parseInt(match[2], 10) + 1})`
    : `${name} (1)`;
  return dir ? `${dir}/${nextName}${ext}` : `${nextName}${ext}`;
}

/**
 * 로컬 OS 절대경로에서 마지막 요소(파일/폴더명)를 뽑는다.
 *
 * Windows 경로(`D:\data.json`, `\\server\share\a.txt`)는 `\` 와 `/` 를 모두 구분자로
 * 본다. 그 외(POSIX)에서는 `\` 가 파일명에 쓸 수 있는 문자라 `/` 만 구분자로 본다.
 * 플랫폼이 아니라 경로 모양으로 판별하므로 어느 OS 에서 실행해도 결과가 같다.
 */
export function localBaseName(localPath: string): string {
  const parts = localPath
    .split(isWindowsPath(localPath) ? /[\\/]+/ : /\/+/)
    .filter(Boolean);
  return parts.length > 0 ? parts[parts.length - 1] : localPath;
}

/** Windows 절대경로(드라이브 문자 `C:\…` 또는 UNC `\\server\share\…`) 모양인지. */
function isWindowsPath(path: string): boolean {
  return /^[A-Za-z]:([\\/]|$)/.test(path) || path.startsWith("\\\\");
}

/**
 * 앱이 Windows 에서 실행 중인지. Windows 의 Local 패널은 최상위(`/`)가 실제 폴더가
 * 아니라 드라이브 목록이라, 그 위치를 구분해야 할 때 쓴다.
 */
export function isWindowsHost(): boolean {
  return typeof navigator !== "undefined" && /Win/i.test(navigator.platform);
}

export interface PathCrumb {
  /** 경로 표시줄에 보여줄 이름 */
  label: string;
  /** 클릭하면 이동할 전체 경로 */
  path: string;
}

/**
 * 경로 표시줄용 — 최상위(`/`) 아래 각 단계를 (이름, 이동 경로) 로 돌려준다.
 *
 * - POSIX / 원격: `/home/me` → `home`(`/home`), `me`(`/home/me`)
 * - Windows 로컬: `C:\Users\me` → `C:`(`C:\`), `Users`(`C:\Users`), `me`(`C:\Users\me`)
 *   드라이브 루트는 `C:` 가 아니라 `C:\` 여야 한다 (`C:` 는 그 드라이브의 현재 폴더를 뜻함).
 * - UNC: `\\server\share` 를 한 단계로 묶는다 (서버만으로는 열 수 없다).
 */
export function pathCrumbs(path: string): PathCrumb[] {
  if (!isWindowsPath(path)) {
    const parts = path.split("/").filter(Boolean);
    return parts.map((label, i) => ({
      label,
      path: `/${parts.slice(0, i + 1).join("/")}`,
    }));
  }
  const unc = /^\\\\[^\\/]+[\\/]+[^\\/]+/.exec(path);
  const rootLabel = unc ? unc[0] : path.slice(0, 2);
  const root = `${rootLabel}\\`;
  const parts = path.slice(rootLabel.length).split(/[\\/]+/).filter(Boolean);
  return [
    { label: rootLabel, path: root },
    ...parts.map((label, i) => ({
      label,
      path: root + parts.slice(0, i + 1).join("\\"),
    })),
  ];
}

/** 한 단계 위 경로. 더 올라갈 곳이 없으면 최상위 `/`. */
export function parentPath(path: string): string {
  const crumbs = pathCrumbs(path);
  return crumbs.length >= 2 ? crumbs[crumbs.length - 2].path : "/";
}

/** `base/name` 결합. `base` 가 `/` 로 끝나는 경우도 안전. */
export function joinPath(base: string, name: string): string {
  return base.endsWith("/") ? `${base}${name}` : `${base}/${name}`;
}
