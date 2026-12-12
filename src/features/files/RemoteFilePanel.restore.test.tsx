// @vitest-environment jsdom
import { act, cleanup, fireEvent, render, screen, waitFor } from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

import { getLocale, setLocalePreference, type Locale } from "../../shared/i18n";
import { defaultAdvancedConfig, defaultJumpConfig, defaultProxyConfig, type ConnectionProfile } from "../connections/connectionTypes";
import { getWorkspaceRemoteFileNavigation, getWorkspaceRemoteFileRevision, seedWorkspaceRemoteFileDirectories, workspaceRemoteFileDirectories } from "../workspace/restore/remoteFileSnapshotBridge";

const mocks = vi.hoisted(() => ({ list: vi.fn() }));
vi.mock("../../shared/tauri/runtime", () => ({ hasTauriRuntime: () => true }));
vi.mock("../../shared/tauri/commands", () => ({ remoteFileList: mocks.list, remoteFileMetadata: vi.fn() }));
import { RemoteFilesView } from "./RemoteFilePanel";

const connection: ConnectionProfile = {
  id: "fixture-ssh", name: "SSH", host: "example.invalid", port: 22, username: "fixture",
  credential_mode: "prompt", proxy: defaultProxyConfig, jump: defaultJumpConfig,
  advanced: defaultAdvancedConfig, is_favorite: false, created_at: "fixture", updated_at: "fixture",
};

let previousLocale: Locale;
beforeEach(() => { previousLocale = getLocale(); setLocalePreference("zh-CN"); });
afterEach(() => { cleanup(); vi.clearAllMocks(); setLocalePreference(previousLocale); });

