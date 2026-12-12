import { describe, expect, it, vi } from "vitest";
import { openRemoteLocalTextCopy } from "./remoteFileLocalTextCopy";
import type { RemoteFileReadResult } from "./remoteFileTypes";

const source = { connectionId: "fixture-source", sessionId: "session-a", path: "/etc/fixture.conf" };
const metadata = { name: "fixture.conf", path: source.path, size: 8, mtime: 1 };
function fixture() {
  const result: RemoteFileReadResult = {
    content: "远程\r\nfixture", editable: true, encoding: "utf-8", is_binary: false,
    ...metadata, metadata,
  };
  return {
    readText: vi.fn().mockResolvedValue(result),
    currentSession: vi.fn().mockReturnValue(source.sessionId),
    saveAndOpen: vi.fn().mockResolvedValue({ status: "opened", local_path: "C:\\tmp\\copy.txt" }),
    result,
  };
}

describe("opening remote text as a local-only copy", () => {
  it("reads only the selected source and supplies UTF-8 text, not a local path or executable", async () => {
    const f = fixture();
    expect(await openRemoteLocalTextCopy(source, f)).toMatchObject({ status: "opened" });
    expect(f.readText).toHaveBeenCalledExactlyOnceWith(source.connectionId, source.path);
    expect(f.saveAndOpen).toHaveBeenCalledExactlyOnceWith("远程\r\nfixture");
  });

  it("never reads a stale source or presents a destination after a reconnect", async () => {
    const f = fixture();
    f.currentSession.mockReturnValueOnce("session-b");
    expect(await openRemoteLocalTextCopy(source, f)).toEqual({ status: "stale_source" });
    expect(f.readText).not.toHaveBeenCalled();
    f.currentSession.mockReturnValueOnce("session-a").mockReturnValueOnce("reconnected-session");
    expect(await openRemoteLocalTextCopy(source, f)).toEqual({ status: "stale_source" });
    expect(f.saveAndOpen).not.toHaveBeenCalled();
  });

  it("refuses binary, NUL and oversized multibyte text without opening", async () => {
    const f = fixture();
    for (const result of [
      { ...f.result, is_binary: true },
      { ...f.result, content: "invalid\0binary" },
      { ...f.result, content: "字".repeat(700_000) },
    ]) {
      f.readText.mockResolvedValueOnce(result);
      expect(await openRemoteLocalTextCopy(source, f)).toEqual({ status: "unsupported_text" });
    }
    expect(f.saveAndOpen).not.toHaveBeenCalled();
  });
});
