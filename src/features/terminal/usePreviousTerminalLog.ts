import { useEffect, useState } from "react";
import { terminalLogStatus, type TerminalLogStatus } from "../../shared/tauri/commands";

export const TERMINAL_LOG_POLL_MS = 750;
// Match the server-side simultaneous writer limit.
const MAX_PREVIOUS_CAPTURES = 16;
export const isTerminalLogActive = (status: TerminalLogStatus | null) => Boolean(status &&
  ["starting", "recording", "stopping"].includes(status.state));

interface PreviousCapture { sessionId: string; captureId: string; }
type Issue = TerminalLogStatus["state"] | "unknown";

export function usePreviousTerminalLog() {
  const [pending, setPending] = useState<PreviousCapture[]>([]);
  const [issue, setIssue] = useState<Issue | null>(null);

  function track(sessionId: string, status: TerminalLogStatus) {
    if (!isTerminalLogActive(status)) {
      if (status.state !== "stopped") setIssue(status.state);
      return;
    }
    const captureId = status.capture_id;
    setPending((previous) => previous.some((item) => item.captureId === captureId) ? previous
      : [...previous, { sessionId, captureId }].slice(-MAX_PREVIOUS_CAPTURES));
  }

  useEffect(() => {
    let cancelled = false;
    const timers = new Map<string, ReturnType<typeof setTimeout>>();
    function finish(captureId: string, outcome?: Issue) {
      if (cancelled) return;
      if (outcome) setIssue(outcome);
      setPending((previous) => previous.filter((item) => item.captureId !== captureId));
    }
    async function poll(item: PreviousCapture) {
      try {
        const next = await terminalLogStatus(item.sessionId);
        if (cancelled) return;
        if (!next || next.capture_id !== item.captureId) return finish(item.captureId, "unknown");
        if (!isTerminalLogActive(next)) return finish(item.captureId, next.state === "stopped" ? undefined : next.state);
        timers.set(item.captureId, setTimeout(() => void poll(item), TERMINAL_LOG_POLL_MS));
      } catch {
        finish(item.captureId, "unknown");
      }
    }
    pending.forEach((item) => void poll(item));
    return () => {
      cancelled = true;
      timers.forEach((timer) => clearTimeout(timer));
    };
  }, [pending]);

  return { track, issue, dismissIssue: () => setIssue(null) };
}