describe("SSH 登录后 Files 首次定位", () => {
  const input = () => screen.getByRole<HTMLInputElement>("textbox", { name: "远程路径" });
  beforeEach(() => { mocks.list.mockResolvedValue([]); });
  afterEach(() => vi.useRealTimers());

  it("首次定位到终端目录，之后默认不跟随 cd", async () => {
    const props = { active: true, autoLocateOnLogin: true, connection, stateKey: "ssh-file-panel:initial-path" };
    const view = render(<RemoteFilesView {...props} terminalPath="/home/fixture" />);
    expect(input().value).toBe("/home/fixture");
    await waitFor(() => expect(mocks.list).toHaveBeenCalledWith(connection.id, "/home/fixture"));
    expect(screen.getByRole("button", { name: "跟随终端目录" }).getAttribute("aria-pressed")).toBe("false");
    view.rerender(<RemoteFilesView {...props} terminalPath="/var/log" />);
    expect(input().value).toBe("/home/fixture");
    fireEvent.click(screen.getByRole("button", { name: "跟随终端目录" }));
    expect(input().value).toBe("/var/log");
  });

  it("连接前不尝试，连接后稍等迟到的提示符，并沿用准星的定位逻辑", async () => {
    vi.useFakeTimers();
    const resolveTerminalPath = vi.fn<() => string | null>().mockReturnValue(null);
    const props = { active: true, connection, resolveTerminalPath, stateKey: "ssh-file-panel:delayed-prompt" };
    const view = render(<RemoteFilesView {...props} />);
    expect(resolveTerminalPath).not.toHaveBeenCalled();
    view.rerender(<RemoteFilesView {...props} autoLocateOnLogin />);
    expect(input().value).toBe("/");
    resolveTerminalPath.mockReturnValue("/srv/login");
    await act(() => vi.advanceTimersByTimeAsync(200));
    expect(input().value).toBe("/srv/login");
    await act(() => vi.advanceTimersByTimeAsync(3000));
    expect(resolveTerminalPath).toHaveBeenCalledTimes(2);
  });

  it("已手动浏览的目录不会被迟到的提示符或重新挂载覆盖", async () => {
    vi.useFakeTimers();
    const resolveTerminalPath = vi.fn<() => string | null>().mockReturnValue(null);
    const props = { active: true, autoLocateOnLogin: true, connection, resolveTerminalPath, stateKey: "ssh-file-panel:manual-first" };
    const first = render(<RemoteFilesView {...props} />);
    const field = input();
    fireEvent.change(field, { target: { value: "/srv/manual" } });
    resolveTerminalPath.mockReturnValue("/home/fixture");
    await act(() => vi.advanceTimersByTimeAsync(200));
    expect(input().value).toBe("/srv/manual");
    fireEvent.submit(field.closest("form")!);
    expect(input().value).toBe("/srv/manual");
    first.unmount();

    const calls = resolveTerminalPath.mock.calls.length;
    const second = render(<RemoteFilesView {...props} />);
    expect(input().value).toBe("/srv/manual");
    expect(resolveTerminalPath).toHaveBeenCalledTimes(calls);
    second.unmount();

    // 同一连接配置的另一实例仍有自己的首次定位。
    render(<RemoteFilesView {...props} stateKey="ssh-file-panel:another-instance" />);
    expect(input().value).toBe("/home/fixture");
  });

  it("未识别时停止尝试并保留根目录，之后仍可手动定位", async () => {
    vi.useFakeTimers();
    const resolveTerminalPath = vi.fn<() => string | null>().mockReturnValue(null);
    const props = { active: true, autoLocateOnLogin: true, connection, resolveTerminalPath, stateKey: "ssh-file-panel:unknown-prompt" };
    const first = render(<RemoteFilesView {...props} />);
    await act(() => vi.advanceTimersByTimeAsync(3500));
    const calls = resolveTerminalPath.mock.calls.length;
    expect(calls).toBeGreaterThan(1);
    expect(input().value).toBe("/");
    first.unmount();

    resolveTerminalPath.mockReturnValue("/srv/later");
    render(<RemoteFilesView {...props} />);
    expect(input().value).toBe("/");
    expect(resolveTerminalPath).toHaveBeenCalledTimes(calls);
    fireEvent.click(screen.getByRole("button", { name: "定位到当前终端目录" }));
    expect(input().value).toBe("/srv/later");
  });

  it("keeps the native drop target stable when the login prompt appears during drag", async () => {
    vi.useFakeTimers();
    const resolveTerminalPath = vi.fn<() => string | null>().mockReturnValue(null);
    const props = { active: true, autoLocateOnLogin: true, connection, resolveTerminalPath, stateKey: "ssh-file-panel:initial-drag" };
    const view = render(<RemoteFilesView {...props} />);
    view.rerender(<RemoteFilesView {...props} nativeDropTargetPath="/" />);
    await act(() => vi.advanceTimersByTimeAsync(32));
    expect(screen.getByRole("status").textContent).toContain("释放以上传到 /");
    expect(document.querySelector(".file-list")?.getAttribute("data-remote-file-drop-target")).toBe("/");

    resolveTerminalPath.mockReturnValue("/home/fixture");
    await act(() => vi.advanceTimersByTimeAsync(200));
    expect(document.querySelector(".file-list")?.getAttribute("data-remote-file-drop-target")).toBe("/");
    expect(input().value).toBe("/");
    view.rerender(<RemoteFilesView {...props} />);
    await act(() => vi.advanceTimersByTimeAsync(300));
    expect(input().value).toBe("/");
  });

  it("keeps the upload menu open when the login prompt arrives", async () => {
    vi.useFakeTimers();
    const resolveTerminalPath = vi.fn<() => string | null>().mockReturnValue(null);
    render(<RemoteFilesView active autoLocateOnLogin connection={connection}
      resolveTerminalPath={resolveTerminalPath} stateKey="ssh-file-panel:initial-upload-menu" />);
    const upload = screen.getByRole("button", { name: "上传" });
    fireEvent.click(upload);
    expect(upload.getAttribute("aria-expanded")).toBe("true");

    resolveTerminalPath.mockReturnValue("/home/fixture");
    await act(() => vi.advanceTimersByTimeAsync(200));
    expect(upload.getAttribute("aria-expanded")).toBe("true");
    expect(input().value).toBe("/");
  });

  it("uses the same confirmed directory for first locate and the crosshair after a failed cd", () => {
    const props = { active: true, autoLocateOnLogin: true, connection,
      terminalPath: "/mnt/localhome/fixture/missing", resolveTerminalPath: () => "/mnt/localhome/fixture",
      stateKey: "ssh-file-panel:uses-confirmed-directory" };
    render(<RemoteFilesView {...props} />);
    expect(input().value).toBe("/mnt/localhome/fixture");
    fireEvent.click(screen.getByRole("button", { name: "定位到当前终端目录" }));
    expect(input().value).toBe("/mnt/localhome/fixture");
  });

  it("never navigates to an unconfirmed typed path when the real home is unavailable", async () => {
    vi.useFakeTimers();
    render(<RemoteFilesView active autoLocateOnLogin connection={connection}
      terminalPath="/home/guess" resolveTerminalPath={() => null}
      stateKey="ssh-file-panel:no-confirmed-home" />);
    await act(() => vi.advanceTimersByTimeAsync(3500));
    fireEvent.click(screen.getByRole("button", { name: "定位到当前终端目录" }));
    expect(input().value).toBe("/");
    expect(mocks.list).not.toHaveBeenCalledWith(connection.id, "/home/guess");
  });

  it("恢复已保存的目录时不重新定位", async () => {
    seedWorkspaceRemoteFileDirectories({ "ssh:preserve-snapshot": "/srv/restored" });
    const resolveTerminalPath = vi.fn(() => "/home/fixture");
    render(<RemoteFilesView active autoLocateOnLogin connection={connection}
      stateKey="ssh-file-panel:preserve-snapshot" resolveTerminalPath={resolveTerminalPath} />);
    expect(input().value).toBe("/srv/restored");
    expect(resolveTerminalPath).not.toHaveBeenCalled();
    await waitFor(() => expect(mocks.list).toHaveBeenCalledWith(connection.id, "/srv/restored"));
  });
});

