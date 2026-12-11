import { describe, expect, it } from "vitest";
import { resolveTerminalPresentation } from "./terminalDisplayOverrides";

const defaultView = { fontFamily: "monospace", fontSize: 13, cursorStyle: "block" as const,
  cursorBlink: true, theme: { foreground: "#ffffff" } };

describe("SSH session display overrides", () => {
  it("splits an explicit override from the currently inherited defaults", () => {
    const nextDefaults = { ...defaultView, fontSize: 16, theme: { foreground: "#eeeeee" } };
    const current = { sessionId: "pane-B-live", options: { fontSize: 24, cursorBlink: false } };
    const resolved = resolveTerminalPresentation(nextDefaults, "pane-B-live", current);
    expect(resolved).toEqual({ ...nextDefaults, cursorBlink: false, fontSize: 24 });
    expect(nextDefaults.cursorBlink).toBe(true);
  });

  it("does not inherit another instance's display or carry it across reconnect", () => {
    const original = { sessionId: "old", options: { fontSize: 23, cursorStyle: "bar" as const } };
    expect(resolveTerminalPresentation(defaultView, "other-pane", original)).toBe(defaultView);
    expect(resolveTerminalPresentation(defaultView, null, original)).toBe(defaultView);
    expect(resolveTerminalPresentation(defaultView, "new", original)).toBe(defaultView);
    expect(resolveTerminalPresentation(defaultView, "old", { ...original, options: {} })).toEqual(defaultView);
  });
});
