// @vitest-environment jsdom
import { act, cleanup, fireEvent, render, screen, waitFor, within } from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

import type { ConnectionProfile } from "../connections/connectionTypes";
import { TerminalPanel } from "./TerminalPanel";
import type { TerminalStateChangedEvent } from "./terminalTypes";

const mocks = vi.hoisted(() => ({
  nextPane: 0,
  copy: vi.fn(),
  save: vi.fn(),
  write: vi.fn(),
  keywordUpdate: vi.fn(),
  searchOpen: vi.fn(),
  macroOpen: vi.fn(),
  connect: vi.fn(),
  paneOptions: new Map<string, Record<string, unknown>>(),
  selectAll: vi.fn(),
  liveInput: vi.fn(),
  closeListeners: new Set<(event: TerminalStateChangedEvent) => void>(),
}));

vi.mock("@xterm/xterm", () => ({
  Terminal: class {
    readonly text = ["pane-A 中文", "pane-B separate"][mocks.nextPane++];
    readonly buffer = { active: {
      length: 1,
      getLine: () => ({ isWrapped: false, translateToString: () => this.text }),
    } };
    constructor(readonly options: Record<string, unknown>) {}
    readonly unicode = {};
    readonly cols = 80;
    readonly rows = 24;
    readonly element = null;
    open(host: HTMLElement) { host.setAttribute("data-testid", this.text); mocks.paneOptions.set(this.text, this.options); }
    getSelection() { return "tiny"; }
    selectAll = mocks.selectAll;
    loadAddon() {}
    attachCustomKeyEventHandler() {}
    onData() { return { dispose() {} }; }
    onResize() { return { dispose() {} }; }
    write(_data: string, done?: () => void) { done?.(); }
    writeln() {}
    focus() {}
    dispose() {}
  },
}));
vi.mock("@xterm/addon-fit", () => ({ FitAddon: class { fit() {} } }));
vi.mock("@xterm/addon-search", () => ({ SearchAddon: class {
  onDidChangeResults() { return { dispose() {} }; }
  clearDecorations() {}
} }));
vi.mock("@xterm/addon-unicode11", () => ({ Unicode11Addon: class {} }));
vi.mock("@xterm/addon-web-links", () => ({ WebLinksAddon: class {} }));
vi.mock("./terminalSemanticHighlight", () => ({
  createTerminalSemanticHighlighter: (terminal: { text: string }) => ({
    dispose() {}, setPalette() {}, setKeywordRules: (rules: unknown) => mocks.keywordUpdate(terminal.text, rules),
  }),
  getTerminalSemanticHighlightPalette: () => ({}),
}));
vi.mock("../../shared/i18n", () => ({
  useI18n: () => ({ t: (key: string) => key }),
  t: (key: string) => key,
}));
vi.mock("../../shared/clipboard", () => ({
  copyTextToClipboard: mocks.copy,
  readTextFromClipboard: async () => "",
}));
vi.mock("../../shared/tauri/runtime", () => ({ hasTauriRuntime: () => true }));
vi.mock("../../shared/tauri/commands", () => ({
  terminalScrollbackSave: mocks.save, terminalWrite: mocks.write, terminalClose: vi.fn(async () => {}),
  terminalConnect: mocks.connect, terminalResize: async () => {}, terminalHomeDirectory: async () => null,
}));
vi.mock("../../shared/tauri/events", () => ({
  listenTerminalConnectProgress: async () => () => {},
  listenTerminalOutput: async () => () => {},
  listenTerminalStateChanged: async (handler: (event: TerminalStateChangedEvent) => void) => {
    mocks.closeListeners.add(handler);
    return () => mocks.closeListeners.delete(handler);
  },
}));

const connection = { id: "same-profile", protocol: "ssh", username: "fixture" } as ConnectionProfile;
function twoPanes() {
  render(
    <>
      {["A", "B"].map((name) => (
        <TerminalPanel
          key={name} active={name === "A"} visible autoConnect={false}
          tabId={name} initialSessionId={name} connection={connection}
          fontFamily="Mono" fontSize={14} theme={{}} title={name} onUserInput={mocks.liveInput}
          onStatusChange={() => {}} onSearchOpen={mocks.searchOpen} onMacro={mocks.macroOpen}
        />
      ))}
    </>,
  );
}

function openMenuFor(pane: "pane-A 中文" | "pane-B separate") {
  fireEvent.contextMenu(screen.getByTestId(pane));
  return within(screen.getByRole("menu"));
}

beforeEach(() => {
  vi.clearAllMocks();
  mocks.nextPane = 0;
  mocks.paneOptions.clear();
  mocks.closeListeners.clear();
  vi.stubGlobal("ResizeObserver", class { observe() {} disconnect() {} });
});
afterEach(() => { cleanup(); vi.unstubAllGlobals(); });

