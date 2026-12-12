import { describe, expect, it, vi } from "vitest";
import { createTerminalPathInsertionRegistry } from "./terminalPathInsertion";

function fixture() {
  const registry = createTerminalPathInsertionRegistry();
  function terminal(tabId: string) {
    let sessionId: string | null = `session-${tabId}`;
    let bracketedPasteReady = true;
    const focus = vi.fn();
    const write = vi.fn<(id: string, data: string) => Promise<void>>().mockResolvedValue(undefined);
    const unregister = registry.register(tabId, {
      current: () => sessionId ? { sessionId, bracketedPasteReady, focus } : null,
      write,
    });
    return {
      write,
      focus,
      unregister,
      setSession: (value: string | null) => { sessionId = value; },
      setBracketedPasteReady: (value: boolean) => { bracketedPasteReady = value; },
    };
  }
  const a = terminal("a-same-profile");
  const b = terminal("b-same-profile");
  const c = terminal("c-other-profile");
  return { registry, a, b, c, terminal };
}

describe("Files path insertion in one SSH terminal", () => {
  it("writes a single quoted path, without submitting it or targeting same-profile peers", async () => {
    const { registry, a, b, c } = fixture();
    const action = registry.capture("a-same-profile");
    const payload = "\x1b[200~'/srv/A 空格'\"'\"'s/\$file.conf'\x1b[201~";
    expect(await action?.("/srv/A 空格's/\$file.conf")).toBe("inserted");
    expect(a.write.mock.calls).toEqual([["session-a-same-profile", payload]]);
    expect(a.write.mock.calls[0]?.[1]).not.toMatch(/[\r\n]/);
    expect(b.write).not.toHaveBeenCalled();
    expect(c.write).not.toHaveBeenCalled();
    expect(a.focus).toHaveBeenCalledOnce();
  });

  it("rejects a captured menu action after either reconnecting or replacing that pane", async () => {
    const { registry, a, b, c, terminal } = fixture();
    const oldAction = registry.capture("a-same-profile");
    a.setSession("reconnected");
    expect(await oldAction?.("/srv/a")).toBe("stale");
    const newAction = registry.capture("a-same-profile");
    const replacement = terminal("a-same-profile");
    a.unregister(); // Old effect cleanup must leave the replacement registered.
    expect(await newAction?.("/srv/b")).toBe("stale");
    expect(a.write).not.toHaveBeenCalled();
    expect(b.write).not.toHaveBeenCalled();
    expect(c.write).not.toHaveBeenCalled();
    expect(replacement.write).not.toHaveBeenCalled();
    expect(registry.capture("a-same-profile")).not.toBeNull();
  });

  it("refuses unknown bracketed paste mode or control characters without writing", async () => {
    const { registry, a } = fixture();
    const action = registry.capture("a-same-profile");
    for (const path of ["relative", "/bad\rA", "/bad\nA", "/bad\x1b[201~", "/bad\x00A", "/bad\u009bA"]) {
      expect(await action?.(path)).toBe("invalid");
    }
    a.setBracketedPasteReady(false);
    expect(await action?.("/srv/file")).toBe("unsupported");
    expect(a.write).not.toHaveBeenCalled();
  });
});
