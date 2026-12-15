import { beforeEach, describe, expect, it, vi } from "vitest";
import { invoke as nativeInvoke, type Channel } from "@tauri-apps/api/core";
import type { FileEntry, TransferEvent } from "../types/sftp";
import { createEnqueuers, dispatchUpload } from "./transferService";

vi.mock("@tauri-apps/api/core", () => ({ invoke: vi.fn() }));
const native = vi.mocked(nativeInvoke);

const entry = (name: string, path: string, is_dir = false): FileEntry => ({
  name,
  path,
  is_dir,
  size: 0,
  modified: null,
  permissions: null,
});

/** 로컬 폴더 내용. Rust 쪽 list_local_dir 처럼 includeHidden 이 없으면 dotfile 을 뺀다. */
const LOCAL: Record<string, FileEntry[]> = {
  "/work/site": [
    entry(".github", "/work/site/.github", true),
    entry(".env", "/work/site/.env"),
    entry("index.html", "/work/site/index.html"),
  ],
  "/work/site/.github": [entry("deploy.yml", "/work/site/.github/deploy.yml")],
};

beforeEach(() => {
  native.mockReset();
  native.mockImplementation(async (command, args) => {
    const { path, includeHidden } = (args ?? {}) as {
      path?: string;
      includeHidden?: boolean;
    };
    if (command === "list_local_dir") {
      const all = LOCAL[path ?? ""] ?? [];
      return includeHidden ? all : all.filter((e) => !e.name.startsWith("."));
    }
    if (command === "sftp_exists") return false;
    return undefined;
  });
});

describe("dispatchUpload", () => {
  it("uploads dotfiles and dot-folders when a folder is uploaded", async () => {
    const onError = vi.fn();
    const enqueuers = createEnqueuers({
      channel: {} as Channel<TransferEvent>,
      onError,
    });

    const result = await dispatchUpload(
      [entry("site", "/work/site", true)],
      "sftp-1",
      "/var/www",
      { resolvePath: async (_checker, desired) => desired, enqueuers },
    );

    const uploads = native.mock.calls
      .filter(([command]) => command === "sftp_transfer_upload")
      .map(([, args]) => {
        const { localPath, remotePath } = args as {
          localPath: string;
          remotePath: string;
        };
        return [localPath, remotePath];
      });

    expect(uploads).toEqual([
      ["/work/site/.github/deploy.yml", "/var/www/site/.github/deploy.yml"],
      ["/work/site/.env", "/var/www/site/.env"],
      ["/work/site/index.html", "/var/www/site/index.html"],
    ]);
    expect(result).toEqual({ queued: 3, skipped: 0 });
    expect(onError).not.toHaveBeenCalled();
  });
});