describe("SSH terminal scrollback context actions", () => {
  it("applies display changes only to B, discards cancellation, and restores defaults on reconnect", async () => {
    mocks.connect.mockResolvedValue("B-replacement");
    twoPanes();
    const showB = async () => {
      fireEvent.click(openMenuFor("pane-B separate").getByText("terminal.display.menu"));
      return within(await screen.findByRole("dialog", { name: "terminal.display.title" }));
    };
    let dialog = await showB();
    fireEvent.click(dialog.getByRole("button", { name: "settings.appearance.terminalFontSize.title" }));
    fireEvent.click(await screen.findByRole("option", { name: "24" }));
    expect(mocks.paneOptions.get("pane-B separate")?.fontSize).toBe(14);
    fireEvent.click(dialog.getByRole("button", { name: "common.cancel" }));
    await waitFor(() => expect(screen.queryByRole("dialog")).toBeNull());

    dialog = await showB();
    fireEvent.click(dialog.getByRole("button", { name: "settings.appearance.terminalFontSize.title" }));
    fireEvent.click(await screen.findByRole("option", { name: "24" }));
    fireEvent.click(dialog.getByRole("button", { name: "settings.localTerminal.blink.title" }));
    fireEvent.click(await screen.findByRole("option", { name: "terminal.display.off" }));
    const color = dialog.getByRole<HTMLButtonElement>("button", { name: "terminal.display.colorScheme" });
    await waitFor(() => expect(color.disabled).toBe(false));
    fireEvent.click(color);
    fireEvent.change(await screen.findByRole("searchbox"), { target: { value: "iTerm2 Solarized Light" } });
    fireEvent.click(await screen.findByRole("option", { name: "iTerm2 Solarized Light" }));
    fireEvent.click(dialog.getByRole("button", { name: "terminal.display.apply" }));
    const background = (pane: string) => screen.getByTestId(pane).closest<HTMLElement>(".terminal-panel")
      ?.style.getPropertyValue("--mx-terminal");
    expect(background("pane-B separate")).toBe("#FDF6E3");
    expect(background("pane-A 中文")).toBe("");
    expect(mocks.paneOptions.get("pane-B separate")).toMatchObject({ fontSize: 24, cursorBlink: false });
    expect(mocks.paneOptions.get("pane-A 中文")).toMatchObject({ fontSize: 14, cursorBlink: true });
    expect(mocks.write).not.toHaveBeenCalled();

    fireEvent.click(openMenuFor("pane-B separate").getByText("terminal.menu.reconnect"));
    await waitFor(() => expect(mocks.connect).toHaveBeenCalledOnce());
    expect(mocks.paneOptions.get("pane-B separate")).toMatchObject({ fontSize: 14, cursorBlink: true });
    await waitFor(() => expect(background("pane-B separate")).toBe(""));
    expect(mocks.paneOptions.get("pane-A 中文")).toMatchObject({ fontSize: 14, cursorBlink: true });
  });

  it("applies keyword rules to B only and invalidates them on disconnect", async () => {
    twoPanes();
    fireEvent.click(openMenuFor("pane-B separate").getByText("terminal.keywords.menu"));
    const dialog = within(await screen.findByRole("dialog", { name: "terminal.keywords.title" }));
    fireEvent.click(dialog.getByRole("button", { name: "terminal.keywords.add" }));
    fireEvent.change(dialog.getByRole("textbox"), { target: { value: "[ERR].*" } });
    mocks.keywordUpdate.mockClear();
    fireEvent.click(dialog.getByRole("button", { name: "terminal.display.apply" }));
    expect(mocks.keywordUpdate).toHaveBeenCalledExactlyOnceWith("pane-B separate", [{ text: "[ERR].*", kind: "error" }]);
    await waitFor(() => expect(mocks.closeListeners.size).toBe(2));
    act(() => mocks.closeListeners.forEach((listener) => listener({
      session_id: "B", request_id: "B", state: "closed", exit_status: 0,
    })));
    expect(mocks.keywordUpdate).toHaveBeenLastCalledWith("pane-B separate", []);
    expect(mocks.write).not.toHaveBeenCalled();
  });

  it("sends an explicit special key exactly once to the originating pane, bypassing Live input", async () => {
    mocks.write.mockResolvedValue(undefined);
    twoPanes();
    const showB = async () => {
      await waitFor(() => expect(mocks.closeListeners.size).toBe(2));
      fireEvent.click(openMenuFor("pane-B separate").getByText("terminal.specialKeys.menu"));
      return within(await screen.findByRole("dialog", { name: "terminal.specialKeys.title" }));
    };
    let dialog = await showB();
    expect(dialog.getByRole<HTMLButtonElement>("button", { name: "terminal.specialKeys.send" }).disabled).toBe(true);
    fireEvent.click(dialog.getByRole("button", { name: "terminal.specialKeys.action" }));
    fireEvent.click(await screen.findByRole("option", { name: "terminal.specialKeys.eof" }));
    expect(dialog.getByRole("status").textContent).toBe("terminal.specialKeys.eofDetail");
    expect(mocks.write).not.toHaveBeenCalled();
    fireEvent.click(dialog.getByRole("button", { name: "common.cancel" }));
    await waitFor(() => expect(screen.queryByRole("dialog")).toBeNull());
    expect(mocks.write).not.toHaveBeenCalled();

    dialog = await showB();
    fireEvent.click(dialog.getByRole("button", { name: "terminal.specialKeys.action" }));
    fireEvent.click(await screen.findByRole("option", { name: "terminal.specialKeys.interrupt" }));
    fireEvent.click(dialog.getByRole("button", { name: "terminal.specialKeys.send" }));
    await waitFor(() => expect(mocks.write).toHaveBeenCalledExactlyOnceWith("B", "\x03"));
    expect(mocks.liveInput).not.toHaveBeenCalled();
  });

  it("invalidates a selected special key when the originating session ends", async () => {
    twoPanes();
    await waitFor(() => expect(mocks.closeListeners.size).toBe(2));
    fireEvent.click(openMenuFor("pane-B separate").getByText("terminal.specialKeys.menu"));
    const dialog = within(await screen.findByRole("dialog", { name: "terminal.specialKeys.title" }));
    fireEvent.click(dialog.getByRole("button", { name: "terminal.specialKeys.action" }));
    fireEvent.click(await screen.findByRole("option", { name: "terminal.specialKeys.suspend" }));
    await waitFor(() => expect(mocks.closeListeners.size).toBe(2));
    act(() => mocks.closeListeners.forEach((listener) => listener({
      session_id: "B", request_id: "B", state: "closed", exit_status: 0,
    })));
    expect(screen.queryByRole("dialog")).toBeNull();
    expect(mocks.write).not.toHaveBeenCalled();
  });

  it("opens the macro confirmation for the originating pane without a PTY write", () => {
    twoPanes();
    fireEvent.click(openMenuFor("pane-B separate").getByText("macros.record.menu"));
    expect(mocks.macroOpen).toHaveBeenCalledExactlyOnceWith("B", "B", "record", expect.any(Function));
    expect(mocks.write).not.toHaveBeenCalled();
  });

  it("copies only the triggering pane, without changing selection or writing to a PTY", async () => {
    mocks.copy.mockResolvedValue(true);
    twoPanes();
    fireEvent.click(openMenuFor("pane-B separate").getByText("terminal.menu.copyScrollback"));
    await screen.findByText("terminal.menu.scrollbackCopied");
    expect(mocks.copy).toHaveBeenCalledExactlyOnceWith("pane-B separate");
    expect(mocks.selectAll).not.toHaveBeenCalled();
    expect(mocks.write).not.toHaveBeenCalled();
  });

  it("routes Find to the triggering tab, not the sibling active pane", async () => {
    twoPanes();
    fireEvent.click(openMenuFor("pane-B separate").getByText("terminal.menu.find"));
    await waitFor(() => expect(mocks.searchOpen).toHaveBeenCalledExactlyOnceWith("B"));
    expect(mocks.write).not.toHaveBeenCalled();
  });

  it("shows only the chosen pane lifecycle; a stale request match does not close it", async () => {
    twoPanes();
    await waitFor(() => expect(mocks.closeListeners.size).toBe(2));
    act(() => {
      const stale = { session_id: "other-session", request_id: "B", state: "closed", exit_status: 99 } as const;
      mocks.closeListeners.forEach((listener) => listener(stale));
      const actual = { session_id: "B", request_id: "B", state: "closed", exit_status: 7 } as const;
      mocks.closeListeners.forEach((listener) => listener(actual));
    });

    fireEvent.click(openMenuFor("pane-A 中文").getByText("terminal.menu.eventLog"));
    let log = within(await screen.findByRole("dialog", { name: "terminal.menu.eventLog" }));
    expect(log.getAllByRole("listitem")).toHaveLength(1);
    expect(log.getByText("terminal.eventLog.attached")).toBeDefined();
    fireEvent.click(log.getByRole("button", { name: "terminal.eventLog.close" }));
    await waitFor(() => expect(screen.queryByRole("dialog")).toBeNull());

    fireEvent.click(openMenuFor("pane-B separate").getByText("terminal.menu.eventLog"));
    log = within(await screen.findByRole("dialog", { name: "terminal.menu.eventLog" }));
    expect(log.getAllByRole("listitem")).toHaveLength(2);
    expect(log.getByText("terminal.eventLog.disconnectedWithCode")).toBeDefined();
    expect(log.queryByText(/pane-A 中文|pane-B separate|other-session|99/)).toBeNull();
    expect(mocks.write).not.toHaveBeenCalled();
  });

  it("supplies only text and translated dialog labels; cancellation emits no success", async () => {
    mocks.save.mockResolvedValue(false);
    twoPanes();
    fireEvent.click(openMenuFor("pane-A 中文").getByText("terminal.menu.saveScrollback"));
    await waitFor(() => expect(mocks.save).toHaveBeenCalledExactlyOnceWith(
      "pane-A 中文", "terminal.menu.saveScrollback", "dialog.logFile",
    ));
    expect(screen.queryByText("terminal.menu.scrollbackSaved")).toBeNull();
    expect(mocks.write).not.toHaveBeenCalled();
  });
});