describe("WF-07 Files 目录恢复", () => {
  it("只切换跟随开关也会发布实例状态并触发快照更新", async () => {
    mocks.list.mockResolvedValue([]);
    render(<RemoteFilesView active connection={connection} stateKey="ssh-file-panel:follow-toggle" />);
    const toggle = await screen.findByRole("button", { name: "跟随终端目录" });
    expect(toggle.getAttribute("aria-pressed")).toBe("false");
    const revision = getWorkspaceRemoteFileRevision();
    fireEvent.click(toggle);
    await waitFor(() => expect(getWorkspaceRemoteFileNavigation("ssh-file-panel:follow-toggle"))
      .toMatchObject({ followTerminalDirectory: true }));
    expect(getWorkspaceRemoteFileRevision()).toBeGreaterThan(revision);
  });

  it("冷启动按实例恢复跟随开关，旧快照继续默认关闭", async () => {
    mocks.list.mockResolvedValue([]);
    seedWorkspaceRemoteFileDirectories(
      { "ssh:cold-follow-on": "/", "ssh:cold-follow-off": "/", "ssh:cold-follow-legacy": "/" },
      { "ssh:cold-follow-on": true, "ssh:cold-follow-off": false },
    );
    for (const [id, expected] of [["cold-follow-on", "true"], ["cold-follow-off", "false"], ["cold-follow-legacy", "false"]]) {
      const view = render(<RemoteFilesView active connection={connection} stateKey={`ssh-file-panel:${id}`} />);
      const toggle = await screen.findByRole("button", { name: "跟随终端目录" });
      expect(toggle.getAttribute("aria-pressed")).toBe(expected);
      view.unmount();
    }
  });

  it("保存浏览目录而不是树根，并在冷启动后加载祖先目录", async () => {
    mocks.list.mockImplementation(async (_id: string, path: string) => {
      if (path === "/") return [{ name: "srv", path: "/srv", type: "directory" }];
      if (path === "/srv") return [{ name: "app", path: "/srv/app", type: "directory" }];
      return [{ name: "app.log", path: "/srv/app/app.log", type: "file" }];
    });
    const first = render(<RemoteFilesView active connection={connection} stateKey="ssh-file-panel:browse" />);
    const pathInput = await screen.findByRole("textbox", { name: "远程路径" });
    fireEvent.change(pathInput, { target: { value: "/srv/app" } });
    fireEvent.submit(pathInput.closest("form")!);
    await waitFor(() => expect(workspaceRemoteFileDirectories(["browse"])).toEqual({ "ssh:browse": "/srv/app" }));
    first.unmount();

    // 新 owner 没有进程内 panel cache，仅由已保存的快照目录恢复。
    seedWorkspaceRemoteFileDirectories({ "ssh:restarted": "/srv/app" });
    mocks.list.mockClear();
    render(<RemoteFilesView active connection={connection} stateKey="ssh-file-panel:restarted" />);
    await screen.findByRole("textbox", { name: "远程路径" });
    await waitFor(() => expect(mocks.list).toHaveBeenCalledWith(connection.id, "/srv/app"));
    expect(mocks.list).toHaveBeenCalledWith(connection.id, "/");
    expect(mocks.list).toHaveBeenCalledWith(connection.id, "/srv");
    expect((screen.getByRole("textbox", { name: "远程路径" }) as HTMLInputElement).value).toBe("/srv/app");
    expect(workspaceRemoteFileDirectories(["restarted"])).toEqual({ "ssh:restarted": "/srv/app" });
  });

  it("uploads files dropped from the desktop into the current remote directory", async () => {
    mocks.list.mockResolvedValue([{ name: "var", path: "/var", type: "directory" }]);
    const onUploadItems = vi.fn();
    render(<RemoteFilesView active connection={connection} onUploadItems={onUploadItems} />);
    await screen.findByText("var");
    const target = await waitFor(() => {
      const element = document.querySelector('[data-remote-file-drop-target="/"]');
      if (!element) {
        throw new Error("remote root drop target not rendered");
      }
      return element;
    });
    const first = new File(["fixture"], "upload.txt", { type: "text/plain" });
    const second = new File(["fixture"], "config.json", { type: "application/json" });

    fireEvent.drop(target, {
      dataTransfer: {
        files: [first, second],
        items: [],
        types: ["Files"],
      },
    });

    await waitFor(() => expect(onUploadItems).toHaveBeenCalledExactlyOnceWith("/", [
      { file: first, relativePath: "upload.txt" },
      { file: second, relativePath: "config.json" },
    ]));
  });

  it("uploads a dropped file into the directory row it is released on", async () => {
    mocks.list.mockResolvedValue([{ name: "var", path: "/var", type: "directory" }]);
    const onUploadItems = vi.fn();
    render(<RemoteFilesView active connection={connection} onUploadItems={onUploadItems} />);
    await screen.findByText("var");
    const target = document.querySelector('[data-remote-file-drop-target="/var"]');
    expect(target).toBeTruthy();
    const file = new File(["fixture"], "upload.txt", { type: "text/plain" });

    fireEvent.drop(target!, {
      dataTransfer: {
        files: [file],
        items: [],
        types: ["Files"],
      },
    });

    await waitFor(() => expect(onUploadItems).toHaveBeenCalledExactlyOnceWith("/var", [
      { file, relativePath: "upload.txt" },
    ]));
  });

  it("shows a native desktop drop hint and highlights the targeted remote folder", async () => {
    mocks.list.mockResolvedValue([{ name: "var", path: "/var", type: "directory" }]);
    render(<RemoteFilesView active connection={connection} nativeDropTargetPath="/var" />);
    await screen.findByText("var");

    const target = document.querySelector('[data-remote-file-drop-target="/var"]');
    expect(target?.classList.contains("is-drop-target")).toBe(true);
    const hint = screen.getByRole("status");
    expect(hint.textContent).toContain("释放以上传到 /var");
    const list = target?.closest(".file-list");
    expect(list).toBeTruthy();
    expect(hint.parentElement).toBe(list?.parentElement);
    expect(list?.contains(hint)).toBe(false);
  });
});

