import type { IBuffer } from "@xterm/xterm";

export const TERMINAL_SCROLLBACK_MAX_BYTES = 8 * 1024 * 1024;

type ScrollbackSnapshot =
  | { readonly kind: "empty" | "too-large" }
  | { readonly kind: "text"; readonly text: string };

/** Snapshot only the supplied pane's active xterm buffer, without altering selection. */
export function snapshotTerminalScrollback(
  buffer: Pick<IBuffer, "getLine" | "length"> | null | undefined,
  limit = TERMINAL_SCROLLBACK_MAX_BYTES,
): ScrollbackSnapshot {
  if (!buffer) return { kind: "empty" };

  const encoder = new TextEncoder();
  const chunks: string[] = [];
  let bytes = 0;
  let pendingBreaks = 0;
  for (let index = 0; index < buffer.length; index += 1) {
    const row = buffer.getLine(index);
    if (index > 0 && !row?.isWrapped) pendingBreaks += 1;
    const text = row?.translateToString(true) ?? "";
    if (!text) continue;
    // Defer physical blank rows so unused screen space at EOF is omitted.
    bytes += pendingBreaks + encoder.encode(text).length;
    if (bytes > limit) return { kind: "too-large" };
    if (pendingBreaks > 0) chunks.push("\n".repeat(pendingBreaks));
    chunks.push(text);
    pendingBreaks = 0;
  }
  return chunks.length === 0 ? { kind: "empty" } : { kind: "text", text: chunks.join("") };
}
