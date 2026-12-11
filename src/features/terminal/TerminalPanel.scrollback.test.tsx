// @vitest-environment jsdom
import { cleanup, fireEvent, render, screen, waitFor, within } from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

import type { ConnectionProfile } from "../connections/connectionTypes";
import { TerminalPanel } from "./TerminalPanel";

const mocks = vi.hoisted(() => ({
  nextPane: 0,
  copy: vi.fn(),
  save: vi.fn(),
  write: vi.fn(),
  searchOpen: vi.fn(),
  selectAll: vi.fn(),
}));

vi.mock("@xterm/xterm", () => ({
  Terminal: class {
    readonly text = ["pane-A 中文", "pane-B separate"][mocks.nextPane++];
    readonly buffer = { active: {
      length: 1,
      getLine: () => ({ isWrapped: false, translateToString: () => this.text }),
    } };
    readonly options = {};
    readonly unicode = {};
    readonly cols = 80;
    readonly rows = 24;
    readonly element = null;
    open(host: HTMLElement) { host.setAttribute("data-testid", this.text); }
    getSelection() { return "tiny"; }
    selectAll = mocks.selectAll;
    loadAddon() {}
    attachCustomKeyEventHandler() {}
    onData() { return { dispose() {} }; }
    onResize() { return { dispose() {} }; }
    write(_data: string, done?: () => void) { done?.(); }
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
  createTerminalSemanticHighlighter: () => ({ dispose() {}, setPalette() {} }),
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
  terminalScrollbackSave: mocks.save, terminalWrite: mocks.write, terminalClose: vi.fn(),
  terminalConnect: vi.fn(), terminalResize: async () => {},
}));
vi.mock("../../shared/tauri/events", () => ({
  listenTerminalConnectProgress: async () => () => {},
  listenTerminalOutput: async () => () => {},
  listenTerminalStateChanged: async () => () => {},
}));

const connection = { id: "same-profile", protocol: "ssh", username: "fixture" } as ConnectionProfile;
function twoPanes() {
  render(
    <>
      {["A", "B"].map((name) => (
        <TerminalPanel
          key={name} active={name === "A"} visible autoConnect={false}
          tabId={name} initialSessionId={name} connection={connection}
          fontFamily="Mono" fontSize={14} theme={{}} title={name}
          onStatusChange={() => {}} onSearchOpen={mocks.searchOpen}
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
  vi.stubGlobal("ResizeObserver", class { observe() {} disconnect() {} });
});
afterEach(() => { cleanup(); vi.unstubAllGlobals(); });

describe("SSH terminal scrollback context actions", () => {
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