it("captures the single-terminal endpoint at context-menu open and surfaces stale failure", async () => {
  mocks.list.mockResolvedValue([{ name: "fixture.txt", path: "/fixture.txt", type: "file" }]);
  const captured = vi.fn(async (_path: string) => "stale" as const);
  const replacement = vi.fn(async (_path: string) => "inserted" as const);
  const capturePathInsertion = vi.fn().mockReturnValueOnce(captured).mockReturnValue(replacement);
  render(<RemoteFilesView active connection={connection} stateKey="ssh-file-panel:path-insertion" capturePathInsertion={capturePathInsertion} />);
  const row = await screen.findByRole("button", { name: "fixture.txt" });
  fireEvent.contextMenu(row);
  const insert = await screen.findByRole("menuitem", { name: "插入路径到终端（POSIX Shell）" });
  fireEvent.click(insert);
  expect(capturePathInsertion).toHaveBeenCalledOnce();
  expect(captured).toHaveBeenCalledExactlyOnceWith("/fixture.txt");
  expect(replacement).not.toHaveBeenCalled();
  const alert = await screen.findByRole("alert");
  expect(alert.textContent).toMatch(/原 SSH 终端已不可用/);
});

it("offers a local-only text copy for single regular files and reports open failure after saving", async () => {
  mocks.list.mockResolvedValue([
    { name: "fixture.conf", path: "/fixture.conf", type: "file" },
    { name: "linked.conf", path: "/linked.conf", type: "symlink" },
  ]);
  const open = vi.fn().mockResolvedValue({ status: "saved_not_opened", local_path: "C:\\temp\\copy.txt" });
  render(<RemoteFilesView active connection={connection} stateKey="ssh-file-panel:local-text-copy" onOpenLocalTextCopy={open} />);
  fireEvent.contextMenu(await screen.findByRole("button", { name: "linked.conf" }));
  await screen.findByRole("menu");
  expect(screen.queryByRole("menuitem", { name: /打开本地文本副本/ })).toBeNull();
  fireEvent.keyDown(screen.getByRole("menu"), { key: "Escape" });

  fireEvent.contextMenu(await screen.findByRole("button", { name: "fixture.conf" }));
  expect(await screen.findByRole("menuitem", { name: "打开" })).toBeDefined();
  expect(screen.getByRole("menuitem", { name: "下载" })).toBeDefined();
  expect(screen.getByRole("menuitem", { name: "与其他文件比较…" })).toBeDefined();
  const submenu = await screen.findByRole("menuitem", { name: /打开本地文本副本/ });
  expect(open).not.toHaveBeenCalled();
  fireEvent.keyDown(submenu, { key: "ArrowRight" });
  expect(await screen.findByRole("menuitem", { name: "记事本…" })).toBeDefined();
  expect(await screen.findByRole("menuitem", { name: "Windows 默认文本程序…" })).toBeDefined();
  fireEvent.click(await screen.findByRole("menuitem", { name: "选择 Windows 程序…" }));
  expect(open).toHaveBeenCalledExactlyOnceWith({ name: "fixture.conf", path: "/fixture.conf", type: "file" }, "choose");
  expect((await screen.findByRole("alert")).textContent).toContain("打开已取消或未能确认");
});

