import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import test from "node:test";
import vm from "node:vm";
import ts from "typescript";

// 执行真实 shell 函数，替换 I/O；不复制异步目标选择实现。
const source = readFileSync(new URL("../src/features/layout/WorkspaceShell.tsx", import.meta.url), "utf8");
const tree = ts.createSourceFile("WorkspaceShell.tsx", source, ts.ScriptTarget.Latest, true, ts.ScriptKind.TSX);
const shell = tree.statements.find((node) => ts.isFunctionDeclaration(node) && node.name?.text === "WorkspaceShell");
function runtime(names, stubs) {
  const functions = names.map((name) => {
    const node = shell.body.statements.find((node) => ts.isFunctionDeclaration(node) && node.name?.text === name);
    assert.ok(node, `Missing shell function ${name}`);
    return node.getText(tree);
  });
  const compiled = ts.transpile(functions.join("\n") + `\nglobalThis.functions = { ${names.join(",")} };`, { target: ts.ScriptTarget.ES2022 });
  const context = vm.createContext(stubs);
  vm.runInContext(compiled, context);
  return context.functions;
}

for (const directory of [false, true]) {
  test(`file picker pins the original pane before focus changes (directory=${directory})`, async () => {
    let resolvePicker;
    const picker = new Promise((resolve) => { resolvePicker = resolve; });
    const target = { connection: { id: "same-profile" }, ownerInstanceId: "ssh:a" };
    let activeTarget = target;
    const calls = [];
    const run = (...args) => calls.push(args);
    const name = directory ? "uploadRemoteDirectory" : "uploadRemoteFile";
    const api = runtime([name], {
      captureTransferOptions: () => activeTarget, hasTauriRuntime: () => true,
      selectLocalUploadFiles: () => picker, selectLocalUploadDirectories: () => picker,
      runLocalFileUpload: run, runLocalDirectoryUpload: run, showTransferPickerError: assert.fail,
    });
    api[name]("/original");
    activeTarget = { connection: { id: "other-profile" }, ownerInstanceId: "ssh:b" };
    resolvePicker(["/fixture/local"]);
    await picker; await Promise.resolve();
    assert.equal(calls.length, 1);
    assert.equal(calls[0][0], "/original");
    assert.equal(calls[0][2], target);
  });
}

test("native metadata completion keeps the captured owner", async () => {
  let resolveMetadata;
  const metadata = new Promise((resolve) => { resolveMetadata = resolve; });
  const target = { connection: { id: "profile-a" }, ownerInstanceId: "ssh:a" };
  const calls = [];
  const api = runtime(["uploadNativeDroppedPath"], {
    localPathMetadata: () => metadata,
    runLocalDirectoryUpload: (...args) => calls.push(args), runLocalFileUpload: assert.fail, showTransferPickerError: assert.fail,
  });
  const pending = api.uploadNativeDroppedPath("/original", "/fixture/local", target);
  resolveMetadata({ kind: "directory", path: "/fixture/local" });
  await pending;
  assert.equal(calls[0][2], target);
});

test("batch downloads keep their initial owner across an asynchronous boundary", async () => {
  const calls = [], target = { connection: { id: "profile-a" }, ownerInstanceId: "ssh:a" };
  const api = runtime(["runRemoteFileDownloadQueue"], {
    runRemoteFileDownload: async (...args) => { calls.push(args); await Promise.resolve(); },
  });
  await api.runRemoteFileDownloadQueue([{ name: "one" }, { name: "two" }], target);
  assert.equal(calls.length, 2);
  assert.equal(calls[0][1], target);
  assert.equal(calls[1][1], target);
});

test("native desktop drop uploads to the directory under the pointer", () => {
  const calls = [], targetUpdates = [];
  const api = runtime(["handleNativeFileDropEvent"], {
    canAcceptSidebarFileDrop: true,
    resolveNativeFileDropTargetPath: () => "/var/www",
    setNativeFileDropTargetPath: (path) => targetUpdates.push(path),
    uploadNativeDroppedPaths: (...args) => calls.push(args),
  });

  api.handleNativeFileDropEvent({
    type: "drop",
    position: { x: 120, y: 240 },
    paths: ["/fixture/app.js", "/fixture/assets"],
  });

  assert.deepEqual(calls, [["/var/www", ["/fixture/app.js", "/fixture/assets"]]]);
  assert.deepEqual(targetUpdates, [null]);
});

test("native desktop drop clears feedback and ignores drops outside the active Files view", () => {
  const calls = [], targetUpdates = [];
  const api = runtime(["handleNativeFileDropEvent"], {
    canAcceptSidebarFileDrop: false,
    resolveNativeFileDropTargetPath: assert.fail,
    setNativeFileDropTargetPath: (path) => targetUpdates.push(path),
    uploadNativeDroppedPaths: (...args) => calls.push(args),
  });

  api.handleNativeFileDropEvent({
    type: "drop",
    position: { x: 120, y: 240 },
    paths: ["/fixture/app.js"],
  });

  assert.equal(calls.length, 0);
  assert.deepEqual(targetUpdates, [null]);
});

test("queued upload uses the saved connection after a temporary owner is rebound", async () => {
  let row, task;
  const connections = new Map([["temp:fixture", { id: "temp:fixture" }], ["saved", { id: "saved" }]]);
  const calls = [];
  const api = runtime(["runLocalFileUpload", "connectionForQueuedTransfer"], {
    captureTransferOptions: () => ({ connection: connections.get("temp:fixture") }),
    transferOwnerForRun: () => "ssh:a", connectionForTransferOwner: (connection) => connection,
    canStartOwnedTransfer: () => true, normalizeRemotePath: (path) => path,
    localPathName: () => "file", joinRemotePath: (parent, name) => `${parent}/${name}`, tr: (key) => key,
    addRemoteFileTransfer: (input) => { row = { ...input, id: "transfer" }; return row.id; },
    enqueueRemoteFileTransfer: (_id, run) => { task = run; },
    getRemoteFileTransfer: () => row, connectionForTransfer: (id) => connections.get(id),
    updateRemoteFileTransfer: (_id, input) => Object.assign(row, input),
    isTransferNoLongerActive: () => false, setTransferProgress: () => {},
    remoteFileUploadLocalFile: async (input) => { calls.push(input); return { path: "/file" }; },
    finishUploadTransfer: () => {}, failTransfer: assert.fail, markTransferCanceled: assert.fail,
  });
  await api.runLocalFileUpload("/original", "/fixture/local", { conflictPolicy: "rename" });
  row.connectionId = "saved";
  await task();
  assert.equal(calls[0].connectionId, "saved");
  assert.equal(row.retry.connectionId, "saved");
  assert.equal(row.ownerInstanceId, "ssh:a");
});
