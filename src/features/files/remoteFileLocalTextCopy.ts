import type { LocalTextCopyResult } from "../../shared/tauri/commands";
import type { RemoteFileReadResult } from "./remoteFileTypes";

interface RemoteTextCopySource {
  connectionId: string;
  path: string;
  sessionId: string;
}

interface RemoteLocalTextCopyOperations {
  currentSession: () => string | null;
  readText: (connectionId: string, path: string) => Promise<RemoteFileReadResult>;
  saveAndOpen: (text: string) => Promise<LocalTextCopyResult>;
}

export type RemoteLocalTextCopyResult = LocalTextCopyResult
  | { status: "stale_source" | "unsupported_text" };

const maxLocalTextCopyBytes = 2 * 1024 * 1024;

export async function openRemoteLocalTextCopy(
  source: RemoteTextCopySource,
  operations: RemoteLocalTextCopyOperations,
): Promise<RemoteLocalTextCopyResult> {
  if (operations.currentSession() !== source.sessionId) return { status: "stale_source" };
  const result = await operations.readText(source.connectionId, source.path);
  if (operations.currentSession() !== source.sessionId) return { status: "stale_source" };
  if (result.encoding !== "utf-8" || !result.editable || result.is_binary ||
    result.content.includes("\0") || new TextEncoder().encode(result.content).length > maxLocalTextCopyBytes) {
    return { status: "unsupported_text" };
  }
  return operations.saveAndOpen(result.content);
}