it("requires opt-in and keeps a middle-button path insertion bound to the press target", async () => {
  mocks.list.mockResolvedValue([
    { name: "fixture.txt", path: "/fixture.txt", type: "file" },
    { name: "other.txt", path: "/other.txt", type: "file" },
  ]);
  const original = vi.fn().mockResolvedValue("stale");
  const replacement = vi.fn().mockResolvedValue("inserted");
  const onOpenFile = vi.fn();
  const capturePathInsertion = vi.fn().mockReturnValue(original);
  render(<RemoteFilesView active connection={connection} stateKey="ssh-file-panel:middle-path"
    capturePathInsertion={capturePathInsertion} onOpenFile={onOpenFile} />);
  const row = await screen.findByRole("button", { name: "fixture.txt" });
  const other = screen.getByRole("button", { name: "other.txt" });
  const aux = (target: HTMLElement) =>
    fireEvent(target, new MouseEvent("auxclick", { button: 1, bubbles: true, cancelable: true }));

  fireEvent.mouseDown(row, { button: 1 });
  aux(row);
  expect(capturePathInsertion).not.toHaveBeenCalled();

  fireEvent.contextMenu(row.closest(".file-list")!);
  const menuItem = await screen.findByRole("menuitemcheckbox", { name: /中键插入路径/ });
  expect(menuItem.getAttribute("aria-checked")).toBe("false");
  fireEvent.click(menuItem);

  fireEvent.mouseDown(row, { button: 1 });
  aux(other);
  expect(original).not.toHaveBeenCalled();

  fireEvent.mouseDown(row, { button: 1 });
  capturePathInsertion.mockReturnValue(replacement);
  aux(row);
  aux(row);
  expect(original).toHaveBeenCalledExactlyOnceWith("/fixture.txt");
  expect(replacement).not.toHaveBeenCalled();
  expect(onOpenFile).not.toHaveBeenCalled();
  expect((await screen.findByRole("alert")).textContent).toMatch(/原 SSH 终端已不可用/);

  fireEvent.contextMenu(row.closest(".file-list")!);
  const checked = await screen.findByRole("menuitemcheckbox", { name: /中键插入路径/ });
  expect(checked.getAttribute("aria-checked")).toBe("true");
  fireEvent.click(checked);
  fireEvent.mouseDown(row, { button: 1 });
  aux(row);
  expect(replacement).not.toHaveBeenCalled();
});
