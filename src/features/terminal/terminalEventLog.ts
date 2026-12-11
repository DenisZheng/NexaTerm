export const TERMINAL_EVENT_LOG_LIMIT = 64;

export type TerminalLifecycleEventKind =
  | "attached"
  | "preview"
  | "connecting"
  | "connected"
  | "connectFailed"
  | "reconnecting"
  | "reconnected"
  | "reconnectFailed"
  | "disconnected"
  | "listenerFailed";

export interface TerminalLifecycleEvent {
  readonly kind: TerminalLifecycleEventKind;
  readonly at: number;
  readonly exitCode: number | null;
}

export function appendTerminalLifecycleEvent(
  entries: readonly TerminalLifecycleEvent[],
  kind: TerminalLifecycleEventKind,
  at: number,
  reportedExitCode?: number | null,
): readonly TerminalLifecycleEvent[] {
  const exitCode = kind === "disconnected" && typeof reportedExitCode === "number"
    && Number.isSafeInteger(reportedExitCode)
    ? reportedExitCode
    : null;
  const last = entries[entries.length - 1];
  if (last?.kind === kind && last.exitCode === exitCode) return entries;
  return [...entries.slice(1 - TERMINAL_EVENT_LOG_LIMIT), { kind, at, exitCode }];
}
