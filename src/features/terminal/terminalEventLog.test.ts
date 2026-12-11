import { describe, expect, it } from "vitest";

import { appendTerminalLifecycleEvent, TERMINAL_EVENT_LOG_LIMIT, type TerminalLifecycleEvent } from "./terminalEventLog";

describe("SSH connection event log", () => {
  it("bounds each ledger and leaves dropped data out", () => {
    let ledger: readonly TerminalLifecycleEvent[] = [];
    for (let index = 0; index < TERMINAL_EVENT_LOG_LIMIT + 10; index += 1) {
      ledger = appendTerminalLifecycleEvent(ledger, index % 2 ? "reconnected" : "reconnecting", index);
    }
    expect(ledger).toHaveLength(TERMINAL_EVENT_LOG_LIMIT);
    expect(ledger[0]?.at).toBe(10);
    expect(ledger[ledger.length - 1]?.at).toBe(TERMINAL_EVENT_LOG_LIMIT + 9);
  });

  it("only retains a valid numeric exit code on disconnect and coalesces repeated markers", () => {
    const initial = appendTerminalLifecycleEvent([], "attached", 1, 123);
    expect(initial).toEqual([{ kind: "attached", at: 1, exitCode: null }]);
    expect(appendTerminalLifecycleEvent(initial, "attached", 2)).toBe(initial);
    const disconnected = appendTerminalLifecycleEvent(initial, "disconnected", 3, Number.NaN);
    expect(disconnected[1]?.exitCode).toBeNull();
    expect(appendTerminalLifecycleEvent(initial, "disconnected", 3, 7)[1]?.exitCode).toBe(7);
  });
});
